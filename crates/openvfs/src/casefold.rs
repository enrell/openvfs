//! A wrapper that makes any backend ignore case, the way Windows does.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, RwLock};

use crate::error::{Result, VfsError};
use crate::fs::{DirEntry, EntryId, FileSystem, FileType, Metadata, Missing, OpenOptions, VfsFile};
use crate::path::VPath;
use crate::sync;

/// Resolves every path component case-insensitively against the wrapped
/// backend, so `/data/textures/a.dds` reaches a real `/Data/Textures/a.dds`.
///
/// Programs written for Windows (games run through Wine or Proton, the mods
/// made for them) spell the same file in many ways. A case-sensitive host
/// directory finds only the exact spelling; wrapped in `CaseFoldFs` it finds
/// every spelling, as NTFS would.
///
/// * Names are folded with [`str::to_lowercase`], exactly as
///   [`VPath::folded`] does. An exact match wins over a folded one, so a
///   case-sensitive backend that holds both `a` and `A` still reaches each.
/// * Listings keep the backend's real spelling; the entries' paths are the
///   directory as the caller spelled it plus the real name.
/// * Creating (`create_dir`, `open` with `create`, the destination of `rename`
///   and `copy_file`) reuses the spelling of an entry that already exists under
///   the folded name, and the caller's spelling for a new one. A `rename` that
///   only changes the case of a name renames it to the new spelling.
/// * Errors report the path the caller passed, as every backend does.
///
/// Directory listings are cached so lookups cost no system calls once a
/// directory has been seen. Every change made *through the wrapper* drops the
/// cache. Changes made to the backend behind the wrapper's back are not seen
/// until the next change through it, so give each `CaseFoldFs` a backend that
/// only it changes — a read-only layer, or the upper layer of an overlay.
///
/// ```
/// use openvfs::{CaseFoldFs, PhysicalFs, Vfs};
/// # let dir = std::env::temp_dir().join(format!("openvfs-casefold-doc-{}", std::process::id()));
/// # std::fs::create_dir_all(dir.join("Data/Textures")).unwrap();
/// # std::fs::write(dir.join("Data/Textures/Sky.dds"), "pixels").unwrap();
///
/// // A host folder holding `Data/Textures/Sky.dds`.
/// let vfs = Vfs::new(CaseFoldFs::new(PhysicalFs::new(&dir)?));
/// assert_eq!(vfs.read_to_string("/data/TEXTURES/sky.DDS")?, "pixels");
/// vfs.write("/DATA/textures/new.dds", "more")?; // lands in the existing folders
/// assert_eq!(vfs.read_dir("/data/textures")?.len(), 2);
/// # std::fs::remove_dir_all(&dir).unwrap();
/// # Ok::<(), openvfs::VfsError>(())
/// ```
pub struct CaseFoldFs<F> {
    inner: F,
    /// What each directory (by its real path) held when it was last listed.
    dirs: RwLock<HashMap<VPath, Dir>>,
    /// Held for reading while a lookup fills `dirs`, and for writing while a
    /// change runs, so no lookup can cache what it saw before a change after
    /// that change dropped the cache.
    state: RwLock<()>,
}

/// A directory as far as lookups are concerned.
#[derive(Clone)]
enum Dir {
    Listed(Arc<Listing>),
    /// The path is a file.
    File,
    /// Nothing is there.
    Missing,
    /// The backend refused to list it for another reason: let it answer.
    Unknown,
}

/// One directory's entries, indexed by exact and by folded name.
struct Listing {
    entries: Vec<(String, FileType)>,
    exact: HashMap<String, usize>,
    /// Folded name → the first entry with that name.
    folded: HashMap<String, usize>,
}

