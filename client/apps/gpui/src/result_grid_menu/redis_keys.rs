//! Redis Keys actions on a key listing in the results grid: delete the
//! selected keys, set their TTL, or remove their expiry.
//!
//! Which results qualify: a Redis-family result whose columns hold both a
//! `key` and a `type` column — the shape of `SQLLY.KEYS`, `SQLLY.KEYINFO`
//! and `SQLLY.TOPKEYS`, whose `key` cells are real key names, byte-exact.
//! A bare `key` column is not enough: `INFO` answers `section`/`key`/`value`,
//! where `key` names a server field, and offering to delete "used_memory"
//! would be a trap.
//!
//! The menu only collects the selected key names; the writes run through
//! the Redis key dialog's selected-keys mode, which shows the keys first,
//! asks for the typed count before a delete, and refuses to write on a
//! read-only or locked production connection — the same gates the
//! explorer's bulk actions use.

use sqlly_core::{CellValue, ResultColumn};
use sqlly_datatable::{ContextMenuItem, ContextMenuRequest, GridState, Selection};

use super::ResultGridMenuProvider;

/// View Key…: opens the first selected key in the key view.
pub(crate) const VIEW: &str = "redis_view_selected_key";
/// Delete Selected Keys….
pub(crate) const DELETE: &str = "redis_delete_selected_keys";
/// Set TTL on Selected Keys….
pub(crate) const SET_TTL: &str = "redis_set_ttl_selected_keys";
/// Remove Expiry from Selected Keys….
pub(crate) const PERSIST: &str = "redis_persist_selected_keys";
/// Analyze Memory Under This Prefix: the memory analyzer scoped to the
/// first selected key's namespace.
pub(crate) const ANALYZE_PREFIX: &str = "redis_analyze_selected_key_prefix";
/// Copy as UNLINK Command: the selected keys as a delete script to review.
pub(crate) const COPY_UNLINK: &str = "redis_copy_selected_keys_unlink";

/// The deepest namespace the key-table actions look through: far more
/// levels than any real key name has.
const PARENT_PREFIX_MAX_DEPTH: usize = 64;

/// What the user asked to do with the selected keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SelectedKeysAction {
    View,
    Delete,
    SetTtl,
    Persist,
    AnalyzePrefix,
    CopyUnlink,
}

impl SelectedKeysAction {
    pub(crate) fn from_action_id(id: &str) -> Option<Self> {
        match id {
            VIEW => Some(Self::View),
            DELETE => Some(Self::Delete),
            SET_TTL => Some(Self::SetTtl),
            PERSIST => Some(Self::Persist),
            ANALYZE_PREFIX => Some(Self::AnalyzePrefix),
            COPY_UNLINK => Some(Self::CopyUnlink),
            _ => None,
        }
    }
}

/// The index of the `key` column when `columns` are a Redis key listing
/// (see the module docs), `None` otherwise.
pub(crate) fn key_column(
    db: Option<sqlly_lang::sqlmodel::DatabaseType>,
    columns: &[ResultColumn],
) -> Option<usize> {
    if !db.is_some_and(|db| db.is_command_engine()) {
        return None;
    }
    let position = |name: &str| columns.iter().position(|c| c.name == name);
    position("type")?;
    position("key")
}

/// Whether a key listing came from a Redis Cluster: `SQLLY.KEYS` adds a
/// `masters` column on a cluster and never on a single server, so its
/// shape answers exactly. Other listings (`SQLLY.TOPKEYS`) cannot say.
pub(crate) fn listing_cluster(columns: &[ResultColumn]) -> Option<bool> {
    let has = |name: &str| columns.iter().any(|c| c.name == name);
    if has("masters") {
        Some(true)
    } else if has("cursor") && has("complete") {
        Some(false)
    } else {
        None
    }
}

/// The display rows a selection covers: whole rows, the rows of a cell
/// range or scattered cells, every row for a whole-column selection, and
/// the clicked row when there is no selection to speak of.
pub(crate) fn selected_rows(
    selection: &Selection,
    row_count: usize,
    clicked_row: Option<usize>,
) -> Vec<usize> {
    let mut rows: Vec<usize> = match selection {
        Selection::Row(r) => vec![*r],
        Selection::RowRange(a, b) | Selection::CellRange(a, _, b, _) => {
            (*a.min(b)..=*a.max(b)).collect()
        }
        Selection::Rows(rows) => rows.clone(),
        Selection::Cells(cells) => cells.iter().map(|(r, _)| *r).collect(),
        Selection::Column(_) | Selection::Columns(_) => (0..row_count).collect(),
        Selection::Cell(r, _) => vec![*r],
        Selection::None => clicked_row.into_iter().collect(),
    };
    rows.retain(|r| *r < row_count);
    rows.sort_unstable();
    rows.dedup();
    rows
}

