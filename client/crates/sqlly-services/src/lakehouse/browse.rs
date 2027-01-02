//! Listing folders and files with each store's own list request, so that
//! browsing needs no DuckDB extension and shows sizes before a scan.

use std::path::Path;
use std::time::{Duration, SystemTime};

use roxmltree::Document;
use sqlly_ai::outbound::{Client, Feature, error_text, is_blocked};
use sqlly_core::DisplayMessage;

use super::LakeError;
use super::location::{Format, Location};
use super::sign_in::{Credential, signed_headers};

/// Entries read for one folder. More are said to exist, not listed.
pub const MAX_ENTRIES: usize = 5_000;
const PAGE: usize = 1_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    /// Path inside the store, for [`Location::at`]. A folder ends in a slash.
    pub path: String,
    pub is_folder: bool,
    pub bytes: Option<u64>,
}

/// What a folder turned out to be.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Listing {
    pub entries: Vec<Entry>,
    /// The folder holds more than was read.
    pub truncated: bool,
    /// The folder is one table in this format.
    pub table: Option<Format>,
}

pub(super) fn client(feature: Feature) -> Result<Client, LakeError> {
    Client::new(feature, |builder| {
        builder
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(60))
            // A redirect could carry a credential header to another host.
            .redirect(reqwest::redirect::Policy::none())
    })
    .map_err(LakeError::other)
}

/// One page of a list answer.
#[derive(Debug, Default, PartialEq, Eq)]
struct Page {
    folders: Vec<String>,
    files: Vec<(String, Option<u64>)>,
    next: Option<String>,
}

fn unreadable() -> LakeError {
    LakeError::Message(DisplayMessage::new(
        "workbench.lakehouse.listing_unreadable",
        "The store sent a file list SQLLY could not read.",
    ))
}

fn child<'a>(node: roxmltree::Node<'a, 'a>, name: &str) -> Option<&'a str> {
    node.children()
        .find(|child| child.tag_name().name() == name)
        .and_then(|child| child.text())
}

/// `ListObjectsV2`: <https://docs.aws.amazon.com/AmazonS3/latest/API/API_ListObjectsV2.html>
fn parse_s3(xml: &str) -> Result<Page, LakeError> {
    let document = Document::parse(xml).map_err(|_| unreadable())?;
    let root = document.root_element();
    if root.tag_name().name() != "ListBucketResult" {
        return Err(unreadable());
    }
    let mut page = Page::default();
    for node in root.children() {
        match node.tag_name().name() {
            "CommonPrefixes" => page
                .folders
                .extend(child(node, "Prefix").map(str::to_string)),
            "Contents" => {
                if let Some(key) = child(node, "Key") {
                    let size = child(node, "Size").and_then(|size| size.parse().ok());
                    page.files.push((key.to_string(), size));
                }
            }
            _ => {}
        }
    }
    page.next = child(root, "NextContinuationToken").map(str::to_string);
    Ok(page)
}

/// `List Blobs`: <https://learn.microsoft.com/rest/api/storageservices/list-blobs>
fn parse_azure(xml: &str) -> Result<Page, LakeError> {
    let document = Document::parse(xml.trim_start_matches('\u{feff}')).map_err(|_| unreadable())?;
    let root = document.root_element();
    if root.tag_name().name() != "EnumerationResults" {
        return Err(unreadable());
    }
    let mut page = Page::default();
    for blobs in root.children().filter(|n| n.tag_name().name() == "Blobs") {
        for node in blobs.children() {
            let Some(name) = child(node, "Name") else {
                continue;
            };
            if node.tag_name().name() == "BlobPrefix" {
                page.folders.push(name.to_string());
                continue;
            }
            let properties = node
                .children()
                .find(|n| n.tag_name().name() == "Properties");
            // With a hierarchical namespace a folder is also listed as a blob.
            if properties.and_then(|p| child(p, "ResourceType")) == Some("directory") {
                continue;
            }
            let size = properties
                .and_then(|p| child(p, "Content-Length"))
                .and_then(|size| size.parse().ok());
            page.files.push((name.to_string(), size));
        }
    }
    page.next = child(root, "NextMarker")
        .filter(|next| !next.is_empty())
        .map(str::to_string);
    Ok(page)
}

