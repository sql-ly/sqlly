//! Paging state for the Data grid: one bounded window of rows at a time,
//! with the ordering key, filter and lazily loaded vector columns that decide
//! what the next request reads. Pure state, no GPUI.

use sqlly_core::{CellValue, ResultColumn};
use sqlly_lance::{DataType, SchemaMetadata};

use super::super::backend::{PageOrder, PageRequest, RowKey, RowKeyValue, TableRows};

/// Page sizes the Data grid offers; the first is the default.
pub(crate) const PAGE_SIZES: [usize; 3] = [100, 500, 1_000];

/// A vector column the page leaves out until a row's vectors are requested.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LazyVectorColumn {
    pub name: String,
    pub dimensions: usize,
    /// Short element label such as `f32`.
    pub element: String,
    pub column: ResultColumn,
}

/// Whether paging through this result returns the same rows each time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PageStability {
    /// Ordered by an explicit key the user (or the ID role) chose.
    Ordered { column: String, descending: bool },
    /// No ordering key: the engine's scan order, which a write can change.
    Unstable,
}

/// Why one row's vectors cannot be re-read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum VectorReadRefusal {
    /// No lazy vector columns, or the row is not on this page.
    NotAvailable,
    /// The row has no usable ID value and the page is in the engine's scan
    /// order, so its offset may now point at a different row.
    UnstableOrder,
}

/// How an ID column's values are spelled as a lookup literal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyKind {
    Signed,
    Unsigned,
    Text,
}

/// What the rows on screen are a window of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PageScope {
    /// Every row of the table at the shown version.
    WholeTable,
    /// Only rows matching the filter; the matching total is not counted.
    Filtered,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DataPageState {
    pub page_size: usize,
    pub page_index: usize,
    pub filter: Option<String>,
    pub order: Option<PageOrder>,
    /// The order came from the ID role rather than the user, so a changed
    /// ID role replaces it.
    pub order_is_default: bool,
    /// Set by the last accepted page: the backend returned one row more than
    /// the page holds.
    pub has_next: bool,
    /// Every top-level column in schema order, eager and lazy.
    pub columns: Vec<ResultColumn>,
    pub lazy: Vec<LazyVectorColumn>,
    /// Columns whose values may be ordered (scalar types only).
    pub sortable: Vec<String>,
    /// The ID role column when its values can be looked up exactly
    /// (integers or text), with how to spell them.
    id_key: Option<(String, KeyKind)>,
}

impl Default for DataPageState {
    fn default() -> Self {
        Self {
            page_size: PAGE_SIZES[0],
            page_index: 0,
            filter: None,
            order: None,
            order_is_default: true,
            has_next: false,
            columns: Vec::new(),
            lazy: Vec::new(),
            sortable: Vec::new(),
            id_key: None,
        }
    }
}

impl DataPageState {
    /// Learns the table's columns from its schema. Fixed-size numeric lists
    /// become lazy vector columns; the default ordering key is `id_column`
    /// when it is sortable. Keeps the current filter and resets to page one.
    pub fn configure(&mut self, schema: &SchemaMetadata, id_column: Option<&str>) {
        self.columns.clear();
        self.lazy.clear();
        self.sortable.clear();
        self.id_key = id_column.and_then(|column| {
            let field = schema.arrow_schema.field_with_name(column).ok()?;
            key_kind(field.data_type()).map(|kind| (column.to_string(), kind))
        });
        for field in schema.arrow_schema.fields() {
            let column = sqlly_engines::lance::arrow::result_column(field);
            if let DataType::FixedSizeList(element, dimensions) = field.data_type()
                && let Some(label) = element_label(element.data_type())
                && *dimensions > 0
            {
                self.lazy.push(LazyVectorColumn {
                    name: field.name().clone(),
                    dimensions: *dimensions as usize,
                    element: label.to_string(),
                    column: column.clone(),
                });
            } else if is_sortable(field.data_type()) {
                self.sortable.push(field.name().clone());
            }
            self.columns.push(column);
        }
        let keep_order = !self.order_is_default
            && self
                .order
                .as_ref()
                .is_some_and(|order| self.sortable.contains(&order.column));
        if !keep_order {
            self.order_is_default = true;
            self.order = id_column
                .filter(|column| self.sortable.iter().any(|name| name == column))
                .map(|column| PageOrder {
                    column: column.to_string(),
                    descending: false,
                });
        }
        self.page_index = 0;
        self.has_next = false;
    }

