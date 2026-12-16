use std::borrow::Cow;
use std::sync::Arc;

use super::secret::{REDACTED, SecretString};

/// Parameter, header and storage-option names whose value is a secret.
/// Kept sorted in ASCII lowercase for binary search in [`is_sensitive_name`].
const SENSITIVE_NAMES: &[&str] = &[
    "access_key",
    "access_token",
    "account_key",
    "api_key",
    "apikey",
    "authorization",
    "aws_access_key_id",
    "aws_secret_access_key",
    "aws_session_token",
    "azure_storage_access_key",
    "azure_storage_account_key",
    "azure_storage_client_secret",
    "azure_storage_master_key",
    "azure_storage_sas_key",
    "azure_storage_sas_token",
    "azure_storage_token",
    "bearer_token",
    "client_secret",
    "google_bearer_token",
    "google_service_account_key",
    "google_storage_token",
    "id_token",
    "password",
    "private_key",
    "proxy-authorization",
    "refresh_token",
    "sas_key",
    "sas_token",
    "secret_access_key",
    "service_account_key",
    "session_token",
    "sig",
    "signature",
    "token",
    "x-amz-credential",
    "x-amz-security-token",
    "x-amz-signature",
    "x-api-key",
    "x-goog-api-key",
    "x-goog-credential",
    "x-goog-signature",
    "x-ms-copy-source-authorization",
];

const MAX_SENSITIVE_NAME_LEN: usize = 32;
const MIN_SENSITIVE_NAME_LEN: usize = 3;

/// Removes secrets from text that is about to be shown, logged or stored:
/// every known credential value verbatim, plus any value attached to a
/// sensitive parameter/header name, URL user info and `Authorization`
/// header contents (signed URL tokens, SAS signatures, bearer tokens).
#[derive(Clone, Default)]
pub struct Redactor {
    secrets: Arc<Vec<SecretString>>,
}

impl std::fmt::Debug for Redactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Redactor")
            .field("secrets", &self.secrets.len())
            .finish()
    }
}

impl Redactor {
    pub fn new(secrets: impl IntoIterator<Item = SecretString>) -> Self {
        let mut secrets: Vec<SecretString> = secrets
            .into_iter()
            .filter(|secret| secret.expose().trim().len() >= 4)
            .collect();
        // Longest first, so a secret containing another is removed whole.
        secrets.sort_by_key(|secret| std::cmp::Reverse(secret.expose().len()));
        Self {
            secrets: Arc::new(secrets),
        }
    }

    pub fn redact(&self, text: &str) -> String {
        let mut out = text.to_owned();
        for secret in self.secrets.iter() {
            if out.contains(secret.expose()) {
                out = out.replace(secret.expose(), REDACTED);
            }
        }
        redact_text(&out)
    }

    /// The error and every `source()` below it, joined with `: `, redacted.
    pub fn redact_chain(&self, error: &(dyn std::error::Error + 'static)) -> String {
        self.redact(&error_chain(error))
    }
}

/// The error and its `source()` chain as one line, unredacted. Callers must
/// pass the result through a [`Redactor`] before it leaves the adapter.
pub(crate) fn error_chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut current = Some(error);
    while let Some(error) = current {
        let text = error.to_string();
        // SDK errors often repeat their source's text; skip exact repeats.
        if !parts.iter().any(|part| part.contains(&text)) {
            parts.push(text);
        }
        current = error.source();
        if parts.len() >= 12 {
            break;
        }
    }
    parts.join(": ")
}

/// Secret-list-free scrubbing: PEM key blocks, URL user info, sensitive
/// `name=value` / `name: value` pairs (query strings, headers, JSON, storage
/// options) and `Authorization` / `Proxy-Authorization` header contents.
pub fn redact_text(text: &str) -> String {
    let text = redact_pem_blocks(text);
    let text = redact_userinfo(&text);
    redact_named_values(&text).into_owned()
}

