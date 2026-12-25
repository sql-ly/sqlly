//! A whole Azure Data Studio user profile: where it lives on each platform,
//! and what SQLLY can take from it.
//!
//! [`read_profile`] does the file access (bounded, and a missing or damaged
//! file only costs its own part); [`AdsProfile::plan`] is pure. Nothing here
//! writes anything. Passwords are not part of a profile: Azure Data Studio
//! keeps them in the operating system's credential store, which this module
//! never opens.

use std::collections::{BTreeMap, HashSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::azure_data_studio::{
    ADS_CONNECTIONS, ADS_GROUPS, VSCODE_CONNECTIONS, VSCODE_GROUPS, strip_jsonc,
};
use super::pgadmin::str_field;
use super::{ImportedConnection, skip_reason, tool_file_text};
use crate::DisplayMessage;

/// A settings file larger than this is not read.
pub const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_CONNECTIONS: usize = 2_000;
const MAX_SNIPPETS: usize = 2_000;
const MAX_KEYBINDINGS: usize = 2_000;
const MAX_EXTENSIONS: usize = 300;
const MAX_NAME_CHARS: usize = 200;
/// How many settings without a counterpart are named before "…".
const MAX_NAMED_SETTINGS: usize = 12;

/// Folder names of the stable and Insiders builds, in lookup order.
const PRODUCT_FOLDERS: [&str; 2] = ["azuredatastudio", "azuredatastudio-insiders"];

/// The per-user folders Azure Data Studio stores things under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdsRoots {
    /// `~/Library/Application Support`, `%APPDATA%` or `~/.config`.
    pub config: Option<PathBuf>,
    pub home: Option<PathBuf>,
}

impl AdsRoots {
    pub fn from_env() -> Self {
        let var = |name: &str| {
            std::env::var_os(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        let home = if cfg!(target_os = "windows") {
            var("USERPROFILE").or_else(|| var("HOME"))
        } else {
            var("HOME")
        };
        let config = if cfg!(target_os = "macos") {
            home.as_ref()
                .map(|home| home.join("Library").join("Application Support"))
        } else if cfg!(target_os = "windows") {
            var("APPDATA").or_else(|| {
                home.as_ref()
                    .map(|home| home.join("AppData").join("Roaming"))
            })
        } else {
            var("XDG_CONFIG_HOME").or_else(|| home.as_ref().map(|home| home.join(".config")))
        };
        Self { config, home }
    }

    /// The `User` folders that exist, stable build first.
    pub fn find_profiles(&self) -> Vec<PathBuf> {
        let Some(config) = &self.config else {
            return Vec::new();
        };
        PRODUCT_FOLDERS
            .iter()
            .map(|product| config.join(product).join("User"))
            .filter(|dir| dir.is_dir())
            .collect()
    }

    /// Where the extensions of the profile at `dir` are installed: the home
    /// folder for an installed build, beside the profile for a portable one.
    fn extensions_dir(&self, dir: &Path) -> Option<PathBuf> {
        let product_dir = dir.parent()?;
        if let (Some(config), Some(home)) = (&self.config, &self.home)
            && product_dir.parent() == Some(config.as_path())
            && let Some(product) = product_dir.file_name().and_then(|name| name.to_str())
            && PRODUCT_FOLDERS.contains(&product)
        {
            return Some(home.join(format!(".{product}")).join("extensions"));
        }
        (product_dir.file_name()? == "user-data")
            .then(|| product_dir.parent().map(|data| data.join("extensions")))
            .flatten()
    }
}

/// One file of the profile, as far as it could be read.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
enum ProfileFile {
    #[default]
    Missing,
    Unreadable(String),
    TooLarge,
    Text(String),
}

fn read_file(path: &Path) -> ProfileFile {
    match std::fs::metadata(path) {
        Ok(meta) if !meta.is_file() => return ProfileFile::Missing,
        Ok(meta) if meta.len() > MAX_FILE_BYTES => return ProfileFile::TooLarge,
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return ProfileFile::Missing,
        Err(error) => return ProfileFile::Unreadable(error.to_string()),
    }
    let mut bytes = Vec::new();
    let read = std::fs::File::open(path)
        .and_then(|file| file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes));
    match read {
        Err(error) => ProfileFile::Unreadable(error.to_string()),
        Ok(_) if bytes.len() as u64 > MAX_FILE_BYTES => ProfileFile::TooLarge,
        Ok(_) => ProfileFile::Text(tool_file_text(&bytes)),
    }
}

/// The files of one `User` folder, read but not interpreted.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AdsProfile {
    pub dir: PathBuf,
    settings: ProfileFile,
    keybindings: ProfileFile,
    snippets: ProfileFile,
    extensions: Vec<String>,
}

const SETTINGS_FILE: &str = "settings.json";
const KEYBINDINGS_FILE: &str = "keybindings.json";
const SNIPPETS_FILE: &str = "snippets/sql.json";

/// Reads the profile in `dir`. The folder above `User` works too, since that
/// is the one named after the product.
pub fn read_profile(dir: &Path, roots: &AdsRoots) -> AdsProfile {
    let nested = dir.join("User");
    let dir = if !dir.join(SETTINGS_FILE).is_file() && nested.is_dir() {
        nested
    } else {
        dir.to_path_buf()
    };
    AdsProfile {
        settings: read_file(&dir.join(SETTINGS_FILE)),
        keybindings: read_file(&dir.join(KEYBINDINGS_FILE)),
        snippets: read_file(&dir.join("snippets").join("sql.json")),
        extensions: roots
            .extensions_dir(&dir)
            .map(|dir| extension_names(&dir))
            .unwrap_or_default(),
        dir,
    }
}

