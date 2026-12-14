//! DBML recursive-descent parser → canonical model import.
//!
//! Bounded: every rejection carries a line/col diagnostic; unknown
//! constructs are reported, never silently skipped; parse failures never
//! panic (the token stream is finite and every loop has a strict progress
//! guarantee).

use std::collections::{BTreeMap, HashMap};

use sqlly_diagram_model::{
    Area, Column, ColumnId, Constraint, ConstraintId, ConstraintKind, CustomType, CustomTypeKind,
    DefaultExpr, Diagram, DiagramId, Dialect, Entity, EntityId, GenerationKind, LogicalPx,
    NameComparison, Note, NoteStyle, Point, Provenance, Rect, Relationship, RelationshipId,
    RelationshipKind, Rgba8, SchemaId, Size, SourceId, SourceIdentity, TypeId,
};

use crate::dbml::lexer::{Tok, Token, lex};
use crate::dbml::{DBML_EXTENSION_NAMESPACE, DbmlDiagnostic};
use crate::sql::{DiagnosticSeverity, IdSource, canonical_type_name};

/// Hard cap on DBML input accepted by [`import_dbml`] (8 MiB).
pub const DEFAULT_MAX_DBML_BYTES: usize = 8 * 1024 * 1024;

/// Maximum nesting depth for recursive settings / alias resolution.
const MAX_NESTING_DEPTH: u32 = 64;

/// Result of a DBML import.
#[derive(Clone, Debug)]
pub struct DbmlImport {
    /// The assembled model; rejected constructs are absent from here and
    /// present in `diagnostics` instead.
    pub diagram: Diagram,
    /// Every rejection, degradation and deliberate skip, in source order.
    pub diagnostics: Vec<DbmlDiagnostic>,
}

/// Imports DBML into a fresh [`Diagram`].
///
/// `fallback_dialect` is the diagram's dialect when the file declares no
/// `Project`/`database_type`. Identifiers come from `ids`; `source`, when
/// given, is recorded as each entity's `SourceIdentity`.
pub fn import_dbml(
    input: &str,
    fallback_dialect: Dialect,
    diagram_id: DiagramId,
    diagram_name: &str,
    ids: &mut dyn IdSource,
    source: Option<SourceId>,
) -> DbmlImport {
    import_dbml_with_limit(
        input,
        fallback_dialect,
        diagram_id,
        diagram_name,
        ids,
        source,
        DEFAULT_MAX_DBML_BYTES,
    )
}

/// Same as [`import_dbml`] with an explicit byte-size limit.
#[allow(clippy::too_many_arguments)]
pub fn import_dbml_with_limit(
    input: &str,
    fallback_dialect: Dialect,
    diagram_id: DiagramId,
    diagram_name: &str,
    ids: &mut dyn IdSource,
    source: Option<SourceId>,
    max_bytes: usize,
) -> DbmlImport {
    if input.len() > max_bytes {
        return DbmlImport {
            diagram: Diagram::new(diagram_id, diagram_name, fallback_dialect),
            diagnostics: vec![DbmlDiagnostic::new(
                DiagnosticSeverity::Error,
                "dbml_input_too_large",
                format!(
                    "DBML input is {} bytes, over the {}-byte limit; nothing was imported",
                    input.len(),
                    max_bytes
                ),
                1,
                1,
            )],
        };
    }
    let mut p = Parser {
        tokens: lex(input),
        pos: 0,
        depth: 0,
        diagnostics: Vec::new(),
        ids,
        source,
        dialect: fallback_dialect,
        dialect_declared: false,
        diagram: Diagram::new(diagram_id, diagram_name, fallback_dialect),
        tables: Vec::new(),
        table_paths: HashMap::new(),
        aliases: Vec::new(),
        alias_index: HashMap::new(),
        enums: Vec::new(),
        pending_refs: Vec::new(),
        groups: Vec::new(),
        notes: Vec::new(),
        project_name: None,
        project_settings: BTreeMap::new(),
        schema_index: HashMap::new(),
        default_schema_id: None,
        entity_by_qname: HashMap::new(),
        entity_columns: HashMap::new(),
    };
    p.parse_program();
    p.finish()
}

/// Which side of a ref holds the foreign key columns.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum RefOp {
    /// `>` — left side is the child (many-to-one).
    ManyToOne,
    /// `<` — right side is the child (one-to-many).
    OneToMany,
    /// `-` — left side is the child by convention (one-to-one).
    OneToOne,
    /// `<>` — many-to-many; a logical edge, no FK constraint.
    ManyToMany,
}

/// One ref (standalone or inline) awaiting table/column resolution.
struct PendingRef {
    name: Option<String>,
    op: RefOp,
    left: RefSide,
    right: RefSide,
    on_delete: Option<sqlly_diagram_model::ReferentialAction>,
    on_update: Option<sqlly_diagram_model::ReferentialAction>,
    line: u32,
    column: u32,
}

/// A ref endpoint: table path plus columns (1+). For the single-column form
/// `table.column`, the column arrives as the path's last part and is split
/// at resolution time.
#[derive(Clone, Debug)]
struct RefSide {
    table: Vec<String>,
    columns: Vec<String>,
}

struct EnumValue {
    value: String,
    note: Option<String>,
}

struct ParsedEnum {
    schema: Option<String>,
    name: String,
    values: Vec<EnumValue>,
    line: u32,
    column: u32,
}

struct ParsedGroup {
    name: String,
    color: Option<Rgba8>,
    members: Vec<Vec<String>>,
    line: u32,
    column: u32,
}

/// A declared table alias: `Table users as U`.
struct AliasEntry {
    /// The alias as written (preserved for round trips).
    original: String,
    /// The aliased table's name path.
    path: Vec<String>,
}

/// A parsed table; type normalization is deferred to `finish()` so enums
/// declared later in the file still resolve.
struct ParsedTable {
    entity: Entity,
    pk_columns: Vec<sqlly_diagram_model::ColumnId>,
    line: u32,
    column: u32,
}

/// One parsed field/table/ref setting with its source position.
#[derive(Debug)]
enum Setting {
    Pk,
    NotNull,
    Null,
    Unique,
    Increment,
    Default(DefaultExpr),
    Note(String),
    Ref {
        reference: Option<(RefOp, RefSide)>,
        on_delete: Option<sqlly_diagram_model::ReferentialAction>,
        on_update: Option<sqlly_diagram_model::ReferentialAction>,
    },
    DbType(String),
    Delete(Option<sqlly_diagram_model::ReferentialAction>),
    Update(Option<sqlly_diagram_model::ReferentialAction>),
    Color(String),
    Name(String),
    TypeMethod(String),
    Unknown(String),
}

struct PositionedSetting {
    setting: Setting,
    line: u32,
    column: u32,
}

struct Parser<'a, 'src> {
    tokens: Vec<Token<'src>>,
    pos: usize,
    depth: u32,
    diagnostics: Vec<DbmlDiagnostic>,
    ids: &'a mut dyn IdSource,
    source: Option<SourceId>,
    dialect: Dialect,
    dialect_declared: bool,
    diagram: Diagram,
    tables: Vec<ParsedTable>,
    /// Written name path per table (for inline-ref side construction).
    table_paths: HashMap<sqlly_diagram_model::EntityId, Vec<String>>,
    /// alias (lowercase key) → (table name parts as written, original alias).
    aliases: Vec<AliasEntry>,
    /// First-wins index from lowercase alias key → index into `self.aliases`.
    alias_index: HashMap<String, usize>,
    enums: Vec<ParsedEnum>,
    pending_refs: Vec<PendingRef>,
    groups: Vec<ParsedGroup>,
    notes: Vec<String>,
    project_name: Option<String>,
    project_settings: BTreeMap<String, String>,
    /// Populated during `finish()` once the final dialect is known.
    schema_index: HashMap<String, SchemaId>,
    default_schema_id: Option<SchemaId>,
    /// `(folded_schema_name, folded_table_name) -> EntityId` populated in `finish()`.
    entity_by_qname: HashMap<(String, String), EntityId>,
    /// `EntityId -> (folded_column_name -> ColumnId)` populated in `finish()`.
    entity_columns: HashMap<EntityId, HashMap<String, ColumnId>>,
}

