//! Which columns of a cell's result may not be published.
//!
//! The names on a result are not enough: `SELECT ssn AS ref` has no `ssn` in
//! it. Each query is followed back to its tables with the same rules that
//! guard what goes to an AI, and a column that cannot be followed is held
//! back.
//!
//! What the author sees masked in the app counts as well: the Mask formats of
//! Settings and the `mask=` lines of the notebook go by the column's name.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use sqlly_core::{DatabaseType, MaskRule, MaskingOverrides, RuleScope};

use super::build::HeldReason;
use crate::masking::{MaskingRules, columns_for_ai_of, is_masked_field, same_name, should_mask};
use crate::notebook::expand::substitute_relations;
use crate::notebook::params::{bind_sql, find_param_uses};
use crate::notebook::references::{RefTarget, cell_references};
use crate::notebook::{
    Cell, CellKind, CellOutput, Dialects, ExecClass, ExpandOptions, Expansion, NotebookDoc,
    ParamType, ResolvedParams, expand_sql,
};
use crate::notebook_security::redact::looks_sensitive_column;

/// Deeper chains of cells than this are not followed.
const MAX_CHAIN: usize = 32;
/// Stands in a traced query for the value of a sensitive parameter, and counts
/// as a masked column.
const SENSITIVE_VALUE: &str = "sqlly_sensitive_parameter_value";

pub struct Tracer<'a> {
    pub doc: &'a NotebookDoc,
    pub outputs: &'a BTreeMap<String, CellOutput>,
    pub dialects: &'a Dialects,
    pub params: &'a ResolvedParams,
    pub rules: &'a MaskingRules,
    /// Per cell id: the overrides of the connection it ran on. A cell that is
    /// not in here is held to the rules alone.
    pub overrides: &'a BTreeMap<String, MaskingOverrides>,
    /// Column names that are masked wherever they occur; see [`asked_masks`].
    pub masks: &'a [String],
    /// What was found so far. A cell being followed counts as untraced, so
    /// cells that read each other end.
    pub found: RefCell<BTreeMap<String, Vec<Option<HeldReason>>>>,
}

/// Whether `name` stands in `sql` as a word of its own.
fn mentions(sql: &str, name: &str) -> bool {
    let (sql, name) = (sql.to_lowercase(), name.to_lowercase());
    let part = |c: char| c.is_alphanumeric() || c == '_';
    !name.is_empty()
        && sql.match_indices(&name).any(|(at, _)| {
            !sql[..at].chars().next_back().is_some_and(part)
                && !sql[at + name.len()..].chars().next().is_some_and(part)
        })
}

fn name_rule(name: &str) -> MaskRule {
    MaskRule {
        pattern: name.to_string(),
        scope: RuleScope::ColumnName,
    }
}

/// The names in `list`, separated by `separator` outside of double quotes.
fn quoted_parts(list: &str, separator: char) -> Vec<&str> {
    let mut quoted = false;
    list.split(|c: char| {
        quoted ^= c == '"';
        c == separator && !quoted
    })
    .map(str::trim)
    .collect()
}

fn unquoted(name: &str) -> String {
    match name.strip_prefix('"').and_then(|n| n.strip_suffix('"')) {
        Some(inner) => inner.replace("\"\"", "\""),
        None => name.to_string(),
    }
}

/// What follows the colon in the `-- sqlly <kind>: a; b` comments of `text`,
/// also behind other text on the line, where the app reads some kinds too.
/// Looser than the app, which may ignore a comment that is found here.
fn directives<'t>(text: &'t str, kind: &str) -> Vec<&'t str> {
    text.lines()
        .flat_map(|line| line.match_indices("--").map(move |(at, _)| &line[at + 2..]))
        .filter_map(|rest| {
            let (head, body) = rest.split_once(':')?;
            let mut words = head.split_whitespace();
            (words.next()?.eq_ignore_ascii_case("sqlly")
                && words.next()?.eq_ignore_ascii_case(kind))
            .then_some(body)
        })
        .collect()
}

/// The text of a cell that can hold `-- sqlly` lines: its source, and the
/// lines a table cell keeps in its settings.
fn directive_texts(cell: &Cell) -> Vec<&str> {
    let own = cell.spec.get("directives").and_then(|d| d.as_array());
    own.into_iter()
        .flatten()
        .filter_map(|line| line.as_str())
        .chain([cell.source.as_str()])
        .collect()
}

