//! The zip side of a VPAX file. The files come from other people, so every
//! size is bounded while reading, whatever the headers claim, and nothing is
//! written to disk.

use std::io::{Cursor, Read};

use memchr::memmem;

/// Largest file opened.
pub const MAX_ARCHIVE_BYTES: u64 = 256 << 20;
/// A VPAX file has five or six entries.
const MAX_ENTRIES: usize = 64;
/// Largest unpacked size of all parts read together.
const MAX_UNPACKED_BYTES: u64 = 512 << 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PackageError {
    TooLarge,
    TooManyEntries,
    /// An entry name that is no plain part name, given twice, or encrypted.
    BadEntry(String),
    /// Not a zip file, or a damaged one.
    Damaged(String),
    /// A zip file without the named part.
    Missing(String),
}

impl std::fmt::Display for PackageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge => f.write_str("The file is too large to open safely"),
            Self::TooManyEntries => f.write_str("The file has too many entries for a VPAX file"),
            Self::BadEntry(name) => write!(f, "The file has an entry that is not allowed: {name}"),
            Self::Damaged(e) => write!(f, "The file is not a readable VPAX file: {e}"),
            Self::Missing(name) => write!(f, "The file has no {name}, so it is not a VPAX file"),
        }
    }
}

impl std::error::Error for PackageError {}

fn plain_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('/')
        && !name.contains(['\\', ':', '\0'])
        && !name.split('/').any(|part| part == ".." || part == ".")
}

/// The parts of a VPAX file named in `wanted`, in that order. The first must
/// be there; a missing later one is `None`. Names are compared without case,
/// as Open Packaging does.
pub fn read_parts(archive: &[u8], wanted: &[&str]) -> Result<Vec<Option<Vec<u8>>>, PackageError> {
    read_parts_within(archive, wanted, MAX_UNPACKED_BYTES)
}

/// [`read_parts`] with a smaller bound on the unpacked size of all of them.
pub fn read_parts_within(
    archive: &[u8],
    wanted: &[&str],
    max_unpacked: u64,
) -> Result<Vec<Option<Vec<u8>>>, PackageError> {
    if archive.len() as u64 > MAX_ARCHIVE_BYTES {
        return Err(PackageError::TooLarge);
    }
    // Counted before the zip reader builds its index, which it does for every
    // directory record it finds.
    let records = memmem::find_iter(archive, b"PK\x01\x02")
        .take(MAX_ENTRIES + 1)
        .count();
    if records > MAX_ENTRIES {
        return Err(PackageError::TooManyEntries);
    }
    let damaged = |e: zip::result::ZipError| PackageError::Damaged(e.to_string());
    let mut zip = zip::ZipArchive::new(Cursor::new(archive)).map_err(damaged)?;
    if zip.has_duplicate_names() {
        return Err(PackageError::BadEntry("the same name twice".into()));
    }
    let mut names: Vec<String> = Vec::with_capacity(zip.len());
    for index in 0..zip.len() {
        let entry = zip.by_index_raw(index).map_err(damaged)?;
        let name = entry.name().map_err(damaged)?.into_owned();
        let lower = name.to_lowercase();
        if !plain_name(&name) || entry.encrypted() || names.contains(&lower) {
            return Err(PackageError::BadEntry(name));
        }
        names.push(lower);
    }
    let mut left = max_unpacked;
    let mut out = Vec::with_capacity(wanted.len());
    for (nth, part) in wanted.iter().enumerate() {
        let Some(index) = names.iter().position(|n| *n == part.to_lowercase()) else {
            if nth == 0 {
                return Err(PackageError::Missing((*part).to_string()));
            }
            out.push(None);
            continue;
        };
        let entry = zip.by_index(index).map_err(damaged)?;
        let mut bytes = Vec::new();
        // One byte past the budget tells "too large" from "exactly full".
        entry
            .take(left + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| PackageError::Damaged(e.to_string()))?;
        if bytes.len() as u64 > left {
            return Err(PackageError::TooLarge);
        }
        left -= bytes.len() as u64;
        out.push(Some(bytes));
    }
    Ok(out)
}

/// Reads a file for [`read_parts`] without loading more than the limit.
pub fn read_file(path: &std::path::Path) -> Result<Vec<u8>, String> {
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    file.take(MAX_ARCHIVE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_ARCHIVE_BYTES {
        return Err(PackageError::TooLarge.to_string());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::xlsx::zip_archive;

    fn archive(entries: &[(&str, &str)]) -> Vec<u8> {
        let entries: Vec<(String, Vec<u8>)> = entries
            .iter()
            .map(|(name, text)| ((*name).to_string(), text.as_bytes().to_vec()))
            .collect();
        zip_archive(&entries)
    }

    #[test]
    fn named_parts_are_read_and_an_optional_one_may_be_missing() {
        let zip = archive(&[("daxmodel.json", "{}"), ("[Content_Types].xml", "<x/>")]);
        let parts = read_parts(&zip, &["DaxModel.json", "Model.bim"]).unwrap();
        assert_eq!(parts, [Some(b"{}".to_vec()), None]);
        assert_eq!(
            read_parts(&zip, &["Model.bim"]),
            Err(PackageError::Missing("Model.bim".into()))
        );
    }

    #[test]
    fn a_name_that_leaves_the_package_or_repeats_is_refused() {
        for name in ["../DaxModel.json", "/etc/x", "a\\b", "C:x", "a/../../b"] {
            let zip = archive(&[("DaxModel.json", "{}"), (name, "x")]);
            assert!(
                matches!(
                    read_parts(&zip, &["DaxModel.json"]),
                    Err(PackageError::BadEntry(_))
                ),
                "{name}"
            );
        }
        for twice in ["DaxModel.json", "DAXMODEL.JSON"] {
            let zip = archive(&[("DaxModel.json", "{}"), (twice, "x")]);
            assert!(read_parts(&zip, &["DaxModel.json"]).is_err(), "{twice}");
        }
    }

    #[test]
    fn the_unpacked_size_is_bounded_by_what_is_read() {
        let zeros = "0".repeat(100_000);
        let zip = archive(&[("DaxModel.json", &zeros), ("Model.bim", &zeros)]);
        assert!(zip.len() < 10_000, "it packs well");
        let wanted = ["DaxModel.json", "Model.bim"];
        assert!(read_parts_within(&zip, &wanted, 200_000).is_ok());
        assert_eq!(
            read_parts_within(&zip, &wanted, 199_999),
            Err(PackageError::TooLarge)
        );
    }

    #[test]
    fn many_entries_and_other_files_are_refused() {
        let names: Vec<String> = (0..=MAX_ENTRIES).map(|i| format!("{i}.json")).collect();
        let entries: Vec<(&str, &str)> = names.iter().map(|n| (n.as_str(), "x")).collect();
        assert_eq!(
            read_parts(&archive(&entries), &["0.json"]),
            Err(PackageError::TooManyEntries)
        );
        assert!(matches!(
            read_parts(b"not a zip", &["DaxModel.json"]),
            Err(PackageError::Damaged(_))
        ));
    }
}
