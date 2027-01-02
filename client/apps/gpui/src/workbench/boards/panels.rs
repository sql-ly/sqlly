//! The forms around a board: its name, deleting it, its digest, sharing it
//! with a team server, and writing it to a file.

use std::collections::HashMap;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{AnyElement, ClipboardItem, Context, Entity, Window, div, px};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputState};
use gpui_component::{Selectable as _, Sizable as _};
use sqlly_core::DisplayMessage;
use sqlly_core::release::{Feature, is_released};
use sqlly_services::audit_trail::{self, AuditAction, AuditEntry};
use sqlly_services::boards::present::{Snapshot, report};
use sqlly_services::boards::run::{Masking, Reader, TileState};
use sqlly_services::boards::share::SharedBoard;
use sqlly_services::boards::{Board, Digest, DigestFormat, reads_on_open};
use sqlly_services::delivery::Channel;
use sqlly_services::report::{RenderOptions, ReportFormat, ReportLabels, render};
use sqlly_services::tool_read::ReadError;
use uuid::Uuid;

use super::super::Surface;
use super::tile::dim;
use super::{Boards, profile_of, said};
use crate::chosen_button::ChosenButton as _;
use crate::localization::{format, input_placeholder, message, text};
use crate::masking_rules::MaskingRules;
use crate::preferences::MaskingRulesFile as _;
use crate::theme::Theme;
use crate::tool_dialog::masked_formats;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Panel {
    New,
    Rename,
    Delete,
    Digest,
    Share,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Kind {
    #[default]
    Email,
    Slack,
    Teams,
}

pub(super) struct Panels {
    open: Option<Panel>,
    name: Entity<InputState>,
    kind: Kind,
    format: DigestFormat,
    /// The credential entry a digest is sent with, by name.
    credential: Entity<InputState>,
    to: Entity<InputState>,
    visitors_may_read: bool,
}

impl Panels {
    pub(super) fn new(window: &mut Window, cx: &mut Context<Boards>) -> Self {
        let mut input = |hint: &'static str| {
            cx.new(|cx| {
                InputState::new(window, cx).placeholder(input_placeholder(window, cx, hint))
            })
        };
        Self {
            open: None,
            name: input("workbench.boards.board_name_placeholder"),
            kind: Kind::default(),
            format: DigestFormat::default(),
            credential: input("workbench.boards.credential_placeholder"),
            to: input("workbench.boards.addresses_placeholder"),
            visitors_may_read: false,
        }
    }

    pub(super) fn close(&mut self) {
        self.open = None;
    }

    pub(super) fn open_new(&mut self, window: &mut Window, cx: &mut Context<Boards>) {
        self.open = Some(Panel::New);
        self.name.update(cx, |input, cx| {
            input.set_value(String::new(), window, cx);
            input.focus(window, cx);
        });
    }

    fn show(&mut self, panel: Panel, board: &Board, window: &mut Window, cx: &mut Context<Boards>) {
        if self.open == Some(panel) {
            self.open = None;
            return;
        }
        self.open = Some(panel);
        match panel {
            Panel::Rename => self.name.update(cx, |input, cx| {
                input.set_value(board.name.clone(), window, cx);
                input.focus(window, cx);
            }),
            Panel::Digest => {
                let (kind, credential, to) = match board.digest.as_ref().map(|d| &d.channel) {
                    Some(Channel::Email { secret, to }) => {
                        (Kind::Email, secret.clone(), to.join(", "))
                    }
                    Some(Channel::Slack { secret }) => (Kind::Slack, secret.clone(), String::new()),
                    Some(Channel::Teams { secret }) => (Kind::Teams, secret.clone(), String::new()),
                    // A webhook takes no figures and pictures of a board.
                    Some(Channel::Webhook { .. }) | None => {
                        (Kind::Email, String::new(), String::new())
                    }
                };
                self.kind = kind;
                self.format = board.digest.as_ref().map(|d| d.format).unwrap_or_default();
                self.credential
                    .update(cx, |input, cx| input.set_value(credential, window, cx));
                self.to
                    .update(cx, |input, cx| input.set_value(to, window, cx));
            }
            Panel::Share => {
                self.visitors_may_read =
                    profile_of(board).is_some_and(|p| reads_on_open(p.database_type));
            }
            Panel::New | Panel::Delete => {}
        }
    }

    /// The digest the form describes, or what it still needs.
    fn digest(&self, cx: &gpui::App) -> Result<Digest, String> {
        let secret = self.credential.read(cx).value().trim().to_string();
        if !is_entry_name(&secret) {
            return Err(text("workbench.boards.credential_needed"));
        }
        let channel = match self.kind {
            Kind::Slack => Channel::Slack { secret },
            Kind::Teams => Channel::Teams { secret },
            Kind::Email => {
                let to = addresses(&self.to.read(cx).value());
                if to.is_empty() {
                    return Err(text("workbench.boards.address_needed"));
                }
                Channel::Email { secret, to }
            }
        };
        Ok(Digest {
            channel,
            format: self.format,
        })
    }
}

