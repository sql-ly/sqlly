//! DuckDB SQL turned into a warehouse's dialect.
//!
//! The statement is parsed and written out again piece by piece. A piece this
//! module does not know to mean the same in the target is kept as it was and
//! named in [`Translation::untranslated`]; nothing passes through unseen.
//! What is translated but can still give another answer is in
//! [`Translation::review`].

use std::collections::BTreeSet;

use sqlly_core::{DatabaseType, DisplayMessage};
use sqlparser::ast::*;
use sqlparser::dialect::DuckDbDialect;
use sqlparser::parser::Parser;

mod functions;
#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Snowflake = 0,
    BigQuery = 1,
    Databricks = 2,
    Redshift = 3,
    ClickHouse = 4,
}

impl Target {
    pub fn of(engine: DatabaseType) -> Option<Self> {
        match engine {
            DatabaseType::Snowflake => Some(Self::Snowflake),
            DatabaseType::BigQuery => Some(Self::BigQuery),
            DatabaseType::Databricks => Some(Self::Databricks),
            DatabaseType::Redshift => Some(Self::Redshift),
            DatabaseType::ClickHouse => Some(Self::ClickHouse),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Snowflake => "Snowflake",
            Self::BigQuery => "BigQuery",
            Self::Databricks => "Databricks",
            Self::Redshift => "Redshift",
            Self::ClickHouse => "ClickHouse",
        }
    }
}

/// What a relation of the workspace is, seen from the target connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// Pulled from the target connection with this SQL, in its own dialect.
    Pulled {
        sql: String,
        limited: bool,
        masked: bool,
    },
    /// Pulled from another connection, named here.
    Elsewhere(String),
    /// Files; the name of the table that holds them in the warehouse, or
    /// empty when nobody said.
    Files(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relation {
    pub name: String,
    pub origin: Origin,
}

/// A construct that was left as it was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Untranslated {
    /// The SQL as written, on one line and shortened.
    pub construct: String,
    pub why: DisplayMessage,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Translation {
    /// The statement for the warehouse, with the untranslated parts listed in
    /// a comment above it.
    pub sql: String,
    pub untranslated: Vec<Untranslated>,
    pub review: Vec<DisplayMessage>,
}

const MAX_CONSTRUCT: usize = 120;

fn one_line(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= MAX_CONSTRUCT {
        return flat;
    }
    let mut short: String = flat.chars().take(MAX_CONSTRUCT).collect();
    short.push('…');
    short
}

/// A table name as a person types it: dotted parts, each plain or quoted.
pub fn is_table_name(text: &str) -> bool {
    let mut quote = None;
    let mut part_empty = true;
    for c in text.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) if c.is_control() || matches!(c, '`' | '"' | '\\') => return false,
            Some(_) => part_empty = false,
            None => match c {
                '`' | '"' if part_empty => quote = Some(c),
                '.' if !part_empty => part_empty = true,
                c if c.is_alphanumeric() || matches!(c, '_' | '-' | '$') => part_empty = false,
                _ => return false,
            },
        }
    }
    // Two dashes would start a comment.
    quote.is_none() && !part_empty && !text.contains("--")
}

/// Translate one DuckDB query. An error means it could not be read at all.
pub fn translate(
    sql: &str,
    target: Target,
    relations: &[Relation],
) -> Result<Translation, DisplayMessage> {
    let mut statements = Parser::parse_sql(&DuckDbDialect {}, sql).map_err(|error| {
        DisplayMessage::new(
            "workbench.lakehouse.translate_unreadable",
            format!("SQLLY could not read this SQL, so it was not translated: {error}"),
        )
        .with_arg("error", error.to_string())
    })?;
    let (Some(Statement::Query(query)), true) = (statements.pop(), statements.is_empty()) else {
        return Err(DisplayMessage::new(
            "workbench.lakehouse.translate_one_query",
            "Translate takes one query at a time.",
        ));
    };
    let mut writer = Writer {
        target,
        relations,
        found: Translation::default(),
        pulled: Vec::new(),
        ctes: Vec::new(),
        aliases: BTreeSet::new(),
    };
    let body = writer.query(&query, true);
    let mut found = writer.found;
    let mut out = String::new();
    if !found.untranslated.is_empty() {
        out.push_str(&format!(
            "-- Not translated to {}. Rewrite these before you run it:\n",
            target.name()
        ));
        for item in &found.untranslated {
            out.push_str(&format!("--   {}\n", item.construct));
        }
    }
    out.push_str(&body);
    found.sql = out;
    Ok(found)
}

struct Writer<'a> {
    target: Target,
    relations: &'a [Relation],
    found: Translation,
    /// Extracts of the target connection, to put first as `WITH` entries.
    pulled: Vec<(String, String)>,
    /// `WITH` names in scope.
    ctes: Vec<String>,
    /// Aliases of the select list being filtered.
    aliases: BTreeSet<String>,
}

