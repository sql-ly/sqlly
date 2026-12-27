//! Server names to file names that work on macOS, Linux and Windows, and back
//! through the manifest. Names come from a server and are not trusted.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::error::{Result, SsrsError};
use crate::model::{ItemKind, item_name, parent_path, path_key};
use crate::say;

/// Room for the export root in front of it under Windows' 260 characters.
const MAX_RELATIVE: usize = 180;
const MAX_COMPONENT_BYTES: usize = 100;
/// Files whose real path would be too long.
const LONG_FOLDER: &str = "_long";

/// Hands out one file per item, never the same one twice, whatever the case.
#[derive(Debug, Default)]
pub struct FileNamer {
    used: BTreeSet<String>,
}

impl FileNamer {
    /// Marks a file name as taken, such as the manifest's own.
    pub fn reserve(&mut self, relative: &str) {
        self.used.insert(path_key(relative));
    }

    /// Relative path with `/` separators.
    pub fn file_for(&mut self, path: &str, kind: ItemKind) -> String {
        let folder: Vec<String> = parent_path(path)
            .split('/')
            .filter(|p| !p.is_empty())
            .map(|p| safe_component(p, ""))
            .collect();
        let name = item_name(path);
        let extension = extension_for(kind, name);
        let mut relative = folder.join("/");
        if !relative.is_empty() {
            relative.push('/');
        }
        relative.push_str(&safe_component(name, extension));
        if relative.len() > MAX_RELATIVE {
            relative = format!("{LONG_FOLDER}/{}{extension}", short_hash(path));
        }
        let mut candidate = relative.clone();
        let mut n = 2;
        while !self.used.insert(path_key(&candidate)) {
            let stem = relative.strip_suffix(extension).unwrap_or(&relative);
            candidate = format!("{stem}~{n}{extension}");
            n += 1;
        }
        candidate
    }
}

/// Resources keep the extension that is part of their name.
fn extension_for(kind: ItemKind, name: &str) -> &'static str {
    let wanted = match kind {
        ItemKind::Report => ".rdl",
        ItemKind::DataSource => ".rds",
        ItemKind::DataSet => ".rsd",
        ItemKind::ReportPart => ".rsc",
        ItemKind::PowerBiReport => ".pbix",
        ItemKind::ExcelWorkbook => ".xlsx",
        ItemKind::Kpi => ".kpi.json",
        _ => "",
    };
    // `Budget.xlsx` is already called that on the server.
    if !wanted.is_empty()
        && name.to_ascii_lowercase().ends_with(wanted)
        && kind == ItemKind::ExcelWorkbook
    {
        ""
    } else {
        wanted
    }
}

/// Percent-escapes what any of the three systems refuses or treats specially.
fn safe_component(name: &str, extension: &str) -> String {
    let mut out = String::with_capacity(name.len() + extension.len());
    let last = name.chars().count().saturating_sub(1);
    for (i, c) in name.chars().enumerate() {
        let illegal = matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' | '%')
            || c.is_control()
            // Text that reorders or hides the rest of a name.
            || matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}');
        // `.git`, `.` and `..`; Windows drops trailing dots and spaces.
        let hidden = i == 0 && matches!(c, '.' | ' ');
        let trailing = i == last && matches!(c, '.' | ' ');
        if illegal || hidden || trailing {
            let mut buffer = [0u8; 4];
            for byte in c.encode_utf8(&mut buffer).bytes() {
                out.push_str(&format!("%{byte:02X}"));
            }
        } else {
            out.push(c);
        }
    }
    if out.is_empty() {
        out.push_str("%00");
    }
    let stem = out
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let device = matches!(
        stem.trim_end(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|port| {
        let number = stem.trim_end().strip_prefix(port);
        number.is_some_and(|n| {
            let mut n = n.chars();
            // Windows takes the raised digits for digits.
            matches!(n.next(), Some('0'..='9' | '¹' | '²' | '³')) && n.next().is_none()
        })
    });
    // Our own folder, so a server folder of that name cannot mix with it.
    if device || out.eq_ignore_ascii_case(LONG_FOLDER) {
        let first = out.remove(0);
        out = format!("%{:02X}{out}", first as u32);
    }
    if out.len() + extension.len() > MAX_COMPONENT_BYTES {
        let hash = short_hash(name);
        let mut end = MAX_COMPONENT_BYTES - extension.len() - hash.len() - 1;
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
        out = format!("{}~{hash}", out.trim_end_matches(['.', ' ']));
    }
    out.push_str(extension);
    out
}

/// One spelling for one place, also through a link. Windows answers with
/// `\\?\C:\...`, which few people know and few programs take, so that goes
/// when what is left means the same place.
pub(crate) fn canonical(path: &Path) -> std::io::Result<PathBuf> {
    let full = path.canonicalize()?;
    let plain = full.to_str().and_then(without_verbatim).map(PathBuf::from);
    Ok(match plain {
        Some(plain) if plain.canonicalize().is_ok_and(|p| p == full) => plain,
        _ => full,
    })
}