/// The columns the notebook itself shows masked, by a `mask=` format line.
pub fn asked_masks(doc: &NotebookDoc) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for body in doc
        .cells
        .iter()
        .flat_map(directive_texts)
        .flat_map(|text| directives(text, "format"))
    {
        let of = |key: &str| body.split(';').find_map(|p| p.trim().strip_prefix(key));
        if let (Some(column), Some(_)) = (of("column="), of("mask=")) {
            let column = column.trim();
            if !column.is_empty() && !out.iter().any(|c| c == column) {
                out.push(column.to_string());
            }
        }
    }
    out
}

/// The columns `cell` hides in its grid.
pub fn hidden_columns(cell: &Cell) -> Vec<String> {
    directive_texts(cell)
        .into_iter()
        .flat_map(|text| directives(text, "grid"))
        .flat_map(|body| quoted_parts(body, ';'))
        .filter_map(|part| part.strip_prefix("hide="))
        .flat_map(|list| quoted_parts(list, ','))
        .map(unquoted)
        .filter(|name| !name.is_empty())
        .collect()
}

/// Whether a `-- sqlly grid` line of `cell` has the setting `key`. The app
/// reads these lines more strictly; one it ignores can count here.
fn grid_sets(cell: &Cell, key: &str) -> bool {
    directive_texts(cell)
        .into_iter()
        .flat_map(|text| directives(text, "grid"))
        .any(|body| {
            let body = body.to_ascii_lowercase();
            body.split(key)
                .skip(1)
                .any(|rest| rest.trim_start().starts_with('='))
        })
}

/// Whether the author's own grid of `cell` leaves out rows of its result, by
/// its search or by a column filter.
///
/// Only the app can tell which rows: the filters' grammar and the comparisons
/// live there. So such a table is refused, not published with rows its author
/// does not see.
pub fn hides_rows(cell: &Cell) -> bool {
    let searched = cell.kind == CellKind::Table
        && cell.spec.get("search").is_some_and(|search| {
            search
                .as_str()
                .map_or(!search.is_null(), |text| !text.trim().is_empty())
        });
    matches!(cell.kind, CellKind::Sql | CellKind::Table) && (searched || grid_sets(cell, "filter"))
}

/// Whether the author's own grid of `cell` sorts or groups the rows. A report
/// keeps the order of the query and says so.
pub fn reorders_rows(cell: &Cell) -> bool {
    matches!(cell.kind, CellKind::Sql | CellKind::Table)
        && (grid_sets(cell, "sort") || grid_sets(cell, "group"))
}

/// Whether the query of `cell` asks to be seen as a pivot, with
/// `-- sqlly view: pivot` as its first line. A report shows its rows and says
/// so.
pub fn asks_for_pivot(cell: &Cell) -> bool {
    let first = cell.source.lines().find(|line| !line.trim().is_empty());
    cell.kind == CellKind::Sql
        && first.is_some_and(|line| {
            line.trim_start().starts_with("--")
                && directives(line, "view")
                    .iter()
                    .any(|view| view.trim().eq_ignore_ascii_case("pivot"))
        })
}

/// Whether `exempt` could show the column `name`, on any table.
fn exempts(exempt: &MaskRule, name: &str) -> bool {
    let column = match exempt.scope {
        RuleScope::ColumnName => exempt.pattern.as_str(),
        // Where the column starts in a regular expression is not known.
        RuleScope::TableDotColumn if exempt.pattern.starts_with('/') => return true,
        RuleScope::TableDotColumn => exempt
            .pattern
            .rsplit_once('.')
            .map_or(exempt.pattern.as_str(), |(_, column)| column),
    };
    let rules = MaskingRules {
        enabled: true,
        patterns: Vec::new(),
    };
    let overrides = MaskingOverrides {
        include: vec![name_rule(column)],
        exclude: Vec::new(),
    };
    should_mask(&rules, &overrides, name, None)
}

