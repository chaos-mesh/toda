use std::collections::BTreeMap;
use std::convert::TryInto;
use std::ffi::CString;
use std::marker::PhantomData;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, ensure, Context, Result};
use procfs::process::{MMPermissions, Process};

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
compile_error!("toda process replacement requires Linux aarch64 or x86_64");
mod arch;

// Linux UAPI `struct ptrace_syscall_info` layout (x86_64 and aarch64).
const SYSCALL_INFO_SIZE: usize = 88;
const SYSCALL_INFO_OP_ENTRY: u8 = 1;
const SYSCALL_INFO_OP_EXIT: u8 = 2;
const SYSCALL_INFO_ENTRY_LEN: libc::c_long = 80;
const SYSCALL_INFO_EXIT_LEN: libc::c_long = 33;

fn request(op: libc::c_uint, pid: i32, addr: usize, data: usize) -> Result<libc::c_long> {
    unsafe {
        *libc::__errno_location() = 0;
    }
    let value = unsafe {
        libc::ptrace(
            op,
            pid,
            addr as *mut libc::c_void,
            data as *mut libc::c_void,
        )
    };
    let error = std::io::Error::last_os_error();
    if value == -1 && error.raw_os_error() != Some(0) {
        return Err(error).with_context(|| format!("ptrace request {op:#x} for thread {pid}"));
    }
    Ok(value)
}

fn regset<T>(pid: i32, op: libc::c_uint, kind: usize, value: &mut T) -> Result<()> {
    let mut io = libc::iovec {
        iov_base: (value as *mut T).cast(),
        iov_len: std::mem::size_of::<T>(),
    };
    request(op, pid, kind, &mut io as *mut _ as usize)?;
    ensure!(
        io.iov_len == std::mem::size_of::<T>(),
        "unexpected register ABI for thread {pid}"
    );
    Ok(())
}

fn current_tid() -> i32 {
    unsafe { libc::syscall(libc::SYS_gettid) as i32 }
}

fn gone(pid: i32) -> bool {
    match Process::new(pid).and_then(|p| p.stat()) {
        Ok(stat) => matches!(stat.state, 'Z' | 'X' | 'x'),
        Err(procfs::ProcError::NotFound(_)) => true,
        Err(_) => false,
    }
}

#[derive(Debug)]
enum WaitEvent {
    Stopped(i32),
    Exited(i32),
}

fn wait_event(pid: i32) -> Result<WaitEvent> {
    const FAST_YIELDS: u32 = 64;
    const INITIAL_SLEEP_US: u64 = 50;
    const MAX_SLEEP_US: u64 = 1000;

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut polls = 0u32;
    let mut sleep_us = INITIAL_SLEEP_US;
    loop {
        let mut status = 0;
        let result = unsafe { libc::waitpid(pid, &mut status, libc::__WALL | libc::WNOHANG) };
        if result == pid {
            if libc::WIFSTOPPED(status) {
                return Ok(WaitEvent::Stopped(status));
            }
            if libc::WIFEXITED(status) || libc::WIFSIGNALED(status) {
                return Ok(WaitEvent::Exited(status));
            }
            bail!("unexpected waitpid status {status:#x} for thread {pid}");
        }
        if result < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ECHILD) && gone(pid) {
                return Ok(WaitEvent::Exited(0));
            }
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error.into());
            }
        }
        ensure!(
            Instant::now() < deadline,
            "timed out waiting for stopped thread {pid}"
        );
        polls = polls.saturating_add(1);
        if polls <= FAST_YIELDS {
            std::thread::yield_now();
        } else {
            std::thread::sleep(Duration::from_micros(sleep_us));
            sleep_us = (sleep_us * 2).min(MAX_SLEEP_US);
        }
    }
}