fn without_verbatim(path: &str) -> Option<String> {
    let rest = path.strip_prefix(r"\\?\")?;
    if let Some(share) = rest.strip_prefix(r"UNC\") {
        return Some(format!(r"\\{share}"));
    }
    let drive = rest.as_bytes();
    (drive.first()?.is_ascii_alphabetic() && drive.get(1..3)? == br":\").then(|| rest.to_owned())
}

fn short_hash(text: &str) -> String {
    sha256_hex(text.as_bytes())[..12].to_owned()
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A file named by a manifest, inside `root` and nowhere else. The manifest
/// may come from anyone, so symlinks that lead out are refused as well.
pub fn resolve(root: &Path, relative: &str) -> Result<PathBuf> {
    let refuse = || {
        SsrsError::Invalid(say!(
            "errors.file_path",
            "the file path {path} is not allowed",
            path = format!("{relative:?}")
        ))
    };
    let path = Path::new(relative);
    if relative.is_empty()
        || relative.contains(['\\', '\0', ':'])
        || !path.components().all(|c| matches!(c, Component::Normal(_)))
    {
        return Err(refuse());
    }
    let full = root.join(path);
    let root = root.canonicalize()?;
    // The nearest parent that exists decides where the file really is.
    let mut probe = full.as_path();
    loop {
        match probe.canonicalize() {
            Ok(real) if real.starts_with(&root) => return Ok(full),
            Ok(_) => return Err(refuse()),
            Err(_) => probe = probe.parent().ok_or_else(refuse)?,
        }
    }
}

/// A catalog path that is safe to send to a server.
pub fn check_item_path(path: &str) -> Result<()> {
    let bad = !path.starts_with('/')
        || path.len() < 2
        || path[1..].split('/').any(|part| {
            part.trim().is_empty()
                || matches!(part, "." | "..")
                || part.chars().any(char::is_control)
        });
    if bad {
        return Err(SsrsError::Invalid(say!(
            "errors.item_path",
            "{path} is not a valid report path",
            path = format!("{path:?}")
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_names_stay_readable() {
        let mut namer = FileNamer::default();
        assert_eq!(
            namer.file_for("/Sales/Daily Orders", ItemKind::Report),
            "Sales/Daily Orders.rdl"
        );
        assert_eq!(
            namer.file_for("/Data Sources/Sales", ItemKind::DataSource),
            "Data Sources/Sales.rds"
        );
        assert_eq!(namer.file_for("/logo.png", ItemKind::Resource), "logo.png");
        assert_eq!(
            namer.file_for("/Ünïcode/報告", ItemKind::Report),
            "Ünïcode/報告.rdl"
        );
        assert_eq!(
            namer.file_for("/Budget.xlsx", ItemKind::ExcelWorkbook),
            "Budget.xlsx"
        );
    }

    #[test]
    fn hostile_names_cannot_leave_the_folder_or_break_windows() {
        let mut namer = FileNamer::default();
        for (path, expected) in [
            ("/../../etc/passwd", "%2E%2E/%2E%2E/etc/passwd"),
            ("/a\\..\\b", "a%5C..%5Cb"),
            ("/C:evil", "C%3Aevil"),
            ("/.git/hooks", "%2Egit/hooks"),
            ("/CON", "%43ON"),
            ("/com1.txt", "%63om1.txt"),
            ("/com1 .txt", "%63om1 .txt"),
            ("/LPT².txt", "%4CPT².txt"),
            ("/com10.txt", "com10.txt"),
            ("/ends with dot.", "ends with dot%2E"),
            ("/100%", "100%25"),
        ] {
            let file = namer.file_for(path, ItemKind::Resource);
            // `..` in the middle of a component is harmless without separators.
            assert_eq!(file, expected, "{path}");
            let root = tempfile::tempdir().unwrap();
            assert!(resolve(root.path(), &file).is_ok(), "{file}");
        }
    }

    #[test]
    fn a_place_is_shown_the_way_people_write_it() {
        for (from, to) in [
            (r"\\?\C:\Reports\a b", Some(r"C:\Reports\a b")),
            (r"\\?\UNC\files\reports", Some(r"\\files\reports")),
            (r"\\?\Volume{1}\x", None),
            (r"C:\Reports", None),
            ("/reports", None),
        ] {
            assert_eq!(without_verbatim(from).as_deref(), to, "{from}");
        }
        let folder = tempfile::tempdir().unwrap();
        let found = canonical(folder.path()).unwrap();
        assert!(!found.to_string_lossy().contains('?'), "{found:?}");
        assert_eq!(
            found.canonicalize().unwrap(),
            folder.path().canonicalize().unwrap()
        );
    }

    #[test]
    fn collisions_and_long_names() {
        let mut namer = FileNamer::default();
        assert_eq!(namer.file_for("/A", ItemKind::Report), "A.rdl");
        assert_eq!(namer.file_for("/a", ItemKind::Report), "a~2.rdl");
        assert_eq!(namer.file_for("/A.rdl", ItemKind::Resource), "A.rdl~2");
        let long = format!("/{}", "é".repeat(200));
        let file = namer.file_for(&long, ItemKind::Report);
        assert!(file.len() <= MAX_COMPONENT_BYTES && file.ends_with(".rdl"));
        let deep = format!("{}/x", "/folder name of some length".repeat(20));
        assert!(
            namer
                .file_for(&deep, ItemKind::Report)
                .starts_with("_long/")
        );
    }

    #[test]
    fn manifest_paths_are_checked() {
        let root = tempfile::tempdir().unwrap();
        for bad in ["", "../x", "a/../../x", "/etc/passwd", "C:x", "a\\b", "./x"] {
            assert!(resolve(root.path(), bad).is_err(), "{bad}");
        }
        assert!(resolve(root.path(), "a/b.rdl").is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_out_are_refused() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("out")).unwrap();
        assert!(resolve(root.path(), "out/x.rdl").is_err());
    }

    #[test]
    fn item_paths() {
        assert!(check_item_path("/A/B c").is_ok());
        for bad in ["", "/", "A", "/A//B", "/A/../B", "/A/", "/a\nb"] {
            assert!(check_item_path(bad).is_err(), "{bad:?}");
        }
    }
}