/// Whether `text` can be the name of a credential entry. A pasted webhook
/// address is the secret itself and must not end up in the boards file.
fn is_entry_name(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 200
        && !text.contains("://")
        && !text.chars().any(char::is_control)
}

fn addresses(text: &str) -> Vec<String> {
    text.split([',', ';', '\n'])
        .map(str::trim)
        .filter(|a| a.contains('@'))
        .map(str::to_string)
        .collect()
}

/// The command a schedule runs. It names the board and no secret.
fn digest_command(board: &Board) -> String {
    format!("sqlly-cli boards digest {} --yes", board.id)
}

fn say(words: &DisplayMessage) -> String {
    message(words)
}

/// Note the export first: when the audit log fails, nothing leaves.
fn audited(entry: AuditEntry) -> Result<(), ReadError> {
    audit_trail::record(entry).map_err(|e| ReadError::Failed(e.to_string()))
}

fn in_background<T: Send + 'static>(
    cx: &mut Context<Boards>,
    work: impl FnOnce() -> Result<T, ReadError> + Send + 'static,
    done: impl FnOnce(&mut Boards, Result<T, ReadError>, &mut Context<Boards>) + 'static,
) -> super::CancelOnDrop {
    super::kit::run_task(
        cx,
        move |_| async move {
            tokio::task::spawn_blocking(work)
                .await
                .unwrap_or_else(|e| Err(ReadError::Failed(e.to_string())))
        },
        done,
    )
}

fn why(error: &ReadError) -> String {
    match error {
        ReadError::Failed(why) => why.clone(),
        other => other.to_string(),
    }
}

