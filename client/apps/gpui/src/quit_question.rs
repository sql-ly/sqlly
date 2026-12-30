//! Work that is lost, or whose end nobody sees, when the app quits. It is
//! counted for the whole app: whichever window started it, and also after that
//! window has closed.

use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicUsize, Ordering},
};

use gpui::{AnyWindowHandle, App, Global};

use crate::localization::{format, text};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Work {
    DataChange,
    MaskedCopy,
    /// A masked copy that writes a script instead of filling a database.
    MaskedScript,
    /// A tab's COMMIT that the server has not answered.
    UnansweredCommit,
    /// Any other tool that writes to a server, see [`begin_job`].
    ServerJob,
    /// Changes in a tab's manual transaction that are not committed.
    OpenTransaction,
}

const ALL: [Work; 6] = [
    Work::DataChange,
    Work::MaskedCopy,
    Work::MaskedScript,
    Work::ServerJob,
    Work::UnansweredCommit,
    Work::OpenTransaction,
];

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
            Self::Work(Work::UnansweredCommit) => text("shell.commands.commit_quit_title"),
            Self::Work(Work::ServerJob) => text("shell.commands.job_quit_title"),
            Self::Work(Work::OpenTransaction) => text("shell.commands.transaction_quit_title"),
            Self::AiAnswer => text("shell.commands.ai_quit_title"),
        }
    }

    /// `jobs` are the running tools, see [`job_names`].
    pub(crate) fn description(self, jobs: &str) -> String {
        match self {
            Self::Work(Work::DataChange) => text("shell.commands.change_quit_description"),
            Self::Work(Work::MaskedCopy) => text("shell.commands.copy_quit_description"),
            Self::Work(Work::MaskedScript) => text("shell.commands.script_quit_description"),
            Self::Work(Work::UnansweredCommit) => text("shell.commands.commit_quit_description"),
            Self::Work(Work::ServerJob) => {
                format("shell.commands.job_quit_description", &[("job", jobs)])
            }
            Self::Work(Work::OpenTransaction) => {
                text("shell.commands.transaction_quit_description")
            }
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
            Self::Work(Work::OpenTransaction) => text("shell.commands.transaction_quit_cancel"),
            Self::Work(_) => text("shell.commands.change_quit_cancel"),
            Self::AiAnswer => text("shell.commands.ai_quit_cancel"),
        }
    }
}

#[derive(Default)]
struct Running {
    counts: [Arc<AtomicUsize>; ALL.len()],
    /// Catalog keys of the titles of the tools at work.
    jobs: Arc<Mutex<Vec<&'static str>>>,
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

/// Keeps a tool's title in the question until dropped.
pub(crate) struct JobGuard {
    title: &'static str,
    jobs: Arc<Mutex<Vec<&'static str>>>,
    _count: Guard,
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        let mut jobs = self.jobs.lock().expect("running jobs poisoned");
        if let Some(at) = jobs.iter().position(|title| *title == self.title) {
            jobs.swap_remove(at);
        }
    }
}

/// Like [`begin`], for a tool that writes to a server. `title` is the catalog
/// key of its title.
pub(crate) fn begin_job(title: &'static str, cx: &mut App) -> JobGuard {
    let count = begin(Work::ServerJob, cx);
    let jobs = cx.default_global::<Running>().jobs.clone();
    jobs.lock().expect("running jobs poisoned").push(title);
    JobGuard {
        title,
        jobs,
        _count: count,
    }
}

/// The titles for `{job}` in the user's language, each once.
pub(crate) fn job_names(cx: &App) -> String {
    let Some(running) = cx.try_global::<Running>() else {
        return String::new();
    };
    let mut titles = running.jobs.lock().expect("running jobs poisoned").clone();
    titles.sort_unstable();
    titles.dedup();
    let names: Vec<String> = titles.into_iter().map(crate::localization::text).collect();
    names.join(", ")
}

/// The count itself, for a thread that watches it.
#[cfg(test)]
pub(crate) fn counter(work: Work, cx: &mut App) -> Arc<AtomicUsize> {
    cx.default_global::<Running>().counts[work as usize].clone()
}

/// How many changes and copies are running, in all windows.
pub(crate) fn running(cx: &App) -> usize {
    cx.try_global::<Running>().map_or(0, |running| {
        // An open transaction waits for the user, it does not run.
        let work = ALL.iter().filter(|work| **work != Work::OpenTransaction);
        work.map(|work| running.counts[*work as usize].load(Ordering::SeqCst))
            .sum()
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
