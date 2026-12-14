//! Container round-trip and rejection tests for the `.sqllydiagram` v1
//! binary format (Spec §11).
//!
//! The rejection tests pin the contract that matters for untrusted input:
//! every single-byte corruption inside the 68-byte header is a clean
//! `Err`, never a panic and never a decode.

use std::collections::BTreeMap;

use proptest::prelude::*;
use sha2::{Digest, Sha256};
use sqlly_diagram_io::IoError;
use sqlly_diagram_io::container::{self, Codec, HEADER_LEN, MAGIC, Manifest};
use sqlly_diagram_model::{
    Area, Column, Diagram, DiagramId, Dialect, Entity, EntityKind, LogicalPx, Note, NoteStyle,
    Point, Provenance, Rect, Relationship, RelationshipKind, Rgba8, Schema, Size, canonical_hash,
};

const PRODUCER: &str = "sqlly-diagram-io-tests";

/// A diagram with one of everything: schema, entity (two columns), a
/// self-referencing relationship with a waypoint, an area, a note and one
/// namespaced extension. Names include XML-hostile characters so escaping
/// bugs cannot hide in the container tests either.
fn sample_diagram() -> Diagram {
    let mut diagram = Diagram::new(
        DiagramId::from(uuid::Uuid::from_u128(0xA100)),
        "Sample \"Diagram\" <&>",
        Dialect::Postgres,
    );

    let schema_id = sqlly_diagram_model::SchemaId::from(uuid::Uuid::from_u128(0xB200));
    diagram.schemas.insert(
        schema_id,
        Schema {
            id: schema_id,
            source: None,
            name: "public".to_string(),
            comment: None,
            comparison: sqlly_diagram_model::NameComparison::CaseInsensitive,
        },
    );

    let entity_id = sqlly_diagram_model::EntityId::from(uuid::Uuid::from_u128(0xC300));
    let col_a = sqlly_diagram_model::ColumnId::from(uuid::Uuid::from_u128(0xC400));
    let col_b = sqlly_diagram_model::ColumnId::from(uuid::Uuid::from_u128(0xC500));
    let mut entity = Entity {
        id: entity_id,
        schema: schema_id,
        kind: EntityKind::Table,
        name: "users".to_string(),
        columns: vec![col_a, col_b],
        column_data: BTreeMap::new(),
        constraints: BTreeMap::new(),
        indexes: BTreeMap::new(),
        comment: Some("the users table".to_string()),
        definition: None,
        source_identity: None,
    };
    entity.column_data.insert(
        col_a,
        Column {
            id: col_a,
            name: "id".to_string(),
            ordinal: 0,
            normalized_type: "bigint".to_string(),
            raw_type: "bigint".to_string(),
            length: None,
            precision: None,
            scale: None,
            nullable: false,
            default: None,
            generation: None,
            collation: None,
            comment: None,
        },
    );
    entity.column_data.insert(
        col_b,
        Column {
            id: col_b,
            name: "email".to_string(),
            ordinal: 1,
            normalized_type: "character varying".to_string(),
            raw_type: "varchar(255)".to_string(),
            length: Some(255),
            precision: None,
            scale: None,
            nullable: true,
            default: None,
            generation: None,
            collation: None,
            comment: None,
        },
    );
    diagram.entities.insert(entity_id, entity);

    let relationship_id = sqlly_diagram_model::RelationshipId::from(uuid::Uuid::from_u128(0xD600));
    diagram.relationships.insert(
        relationship_id,
        Relationship {
            id: relationship_id,
            source_entity: entity_id,
            target_entity: entity_id,
            column_pairs: vec![(col_a, col_a)],
            kind: RelationshipKind::Logical,
            cardinality: sqlly_diagram_model::Cardinality::OneToMany,
            on_delete: None,
            on_update: None,
            provenance: Provenance::UserCreated,
            constraint_name: None,
        },
    );

    diagram.layout.positions.insert(
        entity_id,
        Point {
            x: LogicalPx(100 * 16),
            y: LogicalPx(50 * 16),
        },
    );
    diagram.layout.sizes.insert(
        entity_id,
        Size {
            w: LogicalPx(180 * 16),
            h: LogicalPx(72 * 16),
        },
    );
    diagram.layout.edge_waypoints.insert(
        relationship_id,
        vec![Point {
            x: LogicalPx(300 * 16),
            y: LogicalPx(10 * 16),
        }],
    );
    diagram
        .layout
        .entity_colors
        .insert(entity_id, Rgba8::new(37, 99, 235, 255));

    let area_id = sqlly_diagram_model::AreaId::from(uuid::Uuid::from_u128(0xE700));
    diagram.areas.insert(
        area_id,
        Area {
            id: area_id,
            parent: None,
            name: "Core".to_string(),
            color: Rgba8::new(16, 185, 129, 255),
            members: vec![entity_id],
            rect: Rect {
                origin: Point {
                    x: LogicalPx(20 * 16),
                    y: LogicalPx(10 * 16),
                },
                size: Size {
                    w: LogicalPx(400 * 16),
                    h: LogicalPx(300 * 16),
                },
            },
            collapsed: false,
        },
    );

    let note_id = sqlly_diagram_model::NoteId::from(uuid::Uuid::from_u128(0xF800));
    diagram.notes.insert(
        note_id,
        Note {
            id: note_id,
            text: "check the index\nbefore shipping".to_string(),
            anchor: None,
            style: NoteStyle {
                color: Rgba8::new(250, 204, 21, 200),
                font_size: LogicalPx(12 * 16),
            },
            rect: Rect {
                origin: Point {
                    x: LogicalPx(250 * 16),
                    y: LogicalPx(180 * 16),
                },
                size: Size {
                    w: LogicalPx(100 * 16),
                    h: LogicalPx(50 * 16),
                },
            },
        },
    );

    diagram
        .extensions
        .insert("com.example", "wave", serde_json::json!({ "wave": 1 }))
        .expect("extension entry is valid");

    diagram
}

