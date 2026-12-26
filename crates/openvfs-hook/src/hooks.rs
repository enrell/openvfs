//! The Win32 file-API detours and the virtualization policy they implement.
//!
//! Layout:
//!
//! * [`install_all`] registers every detour with the [`crate::engine`].
//! * Each `det_*` function is the patched entry point: it fetches the
//!   trampoline (filled per-call by ilhook's pre-jump routine), takes the
//!   recursion [`guard`], then runs the `vfs_*` implementation inside
//!   `catch_unwind` — a panic can never unwind across the FFI boundary.
//! * `vfs_*` functions implement the merged-view policy. Whenever they need a
//!   *real* file operation they just call the `windows-sys` import — under the
//!   guard those calls re-enter the patched entry point and pass straight
//!   through to the original code.
//!
//! Behavioral contract (see `docs/hook-spec.md`):
//! * Reads resolve to the highest-priority provider (overwrite, layers in
//!   order, then the physical base dir).
//! * Any open/create with write intent — or a create/truncate disposition —
//!   is captured into the overwrite directory (parents are created).
//! * Deletes/renames of lower-layer files leave `.ovh-deleted` markers in the
//!   overwrite dir; the files stay hidden until the marker is removed.
//! * Everything outside the virtual root is passed through untouched.

use std::collections::HashMap;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_DIR_NOT_EMPTY, ERROR_FILE_EXISTS, ERROR_FILE_NOT_FOUND,
    ERROR_NO_MORE_FILES, ERROR_PATH_NOT_FOUND, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    self, CREATE_NEW, CREATEFILE2_EXTENDED_PARAMETERS, FILE_FLAG_DELETE_ON_CLOSE, FILE_RENAME_INFO,
    FIND_FIRST_EX_CASE_SENSITIVE, FindExInfoBasic, FindExInfoStandard, FindExSearchLimitToDirectories,
    FindExSearchNameMatch, MOVEFILE_COPY_ALLOWED, MOVEFILE_REPLACE_EXISTING, WIN32_FIND_DATAA, WIN32_FIND_DATAW,
};
use windows_sys::core::{BOOL, PCSTR, PCWSTR};

use crate::routes::Routes;
use crate::util;
use crate::{engine, guard, log, sys};

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

static ROUTES: OnceLock<Routes> = OnceLock::new();
static HOOKS: OnceLock<Mutex<Vec<engine::InstalledHook>>> = OnceLock::new();

/// The route map, if the layer was configured and initialized.
fn routes() -> Option<&'static Routes> {
    ROUTES.get()
}

/// Stores the route map (called once by `openvfs_hook_install`).
pub fn set_routes(r: Routes) {
    let _ = ROUTES.set(r);
}

/// Snapshot-style state of one synthesized directory search.
struct Search {
    entries: Vec<WIN32_FIND_DATAW>,
    next: usize,
}

/// Keyed by the address of the boxed search, which is what the app holds as its
/// `HANDLE`: it stays taken, so unique, until `FindClose` drops the box.
type Searches = HashMap<usize, Box<Search>>;

static SEARCHES: OnceLock<Mutex<Searches>> = OnceLock::new();

fn searches() -> &'static Mutex<Searches> {
    SEARCHES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn search_map() -> std::sync::MutexGuard<'static, Searches> {
    searches().lock().unwrap_or_else(|p| p.into_inner())
}

/// Stashes a synthesized listing and returns the fake `HANDLE` for it.
fn register_search(entries: Vec<WIN32_FIND_DATAW>) -> HANDLE {
    let mut map = search_map();
    let search = Box::new(Search { entries, next: 1 });
    let key = std::ptr::from_ref(&*search) as usize;
    map.insert(key, search);
    key as HANDLE
}

// ---------------------------------------------------------------------------
// Detour wrapper macro
// ---------------------------------------------------------------------------

/// Generates a `det_*` entry point and its trampoline slot.
///
/// The wrapper guarantees: trampoline populated (ilhook runs its routine
/// first), recursion-guard passthrough, and panic containment.
macro_rules! detour {
    (fn $det:ident ($($a:ident : $t:ty),*) -> $ret:ty
         => slot $slot:ident, fail $fail:expr, impl $imp:ident) => {
        /// Trampoline (original function) address, filled by ilhook's
        /// pre-jump routine on every call.
        static $slot: AtomicUsize = AtomicUsize::new(0);

        unsafe extern "system" fn $det($($a : $t),*) -> $ret {
            type Sig = unsafe extern "system" fn($($t),*) -> $ret;
            let Some(orig) = engine::trampoline::<Sig>(&$slot) else {
                // Unreachable once hooked (the pre-jump routine stores the
                // trampoline before this function runs); fail closed anyway.
                return $fail;
            };
            let Some(_guard) = guard::enter() else {
                // Re-entrant call from inside our own layer: pass through to
                // the original function.
                // SAFETY: `orig` is the trampoline for this signature.
                return unsafe { orig($($a),*) };
            };
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| $imp($($a),*))) {
                Ok(v) => v,
                Err(_) => {
                    // Never unwind over an FFI boundary; fall back to the
                    // real function so a logic bug can't crash the app.
                    // SAFETY: `orig` is the trampoline for this signature.
                    unsafe { orig($($a),*) }
                }
            }
        }
    };
}

detour! { fn det_create_file_w(name: PCWSTR, access: u32, share: u32, sa: *const SECURITY_ATTRIBUTES, disp: u32, flags: u32, template: HANDLE) -> HANDLE
=> slot T_CREATE_FILE_W, fail INVALID_HANDLE_VALUE, impl imp_create_file_w }
detour! { fn det_create_file_a(name: PCSTR, access: u32, share: u32, sa: *const SECURITY_ATTRIBUTES, disp: u32, flags: u32, template: HANDLE) -> HANDLE
=> slot T_CREATE_FILE_A, fail INVALID_HANDLE_VALUE, impl imp_create_file_a }
detour! { fn det_create_file_2(name: PCWSTR, access: u32, share: u32, disp: u32, params: *const CREATEFILE2_EXTENDED_PARAMETERS) -> HANDLE
=> slot T_CREATE_FILE_2, fail INVALID_HANDLE_VALUE, impl imp_create_file_2 }
detour! { fn det_find_first_file_w(name: PCWSTR, data: *mut WIN32_FIND_DATAW) -> HANDLE
=> slot T_FIND_FIRST_FILE_W, fail INVALID_HANDLE_VALUE, impl imp_find_first_file_w }
detour! { fn det_find_first_file_a(name: PCSTR, data: *mut WIN32_FIND_DATAA) -> HANDLE
=> slot T_FIND_FIRST_FILE_A, fail INVALID_HANDLE_VALUE, impl imp_find_first_file_a }
detour! { fn det_find_first_file_ex_w(name: PCWSTR, level: i32, data: *mut c_void, op: i32, filter: *const c_void, flags: u32) -> HANDLE
=> slot T_FIND_FIRST_FILE_EX_W, fail INVALID_HANDLE_VALUE, impl imp_find_first_file_ex_w }
detour! { fn det_find_next_file_w(h: HANDLE, data: *mut WIN32_FIND_DATAW) -> BOOL
=> slot T_FIND_NEXT_FILE_W, fail 0, impl imp_find_next_file_w }
detour! { fn det_find_next_file_a(h: HANDLE, data: *mut WIN32_FIND_DATAA) -> BOOL
=> slot T_FIND_NEXT_FILE_A, fail 0, impl imp_find_next_file_a }
detour! { fn det_find_close(h: HANDLE) -> BOOL
=> slot T_FIND_CLOSE, fail 0, impl imp_find_close }
detour! { fn det_get_file_attributes_w(name: PCWSTR) -> u32
=> slot T_GET_FILE_ATTRIBUTES_W, fail u32::MAX, impl imp_get_file_attributes_w }
detour! { fn det_get_file_attributes_a(name: PCSTR) -> u32
=> slot T_GET_FILE_ATTRIBUTES_A, fail u32::MAX, impl imp_get_file_attributes_a }
detour! { fn det_get_file_attributes_ex_w(name: PCWSTR, level: i32, out: *mut c_void) -> BOOL
=> slot T_GET_FILE_ATTRIBUTES_EX_W, fail 0, impl imp_get_file_attributes_ex_w }
detour! { fn det_get_file_attributes_ex_a(name: PCSTR, level: i32, out: *mut c_void) -> BOOL
=> slot T_GET_FILE_ATTRIBUTES_EX_A, fail 0, impl imp_get_file_attributes_ex_a }
detour! { fn det_delete_file_w(name: PCWSTR) -> BOOL
=> slot T_DELETE_FILE_W, fail 0, impl imp_delete_file_w }
detour! { fn det_delete_file_a(name: PCSTR) -> BOOL
=> slot T_DELETE_FILE_A, fail 0, impl imp_delete_file_a }
detour! { fn det_set_file_information_by_handle(h: HANDLE, class: i32, info: *const c_void, size: u32) -> BOOL
=> slot T_SET_FILE_INFORMATION_BY_HANDLE, fail 0, impl imp_set_file_information_by_handle }
detour! { fn det_create_directory_w(name: PCWSTR, sa: *const SECURITY_ATTRIBUTES) -> BOOL
=> slot T_CREATE_DIRECTORY_W, fail 0, impl imp_create_directory_w }
detour! { fn det_create_directory_a(name: PCSTR, sa: *const SECURITY_ATTRIBUTES) -> BOOL
=> slot T_CREATE_DIRECTORY_A, fail 0, impl imp_create_directory_a }
detour! { fn det_set_file_attributes_w(name: PCWSTR, attrs: u32) -> BOOL
=> slot T_SET_FILE_ATTRIBUTES_W, fail 0, impl imp_set_file_attributes_w }
detour! { fn det_set_file_attributes_a(name: PCSTR, attrs: u32) -> BOOL
=> slot T_SET_FILE_ATTRIBUTES_A, fail 0, impl imp_set_file_attributes_a }
detour! { fn det_copy_file_w(src: PCWSTR, dst: PCWSTR, fail_if_exists: BOOL) -> BOOL
=> slot T_COPY_FILE_W, fail 0, impl imp_copy_file_w }
detour! { fn det_copy_file_a(src: PCSTR, dst: PCSTR, fail_if_exists: BOOL) -> BOOL
=> slot T_COPY_FILE_A, fail 0, impl imp_copy_file_a }
detour! { fn det_move_file_w(src: PCWSTR, dst: PCWSTR) -> BOOL
=> slot T_MOVE_FILE_W, fail 0, impl imp_move_file_w }
detour! { fn det_move_file_a(src: PCSTR, dst: PCSTR) -> BOOL
=> slot T_MOVE_FILE_A, fail 0, impl imp_move_file_a }
detour! { fn det_move_file_ex_w(src: PCWSTR, dst: PCWSTR, flags: u32) -> BOOL
=> slot T_MOVE_FILE_EX_W, fail 0, impl imp_move_file_ex_w }
detour! { fn det_move_file_ex_a(src: PCSTR, dst: PCSTR, flags: u32) -> BOOL
=> slot T_MOVE_FILE_EX_A, fail 0, impl imp_move_file_ex_a }
detour! { fn det_remove_directory_w(name: PCWSTR) -> BOOL
=> slot T_REMOVE_DIRECTORY_W, fail 0, impl imp_remove_directory_w }
detour! { fn det_remove_directory_a(name: PCSTR) -> BOOL
=> slot T_REMOVE_DIRECTORY_A, fail 0, impl imp_remove_directory_a }

