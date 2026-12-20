//! Model → dialect DDL emission: the deterministic same-dialect baseline.
//!
//! # Deterministic ordering (the documented baseline)
//!
//! The emitted script groups statements in this fixed order, each group
//! sorted by name (plain byte order; unnamed items last, then record ID):
//!
//! 1. `CREATE SCHEMA` (schema engines only; engine-default schemas skipped)
//! 2. `CREATE TYPE` for user-defined types
//! 3. `CREATE TABLE` — columns in the entity's declared order; inline table
//!    constraints in the fixed order PRIMARY KEY, UNIQUE, CHECK, then
//!    FOREIGN KEY where the dialect takes FKs inline (MySQL, MariaDB, SQLite)
//! 4. `ALTER TABLE … ADD CONSTRAINT` for foreign keys on dialects that take
//!    them deferred (PostgreSQL, CockroachDB, SQL Server) — forward
//!    references and cycles therefore stay valid DDL
//! 5. `CREATE [UNIQUE] INDEX`
//! 6. `CREATE [MATERIALIZED] VIEW`
//! 7. `COMMENT ON` (PostgreSQL/CockroachDB; MySQL/MariaDB/ClickHouse carry
//!    comments inline on the objects above)
//!
//! The same input model always produces byte-identical output: no clocks, no
//! hash-map iteration, no locale-dependent formatting. Nothing here is ever
//! executed — the result is a script string for the caller to show, save or
//! run deliberately.

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;

use sqlly_diagram_model::{
    Column, ColumnId, Constraint, ConstraintId, ConstraintKind, CustomType, CustomTypeKind,
    DefaultExpr, Diagram, Dialect, Entity, EntityId, EntityKind, GenerationKind, IdentifierPolicy,
    Index, IndexKey, ReferentialAction, SchemaId, SortDirection,
};

use crate::sql::{DdlDiagnostic, DiagnosticSeverity, RESERVED_WORDS};

/// Structured report of cross-dialect type and feature conversions performed
/// during DDL emission (Spec §2 F20).
///
/// Empty when `source_dialect == target_dialect`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConversionReport {
    /// Dialect of the source diagram.
    pub source_dialect: Dialect,
    /// Target dialect requested for DDL emission.
    pub target_dialect: Dialect,
    /// Ordered list of conversion entries recorded during emission.
    pub items: Vec<ConversionItem>,
}

impl ConversionReport {
    /// True when no conversion items were recorded (e.g., same-dialect emission).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Iterates over warning- or error-severity conversion items.
    pub fn warnings(&self) -> impl Iterator<Item = &ConversionItem> {
        self.items
            .iter()
            .filter(|item| item.severity >= DiagnosticSeverity::Warning)
    }
}

/// One column- or object-level conversion recorded during cross-dialect DDL emission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConversionItem {
    /// Entity (table/view) name.
    pub entity: String,
    /// Column name (`None` for object-level conversions).
    pub column: Option<String>,
    /// Source diagram dialect.
    pub source_dialect: Dialect,
    /// Target emission dialect.
    pub target_dialect: Dialect,
    /// Source type spelling (raw type if present, else normalized type).
    pub source_type: String,
    /// Emitted target type spelling.
    pub target_type: String,
    /// Conversion severity (`Info` for standard mappings, `Warning` for
    /// approximate, lossy, or fallback mappings).
    pub severity: DiagnosticSeverity,
    /// Human-readable explanation of the conversion.
    pub message: String,
}

/// The emitted script plus conversion diagnostics (unsupported-target-feature
/// reports; the emission itself never fails, it degrades and reports).
#[derive(Clone, Debug)]
pub struct DdlEmission {
    /// The SQL script (UTF-8, `\n` line endings, `;`-terminated statements).
    pub sql: String,
    /// Warnings/errors discovered while mapping the model to the dialect.
    pub diagnostics: Vec<DdlDiagnostic>,
    /// Structured cross-dialect conversion report (empty for same-dialect emission).
    pub conversion_report: ConversionReport,
}

/// Emits `diagram` as DDL for `dialect`.
///
/// The baseline is **same-dialect**: a model imported from dialect X emits
/// byte-stable X DDL. Cross-dialect emission applies the bounded, documented
/// type table and reports every non-identity mapping in [`DdlEmission::conversion_report`]
/// — it never guesses destructive mappings.
pub fn emit_ddl(diagram: &Diagram, dialect: Dialect) -> DdlEmission {
    // The source engine's implicit default schema (`public`, `dbo`) is not a
    // name the user chose: on another engine it becomes that engine's
    // default (no qualifier, no CREATE SCHEMA). Schemas the user named stay.
    let source_default = default_schema_name(diagram.dialect);
    let remap_source_default =
        !source_default.is_empty() && source_default != default_schema_name(dialect);
    let mut schema_names: HashMap<SchemaId, &str> = HashMap::with_capacity(diagram.schemas.len());
    for (&id, s) in &diagram.schemas {
        let name = if remap_source_default && s.name.eq_ignore_ascii_case(source_default) {
            ""
        } else {
            s.name.as_str()
        };
        schema_names.insert(id, name);
    }

    let total_cols: usize = diagram.entities.values().map(|e| e.column_data.len()).sum();
    let mut column_names: HashMap<ColumnId, &str> = HashMap::with_capacity(total_cols);
    for entity in diagram.entities.values() {
        for col in entity.column_data.values() {
            column_names.insert(col.id, col.name.as_str());
        }
    }

    let has_ddl_ext = diagram.extensions.entries("io.sqlly.ddl").is_some();

    let mut em = Emitter {
        dialect,
        diagram,
        out: String::with_capacity(diagram.entities.len() * 1024 + 256),
        diagnostics: Vec::new(),
        conversion_items: Vec::new(),
        schema_names,
        column_names,
        has_ddl_ext,
        table_notes: Vec::new(),
        key_buf: if has_ddl_ext {
            String::with_capacity(96)
        } else {
            String::new()
        },
    };
    em.emit_schemas();
    em.emit_types();
    em.emit_tables();
    em.emit_foreign_keys();
    em.emit_indexes();
    em.emit_views();
    em.emit_comments();
    DdlEmission {
        sql: em.out,
        diagnostics: em.diagnostics,
        conversion_report: ConversionReport {
            source_dialect: diagram.dialect,
            target_dialect: dialect,
            items: em.conversion_items,
        },
    }
}

struct Emitter<'a> {
    dialect: Dialect,
    diagram: &'a Diagram,
    out: String,
    diagnostics: Vec<DdlDiagnostic>,
    conversion_items: Vec<ConversionItem>,
    schema_names: HashMap<SchemaId, &'a str>,
    column_names: HashMap<ColumnId, &'a str>,
    has_ddl_ext: bool,
    /// `-- ` comment lines explaining what the current `CREATE TABLE` had to
    /// leave out on this engine; written above the statement.
    table_notes: Vec<String>,
    key_buf: String,
}

impl<'a> Emitter<'a> {
    fn diagnose(
        &mut self,
        severity: DiagnosticSeverity,
        code: &'static str,
        message: impl Into<String>,
    ) {
        self.diagnostics
            .push(DdlDiagnostic::new(severity, code, message, 0, 0));
    }

