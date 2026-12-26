//! Mounts real FUSE views in temporary folders and drives them with `std::fs`.
//! Skipped (with a note) where FUSE is unavailable, e.g. in containers.

#![cfg(target_os = "linux")]

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use openvfs::{
    CaseFoldFs, DirEntry, FileSystem, MemoryFs, Metadata, OpenOptions, OverlayFs, PhysicalFs, VPath, VfsError, VfsFile,
};
use openvfs_fuse::{Error, Mount, MountOptions};

/// A temporary folder removed on drop.
struct Temp(PathBuf);

impl Temp {
    fn new(tag: &str) -> Self {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "openvfs-fuse-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fuse() -> bool {
    let ok = Mount::is_available();
    if !ok {
        eprintln!("FUSE unavailable here (no /dev/fuse or fusermount3): skipping");
    }
    ok
}

fn names(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> =
        fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    out.sort();
    out
}

fn put(root: &Path, rel: &str, contents: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, contents).unwrap();
}

#[test]
fn a_host_folder_reads_and_writes_through_the_mount() {
    if !fuse() {
        return;
    }
    let (backing, point) = (Temp::new("backing"), Temp::new("point"));
    put(backing.path(), "docs/readme.txt", "hello");
    let mount = Mount::mount(PhysicalFs::new(backing.path()).unwrap(), point.path(), MountOptions::default()).unwrap();
    let view = mount.mountpoint().to_path_buf();

    assert_eq!(fs::read_to_string(view.join("docs/readme.txt")).unwrap(), "hello");
    assert!(fs::metadata(view.join("docs/README.txt")).is_err(), "case-sensitive by default");

    // create, append, overwrite in place, truncate, extend
    fs::write(view.join("docs/new.txt"), "abc").unwrap();
    fs::OpenOptions::new().append(true).open(view.join("docs/new.txt")).unwrap().write_all(b"def").unwrap();
    let mut f = fs::OpenOptions::new().read(true).write(true).open(view.join("docs/new.txt")).unwrap();
    f.seek(SeekFrom::Start(1)).unwrap();
    f.write_all(b"X").unwrap();
    f.set_len(4).unwrap();
    f.seek(SeekFrom::Start(0)).unwrap();
    let mut s = String::new();
    f.read_to_string(&mut s).unwrap();
    assert_eq!(s, "aXcd");
    f.set_len(6).unwrap();
    drop(f);
    assert_eq!(fs::read(view.join("docs/new.txt")).unwrap(), b"aXcd\0\0");
    assert_eq!(fs::metadata(view.join("docs/new.txt")).unwrap().len(), 6);

    // directories, renames, removal
    fs::create_dir(view.join("saves")).unwrap();
    assert!(fs::create_dir(view.join("saves")).is_err());
    fs::rename(view.join("docs/new.txt"), view.join("saves/slot1.ess")).unwrap();
    fs::write(view.join("saves/slot2.ess"), "two").unwrap();
    fs::rename(view.join("saves/slot2.ess"), view.join("saves/slot1.ess")).unwrap(); // replaces
    assert_eq!(names(&view.join("saves")), ["slot1.ess"]);
    assert_eq!(fs::read_to_string(view.join("saves/slot1.ess")).unwrap(), "two");
    fs::rename(view.join("saves"), view.join("Saves")).unwrap();
    assert_eq!(names(&view), ["Saves", "docs"]);
    let err = fs::remove_dir(view.join("Saves")).unwrap_err();
    assert_eq!(err.raw_os_error(), Some(39), "ENOTEMPTY, got {err}");
    fs::remove_file(view.join("Saves/slot1.ess")).unwrap();
    fs::remove_dir(view.join("Saves")).unwrap();
    assert!(fs::remove_file(view.join("docs")).is_err());

    // times and permissions round-trip for the mount's lifetime
    let when = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    fs::File::options().write(true).open(view.join("docs/readme.txt")).unwrap().set_modified(when).unwrap();
    assert_eq!(fs::metadata(view.join("docs/readme.txt")).unwrap().modified().unwrap(), when);
    fs::set_permissions(view.join("docs/readme.txt"), fs::Permissions::from_mode(0o444)).unwrap();
    assert_eq!(fs::metadata(view.join("docs/readme.txt")).unwrap().mode() & 0o777, 0o444);
    assert_eq!(fs::metadata(view.join("docs")).unwrap().mode() & 0o777, 0o755);
    assert_eq!(fs::metadata(view.join("docs")).unwrap().uid(), fs::metadata(backing.path()).unwrap().uid());

    mount.unmount().unwrap();
    assert!(names(point.path()).is_empty(), "the mount point is a plain empty folder again");
    assert_eq!(names(&backing.path().join("docs")), ["readme.txt"]);
    assert_eq!(fs::read_to_string(backing.path().join("docs/readme.txt")).unwrap(), "hello");
}

