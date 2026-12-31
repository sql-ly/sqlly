//! Writing a change as text the user reviews: one live command, everything
//! else in comments.

/// `value` as a KQL string literal. Kusto also ends a line at U+2028 and
/// U+2029, which the shared quoting leaves alone.
pub(crate) fn literal(value: &str) -> String {
    crate::text::string_literal(value)
}

/// `name` as a bracket-quoted entity name.
pub(crate) fn name(value: &str) -> String {
    format!("[{}]", literal(value))
}

/// Every line of `text` as a comment. Splits at each character KQL may end a
/// line at, so no part of a value can leave the comment and run.
pub(crate) fn comment(text: &str) -> String {
    text.split([
        '\n', '\r', '\u{b}', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}',
    ])
    .filter(|line| !line.trim().is_empty())
    .map(|line| format!("// {}", line.trim_end()))
    .collect::<Vec<_>>()
    .join("\n")
}

/// The first line of a script made from a form that was filled earlier.
/// `whole` when the command writes every value of that form.
pub fn read_note(when: chrono::DateTime<chrono::Utc>, whole: bool) -> String {
    let when = when.format("%Y-%m-%d %H:%M UTC");
    let check = if whole {
        "It writes every value of the form, also those you did not change. Check that nobody changed them since."
    } else {
        "Check that nobody changed it since."
    };
    comment(&format!(
        "Made from what the cluster answered at {when} or later. {check}"
    )) + "\n"
}

/// How to undo a change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WayBack {
    /// This command puts the old value back.
    Command(String),
    /// The old value is known but no command that restores it exactly is.
    ValueOnly(String),
}

/// The sentences of a script, already in the user's language.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScriptWords {
    /// What the script does and what follows from it, one line each.
    pub intro: Vec<String>,
    /// Above a [`WayBack::Command`].
    pub way_back: String,
    /// Above a [`WayBack::ValueOnly`].
    pub old_value: String,
}

/// The script: intro, the command, the way back. The command stands alone
/// between blank lines, because the editor runs blank-line separated blocks
/// and must never pick up a comment as part of it, or a second command.
pub fn assemble(command: &str, way_back: &WayBack, words: &ScriptWords) -> String {
    let (heading, old) = match way_back {
        WayBack::Command(command) => (&words.way_back, command),
        WayBack::ValueOnly(value) => (&words.old_value, value),
    };
    let intro = comment(&words.intro.join("\n"));
    let undo = comment(&format!("{heading}\n{old}"));
    [intro.as_str(), &without_blank_lines(command), &undo]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
        + "\n"
}

/// `command` with its blank lines removed. Text holding a multi-line string
/// keeps them, since there they are data and do not split a block.
fn without_blank_lines(command: &str) -> String {
    if command.contains("```") || command.contains("~~~") {
        return command.trim().to_string();
    }
    command
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use sqlly_lang::kql::pipeline::parse_script;

    #[test]
    fn the_read_note_is_one_comment_line_above_the_script() {
        let when = "2026-12-31T07:55:10Z".parse().unwrap();
        for whole in [true, false] {
            let note = read_note(when, whole);
            assert!(
                note.starts_with("// Made from what the cluster answered at 2026-12-31 07:55 UTC")
            );
            assert_eq!(note.matches('\n').count(), 1);
            assert_eq!(live(&(note + ".show tables\n")), [".show tables"]);
        }
    }

    /// The statements of `script` the cluster would run.
    pub(crate) fn live(script: &str) -> Vec<String> {
        parse_script(script)
            .statements
            .iter()
            .map(|s| s.text(script).to_string())
            .collect()
    }

    #[test]
    fn nothing_in_an_old_value_can_leave_its_comment() {
        let words = ScriptWords {
            intro: vec!["Changes T\n.drop table A".into()],
            way_back: "To go back:".into(),
            old_value: String::new(),
        };
        let old = "a\n.drop table B\r.drop table C\u{2028}.drop table D\u{85}.drop table E";
        let script = assemble(".show version", &WayBack::Command(old.into()), &words);
        assert_eq!(live(&script), [".show version"]);
        for line in script.split(['\n', '\r', '\u{2028}', '\u{85}']) {
            assert!(!line.trim_start().starts_with(".drop"), "{line}");
        }
    }

    #[test]
    fn the_command_is_one_block() {
        let script = assemble(
            ".alter cluster policy x <|\n\n  case(a,\n\n  b)",
            &WayBack::ValueOnly("null".into()),
            &ScriptWords {
                intro: vec!["Intro".into()],
                ..Default::default()
            },
        );
        assert!(script.contains(".alter cluster policy x <|\n  case(a,\n  b)\n\n// null"));
    }
}