    fn entity(&self, id: EntityId) -> Option<&'a Entity> {
        self.diagram.entity(id)
    }

    fn column_name(&self, id: ColumnId) -> Option<&'a str> {
        self.column_names.get(&id).copied()
    }

    fn schema_name_of(&self, entity: &Entity) -> &'a str {
        self.schema_names.get(&entity.schema).copied().unwrap_or("")
    }

    /// Writes a quoted or unquoted identifier directly into `self.out`.
    #[inline]
    fn write_ident_to_out(&mut self, name: &str) {
        write_ident(&mut self.out, self.dialect, name);
    }

    /// Writes a qualified name `schema.object`, omitting the schema when empty
    /// or the engine default.
    #[inline]
    fn write_qualified_to_out(&mut self, schema: &str, name: &str) {
        write_qualified(&mut self.out, self.dialect, schema, name);
    }

    fn emit_schemas(&mut self) {
        let mut names: Vec<&str> = self.schema_names.values().copied().collect();
        names.sort_unstable();
        names.dedup();
        let default_schema = default_schema_name(self.dialect);
        for name in names {
            if name.is_empty() || name == default_schema {
                continue;
            }
            match self.dialect {
                Dialect::Postgres | Dialect::CockroachDb => {
                    self.out.push_str("CREATE SCHEMA IF NOT EXISTS ");
                    self.write_ident_to_out(name);
                    self.out.push_str(";\n");
                }
                Dialect::SqlServer => {
                    // CREATE SCHEMA must be alone in its T-SQL batch.
                    self.out.push_str("CREATE SCHEMA ");
                    self.write_ident_to_out(name);
                    self.out.push_str(";\nGO\n");
                }
                Dialect::MySql | Dialect::MariaDb | Dialect::Sqlite | Dialect::ClickHouse => {
                    self.diagnose(
                        DiagnosticSeverity::Info,
                        "ddl_schema_inline",
                        format!(
                            "schema `{name}` is emitted as an inline qualifier ({} has no CREATE SCHEMA in this codec)",
                            self.dialect.display_name()
                        ),
                    );
                    // A converted script says what the qualifier needs to
                    // run; same-dialect output stays byte-stable.
                    if self.diagram.dialect != self.dialect {
                        self.out.push_str("-- ");
                        self.out.push_str(name);
                        self.out.push_str(if self.dialect == Dialect::Sqlite {
                            " must be an attached database: ATTACH DATABASE '<file>' AS "
                        } else {
                            " must exist first: CREATE DATABASE IF NOT EXISTS "
                        });
                        self.write_ident_to_out(name);
                        self.out.push_str(";\n");
                    }
                }
            }
        }
    }

    fn emit_types(&mut self) {
        let mut types: Vec<&CustomType> = self.diagram.custom_types.values().collect();
        types.sort_by(|a, b| {
            let sa = a
                .schema
                .and_then(|id| self.schema_names.get(&id).copied())
                .unwrap_or("");
            let sb = b
                .schema
                .and_then(|id| self.schema_names.get(&id).copied())
                .unwrap_or("");
            (sa, a.name.as_str()).cmp(&(sb, b.name.as_str()))
        });
        for ty in types {
            self.emit_type(ty);
        }
    }

    fn emit_type(&mut self, ty: &CustomType) {
        let Some(definition) = ty.definition.as_deref().filter(|d| !d.trim().is_empty()) else {
            self.diagnose(
                DiagnosticSeverity::Warning,
                "ddl_dropped_property",
                format!(
                    "user-defined type `{}` has no definition; not emitted",
                    ty.name
                ),
            );
            return;
        };
        match self.dialect {
            Dialect::Postgres | Dialect::CockroachDb => {
                self.out.push_str("CREATE TYPE ");
                if let Some(schema) = ty.schema.and_then(|id| self.schema_names.get(&id).copied()) {
                    self.write_ident_to_out(schema);
                    self.out.push('.');
                }
                self.write_ident_to_out(&ty.name);
                self.out.push(' ');
                self.out.push_str(definition);
                self.out.push_str(";\n");
            }
            Dialect::SqlServer => {
                if ty.kind == CustomTypeKind::Enum {
                    self.diagnose(
                        DiagnosticSeverity::Warning,
                        "ddl_cross_dialect_type",
                        format!(
                            "type `{}` is an enum, which SQL Server does not have; emitted verbatim and may need manual review",
                            ty.name
                        ),
                    );
                }
                self.out.push_str("CREATE TYPE ");
                self.write_ident_to_out(&ty.name);
                self.out.push(' ');
                self.out.push_str(definition);
                self.out.push_str(";\n");
            }
            Dialect::MySql | Dialect::MariaDb | Dialect::Sqlite | Dialect::ClickHouse => {
                self.diagnose(
                    DiagnosticSeverity::Warning,
                    "ddl_unsupported_construct",
                    format!(
                        "user-defined type `{}` has no {} representation; it was not emitted",
                        ty.name,
                        self.dialect.display_name()
                    ),
                );
            }
        }
    }

    fn emit_tables(&mut self) {
        let table_map: HashMap<EntityId, &'a Entity> = self
            .diagram
            .entities
            .values()
            .filter(|e| e.kind == EntityKind::Table)
            .map(|e| (e.id, e))
            .collect();
        if table_map.is_empty() {
            return;
        }

        // Build parent -> child FK dependency edges among tables (ignoring
        // self-references and references outside the table set).
        let mut in_degree: HashMap<EntityId, usize> =
            table_map.keys().map(|&id| (id, 0usize)).collect();
        let mut dependents: HashMap<EntityId, Vec<EntityId>> =
            HashMap::with_capacity(table_map.len());
        let mut parents_seen: Vec<EntityId> = Vec::new();

        for (&child_id, entity) in &table_map {
            parents_seen.clear();
            for constraint in entity.constraints.values() {
                if let ConstraintKind::ForeignKey { ref_entity, .. } = constraint.kind
                    && ref_entity != child_id
                    && table_map.contains_key(&ref_entity)
                    && !parents_seen.contains(&ref_entity)
                {
                    parents_seen.push(ref_entity);
                    dependents.entry(ref_entity).or_default().push(child_id);
                    *in_degree.entry(child_id).or_insert(0) += 1;
                }
            }
        }

        let sort_key = |id: EntityId| -> (&'a str, &'a str, EntityId) {
            let entity = table_map[&id];
            (self.schema_name_of(entity), entity.name.as_str(), id)
        };

        // Kahn's algorithm with deterministic (schema_name, table_name, id) tie-breaking.
        let mut ready: BTreeSet<(&'a str, &'a str, EntityId)> = BTreeSet::new();
        for (&id, &deg) in &in_degree {
            if deg == 0 {
                ready.insert(sort_key(id));
            }
        }

        let mut ordered: Vec<EntityId> = Vec::with_capacity(table_map.len());
        let mut emitted: HashSet<EntityId> = HashSet::with_capacity(table_map.len());
        while let Some((_, _, id)) = ready.pop_first() {
            ordered.push(id);
            emitted.insert(id);
            if let Some(children) = dependents.get(&id) {
                for &child_id in children {
                    if let Some(deg) = in_degree.get_mut(&child_id) {
                        *deg = deg.saturating_sub(1);
                        if *deg == 0 {
                            ready.insert(sort_key(child_id));
                        }
                    }
                }
            }
        }

        // Graceful fallback for FK cycles.
        if ordered.len() < table_map.len() {
            let mut remaining: Vec<(&'a str, &'a str, EntityId)> = table_map
                .keys()
                .filter(|id| !emitted.contains(id))
                .map(|&id| sort_key(id))
                .collect();
            remaining.sort_unstable();

            if matches!(
                self.dialect,
                Dialect::MySql | Dialect::MariaDb | Dialect::Sqlite
            ) {
                let names = remaining
                    .iter()
                    .map(|&(schema, name, _)| {
                        if schema.is_empty() {
                            name.to_owned()
                        } else {
                            format!("{schema}.{name}")
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                self.diagnose(
                    DiagnosticSeverity::Warning,
                    "ddl_fk_cycle",
                    format!(
                        "foreign key cycle detected among tables ({names}); inline FOREIGN KEY constraints on {} may require deferring or temporarily disabling foreign key checks",
                        self.dialect.display_name()
                    ),
                );
            }

            for (_, _, id) in remaining {
                ordered.push(id);
            }
        }

        for id in ordered {
            self.emit_table(table_map[&id]);
        }
    }

    fn emit_table(&mut self, entity: &'a Entity) {
        let schema = self.schema_name_of(entity);
        let inline_fk = matches!(
            self.dialect,
            Dialect::MySql | Dialect::MariaDb | Dialect::Sqlite
        );

        let stmt_start = self.out.len();
        self.table_notes.clear();
        let auto_columns = self.auto_increment_columns(entity);
        let sqlite_identity_pk_column: Option<ColumnId> = if self.dialect == Dialect::Sqlite {
            auto_columns.first().copied()
        } else {
            None
        };

        self.out.push_str("CREATE TABLE ");
        self.write_qualified_to_out(schema, &entity.name);
        self.out.push('(');
        // Exact spacing: "CREATE TABLE <q> ("
        self.out.pop();
        self.out.push_str(" (");

        let mut item_count = 0usize;
        for &col_id in &entity.columns {
            let Some(column) = entity.column_data.get(&col_id) else {
                continue;
            };
            if item_count > 0 {
                self.out.push(',');
            }
            self.out.push_str("\n  ");
            self.emit_column(
                entity,
                column,
                auto_columns.contains(&column.id),
                Some(column.id) == sqlite_identity_pk_column,
            );
            item_count += 1;
        }

        let mut constraints: Vec<&Constraint> = entity.constraints.values().collect();
        constraints.sort_by(|a, b| {
            (constraint_rank(&a.kind), constraint_name_key(a))
                .cmp(&(constraint_rank(&b.kind), constraint_name_key(b)))
        });
        for constraint in constraints {
            match &constraint.kind {
                ConstraintKind::PrimaryKey => {
                    if Some(constraint.columns.first().copied()) == Some(sqlite_identity_pk_column)
                    {
                        continue;
                    }
                    if item_count > 0 {
                        self.out.push(',');
                    }
                    self.out.push_str("\n  ");
                    self.write_inline_pk(constraint);
                    item_count += 1;
                }
                ConstraintKind::Unique if self.dialect == Dialect::ClickHouse => {
                    let columns = self.column_list_text(&constraint.columns);
                    self.diagnose(
                        DiagnosticSeverity::Warning,
                        "ddl_unsupported_construct",
                        format!(
                            "UNIQUE ({columns}) on `{}` was not emitted: ClickHouse has no unique constraints",
                            entity.name
                        ),
                    );
                    self.table_notes.push(format!(
                        "UNIQUE ({columns}) omitted: ClickHouse has no unique constraints; enforce it in the application or deduplicate with ReplacingMergeTree"
                    ));
                }
                ConstraintKind::Unique => {
                    if item_count > 0 {
                        self.out.push(',');
                    }
                    self.out.push_str("\n  ");
                    self.write_inline_unique(constraint);
                    item_count += 1;
                }
                ConstraintKind::Check => {
                    if item_count > 0 {
                        self.out.push(',');
                    }
                    self.out.push_str("\n  ");
                    self.write_inline_check(constraint);
                    item_count += 1;
                }
                ConstraintKind::ForeignKey {
                    ref_entity,
                    ref_columns,
                    on_delete,
                    on_update,
                } => {
                    if self.dialect == Dialect::ClickHouse {
                        let columns = self.column_list_text(&constraint.columns);
                        let target = self.entity(*ref_entity).map_or("?", |t| t.name.as_str());
                        self.diagnose(
                            DiagnosticSeverity::Warning,
                            "ddl_unsupported_construct",
                            format!(
                                "foreign key ({columns}) on `{}` was not emitted: ClickHouse has no foreign keys",
                                entity.name
                            ),
                        );
                        self.table_notes.push(format!(
                            "FOREIGN KEY ({columns}) REFERENCES {target} omitted: ClickHouse has no foreign keys"
                        ));
                    } else if inline_fk && let Some(target) = self.entity(*ref_entity) {
                        if item_count > 0 {
                            self.out.push(',');
                        }
                        self.out.push_str("\n  ");
                        self.write_fk(constraint, target, ref_columns, *on_delete, *on_update);
                        item_count += 1;
                    }
                }
            }
        }

        self.out.push_str("\n)");
        self.push_table_extras(entity);
        self.out.push_str(";\n");

        if !self.table_notes.is_empty() {
            let mut header = String::new();
            for note in &self.table_notes {
                header.push_str("-- ");
                header.push_str(note);
                header.push('\n');
            }
            self.out.insert_str(stmt_start, &header);
            self.table_notes.clear();
        }
    }

    /// The integer type behind a PostgreSQL `serial` column when this
    /// emission treats it as auto-increment: always on PostgreSQL/CockroachDB,
    /// and on any other engine when converting (same-dialect output keeps
    /// the type as written, e.g. MySQL's own `SERIAL`).
    fn serial_of(&self, column: &Column) -> Option<&'static str> {
        if self.diagram.dialect == self.dialect
            && !matches!(self.dialect, Dialect::Postgres | Dialect::CockroachDb)
        {
            return None;
        }
        serial_int_type(column)
    }

    /// Comma-separated column names, for notes and diagnostics.
    fn column_list_text(&self, columns: &[ColumnId]) -> String {
        columns
            .iter()
            .map(|&c| self.column_name(c).unwrap_or("?"))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Columns of `entity` that auto-increment on this engine: identity
    /// columns plus PostgreSQL `serial` columns. Engines that allow only one
    /// such column per table (and MySQL, which needs it to lead a key) keep
    /// the best candidate; every column that loses its auto-increment is
    /// reported and noted above the statement.
    fn auto_increment_columns(&mut self, entity: &Entity) -> Vec<ColumnId> {
        let candidates: Vec<ColumnId> = entity
            .columns
            .iter()
            .copied()
            .filter(|id| {
                entity.column_data.get(id).is_some_and(|c| {
                    c.generation == Some(GenerationKind::Identity) || self.serial_of(c).is_some()
                })
            })
            .collect();
        if candidates.is_empty() {
            return candidates;
        }
        let pk = entity
            .constraints
            .values()
            .find(|c| c.kind == ConstraintKind::PrimaryKey);
        let leads_pk = |id: ColumnId| pk.is_some_and(|c| c.columns.first() == Some(&id));
        let leads_key = |id: ColumnId| {
            entity.constraints.values().any(|c| {
                matches!(c.kind, ConstraintKind::PrimaryKey | ConstraintKind::Unique)
                    && c.columns.first() == Some(&id)
            }) || entity
                .indexes
                .values()
                .any(|i| i.keys.first().and_then(|k| k.column) == Some(id))
        };
        let pick_one = |eligible: &dyn Fn(ColumnId) -> bool| -> Option<ColumnId> {
            candidates
                .iter()
                .copied()
                .find(|&id| leads_pk(id))
                .or_else(|| candidates.iter().copied().find(|&id| eligible(id)))
        };
        let (kept, why): (Vec<ColumnId>, &str) = match self.dialect {
            Dialect::Postgres | Dialect::CockroachDb => return candidates,
            Dialect::SqlServer => (
                pick_one(&|_| true).into_iter().collect(),
                "SQL Server allows one IDENTITY column per table",
            ),
            Dialect::MySql | Dialect::MariaDb => (
                pick_one(&leads_key)
                    .filter(|&id| leads_key(id))
                    .into_iter()
                    .collect(),
                "MySQL and MariaDB allow one AUTO_INCREMENT column per table and it must lead a key",
            ),
            Dialect::Sqlite => (
                pk.filter(|c| c.columns.len() == 1)
                    .map(|c| c.columns[0])
                    .filter(|id| candidates.contains(id))
                    .into_iter()
                    .collect(),
                "SQLite only auto-increments a single-column INTEGER PRIMARY KEY",
            ),
            Dialect::ClickHouse => (
                Vec::new(),
                "ClickHouse has no auto-increment; assign values on insert",
            ),
        };
        for &id in &candidates {
            if kept.contains(&id) {
                continue;
            }
            let name = self.column_name(id).unwrap_or("?");
            self.diagnose(
                DiagnosticSeverity::Warning,
                "ddl_dropped_property",
                format!(
                    "auto-increment on `{}.{name}` was dropped: {why}",
                    entity.name
                ),
            );
            self.table_notes
                .push(format!("`{name}` is a plain integer column here: {why}"));
        }
        kept
    }

    fn push_table_extras(&mut self, entity: &Entity) {
        if matches!(
            self.dialect,
            Dialect::ClickHouse | Dialect::MySql | Dialect::MariaDb
        ) {
            if let Some(engine) = self.vendor_of(entity, "table_engine") {
                self.out.push_str(" ENGINE=");
                self.out.push_str(engine);
            } else if self.dialect == Dialect::ClickHouse {
                self.out.push_str(" ENGINE=MergeTree");
            }
        }
        if let Some(charset) = self.vendor_of(entity, "table_charset") {
            self.out.push(' ');
            self.out.push_str(charset);
        }
        if let Some(comment) = &entity.comment
            && matches!(
                self.dialect,
                Dialect::MySql | Dialect::MariaDb | Dialect::ClickHouse
            )
        {
            self.out.push_str(" COMMENT '");
            write_escaped_single_quote(&mut self.out, comment);
            self.out.push('\'');
        }
    }

    #[inline]
    fn vendor_of(&mut self, entity: &Entity, kind: &str) -> Option<&'a str> {
        if !self.has_ddl_ext {
            return None;
        }
        self.key_buf.clear();
        let _ = write!(self.key_buf, "{kind}.{}", entity.id);
        self.diagram
            .extensions
            .get("io.sqlly.ddl", &self.key_buf)
            .and_then(|v| v.as_str())
    }

    #[inline]
    fn column_vendor_of(
        &mut self,
        entity: &Entity,
        kind: &str,
        col_id: ColumnId,
    ) -> Option<&'a str> {
        if !self.has_ddl_ext {
            return None;
        }
        self.key_buf.clear();
        let _ = write!(self.key_buf, "{kind}.{col_id}.{}", entity.id);
        self.diagram
            .extensions
            .get("io.sqlly.ddl", &self.key_buf)
            .and_then(|v| v.as_str())
    }

    fn emit_column(
        &mut self,
        entity: &Entity,
        column: &Column,
        auto_increment: bool,
        inline_identity_pk: bool,
    ) {
        self.write_ident_to_out(&column.name);
        self.out.push(' ');
        let type_start = self.out.len();
        self.write_column_type(entity, column);
        let type_end = self.out.len();
        // PostgreSQL keeps `serial` as the type itself; no identity clause.
        let serial_type_kept = column.generation.is_none()
            && self.serial_of(column).is_some()
            && matches!(self.dialect, Dialect::Postgres | Dialect::CockroachDb);

        if inline_identity_pk {
            self.out.push_str(" PRIMARY KEY AUTOINCREMENT");
        } else if auto_increment {
            if !serial_type_kept {
                self.write_identity_clause();
            }
        } else if let Some(generation) = column.generation
            && generation != GenerationKind::Identity
        {
            self.emit_generation(column, generation);
        }
        if let Some(default) = &column.default
            && column.generation.is_none()
            && !(auto_increment && !serial_type_kept)
        {
            let text = default_text(default);
            let column_type = self.out[type_start..type_end].to_ascii_lowercase();
            // Same-dialect output stays byte-stable; only a conversion
            // rewrites defaults the target engine would reject.
            let mapped = if self.diagram.dialect == self.dialect {
                None
            } else {
                map_default_for(self.dialect, &column_type, text)
            };
            self.out.push_str(" DEFAULT ");
            match mapped {
                Some(mapped) => {
                    self.out.push_str(&mapped);
                    if mapped != text {
                        self.diagnose(
                            DiagnosticSeverity::Info,
                            "ddl_cross_dialect_default",
                            format!(
                                "default `{text}` on `{}.{}` written as `{mapped}` for {}",
                                entity.name,
                                column.name,
                                self.dialect.display_name()
                            ),
                        );
                    }
                }
                None => self.out.push_str(text),
            }
        }
        if !column.nullable {
            self.out.push_str(" NOT NULL");
        }
        if let Some(collation) = &column.collation {
            self.out.push_str(" COLLATE ");
            self.write_ident_to_out(collation);
        }
        if let Some(charset) = self.column_vendor_of(entity, "column_charset", column.id) {
            self.out.push_str(" CHARACTER SET ");
            self.out.push_str(charset);
        }
        if let Some(on_update) = self.column_vendor_of(entity, "column_on_update", column.id) {
            self.out.push_str(" ON UPDATE ");
            self.out.push_str(on_update);
        }
        if let Some(comment) = &column.comment
            && matches!(
                self.dialect,
                Dialect::MySql | Dialect::MariaDb | Dialect::ClickHouse
            )
        {
            self.out.push_str(" COMMENT '");
            write_escaped_single_quote(&mut self.out, comment);
            self.out.push('\'');
        }
    }

    /// The engine's auto-increment clause. SQLite's inline
    /// `PRIMARY KEY AUTOINCREMENT` and ClickHouse (none) are handled by
    /// [`Self::auto_increment_columns`].
    fn write_identity_clause(&mut self) {
        match self.dialect {
            Dialect::Postgres | Dialect::CockroachDb => {
                self.out.push_str(" GENERATED ALWAYS AS IDENTITY");
            }
            Dialect::SqlServer => self.out.push_str(" IDENTITY(1,1)"),
            Dialect::MySql | Dialect::MariaDb => self.out.push_str(" AUTO_INCREMENT"),
            Dialect::Sqlite | Dialect::ClickHouse => {}
        }
    }

    fn emit_generation(&mut self, column: &Column, generation: GenerationKind) {
        match generation {
            GenerationKind::Identity => {}
            GenerationKind::Computed { stored } => {
                let expr = match &column.default {
                    Some(DefaultExpr::Expression(expr)) => Some(expr.as_str()),
                    _ => None,
                };
                match (self.dialect, expr) {
                    (Dialect::Postgres | Dialect::CockroachDb, Some(expr)) => {
                        if stored {
                            let _ = write!(self.out, " GENERATED ALWAYS AS ({expr}) STORED");
                        } else {
                            self.diagnose(
                                DiagnosticSeverity::Warning,
                                "ddl_dropped_property",
                                format!(
                                    "virtual column `{}` has no PostgreSQL representation (only STORED computed columns exist); dropped",
                                    column.name
                                ),
                            );
                        }
                    }
                    (Dialect::SqlServer, Some(expr)) => {
                        let _ = write!(self.out, " AS ({expr})");
                        if stored {
                            self.out.push_str(" PERSISTED");
                        }
                    }
                    (Dialect::MySql | Dialect::MariaDb, Some(expr)) => {
                        let _ = write!(self.out, " AS ({expr})");
                        self.out
                            .push_str(if stored { " STORED" } else { " VIRTUAL" });
                    }
                    (Dialect::Sqlite, Some(expr)) => {
                        let _ = write!(self.out, " AS ({expr})");
                        if stored {
                            self.out.push_str(" STORED");
                        }
                    }
                    (Dialect::ClickHouse, _) | (_, None) => {}
                }
            }
            GenerationKind::GeneratedAlways => {
                if let Some(DefaultExpr::Expression(expr)) = &column.default {
                    let _ = write!(self.out, " GENERATED ALWAYS AS ({expr})");
                }
            }
        }
    }

    /// Writes the target column type directly into `self.out`, gating
    /// `ConversionItem` construction strictly behind `cross_dialect`.
    fn write_column_type(&mut self, entity: &Entity, column: &Column) {
        let cross_dialect = self.diagram.dialect != self.dialect;
        let serial = self.serial_of(column);
        if let Some(int_type) = serial
            && column.generation.is_none()
            && matches!(self.dialect, Dialect::Postgres | Dialect::CockroachDb)
        {
            // `serial` is PostgreSQL's own spelling: keep it (the normalized
            // type of `bigserial` is already `bigint`, so use the raw one).
            if serial_family(&column.raw_type).is_some() {
                self.out.push_str(&column.raw_type);
            } else {
                self.out.push_str(match int_type {
                    "smallint" => "smallserial",
                    "bigint" => "bigserial",
                    _ => "serial",
                });
            }
            return;
        }
        // Elsewhere a serial column is its integer type plus the engine's
        // auto-increment clause.
        let normalized = serial.unwrap_or(column.normalized_type.as_str());

        if self.dialect == Dialect::Sqlite && !cross_dialect && !column.raw_type.is_empty() {
            self.out.push_str(&column.raw_type);
            return;
        }

        let start = self.out.len();
        let mapped = match self.dialect {
            Dialect::Postgres | Dialect::CockroachDb => {
                write_pg_type(&mut self.out, normalized, column)
            }
            Dialect::SqlServer => write_mssql_type(&mut self.out, normalized, column),
            Dialect::MySql | Dialect::MariaDb => {
                write_mysql_type(&mut self.out, normalized, column)
            }
            Dialect::Sqlite => write_sqlite_type(&mut self.out, normalized, column),
            Dialect::ClickHouse => write_clickhouse_type(&mut self.out, normalized, column),
        };

        if mapped {
            if cross_dialect {
                let target_type = &self.out[start..];
                let source_type = if column.raw_type.is_empty() {
                    column.normalized_type.as_str()
                } else {
                    column.raw_type.as_str()
                };
                if let Some(reason) =
                    lossy_cross_dialect_reason(normalized, self.diagram.dialect, self.dialect)
                {
                    self.conversion_items.push(ConversionItem {
                        entity: entity.name.clone(),
                        column: Some(column.name.clone()),
                        source_dialect: self.diagram.dialect,
                        target_dialect: self.dialect,
                        source_type: source_type.to_owned(),
                        target_type: target_type.to_owned(),
                        severity: DiagnosticSeverity::Warning,
                        message: reason.to_string(),
                    });
                } else if !source_type.eq_ignore_ascii_case(target_type) {
                    self.conversion_items.push(ConversionItem {
                        entity: entity.name.clone(),
                        column: Some(column.name.clone()),
                        source_dialect: self.diagram.dialect,
                        target_dialect: self.dialect,
                        source_type: source_type.to_owned(),
                        target_type: target_type.to_owned(),
                        severity: DiagnosticSeverity::Info,
                        message: format!(
                            "mapped `{source_type}` to `{target_type}` for {}",
                            self.dialect.display_name()
                        ),
                    });
                }
            }
        } else if column.raw_type.is_empty() {
            let msg = format!(
                "column `{}` has no type spelling for {}; emitted as `TEXT`",
                column.name,
                self.dialect.display_name()
            );
            self.diagnose(DiagnosticSeverity::Warning, "ddl_cross_dialect_type", &msg);
            if cross_dialect {
                self.conversion_items.push(ConversionItem {
                    entity: entity.name.clone(),
                    column: Some(column.name.clone()),
                    source_dialect: self.diagram.dialect,
                    target_dialect: self.dialect,
                    source_type: column.normalized_type.clone(),
                    target_type: "TEXT".to_string(),
                    severity: DiagnosticSeverity::Warning,
                    message: msg,
                });
            }
            self.out.push_str("TEXT");
        } else {
            if cross_dialect {
                self.conversion_items.push(ConversionItem {
                    entity: entity.name.clone(),
                    column: Some(column.name.clone()),
                    source_dialect: self.diagram.dialect,
                    target_dialect: self.dialect,
                    source_type: column.raw_type.clone(),
                    target_type: column.raw_type.clone(),
                    severity: DiagnosticSeverity::Warning,
                    message: format!(
                        "no {} mapping for `{}`; emitted verbatim and may require manual review",
                        self.dialect.display_name(),
                        column.raw_type
                    ),
                });
            }
            self.out.push_str(&column.raw_type);
        }
    }

    fn write_constraint_kw(&mut self, name: &Option<String>, keyword: &str) {
        if let Some(name) = name {
            self.out.push_str("CONSTRAINT ");
            self.write_ident_to_out(name);
            self.out.push(' ');
        }
        self.out.push_str(keyword);
    }

    fn write_inline_pk(&mut self, constraint: &Constraint) {
        self.write_constraint_kw(&constraint.name, "PRIMARY KEY");
        self.out.push('(');
        self.write_column_id_list(&constraint.columns);
        self.out.push(')');
    }

    fn write_inline_unique(&mut self, constraint: &Constraint) {
        self.write_constraint_kw(&constraint.name, "UNIQUE");
        self.out.push('(');
        self.write_column_id_list(&constraint.columns);
        self.out.push(')');
    }

    fn write_inline_check(&mut self, constraint: &Constraint) {
        self.write_constraint_kw(&constraint.name, "CHECK");
        self.out.push('(');
        self.out
            .push_str(constraint.expression.as_deref().unwrap_or("1"));
        self.out.push(')');
        if !constraint.enforcement.enforced {
            self.out.push_str(" NOT ENFORCED");
        }
        if !constraint.enforcement.validated {
            self.out.push_str(" NOT VALID");
        }
    }

    /// Renders the deferred-FK `ALTER TABLE` statements.
    fn emit_foreign_keys(&mut self) {
        // Inline on MySQL/MariaDB/SQLite; ClickHouse has none (noted per table).
        if matches!(
            self.dialect,
            Dialect::MySql | Dialect::MariaDb | Dialect::Sqlite | Dialect::ClickHouse
        ) {
            return;
        }
        let mut rows: Vec<(&'a Entity, &'a Constraint)> = Vec::new();
        for entity in self.diagram.entities.values() {
            if entity.kind != EntityKind::Table {
                continue;
            }
            for constraint in entity.constraints.values() {
                if matches!(constraint.kind, ConstraintKind::ForeignKey { .. }) {
                    rows.push((entity, constraint));
                }
            }
        }
        rows.sort_by(|&(ea, ca), &(eb, cb)| {
            (
                self.schema_name_of(ea),
                ea.name.as_str(),
                ca.name.as_deref().unwrap_or(""),
                ea.id,
                ca.id,
            )
                .cmp(&(
                    self.schema_name_of(eb),
                    eb.name.as_str(),
                    cb.name.as_deref().unwrap_or(""),
                    eb.id,
                    cb.id,
                ))
        });
        for (entity, constraint) in rows {
            let ConstraintKind::ForeignKey {
                ref_entity,
                ref_columns,
                on_delete,
                on_update,
            } = &constraint.kind
            else {
                continue;
            };
            let Some(target) = self.entity(*ref_entity) else {
                continue;
            };
            let schema = self.schema_name_of(entity);
            self.out.push_str("ALTER TABLE ");
            self.write_qualified_to_out(schema, &entity.name);
            self.out.push_str(" ADD ");
            self.write_fk(constraint, target, ref_columns, *on_delete, *on_update);
            self.out.push_str(";\n");
        }
    }

    fn write_fk(
        &mut self,
        constraint: &Constraint,
        target: &Entity,
        ref_columns: &[ColumnId],
        on_delete: Option<ReferentialAction>,
        on_update: Option<ReferentialAction>,
    ) {
        let target_schema = self.schema_name_of(target);
        self.write_constraint_kw(&constraint.name, "FOREIGN KEY");
        self.out.push('(');
        self.write_column_id_list(&constraint.columns);
        self.out.push_str(") REFERENCES ");
        self.write_qualified_to_out(target_schema, &target.name);
        self.out.push_str(" (");
        self.write_column_id_list(ref_columns);
        self.out.push(')');
        if let Some(action) = on_delete {
            self.out.push_str(" ON DELETE ");
            self.out.push_str(action_sql(action));
        }
        if let Some(action) = on_update {
            self.out.push_str(" ON UPDATE ");
            self.out.push_str(action_sql(action));
        }
        if !constraint.enforcement.validated {
            self.out.push_str(" NOT VALID");
        }
    }

    fn write_column_id_list(&mut self, columns: &[ColumnId]) {
        for (idx, &c) in columns.iter().enumerate() {
            if idx > 0 {
                self.out.push_str(", ");
            }
            let name = self.column_name(c).unwrap_or("__dangling_column__");
            self.write_ident_to_out(name);
        }
    }

    fn emit_indexes(&mut self) {
        let mut rows: Vec<(&'a Entity, &'a Index)> = Vec::new();
        for entity in self.diagram.entities.values() {
            for index in entity.indexes.values() {
                rows.push((entity, index));
            }
        }
        rows.sort_by(|&(ea, ia), &(eb, ib)| {
            (
                self.schema_name_of(ea),
                ea.name.as_str(),
                ia.name.as_str(),
                ia.id,
            )
                .cmp(&(
                    self.schema_name_of(eb),
                    eb.name.as_str(),
                    ib.name.as_str(),
                    ib.id,
                ))
        });
        for (entity, index) in rows {
            self.emit_index(entity, index);
        }
    }

    fn emit_index(&mut self, entity: &Entity, index: &Index) {
        if self.dialect == Dialect::ClickHouse {
            self.diagnose(
                DiagnosticSeverity::Warning,
                "ddl_unsupported_construct",
                format!(
                    "secondary index `{}` on `{}` uses the row-store model; ClickHouse data-skipping indexes are not modeled and it was not emitted",
                    index.name, entity.name
                ),
            );
            return;
        }
        let schema = self.schema_name_of(entity);
        self.out.push_str(if index.unique {
            "CREATE UNIQUE INDEX "
        } else {
            "CREATE INDEX "
        });
        if self.dialect == Dialect::Sqlite {
            // SQLite qualifies the index, never the table it is on.
            self.write_qualified_to_out(schema, &index.name);
            self.out.push_str(" ON ");
            self.write_ident_to_out(&entity.name);
        } else {
            self.write_ident_to_out(&index.name);
            self.out.push_str(" ON ");
            self.write_qualified_to_out(schema, &entity.name);
        }

        let method = index.method.as_deref();
        let using_supported = match self.dialect {
            Dialect::Postgres | Dialect::CockroachDb => {
                method.map(|m| {
                    matches!(
                        m,
                        "btree" | "hash" | "gin" | "gist" | "spgist" | "brin" | "bloom"
                    )
                }) == Some(true)
            }
            Dialect::MySql | Dialect::MariaDb => {
                method.map(|m| matches!(m, "btree" | "hash")) == Some(true)
            }
            _ => false,
        };
        if let Some(method) = method {
            if using_supported {
                self.out.push_str(" USING ");
                self.write_ident_to_out(method);
            } else {
                self.diagnose(
                    DiagnosticSeverity::Warning,
                    "ddl_dropped_property",
                    format!(
                        "index method `{method}` has no meaning on {}; dropped",
                        self.dialect.display_name()
                    ),
                );
            }
        }

        self.out.push_str(" (");
        for (idx, key) in index.keys.iter().enumerate() {
            if idx > 0 {
                self.out.push_str(", ");
            }
            self.write_index_key(key);
        }
        self.out.push(')');

        if !index.includes.is_empty() {
            match self.dialect {
                Dialect::Postgres | Dialect::CockroachDb | Dialect::SqlServer => {
                    self.out.push_str(" INCLUDE (");
                    self.write_column_id_list(&index.includes);
                    self.out.push(')');
                }
                _ => self.diagnose(
                    DiagnosticSeverity::Warning,
                    "ddl_dropped_property",
                    format!(
                        "index `{}` INCLUDE list has no {} representation; dropped",
                        index.name,
                        self.dialect.display_name()
                    ),
                ),
            }
        }
        if let Some(predicate) = &index.predicate {
            match self.dialect {
                Dialect::Postgres | Dialect::CockroachDb | Dialect::SqlServer | Dialect::Sqlite => {
                    self.out.push_str(" WHERE ");
                    self.out.push_str(predicate);
                }
                _ => self.diagnose(
                    DiagnosticSeverity::Warning,
                    "ddl_dropped_property",
                    format!(
                        "index `{}` partial predicate has no {} representation; dropped",
                        index.name,
                        self.dialect.display_name()
                    ),
                ),
            }
        }
        for (key, value) in &index.vendor_properties {
            match (key.as_str(), self.dialect) {
                ("nulls_distinct", Dialect::Postgres | Dialect::CockroachDb) => {
                    self.out.push_str(if value == "true" {
                        " NULLS DISTINCT"
                    } else {
                        " NULLS NOT DISTINCT"
                    });
                }
                ("with", Dialect::Postgres | Dialect::CockroachDb) => {
                    self.out.push_str(" WITH (");
                    self.out.push_str(value);
                    self.out.push(')');
                }
                _ => {}
            }
        }
        self.out.push_str(";\n");
    }

    fn write_index_key(&mut self, key: &IndexKey) {
        match (&key.column, &key.expression) {
            (Some(id), _) => {
                let name = self.column_name(*id).unwrap_or("__dangling_column__");
                self.write_ident_to_out(name);
            }
            (None, Some(expr)) => self.out.push_str(expr),
            (None, None) => self.write_ident_to_out("__dangling_column__"),
        }
        if matches!(key.direction, Some(SortDirection::Desc)) {
            self.out.push_str(" DESC");
        }
    }

    fn emit_views(&mut self) {
        let mut views: Vec<&Entity> = self
            .diagram
            .entities
            .values()
            .filter(|e| matches!(e.kind, EntityKind::View | EntityKind::MaterializedView))
            .collect();
        views.sort_by(|a, b| {
            let sa = self.schema_name_of(a);
            let sb = self.schema_name_of(b);
            (sa, a.name.as_str()).cmp(&(sb, b.name.as_str()))
        });
        for view in views {
            self.emit_view(view);
        }
    }

    fn emit_view(&mut self, view: &Entity) {
        let schema = self.schema_name_of(view);
        let definition = view.definition.as_deref().unwrap_or("");
        let materialized = view.kind == EntityKind::MaterializedView;
        let supports_materialized =
            matches!(self.dialect, Dialect::Postgres | Dialect::CockroachDb);
        if materialized && !supports_materialized {
            self.diagnose(
                DiagnosticSeverity::Warning,
                "ddl_unsupported_construct",
                format!(
                    "materialized view `{}` is emitted as a plain view ({} has no materialized views in this codec)",
                    view.name,
                    self.dialect.display_name()
                ),
            );
        }
        self.out.push_str(if materialized && supports_materialized {
            "CREATE MATERIALIZED VIEW "
        } else {
            "CREATE VIEW "
        });
        self.write_qualified_to_out(schema, &view.name);
        self.out.push_str(" AS ");
        self.out.push_str(definition);
        self.out.push_str(";\n");
    }

    fn emit_comments(&mut self) {
        if !matches!(self.dialect, Dialect::Postgres | Dialect::CockroachDb) {
            if matches!(self.dialect, Dialect::SqlServer | Dialect::Sqlite) {
                for entity in self.diagram.entities.values() {
                    if entity.comment.is_some() {
                        self.diagnose(
                            DiagnosticSeverity::Warning,
                            "ddl_dropped_property",
                            format!(
                                "comment on `{}` has no {} representation; dropped",
                                entity.name,
                                self.dialect.display_name()
                            ),
                        );
                    }
                }
            }
            return;
        }
        let mut entities: Vec<&Entity> = self.diagram.entities.values().collect();
        entities.sort_by(|a, b| {
            let sa = self.schema_name_of(a);
            let sb = self.schema_name_of(b);
            (sa, a.name.as_str()).cmp(&(sb, b.name.as_str()))
        });
        for entity in entities {
            let schema = self.schema_name_of(entity);
            let kind = match entity.kind {
                EntityKind::Table => "TABLE",
                EntityKind::View => "VIEW",
                EntityKind::MaterializedView => "MATERIALIZED VIEW",
                EntityKind::ExternalPlaceholder => continue,
            };
            if let Some(comment) = &entity.comment {
                self.out.push_str("COMMENT ON ");
                self.out.push_str(kind);
                self.out.push(' ');
                self.write_qualified_to_out(schema, &entity.name);
                self.out.push_str(" IS '");
                write_escaped_single_quote(&mut self.out, comment);
                self.out.push_str("';\n");
            }
            for &col_id in &entity.columns {
                if let Some(column) = entity.column_data.get(&col_id)
                    && let Some(comment) = &column.comment
                {
                    self.out.push_str("COMMENT ON COLUMN ");
                    self.write_qualified_to_out(schema, &entity.name);
                    self.out.push('.');
                    self.write_ident_to_out(&column.name);
                    self.out.push_str(" IS '");
                    write_escaped_single_quote(&mut self.out, comment);
                    self.out.push_str("';\n");
                }
            }
        }
    }
}

