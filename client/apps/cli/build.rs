fn main() {
    // Stack reserve: Windows defaults the main thread to 1 MB (vs 8 MB on
    // macOS and Linux). Building the clap command tree for the CLI's large
    // subcommand set needs ~1.8 MB in debug builds, so `sqlly-cli --version`
    // died with STATUS_STACK_OVERFLOW before `main` ran. Match the macOS
    // main-thread stack, as the GPUI app's build script does.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
            println!("cargo:rustc-link-arg-bins=/STACK:8388608");
        } else {
            println!("cargo:rustc-link-arg-bins=-Wl,--stack,8388608");
        }
    }
    println!("cargo:rerun-if-changed=build.rs");
}
