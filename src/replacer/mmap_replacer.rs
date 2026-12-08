use std::collections::HashMap;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;

use anyhow::{ensure, Context, Result};
use nix::sys::mman::{MapFlags, ProtFlags};
use procfs::process::{MMPermissions, MemoryMap};

use crate::ptrace::TracedProcess;

#[derive(Debug)]
enum MappingState {
    Planned,
    Staged { stage: u64, backup: Option<u64> },
    OriginalMoved { stage: u64, backup: u64 },
    Installed { backup: u64 },
    Restored,
    Committed,
}

#[derive(Debug)]
pub(super) struct MappingChange {
    pub address: u64,
    pub length: u64,
    path: PathBuf,
    offset: u64,
    prot: i32,
    flags: i32,
    shared_writable: bool,
    state: MappingState,
    file: Option<u64>,
    backup_slot: Option<u64>,
}

pub(super) fn parse_smaps_vm_flags(smaps: &str) -> HashMap<(u64, u64), String> {
    let mut result = HashMap::new();
    let mut current_range = None;
    for line in smaps.lines() {
        if let Some(range) = parse_smaps_header_range(line) {
            current_range = Some(range);
        } else if let Some(flags) = line.strip_prefix("VmFlags:") {
            if let Some(range) = current_range {
                result.insert(range, flags.trim().to_string());
            }
        }
    }
    result
}

fn parse_smaps_header_range(line: &str) -> Option<(u64, u64)> {
    let range = line.split_whitespace().next()?;
    let (start, end) = range.split_once('-')?;
    let start = u64::from_str_radix(start, 16).ok()?;
    let end = u64::from_str_radix(end, 16).ok()?;
    Some((start, end))
}

fn is_supported_vm_flag(flag: &str) -> bool {
    matches!(
        flag,
        "rd" | "wr"
            | "ex"
            | "sh"
            | "mr"
            | "mw"
            | "me"
            | "ms"
            | "ac"
            | "sd"
            | "rr"
            | "sr"
            | "hg"
            | "nh"
            | "bt"
    )
}

impl MappingChange {
    pub fn new(map: MemoryMap, path: PathBuf) -> Self {
        let (prot, flags) = get_prot_and_flags_from_perms(map.perms);
        Self {
            address: map.address.0,
            length: map.address.1 - map.address.0,
            path,
            offset: map.offset,
            prot: prot as i32,
            flags: flags as i32,
            shared_writable: false,
            state: MappingState::Planned,
            file: None,
            backup_slot: None,
        }
    }

    pub fn validate(&mut self, page: u64, smaps_flags: &HashMap<(u64, u64), String>) -> Result<()> {
        ensure!(
            self.address.is_multiple_of(page)
                && self.length.is_multiple_of(page)
                && self.offset.is_multiple_of(page),
            "mapping is not page aligned"
        );
        ensure!(
            self.prot & libc::PROT_READ != 0,
            "non-readable file mapping at {:#x} is unsupported",
            self.address
        );
        let flags = smaps_flags
            .get(&(self.address, self.address + self.length))
            .context("mapping disappeared from smaps or missing VmFlags")?;
        ensure!(
            flags.split_whitespace().all(is_supported_vm_flag),
            "unsupported mapping flags at {:#x}: {flags}",
            self.address
        );
        self.shared_writable =
            self.flags == libc::MAP_SHARED && flags.split_whitespace().any(|flag| flag == "mw");
        Ok(())
    }

    pub fn is_private(&self) -> bool {
        self.flags == libc::MAP_PRIVATE
    }

    fn close_staged_fd(&mut self, process: &mut TracedProcess, fd: u64) -> Result<()> {
        match process.close(fd) {
            Ok(()) => {
                self.file = None;
                Ok(())
            }
            Err(err) => {
                // Linux always releases the descriptor once close(2) executes, even if it
                // reports an I/O error such as EIO from flush. Clear ownership so rollback
                // does not retry close() and fail with EBADF.
                if err.downcast_ref::<std::io::Error>().is_some() {
                    self.file = None;
                }
                Err(err)
            }
        }
    }

    fn map_stage(
        &mut self,
        process: &mut TracedProcess,
        prot: i32,
        fd: u64,
        backup: u64,
    ) -> Result<u64> {
        let addr = process.map(self.length, prot, self.flags, fd, self.offset)?;
        self.backup_slot = None;
        self.state = MappingState::Staged {
            stage: addr,
            backup: Some(backup),
        };
        self.close_staged_fd(process, fd)?;
        Ok(addr)
    }

