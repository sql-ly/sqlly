//! Enterprise Oracle connection options and `tnsnames.ora` discovery & parser.
//!
//! Secret-free: no passwords, wallet passphrases, or key material live here.
//! `tnsnames.ora` files are read-only network naming files located via
//! `TNS_ADMIN`, `ORACLE_HOME/network/admin`, `/etc/oracle`, or a custom path.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Administrative / privileged Oracle session role.
///
/// Mirrors the ODPI-C / OCI session privilege modes supported by Oracle
/// Database 12c–23ai/26ai (`SYSDBA`, `SYSOPER`, `SYSBACKUP`, `SYSDG`, `SYSKM`,
/// `SYSRAC`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OracleSessionRole {
    #[default]
    Normal,
    Sysdba,
    Sysoper,
    Sysbackup,
    Sysdg,
    Syskm,
    Sysrac,
}

impl OracleSessionRole {
    pub const ALL: &'static [Self] = &[
        Self::Normal,
        Self::Sysdba,
        Self::Sysoper,
        Self::Sysbackup,
        Self::Sysdg,
        Self::Syskm,
        Self::Sysrac,
    ];

    /// Display label in connection forms and status summaries.
    pub fn label(self) -> &'static str {
        match self {
            Self::Normal => "Normal",
            Self::Sysdba => "SYSDBA",
            Self::Sysoper => "SYSOPER",
            Self::Sysbackup => "SYSBACKUP",
            Self::Sysdg => "SYSDG",
            Self::Syskm => "SYSKM",
            Self::Sysrac => "SYSRAC",
        }
    }

    /// Parse a role keyword (case-insensitive, with or without leading `AS `).
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let lower = trimmed.to_ascii_lowercase();
        let word = lower.strip_prefix("as ").unwrap_or(&lower).trim();
        match word {
            "" | "normal" | "default" => Some(Self::Normal),
            "sysdba" => Some(Self::Sysdba),
            "sysoper" => Some(Self::Sysoper),
            "sysbackup" => Some(Self::Sysbackup),
            "sysdg" => Some(Self::Sysdg),
            "syskm" => Some(Self::Syskm),
            "sysrac" => Some(Self::Sysrac),
            _ => None,
        }
    }
}

/// Enterprise Oracle Database connection options stored on a
/// [`crate::ConnectionProfile`]. Completely secret-free.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct OracleConnectionOptions {
    /// Administrative session privilege (`Normal`, `SYSDBA`, `SYSOPER`,
    /// `SYSBACKUP`, `SYSDG`, `SYSKM`, `SYSRAC`).
    #[serde(default)]
    pub session_role: OracleSessionRole,
    /// Optional proxy target user (connects as `app_user[proxy_user]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_user: Option<String>,
    /// Optional Oracle Edition-Based Redefinition edition name (`ORA_EDITION`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edition: Option<String>,
    /// Optional override for `TNS_ADMIN` (directory holding `tnsnames.ora`,
    /// `sqlnet.ora`, and optionally `cwallet.sso` / `ewallet.p12`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tns_admin: Option<String>,
    /// Optional Oracle Wallet directory for TCPS / mTLS / Autonomous Database.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wallet_dir: Option<String>,
    /// Use `PROTOCOL=TCPS` when building a connect descriptor from host/port.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub use_tcps: bool,
    /// Verify server DN against host name when using TCPS (`SSL_SERVER_DN_MATCH=yes`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ssl_server_dn_match: bool,
    /// Authenticate externally via OS, Kerberos, or Oracle Wallet (`/`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub external_auth: bool,
    /// Optional `V$SESSION.CLIENT_IDENTIFIER` tag for enterprise auditing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_identifier: Option<String>,
    /// Optional `V$SESSION.MODULE` tag (defaults to `application_name` when unset).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module: Option<String>,
    /// Optional `V$SESSION.ACTION` tag for end-to-end tracing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
}

impl OracleConnectionOptions {
    /// Whether all fields hold their default values (so the struct can be
    /// omitted when serializing a plain Oracle profile).
    pub fn is_default(&self) -> bool {
        self.session_role == OracleSessionRole::Normal
            && is_blank(&self.proxy_user)
            && is_blank(&self.edition)
            && is_blank(&self.tns_admin)
            && is_blank(&self.wallet_dir)
            && !self.use_tcps
            && !self.ssl_server_dn_match
            && !self.external_auth
            && is_blank(&self.client_identifier)
            && is_blank(&self.module)
            && is_blank(&self.action)
    }

    /// Normalize blank strings to `None` and return `None` when completely
    /// default.
    pub fn normalized(mut self) -> Option<Self> {
        self.proxy_user = trim_opt(self.proxy_user);
        self.edition = trim_opt(self.edition);
        self.tns_admin = trim_opt(self.tns_admin);
        self.wallet_dir = trim_opt(self.wallet_dir);
        self.client_identifier = trim_opt(self.client_identifier);
        self.module = trim_opt(self.module);
        self.action = trim_opt(self.action);
        (!self.is_default()).then_some(self)
    }
}

