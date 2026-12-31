//! A run needs a press of its own: while its shortcut is held down, the
//! repeats that the system sends start nothing. Where the system does not mark
//! a repeat, a press right after an earlier one is told from it only if the
//! release between them was seen.

use gpui::{Action, App, Div, KeystrokeEvent, Window};

/// Whether `action` runs statements, captures a plan, or asks before it does.
fn runs(action: &dyn Action) -> bool {
    macro_rules! is_any {
        ($($known:path),+ $(,)?) => {
            $(action.as_any().is::<$known>())||+
        };
    }
    let runs = is_any!(
        crate::editor::ExecuteQuery,
        crate::app::ExecuteActiveQuery,
        crate::app::ExecuteActiveQueryKeepResults,
        crate::app::RefreshResults,
        crate::app::RunPicker,
        crate::app::RunOnTargets,
        crate::app::RunSqlFile,
        crate::app::RunNotebookCell,
        crate::app::RunAllNotebookCells,
        crate::notebook::RunCellAndAdvance,
        crate::notebook::RunCellAndInsertBelow,
        crate::app::ExecutionPlanViewer,
        crate::app::EstimatedPlanViewer,
        crate::app::ExplainProfile,
        crate::app::RunQuickActionSlot1,
        crate::app::RunQuickActionSlot2,
        crate::app::RunQuickActionSlot3,
        crate::app::RunQuickActionSlot4,
        crate::app::RunQuickActionSlot5,
        crate::app::RunQuickActionSlot6,
        crate::app::RunQuickActionSlot7,
        crate::app::RunQuickActionSlot8,
        crate::app::RunQuickActionSlot9,
    );
    #[cfg(not(target_arch = "wasm32"))]
    let runs = runs
        || is_any!(
            crate::plsql_debugger::keys::Continue,
            crate::plsql_debugger::keys::RunToCursor,
        );
    runs
}

/// Watches the keys of every window. A repeat goes no further when its
/// shortcut, as it is set now, runs something. All other keys repeat.
pub fn install(cx: &mut App) {
    cx.intercept_keystrokes(|event, window, cx| {
        if is_repeat(event, window, cx) && is_for_a_run(event, cx) {
            cx.stop_propagation();
            #[cfg(any(test, not(any(target_os = "macos", target_arch = "wasm32"))))]
            say_if_unsure(window, cx);
        }
    })
    .detach();
}

fn is_for_a_run(event: &KeystrokeEvent, cx: &App) -> bool {
    let keymap = cx.key_bindings();
    let input = std::slice::from_ref(&event.keystroke);
    let (bindings, _) = keymap
        .borrow()
        .bindings_for_input(input, &event.context_stack);
    bindings.iter().any(|binding| runs(binding.action()))
}

/// macOS says so itself. It does not always report that a key was released
/// while Command is down, so that can't be counted on there.
#[cfg(all(target_os = "macos", not(test)))]
fn is_repeat(_event: &KeystrokeEvent, _window: &Window, _cx: &mut App) -> bool {
    use objc2::runtime::{AnyObject, Bool};
    use objc2::{class, msg_send};

    const KEY_DOWN: usize = 10;
    // SAFETY: called on the main thread (GPUI's UI thread), and `isARepeat`
    // is only sent to a key event, which it is defined for.
    unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        if app.is_null() {
            return false;
        }
        let event: *mut AnyObject = msg_send![app, currentEvent];
        if event.is_null() {
            return false;
        }
        let kind: usize = msg_send![event, type];
        if kind != KEY_DOWN {
            return false;
        }
        let repeat: Bool = msg_send![event, isARepeat];
        repeat.as_bool()
    }
}

/// The browser says so in the event that it is handling.
#[cfg(target_arch = "wasm32")]
fn is_repeat(_event: &KeystrokeEvent, _window: &Window, _cx: &mut App) -> bool {
    let get = |of: &wasm_bindgen::JsValue, name: &str| js_sys::Reflect::get(of, &name.into()).ok();
    get(&js_sys::global(), "event")
        .filter(|event| event.is_object())
        .and_then(|event| get(&event, "repeat"))
        .and_then(|repeat| repeat.as_bool())
        .unwrap_or(false)
}