    pub fn stage(
        &mut self,
        process: &mut TracedProcess,
        page: u64,
        pagemap: Option<&File>,
    ) -> Result<()> {
        if !matches!(self.state, MappingState::Planned) {
            return Ok(());
        }
        let flags = if self.shared_writable {
            libc::O_RDWR
        } else {
            libc::O_RDONLY
        };
        let fd = process.open(&self.path, flags | libc::O_CLOEXEC)?;
        self.file = Some(fd);
        let backup = process.map(
            self.length,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
            u64::MAX,
            0,
        )?;
        self.backup_slot = Some(backup);

        if self.flags == libc::MAP_PRIVATE {
            const CHUNK_PAGES: usize = 4096;
            let pagemap = pagemap.context("pagemap file is unavailable for private mapping")?;
            let total_pages = (self.length / page) as usize;
            let mut entries = vec![0u8; total_pages.min(CHUNK_PAGES) * 8];
            let mut bytes = Vec::new();
            let mut stage: Option<u64> = None;
            let mut stage_prot = self.prot;
            let mut page_index = 0usize;

            while page_index < total_pages {
                let chunk = (total_pages - page_index).min(CHUNK_PAGES);
                let buf = &mut entries[..chunk * 8];
                let pagemap_offset = (self.address / page + page_index as u64) * 8;
                pagemap.read_exact_at(buf, pagemap_offset)?;
                for (i, &raw) in buf.as_chunks::<8>().0.iter().enumerate() {
                    let bits = u64::from_ne_bytes(raw);
                    if !page_needs_private_copy(bits) {
                        continue;
                    }
                    let target_stage = match stage {
                        Some(addr) => addr,
                        None => {
                            stage_prot = if self.prot & libc::PROT_WRITE != 0 {
                                self.prot
                            } else {
                                libc::PROT_READ | libc::PROT_WRITE
                            };
                            let addr = self.map_stage(process, stage_prot, fd, backup)?;
                            stage = Some(addr);
                            addr
                        }
                    };
                    if bytes.is_empty() {
                        bytes.resize(page as usize, 0);
                    }
                    let offset = (page_index + i) as u64 * page;
                    process.read_memory(self.address + offset, &mut bytes)?;
                    process.write_mem(target_stage + offset, &bytes)?;
                }
                page_index += chunk;
            }

            match stage {
                Some(addr) => {
                    if stage_prot != self.prot {
                        process.protect(addr, self.length, self.prot)?;
                    }
                }
                None => {
                    self.map_stage(process, self.prot, fd, backup)?;
                }
            }
        } else {
            self.map_stage(process, self.prot, fd, backup)?;
        }
        Ok(())
    }

    pub fn install(&mut self, process: &mut TracedProcess) -> Result<()> {
        if let MappingState::Staged { stage, backup } = self.state {
            let backup = backup.context("backup mapping slot is unavailable")?;
            let moved = process.remap(
                self.address,
                self.length,
                libc::MREMAP_MAYMOVE | libc::MREMAP_FIXED,
                backup,
            )?;
            ensure!(
                moved == backup && moved != self.address && moved != stage,
                "original mapping was not retained at backup slot"
            );
            self.state = MappingState::OriginalMoved { stage, backup };
        }
        if let MappingState::OriginalMoved { stage, backup } = self.state {
            let address = process.remap(
                stage,
                self.length,
                libc::MREMAP_MAYMOVE | libc::MREMAP_FIXED,
                self.address,
            )?;
            ensure!(
                address == self.address,
                "replacement mapping returned the wrong address"
            );
            self.state = MappingState::Installed { backup };
        }
        Ok(())
    }

    pub fn rollback(&mut self, process: &mut TracedProcess) -> Result<()> {
        match self.state {
            MappingState::OriginalMoved { stage, backup } => {
                let address = process.remap(
                    backup,
                    self.length,
                    libc::MREMAP_MAYMOVE | libc::MREMAP_FIXED,
                    self.address,
                )?;
                ensure!(
                    address == self.address,
                    "rollback returned the wrong address"
                );
                self.state = MappingState::Staged {
                    stage,
                    backup: None,
                };
            }
            MappingState::Installed { backup } => {
                let address = process.remap(
                    backup,
                    self.length,
                    libc::MREMAP_MAYMOVE | libc::MREMAP_FIXED,
                    self.address,
                )?;
                ensure!(
                    address == self.address,
                    "rollback returned the wrong address"
                );
                self.state = MappingState::Restored;
            }
            _ => {}
        }
        Ok(())
    }

