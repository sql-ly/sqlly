//! Mirroring status, files, storage use, lifecycle, shortcuts, table
//! metadata and retention of the item picked in the section's header.

mod load;
mod views;

use std::collections::HashMap;

use sqlly_datatable::SqllyDataTable;
use sqlly_fabric::delta_log::LogEntry;
use sqlly_fabric::onelake_ops::browse::FolderPage;
use sqlly_fabric::onelake_ops::mirror_limits::{LimitsReport, MirrorSource};
use sqlly_fabric::onelake_ops::mirroring::{DEFAULT_MAX_LAG_SECS, MirrorReport};
use sqlly_fabric::onelake_ops::retention::{MirrorSettings, TableRetention};
use sqlly_fabric::onelake_ops::sample;
use sqlly_fabric::onelake_ops::shortcuts::{ReadTest, ShortcutInfo};
use sqlly_fabric::onelake_ops::storage::StorageReport;
use sqlly_fabric::onelake_ops::tables_api::{DeltaDetails, IcebergDetails, TableRef};
use sqlly_fabric::onelake_ops::tiers::{LifecycleRule, OneLakeSettings, Tier};
use sqlly_fabric::rest::Listing;
use sqlly_fabric::time_travel::FilePreview;

use super::super::grid_cache::GridCache;
use super::super::*;
use super::PanelQueryResult;

pub(super) const ICON: AppIcon = AppIcon::Database;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum OpsView {
    Mirroring,
    Files,
    Storage,
    Shortcuts,
    Tables,
    Retention,
    Lifecycle,
}

type OpsPicker = SelectState<SearchableVec<ItemOption>>;

/// An item in the header's picker.
#[derive(Clone)]
struct ItemOption {
    key: ResourceKey,
    name: SharedString,
    workspace: SharedString,
    glyph: AppIcon,
}

impl SelectItem for ItemOption {
    type Value = ResourceKey;

    fn title(&self) -> SharedString {
        self.name.clone()
    }

    fn render(&self, _: &mut Window, _: &mut App) -> impl IntoElement {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(s(6.0))
            .min_w_0()
            .child(icon(self.glyph, Theme::text_dim()))
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(self.name.clone()),
            )
            .child(
                div()
                    .flex_none()
                    .text_color(Theme::text_dim())
                    .child(self.workspace.clone()),
            )
    }

    fn value(&self) -> &ResourceKey {
        &self.key
    }

    fn matches(&self, query: &str) -> bool {
        let q = query.to_lowercase();
        self.name.to_lowercase().contains(&q) || self.workspace.to_lowercase().contains(&q)
    }
}

/// The folder on show in Files.
struct Browser {
    item: ResourceKey,
    dir: String,
    page: Load<FolderPage>,
    /// Where the page on show starts; `None` for the first.
    here: Option<String>,
    /// Starts of the pages before it, oldest first.
    before: Vec<Option<String>>,
    preview: Option<(LogEntry, Load<Option<FilePreview>>)>,
    /// The file being saved or last saved, and where it went.
    saved: Option<(String, Load<String>)>,
}

#[derive(Clone)]
enum TableDetails {
    Delta(DeltaDetails),
    Iceberg(IcebergDetails),
}

struct RetentionData {
    /// `None` when the item is not a mirror.
    mirror: Option<Result<MirrorSettings, Failure>>,
    tables: Vec<TableRetention>,
    partial: bool,
    read_at: DateTime<Utc>,
}

struct LifecycleData {
    settings: OneLakeSettings,
    rules: Result<Vec<LifecycleRule>, ApiError>,
}

/// Everything loaded for the current account or sample.
#[derive(Default)]
struct Data {
    mirrors: HashMap<ResourceKey, Load<MirrorReport>>,
    /// The reading before the one on show, for "changes since".
    earlier_mirrors: HashMap<ResourceKey, MirrorReport>,
    /// `Err(None)` when there was no text to check.
    limits: Option<Result<LimitsReport, Option<ApiError>>>,
    browser: Option<Browser>,
    storage: HashMap<ResourceKey, Load<StorageReport>>,
    shortcuts: HashMap<ResourceKey, Load<Listing<ShortcutInfo>>>,
    /// Read tests by item and the shortcut's path.
    read_tests: HashMap<(ResourceKey, String), Load<ReadTest>>,
    tables: HashMap<ResourceKey, Load<Listing<TableRef>>>,
    table: Option<(ResourceKey, TableRef, Load<TableDetails>)>,
    retention: HashMap<ResourceKey, Load<RetentionData>>,
    /// By workspace ID.
    lifecycle: HashMap<String, Load<LifecycleData>>,
}

