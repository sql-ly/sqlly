//! Finds and reads the style file of a SQL file.

use std::io::Read;
use std::path::{Path, PathBuf};

use super::config::{FILE_NAMES, StyleError, StyleFile, StyleProblem};
use super::yaml::MAX_BYTES;

/// The style file for `file` (or for the folder `file`): the nearest one in
/// its folder or a folder above. The search stops at the top of the
/// repository, so a file left in a home folder does not reach into projects.
pub fn find(file: &Path) -> Option<PathBuf> {
    let start = if file.is_dir() { file } else { file.parent()? };
    for dir in start.ancestors() {
        for name in FILE_NAMES {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        // A worktree has a `.git` file, a clone a `.git` folder.
        if dir.join(".git").exists() {
            return None;
        }
    }
    None
}

pub fn load(path: &Path) -> Result<StyleFile, StyleError> {
    // The folder may be anyone's, so a huge file is not read to its end.
    let mut text = String::new();
    std::fs::File::open(path)
        .and_then(|file| {
            file.take(MAX_BYTES as u64 + 1)
                .read_to_string(&mut text)
                .map(|_| ())
        })
        .map_err(|e| StyleError {
            line: None,
            problem: StyleProblem::Unreadable(e.to_string()),
        })?;
    StyleFile::parse(text.trim_start_matches('\u{feff}'))
}

/// `file` relative to the folder of `style`, with `/` between its parts, the
/// form the patterns in a style file match.
pub fn relative(style: &Path, file: &Path) -> String {
    let base = style.parent().unwrap_or(Path::new(""));
    let rest = file.strip_prefix(base).unwrap_or(file);
    rest.components()
        .filter_map(|c| match c {
            std::path::Component::Normal(name) => Some(name.to_string_lossy()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}
