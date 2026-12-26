//! Bridge-level tests: exercise the `Host` callback logic against real
//! backends (`MemoryFs`, `OverlayFs`, `ReadOnlyFs`) without needing the WinFsp
//! driver installed.
//!
//! `Host` is the platform-independent heart of the crate — every WinFsp
//! callback funnels into it after `cb.rs` decodes raw pointers. Testing it
//! directly covers the semantics the kernel sees (case-insensitive
//! resolution, per-open handles, the attribute side-map, directory markers,
//! read-only enforcement) on any build host.

use std::io::Write;
use std::sync::Arc;

use openvfs::{FileSystem, MemoryFs, OpenOptions, OverlayFs, ReadOnlyFs, VPath};
use openvfs_winfsp::MountOptions;
use openvfs_winfsp::abi::DirInfoBuf;
use openvfs_winfsp::host::{CLEANUP_DELETE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, Handle, Host};
use openvfs_winfsp::status::{
    STATUS_DIRECTORY_NOT_EMPTY, STATUS_FILE_DELETED, STATUS_FILE_IS_A_DIRECTORY, STATUS_MEDIA_WRITE_PROTECTED,
    STATUS_NOT_A_DIRECTORY, STATUS_OBJECT_NAME_COLLISION, STATUS_OBJECT_NAME_NOT_FOUND,
};

const RW: u32 = 0xC000_0000; // GENERIC_READ | GENERIC_WRITE
const R: u32 = 0x8000_0000; // GENERIC_READ
const W: u32 = 0x4000_0000; // GENERIC_WRITE
const NORMAL_ATTRS: u32 = 0x80; // FILE_ATTRIBUTE_NORMAL

fn host_with(fs: impl FileSystem + 'static, opts: &MountOptions) -> Arc<Host> {
    Arc::new(Host::new(Arc::new(fs), opts).unwrap())
}

fn default_host() -> Arc<Host> {
    host_with(MemoryFs::new(), &MountOptions::default())
}

/// The UTF-16 name inside a filled `DirInfoBuf`.
fn buf_name(d: &DirInfoBuf) -> String {
    let n = ((d.info.size as usize) - 104) / 2;
    String::from_utf16_lossy(&d.name[..n])
}

/// Collects every name `read_directory` emits (buffer treated as unbounded).
fn dir_names(h: &Host, dir: &Handle) -> Vec<String> {
    let mut names = Vec::new();
    let mut emit = |d: &mut DirInfoBuf| -> bool {
        names.push(buf_name(d));
        true // always room for more
    };
    assert!(h.read_directory(dir, None, &mut emit).unwrap());
    names
}

#[test]
fn create_open_write_read_roundtrip() {
    let h = default_host();

    // Creating under a missing parent fails like a real FS.
    assert_eq!(
        h.create("\\docs\\note.txt", 0, RW, NORMAL_ATTRS).map(|_| ()).unwrap_err(),
        STATUS_OBJECT_NAME_NOT_FOUND
    );

    h.create("\\docs", FILE_DIRECTORY_FILE, RW, NORMAL_ATTRS).unwrap();
    let (fh, info) = h.create("\\docs\\note.txt", 0, RW, NORMAL_ATTRS).unwrap();
    assert_eq!(info.file_attributes & 0x20, 0x20); // ARCHIVE default
    assert_ne!(info.creation_time, 0);
    assert_ne!(info.index_number, 0);

    // Offset I/O through the handle.
    let (n, fi2) = h.write(&fh, b"hello world", 0, false, false).unwrap();
    assert_eq!(n, 11);
    assert_eq!(fi2.file_size, 11);

    let mut buf = [0u8; 64];
    let n = h.read(&fh, &mut buf, 6).unwrap();
    assert_eq!(&buf[..n], b"world");
    assert_eq!(h.get_file_info(&fh).unwrap().file_size, 11);
}