/// Two mods spelling `Data/Textures` differently, over a game folder, with a
/// writable overwrite folder: the shape a mod manager mounts for a game
/// running under Wine.
#[test]
fn layers_merge_ignoring_case_and_writes_land_in_the_upper() {
    if !fuse() {
        return;
    }
    let (upper, mod_a, mod_b, game, point) =
        (Temp::new("upper"), Temp::new("mod-a"), Temp::new("mod-b"), Temp::new("game"), Temp::new("point"));
    put(mod_a.path(), "Data/textures/a.dds", "a");
    put(mod_b.path(), "Data/Textures/b.dds", "b");
    put(game.path(), "DATA/Skyrim.esm", "master");
    put(game.path(), "SkyrimSE.exe", "MZ");

    let layer =
        |d: &Temp| -> Arc<dyn FileSystem> { Arc::new(CaseFoldFs::new(PhysicalFs::read_only(d.path()).unwrap())) };
    let overlay = OverlayFs::with_layers(
        Arc::new(CaseFoldFs::new(PhysicalFs::new(upper.path()).unwrap())),
        vec![layer(&mod_a), layer(&mod_b), layer(&game)],
    )
    .case_insensitive(true);
    let mount = Mount::mount(overlay, point.path(), MountOptions::default().case_insensitive(true)).unwrap();
    let view = mount.mountpoint().to_path_buf();

    assert_eq!(fs::read_to_string(view.join("Data/TEXTURES/a.dds")).unwrap(), "a");
    assert_eq!(fs::read_to_string(view.join("data/textures/b.dds")).unwrap(), "b");
    assert_eq!(fs::read_to_string(view.join("data/skyrim.ESM")).unwrap(), "master");
    let root = names(&view);
    assert_eq!(root.len(), 2, "one Data folder whatever the layers call it: {root:?}");
    let data = root.iter().find(|n| n.eq_ignore_ascii_case("data")).unwrap();
    let in_data = names(&view.join(data));
    assert_eq!(in_data.iter().filter(|n| n.eq_ignore_ascii_case("textures")).count(), 1, "{in_data:?}");
    let mut textures = names(&view.join("data/textures"));
    textures.sort();
    assert_eq!(textures, ["a.dds", "b.dds"]);
    assert_eq!(
        fs::metadata(view.join("Data/Textures")).unwrap().ino(),
        fs::metadata(view.join("data/TEXTURES")).unwrap().ino(),
        "every spelling is one inode"
    );

    // Opening a lower file read-write without writing copies nothing up.
    let mut f = fs::OpenOptions::new().read(true).write(true).open(view.join("data/Skyrim.esm")).unwrap();
    let mut s = String::new();
    f.read_to_string(&mut s).unwrap();
    drop(f);
    assert!(names(upper.path()).is_empty(), "nothing was written: {:?}", names(upper.path()));

    // New files and changed lower files land in the upper layer only.
    fs::write(view.join("DATA/TEXTURES/new.dds"), "new").unwrap();
    fs::OpenOptions::new().append(true).open(view.join("data/skyrim.esm")).unwrap().write_all(b"+").unwrap();
    assert_eq!(fs::read_to_string(view.join("Data/Skyrim.esm")).unwrap(), "master+");
    fs::create_dir_all(view.join("data/SKSE/Plugins")).unwrap();
    fs::write(view.join("Data/skse/plugins/x.ini"), "[x]").unwrap();
    drop(mount);

    assert_eq!(fs::read_to_string(game.path().join("DATA/Skyrim.esm")).unwrap(), "master", "lower untouched");
    assert!(
        !mod_a.path().join("Data/textures/new.dds").exists() && !mod_b.path().join("Data/Textures/new.dds").exists()
    );
    let upper_files: Vec<String> = walk(upper.path());
    assert_eq!(upper_files.len(), 3, "{upper_files:?}");
    assert!(upper_files.iter().any(|f| f.eq_ignore_ascii_case("data/textures/new.dds")), "{upper_files:?}");
    assert!(upper_files.iter().any(|f| f.eq_ignore_ascii_case("data/skyrim.esm")), "{upper_files:?}");
    assert!(upper_files.iter().any(|f| f.eq_ignore_ascii_case("data/skse/plugins/x.ini")), "{upper_files:?}");
}

