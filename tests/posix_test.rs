// Copyright 2020 Chaos Mesh Authors.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// See the License for the specific language governing permissions and
// limitations under the License.

use std::fs::{read_link, read_to_string, write, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{symlink, MetadataExt};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Once};

use nix::sys::stat;
use nix::{fcntl, unistd};
use toda::hookfs;
use toda::injector::MultiInjector;
use toda::jsonrpc::{Rpc, RpcImpl};

// These tests are port from go-fuse test

static INIT: Once = Once::new();

struct TestSession {
    hookfs: Arc<hookfs::HookFs>,
    session: Option<fuser::BackgroundSession>,
    waiting: PathBuf,
}

impl Drop for TestSession {
    fn drop(&mut self) {
        // close queues RELEASE asynchronously; unmounting first cancels its reply.
        let drained = (|| -> std::io::Result<()> {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let waiting = std::fs::read_to_string(&self.waiting)?;
                if waiting.trim() == "0" {
                    return Ok(());
                }
                if std::time::Instant::now() >= deadline {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("FUSE requests did not finish: {}", waiting.trim()),
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        })();
        let unmounted = self.session.take().unwrap().umount_and_join();
        if !std::thread::panicking() {
            drained.unwrap();
            unmounted.unwrap();
        }
    }
}

fn init(name: &str) -> (PathBuf, TestSession) {
    let test_path_backend: PathBuf = ["/tmp/test_mnt_backend", name].iter().collect();
    let test_path: PathBuf = ["/tmp/test_mnt", name].iter().collect();

    INIT.call_once(|| {
        env_logger::init();
    });

    std::fs::remove_dir_all(&test_path_backend).ok();
    std::fs::remove_dir_all(&test_path).ok();

    std::fs::create_dir_all(&test_path_backend).ok();
    std::fs::create_dir_all(&test_path).ok();

    let hookfs = Arc::new(hookfs::HookFs::new(
        &test_path,
        &test_path_backend,
        MultiInjector::build(Vec::new()).unwrap(),
    ));

    let fs = hookfs::AsyncFileSystem::from(hookfs.clone());

    let mut config = fuser::Config::default();
    config.acl = fuser::SessionACL::All;
    config.mount_options = vec![
        fuser::MountOption::FSName("toda".into()),
        fuser::MountOption::DefaultPermissions,
    ];

    let session = fuser::spawn_mount(fs, &test_path, &config).unwrap();
    let device = std::fs::metadata(&test_path).unwrap().dev();
    let waiting = PathBuf::from(format!(
        "/sys/fs/fuse/connections/{}/waiting",
        stat::minor(device)
    ));
    assert!(
        waiting.is_file(),
        "mount fusectl at /sys/fs/fuse/connections before running POSIX tests"
    );
    (
        test_path,
        TestSession {
            hookfs,
            session: Some(session),
            waiting,
        },
    )
}

#[test]
fn terminal_query_on_regular_file() {
    let (test_path, _session) = init("terminal_query_on_regular_file");
    let file = File::create(test_path.join("file")).unwrap();
    let mut termios = std::mem::MaybeUninit::<libc::termios>::uninit();
    let result = unsafe { libc::ioctl(file.as_raw_fd(), libc::TCGETS, termios.as_mut_ptr()) };
    assert_eq!(result, -1);
    assert_eq!(nix::errno::Errno::last(), nix::errno::Errno::ENOTTY);
}

#[test]
fn ioctl_file_and_dir_passthrough() {
    const FS_IOC_GETFLAGS: libc::Ioctl = 0x8008_6601;
    const FS_IOC_SETFLAGS: libc::Ioctl = 0x4008_6602;
    const FS_IOC_GETVERSION: libc::Ioctl = 0x8008_7601;
    const FS_IOC_FSGETXATTR: libc::Ioctl = 0x801c_581f;
    const FS_IOC_GETFSLABEL: libc::Ioctl = 0x8100_9431;
    const FS_IOC_SETFSLABEL: libc::Ioctl = 0x4100_9432;
    const FS_IOC_GETFSMAP: libc::Ioctl = 0xc0c0_583b;

    fn run_ioctl_buf(
        file: &File,
        cmd: libc::Ioctl,
        buf: &mut [u8],
    ) -> Result<libc::c_int, nix::errno::Errno> {
        let ret = unsafe { libc::ioctl(file.as_raw_fd(), cmd, buf.as_mut_ptr()) };
        if ret == -1 {
            Err(nix::errno::Errno::last())
        } else {
            Ok(ret)
        }
    }

    let (test_path, _session) = init("ioctl_file_and_dir_passthrough");
    let backend_path: PathBuf = ["/tmp/test_mnt_backend", "ioctl_file_and_dir_passthrough"]
        .iter()
        .collect();
    let file_visible = test_path.join("file");
    let file_backend = backend_path.join("file");
    let dir_visible = test_path.join("dir");
    let dir_backend = backend_path.join("dir");

    write(&file_visible, b"ioctl test").unwrap();
    std::fs::create_dir(&dir_visible).unwrap();

    let mounted_file = File::open(&file_visible).unwrap();
    let backing_file = File::open(&file_backend).unwrap();
    let mounted_dir = File::open(&dir_visible).unwrap();
    let backing_dir = File::open(&dir_backend).unwrap();

    for (mounted, backing) in [(&mounted_file, &backing_file), (&mounted_dir, &backing_dir)] {
        for cmd in [FS_IOC_GETFLAGS, FS_IOC_GETVERSION] {
            let mut mounted_buf = [0xaa_u8; 8];
            let mut backing_buf = [0xaa_u8; 8];
            let mounted_res = run_ioctl_buf(mounted, cmd, &mut mounted_buf);
            let backing_res = run_ioctl_buf(backing, cmd, &mut backing_buf);
            assert_eq!(mounted_res, backing_res);
            if mounted_res.is_ok() {
                assert_eq!(mounted_buf[..4], backing_buf[..4]);
                assert_eq!(mounted_buf[4..], [0xaa; 4]);
            }
        }

        for (cmd, size) in [(FS_IOC_FSGETXATTR, 28usize), (FS_IOC_GETFSLABEL, 256usize)] {
            let mut mounted_buf = vec![0u8; size];
            let mut backing_buf = vec![0u8; size];
            let mounted_res = run_ioctl_buf(mounted, cmd, &mut mounted_buf);
            let backing_res = run_ioctl_buf(backing, cmd, &mut backing_buf);
            assert_eq!(mounted_res, backing_res);
            if mounted_res.is_ok() {
                assert_eq!(mounted_buf, backing_buf);
            }
        }
    }

    let mut val: libc::c_long = 0;
    assert_eq!(
        unsafe {
            libc::ioctl(
                mounted_file.as_raw_fd(),
                FS_IOC_SETFLAGS,
                &mut val as *mut libc::c_long,
            )
        },
        -1
    );
    assert_eq!(nix::errno::Errno::last(), nix::errno::Errno::ENOTTY);

    let mut label = [0u8; 256];
    assert_eq!(
        run_ioctl_buf(&mounted_file, FS_IOC_SETFSLABEL, &mut label),
        Err(nix::errno::Errno::ENOTTY)
    );

    let mut fsmap = [0u8; 192];
    assert_eq!(
        run_ioctl_buf(&mounted_file, FS_IOC_GETFSMAP, &mut fsmap),
        Err(nix::errno::Errno::ENOTTY)
    );
}

#[test]
fn ioctl_fault_injection() {
    const FS_IOC_GETFLAGS: libc::Ioctl = 0x8008_6601;

    let (test_path, session) = init("ioctl_fault_injection");
    let backend_path: PathBuf = ["/tmp/test_mnt_backend", "ioctl_fault_injection"]
        .iter()
        .collect();
    let file_visible = test_path.join("file");
    let file_backend = backend_path.join("file");
    let dir_visible = test_path.join("dir");
    let dir_backend = backend_path.join("dir");

    write(&file_visible, b"fault test").unwrap();
    std::fs::create_dir(&dir_visible).unwrap();

    let mounted_file = File::open(&file_visible).unwrap();
    let backing_file = File::open(&file_backend).unwrap();
    let mounted_dir = File::open(&dir_visible).unwrap();
    let backing_dir = File::open(&dir_backend).unwrap();

    session.hookfs.enable_injection();
    let rpc = RpcImpl::new(Mutex::new(Ok(())), Some(session.hookfs.clone()));
    let rules = serde_json::from_value(serde_json::json!([{
        "type": "fault",
        "path": file_visible,
        "methods": ["IOCTL"],
        "percent": 100,
        "faults": [{"errno": libc::EIO, "weight": 1}]
    }]))
    .unwrap();
    assert_eq!(rpc.update(rules).unwrap(), "ok");

    let mut flags: libc::c_long = 0;
    assert_eq!(
        unsafe { libc::ioctl(mounted_file.as_raw_fd(), FS_IOC_GETFLAGS, &mut flags) },
        -1
    );
    assert_eq!(nix::errno::Errno::last(), nix::errno::Errno::EIO);

    let rules = serde_json::from_value(serde_json::json!([{
        "type": "fault",
        "path": dir_visible,
        "methods": ["IOCTL"],
        "percent": 100,
        "faults": [{"errno": libc::EIO, "weight": 1}]
    }]))
    .unwrap();
    assert_eq!(rpc.update(rules).unwrap(), "ok");

    assert_eq!(
        unsafe { libc::ioctl(mounted_dir.as_raw_fd(), FS_IOC_GETFLAGS, &mut flags) },
        -1
    );
    assert_eq!(nix::errno::Errno::last(), nix::errno::Errno::EIO);

    const FS_IOC_GETVERSION: libc::Ioctl = 0x8008_7601;
    const FS_IOC_SETFSLABEL: libc::Ioctl = 0x4100_9432;
    const FS_IOC_GETFSMAP: libc::Ioctl = 0xc0c0_583b;
    let rules = serde_json::from_value(serde_json::json!([{
        "type": "fault",
        "path": file_visible,
        "methods": [],
        "percent": 100,
        "faults": [{"errno": libc::EIO, "weight": 1}]
    }]))
    .unwrap();
    assert_eq!(rpc.update(rules).unwrap(), "ok");

    assert_eq!(
        unsafe { libc::ioctl(mounted_file.as_raw_fd(), FS_IOC_GETVERSION, &mut flags) },
        -1
    );
    assert_eq!(nix::errno::Errno::last(), nix::errno::Errno::EIO);

    let mut termios: libc::termios = unsafe { std::mem::zeroed() };
    assert_eq!(
        unsafe { libc::ioctl(mounted_file.as_raw_fd(), libc::TCGETS, &mut termios) },
        -1
    );
    assert_eq!(nix::errno::Errno::last(), nix::errno::Errno::ENOTTY);

    let mut label = [0u8; 256];
    assert_eq!(
        unsafe {
            libc::ioctl(
                mounted_file.as_raw_fd(),
                FS_IOC_SETFSLABEL,
                label.as_mut_ptr(),
            )
        },
        -1
    );
    assert_eq!(nix::errno::Errno::last(), nix::errno::Errno::ENOTTY);

    let mut fsmap = [0u8; 192];
    assert_eq!(
        unsafe {
            libc::ioctl(
                mounted_file.as_raw_fd(),
                FS_IOC_GETFSMAP,
                fsmap.as_mut_ptr(),
            )
        },
        -1
    );
    assert_eq!(nix::errno::Errno::last(), nix::errno::Errno::ENOTTY);

    assert_eq!(rpc.update(Vec::new()).unwrap(), "ok");

    for (mounted, backing) in [(&mounted_file, &backing_file), (&mounted_dir, &backing_dir)] {
        let mut mounted_flags: libc::c_long = 0;
        let mut backing_flags: libc::c_long = 0;
        let mounted_ret =
            unsafe { libc::ioctl(mounted.as_raw_fd(), FS_IOC_GETFLAGS, &mut mounted_flags) };
        let mounted_err = (mounted_ret == -1).then(nix::errno::Errno::last);
        let backing_ret =
            unsafe { libc::ioctl(backing.as_raw_fd(), FS_IOC_GETFLAGS, &mut backing_flags) };
        let backing_err = (backing_ret == -1).then(nix::errno::Errno::last);
        assert_eq!(mounted_ret, backing_ret);
        assert_eq!(mounted_err, backing_err);
        if mounted_ret != -1 {
            assert_eq!(mounted_flags as u32, backing_flags as u32);
        }
    }
}

#[test]
fn symlink_readlink() {
    let (test_path, _session) = init("symlink_readlink");

    let expected_src = PathBuf::from("/foobar");
    let dst: PathBuf = test_path.join("dst");
    symlink(&expected_src, &dst).unwrap();

    let src = read_link(&dst).unwrap();

    assert_eq!(src, expected_src);
}

#[test]
fn file_basic() {
    let (test_path, _session) = init("file_basic");

    let content = "hello world";
    let target_file: PathBuf = test_path.join("target_file");

    write(&target_file, content).unwrap();

    let read_output = read_to_string(&target_file).unwrap();
    assert_eq!(read_output, content);

    let file = File::open(&target_file).unwrap();

    let stat = file.metadata().unwrap();
    assert_eq!(stat.len() as usize, content.len());

    drop(file);
}

#[test]
fn create_new_file() {
    let (test_path, _session) = init("create_new_file");

    let content = "hello world";
    let target_file = test_path.join("target_file");

    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&target_file)
        .unwrap();
    file.write_all(content.as_bytes()).unwrap();
    drop(file);

