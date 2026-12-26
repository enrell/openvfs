//! The per-process redirect map.
//!
//! [`Routes`] decides where a path under the virtual root really lives. It is
//! a standalone folded-path map rather than a reuse of `open-vfs`'s
//! `OverlayFs`: hook detours need to translate *absolute host paths* into
//! other *host paths* with the fewest possible syscalls and allocations on the
//! hot path, while `OverlayFs`/`PhysicalFs` resolve virtual `VPath`s
//! component-by-component through the `FileSystem` trait. The semantics are
//! deliberately the same, though — merged view, layer priority, overwrite
//! capture, whiteouts — so the observable behavior matches the library model.
//!
//! All file-system probing here uses `std::fs`, which is safe to call from
//! inside a detour **only** while the recursion guard
//! ([`crate::guard`]) is held: the guard makes the detours pass everything
//! straight through to the real OS functions.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::sys;

/// Marker suffix for whiteouts inside the overwrite layer. A zero-byte file
/// named `<name>.ovh-deleted` inside `overwrite/<dir>/` hides the
/// corresponding `<name>`, with everything below it, from all lower layers.
pub const WHITEOUT_SUFFIX: &str = ".ovh-deleted";

/// A single mod layer: a directory projected at the virtual root.
#[derive(Debug)]
pub struct Layer {
    /// Name used in log output.
    pub name: String,
    /// Layer root directory.
    pub dir: PathBuf,
}

/// The resolved redirect table for this process.
///
/// Priority order (highest first): **overwrite**, `layers[0]` … `layers[n]`,
/// then the physical contents of `virtual_root` (the base game files).
#[derive(Debug)]
pub struct Routes {
    /// The physical base directory behind the virtual root (lowest priority).
    root: PathBuf,
    /// Folded components of every spelling of the root, used for prefix
    /// matching (`["c:", "game", "data"]`): as configured, and resolved. They
    /// differ when the configured path goes through a junction, and a program
    /// may use either.
    root_spellings: Vec<Vec<String>>,
    /// Directory that receives captured writes (highest priority).
    overwrite: PathBuf,
    /// Mod layers, `layers[0]` highest priority.
    layers: Vec<Layer>,
    /// The layer directories as configured, to recognise them by either name.
    configured_layers: Vec<PathBuf>,
}

/// Lowercases a path string with Unicode-aware case folding.
///
/// Windows compares file names case-insensitively per its own folding table;
/// `char::to_lowercase` approximates it. For ASCII names the result is
/// identical. Documented limitation: exotic characters whose Windows fold
/// differs from Unicode lowercase can alias incorrectly.
pub fn fold(s: &str) -> String {
    s.chars().flat_map(char::to_lowercase).collect()
}