/// Zero-allocation ASCII case-insensitive comparison against a lowercase
/// `RESERVED_WORDS` entry.
#[inline]
fn cmp_lower_with_ci(lower: &str, name: &str) -> Ordering {
    let a = lower.as_bytes();
    let b = name.as_bytes();
    let min_len = a.len().min(b.len());
    for i in 0..min_len {
        let ord = a[i].cmp(&b[i].to_ascii_lowercase());
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

#[inline]
fn is_reserved_word(name: &str) -> bool {
    RESERVED_WORDS
        .binary_search_by(|&word| cmp_lower_with_ci(word, name))
        .is_ok()
}

/// SQL Server's reserved keywords (Microsoft's published list), which T-SQL
/// rejects as bare identifiers even where other engines accept them (`plan`,
/// `file`, `percent`, …). Sorted for binary search.
const TSQL_RESERVED_WORDS: &[&str] = &[
    "add",
    "all",
    "alter",
    "and",
    "any",
    "as",
    "asc",
    "authorization",
    "backup",
    "begin",
    "between",
    "break",
    "browse",
    "bulk",
    "by",
    "cascade",
    "case",
    "check",
    "checkpoint",
    "close",
    "clustered",
    "coalesce",
    "collate",
    "column",
    "commit",
    "compute",
    "constraint",
    "contains",
    "containstable",
    "continue",
    "convert",
    "create",
    "cross",
    "current",
    "current_date",
    "current_time",
    "current_timestamp",
    "current_user",
    "cursor",
    "database",
    "dbcc",
    "deallocate",
    "declare",
    "default",
    "delete",
    "deny",
    "desc",
    "disk",
    "distinct",
    "distributed",
    "double",
    "drop",
    "dump",
    "else",
    "end",
    "errlvl",
    "escape",
    "except",
    "exec",
    "execute",
    "exists",
    "exit",
    "external",
    "fetch",
    "file",
    "fillfactor",
    "for",
    "foreign",
    "freetext",
    "freetexttable",
    "from",
    "full",
    "function",
    "goto",
    "grant",
    "group",
    "having",
    "holdlock",
    "identity",
    "identity_insert",
    "identitycol",
    "if",
    "in",
    "index",
    "inner",
    "insert",
    "intersect",
    "into",
    "is",
    "join",
    "key",
    "kill",
    "left",
    "like",
    "lineno",
    "load",
    "merge",
    "national",
    "nocheck",
    "nonclustered",
    "not",
    "null",
    "nullif",
    "of",
    "off",
    "offsets",
    "on",
    "open",
    "opendatasource",
    "openquery",
    "openrowset",
    "openxml",
    "option",
    "or",
    "order",
    "outer",
    "over",
    "percent",
    "pivot",
    "plan",
    "precision",
    "primary",
    "print",
    "proc",
    "procedure",
    "public",
    "raiserror",
    "read",
    "readtext",
    "reconfigure",
    "references",
    "replication",
    "restore",
    "restrict",
    "return",
    "revert",
    "revoke",
    "right",
    "rollback",
    "rowcount",
    "rowguidcol",
    "rule",
    "save",
    "schema",
    "securityaudit",
    "select",
    "semantickeyphrasetable",
    "semanticsimilaritydetailstable",
    "semanticsimilaritytable",
    "session_user",
    "set",
    "setuser",
    "shutdown",
    "some",
    "statistics",
    "system_user",
    "table",
    "tablesample",
    "textsize",
    "then",
    "to",
    "top",
    "tran",
    "transaction",
    "trigger",
    "truncate",
    "try_convert",
    "tsequal",
    "union",
    "unique",
    "unpivot",
    "update",
    "updatetext",
    "use",
    "user",
    "values",
    "varying",
    "view",
    "waitfor",
    "when",
    "where",
    "while",
    "with",
    "within",
    "writetext",
];

#[inline]
fn is_tsql_reserved_word(name: &str) -> bool {
    TSQL_RESERVED_WORDS
        .binary_search_by(|&word| cmp_lower_with_ci(word, name))
        .is_ok()
}

/// Writes an identifier per `dialect`'s quoting rules directly into `out`.
#[inline]
fn write_ident(out: &mut String, dialect: Dialect, name: &str) {
    let policy = dialect.identifier_policy();
    let plain = is_plain_identifier(name);
    let needs = !plain
        || is_reserved_word(name)
        || (dialect == Dialect::SqlServer && is_tsql_reserved_word(name))
        || (policy == IdentifierPolicy::CaseSensitive
            && name.bytes().any(|b| b.is_ascii_uppercase()));
    if !needs {
        out.push_str(name);
        return;
    }
    match dialect {
        Dialect::SqlServer => {
            out.push('[');
            if !name.as_bytes().contains(&b']') {
                out.push_str(name);
            } else {
                for ch in name.chars() {
                    if ch == ']' {
                        out.push_str("]]");
                    } else {
                        out.push(ch);
                    }
                }
            }
            out.push(']');
        }
        Dialect::Postgres | Dialect::CockroachDb | Dialect::Sqlite => {
            out.push('"');
            if !name.as_bytes().contains(&b'"') {
                out.push_str(name);
            } else {
                for ch in name.chars() {
                    if ch == '"' {
                        out.push_str("\"\"");
                    } else {
                        out.push(ch);
                    }
                }
            }
            out.push('"');
        }
        Dialect::MySql | Dialect::MariaDb | Dialect::ClickHouse => {
            out.push('`');
            if !name.as_bytes().contains(&b'`') {
                out.push_str(name);
            } else {
                for ch in name.chars() {
                    if ch == '`' {
                        out.push_str("``");
                    } else {
                        out.push(ch);
                    }
                }
            }
            out.push('`');
        }
    }
}

#[inline]
fn write_qualified(out: &mut String, dialect: Dialect, schema: &str, name: &str) {
    if !schema.is_empty() && schema != default_schema_name(dialect) {
        write_ident(out, dialect, schema);
        out.push('.');
    }
    write_ident(out, dialect, name);
}

#[inline]
fn write_escaped_single_quote(out: &mut String, text: &str) {
    if !text.as_bytes().contains(&b'\'') {
        out.push_str(text);
    } else {
        for ch in text.chars() {
            if ch == '\'' {
                out.push_str("''");
            } else {
                out.push(ch);
            }
        }
    }
}

/// The engine-default schema name per dialect (skipped in qualification).
fn default_schema_name(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::SqlServer => "dbo",
        Dialect::Postgres | Dialect::CockroachDb => "public",
        Dialect::MySql | Dialect::MariaDb | Dialect::Sqlite | Dialect::ClickHouse => "",
    }
}

/// A plain, unquoted-safe identifier: `^[A-Za-z_][A-Za-z0-9_$]*$`.
#[inline]
fn is_plain_identifier(name: &str) -> bool {
    let bytes = name.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$')
}

/// Inline-constraint emission order: PK < UNIQUE < CHECK < FK.
fn constraint_rank(kind: &ConstraintKind) -> u8 {
    match kind {
        ConstraintKind::PrimaryKey => 0,
        ConstraintKind::Unique => 1,
        ConstraintKind::Check => 2,
        ConstraintKind::ForeignKey { .. } => 3,
    }
}

/// Sort key for constraints: named before unnamed, then byte order.
fn constraint_name_key(constraint: &Constraint) -> (u8, &str, ConstraintId) {
    match &constraint.name {
        Some(name) => (0, name.as_str(), constraint.id),
        None => (1, "", constraint.id),
    }
}

fn action_sql(action: ReferentialAction) -> &'static str {
    match action {
        ReferentialAction::Cascade => "CASCADE",
        ReferentialAction::Restrict => "RESTRICT",
        ReferentialAction::NoAction => "NO ACTION",
        ReferentialAction::SetNull => "SET NULL",
        ReferentialAction::SetDefault => "SET DEFAULT",
    }
}

