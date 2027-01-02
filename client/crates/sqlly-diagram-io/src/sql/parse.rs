//! DDL → model import: statement slicing, sqlparser mapping, FK resolution.
//!
//! Bounded by design: an input-size cap, a statement-at-a-time parse (so one
//! bad statement cannot discard a whole schema), explicit diagnostics for
//! every ignored or degraded construct, and no execution of anything parsed.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};

use sqlparser::ast::{
    BinaryLength, CharacterLength, CommentDef, CommentObject, CreateIndex, CreateTable, CreateView,
    DataType, ExactNumberInfo, ObjectName, ObjectNamePart, Statement, TableConstraint,
    TimezoneInfo, UserDefinedTypeRepresentation,
};
use sqlparser::dialect::{
    ClickHouseDialect, MsSqlDialect, MySqlDialect, PostgreSqlDialect, SQLiteDialect,
};
use sqlparser::parser::Parser;

use sqlly_diagram_model::{
    Cardinality, Column, ColumnId, Constraint, ConstraintId, ConstraintKind, CustomType,
    CustomTypeKind, DefaultExpr, Diagram, DiagramId, Dialect, EnforcementMeta, Entity, EntityId,
    EntityKind, GenerationKind, Index, IndexId, IndexKey, Provenance, ReferentialAction,
    Relationship, RelationshipId, RelationshipKind, Schema, SchemaId, SortDirection, SourceId,
    SourceIdentity, TypeId,
};

use crate::sql::{
    DdlDiagnostic, DiagnosticSeverity, IdSource, NormalizedTypeSpec, canonical_type_name,
};

/// Hard cap on DDL input accepted by [`import_ddl`] (8 MiB). Spec §10: "Bound
/// parser recursion and input size."
pub const DEFAULT_MAX_DDL_BYTES: usize = 8 * 1024 * 1024;

/// Maximum parser recursion depth passed to `sqlparser` (Spec §10).
pub const DEFAULT_MAX_RECURSION_DEPTH: usize = 128;

/// Maximum AST recursion depth when walking CHECK expressions or nested types.
const MAX_EXPR_DEPTH: usize = 64;

/// Result of a DDL import: the assembled [`Diagram`] plus everything the
/// caller must surface.
#[derive(Clone, Debug)]
pub struct DdlImport {
    /// The parsed model. Statements that were rejected or ignored are absent
    /// from here and present in `diagnostics` / `opaque_statements` instead.
    pub diagram: Diagram,
    /// Every rejection, degradation and deliberate skip, in source order.
    pub diagnostics: Vec<DdlDiagnostic>,
    /// Raw source text of statements that failed to parse or that are not
    /// modeled. Never re-emitted as validated SQL (Spec §10); kept so callers
    /// can show what was not imported.
    pub opaque_statements: Vec<OpaqueStatement>,
}

/// A statement the codec did not turn into model data, retained as raw text.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct OpaqueStatement {
    /// The raw source text of the statement (as sliced from the input).
    pub sql: String,
    /// 1-based line of the statement start.
    pub line: u32,
    /// 1-based column of the statement start.
    pub column: u32,
    /// Why it was not imported (parse failure or unsupported construct).
    pub reason: String,
}

/// Imports dialect DDL into a fresh [`Diagram`].
///
/// `source`, when given, is recorded on every imported entity as its
/// `SourceIdentity` (qualified name + metadata fingerprint); the caller owns
/// the matching `SourceDescriptor` — validation reports a `SourceId` that has
/// no descriptor.
///
/// Identifiers come from `ids` (use [`crate::sql::SeededIds`] in tests).
pub fn import_ddl(
    input: &str,
    dialect: Dialect,
    diagram_id: DiagramId,
    diagram_name: &str,
    ids: &mut dyn IdSource,
    source: Option<SourceId>,
) -> DdlImport {
    import_ddl_with_limit(
        input,
        dialect,
        diagram_id,
        diagram_name,
        ids,
        source,
        DEFAULT_MAX_DDL_BYTES,
    )
}

/// Result of merging SQL DDL into an existing [`Diagram`] (Spec §2 F04).
#[derive(Clone, Debug)]
pub struct DdlMergeResult {
    /// The existing diagram with imported DDL merged in place (preserving
    /// existing IDs, layout, areas and notes).
    pub diagram: Diagram,
    /// Diagnostics collected during parsing and merging.
    pub diagnostics: Vec<DdlDiagnostic>,
    /// Unmodeled or unparsed statements retained as opaque source.
    pub opaque_statements: Vec<OpaqueStatement>,
    /// Number of newly created schemas.
    pub schemas_added: usize,
    /// Number of newly created entities (tables/views).
    pub entities_added: usize,
    /// Number of existing entities matched and updated in place.
    pub entities_updated: usize,
    /// Number of newly created relationships.
    pub relationships_added: usize,
    /// Number of newly created custom types.
    pub types_added: usize,
}

/// Merges dialect DDL into an existing [`Diagram`], preserving existing IDs
/// and layout while allowing new statements (tables, FKs, indexes, `ALTER TABLE`,
/// comments) to reference or update already-present entities (Spec §2 F04).
#[must_use]
pub fn merge_ddl_into(existing: &Diagram, sql: &str, dialect: Dialect) -> DdlMergeResult {
    merge_ddl_into_with_ids(existing, sql, dialect, &mut crate::sql::RandomIds, None)
}

/// Deterministic variant of [`merge_ddl_into`] with an explicit [`IdSource`].
#[must_use]
pub fn merge_ddl_into_with_ids(
    existing: &Diagram,
    sql: &str,
    dialect: Dialect,
    ids: &mut dyn IdSource,
    source: Option<SourceId>,
) -> DdlMergeResult {
    let before_schemas = existing.schemas.len();
    let before_entities = existing.entities.len();
    let before_rels = existing.relationships.len();
    let before_types = existing.custom_types.len();

    let mut imp = Importer::new(dialect, ids, source, existing.clone(), true);
    if sql.len() > DEFAULT_MAX_DDL_BYTES {
        imp.diagnose(
            DiagnosticSeverity::Error,
            "ddl_input_too_large",
            format!(
                "input is {} bytes, over the {}-byte limit; nothing was merged",
                sql.len(),
                DEFAULT_MAX_DDL_BYTES
            ),
            1,
            1,
        );
    } else {
        for slice in split_statements(sql, dialect) {
            imp.parse_slice(&slice);
        }
        imp.resolve_foreign_keys();
    }
    let entities_updated = imp.entities_updated;
    let schemas_added = imp.diagram.schemas.len().saturating_sub(before_schemas);
    let entities_added = imp.diagram.entities.len().saturating_sub(before_entities);
    let relationships_added = imp.diagram.relationships.len().saturating_sub(before_rels);
    let types_added = imp.diagram.custom_types.len().saturating_sub(before_types);
    DdlMergeResult {
        diagram: imp.diagram,
        diagnostics: imp.diagnostics,
        opaque_statements: imp.opaque,
        schemas_added,
        entities_added,
        entities_updated,
        relationships_added,
        types_added,
    }
}

/// Same as [`import_ddl`] with an explicit input-size cap (for tests).
#[allow(clippy::too_many_arguments)]
pub fn import_ddl_with_limit(
    input: &str,
    dialect: Dialect,
    diagram_id: DiagramId,
    diagram_name: &str,
    ids: &mut dyn IdSource,
    source: Option<SourceId>,
    max_bytes: usize,
) -> DdlImport {
    let mut imp = Importer::new(
        dialect,
        ids,
        source,
        Diagram::new(diagram_id, diagram_name, dialect),
        false,
    );
    if input.len() > max_bytes {
        imp.diagnose(
            DiagnosticSeverity::Error,
            "ddl_input_too_large",
            format!(
                "input is {} bytes, over the {}-byte limit; nothing was imported",
                input.len(),
                max_bytes
            ),
            1,
            1,
        );
        return imp.finish();
    }
    for slice in split_statements(input, dialect) {
        imp.parse_slice(&slice);
    }
    imp.resolve_foreign_keys();
    imp.finish()
}

/// One borrowed statement slice from the source text.
struct StatementSlice<'a> {
    text: &'a str,
    line: u32,
    column: u32,
}

/// Splits a script into borrowed statement slices at top-level semicolons (or
/// T-SQL `GO` batch separators on their own line), scanning `input.as_bytes()`
/// directly with zero `Vec<char>` allocation and zero per-statement String copies.
fn split_statements<'a>(input: &'a str, dialect: Dialect) -> Vec<StatementSlice<'a>> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut slices = Vec::with_capacity((len / 128).max(8));
    let mut stmt_start = 0usize;
    let mut i = 0usize;
    let mut line = 1u64;
    let mut col = 1u64;
    let mut stmt_line = 1u64;
    let mut stmt_col = 1u64;
    let mut stmt_has_content = false;
    let mut at_line_start = true;
    let mysql_hash_comments = matches!(dialect, Dialect::MySql | Dialect::MariaDb);
    let mssql_brackets = dialect == Dialect::SqlServer;

    while i < len {
        let b = bytes[i];
        match b {
            b'\'' | b'"' | b'`' => {
                if !stmt_has_content {
                    stmt_has_content = true;
                    stmt_line = line;
                    stmt_col = col;
                }
                at_line_start = false;
                let q = b;
                i += 1;
                col += 1;
                while i < len {
                    if bytes[i] == q {
                        i += 1;
                        col += 1;
                        if i < len && bytes[i] == q {
                            i += 1;
                            col += 1;
                        } else {
                            break;
                        }
                    } else {
                        step_byte(input, bytes, &mut i, &mut line, &mut col);
                    }
                }
            }
            b'[' if mssql_brackets => {
                if !stmt_has_content {
                    stmt_has_content = true;
                    stmt_line = line;
                    stmt_col = col;
                }
                at_line_start = false;
                i += 1;
                col += 1;
                while i < len {
                    if bytes[i] == b']' {
                        i += 1;
                        col += 1;
                        if i < len && bytes[i] == b']' {
                            i += 1;
                            col += 1;
                        } else {
                            break;
                        }
                    } else {
                        step_byte(input, bytes, &mut i, &mut line, &mut col);
                    }
                }
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                i += 2;
                col += 2;
                while i < len && bytes[i] != b'\n' {
                    step_byte(input, bytes, &mut i, &mut line, &mut col);
                }
            }
            b'#' if mysql_hash_comments => {
                i += 1;
                col += 1;
                while i < len && bytes[i] != b'\n' {
                    step_byte(input, bytes, &mut i, &mut line, &mut col);
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                col += 2;
                while i < len {
                    if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        i += 2;
                        col += 2;
                        break;
                    } else {
                        step_byte(input, bytes, &mut i, &mut line, &mut col);
                    }
                }
            }
            b'$' => {
                // Postgres dollar string: empty-tag `$$ … $$` or `$tag$ … $tag$`.
                // Tags cannot start with an ASCII digit (so `$1` stays a param).
                let mut j = i + 1;
                let valid_tag_start = if j < len {
                    let nb = bytes[j];
                    if nb == b'$' {
                        true
                    } else if nb.is_ascii_digit() {
                        false
                    } else if nb.is_ascii_alphabetic() || nb == b'_' {
                        true
                    } else if nb >= 0x80 {
                        input[j..].chars().next().is_some_and(char::is_alphanumeric)
                    } else {
                        false
                    }
                } else {
                    false
                };
                if valid_tag_start {
                    while j < len {
                        let nb = bytes[j];
                        if nb.is_ascii_alphanumeric() || nb == b'_' {
                            j += 1;
                        } else if nb >= 0x80 {
                            let ch = input[j..].chars().next().expect("valid UTF-8");
                            if ch.is_alphanumeric() {
                                j += ch.len_utf8();
                            } else {
                                break;
                            }
                        } else {
                            break;
                        }
                    }
                }
                let is_tag = valid_tag_start && j < len && bytes[j] == b'$';
                if !stmt_has_content {
                    stmt_has_content = true;
                    stmt_line = line;
                    stmt_col = col;
                }
                at_line_start = false;
                if is_tag {
                    let tag_end = j + 1;
                    let close_bytes = &bytes[i..tag_end];
                    while i < tag_end {
                        step_byte(input, bytes, &mut i, &mut line, &mut col);
                    }
                    while i < len {
                        if bytes[i..].starts_with(close_bytes) {
                            let target = i + close_bytes.len();
                            while i < target {
                                step_byte(input, bytes, &mut i, &mut line, &mut col);
                            }
                            break;
                        } else {
                            step_byte(input, bytes, &mut i, &mut line, &mut col);
                        }
                    }
                } else {
                    i += 1;
                    col += 1;
                }
            }
            b';' => {
                push_slice(input, stmt_start, i, stmt_line, stmt_col, &mut slices);
                i += 1;
                col += 1;
                stmt_start = i;
                stmt_has_content = false;
                stmt_line = line;
                stmt_col = col;
                at_line_start = false;
            }
            b'g' | b'G' if at_line_start && is_go_separator(input, bytes, i) => {
                push_slice(input, stmt_start, i, stmt_line, stmt_col, &mut slices);
                while i < len && bytes[i] != b'\n' {
                    step_byte(input, bytes, &mut i, &mut line, &mut col);
                }
                if i < len {
                    i += 1;
                    line += 1;
                    col = 1;
                }
                stmt_start = i;
                stmt_has_content = false;
                stmt_line = line;
                stmt_col = col;
                at_line_start = true;
            }
            b'\n' => {
                i += 1;
                line += 1;
                col = 1;
                at_line_start = true;
            }
            b' ' | b'\t' | b'\r' | 0x0B | 0x0C => {
                i += 1;
                col += 1;
            }
            _ => {
                if b >= 0x80 {
                    let ch = input[i..].chars().next().expect("valid UTF-8");
                    if ch.is_whitespace() {
                        i += ch.len_utf8();
                        col += 1;
                        continue;
                    }
                    if !stmt_has_content {
                        stmt_has_content = true;
                        stmt_line = line;
                        stmt_col = col;
                    }
                    at_line_start = false;
                    i += ch.len_utf8();
                    col += 1;
                } else {
                    if !stmt_has_content {
                        stmt_has_content = true;
                        stmt_line = line;
                        stmt_col = col;
                    }
                    at_line_start = false;
                    i += 1;
                    col += 1;
                }
            }
        }
    }
    push_slice(input, stmt_start, len, stmt_line, stmt_col, &mut slices);
    slices
}

