//! Screen-reader announcements for status text that is otherwise only drawn.
//!
//! GPUI draws status lines ("Experiment finished…", "Exported 120 rows…") as
//! plain text, which a screen reader never hears unless the user goes looking
//! for it. [`announce`] asks the platform to speak a sentence once:
//!
//! - macOS posts `NSAccessibilityAnnouncementRequestedNotification` on the
//!   application with high priority, which VoiceOver reads out.
//! - Windows, Linux and the browser build do nothing yet. They would need a
//!   live region in an accessibility tree, which the app does not expose.
//!
//! A panel that renders its status from state keeps a [`StatusAnnouncer`] and
//! reports the current final status on every render; the announcer speaks a
//! status once when it first appears, not on every frame.

use std::cell::RefCell;
use std::collections::HashMap;

/// Speaks `text` through the platform's screen reader, if it has one we can
/// reach. Blank text is ignored. Call it on the UI thread.
pub fn announce(text: &str) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    speak(text);
}

#[cfg(test)]
fn speak(text: &str) {
    test_hook::record(text);
}

#[cfg(all(target_os = "macos", not(test)))]
fn speak(text: &str) {
    macos::announce(text);
}

#[cfg(not(any(test, target_os = "macos")))]
fn speak(_text: &str) {}

/// Remembers which status each slot last announced, so a status rendered on
/// every frame is spoken once when it appears. A slot whose status goes away
/// (a new run starts, the error is dismissed) forgets it, so the same
/// sentence is spoken again the next time it appears.
#[derive(Default)]
pub struct StatusAnnouncer {
    spoken: RefCell<HashMap<&'static str, String>>,
}

impl StatusAnnouncer {
    /// Reports `slot`'s current final status (`None` while it has none, for
    /// example while the operation runs). Announces it when it differs from
    /// the last one spoken for that slot; returns whether it did.
    pub fn observe(&self, slot: &'static str, status: Option<&str>) -> bool {
        let mut spoken = self.spoken.borrow_mut();
        match status.map(str::trim).filter(|status| !status.is_empty()) {
            None => {
                spoken.remove(slot);
                false
            }
            Some(status) if spoken.get(slot).is_some_and(|last| last == status) => false,
            Some(status) => {
                spoken.insert(slot, status.to_string());
                drop(spoken);
                announce(status);
                true
            }
        }
    }
}

#[cfg(all(target_os = "macos", not(test)))]
mod macos {
    use std::ffi::CString;

    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};

    /// `NSAccessibilityPriorityHigh`: interrupts lower-priority speech.
    const PRIORITY_HIGH: isize = 90;

    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {
        static NSAccessibilityAnnouncementRequestedNotification: *const AnyObject;
        static NSAccessibilityAnnouncementKey: *const AnyObject;
        static NSAccessibilityPriorityKey: *const AnyObject;
        fn NSAccessibilityPostNotificationWithUserInfo(
            element: *mut AnyObject,
            notification: *const AnyObject,
            user_info: *const AnyObject,
        );
    }

    pub(super) fn announce(text: &str) {
        let Ok(text) = CString::new(text.replace('\0', "")) else {
            return;
        };
        objc2::rc::autoreleasepool(|_| {
            // SAFETY: called on the main thread (GPUI's UI thread). Every
            // object here is autoreleased and only lives inside the pool;
            // the AppKit constants are immutable NSString globals.
            unsafe {
                let message: *mut AnyObject =
                    msg_send![class!(NSString), stringWithUTF8String: text.as_ptr()];
                let priority: *mut AnyObject =
                    msg_send![class!(NSNumber), numberWithInteger: PRIORITY_HIGH];
                let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
                if message.is_null() || priority.is_null() || app.is_null() {
                    return;
                }
                let keys = [NSAccessibilityAnnouncementKey, NSAccessibilityPriorityKey];
                let values = [message as *const AnyObject, priority as *const AnyObject];
                let user_info: *mut AnyObject = msg_send![
                    class!(NSDictionary),
                    dictionaryWithObjects: values.as_ptr(),
                    forKeys: keys.as_ptr(),
                    count: keys.len()
                ];
                if user_info.is_null() {
                    return;
                }
                NSAccessibilityPostNotificationWithUserInfo(
                    app,
                    NSAccessibilityAnnouncementRequestedNotification,
                    user_info,
                );
            }
        });
    }
}

/// Test builds record announcements here instead of reaching the platform.
#[cfg(test)]
pub mod test_hook {
    use std::cell::RefCell;

    thread_local! {
        static SPOKEN: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }

    pub(super) fn record(text: &str) {
        SPOKEN.with(|spoken| spoken.borrow_mut().push(text.to_string()));
    }

    /// Everything announced on this thread since the last call.
    pub fn take() -> Vec<String> {
        SPOKEN.with(|spoken| std::mem::take(&mut *spoken.borrow_mut()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_status_is_spoken_once_while_it_stays_on_screen() {
        test_hook::take();
        let announcer = StatusAnnouncer::default();
        assert!(announcer.observe("run", Some("Experiment finished.")));
        for _ in 0..5 {
            assert!(!announcer.observe("run", Some("Experiment finished.")));
        }
        assert_eq!(test_hook::take(), vec!["Experiment finished.".to_string()]);
    }

    #[test]
    fn the_same_status_is_spoken_again_after_it_clears() {
        test_hook::take();
        let announcer = StatusAnnouncer::default();
        announcer.observe("run", Some("Done."));
        announcer.observe("run", None);
        announcer.observe("run", Some("Done."));
        assert_eq!(
            test_hook::take(),
            vec!["Done.".to_string(), "Done.".to_string()]
        );
    }

    #[test]
    fn slots_are_independent_and_blank_text_is_silent() {
        test_hook::take();
        let announcer = StatusAnnouncer::default();
        announcer.observe("run", Some("Run done."));
        announcer.observe("export", Some("Exported."));
        announcer.observe("run", Some("Run done."));
        announcer.observe("export", Some("   "));
        announce("");
        assert_eq!(
            test_hook::take(),
            vec!["Run done.".to_string(), "Exported.".to_string()]
        );
    }
}