/// `objects.list`: <https://cloud.google.com/storage/docs/json_api/v1/objects/list>
fn parse_gcs(json: &str) -> Result<Page, LakeError> {
    let value: serde_json::Value = serde_json::from_str(json).map_err(|_| unreadable())?;
    let list = |name: &str| value[name].as_array().cloned().unwrap_or_default();
    Ok(Page {
        folders: list("prefixes")
            .iter()
            .filter_map(|p| p.as_str().map(str::to_string))
            .collect(),
        files: list("items")
            .iter()
            .filter_map(|item| {
                let size = item["size"].as_str().and_then(|size| size.parse().ok());
                Some((item["name"].as_str()?.to_string(), size))
            })
            .collect(),
        next: value["nextPageToken"].as_str().map(str::to_string),
    })
}

/// A list request: its URL and the headers it needs.
#[derive(Debug, PartialEq, Eq)]
struct Request {
    url: String,
    headers: Vec<(String, String)>,
}

fn with_query(base: &str, pairs: &[(&str, &str)]) -> String {
    let query: Vec<String> = pairs
        .iter()
        .map(|(name, value)| format!("{name}={}", encode(value)))
        .collect();
    format!("{base}?{}", query.join("&"))
}

/// Percent-encoding as SigV4 wants it: all but unreserved characters.
fn encode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(b).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn request(
    location: &Location,
    credential: &Credential,
    next: Option<&str>,
    now: SystemTime,
) -> Result<Request, LakeError> {
    let prefix = location.path();
    let page = PAGE.to_string();
    // Names in order: SigV4 signs the sorted query.
    let s3_query = |base: &str| {
        let mut pairs = Vec::new();
        if let Some(next) = next {
            pairs.push(("continuation-token", next));
        }
        pairs.extend([
            ("delimiter", "/"),
            ("list-type", "2"),
            ("max-keys", page.as_str()),
            ("prefix", prefix.as_str()),
        ]);
        with_query(base, &pairs)
    };
    match location {
        Location::Local { .. } => Err(unreadable()),
        Location::S3 { bucket, .. } => {
            let aws = |region: &str| {
                let suffix = if region.starts_with("cn-") { ".cn" } else { "" };
                // A bucket name with a dot does not match the wildcard certificate.
                if bucket.contains('.') {
                    format!("https://s3.{region}.amazonaws.com{suffix}/{bucket}")
                } else {
                    format!("https://{bucket}.s3.{region}.amazonaws.com{suffix}/")
                }
            };
            match credential {
                Credential::Aws {
                    credentials,
                    region,
                    endpoint,
                    tls,
                } => {
                    let base = if endpoint.is_empty() {
                        aws(region)
                    } else {
                        let scheme = if *tls { "https" } else { "http" };
                        format!("{scheme}://{endpoint}/{bucket}")
                    };
                    let url = s3_query(&base);
                    let headers = signed_headers(&url, credentials, region, now)?;
                    Ok(Request { url, headers })
                }
                other => {
                    let region = match other {
                        Credential::S3Public { region } => region.as_str(),
                        _ => "us-east-1",
                    };
                    Ok(Request {
                        url: s3_query(&aws(region)),
                        headers: Vec::new(),
                    })
                }
            }
        }
        Location::Gcs { bucket, .. } => {
            if let Credential::GoogleHmac(key) = credential {
                let url = s3_query(&format!("https://storage.googleapis.com/{bucket}"));
                let headers = signed_headers(&url, key, "auto", now)?;
                return Ok(Request { url, headers });
            }
            let mut pairs = vec![
                ("delimiter", "/"),
                ("maxResults", page.as_str()),
                ("prefix", prefix.as_str()),
                ("fields", "items(name,size),prefixes,nextPageToken"),
            ];
            if let Some(next) = next {
                pairs.push(("pageToken", next));
            }
            let base = format!("https://storage.googleapis.com/storage/v1/b/{bucket}/o");
            let headers = match credential {
                Credential::GoogleToken(token) => {
                    vec![("authorization".to_string(), format!("Bearer {token}"))]
                }
                _ => Vec::new(),
            };
            Ok(Request {
                url: with_query(&base, &pairs),
                headers,
            })
        }
        Location::Azure {
            account, container, ..
        } => {
            let mut pairs = vec![
                ("restype", "container"),
                ("comp", "list"),
                ("delimiter", "/"),
                ("maxresults", page.as_str()),
                ("prefix", prefix.as_str()),
            ];
            if let Some(next) = next {
                pairs.push(("marker", next));
            }
            let mut url = with_query(
                &format!("https://{account}.blob.core.windows.net/{container}"),
                &pairs,
            );
            let mut headers = vec![("x-ms-version".to_string(), "2023-11-03".to_string())];
            match credential {
                Credential::AzureToken(token) => {
                    headers.push(("authorization".to_string(), format!("Bearer {token}")));
                }
                Credential::AzureSas(sas) => {
                    url.push('&');
                    url.push_str(sas);
                }
                _ => {}
            }
            Ok(Request { url, headers })
        }
    }
}

