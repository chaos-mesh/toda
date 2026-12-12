use std::fmt::Debug;
use std::time::Duration;

use fuser::*;
use tracing::{debug, error, trace};

use super::errors::{HookFsError, Result};

const TTL: Duration = Duration::from_secs(0);

#[derive(Debug)]
pub enum Reply<'a> {
    Entry(&'a mut Entry),
    Open(&'a mut Open),
    Attr(&'a mut Attr),
    Data(&'a mut Data),
    StatFs(&'a mut StatFs),
    Write(&'a mut Write),
    Create(&'a mut Create),
    _Lock(&'a mut Lock),
    Xattr(&'a mut Xattr),
    Ioctl(&'a mut Ioctl),
}

#[derive(Debug)]
pub struct Entry {
    pub stat: FileAttr,
    pub generation: u64,
}
impl Entry {
    pub fn new(stat: FileAttr, generation: u64) -> Self {
        Self { stat, generation }
    }
}

#[derive(Debug)]
pub struct Open {
    pub fh: u64,
    pub flags: FopenFlags,
}
impl Open {
    pub fn new(fh: u64, flags: FopenFlags) -> Self {
        Self { fh, flags }
    }
}

#[derive(Debug)]
pub struct Attr {
    pub attr: FileAttr,
}
impl Attr {
    pub fn new(attr: FileAttr) -> Self {
        Self { attr }
    }
}

#[derive(Debug)]
pub struct Data {
    pub data: Vec<u8>,
}
impl Data {
    pub fn new(data: Vec<u8>) -> Self {
        Self { data }
    }
}

#[derive(Debug)]
pub struct StatFs {
    pub blocks: u64,
    pub bfree: u64,
    pub bavail: u64,
    pub files: u64,
    pub ffree: u64,
    pub bsize: u32,
    pub namelen: u32,
    pub frsize: u32,
}
impl StatFs {
    pub fn new(
        blocks: u64,
        bfree: u64,
        bavail: u64,
        files: u64,
        ffree: u64,
        bsize: u32,
        namelen: u32,
        frsize: u32,
    ) -> Self {
        Self {
            blocks,
            bfree,
            bavail,
            files,
            ffree,
            bsize,
            namelen,
            frsize,
        }
    }
}

#[derive(Debug)]
pub struct Write {
    pub size: u32,
}
impl Write {
    pub fn new(size: u32) -> Self {
        Self { size }
    }
}

#[derive(Debug)]
pub struct Create {
    pub attr: FileAttr,
    pub generation: u64,
    pub fh: u64,
    pub flags: FopenFlags,
}
impl Create {
    pub fn new(attr: FileAttr, generation: u64, fh: u64, flags: FopenFlags) -> Self {
        Self {
            attr,
            generation,
            fh,
            flags,
        }
    }
}

#[derive(Debug)]
pub struct Lock {
    pub start: u64,
    pub end: u64,
    pub typ: i32,
    pub pid: u32,
}

impl Lock {
    pub fn _new(start: u64, end: u64, typ: i32, pid: u32) -> Self {
        Self {
            start,
            end,
            typ,
            pid,
        }
    }
}

#[derive(Debug)]
pub enum Xattr {
    Data { data: Vec<u8> },
    Size { size: u32 },
}
impl Xattr {
    pub fn data(data: Vec<u8>) -> Self {
        Xattr::Data { data }
    }
    pub fn size(size: u32) -> Self {
        Xattr::Size { size }
    }
}

#[derive(Debug)]
pub struct Ioctl {
    pub result: i32,
    pub data: Vec<u8>,
}

impl Ioctl {
    pub fn new(result: i32, data: Vec<u8>) -> Self {
        Self { result, data }
    }
}

pub trait FsReply<T: Debug>: Sized {
    fn reply_ok(self, item: T);
    fn reply_err(self, err: fuser::Errno);

    fn reply(self, result: Result<T>) {
        match result {
            Ok(item) => {
                trace!("ok");
                self.reply_ok(item)
            }
            Err(err) => {
                debug!("err. reply with {}", err);

                self.reply_err(fuse_errno(err))
            }
        }
    }
}

impl FsReply<Entry> for ReplyEntry {
    fn reply_ok(self, item: Entry) {
        self.entry(&TTL, &item.stat, Generation(item.generation));
    }
    fn reply_err(self, err: fuser::Errno) {
        self.error(err);
    }
}

impl FsReply<Open> for ReplyOpen {
    fn reply_ok(self, item: Open) {
        self.opened(FileHandle(item.fh), item.flags);
    }
    fn reply_err(self, err: fuser::Errno) {
        self.error(err);
    }
}

impl FsReply<Attr> for ReplyAttr {
    fn reply_ok(self, item: Attr) {
        self.attr(&TTL, &item.attr);
    }
    fn reply_err(self, err: fuser::Errno) {
        self.error(err);
    }
}

impl FsReply<Data> for ReplyData {
    fn reply_ok(self, item: Data) {
        self.data(item.data.as_slice());
    }
    fn reply_err(self, err: fuser::Errno) {
        self.error(err);
    }
}

impl FsReply<StatFs> for ReplyStatfs {
    fn reply_ok(self, item: StatFs) {
        self.statfs(
            item.blocks,
            item.bfree,
            item.bavail,
            item.files,
            item.ffree,
            item.bsize,
            item.namelen,
            item.frsize,
        )
    }
    fn reply_err(self, err: fuser::Errno) {
        self.error(err);
    }
}

impl FsReply<Write> for ReplyWrite {
    fn reply_ok(self, item: Write) {
        self.written(item.size);
    }
    fn reply_err(self, err: fuser::Errno) {
        self.error(err);
    }
}

impl FsReply<Create> for ReplyCreate {
    fn reply_ok(self, item: Create) {
        self.created(
            &TTL,
            &item.attr,
            Generation(item.generation),
            FileHandle(item.fh),
            item.flags,
        );
    }
    fn reply_err(self, err: fuser::Errno) {
        self.error(err);
    }
}

impl FsReply<Lock> for ReplyLock {
    fn reply_ok(self, item: Lock) {
        self.locked(item.start, item.end, item.typ, item.pid);
    }
    fn reply_err(self, err: fuser::Errno) {
        self.error(err);
    }
}

impl FsReply<Xattr> for ReplyXattr {
    fn reply_ok(self, item: Xattr) {
        use Xattr::*;
        match item {
            Data { data } => self.data(data.as_slice()),
            Size { size } => self.size(size),
        }
    }
    fn reply_err(self, err: fuser::Errno) {
        self.error(err);
    }
}

impl FsReply<()> for ReplyEmpty {
    fn reply_ok(self, _: ()) {
        self.ok();
    }
    fn reply_err(self, err: fuser::Errno) {
        self.error(err);
    }
}

impl FsReply<Ioctl> for ReplyIoctl {
    fn reply_ok(self, item: Ioctl) {
        self.ioctl(item.result, item.data.as_slice());
    }
    fn reply_err(self, err: fuser::Errno) {
        self.error(err);
    }
}

pub(super) fn fuse_errno(err: HookFsError) -> fuser::Errno {
    let errno = libc::c_int::from(err);
    if errno <= 0 {
        error!(errno, "invalid FUSE errno; replying with EIO");
    }
    fuser::Errno::from_i32(errno)
}

#[cfg(test)]
mod tests {
    use super::fuse_errno;
    use crate::hookfs::errors::HookFsError;
    use nix::errno::Errno;

    #[test]
    fn replies_preserve_valid_errors_and_normalize_unknown_errno() {
        assert_eq!(fuse_errno(HookFsError::Sys(Errno::EIO)).code(), libc::EIO);
        assert_eq!(
            fuse_errno(HookFsError::Sys(Errno::ENOENT)).code(),
            libc::ENOENT
        );
        assert_eq!(
            fuse_errno(HookFsError::InodeNotFound { inode: 9 }).code(),
            libc::ENOENT
        );
        assert_eq!(
            fuse_errno(HookFsError::FhNotFound { fh: 3 }).code(),
            libc::EBADF
        );
        assert_eq!(fuse_errno(HookFsError::UnknownError).code(), libc::EIO);
        assert_eq!(
            fuse_errno(HookFsError::from(std::io::Error::from_raw_os_error(
                libc::EACCES
            )))
            .code(),
            libc::EACCES
        );
        assert_eq!(
            fuse_errno(HookFsError::from(std::io::Error::other("synthetic"))).code(),
            libc::EIO
        );
        assert_eq!(
            fuse_errno(HookFsError::Sys(Errno::UnknownErrno)).code(),
            libc::EIO
        );
    }
}
