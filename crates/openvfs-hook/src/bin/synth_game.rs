//! `synth-game` — a stand-in "game" that exercises the Win32 file-API
//! surface the hook intercepts. It knows *nothing* about openvfs; it just
//! reads/writes/lists/deletes under a given root and prints `key=value`
//! lines so a test can diff behavior with and without the hook.
//!
//! Usage: `synth-game <root-dir> [--out <file>]`

#![deny(unsafe_op_in_unsafe_fn)]

use std::path::{Path, PathBuf};

fn main() {
    let mut args = std::env::args_os().skip(1);
    let Some(root) = args.next() else {
        eprintln!("usage: synth-game <root> [--out <file>]");
        std::process::exit(2);
    };
    let mut out_file: Option<PathBuf> = None;
    while let Some(a) = args.next() {
        if a == "--out" {
            out_file = args.next().map(PathBuf::from);
        }
    }
    let root = PathBuf::from(root);

    let mut lines: Vec<String> = Vec::new();
    run(&root, &mut lines);

    let text = lines.join("\n") + "\n";
    print!("{text}");
    if let Some(f) = out_file {
        let _ = std::fs::write(f, &text);
    }
}

fn rec(lines: &mut Vec<String>, key: &str, v: impl std::fmt::Display) {
    lines.push(format!("{key}={v}"));
}

fn read_to_s(p: &Path) -> String {
    match std::fs::read_to_string(p) {
        Ok(s) => s.trim().to_owned(),
        Err(e) => format!("err:{}", e.raw_os_error().unwrap_or(-1)),
    }
}

fn list_dir(p: &Path) -> String {
    match std::fs::read_dir(p) {
        Ok(rd) => {
            let mut names: Vec<String> = rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
            names.sort();
            names.join(",")
        }
        Err(e) => format!("err:{}", e.raw_os_error().unwrap_or(-1)),
    }
}

fn try_write(p: &Path, data: &str) -> String {
    match std::fs::write(p, data) {
        Ok(()) => "ok".into(),
        Err(e) => format!("err:{}", e.raw_os_error().unwrap_or(-1)),
    }
}

fn run(root: &Path, lines: &mut Vec<String>) {
    // -- reads through std::fs (CreateFileW + GetFileInformationByHandle) --
    rec(lines, "base", read_to_s(&root.join("base.txt")));
    rec(lines, "shared", read_to_s(&root.join("shared.txt")));
    rec(lines, "modonly", read_to_s(&root.join("mod_only.txt")));
    rec(lines, "missing", read_to_s(&root.join("does_not_exist.txt")));

    // -- enumeration: std::fs::read_dir (FindFirstFileExW) -----------------
    rec(lines, "list_std", list_dir(root));
    rec(lines, "list_sub", list_dir(&root.join("sub")));

    // -- enumeration: raw FindFirstFileW ----------------------------------
    rec(lines, "list_ff", find_files(root));

    // -- attributes --------------------------------------------------------
    rec(lines, "attr_shared", attrs(root.join("shared.txt")));
    rec(lines, "attr_missing", attrs(root.join("does_not_exist.txt")));

    // -- writes (overwrite capture) ---------------------------------------
    rec(lines, "write_new", try_write(&root.join("new_file.txt"), "created-by-game"));
    rec(lines, "write_over", try_write(&root.join("base_write.txt"), "modified-by-game"));
    rec(lines, "readback_new", read_to_s(&root.join("new_file.txt")));
    rec(lines, "readback_over", read_to_s(&root.join("base_write.txt")));

    // -- mkdir ------------------------------------------------------------
    rec(lines, "mkdir", create_dir(&root.join("newdir")));
    rec(lines, "mkdir_nested", try_write(&root.join("newdir").join("inner.txt"), "nested"));
    rec(lines, "mkdir_exist", create_dir(&root.join("sub")));

    // -- delete ------------------------------------------------------------
    rec(lines, "delete", delete_file(&root.join("to_delete.txt")));
    rec(lines, "deleted_still", root.join("to_delete.txt").exists());
    rec(lines, "delete_missing", delete_file(&root.join("does_not_exist.txt")));

    // -- rename / copy -----------------------------------------------------
    rec(lines, "rename", move_file(&root.join("rename_src.txt"), &root.join("renamed_dst.txt")));
    rec(lines, "renamed_read", read_to_s(&root.join("renamed_dst.txt")));
    rec(lines, "copy", copy_file(&root.join("base.txt"), &root.join("copied.txt")));
    rec(lines, "copied_read", read_to_s(&root.join("copied.txt")));

    // -- remove dir ---------------------------------------------------------
    let _ = create_dir(&root.join("emptydir"));
    rec(lines, "rmdir", remove_dir(&root.join("emptydir")));

    // -- set attributes ------------------------------------------------------
    rec(lines, "setattr", set_attrs(&root.join("base_write.txt"), 0x01)); // READONLY
    rec(lines, "setattr_back", set_attrs(&root.join("base_write.txt"), 0x80)); // NORMAL

    // -- operations that used to destroy data --------------------------------
    #[cfg(windows)]
    data_safety(root, lines);

    // -- relative path -------------------------------------------------------
    #[cfg(windows)]
    {
        let w = wide(root);
        // SAFETY: `w` is a NUL-terminated UTF-16 path buffer.
        if unsafe { windows_sys::Win32::System::Environment::SetCurrentDirectoryW(w.as_ptr()) } != 0 {
            rec(lines, "relative", read_to_s(Path::new("base.txt")));
            spellings(root, lines);
        } else {
            rec(lines, "relative", "err:setcwd");
        }
    }
}

