//! Reading capacities, prices, limits and events, and keeping what the next
//! start needs.

#[cfg(not(target_arch = "wasm32"))]
use sqlly_ai::outbound::{Client, Feature, error_text};

use super::*;

fn table_of(set: ToolQuerySet, row_cap: usize) -> Table {
    let full = set.rows.len() >= row_cap;
    let mut table = Table::new(
        set.columns.into_iter().map(|c| c.name).collect(),
        set.rows
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|cell| match cell {
                        CellValue::Null | CellValue::Bytes(_) => String::new(),
                        CellValue::Bool(b) => b.to_string(),
                        CellValue::I64(n) => n.to_string(),
                        CellValue::F64(n) => n.to_string(),
                        CellValue::String(s) => s,
                    })
                    .collect()
            })
            .collect(),
    );
    table.complete = !full;
    table
}

/// Price lists kept on this computer, one per region and currency.
pub(super) fn saved_prices() -> Vec<RetailPrices> {
    load_text(StorageArea::Data, PRICES_FILE)
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

#[cfg(not(target_arch = "wasm32"))]
fn save_prices(new: &RetailPrices) {
    let mut all = saved_prices();
    all.retain(|p| p.region != new.region || p.currency != new.currency);
    all.push(new.clone());
    if let Ok(text) = serde_json::to_string(&all) {
        // Losing the copy only costs the comparison with the next read.
        let _ = store_text(StorageArea::Data, PRICES_FILE, &text);
    }
}

/// Reads the public price list. It holds no token and follows no redirect.
#[cfg(not(target_arch = "wasm32"))]
struct PriceFetch(Client);

#[cfg(not(target_arch = "wasm32"))]
impl PriceFetch {
    fn new() -> Result<Self, String> {
        Client::new(Feature::CloudDiscovery, |builder| {
            builder
                .timeout(Duration::from_secs(30))
                .redirect(reqwest::redirect::Policy::none())
        })
        .map(Self)
        .map_err(|e| e.to_string())
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[async_trait::async_trait(?Send)]
impl sqlly_fabric::capacity::retail::PublicFetch for PriceFetch {
    async fn get(&self, url: &str) -> Result<sqlly_fabric::rest::HttpReply, String> {
        let reply = self.0.get(url).send().await.map_err(|e| error_text(&e))?;
        let status = reply.status().as_u16();
        let headers = reply
            .headers()
            .iter()
            .filter_map(|(k, v)| Some((k.as_str().to_string(), v.to_str().ok()?.to_string())))
            .collect();
        let body = reply.text().await.map_err(|e| e.to_string())?;
        Ok(sqlly_fabric::rest::HttpReply {
            status,
            headers,
            body,
        })
    }
}

impl FabricStudioView {
    pub(super) fn load_sample_capacity(&mut self) {
        let now = Utc::now();
        let state = &mut self.panels.capacity;
        let list = sample::capacities();
        state.selected = list.first().map(|c| c.id.clone());
        if let Some(id) = &state.selected {
            state
                .overage
                .insert(id.clone(), Load::Ready(sample::overage()));
        }
        state.capacities = Load::Ready(list);
        state.windows = Some(ParsedWindows {
            windows: sample::windows(now),
            skipped: 0,
        });
        state.states = sample::states(now)
            .into_iter()
            .map(|s| (s.capacity_id.clone(), s))
            .collect();
        state.usage = Some(ParsedUsage {
            usage: sample::usage(now),
            skipped: 0,
        });
        state.selects_dirty = true;
    }

    pub(in crate::fabric_studio::panels) fn reload_capacity(&mut self, cx: &mut Context<Self>) {
        if !self.is_live() {
            self.panels.capacity.capacities = Load::NotLoaded;
            cx.notify();
            return;
        }
        if self.panels.capacity.capacities.is_loading() {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.panels.capacity.capacities = Load::Loading;
            self.panels.capacity.overage.clear();
            cx.notify();
            self.with_token(
                Op::Panel(Section::Capacity),
                cx,
                async move |live, _progress| {
                    let client = live.client();
                    client.list_capacities().await
                },
                |this, result, cx| {
                    let state = &mut this.panels.capacity;
                    state.capacities = match result {
                        Ok(Ok(listing)) => {
                            state.complete = listing.complete;
                            let known = state
                                .selected
                                .as_ref()
                                .is_some_and(|id| listing.items.iter().any(|c| c.id == *id));
                            if !known {
                                state.selected = listing
                                    .items
                                    .iter()
                                    .find(|c| sku::f_sku_units(&c.sku).is_some())
                                    .or(listing.items.first())
                                    .map(|c| c.id.clone());
                            }
                            Load::Ready(listing.items)
                        }
                        Ok(Err(e)) => Load::Failed(Failure::Api(e)),
                        Err(f) => Load::Failed(f),
                    };
                    state.selects_dirty = true;
                    this.load_capacity_prices(cx);
                    this.load_overage(cx);
                    cx.notify();
                },
            );
        }
    }

    pub(super) fn select_capacity(&mut self, label: String, cx: &mut Context<Self>) {
        let state = &mut self.panels.capacity;
        let Some(all) = state.capacities.ready() else {
            return;
        };
        let found = all
            .iter()
            .find(|c| capacity_label(c, all) == label)
            .map(|c| c.id.clone());
        if found.is_some() {
            state.selected = found;
        }
        self.load_overage(cx);
        cx.notify();
    }

    /// Reads the selected capacity's overage setting once.
    pub(super) fn load_overage(&mut self, cx: &mut Context<Self>) {
        if !self.is_live() {
            return;
        }
        let Some(id) = self.panels.capacity.selected.clone() else {
            return;
        };
        if matches!(
            self.panels.capacity.overage.get(&id),
            Some(Load::Loading | Load::Ready(_))
        ) {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.panels
                .capacity
                .overage
                .insert(id.clone(), Load::Loading);
            let wanted = id.clone();
            self.with_token(
                Op::Plain,
                cx,
                async move |live, _progress| {
                    let client = live.client();
                    client.get_overage_config(&wanted).await
                },
                move |this, result, cx| {
                    let load = match result {
                        Ok(Ok(config)) => Load::Ready(config),
                        Ok(Err(e)) => Load::Failed(Failure::Api(e)),
                        Err(f) => Load::Failed(f),
                    };
                    this.panels.capacity.overage.insert(id, load);
                    cx.notify();
                },
            );
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (id, cx);
        }
    }

    pub(super) fn currency(&self, cx: &App) -> String {
        typed_text(&self.panels.capacity.fields.currency, cx)
            .unwrap_or_else(|| "USD".to_string())
            .to_ascii_uppercase()
    }

    /// Reads the Azure price list for every region that has an F SKU, one
    /// after the other: the service refuses quick repeats.
    pub(super) fn load_capacity_prices(&mut self, cx: &mut Context<Self>) {
        if !self.is_live() {
            return;
        }
        let currency = self.currency(cx);
        let state = &mut self.panels.capacity;
        let mut regions: Vec<String> = state
            .capacities
            .ready()
            .into_iter()
            .flatten()
            .filter(|c| sku::f_sku_units(&c.sku).is_some())
            .map(|c| sku::arm_region(&c.region))
            .collect();
        regions.sort();
        regions.dedup();
        let saved = saved_prices();
        for region in &regions {
            let entry = state.prices.entry(region.clone()).or_default();
            if entry.prices.as_ref().is_none_or(|p| p.currency != currency) {
                entry.prices = saved
                    .iter()
                    .find(|p| p.region == *region && p.currency == currency)
                    .cloned();
                entry.changes.clear();
                entry.compared = false;
            }
            entry.loading = true;
            entry.wanted = currency.clone();
            entry.error = None;
        }
        cx.notify();
        #[cfg(not(target_arch = "wasm32"))]
        cx.spawn(async move |this, cx| {
            for (i, region) in regions.into_iter().enumerate() {
                if i > 0 {
                    cx.background_executor().timer(Duration::from_secs(2)).await;
                }
                let (wanted, money) = (region.clone(), currency.clone());
                let asked = money.clone();
                let result = cx
                    .background_executor()
                    .spawn(async move {
                        crate::tokio_handle().block_on(async move {
                            let fetch = PriceFetch::new().map_err(PriceError::Failed)?;
                            sqlly_fabric::capacity::retail::fetch_prices(
                                &fetch,
                                &wanted,
                                &asked,
                                Utc::now(),
                            )
                            .await
                        })
                    })
                    .await;
                let alive = this.update(cx, |this, cx| {
                    this.apply_region_price(region, &money, result);
                    cx.notify();
                });
                if alive.is_err() {
                    return;
                }
            }
        })
        .detach();
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn apply_region_price(
        &mut self,
        region: String,
        currency: &str,
        result: Result<RetailPrices, PriceError>,
    ) {
        let entry = self.panels.capacity.prices.entry(region).or_default();
        if entry.wanted != currency {
            return;
        }
        entry.loading = false;
        match result {
            Ok(new) => {
                if let Some(old) = &entry.prices {
                    let found = sqlly_fabric::capacity::advisory::price_changes(old, &new);
                    // A second read the same day finds nothing new and must
                    // not hide what the first one found.
                    if !found.is_empty() {
                        entry.changes = found;
                    }
                    entry.compared = true;
                }
                save_prices(&new);
                entry.prices = Some(new);
                entry.error = None;
            }
            Err(e) => entry.error = Some(e),
        }
    }

    /// The event source used last time, when this tenant still has it.
    pub(super) fn restore_event_source(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_live() {
            return;
        }
        let Some(saved) = load_text(StorageArea::Data, SOURCE_FILE)
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        else {
            return;
        };
        let text = |k: &str| {
            saved
                .get(k)
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string()
        };
        let (workspace, item) = (text("workspace"), text("item"));
        let state = &mut self.panels.capacity;
        let Some((_, key)) = state
            .sources
            .iter()
            .find(|(_, k)| k.workspace_id == workspace && k.item_id == item)
        else {
            return;
        };
        state.source = Some(key.clone());
        for (field, value) in [
            (&state.fields.events_table, text("events_table")),
            (&state.fields.usage_table, text("usage_table")),
        ] {
            field.update(cx, |input, cx| input.set_value(value, window, cx));
        }
    }

    fn remember_event_source(&self, cx: &App) {
        let state = &self.panels.capacity;
        let Some(key) = &state.source else {
            return;
        };
        let value = serde_json::json!({
            "workspace": key.workspace_id,
            "item": key.item_id,
            "events_table": typed_text(&state.fields.events_table, cx).unwrap_or_default(),
            "usage_table": typed_text(&state.fields.usage_table, cx).unwrap_or_default(),
        });
        // Only a convenience for the next start.
        let _ = store_text(StorageArea::Data, SOURCE_FILE, &value.to_string());
    }

    // ---- events ---------------------------------------------------------------

    /// The KQL of a read, or `None` until its table is named.
    pub(super) fn capacity_kql(&self, read: Read, cx: &App) -> Option<String> {
        let fields = &self.panels.capacity.fields;
        match read {
            Read::Windows => Some(kql::summary_windows(
                &typed_text(&fields.events_table, cx)?,
                None,
                EVENT_HOURS,
            )),
            Read::States => Some(kql::latest_states(&typed_text(&fields.events_table, cx)?)),
            Read::Usage => Some(kql::usage(
                &typed_text(&fields.usage_table, cx)?,
                self.panels.capacity.selected.as_deref(),
                USAGE_DAYS * 24,
            )),
        }
    }

    pub(super) fn read_events(&mut self, cx: &mut Context<Self>) {
        self.run_capacity_kql(Read::Windows, cx);
        self.run_capacity_kql(Read::States, cx);
    }

    pub(super) fn run_capacity_kql(&mut self, read: Read, cx: &mut Context<Self>) {
        let (Some(key), Some(sql)) = (
            self.panels.capacity.source.clone(),
            self.capacity_kql(read, cx),
        ) else {
            return;
        };
        if self.panels.capacity.reading(read) {
            return;
        }
        self.remember_event_source(cx);
        let state = &mut self.panels.capacity;
        let capacity = state.selected.clone().filter(|_| read == Read::Usage);
        state.next_request += 1;
        let request = state.next_request;
        state.reads.insert(
            read,
            Reading {
                request,
                running: true,
                error: None,
                capacity,
            },
        );
        let generation = self.generation;
        self.resolve_endpoint(key.clone(), cx, move |this, cx| {
            match this.kusto_endpoint_connection(&key) {
                Some(conn) => cx.emit(FabricStudioEvent::RunPanelQuery {
                    section: Section::Capacity,
                    request,
                    generation,
                    conn,
                    sql,
                    row_cap: kql::MAX_ROWS as usize,
                }),
                None => this.apply_capacity_query(
                    request,
                    Err(t("fabric_studio.capacity.source_unreachable")),
                    cx,
                ),
            }
        });
        cx.notify();
    }

    pub(super) fn open_capacity_kql(&mut self, read: Read, cx: &mut Context<Self>) {
        if let (Some(key), Some(kql)) = (
            self.panels.capacity.source.clone(),
            self.capacity_kql(read, cx),
        ) {
            self.remember_event_source(cx);
            self.endpoint_action(key, EndpointAction::OpenKql(kql), cx);
        }
    }

    pub(in crate::fabric_studio::panels) fn apply_capacity_query(
        &mut self,
        request: u64,
        result: PanelQueryResult,
        cx: &mut Context<Self>,
    ) {
        let Some(read) = self
            .panels
            .capacity
            .reads
            .iter()
            .find(|(_, r)| r.running && r.request == request)
            .map(|(read, _)| *read)
        else {
            return;
        };
        let outcome = result
            .and_then(|set| self.take_capacity_rows(read, &table_of(set, kql::MAX_ROWS as usize)));
        if read == Read::Windows
            && outcome.is_ok()
            && let Some(parsed) = &self.panels.capacity.windows
        {
            let samples = alert_samples::capacity_use(
                &parsed.windows,
                &self.panels.capacity.states,
                Utc::now(),
            );
            self.push_read_samples(&samples, cx);
        }
        if let Some(r) = self.panels.capacity.reads.get_mut(&read) {
            r.running = false;
            r.error = outcome.err();
        }
        cx.notify();
    }

    fn take_capacity_rows(&mut self, read: Read, table: &Table) -> Result<(), String> {
        let missing = |column: String| {
            tf(
                "fabric_studio.capacity.missing_column",
                &[("column", column.as_str())],
            )
        };
        match read {
            Read::Windows => {
                self.panels.capacity.windows = Some(health::parse_windows(table).map_err(missing)?);
                self.panels.capacity.windows_complete = table.complete;
            }
            Read::States => {
                self.panels.capacity.states = health::parse_states(table).map_err(missing)?;
            }
            Read::Usage => {
                let parsed = chargeback::parse_usage(table).map_err(missing)?;
                self.note_restated(&parsed, table.complete);
                self.panels.capacity.usage_complete = table.complete;
                let state = &mut self.panels.capacity;
                state.usage = Some(parsed);
                state.usage_capacity = state
                    .reads
                    .get(&Read::Usage)
                    .and_then(|r| r.capacity.clone());
            }
        }
        Ok(())
    }

    /// Compares each closed day with the figure read before, then keeps the
    /// new ones. A cut-off read is not compared: its days are too small.
    fn note_restated(&mut self, parsed: &ParsedUsage, complete: bool) {
        self.panels.capacity.restated.clear();
        // The rows name their capacity; the selection may have moved on
        // while the query ran.
        let Some(id) = parsed
            .usage
            .first()
            .map(|u| u.capacity_id.to_ascii_lowercase())
            .filter(|id| complete && !id.is_empty())
        else {
            return;
        };
        let days = chargeback::daily_totals(&parsed.usage);
        if days.is_empty() {
            return;
        }
        let mut all: BTreeMap<String, BTreeMap<chrono::NaiveDate, f64>> =
            load_text(StorageArea::Data, USAGE_FILE)
                .and_then(|text| serde_json::from_str(&text).ok())
                .unwrap_or_default();
        self.panels.capacity.restated = all
            .get(&id)
            .map(|before| chargeback::restated_days(before, &days, Utc::now()))
            .unwrap_or_default();
        all.insert(id, days);
        if let Ok(text) = serde_json::to_string(&all) {
            // Losing it only costs the comparison with the next read.
            let _ = store_text(StorageArea::Data, USAGE_FILE, &text);
        }
    }

    /// Reads usage from text copied out of the Fabric Chargeback app or a
    /// CSV file. It stays on this computer.
    pub(super) fn paste_usage(&mut self, cx: &mut Context<Self>) {
        let text = cx.read_from_clipboard().and_then(|item| item.text());
        let outcome = match text {
            Some(text) if !text.trim().is_empty() => {
                let table = Table::parse(&text);
                chargeback::parse_usage(&table)
                    .map_err(|column| {
                        tf(
                            "fabric_studio.capacity.missing_column",
                            &[("column", column.as_str())],
                        )
                    })
                    .map(|parsed| (parsed, table.complete))
            }
            _ => Err(t("fabric_studio.capacity.clipboard_empty")),
        };
        let state = &mut self.panels.capacity;
        let error = match outcome {
            Ok((parsed, complete)) => {
                state.usage = Some(parsed);
                state.usage_complete = complete;
                state.usage_capacity = None;
                state.restated.clear();
                None
            }
            Err(e) => Some(e),
        };
        // A query still running must not replace what was just pasted.
        state.reads.insert(
            Read::Usage,
            Reading {
                error,
                ..Reading::default()
            },
        );
        cx.notify();
    }

    /// Reads the newest events every 30 seconds while the overview is open.
    pub(super) fn set_capacity_feed(&mut self, on: bool, cx: &mut Context<Self>) {
        self.panels.capacity.feed = on.then(|| {
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(FEED_EVERY).await;
                    let alive = this.update(cx, |this, cx| {
                        if this.state.section == Section::Capacity
                            && this.panels.capacity.view == View::Overview
                        {
                            this.read_events(cx);
                        }
                    });
                    if alive.is_err() {
                        return;
                    }
                }
            })
        });
        if on {
            self.read_events(cx);
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_result_is_marked_as_cut_off() {
        let set = |rows: usize| ToolQuerySet {
            columns: vec![sqlly_core::ResultColumn {
                name: "a".into(),
                data_type: "real".into(),
                nullable: true,
            }],
            rows: vec![vec![CellValue::F64(1.5)]; rows],
        };
        let table = table_of(set(2), 3);
        assert!(table.complete);
        assert_eq!(table.rows[0], ["1.5"]);
        assert!(!table_of(set(3), 3).complete);
    }
}
