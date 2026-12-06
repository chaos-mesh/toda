use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{symlink, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use nix::mount::{mount, MsFlags};
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use procfs::process::{MountInfo, Process};
use serde_json::{json, Value};
use toda::mount_injector::MountInjector;

#[test]
#[ignore = "requires Linux CAP_SYS_ADMIN, unshare, and /dev/fuse in a disposable environment"]
fn fuse_mount_failure_restores_original_mount_and_io() -> Result<()> {
    in_mount_namespace(
        "fuse_mount_failure_restores_original_mount_and_io",
        verify_mount_failure_rollback,
    )
}

fn verify_mount_failure_rollback(root: &Path) -> Result<()> {
    let target = root.join("target");
    let backing = root.join("__chaosfs__target__");
    fs::create_dir(&target)?;
    mount::<str, _, str, str>(
        Some("tmpfs"),
        &target,
        Some("tmpfs"),
        MsFlags::empty(),
        None,
    )
    .context("mount the original tmpfs fixture")?;

    let original_mount_id = mount_at(&target)?.expect("tmpfs is mounted").mnt_id;
    let original_device = fs::metadata(&target)?.dev();
    let file_path = target.join("existing");
    fs::write(&file_path, b"original contents")?;
    let mut held_file = OpenOptions::new().read(true).write(true).open(&file_path)?;
    let original_file = held_file.metadata()?;
    assert_eq!(fs::read(&file_path)?, b"original contents");

    mount::<_, _, str, str>(
        Some(Path::new("/dev/null")),
        Path::new("/dev/fuse"),
        None,
        MsFlags::MS_BIND,
        None,
    )
    .context("replace /dev/fuse only in the private mount namespace")?;

    let mut injection = MountInjector::create_injection(&target, vec![])?;
    let error = match injection.mount() {
        Ok(_) => panic!("invalid FUSE device unexpectedly allowed a mount"),
        Err(error) => error,
    };
    assert!(
        error.downcast_ref::<std::io::Error>().is_some(),
        "expected a FUSE setup I/O error, not an early mount-move failure: {:#}",
        error
    );

    assert_eq!(
        mount_at(&target)?.map(|entry| entry.mnt_id),
        Some(original_mount_id),
        "the original mount must be restored after FUSE setup fails"
    );
    assert_eq!(fs::metadata(&target)?.dev(), original_device);
    assert!(mount_at(&backing)?.is_none(), "backing mount remains");

    let restored_file = fs::metadata(&file_path)?;
    assert_eq!(restored_file.dev(), original_file.dev());
    assert_eq!(restored_file.ino(), original_file.ino());
    assert_eq!(fs::read(&file_path)?, b"original contents");
    let mut contents = String::new();
    held_file.read_to_string(&mut contents)?;
    assert_eq!(contents, "original contents");

    let held_contents = b"held descriptor";
    held_file.seek(SeekFrom::Start(0))?;
    held_file.write_all(held_contents)?;
    held_file.set_len(held_contents.len() as u64)?;
    assert_eq!(fs::read(&file_path)?, held_contents);
    fs::write(&file_path, b"fresh descriptor")?;
    held_file.seek(SeekFrom::Start(0))?;
    contents.clear();
    held_file.read_to_string(&mut contents)?;
    assert_eq!(contents, "fresh descriptor");

    let new_file = target.join("new");
    fs::write(&new_file, b"new contents")?;
    assert_eq!(fs::read(&new_file)?, b"new contents");
    fs::write(&new_file, b"updated contents")?;
    assert_eq!(fs::read(&new_file)?, b"updated contents");
    assert_eq!(fs::metadata(&new_file)?.dev(), original_device);
    Ok(())
}

#[test]
#[ignore = "requires Linux CAP_SYS_ADMIN, unshare, and /dev/fuse in a disposable environment"]
fn recovery_removes_empty_backing_directory() -> Result<()> {
    in_mount_namespace("recovery_removes_empty_backing_directory", |root| {
        verify_recovery_cleanup(root, false)
    })
}

#[test]
#[ignore = "requires Linux CAP_SYS_ADMIN, unshare, and /dev/fuse in a disposable environment"]
fn recovery_preserves_nonempty_backing_directory() -> Result<()> {
    in_mount_namespace("recovery_preserves_nonempty_backing_directory", |root| {
        verify_recovery_cleanup(root, true)
    })
}

fn verify_recovery_cleanup(root: &Path, nonempty_backing: bool) -> Result<()> {
    let target = root.join("target");
    let backing = root.join("__chaosfs__target__");
    fs::create_dir(&target)?;
    mount::<str, _, str, str>(
        Some("tmpfs"),
        &target,
        Some("tmpfs"),
        MsFlags::empty(),
        None,
    )?;
    let original_mount_id = mount_at(&target)?.expect("tmpfs is mounted").mnt_id;
    let original_device = fs::metadata(&target)?.dev();
    let file_path = target.join("existing");
    fs::write(&file_path, b"original contents")?;
    let mut held_file = OpenOptions::new().read(true).write(true).open(&file_path)?;
    let original_file = held_file.metadata()?;
    if nonempty_backing {
        fs::create_dir(&backing)?;
        fs::write(backing.join("keep"), b"pre-existing contents")?;
    }

    let mut injection = MountInjector::create_injection(&target, vec![])?;
    let guard = injection.mount()?;
    guard.enable_injection();
    assert!(backing.is_dir());
    assert_eq!(fs::read(&file_path)?, b"original contents");
    fs::write(&file_path, b"through FUSE")?;
    let waiting = PathBuf::from(format!(
        "/sys/fs/fuse/connections/{}/waiting",
        nix::sys::stat::minor(fs::metadata(&target)?.dev())
    ));
    guard.disable_injection();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while fs::read_to_string(&waiting)?.trim() != "0" {
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "FUSE replies did not drain"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    guard.recover_mount()?;

    assert_eq!(
        mount_at(&target)?.map(|entry| entry.mnt_id),
        Some(original_mount_id)
    );
    assert_eq!(fs::metadata(&target)?.dev(), original_device);
    assert!(mount_at(&backing)?.is_none(), "backing mount remains");
    assert_eq!(fs::metadata(&file_path)?.ino(), original_file.ino());
    assert_eq!(fs::read(&file_path)?, b"through FUSE");
    fs::write(&file_path, b"restored contents")?;
    held_file.seek(SeekFrom::Start(0))?;
    let mut contents = String::new();
    held_file.read_to_string(&mut contents)?;
    assert_eq!(contents, "restored contents");
    if nonempty_backing {
        assert_eq!(fs::read(backing.join("keep"))?, b"pre-existing contents");
    } else {
        assert!(
            !backing.exists(),
            "empty backing directory remains after recovery"
        );
    }
    Ok(())
}

#[test]
#[ignore = "requires Linux CAP_SYS_ADMIN, unshare, and /dev/fuse in a disposable environment"]
fn cli_matches_write_rule_under_symlinked_mount_path() -> Result<()> {
    in_mount_namespace(
        "cli_matches_write_rule_under_symlinked_mount_path",
        verify_symlinked_mount_rule,
    )
}

fn verify_symlinked_mount_rule(root: &Path) -> Result<()> {
    let target = root.join("target");
    fs::create_dir(&target)?;
    mount::<str, _, str, str>(
        Some("tmpfs"),
        &target,
        Some("tmpfs"),
        MsFlags::empty(),
        None,
    )?;
    let original_mount_id = mount_at(&target)?.expect("tmpfs is mounted").mnt_id;
    symlink(".", root.join("alias"))?;
    let visible_target = root.join("alias/target");
    let file = visible_target.join("filtered");
    fs::write(&file, b"baseline")?;

    let mut child = KillOnDrop(
        Command::new(env!("CARGO_BIN_EXE_toda"))
            .arg("--path")
            .arg(&visible_target)
            .arg("--mount-only")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?,
    );
    let update = json!({
        "jsonrpc": "2.0", "method": "update", "id": 1,
        "params": [[{
            "type": "fault", "path": file, "methods": ["WRITE"], "percent": 100,
            "faults": [{"errno": libc::EIO, "weight": 1}]
        }]]
    });
    writeln!(child.0.stdin.as_mut().unwrap(), "{}", update)?;
    let mut response = String::new();
    BufReader::new(child.0.stdout.as_mut().unwrap()).read_line(&mut response)?;
    let response: Value = serde_json::from_str(&response)?;
    assert_eq!(response["result"], "ok", "update returned {}", response);

    fs::write(visible_target.join("unfiltered"), b"allowed")?;
    let error = fs::write(&file, b"blocked").expect_err("WRITE rule must match the alias path");
    assert_eq!(error.raw_os_error(), Some(libc::EIO));

    kill(Pid::from_raw(child.0.id() as i32), Signal::SIGTERM)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.0.try_wait()? {
            assert!(status.success(), "toda exited with {}", status);
            break;
        }
        anyhow::ensure!(Instant::now() < deadline, "toda did not exit after SIGTERM");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        mount_at(&target)?.map(|m| m.mnt_id),
        Some(original_mount_id)
    );
    fs::write(&file, b"restored")?;
    assert_eq!(fs::read(&file)?, b"restored");
    Ok(())
}

#[test]
#[ignore = "requires Linux CAP_SYS_ADMIN, unshare, and /dev/fuse in a disposable environment"]
fn submount_same_inode_keeps_open_file_readable() -> Result<()> {
    in_mount_namespace(
        "submount_same_inode_keeps_open_file_readable",
        verify_submount_inode_isolation,
    )
}

fn verify_submount_inode_isolation(root: &Path) -> Result<()> {
    use std::os::fd::OwnedFd;
    use std::os::unix::fs::{DirEntryExt, FileExt};

    let target = root.join("target");
    let src1 = root.join("src1");
    let src2 = root.join("src2");
    for dir in [&target, &src1, &src2] {
        fs::create_dir(dir)?;
        mount::<str, _, str, str>(Some("tmpfs"), dir, Some("tmpfs"), MsFlags::empty(), None)?;
    }

    // Repro 2a fixture: direct tmpfs submounts whose roots both have backing st_ino == 1.
    let direct_sub1 = target.join("direct_sub1");
    let direct_sub2 = target.join("direct_sub2");
    for dir in [&direct_sub1, &direct_sub2] {
        fs::create_dir(dir)?;
        mount::<str, _, str, str>(Some("tmpfs"), dir, Some("tmpfs"), MsFlags::empty(), None)?;
    }
    fs::write(direct_sub1.join("d1.txt"), b"direct-1")?;
    fs::write(direct_sub2.join("d2.txt"), b"direct-2")?;

    // Repro 2b fixture: non-root bind submounts whose directory inos differ, while f1/f2 collide.
    fs::create_dir(src1.join("d1"))?;
    fs::write(src1.join("pad"), b"")?;
    fs::write(src1.join("d1/f1"), b"from-sub1")?;

    fs::write(src2.join("pad"), b"")?;
    fs::create_dir(src2.join("d2"))?;
    fs::write(src2.join("d2/f2"), b"from-sub2")?;

    let sub1 = target.join("sub1");
    let sub2 = target.join("sub2");
    fs::create_dir(&sub1)?;
    fs::create_dir(&sub2)?;
    mount::<_, _, str, str>(Some(&src1.join("d1")), &sub1, None, MsFlags::MS_BIND, None)?;
    mount::<_, _, str, str>(Some(&src2.join("d2")), &sub2, None, MsFlags::MS_BIND, None)?;

    let backing_f1 = fs::metadata(sub1.join("f1"))?;
    let backing_f2 = fs::metadata(sub2.join("f2"))?;
    assert_eq!(backing_f1.ino(), backing_f2.ino());
    assert_ne!(backing_f1.dev(), backing_f2.dev());

    let original_mount_id = mount_at(&target)?.expect("tmpfs is mounted").mnt_id;
    let mut child = KillOnDrop(
        Command::new(env!("CARGO_BIN_EXE_toda"))
            .arg("--path")
            .arg(&target)
            .arg("--mount-only")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?,
    );
    let get_status = json!({"jsonrpc": "2.0", "method": "get_status", "params": [""], "id": 1});
    writeln!(child.0.stdin.as_mut().unwrap(), "{}", get_status)?;
    let mut response = String::new();
    BufReader::new(child.0.stdout.as_mut().unwrap()).read_line(&mut response)?;
    let response: Value = serde_json::from_str(&response)?;
    assert_eq!(response["result"], "ok", "get_status returned {}", response);

    // First readdir on submounts (before any LOOKUP/stat on f1/f2) must already return stable virtual d_ino.
    let sub1_first: Vec<_> = fs::read_dir(&sub1)?
        .map(|e| e.map(|entry| (entry.file_name(), entry.ino())))
        .collect::<std::result::Result<_, _>>()?;
    let sub2_first: Vec<_> = fs::read_dir(&sub2)?
        .map(|e| e.map(|entry| (entry.file_name(), entry.ino())))
        .collect::<std::result::Result<_, _>>()?;
    assert_eq!(sub1_first.len(), 1);
    assert_eq!(sub2_first.len(), 1);
    assert_eq!(sub1_first[0].0, std::ffi::OsString::from("f1"));
    assert_eq!(sub2_first[0].0, std::ffi::OsString::from("f2"));
    assert_ne!(sub1_first[0].1, sub2_first[0].1);

    // Check direct tmpfs submounts (backing root st_ino == 1) and nested directory . / .. d_ino.
    let nested = direct_sub1.join("nested");
    fs::create_dir(&nested)?;
    let direct_sub1_ino = fs::metadata(&direct_sub1)?.ino();
    let nested_ino = fs::metadata(&nested)?.ino();
    let mut nested_dir = nix::dir::Dir::open(
        &nested,
        nix::fcntl::OFlag::O_RDONLY | nix::fcntl::OFlag::O_DIRECTORY,
        nix::sys::stat::Mode::empty(),
    )?;
    let mut dot_ino = None;
    let mut dotdot_ino = None;
    for entry in nested_dir.iter() {
        let entry = entry?;
        match entry.file_name().to_bytes() {
            b"." => dot_ino = Some(entry.ino()),
            b".." => dotdot_ino = Some(entry.ino()),
            _ => {}
        }
    }
    drop(nested_dir);
    assert_eq!(dot_ino, Some(nested_ino));
    assert_eq!(dotdot_ino, Some(direct_sub1_ino));

    let d1_file = fs::File::open(direct_sub1.join("d1.txt"))?;
    let mut buf = [0u8; 16];
    let n = d1_file.read_at(&mut buf, 0)?;
    assert_eq!(&buf[..n], b"direct-1");
    assert_eq!(fs::read(direct_sub2.join("d2.txt"))?, b"direct-2");
    let n = d1_file.read_at(&mut buf, 0)?;
    assert_eq!(&buf[..n], b"direct-1");
    assert_eq!(d1_file.metadata()?.len(), 8);
    nix::unistd::close(OwnedFd::from(d1_file))?;

    // Check bind-mounted submounts where f1 and f2 share backing st_ino on distinct st_devs.
    let f1_file = fs::File::open(sub1.join("f1"))?;
    let f1_fuse_ino = f1_file.metadata()?.ino();
    assert_eq!(f1_fuse_ino, sub1_first[0].1);
    let n = f1_file.read_at(&mut buf, 0)?;
    assert_eq!(&buf[..n], b"from-sub1");

    let f2_meta = fs::metadata(sub2.join("f2"))?;
    assert_eq!(f2_meta.ino(), sub2_first[0].1);
    assert_ne!(f2_meta.ino(), f1_fuse_ino);
    assert_eq!(fs::read(sub2.join("f2"))?, b"from-sub2");

    // Lookup of f2 must not invalidate f1's open inode/fd.
    let n = f1_file.read_at(&mut buf, 0)?;
    assert_eq!(&buf[..n], b"from-sub1");
    let f1_meta_after = f1_file.metadata()?;
    assert_eq!(f1_meta_after.ino(), f1_fuse_ino);
    assert_eq!(f1_meta_after.len(), 9);
    nix::unistd::close(OwnedFd::from(f1_file))?;

    // Second readdir after stat/open must return the exact same d_ino as the first readdir.
    let sub1_second: Vec<_> = fs::read_dir(&sub1)?
        .map(|e| e.map(|entry| (entry.file_name(), entry.ino())))
        .collect::<std::result::Result<_, _>>()?;
    assert_eq!(sub1_second, sub1_first);

    kill(Pid::from_raw(child.0.id() as i32), Signal::SIGTERM)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.0.try_wait()? {
            assert!(status.success(), "toda exited with {}", status);
            break;
        }
        anyhow::ensure!(Instant::now() < deadline, "toda did not exit after SIGTERM");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        mount_at(&target)?.map(|m| m.mnt_id),
        Some(original_mount_id)
    );
    Ok(())
}