    let mut file = File::open(&target_file).unwrap();
    let mut read_output = vec![0; content.len()];
    file.read_exact(&mut read_output).unwrap();
    assert_eq!(read_output, content.as_bytes());

    let error = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&target_file)
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
}

#[test]
fn truncate_file() {
    let (test_path, _session) = init("truncate_file");

    let content = b"hello world";
    let target_file: PathBuf = test_path.join("target_file");

    write(&target_file, content).unwrap();

    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .read(true)
        .open(&target_file)
        .unwrap();

    let trunc = 5;
    file.set_len(trunc).unwrap();
    drop(file);

    let read_output = read_to_string(&target_file).unwrap();
    assert_eq!(read_output.as_bytes(), &content[..(trunc as usize)]);
}

#[test]
fn mkdir_rmdir() {
    let (test_path, _session) = init("mkdir_rmdir");

    let dir: PathBuf = test_path.join("dir");

    std::fs::create_dir(&dir).unwrap();

    let file = File::open(&dir).unwrap();
    let is_dir = file.metadata().unwrap().is_dir();
    assert!(is_dir);

    std::fs::remove_dir(&dir).unwrap();
}

#[test]
fn fsyncdir_fault() {
    let (test_path, session) = init("fsyncdir_fault");
    let target_path = test_path.join("target");
    let control_path = test_path.join("control");
    std::fs::create_dir(&target_path).unwrap();
    std::fs::create_dir(&control_path).unwrap();
    let target = File::open(&target_path).unwrap();
    let control = File::open(&control_path).unwrap();

    session.hookfs.enable_injection();
    target.sync_all().unwrap();

    let rpc = RpcImpl::new(Mutex::new(Ok(())), Some(session.hookfs.clone()));
    let rules = serde_json::from_value(serde_json::json!([{
        "type": "fault",
        "path": target_path,
        "methods": ["fsyncdir"],
        "percent": 100,
        "faults": [{"errno": libc::EIO, "weight": 1}]
    }]))
    .unwrap();
    assert_eq!(rpc.update(rules).unwrap(), "ok");
    assert_eq!(
        target.sync_all().unwrap_err().raw_os_error(),
        Some(libc::EIO)
    );
    control.sync_all().unwrap();

    assert_eq!(rpc.update(Vec::new()).unwrap(), "ok");
    target.sync_all().unwrap();
}