// ---------------------------------------------------------------------------
// Shared helpers used by the vfs_* implementations. All run under the
// recursion guard; calls into windows-sys therefore hit the *real* code.
// ---------------------------------------------------------------------------

/// Maps an internal io error to a Win32 error code.
fn io_code(e: &std::io::Error) -> u32 {
    e.raw_os_error().map(|c| c as u32).unwrap_or(ERROR_ACCESS_DENIED)
}

/// Calls the real `CreateFileW` on a concrete host path.
fn real_create(
    path: &Path,
    access: u32,
    share: u32,
    sa: *const SECURITY_ATTRIBUTES,
    disp: u32,
    flags: u32,
    template: HANDLE,
) -> HANDLE {
    let w = sys::wide_path(path);
    // SAFETY: `w` is a NUL-terminated UTF-16 buffer for a real path; all other
    // args are forwarded verbatim. Under the guard this hits the real API.
    unsafe { FileSystem::CreateFileW(w.as_ptr(), access, share, sa, disp, flags, template) }
}

/// Calls the real `GetFileAttributesW` on a concrete host path.
fn real_get_attrs(path: &Path) -> u32 {
    let w = sys::wide_path(path);
    // SAFETY: `w` is NUL-terminated.
    unsafe { FileSystem::GetFileAttributesW(w.as_ptr()) }
}

/// Clears the read-only attribute on `path` — the captured overwrite copy
/// must be writable even when the source layer carried a read-only bit.
#[allow(clippy::permissions_set_readonly_false)] // intentional: clearing, not setting
fn clear_readonly(path: &Path) {
    if let Ok(meta) = std::fs::metadata(path) {
        let mut perm = meta.permissions();
        perm.set_readonly(false);
        let _ = std::fs::set_permissions(path, perm);
    }
}

/// Creates an empty overwrite file (and parents) or copies the winning file
/// up so that a non-truncating write open sees the merged content.
fn capture_for_write(routes: &Routes, rel: &str, winner: &Path, disp: u32) -> std::io::Result<()> {
    routes.ensure_overwrite_parents(rel)?;
    let target = routes.overwrite_path(rel);
    routes.clear_deleted(rel);
    if util::truncates(disp) {
        // The file will be truncated anyway; a fresh empty file is enough.
        if !target.exists() {
            std::fs::File::create(&target)?;
        }
    } else {
        std::fs::copy(winner, &target)?;
        clear_readonly(&target);
    }
    Ok(())
}

/// The decision computed for a `CreateFile*`-family call.
enum OpenAction {
    /// Call the real API with this resolved host path.
    Real(PathBuf),
    /// Fail with a Win32 error code.
    Fail(u32),
}

/// Decides where a `CreateFileW`-family open under the virtual root should
/// land. Pure resolution + capture side effects; the caller then invokes the
/// real API on the returned path.
fn decide_open(routes: &Routes, rel: &str, access: u32, disp: u32, flags: u32) -> OpenAction {
    let wants = util::wants_write(access, disp);
    let del_close = flags & FILE_FLAG_DELETE_ON_CLOSE != 0;
    // A handle that may delete or rename must never be open on a layer.
    let deletes = util::wants_delete(access) || del_close;
    match routes.resolve_read(rel) {
        Some(winner) if winner.is_dir() => {
            if disp == CREATE_NEW {
                OpenAction::Fail(ERROR_FILE_EXISTS)
            } else if wants || util::truncates(disp) || (deletes && routes.lower_provides(rel)) {
                // A merged folder has no single real folder to delete or move
                // through a handle; `RemoveDirectory` and `MoveFile` work.
                OpenAction::Fail(ERROR_ACCESS_DENIED)
            } else {
                OpenAction::Real(winner)
            }
        }
        Some(winner) => {
            if !(wants || deletes) {
                return OpenAction::Real(winner); // pure read of the winner
            }
            let target = routes.overwrite_path(rel);
            if routes.is_in_overwrite(&winner) {
                routes.clear_deleted(rel); // stale marker cleanup
            } else if let Err(e) = capture_for_write(routes, rel, &winner, disp) {
                return OpenAction::Fail(io_code(&e));
            }
            if del_close {
                // Hide lower providers now; the overwrite copy dies on close.
                let _ = routes.mark_deleted(rel);
            }
            OpenAction::Real(target)
        }
        None => {
            if !util::may_create(disp) {
                return OpenAction::Fail(ERROR_FILE_NOT_FOUND);
            }
            if let Some(parent) = util::parent_rel(rel)
                && !routes.exists(&parent)
            {
                return OpenAction::Fail(ERROR_PATH_NOT_FOUND);
            }
            if routes.ensure_overwrite_parents(rel).is_err() {
                return OpenAction::Fail(ERROR_PATH_NOT_FOUND);
            }
            routes.clear_deleted(rel);
            OpenAction::Real(routes.overwrite_path(rel))
        }
    }
}

/// Copies what the view shows at `rel` (really at `real`) to `to`, which must
/// not exist: for a folder, the merge of every layer that has it.
fn copy_merged(routes: &Routes, rel: &str, real: &Path, to: &Path) -> std::io::Result<()> {
    if !real.is_dir() {
        return std::fs::copy(real, to).map(drop);
    }
    std::fs::create_dir(to)?;
    let (entries, _) = routes.enumerate(rel);
    for entry in entries {
        let child = format!("{rel}\\{}", entry.name);
        if let Some(real) = routes.resolve_read(&child) {
            copy_merged(routes, &child, &real, &to.join(&entry.name))?;
        }
    }
    Ok(())
}

/// Calls the real `MoveFileExW` on concrete host paths.
fn real_move(from: &Path, to: &Path, flags: u32) -> Result<(), u32> {
    let (from, to) = (sys::wide_path(from), sys::wide_path(to));
    // SAFETY: both buffers are NUL-terminated.
    if unsafe { FileSystem::MoveFileExW(from.as_ptr(), to.as_ptr(), flags) } != 0 {
        Ok(())
    } else {
        // SAFETY: no preconditions.
        Err(unsafe { GetLastError() })
    }
}

