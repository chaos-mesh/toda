use nix::errno::Errno;
use thiserror::Error;
use tracing::error;

#[derive(Error, Debug)]
pub enum HookFsError {
    #[error("errno {0}")]
    Sys(Errno),

    #[error("cannot find inode({inode})")]
    InodeNotFound { inode: u64 },

    #[error("cannot find fh({fh})")]
    FhNotFound { fh: u64 },

    #[error("invalid string")]
    InvalidStr,

    #[error("unknown file type")]
    UnknownFileType,

    #[error("strip prefix error")]
    StripPrefixError(#[from] std::path::StripPrefixError),

    #[error("unknown error")]
    UnknownError,
}

pub type Result<T> = std::result::Result<T, HookFsError>;

impl HookFsError {
    pub fn last() -> HookFsError {
        HookFsError::from(Errno::last())
    }
}

impl From<Errno> for HookFsError {
    fn from(err: Errno) -> HookFsError {
        HookFsError::Sys(err)
    }
}

impl From<std::ffi::NulError> for HookFsError {
    fn from(_: std::ffi::NulError) -> HookFsError {
        HookFsError::InvalidStr
    }
}

impl From<std::io::Error> for HookFsError {
    fn from(err: std::io::Error) -> HookFsError {
        if let Some(raw) = err.raw_os_error() {
            let errno = Errno::from_raw(raw);
            if errno != Errno::UnknownErrno {
                return HookFsError::Sys(errno);
            }
        }
        error!("unknown error {:?}", err);
        HookFsError::UnknownError
    }
}

impl From<tokio::task::JoinError> for HookFsError {
    fn from(err: tokio::task::JoinError) -> HookFsError {
        error!("unknown error {:?}", err);
        HookFsError::UnknownError
    }
}

impl From<HookFsError> for libc::c_int {
    fn from(err: HookFsError) -> libc::c_int {
        use HookFsError::*;

        match err {
            Sys(errno) => errno as i32,
            InodeNotFound { inode: _ } => libc::ENOENT,
            FhNotFound { fh: _ } => libc::EBADF,
            UnknownFileType => libc::EINVAL,
            InvalidStr => libc::EINVAL,
            StripPrefixError(_) | UnknownError => libc::EIO,
        }
    }
}
