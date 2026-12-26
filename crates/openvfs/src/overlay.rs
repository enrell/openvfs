//! Copy-on-write layering: a writable upper layer over read-only lowers.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use crate::casefold::CaseFoldFs;
use crate::error::{Result, VfsError};
use crate::fs::{
    DirEntry, EntryId, FileSystem, FileType, Metadata, Missing, OpenOptions, VfsFile, classify_missing, msg,
};
use crate::ops;
use crate::path::VPath;
use crate::sync;

/// Stacks a writable *upper* layer on top of one or more *lower* layers.
///
/// * **Reads** fall through: the upper layer wins, then lowers in priority
///   order (`lowers[0]` first). Directory listings are merged.
/// * **Writes** never touch the lowers. Modifying a lower file first copies
///   it up ("copy-on-write").
/// * **Deletes** of lower content are recorded as *whiteouts*: the path is
///   hidden from the lower layers. Re-creating a deleted directory makes it
///   *opaque* — the lower directory's old children stay hidden.
///
/// Because lowers are never written, [`OverlayFs::changes`] can always tell
/// you exactly what differs from them, and [`OverlayFs::commit`] can apply
/// that change set somewhere — typically back onto the lower layer.
///
/// ```
/// use openvfs::{Change, MemoryFs, OverlayFs, Vfs};
/// use std::sync::Arc;
///
/// let base = Vfs::memory();
/// base.write("/config.toml", "debug = false")?;
///
/// let overlay = Arc::new(OverlayFs::new(MemoryFs::new(), base.backend().clone()));
/// let vfs = Vfs::from(overlay.clone());
/// vfs.write("/config.toml", "debug = true")?;
///
/// assert_eq!(base.read_to_string("/config.toml")?, "debug = false"); // untouched
/// assert_eq!(overlay.changes()?, [Change::Modified { path: "/config.toml".parse()? }]);
/// # Ok::<(), openvfs::VfsError>(())
/// ```
///
/// # Consistency
///
/// Structural operations (create, remove, rename, copy, opening for write)
/// are **linearizable**: they are serialized by one lock, while reads,
/// listings and [`OverlayFs::changes`] share it. A listing therefore never
/// observes half of a rename, even one that had to copy a lower directory.
/// Bytes written through an already open handle go straight to the upper
/// layer and follow that backend's own guarantees.
///
/// Concurrent modification of the *lower* layers through other handles is not
/// coordinated with the overlay and gives unspecified (but memory-safe) results.
pub struct OverlayFs {
    /// The layers as they were passed in.
    upper: Arc<dyn FileSystem>,
    lowers: Vec<Arc<dyn FileSystem>>,
    /// The layers as looked into: wrapped to ignore case when the overlay does.
    top: Arc<dyn FileSystem>,
    below: Vec<Arc<dyn FileSystem>>,
    /// The wrappers around the lowers, to drop their listings when those may have changed.
    folded_lowers: Vec<Arc<Folded>>,
    /// The whiteouts, doubling as the lock that serializes structural changes.
    state: RwLock<Whiteouts>,
    /// Held by [`OverlayFs::commit`], which stages under names it reuses.
    committing: Mutex<()>,
    /// `path -> metadata` for content that came from a lower layer (an error =
    /// known missing). Lowers do not change while an overlay is live, so these
    /// entries are only dropped when a write touches the overlay. This is what
    /// keeps a view over a hundred mods usable: without it every lookup walks
    /// every layer again.
    meta_cache: RwLock<HashMap<VPath, Result<Metadata, Missing>>>,
    /// Merged listings, same invalidation policy.
    dir_cache: RwLock<HashMap<VPath, Arc<Vec<DirEntry>>>>,
}

type Folded = CaseFoldFs<Arc<dyn FileSystem>>;

/// What one level of the merged tree holds now, and what the lowers held under
/// that name (with their spelling of it).
type Row = (Option<FileType>, Option<(String, FileType)>);

/// Adds a layer's entries on top of `merged`. Ignoring case, a name that only
/// differs in case from one underneath is the same entry: the spelling below is
/// kept and the kind on top wins. Names within one layer are never merged.
fn merge_layer(merged: &mut BTreeMap<String, FileType>, fold: bool, layer: Vec<DirEntry>) {
    if !fold {
        merged.extend(layer.into_iter().map(|e| (e.name, e.file_type)));
        return;
    }
    let below: HashMap<String, String> = merged.keys().map(|n| (n.to_lowercase(), n.clone())).collect();
    for e in layer {
        let name = match below.get(&e.name.to_lowercase()) {
            Some(spelled) if !merged.contains_key(&e.name) => spelled.clone(),
            _ => e.name,
        };
        merged.insert(name, e.file_type);
    }
}

/// Deletes whatever `target` has at `path`, if anything.
fn delete(target: &dyn FileSystem, path: &VPath) -> Result<()> {
    match target.metadata(path) {
        Ok(meta) if meta.is_dir() => target.remove_dir_all(path),
        Ok(_) => target.remove_file(path),
        Err(VfsError::NotFound(_)) => Ok(()),
        Err(e) => Err(e),
    }
}

