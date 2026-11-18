//! Mount-time options for [`crate::Mount`].

/// Options accepted by [`crate::Mount::mount`].
///
/// Defaults behave like a plain local disk: case-sensitive, writable when the
/// backend is, a 1 TiB volume reported half full.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct MountOptions {
    /// Names resolve ignoring case, as on Windows: `DATA/textures` finds
    /// `Data/Textures`, a listing shows one entry per folded name (the first
    /// spelling wins), and every spelling of a path is the same inode.
    /// Default: `false`.
    pub case_insensitive: bool,
    /// Refuse every write (`EROFS`) even when the backend accepts them. The
    /// backend's own [`openvfs::FileSystem::is_read_only`] also applies.
    pub read_only: bool,
    /// The source shown in `/proc/mounts` and `mount` (`fsname=`).
    /// Default: `"openvfs"`.
    pub fs_name: String,
    /// Capacity reported by `statfs`, in bytes. Cosmetic. Default: 1 TiB.
    pub total_size: u64,
    /// Free space reported by `statfs`, in bytes (clamped to `total_size`).
    /// Default: 512 GiB.
    pub free_size: u64,
    /// Threads serving requests; `0` picks one per core, at most 8.
    pub threads: usize,
}

impl Default for MountOptions {
    fn default() -> Self {
        Self {
            case_insensitive: false,
            read_only: false,
            fs_name: "openvfs".to_owned(),
            total_size: 1 << 40,
            free_size: 1 << 39,
            threads: 0,
        }
    }
}

impl MountOptions {
    /// Fluent [`MountOptions::case_insensitive`].
    #[must_use]
    pub fn case_insensitive(mut self, yes: bool) -> Self {
        self.case_insensitive = yes;
        self
    }

    /// Fluent [`MountOptions::read_only`].
    #[must_use]
    pub fn read_only(mut self, yes: bool) -> Self {
        self.read_only = yes;
        self
    }

    /// Fluent [`MountOptions::fs_name`].
    #[must_use]
    pub fn fs_name(mut self, name: impl Into<String>) -> Self {
        self.fs_name = name.into();
        self
    }

    /// Fluent [`MountOptions::total_size`] / [`MountOptions::free_size`].
    #[must_use]
    pub fn reported_sizes(mut self, total: u64, free: u64) -> Self {
        self.total_size = total;
        self.free_size = free;
        self
    }

    /// Fluent [`MountOptions::threads`].
    #[must_use]
    pub fn threads(mut self, threads: usize) -> Self {
        self.threads = threads;
        self
    }

    /// The thread count to run with.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn thread_count(&self) -> usize {
        if self.threads > 0 {
            return self.threads;
        }
        std::thread::available_parallelism().map_or(2, usize::from).clamp(2, 8)
    }
}