#[test]
fn nlink_zero() {
    let (test_path, _session) = init("nlink_zero");

    let src: PathBuf = test_path.join("src");
    let dst: PathBuf = test_path.join("dst");

    write(&src, "source").unwrap();
    write(&dst, "dst").unwrap();

    let fd = fcntl::open(&dst, fcntl::OFlag::empty(), stat::Mode::empty()).unwrap();
    let st = stat::fstat(&fd).unwrap();

    assert_eq!(st.st_nlink, 1);

    fcntl::renameat(fcntl::AT_FDCWD, &src, fcntl::AT_FDCWD, &dst).unwrap();
    let st = stat::fstat(&fd).unwrap();

    assert_eq!(st.st_nlink, 0);
}

// FstatDeleted is similar to NlinkZero, but Fstat()s multiple deleted files
// in random order and checks that the results match an earlier Stat().
//
// Excercises the fd-finding logic in rawBridge.GetAttr.
#[test]
fn fstat_deleted() {
    let (test_path, _session) = init("fstat_deleted");

    let i_max = 9;

    struct StatFile {
        pub file: OwnedFd,
        pub stat: stat::FileStat,
    }
    let mut files = std::collections::HashMap::<usize, StatFile>::new();

    for i in 0..(i_max + 1) {
        let path: PathBuf = test_path.join(format!("fstat_deleted_{}", i));
        let content = vec![0u8; i];
        write(&path, content).unwrap();

        let st = stat::stat(&path).unwrap();

        let fd = fcntl::open(&path, fcntl::OFlag::empty(), stat::Mode::empty()).unwrap();
        let stat_file = StatFile { file: fd, stat: st };
        files.insert(i, stat_file);

        unistd::unlink(&path).unwrap();
    }

    for f in files.values_mut() {
        let mut stat = stat::fstat(&f.file).unwrap();

        f.stat.st_nlink = 0;

        // ignore ctime, which changes on unlink
        f.stat.st_ctime_nsec = 0;
        f.stat.st_ctime = 0;
        stat.st_ctime_nsec = 0;
        stat.st_ctime = 0;

        assert_eq!(stat, f.stat);
    }
}

