//! The error numbers that backend failures, refused changes and failed stores produce.

use std::io;

use crate::domain::{BackendError, Invalid, UploadError};
use crate::vfs::upload;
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

/// The error number of a store that the server did not complete.
pub(crate) fn rejected(e: &UploadError) -> Errno {
    match e {
        UploadError::Exists => Errno::EEXIST,
        UploadError::Unauthorized => Errno::EACCES,
        UploadError::Timeout => Errno::ETIMEDOUT,
        UploadError::TooLarge => Errno::EFBIG,
        UploadError::Refused(_)
        | UploadError::Unavailable(_)
        | UploadError::Protocol(_)
        | UploadError::Io(_) => Errno::EIO,
    }
}

/// The error number of a file that is not a storable Part 10 file.
pub(crate) fn invalid(e: &Invalid) -> Errno {
    match e {
        Invalid::TooLarge { .. } => Errno::EFBIG,
        Invalid::Io(e) => io(e),
        Invalid::Malformed { .. } | Invalid::Attribute(_) => Errno::EINVAL,
    }
}

/// The error number of a local I/O error; `EIO` when it has none.
pub(crate) fn io(e: &io::Error) -> Errno {
    e.raw_os_error().map_or(Errno::EIO, Errno::from_i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_failures_have_distinct_numbers_where_the_caller_can_act() {
        let cases = [
            (UploadError::Exists, Errno::EEXIST),
            (UploadError::Refused("C000".into()), Errno::EIO),
            (UploadError::Unauthorized, Errno::EACCES),
            (UploadError::Timeout, Errno::ETIMEDOUT),
            (UploadError::Unavailable("A700".into()), Errno::EIO),
            (UploadError::TooLarge, Errno::EFBIG),
            (UploadError::Protocol("x".into()), Errno::EIO),
            (UploadError::Io(io::Error::other("x")), Errno::EIO),
        ];
        for (e, want) in cases {
            assert_eq!(rejected(&e), want, "{e}");
        }
    }

    #[test]
    fn an_invalid_file_is_einval_unless_it_is_too_large_or_unreadable() {
        let malformed = Invalid::Malformed {
            reason: "no DICM prefix",
            at: 128,
        };
        assert_eq!(invalid(&malformed), Errno::EINVAL);
        assert_eq!(invalid(&Invalid::TooLarge { limit: 1 }), Errno::EFBIG);
        let full = io::Error::from_raw_os_error(nix::libc::ENOSPC);
        assert_eq!(invalid(&Invalid::Io(full)), Errno::ENOSPC);
        assert_eq!(io(&io::Error::other("x")), Errno::EIO);
    }
}
