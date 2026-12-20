//! Getting Microsoft's DACPAC components onto this computer: the first-run
//! prompt in the DACPAC window and the Settings ▸ DACPAC pane share this.
//!
//! SQLLY ships only its own helper; DacFx and the .NET runtime are fetched
//! after the user says yes (see `sqlly_services::dacpac::components`).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::Context;
use sqlly_services::dacpac::components::{
    self, ComponentStatus, DacpacSettings, InstallProgress, InstallStep, RuntimeSource,
};
use sqlly_services::dacpac::{CancelFlag, DacpacError};

use crate::localization::{format, text};

/// Microsoft's terms the user accepts by saying yes.
pub const DACFX_LICENSE_URL: &str = "https://www.nuget.org/packages/Microsoft.SqlServer.DacFx/";
pub const DOTNET_LICENSE_URL: &str = "https://github.com/dotnet/runtime/blob/main/LICENSE.TXT";

const REFRESH: Duration = Duration::from_millis(150);

/// A download in progress.
#[derive(Clone)]
pub struct InstallRun {
    pub cancel: CancelFlag,
    pub progress: Arc<Mutex<Option<InstallProgress>>>,
}

impl InstallRun {
    pub fn cancel(&self) {
        self.cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn is_cancelling(&self) -> bool {
        self.cancel.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// "Downloading Microsoft.SqlServer.DacFx 170.6.60 (28 of 43) · 12.4 of 31.3 MB"
    pub fn describe(&self) -> String {
        let Some(progress) = self.progress.lock().ok().and_then(|p| p.clone()) else {
            return text("explorer.dacpac.setup.starting");
        };
        describe_progress(&progress)
    }
}

pub fn describe_progress(progress: &InstallProgress) -> String {
    let what = match &progress.step {
        InstallStep::Runtime { version } => format(
            "explorer.dacpac.setup.downloading",
            &[("name", &std::format!(".NET {version}"))],
        ),
        InstallStep::Package { label } => {
            format("explorer.dacpac.setup.downloading", &[("name", label)])
        }
        InstallStep::Unpacking { label } => {
            format("explorer.dacpac.setup.unpacking", &[("name", label)])
        }
        InstallStep::Cleaning => text("explorer.dacpac.setup.cleaning"),
    };
    let count = format(
        "explorer.dacpac.setup.count",
        &[
            ("item", &progress.item.to_string()),
            ("items", &progress.items.to_string()),
        ],
    );
    let mut line = std::format!("{what} ({count})");
    if progress.bytes > 0 {
        let done = megabytes(progress.bytes);
        line.push_str(" · ");
        line.push_str(&match progress.total {
            Some(total) => format(
                "explorer.dacpac.setup.bytes_of",
                &[("done", &done), ("total", &megabytes(total))],
            ),
            None => format("explorer.dacpac.setup.bytes", &[("done", &done)]),
        });
    }
    line
}

fn megabytes(bytes: u64) -> String {
    std::format!("{:.1}", bytes as f64 / 1_048_576.0)
}

/// Records consent, downloads what is missing and calls `done` on the UI
/// thread. The view repaints while it runs.
pub fn start_install<V: 'static>(
    cx: &mut Context<V>,
    done: impl FnOnce(&mut V, Result<ComponentStatus, DacpacError>, &mut Context<V>) + 'static,
) -> InstallRun {
    let mut settings = DacpacSettings::load();
    if settings.consent.is_none() {
        settings.accept(env!("CARGO_PKG_VERSION"));
        if let Err(error) = settings.save() {
            tracing::warn!(%error, "could not save the DACPAC consent");
        }
    }
    let run = InstallRun {
        cancel: CancelFlag::default(),
        progress: Arc::default(),
    };
    let (cancel, progress) = (run.cancel.clone(), run.progress.clone());
    let future = async move {
        components::install(&settings, &cancel, &mut |update| {
            if let Ok(mut slot) = progress.lock() {
                *slot = Some(update);
            }
        })
        .await
    };
    crate::tool_dialog::run_async_service(cx, future, done);
    let progress = run.progress.clone();
    cx.spawn(async move |this, cx| {
        let mut last = None;
        loop {
            cx.background_executor().timer(REFRESH).await;
            let now = progress.lock().ok().and_then(|p| p.clone());
            if now != last {
                last = now;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
            // The run holds the other end; once it is dropped the run is over.
            if Arc::strong_count(&progress) == 1 {
                break;
            }
        }
    })
    .detach();
    run
}

/// One line per thing to fetch (or already there), for the prompt and Settings.
pub fn component_lines(status: &ComponentStatus) -> Vec<String> {
    let mut lines = Vec::new();
    let Some(manifest) = &status.manifest else {
        return lines;
    };
    let dacfx = manifest.dacfx_version().unwrap_or("?");
    let total = manifest.packages.len();
    let missing = status.missing_packages.len();
    lines.push(if missing == 0 {
        format(
            "explorer.dacpac.setup.dacfx_installed",
            &[("version", dacfx), ("count", &total.to_string())],
        )
    } else {
        format(
            "explorer.dacpac.setup.dacfx_missing",
            &[
                ("version", dacfx),
                ("count", &total.saturating_sub(1).to_string()),
            ],
        )
    });
    let major = manifest.runtime_major.to_string();
    lines.push(match &status.runtime {
        Some(runtime) => {
            let key = match runtime.source {
                RuntimeSource::System => "explorer.dacpac.setup.runtime_system",
                RuntimeSource::Downloaded => "explorer.dacpac.setup.runtime_downloaded",
                RuntimeSource::Custom => "explorer.dacpac.setup.runtime_custom",
            };
            format(
                key,
                &[
                    ("version", &runtime.version),
                    ("path", &display_path(&runtime.dotnet)),
                ],
            )
        }
        None => format(
            "explorer.dacpac.setup.runtime_missing",
            &[("major", &major)],
        ),
    });
    lines
}

/// A path for reading, with the home folder shown as `~`.
pub fn display_path(path: &std::path::Path) -> String {
    match dirs::home_dir().and_then(|home| path.strip_prefix(home).ok().map(|rest| rest.to_owned()))
    {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Some(rest) => format!("~{}{}", std::path::MAIN_SEPARATOR, rest.display()),
        None => path.display().to_string(),
    }
}

#[cfg(test)]
mod display_path_tests {
    use super::display_path;

    #[test]
    fn shortens_the_home_folder_only() {
        let Some(home) = dirs::home_dir() else { return };
        let inside = home.join("Library").join("SQLLY");
        let shown = display_path(&inside);
        assert!(shown.starts_with('~'), "{shown}");
        assert!(shown.ends_with("SQLLY"), "{shown}");
        assert_eq!(display_path(&home), "~");
        let outside = std::path::Path::new("/opt/sqlly-components");
        assert_eq!(display_path(outside), outside.display().to_string());
    }
}
