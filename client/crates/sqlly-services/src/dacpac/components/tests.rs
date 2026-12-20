use std::io::Write as _;
use std::path::Path;

use sha2::{Digest, Sha512};

use super::install::test_support;
use super::*;

const DEPS: &str = r#"{
  "runtimeTarget": { "name": ".NETCoreApp,Version=v10.0", "signature": "" },
  "targets": {
    ".NETCoreApp,Version=v10.0": {
      "sqlly-dacfx/1.0.0": { "runtime": { "sqlly-dacfx.dll": {} } },
      "Microsoft.SqlServer.DacFx/170.6.60": {
        "runtime": { "lib/net8.0/Microsoft.SqlServer.Dac.dll": {} },
        "resources": { "lib/net8.0/de/Microsoft.SqlServer.Dac.resources.dll": { "locale": "de" } }
      },
      "Nothing.Here/1.0.0": { "runtime": { "lib/net8.0/_._": {} } },
      "Native.Thing/1.0.0": {
        "runtime": { "lib/netstandard2.0/_._": {} },
        "runtimeTargets": {
          "runtimes/win-x64/native/thing.dll": { "rid": "win-x64", "assetType": "native" },
          "runtimes/osx/native/libthing.dylib": { "rid": "osx", "assetType": "native" },
          "runtimes/linux-x64/native/libthing.so": { "rid": "linux-x64", "assetType": "native" },
          "runtimes/linux-arm64/native/libthing.so": { "rid": "linux-arm64", "assetType": "native" },
          "runtimes/osx-arm64/native/libthing.dylib": { "rid": "osx-arm64", "assetType": "native" },
          "runtimes/osx-x64/native/libthing.dylib": { "rid": "osx-x64", "assetType": "native" },
          "runtimes/win-arm64/native/thing.dll": { "rid": "win-arm64", "assetType": "native" }
        }
      }
    }
  },
  "libraries": {
    "sqlly-dacfx/1.0.0": { "type": "project", "serviceable": false, "sha512": "" },
    "Microsoft.SqlServer.DacFx/170.6.60": {
      "type": "package", "serviceable": true,
      "sha512": "sha512-AAAA", "path": "microsoft.sqlserver.dacfx/170.6.60"
    },
    "Native.Thing/1.0.0": {
      "type": "package", "serviceable": true,
      "sha512": "sha512-content", "path": "native.thing/1.0.0"
    },
    "Nothing.Here/1.0.0": {
      "type": "package", "serviceable": true,
      "sha512": "sha512-content", "path": "nothing.here/1.0.0"
    }
  }
}"#;

const HASHES: &str = r#"{ "version": 1, "nupkgSha512": {
  "Microsoft.SqlServer.DacFx/170.6.60": "AAAA", "Native.Thing/1.0.0": "BBBB",
  "Nothing.Here/1.0.0": "CCCC" } }"#;

const CONFIG: &str = r#"{ "runtimeOptions": { "tfm": "net10.0",
  "framework": { "name": "Microsoft.NETCore.App", "version": "10.0.0" } } }"#;

fn helper_in(folder: &Path, deps: &str) -> std::path::PathBuf {
    let helper = folder.join(HELPER_DLL);
    std::fs::write(&helper, b"MZ").expect("dll");
    std::fs::write(folder.join("sqlly-dacfx.deps.json"), deps).expect("deps");
    std::fs::write(folder.join("sqlly-dacfx.runtimeconfig.json"), CONFIG).expect("config");
    std::fs::write(folder.join("sqlly-dacfx.packages.json"), HASHES).expect("hashes");
    helper
}

