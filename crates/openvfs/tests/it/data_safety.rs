//! Regressions for operations that used to destroy data: moving or committing
//! a folder with hidden entries, rewriting files in place, and treating two
//! names of one file as two files.

use crate::common;

use std::sync::Arc;

use common::faulty::FaultyFs;
use common::{TempDir, Tree, assert_trees_eq, populate, snapshot, tree};
use openvfs::prelude::*;
use openvfs::{CaseFoldFs, Change, ops};

fn p(s: &str) -> VPath {
    VPath::new(s).unwrap()
}

fn read(fs: &dyn FileSystem, path: &str) -> String {
    String::from_utf8(ops::read_all(fs, &p(path)).unwrap()).unwrap()
}

fn listed(fs: &dyn FileSystem, path: &str) -> Vec<String> {
    fs.read_dir(&p(path)).unwrap().into_iter().map(|e| e.name).collect()
}

fn shown(changes: &[Change]) -> Vec<String> {
    changes.iter().map(ToString::to_string).collect()
}

#[test]
fn one_backend_mounted_twice_is_one_backend() {
    let shared: Arc<dyn FileSystem> = Arc::new(MemoryFs::new());
    let mounts = MountFs::new();
    mounts.mount_arc("/home", shared.clone()).unwrap();
    mounts.mount_arc("/work", shared).unwrap();
    let vfs = Vfs::new(mounts);
    vfs.write("/home/a", "precious").unwrap();

    assert!(matches!(vfs.copy("/home/a", "/work/a"), Err(VfsError::InvalidInput(_))));
    assert_eq!(vfs.read_to_string("/home/a").unwrap(), "precious");
    vfs.rename("/home/a", "/work/a").unwrap();
    assert_eq!(vfs.read_to_string("/home/a").unwrap(), "precious");
    vfs.rename("/home/a", "/work/b").unwrap();
    assert_eq!(vfs.read_to_string("/home/b").unwrap(), "precious");
}

#[test]
fn two_backends_on_one_host_folder_lose_nothing() {
    let dir = TempDir::new("twice");
    let vfs = Vfs::new({
        let mounts = MountFs::new();
        mounts.mount("/all", PhysicalFs::new(dir.path()).unwrap()).unwrap();
        mounts.mount("/again", PhysicalFs::new(dir.path()).unwrap()).unwrap();
        mounts
    });
    vfs.create_dir("/all/d").unwrap();
    vfs.write("/all/d/f", "precious").unwrap();

    assert!(vfs.copy("/all/d/f", "/again/d/f").is_err());
    vfs.rename("/all/d/f", "/again/d/f").unwrap();
    vfs.rename("/all/d", "/again/d").unwrap();
    assert!(vfs.rename("/all/d", "/again/d/inner").is_err());
    assert!(vfs.copy_dir_all("/all/d", "/again/d/inner").is_err());
    assert_eq!(vfs.read_to_string("/all/d/f").unwrap(), "precious");
    assert_eq!(listed(vfs.backend().as_ref(), "/all/d"), ["f"]);
}

#[test]
fn copying_a_file_replaces_the_destination_whole() {
    let source: Arc<dyn FileSystem> = Arc::new(MemoryFs::new());
    populate(&*source, &tree(&[("/new", "new content")]));
    for fail_at in 0..20 {
        let target = FaultyFs::new(MemoryFs::new());
        populate(&target, &tree(&[("/old", "old content")]));
        target.fail_once_at(fail_at);
        let copied = ops::copy_file(&*source, &p("/new"), &target, &p("/old")).is_ok();
        target.heal();
        assert_eq!(read(&target, "/old"), if copied { "new content" } else { "old content" }, "fault at {fail_at}");
        assert_eq!(listed(&target, "/"), ["old"], "fault at {fail_at}");
    }
}