#[test]
fn windows_case_insensitive_resolution() {
    let h = default_host();
    h.create("\\Textures", FILE_DIRECTORY_FILE, RW, NORMAL_ATTRS).unwrap();
    h.create("\\Textures\\A.DDS", 0, RW, NORMAL_ATTRS).unwrap();

    // Different casing resolves to the real file.
    let (fh, _) = h.open("\\textures\\a.dds", 0, R).unwrap();
    let mut buf = [0u8; 8];
    assert_eq!(h.read(&fh, &mut buf, 0).unwrap(), 0);

    // Folded parent components resolve for creation too.
    h.create("\\textures\\B.dds", 0, RW, NORMAL_ATTRS).unwrap();

    // Directory listing preserves the stored casing.
    let (dir, _) = h.open("\\textures", FILE_DIRECTORY_FILE, R).unwrap();
    let names = dir_names(&h, &dir);
    assert!(names.iter().any(|n| n == "."), "{names:?}");
    assert!(names.iter().any(|n| n == ".."), "{names:?}");
    assert!(names.iter().any(|n| n == "A.DDS"), "{names:?}");
    assert!(names.iter().any(|n| n == "B.dds"), "{names:?}");
    assert!(!names.iter().any(|n| n == "a.dds"), "{names:?}");
}

#[test]
fn create_collisions_and_kind_mismatches() {
    let h = default_host();
    h.create("\\x", 0, RW, NORMAL_ATTRS).unwrap();
    // Case-folded collision is still a collision.
    assert_eq!(h.create("\\X", 0, RW, NORMAL_ATTRS).map(|_| ()).unwrap_err(), STATUS_OBJECT_NAME_COLLISION);

    h.create("\\d", FILE_DIRECTORY_FILE, RW, NORMAL_ATTRS).unwrap();
    // With neither flag the FSD is looking the name up: a directory is served as one.
    assert!(h.open("\\d", 0, R).unwrap().0.is_dir);
    assert_eq!(h.open("\\d", FILE_NON_DIRECTORY_FILE, R).map(|_| ()).unwrap_err(), STATUS_FILE_IS_A_DIRECTORY);
    assert_eq!(h.open("\\x", FILE_DIRECTORY_FILE, R).map(|_| ()).unwrap_err(), STATUS_NOT_A_DIRECTORY);
}

#[test]
fn rename_moves_handle_and_folds_target_parent() {
    let h = default_host();
    h.create("\\SRC", FILE_DIRECTORY_FILE, RW, NORMAL_ATTRS).unwrap();
    let (fh, _) = h.create("\\SRC\\f.bin", 0, RW, NORMAL_ATTRS).unwrap();

    // Rename into a differently-cased existing parent.
    h.rename(&fh, "\\src\\renamed.bin", false).unwrap();
    assert!(h.open("\\SRC\\renamed.BIN", 0, R).is_ok());

    // Collision without `replace` fails; with `replace` it succeeds.
    let (fh2, _) = h.create("\\src\\other.bin", 0, RW, NORMAL_ATTRS).unwrap();
    assert_eq!(h.rename(&fh2, "\\src\\renamed.bin", false).map(|_| ()).unwrap_err(), STATUS_OBJECT_NAME_COLLISION);
    h.rename(&fh2, "\\SRC\\Renamed.Bin", true).unwrap();
    assert!(h.open("\\src\\RENAMED.bin", 0, R).is_ok());
}

#[test]
fn delete_via_cleanup_flags() {
    let h = default_host();
    h.create("\\d", FILE_DIRECTORY_FILE, RW, NORMAL_ATTRS).unwrap();
    h.create("\\d\\f", 0, RW, NORMAL_ATTRS).unwrap();

    // A non-empty directory cannot be deleted.
    let (dirh, _) = h.open("\\d", FILE_DIRECTORY_FILE, R).unwrap();
    assert_eq!(h.can_delete(&dirh).map(|_| ()).unwrap_err(), STATUS_DIRECTORY_NOT_EMPTY);

    let (fh, _) = h.open("\\d\\f", 0, R).unwrap();
    h.can_delete(&fh).unwrap();
    h.cleanup(&fh, CLEANUP_DELETE); // the deferred delete
    assert_eq!(h.open("\\d\\f", 0, R).map(|_| ()).unwrap_err(), STATUS_OBJECT_NAME_NOT_FOUND);

    h.can_delete(&dirh).unwrap(); // now empty — allowed
}