#[test]
fn parallel_file_open() {
    let (test_path, _session) = init("parallel_file_open");

    let n = 10;

    let path: PathBuf = test_path.join("parallel_file_open_file");

    write(&path, "content").unwrap();

    let mut handlers = Vec::new();
    for i in 0..n {
        let path = path.clone();

        let handler = std::thread::spawn(move || {
            let mut file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .unwrap();

            let mut buf = [0u8; 7];
            file.read_exact(&mut buf).unwrap();
            buf[0] = i;
            file.write_all(&buf[0..1]).unwrap();
            drop(file);
        });

        handlers.push(handler);
    }

    for handler in handlers {
        handler.join().unwrap();
    }
}

#[test]
fn link() {
    let (test_path, _session) = init("parallel_file_open");
    let link = test_path.join("link");
    let target = test_path.join("target");

    write(&target, "hello").unwrap();
    let st = stat::stat(&target).unwrap();
    assert_eq!(st.st_nlink, 1);

    let before_ino = st.st_ino;
    std::fs::hard_link(&target, &link).unwrap();

    let st = stat::stat(&link).unwrap();
    assert_eq!(st.st_ino, before_ino);
    assert_eq!(st.st_nlink, 2);
}

#[test]
fn rename_overwrite_dest_no_exist() {
    let (test_path, _session) = init("rename_overwrite_dest_no_exist");
    rename_overwrite(test_path, false)
}

#[test]
fn rename_overwrite_dest_exist() {
    let (test_path, _session) = init("rename_overwrite_dest_exist");
    rename_overwrite(test_path, true)
}

fn rename_overwrite(test_path: PathBuf, dest_exist: bool) {
    let dir = test_path.join("dir");
    let dest = dir.join("renamed");
    let src = test_path.join("file");

    std::fs::create_dir(dir).unwrap();

    write(&src, "hello").unwrap();

    if dest_exist {
        write(&dest, "xx").unwrap();
    }

    let st = stat::stat(&src).unwrap();
    let before_ino = st.st_ino;

    fcntl::renameat(fcntl::AT_FDCWD, &src, fcntl::AT_FDCWD, &dest).unwrap();
    let st = stat::stat(&dest).unwrap();

    assert_eq!(before_ino, st.st_ino);
}

#[test]
fn rename_exchange() {
    let (test_path, _session) = init("rename_exchange");
    let src = test_path.join("src");
    let dest = test_path.join("dest");
    write(&src, "src").unwrap();
    write(&dest, "dest").unwrap();
    let src_ino = stat::stat(&src).unwrap().st_ino;
    let dest_ino = stat::stat(&dest).unwrap().st_ino;

    fcntl::renameat2(
        fcntl::AT_FDCWD,
        &src,
        fcntl::AT_FDCWD,
        &dest,
        fcntl::RenameFlags::RENAME_EXCHANGE,
    )
    .unwrap();

    assert_eq!(read_to_string(&src).unwrap(), "dest");
    assert_eq!(read_to_string(&dest).unwrap(), "src");
    assert_eq!(stat::stat(&src).unwrap().st_ino, dest_ino);
    assert_eq!(stat::stat(&dest).unwrap().st_ino, src_ino);
}

#[test]
fn rename_exchange_directories_with_open_subdirectory() {
    let (test_path, _session) = init("rename_exchange_directories");
    let left = test_path.join("left");
    let right = test_path.join("right");
    std::fs::create_dir_all(left.join("nested")).unwrap();
    std::fs::create_dir_all(right.join("nested")).unwrap();
    write(left.join("nested/marker"), "A").unwrap();
    write(right.join("nested/marker"), "B").unwrap();

    let dirfd = fcntl::open(
        &left.join("nested"),
        fcntl::OFlag::O_RDONLY | fcntl::OFlag::O_DIRECTORY,
        stat::Mode::empty(),
    )
    .unwrap();

    fcntl::renameat2(
        fcntl::AT_FDCWD,
        &left,
        fcntl::AT_FDCWD,
        &right,
        fcntl::RenameFlags::RENAME_EXCHANGE,
    )
    .unwrap();

    // The open directory moved to `right/nested` with its content.
    let marker = fcntl::openat(
        &dirfd,
        "marker",
        fcntl::OFlag::O_RDONLY,
        stat::Mode::empty(),
    )
    .unwrap();
    let mut content = String::new();
    File::from(marker).read_to_string(&mut content).unwrap();
    assert_eq!(content, "A");

    assert_eq!(read_to_string(left.join("nested/marker")).unwrap(), "B");
    assert_eq!(read_to_string(right.join("nested/marker")).unwrap(), "A");
}