/// One difference between an overlay and its lower layers.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Change {
    /// The path is new.
    Added {
        /// The new path.
        path: VPath,
        /// What was created.
        kind: FileType,
    },
    /// A file exists in both, with different contents.
    Modified {
        /// The modified file.
        path: VPath,
    },
    /// The path (and, for directories, everything below it) is gone.
    Removed {
        /// The removed path.
        path: VPath,
        /// What was removed.
        kind: FileType,
    },
}

impl Change {
    /// The affected path.
    #[must_use]
    pub fn path(&self) -> &VPath {
        match self {
            Self::Added { path, .. } | Self::Modified { path } | Self::Removed { path, .. } => path,
        }
    }
}

impl fmt::Display for Change {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let slash = |kind: &FileType| if *kind == FileType::Dir { "/" } else { "" };
        match self {
            Self::Added { path, kind } => write!(f, "A {path}{}", slash(kind)),
            Self::Modified { path } => write!(f, "M {path}"),
            Self::Removed { path, kind } => write!(f, "D {path}{}", slash(kind)),
        }
    }
}

/// Paths hidden from the lower layers (with everything below them).
#[derive(Default)]
struct Whiteouts {
    set: BTreeSet<VPath>,
    /// Layers ignore case (Windows): a whiteout hides every spelling of its
    /// path, so `/DATA/a.esm` can't reach a lower `/Data/a.esm` that was removed.
    fold: bool,
}

impl Whiteouts {
    /// The key `path` is stored and looked up under.
    fn key(&self, path: &VPath) -> VPath {
        if self.fold { VPath::new(path.folded().as_str()).unwrap_or_else(|_| path.clone()) } else { path.clone() }
    }

    /// `true` if `path` or one of its ancestors is whited out.
    fn hides(&self, path: &VPath) -> bool {
        !self.set.is_empty() && self.key(path).ancestors().any(|a| self.set.contains(&a))
    }

    /// `true` if `path` itself is whited out.
    fn contains(&self, path: &VPath) -> bool {
        self.set.contains(&self.key(path))
    }

    /// `true` if `dir` itself or anything below it is whited out.
    fn touches(&self, dir: &VPath) -> bool {
        let dir = self.key(dir);
        if self.set.contains(&dir) {
            return true;
        }
        let prefix = dir.descendant_prefix();
        self.set.range(VPath::bound(prefix.clone())..).next().is_some_and(|h| h.as_str().starts_with(&prefix))
    }

    /// Hides `path`; whiteouts below it become redundant and are dropped.
    fn hide(&mut self, path: &VPath) {
        let path = &self.key(path);
        let prefix = path.descendant_prefix();
        let redundant: Vec<VPath> = self
            .set
            .range(VPath::bound(prefix.clone())..)
            .take_while(|h| h.as_str().starts_with(&prefix))
            .cloned()
            .collect();
        for h in redundant {
            self.set.remove(&h);
        }
        self.set.insert(path.clone());
    }
}

enum Location {
    Upper(Metadata),
    Lower(usize, Metadata),
}

impl Location {
    fn meta(&self) -> &Metadata {
        match self {
            Self::Upper(m) | Self::Lower(_, m) => m,
        }
    }

    fn is_dir(&self) -> bool {
        self.meta().is_dir()
    }
}

