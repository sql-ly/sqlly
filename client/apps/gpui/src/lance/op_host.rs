//! Async plumbing shared by every Lance Studio panel.
//!
//! Each panel runs backend calls on the shared tokio runtime from a
//! background executor thread and applies the result on the UI thread. An
//! [`OperationState`] gives every call a generation and a cancellation
//! token, so a late result from a superseded, cancelled or closed operation
//! is dropped instead of overwriting newer state.

use std::future::Future;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use gpui::{AppContext as _, ClipboardItem, Context, Subscription, Task, Window};
use sqlly_lance::CancellationToken;

use super::backend::BackendError;
use super::management::lance_error_kind;
use super::management_backend::{ManagementError, ManagementResult};
use super::view_model::{LanceErrorKind, OperationState};

/// The per-panel half of the harness: a panel reports whether it has been
/// shut down and gets operation spawning and failure bookkeeping for its
/// [`ManagementError`]-returning backend calls.
pub(super) trait LanceOpHost: Sized + 'static {
    /// `true` once the panel has been shut down; nothing new may start.
    fn is_closed(&self) -> bool;

    /// Runs one backend call under `operation` and hands the result to
    /// `apply` on the UI thread. See [`spawn_operation`].
    fn spawn_operation<T, Fut>(
        &mut self,
        operation: fn(&mut Self) -> &mut OperationState,
        run: impl FnOnce(CancellationToken) -> Fut + Send + 'static,
        apply: impl FnOnce(&mut Self, u64, ManagementResult<T>, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) where
        T: Send + 'static,
        Fut: Future<Output = ManagementResult<T>> + Send + 'static,
    {
        if self.is_closed() {
            return;
        }
        spawn_operation(self, cx, operation, run, apply);
    }

    /// [`record_failure`] for a [`ManagementError`], classified by
    /// [`lance_error_kind`].
    fn fail(
        error: &mut Option<ManagementError>,
        operation: &mut OperationState,
        generation: u64,
        source: ManagementError,
    ) -> bool {
        let kind = lance_error_kind(&source);
        record_failure(error, operation, generation, kind, source)
    }
}

/// Runs `work` on the tokio runtime from a background thread, then hands its
/// output to `apply` on the UI thread. `apply` never runs once the view is
/// gone. The task is detached; callers that must be able to drop it use
/// [`spawn_tracked`].
pub(super) fn spawn_blocking<V, T>(
    cx: &mut Context<V>,
    work: impl Future<Output = T> + Send + 'static,
    apply: impl FnOnce(&mut V, T, &mut Context<V>) + 'static,
) where
    V: 'static,
    T: Send + 'static,
{
    spawn_tracked(cx, work, apply).detach();
}

/// [`spawn_blocking`] that returns the task instead of detaching it.
/// Dropping the task abandons the work and skips `apply`.
pub(super) fn spawn_tracked<V, T>(
    cx: &mut Context<V>,
    work: impl Future<Output = T> + Send + 'static,
    apply: impl FnOnce(&mut V, T, &mut Context<V>) + 'static,
) -> Task<()>
where
    V: 'static,
    T: Send + 'static,
{
    // Run on a tokio blocking thread: Lance futures are too deep for gpui's
    // background threads (see `crate::run_on_tokio`). Tests keep the gpui
    // executor, whose test dispatcher runs this deterministically on the
    // test thread (no GCD stacks there).
    #[cfg(not(test))]
    let task = crate::run_on_tokio(work);
    #[cfg(test)]
    let task = cx.background_spawn(async move { crate::tokio_handle().block_on(work) });
    cx.spawn(async move |this, cx| {
        let output = task.await;
        this.update(cx, |this, cx| apply(this, output, cx)).ok();
    })
}

/// Begins `operation` (cancelling whatever it was running), runs `run` with
/// the fresh cancellation token, and hands the output plus its generation to
/// `apply`. Returns the generation, or `None` when the operation is closed.
/// `apply` decides success or failure with [`OperationState::succeed`] or
/// [`record_failure`], both of which reject a stale generation.
pub(super) fn spawn_operation<V, T, Fut>(
    view: &mut V,
    cx: &mut Context<V>,
    operation: fn(&mut V) -> &mut OperationState,
    run: impl FnOnce(CancellationToken) -> Fut + Send + 'static,
    apply: impl FnOnce(&mut V, u64, T, &mut Context<V>) + 'static,
) -> Option<u64>
where
    V: 'static,
    T: Send + 'static,
    Fut: Future<Output = T> + Send + 'static,
{
    let (generation, cancellation) = operation(view).begin()?;
    spawn_blocking(
        cx,
        async move { run(cancellation).await },
        move |view, output, cx| apply(view, generation, output, cx),
    );
    cx.notify();
    Some(generation)
}

