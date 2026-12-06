mod async_fs;
mod errors;
mod reply;
pub mod runtime;
mod utils;

use std::collections::HashMap;
use std::ffi::{CString, OsStr, OsString};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

pub use async_fs::{AsyncFileSystem, AsyncFileSystemImpl};
use async_trait::async_trait;
use derive_more::{Deref, DerefMut, From};
pub use errors::{HookFsError as Error, Result};
use fuser::*;
use libc::{c_void, lgetxattr, llistxattr, lremovexattr, lsetxattr};
use nix::dir;
use nix::errno::Errno;
use nix::fcntl::{open, readlink, renameat, AtFlags, OFlag, AT_FDCWD};
use nix::sys::{stat, statfs};
use nix::unistd::{
    close, fchownat, fsync, linkat, mkdir, symlinkat, truncate, unlink, AccessFlags, Gid, Uid,
};
pub use reply::Reply;
use reply::*;
use runtime::spawn_blocking;
use slab::Slab;
use tokio::sync::RwLock;
use tracing::{debug, error, instrument, trace};
use utils::*;

use crate::injector::{Injector, Method, MultiInjector};

// use fuse::consts::FOPEN_DIRECT_IO;

macro_rules! inject {
    ($self:ident, $method:ident, $path:expr) => {
        if $self.enable_injection.load(Ordering::SeqCst) {
            $self
                .injector
                .read()
                .await
                .inject(&Method::$method, $self.rebuild_path($path)?.as_path())
                .await?;
        }
    };
}

macro_rules! inject_with_ino {
    ($self:ident, $method:ident, $ino:ident) => {{
        let inode_map = $self.inode_map.read().await;
        if let Ok(path) = inode_map.get_path($ino) {
            let path = path.to_owned();
            trace!("getting attr from path {}", path.display());
            drop(inode_map);
            inject!($self, $method, &path);
        }
    }};
}

macro_rules! inject_with_fh {
    ($self:ident, $method:ident, $fh:ident) => {{
        let opened_files = $self.opened_files.read().await;
        if let Ok(file) = opened_files.get($fh as usize) {
            let path = file.original_path().to_owned();
            drop(opened_files);
            inject!($self, $method, &path);
        }
    }};
}

macro_rules! inject_write_data {
    ($self:ident, $fh:ident, $data:ident) => {{
        let opened_files = $self.opened_files.read().await;
        if let Ok(file) = opened_files.get($fh as usize) {
            let path = file.original_path().to_owned();
            trace!("Write data before inject {:?}", $data);
            $self
                .injector
                .read()
                .await
                .inject_write_data($self.rebuild_path(path)?.as_path(), &mut $data)?;
            trace!("Write data after inject {:?}", $data);
        }
    }};
}

macro_rules! inject_with_dir_fh {
    ($self:ident, $method:ident, $fh:ident) => {{
        let opened_dirs = $self.opened_dirs.read().await;
        if let Ok(dir) = opened_dirs.get($fh as usize) {
            let path = dir.original_path().to_owned();
            drop(opened_dirs);
            inject!($self, $method, &path);
        }
    }};
}

macro_rules! inject_with_parent_and_name {
    ($self:ident, $method:ident, $parent:ident, $name:expr) => {{
        let inode_map = $self.inode_map.read().await;
        if let Ok(parent_path) = inode_map.get_path($parent) {
            let old_path = parent_path.join($name);
            trace!("get path: {}", old_path.display());
            drop(inode_map);
            inject!($self, $method, old_path.as_path());
        }
    }};
}

macro_rules! inject_attr {
    ($self:ident, $attr:ident, $path:expr) => {
        if $self.enable_injection.load(Ordering::SeqCst) {
            $self
                .injector
                .read()
                .await
                .inject_attr(&mut $attr, $self.rebuild_path($path)?.as_path());
        }
    };
}

macro_rules! inject_reply {
    ($self:ident, $method:ident, $path:expr, $reply:ident, $reply_typ:ident) => {
        if $self.enable_injection.load(Ordering::SeqCst) {
            trace!("before inject {:?}", $reply);
            $self.injector.read().await.inject_reply(
                &Method::$method,
                $self.rebuild_path($path)?.as_path(),
                &mut Reply::$reply_typ(&mut $reply),
            )?;
            trace!("after inject {:?}", $reply);
        }
    };
}

#[derive(Debug)]
pub struct HookFs {
    mount_path: PathBuf,
    original_path: PathBuf,

    enable_injection: AtomicBool,

    opened_files: RwLock<FhMap<File>>,

    opened_dirs: RwLock<FhMap<Dir>>,

    pub injector: RwLock<MultiInjector>,

    // map from inode to real path
    inode_map: RwLock<InodeMap>,
}

#[derive(Debug, Default)]
struct Node {
    pub ref_count: u64,
    // TODO: optimize paths with a combination data structure
    paths: Vec<PathBuf>,
}

impl Node {
    fn get_path(&self) -> Option<&Path> {
        self.paths.last().map(|item| item.as_path())
    }

    fn insert(&mut self, path: PathBuf) {
        for p in self.paths.iter() {
            if p == &path {
                return;
            }
        }

        self.paths.push(path);
    }

    fn remove(&mut self, path: &Path) {
        self.paths.retain(|x| x != path);
    }
}

#[derive(Debug, Deref, DerefMut, From)]
struct InodeMap(HashMap<u64, Node>);

impl InodeMap {
    fn get_path(&self, inode: u64) -> Result<&Path> {
        self.0
            .get(&inode)
            .and_then(|item| item.get_path())
            .ok_or(Error::InodeNotFound { inode })
    }

    fn increase_ref(&mut self, inode: u64) {
        if let Some(node) = self.0.get_mut(&inode) {
            node.ref_count += 1;
        }
    }

    fn decrease_ref(&mut self, inode: u64, nlookup: u64) {
        if let Some(node) = self.0.get_mut(&inode) {
            if node.ref_count <= nlookup {
                self.0.remove(&inode);
            }
        }
    }

    fn insert_path<P: AsRef<Path>>(&mut self, inode: u64, path: P) {
        self.0
            .entry(inode)
            .or_default()
            .insert(path.as_ref().to_owned());
    }

    fn remove_path<P: AsRef<Path>>(&mut self, inode: u64, path: P) {
        match self.0.get_mut(&inode) {
            Some(set) => {
                set.remove(path.as_ref());
            }
            None => {
                error!("cannot find inode {} in inode_map", inode);
            }
        }
    }
}

#[derive(Debug, Deref, DerefMut, From)]
struct FhMap<T>(Slab<T>);

impl<T> FhMap<T> {
    fn get(&self, key: usize) -> Result<&T> {
        self.0.get(key).ok_or(Error::FhNotFound { fh: key as u64 })
    }
    fn get_mut(&mut self, key: usize) -> Result<&mut T> {
        self.0
            .get_mut(key)
            .ok_or(Error::FhNotFound { fh: key as u64 })
    }
}

#[derive(Debug)]
pub struct Dir {
    dir: dir::Dir,
    original_path: PathBuf,
}

impl Dir {
    fn new<P: AsRef<Path>>(dir: dir::Dir, path: P) -> Dir {
        Dir {
            dir,
            original_path: path.as_ref().to_owned(),
        }
    }
    fn original_path(&self) -> &Path {
        &self.original_path
    }
}

impl std::ops::Deref for Dir {
    type Target = dir::Dir;

    fn deref(&self) -> &Self::Target {
        &self.dir
    }
}

impl std::ops::DerefMut for Dir {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.dir
    }
}

#[derive(Debug)]
pub struct File {
    pub fd: RawFd,
    ino: u64,
    original_path: PathBuf,
}

impl File {
    fn new<P: AsRef<Path>>(fd: RawFd, ino: u64, path: P) -> File {
        File {
            fd,
            ino,
            original_path: path.as_ref().to_owned(),
        }
    }
    fn original_path(&self) -> &Path {
        &self.original_path
    }
}

unsafe impl Send for Dir {}
unsafe impl Sync for Dir {}

impl HookFs {
    pub fn new<P1: AsRef<Path>, P2: AsRef<Path>>(
        mount_path: P1,
        original_path: P2,
        injector: MultiInjector,
    ) -> HookFs {
        let mut inode_map = InodeMap::from(HashMap::new());
        inode_map.insert_path(1, original_path.as_ref());

        let inode_map = RwLock::new(inode_map);

        HookFs {
            mount_path: mount_path.as_ref().to_owned(),
            original_path: original_path.as_ref().to_owned(),
            opened_files: RwLock::new(FhMap::from(Slab::new())),
            opened_dirs: RwLock::new(FhMap::from(Slab::new())),
            injector: RwLock::new(injector),
            inode_map,
            enable_injection: AtomicBool::from(false),
        }
    }

    pub fn enable_injection(&self) {
        self.enable_injection.store(true, Ordering::SeqCst);
    }

    pub fn disable_injection(&self) {
        self.enable_injection.store(false, Ordering::SeqCst);

        // TODO: create a standalone runtime only for interrupt is too ugly.
        //       this RWLock is actually redundant, and the injector is rarely written.
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let injector = self.injector.read().await;
            injector.interrupt();
        });
    }

    pub fn rebuild_path<P: AsRef<Path>>(&self, path: P) -> Result<PathBuf> {
        let path_tail = path.as_ref().strip_prefix(self.original_path.as_path())?;
        let path = self.mount_path.join(path_tail);

        Ok(path)
    }
}

impl HookFs {
    async fn get_file_attr(&self, path: &Path) -> Result<FileAttr> {
        let mut attr = async_stat(path)
            .await
            .map(convert_libc_stat_to_fuse_stat)??;

        trace!("before inject attr {:?}", &attr);
        inject_attr!(self, attr, path);
        trace!("after inject attr {:?}", &attr);

        Ok(attr)
    }
}