#[inline]
fn step_byte(input: &str, bytes: &[u8], i: &mut usize, line: &mut u64, col: &mut u64) {
    let b = bytes[*i];
    if b == b'\n' {
        *i += 1;
        *line += 1;
        *col = 1;
    } else if b < 0x80 {
        *i += 1;
        *col += 1;
    } else {
        let ch = input[*i..].chars().next().expect("valid UTF-8");
        *i += ch.len_utf8();
        *col += 1;
    }
}

#[inline]
fn push_slice<'a>(
    input: &'a str,
    start: usize,
    end: usize,
    line: u64,
    column: u64,
    out: &mut Vec<StatementSlice<'a>>,
) {
    let trimmed = input[start..end].trim();
    if !trimmed.is_empty() {
        out.push(StatementSlice {
            text: trimmed,
            line: line as u32,
            column: column as u32,
        });
    }
}

/// True when the bytes starting at `i` are `GO`/`go`/`Go` followed by only
/// whitespace to the end of the line (T-SQL batch separator).
fn is_go_separator(input: &str, bytes: &[u8], i: usize) -> bool {
    if i + 2 > bytes.len() {
        return false;
    }
    if !bytes[i].eq_ignore_ascii_case(&b'g') || !bytes[i + 1].eq_ignore_ascii_case(&b'o') {
        return false;
    }
    input[i + 2..]
        .chars()
        .take_while(|&c| c != '\n')
        .all(char::is_whitespace)
}

/// A foreign key whose target table/columns are not resolved yet.
struct PendingFk {
    child_entity: EntityId,
    constraint_id: ConstraintId,
    relationship_id: RelationshipId,
    /// Schema-qualified target table (last part is the table).
    target: Vec<String>,
    /// Referenced columns, in constraint-column order.
    ref_columns: Vec<String>,
    on_delete: Option<ReferentialAction>,
    on_update: Option<ReferentialAction>,
    line: u32,
    column: u32,
}

struct Importer<'a> {
    dialect: Dialect,
    ids: &'a mut dyn IdSource,
    source: Option<SourceId>,
    diagram: Diagram,
    diagnostics: Vec<DdlDiagnostic>,
    opaque: Vec<OpaqueStatement>,
    pending_fks: Vec<PendingFk>,
    /// Counter backing deterministic names for unnamed indexes.
    unnamed_counter: u64,
    /// CockroachDB parse notice, emitted at most once per import.
    crdb_notice: bool,
    /// When `true`, duplicate CREATE TABLE/VIEW/TYPE statements update the
    /// existing record in place instead of rejecting it.
    merge_mode: bool,
    /// Number of existing entities updated in place during merge.
    entities_updated: usize,
    /// Folded schema name -> `SchemaId`.
    schema_index: HashMap<String, SchemaId>,
    /// Cached default schema ID for unqualified objects.
    default_schema_id: Option<SchemaId>,
    /// `(folded_schema_name, folded_entity_name) -> EntityId`.
    entity_index: HashMap<(String, String), EntityId>,
    /// `folded_entity_name -> EntityId` for entities in the default or empty schema.
    default_entity_index: HashMap<String, EntityId>,
    /// `EntityId -> (folded_column_name -> ColumnId)`.
    column_index: HashMap<EntityId, HashMap<String, ColumnId>>,
}

impl<'a> Importer<'a> {
    fn new(
        dialect: Dialect,
        ids: &'a mut dyn IdSource,
        source: Option<SourceId>,
        diagram: Diagram,
        merge_mode: bool,
    ) -> Self {
        let policy = dialect.identifier_policy();
        let default_schema = default_schema_name(dialect);
        let mut schema_index = HashMap::with_capacity(diagram.schemas.len());
        let mut default_schema_id = None;
        for (&sid, schema) in &diagram.schemas {
            let folded = policy.fold(&schema.name);
            schema_index.entry(folded).or_insert(sid);
            if default_schema_id.is_none() && policy.matches(&schema.name, default_schema) {
                default_schema_id = Some(sid);
            }
        }
        let mut entity_index = HashMap::with_capacity(diagram.entities.len());
        let mut default_entity_index = HashMap::with_capacity(diagram.entities.len());
        let mut column_index = HashMap::with_capacity(diagram.entities.len());
        for (&eid, entity) in &diagram.entities {
            let schema_name = diagram
                .schemas
                .get(&entity.schema)
                .map(|s| s.name.as_str())
                .unwrap_or("");
            let folded_schema = policy.fold(schema_name);
            let folded_name = policy.fold(&entity.name);
            entity_index
                .entry((folded_schema, folded_name.clone()))
                .or_insert(eid);
            if schema_name.is_empty() || policy.matches(schema_name, default_schema) {
                default_entity_index.entry(folded_name).or_insert(eid);
            }
            let mut cols = HashMap::with_capacity(entity.column_data.len());
            for (&cid, col) in &entity.column_data {
                cols.entry(policy.fold(&col.name)).or_insert(cid);
            }
            column_index.insert(eid, cols);
        }
        Self {
            dialect,
            ids,
            source,
            diagram,
            diagnostics: Vec::new(),
            opaque: Vec::new(),
            pending_fks: Vec::new(),
            unnamed_counter: 0,
            crdb_notice: false,
            merge_mode,
            entities_updated: 0,
            schema_index,
            default_schema_id,
            entity_index,
            default_entity_index,
            column_index,
        }
    }

    fn index_entity(&mut self, entity: &Entity) {
        let policy = self.dialect.identifier_policy();
        let default_schema = default_schema_name(self.dialect);
        let schema_name = self
            .diagram
            .schemas
            .get(&entity.schema)
            .map(|s| s.name.as_str())
            .unwrap_or("");
        let folded_schema = policy.fold(schema_name);
        let folded_name = policy.fold(&entity.name);
        self.entity_index
            .insert((folded_schema, folded_name.clone()), entity.id);
        if schema_name.is_empty() || policy.matches(schema_name, default_schema) {
            self.default_entity_index.insert(folded_name, entity.id);
        }
        let mut cols = HashMap::with_capacity(entity.column_data.len());
        for (&cid, col) in &entity.column_data {
            cols.entry(policy.fold(&col.name)).or_insert(cid);
        }
        self.column_index.insert(entity.id, cols);
    }

    fn find_column_id(&self, entity: &Entity, name: &str) -> Option<ColumnId> {
        let policy = self.dialect.identifier_policy();
        if let Some(col_map) = self.column_index.get(&entity.id) {
            return col_map.get(policy.fold_cow(name).as_ref()).copied();
        }
        entity
            .column_data
            .values()
            .find(|c| policy.matches(&c.name, name))
            .map(|c| c.id)
    }

    fn finish(self) -> DdlImport {
        DdlImport {
            diagram: self.diagram,
            diagnostics: self.diagnostics,
            opaque_statements: self.opaque,
        }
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
            .push(DdlDiagnostic::new(severity, code, message, line, column));
    }

    fn next_id(&mut self) -> uuid::Uuid {
        self.ids.next_id()
    }

    /// True when two identifier spellings refer to the same object under the
    /// dialect's identifier policy.
    fn same_name(&self, a: &str, b: &str) -> bool {
        self.dialect.identifier_policy().matches(a, b)
    }

    fn parse_slice(&mut self, slice: &StatementSlice<'_>) {
        let parser_dialect: &dyn sqlparser::dialect::Dialect = match self.dialect {
            Dialect::SqlServer => &MsSqlDialect {},
            Dialect::Postgres => &PostgreSqlDialect {},
            Dialect::CockroachDb => {
                if !self.crdb_notice {
                    self.crdb_notice = true;
                    self.diagnose(
                        DiagnosticSeverity::Info,
                        "ddl_cockroachdb_via_postgres",
                        "CockroachDB DDL is parsed with the PostgreSQL dialect (no dedicated \
                         dialect exists in sqlparser 0.64); CockroachDB-only syntax is \
                         reported as it is rejected",
                        slice.line,
                        slice.column,
                    );
                }
                &PostgreSqlDialect {}
            }
            Dialect::MySql | Dialect::MariaDb => &MySqlDialect {},
            Dialect::Sqlite => &SQLiteDialect {},
            Dialect::ClickHouse => &ClickHouseDialect {},
        };
        let parsed = Parser::new(parser_dialect)
            .with_recursion_limit(DEFAULT_MAX_RECURSION_DEPTH)
            .try_with_sql(slice.text)
            .and_then(|mut p| p.parse_statements());
        match parsed {
            Ok(statements) => {
                for statement in statements {
                    self.map_statement(slice, &statement);
                }
            }
            Err(err) => {
                let (line, column) = refine_location(&err.to_string(), slice.line, slice.column);
                self.diagnose(
                    DiagnosticSeverity::Error,
                    "ddl_parse_error",
                    format!("statement rejected: {err}"),
                    line,
                    column,
                );
                self.opaque.push(OpaqueStatement {
                    sql: slice.text.to_owned(),
                    line: slice.line,
                    column: slice.column,
                    reason: format!("parse error: {err}"),
                });
            }
        }
    }

