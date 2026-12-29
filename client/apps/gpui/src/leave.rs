//! How the desktop app's process ends once everything is saved.
//!
//! `exit()` destroys the global objects of C++ libraries while other threads
//! keep running. DuckDB reads such an object (its keyword table) for every
//! statement, so quitting during a local query could crash the process on its
//! way out, and macOS then reports that SQLLY quit unexpectedly. DuckDB offers
//! no way to stop a statement that is being parsed. Nothing SQLLY needs runs
//! in that cleanup: saved work is on disk by then, logs are unbuffered, and an
//! open DuckDB file is not closed by it either. So the process ends without it.
//!
//! Windows ends the other threads before libraries clean up.

/// End the process with `code` now, without any cleanup.
#[cfg(unix)]
pub fn now(code: i32) -> ! {
    // SAFETY: `_exit` only ends the process.
    unsafe { libc::_exit(code) }
}

/// Make the `exit(0)` at the end of a normal quit skip the libraries' cleanup.
/// For macOS, where AppKit calls `exit` itself and never returns to us. Call it
/// while quitting: exit handlers run last registered first, so this one comes
/// before the cleanup of everything used until now.
#[cfg(target_os = "macos")]
pub fn skip_cleanup_on_exit() {
    extern "C" fn leave() {
        now(0)
    }
    // SAFETY: `leave` is a plain function that lives as long as the process.
    if unsafe { libc::atexit(leave) } != 0 {
        tracing::warn!("could not register the exit handler");
    }
}
