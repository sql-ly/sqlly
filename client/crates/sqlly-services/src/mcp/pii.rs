use crate::mcp::table_policy::matches_glob;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PiiMaskMode {
    #[default]
    Partial,
    Redact,
    Hash,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiiPolicy {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub mode: PiiMaskMode,
    #[serde(default)]
    pub sensitive_columns: Vec<String>,
    #[serde(default)]
    pub allow_columns: Vec<String>,
    #[serde(default = "default_true")]
    pub detect_value_patterns: bool,
}

impl Default for PiiPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: PiiMaskMode::Partial,
            sensitive_columns: Vec::new(),
            allow_columns: Vec::new(),
            detect_value_patterns: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MaskSummary {
    pub masked_columns: Vec<String>,
    pub masked_cells: usize,
}

const BUILTIN_SINGLE_TOKENS: &[&str] = &[
    "email",
    "ssn",
    "sin",
    "phone",
    "mobile",
    "cell",
    "tel",
    "telephone",
    "password",
    "passwd",
    "pwd",
    "secret",
    "token",
    "apikey",
    "cvv",
    "cvc",
    "iban",
    "dob",
    "ein",
    "passport",
];

const BUILTIN_MULTI_TOKENS: &[&[&str]] = &[
    &["e", "mail"],
    &["social", "security"],
    &["password", "hash"],
    &["access", "token"],
    &["refresh", "token"],
    &["api", "key"],
    &["private", "key"],
    &["credit", "card"],
    &["card", "number"],
    &["cc", "num"],
    &["routing", "number"],
    &["account", "number"],
    &["date", "of", "birth"],
    &["birth", "date"],
    &["tax", "id"],
    &["driver", "license"],
];

const BUILTIN_COMPACT_NAMES: &[&str] = &[
    "email",
    "socialsecurity",
    "passwordhash",
    "accesstoken",
    "refreshtoken",
    "apikey",
    "privatekey",
    "creditcard",
    "cardnumber",
    "ccnum",
    "routingnumber",
    "accountnumber",
    "dateofbirth",
    "birthdate",
    "taxid",
    "driverlicense",
];

fn split_identifier_tokens(name: &str) -> Vec<String> {
    let bare = name.rsplit('.').next().unwrap_or(name);
    let chars: Vec<char> = bare.chars().collect();
    let mut tokens = Vec::new();
    let mut current = String::new();

    for i in 0..chars.len() {
        let c = chars[i];
        if !c.is_alphanumeric() {
            if !current.is_empty() {
                tokens.push(current.to_ascii_lowercase());
                current.clear();
            }
            continue;
        }
        // Split on camelCase boundaries: `userEmail` -> `user`, `email`, `userIDName` -> `user`, `id`, `name`.
        if !current.is_empty() && c.is_uppercase() {
            let prev = chars[i - 1];
            let next_is_lower = chars.get(i + 1).is_some_and(|n| n.is_lowercase());
            if prev.is_lowercase() || prev.is_numeric() || (prev.is_uppercase() && next_is_lower) {
                tokens.push(current.to_ascii_lowercase());
                current.clear();
            }
        }
        current.push(c);
    }

    if !current.is_empty() {
        tokens.push(current.to_ascii_lowercase());
    }
    tokens
}

fn column_matches_pattern_list(column_name: &str, patterns: &[String]) -> bool {
    let bare = column_name.rsplit('.').next().unwrap_or(column_name);
    patterns.iter().any(|pattern| {
        let pattern = pattern.trim();
        !pattern.is_empty()
            && (matches_glob(pattern, column_name)
                || (!pattern.contains('.') && matches_glob(pattern, bare))
                || crate::masking::dax_column_parts(column_name).is_some_and(|(table, name)| {
                    matches_glob(pattern, &name)
                        || matches_glob(pattern, &format!("{table}.{name}"))
                }))
    })
}

fn is_allow_listed_column(column_name: &str, policy: &PiiPolicy) -> bool {
    column_matches_pattern_list(column_name, &policy.allow_columns)
}

/// The text the connection's masking rules put in place of a value
/// (`rules::MASKED`, which the browser build does not have).
const ALREADY_MASKED: &str = "[masked]";

/// Returns whether `column_name` is classified as sensitive under `policy`.
/// `allow_columns` is checked first, then `sensitive_columns`, then built-in
/// sensitive column name patterns.
pub fn is_sensitive_column(column_name: &str, policy: &PiiPolicy) -> bool {
    if is_allow_listed_column(column_name, policy) {
        return false;
    }
    if column_matches_pattern_list(column_name, &policy.sensitive_columns) {
        return true;
    }

    let tokens = split_identifier_tokens(column_name);
    if tokens.is_empty() {
        return false;
    }

    if tokens
        .iter()
        .any(|tok| BUILTIN_SINGLE_TOKENS.contains(&tok.as_str()))
    {
        return true;
    }

    for phrase in BUILTIN_MULTI_TOKENS {
        if tokens.len() >= phrase.len()
            && tokens
                .windows(phrase.len())
                .any(|w| w.iter().zip(*phrase).all(|(a, b)| a == b))
        {
            return true;
        }
    }

    let compact: String = tokens.iter().map(String::as_str).collect();
    BUILTIN_COMPACT_NAMES.contains(&compact.as_str())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SensitiveKind {
    Email,
    Ssn,
    CreditCard,
    Phone,
    Generic,
}

fn column_hint_kind(column_name: &str) -> SensitiveKind {
    let tokens = split_identifier_tokens(column_name);
    let compact: String = tokens.iter().map(String::as_str).collect();
    if tokens.iter().any(|t| t == "email") || compact.contains("email") {
        return SensitiveKind::Email;
    }
    if tokens.iter().any(|t| t == "ssn") || compact.contains("socialsecurity") {
        return SensitiveKind::Ssn;
    }
    if compact.contains("creditcard") || compact.contains("cardnumber") || compact.contains("ccnum")
    {
        return SensitiveKind::CreditCard;
    }
    if tokens.iter().any(|t| {
        matches!(
            t.as_str(),
            "phone" | "mobile" | "cell" | "tel" | "telephone"
        )
    }) {
        return SensitiveKind::Phone;
    }
    SensitiveKind::Generic
}

fn looks_like_email(value: &str) -> bool {
    let s = value.trim();
    if s.is_empty() || s.chars().any(char::is_whitespace) {
        return false;
    }
    let Some((local, domain)) = s.split_once('@') else {
        return false;
    };
    if local.is_empty() || domain.is_empty() || domain.contains('@') {
        return false;
    }
    if local.starts_with('.') || local.ends_with('.') {
        return false;
    }
    if !local
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '%' | '+' | '-'))
    {
        return false;
    }
    let Some((host, tld)) = domain.rsplit_once('.') else {
        return false;
    };
    if host.is_empty()
        || tld.len() < 2
        || !tld.chars().all(|c| c.is_ascii_alphabetic())
        || domain.starts_with('.')
        || domain.contains("..")
    {
        return false;
    }
    domain
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
}

