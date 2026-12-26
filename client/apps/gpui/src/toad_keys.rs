//! The Toad for Oracle shortcut profile.
//!
//! Every key comes from the "Popular Shortcut Keys" tables or the "Comment
//! code" and "Format code" steps of Quest's *Guide to Using Toad for Oracle*.
//! Toad keys with no SQLly counterpart are left out rather than pointed at
//! something similar. Control is the physical Control key on macOS too, so
//! the profile feels the same on a Mac; the usual Command shortcuts of the
//! main commands stay.

use std::collections::HashMap;

use crate::editor_keybindings::EditorKeybindingMap;
use crate::keybindings::{KeyBinding, KeyStroke, Modifiers, default_bindings, function_key_scalar};

/// Control as this platform's keymap spells it: off macOS the command
/// modifier already is Control, and the two must not look like two keys.
fn ctrl() -> Modifiers {
    if cfg!(target_os = "macos") {
        Modifiers::control()
    } else {
        Modifiers::command()
    }
}

fn function(n: u32, modifiers: Modifiers) -> KeyBinding {
    KeyBinding::single(KeyStroke::new(function_key_scalar(n), modifiers))
}

/// Application commands: the bindings that replace the defaults.
pub fn app_overrides() -> HashMap<String, Vec<KeyBinding>> {
    let none = Modifiers::none;
    let shift = Modifiers::shift;
    let alt = || Modifiers {
        option: true,
        ..Modifiers::none()
    };
    let defaults = default_bindings();
    let first_default = |id: &str| defaults.get(id).and_then(|b| b.first()).cloned();
    let with_default = |id: &str, keys: Vec<KeyBinding>| {
        first_default(id)
            .into_iter()
            .chain(keys)
            .collect::<Vec<_>>()
    };
    HashMap::from([
        // F9 executes a statement, F5 executes as script.
        (
            "query.execute".to_string(),
            with_default(
                "query.execute",
                vec![function(9, none()), function(5, none())],
            ),
        ),
        (
            "query.explainEstimated".to_string(),
            vec![KeyBinding::new('e', ctrl())],
        ),
        // F8 recalls an earlier statement.
        ("query.history".to_string(), vec![function(8, none())]),
        (
            "history.previousVersion".to_string(),
            vec![KeyBinding::new(crate::keybindings::UP_KEY, alt())],
        ),
        (
            "history.nextVersion".to_string(),
            vec![KeyBinding::new(crate::keybindings::DOWN_KEY, alt())],
        ),
        // F2 full-screen editor, Shift+F2 full-screen grid.
        (
            "view.toggleResultsPane".to_string(),
            // Off macOS the default, Ctrl+J, joins lines in the editor.
            if cfg!(target_os = "macos") {
                with_default("view.toggleResultsPane", vec![function(2, none())])
            } else {
                vec![function(2, none())]
            },
        ),
        (
            "view.toggleResultsMaximized".to_string(),
            with_default("view.toggleResultsMaximized", vec![function(2, shift())]),
        ),
        (
            "plsql.toggleBreakpoint".to_string(),
            vec![function(5, shift())],
        ),
        ("plsql.stepInto".to_string(), vec![function(7, shift())]),
        ("plsql.stepOver".to_string(), vec![function(8, shift())]),
        ("plsql.stepOut".to_string(), vec![function(10, shift())]),
        ("plsql.continue".to_string(), vec![function(11, none())]),
        ("plsql.runToCursor".to_string(), vec![function(12, none())]),
        ("plsql.addWatch".to_string(), vec![function(5, ctrl())]),
        // Its default, Shift+F5, sets breakpoints here. Toad's guide gives no
        // key for stopping.
        ("plsql.stop".to_string(), Vec::new()),
    ])
}

