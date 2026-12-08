//! What is inside a key, for the argument slots that name part of it and
//! for the key hover card.
//!
//! - Completion: a command whose documented argument is a `field`,
//!   `member`, stream `id` / `start` / `end` or JSON `path` of the key typed
//!   earlier on the line offers that key's own fields, members, recent entry
//!   IDs or document paths, plus the special IDs (`-`, `+`, `$`, `>`) the
//!   slot accepts. The slot is found from the command docs (the argument's
//!   name and the command's group), not from a list of commands.
//! - Hover: resting on a key name shows its type, TTL, size, memory,
//!   encoding and the first few elements.
//!
//! Nothing here talks to a server. A slot that needs a key's contents
//! queues a [`DetailRequest`]; the app runs one bounded read-only command
//! ([`ContentKind::lookup_command`], [`preview_command`]) and files the
//! answer back. Answers are kept per `(database, key)` for a few seconds,
//! and a run that writes a key forgets them ([`written_keys`]).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::complete::{CompletionOptions, RedisCompletion, starts_with_ci};
use super::context::{SlotExpectation, expectation, line_context, on_node_prefix_len};
use super::spec::{ArgType, CommandSpec};
use super::values::{ValueCatalog, ValueRequest, insert_text};
use super::vocabulary::CommandVocabulary;
use crate::intellisense::{CompletionItem, CompletionKind, CompletionSource};
use crate::query::safety::redis::quote_argument;

/// How long a key's listed contents are offered before the next request
/// refreshes them.
pub const CONTENTS_FRESH_FOR: Duration = Duration::from_secs(10);
/// How long a key's hover details stay current.
pub const PEEK_FRESH_FOR: Duration = Duration::from_secs(10);
/// How long the server's function list stays current.
pub const FUNCTIONS_FRESH_FOR: Duration = Duration::from_secs(30);
/// Fields, members or JSON paths one lookup lists at most.
pub const MAX_CONTENT_ITEMS: usize = 100;
/// Recent stream entry IDs one lookup lists.
pub const STREAM_ID_SAMPLE: usize = 20;
/// Elements a hover card previews.
pub const PREVIEW_ITEMS: usize = 5;
/// Bytes of a string value a hover card previews.
pub const PREVIEW_STRING_BYTES: usize = 200;
/// A preview value longer than this is cut with an ellipsis.
const PREVIEW_VALUE_CHARS: usize = 80;
/// Keys whose contents or details are remembered at once; the oldest go
/// first past this.
const MAX_CACHED_KEYS: usize = 256;

const SPECIAL_SCORE: i32 = 92;
const CONTENT_SCORE: i32 = 89;

/// What part of a key an argument slot names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContentKind {
    HashField,
    SetMember,
    ZsetMember,
    StreamId,
    JsonPath,
}

impl ContentKind {
    /// What the completion popup calls one of these.
    pub fn detail(self) -> &'static str {
        match self {
            ContentKind::HashField => "hash field",
            ContentKind::SetMember => "set member",
            ContentKind::ZsetMember => "sorted set member",
            ContentKind::StreamId => "stream entry ID",
            ContentKind::JsonPath => "JSON path",
        }
    }

    /// The bounded, read-only script that lists what is inside `key`:
    /// `HRANDFIELD` / `SRANDMEMBER` with a positive count (distinct
    /// elements, never more than the count, hash values left out),
    /// `ZRANGE` over the first ranks, the newest stream entries, and the
    /// JSON document's top-level names with each one's own names.
    pub fn lookup_command(self, key: &str) -> String {
        let key = quote_argument(key.as_bytes());
        match self {
            ContentKind::HashField => format!("HRANDFIELD {key} {MAX_CONTENT_ITEMS}"),
            ContentKind::SetMember => format!("SRANDMEMBER {key} {MAX_CONTENT_ITEMS}"),
            ContentKind::ZsetMember => format!("ZRANGE {key} 0 {}", MAX_CONTENT_ITEMS - 1),
            ContentKind::StreamId => format!("XREVRANGE {key} + - COUNT {STREAM_ID_SAMPLE}"),
            ContentKind::JsonPath => format!("JSON.OBJKEYS {key} .\nJSON.OBJKEYS {key} $.*"),
        }
    }

    /// The column of the lookup's first result set that holds the names.
    pub fn lookup_column(self) -> &'static str {
        match self {
            ContentKind::StreamId => "id",
            _ => "value",
        }
    }
}

/// A lookup behind key contents, a key hover or function names.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DetailRequest {
    /// The fields, members, recent entry IDs or JSON paths of a key.
    Contents {
        database: String,
        key: String,
        kind: ContentKind,
    },
    /// A key's type, TTL, size, memory, encoding and first elements.
    Peek { database: String, key: String },
    /// The functions and libraries `FUNCTION LIST` reports.
    Functions,
}

/// What a key hover card shows once the server answered.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyPeek {
    /// `string`, `hash`, …, `none` when the key does not exist.
    pub kind: String,
    /// `None` when the key never expires.
    pub ttl_seconds: Option<i64>,
    pub encoding: Option<String>,
    /// `None` when the server or user cannot measure memory.
    pub memory_bytes: Option<i64>,
    /// Bytes of a string, elements of a container.
    pub length: Option<i64>,
    /// The first few elements as (name, value): field and value, member
    /// and score, entry ID and fields; an empty name for a string or list.
    pub preview: Vec<(String, String)>,
    /// The preview lookup has not answered yet.
    pub preview_pending: bool,
}