#[test]
fn read_only_volume_rejects_writes() {
    let h = host_with(MemoryFs::new(), &MountOptions::default().read_only(true));
    assert_eq!(h.create("\\f", 0, RW, NORMAL_ATTRS).map(|_| ()).unwrap_err(), STATUS_MEDIA_WRITE_PROTECTED);
}

#[test]
fn read_only_backend_rejects_writes() {
    let h = host_with(ReadOnlyFs::new(MemoryFs::new()), &MountOptions::default());
    assert_eq!(h.create("\\f", 0, W, NORMAL_ATTRS).map(|_| ()).unwrap_err(), STATUS_MEDIA_WRITE_PROTECTED);
}

#[test]
fn set_basic_info_attributes_and_times_survive() {
    let h = default_host();
    let (fh, _) = h.create("\\f", 0, RW, NORMAL_ATTRS).unwrap();

    const HIDDEN: u32 = 0x2;
    let info = h.set_basic_info(&fh, HIDDEN, 0, 0, 0, 0).unwrap();
    assert_eq!(info.file_attributes & HIDDEN, HIDDEN);

    // The 0xFFFFFFFF sentinel leaves attributes (and 0 leaves times) alone.
    let info2 = h.set_basic_info(&fh, 0xFFFF_FFFF, 1_330_000_000_000_000_000, 0, 0, 0).unwrap();
    assert_eq!(info2.file_attributes & HIDDEN, HIDDEN);
    assert_eq!(info2.creation_time, 1_330_000_000_000_000_000);
}

#[test]
fn overwrite_and_set_file_size() {
    let h = default_host();
    let (fh, _) = h.create("\\f", 0, RW, NORMAL_ATTRS).unwrap();
    h.write(&fh, b"12345678", 0, false, false).unwrap();
    assert_eq!(h.set_file_size(&fh, 4, false).unwrap().file_size, 4);
    assert_eq!(h.overwrite(&fh, 0, false, 0).unwrap().file_size, 0);
}

#[test]
fn marker_resumes_directory_enumeration() {
    let h = default_host();
    for n in ["a", "b", "c", "d"] {
        h.create(&format!("\\{n}"), 0, RW, NORMAL_ATTRS).unwrap();
    }
    let (dir, _) = h.open("\\", FILE_DIRECTORY_FILE, R).unwrap();

    // First "page": pretend the caller's buffer only fits two records.
    let mut emitted = Vec::new();
    let mut emit = |d: &mut DirInfoBuf| -> bool {
        if emitted.len() == 2 {
            return false; // caller buffer full — stop here
        }
        emitted.push(buf_name(d));
        true
    };
    assert!(!h.read_directory(&dir, None, &mut emit).unwrap()); // not finished
    assert_eq!(emitted, [".", ".."]);

    // Resume after "a": folded order is ".", "..", a, b, c, d.
    let mut names = Vec::new();
    let mut emit = |d: &mut DirInfoBuf| -> bool {
        names.push(buf_name(d));
        true
    };
    assert!(h.read_directory(&dir, Some("a"), &mut emit).unwrap());
    assert_eq!(names, ["b", "c", "d"]);
}

#[test]
fn get_dir_info_by_name_folds() {
    let h = default_host();
    h.create("\\MiXeD.TxT", 0, RW, NORMAL_ATTRS).unwrap();
    let (dir, _) = h.open("\\", FILE_DIRECTORY_FILE, R).unwrap();
    let buf = h.get_dir_info_by_name(&dir, "mixed.txt").unwrap();
    assert_eq!(buf_name(&buf), "MiXeD.TxT");
}

#[test]
fn works_over_overlayfs() {
    let lower = MemoryFs::new();
    // Prep the lower layer through the `FileSystem` trait so ownership stays.
    lower.create_dir(&VPath::new("/lowerdir").unwrap()).unwrap();
    {
        let mut f = lower
            .open(&VPath::new("/lowerdir/base.txt").unwrap(), &OpenOptions::new().write(true).create(true))
            .unwrap();
        f.write_all(b"base data").unwrap();
    }
    let h = host_with(OverlayFs::new(MemoryFs::new(), lower), &MountOptions::default());

    let (fh, _) = h.open("\\LOWERDIR\\BASE.TXT", 0, R).unwrap();
    let mut buf = [0u8; 16];
    let n = h.read(&fh, &mut buf, 0).unwrap();
    assert_eq!(&buf[..n], b"base data");

    // Writes go to the upper layer transparently.
    h.create("\\lowerdir\\new.txt", 0, RW, NORMAL_ATTRS).unwrap();
}

