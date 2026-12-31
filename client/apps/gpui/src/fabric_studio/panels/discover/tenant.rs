//! Workspaces by domain, warehouse snapshots, and the target of a link.

use super::*;

impl FabricStudioView {
    // Domains

    pub(super) fn load_domains(&mut self, cx: &mut Context<Self>) {
        if self.panels.discover.tenant.is_loading() {
            return;
        }
        if self.state.is_sample() {
            if let Some(inventory) = self.state.inventory.ready() {
                self.panels.discover.tenant = Load::Ready(TenantMap {
                    workspaces: sample::sample_workspace_details(inventory),
                    domains: Ok(sample::sample_domains()),
                    complete: true,
                    read_at: Utc::now(),
                });
            }
            cx.notify();
            return;
        }
        self.panels.discover.tenant = Load::Loading;
        cx.notify();
        #[cfg(not(target_arch = "wasm32"))]
        self.with_token(
            Op::Panel(Section::Discover),
            cx,
            async move |live, _progress| {
                let client = live.client();
                let workspaces = client.list_workspace_details().await?;
                let domains = client.list_domains().await;
                Ok::<_, ApiError>(TenantMap {
                    complete: workspaces.complete && domains.as_ref().is_ok_and(|d| d.complete),
                    workspaces: workspaces.items,
                    domains: domains.map(|d| d.items).map_err(Failure::Api),
                    read_at: Utc::now(),
                })
            },
            |this, result, cx| {
                this.panels.discover.tenant = flatten(result);
                cx.notify();
            },
        );
        #[cfg(target_arch = "wasm32")]
        {
            self.panels.discover.tenant = Load::Failed(Failure::NotAvailableLive);
        }
    }

    pub(super) fn render_domains(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let link = self.render_link_target(cx);
        let panel = &self.panels.discover;
        let body = match &panel.tenant {
            Load::NotLoaded => self.render_center_state(
                AppIcon::Search,
                t("fabric_studio.discover.domains_start_title"),
                t("fabric_studio.discover.domains_start_body"),
                Some(
                    Button::new("fabric-discover-load-domains")
                        .small()
                        .primary()
                        .label(t("fabric_studio.discover.domains_load"))
                        .on_click(cx.listener(|this, _, _, cx| this.load_domains(cx))),
                ),
            ),
            Load::Loading => {
                self.render_pane_empty(t("fabric_studio.discover.domains_loading"), String::new())
            }
            Load::Failed(f) => {
                self.render_failure(&f.clone(), RetryTarget::Panel(Section::Discover), cx)
            }
            Load::Ready(map) if map.workspaces.is_empty() => self.render_pane_empty(
                t("fabric_studio.discover.no_workspaces_title"),
                t("fabric_studio.discover.no_workspaces_body"),
            ),
            Load::Ready(map) => {
                let mut notes = vec![line(
                    tf(
                        "fabric_studio.discover.read_at",
                        &[("time", utc(map.read_at))],
                    ),
                    Theme::text_dim(),
                )];
                let domains: &[Domain] = match &map.domains {
                    Ok(domains) => domains.as_slice(),
                    Err(f) => {
                        let (title, _) = failure_text(f);
                        notes.push(line(
                            tf(
                                "fabric_studio.discover.domains_unread",
                                &[("reason", title.as_str())],
                            ),
                            Theme::text(),
                        ));
                        &[]
                    }
                };
                if !map.complete && map.domains.is_ok() {
                    notes.push(line(
                        t("fabric_studio.discover.list_partial"),
                        Theme::text(),
                    ));
                }
                let regions = regions(&map.workspaces);
                if regions.len() > 1 {
                    notes.push(line(
                        tf(
                            "fabric_studio.discover.several_regions",
                            &[("regions", regions.join(", "))],
                        ),
                        Theme::text(),
                    ));
                }
                let groups = group_by_domain(&map.workspaces, domains);
                let open = panel.picked_workspace.clone();
                let mut index = 0;
                let mut rows = Vec::new();
                for group in groups {
                    rows.push(
                        heading(domain_title(&group.domain))
                            .px(s(16.0))
                            .into_any_element(),
                    );
                    for ws in group.workspaces {
                        let selected = open.as_deref() == Some(ws.id.as_str());
                        let id = ws.id.clone();
                        rows.push(row(
                            "fabric-discover-ws",
                            index,
                            AppIcon::Organization,
                            ws.name.clone(),
                            ws.region.clone().unwrap_or_default(),
                            selected,
                            move |this, cx| this.pick_workspace(id.clone(), cx),
                            cx,
                        ));
                        index += 1;
                        if selected {
                            rows.push(self.render_workspace_body(&ws, cx));
                        }
                    }
                }
                div()
                    .flex()
                    .flex_col()
                    .child(div().px(s(16.0)).pt(s(8.0)).children(notes))
                    .children(rows)
                    .into_any_element()
            }
        };
        div()
            .flex()
            .flex_col()
            .children(link)
            .child(body)
            .into_any_element()
    }

