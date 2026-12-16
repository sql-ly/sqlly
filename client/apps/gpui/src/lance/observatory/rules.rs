//! Validation rules (edit, load, save, evaluation), batch-repair planning
//! with its read-only count preview, the report export and the hand-off to
//! Management. Nothing here writes to the dataset.

use sqlly_lance::CancellationToken;
use sqlly_services::embedding_lab::{AnomalyClass, ValidationRuleSet};

use super::observatory_model::AnomalyKind;
use super::rules_model::{RepairDraftError, RuleDraftError, RulesError, rerun_key_json};
use super::*;

/// Maximum validation-rule JSON file size accepted on import (8 MiB).
const MAX_RULES_FILE_BYTES: u64 = 8 * 1024 * 1024;

#[derive(serde::Serialize)]
struct ObservatoryExport<'a, R, Pr, C, D, S> {
    rerun_key: &'a R,
    profile: &'a EmbeddingProfileReport,
    projection: &'a Pr,
    components: &'a C,
    density: &'a D,
    drift_statistics: &'a S,
    rule_evaluation: &'a Option<RuleEvaluation>,
}

impl ObservatoryView {
    pub(super) fn rule_target(&self) -> (String, String) {
        let column = self
            .report
            .as_ref()
            .map(|report| report.vector_column.clone())
            .or_else(|| self.form.vector_column.clone())
            .unwrap_or_default();
        (self.table.clone(), column)
    }

    pub(super) fn add_rule(&mut self, cx: &mut Context<Self>) {
        let (table, column) = self.rule_target();
        match self.rule_editor.add(&table, &column, &self.rule_draft) {
            Ok(()) => {
                self.rule_validation = None;
                self.evaluate(cx);
            }
            Err(error) => self.rule_validation = Some(error),
        }
        cx.notify();
    }

    pub(super) fn remove_selected_rule(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self
            .rule_list_grid
            .as_ref()
            .and_then(|grid| selected_source_row(grid, cx))
        else {
            self.status = Some("lance.observatory.select_rule_first");
            cx.notify();
            return;
        };
        let (table, column) = self.rule_target();
        if self.rule_editor.remove(&table, &column, index) {
            self.evaluate(cx);
        }
        cx.notify();
    }

    pub(super) fn export_report(&mut self, cx: &mut Context<Self>) {
        let Some(run) = self.run.clone() else {
            return;
        };
        let evaluation = self.evaluation.clone();
        // Anomaly notes go out in the user's language; each keeps its
        // stable `kind` id for scripts that read the report. Collect the 7
        // catalog notes on the UI thread so the background closure never
        // touches localization.
        let notes: [String; AnomalyKind::ALL.len()] =
            AnomalyKind::ALL.map(|kind| crate::localization::text(kind.note_key()));
        let filename = format!("{}-embedding-quality.json", sanitize_filename(&self.table));
        self.save_json(
            &filename,
            move |cancellation| {
                if cancellation.is_cancelled() {
                    return Err(ManagementError::Cancelled);
                }
                let profile = super::observatory_model::localized_report(&run.profile, |kind| {
                    let index = AnomalyKind::ALL
                        .iter()
                        .position(|candidate| *candidate == kind)
                        .unwrap_or(0);
                    notes[index].clone()
                });
                if cancellation.is_cancelled() {
                    return Err(ManagementError::Cancelled);
                }
                let export = ObservatoryExport {
                    rerun_key: &run.rerun_key,
                    profile: &profile,
                    projection: &run.projection,
                    components: &run.components,
                    density: &run.density,
                    drift_statistics: &run.drift_statistics,
                    rule_evaluation: &evaluation,
                };
                serde_json::to_string_pretty(&export)
                    .map_err(|error| ManagementError::failed(error.to_string()))
            },
            |_| {},
            cx,
        );
    }