#[test]
fn a_failed_commit_keeps_every_file_it_has_not_replaced() {
    let initial: Tree = tree(&[("/keep", "1"), ("/doomed/", ""), ("/doomed/f", "2"), ("/edited", "before")]);
    let lower: Arc<dyn FileSystem> = Arc::new(MemoryFs::new());
    populate(&*lower, &initial);
    let overlay = Arc::new(OverlayFs::new(MemoryFs::new(), lower));
    let vfs = Vfs::from_arc(overlay.clone());
    vfs.remove_dir_all("/doomed").unwrap();
    vfs.write("/edited", "after").unwrap();
    vfs.write("/zz-new", "3").unwrap();

    for fail_at in 0..200 {
        let target = FaultyFs::new(MemoryFs::new());
        populate(&target, &initial);
        target.fail_from(fail_at);
        let done = overlay.commit(&target).is_ok();
        target.heal();
        if done {
            return;
        }
        let edited = read(&target, "/edited");
        assert!(edited == "before" || edited == "after", "fault at {fail_at}: {edited:?}");
        // Removals come last: nothing is gone before the new content is in place.
        if !target.exists(&p("/doomed/f")) {
            assert_eq!(read(&target, "/zz-new"), "3", "fault at {fail_at}");
            assert_eq!(edited, "after", "fault at {fail_at}");
        }
        overlay.commit(&target).unwrap();
        assert_trees_eq(&snapshot(&*overlay), &snapshot(&target), &format!("resumed after {fail_at}"));
    }
    panic!("commit never completed");
}

/// A lower layer as on NTFS: any spelling reaches the file.
fn folding_layer(files: &[(&str, &str)]) -> Arc<dyn FileSystem> {
    let fs = MemoryFs::new();
    populate(&fs, &tree(files));
    Arc::new(CaseFoldFs::new(fs))
}

fn folding_overlay(lower: &Arc<dyn FileSystem>) -> (Arc<OverlayFs>, Vfs) {
    let overlay = Arc::new(OverlayFs::new(MemoryFs::new(), lower.clone()).case_insensitive(true));
    (overlay.clone(), Vfs::from_arc(overlay))
}

#[test]
fn case_insensitive_commit_edits_the_file_it_read() {
    let lower = folding_layer(&[("/Textures/", ""), ("/Textures/sky.dds", "sky"), ("/Textures/grass.dds", "grass")]);
    let (overlay, vfs) = folding_overlay(&lower);
    vfs.write("/TEXTURES/SKY.DDS", "new sky").unwrap();

    assert_eq!(listed(&*overlay, "/"), ["Textures"]);
    assert_eq!(listed(&*overlay, "/textures"), ["grass.dds", "sky.dds"]);
    assert_eq!(shown(&overlay.changes().unwrap()), ["M /Textures/sky.dds"]);
    overlay.commit(&*lower).unwrap();
    assert_eq!(read(&*lower, "/Textures/sky.dds"), "new sky");
    assert_eq!(read(&*lower, "/Textures/grass.dds"), "grass");
    assert_eq!(listed(&*lower, "/"), ["Textures"]);
}

#[test]
fn a_rename_that_only_changes_case_survives_commit() {
    let lower = folding_layer(&[("/readme.md", "important"), ("/Docs/", ""), ("/Docs/a", "a")]);
    let (overlay, vfs) = folding_overlay(&lower);
    vfs.rename("/readme.md", "/README.md").unwrap();
    vfs.rename("/docs", "/DOCS").unwrap();
    assert_eq!(listed(&*overlay, "/"), ["DOCS", "README.md"]);

    overlay.commit(&*lower).unwrap();
    assert_eq!(listed(&*lower, "/"), ["DOCS", "README.md"]);
    assert_eq!(read(&*lower, "/README.md"), "important");
    assert_eq!(read(&*lower, "/DOCS/a"), "a");
    overlay.reset().unwrap();
    assert_eq!(listed(&*overlay, "/"), ["DOCS", "README.md"]);
}

#[test]
fn case_insensitive_overlay_refuses_to_move_a_folder_into_itself() {
    let lower = folding_layer(&[("/Data/", ""), ("/Data/f", "1")]);
    let (overlay, vfs) = folding_overlay(&lower);
    assert!(matches!(vfs.rename("/Data", "/data/new"), Err(VfsError::InvalidInput(_))));
    assert_eq!(listed(&*overlay, "/Data"), ["f"]);
}