impl Writer<'_> {
    // ── Findings ──

    fn note(&mut self, node: &impl std::fmt::Display, why: DisplayMessage) -> String {
        let text = node.to_string();
        let item = Untranslated {
            construct: one_line(&text),
            why,
        };
        if !self.found.untranslated.contains(&item) {
            self.found.untranslated.push(item);
        }
        text
    }

    /// Keep `node` as written and say it has no form in the target.
    fn keep(&mut self, node: &impl std::fmt::Display) -> String {
        let why = DisplayMessage::new(
            "workbench.lakehouse.no_direct_form",
            format!("No direct form in {}.", self.target.name()),
        )
        .with_arg("target", self.target.name());
        self.note(node, why)
    }

    fn review(&mut self, key: &'static str, english: &str) {
        self.note_review(DisplayMessage::new(key, english));
    }

    /// The same for a text that names the target.
    fn review_target(&mut self, key: &'static str, english: &str) {
        self.note_review(
            DisplayMessage::new(key, english.replace("{target}", self.target.name()))
                .with_arg("target", self.target.name()),
        );
    }

    fn note_review(&mut self, message: DisplayMessage) {
        if !self.found.review.contains(&message) {
            self.found.review.push(message);
        }
    }

    // ── Names and values ──

    fn ident(&mut self, ident: &Ident) -> String {
        if ident.quote_style.is_none() {
            return ident.value.clone();
        }
        if self.target == Target::Snowflake {
            self.review(
                "workbench.lakehouse.review_quoted_case",
                "Snowflake matches quoted names by exact case. DuckDB does not.",
            );
        }
        match self.target {
            Target::BigQuery => format!(
                "`{}`",
                ident.value.replace('\\', "\\\\").replace('`', "\\`")
            ),
            Target::Databricks => format!("`{}`", ident.value.replace('`', "``")),
            _ => format!("\"{}\"", ident.value.replace('"', "\"\"")),
        }
    }

    fn idents(&mut self, idents: &[Ident]) -> String {
        let parts: Vec<String> = idents.iter().map(|i| self.ident(i)).collect();
        parts.join(".")
    }

    fn object_name(&mut self, name: &ObjectName) -> String {
        let mut parts = Vec::new();
        for part in &name.0 {
            match part {
                ObjectNamePart::Identifier(ident) => parts.push(self.ident(ident)),
                ObjectNamePart::Function(_) => return self.keep(name),
            }
        }
        parts.join(".")
    }

    fn string(&self, text: &str) -> String {
        // Every target reads a backslash as an escape; DuckDB does not.
        let text = text.replace('\\', "\\\\");
        let text = match self.target {
            Target::BigQuery | Target::Databricks => text.replace('\'', "\\'"),
            _ => text.replace('\'', "''"),
        };
        if self.target == Target::BigQuery {
            format!("'{}'", text.replace('\n', "\\n").replace('\r', "\\r"))
        } else {
            format!("'{text}'")
        }
    }

    fn value(&mut self, value: &ValueWithSpan) -> String {
        match &value.value {
            Value::Number(number, _) => number.to_string().replace('_', ""),
            Value::SingleQuotedString(text) | Value::EscapedStringLiteral(text) => {
                self.string(text)
            }
            Value::DollarQuotedString(text) => self.string(&text.value),
            Value::Boolean(true) => "TRUE".to_string(),
            Value::Boolean(false) => "FALSE".to_string(),
            Value::Null => "NULL".to_string(),
            _ => self.keep(value),
        }
    }

    // ── Queries ──

    fn query(&mut self, query: &Query, outermost: bool) -> String {
        let scope = self.ctes.len();
        let mut with = Vec::new();
        let mut recursive = false;
        if let Some(clause) = &query.with {
            recursive = clause.recursive;
            if recursive {
                self.ctes
                    .extend(clause.cte_tables.iter().map(|c| c.alias.name.value.clone()));
            }
            for cte in &clause.cte_tables {
                if cte.from.is_some() {
                    self.keep(cte);
                }
                let body = self.query(&cte.query, false);
                self.ctes.push(cte.alias.name.value.clone());
                let name = self.ident(&cte.alias.name);
                let columns = self.alias_columns(&cte.alias);
                with.push(format!("{name}{columns} AS (\n{body}\n)"));
            }
        }
        let mut out = self.set(&query.body);
        if let Some(order) = &query.order_by {
            out.push_str(&self.order_by(order));
        }
        if let Some(limit) = &query.limit_clause {
            out.push_str(&self.limit(limit));
        }
        if query.fetch.is_some()
            || !query.locks.is_empty()
            || query.for_clause.is_some()
            || query.settings.is_some()
            || query.format_clause.is_some()
            || !query.pipe_operators.is_empty()
        {
            self.keep(query);
        }
        self.ctes.truncate(scope);
        if outermost {
            let pulled = std::mem::take(&mut self.pulled);
            let mut all: Vec<String> = pulled
                .into_iter()
                .map(|(name, sql)| format!("{name} AS (\n{sql}\n)"))
                .collect();
            all.append(&mut with);
            with = all;
        }
        if with.is_empty() {
            return out;
        }
        let recursive = if recursive { "RECURSIVE " } else { "" };
        format!("WITH {recursive}{}\n{out}", with.join(",\n"))
    }

    fn alias_columns(&mut self, alias: &TableAlias) -> String {
        if alias.columns.is_empty() {
            return String::new();
        }
        if alias.columns.iter().any(|c| c.data_type.is_some()) || self.target == Target::BigQuery {
            self.keep(alias);
        }
        let names: Vec<String> = alias.columns.iter().map(|c| self.ident(&c.name)).collect();
        format!(" ({})", names.join(", "))
    }

    fn alias(&mut self, alias: Option<&TableAlias>) -> String {
        let Some(alias) = alias else {
            return String::new();
        };
        if alias.at.is_some() {
            self.keep(alias);
        }
        let name = self.ident(&alias.name);
        let columns = self.alias_columns(alias);
        format!(" AS {name}{columns}")
    }

    fn set(&mut self, body: &SetExpr) -> String {
        match body {
            SetExpr::Select(select) => self.select(select),
            SetExpr::Query(query) => format!("(\n{}\n)", self.query(query, false)),
            SetExpr::SetOperation {
                left,
                op,
                set_quantifier,
                right,
            } => {
                let explicit = matches!(self.target, Target::BigQuery | Target::ClickHouse);
                let quantifier = match (op, set_quantifier) {
                    (SetOperator::Union, SetQuantifier::All) => " ALL",
                    (_, SetQuantifier::None | SetQuantifier::Distinct) if explicit => " DISTINCT",
                    (_, SetQuantifier::None | SetQuantifier::Distinct) => "",
                    (_, SetQuantifier::All) if self.target == Target::Databricks => " ALL",
                    _ => {
                        let text = format!("{op} {set_quantifier}");
                        self.keep(&text);
                        ""
                    }
                };
                let left = self.set(left);
                let right = self.set(right);
                format!("{left}\n{op}{quantifier}\n{right}")
            }
            _ => self.keep(body),
        }
    }

    fn order_by(&mut self, order: &OrderBy) -> String {
        if order.interpolate.is_some() {
            self.keep(order);
        }
        match &order.kind {
            OrderByKind::Expressions(items) => {
                format!("\nORDER BY {}", self.order_items(items, true))
            }
            // The null order is said here too: Databricks starts with nulls,
            // and Snowflake does when the order is descending.
            OrderByKind::All(options)
                if !matches!(self.target, Target::BigQuery | Target::Redshift)
                    && !matches!(options.sort, Some(OrderBySort::Using(_))) =>
            {
                let sort = match options.sort {
                    Some(OrderBySort::Desc) => " DESC",
                    _ => "",
                };
                let nulls = if options.nulls_first == Some(true) {
                    "FIRST"
                } else {
                    "LAST"
                };
                format!("\nORDER BY ALL{sort} NULLS {nulls}")
            }
            OrderByKind::All(_) => format!("\n{}", self.keep(order)),
        }
    }

    /// DuckDB sorts nulls last whichever way it sorts. The targets differ, so
    /// it is always said, except where the target has no place to say it.
    fn order_items(&mut self, items: &[OrderByExpr], nulls: bool) -> String {
        let mut out = Vec::new();
        for item in items {
            if item.with_fill.is_some() {
                self.keep(item);
            }
            let expr = self.expr(&item.expr);
            let sort = match &item.options.sort {
                None => "",
                Some(OrderBySort::Asc) => " ASC",
                Some(OrderBySort::Desc) => " DESC",
                Some(OrderBySort::Using(_)) => {
                    self.keep(item);
                    ""
                }
            };
            let last = match (nulls, item.options.nulls_first) {
                (false, _) => "",
                (true, Some(true)) => " NULLS FIRST",
                (true, _) => " NULLS LAST",
            };
            out.push(format!("{expr}{sort}{last}"));
        }
        out.join(", ")
    }

    fn limit(&mut self, limit: &LimitClause) -> String {
        let LimitClause::LimitOffset {
            limit: rows,
            offset,
            limit_by,
        } = limit
        else {
            return format!("\n{}", self.keep(limit));
        };
        if !limit_by.is_empty() || (rows.is_none() && self.target == Target::BigQuery) {
            self.keep(limit);
        }
        let mut out = String::new();
        if let Some(rows) = rows {
            out.push_str(&format!("\nLIMIT {}", self.expr(rows)));
        }
        if let Some(offset) = offset {
            out.push_str(&format!("\nOFFSET {}", self.expr(&offset.value)));
        }
        out
    }

    fn select(&mut self, select: &Select) -> String {
        // Named by their clause: the whole select would say too little.
        for (used, clause) in [
            (select.top.is_some(), "TOP"),
            (select.into.is_some(), "SELECT INTO"),
            (!select.lateral_views.is_empty(), "LATERAL VIEW"),
            (select.prewhere.is_some(), "PREWHERE"),
            (!select.connect_by.is_empty(), "CONNECT BY"),
            (!select.cluster_by.is_empty(), "CLUSTER BY"),
            (!select.distribute_by.is_empty(), "DISTRIBUTE BY"),
            (!select.sort_by.is_empty(), "SORT BY"),
            (select.exclude.is_some(), "EXCLUDE"),
            (select.value_table_mode.is_some(), "SELECT AS"),
            (select.select_modifiers.is_some(), "SELECT modifiers"),
        ] {
            if used {
                self.keep(&clause);
            }
        }
        let outer_aliases = std::mem::take(&mut self.aliases);
        let distinct = match &select.distinct {
            None | Some(Distinct::All) => String::new(),
            Some(Distinct::Distinct) => " DISTINCT".to_string(),
            Some(on @ Distinct::On(_)) => format!(" {}", self.keep(on)),
        };
        let aliases = computed_aliases(&select.projection);
        if self.target == Target::ClickHouse {
            // ClickHouse puts the select list's name before the column's
            // everywhere, the select list itself included.
            self.aliases.clone_from(&aliases);
        }
        let items = if select.projection.is_empty() {
            // `FROM t` alone.
            "*".to_string()
        } else {
            let items: Vec<String> = select.projection.iter().map(|i| self.item(i)).collect();
            items.join(",\n  ")
        };
        let mut out = format!("SELECT{distinct}\n  {items}");
        if !select.from.is_empty() {
            let from: Vec<String> = select.from.iter().map(|t| self.table(t)).collect();
            out.push_str(&format!("\nFROM {}", from.join(",\n  ")));
        }
        if let Some(filter) = &select.selection {
            // DuckDB lets WHERE use an alias of the select list.
            if self.target != Target::Snowflake {
                self.aliases = aliases;
            }
            out.push_str(&format!("\nWHERE {}", self.expr(filter)));
        }
        self.aliases.clear();
        out.push_str(&self.group_by(&select.group_by));
        if let Some(having) = &select.having {
            out.push_str(&format!("\nHAVING {}", self.expr(having)));
        }
        if !select.named_window.is_empty() {
            let mut windows = Vec::new();
            for NamedWindowDefinition(name, window) in &select.named_window {
                let name = self.ident(name);
                let window = match window {
                    NamedWindowExpr::NamedWindow(other) => self.ident(other),
                    NamedWindowExpr::WindowSpec(spec) => self.window(spec, false),
                };
                windows.push(format!("{name} AS {window}"));
            }
            let text = format!("WINDOW {}", windows.join(", "));
            if matches!(self.target, Target::Snowflake | Target::Redshift) {
                self.keep(&text);
            }
            out.push_str(&format!("\n{text}"));
        }
        if let Some(qualify) = &select.qualify {
            out.push_str(&format!("\nQUALIFY {}", self.expr(qualify)));
        }
        self.aliases = outer_aliases;
        out
    }

    fn group_by(&mut self, group: &GroupByExpr) -> String {
        match group {
            GroupByExpr::All(modifiers) if modifiers.is_empty() => "\nGROUP BY ALL".to_string(),
            GroupByExpr::Expressions(items, modifiers) if modifiers.is_empty() => {
                if items.is_empty() {
                    return String::new();
                }
                format!("\nGROUP BY {}", self.list(items))
            }
            _ => format!("\n{}", self.keep(group)),
        }
    }

    fn item(&mut self, item: &SelectItem) -> String {
        match item {
            SelectItem::UnnamedExpr(expr) => self.expr(expr),
            SelectItem::ExprWithAlias { expr, alias } => {
                let expr = self.expr(expr);
                format!("{expr} AS {}", self.ident(alias))
            }
            SelectItem::QualifiedWildcard(
                SelectItemQualifiedWildcardKind::ObjectName(name),
                options,
            ) => {
                let name = self.object_name(name);
                format!("{name}.*{}", self.wildcard(options))
            }
            SelectItem::Wildcard(options) => format!("*{}", self.wildcard(options)),
            _ => self.keep(item),
        }
    }

    fn wildcard(&mut self, options: &WildcardAdditionalOptions) -> String {
        if options.opt_ilike.is_some()
            || options.opt_except.is_some()
            || options.opt_rename.is_some()
            || options.opt_alias.is_some()
        {
            return self.keep(options);
        }
        let mut out = String::new();
        if let Some(exclude) = &options.opt_exclude {
            let names = match exclude {
                ExcludeSelectItem::Single(name) => std::slice::from_ref(name),
                ExcludeSelectItem::Multiple(names) => names.as_slice(),
            };
            let names: Vec<String> = names.iter().map(|n| self.object_name(n)).collect();
            let word = match self.target {
                Target::Snowflake | Target::Redshift => "EXCLUDE",
                _ => "EXCEPT",
            };
            out.push_str(&format!(" {word} ({})", names.join(", ")));
        }
        if let Some(replace) = &options.opt_replace {
            if matches!(self.target, Target::Databricks | Target::Redshift) {
                self.keep(replace);
            }
            let mut items = Vec::new();
            for item in &replace.items {
                let expr = self.expr(&item.expr);
                items.push(format!("{expr} AS {}", self.ident(&item.column_name)));
            }
            out.push_str(&format!(" REPLACE ({})", items.join(", ")));
        }
        out
    }

    // ── Tables ──

    fn table(&mut self, table: &TableWithJoins) -> String {
        let mut out = self.factor(&table.relation);
        for join in &table.joins {
            out.push_str(&self.join(join));
        }
        out
    }

    fn join(&mut self, join: &Join) -> String {
        let semi = matches!(self.target, Target::Databricks | Target::ClickHouse);
        let (word, constraint) = match &join.join_operator {
            JoinOperator::Join(c) | JoinOperator::Inner(c) => ("INNER JOIN", c),
            JoinOperator::Left(c) | JoinOperator::LeftOuter(c) => ("LEFT JOIN", c),
            JoinOperator::Right(c) | JoinOperator::RightOuter(c) => ("RIGHT JOIN", c),
            JoinOperator::FullOuter(c) => ("FULL JOIN", c),
            JoinOperator::CrossJoin(c) => ("CROSS JOIN", c),
            JoinOperator::Semi(c) | JoinOperator::LeftSemi(c) if semi => ("LEFT SEMI JOIN", c),
            JoinOperator::Anti(c) | JoinOperator::LeftAnti(c) if semi => ("LEFT ANTI JOIN", c),
            _ => return self.keep(join),
        };
        if matches!(word, "LEFT JOIN" | "RIGHT JOIN" | "FULL JOIN") {
            self.review_defaults();
        }
        let relation = self.factor(&join.relation);
        let natural = matches!(constraint, JoinConstraint::Natural);
        if join.global || (natural && matches!(self.target, Target::BigQuery | Target::ClickHouse))
        {
            self.keep(join);
        }
        let on = match constraint {
            JoinConstraint::On(expr) => format!(" ON {}", self.expr(expr)),
            JoinConstraint::Using(columns) => {
                let columns: Vec<String> = columns.iter().map(|c| self.object_name(c)).collect();
                format!(" USING ({})", columns.join(", "))
            }
            JoinConstraint::Natural | JoinConstraint::None => String::new(),
            JoinConstraint::UsingAlias(..) => {
                self.keep(join);
                String::new()
            }
        };
        let natural = if natural { "NATURAL " } else { "" };
        format!("\n{natural}{word} {relation}{on}")
    }

    fn factor(&mut self, factor: &TableFactor) -> String {
        match factor {
            TableFactor::Table {
                name,
                alias,
                args: None,
                with_hints,
                version: None,
                with_ordinality: false,
                partitions,
                json_path: None,
                sample: None,
                index_directives,
                inheritance: None,
            } if with_hints.is_empty() && partitions.is_empty() && index_directives.is_empty() => {
                self.relation(name, alias.as_ref())
            }
            TableFactor::Table { args: Some(_), .. } | TableFactor::Function { .. } => {
                self.note(factor, reads_files())
            }
            TableFactor::Derived {
                lateral: false,
                subquery,
                alias,
                sample: None,
            } => {
                let body = self.query(subquery, false);
                if alias.is_none() && self.target == Target::Redshift {
                    // Redshift wants a name for every derived table.
                    return format!("(\n{body}\n) AS derived");
                }
                format!("(\n{body}\n){}", self.alias(alias.as_ref()))
            }
            TableFactor::NestedJoin {
                table_with_joins,
                alias: None,
            } => format!("({})", self.table(table_with_joins)),
            _ => self.keep(factor),
        }
    }

    fn relation(&mut self, name: &ObjectName, alias: Option<&TableAlias>) -> String {
        let last = match name.0.last() {
            Some(ObjectNamePart::Identifier(ident)) => ident.value.clone(),
            _ => return self.keep(name),
        };
        let shown = self.alias(alias);
        if name.0.len() == 1 && self.ctes.iter().any(|c| c.eq_ignore_ascii_case(&last)) {
            return format!("{}{shown}", self.object_name(name));
        }
        // The old name stays usable for `orders.id` in the rest of the query.
        let aliased = |writer: &mut Self| {
            if shown.is_empty() {
                let ident = Ident::with_quote('"', &last);
                let plain = last.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
                format!(
                    " AS {}",
                    if plain {
                        last.clone()
                    } else {
                        writer.ident(&ident)
                    }
                )
            } else {
                shown.clone()
            }
        };
        let relations = self.relations;
        let Some(relation) = relations
            .iter()
            .find(|r| r.name.eq_ignore_ascii_case(&last))
        else {
            let quoted_file = last.contains(['/', '\\', '*', '.']);
            let why = if quoted_file {
                reads_files()
            } else {
                DisplayMessage::new(
                    "workbench.lakehouse.unknown_table",
                    "This table is not one of the sources or extracts here.",
                )
            };
            return format!("{}{shown}", self.note(name, why));
        };
        match &relation.origin {
            Origin::Pulled {
                sql,
                limited,
                masked,
            } => {
                let cte = format!("lake_{}", relation.name);
                if !self.pulled.iter().any(|(name, _)| *name == cte) {
                    let body = sql.trim().trim_end_matches(';').trim_end().to_string();
                    self.pulled.push((cte.clone(), body));
                }
                if *limited {
                    self.review(
                        "workbench.lakehouse.review_limited",
                        "An extract stopped at its row limit here. The warehouse reads every row, so the results can differ.",
                    );
                }
                if *masked {
                    self.review(
                        "workbench.lakehouse.review_masked",
                        "An extract has masked columns here. The warehouse reads the real values.",
                    );
                }
                format!("{cte}{}", aliased(self))
            }
            Origin::Files(table) if is_table_name(table) => {
                format!("{table}{}", aliased(self))
            }
            Origin::Files(_) => {
                let why = DisplayMessage::new(
                    "workbench.lakehouse.no_warehouse_table",
                    "These files have no warehouse table yet. Enter its name on the source.",
                );
                format!("{}{shown}", self.note(name, why))
            }
            Origin::Elsewhere(connection) => {
                let why = DisplayMessage::new(
                    "workbench.lakehouse.other_connection",
                    format!("This extract came from {connection}, not from this connection."),
                )
                .with_arg("connection", connection);
                format!("{}{shown}", self.note(name, why))
            }
        }
    }

    // ── Expressions ──

    fn list(&mut self, items: &[Expr]) -> String {
        let items: Vec<String> = items.iter().map(|e| self.expr(e)).collect();
        items.join(", ")
    }

    fn sets(&mut self, word: &str, sets: &[Vec<Expr>]) -> String {
        self.review_defaults();
        let sets: Vec<String> = sets
            .iter()
            .map(|set| match set.as_slice() {
                [one] => self.expr(one),
                many => format!("({})", self.list(many)),
            })
            .collect();
        format!("{word} ({})", sets.join(", "))
    }

    fn expr(&mut self, expr: &Expr) -> String {
        match expr {
            Expr::Identifier(ident) => {
                if self.aliases.contains(&ident.value.to_ascii_lowercase()) {
                    self.review_alias();
                }
                self.ident(ident)
            }
            Expr::CompoundIdentifier(idents) => self.idents(idents),
            Expr::Value(value) => self.value(value),
            Expr::Nested(inner) => format!("({})", self.expr(inner)),
            Expr::Tuple(items) => format!("({})", self.list(items)),
            Expr::IsNull(e) => format!("{} IS NULL", self.expr(e)),
            Expr::IsNotNull(e) => format!("{} IS NOT NULL", self.expr(e)),
            Expr::IsTrue(e) if self.target != Target::ClickHouse => {
                format!("{} IS TRUE", self.expr(e))
            }
            Expr::IsFalse(e) if self.target != Target::ClickHouse => {
                format!("{} IS FALSE", self.expr(e))
            }
            Expr::IsDistinctFrom(a, b) | Expr::IsNotDistinctFrom(a, b)
                if !matches!(self.target, Target::Redshift | Target::ClickHouse) =>
            {
                let not = if matches!(expr, Expr::IsNotDistinctFrom(..)) {
                    "NOT "
                } else {
                    ""
                };
                let a = self.expr(a);
                format!("{a} IS {not}DISTINCT FROM {}", self.expr(b))
            }
            Expr::In {
                expr: value,
                target,
                negated,
                global: false,
            } => {
                let inside = match target {
                    InTarget::List(items) => self.list(items),
                    InTarget::Subquery(query) => self.query(query, false),
                    _ => return self.keep(expr),
                };
                format!("{}{} IN ({inside})", self.expr(value), not(*negated))
            }
            Expr::Between {
                expr: value,
                negated,
                low,
                high,
            } => {
                let value = self.expr(value);
                let low = self.expr(low);
                let high = self.expr(high);
                format!("{value}{} BETWEEN {low} AND {high}", not(*negated))
            }
            Expr::Like {
                negated,
                any: false,
                expr: value,
                pattern,
                escape_char,
            } => self.like(
                expr,
                *negated,
                value,
                pattern,
                escape_char.as_deref(),
                false,
            ),
            Expr::ILike {
                negated,
                any: false,
                expr: value,
                pattern,
                escape_char,
            } => self.like(expr, *negated, value, pattern, escape_char.as_deref(), true),
            Expr::UnaryOp { op, expr: inner } => {
                let inner_text = self.expr(inner);
                match op {
                    UnaryOperator::Not => format!("NOT {inner_text}"),
                    // A space, so that two minus signs never make a comment.
                    UnaryOperator::Minus if inner_text.starts_with('-') => {
                        format!("- {inner_text}")
                    }
                    UnaryOperator::Minus => format!("-{inner_text}"),
                    UnaryOperator::Plus => format!("+{inner_text}"),
                    _ => self.keep(expr),
                }
            }
            Expr::BinaryOp { left, op, right } => self.binary(expr, left, op, right),
            Expr::Cast {
                kind,
                expr: inner,
                data_type,
                format: None,
            } => self.cast(
                expr,
                matches!(kind, CastKind::TryCast | CastKind::SafeCast),
                inner,
                data_type,
            ),
            Expr::TypedString(typed) => {
                let text = Expr::Value(typed.value.clone());
                self.cast(expr, false, &text, &typed.data_type)
            }
            Expr::Extract {
                field, expr: from, ..
            } => self.part(expr, &field.to_string(), from),
            Expr::Ceil {
                expr: inner,
                field: CeilFloorKind::DateTimeField(DateTimeField::NoDateTime),
            } => self.named(expr, "ceil", &[&**inner]),
            Expr::Floor {
                expr: inner,
                field: CeilFloorKind::DateTimeField(DateTimeField::NoDateTime),
            } => self.named(expr, "floor", &[&**inner]),
            Expr::Position { expr: part, r#in } => self.named(expr, "strpos", &[&**r#in, &**part]),
            Expr::Substring {
                expr: text,
                substring_from: Some(from),
                substring_for,
                ..
            } => {
                let mut args: Vec<&Expr> = vec![text, from];
                args.extend(substring_for.as_deref());
                self.named(expr, "substring", &args)
            }
            Expr::Trim {
                trim_where,
                trim_what: None,
                expr: text,
                trim_characters: None,
            } => {
                let name = match trim_where {
                    None | Some(TrimWhereField::Both) => "trim",
                    Some(TrimWhereField::Leading) => "ltrim",
                    Some(TrimWhereField::Trailing) => "rtrim",
                };
                self.named(expr, name, &[&**text])
            }
            Expr::Case {
                operand,
                conditions,
                else_result,
                ..
            } => {
                let mut out = "CASE".to_string();
                if let Some(operand) = operand {
                    out.push_str(&format!(" {}", self.expr(operand)));
                }
                for when in conditions {
                    let condition = self.expr(&when.condition);
                    let result = self.expr(&when.result);
                    out.push_str(&format!(" WHEN {condition} THEN {result}"));
                }
                if let Some(other) = else_result {
                    out.push_str(&format!(" ELSE {}", self.expr(other)));
                }
                out.push_str(" END");
                out
            }
            Expr::Exists { subquery, negated } => format!(
                "{}EXISTS (\n{}\n)",
                if *negated { "NOT " } else { "" },
                self.query(subquery, false)
            ),
            Expr::Subquery(query) => format!("(\n{}\n)", self.query(query, false)),
            Expr::GroupingSets(sets) => self.sets("GROUPING SETS", sets),
            Expr::Cube(sets) => self.sets("CUBE", sets),
            Expr::Rollup(sets) => self.sets("ROLLUP", sets),
            Expr::Function(function) => self.function(expr, function),
            _ => self.keep(expr),
        }
    }

    /// A call by DuckDB's name with plain arguments.
    fn named(&mut self, whole: &Expr, name: &str, args: &[&Expr]) -> String {
        self.review_position(name, args);
        let args: Vec<String> = args.iter().map(|a| self.expr(a)).collect();
        functions::call(name, &args, self.target).unwrap_or_else(|| self.keep(whole))
    }

    fn like(
        &mut self,
        whole: &Expr,
        negated: bool,
        value: &Expr,
        pattern: &Expr,
        escape: Option<&Expr>,
        any_case: bool,
    ) -> String {
        let backslash = matches!(pattern, Expr::Value(v) if matches!(&v.value, Value::SingleQuotedString(s) if s.contains('\\')));
        // Most targets treat a backslash in a pattern as an escape by default.
        if (backslash && self.target != Target::Snowflake)
            || (escape.is_some() && matches!(self.target, Target::BigQuery | Target::ClickHouse))
        {
            return self.keep(whole);
        }
        let mut value = self.expr(value);
        let mut pattern = self.expr(pattern);
        let mut word = "LIKE";
        if any_case {
            if self.target == Target::BigQuery {
                value = format!("LOWER({value})");
                pattern = format!("LOWER({pattern})");
            } else {
                word = "ILIKE";
            }
        }
        let escape = escape.map_or_else(String::new, |e| format!(" ESCAPE {}", self.expr(e)));
        format!("{value}{} {word} {pattern}{escape}", not(negated))
    }

    fn binary(&mut self, whole: &Expr, left: &Expr, op: &BinaryOperator, right: &Expr) -> String {
        if let Expr::Interval(interval) = right
            && matches!(op, BinaryOperator::Plus | BinaryOperator::Minus)
        {
            let left = self.expr(left);
            return match self.interval(interval) {
                Some(interval) => format!("{left} {op} {interval}"),
                None => self.keep(whole),
            };
        }
        let sign = match op {
            BinaryOperator::Plus => "+",
            BinaryOperator::Minus => "-",
            BinaryOperator::Multiply => "*",
            BinaryOperator::StringConcat => "||",
            BinaryOperator::Gt => ">",
            BinaryOperator::Lt => "<",
            BinaryOperator::GtEq => ">=",
            BinaryOperator::LtEq => "<=",
            BinaryOperator::Eq => "=",
            BinaryOperator::NotEq => "<>",
            BinaryOperator::And => "AND",
            BinaryOperator::Or => "OR",
            BinaryOperator::Divide => {
                if self.target != Target::ClickHouse {
                    self.review_division();
                }
                if self.target == Target::Snowflake {
                    self.review(
                        "workbench.lakehouse.review_division_digits",
                        "Snowflake keeps about 6 decimals when it divides whole numbers or decimals. DuckDB keeps more.",
                    );
                }
                let left = self.expr(left);
                let right = self.expr(right);
                return if self.target == Target::Redshift {
                    // Two whole numbers would divide to a whole number.
                    format!("CAST({left} AS DOUBLE PRECISION) / {right}")
                } else {
                    format!("{left} / {right}")
                };
            }
            BinaryOperator::Modulo => {
                self.review_division();
                let left = self.expr(left);
                let right = self.expr(right);
                return if self.target == Target::BigQuery {
                    format!("MOD({left}, {right})")
                } else {
                    format!("{left} % {right}")
                };
            }
            BinaryOperator::DuckIntegerDivide => {
                self.review_division();
                let left = self.expr(left);
                let right = self.expr(right);
                return match self.target {
                    Target::BigQuery => format!("DIV({left}, {right})"),
                    Target::Databricks => format!("({left} DIV {right})"),
                    _ => self.keep(whole),
                };
            }
            _ => return self.keep(whole),
        };
        let left = self.expr(left);
        let right = self.expr(right);
        format!("{left} {sign} {right}")
    }

    fn cast(&mut self, whole: &Expr, lenient: bool, inner: &Expr, to: &DataType) -> String {
        let Some(name) = functions::data_type(&to.to_string(), self.target) else {
            return self.keep(whole);
        };
        if functions::drops_digits(&to.to_string()) {
            self.review_target(
                "workbench.lakehouse.review_cast",
                "DuckDB rounds when a cast drops digits. {target} can round a half another way or cut the digits off.",
            );
        }
        if functions::has_zone(&to.to_string()) {
            self.review_clock();
        }
        let inner = self.expr(inner);
        match (self.target, lenient) {
            (Target::ClickHouse, true) => {
                format!("accurateCastOrNull({inner}, {})", self.string(&name))
            }
            // A plain ClickHouse type cannot hold the NULL of a nullable column.
            (Target::ClickHouse, false) => format!("CAST({inner} AS Nullable({name}))"),
            (Target::BigQuery, true) => format!("SAFE_CAST({inner} AS {name})"),
            (Target::Snowflake, true) => {
                self.review(
                    "workbench.lakehouse.review_try_cast",
                    "TRY_CAST in Snowflake accepts text only.",
                );
                format!("TRY_CAST({inner} AS {name})")
            }
            (_, true) => format!("TRY_CAST({inner} AS {name})"),
            (_, false) => format!("CAST({inner} AS {name})"),
        }
    }

    /// `INTERVAL 3 DAY`, `INTERVAL '3' DAY` and `INTERVAL '3 days'`.
    fn interval(&self, interval: &Interval) -> Option<String> {
        if interval.last_field.is_some() || interval.leading_precision.is_some() {
            return None;
        }
        let Expr::Value(value) = interval.value.as_ref() else {
            return None;
        };
        let text = match &value.value {
            Value::Number(number, _) => number.to_string(),
            Value::SingleQuotedString(text) => text.trim().to_string(),
            _ => return None,
        };
        let (count, unit) = match &interval.leading_field {
            Some(field) => (text, field.to_string()),
            None => {
                let (count, unit) = text.split_once(' ')?;
                (count.to_string(), unit.trim().to_string())
            }
        };
        let count: i64 = count.parse().ok()?;
        let unit = unit_name(&unit)?;
        if unit == "QUARTER" {
            return None;
        }
        Some(match self.target {
            Target::Snowflake | Target::Redshift => {
                format!("INTERVAL '{count} {}'", unit.to_ascii_lowercase())
            }
            Target::Databricks => format!("INTERVAL '{count}' {unit}"),
            Target::BigQuery | Target::ClickHouse => format!("INTERVAL {count} {unit}"),
        })
    }

    /// `EXTRACT(field FROM x)` and the functions that mean the same.
    fn part(&mut self, whole: &Expr, field: &str, from: &Expr) -> String {
        let field = field.trim_matches('\'').to_ascii_uppercase();
        let x = self.expr(from);
        let plain = |name: &str| format!("EXTRACT({name} FROM {x})");
        let click = self.target == Target::ClickHouse;
        if self.target == Target::Snowflake
            && matches!(field.as_str(), "DOW" | "DAYOFWEEK" | "WEEKDAY")
        {
            self.review_week();
        }
        let form = match field.as_str() {
            "DOW" | "DAYOFWEEK" | "WEEKDAY" => Some(match self.target {
                Target::Snowflake => plain("DAYOFWEEK"),
                Target::BigQuery | Target::Databricks => {
                    format!("({} - 1)", plain("DAYOFWEEK"))
                }
                Target::Redshift => plain("DOW"),
                Target::ClickHouse => format!("(toDayOfWeek({x}) % 7)"),
            }),
            "DOY" | "DAYOFYEAR" => Some(match self.target {
                Target::Snowflake | Target::BigQuery => plain("DAYOFYEAR"),
                Target::Databricks | Target::Redshift => plain("DOY"),
                Target::ClickHouse => format!("toDayOfYear({x})"),
            }),
            "WEEK" | "WEEKS" | "WEEKOFYEAR" => Some(match self.target {
                Target::Snowflake => plain("WEEKISO"),
                Target::BigQuery => plain("ISOWEEK"),
                Target::Databricks | Target::Redshift => plain("WEEK"),
                Target::ClickHouse => format!("toISOWeek({x})"),
            }),
            other => unit_name(other).map(|unit| match unit {
                "SECOND" if click => format!("toSecond({x})"),
                "QUARTER" if click => format!("toQuarter({x})"),
                // EXTRACT would keep the fraction, which DuckDB leaves out.
                "SECOND" if self.target == Target::Databricks => format!("second({x})"),
                unit => plain(unit),
            }),
        };
        form.unwrap_or_else(|| self.keep(whole))
    }

    fn window(&mut self, spec: &WindowSpec, wants_frame: bool) -> String {
        let mut parts = Vec::new();
        if let Some(name) = &spec.window_name {
            parts.push(self.ident(name));
        }
        if !spec.partition_by.is_empty() {
            parts.push(format!("PARTITION BY {}", self.list(&spec.partition_by)));
        }
        if !spec.order_by.is_empty() {
            parts.push(format!(
                "ORDER BY {}",
                self.order_items(&spec.order_by, true)
            ));
        }
        match &spec.window_frame {
            Some(frame) => {
                let whole = |bound: &WindowFrameBound| match bound {
                    WindowFrameBound::CurrentRow => true,
                    WindowFrameBound::Preceding(n) | WindowFrameBound::Following(n) => {
                        n.as_deref().is_none_or(|n| matches!(n, Expr::Value(_)))
                    }
                };
                let known = whole(&frame.start_bound)
                    && frame.end_bound.as_ref().is_none_or(whole)
                    && match frame.units {
                        WindowFrameUnits::Rows => true,
                        WindowFrameUnits::Range => self.target != Target::Redshift,
                        WindowFrameUnits::Groups => false,
                    };
                let text = match &frame.end_bound {
                    Some(end) => {
                        format!("{} BETWEEN {} AND {end}", frame.units, frame.start_bound)
                    }
                    None => format!("{} {}", frame.units, frame.start_bound),
                };
                if !known {
                    self.keep(&text);
                }
                parts.push(text);
            }
            None if wants_frame && self.target == Target::Redshift && !spec.order_by.is_empty() => {
                self.review(
                    "workbench.lakehouse.review_frame",
                    "Redshift needs a window frame. ROWS was used, so rows that tie in the order can get other values.",
                );
                parts.push("ROWS UNBOUNDED PRECEDING".to_string());
            }
            None => {}
        }
        format!("({})", parts.join(" "))
    }

    fn function(&mut self, whole: &Expr, function: &Function) -> String {
        let name = match function.name.0.as_slice() {
            [ObjectNamePart::Identifier(ident)] => ident.value.to_ascii_lowercase(),
            _ => return self.keep(whole),
        };
        if function.uses_odbc_syntax
            || !matches!(function.parameters, FunctionArguments::None)
            || !function.within_group.is_empty()
            || function.null_treatment.is_some()
        {
            return self.keep(whole);
        }
        let empty = FunctionArgumentList {
            duplicate_treatment: None,
            args: Vec::new(),
            clauses: Vec::new(),
        };
        let list = match &function.args {
            FunctionArguments::None => &empty,
            FunctionArguments::List(list) => list,
            FunctionArguments::Subquery(_) => return self.keep(whole),
        };
        let mut star = false;
        let mut plain: Vec<&Expr> = Vec::new();
        for arg in &list.args {
            match arg {
                FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) => plain.push(expr),
                FunctionArg::Unnamed(FunctionArgExpr::Wildcard) => star = true,
                _ => return self.keep(whole),
            }
        }
        let distinct = matches!(list.duplicate_treatment, Some(DuplicateTreatment::Distinct));
        // FILTER becomes a CASE where the target has no FILTER.
        let native_filter = matches!(self.target, Target::Databricks | Target::ClickHouse);
        let inner_filter = function.filter.as_deref().filter(|_| !native_filter);

        let call = if name == "count" && plain.is_empty() {
            match inner_filter {
                None => Some("COUNT(*)".to_string()),
                Some(filter) => Some(format!("COUNT(CASE WHEN {} THEN 1 END)", self.expr(filter))),
            }
        } else if star {
            None
        } else if matches!(name.as_str(), "string_agg" | "group_concat" | "listagg") {
            self.string_agg(list, &plain, distinct, inner_filter)
        } else if !list.clauses.is_empty() {
            None
        } else {
            let special = if distinct || function.filter.is_some() {
                None
            } else {
                self.special(whole, &name, &plain)
            };
            match special {
                Some(text) => Some(text),
                None => {
                    let mut args: Vec<String> = plain.iter().map(|e| self.expr(e)).collect();
                    let filtered = match (inner_filter, args.as_mut_slice()) {
                        (None, _) => true,
                        (Some(filter), [only]) => {
                            *only = format!("CASE WHEN {} THEN {only} END", self.expr(filter));
                            true
                        }
                        _ => false,
                    };
                    let distinct_ok = !distinct || args.len() == 1;
                    if distinct && let Some(first) = args.first_mut() {
                        first.insert_str(0, "DISTINCT ");
                    }
                    // A template would put DISTINCT inside its cast.
                    let template = distinct && name == "avg" && self.target == Target::Redshift;
                    functions::call(&name, &args, self.target)
                        .filter(|_| filtered && distinct_ok && !template)
                }
            }
        };
        let Some(mut out) = call else {
            return self.keep(whole);
        };
        self.review_function(&name);
        self.review_position(&name, &plain);
        if native_filter && let Some(filter) = &function.filter {
            out.push_str(&format!(" FILTER (WHERE {})", self.expr(filter)));
        }
        match &function.over {
            None => {}
            Some(WindowType::NamedWindow(window)) => {
                out.push_str(&format!(" OVER {}", self.ident(window)));
            }
            Some(WindowType::WindowSpec(spec)) => {
                let wants_frame = !matches!(
                    name.as_str(),
                    "row_number"
                        | "rank"
                        | "dense_rank"
                        | "percent_rank"
                        | "cume_dist"
                        | "ntile"
                        | "lag"
                        | "lead"
                );
                let mut spec = spec.clone();
                if name == "last_value"
                    && self.target == Target::Snowflake
                    && spec.window_frame.is_none()
                    && !spec.order_by.is_empty()
                {
                    // Snowflake's own default reaches to the end of the
                    // partition; DuckDB's stops at the current row.
                    spec.window_frame = Some(WindowFrame {
                        units: WindowFrameUnits::Range,
                        start_bound: WindowFrameBound::Preceding(None),
                        end_bound: Some(WindowFrameBound::CurrentRow),
                    });
                }
                out.push_str(&format!(" OVER {}", self.window(&spec, wants_frame)));
            }
        }
        out
    }

    fn review_alias(&mut self) {
        if self.target == Target::ClickHouse {
            self.review(
                "workbench.lakehouse.review_alias_first",
                "A name in the select list can also be a column here. ClickHouse takes the select list first, DuckDB the column.",
            );
        } else {
            self.review_target(
                "workbench.lakehouse.review_alias",
                "WHERE uses a name from the select list. {target} accepts only column names there.",
            );
        }
    }

    fn review_division(&mut self) {
        self.review_target(
            "workbench.lakehouse.review_division",
            "DuckDB gives no error when it divides by zero. {target} can stop the query.",
        );
    }

    /// `join_use_nulls`, `group_by_use_nulls` and
    /// `aggregate_functions_null_for_empty` are off by default.
    fn review_defaults(&mut self) {
        if self.target == Target::ClickHouse {
            self.review(
                "workbench.lakehouse.review_defaults",
                "ClickHouse can give 0 or an empty value where DuckDB gives null: in outer joins, subtotals and aggregates without rows.",
            );
        }
    }

    fn review_clock(&mut self) {
        self.review_target(
            "workbench.lakehouse.review_clock",
            "The time zone of the {target} session applies here, not the one of this computer.",
        );
    }

    fn review_week(&mut self) {
        self.review(
            "workbench.lakehouse.review_week",
            "The first day of the week is a setting in Snowflake (WEEK_START).",
        );
    }

    /// Positions and lengths that count from the end, or from zero.
    fn review_position(&mut self, name: &str, args: &[&Expr]) {
        let from = match name {
            "substring" | "substr" | "left" | "right" => 1,
            "split_part" => 2,
            _ => return,
        };
        if !args.iter().skip(from).all(|arg| is_positive(arg)) {
            self.review_target(
                "workbench.lakehouse.review_position",
                "A position or length of zero or less can give another text in {target}.",
            );
        }
    }

    fn review_function(&mut self, name: &str) {
        match name {
            "mod" => self.review_division(),
            "now" | "current_timestamp" | "get_current_timestamp" | "today" | "current_date" => {
                self.review_clock();
            }
            "sum" | "min" | "max" | "avg" | "mean" | "any_value" | "arg_max" | "argmax"
            | "max_by" | "arg_min" | "argmin" | "min_by" | "median" => self.review_defaults(),
            "greatest" | "least" if matches!(self.target, Target::Snowflake | Target::BigQuery) => {
                self.review_target(
                    "workbench.lakehouse.review_greatest",
                    "GREATEST and LEAST skip nulls in DuckDB. In {target} one null makes the result null.",
                );
            }
            "concat" => self.review_target(
                "workbench.lakehouse.review_concat",
                "CONCAT skips nulls in DuckDB. In {target} one null makes the result null.",
            ),
            "regexp_matches" => self.review_target(
                "workbench.lakehouse.review_regex",
                "Check the regular expression. {target} has its own pattern rules.",
            ),
            "round" if self.target == Target::ClickHouse => self.review(
                "workbench.lakehouse.review_round",
                "ClickHouse rounds a half in a decimal fraction to the nearest even digit.",
            ),
            _ => {}
        }
    }

    /// Functions whose arguments change place or meaning.
    fn special(&mut self, whole: &Expr, name: &str, args: &[&Expr]) -> Option<String> {
        match (name, args) {
            (
                "year" | "quarter" | "month" | "day" | "dayofmonth" | "hour" | "minute" | "second"
                | "week" | "weekofyear" | "dayofweek" | "weekday" | "dayofyear",
                [x],
            ) => {
                let field = if name == "dayofmonth" { "day" } else { name };
                Some(self.part(whole, field, x))
            }
            ("date_part" | "datepart", [field, x]) => {
                let field = text_of(field)?;
                Some(self.part(whole, &field, x))
            }
            ("date_trunc" | "datetrunc", [unit, x]) => {
                let unit = text_of(unit).and_then(|u| unit_name(&u))?;
                if unit == "WEEK" && self.target == Target::Snowflake {
                    self.review_week();
                }
                let x = self.expr(x);
                Some(match self.target {
                    Target::BigQuery => {
                        let unit = if unit == "WEEK" { "ISOWEEK" } else { unit };
                        format!("DATE_TRUNC({x}, {unit})")
                    }
                    Target::ClickHouse => {
                        format!("date_trunc('{}', {x})", unit.to_ascii_lowercase())
                    }
                    _ => format!("DATE_TRUNC('{}', {x})", unit.to_ascii_lowercase()),
                })
            }
            ("date_diff" | "datediff", [unit, from, to]) => {
                let unit = text_of(unit).and_then(|u| unit_name(&u))?;
                if unit == "WEEK" && self.target == Target::Snowflake {
                    self.review_week();
                }
                let from = self.expr(from);
                let to = self.expr(to);
                let calendar = matches!(unit, "DAY" | "WEEK" | "MONTH" | "QUARTER" | "YEAR");
                match self.target {
                    Target::Snowflake => Some(format!("DATEDIFF({unit}, {from}, {to})")),
                    Target::Redshift if unit != "WEEK" => {
                        Some(format!("DATEDIFF({unit}, {from}, {to})"))
                    }
                    Target::ClickHouse if unit != "WEEK" => Some(format!(
                        "dateDiff('{}', {from}, {to})",
                        unit.to_ascii_lowercase()
                    )),
                    Target::BigQuery if calendar => {
                        let unit = if unit == "WEEK" { "ISOWEEK" } else { unit };
                        Some(format!(
                            "DATE_DIFF(CAST({to} AS DATE), CAST({from} AS DATE), {unit})"
                        ))
                    }
                    Target::Databricks if unit == "DAY" => Some(format!("datediff({to}, {from})")),
                    _ => None,
                }
            }
            ("concat", [_, _, ..]) => {
                let args: Vec<String> = args.iter().map(|a| self.expr(a)).collect();
                Some(match self.target {
                    // Redshift's CONCAT takes two arguments only.
                    Target::Redshift => format!("({})", args.join(" || ")),
                    Target::Databricks | Target::ClickHouse => {
                        format!("concat({})", args.join(", "))
                    }
                    _ => format!("CONCAT({})", args.join(", ")),
                })
            }
            _ => None,
        }
    }

    fn string_agg(
        &mut self,
        list: &FunctionArgumentList,
        args: &[&Expr],
        distinct: bool,
        filter: Option<&Expr>,
    ) -> Option<String> {
        let (value, separator) = match args {
            [value] => (self.expr(value), "','".to_string()),
            [value, separator] => (self.expr(value), self.expr(separator)),
            _ => return None,
        };
        let value = match filter {
            Some(filter) => format!("CASE WHEN {} THEN {value} END", self.expr(filter)),
            None => value,
        };
        let distinct = if distinct { "DISTINCT " } else { "" };
        let order = match list.clauses.as_slice() {
            [] => None,
            [FunctionArgumentClause::OrderBy(items)] => {
                Some(self.order_items(items, self.target != Target::BigQuery))
            }
            _ => return None,
        };
        match self.target {
            Target::Snowflake | Target::Redshift => {
                let within = order.map_or_else(String::new, |order| {
                    format!(" WITHIN GROUP (ORDER BY {order})")
                });
                Some(format!("LISTAGG({distinct}{value}, {separator}){within}"))
            }
            Target::BigQuery => {
                if order.is_some() {
                    self.review(
                        "workbench.lakehouse.review_null_order",
                        "BigQuery cannot say where nulls go in the order of STRING_AGG, so rows without a sort value can move.",
                    );
                }
                let order = order.map_or_else(String::new, |order| format!(" ORDER BY {order}"));
                Some(format!("STRING_AGG({distinct}{value}, {separator}{order})"))
            }
            Target::Databricks | Target::ClickHouse => None,
        }
    }
}

