//! Which commands the connection's ACL user may run, worked out from the
//! rules `ACL LIST` prints for it, so completion can set aside the
//! commands the server would refuse with `NOPERM`.
//!
//! A rule selects commands by category (`+@read`, `-@dangerous`), by name
//! (`+get`, `-config|get`) or all of them (`+@all`); `allcommands` and
//! `nocommands` are the bare spellings of `+@all` and `-@all`. The last
//! rule that matches a command decides; a command no rule names is not
//! allowed. Key patterns and channel permissions are not read: a command
//! the rules allow may still be refused for a key outside `~pattern`.
//!
//! A selector in parentheses, `(+get ~app:*)`, is a second set of rules
//! (Redis 7.0+): a command either the root rules or any selector allows is
//! allowed.

use super::spec::CommandSpec;

/// The popup's detail for a command the ACL user cannot run.
pub const ACL_DENIED_DETAIL: &str = "not allowed for your ACL user";

/// The rules of one user, as `ACL LIST` prints them after its name.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AclRules {
    rules: Vec<String>,
    /// The rules of each `( … )` selector.
    selectors: Vec<Vec<String>>,
}

impl AclRules {
    pub fn new(rules: Vec<String>) -> Self {
        Self {
            rules: rules.into_iter().map(|r| r.to_ascii_lowercase()).collect(),
            selectors: Vec::new(),
        }
    }

    /// Root rules plus the rules of each selector.
    pub fn with_selectors(rules: Vec<String>, selectors: Vec<Vec<String>>) -> Self {
        let mut parsed = Self::new(rules);
        parsed.selectors = selectors
            .into_iter()
            .map(|s| s.into_iter().map(|r| r.to_ascii_lowercase()).collect())
            .filter(|s: &Vec<String>| !s.is_empty())
            .collect();
        parsed
    }

    /// Split the words after a user's name into root rules and selectors.
    fn parse_rules(text: &str) -> Self {
        let mut root = Vec::new();
        let mut selectors = Vec::new();
        let mut current: Option<Vec<String>> = None;
        for word in text.split_whitespace() {
            let mut word = word;
            if current.is_none()
                && let Some(rest) = word.strip_prefix('(')
            {
                current = Some(Vec::new());
                word = rest;
            }
            match current.as_mut() {
                Some(selector) => {
                    let (word, closes) = match word.strip_suffix(')') {
                        Some(rest) => (rest, true),
                        None => (word, false),
                    };
                    if !word.is_empty() {
                        selector.push(word.to_string());
                    }
                    if closes && let Some(done) = current.take() {
                        selectors.push(done);
                    }
                }
                None => root.push(word.to_string()),
            }
        }
        if let Some(open) = current {
            selectors.push(open);
        }
        Self::with_selectors(root, selectors)
    }

    /// The rules `ACL LIST` prints for `user`: one `user <name> <rule>…`
    /// line each. `None` when the user has no line (the server refused, or
    /// the name does not match), which callers treat as "no rules known".
    pub fn from_acl_list(lines: &[String], user: &str) -> Option<Self> {
        let user = user.trim();
        lines.iter().find_map(|line| {
            let rest = line.trim_start().strip_prefix("user ")?.trim_start();
            let (name, rules) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            (name == user).then(|| Self::parse_rules(rules))
        })
    }

    /// True when nothing is known about the user's rules: every command is
    /// then offered as usual.
    pub fn is_unknown(&self) -> bool {
        self.rules.is_empty() && self.selectors.is_empty()
    }

    /// Whether `spec` may run under these rules. SQLly's own `SQLLY.*`
    /// commands are answered by the app and never need a permission.
    pub fn allows(&self, spec: &CommandSpec) -> bool {
        if self.is_unknown() || spec.name.starts_with("SQLLY.") {
            return true;
        }
        rules_allow(&self.rules, spec)
            || self
                .selectors
                .iter()
                .any(|selector| rules_allow(selector, spec))
    }
}

