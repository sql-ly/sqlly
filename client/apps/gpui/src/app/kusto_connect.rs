//! Azure Data Explorer and Kusto.Explorer links in and out, and the
//! connection details dialog. A link never runs its query: it opens in a tab
//! after the user confirms, and waits for Run.

use sqlly_core::{ConnectionProfile, DatabaseType, DeepLink, KustoEndpoint, ParsedConnectionUrl};
use sqlly_services::kusto_link::{self, KustoLink};
use uuid::Uuid;

use super::*;
use crate::connection::ConnectionStore;
use crate::deep_link_sheet::{DeepLinkSheet, DeepLinkSheetEvent, DeepLinkSheetModel};
use crate::kusto_connection_details::{KustoConnectionDetails, KustoDetailsEvent};

/// Whether two addresses are one cluster. Every Azure Monitor resource shares
/// its host with the others, so there the resource counts too; Azure compares
/// resource ids without case.
fn same_cluster(one: &KustoEndpoint, other: &KustoEndpoint) -> bool {
    match (&one.monitor, &other.monitor) {
        (Some(one), Some(other)) => one
            .request_base()
            .eq_ignore_ascii_case(&other.request_base()),
        (None, None) => one.host.eq_ignore_ascii_case(&other.host),
        _ => false,
    }
}

/// The saved connection for the cluster a link names; one already on the
/// link's database wins.
fn saved_cluster<'a>(
    profiles: &'a [ConnectionProfile],
    link: &KustoLink,
) -> Option<&'a ConnectionProfile> {
    let named = KustoEndpoint::parse(&link.cluster_uri).ok()?;
    let same = || {
        profiles.iter().filter(|profile| {
            profile.database_type == DatabaseType::Kusto
                && KustoEndpoint::parse(&profile.server)
                    .is_ok_and(|saved| same_cluster(&saved, &named))
        })
    };
    same()
        .find(|profile| link.database.is_some() && profile.database == link.database)
        .or_else(|| same().next())
}

impl AppView {
    /// Offer a Kusto link for confirmation. `false` when `raw` is not one.
    pub(super) fn offer_kusto_link(&mut self, raw: &str, cx: &mut Context<Self>) -> bool {
        let link = match kusto_link::parse(raw) {
            None => return false,
            Some(Ok(link)) => link,
            Some(Err(error)) => {
                self.set_status(
                    StatusLevel::Error,
                    crate::localization::message(error.message()),
                );
                cx.notify();
                return true;
            }
        };
        let profiles = ConnectionStore::global().list();
        let saved = saved_cluster(&profiles, &link);
        let saved_id = saved.map(|profile| profile.id.0);
        let offered = match (saved, &link.query) {
            (Some(profile), Some(query)) => DeepLink::Query {
                connection: profile.name.clone(),
                database: link.database.clone(),
                sql: query.clone(),
            },
            (Some(profile), None) => DeepLink::Open {
                connection: profile.name.clone(),
                database: link.database.clone(),
                table: None,
            },
            (None, _) => DeepLink::NewConnection {
                parsed: Box::new(ParsedConnectionUrl {
                    engine: DatabaseType::Kusto,
                    server: link.cluster_uri.clone(),
                    database: link.database.clone(),
                    ..Default::default()
                }),
            },
        };
        let sheet = cx.new(|cx| DeepLinkSheet::new(DeepLinkSheetModel::new(offered, true), cx));
        cx.subscribe(&sheet, move |this, _sheet, event, cx| {
            this.overlays.deep_link_sheet = None;
            if let DeepLinkSheetEvent::Confirmed(offered) = event {
                this.follow_kusto_link(&link, saved_id, (**offered).clone(), cx);
            }
            cx.notify();
        })
        .detach();
        self.overlays.deep_link_sheet = Some(sheet);
        cx.notify();
        true
    }

    fn follow_kusto_link(
        &mut self,
        link: &KustoLink,
        saved: Option<Uuid>,
        offered: DeepLink,
        cx: &mut Context<Self>,
    ) {
        let query = link.query.clone();
        let not_fetched = query.is_none() && link.query_source.is_some();
        let Some(id) = saved else {
            if let Some(query) = query {
                self.open_linked_query(query, None, cx);
            }
            self.confirm_deep_link(offered, cx);
            self.report_kusto_link(not_fetched, true, cx);
            return;
        };
        // By id: connection names need not be unique.
        let Some(mut profile) = ConnectionStore::global().get(id) else {
            return;
        };
        if link.database.is_some() {
            profile.database = link.database.clone();
        }
        let target = crate::tabs::TabConnectionTarget {
            profile_id: id,
            database: profile.database.clone().filter(|d| !d.is_empty()),
        };
        self.connect_profile_then(profile, cx, move |app, cx| {
            if let Some(query) = query {
                app.open_linked_query(query, Some(target), cx);
            }
            app.report_kusto_link(not_fetched, false, cx);
        });
    }