#[test]
fn case_only_renames_and_removals_by_another_spelling() {
    if !fuse() {
        return;
    }
    let (backing, point) = (Temp::new("ci-backing"), Temp::new("ci-point"));
    put(backing.path(), "Meshes/armor.nif", "nif");
    let fs_ = CaseFoldFs::new(PhysicalFs::new(backing.path()).unwrap());
    let mount = Mount::mount(fs_, point.path(), MountOptions::default().case_insensitive(true)).unwrap();
    let view = mount.mountpoint().to_path_buf();
    // Every spelling is one inode, so the kernel sees a rename onto the same
    // file and does nothing (POSIX). Changing case takes a detour.
    fs::rename(view.join("meshes/ARMOR.nif"), view.join("MESHES/Armor.NIF")).unwrap();
    assert_eq!(names(&view.join("meshes")), ["armor.nif"]);
    fs::rename(view.join("meshes/ARMOR.nif"), view.join("meshes/tmp")).unwrap();
    fs::rename(view.join("meshes/tmp"), view.join("MESHES/Armor.NIF")).unwrap();
    assert_eq!(names(&view.join("meshes")), ["Armor.NIF"]);
    fs::write(view.join("meshes/other.nif"), "o").unwrap();
    let err = fs::create_dir(view.join("MESHES")).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    fs::remove_file(view.join("MESHES/OTHER.NIF")).unwrap();
    assert_eq!(names(&view.join("Meshes")), ["Armor.NIF"]);
    drop(mount);
    assert_eq!(names(&backing.path().join("Meshes")), ["Armor.NIF"]);
}

#[test]
fn append_writes_at_the_end_wherever_the_cursor_is() {
    if !fuse() {
        return;
    }
    let (backing, point) = (Temp::new("append-backing"), Temp::new("append-point"));
    put(backing.path(), "old.log", "one");
    let mount = Mount::mount(PhysicalFs::new(backing.path()).unwrap(), point.path(), MountOptions::default()).unwrap();
    let view = mount.mountpoint().to_path_buf();

    // Both ways a handle comes to be: creating the file, and opening one.
    for name in ["new.log", "old.log"] {
        let mut f = fs::OpenOptions::new().read(true).append(true).create(true).open(view.join(name)).unwrap();
        f.write_all(b"+two").unwrap();
        f.seek(SeekFrom::Start(0)).unwrap();
        f.write_all(b"+three").unwrap();
        let before = fs::read_to_string(view.join(name)).unwrap();
        assert!(before.ends_with("+two+three"), "{name}: {before:?}");
        f.set_len(0).unwrap(); // rotated in place
        f.write_all(b"after").unwrap();
        assert_eq!(fs::read(view.join(name)).unwrap(), b"after", "{name}");
    }
}

