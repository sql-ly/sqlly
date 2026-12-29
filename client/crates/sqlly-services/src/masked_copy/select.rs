//! Which rows to copy.
//!
//! Only keys and relationship columns are read here. Every selected row pulls
//! in the rows it refers to. A row that was asked for (a starting row, or one
//! reached from a parent) also pulls in its children; a row that is only there
//! because something refers to it does not, otherwise one order would bring in
//! its customer and then every order that customer ever placed.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use sqlly_core::{CellValue, DisplayMessage, StudioError, StudioResult};

use super::engine::CopyEngine;
use super::messages::{failure, message, table_failure};
use super::plan::{CopyPlan, RowMode, nullable_columns, shortened};
use super::schema::{Column, DatabaseSchema, Relationship, Table, TableId, number};
use super::session::Session;

/// Values per `IN` list, or rows per list of composite keys.
const SINGLE_BATCH: usize = 500;
const COMPOSITE_BATCH: usize = 100;

/// A cell as a map key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum Part {
    Null,
    Bool(bool),
    Int(i64),
    Float(u64),
    Text(String),
    Bytes(Vec<u8>),
}

impl From<&CellValue> for Part {
    fn from(value: &CellValue) -> Self {
        match value {
            CellValue::Null => Self::Null,
            CellValue::Bool(flag) => Self::Bool(*flag),
            CellValue::I64(number) => Self::Int(*number),
            CellValue::F64(number) => Self::Float(number.to_bits()),
            CellValue::String(text) => Self::Text(text.clone()),
            CellValue::Bytes(bytes) => Self::Bytes(bytes.clone()),
        }
    }
}

fn parts(values: &[CellValue]) -> Vec<Part> {
    values.iter().map(Part::from).collect()
}

struct Row {
    /// Values of [`TableRows::columns`].
    values: Vec<CellValue>,
    /// Asked for, so its children belong to the copy as well.
    wanted: bool,
    /// Per relationship with a condition, whether this row meets it.
    applies: Vec<bool>,
}

/// The selected rows of one table.
pub struct TableRows {
    /// What is held per row: the key and relationship columns, or every
    /// copied column when the table has no key.
    columns: Vec<String>,
    key: Vec<usize>,
    rows: Vec<Row>,
    index: HashMap<Vec<Part>, Vec<usize>>,
    /// Rows from here on have not been followed yet.
    parents_done: usize,
    /// Wanted rows whose children are still to be read.
    children_due: Vec<usize>,
}

impl TableRows {
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// The names of the values that [`Self::whole_rows`] gives.
    pub(super) fn columns(&self) -> &[String] {
        &self.columns
    }

    fn position(&self, column: &str) -> Option<usize> {
        self.columns.iter().position(|name| name == column)
    }

    /// Whole rows, for a table without a key.
    pub(super) fn whole_rows(&self) -> impl Iterator<Item = &[CellValue]> {
        self.rows.iter().map(|row| row.values.as_slice())
    }

    /// Each row's values of `columns`, which must be relationship columns.
    pub(super) fn references(&self, columns: &[String]) -> impl Iterator<Item = Vec<CellValue>> {
        let positions: Vec<usize> = columns
            .iter()
            .filter_map(|name| self.position(name))
            .collect();
        self.rows
            .iter()
            .map(move |row| positions.iter().map(|at| row.values[*at].clone()).collect())
    }

    pub(super) fn keys(&self) -> impl Iterator<Item = Vec<&CellValue>> {
        self.rows
            .iter()
            .map(|row| self.key.iter().map(|at| &row.values[*at]).collect())
    }
}

pub struct Selection {
    pub tables: BTreeMap<TableId, TableRows>,
    pub warnings: Vec<DisplayMessage>,
    /// Child columns to write as NULL, by table: for the listed references
    /// the parent is not part of the copy.
    pub(super) cut: BTreeMap<TableId, Vec<Cut>>,
}

/// A relationship whose parent may be missing from the copy.
pub(super) struct Cut {
    pub relationship: Relationship,
    /// The columns set to NULL.
    pub columns: Vec<String>,
    /// References whose parent is in the copy.
    pub present: HashSet<Vec<Part>>,
}