#[test]
fn read_unlink() {
    let (test_path, _session) = init("rename_overwrite_dest_no_exist");
    let path = test_path.join("file");
    write(&path, "test content").unwrap();

    let mut file = File::open(&path).unwrap();
    unistd::unlink(&path).unwrap();

    let mut content = String::new();
    file.read_to_string(&mut content).unwrap();
    assert_eq!(content, "test content");
}

#[test]
fn append_write() {
    let (test_path, _session) = init("append_write");
    let path = test_path.join("file");
    let mut file = OpenOptions::new()
        .append(true)
        .create(true)
        .open(&path)
        .unwrap();

    file.write_all(b"hello").unwrap();
    file.write_all(b" world").unwrap();

    drop(file);

    let output = read_to_string(&path).unwrap();
    assert_eq!(output, "hello world");
}

#[test]
fn append_unlink_write() {
    let (test_path, _session) = init("append_unlink_write");
    let path = test_path.join("file");
    let mut file = OpenOptions::new()
        .append(true)
        .create(true)
        .open(&path)
        .unwrap();
    let mut read_file = File::open(&path).unwrap();

    file.write_all(b"hello").unwrap();
    unistd::unlink(&path).unwrap();
    file.write_all(b" world").unwrap();

    drop(file);

    let mut output = String::new();
    read_file.read_to_string(&mut output).unwrap();
    assert_eq!(&output, "hello world");
}

