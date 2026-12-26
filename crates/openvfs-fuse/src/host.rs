//! The `openvfs` ↔ FUSE bridge: every kernel request as an operation on a
//! [`FileSystem`].
//!
//! * Inodes are paths (see [`crate::nodes`]).
//! * Each `open` gets its own handle: a backend [`VfsFile`] behind a mutex. A
//!   file opened for writing is opened for reading first and reopened for
//!   writing on its first write, so a program that opens a game archive
//!   read-write but only reads it never copies it into the overlay's upper layer.
//! * `opendir` takes a snapshot of the listing that every `readdir` page is
//!   served from.
//! * Attributes `openvfs` can't store (permissions, access and modification
//!   times set by `chmod`/`utimensat`) live in a side table for the mount's
//!   lifetime only.

#![allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::cast_sign_loss)]

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, SystemTime};

use fuser::{
    AccessFlags, Errno, FileAttr, FileHandle, FopenFlags, Generation, INodeNo, InitFlags, KernelConfig, OpenAccMode,
    OpenFlags, RenameFlags, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen,
    ReplyStatfs, ReplyWrite, Request, TimeOrNow, WriteFlags,
};
use nix::libc;
use openvfs::{FileSystem, FileType, Metadata, OpenOptions, VPath, VfsError, VfsFile};

use crate::nodes::{Nodes, ROOT};
use crate::options::MountOptions;

/// How long the kernel may trust a lookup or an attribute.
const TTL: Duration = Duration::from_secs(1);
/// Permissions shown for everything: Windows programs and scripts must be runnable.
const PERM: u16 = 0o755;
/// … and for what can't be written.
const PERM_RO: u16 = 0o555;
/// Longest file name accepted.
const NAME_MAX: usize = 255;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn read<T>(l: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    l.read().unwrap_or_else(PoisonError::into_inner)
}

fn write<T>(l: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    l.write().unwrap_or_else(PoisonError::into_inner)
}

/// The errno a backend error means.
pub(crate) fn errno(e: &VfsError) -> Errno {
    match e {
        VfsError::NotFound(_) => Errno::ENOENT,
        VfsError::AlreadyExists(_) => Errno::EEXIST,
        VfsError::NotADirectory(_) => Errno::ENOTDIR,
        VfsError::IsADirectory(_) => Errno::EISDIR,
        VfsError::DirectoryNotEmpty(_) | VfsError::HiddenEntries(_) => Errno::ENOTEMPTY,
        VfsError::ReadOnly(_) => Errno::EROFS,
        VfsError::PermissionDenied(_) | VfsError::PathEscapesRoot(_) => Errno::EACCES,
        VfsError::StorageFull(_) => Errno::ENOSPC,
        VfsError::CrossDevice { .. } => Errno::EXDEV,
        VfsError::InvalidPath(_) | VfsError::InvalidInput(_) | VfsError::AmbiguousCase(_) => Errno::EINVAL,
        VfsError::Io { source, .. } => io_errno(source),
        _ => Errno::EIO,
    }
}

/// The errno an I/O error means: its OS code, else its kind.
pub(crate) fn io_errno(e: &io::Error) -> Errno {
    if let Some(code) = e.raw_os_error() {
        return Errno::from_i32(code);
    }
    if let Some(inner) = e.get_ref().and_then(|i| i.downcast_ref::<VfsError>()) {
        return errno(inner);
    }
    match e.kind() {
        io::ErrorKind::NotFound => Errno::ENOENT,
        io::ErrorKind::PermissionDenied => Errno::EACCES,
        io::ErrorKind::AlreadyExists => Errno::EEXIST,
        io::ErrorKind::InvalidInput => Errno::EINVAL,
        io::ErrorKind::ReadOnlyFilesystem => Errno::EROFS,
        io::ErrorKind::StorageFull => Errno::ENOSPC,
        io::ErrorKind::IsADirectory => Errno::EISDIR,
        io::ErrorKind::NotADirectory => Errno::ENOTDIR,
        io::ErrorKind::DirectoryNotEmpty => Errno::ENOTEMPTY,
        _ => Errno::EIO,
    }
}

