//! The public error type of `openvfs-fuse`.

use std::fmt;
use std::io;

use openvfs::VfsError;

/// `Result` specialized to [`Error`].
pub type Result<T> = std::result::Result<T, Error>;

/// Everything that can go wrong while mounting or unmounting.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// `/dev/fuse` can't be opened or no `fusermount3`/`fusermount` helper is
    /// installed (Arch: `fuse3`; Debian/Ubuntu: `fuse3`).
    FuseUnavailable,
    /// This platform has no FUSE binding (only Linux has one).
    UnsupportedPlatform,
    /// The mount point is unusable (it exists and is not a directory).
    InvalidMountPoint(String),
    /// The view was detached from the mount point, but programs still hold
    /// files open in it; it goes away when they close them.
    Busy,
    /// A backend operation failed while mounting (e.g. the root isn't a directory).
    Vfs(VfsError),
    /// The mount itself failed, or another I/O failure.
    Io(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FuseUnavailable => {
                write!(f, "FUSE is not available: /dev/fuse can't be opened or fusermount3 is not installed")
            }
            Self::UnsupportedPlatform => write!(f, "FUSE mounts are only supported on Linux"),
            Self::InvalidMountPoint(p) => write!(f, "invalid mount point {p:?}: it must be a directory"),
            Self::Busy => write!(f, "the view was detached, but programs still have files open in it"),
            Self::Vfs(e) => write!(f, "{e}"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Vfs(e) => Some(e),
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<VfsError> for Error {
    fn from(e: VfsError) -> Self {
        Self::Vfs(e)
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}