/// A small diagram whose ids and coordinates derive from `seed`, for
/// property round trips.
fn seeded_diagram(seed: u128, delta: u128) -> Diagram {
    let seed = if seed == 0 { 1 } else { seed };
    let entity_raw = if (delta ^ 1) == 0 { 3 } else { delta ^ 1 };
    let col_raw = if (delta ^ 2) == 0 { 4 } else { delta ^ 2 };
    let mut diagram = Diagram::new(
        DiagramId::from(uuid::Uuid::from_u128(seed)),
        format!("seeded-{seed:08x}"),
        Dialect::Postgres,
    );
    let schema_id = sqlly_diagram_model::SchemaId::from(uuid::Uuid::from_u128(0xB200));
    diagram.schemas.insert(
        schema_id,
        Schema {
            id: schema_id,
            source: None,
            name: "public".to_string(),
            comment: None,
            comparison: sqlly_diagram_model::NameComparison::CaseInsensitive,
        },
    );
    let entity_id = sqlly_diagram_model::EntityId::from(uuid::Uuid::from_u128(entity_raw));
    let mut entity = Entity {
        id: entity_id,
        schema: schema_id,
        kind: EntityKind::Table,
        name: format!("t{delta:04x}"),
        columns: Vec::new(),
        column_data: BTreeMap::new(),
        constraints: BTreeMap::new(),
        indexes: BTreeMap::new(),
        comment: None,
        definition: None,
        source_identity: None,
    };
    let col = sqlly_diagram_model::ColumnId::from(uuid::Uuid::from_u128(col_raw));
    entity.columns.push(col);
    entity.column_data.insert(
        col,
        Column {
            id: col,
            name: "c".to_string(),
            ordinal: 0,
            normalized_type: "bigint".to_string(),
            raw_type: "bigint".to_string(),
            length: None,
            precision: None,
            scale: None,
            nullable: false,
            default: None,
            generation: None,
            collation: None,
            comment: None,
        },
    );
    diagram.entities.insert(entity_id, entity);

    // Coordinates inside the model's ±2^43 px range: mask to 2^40 raw units.
    let mask: u128 = (1_u128 << 40) - 1;
    diagram.layout.positions.insert(
        entity_id,
        Point {
            x: LogicalPx((seed & mask) as i64),
            y: LogicalPx((delta & mask) as i64),
        },
    );
    diagram.layout.sizes.insert(
        entity_id,
        Size {
            w: LogicalPx(180 * 16),
            h: LogicalPx(72 * 16),
        },
    );
    diagram
}