fn wait_stop(pid: i32) -> Result<i32> {
    match wait_event(pid)? {
        WaitEvent::Stopped(status) => Ok(status),
        WaitEvent::Exited(status) => {
            bail!("thread {pid} exited while traced (status {status:#x})")
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopKind {
    Running,
    EventStop,
    SignalDelivery,
    GroupStop,
    CloneEvent,
    OtherEvent,
}

fn classify_stop(status: i32) -> (StopKind, i32) {
    let event = status >> 16;
    let sig = libc::WSTOPSIG(status);
    match event {
        0 => (StopKind::SignalDelivery, sig),
        libc::PTRACE_EVENT_STOP => {
            if sig == libc::SIGTRAP {
                (StopKind::EventStop, 0)
            } else {
                (StopKind::GroupStop, 0)
            }
        }
        libc::PTRACE_EVENT_CLONE => (StopKind::CloneEvent, 0),
        _ => (StopKind::OtherEvent, 0),
    }
}

#[derive(Debug)]
struct Thread {
    stopped: bool,
    signal: i32,
    stop: StopKind,
}

#[derive(Debug)]
struct Patch {
    words: Vec<(u64, u64)>,
}

impl Patch {
    fn read(pid: i32, address: u64) -> Result<Self> {
        let mut patch = Self { words: Vec::new() };
        let end = address + arch::SYSCALL.len() as u64;
        for base in ((address & !7)..((end + 7) & !7)).step_by(8) {
            let original = request(libc::PTRACE_PEEKDATA, pid, base as usize, 0)? as u64;
            patch.words.push((base, original));
        }
        Ok(patch)
    }

    fn install(&self, pid: i32, address: u64) -> Result<()> {
        for &(base, original) in &self.words {
            let mut bytes = original.to_ne_bytes();
            for (i, byte) in arch::SYSCALL.iter().enumerate() {
                let at = address + i as u64;
                if (base..base + 8).contains(&at) {
                    bytes[(at - base) as usize] = *byte;
                }
            }
            request(
                libc::PTRACE_POKEDATA,
                pid,
                base as usize,
                u64::from_ne_bytes(bytes) as usize,
            )?;
        }
        Ok(())
    }

    fn restore(&self, pid: i32) -> Result<()> {
        for &(address, word) in &self.words {
            request(libc::PTRACE_POKEDATA, pid, address as usize, word as usize)?;
        }
        Ok(())
    }
}

#[derive(Debug)]
enum Resume {
    Initial,
    Entry {
        registers: Box<arch::Registers>,
        number: u64,
    },
}

#[derive(Debug, PartialEq)]
enum Restoration {
    Pending,
    ExecutionRestored,
    Complete,
}

#[derive(Debug)]
struct Runner {
    initial: arch::Registers,
    mask: u64,
    resume: Resume,
    site: u64,
    patch: Option<Patch>,
    ready: bool,
    restoration: Restoration,
}

/// Owns every traced thread and any unfinished remote execution until explicit release.
#[derive(Debug)]
pub struct TracedProcess {
    pub pid: i32,
    threads: BTreeMap<i32, Thread>,
    runner: Option<Runner>,
    releasing: bool,
    scratch: Vec<(u64, u64)>,
    _main_thread: PhantomData<Rc<()>>,
}

impl TracedProcess {
    pub(crate) fn new(pid: i32) -> Self {
        Self {
            pid,
            threads: BTreeMap::new(),
            runner: None,
            releasing: false,
            scratch: Vec::new(),
            _main_thread: PhantomData,
        }
    }

    pub(crate) fn acquire(&mut self) -> Result<()> {
        for _ in 0..32 {
            let tids: Vec<_> = Process::new(self.pid)?
                .tasks()?
                .map(|t| t.map(|t| t.tid))
                .collect::<std::result::Result<_, _>>()?;
            for tid in tids {
                if self.threads.contains_key(&tid) || gone(tid) {
                    continue;
                }
                let options = libc::PTRACE_O_TRACESYSGOOD | libc::PTRACE_O_TRACECLONE;
                if let Err(error) = request(libc::PTRACE_SEIZE, tid, 0, options as usize) {
                    if gone(tid) {
                        continue;
                    }
                    // A clone can be owned before its parent's clone event is consumed.
                    let owned = Process::new(tid)?.status()?.tracerpid == current_tid();
                    if !owned {
                        return Err(error);
                    }
                }
                self.threads.insert(
                    tid,
                    Thread {
                        stopped: false,
                        signal: 0,
                        stop: StopKind::Running,
                    },
                );
                if let Err(error) = request(libc::PTRACE_INTERRUPT, tid, 0, 0) {
                    if !gone(tid)
                        && error
                            .downcast_ref::<std::io::Error>()
                            .and_then(|e| e.raw_os_error())
                            != Some(libc::EIO)
                    {
                        return Err(error);
                    }
                }
            }
            let pending: Vec<_> = self
                .threads
                .iter()
                .filter(|(_, t)| !t.stopped)
                .map(|(&tid, _)| tid)
                .collect();
            for tid in pending {
                if gone(tid) {
                    self.threads.remove(&tid);
                    continue;
                }
                let status = match wait_event(tid)? {
                    WaitEvent::Stopped(status) => status,
                    WaitEvent::Exited(_) => {
                        self.threads.remove(&tid);
                        ensure!(
                            tid != self.pid,
                            "process leader {} exited while attaching",
                            self.pid
                        );
                        continue;
                    }
                };
                let (stop, signal) = classify_stop(status);
                {
                    let thread = self.threads.get_mut(&tid).unwrap();
                    thread.stopped = true;
                    thread.stop = stop;
                    thread.signal = signal;
                }
                if stop == StopKind::CloneEvent {
                    let mut child = 0u64;
                    request(
                        libc::PTRACE_GETEVENTMSG,
                        tid,
                        0,
                        &mut child as *mut _ as usize,
                    )?;
                    self.threads.entry(child as i32).or_insert(Thread {
                        stopped: false,
                        signal: 0,
                        stop: StopKind::Running,
                    });
                }
                ensure!(
                    stop != StopKind::OtherEvent,
                    "unsupported ptrace event {} for {tid}",
                    status >> 16
                );
            }
            if self.reconcile().is_ok() {
                ensure!(
                    self.threads.contains_key(&self.pid),
                    "process leader disappeared"
                );
                return Ok(());
            }
        }
        bail!("thread membership did not stabilize for {}", self.pid)
    }

    pub(crate) fn reconcile(&self) -> Result<()> {
        for task in Process::new(self.pid)?.tasks()? {
            let task = task?;
            if gone(task.tid) {
                continue;
            }
            let owned = self.threads.get(&task.tid).is_some_and(|t| t.stopped);
            let status = Process::new(task.tid)?.status()?;
            ensure!(
                owned && status.tracerpid == current_tid() && status.state.starts_with('t'),
                "live thread {} is not owned and stopped",
                task.tid
            );
        }
        Ok(())
    }

    pub(crate) fn prepare_runner(&mut self, excluded: &[(u64, u64)]) -> Result<()> {
        self.reconcile()?;
        let mut executable = std::fs::File::open(format!("/proc/{}/exe", self.pid))?;
        let mut elf = [0u8; 20];
        std::io::Read::read_exact(&mut executable, &mut elf)?;
        #[cfg(target_arch = "aarch64")]
        let machine = 183;
        #[cfg(target_arch = "x86_64")]
        let machine = 62;
        ensure!(
            &elf[..4] == b"\x7fELF"
                && elf[4] == 2
                && elf[5] == 1
                && u16::from_le_bytes([elf[18], elf[19]]) == machine,
            "only native 64-bit ELF targets are supported"
        );
        ensure!(
            self.threads.values().all(|t| t.stop != StopKind::GroupStop),
            "group stop is unsupported during replacement"
        );
        let leader = self
            .threads
            .get(&self.pid)
            .ok_or_else(|| anyhow!("process leader {} is not traced", self.pid))?;
        ensure!(
            leader.stop == StopKind::EventStop && leader.signal == 0,
            "runner thread {} stopped in {:?} (signal {}); cannot inject syscalls",
            self.pid,
            leader.stop,
            leader.signal
        );
        let initial = arch::get(self.pid)?;
        let pc = arch::pc(&initial);
        let overlaps = |start: u64, end: u64| excluded.iter().any(|&(a, b)| start < b && a < end);
        let site = Process::new(self.pid)?
            .maps()?
            .into_iter()
            .find_map(|map| {
                let start = (map.address.0 + 7) & !7;
                (map.perms.contains(MMPermissions::EXECUTE)
                    && map.perms.contains(MMPermissions::PRIVATE)
                    && start + 8 <= map.address.1
                    && !overlaps(start, start + 8))
                .then_some(start)
            })
            .ok_or_else(|| anyhow!("no executable syscall bridge outside replacement mappings"))?;
        let mut instruction = vec![0u8; arch::SYSCALL.len()];
        self.read_memory(pc, &mut instruction)?;
        let at_syscall = instruction == arch::SYSCALL;
        let restarting = arch::restart_at_previous_instruction(&initial);
        // Probe kernel support for PTRACE_GET_SYSCALL_INFO (Linux >= 5.3) before mutating state.
        let mut syscall_info = [0u8; SYSCALL_INFO_SIZE];
        request(
            libc::PTRACE_GET_SYSCALL_INFO,
            self.pid,
            syscall_info.len(),
            syscall_info.as_mut_ptr() as usize,
        )?;
        let patch = Patch::read(self.pid, site)?;
        let mask = arch::block_signals(self.pid)?;
        self.runner = Some(Runner {
            initial,
            mask,
            resume: Resume::Initial,
            site,
            patch: None,
            ready: false,
            restoration: Restoration::Pending,
        });
        if at_syscall || restarting {
            let expected = if restarting {
                pc
            } else {
                pc + arch::SYSCALL.len() as u64
            };
            self.advance()?;
            let (number, registers) = self.syscall_stop(SYSCALL_INFO_OP_ENTRY, expected)?;
            self.runner.as_mut().unwrap().resume = Resume::Entry {
                registers: Box::new(registers),
                number,
            };
            arch::substitute(self.pid, registers, libc::SYS_getpid as u64)?;
            self.advance()?;
            let (_, exit_regs) = self.syscall_stop(SYSCALL_INFO_OP_EXIT, expected)?;
            ensure!(
                arch::result(&exit_regs) == i64::from(self.pid),
                "bootstrap getpid returned wrong process"
            );
        }
        self.runner.as_mut().unwrap().ready = true;
        self.runner.as_mut().unwrap().patch = Some(patch);
        self.runner
            .as_ref()
            .unwrap()
            .patch
            .as_ref()
            .unwrap()
            .install(self.pid, site)?;
        Ok(())
    }

    fn advance(&mut self) -> Result<()> {
        request(libc::PTRACE_SYSCALL, self.pid, 0, 0)?;
        self.threads.get_mut(&self.pid).unwrap().stopped = false;
        let status = match wait_stop(self.pid) {
            Ok(status) => status,
            Err(error) => {
                let _ = request(libc::PTRACE_INTERRUPT, self.pid, 0, 0);
                if wait_stop(self.pid).is_ok() {
                    self.threads.get_mut(&self.pid).unwrap().stopped = true;
                }
                if let Some(runner) = &mut self.runner {
                    runner.ready = false;
                }
                return Err(error);
            }
        };
        self.threads.get_mut(&self.pid).unwrap().stopped = true;
        if libc::WSTOPSIG(status) != (libc::SIGTRAP | 0x80) || status >> 16 != 0 {
            if let Some(runner) = &mut self.runner {
                runner.ready = false;
            }
            bail!(
                "unexpected remote syscall stop {status:#x} for {}",
                self.pid
            );
        }
        Ok(())
    }

    fn syscall_stop(&mut self, op: u8, pc: u64) -> Result<(u64, arch::Registers)> {
        let result = self.inspect_syscall_stop(op, pc);
        if result.is_err() {
            if let Some(runner) = &mut self.runner {
                runner.ready = false;
            }
        }
        result
    }

    fn inspect_syscall_stop(&self, op: u8, pc: u64) -> Result<(u64, arch::Registers)> {
        let mut bytes = [0u8; SYSCALL_INFO_SIZE];
        let len = request(
            libc::PTRACE_GET_SYSCALL_INFO,
            self.pid,
            bytes.len(),
            bytes.as_mut_ptr() as usize,
        )?;
        let min_len = if op == SYSCALL_INFO_OP_ENTRY {
            SYSCALL_INFO_ENTRY_LEN
        } else {
            SYSCALL_INFO_EXIT_LEN
        };
        ensure!(
            len >= min_len && bytes[0] == op,
            "expected syscall stop {op}, got {} (length {len})",
            bytes[0]
        );
        ensure!(
            u32::from_ne_bytes(bytes[4..8].try_into().unwrap()) == arch::AUDIT_ARCH,
            "unexpected syscall ABI"
        );
        let regs = arch::get(self.pid)?;
        ensure!(
            u64::from_ne_bytes(bytes[8..16].try_into().unwrap()) == pc && arch::pc(&regs) == pc,
            "unexpected syscall program counter"
        );
        Ok((u64::from_ne_bytes(bytes[24..32].try_into().unwrap()), regs))
    }

    fn syscall(&mut self, number: libc::c_long, args: [u64; 6]) -> Result<u64> {
        let runner = self
            .runner
            .as_ref()
            .ok_or_else(|| anyhow!("syscall runner is unprepared"))?;
        ensure!(
            runner.ready && runner.restoration == Restoration::Pending && !self.releasing,
            "syscall runner requires recovery"
        );
        let mut regs = runner.initial;
        let site = runner.site;
        arch::set_pc(&mut regs, site);
        arch::call(&mut regs, number as u64, args);
        arch::set(self.pid, regs)?;
        self.runner.as_mut().unwrap().ready = false;
        arch::syscall_number(self.pid, -1)?;
        self.advance()?;
        ensure!(
            self.syscall_stop(SYSCALL_INFO_OP_ENTRY, site + arch::SYSCALL.len() as u64)?
                .0
                == number as u64,
            "unexpected remote syscall number"
        );
        self.advance()?;
        let (_, exit_regs) =
            self.syscall_stop(SYSCALL_INFO_OP_EXIT, site + arch::SYSCALL.len() as u64)?;
        self.runner.as_mut().unwrap().ready = true;
        let result = arch::result(&exit_regs);
        if (-4095..0).contains(&result) {
            return Err(std::io::Error::from_raw_os_error(-result as i32))
                .with_context(|| format!("remote syscall {number} in process {}", self.pid));
        }
        Ok(result as u64)
    }

    pub(crate) fn release(&mut self) -> Result<()> {
        if self.threads.keys().all(|&tid| gone(tid)) {
            self.threads.clear();
            self.runner = None;
            self.scratch.clear();
            return Ok(());
        }
        while let Some(&(address, length)) = self.scratch.last() {
            self.unmap(address, length)?;
            self.scratch.pop();
        }
        if let Some(runner) = &self.runner {
            if runner.restoration == Restoration::Pending {
                ensure!(
                    runner.ready,
                    "remote execution state remains uncertain for {}",
                    self.pid
                );
                if let Some(patch) = &runner.patch {
                    patch.restore(self.pid)?;
                }
                let initial = runner.initial;
                match &runner.resume {
                    Resume::Initial => {
                        arch::set(self.pid, initial)?;
                        arch::syscall_number(self.pid, -1)?;
                    }
                    Resume::Entry { registers, number } => {
                        let registers = **registers;
                        let number = *number;
                        let pc = arch::pc(&registers);
                        arch::set(self.pid, arch::replay(registers, &initial))?;
                        arch::syscall_number(self.pid, -1)?;
                        self.runner.as_mut().unwrap().ready = false;
                        self.advance()?;
                        ensure!(
                            self.syscall_stop(SYSCALL_INFO_OP_ENTRY, pc)?.0 == number,
                            "restored syscall number differs"
                        );
                    }
                }
                self.runner.as_mut().unwrap().restoration = Restoration::ExecutionRestored;
            }
        }
        if let Some(runner) = &mut self.runner {
            if runner.restoration == Restoration::ExecutionRestored {
                arch::restore_signals(self.pid, runner.mask)?;
                runner.restoration = Restoration::Complete;
            }
        }
        self.releasing = true;
        while let Some(&tid) = self.threads.keys().next() {
            if gone(tid) {
                self.threads.remove(&tid);
                continue;
            }
            if !self.threads[&tid].stopped {
                let _ = request(libc::PTRACE_INTERRUPT, tid, 0, 0);
                match wait_event(tid)? {
                    WaitEvent::Exited(_) => {
                        self.threads.remove(&tid);
                        continue;
                    }
                    WaitEvent::Stopped(status) => {
                        let (stop, signal) = classify_stop(status);
                        {
                            let thread = self.threads.get_mut(&tid).unwrap();
                            thread.stopped = true;
                            thread.stop = stop;
                            thread.signal = signal;
                        }
                        if stop == StopKind::CloneEvent {
                            let mut child = 0u64;
                            if request(
                                libc::PTRACE_GETEVENTMSG,
                                tid,
                                0,
                                &mut child as *mut _ as usize,
                            )
                            .is_ok()
                            {
                                self.threads.entry(child as i32).or_insert(Thread {
                                    stopped: false,
                                    signal: 0,
                                    stop: StopKind::Running,
                                });
                            }
                        }
                    }
                }
            }
            let signal = self.threads[&tid].signal;
            if let Err(error) = request(libc::PTRACE_DETACH, tid, 0, signal as usize) {
                if !gone(tid) {
                    return Err(error);
                }
            }
            self.threads.remove(&tid);
        }
        Ok(())
    }

    pub(crate) fn is_gone(&self) -> bool {
        self.threads.keys().all(|&tid| gone(tid))
    }

    pub(crate) fn is_released(&self) -> bool {
        self.threads.is_empty()
    }

    pub fn read_memory(&self, address: u64, bytes: &mut [u8]) -> Result<()> {
        let mut offset = 0;
        while offset < bytes.len() {
            let local = libc::iovec {
                iov_base: bytes[offset..].as_mut_ptr().cast(),
                iov_len: bytes.len() - offset,
            };
            let remote = libc::iovec {
                iov_base: (address + offset as u64) as *mut _,
                iov_len: local.iov_len,
            };
            let read = unsafe { libc::process_vm_readv(self.pid, &local, 1, &remote, 1, 0) };
            ensure!(
                read > 0,
                "read remote memory at {:#x}: {}",
                address + offset as u64,
                std::io::Error::last_os_error()
            );
            offset += read as usize;
        }
        Ok(())
    }

    pub fn write_mem(&self, address: u64, bytes: &[u8]) -> Result<()> {
        let mut offset = 0;
        while offset < bytes.len() {
            let local = libc::iovec {
                iov_base: bytes[offset..].as_ptr() as *mut _,
                iov_len: bytes.len() - offset,
            };
            let remote = libc::iovec {
                iov_base: (address + offset as u64) as *mut _,
                iov_len: local.iov_len,
            };
            let written = unsafe { libc::process_vm_writev(self.pid, &local, 1, &remote, 1, 0) };
            ensure!(
                written > 0,
                "write remote memory at {:#x}: {}",
                address + offset as u64,
                std::io::Error::last_os_error()
            );
            offset += written as usize;
        }
        Ok(())
    }

    fn ensure_scratch(&mut self, needed: u64) -> Result<u64> {
        if let Some(&(address, capacity)) = self.scratch.last() {
            if capacity >= needed {
                return Ok(address);
            }
        }
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) as u64 }.max(4096);
        let size = needed.max(page);
        let address = self.map(
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            u64::MAX,
            0,
        )?;
        self.scratch.push((address, size));
        Ok(address)
    }

    pub(crate) fn open(&mut self, path: &Path, flags: i32) -> Result<u64> {
        let path = CString::new(path.as_os_str().as_bytes())?;
        let bytes = path.as_bytes_with_nul();
        let address = self.ensure_scratch(bytes.len() as u64)?;
        self.write_mem(address, bytes)?;
        self.syscall(
            libc::SYS_openat,
            [libc::AT_FDCWD as u64, address, flags as u64, 0, 0, 0],
        )
    }

    pub(crate) fn close(&mut self, fd: u64) -> Result<()> {
        self.syscall(libc::SYS_close, [fd, 0, 0, 0, 0, 0])
            .map(|_| ())
    }
    pub(crate) fn fcntl(&mut self, fd: u64, op: i32, arg: u64) -> Result<u64> {
        self.syscall(libc::SYS_fcntl, [fd, op as u64, arg, 0, 0, 0])
    }
    pub(crate) fn seek(&mut self, fd: u64, offset: u64, whence: i32) -> Result<u64> {
        self.syscall(libc::SYS_lseek, [fd, offset, whence as u64, 0, 0, 0])
    }
    pub(crate) fn duplicate_to(&mut self, from: u64, to: u64, cloexec: bool) -> Result<()> {
        self.syscall(
            libc::SYS_dup3,
            [
                from,
                to,
                if cloexec { libc::O_CLOEXEC as u64 } else { 0 },
                0,
                0,
                0,
            ],
        )
        .map(|_| ())
    }
    pub(crate) fn fchdir(&mut self, fd: u64) -> Result<()> {
        self.syscall(libc::SYS_fchdir, [fd, 0, 0, 0, 0, 0])
            .map(|_| ())
    }
    pub(crate) fn map(
        &mut self,
        length: u64,
        prot: i32,
        flags: i32,
        fd: u64,
        offset: u64,
    ) -> Result<u64> {
        self.syscall(
            libc::SYS_mmap,
            [0, length, prot as u64, flags as u64, fd, offset],
        )
    }
    pub(crate) fn unmap(&mut self, address: u64, length: u64) -> Result<()> {
        self.syscall(libc::SYS_munmap, [address, length, 0, 0, 0, 0])
            .map(|_| ())
    }
    pub(crate) fn protect(&mut self, address: u64, length: u64, prot: i32) -> Result<()> {
        self.syscall(libc::SYS_mprotect, [address, length, prot as u64, 0, 0, 0])
            .map(|_| ())
    }
    pub(crate) fn remap(
        &mut self,
        address: u64,
        length: u64,
        flags: i32,
        destination: u64,
    ) -> Result<u64> {
        self.syscall(
            libc::SYS_mremap,
            [address, length, length, flags as u64, destination, 0],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stop_status(sig: i32, event: i32) -> i32 {
        (event << 16) | (sig << 8) | 0x7f
    }

    #[test]
    fn classify_stop_distinguishes_events_signals_and_group_stops() {
        assert_eq!(
            classify_stop(stop_status(libc::SIGTRAP, libc::PTRACE_EVENT_STOP)),
            (StopKind::EventStop, 0)
        );
        assert_eq!(
            classify_stop(stop_status(libc::SIGSTOP, libc::PTRACE_EVENT_STOP)),
            (StopKind::GroupStop, 0)
        );
        assert_eq!(
            classify_stop(stop_status(libc::SIGURG, 0)),
            (StopKind::SignalDelivery, libc::SIGURG)
        );
        assert_eq!(
            classify_stop(stop_status(libc::SIGTRAP, libc::PTRACE_EVENT_CLONE)),
            (StopKind::CloneEvent, 0)
        );
        assert_eq!(
            classify_stop(stop_status(libc::SIGTRAP, libc::PTRACE_EVENT_EXEC)),
            (StopKind::OtherEvent, 0)
        );
    }
}