/// Converts a Win32 path to an absolute form with `\` separators, naming what
/// the OS would open: `GetFullPathNameW` applies the current directory and
/// drive (`a`, `\a`, `C:a`), `/`, `.` and `..`, and the dots and spaces that
/// Windows ignores at the end of a name. Extended and device prefixes
/// (`\\?\`, `\\.\`, `\\?\UNC\`) are dropped, and 8.3 short names are replaced by
/// the long ones. `None` for devices (`NUL`, `\\.\pipe\x`) and empty paths.
///
/// Links are not resolved. The disk is only read for a name with a `~`.
pub fn normalize(raw: &str) -> Option<String> {
    if ["conin$", "conout$"].iter().any(|console| raw.eq_ignore_ascii_case(console)) {
        return None;
    }
    // Only this exact prefix turns the OS's own normalization off.
    let full = if raw.starts_with(r"\\?\") { raw.to_owned() } else { sys::full_path(raw)? };
    let s = match full.strip_prefix(r"\\?\").or_else(|| full.strip_prefix(r"\\.\")) {
        Some(rest) if rest.get(..4).is_some_and(|p| p.eq_ignore_ascii_case(r"UNC\")) => format!(r"\\{}", &rest[4..]),
        Some(rest) => rest.to_owned(),
        None => full,
    };
    let s = s.replace('/', "\\");
    let bytes = s.as_bytes();
    let on_drive = bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1..3] == *b":\\";
    if !on_drive && !s.starts_with(r"\\") {
        return None;
    }

    // Split into head ("C:" or "\\server\share") + components.
    let (head, rest) = if let Some(stripped) = s.strip_prefix("\\\\") {
        // UNC: \\server\share\rest — the share name is part of the root.
        let mut it = stripped.splitn(3, '\\');
        let server = it.next()?;
        let share = it.next().unwrap_or("");
        if server.is_empty() || share.is_empty() {
            return None;
        }
        (format!("\\\\{server}\\{share}"), it.next().unwrap_or("").to_owned())
    } else {
        // Drive-absolute: "C:\rest" -> head "C:".
        (s[..2].to_owned(), s[3..].to_string())
    };

    let mut comps: Vec<&str> = Vec::new();
    for comp in rest.split('\\') {
        match comp {
            "" | "." => {}
            ".." => {
                comps.pop(); // cannot climb above root: root has no components
            }
            c => comps.push(c),
        }
    }

    let mut out = head;
    if comps.is_empty() {
        out.push('\\'); // bare root: "C:\" / "\\srv\share\"
    } else {
        out.push('\\');
        out.push_str(&comps.join("\\"));
    }
    Some(expand_short_names(out))
}

/// Replaces 8.3 short names (`LONGNA~1`) in a normalized path by the long ones.
/// What does not exist on disk stays as it is.
fn expand_short_names(path: String) -> String {
    let names: Vec<&str> = path.split('\\').collect();
    let Some(last) = names.iter().rposition(|name| name.contains('~')) else { return path };
    // The end of the path may exist only in the view, so try shorter ones too.
    for end in (2..=last + 1).rev().filter(|&end| names[end - 1].contains('~')) {
        let Some(long) = sys::long_path(Path::new(&names[..end].join("\\"))) else { continue };
        let long: Vec<&str> = long.split('\\').collect();
        if long.len() == end {
            let expanded = names.iter().enumerate().map(|(i, name)| match long.get(i) {
                Some(long) if name.contains('~') => *long,
                _ => *name,
            });
            return expanded.collect::<Vec<_>>().join("\\");
        }
    }
    path
}

/// Normalizes and case-folds `raw`.
#[allow(dead_code)] // used by unit tests / future diagnostics
pub fn normalize_folded(raw: &str) -> Option<String> {
    normalize(raw).map(|s| fold(&s))
}

/// The part of the host path `raw` below `base`, compared ignoring case.
fn rel_below(base: &Path, raw: &str) -> Option<String> {
    let (norm, base) = (normalize(raw)?, normalize(&base.to_string_lossy())?);
    let comps: Vec<&str> = components_of(&norm).collect();
    let prefix: Vec<&str> = components_of(&base).collect();
    if comps.len() < prefix.len() || comps.iter().zip(&prefix).any(|(a, b)| fold(a) != fold(b)) {
        return None;
    }
    Some(comps[prefix.len()..].join("\\"))
}

/// Splits a folded normalized path string into path components.
fn components_of(rel: &str) -> impl Iterator<Item = &str> {
    rel.split('\\').filter(|c| !c.is_empty())
}

/// Joins a folded relative path (`a\b\c`) below `base`.
fn join_rel(base: &Path, rel: &str) -> PathBuf {
    let mut p = base.to_path_buf();
    for c in components_of(rel) {
        p.push(c);
    }
    p
}

impl Routes {
    /// Builds the map from a loaded [`Config`].
    ///
    /// `virtual_root` and `overwrite` must be existing directories; missing or
    /// disabled layers are dropped silently (a layer dir that appears later
    /// simply resolves nothing).
    pub fn new(cfg: &Config) -> Result<Self, String> {
        let configured = cfg.virtual_root.to_str().ok_or_else(|| "virtual_root is not valid UTF-16".to_string())?;
        let root = std::fs::canonicalize(&cfg.virtual_root)
            .map_err(|e| format!("virtual_root {}: {e}", cfg.virtual_root.display()))?;
        if !root.is_dir() {
            return Err(format!("virtual_root {} is not a directory", cfg.virtual_root.display()));
        }
        let root_norm = normalize(&root.to_string_lossy()).ok_or("cannot normalize virtual_root")?;
        let overwrite =
            std::fs::canonicalize(&cfg.overwrite).map_err(|e| format!("overwrite {}: {e}", cfg.overwrite.display()))?;
        if !overwrite.is_dir() {
            return Err(format!("overwrite {} is not a directory", cfg.overwrite.display()));
        }
        let mut root_spellings = Vec::new();
        for spelling in [normalize(configured), Some(root_norm)].into_iter().flatten() {
            let comps: Vec<String> = components_of(&spelling).map(fold).collect();
            if !root_spellings.contains(&comps) {
                root_spellings.push(comps);
            }
        }
        let mut layers = Vec::new();
        let mut configured_layers = Vec::new();
        for l in &cfg.layers {
            if !l.enabled {
                continue;
            }
            let dir = std::fs::canonicalize(&l.dir).unwrap_or_else(|_| l.dir.clone());
            layers.push(Layer { name: l.name.clone(), dir });
            configured_layers.push(l.dir.clone());
        }
        Ok(Self { root, root_spellings, overwrite, layers, configured_layers })
    }

    /// The normalized virtual root (with trailing `\`).
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// If `raw` names a path under the virtual root, returns the relative
    /// path below it (`"a\\B.txt"`; `""` for the root itself) in the
    /// *original* casing, so captured files keep the name the app used.
    /// Prefix matching is case-folded per component.
    pub fn rel_under_root(&self, raw: &str) -> Option<String> {
        let norm = normalize(raw)?;
        let comps: Vec<&str> = norm.split('\\').filter(|c| !c.is_empty()).collect();
        // The drive component "C:" / UNC head is component 0.
        let root = self.root_spellings.iter().find(|root| {
            comps.len() >= root.len() && comps.iter().zip(*root).all(|(have, want)| fold(have) == *want)
        })?;
        Some(comps[root.len()..].join("\\"))
    }

    /// [`Routes::rel_under_root`] for what a search is given: the last component
    /// is a pattern, where a trailing dot counts (`*.`).
    pub fn rel_of_pattern(&self, raw: &str) -> Option<String> {
        let (dir, pattern) = raw.split_at(raw.rfind(['\\', '/', ':']).map_or(0, |i| i + 1));
        if !pattern.contains(['*', '?', '<', '>', '"']) {
            return self.rel_under_root(raw);
        }
        let dir = self.rel_under_root(if dir.is_empty() { "." } else { dir })?;
        Some(if dir.is_empty() { pattern.to_owned() } else { format!("{dir}\\{pattern}") })
    }

    /// Like [`Routes::rel_under_root`], for a path inside the overwrite
    /// directory (e.g. what a captured handle reports about itself).
    pub fn rel_in_overwrite(&self, raw: &str) -> Option<String> {
        rel_below(&self.overwrite, raw)
    }

    /// `true` if the host path `raw` is in a layer or in the base directory,
    /// which the view never changes.
    pub fn is_protected(&self, raw: &str) -> bool {
        self.rel_in_overwrite(raw).is_none()
            && (self.rel_under_root(raw).is_some()
                || self
                    .layers
                    .iter()
                    .map(|l| &l.dir)
                    .chain(&self.configured_layers)
                    .any(|d| rel_below(d, raw).is_some()))
    }

    /// The physical overwrite path for a folded relative path.
    pub fn overwrite_path(&self, rel: &str) -> PathBuf {
        join_rel(&self.overwrite, rel)
    }

    /// The physical base (real `virtual_root`) path for a relative path.
    pub fn base_path(&self, rel: &str) -> PathBuf {
        join_rel(&self.root, rel)
    }

    /// The whiteout marker path for a relative path inside the overwrite dir.
    fn marker_path(&self, rel: &str) -> PathBuf {
        let mut p = self.overwrite.to_path_buf();
        let mut comps = components_of(rel).peekable();
        while let Some(c) = comps.next() {
            if comps.peek().is_none() {
                p.push(format!("{c}{WHITEOUT_SUFFIX}"));
            } else {
                p.push(c);
            }
        }
        p
    }

    /// `true` if `rel` (or an ancestor of it) is whited out.
    pub fn is_deleted(&self, rel: &str) -> bool {
        let mut probe = String::new();
        for c in components_of(rel) {
            if !probe.is_empty() {
                probe.push('\\');
            }
            probe.push_str(c);
            if self.marker_path(&probe).exists() {
                return true;
            }
        }
        false
    }

    /// Writes a whiteout marker for `rel` into the overwrite layer.
    pub fn mark_deleted(&self, rel: &str) -> std::io::Result<()> {
        let marker = self.marker_path(rel);
        if let Some(parent) = marker.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Empty file; existence is the whole signal.
        std::fs::File::create(&marker).map(|_| ())
    }

    /// Called when `rel` exists in the overwrite layer again: removes its
    /// whiteout marker, if there is one. The marker of a lower *folder* stays.
    /// The new entry wins over it anyway, and what the old folder held was
    /// deleted with it and must not come back.
    pub fn clear_deleted(&self, rel: &str) {
        if !self.lowers(rel).any(|p| p.is_dir()) {
            let _ = std::fs::remove_file(self.marker_path(rel));
        }
    }

    /// The paths that would provide `rel` below the overwrite dir, best first.
    fn lowers(&self, rel: &str) -> impl Iterator<Item = PathBuf> {
        self.layers.iter().map(move |l| join_rel(&l.dir, rel)).chain(std::iter::once(self.base_path(rel)))
    }

    /// `true` if a layer below the overwrite dir provides `rel`, and no whiteout
    /// hides it yet.
    pub fn lower_provides(&self, rel: &str) -> bool {
        self.lowers(rel).any(|p| p.exists()) && !self.is_deleted(rel)
    }

    /// Resolves `rel` for a read: highest-priority provider, honoring
    /// whiteouts. Returns `None` if nothing (still) provides it.
    pub fn resolve_read(&self, rel: &str) -> Option<PathBuf> {
        if rel.is_empty() {
            return Some(self.root.clone());
        }
        let ov = self.overwrite_path(rel);
        if ov.exists() {
            return Some(ov);
        }
        if self.is_deleted(rel) {
            return None;
        }
        self.lowers(rel).find(|p| p.exists())
    }

    /// `true` if `path` lives inside the overwrite directory.
    pub fn is_in_overwrite(&self, path: &Path) -> bool {
        path.starts_with(&self.overwrite)
    }

    /// `true` if `rel` is a directory in the merged view.
    pub fn is_dir(&self, rel: &str) -> bool {
        self.resolve_read(rel).is_some_and(|p| p.is_dir())
    }

    /// `true` if `rel` exists in the merged view.
    pub fn exists(&self, rel: &str) -> bool {
        self.resolve_read(rel).is_some()
    }

    /// Which source currently provides `rel`, if any.
    #[allow(dead_code)] // diagnostic helper for logging/debugging
    pub fn provider(&self, rel: &str) -> Option<Provider<'_>> {
        if rel.is_empty() {
            return Some(Provider::Base);
        }
        if self.overwrite_path(rel).exists() {
            return Some(Provider::Overwrite);
        }
        if self.is_deleted(rel) {
            return None;
        }
        for (i, layer) in self.layers.iter().enumerate() {
            if join_rel(&layer.dir, rel).exists() {
                return Some(Provider::Layer(i, &layer.name));
            }
        }
        self.base_path(rel).exists().then_some(Provider::Base)
    }

    /// Merged listing of the virtual directory `rel_dir`.
    ///
    /// Returns `(visible entries, dir_exists)` where each entry is the
    /// file name as the winning layer reports it plus the real host path to
    /// query attributes from. Whiteout markers are hidden; a real overwrite
    /// file always beats a stale marker with the same name.
    pub fn enumerate(&self, rel_dir: &str) -> (Vec<MergedEntry>, bool) {
        // folded name -> (display name, real path, is_dir, from_overwrite)
        let mut merged: BTreeMap<String, (String, PathBuf, bool, bool)> = BTreeMap::new();
        let mut dir_exists = false;

        // Sources in ascending priority: base, layers (lowest first), overwrite.
        let base_dir = join_rel(&self.root, rel_dir);
        scan_dir(&base_dir, false, &mut merged, &mut dir_exists, &mut |_| {});
        for layer in self.layers.iter().rev() {
            let dir = join_rel(&layer.dir, rel_dir);
            scan_dir(&dir, false, &mut merged, &mut dir_exists, &mut |_| {});
        }
        let ov_dir = join_rel(&self.overwrite, rel_dir);
        let mut hidden: BTreeSet<String> = BTreeSet::new();
        scan_dir(&ov_dir, true, &mut merged, &mut dir_exists, &mut |folded_name| {
            hidden.insert(folded_name);
        });

        // Apply whiteouts: a marker hides everything except a real overwrite
        // entry of the same name (which means the file was recreated).
        merged.retain(|folded, v| !(hidden.contains(folded) && !v.3));
        // A whiteout of the directory itself, or of one above it, hides what the
        // lower sources have in it. One created since then is in the overwrite.
        if self.is_deleted(rel_dir) {
            dir_exists = ov_dir.is_dir();
            merged.retain(|_, v| v.3);
        }

        let entries = merged.into_values().map(|(name, real, is_dir, _)| MergedEntry { name, real, is_dir }).collect();
        (entries, dir_exists || self.is_dir(rel_dir) || rel_dir.is_empty())
    }

    /// Ensures the overwrite parent directory chain for `rel` exists.
    pub fn ensure_overwrite_parents(&self, rel: &str) -> std::io::Result<()> {
        if let Some(parent) = self.overwrite_path(rel).parent() {
            std::fs::create_dir_all(parent)?;
        }
        Ok(())
    }
}

/// Which source provides a path — for logging and mutation decisions.
#[derive(Debug)]
#[allow(dead_code)] // see `provider()`
pub enum Provider<'a> {
    /// The overwrite layer.
    Overwrite,
    /// Mod layer at index `usize`.
    Layer(usize, &'a str),
    /// The physical base directory.
    Base,
}

/// One entry in a merged directory listing.
#[derive(Debug, Clone)]
pub struct MergedEntry {
    /// Displayed file name (case as stored by the winning layer).
    pub name: String,
    /// Real host path that provides this entry (for attribute queries).
    pub real: PathBuf,
    /// Whether the entry is a directory.
    pub is_dir: bool,
}

/// Scans `dir` and inserts entries into `merged` under folded names.
///
/// `from_overwrite` marks entries (and `.ovh-deleted` markers are diverted
/// into `on_marker` instead of `merged`).
fn scan_dir(
    dir: &Path,
    from_overwrite: bool,
    merged: &mut BTreeMap<String, (String, PathBuf, bool, bool)>,
    dir_exists: &mut bool,
    on_marker: &mut dyn FnMut(String),
) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    *dir_exists = true;
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(hidden_name) = name.strip_suffix(WHITEOUT_SUFFIX) {
            if from_overwrite {
                on_marker(fold(hidden_name));
            }
            continue; // marker namespace is invisible everywhere
        }
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        merged.insert(fold(&name), (name, entry.path(), is_dir, from_overwrite));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;

    #[test]
    fn a_root_reached_through_a_junction_is_known_by_both_names() {
        let dir = tempfile::tempdir().unwrap();
        let (real, link) = (dir.path().join("real"), dir.path().join("link"));
        std::fs::create_dir_all(real.join("game")).unwrap();
        std::fs::create_dir(real.join("mod")).unwrap();
        let made = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&link).arg(&real).output();
        assert!(made.is_ok_and(|o| o.status.success()), "mklink /J failed");

        let routes = Routes::new(&Config {
            virtual_root: link.join("game"),
            overwrite: real.clone(),
            layers: vec![config::Layer { name: "m".into(), dir: link.join("mod"), enabled: true }],
        })
        .unwrap();

        for game in [link.join("game"), real.join("game").canonicalize().unwrap()] {
            let file = game.join("Data.txt");
            assert_eq!(routes.rel_under_root(file.to_str().unwrap()).as_deref(), Some("Data.txt"), "{file:?}");
        }
        assert!(routes.is_protected(link.join("mod").join("x").to_str().unwrap()));
    }

    /// `dir/long folder name/{game,mod,overwrite}`, and the routes over them.
    fn fixture(dir: &Path) -> (PathBuf, Routes) {
        let dir = dir.join("long folder name");
        for sub in ["game", "mod", "overwrite"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        let routes = Routes::new(&Config {
            virtual_root: dir.join("game"),
            overwrite: dir.join("overwrite"),
            layers: vec![config::Layer { name: "m".into(), dir: dir.join("mod"), enabled: true }],
        })
        .unwrap();
        (dir, routes)
    }

    fn write(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "x").unwrap();
    }

    #[test]
    fn every_spelling_of_a_path_is_the_same_path() {
        let temp = tempfile::tempdir().unwrap();
        let (dir, routes) = fixture(temp.path());
        let game = dir.join("game").to_str().unwrap().to_owned();
        let slashed = game.replace('\\', "/");
        for path in [
            format!("{game}\\Data.txt"),
            format!("{game}.\\Data.txt"),
            format!("{game}\\Data.txt. ."),
            format!("{game}\\.\\sub\\..\\\\Data.txt"),
            format!("{slashed}/Data.txt"),
            format!("//?/{slashed}/Data.txt"),
            format!("//./{slashed}/Data.txt"),
            format!("\\\\?\\{game}\\Data.txt"),
            format!("\\\\.\\{game}\\Data.txt"),
            format!("{}\\Data.txt", game.to_uppercase()),
            format!("{}\\Data.txt", sys::short_path(Path::new(&game)).unwrap()),
        ] {
            let rel = routes.rel_under_root(&path).map(|rel| fold(&rel));
            assert_eq!(rel.as_deref(), Some("data.txt"), "{path}");
        }
        assert_eq!(routes.rel_of_pattern(&format!("{game}.\\sub\\*.")).as_deref(), Some("sub\\*."));
        for path in ["NUL", "nul", "CONOUT$", r"\\.\pipe\x", r"\\.\C:", ""] {
            assert_eq!(normalize(path), None, "{path}");
        }

        let cwd = std::env::current_dir().unwrap();
        let drive = normalize(cwd.to_str().unwrap()).unwrap()[..2].to_owned();
        assert_eq!(normalize(r"\a\b"), Some(format!(r"{drive}\a\b")));
        assert_eq!(normalize("/a/b"), Some(format!(r"{drive}\a\b")));
        assert_eq!(normalize(&format!("{drive}a")), normalize("a"));
    }

    #[test]
    fn a_folder_made_where_one_was_deleted_starts_empty() {
        let temp = tempfile::tempdir().unwrap();
        let (dir, routes) = fixture(temp.path());
        write(&dir.join("game").join("saves").join("one.sav"));
        write(&dir.join("mod").join("saves").join("deep").join("two.sav"));
        assert_eq!(routes.enumerate("saves").0.len(), 2);

        routes.mark_deleted("saves").unwrap();
        assert!(!routes.exists("saves") && !routes.lower_provides("saves"));
        assert!(!routes.enumerate("saves").1);

        std::fs::create_dir(routes.overwrite_path("saves")).unwrap();
        routes.clear_deleted("saves");
        assert!(routes.is_dir("saves"));
        assert!(routes.enumerate("saves").0.is_empty());
        for hidden in ["saves\\one.sav", "saves\\deep", "saves\\deep\\two.sav"] {
            assert!(!routes.exists(hidden) && !routes.lower_provides(hidden), "{hidden}");
        }
        write(&routes.overwrite_path("saves\\deep\\new.sav"));
        let names = |rel| routes.enumerate(rel).0.into_iter().map(|e| e.name).collect::<Vec<_>>();
        assert_eq!((names("saves"), names("saves\\deep")), (vec!["deep".into()], vec!["new.sav".to_owned()]));

        // A file has nothing below it: its marker goes.
        write(&dir.join("game").join("file"));
        routes.mark_deleted("file").unwrap();
        write(&routes.overwrite_path("file"));
        routes.clear_deleted("file");
        assert!(!routes.is_deleted("file"));
    }
}