#[test]
#[ignore = "requires Linux CAP_SYS_ADMIN, unshare, and /dev/fuse in a disposable environment"]
fn overlayfs_xino_off_readdir_matches_stat_inode() -> Result<()> {
    in_mount_namespace(
        "overlayfs_xino_off_readdir_matches_stat_inode",
        verify_overlayfs_xino_off_readdir_matches_stat,
    )
}

fn verify_overlayfs_xino_off_readdir_matches_stat(root: &Path) -> Result<()> {
    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::os::unix::fs::DirEntryExt;

    let lower_fs = root.join("lower_fs");
    let upper_fs = root.join("upper_fs");
    let target = root.join("target");
    for dir in [&lower_fs, &upper_fs, &target] {
        fs::create_dir(dir)?;
    }
    for dir in [&lower_fs, &upper_fs] {
        mount::<str, _, str, str>(Some("tmpfs"), dir, Some("tmpfs"), MsFlags::empty(), None)
            .with_context(|| format!("mount tmpfs on {}", dir.display()))?;
    }

    let lower = lower_fs.join("lower");
    let upper = upper_fs.join("upper");
    let work = upper_fs.join("work");
    for dir in [&lower, &upper, &work] {
        fs::create_dir(dir)?;
    }
    fs::write(lower.join("lower.txt"), b"from-lower")?;
    fs::create_dir(lower.join("subdir"))?;
    fs::write(lower.join("subdir/nested.txt"), b"from-nested")?;
    fs::write(upper.join("upper.txt"), b"from-upper")?;

    let opts = format!(
        "lowerdir={},upperdir={},workdir={},xino=off",
        lower.display(),
        upper.display(),
        work.display()
    );
    mount::<str, _, str, str>(
        Some("overlay"),
        &target,
        Some("overlay"),
        MsFlags::empty(),
        Some(opts.as_str()),
    )
    .context("mount overlayfs with xino=off across distinct filesystems")?;

    let overlay_dev = fs::metadata(&target)?.dev();
    let lower_file_dev = fs::metadata(target.join("lower.txt"))?.dev();
    let upper_file_dev = fs::metadata(target.join("upper.txt"))?.dev();
    assert_ne!(overlay_dev, lower_file_dev);
    assert_ne!(overlay_dev, upper_file_dev);
    assert_eq!(fs::metadata(target.join("subdir"))?.dev(), overlay_dev);

    let original_mount_id = mount_at(&target)?.expect("overlay is mounted").mnt_id;
    let mut child = KillOnDrop(
        Command::new(env!("CARGO_BIN_EXE_toda"))
            .arg("--path")
            .arg(&target)
            .arg("--mount-only")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?,
    );
    let get_status = json!({"jsonrpc": "2.0", "method": "get_status", "params": [""], "id": 1});
    writeln!(child.0.stdin.as_mut().unwrap(), "{}", get_status)?;
    let mut response = String::new();
    BufReader::new(child.0.stdout.as_mut().unwrap()).read_line(&mut response)?;
    let response: Value = serde_json::from_str(&response)?;
    assert_eq!(response["result"], "ok", "get_status returned {}", response);

    // First readdir before any LOOKUP/stat on entries must match subsequent stat st_ino.
    let first_root: HashMap<OsString, u64> = fs::read_dir(&target)?
        .map(|e| e.map(|entry| (entry.file_name(), entry.ino())))
        .collect::<std::result::Result<_, _>>()?;
    let first_subdir: HashMap<OsString, u64> = fs::read_dir(target.join("subdir"))?
        .map(|e| e.map(|entry| (entry.file_name(), entry.ino())))
        .collect::<std::result::Result<_, _>>()?;

    for name in ["lower.txt", "upper.txt", "subdir"] {
        let stat_ino = fs::metadata(target.join(name))?.ino();
        assert_eq!(
            first_root.get(&OsString::from(name)).copied(),
            Some(stat_ino),
            "readdir d_ino and stat st_ino diverged for {}",
            name
        );
    }
    let nested_stat_ino = fs::metadata(target.join("subdir/nested.txt"))?.ino();
    assert_eq!(
        first_subdir.get(&OsString::from("nested.txt")).copied(),
        Some(nested_stat_ino),
        "readdir d_ino and stat st_ino diverged for subdir/nested.txt"
    );

    // Second readdir after stat must remain identical, and file contents must remain readable.
    let second_root: HashMap<OsString, u64> = fs::read_dir(&target)?
        .map(|e| e.map(|entry| (entry.file_name(), entry.ino())))
        .collect::<std::result::Result<_, _>>()?;
    let second_subdir: HashMap<OsString, u64> = fs::read_dir(target.join("subdir"))?
        .map(|e| e.map(|entry| (entry.file_name(), entry.ino())))
        .collect::<std::result::Result<_, _>>()?;
    assert_eq!(second_root, first_root);
    assert_eq!(second_subdir, first_subdir);
    assert_eq!(fs::read(target.join("lower.txt"))?, b"from-lower");
    assert_eq!(fs::read(target.join("upper.txt"))?, b"from-upper");
    assert_eq!(fs::read(target.join("subdir/nested.txt"))?, b"from-nested");

    kill(Pid::from_raw(child.0.id() as i32), Signal::SIGTERM)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.0.try_wait()? {
            assert!(status.success(), "toda exited with {}", status);
            break;
        }
        anyhow::ensure!(Instant::now() < deadline, "toda did not exit after SIGTERM");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        mount_at(&target)?.map(|m| m.mnt_id),
        Some(original_mount_id)
    );
    Ok(())
}

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn in_mount_namespace(test_name: &str, test: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    const TEST_ROOT: &str = "TODA_MOUNT_TEST_ROOT";
    const PARENT_NAMESPACE: &str = "TODA_MOUNT_PARENT_NAMESPACE";
    if let Some(root) = std::env::var_os(TEST_ROOT) {
        assert_ne!(
            fs::read_link("/proc/self/ns/mnt")?,
            PathBuf::from(std::env::var_os(PARENT_NAMESPACE).unwrap()),
            "mount changes must run in a separate mount namespace"
        );
        return test(Path::new(&root));
    }
    let root = std::env::temp_dir().join(format!(
        "toda-mount-test-{}-{}",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
    ));
    fs::create_dir(&root)?;
    let output = Command::new("unshare")
        .args(["--mount", "--propagation", "private"])
        .arg(std::env::current_exe()?)
        .args([
            "--ignored",
            "--exact",
            test_name,
            "--nocapture",
            "--test-threads=1",
        ])
        .env(TEST_ROOT, &root)
        .env(PARENT_NAMESPACE, fs::read_link("/proc/self/ns/mnt")?)
        .output();
    fs::remove_dir_all(&root)?;
    let output = output.context("run regression in a private mount namespace")?;
    assert!(
        output.status.success(),
        "namespace test failed with {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn mount_at(path: &Path) -> Result<Option<MountInfo>> {
    Ok(Process::myself()?
        .mountinfo()?
        .0
        .into_iter()
        .find(|entry| entry.mount_point == path))
}
