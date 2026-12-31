//! One page of a OneLake folder at a time. A folder can hold millions of
//! files, so nothing here reads a whole one.
//!
//! <https://learn.microsoft.com/en-us/rest/api/storageservices/datalakestoragegen2/path/list>

use super::storage_get;
use crate::delta_log::{LogEntry, LogStore};
use crate::onelake::{ONELAKE_DFS_HOST, OneLakeClient, OneLakeTransport, parse_path_list};
use crate::rest::{ApiError, encode_path_segment};
use crate::time_travel::{FilePreview, preview_onelake_bytes};

/// Entries shown per page.
pub const BROWSE_PAGE_SIZE: usize = 200;
/// Largest file saved to disk by a download.
pub const DOWNLOAD_MAX_BYTES: u64 = 128 * 1024 * 1024;
/// Bytes read for a preview.
pub const PREVIEW_MAX_BYTES: u64 = 4 * 1024 * 1024;
pub const PREVIEW_MAX_ROWS: usize = 100;
/// Largest Parquet file previewed. Its column list is at the end of the
/// file, so a preview reads all of it.
pub const PREVIEW_MAX_PARQUET_BYTES: u64 = 32 * 1024 * 1024;

const MAX_PAGE_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FolderPage {
    /// Relative to the item root; empty for the item itself.
    pub dir: String,
    /// Folders first, then files, each by name. Sorted within this page:
    /// the service decides what is on which page.
    pub entries: Vec<LogEntry>,
    /// Where the next page starts; `None` when the folder ends here.
    pub next: Option<String>,
}

fn sort(entries: &mut [LogEntry]) {
    entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.path.cmp(&b.path)));
}

/// Reads one page of `dir`. `continuation` is [`FolderPage::next`] of the
/// page before.
pub async fn browse_page<T: OneLakeTransport + ?Sized>(
    client: &OneLakeClient<'_, T>,
    dir: &str,
    page_size: usize,
    continuation: Option<&str>,
) -> Result<FolderPage, ApiError> {
    let mut url = format!(
        "{}&maxResults={}",
        client.list_url(dir)?,
        page_size.clamp(1, 5_000)
    );
    if let Some(token) = continuation {
        url.push_str("&continuation=");
        url.push_str(&encode_path_segment(token));
    }
    let reply = storage_get(
        client.transport,
        client.token,
        ONELAKE_DFS_HOST,
        &url,
        MAX_PAGE_BYTES,
    )
    .await?;
    let mut entries = parse_path_list(&reply.body, &format!("{}/", client.item.item_id))?;
    sort(&mut entries);
    Ok(FolderPage {
        dir: dir.trim_matches('/').to_string(),
        entries,
        next: reply
            .header("x-ms-continuation")
            .filter(|c| !c.is_empty())
            .map(str::to_string),
    })
}

/// The same page out of a list held in memory, for the sample tenant.
pub fn page_of(
    mut entries: Vec<LogEntry>,
    dir: &str,
    page_size: usize,
    continuation: Option<&str>,
) -> FolderPage {
    let start = continuation.and_then(|c| c.parse().ok()).unwrap_or(0usize);
    let end = start.saturating_add(page_size.max(1));
    sort(&mut entries);
    let next = (end < entries.len()).then(|| end.to_string());
    FolderPage {
        dir: dir.trim_matches('/').to_string(),
        entries: entries.into_iter().skip(start).take(page_size).collect(),
        next,
    }
}

/// The folder above `dir`; `None` at the item root.
pub fn parent_dir(dir: &str) -> Option<String> {
    let dir = dir.trim_matches('/');
    if dir.is_empty() {
        return None;
    }
    Some(dir.rsplit_once('/').map_or("", |(up, _)| up).to_string())
}

/// A file name to suggest in a save dialog, from a name somebody else
/// chose: the last segment only, without anything a file system treats as a
/// path, a drive, a device or a hidden file.
pub fn suggested_file_name(path: &str) -> String {
    let last = path.rsplit(['/', '\\']).next().unwrap_or_default();
    let clean: String = super::shown_name(last)
        .chars()
        .map(|c| match c {
            '\u{FFFD}' | '<' | '>' | ':' | '"' | '|' | '?' | '*' => '_',
            c => c,
        })
        .take(120)
        .collect();
    let clean = clean.trim_matches([' ', '.']).to_string();
    let stem = clean.split('.').next().unwrap_or_default().to_uppercase();
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.ends_with(|c: char| c.is_ascii_digit()));
    if clean.is_empty() {
        "download".into()
    } else if device {
        format!("_{clean}")
    } else {
        clean
    }
}

