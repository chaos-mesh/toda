use std::collections::HashSet;
use std::ffi::CString;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Mutex;

use nix::errno::Errno;
use nix::sys::stat;

use super::{Error, Result};

// Linux UAPI <linux/fs.h>: #define FS_IOC_GETVERSION _IOR('v', 1, long)
const FS_IOC_GETVERSION: libc::Ioctl = ((2u32 << 30)
    | ((std::mem::size_of::<libc::c_long>() as u32) << 16)
    | ((b'v' as u32) << 8)
    | 1u32) as libc::Ioctl;

const MAX_HANDLE_SZ: usize = 128;

#[repr(C)]
struct FileHandleBuf {
    handle_bytes: u32,
    handle_type: i32,
    f_handle: [u8; MAX_HANDLE_SZ],
}

impl FileHandleBuf {
    fn new() -> Self {
        Self {
            handle_bytes: MAX_HANDLE_SZ as u32,
            handle_type: 0,
            f_handle: [0; MAX_HANDLE_SZ],
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OpaqueFileHandle {
    pub(crate) handle_type: i32,
    pub(crate) bytes: Vec<u8>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum BackingIdentity {
    FileHandle(OpaqueFileHandle),
    IoctlVersion(u32),
    #[default]
    None,
}

#[derive(Debug)]
pub(crate) struct RawEntry {
    pub(crate) stat: libc::stat,
    pub(crate) identity: BackingIdentity,
}

#[derive(Debug, Default)]
pub(crate) struct IdentityProber {
    no_file_handle_devs: Mutex<HashSet<u64>>,
    no_ioctl_version_devs: Mutex<HashSet<u64>>,
}

impl IdentityProber {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn is_file_handle_unsupported(&self, dev: u64) -> bool {
        self.no_file_handle_devs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&dev)
    }

    fn mark_file_handle_unsupported(&self, dev: u64) {
        self.no_file_handle_devs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(dev);
    }

    fn is_ioctl_version_unsupported(&self, dev: u64) -> bool {
        self.no_ioctl_version_devs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&dev)
    }

    fn mark_ioctl_version_unsupported(&self, dev: u64) {
        self.no_ioctl_version_devs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(dev);
    }

    pub(crate) fn may_use_fallback(&self, dev: u64) -> bool {
        self.is_file_handle_unsupported(dev)
    }

    pub(crate) fn inspect_path(&self, path: &Path) -> Result<RawEntry> {
        let cpath = CString::new(path.as_os_str().as_bytes())?;
        let flags = libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let fd = unsafe { libc::open(cpath.as_ptr(), flags) };
        if fd >= 0 {
            let owned_fd = unsafe { OwnedFd::from_raw_fd(fd) };
            let raw_stat = stat::fstat(&owned_fd)?;
            let identity = self.probe_open_path_fd(&owned_fd, &cpath, &raw_stat);
            return Ok(RawEntry {
                stat: raw_stat,
                identity,
            });
        }

        let err = Errno::last();
        if !matches!(
            err,
            Errno::EMFILE | Errno::ENFILE | Errno::EACCES | Errno::EPERM
        ) {
            return Err(Error::Sys(err));
        }

        let raw_stat = stat::lstat(path)?;
        let identity = self.probe_by_cpath(&cpath, &raw_stat);
        Ok(RawEntry {
            stat: raw_stat,
            identity,
        })
    }

    pub(crate) fn inspect_fd(&self, fd: RawFd) -> Result<RawEntry> {
        let raw_stat = stat::fstat(unsafe { BorrowedFd::borrow_raw(fd) })?;
        let identity = self.probe_open_regular_or_dir_fd(fd, &raw_stat);
        Ok(RawEntry {
            stat: raw_stat,
            identity,
        })
    }

    fn probe_open_path_fd(
        &self,
        owned_fd: &OwnedFd,
        cpath: &CString,
        raw_stat: &libc::stat,
    ) -> BackingIdentity {
        if !self.is_file_handle_unsupported(raw_stat.st_dev) {
            match name_to_handle_by_fd(owned_fd.as_raw_fd()) {
                Ok(handle) => return BackingIdentity::FileHandle(handle),
                Err(Errno::EOPNOTSUPP | Errno::ENOSYS | Errno::EPERM) => {
                    self.mark_file_handle_unsupported(raw_stat.st_dev);
                }
                Err(_) => {}
            }
        }

        self.probe_ioctl_by_cpath(cpath, raw_stat)
    }

    fn probe_by_cpath(&self, cpath: &CString, raw_stat: &libc::stat) -> BackingIdentity {
        if !self.is_file_handle_unsupported(raw_stat.st_dev) {
            match name_to_handle_by_cpath(cpath) {
                Ok(handle) => return BackingIdentity::FileHandle(handle),
                Err(Errno::EOPNOTSUPP | Errno::ENOSYS | Errno::EPERM) => {
                    self.mark_file_handle_unsupported(raw_stat.st_dev);
                }
                Err(_) => {}
            }
        }

        self.probe_ioctl_by_cpath(cpath, raw_stat)
    }

    fn probe_open_regular_or_dir_fd(&self, fd: RawFd, raw_stat: &libc::stat) -> BackingIdentity {
        if !self.is_file_handle_unsupported(raw_stat.st_dev) {
            match name_to_handle_by_fd(fd) {
                Ok(handle) => return BackingIdentity::FileHandle(handle),
                Err(Errno::EOPNOTSUPP | Errno::ENOSYS | Errno::EPERM) => {
                    self.mark_file_handle_unsupported(raw_stat.st_dev);
                }
                Err(_) => {}
            }
        }

        let file_type = raw_stat.st_mode & libc::S_IFMT;
        if matches!(file_type, libc::S_IFREG | libc::S_IFDIR)
            && !self.is_ioctl_version_unsupported(raw_stat.st_dev)
        {
            match ioctl_get_version(fd) {
                Ok(version) => return BackingIdentity::IoctlVersion(version),
                Err(Errno::ENOTTY | Errno::EOPNOTSUPP | Errno::ENOSYS | Errno::EINVAL) => {
                    self.mark_ioctl_version_unsupported(raw_stat.st_dev);
                }
                Err(_) => {}
            }
        }

        BackingIdentity::None
    }

    fn probe_ioctl_by_cpath(&self, cpath: &CString, raw_stat: &libc::stat) -> BackingIdentity {
        let file_type = raw_stat.st_mode & libc::S_IFMT;
        if !matches!(file_type, libc::S_IFREG | libc::S_IFDIR)
            || self.is_ioctl_version_unsupported(raw_stat.st_dev)
        {
            return BackingIdentity::None;
        }

        let mut flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
        if file_type == libc::S_IFDIR {
            flags |= libc::O_DIRECTORY;
        }

        let fd = unsafe { libc::open(cpath.as_ptr(), flags) };
        if fd < 0 {
            return BackingIdentity::None;
        }
        let owned_fd = unsafe { OwnedFd::from_raw_fd(fd) };

        let Ok(fd_stat) = stat::fstat(&owned_fd) else {
            return BackingIdentity::None;
        };
        if fd_stat.st_dev != raw_stat.st_dev
            || fd_stat.st_ino != raw_stat.st_ino
            || (fd_stat.st_mode & libc::S_IFMT) != file_type
        {
            return BackingIdentity::None;
        }

        match ioctl_get_version(owned_fd.as_raw_fd()) {
            Ok(version) => BackingIdentity::IoctlVersion(version),
            Err(Errno::ENOTTY | Errno::EOPNOTSUPP | Errno::ENOSYS | Errno::EINVAL) => {
                self.mark_ioctl_version_unsupported(raw_stat.st_dev);
                BackingIdentity::None
            }
            Err(_) => BackingIdentity::None,
        }
    }
}

fn name_to_handle_by_fd(fd: RawFd) -> std::result::Result<OpaqueFileHandle, Errno> {
    let mut buf = FileHandleBuf::new();
    let mut mount_id: libc::c_int = 0;
    let empty_path = b"\0";
    let ret = unsafe {
        libc::syscall(
            libc::SYS_name_to_handle_at,
            fd as libc::c_long,
            empty_path.as_ptr(),
            &mut buf as *mut FileHandleBuf,
            &mut mount_id as *mut libc::c_int,
            libc::AT_EMPTY_PATH as libc::c_long,
        )
    };
    if ret == -1 {
        return Err(Errno::last());
    }
    let len = buf.handle_bytes as usize;
    if len > MAX_HANDLE_SZ {
        return Err(Errno::EOVERFLOW);
    }
    Ok(OpaqueFileHandle {
        handle_type: buf.handle_type,
        bytes: buf.f_handle[..len].to_vec(),
    })
}

fn name_to_handle_by_cpath(cpath: &CString) -> std::result::Result<OpaqueFileHandle, Errno> {
    let mut buf = FileHandleBuf::new();
    let mut mount_id: libc::c_int = 0;
    let ret = unsafe {
        libc::syscall(
            libc::SYS_name_to_handle_at,
            libc::AT_FDCWD as libc::c_long,
            cpath.as_ptr(),
            &mut buf as *mut FileHandleBuf,
            &mut mount_id as *mut libc::c_int,
            0 as libc::c_long,
        )
    };
    if ret == -1 {
        return Err(Errno::last());
    }
    let len = buf.handle_bytes as usize;
    if len > MAX_HANDLE_SZ {
        return Err(Errno::EOVERFLOW);
    }
    Ok(OpaqueFileHandle {
        handle_type: buf.handle_type,
        bytes: buf.f_handle[..len].to_vec(),
    })
}

fn ioctl_get_version(fd: RawFd) -> std::result::Result<u32, Errno> {
    let mut version: libc::c_long = 0;
    let ret = unsafe { libc::ioctl(fd, FS_IOC_GETVERSION, &mut version as *mut libc::c_long) };
    if ret == -1 {
        return Err(Errno::last());
    }
    Ok(version as u32)
}

fn fnv1a_u64(bytes: impl Iterator<Item = u8>) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let prime: u64 = 0x0000_0100_0000_01b3;
    for byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(prime);
    }
    hash ^= hash >> 30;
    hash = hash.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    hash ^= hash >> 27;
    hash = hash.wrapping_mul(0x94d0_49bb_1331_11eb);
    hash ^ (hash >> 31)
}