// --- raw Win32 helpers (Windows-only; the whole program targets Windows) ----

#[cfg(windows)]
fn wide(p: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn find_files(dir: &Path) -> String {
    use windows_sys::Win32::Foundation::{GetLastError, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{FindClose, FindFirstFileW, FindNextFileW, WIN32_FIND_DATAW};

    let pat = dir.join("*");
    let pat_w = wide(&pat);
    let mut data = WIN32_FIND_DATAW::default();
    // SAFETY: `pat_w` is a NUL-terminated UTF-16 buffer; `data` out-buffer.
    let h = unsafe { FindFirstFileW(pat_w.as_ptr(), &mut data) };
    if h == INVALID_HANDLE_VALUE {
        return format!("err:{}", unsafe { GetLastError() });
    }
    let mut names = Vec::new();
    loop {
        let len = data.cFileName.iter().position(|&c| c == 0).unwrap_or(data.cFileName.len());
        names.push(String::from_utf16_lossy(&data.cFileName[..len]));
        // SAFETY: `h` is a valid find handle; `data` out-buffer.
        if unsafe { FindNextFileW(h, &mut data) } == 0 {
            break;
        }
    }
    // SAFETY: `h` valid.
    unsafe { FindClose(h) };
    names.sort();
    names.join(",")
}

#[cfg(windows)]
fn attrs(p: PathBuf) -> String {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Storage::FileSystem::GetFileAttributesW;
    let w = wide(&p);
    // SAFETY: `w` NUL-terminated.
    let v = unsafe { GetFileAttributesW(w.as_ptr()) };
    if v == u32::MAX { format!("err:{}", unsafe { GetLastError() }) } else { format!("{v:#x}") }
}

#[cfg(windows)]
fn create_dir(p: &Path) -> String {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;
    let w = wide(p);
    // SAFETY: `w` NUL-terminated; NULL security attrs.
    let ok = unsafe { CreateDirectoryW(w.as_ptr(), std::ptr::null()) };
    if ok != 0 { "ok".into() } else { format!("err:{}", unsafe { GetLastError() }) }
}

#[cfg(windows)]
fn delete_file(p: &Path) -> String {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Storage::FileSystem::DeleteFileW;
    let w = wide(p);
    // SAFETY: `w` NUL-terminated.
    let ok = unsafe { DeleteFileW(w.as_ptr()) };
    if ok != 0 { "ok".into() } else { format!("err:{}", unsafe { GetLastError() }) }
}

#[cfg(windows)]
fn move_file(src: &Path, dst: &Path) -> String {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Storage::FileSystem::MoveFileW;
    let (s, d) = (wide(src), wide(dst));
    // SAFETY: both buffers NUL-terminated.
    let ok = unsafe { MoveFileW(s.as_ptr(), d.as_ptr()) };
    if ok != 0 { "ok".into() } else { format!("err:{}", unsafe { GetLastError() }) }
}

#[cfg(windows)]
fn copy_file(src: &Path, dst: &Path) -> String {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Storage::FileSystem::CopyFileW;
    let (s, d) = (wide(src), wide(dst));
    // SAFETY: both buffers NUL-terminated.
    let ok = unsafe { CopyFileW(s.as_ptr(), d.as_ptr(), 0) };
    if ok != 0 { "ok".into() } else { format!("err:{}", unsafe { GetLastError() }) }
}

#[cfg(windows)]
fn remove_dir(p: &Path) -> String {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Storage::FileSystem::RemoveDirectoryW;
    let w = wide(p);
    // SAFETY: `w` NUL-terminated.
    let ok = unsafe { RemoveDirectoryW(w.as_ptr()) };
    if ok != 0 { "ok".into() } else { format!("err:{}", unsafe { GetLastError() }) }
}

#[cfg(windows)]
fn set_attrs(p: &Path, attrs: u32) -> String {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Storage::FileSystem::SetFileAttributesW;
    let w = wide(p);
    // SAFETY: `w` NUL-terminated.
    let ok = unsafe { SetFileAttributesW(w.as_ptr(), attrs) };
    if ok != 0 { "ok".into() } else { format!("err:{}", unsafe { GetLastError() }) }
}

/// Everything below `dir`, found with `FindFirstFileW`, keeping each search
/// open while its subfolders are searched.
#[cfg(windows)]
fn walk(dir: &Path, prefix: &str, found: &mut Vec<String>) {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FindClose, FindFirstFileW, FindNextFileW, WIN32_FIND_DATAW,
    };

    let pattern = wide(&dir.join("*"));
    let mut data = WIN32_FIND_DATAW::default();
    // SAFETY: `pattern` is NUL-terminated; `data` is the out-buffer.
    let h = unsafe { FindFirstFileW(pattern.as_ptr(), &mut data) };
    if h == INVALID_HANDLE_VALUE {
        return;
    }
    loop {
        let len = data.cFileName.iter().position(|&c| c == 0).unwrap_or(data.cFileName.len());
        let name = String::from_utf16_lossy(&data.cFileName[..len]);
        if name != "." && name != ".." {
            found.push(format!("{prefix}{name}"));
            if data.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
                walk(&dir.join(&name), &format!("{prefix}{name}/"), found);
            }
        }
        // SAFETY: `h` is a live search; `data` is the out-buffer.
        if unsafe { FindNextFileW(h, &mut data) } == 0 {
            break;
        }
    }
    // SAFETY: `h` is a live search.
    unsafe { FindClose(h) };
}