#[test]
fn invalid_names_are_rejected() {
    let h = default_host();
    // `:` marks a named stream — unsupported, must not reach the backend.
    assert!(h.open("\\f:hidden", 0, R).is_err());
    assert!(h.create("\\f:hidden", 0, RW, NORMAL_ATTRS).is_err());
}

/// Reads a whole directory the way the kernel does: `page` records at a time, each request
/// resuming after the last name of the one before.
fn paged_names(h: &Host, dir: &Handle, page: usize) -> Vec<String> {
    let mut names = Vec::new();
    let mut marker: Option<String> = None;
    loop {
        let mut taken = 0;
        let mut last = None;
        let mut emit = |d: &mut DirInfoBuf| -> bool {
            let name = buf_name(d);
            names.push(name.clone());
            last = Some(name);
            taken += 1;
            taken < page
        };
        if h.read_directory(dir, marker.as_deref(), &mut emit).unwrap() {
            return names;
        }
        marker = last;
    }
}

#[test]
fn a_paged_scan_lists_every_entry_once_in_order() {
    let h = default_host();
    for i in 0..100 {
        h.create(&format!("\\f{i:03}.dds"), 0, RW, NORMAL_ATTRS).unwrap();
    }
    let (dir, _) = h.open("\\", FILE_DIRECTORY_FILE, R).unwrap();
    let whole = dir_names(&h, &dir);
    assert_eq!(whole.len(), 102);
    for page in [1, 2, 7, 30, 101, 500] {
        assert_eq!(paged_names(&h, &dir, page), whole, "{page} records per request");
    }
}

#[test]
fn resuming_after_a_name_that_sorts_before_the_dots_does_not_repeat_them() {
    let h = default_host();
    for n in ["$first", "a", "b"] {
        h.create(&format!("\\{n}"), 0, RW, NORMAL_ATTRS).unwrap();
    }
    let (dir, _) = h.open("\\", FILE_DIRECTORY_FILE, R).unwrap();
    let mut names = Vec::new();
    let mut emit = |d: &mut DirInfoBuf| -> bool {
        names.push(buf_name(d));
        true
    };
    assert!(h.read_directory(&dir, Some("$first"), &mut emit).unwrap());
    assert_eq!(names, ["a", "b"]);
}

#[test]
fn a_scan_that_starts_over_sees_what_changed_since() {
    let h = default_host();
    h.create("\\a", 0, RW, NORMAL_ATTRS).unwrap();
    let (dir, _) = h.open("\\", FILE_DIRECTORY_FILE, R).unwrap();
    assert_eq!(dir_names(&h, &dir), [".", "..", "a"]);
    h.create("\\b", 0, RW, NORMAL_ATTRS).unwrap();
    assert_eq!(dir_names(&h, &dir), [".", "..", "a", "b"], "no marker means a new scan");
}

/// A lower layer that ignores case the way NTFS does: every spelling of a
/// path reaches the same file (stored lowercased).
struct NtfsLike(MemoryFs);

fn lower_case(p: &VPath) -> VPath {
    VPath::new(p.as_str().to_lowercase()).unwrap()
}

impl FileSystem for NtfsLike {
    fn metadata(&self, path: &VPath) -> openvfs::Result<openvfs::Metadata> {
        self.0.metadata(&lower_case(path))
    }
    fn read_dir(&self, path: &VPath) -> openvfs::Result<Vec<openvfs::DirEntry>> {
        self.0.read_dir(&lower_case(path))
    }
    fn create_dir(&self, path: &VPath) -> openvfs::Result<()> {
        self.0.create_dir(&lower_case(path))
    }
    fn remove_file(&self, path: &VPath) -> openvfs::Result<()> {
        self.0.remove_file(&lower_case(path))
    }
    fn remove_dir(&self, path: &VPath) -> openvfs::Result<()> {
        self.0.remove_dir(&lower_case(path))
    }
    fn rename(&self, from: &VPath, to: &VPath) -> openvfs::Result<()> {
        self.0.rename(&lower_case(from), &lower_case(to))
    }
    fn open(&self, path: &VPath, options: &OpenOptions) -> openvfs::Result<Box<dyn openvfs::VfsFile>> {
        self.0.open(&lower_case(path), options)
    }
}

