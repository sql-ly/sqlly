//! The style file: `.sqlly-style.yml`, committed at the top of a repository
//! or of the folder it applies to.

use sqlly_lang::sqlformat::{Preset, SqlDialect, SqlFormattingPreferences};

use super::rule::{Rule, Severity};
use super::yaml::{Entry, Node, Value, parse};

pub const FILE_NAME: &str = ".sqlly-style.yml";
pub const FILE_NAMES: [&str; 2] = [FILE_NAME, ".sqlly-style.yaml"];

/// Settings of the formatter that belong to a person or an editor, not to a
/// team's style.
const PERSONAL_FORMAT_KEYS: [&str; 6] = [
    "formatAsYouGo",
    "formatOnPaste",
    "formatOnSave",
    "useEditorIndentation",
    "dialect",
    "preset",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyleError {
    /// 1-based line in the style file.
    pub line: Option<usize>,
    pub problem: StyleProblem,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StyleProblem {
    TooLarge,
    TooDeep,
    Alias,
    SeveralDocuments,
    /// The YAML reader's own words.
    NotYaml(String),
    Duplicate {
        key: String,
    },
    UnknownKey {
        key: String,
        allowed: String,
    },
    BadValue {
        key: String,
        value: String,
        allowed: String,
    },
    /// The file could not be read from disk; the system's own words.
    Unreadable(String),
}

impl std::fmt::Display for StyleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(line) = self.line {
            write!(f, "line {line}: ")?;
        }
        match &self.problem {
            StyleProblem::TooLarge => f.write_str("the file is larger than 256 KB"),
            StyleProblem::TooDeep => f.write_str("the settings are nested too deeply"),
            StyleProblem::Alias => f.write_str("YAML aliases (*name) are not supported"),
            StyleProblem::SeveralDocuments => {
                f.write_str("only one YAML document is allowed in the file")
            }
            StyleProblem::NotYaml(why) => write!(f, "not valid YAML: {why}"),
            StyleProblem::Duplicate { key } => write!(f, "`{key}` is set twice"),
            StyleProblem::UnknownKey { key, allowed } => {
                write!(f, "unknown setting `{key}`; known here: {allowed}")
            }
            StyleProblem::BadValue {
                key,
                value,
                allowed,
            } => write!(f, "`{key}` cannot be `{value}`; expected {allowed}"),
            StyleProblem::Unreadable(why) => write!(f, "could not be read: {why}"),
        }
    }
}

impl std::error::Error for StyleError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Case {
    #[default]
    Any,
    Snake,
    Camel,
    Pascal,
    Upper,
}