#[test]
fn layers_that_spell_names_differently_merge() {
    let top = MemoryFs::new();
    populate(&top, &tree(&[("/data/", ""), ("/data/B.txt", "top"), ("/data/c.txt", "c")]));
    let bottom = MemoryFs::new();
    populate(&bottom, &tree(&[("/Data/", ""), ("/Data/a.txt", "a"), ("/Data/b.txt", "bottom")]));
    let overlay =
        OverlayFs::with_layers(Arc::new(MemoryFs::new()), vec![Arc::new(top), Arc::new(bottom)]).case_insensitive(true);

    assert_eq!(listed(&overlay, "/"), ["Data"]);
    for spelling in ["/Data", "/data", "/DATA"] {
        assert_eq!(listed(&overlay, spelling), ["a.txt", "b.txt", "c.txt"], "{spelling}");
    }
    assert_eq!(read(&overlay, "/DATA/b.TXT"), "top");
    assert!(overlay.changes().unwrap().is_empty());
}

#[cfg(unix)]
mod unix {
    use super::*;

    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::Path;

    /// `dir/` with one ordinary file and one entry the backend does not list.
    fn hidden_fixture(root: &Path) {
        fs::create_dir_all(root.join("dir")).unwrap();
        fs::write(root.join("dir/f.txt"), "plain").unwrap();
        symlink("f.txt", root.join("dir/link")).unwrap();
    }

    fn assert_untouched(root: &Path) {
        assert_eq!(fs::read_to_string(root.join("dir/f.txt")).unwrap(), "plain");
        assert!(root.join("dir/link").symlink_metadata().unwrap().file_type().is_symlink());
    }

    #[test]
    fn moving_across_mounts_refuses_a_folder_with_hidden_entries() {
        let (a, b) = (TempDir::new("hidden-a"), TempDir::new("hidden-b"));
        hidden_fixture(a.path());
        let mounts = MountFs::new();
        mounts.mount("/a", PhysicalFs::new(a.path()).unwrap()).unwrap();
        mounts.mount("/b", PhysicalFs::new(b.path()).unwrap()).unwrap();
        let vfs = Vfs::new(mounts);

        assert!(matches!(vfs.rename("/a/dir", "/b/dir"), Err(VfsError::HiddenEntries(path)) if path == p("/a/dir")));
        assert_untouched(a.path());
        assert!(!b.path().join("dir").exists());

        fs::remove_file(a.path().join("dir/link")).unwrap();
        vfs.rename("/a/dir", "/b/dir").unwrap();
        assert_eq!(fs::read_to_string(b.path().join("dir/f.txt")).unwrap(), "plain");
    }

    #[test]
    fn commit_refuses_to_remove_a_folder_with_hidden_entries() {
        let dir = TempDir::new("hidden-commit");
        hidden_fixture(dir.path());
        let lower: Arc<dyn FileSystem> = Arc::new(PhysicalFs::new(dir.path()).unwrap());
        for rename in [false, true] {
            let overlay = Arc::new(OverlayFs::new(MemoryFs::new(), lower.clone()));
            let vfs = Vfs::from_arc(overlay.clone());
            vfs.write("/other", "x").unwrap();
            if rename {
                vfs.rename("/dir", "/moved").unwrap();
            } else {
                vfs.remove_dir_all("/dir").unwrap();
            }
            assert!(matches!(overlay.commit(&*lower), Err(VfsError::HiddenEntries(_))));
            assert_untouched(dir.path());
            assert!(!dir.path().join("other").exists() && !dir.path().join("moved").exists());
        }
    }

