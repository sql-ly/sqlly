//! File ▸ Move From Azure Data Studio…: finds the Azure Data Studio profile,
//! lists what can come over and what cannot, and brings over what is ticked.
//!
//! Reading and sorting the profile is `sqlly_core::tool_import::ads_profile`;
//! this module compares the result with what the user already has, shows it,
//! and writes the ticked items. Nothing is written before Bring Over, and
//! nothing the user made in SQLLY (a connection, project, snippet, quick
//! action or shortcut) is ever replaced. Editor settings do change to the
//! Azure Data Studio value, so one the user has already changed in SQLLY
//! starts unticked.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use gpui::{
    AnyElement, Context, EventEmitter, FocusHandle, IntoElement, ParentElement, Render, Styled,
    Window, div, prelude::*, px,
};
use gpui_component::Disableable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::spinner::Spinner;
use sqlly_core::tool_import::SeenLogins;
use sqlly_core::tool_import::ads_profile::{
    AdsLeftBehind, AdsMigrationPlan, AdsQueryShortcut, AdsRoots, AdsSection, AdsSetting,
    AdsShortcut, AdsSnippet, AdsTarget, read_profile,
};
use sqlly_core::{DisplayMessage, ImportedConnection, ToolImportPreview};

use crate::connection::ConnectionStore;
use crate::dialog::{Dialog, DialogFrame};
use crate::editor_keybindings::EditorKeybindingMap;
use crate::keybindings::{KeyBinding, KeybindingSettings, MAX_BINDINGS_PER_COMMAND};
use crate::preferences::{
    AppearancePreferences, EditorPreferences, IndentStyle, SqlFormattingPreferences,
};
use crate::snippets::{QuickAction, QuickActionTarget, SnippetPreferences, UserSnippet};
use crate::theme::Theme;

/// What the app has to refresh after items came over.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AdsMigrationChanges {
    pub connections: bool,
    pub snippets: bool,
    pub settings: bool,
}

pub enum AdsMigrationEvent {
    Close,
    Applied(AdsMigrationChanges),
}

// ---------------------------------------------------------------------------
// Items

/// One thing that can come over.
#[derive(Debug, Clone, PartialEq)]
enum Item {
    Connection(Box<ImportedConnection>),
    Snippet(AdsSnippet),
    QueryShortcut(AdsQueryShortcut),
    Shortcut(AdsShortcut),
    /// The setting to write, and what SQLLY has now.
    Setting {
        new: AdsSetting,
        current: AdsSetting,
    },
}

impl Item {
    fn section(&self) -> AdsSection {
        match self {
            Self::Connection(_) => AdsSection::Connections,
            Self::Snippet(_) => AdsSection::Snippets,
            Self::QueryShortcut(_) | Self::Shortcut(_) => AdsSection::Shortcuts,
            Self::Setting { .. } => AdsSection::Settings,
        }
    }
}

struct Row {
    item: Item,
    checked: bool,
}

/// The command that already owns a key.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Command {
    App(String),
    Editor(String),
}

impl Command {
    fn of(target: AdsTarget) -> Self {
        match target {
            AdsTarget::App(id) => Self::App(id.to_string()),
            AdsTarget::Editor(name) => Self::Editor(name.to_string()),
        }
    }

    /// The same action seen from the app and from the editor: a shortcut for
    /// one of them runs the other.
    fn same_action(&self, other: &Self) -> bool {
        const PAIRS: [(&str, &str); 2] = [
            ("query.execute", "ExecuteQuery"),
            ("query.validate", "Validate"),
        ];
        match (self, other) {
            (Self::App(app), Self::Editor(editor)) | (Self::Editor(editor), Self::App(app)) => {
                PAIRS.contains(&(app.as_str(), editor.as_str()))
            }
            _ => self == other,
        }
    }

    fn title(&self, titles: &HashMap<String, String>) -> String {
        match self {
            // The list was built before the slot had a query.
            Self::App(id) if SnippetPreferences::slot_from_command_id(id).is_some() => {
                let slot = SnippetPreferences::slot_from_command_id(id).unwrap_or_default();
                crate::localization::format(
                    "shell.ads_migration.quick_action_row",
                    &[("slot", slot.to_string())],
                )
            }
            Self::App(id) => titles.get(id).unwrap_or(id).clone(),
            Self::Editor(name) => crate::editor_keybindings::editor_action_display_name(name),
        }
    }
}

/// Why an item stays behind. Kept as data; the words are chosen when drawn.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Reason {
    Message(DisplayMessage),
    AlreadyThere,
    SnippetTaken,
    SlotTaken(u8),
    KeysTaken(Command),
    ShortcutsFull(Command),
    FontMissing,
    /// The quick action the key runs did not come over.
    NoQuickAction,
}

impl Reason {
    fn text(&self, titles: &HashMap<String, String>) -> String {
        use crate::localization::{format, text};
        match self {
            Self::Message(message) => crate::localization::message(message),
            Self::AlreadyThere => text("shell.ads_migration.reason.already_there"),
            Self::SnippetTaken => text("shell.ads_migration.reason.snippet_taken"),
            Self::SlotTaken(slot) => format(
                "shell.ads_migration.reason.slot_taken",
                &[("slot", slot.to_string())],
            ),
            Self::KeysTaken(command) => format(
                "shell.ads_migration.reason.keys_taken",
                &[("command", command.title(titles))],
            ),
            Self::ShortcutsFull(command) => format(
                "shell.ads_migration.reason.shortcuts_full",
                &[("command", command.title(titles))],
            ),
            Self::FontMissing => text("shell.ads_migration.reason.font_missing"),
            Self::NoQuickAction => text("shell.ads_migration.reason.no_quick_action"),
        }
    }
}

struct Left {
    section: AdsSection,
    name: String,
    reason: Reason,
}

impl From<AdsLeftBehind> for Left {
    fn from(item: AdsLeftBehind) -> Self {
        Self {
            section: item.section,
            name: item.name,
            reason: Reason::Message(item.reason),
        }
    }
}

// ---------------------------------------------------------------------------
// What the user already has

struct Existing {
    connections: SeenLogins,
    snippets: SnippetPreferences,
    shortcuts: Shortcuts,
    settings: Settings,
    /// Installed font families.
    fonts: Vec<String>,
}

impl Existing {
    fn load(fonts: Vec<String>) -> Self {
        Self {
            connections: saved_logins(ConnectionStore::global()),
            snippets: SnippetPreferences::load(),
            shortcuts: Shortcuts::load(),
            settings: Settings::load(),
            fonts,
        }
    }
}

fn saved_logins(store: &ConnectionStore) -> SeenLogins {
    let mut seen = SeenLogins::default();
    for profile in store.list() {
        seen.add_saved(&profile);
    }
    seen
}

/// Both shortcut files: the app's commands and the editor's actions.
#[derive(Clone)]
struct Shortcuts {
    app: KeybindingSettings,
    editor: EditorKeybindingMap,
}

type Chord = Vec<(gpui::Modifiers, String)>;

fn chord(strokes: &str) -> Option<Chord> {
    strokes
        .split_whitespace()
        .map(|stroke| {
            crate::keybindings::parse_keystroke(stroke)
                .ok()
                .map(|stroke| (stroke.modifiers, stroke.key))
        })
        .collect()
}