impl KeyPeek {
    /// True when the key was not there.
    pub fn is_missing(&self) -> bool {
        self.kind == "none" || self.kind.is_empty()
    }
}

/// The hover card's state for one key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyDetail {
    /// The lookup is queued or running.
    Loading,
    Ready(Arc<KeyPeek>),
    /// The server refused (an ACL rule) or failed; the text says why.
    Unavailable(String),
}

/// The server's functions, from `FUNCTION LIST`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FunctionNames {
    /// `(function, library)` pairs.
    pub functions: Vec<(String, String)>,
    pub libraries: Vec<String>,
}

struct Stamped<T> {
    at: Instant,
    value: T,
}

/// `(database, key, kind)`.
type ContentsKey = (String, String, ContentKind);

/// The per-connection store behind [`ValueCatalog`]'s key details.
#[derive(Default)]
pub struct DetailStore {
    contents: HashMap<ContentsKey, Stamped<Arc<Vec<String>>>>,
    peeks: HashMap<(String, String), Stamped<KeyDetail>>,
    functions: Option<Stamped<Arc<FunctionNames>>>,
    functions_denied: bool,
}

/// Drop the oldest entries of `map` until it holds at most `cap`.
fn evict_oldest<K: Clone + Eq + std::hash::Hash, V>(map: &mut HashMap<K, Stamped<V>>, cap: usize) {
    while map.len() > cap {
        let Some(oldest) = map
            .iter()
            .min_by_key(|(_, stamped)| stamped.at)
            .map(|(key, _)| key.clone())
        else {
            return;
        };
        map.remove(&oldest);
    }
}

impl DetailStore {
    /// The cached contents and whether they are still fresh at `now`.
    pub fn contents_at(
        &self,
        database: &str,
        key: &str,
        kind: ContentKind,
        now: Instant,
    ) -> Option<(Arc<Vec<String>>, bool)> {
        self.contents
            .get(&(database.to_string(), key.to_string(), kind))
            .map(|s| {
                (
                    s.value.clone(),
                    now.saturating_duration_since(s.at) <= CONTENTS_FRESH_FOR,
                )
            })
    }

    pub fn set_contents_at(
        &mut self,
        database: &str,
        key: &str,
        kind: ContentKind,
        values: Vec<String>,
        now: Instant,
    ) {
        self.contents.insert(
            (database.to_string(), key.to_string(), kind),
            Stamped {
                at: now,
                value: Arc::new(values),
            },
        );
        evict_oldest(&mut self.contents, MAX_CACHED_KEYS);
    }

    /// The hover details and whether they are still fresh at `now`.
    pub fn peek_at(&self, database: &str, key: &str, now: Instant) -> Option<(KeyDetail, bool)> {
        self.peeks
            .get(&(database.to_string(), key.to_string()))
            .map(|s| {
                (
                    s.value.clone(),
                    now.saturating_duration_since(s.at) <= PEEK_FRESH_FOR,
                )
            })
    }

    pub fn set_peek_at(&mut self, database: &str, key: &str, detail: KeyDetail, now: Instant) {
        self.peeks.insert(
            (database.to_string(), key.to_string()),
            Stamped {
                at: now,
                value: detail,
            },
        );
        evict_oldest(&mut self.peeks, MAX_CACHED_KEYS);
    }

    /// The function list and whether it is still fresh at `now`; `None`
    /// also when the server refused it.
    pub fn functions_at(&self, now: Instant) -> Option<(Arc<FunctionNames>, bool)> {
        self.functions.as_ref().map(|s| {
            (
                s.value.clone(),
                now.saturating_duration_since(s.at) <= FUNCTIONS_FRESH_FOR,
            )
        })
    }

    /// Forget what is known about `keys` in `database`.
    pub fn forget_keys(&mut self, database: &str, keys: &[String]) {
        self.contents
            .retain(|(db, key, _), _| db != database || !keys.contains(key));
        self.peeks
            .retain(|(db, key), _| db != database || !keys.contains(key));
    }

    /// Forget every key of `database`.
    pub fn forget_database(&mut self, database: &str) {
        self.contents.retain(|(db, _, _), _| db != database);
        self.peeks.retain(|(db, _), _| db != database);
    }
}

impl ValueCatalog {
    /// The listed contents of `key`, or `None` before the first answer.
    /// A missing or stale list queues a lookup.
    pub fn contents_for(
        &self,
        database: &str,
        key: &str,
        kind: ContentKind,
    ) -> Option<Arc<Vec<String>>> {
        let found = self
            .read_details(|store| store.contents_at(database, key, kind, Instant::now()))
            .flatten();
        if !found.as_ref().is_some_and(|(_, fresh)| *fresh) {
            self.need(ValueRequest::Detail(DetailRequest::Contents {
                database: database.to_string(),
                key: key.to_string(),
                kind,
            }));
        }
        found.map(|(values, _)| values)
    }

    /// File a contents lookup's answer (an empty list when the key is
    /// gone, of another type, or the server refused).
    pub fn set_contents(&self, database: &str, key: &str, kind: ContentKind, values: Vec<String>) {
        self.write_details(|store| {
            store.set_contents_at(database, key, kind, values, Instant::now())
        });
    }