/// Why the store refused, without its answer's request echo.
fn refused(status: u16, body: &str) -> LakeError {
    let code = Document::parse(body.trim_start_matches('\u{feff}'))
        .ok()
        .and_then(|document| child(document.root_element(), "Code").map(str::to_string))
        .unwrap_or_default();
    let detail = format!("HTTP {status} {code}").trim_end().to_string();
    let (key, english) = match status {
        401 | 403 => (
            "workbench.lakehouse.store_denied",
            "The store refused this sign-in",
        ),
        301 | 307 | 400 => (
            "workbench.lakehouse.store_region",
            "The store did not accept the request. Check the region",
        ),
        404 => (
            "workbench.lakehouse.store_not_found",
            "There is no such bucket or container",
        ),
        _ => (
            "workbench.lakehouse.store_failed",
            "The store could not list this folder",
        ),
    };
    LakeError::Message(
        DisplayMessage::new(key, format!("{english} ({detail}).")).with_arg("detail", detail),
    )
}

async fn fetch_page(
    client: &Client,
    location: &Location,
    credential: &Credential,
    next: Option<&str>,
) -> Result<Page, LakeError> {
    let request = request(location, credential, next, SystemTime::now())?;
    let mut call = client.get(&request.url);
    for (name, value) in &request.headers {
        call = call.header(name, value);
    }
    // The URL can carry a SAS token, so it is cut from every error.
    let plain = |error: reqwest::Error| {
        if is_blocked(&error) {
            LakeError::other(error_text(&error))
        } else {
            LakeError::other(error.without_url())
        }
    };
    let response = call.send().await.map_err(plain)?;
    let status = response.status();
    let body = response.text().await.map_err(plain)?;
    if !status.is_success() {
        return Err(refused(status.as_u16(), &body));
    }
    match (location, credential) {
        (Location::Gcs { .. }, Credential::GoogleHmac(_)) | (Location::S3 { .. }, _) => {
            parse_s3(&body)
        }
        (Location::Gcs { .. }, _) => parse_gcs(&body),
        _ => parse_azure(&body),
    }
}

fn entry(path: String, is_folder: bool, bytes: Option<u64>) -> Option<Entry> {
    let name = path.trim_end_matches('/').rsplit('/').next()?.to_string();
    (!name.is_empty()).then_some(Entry {
        name,
        path,
        is_folder,
        bytes,
    })
}

/// What a folder holding `entries` is: a Delta table has a `_delta_log`
/// folder, an Iceberg table a `metadata` and usually a `data` folder.
fn table_format(entries: &[Entry]) -> Option<Format> {
    let has = |name: &str| entries.iter().any(|e| e.is_folder && e.name == name);
    if has("_delta_log") {
        Some(Format::Delta)
    } else if has("metadata") && !entries.iter().any(|e| !e.is_folder) {
        Some(Format::Iceberg)
    } else {
        None
    }
}

fn finish(mut entries: Vec<Entry>, truncated: bool) -> Listing {
    entries.sort_by(|a, b| b.is_folder.cmp(&a.is_folder).then(a.name.cmp(&b.name)));
    let table = table_format(&entries);
    Listing {
        entries,
        truncated,
        table,
    }
}

fn list_local(path: &Path) -> Result<Listing, LakeError> {
    let mut entries = Vec::new();
    let mut truncated = false;
    for item in std::fs::read_dir(path).map_err(LakeError::other)? {
        if entries.len() == MAX_ENTRIES {
            truncated = true;
            break;
        }
        let item = item.map_err(LakeError::other)?;
        // Follows a link; a broken one is left out.
        let Ok(metadata) = std::fs::metadata(item.path()) else {
            continue;
        };
        let name = item.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        entries.push(Entry {
            name,
            path: item.path().to_string_lossy().into_owned(),
            is_folder: metadata.is_dir(),
            bytes: metadata.is_file().then_some(metadata.len()),
        });
    }
    Ok(finish(entries, truncated))
}