#[cfg(any(test, not(any(target_os = "macos", target_arch = "wasm32"))))]
fn is_repeat(event: &KeystrokeEvent, window: &Window, cx: &mut App) -> bool {
    if event.keystroke.is_modifier_key() {
        return false;
    }
    let now = cx.background_executor().now();
    cx.default_global::<tracked::Held>().press(
        &event.keystroke.key,
        window.window_handle().window_id(),
        now,
    )
}

/// A press soon after the first looks like a repeat where no release is
/// reported, or was missed because the window had been left. The person reads
/// in the window of that press that it ran nothing.
#[cfg(any(test, not(any(target_os = "macos", target_arch = "wasm32"))))]
fn say_if_unsure(window: &Window, cx: &mut App) {
    if !cx.default_global::<tracked::Held>().unsure {
        return;
    }
    // The window is in use until the key was handled.
    let window = window.window_handle();
    cx.defer(move |cx| {
        let _ = window.update(cx, |root, window, cx| {
            let Ok(root) = root.downcast::<gpui_component::Root>() else {
                return;
            };
            let view = root.read(cx).view().clone();
            match view.downcast::<crate::app::AppView>() {
                Ok(app) => app.update(cx, |app, cx| app.say_key_is_held(cx)),
                // A window of its own, such as a result: it has no status bar.
                Err(_) => {
                    use gpui_component::WindowExt as _;
                    let says = crate::localization::text("shell.commands.shortcut_held");
                    window.push_notification(
                        gpui_component::notification::Notification::info(says),
                        cx,
                    );
                }
            }
        });
    });
}

/// Lets `root` report released keys, where the system does not tell a repeat.
pub fn note_releases(root: Div) -> Div {
    #[cfg(any(test, not(any(target_os = "macos", target_arch = "wasm32"))))]
    let root = gpui::InteractiveElement::capture_key_up(root, |event, window, cx| {
        let now = cx.background_executor().now();
        let id = window.window_handle().window_id();
        let held = cx.default_global::<tracked::Held>();
        held.release(&event.keystroke.key, id, now);
        if held.watch(id) {
            watch_activation(window, cx);
        }
    });
    root
}

/// While another window is in front, a release goes there.
#[cfg(any(test, not(any(target_os = "macos", target_arch = "wasm32"))))]
fn watch_activation(window: &mut Window, cx: &mut App) {
    let Some(root) = window.root::<gpui_component::Root>().flatten() else {
        return;
    };
    root.update(cx, |_, cx| {
        cx.observe_window_activation(window, |_, window, cx| {
            if !window.is_window_active() {
                let id = window.window_handle().window_id();
                cx.default_global::<tracked::Held>().left(id);
            }
        })
        .detach();
    });
}

#[cfg(any(test, not(any(target_os = "macos", target_arch = "wasm32"))))]
mod tracked {
    use std::collections::HashSet;
    use std::time::{Duration, Instant};

    use gpui::WindowId;

    /// Longer than any system waits before the first repeat of a key. Whether
    /// or not the window reports releases, a press after this time counts: a
    /// release that was missed holds nothing up for longer.
    const FIRST_REPEAT: Duration = Duration::from_millis(1200);

    /// Longer than the time between two later repeats. Used only where no
    /// release is reported: elsewhere the key is held until it is.
    const NEXT_REPEAT: Duration = Duration::from_millis(300);

    /// X11 sends each repeat as a release and a press right after it.
    const RELEASED_FOR_A_REPEAT: Duration = if cfg!(target_os = "linux") {
        Duration::from_millis(10)
    } else {
        Duration::ZERO
    };

    /// The key that was pressed last.
    #[derive(Default)]
    pub(super) struct Held {
        key: String,
        pressed: Option<Instant>,
        released: Option<Instant>,
        repeating: bool,
        /// The windows that report a release, each until it is left.
        reporting: HashSet<WindowId>,
        /// The windows that say when they are left.
        watched: HashSet<WindowId>,
        /// Whether the last press may have been the person's own after all.
        pub(super) unsure: bool,
    }

    impl gpui::Global for Held {}