/// `publisher.name` of every installed extension, from its folder name
/// (`publisher.name-1.2.3`).
fn extension_names(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .take(MAX_EXTENSIONS)
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| !name.starts_with('.') && name.contains('.'))
        .map(|name| match name.rsplit_once('-') {
            Some((id, version)) if version.starts_with(|c: char| c.is_ascii_digit()) => {
                clean_name(id)
            }
            _ => clean_name(&name),
        })
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Which part of the profile an item belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AdsSection {
    Connections,
    Snippets,
    Shortcuts,
    Settings,
    Extensions,
}

impl AdsSection {
    pub const ALL: [Self; 5] = [
        Self::Connections,
        Self::Snippets,
        Self::Shortcuts,
        Self::Settings,
        Self::Extensions,
    ];

    /// Stable id for machine-readable output.
    pub fn id(self) -> &'static str {
        match self {
            Self::Connections => "connections",
            Self::Snippets => "snippets",
            Self::Shortcuts => "shortcuts",
            Self::Settings => "settings",
            Self::Extensions => "extensions",
        }
    }
}

/// Something that stays in Azure Data Studio, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdsLeftBehind {
    pub section: AdsSection,
    pub name: String,
    pub reason: DisplayMessage,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdsSnippet {
    pub prefix: String,
    pub body: String,
    pub description: String,
}

/// `sql.query.shortcutN`: a procedure or statement run on the selected text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdsQueryShortcut {
    /// 1 through 9.
    pub slot: u8,
    /// The text as written in Azure Data Studio.
    pub text: String,
    /// The same as a SQLLY quick action, with `${selection}`.
    pub body: String,
}

/// One keystroke. `ctrl` is the Control key and `meta` the Command key, as
/// Azure Data Studio wrote them on this platform.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AdsStroke {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub meta: bool,
    /// A single character, `f1`…`f20`, or a name such as `pageup`.
    pub key: String,
}