/// xEdit saving over a game file: `Update.esm` is in the lower layer. It writes
/// `Update.esm.save.<time>` (upper), moves the original into a backup folder,
/// then renames the save to `Update.esm` — and Windows may spell the folder
/// differently (`\DATA\`) than the whiteout left by the first move.
fn save_over_lower_file(case_insensitive: bool) -> Result<Vec<u8>, i32> {
    let lower = NtfsLike(MemoryFs::new());
    lower.create_dir(&VPath::new("/Data").unwrap()).unwrap();
    {
        let mut f =
            lower.open(&VPath::new("/Data/Update.esm").unwrap(), &OpenOptions::new().write(true).create(true)).unwrap();
        f.write_all(b"dirty").unwrap();
    }
    let overlay = OverlayFs::new(MemoryFs::new(), lower).case_insensitive(case_insensitive);
    let h = host_with(overlay, &MountOptions::default());

    let (save, _) = h.create("\\Data\\Update.esm.save.1", 0, RW, NORMAL_ATTRS).unwrap();
    h.write(&save, b"clean", 0, false, false).unwrap();
    h.cleanup(&save, 0);
    h.create("\\Data\\Backups", FILE_DIRECTORY_FILE, RW, NORMAL_ATTRS).unwrap();

    let (orig, _) = h.open("\\Data\\Update.esm", 0, RW).unwrap();
    h.rename(&orig, "\\Data\\Backups\\Update.esm.backup.1", false).unwrap();
    h.cleanup(&orig, 0);

    let (save, _) = h.open("\\Data\\Update.esm.save.1", 0, RW).unwrap();
    h.rename(&save, "\\DATA\\Update.esm", false)?;
    h.cleanup(&save, 0);

    let (fh, _) = h.open("\\Data\\Update.esm", 0, R).unwrap();
    let mut buf = [0u8; 16];
    let n = h.read(&fh, &mut buf, 0).unwrap();
    Ok(buf[..n].to_vec())
}

#[test]
fn saving_over_a_lower_file_via_backup_and_rename() {
    // Case-sensitive whiteouts let `\DATA\Update.esm` reach the moved original.
    assert_eq!(save_over_lower_file(false), Err(STATUS_OBJECT_NAME_COLLISION));
    assert_eq!(save_over_lower_file(true).unwrap(), b"clean");
}

/// `FILE_WRITE_ATTRIBUTES | SYNCHRONIZE`, what `attrib` asks for.
const WRITE_ATTRS: u32 = 0x0010_0100;
const DELETE: u32 = 0x0001_0000;
const READONLY: u32 = 0x1;
const INVALID: u32 = u32::MAX;

#[test]
fn read_only_can_be_set_and_cleared_again() {
    let h = default_host();
    let (fh, info) = h.create("\\f", 0, RW, READONLY).unwrap();
    assert_ne!(info.file_attributes & READONLY, 0);
    // The handle that created it still writes and sizes it.
    h.write(&fh, b"data", 0, false, false).unwrap();
    h.set_file_size(&fh, 2, false).unwrap();
    assert!(h.open("\\f", 0, W).is_err(), "no new writer");

    let (attrs, _) = h.open("\\f", 0, WRITE_ATTRS).unwrap();
    let cleared = h.set_basic_info(&attrs, NORMAL_ATTRS, 0, 0, 0, 0).unwrap();
    assert_eq!(cleared.file_attributes & READONLY, 0);
    h.open("\\f", 0, W).unwrap();
    let (doomed, _) = h.open("\\f", 0, DELETE).unwrap();
    h.set_delete(&doomed, true).unwrap();
    h.cleanup(&doomed, CLEANUP_DELETE);
    assert!(h.get_security_by_name("\\f").is_err());
}