    #[test]
    fn an_overlay_does_not_delete_what_its_upper_folder_hides() {
        let dir = TempDir::new("hidden-upper");
        hidden_fixture(dir.path());
        fs::create_dir(dir.path().join("empty")).unwrap();
        symlink("../dir/f.txt", dir.path().join("empty/link")).unwrap();
        let lower = MemoryFs::new();
        populate(&lower, &tree(&[("/dir/", ""), ("/dir/below", "x")]));
        let overlay = Vfs::new(OverlayFs::new(PhysicalFs::new(dir.path()).unwrap(), lower));

        assert!(matches!(overlay.remove_dir("/empty"), Err(VfsError::DirectoryNotEmpty(path)) if path == p("/empty")));
        assert!(dir.path().join("empty/link").symlink_metadata().is_ok());
        assert!(matches!(overlay.rename("/dir", "/moved"), Err(VfsError::HiddenEntries(path)) if path == p("/dir")));
        assert_untouched(dir.path());
        assert!(!overlay.exists("/moved"));

        // A folder of the upper alone is moved as it is, links included.
        overlay.rename("/empty", "/kept").unwrap();
        assert!(dir.path().join("kept/link").symlink_metadata().is_ok());
        fs::remove_file(dir.path().join("dir/link")).unwrap();
        overlay.rename("/dir", "/moved").unwrap();
        assert_eq!(listed(overlay.backend().as_ref(), "/moved"), ["below", "f.txt"]);
    }

    #[test]
    fn moving_a_followed_link_onto_its_target_keeps_the_file() {
        let dir = TempDir::new("link-onto-target");
        fs::create_dir(dir.path().join("folder")).unwrap();
        fs::write(dir.path().join("real"), "precious").unwrap();
        symlink("real", dir.path().join("link")).unwrap();
        symlink("link", dir.path().join("link2")).unwrap();
        symlink("folder", dir.path().join("to-folder")).unwrap();
        let disk = PhysicalFs::builder(dir.path()).symlinks(Symlinks::FollowWithinRoot).build().unwrap();
        let vfs = Vfs::new(disk);

        let mut moves = vec![("/link", "/real"), ("/link2", "/link"), ("/link2", "/real")];
        // A case variant that is a link, where the host can have one.
        if symlink("real", dir.path().join("REAL")).is_ok() {
            moves.push(("/REAL", "/real"));
        }
        for (from, to) in moves {
            assert!(matches!(vfs.rename(from, to), Err(VfsError::InvalidInput(_))), "{from} -> {to}");
            assert_eq!(vfs.read_to_string("/real").unwrap(), "precious", "{from} -> {to}");
            assert_eq!(vfs.read_to_string(from).unwrap(), "precious", "{from} -> {to}");
        }
        assert!(matches!(vfs.rename("/to-folder", "/folder"), Err(VfsError::AlreadyExists(_))));
        // The other way round, and under a new name, nothing is lost.
        vfs.rename("/link", "/renamed").unwrap();
        vfs.rename("/real", "/renamed").unwrap();
        assert_eq!(fs::read_to_string(dir.path().join("renamed")).unwrap(), "precious");
        assert!(!dir.path().join("renamed").is_symlink());
    }

    #[test]
    fn copying_onto_a_hard_link_of_the_file_keeps_it() {
        let (a, b) = (TempDir::new("link-a"), TempDir::new("link-b"));
        fs::write(a.path().join("x"), "precious").unwrap();
        fs::hard_link(a.path().join("x"), a.path().join("y")).unwrap();
        fs::hard_link(a.path().join("x"), b.path().join("z")).unwrap();
        let mounts = MountFs::new();
        mounts.mount("/a", PhysicalFs::new(a.path()).unwrap()).unwrap();
        mounts.mount("/b", PhysicalFs::new(b.path()).unwrap()).unwrap();
        let vfs = Vfs::new(mounts);

        for to in ["/a/y", "/b/z"] {
            assert!(matches!(vfs.copy("/a/x", to), Err(VfsError::InvalidInput(_))), "{to}");
            vfs.rename("/a/x", to).unwrap();
        }
        assert_eq!(fs::read_to_string(a.path().join("x")).unwrap(), "precious");
        assert_eq!(fs::read_to_string(a.path().join("y")).unwrap(), "precious");
    }