#[async_trait]
impl AsyncFileSystemImpl for HookFs {
    fn init(&self) -> Result<()> {
        trace!("init");

        stat::umask(stat::Mode::from_bits_truncate(0));

        Ok(())
    }

    fn destroy(&self) {
        trace!("destroy");
    }

    #[instrument(skip(self))]
    async fn lookup(&self, parent: u64, name: OsString) -> Result<Entry> {
        trace!("lookup");
        inject_with_parent_and_name!(self, LOOKUP, parent, &name);

        let mut inode_map = self.inode_map.write().await;
        let path = {
            let parent_path = inode_map.get_path(parent)?;
            parent_path.join(name)
        };
        trace!("lookup in {}", path.display());

        let stat = self.get_file_attr(&path).await?;

        trace!("insert ({}, {}) into inode_map", stat.ino.0, path.display());
        inode_map.insert_path(stat.ino.0, path.clone());
        inode_map.increase_ref(stat.ino.0);
        // TODO: support generation number
        // this can be implemented with ioctl FS_IOC_GETVERSION
        trace!("return with {:?}", stat);

        let mut reply = Entry::new(stat, 0);
        inject_reply!(self, LOOKUP, path.as_path(), reply, Entry);

        Ok(reply)
    }

    #[instrument(skip(self))]
    async fn forget(&self, ino: u64, nlookup: u64) {
        trace!("forget");
        self.inode_map.write().await.decrease_ref(ino, nlookup)
    }

    #[instrument(skip(self))]
    async fn getattr(&self, ino: u64, fh: Option<u64>) -> Result<Attr> {
        trace!("getattr");

        let opened_files = self.opened_files.read().await;
        let file = fh
            .and_then(|fh| opened_files.get(fh as usize).ok())
            .filter(|file| file.ino == ino)
            .or_else(|| {
                opened_files
                    .iter()
                    .find_map(|(_, file)| (file.ino == ino).then_some(file))
            });
        let (mut stat, path) = if let Some(file) = file {
            let path = file.original_path().to_owned();
            let fd = nix::unistd::dup(unsafe { BorrowedFd::borrow_raw(file.fd) })?;
            drop(opened_files);
            let paths = {
                let inode_map = self.inode_map.read().await;
                inode_map
                    .get(&ino)
                    .map(|node| node.paths.clone())
                    .unwrap_or_default()
            };
            let (fd, path) = spawn_blocking(move || -> Result<_> {
                let descriptor_stat = stat::fstat(&fd)?;
                let path = paths
                    .into_iter()
                    .rev()
                    .find(|path| {
                        stat::lstat(path).is_ok_and(|candidate_stat| {
                            candidate_stat.st_dev == descriptor_stat.st_dev
                                && candidate_stat.st_ino == descriptor_stat.st_ino
                        })
                    })
                    .unwrap_or(path);
                Ok((fd, path))
            })
            .await??;
            inject!(self, GETATTR, &path);
            let stat = spawn_blocking(move || stat::fstat(&fd)).await??;
            (convert_libc_stat_to_fuse_stat(stat)?, path)
        } else {
            drop(opened_files);
            inject_with_ino!(self, GETATTR, ino);
            let inode_map = self.inode_map.read().await;
            let path = inode_map.get_path(ino)?;
            trace!("getting attr from path {}", path.display());
            let stat = convert_libc_stat_to_fuse_stat(async_stat(path).await?)?;
            (stat, path.to_owned())
        };
        inject_attr!(self, stat, &path);

        trace!("return with {:?}", stat);

        let mut reply = Attr::new(stat);
        inject_reply!(self, GETATTR, &path, reply, Attr);

        Ok(reply)
    }

    #[instrument(skip(self))]
    async fn setattr(
        &self,
        ino: u64,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<std::time::SystemTime>,
        _fh: Option<u64>,
        _crtime: Option<std::time::SystemTime>,
        _chgtime: Option<std::time::SystemTime>,
        _bkuptime: Option<std::time::SystemTime>,
        _flags: Option<u32>,
    ) -> Result<Attr> {
        trace!("setattr");
        inject_with_ino!(self, SETATTR, ino);

        // TODO: support setattr with fh

        let inode_map = self.inode_map.read().await;
        let path = inode_map.get_path(ino)?;

        async_lchown(path, uid, gid).await?;

        if let Some(mode) = mode {
            async_fchmodat(path, mode).await?;
        }

        if let Some(size) = size {
            async_truncate(path, size as i64).await?;
        }

        let times = [convert_time(atime), convert_time(mtime)];
        let cpath = CString::new(path.as_os_str().as_bytes())?;
        async_utimensat(cpath, times).await?;

        let stat = self.get_file_attr(path).await?;
        trace!("return with {:?}", stat);
        let mut reply = Attr::new(stat);
        inject_reply!(self, GETATTR, path, reply, Attr);

        Ok(reply)
    }

    #[instrument(skip(self))]
    async fn readlink(&self, ino: u64) -> Result<Data> {
        trace!("readlink");

        inject_with_ino!(self, READLINK, ino);
        let inode_map = self.inode_map.read().await;
        let link_path = inode_map.get_path(ino)?;

        let path = async_readlink(link_path).await?;

        let path = CString::new(path.as_os_str().as_bytes())?;

        let data = path.as_bytes_with_nul();
        trace!("reply with data: {:?}", data);

        let mut reply = Data::new(path.into_bytes());
        inject_reply!(self, READLINK, &link_path, reply, Data);

        Ok(reply)
    }

    #[instrument(skip(self))]
    async fn mknod(
        &self,
        parent: u64,
        name: OsString,
        mode: u32,
        _umask: u32,
        rdev: u32,
        uid: u32,
        gid: u32,
    ) -> Result<Entry> {
        trace!("mknod");
        inject_with_parent_and_name!(self, MKNOD, parent, &name);

        let mut inode_map = self.inode_map.write().await;
        let parent_path = inode_map.get_path(parent)?;
        let path = parent_path.join(&name);
        inject!(self, MKNOD, path.as_path());
        let cpath = CString::new(path.as_os_str().as_bytes())?;

        trace!("mknod for {:?}", cpath);

        async_mknod(cpath, mode, rdev as u64).await?;
        async_lchown(&path, Some(uid), Some(gid)).await?;

        let stat = self.get_file_attr(&path).await?;
        inode_map.insert_path(stat.ino.0, path.clone());
        inode_map.increase_ref(stat.ino.0);
        let mut reply = Entry::new(stat, 0);
        inject_reply!(self, LOOKUP, path.as_path(), reply, Entry);

        Ok(reply)
    }

    #[instrument(skip(self))]
    async fn mkdir(
        &self,
        parent: u64,
        name: OsString,
        mode: u32,
        _umask: u32,
        uid: u32,
        gid: u32,
    ) -> Result<Entry> {
        trace!("mkdir");
        inject_with_parent_and_name!(self, MKDIR, parent, &name);

        let mut inode_map = self.inode_map.write().await;
        let path = {
            let parent_path = inode_map.get_path(parent)?;
            parent_path.join(&name)
        };

        let mode = stat::Mode::from_bits_truncate(mode);
        trace!("create directory with mode: {:?}", mode);
        async_mkdir(&path, mode).await?;
        trace!("setting owner {}:{}", uid, gid);
        async_lchown(&path, Some(uid), Some(gid)).await?;

        let stat = self.get_file_attr(&path).await?;
        inode_map.insert_path(stat.ino.0, path.clone());
        inode_map.increase_ref(stat.ino.0);
        let mut reply = Entry::new(stat, 0);
        inject_reply!(self, LOOKUP, path.as_path(), reply, Entry);

        Ok(reply)
    }

    #[instrument(skip(self))]
    async fn unlink(&self, parent: u64, name: OsString) -> Result<()> {
        trace!("unlink");
        inject_with_parent_and_name!(self, UNLINK, parent, &name);

        let mut inode_map = self.inode_map.write().await;
        let path = {
            let parent_path = inode_map.get_path(parent)?;
            parent_path.join(name)
        };

        let stat = self.get_file_attr(&path).await?;

        trace!("unlinking {}", path.display());
        async_unlink(&path).await?;

        trace!("remove {:x} from inode_map", &stat.ino.0);
        inode_map.remove_path(stat.ino.0, &path);

        Ok(())
    }

    #[instrument(skip(self))]
    async fn rmdir(&self, parent: u64, name: OsString) -> Result<()> {
        trace!("rmdir");
        inject_with_parent_and_name!(self, RMDIR, parent, &name);

        let mut inode_map = self.inode_map.write().await;
        let path = {
            let parent_path = inode_map.get_path(parent)?;
            parent_path.join(name)
        };

        let stat = self.get_file_attr(&path).await?;

        let cpath = CString::new(path.as_os_str().as_bytes())?;
        async_rmdir(cpath).await?;

        trace!("remove {:x} from inode_map", &stat.ino.0);
        inode_map.remove_path(stat.ino.0, &path);

        Ok(())
    }

    #[instrument(skip(self))]
    async fn symlink(
        &self,
        parent: u64,
        name: OsString,
        link: PathBuf,
        uid: u32,
        gid: u32,
    ) -> Result<Entry> {
        trace!("symlink");
        inject_with_parent_and_name!(self, SYMLINK, parent, &name);

        let mut inode_map = self.inode_map.write().await;
        let path = {
            let parent_path = inode_map.get_path(parent)?;
            parent_path.join(&name)
        };

        trace!("create symlink: {} => {}", path.display(), link.display());

        let path_clone = path.clone();
        spawn_blocking(move || symlinkat(&link, AT_FDCWD, &path_clone)).await??;

        trace!("setting owner {}:{}", uid, gid);
        async_lchown(&path, Some(uid), Some(gid)).await?;

        let stat = self.get_file_attr(&path).await?;
        inode_map.insert_path(stat.ino.0, path.clone());
        inode_map.increase_ref(stat.ino.0);
        let mut reply = Entry::new(stat, 0);
        inject_reply!(self, LOOKUP, path.as_path(), reply, Entry);

        Ok(reply)
    }