/// The SHA-256 of the payload region, computed independently of the crate.
fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

#[test]
fn header_matches_the_spec_layout() {
    let diagram = sample_diagram();
    let manifest = Manifest::build(&diagram, PRODUCER, Codec::None);
    let bytes = container::encode(&diagram, &manifest, Codec::None).unwrap();

    assert_eq!(bytes[..8], MAGIC, "magic");
    assert_eq!(
        u16::from_le_bytes(bytes[8..10].try_into().unwrap()),
        1,
        "major"
    );
    assert_eq!(
        u16::from_le_bytes(bytes[10..12].try_into().unwrap()),
        0,
        "minor"
    );
    assert_eq!(
        u32::from_le_bytes(bytes[12..16].try_into().unwrap()),
        0,
        "flags: uncompressed codec"
    );

    let manifest_len = u32::from_le_bytes(bytes[16..20].try_into().unwrap()) as usize;
    let stored_len = u64::from_le_bytes(bytes[20..28].try_into().unwrap()) as usize;
    let uncompressed_len = u64::from_le_bytes(bytes[28..36].try_into().unwrap()) as usize;

    assert_eq!(HEADER_LEN, 68);
    assert_eq!(
        HEADER_LEN + manifest_len + stored_len,
        bytes.len(),
        "exact total"
    );
    assert_eq!(
        stored_len, uncompressed_len,
        "uncompressed codec stores payload as-is"
    );

    let manifest_bytes = &bytes[HEADER_LEN..HEADER_LEN + manifest_len];
    let payload = &bytes[HEADER_LEN + manifest_len..];
    let payload_hash = sha256(payload);
    assert_eq!(&payload_hash, &bytes[36..68], "hash of payload");
    assert!(
        std::str::from_utf8(manifest_bytes).is_ok(),
        "manifest is UTF-8 JSON"
    );

    let parsed: serde_json::Value = serde_json::from_slice(manifest_bytes).unwrap();
    for field in [
        "document_id",
        "name",
        "dialect",
        "document_schema_version",
        "producer_version",
        "encoding",
        "feature_flags",
    ] {
        assert!(parsed.get(field).is_some(), "manifest carries `{field}`");
    }
    assert_eq!(parsed["dialect"], "postgres");
    assert_eq!(parsed["encoding"], "protobuf+diagram.v1");
}

#[test]
fn round_trips_uncompressed() {
    let diagram = sample_diagram();
    let manifest = Manifest::build(&diagram, PRODUCER, Codec::None);
    let bytes = container::encode(&diagram, &manifest, Codec::None).unwrap();

    let (decoded, decoded_manifest) = container::decode(&bytes).unwrap();
    assert_eq!(decoded, diagram);
    assert_eq!(decoded_manifest, manifest);
    assert_eq!(decoded_manifest.document_id, diagram.id.to_string());
    assert_eq!(decoded_manifest.name, diagram.name);
    assert!(decoded_manifest.feature_flags.is_empty());
}