/// Editor actions: the strokes that replace the defaults. The lower group
/// only moves SQLly's own keys out of Toad's way.
pub fn editor_overrides() -> EditorKeybindingMap {
    let primary = if cfg!(target_os = "macos") {
        "cmd-enter"
    } else {
        "ctrl-enter"
    };
    let mut map = EditorKeybindingMap::new();
    let mut set = |action: &str, strokes: &[&str]| {
        map.insert(
            action.to_string(),
            strokes.iter().map(|s| s.to_string()).collect(),
        );
    };
    let mut execute = vec![primary, "f9", "shift-f9", "f5"];
    if primary != "ctrl-enter" {
        execute.push("ctrl-enter");
    }
    set("ExecuteQuery", &execute);
    set("Validate", &["ctrl-f9"]);
    set("AddLineComment", &["ctrl-b"]);
    set("RemoveLineComment", &["ctrl-shift-b"]);
    set("FormatDocument", &["ctrl-shift-f"]);
    set("TriggerCompletions", &["ctrl-t", "ctrl-.", "ctrl-space"]);
    set("GoToDefinition", &["f4"]);
    set("GoToLine", &["ctrl-g"]);
    set("Replace", &["ctrl-r"]);
    set("MakeCode", &["ctrl-m"]);
    set("StripCode", &["ctrl-p"]);
    set("OpenContextMenu", &["f10", "menu"]);

    set("GoToNextError", &["alt-f8"]);
    set("CaptureIntelliSenseFeedback", &["ctrl-shift-f2"]);
    set("MoveLineUp", &["ctrl-shift-up"]);
    set("MoveLineDown", &["ctrl-shift-down"]);
    if cfg!(target_os = "macos") {
        set("Find", &["cmd-f", "ctrl-f"]);
        // Without its default Ctrl+E, which is Explain Plan here.
        set("End", &["end", "cmd-right"]);
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keybindings::{
        KeybindingSettings, ShortcutProfile, detect_conflicts, resolved_app_bindings,
    };
    use std::collections::BTreeMap;

    #[test]
    fn app_keys_exist_and_do_not_clash() {
        let settings = KeybindingSettings {
            profile: ShortcutProfile::Toad,
            ..Default::default()
        };
        let resolved = resolved_app_bindings(&settings);
        for (id, bindings) in app_overrides() {
            assert_eq!(resolved.get(&id), Some(&bindings), "{id} is not bindable");
        }
        let ours = app_overrides();
        for conflict in detect_conflicts(&resolved) {
            assert!(
                !conflict.command_ids.iter().any(|id| ours.contains_key(id)),
                "{conflict:?}"
            );
        }
    }

    /// A key bound inside one pane wins there over the same key bound
    /// everywhere, so a Toad key must be free in every pane. Notebooks keep
    /// their own keys: Shift+F2 goes to the previous bookmark there.
    #[test]
    fn no_pane_gives_a_toad_key_another_meaning() {
        let settings = KeybindingSettings {
            profile: ShortcutProfile::Toad,
            ..Default::default()
        };
        let specs = crate::keybindings::runtime_binding_specs(&settings);
        for (id, bindings) in app_overrides() {
            for binding in bindings {
                let chord = crate::keybindings::gpui_chord(&binding);
                let other = specs.iter().find(|(other, stroke, when)| {
                    *other != id
                        && Some(stroke) == chord.as_ref()
                        && when
                            .as_deref()
                            .is_some_and(|pane| !pane.starts_with("Notebook"))
                });
                assert!(other.is_none(), "{id}: {other:?}");
            }
        }
    }

    #[test]
    fn editor_keys_exist_and_do_not_clash() {
        let resolved = crate::editor_keybindings::with_profile_defaults(ShortcutProfile::Toad);
        let ours = editor_overrides();
        let mut owner: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for (action, strokes) in &resolved {
            for stroke in strokes {
                owner.entry(stroke).or_default().push(action);
            }
        }
        for (action, strokes) in &ours {
            assert!(
                crate::editor_keybindings::KNOWN_ACTIONS.contains(&action.as_str()),
                "{action}"
            );
            for stroke in strokes {
                assert_eq!(owner[stroke.as_str()], [action.as_str()], "{stroke}");
            }
        }
    }

    /// An editor stroke wins over an application one while the editor has
    /// focus, so a Toad application key must not also be an editor key.
    #[test]
    fn no_editor_key_hides_a_toad_app_key() {
        let editor = crate::editor_keybindings::with_profile_defaults(ShortcutProfile::Toad);
        let settings = KeybindingSettings {
            profile: ShortcutProfile::Toad,
            ..Default::default()
        };
        let ours = app_overrides();
        let mut clashes = Vec::new();
        for (id, chord, _) in crate::keybindings::runtime_binding_specs(&settings) {
            if !ours.contains_key(&id) || id == "query.execute" {
                continue;
            }
            let hidden = editor.iter().find(|(_, strokes)| {
                strokes.iter().any(|stroke| {
                    crate::keybindings::parse_keystroke(stroke).ok()
                        == crate::keybindings::parse_keystroke(&chord).ok()
                })
            });
            if let Some(hidden) = hidden {
                clashes.push(format!("{id} {chord} is hidden by {hidden:?}"));
            }
        }
        assert!(clashes.is_empty(), "{clashes:#?}");
    }
}
