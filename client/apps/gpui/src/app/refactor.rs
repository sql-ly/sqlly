//! What the rename tool needs from the app: the open tabs, the picked folder,
//! a way to change tab text, and the ways in from the explorer, the editor
//! and the rename dialog.

use gpui::WeakEntity;
use sqlly_core::ConnectionKind;
use sqlly_intel::intellisense::{ClickedRole, NavigationTarget, SymbolResolution};
use sqlly_services::notebook::{CellKind, NotebookDoc};

use super::*;
use crate::dbt_support::DbtEditorContext;
use crate::notebook_view::NotebookView;
use crate::workbench::Surface;

/// A rename the tool should start with.
#[derive(Clone)]
pub(crate) struct RenameRequest {
    pub profile: ConnectionProfile,
    pub schema: String,
    pub table: String,
    pub column: Option<String>,
    pub new_name: String,
}

/// The request waiting for the tool's tab to pick it up.
struct Pending(Option<RenameRequest>);

impl gpui::Global for Pending {}

pub(crate) fn take_request(cx: &mut gpui::App) -> Option<RenameRequest> {
    let request = cx.try_global::<Pending>()?.0.clone()?;
    cx.set_global(Pending(None));
    Some(request)
}

/// Call `f` whenever a request arrives while the tool is already open.
pub(crate) fn on_request<V: 'static>(
    window: &Window,
    cx: &mut Context<V>,
    f: impl Fn(&mut V, RenameRequest, &mut Window, &mut Context<V>) + 'static,
) -> gpui::Subscription {
    cx.observe_global_in::<Pending>(window, move |this, window, cx| {
        if let Some(request) = take_request(cx) {
            f(this, request, window, cx);
        }
    })
}

/// The text of an open tab, or of one cell of an open notebook.
#[derive(Clone)]
pub(crate) enum Buffer {
    Editor(WeakEntity<SqlEditor>),
    Cell(WeakEntity<NotebookView>, String),
}

impl Buffer {
    pub(crate) fn text(&self, cx: &gpui::App) -> Option<String> {
        match self {
            Self::Editor(editor) => Some(editor.upgrade()?.read(cx).text().to_string()),
            Self::Cell(notebook, id) => {
                let notebook = notebook.upgrade()?;
                let cell = notebook.read(cx).model().cell(id)?;
                Some(cell.source.clone())
            }
        }
    }
}

/// An open text as the search reads it.
#[derive(Clone)]
pub(crate) struct OpenText {
    pub label: String,
    pub text: String,
    pub dbt: Option<Arc<DbtEditorContext>>,
    pub notebook: bool,
    /// Neither the tab nor its connection says which database it runs on.
    pub unstated: bool,
}

#[derive(Default)]
pub(crate) struct OpenTexts {
    pub texts: Vec<OpenText>,
    /// Where each of `texts` lives.
    pub buffers: Vec<Buffer>,
    /// Every file open in a tab. Its tab is changed, not the file.
    pub paths: Vec<PathBuf>,
    /// Tabs and cells that belong to another connection or database.
    pub elsewhere: usize,
    /// The folder picked in the project file list.
    pub folder: Option<PathBuf>,
}

/// How the database of a tab or cell compares with the searched one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Runs {
    Here,
    /// On this connection, but the database is not known.
    Unstated,
    Elsewhere,
}

/// Compare `named`, or without it the saved `default` of the connection, with
/// the searched database.
fn runs_on(named: Option<&str>, default: Option<&str>, profile: &ConnectionProfile) -> Runs {
    let stated = |d: Option<&str>| d.map(str::trim).filter(|d| !d.is_empty()).map(String::from);
    let one_database = matches!(
        profile.database_type.connection_kind(),
        ConnectionKind::SqliteFile
            | ConnectionKind::HranaHttp
            | ConnectionKind::DuckDbFile
            | ConnectionKind::OracleNet
    );
    let own = stated(profile.database.as_deref());
    match (stated(named).or_else(|| stated(default)), own) {
        (Some(named), Some(own)) if !named.eq_ignore_ascii_case(&own) => Runs::Elsewhere,
        (Some(_), Some(_)) | (None, None) => Runs::Here,
        _ if one_database => Runs::Here,
        _ => Runs::Unstated,
    }
}