impl Shortcuts {
    fn load() -> Self {
        Self {
            app: crate::keybindings::load_keybinding_settings(
                &crate::keybindings::keybindings_path(),
            ),
            editor: crate::editor_keybindings::load_editor_overrides(),
        }
    }

    /// Every key in use, with the command it runs. Keys that only work inside
    /// the PL/SQL debugger panel leave the key free everywhere else.
    fn owners(&self) -> Vec<(Chord, Command)> {
        let app = crate::keybindings::resolved_app_bindings(&self.app)
            .into_iter()
            .flat_map(|(id, bindings)| {
                bindings
                    .iter()
                    .filter(|b| b.when.as_deref() != Some(crate::plsql_debugger::keys::KEY_CONTEXT))
                    .filter_map(crate::keybindings::gpui_chord)
                    .filter_map(|strokes| chord(&strokes))
                    .map(|chord| (chord, Command::App(id.clone())))
                    .collect::<Vec<_>>()
            });
        let editor = crate::editor_keybindings::resolve_editor_overrides(&self.editor)
            .into_iter()
            .flat_map(|(name, strokes)| {
                strokes
                    .iter()
                    .filter_map(|strokes| chord(strokes))
                    .map(|chord| (chord, Command::Editor(name.clone())))
                    .collect::<Vec<_>>()
            });
        let mut owners: Vec<_> = app.chain(editor).collect();
        // The maps iterate in any order; the reason shown must not.
        owners.sort_by_key(|(_, command)| match command {
            Command::App(id) => (0, id.clone()),
            Command::Editor(name) => (1, name.clone()),
        });
        owners
    }

    /// Adds one shortcut next to the ones its command has. A key that already
    /// does something else, or that starts (or is the start of) such a chord,
    /// is left alone.
    fn add(&mut self, shortcut: &AdsShortcut) -> Result<(), Reason> {
        let unusable = || {
            Reason::Message(crate::localization::deferred_text(
                "services.ads_profile.reason.shortcut_key",
            ))
        };
        let binding =
            crate::keybindings::binding_from_ads(&shortcut.strokes).ok_or_else(unusable)?;
        let strokes = crate::keybindings::gpui_chord(&binding).ok_or_else(unusable)?;
        let wanted = chord(&strokes).ok_or_else(unusable)?;
        let command = Command::of(shortcut.target);
        let owners = self.owners();
        if owners
            .iter()
            .any(|(chord, owner)| *chord == wanted && owner.same_action(&command))
        {
            return Err(Reason::AlreadyThere);
        }
        if let Some((_, owner)) = owners
            .iter()
            .find(|(chord, _)| chord.starts_with(&wanted) || wanted.starts_with(chord))
        {
            return Err(Reason::KeysTaken(owner.clone()));
        }
        match shortcut.target {
            AdsTarget::App(id) => self.add_app(id, binding, command),
            AdsTarget::Editor(name) => {
                let overrides = self.editor.entry(name.to_string()).or_insert_with(|| {
                    crate::editor_keybindings::default_bindings()
                        .remove(name)
                        .unwrap_or_default()
                });
                overrides.push(strokes);
                Ok(())
            }
        }
    }

    fn add_app(&mut self, id: &str, binding: KeyBinding, command: Command) -> Result<(), Reason> {
        // An override replaces the defaults, so it has to carry them along.
        let mut bindings = crate::keybindings::resolved_app_bindings(&self.app)
            .remove(id)
            .unwrap_or_default();
        if bindings.len() >= MAX_BINDINGS_PER_COMMAND {
            return Err(Reason::ShortcutsFull(command));
        }
        bindings.push(binding);
        self.app.overrides.insert(id.to_string(), bindings);
        Ok(())
    }

    /// Whether the app's and the editor's changes are on disk.
    fn save(&self, before: &Self) -> ((bool, bool), Option<DisplayMessage>) {
        let app_path = crate::keybindings::keybindings_path();
        // The path the editor's own load and save use.
        let editor_path = crate::preferences::preferences_path().join("editor-keybindings.json");
        let (app, editor) = (self.app != before.app, self.editor != before.editor);
        // Look at both files before writing either.
        if app && let Some(problem) = crate::keybindings::keybinding_file_problem(&app_path) {
            return ((false, false), Some(problem));
        }
        if editor
            && let crate::fs_safe::StoreLoad::Corrupt { error } =
                crate::fs_safe::load_json_store::<serde_json::Value>(&editor_path)
        {
            return ((false, false), Some(error));
        }
        if app
            && let Err(error) = crate::keybindings::save_keybinding_settings(&self.app, &app_path)
        {
            return ((false, false), Some(save_failed(&error)));
        }
        if editor && let Err(error) = crate::editor_keybindings::save_editor_overrides(&self.editor)
        {
            return ((true, false), Some(save_failed(&error)));
        }
        ((true, true), None)
    }
}

fn save_failed(error: &std::io::Error) -> DisplayMessage {
    crate::localization::deferred(
        "shell.ads_migration.error.save_failed",
        &[("error", error.to_string())],
    )
}

/// The preference groups an Azure Data Studio setting can land in.
#[derive(Clone)]
struct Settings {
    editor: EditorPreferences,
    appearance: AppearancePreferences,
    formatting: SqlFormattingPreferences,
}

impl Settings {
    fn load() -> Self {
        Self {
            editor: EditorPreferences::load(),
            appearance: AppearancePreferences::load(),
            formatting: crate::preferences::load_sql_formatting_preferences(),
        }
    }

    fn defaults() -> Self {
        Self {
            editor: EditorPreferences::default(),
            appearance: AppearancePreferences::default(),
            formatting: SqlFormattingPreferences::default(),
        }
    }

    /// What SQLLY has now for the same setting as `like`.
    fn current(&self, like: &AdsSetting) -> AdsSetting {
        match like {
            AdsSetting::FontFamily(_) => {
                AdsSetting::FontFamily(vec![self.appearance.editor_font.clone()])
            }
            AdsSetting::FontSize(_) => AdsSetting::FontSize(self.appearance.editor_font_size),
            AdsSetting::LineNumbers(_) => AdsSetting::LineNumbers(self.editor.show_line_numbers),
            // `spaces_per_tab` is clamped to 1..=16.
            AdsSetting::TabSize(_) => AdsSetting::TabSize(self.editor.spaces_per_tab() as u8),
            AdsSetting::InsertSpaces(_) => {
                AdsSetting::InsertSpaces(self.editor.indent_style == IndentStyle::Spaces)
            }
            AdsSetting::HighlightSelection(_) => {
                AdsSetting::HighlightSelection(self.editor.highlight_occurrences)
            }
            AdsSetting::HoverCards(_) => AdsSetting::HoverCards(self.editor.show_hover_info),
            AdsSetting::ParameterHints(_) => {
                AdsSetting::ParameterHints(self.editor.show_signature_help)
            }
            AdsSetting::FormatOnSave(_) => AdsSetting::FormatOnSave(self.formatting.format_on_save),
        }
    }

