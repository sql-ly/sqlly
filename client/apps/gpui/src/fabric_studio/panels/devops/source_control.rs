//! Git status per item and file, committing the picked ones, and updating
//! the workspace from Git.

use std::collections::BTreeSet;

use gpui_component::checkbox::Checkbox;
use sqlly_fabric::devops::git::{
    Badge, ChangeKind, ConflictPolicy, FileChange, FileSelection, GitRefusal,
    ItemChange as GitItem, MAX_COMMENT_CHARS, Selection, plan_commit, plan_update, update_effects,
};

use super::*;

pub(super) struct GitTab {
    status: Load<SyncStatus>,
    read_at: Option<DateTime<Utc>>,
    selection: Selection,
    /// Items whose files are listed.
    open: BTreeSet<String>,
    policy: Option<ConflictPolicy>,
    pub(super) comment: Entity<InputState>,
}

impl GitTab {
    pub(super) fn new(window: &mut Window, cx: &mut Context<FabricStudioView>) -> Self {
        Self {
            status: Load::NotLoaded,
            read_at: None,
            selection: Selection::new(),
            open: BTreeSet::new(),
            policy: None,
            comment: text_field(
                "fabric_studio.devops.commit_comment_placeholder",
                window,
                cx,
            ),
        }
    }

    pub(super) fn clear(&mut self) {
        self.status = Load::NotLoaded;
        self.read_at = None;
        self.selection.clear();
        self.open.clear();
        self.policy = None;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Row {
    Item(usize),
    File(usize, usize),
}

fn rows(status: &SyncStatus, open: &BTreeSet<String>) -> Vec<Row> {
    let mut out = Vec::new();
    for (ix, item) in status.changes.iter().enumerate() {
        out.push(Row::Item(ix));
        if open.contains(&item.key()) {
            out.extend((0..item.files.len()).map(|f| Row::File(ix, f)));
        }
    }
    out
}

/// Files with something to commit.
fn committable_files(item: &GitItem) -> BTreeSet<String> {
    item.files
        .iter()
        .filter(|f| f.workspace.is_some())
        .map(|f| f.path.clone())
        .collect()
}

fn toggle_file(selection: &mut Selection, item: &GitItem, path: &str) {
    let key = item.key();
    let all = committable_files(item);
    let mut files = match selection.get(&key) {
        Some(FileSelection::WholeItem) => all.clone(),
        Some(FileSelection::Files(files)) => files.clone(),
        None => BTreeSet::new(),
    };
    if !files.remove(path) {
        files.insert(path.to_string());
    }
    if files.is_empty() {
        selection.remove(&key);
    } else if files == all {
        selection.insert(key, FileSelection::WholeItem);
    } else {
        selection.insert(key, FileSelection::Files(files));
    }
}

fn change_word(kind: &ChangeKind) -> String {
    match kind {
        ChangeKind::Added => t("fabric_studio.devops.change_added"),
        ChangeKind::Deleted => t("fabric_studio.devops.change_deleted"),
        ChangeKind::Modified => t("fabric_studio.devops.change_modified"),
        ChangeKind::Other(raw) => raw.clone(),
    }
}

/// "Modified in the workspace, deleted in Git".
fn sides(workspace: Option<&ChangeKind>, remote: Option<&ChangeKind>) -> String {
    let here = workspace.map(|k| {
        tf(
            "fabric_studio.devops.side_workspace",
            &[("change", change_word(k).as_str())],
        )
    });
    let there = remote.map(|k| {
        tf(
            "fabric_studio.devops.side_git",
            &[("change", change_word(k).as_str())],
        )
    });
    here.into_iter().chain(there).collect::<Vec<_>>().join(", ")
}

fn badge_text(badge: Badge) -> (String, Hsla) {
    match badge {
        Badge::Workspace => (t("fabric_studio.devops.badge_workspace"), Theme::info()),
        Badge::Incoming => (t("fabric_studio.devops.badge_incoming"), Theme::text_dim()),
        Badge::Conflict => (t("fabric_studio.devops.badge_conflict"), Theme::error()),
        Badge::SameOnBothSides => (t("fabric_studio.devops.badge_same"), Theme::text_dim()),
    }
}

fn refusal_text(refusal: &GitRefusal) -> String {
    match refusal {
        GitRefusal::NothingSelected => t("fabric_studio.devops.refuse_nothing_selected"),
        GitRefusal::NotCommittable(name) => tf(
            "fabric_studio.devops.refuse_not_committable",
            &[("item", name.as_str())],
        ),
        GitRefusal::Conflicts(names) => tf(
            "fabric_studio.devops.refuse_conflicts",
            &[("items", name_list(names).as_str())],
        ),
        GitRefusal::UpdateFirst(count) => tf(
            "fabric_studio.devops.refuse_update_first",
            &[("count", count.to_string().as_str())],
        ),
        GitRefusal::CommentTooLong(length) => tf(
            "fabric_studio.devops.refuse_comment",
            &[
                ("length", length.to_string().as_str()),
                ("limit", MAX_COMMENT_CHARS.to_string().as_str()),
            ],
        ),
        GitRefusal::NothingIncoming => t("fabric_studio.devops.refuse_nothing_incoming"),
        GitRefusal::NoHead => t("fabric_studio.devops.refuse_no_head"),
    }
}

/// Fabric's code for a workspace without a Git connection.
fn not_connected(e: &ApiError) -> bool {
    const CODE: &str = "WorkspaceNotConnectedToGit";
    match e {
        ApiError::Http { error_code, .. } => error_code.as_deref() == Some(CODE),
        _ => e.to_string().contains(CODE),
    }
}

/// Every item and file the commit takes.
fn commit_lines(status: &SyncStatus, selection: &Selection) -> Vec<Line> {
    let mut lines = vec![Line::new(
        Severity::Info,
        t("fabric_studio.devops.commit_effect"),
    )];
    lines.push(Line::new(
        Severity::Info,
        t("fabric_studio.devops.commit_current_content"),
    ));
    for item in &status.changes {
        let text = match selection.get(&item.key()) {
            None => continue,
            Some(FileSelection::WholeItem) if item.workspace == Some(ChangeKind::Deleted) => tf(
                "fabric_studio.devops.commit_deletes",
                &[("item", item.name.as_str())],
            ),
            Some(FileSelection::WholeItem) => {
                format!("{} ({})", item.name, item_type_label(&item.item_type))
            }
            Some(FileSelection::Files(files)) => tf(
                "fabric_studio.devops.commit_files_of",
                &[
                    ("item", item.name.as_str()),
                    (
                        "files",
                        files
                            .iter()
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(", ")
                            .as_str(),
                    ),
                ],
            ),
        };
        lines.push(Line::new(Severity::Info, text));
    }
    lines
}

fn update_lines(status: &SyncStatus, policy: Option<ConflictPolicy>) -> Vec<Line> {
    let effects = update_effects(status, policy);
    let mut lines = vec![Line::new(
        Severity::Warning,
        t("fabric_studio.devops.update_effect"),
    )];
    for (names, tone, key) in [
        (
            &effects.data_items,
            Severity::Error,
            "fabric_studio.devops.update_data_items",
        ),
        (
            &effects.deleted,
            Severity::Error,
            "fabric_studio.devops.update_deleted",
        ),
        (
            &effects.overwritten,
            Severity::Warning,
            "fabric_studio.devops.update_overwritten",
        ),
        (
            &effects.added,
            Severity::Info,
            "fabric_studio.devops.update_added",
        ),
    ] {
        if !names.is_empty() {
            lines.push(Line::new(
                tone,
                tf(
                    key,
                    &[
                        ("count", names.len().to_string().as_str()),
                        ("items", names.join(", ").as_str()),
                    ],
                ),
            ));
        }
    }
    if !effects.conflicts.is_empty() {
        let key = match policy {
            Some(ConflictPolicy::PreferWorkspace) => {
                "fabric_studio.devops.update_conflicts_workspace"
            }
            _ => "fabric_studio.devops.update_conflicts_git",
        };
        lines.push(Line::new(
            Severity::Warning,
            tf(key, &[("items", effects.conflicts.join(", ").as_str())]),
        ));
    }
    lines
}

impl FabricStudioView {
    pub(super) fn load_git_status(&mut self, cx: &mut Context<Self>) {
        let Some((id, _)) = self.devops_workspace() else {
            return;
        };
        self.panels.devops.git.clear();
        if self.state.is_sample() {
            self.show_git_status(sqlly_fabric::devops::sample::sync_status(&id));
            cx.notify();
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.panels.devops.git.status = Load::Loading;
            cx.notify();
            let ws = id.clone();
            self.with_token(
                Op::Panel(Section::DevOps),
                cx,
                async move |live, _progress| live.client().git_sync_status(&ws).await,
                move |this, result, _cx| {
                    if !this.devops_workspace_is(&id) {
                        return;
                    }
                    match result {
                        Ok(Ok(status)) => this.show_git_status(status),
                        Ok(Err(e)) => {
                            this.panels.devops.git.status = Load::Failed(Failure::Api(e));
                        }
                        Err(f) => this.panels.devops.git.status = Load::Failed(f),
                    }
                },
            );
        }
    }

    fn show_git_status(&mut self, status: SyncStatus) {
        let git = &mut self.panels.devops.git;
        git.status = Load::Ready(status);
        git.read_at = Some(Utc::now());
    }

    fn ask_commit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((id, name)) = self.devops_workspace() else {
            return;
        };
        let git = &self.panels.devops.git;
        let Some(status) = git.status.ready() else {
            return;
        };
        let comment = git.comment.read(cx).value().trim().to_string();
        match plan_commit(&id, &name, status, &git.selection, &comment) {
            Ok(plan) => {
                let confirm = Confirm {
                    plan,
                    lines: commit_lines(status, &git.selection),
                    title: tf(
                        "fabric_studio.devops.commit_title",
                        &[("workspace", name.as_str())],
                    ),
                    button: t("fabric_studio.devops.commit_button"),
                    action: Action::Commit {
                        workspace: id,
                        reviewed: status.clone(),
                    },
                    sending: false,
                };
                self.open_devops_confirm(confirm, window, cx);
            }
            Err(refusal) => self.show_git_refusal(&refusal, cx),
        }
    }

    fn ask_update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((id, name)) = self.devops_workspace() else {
            return;
        };
        let git = &self.panels.devops.git;
        let Some(status) = git.status.ready() else {
            return;
        };
        match plan_update(&id, &name, status, git.policy) {
            Ok(plan) => {
                let confirm = Confirm {
                    plan,
                    lines: update_lines(status, git.policy),
                    title: tf(
                        "fabric_studio.devops.update_title",
                        &[("workspace", name.as_str())],
                    ),
                    button: t("fabric_studio.devops.update_button"),
                    action: Action::Update {
                        workspace: id,
                        reviewed: status.clone(),
                    },
                    sending: false,
                };
                self.open_devops_confirm(confirm, window, cx);
            }
            Err(refusal) => self.show_git_refusal(&refusal, cx),
        }
    }