    /// The hover details of `key`; a missing or stale answer queues a
    /// lookup (a stale one is still shown meanwhile).
    pub fn key_detail(&self, database: &str, key: &str) -> KeyDetail {
        let found = self
            .read_details(|store| store.peek_at(database, key, Instant::now()))
            .flatten();
        if !found.as_ref().is_some_and(|(_, fresh)| *fresh) {
            self.need(ValueRequest::Detail(DetailRequest::Peek {
                database: database.to_string(),
                key: key.to_string(),
            }));
        }
        found.map_or(KeyDetail::Loading, |(detail, _)| detail)
    }

    /// File a key's details (the preview may follow with
    /// [`ValueCatalog::set_key_preview`]).
    pub fn set_key_detail(&self, database: &str, key: &str, detail: KeyDetail) {
        self.write_details(|store| store.set_peek_at(database, key, detail, Instant::now()));
    }

    /// Add the preview to a key's filed details.
    pub fn set_key_preview(&self, database: &str, key: &str, preview: Vec<(String, String)>) {
        self.write_details(|store| {
            let Some((KeyDetail::Ready(peek), _)) = store.peek_at(database, key, Instant::now())
            else {
                return;
            };
            let mut peek = (*peek).clone();
            peek.preview = preview;
            peek.preview_pending = false;
            store.set_peek_at(
                database,
                key,
                KeyDetail::Ready(Arc::new(peek)),
                Instant::now(),
            );
        });
    }

    /// The server's functions, or `None` before the first answer or after
    /// a refusal. Asked for lazily, the first time a slot needs them.
    pub fn functions(&self) -> Option<Arc<FunctionNames>> {
        let (found, denied) = self
            .read_details(|store| (store.functions_at(Instant::now()), store.functions_denied))
            .unwrap_or((None, true));
        if !denied && !found.as_ref().is_some_and(|(_, fresh)| *fresh) {
            self.need(ValueRequest::Detail(DetailRequest::Functions));
        }
        found.map(|(names, _)| names)
    }

    pub fn set_functions(&self, names: FunctionNames) {
        self.write_details(|store| {
            store.functions_denied = false;
            store.functions = Some(Stamped {
                at: Instant::now(),
                value: Arc::new(names),
            });
        });
    }

    /// The server refused `FUNCTION LIST`; it is not asked again on this
    /// connection.
    pub fn mark_functions_denied(&self) {
        self.write_details(|store| {
            store.functions_denied = true;
            store.functions = None;
        });
    }

    /// A run finished: forget what it may have changed.
    pub fn forget_written(&self, database: &str, written: &WrittenKeys) {
        if written.is_empty() {
            return;
        }
        self.write_details(|store| {
            if written.everything {
                store.forget_database(database);
            } else {
                store.forget_keys(database, &written.keys);
            }
            if written.functions {
                store.functions = None;
            }
        });
    }
}

/// The part of a key the caret's slot names, the key it belongs to, and
/// the special values the slot also accepts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentSlot<'a> {
    /// `None` when only the specials apply (an `XREAD` ID).
    pub kind: Option<ContentKind>,
    pub key: Option<&'a str>,
    /// `(value, what it means)`.
    pub specials: &'static [(&'static str, &'static str)],
}

const NO_SPECIALS: &[(&str, &str)] = &[];
const FIRST_ENTRY: &[(&str, &str)] = &[("-", "the first entry")];
const LAST_ENTRY: &[(&str, &str)] = &[("+", "the last entry")];
const FROM_START: &[(&str, &str)] = &[("0-0", "from the first entry")];
const GROUP_START: &[(&str, &str)] = &[
    ("$", "only entries added from now on"),
    ("0", "every entry"),
];
const JSON_ROOT: &[(&str, &str)] = &[("$", "the whole document")];

/// The word typed for the command's first key, when that key is the first
/// argument (or follows only fixed required positionals), so a slot after
/// it can name part of it.
fn first_key<'a>(spec: &CommandSpec, typed: &'a [String]) -> Option<&'a str> {
    for (index, arg) in spec.arguments.iter().enumerate() {
        if arg.arg_type == ArgType::Key {
            return typed.get(index).map(String::as_str);
        }
        if arg.optional || arg.multiple || arg.token.is_some() || arg.is_token_bearing() {
            return None;
        }
    }
    None
}