    /// Saves the current revision as versioned JSON. The editor counts it as
    /// saved only once the file is written.
    pub(super) fn save_rules(&mut self, cx: &mut Context<Self>) {
        let Some(set) = self.rule_editor.set.clone() else {
            self.status = Some("lance.observatory.no_rules_source");
            cx.notify();
            return;
        };
        let filename = format!(
            "{}-r{}-validation-rules.json",
            sanitize_filename(&set.id),
            set.revision
        );
        let revision = set.revision;
        self.save_json(
            &filename,
            move |cancellation| {
                if cancellation.is_cancelled() {
                    return Err(ManagementError::Cancelled);
                }
                set.to_json_pretty()
                    .map_err(|error| ManagementError::failed(error.to_string()))
            },
            move |this| {
                if this
                    .rule_editor
                    .set
                    .as_ref()
                    .is_some_and(|set| set.revision == revision)
                {
                    this.rule_editor.mark_saved();
                    this.status = Some("lance.observatory.rules_saved");
                }
            },
            cx,
        );
    }

    /// Asks for a destination and writes what `build` produces there, off
    /// the UI thread, under the export operation. `saved` runs after a
    /// successful write.
    pub(super) fn save_json(
        &mut self,
        filename: &str,
        build: impl FnOnce(&CancellationToken) -> Result<String, ManagementError> + Send + 'static,
        saved: impl FnOnce(&mut Self) + 'static,
        cx: &mut Context<Self>,
    ) {
        self.errors.export = None;
        self.export_path = None;
        op_host::save_file_as(
            self,
            cx,
            |this| &mut this.export_operation,
            filename,
            move |cancellation| {
                if cancellation.is_cancelled() {
                    return Err(ManagementError::Cancelled);
                }
                build(cancellation)
            },
            ManagementError::failed,
            move |this, generation, result, cx| {
                match result {
                    Ok(Some(path)) => {
                        if !this.export_operation.succeed(generation) {
                            return;
                        }
                        this.errors.export = None;
                        this.export_path = Some(path.display().to_string());
                        saved(this);
                    }
                    Ok(None) => {
                        let _ = this
                            .export_operation
                            .fail(generation, LanceErrorKind::Cancelled);
                    }
                    Err(error) => {
                        if !Self::fail(
                            &mut this.errors.export,
                            &mut this.export_operation,
                            generation,
                            error,
                        ) {
                            return;
                        }
                    }
                }
                cx.notify();
            },
        );
    }

    pub(super) fn import_rules(&mut self, cx: &mut Context<Self>) {
        self.rules_prompt = Some(op_host::pick_file(
            cx,
            "lance.observatory.import_rules_prompt",
            |this, path, cx| {
                this.rules_prompt = None;
                this.read_rules(path, cx);
            },
        ));
    }