/// Longest `CLIENT_IDENTIFIER`, `MODULE` and `ACTION` the server keeps.
const CLIENT_IDENTIFIER_BYTES: usize = 64;
const MODULE_BYTES: usize = 48;
const ACTION_BYTES: usize = 32;

/// `text` cut to at most `max` bytes on a character boundary.
fn cut(text: &str, max: usize) -> String {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

fn tag(value: &Option<String>, max: usize) -> Option<String> {
    trim_opt(value.clone()).map(|text| cut(&text, max))
}

impl OracleConnectionOptions {
    /// The `V$SESSION.CLIENT_IDENTIFIER` to set, within the server's limit.
    pub fn session_client_identifier(&self) -> Option<String> {
        tag(&self.client_identifier, CLIENT_IDENTIFIER_BYTES)
    }

    /// The `V$SESSION.MODULE` to set, within the server's limit.
    pub fn session_module(&self) -> Option<String> {
        tag(&self.module, MODULE_BYTES)
    }

    /// The `V$SESSION.ACTION` to set, within the server's limit.
    pub fn session_action(&self) -> Option<String> {
        tag(&self.action, ACTION_BYTES)
    }

    /// Take the options a connection URL's query carries. Returns them (or
    /// `None` when the URL named none) with the pairs that are not Oracle
    /// options. Besides SQLly's own names it reads the spellings JDBC, Easy
    /// Connect Plus and python-oracledb use.
    ///
    /// Asking for TCPS turns the server name check on unless the URL turns it
    /// off. A value that cannot be read is left among the returned pairs, so
    /// the caller reports it as ignored.
    pub fn from_url_params(
        params: Vec<(String, String)>,
        tcps: bool,
    ) -> (Option<Self>, Vec<(String, String)>) {
        let mut options = Self {
            use_tcps: tcps,
            ..Self::default()
        };
        let mut dn_match = None;
        let mut rest = Vec::new();
        for (key, value) in params {
            let text = value.trim();
            let set = |slot: &mut Option<String>| {
                *slot = (!text.is_empty()).then(|| text.to_string());
                true
            };
            let taken = match key.trim().to_ascii_lowercase().as_str() {
                "role" | "session_role" | "internal_logon" | "mode" => {
                    match OracleSessionRole::parse(text) {
                        Some(role) => {
                            options.session_role = role;
                            true
                        }
                        None => false,
                    }
                }
                "proxy_user" | "proxyuser" => set(&mut options.proxy_user),
                "edition" | "oracle.jdbc.editionname" => set(&mut options.edition),
                "tns_admin" | "oracle.net.tns_admin" | "config_dir" => set(&mut options.tns_admin),
                "wallet"
                | "wallet_dir"
                | "wallet_location"
                | "my_wallet_directory"
                | "oracle.net.wallet_location" => match wallet_directory(text) {
                    Some(dir) => {
                        options.wallet_dir = Some(dir);
                        true
                    }
                    None => false,
                },
                "tcps" | "use_tcps" => match parse_switch(text) {
                    Some(on) => {
                        options.use_tcps = on;
                        true
                    }
                    None => false,
                },
                "protocol" => match text.to_ascii_lowercase().as_str() {
                    "tcps" => {
                        options.use_tcps = true;
                        true
                    }
                    "tcp" => {
                        options.use_tcps = false;
                        true
                    }
                    _ => false,
                },
                "ssl_server_dn_match" | "oracle.net.ssl_server_dn_match" => {
                    dn_match = parse_switch(text).or(dn_match);
                    parse_switch(text).is_some()
                }
                "external_auth" | "externalauth" => match parse_switch(text) {
                    Some(on) => {
                        options.external_auth = on;
                        true
                    }
                    None => false,
                },
                "client_identifier" | "client_id" => set(&mut options.client_identifier),
                "module" => set(&mut options.module),
                "action" => set(&mut options.action),
                _ => false,
            };
            if !taken {
                rest.push((key, value));
            }
        }
        options.ssl_server_dn_match = dn_match.unwrap_or(options.use_tcps);
        (options.normalized(), rest)
    }
}

fn parse_switch(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Some(true),
        "false" | "no" | "off" | "0" => Some(false),
        _ => None,
    }
}

/// The directory a wallet setting names: a plain path, a `file:` URL, or
/// JDBC's `(SOURCE=(METHOD=FILE)(METHOD_DATA=(DIRECTORY=...)))`.
fn wallet_directory(value: &str) -> Option<String> {
    let dir = if value.starts_with('(') {
        find_scalar_value(value, "DIRECTORY")?
    } else {
        value.strip_prefix("file:").unwrap_or(value).to_string()
    };
    let dir = dir.trim();
    (!dir.is_empty()).then(|| dir.to_string())
}