impl Listing {
    fn new(list: Vec<DirEntry>) -> Self {
        let mut entries: Vec<(String, FileType)> = list.into_iter().map(|e| (e.name, e.file_type)).collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let mut exact = HashMap::with_capacity(entries.len());
        let mut folded = HashMap::with_capacity(entries.len());
        for (i, (name, _)) in entries.iter().enumerate() {
            exact.insert(name.clone(), i);
            folded.entry(name.to_lowercase()).or_insert(i);
        }
        Self { entries, exact, folded }
    }

    /// The entry `name` means: the exact spelling, else the first that folds the same.
    fn find(&self, name: &str) -> Option<&(String, FileType)> {
        let i = match self.exact.get(name) {
            Some(i) => *i,
            None => *self.folded.get(&name.to_lowercase())?,
        };
        self.entries.get(i)
    }

    /// Every entry whose lowercased name is `folded`.
    fn spellings<'a>(&'a self, folded: &'a str) -> impl Iterator<Item = &'a str> {
        // Without twins, the one entry the map knows is all there is.
        let one = self.folded.get(folded).filter(|_| self.folded.len() == self.entries.len());
        let many = if one.is_some() { &[][..] } else { &self.entries[..] };
        let many = many.iter().filter(move |(name, _)| name.to_lowercase() == folded);
        one.map(|i| &self.entries[*i]).into_iter().chain(many).map(|(name, _)| name.as_str())
    }
}

/// Where a path leads.
enum Walk {
    /// It exists; this is its real spelling.
    Found(VPath),
    /// It doesn't. The path is the real spelling of what exists, followed by
    /// the caller's spelling of the rest.
    Missing(VPath, Missing),
    /// A directory on the way couldn't be listed; ask the backend about this path.
    Ask(VPath),
}

impl Walk {
    /// The path to hand the backend: the real one, or the best guess.
    fn into_path(self) -> VPath {
        match self {
            Self::Found(p) | Self::Missing(p, _) | Self::Ask(p) => p,
        }
    }
}

/// `base` followed by `rest`, unchanged.
fn append(base: VPath, rest: &[&str]) -> VPath {
    rest.iter().fold(base, |p, c| p.child(c))
}

/// Re-expresses an error about the backend's `real` path as one about the caller's `asked`.
fn back(err: VfsError, real: &VPath, asked: &VPath) -> VfsError {
    err.map_paths(|p| if p == *real { asked.clone() } else { p })
}

/// [`back`] for the two paths of a `rename` or `copy_file`.
fn back2(err: VfsError, (real_from, from): (&VPath, &VPath), (real_to, to): (&VPath, &VPath)) -> VfsError {
    err.map_paths(|p| {
        if p == *real_to {
            to.clone()
        } else if p == *real_from {
            from.clone()
        } else {
            p
        }
    })
}

impl<F: FileSystem> CaseFoldFs<F> {
    /// Wraps `inner`.
    pub fn new(inner: F) -> Self {
        Self { inner, dirs: RwLock::new(HashMap::new()), state: RwLock::new(()) }
    }

    /// The wrapped backend.
    pub fn inner(&self) -> &F {
        &self.inner
    }

    /// Unwraps the backend.
    pub fn into_inner(self) -> F {
        self.inner
    }

    /// The real spelling of `path` in the backend, if it exists.
    ///
    /// ```
    /// use std::sync::Arc;
    /// use openvfs::{CaseFoldFs, MemoryFs, VPath, Vfs};
    ///
    /// let inner = Arc::new(MemoryFs::new());
    /// Vfs::from_arc(inner.clone()).create_dir("/Meshes")?;
    /// let fs = CaseFoldFs::new(inner);
    /// assert_eq!(fs.resolve(&VPath::new("/MESHES")?), Some(VPath::new("/Meshes")?));
    /// assert_eq!(fs.resolve(&VPath::new("/missing")?), None);
    /// # Ok::<(), openvfs::VfsError>(())
    /// ```
    pub fn resolve(&self, path: &VPath) -> Option<VPath> {
        let _lookup = sync::read(&self.state);
        match self.walk(path) {
            Walk::Found(real) => Some(real),
            Walk::Ask(real) => self.inner.exists(&real).then_some(real),
            Walk::Missing(..) => None,
        }
    }