    pub fn offset(&self) -> usize {
        self.page_index * self.page_size
    }

    /// The request for the current page: eager columns only, one extra row
    /// to learn whether a next page exists.
    pub fn request(&self, table: &str, version: Option<u64>) -> PageRequest {
        PageRequest {
            table: table.to_string(),
            version,
            projection: self.eager_projection(),
            filter: self.filter.clone(),
            order_by: self.order.clone(),
            key: None,
            offset: self.offset(),
            limit: self.page_size + 1,
        }
    }

    /// The request for one shown row's vectors, read at the version the page
    /// came from. The row is found again by its ID-role value when it has
    /// one (two rows are asked for so a duplicate ID is reported, not
    /// guessed). Without an ID, the row's offset is trusted only under an
    /// explicit order; in the engine's scan order the offset could now point
    /// at a different row, so the read is refused.
    pub fn vector_request(
        &self,
        table: &str,
        rows: &TableRows,
        row_in_page: usize,
    ) -> Result<PageRequest, VectorReadRefusal> {
        if self.lazy.is_empty() || row_in_page >= self.page_size || row_in_page >= rows.rows.len() {
            return Err(VectorReadRefusal::NotAvailable);
        }
        let projection: Vec<String> = self.lazy.iter().map(|column| column.name.clone()).collect();
        let version = Some(rows.resolved_version);
        if let Some(key) = self.row_key(rows, row_in_page) {
            return Ok(PageRequest {
                table: table.to_string(),
                version,
                projection,
                filter: None,
                order_by: None,
                key: Some(key),
                offset: 0,
                limit: 2,
            });
        }
        if self.stability() == PageStability::Unstable {
            return Err(VectorReadRefusal::UnstableOrder);
        }
        Ok(PageRequest {
            table: table.to_string(),
            version,
            projection,
            filter: self.filter.clone(),
            order_by: self.order.clone(),
            key: None,
            offset: self.offset() + row_in_page,
            limit: 1,
        })
    }

    /// A typed ID as a lookup key for the ID role column: `None` when the
    /// table has no exactly searchable ID column, `Some(Err(column))` when
    /// `text` is not a value that column holds.
    pub fn typed_key(&self, text: &str) -> Option<Result<RowKey, String>> {
        let (column, kind) = self.id_key.as_ref()?;
        let text = text.trim();
        let value = match kind {
            KeyKind::Signed => text.parse().ok().map(RowKeyValue::Signed),
            KeyKind::Unsigned => text.parse().ok().map(RowKeyValue::Unsigned),
            KeyKind::Text => (!text.is_empty()).then(|| RowKeyValue::Text(text.to_string())),
        };
        Some(
            value
                .map(|value| RowKey {
                    column: column.clone(),
                    value,
                })
                .ok_or_else(|| column.clone()),
        )
    }

    /// The ID-role value of one shown row as a lookup key, if it has one.
    pub fn row_key(&self, rows: &TableRows, row_in_page: usize) -> Option<RowKey> {
        let (column, kind) = self.id_key.as_ref()?;
        let index = rows.columns.iter().position(|got| &got.name == column)?;
        let value = match (kind, rows.rows.get(row_in_page)?.get(index)?) {
            (KeyKind::Signed, CellValue::I64(value)) => RowKeyValue::Signed(*value),
            (KeyKind::Unsigned, CellValue::I64(value)) => {
                RowKeyValue::Unsigned(u64::try_from(*value).ok()?)
            }
            // Unsigned values past i64 arrive as their decimal text.
            (KeyKind::Unsigned, CellValue::String(text)) => {
                RowKeyValue::Unsigned(text.parse().ok()?)
            }
            (KeyKind::Text, CellValue::String(text)) => RowKeyValue::Text(text.clone()),
            _ => return None,
        };
        Some(RowKey {
            column: column.clone(),
            value,
        })
    }

    fn eager_projection(&self) -> Vec<String> {
        if self.lazy.is_empty() {
            // No schema yet, or nothing to defer: read every column.
            return Vec::new();
        }
        self.columns
            .iter()
            .filter(|column| !self.lazy.iter().any(|lazy| lazy.name == column.name))
            .map(|column| column.name.clone())
            .collect()
    }