fn is_blank(opt: &Option<String>) -> bool {
    opt.as_deref().is_none_or(|s| s.trim().is_empty())
}

fn trim_opt(opt: Option<String>) -> Option<String> {
    opt.and_then(|s| {
        let t = s.trim();
        (!t.is_empty()).then(|| t.to_string())
    })
}

/// One network address inside a `tnsnames.ora` `(ADDRESS=...)` block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TnsAddress {
    pub protocol: String,
    pub host: String,
    pub port: Option<u16>,
}

/// A parsed `tnsnames.ora` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TnsEntry {
    /// Primary alias name (or each alias when comma-separated).
    pub alias: String,
    /// Network addresses listed in `ADDRESS_LIST` / `ADDRESS` (RAC has >1).
    pub addresses: Vec<TnsAddress>,
    /// `CONNECT_DATA.SERVICE_NAME` when present.
    pub service_name: Option<String>,
    /// `CONNECT_DATA.SID` when present.
    pub sid: Option<String>,
    /// `CONNECT_DATA.INSTANCE_NAME` when present.
    pub instance_name: Option<String>,
    /// `CONNECT_DATA.SERVER` (`DEDICATED`, `SHARED`, `POOLED`) when present.
    pub server_mode: Option<String>,
    /// Whether any address uses `TCPS`.
    pub is_tcps: bool,
    /// Compact, single-line normalized connect descriptor.
    pub descriptor: String,
    /// Source file path when loaded from disk.
    pub source_file: Option<PathBuf>,
}

impl TnsEntry {
    /// Primary host (first address) if present.
    pub fn primary_host(&self) -> Option<&str> {
        self.addresses.first().map(|a| a.host.as_str())
    }

    /// Primary port (first address) if present.
    pub fn primary_port(&self) -> Option<u16> {
        self.addresses.first().and_then(|a| a.port)
    }

    /// Short human-readable summary for pickers (e.g., `db01.corp:1521/PROD (TCPS, RAC 2 nodes)`).
    pub fn summary(&self) -> String {
        let host = self.primary_host().unwrap_or("?");
        let port = self.primary_port().unwrap_or(1521);
        let target = if let Some(svc) = &self.service_name {
            svc.clone()
        } else if let Some(sid) = &self.sid {
            format!("SID:{sid}")
        } else {
            "?".to_string()
        };
        let mut tags = Vec::new();
        if self.is_tcps {
            tags.push("TCPS".to_string());
        }
        if self.addresses.len() > 1 {
            tags.push(format!("{} hosts", self.addresses.len()));
        }
        if tags.is_empty() {
            format!("{host}:{port}/{target}")
        } else {
            format!("{host}:{port}/{target} ({})", tags.join(", "))
        }
    }
}

/// Parse the contents of a `tnsnames.ora` file into [`TnsEntry`] records.
///
/// Handles `#` line comments, multi-line indented descriptors, comma-separated
/// aliases (`PROD, PROD.CORP.COM = (DESCRIPTION=...)`), and RAC / Data Guard
/// multi-address lists. Ignores `IFILE=` directives safely.
pub fn parse_tnsnames(content: &str) -> Vec<TnsEntry> {
    // Strip `#` comments line by line while preserving structure.
    let mut cleaned = String::with_capacity(content.len());
    for line in content.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') {
            continue;
        }
        // Strip inline `#` comments outside quotes.
        let mut in_quote = false;
        for ch in line.chars() {
            if ch == '"' || ch == '\'' {
                in_quote = !in_quote;
            }
            if ch == '#' && !in_quote {
                break;
            }
            cleaned.push(ch);
        }
        cleaned.push('\n');
    }

    let bytes = cleaned.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut entries = Vec::new();

    while i < len {
        // Skip whitespace
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }

        // Read alias(es) up to `=`
        let alias_start = i;
        while i < len && bytes[i] != b'=' && bytes[i] != b'(' {
            i += 1;
        }
        if i >= len || bytes[i] != b'=' {
            // Skip malformed token to next newline
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        let alias_raw = cleaned[alias_start..i].trim();
        i += 1; // consume '='

        // Skip whitespace after '='
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }

        // Non-descriptor directive like `IFILE = /path/to/other.ora`
        if bytes[i] != b'(' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // Read balanced parenthesized descriptor
        let desc_start = i;
        let mut depth: i32 = 0;
        let mut in_quote = false;
        while i < len {
            let b = bytes[i];
            if b == b'"' || b == b'\'' {
                in_quote = !in_quote;
            } else if !in_quote {
                if b == b'(' {
                    depth += 1;
                } else if b == b')' {
                    depth -= 1;
                    if depth == 0 {
                        i += 1;
                        break;
                    }
                }
            }
            i += 1;
        }
        if depth != 0 {
            break;
        }
        let raw_descriptor = &cleaned[desc_start..i];
        let compact = compact_descriptor(raw_descriptor);
        let parsed = extract_descriptor_fields(raw_descriptor);

        for alias in alias_raw.split(',') {
            let alias = alias.trim();
            if alias.is_empty() || alias.eq_ignore_ascii_case("IFILE") {
                continue;
            }
            entries.push(TnsEntry {
                alias: alias.to_string(),
                addresses: parsed.addresses.clone(),
                service_name: parsed.service_name.clone(),
                sid: parsed.sid.clone(),
                instance_name: parsed.instance_name.clone(),
                server_mode: parsed.server_mode.clone(),
                is_tcps: parsed
                    .addresses
                    .iter()
                    .any(|a| a.protocol.eq_ignore_ascii_case("TCPS")),
                descriptor: compact.clone(),
                source_file: None,
            });
        }
    }

    entries
}

