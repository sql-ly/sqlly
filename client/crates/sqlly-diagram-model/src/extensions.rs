//! Bounded, namespaced extension fields.
//!
//! Diagrams routinely pick up vendor- or tool-specific data the model does
//! not know about. Instead of dropping it (silent data loss) or carrying
//! opaque blobs, [`ExtensionBag`] stores it as JSON values under a namespace
//! (`"com.example"`, `"io.sqlly.web"`, …) with a key inside each namespace.
//! Unknown namespaces are preserved verbatim through round trips — the one
//! deliberate limit is size, enforced eagerly so a single document can never
//! balloon the protocol or the storage layer.
//!
//! Entries are stored in `BTreeMap`s, so canonical serialization orders them
//! by namespace, then key, deterministically.

use std::collections::BTreeMap;

use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Deserializer, Serialize, Serializer};

/// Recursively normalizes a `serde_json::Value` so every JSON object's keys
/// are inserted in ascending lexicographic order. This keeps values
/// byte-identical even when `serde_json/preserve_order` is enabled via Cargo
/// feature unification.
pub(crate) fn canonicalize_json_value(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let sorted: BTreeMap<String, serde_json::Value> = map
                .into_iter()
                .map(|(k, v)| (k, canonicalize_json_value(v)))
                .collect();
            let mut normalized = serde_json::Map::with_capacity(sorted.len());
            for (k, v) in sorted {
                normalized.insert(k, v);
            }
            serde_json::Value::Object(normalized)
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(canonicalize_json_value).collect())
        }
        other => other,
    }
}

/// Wrapper that serializes any `serde_json::Value` with object keys sorted
/// lexicographically at every nesting depth, independent of `serde_json`'s
/// `preserve_order` feature.
pub(crate) struct CanonicalJsonValue<'a>(pub(crate) &'a serde_json::Value);

impl Serialize for CanonicalJsonValue<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            serde_json::Value::Object(map) => {
                if map.keys().is_sorted() {
                    let mut ser_map = serializer.serialize_map(Some(map.len()))?;
                    for (k, v) in map {
                        ser_map.serialize_entry(k, &CanonicalJsonValue(v))?;
                    }
                    ser_map.end()
                } else {
                    let mut entries: Vec<(&String, &serde_json::Value)> = map.iter().collect();
                    entries.sort_unstable_by_key(|(a, _)| *a);
                    let mut ser_map = serializer.serialize_map(Some(entries.len()))?;
                    for (k, v) in entries {
                        ser_map.serialize_entry(k, &CanonicalJsonValue(v))?;
                    }
                    ser_map.end()
                }
            }
            serde_json::Value::Array(items) => {
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(&CanonicalJsonValue(item))?;
                }
                seq.end()
            }
            other => other.serialize(serializer),
        }
    }
}

/// Maximum serialized size of a single extension value.
pub const MAX_VALUE_BYTES: usize = 16 * 1024;
/// Maximum number of key/value entries in one namespace.
pub const MAX_ENTRIES_PER_NAMESPACE: usize = 256;
/// Maximum number of namespaces in one bag.
pub const MAX_NAMESPACES: usize = 64;
/// Maximum combined serialized size of every entry in the bag.
pub const MAX_TOTAL_BYTES: usize = 1024 * 1024;
/// Maximum length of a namespace string.
pub const MAX_NAMESPACE_LEN: usize = 100;
/// Maximum length of an extension key.
pub const MAX_KEY_LEN: usize = 128;

