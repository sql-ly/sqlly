//! Hover cards and signature help for command lines: the command's summary,
//! documented syntax and safety badges, the meaning of an option token, and
//! the argument the caret is on.

use super::context::{expectation, line_context, on_node_prefix_len};
use super::spec::{Arg, CommandSpec};
use super::vocabulary::{CommandBadge, CommandVocabulary, badges_for_spec};
use crate::intellisense::{HoverInfo, RoutineKind, SignatureHelp, WordDoc};

/// What a command hover shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandDoc {
    /// `ZRANGE`, or `CONFIG GET` for a subcommand.
    pub name: String,
    pub syntax: String,
    pub summary: String,
    pub group: String,
    pub since: Option<String>,
    pub complexity: Option<String>,
    pub deprecated_since: Option<String>,
    pub badges: Vec<CommandBadge>,
}

impl CommandDoc {
    pub fn from_spec(spec: &CommandSpec, line_args: &[String]) -> Self {
        Self {
            name: spec.name.clone(),
            syntax: spec.syntax(),
            summary: spec.summary.clone(),
            group: spec.group.clone(),
            since: spec.since.clone(),
            complexity: spec.complexity.clone(),
            deprecated_since: spec.deprecated_since.clone(),
            badges: badges_for_spec(spec, line_args),
        }
    }

    /// `Destructive · Blocking` for the card's title line, empty when the
    /// command only reads.
    pub fn badge_text(&self) -> String {
        self.badges
            .iter()
            .map(CommandBadge::label)
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

/// Find the argument (at any depth) that owns `token`.
fn arg_for_token<'a>(args: &'a [Arg], token: &str) -> Option<&'a Arg> {
    for arg in args {
        if arg
            .token
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case(token))
        {
            return Some(arg);
        }
        if let Some(found) = arg_for_token(&arg.arguments, token) {
            return Some(found);
        }
    }
    None
}

/// The hover for the word at `offset`, with the byte span it covers.
pub fn hover_at(
    text: &str,
    offset: usize,
    vocabulary: &CommandVocabulary,
) -> Option<(HoverInfo, (usize, usize))> {
    let ctx = line_context(text, offset);
    if ctx.is_opaque() {
        return None;
    }
    let index = ctx
        .all
        .iter()
        .position(|w| w.start <= offset && offset <= w.end)?;
    // `SQLLY.ON <target> <command …>`: a word of the wrapped command hovers
    // as that command; the prefix's own words hover as `SQLLY.ON` (whose
    // card carries the wrapped command's safety badges).
    let prefix = on_node_prefix_len(&ctx.all);
    let (words, index) = if index >= prefix {
        (&ctx.all[prefix..], index - prefix)
    } else {
        let start = index - index % 2;
        (&ctx.all[start..], index - start)
    };
    let args: Vec<String> = words.iter().map(|w| w.text.clone()).collect();
    let (spec, consumed) = vocabulary.resolve(&args)?;
    if index < consumed {
        let span = (words[0].start, words[consumed - 1].end);
        let doc = CommandDoc::from_spec(spec, &args);
        return Some((HoverInfo::Command(Box::new(doc)), span));
    }
    let word = &words[index];
    let arg = arg_for_token(&spec.arguments, &word.text)?;
    let token = arg.token.clone().unwrap_or_else(|| word.text.clone());
    let doc = WordDoc {
        name: token,
        doc: format!(
            "{} option of {}{}",
            arg.name,
            spec.name,
            arg.since
                .as_deref()
                .map(|s| format!(" (since {s})"))
                .unwrap_or_default()
        ),
        syntax: Some(arg.syntax()),
    };
    Some((
        HoverInfo::Constant {
            doc,
            slot: Some(spec.name.clone()),
        },
        (word.start, word.end),
    ))
}

/// Signature help for the command on the caret's line: its documented
/// syntax with the caret's argument marked active, down to an argument
/// nested in an option block (`LIMIT 0 <caret>` marks `count`). While a
/// container's subcommand is being chosen the card lists the subcommands
/// that match what is typed. `None` before the command name is complete.
pub fn signature_help_at(
    text: &str,
    cursor: usize,
    vocabulary: &CommandVocabulary,
) -> Option<SignatureHelp> {
    let mut ctx = line_context(text, cursor);
    ctx.skip_on_node_prefix();
    if ctx.is_opaque() || ctx.before.is_empty() {
        return None;
    }
    let before = ctx.before_texts();
    let resolved = vocabulary
        .resolve(&before)
        .or_else(|| container_of_prefix(vocabulary, &before));
    let (spec, consumed) = resolved?;
    if spec.is_container() && before.len() <= consumed + 1 {
        return Some(subcommand_help(spec, &ctx.current.text, ctx.line_start));
    }
    let typed = &before[consumed..];
    let slot = expectation(spec, typed);
    let mut label = spec.name.clone();
    let mut parameters = Vec::with_capacity(spec.arguments.len());
    let mut parameter_ranges = Vec::with_capacity(spec.arguments.len());
    let mut parameter_docs = Vec::with_capacity(spec.arguments.len());
    let mut nested: Vec<(&Arg, usize, usize)> = Vec::new();
    for arg in &spec.arguments {
        let (syntax, spans) = arg.syntax_spans();
        label.push(' ');
        let start = label.len();
        label.push_str(&syntax);
        parameter_ranges.push((start, label.len()));
        parameters.push(syntax);
        parameter_docs.push(arg_doc(arg));
        nested.extend(
            spans
                .into_iter()
                .map(|(arg, s, e)| (arg, start + s, start + e)),
        );
    }
    let mut line_args = before.clone();
    line_args.push(ctx.current.text.clone());
    let badges = badges_for_spec(spec, &line_args);
    let mut summary = spec.summary.clone();
    if !badges.is_empty() {
        let badge_text = badges
            .iter()
            .map(CommandBadge::label)
            .collect::<Vec<_>>()
            .join(" · ");
        summary = if summary.is_empty() {
            badge_text
        } else {
            format!("{badge_text} · {summary}")
        };
    }
    let active_values = slot
        .active_index
        .and_then(|i| spec.arguments.get(i))
        .map(|arg| arg.tokens().into_iter().map(str::to_string).collect())
        .unwrap_or_default();
    let mut active_parameter = slot.active_index;
    // The caret is inside an option block: mark the nested argument itself
    // instead of the whole block, as an extra parameter after the top-level
    // ones (nothing lists parameters, so its position does not matter).
    if let Some(arg) = slot.positional
        && let Some(&(_, start, end)) = nested
            .iter()
            .find(|(nested, _, _)| std::ptr::eq(*nested, arg))
    {
        parameters.push(arg.syntax());
        parameter_ranges.push((start, end));
        parameter_docs.push(arg_doc(arg));
        active_parameter = Some(parameters.len() - 1);
    }
    let mut help = SignatureHelp {
        label,
        parameters,
        parameter_ranges,
        parameter_docs,
        active_parameter,
        kind: RoutineKind::Function,
        open_paren: ctx.line_start,
        summary: (!summary.is_empty()).then_some(summary),
        overload_index: 0,
        overload_count: 1,
        active_values,
    };
    // `KEYS[n]` / `ARGV[n]` after an EVAL-family numkeys.
    super::scripting::annotate_signature(&mut help, spec, typed);
    Some(help)
}