fn looks_like_us_ssn(value: &str) -> bool {
    let b = value.trim().as_bytes();
    b.len() == 11
        && b[0..3].iter().all(u8::is_ascii_digit)
        && b[3] == b'-'
        && b[4..6].iter().all(u8::is_ascii_digit)
        && b[6] == b'-'
        && b[7..11].iter().all(u8::is_ascii_digit)
}

fn luhn_valid(digits: &[u8]) -> bool {
    let mut sum = 0u32;
    let mut double = false;
    for &d in digits.iter().rev() {
        let mut n = u32::from(d);
        if double {
            n *= 2;
            if n > 9 {
                n -= 9;
            }
        }
        sum += n;
        double = !double;
    }
    sum.is_multiple_of(10)
}

fn looks_like_credit_card(value: &str) -> bool {
    let s = value.trim();
    if s.is_empty() {
        return false;
    }
    if !s
        .chars()
        .all(|c| c.is_ascii_digit() || c == '-' || c == ' ')
    {
        return false;
    }
    let digits: Vec<u8> = s
        .bytes()
        .filter(u8::is_ascii_digit)
        .map(|b| b - b'0')
        .collect();
    if !(13..=19).contains(&digits.len()) {
        return false;
    }
    // Check 4 groups of 4 digits separated by '-' or ' ' (e.g. 4111-1111-1111-1111)
    let is_four_groups_of_four = {
        let sep = if s.contains('-') && !s.contains(' ') {
            Some('-')
        } else if s.contains(' ') && !s.contains('-') {
            Some(' ')
        } else {
            None
        };
        sep.is_some_and(|ch| {
            let parts: Vec<&str> = s.split(ch).collect();
            parts.len() == 4
                && parts
                    .iter()
                    .all(|p| p.len() == 4 && p.bytes().all(|b| b.is_ascii_digit()))
        })
    };
    is_four_groups_of_four || luhn_valid(&digits)
}