/// The SQLLY command a shortcut runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AdsTarget {
    /// An app command id, such as `query.execute`.
    App(&'static str),
    /// An editor action name, such as `ToggleLineComment`.
    Editor(&'static str),
}

impl AdsTarget {
    pub fn id(self) -> &'static str {
        match self {
            Self::App(id) | Self::Editor(id) => id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdsShortcut {
    /// Azure Data Studio's command id.
    pub command: String,
    /// The keys as written in the file.
    pub keys: String,
    /// One stroke, or two for a chord such as Ctrl+K Ctrl+C.
    pub strokes: Vec<AdsStroke>,
    pub target: AdsTarget,
}

/// An editor setting with a real SQLLY counterpart.
#[derive(Debug, Clone, PartialEq)]
pub enum AdsSetting {
    /// The font list, most wanted first.
    FontFamily(Vec<String>),
    FontSize(f32),
    LineNumbers(bool),
    TabSize(u8),
    InsertSpaces(bool),
    HighlightSelection(bool),
    HoverCards(bool),
    ParameterHints(bool),
    FormatOnSave(bool),
}

impl AdsSetting {
    pub fn key(&self) -> &'static str {
        match self {
            Self::FontFamily(_) => "editor.fontFamily",
            Self::FontSize(_) => "editor.fontSize",
            Self::LineNumbers(_) => "editor.lineNumbers",
            Self::TabSize(_) => "editor.tabSize",
            Self::InsertSpaces(_) => "editor.insertSpaces",
            Self::HighlightSelection(_) => "editor.selectionHighlight",
            Self::HoverCards(_) => "editor.hover.enabled",
            Self::ParameterHints(_) => "editor.parameterHints.enabled",
            Self::FormatOnSave(_) => "editor.formatOnSave",
        }
    }

    /// The value as plain text, for reports.
    pub fn value_text(&self) -> String {
        match self {
            Self::FontFamily(fonts) => fonts.join(", "),
            Self::FontSize(size) => size.to_string(),
            Self::TabSize(size) => size.to_string(),
            Self::LineNumbers(on)
            | Self::InsertSpaces(on)
            | Self::HighlightSelection(on)
            | Self::HoverCards(on)
            | Self::ParameterHints(on)
            | Self::FormatOnSave(on) => on.to_string(),
        }
    }
}

const SETTING_KEYS: [&str; 9] = [
    "editor.fontFamily",
    "editor.fontSize",
    "editor.lineNumbers",
    "editor.tabSize",
    "editor.insertSpaces",
    "editor.selectionHighlight",
    "editor.hover.enabled",
    "editor.parameterHints.enabled",
    "editor.formatOnSave",
];

/// Everything found in a profile, sorted into what can come over and what
/// cannot.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AdsMigrationPlan {
    pub connections: Vec<ImportedConnection>,
    pub snippets: Vec<AdsSnippet>,
    pub query_shortcuts: Vec<AdsQueryShortcut>,
    pub shortcuts: Vec<AdsShortcut>,
    pub settings: Vec<AdsSetting>,
    pub left_behind: Vec<AdsLeftBehind>,
}

impl AdsMigrationPlan {
    fn leave(&mut self, section: AdsSection, name: impl AsRef<str>, reason: DisplayMessage) {
        self.left_behind.push(AdsLeftBehind {
            section,
            name: clean_name(name.as_ref()),
            reason,
        });
    }

    /// How many items can come over.
    pub fn item_count(&self) -> usize {
        self.connections.len()
            + self.snippets.len()
            + self.query_shortcuts.len()
            + self.shortcuts.len()
            + self.settings.len()
    }
}

impl AdsProfile {
    /// Whether the folder holds none of the files a profile has.
    pub fn is_empty(&self) -> bool {
        [&self.settings, &self.keybindings, &self.snippets]
            .iter()
            .all(|file| **file == ProfileFile::Missing)
    }

    /// Sorts the profile. `mac` says how the modifier keys were written.
    pub fn plan(&self, mac: bool) -> AdsMigrationPlan {
        let mut plan = AdsMigrationPlan::default();
        let settings = parse_file(
            &self.settings,
            AdsSection::Settings,
            SETTINGS_FILE,
            Value::is_object,
            &mut plan,
        );
        let keybindings = parse_file(
            &self.keybindings,
            AdsSection::Shortcuts,
            KEYBINDINGS_FILE,
            Value::is_array,
            &mut plan,
        );
        let snippets = parse_file(
            &self.snippets,
            AdsSection::Snippets,
            SNIPPETS_FILE,
            Value::is_object,
            &mut plan,
        );
        plan_connections(&settings, &mut plan);
        plan_snippets(&snippets, &mut plan);
        plan_shortcuts(&keybindings, mac, &mut plan);
        plan_query_shortcuts(&settings, &mut plan);
        plan_settings(&settings, &mut plan);
        if !self.extensions.is_empty() {
            // Not through `leave`: the list is longer than a name.
            plan.left_behind.push(AdsLeftBehind {
                section: AdsSection::Extensions,
                name: self.extensions.join(", "),
                reason: skip_reason(
                    "services.ads_profile.reason.extensions",
                    "Azure Data Studio extensions do not run in SQLLY",
                ),
            });
        }
        plan
    }
}

/// Parses one JSONC file. Anything but a file of the expected shape is
/// reported and reads as `Null`, so the rest of the profile still works.
fn parse_file(
    file: &ProfileFile,
    section: AdsSection,
    name: &str,
    expected: fn(&Value) -> bool,
    plan: &mut AdsMigrationPlan,
) -> Value {
    let text = match file {
        ProfileFile::Missing => return Value::Null,
        ProfileFile::Unreadable(error) => {
            let reason = skip_reason(
                "services.ads_profile.reason.file_unreadable",
                format!("could not be read: {error}"),
            )
            .with_arg("error", error);
            plan.leave(section, name, reason);
            return Value::Null;
        }
        ProfileFile::TooLarge => {
            let limit = (MAX_FILE_BYTES / (1024 * 1024)).to_string();
            let reason = skip_reason(
                "services.ads_profile.reason.file_too_large",
                format!("is larger than {limit} MB, so it was not read"),
            )
            .with_arg("limit", limit);
            plan.leave(section, name, reason);
            return Value::Null;
        }
        ProfileFile::Text(text) => strip_jsonc(text.trim_start_matches('\u{feff}')),
    };
    // Azure Data Studio itself leaves an empty file behind.
    if text.trim().is_empty() {
        return Value::Null;
    }
    match serde_json::from_str::<Value>(&text) {
        Ok(value) if expected(&value) => value,
        Ok(_) => {
            let reason = skip_reason(
                "services.ads_profile.reason.file_unexpected",
                "does not have the layout Azure Data Studio writes",
            );
            plan.leave(section, name, reason);
            Value::Null
        }
        Err(error) => {
            let reason = skip_reason(
                "services.ads_profile.reason.file_invalid",
                format!("is not valid JSON: {error}"),
            )
            .with_arg("error", error.to_string());
            plan.leave(section, name, reason);
            Value::Null
        }
    }
}

fn too_many(limit: usize) -> DisplayMessage {
    skip_reason(
        "services.ads_profile.reason.too_many",
        format!("only the first {limit} were read"),
    )
    .with_arg("limit", limit.to_string())
}

fn plan_connections(settings: &Value, plan: &mut AdsMigrationPlan) {
    let preview = super::azure_data_studio::read_connections(settings);
    let mut connections = preview.connections;
    if connections.len() > MAX_CONNECTIONS {
        connections.truncate(MAX_CONNECTIONS);
        plan.leave(
            AdsSection::Connections,
            ADS_CONNECTIONS,
            too_many(MAX_CONNECTIONS),
        );
    }
    for connection in &mut connections {
        connection.name = clean_name(&connection.name);
        connection.group = connection.group.as_deref().map(clean_name);
    }
    plan.connections = connections;
    let kept: HashSet<&str> = plan
        .connections
        .iter()
        .map(|connection| connection.name.as_str())
        .collect();
    let notes: Vec<_> = preview
        .notes
        .into_iter()
        .filter(|note| kept.contains(clean_name(&note.name).as_str()))
        .collect();
    for skipped in preview.skipped.into_iter().chain(notes) {
        plan.leave(AdsSection::Connections, skipped.name, skipped.reason);
    }
}

/// Snippet `scope` languages the SQL editor can use.
const SQL_SCOPES: &[&str] = &["sql", "tsql", "mssql", "pgsql", "mysql", "plsql"];

fn string_or_lines(value: Option<&Value>) -> Vec<&str> {
    match value {
        Some(Value::String(text)) => vec![text.as_str()],
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    }
}

fn plan_snippets(root: &Value, plan: &mut AdsMigrationPlan) {
    let mut taken = HashSet::new();
    for (name, entry) in root.as_object().into_iter().flatten() {
        if plan.snippets.len() >= MAX_SNIPPETS {
            plan.leave(AdsSection::Snippets, SNIPPETS_FILE, too_many(MAX_SNIPPETS));
            return;
        }
        let body = string_or_lines(entry.get("body")).join("\n");
        let prefixes: Vec<&str> = string_or_lines(entry.get("prefix"))
            .into_iter()
            .map(str::trim)
            .filter(|prefix| !prefix.is_empty())
            .collect();
        let reason = if entry
            .get("scope")
            .and_then(Value::as_str)
            .is_some_and(|scope| {
                !scope.trim().is_empty()
                    && !scope
                        .split(',')
                        .any(|s| SQL_SCOPES.contains(&s.trim().to_ascii_lowercase().as_str()))
            }) {
            Some(skip_reason(
                "services.ads_profile.reason.snippet_language",
                "is for another language than SQL",
            ))
        } else if prefixes.is_empty() || body.trim().is_empty() {
            Some(skip_reason(
                "services.ads_profile.reason.snippet_incomplete",
                "has no trigger text or no body",
            ))
        } else if !snippet_syntax_supported(&body) {
            Some(skip_reason(
                "services.ads_profile.reason.snippet_syntax",
                "uses snippet features SQLLY does not have, such as choices or variables",
            ))
        } else {
            None
        };
        if let Some(reason) = reason {
            plan.leave(AdsSection::Snippets, name, reason);
            continue;
        }
        let description = str_field(entry, "description").unwrap_or_else(|| name.clone());
        for prefix in prefixes {
            if prefix.chars().any(char::is_whitespace) || prefix.chars().count() > MAX_NAME_CHARS {
                plan.leave(
                    AdsSection::Snippets,
                    prefix,
                    skip_reason(
                        "services.ads_profile.reason.snippet_prefix",
                        "the trigger text has spaces in it or is too long",
                    ),
                );
                continue;
            }
            if !taken.insert(prefix.to_lowercase()) {
                plan.leave(
                    AdsSection::Snippets,
                    prefix,
                    skip_reason(
                        "services.ads_profile.reason.snippet_repeated",
                        "another snippet in the file has the same trigger text",
                    ),
                );
                continue;
            }
            plan.snippets.push(AdsSnippet {
                prefix: prefix.to_string(),
                body: body.clone(),
                description: clean_name(&description),
            });
        }
    }
}

/// Whether SQLLY's snippet engine reads `body`: numbered stops and plain
/// defaults, but no choices, variables, transforms or nested stops. Mirrors
/// `parse_snippet` in the app, whose tests hold the two together.
pub fn snippet_syntax_supported(body: &str) -> bool {
    let bytes = body.as_bytes();
    let at = |i: usize| bytes.get(i).copied();
    let is_name = |b: Option<u8>| b.is_some_and(|b| b.is_ascii_alphabetic() || b == b'_');
    let escapes = |b: Option<u8>| matches!(b, Some(b'$' | b'}' | b'\\'));
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && escapes(at(i + 1)) {
            i += 2;
            continue;
        }
        if bytes[i] != b'$' {
            i += 1;
            continue;
        }
        i += 1;
        if is_name(at(i)) {
            return false;
        }
        if at(i) != Some(b'{') {
            continue;
        }
        i += 1;
        let digits = i;
        while at(i).is_some_and(|b| b.is_ascii_digit()) {
            i += 1;
        }
        if i == digits {
            return false;
        }
        let final_stop = body[digits..i].parse::<u32>().unwrap_or(0) == 0;
        match at(i) {
            Some(b'}') => i += 1,
            Some(b':') if !final_stop => {
                i += 1;
                loop {
                    match at(i) {
                        None => return false,
                        Some(b'}') => break,
                        Some(b'$') if at(i + 1) == Some(b'{') => return false,
                        Some(b'\\') if escapes(at(i + 1)) => i += 2,
                        Some(_) => i += 1,
                    }
                }
                i += 1;
            }
            _ => return false,
        }
    }
    true
}

