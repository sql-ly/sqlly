//! List Blobs on OneLake. One listing gives live files, soft-deleted files
//! and each file's storage tier, which the DFS listing does not.
//!
//! - <https://learn.microsoft.com/en-us/rest/api/storageservices/list-blobs>
//! - <https://learn.microsoft.com/en-us/fabric/onelake/onelake-api-parity>
//! - <https://learn.microsoft.com/en-us/fabric/onelake/soft-delete>

use chrono::{DateTime, Utc};

use super::storage_get;
use crate::model::ResourceKey;
use crate::onelake::OneLakeTransport;
use crate::rest::{ApiError, encode_path_segment};

pub const ONELAKE_BLOB_HOST: &str = "onelake.blob.fabric.microsoft.com";
/// The most entries the service returns in one page.
pub const BLOB_PAGE_SIZE: usize = 5_000;
/// Largest page accepted. A full page is a few megabytes.
const MAX_PAGE_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlobEntry {
    /// Relative to the item root, `Files/raw/orders.csv`.
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: Option<DateTime<Utc>>,
    /// The tier as the service names it. `None` when it sent none.
    pub tier: Option<String>,
    /// The file has no tier of its own and takes the workspace default.
    pub tier_inferred: bool,
    pub deleted: bool,
    pub deleted_at: Option<DateTime<Utc>>,
    /// Days until a soft-deleted file is gone for good.
    pub remaining_days: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlobPage {
    pub entries: Vec<BlobEntry>,
    /// Where the next page starts; `None` when this was the last one.
    pub next_marker: Option<String>,
}

pub struct BlobClient<'a, T: OneLakeTransport + ?Sized> {
    pub transport: &'a T,
    pub token: &'a str,
    pub item: ResourceKey,
}

impl<'a, T: OneLakeTransport + ?Sized> BlobClient<'a, T> {
    pub fn new(transport: &'a T, token: &'a str, item: ResourceKey) -> Self {
        Self {
            transport,
            token,
            item,
        }
    }

    /// The URL of one recursive page over the whole item.
    pub fn list_url(&self, include_deleted: bool, marker: Option<&str>) -> String {
        let mut url = format!(
            "https://{ONELAKE_BLOB_HOST}/{}?restype=container&comp=list&prefix={}&maxresults={BLOB_PAGE_SIZE}",
            encode_path_segment(&self.item.workspace_id),
            encode_path_segment(&format!("{}/", self.item.item_id)),
        );
        if include_deleted {
            url.push_str("&include=deleted");
        }
        if let Some(marker) = marker {
            url.push_str("&marker=");
            url.push_str(&encode_path_segment(marker));
        }
        url
    }

    pub async fn page(
        &self,
        include_deleted: bool,
        marker: Option<&str>,
    ) -> Result<BlobPage, ApiError> {
        let url = self.list_url(include_deleted, marker);
        let reply = storage_get(
            self.transport,
            self.token,
            ONELAKE_BLOB_HOST,
            &url,
            MAX_PAGE_BYTES,
        )
        .await?;
        let text = std::str::from_utf8(&reply.body)
            .map_err(|_| invalid("the file listing is not UTF-8"))?;
        parse_blob_page(text, &self.item.item_id)
    }
}

fn invalid(message: &str) -> ApiError {
    ApiError::InvalidResponse(message.to_string())
}

/// Elements whose children are named by whoever wrote the file, so a child
/// called `Content-Length` there is not the file's size.
const USER_NAMED: [&str; 3] = ["Metadata", "Tags", "OrMetadata"];