#[test]
fn a_reader_opened_before_a_copy_up_sees_the_writes() {
    if !fuse() {
        return;
    }
    let (upper, lower, point) = (Temp::new("stale-upper"), Temp::new("stale-lower"), Temp::new("stale-point"));
    // Larger than the kernel reads ahead, so the tail is not cached at open.
    let body = "a".repeat(1 << 20);
    for name in ["written", "truncated", "recreated", "dir/moved"] {
        put(lower.path(), name, &body);
    }
    let overlay =
        OverlayFs::new(PhysicalFs::new(upper.path()).unwrap(), Arc::new(PhysicalFs::new(lower.path()).unwrap()));
    let mount = Mount::mount(overlay, point.path(), MountOptions::default()).unwrap();
    let view = mount.mountpoint().to_path_buf();
    let tail = |f: &mut fs::File| {
        let mut buf = [0; 3];
        f.seek(SeekFrom::Start((1 << 20) - 3)).unwrap();
        f.read_exact(&mut buf).unwrap();
        buf
    };
    let overwrite_tail = |path: PathBuf| {
        let mut f = fs::OpenOptions::new().write(true).open(path).unwrap();
        f.seek(SeekFrom::Start((1 << 20) - 3)).unwrap();
        f.write_all(b"new").unwrap();
    };

    let mut reader = fs::File::open(view.join("written")).unwrap();
    overwrite_tail(view.join("written"));
    assert_eq!(&tail(&mut reader), b"new");

    let mut reader = fs::File::open(view.join("truncated")).unwrap();
    fs::write(view.join("truncated"), format!("{}new", "b".repeat((1 << 20) - 3))).unwrap();
    assert_eq!(&tail(&mut reader), b"new");

    let mut reader = fs::File::open(view.join("recreated")).unwrap();
    let mut writer =
        fs::OpenOptions::new().write(true).create(true).truncate(false).open(view.join("recreated")).unwrap();
    writer.seek(SeekFrom::Start((1 << 20) - 3)).unwrap();
    writer.write_all(b"new").unwrap();
    assert_eq!(&tail(&mut reader), b"new");

    // A folder that moves takes its open files with it, readers and writers.
    let mut writer = fs::OpenOptions::new().write(true).open(view.join("dir/moved")).unwrap();
    writer.write_all(b"1").unwrap();
    fs::rename(view.join("dir"), view.join("dir2")).unwrap();
    writer.write_all(b"2").unwrap();
    drop(writer);
    assert!(fs::read_to_string(view.join("dir2/moved")).unwrap().starts_with("12a"));
}

/// A read-only layer that takes its time to open a file.
struct SlowOpens(MemoryFs);

impl FileSystem for SlowOpens {
    fn metadata(&self, path: &VPath) -> openvfs::Result<Metadata> {
        self.0.metadata(path)
    }
    fn read_dir(&self, path: &VPath) -> openvfs::Result<Vec<DirEntry>> {
        self.0.read_dir(path)
    }
    fn create_dir(&self, path: &VPath) -> openvfs::Result<()> {
        Err(VfsError::ReadOnly(path.clone()))
    }
    fn remove_file(&self, path: &VPath) -> openvfs::Result<()> {
        Err(VfsError::ReadOnly(path.clone()))
    }
    fn remove_dir(&self, path: &VPath) -> openvfs::Result<()> {
        Err(VfsError::ReadOnly(path.clone()))
    }
    fn rename(&self, from: &VPath, _to: &VPath) -> openvfs::Result<()> {
        Err(VfsError::ReadOnly(from.clone()))
    }
    fn open(&self, path: &VPath, options: &OpenOptions) -> openvfs::Result<Box<dyn VfsFile>> {
        std::thread::sleep(Duration::from_millis(30));
        self.0.open(path, options)
    }
}