/// [`runs_on`] for a tab or cell on the connection of `profile`.
fn runs_on_connection(named: Option<&str>, profile: &ConnectionProfile) -> Runs {
    let saved = ConnectionStore::global().get(profile.id.0);
    let default = saved.as_ref().and_then(|p| p.database.as_deref());
    runs_on(named, default, profile)
}

/// Where a notebook cell runs. One without a connection counts as here.
pub(crate) fn cell_runs(
    doc: &NotebookDoc,
    cell: &sqlly_services::notebook::Cell,
    profile: &ConnectionProfile,
) -> Runs {
    let Some(slot) = doc
        .effective_connection_ref(cell)
        .and_then(|id| doc.connection(id))
    else {
        return Runs::Here;
    };
    let database = slot.database.as_deref();
    match &slot.profile_id {
        Some(id) if *id != profile.id.0.to_string() => Runs::Elsewhere,
        None if database.is_none_or(|d| d.trim().is_empty()) => Runs::Here,
        _ => runs_on_connection(database, profile),
    }
}

/// The open tabs that run on `profile`, in every window. `profile.database`
/// is the database being changed.
pub(crate) fn open_texts(profile: &ConnectionProfile, cx: &mut gpui::App) -> OpenTexts {
    let mut out = OpenTexts::default();
    for handle in cx.windows() {
        let Some(root) = handle.downcast::<gpui_component::Root>() else {
            continue;
        };
        let Ok(root) = root.read(cx) else {
            continue;
        };
        let Ok(view) = root.view().clone().downcast::<AppView>() else {
            continue;
        };
        view.read(cx).collect_open_texts(profile, &mut out, cx);
    }
    out
}

/// A tab's text before and after.
#[derive(Clone)]
pub(crate) struct BufferChange {
    pub buffer: Buffer,
    pub label: String,
    pub before: String,
    pub after: String,
}

impl BufferChange {
    pub(crate) fn reversed(self) -> Self {
        Self {
            before: self.after,
            after: self.before,
            ..self
        }
    }
}

/// The tabs whose text is no longer what the change starts from.
pub(crate) fn edited_since(changes: &[BufferChange], cx: &gpui::App) -> Vec<String> {
    changes
        .iter()
        .filter(|c| c.buffer.text(cx).as_deref() != Some(c.before.as_str()))
        .map(|c| c.label.clone())
        .collect()
}

/// The changes whose tab or cell is still open, and the names of the others.
pub(crate) fn still_open(
    changes: Vec<BufferChange>,
    cx: &gpui::App,
) -> (Vec<BufferChange>, Vec<String>) {
    let (open, closed): (Vec<_>, Vec<_>) = changes
        .into_iter()
        .partition(|c| c.buffer.text(cx).is_some());
    (open, closed.into_iter().map(|c| c.label).collect())
}

/// Give the tabs their old text back, and name those edited or closed since.
pub(crate) fn put_back(changes: Vec<BufferChange>, cx: &mut gpui::App) -> Vec<String> {
    let mut left = Vec::new();
    let mut back = Vec::new();
    for change in changes.into_iter().map(BufferChange::reversed) {
        if change.buffer.text(cx).as_deref() == Some(change.before.as_str()) {
            back.push(change);
        } else {
            left.push(change.label);
        }
    }
    change_buffers(&back, cx);
    left
}

/// Give every tab its new text: one undo step per tab, left unsaved.
#[allow(clippy::type_complexity)]
pub(crate) fn change_buffers(changes: &[BufferChange], cx: &mut gpui::App) {
    let mut notebooks: Vec<(Entity<NotebookView>, Vec<(String, String)>)> = Vec::new();
    for change in changes {
        match &change.buffer {
            Buffer::Editor(editor) => {
                let after = change.after.clone();
                let _ = editor.update(cx, |editor, cx| {
                    editor.replace_document(after, cx);
                    cx.emit(crate::editor::SqlEditorEvent::Change);
                });
            }
            Buffer::Cell(notebook, id) => {
                let Some(notebook) = notebook.upgrade() else {
                    continue;
                };
                let edit = (id.clone(), change.after.clone());
                match notebooks.iter_mut().find(|(n, _)| *n == notebook) {
                    Some((_, edits)) => edits.push(edit),
                    None => notebooks.push((notebook, vec![edit])),
                }
            }
        }
    }
    for (notebook, edits) in notebooks {
        notebook.update(cx, |notebook, cx| {
            notebook.change_doc(
                "notebook.editing.step.replace",
                |doc| {
                    for (id, source) in edits {
                        if let Some(cell) = doc.cell_mut(&id) {
                            cell.source = source;
                        }
                    }
                },
                cx,
            );
        });
    }
}