impl Cut {
    pub fn is_missing(&self, values: &[CellValue]) -> bool {
        !values.iter().any(|value| matches!(value, CellValue::Null))
            && !self.present.contains(&parts(values))
    }
}

impl Selection {
    pub fn total(&self) -> u64 {
        self.tables.values().map(|rows| rows.len() as u64).sum()
    }
}

struct Selector<'a> {
    schema: &'a DatabaseSchema,
    plan: &'a CopyPlan,
    session: &'a mut Session,
    relationships: Vec<Relationship>,
    tables: BTreeMap<TableId, TableRows>,
    /// Parent references already looked up, per relationship.
    asked: Vec<HashSet<Vec<Part>>>,
    /// Those the source does not have.
    missing: Vec<HashSet<Vec<Part>>>,
    stop: &'a (dyn Fn() -> bool + Sync),
    progress: &'a mut (dyn FnMut(&TableId, u64) + Send),
}

pub async fn select_rows(
    schema: &DatabaseSchema,
    plan: &CopyPlan,
    session: &mut Session,
    stop: &(dyn Fn() -> bool + Sync),
    progress: &mut (dyn FnMut(&TableId, u64) + Send),
) -> StudioResult<Selection> {
    let relationships = plan.followed(schema);
    // Foreign keys that are not followed are held as well: at the end their
    // references are compared with the rows that were copied.
    let held: Vec<Relationship> = relationships
        .iter()
        .chain(&schema.relationships)
        .cloned()
        .collect();
    let mut tables = BTreeMap::new();
    for table in schema.tables.values() {
        if plan.row_mode(&table.id) != RowMode::None {
            tables.insert(table.id.clone(), empty_rows(table, &held));
        }
    }
    let mut selector = Selector {
        schema,
        plan,
        session,
        asked: vec![HashSet::new(); relationships.len()],
        missing: vec![HashSet::new(); relationships.len()],
        relationships,
        tables,
        stop,
        progress,
    };
    selector.start().await?;
    while selector.follow().await? {}
    selector.finish()
}

fn empty_rows(table: &Table, relationships: &[Relationship]) -> TableRows {
    let mut columns: Vec<String> = if table.key.is_empty() {
        table.copied_columns().map(|c| c.name.clone()).collect()
    } else {
        table.key.clone()
    };
    for relationship in relationships {
        let mut needed: Vec<&String> = Vec::new();
        if relationship.child == table.id {
            needed.extend(&relationship.child_columns);
        }
        if relationship.parent == table.id {
            needed.extend(&relationship.parent_columns);
        }
        for column in needed {
            if !columns.contains(column) {
                columns.push(column.clone());
            }
        }
    }
    let key = if table.key.is_empty() {
        (0..columns.len()).collect()
    } else {
        (0..table.key.len()).collect()
    };
    TableRows {
        columns,
        key,
        rows: Vec::new(),
        index: HashMap::new(),
        parents_done: 0,
        children_due: Vec::new(),
    }
}

/// `a IN (…)`, or `(a = … AND b = …) OR …` for composite keys, which every
/// engine reads the same way.
pub(super) fn matches_any(
    engine: CopyEngine,
    table: &Table,
    columns: &[String],
    keys: &[Vec<&CellValue>],
) -> String {
    let compared = |name: &String, value: &CellValue| match table
        .columns
        .iter()
        .find(|column| column.name == *name)
    {
        Some(column) => engine.key_literal(column, value),
        None => engine.literal(value),
    };
    if let [only] = columns {
        let list: Vec<String> = keys.iter().map(|key| compared(only, key[0])).collect();
        return format!("{} IN ({})", engine.quote(only), list.join(", "));
    }
    let rows: Vec<String> = keys
        .iter()
        .map(|key| {
            let terms: Vec<String> = columns
                .iter()
                .zip(key)
                .map(|(name, value)| format!("{} = {}", engine.quote(name), compared(name, value)))
                .collect();
            format!("({})", terms.join(" AND "))
        })
        .collect();
    rows.join(" OR ")
}

pub(super) fn batch_size(columns: usize) -> usize {
    if columns == 1 {
        SINGLE_BATCH
    } else {
        COMPOSITE_BATCH
    }
}

