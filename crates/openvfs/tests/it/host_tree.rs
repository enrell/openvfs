//! Operations on a host folder that holds more than the virtual model can
//! express (`common::host_tree`), through every way of reaching one. Whatever an
//! operation returns, the disk may differ only in what it asked for, and an
//! operation that fails must have changed nothing.

use crate::common;

use std::path::Path;
use std::sync::Arc;

use common::host_tree::{Disk, HostTree, Kind};
use openvfs::prelude::*;
use openvfs::{CaseFoldFs, Symlinks};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    Physical,
    Following,
    CaseFolded,
    /// The folder mounted twice: sources through one mount, destinations through the other.
    TwoMounts,
    /// An overlay over the folder, committed back to it after each operation.
    Overlay,
    OverlayIgnoringCase,
}

const WAYS: [Way; 6] =
    [Way::Physical, Way::Following, Way::CaseFolded, Way::TwoMounts, Way::Overlay, Way::OverlayIgnoringCase];

struct View {
    way: Way,
    vfs: Vfs,
    /// For the overlays: what commits the operation to the folder.
    commit: Option<(Arc<OverlayFs>, PhysicalFs)>,
}

impl View {
    fn new(way: Way, root: &Path) -> Self {
        let disk = || PhysicalFs::new(root).unwrap();
        let mut commit = None;
        let vfs = match way {
            Way::Physical => Vfs::new(disk()),
            Way::Following => Vfs::new(PhysicalFs::builder(root).symlinks(Symlinks::FollowWithinRoot).build().unwrap()),
            Way::CaseFolded => Vfs::new(CaseFoldFs::new(disk())),
            Way::TwoMounts => {
                let mounts = MountFs::new();
                mounts.mount("/from", disk()).unwrap();
                mounts.mount("/to", disk()).unwrap();
                Vfs::new(mounts)
            }
            Way::Overlay | Way::OverlayIgnoringCase => {
                let overlay = OverlayFs::new(MemoryFs::new(), PhysicalFs::read_only(root).unwrap())
                    .case_insensitive(way == Way::OverlayIgnoringCase);
                let overlay = Arc::new(overlay);
                commit = Some((Arc::clone(&overlay), disk()));
                Vfs::from_arc(overlay)
            }
        };
        Self { way, vfs, commit }
    }

    fn source(&self, path: &str) -> String {
        if self.way == Way::TwoMounts { format!("/from/{path}") } else { format!("/{path}") }
    }

    fn target(&self, path: &str) -> String {
        if self.way == Way::TwoMounts { format!("/to/{path}") } else { format!("/{path}") }
    }

    /// Runs `op` and, for an overlay, commits it.
    fn run(&self, op: impl FnOnce(&Self) -> openvfs::Result<()>) -> openvfs::Result<()> {
        op(self)?;
        if let Some((overlay, disk)) = &self.commit {
            overlay.commit(disk)?;
        }
        Ok(())
    }
}

/// Runs `op` every way, on a fresh folder each time. On success the disk must be
/// `expected(before)`; on failure it must be as it was.
#[track_caller]
fn check(
    name: &str,
    op: impl Fn(&View) -> openvfs::Result<()>,
    expected: impl Fn(Way, &Disk) -> Disk,
) -> Vec<(Way, bool)> {
    WAYS.iter()
        .map(|&way| {
            let tree = HostTree::new("host-tree");
            let before = tree.snapshot();
            let view = View::new(way, &tree.root);
            let result = view.run(&op);
            let after = tree.snapshot();
            let context = format!("{name}, {way:?}, returned {result:?}");
            tree.assert_outside_untouched(&context);
            let wanted = if result.is_ok() { expected(way, &before) } else { before };
            assert_disk_eq(&wanted, &after, way, &context);
            (way, result.is_ok())
        })
        .collect()
}

#[track_caller]
fn assert_disk_eq(wanted: &Disk, got: &Disk, way: Way, context: &str) {
    // A commit, and a move from one mount to another, write a new file from its
    // content alone: the trait carries no permissions, so a file that moved
    // that way has the default ones.
    let moved_by_content = |path: &Path| {
        matches!(way, Way::TwoMounts | Way::Overlay | Way::OverlayIgnoringCase) && path.starts_with("new")
    };
    let comparable = |disk: &Disk| {
        let mut disk = disk.clone();
        for (path, node) in &mut disk {
            if moved_by_content(path) {
                node.mode = 0;
            }
        }
        disk
    };
    assert_eq!(comparable(wanted), comparable(got), "{context}");
}

/// `before` with everything at or below `from` now at `to`.
fn moved(before: &Disk, from: &str, to: &str) -> Disk {
    before
        .iter()
        .map(|(path, node)| match path.strip_prefix(from) {
            Ok(rest) if rest.as_os_str().is_empty() => (to.into(), node.clone()),
            Ok(rest) => (Path::new(to).join(rest), node.clone()),
            Err(_) => (path.clone(), node.clone()),
        })
        .collect()
}