#[test]
fn the_manifest_lists_packages_and_only_this_systems_native_files() {
    let folder = tempfile::tempdir().expect("tempdir");
    let manifest = HelperManifest::read(&helper_in(folder.path(), DEPS)).expect("reads");
    assert_eq!(manifest.runtime_major, 10);
    assert_eq!(manifest.dacfx_version(), Some("170.6.60"));
    // Nothing.Here has no files for any system, so it is not fetched.
    assert_eq!(manifest.packages.len(), 2);
    let dacfx = &manifest.packages[0];
    assert_eq!(dacfx.path, "microsoft.sqlserver.dacfx/170.6.60");
    assert_eq!(dacfx.sha512, "AAAA");
    assert_eq!(dacfx.files.len(), 2);
    let native = &manifest.packages[1];
    // `_._` is a placeholder, never a file to fetch.
    assert!(native.files.iter().all(|file| !file.ends_with("_._")));
    let rid = runtime_rid();
    assert!(native.files.iter().any(|file| file.contains(&rid)));
    // No other operating system's libraries.
    let other = if cfg!(windows) { "osx" } else { "win" };
    assert!(native.files.iter().all(|file| !file.contains(other)));
}

#[test]
fn a_manifest_path_that_escapes_the_packages_folder_is_refused() {
    let folder = tempfile::tempdir().expect("tempdir");
    let evil = DEPS.replace("lib/net8.0/Microsoft.SqlServer.Dac.dll", "../../evil.dll");
    assert!(HelperManifest::read(&helper_in(folder.path(), &evil)).is_err());
    let evil = DEPS.replace(
        "\"path\": \"native.thing/1.0.0\"",
        "\"path\": \"/etc/native\"",
    );
    assert!(HelperManifest::read(&helper_in(folder.path(), &evil)).is_err());
}

#[test]
fn a_package_without_a_nupkg_hash_is_refused() {
    let folder = tempfile::tempdir().expect("tempdir");
    let helper = helper_in(folder.path(), DEPS);
    std::fs::write(
        folder.path().join("sqlly-dacfx.packages.json"),
        r#"{ "version": 1, "nupkgSha512": { "Native.Thing/1.0.0": "BBBB" } }"#,
    )
    .expect("hashes");
    assert!(HelperManifest::read(&helper).is_err());
}

#[test]
fn safe_relative_paths() {
    assert!(safe_relative("lib/net8.0/a.dll"));
    for bad in ["", "/a", "a/../b", "a\\b", "C:/a", "a//b", "./a"] {
        assert!(!safe_relative(bad), "{bad}");
    }
}

#[test]
fn nothing_is_ready_until_every_package_is_unpacked() {
    let helper_folder = tempfile::tempdir().expect("tempdir");
    let components = tempfile::tempdir().expect("tempdir");
    let helper = helper_in(helper_folder.path(), DEPS);
    let settings = DacpacSettings {
        helper_path: Some(helper),
        components_folder: Some(components.path().to_path_buf()),
        runtime: RuntimeChoice::Downloaded,
        ..DacpacSettings::default()
    };
    let before = status(&settings);
    assert!(before.manifest.is_some());
    assert_eq!(before.missing_packages.len(), 2);
    assert!(before.runtime.is_none());
    assert!(!before.ready());
    assert!(before.installable());
    let error = launch(&settings).expect_err("not ready");
    assert_eq!(
        error.kind,
        crate::dacpac::DacpacErrorKind::ComponentsNotInstalled
    );

    // Unpack both packages and fake a downloaded runtime.
    let packages = components.path().join("packages");
    for package in &before.missing_packages {
        let folder = packages.join(&package.path);
        for file in &package.files {
            let path = folder.join(file);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(&path, b"x").expect("file");
        }
        std::fs::write(folder.join(INSTALLED_MARKER), &package.sha512).expect("marker");
    }
    let root = components.path().join("dotnet").join("10.0.16");
    std::fs::create_dir_all(root.join("shared/Microsoft.NETCore.App/10.0.16")).expect("mkdir");
    std::fs::write(root.join(DOTNET_PROGRAM), b"").expect("dotnet");

    let after = status(&settings);
    assert!(after.ready(), "{after:?}");
    let launch = launch(&settings).expect("ready");
    assert_eq!(launch.args[0], "exec");
    assert_eq!(launch.args[1], "--additionalprobingpath");
    assert_eq!(launch.args[2], packages.as_os_str());
    assert!(launch.env.iter().any(|(key, _)| key == "DOTNET_ROOT"));
}