#[cfg(windows)]
fn last_error(ok: i32) -> String {
    // SAFETY: no preconditions.
    if ok != 0 { "ok".into() } else { format!("err:{}", unsafe { windows_sys::Win32::Foundation::GetLastError() }) }
}

#[cfg(windows)]
fn move_replacing(src: &Path, dst: &Path) -> String {
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MoveFileExW};
    let (s, d) = (wide(src), wide(dst));
    // SAFETY: both buffers are NUL-terminated.
    last_error(unsafe { MoveFileExW(s.as_ptr(), d.as_ptr(), MOVEFILE_REPLACE_EXISTING) })
}

/// Opens `path` to delete or rename it, and hands the handle to `act`.
#[cfg(windows)]
fn with_delete_handle(path: &Path, act: impl FnOnce(windows_sys::Win32::Foundation::HANDLE) -> i32) -> String {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::DELETE;
    match std::fs::OpenOptions::new().access_mode(DELETE).open(path) {
        Ok(file) => last_error(act(file.as_raw_handle())),
        Err(e) => format!("err:{}", e.raw_os_error().unwrap_or(-1)),
    }
}

#[cfg(windows)]
fn delete_by_handle(path: &Path) -> String {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_DISPOSITION_INFO, FileDispositionInfo, SetFileInformationByHandle,
    };
    with_delete_handle(path, |h| {
        let info = FILE_DISPOSITION_INFO { DeleteFile: true };
        // SAFETY: `info` is the structure this class takes, of the size given.
        unsafe {
            SetFileInformationByHandle(h, FileDispositionInfo, (&raw const info).cast(), size_of_val(&info) as u32)
        }
    })
}