impl AppView {
    fn collect_open_texts(&self, profile: &ConnectionProfile, out: &mut OpenTexts, cx: &gpui::App) {
        if out.folder.is_none() {
            out.folder = self.project_file_picker_root.clone();
        }
        for tab in &self.tabs {
            let file = tab.file_path.as_ref().or(tab.notebook_path.as_ref());
            out.paths.extend(file.map(PathBuf::from));
            if tab.snapshot_only
                || tab.ddl_view.is_some()
                || tab.workbench.is_some()
                || tab.lance_view.is_some()
                || tab.diagram.is_some()
            {
                continue;
            }
            let here = match (&tab.connection_target, &self.active_profile) {
                (Some(target), _) if target.profile_id == profile.id.0 => {
                    runs_on_connection(target.database.as_deref(), profile)
                }
                (None, Some(active)) if active.id == profile.id => {
                    runs_on_connection(active.database.as_deref(), profile)
                }
                (None, None) => Runs::Here,
                _ => Runs::Elsewhere,
            };
            if let Some(notebook) = &tab.notebook {
                let doc = notebook.read(cx).model();
                for (index, cell) in doc.cells.iter().enumerate() {
                    if cell.kind != CellKind::Sql || cell.source.trim().is_empty() {
                        continue;
                    }
                    let mapped = doc
                        .effective_connection_ref(cell)
                        .and_then(|id| doc.connection(id))
                        .is_some_and(|slot| slot.profile_id.is_some());
                    let mut runs = cell_runs(doc, cell, profile);
                    if !mapped {
                        runs = runs.max(here);
                    }
                    if runs == Runs::Elsewhere {
                        out.elsewhere += 1;
                        continue;
                    }
                    out.texts.push(OpenText {
                        label: format!("{} [{}]", tab.name, index + 1),
                        text: cell.source.clone(),
                        dbt: None,
                        notebook: true,
                        unstated: runs == Runs::Unstated,
                    });
                    out.buffers
                        .push(Buffer::Cell(notebook.downgrade(), cell.id.clone()));
                }
                continue;
            }
            let editor = tab.editor.read(cx);
            if editor.text().trim().is_empty()
                || editor.language() == crate::editor::EditorLanguage::Markdown
            {
                continue;
            }
            if here == Runs::Elsewhere {
                out.elsewhere += 1;
                continue;
            }
            out.texts.push(OpenText {
                label: tab.name.clone(),
                text: editor.text().to_string(),
                dbt: editor.dbt_context().cloned(),
                notebook: false,
                unstated: here == Runs::Unstated,
            });
            out.buffers.push(Buffer::Editor(tab.editor.downgrade()));
        }
    }

    pub(super) fn open_rename_everywhere(
        &mut self,
        request: RenameRequest,
        cx: &mut Context<Self>,
    ) {
        // The tool leaves these out of its list of connections.
        let db = request.profile.database_type;
        if !db.speaks_sql() || db.is_lance() {
            return self.refuse_rename("workbench.refactor.no_rename", cx);
        }
        cx.set_global(Pending(Some(request)));
        self.open_workbench(Surface::Refactor, cx);
    }

    /// From the rename dialog, with the name typed so far.
    pub(super) fn rename_dialog_find_references(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = self.overlays.rename_dialog.take() else {
            return;
        };
        self.rename_everywhere_from(
            dialog.server_id,
            dialog.database,
            (dialog.schema, dialog.name, None),
            dialog.value.trim().to_string(),
            cx,
        );
    }

    /// From a column in the explorer.
    pub(super) fn rename_column_everywhere(
        &mut self,
        context: &crate::schema_tree::ExplorerActionContext,
        cx: &mut Context<Self>,
    ) {
        let Some((schema, table, column)) =
            self.sidebar.read(cx).table_column(&context.node_id, cx)
        else {
            return self.refuse_rename("workbench.refactor.column_of_a_table", cx);
        };
        self.rename_everywhere_from(
            context.server_id,
            context.database.clone(),
            (schema, table, Some(column)),
            String::new(),
            cx,
        );
    }

    fn refuse_rename(&mut self, key: &str, cx: &mut Context<Self>) {
        self.set_status(StatusLevel::Info, crate::localization::text(key));
        cx.notify();
    }