/// What the caret's slot names inside a key, from the command docs: the
/// argument's documented name and the command's group.
pub fn content_slot<'a>(
    spec: &CommandSpec,
    typed: &'a [String],
    slot: &SlotExpectation<'_>,
) -> Option<ContentSlot<'a>> {
    // The slot's argument: the positional one, or an ID whose alternatives
    // start with a fixed word (`XGROUP CREATE key group <id | $>` offers
    // `$` as a token and leaves no positional).
    let argument = match slot.positional {
        Some(arg) if matches!(arg.arg_type, ArgType::String | ArgType::OneOf) => arg.name.as_str(),
        Some(_) => return None,
        None => slot
            .tokens
            .iter()
            .find(|(_, owner)| {
                owner.arg_type == ArgType::OneOf
                    && owner.arguments.iter().any(|child| child.name == "id")
            })
            .map(|_| "id")?,
    };
    let name = spec.name.as_str();
    let (kind, specials) = match (spec.group.as_str(), argument) {
        // Adding a field or member that is already there changes nothing.
        ("hash", "field") if name != "HSETNX" => (Some(ContentKind::HashField), NO_SPECIALS),
        ("set", "member") if name != "SADD" => (Some(ContentKind::SetMember), NO_SPECIALS),
        ("sorted-set", "member") => (Some(ContentKind::ZsetMember), NO_SPECIALS),
        ("geo", member) if member.starts_with("member") && name != "GEOADD" => {
            (Some(ContentKind::ZsetMember), NO_SPECIALS)
        }
        ("json", "path") => (Some(ContentKind::JsonPath), JSON_ROOT),
        ("stream", "start" | "end" | "id" | "lastid") => match (name, argument) {
            ("XRANGE" | "XPENDING", "start") | ("XREVRANGE", "start") => {
                (Some(ContentKind::StreamId), FIRST_ENTRY)
            }
            ("XRANGE" | "XPENDING", "end") | ("XREVRANGE", "end") => {
                (Some(ContentKind::StreamId), LAST_ENTRY)
            }
            ("XAUTOCLAIM", "start") => (Some(ContentKind::StreamId), FROM_START),
            ("XDEL" | "XACK" | "XCLAIM", _) => (Some(ContentKind::StreamId), NO_SPECIALS),
            ("XGROUP CREATE" | "XGROUP SETID", "id") => (Some(ContentKind::StreamId), GROUP_START),
            _ => return None,
        },
        _ => return None,
    };
    let key = kind.and_then(|_| first_key(spec, typed));
    if kind.is_some() && key.is_none() && specials.is_empty() {
        return None;
    }
    Some(ContentSlot {
        kind: key.and(kind),
        key,
        specials,
    })
}

/// A JSON path as typed in the line's style: `$.a.b` for JSONPath, `.a.b`
/// for the legacy syntax (when the typed prefix starts with a dot).
fn path_in_style(path: &str, prefix: &str) -> String {
    if prefix.starts_with('.') || prefix.starts_with('[') {
        path.strip_prefix('$').unwrap_or(path).to_string()
    } else {
        path.to_string()
    }
}

/// One JSON object member appended to a path.
fn path_child(parent: &str, name: &str) -> String {
    let plain = !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_alphanumeric() || c == '_');
    if plain {
        format!("{parent}.{name}")
    } else {
        format!(
            "{parent}[\"{}\"]",
            name.replace('\\', "\\\\").replace('"', "\\\"")
        )
    }
}

/// The JSON paths of a document from `JSON.OBJKEYS key .` (the top-level
/// names, `top`) and `JSON.OBJKEYS key $.*` (one entry per top-level
/// value: its own names as a JSON array, or nothing when it is not an
/// object), top level first then one nested level.
pub fn json_paths(top: &[String], nested: &[Option<String>]) -> Vec<String> {
    let mut paths: Vec<String> = top.iter().map(|name| path_child("$", name)).collect();
    for (name, children) in top.iter().zip(nested) {
        let Some(children) = children else {
            continue;
        };
        let Ok(serde_json::Value::Array(children)) = serde_json::from_str(children) else {
            continue;
        };
        let parent = path_child("$", name);
        for child in children {
            if let serde_json::Value::String(child) = child {
                paths.push(path_child(&parent, &child));
            }
            if paths.len() >= MAX_CONTENT_ITEMS {
                return paths;
            }
        }
    }
    paths.truncate(MAX_CONTENT_ITEMS);
    paths
}

fn item(
    label: &str,
    insert: String,
    score: i32,
    detail: &str,
    span: (usize, usize),
) -> CompletionItem {
    CompletionItem {
        label: label.to_string(),
        insert_text: insert,
        kind: CompletionKind::Value,
        source: CompletionSource::LiveMetadata,
        score,
        detail: detail.to_string(),
        replace_span: Some(span),
    }
}

/// Add the key's own fields, members, entry IDs or paths (and the special
/// values the slot accepts) to the popup.
pub(super) fn extend_completion(
    out: &mut RedisCompletion,
    spec: &CommandSpec,
    typed: &[String],
    slot: &SlotExpectation<'_>,
    prefix: &str,
    span: (usize, usize),
    options: &CompletionOptions<'_>,
) {
    let (database, values) = (options.database, options.values);
    let Some(found) = content_slot(spec, typed, slot) else {
        return;
    };
    let mut offered: Vec<CompletionItem> = Vec::new();
    for (value, meaning) in found.specials {
        if starts_with_ci(value, prefix) {
            offered.push(item(value, value.to_string(), SPECIAL_SCORE, meaning, span));
        }
    }
    if let (Some(kind), Some(key)) = (found.kind, found.key)
        && let Some(listed) = values.contents_for(database, key, kind)
    {
        let detail = format!("{} of {key}", kind.detail());
        for value in listed.iter() {
            let label = if kind == ContentKind::JsonPath {
                path_in_style(value, prefix)
            } else {
                value.clone()
            };
            if !starts_with_ci(&label, prefix) {
                continue;
            }
            let mut score = CONTENT_SCORE;
            if label == prefix {
                score += crate::intellisense::EXACT_LABEL_BOOST;
            }
            offered.push(item(&label, insert_text(&label), score, &detail, span));
            if offered.len() >= MAX_CONTENT_ITEMS {
                break;
            }
        }
    }
    for candidate in offered {
        if !out.items.iter().any(|i| i.label == candidate.label) {
            out.items.push(candidate);
        }
    }
}