#[test]
fn a_file_read_only_on_disk_can_be_deleted_after_clearing_it() {
    let dir = std::env::temp_dir().join(format!("openvfs-winfsp-ro-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let file = dir.join("locked");
    std::fs::write(&file, b"x").unwrap();
    let mut perms = std::fs::metadata(&file).unwrap().permissions();
    perms.set_readonly(true);
    std::fs::set_permissions(&file, perms).unwrap();
    let h = host_with(openvfs::PhysicalFs::new(&dir).unwrap(), &MountOptions::default());

    assert_ne!(h.get_security_by_name("\\locked").unwrap() & READONLY, 0);
    let (attrs, _) = h.open("\\locked", 0, WRITE_ATTRS).unwrap();
    // Changing only the times leaves it read-only.
    assert_ne!(h.set_basic_info(&attrs, INVALID, 1, 0, 0, 0).unwrap().file_attributes & READONLY, 0);
    h.set_basic_info(&attrs, NORMAL_ATTRS, 0, 0, 0, 0).unwrap();
    let (doomed, _) = h.open("\\locked", 0, DELETE).unwrap();
    h.set_delete(&doomed, true).unwrap();
    h.cleanup(&doomed, CLEANUP_DELETE);
    assert!(!file.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn replacing_under_another_spelling_replaces_the_file() {
    let h = default_host();
    let (old, _) = h.create("\\settings.ini", 0, RW, NORMAL_ATTRS).unwrap();
    h.write(&old, b"OLD", 0, false, false).unwrap();
    let (tmp, _) = h.create("\\settings.tmp", 0, RW, NORMAL_ATTRS).unwrap();
    h.write(&tmp, b"NEW", 0, false, false).unwrap();
    h.rename(&tmp, "\\Settings.ini", true).unwrap();

    let (root, _) = h.open("\\", FILE_DIRECTORY_FILE, R).unwrap();
    assert_eq!(dir_names(&h, &root), [".", "..", "settings.ini"]);
    let (now, _) = h.open("\\SETTINGS.INI", 0, R).unwrap();
    let mut buf = [0u8; 8];
    let n = h.read(&now, &mut buf, 0).unwrap();
    assert_eq!(&buf[..n], b"NEW");

    // A change of case alone is a rename, not a collision with itself.
    h.rename(&now, "\\SETTINGS.ini", false).unwrap();
    let (root, _) = h.open("\\", FILE_DIRECTORY_FILE, R).unwrap();
    assert_eq!(dir_names(&h, &root), [".", "..", "SETTINGS.ini"]);
}

#[test]
fn layers_spelled_differently_are_listed_once() {
    let layer = |dir: &str, file: &str| {
        let fs = MemoryFs::new();
        fs.create_dir(&VPath::new(dir).unwrap()).unwrap();
        fs.open(&VPath::new(format!("{dir}/{file}")).unwrap(), &OpenOptions::new().write(true).create(true)).unwrap();
        Arc::new(fs) as Arc<dyn FileSystem>
    };
    let overlay = OverlayFs::with_layers(Arc::new(MemoryFs::new()), vec![layer("/Data", "a"), layer("/data", "b")]);
    let h = host_with(overlay, &MountOptions::default());
    let (root, _) = h.open("\\", FILE_DIRECTORY_FILE, R).unwrap();
    let names = dir_names(&h, &root);
    assert_eq!(names.len(), 3, "{names:?}");
}

const FILE_RW: u32 = 0x0012_019F; // what the driver makes of GENERIC_READ | GENERIC_WRITE

fn put(h: &Host, name: &str, contents: &[u8]) {
    let (f, _) = h.create(name, 0, FILE_RW, NORMAL_ATTRS).unwrap();
    h.write(&f, contents, 0, false, false).unwrap();
    h.cleanup(&f, 0);
}

fn get(h: &Host, name: &str) -> String {
    let (f, info) = h.open(name, 0, R).unwrap();
    let mut buf = vec![0; info.file_size as usize];
    let n = h.read(&f, &mut buf, 0).unwrap();
    String::from_utf8(buf[..n].to_vec()).unwrap()
}

#[test]
fn every_open_handle_follows_a_rename() {
    let h = default_host();
    put(&h, "\\app.log", b"OLD");
    let (reader, _) = h.open("\\app.log", 0, R).unwrap();
    let (writer, _) = h.open("\\app.log", 0, FILE_RW).unwrap();
    let (mover, _) = h.open("\\app.log", 0, DELETE).unwrap();
    h.rename(&mover, "\\app.log.1", false).unwrap();

    assert_eq!(h.get_file_info(&reader).unwrap().file_size, 3);
    let (n, info) = h.write(&writer, b"rotated", 0, false, false).unwrap();
    assert_eq!((n, info.file_size), (7, 7));
    assert_eq!(get(&h, "\\app.log.1"), "rotated");

    // The program starts a new log and deletes the old one. The driver asks for
    // that on the last handle to close, whichever it is.
    put(&h, "\\app.log", b"NEW");
    h.set_delete(&reader, true).unwrap();
    h.cleanup(&reader, CLEANUP_DELETE);
    assert_eq!(get(&h, "\\app.log"), "NEW");
    assert_eq!(h.open("\\app.log.1", 0, R).map(drop).unwrap_err(), STATUS_OBJECT_NAME_NOT_FOUND);
}

#[test]
fn handles_on_a_deleted_or_replaced_file_leave_its_successor_alone() {
    for replace in [false, true] {
        let h = default_host();
        put(&h, "\\f", b"old");
        put(&h, "\\g", b"new");
        let (orphan, _) = h.open("\\f", 0, FILE_RW).unwrap();
        if replace {
            let (g, _) = h.open("\\g", 0, DELETE).unwrap();
            h.rename(&g, "\\f", true).unwrap();
        } else {
            let (f, _) = h.open("\\f", 0, DELETE).unwrap();
            h.cleanup(&f, CLEANUP_DELETE);
            put(&h, "\\f", b"new");
        }
        // It still works on what it has open, and says so.
        let (n, info) = h.write(&orphan, b"older", 0, false, false).unwrap();
        assert_eq!((n, info.file_size), (5, 5), "replace: {replace}");
        assert_eq!(h.set_file_size(&orphan, 2, false).unwrap().file_size, 2);
        assert_eq!(h.set_delete(&orphan, true).unwrap_err(), STATUS_FILE_DELETED);
        assert_eq!(h.rename(&orphan, "\\h", false).unwrap_err(), STATUS_FILE_DELETED);
        h.cleanup(&orphan, CLEANUP_DELETE);
        assert_eq!(get(&h, "\\f"), "new", "replace: {replace}");
    }
}

#[test]
fn files_open_below_a_folder_follow_its_rename() {
    let lower = MemoryFs::new();
    lower.create_dir(&VPath::new("/dir").unwrap()).unwrap();
    for name in ["/dir/log", "/dir/other"] {
        let options = OpenOptions::new().write(true).create(true);
        lower.open(&VPath::new(name).unwrap(), &options).unwrap().write_all(b"1").unwrap();
    }
    // The overlay moves the folder by copying it.
    let h = host_with(OverlayFs::new(MemoryFs::new(), lower), &MountOptions::default());
    let (log, _) = h.open("\\dir\\log", 0, FILE_RW).unwrap();
    h.write(&log, b"2", 1, false, false).unwrap();
    let (dir, _) = h.open("\\dir", FILE_DIRECTORY_FILE, DELETE).unwrap();
    h.rename(&dir, "\\moved", false).unwrap();
    assert_eq!(h.write(&log, b"3", 2, false, false).unwrap().1.file_size, 3);
    assert_eq!(get(&h, "\\moved\\log"), "123");

    h.create("\\dir", FILE_DIRECTORY_FILE, FILE_RW, NORMAL_ATTRS).unwrap();
    put(&h, "\\dir\\log", b"another");
    h.cleanup(&log, CLEANUP_DELETE);
    assert_eq!(get(&h, "\\dir\\log"), "another");
    assert!(h.open("\\moved\\log", 0, R).is_err());
}
