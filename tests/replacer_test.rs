use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::FileExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{ensure, Context, Result};
use toda::replacer::{Replacer, UnionReplacer};

const HELPER_MODE_ENV: &str = "TODA_REPLACER_TEST_HELPER";
const HELPER_DIR_A_ENV: &str = "TODA_REPLACER_DIR_A";
const HELPER_DIR_B_ENV: &str = "TODA_REPLACER_DIR_B";

static SIGURG_COUNT: AtomicUsize = AtomicUsize::new(0);

extern "C" fn handle_sigurg(_: libc::c_int) {
    SIGURG_COUNT.fetch_add(1, Ordering::Relaxed);
}

fn page_size() -> usize {
    unsafe { libc::sysconf(libc::_SC_PAGESIZE) as usize }
}

fn unique_test_root(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "toda-replacer-{name}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn read_marker_line(
    reader: &mut BufReader<std::process::ChildStdout>,
    prefix: &str,
) -> Result<String> {
    let mut line = String::new();
    loop {
        line.clear();
        let read = reader.read_line(&mut line)?;
        ensure!(read > 0, "helper closed stdout before emitting {prefix:?}");
        if let Some(rest) = line.trim().strip_prefix(prefix) {
            return Ok(rest.to_string());
        }
    }
}

fn spawn_helper(
    test_name: &str,
    mode: &str,
    dir_a: &Path,
    dir_b: &Path,
) -> Result<std::process::Child> {
    Command::new(std::env::current_exe()?)
        .args(["--exact", test_name, "--nocapture"])
        .env(HELPER_MODE_ENV, mode)
        .env(HELPER_DIR_A_ENV, dir_a)
        .env(HELPER_DIR_B_ENV, dir_b)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .context("spawn replacer test helper")
}

fn run_private_mapping_helper(dir_a: &Path, expected_clean_byte: u8) -> Result<()> {
    let page = page_size();
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir_a.join("private.bin"))?;

    // Map 4 pages over a 2-page file so pages 2..4 extend past EOF.
    let map_len = page * 4;
    let addr = unsafe {
        libc::mmap(
            ptr::null_mut(),
            map_len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE,
            file.as_raw_fd(),
            0,
        )
    };
    ensure!(addr != libc::MAP_FAILED, "mmap failed");
    ensure!(
        unsafe { libc::madvise(addr, map_len, libc::MADV_RANDOM) } == 0,
        "madvise(MADV_RANDOM) failed"
    );
    drop(file);

    // Dirty page 0 (COW), leave page 1 untouched (clean), and never touch pages 2..4 (past EOF).
    let marker = b"COW-DIRTY-PAGE-0";
    unsafe {
        ptr::copy_nonoverlapping(marker.as_ptr(), addr.cast::<u8>(), marker.len());
    }

    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "__TODA_READY__ {:x}", addr as usize)?;
    stdout.flush()?;

    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    ensure!(line.trim() == "CHECK", "unexpected command: {line:?}");

    let page0 = unsafe { std::slice::from_raw_parts(addr.cast::<u8>(), marker.len()) };
    ensure!(
        page0 == marker,
        "COW-modified page 0 was not preserved: {:?}",
        page0
    );

    let page1_first = unsafe { *addr.cast::<u8>().add(page) };
    ensure!(
        page1_first == expected_clean_byte,
        "untouched clean page 1 should read {:?}, got {:?}",
        expected_clean_byte as char,
        page1_first as char
    );

    unsafe {
        libc::munmap(addr, map_len);
    }
    writeln!(stdout, "__TODA_OK__")?;
    stdout.flush()?;
    Ok(())
}