    fn set(&mut self, setting: &AdsSetting) {
        match setting {
            AdsSetting::FontFamily(fonts) => {
                if let Some(font) = fonts.first() {
                    self.appearance.editor_font.clone_from(font);
                }
            }
            AdsSetting::FontSize(size) => self.appearance.editor_font_size = *size,
            AdsSetting::LineNumbers(on) => self.editor.show_line_numbers = *on,
            AdsSetting::TabSize(size) => self.editor.spaces_per_tab_raw = i32::from(*size),
            AdsSetting::InsertSpaces(on) => {
                self.editor.indent_style = if *on {
                    IndentStyle::Spaces
                } else {
                    IndentStyle::Tabs
                };
            }
            AdsSetting::HighlightSelection(on) => self.editor.highlight_occurrences = *on,
            AdsSetting::HoverCards(on) => self.editor.show_hover_info = *on,
            AdsSetting::ParameterHints(on) => self.editor.show_signature_help = *on,
            AdsSetting::FormatOnSave(on) => self.formatting.format_on_save = *on,
        }
    }
}

/// The first font of the list that is installed, under its installed name:
/// the same choice Azure Data Studio makes.
fn installed_font(setting: AdsSetting, installed: &[String]) -> Option<AdsSetting> {
    let AdsSetting::FontFamily(fonts) = setting else {
        return Some(setting);
    };
    fonts
        .iter()
        .find_map(|font| {
            installed
                .iter()
                .find(|name| name.eq_ignore_ascii_case(font))
        })
        .map(|name| AdsSetting::FontFamily(vec![name.clone()]))
}

// ---------------------------------------------------------------------------
// Comparing and writing

/// Adds one snippet or quick action, unless the user has one in its place.
fn add_snippet(prefs: &mut SnippetPreferences, snippet: &AdsSnippet) -> Result<(), Reason> {
    if let Some(own) = prefs
        .snippets
        .iter()
        .find(|own| own.prefix.to_lowercase() == snippet.prefix.to_lowercase())
    {
        return Err(if own.body == snippet.body {
            Reason::AlreadyThere
        } else {
            Reason::SnippetTaken
        });
    }
    prefs.snippets.push(UserSnippet {
        prefix: snippet.prefix.clone(),
        body: snippet.body.clone(),
        description: snippet.description.clone(),
    });
    Ok(())
}

fn add_quick_action(
    prefs: &mut SnippetPreferences,
    shortcut: &AdsQueryShortcut,
) -> Result<(), Reason> {
    if let Some(own) = prefs
        .quick_actions
        .iter()
        .find(|own| own.slot == shortcut.slot)
    {
        return Err(if own.body == shortcut.body {
            Reason::AlreadyThere
        } else {
            Reason::SlotTaken(shortcut.slot)
        });
    }
    prefs.quick_actions.push(QuickAction {
        slot: shortcut.slot,
        title: one_line(&shortcut.text, 60),
        body: shortcut.body.clone(),
        target: QuickActionTarget::RunInNewTab,
    });
    Ok(())
}

/// Whether the key for `target` has something to run.
fn quick_action_present(prefs: &SnippetPreferences, target: AdsTarget) -> bool {
    SnippetPreferences::slot_from_command_id(target.id())
        .is_none_or(|slot| prefs.quick_actions.iter().any(|action| action.slot == slot))
}

/// How the connection to a SQL Server is protected; `None` for other engines,
/// whose files say it in more ways than on and off.
pub(crate) fn encryption_text(
    engine: sqlly_core::DatabaseType,
    encrypted: bool,
    any_certificate: bool,
) -> Option<String> {
    use crate::localization::text;
    if engine != sqlly_core::DatabaseType::SqlServer {
        return None;
    }
    if !encrypted {
        return Some(text("shell.ads_migration.not_encrypted"));
    }
    let mut words = text("shell.ads_migration.encrypted");
    if any_certificate {
        words = format!(
            "{words} · {}",
            text("shell.ads_migration.trusts_certificate")
        );
    }
    Some(words)
}

fn one_line(text: &str, max: usize) -> String {
    let mut line: String = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    if line.chars().count() > max {
        line = line.chars().take(max).collect();
        line.push('…');
    }
    line
}

/// Sorts a profile against what the user already has.
fn compare(plan: AdsMigrationPlan, existing: &Existing) -> (Vec<Row>, Vec<Left>) {
    let mut rows = Vec::new();
    let mut left: Vec<Left> = Vec::new();
    let mut leave = |section, name: String, reason| {
        left.push(Left {
            section,
            name,
            reason,
        });
    };

    for connection in plan.connections {
        if existing.connections.contains(&connection) {
            leave(
                AdsSection::Connections,
                connection.name,
                Reason::AlreadyThere,
            );
        } else {
            rows.push(Row {
                item: Item::Connection(Box::new(connection)),
                checked: true,
            });
        }
    }

    // Work on a copy, one item after the other, exactly as writing does.
    let mut snippets = existing.snippets.clone();
    for snippet in plan.snippets {
        match add_snippet(&mut snippets, &snippet) {
            Ok(()) => rows.push(Row {
                item: Item::Snippet(snippet),
                checked: true,
            }),
            Err(reason) => leave(AdsSection::Snippets, snippet.prefix, reason),
        }
    }
    // A slot the user filled runs their own query, so a key made for the Azure
    // Data Studio one does not belong on it.
    let mut taken_slots = HashSet::new();
    for shortcut in plan.query_shortcuts {
        match add_quick_action(&mut snippets, &shortcut) {
            Ok(()) => rows.push(Row {
                item: Item::QueryShortcut(shortcut),
                checked: true,
            }),
            Err(reason) => {
                if matches!(reason, Reason::SlotTaken(_)) {
                    taken_slots.insert(shortcut.slot);
                }
                leave(AdsSection::Shortcuts, one_line(&shortcut.text, 60), reason);
            }
        }
    }

    let mut shortcuts = existing.shortcuts.clone();
    for shortcut in plan.shortcuts {
        let slot = SnippetPreferences::slot_from_command_id(shortcut.target.id())
            .filter(|slot| taken_slots.contains(slot));
        let result = match slot {
            Some(slot) => Err(Reason::SlotTaken(slot)),
            None => shortcuts.add(&shortcut),
        };
        match result {
            Ok(()) => rows.push(Row {
                item: Item::Shortcut(shortcut),
                checked: true,
            }),
            Err(reason) => leave(
                AdsSection::Shortcuts,
                format!("{} ({})", shortcut.keys, shortcut.command),
                reason,
            ),
        }
    }

    let defaults = Settings::defaults();
    for setting in plan.settings {
        let key = setting.key().to_string();
        let Some(new) = installed_font(setting, &existing.fonts) else {
            leave(AdsSection::Settings, key, Reason::FontMissing);
            continue;
        };
        let current = existing.settings.current(&new);
        if current == new {
            leave(AdsSection::Settings, key, Reason::AlreadyThere);
            continue;
        }
        rows.push(Row {
            checked: current == defaults.current(&new),
            item: Item::Setting { new, current },
        });
    }

    left.extend(plan.left_behind.into_iter().map(Left::from));
    (rows, left)
}

/// What happened to the ticked items.
#[derive(Default)]
struct Summary {
    connections: usize,
    snippets: usize,
    shortcuts: usize,
    settings: usize,
    /// Ticked, but overtaken by something that changed since the list was
    /// drawn, or by another item that was left out.
    left: Vec<Left>,
    errors: Vec<DisplayMessage>,
}

impl Summary {
    fn total(&self) -> usize {
        self.connections + self.snippets + self.shortcuts + self.settings
    }
}