#[test]
fn round_trips_an_empty_diagram() {
    let diagram = Diagram::new(
        DiagramId::from(uuid::Uuid::from_u128(7)),
        "empty",
        Dialect::SqlServer,
    );
    let manifest = Manifest::build(&diagram, PRODUCER, Codec::None);
    let bytes = container::encode(&diagram, &manifest, Codec::None).unwrap();
    let (decoded, _) = container::decode(&bytes).unwrap();
    assert_eq!(decoded, diagram);
}

#[test]
fn container_bytes_are_deterministic() {
    let diagram = Diagram::new(
        DiagramId::from(uuid::Uuid::from_u128(7)),
        "empty",
        Dialect::SqlServer,
    );
    let manifest = Manifest::build(&diagram, PRODUCER, Codec::None);
    let a = container::encode(&diagram, &manifest, Codec::None).unwrap();
    let b = container::encode(&diagram, &manifest, Codec::None).unwrap();
    assert_eq!(a, b);
}

#[test]
fn container_hex_golden() {
    let diagram = Diagram::new(
        DiagramId::from(uuid::Uuid::from_u128(7)),
        "empty",
        Dialect::SqlServer,
    );
    let manifest = Manifest::build(&diagram, PRODUCER, Codec::None);
    let bytes = container::encode(&diagram, &manifest, Codec::None).unwrap();

    let mut hex = String::with_capacity(bytes.len() * 3);
    for byte in &bytes {
        hex.push_str(&format!("{byte:02x}\n"));
    }
    let golden =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/container_empty.hex");
    assert!(
        sqlly_testkit::golden::GoldenTest::compare(&hex, &golden).unwrap(),
        "container bytes changed; diff tests/golden/container_empty.hex"
    );
}

#[test]
#[cfg(feature = "zstd-compression")]
fn round_trips_zstd() {
    let diagram = sample_diagram();
    let manifest = Manifest::build(&diagram, PRODUCER, Codec::Zstd);
    let bytes = container::encode(&diagram, &manifest, Codec::Zstd).unwrap();

    assert_eq!(
        u32::from_le_bytes(bytes[12..16].try_into().unwrap()),
        1,
        "flags carry the zstd codec"
    );
    let (decoded, decoded_manifest) = container::decode(&bytes).unwrap();
    assert_eq!(decoded, diagram);
    assert_eq!(decoded_manifest.feature_flags, vec!["zstd".to_string()]);
}

#[test]
#[cfg(not(feature = "zstd-compression"))]
fn zstd_flag_without_the_feature_fails_cleanly() {
    // Build a header-valid container whose payload is uncompressed, then
    // flip the codec flag to zstd: lengths and hash stay consistent, so the
    // only failure is the missing codec — which must be a clean error.
    let diagram = sample_diagram();
    let manifest = Manifest::build(&diagram, PRODUCER, Codec::None);
    let mut bytes = container::encode(&diagram, &manifest, Codec::None).unwrap();
    bytes[12..16].copy_from_slice(&1_u32.to_le_bytes());

    match container::decode(&bytes) {
        Err(IoError::ZstdUnavailable) => {}
        other => panic!("expected ZstdUnavailable, got {other:?}"),
    }
}

#[test]
#[cfg(not(feature = "zstd-compression"))]
fn encoding_zstd_without_the_feature_fails_cleanly() {
    let diagram = sample_diagram();
    let manifest = Manifest::build(&diagram, PRODUCER, Codec::Zstd);
    match container::encode(&diagram, &manifest, Codec::Zstd) {
        Err(IoError::ZstdUnavailable) => {}
        other => panic!("expected ZstdUnavailable, got {other:?}"),
    }
}

