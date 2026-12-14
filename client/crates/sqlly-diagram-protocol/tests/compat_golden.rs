//! Compatibility tests against the committed descriptor set (Spec §14: the
//! CI matrix runs a "protocol compatibility check against committed
//! descriptor set").
//!
//! Two goldens live in `tests/golden/`:
//!
//! * `diagram_v1_descriptor.hex` — the exact `FileDescriptorSet` the build
//!   compiles today, hex-encoded (text, so CRLF checkouts cannot corrupt it).
//!   A byte change here means the wire contract changed.
//! * `diagram_v1_inventory.txt` — a sorted, human-readable list of every
//!   message field (tag + type) and enum value, so a golden diff reads as a
//!   wire-contract diff in review.
//!
//! Source comments are stripped before both are produced: rewording a
//! `.proto` comment must not fail a compatibility check.
//!
//! `SQLLY_UPDATE_GOLDEN=1` refreshes both files after an intentional change
//! (the diff of the inventory golden then documents the change for review).

use std::path::PathBuf;

use prost::Message as _;
use prost_types::FileDescriptorSet;
use sqlly_testkit::golden::GoldenTest;

const GOLDEN_DIR: &str = "tests/golden";

/// The descriptor set this build produced, with source comments stripped.
fn current_descriptor() -> FileDescriptorSet {
    let path = PathBuf::from(env!("OUT_DIR")).join("sqlly_diagram_v1_descriptor.binpb");
    let bytes = std::fs::read(&path).expect("build.rs must write the descriptor set to OUT_DIR");
    let mut set = FileDescriptorSet::decode(bytes.as_slice()).expect("descriptor set decodes");
    for file in &mut set.file {
        file.source_code_info = None;
    }
    set
}

fn golden_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(GOLDEN_DIR)
        .join(name)
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for (index, byte) in bytes.iter().enumerate() {
        if index > 0 && index % 60 == 0 {
            text.push('\n');
        }
        text.push_str(&format!("{byte:02x}"));
    }
    text.push('\n');
    text
}

fn hex_decode(text: &str) -> Vec<u8> {
    let clean: Vec<char> = text.chars().filter(|c| !c.is_whitespace()).collect();
    clean
        .chunks(2)
        .map(|pair| u8::from_str_radix(&pair.iter().collect::<String>(), 16).expect("hex digit"))
        .collect()
}

/// A reviewable inventory of the wire surface: every service RPC, every
/// message field with its tag, cardinality, type and oneof membership, and
/// every enum value with its number, sorted for stable diffs.
fn inventory(set: &FileDescriptorSet) -> String {
    let mut lines = Vec::new();
    for file in &set.file {
        let package = file.package.clone().unwrap_or_default();
        for service in &file.service {
            let service_name = qualified(&package, service.name.as_deref().unwrap_or_default());
            for method in &service.method {
                let client_stream = if method.client_streaming.unwrap_or(false) {
                    "stream "
                } else {
                    ""
                };
                let server_stream = if method.server_streaming.unwrap_or(false) {
                    "stream "
                } else {
                    ""
                };
                lines.push(format!(
                    "rpc {service_name}.{}({client_stream}{}) -> ({server_stream}{})",
                    method.name.as_deref().unwrap_or_default(),
                    method.input_type.as_deref().unwrap_or_default(),
                    method.output_type.as_deref().unwrap_or_default(),
                ));
            }
        }
        for message_type in &file.message_type {
            collect_messages(&package, message_type, &mut lines);
        }
        for enum_type in &file.enum_type {
            let name = qualified(&package, enum_type.name.as_deref().unwrap_or_default());
            for value in &enum_type.value {
                lines.push(format!(
                    "enum {}::{} = {}",
                    name,
                    value.name.as_deref().unwrap_or_default(),
                    value.number.unwrap_or_default()
                ));
            }
        }
    }
    lines.sort();
    lines.dedup();
    let mut text = lines.join("\n");
    text.push('\n');
    text
}

fn qualified(package: &str, name: &str) -> String {
    if package.is_empty() {
        name.to_owned()
    } else {
        format!("{package}.{name}")
    }
}

