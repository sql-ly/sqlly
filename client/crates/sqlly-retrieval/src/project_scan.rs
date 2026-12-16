//! Artifact scan for an exported project directory: every file must be the
//! manifest or a declared bundle file with a matching checksum, and no file
//! may carry something that looks like a secret or a machine-local path. The
//! scan is a guard, not proof that content is safe to publish.

use std::io::{self, Read};

use sha2::{Digest, Sha256};

use super::*;
use crate::fingerprint::hex_encode;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScanFindingKind {
    UndeclaredFile,
    MissingBundleFile,
    ChecksumMismatch,
    PossibleSecret,
    LocalPath,
    InvalidManifest,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScanFinding {
    pub kind: ScanFindingKind,
    pub path: String,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactScanReport {
    pub files_scanned: usize,
    pub findings: Vec<ScanFinding>,
}

impl ArtifactScanReport {
    pub fn passed(&self) -> bool {
        self.findings.is_empty()
    }
}

/// Result of parsing `sqlly-retrieval-project.json` during an artifact scan.
pub type ParsedProjectManifest = Option<std::result::Result<ProjectManifest, String>>;

/// Scan a project's files. `files` holds every file in the project directory
/// as (relative forward-slash path, bytes), including the manifest.
pub fn scan_project_artifacts(files: &[(String, Vec<u8>)]) -> ArtifactScanReport {
    scan_project_artifacts_with_manifest(files).0
}

/// Scan a project's files and also return the parsed [`ProjectManifest`] so
/// callers do not have to parse and validate it a second time.
pub fn scan_project_artifacts_with_manifest(
    files: &[(String, Vec<u8>)],
) -> (ArtifactScanReport, ParsedProjectManifest) {
    let mut findings = Vec::new();
    let manifest = files
        .iter()
        .find(|(path, _)| path == PROJECT_MANIFEST_FILE)
        .map(|(_, bytes)| parse_manifest_bytes(bytes));
    let declared = declared_files(&manifest, &mut findings);
    let present: BTreeSet<&str> = files.iter().map(|(path, _)| path.as_str()).collect();
    for (path, bytes) in files {
        if path != PROJECT_MANIFEST_FILE {
            match declared.get(path.as_str()) {
                None => findings.push(finding(
                    ScanFindingKind::UndeclaredFile,
                    path,
                    "the file is not declared in the manifest's sample bundle",
                )),
                Some(file) => {
                    let actual = hex_encode(&Sha256::digest(bytes));
                    if !actual.eq_ignore_ascii_case(&file.sha256)
                        || file.bytes != bytes.len() as u64
                    {
                        findings.push(finding(
                            ScanFindingKind::ChecksumMismatch,
                            path,
                            "the file does not match its declared size and SHA-256",
                        ));
                    }
                }
            }
        }
        scan_content(path, bytes, &mut findings);
    }
    append_missing_bundle_files(&declared, &present, &mut findings);
    (
        ArtifactScanReport {
            files_scanned: files.len(),
            findings,
        },
        manifest,
    )
}

/// Stream-scan a project's files from caller-opened readers, hashing and
/// scanning each non-manifest file in bounded chunks so callers do not have to
/// hold the entire project directory in memory or parse the manifest twice.
pub fn scan_project_readers<R, F>(
    paths: &[String],
    mut open: F,
) -> io::Result<(ArtifactScanReport, ParsedProjectManifest)>
where
    R: Read,
    F: FnMut(&str) -> io::Result<R>,
{
    let mut findings = Vec::new();
    let mut manifest_bytes = None;
    let manifest = if paths.iter().any(|path| path == PROJECT_MANIFEST_FILE) {
        let mut reader = open(PROJECT_MANIFEST_FILE)?;
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes)?;
        let parsed = parse_manifest_bytes(&bytes);
        manifest_bytes = Some(bytes);
        Some(parsed)
    } else {
        None
    };
    let declared = declared_files(&manifest, &mut findings);
    let present: BTreeSet<&str> = paths.iter().map(String::as_str).collect();
    for path in paths {
        if path == PROJECT_MANIFEST_FILE {
            if let Some(bytes) = manifest_bytes.as_deref() {
                scan_content(path, bytes, &mut findings);
            }
            continue;
        }
        let mut reader = open(path)?;
        let (actual_sha256, actual_bytes, mask) = stream_hash_and_scan(&mut reader)?;
        match declared.get(path.as_str()) {
            None => findings.push(finding(
                ScanFindingKind::UndeclaredFile,
                path,
                "the file is not declared in the manifest's sample bundle",
            )),
            Some(file) => {
                if !actual_sha256.eq_ignore_ascii_case(&file.sha256) || file.bytes != actual_bytes {
                    findings.push(finding(
                        ScanFindingKind::ChecksumMismatch,
                        path,
                        "the file does not match its declared size and SHA-256",
                    ));
                }
            }
        }
        emit_mask_findings(path, mask, &mut findings);
    }
    append_missing_bundle_files(&declared, &present, &mut findings);
    Ok((
        ArtifactScanReport {
            files_scanned: paths.len(),
            findings,
        },
        manifest,
    ))
}

/// SHA-256 of a bundle file, for building a [`BundleFile`] entry.
pub fn bundle_file_sha256(bytes: &[u8]) -> String {
    hex_encode(&Sha256::digest(bytes))
}

fn parse_manifest_bytes(bytes: &[u8]) -> std::result::Result<ProjectManifest, String> {
    std::str::from_utf8(bytes)
        .map_err(|error| error.to_string())
        .and_then(|text| ProjectManifest::from_json(text).map_err(|error| error.to_string()))
}

fn declared_files<'a>(
    manifest: &'a ParsedProjectManifest,
    findings: &mut Vec<ScanFinding>,
) -> BTreeMap<&'a str, &'a BundleFile> {
    match manifest {
        Some(Ok(manifest)) => manifest
            .sample_bundle
            .iter()
            .flat_map(|bundle| &bundle.files)
            .map(|file| (file.path.as_str(), file))
            .collect(),
        Some(Err(error)) => {
            findings.push(finding(
                ScanFindingKind::InvalidManifest,
                PROJECT_MANIFEST_FILE,
                error,
            ));
            BTreeMap::new()
        }
        None => {
            findings.push(finding(
                ScanFindingKind::InvalidManifest,
                PROJECT_MANIFEST_FILE,
                "the project has no manifest",
            ));
            BTreeMap::new()
        }
    }
}