/// Azure Data Studio and VS Code commands with a SQLLY command that does the
/// same thing and can have a shortcut.
const COMMANDS: &[(&str, AdsTarget)] = {
    use AdsTarget::{App, Editor};
    &[
        ("runQueryKeyboardAction", App("query.execute")),
        ("runCurrentQueryKeyboardAction", App("query.execute")),
        ("cancelQueryKeyboardAction", App("query.cancel")),
        (
            "estimatedExecutionPlanKeyboardAction",
            App("query.explainEstimated"),
        ),
        (
            "toggleQueryResultsKeyboardAction",
            App("view.toggleResultsPane"),
        ),
        (
            "ToggleFocusBetweenQueryEditorAndResultsAction",
            App("results.focusToggle"),
        ),
        ("explorer.query", App("file.newQuery")),
        ("workbench.action.query.shortcut1", App("quickAction.slot1")),
        ("workbench.action.query.shortcut2", App("quickAction.slot2")),
        ("workbench.action.query.shortcut3", App("quickAction.slot3")),
        ("workbench.action.query.shortcut4", App("quickAction.slot4")),
        ("workbench.action.query.shortcut5", App("quickAction.slot5")),
        ("workbench.action.query.shortcut6", App("quickAction.slot6")),
        ("workbench.action.query.shortcut7", App("quickAction.slot7")),
        ("workbench.action.query.shortcut8", App("quickAction.slot8")),
        ("workbench.action.query.shortcut9", App("quickAction.slot9")),
        (
            "workbench.action.files.newUntitledFile",
            App("file.newQuery"),
        ),
        ("workbench.action.showCommands", App("tools.commandPalette")),
        ("workbench.action.quickOpen", App("tools.quickOpen")),
        ("workbench.action.closeActiveEditor", App("file.closeTab")),
        (
            "workbench.action.reopenClosedEditor",
            App("file.reopenClosedTab"),
        ),
        ("workbench.action.nextEditor", App("window.nextEditorTab")),
        (
            "workbench.action.previousEditor",
            App("window.previousEditorTab"),
        ),
        (
            "workbench.action.toggleSidebarVisibility",
            App("view.toggleSidebar"),
        ),
        ("workbench.action.gotoLine", Editor("GoToLine")),
        ("editor.action.commentLine", Editor("ToggleLineComment")),
        ("editor.action.addCommentLine", Editor("AddLineComment")),
        (
            "editor.action.removeCommentLine",
            Editor("RemoveLineComment"),
        ),
        ("editor.action.blockComment", Editor("ToggleBlockComment")),
        ("editor.action.formatDocument", Editor("FormatDocument")),
        ("editor.action.formatSelection", Editor("FormatSql")),
        ("editor.action.triggerSuggest", Editor("TriggerCompletions")),
        ("editor.action.marker.next", Editor("GoToNextError")),
        ("editor.action.marker.nextInFiles", Editor("GoToNextError")),
        ("actions.find", Editor("Find")),
        ("editor.action.startFindReplaceAction", Editor("Replace")),
        ("editor.action.nextMatchFindAction", Editor("FindNext")),
        ("editor.action.previousMatchFindAction", Editor("FindPrev")),
        (
            "editor.action.addSelectionToNextFindMatch",
            Editor("AddCursorForNextOccurrence"),
        ),
        (
            "editor.action.selectHighlights",
            Editor("SelectAllOccurrences"),
        ),
        ("editor.action.insertCursorAbove", Editor("AddCursorAbove")),
        ("editor.action.insertCursorBelow", Editor("AddCursorBelow")),
        ("editor.action.moveLinesUpAction", Editor("MoveLineUp")),
        ("editor.action.moveLinesDownAction", Editor("MoveLineDown")),
        ("editor.action.copyLinesDownAction", Editor("DuplicateLine")),
        ("editor.action.joinLines", Editor("JoinLines")),
        ("editor.action.selectAll", Editor("SelectAll")),
        ("editor.fold", Editor("Fold")),
        ("editor.unfold", Editor("Unfold")),
        ("editor.foldAll", Editor("FoldAll")),
        ("editor.unfoldAll", Editor("UnfoldAll")),
        ("undo", Editor("Undo")),
        ("redo", Editor("Redo")),
        ("deleteWordLeft", Editor("DeleteWordBackward")),
        ("deleteWordRight", Editor("DeleteWordForward")),
        ("deleteAllLeft", Editor("DeleteToBeginningOfLine")),
        ("deleteAllRight", Editor("DeleteToEndOfLine")),
    ]
};