    #[instrument(skip(self))]
    async fn rename(
        &self,
        parent: u64,
        name: OsString,
        newparent: u64,
        newname: OsString,
        _flags: u32,
    ) -> Result<()> {
        trace!("rename");
        inject_with_parent_and_name!(self, RENAME, parent, &name);

        let mut inode_map = self.inode_map.write().await;
        let old_path = {
            let parent_path = inode_map.get_path(parent)?;
            parent_path.join(&name)
        };
        trace!("get original path: {}", old_path.display());

        let parent_path = inode_map.get_path(parent)?;
        let old_path = parent_path.join(&name);

        let new_parent_path = inode_map.get_path(newparent)?;
        let new_path = new_parent_path.join(&newname);

        trace!("get new path: {}", new_path.display());
        trace!(
            "rename from {} to {}",
            old_path.display(),
            new_path.display()
        );

        let new_path_clone = new_path.clone();
        let old_path_clone = old_path.clone();
        spawn_blocking(move || renameat(AT_FDCWD, &old_path_clone, AT_FDCWD, &new_path_clone))
            .await??;

        let stat = self.get_file_attr(&new_path).await?;
        trace!("remove ({:x}, {})", stat.ino.0, old_path.display());
        inode_map.remove_path(stat.ino.0, &old_path);
        trace!("insert ({:x}, {})", stat.ino.0, new_path.display());
        inode_map.insert_path(stat.ino.0, &new_path);

        Ok(())
    }

    #[instrument(skip(self))]
    async fn link(&self, ino: u64, newparent: u64, newname: OsString) -> Result<Entry> {
        trace!("link");
        inject_with_ino!(self, LINK, ino);

        let mut inode_map = self.inode_map.write().await;
        let original_path = inode_map.get_path(ino)?.to_owned();
        let new_parent_path = inode_map.get_path(newparent)?.to_owned();
        let new_path = new_parent_path.join(&newname);

        trace!(
            "link from {} to {}",
            new_path.display(),
            original_path.display()
        );

        let new_path_clone = new_path.clone();
        spawn_blocking(move || {
            linkat(
                AT_FDCWD,
                &original_path,
                AT_FDCWD,
                &new_path_clone,
                AtFlags::empty(),
            )
        })
        .await??;

        let stat = self.get_file_attr(&new_path).await?;
        inode_map.insert_path(stat.ino.0, new_path.clone());
        inode_map.increase_ref(stat.ino.0);
        let mut reply = Entry::new(stat, 0);
        inject_reply!(self, LOOKUP, new_path.as_path(), reply, Entry);

        Ok(reply)
    }

    #[instrument(skip(self))]
    async fn open(&self, ino: u64, flags: i32) -> Result<Open> {
        trace!("open");
        inject_with_ino!(self, OPEN, ino);

        // TODO: support direct io
        if flags & libc::O_DIRECT != 0 {
            debug!("direct io flag is ignored directly")
        }
        // filter out append. The kernel layer will translate the
        // offsets for us appropriately.
        let filtered_flags = flags & (!libc::O_APPEND) & (!libc::O_DIRECT);
        let filtered_flags = OFlag::from_bits_truncate(filtered_flags);

        let inode_map = self.inode_map.read().await;
        let path = inode_map.get_path(ino)?;

        trace!("open with flags: {:?}", filtered_flags);

        let fd = async_open(path, filtered_flags, stat::Mode::S_IRWXU).await?;
        let fh = self
            .opened_files
            .write()
            .await
            .insert(File::new(fd, ino, path)) as u64;

        trace!("return with fh: {}, flags: {}", fh, 0);

        let mut reply = Open::new(fh, FopenFlags::empty());
        inject_reply!(self, OPEN, path, reply, Open);
        // TODO: force DIRECT_IO is not a great option
        Ok(reply)
    }

    #[instrument(skip(self))]
    async fn read(
        &self,
        _ino: u64,
        fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
    ) -> Result<Data> {
        trace!("read");
        inject_with_fh!(self, READ, fh);

        let opened_files = self.opened_files.read().await;
        let file = opened_files.get(fh as usize)?;
        let buf = async_read(file.fd, size as usize, offset).await?;

        let mut reply = Data::new(buf);
        inject_reply!(self, READ, &file.original_path(), reply, Data);
        Ok(reply)
    }

    #[instrument(skip(self, data))]
    async fn write(
        &self,
        _ino: u64,
        fh: u64,
        offset: i64,
        mut data: Vec<u8>,
        _write_flags: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
    ) -> Result<Write> {
        trace!("write");
        inject_with_fh!(self, WRITE, fh);
        inject_write_data!(self, fh, data);
        let opened_files = self.opened_files.read().await;
        let file = opened_files.get(fh as usize)?;

        let size = async_write(file.fd, data, offset).await?;
        let mut reply = Write::new(size as u32);
        inject_reply!(self, WRITE, file.original_path(), reply, Write);
        Ok(reply)
    }

    #[instrument(skip(self))]
    async fn flush(&self, _ino: u64, fh: u64, _lock_owner: u64) -> Result<()> {
        trace!("flush");
        inject_with_fh!(self, FLUSH, fh);

        // flush is implemented with fsync. Is it the correct way?
        let opened_files = self.opened_files.read().await;
        let fd: RawFd = {
            let file = opened_files.get(fh as usize)?;
            file.fd
        };
        spawn_blocking(move || {
            // The opened_files read guard prevents release from closing this descriptor.
            fsync(unsafe { BorrowedFd::borrow_raw(fd) })
        })
        .await??;
        Ok(())
    }

    #[instrument(skip(self))]
    async fn release(
        &self,
        _ino: u64,
        fh: u64,
        _flags: i32,
        _lock_owner: Option<u64>,
        _flush: bool,
    ) -> Result<()> {
        trace!("release");

        let mut opened_files = self.opened_files.write().await;
        if let Ok(file) = opened_files.get(fh as usize) {
            async_close(file.fd).await?;
        }
        opened_files.remove(fh as usize);
        Ok(())
    }

    #[instrument(skip(self))]
    async fn fsync(&self, _ino: u64, fh: u64, _datasync: bool) -> Result<()> {
        trace!("fsync");
        inject_with_fh!(self, FSYNC, fh);

        let opened_files = self.opened_files.read().await;
        let fd: RawFd = {
            let file = opened_files.get(fh as usize)?;
            file.fd
        };

        spawn_blocking(move || {
            // The opened_files read guard prevents release from closing this descriptor.
            fsync(unsafe { BorrowedFd::borrow_raw(fd) })
        })
        .await??;

        Ok(())
    }

    #[instrument(skip(self))]
    async fn opendir(&self, ino: u64, flags: i32) -> Result<Open> {
        trace!("opendir");
        inject_with_ino!(self, OPENDIR, ino);

        let inode_map = self.inode_map.read().await;
        let path = { inode_map.get_path(ino)?.to_owned() };
        let filtered_flags = flags & (!libc::O_APPEND);
        let filtered_flags = OFlag::from_bits_truncate(filtered_flags);

        let path_clone = path.clone();
        let dir = spawn_blocking(move || {
            trace!("opening directory {}", path_clone.display());
            dir::Dir::open(&path_clone, filtered_flags, stat::Mode::S_IRWXU)
        })
        .await??;
        trace!("directory {} opened", path.display());
        let fh = self.opened_dirs.write().await.insert(Dir::new(dir, &path)) as u64;
        trace!("return with fh: {}, flags: {}", fh, flags);

        let mut reply = Open::new(fh, FopenFlags::empty());
        inject_reply!(self, OPENDIR, &path, reply, Open);
        Ok(reply)
    }

    #[instrument(skip(self))]
    async fn readdir(
        &self,
        _ino: u64,
        fh: u64,
        offset: i64,
        reply: &mut ReplyDirectory,
    ) -> Result<()> {
        trace!("readdir");
        inject_with_dir_fh!(self, READDIR, fh);

        let offset = offset as usize;
        let mut opened_dirs = self.opened_dirs.write().await;
        // TODO: optimize the implementation
        let all_entries: Vec<_> = {
            let dir = opened_dirs.get_mut(fh as usize)?;

            dir.iter().collect()
        };
        if offset >= all_entries.len() {
            trace!("empty reply");
            return Ok(());
        }
        for (index, entry) in all_entries.into_iter().enumerate().skip(offset) {
            let entry = entry?;

            let name = entry.file_name();
            let name = OsStr::from_bytes(name.to_bytes());

            let file_type = convert_filetype(entry.file_type().ok_or(Error::UnknownFileType)?);

            if !reply.add(INodeNo(entry.ino()), (index + 1) as u64, file_type, name) {
                trace!("add file {:?}", entry);
            } else {
                trace!("buffer is full");
                break;
            }
        }

        trace!("iterated all files");
        Ok(())
    }

    #[instrument(skip(self))]
    async fn releasedir(&self, _ino: u64, fh: u64, _flags: i32) -> Result<()> {
        trace!("releasedir");

        self.opened_dirs.write().await.remove(fh as usize);
        Ok(())
    }

    #[instrument(skip(self))]
    async fn fsyncdir(&self, ino: u64, _fh: u64, _datasync: bool) -> Result<()> {
        trace!("fsyncdir");
        let path = self.inode_map.read().await.get_path(ino)?.to_owned();
        inject!(self, FSYNCDIR, &path);

        spawn_blocking(move || -> Result<_> {
            std::fs::File::open(path)?.sync_all()?;

            Ok(())
        })
        .await??;
        Ok(())
    }