/// Adds the connections to `store`, leaving out any it already has. Projects
/// the user already has keep their own color and settings.
fn write_connections(
    store: &ConnectionStore,
    connections: Vec<ImportedConnection>,
    summary: &mut Summary,
) {
    // Another login on a server the user has is a connection of its own.
    let saved = saved_logins(store);
    let (had, connections): (Vec<_>, Vec<_>) = connections
        .into_iter()
        .partition(|connection| saved.contains(connection));
    let preview = ToolImportPreview {
        connections,
        ..Default::default()
    };
    let (mut bundle, skipped) = sqlly_core::preview_to_bundle(&preview, &HashSet::new());
    let projects = store.projects();
    sqlly_core::tool_import::keep_existing_projects(
        &mut bundle,
        projects.iter().map(|project| project.name.as_str()),
    );
    if !bundle.profiles.is_empty() {
        summary.connections = store.import_bundle(&bundle);
    }
    summary.left.extend(
        had.into_iter()
            .map(|connection| connection.name)
            .chain(skipped.into_iter().map(|connection| connection.name))
            .map(|name| Left {
                section: AdsSection::Connections,
                name,
                reason: Reason::AlreadyThere,
            }),
    );
}

/// Writes the ticked items. Everything the user has is read again first, so a
/// change made while the dialog was open counts.
fn write_items(items: Vec<Item>) -> (Summary, AdsMigrationChanges) {
    let mut summary = Summary::default();
    let mut connections = Vec::new();
    let mut snippets = Vec::new();
    let mut query_shortcuts = Vec::new();
    let mut shortcuts = Vec::new();
    let mut settings = Vec::new();
    for item in items {
        match item {
            Item::Connection(connection) => connections.push(*connection),
            Item::Snippet(snippet) => snippets.push(snippet),
            Item::QueryShortcut(shortcut) => query_shortcuts.push(shortcut),
            Item::Shortcut(shortcut) => shortcuts.push(shortcut),
            Item::Setting { new, .. } => settings.push(new),
        }
    }

    if !connections.is_empty() {
        write_connections(ConnectionStore::global(), connections, &mut summary);
    }
    if !(snippets.is_empty() && query_shortcuts.is_empty()) {
        write_snippets(snippets, query_shortcuts, &mut summary);
    }
    // After the snippets: a key for a quick action is only kept when the
    // quick action exists.
    if !shortcuts.is_empty() {
        write_shortcuts(shortcuts, &mut summary);
    }
    if !settings.is_empty() {
        write_settings(&settings, &mut summary);
    }
    let changes = AdsMigrationChanges {
        connections: summary.connections > 0,
        snippets: summary.snippets > 0 || summary.shortcuts > 0,
        settings: summary.settings > 0,
    };
    (summary, changes)
}

/// Writes only the preference files a setting lands in, and never over one
/// that cannot be read: loading it gave defaults, not what the user has.
fn write_settings(settings: &[AdsSetting], summary: &mut Summary) {
    let directory = crate::preferences::preferences_path();
    let store = crate::preferences::PreferencesStore::new();
    let mut current = Settings::load();
    for file in [
        "editor-preferences.json",
        "appearance-preferences.json",
        "sql-formatting.json",
    ] {
        let here: Vec<&AdsSetting> = settings
            .iter()
            .filter(|setting| settings_file(setting) == file)
            .collect();
        if here.is_empty() {
            continue;
        }
        let path = directory.join(file);
        if let crate::fs_safe::StoreLoad::Corrupt { error } =
            crate::fs_safe::load_json_store::<serde_json::Value>(&path)
        {
            summary.errors.push(error);
            continue;
        }
        for setting in &here {
            current.set(setting);
        }
        // The stores save without saying whether it worked, so write once
        // where it does.
        let data = match file {
            "editor-preferences.json" => crate::config_version::to_vec_pretty(&current.editor),
            "appearance-preferences.json" => {
                crate::config_version::to_vec_pretty(&current.appearance)
            }
            _ => crate::config_version::to_vec_pretty(&current.formatting),
        };
        let written = data
            .map_err(std::io::Error::other)
            .and_then(|data| crate::fs_safe::write_atomic(&path, &data));
        if let Err(error) = written {
            summary.errors.push(save_failed(&error));
            continue;
        }
        match file {
            "editor-preferences.json" => store.set_editor(current.editor.clone()),
            "appearance-preferences.json" => store.set_appearance(current.appearance.clone()),
            _ => crate::preferences::save_sql_formatting_preferences(&current.formatting),
        }
        summary.settings += here.len();
    }
}

fn settings_file(setting: &AdsSetting) -> &'static str {
    match setting {
        AdsSetting::FontFamily(_) | AdsSetting::FontSize(_) => "appearance-preferences.json",
        AdsSetting::FormatOnSave(_) => "sql-formatting.json",
        _ => "editor-preferences.json",
    }
}

fn write_snippets(
    snippets: Vec<AdsSnippet>,
    query_shortcuts: Vec<AdsQueryShortcut>,
    summary: &mut Summary,
) {
    let mut prefs = match SnippetPreferences::load_checked() {
        Ok(prefs) => prefs,
        Err(error) => {
            summary.errors.push(error);
            return;
        }
    };
    let (mut added, mut added_actions) = (0, 0);
    for snippet in snippets {
        match add_snippet(&mut prefs, &snippet) {
            Ok(()) => added += 1,
            Err(reason) => summary.left.push(Left {
                section: AdsSection::Snippets,
                name: snippet.prefix,
                reason,
            }),
        }
    }
    for shortcut in query_shortcuts {
        match add_quick_action(&mut prefs, &shortcut) {
            Ok(()) => added_actions += 1,
            Err(reason) => summary.left.push(Left {
                section: AdsSection::Shortcuts,
                name: one_line(&shortcut.text, 60),
                reason,
            }),
        }
    }
    if added + added_actions == 0 {
        return;
    }
    match prefs.try_save() {
        Ok(()) => {
            summary.snippets = added;
            summary.shortcuts += added_actions;
        }
        Err(error) => summary.errors.push(save_failed(&error)),
    }
}

fn write_shortcuts(items: Vec<AdsShortcut>, summary: &mut Summary) {
    let prefs = SnippetPreferences::load();
    let before = Shortcuts::load();
    let mut shortcuts = before.clone();
    let (mut app, mut editor) = (0, 0);
    for shortcut in items {
        let result = if quick_action_present(&prefs, shortcut.target) {
            shortcuts.add(&shortcut)
        } else {
            Err(Reason::NoQuickAction)
        };
        match result {
            Ok(()) => match shortcut.target {
                AdsTarget::App(_) => app += 1,
                AdsTarget::Editor(_) => editor += 1,
            },
            Err(reason) => summary.left.push(Left {
                section: AdsSection::Shortcuts,
                name: format!("{} ({})", shortcut.keys, shortcut.command),
                reason,
            }),
        }
    }
    let ((app_saved, editor_saved), error) = shortcuts.save(&before);
    if app_saved {
        summary.shortcuts += app;
    }
    if editor_saved {
        summary.shortcuts += editor;
    }
    summary.errors.extend(error);
}

// ---------------------------------------------------------------------------
// Dialog

struct Found {
    dir: PathBuf,
    rows: Vec<Row>,
    left: Vec<Left>,
}

