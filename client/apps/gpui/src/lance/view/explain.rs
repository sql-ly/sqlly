//! "Explain plan" for the Data tab's current page (scan or filtered SQL) and
//! the Search tab's last search. A plan never runs the query; "Explain
//! analyze" is a separate button that runs it once, offered only where the
//! connection supports both explain and the target's read. The evidence is
//! shown as the engine printed it: source, analyze flag and raw sections.

use crate::lance::view_support::{DisabledWhy as _, reason};
use gpui::SharedString;
use sqlly_lance::{
    Capabilities, CapabilityKind, CapabilityState, ExplainTarget, PlanEvidence, PlanSource,
};

use super::*;
use crate::lance::backend::page_explain_target;
use crate::lance::view_support::WholePointSize as _;
use crate::lance::view_support::{action_with_reason, disabled_because};

#[derive(Default)]
pub(super) struct ExplainState {
    pub operation: OperationState,
    /// The tab the shown (or pending) plan belongs to.
    pub section: Option<LanceSection>,
    pub evidence: Option<PlanEvidence>,
    pub error: Option<BackendError>,
}

/// The capability a target's read needs; `Analyze` executes that read.
fn read_capability(target: &ExplainTarget) -> CapabilityKind {
    match target {
        ExplainTarget::Scan(_) => CapabilityKind::BoundedScan,
        ExplainTarget::Sql(_) => CapabilityKind::SqlSelect,
        ExplainTarget::Search(search) => match search.mode {
            sqlly_lance::SearchMode::Exact => CapabilityKind::ExactSearch,
            sqlly_lance::SearchMode::Approximate => CapabilityKind::ApproximateSearch,
        },
    }
}

fn supported(capabilities: &Capabilities, kind: CapabilityKind) -> bool {
    capabilities
        .get(kind)
        .is_some_and(|capability| capability.state == CapabilityState::Supported)
}

/// Whether "Explain analyze" may run `target`: explain and the target's own
/// read must both be supported. Unknown capabilities (unverified managed
/// previews) do not qualify.
pub(super) fn analyze_allowed(capabilities: Option<&Capabilities>, target: &ExplainTarget) -> bool {
    capabilities.is_some_and(|capabilities| {
        supported(capabilities, CapabilityKind::Explain)
            && supported(capabilities, read_capability(target))
    })
}

fn source_key(source: PlanSource) -> &'static str {
    match source {
        PlanSource::LanceScanner => "lance.explain.source_lance_scanner",
        PlanSource::LanceDbQuery => "lance.explain.source_lancedb_query",
        PlanSource::DataFusion => "lance.explain.source_datafusion",
    }
}

/// Catalog keys of the two explain actions, shared by the Search buttons
/// and the Data tab's More menu.
pub(super) const EXPLAIN_PLAN_KEY: &str = "lance.explain.plan_button";
pub(super) const EXPLAIN_ANALYZE_KEY: &str = "lance.explain.analyze_button";

/// What the explain actions can do for a section right now.
#[derive(Debug, Clone, Copy)]
pub(super) struct ExplainAvailability {
    /// A plan request is already running.
    pub busy: bool,
    /// There is a page or last search to explain.
    pub has_target: bool,
    /// The connection supports Explain analyze for it.
    pub analyze_offered: bool,
}

impl LanceTableView {
    /// What "Explain plan" covers on `section`, if anything is there yet.
    fn explain_target(&self, section: LanceSection) -> Option<ExplainTarget> {
        match section {
            LanceSection::Data => Some(page_explain_target(
                &self.page.request(&self.table, self.version),
            )),
            LanceSection::Search => self.last_search_request.clone().map(ExplainTarget::Search),
            _ => None,
        }
    }

    fn capabilities(&self) -> Option<&Capabilities> {
        self.overview
            .as_ref()
            .map(|overview| &overview.capabilities)
    }

    pub(super) fn request_explain(
        &mut self,
        section: LanceSection,
        analyze: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = self.explain_target(section) else {
            return;
        };
        if analyze && !analyze_allowed(self.capabilities(), &target) {
            return;
        }
        let Some((generation, cancellation)) = self.explain.operation.begin() else {
            return;
        };
        self.explain.section = Some(section);
        self.explain.evidence = None;
        self.explain.error = None;
        self.spawn_request(
            generation,
            cancellation,
            move |backend, cancellation| async move {
                backend.explain(target, analyze, cancellation).await
            },
            |this, cx, generation, result| this.apply_explain(generation, result, cx),
            cx,
        );
        cx.notify();
    }

