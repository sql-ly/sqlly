//! Alert rules, the watch that runs while SQLLY is open, and what it found.
//!
//! Failed runs are read here. Other sections hand their readings to
//! [`FabricStudioView::push_alert_samples`].

use gpui_component::checkbox::Checkbox;
use sqlly_fabric::devops::alerts::{Alert, AlertEngine, AlertKind, AlertRule, AlertSample};

use super::*;

/// How often the watch reads job runs.
const CHECK_EVERY_MINUTES: u64 = 5;
const LOG_LIMIT: usize = 100;
/// Repeat choices in minutes; 0 alerts once.
const REPEATS: [u32; 4] = [0, 30, 60, 240];

#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
enum JobCheck {
    Never,
    Running,
    Done {
        at: DateTime<Utc>,
        items: usize,
        unread: usize,
    },
    Failed(Failure),
}

struct Form {
    kind: AlertKind,
    repeat: u32,
}

pub(super) struct AlertsTab {
    rules: Vec<AlertRule>,
    /// The generation the rules were read for.
    loaded_for: Option<u64>,
    /// The account id the watch and the log belong to; empty for the sample.
    owner: Option<String>,
    /// A sentence about the rule file, when something was wrong with it.
    store_problem: Option<Line>,
    engine: AlertEngine,
    /// Running while alerts are watched; dropping it stops the watch.
    watch: Option<gpui::Task<()>>,
    check: JobCheck,
    log: Vec<Alert>,
    form: Option<Form>,
    limit: Entity<InputState>,
    pub(super) subject: Entity<InputState>,
    grid: TextGrid,
}

impl AlertsTab {
    pub(super) fn new(window: &mut Window, cx: &mut Context<FabricStudioView>) -> Self {
        Self {
            rules: Vec::new(),
            loaded_for: None,
            owner: None,
            store_problem: None,
            engine: AlertEngine::new(Utc::now()),
            watch: None,
            check: JobCheck::Never,
            log: Vec::new(),
            form: None,
            limit: text_field("fabric_studio.devops.alert_limit_placeholder", window, cx),
            subject: text_field("fabric_studio.devops.alert_subject_placeholder", window, cx),
            grid: Default::default(),
        }
    }

    /// Loading the workspaces again must not stop the watch, so it goes on
    /// until [`FabricStudioView::load_alert_rules`] sees another account.
    pub(super) fn clear(&mut self) {
        self.rules.clear();
        self.loaded_for = None;
        self.store_problem = None;
        self.check = JobCheck::Never;
        self.form = None;
    }

    fn change_owner(&mut self, owner: Option<String>, started_at: DateTime<Utc>) {
        if self.owner != owner {
            self.owner = owner;
            self.engine = AlertEngine::new(started_at);
            self.watch = None;
            self.log.clear();
        }
    }
}

/// Rule files, one per Entra account.
#[cfg(not(target_arch = "wasm32"))]
mod store {
    use std::path::{Path, PathBuf};

    use sqlly_fabric::devops::alerts::{AlertRule, LoadedRules, rules_from_json, rules_to_json};

    use super::super::super::super::store_fs;

    pub(super) fn default_dir() -> Option<PathBuf> {
        store_fs::data_dir("fabric-alerts")
    }

    fn file_for(dir: &Path, account_id: &str) -> PathBuf {
        dir.join(format!("{}.json", store_fs::account_stem(account_id)))
    }