    fn show_git_refusal(&mut self, refusal: &GitRefusal, cx: &mut Context<Self>) {
        self.panels.devops.outcome = Some(Line::new(Severity::Warning, refusal_text(refusal)));
        cx.notify();
    }

    pub(super) fn render_source_control(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let git = &self.panels.devops.git;
        let loading = git.status.is_loading();
        let read_at = git.read_at.map(|at| {
            hint(tf(
                "fabric_studio.devops.read_at",
                &[("time", utc(at).as_str())],
            ))
        });
        let bar = toolbar()
            .child(self.devops_workspace_picker())
            .child(primary_or_outline(
                Button::new("fabric-git-load")
                    .small()
                    .label(t("fabric_studio.devops.git_load"))
                    .disabled(loading)
                    .on_click(cx.listener(|this, _, _, cx| this.load_git_status(cx))),
                git.status.ready().is_none(),
            ))
            .children(read_at);
        let body = match &git.status {
            Load::NotLoaded => self.render_center_state(
                ICON,
                t("fabric_studio.devops.git_not_loaded_title"),
                t("fabric_studio.devops.git_not_loaded_body"),
                None,
            ),
            Load::Loading => self.devops_loading(),
            Load::Failed(Failure::Api(e)) if not_connected(e) => self.render_center_state(
                ICON,
                t("fabric_studio.devops.git_not_connected_title"),
                t("fabric_studio.devops.git_not_connected_body"),
                None,
            ),
            Load::Failed(f) => self.render_failure(f, RetryTarget::Panel(Section::DevOps), cx),
            Load::Ready(status) if status.changes.is_empty() => self.render_center_state(
                ICON,
                t("fabric_studio.devops.git_clean_title"),
                t("fabric_studio.devops.git_clean_body"),
                None,
            ),
            Load::Ready(status) => self.render_git_changes(status, cx),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(bar)
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }

    fn render_git_changes(&self, status: &SyncStatus, cx: &mut Context<Self>) -> AnyElement {
        let git = &self.panels.devops.git;
        let rows = Rc::new(rows(status, &git.open));
        let list = gpui::uniform_list(
            "fabric-git-changes",
            rows.len(),
            cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                range
                    .filter_map(|ix| {
                        let row = *rows.get(ix)?;
                        this.render_git_row(row, cx)
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .size_full();

        let committable: Vec<String> = status
            .with_badge(Badge::Workspace)
            .map(GitItem::key)
            .collect();
        let picked = git.selection.len();
        let all_picked = !committable.is_empty()
            && committable
                .iter()
                .all(|k| git.selection.get(k) == Some(&FileSelection::WholeItem));
        let incoming = status.incoming().count();
        let conflicts = status.with_badge(Badge::Conflict).count();
        let view = cx.entity().downgrade();

        let select_all = Checkbox::new("fabric-git-all")
            .checked(all_picked)
            .disabled(committable.is_empty())
            .label(tf(
                "fabric_studio.devops.git_select_all",
                &[("count", committable.len().to_string().as_str())],
            ))
            .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                this.panels.devops.git.selection = if *checked {
                    committable
                        .iter()
                        .map(|k| (k.clone(), FileSelection::WholeItem))
                        .collect()
                } else {
                    Selection::new()
                };
                cx.notify();
            }));

        let commit = div()
            .flex_1()
            .min_w(s(320.0))
            .flex()
            .flex_col()
            .gap(s(8.0))
            .child(heading(t("fabric_studio.devops.commit_heading")))
            .child(Input::new(&git.comment).small())
            .child(
                div().flex().child(primary_button(
                    Button::new("fabric-git-commit")
                        .small()
                        .label(tf(
                            "fabric_studio.devops.commit_selected",
                            &[("count", picked.to_string().as_str())],
                        ))
                        .on_click(cx.listener(|this, _, window, cx| this.ask_commit(window, cx))),
                    picked == 0 || incoming > 0,
                )),
            )
            .when(incoming > 0, |d| {
                d.child(hint(refusal_text(&GitRefusal::UpdateFirst(incoming))))
            });
        let policy = (conflicts > 0).then(|| {
            div()
                .flex()
                .flex_col()
                .gap(s(4.0))
                .child(hint(tf(
                    "fabric_studio.devops.conflict_choice",
                    &[("count", conflicts.to_string().as_str())],
                )))
                .child(segmented_control(
                    "fabric-git-policy",
                    [
                        (None, t("fabric_studio.devops.conflict_undecided")),
                        (
                            Some(ConflictPolicy::PreferGit),
                            t("fabric_studio.devops.conflict_keep_git"),
                        ),
                        (
                            Some(ConflictPolicy::PreferWorkspace),
                            t("fabric_studio.devops.conflict_keep_workspace"),
                        ),
                    ],
                    git.policy,
                    move |policy, _w, cx| {
                        let _ = view.update(cx, |this, cx| {
                            this.panels.devops.git.policy = policy;
                            cx.notify();
                        });
                    },
                ))
        });
        let update = div()
            .flex_1()
            .min_w(s(320.0))
            .flex()
            .flex_col()
            .gap(s(8.0))
            .child(heading(t("fabric_studio.devops.update_heading")))
            .child(hint(if incoming == 0 {
                t("fabric_studio.devops.refuse_nothing_incoming")
            } else {
                t("fabric_studio.devops.update_hint")
            }))
            .children(policy)
            .child(
                div().flex().child(
                    Button::new("fabric-git-update")
                        .small()
                        .outline()
                        .label(tf(
                            "fabric_studio.devops.update_count",
                            &[("count", incoming.to_string().as_str())],
                        ))
                        .disabled(incoming == 0 || (conflicts > 0 && git.policy.is_none()))
                        .on_click(cx.listener(|this, _, window, cx| this.ask_update(window, cx))),
                ),
            );
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(div().flex_none().px(s(16.0)).py(s(8.0)).child(select_all))
            .child(div().flex_1().min_h_0().child(list))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(s(24.0))
                    .px(s(16.0))
                    .py(s(12.0))
                    .border_t_1()
                    .border_color(Theme::border())
                    .child(commit)
                    .child(update),
            )
            .into_any_element()
    }