    #[instrument(skip(self))]
    async fn statfs(&self, ino: u64) -> Result<StatFs> {
        trace!("statfs");
        inject_with_ino!(self, STATFS, ino);

        let inode_map = self.inode_map.read().await;
        let path = inode_map.get_path(ino)?.to_owned();

        let origin_path = self.original_path.clone();
        let stat = spawn_blocking(move || statfs::statfs(&origin_path)).await??;

        let mut reply = StatFs::new(
            stat.blocks(),
            stat.blocks_free(),
            stat.blocks_available(),
            stat.files(),
            stat.files_free(),
            stat.block_size() as u32,
            stat.maximum_name_length() as u32,
            stat.block_size() as u32,
        );
        inject_reply!(self, STATFS, &path, reply, StatFs);

        Ok(reply)
    }

    #[instrument(skip(self))]
    async fn setxattr(
        &self,
        ino: u64,
        name: OsString,
        value: Vec<u8>,
        flags: i32,
        _position: u32,
    ) -> Result<()> {
        trace!("setxattr");
        inject_with_ino!(self, SETXATTR, ino);

        let inode_map = self.inode_map.read().await;
        let path = inode_map.get_path(ino)?.to_owned();
        let path = CString::new(path.as_os_str().as_bytes())?;
        let name = CString::new(name.as_bytes())?;

        async_setxattr(path, name, value, flags).await?;

        Ok(())
    }

    #[instrument(skip(self))]
    async fn getxattr(&self, ino: u64, name: OsString, size: u32) -> Result<Xattr> {
        trace!("getxattr");
        inject_with_ino!(self, GETXATTR, ino);

        let inode_map = self.inode_map.read().await;
        let path = inode_map.get_path(ino)?;
        let cpath = CString::new(path.as_os_str().as_bytes())?;
        let name = CString::new(name.as_bytes())?;

        let data = async_getxattr(cpath, name, size as usize).await?;

        let mut reply = if size == 0 {
            trace!("return with size {}", data.len());
            Xattr::size(data.len() as u32)
        } else {
            trace!("return with data {:?}", data.as_slice());
            Xattr::data(data)
        };
        inject_reply!(self, GETXATTR, path, reply, Xattr);

        Ok(reply)
    }

    #[instrument(skip(self))]
    async fn listxattr(&self, ino: u64, size: u32) -> Result<Xattr> {
        trace!("listxattr");
        inject_with_ino!(self, LISTXATTR, ino);

        let inode_map = self.inode_map.read().await;
        let path = inode_map.get_path(ino)?.to_owned();
        let cpath = CString::new(path.as_os_str().as_bytes())?;

        let buf = vec![0u8; size as usize];

        let shared_buf = std::sync::Arc::new(buf);
        let buf_clone = shared_buf.clone();

        let ret = spawn_blocking(move || {
            let path_ptr = &cpath.as_bytes_with_nul()[0] as *const u8 as *const libc::c_char;
            let buf_ptr = buf_clone.as_slice() as *const [u8] as *mut [u8] as *mut libc::c_char;
            unsafe { llistxattr(path_ptr, buf_ptr, size as usize) }
        })
        .await?;

        if ret == -1 {
            return Err(Error::last());
        }

        let mut reply = if size == 0 {
            Xattr::size(ret as u32)
        } else {
            Xattr::data(shared_buf.as_slice().to_owned())
        };
        inject_reply!(self, LISTXATTR, path, reply, Xattr);

        Ok(reply)
    }

    #[instrument(skip(self))]
    async fn removexattr(&self, ino: u64, name: OsString) -> Result<()> {
        trace!("removexattr");
        inject_with_ino!(self, REMOVEXATTR, ino);

        let inode_map = self.inode_map.read().await;
        let path = inode_map.get_path(ino)?.to_owned();
        let path = CString::new(path.as_os_str().as_bytes())?;
        let name = CString::new(name.as_bytes())?;

        let ret = spawn_blocking(move || {
            let path_ptr = &path.as_bytes_with_nul()[0] as *const u8 as *const libc::c_char;
            let name_ptr = &name.as_bytes_with_nul()[0] as *const u8 as *const libc::c_char;
            unsafe { lremovexattr(path_ptr, name_ptr) }
        })
        .await?;

        if ret == -1 {
            return Err(Error::last());
        }
        Ok(())
    }

    #[instrument(skip(self))]
    async fn access(&self, ino: u64, mask: i32) -> Result<()> {
        trace!("access");
        inject_with_ino!(self, ACCESS, ino);

        let inode_map = self.inode_map.read().await;
        let path = inode_map.get_path(ino)?.to_owned();
        let mask = AccessFlags::from_bits_truncate(mask);
        let path_clone = path.to_path_buf();

        spawn_blocking(move || nix::unistd::access(&path_clone, mask)).await??;

        Ok(())
    }

    #[instrument(skip(self))]
    async fn create(
        &self,
        parent: u64,
        name: OsString,
        mode: u32,
        _umask: u32,
        flags: i32,
        uid: u32,
        gid: u32,
    ) -> Result<Create> {
        trace!("create");
        inject_with_parent_and_name!(self, CREATE, parent, &name);

        let mut inode_map = self.inode_map.write().await;
        let path = {
            let parent_path = inode_map.get_path(parent)?;
            parent_path.join(name)
        };

        let filtered_flags = flags & (!libc::O_APPEND);
        let filtered_flags = OFlag::from_bits_truncate(filtered_flags);
        let mode = stat::Mode::from_bits_truncate(mode);

        trace!("create with flags: {:?}, mode: {:?}", filtered_flags, mode);
        let fd = async_open(&path, filtered_flags, mode).await?;
        trace!("setting owner {}:{} for file", uid, gid);
        async_lchown(&path, Some(uid), Some(gid)).await?;

        let stat = self.get_file_attr(&path).await?;
        let fh = self
            .opened_files
            .write()
            .await
            .insert(File::new(fd, stat.ino.0, &path));

        // TODO: support generation number
        // this can be implemented with ioctl FS_IOC_GETVERSION
        trace!("return with stat: {:?} fh: {}", stat, fh);
        inode_map.insert_path(stat.ino.0, path.clone());
        inode_map.increase_ref(stat.ino.0);
        let mut reply = Create::new(stat, 0, fh as u64, FopenFlags::empty());
        inject_reply!(self, CREATE, path.as_path(), reply, Create);
        Ok(reply)
    }

    #[instrument(skip(self))]
    async fn getlk(
        &self,
        _ino: u64,
        _fh: u64,
        _lock_owner: u64,
        _start: u64,
        _end: u64,
        _typ: i32,
        _pid: u32,
    ) -> Result<Lock> {
        trace!("getlk");
        // kernel will implement for hookfs
        Err(Error::Sys(Errno::ENOSYS))
    }

    #[instrument(skip(self))]
    async fn setlk(
        &self,
        _ino: u64,
        _fh: u64,
        _lock_owner: u64,
        _start: u64,
        _end: u64,
        _typ: i32,
        _pid: u32,
        _sleep: bool,
    ) -> Result<()> {
        trace!("setlk");
        Err(Error::Sys(Errno::ENOSYS))
    }

    #[instrument(skip(self))]
    async fn bmap(&self, _ino: u64, _blocksize: u32, _idx: u64, reply: ReplyBmap) {
        error!("unimplemented");
        reply.error(fuser::Errno::ENOSYS);
    }

    #[instrument(skip(self, in_data))]
    async fn ioctl(
        &self,
        _ino: u64,
        fh: u64,
        flags: IoctlFlags,
        cmd: u32,
        in_data: Vec<u8>,
        out_size: u32,
    ) -> Result<Ioctl> {
        trace!("ioctl");
        let (buf_len, reply_len) = validate_ioctl(flags, cmd, in_data.len(), out_size)?;
        let (fd, path) = if flags.contains(IoctlFlags::FUSE_IOCTL_DIR) {
            let opened_dirs = self.opened_dirs.read().await;
            let dir = opened_dirs.get(fh as usize)?;
            let path = dir.original_path().to_owned();
            let fd = nix::unistd::dup(dir.as_fd())?;
            (fd, path)
        } else {
            let opened_files = self.opened_files.read().await;
            let file = opened_files.get(fh as usize)?;
            let path = file.original_path().to_owned();
            let fd = nix::unistd::dup(unsafe { BorrowedFd::borrow_raw(file.fd) })?;
            (fd, path)
        };
        inject!(self, IOCTL, &path);

        let (ret, out_data) = async_ioctl(fd, cmd, in_data, reply_len, buf_len).await?;

        let mut reply = Ioctl::new(ret, out_data);
        inject_reply!(self, IOCTL, &path, reply, Ioctl);
        Ok(reply)
    }
}

async fn async_setxattr(path: CString, name: CString, data: Vec<u8>, flags: i32) -> Result<()> {
    spawn_blocking(move || {
        let path_ptr = &path.as_bytes_with_nul()[0] as *const u8 as *const libc::c_char;
        let name_ptr = &name.as_bytes_with_nul()[0] as *const u8 as *const libc::c_char;
        let data_ptr = &data[0] as *const u8 as *const libc::c_void;
        let ret = unsafe { lsetxattr(path_ptr, name_ptr, data_ptr, data.len(), flags) };

        if ret == -1 {
            Err(Error::last())
        } else {
            Ok(())
        }
    })
    .await?
}