/// The key names in `rows` at `key_col`, byte-exact (a binary key is a
/// `Bytes` cell), in row order without repeats; NULL and non-text cells
/// are skipped.
pub(crate) fn keys_in_rows(
    rows: &[Vec<CellValue>],
    key_col: usize,
    selected: &[usize],
) -> Vec<Vec<u8>> {
    let mut seen = std::collections::HashSet::new();
    selected
        .iter()
        .filter_map(|&r| match rows.get(r)?.get(key_col)? {
            CellValue::String(s) => Some(s.clone().into_bytes()),
            CellValue::Bytes(b) => Some(b.clone()),
            _ => None,
        })
        .filter(|key| seen.insert(key.clone()))
        .collect()
}

/// The glob for every key in `key`'s own namespace — everything up to and
/// including its last delimiter (`user:42:profile` → `user:42:*`), glob
/// characters in the name escaped. `None` for a key with no delimiter.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn key_parent_pattern(key: &[u8], delimiters: &[String]) -> Option<String> {
    let text = String::from_utf8_lossy(key);
    let prefix =
        sqlly_core::redis_keys::namespace_prefix(&text, delimiters, PARENT_PREFIX_MAX_DEPTH)?;
    Some(crate::schema_tree::redis::prefix_pattern(&prefix))
}

/// The selected keys as a script that deletes them, for review before it
/// runs anywhere. One `UNLINK` with every key on a single server; one per
/// key on a cluster, where a multi-key `UNLINK` across hash slots fails.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn unlink_script(keys: &[Vec<u8>], cluster: bool) -> String {
    if cluster {
        keys.iter()
            .map(|key| crate::redis_bulk::unlink_line(std::slice::from_ref(key)))
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        crate::redis_bulk::unlink_line(keys)
    }
}

/// What double-clicking a key table cell edits in place: the row's key and
/// its current TTL (seconds, `None` when it never expires) when the cell is
/// the TTL or expiry-time column of a Redis key listing; `None` for any
/// other cell, which keeps the ordinary double-click (copy the value).
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn ttl_edit_target(
    db: Option<sqlly_lang::sqlmodel::DatabaseType>,
    columns: &[ResultColumn],
    row: &[CellValue],
    column: usize,
) -> Option<(Vec<u8>, Option<i64>)> {
    let key_col = key_column(db, columns)?;
    let name = columns.get(column)?.name.as_str();
    if name != "ttl_seconds" && name != "expires_at" {
        return None;
    }
    let key = match row.get(key_col)? {
        CellValue::String(s) => s.clone().into_bytes(),
        CellValue::Bytes(b) => b.clone(),
        _ => return None,
    };
    let ttl = columns
        .iter()
        .position(|c| c.name == "ttl_seconds")
        .and_then(|at| match row.get(at) {
            Some(CellValue::I64(n)) if *n >= 0 => Some(*n),
            _ => None,
        });
    Some((key, ttl))
}

/// The `ttl_seconds` and `expires_at` cells for a key whose expiry was just
/// set to `ttl` seconds (`None` = removed), in the key listing's own forms.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn ttl_cells(
    ttl: Option<i64>,
    now: chrono::DateTime<chrono::Utc>,
) -> (CellValue, CellValue) {
    match ttl {
        Some(seconds) => (
            CellValue::I64(seconds),
            chrono::Duration::try_seconds(seconds)
                .map(|d| CellValue::String((now + d).format("%Y-%m-%dT%H:%M:%SZ").to_string()))
                .unwrap_or(CellValue::Null),
        ),
        None => (CellValue::Null, CellValue::Null),
    }
}

