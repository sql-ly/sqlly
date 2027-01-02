//! Verified sync: copy or sync tables, or a query's rows, to another database
//! and prove the result.
//!
//! [`plan`] is the file a person saves and the command line replays.
//! [`resolve`] turns it into statements for the databases as they are now and
//! lists what stands in the way. [`run`] previews and writes; [`go`] is the way in
//! for everything that writes, behind the [`guard`]. The proof is
//! [`crate::datacompare::proof`]; [`receipt`] says what it amounts to.

pub mod facts;
pub mod go;
pub mod guard;
pub mod lock;
pub mod order;
pub mod plan;
pub mod profiles;
pub mod prove;
mod pull;
pub mod receipt;
pub mod resolve;
pub mod run;
mod statements;
pub mod values;

#[cfg(test)]
mod run_tests;

use sqlly_core::DisplayMessage;

/// A message with its English text filled in from `args`.
pub(crate) fn say(key: &'static str, template: &str, args: &[(&str, &str)]) -> DisplayMessage {
    let mut text = template.to_string();
    for (name, value) in args {
        text = text.replace(&format!("{{{name}}}"), value);
    }
    args.iter()
        .fold(DisplayMessage::new(key, text), |m, (name, value)| {
            m.with_arg(*name, *value)
        })
}