pub(in crate::fabric_studio) struct PanelState {
    view: OpsView,
    /// The item on show.
    item: Option<ResourceKey>,
    /// The item the user chose, here or in another section. A view that
    /// cannot show it shows another one; the next view that can comes back
    /// to it.
    wanted: Option<ResourceKey>,
    /// The selection of the other sections this one last followed.
    followed: Option<ResourceKey>,
    picker: Entity<OpsPicker>,
    picker_sig: Option<(u64, u64, bool)>,
    picker_value: Option<ResourceKey>,
    _picker_events: Subscription,
    max_lag_secs: u64,
    limit_source: MirrorSource,
    move_from: Tier,
    move_to: Tier,
    iceberg: bool,
    /// Page of the list of tables or shortcuts on show.
    list_page: usize,
    limits_rev: u64,
    /// Count folder and table requests, so a slow answer never replaces
    /// what was opened after it. Two counters: opening a table must not
    /// drop the answer for a folder.
    folder_request: u64,
    table_request: u64,
    data: Data,
    grids: [GridCache<String, Entity<SqllyDataTable>>; 2],
}

impl PanelState {
    pub(super) fn new(window: &mut Window, cx: &mut Context<FabricStudioView>) -> Self {
        let picker = cx.new(|cx| {
            SelectState::new(
                SearchableVec::new(Vec::<ItemOption>::new()),
                None,
                window,
                cx,
            )
            .searchable(true)
        });
        let events = cx.subscribe_in(
            &picker,
            window,
            |this: &mut FabricStudioView,
             _,
             ev: &SelectEvent<SearchableVec<ItemOption>>,
             _w,
             cx| {
                if let SelectEvent::Confirm(Some(key)) = ev {
                    this.panels.onelake_ops.item = Some(key.clone());
                    this.panels.onelake_ops.wanted = Some(key.clone());
                    this.panels.onelake_ops.list_page = 0;
                    cx.notify();
                }
            },
        );
        Self {
            view: OpsView::Mirroring,
            item: None,
            wanted: None,
            followed: None,
            picker,
            picker_sig: None,
            picker_value: None,
            _picker_events: events,
            max_lag_secs: DEFAULT_MAX_LAG_SECS,
            limit_source: MirrorSource::AzureSqlDatabase,
            move_from: Tier::Hot,
            move_to: Tier::Cool,
            iceberg: false,
            list_page: 0,
            limits_rev: 0,
            folder_request: 0,
            table_request: 0,
            data: Data::default(),
            grids: Default::default(),
        }
    }

    /// Drops everything loaded for the previous account or sample.
    pub(super) fn reset(&mut self) {
        self.data = Data::default();
        self.item = None;
        self.wanted = None;
        self.followed = None;
        self.picker_sig = None;
    }
}

fn has_files(item: &Item) -> bool {
    documented_support(&item.item_type, Operation::OneLakeFiles) == Support::Supported
}

impl FabricStudioView {
    /// The items the view on show can read, by name.
    fn ops_items(&self) -> Vec<Item> {
        let mirrors_only = self.panels.onelake_ops.view == OpsView::Mirroring;
        let mut items: Vec<Item> = self
            .state
            .inventory
            .ready()
            .map(|inv| inv.items.iter().filter(|i| has_files(i)).cloned().collect())
            .unwrap_or_default();
        if self.state.is_sample() {
            items.extend(sample::mirrors());
        }
        if mirrors_only {
            items.retain(|i| i.item_type == ItemType::MirroredDatabase);
        }
        items.sort_by_cached_key(|i| i.display_name.to_lowercase());
        items
    }

    fn ops_item(&self) -> Option<Item> {
        let key = self.panels.onelake_ops.item.as_ref()?;
        if let Some(item) = self.state.item(key) {
            return Some(item.clone());
        }
        self.state
            .is_sample()
            .then(|| sample::mirrors().into_iter().find(|i| &i.key == key))
            .flatten()
    }