    /// `true` if the backend holds `path` more than once, in spellings that differ only in case.
    pub(crate) fn is_ambiguous(&self, path: &VPath) -> bool {
        let _lookup = sync::read(&self.state);
        let mut spellings = vec![VPath::root()];
        for part in path.components() {
            let part = part.to_lowercase();
            spellings = spellings
                .iter()
                .filter_map(|dir| match self.listing(dir) {
                    Dir::Listed(listing) => Some((dir, listing)),
                    _ => None,
                })
                .flat_map(|(dir, listing)| listing.spellings(&part).map(|name| dir.child(name)).collect::<Vec<_>>())
                .collect();
        }
        spellings.len() > 1
    }

    /// Drops every cached listing, e.g. after changing the backend directly.
    pub fn forget(&self) {
        let _change = sync::write(&self.state);
        sync::write(&self.dirs).clear();
    }

    /// The listing of the directory whose real path is `dir`, from the cache when possible.
    fn listing(&self, dir: &VPath) -> Dir {
        if let Some(hit) = sync::read(&self.dirs).get(dir) {
            return hit.clone();
        }
        let found = match self.inner.read_dir(dir) {
            Ok(entries) => Dir::Listed(Arc::new(Listing::new(entries))),
            Err(VfsError::NotFound(_)) => Dir::Missing,
            Err(VfsError::NotADirectory(_)) => Dir::File,
            Err(_) => return Dir::Unknown, // not cached: it may well work next time
        };
        sync::write(&self.dirs).insert(dir.clone(), found.clone());
        found
    }

    /// Resolves `path` one component at a time. The caller holds `state`.
    fn walk(&self, path: &VPath) -> Walk {
        let parts: Vec<&str> = path.components().collect();
        let mut real = VPath::root();
        for (i, part) in parts.iter().enumerate() {
            let rest = &parts[i + 1..];
            match self.listing(&real) {
                Dir::Listed(listing) => match listing.find(part) {
                    Some((name, kind)) => {
                        real = real.child(name);
                        if *kind == FileType::File && !rest.is_empty() {
                            return Walk::Missing(append(real, rest), Missing::NotADirectory);
                        }
                    }
                    None => return Walk::Missing(append(real.child(part), rest), Missing::NotFound),
                },
                Dir::File => return Walk::Missing(append(real, &parts[i..]), Missing::NotADirectory),
                Dir::Missing => return Walk::Missing(append(real, &parts[i..]), Missing::NotFound),
                Dir::Unknown => return Walk::Ask(append(real, &parts[i..])),
            }
        }
        Walk::Found(real)
    }

    /// [`Self::walk`] for a read: holds `state` for reading.
    fn lookup(&self, path: &VPath) -> Walk {
        let _lookup = sync::read(&self.state);
        self.walk(path)
    }

    /// Runs a change under the state lock and drops the cache before releasing it.
    fn change<T>(&self, f: impl FnOnce() -> T) -> T {
        let _change = sync::write(&self.state);
        let out = f();
        sync::write(&self.dirs).clear();
        out
    }

    /// The destination of a rename: the existing entry's spelling, unless that
    /// entry is the source itself — then the caller is changing its case.
    fn rename_target(&self, real_from: &VPath, to: &VPath) -> VPath {
        match self.walk(to) {
            Walk::Found(real_to) if real_to == *real_from && real_to.as_str() != to.as_str() => {
                let parent = real_to.parent().unwrap_or_else(VPath::root);
                match to.file_name() {
                    Some(name) => parent.child(name),
                    None => real_to,
                }
            }
            other => other.into_path(),
        }
    }
}

impl<F> fmt::Debug for CaseFoldFs<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CaseFoldFs").field("cached_dirs", &sync::read(&self.dirs).len()).finish_non_exhaustive()
    }
}

