//! Publish: turn a notebook run into a report people open in a browser.
//!
//! The surface edits one `PublishSpec` and always shows what the file would
//! hold and what is kept back, from the same model the file is written from.
//! Nothing is sent from here; sending is a job's work.

mod model;
mod view;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{AnyView, App, ClipboardItem, Context, Entity, PathPromptOptions, Subscription, Window};
use gpui_component::input::{InputEvent, InputState};
use sqlly_services::notebook::Cell;
use sqlly_services::notebook::cells::layout::Logo;
use sqlly_services::publish::spec::can_publish;
use sqlly_services::publish::{CellChoice, Manifest, PublishLabels, PublishSpec, Takeaway};
use sqlly_services::report::ReportLabels;
use sqlly_services::tool_read::ReadError;

use self::model::{Masking, Problem, SharedSource, Words};
use super::WorkbenchContext;
use super::kit::{self, CancelOnDrop, Load};
use crate::localization;

pub fn build(ctx: WorkbenchContext, _: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|_| PublishView {
        ctx,
        source: Load::Idle,
        problem: None,
        run: 0,
        spec: PublishSpec::default(),
        inputs: None,
        preview: Load::Idle,
        status: None,
        opening: None,
        previewing: None,
        saving: None,
    })
    .into()
}

/// The text fields. Made when a notebook is opened, with its values in them.
struct Inputs {
    title: Entity<InputState>,
    brand: Entity<InputState>,
    accent: Entity<InputState>,
    rows: Entity<InputState>,
    sites: Entity<InputState>,
    /// By slot: the connection's name on the server.
    slots: BTreeMap<String, Entity<InputState>>,
    /// By cell id: the author's own takeaway.
    takeaways: BTreeMap<String, Entity<InputState>>,
    _changes: Vec<Subscription>,
}

/// What a save wrote, or why it did not.
enum Status {
    Done(String),
    Failed(Problem),
}

struct PublishView {
    ctx: WorkbenchContext,
    source: Load<SharedSource>,
    problem: Option<Problem>,
    /// Which recorded run is published.
    run: usize,
    spec: PublishSpec,
    inputs: Option<Inputs>,
    preview: Load<Result<Manifest, Problem>>,
    status: Option<Status>,
    opening: Option<CancelOnDrop>,
    previewing: Option<CancelOnDrop>,
    saving: Option<CancelOnDrop>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    Page,
    Package,
}

fn t(key: &str) -> String {
    localization::text(key)
}

fn words() -> Words {
    let keys = PublishLabels::ALL
        .iter()
        .map(|(key, _)| *key)
        .chain(ReportLabels::KEYS.iter().copied());
    Words {
        language: localization::current_language().code().to_string(),
        labels: PublishLabels::resolve(sqlly_i18n::try_text),
        report_labels: ReportLabels::resolve(sqlly_i18n::try_text),
        by_key: keys
            .filter_map(|key| Some((key.to_string(), sqlly_i18n::try_text(key)?)))
            .collect(),
    }
}

fn say(problem: &Problem) -> String {
    let arguments: Vec<(&str, String)> = problem
        .arguments
        .iter()
        .map(|(name, value)| (*name, value.clone()))
        .collect();
    if arguments.is_empty() {
        t(problem.key)
    } else {
        localization::format(problem.key, &arguments)
    }
}

/// Work that waits for the disk, off the async threads.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ReadError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| ReadError::Failed(e.to_string()))
}

