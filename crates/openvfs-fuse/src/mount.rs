//! Mounting and unmounting (Linux).

use std::fs::OpenOptions as StdOpenOptions;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use fuser::{Config, MountOption, SessionUnmounter};
use openvfs::{FileSystem, VPath, VfsError};

use crate::error::{Error, Result};
use crate::host::Host;
use crate::options::MountOptions;

/// How long `Drop` waits for the kernel to let go of the view.
const DROP_WAIT: Duration = Duration::from_secs(5);

/// A live mount. The view stays up until this value is dropped (or
/// [`Mount::unmount`] is called).
///
/// Unprivileged unmounts go through `fusermount3 -u -z`: the view leaves the
/// mount point at once, even when programs still hold files open in it. Those
/// files keep working until they are closed; only then does the session end.
pub struct Mount {
    mountpoint: PathBuf,
    unmounter: Option<SessionUnmounter>,
    session: Option<JoinHandle<std::io::Result<()>>>,
}

impl Mount {
    /// Mounts `fs` at `mountpoint` (created when missing) and returns once
    /// the mount is live. Requests are served on background threads.
    #[allow(clippy::self_named_constructors)] // `Mount::mount(fs, point, opts)`, as in openvfs-winfsp
    pub fn mount<F>(fs: F, mountpoint: &Path, opts: MountOptions) -> Result<Self>
    where
        F: FileSystem + 'static,
    {
        Self::mount_arc(Arc::new(fs), mountpoint, opts)
    }

    /// [`Mount::mount`] for a backend that is already shared.
    #[allow(clippy::needless_pass_by_value)] // by value, like `Mount::mount` and openvfs-winfsp
    pub fn mount_arc(fs: Arc<dyn FileSystem>, mountpoint: &Path, opts: MountOptions) -> Result<Self> {
        if !Self::is_available() {
            return Err(Error::FuseUnavailable);
        }
        if !fs.metadata(&VPath::root())?.is_dir() {
            return Err(Error::Vfs(VfsError::NotADirectory(VPath::root())));
        }
        if mountpoint.exists() && !mountpoint.is_dir() {
            return Err(Error::InvalidMountPoint(mountpoint.display().to_string()));
        }
        std::fs::create_dir_all(mountpoint)?;
        let mountpoint = mountpoint.canonicalize()?;

        let uid = nix::unistd::getuid().as_raw();
        let gid = nix::unistd::getgid().as_raw();
        let host = Host::new(fs, &opts, uid, gid);

        let threads = opts.thread_count();
        let mut config = Config::default();
        config.mount_options = vec![
            MountOption::FSName(opts.fs_name.clone()),
            MountOption::Subtype("openvfs".to_owned()),
            MountOption::NoAtime,
            MountOption::Exec,
            if opts.read_only { MountOption::RO } else { MountOption::RW },
        ];
        config.n_threads = Some(threads);
        config.clone_fd = threads > 1;

        let mut session = fuser::Session::new(host, &mountpoint, &config)?;
        let unmounter = session.unmount_callable();
        let thread = std::thread::Builder::new().name("openvfs-fuse".to_owned()).spawn(move || session.run());
        let session = match thread {
            Ok(handle) => handle,
            Err(e) => {
                let mut unmounter = unmounter;
                let _ = unmounter.unmount();
                return Err(Error::Io(e));
            }
        };
        Ok(Self { mountpoint, unmounter: Some(unmounter), session: Some(session) })
    }

    /// `true` when `/dev/fuse` can be opened and a `fusermount3` (or
    /// `fusermount`) helper is installed — i.e. [`Mount::mount`] can work.
    #[must_use]
    pub fn is_available() -> bool {
        StdOpenOptions::new().read(true).write(true).open("/dev/fuse").is_ok() && fusermount().is_some()
    }

    /// Where the view is mounted (canonical path).
    #[must_use]
    pub fn mountpoint(&self) -> &Path {
        &self.mountpoint
    }

    /// Unmounts and waits up to `wait` for the session to end.
    ///
    /// [`Error::Busy`] means the view already left the mount point but
    /// programs still hold files open in it; it ends when they close them.
    pub fn unmount_within(mut self, wait: Duration) -> Result<()> {
        self.stop(wait)
    }

    /// [`Mount::unmount_within`] with a 10 s wait.
    pub fn unmount(self) -> Result<()> {
        self.unmount_within(Duration::from_secs(10))
    }

    fn stop(&mut self, wait: Duration) -> Result<()> {
        if let Some(mut unmounter) = self.unmounter.take() {
            unmounter.unmount()?;
        }
        let Some(session) = self.session.take() else { return Ok(()) };
        let deadline = Instant::now() + wait;
        while !session.is_finished() {
            if Instant::now() >= deadline {
                // Left running: it ends on its own once the last file is closed.
                return Err(Error::Busy);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        match session.join() {
            Ok(result) => result.map_err(Error::Io),
            Err(_) => Err(Error::Io(std::io::Error::other("the FUSE session thread panicked"))),
        }
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        let _ = self.stop(DROP_WAIT);
    }
}

impl std::fmt::Debug for Mount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mount").field("mountpoint", &self.mountpoint).finish_non_exhaustive()
    }
}

/// The unmount helper fuser will use, if one is installed.
fn fusermount() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("FUSERMOUNT_PATH") {
        return Some(PathBuf::from(p));
    }
    let path = std::env::var_os("PATH")?;
    let mut dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
    dirs.extend(["/sbin", "/bin", "/usr/bin", "/usr/sbin"].map(PathBuf::from));
    for name in ["fusermount3", "fusermount"] {
        if let Some(found) = dirs.iter().map(|d| d.join(name)).find(|p| p.is_file()) {
            return Some(found);
        }
    }
    None
}