impl<F: FileSystem> FileSystem for CaseFoldFs<F> {
    fn metadata(&self, path: &VPath) -> Result<Metadata> {
        match self.lookup(path) {
            Walk::Found(real) | Walk::Ask(real) => self.inner.metadata(&real).map_err(|e| back(e, &real, path)),
            Walk::Missing(_, missing) => Err(missing.error(path)),
        }
    }

    fn read_dir(&self, path: &VPath) -> Result<Vec<DirEntry>> {
        let real = {
            let _lookup = sync::read(&self.state);
            match self.walk(path) {
                Walk::Found(real) => {
                    if let Dir::Listed(listing) = self.listing(&real) {
                        return Ok(listing
                            .entries
                            .iter()
                            .map(|(name, kind)| DirEntry {
                                name: name.clone(),
                                path: path.child(name),
                                file_type: *kind,
                            })
                            .collect());
                    }
                    real
                }
                Walk::Ask(real) => real,
                Walk::Missing(_, missing) => return Err(missing.error(path)),
            }
        };
        let entries = self.inner.read_dir(&real).map_err(|e| back(e, &real, path))?;
        Ok(entries.into_iter().map(|e| DirEntry { path: path.child(&e.name), ..e }).collect())
    }

    fn create_dir(&self, path: &VPath) -> Result<()> {
        self.change(|| {
            let real = self.walk(path).into_path();
            self.inner.create_dir(&real).map_err(|e| back(e, &real, path))
        })
    }

    fn remove_file(&self, path: &VPath) -> Result<()> {
        self.change(|| {
            let real = self.walk(path).into_path();
            self.inner.remove_file(&real).map_err(|e| back(e, &real, path))
        })
    }

    fn remove_dir(&self, path: &VPath) -> Result<()> {
        self.change(|| {
            let real = self.walk(path).into_path();
            self.inner.remove_dir(&real).map_err(|e| back(e, &real, path))
        })
    }

    fn remove_dir_all(&self, path: &VPath) -> Result<()> {
        self.change(|| {
            let real = self.walk(path).into_path();
            self.inner.remove_dir_all(&real).map_err(|e| back(e, &real, path))
        })
    }

    fn rename(&self, from: &VPath, to: &VPath) -> Result<()> {
        self.change(|| {
            let real_from = self.walk(from).into_path();
            let real_to = self.rename_target(&real_from, to);
            self.inner.rename(&real_from, &real_to).map_err(|e| back2(e, (&real_from, from), (&real_to, to)))
        })
    }

    fn copy_file(&self, from: &VPath, to: &VPath) -> Result<u64> {
        self.change(|| {
            let real_from = self.walk(from).into_path();
            let real_to = self.walk(to).into_path();
            self.inner.copy_file(&real_from, &real_to).map_err(|e| back2(e, (&real_from, from), (&real_to, to)))
        })
    }

    fn replace_file(&self, staged: &VPath, target: &VPath) -> Result<()> {
        self.change(|| {
            let real_staged = self.walk(staged).into_path();
            let real_target = self.walk(target).into_path();
            self.inner
                .replace_file(&real_staged, &real_target)
                .map_err(|e| back2(e, (&real_staged, staged), (&real_target, target)))
        })
    }

    fn has_hidden_entries(&self, path: &VPath) -> Result<bool> {
        match self.lookup(path) {
            Walk::Found(real) | Walk::Ask(real) => {
                self.inner.has_hidden_entries(&real).map_err(|e| back(e, &real, path))
            }
            Walk::Missing(_, missing) => Err(missing.error(path)),
        }
    }

    fn host_location(&self, path: &VPath) -> Option<std::path::PathBuf> {
        self.inner.host_location(&self.lookup(path).into_path())
    }

    fn entry_id(&self, path: &VPath) -> EntryId {
        self.inner.entry_id(&self.lookup(path).into_path())
    }