/// A stable pseudo-random share of a table: the same rows every time.
fn percent_condition(engine: CopyEngine, table: &Table, percent: f64) -> Option<String> {
    let threshold = (percent * 100.0).round().clamp(1.0, 10_000.0) as u32;
    let columns: Vec<String> = table.key.iter().map(|name| engine.quote(name)).collect();
    if columns.is_empty() {
        return None;
    }
    Some(match engine {
        CopyEngine::Postgres => format!(
            "('x' || substr(md5(concat_ws('/', {})), 1, 7))::bit(28)::int % 10000 < {threshold}",
            columns.join(", ")
        ),
        CopyEngine::MySql => format!(
            "CONV(LEFT(MD5(CONCAT_WS('/', {})), 7), 16, 10) % 10000 < {threshold}",
            columns.join(", ")
        ),
        CopyEngine::SqlServer => {
            let text: Vec<String> = columns
                .iter()
                .map(|column| format!("CONVERT(nvarchar(400), {column})"))
                .collect();
            format!(
                "CONVERT(bigint, CONVERT(binary(4), HASHBYTES('SHA2_256', {}))) % 10000 < {threshold}",
                text.join(" + N'/' + ")
            )
        }
        CopyEngine::Sqlite => return None,
    })
}

/// The same idea computed here, for engines without a hash function and
/// tables without a key.
fn in_share(row: &[CellValue], percent: f64) -> bool {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    for value in row {
        hash.update(super::mask::plain_text(value));
        hash.update([0]);
    }
    let digest = hash.finalize();
    let number = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) % 10_000;
    f64::from(number) < (percent * 100.0).round().max(1.0)
}