fn collect_messages(
    package: &str,
    message: &prost_types::DescriptorProto,
    lines: &mut Vec<String>,
) {
    let name = qualified(package, message.name.as_deref().unwrap_or_default());
    for field in &message.field {
        let label = match field.label() {
            prost_types::field_descriptor_proto::Label::Repeated => "repeated ",
            prost_types::field_descriptor_proto::Label::Required => "required ",
            prost_types::field_descriptor_proto::Label::Optional => {
                if field.proto3_optional.unwrap_or(false) {
                    "optional "
                } else {
                    ""
                }
            }
        };
        let oneof_suffix = match field.oneof_index {
            Some(idx) if !field.proto3_optional.unwrap_or(false) => {
                let oneof_name = message
                    .oneof_decl
                    .get(idx as usize)
                    .and_then(|o| o.name.as_deref())
                    .unwrap_or("?");
                format!(" oneof={oneof_name}")
            }
            _ => String::new(),
        };
        lines.push(format!(
            "field {}.{} tag={} type={label}{}{oneof_suffix}",
            name,
            field.name.as_deref().unwrap_or_default(),
            field.number.unwrap_or_default(),
            field
                .type_name
                .as_deref()
                .unwrap_or_else(|| field_kind(field))
        ));
    }
    for oneof in &message.oneof_decl {
        lines.push(format!(
            "oneof {name}.{}",
            oneof.name.as_deref().unwrap_or_default()
        ));
    }
    for nested in &message.nested_type {
        collect_messages(&name, nested, lines);
    }
}

fn field_kind(field: &prost_types::FieldDescriptorProto) -> &'static str {
    use prost_types::field_descriptor_proto::Type;
    match field.r#type() {
        Type::Double => "double",
        Type::Float => "float",
        Type::Int64 => "int64",
        Type::Uint64 => "uint64",
        Type::Int32 => "int32",
        Type::Fixed64 => "fixed64",
        Type::Fixed32 => "fixed32",
        Type::Bool => "bool",
        Type::String => "string",
        Type::Bytes => "bytes",
        Type::Uint32 => "uint32",
        Type::Sfixed32 => "sfixed32",
        Type::Sfixed64 => "sfixed64",
        Type::Sint32 => "sint32",
        Type::Sint64 => "sint64",
        Type::Group | Type::Message => "message",
        Type::Enum => "enum",
    }
}

#[test]
fn committed_descriptor_matches_this_build() {
    let set = current_descriptor();
    let bytes = set.encode_to_vec();

    let golden = golden_path("diagram_v1_descriptor.hex");
    let actual_hex = hex_encode(&bytes);
    let matched = GoldenTest::compare(&actual_hex, &golden).unwrap();
    if !matched {
        if std::env::var("SQLLY_UPDATE_GOLDEN").is_ok_and(|v| v == "1") {
            GoldenTest::update(&golden, &actual_hex).unwrap();
        } else {
            panic!(
                "the compiled descriptor set drifted from {GOLDEN_DIR}/diagram_v1_descriptor.hex; \
                 if the wire change is intentional (new variant, new field), re-run with \
                 SQLLY_UPDATE_GOLDEN=1 and review the inventory diff"
            );
        }
    }
}

#[test]
fn committed_inventory_matches_this_build() {
    let set = current_descriptor();
    let golden = golden_path("diagram_v1_inventory.txt");
    let actual = inventory(&set);
    let matched = GoldenTest::compare(&actual, &golden).unwrap();
    if !matched {
        if std::env::var("SQLLY_UPDATE_GOLDEN").is_ok_and(|v| v == "1") {
            GoldenTest::update(&golden, &actual).unwrap();
        } else {
            panic!(
                "the wire inventory drifted from {GOLDEN_DIR}/diagram_v1_inventory.txt; \
                 if the change is intentional, re-run with SQLLY_UPDATE_GOLDEN=1 and review \
                 the diff (tags and enum values are append-only: a changed tag is a bug)"
            );
        }
    }
}

#[test]
fn the_committed_descriptor_decodes_and_agrees_with_the_inventory() {
    // Under SQLLY_UPDATE_GOLDEN=1 the other tests rewrite the goldens
    // concurrently; skip instead of racing them.
    if std::env::var("SQLLY_UPDATE_GOLDEN").is_ok_and(|v| v == "1") {
        return;
    }
    // Decode the committed bytes (not the fresh build's) so a broken golden
    // is caught even when it is what CI checked out.
    let text = std::fs::read_to_string(golden_path("diagram_v1_descriptor.hex"))
        .expect("the committed descriptor golden must exist");
    let bytes = hex_decode(&text);
    let set = FileDescriptorSet::decode(bytes.as_slice()).expect("committed descriptor decodes");
    let matched = GoldenTest::compare(
        inventory(&set).as_str(),
        golden_path("diagram_v1_inventory.txt"),
    )
    .unwrap();
    assert!(
        matched,
        "the committed descriptor and inventory goldens must agree"
    );
}
