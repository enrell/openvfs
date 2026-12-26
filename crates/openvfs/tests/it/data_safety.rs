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