#[cfg(windows)]
fn rename_by_handle(path: &Path, to: &Path) -> String {
    use windows_sys::Win32::Storage::FileSystem::{FILE_RENAME_INFO, FileRenameInfo, SetFileInformationByHandle};
    let name = wide(to);
    let at = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
    let len = (at + name.len() * 2).max(size_of::<FILE_RENAME_INFO>());
    let mut buf = vec![0u64; len.div_ceil(8)];
    let info = buf.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    // SAFETY: `buf` is zeroed, aligned and large enough for the header and name.
    unsafe {
        (*info).FileNameLength = ((name.len() - 1) * 2) as u32;
        std::ptr::copy_nonoverlapping(name.as_ptr(), buf.as_mut_ptr().cast::<u8>().add(at).cast(), name.len());
    }
    with_delete_handle(path, |h| {
        // SAFETY: the buffer holds a FILE_RENAME_INFO of `len` bytes.
        unsafe { SetFileInformationByHandle(h, FileRenameInfo, info.cast(), len as u32) }
    })
}

/// How many different handles `count` searches, all left open, are given.
#[cfg(windows)]
fn distinct_searches(dir: &Path, count: usize) -> usize {
    use windows_sys::Win32::Storage::FileSystem::{FindClose, FindFirstFileW, WIN32_FIND_DATAW};
    let pattern = wide(&dir.join("*"));
    let handles: Vec<_> = (0..count)
        .map(|_| {
            let mut data = WIN32_FIND_DATAW::default();
            // SAFETY: `pattern` is NUL-terminated; `data` is the out-buffer.
            unsafe { FindFirstFileW(pattern.as_ptr(), &mut data) }
        })
        .collect();
    let distinct: std::collections::HashSet<usize> = handles.iter().map(|&h| h as usize).collect();
    for &h in &handles {
        // SAFETY: closing a search handle twice just fails the second time.
        unsafe { FindClose(h) };
    }
    distinct.len()
}