/// A name from the kernel as a valid single path component.
fn component(name: &OsStr) -> Result<&str, Errno> {
    let name = name.to_str().ok_or(Errno::EINVAL)?;
    if name.len() > NAME_MAX {
        return Err(Errno::ENAMETOOLONG);
    }
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', '\0']) {
        return Err(Errno::EINVAL);
    }
    Ok(name)
}

fn join(parent: &VPath, name: &str) -> Result<VPath, Errno> {
    parent.join(name).map_err(|_| Errno::EINVAL)
}

fn time(t: TimeOrNow) -> SystemTime {
    match t {
        TimeOrNow::SpecificTime(t) => t,
        TimeOrNow::Now => SystemTime::now(),
    }
}

/// Attributes set from the outside that `openvfs` has nowhere to keep.
#[derive(Debug, Default, Clone, Copy)]
struct Overrides {
    atime: Option<SystemTime>,
    mtime: Option<SystemTime>,
    perm: Option<u16>,
}

/// An open file.
struct OpenFile {
    ino: u64,
    /// Opened with `O_APPEND`: every write goes to the end. The backend handle
    /// is not in append mode, so that written-back pages can go where they belong.
    append: bool,
    state: Mutex<FileState>,
}

struct FileState {
    file: Box<dyn VfsFile>,
    /// The backend handle accepts writes (it was opened, or reopened, for writing).
    writable: bool,
    /// [`Host::epoch`] when `file` was opened.
    epoch: u64,
}

/// One entry of a directory snapshot.
struct Listed {
    ino: u64,
    kind: fuser::FileType,
    name: String,
}

/// The FUSE file system serving one mount.
pub(crate) struct Host {
    fs: Arc<dyn FileSystem>,
    fold: bool,
    read_only: bool,
    uid: u32,
    gid: u32,
    total_size: u64,
    free_size: u64,
    /// Shown as the time of files whose backend keeps none.
    started: SystemTime,
    nodes: RwLock<Nodes>,
    files: RwLock<HashMap<u64, Arc<OpenFile>>>,
    dirs: RwLock<HashMap<u64, Arc<Vec<Listed>>>>,
    overrides: Mutex<HashMap<u64, Overrides>>,
    /// With folding: per directory (by its path), folded name → real name.
    /// Dropped by every change made through the mount.
    folded: RwLock<HashMap<VPath, Arc<HashMap<String, String>>>>,
    next_fh: AtomicU64,
    /// Held for writing while a rename runs, from the backend's part to the
    /// inode table's and the open handles'; for reading by every request that
    /// goes from an inode or a handle to a backend path. Without it a write
    /// could land in, and be acknowledged for, a copy that the rename of a
    /// folder is about to delete. Taken once per request, before anything else.
    /// Reads do without: whichever copy they reach has the same bytes.
    paths: RwLock<()>,
    /// Bumped when the bytes behind a path may have moved in the backend: a
    /// layered one copies a file up when it is first opened for writing, and
    /// moves a folder by copying it. Read handles older than that reopen.
    epoch: AtomicU64,
}

impl Host {
    pub(crate) fn new(fs: Arc<dyn FileSystem>, opts: &MountOptions, uid: u32, gid: u32) -> Self {
        Self {
            read_only: opts.read_only || fs.is_read_only(),
            fs,
            fold: opts.case_insensitive,
            uid,
            gid,
            total_size: opts.total_size,
            free_size: opts.free_size.min(opts.total_size),
            started: SystemTime::now(),
            nodes: RwLock::new(Nodes::new(opts.case_insensitive)),
            files: RwLock::new(HashMap::new()),
            dirs: RwLock::new(HashMap::new()),
            overrides: Mutex::new(HashMap::new()),
            folded: RwLock::new(HashMap::new()),
            next_fh: AtomicU64::new(1),
            paths: RwLock::new(()),
            epoch: AtomicU64::new(0),
        }
    }