/// Reasons an extension entry (or a deserialized bag) was rejected.
///
/// Rejections are atomic and loud: an over-budget bag fails to deserialize
/// instead of being silently truncated, per the "never silently dropped"
/// contract for preserved data.
#[derive(Clone, PartialEq, Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ExtensionError {
    /// The namespace string violated the namespace shape rules.
    #[error(
        "extension namespace {text:?} is invalid: use lowercase reverse-DNS segments (e.g. \"com.example\")"
    )]
    InvalidNamespace {
        /// The rejected namespace text.
        text: String,
    },
    /// The key string violated the key shape rules.
    #[error(
        "extension key {text:?} is invalid: use lowercase letters, digits, \"-\", \"_\" or \".\""
    )]
    InvalidKey {
        /// The rejected key text.
        text: String,
    },
    /// A single value exceeded [`MAX_VALUE_BYTES`].
    #[error("extension value is {size} bytes, over the {max}-byte limit")]
    ValueTooLarge {
        /// Measured serialized size of the value.
        size: usize,
        /// The [`MAX_VALUE_BYTES`] limit.
        max: usize,
    },
    /// A namespace already held [`MAX_ENTRIES_PER_NAMESPACE`] entries.
    #[error("extension namespace {namespace:?} already holds the maximum of {max} entries")]
    NamespaceFull {
        /// The full namespace.
        namespace: String,
        /// The [`MAX_ENTRIES_PER_NAMESPACE`] limit.
        max: usize,
    },
    /// The bag already held [`MAX_NAMESPACES`] namespaces.
    #[error("extension bag already holds the maximum of {max} namespaces")]
    NamespaceLimitExceeded {
        /// The [`MAX_NAMESPACES`] limit.
        max: usize,
    },
    /// The bag's combined size would exceed [`MAX_TOTAL_BYTES`].
    #[error("extension bag would hold {total} bytes, over the {max}-byte budget")]
    TotalSizeExceeded {
        /// The size the bag would have reached.
        total: usize,
        /// The [`MAX_TOTAL_BYTES`] limit.
        max: usize,
    },
}

/// Namespaced bounded extension fields attached to a diagram.
///
/// Values are arbitrary `serde_json::Value`s preserved verbatim; limits are
/// enforced on every write and on deserialization. The bag is part of the
/// canonical document, so its entries participate in the canonical hash
/// (ordered by namespace, then key).
#[derive(Clone, Debug, Default)]
pub struct ExtensionBag {
    entries: BTreeMap<String, BTreeMap<String, serde_json::Value>>,
    total_bytes: usize,
}

