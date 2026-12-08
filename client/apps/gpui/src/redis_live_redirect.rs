//! SUBSCRIBE, PSUBSCRIBE, SSUBSCRIBE and MONITOR typed in a Redis query tab
//! would hold the connection forever, so the engine refuses them. Instead of
//! a dead-end error, the Run path offers the tool built for the job: the
//! Activity Monitor's Pub/Sub tab, prefilled with the channels and patterns
//! from the script and subscribed, or its Profiler tab for MONITOR.
//!
//! This module only reads the script and builds the Pub/Sub viewer's
//! channel list (the viewer's own syntax: comma-separated, a glob makes a
//! pattern, a leading `=` forces a literal channel, a leading `#` a sharded
//! one). Pure, so the extraction is tested without a window.

use sqlly_intel::query::safety::redis::{RedisCommand, parse_script, tokenize_line_spans};

/// The live tool a script's blocking command belongs in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LiveRedirect {
    /// Watch these channels in the Pub/Sub viewer. `channels` is the
    /// viewer's input text; `skipped` lists names the viewer's syntax
    /// cannot express (a comma in the name, or a pattern that starts with
    /// `=` or `#`), so the prompt can say they were left out.
    PubSub {
        command: String,
        channels: String,
        skipped: Vec<String>,
    },
    /// Capture commands with the Profiler instead of MONITOR.
    Profiler,
}

/// Whether `name` contains a glob metacharacter the viewer reads as "this
/// is a pattern".
fn has_glob(name: &str) -> bool {
    name.bytes().any(|b| matches!(b, b'*' | b'?' | b'[' | b']'))
}

/// The viewer entry for one SUBSCRIBE channel: as typed when the viewer
/// would read it back as the same plain channel, `=`-prefixed when it holds
/// a glob character or starts with a marker of its own.
fn channel_entry(name: &str) -> Option<String> {
    if name.is_empty() || name.contains(',') || name.trim() != name {
        return None;
    }
    if has_glob(name) || name.starts_with('=') || name.starts_with('#') {
        Some(format!("={name}"))
    } else {
        Some(name.to_string())
    }
}

/// The viewer entry for one PSUBSCRIBE pattern. A pattern without glob
/// characters matches exactly one channel, so it subscribes as that channel.
fn pattern_entry(pattern: &str) -> Option<String> {
    if pattern.is_empty() || pattern.contains(',') || pattern.trim() != pattern {
        return None;
    }
    if has_glob(pattern) {
        // A leading marker would be read as literal/sharded, not a pattern.
        (!pattern.starts_with('=') && !pattern.starts_with('#')).then(|| pattern.to_string())
    } else {
        channel_entry(pattern)
    }
}

/// The viewer entry for one SSUBSCRIBE shard channel.
fn sharded_entry(name: &str) -> Option<String> {
    if name.is_empty() || name.contains(',') || name.trim() != name {
        return None;
    }
    Some(format!("#{name}"))
}

/// The commands of `script`, skipping lines that do not parse (the engine
/// reports those on its own) rather than giving up on the whole script.
fn commands(script: &str) -> Vec<RedisCommand> {
    if let Ok(commands) = parse_script(script) {
        return commands;
    }
    script
        .split('\n')
        .enumerate()
        .filter_map(|(index, raw)| {
            let line = raw.trim_end_matches('\r').trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
                return None;
            }
            tokenize_line_spans(line, index + 1)
                .ok()
                .map(|(args, _)| RedisCommand {
                    line: index + 1,
                    args,
                })
        })
        .filter(|command| !command.args.is_empty())
        .collect()
}