/// The key name under `offset` when the word sits in a key slot of its
/// command, with the word's span.
pub fn key_hover_target(
    text: &str,
    offset: usize,
    vocabulary: &CommandVocabulary,
) -> Option<(String, (usize, usize))> {
    let ctx = line_context(text, offset);
    if ctx.is_opaque() {
        return None;
    }
    let index = ctx
        .all
        .iter()
        .position(|w| w.start <= offset && offset <= w.end)?;
    let prefix = on_node_prefix_len(&ctx.all);
    if index < prefix {
        return None;
    }
    let words = &ctx.all[prefix..];
    let index = index - prefix;
    let args: Vec<String> = words.iter().map(|w| w.text.clone()).collect();
    let (spec, consumed) = vocabulary.resolve(&args)?;
    if index < consumed {
        return None;
    }
    let typed = &args[consumed..index];
    if !expectation(spec, typed).wants_key() || super::scripting::is_argv_slot(spec, typed) {
        return None;
    }
    let word = &words[index];
    (!word.text.is_empty()).then(|| (word.text.clone(), (word.start, word.end)))
}

/// The bounded read-only command that previews a key of `kind` for the
/// hover card; `None` for types without a preview.
pub fn preview_command(kind: &str, key: &str) -> Option<String> {
    let key = quote_argument(key.as_bytes());
    let last = PREVIEW_ITEMS - 1;
    Some(match kind {
        "string" => format!("GETRANGE {key} 0 {}", PREVIEW_STRING_BYTES - 1),
        "hash" => format!("HSCAN {key} 0 COUNT {PREVIEW_ITEMS}"),
        "list" => format!("LRANGE {key} 0 {last}"),
        "set" => format!("SSCAN {key} 0 COUNT {PREVIEW_ITEMS}"),
        "zset" => format!("ZRANGE {key} 0 {last} WITHSCORES"),
        "stream" => format!("XREVRANGE {key} + - COUNT {PREVIEW_ITEMS}"),
        "ReJSON-RL" | "json" => format!("JSON.OBJKEYS {key} ."),
        _ => return None,
    })
}

/// The columns of a [`preview_command`] answer that hold each element's
/// name and value.
pub fn preview_columns(kind: &str) -> (Option<&'static str>, Option<&'static str>) {
    match kind {
        "string" => (None, Some("result")),
        "hash" => (Some("field"), Some("value")),
        "list" => (None, Some("value")),
        "set" => (Some("member"), None),
        "zset" => (Some("member"), Some("score")),
        "stream" => (Some("id"), Some("fields")),
        "ReJSON-RL" | "json" => (Some("value"), None),
        _ => (None, None),
    }
}

/// A preview value cut to the card's width.
pub fn clip_preview(value: &str) -> String {
    if value.chars().count() <= PREVIEW_VALUE_CHARS {
        return value.replace(['\n', '\r'], " ");
    }
    let mut clipped: String = value.chars().take(PREVIEW_VALUE_CHARS).collect();
    clipped = clipped.replace(['\n', '\r'], " ");
    clipped.push('…');
    clipped
}

/// What a run may have changed: the keys its write commands name, whether
/// it may have touched keys it does not name, and whether it changed the
/// server's functions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WrittenKeys {
    pub keys: Vec<String>,
    pub everything: bool,
    pub functions: bool,
}

impl WrittenKeys {
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && !self.everything && !self.functions
    }
}

/// Lines past this many are not read one by one; the run forgets every
/// key instead.
const WRITTEN_LINE_CAP: usize = 5_000;
/// A write with more arguments than this forgets every key rather than
/// walking its grammar once per argument.
const WRITTEN_ARG_CAP: usize = 64;

/// The keys a script's write commands name (see [`WrittenKeys`]).
pub fn written_keys(text: &str, vocabulary: &CommandVocabulary) -> WrittenKeys {
    let mut out = WrittenKeys::default();
    for (index, line) in text.lines().enumerate() {
        if index >= WRITTEN_LINE_CAP {
            out.everything = true;
            break;
        }
        let words = super::context::split_words(line, 0);
        let Some(first) = words.first() else {
            continue;
        };
        if first.text.starts_with('#')
            || first.text.starts_with("--")
            || first.text.starts_with('[')
            || first.text.starts_with('{')
        {
            continue;
        }
        let words = &words[on_node_prefix_len(&words)..];
        let args: Vec<String> = words.iter().map(|w| w.text.clone()).collect();
        let Some((spec, consumed)) = vocabulary.resolve(&args) else {
            continue;
        };
        if spec.name.starts_with("FUNCTION ") {
            if matches!(
                spec.name.as_str(),
                "FUNCTION LOAD" | "FUNCTION DELETE" | "FUNCTION FLUSH" | "FUNCTION RESTORE"
            ) {
                out.functions = true;
            }
            continue;
        }
        if spec.name.starts_with("SQLLY.") || spec.info_says_read_only() {
            continue;
        }
        let typed = &args[consumed..];
        if typed.len() > WRITTEN_ARG_CAP {
            out.everything = true;
            continue;
        }
        let mut named = false;
        for at in 0..typed.len() {
            if expectation(spec, &typed[..at]).wants_key()
                && !super::scripting::is_argv_slot(spec, &typed[..at])
            {
                named = true;
                if !out.keys.contains(&typed[at]) {
                    out.keys.push(typed[at].clone());
                }
            }
        }
        // A write that names no key (FLUSHDB, a script without declared
        // keys) may have changed any of them.
        if !named {
            out.everything = true;
        }
    }
    out
}