    fn render_git_row(&self, row: Row, cx: &mut Context<Self>) -> Option<AnyElement> {
        let git = &self.panels.devops.git;
        let status = git.status.ready()?;
        let base = div()
            .h(s(30.0))
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(s(8.0))
            .pr(s(16.0));
        match row {
            Row::Item(ix) => {
                let item = status.changes.get(ix)?;
                let badge = item.badge();
                Some(self.render_git_item(base, ix, item, badge, cx))
            }
            Row::File(ix, file_ix) => {
                let item = status.changes.get(ix)?;
                let file = item.files.get(file_ix)?;
                Some(self.render_git_file(base, (ix, file_ix), item, file, cx))
            }
        }
    }

    fn render_git_item(
        &self,
        base: Div,
        ix: usize,
        item: &GitItem,
        badge: Badge,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let git = &self.panels.devops.git;
        let key = item.key();
        let open = git.open.contains(&key);
        let picked = git.selection.get(&key);
        let (word, color) = badge_text(badge);
        let toggle_key = key.clone();
        base.pl(s(16.0))
            .child(
                Checkbox::new(("fabric-git-item", ix))
                    .checked(picked.is_some())
                    .indeterminate(matches!(picked, Some(FileSelection::Files(_))))
                    .disabled(badge != Badge::Workspace)
                    .accessibility_label(item.name.clone())
                    .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                        let selection = &mut this.panels.devops.git.selection;
                        if *checked {
                            selection.insert(key.clone(), FileSelection::WholeItem);
                        } else {
                            selection.remove(&key);
                        }
                        cx.notify();
                    })),
            )
            .child(
                Button::new(("fabric-git-open", ix))
                    .xsmall()
                    .ghost()
                    .disabled(item.files.is_empty())
                    .icon(Icon::empty().path(if open {
                        AppIcon::ChevronDown.path()
                    } else {
                        AppIcon::ChevronRight.path()
                    }))
                    .tooltip(t("fabric_studio.devops.git_show_files"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let open = &mut this.panels.devops.git.open;
                        if !open.remove(&toggle_key) {
                            open.insert(toggle_key.clone());
                        }
                        cx.notify();
                    })),
            )
            .child(icon(item_icon(&item.item_type), Theme::text_dim()))
            .child(div().child(item.name.clone()))
            .child(hint(item_type_label(&item.item_type)))
            .child(div().flex_1())
            .child(hint(sides(item.workspace.as_ref(), item.remote.as_ref())))
            .child(div().text_color(color).child(word))
            .into_any_element()
    }

    fn render_git_file(
        &self,
        base: Div,
        (ix, file_ix): (usize, usize),
        item: &GitItem,
        file: &FileChange,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let picked = match self.panels.devops.git.selection.get(&item.key()) {
            Some(FileSelection::WholeItem) => file.workspace.is_some(),
            Some(FileSelection::Files(files)) => files.contains(&file.path),
            None => false,
        };
        base.pl(s(64.0))
            .child(
                Checkbox::new(SharedString::from(format!(
                    "fabric-git-file-{ix}-{file_ix}"
                )))
                .checked(picked)
                .disabled(item.badge() != Badge::Workspace || file.workspace.is_none())
                .accessibility_label(file.path.clone())
                .on_click(cx.listener(move |this, _: &bool, _, cx| {
                    let git = &mut this.panels.devops.git;
                    if let Some(item) = git.status.ready().and_then(|st| st.changes.get(ix))
                        && let Some(file) = item.files.get(file_ix)
                    {
                        toggle_file(&mut git.selection, item, &file.path);
                        cx.notify();
                    }
                })),
            )
            .child(
                div()
                    .font_family(mono())
                    .text_size(px(Theme::font_size_ratio(0.88)))
                    .child(file.path.clone()),
            )
            .child(div().flex_1())
            .child(hint(sides(file.workspace.as_ref(), file.remote.as_ref())))
            .into_any_element()
    }
}

