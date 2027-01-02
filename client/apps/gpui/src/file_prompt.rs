//! Asks for one file or folder without holding the app.
//!
//! A blocking dialog runs the system's event loop inside the update that
//! opened it. The next frame or background message then finds the app in use,
//! and that ends the process. These dialogs answer later instead.

use std::path::{Path, PathBuf};

use gpui::{Context, Entity, PathPromptOptions, Window};
use gpui_component::WindowExt as _;
use gpui_component::input::{InputEvent, InputState};
use gpui_component::notification::Notification;

/// Asks for an existing file, or a folder when `folder` is set. `button` is
/// the text of the confirm button; `None` takes the system's own.
pub(crate) fn pick<V: 'static>(
    folder: bool,
    button: Option<String>,
    window: &Window,
    cx: &mut Context<V>,
    then: impl FnOnce(&mut V, PathBuf, &mut Window, &mut Context<V>) + 'static,
) {
    let answer = cx.prompt_for_paths(PathPromptOptions {
        files: !folder,
        directories: folder,
        multiple: false,
        prompt: button.map(Into::into),
    });
    cx.spawn_in(window, async move |this, cx| {
        let answer = answer.await.map(|paths| paths.map(first));
        this.update_in(cx, |this, window, cx| {
            finish(this, answer, window, cx, then);
        })
        .ok();
    })
    .detach();
}

/// Asks where to save a new file and suggests `name`.
pub(crate) fn save<V: 'static>(
    name: &str,
    window: &Window,
    cx: &mut Context<V>,
    then: impl FnOnce(&mut V, PathBuf, &mut Window, &mut Context<V>) + 'static,
) {
    let answer = cx.prompt_for_new_path(&crate::results::default_export_directory(), Some(name));
    cx.spawn_in(window, async move |this, cx| {
        let answer = answer.await;
        this.update_in(cx, |this, window, cx| {
            finish(this, answer, window, cx, then);
        })
        .ok();
    })
    .detach();
}

/// Puts a chosen path into a field as if it was typed. `set_value` alone sends
/// no change event, so a dialog that waits for one would miss the path.
pub(crate) fn enter(
    path: &Path,
    field: &Entity<InputState>,
    window: &mut Window,
    cx: &mut gpui::App,
) {
    let text = path.display().to_string();
    field.update(cx, |state, cx| {
        state.set_value(text, window, cx);
        cx.emit(InputEvent::Change);
    });
}

fn first(paths: Option<Vec<PathBuf>>) -> Option<PathBuf> {
    paths.and_then(|paths| paths.into_iter().next())
}

/// Hands a path on, does nothing on cancel, and says why there was no dialog:
/// a Linux desktop without a file chooser portal has none.
fn finish<V, E: std::fmt::Display, C>(
    this: &mut V,
    answer: Result<Result<Option<PathBuf>, E>, C>,
    window: &mut Window,
    cx: &mut Context<V>,
    then: impl FnOnce(&mut V, PathBuf, &mut Window, &mut Context<V>),
) {
    match answer {
        Ok(Ok(Some(path))) => then(this, path, window, cx),
        Ok(Ok(None)) | Err(_) => {}
        Ok(Err(error)) => {
            tracing::warn!(%error, "no file dialog");
            let text = no_dialog(&error.to_string(), cfg!(target_os = "linux"));
            window.push_notification(Notification::error(text), cx);
        }
    }
}

fn no_dialog(error: &str, linux: bool) -> String {
    if linux {
        crate::localization::format("dialog.file_portal_missing", &[("error", error)])
    } else {
        error.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::AppContext as _;

    struct Panel {
        picked: Option<PathBuf>,
        frames: usize,
    }

    impl gpui::Render for Panel {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
            gpui::div()
        }
    }

    #[gpui::test]
    fn the_app_goes_on_while_a_dialog_is_open(cx: &mut gpui::TestAppContext) {
        let (panel, cx) = cx.add_window_view(|_, _| Panel {
            picked: None,
            frames: 0,
        });
        panel.update_in(cx, |_, window, cx| {
            save("a.txt", window, cx, |this, path, _, _| {
                this.picked = Some(path);
            });
        });
        cx.run_until_parked();
        assert!(cx.did_prompt_for_new_path());
        panel.update(cx, |this, _| this.frames += 1);

        // Cancel first, then a real answer.
        cx.simulate_new_path_selection(|_| None);
        cx.run_until_parked();
        panel.read_with(cx, |this, _| assert_eq!(this.picked, None));

        panel.update_in(cx, |_, window, cx| {
            save("a.txt", window, cx, |this, path, _, _| {
                this.picked = Some(path);
            });
        });
        cx.run_until_parked();
        cx.simulate_new_path_selection(|folder| Some(folder.join("b.txt")));
        cx.run_until_parked();
        panel.read_with(cx, |this, _| {
            assert_eq!(this.frames, 1);
            let picked = this.picked.as_deref().expect("the answer arrived");
            assert!(picked.ends_with("b.txt"));
        });
    }

    #[gpui::test]
    fn a_chosen_path_counts_as_typed(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (panel, cx) = cx.add_window_view(|_, _| Panel {
            picked: None,
            frames: 0,
        });
        let _field = panel.update_in(cx, |_, window, cx| {
            let field = cx.new(|cx| InputState::new(window, cx));
            cx.subscribe(&field, |this, field, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.picked = Some(field.read(cx).value().to_string().into());
                }
            })
            .detach();
            enter(Path::new("/tmp/keys.redis"), &field, window, cx);
            field
        });
        cx.run_until_parked();
        panel.read_with(cx, |this, _| {
            assert_eq!(this.picked.as_deref(), Some(Path::new("/tmp/keys.redis")));
        });
    }

    #[test]
    fn a_missing_dialog_on_linux_names_the_packages() {
        let text = no_dialog("org.freedesktop.portal", true);
        assert!(text.contains("xdg-desktop-portal-gtk"), "{text}");
        assert!(text.contains("org.freedesktop.portal"), "{text}");
        assert_eq!(no_dialog("denied", false), "denied");
    }

    mod vendored {
        include!("../../../vendor/gpui-pre-macos/src/repeated_extension.rs");
    }

    #[test]
    fn only_an_extension_the_save_panel_added_twice_is_taken_off() {
        let twice = |name: &str| vendored::has_repeated_extension(name.as_bytes());
        for name in [
            ".sqlly-style.yml.yml",
            "a.b.sql.sql",
            "a.sql.sql",
            "a.sql.s",
        ] {
            assert!(twice(name), "{name}");
        }
        for name in [
            ".sqlly-style.yml",
            "a.b.sql",
            "a.sql",
            "keys",
            ".hidden",
            "a.tar.gz",
            "r.1.2.2",
        ] {
            assert!(!twice(name), "{name}");
        }
    }
}