fn looks_like_jwt(value: &str) -> bool {
    let s = value.trim();
    if !s.starts_with("eyJ") {
        return false;
    }
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() == 3
        && parts.iter().all(|p| {
            !p.is_empty()
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'='))
        })
}

fn looks_like_token(value: &str) -> bool {
    let s = value.trim();
    if let Some(rest) = s
        .strip_prefix("Bearer ")
        .or_else(|| s.strip_prefix("bearer "))
    {
        let tok = rest.trim();
        return tok.len() >= 8 && !tok.chars().any(char::is_whitespace);
    }

    const PREFIXES: &[&str] = &[
        "sk-",
        "sk_live_",
        "sk_test_",
        "pk_live_",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
        "xoxb-",
        "xoxp-",
    ];
    if PREFIXES.iter().any(|p| s.starts_with(p))
        && s.len() >= 12
        && !s.chars().any(char::is_whitespace)
    {
        return true;
    }

    // AWS access key ID: AKIA + 16 uppercase alphanumeric chars
    s.len() == 20
        && s.starts_with("AKIA")
        && s.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

fn detect_value_kind(value: &str) -> Option<SensitiveKind> {
    if looks_like_email(value) {
        return Some(SensitiveKind::Email);
    }
    if looks_like_us_ssn(value) {
        return Some(SensitiveKind::Ssn);
    }
    if looks_like_jwt(value) || looks_like_token(value) {
        return Some(SensitiveKind::Generic);
    }
    if looks_like_credit_card(value) {
        return Some(SensitiveKind::CreditCard);
    }
    None
}

fn last_four_digits(value: &str) -> Option<String> {
    let digits: Vec<char> = value.chars().filter(char::is_ascii_digit).collect();
    if digits.len() >= 4 {
        Some(digits[digits.len() - 4..].iter().collect())
    } else {
        None
    }
}

fn sha256_short_mask(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    format!(
        "[SHA256:{:02x}{:02x}{:02x}{:02x}]",
        digest[0], digest[1], digest[2], digest[3]
    )
}

fn partial_mask(value: &str, kind: SensitiveKind) -> String {
    match kind {
        SensitiveKind::Email => {
            let trimmed = value.trim();
            if let Some((local, domain)) = trimmed.split_once('@')
                && let Some(first) = local.chars().next()
            {
                return format!("{first}***@{domain}");
            }
            "[MASKED]".to_string()
        }
        SensitiveKind::Ssn => match last_four_digits(value) {
            Some(last4) => format!("***-**-{last4}"),
            None => "[MASKED]".to_string(),
        },
        SensitiveKind::CreditCard => match last_four_digits(value) {
            Some(last4) => format!("****-****-****-{last4}"),
            None => "[MASKED]".to_string(),
        },
        SensitiveKind::Phone => match last_four_digits(value) {
            Some(last4) => format!("***-***-{last4}"),
            None => "[MASKED]".to_string(),
        },
        SensitiveKind::Generic => "[MASKED]".to_string(),
    }
}

/// Masks a single cell value according to `policy`.
/// Returns `(possibly_masked_value, was_masked)`.
/// Never masks `NULL` or empty strings.
pub fn mask_value(value: &str, column_name: Option<&str>, policy: &PiiPolicy) -> (String, bool) {
    if !policy.enabled || value.is_empty() || value == "NULL" {
        return (value.to_string(), false);
    }
    // Already hidden by the connection's own masking rules.
    if value == ALREADY_MASKED {
        return (value.to_string(), true);
    }

    if let Some(col) = column_name
        && is_allow_listed_column(col, policy)
    {
        return (value.to_string(), false);
    }

    let col_sensitive = column_name.is_some_and(|col| is_sensitive_column(col, policy));
    let detected = if policy.detect_value_patterns {
        detect_value_kind(value)
    } else {
        None
    };

    if !col_sensitive && detected.is_none() {
        return (value.to_string(), false);
    }

    let kind = detected.unwrap_or_else(|| {
        column_name
            .map(column_hint_kind)
            .unwrap_or(SensitiveKind::Generic)
    });

    let masked = match policy.mode {
        PiiMaskMode::Partial => partial_mask(value, kind),
        PiiMaskMode::Redact => "[REDACTED]".to_string(),
        PiiMaskMode::Hash => sha256_short_mask(value),
    };

    (masked, true)
}

/// Masks all sensitive cells in `rows` in place and returns a summary of what
/// was masked.
pub fn mask_rows(columns: &[String], rows: &mut [Vec<String>], policy: &PiiPolicy) -> MaskSummary {
    if !policy.enabled {
        return MaskSummary::default();
    }

    let mut col_masked = vec![false; columns.len()];
    let mut masked_cells = 0usize;

    for row in rows.iter_mut() {
        for (idx, cell) in row.iter_mut().enumerate() {
            let col_name = columns.get(idx).map(String::as_str);
            let (out, was_masked) = mask_value(cell, col_name, policy);
            if was_masked {
                *cell = out;
                masked_cells += 1;
                if let Some(flag) = col_masked.get_mut(idx) {
                    *flag = true;
                }
            }
        }
    }

    let mut masked_columns = Vec::new();
    for (name, masked) in columns.iter().zip(col_masked) {
        if masked {
            masked_columns.push(name.clone());
        }
    }

    MaskSummary {
        masked_columns,
        masked_cells,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_column_detection_avoids_false_positives() {
        let policy = PiiPolicy::default();
        assert!(is_sensitive_column("email", &policy));
        assert!(is_sensitive_column("user_email", &policy));
        assert!(is_sensitive_column("userEmail", &policy));
        assert!(is_sensitive_column("e_mail", &policy));
        assert!(is_sensitive_column("ssn", &policy));
        assert!(is_sensitive_column("social_security_number", &policy));
        assert!(is_sensitive_column("phone", &policy));
        assert!(is_sensitive_column("password_hash", &policy));
        assert!(is_sensitive_column("stripe_api_key", &policy));
        assert!(is_sensitive_column("credit_card", &policy));
        assert!(is_sensitive_column("date_of_birth", &policy));
        assert!(is_sensitive_column("driver_license_no", &policy));
        assert!(is_sensitive_column("iban", &policy));

        // Common words containing short tokens like `sin`, `tel`, `ein`, `dob`, `cell`.
        assert!(!is_sensitive_column("business_name", &policy));
        assert!(!is_sensitive_column("hotel_id", &policy));
        assert!(!is_sensitive_column("protein_grams", &policy));
        assert!(!is_sensitive_column("adobe_id", &policy));
        assert!(!is_sensitive_column("cancelled_at", &policy));
        assert!(!is_sensitive_column("single_item", &policy));
        assert!(!is_sensitive_column("created_at", &policy));
    }

    #[test]
    fn allow_columns_and_custom_sensitive_columns() {
        let policy = PiiPolicy {
            sensitive_columns: vec!["internal_note*".into()],
            allow_columns: vec!["public_email".into()],
            ..Default::default()
        };
        assert!(!is_sensitive_column("public_email", &policy));
        assert!(is_sensitive_column("internal_notes", &policy));
        let (val, masked) = mask_value("info@company.com", Some("public_email"), &policy);
        assert!(!masked);
        assert_eq!(val, "info@company.com");
    }

    #[test]
    fn partial_masking_formats() {
        let policy = PiiPolicy::default();
        assert_eq!(
            mask_value("alice@example.com", Some("email"), &policy),
            ("a***@example.com".into(), true)
        );
        assert_eq!(
            mask_value("123-45-6789", Some("ssn"), &policy),
            ("***-**-6789".into(), true)
        );
        assert_eq!(
            mask_value("4111-1111-1111-1234", Some("card_number"), &policy),
            ("****-****-****-1234".into(), true)
        );
        assert_eq!(
            mask_value("(555) 867-5309", Some("phone"), &policy),
            ("***-***-5309".into(), true)
        );
        assert_eq!(
            mask_value("hunter2", Some("password"), &policy),
            ("[MASKED]".into(), true)
        );
    }

    #[test]
    fn value_pattern_detection_masks_untagged_columns() {
        let policy = PiiPolicy::default();
        assert_eq!(
            mask_value("bob@acme.org", Some("notes"), &policy),
            ("b***@acme.org".into(), true)
        );
        assert_eq!(
            mask_value("123-45-6789", Some("misc"), &policy),
            ("***-**-6789".into(), true)
        );
        assert_eq!(
            mask_value(
                "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.abc123",
                Some("raw"),
                &policy
            ),
            ("[MASKED]".into(), true)
        );
        assert_eq!(
            mask_value("sk-1234567890abcdef", Some("raw"), &policy),
            ("[MASKED]".into(), true)
        );
        assert_eq!(
            mask_value("ghp_1234567890abcdef", Some("raw"), &policy),
            ("[MASKED]".into(), true)
        );
        assert_eq!(
            mask_value("Bearer my-secret-token-value", Some("header"), &policy),
            ("[MASKED]".into(), true)
        );
        assert_eq!(
            mask_value("4532015112830366", Some("raw"), &policy),
            ("****-****-****-0366".into(), true)
        );
    }

    #[test]
    fn redact_and_hash_modes_and_null_preservation() {
        let redact = PiiPolicy {
            mode: PiiMaskMode::Redact,
            ..Default::default()
        };
        assert_eq!(
            mask_value("alice@example.com", Some("email"), &redact),
            ("[REDACTED]".into(), true)
        );
        assert_eq!(
            mask_value("NULL", Some("email"), &redact),
            ("NULL".into(), false)
        );
        assert_eq!(mask_value("", Some("email"), &redact), ("".into(), false));

        let hash = PiiPolicy {
            mode: PiiMaskMode::Hash,
            ..Default::default()
        };
        let (h1, m1) = mask_value("alice@example.com", Some("email"), &hash);
        let (h2, m2) = mask_value("alice@example.com", Some("email"), &hash);
        assert!(m1 && m2);
        assert_eq!(h1, h2);
        assert!(h1.starts_with("[SHA256:") && h1.ends_with(']') && h1.len() == 17);
    }

    #[test]
    fn mask_rows_updates_in_place_and_summarizes() {
        let policy = PiiPolicy::default();
        let cols = vec!["id".into(), "email".into(), "note".into()];
        let mut rows = vec![
            vec!["1".into(), "alice@example.com".into(), "hello".into()],
            vec!["2".into(), "NULL".into(), "123-45-6789".into()],
        ];
        let summary = mask_rows(&cols, &mut rows, &policy);
        assert_eq!(summary.masked_cells, 2);
        assert_eq!(summary.masked_columns, vec!["email", "note"]);
        assert_eq!(rows[0][1], "a***@example.com");
        assert_eq!(rows[1][1], "NULL");
        assert_eq!(rows[1][2], "***-**-6789");
    }
}