/// Defaults ride as pre-rendered SQL text (literal or expression); the
/// emission never re-parses them.
#[inline]
fn default_text(default: &DefaultExpr) -> &str {
    match default {
        DefaultExpr::Literal(text) | DefaultExpr::Expression(text) => text.as_str(),
    }
}

/// The integer type behind a PostgreSQL serial spelling (`serial`,
/// `bigserial`, `serial8`, …), from the normalized or raw type.
fn serial_int_type(column: &Column) -> Option<&'static str> {
    serial_family(&column.normalized_type).or_else(|| serial_family(&column.raw_type))
}

fn serial_family(type_text: &str) -> Option<&'static str> {
    let base = type_text
        .trim()
        .split(|c: char| c == '(' || c.is_ascii_whitespace())
        .next()
        .unwrap_or("");
    [
        ("serial", "integer"),
        ("serial4", "integer"),
        ("smallserial", "smallint"),
        ("serial2", "smallint"),
        ("bigserial", "bigint"),
        ("serial8", "bigint"),
    ]
    .into_iter()
    .find(|(name, _)| base.eq_ignore_ascii_case(name))
    .map(|(_, int_type)| int_type)
}

/// What a "current date/time" default asks for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ClockDefault {
    Timestamp,
    Date,
    Time,
}