/// The container whose subcommand is half typed (`CONFIG GE`): `resolve`
/// fails on the unknown subcommand, so the command is looked up alone.
fn container_of_prefix<'a>(
    vocabulary: &'a CommandVocabulary,
    before: &[String],
) -> Option<(&'a CommandSpec, usize)> {
    if before.len() != 2 {
        return None;
    }
    let spec = vocabulary.get(&before[0].to_ascii_uppercase())?;
    spec.is_container().then_some((spec, 1))
}

/// A container's card while its subcommand is chosen: the subcommands that
/// match the typed prefix as the accepted words.
fn subcommand_help(spec: &CommandSpec, prefix: &str, line_start: usize) -> SignatureHelp {
    let mut active_values: Vec<String> = spec
        .subcommands
        .keys()
        .filter(|sub| super::complete::starts_with_ci(sub, prefix))
        .cloned()
        .collect();
    if active_values.is_empty() {
        active_values = spec.subcommands.keys().cloned().collect();
    }
    SignatureHelp {
        label: spec.name.clone(),
        parameters: Vec::new(),
        parameter_ranges: Vec::new(),
        parameter_docs: Vec::new(),
        active_parameter: None,
        kind: RoutineKind::Function,
        open_paren: line_start,
        summary: (!spec.summary.is_empty()).then(|| spec.summary.clone()),
        overload_index: 0,
        overload_count: 1,
        active_values,
    }
}

/// One line about an argument: its type, whether it may repeat or be
/// left out, and the words it accepts.
fn arg_doc(arg: &Arg) -> String {
    let mut parts = vec![arg.arg_type.label().to_string()];
    if arg.optional {
        parts.push("optional".into());
    }
    if arg.multiple {
        parts.push("repeatable".into());
    }
    let tokens = arg.tokens();
    if !tokens.is_empty() && arg.token.is_none() {
        parts.push(format!("one of {}", tokens.join(", ")));
    }
    if let Some(since) = &arg.since {
        parts.push(format!("since {since}"));
    }
    parts.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redis_complete::bundled;

    fn active_text(help: &SignatureHelp) -> &str {
        let (start, end) = help.parameter_ranges[help.active_parameter.unwrap()];
        &help.label[start..end]
    }

    #[test]
    fn nested_spans_match_the_documented_syntax() {
        fn check(arg: &Arg) {
            let (text, spans) = arg.syntax_spans();
            assert_eq!(text, arg.syntax());
            for (nested, start, end) in spans {
                assert_eq!(&text[start..end], nested.syntax());
                check(nested);
            }
        }
        for spec in bundled().commands.values() {
            for arg in &spec.arguments {
                check(arg);
            }
        }
    }

    #[test]
    fn signature_help_marks_the_nested_argument() {
        let vocabulary = bundled();
        let text = "ZRANGE k 0 -1 LIMIT 0 ";
        let help = signature_help_at(text, text.len(), vocabulary).unwrap();
        assert_eq!(active_text(&help), "count");
        let help = signature_help_at("XADD s * f ", 11, vocabulary).unwrap();
        assert_eq!(active_text(&help), "value");
        // A top-level argument is still marked as a whole.
        let help = signature_help_at("SET k ", 6, vocabulary).unwrap();
        assert_eq!(active_text(&help), "value");
    }

    #[test]
    fn a_container_shows_its_subcommands_while_one_is_chosen() {
        let vocabulary = bundled();
        let help = signature_help_at("CONFIG ", 8, vocabulary).unwrap();
        assert_eq!(help.label, "CONFIG");
        assert_eq!(help.active_parameter, None);
        assert!(help.active_values.contains(&"SET".to_string()));
        let help = signature_help_at("CONFIG GE", 10, vocabulary).unwrap();
        assert_eq!(help.label, "CONFIG");
        assert!(help.active_values.iter().all(|v| v.starts_with("GE")));
        assert!(help.summary.is_some());
        assert!(
            signature_help_at("CONFIG ", 8, vocabulary)
                .unwrap()
                .summary
                .is_some()
        );
    }
}