/// A name next to `path` to build its new contents under.
fn staging_path(path: &Path) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    path.with_file_name(format!(".openvfs-moving-{}-{n}", std::process::id()))
}

/// Deletes `rel` from the merged view (whiteout or physical removal of the
/// overwrite entry). Used by delete + replace-move semantics.
fn delete_virtual(routes: &Routes, rel: &str) -> std::io::Result<()> {
    let Some(winner) = routes.resolve_read(rel) else {
        return Ok(()); // already absent
    };
    if routes.is_in_overwrite(&winner) {
        if winner.is_dir() {
            let _ = std::fs::remove_dir_all(&winner);
        } else {
            let _ = std::fs::remove_file(&winner);
        }
    }
    if routes.lower_provides(rel) {
        routes.mark_deleted(rel)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Find* machinery
// ---------------------------------------------------------------------------

/// Copies a name into `WIN32_FIND_DATAW.cFileName` (truncating at 259).
fn fill_name_wide(data: &mut WIN32_FIND_DATAW, name: &str) {
    let wide: Vec<u16> = name.encode_utf16().collect();
    let n = wide.len().min(259);
    data.cFileName[..n].copy_from_slice(&wide[..n]);
    data.cFileName[n] = 0;
}

/// Builds a `WIN32_FIND_DATAW` for a merged entry (real attrs, virtual name).
fn find_data_of(name: &str, real: &Path) -> Option<WIN32_FIND_DATAW> {
    let ad = sys::file_attr_data(real)?;
    let mut d = WIN32_FIND_DATAW {
        dwFileAttributes: ad.dwFileAttributes,
        ftCreationTime: ad.ftCreationTime,
        ftLastAccessTime: ad.ftLastAccessTime,
        ftLastWriteTime: ad.ftLastWriteTime,
        nFileSizeHigh: ad.nFileSizeHigh,
        nFileSizeLow: ad.nFileSizeLow,
        ..Default::default()
    };
    fill_name_wide(&mut d, name);
    Some(d)
}

/// Synthesizes `.`/`..` directory entries (attribute source: the dir itself).
fn pseudo_entry(routes: &Routes, dir_rel: &str, name: &str) -> Option<WIN32_FIND_DATAW> {
    let real = if name == "." {
        routes.resolve_read(dir_rel).or_else(|| Some(routes.root().to_path_buf()))
    } else {
        let parent = util::parent_rel(dir_rel).unwrap_or_default();
        routes.resolve_read(&parent).or_else(|| Some(routes.root().to_path_buf()))
    };
    let ad = real.and_then(|p| sys::file_attr_data(&p));
    let mut d = ad.map_or_else(WIN32_FIND_DATAW::default, |ad| WIN32_FIND_DATAW {
        dwFileAttributes: ad.dwFileAttributes,
        ftCreationTime: ad.ftCreationTime,
        ftLastAccessTime: ad.ftLastAccessTime,
        ftLastWriteTime: ad.ftLastWriteTime,
        nFileSizeHigh: ad.nFileSizeHigh,
        nFileSizeLow: ad.nFileSizeLow,
        ..Default::default()
    });
    d.dwFileAttributes |= windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
    fill_name_wide(&mut d, name);
    Some(d)
}

/// Builds the merged, pattern-filtered entry list for a `FindFirstFile*` call
/// on a virtual-root-relative pattern.
fn start_search(
    routes: &Routes,
    rel_pattern: &str,
    dirs_only: bool,
    case_sensitive: bool,
) -> Result<Vec<WIN32_FIND_DATAW>, u32> {
    if rel_pattern.is_empty() {
        // Bare-root search ("C:\vroot"): return the root's own entry.
        return pseudo_entry(routes, "", ".").map(|d| vec![d]).ok_or(ERROR_FILE_NOT_FOUND);
    }
    let (dir_rel, pattern) = util::split_dir_pattern(rel_pattern);
    let (entries, dir_exists) = routes.enumerate(&dir_rel);
    if !dir_exists {
        return Err(ERROR_PATH_NOT_FOUND);
    }
    let wild = util::has_wildcards(&pattern);
    let matched = |name: &str| {
        let (p, n) = if case_sensitive {
            (pattern.clone(), name.to_owned())
        } else {
            (crate::routes::fold(&pattern), crate::routes::fold(name))
        };
        if wild { util::wildcard_match(&p, &n) } else { p == n }
    };
    let mut out = Vec::new();
    for pseudo in [".", ".."] {
        if matched(pseudo)
            && let Some(d) = pseudo_entry(routes, &dir_rel, pseudo)
        {
            out.push(d);
        }
    }
    for e in entries {
        if dirs_only && !e.is_dir {
            continue;
        }
        if !matched(&e.name) {
            continue;
        }
        if let Some(d) = find_data_of(&e.name, &e.real) {
            out.push(d);
        }
    }
    if out.is_empty() { Err(ERROR_FILE_NOT_FOUND) } else { Ok(out) }
}

/// Shared tail of FindFirstFile*: register the search, write the first entry.
fn finish_search(
    routes: &Routes,
    raw_path: &str,
    dirs_only: bool,
    case_sensitive: bool,
) -> Result<(Vec<WIN32_FIND_DATAW>, HANDLE), u32> {
    let Some(rel_pat) = routes.rel_under_root(raw_path) else {
        return Err(u32::MAX); // sentinel: not ours, caller passes through
    };
    let entries = start_search(routes, &rel_pat, dirs_only, case_sensitive)?;
    let handle = register_search(entries.clone());
    Ok((entries, handle))
}

// ---------------------------------------------------------------------------
// vfs_* implementations
// ---------------------------------------------------------------------------

fn imp_create_file_w(
    name: PCWSTR,
    access: u32,
    share: u32,
    sa: *const SECURITY_ATTRIBUTES,
    disp: u32,
    flags: u32,
    template: HANDLE,
) -> HANDLE {
    let fallback = || unsafe { FileSystem::CreateFileW(name, access, share, sa, disp, flags, template) };
    let Some(routes) = routes() else { return fallback() };
    let Some(path) = (unsafe { sys::wide_to_string(name) }) else { return fallback() };
    let Some(rel) = routes.rel_under_root(&path) else { return fallback() };
    log::msg!("CreateFileW {path} (rel={rel} access={access:#x} disp={disp})");
    match decide_open(routes, &rel, access, disp, flags) {
        OpenAction::Real(p) => real_create(&p, access, share, sa, disp, flags, template),
        OpenAction::Fail(code) => {
            sys::fail(code);
            INVALID_HANDLE_VALUE
        }
    }
}

fn imp_create_file_a(
    name: PCSTR,
    access: u32,
    share: u32,
    sa: *const SECURITY_ATTRIBUTES,
    disp: u32,
    flags: u32,
    template: HANDLE,
) -> HANDLE {
    let fallback = || unsafe { FileSystem::CreateFileA(name, access, share, sa, disp, flags, template) };
    let Some(routes) = routes() else { return fallback() };
    let Some(path) = (unsafe { sys::ansi_to_string(name) }) else { return fallback() };
    let Some(rel) = routes.rel_under_root(&path) else { return fallback() };
    match decide_open(routes, &rel, access, disp, flags) {
        OpenAction::Real(p) => real_create(&p, access, share, sa, disp, flags, template),
        OpenAction::Fail(code) => {
            sys::fail(code);
            INVALID_HANDLE_VALUE
        }
    }
}

fn imp_create_file_2(
    name: PCWSTR,
    access: u32,
    share: u32,
    disp: u32,
    params: *const CREATEFILE2_EXTENDED_PARAMETERS,
) -> HANDLE {
    let fallback = || unsafe { FileSystem::CreateFile2(name, access, share, disp, params) };
    let Some(routes) = routes() else { return fallback() };
    let Some(path) = (unsafe { sys::wide_to_string(name) }) else { return fallback() };
    let Some(rel) = routes.rel_under_root(&path) else { return fallback() };
    // Extract flags/attrs from the params blob when present.
    let flags = if params.is_null() {
        0
    } else {
        // SAFETY: caller passes a valid CREATEFILE2_EXTENDED_PARAMETERS.
        unsafe { (*params).dwFileFlags }
    };
    match decide_open(routes, &rel, access, disp, flags) {
        OpenAction::Real(p) => {
            let w = sys::wide_path(&p);
            // SAFETY: `w` NUL-terminated; `params` forwarded verbatim.
            unsafe { FileSystem::CreateFile2(w.as_ptr(), access, share, disp, params) }
        }
        OpenAction::Fail(code) => {
            sys::fail(code);
            INVALID_HANDLE_VALUE
        }
    }
}

fn imp_find_first_file_w(name: PCWSTR, data: *mut WIN32_FIND_DATAW) -> HANDLE {
    let fallback = || unsafe { FileSystem::FindFirstFileW(name, data) };
    let Some(routes) = routes() else { return fallback() };
    let Some(path) = (unsafe { sys::wide_to_string(name) }) else { return fallback() };
    match finish_search(routes, &path, false, false) {
        Err(u32::MAX) => fallback(),
        Err(code) => {
            sys::fail(code);
            INVALID_HANDLE_VALUE
        }
        Ok((entries, handle)) => {
            if !data.is_null() {
                // SAFETY: caller supplies the WIN32_FIND_DATAW out-buffer.
                unsafe { *data = entries[0] };
            }
            handle
        }
    }
}

fn imp_find_first_file_a(name: PCSTR, data: *mut WIN32_FIND_DATAA) -> HANDLE {
    let fallback = || unsafe { FileSystem::FindFirstFileA(name, data) };
    let Some(routes) = routes() else { return fallback() };
    let Some(path) = (unsafe { sys::ansi_to_string(name) }) else { return fallback() };
    match finish_search(routes, &path, false, false) {
        Err(u32::MAX) => fallback(),
        Err(code) => {
            sys::fail(code);
            INVALID_HANDLE_VALUE
        }
        Ok((entries, handle)) => {
            if !data.is_null() {
                // SAFETY: caller supplies the WIN32_FIND_DATAA out-buffer.
                unsafe { *data = find_data_a(&entries[0]) };
            }
            handle
        }
    }
}

fn imp_find_first_file_ex_w(
    name: PCWSTR,
    level: i32,
    data: *mut c_void,
    op: i32,
    filter: *const c_void,
    flags: u32,
) -> HANDLE {
    let fallback = || unsafe { FileSystem::FindFirstFileExW(name, level, data, op, filter, flags) };
    // Only the info levels/ops we can emulate are intercepted.
    if !(level == FindExInfoStandard || level == FindExInfoBasic)
        || !(op == FindExSearchNameMatch || op == FindExSearchLimitToDirectories)
        || !filter.is_null()
    {
        return fallback();
    }
    let Some(routes) = routes() else { return fallback() };
    let Some(path) = (unsafe { sys::wide_to_string(name) }) else { return fallback() };
    let dirs_only = op == FindExSearchLimitToDirectories;
    let case_sensitive = flags & FIND_FIRST_EX_CASE_SENSITIVE != 0;
    match finish_search(routes, &path, dirs_only, case_sensitive) {
        Err(u32::MAX) => fallback(),
        Err(code) => {
            sys::fail(code);
            INVALID_HANDLE_VALUE
        }
        Ok((entries, handle)) => {
            if !data.is_null() {
                // SAFETY: documented out-buffer for both supported levels is
                // WIN32_FIND_DATAW.
                unsafe { *(data as *mut WIN32_FIND_DATAW) = entries[0] };
            }
            handle
        }
    }
}

fn imp_find_next_file_w(h: HANDLE, data: *mut WIN32_FIND_DATAW) -> BOOL {
    let key = h as usize;
    let mut map = search_map();
    if let Some(search) = map.get_mut(&key) {
        if let Some(entry) = search.entries.get(search.next) {
            search.next += 1;
            if !data.is_null() {
                // SAFETY: caller-supplied out-buffer.
                unsafe { *data = *entry };
            }
            return 1;
        }
        sys::fail(ERROR_NO_MORE_FILES);
        return 0;
    }
    drop(map);
    // SAFETY: not our handle — forward to the real FindNextFileW.
    unsafe { FileSystem::FindNextFileW(h, data) }
}

fn imp_find_next_file_a(h: HANDLE, data: *mut WIN32_FIND_DATAA) -> BOOL {
    let key = h as usize;
    let mut map = search_map();
    if let Some(search) = map.get_mut(&key) {
        if let Some(entry) = search.entries.get(search.next) {
            search.next += 1;
            if !data.is_null() {
                // SAFETY: caller-supplied out-buffer.
                unsafe { *data = find_data_a(entry) };
            }
            return 1;
        }
        sys::fail(ERROR_NO_MORE_FILES);
        return 0;
    }
    drop(map);
    // SAFETY: not our handle.
    unsafe { FileSystem::FindNextFileA(h, data) }
}

fn imp_find_close(h: HANDLE) -> BOOL {
    let key = h as usize;
    let mut map = search_map();
    if map.remove(&key).is_some() {
        return 1;
    }
    drop(map);
    // SAFETY: not our handle.
    unsafe { FileSystem::FindClose(h) }
}

/// Converts a `WIN32_FIND_DATAW` to the ANSI variant (name via CP_ACP).
fn find_data_a(w: &WIN32_FIND_DATAW) -> WIN32_FIND_DATAA {
    let mut d = WIN32_FIND_DATAA {
        dwFileAttributes: w.dwFileAttributes,
        ftCreationTime: w.ftCreationTime,
        ftLastAccessTime: w.ftLastAccessTime,
        ftLastWriteTime: w.ftLastWriteTime,
        nFileSizeHigh: w.nFileSizeHigh,
        nFileSizeLow: w.nFileSizeLow,
        dwReserved0: w.dwReserved0,
        dwReserved1: w.dwReserved1,
        ..Default::default()
    };
    let bytes = sys::wide_to_ansi(&w.cFileName);
    let n = bytes.len().min(259);
    for (i, b) in bytes[..n].iter().enumerate() {
        d.cFileName[i] = *b as i8;
    }
    d.cFileName[n] = 0;
    d
}

fn imp_get_file_attributes_w(name: PCWSTR) -> u32 {
    let fallback = || unsafe { FileSystem::GetFileAttributesW(name) };
    let Some(routes) = routes() else { return fallback() };
    let Some(path) = (unsafe { sys::wide_to_string(name) }) else { return fallback() };
    let Some(rel) = routes.rel_under_root(&path) else { return fallback() };
    match routes.resolve_read(&rel) {
        Some(real) => real_get_attrs(&real),
        None => {
            sys::fail_not_found();
            u32::MAX // INVALID_FILE_ATTRIBUTES
        }
    }
}

fn imp_get_file_attributes_a(name: PCSTR) -> u32 {
    let fallback = || unsafe { FileSystem::GetFileAttributesA(name) };
    let Some(routes) = routes() else { return fallback() };
    let Some(path) = (unsafe { sys::ansi_to_string(name) }) else { return fallback() };
    let Some(rel) = routes.rel_under_root(&path) else { return fallback() };
    match routes.resolve_read(&rel) {
        Some(real) => real_get_attrs(&real),
        None => {
            sys::fail_not_found();
            u32::MAX
        }
    }
}

fn imp_get_file_attributes_ex_w(name: PCWSTR, level: i32, out: *mut c_void) -> BOOL {
    let fallback = || unsafe { FileSystem::GetFileAttributesExW(name, level, out) };
    let Some(routes) = routes() else { return fallback() };
    let Some(path) = (unsafe { sys::wide_to_string(name) }) else { return fallback() };
    let Some(rel) = routes.rel_under_root(&path) else { return fallback() };
    match routes.resolve_read(&rel) {
        Some(real) => {
            let w = sys::wide_path(&real);
            // SAFETY: `out` forwarded verbatim; level forwarded verbatim.
            unsafe { FileSystem::GetFileAttributesExW(w.as_ptr(), level, out) }
        }
        None => {
            sys::fail_not_found();
            0
        }
    }
}

fn imp_get_file_attributes_ex_a(name: PCSTR, level: i32, out: *mut c_void) -> BOOL {
    let fallback = || unsafe { FileSystem::GetFileAttributesExA(name, level, out) };
    let Some(routes) = routes() else { return fallback() };
    let Some(path) = (unsafe { sys::ansi_to_string(name) }) else { return fallback() };
    let Some(rel) = routes.rel_under_root(&path) else { return fallback() };
    match routes.resolve_read(&rel) {
        Some(real) => {
            let w = sys::wide_path(&real);
            // SAFETY: `out` forwarded verbatim.
            unsafe { FileSystem::GetFileAttributesExW(w.as_ptr(), level, out) }
        }
        None => {
            sys::fail_not_found();
            0
        }
    }
}

fn imp_delete_file_w(name: PCWSTR) -> BOOL {
    let fallback = || unsafe { FileSystem::DeleteFileW(name) };
    let Some(routes) = routes() else { return fallback() };
    let Some(path) = (unsafe { sys::wide_to_string(name) }) else { return fallback() };
    let Some(rel) = routes.rel_under_root(&path) else { return fallback() };
    vfs_delete_file(routes, &rel)
}

fn imp_delete_file_a(name: PCSTR) -> BOOL {
    let fallback = || unsafe { FileSystem::DeleteFileA(name) };
    let Some(routes) = routes() else { return fallback() };
    let Some(path) = (unsafe { sys::ansi_to_string(name) }) else { return fallback() };
    let Some(rel) = routes.rel_under_root(&path) else { return fallback() };
    vfs_delete_file(routes, &rel)
}

/// DeleteFile semantics: erase the overwrite copy if present; hide lower
/// providers behind a whiteout marker. Never touches a layer directory.
fn vfs_delete_file(routes: &Routes, rel: &str) -> BOOL {
    let Some(winner) = routes.resolve_read(rel) else {
        sys::fail_not_found();
        return 0;
    };
    if winner.is_dir() {
        sys::fail(ERROR_ACCESS_DENIED);
        return 0;
    }
    if routes.is_in_overwrite(&winner) {
        if let Err(e) = std::fs::remove_file(&winner) {
            sys::fail(io_code(&e));
            return 0;
        }
        if routes.lower_provides(rel) {
            let _ = routes.mark_deleted(rel);
        }
        return 1;
    }
    match routes.mark_deleted(rel) {
        Ok(()) => 1,
        Err(e) => {
            sys::fail(io_code(&e));
            0
        }
    }
}

fn imp_create_directory_w(name: PCWSTR, sa: *const SECURITY_ATTRIBUTES) -> BOOL {
    let fallback = || unsafe { FileSystem::CreateDirectoryW(name, sa) };
    let Some(routes) = routes() else { return fallback() };
    let Some(path) = (unsafe { sys::wide_to_string(name) }) else { return fallback() };
    let Some(rel) = routes.rel_under_root(&path) else { return fallback() };
    if rel.is_empty() || routes.exists(&rel) {
        sys::fail(ERROR_ALREADY_EXISTS);
        return 0;
    }
    if let Some(parent) = util::parent_rel(&rel)
        && !routes.exists(&parent)
    {
        sys::fail(ERROR_PATH_NOT_FOUND);
        return 0;
    }
    let target = routes.overwrite_path(&rel);
    match std::fs::create_dir(&target) {
        Ok(()) => {
            routes.clear_deleted(&rel); // recreation unhides
            1
        }
        Err(e) => {
            // Parent chain may need mirroring from the merged view.
            if routes.ensure_overwrite_parents(&rel).is_ok() && std::fs::create_dir(&target).is_ok() {
                routes.clear_deleted(&rel);
                return 1;
            }
            sys::fail(io_code(&e));
            0
        }
    }
}

fn imp_create_directory_a(name: PCSTR, sa: *const SECURITY_ATTRIBUTES) -> BOOL {
    let fallback = || unsafe { FileSystem::CreateDirectoryA(name, sa) };
    let Some(routes) = routes() else { return fallback() };
    let Some(path) = (unsafe { sys::ansi_to_string(name) }) else { return fallback() };
    let Some(rel) = routes.rel_under_root(&path) else { return fallback() };
    if rel.is_empty() || routes.exists(&rel) {
        sys::fail(ERROR_ALREADY_EXISTS);
        return 0;
    }
    let target = routes.overwrite_path(&rel);
    match std::fs::create_dir(&target) {
        Ok(()) => {
            routes.clear_deleted(&rel);
            1
        }
        Err(e) => {
            if routes.ensure_overwrite_parents(&rel).is_ok() && std::fs::create_dir(&target).is_ok() {
                routes.clear_deleted(&rel);
                return 1;
            }
            sys::fail(io_code(&e));
            0
        }
    }
}

fn imp_set_file_attributes_w(name: PCWSTR, attrs: u32) -> BOOL {
    let fallback = || unsafe { FileSystem::SetFileAttributesW(name, attrs) };
    let Some(routes) = routes() else { return fallback() };
    let Some(path) = (unsafe { sys::wide_to_string(name) }) else { return fallback() };
    let Some(rel) = routes.rel_under_root(&path) else { return fallback() };
    vfs_set_attrs(routes, &rel, attrs)
}

fn imp_set_file_attributes_a(name: PCSTR, attrs: u32) -> BOOL {
    let fallback = || unsafe { FileSystem::SetFileAttributesA(name, attrs) };
    let Some(routes) = routes() else { return fallback() };
    let Some(path) = (unsafe { sys::ansi_to_string(name) }) else { return fallback() };
    let Some(rel) = routes.rel_under_root(&path) else { return fallback() };
    vfs_set_attrs(routes, &rel, attrs)
}

/// SetFileAttributes: applied to the overwrite copy — a lower-layer file is
/// copied up first so mod dirs stay read-only.
fn vfs_set_attrs(routes: &Routes, rel: &str, attrs: u32) -> BOOL {
    let Some(winner) = routes.resolve_read(rel) else {
        sys::fail_not_found();
        return 0;
    };
    let target = if routes.is_in_overwrite(&winner) {
        winner
    } else if winner.is_dir() {
        let ov = routes.overwrite_path(rel);
        if std::fs::create_dir_all(&ov).is_err() {
            sys::fail(ERROR_ACCESS_DENIED);
            return 0;
        }
        ov
    } else {
        match copy_up(routes, rel, &winner) {
            Ok(p) => p,
            Err(e) => {
                sys::fail(io_code(&e));
                return 0;
            }
        }
    };
    let w = sys::wide_path(&target);
    // SAFETY: `w` is NUL-terminated.
    unsafe { FileSystem::SetFileAttributesW(w.as_ptr(), attrs) }
}

/// Copies `winner` to the overwrite path for `rel` (content preserved,
/// read-only bit cleared).
fn copy_up(routes: &Routes, rel: &str, winner: &Path) -> std::io::Result<PathBuf> {
    let target = routes.overwrite_path(rel);
    if target.exists() {
        return Ok(target);
    }
    routes.ensure_overwrite_parents(rel)?;
    std::fs::copy(winner, &target)?;
    clear_readonly(&target);
    routes.clear_deleted(rel);
    Ok(target)
}

fn imp_copy_file_w(src: PCWSTR, dst: PCWSTR, fail_if_exists: BOOL) -> BOOL {
    let fallback = || unsafe { FileSystem::CopyFileW(src, dst, fail_if_exists) };
    let Some(routes) = routes() else { return fallback() };
    let (Some(src_s), Some(dst_s)) = (unsafe { sys::wide_to_string(src) }, unsafe { sys::wide_to_string(dst) }) else {
        return fallback();
    };
    vfs_copy_file(routes, &src_s, &dst_s, fail_if_exists != 0).unwrap_or_else(|code| {
        sys::fail(code);
        0
    })
}

fn imp_copy_file_a(src: PCSTR, dst: PCSTR, fail_if_exists: BOOL) -> BOOL {
    let fallback = || unsafe { FileSystem::CopyFileA(src, dst, fail_if_exists) };
    let Some(routes) = routes() else { return fallback() };
    let (Some(src_s), Some(dst_s)) = (unsafe { sys::ansi_to_string(src) }, unsafe { sys::ansi_to_string(dst) }) else {
        return fallback();
    };
    vfs_copy_file(routes, &src_s, &dst_s, fail_if_exists != 0).unwrap_or_else(|code| {
        sys::fail(code);
        0
    })
}

/// CopyFile semantics for virtual paths. Returns `Err(code)` on failure,
/// `Ok(BOOL)` on handled calls.
fn vfs_copy_file(routes: &Routes, src: &str, dst: &str, fail_if_exists: bool) -> Result<BOOL, u32> {
    let src_rel = routes.rel_under_root(src);
    let dst_rel = routes.rel_under_root(dst);
    if src_rel.is_none() && dst_rel.is_none() {
        return Ok(unsafe {
            FileSystem::CopyFileW(sys::wide_str(src).as_ptr(), sys::wide_str(dst).as_ptr(), fail_if_exists as BOOL)
        });
    }
    // Resolve the source to real bytes.
    let src_real: PathBuf = match &src_rel {
        Some(rel) => match routes.resolve_read(rel) {
            Some(p) => p,
            None => return Err(ERROR_FILE_NOT_FOUND),
        },
        None => PathBuf::from(src),
    };
    match dst_rel {
        None => {
            // Destination is outside the VFS: copy the real winner out.
            let (s, d) = (sys::wide_path(&src_real), sys::wide_str(dst));
            Ok(unsafe { FileSystem::CopyFileW(s.as_ptr(), d.as_ptr(), fail_if_exists as BOOL) })
        }
        Some(dr) => {
            if fail_if_exists && routes.exists(&dr) {
                return Err(ERROR_FILE_EXISTS);
            }
            if let Some(parent) = util::parent_rel(&dr)
                && !routes.exists(&parent)
            {
                return Err(ERROR_PATH_NOT_FOUND);
            }
            routes.ensure_overwrite_parents(&dr).map_err(|e| io_code(&e))?;
            routes.clear_deleted(&dr);
            let target = routes.overwrite_path(&dr);
            let (s, d) = (sys::wide_path(&src_real), sys::wide_path(&target));
            // fail_if_exists handled above at the virtual level.
            Ok(unsafe { FileSystem::CopyFileW(s.as_ptr(), d.as_ptr(), 0) })
        }
    }
}

fn imp_move_file_w(src: PCWSTR, dst: PCWSTR) -> BOOL {
    let fallback = || unsafe { FileSystem::MoveFileW(src, dst) };
    let Some(routes) = routes() else { return fallback() };
    let (Some(src_s), Some(dst_s)) = (unsafe { sys::wide_to_string(src) }, unsafe { sys::wide_to_string(dst) }) else {
        return fallback();
    };
    vfs_move(routes, &src_s, &dst_s, MOVEFILE_COPY_ALLOWED)
}

fn imp_move_file_a(src: PCSTR, dst: PCSTR) -> BOOL {
    let fallback = || unsafe { FileSystem::MoveFileA(src, dst) };
    let Some(routes) = routes() else { return fallback() };
    let (Some(src_s), Some(dst_s)) = (unsafe { sys::ansi_to_string(src) }, unsafe { sys::ansi_to_string(dst) }) else {
        return fallback();
    };
    vfs_move(routes, &src_s, &dst_s, MOVEFILE_COPY_ALLOWED)
}

fn imp_move_file_ex_w(src: PCWSTR, dst: PCWSTR, flags: u32) -> BOOL {
    let fallback = || unsafe { FileSystem::MoveFileExW(src, dst, flags) };
    let Some(routes) = routes() else { return fallback() };
    let (Some(src_s), Some(dst_s)) = (unsafe { sys::wide_to_string(src) }, unsafe { sys::wide_to_string(dst) }) else {
        return fallback();
    };
    vfs_move(routes, &src_s, &dst_s, flags)
}

fn imp_move_file_ex_a(src: PCSTR, dst: PCSTR, flags: u32) -> BOOL {
    let fallback = || unsafe { FileSystem::MoveFileExA(src, dst, flags) };
    let Some(routes) = routes() else { return fallback() };
    let (Some(src_s), Some(dst_s)) = (unsafe { sys::ansi_to_string(src) }, unsafe { sys::ansi_to_string(dst) }) else {
        return fallback();
    };
    vfs_move(routes, &src_s, &dst_s, flags)
}

/// MoveFile semantics across the virtual boundary. Everything is checked
/// first, and the old name is only removed or hidden once the data is under the
/// new one, so a move that fails leaves both names as they were.
fn vfs_move(routes: &Routes, src: &str, dst: &str, flags: u32) -> BOOL {
    let src_rel = routes.rel_under_root(src);
    let dst_rel = routes.rel_under_root(dst);
    if src_rel.is_none() && dst_rel.is_none() {
        let (s, d) = (sys::wide_str(src), sys::wide_str(dst));
        // SAFETY: both buffers are NUL-terminated.
        return unsafe { FileSystem::MoveFileExW(s.as_ptr(), d.as_ptr(), flags) };
    }
    match try_move(routes, (src, src_rel), (dst, dst_rel), flags) {
        Ok(()) => 1,
        Err(code) => {
            sys::fail(code);
            0
        }
    }
}

/// A move where at least one end is under the virtual root (`Some` relative path).
fn try_move(
    routes: &Routes,
    (src, src_rel): (&str, Option<String>),
    (dst, dst_rel): (&str, Option<String>),
    flags: u32,
) -> Result<(), u32> {
    let source = match &src_rel {
        Some(rel) => routes.resolve_read(rel).ok_or(ERROR_FILE_NOT_FOUND)?,
        None => Some(PathBuf::from(src)).filter(|p| p.exists()).ok_or(ERROR_FILE_NOT_FOUND)?,
    };
    if let (Some(sr), Some(dr)) = (&src_rel, &dst_rel) {
        if sr == dr {
            return Ok(());
        }
        let (from, to) = (crate::routes::fold(sr), crate::routes::fold(dr));
        if from == to {
            return recase(routes, dr, &source);
        }
        if source.is_dir() && to.starts_with(&format!("{from}\\")) {
            return Err(ERROR_ACCESS_DENIED);
        }
    }

    let existing = match &dst_rel {
        Some(dr) => {
            if let Some(parent) = util::parent_rel(dr)
                && !routes.is_dir(&parent)
            {
                return Err(ERROR_PATH_NOT_FOUND);
            }
            routes.resolve_read(dr)
        }
        None => Some(PathBuf::from(dst)).filter(|p| p.exists()),
    };
    if let Some(existing) = existing {
        if flags & MOVEFILE_REPLACE_EXISTING == 0 {
            return Err(ERROR_ALREADY_EXISTS);
        }
        if existing.is_dir() || source.is_dir() {
            return Err(ERROR_ACCESS_DENIED);
        }
    }

    let target = match &dst_rel {
        Some(dr) => {
            routes.ensure_overwrite_parents(dr).map_err(|e| io_code(&e))?;
            routes.overwrite_path(dr)
        }
        None => PathBuf::from(dst),
    };

    match &src_rel {
        // A real file or folder coming in: the move itself is all there is.
        None => real_move(&source, &target, flags)?,
        // The overwrite's own entry can be renamed, unless it is a folder that
        // shows only part of its content, or leaves the view (maybe the volume).
        Some(sr)
            if dst_rel.is_some()
                && routes.is_in_overwrite(&source)
                && !(source.is_dir() && routes.lower_provides(sr)) =>
        {
            real_move(&source, &target, flags)?;
            if routes.lower_provides(sr) {
                routes.mark_deleted(sr).map_err(|e| io_code(&e))?;
            }
        }
        // Otherwise build the new entry beside its destination, put it in
        // place in one step, and only then take the old one away.
        Some(sr) => {
            let staging = staging_path(&target);
            let placed = copy_merged(routes, sr, &source, &staging).map_err(|e| io_code(&e)).and_then(|()| {
                if dst_rel.is_some() && !source.is_dir() {
                    clear_readonly(&staging);
                }
                real_move(&staging, &target, flags & MOVEFILE_REPLACE_EXISTING)
            });
            if let Err(code) = placed {
                if staging.is_dir() {
                    let _ = std::fs::remove_dir_all(&staging);
                } else {
                    let _ = std::fs::remove_file(&staging);
                }
                return Err(code);
            }
            delete_virtual(routes, sr).map_err(|e| io_code(&e))?;
        }
    }
    if let Some(dr) = &dst_rel {
        routes.clear_deleted(dr);
    }
    Ok(())
}

/// A rename that only changes case: the entry stays, and the overwrite layer's
/// spelling is the one listings show.
fn recase(routes: &Routes, dr: &str, source: &Path) -> Result<(), u32> {
    routes.ensure_overwrite_parents(dr).map_err(|e| io_code(&e))?;
    let target = routes.overwrite_path(dr);
    if routes.is_in_overwrite(source) {
        real_move(source, &target, 0)?;
    } else if source.is_dir() {
        std::fs::create_dir_all(&target).map_err(|e| io_code(&e))?;
    } else {
        std::fs::copy(source, &target).map_err(|e| io_code(&e))?;
        clear_readonly(&target);
    }
    routes.clear_deleted(dr);
    Ok(())
}

// ---------------------------------------------------------------------------
// Delete and rename through a handle
// ---------------------------------------------------------------------------

/// The host path of what `h` is open on.
fn final_path(h: HANDLE) -> Option<String> {
    let mut buf = vec![0u16; 512];
    loop {
        // SAFETY: `buf` has the capacity passed along.
        let n = unsafe { FileSystem::GetFinalPathNameByHandleW(h, buf.as_mut_ptr(), buf.len() as u32, 0) } as usize;
        if n == 0 {
            return None;
        }
        if n < buf.len() {
            return Some(String::from_utf16_lossy(&buf[..n]));
        }
        buf.resize(n + 1, 0);
    }
}

/// The relative path of what `h` is open on, if that is in the overwrite layer.
/// (Opens that may delete or rename are captured there.)
fn overwrite_rel_of(routes: &Routes, h: HANDLE) -> Option<String> {
    routes.rel_in_overwrite(&final_path(h)?).filter(|rel| !rel.is_empty())
}

fn imp_set_file_information_by_handle(h: HANDLE, class: i32, info: *const c_void, size: u32) -> BOOL {
    // SAFETY: the caller's arguments, forwarded verbatim.
    let fallback = || unsafe { FileSystem::SetFileInformationByHandle(h, class, info, size) };
    let Some(routes) = routes() else { return fallback() };
    if info.is_null() {
        return fallback();
    }
    match class {
        FileSystem::FileDispositionInfo if size >= 1 => {
            // SAFETY: a FILE_DISPOSITION_INFO is one BOOLEAN, and `size` covers it.
            let delete = unsafe { *info.cast::<u8>() } != 0;
            set_disposition(routes, h, delete, fallback)
        }
        FileSystem::FileDispositionInfoEx if size >= 4 => {
            // SAFETY: a FILE_DISPOSITION_INFO_EX is one DWORD of flags.
            let delete = unsafe { info.cast::<u32>().read_unaligned() } & 1 != 0;
            set_disposition(routes, h, delete, fallback)
        }
        FileSystem::FileRenameInfo | FileSystem::FileRenameInfoEx
            if size as usize >= std::mem::size_of::<FILE_RENAME_INFO>() =>
        {
            // SAFETY: `size` covers the fixed part of the structure.
            unsafe { rename_by_handle(routes, h, class, info.cast::<FILE_RENAME_INFO>(), size, fallback) }
        }
        _ => fallback(),
    }
}

/// Deletes (or undeletes) through a handle. The real call acts on the overwrite
/// copy; a whiteout hides what the layers would still show.
fn set_disposition(routes: &Routes, h: HANDLE, delete: bool, real: impl Fn() -> BOOL) -> BOOL {
    let rel = overwrite_rel_of(routes, h);
    let ok = real();
    if ok != 0
        && let Some(rel) = rel
        && routes.lower_provides(&rel)
    {
        if delete {
            let _ = routes.mark_deleted(&rel);
        } else {
            routes.clear_deleted(&rel);
        }
    }
    ok
}

/// Renames through a handle: a destination under the virtual root is redirected
/// into the overwrite layer, and the old name is hidden once that worked.
///
/// # Safety
/// `info` must point to `size` readable bytes holding a `FILE_RENAME_INFO`.
unsafe fn rename_by_handle(
    routes: &Routes,
    h: HANDLE,
    class: i32,
    info: *const FILE_RENAME_INFO,
    size: u32,
    real: impl Fn() -> BOOL,
) -> BOOL {
    let fail = |code| {
        sys::fail(code);
        0
    };
    let name_at = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
    // SAFETY: the fixed fields are within `size` (caller contract).
    let (root_dir, bytes) = unsafe { ((*info).RootDirectory, (*info).FileNameLength as usize) };
    if name_at + bytes > size as usize {
        return real(); // malformed: let the OS reject it
    }
    // SAFETY: `bytes` of name at `name_at` were just checked to be in bounds.
    let name = unsafe { std::slice::from_raw_parts(info.cast::<u8>().add(name_at).cast::<u16>(), bytes / 2) };
    let name = String::from_utf16_lossy(name);
    let name = name.trim_end_matches('\0');
    let name = name.strip_prefix("\\??\\").unwrap_or(name);
    let source = overwrite_rel_of(routes, h);
    let absolute = name.starts_with("\\\\") || name.get(1..3) == Some(":\\");
    if !root_dir.is_null() || !absolute {
        // Where this would land cannot be told; keep captured files put.
        return if source.is_some() { fail(ERROR_ACCESS_DENIED) } else { real() };
    }
    let hide_source = |to: Option<&str>| {
        if let Some(from) = &source
            && to.is_none_or(|to| crate::routes::fold(from) != crate::routes::fold(to))
            && routes.lower_provides(from)
        {
            let _ = routes.mark_deleted(from);
        }
    };
    let Some(dr) = routes.rel_under_root(name) else {
        let ok = real();
        if ok != 0 {
            hide_source(None);
        }
        return ok;
    };

    // SAFETY: the first DWORD is `Flags` (Ex) or `ReplaceIfExists`, its low byte.
    let first = unsafe { info.cast::<u32>().read_unaligned() };
    let replace = if class == FileSystem::FileRenameInfo { first & 0xFF != 0 } else { first & 1 != 0 };
    let same = source.as_ref().is_some_and(|from| crate::routes::fold(from) == crate::routes::fold(&dr));
    if let Some(parent) = util::parent_rel(&dr)
        && !routes.is_dir(&parent)
    {
        return fail(ERROR_PATH_NOT_FOUND);
    }
    if !same && let Some(existing) = routes.resolve_read(&dr) {
        if !replace {
            return fail(ERROR_ALREADY_EXISTS);
        }
        if existing.is_dir() {
            return fail(ERROR_ACCESS_DENIED);
        }
    }
    if routes.ensure_overwrite_parents(&dr).is_err() {
        return fail(ERROR_PATH_NOT_FOUND);
    }
    let Some(target) = crate::routes::normalize(&routes.overwrite_path(&dr).to_string_lossy()) else {
        return fail(ERROR_ACCESS_DENIED);
    };
    let target: Vec<u16> = target.encode_utf16().collect();
    let len = name_at + (target.len() + 1) * 2;
    let len = len.max(std::mem::size_of::<FILE_RENAME_INFO>());
    let mut buf = vec![0u64; len.div_ceil(8)]; // aligned for the HANDLE field
    let moved = buf.as_mut_ptr().cast::<u8>();
    // SAFETY: `buf` holds `len` zeroed bytes: the header, the name and its NUL.
    let ok = unsafe {
        moved.cast::<u32>().write(first);
        let out = moved.cast::<FILE_RENAME_INFO>();
        (*out).FileNameLength = (target.len() * 2) as u32;
        std::ptr::copy_nonoverlapping(target.as_ptr(), moved.add(name_at).cast::<u16>(), target.len());
        FileSystem::SetFileInformationByHandle(h, class, moved.cast::<c_void>(), len as u32)
    };
    if ok != 0 {
        routes.clear_deleted(&dr);
        hide_source(Some(&dr));
    }
    ok
}

fn imp_remove_directory_w(name: PCWSTR) -> BOOL {
    let fallback = || unsafe { FileSystem::RemoveDirectoryW(name) };
    let Some(routes) = routes() else { return fallback() };
    let Some(path) = (unsafe { sys::wide_to_string(name) }) else { return fallback() };
    let Some(rel) = routes.rel_under_root(&path) else { return fallback() };
    vfs_remove_dir(routes, &rel)
}

fn imp_remove_directory_a(name: PCSTR) -> BOOL {
    let fallback = || unsafe { FileSystem::RemoveDirectoryA(name) };
    let Some(routes) = routes() else { return fallback() };
    let Some(path) = (unsafe { sys::ansi_to_string(name) }) else { return fallback() };
    let Some(rel) = routes.rel_under_root(&path) else { return fallback() };
    vfs_remove_dir(routes, &rel)
}

/// RemoveDirectory: requires virtual emptiness, clears overwrite remnants
/// (whiteout markers), then hides lower providers.
fn vfs_remove_dir(routes: &Routes, rel: &str) -> BOOL {
    if rel.is_empty() || !routes.is_dir(rel) {
        sys::fail(ERROR_PATH_NOT_FOUND);
        return 0;
    }
    let (entries, _) = routes.enumerate(rel);
    if !entries.is_empty() {
        sys::fail(ERROR_DIR_NOT_EMPTY);
        return 0;
    }
    let ov = routes.overwrite_path(rel);
    if ov.exists() {
        // Merged view is empty: anything physically left inside is our own
        // bookkeeping (markers) — safe to drop recursively.
        let _ = std::fs::remove_dir_all(&ov);
    }
    if routes.lower_provides(rel) && routes.mark_deleted(rel).is_err() {
        sys::fail(ERROR_ACCESS_DENIED);
        return 0;
    }
    1
}

// ---------------------------------------------------------------------------
// Handle-relative NT opens
//
// `std::fs::remove_dir_all` (among others) lists a folder and then deletes its
// content with `NtCreateFile` relative to the folder's handle. That goes under
// every Win32 hook, and the handle of a mod folder is the mod folder itself.
// ---------------------------------------------------------------------------

/// The start of an `OBJECT_ATTRIBUTES`: all that is read here.
#[repr(C)]
struct ObjectAttributes {
    length: u32,
    root_directory: HANDLE,
}

type NtCreateFileFn = unsafe extern "system" fn(
    *mut HANDLE,
    u32,
    *const ObjectAttributes,
    *mut c_void,
    *const i64,
    u32,
    u32,
    u32,
    u32,
    *const c_void,
    u32,
) -> i32;
type NtOpenFileFn = unsafe extern "system" fn(*mut HANDLE, u32, *const ObjectAttributes, *mut c_void, u32, u32) -> i32;

static T_NT_CREATE_FILE: AtomicUsize = AtomicUsize::new(0);
static T_NT_OPEN_FILE: AtomicUsize = AtomicUsize::new(0);

const STATUS_ACCESS_DENIED: i32 = 0xC000_0022_u32 as i32;

/// `true` if a handle-relative open asks to delete something the view must not.
///
/// # Safety
/// `attributes` must be null or point to an `OBJECT_ATTRIBUTES`.
unsafe fn deletes_in_a_layer(access: u32, attributes: *const ObjectAttributes) -> bool {
    // The cheap tests come first: every file open in the process gets here.
    if !util::wants_delete(access) || attributes.is_null() {
        return false;
    }
    // SAFETY: not null, so a valid structure (caller contract).
    let folder = unsafe { (*attributes).root_directory };
    if folder.is_null() {
        return false;
    }
    let Some(_guard) = guard::enter() else { return false };
    let protected = || routes().is_some_and(|r| final_path(folder).is_some_and(|p| r.is_protected(&p)));
    std::panic::catch_unwind(protected).unwrap_or(true)
}

unsafe extern "system" fn det_nt_create_file(
    handle: *mut HANDLE,
    access: u32,
    attributes: *const ObjectAttributes,
    status: *mut c_void,
    allocation: *const i64,
    file_attributes: u32,
    share: u32,
    disposition: u32,
    options: u32,
    ea: *const c_void,
    ea_len: u32,
) -> i32 {
    let original = engine::trampoline::<NtCreateFileFn>(&T_NT_CREATE_FILE);
    // SAFETY: the caller's arguments, forwarded verbatim.
    match original {
        Some(original) if !unsafe { deletes_in_a_layer(access, attributes) } => unsafe {
            original(
                handle,
                access,
                attributes,
                status,
                allocation,
                file_attributes,
                share,
                disposition,
                options,
                ea,
                ea_len,
            )
        },
        _ => STATUS_ACCESS_DENIED,
    }
}

unsafe extern "system" fn det_nt_open_file(
    handle: *mut HANDLE,
    access: u32,
    attributes: *const ObjectAttributes,
    status: *mut c_void,
    share: u32,
    options: u32,
) -> i32 {
    let original = engine::trampoline::<NtOpenFileFn>(&T_NT_OPEN_FILE);
    // SAFETY: the caller's arguments, forwarded verbatim.
    match original {
        Some(original) if !unsafe { deletes_in_a_layer(access, attributes) } => unsafe {
            original(handle, access, attributes, status, share, options)
        },
        _ => STATUS_ACCESS_DENIED,
    }
}

// ---------------------------------------------------------------------------
// Install / uninstall
// ---------------------------------------------------------------------------

type HookSpec = (&'static str, usize, &'static AtomicUsize);

/// `(export name, detour address, trampoline slot)` for every hooked API.
fn hook_table() -> Vec<HookSpec> {
    vec![
        ("CreateFileW", det_create_file_w as *const () as usize, &T_CREATE_FILE_W),
        ("CreateFileA", det_create_file_a as *const () as usize, &T_CREATE_FILE_A),
        ("CreateFile2", det_create_file_2 as *const () as usize, &T_CREATE_FILE_2),
        ("FindFirstFileW", det_find_first_file_w as *const () as usize, &T_FIND_FIRST_FILE_W),
        ("FindFirstFileA", det_find_first_file_a as *const () as usize, &T_FIND_FIRST_FILE_A),
        ("FindFirstFileExW", det_find_first_file_ex_w as *const () as usize, &T_FIND_FIRST_FILE_EX_W),
        ("FindNextFileW", det_find_next_file_w as *const () as usize, &T_FIND_NEXT_FILE_W),
        ("FindNextFileA", det_find_next_file_a as *const () as usize, &T_FIND_NEXT_FILE_A),
        ("FindClose", det_find_close as *const () as usize, &T_FIND_CLOSE),
        ("GetFileAttributesW", det_get_file_attributes_w as *const () as usize, &T_GET_FILE_ATTRIBUTES_W),
        ("GetFileAttributesA", det_get_file_attributes_a as *const () as usize, &T_GET_FILE_ATTRIBUTES_A),
        ("GetFileAttributesExW", det_get_file_attributes_ex_w as *const () as usize, &T_GET_FILE_ATTRIBUTES_EX_W),
        ("GetFileAttributesExA", det_get_file_attributes_ex_a as *const () as usize, &T_GET_FILE_ATTRIBUTES_EX_A),
        ("DeleteFileW", det_delete_file_w as *const () as usize, &T_DELETE_FILE_W),
        ("DeleteFileA", det_delete_file_a as *const () as usize, &T_DELETE_FILE_A),
        (
            "SetFileInformationByHandle",
            det_set_file_information_by_handle as *const () as usize,
            &T_SET_FILE_INFORMATION_BY_HANDLE,
        ),
        ("NtCreateFile", det_nt_create_file as *const () as usize, &T_NT_CREATE_FILE),
        ("NtOpenFile", det_nt_open_file as *const () as usize, &T_NT_OPEN_FILE),
        ("CreateDirectoryW", det_create_directory_w as *const () as usize, &T_CREATE_DIRECTORY_W),
        ("CreateDirectoryA", det_create_directory_a as *const () as usize, &T_CREATE_DIRECTORY_A),
        ("SetFileAttributesW", det_set_file_attributes_w as *const () as usize, &T_SET_FILE_ATTRIBUTES_W),
        ("SetFileAttributesA", det_set_file_attributes_a as *const () as usize, &T_SET_FILE_ATTRIBUTES_A),
        ("CopyFileW", det_copy_file_w as *const () as usize, &T_COPY_FILE_W),
        ("CopyFileA", det_copy_file_a as *const () as usize, &T_COPY_FILE_A),
        ("MoveFileW", det_move_file_w as *const () as usize, &T_MOVE_FILE_W),
        ("MoveFileA", det_move_file_a as *const () as usize, &T_MOVE_FILE_A),
        ("MoveFileExW", det_move_file_ex_w as *const () as usize, &T_MOVE_FILE_EX_W),
        ("MoveFileExA", det_move_file_ex_a as *const () as usize, &T_MOVE_FILE_EX_A),
        ("RemoveDirectoryW", det_remove_directory_w as *const () as usize, &T_REMOVE_DIRECTORY_W),
        ("RemoveDirectoryA", det_remove_directory_a as *const () as usize, &T_REMOVE_DIRECTORY_A),
    ]
}

/// Installs every hook on `kernel32.dll`/`kernelbase.dll`/`ntdll.dll` (deduped
/// by resolved address — kernel32 forwards most of these to KernelBase).
///
/// # Safety
/// Must be called once, before application threads run (our injector calls
/// `openvfs_hook_install` on a remote thread while the app is suspended).
pub unsafe fn install_all() -> Result<(), String> {
    let modules = ["kernel32.dll", "kernelbase.dll", "ntdll.dll"];
    let mut hooked_addrs = std::collections::HashSet::new();
    let mut installed = Vec::new();
    let mut failures = Vec::new();
    for module in modules {
        let mw = sys::wide_str(module);
        for (name, detour, slot) in hook_table() {
            let Some(addr) = engine::proc_address(&mw, name) else {
                continue;
            };
            if !hooked_addrs.insert(addr) {
                continue; // forwarder: already patched
            }
            match unsafe { engine::install(addr, detour, slot, name) } {
                Ok(h) => installed.push(h),
                Err(e) => {
                    log::msg!("hook failed: {e}");
                    failures.push(e);
                }
            }
        }
    }
    if installed.is_empty() {
        return Err(format!("no hooks could be installed: {failures:?}"));
    }
    log::msg!("installed {} hooks ({} failures)", installed.len(), failures.len());
    let _ = HOOKS.set(Mutex::new(installed));
    Ok(())
}

/// Removes all installed hooks (restores original prologues).
///
/// # Safety
/// Dangerous if any thread is executing a hooked function; intended for
/// controlled teardown only.
pub unsafe fn uninstall_all() -> Result<(), String> {
    let Some(mutex) = HOOKS.get() else { return Ok(()) };
    let mut hooks = mutex.lock().map_err(|e| format!("{e}"))?;
    let mut first_err = None;
    while let Some(h) = hooks.pop() {
        if let Err(e) = unsafe { h.unhook() } {
            log::msg!("unhook failed: {e}");
            first_err.get_or_insert(e);
        }
    }
    match first_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}