    fn refresh(&self) {
        let _change = sync::write(&self.state);
        self.inner.refresh();
        sync::write(&self.dirs).clear();
    }

    fn is_same_entry(&self, a: &VPath, b: &VPath) -> bool {
        self.inner.is_same_entry(&self.lookup(a).into_path(), &self.lookup(b).into_path())
    }

    fn open(&self, path: &VPath, options: &OpenOptions) -> Result<Box<dyn VfsFile>> {
        options.validate()?;
        if options.create || options.create_new {
            return self.change(|| {
                let real = self.walk(path).into_path();
                self.inner.open(&real, options).map_err(|e| back(e, &real, path))
            });
        }
        match self.lookup(path) {
            Walk::Found(real) | Walk::Ask(real) => self.inner.open(&real, options).map_err(|e| back(e, &real, path)),
            Walk::Missing(_, missing) => Err(missing.error(path)),
        }
    }

    fn is_read_only(&self) -> bool {
        self.inner.is_read_only()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MemoryFs, OverlayFs, Vfs};

    fn p(s: &str) -> VPath {
        VPath::new(s).unwrap()
    }

    /// A case-sensitive backend holding `/Data/Textures/Sky.dds` and `/Data/readme.txt`.
    fn game() -> Vfs {
        let v = Vfs::memory();
        v.create_dir_all("/Data/Textures").unwrap();
        v.write("/Data/Textures/Sky.dds", "sky").unwrap();
        v.write("/Data/readme.txt", "hi").unwrap();
        v
    }

    fn folded(v: &Vfs) -> Vfs {
        Vfs::new(CaseFoldFs::new(Arc::clone(v.backend())))
    }

    #[test]
    fn every_spelling_reaches_the_file() {
        let v = folded(&game());
        for spelling in ["/Data/Textures/Sky.dds", "/data/textures/sky.dds", "/DATA/TEXTURES/SKY.DDS"] {
            assert_eq!(v.read_to_string(spelling).unwrap(), "sky", "{spelling}");
            assert!(v.metadata(spelling).unwrap().is_file());
        }
        assert!(v.is_dir("/data/TEXTURES"));
    }