impl Boards {
    pub(super) fn panel_buttons(&self, cx: &mut Context<Self>) -> Vec<Button> {
        let toggle = |id: &'static str, panel: Panel, label: String| {
            Button::new(id)
                .small()
                .ghost()
                .selected(self.panels.open == Some(panel))
                .label(label)
                .on_click(cx.listener(move |this, _, window, cx| {
                    if let Some(board) = this.board() {
                        this.panels.show(panel, &board, window, cx);
                    }
                    cx.notify();
                }))
        };
        let export = |id: &'static str, format: ReportFormat, label: String| {
            Button::new(id)
                .small()
                .ghost()
                .label(label)
                .on_click(cx.listener(move |this, _, _, cx| this.export(format, cx)))
        };
        // Without Jobs nobody can save the channel's secret, and without its
        // page on the team server a copied board has nowhere to go.
        let digest = is_released(Feature::Jobs).then(|| {
            toggle(
                "board-digest",
                Panel::Digest,
                text("workbench.boards.digest"),
            )
        });
        let share = is_released(Feature::TeamBoards)
            .then(|| toggle("board-share", Panel::Share, text("workbench.boards.share")));
        let mut buttons: Vec<Button> = digest.into_iter().chain(share).collect();
        buttons.extend([
            export(
                "board-pdf",
                ReportFormat::Pdf,
                text("workbench.boards.export_pdf"),
            ),
            export(
                "board-html",
                ReportFormat::Html,
                text("workbench.boards.export_html"),
            ),
            toggle(
                "board-rename",
                Panel::Rename,
                text("workbench.boards.rename"),
            ),
            toggle(
                "board-delete",
                Panel::Delete,
                text("workbench.boards.delete"),
            ),
        ]);
        buttons
    }

    /// The open form, if there is one that fits what is on screen.
    pub(super) fn panel(
        &self,
        board: Option<&Board>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let body = match (self.panels.open?, board) {
            (Panel::New, _) => {
                self.name_form(text("workbench.boards.create"), cx, |this, name, cx| {
                    this.create(name, cx)
                })
            }
            (Panel::Rename, Some(_)) => {
                self.name_form(text("workbench.boards.rename"), cx, |this, name, cx| {
                    if this.change(cx, |board| {
                        board.name = name;
                        Ok(())
                    }) {
                        this.panels.close();
                    }
                })
            }
            (Panel::Delete, Some(board)) => self.delete_form(board, cx),
            (Panel::Digest, Some(board)) => self.digest_form(board, cx),
            (Panel::Share, Some(_)) => self.share_form(cx),
            (_, None) => return None,
        };
        Some(
            div()
                .p(px(Theme::scaled(10.0)))
                .rounded(px(Theme::scaled(6.0)))
                .border_1()
                .border_color(Theme::border())
                .child(body)
                .into_any_element(),
        )
    }

    fn name_form(
        &self,
        label: String,
        cx: &mut Context<Self>,
        done: impl Fn(&mut Self, String, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        row()
            .child(
                div()
                    .w(px(Theme::scaled(280.0)))
                    .child(Input::new(&self.panels.name).small()),
            )
            .child(
                Button::new("board-name-save")
                    .small()
                    .primary()
                    .label(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let name = this.panels.name.read(cx).value().to_string();
                        done(this, name, cx);
                        cx.notify();
                    })),
            )
            .child(self.cancel_button(cx))
            .into_any_element()
    }

    fn cancel_button(&self, cx: &mut Context<Self>) -> Button {
        Button::new("board-panel-close")
            .small()
            .ghost()
            .label(text("workbench.boards.close"))
            .on_click(cx.listener(|this, _, _, cx| {
                this.panels.close();
                cx.notify();
            }))
    }

    /// A new board on the connection this tab was opened for.
    fn create(&mut self, name: String, cx: &mut Context<Self>) {
        let Some(profile) = &self.ctx.profile else {
            self.notice = Some(Err(text("workbench.boards.connect_first")));
            return;
        };
        match self
            .store
            .add(Board::new(name, Some(profile.id.0), &profile.name))
        {
            Ok(board) => {
                self.panels.close();
                self.reload(cx);
                self.select(board.id, cx);
            }
            Err(why) => self.notice = Some(Err(said(&why))),
        }
    }

    fn delete_form(&self, board: &Board, cx: &mut Context<Self>) -> AnyElement {
        let id = board.id;
        row()
            .child(format(
                "workbench.boards.delete_question",
                &[("name", board.name.clone())],
            ))
            .child(
                Button::new("board-delete-yes")
                    .small()
                    .danger()
                    .label(text("workbench.boards.delete"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.stop();
                        this.panels.close();
                        this.notice = this.store.delete(id).err().map(|why| Err(said(&why)));
                        this.reload(cx);
                    })),
            )
            .child(self.cancel_button(cx))
            .into_any_element()
    }

    fn digest_form(&self, board: &Board, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let kind = |id: &'static str, kind: Kind, label: String| {
            Button::new(id)
                .small()
                .chosen(self.panels.kind == kind)
                .label(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.panels.kind = kind;
                    cx.notify();
                }))
        };
        let format_button = |id: &'static str, format: DigestFormat, label: String| {
            Button::new(id)
                .small()
                .chosen(self.panels.format == format)
                .label(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.panels.format = format;
                    cx.notify();
                }))
        };
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .child(dim(text("workbench.boards.digest_summary")))
            .child(
                row()
                    .child(kind(
                        "digest-email",
                        Kind::Email,
                        text("workbench.boards.channel_email"),
                    ))
                    .child(kind(
                        "digest-slack",
                        Kind::Slack,
                        text("workbench.boards.channel_slack"),
                    ))
                    .child(kind(
                        "digest-teams",
                        Kind::Teams,
                        text("workbench.boards.channel_teams"),
                    ))
                    .child(div().w(px(s(12.0))))
                    .child(format_button(
                        "digest-pdf",
                        DigestFormat::Pdf,
                        text("workbench.boards.attach_pdf"),
                    ))
                    .child(format_button(
                        "digest-images",
                        DigestFormat::Images,
                        text("workbench.boards.attach_images"),
                    )),
            )
            .child(
                row()
                    .child(
                        div()
                            .w(px(s(260.0)))
                            .child(Input::new(&self.panels.credential).small()),
                    )
                    .when(self.panels.kind == Kind::Email, |d| {
                        d.child(
                            div()
                                .w(px(s(320.0)))
                                .child(Input::new(&self.panels.to).small()),
                        )
                    })
                    .child(
                        Button::new("digest-save")
                            .small()
                            .primary()
                            .label(text("workbench.boards.save"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                match this.panels.digest(cx) {
                                    Ok(digest) => {
                                        this.change(cx, |board| {
                                            board.digest = Some(digest);
                                            Ok(())
                                        });
                                    }
                                    Err(missing) => this.notice = Some(Err(missing)),
                                }
                                cx.notify();
                            })),
                    )
                    .child(self.cancel_button(cx)),
            );
        if board.digest.is_some() {
            let command = digest_command(board);
            body = body
                .child(dim(text("workbench.boards.digest_schedule")))
                .child(
                    row()
                        .child(
                            div()
                                .font_family(Theme::editor_font_family())
                                .child(command.clone()),
                        )
                        .child(
                            Button::new("digest-copy")
                                .small()
                                .label(text("workbench.boards.copy"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        command.clone(),
                                    ));
                                    this.notice = Some(Ok(text("workbench.boards.copied")));
                                    cx.notify();
                                })),
                        )
                        .children(Surface::Jobs.is_released().then(|| {
                            Button::new("digest-jobs")
                                .small()
                                .label(text("workbench.boards.open_jobs"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.ctx.open_surface(Surface::Jobs, cx);
                                }))
                        }))
                        .child(
                            Button::new("digest-remove")
                                .small()
                                .ghost()
                                .label(text("workbench.boards.digest_remove"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.change(cx, |board| {
                                        board.digest = None;
                                        Ok(())
                                    });
                                })),
                        ),
                );
        }
        body.into_any_element()
    }

    fn share_form(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .child(dim(text("workbench.boards.share_summary")))
            .child(
                Checkbox::new("share-visitors-read")
                    .label(text("workbench.boards.visitors_may_read"))
                    .checked(self.panels.visitors_may_read)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.panels.visitors_may_read = *checked;
                        cx.notify();
                    })),
            )
            .child(
                row()
                    .child(
                        Button::new("share-copy")
                            .small()
                            .primary()
                            .label(text("workbench.boards.share_copy"))
                            .on_click(cx.listener(|this, _, _, cx| this.copy_share(cx))),
                    )
                    .child(self.cancel_button(cx)),
            )
            .into_any_element()
    }

    /// Put the board for a team server on the clipboard: the SQL, the filters
    /// and the masking rules, and nothing of the connection but its engine.
    fn copy_share(&mut self, cx: &mut Context<Self>) {
        let Some(board) = self.board() else { return };
        let Some(profile) = profile_of(&board) else {
            return;
        };
        let shared = SharedBoard::new(
            &board,
            &profile,
            MaskingRules::load(),
            masked_formats(),
            Some(self.panels.visitors_may_read),
        );
        if let Err(why) = shared.check() {
            self.notice = Some(Err(said(&why)));
            cx.notify();
            return;
        }
        let entry = AuditEntry::new(AuditAction::Export)
            .on(&profile)
            .subject(format!("board {} for a team server", board.name));
        self.working = Some(in_background(
            cx,
            move || {
                let words = serde_json::to_string_pretty(&shared)
                    .map_err(|e| ReadError::Failed(e.to_string()))?;
                audited(entry)?;
                Ok(words)
            },
            |this, result, cx| {
                this.notice = Some(match result {
                    Ok(words) => {
                        cx.write_to_clipboard(ClipboardItem::new_string(words));
                        Ok(text("workbench.boards.share_copied"))
                    }
                    Err(error) => Err(why(&error)),
                });
            },
        ));
    }

    /// Write what is on screen to a file, every note included.
    fn export(&mut self, kind: ReportFormat, cx: &mut Context<Self>) {
        let Some(board) = self.board() else { return };
        let Some(profile) = profile_of(&board) else {
            return;
        };
        // A file goes to others, so it hides what others may not see, also by
        // a mask that was saved after the tiles were read.
        let masking = Masking {
            rules: MaskingRules::load(),
            reader: Reader::Elsewhere,
            also: None,
            formats: masked_formats(),
        };
        let states: HashMap<Uuid, TileState> = board
            .tiles
            .iter()
            .filter_map(|tile| {
                let mut state = self.states.get(&tile.id)?.clone();
                state.data = state.data.map(|data| {
                    let mut data = data.for_others();
                    masking.hide_in(&mut data, &tile.sql, &profile);
                    Arc::new(data)
                });
                Some((tile.id, state))
            })
            .collect();
        let snapshot = Snapshot {
            states: &states,
            ..self.snapshot(&board)
        };
        let doc = report(&snapshot, say);
        let options = RenderOptions {
            labels: ReportLabels::resolve(sqlly_i18n::try_text),
            language: crate::localization::current_language().code().to_string(),
            resolve_message: say,
            ..RenderOptions::default()
        };
        let extension = match kind {
            ReportFormat::Html => "html",
            _ => "pdf",
        };
        let name = file_name(&board.name, extension);
        let picked =
            cx.prompt_for_new_path(&crate::results::default_export_directory(), Some(&name));
        let entry = AuditEntry::new(AuditAction::Export)
            .on(&profile)
            .subject(format!("board {} ({extension})", board.name));
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = picked.await else {
                return;
            };
            let shown = path.display().to_string();
            let _ = this.update(cx, |this, cx| {
                let work = move || {
                    let failed = ReadError::Failed;
                    let out =
                        render(&doc, kind, &options).map_err(|e| failed(message(e.message())))?;
                    let file = out
                        .files
                        .into_iter()
                        .next()
                        .ok_or_else(|| failed("the report has no file".to_string()))?;
                    audited(entry)?;
                    crate::fs_safe::write_atomic(&path, &file.bytes)
                        .map_err(|e| failed(e.to_string()))
                };
                this.working = Some(in_background(cx, work, move |this, result, _| {
                    this.notice = Some(match result {
                        Ok(()) => Ok(format("workbench.boards.exported", &[("path", shown)])),
                        Err(error) => Err(why(&error)),
                    });
                }));
            });
        })
        .detach();
    }
}