/// The function and library names in a `FUNCTION LIST` answer, one JSON
/// row per library: either the RESP2 flat `[name, value, …]` form or the
/// RESP3 object form.
pub fn parse_function_list(rows: &[String]) -> FunctionNames {
    fn field<'a>(value: &'a serde_json::Value, name: &str) -> Option<&'a serde_json::Value> {
        match value {
            serde_json::Value::Object(map) => map.get(name),
            serde_json::Value::Array(items) => items
                .chunks(2)
                .find(|pair| pair[0].as_str() == Some(name))
                .and_then(|pair| pair.get(1)),
            _ => None,
        }
    }
    let mut names = FunctionNames::default();
    for row in rows {
        let Ok(library) = serde_json::from_str::<serde_json::Value>(row) else {
            continue;
        };
        let Some(library_name) = field(&library, "library_name").and_then(|v| v.as_str()) else {
            continue;
        };
        if !names.libraries.iter().any(|l| l == library_name) {
            names.libraries.push(library_name.to_string());
        }
        let Some(serde_json::Value::Array(functions)) = field(&library, "functions") else {
            continue;
        };
        for function in functions {
            if let Some(name) = field(function, "name").and_then(|v| v.as_str()) {
                names
                    .functions
                    .push((name.to_string(), library_name.to_string()));
            }
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redis_complete::{CompletionOptions, bundled, complete};

    fn at(text: &str) -> (String, usize) {
        let cursor = text.find('|').expect("caret marker");
        (text.replacen('|', "", 1), cursor)
    }

    fn labels_at(text: &str, values: &ValueCatalog) -> Vec<String> {
        let (text, cursor) = at(text);
        complete(
            &text,
            cursor,
            bundled(),
            CompletionOptions {
                values,
                ..CompletionOptions::default()
            },
        )
        .items
        .into_iter()
        .map(|item| item.label)
        .collect()
    }

    fn slot_of(line: &str) -> Option<(Option<ContentKind>, Option<String>, Vec<&'static str>)> {
        let words: Vec<String> = line.split_whitespace().map(str::to_string).collect();
        let (spec, consumed) = bundled().resolve(&words)?;
        let typed = &words[consumed..];
        let expected = expectation(spec, typed);
        content_slot(spec, typed, &expected).map(|slot| {
            (
                slot.kind,
                slot.key.map(str::to_string),
                slot.specials.iter().map(|(v, _)| *v).collect(),
            )
        })
    }

    #[test]
    fn slots_that_name_part_of_a_key_come_from_the_command_docs() {
        let field = Some((Some(ContentKind::HashField), Some("h".into()), vec![]));
        for line in [
            "HGET h",
            "HMGET h a",
            "HDEL h",
            "HEXISTS h",
            "HINCRBY h",
            "HSTRLEN h",
            "HSET h",
        ] {
            assert_eq!(slot_of(line), field, "{line}");
        }
        assert_eq!(slot_of("HINCRBY h f"), None, "the increment is a number");
        assert_eq!(slot_of("HSETNX h"), None, "a new field only");
        assert_eq!(slot_of("HSET h f"), None, "the value slot");
        let member = |kind| Some((Some(kind), Some("s".into()), vec![]));
        for line in ["SISMEMBER s", "SMISMEMBER s a", "SREM s", "SMOVE s d"] {
            assert_eq!(slot_of(line), member(ContentKind::SetMember), "{line}");
        }
        assert_eq!(slot_of("SADD s"), None);
        for line in [
            "ZSCORE s",
            "ZMSCORE s a",
            "ZREM s",
            "ZRANK s",
            "ZREVRANK s",
            "ZINCRBY s 1",
            "GEOPOS s",
            "GEODIST s a",
        ] {
            assert_eq!(slot_of(line), member(ContentKind::ZsetMember), "{line}");
        }
        let id = |specials: Vec<&'static str>| {
            Some((Some(ContentKind::StreamId), Some("x".into()), specials))
        };
        assert_eq!(slot_of("XRANGE x"), id(vec!["-"]));
        assert_eq!(slot_of("XRANGE x -"), id(vec!["+"]));
        assert_eq!(slot_of("XREVRANGE x"), id(vec!["+"]));
        assert_eq!(slot_of("XREVRANGE x +"), id(vec!["-"]));
        assert_eq!(slot_of("XDEL x"), id(vec![]));
        assert_eq!(slot_of("XACK x g"), id(vec![]));
        assert_eq!(slot_of("XCLAIM x g c 10"), id(vec![]));
        assert_eq!(slot_of("XGROUP CREATE x g"), id(vec!["$", "0"]));
        let path = Some((Some(ContentKind::JsonPath), Some("doc".into()), vec!["$"]));
        assert_eq!(slot_of("JSON.GET doc"), path);
        assert_eq!(slot_of("JSON.SET doc"), path);
        assert_eq!(slot_of("JSON.DEL doc"), path);
        assert_eq!(slot_of("JSON.SET doc $"), None, "the value slot");
        assert_eq!(slot_of("GET k"), None);
    }

    #[test]
    fn a_slot_queues_one_bounded_lookup_and_offers_the_answer() {
        let values = ValueCatalog::default();
        assert!(labels_at("HGET user:1 |", &values).is_empty());
        let request = ValueRequest::Detail(DetailRequest::Contents {
            database: "0".into(),
            key: "user:1".into(),
            kind: ContentKind::HashField,
        });
        assert_eq!(values.take_queued(), Some(request.clone()));
        assert!(
            values.take_queued().is_none(),
            "not queued twice while it runs"
        );
        values.set_contents(
            "0",
            "user:1",
            ContentKind::HashField,
            vec!["name".into(), "email".into(), "age".into()],
        );
        values.request_finished(&request);
        assert_eq!(
            labels_at("HGET user:1 |", &values),
            ["age", "email", "name"]
        );
        assert_eq!(labels_at("HMGET user:1 name e|", &values), ["email"]);
        assert!(values.take_queued().is_none(), "a fresh answer is reused");
        // Another key has its own fields.
        assert!(labels_at("HGET user:2 |", &values).is_empty());
        // Completion details name the key.
        let (text, cursor) = at("HDEL user:1 na|");
        let out = complete(
            &text,
            cursor,
            bundled(),
            CompletionOptions {
                values: &values,
                ..CompletionOptions::default()
            },
        );
        assert_eq!(out.items[0].detail, "hash field of user:1");
        assert_eq!(out.items[0].replace_span, Some((12, 14)));
    }

    #[test]
    fn stream_slots_offer_their_special_ids_before_the_recent_ones() {
        let values = ValueCatalog::default();
        values.set_contents(
            "0",
            "events",
            ContentKind::StreamId,
            vec!["1700000000002-0".into(), "1700000000001-0".into()],
        );
        assert_eq!(
            labels_at("XRANGE events |", &values),
            ["-", "1700000000001-0", "1700000000002-0"]
        );
        assert_eq!(labels_at("XRANGE events - |", &values)[0], "+");
        assert_eq!(
            labels_at("XGROUP CREATE events g |", &values),
            ["$", "0", "1700000000001-0", "1700000000002-0"]
        );
        assert_eq!(
            labels_at("XDEL events 17|", &values),
            ["1700000000001-0", "1700000000002-0"]
        );
    }

    #[test]
    fn json_paths_follow_the_typed_style() {
        let values = ValueCatalog::default();
        let paths = json_paths(
            &["name".into(), "address".into(), "odd key".into()],
            &[None, Some(r#"["city","zip"]"#.into()), Some("null".into())],
        );
        assert_eq!(
            paths,
            [
                "$.name",
                "$.address",
                "$[\"odd key\"]",
                "$.address.city",
                "$.address.zip"
            ]
        );
        values.set_contents("0", "doc", ContentKind::JsonPath, paths);
        assert_eq!(
            labels_at("JSON.GET doc $.addr|", &values),
            ["$.address", "$.address.city", "$.address.zip"]
        );
        assert_eq!(labels_at("JSON.GET doc .na|", &values), [".name"]);
        assert_eq!(labels_at("JSON.SET doc |", &values)[0], "$");
    }

    #[test]
    fn stale_contents_are_offered_while_a_refresh_is_queued() {
        let mut store = DetailStore::default();
        let start = Instant::now();
        store.set_contents_at("0", "h", ContentKind::HashField, vec!["f".into()], start);
        let (_, fresh) = store
            .contents_at("0", "h", ContentKind::HashField, start)
            .unwrap();
        assert!(fresh);
        let later = start + CONTENTS_FRESH_FOR + Duration::from_secs(1);
        let (values, fresh) = store
            .contents_at("0", "h", ContentKind::HashField, later)
            .unwrap();
        assert!(!fresh);
        assert_eq!(&*values, &["f".to_string()]);
    }

    #[test]
    fn the_store_stays_bounded() {
        let mut store = DetailStore::default();
        let start = Instant::now();
        for i in 0..(MAX_CACHED_KEYS + 20) {
            store.set_contents_at(
                "0",
                &format!("k{i}"),
                ContentKind::SetMember,
                Vec::new(),
                start + Duration::from_millis(i as u64),
            );
        }
        assert_eq!(store.contents.len(), MAX_CACHED_KEYS);
        assert!(
            store
                .contents_at("0", "k0", ContentKind::SetMember, start)
                .is_none(),
            "the oldest went first"
        );
    }

    #[test]
    fn a_write_forgets_the_keys_it_names() {
        let values = ValueCatalog::default();
        values.set_contents("0", "user:1", ContentKind::HashField, vec!["name".into()]);
        values.set_contents("0", "user:2", ContentKind::HashField, vec!["name".into()]);
        values.set_contents("1", "user:1", ContentKind::HashField, vec!["name".into()]);
        let written = written_keys("GET user:2\nHSET user:1 age 3\n# DEL user:2", bundled());
        assert_eq!(written.keys, ["user:1"]);
        assert!(!written.everything && !written.functions);
        values.forget_written("0", &written);
        let held = |db: &str, key: &str| {
            values
                .read_details(|s| s.contents_at(db, key, ContentKind::HashField, Instant::now()))
                .flatten()
                .is_some()
        };
        assert!(!held("0", "user:1"));
        assert!(held("0", "user:2"), "a read leaves the key alone");
        assert!(held("1", "user:1"), "another database is untouched");
        let written = written_keys("FLUSHDB", bundled());
        assert!(written.everything);
        values.forget_written("0", &written);
        assert!(!held("0", "user:2"));
        assert_eq!(written_keys("MSET a 1 b 2", bundled()).keys, ["a", "b"]);
        assert_eq!(
            written_keys("EVAL \"return 1\" 1 k v", bundled()).keys,
            ["k"]
        );
        assert!(written_keys("EVAL \"return 1\" 0", bundled()).everything);
        assert!(written_keys("FUNCTION LOAD \"#!lua name=x\"", bundled()).functions);
        assert!(written_keys("SQLLY.ON masters DEL k", bundled()).keys == ["k"]);
    }

    #[test]
    fn hovering_a_key_word_names_the_key() {
        let target = |text: &str| {
            let (text, offset) = at(text);
            key_hover_target(&text, offset, bundled())
        };
        assert_eq!(target("GET us|er:1"), Some(("user:1".into(), (4, 10))));
        assert_eq!(target("HGET user:1 na|me"), None, "a field, not a key");
        assert_eq!(target("G|ET user:1"), None, "the command");
        assert_eq!(target("MGET a \"b |c\""), Some(("b c".into(), (7, 12))));
        assert_eq!(
            target("EVAL \"return 1\" 1 k|ey arg"),
            Some(("key".into(), (18, 21)))
        );
        assert_eq!(
            target("EVAL \"return 1\" 1 key a|rg"),
            None,
            "ARGV is not a key"
        );
        assert_eq!(
            target("SQLLY.ON masters DEL k|"),
            Some(("k".into(), (21, 22)))
        );
        assert_eq!(target("# GET k|"), None);
    }

    #[test]
    fn key_details_load_once_and_then_show() {
        let values = ValueCatalog::default();
        assert_eq!(values.key_detail("0", "k"), KeyDetail::Loading);
        assert_eq!(
            values.take_queued(),
            Some(ValueRequest::Detail(DetailRequest::Peek {
                database: "0".into(),
                key: "k".into()
            }))
        );
        assert_eq!(values.key_detail("0", "k"), KeyDetail::Loading);
        assert!(values.take_queued().is_none());
        values.set_key_detail(
            "0",
            "k",
            KeyDetail::Ready(Arc::new(KeyPeek {
                kind: "hash".into(),
                length: Some(2),
                preview_pending: true,
                ..KeyPeek::default()
            })),
        );
        values.set_key_preview("0", "k", vec![("f".into(), "v".into())]);
        let KeyDetail::Ready(peek) = values.key_detail("0", "k") else {
            panic!("ready");
        };
        assert_eq!(peek.preview, [("f".to_string(), "v".to_string())]);
        assert!(!peek.preview_pending);
        values.set_key_detail("0", "gone", KeyDetail::Unavailable("NOPERM".into()));
        assert_eq!(
            values.key_detail("0", "gone"),
            KeyDetail::Unavailable("NOPERM".into())
        );
    }

    #[test]
    fn previews_are_bounded_reads_by_type() {
        assert_eq!(preview_command("string", "k").unwrap(), "GETRANGE k 0 199");
        assert_eq!(
            preview_command("hash", "a b").unwrap(),
            "HSCAN \"a b\" 0 COUNT 5"
        );
        assert_eq!(
            preview_command("zset", "z").unwrap(),
            "ZRANGE z 0 4 WITHSCORES"
        );
        assert_eq!(
            preview_command("stream", "s").unwrap(),
            "XREVRANGE s + - COUNT 5"
        );
        assert!(preview_command("none", "k").is_none());
        assert_eq!(
            ContentKind::HashField.lookup_command("h"),
            "HRANDFIELD h 100"
        );
        assert_eq!(
            ContentKind::StreamId.lookup_command("s"),
            "XREVRANGE s + - COUNT 20"
        );
        assert_eq!(clip_preview("a\nb"), "a b");
        assert_eq!(
            clip_preview(&"x".repeat(100)).chars().count(),
            PREVIEW_VALUE_CHARS + 1
        );
    }

    #[test]
    fn function_lists_parse_in_both_protocols() {
        let resp2 = r#"["library_name","mylib","engine","LUA","functions",[["name","myfunc","description",null,"flags",[]],["name","other","description",null,"flags",["no-writes"]]]]"#;
        let resp3 = r#"{"library_name":"lib2","engine":"LUA","functions":[{"name":"f3","description":null,"flags":[]}]}"#;
        let names = parse_function_list(&[resp2.into(), resp3.into(), "not json".into()]);
        assert_eq!(names.libraries, ["mylib", "lib2"]);
        assert_eq!(
            names.functions,
            [
                ("myfunc".to_string(), "mylib".to_string()),
                ("other".to_string(), "mylib".to_string()),
                ("f3".to_string(), "lib2".to_string())
            ]
        );
    }
}