fn run_sigurg_worker_helper(dir_a: &Path, dir_b: &Path) -> Result<()> {
    let page = page_size();
    let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
    sa.sa_sigaction = handle_sigurg as *const () as usize;
    sa.sa_flags = libc::SA_RESTART;
    ensure!(
        unsafe { libc::sigaction(libc::SIGURG, &sa, ptr::null_mut()) } == 0,
        "sigaction(SIGURG) failed"
    );

    let fd_file = OpenOptions::new().read(true).open(dir_a.join("fd.txt"))?;
    let shared_file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir_a.join("shared.bin"))?;
    let shared_addr = unsafe {
        libc::mmap(
            ptr::null_mut(),
            page,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            shared_file.as_raw_fd(),
            0,
        )
    };
    ensure!(shared_addr != libc::MAP_FAILED, "MAP_SHARED mmap failed");
    drop(shared_file);

    std::env::set_current_dir(dir_a.join("sub"))?;

    let stop = Arc::new(AtomicBool::new(false));
    let worker_tid = Arc::new(AtomicI32::new(0));

    let worker_stop = stop.clone();
    let worker_tid_set = worker_tid.clone();
    let worker = thread::spawn(move || {
        let tid = unsafe { libc::syscall(libc::SYS_gettid) as i32 };
        worker_tid_set.store(tid, Ordering::Release);
        while !worker_stop.load(Ordering::Acquire) {
            thread::sleep(Duration::from_micros(200));
        }
    });

    while worker_tid.load(Ordering::Acquire) == 0 {
        thread::yield_now();
    }
    let target_tid = worker_tid.load(Ordering::Acquire);
    let pid = std::process::id() as i32;

    let sender_stop = stop.clone();
    let sender = thread::spawn(move || {
        while !sender_stop.load(Ordering::Acquire) {
            unsafe {
                libc::syscall(libc::SYS_tgkill, pid, target_tid, libc::SIGURG);
            }
            thread::sleep(Duration::from_micros(100));
        }
    });

    while SIGURG_COUNT.load(Ordering::Relaxed) < 5 {
        thread::sleep(Duration::from_millis(1));
    }

    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "__TODA_READY__")?;
    stdout.flush()?;

    // Block main thread in read() while parent replaces references and worker receives SIGURG.
    let mut buf = [0u8; 6];
    std::io::stdin().read_exact(&mut buf)?;
    ensure!(&buf == b"CHECK\n", "unexpected command: {:?}", buf);

    let count_after = SIGURG_COUNT.load(Ordering::Relaxed);
    thread::sleep(Duration::from_millis(5));
    ensure!(
        SIGURG_COUNT.load(Ordering::Relaxed) >= count_after,
        "SIGURG delivery stopped after release"
    );

    let mut fd_bytes = [0u8; 6];
    fd_file.read_exact_at(&mut fd_bytes, 0)?;
    ensure!(
        &fd_bytes == b"from-b",
        "fd was not replaced: {:?}",
        String::from_utf8_lossy(&fd_bytes)
    );

    let cwd = std::env::current_dir()?;
    ensure!(
        cwd == dir_b.join("sub"),
        "cwd was not replaced: {}",
        cwd.display()
    );

    let shared_byte = unsafe { *shared_addr.cast::<u8>() };
    ensure!(
        shared_byte == b'T',
        "MAP_SHARED was not replaced: {:?}",
        shared_byte as char
    );

    stop.store(true, Ordering::Release);
    sender.join().unwrap();
    worker.join().unwrap();
    unsafe {
        libc::munmap(shared_addr, page);
    }
    writeln!(stdout, "__TODA_OK__")?;
    stdout.flush()?;
    Ok(())
}

