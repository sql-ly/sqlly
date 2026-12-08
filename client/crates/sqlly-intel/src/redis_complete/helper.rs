//! The Command Helper's model: every command the connected server knows,
//! ranked for a search box, and the skeleton that Insert puts in the editor.
//! Pure logic with no editor or UI, so it is unit-testable and wasm-clean.

use super::acl::AclRules;
use super::spec::{Arg, ArgType, CommandSpec};
use super::vocabulary::{CommandBadge, CommandVocabulary, badges_for_spec};

/// Rows the helper hands to the renderer at most; the list is not virtualized.
pub const MAX_HELP_ROWS: usize = 200;

/// One command in the helper's list. A container such as `CONFIG` is an entry,
/// and each of its subcommands is an entry of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandEntry {
    /// Upper-case: `HSET`, `JSON.GET`, `CONFIG GET` for a subcommand.
    pub name: String,
    pub summary: String,
    pub group: String,
    pub since: Option<String>,
    pub deprecated_since: Option<String>,
    pub badges: Vec<CommandBadge>,
    pub container: bool,
}

/// Every command of the vocabulary in name order, except modules' internal
/// commands.
pub fn command_entries(vocabulary: &CommandVocabulary) -> Vec<CommandEntry> {
    vocabulary
        .commands
        .values()
        .filter(|spec| !spec.is_internal())
        .map(|spec| CommandEntry {
            name: spec.name.clone(),
            summary: spec.summary.clone(),
            group: spec.group.clone(),
            since: spec.since.clone(),
            deprecated_since: spec.deprecated_since.clone(),
            // The badge rules read the command name from the argument
            // list, as they do for a typed line.
            badges: badges_for_spec(spec, &name_words(spec)),
            container: spec.is_container(),
        })
        .collect()
}

fn name_words(spec: &CommandSpec) -> Vec<String> {
    spec.name.split(' ').map(String::from).collect()
}

/// Indexes of `entries` that match `query`, best first. An empty query is
/// every entry in name order. Each word of the query must appear in the
/// command's name, description or group; a word scores highest as the start
/// of the name and lowest anywhere in the description.
pub fn rank_entries(entries: &[CommandEntry], query: &str) -> Vec<usize> {
    let words: Vec<String> = query
        .split_whitespace()
        .map(|word| word.to_ascii_lowercase())
        .collect();
    if words.is_empty() {
        return (0..entries.len()).collect();
    }
    let mut ranked: Vec<(i32, usize)> = entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| score_entry(&words, entry).map(|score| (score, index)))
        .collect();
    ranked.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
    ranked.into_iter().map(|(_, index)| index).collect()
}

fn score_entry(words: &[String], entry: &CommandEntry) -> Option<i32> {
    let name = entry.name.to_ascii_lowercase();
    let summary = entry.summary.to_ascii_lowercase();
    let group = entry.group.to_ascii_lowercase();
    let mut worst = i32::MAX;
    for word in words {
        let score = if name == *word {
            120
        } else if name.starts_with(word.as_str()) {
            100
        } else if name.split(' ').any(|part| part.starts_with(word.as_str())) {
            80
        } else if name.contains(word.as_str()) {
            60
        } else if is_subsequence(word, &name) {
            30
        } else if description_words(&summary).any(|part| part.starts_with(word.as_str())) {
            20
        } else if group.split(' ').any(|part| part.starts_with(word.as_str())) {
            15
        } else {
            return None;
        };
        worst = worst.min(score);
    }
    // Between equally good matches, the shorter name is the closer one.
    Some(worst - (entry.name.len() as i32 / 8))
}

/// The words of a description, with punctuation dropped, so that a query
/// for `key` also matches a description that says `key's`.
fn description_words(summary: &str) -> impl Iterator<Item = &str> {
    summary
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
}

/// True when `needle`'s letters appear in `haystack` in order.
fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut rest = haystack;
    for letter in needle.chars() {
        match rest.find(letter) {
            Some(at) => rest = &rest[at + letter.len_utf8()..],
            None => return false,
        }
    }
    true
}

/// Whether the connection's ACL user may not run `spec`. Unknown rules
/// (`None`) allow everything.
pub fn is_denied(spec: &CommandSpec, acl: Option<&AclRules>) -> bool {
    acl.is_some_and(|rules| !rules.allows(spec))
}

