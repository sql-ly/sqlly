//! A description can be edited in the file or in the database. This joins
//! both with the text they last agreed on, and never drops one silently.

/// Line endings and surrounding blank space are not part of a description.
pub fn tidy(text: &str) -> String {
    let unix = text.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = unix.lines().map(str::trim_end).collect();
    lines.join("\n").trim().to_string()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    File,
    Database,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Both sides say the same.
    Same,
    /// The database's newer text goes into the file.
    FromDatabase,
    /// The file has text the database lacks; a script can carry it over.
    FileIsNewer,
    /// The text was removed from the file but is still in the database, so
    /// it comes back. Removing one takes both sides.
    Restored,
    /// Both sides changed. The file keeps its text and shows the other.
    Conflict,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Merged {
    /// What the file says from now on.
    pub text: String,
    /// The database's text the next merge compares with.
    pub base: String,
    pub outcome: Outcome,
}

/// All three texts are already [`tidy`]. `prefer` settles conflicts only.
pub fn merge(file: &str, database: &str, base: &str, prefer: Option<Side>) -> Merged {
    let take = |text: &str, base: &str, outcome| Merged {
        text: text.to_string(),
        base: base.to_string(),
        outcome,
    };
    if file == database {
        return take(file, database, Outcome::Same);
    }
    if file.is_empty() {
        let outcome = if base.is_empty() {
            Outcome::FromDatabase
        } else {
            Outcome::Restored
        };
        return take(database, database, outcome);
    }
    // An empty side never erases a text, whoever emptied it.
    if database.is_empty() || database == base {
        return take(file, database, Outcome::FileIsNewer);
    }
    if file == base {
        return take(database, database, Outcome::FromDatabase);
    }
    match prefer {
        Some(Side::File) => take(file, database, Outcome::FileIsNewer),
        Some(Side::Database) => take(database, database, Outcome::FromDatabase),
        None => take(file, base, Outcome::Conflict),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(file: &str, database: &str, base: &str) -> (String, Outcome) {
        let merged = merge(file, database, base, None);
        (merged.text, merged.outcome)
    }

    #[test]
    fn one_changed_side_wins_and_two_conflict() {
        assert_eq!(run("a", "a", "x"), ("a".into(), Outcome::Same));
        assert_eq!(run("a", "b", "a"), ("b".into(), Outcome::FromDatabase));
        assert_eq!(run("b", "a", "a"), ("b".into(), Outcome::FileIsNewer));
        assert_eq!(run("b", "c", "a"), ("b".into(), Outcome::Conflict));
        // Never agreed before: neither may win on its own.
        assert_eq!(run("b", "c", ""), ("b".into(), Outcome::Conflict));
    }

    #[test]
    fn an_empty_side_never_erases_the_other() {
        for base in ["", "a", "other"] {
            assert_eq!(merge("a", "", base, None).text, "a");
            assert_eq!(merge("", "a", base, None).text, "a");
            assert_eq!(merge("a", "", base, Some(Side::Database)).text, "a");
            assert_eq!(merge("", "a", base, Some(Side::File)).text, "a");
        }
        assert_eq!(run("", "", "a"), (String::new(), Outcome::Same));
    }

    #[test]
    fn a_second_merge_changes_nothing() {
        for (file, database, base) in [
            ("a", "b", "a"),
            ("b", "a", "a"),
            ("a", "", "a"),
            ("", "a", "a"),
            ("b", "c", "a"),
        ] {
            for prefer in [None, Some(Side::File), Some(Side::Database)] {
                let first = merge(file, database, base, prefer);
                let second = merge(&first.text, database, &first.base, None);
                assert_eq!(first.text, second.text);
                assert_eq!(first.base, second.base);
            }
        }
    }

    #[test]
    fn a_conflict_ends_when_a_side_is_chosen() {
        let file = merge("b", "c", "a", Some(Side::File));
        assert_eq!(
            merge(&file.text, "c", &file.base, None).outcome,
            Outcome::FileIsNewer
        );
        let database = merge("b", "c", "a", Some(Side::Database));
        assert_eq!(database.text, "c");
    }

    #[test]
    fn line_endings_are_not_a_change() {
        assert_eq!(tidy(" one  \r\ntwo\r\n\r\n"), "one\ntwo");
    }
}
