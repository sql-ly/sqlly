//! The baseline file: a schema as readable, sorted JSON, so a change to it
//! reads well in a review and writing it twice gives the same bytes.

use serde::{Deserialize, Serialize};
use sqlly_lang::DisplayMessage;
use sqlly_lang::sqlmodel::DatabaseType;

use super::reason;

pub const FORMAT: &str = "sqlly-schema-baseline";
pub const VERSION: u32 = 1;
/// Larger files are not baselines.
pub const MAX_BYTES: u64 = 256 * 1024 * 1024;

/// Said wherever a baseline is saved. SQLly does not look for secrets: a
/// search that misses one would make the file look clean.
pub fn secrets_warning() -> DisplayMessage {
    DisplayMessage::new(
        "workbench.drift.saved_secrets",
        "Check the file before you commit or share it. It holds definitions as the server gives them, so a password written in a routine, view, trigger or table engine setting is in it.",
    )
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineColumn {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    /// Identity, generated and similar clauses, as the engine writes them.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub extra: String,
    /// SQL Server's name of the default. It differs from server to server,
    /// so it is not part of the baseline.
    #[serde(skip)]
    pub default_name: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineObject {
    pub kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub schema: String,
    /// The table an index, constraint or trigger belongs to.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub table: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<BaselineColumn>,
    /// What a text column of a MySQL table gets that names no character set.
    /// Older files lack it. It is not compared.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub default_collation: String,
    /// The statement that creates it, a line each.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub definition: Vec<String>,
    /// It exists, but the login could not read its definition.
    #[serde(default, skip_serializing_if = "is_false")]
    pub unreadable: bool,
}

impl BaselineObject {
    pub fn key(&self) -> (&str, &str, &str, &str) {
        (&self.kind, &self.schema, &self.table, &self.name)
    }

    /// `schema.table.name`, without the parts it has not.
    pub fn full_name(&self) -> String {
        [&self.schema, &self.table, &self.name]
            .into_iter()
            .filter(|part| !part.is_empty())
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(".")
    }

    pub fn text(&self) -> String {
        self.definition.join("\n")
    }

    pub fn set_text(&mut self, text: &str) {
        self.definition = text
            .trim()
            .lines()
            .map(|line| line.trim_end().to_string())
            .collect();
    }
}

/// A kind of object that was not read completely.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unseen {
    pub kind: String,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Baseline {
    pub format: String,
    pub version: u32,
    pub engine: DatabaseType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_version: Option<String>,
    /// Only these schemas were read; empty for all.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub schemas: Vec<String>,
    /// Names (`schema.name`, `*` for any text) left out of every compare.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignore: Vec<String>,
    /// The kinds of objects that were read.
    pub kinds: Vec<String>,
    /// The login could see everything of these kinds. When it is false an
    /// object that is not listed may exist all the same.
    pub complete: bool,
    /// Why not everything was visible.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub incomplete_reason: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unseen: Vec<Unseen>,
    pub objects: Vec<BaselineObject>,
}

#[derive(Debug, thiserror::Error)]
pub enum BaselineError {
    #[error("this is not a SQLly schema baseline: {0}")]
    NotABaseline(String),
    #[error("this baseline has format version {0}. Update SQLly to read it")]
    Newer(u32),
}

impl Baseline {
    pub fn empty(engine: DatabaseType) -> Self {
        Self {
            format: FORMAT.into(),
            version: VERSION,
            engine,
            server_version: None,
            schemas: Vec::new(),
            ignore: Vec::new(),
            kinds: Vec::new(),
            complete: true,
            incomplete_reason: String::new(),
            unseen: Vec::new(),
            objects: Vec::new(),
        }
    }

    pub fn parse(text: &str) -> Result<Self, BaselineError> {
        #[derive(Deserialize)]
        struct Head {
            format: String,
            version: u32,
        }
        let not = |e: serde_json::Error| BaselineError::NotABaseline(e.to_string());
        let text = text.trim_start_matches('\u{feff}');
        // The version decides whether the rest can be understood.
        let head: Head = serde_json::from_str(text).map_err(not)?;
        if head.format != FORMAT {
            return Err(BaselineError::NotABaseline(format!(
                "its format is \"{}\"",
                head.format
            )));
        }
        if head.version > VERSION {
            return Err(BaselineError::Newer(head.version));
        }
        serde_json::from_str(text).map_err(not)
    }

    /// The file's text: sorted, one line end at the end, and without what a
    /// server said about a read that failed.
    pub fn to_text(&self) -> String {
        let mut sorted = self.clone();
        sorted.sort();
        sorted.incomplete_reason = reason::for_file(&sorted.incomplete_reason);
        for unseen in &mut sorted.unseen {
            unseen.reason = reason::for_file(&unseen.reason);
        }
        let mut text = serde_json::to_string_pretty(&sorted).unwrap_or_default();
        text.push('\n');
        text
    }

    pub fn sort(&mut self) {
        self.objects.sort_by(|a, b| a.key().cmp(&b.key()));
        self.unseen.sort_by(|a, b| a.kind.cmp(&b.kind));
        self.kinds.sort();
        self.kinds.dedup();
    }

    /// Whether everything of `kind` was seen.
    pub fn saw_all(&self, kind: &str) -> bool {
        self.complete && self.kinds.iter().any(|k| k == kind) && self.why_unseen(kind).is_none()
    }

    pub fn why_unseen(&self, kind: &str) -> Option<&str> {
        self.unseen
            .iter()
            .find(|u| u.kind == kind)
            .map(|u| u.reason.as_str())
    }

    pub fn is_ignored(&self, object: &BaselineObject) -> bool {
        let full = object.full_name();
        // An ignored table takes its indexes and constraints along.
        let table = (!object.table.is_empty()).then(|| {
            BaselineObject {
                schema: object.schema.clone(),
                name: object.table.clone(),
                ..BaselineObject::default()
            }
            .full_name()
        });
        self.ignore.iter().any(|pattern| {
            matches_glob(pattern, &full)
                || table.as_deref().is_some_and(|t| matches_glob(pattern, t))
        })
    }
}

/// `*` stands for any text; letters match in either case.
pub fn matches_glob(pattern: &str, text: &str) -> bool {
    let (pattern, text) = (pattern.to_lowercase(), text.to_lowercase());
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or("");
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let mut parts: Vec<&str> = parts.collect();
    let Some(last) = parts.pop() else {
        return rest.is_empty();
    };
    for part in parts {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.ends_with(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(name: &str) -> BaselineObject {
        BaselineObject {
            kind: "VIEW".into(),
            schema: "public".into(),
            name: name.into(),
            definition: vec!["CREATE VIEW x AS".into(), "SELECT 1".into()],
            ..BaselineObject::default()
        }
    }

    #[test]
    fn the_file_is_the_same_whatever_the_order() {
        let mut a = Baseline::empty(DatabaseType::Postgres);
        a.objects = vec![object("b"), object("a")];
        let mut b = a.clone();
        b.objects.reverse();
        assert_eq!(a.to_text(), b.to_text());
        assert!(!a.to_text().contains('\r'));
        let read = Baseline::parse(&a.to_text()).unwrap();
        assert_eq!(read.objects[0].name, "a");
        assert_eq!(read.to_text(), a.to_text());
        // Git may have changed the line ends.
        assert!(Baseline::parse(&a.to_text().replace('\n', "\r\n")).is_ok());
    }

    #[test]
    fn a_file_without_a_default_collation_is_read() {
        let table = |collation: &str| BaselineObject {
            kind: "TABLE".into(),
            name: "t".into(),
            default_collation: collation.into(),
            ..BaselineObject::default()
        };
        let mut baseline = Baseline::empty(DatabaseType::MySql);
        baseline.objects = vec![table("")];
        let old = baseline.to_text();
        assert!(!old.contains("default_collation"));
        assert_eq!(Baseline::parse(&old).unwrap(), baseline);
        baseline.objects = vec![table("utf8mb4_bin")];
        assert_eq!(Baseline::parse(&baseline.to_text()).unwrap(), baseline);
    }

    #[test]
    fn other_files_and_newer_ones_are_refused() {
        assert!(matches!(
            Baseline::parse("{\"a\": 1}"),
            Err(BaselineError::NotABaseline(_))
        ));
        let newer = format!("{{\"format\": \"{FORMAT}\", \"version\": 9, \"other\": true}}");
        assert!(matches!(
            Baseline::parse(&newer),
            Err(BaselineError::Newer(9))
        ));
    }

    #[test]
    fn patterns_match_whole_names() {
        assert!(matches_glob("public.tmp_*", "Public.tmp_a"));
        assert!(matches_glob("*_old", "a.b_old"));
        assert!(matches_glob("a*b*c", "a1b2c"));
        assert!(!matches_glob("public.t", "public.tt"));
        assert!(!matches_glob("a*a", "a"));
    }

    #[test]
    fn an_ignored_table_takes_its_indexes_along() {
        let mut baseline = Baseline::empty(DatabaseType::Postgres);
        baseline.ignore = vec!["public.t".into()];
        let index = BaselineObject {
            kind: "INDEX".into(),
            schema: "public".into(),
            table: "t".into(),
            name: "i".into(),
            ..BaselineObject::default()
        };
        assert!(baseline.is_ignored(&index));
        assert!(!baseline.is_ignored(&object("tt")));
    }
}