    #[test]
    fn replacing_a_file_keeps_its_mode_and_respects_read_only() {
        let dir = TempDir::new("mode");
        for (name, mode) in [("run.sh", 0o755), ("locked", 0o444)] {
            fs::write(dir.path().join(name), "old").unwrap();
            fs::set_permissions(dir.path().join(name), fs::Permissions::from_mode(mode)).unwrap();
        }
        let mode = |name: &str| fs::metadata(dir.path().join(name)).unwrap().permissions().mode() & 0o7777;
        let disk: Arc<dyn FileSystem> = Arc::new(PhysicalFs::new(dir.path()).unwrap());

        let upper = MemoryFs::new();
        populate(&upper, &tree(&[("/run.sh", "new")]));
        let overlay = OverlayFs::new(upper, disk.clone());
        overlay.commit(&*disk).unwrap();
        assert_eq!((read(&*disk, "/run.sh").as_str(), mode("run.sh")), ("new", 0o755));

        let upper = MemoryFs::new();
        populate(&upper, &tree(&[("/locked", "new")]));
        let overlay = OverlayFs::new(upper, disk.clone());
        assert!(matches!(overlay.commit(&*disk), Err(VfsError::PermissionDenied(_))));
        assert!(matches!(disk.copy_file(&p("/run.sh"), &p("/locked")), Err(VfsError::PermissionDenied(_))));
        assert_eq!((read(&*disk, "/locked").as_str(), mode("locked")), ("old", 0o444));
        assert_eq!(listed(&*disk, "/"), ["locked", "run.sh"], "no staging files left behind");
    }
}

#[test]
fn a_folder_is_not_copied_into_itself_under_another_name() {
    common::within(std::time::Duration::from_secs(20), || {
        let shared: Arc<dyn FileSystem> = Arc::new(MemoryFs::new());
        let mounts = MountFs::new();
        mounts.mount_arc("/one", shared.clone()).unwrap();
        mounts.mount_arc("/two", shared).unwrap();
        let folded = OverlayFs::new(MemoryFs::new(), MemoryFs::new()).case_insensitive(true);
        for (vfs, from, to) in [
            (Vfs::new(CaseFoldFs::new(MemoryFs::new())), "/a", "/A/in"),
            (Vfs::new(folded), "/a", "/A/in"),
            (Vfs::new(mounts), "/one/a", "/two/a/in"),
        ] {
            vfs.create_dir(from).unwrap();
            vfs.write(format!("{from}/f"), "x").unwrap();
            assert!(matches!(vfs.copy_dir_all(from, to), Err(VfsError::InvalidInput(_))), "{to}");
            assert_eq!(listed(vfs.backend().as_ref(), from), ["f"]);
        }
    });
}

#[test]
fn one_backend_mounted_through_wrappers_is_one_backend() {
    common::within(std::time::Duration::from_secs(20), || {
        let shared = Arc::new(MemoryFs::new());
        let nested = MountFs::new();
        nested.mount("/", shared.clone()).unwrap();
        let mounts = MountFs::new();
        mounts.mount("/a", shared.clone()).unwrap(); // each clone of the `Arc` is wrapped anew
        mounts.mount("/b", shared.clone()).unwrap();
        mounts.mount("/folded", CaseFoldFs::new(shared.clone())).unwrap();
        mounts.mount("/nested", nested).unwrap();
        mounts.mount("/over", OverlayFs::new(shared.clone(), MemoryFs::new())).unwrap();
        let vfs = Vfs::new(mounts);
        vfs.create_dir("/a/d").unwrap();
        vfs.write("/a/d/f", "precious").unwrap();

        for other in ["/b", "/folded", "/nested", "/over"] {
            for (from, to) in [("/a", other), (other, "/a")] {
                assert!(matches!(vfs.copy(format!("{from}/d/f"), format!("{to}/d/f")), Err(VfsError::InvalidInput(_))));
                vfs.rename(format!("{from}/d/f"), format!("{to}/d/f")).unwrap();
                vfs.rename(format!("{from}/d"), format!("{to}/d")).unwrap();
                let (dir, inside) = (format!("{from}/d"), format!("{to}/d/sub"));
                assert!(matches!(vfs.copy_dir_all(&dir, &inside), Err(VfsError::InvalidInput(_))), "{dir} -> {inside}");
                assert!(matches!(vfs.rename(&dir, &inside), Err(VfsError::InvalidInput(_))), "{dir} -> {inside}");
                assert_eq!(vfs.read_to_string("/a/d/f").unwrap(), "precious", "{from} -> {to}");
                assert_eq!(listed(&*shared, "/d"), ["f"], "{from} -> {to}");
            }
            // A different name is still a move.
            vfs.rename("/a/d/f", format!("{other}/moved")).unwrap();
            vfs.rename(format!("{other}/moved"), "/a/d/f").unwrap();
            assert_eq!(read(&*shared, "/d/f"), "precious", "{other}");
            assert_eq!(listed(&*shared, "/"), ["d"], "{other}");
        }
        assert!(matches!(
            ops::copy_file(&*shared, &p("/d/f"), &ReadOnlyFs::new(shared.clone()), &p("/d/f")),
            Err(VfsError::InvalidInput(_))
        ));
    });
}

