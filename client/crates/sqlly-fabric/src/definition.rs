//! Item definitions: parse, decode (base64), classify and validate part
//! paths. Bytes are preserved exactly; nothing is written here.

use crate::rest::ApiError;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawPart {
    pub path: String,
    pub payload: String,
    /// `InlineBase64` in every documented response; anything else is kept
    /// and reported as unsupported encoding.
    pub payload_type: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawDefinition {
    pub format: Option<String>,
    pub parts: Vec<RawPart>,
}

/// Parses `{definition:{format?,parts:[{path,payload,payloadType}]}}`.
pub fn parse_definition_response(body: &str) -> Result<RawDefinition, ApiError> {
    let invalid = |m: &str| ApiError::InvalidResponse(m.to_string());
    let root: serde_json::Value = serde_json::from_str(body)
        .map_err(|e| ApiError::InvalidResponse(format!("definition body is not JSON: {e}")))?;
    let def = root
        .get("definition")
        .filter(|d| d.is_object())
        .ok_or_else(|| invalid("response has no `definition` object"))?;
    let parts = match def.get("parts") {
        None | Some(serde_json::Value::Null) => Vec::new(),
        Some(serde_json::Value::Array(parts)) => parts
            .iter()
            .map(|p| {
                let field = |k: &str| p.get(k).and_then(|v| v.as_str()).map(str::to_string);
                Ok(RawPart {
                    path: field("path").ok_or_else(|| invalid("definition part has no `path`"))?,
                    payload: field("payload")
                        .ok_or_else(|| invalid("definition part has no `payload`"))?,
                    payload_type: field("payloadType").unwrap_or_default(),
                })
            })
            .collect::<Result<_, ApiError>>()?,
        Some(_) => return Err(invalid("definition `parts` is not an array")),
    };
    Ok(RawDefinition {
        format: def
            .get("format")
            .and_then(|f| f.as_str())
            .filter(|f| !f.is_empty())
            .map(str::to_string),
        parts,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PartKind {
    Json,
    Notebook,
    Sql,
    Kql,
    Python,
    Tmdl,
    PowerQuery,
    Yaml,
    Text,
    Binary,
}

/// By extension first (`.ipynb`→Notebook, `.json`/`.pbir`/`.platform`→Json,
/// `.sql`, `.kql`/`.csl`, `.py`, `.tmdl`, `.pq`/`.m`→PowerQuery,
/// `.yml`/`.yaml`, `.md`/`.txt`→Text); unknown extensions are Text when the
/// bytes are valid UTF-8 without NULs, else Binary.
pub fn part_kind(path: &str, bytes: &[u8]) -> PartKind {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("ipynb") => PartKind::Notebook,
        Some("json" | "pbir" | "platform") => PartKind::Json,
        Some("sql") => PartKind::Sql,
        Some("kql" | "csl") => PartKind::Kql,
        Some("py") => PartKind::Python,
        Some("tmdl") => PartKind::Tmdl,
        Some("pq" | "m") => PartKind::PowerQuery,
        Some("yml" | "yaml") => PartKind::Yaml,
        Some("md" | "txt") => PartKind::Text,
        _ if !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok() => PartKind::Text,
        _ => PartKind::Binary,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PathProblem {
    Empty,
    Absolute,
    /// A `..` segment, or a segment that is `.`.
    Traversal,
    /// Control chars, `\0`, `:` (drive / ADS), `<>"|?*`.
    InvalidCharacter(char),
    /// Windows reserved device names (CON, NUL, COM1, …) in any segment.
    ReservedName(String),
    TooLong,
}

/// Normalizes `\` to `/`, rejects anything that could escape an export root
/// or is unsafe on Windows/macOS/Linux. Returns the cleaned relative path.
/// Max 260 chars total.
pub fn validate_part_path(path: &str) -> Result<String, PathProblem> {
    let path = path.replace('\\', "/");
    if path.is_empty() {
        return Err(PathProblem::Empty);
    }
    if path.chars().count() > MAX_PATH_CHARS {
        return Err(PathProblem::TooLong);
    }
    let bytes = path.as_bytes();
    if path.starts_with('/')
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
    {
        return Err(PathProblem::Absolute);
    }
    if let Some(c) = path
        .chars()
        .find(|&c| c.is_control() || matches!(c, ':' | '<' | '>' | '"' | '|' | '?' | '*'))
    {
        return Err(PathProblem::InvalidCharacter(c));
    }
    let mut segments = Vec::new();
    for seg in path.split('/').filter(|s| !s.is_empty()) {
        if seg == "." || seg == ".." {
            return Err(PathProblem::Traversal);
        }
        // Windows silently strips trailing dots and spaces, which would let
        // two parts collide or a segment turn into `..`.
        if let Some(c) = seg.chars().last().filter(|&c| c == '.' || c == ' ') {
            return Err(PathProblem::InvalidCharacter(c));
        }
        if is_reserved_name(seg) {
            return Err(PathProblem::ReservedName(seg.to_string()));
        }
        segments.push(seg);
    }
    if segments.is_empty() {
        return Err(PathProblem::Empty);
    }
    Ok(segments.join("/"))
}

const MAX_PATH_CHARS: usize = 260;

fn is_reserved_name(segment: &str) -> bool {
    let stem = segment
        .split('.')
        .next()
        .unwrap_or(segment)
        .trim_end()
        .to_ascii_uppercase();
    match stem.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" => true,
        _ => {
            let digit = |rest: &str| {
                matches!(
                    rest,
                    "1" | "2"
                        | "3"
                        | "4"
                        | "5"
                        | "6"
                        | "7"
                        | "8"
                        | "9"
                        | "\u{b9}"
                        | "\u{b2}"
                        | "\u{b3}"
                )
            };
            stem.strip_prefix("COM").is_some_and(digit)
                || stem.strip_prefix("LPT").is_some_and(digit)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedPart {
    /// Validated relative path.
    pub path: String,
    pub kind: PartKind,
    pub bytes: Vec<u8>,
    /// Lowercase hex SHA-256 of `bytes`.
    pub sha256: String,
    /// UTF-8 text when `kind != Binary`.
    pub text: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PartProblem {
    Path(PathProblem),
    BadBase64,
    UnsupportedEncoding(String),
    TooLarge { bytes: usize, limit: usize },
    DuplicatePath,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RejectedPart {
    /// The path as the service sent it (display only, never used on disk).
    pub raw_path: String,
    pub problem: PartProblem,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DecodedDefinition {
    pub format: Option<String>,
    pub parts: Vec<DecodedPart>,
    pub rejected: Vec<RejectedPart>,
}

impl DecodedDefinition {
    pub fn total_bytes(&self) -> usize {
        self.parts.iter().map(|p| p.bytes.len()).sum()
    }
}

/// Decodes every part; bad parts go to `rejected` with the reason, the rest
/// stay in service order. A second part whose validated path equals an
/// earlier one (case-insensitively) is rejected as `DuplicatePath`.
pub fn decode_definition(raw: &RawDefinition, max_part_bytes: usize) -> DecodedDefinition {
    use base64::Engine as _;
    use sha2::Digest as _;

    let mut out = DecodedDefinition {
        format: raw.format.clone(),
        ..Default::default()
    };
    let mut seen = std::collections::HashSet::new();
    for part in &raw.parts {
        let decoded = (|| {
            let path = validate_part_path(&part.path).map_err(PartProblem::Path)?;
            if !part.payload_type.eq_ignore_ascii_case("InlineBase64") {
                return Err(PartProblem::UnsupportedEncoding(part.payload_type.clone()));
            }
            // Reject before allocating when the payload clearly decodes too large.
            let padding = part
                .payload
                .trim_end()
                .bytes()
                .rev()
                .take_while(|&b| b == b'=')
                .count();
            let estimate = (part.payload.len() / 4 * 3).saturating_sub(padding);
            if estimate > max_part_bytes.saturating_add(3) {
                return Err(PartProblem::TooLarge {
                    bytes: estimate,
                    limit: max_part_bytes,
                });
            }
            let compact: String = part
                .payload
                .chars()
                .filter(|c| !c.is_ascii_whitespace())
                .collect();
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(compact)
                .map_err(|_| PartProblem::BadBase64)?;
            if bytes.len() > max_part_bytes {
                return Err(PartProblem::TooLarge {
                    bytes: bytes.len(),
                    limit: max_part_bytes,
                });
            }
            if seen.contains(&path.to_lowercase()) {
                return Err(PartProblem::DuplicatePath);
            }
            let mut kind = part_kind(&path, &bytes);
            let text = if kind == PartKind::Binary {
                None
            } else {
                match String::from_utf8(bytes.clone()) {
                    Ok(t) => Some(t),
                    Err(_) => {
                        kind = PartKind::Binary;
                        None
                    }
                }
            };
            let sha256 = sha2::Sha256::digest(&bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            Ok(DecodedPart {
                path,
                kind,
                bytes,
                sha256,
                text,
            })
        })();
        match decoded {
            Ok(p) => {
                seen.insert(p.path.to_lowercase());
                out.parts.push(p);
            }
            Err(problem) => out.rejected.push(RejectedPart {
                raw_path: part.path.clone(),
                problem,
            }),
        }
    }
    out
}

/// Semantic-diff form of a JSON document: object keys sorted recursively,
/// array order preserved, 2-space pretty print, trailing newline. `None` if
/// `text` is not JSON. Used only for comparison, never for export.
pub fn normalize_json_for_diff(text: &str) -> Option<String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let mut out = serde_json::to_string_pretty(&sort_keys(value)).ok()?;
    out.push('\n');
    Some(out)
}

/// Rebuilds objects in sorted key order; correct whether or not serde_json's
/// `preserve_order` feature is unified into the build.
fn sort_keys(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut entries: Vec<_> = map.into_iter().collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            serde_json::Value::Object(
                entries
                    .into_iter()
                    .map(|(k, v)| (k, sort_keys(v)))
                    .collect(),
            )
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(sort_keys).collect())
        }
        other => other,
    }
}

/// Text used to compare a part across snapshots: normalized JSON for
/// Json/Notebook parts, CRLF→LF text otherwise, `None` for Binary.
pub fn comparable_text(part: &DecodedPart) -> Option<String> {
    if part.kind == PartKind::Binary {
        return None;
    }
    let text = part.text.as_deref()?;
    if matches!(part.kind, PartKind::Json | PartKind::Notebook)
        && let Some(json) = normalize_json_for_diff(text)
    {
        return Some(json);
    }
    Some(text.replace("\r\n", "\n"))
}

/// Joins each validated part path onto `root`. Every returned path is
/// guaranteed to be inside `root` (component-wise check).
/// The `usize` is the part's index in `def.parts`. A part whose path fails
/// revalidation or the containment check is left out.
pub fn export_paths(
    def: &DecodedDefinition,
    root: &std::path::Path,
) -> Vec<(std::path::PathBuf, usize)> {
    use std::path::Component;
    def.parts
        .iter()
        .enumerate()
        .filter_map(|(i, part)| {
            let rel = validate_part_path(&part.path).ok()?;
            let mut full = root.to_path_buf();
            for seg in rel.split('/') {
                full.push(seg);
            }
            let inside = full.strip_prefix(root).ok()?;
            let all_normal = inside
                .components()
                .all(|c| matches!(c, Component::Normal(_)));
            (all_normal && inside.components().count() == rel.split('/').count())
                .then_some((full, i))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    fn part(path: &str, bytes: &[u8]) -> RawPart {
        RawPart {
            path: path.into(),
            payload: b64(bytes),
            payload_type: "InlineBase64".into(),
        }
    }

    fn raw(parts: Vec<RawPart>) -> RawDefinition {
        RawDefinition {
            format: Some("ipynb".into()),
            parts,
        }
    }

    fn decoded(path: &str, bytes: &[u8]) -> DecodedPart {
        let def = decode_definition(&raw(vec![part(path, bytes)]), 1 << 20);
        assert!(def.rejected.is_empty(), "{:?}", def.rejected);
        def.parts.into_iter().next().unwrap()
    }

    #[test]
    fn parses_definition_response() {
        let body = r#"{"definition":{"format":"ipynb","parts":[
            {"path":"notebook-content.ipynb","payload":"e30=","payloadType":"InlineBase64"},
            {"path":".platform","payload":"e30="}]}}"#;
        let def = parse_definition_response(body).unwrap();
        assert_eq!(def.format.as_deref(), Some("ipynb"));
        assert_eq!(def.parts.len(), 2);
        assert_eq!(def.parts[0].payload_type, "InlineBase64");
        assert_eq!(def.parts[1].payload_type, "");
        assert_eq!(
            parse_definition_response(r#"{"definition":{}}"#)
                .unwrap()
                .parts,
            vec![]
        );
        for bad in [
            "x",
            "{}",
            r#"{"definition":{"parts":{}}}"#,
            r#"{"definition":{"parts":[{"path":"a"}]}}"#,
        ] {
            assert!(
                matches!(
                    parse_definition_response(bad),
                    Err(ApiError::InvalidResponse(_))
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn classifies_part_kinds() {
        let cases = [
            ("notebook-content.ipynb", PartKind::Notebook),
            ("a/b.JSON", PartKind::Json),
            ("definition.pbir", PartKind::Json),
            (".platform", PartKind::Json),
            ("q.sql", PartKind::Sql),
            ("q.kql", PartKind::Kql),
            ("q.csl", PartKind::Kql),
            ("main.py", PartKind::Python),
            ("model.tmdl", PartKind::Tmdl),
            ("mashup.pq", PartKind::PowerQuery),
            ("Section1.m", PartKind::PowerQuery),
            ("env.yml", PartKind::Yaml),
            ("env.yaml", PartKind::Yaml),
            ("README.md", PartKind::Text),
            ("notes.txt", PartKind::Text),
        ];
        for (path, kind) in cases {
            assert_eq!(part_kind(path, b"\0\xff"), kind, "{path}");
        }
        assert_eq!(part_kind("blob.bin", b"plain text"), PartKind::Text);
        assert_eq!(part_kind("blob.bin", b"a\0b"), PartKind::Binary);
        assert_eq!(part_kind("Makefile", b"\xff\xfe"), PartKind::Binary);
    }

    #[test]
    fn accepts_and_cleans_safe_paths() {
        assert_eq!(validate_part_path("a/b.json").unwrap(), "a/b.json");
        assert_eq!(
            validate_part_path("dir\\sub\\x.sql").unwrap(),
            "dir/sub/x.sql"
        );
        assert_eq!(validate_part_path("a//b/").unwrap(), "a/b");
        assert_eq!(validate_part_path(".platform").unwrap(), ".platform");
        assert_eq!(validate_part_path("console.json").unwrap(), "console.json");
        assert_eq!(validate_part_path("COM10.txt").unwrap(), "COM10.txt");
    }

    #[test]
    fn rejects_malicious_paths() {
        use PathProblem::*;
        let cases: Vec<(&str, PathProblem)> = vec![
            ("", Empty),
            ("///", Absolute),
            ("../x", Traversal),
            ("a/../../b", Traversal),
            ("./a", Traversal),
            ("..\\x", Traversal),
            ("/etc/passwd", Absolute),
            ("\\\\server\\share\\x", Absolute),
            ("C:\\x", Absolute),
            ("c:x", Absolute),
            ("a:b", Absolute),
            ("ab:c", InvalidCharacter(':')),
            ("a/file.json:stream", InvalidCharacter(':')),
            ("a\0b", InvalidCharacter('\0')),
            ("a\nb", InvalidCharacter('\n')),
            ("what?.json", InvalidCharacter('?')),
            ("a<b", InvalidCharacter('<')),
            ("a/b.", InvalidCharacter('.')),
            ("a /b", InvalidCharacter(' ')),
            ("...", InvalidCharacter('.')),
            ("CON.json", ReservedName("CON.json".into())),
            ("dir/nul", ReservedName("nul".into())),
            ("Com1.txt", ReservedName("Com1.txt".into())),
            ("lpt9/x", ReservedName("lpt9".into())),
        ];
        for (path, problem) in cases {
            assert_eq!(validate_part_path(path), Err(problem), "{path:?}");
        }
        assert_eq!(validate_part_path(&"a".repeat(261)), Err(TooLong));
        assert!(validate_part_path(&"a".repeat(260)).is_ok());
    }

    #[test]
    fn decodes_text_and_binary_parts() {
        let bin = [0u8, 159, 146, 150, 255];
        let def = decode_definition(
            &raw(vec![
                part("content.json", br#"{"b":1}"#),
                part("image.png", &bin),
            ]),
            1024,
        );
        assert!(def.rejected.is_empty());
        assert_eq!(def.format.as_deref(), Some("ipynb"));
        assert_eq!(def.parts[0].kind, PartKind::Json);
        assert_eq!(def.parts[0].text.as_deref(), Some(r#"{"b":1}"#));
        assert_eq!(def.parts[1].kind, PartKind::Binary);
        assert_eq!(def.parts[1].bytes, bin);
        assert_eq!(def.parts[1].text, None);
        assert_eq!(def.total_bytes(), 7 + bin.len());
        let empty = decoded("empty.txt", b"");
        assert_eq!(
            empty.sha256,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn invalid_utf8_with_text_extension_becomes_binary() {
        let p = decoded("data.json", b"\xff\xfe{}");
        assert_eq!(p.kind, PartKind::Binary);
        assert_eq!(p.text, None);
    }

    #[test]
    fn rejects_bad_parts_and_keeps_the_rest_in_order() {
        let mut bad_b64 = part("bad.txt", b"x");
        bad_b64.payload = "!!!not base64".into();
        let mut odd_encoding = part("enc.txt", b"x");
        odd_encoding.payload_type = "Gzip".into();
        let def = decode_definition(
            &raw(vec![
                part("first.txt", b"1"),
                bad_b64,
                odd_encoding,
                part("big.txt", &[b'a'; 64]),
                part("../escape.txt", b"x"),
                part("Second.txt", b"2"),
                part("FIRST.TXT", b"dup"),
                part("dir\\first.txt", b"3"),
            ]),
            16,
        );
        let kept: Vec<_> = def.parts.iter().map(|p| p.path.as_str()).collect();
        assert_eq!(kept, ["first.txt", "Second.txt", "dir/first.txt"]);
        let rejected: Vec<_> = def
            .rejected
            .iter()
            .map(|r| (r.raw_path.as_str(), r.problem.clone()))
            .collect();
        assert_eq!(
            rejected,
            [
                ("bad.txt", PartProblem::BadBase64),
                ("enc.txt", PartProblem::UnsupportedEncoding("Gzip".into())),
                (
                    "big.txt",
                    PartProblem::TooLarge {
                        bytes: 64,
                        limit: 16
                    }
                ),
                ("../escape.txt", PartProblem::Path(PathProblem::Traversal)),
                ("FIRST.TXT", PartProblem::DuplicatePath),
            ]
        );
    }

    #[test]
    fn oversized_payload_is_rejected_before_decoding() {
        let def = decode_definition(&raw(vec![part("big.bin", &vec![7u8; 3000])]), 100);
        assert!(def.parts.is_empty());
        assert!(matches!(
            def.rejected[0].problem,
            PartProblem::TooLarge { bytes, limit: 100 } if bytes >= 3000
        ));
    }

    #[test]
    fn tolerates_wrapped_base64() {
        let mut p = part("a.txt", b"hello world, wrapped");
        p.payload.insert_str(8, "\r\n");
        let def = decode_definition(&raw(vec![p]), 1024);
        assert_eq!(def.parts[0].text.as_deref(), Some("hello world, wrapped"));
    }

    #[test]
    fn normalizes_json_keys_but_not_arrays() {
        let out = normalize_json_for_diff(r#"{"b":[3,1,{"z":1,"a":2}],"a":{"y":true,"x":null}}"#)
            .unwrap();
        let expected = "{\n  \"a\": {\n    \"x\": null,\n    \"y\": true\n  },\n  \"b\": [\n    3,\n    1,\n    {\n      \"a\": 2,\n      \"z\": 1\n    }\n  ]\n}\n";
        assert_eq!(out.replace("\r\n", "\n"), expected);
        assert_eq!(
            normalize_json_for_diff("\u{feff}{\"k\": 1}").as_deref(),
            Some("{\n  \"k\": 1\n}\n")
        );
        assert_eq!(normalize_json_for_diff("{not json"), None);
        assert_eq!(
            normalize_json_for_diff("{\"b\":1,\"a\":2}"),
            normalize_json_for_diff("{\"a\":2,\r\n\"b\":1}")
        );
    }

    #[test]
    fn comparable_text_by_kind() {
        let json = decoded("x.json", b"{\"b\":1,\r\n\"a\":2}");
        assert_eq!(
            comparable_text(&json).as_deref(),
            Some("{\n  \"a\": 2,\n  \"b\": 1\n}\n")
        );
        let broken_json = decoded("y.json", b"{oops\r\n");
        assert_eq!(comparable_text(&broken_json).as_deref(), Some("{oops\n"));
        let sql = decoded("q.sql", b"select 1\r\nfrom t\r\n");
        assert_eq!(comparable_text(&sql).as_deref(), Some("select 1\nfrom t\n"));
        let lone_cr = decoded("q.kql", b"a\rb");
        assert_eq!(comparable_text(&lone_cr).as_deref(), Some("a\rb"));
        let bin = decoded("x.bin", b"\0\x01");
        assert_eq!(comparable_text(&bin), None);
    }

    #[test]
    fn export_paths_stay_inside_root() {
        let root = std::env::temp_dir().join("sqlly-fabric-export-test");
        let mut def = decode_definition(
            &raw(vec![
                part("a/b.json", b"{}"),
                part(".platform", b"{}"),
                part("../x", b"x"),
            ]),
            1024,
        );
        assert_eq!(def.parts.len(), 2);
        // A part smuggled in after decoding is still kept out.
        let mut evil = def.parts[0].clone();
        evil.path = "../../evil.txt".into();
        def.parts.push(evil);
        let paths = export_paths(&def, &root);
        assert_eq!(paths.len(), 2);
        assert_eq!(paths[0], (root.join("a").join("b.json"), 0));
        assert_eq!(paths[1], (root.join(".platform"), 1));
        for (p, _) in &paths {
            assert!(p.starts_with(&root));
        }
    }
}