async fn async_getxattr(path: CString, name: CString, size: usize) -> Result<Vec<u8>> {
    spawn_blocking(move || {
        let mut buf = vec![0; size];

        let path_ptr = &path.as_bytes_with_nul()[0] as *const u8 as *const libc::c_char;
        let name_ptr = &name.as_bytes_with_nul()[0] as *const u8 as *const libc::c_char;
        let buf_ptr = buf.as_slice() as *const [u8] as *mut [u8] as *mut libc::c_void;

        let ret = unsafe { lgetxattr(path_ptr, name_ptr, buf_ptr, size) };
        if ret == -1 {
            Err(Error::last())
        } else {
            buf.resize(ret as usize, 0);
            Ok(buf)
        }
    })
    .await?
}

async fn async_read(fd: RawFd, count: usize, offset: i64) -> Result<Vec<u8>> {
    spawn_blocking(move || unsafe {
        let mut buf = vec![0; count];
        let ret = libc::pread(fd, buf.as_ptr() as *mut c_void, count, offset);
        if ret == -1 {
            Err(Error::last())
        } else {
            buf.resize(ret as usize, 0);
            Ok(buf)
        }
    })
    .await?
}

async fn async_write(fd: RawFd, data: Vec<u8>, offset: i64) -> Result<isize> {
    spawn_blocking(move || unsafe {
        let ret = libc::pwrite(fd, data.as_ptr() as *const c_void, data.len(), offset);
        if ret == -1 {
            Err(Error::last())
        } else {
            Ok(ret)
        }
    })
    .await?
}

async fn async_stat(path: &Path) -> Result<stat::FileStat> {
    let path_clone = path.to_path_buf();
    trace!("async read stat from path {}", path_clone.display());
    Ok(spawn_blocking(move || stat::lstat(&path_clone)).await??)
}

async fn async_lchown(path: &Path, uid: Option<u32>, gid: Option<u32>) -> Result<()> {
    let path_clone = path.to_path_buf();
    spawn_blocking(move || {
        fchownat(
            AT_FDCWD,
            &path_clone,
            uid.map(Uid::from_raw),
            gid.map(Gid::from_raw),
            AtFlags::AT_SYMLINK_NOFOLLOW,
        )
    })
    .await??;
    Ok(())
}

async fn async_fchmodat(path: &Path, mode: u32) -> Result<()> {
    let path_clone = path.to_path_buf();
    spawn_blocking(move || {
        stat::fchmodat(
            AT_FDCWD,
            &path_clone,
            stat::Mode::from_bits_truncate(mode),
            stat::FchmodatFlags::FollowSymlink,
        )
    })
    .await??;
    Ok(())
}

async fn async_truncate(path: &Path, len: i64) -> Result<()> {
    let path_clone = path.to_path_buf();
    spawn_blocking(move || truncate(&path_clone, len)).await??;
    Ok(())
}

async fn async_utimensat(path: CString, times: [libc::timespec; 2]) -> Result<()> {
    spawn_blocking(move || unsafe {
        let path_ptr = path.as_ptr();
        let ret = libc::utimensat(
            0,
            path_ptr,
            &times as *const [libc::timespec; 2] as *const libc::timespec,
            libc::AT_SYMLINK_NOFOLLOW,
        );

        if ret != 0 {
            Err(Error::last())
        } else {
            Ok(())
        }
    })
    .await??;
    Ok(())
}

async fn async_readlink(path: &Path) -> Result<OsString> {
    let path_clone = path.to_path_buf();
    Ok(spawn_blocking(move || readlink(&path_clone)).await??)
}

async fn async_mknod(path: CString, mode: u32, rdev: u64) -> Result<()> {
    spawn_blocking(move || {
        let path_ptr = path.as_ptr();
        let ret = unsafe { libc::mknod(path_ptr, mode, rdev) };

        if ret != 0 {
            Err(Error::last())
        } else {
            Ok(())
        }
    })
    .await?
}

async fn async_mkdir(path: &Path, mode: stat::Mode) -> Result<()> {
    let path_clone = path.to_path_buf();
    spawn_blocking(move || mkdir(&path_clone, mode)).await??;
    Ok(())
}

async fn async_unlink(path: &Path) -> Result<()> {
    let path_clone = path.to_path_buf();
    spawn_blocking(move || unlink(&path_clone)).await??;
    Ok(())
}

async fn async_rmdir(path: CString) -> Result<()> {
    spawn_blocking(move || {
        let path_ptr = path.as_ptr();
        let ret = unsafe { libc::rmdir(path_ptr) };

        if ret != 0 {
            Err(Error::last())
        } else {
            Ok(())
        }
    })
    .await?
}

async fn async_open(path: &Path, filtered_flags: OFlag, mode: stat::Mode) -> Result<RawFd> {
    let path_clone = path.to_path_buf();
    let fd = spawn_blocking(move || open(&path_clone, filtered_flags, mode)).await??;
    Ok(fd.into_raw_fd())
}