/// Settles `generation` as failed with `kind` and keeps `error` for display
/// unless it was a cancellation. Returns `false` (and leaves `slot` alone)
/// when the generation is stale.
pub(super) fn record_failure<E>(
    slot: &mut Option<E>,
    operation: &mut OperationState,
    generation: u64,
    kind: LanceErrorKind,
    error: E,
) -> bool {
    if !operation.fail(generation, kind) {
        return false;
    }
    *slot = (kind != LanceErrorKind::Cancelled).then_some(error);
    true
}

/// Requests cancellation of every running operation; `true` when any was.
pub(super) fn cancel_all(operations: &mut [&mut OperationState]) -> bool {
    operations
        .iter_mut()
        .fold(false, |cancelled, operation| operation.cancel() | cancelled)
}

/// Closes every operation: running work is cancelled and late results are
/// rejected from now on.
pub(super) fn close_all(operations: &mut [&mut OperationState]) {
    for operation in operations {
        operation.close();
    }
}

/// Waits for a native path dialog and hands the chosen path to `apply`. A
/// dismissed or failed dialog does nothing. Keep the returned task in the
/// view: replacing it discards the older dialog's answer and dropping it on
/// shutdown stops a late answer from reaching a closed panel.
pub(super) fn await_path<V, E1, E2>(
    cx: &mut Context<V>,
    prompt: impl Future<Output = Result<Result<Option<PathBuf>, E1>, E2>> + 'static,
    apply: impl FnOnce(&mut V, PathBuf, &mut Context<V>) + 'static,
) -> Task<()>
where
    V: 'static,
    E1: 'static,
    E2: 'static,
{
    cx.spawn(async move |this, cx| {
        if let Ok(Ok(Some(path))) = prompt.await {
            this.update(cx, |this, cx| apply(this, path, cx)).ok();
        }
    })
}

/// The first path of a multi-path dialog answer, in the shape
/// [`await_path`] expects.
pub(super) async fn first_path<E1, E2>(
    prompt: impl Future<Output = Result<Result<Option<Vec<PathBuf>>, E1>, E2>>,
) -> Result<Result<Option<PathBuf>, E1>, E2> {
    prompt
        .await
        .map(|answer| answer.map(|paths| paths.and_then(|paths| paths.into_iter().next())))
}

/// Default directory for Save / Export file dialogs across Lance panels.
pub(crate) fn default_export_directory() -> PathBuf {
    crate::results::default_export_directory()
}

/// Opens a native single-file picker and hands the chosen path to `apply`.
#[allow(dead_code)]
pub(crate) fn pick_file<V: 'static>(
    cx: &mut Context<V>,
    prompt_key: &'static str,
    apply: impl FnOnce(&mut V, PathBuf, &mut Context<V>) + 'static,
) -> Task<()> {
    pick_path(cx, true, false, prompt_key, apply)
}

/// Opens a native single-directory picker and hands the chosen path to `apply`.
#[allow(dead_code)]
pub(crate) fn pick_directory<V: 'static>(
    cx: &mut Context<V>,
    prompt_key: &'static str,
    apply: impl FnOnce(&mut V, PathBuf, &mut Context<V>) + 'static,
) -> Task<()> {
    pick_path(cx, false, true, prompt_key, apply)
}

/// Opens a native single-path picker configured for files and/or directories.
pub(crate) fn pick_path<V: 'static>(
    cx: &mut Context<V>,
    files: bool,
    directories: bool,
    prompt_key: &'static str,
    apply: impl FnOnce(&mut V, PathBuf, &mut Context<V>) + 'static,
) -> Task<()> {
    let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
        files,
        directories,
        multiple: false,
        prompt: Some(crate::localization::text(prompt_key).into()),
    });
    await_path(cx, first_path(rx), apply)
}

/// Failure from [`read_bounded_bytes`] / [`read_bounded_text`].
#[allow(dead_code)]
#[derive(Debug)]
pub(crate) enum BoundedReadError {
    Cancelled,
    TooLarge { max_bytes: u64 },
    Io(std::io::Error),
    InvalidUtf8(std::string::FromUtf8Error),
}

impl std::fmt::Display for BoundedReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => f.write_str("cancelled"),
            Self::TooLarge { max_bytes } => {
                write!(f, "file exceeds maximum size of {max_bytes} bytes")
            }
            Self::Io(error) => error.fmt(f),
            Self::InvalidUtf8(error) => error.fmt(f),
        }
    }
}

