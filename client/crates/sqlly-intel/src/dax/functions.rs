//! The DAX function reference: every function's parameters and purpose, read
//! once from `functions.txt`.

use std::collections::HashMap;
use std::sync::OnceLock;

use crate::intellisense::builtins::{BuiltinFunction, FunctionParam, FunctionSignature};

struct Reference {
    all: Vec<BuiltinFunction>,
    by_name: HashMap<String, usize>,
}

fn reference() -> &'static Reference {
    static REFERENCE: OnceLock<Reference> = OnceLock::new();
    REFERENCE.get_or_init(|| {
        let all: Vec<BuiltinFunction> = include_str!("functions.txt")
            .lines()
            .filter_map(parse_line)
            .collect();
        let by_name = all
            .iter()
            .enumerate()
            .map(|(i, f)| (f.name.clone(), i))
            .collect();
        Reference { all, by_name }
    })
}

/// `NAME|Category|a, [b], ...|Summary.`
fn parse_line(line: &str) -> Option<BuiltinFunction> {
    let line = line.trim();
    if line.starts_with('#') {
        return None;
    }
    let mut parts = line.splitn(4, '|');
    let (name, category, params, summary) =
        (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    let mut variadic = false;
    let params = params
        .split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .filter_map(|p| {
            if p == "..." {
                variadic = true;
                return None;
            }
            let inner = p.strip_prefix('[').and_then(|p| p.strip_suffix(']'));
            Some(FunctionParam {
                name: inner.unwrap_or(p).to_string(),
                ty: String::new(),
                doc: String::new(),
                optional: inner.is_some(),
                values: Vec::new(),
            })
        })
        .collect();
    Some(BuiltinFunction {
        name: name.to_string(),
        category: category.to_string(),
        summary: summary.to_string(),
        signatures: vec![FunctionSignature {
            params,
            returns: String::new(),
            variadic,
        }],
        example: None,
        niladic: false,
    })
}

/// Every DAX function, by name.
pub fn functions() -> &'static [BuiltinFunction] {
    &reference().all
}

/// The function called `name`, ignoring case.
pub fn function(name: &str) -> Option<&'static BuiltinFunction> {
    let reference = reference();
    let at = reference.by_name.get(&name.to_ascii_uppercase())?;
    reference.all.get(*at)
}