/// `metadata`, with "not there" mapped to `None` instead of an error.
fn probe(fs: &dyn FileSystem, path: &VPath) -> Result<Option<Metadata>> {
    match fs.metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(VfsError::NotFound(_) | VfsError::NotADirectory(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Compares two files chunk by chunk, without loading either into memory.
fn same_contents(a: &mut dyn Read, b: &mut dyn Read) -> io::Result<bool> {
    fn fill(r: &mut dyn Read, buf: &mut [u8]) -> io::Result<usize> {
        let mut filled = 0;
        while filled < buf.len() {
            match r.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(filled)
    }
    let (mut buf_a, mut buf_b) = (vec![0u8; 64 * 1024], vec![0u8; 64 * 1024]);
    loop {
        let (n_a, n_b) = (fill(a, &mut buf_a)?, fill(b, &mut buf_b)?);
        if n_a != n_b || buf_a[..n_a] != buf_b[..n_b] {
            return Ok(false);
        }
        if n_a == 0 {
            return Ok(true);
        }
    }
}

impl OverlayFs {
    /// One upper layer over one lower layer.
    pub fn new(upper: impl FileSystem + 'static, lower: impl FileSystem + 'static) -> Self {
        Self::with_layers(Arc::new(upper), vec![Arc::new(lower)])
    }

    /// One upper layer over several lowers; `lowers[0]` has the highest priority.
    ///
    /// Lowers are expected to agree on which paths are directories.
    #[must_use]
    pub fn with_layers(upper: Arc<dyn FileSystem>, lowers: Vec<Arc<dyn FileSystem>>) -> Self {
        Self {
            top: upper.clone(),
            below: lowers.clone(),
            folded_lowers: Vec::new(),
            upper,
            lowers,
            state: RwLock::new(Whiteouts::default()),
            committing: Mutex::new(()),
            meta_cache: RwLock::new(HashMap::new()),
            dir_cache: RwLock::new(HashMap::new()),
        }
    }

    /// Treats paths as case-insensitive, as the layers are on Windows. Every
    /// spelling reaches the same entry, layers that spell a name differently
    /// merge into one (spelled as the lowest layer has it), and a removed or
    /// renamed lower file stays hidden whatever spelling asks for it. Off by
    /// default (paths are case-sensitive).
    ///
    /// One case-sensitive layer may hold two entries whose names differ only in
    /// case. Both are listed, and each can be read by its exact name, but the
    /// overlay could not keep a change to one from reaching the other: writing,
    /// removing or renaming either fails with [`VfsError::AmbiguousCase`].
    #[must_use]
    pub fn case_insensitive(mut self, yes: bool) -> Self {
        sync::write(&self.state).fold = yes;
        self.folded_lowers =
            if yes { self.lowers.iter().map(|l| Arc::new(Folded::new(l.clone()))).collect() } else { Vec::new() };
        self.below = if yes {
            self.folded_lowers.iter().map(|l| l.clone() as Arc<dyn FileSystem>).collect()
        } else {
            self.lowers.clone()
        };
        self.top = if yes { Arc::new(Folded::new(self.upper.clone())) } else { self.upper.clone() };
        self.invalidate();
        self
    }

    /// The writable layer.
    #[must_use]
    pub fn upper(&self) -> &Arc<dyn FileSystem> {
        &self.upper
    }

    /// The read-only layers, highest priority first.
    #[must_use]
    pub fn lowers(&self) -> &[Arc<dyn FileSystem>] {
        &self.lowers
    }

    /// The current whiteouts, sorted (useful for debugging and persistence).
    #[must_use]
    pub fn whiteouts(&self) -> Vec<VPath> {
        sync::read(&self.state).set.iter().cloned().collect()
    }

    /// Drops every cached lookup. Called by anything that changes the view.
    fn invalidate(&self) {
        sync::write(&self.meta_cache).clear();
        sync::write(&self.dir_cache).clear();
    }

    /// Also forgets what was looked up in the lowers, after something may have written there.
    /// Called with the state lock held for writing, so that no lookup in flight can put back
    /// what it saw before.
    fn forget_lowers(&self) {
        for lower in &self.below {
            lower.refresh();
        }
        self.invalidate();
    }

    /// Runs a change to the view under the state lock and drops the caches *before* releasing it.
    ///
    /// Lookups fill the caches while they hold the state lock for reading, so none can store what
    /// it saw before the change after the caches were dropped.
    fn change<T>(&self, f: impl FnOnce(&mut Whiteouts) -> T) -> T {
        let mut w = sync::write(&self.state);
        let r = f(&mut w);
        self.invalidate();
        r
    }

    /// Hides `path` without touching any layer: records a whiteout so lower
    /// content at `path` becomes invisible. Unlike [`OverlayFs::remove_file`]
    /// and friends, nothing is deleted — this exists to *replay* whiteouts a
    /// caller persisted from [`OverlayFs::whiteouts`]. If `path` exists in the
    /// upper it stays visible; prefer `remove_*` for an actual delete.
    pub fn hide(&self, path: &VPath) {
        self.change(|w| w.hide(path));
    }

    /// Cheap check for pending writes. May be `true` while [`OverlayFs::changes`]
    /// is empty — e.g. after a file was copied up but rewritten unchanged.
    pub fn is_dirty(&self) -> Result<bool> {
        let w = sync::read(&self.state);
        Ok(!w.set.is_empty() || !self.top.read_dir(&VPath::root())?.is_empty())
    }

    /// Computes every difference between the merged view and the lowers.
    ///
    /// The list is a consistent snapshot, sorted by path, with parents before
    /// children and a `Removed` before an `Added` of the same path — so it can
    /// be replayed top-down (see [`OverlayFs::commit`]). Untouched subtrees are
    /// skipped without being read, and files that were rewritten with identical
    /// bytes are not reported.
    pub fn changes(&self) -> Result<Vec<Change>> {
        let w = sync::read(&self.state);
        let mut out = Vec::new();
        self.diff_dir(&w, &VPath::root(), &mut out)?;
        Ok(out)
    }

    /// Replays [`OverlayFs::changes`] onto `target`, streaming file contents,
    /// and returns the applied changes. Usually followed by [`OverlayFs::reset`].
    ///
    /// For an exact result, `target` should hold what the lowers hold — with a
    /// single lower, pass the lower itself to "save" the overlay.
    ///
    /// Files are replaced rather than rewritten ([`FileSystem::replace_file`]),
    /// and removals come last, once the new content is in place. The exception
    /// is what stands in the way of a new path (a file becoming a folder, a
    /// rename that only changes case): that is removed just before its
    /// replacement is written.
    ///
    /// A removed folder that holds entries the view never showed, such as host
    /// symlinks, fails the whole commit with [`VfsError::HiddenEntries`] before
    /// anything is touched.
    ///
    /// Two entries the overlay cannot tell apart (see
    /// [`OverlayFs::case_insensitive`]) fail it with [`VfsError::AmbiguousCase`],
    /// likewise before anything is touched.
    ///
    /// The replay is **idempotent but not atomic**: if it fails midway,
    /// `target` holds part of the change set and the overlay is unchanged, so
    /// calling `commit` again finishes the job.
    pub fn commit(&self, target: &dyn FileSystem) -> Result<Vec<Change>> {
        let _one_at_a_time = self.committing.lock().unwrap_or_else(PoisonError::into_inner);
        let w = sync::read(&self.state);
        let mut changes = Vec::new();
        self.diff_dir(&w, &VPath::root(), &mut changes)?;

        if w.fold {
            // Changes to twins are refused as they are made, but the upper and the
            // whiteouts may come from elsewhere (see `hide`).
            let mut seen = HashSet::new();
            for change in &changes {
                if !matches!(change, Change::Added { .. }) && !seen.insert(change.path().folded()) {
                    return Err(VfsError::AmbiguousCase(change.path().clone()));
                }
            }
        }

        for change in &changes {
            if let Change::Removed { path, kind: FileType::Dir } = change {
                match target.has_hidden_entries(path) {
                    Ok(true) => return Err(VfsError::HiddenEntries(path.clone())),
                    Ok(false) | Err(VfsError::NotFound(_) | VfsError::NotADirectory(_)) => {}
                    Err(e) => return Err(e),
                }
            }
        }

        let result = self.apply(&w, &changes, target);
        drop(w);
        self.change(|_| self.forget_lowers()); // `target` is often one of them
        result.map(|()| changes)
    }

    /// The writing half of [`OverlayFs::commit`].
    fn apply(&self, w: &Whiteouts, changes: &[Change], target: &dyn FileSystem) -> Result<()> {
        // Removed paths that a new one takes the place of. Compared ignoring
        // case whatever the overlay does, because the target may ignore it.
        let mut in_the_way: HashMap<_, Vec<&VPath>> = HashMap::new();
        for change in changes {
            if let Change::Removed { path, .. } = change {
                in_the_way.entry(path.folded()).or_default().push(path);
            }
        }
        for change in changes {
            if let Change::Added { path, .. } = change {
                for old in in_the_way.remove(&path.folded()).unwrap_or_default() {
                    delete(target, old)?;
                }
            }
            match change {
                Change::Removed { .. } => {}
                Change::Added { path, kind: FileType::Dir } => match target.create_dir(path) {
                    Ok(()) => {}
                    Err(VfsError::AlreadyExists(_)) if target.metadata(path)?.is_dir() => {}
                    Err(e) => return Err(e),
                },
                Change::Added { path, kind: FileType::File } | Change::Modified { path } => {
                    let mut reader = self.open_in(w, path, OpenOptions::reading())?;
                    ops::replace_resumably(&mut reader, target, path)?;
                }
            }
        }
        for change in changes {
            if let Change::Removed { path, .. } = change
                && in_the_way.contains_key(&path.folded())
            {
                delete(target, path)?;
            }
        }
        Ok(())
    }

    /// Discards every pending change: empties the upper layer and forgets whiteouts.
    pub fn reset(&self) -> Result<()> {
        self.change(|w| {
            self.forget_lowers();
            for entry in self.top.read_dir(&VPath::root())? {
                if entry.is_dir() {
                    self.top.remove_dir_all(&entry.path)?;
                } else {
                    self.top.remove_file(&entry.path)?;
                }
            }
            w.set.clear();
            Ok(())
        })
    }

    // --- lookup (all under the state lock) ---------------------------------

    /// The lowers as they were, ignoring whiteouts.
    fn base_lookup(&self, path: &VPath) -> Result<Option<(usize, Metadata)>> {
        for (layer, lower) in self.below.iter().enumerate() {
            if let Some(meta) = probe(&**lower, path)? {
                return Ok(Some((layer, meta)));
            }
        }
        Ok(None)
    }

    /// The lowers as currently visible through the overlay.
    fn lower_lookup(&self, w: &Whiteouts, path: &VPath) -> Result<Option<(usize, Metadata)>> {
        if w.hides(path) { Ok(None) } else { self.base_lookup(path) }
    }

    fn locate(&self, w: &Whiteouts, path: &VPath) -> Result<Option<Location>> {
        if let Some(meta) = probe(&*self.top, path)? {
            return Ok(Some(Location::Upper(meta)));
        }
        Ok(self.lower_lookup(w, path)?.map(|(layer, meta)| Location::Lower(layer, meta)))
    }

    /// Fails if a lower layer holds `path` in several spellings, which a change
    /// here could not tell apart: whiteouts and the upper layer ignore case.
    fn require_distinct(&self, w: &Whiteouts, path: &VPath) -> Result<()> {
        if !w.hides(path) && self.folded_lowers.iter().any(|lower| lower.is_ambiguous(path)) {
            return Err(VfsError::AmbiguousCase(path.clone()));
        }
        Ok(())
    }

    /// The listing of `dir`, to be recreated in the upper layer. Fails if two
    /// names differ only in case, as one would replace the other there.
    fn listing_to_copy(&self, w: &Whiteouts, dir: &VPath) -> Result<Vec<DirEntry>> {
        let entries = self.read_dir_in(w, dir)?;
        if w.fold {
            let mut seen = HashSet::new();
            if let Some(twin) = entries.iter().find(|e| !seen.insert(e.name.to_lowercase())) {
                return Err(VfsError::AmbiguousCase(twin.path.clone()));
            }
        }
        Ok(entries)
    }

    fn in_upper(&self, path: &VPath) -> Result<bool> {
        Ok(probe(&*self.top, path)?.is_some())
    }

    fn missing(&self, w: &Whiteouts, path: &VPath) -> VfsError {
        classify_missing(path, |p| self.locate(w, p).ok().flatten().map(|loc| loc.meta().file_type))
    }

    /// The parent of `path` must be a directory in the merged view; errors name `path`.
    fn require_parent_dir(&self, w: &Whiteouts, path: &VPath) -> Result<VPath> {
        let parent = path.parent().unwrap_or_else(VPath::root);
        match self.locate(w, &parent)? {
            Some(loc) if loc.is_dir() => Ok(parent),
            Some(_) => Err(VfsError::NotADirectory(path.clone())),
            None => Err(self.missing(w, path)),
        }
    }

    /// Union of the lower listings for `dir`, ignoring whiteouts.
    fn base_read_dir(&self, fold: bool, dir: &VPath) -> Result<BTreeMap<String, FileType>> {
        let mut merged = BTreeMap::new();
        for lower in self.below.iter().rev() {
            if probe(&**lower, dir)?.is_some_and(|m| m.is_dir()) {
                merge_layer(&mut merged, fold, lower.read_dir(dir)?);
            }
        }
        Ok(merged)
    }

    fn read_dir_in(&self, w: &Whiteouts, path: &VPath) -> Result<Vec<DirEntry>> {
        let in_upper = match self.locate(w, path)? {
            Some(loc) if loc.is_dir() => matches!(loc, Location::Upper(_)),
            Some(_) => return Err(VfsError::NotADirectory(path.clone())),
            None => return Err(self.missing(w, path)),
        };
        let mut merged = BTreeMap::new();
        if !w.hides(path) {
            let lower = self.base_read_dir(w.fold, path)?;
            merged.extend(lower.into_iter().filter(|(name, _)| !w.contains(&path.child(name))));
        }
        if in_upper {
            merge_layer(&mut merged, w.fold, self.top.read_dir(path)?);
        }
        Ok(merged.into_iter().map(|(name, file_type)| DirEntry { path: path.child(&name), name, file_type }).collect())
    }

    // --- copy-on-write ------------------------------------------------------

    /// Mirrors `dir` and its ancestors into the upper layer.
    fn ensure_upper_dir(&self, dir: &VPath) -> Result<()> {
        let mut missing = Vec::new();
        for ancestor in dir.ancestors() {
            if self.in_upper(&ancestor)? {
                break;
            }
            missing.push(ancestor);
        }
        for d in missing.into_iter().rev() {
            match self.top.create_dir(&d) {
                Ok(()) | Err(VfsError::AlreadyExists(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Copies `from` (in `source`) to `to` in the upper layer *atomically*:
    /// the bytes go to a fresh temporary sibling that is renamed into place,
    /// so a failure midway never leaves a partial file shadowing `to`.
    fn copy_into_upper(&self, source: &dyn FileSystem, from: &VPath, to: &VPath) -> Result<()> {
        let parent = to.parent().unwrap_or_else(VPath::root);
        self.ensure_upper_dir(&parent)?;
        let tmp = loop {
            let tmp = ops::temp_sibling(to, "copyup");
            if !self.in_upper(&tmp)? {
                break tmp;
            }
        };
        let result = (|| {
            let mut reader = source.open(from, &OpenOptions::reading())?;
            let mut writer = self.top.open(&tmp, &OpenOptions::new().write(true).create_new(true))?;
            io::copy(&mut reader, &mut writer).and_then(|_| writer.flush()).map_err(|e| VfsError::from_io(to, e))?;
            drop(writer);
            self.top.rename(&tmp, to)
        })();
        if result.is_err() {
            let _ = self.top.remove_file(&tmp); // best effort
        }
        result.map_err(|e| e.with_path(to))
    }

    /// Makes the upper layer hold everything visible at `path`.
    fn materialize(&self, w: &Whiteouts, path: &VPath) -> Result<()> {
        match self.locate(w, path)? {
            Some(loc) if loc.is_dir() => {
                self.ensure_upper_dir(path)?;
                for entry in self.listing_to_copy(w, path)? {
                    self.materialize(w, &entry.path)?;
                }
                Ok(())
            }
            Some(Location::Lower(layer, _)) => self.copy_into_upper(&*self.below[layer], path, path),
            Some(Location::Upper(_)) => Ok(()),
            None => Err(self.missing(w, path)),
        }
    }

    /// A rename that only changes case, when the overlay ignores it: the entry
    /// stays where it is under a new spelling.
    fn recase_in(&self, w: &mut Whiteouts, from: &VPath, to: &VPath) -> Result<()> {
        let parent = from.parent().unwrap_or_else(VPath::root);
        let target = parent.child(to.file_name().unwrap_or_default());
        self.materialize(w, from)?;
        self.top.rename(from, &target)?;
        // Hiding the lowers' spelling leaves the upper's as the only one.
        if self.lower_lookup(w, from)?.is_some() {
            w.hide(from);
        }
        Ok(())
    }

    // --- mutations (callers hold the state lock for writing) ----------------

    fn create_dir_in(&self, w: &Whiteouts, path: &VPath) -> Result<()> {
        if path.is_root() || self.locate(w, path)?.is_some() {
            return Err(VfsError::AlreadyExists(path.clone()));
        }
        let parent = self.require_parent_dir(w, path)?;
        self.ensure_upper_dir(&parent)?;
        // If `path` was whited out it stays hidden: the new directory is opaque.
        self.top.create_dir(path)
    }

    fn remove_file_in(&self, w: &mut Whiteouts, path: &VPath) -> Result<()> {
        match self.locate(w, path)? {
            None => return Err(self.missing(w, path)),
            Some(loc) if loc.is_dir() => return Err(VfsError::IsADirectory(path.clone())),
            Some(_) => {}
        }
        self.require_distinct(w, path)?;
        if self.in_upper(path)? {
            self.top.remove_file(path)?;
        }
        if self.lower_lookup(w, path)?.is_some() {
            w.hide(path);
        }
        Ok(())
    }

    fn remove_dir_in(&self, w: &mut Whiteouts, path: &VPath, recursive: bool) -> Result<()> {
        if path.is_root() {
            return Err(VfsError::InvalidInput(msg::REMOVE_ROOT));
        }
        match self.locate(w, path)? {
            None => return Err(self.missing(w, path)),
            Some(loc) if !loc.is_dir() => return Err(VfsError::NotADirectory(path.clone())),
            Some(_) => {}
        }
        if !recursive && !self.read_dir_in(w, path)?.is_empty() {
            return Err(VfsError::DirectoryNotEmpty(path.clone()));
        }
        self.require_distinct(w, path)?;
        if self.in_upper(path)? {
            if recursive {
                self.top.remove_dir_all(path)?;
            } else {
                // Refused by the layer if it holds anything it does not list.
                self.top.remove_dir(path)?;
            }
        }
        // One whiteout hides the whole lower subtree: O(upper subtree), not O(tree).
        if self.lower_lookup(w, path)?.is_some() {
            w.hide(path);
        }
        Ok(())
    }

    fn rename_in(&self, w: &mut Whiteouts, from: &VPath, to: &VPath) -> Result<()> {
        if from.is_root() || to.is_root() {
            return Err(VfsError::InvalidInput(msg::RENAME_ROOT));
        }
        let Some(src) = self.locate(w, from)? else {
            return Err(self.missing(w, from));
        };
        if from == to {
            return if self.top.is_read_only() { Err(VfsError::ReadOnly(from.clone())) } else { Ok(()) };
        }
        self.require_distinct(w, from)?;
        self.require_distinct(w, to)?;
        if w.fold && from.eq_ignore_case(to) {
            return self.recase_in(w, from, to);
        }
        let inside = if w.fold { to.ancestors().any(|a| a.eq_ignore_case(from)) } else { to.starts_with(from) };
        if src.is_dir() && inside {
            return Err(VfsError::InvalidInput(msg::INTO_ITSELF));
        }
        let to_parent = self.require_parent_dir(w, to)?;
        if let Some(dst) = self.locate(w, to)? {
            match (src.is_dir(), dst.is_dir()) {
                (_, true) => return Err(VfsError::AlreadyExists(to.clone())),
                (true, false) => return Err(VfsError::NotADirectory(to.clone())),
                // An existing file at `to` is replaced atomically below (an upper
                // file wins over any lower one), so nothing is deleted up front.
                (false, false) => {}
            }
        }
        let from_in_lower = self.lower_lookup(w, from)?.is_some();

        if !src.is_dir() {
            match src {
                Location::Upper(_) => {
                    self.ensure_upper_dir(&to_parent)?;
                    self.top.rename(from, to)?;
                }
                Location::Lower(layer, _) => self.copy_into_upper(&*self.below[layer], from, to)?,
            }
            if from_in_lower {
                w.hide(from);
            }
            return Ok(());
        }

        if !from_in_lower {
            // Fast path: the directory lives only in the upper layer.
            self.ensure_upper_dir(&to_parent)?;
            return self.top.rename(from, to);
        }
        // What the upper does not list would not be copied, and be deleted with the rest.
        if self.in_upper(from)? && self.top.has_hidden_entries(from)? {
            return Err(VfsError::HiddenEntries(from.clone()));
        }
        // Lower content can't be moved: copy it up under the new name, then hide
        // the old one. On failure, roll the partial copy back (`to` was free).
        if let Err(e) = self.copy_tree_in(w, from, to) {
            if self.locate(w, to).is_ok_and(|loc| loc.is_some()) {
                let _ = self.remove_dir_in(w, to, true);
            }
            return Err(e);
        }
        self.remove_dir_in(w, from, true)
    }

    fn copy_file_in(&self, w: &Whiteouts, from: &VPath, to: &VPath) -> Result<u64> {
        let src = match self.locate(w, from)? {
            None => return Err(self.missing(w, from)),
            Some(loc) if loc.is_dir() => return Err(VfsError::IsADirectory(from.clone())),
            Some(loc) => loc,
        };
        if from == to || (w.fold && from.eq_ignore_case(to)) {
            return Err(VfsError::InvalidInput(msg::SAME_FILE));
        }
        let parent = self.require_parent_dir(w, to)?;
        if self.locate(w, to)?.is_some_and(|loc| loc.is_dir()) {
            return Err(VfsError::IsADirectory(to.clone()));
        }
        self.require_distinct(w, to)?;
        self.ensure_upper_dir(&parent)?;
        match src {
            Location::Upper(_) => self.top.copy_file(from, to),
            Location::Lower(layer, _) => ops::stream_copy(&*self.below[layer], from, &*self.top, to),
        }
    }

    /// Copies a merged subtree into the upper layer. `to` must not exist.
    fn copy_tree_in(&self, w: &Whiteouts, from: &VPath, to: &VPath) -> Result<()> {
        if !self.locate(w, from)?.is_some_and(|loc| loc.is_dir()) {
            return self.copy_file_in(w, from, to).map(drop);
        }
        self.create_dir_in(w, to)?;
        for entry in self.listing_to_copy(w, from)? {
            self.copy_tree_in(w, &entry.path, &to.child(&entry.name))?;
        }
        Ok(())
    }

    fn open_in(&self, w: &Whiteouts, path: &VPath, options: OpenOptions) -> Result<Box<dyn VfsFile>> {
        let location = self.locate(w, path)?;
        if location.as_ref().is_some_and(Location::is_dir) {
            return Err(VfsError::IsADirectory(path.clone()));
        }
        if !options.is_write() {
            return match location {
                Some(Location::Upper(_)) => self.top.open(path, &options),
                Some(Location::Lower(layer, _)) => self.below[layer].open(path, &options),
                None => Err(self.missing(w, path)),
            };
        }
        match location {
            Some(Location::Upper(_)) => self.top.open(path, &options),
            Some(Location::Lower(..)) if options.create_new => Err(VfsError::AlreadyExists(path.clone())),
            Some(Location::Lower(layer, _)) => {
                self.require_distinct(w, path)?;
                if options.truncate {
                    self.ensure_upper_dir(&path.parent().unwrap_or_else(VPath::root))?; // old bytes not needed
                } else {
                    self.copy_into_upper(&*self.below[layer], path, path)?; // copy-up
                }
                self.top.open(path, &OpenOptions { create: true, create_new: false, ..options })
            }
            None if options.create || options.create_new => {
                let parent = self.require_parent_dir(w, path)?;
                self.ensure_upper_dir(&parent)?;
                self.top.open(path, &options)
            }
            None => Err(self.missing(w, path)),
        }
    }

    // --- diffing --------------------------------------------------------------

    fn diff_dir(&self, w: &Whiteouts, dir: &VPath, out: &mut Vec<Change>) -> Result<()> {
        let mut rows: BTreeMap<String, Row> = BTreeMap::new();
        for (name, kind) in self.base_read_dir(w.fold, dir)? {
            rows.entry(name.clone()).or_default().1 = Some((name.clone(), kind));
        }
        for entry in self.read_dir_in(w, dir)? {
            rows.entry(entry.name).or_default().0 = Some(entry.file_type);
        }
        if w.fold {
            // An entry that is gone under one spelling and there under another was renamed in case only.
            let gone: HashMap<String, String> = rows
                .iter()
                .filter(|(_, row)| row.0.is_none())
                .map(|(name, _)| (name.to_lowercase(), name.clone()))
                .collect();
            let new: Vec<String> =
                rows.iter().filter(|(_, row)| row.1.is_none()).map(|(name, _)| name.clone()).collect();
            for name in new {
                if let Some(old) = gone.get(&name.to_lowercase())
                    && let Some(before) = rows.remove(old).and_then(|row| row.1)
                    && let Some(row) = rows.get_mut(&name)
                {
                    row.1 = Some(before);
                }
            }
        }

        for (name, row) in rows {
            let path = dir.child(&name);
            match row {
                (Some(kind), None) => self.push_added(w, &path, kind, out)?,
                (None, Some((_, kind))) => out.push(Change::Removed { path, kind }),
                (Some(FileType::File), Some((old, FileType::File))) if old == name => {
                    if self.in_upper(&path)? && self.differs_from_base(&path)? {
                        out.push(Change::Modified { path });
                    }
                }
                (Some(FileType::Dir), Some((old, FileType::Dir))) if old == name => {
                    // Untouched subtrees are skipped without being read.
                    if self.in_upper(&path)? || w.touches(&path) {
                        self.diff_dir(w, &path, out)?;
                    }
                }
                (Some(now_kind), Some((old, before_kind))) => {
                    out.push(Change::Removed { path: dir.child(&old), kind: before_kind });
                    self.push_added(w, &path, now_kind, out)?;
                }
                (None, None) => unreachable!("name came from one of the two listings"),
            }
        }
        Ok(())
    }

    fn push_added(&self, w: &Whiteouts, path: &VPath, kind: FileType, out: &mut Vec<Change>) -> Result<()> {
        out.push(Change::Added { path: path.clone(), kind });
        if kind == FileType::Dir {
            for entry in self.read_dir_in(w, path)? {
                self.push_added(w, &entry.path, entry.file_type, out)?;
            }
        }
        Ok(())
    }

    fn differs_from_base(&self, path: &VPath) -> Result<bool> {
        let Some((layer, base_meta)) = self.base_lookup(path)? else { return Ok(true) };
        if self.top.metadata(path)?.len != base_meta.len {
            return Ok(true);
        }
        let mut upper = self.top.open(path, &OpenOptions::reading())?;
        let mut lower = self.below[layer].open(path, &OpenOptions::reading())?;
        same_contents(&mut upper, &mut lower).map(|same| !same).map_err(|e| VfsError::from_io(path, e))
    }
}

impl fmt::Debug for OverlayFs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OverlayFs")
            .field("lowers", &self.below.len())
            .field("whiteouts", &sync::read(&self.state).set.len())
            .finish_non_exhaustive()
    }
}

impl FileSystem for OverlayFs {
    fn metadata(&self, path: &VPath) -> Result<Metadata> {
        if let Some(hit) = sync::read(&self.meta_cache).get(path).cloned() {
            return hit.map_err(|missing| missing.error(path));
        }
        // The state lock is held until the cache is filled: see `change`.
        let state = sync::read(&self.state);
        let result = match self.locate(&state, path) {
            // Upper content is writable: never cache it.
            Ok(Some(Location::Upper(meta))) => return Ok(meta),
            Ok(Some(Location::Lower(_, meta))) => Ok(meta.with_read_only(self.top.is_read_only())),
            // Classified with the whiteouts: a deleted lower file is not an ancestor that exists.
            Ok(None) => Err(self.missing(&state, path)),
            Err(e) => Err(e),
        };
        let Some(entry) = Missing::cacheable(&result) else { return result };
        sync::write(&self.meta_cache).insert(path.clone(), entry);
        result
    }

    fn read_dir(&self, path: &VPath) -> Result<Vec<DirEntry>> {
        if let Some(hit) = sync::read(&self.dir_cache).get(path).cloned() {
            return Ok((*hit).clone());
        }
        let state = sync::read(&self.state);
        let entries = self.read_dir_in(&state, path)?;
        sync::write(&self.dir_cache).insert(path.clone(), Arc::new(entries.clone()));
        Ok(entries)
    }

    fn create_dir(&self, path: &VPath) -> Result<()> {
        self.change(|w| self.create_dir_in(w, path))
    }

    fn remove_file(&self, path: &VPath) -> Result<()> {
        self.change(|w| self.remove_file_in(w, path))
    }

    fn remove_dir(&self, path: &VPath) -> Result<()> {
        self.change(|w| self.remove_dir_in(w, path, false))
    }

    fn remove_dir_all(&self, path: &VPath) -> Result<()> {
        self.change(|w| self.remove_dir_in(w, path, true))
    }

    fn rename(&self, from: &VPath, to: &VPath) -> Result<()> {
        self.change(|w| self.rename_in(w, from, to))
    }

    fn copy_file(&self, from: &VPath, to: &VPath) -> Result<u64> {
        self.change(|w| self.copy_file_in(w, from, to))
    }

    fn replace_file(&self, staged: &VPath, target: &VPath) -> Result<()> {
        self.change(|w| {
            // Both in the upper: it knows how to keep the target's attributes.
            if self.in_upper(staged)? && self.in_upper(target)? && self.lower_lookup(w, staged)?.is_none() {
                self.top.replace_file(staged, target)
            } else {
                self.rename_in(w, staged, target)
            }
        })
    }

    fn entry_id(&self, path: &VPath) -> EntryId {
        let w = sync::read(&self.state);
        // Changes to what is in the upper are changes to that layer. The lowers are
        // never written, so two overlays over one lower are two places.
        if matches!(self.in_upper(path), Ok(true)) {
            return self.top.entry_id(path);
        }
        EntryId::new(self, &w.key(path))
    }

    fn refresh(&self) {
        self.change(|_| {
            self.forget_lowers();
            self.top.refresh();
        });
    }

    fn is_same_entry(&self, a: &VPath, b: &VPath) -> bool {
        a == b || (sync::read(&self.state).fold && a.eq_ignore_case(b))
    }

    fn has_hidden_entries(&self, path: &VPath) -> Result<bool> {
        let w = sync::read(&self.state);
        if probe(&*self.top, path)?.is_some_and(|m| m.is_dir()) && self.top.has_hidden_entries(path)? {
            return Ok(true);
        }
        if !w.hides(path) {
            for lower in &self.below {
                if probe(&**lower, path)?.is_some_and(|m| m.is_dir()) && lower.has_hidden_entries(path)? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn open(&self, path: &VPath, options: &OpenOptions) -> Result<Box<dyn VfsFile>> {
        options.validate()?;
        if options.is_write() {
            self.change(|w| self.open_in(w, path, *options))
        } else {
            self.open_in(&sync::read(&self.state), path, *options)
        }
    }

    fn is_read_only(&self) -> bool {
        self.top.is_read_only()
    }
}