/// The folders and files directly in `folder`.
pub async fn list(folder: &Location, credential: &Credential) -> Result<Listing, LakeError> {
    if let Location::Local { path } = folder {
        let path = path.clone();
        return tokio::task::spawn_blocking(move || list_local(&path))
            .await
            .map_err(LakeError::other)?;
    }
    let folder = folder.as_folder();
    let client = client(Feature::CloudStorage)?;
    let mut entries: Vec<Entry> = Vec::new();
    let mut next: Option<String> = None;
    loop {
        let page = fetch_page(&client, &folder, credential, next.as_deref()).await?;
        entries.extend(
            page.folders
                .into_iter()
                .filter_map(|path| entry(path, true, None)),
        );
        // The folder itself can be listed as an empty object.
        let own = folder.path();
        entries.extend(
            page.files
                .into_iter()
                .filter(|(path, _)| *path != own && !path.ends_with('/'))
                .filter_map(|(path, bytes)| entry(path, false, bytes)),
        );
        next = page.next;
        if next.is_none() || entries.len() >= MAX_ENTRIES {
            return Ok(finish(entries, next.is_some()));
        }
    }
}

/// `00012-….metadata.json` and `v12.metadata.json` carry their number first.
fn metadata_version(name: &str) -> Option<u64> {
    let stem = name.strip_suffix(".metadata.json")?;
    let digits: String = stem
        .trim_start_matches('v')
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

/// The metadata file an Iceberg table without a version hint starts from: the
/// one with the highest number. `None` when DuckDB finds the start itself.
/// Without a catalog the newest file is the best answer there is.
pub async fn iceberg_metadata(
    table: &Location,
    credential: &Credential,
) -> Result<Option<String>, LakeError> {
    let folder = match table {
        Location::Local { path } => Location::Local {
            path: path.join("metadata"),
        },
        remote => remote.at(&format!("{}metadata/", remote.as_folder().path())),
    };
    let listing = list(&folder, credential).await?;
    newest_metadata(&listing)
}

fn newest_metadata(listing: &Listing) -> Result<Option<String>, LakeError> {
    if listing
        .entries
        .iter()
        .any(|e| e.name == "version-hint.text")
    {
        return Ok(None);
    }
    let newest = listing
        .entries
        .iter()
        .filter_map(|e| Some((metadata_version(&e.name)?, e)))
        .max_by_key(|(version, _)| *version);
    match newest {
        // Names sort by age, so a cut list may miss the newest one.
        Some((_, entry)) if !listing.truncated => Ok(Some(entry.path.clone())),
        _ => Err(LakeError::Message(DisplayMessage::new(
            "workbench.lakehouse.iceberg_no_metadata",
            "SQLLY could not find the newest Iceberg metadata file in this folder.",
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_credential_types::Credentials;

    #[tokio::test]
    async fn offline_no_store_is_listed() {
        let _offline = sqlly_ai::outbound::OfflineHere::start();
        for uri in ["s3://b/t/", "gs://b/t/"] {
            let folder = Location::parse(uri).unwrap();
            assert_eq!(
                list(&folder, &Credential::Public).await,
                Err(LakeError::other(sqlly_ai::outbound::NotSent::Offline)),
                "{uri}"
            );
        }
    }

    #[test]
    fn an_s3_page_with_escaped_names() {
        let page = parse_s3(
            r#"<?xml version="1.0"?><ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
            <Contents><Key>raw/a&amp;b.parquet</Key><Size>12</Size></Contents>
            <Contents><Key>raw/nosize.csv</Key></Contents>
            <CommonPrefixes><Prefix>raw/_delta_log/</Prefix></CommonPrefixes>
            <NextContinuationToken>t+/=</NextContinuationToken></ListBucketResult>"#,
        )
        .unwrap();
        assert_eq!(page.files[0], ("raw/a&b.parquet".to_string(), Some(12)));
        assert_eq!(page.files[1].1, None);
        assert_eq!(page.folders, ["raw/_delta_log/"]);
        assert_eq!(page.next.as_deref(), Some("t+/="));
        assert!(parse_s3("<html/>").is_err());
        assert!(parse_s3("not xml").is_err());
    }

    #[test]
    fn azure_and_google_pages() {
        let page = parse_azure(
            "\u{feff}<EnumerationResults><Blobs>\
             <BlobPrefix><Name>t/metadata/</Name></BlobPrefix>\
             <Blob><Name>t/x</Name><Properties><Content-Length>0</Content-Length><ResourceType>directory</ResourceType></Properties></Blob>\
             <Blob><Name>t/a.csv</Name><Properties><Content-Length>7</Content-Length></Properties></Blob>\
             </Blobs><NextMarker /></EnumerationResults>",
        )
        .unwrap();
        assert_eq!(page.folders, ["t/metadata/"]);
        assert_eq!(page.files, [("t/a.csv".to_string(), Some(7))]);
        assert_eq!(page.next, None);
        let page = parse_gcs(
            r#"{"prefixes":["a/"],"items":[{"name":"b.json","size":"9"}],"nextPageToken":"n"}"#,
        )
        .unwrap();
        assert_eq!(page.files, [("b.json".to_string(), Some(9))]);
        assert_eq!(page.next.as_deref(), Some("n"));
        assert_eq!(parse_gcs("{}").unwrap(), Page::default());
    }

    #[test]
    fn requests_go_to_the_right_host_and_errors_hide_the_credential() {
        let aws = Credential::Aws {
            credentials: Credentials::new("AKIA", "hunter2", None, None, "test"),
            region: "eu-west-1".into(),
            endpoint: String::new(),
            tls: true,
        };
        let at = |uri: &str| Location::parse(uri).unwrap();
        let sent = request(&at("s3://b/raw data/"), &aws, None, SystemTime::UNIX_EPOCH).unwrap();
        assert_eq!(
            sent.url,
            "https://b.s3.eu-west-1.amazonaws.com/?delimiter=%2F&list-type=2&max-keys=1000&prefix=raw%20data%2F"
        );
        assert!(!format!("{sent:?}").contains("hunter2"));
        let dotted = request(&at("s3://a.b/"), &aws, None, SystemTime::UNIX_EPOCH).unwrap();
        assert!(
            dotted
                .url
                .starts_with("https://s3.eu-west-1.amazonaws.com/a.b?")
        );
        let public = request(
            &at("gs://b/x/"),
            &Credential::Public,
            Some("n"),
            SystemTime::UNIX_EPOCH,
        )
        .unwrap();
        assert!(public.headers.is_empty() && public.url.ends_with("&pageToken=n"));
        let error = refused(
            403,
            "<Error><Code>SignatureDoesNotMatch</Code><StringToSign>secret</StringToSign></Error>",
        );
        let text = error.message().into_fallback();
        assert!(text.contains("SignatureDoesNotMatch") && !text.contains("secret"));
    }

    fn folder(name: &str) -> Entry {
        entry(format!("t/{name}/"), true, None).unwrap()
    }

    fn file(name: &str) -> Entry {
        entry(format!("t/{name}"), false, Some(1)).unwrap()
    }

    #[test]
    fn tables_are_known_by_their_folders() {
        let table = |entries| finish(entries, false).table;
        assert_eq!(
            table(vec![folder("_delta_log"), file("a.parquet")]),
            Some(Format::Delta)
        );
        assert_eq!(
            table(vec![folder("metadata"), folder("data")]),
            Some(Format::Iceberg)
        );
        assert_eq!(table(vec![folder("metadata"), file("a.parquet")]), None);
        assert_eq!(table(vec![]), None);
    }

    #[test]
    fn the_newest_iceberg_metadata_by_number() {
        let names = ["v9.metadata.json", "v10.metadata.json", "snap-1.avro"];
        let mut listing = finish(names.map(file).to_vec(), false);
        assert_eq!(
            newest_metadata(&listing).unwrap().as_deref(),
            Some("t/v10.metadata.json")
        );
        listing.truncated = true;
        assert!(newest_metadata(&listing).is_err());
        listing.entries.push(file("version-hint.text"));
        assert_eq!(newest_metadata(&listing).unwrap(), None);
        assert!(newest_metadata(&Listing::default()).is_err());
    }

    #[tokio::test]
    async fn a_new_commit_moves_the_start_of_an_iceberg_table() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("metadata");
        std::fs::create_dir(&folder).unwrap();
        let table = Location::Local {
            path: root.path().to_path_buf(),
        };
        for version in ["v1", "v2"] {
            let file = folder.join(format!("{version}.metadata.json"));
            std::fs::write(&file, b"{}").unwrap();
            let start = iceberg_metadata(&table, &Credential::Public).await.unwrap();
            assert_eq!(start.as_deref(), file.to_str());
        }
    }

    #[test]
    fn a_local_folder() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("sub")).unwrap();
        std::fs::write(root.path().join("a.csv"), b"x\n").unwrap();
        std::fs::write(root.path().join(".hidden"), b"x").unwrap();
        let listing = list_local(root.path()).unwrap();
        let names: Vec<_> = listing.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["sub", "a.csv"]);
        assert_eq!(listing.entries[1].bytes, Some(2));
        assert!(list_local(&root.path().join("missing")).is_err());
    }
}