#[cfg(windows)]
fn data_safety(root: &Path, lines: &mut Vec<String>) {
    let mut found = Vec::new();
    walk(&root.join("walk"), "", &mut found);
    found.sort();
    rec(lines, "walk", found.join(","));
    rec(lines, "open_searches", distinct_searches(root, 64));

    // A replace that fails must leave the destination alone.
    let save = root.join("save.dat");
    rec(lines, "save_write", try_write(&save, "save"));
    rec(lines, "replace_fail", move_replacing(&root.join("..").join("missing.tmp"), &save));
    rec(lines, "save_after", read_to_s(&save));

    // A change of case is not a replacement of one file by another.
    rec(lines, "recase", move_replacing(&root.join("Case.txt"), &root.join("case.txt")));
    rec(lines, "recase_read", read_to_s(&root.join("case.txt")));

    // A folder moves with what every layer puts in it.
    rec(lines, "movedir", move_file(&root.join("tree"), &root.join("moved_tree")));
    rec(lines, "moved_list", list_dir(&root.join("moved_tree")));
    rec(lines, "moved_deep", read_to_s(&root.join("moved_tree").join("sub").join("lo.txt")));
    rec(lines, "tree_left", root.join("tree").exists());

    // A file that was already changed leaves its old name too.
    rec(lines, "mm_write", try_write(&root.join("mm.txt"), "changed"));
    rec(lines, "move_modified", move_file(&root.join("mm.txt"), &root.join("mm2.txt")));
    rec(lines, "mm_left", root.join("mm.txt").exists());
    rec(lines, "mm_read", read_to_s(&root.join("mm2.txt")));

    // A folder made, or moved, where one was deleted has none of its files.
    let saves = root.join("saves");
    rec(lines, "saves_delete", delete_file(&saves.join("slot.sav")));
    rec(lines, "saves_rmdir", remove_dir(&saves));
    rec(lines, "saves_mkdir", create_dir(&saves));
    rec(lines, "saves_empty", list_dir(&saves));
    rec(lines, "saves_old", saves.join("slot.sav").exists());
    rec(lines, "saves_write", try_write(&saves.join("new.sav"), "new"));
    rec(lines, "saves_list", list_dir(&saves));
    rec(lines, "slots_away", move_file(&root.join("slots"), &root.join("old_slots")));
    rec(lines, "slots_back", move_file(&saves, &root.join("slots")));
    rec(lines, "slots_list", list_dir(&root.join("slots")));
    rec(lines, "saves_left", saves.exists());

    // Deleting and renaming through a handle never reaches a layer.
    rec(lines, "handle_delete", delete_by_handle(&root.join("handle_del.txt")));
    rec(lines, "handle_deleted_left", root.join("handle_del.txt").exists());
    rec(lines, "handle_rename", rename_by_handle(&root.join("handle_ren.txt"), &root.join("handle_ren2.txt")));
    rec(lines, "handle_renamed_read", read_to_s(&root.join("handle_ren2.txt")));
    rec(lines, "handle_old_left", root.join("handle_ren.txt").exists());
    let removed = std::fs::remove_dir_all(root.join("modtree"));
    rec(
        lines,
        "remove_all",
        removed.map_or_else(|e| format!("err:{}", e.raw_os_error().unwrap_or(-1)), |()| "ok".into()),
    );
}

/// Writes through every way Windows has to spell a path under the root, which is
/// the current directory.
#[cfg(windows)]
fn spellings(root: &Path, lines: &mut Vec<String>) {
    use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;
    let long = wide(root);
    let mut buf = [0u16; 1024];
    // SAFETY: `long` is NUL-terminated and `buf` has the capacity given.
    let len = unsafe { GetShortPathNameW(long.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } as usize;
    let short = String::from_utf16_lossy(&buf[..len]);

    let root = root.to_str().unwrap();
    let slashed = root.replace('\\', "/");
    for (key, path) in [
        ("spell_rooted", format!("{}\\rooted.txt", &root[2..])),
        ("spell_drive", format!("{}drive.txt", &root[..2])),
        ("spell_dotted", format!("{root}.\\dotted.txt.")),
        ("spell_slashed", format!("//?/{slashed}/slashed.txt")),
        ("spell_short", format!("{short}\\short.txt")),
    ] {
        rec(lines, key, try_write(Path::new(&path), "changed"));
    }
    let nul = std::fs::OpenOptions::new().write(true).open("NUL");
    rec(lines, "nul", nul.map_or_else(|e| e.to_string(), |_| "ok".into()));
}

// Non-Windows stubs keep `cargo build` happy elsewhere.
#[cfg(not(windows))]
fn find_files(_: &Path) -> String {
    "unsupported".into()
}
#[cfg(not(windows))]
fn attrs(_: PathBuf) -> String {
    "unsupported".into()
}
#[cfg(not(windows))]
fn create_dir(_: &Path) -> String {
    "unsupported".into()
}
#[cfg(not(windows))]
fn delete_file(_: &Path) -> String {
    "unsupported".into()
}
#[cfg(not(windows))]
fn move_file(_: &Path, _: &Path) -> String {
    "unsupported".into()
}
#[cfg(not(windows))]
fn copy_file(_: &Path, _: &Path) -> String {
    "unsupported".into()
}
#[cfg(not(windows))]
fn remove_dir(_: &Path) -> String {
    "unsupported".into()
}
#[cfg(not(windows))]
fn set_attrs(_: &Path, _: u32) -> String {
    "unsupported".into()
}