#[test]
fn generation_recreate_links_and_special_files() {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};

    let (test_path, _session) = init("generation_recreate_links_and_special_files");

    // Recreate same path across unlink cycles.
    let target = test_path.join("recreated");
    for round in 0..5 {
        let payload = format!("round-{}", round);
        write(&target, &payload).unwrap();
        assert_eq!(read_to_string(&target).unwrap(), payload);
        unistd::unlink(&target).unwrap();
    }

    // Hard links and rename keep inode identity consistent.
    let original = test_path.join("original");
    let alias = test_path.join("alias");
    let renamed = test_path.join("renamed");
    write(&original, "v1").unwrap();
    let original_ino = std::fs::metadata(&original).unwrap().ino();
    std::fs::hard_link(&original, &alias).unwrap();
    assert_eq!(std::fs::metadata(&alias).unwrap().ino(), original_ino);
    assert_eq!(std::fs::metadata(&alias).unwrap().nlink(), 2);
    write(&alias, "v2").unwrap();
    assert_eq!(read_to_string(&original).unwrap(), "v2");
    std::fs::rename(&alias, &renamed).unwrap();
    assert_eq!(std::fs::metadata(&renamed).unwrap().ino(), original_ino);
    assert_eq!(read_to_string(&renamed).unwrap(), "v2");

    // Valid and dangling symlinks.
    let link = test_path.join("sym");
    let dangling = test_path.join("dangling");
    symlink(&renamed, &link).unwrap();
    symlink(test_path.join("missing"), &dangling).unwrap();
    assert!(std::fs::symlink_metadata(&link)
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(std::fs::symlink_metadata(&dangling)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(read_to_string(&link).unwrap(), "v2");

    // FIFO creation and lookup must not block.
    let fifo = test_path.join("pipe");
    unistd::mkfifo(&fifo, stat::Mode::from_bits_truncate(0o600)).unwrap();
    assert!(std::fs::symlink_metadata(&fifo)
        .unwrap()
        .file_type()
        .is_fifo());

    // chmod 0000 file remains stat-able through FUSE without open() failing with EACCES.
    let restricted = test_path.join("restricted");
    write(&restricted, "hidden").unwrap();
    std::fs::set_permissions(&restricted, std::fs::Permissions::from_mode(0o000)).unwrap();
    assert_eq!(std::fs::metadata(&restricted).unwrap().len(), 6);
    std::fs::set_permissions(&restricted, std::fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn concurrent_rename_preserves_hard_link_open() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let (test_path, _session) = init("concurrent_rename_preserves_hard_link_open");
    let keep = test_path.join("keep");
    let move1 = test_path.join("move1");
    let move2 = test_path.join("move2");

    write(&keep, "payload").unwrap();
    std::fs::hard_link(&keep, &move1).unwrap();
    assert_eq!(
        std::fs::metadata(&keep).unwrap().ino(),
        std::fs::metadata(&move1).unwrap().ino()
    );

    let stop = Arc::new(AtomicBool::new(false));
    let renamer = std::thread::spawn({
        let stop = stop.clone();
        let move1 = move1.clone();
        let move2 = move2.clone();
        move || {
            let mut forward = true;
            while !stop.load(Ordering::Relaxed) {
                if forward {
                    std::fs::rename(&move1, &move2).unwrap();
                } else {
                    std::fs::rename(&move2, &move1).unwrap();
                }
                forward = !forward;
            }
        }
    });

    for _ in 0..2000 {
        let content = read_to_string(&keep).unwrap();
        assert_eq!(content, "payload");
    }

    stop.store(true, Ordering::Relaxed);
    renamer.join().unwrap();
}

#[test]
fn forget_preserves_surviving_hard_link_file_handle() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    #[repr(C)]
    struct FileHandleBuf {
        handle_bytes: u32,
        handle_type: i32,
        f_handle: [u8; 128],
    }

    fn fuse_file_handle(path: &std::path::Path) -> (i32, Vec<u8>) {
        let cpath = CString::new(path.as_os_str().as_bytes()).unwrap();
        let mut buf = FileHandleBuf {
            handle_bytes: 128,
            handle_type: 0,
            f_handle: [0; 128],
        };
        let mut mnt_id: libc::c_int = 0;
        let ret = unsafe {
            libc::syscall(
                libc::SYS_name_to_handle_at,
                libc::AT_FDCWD as libc::c_long,
                cpath.as_ptr(),
                &mut buf as *mut FileHandleBuf,
                &mut mnt_id as *mut libc::c_int,
                0 as libc::c_long,
            )
        };
        assert_eq!(
            ret,
            0,
            "name_to_handle_at({}) failed: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
        (
            buf.handle_type,
            buf.f_handle[..buf.handle_bytes as usize].to_vec(),
        )
    }

    let (test_path, _session) = init("forget_preserves_surviving_hard_link_file_handle");
    let backend_dir: PathBuf = [
        "/tmp/test_mnt_backend",
        "forget_preserves_surviving_hard_link_file_handle",
    ]
    .iter()
    .collect();
    write(backend_dir.join("a"), "same-inode").unwrap();
    std::fs::hard_link(backend_dir.join("a"), backend_dir.join("b")).unwrap();

    let handle_a = fuse_file_handle(&test_path.join("a"));
    unistd::unlink(&test_path.join("a")).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(200));
    let handle_b = fuse_file_handle(&test_path.join("b"));

    assert_eq!(handle_a, handle_b);
}

#[test]
fn unlinked_open_file_and_dir_operations_never_return_efault() {
    use std::ffi::CString;

    let (test_path, _session) = init("unlinked_open_file_and_dir_operations_never_return_efault");

    // 1. Unlinked open regular file: ftruncate, fchmod, futimens, fstat, fstatfs all succeed.
    let tmp_path = test_path.join("tmp");
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(true)
        .open(&tmp_path)
        .unwrap();
    file.write_all(b"hello world").unwrap();
    unistd::unlink(&tmp_path).unwrap();

    unistd::ftruncate(&file, 5).unwrap();
    stat::fchmod(&file, stat::Mode::from_bits_truncate(0o600)).unwrap();
    let times = [
        libc::timespec {
            tv_sec: 1_700_000_000,
            tv_nsec: 0,
        },
        libc::timespec {
            tv_sec: 1_700_000_000,
            tv_nsec: 0,
        },
    ];
    assert_eq!(
        unsafe { libc::futimens(file.as_raw_fd(), times.as_ptr()) },
        0,
        "futimens failed: {}",
        std::io::Error::last_os_error()
    );
    let st = stat::fstat(&file).unwrap();
    assert_eq!(st.st_size, 5);
    assert_eq!(st.st_mode & 0o777, 0o600);
    assert_eq!(st.st_nlink, 0);
    assert_eq!(st.st_mtime, 1_700_000_000);
    nix::sys::statfs::fstatfs(&file).unwrap();
    drop(file);

    // 2. Rename-overwritten open file: ftruncate modifies the old inode, leaving replacement intact.
    let src_path = test_path.join("src");
    let dst_path = test_path.join("dst");
    write(&src_path, "replacement").unwrap();
    write(&dst_path, "old content").unwrap();
    let dst_file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&dst_path)
        .unwrap();
    std::fs::rename(&src_path, &dst_path).unwrap();
    unistd::ftruncate(&dst_file, 3).unwrap();
    let old_st = stat::fstat(&dst_file).unwrap();
    assert_eq!(old_st.st_size, 3);
    assert_eq!(old_st.st_nlink, 0);
    assert_eq!(read_to_string(&dst_path).unwrap(), "replacement");
    drop(dst_file);

    // 3. Unlinked open directory: fstat, fchmod, fsync, fstatfs succeed; child creation returns ENOENT.
    let dir_path = test_path.join("dir");
    std::fs::create_dir(&dir_path).unwrap();
    let dir_fd = fcntl::open(
        &dir_path,
        fcntl::OFlag::O_RDONLY | fcntl::OFlag::O_DIRECTORY,
        stat::Mode::empty(),
    )
    .unwrap();
    std::fs::remove_dir(&dir_path).unwrap();

    let dir_st = stat::fstat(&dir_fd).unwrap();
    assert_eq!(dir_st.st_mode & libc::S_IFMT, libc::S_IFDIR);
    assert_eq!(dir_st.st_nlink, 0);
    stat::fchmod(&dir_fd, stat::Mode::from_bits_truncate(0o700)).unwrap();
    let dir_st = stat::fstat(&dir_fd).unwrap();
    assert_eq!(dir_st.st_mode & 0o777, 0o700);
    unistd::fsync(&dir_fd).unwrap();
    nix::sys::statfs::fstatfs(&dir_fd).unwrap();
    let err = fcntl::openat(
        &dir_fd,
        "child",
        fcntl::OFlag::O_CREAT | fcntl::OFlag::O_RDWR,
        stat::Mode::from_bits_truncate(0o644),
    )
    .unwrap_err();
    assert_eq!(err, nix::errno::Errno::ENOENT);
    drop(dir_fd);

    // 4. Empty xattr values and xattr operations on an unlinked open file never return EFAULT.
    let xattr_path = test_path.join("xattr_file");
    let xattr_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(true)
        .open(&xattr_path)
        .unwrap();
    let empty_name = CString::new("user.empty").unwrap();
    let key_name = CString::new("user.key").unwrap();
    let ret = unsafe {
        libc::fsetxattr(
            xattr_file.as_raw_fd(),
            empty_name.as_ptr(),
            std::ptr::null(),
            0,
            0,
        )
    };
    if ret == 0 {
        let val = b"payload";
        assert_eq!(
            unsafe {
                libc::fsetxattr(
                    xattr_file.as_raw_fd(),
                    key_name.as_ptr(),
                    val.as_ptr() as *const libc::c_void,
                    val.len(),
                    0,
                )
            },
            0
        );
        unistd::unlink(&xattr_path).unwrap();

        let mut buf = [0u8; 32];
        let len = unsafe {
            libc::fgetxattr(
                xattr_file.as_raw_fd(),
                key_name.as_ptr(),
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
            )
        };
        assert_eq!(len, val.len() as isize);
        assert_eq!(&buf[..len as usize], val);

        let mut list_buf = [0u8; 256];
        let list_len = unsafe {
            libc::flistxattr(
                xattr_file.as_raw_fd(),
                list_buf.as_mut_ptr() as *mut libc::c_char,
                list_buf.len(),
            )
        };
        assert!(list_len > 0);
        let names: Vec<&[u8]> = list_buf[..list_len as usize]
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .collect();
        assert!(names.contains(&b"user.empty".as_slice()));
        assert!(names.contains(&b"user.key".as_slice()));

        assert_eq!(
            unsafe { libc::fremovexattr(xattr_file.as_raw_fd(), key_name.as_ptr()) },
            0
        );
    } else {
        assert_eq!(nix::errno::Errno::last(), nix::errno::Errno::EOPNOTSUPP);
    }
    drop(xattr_file);
}

