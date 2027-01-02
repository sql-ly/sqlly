//! The tests of the command line, and every `sqlly-cli` they start, keep their
//! audit log in a folder of their own, never in the one of the person who runs
//! them.

#[ctor::ctor(unsafe)]
fn use_own_audit_folder() {
    let dir = std::env::temp_dir().join(format!("sqlly-cli-tests-{}", std::process::id()));
    // SAFETY: runs before main, before any test thread exists.
    unsafe { std::env::set_var("SQLLY_AUDIT_DIR", dir.join("audit-trail")) };
}