/// The first rows or lines of a file. `None` for a Parquet file too large to
/// read whole.
pub async fn preview<S: LogStore + ?Sized>(
    store: &S,
    path: &str,
    size: u64,
) -> Result<Option<FilePreview>, ApiError> {
    let parquet = path.to_ascii_lowercase().ends_with(".parquet");
    let limit = if parquet {
        PREVIEW_MAX_PARQUET_BYTES
    } else {
        PREVIEW_MAX_BYTES
    };
    if parquet && size > limit {
        return Ok(None);
    }
    let bytes = store.read(path, Some(limit)).await?;
    let mut preview = preview_onelake_bytes(path, &bytes, PREVIEW_MAX_ROWS);
    preview.truncated |= size > bytes.len() as u64;
    Ok(Some(preview))
}

/// A whole file for saving. One over [`DOWNLOAD_MAX_BYTES`] is an error, so
/// a cut file is never written.
pub async fn download<T: OneLakeTransport + ?Sized>(
    client: &OneLakeClient<'_, T>,
    path: &str,
) -> Result<Vec<u8>, ApiError> {
    client.read_file(path, None).await
}

#[cfg(test)]
mod tests {
    use super::super::testing::{FakeStorage, with_status};
    use super::*;
    use crate::model::ResourceKey;
    use crate::test_support::run;

    fn key() -> ResourceKey {
        ResourceKey {
            workspace_id: "ws".into(),
            item_id: "it".into(),
        }
    }

    #[test]
    fn one_request_reads_one_page_and_says_whether_more_follows() {
        let t = FakeStorage::new(vec![with_status(
            200,
            &[("x-ms-continuation", "tok/1=")],
            r#"{"paths":[{"name":"it/Files/b.csv","contentLength":"3"},{"name":"it/Files/a","isDirectory":"true"}]}"#,
        )]);
        let client = OneLakeClient::new(&t, "t", key());
        let page = run(browse_page(&client, "Files", 200, Some("a+b"))).unwrap();
        assert_eq!(page.next.as_deref(), Some("tok/1="));
        assert_eq!(page.entries[0].path, "Files/a");
        assert!(page.entries[0].is_dir);
        assert_eq!(page.entries[1].size, 3);
        let urls = t.urls.borrow();
        assert_eq!(urls.len(), 1);
        assert!(urls[0].ends_with("directory=it/Files&maxResults=200&continuation=a%2Bb"));
    }

    #[test]
    fn a_folder_name_cannot_leave_the_item() {
        let t = FakeStorage::new(vec![]);
        let client = OneLakeClient::new(&t, "t", key());
        assert!(run(browse_page(&client, "Files/../../other", 10, None)).is_err());
        assert!(t.urls.borrow().is_empty());
    }

    #[test]
    fn a_large_parquet_file_is_not_read_and_a_cut_text_file_says_so() {
        let mut store = crate::delta_log::MemoryLogStore::new();
        store.put("Files/a.csv", b"a,b\r\n1,2\r\n".to_vec(), None);
        let cut = run(preview(&store, "Files/a.csv", 9_999_999))
            .unwrap()
            .unwrap();
        assert!(cut.truncated);
        assert_eq!(cut.columns.len(), 2);
        let big = PREVIEW_MAX_PARQUET_BYTES + 1;
        assert_eq!(run(preview(&store, "Files/none.parquet", big)), Ok(None));
    }

    #[test]
    fn suggested_names_are_never_paths() {
        assert_eq!(suggested_file_name("Files/raw/orders.csv"), "orders.csv");
        assert_eq!(suggested_file_name("Files/..\\..\\evil.exe"), "evil.exe");
        assert_eq!(suggested_file_name("Files/.."), "download");
        assert_eq!(suggested_file_name("Files/.bashrc"), "bashrc");
        assert_eq!(suggested_file_name("Files/C:x?.csv"), "C_x_.csv");
        assert_eq!(suggested_file_name("Files/nul.txt"), "_nul.txt");
        assert_eq!(suggested_file_name("Files/COM1"), "_COM1");
        assert_eq!(suggested_file_name("a\u{202E}b\n"), "a_b_");
        assert!(suggested_file_name(&"x".repeat(9000)).len() <= 120);
    }

    #[test]
    fn paging_a_list_covers_every_entry_once() {
        let all: Vec<LogEntry> = (0..7)
            .map(|n| LogEntry {
                path: format!("Files/{n}"),
                is_dir: false,
                size: n,
                last_modified: None,
            })
            .collect();
        let mut seen = 0;
        let mut next = None;
        loop {
            let page = page_of(all.clone(), "Files", 3, next.as_deref());
            seen += page.entries.len();
            next = page.next;
            if next.is_none() {
                break;
            }
        }
        assert_eq!(seen, 7);
        assert_eq!(parent_dir("Files/a/b").as_deref(), Some("Files/a"));
        assert_eq!(parent_dir("Files").as_deref(), Some(""));
        assert_eq!(parent_dir(""), None);
    }
}