    pub(super) fn rename_everywhere_from(
        &mut self,
        server: Option<uuid::Uuid>,
        database: Option<String>,
        (schema, table, column): (String, String, Option<String>),
        new_name: String,
        cx: &mut Context<Self>,
    ) {
        // Never the active connection in place of a server that is gone.
        let profile = match server {
            Some(server) => self.resolve_explorer_target(Some(&server), database.as_deref(), cx),
            None => self.active_profile.clone(),
        };
        let Some(profile) = profile else {
            return self.refuse_rename("workbench.refactor.connect_first", cx);
        };
        let request = RenameRequest {
            profile,
            schema,
            table,
            column,
            new_name,
        };
        self.open_rename_everywhere(request, cx);
    }

    /// From the table or column under the caret.
    pub(super) fn rename_symbol_everywhere(
        &mut self,
        editor: &Entity<SqlEditor>,
        offset: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.active_profile.clone() else {
            return self.refuse_rename("workbench.refactor.connect_first", cx);
        };
        let sql = editor.read(cx).analysis_text();
        let database = profile.database.clone().unwrap_or_default();
        let schema = profile
            .database_type
            .default_schema()
            .map_or_else(|| database.clone(), str::to_string);
        let resolved = sqlly_intel::intellisense::resolve_symbol_at(
            &sql,
            offset,
            &self.completion_catalog,
            &schema,
            Some(&database),
        );
        let request = match resolved {
            SymbolResolution::Resolved(NavigationTarget::Table {
                schema,
                name,
                clicked: ClickedRole::Table,
                ..
            }) => Some((schema, name, None)),
            SymbolResolution::Resolved(NavigationTarget::Table {
                schema,
                name,
                clicked: ClickedRole::Column { name: column },
                ..
            }) => Some((schema, name, Some(column))),
            _ => None,
        };
        let Some((schema, table, column)) = request else {
            return self.refuse_rename("workbench.refactor.nothing_here", cx);
        };
        let request = RenameRequest {
            profile,
            schema,
            table,
            column,
            new_name: String::new(),
        };
        self.open_rename_everywhere(request, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_database_name_means_the_connections_own_when_that_is_known() {
        let mut profile = ConnectionProfile::azure_sql_entra_browser("p", "server", "Shop");
        profile.database = Some("Shop".into());
        for named in [None, Some("")] {
            assert_eq!(runs_on(named, Some("shop"), &profile), Runs::Here);
            assert_eq!(runs_on(named, Some("archive"), &profile), Runs::Elsewhere);
            assert_eq!(runs_on(named, None, &profile), Runs::Unstated);
        }
        assert_eq!(runs_on(Some("shop"), None, &profile), Runs::Here);
        assert_eq!(runs_on(Some("archive"), None, &profile), Runs::Elsewhere);
        profile.database_type = sqlly_core::DatabaseType::Sqlite;
        assert_eq!(runs_on(None, None, &profile), Runs::Here);
        profile.database_type = sqlly_core::DatabaseType::Postgres;
        profile.database = None;
        assert_eq!(runs_on(None, None, &profile), Runs::Here);
        assert_eq!(runs_on(Some("shop"), None, &profile), Runs::Unstated);
    }

    #[gpui::test]
    fn a_closed_tab_is_named_and_the_open_ones_are_put_back(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = cx.add_window_view(|_window, cx| SqlEditor::new(cx));
        editor.update(cx, |editor, cx| editor.set_text("old", cx));
        let open = Buffer::Editor(editor.downgrade());
        let closed = Buffer::Editor(WeakEntity::new_invalid());
        let change = |buffer: &Buffer, label: &str| BufferChange {
            buffer: buffer.clone(),
            label: label.into(),
            before: "old".into(),
            after: "new".into(),
        };
        let both = vec![change(&open, "open"), change(&closed, "closed")];
        cx.update(|_window, cx| {
            let (left, gone) = still_open(both.clone(), cx);
            assert_eq!(left.len(), 1);
            assert_eq!(gone, ["closed"]);
            change_buffers(&left, cx);
            assert_eq!(open.text(cx).as_deref(), Some("new"));
            assert_eq!(put_back(both.clone(), cx), ["closed"]);
            assert_eq!(open.text(cx).as_deref(), Some("old"));
        });
    }
}