fn redact_pem_blocks(text: &str) -> Cow<'_, str> {
    const BEGIN: &str = "-----BEGIN ";
    const DASHES: &str = "-----";
    if !text.contains(BEGIN) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut position = 0;
    let bytes = text.as_bytes();
    while let Some(rel) = text[position..].find(BEGIN) {
        let start = position + rel;
        let label_start = start + BEGIN.len();
        let Some(label_rel_end) = text[label_start..].find(DASHES) else {
            break;
        };
        let label = &text[label_start..label_start + label_rel_end];
        let header_end = label_start + label_rel_end + DASHES.len();
        if label.is_empty()
            || label.len() > 64
            || label.bytes().any(|b| b == b'\n' || b == b'\r')
            || !label.to_ascii_uppercase().ends_with("KEY")
        {
            out.push_str(&text[position..header_end]);
            position = header_end;
            continue;
        }
        out.push_str(&text[position..start]);
        out.push_str(REDACTED);
        let end_marker = format!("-----END {label}-----");
        if let Some(rel_end) = text[header_end..].find(&end_marker) {
            position = header_end + rel_end + end_marker.len();
        } else {
            // Truncated PEM block without a footer: consume contiguous PEM body
            // characters (including JSON-escaped `\n` / `\r`).
            let mut cursor = header_end;
            while cursor < bytes.len() {
                if bytes[cursor] == b'\\'
                    && cursor + 1 < bytes.len()
                    && matches!(bytes[cursor + 1], b'n' | b'r')
                {
                    cursor += 2;
                    continue;
                }
                let byte = bytes[cursor];
                if byte.is_ascii_alphanumeric()
                    || matches!(byte, b'+' | b'/' | b'=' | b'\r' | b'\n' | b' ')
                {
                    cursor += 1;
                } else {
                    break;
                }
            }
            position = cursor;
        }
    }
    if position == 0 {
        return Cow::Borrowed(text);
    }
    out.push_str(&text[position..]);
    Cow::Owned(out)
}