/// Reads at most `max_bytes` from `path` with cancellation checks before open
/// and between chunks. Rejects files whose metadata length or read bytes exceed
/// `max_bytes` without loading the whole file into memory.
#[allow(dead_code)]
pub(crate) fn read_bounded_bytes(
    path: &Path,
    max_bytes: u64,
    cancellation: &CancellationToken,
) -> Result<Vec<u8>, BoundedReadError> {
    if cancellation.is_cancelled() {
        return Err(BoundedReadError::Cancelled);
    }
    let file = std::fs::File::open(path).map_err(BoundedReadError::Io)?;
    let meta = file.metadata().map_err(BoundedReadError::Io)?;
    if meta.len() > max_bytes {
        return Err(BoundedReadError::TooLarge { max_bytes });
    }
    let cap = usize::try_from(meta.len().min(max_bytes)).unwrap_or(0);
    let mut out = Vec::with_capacity(cap);
    let mut reader = file.take(max_bytes.saturating_add(1));
    let mut chunk = [0u8; 64 * 1024];
    loop {
        if cancellation.is_cancelled() {
            return Err(BoundedReadError::Cancelled);
        }
        let n = reader.read(&mut chunk).map_err(BoundedReadError::Io)?;
        if n == 0 {
            break;
        }
        if (out.len() as u64).saturating_add(n as u64) > max_bytes {
            return Err(BoundedReadError::TooLarge { max_bytes });
        }
        out.extend_from_slice(&chunk[..n]);
    }
    Ok(out)
}

/// Reads a UTF-8 text file bounded to `max_bytes` with cancellation checks.
#[allow(dead_code)]
pub(crate) fn read_bounded_text(
    path: &Path,
    max_bytes: u64,
    cancellation: &CancellationToken,
) -> Result<String, BoundedReadError> {
    let bytes = read_bounded_bytes(path, max_bytes, cancellation)?;
    String::from_utf8(bytes).map_err(BoundedReadError::InvalidUtf8)
}

/// Observes application language / catalog changes for a view so it can
/// rebuild localized labels or cached grids.
#[allow(dead_code)]
pub(crate) fn observe_localization_changed<T: 'static>(
    window: &mut Window,
    cx: &mut Context<T>,
    on_change: impl Fn(&mut T, &mut Window, &mut Context<T>) + 'static,
) -> Subscription {
    cx.observe_global_in::<crate::localization::LocalizationChanged>(window, on_change)
}

/// Writes `text` to the system clipboard.
#[allow(dead_code)]
pub(crate) fn copy_text_with_clipboard(text: impl Into<String>, cx: &mut gpui::App) {
    cx.write_to_clipboard(ClipboardItem::new_string(text.into()));
}

/// Asks where to save, then builds the file body and writes it, both off the
/// UI thread, under `operation`. `apply` receives `Ok(Some(path))` once the
/// file is written, `Ok(None)` when the dialog was dismissed or cancelled, and
/// the error otherwise. `build` sees the operation's cancellation token and
/// should return early when it is cancelled.
pub(super) fn save_file_as<V, E>(
    view: &mut V,
    cx: &mut Context<V>,
    operation: fn(&mut V) -> &mut OperationState,
    suggested_name: &str,
    build: impl FnOnce(&CancellationToken) -> Result<String, E> + Send + 'static,
    io_error: fn(String) -> E,
    apply: impl FnOnce(&mut V, u64, Result<Option<PathBuf>, E>, &mut Context<V>) + 'static,
) -> Option<u64>
where
    V: 'static,
    E: Send + 'static,
{
    let (generation, cancellation) = operation(view).begin()?;
    let default_dir = default_export_directory();
    let prompt = cx.prompt_for_new_path(&default_dir, Some(suggested_name));
    cx.spawn(async move |this, cx| {
        // The dialog is awaited on the UI executor so no worker thread sits
        // blocked while the user picks a file.
        let path = prompt.await.ok().and_then(Result::ok).flatten();
        let result = match path {
            None => Ok(None),
            Some(_) if cancellation.is_cancelled() => Ok(None),
            Some(path) => {
                cx.background_spawn(async move {
                    if cancellation.is_cancelled() {
                        return Ok(None);
                    }
                    let body = build(&cancellation)?;
                    if cancellation.is_cancelled() {
                        return Ok(None);
                    }
                    std::fs::write(&path, body)
                        .map_err(|error| io_error(format!("{}: {error}", path.display())))?;
                    Ok(Some(path))
                })
                .await
            }
        };
        this.update(cx, |this, cx| apply(this, generation, result, cx))
            .ok();
    })
    .detach();
    cx.notify();
    Some(generation)
}

/// A finished replay or code export, for the panel's success line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ExportSuccess {
    pub replay: bool,
    pub path: String,
}