/// The one thing to do next is primary; once done it steps back.
pub(super) fn primary_or_outline(button: Button, primary: bool) -> Button {
    if primary {
        button.primary()
    } else {
        button.outline()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> SyncStatus {
        let now = Utc::now();
        let tenant = sqlly_fabric::sample::sample_tenant(now);
        tenant
            .inventory
            .workspaces
            .iter()
            .map(|w| sqlly_fabric::devops::sample::sync_status(&w.id))
            .find(|st| st.changes.iter().any(|c| committable_files(c).len() > 1))
            .expect("the sample has an item with two changed files")
    }

    #[test]
    fn unticking_one_file_keeps_only_the_others() {
        let status = sample();
        let item = status
            .changes
            .iter()
            .find(|c| committable_files(c).len() > 1)
            .unwrap();
        let all = committable_files(item);
        let first = all.first().unwrap().clone();
        let mut selection = Selection::from([(item.key(), FileSelection::WholeItem)]);
        toggle_file(&mut selection, item, &first);
        let Some(FileSelection::Files(files)) = selection.get(&item.key()) else {
            panic!("one file was taken out");
        };
        assert!(!files.contains(&first) && files.len() == all.len() - 1);
        toggle_file(&mut selection, item, &first);
        assert_eq!(selection.get(&item.key()), Some(&FileSelection::WholeItem));
        for path in &all {
            toggle_file(&mut selection, item, path);
        }
        assert!(selection.is_empty(), "no files means no item");
    }

    #[test]
    fn files_are_listed_only_under_open_items() {
        let status = sample();
        let closed = rows(&status, &BTreeSet::new());
        assert_eq!(closed.len(), status.changes.len());
        let item = status.changes.iter().find(|c| !c.files.is_empty()).unwrap();
        let open = rows(&status, &BTreeSet::from([item.key()]));
        assert_eq!(open.len(), closed.len() + item.files.len());
    }
}