struct ParsedDescriptor {
    addresses: Vec<TnsAddress>,
    service_name: Option<String>,
    sid: Option<String>,
    instance_name: Option<String>,
    server_mode: Option<String>,
}

fn compact_descriptor(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut last_was_space = false;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            if !last_was_space && !out.ends_with('(') && !out.ends_with('=') {
                out.push(' ');
                last_was_space = true;
            }
        } else {
            if (ch == ')' || ch == '=' || ch == '(') && out.ends_with(' ') {
                out.pop();
            }
            out.push(ch);
            last_was_space = false;
        }
    }
    out.trim().to_string()
}

fn extract_descriptor_fields(raw: &str) -> ParsedDescriptor {
    let mut addresses = Vec::new();
    for block in find_named_blocks(raw, "ADDRESS") {
        let protocol = find_scalar_value(&block, "PROTOCOL").unwrap_or_else(|| "TCP".to_string());
        let host = find_scalar_value(&block, "HOST").unwrap_or_default();
        let port = find_scalar_value(&block, "PORT").and_then(|p| p.parse::<u16>().ok());
        if !host.is_empty() {
            addresses.push(TnsAddress {
                protocol: protocol.to_ascii_uppercase(),
                host,
                port,
            });
        }
    }

    let connect_data = find_named_blocks(raw, "CONNECT_DATA")
        .into_iter()
        .next()
        .unwrap_or_else(|| raw.to_string());

    let service_name = find_scalar_value(&connect_data, "SERVICE_NAME");
    let sid = find_scalar_value(&connect_data, "SID");
    let instance_name = find_scalar_value(&connect_data, "INSTANCE_NAME");
    let server_mode = find_scalar_value(&connect_data, "SERVER");

    ParsedDescriptor {
        addresses,
        service_name,
        sid,
        instance_name,
        server_mode,
    }
}

/// Where one `(KEY = ...)` block sits in a descriptor, as byte offsets.
#[derive(Debug, Clone, Copy)]
struct BlockSpan {
    /// The opening parenthesis.
    open: usize,
    /// The first byte after `=`.
    value: usize,
    /// The closing parenthesis.
    close: usize,
}

/// Every outermost `(KEY = ...)` block matching `key` (case-insensitive).
/// Parentheses inside quotes do not count.
fn named_block_spans(text: &str, key: &str) -> Vec<BlockSpan> {
    let mut results = Vec::new();
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        if bytes[i] == b'(' {
            let mut j = i + 1;
            while j < len && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let key_start = j;
            while j < len && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            let found_key = &text[key_start..j];
            while j < len && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if found_key.eq_ignore_ascii_case(key) && j < len && bytes[j] == b'=' {
                let mut depth = 1i32;
                let mut quoted = false;
                let mut k = j + 1;
                while k < len && depth > 0 {
                    match bytes[k] {
                        b'"' => quoted = !quoted,
                        b'(' if !quoted => depth += 1,
                        b')' if !quoted => depth -= 1,
                        _ => {}
                    }
                    k += 1;
                }
                if depth == 0 {
                    results.push(BlockSpan {
                        open: i,
                        value: j + 1,
                        close: k - 1,
                    });
                    i = k;
                    continue;
                }
            }
        }
        i += 1;
    }
    results
}

/// The inner text of every block [`named_block_spans`] finds.
fn find_named_blocks(text: &str, key: &str) -> Vec<String> {
    named_block_spans(text, key)
        .into_iter()
        .map(|span| text[span.value..span.close].to_string())
        .collect()
}

/// `text` without its `(KEY = ...)` blocks.
fn without_blocks(text: &str, key: &str) -> String {
    let mut out = text.to_string();
    for span in named_block_spans(text, key).into_iter().rev() {
        out.replace_range(span.open..=span.close, "");
    }
    out
}

