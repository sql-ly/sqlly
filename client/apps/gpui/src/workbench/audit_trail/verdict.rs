//! What a check of the chain found, in the app's words.

use gpui::prelude::*;
use gpui::{AnyElement, div, px};
use sqlly_services::audit_trail::verify::{Problem, Verification};

use crate::localization::{format, text};
use crate::theme::Theme;

fn wording(problem: &Problem) -> String {
    let (place, said) = match problem {
        Problem::NotAnEntry { at } => {
            (Some(at), text("workbench.audit_trail.problem_not_an_entry"))
        }
        Problem::Changed { at, seq } => (
            Some(at),
            format("workbench.audit_trail.problem_changed", &[("entry", seq)]),
        ),
        Problem::Removed { at, after, seq } => (
            Some(at),
            format(
                "workbench.audit_trail.problem_removed",
                &[("entry", seq), ("after", after)],
            ),
        ),
        Problem::Moved { at, after, seq } => (
            Some(at),
            format(
                "workbench.audit_trail.problem_moved",
                &[("entry", seq), ("after", after)],
            ),
        ),
        Problem::Unlinked { at, seq } => (
            Some(at),
            format("workbench.audit_trail.problem_unlinked", &[("entry", seq)]),
        ),
        Problem::CutOff { last, head } => (
            None,
            format(
                "workbench.audit_trail.problem_cut_off",
                &[("last", last), ("head", head)],
            ),
        ),
        Problem::HeadDiffers { seq } => (
            None,
            format(
                "workbench.audit_trail.problem_head_differs",
                &[("entry", seq)],
            ),
        ),
        Problem::HeadMissing => (None, text("workbench.audit_trail.problem_head_missing")),
        Problem::HeadWasMissing { at, seq } => (
            Some(at),
            format(
                "workbench.audit_trail.problem_head_was_missing",
                &[("entry", seq)],
            ),
        ),
        Problem::AnchorMissing { seq } => (
            None,
            format(
                "workbench.audit_trail.problem_noted_missing",
                &[("entry", seq)],
            ),
        ),
        Problem::AnchorDiffers { seq } => (
            None,
            format(
                "workbench.audit_trail.problem_noted_differs",
                &[("entry", seq)],
            ),
        ),
    };
    match place {
        Some(place) => format!("{}:{}: {said}", place.file, place.line),
        None => said,
    }
}

pub(super) fn render(found: &Verification) -> AnyElement {
    let intact = found.is_intact();
    let (title, tint) = if intact {
        (
            format("workbench.audit_trail.intact", &[("count", found.entries)]),
            Theme::success(),
        )
    } else {
        (text("workbench.audit_trail.not_intact"), Theme::error())
    };
    let mut notes: Vec<String> = found.problems.iter().map(wording).collect();
    if found.more_problems > 0 {
        notes.push(format(
            "workbench.audit_trail.more_problems",
            &[("count", found.more_problems)],
        ));
    }
    if intact {
        notes.push(if found.anchored {
            text("workbench.audit_trail.head_matches")
        } else {
            text("workbench.audit_trail.head_not_checked")
        });
    }
    if found.crashed_writes > 0 {
        notes.push(format(
            "workbench.audit_trail.crashed_writes",
            &[("count", found.crashed_writes)],
        ));
    }
    if found.unknown_entries > 0 {
        notes.push(format(
            "workbench.audit_trail.newer_entries",
            &[("count", found.unknown_entries)],
        ));
    }
    div()
        .flex()
        .flex_col()
        .gap(px(Theme::scaled(4.0)))
        .child(
            div()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(tint)
                .child(title),
        )
        .children(notes.into_iter().map(|note| div().child(note)))
        .into_any_element()
}
