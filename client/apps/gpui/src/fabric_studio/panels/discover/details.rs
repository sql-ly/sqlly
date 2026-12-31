//! The picked item: its facts, endpoints and connection, and the connection check.

use super::*;

impl FabricStudioView {
    pub(super) fn render_details(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let picked = self.panels.discover.picked.clone()?;
        let panel = &self.panels.discover;
        let key = picked.item.key.clone();
        let kind = endpoint_kind(&picked.item.item_type);
        let live = matches!(self.state.mode, Mode::Live { .. });
        let connecting = panel.connecting.as_ref() == Some(&key);
        let support = write_support(&picked.item.item_type);
        let endpoints = panel.endpoints.get(&key);
        let link = sqlly_item_link(&key);
        let portal = sqlly_fabric::portal_workspace_url(&key.workspace_id);

        let mut actions = div().flex().flex_row().flex_wrap().gap(s(8.0)).py(s(8.0));
        if kind.is_some() {
            let entry = picked.clone();
            actions =
                actions.child(
                    primary_button(
                        Button::new("fabric-discover-connect").small(),
                        !live || connecting,
                    )
                    .label(t(if connecting {
                        "fabric_studio.discover.connecting"
                    } else {
                        "fabric_studio.discover.connect"
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.connect_picked(entry.clone(), false, cx)
                    })),
                );
        }
        // Only warehouse hosts have a documented private link form.
        if kind == Some(EndpointKind::Sql) && picked.item.item_type != ItemType::SqlDatabase {
            let entry = picked.clone();
            actions = actions.child(
                Button::new("fabric-discover-connect-private")
                    .small()
                    .outline()
                    .disabled(!live || connecting)
                    .label(t("fabric_studio.discover.connect_private"))
                    .tooltip(t("fabric_studio.discover.connect_private_tooltip"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.connect_picked(entry.clone(), true, cx)
                    })),
            );
        }
        let endpoint_key = key.clone();
        actions = actions
            .child(
                Button::new("fabric-discover-endpoints")
                    .small()
                    .outline()
                    .disabled(endpoints.is_some_and(Load::is_loading))
                    .label(t("fabric_studio.discover.show_endpoints"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.load_item_endpoints(endpoint_key.clone(), cx)
                    })),
            )
            .child(
                Button::new("fabric-discover-copy-link")
                    .small()
                    .outline()
                    .label(t("fabric_studio.discover.copy_link"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.copy(link.clone(), "fabric_studio.notices.copied", cx)
                    })),
            )
            .child(
                Button::new("fabric-discover-portal")
                    .small()
                    .outline()
                    .label(t("fabric_studio.discover.open_portal"))
                    .on_click(move |_, _, cx| cx.open_url(&portal)),
            );

        let facts: Vec<_> = picked
            .facts
            .iter()
            .map(|(label, value)| {
                self.fact_row_layout(t(label), value.clone(), false, None, true, cx)
            })
            .collect();
        let problem = panel
            .connect_problem
            .as_ref()
            .filter(|(k, _)| *k == key)
            .map(|(_, text)| line(text.clone(), Theme::error()));
        Some(
            div()
                .id("fabric-discover-details")
                .w(s(380.0))
                .flex_none()
                .overflow_y_scroll()
                .border_l_1()
                .border_color(Theme::border())
                .px(s(16.0))
                .py(s(8.0))
                .child(heading(picked.item.display_name.clone()))
                .child(line(
                    item_type_label(&picked.item.item_type),
                    Theme::text_dim(),
                ))
                .child(self.fact_row_layout(
                    t("fabric_studio.discover.fact_workspace"),
                    picked.workspace.clone(),
                    false,
                    None,
                    true,
                    cx,
                ))
                .children(facts)
                .children(support.map(|w| line(write_support_text(w), Theme::text())))
                .when(kind.is_none(), |d| {
                    d.child(line(
                        t("fabric_studio.discover.not_connectable"),
                        Theme::text_dim(),
                    ))
                })
                .when(self.state.is_sample() && kind.is_some(), |d| {
                    d.child(line(
                        t("fabric_studio.discover.sample_no_connect"),
                        Theme::text_dim(),
                    ))
                })
                .child(actions)
                .children(problem)
                .children(endpoints.map(|load| self.render_item_endpoints(&key, load, cx)))
                .into_any_element(),
        )
    }

    /// Reads the item's address and opens a query tab on it. The item may
    /// be outside the loaded workspaces, so this does not use the
    /// inventory's endpoint cache.
    pub(super) fn connect_picked(&mut self, picked: Picked, private: bool, cx: &mut Context<Self>) {
        let key = picked.item.key.clone();
        self.panels.discover.connecting = Some(key.clone());
        self.panels.discover.connect_problem = None;
        cx.notify();
        #[cfg(not(target_arch = "wasm32"))]
        {
            let item = picked.item.clone();
            self.with_token(
                Op::Plain,
                cx,
                async move |live, _progress| live.client().get_endpoint(&item).await,
                move |this, result, cx| {
                    this.panels.discover.connecting = None;
                    let outcome = match flatten(result) {
                        Load::Ready(lookup) => this.open_picked(&picked, lookup, private, cx),
                        Load::Failed(f) => {
                            let (title, body) = failure_text(&f);
                            Err(format!("{title} {body}"))
                        }
                        Load::Loading | Load::NotLoaded => Ok(()),
                    };
                    if let Err(text) = outcome {
                        this.panels.discover.connect_problem = Some((key, text));
                    }
                    cx.notify();
                },
            );
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (key, private);
            self.panels.discover.connecting = None;
        }
    }

    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(super) fn open_picked(
        &mut self,
        picked: &Picked,
        lookup: EndpointLookup,
        private: bool,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        // The account the workspaces were loaded with, whatever the dropdown
        // shows by now.
        let Some(account) = self.live_account.clone() else {
            return Ok(());
        };
        let known = self
            .state
            .inventory
            .ready()
            .and_then(|inv| inv.workspace(&picked.item.key.workspace_id))
            .cloned();
        let workspace = known.unwrap_or_else(|| Workspace {
            id: picked.item.key.workspace_id.clone(),
            display_name: picked.workspace.clone(),
            description: None,
            capacity_id: None,
            // A Prod workspace found by search must get a Production
            // connection too.
            environment: environment_from_name(&picked.workspace),
        });
        match lookup {
            EndpointLookup::Sql(endpoint) => {
                let mut spec = sqlly_fabric::endpoint::connection_spec(
                    &picked.item,
                    Some(&workspace),
                    &endpoint,
                );
                if private {
                    spec.host = private_warehouse_host(&spec.host, &workspace.id)
                        .ok_or_else(|| t("fabric_studio.discover.no_private_host"))?;
                }
                cx.emit(FabricStudioEvent::OpenEndpointSql {
                    conn: EndpointConnection { spec, account },
                    sql: None,
                });
                Ok(())
            }
            EndpointLookup::Kusto(endpoint) => {
                let spec = sqlly_fabric::endpoint::kusto_connection_spec(
                    &picked.item,
                    Some(&workspace),
                    &endpoint,
                );
                cx.emit(FabricStudioEvent::OpenEndpointKql {
                    conn: EndpointConnection { spec, account },
                    kql: None,
                });
                Ok(())
            }
            _ => Err(t("fabric_studio.discover.endpoint_not_ready")),
        }
    }

    pub(super) fn load_item_endpoints(&mut self, key: ResourceKey, cx: &mut Context<Self>) {
        if self.state.is_sample() {
            let load = self
                .state
                .inventory
                .ready()
                .and_then(|inv| sample::sample_item_endpoints(inv, &key))
                .map_or(Load::Failed(Failure::NotSupported), Load::Ready);
            self.panels.discover.endpoints.insert(key, load);
            cx.notify();
            return;
        }
        self.panels
            .discover
            .endpoints
            .insert(key.clone(), Load::Loading);
        cx.notify();
        #[cfg(not(target_arch = "wasm32"))]
        {
            use sqlly_fabric::discover::onelake_endpoints::get_item_endpoints;
            use sqlly_fabric::plane::Plane;
            let asked = key.clone();
            self.with_token_for_scope(
                Plane::OneLake.scope(),
                Op::Plain,
                cx,
                async move |live, _progress| {
                    get_item_endpoints(live.client_for(Plane::OneLake), &asked).await
                },
                move |this, result, cx| {
                    this.panels.discover.endpoints.insert(key, flatten(result));
                    cx.notify();
                },
            );
        }
    }

    pub(super) fn render_item_endpoints(
        &self,
        key: &ResourceKey,
        load: &Load<ItemEndpoints>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let found = match load {
            Load::NotLoaded => return div().into_any_element(),
            Load::Loading => {
                return line(
                    t("fabric_studio.discover.endpoints_loading"),
                    Theme::text_dim(),
                )
                .into_any_element();
            }
            Load::Failed(f) => {
                let (title, body) = failure_text(f);
                return div()
                    .child(line(title, Theme::text()))
                    .child(line(body, Theme::text_dim()))
                    .into_any_element();
            }
            Load::Ready(found) => found,
        };
        let mut out = div().child(heading(t("fabric_studio.discover.endpoints_title")));
        if found.engines.is_empty() {
            out = out.child(line(
                t("fabric_studio.discover.endpoints_none"),
                Theme::text_dim(),
            ));
        }
        if let Some(sql) = found.sql() {
            let text = ado_net_string(&sql.host, sql.port, &sql.database);
            out = out.child(
                // Its own row, or the column stretches it.
                div().flex().child(
                    Button::new("fabric-discover-copy-string")
                        .small()
                        .outline()
                        .label(t("fabric_studio.discover.copy_connection_string"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.copy(text.clone(), "fabric_studio.notices.copied", cx)
                        })),
                ),
            );
            if let Some(host) = private_warehouse_host(&sql.host, &key.workspace_id) {
                out = out.child(self.fact_row_layout(
                    t("fabric_studio.discover.fact_private_sql"),
                    host,
                    true,
                    Some("fabric-discover-copy-private-sql"),
                    true,
                    cx,
                ));
            }
        }
        let mut index = 0usize;
        for engine in &found.engines {
            let title = if engine.recommended {
                tf(
                    "fabric_studio.discover.engine_recommended",
                    &[("engine", engine.name.as_str())],
                )
            } else {
                engine.name.clone()
            };
            out = out.child(heading(title)).children(
                engine
                    .description
                    .clone()
                    .map(|d| line(d, Theme::text_dim())),
            );
            for endpoint in engine.endpoints.iter().chain(&engine.mcp_servers) {
                let address = endpoint.address.clone();
                let audience = endpoint.audience.as_ref().map(|audience| {
                    line(
                        tf(
                            "fabric_studio.discover.token_for",
                            &[("audience", audience.as_str())],
                        ),
                        Theme::text_dim(),
                    )
                });
                out = out
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(s(4.0))
                            .child(line(endpoint.kind.clone(), Theme::text_dim()))
                            .child(
                                Button::new(("fabric-discover-copy-endpoint", index))
                                    .xsmall()
                                    .ghost()
                                    .icon(Icon::empty().path(AppIcon::Copy.path()))
                                    .tooltip(t("fabric_studio.inspector.copy_tooltip"))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.copy(
                                            address.clone(),
                                            "fabric_studio.notices.copied",
                                            cx,
                                        )
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .font_family(mono())
                            .text_color(Theme::text())
                            .child(endpoint.address.clone()),
                    )
                    .children(audience);
                index += 1;
            }
        }
        out.into_any_element()
    }

    // Check a connection

    /// What a pasted connection string, server name or error says. Nothing
    /// is sent anywhere.
    pub(super) fn render_check(&self, cx: &mut Context<Self>) -> AnyElement {
        let input = &self.panels.discover.check_input;
        let text = input.read(cx).value().trim().to_string();
        let mut out = div()
            .id("fabric-discover-check")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(s(16.0))
            .py(s(8.0))
            .child(line(
                t("fabric_studio.discover.check_intro"),
                Theme::text_dim(),
            ))
            .child(div().max_w(s(720.0)).child(Textarea::new(input)));
        if text.is_empty() {
            return out.into_any_element();
        }
        if !looks_like_connection_string(&text) {
            let causes = diagnose(&text);
            if causes.is_empty() {
                out = out.child(line(
                    t("fabric_studio.discover.check_unknown"),
                    Theme::text(),
                ));
            }
            return out
                .children(causes.iter().map(|c| line(cause_text(c), Theme::text())))
                .into_any_element();
        }
        let checked = check_string(&text);
        if let Some(host) = &checked.host {
            out = out.child(self.fact_row(
                t("fabric_studio.discover.fact_server"),
                host_kind_text(host.kind),
                false,
                None,
                cx,
            ));
            if host.private_link {
                out = out.child(line(
                    t("fabric_studio.discover.check_private_link"),
                    Theme::text(),
                ));
            }
        }
        if let Some(database) = checked.database.clone() {
            out = out.child(self.fact_row(
                t("fabric_studio.discover.fact_database"),
                database,
                false,
                None,
                cx,
            ));
        }
        if checked.notes.is_empty() {
            out = out.child(line(t("fabric_studio.discover.check_ok"), Theme::text()));
        }
        let cleaned = checked.cleaned.clone();
        out.children(
            checked
                .notes
                .iter()
                .map(|n| line(note_text(n), Theme::text())),
        )
        .when(cleaned != text, |d| {
            d.child(heading(t("fabric_studio.discover.check_cleaned")))
                .child(
                    div()
                        .font_family(mono())
                        .text_color(Theme::text())
                        .child(cleaned.clone()),
                )
                .child(
                    // Its own row, or the column stretches it.
                    div().flex().child(
                        Button::new("fabric-discover-copy-cleaned")
                            .small()
                            .outline()
                            .label(t("fabric_studio.discover.copy_connection_string"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.copy(cleaned.clone(), "fabric_studio.notices.copied", cx)
                            })),
                    ),
                )
        })
        .into_any_element()
    }
}
