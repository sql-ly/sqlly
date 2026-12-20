//! Settings ▸ DACPAC: Microsoft's components (downloaded on demand), where
//! things live, where downloads come from, and how a cancelled publish stops.

use super::*;

#[cfg(not(target_arch = "wasm32"))]
use sqlly_services::dacpac::components::{
    self, ComponentStatus, DacpacSettings, MAX_PUBLISH_GRACE, MIN_PUBLISH_GRACE, RuntimeChoice,
};

#[cfg(target_arch = "wasm32")]
impl PreferencesWindow {
    pub(super) fn render_dacpac(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> AnyElement {
        div().into_any_element()
    }
}

#[cfg(not(target_arch = "wasm32"))]
const GRACE_STEP: u32 = 30;

#[cfg(not(target_arch = "wasm32"))]
fn path_text(path: &Option<std::path::PathBuf>) -> String {
    path.as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_default()
}

#[cfg(not(target_arch = "wasm32"))]
fn optional_path(value: &str) -> Option<std::path::PathBuf> {
    let value = value.trim();
    (!value.is_empty()).then(|| std::path::PathBuf::from(value))
}

#[cfg(not(target_arch = "wasm32"))]
fn runtime_label(choice: &RuntimeChoice) -> String {
    crate::localization::text(match choice {
        RuntimeChoice::Auto => "settings.dacpac.runtime.auto",
        RuntimeChoice::System => "settings.dacpac.runtime.system",
        RuntimeChoice::Downloaded => "settings.dacpac.runtime.downloaded",
        RuntimeChoice::Custom => "settings.dacpac.runtime.custom",
    })
}

#[cfg(not(target_arch = "wasm32"))]
impl PreferencesWindow {
    /// The text fields on this pane, seeded from `dacpac.json`.
    pub(super) fn dacpac_input_specs() -> Vec<(&'static str, String, String, InputApply)> {
        let settings = DacpacSettings::load();
        // Placeholders only: shown with `~` for the home folder.
        let shown = crate::dacpac::setup::display_path;
        let default_folder = shown(&components::default_components_folder());
        let default_profiles = shown(
            &dirs::config_dir()
                .unwrap_or_default()
                .join("SQLLY")
                .join("publish-profiles"),
        );
        let default_export = shown(&crate::results::default_export_directory());
        let path_spec = |id: &'static str,
                         value: String,
                         placeholder: String,
                         set: fn(&mut DacpacSettings, Option<std::path::PathBuf>)|
         -> (&'static str, String, String, InputApply) {
            (
                id,
                value,
                placeholder,
                Box::new(move |this, text, cx| {
                    this.update_dacpac(cx, |settings| set(settings, optional_path(&text)));
                }),
            )
        };
        vec![
            path_spec(
                "dacpac_components_folder",
                path_text(&settings.components_folder),
                default_folder,
                |s, v| s.components_folder = v,
            ),
            path_spec(
                "dacpac_dotnet_path",
                path_text(&settings.dotnet_path),
                if cfg!(windows) {
                    r"C:\Program Files\dotnet\dotnet.exe".to_string()
                } else {
                    "/usr/local/share/dotnet/dotnet".to_string()
                },
                |s, v| s.dotnet_path = v,
            ),
            path_spec(
                "dacpac_helper_path",
                path_text(&settings.helper_path),
                crate::localization::text("settings.dacpac.placeholder.helper"),
                |s, v| s.helper_path = v,
            ),
            path_spec(
                "dacpac_export_folder",
                path_text(&settings.export_folder),
                default_export,
                |s, v| s.export_folder = v,
            ),
            path_spec(
                "dacpac_profiles_folder",
                path_text(&settings.publish_profiles_folder),
                default_profiles,
                |s, v| s.publish_profiles_folder = v,
            ),
            (
                "dacpac_package_feed",
                if settings.package_feed == components::NUGET_FEED {
                    String::new()
                } else {
                    settings.package_feed.clone()
                },
                components::NUGET_FEED.to_string(),
                Box::new(|this, text, cx| {
                    this.update_dacpac(cx, |s| s.package_feed = text.trim().to_string());
                }),
            ),
            (
                "dacpac_runtime_feed",
                if settings.runtime_feed == components::DOTNET_FEED {
                    String::new()
                } else {
                    settings.runtime_feed.clone()
                },
                components::DOTNET_FEED.to_string(),
                Box::new(|this, text, cx| {
                    this.update_dacpac(cx, |s| s.runtime_feed = text.trim().to_string());
                }),
            ),
        ]
    }

    /// Loads, changes and saves `dacpac.json`, then reads the status again.
    fn update_dacpac(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut DacpacSettings)) {
        let mut settings = DacpacSettings::load();
        change(&mut settings);
        if let Err(error) = settings.save() {
            self.dacpac_message = Some(error.to_string());
        }
        self.dacpac_status.replace(None);
        cx.notify();
    }

    fn dacpac_status(&self) -> ComponentStatus {
        self.dacpac_status
            .borrow_mut()
            .get_or_insert_with(|| components::status(&DacpacSettings::load()))
            .clone()
    }

