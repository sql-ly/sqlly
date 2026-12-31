//! Every best-practice finding of a model, with a jump to its line.

use sqlly_fabric::bpa::{BpaFinding, BpaSeverity, bpa_to_csv, bpa_to_markdown, run_bpa};
use sqlly_fabric::tmdl_explorer::parse_semantic_model;

use super::*;

fn severity_glyph(severity: BpaSeverity) -> Icon {
    match severity {
        BpaSeverity::Error => glyph(IconName::CircleX, Theme::error()),
        BpaSeverity::Warning => glyph(IconName::TriangleAlert, Theme::warning()),
        BpaSeverity::Info => icon(AppIcon::Info, Theme::text_dim()),
    }
}

impl FabricStudioView {
    fn copy_model_checks(&mut self, markdown: bool, cx: &mut Context<Self>) {
        let Some((_, report)) = self.panels.models.checked.as_ref() else {
            return;
        };
        let text = if markdown {
            bpa_to_markdown(report)
        } else {
            bpa_to_csv(report)
        };
        self.copy(text, "fabric_studio.notices.copied", cx);
    }

    /// The findings of `def`, checked once per definition.
    fn checked_model(&mut self, def: &Arc<DecodedDefinition>) -> Rc<BpaReport> {
        if let Some((held, report)) = &self.panels.models.checked
            && Arc::ptr_eq(held, def)
        {
            return report.clone();
        }
        let report = Rc::new(run_bpa(&parse_semantic_model(def)));
        self.panels.models.checked = Some((def.clone(), report.clone()));
        report
    }

    pub(super) fn render_model_checks(
        &mut self,
        model: &Item,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let start = primary_button(
            Button::new("fabric-models-check")
                .small()
                .label(t("fabric_studio.models.run_checks"))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.load_definition_if_needed(cx);
                    cx.notify();
                })),
            false,
        );
        let def = match self.model_definition(
            &model.key,
            t("fabric_studio.models.checks_title"),
            t("fabric_studio.models.checks_body"),
            start,
            cx,
        ) {
            Ok(def) => def,
            Err(instead) => return instead,
        };
        let report = self.checked_model(&def);
        if report.tables_checked == 0 {
            // Nothing was read, which is not the same as nothing found.
            return self.render_center_state(
                ICON,
                t("fabric_studio.models.checks_no_tables"),
                String::new(),
                None,
            );
        }
        let summary = tf(
            "fabric_studio.models.checks_summary",
            &[
                ("errors", report.error_count),
                ("warnings", report.warning_count),
                ("notes", report.info_count),
                ("tables", report.tables_checked),
                ("measures", report.measures_checked),
            ],
        );
        let copy =
            |id: &'static str, label: &str, markdown: bool, cx: &mut Context<Self>| {
                Button::new(id).small().outline().label(t(label)).on_click(
                    cx.listener(move |this, _, _, cx| this.copy_model_checks(markdown, cx)),
                )
            };
        let top = tab_top().child(
            button_row()
                .child(dim_line(summary))
                .child(div().flex_1())
                .child(copy(
                    "fabric-models-checks-csv",
                    "fabric_studio.health.copy_csv",
                    false,
                    cx,
                ))
                .child(copy(
                    "fabric-models-checks-md",
                    "fabric_studio.health.copy_markdown",
                    true,
                    cx,
                )),
        );
        if report.findings.is_empty() {
            return tab_page(
                top,
                self.render_pane_empty(t("fabric_studio.models.checks_none"), String::new()),
            );
        }
        let list = &self.panels.models.checks_list;
        list.sync(
            (model.key.clone(), self.generation),
            (0..report.findings.len()).collect(),
        );
        let rows = gpui::list(
            list.state(),
            cx.processor(
                move |_this, ix: usize, _window, cx| match report.findings.get(ix) {
                    Some(finding) => render_finding(ix, finding, cx),
                    None => div().into_any_element(),
                },
            ),
        )
        .size_full();
        tab_page(
            top,
            div()
                .id("fabric-models-findings")
                .size_full()
                .child(rows)
                .into_any_element(),
        )
    }
}

fn render_finding(
    ix: usize,
    finding: &BpaFinding,
    cx: &mut Context<FabricStudioView>,
) -> AnyElement {
    let path = finding.source_path.clone();
    let line = finding.line;
    let open = (!path.is_empty()).then(|| {
        Button::new(("fabric-models-finding", ix))
            .xsmall()
            .ghost()
            .label(tf(
                "fabric_studio.models.open_line",
                &[("line", line.max(1))],
            ))
            .tooltip(path.clone())
            .on_click(cx.listener(move |this, _, window, cx| {
                this.select_section(Section::Definition, cx);
                this.jump_to_definition_line(path.clone(), line, window, cx);
            }))
    });
    div()
        .flex()
        .flex_row()
        .items_start()
        .gap(s(8.0))
        .px(s(16.0))
        .py(s(8.0))
        .border_b_1()
        .border_color(Theme::border())
        .child(div().flex_none().child(severity_glyph(finding.severity)))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(s(2.0))
                .child(
                    div()
                        .whitespace_normal()
                        .font_weight(FontWeight::MEDIUM)
                        .child(format!("{}: {}", finding.object_name, finding.message)),
                )
                .child(dim_line(finding.recommendation.clone())),
        )
        .children(open)
        .into_any_element()
}
