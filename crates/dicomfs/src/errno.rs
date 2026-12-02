//! The error numbers that backend failures produce.

use dicomfs_core::BackendError;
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