    fn map_statement(&mut self, slice: &StatementSlice<'_>, statement: &Statement) {
        match statement {
            Statement::CreateTable(ct) => self.map_create_table(slice, ct),
            Statement::CreateIndex(ci) => self.map_create_index(slice, ci),
            Statement::CreateView(cv) => self.map_create_view(slice, cv),
            Statement::CreateSchema { schema_name, .. } => {
                self.map_create_schema(slice, schema_name)
            }
            Statement::CreateType {
                name,
                representation,
            } => {
                self.map_create_type(slice, name, representation.as_ref());
            }
            Statement::Comment {
                object_type,
                object_name,
                comment,
                ..
            } => self.map_comment(slice, object_type, object_name, comment.as_deref()),
            Statement::AlterTable(at) => {
                for operation in &at.operations {
                    self.map_alter_table(slice, &at.name, operation);
                }
            }
            Statement::Insert { .. }
            | Statement::Update { .. }
            | Statement::Delete { .. }
            | Statement::Query(_)
            | Statement::Copy { .. }
            | Statement::Merge { .. }
            | Statement::Truncate { .. }
            | Statement::Call(_) => self.diagnose(
                DiagnosticSeverity::Info,
                "ddl_ignored_dml",
                format!(
                    "{} statement ignored: data statement, not schema",
                    statement_class(statement)
                ),
                slice.line,
                slice.column,
            ),
            Statement::Grant { .. }
            | Statement::Revoke { .. }
            | Statement::Set(_)
            | Statement::Use { .. }
            | Statement::StartTransaction { .. }
            | Statement::Commit { .. }
            | Statement::Rollback { .. }
            | Statement::Savepoint { .. }
            | Statement::ReleaseSavepoint { .. }
            | Statement::Lock { .. }
            | Statement::Kill { .. }
            | Statement::Explain { .. }
            | Statement::Analyze { .. }
            | Statement::Drop { .. }
            | Statement::Deallocate { .. }
            | Statement::Prepare { .. }
            | Statement::Execute { .. }
            | Statement::Flush { .. }
            | Statement::OptimizeTable { .. }
            | Statement::Pragma { .. }
            | Statement::Assert { .. } => self.diagnose(
                DiagnosticSeverity::Info,
                "ddl_ignored_admin",
                format!(
                    "{} statement ignored: administrative, not schema",
                    statement_class(statement)
                ),
                slice.line,
                slice.column,
            ),
            other => {
                let text = slice.text.to_owned();
                self.diagnose(
                    DiagnosticSeverity::Warning,
                    "ddl_unsupported_statement",
                    format!(
                        "{} statement is not modeled; retained as opaque source and never \
                         re-emitted as validated SQL",
                        statement_class(other)
                    ),
                    slice.line,
                    slice.column,
                );
                self.opaque.push(OpaqueStatement {
                    sql: text,
                    line: slice.line,
                    column: slice.column,
                    reason: "unsupported statement".to_string(),
                });
            }
        }
    }

    /// Splits an `ObjectName` into plain identifier strings; `None` with an
    /// error diagnostic when a part uses the dynamic function form.
    fn object_name_parts(
        &mut self,
        name: &ObjectName,
        slice: &StatementSlice<'_>,
    ) -> Option<Vec<String>> {
        let mut parts = Vec::with_capacity(name.0.len());
        for part in &name.0 {
            match part {
                ObjectNamePart::Identifier(ident) => parts.push(ident.value.clone()),
                ObjectNamePart::Function(func) => {
                    self.diagnose(
                        DiagnosticSeverity::Error,
                        "ddl_ambiguous_name",
                        format!("object name uses a dynamic function form ({func}) and cannot be modeled"),
                        slice.line,
                        slice.column,
                    );
                    return None;
                }
            }
        }
        Some(parts)
    }

    /// Splits `catalog.schema.table`-style parts: last part is the object,
    /// the part before it the schema, anything beyond is dropped with a
    /// warning (the model has no catalog level on entities).
    fn split_qualified(
        &mut self,
        parts: &[String],
        slice: &StatementSlice<'_>,
        what: &str,
    ) -> Option<(Option<String>, String)> {
        match parts {
            [] => None,
            [table] => Some((None, table.clone())),
            [schema, table] => Some((Some(schema.clone()), table.clone())),
            [.., schema, table] => {
                self.diagnose(
                    DiagnosticSeverity::Warning,
                    "ddl_dropped_catalog",
                    format!("{what} name carries a leading catalog qualifier, which the model does not represent; schema `{schema}` and table `{table}` were kept"),
                    slice.line,
                    slice.column,
                );
                Some((Some(schema.clone()), table.clone()))
            }
        }
    }

    fn get_or_create_schema(&mut self, name: &str, line: u32, column: u32) -> SchemaId {
        let policy = self.dialect.identifier_policy();
        let folded = policy.fold_cow(name);
        if let Some(&id) = self.schema_index.get(folded.as_ref()) {
            return id;
        }
        let id = SchemaId::from(self.next_id());
        self.diagram.schemas.insert(
            id,
            Schema {
                id,
                source: self.source,
                name: name.to_string(),
                comment: None,
                comparison: sqlly_diagram_model::NameComparison::from_dialect(self.dialect),
            },
        );
        self.schema_index.insert(folded.into_owned(), id);
        if self.default_schema_id.is_none()
            && policy.matches(name, default_schema_name(self.dialect))
        {
            self.default_schema_id = Some(id);
        }
        let _ = (line, column);
        id
    }

    /// The schema that owns unqualified objects: a single empty-name
    /// namespace for flat engines, the engine default for schema engines.
    fn default_schema(&mut self) -> SchemaId {
        if let Some(id) = self.default_schema_id {
            return id;
        }
        let default_name = default_schema_name(self.dialect);
        let id = self.get_or_create_schema(default_name, 0, 0);
        self.default_schema_id = Some(id);
        id
    }

    fn find_entity(&self, schema: Option<&str>, table: &str) -> Option<EntityId> {
        let policy = self.dialect.identifier_policy();
        match schema {
            Some(s) => {
                let key = (policy.fold(s), policy.fold(table));
                self.entity_index.get(&key).copied()
            }
            None => self
                .default_entity_index
                .get(policy.fold_cow(table).as_ref())
                .copied(),
        }
    }

    fn map_create_table(&mut self, slice: &StatementSlice<'_>, ct: &CreateTable) {
        let Some(parts) = self.object_name_parts(&ct.name, slice) else {
            return;
        };
        if let Some(query) = &ct.query {
            self.diagnose(
                DiagnosticSeverity::Error,
                "ddl_unsupported_construct",
                "CREATE TABLE AS SELECT is not modeled; the statement was retained as opaque source",
                slice.line,
                slice.column,
            );
            self.opaque.push(OpaqueStatement {
                sql: slice.text.to_owned(),
                line: slice.line,
                column: slice.column,
                reason: format!("create-table-as with query: {query}"),
            });
            return;
        }
        let Some((schema_name, table_name)) = self.split_qualified(&parts, slice, "table") else {
            return;
        };
        let existing_id = self.find_entity(schema_name.as_deref(), &table_name);
        if existing_id.is_some() && !self.merge_mode {
            self.diagnose(
                DiagnosticSeverity::Error,
                "ddl_duplicate_object",
                format!(
                    "table `{table_name}` is defined twice; the second definition was rejected"
                ),
                slice.line,
                slice.column,
            );
            return;
        }
        let schema_id = match &schema_name {
            Some(name) => self.get_or_create_schema(name, slice.line, slice.column),
            None => self.default_schema(),
        };
        let entity_id = existing_id.unwrap_or_else(|| EntityId::from(self.next_id()));
        let existing_entity = existing_id.and_then(|id| self.diagram.entities.get(&id).cloned());
        let mut entity = Entity {
            id: entity_id,
            schema: schema_id,
            kind: EntityKind::Table,
            name: table_name.clone(),
            columns: Vec::new(),
            column_data: BTreeMap::new(),
            constraints: BTreeMap::new(),
            indexes: BTreeMap::new(),
            comment: ct.comment.as_ref().map(comment_def_text),
            definition: None,
            source_identity: existing_entity
                .as_ref()
                .and_then(|e| e.source_identity.clone()),
        };

        for cd in &ct.columns {
            self.add_column_def(&mut entity, slice, cd);
        }
        // In merge mode, preserve existing ColumnIds for matching column names
        // so existing references, notes, and relationships stay intact.
        if let Some(ex) = &existing_entity {
            let policy = self.dialect.identifier_policy();
            let ex_cols: HashMap<String, ColumnId> = ex
                .column_data
                .values()
                .map(|c| (policy.fold(&c.name), c.id))
                .collect();
            let mut remap: HashMap<ColumnId, ColumnId> = HashMap::new();
            for new_cid in &entity.columns {
                if let Some(col) = entity.column_data.get(new_cid)
                    && let Some(&ex_cid) = ex_cols.get(policy.fold_cow(&col.name).as_ref())
                {
                    remap.insert(*new_cid, ex_cid);
                }
            }
            if !remap.is_empty() {
                for cid in &mut entity.columns {
                    if let Some(&old) = remap.get(cid) {
                        *cid = old;
                    }
                }
                let old_data = std::mem::take(&mut entity.column_data);
                for (cid, mut col) in old_data {
                    let target_id = remap.get(&cid).copied().unwrap_or(cid);
                    col.id = target_id;
                    entity.column_data.insert(target_id, col);
                }
                for constraint in entity.constraints.values_mut() {
                    for cid in &mut constraint.columns {
                        if let Some(&old) = remap.get(cid) {
                            *cid = old;
                        }
                    }
                }
            }
            // Carry over any existing columns not re-declared in the merged DDL.
            for &ex_cid in &ex.columns {
                if !entity.column_data.contains_key(&ex_cid)
                    && let Some(ex_col) = ex.column_data.get(&ex_cid)
                {
                    let mut col = ex_col.clone();
                    col.ordinal = entity.columns.len() as u32;
                    entity.columns.push(ex_cid);
                    entity.column_data.insert(ex_cid, col);
                }
            }
            // Preserve existing indexes not re-declared in this statement.
            for (iid, idx) in &ex.indexes {
                entity.indexes.entry(*iid).or_insert_with(|| idx.clone());
            }
            self.entities_updated += 1;
        }

        // Index columns now so table constraints & indexes resolve in O(1).
        self.index_entity(&entity);

        for constraint in &ct.constraints {
            self.add_table_constraint(&mut entity, slice, constraint, EnforcementMeta::default());
        }
        let table_options_comment =
            self.consume_table_options(&mut entity, slice, &ct.table_options);

        // ClickHouse table clauses: ORDER BY, PARTITION BY, PRIMARY KEY.
        if let Some(order_by) = &ct.order_by {
            self.store_vendor(&entity, "clickhouse_order_by", &order_by.to_string());
        }
        if let Some(partition_by) = &ct.partition_by {
            self.store_vendor(
                &entity,
                "clickhouse_partition_by",
                &partition_by.to_string(),
            );
        }
        if let Some(primary_key) = &ct.primary_key {
            self.store_vendor(&entity, "clickhouse_primary_key", &primary_key.to_string());
        }

        if let Some(source) = self.source {
            let qualified = qualified_name(&entity, &self.diagram.schemas);
            entity.source_identity = Some(SourceIdentity {
                source,
                qualified_name: qualified,
                object_ref: None,
                fingerprint: entity_fingerprint(&entity),
            });
        }
        let _ = table_options_comment;
        self.diagram.entities.insert(entity_id, entity);
    }