fn fnv1a_nonzero_u32(bytes: impl Iterator<Item = u8>) -> u32 {
    let hash = fnv1a_u64(bytes);
    let folded = ((hash >> 32) ^ hash) as u32;
    if folded == 0 {
        1
    } else {
        folded
    }
}

pub(crate) fn derive_generation_from_handle(handle: &OpaqueFileHandle) -> u32 {
    fnv1a_nonzero_u32(
        handle
            .handle_type
            .to_le_bytes()
            .iter()
            .copied()
            .chain((handle.bytes.len() as u32).to_le_bytes().iter().copied())
            .chain(handle.bytes.iter().copied()),
    )
}

pub(crate) fn derive_fallback_base_generation(backing_dev: u64, backing_ino: u64) -> u32 {
    fnv1a_nonzero_u32(
        backing_dev
            .to_le_bytes()
            .iter()
            .copied()
            .chain(backing_ino.to_le_bytes().iter().copied()),
    )
}

pub(crate) fn derive_virtual_ino(backing_dev: u64, backing_ino: u64) -> u64 {
    const VIRTUAL_INO_MASK: u64 = 1u64 << 63;
    const VIRTUAL_INO_MIN: u64 = VIRTUAL_INO_MASK + 1;
    let hash = fnv1a_u64(
        b"vnode".iter().copied().chain(
            backing_dev
                .to_le_bytes()
                .iter()
                .copied()
                .chain(backing_ino.to_le_bytes().iter().copied()),
        ),
    );
    let candidate = hash | VIRTUAL_INO_MASK;
    if candidate < VIRTUAL_INO_MIN {
        VIRTUAL_INO_MIN
    } else {
        candidate
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::path::PathBuf;

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let suffix = format!(
            "toda-gen-{}-{}-{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let shm_dir = Path::new("/dev/shm").join(&suffix);
        if std::fs::create_dir(&shm_dir).is_ok() {
            return shm_dir;
        }
        let dir = std::env::temp_dir().join(&suffix);
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    #[test]
    fn fs_ioc_getversion_constant_matches_linux_uapi() {
        assert_eq!(FS_IOC_GETVERSION, 0x8008_7601);
    }

    #[test]
    fn derive_generation_from_handle_is_deterministic_nonzero_and_sensitive() {
        let h1 = OpaqueFileHandle {
            handle_type: 1,
            bytes: vec![0xaa, 0xbb, 0xcc, 0xdd],
        };
        let h2 = OpaqueFileHandle {
            handle_type: 2,
            bytes: vec![0xaa, 0xbb, 0xcc, 0xdd],
        };
        let h3 = OpaqueFileHandle {
            handle_type: 1,
            bytes: vec![0xaa, 0xbb, 0xcc, 0xde],
        };
        let g1 = derive_generation_from_handle(&h1);
        assert_ne!(g1, 0);
        assert_eq!(g1, derive_generation_from_handle(&h1));
        assert_ne!(g1, derive_generation_from_handle(&h2));
        assert_ne!(g1, derive_generation_from_handle(&h3));

        let b1 = derive_fallback_base_generation(10, 42);
        assert_ne!(b1, 0);
        assert_eq!(b1, derive_fallback_base_generation(10, 42));
        assert_ne!(b1, derive_fallback_base_generation(11, 42));
        assert_ne!(b1, derive_fallback_base_generation(10, 43));

        let v1 = derive_virtual_ino(20, 4);
        assert!(v1 > (1u64 << 63));
        assert_eq!(v1, derive_virtual_ino(20, 4));
        assert_ne!(v1, derive_virtual_ino(21, 4));
        assert_ne!(v1, derive_virtual_ino(20, 5));
    }

    #[test]
    fn inspect_path_handles_all_file_types_without_blocking() {
        let dir = temp_dir("types");
        let prober = IdentityProber::new();

        let reg = dir.join("regular");
        std::fs::write(&reg, b"hello").unwrap();
        let hard_link = dir.join("hard_link");
        std::fs::hard_link(&reg, &hard_link).unwrap();
        let subdir = dir.join("subdir");
        std::fs::create_dir(&subdir).unwrap();
        let link = dir.join("symlink");
        symlink(&reg, &link).unwrap();
        let dangling = dir.join("dangling");
        symlink(dir.join("missing"), &dangling).unwrap();
        let fifo = dir.join("fifo");
        nix::unistd::mkfifo(&fifo, stat::Mode::from_bits_truncate(0o600)).unwrap();
        let restricted = dir.join("restricted");
        std::fs::write(&restricted, b"secret").unwrap();
        std::fs::set_permissions(&restricted, std::fs::Permissions::from_mode(0o000)).unwrap();

        let reg_entry = prober.inspect_path(&reg).unwrap();
        let hl_entry = prober.inspect_path(&hard_link).unwrap();
        let fd = std::fs::File::open(&reg).unwrap();
        let fd_entry = prober.inspect_fd(fd.as_raw_fd()).unwrap();
        assert_eq!(reg_entry.stat.st_ino, hl_entry.stat.st_ino);
        assert_eq!(reg_entry.identity, hl_entry.identity);
        assert_eq!(reg_entry.identity, fd_entry.identity);

        let dir_entry = prober.inspect_path(&subdir).unwrap();
        assert_eq!(dir_entry.stat.st_mode & libc::S_IFMT, libc::S_IFDIR);

        let link_entry = prober.inspect_path(&link).unwrap();
        assert_eq!(link_entry.stat.st_mode & libc::S_IFMT, libc::S_IFLNK);

        let dangling_entry = prober.inspect_path(&dangling).unwrap();
        assert_eq!(dangling_entry.stat.st_mode & libc::S_IFMT, libc::S_IFLNK);

        let fifo_entry = prober.inspect_path(&fifo).unwrap();
        assert_eq!(fifo_entry.stat.st_mode & libc::S_IFMT, libc::S_IFIFO);

        let restricted_entry = prober.inspect_path(&restricted).unwrap();
        assert_eq!(restricted_entry.stat.st_mode & libc::S_IFMT, libc::S_IFREG);

        if matches!(reg_entry.identity, BackingIdentity::FileHandle(_)) {
            assert_ne!(reg_entry.identity, restricted_entry.identity);
            assert_ne!(reg_entry.identity, fifo_entry.identity);
        }

        std::fs::set_permissions(&restricted, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