#[test]
#[cfg(feature = "zstd-compression")]
fn corrupt_zstd_payload_is_a_decompression_error() {
    // Header claims the zstd codec but the payload is not zstd; lengths and
    // hash are recomputed so the only failure is the decompressor.
    let diagram = sample_diagram();
    let manifest = Manifest::build(&diagram, PRODUCER, Codec::None);
    let bytes = container::encode(&diagram, &manifest, Codec::None).unwrap();

    let manifest_len = u32::from_le_bytes(bytes[16..20].try_into().unwrap()) as usize;
    let mut corrupted = bytes[..HEADER_LEN + manifest_len].to_vec();
    corrupted[12..16].copy_from_slice(&1_u32.to_le_bytes());
    let payload = bytes[HEADER_LEN + manifest_len..].to_vec();
    let hash = sha256(&payload);
    corrupted.extend_from_slice(&payload);
    corrupted[36..68].copy_from_slice(&hash);
    // uncompressed_len stays the payload length, which is consistent.

    match container::decode(&corrupted) {
        Err(IoError::Decompression { .. }) => {}
        other => panic!("expected Decompression, got {other:?}"),
    }
}

#[test]
fn rejects_bad_magic() {
    let diagram = sample_diagram();
    let manifest = Manifest::build(&diagram, PRODUCER, Codec::None);
    let mut bytes = container::encode(&diagram, &manifest, Codec::None).unwrap();
    bytes[3] = b'X';
    match container::decode(&bytes) {
        Err(IoError::BadMagic { found }) => {
            assert_eq!(&found, b"SQLXYDGM" /* any wrong bytes */)
        }
        other => panic!("expected BadMagic, got {other:?}"),
    }
}

#[test]
fn rejects_truncated_files() {
    let diagram = sample_diagram();
    let manifest = Manifest::build(&diagram, PRODUCER, Codec::None);
    let bytes = container::encode(&diagram, &manifest, Codec::None).unwrap();

    for cut in [0_usize, 1, 8, 67, HEADER_LEN - 1] {
        match container::decode(&bytes[..cut]) {
            Err(IoError::TruncatedHeader { len, expected }) => {
                assert_eq!(len, cut);
                assert_eq!(expected, HEADER_LEN);
            }
            other => panic!("expected TruncatedHeader for {cut} bytes, got {other:?}"),
        }
    }
}

#[test]
fn rejects_future_major_versions() {
    let diagram = sample_diagram();
    let manifest = Manifest::build(&diagram, PRODUCER, Codec::None);
    let mut bytes = container::encode(&diagram, &manifest, Codec::None).unwrap();
    bytes[8..10].copy_from_slice(&2_u16.to_le_bytes());
    match container::decode(&bytes) {
        Err(IoError::UnsupportedContainerVersion { found, supported }) => {
            assert_eq!(found, 2);
            assert_eq!(supported, 1);
        }
        other => panic!("expected UnsupportedContainerVersion, got {other:?}"),
    }
}

#[test]
fn rejects_newer_minor_versions() {
    let diagram = sample_diagram();
    let manifest = Manifest::build(&diagram, PRODUCER, Codec::None);
    let mut bytes = container::encode(&diagram, &manifest, Codec::None).unwrap();
    bytes[10..12].copy_from_slice(&3_u16.to_le_bytes());
    match container::decode(&bytes) {
        Err(IoError::NewerContainerMinor { found, supported }) => {
            assert_eq!(found, 3);
            assert_eq!(supported, 0);
        }
        other => panic!("expected NewerContainerMinor, got {other:?}"),
    }
}

#[test]
fn rejects_unknown_codec_flags() {
    let diagram = sample_diagram();
    let manifest = Manifest::build(&diagram, PRODUCER, Codec::None);
    for flags in [2_u32, 7, 0x8000_0000] {
        let mut bytes = container::encode(&diagram, &manifest, Codec::None).unwrap();
        bytes[12..16].copy_from_slice(&flags.to_le_bytes());
        match container::decode(&bytes) {
            Err(IoError::UnknownFlags { flags: seen }) => assert_eq!(seen, flags),
            other => panic!("expected UnknownFlags for {flags:#x}, got {other:?}"),
        }
    }
}