    /// Applies CREATE TABLE options; comments and engine/charset vendor
    /// properties are preserved, everything else is reported.
    fn consume_table_options(
        &mut self,
        entity: &mut Entity,
        slice: &StatementSlice<'_>,
        options: &sqlparser::ast::CreateTableOptions,
    ) -> bool {
        use sqlparser::ast::{CreateTableOptions, SqlOption};
        let list: &[SqlOption] = match options {
            CreateTableOptions::None => return false,
            CreateTableOptions::With(list)
            | CreateTableOptions::Options(list)
            | CreateTableOptions::Plain(list)
            | CreateTableOptions::TableProperties(list) => list,
        };
        let mut saw_comment = false;
        for option in list {
            match option {
                SqlOption::Comment(def) => {
                    saw_comment = true;
                    if entity.comment.is_none() {
                        entity.comment = Some(comment_def_text(def));
                    }
                }
                SqlOption::NamedParenthesizedList(list) => {
                    // MySQL `ENGINE = InnoDB` and ClickHouse engines such as
                    // `ENGINE = ReplacingMergeTree(ver)`.
                    let key_name = list.key.value.to_ascii_lowercase();
                    let args = list
                        .values
                        .iter()
                        .map(|v| v.value.clone())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let value_text = match (&list.name, list.values.is_empty()) {
                        (Some(name), true) => name.value.clone(),
                        (Some(name), false) => format!("{}({args})", name.value),
                        (None, _) => args,
                    };
                    if key_name == "engine" {
                        self.store_vendor(entity, "table_engine", &value_text);
                    } else {
                        self.diagnose(
                            DiagnosticSeverity::Warning,
                            "ddl_dropped_property",
                            format!(
                                "table option `{key_name} = {value_text}` is not modeled; dropped"
                            ),
                            slice.line,
                            slice.column,
                        );
                    }
                }
                SqlOption::KeyValue { key, value } => {
                    let key_name = key.to_string().to_ascii_lowercase();
                    let value_text = value.to_string();
                    if matches!(key_name.as_str(), "engine" | "engine_type") {
                        self.store_vendor(entity, "table_engine", &value_text);
                    } else if matches!(
                        key_name.as_str(),
                        "charset" | "character_set" | "default charset" | "collate" | "collation"
                    ) {
                        // Preserve the ready-to-emit clause text.
                        self.store_vendor(
                            entity,
                            "table_charset",
                            &format!("{key_name}={value_text}"),
                        );
                    } else {
                        self.diagnose(
                            DiagnosticSeverity::Warning,
                            "ddl_dropped_property",
                            format!(
                                "table option `{key_name} = {value_text}` is not modeled; dropped"
                            ),
                            slice.line,
                            slice.column,
                        );
                    }
                }
                other => {
                    self.diagnose(
                        DiagnosticSeverity::Warning,
                        "ddl_dropped_property",
                        format!("table option `{other}` is not modeled; dropped"),
                        slice.line,
                        slice.column,
                    );
                }
            }
        }
        saw_comment
    }

    /// Preserves a vendor property on the entity via the diagram extension
    /// bag (`io.sqlly.ddl` namespace, key `<kind>.<entity-id>`), so
    /// same-dialect emission can restore it.
    fn store_vendor(&mut self, entity: &Entity, kind: &str, value: &str) {
        let key = format!("{kind}.{}", entity.id);
        let _ = self
            .diagram
            .extensions
            .insert("io.sqlly.ddl", &key, serde_json::json!(value));
    }

    fn add_column_def(
        &mut self,
        entity: &mut Entity,
        slice: &StatementSlice<'_>,
        cd: &sqlparser::ast::ColumnDef,
    ) {
        let spec = normalize_data_type(&cd.data_type);
        let mut column = Column {
            id: sqlly_diagram_model::ColumnId::from(self.next_id()),
            name: cd.name.value.clone(),
            ordinal: entity.columns.len() as u32,
            normalized_type: spec.name,
            raw_type: spec.raw,
            length: spec.length,
            precision: spec.precision,
            scale: spec.scale,
            nullable: true,
            default: None,
            generation: None,
            collation: None,
            comment: None,
        };
        for option in &cd.options {
            self.add_column_option(entity, &mut column, slice, option);
        }
        entity.columns.push(column.id);
        entity.column_data.insert(column.id, column);
    }

    #[allow(clippy::too_many_lines)]
    fn add_column_option(
        &mut self,
        entity: &mut Entity,
        column: &mut Column,
        slice: &StatementSlice<'_>,
        option: &sqlparser::ast::ColumnOptionDef,
    ) {
        use sqlparser::ast::ColumnOption;
        match &option.option {
            ColumnOption::Null => column.nullable = true,
            ColumnOption::NotNull => column.nullable = false,
            ColumnOption::Default(expr) => {
                column.default = Some(expr_kind(expr));
            }
            ColumnOption::PrimaryKey(pk) => {
                let id = ConstraintId::from(self.next_id());
                entity.constraints.insert(
                    id,
                    Constraint {
                        id,
                        kind: ConstraintKind::PrimaryKey,
                        columns: vec![column.id],
                        name: pk.name.as_ref().map(|n| n.value.clone()),
                        expression: None,
                        enforcement: EnforcementMeta::default(),
                    },
                );
            }
            ColumnOption::Unique(uq) => {
                let id = ConstraintId::from(self.next_id());
                entity.constraints.insert(
                    id,
                    Constraint {
                        id,
                        kind: ConstraintKind::Unique,
                        columns: vec![column.id],
                        name: uq.name.as_ref().map(|n| n.value.clone()),
                        expression: None,
                        enforcement: EnforcementMeta::default(),
                    },
                );
            }
            ColumnOption::Check(check) => {
                let id = ConstraintId::from(self.next_id());
                entity.constraints.insert(
                    id,
                    Constraint {
                        id,
                        kind: ConstraintKind::Check,
                        columns: vec![column.id],
                        name: check.name.as_ref().map(|n| n.value.clone()),
                        expression: Some(check.expr.to_string()),
                        enforcement: enforcement_meta(check.enforced),
                    },
                );
            }
            ColumnOption::ForeignKey(fk) => self.pending_column_fk(entity, column, slice, fk),
            ColumnOption::Collation(name) => {
                column.collation = Some(name.to_string());
            }
            ColumnOption::Comment(text) => {
                column.comment = Some(text.clone());
            }
            ColumnOption::Generated {
                generated_as,
                sequence_options,
                generation_expr,
                generation_expr_mode,
                ..
            } => {
                let expr = generation_expr.as_ref().map(|e| e.to_string());
                if generation_expr.is_none() || sequence_options.is_some() {
                    // GENERATED … AS IDENTITY / BY DEFAULT AS IDENTITY.
                    column.generation = Some(GenerationKind::Identity);
                } else {
                    let stored =
                        matches!(
                            generation_expr_mode,
                            Some(sqlparser::ast::GeneratedExpressionMode::Stored)
                        ) || matches!(generated_as, sqlparser::ast::GeneratedAs::ExpStored);
                    column.generation = Some(GenerationKind::Computed { stored });
                }
                if let Some(expr) = expr {
                    column.default = Some(DefaultExpr::Expression(expr));
                }
            }
            ColumnOption::Identity(_) => {
                column.generation = Some(GenerationKind::Identity);
            }
            ColumnOption::Materialized(expr) => {
                // ClickHouse: computed on insert, always stored.
                column.generation = Some(GenerationKind::Computed { stored: true });
                column.default = Some(DefaultExpr::Expression(expr.to_string()));
            }
            ColumnOption::Alias(expr) => {
                // ClickHouse ALIAS column: virtual, not stored.
                column.generation = Some(GenerationKind::Computed { stored: false });
                column.default = Some(DefaultExpr::Expression(expr.to_string()));
            }
            ColumnOption::CharacterSet(name) => {
                // MySQL per-column charset: preserved for re-emission.
                let key = format!("column_charset.{}", column.id);
                let _ = self.diagram.extensions.insert(
                    "io.sqlly.ddl",
                    &key,
                    serde_json::json!(name.to_string()),
                );
            }
            ColumnOption::DialectSpecific(tokens) => {
                let text = tokens
                    .iter()
                    .map(|t| t.to_string())
                    .collect::<Vec<_>>()
                    .join(" ")
                    .to_ascii_uppercase();
                if text.contains("AUTO_INCREMENT") || text.contains("AUTOINCREMENT") {
                    column.generation = Some(GenerationKind::Identity);
                } else {
                    self.diagnose(
                        DiagnosticSeverity::Warning,
                        "ddl_dropped_property",
                        format!(
                            "column option `{text}` on `{}` is not modeled; dropped",
                            column.name
                        ),
                        slice.line,
                        slice.column,
                    );
                }
            }
            other => {
                self.diagnose(
                    DiagnosticSeverity::Warning,
                    "ddl_dropped_property",
                    format!(
                        "column option `{other}` on `{}` is not modeled; dropped",
                        column.name
                    ),
                    slice.line,
                    slice.column,
                );
            }
        }
    }

    fn pending_column_fk(
        &mut self,
        entity: &mut Entity,
        column: &Column,
        slice: &StatementSlice<'_>,
        fk: &sqlparser::ast::ForeignKeyConstraint,
    ) {
        let target = match self.object_name_parts(&fk.foreign_table, slice) {
            Some(parts) => parts,
            None => return,
        };
        let ref_columns: Vec<String> = fk
            .referred_columns
            .iter()
            .map(|c| c.value.clone())
            .collect();
        if !fk.columns.is_empty() && fk.columns.len() != ref_columns.len() {
            self.diagnose(
                DiagnosticSeverity::Error,
                "ddl_unresolved_reference",
                format!(
                    "foreign key on `{}` pairs {} columns with {} referenced columns",
                    column.name,
                    fk.columns.len(),
                    ref_columns.len()
                ),
                slice.line,
                slice.column,
            );
            return;
        }
        let constraint_id = ConstraintId::from(self.next_id());
        let relationship_id = RelationshipId::from(self.next_id());
        entity.constraints.insert(
            constraint_id,
            Constraint {
                id: constraint_id,
                kind: ConstraintKind::ForeignKey {
                    // Resolved after the full script is parsed; an unresolvable
                    // target removes the constraint with an error diagnostic.
                    ref_entity: EntityId::from(self.next_id()),
                    ref_columns: Vec::new(),
                    on_delete: fk.on_delete.map(map_ref_action),
                    on_update: fk.on_update.map(map_ref_action),
                },
                columns: vec![column.id],
                name: fk.name.as_ref().map(|n| n.value.clone()),
                expression: None,
                enforcement: EnforcementMeta::default(),
            },
        );
        self.pending_fks.push(PendingFk {
            child_entity: entity.id,
            constraint_id,
            relationship_id,
            target,
            ref_columns,
            on_delete: fk.on_delete.map(map_ref_action),
            on_update: fk.on_update.map(map_ref_action),
            line: slice.line,
            column: slice.column,
        });
    }