    /// Runs a request during which no path changes.
    fn steady<T>(&self, request: impl FnOnce() -> T) -> T {
        let _paths = read(&self.paths);
        request()
    }

    // --- lookups ---------------------------------------------------------------

    fn path_of(&self, ino: u64) -> Result<VPath, Errno> {
        read(&self.nodes).path(ino).ok_or(Errno::ENOENT)
    }

    fn ino_of(&self, path: &VPath) -> u64 {
        if let Some(ino) = read(&self.nodes).find(path) {
            return ino;
        }
        write(&self.nodes).ino(path)
    }

    /// Folded name → real name for the directory `dir`.
    fn fold_index(&self, dir: &VPath) -> Result<Arc<HashMap<String, String>>, Errno> {
        if let Some(hit) = read(&self.folded).get(dir) {
            return Ok(Arc::clone(hit));
        }
        let entries = self.fs.read_dir(dir).map_err(|e| errno(&e))?;
        let mut index = HashMap::with_capacity(entries.len());
        for e in entries {
            index.entry(e.name.to_lowercase()).or_insert(e.name);
        }
        let index = Arc::new(index);
        write(&self.folded).insert(dir.clone(), Arc::clone(&index));
        Ok(index)
    }

    /// The entry `name` names in `parent`: its path and metadata, or `None`.
    fn resolve(&self, parent: &VPath, name: &str) -> Result<Option<(VPath, Metadata)>, Errno> {
        let path = if self.fold {
            let index = match self.fold_index(parent) {
                Ok(index) => index,
                Err(e) if e == Errno::ENOENT => return Ok(None),
                Err(e) => return Err(e),
            };
            match index.get(&name.to_lowercase()) {
                Some(real) => join(parent, real)?,
                None => return Ok(None),
            }
        } else {
            join(parent, name)?
        };
        match self.fs.metadata(&path) {
            Ok(meta) => Ok(Some((path, meta))),
            Err(VfsError::NotFound(_)) => Ok(None),
            Err(e) => Err(errno(&e)),
        }
    }

    /// Something changed through the mount: cached folded listings are stale.
    fn changed(&self) {
        if self.fold {
            write(&self.folded).clear();
        }
    }

    fn writable(&self) -> Result<(), Errno> {
        if self.read_only { Err(Errno::EROFS) } else { Ok(()) }
    }

    // --- attributes --------------------------------------------------------------