    pub(super) fn pick_workspace(&mut self, id: String, cx: &mut Context<Self>) {
        let panel = &mut self.panels.discover;
        panel.picked = None;
        if panel.picked_workspace.as_ref() == Some(&id) {
            panel.picked_workspace = None;
            cx.notify();
            return;
        }
        panel.picked_workspace = Some(id.clone());
        cx.notify();
        if self.state.is_sample() || panel.identities.contains_key(&id) {
            return;
        }
        // Only the read of a single workspace returns its identity.
        panel.identities.insert(id.clone(), Load::Loading);
        #[cfg(not(target_arch = "wasm32"))]
        {
            let asked = id.clone();
            self.with_token(
                Op::Plain,
                cx,
                async move |live, _progress| live.client().get_workspace_detail(&asked).await,
                move |this, result, cx| {
                    let load = match flatten(result) {
                        Load::Ready(detail) => Load::Ready(detail.identity),
                        Load::Failed(f) => Load::Failed(f),
                        Load::Loading | Load::NotLoaded => Load::NotLoaded,
                    };
                    this.panels.discover.identities.insert(id, load);
                    cx.notify();
                },
            );
        }
    }

    /// Facts, links and items of the open workspace.
    pub(super) fn render_workspace_body(
        &self,
        ws: &WorkspaceDetail,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let identity = match self.panels.discover.identities.get(&ws.id) {
            Some(Load::Ready(Some(id))) => id.application_id.clone(),
            Some(Load::Ready(None)) => t("fabric_studio.discover.identity_none"),
            Some(Load::Loading) => t("fabric_studio.discover.identity_loading"),
            Some(Load::Failed(f)) => failure_text(f).0,
            Some(Load::NotLoaded) | None => match &ws.identity {
                Some(id) => id.application_id.clone(),
                None => t("fabric_studio.discover.identity_none"),
            },
        };
        let portal = sqlly_fabric::portal_workspace_url(&ws.id);
        let link = sqlly_link(&ws.id, None);
        let picked = self.panels.discover.picked.clone();
        let items: Vec<Item> = self
            .state
            .inventory
            .ready()
            .map(|inv| {
                inv.items
                    .iter()
                    .filter(|i| i.key.workspace_id == ws.id)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let empty = items.is_empty();
        let rows: Vec<_> = items
            .into_iter()
            .enumerate()
            .map(|(index, item)| {
                let entry = Picked {
                    workspace: ws.name.clone(),
                    facts: Vec::new(),
                    item,
                };
                let selected = picked.as_ref() == Some(&entry);
                row(
                    "fabric-discover-ws-item",
                    index,
                    item_icon(&entry.item.item_type),
                    entry.item.display_name.clone(),
                    item_type_label(&entry.item.item_type),
                    selected,
                    move |this, cx| this.pick(Some(entry.clone()), cx),
                    cx,
                )
            })
            .collect();
        div()
            .flex()
            .flex_col()
            .pl(s(24.0))
            .pb(s(8.0))
            .child(
                div()
                    .px(s(16.0))
                    .child(self.fact_row(
                        t("fabric_studio.discover.fact_workspace_id"),
                        ws.id.clone(),
                        true,
                        Some("fabric-discover-copy-ws"),
                        cx,
                    ))
                    .child(self.fact_row(
                        t("fabric_studio.discover.fact_identity"),
                        identity,
                        false,
                        None,
                        cx,
                    ))
                    .when_some(ws.api_endpoint.clone(), |d, url| {
                        d.child(self.fact_row(
                            t("fabric_studio.discover.fact_private_api"),
                            url,
                            true,
                            Some("fabric-discover-copy-api"),
                            cx,
                        ))
                    })
                    .when_some(ws.dfs_endpoint.clone(), |d, url| {
                        d.child(self.fact_row(
                            t("fabric_studio.discover.fact_private_onelake"),
                            url,
                            true,
                            Some("fabric-discover-copy-dfs"),
                            cx,
                        ))
                    })
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .gap(s(8.0))
                            .py(s(4.0))
                            .child(
                                Button::new("fabric-discover-ws-portal")
                                    .small()
                                    .outline()
                                    .label(t("fabric_studio.discover.open_portal"))
                                    .on_click(move |_, _, cx| cx.open_url(&portal)),
                            )
                            .child(
                                Button::new("fabric-discover-ws-link")
                                    .small()
                                    .outline()
                                    .label(t("fabric_studio.discover.copy_link"))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.copy(link.clone(), "fabric_studio.notices.copied", cx)
                                    })),
                            ),
                    )
                    .when(empty, |d| {
                        d.child(line(
                            t("fabric_studio.discover.workspace_no_items"),
                            Theme::text_dim(),
                        ))
                    }),
            )
            .children(rows)
            .into_any_element()
    }

    /// What a followed link points at, once the workspaces are loaded.
    pub(super) fn render_link_target(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let target = self.panels.discover.link.clone()?;
        let inventory = self.state.inventory.ready()?;
        let workspace = inventory.workspace(&target.workspace);
        let item = target.item.as_ref().and_then(|id| {
            inventory.items.iter().find(|i| {
                i.key.item_id.eq_ignore_ascii_case(id)
                    && i.key.workspace_id.eq_ignore_ascii_case(&target.workspace)
            })
        });
        let found = match (&target.item, workspace, item) {
            (_, Some(ws), Some(item)) => Some((
                item.display_name.clone(),
                ws.display_name.clone(),
                Some(Picked {
                    item: item.clone(),
                    workspace: ws.display_name.clone(),
                    facts: Vec::new(),
                }),
            )),
            (None, Some(ws), _) => Some((ws.display_name.clone(), String::new(), None)),
            _ => None,
        };
        let content = match found {
            Some((name, detail, picked)) => {
                let workspace_id = target.workspace.clone();
                let selected = picked.is_some() && picked == self.panels.discover.picked;
                row(
                    "fabric-discover-link",
                    0,
                    AppIcon::Search,
                    name,
                    detail,
                    selected,
                    move |this, cx| match &picked {
                        Some(picked) => this.pick(Some(picked.clone()), cx),
                        None => {
                            if this.panels.discover.tenant.ready().is_none() {
                                this.load_domains(cx);
                            }
                            this.panels.discover.picked_workspace = None;
                            this.pick_workspace(workspace_id.clone(), cx);
                        }
                    },
                    cx,
                )
            }
            None => line(t("fabric_studio.discover.link_not_found"), Theme::text())
                .px(s(16.0))
                .into_any_element(),
        };
        Some(
            div()
                .flex()
                .flex_col()
                .border_b_1()
                .border_color(Theme::border())
                .pb(s(8.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .px(s(16.0))
                        .child(heading(t("fabric_studio.discover.link_title")))
                        .child(
                            Button::new("fabric-discover-link-close")
                                .xsmall()
                                .ghost()
                                .label(t("fabric_studio.discover.link_dismiss"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.panels.discover.link = None;
                                    cx.notify();
                                })),
                        ),
                )
                .child(content)
                .into_any_element(),
        )
    }

    // Snapshots

    /// Reads the snapshots of every loaded workspace that has a warehouse.
    pub(super) fn load_warehouse_snapshots(&mut self, cx: &mut Context<Self>) {
        if self.panels.discover.snapshots.is_loading() {
            return;
        }
        if self.state.is_sample() {
            self.panels.discover.snapshots = Load::Ready(SnapshotList {
                snapshots: sample::sample_snapshots(Utc::now()),
                unread: Vec::new(),
                read_at: Utc::now(),
            });
            cx.notify();
            return;
        }
        let Some(inventory) = self.state.inventory.ready() else {
            return;
        };
        let workspaces: Vec<(String, String)> = inventory
            .workspaces
            .iter()
            .filter(|w| {
                inventory
                    .items
                    .iter()
                    .any(|i| i.key.workspace_id == w.id && i.item_type == ItemType::Warehouse)
            })
            .map(|w| (w.id.clone(), w.display_name.clone()))
            .collect();
        self.panels.discover.snapshots = Load::Loading;
        cx.notify();
        #[cfg(not(target_arch = "wasm32"))]
        self.with_token(
            Op::Panel(Section::Discover),
            cx,
            async move |live, _progress| {
                let client = live.client();
                let results = client
                    .list_snapshots_of(workspaces, SNAPSHOT_CONCURRENCY)
                    .await;
                let mut list = SnapshotList {
                    snapshots: Vec::new(),
                    unread: Vec::new(),
                    read_at: Utc::now(),
                };
                let total = results.len();
                let mut last_error = None;
                for (name, result) in results {
                    match result {
                        Ok(found) => {
                            if !found.complete {
                                list.unread.push(name);
                            }
                            list.snapshots.extend(found.items);
                        }
                        Err(e) => {
                            list.unread.push(name);
                            last_error = Some(e);
                        }
                    }
                }
                match last_error {
                    // Nothing at all could be read: say why.
                    Some(e) if list.unread.len() == total && list.snapshots.is_empty() => Err(e),
                    _ => Ok(list),
                }
            },
            |this, result, cx| {
                this.panels.discover.snapshots = flatten(result);
                cx.notify();
            },
        );
        #[cfg(target_arch = "wasm32")]
        {
            let _ = workspaces;
            self.panels.discover.snapshots = Load::Failed(Failure::NotAvailableLive);
        }
    }

    pub(super) fn render_snapshot_list(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let panel = &self.panels.discover;
        match &panel.snapshots {
            Load::NotLoaded => self.render_center_state(
                AppIcon::Search,
                t("fabric_studio.discover.snapshots_start_title"),
                t("fabric_studio.discover.snapshots_start_body"),
                Some(
                    Button::new("fabric-discover-load-snapshots")
                        .small()
                        .primary()
                        .label(t("fabric_studio.discover.snapshots_load"))
                        .on_click(cx.listener(|this, _, _, cx| this.load_warehouse_snapshots(cx))),
                ),
            ),
            Load::Loading => {
                self.render_pane_empty(t("fabric_studio.discover.snapshots_loading"), String::new())
            }
            Load::Failed(f) => {
                self.render_failure(&f.clone(), RetryTarget::Panel(Section::Discover), cx)
            }
            Load::Ready(list) => {
                let unread = (!list.unread.is_empty()).then(|| {
                    line(
                        tf(
                            "fabric_studio.discover.snapshots_unread",
                            &[("workspaces", list.unread.join(", "))],
                        ),
                        Theme::text(),
                    )
                    .px(s(16.0))
                });
                let picked = panel.picked.clone();
                let rows: Vec<_> = list
                    .snapshots
                    .iter()
                    .enumerate()
                    .map(|(index, snapshot)| {
                        let entry = self.picked_from_snapshot(snapshot);
                        let detail = entry
                            .facts
                            .iter()
                            .map(|(_, value)| value.clone())
                            .chain([entry.workspace.clone()])
                            .collect::<Vec<_>>()
                            .join(" · ");
                        let selected = picked.as_ref() == Some(&entry);
                        row(
                            "fabric-discover-snapshot",
                            index,
                            item_icon(&ItemType::Warehouse),
                            snapshot.name.clone(),
                            detail,
                            selected,
                            move |this, cx| this.pick(Some(entry.clone()), cx),
                            cx,
                        )
                    })
                    .collect();
                let empty = rows.is_empty().then(|| {
                    self.render_pane_empty(
                        t("fabric_studio.discover.snapshots_none_title"),
                        t("fabric_studio.discover.snapshots_none_body"),
                    )
                });
                div()
                    .flex()
                    .flex_col()
                    .child(
                        line(
                            tf(
                                "fabric_studio.discover.read_at",
                                &[("time", utc(list.read_at))],
                            ),
                            Theme::text_dim(),
                        )
                        .px(s(16.0)),
                    )
                    .children(unread)
                    .children(empty)
                    .children(rows)
                    .into_any_element()
            }
        }
    }

    pub(super) fn picked_from_snapshot(&self, snapshot: &WarehouseSnapshot) -> Picked {
        let inventory = self.state.inventory.ready();
        let warehouse = snapshot.parent_warehouse_id.as_ref().map(|id| {
            inventory
                .and_then(|inv| inv.items.iter().find(|i| &i.key.item_id == id))
                .map_or_else(|| id.clone(), |i| i.display_name.clone())
        });
        let mut facts = Vec::new();
        if let Some(at) = snapshot.as_of {
            facts.push(("fabric_studio.discover.fact_as_of", utc(at)));
        }
        if let Some(name) = warehouse {
            facts.push(("fabric_studio.discover.fact_warehouse", name));
        }
        Picked {
            workspace: inventory
                .and_then(|inv| inv.workspace(&snapshot.key.workspace_id))
                .map(|w| w.display_name.clone())
                .unwrap_or_default(),
            item: snapshot.item(),
            facts,
        }
    }
}