    fn add_table_constraint(
        &mut self,
        entity: &mut Entity,
        slice: &StatementSlice<'_>,
        constraint: &TableConstraint,
        enforcement: EnforcementMeta,
    ) {
        match constraint {
            TableConstraint::PrimaryKey(pk) => {
                let Some(columns) = self.index_columns(entity, slice, &pk.columns, "PRIMARY KEY")
                else {
                    return;
                };
                if let Some(method) = index_method_name(&pk.index_type) {
                    self.diagnose(
                        DiagnosticSeverity::Warning,
                        "ddl_dropped_property",
                        format!("PRIMARY KEY index method `{method}` is not modeled; dropped"),
                        slice.line,
                        slice.column,
                    );
                }
                if !pk.include.is_empty() {
                    self.diagnose(
                        DiagnosticSeverity::Warning,
                        "ddl_dropped_property",
                        "PRIMARY KEY INCLUDE list is not modeled; dropped",
                        slice.line,
                        slice.column,
                    );
                }
                let id = ConstraintId::from(self.next_id());
                entity.constraints.insert(
                    id,
                    Constraint {
                        id,
                        kind: ConstraintKind::PrimaryKey,
                        columns,
                        name: pk.name.as_ref().map(|n| n.value.clone()),
                        expression: None,
                        enforcement,
                    },
                );
            }
            TableConstraint::Unique(uq) => {
                let Some(columns) = self.index_columns(entity, slice, &uq.columns, "UNIQUE") else {
                    return;
                };
                let id = ConstraintId::from(self.next_id());
                entity.constraints.insert(
                    id,
                    Constraint {
                        id,
                        kind: ConstraintKind::Unique,
                        columns,
                        name: uq.name.as_ref().map(|n| n.value.clone()),
                        expression: None,
                        enforcement,
                    },
                );
            }
            TableConstraint::Check(check) => {
                let id = ConstraintId::from(self.next_id());
                let columns = self.free_expr_columns(entity, &check.expr);
                entity.constraints.insert(
                    id,
                    Constraint {
                        id,
                        kind: ConstraintKind::Check,
                        columns,
                        name: check.name.as_ref().map(|n| n.value.clone()),
                        expression: Some(check.expr.to_string()),
                        enforcement: EnforcementMeta {
                            enforced: enforcement.enforced && check.enforced.unwrap_or(true),
                            validated: enforcement.validated,
                        },
                    },
                );
            }
            TableConstraint::ForeignKey(fk) => {
                let target = match self.object_name_parts(&fk.foreign_table, slice) {
                    Some(parts) => parts,
                    None => return,
                };
                let columns = self.ident_columns(entity, slice, &fk.columns, "FOREIGN KEY");
                let ref_columns: Vec<String> = fk
                    .referred_columns
                    .iter()
                    .map(|c| c.value.clone())
                    .collect();
                if columns.is_empty()
                    || ref_columns.is_empty()
                    || columns.len() != ref_columns.len()
                {
                    self.diagnose(
                        DiagnosticSeverity::Error,
                        "ddl_unresolved_reference",
                        format!(
                            "foreign key pairs {} columns with {} referenced columns",
                            columns.len(),
                            ref_columns.len()
                        ),
                        slice.line,
                        slice.column,
                    );
                    return;
                }
                let constraint_id = ConstraintId::from(self.next_id());
                let relationship_id = RelationshipId::from(self.next_id());
                entity.constraints.insert(
                    constraint_id,
                    Constraint {
                        id: constraint_id,
                        kind: ConstraintKind::ForeignKey {
                            ref_entity: EntityId::from(self.next_id()),
                            ref_columns: Vec::new(),
                            on_delete: fk.on_delete.map(map_ref_action),
                            on_update: fk.on_update.map(map_ref_action),
                        },
                        columns,
                        name: fk.name.as_ref().map(|n| n.value.clone()),
                        expression: None,
                        enforcement,
                    },
                );
                self.pending_fks.push(PendingFk {
                    child_entity: entity.id,
                    constraint_id,
                    relationship_id,
                    target,
                    ref_columns,
                    on_delete: fk.on_delete.map(map_ref_action),
                    on_update: fk.on_update.map(map_ref_action),
                    line: slice.line,
                    column: slice.column,
                });
            }
            TableConstraint::Index(idx) => {
                let Some(keys) = self.index_keys(entity, slice, &idx.columns, "index") else {
                    return;
                };
                let name =
                    self.generated_index_name(entity, idx.name.as_ref().map(|n| n.value.clone()));
                let id = IndexId::from(self.next_id());
                entity.indexes.insert(
                    id,
                    Index {
                        id,
                        name,
                        method: index_method_name(&idx.index_type).map(str::to_string),
                        keys,
                        includes: Vec::new(),
                        predicate: None,
                        unique: false,
                        vendor_properties: BTreeMap::new(),
                    },
                );
            }
            TableConstraint::FulltextOrSpatial(ft) => {
                let Some(keys) = self.index_keys(entity, slice, &ft.columns, "fulltext/spatial")
                else {
                    return;
                };
                let name = self.generated_index_name(
                    entity,
                    ft.opt_index_name.as_ref().map(|n| n.value.clone()),
                );
                let id = IndexId::from(self.next_id());
                entity.indexes.insert(
                    id,
                    Index {
                        id,
                        name,
                        method: Some(if ft.fulltext { "fulltext" } else { "spatial" }.to_string()),
                        keys,
                        includes: Vec::new(),
                        predicate: None,
                        unique: false,
                        vendor_properties: BTreeMap::new(),
                    },
                );
            }
            TableConstraint::PrimaryKeyUsingIndex(c) | TableConstraint::UniqueUsingIndex(c) => {
                self.diagnose(
                    DiagnosticSeverity::Warning,
                    "ddl_unsupported_construct",
                    format!(
                        "{} USING INDEX is not modeled exactly; imported as a plain {} constraint on the referenced index name",
                        constraint_kind_label(constraint),
                        constraint_kind_label(constraint)
                    ),
                    slice.line,
                    slice.column,
                );
                let id = ConstraintId::from(self.next_id());
                let kind = if matches!(constraint, TableConstraint::PrimaryKeyUsingIndex(_)) {
                    ConstraintKind::PrimaryKey
                } else {
                    ConstraintKind::Unique
                };
                let expression = Some(c.index_name.value.clone());
                entity.constraints.insert(
                    id,
                    Constraint {
                        id,
                        kind,
                        columns: Vec::new(),
                        name: c.name.as_ref().map(|n| n.value.clone()),
                        expression,
                        enforcement,
                    },
                );
            }
            TableConstraint::Exclude(_) => {
                self.diagnose(
                    DiagnosticSeverity::Warning,
                    "ddl_unsupported_construct",
                    "EXCLUDE constraint is not supported; rejected explicitly (not modeled)",
                    slice.line,
                    slice.column,
                );
            }
        }
    }

    /// Resolves `IndexColumn` list to column IDs; expression keys are not
    /// modeled for constraints and are rejected with a diagnostic.
    fn index_columns(
        &mut self,
        entity: &Entity,
        slice: &StatementSlice<'_>,
        columns: &[sqlparser::ast::IndexColumn],
        what: &str,
    ) -> Option<Vec<ColumnId>> {
        let mut ids = Vec::with_capacity(columns.len());
        for col in columns {
            match &col.column.expr {
                sqlparser::ast::Expr::Identifier(ident) => {
                    match self.find_column_id(entity, &ident.value) {
                        Some(cid) => ids.push(cid),
                        None => {
                            self.diagnose(
                                DiagnosticSeverity::Error,
                                "ddl_unresolved_reference",
                                format!(
                                    "{what} references column `{}` which does not exist on `{}`",
                                    ident.value, entity.name
                                ),
                                slice.line,
                                slice.column,
                            );
                            return None;
                        }
                    }
                }
                other => {
                    self.diagnose(
                        DiagnosticSeverity::Warning,
                        "ddl_unsupported_construct",
                        format!("{what} uses an expression key ({other}); expression keys are not modeled for constraints"),
                        slice.line,
                        slice.column,
                    );
                    return None;
                }
            }
        }
        Some(ids)
    }

    /// Resolves a plain identifier list to column IDs (foreign keys).
    fn ident_columns(
        &mut self,
        entity: &Entity,
        slice: &StatementSlice<'_>,
        columns: &[sqlparser::ast::Ident],
        what: &str,
    ) -> Vec<ColumnId> {
        let mut ids = Vec::with_capacity(columns.len());
        for ident in columns {
            match self.find_column_id(entity, &ident.value) {
                Some(cid) => ids.push(cid),
                None => {
                    self.diagnose(
                        DiagnosticSeverity::Error,
                        "ddl_unresolved_reference",
                        format!(
                            "{what} references column `{}` which does not exist on `{}`",
                            ident.value, entity.name
                        ),
                        slice.line,
                        slice.column,
                    );
                }
            }
        }
        ids
    }

    /// Resolves index keys (column or expression) into `IndexKey`s.
    fn index_keys(
        &mut self,
        entity: &Entity,
        slice: &StatementSlice<'_>,
        columns: &[sqlparser::ast::IndexColumn],
        what: &str,
    ) -> Option<Vec<IndexKey>> {
        let mut keys = Vec::with_capacity(columns.len());
        for col in columns {
            let direction = match col.column.options.sort {
                Some(sqlparser::ast::OrderBySort::Asc) => Some(SortDirection::Asc),
                Some(sqlparser::ast::OrderBySort::Desc) => Some(SortDirection::Desc),
                Some(sqlparser::ast::OrderBySort::Using(_)) => {
                    self.diagnose(
                        DiagnosticSeverity::Warning,
                        "ddl_dropped_property",
                        format!("{what} key uses `USING <operator>` sort; direction dropped"),
                        slice.line,
                        slice.column,
                    );
                    None
                }
                None => None,
            };
            if col.column.options.nulls_first.is_some() {
                self.diagnose(
                    DiagnosticSeverity::Warning,
                    "ddl_dropped_property",
                    format!("{what} key NULLS FIRST/LAST is not modeled; dropped"),
                    slice.line,
                    slice.column,
                );
            }
            match &col.column.expr {
                sqlparser::ast::Expr::Identifier(ident) => {
                    match self.find_column_id(entity, &ident.value) {
                        Some(cid) => keys.push(IndexKey {
                            column: Some(cid),
                            direction,
                            expression: None,
                        }),
                        None => {
                            self.diagnose(
                                DiagnosticSeverity::Error,
                                "ddl_unresolved_reference",
                                format!(
                                    "{what} references column `{}` which does not exist on `{}`",
                                    ident.value, entity.name
                                ),
                                slice.line,
                                slice.column,
                            );
                            return None;
                        }
                    }
                }
                other => {
                    keys.push(IndexKey {
                        column: None,
                        direction,
                        expression: Some(other.to_string()),
                    });
                }
            }
            if let Some(opclass) = &col.operator_class {
                self.diagnose(
                    DiagnosticSeverity::Warning,
                    "ddl_dropped_property",
                    format!("{what} key operator class `{opclass}` is only re-emitted for PostgreSQL; preserved as a vendor property"),
                    slice.line,
                    slice.column,
                );
            }
        }
        Some(keys)
    }

    /// Best-effort column membership for a CHECK expression: the identifier
    /// columns mentioned at the top level of the expression.
    fn free_expr_columns(&self, entity: &Entity, expr: &sqlparser::ast::Expr) -> Vec<ColumnId> {
        let mut ids = Vec::new();
        collect_identifier_columns(expr, &mut |name| {
            if let Some(cid) = self.find_column_id(entity, name) {
                ids.push(cid);
            }
        });
        ids
    }

    fn generated_index_name(&mut self, entity: &Entity, name: Option<String>) -> String {
        if let Some(name) = name {
            return name;
        }
        self.unnamed_counter += 1;
        let candidate = format!("idx_{}_{}", entity.name, self.unnamed_counter);
        if entity
            .indexes
            .values()
            .any(|i| self.same_name(&i.name, &candidate))
        {
            format!("{candidate}_{}", self.unnamed_counter)
        } else {
            candidate
        }
    }

    fn map_create_index(&mut self, slice: &StatementSlice<'_>, ci: &CreateIndex) {
        let Some(parts) = self.object_name_parts(&ci.table_name, slice) else {
            return;
        };
        let Some((schema_name, table_name)) = self.split_qualified(&parts, slice, "table") else {
            return;
        };
        let Some(entity_id) = self.find_entity(schema_name.as_deref(), &table_name) else {
            self.diagnose(
                DiagnosticSeverity::Error,
                "ddl_unresolved_reference",
                format!("CREATE INDEX targets table `{table_name}` which does not exist"),
                slice.line,
                slice.column,
            );
            return;
        };
        // Zero-clone temporary detach: remove entity, mutate in place, always reinsert.
        let Some(mut entity) = self.diagram.entities.remove(&entity_id) else {
            return;
        };
        self.apply_create_index(&mut entity, slice, ci);
        self.diagram.entities.insert(entity_id, entity);
    }