    fn attr(&self, ino: u64, meta: &Metadata) -> FileAttr {
        let o = lock(&self.overrides).get(&ino).copied().unwrap_or_default();
        let mtime = o.mtime.or(meta.modified).unwrap_or(self.started);
        let dir = meta.is_dir();
        let default_perm = if meta.read_only || self.read_only { PERM_RO } else { PERM };
        FileAttr {
            ino: INodeNo(ino),
            size: meta.len,
            blocks: meta.len.div_ceil(512),
            atime: o.atime.unwrap_or(mtime),
            mtime,
            ctime: mtime,
            crtime: mtime,
            kind: if dir { fuser::FileType::Directory } else { fuser::FileType::RegularFile },
            perm: o.perm.unwrap_or(default_perm),
            nlink: if dir { 2 } else { 1 },
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    /// Metadata of an open file whose path is gone (unlinked while open).
    fn handle_meta(&self, fh: u64) -> Result<Metadata, Errno> {
        let of = self.file(fh)?;
        let mut st = lock(&of.state);
        let len = st.file.seek(SeekFrom::End(0)).map_err(|e| io_errno(&e))?;
        Ok(Metadata::file(len))
    }

    fn getattr_of(&self, ino: u64, fh: Option<u64>) -> Result<FileAttr, Errno> {
        let path = read(&self.nodes).path(ino);
        let meta = match path.map(|p| self.fs.metadata(&p)) {
            Some(Ok(meta)) => meta,
            Some(Err(e)) => match fh {
                Some(fh) => self.handle_meta(fh)?,
                None => return Err(errno(&e)),
            },
            None => match fh {
                Some(fh) => self.handle_meta(fh)?,
                None => return Err(Errno::ENOENT),
            },
        };
        Ok(self.attr(ino, &meta))
    }

    fn set_override(&self, ino: u64, f: impl FnOnce(&mut Overrides)) {
        f(lock(&self.overrides).entry(ino).or_default());
    }

    // --- handles -------------------------------------------------------------------

    fn file(&self, fh: u64) -> Result<Arc<OpenFile>, Errno> {
        read(&self.files).get(&fh).cloned().ok_or(Errno::EBADF)
    }

    fn add_file(&self, ino: u64, append: bool, state: FileState) -> u64 {
        let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
        let of = OpenFile { ino, append, state: Mutex::new(state) };
        write(&self.files).insert(fh, Arc::new(of));
        fh
    }

    /// Reopens a handle for writing, the first time it writes.
    fn make_writable(&self, of: &OpenFile, st: &mut FileState) -> Result<(), Errno> {
        if st.writable {
            return Ok(());
        }
        self.writable()?;
        let path = self.path_of(of.ino)?;
        let options = OpenOptions::new().read(true).write(true);
        st.file = self.fs.open(&path, &options).map_err(|e| errno(&e))?;
        st.writable = true;
        st.epoch = self.moved();
        Ok(())
    }

    /// Records that bytes may have moved in the backend; returns the new epoch.
    fn moved(&self) -> u64 {
        self.epoch.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Reopens a read handle that may still be looking where its file used to
    /// be. A file that was unlinked has no path left, and keeps what it has.
    fn refresh(&self, of: &OpenFile, st: &mut FileState) {
        let now = self.epoch.load(Ordering::SeqCst);
        if st.writable || st.epoch == now {
            return;
        }
        if let Ok(path) = self.path_of(of.ino)
            && let Ok(file) = self.fs.open(&path, &OpenOptions::reading())
        {
            st.file = file;
        }
        st.epoch = now;
    }

    fn do_open(&self, ino: u64, flags: i32) -> Result<(u64, FopenFlags), Errno> {
        let path = self.path_of(ino)?;
        let wants_write = OpenFlags(flags).acc_mode() != OpenAccMode::O_RDONLY;
        let truncate = flags & libc::O_TRUNC != 0;
        let append = flags & libc::O_APPEND != 0;
        if wants_write {
            self.writable()?;
        }
        let state = if wants_write && truncate {
            let options = OpenOptions::new().read(true).write(true).truncate(true);
            let file = self.fs.open(&path, &options).map_err(|e| errno(&e))?;
            FileState { file, writable: true, epoch: self.moved() }
        } else {
            let epoch = self.epoch.load(Ordering::SeqCst);
            let file = self.fs.open(&path, &OpenOptions::reading()).map_err(|e| errno(&e))?;
            FileState { file, writable: false, epoch }
        };
        if truncate {
            self.set_override(ino, |o| o.mtime = None);
        }
        let fh = self.add_file(ino, append, state);
        // Read-only opens keep the page cache: nothing changes a file behind
        // the kernel's back, every write comes through this mount.
        let open_flags = if wants_write { FopenFlags::empty() } else { FopenFlags::FOPEN_KEEP_CACHE };
        Ok((fh, open_flags))
    }

    fn do_read(&self, fh: u64, offset: u64, size: u32) -> Result<Vec<u8>, Errno> {
        let of = self.file(fh)?;
        let mut st = lock(&of.state);
        self.refresh(&of, &mut st);
        st.file.seek(SeekFrom::Start(offset)).map_err(|e| io_errno(&e))?;
        let mut buf = vec![0u8; size as usize];
        let mut filled = 0;
        while filled < buf.len() {
            match st.file.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(io_errno(&e)),
            }
        }
        buf.truncate(filled);
        Ok(buf)
    }

    /// `cached` marks pages written back from a memory map: they carry their own offset.
    fn do_write(&self, fh: u64, offset: u64, data: &[u8], cached: bool) -> Result<u32, Errno> {
        let of = self.file(fh)?;
        let mut st = lock(&of.state);
        self.make_writable(&of, &mut st)?;
        let at = if of.append && !cached { SeekFrom::End(0) } else { SeekFrom::Start(offset) };
        st.file.seek(at).map_err(|e| io_errno(&e))?;
        st.file.write_all(data).map_err(|e| io_errno(&e))?;
        drop(st);
        self.set_override(of.ino, |o| o.mtime = None);
        Ok(data.len() as u32)
    }

    fn set_size(&self, ino: u64, fh: Option<u64>, size: u64) -> Result<(), Errno> {
        self.writable()?;
        if let Some(fh) = fh
            && let Ok(of) = self.file(fh)
        {
            let mut st = lock(&of.state);
            self.make_writable(&of, &mut st)?;
            st.file.set_len(size).map_err(|e| io_errno(&e))?;
        } else {
            let path = self.path_of(ino)?;
            let mut file = self.fs.open(&path, &OpenOptions::new().write(true)).map_err(|e| errno(&e))?;
            file.set_len(size).map_err(|e| io_errno(&e))?;
            self.moved();
        }
        self.set_override(ino, |o| o.mtime = None);
        Ok(())
    }

    // --- directories -----------------------------------------------------------------

    fn snapshot(&self, ino: u64) -> Result<Vec<Listed>, Errno> {
        let path = self.path_of(ino)?;
        let entries = self.fs.read_dir(&path).map_err(|e| errno(&e))?;
        let parent = path.parent().map_or(ROOT, |p| self.ino_of(&p));
        let mut out = Vec::with_capacity(entries.len() + 2);
        out.push(Listed { ino, kind: fuser::FileType::Directory, name: ".".to_owned() });
        out.push(Listed { ino: parent, kind: fuser::FileType::Directory, name: "..".to_owned() });
        let mut seen = std::collections::HashSet::new();
        for e in entries {
            if self.fold && !seen.insert(e.name.to_lowercase()) {
                continue; // another layer's spelling of a name already listed
            }
            let Ok(child) = join(&path, &e.name) else { continue };
            let kind = match e.file_type {
                FileType::Dir => fuser::FileType::Directory,
                FileType::File => fuser::FileType::RegularFile,
            };
            out.push(Listed { ino: self.ino_of(&child), kind, name: e.name });
        }
        Ok(out)
    }

    // --- namespace changes -------------------------------------------------------------

    fn do_mkdir(&self, parent: u64, name: &OsStr, mode: u32, umask: u32) -> Result<FileAttr, Errno> {
        self.writable()?;
        let ppath = self.path_of(parent)?;
        let name = component(name)?;
        if self.resolve(&ppath, name)?.is_some() {
            return Err(Errno::EEXIST);
        }
        let path = join(&ppath, name)?;
        self.fs.create_dir(&path).map_err(|e| errno(&e))?;
        self.changed();
        let meta = self.fs.metadata(&path).map_err(|e| errno(&e))?;
        let ino = self.ino_of(&path);
        let perm = (mode & !umask & 0o7777) as u16;
        if perm != PERM {
            self.set_override(ino, |o| o.perm = Some(perm));
        }
        Ok(self.attr(ino, &meta))
    }

    fn do_create(
        &self,
        parent: u64,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: i32,
    ) -> Result<(FileAttr, u64), Errno> {
        self.writable()?;
        let ppath = self.path_of(parent)?;
        let name = component(name)?;
        let append = flags & libc::O_APPEND != 0;
        let existing = self.resolve(&ppath, name)?;
        let (path, file, new) = if let Some((path, meta)) = existing {
            if flags & libc::O_EXCL != 0 {
                return Err(Errno::EEXIST);
            }
            if meta.is_dir() {
                return Err(Errno::EISDIR);
            }
            let truncate = flags & libc::O_TRUNC != 0;
            let options = OpenOptions::new().read(true).write(true).truncate(truncate);
            let file = self.fs.open(&path, &options).map_err(|e| errno(&e))?;
            (path, file, false)
        } else {
            let path = join(&ppath, name)?;
            let options = OpenOptions::new().read(true).write(true).create_new(true);
            let file = match self.fs.open(&path, &options) {
                Ok(file) => file,
                // Someone created it in the meantime.
                Err(VfsError::AlreadyExists(_)) if flags & libc::O_EXCL == 0 => {
                    self.fs.open(&path, &OpenOptions::new().read(true).write(true)).map_err(|e| errno(&e))?
                }
                Err(e) => return Err(errno(&e)),
            };
            (path, file, true)
        };
        if new {
            self.changed();
        }
        let meta = self.fs.metadata(&path).map_err(|e| errno(&e))?;
        let ino = self.ino_of(&path);
        let perm = (mode & !umask & 0o7777) as u16;
        if new && perm != PERM && perm != 0o644 {
            self.set_override(ino, |o| o.perm = Some(perm));
        }
        // Opening an existing file for writing may have copied it up.
        let epoch = if new { self.epoch.load(Ordering::SeqCst) } else { self.moved() };
        let fh = self.add_file(ino, append, FileState { file, writable: true, epoch });
        Ok((self.attr(ino, &meta), fh))
    }

    fn do_remove(&self, parent: u64, name: &OsStr, dir: bool) -> Result<(), Errno> {
        self.writable()?;
        let ppath = self.path_of(parent)?;
        let name = component(name).map_err(|_| Errno::ENOENT)?;
        let (path, meta) = self.resolve(&ppath, name)?.ok_or(Errno::ENOENT)?;
        match (dir, meta.is_dir()) {
            (false, true) => return Err(Errno::EISDIR),
            (true, false) => return Err(Errno::ENOTDIR),
            _ => {}
        }
        let result = if dir { self.fs.remove_dir(&path) } else { self.fs.remove_file(&path) };
        result.map_err(|e| errno(&e))?;
        self.changed();
        write(&self.nodes).unlink(&path);
        Ok(())
    }

    /// After the folder `dir` moved: handles on files in it reopen before their
    /// next read or write, since the backend may have copied them elsewhere.
    fn reopen_below(&self, dir: &VPath) {
        self.moved();
        for of in read(&self.files).values() {
            if self.path_of(of.ino).is_ok_and(|p| p.starts_with(dir)) {
                lock(&of.state).writable = false;
            }
        }
    }

    fn do_rename(
        &self,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        flags: RenameFlags,
    ) -> Result<(), Errno> {
        if flags.intersects(RenameFlags::RENAME_EXCHANGE | RenameFlags::RENAME_WHITEOUT) {
            return Err(Errno::EINVAL);
        }
        self.writable()?;
        let _paths = write(&self.paths);
        let (from_dir, to_dir) = (self.path_of(parent)?, self.path_of(newparent)?);
        let name = component(name).map_err(|_| Errno::ENOENT)?;
        let newname = component(newname)?;
        let (from, from_meta) = self.resolve(&from_dir, name)?.ok_or(Errno::ENOENT)?;
        let to = match self.resolve(&to_dir, newname)? {
            Some((existing, _)) => {
                let same = {
                    let nodes = read(&self.nodes);
                    nodes.key(&existing) == nodes.key(&from)
                };
                if same {
                    // The source itself under another spelling: a change of case.
                    join(&to_dir, newname)?
                } else if flags.contains(RenameFlags::RENAME_NOREPLACE) {
                    return Err(Errno::EEXIST);
                } else {
                    existing
                }
            }
            None => join(&to_dir, newname)?,
        };
        self.fs.rename(&from, &to).map_err(|e| errno(&e))?;
        self.changed();
        write(&self.nodes).rename(&from, &to);
        if from_meta.is_dir() {
            self.reopen_below(&to);
        }
        Ok(())
    }
}

impl fuser::Filesystem for Host {
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> io::Result<()> {
        // Lookups and listings in one directory may run at the same time, and
        // `open(O_TRUNC)` arrives as one request instead of a truncate + open.
        for flag in [InitFlags::FUSE_PARALLEL_DIROPS, InitFlags::FUSE_ATOMIC_O_TRUNC] {
            let _ = config.add_capabilities(flag);
        }
        Ok(())
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let found = self.steady(|| {
            let ppath = self.path_of(parent.0)?;
            let name = component(name).map_err(|_| Errno::ENOENT)?;
            let (path, meta) = self.resolve(&ppath, name)?.ok_or(Errno::ENOENT)?;
            let ino = self.ino_of(&path);
            Ok::<_, Errno>(self.attr(ino, &meta))
        });
        match found {
            Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
            Err(e) => reply.error(e),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, fh: Option<FileHandle>, reply: ReplyAttr) {
        match self.steady(|| self.getattr_of(ino.0, fh.map(|f| f.0))) {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(e) => reply.error(e),
        }
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<fuser::BsdFileFlags>,
        reply: ReplyAttr,
    ) {
        let ino = ino.0;
        let fh = fh.map(|f| f.0);
        let result = self.steady(|| {
            if let Some(size) = size {
                self.set_size(ino, fh, size)?;
            }
            if mode.is_some() || atime.is_some() || mtime.is_some() {
                self.set_override(ino, |o| {
                    if let Some(mode) = mode {
                        o.perm = Some((mode & 0o7777) as u16);
                    }
                    if let Some(t) = atime {
                        o.atime = Some(time(t));
                    }
                    if let Some(t) = mtime {
                        o.mtime = Some(time(t));
                    }
                });
            }
            self.getattr_of(ino, fh)
        });
        match result {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(e) => reply.error(e),
        }
    }

    fn mkdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, mode: u32, umask: u32, reply: ReplyEntry) {
        match self.steady(|| self.do_mkdir(parent.0, name, mode, umask)) {
            Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
            Err(e) => reply.error(e),
        }
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        match self.steady(|| self.do_remove(parent.0, name, false)) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        match self.steady(|| self.do_remove(parent.0, name, true)) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        reply: ReplyEmpty,
    ) {
        match self.do_rename(parent.0, name, newparent.0, newname, flags) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn open(&self, _req: &Request, ino: INodeNo, flags: OpenFlags, reply: ReplyOpen) {
        match self.steady(|| self.do_open(ino.0, flags.0)) {
            Ok((fh, open_flags)) => reply.opened(FileHandle(fh), open_flags),
            Err(e) => reply.error(e),
        }
    }

    fn read(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<fuser::LockOwner>,
        reply: ReplyData,
    ) {
        match self.do_read(fh.0, offset, size) {
            Ok(data) => reply.data(&data),
            Err(e) => reply.error(e),
        }
    }

    fn write(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<fuser::LockOwner>,
        reply: ReplyWrite,
    ) {
        let cached = write_flags.contains(WriteFlags::FUSE_WRITE_CACHE);
        match self.steady(|| self.do_write(fh.0, offset, data, cached)) {
            Ok(n) => reply.written(n),
            Err(e) => reply.error(e),
        }
    }

    fn flush(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, _lock_owner: fuser::LockOwner, reply: ReplyEmpty) {
        let result = self.file(fh.0).and_then(|of| lock(&of.state).file.flush().map_err(|e| io_errno(&e)));
        match result {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<fuser::LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        if let Some(of) = write(&self.files).remove(&fh.0) {
            let _ = lock(&of.state).file.flush();
        }
        reply.ok();
    }

    fn fsync(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, _datasync: bool, reply: ReplyEmpty) {
        let result = self.file(fh.0).and_then(|of| lock(&of.state).file.sync_all().map_err(|e| io_errno(&e)));
        match result {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn opendir(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        match self.steady(|| self.snapshot(ino.0)) {
            Ok(listing) => {
                let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
                write(&self.dirs).insert(fh, Arc::new(listing));
                reply.opened(FileHandle(fh), FopenFlags::empty());
            }
            Err(e) => reply.error(e),
        }
    }

    fn readdir(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        let Some(listing) = read(&self.dirs).get(&fh.0).cloned() else {
            reply.error(Errno::EBADF);
            return;
        };
        for (i, entry) in listing.iter().enumerate().skip(offset as usize) {
            if reply.add(INodeNo(entry.ino), (i + 1) as u64, entry.kind, &entry.name) {
                break;
            }
        }
        reply.ok();
    }

    fn releasedir(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, _flags: OpenFlags, reply: ReplyEmpty) {
        write(&self.dirs).remove(&fh.0);
        reply.ok();
    }

    fn fsyncdir(&self, _req: &Request, _ino: INodeNo, _fh: FileHandle, _datasync: bool, reply: ReplyEmpty) {
        reply.ok();
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        const BSIZE: u64 = 4096;
        let blocks = self.total_size / BSIZE;
        let free = self.free_size / BSIZE;
        reply.statfs(blocks, free, free, 1 << 24, 1 << 23, BSIZE as u32, NAME_MAX as u32, BSIZE as u32);
    }

    fn access(&self, _req: &Request, ino: INodeNo, mask: AccessFlags, reply: ReplyEmpty) {
        let result = self.steady(|| {
            let path = self.path_of(ino.0)?;
            self.fs.metadata(&path).map_err(|e| errno(&e))?;
            if mask.contains(AccessFlags::W_OK) {
                self.writable()?;
            }
            Ok::<_, Errno>(())
        });
        match result {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: i32,
        reply: ReplyCreate,
    ) {
        match self.steady(|| self.do_create(parent.0, name, mode, umask, flags)) {
            Ok((attr, fh)) => reply.created(&TTL, &attr, Generation(0), FileHandle(fh), FopenFlags::empty()),
            Err(e) => reply.error(e),
        }
    }

    fn fallocate(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        length: u64,
        mode: i32,
        reply: ReplyEmpty,
    ) {
        // Plain preallocation only: grow the file to cover the range.
        if mode != 0 {
            reply.error(Errno::EOPNOTSUPP);
            return;
        }
        let result = self.steady(|| {
            let of = self.file(fh.0)?;
            let mut st = lock(&of.state);
            self.make_writable(&of, &mut st)?;
            let len = st.file.seek(SeekFrom::End(0)).map_err(|e| io_errno(&e))?;
            let end = offset.saturating_add(length);
            if end > len {
                st.file.set_len(end).map_err(|e| io_errno(&e))?;
            }
            drop(st);
            self.set_override(ino.0, |o| o.mtime = None);
            Ok::<_, Errno>(())
        });
        match result {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_map_to_errno() {
        let p = VPath::new("/x").unwrap();
        assert_eq!(errno(&VfsError::NotFound(p.clone())), Errno::ENOENT);
        assert_eq!(errno(&VfsError::DirectoryNotEmpty(p.clone())), Errno::ENOTEMPTY);
        assert_eq!(errno(&VfsError::ReadOnly(p.clone())), Errno::EROFS);
        assert_eq!(errno(&VfsError::InvalidInput("x")), Errno::EINVAL);
        let io = VfsError::Io { path: Some(p), source: io::Error::from_raw_os_error(libc::ENOSPC) };
        assert_eq!(errno(&io), Errno::ENOSPC);
        let wrapped: io::Error = VfsError::IsADirectory(VPath::root()).into();
        assert_eq!(io_errno(&wrapped), Errno::EISDIR);
    }

    #[test]
    fn names_must_be_single_components() {
        assert_eq!(component(OsStr::new("Skyrim.esm")), Ok("Skyrim.esm"));
        assert_eq!(component(OsStr::new("a\\b")), Err(Errno::EINVAL));
        assert_eq!(component(OsStr::new("..")), Err(Errno::EINVAL));
        assert_eq!(component(OsStr::new(&"x".repeat(300))), Err(Errno::ENAMETOOLONG));
    }
}
