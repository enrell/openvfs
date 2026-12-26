//! Thread-local recursion guard.
//!
//! Our detours perform real file operations internally (probing layer
//! directories, copying up files for write capture, building directory
//! listings). Those operations would re-enter the very hooks we installed.
//! Every detour starts by calling [`enter`]; if the guard is already held on
//! this thread, the detour passes the call straight to the original function.

use std::cell::Cell;

use windows_sys::Win32::Foundation::{GetLastError, SetLastError};

thread_local! {
    static DEPTH: Cell<u32> = const { Cell::new(0) };
}

/// Runs `f`, leaving the thread's last-error code as it was. Touching a
/// thread-local can reset it (windows-gnu emulates them with `TlsGetValue`),
/// and both the code we probe with and our caller read it afterwards.
fn keeping_last_error<T>(f: impl FnOnce() -> T) -> T {
    // SAFETY: reading this thread's last-error slot has no preconditions.
    let code = unsafe { GetLastError() };
    let out = f();
    // SAFETY: as above, for writing it.
    unsafe { SetLastError(code) };
    out
}

/// RAII guard; while it is alive this thread is "inside" the hook layer.
pub struct Guard {
    _private: (),
}

impl Drop for Guard {
    fn drop(&mut self) {
        keeping_last_error(|| DEPTH.with(|d| d.set(d.get().saturating_sub(1))));
    }
}

/// Enters the guarded region. Returns `None` if this thread is already inside
/// the hook layer — callers must then call the original function directly.
#[must_use]
pub fn enter() -> Option<Guard> {
    keeping_last_error(|| {
        DEPTH.with(|d| {
            if d.get() == 0 {
                d.set(1);
                Some(Guard { _private: () })
            } else {
                None
            }
        })
    })
}