    fn apply_create_index(
        &mut self,
        entity: &mut Entity,
        slice: &StatementSlice<'_>,
        ci: &CreateIndex,
    ) {
        let Some(keys) = self.index_keys(entity, slice, &ci.columns, "index") else {
            return;
        };
        let mut includes = Vec::with_capacity(ci.include.len());
        for included in &ci.include {
            match self.find_column_id(entity, &included.value) {
                Some(cid) => includes.push(cid),
                None => {
                    self.diagnose(
                        DiagnosticSeverity::Error,
                        "ddl_unresolved_reference",
                        format!(
                            "index INCLUDE column `{}` does not exist on `{}`",
                            included.value, entity.name
                        ),
                        slice.line,
                        slice.column,
                    );
                    return;
                }
            }
        }
        let method = index_method_name(&ci.using).map(str::to_string);
        if let Some(method) = &method
            && !method_allowed(self.dialect, method)
        {
            self.diagnose(
                DiagnosticSeverity::Warning,
                "ddl_dropped_property",
                format!(
                    "index method `{method}` has no meaning on {}; dropped",
                    self.dialect.display_name()
                ),
                slice.line,
                slice.column,
            );
        }
        let name = ci
            .name
            .as_ref()
            .and_then(|n| n.0.last())
            .and_then(|p| p.as_ident())
            .map(|i| i.value.clone())
            .unwrap_or_else(|| format!("idx_{}", entity.name));
        let mut vendor_properties = BTreeMap::new();
        if let Some(nd) = ci.nulls_distinct {
            vendor_properties.insert("nulls_distinct".to_string(), nd.to_string());
        }
        if !ci.with.is_empty() {
            let rendered = ci
                .with
                .iter()
                .map(|e| e.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            vendor_properties.insert("with".to_string(), rendered);
        }
        let index = Index {
            id: IndexId::from(self.next_id()),
            name,
            method,
            keys,
            includes,
            predicate: ci.predicate.as_ref().map(|p| p.to_string()),
            unique: ci.unique,
            vendor_properties,
        };
        entity.indexes.insert(index.id, index);
    }

    fn map_create_view(&mut self, slice: &StatementSlice<'_>, cv: &CreateView) {
        let Some(parts) = self.object_name_parts(&cv.name, slice) else {
            return;
        };
        let Some((schema_name, view_name)) = self.split_qualified(&parts, slice, "view") else {
            return;
        };
        if self
            .find_entity(schema_name.as_deref(), &view_name)
            .is_some()
        {
            self.diagnose(
                DiagnosticSeverity::Error,
                "ddl_duplicate_object",
                format!("view `{view_name}` is defined twice; the second definition was rejected"),
                slice.line,
                slice.column,
            );
            return;
        }
        let schema_id = match &schema_name {
            Some(name) => self.get_or_create_schema(name, slice.line, slice.column),
            None => self.default_schema(),
        };
        let mut entity = Entity {
            id: EntityId::from(self.next_id()),
            schema: schema_id,
            kind: if cv.materialized {
                EntityKind::MaterializedView
            } else {
                EntityKind::View
            },
            name: view_name.clone(),
            columns: Vec::new(),
            column_data: BTreeMap::new(),
            constraints: BTreeMap::new(),
            indexes: BTreeMap::new(),
            comment: cv.comment.clone(),
            definition: Some(cv.query.to_string()),
            source_identity: None,
        };
        for vcd in &cv.columns {
            let mut column = Column {
                id: sqlly_diagram_model::ColumnId::from(self.next_id()),
                name: vcd.name.value.clone(),
                ordinal: entity.columns.len() as u32,
                normalized_type: String::new(),
                raw_type: String::new(),
                length: None,
                precision: None,
                scale: None,
                nullable: true,
                default: None,
                generation: None,
                collation: None,
                comment: None,
            };
            if let Some(dt) = &vcd.data_type {
                let spec = normalize_data_type(dt);
                column.normalized_type = spec.name;
                column.raw_type = spec.raw;
                column.length = spec.length;
                column.precision = spec.precision;
                column.scale = spec.scale;
            }
            entity.columns.push(column.id);
            entity.column_data.insert(column.id, column);
        }
        if cv.materialized && !self.dialect_supports_materialized_views() {
            self.diagnose(
                DiagnosticSeverity::Warning,
                "ddl_unsupported_construct",
                format!(
                    "materialized views are not a {} concept; imported as a plain view with its definition",
                    self.dialect.display_name()
                ),
                slice.line,
                slice.column,
            );
            entity.kind = EntityKind::View;
        }
        if let Some(source) = self.source {
            let qualified = qualified_name(&entity, &self.diagram.schemas);
            entity.source_identity = Some(SourceIdentity {
                source,
                qualified_name: qualified,
                object_ref: None,
                fingerprint: entity_fingerprint(&entity),
            });
        }
        self.index_entity(&entity);
        self.diagram.entities.insert(entity.id, entity);
    }

    fn dialect_supports_materialized_views(&self) -> bool {
        matches!(self.dialect, Dialect::Postgres | Dialect::CockroachDb)
    }

    fn map_create_schema(
        &mut self,
        slice: &StatementSlice<'_>,
        schema_name: &sqlparser::ast::SchemaName,
    ) {
        match schema_name {
            sqlparser::ast::SchemaName::Simple(name) => {
                let Some(parts) = self.object_name_parts(name, slice) else {
                    return;
                };
                match parts.first() {
                    Some(schema) => {
                        self.get_or_create_schema(schema, slice.line, slice.column);
                    }
                    None => self.diagnose(
                        DiagnosticSeverity::Warning,
                        "ddl_unsupported_construct",
                        "CREATE SCHEMA with an empty name is not modeled",
                        slice.line,
                        slice.column,
                    ),
                }
            }
            sqlparser::ast::SchemaName::UnnamedAuthorization(_) => self.diagnose(
                DiagnosticSeverity::Warning,
                "ddl_unsupported_construct",
                "CREATE SCHEMA AUTHORIZATION without a name is not modeled",
                slice.line,
                slice.column,
            ),
            sqlparser::ast::SchemaName::NamedAuthorization(_, _) => self.diagnose(
                DiagnosticSeverity::Warning,
                "ddl_unsupported_construct",
                "CREATE SCHEMA ... AUTHORIZATION is not modeled (owner dropped)",
                slice.line,
                slice.column,
            ),
        }
    }

    fn map_create_type(
        &mut self,
        slice: &StatementSlice<'_>,
        name: &ObjectName,
        representation: Option<&UserDefinedTypeRepresentation>,
    ) {
        let Some(parts) = self.object_name_parts(name, slice) else {
            return;
        };
        let Some((schema_name, type_name)) = self.split_qualified(&parts, slice, "type") else {
            return;
        };
        let schema_id = schema_name
            .as_ref()
            .map(|s| self.get_or_create_schema(s, slice.line, slice.column));
        let (kind, definition) = match representation {
            Some(UserDefinedTypeRepresentation::Enum { labels }) => {
                let rendered = labels
                    .iter()
                    .map(|l| format!("'{}'", l.value.replace('\'', "''")))
                    .collect::<Vec<_>>()
                    .join(", ");
                (CustomTypeKind::Enum, format!("AS ENUM ({rendered})"))
            }
            Some(UserDefinedTypeRepresentation::Composite { attributes }) => {
                let rendered = attributes
                    .iter()
                    .map(|a| {
                        if let Some(collation) = &a.collation {
                            format!("{} {} COLLATE {}", a.name.value, a.data_type, collation)
                        } else {
                            format!("{} {}", a.name.value, a.data_type)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                (CustomTypeKind::Composite, format!("AS ({rendered})"))
            }
            Some(other) => (CustomTypeKind::Opaque, other.to_string()),
            None => (CustomTypeKind::Opaque, String::new()),
        };
        let type_id = TypeId::from(self.next_id());
        self.diagram.custom_types.insert(
            type_id,
            CustomType {
                id: type_id,
                schema: schema_id,
                name: type_name,
                kind,
                definition: if definition.is_empty() {
                    None
                } else {
                    Some(definition)
                },
                dependencies: Vec::new(),
            },
        );
    }

    fn map_comment(
        &mut self,
        slice: &StatementSlice<'_>,
        object_type: &CommentObject,
        object_name: &ObjectName,
        comment: Option<&str>,
    ) {
        let Some(parts) = self.object_name_parts(object_name, slice) else {
            return;
        };
        let comment = match comment {
            Some(text) => text.to_string(),
            None => return, // `COMMENT ON x IS NULL`: nothing to store.
        };
        match object_type {
            CommentObject::Table | CommentObject::View | CommentObject::MaterializedView => {
                let (schema, table) = match parts.len() {
                    1 => (None, parts[0].as_str()),
                    _ => (
                        Some(parts[parts.len() - 2].as_str()),
                        parts[parts.len() - 1].as_str(),
                    ),
                };
                match self.find_entity(schema, table) {
                    Some(id) => {
                        if let Some(e) = self.diagram.entities.get_mut(&id) {
                            e.comment = Some(comment);
                        }
                    }
                    None => self.diagnose(
                        DiagnosticSeverity::Error,
                        "ddl_unresolved_reference",
                        format!("comment targets `{table}` which does not exist"),
                        slice.line,
                        slice.column,
                    ),
                }
            }
            CommentObject::Column => {
                if parts.len() < 2 {
                    self.diagnose(
                        DiagnosticSeverity::Warning,
                        "ddl_unsupported_construct",
                        "COMMENT ON COLUMN with a bare name is not modeled",
                        slice.line,
                        slice.column,
                    );
                    return;
                }
                let table = parts[parts.len() - 2].as_str();
                let column_name = parts[parts.len() - 1].as_str();
                let schema = if parts.len() >= 3 {
                    Some(parts[parts.len() - 3].as_str())
                } else {
                    None
                };
                let entity_id = self.find_entity(schema, table);
                let col_id = entity_id.and_then(|eid| {
                    let policy = self.dialect.identifier_policy();
                    self.column_index
                        .get(&eid)
                        .and_then(|cols| cols.get(policy.fold_cow(column_name).as_ref()).copied())
                });
                match (entity_id, col_id) {
                    (Some(eid), Some(cid)) => {
                        if let Some(entity) = self.diagram.entities.get_mut(&eid)
                            && let Some(c) = entity.column_data.get_mut(&cid)
                        {
                            c.comment = Some(comment);
                        }
                    }
                    _ => self.diagnose(
                        DiagnosticSeverity::Error,
                        "ddl_unresolved_reference",
                        format!(
                            "comment targets column `{column_name}` which does not exist on `{table}`"
                        ),
                        slice.line,
                        slice.column,
                    ),
                }
            }
            other => self.diagnose(
                DiagnosticSeverity::Info,
                "ddl_ignored_admin",
                format!("comment on {other:?} ignored (object kind is not modeled)"),
                slice.line,
                slice.column,
            ),
        }
    }

    fn map_alter_table(
        &mut self,
        slice: &StatementSlice<'_>,
        name: &ObjectName,
        operation: &sqlparser::ast::AlterTableOperation,
    ) {
        let Some(parts) = self.object_name_parts(name, slice) else {
            return;
        };
        let Some((schema_name, table_name)) = self.split_qualified(&parts, slice, "table") else {
            return;
        };
        let Some(entity_id) = self.find_entity(schema_name.as_deref(), &table_name) else {
            self.diagnose(
                DiagnosticSeverity::Error,
                "ddl_unresolved_reference",
                format!("ALTER TABLE targets `{table_name}` which does not exist"),
                slice.line,
                slice.column,
            );
            return;
        };
        match operation {
            sqlparser::ast::AlterTableOperation::AddConstraint {
                constraint,
                not_valid,
            } => {
                let enforcement = EnforcementMeta {
                    enforced: true,
                    validated: !*not_valid,
                };
                let Some(mut entity) = self.diagram.entities.remove(&entity_id) else {
                    return;
                };
                self.add_table_constraint(&mut entity, slice, constraint, enforcement);
                self.diagram.entities.insert(entity_id, entity);
            }
            sqlparser::ast::AlterTableOperation::AddColumn { column_def, .. } => {
                let Some(mut entity) = self.diagram.entities.remove(&entity_id) else {
                    return;
                };
                self.add_column_def(&mut entity, slice, column_def);
                if let Some(&new_cid) = entity.columns.last()
                    && let Some(col) = entity.column_data.get(&new_cid)
                {
                    let folded = self.dialect.identifier_policy().fold(&col.name);
                    self.column_index
                        .entry(entity_id)
                        .or_default()
                        .entry(folded)
                        .or_insert(new_cid);
                }
                self.diagram.entities.insert(entity_id, entity);
            }
            other => self.diagnose(
                DiagnosticSeverity::Warning,
                "ddl_unsupported_construct",
                format!(
                    "ALTER TABLE operation `{other}` is not modeled; dropped with this diagnostic"
                ),
                slice.line,
                slice.column,
            ),
        }
    }

    /// Resolves pending foreign keys against the completed entity set.
    fn resolve_foreign_keys(&mut self) {
        let pending = std::mem::take(&mut self.pending_fks);
        let policy = self.dialect.identifier_policy();
        for mut fk in pending {
            let (schema, table) = split_target(&fk.target);
            let Some(target_entity) = self.find_entity(schema, table) else {
                let qualified_target = fk.target.join(".");
                self.drop_fk(
                    &mut fk,
                    &format!(
                        "references `{qualified_target}` which does not exist in the imported script"
                    ),
                );
                continue;
            };
            // Resolve referenced columns in O(1) via `column_index`.
            let mut resolved = Vec::with_capacity(fk.ref_columns.len());
            let mut missing: Option<String> = None;
            if let Some(col_map) = self.column_index.get(&target_entity) {
                for name in &fk.ref_columns {
                    match col_map.get(policy.fold_cow(name).as_ref()).copied() {
                        Some(cid) => resolved.push(cid),
                        None => {
                            missing = Some(name.clone());
                            break;
                        }
                    }
                }
            } else if let Some(first) = fk.ref_columns.first() {
                missing = Some(first.clone());
            }
            if let Some(name) = missing {
                let msg = format!("references column `{name}` which does not exist on `{table}`");
                self.drop_fk(&mut fk, &msg);
                continue;
            }
            if let Some(entity) = self.diagram.entities.get_mut(&fk.child_entity)
                && let Some(constraint) = entity.constraints.get_mut(&fk.constraint_id)
                && let ConstraintKind::ForeignKey {
                    ref_entity,
                    ref_columns,
                    ..
                } = &mut constraint.kind
            {
                *ref_entity = target_entity;
                *ref_columns = resolved.clone();
            }
            // Mirror relationship edge (model contract: FK edges mirror the
            // constraint so the canvas renders without joins).
            let child_entity = fk.child_entity;
            let child_columns = self
                .diagram
                .entities
                .get(&child_entity)
                .and_then(|e| e.constraints.get(&fk.constraint_id))
                .map(|c| c.columns.clone())
                .unwrap_or_default();
            let pairs: Vec<(sqlly_diagram_model::ColumnId, sqlly_diagram_model::ColumnId)> =
                child_columns
                    .into_iter()
                    .zip(resolved.iter().copied())
                    .collect();
            let relationship = Relationship {
                id: fk.relationship_id,
                source_entity: child_entity,
                target_entity,
                column_pairs: pairs,
                kind: RelationshipKind::ForeignKey,
                cardinality: infer_cardinality(self, child_entity, fk.constraint_id),
                on_delete: fk.on_delete,
                on_update: fk.on_update,
                provenance: match self.source {
                    Some(source) => Provenance::Imported {
                        source,
                        constraint: Some(fk.constraint_id),
                    },
                    None => Provenance::UserCreated,
                },
                constraint_name: self
                    .diagram
                    .entities
                    .get(&child_entity)
                    .and_then(|e| e.constraints.get(&fk.constraint_id))
                    .and_then(|c| c.name.clone()),
            };
            self.diagram
                .relationships
                .insert(relationship.id, relationship);
        }
    }

    /// Removes an unresolvable foreign key, loudly.
    fn drop_fk(&mut self, fk: &mut PendingFk, reason: &str) {
        self.diagnose(
            DiagnosticSeverity::Error,
            "ddl_unresolved_reference",
            format!("foreign key {}", reason),
            fk.line,
            fk.column,
        );
        if let Some(entity) = self.diagram.entities.get_mut(&fk.child_entity) {
            entity.constraints.remove(&fk.constraint_id);
        }
    }
}

fn split_target(target: &[String]) -> (Option<&str>, &str) {
    match target {
        [table] => (None, table.as_str()),
        [.., schema, table] => (Some(schema.as_str()), table.as_str()),
        [] => (None, ""),
    }
}

fn default_schema_name(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::SqlServer => "dbo",
        Dialect::Postgres | Dialect::CockroachDb => "public",
        Dialect::MySql | Dialect::MariaDb | Dialect::Sqlite | Dialect::ClickHouse => "",
    }
}

fn infer_cardinality(imp: &Importer<'_>, child: EntityId, constraint: ConstraintId) -> Cardinality {
    // One-to-one when every FK column is individually UNIQUE (a bounded,
    // deterministic approximation of the usual engine rule).
    let Some(entity) = imp.diagram.entities.get(&child) else {
        return Cardinality::ManyToOne;
    };
    let Some(constraint) = entity.constraints.get(&constraint) else {
        return Cardinality::ManyToOne;
    };
    let single_column_unique = constraint.columns.len() == 1
        && entity
            .constraints
            .values()
            .any(|c| c.kind == ConstraintKind::Unique && c.columns == constraint.columns);
    if single_column_unique {
        Cardinality::OneToOne
    } else {
        Cardinality::ManyToOne
    }
}

fn qualified_name(entity: &Entity, schemas: &BTreeMap<SchemaId, Schema>) -> String {
    match schemas.get(&entity.schema) {
        Some(schema) if !schema.name.is_empty() => format!("{}.{}", schema.name, entity.name),
        _ => entity.name.clone(),
    }
}

/// Stable per-entity fingerprint over the imported metadata (name, ordered
/// columns and their shapes, constraints), for refresh comparisons.
fn entity_fingerprint(entity: &Entity) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(entity.name.as_bytes());
    hasher.update([0]);
    for cid in &entity.columns {
        if let Some(c) = entity.column_data.get(cid) {
            hasher.update(c.name.as_bytes());
            hasher.update([1]);
            hasher.update(c.normalized_type.as_bytes());
            hasher.update([2]);
            hasher.update(c.length.unwrap_or(0).to_le_bytes());
            hasher.update(c.precision.unwrap_or(0).to_le_bytes());
            hasher.update(c.scale.unwrap_or(0).to_le_bytes());
            hasher.update([u8::from(c.nullable)]);
            hasher.update([3]);
        }
    }
    for constraint in entity.constraints.values() {
        hasher.update([4]);
        hasher.update(format!("{:?}", constraint.kind).as_bytes());
        for c in &constraint.columns {
            hasher.update(c.as_uuid().as_bytes());
        }
    }
    hasher.finalize().into()
}

/// Renders a `CommentDef` (MySQL `COMMENT '='? 'text'`) to its text.
fn comment_def_text(def: &CommentDef) -> String {
    match def {
        CommentDef::WithEq(text) | CommentDef::WithoutEq(text) => text.clone(),
    }
}

/// Classifies a statement for diagnostics (`"SELECT"`, `"GRANT"`, …) without
/// formatting giant statements like `INSERT` into a full SQL string.
fn statement_class(statement: &Statement) -> Cow<'static, str> {
    match statement {
        Statement::Insert { .. } => Cow::Borrowed("INSERT"),
        Statement::Update { .. } => Cow::Borrowed("UPDATE"),
        Statement::Delete { .. } => Cow::Borrowed("DELETE"),
        Statement::Query(q) => {
            if q.with.is_some() {
                Cow::Borrowed("WITH")
            } else {
                Cow::Borrowed("SELECT")
            }
        }
        Statement::Copy { .. } => Cow::Borrowed("COPY"),
        Statement::Merge { .. } => Cow::Borrowed("MERGE"),
        Statement::Truncate { .. } => Cow::Borrowed("TRUNCATE"),
        Statement::Call(_) => Cow::Borrowed("CALL"),
        Statement::Grant { .. } => Cow::Borrowed("GRANT"),
        Statement::Revoke { .. } => Cow::Borrowed("REVOKE"),
        Statement::Set(_) => Cow::Borrowed("SET"),
        Statement::Use { .. } => Cow::Borrowed("USE"),
        Statement::StartTransaction { begin, .. } => {
            if *begin {
                Cow::Borrowed("BEGIN")
            } else {
                Cow::Borrowed("START")
            }
        }
        Statement::Commit { .. } => Cow::Borrowed("COMMIT"),
        Statement::Rollback { .. } => Cow::Borrowed("ROLLBACK"),
        Statement::Savepoint { .. } => Cow::Borrowed("SAVEPOINT"),
        Statement::ReleaseSavepoint { .. } => Cow::Borrowed("RELEASE"),
        Statement::Lock { .. } => Cow::Borrowed("LOCK"),
        Statement::Kill { .. } => Cow::Borrowed("KILL"),
        Statement::Explain { .. } => Cow::Borrowed("EXPLAIN"),
        Statement::Analyze { .. } => Cow::Borrowed("ANALYZE"),
        Statement::Drop { .. } => Cow::Borrowed("DROP"),
        Statement::Deallocate { .. } => Cow::Borrowed("DEALLOCATE"),
        Statement::Prepare { .. } => Cow::Borrowed("PREPARE"),
        Statement::Execute { .. } => Cow::Borrowed("EXECUTE"),
        Statement::Flush { .. } => Cow::Borrowed("FLUSH"),
        Statement::OptimizeTable { .. } => Cow::Borrowed("OPTIMIZE"),
        Statement::Pragma { .. } => Cow::Borrowed("PRAGMA"),
        Statement::Assert { .. } => Cow::Borrowed("ASSERT"),
        other => {
            let rendered = other.to_string();
            Cow::Owned(
                rendered
                    .split_whitespace()
                    .next()
                    .unwrap_or("UNKNOWN")
                    .to_string(),
            )
        }
    }
}

fn map_ref_action(action: sqlparser::ast::ReferentialAction) -> ReferentialAction {
    match action {
        sqlparser::ast::ReferentialAction::Cascade => ReferentialAction::Cascade,
        sqlparser::ast::ReferentialAction::Restrict => ReferentialAction::Restrict,
        sqlparser::ast::ReferentialAction::NoAction => ReferentialAction::NoAction,
        sqlparser::ast::ReferentialAction::SetNull => ReferentialAction::SetNull,
        sqlparser::ast::ReferentialAction::SetDefault => ReferentialAction::SetDefault,
    }
}

fn enforcement_meta(enforced: Option<bool>) -> EnforcementMeta {
    EnforcementMeta {
        enforced: enforced.unwrap_or(true),
        validated: true,
    }
}

/// Distinguishes literal defaults from expression defaults.
fn expr_kind(expr: &sqlparser::ast::Expr) -> DefaultExpr {
    match expr {
        sqlparser::ast::Expr::Value(_) => DefaultExpr::Literal(expr.to_string()),
        _ => DefaultExpr::Expression(expr.to_string()),
    }
}

fn index_method_name(method: &Option<sqlparser::ast::IndexType>) -> Option<&'static str> {
    match method {
        None => None,
        Some(sqlparser::ast::IndexType::BTree) => Some("btree"),
        Some(sqlparser::ast::IndexType::Hash) => Some("hash"),
        Some(sqlparser::ast::IndexType::GIN) => Some("gin"),
        Some(sqlparser::ast::IndexType::GiST) => Some("gist"),
        Some(sqlparser::ast::IndexType::SPGiST) => Some("spgist"),
        Some(sqlparser::ast::IndexType::BRIN) => Some("brin"),
        Some(sqlparser::ast::IndexType::Bloom) => Some("bloom"),
        Some(sqlparser::ast::IndexType::Custom(_)) => None,
    }
}

