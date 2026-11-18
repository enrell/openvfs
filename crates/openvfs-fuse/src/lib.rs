//! Mount any [`openvfs::FileSystem`] as a real Linux directory via FUSE.
//!
//! The Linux counterpart of `openvfs-winfsp`: every process — including
//! unmodified programs such as games running under Wine or Proton — sees the
//! virtual tree as ordinary files under a directory.
//!
//! ```no_run
//! # fn main() -> Result<(), openvfs_fuse::Error> {
//! use std::path::Path;
//! use openvfs::MemoryFs;
//! use openvfs_fuse::{Mount, MountOptions};
//!
//! let mount = Mount::mount(MemoryFs::new(), Path::new("/tmp/view"), MountOptions::default())?;
//! // ... /tmp/view is live until `mount` drops
//! # Ok(())
//! # }
//! ```
//!
//! # Requirements
//!
//! * Linux with `/dev/fuse` and the setuid `fusermount3` helper (package
//!   `fuse3` on Arch, Debian, Ubuntu and Fedora). No libfuse, no headers, no
//!   root: the mount goes through the helper, like any FUSE program's.
//! * The mount point must be a directory the user owns (it is created when missing).
//!
//! # Semantics
//!
//! * Read/write: `lookup`, `getattr`, `setattr` (size; permissions and times
//!   kept for the mount's lifetime), `open`/`create`/`read`/`write`/`flush`/
//!   `fsync`/`release`, `fallocate` (plain preallocation), `mkdir`, `unlink`,
//!   `rmdir`, `rename` (`RENAME_NOREPLACE` honored, `RENAME_EXCHANGE`
//!   refused), `opendir`/`readdir`/`releasedir`, `statfs`, `access`.
//! * Optional case folding ([`MountOptions::case_insensitive`]): a name finds
//!   any spelling, a listing shows one entry per folded name, and every
//!   spelling of a path is one inode. Pair it with [`openvfs::CaseFoldFs`]
//!   layers so the backend finds every spelling too. Because the spellings
//!   share an inode, the kernel treats a case-only rename (`a.txt` →
//!   `A.TXT`) as a rename onto the same file and does nothing, as POSIX
//!   says; rename through a temporary name to change case.
//! * A handle opened for writing reads from the backend until its first
//!   write, then reopens for writing — so an overlay copies a lower file up
//!   only when something is actually written to it.
//! * Everything is owned by the mounting user; permissions are `0755`
//!   (`0555` for what can't be written) unless `chmod` set others.
//! * Not supported: symlinks, hard links, device nodes, extended attributes,
//!   file locks (the kernel keeps POSIX locks local), `copy_file_range`
//!   (the kernel falls back to read + write).
//!
//! # Threads and caching
//!
//! Requests are served by [`MountOptions::threads`] threads (default: one per
//! core, 2 to 8), each with its own `/dev/fuse` descriptor. Lookups and
//! attributes are cached by the kernel for 1 s; files opened read-only keep
//! their page cache across opens. Reads and writes are at most 1 MiB per
//! request (the kernel's limit).

mod error;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod nodes;
mod options;

#[cfg(target_os = "linux")]
mod host;
#[cfg(target_os = "linux")]
mod mount;

pub use error::{Error, Result};
pub use options::MountOptions;

#[cfg(target_os = "linux")]
pub use mount::Mount;

/// `true` when [`Mount::mount`] can work on this machine.
#[must_use]
pub fn is_available() -> bool {
    Mount::is_available()
}

#[cfg(not(target_os = "linux"))]
mod stub {
    use std::path::Path;
    use std::sync::Arc;

    use openvfs::FileSystem;

    use crate::error::{Error, Result};
    use crate::options::MountOptions;

    /// Stub [`Mount`](crate::Mount) for platforms without a FUSE binding:
    /// every mount fails with [`Error::UnsupportedPlatform`].
    #[derive(Debug)]
    pub struct Mount {
        _private: (),
    }

    impl Mount {
        /// Always fails with [`Error::UnsupportedPlatform`].
        #[allow(clippy::self_named_constructors)]
        pub fn mount<F>(fs: F, mountpoint: &Path, opts: MountOptions) -> Result<Self>
        where
            F: FileSystem + 'static,
        {
            let _ = (fs, mountpoint, opts);
            Err(Error::UnsupportedPlatform)
        }

        /// Always fails with [`Error::UnsupportedPlatform`].
        pub fn mount_arc(fs: Arc<dyn FileSystem>, mountpoint: &Path, opts: MountOptions) -> Result<Self> {
            let _ = (fs, mountpoint, opts);
            Err(Error::UnsupportedPlatform)
        }

        /// Always `false`.
        #[must_use]
        pub fn is_available() -> bool {
            false
        }

        /// Never reached: no `Mount` exists here.
        #[must_use]
        pub fn mountpoint(&self) -> &Path {
            Path::new("")
        }

        /// Never reached: no `Mount` exists here.
        pub fn unmount(self) -> Result<()> {
            Ok(())
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub use stub::Mount;