#[test]
fn map_private_preserves_cow_and_skips_clean_and_past_eof_pages() -> Result<()> {
    if std::env::var(HELPER_MODE_ENV).as_deref() == Ok("private_map") {
        let dir_a = PathBuf::from(std::env::var_os(HELPER_DIR_A_ENV).unwrap());
        return run_private_mapping_helper(&dir_a, b'B');
    }

    let page = page_size();
    let root = TempDir(unique_test_root("private-map"));
    let dir_a = root.0.join("a");
    let dir_b = root.0.join("b");
    fs::create_dir_all(&dir_a)?;
    fs::create_dir_all(&dir_b)?;
    fs::write(dir_a.join("private.bin"), vec![b'A'; page * 2])?;
    fs::write(dir_b.join("private.bin"), vec![b'B'; page * 2])?;

    let mut child = spawn_helper(
        "map_private_preserves_cow_and_skips_clean_and_past_eof_pages",
        "private_map",
        &dir_a,
        &dir_b,
    )?;
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let addr_hex = read_marker_line(&mut reader, "__TODA_READY__ ")?;
    let map_addr = u64::from_str_radix(&addr_hex, 16)?;

    let mut replacer = UnionReplacer::default();
    let result = (|| -> Result<()> {
        replacer.prepare(&dir_a, &dir_b)?;
        replacer.run()?;
        replacer.commit()?;
        replacer.release()?;
        Ok(())
    })();
    if let Err(err) = result {
        let _ = replacer.rollback();
        let _ = replacer.release();
        let _ = child.kill();
        let _ = child.wait();
        return Err(err);
    }

    // Verify untouched page 1 was not faulted in as a resident anonymous page during replacement.
    let pagemap = fs::File::open(format!("/proc/{}/pagemap", child.id()))?;
    let mut entry = [0u8; 8];
    pagemap.read_exact_at(&mut entry, ((map_addr + page as u64) / page as u64) * 8)?;
    let bits = u64::from_ne_bytes(entry);
    ensure!(
        bits & (1 << 63) == 0,
        "untouched clean page 1 was unexpectedly faulted into memory (pagemap={bits:#x})"
    );

    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "CHECK")?;
    stdin.flush()?;

    read_marker_line(&mut reader, "__TODA_OK__")?;
    let status = child.wait()?;
    ensure!(status.success(), "helper failed with {status}");
    Ok(())
}

#[test]
fn replacement_succeeds_while_worker_thread_receives_sigurg() -> Result<()> {
    if std::env::var(HELPER_MODE_ENV).as_deref() == Ok("sigurg_worker") {
        let dir_a = PathBuf::from(std::env::var_os(HELPER_DIR_A_ENV).unwrap());
        let dir_b = PathBuf::from(std::env::var_os(HELPER_DIR_B_ENV).unwrap());
        return run_sigurg_worker_helper(&dir_a, &dir_b);
    }

    let page = page_size();
    let root = TempDir(unique_test_root("sigurg-worker"));
    let dir_a = root.0.join("a");
    let dir_b = root.0.join("b");
    fs::create_dir_all(dir_a.join("sub"))?;
    fs::create_dir_all(dir_b.join("sub"))?;
    fs::write(dir_a.join("fd.txt"), b"from-a")?;
    fs::write(dir_b.join("fd.txt"), b"from-b")?;
    fs::write(dir_a.join("shared.bin"), vec![b'S'; page])?;
    fs::write(dir_b.join("shared.bin"), vec![b'T'; page])?;

    let mut child = spawn_helper(
        "replacement_succeeds_while_worker_thread_receives_sigurg",
        "sigurg_worker",
        &dir_a,
        &dir_b,
    )?;
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    read_marker_line(&mut reader, "__TODA_READY__")?;

    // Give the main thread a brief moment to block in read() and the worker to be receiving SIGURG.
    thread::sleep(Duration::from_millis(20));

    let mut replacer = UnionReplacer::default();
    let result = (|| -> Result<()> {
        replacer.prepare(&dir_a, &dir_b)?;
        replacer.run()?;
        replacer.commit()?;
        replacer.release()?;
        Ok(())
    })();
    if let Err(err) = result {
        let _ = replacer.rollback();
        let _ = replacer.release();
        let _ = child.kill();
        let _ = child.wait();
        return Err(err);
    }

    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"CHECK\n")?;
    stdin.flush()?;

    read_marker_line(&mut reader, "__TODA_OK__")?;
    let status = child.wait()?;
    ensure!(status.success(), "helper failed with {status}");
    Ok(())
}