#[test]
fn writes_made_while_their_folder_moves_are_kept() {
    use std::os::unix::fs::FileExt;
    use std::sync::atomic::{AtomicBool, Ordering};

    if !fuse() {
        return;
    }
    let lower = MemoryFs::new();
    lower.create_dir(&VPath::new("/d").unwrap()).unwrap();
    // The log is copied first; the others keep the rename busy for a while.
    for name in std::iter::once("a.log".to_owned()).chain((0..10).map(|i| format!("b{i}"))) {
        let path = VPath::new(format!("/d/{name}")).unwrap();
        lower.open(&path, &OpenOptions::new().write(true).create(true)).unwrap().write_all(b"----\n").unwrap();
    }
    let point = Temp::new("moving-point");
    let overlay = Arc::new(OverlayFs::new(MemoryFs::new(), SlowOpens(lower)));
    let mount = Mount::mount_arc(overlay.clone(), point.path(), MountOptions::default()).unwrap();
    let view = mount.mountpoint().to_path_buf();
    let log = fs::OpenOptions::new().write(true).open(view.join("d/a.log")).unwrap();
    log.write_all_at(b"0000\n", 0).unwrap();

    let moved = AtomicBool::new(false);
    let mut expected = String::from("0000\n");
    std::thread::scope(|s| {
        s.spawn(|| {
            fs::rename(view.join("d"), view.join("e")).unwrap();
            moved.store(true, Ordering::SeqCst);
        });
        let mut after = 0;
        while after < 3 {
            after += u32::from(moved.load(Ordering::SeqCst));
            let record = format!("{:04}\n", expected.len() / 5);
            log.write_all_at(record.as_bytes(), expected.len() as u64).unwrap();
            expected += &record;
            std::thread::sleep(Duration::from_millis(2));
        }
    });
    drop(log);
    assert_eq!(fs::read_to_string(view.join("e/a.log")).unwrap(), expected);
    mount.unmount().unwrap();
    let mut kept = String::new();
    let path = VPath::new("/e/a.log").unwrap();
    overlay.open(&path, &OpenOptions::reading()).unwrap().read_to_string(&mut kept).unwrap();
    assert_eq!(kept, expected);
}

#[test]
fn unmounting_with_a_file_open_detaches_the_view() {
    if !fuse() {
        return;
    }
    let (backing, point) = (Temp::new("busy-backing"), Temp::new("busy-point"));
    put(backing.path(), "log.txt", "line");
    let mount = Mount::mount(PhysicalFs::new(backing.path()).unwrap(), point.path(), MountOptions::default()).unwrap();
    let mut held = fs::File::open(mount.mountpoint().join("log.txt")).unwrap();
    let result = mount.unmount_within(Duration::from_millis(300));
    assert!(matches!(result, Err(Error::Busy)), "{result:?}");
    assert!(names(point.path()).is_empty(), "the view left the mount point at once");
    let mut s = String::new();
    held.read_to_string(&mut s).unwrap();
    assert_eq!(s, "line", "an open file keeps working until it is closed");
}

#[test]
fn a_mount_point_that_is_a_file_is_refused() {
    if !fuse() {
        return;
    }
    let t = Temp::new("not-a-dir");
    let file = t.path().join("f");
    fs::write(&file, "").unwrap();
    let result = Mount::mount(openvfs::MemoryFs::new(), &file, MountOptions::default());
    assert!(matches!(result, Err(Error::InvalidMountPoint(_))), "{result:?}");
}

/// Every file below `root`, as `/`-separated relative paths.
fn walk(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for e in fs::read_dir(&dir).unwrap() {
            let e = e.unwrap();
            if e.file_type().unwrap().is_dir() {
                stack.push(e.path());
            } else {
                out.push(e.path().strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/"));
            }
        }
    }
    out.sort();
    out
}