impl Selector<'_> {
    fn check_stop(&self) -> StudioResult<()> {
        if (self.stop)() {
            Err(StudioError::QueryCancelled)
        } else {
            Ok(())
        }
    }

    /// Relationships with a condition on this table, in the order of
    /// [`Row::applies`].
    fn conditional(&self, table: &TableId) -> Vec<usize> {
        (0..self.relationships.len())
            .filter(|at| {
                self.relationships[*at].child == *table
                    && self.relationships[*at].condition.is_some()
            })
            .collect()
    }

    async fn start(&mut self) -> StudioResult<()> {
        let engine = self.schema.engine;
        for table in self.schema.tables.values() {
            let Some(planned) = self.plan.table(&table.id) else {
                continue;
            };
            if !matches!(planned.rows, RowMode::Start | RowMode::All) {
                continue;
            }
            self.check_stop()?;
            let mut conditions: Vec<String> = planned
                .condition
                .iter()
                .map(|condition| format!("({condition})"))
                .collect();
            let mut share_here = None;
            if let Some(percent) = planned.percent.filter(|percent| *percent < 100.0) {
                match percent_condition(engine, table, percent) {
                    Some(condition) => conditions.push(condition),
                    None => share_here = Some(percent),
                }
            }
            // An order makes the limit mean something, and makes it repeat.
            let order = planned.order.clone().or_else(|| {
                (planned.limit.is_some() && !table.key.is_empty()).then(|| {
                    let keys: Vec<String> =
                        table.key.iter().map(|name| engine.quote(name)).collect();
                    keys.join(", ")
                })
            });
            // One past the cap is enough to know it was passed.
            let ask = match (planned.limit, share_here) {
                (Some(limit), None) => limit,
                _ => self.plan.max_rows.saturating_add(1),
            };
            let ask = if share_here.is_some() {
                None
            } else {
                Some(ask)
            };
            let mut rows = self
                .read(table, &conditions, order.as_deref(), ask, planned.written())
                .await?;
            if let Some(percent) = share_here {
                let width = self.tables[&table.id].key.len();
                rows.retain(|row| in_share(&row[..width.min(row.len())], percent));
                if let Some(limit) = planned.limit {
                    rows.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
                }
            }
            self.add(&table.id, rows, true)?;
        }
        Ok(())
    }

    /// Reads the held columns of matching rows, followed by one 0/1 per
    /// conditional relationship. `written` is what the plan itself asks for,
    /// named when the read fails, together with those relationships.
    async fn read(
        &mut self,
        table: &Table,
        conditions: &[String],
        order: Option<&str>,
        limit: Option<u64>,
        written: Option<String>,
    ) -> StudioResult<Vec<Vec<CellValue>>> {
        let engine = self.schema.engine;
        let unknown = Column::new("", "", super::schema::TypeClass::Other);
        let mut list: Vec<String> = self.tables[&table.id]
            .columns
            .iter()
            .map(|name| engine.read_expression(table.column(name).unwrap_or(&unknown)))
            .collect();
        let mut written: Vec<String> = written.into_iter().collect();
        for at in self.conditional(&table.id) {
            written.extend(self.relationships[at].condition.clone());
            let condition = self.relationships[at]
                .condition
                .as_deref()
                .unwrap_or("1 = 1");
            list.push(format!("CASE WHEN ({condition}) THEN 1 ELSE 0 END"));
        }
        let top = match (engine, limit) {
            (CopyEngine::SqlServer, Some(limit)) => format!("TOP ({limit}) "),
            _ => String::new(),
        };
        let mut sql = format!(
            "SELECT {top}{} FROM {}",
            list.join(", "),
            engine.table(&table.id)
        );
        if !conditions.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&conditions.join(" AND "));
        }
        if let Some(order) = order {
            sql.push_str(" ORDER BY ");
            sql.push_str(order);
        }
        if let (true, Some(limit)) = (engine != CopyEngine::SqlServer, limit) {
            sql.push_str(&format!(" LIMIT {limit}"));
        }
        self.session.query(&sql).await.map_err(|error| {
            let written = (!written.is_empty()).then(|| shortened(&written.join(" AND ")));
            table_failure(&table.id, written.as_deref(), &error)
        })
    }

    fn add(&mut self, id: &TableId, rows: Vec<Vec<CellValue>>, wanted: bool) -> StudioResult<()> {
        let keyless = self.schema.tables[id].key.is_empty();
        let held = self.tables.get_mut(id).expect("selected table");
        let width = held.columns.len();
        // Equal rows of a table without a key are told apart by counting:
        // each read returns all copies of a row or none, so the largest count
        // seen in one read is the right number.
        let mut seen: HashMap<Vec<Part>, usize> = HashMap::new();
        for mut row in rows {
            let applies = row
                .split_off(width.min(row.len()))
                .iter()
                .map(|flag| number(Some(flag)) == Some(1))
                .collect();
            let key: Vec<Part> = held.key.iter().map(|at| Part::from(&row[*at])).collect();
            let nth = seen.entry(key.clone()).or_insert(0);
            let places = held.index.entry(key).or_default();
            let known = places.get(*nth).copied();
            if keyless {
                *nth += 1;
            }
            match known {
                Some(at) => {
                    if wanted && !held.rows[at].wanted {
                        held.rows[at].wanted = true;
                        held.children_due.push(at);
                    }
                }
                None => {
                    let at = held.rows.len();
                    places.push(at);
                    held.rows.push(Row {
                        values: row,
                        wanted,
                        applies,
                    });
                    if wanted {
                        held.children_due.push(at);
                    }
                }
            }
        }
        let count = held.rows.len() as u64;
        (self.progress)(id, count);
        let total: u64 = self.tables.values().map(|rows| rows.len() as u64).sum();
        if total > self.plan.max_rows {
            return Err(failure(
                "errors.too_many_rows",
                &[
                    ("limit", &self.plan.max_rows.to_string()),
                    ("table_name", &id.to_string()),
                ],
            ));
        }
        Ok(())
    }

    /// One pass over everything new. Returns whether there may be more.
    async fn follow(&mut self) -> StudioResult<bool> {
        let mut moved = false;
        let fresh: Vec<(TableId, usize, Vec<usize>)> = self
            .tables
            .iter_mut()
            .filter(|(_, rows)| {
                rows.parents_done < rows.rows.len() || !rows.children_due.is_empty()
            })
            .map(|(id, rows)| {
                let from = std::mem::replace(&mut rows.parents_done, rows.rows.len());
                (id.clone(), from, std::mem::take(&mut rows.children_due))
            })
            .collect();
        for (id, from, due) in fresh {
            moved = true;
            let upto = self.tables[&id].parents_done;
            for at in 0..self.relationships.len() {
                if self.relationships[at].child == id {
                    self.read_parents(at, from..upto).await?;
                }
            }
            if !self.plan.follow_children {
                continue;
            }
            for at in 0..self.relationships.len() {
                if self.relationships[at].parent == id {
                    self.read_children(at, &due).await?;
                }
            }
        }
        Ok(moved)
    }

    async fn read_parents(&mut self, at: usize, rows: std::ops::Range<usize>) -> StudioResult<()> {
        let relationship = self.relationships[at].clone();
        let slot = self
            .conditional(&relationship.child)
            .iter()
            .position(|other| *other == at);
        let held = &self.tables[&relationship.child];
        let positions: Vec<usize> = relationship
            .child_columns
            .iter()
            .filter_map(|name| held.position(name))
            .collect();
        let mut wanted: Vec<Vec<CellValue>> = Vec::new();
        for row in &held.rows[rows] {
            if slot.is_some_and(|slot| !row.applies.get(slot).copied().unwrap_or(false)) {
                continue;
            }
            let reference: Vec<CellValue> =
                positions.iter().map(|p| row.values[*p].clone()).collect();
            if reference.iter().any(|v| matches!(v, CellValue::Null)) {
                continue;
            }
            if self.asked[at].insert(parts(&reference)) {
                wanted.push(reference);
            }
        }
        let parent = &self.schema.tables[&relationship.parent];
        for batch in wanted.chunks(batch_size(positions.len())) {
            self.check_stop()?;
            let keys: Vec<Vec<&CellValue>> = batch
                .iter()
                .map(|reference| reference.iter().collect())
                .collect();
            let condition = format!(
                "({})",
                matches_any(
                    self.schema.engine,
                    parent,
                    &relationship.parent_columns,
                    &keys
                )
            );
            let found = self.read(parent, &[condition], None, None, None).await?;
            // A reference is missing only when the server returned nothing
            // equal to it under its own rules, so compare without case.
            let held = &self.tables[&relationship.parent];
            let positions: Vec<usize> = relationship
                .parent_columns
                .iter()
                .filter_map(|name| held.position(name))
                .collect();
            let present: HashSet<Vec<Part>> = found
                .iter()
                .map(|row| loose(positions.iter().map(|p| &row[*p])))
                .collect();
            for reference in batch {
                if !present.contains(&loose(reference.iter())) {
                    self.missing[at].insert(parts(reference));
                }
            }
            self.add(&relationship.parent, found, false)?;
        }
        Ok(())
    }

    async fn read_children(&mut self, at: usize, due: &[usize]) -> StudioResult<()> {
        let relationship = self.relationships[at].clone();
        if self.plan.parents_only.contains(&relationship.key())
            || self.plan.row_mode(&relationship.child) != RowMode::Related
        {
            return Ok(());
        }
        let held = &self.tables[&relationship.parent];
        let positions: Vec<usize> = relationship
            .parent_columns
            .iter()
            .filter_map(|name| held.position(name))
            .collect();
        let mut seen = HashSet::new();
        let keys: Vec<Vec<CellValue>> = due
            .iter()
            .map(|row| {
                positions
                    .iter()
                    .map(|p| held.rows[*row].values[*p].clone())
                    .collect::<Vec<_>>()
            })
            .filter(|key| {
                !key.iter().any(|v| matches!(v, CellValue::Null)) && seen.insert(parts(key))
            })
            .collect();
        let child = &self.schema.tables[&relationship.child];
        let extra: Vec<String> = [
            relationship.condition.clone(),
            self.plan
                .table(&relationship.child)
                .and_then(|table| table.condition.clone()),
        ]
        .into_iter()
        .flatten()
        .map(|condition| format!("({condition})"))
        .collect();
        let written = self
            .plan
            .table(&relationship.child)
            .and_then(|table| table.condition.clone());
        for batch in keys.chunks(batch_size(positions.len())) {
            self.check_stop()?;
            let refs: Vec<Vec<&CellValue>> = batch.iter().map(|key| key.iter().collect()).collect();
            let mut conditions = vec![format!(
                "({})",
                matches_any(
                    self.schema.engine,
                    child,
                    &relationship.child_columns,
                    &refs
                )
            )];
            conditions.extend(extra.iter().cloned());
            let limit = self.plan.max_rows.saturating_add(1);
            let found = self
                .read(child, &conditions, None, Some(limit), written.clone())
                .await?;
            self.add(&relationship.child, found, true)?;
        }
        Ok(())
    }

    /// Works out which references have no parent in the copy, and what that
    /// means for each.
    fn finish(self) -> StudioResult<Selection> {
        let mut warnings = Vec::new();
        let mut cut: BTreeMap<TableId, Vec<Cut>> = BTreeMap::new();
        let followed: BTreeSet<String> = self.relationships.iter().map(Relationship::key).collect();
        for (at, relationship) in self.relationships.iter().enumerate() {
            let missing = &self.missing[at];
            if missing.is_empty() {
                continue;
            }
            let name = relationship.key();
            let count = missing.len().to_string();
            let args = [("relationship_name", name.as_str()), ("count", &count)];
            if !relationship.enforced {
                warnings.push(message("warnings.orphans_kept", &args));
                continue;
            }
            let columns: Vec<String> = nullable_columns(self.schema, relationship)
                .map(str::to_string)
                .collect();
            if columns.is_empty() {
                return Err(failure("errors.orphan_rows", &args));
            }
            let present = self.asked[at].difference(missing).cloned().collect();
            cut.entry(relationship.child.clone())
                .or_default()
                .push(Cut {
                    relationship: relationship.clone(),
                    columns,
                    present,
                });
        }
        // Foreign keys the plan leaves alone still have to hold in the copy.
        for relationship in &self.schema.relationships {
            if followed.contains(&relationship.key())
                || self.plan.row_mode(&relationship.child) == RowMode::None
            {
                continue;
            }
            let mut present = HashSet::new();
            if let Some(held) = self.tables.get(&relationship.parent) {
                present.extend(
                    held.references(&relationship.parent_columns)
                        .map(|values| parts(&values)),
                );
            }
            cut.entry(relationship.child.clone())
                .or_default()
                .push(Cut {
                    columns: nullable_columns(self.schema, relationship)
                        .map(str::to_string)
                        .collect(),
                    relationship: relationship.clone(),
                    present,
                });
        }
        Ok(Selection {
            tables: self.tables,
            warnings,
            cut,
        })
    }
}