/// Re-encodes `bytes` with one header field replaced, keeping the file
/// length consistent so the *field* is what fails, not the total length.
fn with_header_field(bytes: &[u8], range: std::ops::Range<usize>, value: u64) -> Vec<u8> {
    let mut out = bytes.to_vec();
    let width = range.end - range.start;
    out[range].copy_from_slice(&value.to_le_bytes()[..width]);
    out
}

#[test]
fn rejects_manifest_length_overruns() {
    let diagram = sample_diagram();
    let manifest = Manifest::build(&diagram, PRODUCER, Codec::None);
    let bytes = container::encode(&diagram, &manifest, Codec::None).unwrap();

    // +1 byte: total no longer matches the file.
    let bumped = with_header_field(
        &bytes,
        16..20,
        u64::from(u32::from_le_bytes(bytes[16..20].try_into().unwrap())) + 1,
    );
    assert!(matches!(
        container::decode(&bumped),
        Err(IoError::LengthMismatch { .. })
    ));

    // Beyond the limit: rejected before the length even matters.
    let huge = with_header_field(&bytes, 16..20, container::MAX_MANIFEST_BYTES as u64 + 1);
    assert!(matches!(
        container::decode(&huge),
        Err(IoError::ManifestTooLarge { .. })
    ));
}

#[test]
fn rejects_payload_length_overruns() {
    let diagram = sample_diagram();
    let manifest = Manifest::build(&diagram, PRODUCER, Codec::None);
    let bytes = container::encode(&diagram, &manifest, Codec::None).unwrap();

    let stored_len = u64::from_le_bytes(bytes[20..28].try_into().unwrap());
    let bumped = with_header_field(&bytes, 20..28, stored_len + 1);
    assert!(matches!(
        container::decode(&bumped),
        Err(IoError::LengthMismatch { .. })
    ));

    // Uncompressed length beyond the limit is rejected before allocation.
    let huge = with_header_field(&bytes, 28..36, container::MAX_UNCOMPRESSED_BYTES as u64 + 1);
    assert!(matches!(
        container::decode(&huge),
        Err(IoError::PayloadTooLarge { .. })
    ));
}

#[test]
fn rejects_hash_mismatch() {
    let diagram = sample_diagram();
    let manifest = Manifest::build(&diagram, PRODUCER, Codec::None);
    let bytes = container::encode(&diagram, &manifest, Codec::None).unwrap();

    // Flip one payload byte.
    let mut corrupted = bytes.clone();
    let last = corrupted.len() - 1;
    corrupted[last] ^= 0x01;
    match container::decode(&corrupted) {
        Err(IoError::HashMismatch { expected, computed }) => {
            let recorded: [u8; 32] = bytes[36..68].try_into().unwrap();
            assert_eq!(expected, recorded, "expected carries the header hash");
            assert_ne!(computed, recorded);
        }
        other => panic!("expected HashMismatch, got {other:?}"),
    }

    // Flip one hash byte.
    let mut corrupted = bytes.clone();
    corrupted[36] ^= 0x01;
    assert!(matches!(
        container::decode(&corrupted),
        Err(IoError::HashMismatch { .. })
    ));
}

#[test]
fn decodes_the_manifest_without_touching_the_payload() {
    let diagram = sample_diagram();
    let manifest = Manifest::build(&diagram, PRODUCER, Codec::None);
    let bytes = container::encode(&diagram, &manifest, Codec::None).unwrap();
    let preview = container::decode_manifest(&bytes).unwrap();
    assert_eq!(preview, manifest);
}

#[test]
fn rejects_manifests_with_a_foreign_encoding() {
    let diagram = sample_diagram();
    let manifest = Manifest::build(&diagram, PRODUCER, Codec::None);
    let mut tampered = manifest.clone();
    tampered.encoding = "json+v9".to_string();
    let bytes = container::encode(&diagram, &tampered, Codec::None).unwrap();
    match container::decode(&bytes) {
        Err(IoError::UnsupportedEncoding { found, expected }) => {
            assert_eq!(found, "json+v9");
            assert_eq!(expected, "protobuf+diagram.v1");
        }
        other => panic!("expected UnsupportedEncoding, got {other:?}"),
    }
}