    /// A damaged file is set aside as `<name>.bad`, and the rules that could
    /// still be read are written back.
    pub(super) fn load(dir: &Path, account_id: &str) -> LoadedRules {
        let path = file_for(dir, account_id);
        let loaded = match std::fs::read_to_string(&path) {
            Ok(text) => rules_from_json(&text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return LoadedRules::default(),
            Err(_) => LoadedRules {
                rules: Vec::new(),
                damaged: true,
            },
        };
        if loaded.damaged {
            store_fs::quarantine(&path);
            if !loaded.rules.is_empty()
                && let Err(e) = save(dir, account_id, &loaded.rules)
            {
                tracing::warn!("could not save the recovered Fabric alert rules: {e}");
            }
        }
        loaded
    }

    pub(super) fn save(dir: &Path, account_id: &str, rules: &[AlertRule]) -> std::io::Result<()> {
        store_fs::write_private_atomic(&file_for(dir, account_id), rules_to_json(rules).as_bytes())
    }

    #[cfg(test)]
    mod tests {
        use sqlly_fabric::devops::alerts::AlertKind;

        use super::*;

        #[test]
        fn a_damaged_file_is_kept_aside_and_rules_can_be_saved_again() {
            let dir = std::env::temp_dir().join(format!("sqlly-alerts-{}", uuid::Uuid::new_v4()));
            let rule = AlertRule {
                id: 1,
                kind: AlertKind::JobFailed,
                threshold: 0.0,
                repeat_minutes: 0,
                subject_filter: String::new(),
                enabled: true,
            };
            save(&dir, "account", std::slice::from_ref(&rule)).unwrap();
            assert_eq!(load(&dir, "account").rules, std::slice::from_ref(&rule));
            assert!(load(&dir, "other").rules.is_empty());

            let path = file_for(&dir, "account");
            std::fs::write(&path, "{\"version\":1,\"rules\":[{\"id\"").unwrap();
            assert!(load(&dir, "account").damaged);
            assert!(!path.exists(), "the damaged file was set aside");
            assert!(!load(&dir, "account").damaged);
            save(&dir, "account", std::slice::from_ref(&rule)).unwrap();
            assert_eq!(load(&dir, "account").rules, [rule]);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

fn kind_label(kind: AlertKind) -> String {
    t(match kind {
        AlertKind::LongRunningQuery => "fabric_studio.devops.alert_long_query",
        AlertKind::MirroringLag => "fabric_studio.devops.alert_mirroring_lag",
        AlertKind::CapacityUtilization => "fabric_studio.devops.alert_capacity",
        AlertKind::JobFailed => "fabric_studio.devops.alert_job_failed",
    })
}

/// What one unit typed in the form is in the rule: minutes are kept as
/// seconds, percent as is.
fn unit(kind: AlertKind) -> f64 {
    match kind {
        AlertKind::LongRunningQuery | AlertKind::MirroringLag => 60.0,
        AlertKind::CapacityUtilization | AlertKind::JobFailed => 1.0,
    }
}

fn default_limit(kind: AlertKind) -> &'static str {
    match kind {
        AlertKind::LongRunningQuery => "15",
        AlertKind::MirroringLag => "30",
        AlertKind::CapacityUtilization => "85",
        AlertKind::JobFailed => "",
    }
}

fn amount(kind: AlertKind, value: f64) -> String {
    let number = format!("{:.0}", value / unit(kind));
    match kind {
        AlertKind::CapacityUtilization => tf(
            "fabric_studio.devops.amount_percent",
            &[("n", number.as_str())],
        ),
        _ => tf(
            "fabric_studio.devops.amount_minutes",
            &[("n", number.as_str())],
        ),
    }
}

fn repeat_label(minutes: u32) -> String {
    match minutes {
        0 => t("fabric_studio.devops.repeat_once"),
        n => tf(
            "fabric_studio.devops.repeat_every",
            &[("n", n.to_string().as_str())],
        ),
    }
}

fn alert_text(sample: &AlertSample) -> String {
    let subject = ("subject", sample.subject.as_str());
    let value = amount(sample.kind, sample.value);
    match sample.kind {
        AlertKind::LongRunningQuery => tf(
            "fabric_studio.devops.alert_text_query",
            &[subject, ("value", value.as_str())],
        ),
        AlertKind::MirroringLag => tf(
            "fabric_studio.devops.alert_text_lag",
            &[subject, ("value", value.as_str())],
        ),
        AlertKind::CapacityUtilization => tf(
            "fabric_studio.devops.alert_text_capacity",
            &[subject, ("value", value.as_str())],
        ),
        AlertKind::JobFailed => tf("fabric_studio.devops.alert_text_job", &[subject]),
    }
}

/// The first few rules of the sample tenant.
fn sample_rules() -> Vec<AlertRule> {
    AlertKind::ALL
        .into_iter()
        .zip(1..)
        .map(|(kind, id)| AlertRule {
            id,
            kind,
            threshold: default_limit(kind).parse::<f64>().unwrap_or(0.0) * unit(kind),
            repeat_minutes: 0,
            subject_filter: String::new(),
            enabled: true,
        })
        .collect()
}

impl FabricStudioView {
    fn load_alert_rules(&mut self) {
        if self.panels.devops.alerts.loaded_for == Some(self.generation) {
            return;
        }
        self.panels.devops.alerts.loaded_for = Some(self.generation);
        if self.state.is_sample() {
            let tab = &mut self.panels.devops.alerts;
            // The sample's failures are from earlier today.
            tab.change_owner(Some(String::new()), Utc::now() - chrono::Duration::days(1));
            tab.rules = sample_rules();
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let binding = self.live_binding();
            let owner = binding.as_ref().map(|(a, _)| a.account_id.clone());
            self.panels.devops.alerts.change_owner(owner, Utc::now());
            let Some((dir, (account, _))) = store::default_dir().zip(binding) else {
                return;
            };
            let loaded = store::load(&dir, &account.account_id);
            let tab = &mut self.panels.devops.alerts;
            tab.rules = loaded.rules;
            if loaded.damaged {
                tab.store_problem = Some(Line::new(
                    Severity::Warning,
                    t("fabric_studio.devops.alerts_damaged"),
                ));
            }
        }
    }

    fn save_alert_rules(&mut self) {
        if self.state.is_sample() {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let saved = match store::default_dir().zip(self.live_binding()) {
                Some((dir, (account, _))) => {
                    store::save(&dir, &account.account_id, &self.panels.devops.alerts.rules)
                        .map_err(|e| e.to_string())
                }
                None => Err(t("fabric_studio.devops.alerts_no_folder")),
            };
            self.panels.devops.alerts.store_problem = saved.err().map(|why| {
                Line::new(
                    Severity::Error,
                    tf(
                        "fabric_studio.devops.alerts_not_saved",
                        &[("message", why.as_str())],
                    ),
                )
            });
        }
    }

    fn set_alert_watch(&mut self, on: bool, cx: &mut Context<Self>) {
        self.panels.devops.alerts.watch = on.then(|| {
            cx.spawn(async move |this, cx| {
                loop {
                    if this
                        .update(cx, |this, cx| this.check_failed_jobs(cx))
                        .is_err()
                    {
                        return;
                    }
                    cx.background_executor()
                        .timer(std::time::Duration::from_secs(CHECK_EVERY_MINUTES * 60))
                        .await;
                }
            })
        });
        cx.notify();
    }

    /// Readings from any section. Rules look at them only while alerts are
    /// being watched.
    pub(in crate::fabric_studio) fn push_alert_samples(
        &mut self,
        samples: &[AlertSample],
        cx: &mut Context<Self>,
    ) {
        self.load_alert_rules();
        let tab = &mut self.panels.devops.alerts;
        if tab.watch.is_none() {
            return;
        }
        let alerts = tab.engine.evaluate(&tab.rules, samples, Utc::now());
        if alerts.is_empty() {
            return;
        }
        let message = match alerts.as_slice() {
            [one] => alert_text(&one.sample),
            [first, ..] => tf(
                "fabric_studio.devops.alert_text_many",
                &[
                    ("first", alert_text(&first.sample).as_str()),
                    ("count", (alerts.len() - 1).to_string().as_str()),
                ],
            ),
            [] => return,
        };
        tab.log.splice(0..0, alerts);
        tab.log.truncate(LOG_LIMIT);
        self.panels.devops.outcome = Some(Line::new(Severity::Warning, message.clone()));
        if self.state.section != Section::DevOps {
            self.banners.push_alert(message.clone());
        }
        if cx.active_window().is_none()
            && crate::notification_center::OsNotifyPreferences::load().enabled
        {
            crate::notification_center::notify_system(
                &t("fabric_studio.devops.alert_title"),
                &message,
                cx,
            );
        }
        cx.notify();
    }

    /// Reads the runs of the workspaces chosen in Job runs and alerts on new
    /// failures.
    fn check_failed_jobs(&mut self, cx: &mut Context<Self>) {
        self.load_alert_rules();
        let tab = &self.panels.devops.alerts;
        let wanted = tab
            .rules
            .iter()
            .any(|r| r.enabled && r.kind == AlertKind::JobFailed);
        if self.state.is_sample() {
            let now = Utc::now();
            let mut samples = sqlly_fabric::devops::sample::alert_samples(now);
            let jobs = sqlly_fabric::sample::sample_tenant(now).jobs;
            samples.extend(self.failed_samples(&jobs));
            self.panels.devops.alerts.check = JobCheck::Done {
                at: now,
                items: 0,
                unread: 0,
            };
            self.push_alert_samples(&samples, cx);
            cx.notify();
            return;
        }
        if !wanted || matches!(tab.check, JobCheck::Running) {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            use sqlly_fabric::run_history;
            let Ok(targets) = self.state.run_load_targets() else {
                return;
            };
            self.panels.devops.alerts.check = JobCheck::Running;
            cx.notify();
            let keys = targets.keys;
            let items = keys.len();
            let left_out = targets.capped.map_or(0, |all| all.saturating_sub(items));
            self.with_token(
                Op::Plain,
                cx,
                async move |live, _progress| {
                    let client = live.client();
                    let out = run_history::sweep(
                        &keys,
                        4,
                        run_history::THROTTLE_RETRIES,
                        &live.sleeper,
                        client.throttle_waits(),
                        |k: ResourceKey| {
                            let client = &client;
                            async move { client.list_job_instances(&k).await }
                        },
                        |_, _| {},
                    )
                    .await;
                    let mut unread = out.not_started.len();
                    let mut runs = Vec::new();
                    for (_, result) in out.done {
                        match result {
                            Ok(listing) => runs.extend(listing.items),
                            Err(_) => unread += 1,
                        }
                    }
                    (runs, unread)
                },
                move |this, result, cx| match result {
                    Ok((runs, unread)) => {
                        this.panels.devops.alerts.check = JobCheck::Done {
                            at: Utc::now(),
                            items: items - unread,
                            unread: unread + left_out,
                        };
                        let samples = this.failed_samples(&runs);
                        this.push_alert_samples(&samples, cx);
                    }
                    Err(f) => this.panels.devops.alerts.check = JobCheck::Failed(f),
                },
            );
        }
    }

    fn failed_samples(&self, runs: &[JobInstance]) -> Vec<AlertSample> {
        sqlly_fabric::devops::alerts::failed_job_samples(runs, |run| self.item_name(&run.item))
    }

    fn open_alert_form(&mut self, kind: AlertKind, window: &mut Window, cx: &mut Context<Self>) {
        let tab = &mut self.panels.devops.alerts;
        let repeat = tab.form.as_ref().map_or(0, |f| f.repeat);
        tab.form = Some(Form { kind, repeat });
        tab.limit
            .update(cx, |st, cx| st.set_value(default_limit(kind), window, cx));
        cx.notify();
    }

    fn add_alert_rule(&mut self, cx: &mut Context<Self>) {
        let p = &mut self.panels.devops;
        let tab = &mut p.alerts;
        let Some(form) = &tab.form else {
            return;
        };
        let typed = tab.limit.read(cx).value().trim().replace(',', ".");
        let rule = AlertRule {
            id: tab.rules.iter().map(|r| r.id).max().unwrap_or(0) + 1,
            kind: form.kind,
            threshold: if form.kind.has_threshold() {
                typed.parse::<f64>().unwrap_or(0.0) * unit(form.kind)
            } else {
                0.0
            },
            repeat_minutes: form.repeat,
            subject_filter: tab.subject.read(cx).value().trim().to_string(),
            enabled: true,
        };
        if rule.is_valid() {
            tab.rules.push(rule);
            tab.form = None;
            self.save_alert_rules();
        } else {
            p.outcome = Some(Line::new(
                Severity::Warning,
                t("fabric_studio.devops.alert_bad_limit"),
            ));
        }
        cx.notify();
    }

    pub(super) fn render_alerts(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.load_alert_rules();
        let tab = &self.panels.devops.alerts;
        let watching = tab.watch.is_some();
        let watch = Checkbox::new("fabric-alerts-watch")
            .checked(watching)
            .label(t("fabric_studio.devops.alerts_watch"))
            .on_click(cx.listener(|this, on: &bool, _, cx| this.set_alert_watch(*on, cx)));
        let status = match &tab.check {
            _ if !watching => t("fabric_studio.devops.alerts_off"),
            JobCheck::Never => t("fabric_studio.devops.alerts_waiting"),
            JobCheck::Running => t("fabric_studio.devops.reading"),
            JobCheck::Failed(f) => tf(
                "fabric_studio.devops.alerts_check_failed",
                &[("message", failure_line(f).as_str())],
            ),
            JobCheck::Done { at, .. } if self.state.is_sample() => tf(
                "fabric_studio.devops.read_at",
                &[("time", utc(*at).as_str())],
            ),
            JobCheck::Done { at, items, unread } => {
                let key = if *unread > 0 {
                    "fabric_studio.devops.alerts_checked_partly"
                } else {
                    "fabric_studio.devops.alerts_checked"
                };
                tf(
                    key,
                    &[
                        ("time", utc(*at).as_str()),
                        ("count", items.to_string().as_str()),
                        ("unread", unread.to_string().as_str()),
                    ],
                )
            }
        };
        let blocked =
            (!self.state.is_sample() && self.state.run_load_targets().is_err()).then(|| {
                render_line(&Line::new(
                    Severity::Warning,
                    t("fabric_studio.devops.alerts_no_scope"),
                ))
            });
        let rules = tab
            .rules
            .iter()
            .map(|rule| self.render_alert_rule(rule, cx))
            .collect::<Vec<_>>();
        let none = tab
            .rules
            .is_empty()
            .then(|| hint(t("fabric_studio.devops.alerts_no_rules")));
        let form = match &tab.form {
            Some(form) => self.render_alert_form(form, cx),
            None => div().flex().child(
                Button::new("fabric-alert-add")
                    .small()
                    .outline()
                    .label(t("fabric_studio.devops.alert_add"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_alert_form(AlertKind::JobFailed, window, cx)
                    })),
            ),
        };
        let log_rows: Vec<Vec<String>> = tab
            .log
            .iter()
            .map(|a| {
                vec![
                    utc(a.sample.observed_at),
                    kind_label(a.rule.kind),
                    alert_text(&a.sample),
                    if a.repeated {
                        t("fabric_studio.devops.alert_repeated")
                    } else {
                        t("fabric_studio.devops.alert_new")
                    },
                ]
            })
            .collect();
        let no_log = log_rows
            .is_empty()
            .then(|| hint(t("fabric_studio.devops.alerts_none_yet")));
        let grid = (!log_rows.is_empty())
            .then(|| {
                text_grid(
                    &tab.grid,
                    vec![
                        (t("fabric_studio.devops.col_time"), 160.0),
                        (t("fabric_studio.devops.col_alert"), 180.0),
                        (t("fabric_studio.devops.col_what"), 520.0),
                        (t("fabric_studio.devops.col_state"), 120.0),
                    ],
                    log_rows,
                    cx,
                )
            })
            .flatten();
        page("fabric-alerts-page")
            .child(watch)
            .child(hint(status))
            .children(blocked)
            .child(hint(tf(
                "fabric_studio.devops.alerts_only_open",
                &[("minutes", CHECK_EVERY_MINUTES.to_string().as_str())],
            )))
            .children(tab.store_problem.as_ref().map(render_line))
            .child(heading(t("fabric_studio.devops.alerts_rules_heading")))
            .children(none)
            .children(rules)
            .child(form)
            .child(heading(t("fabric_studio.devops.alerts_log_heading")))
            .children(no_log)
            .children(grid.map(|grid| div().h(s(260.0)).child(grid)))
            .into_any_element()
    }

    fn render_alert_rule(&self, rule: &AlertRule, cx: &mut Context<Self>) -> Div {
        let id = rule.id;
        let mut parts = Vec::new();
        if rule.kind.has_threshold() {
            parts.push(tf(
                "fabric_studio.devops.rule_limit",
                &[("value", amount(rule.kind, rule.threshold).as_str())],
            ));
            parts.push(repeat_label(rule.repeat_minutes));
        }
        if !rule.subject_filter.is_empty() {
            parts.push(tf(
                "fabric_studio.devops.rule_only",
                &[("text", rule.subject_filter.as_str())],
            ));
        }
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(s(10.0))
            .min_h(s(28.0))
            .child(
                Checkbox::new(("fabric-alert-on", id as usize))
                    .checked(rule.enabled)
                    .label(kind_label(rule.kind))
                    .on_click(cx.listener(move |this, on: &bool, _, cx| {
                        let rules = &mut this.panels.devops.alerts.rules;
                        if let Some(rule) = rules.iter_mut().find(|r| r.id == id) {
                            rule.enabled = *on;
                        }
                        this.save_alert_rules();
                        cx.notify();
                    })),
            )
            .child(hint(parts.join(", ")).flex_1().min_w_0())
            .child(
                Button::new(("fabric-alert-delete", id as usize))
                    .xsmall()
                    .ghost()
                    .label(t("fabric_studio.devops.alert_delete"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.panels.devops.alerts.rules.retain(|r| r.id != id);
                        this.save_alert_rules();
                        cx.notify();
                    })),
            )
    }

    fn render_alert_form(&self, form: &Form, cx: &mut Context<Self>) -> Div {
        let tab = &self.panels.devops.alerts;
        let kind_view = cx.entity().downgrade();
        let repeat_view = kind_view.clone();
        let limit_label = match form.kind {
            AlertKind::CapacityUtilization => t("fabric_studio.devops.alert_limit_percent"),
            _ => t("fabric_studio.devops.alert_limit_minutes"),
        };
        div()
            .flex()
            .flex_col()
            .gap(s(10.0))
            .p(s(12.0))
            .border_1()
            .border_color(Theme::border())
            .rounded(s(6.0))
            .child(div().child(segmented_control(
                "fabric-alert-kind",
                AlertKind::ALL.map(|kind| (kind, kind_label(kind))),
                form.kind,
                move |kind, window, cx| {
                    let _ = kind_view.update(cx, |this, cx| this.open_alert_form(kind, window, cx));
                },
            )))
            .when(form.kind.has_threshold(), |d| {
                d.child(labelled(limit_label, Input::new(&tab.limit).small()).w(s(220.0)))
                    .child(div().child(segmented_control(
                        "fabric-alert-repeat",
                        REPEATS.map(|n| (n, repeat_label(n))),
                        form.repeat,
                        move |repeat, _w, cx| {
                            let _ = repeat_view.update(cx, |this, cx| {
                                if let Some(form) = &mut this.panels.devops.alerts.form {
                                    form.repeat = repeat;
                                }
                                cx.notify();
                            });
                        },
                    )))
            })
            .child(
                labelled(
                    t("fabric_studio.devops.alert_subject"),
                    Input::new(&tab.subject).small(),
                )
                .w(s(320.0)),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(s(8.0))
                    .child(
                        Button::new("fabric-alert-save")
                            .small()
                            .primary()
                            .label(t("fabric_studio.devops.alert_save"))
                            .on_click(cx.listener(|this, _, _, cx| this.add_alert_rule(cx))),
                    )
                    .child(
                        Button::new("fabric-alert-discard")
                            .small()
                            .outline()
                            .label(t("fabric_studio.devops.cancel"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.panels.devops.alerts.form = None;
                                cx.notify();
                            })),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_typed_in_minutes_are_kept_in_seconds() {
        for rule in sample_rules() {
            assert!(rule.is_valid());
        }
        assert_eq!(sample_rules()[0].threshold, 900.0);
        assert!(amount(AlertKind::MirroringLag, 1800.0).contains("30"));
        assert!(amount(AlertKind::CapacityUtilization, 85.0).contains("85"));
    }
}