/// Equality that is no stricter than any engine's collation.
fn loose<'v>(values: impl Iterator<Item = &'v CellValue>) -> Vec<Part> {
    values
        .map(|value| match value {
            CellValue::String(text) => Part::Text(text.trim_end().to_lowercase()),
            other => Part::from(other),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::schema::TypeClass;
    use super::*;

    #[test]
    fn composite_keys_are_spelled_out() {
        let table = Table {
            id: TableId::new("dbo", "Lines"),
            columns: vec![
                Column::new("Tenant", "int", TypeClass::Integer),
                Column::new("Code", "varchar", TypeClass::Text),
            ],
            key: vec!["Tenant".into(), "Code".into()],
            ..Table::default()
        };
        let one = CellValue::I64(1);
        let code = CellValue::String("o'k".into());
        assert_eq!(
            matches_any(
                CopyEngine::SqlServer,
                &table,
                &table.key,
                &[vec![&one, &code]]
            ),
            "([Tenant] = 1 AND [Code] = 'o''k')"
        );
        assert_eq!(
            matches_any(
                CopyEngine::Postgres,
                &table,
                &["Tenant".to_string()],
                &[vec![&one], vec![&one]]
            ),
            "\"Tenant\" IN (1, 1)"
        );
    }

    #[test]
    fn a_share_is_stable_and_about_right() {
        let kept = (0..10_000)
            .filter(|n| in_share(&[CellValue::I64(*n)], 5.0))
            .count();
        assert!((400..600).contains(&kept), "{kept}");
        assert!(in_share(&[CellValue::I64(7)], 100.0));
    }
}