/// Recognizes the engines' "now" spellings (`now()`, `GETDATE()`,
/// `CURRENT_TIMESTAMP`, `datetime('now')`, `CURDATE()`, …), ignoring the outer
/// parentheses SQL Server stores defaults in.
fn clock_default(text: &str) -> Option<ClockDefault> {
    let mut t = text.trim();
    while t.len() >= 2 && t.starts_with('(') && t.ends_with(')') && parens_wrap_all(t) {
        t = t[1..t.len() - 1].trim();
    }
    let compact: String = t
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    match compact.as_str() {
        "now()"
        | "current_timestamp"
        | "current_timestamp()"
        | "localtimestamp"
        | "localtimestamp()"
        | "getdate()"
        | "sysdatetime()"
        | "sysdatetimeoffset()"
        | "datetime('now')"
        | "transaction_timestamp()"
        | "statement_timestamp()" => Some(ClockDefault::Timestamp),
        "current_date" | "current_date()" | "curdate()" | "date('now')" | "today()" => {
            Some(ClockDefault::Date)
        }
        "current_time" | "current_time()" | "curtime()" | "time('now')" => Some(ClockDefault::Time),
        _ => None,
    }
}

/// True when the first `(` of `t` closes at its last byte.
fn parens_wrap_all(t: &str) -> bool {
    let mut depth = 0i32;
    for (i, b) in t.bytes().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return i == t.len() - 1;
                }
            }
            _ => {}
        }
    }
    false
}