/// The live tool for the first blocking listener in `script`, with every
/// SUBSCRIBE-family line's channels gathered in order (duplicates once).
/// `None` when the script has no SUBSCRIBE, PSUBSCRIBE, SSUBSCRIBE or
/// MONITOR (a `SQLLY.ON <target>` prefix is looked through).
pub fn live_tool_redirect(script: &str) -> Option<LiveRedirect> {
    let mut first: Option<String> = None;
    let mut entries: Vec<String> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    for command in commands(script) {
        let command = command.on_node().map(|(_, inner)| inner).unwrap_or(command);
        let name = command.name();
        let entry: fn(&str) -> Option<String> = match name.as_str() {
            "SUBSCRIBE" => channel_entry,
            "PSUBSCRIBE" => pattern_entry,
            "SSUBSCRIBE" => sharded_entry,
            "MONITOR" => {
                if first.is_none() {
                    return Some(LiveRedirect::Profiler);
                }
                continue;
            }
            _ => continue,
        };
        first.get_or_insert_with(|| name.clone());
        for index in 1..command.args.len() {
            let raw = command.arg_text(index);
            match entry(&raw) {
                Some(text) if !entries.contains(&text) => entries.push(text),
                Some(_) => {}
                None => skipped.push(raw),
            }
        }
    }
    let command = first?;
    Some(LiveRedirect::PubSub {
        command,
        channels: entries.join(", "),
        skipped,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pubsub(script: &str) -> (String, String, Vec<String>) {
        match live_tool_redirect(script) {
            Some(LiveRedirect::PubSub {
                command,
                channels,
                skipped,
            }) => (command, channels, skipped),
            other => panic!("expected a Pub/Sub redirect, got {other:?}"),
        }
    }

    #[test]
    fn subscribe_channels_become_the_viewer_list() {
        let (command, channels, skipped) = pubsub("SUBSCRIBE news alerts");
        assert_eq!(command, "SUBSCRIBE");
        assert_eq!(channels, "news, alerts");
        assert!(skipped.is_empty());
    }

    #[test]
    fn patterns_keep_their_globs_and_plain_patterns_become_channels() {
        let (command, channels, _) = pubsub("psubscribe events:* user:?:login exact");
        assert_eq!(command, "PSUBSCRIBE");
        assert_eq!(channels, "events:*, user:?:login, exact");
    }

    #[test]
    fn literal_channels_with_glob_characters_are_forced_literal() {
        let (_, channels, _) = pubsub("SUBSCRIBE orders[eu] =odd #hash plain");
        assert_eq!(channels, "=orders[eu], ==odd, =#hash, plain");
        // And the viewer reads each one back as the same literal channel.
        let targets = sqlly_services::redis_live::parse_subscribe_targets(&channels);
        use sqlly_services::redis_live::SubscribeTarget::Channel;
        assert_eq!(
            targets,
            vec![
                Channel("orders[eu]".into()),
                Channel("=odd".into()),
                Channel("#hash".into()),
                Channel("plain".into()),
            ]
        );
    }

    #[test]
    fn sharded_channels_get_the_hash_prefix() {
        let (command, channels, _) = pubsub("SSUBSCRIBE orders {user}:feed");
        assert_eq!(command, "SSUBSCRIBE");
        assert_eq!(channels, "#orders, #{user}:feed");
        let targets = sqlly_services::redis_live::parse_subscribe_targets(&channels);
        use sqlly_services::redis_live::SubscribeTarget::Sharded;
        assert_eq!(
            targets,
            vec![Sharded("orders".into()), Sharded("{user}:feed".into())]
        );
    }

    #[test]
    fn names_the_viewer_cannot_express_are_reported_not_mangled() {
        let (_, channels, skipped) = pubsub("SUBSCRIBE \"a,b\" ok\nPSUBSCRIBE #*");
        assert_eq!(channels, "ok");
        assert_eq!(skipped, vec!["a,b".to_string(), "#*".to_string()]);
    }

    #[test]
    fn every_subscribe_line_contributes_once_and_quoted_names_survive() {
        let script = "GET k\nSUBSCRIBE a \"with space\"\n# comment\nPSUBSCRIBE b*\nSUBSCRIBE a\n";
        let (command, channels, _) = pubsub(script);
        assert_eq!(command, "SUBSCRIBE");
        assert_eq!(channels, "a, with space, b*");
    }

    #[test]
    fn monitor_goes_to_the_profiler_and_plain_scripts_go_nowhere() {
        assert_eq!(live_tool_redirect("MONITOR"), Some(LiveRedirect::Profiler));
        assert_eq!(
            live_tool_redirect("SQLLY.ON masters MONITOR"),
            Some(LiveRedirect::Profiler)
        );
        assert_eq!(live_tool_redirect("GET k\nSET k v"), None);
        assert_eq!(live_tool_redirect(""), None);
        // The first listener decides the tool.
        assert_eq!(pubsub("SUBSCRIBE a\nMONITOR").0, "SUBSCRIBE");
    }

    #[test]
    fn a_cluster_prefix_is_looked_through() {
        let (command, channels, _) = pubsub("SQLLY.ON masters SUBSCRIBE news");
        assert_eq!(command, "SUBSCRIBE");
        assert_eq!(channels, "news");
    }

    #[test]
    fn crlf_scripts_and_unparsable_lines_still_redirect() {
        let (_, channels, _) = pubsub("SET \"unterminated\r\nSUBSCRIBE news\r\n");
        assert_eq!(channels, "news");
    }
}