fn append_missing_bundle_files(
    declared: &BTreeMap<&str, &BundleFile>,
    present: &BTreeSet<&str>,
    findings: &mut Vec<ScanFinding>,
) {
    for path in declared.keys().filter(|path| !present.contains(*path)) {
        findings.push(finding(
            ScanFindingKind::MissingBundleFile,
            path,
            "a declared bundle file is missing",
        ));
    }
}

const SECRET_RULES: &[(&[u8], &str)] = &[
    (b"-----begin", "a PEM private key or certificate block"),
    (b"akia", "an AWS access key ID"),
    (b"asia", "an AWS temporary access key ID"),
    (b"\"password\"", "a password field"),
    (b"\"api_key\"", "an API key field"),
    (b"\"apikey\"", "an API key field"),
    (b"\"secret\"", "a secret field"),
    (b"\"client_secret\"", "a client secret field"),
    (b"\"private_key\"", "a private key field"),
    (b"\"access_token\"", "an access token field"),
    (b"\"refresh_token\"", "a refresh token field"),
    (
        b"\"aws_secret_access_key\"",
        "an AWS secret access key field",
    ),
    (b"authorization", "a bearer token"),
    (b"sig=", "a signed URL token"),
];

const URL_CRED_BIT: u32 = 1 << SECRET_RULES.len();
const MACOS_PATH_BIT: u32 = 1 << (SECRET_RULES.len() + 1);
const LINUX_PATH_BIT: u32 = 1 << (SECRET_RULES.len() + 2);
const WINDOWS_PATH_BIT: u32 = 1 << (SECRET_RULES.len() + 3);
const _: () = assert!(SECRET_RULES.len() + 4 <= u32::BITS as usize);