#[test]
fn open_handle_ops_succeed_when_fd_table_is_full_and_after_backing_unlink() {
    use std::ffi::CString;
    use std::os::fd::AsFd;

    struct FdLimitExhaustGuard {
        original: libc::rlimit,
        fillers: Vec<OwnedFd>,
    }

    impl Drop for FdLimitExhaustGuard {
        fn drop(&mut self) {
            self.fillers.clear();
            let ret = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &self.original) };
            assert_eq!(ret, 0, "failed to restore RLIMIT_NOFILE");
        }
    }

    let (test_path, _session) =
        init("open_handle_ops_succeed_when_fd_table_is_full_and_after_backing_unlink");
    let backend_dir: PathBuf = [
        "/tmp/test_mnt_backend",
        "open_handle_ops_succeed_when_fd_table_is_full_and_after_backing_unlink",
    ]
    .iter()
    .collect();

    // 1. Open file and directory before exhausting process file descriptors.
    let file_path = test_path.join("open_file");
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(true)
        .open(&file_path)
        .unwrap();
    file.write_all(b"abcdef").unwrap();

    let dir_path = test_path.join("open_dir");
    std::fs::create_dir(&dir_path).unwrap();
    let dir_fd = fcntl::open(
        &dir_path,
        fcntl::OFlag::O_RDONLY | fcntl::OFlag::O_DIRECTORY,
        stat::Mode::empty(),
    )
    .unwrap();

    let mut original = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    assert_eq!(
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut original) },
        0
    );
    let max_fd = std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u64>().ok())
        .max()
        .unwrap_or(64);
    let tight_soft = (max_fd + 16).min(original.rlim_cur);
    let tight = libc::rlimit {
        rlim_cur: tight_soft,
        rlim_max: original.rlim_max,
    };
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &tight) }, 0);
    let mut guard = FdLimitExhaustGuard {
        original,
        fillers: Vec::new(),
    };
    loop {
        match unistd::dup(file.as_fd()) {
            Ok(fd) => guard.fillers.push(fd),
            Err(nix::errno::Errno::EMFILE) => break,
            Err(err) => panic!("unexpected dup error while filling fd table: {:?}", err),
        }
    }
    assert_eq!(
        unistd::dup(file.as_fd()).unwrap_err(),
        nix::errno::Errno::EMFILE
    );

    // Operations on already-open handles must not need extra fds (no EMFILE).
    assert!(std::fs::metadata(&dir_path).unwrap().is_dir());
    let dir_st = stat::fstat(&dir_fd).unwrap();
    assert_eq!(dir_st.st_mode & libc::S_IFMT, libc::S_IFDIR);
    unistd::ftruncate(&file, 4).unwrap();
    assert_eq!(stat::fstat(&file).unwrap().st_size, 4);
    stat::fchmod(&file, stat::Mode::from_bits_truncate(0o600)).unwrap();
    assert_eq!(stat::fstat(&file).unwrap().st_mode & 0o777, 0o600);
    unistd::fsync(&dir_fd).unwrap();

    drop(guard);
    drop(file);
    drop(dir_fd);

    // 2. Bypass FUSE to unlink a backing file while open: fchmod and f*xattr still succeed.
    let backing_visible = test_path.join("backing_unlinked");
    let backing_real = backend_dir.join("backing_unlinked");
    let backing_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(true)
        .open(&backing_visible)
        .unwrap();
    let key_name = CString::new("user.backing").unwrap();
    let val = b"survives";
    let xattr_supported = unsafe {
        libc::fsetxattr(
            backing_file.as_raw_fd(),
            key_name.as_ptr(),
            val.as_ptr() as *const libc::c_void,
            val.len(),
            0,
        )
    } == 0;

    std::fs::remove_file(&backing_real).unwrap();

    stat::fchmod(&backing_file, stat::Mode::from_bits_truncate(0o600)).unwrap();
    let st = stat::fstat(&backing_file).unwrap();
    assert_eq!(st.st_mode & 0o777, 0o600);
    assert_eq!(st.st_nlink, 0);

    if xattr_supported {
        let mut buf = [0u8; 32];
        let len = unsafe {
            libc::fgetxattr(
                backing_file.as_raw_fd(),
                key_name.as_ptr(),
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
            )
        };
        assert_eq!(len, val.len() as isize);
        assert_eq!(&buf[..len as usize], val);
    }
    drop(backing_file);
}