impl Case {
    pub const ALL: [Self; 5] = [
        Self::Any,
        Self::Snake,
        Self::Camel,
        Self::Pascal,
        Self::Upper,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Any => "any",
            Self::Snake => "snake_case",
            Self::Camel => "camelCase",
            Self::Pascal => "PascalCase",
            Self::Upper => "UPPER_CASE",
        }
    }

    pub fn accepts(self, name: &str) -> bool {
        let first = name.chars().find(|c| c.is_alphabetic());
        match self {
            Self::Any => true,
            Self::Snake => !name.chars().any(|c| c.is_uppercase() || c == ' '),
            Self::Upper => !name.chars().any(|c| c.is_lowercase() || c == ' '),
            Self::Camel => !name.contains(['_', ' ']) && first.is_none_or(|c| !c.is_uppercase()),
            Self::Pascal => !name.contains(['_', ' ']) && first.is_none_or(|c| !c.is_lowercase()),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Naming {
    pub tables: Case,
    pub columns: Case,
    pub aliases: Case,
    pub ctes: Case,
    /// Beginnings no table or view name may have, such as `tbl_`.
    pub banned_prefixes: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NotEqual {
    /// `<>`
    #[default]
    Angle,
    /// `!=`
    Bang,
}

impl NotEqual {
    pub fn text(self) -> &'static str {
        match self {
            Self::Angle => "<>",
            Self::Bang => "!=",
        }
    }
}

/// Every rule's level, and the options of the rules that have some.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleSet {
    levels: Vec<Option<Severity>>,
    pub naming: Naming,
    pub not_equal: NotEqual,
    /// `SELECT *` is fine when it only reads queries named in the same
    /// statement, whose columns are listed there.
    pub star_from_cte: bool,
}

impl Default for RuleSet {
    fn default() -> Self {
        Self {
            levels: Rule::ALL.iter().map(|r| r.default_level()).collect(),
            naming: Naming::default(),
            not_equal: NotEqual::default(),
            star_from_cte: true,
        }
    }
}

impl RuleSet {
    /// `None` is off.
    pub fn level(&self, rule: Rule) -> Option<Severity> {
        self.levels[rule.index()]
    }

    pub fn set_level(&mut self, rule: Rule, level: Option<Severity>) {
        self.levels[rule.index()] = level;
    }

    fn apply(&mut self, changes: &[Change]) {
        for change in changes {
            match change {
                Change::Level(rule, level) => self.set_level(*rule, *level),
                Change::StarFromCte(on) => self.star_from_cte = *on,
                Change::NotEqual(op) => self.not_equal = *op,
                Change::Tables(case) => self.naming.tables = *case,
                Change::Columns(case) => self.naming.columns = *case,
                Change::Aliases(case) => self.naming.aliases = *case,
                Change::Ctes(case) => self.naming.ctes = *case,
                Change::BannedPrefixes(list) => self.naming.banned_prefixes.clone_from(list),
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Change {
    Level(Rule, Option<Severity>),
    StarFromCte(bool),
    NotEqual(NotEqual),
    Tables(Case),
    Columns(Case),
    Aliases(Case),
    Ctes(Case),
    BannedPrefixes(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Override {
    files: Vec<String>,
    dialect: Option<SqlDialect>,
    changes: Vec<Change>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct StyleFile {
    dialect: SqlDialect,
    format: Option<SqlFormattingPreferences>,
    /// Whether saving a file in the editor formats it. `None` leaves it to
    /// each person.
    pub format_on_save: Option<bool>,
    rules: RuleSet,
    /// Schema scripts, relative to the style file, that describe the tables
    /// when no database is at hand.
    pub schema: Vec<String>,
    exclude: Vec<String>,
    overrides: Vec<Override>,
}

/// The style of one file, with the overrides that match it applied.
#[derive(Debug, Clone, PartialEq)]
pub struct Effective {
    pub dialect: SqlDialect,
    pub rules: RuleSet,
    /// `None` when the style file has no `format` section: layout is then
    /// not part of the team's style.
    pub format: Option<SqlFormattingPreferences>,
}

impl StyleFile {
    pub fn parse(text: &str) -> Result<Self, StyleError> {
        let mut style = Self::default();
        let Some(root) = parse(text)? else {
            return Ok(style);
        };
        const KEYS: &str =
            "version, dialect, format, formatOnSave, rules, schema, exclude, overrides";
        for entry in map(&root, "style file")? {
            let node = &entry.node;
            match entry.key.as_str() {
                "version" => {
                    if scalar(entry)? != "1" {
                        return Err(bad(entry, "1"));
                    }
                }
                "dialect" => style.dialect = dialect(entry)?,
                "format" => style.format = Some(format(node)?),
                "formatOnSave" => style.format_on_save = Some(boolean(entry)?),
                "rules" => style.rules.apply(&changes(node)?),
                "schema" => style.schema = strings(entry)?,
                "exclude" => style.exclude = strings(entry)?,
                "overrides" => {
                    let Value::List(items) = &node.value else {
                        return Err(bad(entry, "a list"));
                    };
                    for item in items {
                        style.overrides.push(override_of(item)?);
                    }
                }
                _ => return Err(unknown(entry, KEYS.to_string())),
            }
        }
        // Formatting on save needs a layout the whole team shares.
        if style.format_on_save == Some(true) && style.format.is_none() {
            style.format = Some(for_a_team(SqlFormattingPreferences::default()));
        }
        Ok(style)
    }

    /// Whether the style file says to leave `path` alone. `path` is relative
    /// to the style file, with `/` between its parts.
    pub fn excludes(&self, path: &str) -> bool {
        self.exclude.iter().any(|p| glob_match(p, path))
    }

    /// The style for `path` (as in [`Self::excludes`]).
    pub fn for_path(&self, path: &str) -> Effective {
        let mut dialect = self.dialect;
        let mut rules = self.rules.clone();
        for o in &self.overrides {
            if o.files.iter().any(|p| glob_match(p, path)) {
                dialect = o.dialect.unwrap_or(dialect);
                rules.apply(&o.changes);
            }
        }
        let format = self.format.clone().map(|mut prefs| {
            prefs.dialect = dialect;
            prefs
        });
        Effective {
            dialect,
            rules,
            format,
        }
    }

    pub fn rules(&self) -> &RuleSet {
        &self.rules
    }
}

// ── Reading ────────────────────────────────────────────────────────────────

fn error(line: usize, problem: StyleProblem) -> StyleError {
    StyleError {
        line: Some(line),
        problem,
    }
}

fn shown(node: &Node) -> String {
    match &node.value {
        Value::Scalar { text, .. } => text.clone(),
        Value::List(_) => "a list".into(),
        Value::Map(_) => "a group of settings".into(),
    }
}

fn bad(entry: &Entry, allowed: &str) -> StyleError {
    error(
        entry.line,
        StyleProblem::BadValue {
            key: entry.key.clone(),
            value: shown(&entry.node),
            allowed: allowed.to_string(),
        },
    )
}

fn unknown(entry: &Entry, allowed: String) -> StyleError {
    error(
        entry.line,
        StyleProblem::UnknownKey {
            key: entry.key.clone(),
            allowed,
        },
    )
}

/// The entries of a mapping; an empty value is an empty mapping.
fn map<'n>(node: &'n Node, what: &str) -> Result<&'n [Entry], StyleError> {
    match &node.value {
        Value::Map(entries) => Ok(entries),
        _ if node.is_empty() => Ok(&[]),
        _ => Err(error(
            node.line,
            StyleProblem::BadValue {
                key: what.to_string(),
                value: shown(node),
                allowed: "settings, one per line".into(),
            },
        )),
    }
}

fn scalar(entry: &Entry) -> Result<&str, StyleError> {
    match &entry.node.value {
        Value::Scalar { text, .. } if !text.is_empty() => Ok(text),
        _ => Err(bad(entry, "one value")),
    }
}

fn boolean(entry: &Entry) -> Result<bool, StyleError> {
    match scalar(entry)? {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(bad(entry, "true or false")),
    }
}

/// A list of words; one word alone counts as a list of one.
fn strings(entry: &Entry) -> Result<Vec<String>, StyleError> {
    match &entry.node.value {
        Value::Scalar { text, .. } if !text.is_empty() => Ok(vec![text.clone()]),
        Value::List(items) => items
            .iter()
            .map(|item| match &item.value {
                Value::Scalar { text, .. } if !text.is_empty() => Ok(text.clone()),
                _ => Err(bad(entry, "a list of words")),
            })
            .collect(),
        _ if entry.node.is_empty() => Ok(Vec::new()),
        _ => Err(bad(entry, "a list of words")),
    }
}

fn dialect(entry: &Entry) -> Result<SqlDialect, StyleError> {
    SqlDialect::parse(scalar(entry)?).ok_or_else(|| {
        let names: Vec<&str> = SqlDialect::all().iter().map(|d| d.as_str()).collect();
        bad(entry, &names.join(", "))
    })
}

fn case(entry: &Entry) -> Result<Case, StyleError> {
    let text = scalar(entry)?;
    Case::ALL
        .into_iter()
        .find(|c| c.id() == text)
        .ok_or_else(|| bad(entry, &Case::ALL.map(Case::id).join(", ")))
}

fn level(entry: &Entry) -> Result<Option<Severity>, StyleError> {
    Severity::parse_level(scalar(entry)?).ok_or_else(|| bad(entry, "off, info, warning or error"))
}

/// The same file must give the same layout on every computer, so nothing may
/// depend on a person's editor.
fn for_a_team(mut prefs: SqlFormattingPreferences) -> SqlFormattingPreferences {
    prefs.use_editor_indentation = false;
    prefs.format_on_save = false;
    prefs.format_as_you_go = false;
    prefs
}

/// A preset, then any formatter setting on top of it, under the names the
/// app's own settings file uses.
fn format(node: &Node) -> Result<SqlFormattingPreferences, StyleError> {
    let entries = map(node, "format")?;
    let mut prefs = SqlFormattingPreferences::default();
    if let Some(entry) = entries.iter().find(|e| e.key == "preset") {
        let preset: Preset = serde_json::from_value(entry.node.to_json()).map_err(|_| {
            bad(
                entry,
                "default, compact, expanded, uppercaseKeywords, lowercaseKeywords, \
                 preserveExisting",
            )
        })?;
        prefs = SqlFormattingPreferences::for_preset(preset);
    }
    prefs = for_a_team(prefs);
    let mut json = serde_json::to_value(&prefs).unwrap_or_default();
    for entry in entries.iter().filter(|e| e.key != "preset") {
        let Some(settings) = json.as_object_mut() else {
            break;
        };
        let known = |settings: &serde_json::Map<String, serde_json::Value>| {
            let mut names: Vec<&str> = settings
                .keys()
                .map(String::as_str)
                .filter(|k| !PERSONAL_FORMAT_KEYS.contains(k))
                .collect();
            names.push("preset");
            names.sort_unstable();
            names.join(", ")
        };
        if PERSONAL_FORMAT_KEYS.contains(&entry.key.as_str()) || !settings.contains_key(&entry.key)
        {
            return Err(unknown(entry, known(settings)));
        }
        let value = entry.node.to_json();
        match (settings.get_mut(&entry.key), &entry.node.value) {
            // A group (keywordGroupCasing): set its members one by one.
            (Some(serde_json::Value::Object(group)), Value::Map(members)) => {
                for member in members {
                    if !group.contains_key(&member.key) {
                        let names: Vec<&str> = group.keys().map(String::as_str).collect();
                        return Err(unknown(member, names.join(", ")));
                    }
                    group.insert(member.key.clone(), member.node.to_json());
                }
            }
            (Some(slot), _) => *slot = value,
            (None, _) => {}
        }
        // Read back after each setting, so an error names the right line.
        prefs = serde_json::from_value(json.clone())
            .map_err(|e: serde_json::Error| bad(entry, &e.to_string()))?;
    }
    Ok(prefs)
}

fn changes(node: &Node) -> Result<Vec<Change>, StyleError> {
    let mut out = Vec::new();
    for entry in map(node, "rules")? {
        let Some(rule) = Rule::from_id(&entry.key) else {
            let ids: Vec<&str> = Rule::ALL.iter().map(|r| r.id()).collect();
            return Err(unknown(entry, ids.join(", ")));
        };
        let Value::Map(options) = &entry.node.value else {
            out.push(Change::Level(rule, level(entry)?));
            continue;
        };
        for option in options {
            let change = match (rule, option.key.as_str()) {
                (_, "severity") => Change::Level(rule, level(option)?),
                (Rule::SelectStar, "allow-from-cte") => Change::StarFromCte(boolean(option)?),
                (Rule::NotEqual, "operator") => match scalar(option)? {
                    "<>" => Change::NotEqual(NotEqual::Angle),
                    "!=" => Change::NotEqual(NotEqual::Bang),
                    _ => return Err(bad(option, "\"<>\" or \"!=\"")),
                },
                (Rule::Naming, "tables") => Change::Tables(case(option)?),
                (Rule::Naming, "columns") => Change::Columns(case(option)?),
                (Rule::Naming, "aliases") => Change::Aliases(case(option)?),
                (Rule::Naming, "ctes") => Change::Ctes(case(option)?),
                (Rule::Naming, "banned-prefixes") => Change::BannedPrefixes(strings(option)?),
                _ => {
                    let own = match rule {
                        Rule::SelectStar => ", allow-from-cte",
                        Rule::NotEqual => ", operator",
                        Rule::Naming => ", tables, columns, aliases, ctes, banned-prefixes",
                        _ => "",
                    };
                    return Err(unknown(option, format!("severity{own}")));
                }
            };
            out.push(change);
        }
    }
    Ok(out)
}

fn override_of(node: &Node) -> Result<Override, StyleError> {
    let mut out = Override {
        files: Vec::new(),
        dialect: None,
        changes: Vec::new(),
    };
    for entry in map(node, "overrides")? {
        match entry.key.as_str() {
            "files" => out.files = strings(entry)?,
            "dialect" => out.dialect = Some(dialect(entry)?),
            "rules" => out.changes = changes(&entry.node)?,
            _ => return Err(unknown(entry, "files, dialect, rules".into())),
        }
    }
    if out.files.is_empty() {
        return Err(error(
            node.line,
            StyleProblem::BadValue {
                key: "files".into(),
                value: String::new(),
                allowed: "a list of paths this override is for".into(),
            },
        ));
    }
    Ok(out)
}

// ── Paths ──────────────────────────────────────────────────────────────────

/// Whether `path` matches `pattern`. `*` and `?` stay inside one folder
/// name, `**` spans folders. A pattern without `/` matches at any depth, and
/// one that names a folder matches everything in it.
pub fn glob_match(pattern: &str, path: &str) -> bool {
    let pattern = pattern.trim_start_matches("./");
    let anchored = pattern.trim_end_matches('/').contains('/');
    let mut parts: Vec<&str> = pattern.split('/').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return false;
    }
    if !anchored {
        parts.insert(0, "**");
    }
    let names: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    // `reach[i]`: the pattern parts so far can match the first `i` names.
    let mut reach = vec![false; names.len() + 1];
    reach[0] = true;
    for part in parts {
        let mut next = vec![false; names.len() + 1];
        if part == "**" {
            let mut seen = false;
            for (i, slot) in next.iter_mut().enumerate() {
                seen |= reach[i];
                *slot = seen;
            }
        } else {
            for (i, name) in names.iter().enumerate() {
                next[i + 1] = reach[i] && name_match(part, name);
            }
        }
        reach = next;
    }
    // A match that ends early is a folder that holds `path`.
    reach.iter().skip(1).any(|r| *r)
}

fn name_match(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    let (mut i, mut j) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while j < n.len() {
        if i < p.len() && p[i] == '*' {
            star = Some((i, j));
            i += 1;
        } else if i < p.len() && (p[i] == '?' || p[i] == n[j]) {
            i += 1;
            j += 1;
        } else if let Some((at, taken)) = star {
            star = Some((at, taken + 1));
            i = at + 1;
            j = taken + 1;
        } else {
            return false;
        }
    }
    p[i..].iter().all(|c| *c == '*')
}

// ── Writing ────────────────────────────────────────────────────────────────

/// A style file to start from: every rule with its default level.
pub fn starter(dialect: SqlDialect) -> String {
    let mut out = String::from(
        "# SQLly team style. Commit this file; it applies to every SQL file in this folder and below.\nversion: 1\n",
    );
    if dialect == SqlDialect::AutoDetect {
        out.push_str("# dialect: postgresql\n");
    } else {
        out.push_str(&format!("dialect: {}\n", dialect.as_str()));
    }
    out.push_str(
        "\nformat:\n  preset: default\n  indentWidth: 4\n  maxLineLength: 120\nformatOnSave: false\n\n# off, info, warning or error\nrules:\n",
    );
    for rule in Rule::ALL {
        let level = rule.default_level().map_or("off", Severity::id);
        if *rule == Rule::Naming {
            out.push_str(&format!(
                "  naming:\n    severity: {level}\n    tables: any\n    columns: any\n    aliases: any\n    ctes: any\n    banned-prefixes: []\n"
            ));
        } else {
            out.push_str(&format!("  {}: {level}\n", rule.id()));
        }
    }
    out
}

/// `text` with `rule` set to `level`, everything else (comments too) kept.
/// `None` when the file is laid out in a way this cannot edit safely.
pub fn set_rule_level(text: &str, rule: Rule, level: Option<Severity>) -> Option<String> {
    let mut wanted = StyleFile::parse(text).ok()?;
    wanted.rules.set_level(rule, level);
    let word = level.map_or("off", Severity::id);
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut lines: Vec<String> = text
        .split('\n')
        .map(|l| l.trim_end_matches('\r').to_string())
        .collect();

    let indent = |line: &str| line.len() - line.trim_start_matches(' ').len();
    let blank = |line: &str| {
        let t = line.trim();
        t.is_empty() || t.starts_with('#')
    };
    // `key:` with nothing but a comment after it.
    let opens = |line: &str, key: &str| {
        line.trim_start()
            .strip_prefix(key)
            .and_then(|r| r.strip_prefix(':'))
            .is_some_and(blank)
    };
    let starts = |line: &str, key: &str| {
        line.trim_start()
            .strip_prefix(key)
            .is_some_and(|r| r.starts_with(':'))
    };
    let replace_value = |line: &str, key: &str| -> String {
        let at = line.find(':').map_or(line.len(), |i| i + 1);
        let comment = line[at..].find(" #").map_or("", |i| &line[at + i..]);
        format!("{}{key}: {word}{comment}", " ".repeat(indent(line)))
    };

    let head = lines
        .iter()
        .position(|l| indent(l) == 0 && opens(l, "rules"));
    match head {
        None => {
            while lines.last().is_some_and(|l| l.trim().is_empty()) {
                lines.pop();
            }
            lines.push("rules:".into());
            lines.push(format!("  {}: {word}", rule.id()));
            lines.push(String::new());
        }
        Some(head) => {
            let end = (head + 1..lines.len())
                .find(|&i| !blank(&lines[i]) && indent(&lines[i]) == 0)
                .unwrap_or(lines.len());
            let child = (head + 1..end)
                .find(|&i| !blank(&lines[i]))
                .map_or(2, |i| indent(&lines[i]));
            let own = (head + 1..end)
                .find(|&i| indent(&lines[i]) == child && starts(&lines[i], rule.id()));
            match own {
                None => lines.insert(
                    head + 1,
                    format!("{}{}: {word}", " ".repeat(child), rule.id()),
                ),
                Some(at) if !opens(&lines[at], rule.id()) => {
                    lines[at] = replace_value(&lines[at], rule.id());
                }
                Some(at) => {
                    let stop = (at + 1..end)
                        .find(|&i| !blank(&lines[i]) && indent(&lines[i]) <= child)
                        .unwrap_or(end);
                    match (at + 1..stop).find(|&i| starts(&lines[i], "severity")) {
                        Some(i) => lines[i] = replace_value(&lines[i], "severity"),
                        None => {
                            let deeper = (at + 1..stop)
                                .find(|&i| !blank(&lines[i]))
                                .map_or(child + 2, |i| indent(&lines[i]));
                            lines.insert(at + 1, format!("{}severity: {word}", " ".repeat(deeper)));
                        }
                    }
                }
            }
        }
    }
    let out = lines.join(newline);
    // The edit works on lines, so prove it did what was asked and no more.
    (StyleFile::parse(&out).ok()? == wanted).then_some(out)
}