#[test]
#[cfg(feature = "zstd-compression")]
fn rejects_zstd_decompression_bomb() {
    // 4 MiB of zeros compresses to ~100 bytes; declare uncompressed_len = 64
    // and assert the bounded reader stops at 65 bytes instead of allocating 4 MiB.
    let bomb = zstd::stream::encode_all(&vec![0_u8; 4 * 1024 * 1024][..], 3).unwrap();
    let diagram = sample_diagram();
    let manifest = Manifest::build(&diagram, PRODUCER, Codec::Zstd);
    let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
    let claimed_uncompressed: u64 = 64;
    let fake_hash = sha256(&[0_u8; 64]);

    let mut bytes = Vec::with_capacity(HEADER_LEN + manifest_bytes.len() + bomb.len());
    bytes.extend_from_slice(&MAGIC);
    bytes.extend_from_slice(&container::CONTAINER_MAJOR.to_le_bytes());
    bytes.extend_from_slice(&container::CONTAINER_MINOR.to_le_bytes());
    bytes.extend_from_slice(&container::CODEC_ZSTD.to_le_bytes());
    bytes.extend_from_slice(&(manifest_bytes.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&(bomb.len() as u64).to_le_bytes());
    bytes.extend_from_slice(&claimed_uncompressed.to_le_bytes());
    bytes.extend_from_slice(&fake_hash);
    bytes.extend_from_slice(&manifest_bytes);
    bytes.extend_from_slice(&bomb);

    match container::decode(&bytes) {
        Err(IoError::PayloadLengthMismatch { expected, actual }) => {
            assert_eq!(expected, 64);
            assert_eq!(
                actual, 65,
                "bounded streaming reader must halt at uncompressed_len + 1"
            );
        }
        other => panic!("expected PayloadLengthMismatch on zstd bomb, got {other:?}"),
    }
}

#[test]
fn rejects_stored_len_u64_max_without_overflow_panic() {
    let diagram = sample_diagram();
    let manifest = Manifest::build(&diagram, PRODUCER, Codec::None);
    let bytes = container::encode(&diagram, &manifest, Codec::None).unwrap();

    for hostile_len in [u64::MAX, u64::MAX - 1, u64::MAX - HEADER_LEN as u64] {
        let hostile = with_header_field(&bytes, 20..28, hostile_len);
        assert!(
            matches!(
                container::decode(&hostile),
                Err(IoError::LengthMismatch { .. })
            ),
            "stored_len={hostile_len} must return LengthMismatch, never panic"
        );
    }
}

#[test]
fn strips_connection_ref_on_portable_container_export() {
    let mut diagram = sample_diagram();
    let source_id = sqlly_diagram_model::SourceId::from(uuid::Uuid::from_u128(0x5000));
    diagram.sources.insert(
        source_id,
        sqlly_diagram_model::SourceDescriptor {
            engine: "postgres".to_string(),
            catalog: "prod_db".to_string(),
            connection_ref: Some("local-prod-connection-secret".to_string()),
            snapshot_fingerprint: [0xAB; 32],
            capabilities: sqlly_diagram_model::SourceCapabilities::default(),
        },
    );

    let manifest = Manifest::build(&diagram, PRODUCER, Codec::None);
    let bytes = container::encode(&diagram, &manifest, Codec::None).unwrap();
    assert!(
        !bytes
            .windows(b"local-prod-connection-secret".len())
            .any(|w| w == b"local-prod-connection-secret"),
        "connection_ref must never appear in portable container bytes"
    );
    let (decoded, _) = container::decode(&bytes).unwrap();
    assert_eq!(decoded.sources[&source_id].connection_ref, None);
    assert_eq!(decoded.sources[&source_id].catalog, "prod_db");
}

#[test]
fn cross_validates_manifest_and_model_invariants_on_decode() {
    let diagram = sample_diagram();

    // 1. Mismatched document_id in manifest.
    let mut bad_id = Manifest::build(&diagram, PRODUCER, Codec::None);
    bad_id.document_id = uuid::Uuid::from_u128(0xDEAD).to_string();
    let bytes = container::encode(&diagram, &bad_id, Codec::None).unwrap();
    assert!(matches!(
        container::decode(&bytes),
        Err(IoError::ManifestMismatch {
            field: "document_id",
            ..
        })
    ));

    // 2. Mismatched document_schema_version in manifest.
    let mut bad_ver = Manifest::build(&diagram, PRODUCER, Codec::None);
    bad_ver.document_schema_version = 99;
    let bytes = container::encode(&diagram, &bad_ver, Codec::None).unwrap();
    assert!(matches!(
        container::decode(&bytes),
        Err(IoError::ManifestMismatch {
            field: "document_schema_version",
            ..
        })
    ));

    // 3. Mismatched feature_flags vs header codec (uncompressed header + zstd manifest flag).
    let mut bad_flags = Manifest::build(&diagram, PRODUCER, Codec::None);
    bad_flags.feature_flags = vec!["zstd".to_string()];
    let bytes = container::encode(&diagram, &bad_flags, Codec::None).unwrap();
    assert!(matches!(
        container::decode(&bytes),
        Err(IoError::ManifestMismatch {
            field: "feature_flags",
            ..
        })
    ));

    // 4. Model-invalid diagram (dangling schema reference on entity) rejected on decode.
    let mut invalid = sample_diagram();
    let bogus_schema = sqlly_diagram_model::SchemaId::from(uuid::Uuid::from_u128(0x9999));
    invalid.entities.values_mut().next().unwrap().schema = bogus_schema;
    let manifest = Manifest::build(&invalid, PRODUCER, Codec::None);
    let bytes = container::encode(&invalid, &manifest, Codec::None).unwrap();
    assert!(matches!(
        container::decode(&bytes),
        Err(IoError::ModelValidation { .. })
    ));
}

proptest! {
    /// Every single-byte mutation inside the fixed header is rejected (or
    /// wrote the same value back). No panic, no decode of corrupt data.
    #[test]
    fn single_byte_header_mutations_are_rejected(
        index in 0usize..HEADER_LEN,
        byte in any::<u8>(),
    ) {
        let diagram = sample_diagram();
        let manifest = Manifest::build(&diagram, PRODUCER, Codec::None);
        let bytes = container::encode(&diagram, &manifest, Codec::None).unwrap();
        let mut mutated = bytes.clone();
        mutated[index] = byte;
        prop_assert!(
            container::decode(&mutated).is_err() || mutated == bytes,
            "header byte {index} -> {byte:#04x} must not decode"
        );
    }

    /// Container and JSON round trips preserve the canonical hash — the one
    /// shared fact every interchange surface must agree on.
    #[test]
    fn container_and_json_round_trips_keep_the_canonical_hash(
        seed in any::<u128>(),
        delta in any::<u128>(),
    ) {
        let diagram = seeded_diagram(seed, delta);
        let manifest = Manifest::build(&diagram, PRODUCER, Codec::None);

        let bytes = container::encode(&diagram, &manifest, Codec::None).unwrap();
        let (decoded, _) = container::decode(&bytes).unwrap();
        prop_assert_eq!(canonical_hash(&diagram), canonical_hash(&decoded));

        let text = sqlly_diagram_io::json::to_pretty_json(&diagram);
        let reloaded = sqlly_diagram_io::json::from_pretty_json(&text).unwrap();
        prop_assert_eq!(canonical_hash(&diagram), canonical_hash(&reloaded));
    }
}