fn row() -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(Theme::scaled(6.0)))
}

/// `name` as a file name every system takes.
fn file_name(name: &str, extension: &str) -> String {
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, ' ' | '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .take(80)
        .collect();
    // Never empty, and never a device name of Windows.
    format!("board {}.{extension}", safe.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pasted_webhook_address_is_not_taken_for_a_credential_name() {
        assert!(is_entry_name("team-slack"));
        for secret in ["", "https://hooks.slack.com/services/T/B/x", "a\nb"] {
            assert!(!is_entry_name(secret), "{secret}");
        }
    }

    #[test]
    fn addresses_are_split_and_blanks_dropped() {
        assert_eq!(
            addresses("a@x.test, b@x.test;;\n nobody "),
            ["a@x.test", "b@x.test"]
        );
    }

    #[test]
    fn a_scheduled_digest_names_the_board_and_no_secret() {
        let mut board = Board::new("Sales; rm -rf", None, "c");
        board.digest = Some(Digest {
            channel: Channel::Slack {
                secret: "entry".into(),
            },
            format: DigestFormat::Pdf,
        });
        let command = digest_command(&board);
        assert_eq!(
            command,
            format!("sqlly-cli boards digest {} --yes", board.id)
        );
    }

    #[test]
    fn file_names_hold_no_path() {
        assert_eq!(file_name("../a/b:c", "pdf"), "board ---a-b-c.pdf");
        assert_eq!(file_name("", "html"), "board .html");
    }
}