impl<'src> Parser<'_, 'src> {
    // ---- token plumbing -------------------------------------------------

    fn peek(&self) -> Option<&Token<'src>> {
        self.tokens.get(self.pos)
    }

    fn peek_n(&self, n: usize) -> Option<&Token<'src>> {
        self.tokens.get(self.pos + n)
    }

    fn next_ref(&mut self) -> Option<&Token<'src>> {
        let pos = self.pos;
        if pos < self.tokens.len() {
            self.pos += 1;
            self.tokens.get(pos)
        } else {
            None
        }
    }

    fn bump(&mut self) {
        self.pos = (self.pos + 1).min(self.tokens.len());
    }

    fn is_kw(&self, keyword: &str) -> bool {
        matches!(
            self.peek(),
            Some(Token { tok: Tok::Word(w, false), .. }) if w.eq_ignore_ascii_case(keyword)
        )
    }

    fn eat_kw(&mut self, keyword: &str) -> bool {
        if self.is_kw(keyword) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn eat(&mut self, tok: &Tok<'_>) -> bool {
        if matches!(self.peek(), Some(Token { tok: t, .. }) if *t == *tok) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn eat_newlines(&mut self) {
        while matches!(
            self.peek(),
            Some(Token {
                tok: Tok::Newline,
                ..
            })
        ) {
            self.bump();
        }
    }

    fn peek_is(&self, tok: &Tok<'_>) -> bool {
        matches!(self.peek(), Some(Token { tok: t, .. }) if *t == *tok)
    }

    fn current_pos(&self, fallback_line: u32, fallback_column: u32) -> (u32, u32) {
        self.peek()
            .map(|t| (t.line, t.column))
            .unwrap_or((fallback_line, fallback_column))
    }

    fn diagnose(
        &mut self,
        severity: DiagnosticSeverity,
        code: &'static str,
        message: impl Into<String>,
        line: u32,
        column: u32,
    ) {
        self.diagnostics
            .push(DbmlDiagnostic::new(severity, code, message, line, column));
    }

    fn next_id(&mut self) -> uuid::Uuid {
        self.ids.next_id()
    }

    /// Fold an identifier under the (final) dialect's identifier policy.
    fn fold(&self, name: &str) -> String {
        self.dialect.identifier_policy().fold(name)
    }

    // ---- program --------------------------------------------------------

    fn parse_program(&mut self) {
        loop {
            self.eat_newlines();
            let Some(token) = self.peek() else {
                break;
            };
            let (line, column) = (token.line, token.column);
            enum TopKind {
                Project,
                Table,
                Ref,
                Enum,
                TableGroup,
                Note,
                Newline,
                Error(String),
                Other(String),
            }
            let kind = match &token.tok {
                Tok::Word(w, _) if w.eq_ignore_ascii_case("project") => TopKind::Project,
                Tok::Word(w, _) if w.eq_ignore_ascii_case("table") => TopKind::Table,
                Tok::Word(w, _) if w.eq_ignore_ascii_case("ref") => TopKind::Ref,
                Tok::Word(w, _) if w.eq_ignore_ascii_case("enum") => TopKind::Enum,
                Tok::Word(w, _) if w.eq_ignore_ascii_case("tablegroup") => TopKind::TableGroup,
                Tok::Word(w, _) if w.eq_ignore_ascii_case("note") => TopKind::Note,
                Tok::Newline => TopKind::Newline,
                Tok::Error(message) => TopKind::Error(message.clone()),
                other => TopKind::Other(format!(
                    "expected Project, Table, Ref, Enum, TableGroup or Note, found {other:?}"
                )),
            };
            match kind {
                TopKind::Project => {
                    self.bump();
                    self.parse_project(line, column);
                }
                TopKind::Table => {
                    self.bump();
                    self.parse_table(line, column);
                }
                TopKind::Ref => {
                    self.bump();
                    self.parse_ref(line, column);
                }
                TopKind::Enum => {
                    self.bump();
                    self.parse_enum(line, column);
                }
                TopKind::TableGroup => {
                    self.bump();
                    self.parse_table_group(line, column);
                }
                TopKind::Note => {
                    self.bump();
                    self.parse_top_note(line, column);
                }
                TopKind::Newline => {
                    self.bump();
                }
                TopKind::Error(message) => {
                    self.diagnose(
                        DiagnosticSeverity::Error,
                        "dbml_parse_error",
                        message,
                        line,
                        column,
                    );
                    self.bump();
                }
                TopKind::Other(message) => {
                    self.diagnose(
                        DiagnosticSeverity::Error,
                        "dbml_parse_error",
                        message,
                        line,
                        column,
                    );
                    self.skip_to_next_item();
                }
            }
        }
    }

    /// Error recovery: skip tokens through the end of the current block or
    /// line, so one bad construct cannot cascade.
    fn skip_to_next_item(&mut self) {
        let mut depth = 0u32;
        while let Some(token) = self.peek() {
            match token.tok {
                Tok::LBrace => {
                    depth += 1;
                    self.bump();
                }
                Tok::RBrace => {
                    self.bump();
                    if depth <= 1 {
                        return;
                    }
                    depth -= 1;
                }
                Tok::Newline if depth == 0 => return,
                _ => self.bump(),
            }
        }
    }

    // ---- Project ---------------------------------------------------------

    fn parse_project(&mut self, line: u32, column: u32) {
        let (tok_line, tok_col) = self.current_pos(line, column);
        let name = match self.next_ref() {
            Some(Token {
                tok: Tok::StringLit(text),
                ..
            }) => text.as_ref().to_owned(),
            Some(Token {
                tok: Tok::Word(text, _) | Tok::Backtick(text),
                ..
            }) => text.as_ref().to_owned(),
            other => {
                let msg = format!("Project expects a quoted name, found {other:?}");
                self.diagnose(
                    DiagnosticSeverity::Error,
                    "dbml_parse_error",
                    msg,
                    tok_line,
                    tok_col,
                );
                self.skip_to_next_item();
                return;
            }
        };
        self.project_name = Some(name);
        let (brace_line, brace_col) = self.current_pos(line, column);
        if !self.eat(&Tok::LBrace) {
            self.diagnose(
                DiagnosticSeverity::Error,
                "dbml_parse_error",
                "Project expects `{` after its name",
                brace_line,
                brace_col,
            );
            self.skip_to_next_item();
            return;
        }
        loop {
            self.eat_newlines();
            let Some(tok_ref) = self.peek() else {
                self.diagnose(
                    DiagnosticSeverity::Error,
                    "dbml_parse_error",
                    "Project block is not closed (`}` missing)",
                    line,
                    column,
                );
                break;
            };
            match &tok_ref.tok {
                Tok::RBrace => {
                    self.bump();
                    break;
                }
                Tok::Word(key, quoted) => {
                    let (kl, kc) = (tok_ref.line, tok_ref.column);
                    let quoted = *quoted;
                    let key_str: &str = key.as_ref();
                    let is_note = !quoted && key_str.eq_ignore_ascii_case("note");
                    let is_db_type = key_str.eq_ignore_ascii_case("database_type");
                    let key_owned = if is_note {
                        "note".to_string()
                    } else if is_db_type {
                        String::new()
                    } else {
                        key_str.to_ascii_lowercase()
                    };
                    let key_raw = key_str.to_owned();
                    self.bump();
                    let (colon_line, colon_col) = self.current_pos(kl, kc);
                    if !self.eat(&Tok::Colon) {
                        self.diagnose(
                            DiagnosticSeverity::Error,
                            "dbml_parse_error",
                            format!("project setting `{key_raw}` expects `:`"),
                            colon_line,
                            colon_col,
                        );
                        continue;
                    }
                    let (val_line, val_col) = self.current_pos(kl, kc);
                    let value = match self.next_ref() {
                        Some(Token {
                            tok:
                                Tok::StringLit(v) | Tok::Word(v, _) | Tok::Backtick(v) | Tok::Number(v),
                            ..
                        }) => v.as_ref().to_owned(),
                        other => {
                            let msg = format!(
                                "project setting `{key_raw}` expects a value, found {other:?}"
                            );
                            self.diagnose(
                                DiagnosticSeverity::Error,
                                "dbml_parse_error",
                                msg,
                                val_line,
                                val_col,
                            );
                            continue;
                        }
                    };
                    if is_db_type && !self.dialect_declared {
                        match dialect_from_dbml(&value) {
                            Some(dialect) => {
                                self.dialect = dialect;
                                self.dialect_declared = true;
                            }
                            None => {
                                self.dialect_declared = true;
                                self.diagnose(
                                    DiagnosticSeverity::Warning,
                                    "dbml_unknown_dialect",
                                    format!(
                                        "database_type `{value}` is not a modeled dialect; using the fallback dialect"
                                    ),
                                    val_line,
                                    val_col,
                                );
                            }
                        }
                    } else {
                        let k = if key_owned.is_empty() {
                            key_raw.to_ascii_lowercase()
                        } else {
                            key_owned
                        };
                        self.project_settings.insert(k, value);
                    }
                }
                Tok::Error(message) => {
                    let (el, ec) = (tok_ref.line, tok_ref.column);
                    let msg = message.clone();
                    self.diagnose(DiagnosticSeverity::Error, "dbml_parse_error", msg, el, ec);
                    self.bump();
                }
                _ => {
                    let (ol, oc) = (tok_ref.line, tok_ref.column);
                    let msg = format!("unexpected {tok_ref:?} in Project block");
                    self.diagnose(DiagnosticSeverity::Error, "dbml_parse_error", msg, ol, oc);
                    self.bump();
                }
            }
        }
    }

    // ---- Table -----------------------------------------------------------

    fn parse_table(&mut self, line: u32, column: u32) {
        let (name_line, name_col) = self.current_pos(line, column);
        let Some(name) = self.parse_qualified_name() else {
            self.diagnose(
                DiagnosticSeverity::Error,
                "dbml_parse_error",
                "Table expects a (schema-qualified) name",
                name_line,
                name_col,
            );
            self.skip_to_next_item();
            return;
        };
        if self.eat_kw("as") {
            let (alias_line, alias_col) = self.current_pos(line, column);
            let alias = match self.next_ref() {
                Some(Token {
                    tok: Tok::Word(alias, _) | Tok::Backtick(alias),
                    ..
                }) => Some(alias.as_ref().to_owned()),
                _ => None,
            };
            if let Some(alias) = alias {
                let key = alias.to_ascii_lowercase();
                let idx = self.aliases.len();
                self.alias_index.entry(key).or_insert(idx);
                self.aliases.push(AliasEntry {
                    original: alias,
                    path: name.clone(),
                });
            } else {
                self.diagnose(
                    DiagnosticSeverity::Error,
                    "dbml_parse_error",
                    "table alias expects a name after `as`",
                    alias_line,
                    alias_col,
                );
            }
        }
        let mut header_note: Option<String> = None;
        if self.peek_is(&Tok::LBracket) {
            let (sl, sc) = self.current_pos(line, column);
            for ps in self.parse_settings_block(sl, sc) {
                match ps.setting {
                    Setting::Note(text) => header_note = Some(text),
                    other => self.diagnose(
                        DiagnosticSeverity::Warning,
                        "dbml_unsupported_setting",
                        format!("table-level setting {other:?} is not supported; dropped with this diagnostic"),
                        ps.line,
                        ps.column,
                    ),
                }
            }
        }
        let (brace_line, brace_col) = self.current_pos(line, column);
        if !self.eat(&Tok::LBrace) {
            self.diagnose(
                DiagnosticSeverity::Error,
                "dbml_parse_error",
                format!(
                    "Table `{}` expects `{{`",
                    name.last().cloned().unwrap_or_default()
                ),
                brace_line,
                brace_col,
            );
            self.skip_to_next_item();
            return;
        }
        self.build_table(name, header_note, line, column);
    }

    /// Parses `name` / `schema.name` / `db.schema.name`.
    fn parse_qualified_name(&mut self) -> Option<Vec<String>> {
        let mut parts = Vec::with_capacity(2);
        while let Some(Token {
            tok: Tok::Word(w, _) | Tok::Backtick(w),
            ..
        }) = self.peek()
        {
            parts.push(w.as_ref().to_owned());
            self.bump();
            if !self.eat(&Tok::Dot) {
                break;
            }
        }
        if parts.is_empty() { None } else { Some(parts) }
    }

    /// `indexes { (col1, col2) [name: '…', unique, pk, type: gin]  email [unique] … }`
    fn parse_indexes_block(
        &mut self,
        entity: &mut Entity,
        pk_columns: &mut Vec<sqlly_diagram_model::ColumnId>,
        col_index: &HashMap<String, ColumnId>,
        line: u32,
        column: u32,
    ) {
        let (brace_line, brace_col) = self.current_pos(line, column);
        if !self.eat(&Tok::LBrace) {
            self.diagnose(
                DiagnosticSeverity::Error,
                "dbml_parse_error",
                format!("`indexes` in `{}` expects `{{`", entity.name),
                brace_line,
                brace_col,
            );
            self.skip_to_next_item();
            return;
        }
        loop {
            self.eat_newlines();
            let Some(tok_ref) = self.peek() else {
                self.diagnose(
                    DiagnosticSeverity::Error,
                    "dbml_parse_error",
                    "indexes block is not closed (`}` missing)",
                    line,
                    column,
                );
                break;
            };
            let (entry_line, entry_col) = (tok_ref.line, tok_ref.column);
            match &tok_ref.tok {
                Tok::RBrace => {
                    self.bump();
                    break;
                }
                Tok::LParen => {
                    self.bump();
                    let mut keys: Vec<(String, bool)> = Vec::new();
                    while let Some(next_tok) = self.next_ref() {
                        match &next_tok.tok {
                            Tok::Word(w, _) => keys.push((w.as_ref().to_owned(), false)),
                            Tok::Backtick(expr) => keys.push((expr.as_ref().to_owned(), true)),
                            Tok::RParen | Tok::Newline => break,
                            Tok::Comma => {}
                            Tok::Error(message) => {
                                let (el, ec) = (next_tok.line, next_tok.column);
                                let msg = message.clone();
                                self.diagnose(
                                    DiagnosticSeverity::Error,
                                    "dbml_parse_error",
                                    msg,
                                    el,
                                    ec,
                                );
                            }
                            _ => {
                                let (ol, oc) = (next_tok.line, next_tok.column);
                                let msg = format!(
                                    "index key list expects column names, found {next_tok:?}"
                                );
                                self.diagnose(
                                    DiagnosticSeverity::Error,
                                    "dbml_parse_error",
                                    msg,
                                    ol,
                                    oc,
                                );
                                break;
                            }
                        }
                    }
                    self.finish_index_entry(
                        entity, pk_columns, col_index, keys, entry_line, entry_col,
                    );
                    self.eat(&Tok::Comma);
                }
                Tok::Word(w, _) => {
                    let keys = vec![(w.as_ref().to_owned(), false)];
                    self.bump();
                    self.finish_index_entry(
                        entity, pk_columns, col_index, keys, entry_line, entry_col,
                    );
                    self.eat(&Tok::Comma);
                }
                Tok::Backtick(expr) => {
                    let keys = vec![(expr.as_ref().to_owned(), true)];
                    self.bump();
                    self.finish_index_entry(
                        entity, pk_columns, col_index, keys, entry_line, entry_col,
                    );
                    self.eat(&Tok::Comma);
                }
                Tok::Error(message) => {
                    let msg = message.clone();
                    self.diagnose(
                        DiagnosticSeverity::Error,
                        "dbml_parse_error",
                        msg,
                        entry_line,
                        entry_col,
                    );
                    self.bump();
                }
                _ => {
                    let msg = format!("unexpected {tok_ref:?} in indexes block");
                    self.diagnose(
                        DiagnosticSeverity::Error,
                        "dbml_parse_error",
                        msg,
                        entry_line,
                        entry_col,
                    );
                    self.bump();
                }
            }
        }
    }

    fn finish_index_entry(
        &mut self,
        entity: &mut Entity,
        pk_columns: &mut Vec<sqlly_diagram_model::ColumnId>,
        col_index: &HashMap<String, ColumnId>,
        keys: Vec<(String, bool)>,
        entry_line: u32,
        entry_col: u32,
    ) {
        let mut name = None;
        let mut unique = false;
        let mut is_pk = false;
        let mut method = None;
        if self.peek_is(&Tok::LBracket) {
            let (sl, sc) = self.current_pos(entry_line, entry_col);
            for ps in self.parse_settings_block(sl, sc) {
                match ps.setting {
                    Setting::Pk => is_pk = true,
                    Setting::Unique => unique = true,
                    Setting::Name(value) => name = Some(value),
                    Setting::TypeMethod(value) => method = Some(value),
                    other => self.diagnose(
                        DiagnosticSeverity::Warning,
                        "dbml_unsupported_setting",
                        format!("index setting {other:?} is not supported; dropped"),
                        ps.line,
                        ps.column,
                    ),
                }
            }
        }
        let policy = self.dialect.identifier_policy();
        if is_pk {
            let mut resolved = Vec::with_capacity(keys.len());
            for (key, is_expr) in &keys {
                if *is_expr {
                    self.diagnose(
                        DiagnosticSeverity::Error,
                        "dbml_unsupported_construct",
                        format!(
                            "primary key on `{}` cannot use expression `{key}`",
                            entity.name
                        ),
                        entry_line,
                        entry_col,
                    );
                    return;
                }
                match col_index.get(policy.fold_cow(key).as_ref()).copied() {
                    Some(cid) => resolved.push(cid),
                    None => {
                        self.diagnose(
                            DiagnosticSeverity::Error,
                            "dbml_unresolved_reference",
                            format!(
                                "primary key on `{}` references column `{key}` which does not exist (fields must precede the indexes block)",
                                entity.name
                            ),
                            entry_line,
                            entry_col,
                        );
                        return;
                    }
                }
            }
            if !resolved.is_empty() {
                if name.is_some() {
                    pk_columns.clear();
                    let id = ConstraintId::from(self.next_id());
                    entity.constraints.insert(
                        id,
                        Constraint {
                            id,
                            kind: ConstraintKind::PrimaryKey,
                            columns: resolved,
                            name,
                            expression: None,
                            enforcement: sqlly_diagram_model::EnforcementMeta::default(),
                        },
                    );
                } else {
                    for cid in resolved {
                        if !pk_columns.contains(&cid) {
                            pk_columns.push(cid);
                        }
                    }
                }
            }
            return;
        }
        self.add_dbml_index(
            entity, col_index, keys, name, unique, method, entry_line, entry_col,
        );
    }

    /// Creates one index record from a parsed `indexes` entry.
    #[allow(clippy::too_many_arguments)]
    fn add_dbml_index(
        &mut self,
        entity: &mut Entity,
        col_index: &HashMap<String, ColumnId>,
        keys: Vec<(String, bool)>,
        name: Option<String>,
        unique: bool,
        method: Option<String>,
        line: u32,
        column: u32,
    ) {
        let policy = self.dialect.identifier_policy();
        let mut resolved = Vec::with_capacity(keys.len());
        for (key, is_expr) in &keys {
            if *is_expr {
                if let Some(cid) = col_index.get(policy.fold_cow(key).as_ref()).copied() {
                    resolved.push(sqlly_diagram_model::IndexKey {
                        column: Some(cid),
                        direction: None,
                        expression: None,
                    });
                } else {
                    resolved.push(sqlly_diagram_model::IndexKey {
                        column: None,
                        direction: None,
                        expression: Some(key.clone()),
                    });
                }
                continue;
            }
            match col_index.get(policy.fold_cow(key).as_ref()).copied() {
                Some(cid) => resolved.push(sqlly_diagram_model::IndexKey {
                    column: Some(cid),
                    direction: None,
                    expression: None,
                }),
                None => {
                    self.diagnose(
                        DiagnosticSeverity::Error,
                        "dbml_unresolved_reference",
                        format!(
                            "index on `{}` references column `{key}` which does not exist (fields must precede the indexes block)",
                            entity.name
                        ),
                        line,
                        column,
                    );
                    return;
                }
            }
        }
        let name =
            name.unwrap_or_else(|| format!("idx_{}_{}", entity.name, entity.indexes.len() + 1));
        let id = sqlly_diagram_model::IndexId::from(self.next_id());
        entity.indexes.insert(
            id,
            sqlly_diagram_model::Index {
                id,
                name,
                method,
                keys: resolved,
                includes: Vec::new(),
                predicate: None,
                unique,
                vendor_properties: BTreeMap::new(),
            },
        );
    }

    fn build_table(
        &mut self,
        name: Vec<String>,
        header_note: Option<String>,
        line: u32,
        column: u32,
    ) {
        let entity_id = EntityId::from(self.next_id());
        let mut entity = Entity {
            id: entity_id,
            schema: SchemaId::NIL, // assigned in finish()
            kind: sqlly_diagram_model::EntityKind::Table,
            name: name.last().cloned().unwrap_or_default(),
            columns: Vec::new(),
            column_data: BTreeMap::new(),
            constraints: BTreeMap::new(),
            indexes: BTreeMap::new(),
            comment: header_note,
            definition: None,
            source_identity: None,
        };
        self.table_paths.insert(entity_id, name);
        let mut pk_columns = Vec::new();
        let mut col_index: HashMap<String, ColumnId> = HashMap::new();

        loop {
            let Some(tok_ref) = self.peek() else {
                self.diagnose(
                    DiagnosticSeverity::Error,
                    "dbml_parse_error",
                    format!("Table `{}` is not closed (`}}` missing)", entity.name),
                    line,
                    column,
                );
                break;
            };
            let (tl, tc) = (tok_ref.line, tok_ref.column);
            match &tok_ref.tok {
                Tok::RBrace => {
                    self.bump();
                    break;
                }
                Tok::Newline => {
                    self.bump();
                }
                Tok::Error(message) => {
                    let msg = message.clone();
                    self.diagnose(DiagnosticSeverity::Error, "dbml_parse_error", msg, tl, tc);
                    self.bump();
                }
                Tok::Word(w, _) if w.eq_ignore_ascii_case("note") => {
                    self.bump();
                    let (cl, cc) = self.current_pos(tl, tc);
                    if self.eat(&Tok::Colon) {
                        let (vl, vc) = self.current_pos(tl, tc);
                        match self.next_ref() {
                            Some(Token {
                                tok: Tok::StringLit(text),
                                ..
                            }) => {
                                entity.comment = Some(text.as_ref().to_owned());
                            }
                            other => {
                                let msg = format!("table note expects a string, found {other:?}");
                                self.diagnose(
                                    DiagnosticSeverity::Error,
                                    "dbml_parse_error",
                                    msg,
                                    vl,
                                    vc,
                                );
                            }
                        }
                    } else {
                        self.diagnose(
                            DiagnosticSeverity::Error,
                            "dbml_parse_error",
                            "table note expects `Note: 'text'`",
                            cl,
                            cc,
                        );
                    }
                    self.eat(&Tok::Comma);
                }
                Tok::Word(w, _) if w.eq_ignore_ascii_case("indexes") => {
                    self.bump();
                    self.parse_indexes_block(&mut entity, &mut pk_columns, &col_index, tl, tc);
                }
                Tok::Word(field_name, _) | Tok::Backtick(field_name) => {
                    let field_name = field_name.as_ref().to_owned();
                    self.bump();
                    self.parse_field(
                        &mut entity,
                        &mut pk_columns,
                        &mut col_index,
                        field_name,
                        tl,
                        tc,
                    );
                }
                _ => {
                    let msg = format!("unexpected {tok_ref:?} in Table block");
                    self.diagnose(DiagnosticSeverity::Error, "dbml_parse_error", msg, tl, tc);
                    self.bump();
                }
            }
        }

        self.tables.push(ParsedTable {
            entity,
            pk_columns,
            line,
            column,
        });
    }

    #[allow(clippy::too_many_lines)]
    fn parse_field(
        &mut self,
        entity: &mut Entity,
        pk_columns: &mut Vec<sqlly_diagram_model::ColumnId>,
        col_index: &mut HashMap<String, ColumnId>,
        field_name: String,
        line: u32,
        column: u32,
    ) {
        let type_text = self.parse_type_text();
        if type_text.is_empty() {
            if field_name.eq_ignore_ascii_case("ref") {
                self.diagnose(
                    DiagnosticSeverity::Error,
                    "dbml_unsupported_construct",
                    "Ref statements must be written at the top level, not inside a Table block",
                    line,
                    column,
                );
            } else {
                let (tl, tc) = self.current_pos(line, column);
                self.diagnose(
                    DiagnosticSeverity::Error,
                    "dbml_parse_error",
                    format!("field `{field_name}` expects a type"),
                    tl,
                    tc,
                );
            }
            // Skip to the end of the line so the table's other fields parse.
            while let Some(token) = self.peek() {
                match token.tok {
                    Tok::Newline => break,
                    _ => self.bump(),
                }
            }
            return;
        }
        let settings = if self.peek_is(&Tok::LBracket) {
            let (sl, sc) = self.current_pos(line, column);
            self.parse_settings_block(sl, sc)
        } else {
            Vec::new()
        };
        self.eat(&Tok::Comma);

        let folded_field = self.fold(&field_name);
        if col_index.contains_key(&folded_field) {
            self.diagnose(
                DiagnosticSeverity::Error,
                "dbml_duplicate_field",
                format!(
                    "field `{field_name}` is declared twice in `{}`; the second declaration was dropped",
                    entity.name
                ),
                line,
                column,
            );
            return;
        }

        let mut col = Column {
            id: sqlly_diagram_model::ColumnId::from(self.next_id()),
            name: field_name.clone(),
            ordinal: entity.columns.len() as u32,
            normalized_type: String::new(),
            raw_type: type_text,
            length: None,
            precision: None,
            scale: None,
            nullable: true,
            default: None,
            generation: None,
            collation: None,
            comment: None,
        };
        let mut is_unique = false;
        let mut created_ref: Option<usize> = None;
        let mut on_delete = None;
        let mut on_update = None;
        for ps in settings {
            let (sl, sc) = (ps.line, ps.column);
            match ps.setting {
                Setting::Pk => pk_columns.push(col.id),
                Setting::NotNull => col.nullable = false,
                Setting::Null => col.nullable = true,
                Setting::Unique => is_unique = true,
                Setting::Increment => col.generation = Some(GenerationKind::Identity),
                Setting::Default(expr) => col.default = Some(expr),
                Setting::Note(text) => col.comment = Some(text),
                Setting::Ref {
                    reference,
                    on_delete: ref_delete,
                    on_update: ref_update,
                } => {
                    if let Some((op, side)) = reference {
                        let this_side = RefSide {
                            table: self.table_path_of(entity),
                            columns: vec![field_name.clone()],
                        };
                        created_ref = Some(self.pending_refs.len());
                        self.pending_refs.push(PendingRef {
                            name: None,
                            op,
                            left: this_side,
                            right: side,
                            on_delete: ref_delete,
                            on_update: ref_update,
                            line: sl,
                            column: sc,
                        });
                    }
                }
                Setting::DbType(db_type) => {
                    col.raw_type = db_type;
                }
                Setting::Delete(action) => on_delete = action,
                Setting::Update(action) => on_update = action,
                Setting::Color(value) => {
                    self.diagnose(
                        DiagnosticSeverity::Warning,
                        "dbml_unsupported_setting",
                        format!("field-level color `{value}` is not supported; dropped"),
                        sl,
                        sc,
                    );
                }
                Setting::Name(value) | Setting::TypeMethod(value) => {
                    self.diagnose(
                        DiagnosticSeverity::Warning,
                        "dbml_unsupported_setting",
                        format!(
                            "field setting `{value}` is only meaningful on index entries; dropped"
                        ),
                        sl,
                        sc,
                    );
                }
                Setting::Unknown(key) => {
                    self.diagnose(
                        DiagnosticSeverity::Warning,
                        "dbml_unsupported_setting",
                        format!(
                            "field setting `{key}` is not supported; dropped with this diagnostic"
                        ),
                        sl,
                        sc,
                    );
                }
            }
        }
        if let Some(index) = created_ref
            && let Some(pending) = self.pending_refs.get_mut(index)
        {
            if pending.on_delete.is_none() {
                pending.on_delete = on_delete;
            }
            if pending.on_update.is_none() {
                pending.on_update = on_update;
            }
        }
        if is_unique {
            let id = ConstraintId::from(self.next_id());
            entity.constraints.insert(
                id,
                Constraint {
                    id,
                    kind: ConstraintKind::Unique,
                    columns: vec![col.id],
                    name: None,
                    expression: None,
                    enforcement: sqlly_diagram_model::EnforcementMeta::default(),
                },
            );
        }
        col_index.insert(folded_field, col.id);
        entity.columns.push(col.id);
        entity.column_data.insert(col.id, col);
    }

    /// The full name path of an entity as written (for inline-ref sides).
    fn table_path_of(&self, entity: &Entity) -> Vec<String> {
        self.table_paths
            .get(&entity.id)
            .cloned()
            .unwrap_or_else(|| vec![entity.name.clone()])
    }

    /// Field type text: words/numbers/paren groups until a line end, `,`,
    /// `[` or `}`. Commas inside the paren group belong to the type.
    fn parse_type_text(&mut self) -> String {
        let mut text = String::new();
        let mut depth = 0u32;
        while let Some(token) = self.peek() {
            match &token.tok {
                Tok::Word(w, _) | Tok::Number(w) => {
                    if !text.is_empty() && !text.ends_with('(') && depth == 0 {
                        text.push(' ');
                    }
                    text.push_str(w);
                    self.bump();
                }
                Tok::Dot => {
                    text.push('.');
                    self.bump();
                }
                Tok::LParen => {
                    depth += 1;
                    text.push('(');
                    self.bump();
                }
                Tok::Comma if depth > 0 => {
                    text.push(',');
                    self.bump();
                }
                Tok::RParen => {
                    depth = depth.saturating_sub(1);
                    text.push(')');
                    self.bump();
                    if depth == 0 {
                        break;
                    }
                }
                Tok::Dash if text.is_empty() => {
                    text.push('-');
                    self.bump();
                }
                _ => break,
            }
        }
        text
    }

    fn parse_settings_block(&mut self, line: u32, column: u32) -> Vec<PositionedSetting> {
        let mut settings = Vec::new();
        if !self.eat(&Tok::LBracket) {
            return settings;
        }
        if self.depth >= MAX_NESTING_DEPTH {
            self.diagnose(
                DiagnosticSeverity::Error,
                "dbml_parse_error",
                format!("settings nesting depth exceeds limit ({MAX_NESTING_DEPTH})"),
                line,
                column,
            );
            let mut brackets = 1u32;
            while let Some(tok) = self.peek() {
                match tok.tok {
                    Tok::LBracket => {
                        brackets += 1;
                        self.bump();
                    }
                    Tok::RBracket => {
                        self.bump();
                        brackets -= 1;
                        if brackets == 0 {
                            break;
                        }
                    }
                    Tok::Newline => break,
                    _ => self.bump(),
                }
            }
            return settings;
        }
        self.depth += 1;
        loop {
            let Some(tok_ref) = self.peek() else {
                self.diagnose(
                    DiagnosticSeverity::Error,
                    "dbml_parse_error",
                    "settings list is not closed (`]` missing)",
                    line,
                    column,
                );
                break;
            };
            let (wl, wc) = (tok_ref.line, tok_ref.column);
            match &tok_ref.tok {
                Tok::RBracket => {
                    self.bump();
                    break;
                }
                Tok::Comma | Tok::Newline => {
                    self.bump();
                }
                Tok::Word(w, _) => {
                    enum Kw {
                        Pk,
                        Primary,
                        Not,
                        Null,
                        Unique,
                        Increment,
                        Default,
                        Note,
                        Ref,
                        DbType,
                        HeaderComment,
                        Delete,
                        Update,
                        Color,
                        Name,
                        Type,
                        Unknown(String),
                    }
                    let kw = if w.eq_ignore_ascii_case("pk") {
                        Kw::Pk
                    } else if w.eq_ignore_ascii_case("primary") {
                        Kw::Primary
                    } else if w.eq_ignore_ascii_case("not") {
                        Kw::Not
                    } else if w.eq_ignore_ascii_case("null") {
                        Kw::Null
                    } else if w.eq_ignore_ascii_case("unique") {
                        Kw::Unique
                    } else if w.eq_ignore_ascii_case("increment") {
                        Kw::Increment
                    } else if w.eq_ignore_ascii_case("default") {
                        Kw::Default
                    } else if w.eq_ignore_ascii_case("note") {
                        Kw::Note
                    } else if w.eq_ignore_ascii_case("ref") {
                        Kw::Ref
                    } else if w.eq_ignore_ascii_case("db_type") {
                        Kw::DbType
                    } else if w.eq_ignore_ascii_case("headercomment") {
                        Kw::HeaderComment
                    } else if w.eq_ignore_ascii_case("delete") {
                        Kw::Delete
                    } else if w.eq_ignore_ascii_case("update") {
                        Kw::Update
                    } else if w.eq_ignore_ascii_case("color") {
                        Kw::Color
                    } else if w.eq_ignore_ascii_case("name") {
                        Kw::Name
                    } else if w.eq_ignore_ascii_case("type") {
                        Kw::Type
                    } else {
                        Kw::Unknown(w.as_ref().to_owned())
                    };
                    self.bump();
                    let push = |settings: &mut Vec<PositionedSetting>, setting: Setting| {
                        settings.push(PositionedSetting {
                            setting,
                            line: wl,
                            column: wc,
                        });
                    };
                    match kw {
                        Kw::Pk => push(&mut settings, Setting::Pk),
                        Kw::Primary => {
                            self.eat_kw("key");
                            push(&mut settings, Setting::Pk);
                        }
                        Kw::Not => {
                            self.eat_kw("null");
                            push(&mut settings, Setting::NotNull);
                        }
                        Kw::Null => push(&mut settings, Setting::Null),
                        Kw::Unique => push(&mut settings, Setting::Unique),
                        Kw::Increment => push(&mut settings, Setting::Increment),
                        Kw::Default => {
                            self.eat(&Tok::Colon);
                            let expr = self.parse_default_expr();
                            push(&mut settings, Setting::Default(expr));
                        }
                        Kw::Note => {
                            self.eat(&Tok::Colon);
                            let (vl, vc) = self.current_pos(wl, wc);
                            let note = match self.next_ref() {
                                Some(Token {
                                    tok: Tok::StringLit(v),
                                    ..
                                }) => v.as_ref().to_owned(),
                                other => {
                                    let msg =
                                        format!("note setting expects a string, found {other:?}");
                                    self.diagnose(
                                        DiagnosticSeverity::Error,
                                        "dbml_parse_error",
                                        msg,
                                        vl,
                                        vc,
                                    );
                                    String::new()
                                }
                            };
                            push(&mut settings, Setting::Note(note));
                        }
                        Kw::Ref => {
                            self.eat(&Tok::Colon);
                            let (rl, rc) = self.current_pos(wl, wc);
                            let reference = self.parse_inline_ref(rl, rc);
                            let mut on_delete = None;
                            let mut on_update = None;
                            if reference.is_some() && self.peek_is(&Tok::LBracket) {
                                let (nl, nc) = self.current_pos(wl, wc);
                                for nested in self.parse_settings_block(nl, nc) {
                                    match nested.setting {
                                        Setting::Delete(action) => on_delete = action,
                                        Setting::Update(action) => on_update = action,
                                        other => self.diagnose(
                                            DiagnosticSeverity::Warning,
                                            "dbml_unsupported_setting",
                                            format!(
                                                "only `delete:`/`update:` are supported in a nested ref list; {other:?} dropped"
                                            ),
                                            nested.line,
                                            nested.column,
                                        ),
                                    }
                                }
                            }
                            push(
                                &mut settings,
                                Setting::Ref {
                                    reference,
                                    on_delete,
                                    on_update,
                                },
                            );
                        }
                        Kw::DbType => {
                            self.eat(&Tok::Colon);
                            let text = self.parse_type_text();
                            push(&mut settings, Setting::DbType(text));
                        }
                        Kw::HeaderComment => {
                            self.eat(&Tok::Colon);
                            let note = match self.next_ref() {
                                Some(Token {
                                    tok: Tok::StringLit(v),
                                    ..
                                }) => v.as_ref().to_owned(),
                                _ => String::new(),
                            };
                            push(&mut settings, Setting::Note(note));
                        }
                        Kw::Delete => {
                            self.eat(&Tok::Colon);
                            let (al, ac) = self.current_pos(wl, wc);
                            let action = self.parse_action(al, ac);
                            push(&mut settings, Setting::Delete(action));
                        }
                        Kw::Update => {
                            self.eat(&Tok::Colon);
                            let (al, ac) = self.current_pos(wl, wc);
                            let action = self.parse_action(al, ac);
                            push(&mut settings, Setting::Update(action));
                        }
                        Kw::Color => {
                            self.eat(&Tok::Colon);
                            let value = match self.next_ref() {
                                Some(Token {
                                    tok: Tok::StringLit(v) | Tok::Word(v, _) | Tok::Backtick(v),
                                    ..
                                }) => v.as_ref().to_owned(),
                                _ => String::new(),
                            };
                            push(&mut settings, Setting::Color(value));
                        }
                        Kw::Name => {
                            self.eat(&Tok::Colon);
                            let value = match self.next_ref() {
                                Some(Token {
                                    tok: Tok::StringLit(v) | Tok::Word(v, _) | Tok::Backtick(v),
                                    ..
                                }) => v.as_ref().to_owned(),
                                _ => String::new(),
                            };
                            push(&mut settings, Setting::Name(value));
                        }
                        Kw::Type => {
                            self.eat(&Tok::Colon);
                            let method = self.parse_type_text();
                            push(&mut settings, Setting::TypeMethod(method));
                        }
                        Kw::Unknown(unknown) => {
                            if self.eat(&Tok::Colon) {
                                let _ = self.parse_default_expr();
                            }
                            push(&mut settings, Setting::Unknown(unknown));
                        }
                    }
                }
                Tok::Error(message) => {
                    let msg = message.clone();
                    self.diagnose(DiagnosticSeverity::Error, "dbml_parse_error", msg, wl, wc);
                    self.bump();
                }
                _ => {
                    let msg = format!("unexpected {tok_ref:?} in settings list");
                    self.diagnose(DiagnosticSeverity::Error, "dbml_parse_error", msg, wl, wc);
                    self.bump();
                }
            }
        }
        self.depth -= 1;
        settings
    }

    /// A settings value: literal or expression text until `,` / `]` at paren
    /// depth 0. Backtick-quoted expressions (`` `now()` ``, `` `a + b` ``) are
    /// always preserved verbatim as [`DefaultExpr::Expression`].
    fn parse_default_expr(&mut self) -> DefaultExpr {
        if let Some(Token {
            tok: Tok::Backtick(expr),
            ..
        }) = self.peek()
        {
            let expr = expr.as_ref().to_owned();
            self.bump();
            return DefaultExpr::Expression(expr);
        }
        let mut text = String::new();
        let mut depth = 0u32;
        let mut any = false;
        let mut saw_word_or_paren = false;
        while let Some(token) = self.peek() {
            match &token.tok {
                Tok::StringLit(value) if depth == 0 && !any => {
                    any = true;
                    text.push('\'');
                    if value.contains('\'') {
                        for ch in value.chars() {
                            if ch == '\'' {
                                text.push_str("''");
                            } else {
                                text.push(ch);
                            }
                        }
                    } else {
                        text.push_str(value);
                    }
                    text.push('\'');
                    self.bump();
                }
                Tok::Backtick(expr) => {
                    any = true;
                    saw_word_or_paren = true;
                    if !text.is_empty() && !text.ends_with('(') && !text.ends_with('-') {
                        text.push(' ');
                    }
                    text.push_str(expr);
                    self.bump();
                }
                Tok::Comma | Tok::RBracket | Tok::Newline if depth == 0 => break,
                Tok::LParen => {
                    depth += 1;
                    any = true;
                    saw_word_or_paren = true;
                    text.push('(');
                    self.bump();
                }
                Tok::RParen => {
                    depth = depth.saturating_sub(1);
                    any = true;
                    saw_word_or_paren = true;
                    text.push(')');
                    self.bump();
                }
                Tok::Word(w, _) => {
                    any = true;
                    if !(w.eq_ignore_ascii_case("true")
                        || w.eq_ignore_ascii_case("false")
                        || w.eq_ignore_ascii_case("null"))
                    {
                        saw_word_or_paren = true;
                    }
                    if !text.is_empty() && !text.ends_with('(') && !text.ends_with('-') {
                        text.push(' ');
                    }
                    text.push_str(w);
                    self.bump();
                }
                Tok::Number(w) => {
                    any = true;
                    if !text.is_empty() && !text.ends_with('(') && !text.ends_with('-') {
                        text.push(' ');
                    }
                    text.push_str(w);
                    self.bump();
                }
                Tok::Dash => {
                    any = true;
                    if !text.is_empty() && !text.ends_with('(') && !text.ends_with('-') {
                        text.push(' ');
                    }
                    text.push('-');
                    self.bump();
                }
                _ => break,
            }
        }
        if !any {
            return DefaultExpr::Literal("NULL".to_string());
        }
        if !saw_word_or_paren {
            return DefaultExpr::Literal(text);
        }
        DefaultExpr::Expression(text)
    }

    /// Parses the `op side` half of an inline ref.
    fn parse_inline_ref(&mut self, line: u32, column: u32) -> Option<(RefOp, RefSide)> {
        let (ol, oc) = self.current_pos(line, column);
        let op = match self.peek().map(|t| (&t.tok, t.spaced)) {
            Some((Tok::Lt, _)) => {
                self.bump();
                if matches!(
                    self.peek().map(|t| (&t.tok, t.spaced)),
                    Some((Tok::Gt, false))
                ) {
                    self.bump();
                    RefOp::ManyToMany
                } else {
                    RefOp::OneToMany
                }
            }
            Some((Tok::Gt, _)) => {
                self.bump();
                RefOp::ManyToOne
            }
            Some((Tok::Dash, _)) => {
                self.bump();
                RefOp::OneToOne
            }
            other => {
                let msg = format!(
                    "inline ref expects an operator (`>`, `<`, `-`, `<>`), found {other:?}"
                );
                self.diagnose(DiagnosticSeverity::Error, "dbml_parse_error", msg, ol, oc);
                return None;
            }
        };
        let side = self.parse_ref_side()?;
        Some((op, side))
    }

    /// `table.column` / `schema.table.column` / `table.(a, b)` — the column
    /// stays the path's last part unless an explicit paren list follows.
    fn parse_ref_side(&mut self) -> Option<RefSide> {
        let table = self.parse_qualified_name()?;
        let mut columns = Vec::new();
        if self.eat(&Tok::LParen) {
            loop {
                match self.next_ref() {
                    Some(Token {
                        tok: Tok::Word(w, _) | Tok::Backtick(w),
                        ..
                    }) => columns.push(w.as_ref().to_owned()),
                    Some(Token {
                        tok: Tok::RParen, ..
                    }) => break,
                    _ => break,
                }
                if !self.eat(&Tok::Comma) {
                    if let Some(Token {
                        tok: Tok::RParen, ..
                    }) = self.peek()
                    {
                        self.bump();
                    }
                    break;
                }
            }
        }
        Some(RefSide { table, columns })
    }

    fn parse_action(
        &mut self,
        line: u32,
        column: u32,
    ) -> Option<sqlly_diagram_model::ReferentialAction> {
        use sqlly_diagram_model::ReferentialAction as RA;
        let (al, ac) = self.current_pos(line, column);
        enum ActionHead {
            Cascade,
            Restrict,
            No,
            Set,
            Unknown(String),
            Missing,
        }
        let head = match self.next_ref() {
            Some(Token {
                tok: Tok::Word(w, _),
                ..
            }) => {
                if w.eq_ignore_ascii_case("cascade") {
                    ActionHead::Cascade
                } else if w.eq_ignore_ascii_case("restrict") {
                    ActionHead::Restrict
                } else if w.eq_ignore_ascii_case("no") {
                    ActionHead::No
                } else if w.eq_ignore_ascii_case("set") {
                    ActionHead::Set
                } else {
                    ActionHead::Unknown(w.to_ascii_lowercase())
                }
            }
            _ => ActionHead::Missing,
        };
        match head {
            ActionHead::Cascade => Some(RA::Cascade),
            ActionHead::Restrict => Some(RA::Restrict),
            ActionHead::No => {
                self.eat_kw("action");
                Some(RA::NoAction)
            }
            ActionHead::Set => {
                if self.eat_kw("null") {
                    Some(RA::SetNull)
                } else if self.eat_kw("default") {
                    Some(RA::SetDefault)
                } else {
                    let (sl, sc) = self.current_pos(al, ac);
                    self.diagnose(
                        DiagnosticSeverity::Error,
                        "dbml_parse_error",
                        "referential action `set` expects `null` or `default`",
                        sl,
                        sc,
                    );
                    None
                }
            }
            ActionHead::Unknown(other) => {
                self.diagnose(
                    DiagnosticSeverity::Error,
                    "dbml_parse_error",
                    format!("unknown referential action `{other}`"),
                    al,
                    ac,
                );
                None
            }
            ActionHead::Missing => {
                self.diagnose(
                    DiagnosticSeverity::Error,
                    "dbml_parse_error",
                    "referential action expects `cascade`, `restrict`, `no action`, `set null` or `set default`",
                    al,
                    ac,
                );
                None
            }
        }
    }

    // ---- Ref / Enum / TableGroup / Note -----------------------------------

    fn parse_ref(&mut self, line: u32, column: u32) {
        if self.peek_is(&Tok::LBrace) {
            let (bl, bc) = self.current_pos(line, column);
            self.diagnose(
                DiagnosticSeverity::Error,
                "dbml_unsupported_construct",
                "legacy Ref block syntax is not supported; use one Ref statement per relation",
                bl,
                bc,
            );
            self.skip_to_next_item();
            return;
        }
        let mut name: Option<String> = None;
        if let Some(Token {
            tok: Tok::Word(w, _) | Tok::Backtick(w),
            ..
        }) = self.peek()
        {
            if self.peek_n(1).map(|t| &t.tok) == Some(&Tok::Colon) {
                name = Some(w.as_ref().to_owned());
                self.bump();
                self.bump();
            }
        } else if self.peek_is(&Tok::Colon) {
            self.bump();
        }
        let (ll, lc) = self.current_pos(line, column);
        let Some(left) = self.parse_ref_side() else {
            self.diagnose(
                DiagnosticSeverity::Error,
                "dbml_parse_error",
                "Ref expects `<table>.<column>` on the left side",
                ll,
                lc,
            );
            self.skip_to_next_item();
            return;
        };
        let (ol, oc) = self.current_pos(line, column);
        let op = match self.peek().map(|t| (&t.tok, t.spaced)) {
            Some((Tok::Lt, _)) => {
                self.bump();
                if matches!(
                    self.peek().map(|t| (&t.tok, t.spaced)),
                    Some((Tok::Gt, false))
                ) {
                    self.bump();
                    RefOp::ManyToMany
                } else {
                    RefOp::OneToMany
                }
            }
            Some((Tok::Gt, _)) => {
                self.bump();
                RefOp::ManyToOne
            }
            Some((Tok::Dash, _)) => {
                self.bump();
                RefOp::OneToOne
            }
            other => {
                let msg = format!("Ref expects an operator (`>`, `<`, `-`, `<>`), found {other:?}");
                self.diagnose(DiagnosticSeverity::Error, "dbml_parse_error", msg, ol, oc);
                self.skip_to_next_item();
                return;
            }
        };
        let (rl, rc) = self.current_pos(line, column);
        let Some(right) = self.parse_ref_side() else {
            self.diagnose(
                DiagnosticSeverity::Error,
                "dbml_parse_error",
                "Ref expects `<table>.<column>` on the right side",
                rl,
                rc,
            );
            self.skip_to_next_item();
            return;
        };
        let mut on_delete = None;
        let mut on_update = None;
        if self.peek_is(&Tok::LBracket) {
            let (sl, sc) = self.current_pos(line, column);
            for ps in self.parse_settings_block(sl, sc) {
                match ps.setting {
                    Setting::Delete(action) => on_delete = action,
                    Setting::Update(action) => on_update = action,
                    Setting::Note(_) | Setting::Unknown(_) => {
                        self.diagnose(
                            DiagnosticSeverity::Warning,
                            "dbml_unsupported_setting",
                            "only `delete:` and `update:` are supported in Ref settings; dropped with this diagnostic",
                            ps.line,
                            ps.column,
                        );
                    }
                    other => self.diagnose(
                        DiagnosticSeverity::Warning,
                        "dbml_unsupported_setting",
                        format!("setting {other:?} is not supported in Ref settings; dropped"),
                        ps.line,
                        ps.column,
                    ),
                }
            }
        }
        self.eat(&Tok::Comma);
        self.pending_refs.push(PendingRef {
            name,
            op,
            left,
            right,
            on_delete,
            on_update,
            line,
            column,
        });
    }

    fn parse_enum(&mut self, line: u32, column: u32) {
        let (nl, nc) = self.current_pos(line, column);
        let Some(name) = self.parse_qualified_name() else {
            self.diagnose(
                DiagnosticSeverity::Error,
                "dbml_parse_error",
                "Enum expects a name",
                nl,
                nc,
            );
            self.skip_to_next_item();
            return;
        };
        let (bl, bc) = self.current_pos(line, column);
        if !self.eat(&Tok::LBrace) {
            self.diagnose(
                DiagnosticSeverity::Error,
                "dbml_parse_error",
                format!(
                    "Enum `{}` expects `{{`",
                    name.last().cloned().unwrap_or_default()
                ),
                bl,
                bc,
            );
            self.skip_to_next_item();
            return;
        }
        let mut values: Vec<EnumValue> = Vec::new();
        loop {
            self.eat_newlines();
            let Some(tok_ref) = self.peek() else {
                self.diagnose(
                    DiagnosticSeverity::Error,
                    "dbml_parse_error",
                    "Enum block is not closed (`}` missing)",
                    line,
                    column,
                );
                break;
            };
            let (vl, vc) = (tok_ref.line, tok_ref.column);
            match &tok_ref.tok {
                Tok::RBrace => {
                    self.bump();
                    break;
                }
                Tok::Comma => {
                    self.bump();
                }
                Tok::StringLit(value) | Tok::Word(value, _) | Tok::Backtick(value) => {
                    let value = value.as_ref().to_owned();
                    self.bump();
                    let mut note = None;
                    if self.peek_is(&Tok::LBracket) {
                        let (sl, sc) = self.current_pos(vl, vc);
                        for ps in self.parse_settings_block(sl, sc) {
                            match ps.setting {
                                Setting::Note(text) => note = Some(text),
                                other => self.diagnose(
                                    DiagnosticSeverity::Warning,
                                    "dbml_unsupported_setting",
                                    format!(
                                        "enum-value setting {other:?} is not supported; dropped"
                                    ),
                                    ps.line,
                                    ps.column,
                                ),
                            }
                        }
                    }
                    values.push(EnumValue { value, note });
                }
                Tok::Error(message) => {
                    let msg = message.clone();
                    self.diagnose(DiagnosticSeverity::Error, "dbml_parse_error", msg, vl, vc);
                    self.bump();
                }
                _ => {
                    let msg = format!("unexpected {tok_ref:?} in Enum block");
                    self.diagnose(DiagnosticSeverity::Error, "dbml_parse_error", msg, vl, vc);
                    self.bump();
                }
            }
        }
        let (schema_str, enum_name) = split_table_path(&name);
        let schema = if schema_str.is_empty() {
            None
        } else {
            Some(schema_str.to_owned())
        };
        self.enums.push(ParsedEnum {
            schema,
            name: enum_name.to_owned(),
            values,
            line,
            column,
        });
    }

    fn parse_table_group(&mut self, line: u32, column: u32) {
        let (nl, nc) = self.current_pos(line, column);
        let Some(name) = self.parse_qualified_name() else {
            self.diagnose(
                DiagnosticSeverity::Error,
                "dbml_parse_error",
                "TableGroup expects a name",
                nl,
                nc,
            );
            self.skip_to_next_item();
            return;
        };
        let mut color = None;
        if self.peek_is(&Tok::LBracket) {
            let (sl, sc) = self.current_pos(line, column);
            for ps in self.parse_settings_block(sl, sc) {
                match ps.setting {
                    Setting::Color(value) => color = Rgba8::from_hex(&value),
                    other => self.diagnose(
                        DiagnosticSeverity::Warning,
                        "dbml_unsupported_setting",
                        format!("TableGroup setting {other:?} is not supported; dropped"),
                        ps.line,
                        ps.column,
                    ),
                }
            }
        }
        let (bl, bc) = self.current_pos(line, column);
        if !self.eat(&Tok::LBrace) {
            self.diagnose(
                DiagnosticSeverity::Error,
                "dbml_parse_error",
                format!(
                    "TableGroup `{}` expects `{{`",
                    name.last().cloned().unwrap_or_default()
                ),
                bl,
                bc,
            );
            self.skip_to_next_item();
            return;
        }
        let mut members = Vec::new();
        loop {
            self.eat_newlines();
            let Some(tok_ref) = self.peek() else {
                self.diagnose(
                    DiagnosticSeverity::Error,
                    "dbml_parse_error",
                    "TableGroup block is not closed (`}` missing)",
                    line,
                    column,
                );
                break;
            };
            let (tl, tc) = (tok_ref.line, tok_ref.column);
            match &tok_ref.tok {
                Tok::RBrace => {
                    self.bump();
                    break;
                }
                Tok::Comma => {
                    self.bump();
                }
                Tok::Word(..) | Tok::Backtick(..) => match self.parse_qualified_name() {
                    Some(path) => {
                        members.push(path);
                        self.eat(&Tok::Comma);
                    }
                    None => {
                        self.bump();
                    }
                },
                Tok::Error(message) => {
                    let msg = message.clone();
                    self.diagnose(DiagnosticSeverity::Error, "dbml_parse_error", msg, tl, tc);
                    self.bump();
                }
                _ => {
                    let msg = format!("unexpected {tok_ref:?} in TableGroup block");
                    self.diagnose(DiagnosticSeverity::Error, "dbml_parse_error", msg, tl, tc);
                    self.bump();
                }
            }
        }
        self.groups.push(ParsedGroup {
            name: name.last().cloned().unwrap_or_default(),
            color,
            members,
            line,
            column,
        });
    }

    fn parse_top_note(&mut self, line: u32, column: u32) {
        let (vl, vc) = self.current_pos(line, column);
        let parsed = match self.next_ref() {
            Some(Token {
                tok: Tok::StringLit(text),
                ..
            }) => Ok(text.as_ref().to_owned()),
            other => Err(format!("Note expects a string, found {other:?}")),
        };
        match parsed {
            Ok(text) => self.notes.push(text),
            Err(msg) => self.diagnose(DiagnosticSeverity::Error, "dbml_parse_error", msg, vl, vc),
        }
    }
}

impl Parser<'_, '_> {
    /// Assembles the diagram: type normalization, schema/entity placement,
    /// ref resolution, enums, groups, notes and project metadata.
    fn finish(mut self) -> DbmlImport {
        if let Some(name) = self.project_name.clone() {
            self.diagram.name = name;
        }
        self.diagram.dialect = self.dialect;

        // 1. Normalize field types using O(1) enum lookup map.
        let mut enum_names: HashMap<String, String> = HashMap::with_capacity(self.enums.len() * 2);
        for e in &self.enums {
            enum_names
                .entry(e.name.to_ascii_lowercase())
                .or_insert_with(|| e.name.clone());
            if let Some(schema) = &e.schema {
                let qualified = format!("{schema}.{}", e.name).to_ascii_lowercase();
                enum_names
                    .entry(qualified)
                    .or_insert_with(|| e.name.clone());
            }
        }
        for table in &mut self.tables {
            for &id in &table.entity.columns {
                let Some(column) = table.entity.column_data.get_mut(&id) else {
                    continue;
                };
                let spec = normalize_field_type(&column.raw_type, &enum_names);
                column.normalized_type = spec.0;
                column.length = spec.1;
                column.precision = spec.2;
                column.scale = spec.3;
                if spec.4 && column.generation.is_none() {
                    column.generation = Some(GenerationKind::Identity);
                }
            }
        }

        // 2. Schemas + entities (sorted by borrowed written path for stable IDs).
        let mut tables = std::mem::take(&mut self.tables);
        tables.sort_by(|a, b| {
            let pa = self
                .table_paths
                .get(&a.entity.id)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let pb = self
                .table_paths
                .get(&b.entity.id)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            pa.cmp(pb)
                .then_with(|| a.line.cmp(&b.line))
                .then_with(|| a.column.cmp(&b.column))
        });

        self.entity_by_qname.reserve(tables.len());
        self.entity_columns.reserve(tables.len());
        let mut seen_schema_entity: std::collections::HashSet<(SchemaId, String)> =
            std::collections::HashSet::with_capacity(tables.len());

        for table in tables {
            let (schema_name, folded_schema_name) = {
                let path = self
                    .table_paths
                    .get(&table.entity.id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let (s, _) = split_table_path(path);
                (s.to_owned(), self.fold(s))
            };
            let schema_id = if schema_name.is_empty() {
                self.default_schema()
            } else {
                self.get_or_create_schema(&schema_name)
            };
            let folded_table_name = self.fold(&table.entity.name);
            if !seen_schema_entity.insert((schema_id, folded_table_name.clone())) {
                self.diagnose(
                    DiagnosticSeverity::Error,
                    "dbml_duplicate_table",
                    format!(
                        "table `{}` is declared twice in the same schema; the duplicate declaration was dropped",
                        dbml_qualified_name(&schema_name, &table.entity.name)
                    ),
                    table.line,
                    table.column,
                );
                continue;
            }
            let mut entity = table.entity;
            entity.schema = schema_id;
            if let Some(source) = self.source {
                entity.source_identity = Some(SourceIdentity {
                    source,
                    qualified_name: dbml_qualified_name(&schema_name, &entity.name),
                    object_ref: None,
                    fingerprint: [0; 32],
                });
            }
            let has_pk = entity
                .constraints
                .values()
                .any(|c| c.kind == ConstraintKind::PrimaryKey);
            if !table.pk_columns.is_empty() && !has_pk {
                let id = ConstraintId::from(self.next_id());
                entity.constraints.insert(
                    id,
                    Constraint {
                        id,
                        kind: ConstraintKind::PrimaryKey,
                        columns: table.pk_columns,
                        name: None,
                        expression: None,
                        enforcement: sqlly_diagram_model::EnforcementMeta::default(),
                    },
                );
            }
            let eid = entity.id;
            let mut col_map = HashMap::with_capacity(entity.column_data.len());
            for (&cid, col) in &entity.column_data {
                col_map.entry(self.fold(&col.name)).or_insert(cid);
            }
            self.entity_columns.insert(eid, col_map);
            self.entity_by_qname
                .entry((folded_schema_name, folded_table_name))
                .or_insert(eid);
            self.diagram.entities.insert(eid, entity);
        }

        // 4. Enums → custom types (preserving optional schema qualifier).
        let enums = std::mem::take(&mut self.enums);
        for e in &enums {
            let rendered = e
                .values
                .iter()
                .map(|v| format!("'{}'", v.value.replace('\'', "''")))
                .collect::<Vec<_>>()
                .join(", ");
            if e.values.iter().any(|v| v.note.is_some()) {
                self.diagnose(
                    DiagnosticSeverity::Warning,
                    "dbml_unsupported_setting",
                    format!(
                        "enum `{}` has value notes, which the model's single-definition shape cannot carry; dropped with this diagnostic",
                        e.name
                    ),
                    e.line,
                    e.column,
                );
            }
            let schema_id = e.schema.as_deref().map(|s| self.get_or_create_schema(s));
            let type_id = TypeId::from(self.next_id());
            self.diagram.custom_types.insert(
                type_id,
                CustomType {
                    id: type_id,
                    schema: schema_id,
                    name: e.name.clone(),
                    kind: CustomTypeKind::Enum,
                    definition: Some(format!("AS ENUM ({rendered})")),
                    dependencies: Vec::new(),
                },
            );
        }

        // 5. Refs → FK constraints + relationship edges.
        let pending = std::mem::take(&mut self.pending_refs);
        for reference in pending {
            self.resolve_ref(reference);
        }

        // 6. TableGroups → areas.
        let groups = std::mem::take(&mut self.groups);
        for group in groups {
            let mut members = Vec::with_capacity(group.members.len());
            for path in &group.members {
                match self.resolve_table_path(path) {
                    Some(entity_id) => members.push(entity_id),
                    None => self.diagnose(
                        DiagnosticSeverity::Error,
                        "dbml_unresolved_reference",
                        format!(
                            "TableGroup `{}` member `{}` does not name a parsed table",
                            group.name,
                            path.join(".")
                        ),
                        group.line,
                        group.column,
                    ),
                }
            }
            if members.is_empty() && !group.members.is_empty() {
                continue;
            }
            let area_id = sqlly_diagram_model::AreaId::from(self.next_id());
            self.diagram.areas.insert(
                area_id,
                Area {
                    id: area_id,
                    parent: None,
                    name: group.name,
                    color: group.color.unwrap_or(Rgba8::NEUTRAL),
                    members,
                    rect: Rect {
                        origin: Point::new(LogicalPx(0), LogicalPx(0)),
                        size: Size::new(LogicalPx(0), LogicalPx(0)),
                    },
                    collapsed: false,
                },
            );
        }

        // 7. Notes.
        for text in std::mem::take(&mut self.notes) {
            let note_id = sqlly_diagram_model::NoteId::from(self.next_id());
            self.diagram.notes.insert(
                note_id,
                Note {
                    id: note_id,
                    text,
                    anchor: None,
                    style: NoteStyle::default(),
                    rect: Rect {
                        origin: Point::new(LogicalPx(0), LogicalPx(0)),
                        size: Size::new(LogicalPx(0), LogicalPx(0)),
                    },
                },
            );
        }

        // 8. Project settings → extensions (preserved, not dropped).
        for (key, value) in std::mem::take(&mut self.project_settings) {
            let _ = self.diagram.extensions.insert(
                DBML_EXTENSION_NAMESPACE,
                &format!("project.{key}"),
                serde_json::json!(value),
            );
        }

        // 9. Table aliases → extensions (round-trip data, not dropped).
        let aliases = std::mem::take(&mut self.aliases);
        for entry in &aliases {
            if let Some(entity_id) = self.resolve_table_path_with_aliases(&entry.path, &aliases, 0)
            {
                let _ = self.diagram.extensions.insert(
                    DBML_EXTENSION_NAMESPACE,
                    &format!("alias.{entity_id}"),
                    serde_json::json!(entry.original),
                );
            }
        }

        DbmlImport {
            diagram: self.diagram,
            diagnostics: self.diagnostics,
        }
    }

    fn get_or_create_schema(&mut self, name: &str) -> SchemaId {
        let folded = self.fold(name);
        if let Some(&id) = self.schema_index.get(&folded) {
            return id;
        }
        let id = SchemaId::from(self.next_id());
        self.diagram.schemas.insert(
            id,
            sqlly_diagram_model::Schema {
                id,
                source: self.source,
                name: name.to_string(),
                comment: None,
                comparison: NameComparison::from_dialect(self.dialect),
            },
        );
        self.schema_index.insert(folded, id);
        if name.is_empty() {
            self.default_schema_id = Some(id);
        }
        id
    }

    /// The schema owning unqualified DBML tables: a single empty namespace.
    fn default_schema(&mut self) -> SchemaId {
        if let Some(id) = self.default_schema_id {
            return id;
        }
        let id = SchemaId::from(self.next_id());
        self.diagram.schemas.insert(
            id,
            sqlly_diagram_model::Schema {
                id,
                source: self.source,
                name: String::new(),
                comment: None,
                comparison: NameComparison::from_dialect(self.dialect),
            },
        );
        self.schema_index.insert(String::new(), id);
        self.default_schema_id = Some(id);
        id
    }

    /// Resolves a written table path to an entity ID (alias-aware, with a
    /// bounded depth guard against cyclic aliases).
    fn resolve_table_path(&self, path: &[String]) -> Option<EntityId> {
        self.resolve_table_path_with_aliases(path, &self.aliases, 0)
    }

    fn resolve_table_path_with_aliases(
        &self,
        path: &[String],
        aliases: &[AliasEntry],
        depth: u32,
    ) -> Option<EntityId> {
        if depth >= 16 {
            return None;
        }
        // Alias: a single part matching a declared alias.
        if path.len() == 1 {
            let folded = path[0].to_ascii_lowercase();
            if let Some(&idx) = self.alias_index.get(&folded)
                && let Some(entry) = aliases.get(idx)
                && entry.path.as_slice() != path
            {
                return self.resolve_table_path_with_aliases(&entry.path, aliases, depth + 1);
            }
        }
        let (schema_name, table_name) = split_table_path(path);
        let key = (self.fold(schema_name), self.fold(table_name));
        self.entity_by_qname.get(&key).copied()
    }

    /// Resolves one ref into a constraint + relationship edge (or a logical
    /// edge for `<>` many-to-many).
    fn resolve_ref(&mut self, reference: PendingRef) {
        // `table.column` form: the column is the path's last part.
        let left = split_ref_side(&reference.left);
        let right = split_ref_side(&reference.right);
        // Alias resolution first (single-part names).
        let left_entity = self.resolve_table_path(&left.table);
        let right_entity = self.resolve_table_path(&right.table);

        // Many-to-many (`<>`): emit a logical relationship edge with no FK constraint.
        if reference.op == RefOp::ManyToMany {
            let Some(source_entity) = left_entity else {
                self.report_unresolved(&reference, "left side names no parsed table");
                return;
            };
            let Some(target_entity) = right_entity else {
                self.report_unresolved(&reference, "right side names no parsed table");
                return;
            };
            if let Some(pairs) = self.pair_columns(
                source_entity,
                &left.columns,
                target_entity,
                &right.columns,
                &reference,
            ) {
                let relationship_id = RelationshipId::from(self.next_id());
                self.diagram.relationships.insert(
                    relationship_id,
                    Relationship {
                        id: relationship_id,
                        source_entity,
                        target_entity,
                        column_pairs: pairs,
                        kind: RelationshipKind::Logical,
                        cardinality: sqlly_diagram_model::Cardinality::ManyToMany,
                        on_delete: None,
                        on_update: None,
                        provenance: match self.source {
                            Some(source) => Provenance::Imported {
                                source,
                                constraint: None,
                            },
                            None => Provenance::UserCreated,
                        },
                        constraint_name: reference.name.clone(),
                    },
                );
            }
            return;
        }

        let child_entity = match reference.op {
            RefOp::OneToMany => right_entity,
            RefOp::ManyToOne | RefOp::OneToOne => left_entity,
            RefOp::ManyToMany => unreachable!("handled above"),
        };
        let Some(child_entity) = child_entity else {
            self.report_unresolved(&reference, "one side names no parsed table");
            return;
        };
        let parent_entity = match reference.op {
            RefOp::OneToMany => left_entity,
            RefOp::ManyToOne | RefOp::OneToOne => right_entity,
            RefOp::ManyToMany => unreachable!("handled above"),
        };
        let Some(parent_entity) = parent_entity else {
            self.report_unresolved(&reference, "the referenced table was not imported");
            return;
        };
        let child_columns = match reference.op {
            RefOp::OneToMany => &right.columns,
            RefOp::ManyToOne | RefOp::OneToOne => &left.columns,
            RefOp::ManyToMany => unreachable!("handled above"),
        };
        let parent_columns = match reference.op {
            RefOp::OneToMany => &left.columns,
            RefOp::ManyToOne | RefOp::OneToOne => &right.columns,
            RefOp::ManyToMany => unreachable!("handled above"),
        };

        // Resolve child columns.
        let Some(child_column_ids) = self.column_ids(child_entity, child_columns, &reference)
        else {
            return;
        };
        let Some(parent_column_ids) = self.column_ids(parent_entity, parent_columns, &reference)
        else {
            return;
        };
        if child_column_ids.len() != parent_column_ids.len() {
            self.report_unresolved(
                &reference,
                &format!(
                    "pairs {} child columns with {} referenced columns",
                    child_column_ids.len(),
                    parent_column_ids.len()
                ),
            );
            return;
        }

        let constraint_id = ConstraintId::from(self.next_id());
        let relationship_id = RelationshipId::from(self.next_id());
        if let Some(entity) = self.diagram.entities.get_mut(&child_entity) {
            entity.constraints.insert(
                constraint_id,
                Constraint {
                    id: constraint_id,
                    kind: ConstraintKind::ForeignKey {
                        ref_entity: parent_entity,
                        ref_columns: parent_column_ids.clone(),
                        on_delete: reference.on_delete,
                        on_update: reference.on_update,
                    },
                    columns: child_column_ids.clone(),
                    name: reference.name.clone(),
                    expression: None,
                    enforcement: sqlly_diagram_model::EnforcementMeta::default(),
                },
            );
        }
        let relationship = Relationship {
            id: relationship_id,
            source_entity: child_entity,
            target_entity: parent_entity,
            column_pairs: child_column_ids
                .into_iter()
                .zip(parent_column_ids.iter().copied())
                .collect(),
            kind: RelationshipKind::ForeignKey,
            // `<` and `>` are presentational spellings of the same edge;
            // the model keeps the FK child as the source, so both import as
            // many-to-one.
            cardinality: match reference.op {
                RefOp::OneToOne => sqlly_diagram_model::Cardinality::OneToOne,
                _ => sqlly_diagram_model::Cardinality::ManyToOne,
            },
            on_delete: reference.on_delete,
            on_update: reference.on_update,
            provenance: match self.source {
                Some(source) => Provenance::Imported {
                    source,
                    constraint: Some(constraint_id),
                },
                None => Provenance::UserCreated,
            },
            constraint_name: reference.name.clone(),
        };
        self.diagram
            .relationships
            .insert(relationship_id, relationship);
    }

    fn column_ids(
        &mut self,
        entity: EntityId,
        names: &[String],
        reference: &PendingRef,
    ) -> Option<Vec<sqlly_diagram_model::ColumnId>> {
        let resolved = self.resolve_table_path_columns(entity, names);
        if resolved.is_some() {
            return resolved;
        }
        self.report_unresolved(
            reference,
            &format!(
                "references column `{}` which does not exist",
                names.first().cloned().unwrap_or_default()
            ),
        );
        None
    }

    fn resolve_table_path_columns(
        &self,
        entity: EntityId,
        names: &[String],
    ) -> Option<Vec<sqlly_diagram_model::ColumnId>> {
        let col_map = self.entity_columns.get(&entity)?;
        let policy = self.dialect.identifier_policy();
        let mut ids = Vec::with_capacity(names.len());
        for name in names {
            let cid = col_map.get(policy.fold_cow(name).as_ref()).copied()?;
            ids.push(cid);
        }
        Some(ids)
    }

    fn pair_columns(
        &mut self,
        child: EntityId,
        child_names: &[String],
        parent: EntityId,
        parent_names: &[String],
        reference: &PendingRef,
    ) -> Option<Vec<(sqlly_diagram_model::ColumnId, sqlly_diagram_model::ColumnId)>> {
        let Some(child_ids) = self.resolve_table_path_columns(child, child_names) else {
            self.report_unresolved(reference, "names a column that does not exist");
            return None;
        };
        let Some(parent_ids) = self.resolve_table_path_columns(parent, parent_names) else {
            self.report_unresolved(reference, "names a column that does not exist");
            return None;
        };
        if child_ids.len() != parent_ids.len() {
            self.report_unresolved(reference, "pairs columns of unequal arity");
            return None;
        }
        Some(child_ids.into_iter().zip(parent_ids).collect())
    }

    fn report_unresolved(&mut self, reference: &PendingRef, reason: &str) {
        self.diagnose(
            DiagnosticSeverity::Error,
            "dbml_unresolved_reference",
            format!(
                "Ref {} {}",
                reference
                    .name
                    .as_ref()
                    .map(|n| format!("`{n}`"))
                    .unwrap_or_default(),
                reason
            ),
            reference.line,
            reference.column,
        );
    }
}

/// Splits a ref side: `table.column` / `schema.table.column` puts the column
/// in the path; `table.(a, b)` lists columns explicitly.
fn split_ref_side(side: &RefSide) -> RefSide {
    if !side.columns.is_empty() {
        return side.clone();
    }
    match side.table.split_last() {
        Some((column, table)) if !table.is_empty() => RefSide {
            table: table.to_vec(),
            columns: vec![column.clone()],
        },
        _ => side.clone(),
    }
}

/// Splits a written path into (schema, table) by borrowing slices.
fn split_table_path(path: &[String]) -> (&str, &str) {
    match path {
        [table] => ("", table.as_str()),
        [.., schema, table] => (schema.as_str(), table.as_str()),
        [] => ("", ""),
    }
}

fn dbml_qualified_name(schema: &str, table: &str) -> String {
    if schema.is_empty() {
        table.to_string()
    } else {
        format!("{schema}.{table}")
    }
}

/// Maps a DBML `database_type` string to a dialect.
fn dialect_from_dbml(value: &str) -> Option<Dialect> {
    match value.to_ascii_lowercase().as_str() {
        "postgres" | "postgresql" | "pg" => Some(Dialect::Postgres),
        "mysql" => Some(Dialect::MySql),
        "mariadb" | "maria" => Some(Dialect::MariaDb),
        "mssql" | "sqlserver" => Some(Dialect::SqlServer),
        "sqlite" => Some(Dialect::Sqlite),
        "cockroach" | "cockroachdb" => Some(Dialect::CockroachDb),
        "clickhouse" => Some(Dialect::ClickHouse),
        _ => None,
    }
}

/// Normalizes a DBML field type: (normalized, length, precision, scale,
/// is_serial). DBML types are SQL spellings; the shared canonical-name table
/// does the mapping, with DBML-specific serial handling on top.
#[allow(clippy::type_complexity)]
fn normalize_field_type(
    type_text: &str,
    enum_names: &HashMap<String, String>,
) -> (String, Option<u32>, Option<u32>, Option<i32>, bool) {
    let trimmed = type_text.trim();
    let base_raw = trimmed.split([' ', '(']).next().unwrap_or(trimmed);
    let base = base_raw.to_ascii_lowercase();
    // Enum-typed fields use the declared enum spelling.
    if !enum_names.is_empty()
        && let Some(declared) = enum_names.get(&base)
    {
        return (declared.clone(), None, None, None, false);
    }
    if base == "serial" {
        return ("integer".to_string(), None, None, None, true);
    }
    if base == "bigserial" {
        return ("bigint".to_string(), None, None, None, true);
    }
    // Dimensional parameters from the paren group.
    let (length, precision, scale) = if let Some(open) = trimmed.find('(') {
        let close = trimmed.rfind(')').unwrap_or(trimmed.len());
        if close > open {
            let inner = &trimmed[open + 1..close];
            if let Some((p, rest)) = inner.split_once(',') {
                if rest.contains(',') {
                    (None, None, None)
                } else {
                    (
                        None,
                        p.trim().parse::<u32>().ok(),
                        rest.trim().parse::<i32>().ok(),
                    )
                }
            } else {
                (inner.trim().parse::<u32>().ok(), None, None)
            }
        } else {
            (None, None, None)
        }
    } else {
        (None, None, None)
    };
    // Multiword canonical names ("timestamp with time zone") must win over
    // the base word ("timestamp").
    let without_dims_raw = trimmed.split('(').next().unwrap_or(trimmed).trim();
    let normalized = if without_dims_raw.len() == base_raw.len() {
        canonical_type_name(&base)
            .map(str::to_string)
            .unwrap_or(base)
    } else {
        let without_dims = without_dims_raw.to_ascii_lowercase();
        canonical_type_name(&without_dims)
            .or_else(|| canonical_type_name(&base))
            .map(str::to_string)
            .unwrap_or(base)
    };
    (normalized, length, precision, scale, false)
}