// func RenameOpenDir(t *testing.T, mnt string) {
// 	if err := os.Mkdir(mnt+"/dir1", 0755); err != nil {
// 		t.Fatalf("Mkdir: %v", err)
// 	}
// 	// Different permissions so directories are easier to tell apart
// 	if err := os.Mkdir(mnt+"/dir2", 0700); err != nil {
// 		t.Fatalf("Mkdir: %v", err)
// 	}

// 	var st1 syscall.Stat_t
// 	if err := syscall.Stat(mnt+"/dir2", &st1); err != nil {
// 		t.Fatalf("Stat: %v", err)
// 	}

// 	fd, err := syscall.Open(mnt+"/dir2", syscall.O_RDONLY, 0)
// 	if err != nil {
// 		t.Fatalf("Open: %v", err)
// 	}
// 	defer syscall.Close(fd)
// 	if err := syscall.Rename(mnt+"/dir1", mnt+"/dir2"); err != nil {
// 		t.Fatalf("Rename: %v", err)
// 	}

// 	var st2 syscall.Stat_t
// 	if err := syscall.Fstat(fd, &st2); err != nil {
// 		t.Skipf("Fstat failed: %v. Known limitation - see https://github.com/hanwen/go-fuse/issues/55", err)
// 	}
// 	if st2.Mode&syscall.S_IFMT != syscall.S_IFDIR {
// 		t.Errorf("got mode %o, want %o", st2.Mode, syscall.S_IFDIR)
// 	}
// 	if st2.Ino != st1.Ino {
// 		t.Errorf("got ino %d, want %d", st2.Ino, st1.Ino)
// 	}
// 	if st2.Mode&0777 != st1.Mode&0777 {
// 		t.Skipf("got permissions %#o, want %#o. Known limitation - see https://github.com/hanwen/go-fuse/issues/55",
// 			st2.Mode&0777, st1.Mode&0777)
// 	}
// }

// // ReadDir creates 110 files one by one, checking that we get the expected
// // entries after each file creation.
// func ReadDir(t *testing.T, mnt string) {
// 	want := map[string]bool{}
// 	// 40 bytes of filename, so 110 entries overflows a
// 	// 4096 page.
// 	for i := 0; i < 110; i++ {
// 		nm := fmt.Sprintf("file%036x", i)
// 		want[nm] = true
// 		if err := ioutil.WriteFile(filepath.Join(mnt, nm), []byte("hello"), 0644); err != nil {
// 			t.Fatalf("WriteFile %q: %v", nm, err)
// 		}
// 		// Verify that we get the expected entries
// 		f, err := os.Open(mnt)
// 		if err != nil {
// 			t.Fatalf("Open: %v", err)
// 		}
// 		names, err := f.Readdirnames(-1)
// 		if err != nil {
// 			t.Fatalf("ReadDir: %v", err)
// 		}
// 		f.Close()
// 		got := map[string]bool{}
// 		for _, e := range names {
// 			got[e] = true
// 		}
// 		if len(got) != len(want) {
// 			t.Errorf("got %d entries, want %d", len(got), len(want))
// 		}
// 		for k := range got {
// 			if !want[k] {
// 				t.Errorf("got unknown name %q", k)
// 			}
// 		}
// 	}
// }

// // Readdir should pick file created after open, but before readdir.
// func ReadDirPicksUpCreate(t *testing.T, mnt string) {
// 	f, err := os.Open(mnt)
// 	if err != nil {
// 		t.Fatalf("Open: %v", err)
// 	}

// 	if err := ioutil.WriteFile(mnt+"/file", []byte{42}, 0644); err != nil {
// 		t.Fatalf("WriteFile: %v", err)
// 	}
// 	names, err := f.Readdirnames(-1)
// 	if err != nil {
// 		t.Fatalf("ReadDir: %v", err)
// 	}
// 	f.Close()

// 	if len(names) != 1 || names[0] != "file" {
// 		t.Errorf("missing file created after opendir")
// 	}
// }

// // LinkUnlinkRename implements rename with a link/unlink sequence
// func LinkUnlinkRename(t *testing.T, mnt string) {
// 	content := []byte("hello")
// 	tmp := mnt + "/tmpfile"
// 	if err := ioutil.WriteFile(tmp, content, 0644); err != nil {
// 		t.Fatalf("WriteFile %q: %v", tmp, err)
// 	}

// 	dest := mnt + "/file"
// 	if err := syscall.Link(tmp, dest); err != nil {
// 		t.Fatalf("Link %q %q: %v", tmp, dest, err)
// 	}
// 	if err := syscall.Unlink(tmp); err != nil {
// 		t.Fatalf("Unlink %q: %v", tmp, err)
// 	}

// 	if back, err := ioutil.ReadFile(dest); err != nil {
// 		t.Fatalf("Read %q: %v", dest, err)
// 	} else if bytes.Compare(back, content) != 0 {
// 		t.Fatalf("Read got %q want %q", back, content)
// 	}
// }
