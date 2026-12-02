//! The error numbers that backend failures and refused changes produce.

use dicomfs_core::BackendError;
use dicomfs_vfs::upload;
use fuser::Errno;

pub(crate) fn errno(e: &BackendError) -> Errno {
    match e {
        BackendError::NotFound => Errno::ENOENT,
        BackendError::Unauthorized => Errno::EACCES,
        BackendError::Timeout => Errno::ETIMEDOUT,
        BackendError::TooLarge => Errno::EFBIG,
        BackendError::Unavailable(_) | BackendError::Protocol(_) | BackendError::Io(_) => {
            Errno::EIO
        }
    }
}

/// The error number of a change refused in the tree; outside `upload/` it is `EROFS`.
pub(crate) fn refused(e: upload::Error) -> Errno {
    match e {
        upload::Error::NotFound => Errno::ENOENT,
        upload::Error::Exists => Errno::EEXIST,
        upload::Error::NotDir => Errno::ENOTDIR,
        upload::Error::IsDir => Errno::EISDIR,
        upload::Error::NotEmpty => Errno::ENOTEMPTY,
        upload::Error::Invalid => Errno::EINVAL,
        upload::Error::ReadOnly => Errno::EROFS,
        upload::Error::CrossView => Errno::EXDEV,
    }
}