#[test]
fn mapping_rollback_restores_original_mapping() -> Result<()> {
    if std::env::var(HELPER_MODE_ENV).as_deref() == Ok("private_rollback") {
        let dir_a = PathBuf::from(std::env::var_os(HELPER_DIR_A_ENV).unwrap());
        return run_private_mapping_helper(&dir_a, b'A');
    }

    let page = page_size();
    let root = TempDir(unique_test_root("private-rollback"));
    let dir_a = root.0.join("a");
    let dir_b = root.0.join("b");
    fs::create_dir_all(&dir_a)?;
    fs::create_dir_all(&dir_b)?;
    fs::write(dir_a.join("private.bin"), vec![b'A'; page * 2])?;
    fs::write(dir_b.join("private.bin"), vec![b'B'; page * 2])?;

    let mut child = spawn_helper(
        "mapping_rollback_restores_original_mapping",
        "private_rollback",
        &dir_a,
        &dir_b,
    )?;
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let _addr_hex = read_marker_line(&mut reader, "__TODA_READY__ ")?;

    let mut replacer = UnionReplacer::default();
    let result = (|| -> Result<()> {
        replacer.prepare(&dir_a, &dir_b)?;
        replacer.run()?;
        replacer.rollback()?;
        replacer.release()?;
        Ok(())
    })();
    if let Err(err) = result {
        let _ = replacer.rollback();
        let _ = replacer.release();
        let _ = child.kill();
        let _ = child.wait();
        return Err(err);
    }

    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "CHECK")?;
    stdin.flush()?;

    read_marker_line(&mut reader, "__TODA_OK__")?;
    let status = child.wait()?;
    ensure!(status.success(), "helper failed with {status}");
    Ok(())
}

fn env_count(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn run_many_refs_helper(dir_a: &Path, dir_b: &Path) -> Result<()> {
    let page = page_size();
    let num_fds = env_count("TODA_BENCH_FDS", 128);
    let num_mmaps = env_count("TODA_BENCH_MMAPS", 256);

    let mut open_files = Vec::with_capacity(num_fds);
    for i in 0..num_fds {
        let f = OpenOptions::new()
            .read(true)
            .open(dir_a.join(format!("fd-{i}.txt")))?;
        open_files.push(f);
    }

    let mut maps: Vec<(*mut libc::c_void, bool)> = Vec::with_capacity(num_mmaps);
    for i in 0..num_mmaps {
        let shared = i % 4 == 0;
        let cow_ro = !shared && i == 1;
        let path = dir_a.join(format!("map-{i}.bin"));
        let file = OpenOptions::new().read(true).write(shared).open(&path)?;
        let (prot, flags) = if shared {
            (libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED)
        } else if cow_ro {
            (libc::PROT_READ | libc::PROT_WRITE, libc::MAP_PRIVATE)
        } else {
            (libc::PROT_READ, libc::MAP_PRIVATE)
        };
        let addr = unsafe { libc::mmap(ptr::null_mut(), page, prot, flags, file.as_raw_fd(), 0) };
        ensure!(addr != libc::MAP_FAILED, "mmap {i} failed");
        if cow_ro {
            unsafe {
                *addr.cast::<u8>() = b'C';
                ensure!(
                    libc::mprotect(addr, page, libc::PROT_READ) == 0,
                    "mprotect(PROT_READ) failed"
                );
            }
        }
        drop(file);
        maps.push((addr, cow_ro));
    }

    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "__TODA_READY__")?;
    stdout.flush()?;

    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    ensure!(line.trim() == "CHECK", "unexpected command: {line:?}");

    for (i, file) in open_files.iter().enumerate() {
        let mut buf = [0u8; 6];
        file.read_exact_at(&mut buf, 0)?;
        ensure!(
            &buf == b"from-b",
            "fd {i} was not replaced: {:?}",
            String::from_utf8_lossy(&buf)
        );
    }

    let self_maps = fs::read_to_string("/proc/self/maps")?;
    let expected_cow_path = dir_b.join("map-1.bin");
    let expected_cow_path_str = expected_cow_path.to_string_lossy();

    for (i, &(addr, cow_ro)) in maps.iter().enumerate() {
        let byte = unsafe { *addr.cast::<u8>() };
        let expected = if cow_ro { b'C' } else { b'B' };
        ensure!(
            byte == expected,
            "mapping {i} unexpected byte: expected {:?}, got {:?}",
            expected as char,
            byte as char
        );
        if cow_ro {
            let addr_val = addr as usize;
            let matched = self_maps.lines().find(|entry| {
                let Some(range) = entry.split_whitespace().next() else {
                    return false;
                };
                let Some((start, end)) = range.split_once('-') else {
                    return false;
                };
                let (Ok(s), Ok(e)) = (
                    usize::from_str_radix(start, 16),
                    usize::from_str_radix(end, 16),
                ) else {
                    return false;
                };
                addr_val >= s && addr_val < e
            });
            let entry = matched.context("dirty COW mapping not found in /proc/self/maps")?;
            let perms = entry.split_whitespace().nth(1).unwrap_or("");
            ensure!(
                perms == "r--p",
                "dirty COW mapping permissions were not restored to r--p: {entry}"
            );
            ensure!(
                entry.ends_with(expected_cow_path_str.as_ref()),
                "dirty COW mapping backing file was not replaced with {expected_cow_path_str}: {entry}"
            );
        }
    }

    for &(addr, _) in &maps {
        unsafe {
            libc::munmap(addr, page);
        }
    }
    writeln!(stdout, "__TODA_OK__")?;
    stdout.flush()?;
    Ok(())
}

