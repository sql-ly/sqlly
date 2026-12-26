//! The debugger's commands and their default keys.

use std::collections::HashMap;

use crate::keybindings::{KeyBinding, KeyStroke, Modifiers, function_key_scalar, load_binding};
use gpui::{App, KeyBinding as GpuiKeyBinding, actions};

/// Key context of the panel. The default keys work only there, because the
/// editor uses F5 and F9 for running queries.
pub const KEY_CONTEXT: &str = "PlsqlDebugger";

actions!(
    plsql_debugger,
    [
        ToggleBreakpoint,
        Continue,
        StepOver,
        StepInto,
        StepOut,
        RunToCursor,
        AddWatch,
        StopDebugging,
    ]
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DebugCommand {
    ToggleBreakpoint,
    Continue,
    StepOver,
    StepInto,
    StepOut,
    RunToCursor,
    AddWatch,
    Stop,
}

pub const COMMANDS: [(&str, DebugCommand); 8] = [
    ("plsql.toggleBreakpoint", DebugCommand::ToggleBreakpoint),
    ("plsql.continue", DebugCommand::Continue),
    ("plsql.stepOver", DebugCommand::StepOver),
    ("plsql.stepInto", DebugCommand::StepInto),
    ("plsql.stepOut", DebugCommand::StepOut),
    ("plsql.runToCursor", DebugCommand::RunToCursor),
    ("plsql.addWatch", DebugCommand::AddWatch),
    ("plsql.stop", DebugCommand::Stop),
];

pub fn command(id: &str) -> Option<DebugCommand> {
    COMMANDS
        .iter()
        .find(|(known, _)| *known == id)
        .map(|(_, command)| *command)
}

pub fn is_command(id: &str) -> bool {
    command(id).is_some()
}

/// The keys Visual Studio and VS Code share.
pub fn insert_defaults(map: &mut HashMap<String, Vec<KeyBinding>>) {
    let shift = Modifiers::shift;
    for (id, _) in COMMANDS {
        let key = match id {
            "plsql.toggleBreakpoint" => Some((9, Modifiers::none())),
            "plsql.continue" => Some((5, Modifiers::none())),
            "plsql.stepOver" => Some((10, Modifiers::none())),
            "plsql.stepInto" => Some((11, Modifiers::none())),
            "plsql.stepOut" => Some((11, shift())),
            "plsql.stop" => Some((5, shift())),
            _ => None,
        };
        let bindings = key
            .map(|(n, modifiers)| KeyBinding {
                strokes: vec![KeyStroke::new(function_key_scalar(n), modifiers)],
                when: Some(KEY_CONTEXT.to_string()),
            })
            .into_iter()
            .collect();
        map.insert(id.to_string(), bindings);
    }
}

pub fn load(id: &str, stroke: &str, context: Option<&str>, cx: &App) -> Option<GpuiKeyBinding> {
    match command(id)? {
        DebugCommand::ToggleBreakpoint => load_binding(stroke, ToggleBreakpoint, context, cx),
        DebugCommand::Continue => load_binding(stroke, Continue, context, cx),
        DebugCommand::StepOver => load_binding(stroke, StepOver, context, cx),
        DebugCommand::StepInto => load_binding(stroke, StepInto, context, cx),
        DebugCommand::StepOut => load_binding(stroke, StepOut, context, cx),
        DebugCommand::RunToCursor => load_binding(stroke, RunToCursor, context, cx),
        DebugCommand::AddWatch => load_binding(stroke, AddWatch, context, cx),
        DebugCommand::Stop => load_binding(stroke, StopDebugging, context, cx),
    }
}