fn without(before: &Disk, gone: &str) -> Disk {
    before.iter().filter(|(path, _)| !path.starts_with(gone)).map(|(p, n)| (p.clone(), n.clone())).collect()
}

fn with_content(before: &Disk, path: &str, content: &str) -> Disk {
    let mut disk = before.clone();
    disk.get_mut(Path::new(path)).unwrap().kind = Kind::File(content.into());
    disk
}

fn succeeded(results: &[(Way, bool)]) -> Vec<Way> {
    results.iter().filter(|(_, ok)| *ok).map(|(way, _)| *way).collect()
}

#[test]
fn moving_a_folder_takes_everything_or_nothing() {
    for folder in ["links", "odd", "modes", "Mixed", "pair"] {
        check(
            &format!("move {folder}"),
            |v| v.vfs.rename(v.source(folder), v.target("new")),
            |_, before| moved(before, folder, "new"),
        );
    }
}

#[test]
fn moving_a_file_takes_that_file() {
    for file in ["Mixed/ReadMe.TXT", "pair/one", "modes/private", "modes/tool", "modes/locked"] {
        let results = check(
            &format!("move {file}"),
            |v| v.vfs.rename(v.source(file), v.target("new")),
            |_, before| moved(before, file, "new"),
        );
        if file == "Mixed/ReadMe.TXT" {
            assert_eq!(succeeded(&results), WAYS);
        }
    }
}

#[test]
fn a_file_is_not_copied_or_moved_onto_its_own_other_name() {
    // `pair/one` and `pair/two` are one file.
    check(
        "copy onto the hard link",
        |v| v.vfs.copy(v.source("pair/one"), v.target("pair/two")).map(drop),
        |_, b| b.clone(),
    );
    check(
        "move onto the hard link",
        |v| v.vfs.rename(v.source("pair/one"), v.target("pair/two")),
        |way, before| {
            // Where the two names are known to be one file, the move does
            // nothing. An overlay takes them for two files, and so does Windows
            // (NTFS drops the first name): the content stays under the second.
            if cfg!(windows) || matches!(way, Way::Overlay | Way::OverlayIgnoringCase) {
                without(before, "pair/one")
            } else {
                before.clone()
            }
        },
    );
    check(
        "copy onto itself",
        |v| v.vfs.copy(v.source("Mixed/ReadMe.TXT"), v.target("Mixed/ReadMe.TXT")).map(drop),
        |_, b| b.clone(),
    );
}

#[test]
fn a_folder_is_not_copied_into_itself() {
    let results = check(
        "copy a folder into itself",
        |v| v.vfs.copy_dir_all(v.source("Mixed"), v.target("Mixed/in")),
        |_, b| b.clone(),
    );
    assert_eq!(succeeded(&results), []);
}

#[test]
fn a_change_of_case_keeps_the_file() {
    check(
        "change case",
        |v| v.vfs.rename(v.source("Mixed/ReadMe.TXT"), v.target("Mixed/readme.txt")),
        |_, before| moved(before, "Mixed/ReadMe.TXT", "Mixed/readme.txt"),
    );
}

#[test]
fn rewriting_a_file_keeps_its_permissions() {
    for file in ["modes/private", "modes/tool", "modes/locked"] {
        let rewritten = |_, before: &Disk| with_content(before, file, "new");
        for (name, op) in [
            ("write", (|v: &View, p: &str| v.vfs.write(v.target(p), "new")) as fn(&View, &str) -> openvfs::Result<()>),
            ("write_atomic", |v, p| v.vfs.write_atomic(v.target(p), "new")),
        ] {
            let results = check(&format!("{name} {file}"), |v| op(v, file), rewritten);
            if file == "modes/locked" {
                // Root may write a read-only file in place, but nothing may
                // silently make it writable.
                assert!(results.iter().all(|&(way, ok)| !ok || way != Way::Physical || name == "write"), "{results:?}");
            } else {
                assert_eq!(succeeded(&results), WAYS, "{name} {file}");
            }
        }
    }
}

#[test]
fn removing_takes_only_what_was_named() {
    for file in ["odd/plain", "links/plain", "pair/one"] {
        let results =
            check(&format!("remove {file}"), |v| v.vfs.remove_file(v.source(file)), |_, before| without(before, file));
        assert_eq!(succeeded(&results), WAYS, "remove {file}");
    }
    // Removing a whole folder takes what is hidden in it too, but never what a
    // link there points at (`check` watches the outside). A commit refuses.
    check("remove links", |v| v.vfs.remove_dir_all(v.source("links")), |_, before| without(before, "links"));
}