    fn apply_explain(
        &mut self,
        generation: u64,
        result: BackendResult<PlanEvidence>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(evidence) => {
                if self.explain.operation.succeed(generation) {
                    self.explain.evidence = Some(evidence);
                }
            }
            Err(error) => {
                let kind = error.kind;
                if self.explain.operation.fail(generation, kind) {
                    self.explain.error = (kind != LanceErrorKind::Cancelled).then_some(error);
                }
            }
        }
        cx.notify();
    }

    fn close_explain(&mut self, cx: &mut Context<Self>) {
        self.explain.operation.cancel();
        self.explain.section = None;
        self.explain.evidence = None;
        self.explain.error = None;
        cx.notify();
    }

    /// Escape on the table: stops a running plan request and closes its
    /// panel (as Close does), otherwise stops the current section's own
    /// operation. Whether anything was stopped.
    pub(super) fn cancel_on_escape(&mut self, cx: &mut Context<Self>) -> bool {
        if self.explain.operation.is_active() {
            self.close_explain(cx);
            return true;
        }
        // The Search tab's question and record lookups run before the search
        // itself does.
        if self.section == LanceSection::Search
            && (self.question.operation.cancel() | self.question.record_operation.cancel())
        {
            cx.notify();
            return true;
        }
        self.cancel_active_operation(cx)
    }

    /// Whether the explain actions for `section` can run now.
    pub(super) fn explain_availability(&self, section: LanceSection) -> ExplainAvailability {
        let target = self.explain_target(section);
        let busy = self.explain.operation.is_active();
        ExplainAvailability {
            busy,
            has_target: target.is_some(),
            analyze_offered: target
                .as_ref()
                .is_some_and(|target| analyze_allowed(self.capabilities(), target)),
        }
    }

    /// The Explain plan / Explain analyze buttons for `section`, at input
    /// height: they sit beside the Search tab's normal-size fields.
    /// `unavailable` disables both with that reason (hybrid and full-text
    /// searches have no plan to show).
    pub(super) fn render_explain_buttons(
        &self,
        section: LanceSection,
        unavailable: Option<String>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let ExplainAvailability {
            busy,
            has_target,
            analyze_offered: analyze,
        } = self.explain_availability(section);
        let id = |name: &str| SharedString::from(format!("lance-explain-{name}-{section:?}"));
        div()
            .flex()
            .flex_row()
            .gap(px(Theme::scaled(4.0)))
            .child({
                let plan = disabled_because(
                    Button::new(id("plan")),
                    (!busy && !has_target && unavailable.is_none())
                        .then(|| crate::localization::text("lance.explain.needs_search")),
                )
                .disabled_why(reason(busy, "lance.disabled_reason.busy"))
                .label(crate::localization::text(EXPLAIN_PLAN_KEY))
                .on_click(
                    cx.listener(move |this, _, _, cx| this.request_explain(section, false, cx)),
                );
                // A search kind with no plan at all (hybrid) says so beside
                // the button, not only on hover.
                action_with_reason(plan, unavailable.clone())
            })
            .children((analyze && unavailable.is_none()).then(|| {
                Button::new(id("analyze"))
                    .disabled_why(reason(busy, "lance.disabled_reason.busy"))
                    .label(crate::localization::text(EXPLAIN_ANALYZE_KEY))
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.request_explain(section, true, cx)),
                    )
            }))
            .into_any_element()
    }

    /// The plan panel under `section`'s toolbar, while one is open there.
    pub(super) fn render_explain_panel(
        &self,
        section: LanceSection,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.explain.section != Some(section) {
            return None;
        }
        let mut panel = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(4.0)))
            .mx(px(Theme::scaled(12.0)))
            .mb(px(Theme::scaled(4.0)))
            .p(px(Theme::scaled(6.0)))
            .border_1()
            .border_color(Theme::border())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .child(super::super::view_support::section_label(
                                "lance.explain.heading",
                            )),
                    )
                    .child(
                        Button::new(SharedString::from(format!(
                            "lance-explain-close-{section:?}"
                        )))
                        .small_whole()
                        .label(crate::localization::text("lance.explain.close_button"))
                        .on_click(cx.listener(|this, _, _, cx| this.close_explain(cx))),
                    ),
            );
        if self.explain.operation.is_active() {
            return Some(
                panel
                    .child(super::super::view_support::note_text(
                        "lance.explain.running",
                    ))
                    .into_any_element(),
            );
        }
        if let Some(error) = &self.explain.error {
            return Some(
                panel
                    .child(super::super::view_support::error_text(
                        crate::localization::format(
                            "lance.explain.failed",
                            &[("error", &error.display_text())],
                        ),
                    ))
                    .into_any_element(),
            );
        }
        let evidence = self.explain.evidence.as_ref()?;
        panel = panel.child(super::super::view_support::note(
            crate::localization::format(
                if evidence.analyze {
                    "lance.explain.analyzed_summary"
                } else {
                    "lance.explain.plan_only_summary"
                },
                &[(
                    "source",
                    &crate::localization::text(source_key(evidence.source)),
                )],
            ),
        ));
        for section in &evidence.sections {
            panel = panel.child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .text_color(Theme::text_dim())
                    .child(section.plan_type.clone()),
            );
            panel = panel.child(
                div()
                    .id(SharedString::from(format!(
                        "lance-explain-{}",
                        section.plan_type
                    )))
                    .max_h(px(Theme::scaled(200.0)))
                    .overflow_y_scroll()
                    .p(px(Theme::scaled(6.0)))
                    .border_1()
                    .border_color(Theme::border())
                    .font_family(Theme::editor_font_family())
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .children(
                        section
                            .plan
                            .lines()
                            .map(|line| div().whitespace_nowrap().child(line.to_string())),
                    ),
            );
        }
        Some(panel.into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use sqlly_lance::{ScanRequest, SearchMode, SearchRequest};

    use super::*;
    use crate::lance::view::paging::DataPageState;

    fn capabilities(entries: serde_json::Value) -> Capabilities {
        serde_json::from_value(serde_json::json!({
            "backend": "embedded_lance_db",
            "sdk": {"arrow": "a", "datafusion": "d", "lance": "l", "lancedb": "ldb"},
            "entries": entries,
        }))
        .expect("capabilities fixture")
    }

    #[test]
    fn analyze_needs_explain_and_the_targets_read() {
        let scan = ExplainTarget::Scan(ScanRequest::new("items"));
        assert!(!analyze_allowed(None, &scan), "no capabilities yet");
        let both = capabilities(serde_json::json!({
            "explain": {"state": "supported", "reason": null},
            "bounded_scan": {"state": "supported", "reason": null},
            "approximate_search": {"state": "unknown", "reason": "preview"}
        }));
        assert!(analyze_allowed(Some(&both), &scan));
        let search = SearchRequest::new("items", "vec", vec![0.0, 1.0]);
        let ann = ExplainTarget::Search(SearchRequest {
            mode: SearchMode::Approximate,
            ..search.clone()
        });
        assert!(
            !analyze_allowed(Some(&both), &ann),
            "unknown is not supported"
        );
        let exact = ExplainTarget::Search(SearchRequest {
            mode: SearchMode::Exact,
            ..search
        });
        assert_eq!(read_capability(&exact), CapabilityKind::ExactSearch);
        let no_explain = capabilities(serde_json::json!({
            "bounded_scan": {"state": "supported", "reason": null}
        }));
        assert!(!analyze_allowed(Some(&no_explain), &scan));
    }

    #[test]
    fn page_targets_use_sql_only_when_filtered_ordered_or_keyed() {
        let mut page = DataPageState::default();
        let plain = page_explain_target(&page.request("items", Some(3)));
        assert!(matches!(&plain, ExplainTarget::Scan(scan) if scan.version == Some(3)));
        page.filter = Some("x > 1".into());
        let filtered = page_explain_target(&page.request("items", None));
        assert!(matches!(&filtered, ExplainTarget::Sql(sql) if sql.sql.contains("(x > 1)")));
    }
}