fn scan_content(path: &str, bytes: &[u8], findings: &mut Vec<ScanFinding>) {
    let mask = scan_slice_mask(bytes, 0);
    emit_mask_findings(path, mask, findings);
}

fn scan_slice_mask(bytes: &[u8], mut mask: u32) -> u32 {
    for (rule_index, &(needle, _)) in SECRET_RULES.iter().enumerate() {
        let bit = 1_u32 << rule_index;
        if mask & bit == 0
            && ascii_case_insensitive_indices(bytes, needle)
                .any(|index| looks_like_secret(needle, &bytes[index..]))
        {
            mask |= bit;
        }
    }
    if mask & URL_CRED_BIT == 0 && url_with_credentials(bytes) {
        mask |= URL_CRED_BIT;
    }
    if mask & MACOS_PATH_BIT == 0 && contains_ascii_case_insensitive(bytes, b"/users/") {
        mask |= MACOS_PATH_BIT;
    }
    if mask & LINUX_PATH_BIT == 0 && contains_ascii_case_insensitive(bytes, b"/home/") {
        mask |= LINUX_PATH_BIT;
    }
    if mask & WINDOWS_PATH_BIT == 0 && has_windows_user_path(bytes) {
        mask |= WINDOWS_PATH_BIT;
    }
    mask
}

fn emit_mask_findings(path: &str, mask: u32, findings: &mut Vec<ScanFinding>) {
    for (rule_index, &(_, what)) in SECRET_RULES.iter().enumerate() {
        if mask & (1_u32 << rule_index) != 0 {
            findings.push(finding(ScanFindingKind::PossibleSecret, path, what));
        }
    }
    if mask & URL_CRED_BIT != 0 {
        findings.push(finding(
            ScanFindingKind::PossibleSecret,
            path,
            "a URL with embedded credentials",
        ));
    }
    if mask & MACOS_PATH_BIT != 0 {
        findings.push(finding(
            ScanFindingKind::LocalPath,
            path,
            "a macOS home-directory path",
        ));
    }
    if mask & LINUX_PATH_BIT != 0 {
        findings.push(finding(
            ScanFindingKind::LocalPath,
            path,
            "a Linux home-directory path",
        ));
    }
    if mask & WINDOWS_PATH_BIT != 0 {
        findings.push(finding(
            ScanFindingKind::LocalPath,
            path,
            "a Windows user path",
        ));
    }
}

fn stream_hash_and_scan<R: Read>(reader: &mut R) -> io::Result<(String, u64, u32)> {
    const CHUNK_SIZE: usize = 64 * 1024;
    const OVERLAP: usize = 1024;
    let mut hasher = Sha256::new();
    let mut total_bytes = 0_u64;
    let mut mask = 0_u32;
    let mut buffer = vec![0_u8; OVERLAP + CHUNK_SIZE];
    let mut carry = 0_usize;
    loop {
        let read = reader.read(&mut buffer[carry..carry + CHUNK_SIZE])?;
        if read == 0 {
            break;
        }
        let fresh = &buffer[carry..carry + read];
        hasher.update(fresh);
        total_bytes = total_bytes.saturating_add(read as u64);
        let filled = carry + read;
        mask = scan_slice_mask(&buffer[..filled], mask);
        carry = filled.min(OVERLAP);
        buffer.copy_within(filled - carry..filled, 0);
    }
    Ok((hex_encode(&hasher.finalize()), total_bytes, mask))
}

