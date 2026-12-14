//! Inode numbers for the paths the kernel has seen.
//!
//! FUSE speaks inodes; `openvfs` speaks paths. Every path gets a number the
//! first time the kernel meets it and keeps it until it is removed or renamed
//! over. Numbers are never reused, so a stale inode the kernel still holds can
//! never name a different file. With case folding, the key is the folded path:
//! every spelling of a file is the same inode.

use std::collections::{BTreeMap, HashMap};

use openvfs::VPath;

/// The root's inode number (FUSE's `FUSE_ROOT_ID`).
pub const ROOT: u64 = 1;

/// One inode.
#[derive(Debug, Clone)]
pub struct Node {
    /// The spelling operations on this inode use.
    pub path: VPath,
    /// `false` once the path was removed or replaced; the inode lives on only
    /// for the handles still open on it.
    pub linked: bool,
}

/// The inode table.
#[derive(Debug)]
pub struct Nodes {
    fold: bool,
    by_key: BTreeMap<String, u64>,
    by_ino: HashMap<u64, Node>,
    next: u64,
}

impl Nodes {
    /// A table holding only the root. `fold` keys paths by their folded form.
    pub fn new(fold: bool) -> Self {
        let mut nodes = Self { fold, by_key: BTreeMap::new(), by_ino: HashMap::new(), next: ROOT + 1 };
        nodes.by_key.insert("/".to_owned(), ROOT);
        nodes.by_ino.insert(ROOT, Node { path: VPath::root(), linked: true });
        nodes
    }

    /// The key `path` is filed under.
    pub fn key(&self, path: &VPath) -> String {
        if self.fold { path.as_str().to_lowercase() } else { path.as_str().to_owned() }
    }

    /// The inode `ino`, if the kernel was ever told about it.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn node(&self, ino: u64) -> Option<&Node> {
        self.by_ino.get(&ino)
    }

    /// The path of a live inode.
    pub fn path(&self, ino: u64) -> Option<VPath> {
        self.by_ino.get(&ino).filter(|n| n.linked).map(|n| n.path.clone())
    }

    /// The inode for `path`, numbering it if it is new. An inode keeps the
    /// spelling it was first seen with.
    pub fn ino(&mut self, path: &VPath) -> u64 {
        let key = self.key(path);
        if let Some(ino) = self.by_key.get(&key) {
            return *ino;
        }
        let ino = self.next;
        self.next += 1;
        self.by_key.insert(key, ino);
        self.by_ino.insert(ino, Node { path: path.clone(), linked: true });
        ino
    }

    /// The inode of `path` if it has one, without numbering it.
    pub fn find(&self, path: &VPath) -> Option<u64> {
        self.by_key.get(&self.key(path)).copied()
    }

    /// Keys of `path` and of everything below it.
    fn subtree(&self, key: &str) -> Vec<String> {
        let mut out: Vec<String> = self.by_key.get_key_value(key).map(|(k, _)| k.clone()).into_iter().collect();
        if key == "/" {
            return self.by_key.keys().cloned().collect();
        }
        let prefix = format!("{key}/");
        out.extend(
            self.by_key.range(prefix.clone()..).take_while(|(k, _)| k.starts_with(&prefix)).map(|(k, _)| k.clone()),
        );
        out
    }

    /// `path` (and everything below it) is gone.
    pub fn unlink(&mut self, path: &VPath) {
        for key in self.subtree(&self.key(path)) {
            if let Some(ino) = self.by_key.remove(&key)
                && let Some(node) = self.by_ino.get_mut(&ino)
            {
                node.linked = false;
            }
        }
    }

    /// `from` was renamed to `to`: inodes below `from` move along, whatever
    /// was at `to` is gone.
    pub fn rename(&mut self, from: &VPath, to: &VPath) {
        let (from_key, to_key) = (self.key(from), self.key(to));
        if from_key != to_key {
            self.unlink(to);
        }
        let depth = from.components().count();
        let moved: Vec<(String, u64)> =
            self.subtree(&from_key).into_iter().filter_map(|k| self.by_key.remove(&k).map(|ino| (k, ino))).collect();
        for (_, ino) in moved {
            let Some(node) = self.by_ino.get_mut(&ino) else { continue };
            let rest: Vec<&str> = node.path.components().skip(depth).collect();
            let path = if rest.is_empty() { Ok(to.clone()) } else { to.join(rest.join("/")) };
            let Ok(path) = path else { continue };
            node.path = path;
            let key = if self.fold { node.path.as_str().to_lowercase() } else { node.path.as_str().to_owned() };
            self.by_key.insert(key, ino);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> VPath {
        VPath::new(s).unwrap()
    }

    #[test]
    fn paths_get_stable_numbers() {
        let mut n = Nodes::new(false);
        let a = n.ino(&p("/a"));
        assert_eq!(n.ino(&p("/a")), a);
        assert_ne!(n.ino(&p("/A")), a, "case-sensitive: another file");
        assert_eq!(n.path(a), Some(p("/a")));
        assert_eq!(n.path(ROOT), Some(VPath::root()));
    }

    #[test]
    fn folding_maps_every_spelling_to_one_inode() {
        let mut n = Nodes::new(true);
        let a = n.ino(&p("/Data/Textures"));
        assert_eq!(n.ino(&p("/data/TEXTURES")), a);
        assert_eq!(n.path(a), Some(p("/Data/Textures")), "keeps the first spelling");
    }

    #[test]
    fn unlinked_numbers_are_never_reused() {
        let mut n = Nodes::new(false);
        let d = n.ino(&p("/d"));
        let f = n.ino(&p("/d/f"));
        let sibling = n.ino(&p("/d.txt"));
        n.unlink(&p("/d"));
        assert_eq!(n.path(d), None);
        assert_eq!(n.path(f), None);
        assert!(!n.node(f).unwrap().linked);
        assert_eq!(n.path(sibling), Some(p("/d.txt")), "a sibling sharing the prefix stays");
        let again = n.ino(&p("/d"));
        assert_ne!(again, d);
    }

    #[test]
    fn renames_move_subtrees_and_replace_targets() {
        let mut n = Nodes::new(true);
        let dir = n.ino(&p("/Saves"));
        let file = n.ino(&p("/Saves/Slot1/a.ess"));
        let target = n.ino(&p("/Old"));
        let other = n.ino(&p("/Saves.bak"));
        n.rename(&p("/Saves"), &p("/old"));
        assert_eq!(n.path(dir), Some(p("/old")));
        assert_eq!(n.path(file), Some(p("/old/Slot1/a.ess")));
        assert_eq!(n.path(target), None, "replaced");
        assert_eq!(n.path(other), Some(p("/Saves.bak")));
        assert_eq!(n.find(&p("/OLD/slot1/A.ESS")), Some(file));
        // A case-only rename keeps the inode and takes the new spelling.
        n.rename(&p("/old"), &p("/Old"));
        assert_eq!(n.path(dir), Some(p("/Old")));
        assert_eq!(n.path(file), Some(p("/Old/Slot1/a.ess")));
    }
}
