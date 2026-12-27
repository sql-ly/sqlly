//! Sentences for people. Each has a key, so the app can show it in the
//! reader's language, and its English text for the CLI and for saved results.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sqlly_core::DisplayMessage;

use crate::error::SsrsError;
use crate::model::ItemKind;

/// Prefix of every key in the translation catalogs.
pub const KEY_PREFIX: &str = "report_servers.engine.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Text(DisplayMessage);

impl Text {
    pub fn message(&self) -> &DisplayMessage {
        &self.0
    }

    #[doc(hidden)]
    pub fn build(key: &'static str, english: &str, arguments: Vec<(&'static str, Text)>) -> Self {
        let mut fallback = english.to_owned();
        for (name, value) in &arguments {
            fallback = fallback.replace(&format!("{{{name}}}"), value.0.fallback());
        }
        Self(arguments.into_iter().fold(
            DisplayMessage::new(key, fallback),
            |message, (name, value)| match value.0.key() {
                Some(_) => message.with_message_arg(name, value.0),
                None => message.with_arg(name, value.0.into_fallback()),
            },
        ))
    }
}

/// `say!("plan.no_rest", "English text")`, with `{name}` placeholders filled
/// by `name = value` arguments. A test compares every use with the catalog.
#[macro_export]
#[doc(hidden)]
macro_rules! say {
    ($key:literal, $english:literal $(, $name:ident = $value:expr)* $(,)?) => {
        $crate::text::Text::build(
            concat!("report_servers.engine.", $key),
            $english,
            vec![$((stringify!($name), $crate::text::Text::from($value))),*],
        )
    };
}

impl fmt::Display for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0.fallback())
    }
}

/// Words that are not ours: names, and what a server or library said.
impl From<String> for Text {
    fn from(value: String) -> Self {
        Self(DisplayMessage::raw(value))
    }
}

impl From<&str> for Text {
    fn from(value: &str) -> Self {
        Self(DisplayMessage::raw(value))
    }
}

impl From<&String> for Text {
    fn from(value: &String) -> Self {
        value.as_str().into()
    }
}

impl From<usize> for Text {
    fn from(value: usize) -> Self {
        value.to_string().into()
    }
}

impl From<SsrsError> for Text {
    fn from(value: SsrsError) -> Self {
        value.text()
    }
}

impl From<&SsrsError> for Text {
    fn from(value: &SsrsError) -> Self {
        value.text()
    }
}

impl From<ItemKind> for Text {
    fn from(value: ItemKind) -> Self {
        value.text()
    }
}

impl Serialize for Text {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.0.fallback())
    }
}

impl<'de> Deserialize<'de> for Text {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(Self::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn english_and_arguments() {
        let inner = say!("errors.no_file", "{path} has no file", path = "/A {name}");
        let text = say!(
            "plan.source_unreadable",
            "cannot be read: {detail}",
            detail = inner
        );
        assert_eq!(text.to_string(), "cannot be read: /A {name} has no file");
        assert_eq!(
            text.message().key(),
            Some("report_servers.engine.plan.source_unreadable")
        );
        assert_eq!(text.message().nested_arguments().count(), 1);
        let json = serde_json::to_string(&text).unwrap();
        assert_eq!(json, "\"cannot be read: /A {name} has no file\"");
        let back: Text = serde_json::from_str(&json).unwrap();
        assert_eq!(back.to_string(), text.to_string());
    }
}