/// Parses an `EnumerationResults` body. Only the elements List Blobs
/// documents are read; a document type declaration is refused and entities
/// other than the five built-in ones are kept as text, so nothing expands.
pub fn parse_blob_page(body: &str, item_id: &str) -> Result<BlobPage, ApiError> {
    let mut page = BlobPage::default();
    let mut rest = body;
    let mut text = String::new();
    let mut open: Vec<&str> = Vec::new();
    let mut blob: Option<BlobEntry> = None;
    let mut name_encoded = false;
    let mut saw_root = false;

    while let Some(lt) = rest.find('<') {
        push_text(&mut text, &rest[..lt]);
        rest = &rest[lt..];
        if let Some(after) = rest.strip_prefix("<!--") {
            let end = after
                .find("-->")
                .ok_or_else(|| invalid("the file listing is cut short"))?;
            rest = &after[end + 3..];
            continue;
        }
        if let Some(after) = rest.strip_prefix("<![CDATA[") {
            let end = after
                .find("]]>")
                .ok_or_else(|| invalid("the file listing is cut short"))?;
            text.push_str(&after[..end]);
            rest = &after[end + 3..];
            continue;
        }
        if rest.starts_with("<!") {
            return Err(invalid("the file listing has a document type declaration"));
        }
        let end = tag_end(rest).ok_or_else(|| invalid("the file listing is cut short"))?;
        let tag = &rest[1..end];
        rest = &rest[end + 1..];
        if tag.starts_with('?') {
            continue;
        }

        if let Some(name) = tag.strip_prefix('/') {
            let name = name.trim();
            if open.pop() != Some(name) {
                return Err(invalid("the file listing's elements do not match"));
            }
            let value = std::mem::take(&mut text);
            if open.iter().any(|e| USER_NAMED.contains(e)) {
                continue;
            }
            let parent = open.last().copied().unwrap_or_default();
            match (parent, name) {
                (_, "EnumerationResults") => saw_root = true,
                ("Blobs", "Blob") => {
                    page.entries
                        .extend(blob.take().filter(|b| !b.path.is_empty()));
                }
                ("BlobPrefix", "Name") => {
                    let path = relative(&value, name_encoded, item_id);
                    let path = path.trim_end_matches('/').to_string();
                    if !path.is_empty() {
                        page.entries.push(BlobEntry {
                            path,
                            is_dir: true,
                            ..Default::default()
                        });
                    }
                }
                ("EnumerationResults", "NextMarker") => {
                    let marker = value.trim();
                    page.next_marker = (!marker.is_empty()).then(|| marker.to_string());
                }
                _ => {
                    if let Some(b) = blob.as_mut() {
                        if (parent, name) == ("Properties", "Content-Length")
                            && !value.trim().is_empty()
                            && value.trim().parse::<u64>().is_err()
                        {
                            // Read as zero it would shrink every total.
                            return Err(invalid("a file size in the listing is not a number"));
                        }
                        set_field(b, parent, name, &value, name_encoded, item_id);
                    }
                }
            }
            continue;
        }

        text.clear();
        let self_closing = tag.ends_with('/');
        let tag = tag.trim_end_matches('/').trim_end();
        let (name, attributes) = tag.split_once(char::is_whitespace).unwrap_or((tag, ""));
        if name == "Name" {
            name_encoded = attributes.to_ascii_lowercase().contains("encoded=\"true\"");
        }
        if self_closing {
            continue;
        }
        if name == "Blob" && open.last() == Some(&"Blobs") {
            blob = Some(BlobEntry::default());
        }
        open.push(name);
    }
    if !open.is_empty() || !saw_root {
        return Err(invalid("the file listing is cut short"));
    }
    Ok(page)
}

fn set_field(
    blob: &mut BlobEntry,
    parent: &str,
    name: &str,
    value: &str,
    name_encoded: bool,
    item_id: &str,
) {
    let trimmed = value.trim();
    match (parent, name) {
        ("Blob", "Name") => blob.path = relative(value, name_encoded, item_id),
        ("Blob", "Deleted") => blob.deleted = trimmed.eq_ignore_ascii_case("true"),
        ("Properties", "Content-Length") => blob.size = trimmed.parse().unwrap_or(0),
        ("Properties", "Last-Modified") => blob.modified = http_date(trimmed),
        ("Properties", "ResourceType") => {
            blob.is_dir = trimmed.eq_ignore_ascii_case("directory");
        }
        ("Properties", "AccessTier") => {
            blob.tier = (!trimmed.is_empty()).then(|| trimmed.to_string());
        }
        ("Properties", "AccessTierInferred") => {
            blob.tier_inferred = trimmed.eq_ignore_ascii_case("true");
        }
        ("Properties", "DeletedTime") => blob.deleted_at = http_date(trimmed),
        ("Properties", "RemainingRetentionDays") => blob.remaining_days = trimmed.parse().ok(),
        _ => {}
    }
}