/// Every SQLLY command a shortcut can map to, for the app's own checks.
pub fn shortcut_targets() -> impl Iterator<Item = AdsTarget> {
    COMMANDS.iter().map(|(_, target)| *target)
}

/// Conditions that say no more than "a SQL editor is in use", which is when
/// the SQLLY command works anyway. Azure Data Studio adds these on its own
/// when a shortcut is changed in its shortcut editor. Any other condition
/// narrows the shortcut in a way SQLLY cannot check.
const HARMLESS_CONDITIONS: &[&str] = &[
    "editorTextFocus",
    "editorFocus",
    "editorIsOpen",
    "textInputFocus",
    "inputFocus",
    "queryEditorVisible",
    "!editorReadonly",
    "editorHasDocumentFormattingProvider",
    "editorHasDocumentSelectionFormattingProvider",
    "editorHasCompletionItemProvider",
    "editorLangId==sql",
    "resourceLangId==sql",
];

fn condition_is_harmless(when: &str) -> bool {
    when.split("&&").all(|part| {
        let part: String = part
            .chars()
            .filter(|c| !c.is_whitespace() && !matches!(c, '\'' | '"'))
            .collect();
        HARMLESS_CONDITIONS
            .iter()
            .any(|known| known.eq_ignore_ascii_case(&part))
    })
}

/// Reads `ctrl+k ctrl+c`. `None` for a key SQLLY cannot bind.
fn parse_strokes(keys: &str) -> Option<Vec<AdsStroke>> {
    let strokes: Vec<AdsStroke> = keys
        .to_lowercase()
        .split_whitespace()
        .take(3)
        .map(parse_stroke)
        .collect::<Option<_>>()?;
    (1..=2).contains(&strokes.len()).then_some(strokes)
}

fn parse_stroke(token: &str) -> Option<AdsStroke> {
    let mut stroke = AdsStroke {
        ctrl: false,
        shift: false,
        alt: false,
        meta: false,
        key: String::new(),
    };
    let mut rest = token;
    'modifiers: loop {
        for name in ["ctrl", "shift", "alt", "meta", "win", "cmd"] {
            if let Some(tail) = rest
                .strip_prefix(name)
                .and_then(|tail| tail.strip_prefix(['+', '-']))
                .filter(|tail| !tail.is_empty())
            {
                match name {
                    "ctrl" => stroke.ctrl = true,
                    "shift" => stroke.shift = true,
                    "alt" => stroke.alt = true,
                    _ => stroke.meta = true,
                }
                rest = tail;
                continue 'modifiers;
            }
        }
        break;
    }
    let named = matches!(
        rest,
        "enter"
            | "tab"
            | "space"
            | "backspace"
            | "delete"
            | "escape"
            | "home"
            | "end"
            | "pageup"
            | "pagedown"
            | "left"
            | "right"
            | "up"
            | "down"
    );
    let single = rest.len() == 1 && rest.bytes().all(|b| b.is_ascii_graphic());
    if !(named || single || is_function_key(rest)) {
        return None;
    }
    stroke.key = rest.to_string();
    Some(stroke)
}

fn is_function_key(key: &str) -> bool {
    key.strip_prefix('f')
        .filter(|n| !n.starts_with('0'))
        .and_then(|n| n.parse::<u8>().ok())
        .is_some_and(|n| (1..=20).contains(&n))
}

