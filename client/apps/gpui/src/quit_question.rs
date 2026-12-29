//! Work that is lost, or whose end nobody sees, when the app quits. It is
//! counted for the whole app: whichever window started it, and also after that
//! window has closed.

use std::sync::{
    Arc, Weak,
    atomic::{AtomicUsize, Ordering},
};

use gpui::{AnyWindowHandle, App, Global};

use crate::localization::text;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Work {
    DataChange,
    MaskedCopy,
    /// A masked copy that writes a script instead of filling a database.
    MaskedScript,
}

const ALL: [Work; 3] = [Work::DataChange, Work::MaskedCopy, Work::MaskedScript];

/// What the question is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Question {
    Work(Work),
    AiAnswer,
}

impl Question {
    pub(crate) fn title(self) -> String {
        match self {
            Self::Work(Work::DataChange) => text("shell.commands.change_quit_title"),
            Self::Work(Work::MaskedCopy | Work::MaskedScript) => {
                text("shell.commands.copy_quit_title")
            }
            Self::AiAnswer => text("shell.commands.ai_quit_title"),
        }
    }

    pub(crate) fn description(self) -> String {
        match self {
            Self::Work(Work::DataChange) => text("shell.commands.change_quit_description"),
            Self::Work(Work::MaskedCopy) => text("shell.commands.copy_quit_description"),
            Self::Work(Work::MaskedScript) => text("shell.commands.script_quit_description"),
            Self::AiAnswer => text("shell.commands.ai_quit_description"),
        }
    }

    pub(crate) fn quit(self) -> String {
        match self {
            Self::Work(_) => text("shell.commands.change_quit_confirm"),
            Self::AiAnswer => text("shell.commands.ai_quit_confirm"),
        }
    }

    pub(crate) fn wait(self) -> String {
        match self {
            Self::Work(_) => text("shell.commands.change_quit_cancel"),
            Self::AiAnswer => text("shell.commands.ai_quit_cancel"),
        }
    }
}

#[derive(Default)]
struct Running {
    counts: [Arc<AtomicUsize>; ALL.len()],
    /// The question on screen, for as long as its dialog lives.
    asked: Option<(Weak<()>, AnyWindowHandle)>,
}

impl Global for Running {}

/// Counts as running until dropped. Move it into the work itself.
pub(crate) struct Guard(Arc<AtomicUsize>);

impl Drop for Guard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

pub(crate) fn begin(work: Work, cx: &mut App) -> Guard {
    let count = cx.default_global::<Running>().counts[work as usize].clone();
    count.fetch_add(1, Ordering::SeqCst);
    Guard(count)
}

/// The count itself, for a thread that watches it.
#[cfg(test)]
pub(crate) fn counter(work: Work, cx: &mut App) -> Arc<AtomicUsize> {
    cx.default_global::<Running>().counts[work as usize].clone()
}

/// How many changes and copies are running, in all windows.
pub(crate) fn running(cx: &App) -> usize {
    cx.try_global::<Running>().map_or(0, |running| {
        let counts = running.counts.iter();
        counts.map(|count| count.load(Ordering::SeqCst)).sum()
    })
}

/// The questions of all that is running, the most serious first.
pub(crate) fn questions(cx: &App) -> Vec<Question> {
    let Some(running) = cx.try_global::<Running>() else {
        return Vec::new();
    };
    ALL.into_iter()
        .filter(|work| running.counts[*work as usize].load(Ordering::SeqCst) > 0)
        .map(Question::Work)
        .collect()
}

/// Notes a new question in `window`. The dialog keeps what this returns; while
/// it does, [`already_asked`] finds it.
pub(crate) fn asking(window: AnyWindowHandle, cx: &mut App) -> Arc<()> {
    let open = Arc::new(());
    cx.default_global::<Running>().asked = Some((Arc::downgrade(&open), window));
    open
}

/// The window that shows the question already.
pub(crate) fn already_asked(cx: &App) -> Option<AnyWindowHandle> {
    let (open, window) = cx.try_global::<Running>()?.asked.as_ref()?;
    open.upgrade().is_some().then_some(*window)
}