/// Rewrites a default the target engine would reject: "now" spellings become
/// the target's own, matched to the emitted column type, and SQL Server gets
/// `1`/`0` for boolean literals. `None` keeps the text as written.
fn map_default_for(dialect: Dialect, column_type: &str, text: &str) -> Option<String> {
    let trimmed = text.trim();
    if dialect == Dialect::SqlServer {
        if trimmed.eq_ignore_ascii_case("true") {
            return Some("1".to_owned());
        }
        if trimmed.eq_ignore_ascii_case("false") {
            return Some("0".to_owned());
        }
    }
    let kind = clock_default(text)?;
    let lower: String = trimmed
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let mapped = match dialect {
        Dialect::Postgres | Dialect::CockroachDb => match (kind, lower.as_str()) {
            (
                ClockDefault::Timestamp,
                "now()"
                | "current_timestamp"
                | "localtimestamp"
                | "transaction_timestamp()"
                | "statement_timestamp()",
            )
            | (ClockDefault::Date, "current_date")
            | (ClockDefault::Time, "current_time") => return None,
            (ClockDefault::Timestamp, _) => "CURRENT_TIMESTAMP",
            (ClockDefault::Date, _) => "CURRENT_DATE",
            (ClockDefault::Time, _) => "CURRENT_TIME",
        },
        Dialect::SqlServer => {
            let by_type = if column_type.starts_with("datetimeoffset") {
                "SYSDATETIMEOFFSET()"
            } else if column_type.starts_with("datetime2") {
                "SYSDATETIME()"
            } else if column_type.starts_with("datetime")
                || column_type.starts_with("smalldatetime")
            {
                "GETDATE()"
            } else if column_type.starts_with("date") {
                "CAST(GETDATE() AS DATE)"
            } else if column_type.starts_with("time") {
                "CAST(SYSDATETIME() AS TIME)"
            } else {
                "GETDATE()"
            };
            match kind {
                ClockDefault::Timestamp
                    if matches!(
                        clock_inner(&lower),
                        "getdate()" | "sysdatetime()" | "sysdatetimeoffset()" | "current_timestamp"
                    ) =>
                {
                    return None;
                }
                ClockDefault::Timestamp => by_type,
                ClockDefault::Date => "CAST(GETDATE() AS DATE)",
                ClockDefault::Time => "CAST(SYSDATETIME() AS TIME)",
            }
        }
        Dialect::MySql | Dialect::MariaDb => {
            let temporal =
                column_type.starts_with("datetime") || column_type.starts_with("timestamp");
            match kind {
                ClockDefault::Timestamp if temporal => {
                    if matches!(
                        lower.as_str(),
                        "now()"
                            | "current_timestamp"
                            | "current_timestamp()"
                            | "localtimestamp"
                            | "localtimestamp()"
                    ) {
                        return None;
                    }
                    "CURRENT_TIMESTAMP"
                }
                ClockDefault::Timestamp => "(CURRENT_TIMESTAMP)",
                ClockDefault::Date if lower == "(current_date)" || lower == "(curdate())" => {
                    return None;
                }
                ClockDefault::Date => "(CURRENT_DATE)",
                ClockDefault::Time if lower == "(current_time)" || lower == "(curtime())" => {
                    return None;
                }
                ClockDefault::Time => "(CURRENT_TIME)",
            }
        }
        Dialect::Sqlite => match (kind, lower.as_str()) {
            (ClockDefault::Timestamp, "current_timestamp")
            | (ClockDefault::Date, "current_date")
            | (ClockDefault::Time, "current_time") => return None,
            (ClockDefault::Timestamp, _) => "CURRENT_TIMESTAMP",
            (ClockDefault::Date, _) => "CURRENT_DATE",
            (ClockDefault::Time, _) => "CURRENT_TIME",
        },
        Dialect::ClickHouse => match (kind, lower.as_str()) {
            (ClockDefault::Timestamp, "now()") | (ClockDefault::Date, "today()") => return None,
            (ClockDefault::Date, _) => "today()",
            (ClockDefault::Timestamp | ClockDefault::Time, _) => "now()",
        },
    };
    Some(mapped.to_owned())
}