impl ExtensionBag {
    /// An empty bag.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
            total_bytes: 0,
        }
    }

    /// True when the bag holds no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Number of namespaces in the bag.
    #[must_use]
    pub fn namespace_count(&self) -> usize {
        self.entries.len()
    }

    /// Total number of key/value entries across all namespaces.
    #[must_use]
    pub fn entry_count(&self) -> usize {
        self.entries.values().map(BTreeMap::len).sum()
    }

    /// The combined serialized size of every entry, in bytes.
    #[must_use]
    pub const fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// All namespaces, in ascending order.
    pub fn namespaces(&self) -> impl Iterator<Item = &str> + '_ {
        self.entries.keys().map(String::as_str)
    }

    /// Every `(key, value)` entry of one namespace, in ascending key order.
    pub fn entries(
        &self,
        namespace: &str,
    ) -> Option<impl Iterator<Item = (&str, &serde_json::Value)>> {
        self.entries
            .get(namespace)
            .map(|entries| entries.iter().map(|(k, v)| (k.as_str(), v)))
    }

    /// One entry, if present.
    #[must_use]
    pub fn get(&self, namespace: &str, key: &str) -> Option<&serde_json::Value> {
        self.entries.get(namespace)?.get(key)
    }

    /// Every `(namespace, key, value)` triple, sorted by namespace then key —
    /// the canonical iteration order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str, &serde_json::Value)> + '_ {
        self.entries.iter().flat_map(|(ns, entries)| {
            entries
                .iter()
                .map(move |(k, v)| (ns.as_str(), k.as_str(), v))
        })
    }

    /// Inserts or replaces an entry, validating shape and size limits first.
    ///
    /// Returns the previous value when the key was already set. On error the
    /// bag is untouched (validation happens before any mutation).
    pub fn insert(
        &mut self,
        namespace: &str,
        key: &str,
        value: serde_json::Value,
    ) -> Result<Option<serde_json::Value>, ExtensionError> {
        let value = canonicalize_json_value(value);
        let size = Self::value_size(&value)?;
        Self::validate_namespace(namespace)?;
        Self::validate_key(key)?;

        // Every validation passes before any mutation, so failures leave the
        // bag exactly as it was.
        if !self.entries.contains_key(namespace) && self.entries.len() >= MAX_NAMESPACES {
            return Err(ExtensionError::NamespaceLimitExceeded {
                max: MAX_NAMESPACES,
            });
        }
        if let Some(entries) = self.entries.get(namespace)
            && entries.len() >= MAX_ENTRIES_PER_NAMESPACE
            && !entries.contains_key(key)
        {
            return Err(ExtensionError::NamespaceFull {
                namespace: namespace.to_owned(),
                max: MAX_ENTRIES_PER_NAMESPACE,
            });
        }
        let previous = self
            .entries
            .get(namespace)
            .and_then(|entries| entries.get(key))
            .cloned();
        let previous_size = match &previous {
            Some(previous) => Self::value_size(previous)?,
            None => 0,
        };
        let new_total = self.total_bytes - previous_size + size;
        if new_total > MAX_TOTAL_BYTES {
            return Err(ExtensionError::TotalSizeExceeded {
                total: new_total,
                max: MAX_TOTAL_BYTES,
            });
        }
        self.total_bytes = new_total;
        self.entries
            .entry(namespace.to_owned())
            .or_default()
            .insert(key.to_owned(), value);
        Ok(previous)
    }

    /// Removes one entry, returning it if it was present.
    pub fn remove(&mut self, namespace: &str, key: &str) -> Option<serde_json::Value> {
        let entries = self.entries.get_mut(namespace)?;
        let removed = entries.remove(key)?;
        if let Ok(size) = Self::value_size(&removed) {
            self.total_bytes = self.total_bytes.saturating_sub(size);
        }
        if entries.is_empty() {
            self.entries.remove(namespace);
        }
        Some(removed)
    }

    /// Removes an entire namespace, returning its entries if it was present.
    pub fn remove_namespace(
        &mut self,
        namespace: &str,
    ) -> Option<BTreeMap<String, serde_json::Value>> {
        let removed = self.entries.remove(namespace)?;
        for value in removed.values() {
            if let Ok(size) = Self::value_size(value) {
                self.total_bytes = self.total_bytes.saturating_sub(size);
            }
        }
        Some(removed)
    }

    /// Serialized size of a value in bytes; oversize values fail fast without
    /// allocating an intermediate JSON buffer.
    fn value_size(value: &serde_json::Value) -> Result<usize, ExtensionError> {
        struct ByteCounter {
            count: usize,
            limit: usize,
        }

        impl std::io::Write for ByteCounter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.count = self.count.saturating_add(buf.len());
                if self.count > self.limit {
                    return Err(std::io::Error::other("extension value size limit exceeded"));
                }
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let mut counter = ByteCounter {
            count: 0,
            limit: MAX_VALUE_BYTES,
        };
        match serde_json::to_writer(&mut counter, &CanonicalJsonValue(value)) {
            Ok(()) => Ok(counter.count),
            Err(_) => Err(ExtensionError::ValueTooLarge {
                size: counter.count.max(MAX_VALUE_BYTES + 1),
                max: MAX_VALUE_BYTES,
            }),
        }
    }

    /// Namespaces are lowercase reverse-DNS style: ASCII letters, digits,
    /// dots, hyphens and underscores, starting with a letter, with no empty
    /// dot-separated segments.
    fn validate_namespace(namespace: &str) -> Result<(), ExtensionError> {
        let valid = !namespace.is_empty()
            && namespace.len() <= MAX_NAMESPACE_LEN
            && namespace.starts_with(|c: char| c.is_ascii_lowercase())
            && namespace.split('.').all(|segment| {
                !segment.is_empty()
                    && segment.bytes().all(|b| {
                        b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_'
                    })
            });
        if valid {
            Ok(())
        } else {
            Err(ExtensionError::InvalidNamespace {
                text: namespace.to_owned(),
            })
        }
    }

    /// Keys are lowercase ASCII words: letters, digits, hyphens, underscores
    /// and dots, starting with a letter or digit.
    fn validate_key(key: &str) -> Result<(), ExtensionError> {
        let valid = !key.is_empty()
            && key.len() <= MAX_KEY_LEN
            && key.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
            && key.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_' || b == b'.'
            });
        if valid {
            Ok(())
        } else {
            Err(ExtensionError::InvalidKey {
                text: key.to_owned(),
            })
        }
    }

    /// Rebuilds a bag from its wire representation, enforcing every limit so
    /// a hostile file cannot smuggle an oversized bag past deserialization.
    pub(crate) fn try_from_raw(
        raw: BTreeMap<String, BTreeMap<String, serde_json::Value>>,
    ) -> Result<Self, ExtensionError> {
        let mut bag = Self::new();
        for (namespace, entries) in raw {
            Self::validate_namespace(&namespace)?;
            if entries.len() > MAX_ENTRIES_PER_NAMESPACE {
                return Err(ExtensionError::NamespaceFull {
                    namespace,
                    max: MAX_ENTRIES_PER_NAMESPACE,
                });
            }
            for (key, value) in entries {
                Self::validate_key(&key)?;
                bag.insert(&namespace, &key, value)?;
            }
        }
        Ok(bag)
    }

    /// The wire representation (namespaces → keys → values, both sorted).
    pub(crate) fn to_raw(&self) -> &BTreeMap<String, BTreeMap<String, serde_json::Value>> {
        &self.entries
    }
}