enum Phase {
    Looking,
    /// No profile in the usual places, or none in the picked folder.
    NotFound {
        picked: Option<PathBuf>,
    },
    Ready(Found),
    Done(Summary),
}

pub struct AdsMigrationDialog {
    frame: DialogFrame,
    focus_handle: FocusHandle,
    phase: Phase,
    /// The profiles in the usual places, for switching between the stable and
    /// the Insiders build.
    profiles: Vec<PathBuf>,
    /// Command names by id, for the shortcut rows.
    titles: HashMap<String, String>,
    /// Counts reads, so a slow one cannot replace a newer one.
    generation: usize,
}

impl EventEmitter<AdsMigrationEvent> for AdsMigrationDialog {}

impl AdsMigrationDialog {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut this = Self::idle(window, cx);
        this.look(None, cx);
        this
    }

    fn idle(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);
        Self {
            frame: DialogFrame::new(Theme::scaled(680.0), Theme::scaled(600.0)),
            focus_handle,
            phase: Phase::Looking,
            profiles: Vec::new(),
            titles: crate::command_palette::CommandRegistry::default_registry()
                .all()
                .iter()
                .map(|command| (command.id.clone(), command.title.clone()))
                .collect(),
            generation: 0,
        }
    }

    /// Reads the profile in `dir`, or the first one in the usual places.
    fn look(&mut self, dir: Option<PathBuf>, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        self.phase = Phase::Looking;
        cx.notify();
        let fonts = cx.text_system().all_font_names();
        let task = cx.background_spawn(async move {
            let roots = AdsRoots::from_env();
            let profiles = roots.find_profiles();
            let picked = dir.is_some();
            let Some(dir) = dir.or_else(|| profiles.first().cloned()) else {
                return (profiles, Phase::NotFound { picked: None });
            };
            let profile = read_profile(&dir, &roots);
            if profile.is_empty() {
                let picked = picked.then_some(dir);
                return (profiles, Phase::NotFound { picked });
            }
            let plan = profile.plan(cfg!(target_os = "macos"));
            let (rows, left) = compare(plan, &Existing::load(fonts));
            let found = Found {
                dir: profile.dir,
                rows,
                left,
            };
            (profiles, Phase::Ready(found))
        });
        cx.spawn(async move |this, cx| {
            let (profiles, phase) = task.await;
            this.update(cx, |this, cx| {
                if this.generation == generation {
                    this.profiles = profiles;
                    this.phase = phase;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn pick_folder(&mut self, cx: &mut Context<Self>) {
        let prompt = crate::localization::text("shell.ads_migration.pick_folder_prompt");
        let paths = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(prompt.into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = paths.await
                && let Some(path) = paths.into_iter().next()
            {
                this.update(cx, |this, cx| this.look(Some(path), cx)).ok();
            }
        })
        .detach();
    }

    fn set_checked(&mut self, rows: impl Fn(usize, &Row) -> bool, on: bool) {
        if let Phase::Ready(found) = &mut self.phase {
            for (index, row) in found.rows.iter_mut().enumerate() {
                if rows(index, row) {
                    row.checked = on;
                }
            }
        }
    }

    fn bring_over(&mut self, cx: &mut Context<Self>) {
        let Phase::Ready(found) = &self.phase else {
            return;
        };
        let items: Vec<Item> = found
            .rows
            .iter()
            .filter(|row| row.checked)
            .map(|row| row.item.clone())
            .collect();
        if items.is_empty() {
            return;
        }
        let (summary, changes) = write_items(items);
        self.phase = Phase::Done(summary);
        cx.emit(AdsMigrationEvent::Applied(changes));
        cx.notify();
    }

    fn render_found(&self, found: &Found, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut out = vec![
            note(crate::localization::format(
                "shell.ads_migration.found_in",
                &[("path", found.dir.display().to_string())],
            ))
            .into_any_element(),
        ];
        let others: Vec<&PathBuf> = self.profiles.iter().filter(|p| **p != found.dir).collect();
        for (index, other) in others.into_iter().enumerate() {
            let dir = other.clone();
            out.push(
                div()
                    .flex()
                    .child(
                        Button::new(("ads-migration-profile", index))
                            .label(crate::localization::format(
                                "shell.ads_migration.use_other_profile",
                                &[("name", product_name(other))],
                            ))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.look(Some(dir.clone()), cx);
                            })),
                    )
                    .into_any_element(),
            );
        }
        if found.rows.is_empty() {
            out.push(
                note(crate::localization::text("shell.ads_migration.nothing_new"))
                    .into_any_element(),
            );
        }
        for section in AdsSection::ALL {
            let rows: Vec<(usize, &Row)> = found
                .rows
                .iter()
                .enumerate()
                .filter(|(_, row)| row.item.section() == section)
                .collect();
            if rows.is_empty() {
                continue;
            }
            out.push(self.render_section_header(section, &rows, cx));
            if section == AdsSection::Connections {
                out.push(
                    note(crate::localization::text(
                        "shell.ads_migration.passwords_note",
                    ))
                    .into_any_element(),
                );
            }
            for (index, row) in rows {
                out.push(self.render_row(index, row, cx));
            }
        }
        if !found.left.is_empty() {
            out.push(
                heading(crate::localization::text(
                    "shell.ads_migration.left_heading",
                ))
                .into_any_element(),
            );
            out.extend(self.render_left(&found.left));
        }
        out
    }

    fn render_section_header(
        &self,
        section: AdsSection,
        rows: &[(usize, &Row)],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let ticked = rows.iter().filter(|(_, row)| row.checked).count();
        let all = ticked == rows.len();
        div()
            .pt(px(Theme::scaled(10.0)))
            .child(
                Checkbox::new(("ads-migration-section", section as usize))
                    .checked(all)
                    .label(crate::localization::format(
                        "shell.ads_migration.section_count",
                        &[
                            ("section", section_title(section)),
                            ("selected", ticked.to_string()),
                            ("total", rows.len().to_string()),
                        ],
                    ))
                    .on_click(cx.listener(move |this, on: &bool, _, cx| {
                        this.set_checked(|_, row| row.item.section() == section, *on);
                        cx.notify();
                    })),
            )
            .into_any_element()
    }

    fn render_row(&self, index: usize, row: &Row, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let (title, detail) = self.describe(&row.item);
        div()
            .pl(px(s(22.0)))
            .flex()
            .flex_col()
            .child(
                Checkbox::new(("ads-migration-row", index))
                    .checked(row.checked)
                    .label(title)
                    .on_click(cx.listener(move |this, on: &bool, _, cx| {
                        this.set_checked(|row, _| row == index, *on);
                        cx.notify();
                    })),
            )
            .child(note(detail).pl(px(s(24.0))))
            .into_any_element()
    }

    /// The two lines of a row.
    fn describe(&self, item: &Item) -> (String, String) {
        match item {
            Item::Connection(connection) => {
                let parsed = &connection.parsed;
                let mut place = match parsed.port {
                    Some(port) if port != 1433 => format!("{}:{port}", parsed.server),
                    _ => parsed.server.clone(),
                };
                if let Some(database) = &parsed.database {
                    place = format!("{place} · {database}");
                }
                if let Some(group) = &connection.group {
                    place = format!("{place} · {group}");
                }
                let sign_in = if connection.entra {
                    crate::localization::text("shell.ads_migration.sign_in_entra")
                } else if parsed.integrated_security {
                    crate::localization::text("shell.ads_migration.sign_in_windows")
                } else {
                    parsed.username.clone().unwrap_or_default()
                };
                if !sign_in.is_empty() {
                    place = format!("{place} · {sign_in}");
                }
                if let Some(encryption) = encryption_text(
                    parsed.engine,
                    connection.encrypts(),
                    parsed.trust_server_certificate == Some(true),
                ) {
                    place = format!("{place} · {encryption}");
                }
                (connection.name.clone(), place)
            }
            Item::Snippet(snippet) => (snippet.prefix.clone(), snippet.description.clone()),
            Item::QueryShortcut(shortcut) => (
                crate::localization::format(
                    "shell.ads_migration.quick_action_row",
                    &[("slot", shortcut.slot.to_string())],
                ),
                one_line(&shortcut.body, 120),
            ),
            Item::Shortcut(shortcut) => (
                shown_keys(shortcut),
                Command::of(shortcut.target).title(&self.titles),
            ),
            Item::Setting { new, current } => (
                setting_title(new),
                crate::localization::format(
                    "shell.ads_migration.setting_change",
                    &[
                        ("current", setting_value(current)),
                        ("new", setting_value(new)),
                    ],
                ),
            ),
        }
    }

    fn render_left(&self, left: &[Left]) -> Vec<AnyElement> {
        left.iter()
            .map(|item| {
                div()
                    .flex()
                    .flex_col()
                    .py(px(Theme::scaled(2.0)))
                    .child(
                        div()
                            .text_size(px(Theme::font_size()))
                            .text_color(Theme::text())
                            .child(crate::localization::format(
                                "shell.ads_migration.left_item",
                                &[
                                    ("section", section_title(item.section)),
                                    ("name", item.name.clone()),
                                ],
                            )),
                    )
                    .child(note(item.reason.text(&self.titles)))
                    .into_any_element()
            })
            .collect()
    }

    fn render_done(&self, summary: &Summary) -> Vec<AnyElement> {
        let mut out = Vec::new();
        for error in &summary.errors {
            out.push(
                div()
                    .text_size(px(Theme::font_size()))
                    .text_color(Theme::error())
                    .child(crate::localization::message(error))
                    .into_any_element(),
            );
        }
        if summary.total() == 0 {
            out.push(
                heading(crate::localization::text(
                    "shell.ads_migration.done_nothing",
                ))
                .into_any_element(),
            );
        } else {
            out.push(
                heading(crate::localization::text("shell.ads_migration.done")).into_any_element(),
            );
            for (section, count) in [
                (AdsSection::Connections, summary.connections),
                (AdsSection::Snippets, summary.snippets),
                (AdsSection::Shortcuts, summary.shortcuts),
                (AdsSection::Settings, summary.settings),
            ] {
                if count > 0 {
                    out.push(
                        div()
                            .text_size(px(Theme::font_size()))
                            .text_color(Theme::text())
                            .child(crate::localization::format(
                                "shell.ads_migration.done_count",
                                &[
                                    ("section", section_title(section)),
                                    ("count", count.to_string()),
                                ],
                            ))
                            .into_any_element(),
                    );
                }
            }
        }
        if summary.connections > 0 {
            out.push(
                note(crate::localization::text(
                    "shell.ads_migration.done_passwords",
                ))
                .into_any_element(),
            );
        }
        if summary.shortcuts > 0 {
            out.push(
                note(crate::localization::text(
                    "shell.ads_migration.done_restart",
                ))
                .into_any_element(),
            );
        }
        if !summary.left.is_empty() {
            out.push(
                heading(crate::localization::text(
                    "shell.ads_migration.done_left_heading",
                ))
                .into_any_element(),
            );
            out.extend(self.render_left(&summary.left));
        }
        out
    }
}

fn note(text: String) -> gpui::Div {
    div()
        .text_size(px(Theme::font_size_ratio(0.9)))
        .text_color(Theme::text_dim())
        .child(text)
}

fn heading(text: String) -> gpui::Div {
    div()
        .pt(px(Theme::scaled(10.0)))
        .text_size(px(Theme::font_size()))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(Theme::text())
        .child(text)
}

/// `azuredatastudio-insiders` for `…/azuredatastudio-insiders/User`.
fn product_name(dir: &Path) -> String {
    dir.parent()
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| dir.display().to_string())
}