/// `value` as a descriptor value: quoted when it holds a character the
/// descriptor grammar gives a meaning. `None` when no quoting can carry it.
pub fn descriptor_value(value: &str) -> Option<String> {
    if value.contains('"') || value.chars().any(char::is_control) {
        return None;
    }
    let plain = |c: char| c.is_alphanumeric() || "/\\:._-~$".contains(c);
    Some(if value.chars().all(plain) {
        value.to_string()
    } else {
        format!("\"{value}\"")
    })
}

/// Whether any address of `descriptor` uses TCPS.
pub fn descriptor_uses_tcps(descriptor: &str) -> bool {
    named_block_spans(descriptor, "PROTOCOL")
        .into_iter()
        .any(|span| {
            descriptor[span.value..span.close]
                .trim()
                .eq_ignore_ascii_case("tcps")
        })
}

/// Whether `descriptor` already names its wallet.
pub fn descriptor_names_wallet(descriptor: &str) -> bool {
    ["MY_WALLET_DIRECTORY", "WALLET_LOCATION"]
        .iter()
        .any(|key| !named_block_spans(descriptor, key).is_empty())
}

/// Put a wallet directory and the server name check into the `SECURITY`
/// section of every `DESCRIPTION` in `descriptor`, replacing the same
/// settings and keeping any other. `wallet` must come from
/// [`descriptor_value`]. The wallet of a connection has to travel this way:
/// Oracle Client reads `sqlnet.ora` once per process.
pub fn with_security(descriptor: &str, wallet: Option<&str>, dn_match: bool) -> String {
    let mut added = String::new();
    if let Some(dir) = wallet {
        added.push_str(&format!("(MY_WALLET_DIRECTORY={dir})"));
    }
    if dn_match {
        added.push_str("(SSL_SERVER_DN_MATCH=yes)");
    }
    if added.is_empty() {
        return descriptor.to_string();
    }
    let mut out = descriptor.to_string();
    for description in named_block_spans(descriptor, "DESCRIPTION")
        .into_iter()
        .rev()
    {
        let body = &descriptor[description.value..description.close];
        let mut kept = find_named_blocks(body, "SECURITY").concat();
        if wallet.is_some() {
            kept = without_blocks(&kept, "MY_WALLET_DIRECTORY");
            kept = without_blocks(&kept, "WALLET_LOCATION");
        }
        if dn_match {
            kept = without_blocks(&kept, "SSL_SERVER_DN_MATCH");
        }
        let body = format!(
            "{}(SECURITY={added}{})",
            without_blocks(body, "SECURITY"),
            kept.trim()
        );
        out.replace_range(description.value..description.close, &body);
    }
    out
}

/// Find the first scalar `(KEY = VALUE)` (where VALUE has no nested parens).
fn find_scalar_value(text: &str, key: &str) -> Option<String> {
    for inner in find_named_blocks(text, key) {
        let trimmed = inner.trim();
        if !trimmed.is_empty() && !trimmed.contains('(') {
            return Some(trimmed.trim_matches('"').trim_matches('\'').to_string());
        }
    }
    None
}