async fn async_close(fd: RawFd) -> Result<()> {
    Ok(spawn_blocking(move || close(fd)).await??)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AllowedIoctl {
    cmd: u32,
    in_len: usize,
    out_lens: &'static [usize],
    buf_len: usize,
    reply_len: usize,
}

// Explicit allowlist of fixed-size, read-only filesystem ioctls that require
// no privileges beyond holding an open descriptor and cannot write past `buf_len`.
const FS_IOC_GETFLAGS: u32 = 0x8008_6601;
const FS_IOC_GETVERSION: u32 = 0x8008_7601;
const FS_IOC_FSGETXATTR: u32 = 0x801c_581f;
const FS_IOC_GETFSLABEL: u32 = 0x8100_9431;

const ALLOWED_IOCTLS: &[AllowedIoctl] = &[
    // Both FS_IOC_GETFLAGS and FS_IOC_GETVERSION encode sizeof(long) (8) in
    // their 64-bit ioctl numbers, but Linux filesystems and callers like
    // e2fsprogs (lsattr) read/write a 4-byte int. Linux >= 5.13
    // fuse_fileattr_get sends out_size = 4 for FS_IOC_GETFLAGS, while older
    // kernels and FS_IOC_GETVERSION send out_size = 8. Cap replies to 4 bytes
    // so FUSE never overwrites memory past a caller's 4-byte buffer.
    AllowedIoctl {
        cmd: FS_IOC_GETFLAGS,
        in_len: 0,
        out_lens: &[4, 8],
        buf_len: 8,
        reply_len: 4,
    },
    AllowedIoctl {
        cmd: FS_IOC_GETVERSION,
        in_len: 0,
        out_lens: &[8],
        buf_len: 8,
        reply_len: 4,
    },
    AllowedIoctl {
        cmd: FS_IOC_FSGETXATTR,
        in_len: 0,
        out_lens: &[28],
        buf_len: 28,
        reply_len: 28,
    },
    AllowedIoctl {
        cmd: FS_IOC_GETFSLABEL,
        in_len: 0,
        out_lens: &[256],
        buf_len: 256,
        reply_len: 256,
    },
];

fn validate_ioctl(
    flags: IoctlFlags,
    cmd: u32,
    in_len: usize,
    out_size: u32,
) -> Result<(usize, usize)> {
    if (flags.bits() & !IoctlFlags::FUSE_IOCTL_DIR.bits()) != 0 {
        return Err(Error::Sys(Errno::ENOTTY));
    }

    let Some(spec) = ALLOWED_IOCTLS.iter().find(|entry| entry.cmd == cmd) else {
        return Err(Error::Sys(Errno::ENOTTY));
    };

    let out_len = out_size as usize;
    if in_len != spec.in_len || !spec.out_lens.contains(&out_len) {
        return Err(Error::Sys(Errno::EINVAL));
    }

    let reply_len = spec.reply_len.min(out_len);
    debug_assert!(in_len <= spec.buf_len && reply_len <= spec.buf_len);
    Ok((spec.buf_len, reply_len))
}

async fn async_ioctl(
    fd: OwnedFd,
    cmd: u32,
    in_data: Vec<u8>,
    out_len: usize,
    buf_len: usize,
) -> Result<(i32, Vec<u8>)> {
    spawn_blocking(move || {
        let mut buf = vec![0u8; buf_len];
        buf[..in_data.len()].copy_from_slice(&in_data);
        let ret = unsafe { libc::ioctl(fd.as_raw_fd(), cmd as libc::Ioctl, buf.as_mut_ptr()) };
        if ret == -1 {
            Err(Error::last())
        } else {
            buf.truncate(out_len);
            Ok((ret, buf))
        }
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn getattr_test_fs(name: &str) -> (PathBuf, HookFs) {
        let directory = std::env::temp_dir().join(format!(
            "toda-getattr-{}-{}-{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&directory).unwrap();
        let fs = HookFs::new(
            directory.with_extension("visible"),
            &directory,
            MultiInjector::build(Vec::new()).unwrap(),
        );
        (directory, fs)
    }

    #[tokio::test]
    async fn getattr_unlinked_file_uses_descriptor_and_original_filter_path() {
        let (directory, fs) = getattr_test_fs("unlink");
        let file = fs
            .create(
                1,
                "file".into(),
                0o600,
                0,
                libc::O_CREAT | libc::O_RDWR,
                Uid::current().as_raw(),
                Gid::current().as_raw(),
            )
            .await
            .unwrap();
        let ino = file.attr.ino.0;
        std::fs::write(directory.join("file"), b"old").unwrap();
        fs.unlink(1, "file".into()).await.unwrap();
        std::fs::write(directory.join("file"), b"replacement").unwrap();
        let replacement = fs.lookup(1, "file".into()).await.unwrap().stat;
        assert_ne!(replacement.ino.0, ino);
        assert_eq!(replacement.size, 11);

        for fh in [Some(file.fh), None] {
            let attr = fs.getattr(ino, fh).await.unwrap().attr;
            assert_eq!(attr.ino.0, ino);
            assert_eq!(attr.size, 3);
            assert_eq!(attr.nlink, 0);
        }

        let visible_path = fs.rebuild_path(directory.join("file")).unwrap();
        *fs.injector.write().await = MultiInjector::build(
            serde_json::from_value(serde_json::json!([{
                "type": "fault", "path": visible_path, "methods": ["GETATTR"],
                "percent": 100, "faults": [{"errno": libc::EIO, "weight": 1}]
            }]))
            .unwrap(),
        )
        .unwrap();
        fs.enable_injection();
        for fh in [Some(file.fh), None] {
            assert!(matches!(
                fs.getattr(ino, fh).await,
                Err(Error::Sys(Errno::EIO))
            ));
        }

        *fs.injector.write().await = MultiInjector::build(
            serde_json::from_value(serde_json::json!([{
                "type": "attrOverride", "path": visible_path,
                "percent": 100, "size": 123, "perm": 0o400
            }]))
            .unwrap(),
        )
        .unwrap();
        for fh in [Some(file.fh), None] {
            let attr = fs.getattr(ino, fh).await.unwrap().attr;
            assert_eq!(attr.ino.0, ino);
            assert_eq!(attr.nlink, 0);
            assert_eq!(attr.size, 123);
            assert_eq!(attr.perm, 0o400);
        }
        fs.release(ino, file.fh, 0, None, false).await.unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn getattr_renamed_open_file_filters_by_current_visible_path() {
        let (directory, fs) = getattr_test_fs("rename-filter");
        std::fs::write(directory.join("old"), b"contents").unwrap();
        let original = fs.lookup(1, "old".into()).await.unwrap().stat;
        let handle = fs.open(original.ino.0, libc::O_RDONLY).await.unwrap().fh;
        fs.rename(1, "old".into(), 1, "new".into(), 0)
            .await
            .unwrap();
        fs.enable_injection();

        for (name, matches) in [("new", true), ("old", false)] {
            let visible_path = directory.with_extension("visible").join(name);
            *fs.injector.write().await = MultiInjector::build(
                serde_json::from_value(serde_json::json!([{
                    "type": "fault", "path": visible_path, "methods": ["GETATTR"],
                    "percent": 100, "faults": [{"errno": libc::EIO, "weight": 1}]
                }]))
                .unwrap(),
            )
            .unwrap();
            for fh in [Some(handle), None] {
                let result = fs.getattr(original.ino.0, fh).await;
                if matches {
                    assert!(matches!(result, Err(Error::Sys(Errno::EIO))));
                } else {
                    let attr = result.unwrap().attr;
                    assert_eq!(attr.ino, original.ino);
                    assert_eq!(attr.size, original.size);
                    assert_eq!(attr.perm, original.perm);
                    assert_eq!(attr.nlink, 1);
                }
            }

            *fs.injector.write().await = MultiInjector::build(
                serde_json::from_value(serde_json::json!([{
                    "type": "attrOverride", "path": visible_path,
                    "percent": 100, "size": 123, "perm": 0o400
                }]))
                .unwrap(),
            )
            .unwrap();
            for fh in [Some(handle), None] {
                let attr = fs.getattr(original.ino.0, fh).await.unwrap().attr;
                assert_eq!(attr.ino, original.ino);
                assert_eq!(attr.nlink, 1);
                assert_eq!(attr.size, if matches { 123 } else { original.size });
                assert_eq!(attr.perm, if matches { 0o400 } else { original.perm });
            }

            *fs.injector.write().await = MultiInjector::build(Vec::new()).unwrap();
            for fh in [Some(handle), None] {
                let attr = fs.getattr(original.ino.0, fh).await.unwrap().attr;
                assert_eq!(attr.ino, original.ino);
                assert_eq!(attr.size, original.size);
                assert_eq!(attr.perm, original.perm);
                assert_eq!(attr.nlink, 1);
            }
        }
        assert_eq!(std::fs::read(directory.join("new")).unwrap(), b"contents");
        fs.release(original.ino.0, handle, 0, None, false)
            .await
            .unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn getattr_rename_overwrite_filters_by_remaining_hard_link() {
        let (directory, fs) = getattr_test_fs("rename-hard-link");
        std::fs::write(directory.join("source"), b"replacement").unwrap();
        std::fs::write(directory.join("destination"), b"old").unwrap();
        std::fs::hard_link(directory.join("destination"), directory.join("alias")).unwrap();
        let alias = fs.lookup(1, "alias".into()).await.unwrap().stat;
        let destination = fs.lookup(1, "destination".into()).await.unwrap().stat;
        assert_eq!(alias.ino, destination.ino);
        assert_eq!(destination.nlink, 2);
        let handle = fs.open(destination.ino.0, libc::O_RDONLY).await.unwrap().fh;
        fs.rename(1, "source".into(), 1, "destination".into(), 0)
            .await
            .unwrap();
        let replacement = fs.lookup(1, "destination".into()).await.unwrap().stat;
        assert_ne!(replacement.ino, destination.ino);
        assert_eq!(replacement.size, 11);

        for fh in [Some(handle), None] {
            let attr = fs.getattr(destination.ino.0, fh).await.unwrap().attr;
            assert_eq!(attr.ino, destination.ino);
            assert_eq!(attr.size, 3);
            assert_eq!(attr.nlink, 1);
        }
        fs.enable_injection();
        for (name, matches) in [("alias", true), ("destination", false)] {
            *fs.injector.write().await = MultiInjector::build(
                serde_json::from_value(serde_json::json!([{
                    "type": "fault", "path": directory.with_extension("visible").join(name),
                    "methods": ["GETATTR"], "percent": 100,
                    "faults": [{"errno": libc::EIO, "weight": 1}]
                }]))
                .unwrap(),
            )
            .unwrap();
            for fh in [Some(handle), None] {
                let result = fs.getattr(destination.ino.0, fh).await;
                if matches {
                    assert!(matches!(result, Err(Error::Sys(Errno::EIO))));
                } else {
                    let attr = result.unwrap().attr;
                    assert_eq!(attr.ino, destination.ino);
                    assert_eq!(attr.size, 3);
                    assert_eq!(attr.nlink, 1);
                }
            }
        }
        *fs.injector.write().await = MultiInjector::build(Vec::new()).unwrap();
        for fh in [Some(handle), None] {
            let attr = fs.getattr(destination.ino.0, fh).await.unwrap().attr;
            assert_eq!(attr.ino, destination.ino);
            assert_eq!(attr.size, 3);
            assert_eq!(attr.nlink, 1);
        }
        fs.release(destination.ino.0, handle, 0, None, false)
            .await
            .unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn getattr_rename_overwrite_preserves_open_inode() {
        let (directory, fs) = getattr_test_fs("rename");
        std::fs::write(directory.join("source"), b"replacement").unwrap();
        std::fs::write(directory.join("destination"), b"old").unwrap();
        let source = fs.lookup(1, "source".into()).await.unwrap().stat;
        let destination = fs.lookup(1, "destination".into()).await.unwrap().stat;
        let source_fh = fs.open(source.ino.0, libc::O_RDONLY).await.unwrap().fh;
        let destination_fh = fs.open(destination.ino.0, libc::O_RDONLY).await.unwrap().fh;
        fs.rename(1, "source".into(), 1, "destination".into(), 0)
            .await
            .unwrap();

        for fh in [Some(destination_fh), None, Some(source_fh)] {
            let attr = fs.getattr(destination.ino.0, fh).await.unwrap().attr;
            assert_eq!(attr.ino, destination.ino);
            assert_eq!(attr.size, 3);
            assert_eq!(attr.nlink, 0);
        }
        let replacement = fs.lookup(1, "destination".into()).await.unwrap().stat;
        assert_eq!(replacement.ino, source.ino);
        assert_eq!(replacement.size, 11);
        fs.release(source.ino.0, source_fh, 0, None, false)
            .await
            .unwrap();
        fs.release(destination.ino.0, destination_fh, 0, None, false)
            .await
            .unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn getattr_latency_does_not_block_unrelated_release() {
        let (directory, fs) = getattr_test_fs("latency");
        std::fs::write(directory.join("delayed"), b"delayed").unwrap();
        std::fs::write(directory.join("other"), b"other").unwrap();
        let delayed_ino = fs.lookup(1, "delayed".into()).await.unwrap().stat.ino.0;
        let other_ino = fs.lookup(1, "other".into()).await.unwrap().stat.ino.0;
        let delayed_fh = fs.open(delayed_ino, libc::O_RDONLY).await.unwrap().fh;
        let other_fh = fs.open(other_ino, libc::O_RDONLY).await.unwrap().fh;
        let visible_path = fs.rebuild_path(directory.join("delayed")).unwrap();
        *fs.injector.write().await = MultiInjector::build(
            serde_json::from_value(serde_json::json!([{
                "type": "latency", "path": visible_path, "methods": ["GETATTR"],
                "percent": 100, "latency": "10s"
            }]))
            .unwrap(),
        )
        .unwrap();
        fs.enable_injection();
        let fs = std::sync::Arc::new(fs);
        let delayed_fs = fs.clone();
        let request =
            tokio::spawn(async move { delayed_fs.getattr(delayed_ino, Some(delayed_fh)).await });
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while fs.injector.try_write().is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let release = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            fs.release(other_ino, other_fh, 0, None, false),
        )
        .await;
        if release.is_ok() {
            fs.release(delayed_ino, delayed_fh, 0, None, false)
                .await
                .unwrap();
            assert!(!request.is_finished());
            fs.unlink(1, "delayed".into()).await.unwrap();
            std::fs::write(directory.join("delayed"), b"replacement").unwrap();
        }
        fs.injector.read().await.interrupt();
        let attr = request.await.unwrap().unwrap().attr;
        if release.is_err() {
            fs.release(other_ino, other_fh, 0, None, false)
                .await
                .unwrap();
            fs.release(delayed_ino, delayed_fh, 0, None, false)
                .await
                .unwrap();
        }
        std::fs::remove_dir_all(directory).unwrap();
        release
            .expect("GETATTR latency blocked an unrelated release")
            .unwrap();
        assert_eq!(attr.ino.0, delayed_ino);
        assert_eq!(attr.size, 7);
        assert_eq!(attr.nlink, 0);
    }

    #[tokio::test]
    async fn getattr_directory_handle_collision_uses_directory_path() {
        let (directory, fs) = getattr_test_fs("directory");
        std::fs::write(directory.join("file"), b"file").unwrap();
        std::fs::create_dir(directory.join("dir")).unwrap();
        let file = fs.lookup(1, "file".into()).await.unwrap().stat;
        let dir = fs.lookup(1, "dir".into()).await.unwrap().stat;
        let file_fh = fs.open(file.ino.0, libc::O_RDONLY).await.unwrap().fh;
        let dir_fh = fs.opendir(dir.ino.0, libc::O_RDONLY).await.unwrap().fh;
        assert_eq!(file_fh, dir_fh);

        for fh in [Some(dir_fh), None] {
            let attr = fs.getattr(dir.ino.0, fh).await.unwrap().attr;
            assert_eq!(attr.ino, dir.ino);
            assert_eq!(attr.kind, FileType::Directory);
        }
        fs.release(file.ino.0, file_fh, 0, None, false)
            .await
            .unwrap();
        fs.releasedir(dir.ino.0, dir_fh, 0).await.unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn removing_paths_preserves_the_last_remaining_link() {
        let mut node = Node::default();
        node.insert(PathBuf::from("first"));
        node.insert(PathBuf::from("second"));
        node.insert(PathBuf::from("third"));
        node.insert(PathBuf::from("first"));
        assert_eq!(node.get_path(), Some(Path::new("third")));

        node.remove(Path::new("second"));
        assert_eq!(node.get_path(), Some(Path::new("third")));
        node.remove(Path::new("third"));
        assert_eq!(node.get_path(), Some(Path::new("first")));
        node.remove(Path::new("first"));
        assert_eq!(node.get_path(), None);
    }

    #[tokio::test]
    async fn backing_file_stays_open_until_release() {
        let directory = std::env::temp_dir();
        let name = OsString::from(format!(
            "toda-fd-lifetime-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = directory.join(&name);
        drop(std::fs::File::create_new(&path).unwrap());
        let fs = HookFs::new(
            &directory,
            &directory,
            MultiInjector::build(Vec::new()).unwrap(),
        );
        let ino = fs.lookup(1, name).await.unwrap().stat.ino.0;
        let fh = fs.open(ino, libc::O_RDWR).await.unwrap().fh;
        let fd = fs.opened_files.read().await.get(fh as usize).unwrap().fd;
        let descriptor_path = PathBuf::from(format!("/proc/self/fd/{}", fd));
        let target = std::fs::canonicalize(&path).unwrap();
        assert_eq!(std::fs::read_link(&descriptor_path).unwrap(), target);

        let written = fs
            .write(ino, fh, 0, b"still open".to_vec(), 0, 0, None)
            .await
            .unwrap();
        assert_eq!(written.size, 10);
        fs.flush(ino, fh, 0).await.unwrap();
        fs.fsync(ino, fh, false).await.unwrap();
        let data = fs.read(ino, fh, 0, 10, 0, None).await.unwrap().data;
        assert_eq!(data, b"still open");
        assert_eq!(std::fs::read(&path).unwrap(), b"still open");

        fs.release(ino, fh, 0, None, false).await.unwrap();
        // A different thread can reuse the descriptor number after release.
        assert_ne!(std::fs::read_link(&descriptor_path).ok(), Some(target));
        assert!(matches!(
            fs.read(ino, fh, 0, 10, 0, None).await,
            Err(Error::FhNotFound { .. })
        ));
        std::fs::remove_file(path).unwrap();
    }

    fn backing_ioctl(
        path: &Path,
        cmd: u32,
        in_data: &[u8],
        out_size: usize,
        buf_len: usize,
    ) -> std::result::Result<(i32, Vec<u8>), Errno> {
        let file = std::fs::File::open(path).unwrap();
        let mut buf = vec![0u8; buf_len];
        buf[..in_data.len()].copy_from_slice(in_data);
        let ret = unsafe { libc::ioctl(file.as_raw_fd(), cmd as libc::Ioctl, buf.as_mut_ptr()) };
        if ret == -1 {
            Err(Errno::last())
        } else {
            buf.truncate(out_size);
            Ok((ret, buf))
        }
    }

    #[test]
    fn validate_ioctl_enforces_allowlist_flags_and_sizes() {
        for flags in [IoctlFlags::empty(), IoctlFlags::FUSE_IOCTL_DIR] {
            assert_eq!(
                validate_ioctl(flags, FS_IOC_GETFLAGS, 0, 4).unwrap(),
                (8, 4)
            );
            assert_eq!(
                validate_ioctl(flags, FS_IOC_GETFLAGS, 0, 8).unwrap(),
                (8, 4)
            );
            assert_eq!(
                validate_ioctl(flags, FS_IOC_GETVERSION, 0, 8).unwrap(),
                (8, 4)
            );
            assert_eq!(
                validate_ioctl(flags, FS_IOC_FSGETXATTR, 0, 28).unwrap(),
                (28, 28)
            );
            assert_eq!(
                validate_ioctl(flags, FS_IOC_GETFSLABEL, 0, 256).unwrap(),
                (256, 256)
            );
        }

        for (cmd, bad_in, bad_out) in [
            (FS_IOC_GETFLAGS, 0, 2),
            (FS_IOC_GETFLAGS, 4, 4),
            (FS_IOC_GETVERSION, 0, 4),
            (FS_IOC_GETVERSION, 8, 8),
            (FS_IOC_FSGETXATTR, 0, 4),
            (FS_IOC_FSGETXATTR, 1, 28),
            (FS_IOC_GETFSLABEL, 0, 128),
            (FS_IOC_GETFSLABEL, 1, 256),
        ] {
            assert!(matches!(
                validate_ioctl(IoctlFlags::empty(), cmd, bad_in, bad_out),
                Err(Error::Sys(Errno::EINVAL))
            ));
        }

        for disallowed in [
            IoctlFlags::FUSE_IOCTL_COMPAT,
            IoctlFlags::FUSE_IOCTL_UNRESTRICTED,
            IoctlFlags::FUSE_IOCTL_RETRY,
            IoctlFlags::FUSE_IOCTL_32BIT,
            IoctlFlags::FUSE_IOCTL_COMPAT_X32,
            IoctlFlags::from_bits_retain(1 << 31),
        ] {
            assert!(matches!(
                validate_ioctl(disallowed, FS_IOC_GETFLAGS, 0, 4),
                Err(Error::Sys(Errno::ENOTTY))
            ));
        }

        for (cmd, in_len, out_size) in [
            (libc::TCGETS as u32, 0, 0),
            (0xc0c0_583b, 192, 192), // FS_IOC_GETFSMAP
            (0x4100_9432, 256, 0),   // FS_IOC_SETFSLABEL
            (0x4008_6602, 4, 0),     // FS_IOC_SETFLAGS
            (0x401c_5820, 28, 0),    // FS_IOC_FSSETXATTR
            (0x4008_7602, 8, 0),     // FS_IOC_SETVERSION
            (0xc018_5879, 24, 24),   // FITRIM
            (0xc020_660b, 32, 32),   // FS_IOC_FIEMAP
        ] {
            assert!(matches!(
                validate_ioctl(IoctlFlags::empty(), cmd, in_len, out_size),
                Err(Error::Sys(Errno::ENOTTY))
            ));
        }
    }

    #[tokio::test]
    async fn ioctl_passthrough_for_files_and_directories() {
        let (directory, fs) = getattr_test_fs("ioctl-passthrough");
        let file_path = directory.join("file");
        let dir_path = directory.join("dir");
        std::fs::write(&file_path, b"payload").unwrap();
        std::fs::create_dir(&dir_path).unwrap();

        let file_stat = fs.lookup(1, "file".into()).await.unwrap().stat;
        let dir_stat = fs.lookup(1, "dir".into()).await.unwrap().stat;
        let file_fh = fs.open(file_stat.ino.0, libc::O_RDWR).await.unwrap().fh;
        let dir_fh = fs.opendir(dir_stat.ino.0, libc::O_RDONLY).await.unwrap().fh;
        assert_eq!(file_fh, dir_fh);

        for (cmd, in_data, out_size) in [
            (libc::TCGETS as u32, Vec::new(), 0),
            (0x4008_6602, vec![0u8; 4], 0),     // FS_IOC_SETFLAGS
            (0x4100_9432, vec![0u8; 256], 0),   // FS_IOC_SETFSLABEL
            (0xc0c0_583b, vec![0u8; 192], 192), // FS_IOC_GETFSMAP
        ] {
            assert!(matches!(
                fs.ioctl(
                    file_stat.ino.0,
                    file_fh,
                    IoctlFlags::empty(),
                    cmd,
                    in_data,
                    out_size
                )
                .await,
                Err(Error::Sys(Errno::ENOTTY))
            ));
        }

        for (ino, fh, flags, path) in [
            (file_stat.ino.0, file_fh, IoctlFlags::empty(), &file_path),
            (
                dir_stat.ino.0,
                dir_fh,
                IoctlFlags::FUSE_IOCTL_DIR,
                &dir_path,
            ),
        ] {
            for (cmd, out_size, reply_len, buf_len) in [
                (FS_IOC_GETFLAGS, 4u32, 4usize, 8usize),
                (FS_IOC_GETFLAGS, 8u32, 4usize, 8usize),
                (FS_IOC_FSGETXATTR, 28u32, 28usize, 28usize),
                (FS_IOC_GETVERSION, 8u32, 4usize, 8usize),
                (FS_IOC_GETFSLABEL, 256u32, 256usize, 256usize),
            ] {
                let expected = backing_ioctl(path, cmd, &[], reply_len, buf_len);
                let actual = fs.ioctl(ino, fh, flags, cmd, Vec::new(), out_size).await;
                match (expected, actual) {
                    (Ok((ret, data)), Ok(reply)) => {
                        assert_eq!(reply.result, ret);
                        assert_eq!(reply.data.len(), reply_len);
                        assert_eq!(reply.data, data);
                    }
                    (Err(exp_err), Err(Error::Sys(act_err))) => {
                        assert_eq!(act_err, exp_err);
                    }
                    (exp, act) => {
                        panic!(
                            "ioctl {:#x} mismatch: expected {:?}, got {:?}",
                            cmd, exp, act
                        )
                    }
                }
            }
        }

        fs.release(file_stat.ino.0, file_fh, 0, None, false)
            .await
            .unwrap();
        fs.releasedir(dir_stat.ino.0, dir_fh, 0).await.unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn ioctl_fault_and_latency_injection() {
        let (directory, fs) = getattr_test_fs("ioctl-inject");
        let file_path = directory.join("file");
        let other_path = directory.join("other");
        let dir_path = directory.join("dir");
        std::fs::write(&file_path, b"file").unwrap();
        std::fs::write(&other_path, b"other").unwrap();
        std::fs::create_dir(&dir_path).unwrap();

        let file_ino = fs.lookup(1, "file".into()).await.unwrap().stat.ino.0;
        let other_ino = fs.lookup(1, "other".into()).await.unwrap().stat.ino.0;
        let dir_ino = fs.lookup(1, "dir".into()).await.unwrap().stat.ino.0;
        let file_fh = fs.open(file_ino, libc::O_RDONLY).await.unwrap().fh;
        let other_fh = fs.open(other_ino, libc::O_RDONLY).await.unwrap().fh;
        let dir_fh = fs.opendir(dir_ino, libc::O_RDONLY).await.unwrap().fh;

        let visible_file = fs.rebuild_path(&file_path).unwrap();
        let visible_dir = fs.rebuild_path(&dir_path).unwrap();
        let baseline_file = backing_ioctl(&file_path, FS_IOC_GETFLAGS, &[], 4, 8);
        let baseline_other = backing_ioctl(&other_path, FS_IOC_GETFLAGS, &[], 4, 8);
        let baseline_dir = backing_ioctl(&dir_path, FS_IOC_GETFLAGS, &[], 4, 8);

        *fs.injector.write().await = MultiInjector::build(
            serde_json::from_value(serde_json::json!([{
                "type": "fault", "path": visible_file, "methods": ["IOCTL"],
                "percent": 100, "faults": [{"errno": libc::EIO, "weight": 1}]
            }]))
            .unwrap(),
        )
        .unwrap();
        fs.enable_injection();

        assert!(matches!(
            fs.ioctl(
                file_ino,
                file_fh,
                IoctlFlags::empty(),
                FS_IOC_GETFLAGS,
                Vec::new(),
                4
            )
            .await,
            Err(Error::Sys(Errno::EIO))
        ));

        let other_res = fs
            .ioctl(
                other_ino,
                other_fh,
                IoctlFlags::empty(),
                FS_IOC_GETFLAGS,
                Vec::new(),
                4,
            )
            .await;
        match (&baseline_other, other_res) {
            (Ok((ret, data)), Ok(reply)) => {
                assert_eq!(reply.result, *ret);
                assert_eq!(&reply.data, data);
            }
            (Err(exp_err), Err(Error::Sys(act_err))) => assert_eq!(act_err, *exp_err),
            (exp, act) => panic!("unexpected other file ioctl result: {:?} vs {:?}", exp, act),
        }

        let dir_res = fs
            .ioctl(
                dir_ino,
                dir_fh,
                IoctlFlags::FUSE_IOCTL_DIR,
                FS_IOC_GETFLAGS,
                Vec::new(),
                4,
            )
            .await;
        match (&baseline_dir, dir_res) {
            (Ok((ret, data)), Ok(reply)) => {
                assert_eq!(reply.result, *ret);
                assert_eq!(&reply.data, data);
            }
            (Err(exp_err), Err(Error::Sys(act_err))) => assert_eq!(act_err, *exp_err),
            (exp, act) => panic!("unexpected dir ioctl result: {:?} vs {:?}", exp, act),
        }

        *fs.injector.write().await = MultiInjector::build(
            serde_json::from_value(serde_json::json!([{
                "type": "fault", "path": visible_dir, "methods": ["IOCTL"],
                "percent": 100, "faults": [{"errno": libc::EIO, "weight": 1}]
            }]))
            .unwrap(),
        )
        .unwrap();
        assert!(matches!(
            fs.ioctl(
                dir_ino,
                dir_fh,
                IoctlFlags::FUSE_IOCTL_DIR,
                FS_IOC_GETFLAGS,
                Vec::new(),
                4
            )
            .await,
            Err(Error::Sys(Errno::EIO))
        ));

        *fs.injector.write().await = MultiInjector::build(
            serde_json::from_value(serde_json::json!([{
                "type": "fault", "path": visible_file, "methods": ["READ"],
                "percent": 100, "faults": [{"errno": libc::EIO, "weight": 1}]
            }]))
            .unwrap(),
        )
        .unwrap();
        let file_res = fs
            .ioctl(
                file_ino,
                file_fh,
                IoctlFlags::empty(),
                FS_IOC_GETFLAGS,
                Vec::new(),
                4,
            )
            .await;
        match (&baseline_file, file_res) {
            (Ok((ret, data)), Ok(reply)) => {
                assert_eq!(reply.result, *ret);
                assert_eq!(&reply.data, data);
            }
            (Err(exp_err), Err(Error::Sys(act_err))) => assert_eq!(act_err, *exp_err),
            (exp, act) => panic!(
                "READ filter unexpectedly affected ioctl: {:?} vs {:?}",
                exp, act
            ),
        }

        *fs.injector.write().await = MultiInjector::build(
            serde_json::from_value(serde_json::json!([{
                "type": "fault", "path": visible_file, "methods": [],
                "percent": 100, "faults": [{"errno": libc::EIO, "weight": 1}]
            }]))
            .unwrap(),
        )
        .unwrap();
        assert!(matches!(
            fs.ioctl(
                file_ino,
                file_fh,
                IoctlFlags::empty(),
                FS_IOC_GETFLAGS,
                Vec::new(),
                4
            )
            .await,
            Err(Error::Sys(Errno::EIO))
        ));
        assert!(matches!(
            fs.ioctl(
                file_ino,
                file_fh,
                IoctlFlags::empty(),
                libc::TCGETS as u32,
                Vec::new(),
                0
            )
            .await,
            Err(Error::Sys(Errno::ENOTTY))
        ));
        assert!(matches!(
            fs.ioctl(
                file_ino,
                file_fh,
                IoctlFlags::empty(),
                0x4008_6602, // FS_IOC_SETFLAGS
                vec![0u8; 4],
                0
            )
            .await,
            Err(Error::Sys(Errno::ENOTTY))
        ));
        assert!(matches!(
            fs.ioctl(
                file_ino,
                file_fh,
                IoctlFlags::empty(),
                FS_IOC_GETFLAGS,
                Vec::new(),
                2
            )
            .await,
            Err(Error::Sys(Errno::EINVAL))
        ));

        *fs.injector.write().await = MultiInjector::build(
            serde_json::from_value(serde_json::json!([{
                "type": "latency", "path": visible_file, "methods": [],
                "percent": 100, "latency": "10s"
            }]))
            .unwrap(),
        )
        .unwrap();
        let unsupported = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            fs.ioctl(
                file_ino,
                file_fh,
                IoctlFlags::empty(),
                libc::TCGETS as u32,
                Vec::new(),
                0,
            ),
        )
        .await
        .expect("unsupported ioctl should not be delayed by latency rules");
        assert!(matches!(unsupported, Err(Error::Sys(Errno::ENOTTY))));

        let fs = std::sync::Arc::new(fs);
        let delayed_fs = fs.clone();
        let request = tokio::spawn(async move {
            delayed_fs
                .ioctl(
                    file_ino,
                    file_fh,
                    IoctlFlags::empty(),
                    FS_IOC_GETFLAGS,
                    Vec::new(),
                    4,
                )
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while fs.injector.try_write().is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let release_other = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            fs.release(other_ino, other_fh, 0, None, false),
        )
        .await;
        let release_target = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            fs.release(file_ino, file_fh, 0, None, false),
        )
        .await;
        if release_other.is_ok() && release_target.is_ok() {
            assert!(!request.is_finished());
        }
        fs.injector.read().await.interrupt();
        let delayed_res = request.await.unwrap();
        if release_other.is_err() {
            fs.release(other_ino, other_fh, 0, None, false)
                .await
                .unwrap();
        }
        if release_target.is_err() {
            fs.release(file_ino, file_fh, 0, None, false).await.unwrap();
        }
        fs.releasedir(dir_ino, dir_fh, 0).await.unwrap();
        std::fs::remove_dir_all(directory).unwrap();

        release_other
            .expect("IOCTL latency blocked an unrelated release")
            .unwrap();
        release_target
            .expect("IOCTL latency blocked target file release")
            .unwrap();
        match (baseline_file, delayed_res) {
            (Ok((ret, data)), Ok(reply)) => {
                assert_eq!(reply.result, ret);
                assert_eq!(reply.data, data);
            }
            (Err(exp_err), Err(Error::Sys(act_err))) => assert_eq!(act_err, exp_err),
            (exp, act) => panic!("delayed ioctl result mismatch: {:?} vs {:?}", exp, act),
        }
    }
}