/// Whether an index method is meaningful on the dialect (emit/import policy).
fn method_allowed(dialect: Dialect, method: &str) -> bool {
    match dialect {
        Dialect::Postgres | Dialect::CockroachDb => {
            matches!(
                method,
                "btree" | "hash" | "gin" | "gist" | "spgist" | "brin" | "bloom"
            )
        }
        Dialect::MySql | Dialect::MariaDb => {
            matches!(method, "btree" | "hash" | "fulltext" | "spatial")
        }
        // SQL Server / SQLite / ClickHouse have no CREATE INDEX method clause
        // in the modeled subset; the method is dropped with a diagnostic.
        Dialect::SqlServer | Dialect::Sqlite | Dialect::ClickHouse => false,
    }
}

fn constraint_kind_label(constraint: &TableConstraint) -> &'static str {
    match constraint {
        TableConstraint::PrimaryKeyUsingIndex(_) => "PRIMARY KEY",
        TableConstraint::UniqueUsingIndex(_) => "UNIQUE",
        _ => "constraint",
    }
}

/// Collects identifier columns mentioned anywhere in an expression (bounded
/// to the common expression forms and [`MAX_EXPR_DEPTH`]; a full visitor
/// would buy nothing for constraint membership).
fn collect_identifier_columns(expr: &sqlparser::ast::Expr, visit: &mut dyn FnMut(&str)) {
    collect_identifier_columns_bounded(expr, 0, visit);
}

