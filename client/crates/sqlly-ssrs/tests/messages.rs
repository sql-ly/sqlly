//! Every sentence the engine can say is in the translation catalog, word for
//! word, and the catalog holds none it does not say.

use std::collections::BTreeMap;
use std::path::Path;

const PREFIX: &str = sqlly_ssrs::text::KEY_PREFIX;

fn literal(rest: &str) -> Option<(String, &str)> {
    let rest = rest.trim_start().strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.char_indices();
    while let Some((at, c)) = chars.next() {
        match c {
            '"' => return Some((out, &rest[at + 1..])),
            '\\' => out.push(chars.next()?.1),
            c => out.push(c),
        }
    }
    None
}

#[test]
fn messages_match_the_catalog() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut said: BTreeMap<String, String> = BTreeMap::new();
    for file in std::fs::read_dir(root.join("src")).unwrap() {
        let file = file.unwrap().path();
        // Its own docs and tests show the macro with made-up uses.
        if file.file_name().is_some_and(|n| n == "text.rs") {
            continue;
        }
        let text = std::fs::read_to_string(&file).unwrap();
        for part in text.split("say!(").skip(1) {
            let (key, rest) = literal(part).expect("a literal key");
            let (english, _) = literal(rest.trim_start().trim_start_matches(',')).expect("English");
            if let Some(other) = said.insert(key.clone(), english.clone()) {
                assert_eq!(other, english, "{key} has two texts");
            }
        }
    }
    let catalog = root.join("../sqlly-i18n/translations/en.json");
    let catalog: serde_json::Value =
        serde_json::from_slice(&std::fs::read(catalog).unwrap()).unwrap();
    let mut node = &catalog;
    for part in PREFIX.trim_end_matches('.').split('.') {
        node = &node[part];
    }
    let mut listed = BTreeMap::new();
    flatten(node, String::new(), &mut listed);
    assert_eq!(said, listed);
}

fn flatten(node: &serde_json::Value, at: String, out: &mut BTreeMap<String, String>) {
    if let Some(value) = node.get("value").and_then(|v| v.as_str()) {
        out.insert(at, value.to_owned());
        return;
    }
    for (name, child) in node.as_object().into_iter().flatten() {
        let at = if at.is_empty() {
            name.clone()
        } else {
            format!("{at}.{name}")
        };
        flatten(child, at, out);
    }
}