fn plan_shortcuts(root: &Value, mac: bool, plan: &mut AdsMigrationPlan) {
    let entries = root.as_array().map(Vec::as_slice).unwrap_or_default();
    if entries.len() > MAX_KEYBINDINGS {
        plan.leave(
            AdsSection::Shortcuts,
            KEYBINDINGS_FILE,
            too_many(MAX_KEYBINDINGS),
        );
    }
    for entry in entries.iter().take(MAX_KEYBINDINGS) {
        let Some(keys) = str_field(entry, "key") else {
            continue;
        };
        let command = str_field(entry, "command").unwrap_or_default();
        let strokes = parse_strokes(&keys);
        let name = if command.is_empty() {
            keys.clone()
        } else {
            format!("{keys} ({command})")
        };
        // `-command` takes a shortcut away, whether Azure Data Studio's own
        // or one from earlier in this file.
        if let Some(removed) = command.strip_prefix('-') {
            let before = plan.shortcuts.len();
            plan.shortcuts.retain(|shortcut| {
                shortcut.command != removed || Some(&shortcut.strokes) != strokes.as_ref()
            });
            if plan.shortcuts.len() == before {
                plan.leave(AdsSection::Shortcuts, name, removes_default());
            }
            continue;
        }
        if command.is_empty() {
            plan.leave(AdsSection::Shortcuts, name, removes_default());
            continue;
        }
        let Some(target) = COMMANDS
            .iter()
            .find(|(id, _)| *id == command)
            .map(|(_, target)| *target)
        else {
            plan.leave(
                AdsSection::Shortcuts,
                name,
                skip_reason(
                    "services.ads_profile.reason.shortcut_command",
                    "SQLLY has no command with a shortcut for this",
                ),
            );
            continue;
        };
        if let Some(when) = str_field(entry, "when").filter(|when| !condition_is_harmless(when)) {
            let when = clean_name(&when);
            let reason = skip_reason(
                "services.ads_profile.reason.shortcut_condition",
                format!("only applies when {when}, which SQLLY cannot check"),
            )
            .with_arg("condition", when);
            plan.leave(AdsSection::Shortcuts, name, reason);
            continue;
        }
        let Some(strokes) = strokes.filter(|strokes| mac || strokes.iter().all(|s| !s.meta)) else {
            plan.leave(
                AdsSection::Shortcuts,
                name,
                skip_reason(
                    "services.ads_profile.reason.shortcut_key",
                    "uses a key or key sequence SQLLY cannot bind",
                ),
            );
            continue;
        };
        let first = &strokes[0];
        if !(first.ctrl || first.alt || first.meta || is_function_key(&first.key)) {
            plan.leave(
                AdsSection::Shortcuts,
                name,
                skip_reason(
                    "services.ads_profile.reason.shortcut_plain_key",
                    "has no Ctrl, Alt or Command key, so it would get in the way of typing",
                ),
            );
            continue;
        }
        // The last rule for a key wins, as in Azure Data Studio.
        if let Some(index) = plan
            .shortcuts
            .iter()
            .position(|other| other.strokes == strokes)
        {
            let earlier = plan.shortcuts.remove(index);
            if earlier.target != target {
                plan.leave(
                    AdsSection::Shortcuts,
                    format!("{} ({})", earlier.keys, earlier.command),
                    skip_reason(
                        "services.ads_profile.reason.shortcut_replaced",
                        "a later shortcut in the same file uses these keys",
                    ),
                );
            }
        }
        plan.shortcuts.push(AdsShortcut {
            command,
            keys: clean_name(&keys),
            strokes,
            target,
        });
    }
}

fn removes_default() -> DisplayMessage {
    skip_reason(
        "services.ads_profile.reason.shortcut_removed",
        "only switches off an Azure Data Studio shortcut",
    )
}

/// What Azure Data Studio runs for slots 1 to 3 when the setting is absent.
const DEFAULT_QUERY_SHORTCUTS: [&str; 3] = ["sp_help", "sp_who", "sp_lock"];
/// Procedures people bind to a key to run with nothing selected.
const PROCEDURES_WITHOUT_ARGUMENT: [&str; 3] = ["sp_who", "sp_who2", "sp_lock"];
const MAX_QUERY_SHORTCUT_CHARS: usize = 10_000;

/// Slots with text of their own, plus the default ones that have a shortcut
/// coming over (which would otherwise have nothing to run).
fn plan_query_shortcuts(settings: &Value, plan: &mut AdsMigrationPlan) {
    for slot in 1..=9u8 {
        let key = format!("sql.query.shortcut{slot}");
        let command = format!("workbench.action.query.shortcut{slot}");
        let text = match settings.get(&key) {
            Some(value) => value.as_str().unwrap_or_default().trim().to_string(),
            None if plan.shortcuts.iter().any(|s| s.command == command) => DEFAULT_QUERY_SHORTCUTS
                .get(usize::from(slot) - 1)
                .copied()
                .unwrap_or_default()
                .to_string(),
            None => String::new(),
        };
        if text.is_empty() {
            continue;
        }
        if text.chars().count() > MAX_QUERY_SHORTCUT_CHARS {
            plan.leave(AdsSection::Shortcuts, key, setting_value(&text));
            continue;
        }
        plan.query_shortcuts.push(AdsQueryShortcut {
            slot,
            body: quick_action_body(&text),
            text,
        });
    }
    // A key for a slot with nothing in it would do nothing.
    let slots: Vec<String> = plan
        .query_shortcuts
        .iter()
        .map(|shortcut| format!("workbench.action.query.shortcut{}", shortcut.slot))
        .collect();
    let (kept, empty): (Vec<_>, Vec<_>) = std::mem::take(&mut plan.shortcuts)
        .into_iter()
        .partition(|shortcut| {
            !shortcut
                .command
                .starts_with("workbench.action.query.shortcut")
                || slots.contains(&shortcut.command)
        });
    plan.shortcuts = kept;
    for shortcut in empty {
        plan.leave(
            AdsSection::Shortcuts,
            format!("{} ({})", shortcut.keys, shortcut.command),
            skip_reason(
                "services.ads_profile.reason.shortcut_empty_slot",
                "no query is set for this key",
            ),
        );
    }
}