fn reads_files() -> DisplayMessage {
    DisplayMessage::new(
        "workbench.lakehouse.reads_files",
        "This reads files directly. Add them as a source and name their warehouse table.",
    )
}

fn not(negated: bool) -> &'static str {
    if negated { " NOT" } else { "" }
}

/// Names the select list gives to anything but the column of that name.
fn computed_aliases(items: &[SelectItem]) -> BTreeSet<String> {
    items
        .iter()
        .filter_map(|item| match item {
            SelectItem::ExprWithAlias { expr, alias }
                if !matches!(expr, Expr::Identifier(i) if i.value.eq_ignore_ascii_case(&alias.value)) =>
            {
                Some(alias.value.to_ascii_lowercase())
            }
            _ => None,
        })
        .collect()
}

fn is_positive(expr: &Expr) -> bool {
    matches!(expr, Expr::Value(ValueWithSpan { value: Value::Number(number, _), .. })
        if number.to_string().parse::<u64>().is_ok_and(|n| n > 0))
}

/// The text of a string literal argument.
fn text_of(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Value(ValueWithSpan {
            value: Value::SingleQuotedString(text),
            ..
        }) => Some(text.clone()),
        _ => None,
    }
}

/// A calendar or clock unit, however DuckDB lets it be written.
fn unit_name(text: &str) -> Option<&'static str> {
    Some(match text.trim().to_ascii_lowercase().as_str() {
        "year" | "years" | "yr" | "y" => "YEAR",
        "quarter" | "quarters" => "QUARTER",
        "month" | "months" | "mon" => "MONTH",
        "week" | "weeks" | "w" => "WEEK",
        "day" | "days" | "d" => "DAY",
        "hour" | "hours" | "hr" | "h" => "HOUR",
        "minute" | "minutes" | "min" | "m" => "MINUTE",
        "second" | "seconds" | "sec" | "s" => "SECOND",
        _ => return None,
    })
}