/// Two bags are equal when they hold the same entries; the cached byte total
/// is derived state and excluded from the comparison.
impl PartialEq for ExtensionBag {
    fn eq(&self, other: &Self) -> bool {
        self.entries == other.entries
    }
}

impl serde::Serialize for ExtensionBag {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        struct CanonicalNamespace<'a>(&'a BTreeMap<String, serde_json::Value>);

        impl Serialize for CanonicalNamespace<'_> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let mut map = serializer.serialize_map(Some(self.0.len()))?;
                for (k, v) in self.0 {
                    map.serialize_entry(k, &CanonicalJsonValue(v))?;
                }
                map.end()
            }
        }

        let raw = self.to_raw();
        let mut map = serializer.serialize_map(Some(raw.len()))?;
        for (ns, entries) in raw {
            map.serialize_entry(ns, &CanonicalNamespace(entries))?;
        }
        map.end()
    }
}

impl<'de> serde::Deserialize<'de> for ExtensionBag {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw: BTreeMap<String, BTreeMap<String, serde_json::Value>> =
            BTreeMap::deserialize(deserializer)?;
        Self::try_from_raw(raw).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn value(json: serde_json::Value) -> serde_json::Value {
        json
    }

    #[test]
    fn insert_get_remove_round_trips() {
        let mut bag = ExtensionBag::new();
        assert!(bag.is_empty());
        bag.insert(
            "com.example",
            "pivot_state",
            value(json!({"groupedBy": "region"})),
        )
        .expect("insert");
        bag.insert("com.example", "hidden_fields", value(json!(["a", "b"])))
            .expect("insert");
        assert_eq!(bag.namespace_count(), 1);
        assert_eq!(bag.entry_count(), 2);
        assert_eq!(
            bag.get("com.example", "pivot_state"),
            Some(&json!({"groupedBy": "region"}))
        );
        assert_eq!(bag.get("com.example", "missing"), None);
        assert_eq!(bag.get("other", "pivot_state"), None);

        let removed = bag.remove("com.example", "pivot_state").expect("present");
        assert_eq!(removed, json!({"groupedBy": "region"}));
        let removed = bag.remove("com.example", "hidden_fields").expect("present");
        assert_eq!(removed, json!(["a", "b"]));
        assert!(bag.is_empty());
        assert!(bag.get("com.example", "pivot_state").is_none());
    }