fn http_date(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc2822(s)
        .or_else(|_| DateTime::parse_from_rfc3339(s))
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

/// The name without the item's folder in front of it.
fn relative(name: &str, encoded: bool, item_id: &str) -> String {
    let name = if encoded {
        percent_decode(name)
    } else {
        name.to_string()
    };
    match name.split_once('/') {
        Some((first, rest)) if first.eq_ignore_ascii_case(item_id) => rest.to_string(),
        None if name.eq_ignore_ascii_case(item_id) => String::new(),
        _ => name,
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| char::from(b).to_digit(16);
        if bytes[i] == b'%'
            && let (Some(hi), Some(lo)) = (
                bytes.get(i + 1).copied().and_then(hex),
                bytes.get(i + 2).copied().and_then(hex),
            )
        {
            out.push((hi * 16 + lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Index of the `>` that ends the tag at the start of `s`, skipping quoted
/// attribute values.
fn tag_end(s: &str) -> Option<usize> {
    let mut quote = None;
    for (i, b) in s.bytes().enumerate() {
        match (quote, b) {
            (None, b'>') => return Some(i),
            (None, b'"' | b'\'') => quote = Some(b),
            (Some(q), _) if q == b => quote = None,
            _ => {}
        }
    }
    None
}

fn push_text(out: &mut String, raw: &str) {
    let mut rest = raw;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let entity = rest.find(';').filter(|&end| end <= 10);
        match entity.and_then(|end| Some((entity_char(&rest[1..end])?, end))) {
            Some((c, end)) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
}

fn entity_char(name: &str) -> Option<char> {
    match name {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        _ => {
            let number = name.strip_prefix('#')?;
            let code = match number.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => number.parse().ok()?,
            };
            char::from_u32(code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::{FakeStorage, ok};
    use super::*;
    use crate::test_support::run;

    const PAGE: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<EnumerationResults ServiceEndpoint="https://onelake.blob.fabric.microsoft.com/" ContainerName="ws">
  <Prefix>ITEM/</Prefix>
  <Blobs>
    <Blob><Name>item/Files/a &amp; b.csv</Name><Properties><Last-Modified>Wed, 09 Sep 2026 09:20:02 GMT</Last-Modified><Content-Length>1200</Content-Length><ResourceType>file</ResourceType><AccessTier>Cool</AccessTier></Properties><OrMetadata /></Blob>
    <Blob><Name Encoded="true">item/Files/x%EF%BF%BEy</Name><Properties><Content-Length>7</Content-Length><AccessTier>Hot</AccessTier><AccessTierInferred>true</AccessTierInferred></Properties></Blob>
    <Blob><Name>item/Files/old.csv</Name><Deleted>true</Deleted><Properties><Content-Length>50</Content-Length><DeletedTime>Thu, 10 Sep 2026 00:00:00 GMT</DeletedTime><RemainingRetentionDays>3</RemainingRetentionDays></Properties></Blob>
    <Blob><Name>item/Files/raw</Name><Properties><ResourceType>directory</ResourceType><Content-Length>0</Content-Length></Properties></Blob>
    <BlobPrefix><Name>item/Tables/</Name></BlobPrefix>
  </Blobs>
  <NextMarker>abc/+=</NextMarker>
</EnumerationResults>"#;

    #[test]
    fn a_page_gives_live_and_deleted_files_with_their_tiers() {
        let page = parse_blob_page(PAGE, "ITEM").unwrap();
        assert_eq!(page.next_marker.as_deref(), Some("abc/+="));
        assert_eq!(page.entries.len(), 5);
        let a = &page.entries[0];
        assert_eq!(a.path, "Files/a & b.csv");
        assert_eq!((a.size, a.deleted, a.tier_inferred), (1200, false, false));
        assert_eq!(a.tier.as_deref(), Some("Cool"));
        assert_eq!(
            a.modified.unwrap().to_rfc3339(),
            "2026-09-09T09:20:02+00:00"
        );
        assert_eq!(page.entries[1].path, "Files/x\u{FFFE}y");
        assert!(page.entries[1].tier_inferred);
        let old = &page.entries[2];
        assert_eq!((old.deleted, old.remaining_days), (true, Some(3)));
        assert!(page.entries[3].is_dir);
        assert_eq!(page.entries[4].path, "Tables");
    }

    #[test]
    fn crlf_and_an_empty_marker_mean_the_last_page() {
        let body = "\u{FEFF}<EnumerationResults>\r\n<Blobs />\r\n<NextMarker />\r\n</EnumerationResults>\r\n";
        assert_eq!(parse_blob_page(body, "i").unwrap(), BlobPage::default());
    }

    #[test]
    fn file_metadata_cannot_pose_as_a_file_property() {
        let body = "<EnumerationResults><Blobs><Blob><Name>i/f</Name><Properties><Content-Length>5</Content-Length></Properties><Metadata><Properties><Content-Length>999</Content-Length></Properties><Deleted>true</Deleted></Metadata></Blob></Blobs><NextMarker/></EnumerationResults>";
        let page = parse_blob_page(body, "i").unwrap();
        assert_eq!((page.entries[0].size, page.entries[0].deleted), (5, false));
    }

    #[test]
    fn a_cut_or_hostile_document_is_an_error_not_an_empty_folder() {
        for bad in [
            "",
            "{}",
            "<html></html>",
            "<EnumerationResults><Blobs>",
            "<EnumerationResults><Blobs></EnumerationResults></Blobs>",
            "<!DOCTYPE x [<!ENTITY a \"b\">]><EnumerationResults></EnumerationResults>",
            "<EnumerationResults><!-- x",
            "<EnumerationResults><Blobs><Blob><Name>i/f</Name><Properties><Content-Length>1,200</Content-Length></Properties></Blob></Blobs></EnumerationResults>",
        ] {
            assert!(parse_blob_page(bad, "i").is_err(), "{bad}");
        }
        let kept = "<EnumerationResults><Blobs><Blob><Name>i/a&nope;b&#0;</Name></Blob></Blobs></EnumerationResults>";
        assert_eq!(
            parse_blob_page(kept, "i").unwrap().entries[0].path,
            "a&nope;b\0"
        );
    }

    #[test]
    fn the_marker_and_prefix_are_encoded() {
        let t = FakeStorage::new(vec![ok(PAGE)]);
        let client = BlobClient::new(
            &t,
            "tok",
            ResourceKey {
                workspace_id: "ws 1".into(),
                item_id: "item".into(),
            },
        );
        run(client.page(true, Some("a&b"))).unwrap();
        assert_eq!(
            t.urls.borrow()[0],
            "https://onelake.blob.fabric.microsoft.com/ws%201?restype=container&comp=list&prefix=item%2F&maxresults=5000&include=deleted&marker=a%26b"
        );
    }
}