#[test]
fn many_fds_and_mappings_replace_correctly() -> Result<()> {
    if std::env::var(HELPER_MODE_ENV).as_deref() == Ok("many_refs") {
        let dir_a = PathBuf::from(std::env::var_os(HELPER_DIR_A_ENV).unwrap());
        let dir_b = PathBuf::from(std::env::var_os(HELPER_DIR_B_ENV).unwrap());
        return run_many_refs_helper(&dir_a, &dir_b);
    }

    let page = page_size();
    let num_fds = env_count("TODA_BENCH_FDS", 128);
    let num_mmaps = env_count("TODA_BENCH_MMAPS", 256);

    let root = TempDir(unique_test_root("many-refs"));
    let dir_a = root.0.join("a");
    let dir_b = root.0.join("b");
    fs::create_dir_all(&dir_a)?;
    fs::create_dir_all(&dir_b)?;
    for i in 0..num_fds {
        fs::write(dir_a.join(format!("fd-{i}.txt")), b"from-a")?;
        fs::write(dir_b.join(format!("fd-{i}.txt")), b"from-b")?;
    }
    let page_a = vec![b'A'; page];
    let page_b = vec![b'B'; page];
    for i in 0..num_mmaps {
        fs::write(dir_a.join(format!("map-{i}.bin")), &page_a)?;
        fs::write(dir_b.join(format!("map-{i}.bin")), &page_b)?;
    }

    let mut child = spawn_helper(
        "many_fds_and_mappings_replace_correctly",
        "many_refs",
        &dir_a,
        &dir_b,
    )?;
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    read_marker_line(&mut reader, "__TODA_READY__")?;

    let fd_count_before = fs::read_dir(format!("/proc/{}/fd", child.id()))?.count();
    let mut fd_count_pre_commit = 0usize;

    let started = std::time::Instant::now();
    let mut replacer = UnionReplacer::default();
    let result = (|| -> Result<()> {
        replacer.prepare(&dir_a, &dir_b)?;
        replacer.run()?;
        fd_count_pre_commit = fs::read_dir(format!("/proc/{}/fd", child.id()))?.count();
        replacer.commit()?;
        replacer.release()?;
        Ok(())
    })();
    let elapsed = started.elapsed();
    if let Err(err) = result {
        let _ = replacer.rollback();
        let _ = replacer.release();
        let _ = child.kill();
        let _ = child.wait();
        return Err(err);
    }
    eprintln!(
        "replaced {num_fds} fds + {num_mmaps} mmaps in {:.3}s",
        elapsed.as_secs_f64()
    );

    // Before commit cleanup, only the per-FD backup and replacement descriptors (2 * num_fds)
    // should be open; mapping FDs must have been closed immediately after staging each mapping.
    let expected_pre_commit = fd_count_before + 2 * num_fds;
    ensure!(
        fd_count_pre_commit <= expected_pre_commit,
        "mapping FDs were retained until commit: before={fd_count_before}, pre_commit={fd_count_pre_commit}, expected<={expected_pre_commit}"
    );

    let fd_count_after = fs::read_dir(format!("/proc/{}/fd", child.id()))?.count();
    ensure!(
        fd_count_after == fd_count_before,
        "temporary fds leaked: before={fd_count_before}, after={fd_count_after}"
    );

    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "CHECK")?;
    stdin.flush()?;

    read_marker_line(&mut reader, "__TODA_OK__")?;
    let status = child.wait()?;
    ensure!(status.success(), "helper failed with {status}");
    Ok(())
}