/// Candidate `tnsnames.ora` file paths on this machine, in standard Oracle Net
/// precedence order.
pub fn discover_tnsnames_paths(custom_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let mut push_dir = |dir: PathBuf| {
        let candidate = if dir
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("tnsnames.ora"))
        {
            dir
        } else {
            dir.join("tnsnames.ora")
        };
        if !paths.contains(&candidate) {
            paths.push(candidate);
        }
    };

    if let Some(custom) = custom_dir {
        push_dir(custom.to_path_buf());
    }
    if let Ok(tns_admin) = std::env::var("TNS_ADMIN") {
        let t = tns_admin.trim();
        if !t.is_empty() {
            push_dir(PathBuf::from(t));
        }
    }
    if let Ok(oracle_home) = std::env::var("ORACLE_HOME") {
        let t = oracle_home.trim();
        if !t.is_empty() {
            push_dir(PathBuf::from(t).join("network").join("admin"));
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        push_dir(PathBuf::from("/etc/oracle"));
        if let Ok(home) = std::env::var("HOME") {
            push_dir(PathBuf::from(home).join("network").join("admin"));
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(profile) = std::env::var("USERPROFILE") {
            push_dir(PathBuf::from(profile).join("network").join("admin"));
        }
    }
    paths
}

/// Read and parse every readable `tnsnames.ora` found in standard Oracle
/// locations (plus an optional custom `TNS_ADMIN` directory), deduplicating by
/// alias (first match wins, matching Oracle Net resolution order).
#[cfg(not(target_arch = "wasm32"))]
pub fn discover_tns_entries(custom_dir: Option<&Path>) -> Vec<TnsEntry> {
    let mut seen = std::collections::HashSet::new();
    let mut all = Vec::new();

    for path in discover_tnsnames_paths(custom_dir) {
        for entry in load_tnsnames(&path) {
            if seen.insert(entry.alias.to_ascii_uppercase()) {
                all.push(entry);
            }
        }
    }

    all
}

/// How deep `IFILE` includes are followed.
#[cfg(not(target_arch = "wasm32"))]
const MAX_IFILE_DEPTH: usize = 4;

/// The entries of one `tnsnames.ora` and the files it includes with `IFILE`.
/// Each names `path` as its source. An unreadable file has none.
#[cfg(not(target_arch = "wasm32"))]
pub fn load_tnsnames(path: &Path) -> Vec<TnsEntry> {
    let mut entries = Vec::new();
    read_tnsnames(path, MAX_IFILE_DEPTH, &mut entries);
    for entry in &mut entries {
        entry.source_file = Some(path.to_path_buf());
    }
    entries
}

#[cfg(not(target_arch = "wasm32"))]
fn read_tnsnames(path: &Path, depth: usize, entries: &mut Vec<TnsEntry>) {
    // Lossy: Oracle tools write these files in the machine's own code page.
    let Ok(bytes) = std::fs::read(path) else {
        return;
    };
    let content = String::from_utf8_lossy(&bytes);
    entries.extend(parse_tnsnames(&content));
    if depth == 0 {
        return;
    }
    for include in directive_values(&content, "IFILE") {
        let include = expand_directory(&include);
        let include = match path.parent() {
            Some(dir) if include.is_relative() => dir.join(include),
            _ => include,
        };
        read_tnsnames(&include, depth - 1, entries);
    }
}

/// The values of `KEY = value` lines, comments and quotes removed.
#[cfg(not(target_arch = "wasm32"))]
fn directive_values(content: &str, key: &str) -> Vec<String> {
    content
        .lines()
        .filter_map(|line| {
            let line = line.split('#').next().unwrap_or_default();
            let (name, value) = line.split_once('=')?;
            let value = value.trim().trim_matches(['"', '\'']);
            (name.trim().eq_ignore_ascii_case(key) && !value.is_empty()).then(|| value.to_string())
        })
        .collect()
}

/// `raw` as a path, with a leading `~/` replaced by the home directory.
#[cfg(not(target_arch = "wasm32"))]
pub fn expand_directory(raw: &str) -> PathBuf {
    let raw = raw.trim();
    let home = ["HOME", "USERPROFILE"]
        .into_iter()
        .find_map(|name| std::env::var_os(name).filter(|v| !v.is_empty()));
    match (raw.strip_prefix("~/").or(raw.strip_prefix("~\\")), home) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(raw),
    }
}