fn collect_identifier_columns_bounded(
    expr: &sqlparser::ast::Expr,
    depth: usize,
    visit: &mut dyn FnMut(&str),
) {
    use sqlparser::ast::Expr;
    if depth >= MAX_EXPR_DEPTH {
        return;
    }
    match expr {
        Expr::Identifier(ident) => visit(&ident.value),
        Expr::CompoundIdentifier(parts) => {
            if let Some(last) = parts.last() {
                visit(&last.value);
            }
        }
        Expr::BinaryOp { left, right, .. } => {
            collect_identifier_columns_bounded(left, depth + 1, visit);
            collect_identifier_columns_bounded(right, depth + 1, visit);
        }
        Expr::UnaryOp { expr, .. }
        | Expr::Nested(expr)
        | Expr::IsTrue(expr)
        | Expr::IsNotTrue(expr)
        | Expr::IsFalse(expr)
        | Expr::IsNotFalse(expr)
        | Expr::IsNull(expr)
        | Expr::IsNotNull(expr)
        | Expr::IsUnknown(expr)
        | Expr::IsNotUnknown(expr)
        | Expr::Cast { expr, .. } => {
            collect_identifier_columns_bounded(expr, depth + 1, visit);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_identifier_columns_bounded(expr, depth + 1, visit);
            collect_identifier_columns_bounded(low, depth + 1, visit);
            collect_identifier_columns_bounded(high, depth + 1, visit);
        }
        _ => {}
    }
}

/// Reads one type as a person writes it (`"varchar(255)"`), the way a DDL
/// import reads it. `raw` keeps the text as written, and a type the parser
/// does not know is its own name.
#[must_use]
pub fn read_type(text: &str, dialect: Dialect) -> NormalizedTypeSpec {
    let raw = text.trim();
    let parser_dialect: &dyn sqlparser::dialect::Dialect = match dialect {
        Dialect::SqlServer => &MsSqlDialect {},
        Dialect::Postgres | Dialect::CockroachDb => &PostgreSqlDialect {},
        Dialect::MySql | Dialect::MariaDb => &MySqlDialect {},
        Dialect::Sqlite => &SQLiteDialect {},
        Dialect::ClickHouse => &ClickHouseDialect {},
    };
    let parsed = Parser::new(parser_dialect)
        .with_recursion_limit(DEFAULT_MAX_RECURSION_DEPTH)
        .try_with_sql(raw)
        .and_then(|mut parser| {
            let data_type = parser.parse_data_type()?;
            parser.expect_token(&sqlparser::tokenizer::Token::EOF)?;
            Ok(data_type)
        });
    match parsed {
        Ok(data_type) => NormalizedTypeSpec {
            raw: raw.to_owned(),
            ..normalize_data_type(&data_type)
        },
        Err(_) => {
            let lower = raw.to_lowercase();
            NormalizedTypeSpec {
                name: canonical_type_name(&lower).map_or(lower, str::to_owned),
                raw: raw.to_owned(),
                length: None,
                max_length: false,
                precision: None,
                scale: None,
            }
        }
    }
}

/// Maps a sqlparser `DataType` to the normalized spec (canonical name +
/// dimensional parameters); unmapped types keep their lowercase rendering as
/// the normalized name and rely on `raw` for the vendor spelling.
#[must_use]
pub(crate) fn normalize_data_type(dt: &DataType) -> NormalizedTypeSpec {
    normalize_data_type_bounded(dt, 0)
}

fn normalize_data_type_bounded(dt: &DataType, depth: usize) -> NormalizedTypeSpec {
    let mut spec = NormalizedTypeSpec {
        name: String::new(),
        raw: dt.to_string(),
        length: None,
        max_length: false,
        precision: None,
        scale: None,
    };
    let mapped: Option<&'static str> = match dt {
        DataType::Bool | DataType::Boolean => Some("boolean"),
        DataType::TinyInt(_) | DataType::TinyIntUnsigned(_) | DataType::UTinyInt => Some("tinyint"),
        DataType::SmallInt(_) | DataType::Int2(_) | DataType::Int2Unsigned(_) => Some("smallint"),
        DataType::MediumInt(_) | DataType::MediumIntUnsigned(_) => Some("mediumint"),
        DataType::Int(_)
        | DataType::Int4(_)
        | DataType::Integer(_)
        | DataType::IntUnsigned(_)
        | DataType::Int4Unsigned(_)
        | DataType::IntegerUnsigned(_)
        | DataType::Int32
        | DataType::UInt32 => Some("integer"),
        DataType::BigInt(_) | DataType::Int8(_) | DataType::Int64 | DataType::UInt64 => {
            Some("bigint")
        }
        DataType::Real | DataType::Float4 | DataType::Float32 => Some("real"),
        DataType::DoublePrecision | DataType::Double(_) | DataType::Float8 | DataType::Float64 => {
            Some("double precision")
        }
        DataType::Numeric(info) | DataType::Decimal(info) | DataType::Dec(info) => {
            fill_exact_number(info, &mut spec);
            Some("numeric")
        }
        DataType::Character(l) | DataType::Char(l) => {
            fill_char_length(l, &mut spec);
            Some("character")
        }
        DataType::CharacterVarying(l) | DataType::CharVarying(l) | DataType::Varchar(l) => {
            fill_char_length(l, &mut spec);
            Some("character varying")
        }
        DataType::Nvarchar(l) => {
            fill_char_length(l, &mut spec);
            Some("nvarchar")
        }
        DataType::Text | DataType::TinyText | DataType::MediumText | DataType::LongText => {
            Some("text")
        }
        DataType::String(None) => Some("text"),
        DataType::String(Some(len)) => {
            spec.length = u32::try_from(*len).ok().or(spec.length);
            Some("character varying")
        }
        DataType::FixedString(len) => {
            spec.length = u32::try_from(*len).ok();
            Some("character")
        }
        DataType::Bytea => Some("bytea"),
        DataType::Binary(len) => {
            spec.length = len.and_then(|l| u32::try_from(l).ok());
            Some("binary")
        }
        DataType::Varbinary(len) => {
            match len {
                Some(BinaryLength::IntegerLength { length }) => {
                    spec.length = u32::try_from(*length).ok();
                }
                Some(BinaryLength::Max) => spec.max_length = true,
                None => {}
            }
            Some("varbinary")
        }
        DataType::Blob(_)
        | DataType::TinyBlob
        | DataType::MediumBlob
        | DataType::LongBlob
        | DataType::Bytes(_) => Some("blob"),
        DataType::Date | DataType::Date32 => Some("date"),
        DataType::Time(_, TimezoneInfo::None | TimezoneInfo::WithoutTimeZone) => Some("time"),
        DataType::Time(_, _) => Some("time with time zone"),
        DataType::Datetime(_) | DataType::TimestampNtz(_) => Some("timestamp"),
        DataType::Datetime64(p, _) => {
            spec.scale = i32::try_from(*p).ok();
            Some("timestamp")
        }
        DataType::Timestamp(_, TimezoneInfo::None | TimezoneInfo::WithoutTimeZone) => {
            Some("timestamp")
        }
        DataType::Timestamp(_, _) => Some("timestamp with time zone"),
        DataType::Interval { .. } => Some("interval"),
        DataType::Uuid => Some("uuid"),
        DataType::JSON => Some("json"),
        DataType::JSONB => Some("jsonb"),
        DataType::Bit(_) | DataType::BitVarying(_) | DataType::VarBit(_) => Some("bit"),
        DataType::Enum(..) => Some("enum"),
        DataType::Set(_) => Some("set"),
        DataType::Nullable(inner) | DataType::LowCardinality(inner) if depth < MAX_EXPR_DEPTH => {
            // ClickHouse wrappers: normalize the inner type; NULL-ability is
            // carried by the column, not the type.
            let inner_spec = normalize_data_type_bounded(inner, depth + 1);
            spec.name = inner_spec.name;
            spec.length = inner_spec.length;
            spec.max_length = inner_spec.max_length;
            spec.precision = inner_spec.precision;
            spec.scale = inner_spec.scale;
            None
        }
        _ => None,
    };
    match mapped {
        Some(name) => spec.name = name.to_string(),
        None => {
            let lower = spec.raw.to_lowercase();
            spec.name = canonical_type_name(&lower)
                .map(str::to_string)
                .unwrap_or(lower);
        }
    }
    spec
}

fn fill_exact_number(info: &ExactNumberInfo, spec: &mut NormalizedTypeSpec) {
    if let ExactNumberInfo::Precision(p) = info {
        spec.precision = u32::try_from(*p).ok();
    }
    if let ExactNumberInfo::PrecisionAndScale(p, s) = info {
        spec.precision = u32::try_from(*p).ok();
        spec.scale = i32::try_from(*s).ok();
    }
}

fn fill_char_length(length: &Option<CharacterLength>, spec: &mut NormalizedTypeSpec) {
    match length {
        Some(CharacterLength::IntegerLength { length, .. }) => {
            spec.length = u32::try_from(*length).ok();
        }
        Some(CharacterLength::Max) => spec.max_length = true,
        None => {}
    }
}

/// Refines a sqlparser error message's embedded `at Line: X, Column: Y` into
/// absolute source coordinates; falls back to the statement position.
fn refine_location(message: &str, stmt_line: u32, stmt_column: u32) -> (u32, u32) {
    const MARKER: &str = " at Line: ";
    if let Some(idx) = message.rfind(MARKER) {
        let rest = &message[idx + MARKER.len()..];
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(err_line) = digits.parse::<u64>() {
            let col_part = rest
                .strip_prefix(&digits)
                .and_then(|r| r.strip_prefix(", Column: "))
                .map(|r| {
                    r.chars()
                        .take_while(|c| c.is_ascii_digit())
                        .collect::<String>()
                })
                .and_then(|d| d.parse::<u64>().ok())
                .unwrap_or(1);
            let line = stmt_line.saturating_add((err_line.saturating_sub(1)) as u32);
            let column = if err_line == 1 {
                stmt_column.saturating_add((col_part.saturating_sub(1)) as u32)
            } else {
                col_part as u32
            };
            return (line, column);
        }
    }
    (stmt_line, stmt_column)
}