/// Azure Data Studio appends the selected text, or puts it where `{arg}` is.
/// A bare procedure name gets the selection as a quoted string, which is what
/// Azure Data Studio does for the usual `sp_help` family.
fn quick_action_body(text: &str) -> String {
    if text.contains("{arg}") {
        return text.replace("{arg}", "${selection}");
    }
    let is_procedure = text
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | '[' | ']'));
    if !is_procedure {
        return format!("{text} ${{selection}}");
    }
    if PROCEDURES_WITHOUT_ARGUMENT
        .iter()
        .any(|name| name.eq_ignore_ascii_case(text))
    {
        return text.to_string();
    }
    format!("{text} '${{selection}}'")
}

fn setting_value(value: &str) -> DisplayMessage {
    let value = clean_name(value);
    skip_reason(
        "services.ads_profile.reason.setting_value",
        format!("has a value SQLLY does not support: {value}"),
    )
    .with_arg("value", value)
}

fn plan_settings(settings: &Value, plan: &mut AdsMigrationPlan) {
    let Some(root) = settings.as_object() else {
        return;
    };
    // Settings under `[sql]` win in a SQL editor.
    let for_sql = root.get("[sql]");
    for key in SETTING_KEYS {
        let Some(value) = for_sql
            .and_then(|sql| sql.get(key))
            .or_else(|| root.get(key))
        else {
            continue;
        };
        match read_setting(key, value) {
            Some(setting) => plan.settings.push(setting),
            None => {
                let shown = value
                    .as_str()
                    .map_or_else(|| value.to_string(), str::to_string);
                plan.leave(AdsSection::Settings, key, setting_value(&shown));
            }
        }
    }
    let other: Vec<String> = root
        .keys()
        .filter(|key| {
            !SETTING_KEYS.contains(&key.as_str())
                && ![
                    "[sql]",
                    ADS_CONNECTIONS,
                    ADS_GROUPS,
                    VSCODE_CONNECTIONS,
                    VSCODE_GROUPS,
                ]
                .contains(&key.as_str())
                && !key.starts_with("sql.query.shortcut")
        })
        .map(|key| clean_name(key))
        .collect();
    if !other.is_empty() {
        let mut name = other
            .iter()
            .take(MAX_NAMED_SETTINGS)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        if other.len() > MAX_NAMED_SETTINGS {
            name.push_str(", …");
        }
        plan.left_behind.push(AdsLeftBehind {
            section: AdsSection::Settings,
            name,
            reason: skip_reason(
                "services.ads_profile.reason.settings_other",
                "SQLLY has no matching setting",
            ),
        });
    }
}

fn read_setting(key: &str, value: &Value) -> Option<AdsSetting> {
    Some(match key {
        "editor.fontFamily" => {
            let fonts: Vec<String> = value
                .as_str()?
                .split(',')
                .map(|font| clean_name(font.trim().trim_matches(['\'', '"'])))
                .filter(|font| !font.is_empty())
                .take(20)
                .collect();
            if fonts.is_empty() {
                return None;
            }
            AdsSetting::FontFamily(fonts)
        }
        "editor.fontSize" => {
            let size = value.as_f64()?;
            // The range SQLLY's own font size control allows.
            if !(8.0..=32.0).contains(&size) {
                return None;
            }
            AdsSetting::FontSize(size as f32)
        }
        "editor.lineNumbers" => AdsSetting::LineNumbers(match value {
            Value::Bool(on) => *on,
            Value::String(mode) if mode == "on" => true,
            Value::String(mode) if mode == "off" => false,
            _ => return None,
        }),
        "editor.tabSize" => {
            let size = value.as_u64()?;
            if !(1..=16).contains(&size) {
                return None;
            }
            AdsSetting::TabSize(size as u8)
        }
        "editor.insertSpaces" => AdsSetting::InsertSpaces(value.as_bool()?),
        "editor.selectionHighlight" => AdsSetting::HighlightSelection(value.as_bool()?),
        "editor.hover.enabled" => AdsSetting::HoverCards(value.as_bool()?),
        "editor.parameterHints.enabled" => AdsSetting::ParameterHints(value.as_bool()?),
        "editor.formatOnSave" => AdsSetting::FormatOnSave(value.as_bool()?),
        _ => return None,
    })
}

/// One line, no control characters, bounded: names come from a file anyone
/// could have edited, and end up in dialogs and terminals.
fn clean_name(raw: &str) -> String {
    let mut name: String = raw
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| !c.is_control() && !is_direction_override(*c))
        .take(MAX_NAME_CHARS + 1)
        .collect();
    if name.chars().count() > MAX_NAME_CHARS {
        name.pop();
        name.push('…');
    }
    name.trim().to_string()
}