/// The state a replay/code export touches, borrowed from the panel.
pub(super) struct ExportSlots<'a> {
    pub operation: &'a mut OperationState,
    pub error: &'a mut Option<BackendError>,
    pub success: &'a mut Option<ExportSuccess>,
}

/// A panel that exports replay bundles or generated code (Retrieval
/// Detective, Search Lab).
pub(super) trait ExportHost: 'static {
    fn export_slots(&mut self) -> ExportSlots<'_>;
}

/// Asks for a destination, builds the export body with `build` off the UI
/// thread and writes it. A dismissed dialog or a cancelled operation counts
/// as cancelled; any other failure is kept for the panel to show.
pub(super) fn start_file_export<V: ExportHost>(
    view: &mut V,
    cx: &mut Context<V>,
    suggested_name: &str,
    replay: bool,
    build: impl FnOnce() -> Result<String, BackendError> + Send + 'static,
) {
    let slots = view.export_slots();
    *slots.error = None;
    *slots.success = None;
    save_file_as(
        view,
        cx,
        |view| view.export_slots().operation,
        suggested_name,
        move |cancellation| {
            if cancellation.is_cancelled() {
                return Err(BackendError::cancelled());
            }
            build()
        },
        |message| BackendError::new(LanceErrorKind::Failed, message),
        move |view, generation, result, cx| {
            let slots = view.export_slots();
            match result {
                Ok(Some(path)) => {
                    if slots.operation.succeed(generation) {
                        *slots.success = Some(ExportSuccess {
                            replay,
                            path: path.display().to_string(),
                        });
                    }
                }
                Ok(None) => {
                    slots.operation.fail(generation, LanceErrorKind::Cancelled);
                }
                Err(error) => {
                    let kind = error.kind;
                    record_failure(slots.error, slots.operation, generation, kind, error);
                }
            }
            cx.notify();
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_all_reports_whether_anything_was_running() {
        let mut idle = OperationState::default();
        let mut running = OperationState::default();
        assert!(!cancel_all(&mut [&mut idle]));
        running.begin().expect("open operation");
        assert!(cancel_all(&mut [&mut idle, &mut running]));
        assert!(!cancel_all(&mut [&mut idle, &mut running]));
    }

    #[test]
    fn close_all_rejects_later_work() {
        let mut first = OperationState::default();
        let mut second = OperationState::default();
        let (generation, cancellation) = first.begin().expect("open operation");
        close_all(&mut [&mut first, &mut second]);
        assert!(cancellation.is_cancelled());
        assert!(!first.succeed(generation));
        assert!(second.begin().is_none());
    }

    #[test]
    fn record_failure_keeps_errors_but_not_cancellations() {
        let mut operation = OperationState::default();
        let mut slot = None;
        let (generation, _) = operation.begin().expect("open operation");
        assert!(record_failure(
            &mut slot,
            &mut operation,
            generation,
            LanceErrorKind::Failed,
            "boom"
        ));
        assert_eq!(slot, Some("boom"));

        let (generation, _) = operation.begin().expect("open operation");
        assert!(record_failure(
            &mut slot,
            &mut operation,
            generation,
            LanceErrorKind::Cancelled,
            "cancelled"
        ));
        assert_eq!(slot, None);
    }

    #[test]
    fn record_failure_ignores_a_stale_generation() {
        let mut operation = OperationState::default();
        let mut slot = Some("current");
        let (stale, _) = operation.begin().expect("open operation");
        operation.begin().expect("open operation");
        assert!(!record_failure(
            &mut slot,
            &mut operation,
            stale,
            LanceErrorKind::Failed,
            "late"
        ));
        assert_eq!(slot, Some("current"));
    }

    #[test]
    fn first_path_picks_the_first_answer() {
        let answer: Result<Result<Option<Vec<PathBuf>>, ()>, ()> =
            Ok(Ok(Some(vec![PathBuf::from("a"), PathBuf::from("b")])));
        let first = futures::executor::block_on(first_path(async { answer }));
        assert_eq!(first, Ok(Ok(Some(PathBuf::from("a")))));
    }

    #[test]
    fn read_bounded_enforces_size_limit_and_cancellation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("sample.txt");
        std::fs::write(&file, "hello world").expect("write");

        let token = CancellationToken::new();
        assert_eq!(
            read_bounded_text(&file, 11, &token).expect("exact limit succeeds"),
            "hello world"
        );
        assert!(matches!(
            read_bounded_bytes(&file, 5, &token),
            Err(BoundedReadError::TooLarge { max_bytes: 5 })
        ));

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(matches!(
            read_bounded_bytes(&file, 64, &cancelled),
            Err(BoundedReadError::Cancelled)
        ));
    }

    #[test]
    fn default_export_directory_is_non_empty() {
        assert!(!default_export_directory().as_os_str().is_empty());
    }
}
