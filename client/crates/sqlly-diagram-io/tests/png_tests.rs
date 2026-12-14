#![cfg(feature = "png-export")]
//! Native PNG export tests: signature, dimensions at 1x/2x/4x, selection-only
//! export, ImageTooLarge enforcement, and determinism.

use std::collections::{BTreeMap, BTreeSet};

use sqlly_diagram_io::{IoError, PngExportOptions, PngScale, SvgExportOptions, export_png};
use sqlly_diagram_model::{
    Column, Diagram, DiagramId, Dialect, Entity, EntityId, EntityKind, LogicalPx, Point, Rgba8,
    Schema, Size,
};

const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

fn png_dimensions(bytes: &[u8]) -> (u32, u32) {
    assert!(bytes.len() >= 24, "PNG too short ({} bytes)", bytes.len());
    assert_eq!(&bytes[0..8], PNG_SIGNATURE, "missing PNG signature");
    assert_eq!(&bytes[12..16], b"IHDR", "first chunk must be IHDR");
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    (width, height)
}

fn two_table_diagram() -> (Diagram, EntityId, EntityId) {
    let mut diagram = Diagram::new(
        DiagramId::from(uuid::Uuid::from_u128(0xAA01)),
        "PNG Test",
        Dialect::Postgres,
    );
    let schema_id = sqlly_diagram_model::SchemaId::from(uuid::Uuid::from_u128(0xAA02));
    diagram.schemas.insert(
        schema_id,
        Schema {
            id: schema_id,
            source: None,
            name: "public".to_string(),
            comment: None,
            comparison: sqlly_diagram_model::NameComparison::CaseSensitive,
        },
    );

    let a_id = EntityId::from(uuid::Uuid::from_u128(0xAA10));
    let b_id = EntityId::from(uuid::Uuid::from_u128(0xAA11));
    let col_id = sqlly_diagram_model::ColumnId::from(uuid::Uuid::from_u128(0xAA20));

    let mut a_cols = BTreeMap::new();
    a_cols.insert(
        col_id,
        Column {
            id: col_id,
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

    diagram.entities.insert(
        a_id,
        Entity {
            id: a_id,
            schema: schema_id,
            kind: EntityKind::Table,
            name: "users".to_string(),
            columns: vec![col_id],
            column_data: a_cols,
            constraints: BTreeMap::new(),
            indexes: BTreeMap::new(),
            comment: None,
            definition: None,
            source_identity: None,
        },
    );
    diagram.entities.insert(
        b_id,
        Entity {
            id: b_id,
            schema: schema_id,
            kind: EntityKind::Table,
            name: "orders".to_string(),
            columns: Vec::new(),
            column_data: BTreeMap::new(),
            constraints: BTreeMap::new(),
            indexes: BTreeMap::new(),
            comment: None,
            definition: None,
            source_identity: None,
        },
    );

    diagram.layout.positions.insert(
        a_id,
        Point {
            x: LogicalPx(0),
            y: LogicalPx(0),
        },
    );
    diagram.layout.positions.insert(
        b_id,
        Point {
            x: LogicalPx(300 * 16),
            y: LogicalPx(0),
        },
    );
    let size = Size {
        w: LogicalPx(160 * 16),
        h: LogicalPx(80 * 16),
    };
    diagram.layout.sizes.insert(a_id, size);
    diagram.layout.sizes.insert(b_id, size);

    (diagram, a_id, b_id)
}

#[test]
fn png_export_valid_signature_and_scaled_dimensions() {
    let (diagram, _, _) = two_table_diagram();

    let x1 = export_png(
        &diagram,
        &PngExportOptions {
            scale: PngScale::X1,
            svg: SvgExportOptions {
                background: Some(Rgba8::new(255, 255, 255, 255)),
                ..SvgExportOptions::default()
            },
            ..PngExportOptions::default()
        },
    )
    .expect("1x PNG");
    let (w1, h1) = png_dimensions(&x1);
    assert!(w1 > 0 && h1 > 0);

    let x2 = export_png(
        &diagram,
        &PngExportOptions {
            scale: PngScale::X2,
            ..PngExportOptions::default()
        },
    )
    .expect("2x PNG");
    let (w2, h2) = png_dimensions(&x2);
    assert_eq!((w2, h2), (w1 * 2, h1 * 2));

    let x4 = export_png(
        &diagram,
        &PngExportOptions {
            scale: PngScale::X4,
            ..PngExportOptions::default()
        },
    )
    .expect("4x PNG");
    let (w4, h4) = png_dimensions(&x4);
    assert_eq!((w4, h4), (w1 * 4, h1 * 4));
}

#[test]
fn png_export_selection_only_crops_to_selected_entities() {
    let (diagram, a_id, _) = two_table_diagram();

    let full = export_png(&diagram, &PngExportOptions::default()).expect("full PNG");
    let (full_w, _) = png_dimensions(&full);

    let mut sel = BTreeSet::new();
    sel.insert(a_id);
    let selected = export_png(
        &diagram,
        &PngExportOptions {
            svg: SvgExportOptions {
                selection: Some(sel),
                ..SvgExportOptions::default()
            },
            ..PngExportOptions::default()
        },
    )
    .expect("selection PNG");
    let (sel_w, sel_h) = png_dimensions(&selected);
    assert!(sel_w > 0 && sel_h > 0);
    assert!(
        sel_w < full_w,
        "selection width {sel_w} should be smaller than full width {full_w}"
    );
}

#[test]
fn png_export_enforces_dimension_and_pixel_limits() {
    let (diagram, _, _) = two_table_diagram();

    let err = export_png(
        &diagram,
        &PngExportOptions {
            max_dimension: 100,
            ..PngExportOptions::default()
        },
    )
    .expect_err("should reject over max_dimension");
    assert!(matches!(
        err,
        IoError::ImageTooLarge {
            max_dimension: 100,
            ..
        }
    ));

    let err = export_png(
        &diagram,
        &PngExportOptions {
            max_pixels: 1_000,
            ..PngExportOptions::default()
        },
    )
    .expect_err("should reject over max_pixels");
    assert!(matches!(
        err,
        IoError::ImageTooLarge {
            max_pixels: 1_000,
            ..
        }
    ));
}

#[test]
fn png_export_empty_diagram_fails_cleanly_without_panicking() {
    let empty = Diagram::new(
        DiagramId::from(uuid::Uuid::from_u128(0xAA99)),
        "Empty",
        Dialect::Postgres,
    );
    let err = export_png(&empty, &PngExportOptions::default())
        .expect_err("empty diagram has zero drawable area");
    assert!(matches!(err, IoError::PngRender { .. }));
}

#[test]
fn png_export_is_deterministic() {
    let (diagram, _, _) = two_table_diagram();
    let a = export_png(&diagram, &PngExportOptions::default()).expect("first");
    let b = export_png(&diagram, &PngExportOptions::default()).expect("second");
    assert_eq!(a, b);
}