fn is_direction_override(c: char) -> bool {
    matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// How many of each kind can come over, by section.
pub fn section_counts(plan: &AdsMigrationPlan) -> BTreeMap<&'static str, usize> {
    BTreeMap::from([
        (AdsSection::Connections.id(), plan.connections.len()),
        (AdsSection::Snippets.id(), plan.snippets.len()),
        (
            AdsSection::Shortcuts.id(),
            plan.shortcuts.len() + plan.query_shortcuts.len(),
        ),
        (AdsSection::Settings.id(), plan.settings.len()),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(settings: &str, keybindings: &str, snippets: &str) -> AdsProfile {
        let file = |text: &str| {
            if text.is_empty() {
                ProfileFile::Missing
            } else {
                ProfileFile::Text(text.to_string())
            }
        };
        AdsProfile {
            settings: file(settings),
            keybindings: file(keybindings),
            snippets: file(snippets),
            ..Default::default()
        }
    }

    fn left<'a>(plan: &'a AdsMigrationPlan, name: &str) -> &'a str {
        plan.left_behind
            .iter()
            .find(|item| item.name.contains(name))
            .unwrap_or_else(|| panic!("{name} not in {:?}", plan.left_behind))
            .reason
            .fallback()
    }

    #[test]
    fn strokes_read_modifiers_chords_and_named_keys() {
        let strokes = parse_strokes("Ctrl+K cmd+shift+/").unwrap();
        assert_eq!(strokes.len(), 2);
        assert!(strokes[0].ctrl && strokes[0].key == "k");
        assert!(strokes[1].meta && strokes[1].shift && strokes[1].key == "/");
        assert_eq!(parse_strokes("ctrl+-").unwrap()[0].key, "-");
        assert_eq!(parse_strokes("f12").unwrap()[0].key, "f12");
        for bad in [
            "",
            "ctrl+",
            "f0",
            "f99",
            "ctrl+numpad1",
            "[KeyA]",
            "ctrl+é",
            "ctrl+a ctrl+b ctrl+c",
        ] {
            assert_eq!(parse_strokes(bad), None, "{bad}");
        }
    }

    #[test]
    fn only_editor_conditions_are_harmless() {
        assert!(condition_is_harmless("editorTextFocus && !editorReadonly"));
        assert!(condition_is_harmless("editorLangId == 'sql'"));
        for when in [
            "editorHasSelection",
            "editorTextFocus || terminalFocus",
            "editorTextFocus && !queryEditorVisible",
            "",
        ] {
            assert!(!condition_is_harmless(when), "{when}");
        }
    }

    #[test]
    fn later_shortcuts_win_and_removals_apply() {
        let plan = profile(
            "",
            r#"[
            {"key":"ctrl+e","command":"runQueryKeyboardAction"},
            {"key":"ctrl+e","command":"cancelQueryKeyboardAction"},
            {"key":"ctrl+j","command":"undo"},
            {"key":"ctrl+j","command":"-undo"},
            {"key":"f5","command":"-runQueryKeyboardAction"}]"#,
            "",
        )
        .plan(false);
        assert_eq!(plan.shortcuts.len(), 1);
        assert_eq!(plan.shortcuts[0].target, AdsTarget::App("query.cancel"));
        assert!(left(&plan, "ctrl+e").contains("later shortcut"));
        assert!(left(&plan, "f5").contains("switches off"));
    }

    #[test]
    fn a_windows_key_is_only_a_modifier_on_the_mac() {
        let profile = profile(
            "",
            r#"[{"key":"cmd+e","command":"runQueryKeyboardAction"}]"#,
            "",
        );
        assert_eq!(profile.plan(true).shortcuts.len(), 1);
        assert!(profile.plan(false).shortcuts.is_empty());
    }

    #[test]
    fn query_shortcuts_pass_the_selection_on() {
        assert_eq!(quick_action_body("sp_help"), "sp_help '${selection}'");
        assert_eq!(quick_action_body("sp_who2"), "sp_who2");
        assert_eq!(
            quick_action_body("SELECT TOP 10 * FROM"),
            "SELECT TOP 10 * FROM ${selection}"
        );
        assert_eq!(
            quick_action_body("SELECT COUNT(*) FROM {arg}"),
            "SELECT COUNT(*) FROM ${selection}"
        );
    }

    #[test]
    fn a_key_for_an_empty_query_slot_stays_behind() {
        let plan = profile(
            r#"{"sql.query.shortcut4":"sp_helptext","sql.query.shortcut5":" "}"#,
            r#"[
            {"key":"ctrl+4","command":"workbench.action.query.shortcut4"},
            {"key":"ctrl+5","command":"workbench.action.query.shortcut5"},
            {"key":"ctrl+1","command":"workbench.action.query.shortcut1"}]"#,
            "",
        )
        .plan(false);
        let slots: Vec<u8> = plan.query_shortcuts.iter().map(|s| s.slot).collect();
        assert_eq!(
            slots,
            [1, 4],
            "slot 1 falls back to Azure Data Studio's sp_help"
        );
        assert_eq!(plan.shortcuts.len(), 2);
        assert!(left(&plan, "ctrl+5").contains("no query"));
    }

    #[test]
    fn unsupported_snippet_syntax_is_found() {
        for good in ["SELECT 1", "$1 $0", "${1:x} \\$name", "cost > $ 5", "${2}"] {
            assert!(snippet_syntax_supported(good), "{good}");
        }
        for bad in [
            "$TM_FILENAME",
            "${1|a,b|}",
            "${1:${2:x}}",
            "${1:open",
            "${0:x}",
            "${1/a/b/}",
            "${",
        ] {
            assert!(!snippet_syntax_supported(bad), "{bad}");
        }
    }

    #[test]
    fn a_broken_file_only_costs_its_own_part() {
        let plan = profile(
            "{ not json",
            "{}",
            r#"{"Top":{"prefix":"top","body":["SELECT TOP 10 *","FROM ${1:t}"]}}"#,
        )
        .plan(false);
        assert_eq!(plan.snippets.len(), 1);
        assert_eq!(plan.snippets[0].body, "SELECT TOP 10 *\nFROM ${1:t}");
        assert!(left(&plan, "settings.json").contains("not valid JSON"));
        assert!(left(&plan, "keybindings.json").contains("layout"));
    }

    #[test]
    fn hostile_names_are_cleaned_and_bounded() {
        assert_eq!(clean_name("a\u{1b}[31m\nb\u{202e}c"), "a[31m bc");
        assert_eq!(clean_name(&"x".repeat(5_000)).chars().count(), 201);
    }

    #[test]
    fn sql_settings_win_and_odd_values_are_reported() {
        let plan = profile(
            r#"{"editor.tabSize":4,"[sql]":{"editor.tabSize":2},"editor.fontSize":900,
               "editor.lineNumbers":"relative","workbench.colorTheme":"x"}"#,
            "",
            "",
        )
        .plan(false);
        assert_eq!(plan.settings, [AdsSetting::TabSize(2)]);
        assert!(left(&plan, "editor.fontSize").contains("900"));
        assert!(left(&plan, "editor.lineNumbers").contains("relative"));
        assert!(left(&plan, "workbench.colorTheme").contains("no matching"));
    }
}
