//! Changing a jobs file that a person also edits: only the touched entry is
//! rewritten, so comments and layout elsewhere stay.

use std::io::Write;
use std::path::Path;

use toml_edit::{DocumentMut, Item, Table, value};

use super::consent::Consent;
use super::file::{Job, JobsFile, VERSION};
use crate::delivery::Channel;

/// The file's text, or an empty jobs file when there is none.
pub fn read(path: &Path) -> Result<String, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(format!("version = {VERSION}\n")),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

/// Replace the file in one step and keep who may read it.
pub fn write(path: &Path, text: &str) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("cannot write {}: {e}", path.display());
    // A linked file (dotfiles) is changed where it is, not cut loose.
    let path = &std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let folder = super::file::folder(path);
    std::fs::create_dir_all(folder).map_err(failed)?;
    let mut file = tempfile::NamedTempFile::new_in(folder).map_err(failed)?;
    file.write_all(text.as_bytes()).map_err(failed)?;
    if let Ok(old) = std::fs::metadata(path) {
        file.as_file()
            .set_permissions(old.permissions())
            .map_err(failed)?;
    }
    file.persist(path).map_err(|e| failed(e.error))?;
    Ok(())
}

fn open(text: &str) -> Result<DocumentMut, String> {
    // A file that is already wrong is not made worse.
    JobsFile::parse(text)?;
    text.parse()
        .map_err(|e: toml_edit::TomlError| e.to_string())
}

fn close(document: &DocumentMut) -> Result<String, String> {
    let text = document.to_string();
    JobsFile::parse(&text)?;
    Ok(text)
}

fn table(entry: &impl serde::Serialize) -> Result<Table, String> {
    toml_edit::ser::to_document(entry)
        .map(|document| document.as_table().clone())
        .map_err(|e| e.to_string())
}

/// The `[jobs]` or `[channels]` table, made when missing. A table written
/// inline (`jobs = { … }`) becomes a normal one.
fn section<'a>(document: &'a mut DocumentMut, name: &str) -> Result<&'a mut Table, String> {
    let item = document.entry(name).or_insert_with(|| {
        let mut table = Table::new();
        table.set_implicit(true);
        Item::Table(table)
    });
    if let Some(inline) = item.as_inline_table() {
        *item = Item::Table(inline.clone().into_table());
    }
    item.as_table_mut()
        .ok_or_else(|| format!("'{name}' in the jobs file is not a table"))
}

pub fn put_job(text: &str, name: &str, job: &Job) -> Result<String, String> {
    let mut document = open(text)?;
    let entry = table(job)?;
    section(&mut document, "jobs")?.insert(name, Item::Table(entry));
    close(&document)
}

pub fn remove_job(text: &str, name: &str) -> Result<String, String> {
    let mut document = open(text)?;
    if section(&mut document, "jobs")?.remove(name).is_none() {
        return Err(format!("there is no job '{name}'"));
    }
    close(&document)
}

pub fn put_channel(text: &str, name: &str, channel: &Channel) -> Result<String, String> {
    let mut document = open(text)?;
    let entry = table(channel)?;
    section(&mut document, "channels")?.insert(name, Item::Table(entry));
    close(&document)
}

/// Fails while a job still names the channel.
pub fn remove_channel(text: &str, name: &str) -> Result<String, String> {
    let mut document = open(text)?;
    if section(&mut document, "channels")?.remove(name).is_none() {
        return Err(format!("there is no channel '{name}'"));
    }
    close(&document)
}

pub fn put_consent(text: &str, name: &str, consent: &Consent) -> Result<String, String> {
    let mut document = open(text)?;
    let entry = table(consent)?;
    let mut inline = toml_edit::InlineTable::new();
    for (key, item) in entry {
        if let Ok(item) = item.into_value() {
            inline.insert(key.as_str(), item);
        }
    }
    let job = section(&mut document, "jobs")?
        .get_mut(name)
        .and_then(Item::as_table_like_mut)
        .ok_or_else(|| format!("there is no job '{name}'"))?;
    job.insert("consent", value(inline));
    close(&document)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::Task;

    const FILE: &str = "# our jobs\nversion = 1\n\n# keep this\n[jobs.one]\nconnection = \"Dev\" # the dev box\ntask = { kind = \"query\", sql = \"select 1\" }\n";

    fn job() -> Job {
        let mut job = Job::new(Task::SqlFile {
            file: "a.sql".into(),
            options: vec![],
        });
        job.connection = Some("Dev".into());
        job
    }

    #[test]
    fn comments_survive_adding_allowing_and_removing() {
        let added = put_job(FILE, "two", &job()).unwrap();
        let consent = Consent {
            by: "ann".into(),
            at: "2026-12-27T07:00:00Z".parse().unwrap(),
            sha256: "ab".into(),
        };
        let allowed = put_consent(&added, "two", &consent).unwrap();
        let file = JobsFile::parse(&allowed).unwrap();
        assert_eq!(file.jobs["two"].consent.as_ref(), Some(&consent));
        let removed = remove_job(&allowed, "two").unwrap();
        for text in [&added, &allowed, &removed] {
            assert!(text.contains("# our jobs"), "{text}");
            assert!(text.contains("# keep this"), "{text}");
            assert!(text.contains("# the dev box"), "{text}");
        }
        assert!(!removed.contains("a.sql"), "{removed}");
    }

    #[test]
    fn a_first_job_makes_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jobs.toml");
        let text = put_job(&read(&path).unwrap(), "two", &job()).unwrap();
        write(&path, &text).unwrap();
        assert_eq!(JobsFile::load(&path).unwrap().jobs["two"], job());
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_file_stays_linked() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.toml");
        let link = dir.path().join("link.toml");
        std::fs::write(&real, FILE).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        write(&link, "version = 1\n").unwrap();
        assert!(link.is_symlink());
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "version = 1\n");
    }

    #[test]
    fn a_channel_in_use_stays() {
        let channel = Channel::Slack {
            secret: "ops".into(),
        };
        let text = put_channel(FILE, "ops", &channel).unwrap();
        let mut sender = job();
        sender.deliver = vec!["ops".into()];
        let text = put_job(&text, "two", &sender).unwrap();
        assert!(remove_channel(&text, "ops").is_err());
        let text = remove_job(&text, "two").unwrap();
        assert!(remove_channel(&text, "ops").is_ok());
    }
}