    fn open_linked_query(
        &mut self,
        query: String,
        target: Option<crate::tabs::TabConnectionTarget>,
        cx: &mut Context<Self>,
    ) {
        self.new_tab(cx, Some(query));
        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            // Idle until Run.
            tab.restored_connection_inert = target.is_some();
            tab.connection_target = target;
            tab.editor
                .clone()
                .update(cx, |e, cx| e.set_database_type(DatabaseType::Kusto, cx));
        }
    }

    fn report_kusto_link(&mut self, not_fetched: bool, new: bool, cx: &mut Context<Self>) {
        let message = if not_fetched {
            crate::localization::text("connections.kusto.link_query_not_fetched")
        } else if new {
            crate::localization::text("connections.kusto.link_needs_connection")
        } else {
            crate::localization::text("connections.kusto.link_opened")
        };
        self.set_status(StatusLevel::Info, message);
        cx.notify();
    }

    pub(super) fn open_kusto_link_from_clipboard(&mut self, cx: &mut Context<Self>) {
        let raw = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .unwrap_or_default();
        if !self.offer_kusto_link(&raw, cx) {
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("connections.kusto.link_not_on_clipboard"),
            );
            cx.notify();
        }
    }

    /// The active tab's connection when it is a Kusto one, on the database
    /// the tab uses.
    fn active_kusto_profile(&mut self, cx: &mut Context<Self>) -> Option<ConnectionProfile> {
        let found = self
            .active_tab()
            .and_then(|tab| {
                let mut profile = self.tab_profile(tab)?;
                if let Some(target) = &tab.connection_target
                    && target.database.is_some()
                {
                    profile.database = target.database.clone();
                }
                Some(profile)
            })
            .or_else(|| self.active_profile.clone())
            .filter(|profile| profile.database_type == DatabaseType::Kusto);
        if found.is_none() {
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("connections.kusto.needs_connection"),
            );
            cx.notify();
        }
        found
    }

    /// A web link to the active tab's cluster and database with the selected
    /// text, or the whole tab when nothing is selected.
    fn active_kusto_link(&mut self, cx: &mut Context<Self>) -> Option<String> {
        let profile = self.active_kusto_profile(cx)?;
        let query = self.active_tab().map(|tab| {
            let editor = tab.editor.read(cx);
            editor
                .selected_text()
                .filter(|text| !text.trim().is_empty())
                .unwrap_or_else(|| editor.text().to_string())
        });
        let link = kusto_link::build(
            &profile.server,
            profile.database.as_deref().filter(|d| !d.is_empty()),
            query.as_deref().filter(|q| !q.trim().is_empty()),
        );
        if link.is_none() {
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("connections.kusto.link_not_available"),
            );
            cx.notify();
        }
        link
    }

    pub(super) fn copy_kusto_link(&mut self, cx: &mut Context<Self>) {
        if let Some(link) = self.active_kusto_link(cx) {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(link));
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("connections.kusto.link_copied"),
            );
            cx.notify();
        }
    }

    pub(super) fn open_in_data_explorer(&mut self, cx: &mut Context<Self>) {
        if let Some(link) = self.active_kusto_link(cx) {
            cx.open_url(&link);
        }
    }

    pub(super) fn open_kusto_connection_details(&mut self, cx: &mut Context<Self>) {
        let Some(profile) = self.active_kusto_profile(cx) else {
            return;
        };
        // A saved profile carries no token until it is signed in.
        self.with_entra_sql_token(profile, cx, |app, profile, cx| {
            app.show_kusto_connection_details(profile, cx);
        });
    }

    fn show_kusto_connection_details(
        &mut self,
        profile: ConnectionProfile,
        cx: &mut Context<Self>,
    ) {
        let executor = self.services_for_profile(&profile).queries.clone();
        let dialog = cx.new(|cx| KustoConnectionDetails::new(executor, profile, cx));
        cx.subscribe(&dialog, |this, _, event: &KustoDetailsEvent, cx| {
            match event {
                KustoDetailsEvent::Close => this.overlays.kusto_connection_details = None,
                KustoDetailsEvent::CopyLink => this.copy_kusto_link(cx),
                KustoDetailsEvent::OpenInDataExplorer => this.open_in_data_explorer(cx),
            }
            cx.notify();
        })
        .detach();
        // The palette closing asked the editor to take focus on its next
        // render, which would take Esc away from the dialog.
        if let Some(tab) = self.tabs.get(self.active_tab) {
            tab.editor
                .update(cx, |editor, _| editor.abandon_focus_request());
        }
        self.overlays.kusto_connection_details = Some(dialog);
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::SecretRef;

    fn saved(name: &str, server: &str, database: &str) -> ConnectionProfile {
        let mut profile =
            ConnectionProfile::sql_login(name, server, "", SecretRef::empty_in_memory());
        profile.database_type = DatabaseType::Kusto;
        profile.database = Some(database.into());
        profile
    }

    #[test]
    fn a_link_finds_its_own_cluster_and_prefers_its_database() {
        let profiles = [
            saved("other", "https://other.kusto.windows.net", "Samples"),
            saved("first", "https://help.kusto.windows.net", "Main"),
            saved("second", "https://HELP.kusto.windows.net/", "Samples"),
        ];
        let find = |text: &str| {
            let link = kusto_link::parse(text).unwrap().unwrap();
            saved_cluster(&profiles, &link).map(|p| p.name.as_str())
        };
        assert_eq!(
            find("https://help.kusto.windows.net/Samples?query=T"),
            Some("second")
        );
        assert_eq!(
            find("https://help.kusto.windows.net/Else?query=T"),
            Some("first")
        );
        assert_eq!(find("https://unknown.kusto.windows.net/Samples"), None);
    }

    #[test]
    fn workspaces_on_one_host_are_told_apart() {
        let address = |id: char| {
            let id = String::from(id);
            format!(
                "https://ade.loganalytics.io/subscriptions/{}-{}-{}-{}-{}",
                id.repeat(8),
                id.repeat(4),
                id.repeat(4),
                id.repeat(4),
                id.repeat(12)
            )
        };
        let profiles = [
            saved("one", &address('a'), ""),
            saved("two", &format!("{}?dialect=sentinel", address('B')), ""),
        ];
        let find = |id| {
            let link = KustoLink {
                cluster_uri: address(id),
                database: None,
                query: None,
                query_source: None,
            };
            saved_cluster(&profiles, &link).map(|p| p.name.as_str())
        };
        assert_eq!(find('a'), Some("one"));
        assert_eq!(find('b'), Some("two"));
        assert_eq!(find('c'), None);
    }
}