#[test]
fn moving_out_of_a_read_only_mount_changes_nothing() {
    let source = MemoryFs::new();
    populate(&source, &tree(&[("/f", "new"), ("/d/", ""), ("/d/g", "g")]));
    let source: Arc<dyn FileSystem> = Arc::new(source);
    let inner = MountFs::new();
    inner.mount("/ro", ReadOnlyFs::new(source.clone())).unwrap();
    let mounts = MountFs::new();
    mounts.mount("/ro", ReadOnlyFs::new(source.clone())).unwrap();
    mounts.mount("/nested", inner).unwrap();
    mounts.mount("/over", OverlayFs::new(ReadOnlyFs::new(MemoryFs::new()), source)).unwrap();
    mounts.mount("/rw", MemoryFs::new()).unwrap();
    let vfs = Vfs::new(mounts);
    vfs.write("/rw/f", "precious").unwrap();

    for from in ["/ro", "/nested/ro", "/over"] {
        let file = format!("{from}/f");
        assert!(matches!(vfs.rename(&file, "/rw/f"), Err(VfsError::ReadOnly(path)) if path == p(&file)), "{from}");
        assert!(matches!(vfs.rename(format!("{from}/d"), "/rw/d"), Err(VfsError::ReadOnly(_))), "{from}");
        assert_eq!(vfs.read_to_string("/rw/f").unwrap(), "precious", "{from}");
        assert_eq!(listed(vfs.backend().as_ref(), "/rw"), ["f"], "{from}");
    }
}

#[test]
fn an_overlay_sees_what_its_commit_wrote_to_a_cached_layer() {
    let dir = TempDir::new("cached-lower");
    std::fs::write(dir.path().join("log"), "one\n").unwrap();
    // The lower remembers its lookups; the commit goes through another instance.
    let target = PhysicalFs::new(dir.path()).unwrap();
    for wrap in 0..4 {
        let lower = PhysicalFs::read_only(dir.path()).unwrap();
        let lower: Arc<dyn FileSystem> = match wrap {
            0 => Arc::new(lower),
            1 => Arc::new(ReadOnlyFs::new(lower)),
            2 => Arc::new(CaseFoldFs::new(lower)),
            _ => {
                let mounts = MountFs::new();
                mounts.mount("/", lower).unwrap();
                Arc::new(mounts)
            }
        };
        let overlay = Arc::new(OverlayFs::with_layers(Arc::new(MemoryFs::new()), vec![lower]));
        let vfs = Vfs::from_arc(overlay.clone());
        let new = format!("/new{wrap}");
        assert!(!vfs.exists(&new)); // now remembered as missing
        vfs.write(&new, "first\n").unwrap();
        overlay.commit(&target).unwrap();
        overlay.reset().unwrap();

        assert_eq!(vfs.read_to_string(&new).unwrap(), "first\n", "wrapper {wrap}");
        vfs.append(&new, "second\n").unwrap();
        assert_eq!(shown(&overlay.changes().unwrap()), [format!("M {new}")], "wrapper {wrap}");
        overlay.commit(&target).unwrap();
        assert_eq!(read(&target, &new), "first\nsecond\n", "wrapper {wrap}");
        assert!(listed(&*overlay, "/").contains(&format!("new{wrap}")), "wrapper {wrap}");
    }
}