    /// Reads and validates a rule set off the UI thread. A malformed file is
    /// rejected whole; the current rules stay in place.
    pub(super) fn read_rules(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.rules_operation,
            move |cancellation| async move {
                let json = op_host::read_bounded_text(&path, MAX_RULES_FILE_BYTES, &cancellation)
                    .map_err(|error| match error {
                    op_host::BoundedReadError::Cancelled => None,
                    other => Some(RulesError::Unreadable(format!(
                        "{}: {other}",
                        path.display()
                    ))),
                })?;
                if cancellation.is_cancelled() {
                    return Err(None);
                }
                ValidationRuleSet::from_json(&json)
                    .map_err(|error| Some(RulesError::Invalid(error.to_string())))
            },
            |this, generation, result, cx| {
                match result {
                    Ok(set) => {
                        if !this.rules_operation.succeed(generation) {
                            return;
                        }
                        this.errors.rules = None;
                        this.rule_editor.load(set);
                        this.evaluate(cx);
                        this.status = Some("lance.observatory.rules_imported");
                    }
                    Err(None) => {
                        let _ = this
                            .rules_operation
                            .fail(generation, LanceErrorKind::Cancelled);
                    }
                    Err(Some(error)) => {
                        if !this.rules_operation.succeed(generation) {
                            return;
                        }
                        this.errors.rules = Some(error);
                    }
                }
                cx.notify();
            },
        );
    }

    /// Re-checks the current rules against the last run without rescanning.
    pub(super) fn evaluate(&mut self, cx: &mut Context<Self>) {
        self.evaluation = match (&self.run, &self.rule_editor.set) {
            (Some(run), Some(set)) if !set.rules.is_empty() => run.evaluate(set).ok(),
            _ => None,
        };
        self.rebuild_rule_grids(cx);
    }

    pub(super) fn rebuild_rule_grids(&mut self, cx: &mut Context<Self>) {
        self.rule_list_grid = rule_list_grid(self.rule_editor.rules(), cx);
        self.rules_grid = self
            .evaluation
            .as_ref()
            .and_then(|evaluation| rule_result_grid(&evaluation.results, cx));
        let flags = super::rules_model::drift_flags(self.evaluation.as_ref());
        self.drift_flag_grid = rule_result_grid(&flags, cx);
    }

    // ---- repair ------------------------------------------------------------

    pub(super) fn toggle_repair_class(
        &mut self,
        class: AnomalyClass,
        selected: bool,
        cx: &mut Context<Self>,
    ) {
        self.repair_draft.toggle(class, selected);
        self.repair_validation = None;
        self.repair.clear();
        self.review_grid = None;
        cx.notify();
    }

    /// Plans the repair from the last run. Pure and cheap: no scan, no write.
    pub(super) fn plan_repair(&mut self, cx: &mut Context<Self>) {
        let Some(run) = self.run.as_ref() else {
            return;
        };
        let policy = match self.repair_draft.policy() {
            Ok(policy) => policy,
            Err(error) => {
                self.repair_validation = Some(error);
                cx.notify();
                return;
            }
        };
        self.repair_validation = None;
        self.errors.repair = None;
        match run.plan_batch_repair(&policy) {
            Ok(plan) => {
                self.review_grid = review_queue_grid(&plan, cx);
                self.repair.set_plan(plan);
            }
            Err(error) => {
                self.repair.clear();
                self.errors.repair = Some(ManagementError::invalid_input(error.to_string()));
            }
        }
        cx.notify();
    }

    /// Counts the rows the predicate matches at the plan's pinned version.
    pub(super) fn preview_repair(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let Some(plan) = self
            .repair
            .plan
            .clone()
            .filter(|_| self.repair.can_preview())
        else {
            return;
        };
        self.errors.repair = None;
        self.spawn_operation(
            |this| &mut this.repair_operation,
            move |cancellation| async move {
                backend.preview_repair((*plan).clone(), cancellation).await
            },
            |this, generation, result, cx| {
                match result {
                    Ok(preview) => {
                        if !this.repair_operation.succeed(generation) {
                            return;
                        }
                        this.repair.preview = Some(preview);
                    }
                    Err(error) => {
                        if !Self::fail(
                            &mut this.errors.repair,
                            &mut this.repair_operation,
                            generation,
                            error,
                        ) {
                            return;
                        }
                    }
                }
                cx.notify();
            },
            cx,
        );
    }

    pub(super) fn copy_predicate(&mut self, cx: &mut Context<Self>) {
        let Some(predicate) = self.repair.approved_predicate() else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(predicate.to_owned()));
        self.status = Some("lance.observatory.predicate_copied");
        cx.notify();
    }

    pub(super) fn request_repair(&mut self, cx: &mut Context<Self>) {
        let Some(predicate) = self.repair.approved_predicate() else {
            return;
        };
        cx.emit(ObservatoryEvent::RepairRequested(predicate.to_owned()));
    }

    pub(super) fn copy_rerun_key(&mut self, cx: &mut Context<Self>) {
        let Some(run) = self.run.as_ref() else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(rerun_key_json(&run.rerun_key)));
        self.status = Some("lance.observatory.rerun_key_copied");
        cx.notify();
    }
}

pub(super) fn rule_draft_text(error: RuleDraftError) -> String {
    let key = match error {
        RuleDraftError::Value => "lance.observatory.rule_draft_value",
        RuleDraftError::Range => "lance.observatory.rule_draft_range",
        RuleDraftError::Label => "lance.observatory.rule_draft_label",
        RuleDraftError::TooMany => "lance.observatory.rule_draft_too_many",
    };
    crate::localization::text(key).to_string()
}

pub(super) fn repair_draft_text(error: RepairDraftError) -> String {
    let key = match error {
        RepairDraftError::NoClasses => "lance.observatory.repair_draft_classes",
        RepairDraftError::MaxIds => "lance.observatory.repair_draft_max_ids",
    };
    crate::localization::text(key).to_string()
}