/// Look `alias` up the way Oracle Net does: the name as given, then with the
/// folder's `NAMES.DEFAULT_DOMAIN` (from `sqlnet.ora`) added. `tns_admin`
/// limits the search to that folder; without it the standard places are
/// searched.
#[cfg(not(target_arch = "wasm32"))]
pub fn resolve_tns_alias(alias: &str, tns_admin: Option<&Path>) -> Option<TnsEntry> {
    let alias = alias.trim();
    let files = match tns_admin {
        // The same "folder or file" reading discovery gives a custom path.
        Some(_) => discover_tnsnames_paths(tns_admin)
            .into_iter()
            .take(1)
            .collect(),
        None => discover_tnsnames_paths(None),
    };
    for file in files {
        let entries = load_tnsnames(&file);
        let find = |name: &str| {
            entries
                .iter()
                .find(|entry| entry.alias.eq_ignore_ascii_case(name))
                .cloned()
        };
        let domain = || {
            let sqlnet = std::fs::read(file.with_file_name("sqlnet.ora")).ok()?;
            directive_values(&String::from_utf8_lossy(&sqlnet), "NAMES.DEFAULT_DOMAIN").pop()
        };
        if let Some(entry) =
            find(alias).or_else(|| domain().and_then(|domain| find(&format!("{alias}.{domain}"))))
        {
            return Some(entry);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_TNS: &str = r#"
# Production RAC database
PROD_RAC, PROD_RAC.CORP.COM =
  (DESCRIPTION =
    (LOAD_BALANCE = ON)
    (FAILOVER = ON)
    (ADDRESS_LIST =
      (ADDRESS = (PROTOCOL = TCPS)(HOST = rac1.corp.com)(PORT = 2484))
      (ADDRESS = (PROTOCOL = TCPS)(HOST = rac2.corp.com)(PORT = 2484))
    )
    (CONNECT_DATA =
      (SERVER = DEDICATED)
      (SERVICE_NAME = prod_svc.corp.com)
    )
  )

# Legacy SID database
LEGACY_ORCL =
  (DESCRIPTION =
    (ADDRESS = (PROTOCOL = TCP)(HOST = 10.0.1.50)(PORT = 1521))
    (CONNECT_DATA =
      (SID = ORCL) # inline comment
    )
  )

IFILE = /etc/oracle/extra.ora
"#;

    #[test]
    fn parses_rac_tcps_and_sid_entries() {
        let entries = parse_tnsnames(SAMPLE_TNS);
        assert_eq!(entries.len(), 3);

        assert_eq!(entries[0].alias, "PROD_RAC");
        assert_eq!(entries[1].alias, "PROD_RAC.CORP.COM");
        assert!(entries[0].is_tcps);
        assert_eq!(entries[0].addresses.len(), 2);
        assert_eq!(entries[0].primary_host(), Some("rac1.corp.com"));
        assert_eq!(entries[0].primary_port(), Some(2484));
        assert_eq!(
            entries[0].service_name.as_deref(),
            Some("prod_svc.corp.com")
        );
        assert_eq!(entries[0].server_mode.as_deref(), Some("DEDICATED"));
        assert_eq!(
            entries[0].summary(),
            "rac1.corp.com:2484/prod_svc.corp.com (TCPS, 2 hosts)"
        );

        assert_eq!(entries[2].alias, "LEGACY_ORCL");
        assert!(!entries[2].is_tcps);
        assert_eq!(entries[2].primary_host(), Some("10.0.1.50"));
        assert_eq!(entries[2].primary_port(), Some(1521));
        assert_eq!(entries[2].sid.as_deref(), Some("ORCL"));
        assert_eq!(entries[2].summary(), "10.0.1.50:1521/SID:ORCL");
    }

    #[test]
    fn session_role_parsing() {
        assert_eq!(
            OracleSessionRole::parse("SYSDBA"),
            Some(OracleSessionRole::Sysdba)
        );
        assert_eq!(
            OracleSessionRole::parse("as sysoper"),
            Some(OracleSessionRole::Sysoper)
        );
        assert_eq!(
            OracleSessionRole::parse("sysbackup"),
            Some(OracleSessionRole::Sysbackup)
        );
        assert_eq!(
            OracleSessionRole::parse("SYSDG"),
            Some(OracleSessionRole::Sysdg)
        );
        assert_eq!(
            OracleSessionRole::parse("SYSKM"),
            Some(OracleSessionRole::Syskm)
        );
        assert_eq!(
            OracleSessionRole::parse("SYSRAC"),
            Some(OracleSessionRole::Sysrac)
        );
        assert_eq!(
            OracleSessionRole::parse("normal"),
            Some(OracleSessionRole::Normal)
        );
        assert_eq!(OracleSessionRole::parse("invalid"), None);
    }

    #[test]
    fn options_default_and_normalization() {
        let mut opts = OracleConnectionOptions::default();
        assert!(opts.is_default());
        opts.proxy_user = Some("   ".into());
        assert!(opts.normalized().is_none());

        let opts = OracleConnectionOptions {
            session_role: OracleSessionRole::Sysdba,
            proxy_user: Some(" app_user ".into()),
            ..Default::default()
        };
        let norm = opts.normalized().expect("non-default");
        assert_eq!(norm.proxy_user.as_deref(), Some("app_user"));
        assert_eq!(norm.session_role, OracleSessionRole::Sysdba);
    }

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn url_parameters_fill_every_option() {
        let (options, rest) = OracleConnectionOptions::from_url_params(
            pairs(&[
                ("role", "sysdba"),
                ("proxy_user", "hr"),
                ("edition", "E2"),
                ("TNS_ADMIN", "/etc/tns"),
                ("wallet", "/etc/wallet"),
                ("protocol", "tcps"),
                ("ssl_server_dn_match", "no"),
                ("external_auth", "true"),
                ("client_identifier", "me"),
                ("module", "app"),
                ("action", "load"),
                ("expire_time", "2"),
            ]),
            false,
        );
        assert_eq!(
            options,
            Some(OracleConnectionOptions {
                session_role: OracleSessionRole::Sysdba,
                proxy_user: Some("hr".into()),
                edition: Some("E2".into()),
                tns_admin: Some("/etc/tns".into()),
                wallet_dir: Some("/etc/wallet".into()),
                use_tcps: true,
                ssl_server_dn_match: false,
                external_auth: true,
                client_identifier: Some("me".into()),
                module: Some("app".into()),
                action: Some("load".into()),
            })
        );
        assert_eq!(rest, pairs(&[("expire_time", "2")]));
    }

    #[test]
    fn url_parameters_check_the_server_name_by_default_and_report_bad_values() {
        let (options, _) = OracleConnectionOptions::from_url_params(Vec::new(), true);
        assert!(options.unwrap().ssl_server_dn_match);
        let (options, rest) = OracleConnectionOptions::from_url_params(
            pairs(&[("role", "boss"), ("tcps", "maybe"), ("wallet", " ")]),
            false,
        );
        assert_eq!(options, None);
        assert_eq!(rest.len(), 3);
        let (options, _) = OracleConnectionOptions::from_url_params(
            pairs(&[(
                "oracle.net.wallet_location",
                "(SOURCE=(METHOD=FILE)(METHOD_DATA=(DIRECTORY=/w/adb)))",
            )]),
            false,
        );
        assert_eq!(options.unwrap().wallet_dir.as_deref(), Some("/w/adb"));
    }

    #[test]
    fn session_tags_are_cut_to_the_server_limits() {
        let options = OracleConnectionOptions {
            client_identifier: Some("é".repeat(40)),
            module: Some("m".repeat(60)),
            action: Some(" step ".into()),
            ..Default::default()
        };
        assert_eq!(options.session_client_identifier().unwrap().len(), 64);
        assert_eq!(options.session_module().unwrap().len(), 48);
        assert_eq!(options.session_action().as_deref(), Some("step"));
    }

    #[test]
    fn security_settings_go_into_every_description() {
        let plain = "(DESCRIPTION=(ADDRESS=(PROTOCOL=TCPS)(HOST=h)(PORT=1))(CONNECT_DATA=(SID=x)))";
        assert_eq!(with_security(plain, None, false), plain);
        assert_eq!(
            with_security(plain, Some("/w"), true),
            "(DESCRIPTION=(ADDRESS=(PROTOCOL=TCPS)(HOST=h)(PORT=1))(CONNECT_DATA=(SID=x))(SECURITY=(MY_WALLET_DIRECTORY=/w)(SSL_SERVER_DN_MATCH=yes)))"
        );
        let own = "(description=(address=(host=h))(security=(my_wallet_directory=/old)(ssl_server_dn_match=no)(ssl_server_cert_dn=\"CN=a(b)\")))";
        assert_eq!(
            with_security(own, Some("/new"), false),
            "(description=(address=(host=h))(SECURITY=(MY_WALLET_DIRECTORY=/new)(ssl_server_dn_match=no)(ssl_server_cert_dn=\"CN=a(b)\")))"
        );
        let list = format!("(DESCRIPTION_LIST={plain}{plain})");
        assert_eq!(
            with_security(&list, None, true)
                .matches("SSL_SERVER_DN_MATCH=yes")
                .count(),
            2
        );
        assert!(descriptor_uses_tcps(plain) && !descriptor_names_wallet(plain));
        assert!(!descriptor_uses_tcps(own) && descriptor_names_wallet(own));
    }

    #[test]
    fn descriptor_values_are_quoted_when_they_must_be() {
        assert_eq!(
            descriptor_value("/opt/wallet").as_deref(),
            Some("/opt/wallet")
        );
        assert_eq!(
            descriptor_value("C:\\wallet").as_deref(),
            Some("C:\\wallet")
        );
        assert_eq!(
            descriptor_value("/My Wallet (1)").as_deref(),
            Some("\"/My Wallet (1)\"")
        );
        assert_eq!(descriptor_value("a\"b"), None);
        assert_eq!(descriptor_value("a\nb"), None);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn aliases_resolve_through_includes_and_the_default_domain() {
        let dir = std::env::temp_dir().join(format!("sqlly-tns-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let entry = |alias: &str, host: &str| {
            format!(
                "{alias} = (DESCRIPTION=(ADDRESS=(PROTOCOL=TCP)(HOST={host})(PORT=1521))(CONNECT_DATA=(SERVICE_NAME=s)))\n"
            )
        };
        std::fs::write(
            dir.join("tnsnames.ora"),
            format!("{}IFILE = more.ora\n", entry("PROD.CORP.COM", "a")),
        )
        .unwrap();
        std::fs::write(dir.join("more.ora"), entry("EXTRA_HIGH", "b")).unwrap();
        std::fs::write(
            dir.join("sqlnet.ora"),
            "NAMES.DEFAULT_DOMAIN = corp.com # here\n",
        )
        .unwrap();

        let host = |alias: &str| {
            resolve_tns_alias(alias, Some(&dir)).and_then(|e| e.primary_host().map(str::to_string))
        };
        assert_eq!(host("prod").as_deref(), Some("a"));
        assert_eq!(host("extra_high").as_deref(), Some("b"));
        assert_eq!(host("nope"), None);
        let found = discover_tns_entries(Some(&dir));
        let extra = found.iter().find(|e| e.alias == "EXTRA_HIGH").unwrap();
        assert_eq!(
            extra.source_file.as_deref(),
            Some(dir.join("tnsnames.ora").as_path())
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
