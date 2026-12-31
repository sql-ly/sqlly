//! The app writes its own name in capitals. The Kusto screens once mixed two
//! spellings, sometimes on the same page.

use std::path::Path;

fn values(node: &serde_json::Value, key: &str, out: &mut Vec<(String, String)>) {
    let Some(children) = node.as_object() else {
        return;
    };
    if let Some(value) = node.get("value").and_then(serde_json::Value::as_str) {
        out.push((key.to_string(), value.to_string()));
        return;
    }
    for (name, child) in children {
        values(child, &format!("{key}.{name}"), out);
    }
}

#[test]
fn kusto_screens_spell_the_product_name_one_way() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("translations");
    let mut checked = 0;
    for entry in std::fs::read_dir(&dir).expect("read translations") {
        let path = entry.expect("catalog entry").path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        checked += 1;
        let text = std::fs::read_to_string(&path).expect("read catalog");
        let catalog: serde_json::Value = serde_json::from_str(&text).expect("parse catalog");
        let mut found = Vec::new();
        values(&catalog["kusto_studio"], "kusto_studio", &mut found);
        assert!(!found.is_empty(), "{}", path.display());
        found.retain(|(_, value)| value.contains("SQLly"));
        assert!(found.is_empty(), "{}: {found:?}", path.display());
    }
    assert!(checked >= 10, "expected every catalog, found {checked}");
}