/// Rewrite the TTL and expiry-time cells of the rows holding `keys` in a
/// Redis key listing after their expiry changed, so the table shows what
/// the server now has without a rescan. Returns how many rows changed.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn patch_ttl_rows(
    db: Option<sqlly_lang::sqlmodel::DatabaseType>,
    columns: &[ResultColumn],
    rows: &mut [Vec<CellValue>],
    keys: &[Vec<u8>],
    ttl: Option<i64>,
    now: chrono::DateTime<chrono::Utc>,
) -> usize {
    let Some(key_col) = key_column(db, columns) else {
        return 0;
    };
    let ttl_col = columns.iter().position(|c| c.name == "ttl_seconds");
    let expires_col = columns.iter().position(|c| c.name == "expires_at");
    if ttl_col.is_none() && expires_col.is_none() {
        return 0;
    }
    let wanted: std::collections::HashSet<&[u8]> = keys.iter().map(Vec::as_slice).collect();
    let (ttl_cell, expires_cell) = ttl_cells(ttl, now);
    let mut changed = 0;
    for row in rows.iter_mut() {
        let hit = match row.get(key_col) {
            Some(CellValue::String(s)) => wanted.contains(s.as_bytes()),
            Some(CellValue::Bytes(b)) => wanted.contains(b.as_slice()),
            _ => false,
        };
        if !hit {
            continue;
        }
        if let Some(cell) = ttl_col.and_then(|at| row.get_mut(at)) {
            *cell = ttl_cell.clone();
        }
        if let Some(cell) = expires_col.and_then(|at| row.get_mut(at)) {
            *cell = expires_cell.clone();
        }
        changed += 1;
    }
    changed
}

/// The Redis Keys submenu (after a divider, for the grid's Tools menu), or
/// nothing when the result is not a key listing.
pub(crate) fn menu_items(
    db: Option<sqlly_lang::sqlmodel::DatabaseType>,
    columns: &[ResultColumn],
) -> Vec<ContextMenuItem> {
    if key_column(db, columns).is_none() {
        return Vec::new();
    }
    let act = ContextMenuItem::action;
    vec![
        ContextMenuItem::separator(),
        ContextMenuItem::submenu(
            crate::localization::text("results.grid_menu.redis_keys.submenu"),
            vec![
                act(
                    VIEW,
                    crate::localization::text("results.grid_menu.redis_keys.view"),
                ),
                act(
                    ANALYZE_PREFIX,
                    crate::localization::text("results.grid_menu.redis_keys.analyze_prefix"),
                ),
                act(
                    COPY_UNLINK,
                    crate::localization::text("results.grid_menu.redis_keys.copy_unlink"),
                ),
                ContextMenuItem::separator(),
                act(
                    SET_TTL,
                    crate::localization::text("results.grid_menu.redis_keys.set_ttl"),
                ),
                act(
                    PERSIST,
                    crate::localization::text("results.grid_menu.redis_keys.persist"),
                ),
                ContextMenuItem::separator(),
                act(
                    DELETE,
                    crate::localization::text("results.grid_menu.redis_keys.delete"),
                ),
            ],
        ),
    ]
}