/// What Insert writes for `spec`: the command and its required arguments,
/// each by the name the documentation gives it (`SET key value`,
/// `ZRANGE key start stop`). Optional arguments are left out, and a
/// container is written as its name alone so the next word picks a
/// subcommand.
pub fn insertion_text(spec: &CommandSpec) -> String {
    let mut parts = vec![spec.name.clone()];
    if !spec.is_container() {
        for arg in &spec.arguments {
            if arg.optional {
                continue;
            }
            parts.extend(required_words(arg));
        }
    }
    parts.join(" ")
}

/// The words one required argument contributes to the skeleton.
fn required_words(arg: &Arg) -> Vec<String> {
    match arg.arg_type {
        // The first alternative is the common one (`*` of `*|id`).
        ArgType::OneOf => arg
            .arguments
            .iter()
            .find(|child| !child.optional)
            .map(required_words)
            .unwrap_or_default(),
        // The fixed word that introduces the block, then its required slots
        // (`LIMIT offset count`).
        ArgType::Block => {
            let mut words = Vec::new();
            if let Some(token) = &arg.token {
                words.push(token.clone());
            }
            for child in &arg.arguments {
                if !child.optional {
                    words.extend(required_words(child));
                }
            }
            words
        }
        ArgType::PureToken => arg.token.clone().into_iter().collect(),
        _ => vec![arg.display.clone()],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bundled() -> &'static CommandVocabulary {
        super::super::bundled()
    }

    fn names(vocabulary: &CommandVocabulary, query: &str) -> Vec<String> {
        rank_entries(&command_entries(vocabulary), query)
            .into_iter()
            .take(6)
            .map(|index| command_entries(vocabulary)[index].name.clone())
            .collect()
    }

    #[test]
    fn every_command_is_an_entry_in_name_order() {
        let entries = command_entries(bundled());
        let public = bundled()
            .commands
            .values()
            .filter(|spec| !spec.is_internal())
            .count();
        assert_eq!(entries.len(), public);
        // Modules' own plumbing (`_RG_INTERNALS.…`) is never listed.
        assert!(public < bundled().len());
        assert!(entries.iter().all(|e| !e.name.starts_with('_')));
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted);
        assert!(names.contains(&"CONFIG") && names.contains(&"CONFIG GET"));
        assert!(names.contains(&"JSON.GET") && names.contains(&"FT.CREATE"));
        let get = entries.iter().find(|e| e.name == "GET").unwrap();
        assert_eq!(get.badges, vec![CommandBadge::ReadOnly]);
    }

    #[test]
    fn a_search_needs_every_word_and_prefers_the_name() {
        assert_eq!(names(bundled(), "config ge")[0], "CONFIG GET");
        assert_eq!(names(bundled(), "ZADD")[0], "ZADD");
        // A word that is in no name is looked for in the description:
        // PEXPIRE's description says "expiration" and "milliseconds".
        let described = names(bundled(), "expiration milliseconds");
        assert!(
            described.iter().any(|name| name == "PEXPIRE"),
            "{described:?}"
        );
        assert!(!described.iter().any(|name| name == "TTL"), "{described:?}");
        // Every word must be found: TTL's description has no "milliseconds".
        assert!(
            !names(bundled(), "ttl milliseconds")
                .iter()
                .any(|name| name == "TTL")
        );
        assert!(names(bundled(), "no such command").is_empty());
        assert_eq!(
            rank_entries(&command_entries(bundled()), "   ").len(),
            command_entries(bundled()).len()
        );
    }

    #[test]
    fn insert_writes_the_command_and_its_required_arguments() {
        let vocabulary = bundled();
        let cases = [
            ("SET", "SET key value"),
            ("GET", "GET key"),
            ("ZRANGE", "ZRANGE key start stop"),
            ("CONFIG GET", "CONFIG GET parameter"),
            ("XADD", "XADD key * field value"),
            ("DBSIZE", "DBSIZE"),
            ("CONFIG", "CONFIG"),
        ];
        for (name, expected) in cases {
            let spec = vocabulary.get(name).unwrap();
            assert_eq!(insertion_text(spec), expected, "{name}");
        }
    }

    #[test]
    fn a_denied_command_is_reported_only_when_the_rules_say_so() {
        let vocabulary = bundled();
        let flush = vocabulary.get("FLUSHALL").unwrap();
        assert!(!is_denied(flush, None));
        let rules = AclRules::new(vec!["+@read".to_string(), "-@dangerous".to_string()]);
        assert!(is_denied(flush, Some(&rules)));
        assert!(!is_denied(vocabulary.get("GET").unwrap(), Some(&rules)));
    }
}