/// Whether one list of rules (the root rules, or one selector's) allows
/// `spec`: the last rule naming the command decides.
fn rules_allow(rules: &[String], spec: &CommandSpec) -> bool {
    // `CONFIG GET` is refused as a whole unless a rule names the
    // container or that subcommand.
    let container = match spec.name.split_once(' ') {
        Some((container, _)) => container,
        None => spec.name.as_str(),
    };
    let mut allowed = false;
    for rule in rules {
        let (allow, selector) = if let Some(rest) = rule.strip_prefix('+') {
            (true, rest)
        } else if let Some(rest) = rule.strip_prefix('-') {
            (false, rest)
        } else if rule == "allcommands" {
            (true, "@all")
        } else if rule == "nocommands" {
            (false, "@all")
        } else {
            continue;
        };
        if let Some(category) = selector.strip_prefix('@') {
            // `@all` is the category of every command.
            if category == "all"
                || spec
                    .info
                    .acl_categories
                    .iter()
                    .any(|c| c.trim_start_matches('@').eq_ignore_ascii_case(category))
            {
                allowed = allow;
            }
        } else if selector.contains('|') {
            if selector.eq_ignore_ascii_case(&spec.name.replace(' ', "|")) {
                allowed = allow;
            }
        } else if selector.eq_ignore_ascii_case(container) {
            allowed = allow;
        }
    }
    allowed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redis_complete::bundled;

    fn rules(lines: &[&str], user: &str) -> AclRules {
        let lines: Vec<String> = lines.iter().map(|s| s.to_string()).collect();
        AclRules::from_acl_list(&lines, user).expect("user has a line")
    }

    fn spec(name: &str) -> &CommandSpec {
        bundled().get(name).expect("known command")
    }

    #[test]
    fn a_default_user_with_everything_allowed_can_run_any_command() {
        let rules = rules(&["user default on nopass ~* &* +@all"], "default");
        assert!(rules.allows(spec("GET")));
        assert!(rules.allows(spec("FLUSHALL")));
        assert!(rules.allows(spec("CONFIG GET")));
    }

    #[test]
    fn the_last_matching_rule_decides() {
        let rules = rules(&["user ro on ~* +@all -@dangerous -@write"], "ro");
        assert!(rules.allows(spec("GET")));
        assert!(!rules.allows(spec("SET")));
        assert!(!rules.allows(spec("FLUSHALL")));
    }

    #[test]
    fn a_command_named_by_a_rule_beats_its_categories() {
        let rules = rules(
            &["user app on ~* +@read +@write -config +config|get"],
            "app",
        );
        assert!(rules.allows(spec("CONFIG GET")));
        assert!(!rules.allows(spec("CONFIG SET")));
    }

    #[test]
    fn a_command_no_rule_names_is_refused() {
        let rules = rules(&["user stats on ~* +info +latency|latest"], "stats");
        assert!(rules.allows(spec("INFO")));
        assert!(!rules.allows(spec("GET")));
    }

    #[test]
    fn sqlly_commands_never_need_a_permission() {
        let rules = rules(&["user stats on ~* +info"], "stats");
        assert!(rules.allows(spec("SQLLY.KEYS")));
    }

    #[test]
    fn the_bare_aliases_still_decide() {
        let refused = rules(&["user none on ~* nocommands"], "none");
        assert!(!refused.allows(spec("GET")));
        let allowed = rules(&["user all on ~* allcommands"], "all");
        assert!(allowed.allows(spec("FLUSHALL")));
    }

    #[test]
    fn a_command_granted_only_by_a_selector_is_allowed() {
        let rules = rules(
            &[
                "user app on #abc ~* resetchannels -@all +info (+get ~app:*) (+@stream ~events:* resetchannels)",
            ],
            "app",
        );
        assert!(rules.allows(spec("INFO")));
        assert!(rules.allows(spec("GET")), "granted by the first selector");
        assert!(rules.allows(spec("XADD")), "granted by the second selector");
        assert!(!rules.allows(spec("SET")));
        // A one-word selector closes on the same word.
        let single = rules_for("user s on -@all (+ping)", "s");
        assert!(single.allows(spec("PING")));
        assert!(!single.allows(spec("GET")));
        // A selector alone still means the rules are known.
        let only = AclRules::with_selectors(Vec::new(), vec![vec!["+get".into()]]);
        assert!(!only.is_unknown());
        assert!(!only.allows(spec("SET")));
    }

    fn rules_for(line: &str, user: &str) -> AclRules {
        AclRules::from_acl_list(&[line.to_string()], user).expect("user has a line")
    }

    #[test]
    fn a_missing_user_line_means_nothing_is_known() {
        let lines: Vec<String> = vec!["user other on ~* +@all".to_string()];
        let rules = AclRules::from_acl_list(&lines, "default").unwrap_or_default();
        assert!(rules.is_unknown());
        assert!(rules.allows(spec("FLUSHALL")));
    }
}