    #[test]
    fn namespaces_preserve_unknown_content_verbatim() {
        let mut bag = ExtensionBag::new();
        let weird = json!({
            "nested": {"deep": [1, 2.5, null, true, "unicode ✓ 中文"]},
            "number": -1234567890,
            "float": 1.25,
        });
        bag.insert("io.sqlly.web", "panel", weird.clone())
            .expect("insert");
        let text = serde_json::to_string(&bag).expect("serialize");
        let back: ExtensionBag = serde_json::from_str(&text).expect("deserialize");
        assert_eq!(back.get("io.sqlly.web", "panel"), Some(&weird));
    }

    #[test]
    fn namespace_and_key_shapes_are_validated() {
        let mut bag = ExtensionBag::new();
        for bad_namespace in [
            "",
            "Com.Example",
            "com..example",
            ".com",
            "com.",
            "com example",
            "ümlaut",
        ] {
            assert!(
                bag.insert(bad_namespace, "key", value(json!(null)))
                    .is_err(),
                "namespace {bad_namespace:?} must be rejected"
            );
        }
        for bad_key in ["", "Key", "has space", "-leading", ".leading", "ünicode"] {
            assert!(
                bag.insert("com.example", bad_key, value(json!(null)))
                    .is_err(),
                "key {bad_key:?} must be rejected"
            );
        }
        assert!(
            bag.insert("com.example.v2", "key-1.sub_key", value(json!(null)))
                .is_ok()
        );
    }

    #[test]
    fn value_size_limit_is_enforced() {
        let mut bag = ExtensionBag::new();
        let oversized = json!("x".repeat(MAX_VALUE_BYTES + 1));
        assert!(matches!(
            bag.insert("com.example", "big", oversized),
            Err(ExtensionError::ValueTooLarge { .. })
        ));
        assert!(bag.is_empty(), "failed insert must not mutate the bag");
    }

    #[test]
    fn namespace_entry_limit_is_enforced() {
        let mut bag = ExtensionBag::new();
        for i in 0..MAX_ENTRIES_PER_NAMESPACE {
            bag.insert("com.example", &format!("key{i}"), value(json!(i)))
                .expect("within limit");
        }
        assert!(matches!(
            bag.insert("com.example", "one-too-many", value(json!(null))),
            Err(ExtensionError::NamespaceFull { .. })
        ));
    }

    #[test]
    fn total_budget_is_enforced() {
        let mut bag = ExtensionBag::new();
        // The serialized form adds the surrounding quotes, so leave two bytes.
        let chunk = json!("x".repeat(MAX_VALUE_BYTES - 2));
        let mut inserted = 0;
        // Distinct keys everywhere: reusing a key would replace entries and
        // never grow the total, and the loop would never end.
        while bag
            .insert(
                &format!("com.namespace{n}.x", n = inserted % MAX_NAMESPACES),
                &format!("key{inserted}"),
                chunk.clone(),
            )
            .is_ok()
        {
            inserted += 1;
        }
        assert!(bag.total_bytes() <= MAX_TOTAL_BYTES);
        assert!(matches!(
            bag.insert("com.fresh", "key", chunk),
            Err(ExtensionError::NamespaceLimitExceeded { .. }
                | ExtensionError::TotalSizeExceeded { .. })
        ));
    }

    #[test]
    fn replacing_an_entry_keeps_the_budget_consistent() {
        let mut bag = ExtensionBag::new();
        bag.insert("com.example", "key", value(json!(["x".repeat(1024)])))
            .expect("insert");
        let before = bag.total_bytes();
        bag.insert("com.example", "key", value(json!("tiny")))
            .expect("replace");
        assert!(bag.total_bytes() < before);
        assert_eq!(bag.get("com.example", "key"), Some(&json!("tiny")));
    }
}