#[test]
fn a_package_from_another_hash_is_not_installed() {
    let packages = tempfile::tempdir().expect("tempdir");
    let package = PackageNeed {
        id: "A".into(),
        version: "1.0.0".into(),
        path: "a/1.0.0".into(),
        sha512: "NEW".into(),
        files: vec!["lib/a.dll".into()],
    };
    let folder = packages.path().join("a/1.0.0");
    std::fs::create_dir_all(folder.join("lib")).expect("mkdir");
    std::fs::write(folder.join("lib/a.dll"), b"x").expect("file");
    std::fs::write(folder.join(INSTALLED_MARKER), "OLD").expect("marker");
    assert!(!package_installed(packages.path(), &package));
    std::fs::write(folder.join(INSTALLED_MARKER), "NEW").expect("marker");
    assert!(package_installed(packages.path(), &package));
}

#[test]
fn only_the_listed_files_leave_the_nupkg() {
    let work = tempfile::tempdir().expect("tempdir");
    let nupkg = work.path().join("a.1.0.0.nupkg");
    {
        let file = std::fs::File::create(&nupkg).expect("create");
        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default();
        for (name, body) in [
            ("lib/net8.0/A.dll", "dll"),
            ("lib/net8.0/A+B.dll", "plus"),
            ("tools/install.ps1", "script"),
        ] {
            let stored = name.replace('+', "%2B");
            zip.start_file(stored, options).expect("entry");
            zip.write_all(body.as_bytes()).expect("write");
        }
        zip.finish().expect("finish");
    }
    let packages = work.path().join("packages");
    let package = PackageNeed {
        id: "A".into(),
        version: "1.0.0".into(),
        path: "a/1.0.0".into(),
        sha512: "HASH".into(),
        files: vec!["lib/net8.0/A.dll".into(), "lib/net8.0/A+B.dll".into()],
    };
    test_support::unpack(&nupkg, &packages, &package).expect("unpacks");
    let folder = packages.join("a/1.0.0");
    assert_eq!(
        std::fs::read_to_string(folder.join("lib/net8.0/A.dll")).expect("dll"),
        "dll"
    );
    assert_eq!(
        std::fs::read_to_string(folder.join("lib/net8.0/A+B.dll")).expect("dll"),
        "plus"
    );
    assert!(!folder.join("tools").exists());
    assert!(package_installed(&packages, &package));
}

#[test]
fn hashes_are_compared_in_both_spellings() {
    let digest = Sha512::digest(b"hello");
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD.encode(digest);
    assert!(test_support::expected_hex_matches(
        &hex.to_uppercase(),
        &digest
    ));
    assert!(test_support::expected_base64_matches(&b64, &digest));
    assert!(!test_support::expected_base64_matches("AAAA", &digest));
}

