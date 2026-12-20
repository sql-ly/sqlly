//! Reads the files a SQLCMD-mode script includes with `:r`, for the editor
//! and `sqlly-cli`.
//!
//! A relative path is read from the folder of the file that names it, as
//! `sqlcmd` does with a script given by path; a script that has not been
//! saved can only include files by full path. Text may be UTF-8 or UTF-16
//! with a byte-order mark (what SSMS saves).

use std::path::{Path, PathBuf};

use sqlly_lang::DisplayMessage;
use sqlly_lang::sqlcmd::IncludeSource;

/// An included file larger than this is refused: the expanded script is held
/// in memory before it runs.
pub const MAX_INCLUDE_BYTES: u64 = 64 * 1024 * 1024;

pub struct SqlcmdFiles {
    /// The folder relative includes of the main script are read from.
    main_folder: Option<PathBuf>,
}

impl SqlcmdFiles {
    /// `main` is the script's own path, when it has one.
    pub fn new(main: Option<&Path>) -> Self {
        Self {
            main_folder: main.and_then(Path::parent).map(Path::to_path_buf),
        }
    }
}

impl IncludeSource for SqlcmdFiles {
    fn read(&mut self, from: Option<&str>, path: &str) -> Result<(String, String), DisplayMessage> {
        // The operating system's own words are not translated.
        let os = |error: std::io::Error| DisplayMessage::raw(error.to_string());
        let named = Path::new(path);
        let full = if named.is_absolute() {
            named.to_path_buf()
        } else {
            let folder = match from {
                Some(from) => Path::new(from).parent().map(Path::to_path_buf),
                None => self.main_folder.clone(),
            };
            match folder {
                Some(folder) => folder.join(named),
                None => {
                    return Err(DisplayMessage::new(
                        "services.sqlcmd.include_unsaved",
                        "save the script first, or give the file's full path",
                    ));
                }
            }
        };
        let full = full.canonicalize().map_err(os)?;
        let metadata = std::fs::metadata(&full).map_err(os)?;
        if !metadata.is_file() {
            return Err(DisplayMessage::new(
                "services.sqlcmd.include_not_file",
                "it is not a file",
            ));
        }
        if metadata.len() > MAX_INCLUDE_BYTES {
            let megabytes = (MAX_INCLUDE_BYTES / (1024 * 1024)).to_string();
            return Err(DisplayMessage::new(
                "services.sqlcmd.include_too_large",
                format!("it is larger than {megabytes} MB"),
            )
            .with_arg("megabytes", megabytes));
        }
        let bytes = std::fs::read(&full).map_err(os)?;
        let text = decode(&bytes).ok_or_else(|| {
            DisplayMessage::new(
                "services.sqlcmd.include_not_text",
                "it is not UTF-8 or UTF-16 text",
            )
        })?;
        Ok((full.display().to_string(), text))
    }
}

/// UTF-8 (with or without a byte-order mark) or UTF-16 with one.
pub fn decode(bytes: &[u8]) -> Option<String> {
    let utf16 = |rest: &[u8], little: bool| {
        let (pairs, odd) = rest.as_chunks::<2>();
        if !odd.is_empty() {
            return None;
        }
        let units = pairs.iter().map(|pair| {
            if little {
                u16::from_le_bytes(*pair)
            } else {
                u16::from_be_bytes(*pair)
            }
        });
        char::decode_utf16(units)
            .collect::<Result<String, _>>()
            .ok()
    };
    match bytes {
        [0xFF, 0xFE, rest @ ..] => utf16(rest, true),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, false),
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8(rest.to_vec()).ok(),
        _ => String::from_utf8(bytes.to_vec()).ok(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_lang::sqlcmd::{SqlcmdOptions, expand};

    #[test]
    fn includes_are_read_beside_the_file_that_names_them() {
        let folder = tempfile::tempdir().expect("temp");
        let sub = folder.path().join("sub");
        std::fs::create_dir_all(&sub).expect("mkdir");
        std::fs::write(sub.join("a.sql"), ":r b.sql\nSELECT 'a'\n").expect("write");
        std::fs::write(sub.join("b.sql"), "SELECT 'b'\n").expect("write");
        // UTF-16 LE with a byte-order mark, as SSMS saves.
        let mut utf16 = vec![0xFF, 0xFE];
        for unit in "SELECT N'ü'\n".encode_utf16() {
            utf16.extend(unit.to_le_bytes());
        }
        std::fs::write(folder.path().join("wide.sql"), utf16).expect("write");
        let main = folder.path().join("main.sql");
        let mut files = SqlcmdFiles::new(Some(&main));
        let script = expand(
            ":r sub/a.sql\n:r wide.sql\n",
            Some(&main.display().to_string()),
            &SqlcmdOptions::default(),
            &mut files,
        )
        .expect("expands");
        assert_eq!(
            script.batches[0].sql,
            "SELECT 'b'\nSELECT 'a'\nSELECT N'ü'\n"
        );
    }

    #[test]
    fn an_unsaved_script_needs_full_paths() {
        let folder = tempfile::tempdir().expect("temp");
        let file = folder.path().join("x.sql");
        std::fs::write(&file, "SELECT 1\n").expect("write");
        let mut files = SqlcmdFiles::new(None);
        assert!(files.read(None, "x.sql").is_err());
        let (_, text) = files
            .read(None, &file.display().to_string())
            .expect("full path");
        assert_eq!(text, "SELECT 1\n");
        assert!(
            files
                .read(None, &folder.path().display().to_string())
                .is_err()
        );
    }

    #[test]
    fn text_is_decoded_or_refused() {
        assert_eq!(decode(b"\xEF\xBB\xBFabc").as_deref(), Some("abc"));
        assert_eq!(decode(&[0xFE, 0xFF, 0, b'a']).as_deref(), Some("a"));
        assert!(decode(&[0xFF, 0xFE, 0x00]).is_none());
        assert!(decode(&[0xC3, 0x28]).is_none());
    }
}
