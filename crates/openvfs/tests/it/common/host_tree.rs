//! A host folder holding what the virtual model has no words for: names in
//! mixed case, hard links, symlinks, names that are not UTF-8, permissions.
//! Anything that works on a host folder can be held against it: take a
//! [`HostTree::snapshot`] before and after, and every difference must be one the
//! operation asked for.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use super::TempDir;

/// One entry on disk, as the host sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub kind: Kind,
    /// Permission bits (Unix), or only whether the entry is read-only.
    pub mode: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    Dir,
    File(Vec<u8>),
    Link(PathBuf),
}

/// Every entry below a folder, links not followed, keyed by relative path.
pub type Disk = BTreeMap<PathBuf, Node>;

pub struct HostTree {
    pub root: PathBuf,
    /// Linked to from inside `root`, and never to be touched.
    pub outside: PathBuf,
    _dir: TempDir,
}

impl HostTree {
    pub fn new(tag: &str) -> Self {
        let dir = TempDir::new(tag);
        let (root, outside) = (dir.path().join("root"), dir.path().join("outside"));
        for folder in ["Mixed", "pair", "links", "odd", "modes"] {
            fs::create_dir_all(root.join(folder)).unwrap();
        }
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("kept"), "kept").unwrap();
        for (path, content) in [
            ("Mixed/ReadMe.TXT", "readme"),
            ("pair/one", "shared"),
            ("links/plain", "plain"),
            ("odd/plain", "plain"),
            ("modes/private", "private"),
            ("modes/tool", "tool"),
            ("modes/locked", "locked"),
        ] {
            fs::write(root.join(path), content).unwrap();
        }
        fs::hard_link(root.join("pair/one"), root.join("pair/two")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            use std::os::unix::fs::{PermissionsExt, symlink};
            symlink("../Mixed/ReadMe.TXT", root.join("links/inside")).unwrap();
            symlink(outside.join("kept"), root.join("links/outside")).unwrap();
            // Some file systems (APFS) refuse names that are not UTF-8.
            let _ = fs::write(root.join("odd").join(std::ffi::OsStr::from_bytes(b"\xff.bin")), "bytes");
            fs::write(root.join("odd/back\\slash"), "slash").unwrap();
            for (path, mode) in [("modes/private", 0o600), ("modes/tool", 0o755)] {
                fs::set_permissions(root.join(path), fs::Permissions::from_mode(mode)).unwrap();
            }
        }
        set_read_only(&root.join("modes/locked"), true);
        Self { root, outside, _dir: dir }
    }

    pub fn snapshot(&self) -> Disk {
        let mut disk = Disk::new();
        visit(&self.root, Path::new(""), &mut disk);
        disk
    }

    #[track_caller]
    pub fn assert_outside_untouched(&self, context: &str) {
        assert_eq!(fs::read_to_string(self.outside.join("kept")).unwrap(), "kept", "{context}: outside the root");
        assert_eq!(fs::read_dir(&self.outside).unwrap().count(), 1, "{context}: outside the root");
    }
}

impl Drop for HostTree {
    fn drop(&mut self) {
        // Windows will not delete a read-only file.
        for entry in self.snapshot().keys() {
            let path = self.root.join(entry);
            if fs::symlink_metadata(&path).is_ok_and(|m| m.is_file() && m.permissions().readonly()) {
                set_read_only(&path, false);
            }
        }
    }
}

#[allow(clippy::permissions_set_readonly_false)] // a scratch file in a temporary folder
fn set_read_only(path: &Path, read_only: bool) {
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_readonly(read_only);
    fs::set_permissions(path, permissions).unwrap();
}

fn visit(root: &Path, dir: &Path, disk: &mut Disk) {
    for entry in fs::read_dir(root.join(dir)).unwrap() {
        let path = dir.join(entry.unwrap().file_name());
        let host = root.join(&path);
        let meta = fs::symlink_metadata(&host).unwrap();
        #[cfg(unix)]
        let mode = std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o7777;
        #[cfg(not(unix))]
        let mode = u32::from(meta.permissions().readonly());
        let kind = if meta.is_symlink() {
            Kind::Link(fs::read_link(&host).unwrap())
        } else if meta.is_dir() {
            visit(root, &path, disk);
            Kind::Dir
        } else {
            Kind::File(fs::read(&host).unwrap())
        };
        disk.insert(path, Node { kind, mode });
    }
}