#[test]
fn the_runtime_archive_comes_from_the_latest_release_for_this_system() {
    let json = r#"{ "latest-runtime": "10.0.16", "releases": [
      { "runtime": { "version": "10.0.16", "files": [
        { "name": "dotnet-runtime-osx-arm64.pkg", "rid": "osx-arm64", "url": "https://builds.dotnet.microsoft.com/dotnet/Runtime/10.0.16/x.pkg", "hash": "aa" },
        { "name": "dotnet-runtime-osx-arm64.tar.gz", "rid": "osx-arm64", "url": "https://builds.dotnet.microsoft.com/dotnet/Runtime/10.0.16/x.tar.gz", "hash": "bb" },
        { "name": "dotnet-runtime-win-x64.zip", "rid": "win-x64", "url": "https://builds.dotnet.microsoft.com/dotnet/Runtime/10.0.16/x.zip", "hash": "cc" }
      ] } },
      { "runtime": { "version": "10.0.15", "files": [] } }
    ] }"#;
    let (version, name, url) =
        test_support::pick(json, "https://mirror.example/dotnet/", "osx-arm64").expect("found");
    assert_eq!(version, "10.0.16");
    assert_eq!(name, "dotnet-runtime-10.0.16-osx-arm64.tar.gz");
    assert_eq!(
        url,
        "https://mirror.example/dotnet/Runtime/10.0.16/x.tar.gz"
    );
    let (_, name, _) = test_support::pick(json, DOTNET_FEED, "win-x64").expect("found");
    assert!(name.ends_with(".zip"));
    assert!(test_support::pick(json, DOTNET_FEED, "linux-arm64").is_none());
}

#[test]
fn pruning_keeps_only_the_current_versions() {
    let packages = tempfile::tempdir().expect("tempdir");
    for path in ["a/1.0.0", "a/0.9.0", "b/2.0.0"] {
        std::fs::create_dir_all(packages.path().join(path)).expect("mkdir");
    }
    test_support::prune(packages.path(), &["a/1.0.0".to_string()]);
    assert!(packages.path().join("a/1.0.0").exists());
    assert!(!packages.path().join("a/0.9.0").exists());
    assert!(!packages.path().join("b").exists());
}

#[test]
fn settings_round_trip_and_clamp() {
    let folder = tempfile::tempdir().expect("tempdir");
    let path = folder.path().join("dacpac.json");
    let mut settings = DacpacSettings {
        runtime: RuntimeChoice::Custom,
        package_feed: "https://mirror.example/nuget".into(),
        publish_cancel_grace_seconds: 5,
        ..DacpacSettings::default()
    };
    settings.accept("1.2.3");
    settings.save_to(&path).expect("saves");
    let loaded = DacpacSettings::load_from(&path);
    assert_eq!(loaded, settings);
    assert_eq!(loaded.package_feed(), "https://mirror.example/nuget/");
    assert_eq!(
        loaded.publish_grace().as_secs(),
        u64::from(MIN_PUBLISH_GRACE)
    );
    assert_eq!(DacpacSettings::default().package_feed(), NUGET_FEED);
    // A file from an older version fills in what it lacks.
    std::fs::write(&path, r#"{"runtime":"system"}"#).expect("write");
    let old = DacpacSettings::load_from(&path);
    assert_eq!(old.runtime, RuntimeChoice::System);
    assert!(old.remove_old_versions);
    for choice in RuntimeChoice::ALL {
        assert_eq!(RuntimeChoice::from_key(choice.key()), Some(choice));
    }
}

#[test]
fn the_system_runtime_must_have_the_right_major_version() {
    let root = tempfile::tempdir().expect("tempdir");
    let dotnet = root.path().join(DOTNET_PROGRAM);
    std::fs::write(&dotnet, b"").expect("dotnet");
    for version in ["8.0.20", "10.0.7", "10.0.12", "11.0.0-preview.1"] {
        std::fs::create_dir_all(
            root.path()
                .join("shared/Microsoft.NETCore.App")
                .join(version),
        )
        .expect("mkdir");
    }
    assert_eq!(newest_framework(&dotnet, 10).as_deref(), Some("10.0.12"));
    assert_eq!(newest_framework(&dotnet, 9), None);
    assert_eq!(newest_framework(&dotnet, 11), None);
}

#[test]
fn install_refuses_without_consent() {
    let settings = DacpacSettings::default();
    let error = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(install(&settings, &Default::default(), &mut |_| {}))
        .expect_err("refused");
    assert_eq!(
        error.kind,
        crate::dacpac::DacpacErrorKind::ComponentsNotInstalled
    );
}