    /// Takes a fetched page: trims the look-ahead row, records whether a next
    /// page exists, and puts a placeholder in every lazy vector cell.
    pub fn accept(&mut self, mut rows: TableRows) -> TableRows {
        self.has_next = rows.rows.len() > self.page_size;
        rows.rows.truncate(self.page_size);
        if self.lazy.is_empty() {
            return rows;
        }
        let columns = self.columns.clone();
        let placeholders: Vec<Option<CellValue>> = columns
            .iter()
            .map(|column| {
                self.lazy
                    .iter()
                    .find(|lazy| lazy.name == column.name)
                    .map(|lazy| CellValue::String(vector_placeholder(lazy)))
            })
            .collect();
        let positions: Vec<Option<usize>> = columns
            .iter()
            .map(|column| rows.columns.iter().position(|got| got.name == column.name))
            .collect();
        rows.rows = rows
            .rows
            .into_iter()
            .map(|row| {
                columns
                    .iter()
                    .enumerate()
                    .map(
                        |(index, _)| match (&placeholders[index], positions[index]) {
                            (Some(placeholder), _) => placeholder.clone(),
                            (None, Some(position)) => {
                                row.get(position).cloned().unwrap_or(CellValue::Null)
                            }
                            (None, None) => CellValue::Null,
                        },
                    )
                    .collect()
            })
            .collect();
        rows.columns = columns;
        rows
    }

    /// Writes a row's loaded vectors (in lazy-column order) into `rows`.
    pub fn fill_vectors(&self, rows: &mut TableRows, row_in_page: usize, values: Vec<CellValue>) {
        let Some(row) = rows.rows.get_mut(row_in_page) else {
            return;
        };
        for (lazy, value) in self.lazy.iter().zip(values) {
            if let Some(index) = rows
                .columns
                .iter()
                .position(|column| column.name == lazy.name)
                && let Some(cell) = row.get_mut(index)
            {
                *cell = value;
            }
        }
    }

    pub fn next(&mut self) -> bool {
        if !self.has_next {
            return false;
        }
        self.page_index += 1;
        true
    }

    pub fn previous(&mut self) -> bool {
        if self.page_index == 0 {
            return false;
        }
        self.page_index -= 1;
        true
    }

    pub fn first(&mut self) -> bool {
        let moved = self.page_index != 0;
        self.page_index = 0;
        moved
    }

    /// Sets the filter (blank clears it). Returns whether it changed; any
    /// change goes back to page one.
    pub fn set_filter(&mut self, filter: &str) -> bool {
        let filter = Some(filter.trim().to_string()).filter(|filter| !filter.is_empty());
        if filter == self.filter {
            return false;
        }
        self.filter = filter;
        self.page_index = 0;
        true
    }

    /// Orders by `column` (None = engine order). Unknown or non-sortable
    /// columns are refused.
    pub fn set_order(&mut self, column: Option<&str>, descending: bool) -> bool {
        let order = match column {
            Some(column) if self.sortable.iter().any(|name| name == column) => Some(PageOrder {
                column: column.to_string(),
                descending,
            }),
            Some(_) => return false,
            None => None,
        };
        if order == self.order {
            return false;
        }
        self.order = order;
        self.order_is_default = false;
        self.page_index = 0;
        true
    }

    pub fn set_page_size(&mut self, size: usize) -> bool {
        if !PAGE_SIZES.contains(&size) || size == self.page_size {
            return false;
        }
        self.page_size = size;
        self.page_index = 0;
        true
    }

    pub fn stability(&self) -> PageStability {
        match &self.order {
            Some(order) => PageStability::Ordered {
                column: order.column.clone(),
                descending: order.descending,
            },
            None => PageStability::Unstable,
        }
    }

    pub fn scope(&self) -> PageScope {
        if self.filter.is_some() {
            PageScope::Filtered
        } else {
            PageScope::WholeTable
        }
    }

    /// 1-based first and last row numbers of `shown` rows on this page, or
    /// `None` for an empty page.
    pub fn row_range(&self, shown: usize) -> Option<(usize, usize)> {
        (shown > 0).then(|| (self.offset() + 1, self.offset() + shown))
    }
}