    pub fn cleanup(&mut self, process: &mut TracedProcess) -> Result<()> {
        match self.state {
            MappingState::Installed { backup } => {
                process.unmap(backup, self.length)?;
                self.state = MappingState::Committed;
            }
            MappingState::Staged { stage, backup } => {
                if let Some(backup) = backup {
                    process.unmap(backup, self.length)?;
                    self.state = MappingState::Staged {
                        stage,
                        backup: None,
                    };
                }
                process.unmap(stage, self.length)?;
                self.state = MappingState::Restored;
            }
            MappingState::OriginalMoved { .. } => {
                anyhow::bail!("original mapping still requires rollback")
            }
            _ => {}
        }
        if let Some(slot) = self.backup_slot {
            process.unmap(slot, self.length)?;
            self.backup_slot = None;
        }
        if let Some(fd) = self.file {
            process.close(fd)?;
            self.file = None;
        }
        Ok(())
    }
}

fn page_needs_private_copy(pagemap_entry: u64) -> bool {
    let present = pagemap_entry & (1 << 63) != 0;
    let swapped = pagemap_entry & (1 << 62) != 0;
    let file_page = pagemap_entry & (1 << 61) != 0;
    (present && !file_page) || swapped
}

fn get_prot_and_flags_from_perms(perms: MMPermissions) -> (u64, u64) {
    let mut prot = ProtFlags::empty();
    if perms.contains(MMPermissions::READ) {
        prot |= ProtFlags::PROT_READ;
    }
    if perms.contains(MMPermissions::WRITE) {
        prot |= ProtFlags::PROT_WRITE;
    }
    if perms.contains(MMPermissions::EXECUTE) {
        prot |= ProtFlags::PROT_EXEC;
    }
    let flags = if perms.contains(MMPermissions::SHARED) {
        MapFlags::MAP_SHARED
    } else {
        MapFlags::MAP_PRIVATE
    };
    (prot.bits() as u64, flags.bits() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapping_permissions_preserve_protection_and_sharing() {
        let cases = [
            (
                MMPermissions::NONE,
                ProtFlags::empty(),
                MapFlags::MAP_PRIVATE,
            ),
            (
                MMPermissions::READ | MMPermissions::PRIVATE,
                ProtFlags::PROT_READ,
                MapFlags::MAP_PRIVATE,
            ),
            (
                MMPermissions::WRITE | MMPermissions::SHARED,
                ProtFlags::PROT_WRITE,
                MapFlags::MAP_SHARED,
            ),
            (
                MMPermissions::EXECUTE | MMPermissions::PRIVATE,
                ProtFlags::PROT_EXEC,
                MapFlags::MAP_PRIVATE,
            ),
            (
                MMPermissions::READ
                    | MMPermissions::WRITE
                    | MMPermissions::EXECUTE
                    | MMPermissions::SHARED,
                ProtFlags::PROT_READ | ProtFlags::PROT_WRITE | ProtFlags::PROT_EXEC,
                MapFlags::MAP_SHARED,
            ),
        ];
        for (perms, prot, flags) in cases {
            assert_eq!(
                get_prot_and_flags_from_perms(perms),
                (prot.bits() as u64, flags.bits() as u64)
            );
        }
    }

    #[test]
    fn private_page_copy_only_copies_cow_or_swapped_pages() {
        const PRESENT: u64 = 1 << 63;
        const SWAPPED: u64 = 1 << 62;
        const FILE_PAGE: u64 = 1 << 61;

        assert!(!page_needs_private_copy(0));
        assert!(!page_needs_private_copy(PRESENT | FILE_PAGE));
        assert!(page_needs_private_copy(PRESENT));
        assert!(page_needs_private_copy(SWAPPED));
        assert!(page_needs_private_copy(SWAPPED | FILE_PAGE));
    }

    #[test]
    fn parse_smaps_anchors_headers_and_isolates_vmas() {
        let sample = "\
7f0000001000-7f0000002000 r--p 00000000 08:01 123 /tmp/7f0000002000-7f0000003000 fake
Size:                  4 kB
7f0000002000-7f0000003000 rw-s 00000000 08:01 124 /tmp/data.bin
Size:                  4 kB
VmFlags: rd wr sh mr mw me ms rr sr nh bt
";
        let flags = parse_smaps_vm_flags(sample);
        assert!(!flags.contains_key(&(0x7f00_0000_1000, 0x7f00_0000_2000)));
        assert_eq!(
            flags
                .get(&(0x7f00_0000_2000, 0x7f00_0000_3000))
                .map(String::as_str),
            Some("rd wr sh mr mw me ms rr sr nh bt")
        );
        assert!(flags[&(0x7f00_0000_2000, 0x7f00_0000_3000)]
            .split_whitespace()
            .all(is_supported_vm_flag));
        assert!(!is_supported_vm_flag("lo"));
        assert!(!is_supported_vm_flag("ht"));
        assert!(!is_supported_vm_flag("um"));
    }
}