fn contains_ascii_case_insensitive(haystack: &[u8], needle: &[u8]) -> bool {
    ascii_case_insensitive_indices(haystack, needle)
        .next()
        .is_some()
}

fn ascii_case_insensitive_indices<'a>(
    haystack: &'a [u8],
    needle: &'a [u8],
) -> impl Iterator<Item = usize> + 'a {
    let mut pos = 0_usize;
    let first_lo = needle.first().copied().map(|b| b.to_ascii_lowercase());
    let first_hi = needle.first().copied().map(|b| b.to_ascii_uppercase());
    std::iter::from_fn(move || {
        let (Some(lo), Some(hi)) = (first_lo, first_hi) else {
            return None;
        };
        if needle.len() > haystack.len() {
            return None;
        }
        let limit = haystack.len() - needle.len();
        while pos <= limit {
            let byte = haystack[pos];
            if (byte == lo || byte == hi)
                && haystack[pos..pos + needle.len()].eq_ignore_ascii_case(needle)
            {
                let found = pos;
                pos += 1;
                return Some(found);
            }
            pos += 1;
        }
        None
    })
}

fn trim_ascii_start(mut bytes: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = bytes.split_first() {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

fn trim_horizontal_ws(mut bytes: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = bytes.split_first() {
        if first == b' ' || first == b'\t' {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

fn trim_json_horizontal_ws(mut bytes: &[u8]) -> &[u8] {
    loop {
        if let Some((&first, rest)) = bytes.split_first()
            && (first == b' ' || first == b'\t')
        {
            bytes = rest;
        } else if let Some(rest) = bytes.strip_prefix(b"\\t") {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

fn looks_like_bearer_authorization(rest: &[u8]) -> bool {
    let after = &rest[b"authorization".len()..];
    if let Some(after_quote) = after.strip_prefix(b"\"") {
        // JSON header form: `"Authorization": "Bearer <token>"`.
        let Some(after_colon) = trim_ascii_start(after_quote).strip_prefix(b":") else {
            return false;
        };
        let Some(after_open) = trim_ascii_start(after_colon).strip_prefix(b"\"") else {
            return false;
        };
        let value = trim_json_horizontal_ws(after_open);
        let Some(after_bearer) = value
            .get(..6)
            .filter(|prefix| prefix.eq_ignore_ascii_case(b"bearer"))
            .map(|_| &value[6..])
        else {
            return false;
        };
        let token = trim_json_horizontal_ws(after_bearer);
        if token.len() == after_bearer.len() {
            return false;
        }
        return token
            .first()
            .is_some_and(|&b| b != b'"' && !b.is_ascii_whitespace());
    }
    // HTTP header form: `Authorization: Bearer ...` with arbitrary spaces/tabs.
    let Some(after_colon) = trim_horizontal_ws(after).strip_prefix(b":") else {
        return false;
    };
    let value = trim_horizontal_ws(after_colon);
    value
        .get(..6)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"bearer"))
        && value.get(6).is_none_or(u8::is_ascii_whitespace)
}

fn looks_like_secret(needle: &[u8], rest: &[u8]) -> bool {
    match needle {
        // An AWS key ID is AKIA plus 16 upper-case alphanumerics.
        b"akia" => rest
            .get(..20)
            .is_some_and(|bytes| bytes.iter().all(u8::is_ascii_alphanumeric)),
        // Temporary AWS STS key ID: exact uppercase `ASIA` + 16 `[A-Z0-9]` to avoid
        // false positives on English words like "AsiaPacificRegion...".
        b"asia" => rest.get(..20).is_some_and(|bytes| {
            bytes.starts_with(b"ASIA")
                && bytes
                    .iter()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        }),
        b"authorization" => looks_like_bearer_authorization(rest),
        // A JSON key only counts when it carries a non-empty string value.
        key if key.starts_with(b"\"") => trim_ascii_start(&rest[key.len()..])
            .strip_prefix(b":")
            .map(trim_ascii_start)
            .is_some_and(|value| value.starts_with(b"\"") && !value.starts_with(b"\"\"")),
        _ => true,
    }
}

fn has_windows_user_path(bytes: &[u8]) -> bool {
    const PATTERNS: &[&[u8]] = &[b":\\users\\", b":\\\\users\\\\", b":/users/"];
    PATTERNS.iter().any(|&pattern| {
        ascii_case_insensitive_indices(bytes, pattern)
            .any(|index| index > 0 && bytes[index - 1].is_ascii_alphabetic())
    })
}

fn url_with_credentials(bytes: &[u8]) -> bool {
    const DELIMITERS: &[u8] = b"/\"' \t\r\n?#,)>";
    let mut offset = 0_usize;
    while offset + 3 <= bytes.len() {
        let Some(rel) = bytes[offset..]
            .windows(3)
            .position(|window| window == b"://")
        else {
            break;
        };
        let after = offset + rel + 3;
        let rest = &bytes[after..];
        let end = rest
            .iter()
            .position(|byte| DELIMITERS.contains(byte))
            .unwrap_or(rest.len());
        let authority = &rest[..end];
        if let Some(at) = authority.iter().position(|&byte| byte == b'@')
            && authority[..at].contains(&b':')
        {
            return true;
        }
        offset = after;
    }
    false
}

fn finding(kind: ScanFindingKind, path: &str, detail: impl Into<String>) -> ScanFinding {
    ScanFinding {
        kind,
        path: path.to_owned(),
        detail: detail.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has_secret_finding(bytes: &[u8]) -> bool {
        let mut findings = Vec::new();
        scan_content("test.json", bytes, &mut findings);
        findings
            .iter()
            .any(|f| f.kind == ScanFindingKind::PossibleSecret)
    }

    #[test]
    fn catches_json_and_whitespace_bearer_headers() {
        for sample in [
            br#"{"Authorization": "Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig"}"#.as_slice(),
            br#"{"authorization": "bearer\ttok123"}"#.as_slice(),
            b"Authorization:   Bearer   tok123\n".as_slice(),
            b"Authorization:\tBearer\ttok123\n".as_slice(),
            b"authorization:  \t bearer tok123".as_slice(),
        ] {
            assert!(
                has_secret_finding(sample),
                "expected secret finding for {}",
                String::from_utf8_lossy(sample)
            );
        }
        // Non-bearer or empty bearer should not false-positive.
        for benign in [
            br#"{"authorization": "none"}"#.as_slice(),
            br#"{"Authorization": "Bearer "}"#.as_slice(),
            b"authorization policy is documented here".as_slice(),
        ] {
            assert!(
                !has_secret_finding(benign),
                "unexpected secret finding for {}",
                String::from_utf8_lossy(benign)
            );
        }
    }

    #[test]
    fn catches_temporary_aws_sts_keys_without_flagging_prose() {
        assert!(has_secret_finding(b"key=ASIAIOSFODNN7EXAMPLE"));
        assert!(!has_secret_finding(b"region=AsiaPacificRegion2026"));
        assert!(!has_secret_finding(b"asian cuisine notes"));
    }

    #[test]
    fn catches_common_json_secret_fields() {
        for sample in [
            br#"{"client_secret": "cs-live-123"}"#.as_slice(),
            br#"{"private_key": "pk-abc"}"#.as_slice(),
            br#"{"refresh_token": "rt-xyz"}"#.as_slice(),
            br#"{"aws_secret_access_key": "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"}"#.as_slice(),
        ] {
            assert!(
                has_secret_finding(sample),
                "expected secret finding for {}",
                String::from_utf8_lossy(sample)
            );
        }
        // Empty string values remain benign.
        assert!(!has_secret_finding(
            br#"{"client_secret": "", "private_key": "", "refresh_token": "", "aws_secret_access_key": ""}"#
        ));
    }
}