impl Tracer<'_> {
    /// The rules that hold for a cell whose connection has `own` masks. A
    /// column of [`Self::masks`] is masked even with the rules switched off,
    /// and no exemption shows it.
    fn effective(&self, own: &MaskingOverrides) -> (MaskingRules, MaskingOverrides) {
        let (rules, mut overrides) = if self.rules.enabled {
            (self.rules.clone(), own.clone())
        } else {
            let rules = MaskingRules {
                enabled: true,
                patterns: Vec::new(),
            };
            (rules, MaskingOverrides::default())
        };
        overrides
            .exclude
            .retain(|exempt| !self.masks.iter().any(|name| exempts(exempt, name)));
        overrides
            .include
            .extend(self.masks.iter().map(|name| name_rule(name)));
        (rules, overrides)
    }

    /// Per column of `cell`'s result: why it is held back, if it is.
    pub fn held(&self, cell: &Cell) -> Vec<Option<HeldReason>> {
        self.walk(cell, 0)
    }

    fn walk(&self, cell: &Cell, depth: usize) -> Vec<Option<HeldReason>> {
        if let Some(known) = self.found.borrow().get(&cell.id) {
            return known.clone();
        }
        let columns = self.outputs.get(&cell.id).map_or(0, |o| o.columns.len());
        self.found
            .borrow_mut()
            .insert(cell.id.clone(), vec![Some(HeldReason::Untraced); columns]);
        let held = self.follow(cell, depth);
        self.found
            .borrow_mut()
            .insert(cell.id.clone(), held.clone());
        held
    }

    fn follow(&self, cell: &Cell, depth: usize) -> Vec<Option<HeldReason>> {
        let Some(output) = self.outputs.get(&cell.id) else {
            return Vec::new();
        };
        let names: Vec<String> = output.columns.iter().map(|c| c.name.clone()).collect();
        let engine = output.provenance.naming_engine();
        let all = |why: HeldReason| vec![Some(why); names.len()];
        if depth > MAX_CHAIN {
            return all(HeldReason::Untraced);
        }
        let none = MaskingOverrides::default();
        let (rules, own) = self.effective(self.overrides.get(&cell.id).unwrap_or(&none));
        let mut held: Vec<Option<HeldReason>> = match cell.kind {
            CellKind::Sql => match self.sql(cell, depth) {
                Some((sql, upstream)) => {
                    let mut overrides = own.clone();
                    if sql.contains(SENSITIVE_VALUE) {
                        overrides.include.push(name_rule(SENSITIVE_VALUE));
                    }
                    if !upstream.is_empty() {
                        // An exemption is for a table's column, not for what
                        // another cell already had to hold back.
                        overrides.exclude.clear();
                        overrides
                            .include
                            .extend(upstream.iter().map(|name| name_rule(name)));
                    }
                    let traced = columns_for_ai_of(engine, &rules, &overrides, &sql, &names);
                    let why = match traced.tables {
                        Some(_) => HeldReason::Masked,
                        None if engine.is_some_and(DatabaseType::is_document_store) => {
                            HeldReason::MaskingIsOn
                        }
                        None => HeldReason::Untraced,
                    };
                    traced
                        .hide(true)
                        .into_iter()
                        .map(|hide| hide.then_some(why))
                        .collect()
                }
                None => all(HeldReason::Untraced),
            },
            // A file the author imported: its columns have the names it has.
            CellKind::Attachment => vec![None; names.len()],
            // These compute new columns from their inputs. With nothing held
            // back in any input there is nothing to carry over; otherwise
            // which column carries it is not known.
            _ => {
                let inputs: Option<Vec<&Cell>> = cell
                    .spec_inputs()
                    .iter()
                    .map(|t| self.doc.cell(t).or_else(|| self.doc.resolve(t)))
                    .collect();
                let clean = inputs.is_some_and(|inputs| {
                    !inputs.is_empty()
                        && inputs.iter().all(|input| {
                            self.outputs.contains_key(&input.id)
                                && self.walk(input, depth + 1).iter().all(Option::is_none)
                        })
                });
                if clean {
                    vec![None; names.len()]
                } else {
                    return all(HeldReason::Untraced);
                }
            }
        };
        held.resize(names.len(), Some(HeldReason::Untraced));
        let of_documents = engine.is_none_or(DatabaseType::is_document_store);
        for (held, name) in held.iter_mut().zip(&names) {
            if looks_sensitive_column(name)
                || should_mask(&rules, &own, name, None)
                || of_documents && is_masked_field(&rules, &own, name)
                || self.masks.iter().any(|mask| same_name(mask, name))
            {
                *held = Some(HeldReason::Masked);
            }
        }
        held
    }

    /// The statement as it ran, and the held-back column names of the cells it
    /// reads from. `None` when either is not known.
    fn sql(&self, cell: &Cell, depth: usize) -> Option<(String, Vec<String>)> {
        let materialized = BTreeSet::new();
        let options = ExpandOptions {
            dialects: self.dialects,
            materialized: &materialized,
        };
        let db = self.dialects.for_cell(self.doc, cell);
        let (sql, mut upstream) = match expand_sql(self.doc, &cell.id, options).ok()? {
            Expansion::Sql(expanded) => (expanded.sql, Vec::new()),
            Expansion::NeedsLocalMaterialization { .. } => {
                let mut names = Vec::new();
                for reference in cell_references(self.doc, cell, self.dialects) {
                    let RefTarget::Cell(token) = &reference.target else {
                        continue;
                    };
                    let source = self.doc.resolve(token)?;
                    names.extend(self.held_names(source, depth)?);
                }
                let sql = substitute_relations(self.doc, &cell.id, self.dialects, &|c| {
                    db.quote_identifier(c.relation_name())
                })
                .ok()?;
                (sql, names)
            }
        };
        if cell.exec_class() == ExecClass::Local {
            // Local data can also be read by a cell's plain name.
            for other in self.doc.cells.iter().filter(|c| c.id != cell.id) {
                if mentions(&sql, other.relation_name())
                    && (other.kind == CellKind::Sql || self.outputs.contains_key(&other.id))
                {
                    upstream.extend(self.held_names(other, depth)?);
                }
            }
        }
        let sql = self.without_sensitive_values(db, &sql);
        let bound = bind_sql(db, &sql, &self.doc.parameters, self.params).ok()?;
        // A reference nobody replaced: this is not the text that ran.
        (!bound.sql.contains("{{")).then_some((bound.sql, upstream))
    }

    /// `sql` with a masked column's name wherever it uses a sensitive
    /// parameter, so that a column made from the value is found. As a value it
    /// would be a harmless constant.
    fn without_sensitive_values(&self, db: DatabaseType, sql: &str) -> String {
        let mut out = String::with_capacity(sql.len());
        let mut last = 0;
        for used in find_param_uses(db, sql, &self.doc.parameters) {
            // The name of a column or table is needed to follow the query, and
            // a stored secret is refused when the query is bound.
            let replace = self.doc.parameter(&used.name).is_some_and(|def| {
                def.is_redacted()
                    && !matches!(def.ty, ParamType::Identifier { .. } | ParamType::SecretRef)
            });
            if replace {
                out.push_str(&sql[last..used.start]);
                out.push_str(SENSITIVE_VALUE);
                last = used.end;
            }
        }
        out.push_str(&sql[last..]);
        out
    }

    /// The cells whose kept results `cell` was computed from.
    fn results_read(&self, cell: &Cell) -> Vec<&Cell> {
        let find = |token: &String| self.doc.cell(token).or_else(|| self.doc.resolve(token));
        if cell.kind != CellKind::Sql {
            return cell.spec_inputs().iter().filter_map(find).collect();
        }
        let local = cell.exec_class() == ExecClass::Local;
        let materialized = BTreeSet::new();
        let options = ExpandOptions {
            dialects: self.dialects,
            materialized: &materialized,
        };
        // Otherwise the queries it names became part of its own.
        if !local
            && matches!(
                expand_sql(self.doc, &cell.id, options),
                Ok(Expansion::Sql(_))
            )
        {
            return Vec::new();
        }
        let mut read: Vec<&Cell> = cell_references(self.doc, cell, self.dialects)
            .iter()
            .filter_map(|reference| match &reference.target {
                RefTarget::Cell(token) => find(token),
                RefTarget::Param { .. } => None,
            })
            .collect();
        if local {
            read.extend(
                self.doc
                    .cells
                    .iter()
                    .filter(|c| c.id != cell.id && mentions(&cell.source, c.relation_name())),
            );
        }
        read
    }

    /// Whether a result that `cell` was computed from, at any distance, lacks
    /// rows. Not every way to run a notebook notes this on the result itself.
    pub fn reads_part(&self, cell: &Cell) -> bool {
        let mut seen = BTreeSet::from([cell.id.as_str()]);
        let mut open = self.results_read(cell);
        while let Some(input) = open.pop() {
            // All rows of an attachment are read; what is kept is a preview.
            if input.kind == CellKind::Attachment || !seen.insert(input.id.as_str()) {
                continue;
            }
            let kept = self.outputs.get(&input.id);
            if kept.is_some_and(|o| !o.completeness.supports_summaries()) {
                return true;
            }
            open.extend(self.results_read(input));
        }
        false
    }

    fn held_names(&self, cell: &Cell, depth: usize) -> Option<Vec<String>> {
        let output = self.outputs.get(&cell.id)?;
        let held = self.walk(cell, depth + 1);
        Some(
            output
                .columns
                .iter()
                .zip(held)
                .filter(|(_, held)| held.is_some())
                .map(|(column, _)| column.name.clone())
                .collect(),
        )
    }
}