/// `[768 × f32] — load`, the cell shown until a row's vectors are requested.
pub(crate) fn vector_placeholder(column: &LazyVectorColumn) -> String {
    crate::localization::format(
        "lance.data.vector_placeholder",
        &[
            ("dimensions", &column.dimensions.to_string()),
            ("element_type", &column.element),
        ],
    )
}

fn element_label(data_type: &DataType) -> Option<&'static str> {
    Some(match data_type {
        DataType::Float16 => "f16",
        DataType::Float32 => "f32",
        DataType::Float64 => "f64",
        DataType::Int8 => "i8",
        DataType::UInt8 => "u8",
        DataType::Int16 => "i16",
        DataType::Int32 => "i32",
        DataType::Int64 => "i64",
        _ => return None,
    })
}

fn key_kind(data_type: &DataType) -> Option<KeyKind> {
    Some(match data_type {
        DataType::Int8 | DataType::Int16 | DataType::Int32 | DataType::Int64 => KeyKind::Signed,
        DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
            KeyKind::Unsigned
        }
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => KeyKind::Text,
        _ => return None,
    })
}

pub(crate) fn is_sortable(data_type: &DataType) -> bool {
    matches!(
        data_type,
        DataType::Boolean
            | DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64
            | DataType::Float16
            | DataType::Float32
            | DataType::Float64
            | DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Date32
            | DataType::Date64
            | DataType::Timestamp(_, _)
            | DataType::Decimal128(_, _)
            | DataType::Decimal256(_, _)
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use sqlly_lance::{Field, Schema};

    use super::*;

    fn schema() -> SchemaMetadata {
        SchemaMetadata {
            table: "chunks".into(),
            resolved_version: 4,
            arrow_schema: Arc::new(Schema::new(vec![
                Field::new("id", DataType::Int64, false),
                Field::new(
                    "embedding",
                    DataType::FixedSizeList(
                        Arc::new(Field::new("item", DataType::Float32, true)),
                        768,
                    ),
                    true,
                ),
                Field::new("text", DataType::Utf8, true),
                Field::new(
                    "tags",
                    DataType::List(Arc::new(Field::new("item", DataType::Utf8, true))),
                    true,
                ),
            ])),
            vector_candidates: Vec::new(),
        }
    }

    fn configured(id: Option<&str>) -> DataPageState {
        let mut state = DataPageState::default();
        state.configure(&schema(), id);
        state
    }

    fn page(rows: usize) -> TableRows {
        TableRows {
            columns: ["id", "text", "tags"]
                .iter()
                .map(|name| ResultColumn {
                    name: name.to_string(),
                    data_type: "Utf8".into(),
                    nullable: true,
                })
                .collect(),
            rows: (0..rows)
                .map(|row| {
                    vec![
                        CellValue::I64(row as i64),
                        CellValue::String(format!("row {row}")),
                        CellValue::Null,
                    ]
                })
                .collect(),
            resolved_version: 4,
        }
    }

    #[test]
    fn a_typed_id_becomes_a_lookup_key_of_the_id_columns_kind() {
        let state = configured(Some("id"));
        assert_eq!(
            state.typed_key(" 42 "),
            Some(Ok(RowKey {
                column: "id".into(),
                value: RowKeyValue::Signed(42),
            }))
        );
        assert_eq!(state.typed_key("chunk-1"), Some(Err("id".to_string())));
        let text = configured(Some("text"));
        assert_eq!(
            text.typed_key("chunk-1"),
            Some(Ok(RowKey {
                column: "text".into(),
                value: RowKeyValue::Text("chunk-1".into()),
            }))
        );
        assert_eq!(text.typed_key("  "), Some(Err("text".to_string())));
        assert_eq!(configured(None).typed_key("1"), None);
    }

    #[test]
    fn vectors_are_deferred_and_the_id_role_orders_pages_by_default() {
        let state = configured(Some("id"));
        assert_eq!(state.lazy.len(), 1);
        assert_eq!(state.lazy[0].name, "embedding");
        assert_eq!(state.lazy[0].dimensions, 768);
        assert_eq!(state.lazy[0].element, "f32");
        assert_eq!(state.sortable, ["id", "text"]);
        let request = state.request("chunks", Some(4));
        assert_eq!(request.projection, ["id", "text", "tags"]);
        assert_eq!(request.limit, PAGE_SIZES[0] + 1);
        assert_eq!(request.offset, 0);
        assert_eq!(request.version, Some(4));
        assert_eq!(
            state.stability(),
            PageStability::Ordered {
                column: "id".into(),
                descending: false
            }
        );
        assert_eq!(configured(None).stability(), PageStability::Unstable);
        assert_eq!(configured(Some("embedding")).order, None);
    }

    #[test]
    fn accept_trims_the_look_ahead_row_and_places_vector_placeholders() {
        let mut state = configured(Some("id"));
        let shown = state.accept(page(PAGE_SIZES[0] + 1));
        assert!(state.has_next);
        assert_eq!(shown.rows.len(), PAGE_SIZES[0]);
        let names: Vec<_> = shown.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["id", "embedding", "text", "tags"]);
        assert_eq!(
            shown.rows[0][1],
            CellValue::String(vector_placeholder(&state.lazy[0]))
        );
        assert_eq!(shown.rows[0][2], CellValue::String("row 0".into()));
        assert!(vector_placeholder(&state.lazy[0]).contains("768"));

        let last = state.accept(page(3));
        assert!(!state.has_next);
        assert_eq!(last.rows.len(), 3);
    }

    #[test]
    fn paging_moves_by_whole_pages_and_stops_at_both_ends() {
        let mut state = configured(Some("id"));
        assert!(!state.previous());
        assert!(!state.next(), "no next page before one was seen");
        state.accept(page(PAGE_SIZES[0] + 1));
        assert!(state.next());
        assert_eq!(state.offset(), PAGE_SIZES[0]);
        assert_eq!(
            state.row_range(10),
            Some((PAGE_SIZES[0] + 1, PAGE_SIZES[0] + 10))
        );
        assert_eq!(state.row_range(0), None);
        assert!(state.previous());
        assert_eq!(state.offset(), 0);
        state.page_index = 3;
        assert!(state.first());
        assert!(!state.first());
    }

    #[test]
    fn filter_order_and_size_changes_return_to_page_one() {
        let mut state = configured(None);
        state.page_index = 2;
        assert!(state.set_filter("  id > 3 "));
        assert_eq!(state.filter.as_deref(), Some("id > 3"));
        assert_eq!(state.page_index, 0);
        assert_eq!(state.scope(), PageScope::Filtered);
        assert!(!state.set_filter("id > 3"));
        state.page_index = 2;
        assert!(state.set_order(Some("text"), true));
        assert_eq!(state.page_index, 0);
        assert!(
            !state.set_order(Some("embedding"), false),
            "vectors do not sort"
        );
        assert!(!state.set_order(Some("missing"), false));
        state.page_index = 1;
        assert!(state.set_page_size(500));
        assert_eq!(state.page_index, 0);
        assert!(!state.set_page_size(7));
        assert!(state.set_filter(""));
        assert_eq!(state.scope(), PageScope::WholeTable);
        assert!(state.set_order(None, false));
        assert_eq!(state.stability(), PageStability::Unstable);
    }

    #[test]
    fn reconfiguring_keeps_a_valid_user_order_and_filter() {
        let mut state = configured(Some("id"));
        state.set_order(Some("text"), true);
        state.set_filter("text IS NOT NULL");
        state.page_index = 4;
        state.configure(&schema(), Some("id"));
        assert_eq!(state.order.as_ref().unwrap().column, "text");
        assert_eq!(state.filter.as_deref(), Some("text IS NOT NULL"));
        assert_eq!(state.page_index, 0);

        // A default (ID role) order follows the role when it changes.
        let mut state = configured(Some("id"));
        state.configure(&schema(), Some("text"));
        assert_eq!(state.order.as_ref().unwrap().column, "text");
        assert!(state.order_is_default);
    }

    #[test]
    fn vector_rereads_find_the_row_by_its_id_at_the_pages_version() {
        let mut state = configured(Some("id"));
        state.set_filter("id > 1");
        state.accept(page(PAGE_SIZES[0] + 1));
        state.next();
        let rows = state.accept(page(10));
        let request = state.vector_request("chunks", &rows, 5).unwrap();
        assert_eq!(request.projection, ["embedding"]);
        assert_eq!(
            request.key,
            Some(RowKey {
                column: "id".into(),
                value: RowKeyValue::Signed(5),
            })
        );
        assert_eq!(request.offset, 0, "the physical offset is not trusted");
        assert_eq!(request.limit, 2, "a second row exposes a duplicate ID");
        assert_eq!(request.version, Some(4), "pinned to the page's version");
        assert_eq!(
            request.sql(),
            "SELECT \"embedding\" FROM lance_page WHERE (\"id\" = 5) LIMIT 2 OFFSET 0"
        );
        assert_eq!(
            state.vector_request("chunks", &rows, 10),
            Err(VectorReadRefusal::NotAvailable)
        );

        let mut filled = rows.clone();
        state.fill_vectors(&mut filled, 1, vec![CellValue::String("[1, 2]".into())]);
        assert_eq!(filled.rows[1][1], CellValue::String("[1, 2]".into()));
        assert_ne!(filled.rows[0][1], CellValue::String("[1, 2]".into()));
    }

    #[test]
    fn text_ids_are_quoted_and_unsigned_ids_survive_past_i64() {
        let mut state = configured(Some("text"));
        let mut rows = state.accept(page(2));
        rows.rows[0][2] = CellValue::String("it's".into());
        let key = state
            .vector_request("chunks", &rows, 0)
            .unwrap()
            .key
            .unwrap();
        assert_eq!(key.predicate(), "\"text\" = 'it''s'");

        let schema = SchemaMetadata {
            arrow_schema: Arc::new(Schema::new(vec![
                Field::new("id", DataType::UInt64, false),
                schema().arrow_schema.field(1).clone(),
            ])),
            ..schema()
        };
        let mut state = DataPageState::default();
        state.configure(&schema, Some("id"));
        let rows = TableRows {
            columns: vec![state.columns[0].clone()],
            rows: vec![vec![CellValue::String(u64::MAX.to_string())]],
            resolved_version: 4,
        };
        let rows = state.accept(rows);
        assert_eq!(
            state.row_key(&rows, 0).unwrap().value,
            RowKeyValue::Unsigned(u64::MAX)
        );
    }

    #[test]
    fn without_an_id_offsets_are_used_only_under_an_explicit_order() {
        // No ID role, engine order: the offset may now name another row.
        let state = configured(None);
        let rows = state.clone().accept(page(3));
        assert_eq!(
            state.vector_request("chunks", &rows, 1),
            Err(VectorReadRefusal::UnstableOrder)
        );

        // An explicit order keeps the offset meaningful at a pinned version.
        let mut ordered = configured(None);
        ordered.set_order(Some("text"), false);
        let rows = ordered.accept(page(3));
        let request = ordered.vector_request("chunks", &rows, 1).unwrap();
        assert_eq!(request.key, None);
        assert_eq!(request.offset, 1);
        assert_eq!(request.limit, 1);
        assert_eq!(request.version, Some(4));
        assert_eq!(request.order_by, ordered.order);

        // A float column cannot be an exact key; a NULL ID is no key either.
        let mut nullable = configured(Some("id"));
        let mut rows = nullable.accept(page(2));
        rows.rows[0][0] = CellValue::Null;
        nullable.set_order(None, false);
        assert_eq!(
            nullable.vector_request("chunks", &rows, 0),
            Err(VectorReadRefusal::UnstableOrder)
        );
        assert!(
            nullable
                .vector_request("chunks", &rows, 1)
                .unwrap()
                .key
                .is_some()
        );
    }

    #[test]
    fn page_sql_quotes_identifiers_and_reads_the_scoped_relation() {
        let mut state = configured(Some("id"));
        state.set_filter("text LIKE 'a%'");
        let sql = state.request("My Table", None).sql();
        assert_eq!(
            sql,
            "SELECT \"id\", \"text\", \"tags\" FROM lance_page WHERE (text LIKE 'a%') \
             ORDER BY \"id\" ASC LIMIT 101 OFFSET 0"
        );
        assert_eq!(crate::lance::model::quote_identifier("a\"b"), "\"a\"\"b\"");
        let plain = configured(None).request("t", None);
        assert!(!plain.uses_sql());
    }
}