impl ResultGridMenuProvider {
    /// Collect the selected key names and hand them to the key dialog.
    /// A windowed result reads its rows first, like the export actions.
    pub(super) fn redis_selected_keys_action(
        &self,
        action_id: &str,
        request: &ContextMenuRequest,
        state: &GridState,
        cx: &mut gpui::App,
    ) {
        let Some(action) = SelectedKeysAction::from_action_id(action_id) else {
            return;
        };
        if self.defer_until_export_rows(action_id, request, cx) {
            return;
        }
        let Some(rv) = self.results.upgrade() else {
            return;
        };
        let Some((columns, rows, _)) =
            rv.read(cx)
                .resolve_visible_rows(self.slot_index, state, self.pivot, cx)
        else {
            return;
        };
        let Some(key_col) = key_column(self.source_db(cx), &columns) else {
            return;
        };
        let selection = self.result_selection(state, cx);
        let clicked = request.target.display_row_index();
        // A windowed (spilled) grid numbers its rows from the window, while
        // the rows read above start at the result's first row.
        let offset = state.window.map(|w| w.offset).unwrap_or(0);
        let selected: Vec<usize> =
            selected_rows(&selection, rows.len().saturating_sub(offset), clicked)
                .into_iter()
                .map(|r| {
                    crate::results::backing_row_for_grid_row(state.window.map(|w| w.offset), r)
                })
                .collect();
        let keys = keys_in_rows(&rows, key_col, &selected);
        let cluster = listing_cluster(&columns);
        let results = self.results.clone();
        #[cfg(not(target_arch = "wasm32"))]
        cx.defer(move |cx| {
            crate::app::AppView::update_active_app_view(cx, move |app, window, cx| {
                app.open_redis_selected_keys_dialog(&results, keys, cluster, action, window, cx);
            });
        });
        #[cfg(target_arch = "wasm32")]
        let _ = (keys, cluster, results, action);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_lang::sqlmodel::DatabaseType;

    fn cols(names: &[&str]) -> Vec<ResultColumn> {
        names
            .iter()
            .map(|n| ResultColumn {
                name: n.to_string(),
                data_type: "string".into(),
                nullable: true,
            })
            .collect()
    }

    #[test]
    fn only_redis_key_listings_offer_the_actions() {
        let keys = cols(&["key", "type", "ttl_seconds", "complete", "cursor"]);
        assert_eq!(key_column(Some(DatabaseType::Redis), &keys), Some(0));
        assert_eq!(key_column(Some(DatabaseType::Valkey), &keys), Some(0));
        let top = cols(&["rank", "key", "type", "ttl_seconds", "bytes"]);
        assert_eq!(key_column(Some(DatabaseType::Redis), &top), Some(1));
        // INFO's `key` names a server field, not a key.
        let info = cols(&["section", "key", "value"]);
        assert_eq!(key_column(Some(DatabaseType::Redis), &info), None);
        // A SQL result with key + type columns is not a Redis keyspace.
        assert_eq!(key_column(Some(DatabaseType::Postgres), &keys), None);
        assert_eq!(key_column(None, &keys), None);
        assert!(menu_items(Some(DatabaseType::Postgres), &keys).is_empty());
        assert_eq!(menu_items(Some(DatabaseType::Redis), &keys).len(), 2);
    }

    #[test]
    fn a_keys_namespace_becomes_an_escaped_prefix_glob() {
        let colon = vec![":".to_string()];
        assert_eq!(
            key_parent_pattern(b"user:42:profile", &colon).as_deref(),
            Some("user:42:*")
        );
        assert_eq!(
            key_parent_pattern(b"cache[eu]:x", &colon).as_deref(),
            Some("cache\\[eu\\]:*")
        );
        let both = vec![":".to_string(), "|".to_string()];
        assert_eq!(
            key_parent_pattern(b"a|b:c", &both).as_deref(),
            Some("a|b:*")
        );
        assert_eq!(key_parent_pattern(b"plain", &colon), None);
    }

    #[test]
    fn unlink_scripts_are_binary_safe_and_split_per_key_on_a_cluster() {
        let keys = vec![b"a".to_vec(), b"with space".to_vec(), vec![0xff]];
        assert_eq!(
            unlink_script(&keys, false),
            "UNLINK a \"with space\" \"\\xff\""
        );
        assert_eq!(
            unlink_script(&keys, true),
            "UNLINK a\nUNLINK \"with space\"\nUNLINK \"\\xff\""
        );
        let parsed =
            sqlly_intel::query::safety::redis::parse_script(&unlink_script(&keys, true)).unwrap();
        assert_eq!(parsed[2].args[1], vec![0xff]);
    }

    #[test]
    fn only_ttl_and_expiry_cells_of_a_key_listing_edit_in_place() {
        let columns = cols(&[
            "key",
            "type",
            "ttl_seconds",
            "complete",
            "cursor",
            "encoding",
            "length",
            "memory_bytes",
            "expires_at",
        ]);
        let row = vec![
            CellValue::String("session:1".into()),
            CellValue::String("string".into()),
            CellValue::I64(90),
            CellValue::Bool(true),
            CellValue::String("0".into()),
            CellValue::Null,
            CellValue::Null,
            CellValue::Null,
            CellValue::String("2026-12-04T10:01:30Z".into()),
        ];
        let redis = Some(DatabaseType::Redis);
        assert_eq!(
            ttl_edit_target(redis, &columns, &row, 2),
            Some((b"session:1".to_vec(), Some(90)))
        );
        assert_eq!(
            ttl_edit_target(redis, &columns, &row, 8),
            Some((b"session:1".to_vec(), Some(90)))
        );
        // Any other cell keeps the ordinary double-click.
        assert_eq!(ttl_edit_target(redis, &columns, &row, 0), None);
        assert_eq!(ttl_edit_target(redis, &columns, &row, 1), None);
        // A SQL result is never a key listing.
        assert_eq!(
            ttl_edit_target(Some(DatabaseType::Postgres), &columns, &row, 2),
            None
        );
        // A key that never expires starts from a blank TTL.
        let mut persistent = row.clone();
        persistent[2] = CellValue::Null;
        assert_eq!(
            ttl_edit_target(redis, &columns, &persistent, 2),
            Some((b"session:1".to_vec(), None))
        );
    }

    #[test]
    fn a_ttl_change_rewrites_only_the_changed_keys_rows() {
        let columns = cols(&[
            "key",
            "type",
            "ttl_seconds",
            "complete",
            "cursor",
            "expires_at",
        ]);
        let row = |key: CellValue| {
            vec![
                key,
                CellValue::String("string".into()),
                CellValue::Null,
                CellValue::Bool(true),
                CellValue::String("0".into()),
                CellValue::Null,
            ]
        };
        let mut rows = vec![
            row(CellValue::String("a".into())),
            row(CellValue::Bytes(vec![0xff])),
            row(CellValue::String("b".into())),
        ];
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-04T10:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let redis = Some(DatabaseType::Redis);
        let changed = patch_ttl_rows(
            redis,
            &columns,
            &mut rows,
            &[b"a".to_vec(), vec![0xff]],
            Some(3600),
            now,
        );
        assert_eq!(changed, 2);
        assert_eq!(rows[0][2], CellValue::I64(3600));
        assert_eq!(rows[0][5], CellValue::String("2026-12-04T11:00:00Z".into()));
        assert_eq!(rows[1][2], CellValue::I64(3600));
        assert_eq!(rows[2][2], CellValue::Null);
        // Removing the expiry clears both cells.
        let changed = patch_ttl_rows(redis, &columns, &mut rows, &[b"a".to_vec()], None, now);
        assert_eq!(changed, 1);
        assert_eq!(rows[0][2], CellValue::Null);
        assert_eq!(rows[0][5], CellValue::Null);
        // Not a key listing: nothing is touched.
        assert_eq!(
            patch_ttl_rows(
                Some(DatabaseType::Postgres),
                &columns,
                &mut rows,
                &[b"b".to_vec()],
                Some(5),
                now
            ),
            0
        );
    }

    #[test]
    fn cluster_shape_is_read_from_the_listing() {
        let single = cols(&["key", "type", "ttl_seconds", "complete", "cursor"]);
        assert_eq!(listing_cluster(&single), Some(false));
        let cluster = cols(&[
            "key",
            "type",
            "ttl_seconds",
            "complete",
            "cursor",
            "masters",
        ]);
        assert_eq!(listing_cluster(&cluster), Some(true));
        assert_eq!(listing_cluster(&cols(&["rank", "key", "type"])), None);
    }

    #[test]
    fn selections_resolve_to_rows() {
        assert_eq!(selected_rows(&Selection::Row(2), 5, None), vec![2]);
        assert_eq!(
            selected_rows(&Selection::RowRange(3, 1), 5, None),
            vec![1, 2, 3]
        );
        assert_eq!(
            selected_rows(&Selection::Rows(vec![4, 0, 4]), 5, None),
            vec![0, 4]
        );
        assert_eq!(
            selected_rows(&Selection::CellRange(1, 0, 2, 3), 5, None),
            vec![1, 2]
        );
        assert_eq!(
            selected_rows(&Selection::Cells(vec![(3, 1), (0, 2), (3, 0)]), 5, None),
            vec![0, 3]
        );
        assert_eq!(selected_rows(&Selection::Column(0), 3, None), vec![0, 1, 2]);
        assert_eq!(selected_rows(&Selection::Cell(1, 1), 3, Some(2)), vec![1]);
        assert_eq!(selected_rows(&Selection::None, 3, Some(2)), vec![2]);
        assert!(selected_rows(&Selection::None, 3, None).is_empty());
        // Rows past the end (a stale selection) are dropped.
        assert_eq!(
            selected_rows(&Selection::RowRange(1, 9), 3, None),
            vec![1, 2]
        );
    }

    #[test]
    fn keys_are_byte_exact_deduplicated_and_skip_nulls() {
        let rows = vec![
            vec![
                CellValue::String("user:1".into()),
                CellValue::String("hash".into()),
            ],
            vec![
                CellValue::Bytes(vec![0xff, b':', 0x00]),
                CellValue::String("string".into()),
            ],
            vec![CellValue::Null, CellValue::String("string".into())],
            vec![
                CellValue::String("user:1".into()),
                CellValue::String("hash".into()),
            ],
        ];
        assert_eq!(
            keys_in_rows(&rows, 0, &[0, 1, 2, 3, 7]),
            vec![b"user:1".to_vec(), vec![0xff, b':', 0x00]]
        );
        assert!(keys_in_rows(&rows, 5, &[0]).is_empty());
    }
}