/// A case-sensitive layer that holds names a case-insensitive view cannot tell apart.
fn twins() -> Tree {
    tree(&[
        ("/Readme", "first"),
        ("/readme", "second"),
        ("/dir/", ""),
        ("/dir/Data/", ""),
        ("/dir/Data/a", "a"),
        ("/dir/data/", ""),
        ("/dir/data/b", "b"),
        ("/plain", "plain"),
    ])
}

#[test]
fn a_change_to_one_of_two_names_that_differ_in_case_is_refused() {
    let lower: Arc<dyn FileSystem> = Arc::new(MemoryFs::new());
    populate(&*lower, &twins());
    let (overlay, vfs) = folding_overlay(&lower);
    let ambiguous = |r: openvfs::Result<()>, what: &str| {
        assert!(matches!(r, Err(VfsError::AmbiguousCase(_))), "{what}: {r:?}");
    };
    for path in ["/readme", "/Readme", "/README"] {
        ambiguous(vfs.write(path, "x"), "write");
        ambiguous(vfs.append(path, "x"), "append");
        ambiguous(vfs.write_atomic(path, "x"), "write_atomic");
        ambiguous(vfs.remove_file(path), "remove_file");
        ambiguous(vfs.rename(path, "/elsewhere"), "rename from");
        ambiguous(vfs.rename("/plain", path), "rename to");
        ambiguous(vfs.rename(path, "/ReadMe"), "respell");
        ambiguous(vfs.copy("/plain", path).map(drop), "copy to");
    }
    ambiguous(vfs.remove_dir_all("/dir/data"), "remove_dir_all");
    ambiguous(vfs.rename("/dir/Data", "/dir/new"), "rename folder");
    ambiguous(vfs.rename("/dir", "/new"), "rename a folder that holds twins");
    ambiguous(vfs.rename("/dir", "/DIR"), "respell a folder that holds twins");
    assert!(overlay.changes().unwrap().is_empty());

    // Each is still readable by its name, and what has only one spelling can be changed.
    assert_eq!(read(&*overlay, "/Readme"), "first");
    assert_eq!(read(&*overlay, "/readme"), "second");
    vfs.write("/PLAIN", "edited").unwrap();
    vfs.remove_file("/dir/data/b").unwrap();
    overlay.commit(&*lower).unwrap();
    let mut expected = twins();
    expected.extend(tree(&[("/plain", "edited")]));
    expected.remove("/dir/data/b");
    assert_trees_eq(&expected, &snapshot(&*lower), "after commit");

    // Removing the folder above them concerns both, so nothing is ambiguous.
    vfs.remove_dir_all("/dir").unwrap();
    assert_eq!(listed(&*overlay, "/"), ["Readme", "plain", "readme"]);
}

#[test]
fn a_commit_that_would_change_both_twins_is_refused() {
    let lower: Arc<dyn FileSystem> = Arc::new(MemoryFs::new());
    populate(&*lower, &twins());
    // Not made through the overlay, so it had no say: a kept upper layer and a replayed whiteout.
    let upper = MemoryFs::new();
    populate(&upper, &tree(&[("/readme", "edited")]));
    let edited = OverlayFs::new(upper, lower.clone()).case_insensitive(true);
    let removed = OverlayFs::new(MemoryFs::new(), lower.clone()).case_insensitive(true);
    removed.hide(&p("/Readme"));
    for overlay in [edited, removed] {
        assert!(matches!(overlay.commit(&*lower), Err(VfsError::AmbiguousCase(_))));
        assert_trees_eq(&twins(), &snapshot(&*lower), "refused commit");
    }
}