fn section_title(section: AdsSection) -> String {
    crate::localization::text(match section {
        AdsSection::Connections => "shell.ads_migration.section.connections",
        AdsSection::Snippets => "shell.ads_migration.section.snippets",
        AdsSection::Shortcuts => "shell.ads_migration.section.shortcuts",
        AdsSection::Settings => "shell.ads_migration.section.settings",
        AdsSection::Extensions => "shell.ads_migration.section.extensions",
    })
}

fn setting_title(setting: &AdsSetting) -> String {
    crate::localization::text(match setting {
        AdsSetting::FontFamily(_) => "shell.ads_migration.setting.font",
        AdsSetting::FontSize(_) => "shell.ads_migration.setting.font_size",
        AdsSetting::LineNumbers(_) => "shell.ads_migration.setting.line_numbers",
        AdsSetting::TabSize(_) => "shell.ads_migration.setting.tab_size",
        AdsSetting::InsertSpaces(_) => "shell.ads_migration.setting.insert_spaces",
        AdsSetting::HighlightSelection(_) => "shell.ads_migration.setting.highlight_selection",
        AdsSetting::HoverCards(_) => "shell.ads_migration.setting.hover",
        AdsSetting::ParameterHints(_) => "shell.ads_migration.setting.parameter_hints",
        AdsSetting::FormatOnSave(_) => "shell.ads_migration.setting.format_on_save",
    })
}

fn setting_value(setting: &AdsSetting) -> String {
    match setting {
        AdsSetting::FontFamily(_) | AdsSetting::FontSize(_) | AdsSetting::TabSize(_) => {
            setting.value_text()
        }
        AdsSetting::LineNumbers(on)
        | AdsSetting::InsertSpaces(on)
        | AdsSetting::HighlightSelection(on)
        | AdsSetting::HoverCards(on)
        | AdsSetting::ParameterHints(on)
        | AdsSetting::FormatOnSave(on) => crate::localization::text(if *on {
            "shell.ads_migration.setting_on"
        } else {
            "shell.ads_migration.setting_off"
        }),
    }
}

/// The keys as the rest of SQLLY writes them, or as the file had them.
fn shown_keys(shortcut: &AdsShortcut) -> String {
    crate::keybindings::binding_from_ads(&shortcut.strokes)
        .map_or_else(|| shortcut.keys.clone(), |binding| binding.display_string())
}

