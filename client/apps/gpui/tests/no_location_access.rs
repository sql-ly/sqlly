//! Location guard: a database client has no reason to ask where the user
//! is. No shipped manifest may declare location access (the Windows
//! privacy indicator and the macOS prompt both key off those declarations),
//! and no shipped source may call a platform location API.

use std::path::{Path, PathBuf};

/// Declarations that grant or request location access.
const MANIFEST_TOKENS: &[&str] = &[
    "\"location\"",
    "personal-information.location",
    "nslocationwheninuse",
    "nslocationalways",
    "nslocationusage",
    "geolocation",
];

/// Platform location APIs (CoreLocation, WinRT Geolocator, web/Chromium
/// geolocation).
const SOURCE_TOKENS: &[&str] = &[
    "corelocation",
    "cllocationmanager",
    "geolocator",
    "devices::geolocation",
    "devices.geolocation",
    "nslocationwheninuse",
    "nslocationalways",
    "nslocationusage",
    "navigator.geolocation",
];

fn files_with_ext(dir: &Path, exts: &[&str], out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            files_with_ext(&path, exts, out);
        } else if path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| exts.contains(&ext))
        {
            out.push(path);
        }
    }
}

fn offenders(files: &[PathBuf], tokens: &[&str]) -> Vec<String> {
    let mut found = Vec::new();
    for path in files {
        let text = std::fs::read_to_string(path)
            .unwrap_or_default()
            .to_ascii_lowercase();
        for token in tokens {
            if text.contains(token) {
                found.push(format!("{} mentions {token}", path.display()));
            }
        }
    }
    found
}

// https://github.com/antares-sql/antares/issues/1038
#[test]
fn shipped_manifests_and_sources_never_ask_for_location() {
    let gpui = Path::new(env!("CARGO_MANIFEST_DIR"));
    let client = gpui.join("../..");

    let mut manifests = Vec::new();
    for dir in [
        gpui.join("resources"),
        gpui.join("scripts"),
        client.join("apps/macos/scripts"),
    ] {
        files_with_ext(
            &dir,
            &["plist", "entitlements", "xml", "xcprivacy", "appxmanifest"],
            &mut manifests,
        );
    }
    assert!(
        manifests
            .iter()
            .any(|p| p.ends_with("windows-store/AppxManifest.xml")),
        "the Windows Store manifest moved; update this guard"
    );
    assert!(
        manifests
            .iter()
            .any(|p| p.ends_with("resources/Info.plist")),
        "the macOS Info.plist moved; update this guard"
    );
    let found = offenders(&manifests, MANIFEST_TOKENS);
    assert!(found.is_empty(), "location access declared:\n{found:#?}");

    let mut sources = Vec::new();
    files_with_ext(&gpui.join("src"), &["rs"], &mut sources);
    files_with_ext(&client.join("crates"), &["rs", "toml"], &mut sources);
    sources.retain(|p| !p.components().any(|c| c.as_os_str() == "target"));
    assert!(sources.len() > 100, "source scan found too little");
    let found = offenders(&sources, SOURCE_TOKENS);
    assert!(found.is_empty(), "location API used:\n{found:#?}");
}