    impl Held {
        /// Whether this press only repeats the one before.
        pub(super) fn press(&mut self, key: &str, window: WindowId, now: Instant) -> bool {
            self.press_after(key, window, now, RELEASED_FOR_A_REPEAT)
        }

        pub(super) fn press_after(
            &mut self,
            key: &str,
            window: WindowId,
            now: Instant,
            gap: Duration,
        ) -> bool {
            let reports = self.reporting.contains(&window);
            let limit = if self.repeating && !reports {
                NEXT_REPEAT
            } else {
                FIRST_REPEAT
            };
            let down = match self.released {
                Some(at) => now.duration_since(at) < gap,
                None => true,
            };
            let repeat = down
                && self.key == key
                && self
                    .pressed
                    .is_some_and(|at| now.duration_since(at) < limit);
            self.unsure = repeat && !self.repeating && !reports;
            self.repeating = repeat;
            if self.key != key {
                self.key = key.to_string();
            }
            self.pressed = Some(now);
            self.released = None;
            repeat
        }

        pub(super) fn release(&mut self, key: &str, window: WindowId, now: Instant) {
            self.reporting.insert(window);
            if self.key == key {
                self.released = Some(now);
            }
        }

        /// Whether `window` is new here, so that it is to be watched.
        pub(super) fn watch(&mut self, window: WindowId) -> bool {
            self.watched.insert(window)
        }

        /// `window` lost the keyboard. The key may still be down, so it does
        /// not count as released; but its release may be missed from now on.
        pub(super) fn left(&mut self, window: WindowId) {
            self.reporting.remove(&window);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use gpui::WindowId;

    use super::tracked::Held;

    #[test]
    fn a_key_repeats_until_it_is_released() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let here = WindowId::from(1);
        let mut held = Held::default();
        held.release("a", here, at(0));
        assert!(!held.press("enter", here, at(0)));
        // The first repeat takes longest, and a busy window reads them late.
        for repeat in [1000, 1030, 1700] {
            assert!(held.press("enter", here, at(repeat)));
            assert!(!held.unsure);
        }
        // Another key that was let go meanwhile is not this one.
        held.release("a", here, at(1710));
        assert!(held.press("enter", here, at(1730)));
        held.release("enter", here, at(1740));
        assert!(!held.press("enter", here, at(1790)));
        assert!(!held.press("f5", here, at(1795)));
        assert!(!held.press("enter", here, at(1800)));
        // Its release was never reported.
        assert!(!held.press("enter", here, at(3100)));
    }

    #[test]
    fn a_press_counts_soon_where_no_release_is_reported() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let there = WindowId::from(2);
        let mut held = Held::default();
        held.release("a", WindowId::from(1), at(0));
        assert!(!held.press("enter", there, at(0)));
        assert!(held.press("enter", there, at(500)));
        assert!(held.unsure, "said once");
        for repeat in [533, 566, 600] {
            assert!(held.press("enter", there, at(repeat)));
            assert!(!held.unsure);
        }
        assert!(!held.press("enter", there, at(950)));
    }

    #[test]
    fn a_press_after_a_missed_release_is_said() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let here = WindowId::from(1);
        let mut held = Held::default();
        held.release("a", here, at(0));
        assert!(!held.press("enter", here, at(0)));
        held.left(here);
        assert!(held.press("enter", here, at(700)), "it may still be down");
        assert!(held.unsure);
        // The window reports again, and the next press is told from a repeat.
        held.release("enter", here, at(750));
        assert!(!held.press("enter", here, at(800)));
        held.left(here);
        assert!(!held.press("enter", here, at(2100)));
    }

    #[test]
    fn a_release_sent_with_a_repeat_is_none() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let gap = Duration::from_millis(10);
        let here = WindowId::from(1);
        let mut held = Held::default();
        assert!(!held.press_after("enter", here, at(0), gap));
        for repeat in [500, 530, 560] {
            held.release("enter", here, at(repeat));
            assert!(held.press_after("enter", here, at(repeat), gap));
        }
        held.release("enter", here, at(600));
        assert!(!held.press_after("enter", here, at(640), gap));
    }
}