impl Render for AdsMigrationDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body: Vec<AnyElement> = match &self.phase {
            Phase::Looking => vec![
                div()
                    .flex()
                    .items_center()
                    .gap(px(Theme::scaled(8.0)))
                    .child(Spinner::new().color(Theme::text_dim()))
                    .child(note(crate::localization::text(
                        "shell.ads_migration.looking",
                    )))
                    .into_any_element(),
            ],
            Phase::NotFound { picked } => vec![
                note(match picked {
                    Some(path) => crate::localization::format(
                        "shell.ads_migration.not_a_profile",
                        &[("path", path.display().to_string())],
                    ),
                    None => crate::localization::text("shell.ads_migration.not_found"),
                })
                .into_any_element(),
            ],
            Phase::Ready(found) => self.render_found(found, cx),
            Phase::Done(summary) => self.render_done(summary),
        };
        let selected = match &self.phase {
            Phase::Ready(found) => Some(found.rows.iter().filter(|row| row.checked).count()),
            _ => None,
        };
        let focus_handle = self.focus_handle.clone();
        let mut dialog = Dialog::new("ads-migration-dialog", |this: &mut Self| &mut this.frame)
            .title(crate::localization::text("shell.ads_migration.title"))
            .track_focus(&focus_handle)
            .easy_close(!matches!(self.phase, Phase::Ready(_)))
            .on_close(|_, _, cx| cx.emit(AdsMigrationEvent::Close))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(Theme::scaled(6.0)))
                    .children(body),
            );
        if !matches!(self.phase, Phase::Done(_)) {
            dialog = dialog.leading_button(
                Button::new("ads-migration-pick-folder")
                    .label(crate::localization::text(
                        "shell.ads_migration.pick_folder_button",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.pick_folder(cx))),
            );
        }
        if let Some(selected) = selected {
            dialog = dialog.button(
                Button::new("ads-migration-bring-over")
                    .primary()
                    .label(crate::localization::text(
                        "shell.ads_migration.bring_over_button",
                    ))
                    .disabled(selected == 0)
                    .on_click(cx.listener(|this, _, _, cx| this.bring_over(cx))),
            );
        }
        dialog.build(self, window, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::tool_import::ads_profile::{AdsStroke, shortcut_targets};

    fn stroke(key: &str) -> AdsStroke {
        AdsStroke {
            ctrl: !cfg!(target_os = "macos"),
            meta: cfg!(target_os = "macos"),
            shift: false,
            alt: false,
            key: key.to_string(),
        }
    }

    fn shortcut(target: AdsTarget, strokes: Vec<AdsStroke>) -> AdsShortcut {
        AdsShortcut {
            command: target.id().to_string(),
            keys: "keys".to_string(),
            strokes,
            target,
        }
    }

    fn no_shortcuts() -> Shortcuts {
        Shortcuts {
            app: KeybindingSettings::default(),
            editor: EditorKeybindingMap::new(),
        }
    }

    fn nothing_saved() -> Existing {
        Existing {
            connections: SeenLogins::default(),
            snippets: SnippetPreferences::default(),
            shortcuts: no_shortcuts(),
            settings: Settings::defaults(),
            fonts: vec!["Fixture Mono".to_string()],
        }
    }

    fn connection(name: &str, entra: bool, group: Option<&str>) -> ImportedConnection {
        ImportedConnection {
            name: name.to_string(),
            parsed: sqlly_core::connection_url::parse_connection_url(&format!(
                "sqlserver://{name}.example:1433?database=Orders"
            ))
            .unwrap(),
            group: group.map(str::to_string),
            environment: Default::default(),
            read_only: false,
            had_password: false,
            has_ssh_handler: false,
            ssh_tunnel: None,
            entra,
            group_color: Some("#A1634D".to_string()),
        }
    }

    #[test]
    fn a_connection_row_says_how_it_is_protected() {
        use sqlly_core::DatabaseType::{Postgres, SqlServer};
        let shown = |engine, encrypted, any| encryption_text(engine, encrypted, any);
        assert_eq!(shown(SqlServer, true, false).as_deref(), Some("encrypted"));
        assert_eq!(
            shown(SqlServer, true, true).as_deref(),
            Some("encrypted · certificate not checked")
        );
        assert_eq!(
            shown(SqlServer, false, true).as_deref(),
            Some("not encrypted")
        );
        assert_eq!(shown(Postgres, true, false), None);
    }

    #[test]
    fn every_setting_is_saved_in_the_file_that_holds_it() {
        let changed = |setting: &AdsSetting| {
            let mut now = Settings::defaults();
            now.set(setting);
            let before = Settings::defaults();
            let json = |value| serde_json::to_string(&value).unwrap();
            if json(serde_json::to_value(&now.editor).unwrap())
                != json(serde_json::to_value(&before.editor).unwrap())
            {
                "editor-preferences.json"
            } else if json(serde_json::to_value(&now.appearance).unwrap())
                != json(serde_json::to_value(&before.appearance).unwrap())
            {
                "appearance-preferences.json"
            } else {
                "sql-formatting.json"
            }
        };
        let defaults = Settings::defaults();
        let flip = |setting: AdsSetting| match defaults.current(&setting) {
            AdsSetting::LineNumbers(on) => AdsSetting::LineNumbers(!on),
            AdsSetting::InsertSpaces(on) => AdsSetting::InsertSpaces(!on),
            AdsSetting::HighlightSelection(on) => AdsSetting::HighlightSelection(!on),
            AdsSetting::HoverCards(on) => AdsSetting::HoverCards(!on),
            AdsSetting::ParameterHints(on) => AdsSetting::ParameterHints(!on),
            AdsSetting::FormatOnSave(on) => AdsSetting::FormatOnSave(!on),
            other => other,
        };
        for setting in [
            AdsSetting::FontFamily(vec!["Some Font".into()]),
            AdsSetting::FontSize(31.0),
            AdsSetting::TabSize(7),
            flip(AdsSetting::LineNumbers(true)),
            flip(AdsSetting::InsertSpaces(true)),
            flip(AdsSetting::HighlightSelection(true)),
            flip(AdsSetting::HoverCards(true)),
            flip(AdsSetting::ParameterHints(true)),
            flip(AdsSetting::FormatOnSave(true)),
        ] {
            assert_eq!(settings_file(&setting), changed(&setting), "{setting:?}");
        }
    }

    #[test]
    fn every_mapped_command_can_have_a_shortcut() {
        let app = crate::keybindings::default_bindings();
        for target in shortcut_targets() {
            match target {
                AdsTarget::App(id) => assert!(app.contains_key(id), "{id} is never registered"),
                AdsTarget::Editor(name) => assert!(
                    crate::editor_keybindings::KNOWN_ACTIONS.contains(&name),
                    "{name}"
                ),
            }
        }
    }

    #[test]
    fn a_new_key_joins_the_ones_a_command_has() {
        let mut shortcuts = no_shortcuts();
        let f9 = AdsStroke {
            ctrl: false,
            meta: false,
            ..stroke("f9")
        };
        shortcuts
            .add(&shortcut(AdsTarget::App("query.execute"), vec![f9.clone()]))
            .unwrap();
        let bindings = &shortcuts.app.overrides["query.execute"];
        let all_defaults = crate::keybindings::default_bindings();
        let defaults = &all_defaults["query.execute"];
        assert_eq!(bindings.len(), defaults.len() + 1);
        assert!(bindings.starts_with(defaults), "the usual keys still work");

        assert_eq!(
            shortcuts.add(&shortcut(AdsTarget::App("query.cancel"), vec![f9])),
            Err(Reason::KeysTaken(Command::App("query.execute".to_string())))
        );
        // Three is the limit per command.
        let f10 = AdsStroke {
            ctrl: false,
            meta: false,
            alt: true,
            ..stroke("f10")
        };
        assert!(matches!(
            shortcuts.add(&shortcut(AdsTarget::App("query.execute"), vec![f10])),
            Err(Reason::ShortcutsFull(_))
        ));
    }

    #[test]
    fn keys_in_use_and_chord_openers_are_left_alone() {
        let mut shortcuts = no_shortcuts();
        // The primary modifier with K opens SQLLY's own comment chords.
        assert!(matches!(
            shortcuts.add(&shortcut(AdsTarget::App("query.cancel"), vec![stroke("k")])),
            Err(Reason::KeysTaken(Command::Editor(_)))
        ));
        assert_eq!(
            shortcuts.add(&shortcut(
                AdsTarget::App("query.execute"),
                vec![stroke("enter")]
            )),
            Err(Reason::AlreadyThere)
        );
        assert!(shortcuts.app.overrides.is_empty());
        assert!(shortcuts.editor.is_empty());
    }

    #[test]
    fn an_editor_chord_is_added_beside_the_default() {
        let mut shortcuts = no_shortcuts();
        shortcuts
            .add(&shortcut(
                AdsTarget::Editor("AddLineComment"),
                vec![stroke("k"), stroke("9")],
            ))
            .unwrap();
        let strokes = &shortcuts.editor["AddLineComment"];
        assert_eq!(strokes.len(), 2);
        assert_eq!(
            strokes[0],
            crate::editor_keybindings::default_bindings()["AddLineComment"][0]
        );
    }

    #[test]
    fn own_snippets_and_quick_actions_are_never_replaced() {
        let mut prefs = SnippetPreferences {
            snippets: vec![UserSnippet {
                prefix: "Top".to_string(),
                body: "mine".to_string(),
                description: String::new(),
            }],
            quick_actions: vec![QuickAction {
                slot: 4,
                title: "mine".to_string(),
                body: "SELECT 1".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let before = prefs.clone();
        let snippet = |body: &str| AdsSnippet {
            prefix: "top".to_string(),
            body: body.to_string(),
            description: String::new(),
        };
        assert_eq!(
            add_snippet(&mut prefs, &snippet("theirs")),
            Err(Reason::SnippetTaken)
        );
        assert_eq!(
            add_snippet(&mut prefs, &snippet("mine")),
            Err(Reason::AlreadyThere)
        );
        let action = AdsQueryShortcut {
            slot: 4,
            text: "sp_help".to_string(),
            body: "sp_help".to_string(),
        };
        assert_eq!(
            add_quick_action(&mut prefs, &action),
            Err(Reason::SlotTaken(4))
        );
        assert_eq!(prefs, before);
        assert!(!quick_action_present(
            &prefs,
            AdsTarget::App("quickAction.slot5")
        ));
        assert!(quick_action_present(
            &prefs,
            AdsTarget::App("query.execute")
        ));
    }

    #[test]
    fn settings_changed_in_sqlly_start_unticked() {
        let mut existing = nothing_saved();
        existing.settings.appearance.editor_font_size = 20.0;
        let plan = AdsMigrationPlan {
            settings: vec![
                AdsSetting::FontFamily(vec!["Missing".into(), "fixture mono".into()]),
                AdsSetting::FontSize(15.0),
                AdsSetting::LineNumbers(false),
                AdsSetting::HoverCards(true),
            ],
            ..Default::default()
        };
        let (rows, left) = compare(plan, &existing);
        let shown: Vec<(&str, bool)> = rows
            .iter()
            .map(|row| match &row.item {
                Item::Setting { new, .. } => (new.key(), row.checked),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            shown,
            [
                ("editor.fontFamily", true),
                ("editor.fontSize", false),
                ("editor.lineNumbers", true)
            ]
        );
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].reason, Reason::AlreadyThere);

        let mut settings = existing.settings.clone();
        for row in &rows {
            if let Item::Setting { new, .. } = &row.item {
                settings.set(new);
                assert_eq!(settings.current(new), *new);
            }
        }
        assert_eq!(settings.appearance.editor_font, "Fixture Mono");
    }

    #[test]
    fn a_font_that_is_not_installed_stays_behind() {
        let plan = AdsMigrationPlan {
            settings: vec![AdsSetting::FontFamily(vec!["Nowhere Mono".into()])],
            ..Default::default()
        };
        let (rows, left) = compare(plan, &nothing_saved());
        assert!(rows.is_empty());
        assert_eq!(left[0].reason, Reason::FontMissing);
    }

    #[test]
    fn a_second_run_adds_no_connection_and_keeps_project_colors() {
        let path = std::env::temp_dir().join(format!("sqlly-ads-{}.json", uuid::Uuid::new_v4()));
        let store = ConnectionStore::from_path(&path);
        store.upsert_project(crate::connection::ProjectEntity {
            id: uuid::Uuid::new_v4(),
            name: "Client A / Prod".to_string(),
            color_hex: Some("#123456".to_string()),
            image_path: None,
            safety: Default::default(),
        });
        let connections = vec![
            connection("sql01", false, Some("Client A / Prod")),
            connection("sql02", true, Some("Client B / Prod")),
        ];
        let mut summary = Summary::default();
        write_connections(&store, connections.clone(), &mut summary);
        assert_eq!(summary.connections, 2);
        let color = |name: &str| {
            store
                .projects()
                .into_iter()
                .find(|project| project.name == name)
                .and_then(|project| project.color_hex)
        };
        assert_eq!(color("Client A / Prod").as_deref(), Some("#123456"));
        assert_eq!(color("Client B / Prod").as_deref(), Some("#A1634D"));

        let mut again = Summary::default();
        write_connections(&store, connections, &mut again);
        assert_eq!(again.connections, 0);
        assert_eq!(again.left.len(), 2);
        assert_eq!(store.list().len(), 2);
        let _ = std::fs::remove_file(&path);
    }

    #[gpui::test]
    fn the_list_fits_the_window_and_ticks_by_section(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let plan = AdsMigrationPlan {
            connections: vec![
                connection("sql01", false, None),
                connection("sql02", true, Some("Client B / Prod")),
            ],
            settings: vec![AdsSetting::LineNumbers(false)],
            ..Default::default()
        };
        let (rows, left) = compare(plan, &nothing_saved());
        let (host, cx) = cx.add_window_view(|window, cx| {
            let dialog = cx.new(|cx| {
                let mut dialog = AdsMigrationDialog::idle(window, cx);
                dialog.phase = Phase::Ready(Found {
                    dir: PathBuf::from("azuredatastudio").join("User"),
                    rows,
                    left,
                });
                dialog
            });
            crate::tool_dialog::OverlayStack {
                overlay: dialog.into(),
            }
        });
        cx.simulate_resize(gpui::size(px(1280.0), px(800.0)));
        cx.run_until_parked();
        crate::tool_dialog::assert_card_inside_window(
            cx,
            "dialog-card-ads-migration-dialog",
            800.0,
        );
        let dialog = host
            .read_with(cx, |host, _| host.overlay.clone())
            .downcast::<AdsMigrationDialog>()
            .expect("the dialog");
        dialog.update(cx, |dialog, _| {
            dialog.set_checked(
                |_, row| row.item.section() == AdsSection::Connections,
                false,
            );
            let Phase::Ready(found) = &dialog.phase else {
                panic!("still listing");
            };
            let checked: Vec<bool> = found.rows.iter().map(|row| row.checked).collect();
            assert_eq!(checked, [false, false, true]);
        });
    }
}