impl PublishView {
    fn choose_notebook(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let _ = this.update(cx, |this, cx| this.open(path, cx));
        })
        .detach();
    }

    fn open(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.source = Load::Loading;
        self.preview = Load::Idle;
        self.previewing = None;
        self.problem = None;
        self.status = None;
        self.inputs = None;
        let profiles = self.ctx.connections();
        self.opening = Some(kit::run_task(
            cx,
            move |_| blocking(move || model::open(&path, &profiles)),
            |this, result, cx| match result {
                Ok(Ok((source, spec))) => {
                    this.source = Load::Ready(Arc::new(source));
                    this.spec = spec;
                    this.run = 0;
                    this.refresh(cx);
                }
                Ok(Err(problem)) => {
                    this.source = Load::Idle;
                    this.problem = Some(problem);
                }
                Err(error) => this.source = Load::Error(error),
            },
        ));
        cx.notify();
    }

    /// Work out again what the report holds.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.status = None;
        let Some(source) = self.source.ready().cloned() else {
            return;
        };
        if source.runs.is_empty() {
            return;
        }
        let (run, spec, words) = (self.run, self.spec.clone(), words());
        self.preview = Load::Loading;
        self.previewing = Some(kit::run_task(
            cx,
            move |_| {
                blocking(move || {
                    source
                        .publish(run, &spec, &words, &Masking::now())
                        .map(|report| report.manifest)
                })
            },
            |this, result, _| {
                this.preview = match result {
                    Ok(result) => Load::Ready(result),
                    Err(error) => Load::Error(error),
                };
            },
        ));
        cx.notify();
    }

    fn change(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut PublishSpec)) {
        change(&mut self.spec);
        self.refresh(cx);
    }

    /// Copy the text fields into the settings.
    fn read_inputs(&mut self, cx: &mut Context<Self>) {
        let Some(inputs) = &self.inputs else {
            return;
        };
        let read = |input: &Entity<InputState>| input.read(cx).value().trim().to_string();
        self.spec.title = read(&inputs.title);
        self.spec.brand.name = read(&inputs.brand);
        self.spec.brand.accent = Some(read(&inputs.accent)).filter(|text| !text.is_empty());
        // Not a number: 0 is refused with the reason, and never rounded.
        self.spec.max_rows = read(&inputs.rows).parse().unwrap_or(0);
        self.spec.embed_sites = read(&inputs.sites)
            .split([',', ' '])
            .map(|site| site.trim().trim_end_matches('/').to_string())
            .filter(|site| !site.is_empty())
            .collect();
        for (slot, input) in &inputs.slots {
            self.spec
                .server_connections
                .insert(slot.clone(), read(input));
        }
        for choice in &mut self.spec.cells {
            if let (Takeaway::Text(text), Some(input)) =
                (&mut choice.takeaway, inputs.takeaways.get(&choice.id))
            {
                *text = read(input);
            }
        }
        self.refresh(cx);
    }

    fn make_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(source) = self.source.ready().cloned() else {
            return;
        };
        let mut changes = Vec::new();
        let mut make = |value: String, cx: &mut Context<Self>| {
            let input = cx.new(|cx| InputState::new(window, cx).default_value(value));
            changes.push(cx.subscribe_in(
                &input,
                window,
                |this: &mut Self, _, event: &InputEvent, _, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.read_inputs(cx);
                    }
                },
            ));
            input
        };
        let spec = &self.spec;
        let title = make(spec.title.clone(), cx);
        let brand = make(spec.brand.name.clone(), cx);
        let accent = make(spec.brand.accent.clone().unwrap_or_default(), cx);
        let rows = make(spec.max_rows.to_string(), cx);
        let sites = make(spec.embed_sites.join(", "), cx);
        let mut slots = BTreeMap::new();
        for (slot, _) in &source.slots {
            let name = spec.server_connections.get(slot).cloned();
            slots.insert(slot.clone(), make(name.unwrap_or_default(), cx));
        }
        let mut takeaways = BTreeMap::new();
        for cell in source.doc.cells.iter().filter(|c| can_publish(&c.kind)) {
            let typed = spec.cells.iter().find(|c| c.id == cell.id);
            let text = match typed.map(|c| &c.takeaway) {
                Some(Takeaway::Text(text)) => text.clone(),
                _ => String::new(),
            };
            takeaways.insert(cell.id.clone(), make(text, cx));
        }
        self.inputs = Some(Inputs {
            title,
            brand,
            accent,
            rows,
            sites,
            slots,
            takeaways,
            _changes: changes,
        });
    }

    fn choose_logo(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let extension = path
                .extension()
                .map(|e| e.to_string_lossy().into_owned())
                .unwrap_or_default();
            let read = cx
                .background_spawn(async move { std::fs::read(path) })
                .await;
            let _ = this.update(cx, |this, cx| {
                let alt = this.spec.brand.name.clone();
                let logo = read
                    .ok()
                    .and_then(|bytes| Logo::from_file(&extension, &bytes, &alt).ok());
                match logo {
                    Some(logo) => this.change(cx, |spec| spec.brand.logo = Some(logo)),
                    None => {
                        this.status = Some(Status::Failed(Problem::new(
                            "workbench.publish.problem_logo",
                        )));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn save(&mut self, target: Target, cx: &mut Context<Self>) {
        let Some(source) = self.source.ready().cloned() else {
            return;
        };
        let folder = source
            .path
            .parent()
            .map_or_else(|| PathBuf::from("."), PathBuf::from);
        let stem = source
            .path
            .file_stem()
            .map_or_else(|| "report".into(), |s| s.to_string_lossy().into_owned());
        let name = match target {
            Target::Page => format!("{stem}.html"),
            Target::Package => format!("{stem}.report.json"),
        };
        let rx = cx.prompt_for_new_path(&folder, Some(&name));
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = rx.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| this.write(source, target, path, cx));
        })
        .detach();
    }

    fn write(
        &mut self,
        source: SharedSource,
        target: Target,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        let (run, spec, words) = (self.run, self.spec.clone(), words());
        let shown = path.display().to_string();
        self.saving = Some(kit::run_task(
            cx,
            move |_| {
                blocking(move || {
                    let masking = Masking::now();
                    let (bytes, rows) = match target {
                        Target::Page => {
                            let (bytes, manifest) = source.page(run, &spec, &words, &masking)?;
                            (bytes, Some(manifest.rows()))
                        }
                        Target::Package => (source.package(run, &spec, &words, &masking)?, None),
                    };
                    source.save_settings(&spec)?;
                    model::save_file(&path, &bytes, rows)
                })
            },
            move |this, result, cx| {
                this.saving = None;
                // What is masked now may differ from what the preview showed.
                this.refresh(cx);
                this.status = Some(match result {
                    Ok(Ok(())) => Status::Done(localization::format(
                        "workbench.publish.saved",
                        &[("path", shown)],
                    )),
                    Ok(Err(problem)) => Status::Failed(problem),
                    Err(error) => Status::Failed(Problem {
                        key: "workbench.publish.problem_write",
                        arguments: vec![("error", error.to_string())],
                    }),
                });
            },
        ));
        cx.notify();
    }

    /// The command reads the saved settings, so they are saved first.
    fn copy_command(&mut self, cx: &mut Context<Self>) {
        let Some(source) = self.source.ready() else {
            return;
        };
        self.status = Some(match source.save_settings(&self.spec) {
            Ok(()) => {
                let cli = crate::cli_command::cli_path();
                let command = model::refresh_command(&cli, &source.path);
                cx.write_to_clipboard(ClipboardItem::new_string(command));
                Status::Done(crate::cli_command::copied_status())
            }
            Err(problem) => Status::Failed(problem),
        });
        cx.notify();
    }

    fn toggle_cell(&mut self, cell: &Cell, on: bool, cx: &mut Context<Self>) {
        let columns = match self.source.ready() {
            Some(source) if on => source.columns(self.run, cell).0,
            _ => Vec::new(),
        };
        let id = cell.id.clone();
        self.change(cx, |spec| {
            spec.cells.retain(|c| c.id != id);
            if on {
                spec.cells.push(CellChoice {
                    id,
                    columns,
                    takeaway: Takeaway::Auto,
                });
            }
        });
    }

    fn set_takeaway(&mut self, id: &str, takeaway: Takeaway, cx: &mut Context<Self>) {
        let typed = self
            .inputs
            .as_ref()
            .and_then(|inputs| inputs.takeaways.get(id))
            .map(|input| input.read(cx).value().trim().to_string())
            .unwrap_or_default();
        self.change(cx, |spec| {
            if let Some(choice) = spec.cells.iter_mut().find(|c| c.id == id) {
                choice.takeaway = match takeaway {
                    Takeaway::Text(_) => Takeaway::Text(typed),
                    other => other,
                };
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::view::cell_name;
    use sqlly_services::notebook::{Cell, CellKind};

    #[test]
    fn names_have_no_line_breaks() {
        let mut cell = Cell::new("c1", CellKind::Markdown, Default::default());
        cell.source = "\r\n# Sales by region\r\nMore".into();
        assert_eq!(cell_name(&cell), "Sales by region");
        cell.name = Some("a\nb".into());
        assert_eq!(cell_name(&cell), "a b");
    }
}