    fn install_dacpac_components(&mut self, cx: &mut Context<Self>) {
        if self.dacpac_install.is_some() {
            return;
        }
        self.dacpac_message = None;
        self.dacpac_install = Some(crate::dacpac::setup::start_install(
            cx,
            |this, result, cx| {
                this.dacpac_install = None;
                this.dacpac_status.replace(None);
                this.dacpac_message = match result {
                    Ok(_) => Some(crate::localization::text(
                        "settings.dacpac.message.installed",
                    )),
                    Err(error) if error.is_cancelled() => None,
                    Err(error) => Some(crate::localization::message(&error.message)),
                };
                cx.notify();
            },
        ));
        cx.notify();
    }

    fn remove_dacpac_components(&mut self, cx: &mut Context<Self>) {
        self.dacpac_message = Some(
            match components::remove_downloads(&DacpacSettings::load()) {
                Ok(()) => crate::localization::text("settings.dacpac.message.removed"),
                Err(error) => error.to_string(),
            },
        );
        self.dacpac_status.replace(None);
        cx.notify();
    }

    pub(super) fn render_dacpac(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = crate::localization::text;
        let settings = DacpacSettings::load();
        let status = self.dacpac_status();
        let entity = cx.entity();
        let mut rows: Vec<AnyElement> = vec![
            self.heading(&t("settings.navigation.dacpac")),
            self.intro(&t("settings.dacpac.intro")),
            self.section_header(&t("settings.dacpac.section_header.components")),
        ];

        if status.manifest.is_none() && status.self_contained.is_none() {
            rows.push(self.warning(&t("settings.dacpac.message.no_helper")));
        } else if let Some(program) = &status.self_contained {
            rows.push(self.hint(&crate::localization::format(
                "settings.dacpac.message.self_contained",
                &[("path", &crate::dacpac::setup::display_path(program))],
            )));
        } else {
            for line in crate::dacpac::setup::component_lines(&status) {
                // Plain wrapped text: these are statements, not values to edit.
                rows.push(
                    div()
                        .text_color(Theme::text())
                        .max_w(px(Theme::scaled(Self::PROSE_MAX_W)))
                        .pb(px(Theme::scaled(4.)))
                        .child(self.match_text(&line))
                        .into_any_element(),
                );
            }
            rows.push(self.hint(&crate::localization::format(
                "settings.dacpac.message.folder",
                &[("path", &crate::dacpac::setup::display_path(&status.folder))],
            )));
            if status.ready() {
                rows.push(self.hint(&t("settings.dacpac.message.ready")));
            }
        }
        if let Some(consent) = &settings.consent {
            rows.push(self.hint(&crate::localization::format(
                "settings.dacpac.message.consented",
                &[(
                    "date",
                    consent.accepted_at.split('T').next().unwrap_or_default(),
                )],
            )));
        }
        if let Some(message) = &self.dacpac_message {
            rows.push(self.read_only_value(message));
        }

        let mut buttons: Vec<AnyElement> = Vec::new();
        if let Some(run) = &self.dacpac_install {
            rows.push(self.read_only_value(&run.describe()));
            let run = run.clone();
            buttons.push(
                Button::new("prefs-dacpac-cancel")
                    .label(t("explorer.dacpac.cancel_button"))
                    .disabled(run.is_cancelling())
                    .on_click(move |_, _, _| run.cancel())
                    .into_any_element(),
            );
        } else {
            if status.installable() {
                rows.push(self.hint(&t("explorer.dacpac.setup.terms")));
                let entity = entity.clone();
                buttons.push(
                    Button::new("prefs-dacpac-install")
                        .primary()
                        .label(t("explorer.dacpac.setup.install_button"))
                        .on_click(move |_, _, app| {
                            entity.update(app, |this, cx| this.install_dacpac_components(cx));
                        })
                        .into_any_element(),
                );
            } else if status.manifest.is_some() {
                let entity = entity.clone();
                buttons.push(
                    Button::new("prefs-dacpac-remove")
                        .outline()
                        .label(t("settings.dacpac.label.remove"))
                        .on_click(move |_, _, app| {
                            entity.update(app, |this, cx| this.remove_dacpac_components(cx));
                        })
                        .into_any_element(),
                );
            }
            let folder = status.folder.clone();
            buttons.push(
                Button::new("prefs-dacpac-open-folder")
                    .outline()
                    .label(t("settings.dacpac.label.open_folder"))
                    .disabled(!folder.exists())
                    .on_click(move |_, _, _| {
                        let _ = crate::reveal_path::reveal_in_file_manager(&folder);
                    })
                    .into_any_element(),
            );
            let entity = entity.clone();
            buttons.push(
                Button::new("prefs-dacpac-recheck")
                    .outline()
                    .label(t("settings.advanced.label.re_scan"))
                    .on_click(move |_, _, app| {
                        entity.update(app, |this, cx| {
                            this.dacpac_status.replace(None);
                            cx.notify();
                        });
                    })
                    .into_any_element(),
            );
            for (url, key) in [
                (
                    crate::dacpac::setup::DACFX_LICENSE_URL,
                    "explorer.dacpac.setup.dacfx_terms",
                ),
                (
                    crate::dacpac::setup::DOTNET_LICENSE_URL,
                    "explorer.dacpac.setup.dotnet_terms",
                ),
            ] {
                buttons.push(
                    Button::new(key)
                        .outline()
                        .icon(gpui_component::Icon::new(
                            gpui_component::IconName::ExternalLink,
                        ))
                        .label(t(key))
                        .on_click(move |_, _, app| app.open_url(url))
                        .into_any_element(),
                );
            }
        }
        rows.push(
            div()
                .flex()
                .flex_wrap()
                .gap(px(Theme::scaled(6.)))
                .children(buttons)
                .into_any_element(),
        );
        if settings.consent.is_some() && self.dacpac_install.is_none() {
            let entity = entity.clone();
            rows.push(self.checkbox(
                "prefs-dacpac-consent",
                &t("settings.dacpac.label.consent"),
                true,
                cx,
                move |this, cx| {
                    let _ = &entity;
                    this.update_dacpac(cx, |s| s.consent = None);
                },
            ));
            rows.push(self.hint(&t("settings.dacpac.hint.consent")));
        }

        rows.push(self.section_header(&t("settings.dacpac.section_header.runtime")));
        rows.push(self.labeled_row(
            &t("settings.dacpac.label.runtime"),
            self.enum_select(
                "dacpac_runtime",
                settings.runtime,
                RuntimeChoice::ALL.to_vec(),
                runtime_label,
                |this, choice, cx| this.update_dacpac(cx, |s| s.runtime = choice),
                window,
                cx,
            ),
        ));
        rows.push(self.hint(&t(match settings.runtime {
            RuntimeChoice::Auto => "settings.dacpac.hint.runtime_auto",
            RuntimeChoice::System => "settings.dacpac.hint.runtime_system",
            RuntimeChoice::Downloaded => "settings.dacpac.hint.runtime_downloaded",
            RuntimeChoice::Custom => "settings.dacpac.hint.runtime_custom",
        })));
        rows.push(self.input_row(
            &t("settings.dacpac.label.dotnet_path"),
            "dacpac_dotnet_path",
        ));

        rows.push(self.section_header(&t("settings.dacpac.section_header.locations")));
        rows.push(self.input_row(
            &t("settings.dacpac.label.components_folder"),
            "dacpac_components_folder",
        ));
        rows.push(self.hint(&t("settings.dacpac.hint.components_folder")));
        rows.push(self.input_row(
            &t("settings.dacpac.label.export_folder"),
            "dacpac_export_folder",
        ));
        rows.push(self.input_row(
            &t("settings.dacpac.label.profiles_folder"),
            "dacpac_profiles_folder",
        ));
        rows.push(self.hint(&t("settings.dacpac.hint.profiles_folder")));
        rows.push(self.input_row(&t("settings.dacpac.label.helper"), "dacpac_helper_path"));
        rows.push(self.hint(&t("settings.dacpac.hint.helper")));

        rows.push(self.section_header(&t("settings.dacpac.section_header.sources")));
        rows.push(self.input_row(
            &t("settings.dacpac.label.package_feed"),
            "dacpac_package_feed",
        ));
        rows.push(self.input_row(
            &t("settings.dacpac.label.runtime_feed"),
            "dacpac_runtime_feed",
        ));
        rows.push(self.hint(&t("settings.dacpac.hint.sources")));
        rows.push(self.checkbox(
            "prefs-dacpac-prune",
            &t("settings.dacpac.label.remove_old_versions"),
            settings.remove_old_versions,
            cx,
            |this, cx| this.update_dacpac(cx, |s| s.remove_old_versions = !s.remove_old_versions),
        ));

        rows.push(self.section_header(&t("settings.dacpac.section_header.publishing")));
        let grace = settings
            .publish_cancel_grace_seconds
            .clamp(MIN_PUBLISH_GRACE, MAX_PUBLISH_GRACE);
        rows.push(self.labeled_row(
            &t("settings.dacpac.label.cancel_grace"),
            self.stepper(
                "dacpac_grace_dec",
                "dacpac_grace_inc",
                grace as i32,
                cx,
                |this, cx| {
                    this.update_dacpac(cx, |s| {
                        s.publish_cancel_grace_seconds = s
                            .publish_cancel_grace_seconds
                            .saturating_sub(GRACE_STEP)
                            .max(MIN_PUBLISH_GRACE)
                    })
                },
                |this, cx| {
                    this.update_dacpac(cx, |s| {
                        s.publish_cancel_grace_seconds =
                            (s.publish_cancel_grace_seconds + GRACE_STEP).min(MAX_PUBLISH_GRACE)
                    })
                },
            ),
        ));
        rows.push(self.hint(&t("settings.dacpac.hint.cancel_grace")));
        rows.push(self.hint(&t("settings.dacpac.hint.safety")));

        self.pane_container(rows)
    }
}