/// `lower` without SQL Server's wrapping parentheses.
fn clock_inner(lower: &str) -> &str {
    let mut t = lower;
    while t.len() >= 2 && t.starts_with('(') && t.ends_with(')') && parens_wrap_all(t) {
        t = &t[1..t.len() - 1];
    }
    t
}

// ---- dialect type tables -------------------------------------------------

#[inline]
fn write_len_params(out: &mut String, column: &Column) {
    if let Some(length) = column.length {
        let _ = write!(out, "({length})");
    }
}

#[inline]
fn raw_is_max(column: &Column) -> bool {
    let bytes = column.raw_type.as_bytes();
    if bytes.len() < 5 {
        return false;
    }
    bytes.windows(5).any(|w| {
        w[0] == b'('
            && w[1].eq_ignore_ascii_case(&b'M')
            && w[2].eq_ignore_ascii_case(&b'A')
            && w[3].eq_ignore_ascii_case(&b'X')
            && w[4] == b')'
    })
}

#[inline]
fn write_num_params(out: &mut String, column: &Column) {
    match (column.precision, column.scale) {
        (Some(p), Some(s)) => {
            let _ = write!(out, "({p},{s})");
        }
        (Some(p), None) => {
            let _ = write!(out, "({p})");
        }
        _ => {}
    }
}