fn redact_userinfo(text: &str) -> Cow<'_, str> {
    if !text.contains("://") {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find("://") {
        let (head, tail) = rest.split_at(index + 3);
        let scheme_end = index;
        let scheme_start = head[..scheme_end]
            .bytes()
            .rposition(|b| !(b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')))
            .map_or(0, |pos| pos + 1);
        let is_abfss = head[scheme_start..scheme_end].eq_ignore_ascii_case("abfss");
        out.push_str(head);
        let authority_end = tail
            .find(|c: char| {
                matches!(c, '/' | '?' | '#') || c.is_whitespace() || c == '"' || c == '\''
            })
            .unwrap_or(tail.len());
        let authority = &tail[..authority_end];
        // abfss://container@account... is a container name, not a secret,
        // unless it carries `user:pass@`. All other schemes scrub any userinfo.
        match authority.rfind('@') {
            Some(at) if at > 0 && (!is_abfss || authority[..at].contains(':')) => {
                out.push_str(REDACTED);
                out.push_str(&authority[at..]);
            }
            _ => out.push_str(authority),
        }
        rest = &tail[authority_end..];
    }
    out.push_str(rest);
    Cow::Owned(out)
}

fn is_name_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

fn match_sensitive_name(candidate: &[u8]) -> Option<&'static str> {
    let len = candidate.len();
    if !(MIN_SENSITIVE_NAME_LEN..=MAX_SENSITIVE_NAME_LEN).contains(&len) {
        return None;
    }
    let mut buf = [0u8; MAX_SENSITIVE_NAME_LEN];
    for (slot, &byte) in buf[..len].iter_mut().zip(candidate) {
        *slot = byte.to_ascii_lowercase();
    }
    let lower = std::str::from_utf8(&buf[..len]).ok()?;
    SENSITIVE_NAMES
        .binary_search(&lower)
        .ok()
        .map(|index| SENSITIVE_NAMES[index])
}

fn redact_named_values(text: &str) -> Cow<'_, str> {
    let bytes = text.as_bytes();
    if !bytes.iter().any(|&b| b == b'=' || b == b':') {
        return Cow::Borrowed(text);
    }

    let mut out: Option<String> = None;
    let mut copied = 0usize;
    let mut index = 0usize;

    while index < bytes.len() {
        let byte = bytes[index];
        if byte != b'=' && byte != b':' {
            index += 1;
            continue;
        }
        let sep = index;
        // Walk backwards across optional spaces and closing quotes around the key.
        let mut name_end = sep;
        while name_end > 0 {
            match bytes[name_end - 1] {
                b' ' => name_end -= 1,
                b'"' | b'\'' => {
                    name_end -= 1;
                    if name_end > 0 && bytes[name_end - 1] == b'\\' {
                        name_end -= 1;
                    }
                }
                _ => break,
            }
        }
        let mut name_start = name_end;
        while name_start > 0 && is_name_char(bytes[name_start - 1]) {
            name_start -= 1;
        }
        let Some(name) = match_sensitive_name(&bytes[name_start..name_end]) else {
            index += 1;
            continue;
        };

        let mut cursor = sep + 1;
        while cursor < bytes.len() && bytes[cursor] == b' ' {
            cursor += 1;
        }
        let (value_start, value_end, next_index) = if cursor < bytes.len()
            && matches!(bytes[cursor], b'"' | b'\'')
        {
            let quote = bytes[cursor];
            cursor += 1;
            let start = cursor;
            while cursor < bytes.len() {
                if bytes[cursor] == b'\\' && cursor + 1 < bytes.len() {
                    cursor += 2;
                    continue;
                }
                if bytes[cursor] == quote {
                    break;
                }
                cursor += 1;
            }
            let end = cursor;
            let next = if cursor < bytes.len() {
                cursor + 1
            } else {
                cursor
            };
            (start, end, next)
        } else if cursor + 1 < bytes.len()
            && bytes[cursor] == b'\\'
            && matches!(bytes[cursor + 1], b'"' | b'\'')
        {
            let quote = bytes[cursor + 1];
            cursor += 2;
            let start = cursor;
            while cursor < bytes.len() {
                if bytes[cursor] == b'\\' && cursor + 1 < bytes.len() && bytes[cursor + 1] == quote
                {
                    break;
                }
                cursor += 1;
            }
            let end = cursor;
            let next = (cursor + 2).min(bytes.len());
            (start, end, next)
        } else {
            let start = cursor;
            let whole_line = matches!(name, "authorization" | "proxy-authorization");
            while cursor < bytes.len() {
                let b = bytes[cursor];
                let stop = if whole_line {
                    matches!(b, b'\n' | b'\r' | b'"' | b'\'')
                } else {
                    b.is_ascii_whitespace()
                        || matches!(
                            b,
                            b'&' | b'"' | b'\'' | b',' | b';' | b')' | b']' | b'}' | b'>'
                        )
                };
                if stop {
                    break;
                }
                cursor += 1;
            }
            (start, cursor, cursor)
        };

        if value_end > value_start {
            let buffer = out.get_or_insert_with(|| String::with_capacity(text.len()));
            buffer.push_str(&text[copied..value_start]);
            buffer.push_str(REDACTED);
            copied = value_end;
        }
        index = next_index.max(sep + 1);
    }

    match out {
        Some(mut buffer) => {
            buffer.push_str(&text[copied..]);
            Cow::Owned(buffer)
        }
        None => Cow::Borrowed(text),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrubs_signed_urls_headers_and_storage_options() {
        let input = concat!(
            "error sending request for url (https://bucket.s3.amazonaws.com/t.lance/_versions?",
            "X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AKIDEXAMPLE%2F2026&X-Amz-Signature=deadbeef&X-Amz-Security-Token=FQoG) ",
            "and https://acct.blob.core.windows.net/c/db?sv=2022&sp=rl&sig=abc%2Fdef ",
            "Authorization: Bearer eyJhbGciOi.secret ",
            "{\"aws_secret_access_key\": \"wJalrXUtnFEMI\", \"region\": \"us-east-1\"} ",
            "x-api-key=sk_",
            "live_123 https://user:pa55@minio.local:9000/b"
        );
        let output = redact_text(input);
        for leaked in [
            "AKIDEXAMPLE",
            "deadbeef",
            "FQoG",
            "abc%2Fdef",
            "eyJhbGciOi",
            "wJalrXUtnFEMI",
            concat!("sk_", "live_123"),
            "pa55",
        ] {
            assert!(!output.contains(leaked), "{leaked} leaked: {output}");
        }
        for kept in [
            "us-east-1",
            "X-Amz-Algorithm=AWS4-HMAC-SHA256",
            "sv=2022",
            "minio.local:9000/b",
        ] {
            assert!(output.contains(kept), "{kept} missing: {output}");
        }
    }

    #[test]
    fn keeps_abfss_container_names_and_ordinary_words() {
        let input =
            "open abfss://data@acct.dfs.core.windows.net/t.lance: token bucket full; keys: 3";
        assert_eq!(redact_text(input), input);
    }

    #[test]
    fn exact_secret_values_are_removed_wherever_they_appear() {
        let redactor = Redactor::new([
            SecretString::new("sk-very-secret-value"),
            SecretString::new("ab"),
        ]);
        let output = redactor.redact("invalid key sk-very-secret-value (prefix sk-very) ab");
        assert!(!output.contains("sk-very-secret-value"));
        assert!(output.contains("prefix sk-very"));
        assert!(
            output.ends_with(" ab"),
            "short values are not treated as secrets"
        );
    }

    #[test]
    fn error_chains_are_joined_and_redacted() {
        #[derive(Debug)]
        struct Inner;
        impl std::fmt::Display for Inner {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("403 for https://b.s3.amazonaws.com/x?X-Amz-Signature=cafe")
            }
        }
        impl std::error::Error for Inner {}
        #[derive(Debug)]
        struct Outer(Inner);
        impl std::fmt::Display for Outer {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("open dataset")
            }
        }
        impl std::error::Error for Outer {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }
        let chain = Redactor::default().redact_chain(&Outer(Inner));
        assert!(chain.starts_with("open dataset: 403 for https://b.s3.amazonaws.com/x?"));
        assert!(!chain.contains("cafe"));
    }

    #[test]
    fn sensitive_names_are_sorted_and_within_stack_limit() {
        assert!(
            SENSITIVE_NAMES.windows(2).all(|pair| pair[0] < pair[1]),
            "SENSITIVE_NAMES must stay sorted for binary_search"
        );
        for name in SENSITIVE_NAMES {
            assert!(name.len() >= MIN_SENSITIVE_NAME_LEN && name.len() <= MAX_SENSITIVE_NAME_LEN);
            assert_eq!(*name, name.to_ascii_lowercase());
        }
    }

    #[test]
    fn scrubs_pem_blocks_proxy_auth_single_token_userinfo_and_quoted_values() {
        let pem = "failed to load key:\n-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEAsecretbody\n-----END RSA PRIVATE KEY-----\nretry";
        let scrubbed_pem = redact_text(pem);
        assert!(
            !scrubbed_pem.contains("MIIEowIBAAKCAQEAsecretbody"),
            "{scrubbed_pem}"
        );
        assert!(
            !scrubbed_pem.contains("BEGIN RSA PRIVATE KEY"),
            "{scrubbed_pem}"
        );
        assert!(
            scrubbed_pem.contains("failed to load key:\n"),
            "{scrubbed_pem}"
        );
        assert!(scrubbed_pem.contains("\nretry"), "{scrubbed_pem}");

        let headers = concat!(
            "Proxy-Authorization: Basic dXNlcjpwYXNz\n",
            "X-Goog-Api-Key: ",
            "AIzaSySecretKey123\n",
            "aws_access_key_id=AKIA",
            "IOSFODNN7EXAMPLE\n",
            "https://ghp_singleTokenSecret@github.com/org/repo ",
            "abfss://data@acct.dfs.core.windows.net/t.lance ",
            "abfss://user:pwSecret@acct.dfs.core.windows.net/t.lance ",
            r#"{"password": "has \"escaped\" quotes and spaces", "ok": "kept"}"#
        );
        let output = redact_text(headers);
        for leaked in [
            "dXNlcjpwYXNz",
            "AIzaSySecretKey123",
            concat!("AKIA", "IOSFODNN7EXAMPLE"),
            "ghp_singleTokenSecret",
            "pwSecret",
            "escaped",
            "quotes and spaces",
        ] {
            assert!(!output.contains(leaked), "{leaked} leaked: {output}");
        }
        assert!(
            output.contains("abfss://data@acct.dfs.core.windows.net/t.lance"),
            "{output}"
        );
        assert!(output.contains(r#""ok": "kept""#), "{output}");
        assert!(output.contains("@github.com/org/repo"), "{output}");
    }
}