    #[test]
    fn listings_keep_the_real_names_under_the_asked_directory() {
        let v = folded(&game());
        let entries = v.read_dir("/data/textures").unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "Sky.dds");
        assert_eq!(entries[0].path, p("/data/textures/Sky.dds"));
    }

    #[test]
    fn misses_report_the_asked_path_and_kind() {
        let v = folded(&game());
        assert!(matches!(v.metadata("/data/nope"), Err(VfsError::NotFound(q)) if q == p("/data/nope")));
        assert!(
            matches!(v.metadata("/DATA/README.TXT/x"), Err(VfsError::NotADirectory(q)) if q == p("/DATA/README.TXT/x"))
        );
        assert!(matches!(v.read("/missing/deep"), Err(VfsError::NotFound(q)) if q == p("/missing/deep")));
    }

    #[test]
    fn creating_reuses_existing_folders_and_keeps_new_names() {
        let v = folded(&game());
        v.write("/DATA/textures/New.dds", "n").unwrap();
        v.create_dir("/data/MESHES").unwrap();
        let names: Vec<String> = v.read_dir("/Data").unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(names, ["MESHES", "Textures", "readme.txt"]);
        let tex: Vec<String> = v.read_dir("/Data/Textures").unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(tex, ["New.dds", "Sky.dds"]);
        // An existing name, another spelling: it already exists.
        assert!(matches!(v.create_dir("/data/textures"), Err(VfsError::AlreadyExists(q)) if q == p("/data/textures")));
        assert!(matches!(
            v.open("/data/textures/sky.DDS", OpenOptions::new().write(true).create_new(true)),
            Err(VfsError::AlreadyExists(_))
        ));
    }

    #[test]
    fn writing_another_spelling_writes_the_same_file() {
        let v = folded(&game());
        v.write("/data/textures/SKY.dds", "night").unwrap();
        assert_eq!(v.read_to_string("/Data/Textures/Sky.dds").unwrap(), "night");
        assert_eq!(v.read_dir("/Data/Textures").unwrap().len(), 1);
    }

    #[test]
    fn rename_changes_case_and_replaces_by_folded_name() {
        let v = folded(&game());
        v.rename("/data/README.txt", "/Data/ReadMe.TXT").unwrap();
        let names: Vec<String> = v.read_dir("/Data").unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(names, ["ReadMe.TXT", "Textures"]);
        v.write("/Data/other.txt", "other").unwrap();
        v.rename("/data/OTHER.txt", "/data/readme.txt").unwrap(); // replaces ReadMe.TXT
        let names: Vec<String> = v.read_dir("/Data").unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(names, ["ReadMe.TXT", "Textures"]);
        assert_eq!(v.read_to_string("/data/readme.txt").unwrap(), "other");
        v.rename("/data/readme.txt", "/data/readme.txt").unwrap(); // onto itself: nothing happens
        assert_eq!(v.read_to_string("/DATA/README.TXT").unwrap(), "other");
    }

    #[test]
    fn an_exact_name_wins_over_a_folded_one() {
        let inner = Vfs::memory();
        inner.write("/a", "lower").unwrap();
        inner.write("/A", "upper").unwrap();
        let v = folded(&inner);
        assert_eq!(v.read_to_string("/a").unwrap(), "lower");
        assert_eq!(v.read_to_string("/A").unwrap(), "upper");
        assert_eq!(v.read_dir("/").unwrap().len(), 2);
    }

    #[test]
    fn removals_and_errors_name_the_asked_path() {
        let v = folded(&game());
        v.remove_file("/DATA/README.TXT").unwrap();
        assert!(!v.exists("/Data/readme.txt"));
        assert!(matches!(v.remove_dir("/data"), Err(VfsError::DirectoryNotEmpty(q)) if q == p("/data")));
        v.remove_dir_all("/data/textures").unwrap();
        assert_eq!(v.read_dir("/Data").unwrap().len(), 0);
        assert!(matches!(v.rename("/data/x", "/data/y"), Err(VfsError::NotFound(q)) if q == p("/data/x")));
    }

    #[test]
    fn layers_that_spell_folders_differently_merge() {
        let high = Vfs::memory();
        high.create_dir_all("/Data/textures").unwrap();
        high.write("/Data/textures/a.dds", "a").unwrap();
        let low = Vfs::memory();
        low.create_dir_all("/Data/Textures").unwrap();
        low.write("/Data/Textures/b.dds", "b").unwrap();
        let overlay = OverlayFs::with_layers(
            Arc::new(CaseFoldFs::new(MemoryFs::new())),
            vec![
                Arc::new(CaseFoldFs::new(Arc::clone(high.backend()))),
                Arc::new(CaseFoldFs::new(Arc::clone(low.backend()))),
            ],
        )
        .case_insensitive(true);
        let v = Vfs::new(overlay);
        assert_eq!(v.read_to_string("/Data/TEXTURES/a.dds").unwrap(), "a");
        assert_eq!(v.read_to_string("/data/textures/b.dds").unwrap(), "b");
        let mut names: Vec<String> = v.read_dir("/Data/Textures").unwrap().into_iter().map(|e| e.name).collect();
        names.sort();
        assert_eq!(names, ["a.dds", "b.dds"]);
    }

    #[test]
    fn changes_drop_the_cache() {
        let v = folded(&game());
        assert!(!v.exists("/data/new"));
        v.write("/Data/New", "x").unwrap();
        assert!(v.exists("/data/new"));
        v.remove_file("/DATA/NEW").unwrap();
        assert!(!v.exists("/data/new"));
    }
}