fn write_pg_type(out: &mut String, normalized: &str, column: &Column) -> bool {
    match normalized {
        "boolean" => out.push_str("boolean"),
        "tinyint" | "smallint" => out.push_str("smallint"),
        "mediumint" | "integer" => out.push_str("integer"),
        "bigint" => out.push_str("bigint"),
        "real" => out.push_str("real"),
        "double precision" => out.push_str("double precision"),
        "numeric" => {
            out.push_str("numeric");
            write_num_params(out, column);
        }
        "money" => out.push_str("money"),
        "character" => {
            out.push_str("character");
            write_len_params(out, column);
        }
        "character varying" | "nvarchar" => {
            out.push_str("character varying");
            write_len_params(out, column);
        }
        "text" => out.push_str("text"),
        "bytea" | "binary" | "varbinary" | "blob" => out.push_str("bytea"),
        "date" => out.push_str("date"),
        "time" => out.push_str("time"),
        "time with time zone" => out.push_str("time with time zone"),
        "timestamp" => out.push_str("timestamp"),
        "timestamp with time zone" => out.push_str("timestamp with time zone"),
        "interval" => out.push_str("interval"),
        "uuid" => out.push_str("uuid"),
        "json" => out.push_str("json"),
        "jsonb" => out.push_str("jsonb"),
        "xml" => out.push_str("xml"),
        "inet" => out.push_str("inet"),
        "cidr" => out.push_str("cidr"),
        "macaddr" => out.push_str("macaddr"),
        "bit" => {
            out.push_str("bit");
            write_len_params(out, column);
        }
        _ => return false,
    }
    true
}

fn write_mssql_type(out: &mut String, normalized: &str, column: &Column) -> bool {
    match normalized {
        "boolean" | "bit" => out.push_str("BIT"),
        "tinyint" => out.push_str("TINYINT"),
        "smallint" => out.push_str("SMALLINT"),
        "mediumint" | "integer" => out.push_str("INT"),
        "bigint" => out.push_str("BIGINT"),
        "real" => out.push_str("REAL"),
        "double precision" => out.push_str("FLOAT(53)"),
        "numeric" => {
            out.push_str("NUMERIC");
            write_num_params(out, column);
        }
        "money" => out.push_str("MONEY"),
        "character" => {
            out.push_str("CHAR");
            write_len_params(out, column);
        }
        "character varying" => {
            if column.length.is_none() && raw_is_max(column) {
                out.push_str("VARCHAR(MAX)");
            } else {
                out.push_str("VARCHAR");
                write_len_params(out, column);
            }
        }
        "nvarchar" => {
            if column.length.is_none() && raw_is_max(column) {
                out.push_str("NVARCHAR(MAX)");
            } else {
                out.push_str("NVARCHAR");
                write_len_params(out, column);
            }
        }
        "text" | "json" | "jsonb" => out.push_str("NVARCHAR(MAX)"),
        "bytea" | "blob" => out.push_str("VARBINARY(MAX)"),
        "binary" => {
            out.push_str("BINARY");
            write_len_params(out, column);
        }
        "varbinary" => {
            if column.length.is_none() && raw_is_max(column) {
                out.push_str("VARBINARY(MAX)");
            } else {
                out.push_str("VARBINARY");
                write_len_params(out, column);
            }
        }
        "date" => out.push_str("DATE"),
        "time" => out.push_str("TIME"),
        "timestamp" => out.push_str("DATETIME2"),
        "timestamp with time zone" => out.push_str("DATETIMEOFFSET"),
        "uuid" => out.push_str("UNIQUEIDENTIFIER"),
        "xml" => out.push_str("XML"),
        _ => return false,
    }
    true
}

fn write_mysql_type(out: &mut String, normalized: &str, column: &Column) -> bool {
    match normalized {
        "boolean" => out.push_str("TINYINT(1)"),
        "tinyint" => out.push_str("TINYINT"),
        "smallint" => out.push_str("SMALLINT"),
        "mediumint" => out.push_str("MEDIUMINT"),
        "integer" => out.push_str("INT"),
        "bigint" => out.push_str("BIGINT"),
        "real" => out.push_str("FLOAT"),
        "double precision" => out.push_str("DOUBLE"),
        "numeric" => {
            out.push_str("DECIMAL");
            write_num_params(out, column);
        }
        "money" => out.push_str("DECIMAL(19,4)"),
        "character" => {
            out.push_str("CHAR");
            write_len_params(out, column);
        }
        "character varying" => {
            out.push_str("VARCHAR");
            write_len_params(out, column);
        }
        "nvarchar" => {
            out.push_str("NVARCHAR");
            write_len_params(out, column);
        }
        "text" => out.push_str("TEXT"),
        "bytea" | "blob" => out.push_str("BLOB"),
        "binary" => {
            out.push_str("BINARY");
            write_len_params(out, column);
        }
        "varbinary" => {
            out.push_str("VARBINARY");
            write_len_params(out, column);
        }
        "date" => out.push_str("DATE"),
        "time" => out.push_str("TIME"),
        "timestamp" => out.push_str("DATETIME"),
        "timestamp with time zone" => out.push_str("TIMESTAMP"),
        "uuid" => out.push_str("CHAR(36)"),
        "json" | "jsonb" => out.push_str("JSON"),
        "bit" => {
            out.push_str("BIT");
            write_len_params(out, column);
        }
        _ => return false,
    }
    true
}

fn write_sqlite_type(out: &mut String, normalized: &str, _column: &Column) -> bool {
    match normalized {
        "boolean" | "smallint" | "tinyint" | "mediumint" | "integer" | "bigint" => {
            out.push_str("INTEGER");
        }
        "real" | "double precision" | "numeric" | "money" => out.push_str("REAL"),
        "character"
        | "character varying"
        | "nvarchar"
        | "text"
        | "date"
        | "time"
        | "timestamp"
        | "timestamp with time zone"
        | "interval"
        | "uuid"
        | "json"
        | "jsonb"
        | "xml" => out.push_str("TEXT"),
        "bytea" | "blob" | "binary" | "varbinary" => out.push_str("BLOB"),
        _ => return false,
    }
    true
}

fn write_clickhouse_type(out: &mut String, normalized: &str, column: &Column) -> bool {
    match normalized {
        "boolean" => out.push_str("Bool"),
        "smallint" => out.push_str("Int16"),
        "tinyint" => out.push_str("Int8"),
        "integer" => out.push_str("Int32"),
        "bigint" => out.push_str("Int64"),
        "real" => out.push_str("Float32"),
        "double precision" => out.push_str("Float64"),
        "numeric" if column.precision.is_some() => {
            let _ = write!(
                out,
                "Decimal({}, {})",
                column.precision.unwrap_or(18),
                column.scale.unwrap_or(0)
            );
        }
        "character" if column.length.is_some() => {
            let _ = write!(out, "FixedString({})", column.length.unwrap_or(1));
        }
        "character varying" | "nvarchar" | "text" | "bytea" | "blob" => out.push_str("String"),
        "date" => out.push_str("Date"),
        "timestamp" => out.push_str("DateTime"),
        "timestamp with time zone" => out.push_str("DateTime64(3)"),
        "uuid" => out.push_str("UUID"),
        "json" | "jsonb" => out.push_str("JSON"),
        "inet" => out.push_str("IPv4"),
        _ => return false,
    }
    true
}

/// Returns an explanation when mapping `normalized` from `source` to `target`
/// changes storage semantics or loses engine-specific capabilities.
fn lossy_cross_dialect_reason(
    normalized: &str,
    _source: Dialect,
    target: Dialect,
) -> Option<&'static str> {
    match (normalized, target) {
        ("jsonb", Dialect::Postgres | Dialect::CockroachDb) => None,
        ("jsonb", _) => {
            Some("JSONB binary indexing and operators are not preserved on target dialect")
        }
        ("json", Dialect::SqlServer | Dialect::Sqlite) => {
            Some("JSON is stored as text without native binary JSON operators on target dialect")
        }
        ("uuid", Dialect::MySql | Dialect::MariaDb | Dialect::Sqlite) => {
            Some("native UUID type is approximated as text/char on target dialect")
        }
        (
            "timestamp with time zone",
            Dialect::MySql | Dialect::MariaDb | Dialect::Sqlite | Dialect::ClickHouse,
        ) => Some("time zone offset semantics differ on target dialect"),
        ("boolean", Dialect::MySql | Dialect::MariaDb | Dialect::SqlServer | Dialect::Sqlite) => {
            Some("boolean is represented as a numeric/bit type on target dialect")
        }
        ("money", Dialect::MySql | Dialect::MariaDb | Dialect::Sqlite) => {
            Some("currency type semantics are approximated as decimal/real on target dialect")
        }
        ("numeric", Dialect::Sqlite) => {
            Some("exact numeric precision and scale are approximated as REAL affinity in SQLite")
        }
        ("bytea" | "blob", Dialect::ClickHouse) => {
            Some("binary data is stored as String in ClickHouse")
        }
        ("interval", Dialect::Postgres | Dialect::CockroachDb) => None,
        ("interval", _) => Some("interval type is approximated on target dialect"),
        ("inet" | "cidr" | "macaddr", Dialect::Postgres | Dialect::CockroachDb) => None,
        ("inet" | "cidr" | "macaddr", _) => {
            Some("network address type semantics differ on target dialect")
        }
        _ => None,
    }
}