    /// Refills the picker when the inventory changed and keeps an item
    /// chosen: the one last chosen here or in the other sections, else the
    /// one on show, else the first.
    fn sync_ops_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mirrors_only = self.panels.onelake_ops.view == OpsView::Mirroring;
        let sig = (self.generation, self.state.inv_rev, mirrors_only);
        let refill = self.panels.onelake_ops.picker_sig != Some(sig);
        let selected = self.state.selected.clone();
        let followed = self.panels.onelake_ops.followed == selected;
        if !refill
            && followed
            && self.panels.onelake_ops.picker_value == self.panels.onelake_ops.item
        {
            return;
        }
        let items = self.ops_items();
        let has = |key: &Option<ResourceKey>| {
            key.as_ref()
                .is_some_and(|key| items.iter().any(|i| &i.key == key))
        };
        if !followed {
            // An item without files, such as a report, changes nothing here.
            if has(&selected)
                || selected
                    .as_ref()
                    .and_then(|key| self.state.item(key))
                    .is_some_and(has_files)
            {
                self.panels.onelake_ops.wanted = selected.clone();
            }
            self.panels.onelake_ops.followed = selected.clone();
        }
        if has(&self.panels.onelake_ops.wanted) {
            self.panels.onelake_ops.item = self.panels.onelake_ops.wanted.clone();
        } else if !has(&self.panels.onelake_ops.item) {
            self.panels.onelake_ops.item = if has(&selected) {
                selected
            } else {
                items.first().map(|i| i.key.clone())
            };
        }
        let want = self.panels.onelake_ops.item.clone();
        let picker = self.panels.onelake_ops.picker.clone();
        if refill {
            let options: Vec<ItemOption> = items
                .iter()
                .map(|i| ItemOption {
                    key: i.key.clone(),
                    name: i.display_name.clone().into(),
                    workspace: self
                        .state
                        .inventory
                        .ready()
                        .and_then(|inv| inv.workspace(&i.key.workspace_id))
                        .map(|w| w.display_name.clone())
                        .unwrap_or_default()
                        .into(),
                    glyph: item_icon(&i.item_type),
                })
                .collect();
            picker.update(cx, |st, cx| {
                st.set_items(SearchableVec::new(options), window, cx)
            });
            self.panels.onelake_ops.picker_sig = Some(sig);
        }
        if refill || self.panels.onelake_ops.picker_value != want {
            picker.update(cx, |st, cx| match &want {
                Some(key) => st.set_selected_value(key, window, cx),
                None => st.set_selected_index(None, window, cx),
            });
            self.panels.onelake_ops.picker_value = want;
        }
    }

    pub(super) fn render_onelake_ops(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if matches!(self.state.mode, Mode::Idle) {
            return self.render_not_loaded(cx);
        }
        self.sync_ops_picker(window, cx);
        self.render_ops_section(cx)
    }

    /// Reads what the view on show needs again, after a failure.
    pub(super) fn reload_onelake_ops(&mut self, cx: &mut Context<Self>) {
        self.run_ops_view(cx);
    }

    /// Nothing here is read through a SQL endpoint.
    pub(super) fn apply_onelake_ops_query(
        &mut self,
        _request: u64,
        _result: PanelQueryResult,
        _cx: &mut Context<Self>,
    ) {
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mirroring lists mirrors only. The lakehouse chosen under Workspaces
    /// was lost there, and the other views stayed on the mirror.
    #[gpui::test]
    fn an_item_a_view_cannot_show_comes_back_in_the_next(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        // The view is not drawn: only what it holds matters.
        let window = cx.add_window(|_, _| gpui::Empty);
        let view = window
            .update(cx, |_, window, cx| {
                cx.new(|cx| {
                    let mut view = FabricStudioView::new(None, window, cx);
                    view.load_sample(cx);
                    view
                })
            })
            .expect("window");
        cx.run_until_parked();
        let shown = |view_on_show: OpsView, cx: &mut gpui::TestAppContext| {
            window
                .update(cx, |_, window, cx| {
                    view.update(cx, |view, cx| {
                        view.panels.onelake_ops.view = view_on_show;
                        view.sync_ops_picker(window, cx);
                        view.panels.onelake_ops.item.clone().expect("an item")
                    })
                })
                .expect("window")
        };
        let of_type = |wanted: fn(&ItemType) -> bool, cx: &mut gpui::TestAppContext| {
            view.read_with(cx, |view, _| {
                let inventory = view.state.inventory.ready().expect("the sample");
                let item = inventory.items.iter().rfind(|i| wanted(&i.item_type));
                item.expect("an item of this type").key.clone()
            })
        };
        let lakehouse = of_type(|t| *t == ItemType::Lakehouse, cx);
        let report = of_type(|t| *t == ItemType::Report, cx);

        view.update(cx, |view, _| view.state.selected = Some(lakehouse.clone()));
        let mirror = shown(OpsView::Mirroring, cx);
        assert_ne!(mirror, lakehouse);
        assert_eq!(shown(OpsView::Files, cx), lakehouse);
        assert_eq!(shown(OpsView::Mirroring, cx), mirror);
        assert_eq!(shown(OpsView::Storage, cx), lakehouse);

        // A report has no files, so it changes nothing here.
        view.update(cx, |view, _| view.state.selected = Some(report));
        assert_eq!(shown(OpsView::Storage, cx), lakehouse);

        // An item chosen in the header counts like one chosen elsewhere.
        view.update(cx, |view, _| {
            view.panels.onelake_ops.item = Some(mirror.clone());
            view.panels.onelake_ops.wanted = Some(mirror.clone());
        });
        assert_eq!(shown(OpsView::Files, cx), mirror);
    }
}
