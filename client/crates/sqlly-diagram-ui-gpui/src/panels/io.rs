//! Import/export actions for the studio's toolbar menus.
//!
//! The io crate is pure and in-memory: functions take and return bytes,
//! strings and model values; file dialogs belong to the app level (Spec §10
//! wiring is the io call, the dialog is the host's). The studio holds the
//! hooks ([`ImportSource`]/[`ExportSink`](crate::panels::ExportSink)) and
//! dispatches through here; this module owns the codec dispatch and the
//! artifact shaping.
//!
//! Import semantics this release: every format decodes into a **fresh**
//! diagram which the studio reports through `StudioEvent::ImportOpened` —
//! the host decides to swap it in as a new document. Merge-into-open is a
//! dialog decision the app level owns (Spec §2 F04: "merge or new
//! diagram"); nothing here mutates the open document implicitly.

use sqlly_diagram_io as io;
use sqlly_diagram_model::{Diagram, Dialect};
use uuid::Uuid;

use super::{ExportArtifact, ExportFormat, ImportPayload};
use crate::panels::ImportFormat;

/// The producer string the native manifest carries.
const PRODUCER: &str = concat!("sqlly-diagram-studio/", env!("CARGO_PKG_VERSION"));

/// The native container's magic; a file starting with it is a package even
/// when the picker suggested another format.
const MAGIC: &[u8] = b"SQLLYDGM";

/// The outcome of one import: the decoded diagram plus how many codec
/// diagnostics (degradations, skipped statements) it reported.
#[derive(Clone, Debug, PartialEq)]
pub struct ImportOutcome {
    /// The decoded document.
    pub diagram: Diagram,
    /// Count of codec diagnostics; the io adapters degrade and report, so a
    /// successful import may still have carried warnings.
    pub diagnostics: usize,
}

impl ImportOutcome {
    /// The diagram, discarding the diagnostic count.
    #[must_use]
    pub fn into_diagram(self) -> Diagram {
        self.diagram
    }
}

/// Decodes an import payload into a diagram, sniffing the native container's
/// magic header before trusting the picker's format.
///
/// # Errors
///
/// `Err(message)` when the codec rejects the bytes: the message is the
/// localized `diagram_studio.panels.io.import_failed` template with the
/// codec's diagnostic filled in, ready for the status bar.
pub fn run_import(
    payload: &ImportPayload,
    requested: ImportFormat,
    fallback_dialect: Dialect,
) -> Result<ImportOutcome, String> {
    if payload.bytes.len() >= MAGIC.len() && &payload.bytes[..MAGIC.len()] == MAGIC {
        let (diagram, _manifest) = io::container::decode(&payload.bytes)
            .map_err(|error| import_failed(&error.to_string()))?;
        return Ok(ImportOutcome {
            diagram,
            diagnostics: 0,
        });
    }
    let text = String::from_utf8(payload.bytes.clone())
        .map_err(|_| import_failed("the file is neither a native container nor UTF-8 text"))?;
    match requested {
        ImportFormat::NativeContainer => Err(import_failed(
            "the file is not a native container (missing SQLLYDGM header)",
        )),
        ImportFormat::Json => {
            let diagram = io::json::from_pretty_json(&text)
                .map_err(|error| import_failed(&error.to_string()))?;
            Ok(ImportOutcome {
                diagram,
                diagnostics: 0,
            })
        }
        ImportFormat::DesignText => {
            let diagram = io::design_text::from_design_text(&text)
                .map_err(|error| import_failed(&error.to_string()))?;
            Ok(ImportOutcome {
                diagram,
                diagnostics: 0,
            })
        }
        ImportFormat::SqlDdl => {
            let name = stem_of(&payload.suggested_name, "sql");
            let import = io::sql::import_ddl(
                &text,
                fallback_dialect,
                fresh_diagram_id(),
                &name,
                &mut io::sql::RandomIds,
                None,
            );
            opened(import.diagram, import.diagnostics.len())
        }
        ImportFormat::Dbml => {
            let name = stem_of(&payload.suggested_name, "dbml");
            let import = io::dbml::import_dbml(
                &text,
                fallback_dialect,
                fresh_diagram_id(),
                &name,
                &mut io::sql::RandomIds,
                None,
            );
            opened(import.diagram, import.diagnostics.len())
        }
        ImportFormat::SmartQueryJson => {
            let name = stem_of(&payload.suggested_name, "json");
            let import = io::smart_query::import_smart_query_json_with_ids(
                &text,
                fallback_dialect,
                fresh_diagram_id(),
                &name,
                &mut io::sql::RandomIds,
            )
            .map_err(|error| import_failed(&error.to_string()))?;
            opened(import.diagram, import.diagnostics.len())
        }
    }
}

/// A file of another kind reads as text without a single table. Opening that
/// would replace the diagram on screen with an empty one.
fn opened(
    diagram: sqlly_diagram_model::Diagram,
    diagnostics: usize,
) -> Result<ImportOutcome, String> {
    if diagram.entities.is_empty() && diagram.custom_types.is_empty() {
        return Err(import_failed("the file has no tables"));
    }
    Ok(ImportOutcome {
        diagram,
        diagnostics,
    })
}

/// Produces the export artifact for `format` from the session's current
/// optimistic document.
///
/// # Errors
///
/// `Err(message)` when the codec fails (e.g. an SVG of an entity with no
/// layout position): the message is the localized
/// `diagram_studio.panels.io.export_failed` template with the codec's
/// diagnostic filled in.
pub fn run_export(
    session: &sqlly_diagram_client::DiagramSession,
    format: ExportFormat,
) -> Result<ExportArtifact, String> {
    let diagram = session.optimistic();
    let stem = artifact_stem(diagram);
    match format {
        ExportFormat::NativeContainer => {
            let manifest = io::Manifest::build(diagram, PRODUCER, io::Codec::None);
            let bytes = io::container::encode(diagram, &manifest, io::Codec::None)
                .map_err(|error| export_failed(&error.to_string()))?;
            Ok(ExportArtifact {
                format,
                suggested_stem: stem,
                bytes,
                is_text: false,
            })
        }
        ExportFormat::Json => {
            let text = io::json::to_pretty_json(diagram);
            Ok(ExportArtifact {
                format,
                suggested_stem: stem,
                bytes: text.into_bytes(),
                is_text: true,
            })
        }
        ExportFormat::DesignText => Ok(ExportArtifact {
            format,
            suggested_stem: stem,
            bytes: io::design_text::to_design_text(diagram).into_bytes(),
            is_text: true,
        }),
        ExportFormat::Svg => {
            let exportable = with_materialized_layout(diagram);
            let options = io::SvgExportOptions::default();
            let text = io::export_svg(&exportable, &options)
                .map_err(|error| export_failed(&error.to_string()))?;
            Ok(ExportArtifact {
                format,
                suggested_stem: stem,
                bytes: text.into_bytes(),
                is_text: true,
            })
        }
        ExportFormat::Png => {
            #[cfg(not(target_arch = "wasm32"))]
            {
                let exportable = with_materialized_layout(diagram);
                let options = io::PngExportOptions::default();
                let bytes = io::export_png(&exportable, &options)
                    .map_err(|error| export_failed(&error.to_string()))?;
                Ok(ExportArtifact {
                    format,
                    suggested_stem: stem,
                    bytes,
                    is_text: false,
                })
            }
            #[cfg(target_arch = "wasm32")]
            {
                Err(export_failed("PNG export is unavailable on WebAssembly"))
            }
        }
        ExportFormat::SqlDdl => {
            let emission = io::sql::emit_ddl(diagram, diagram.dialect);
            Ok(ExportArtifact {
                format,
                suggested_stem: stem,
                bytes: emission.sql.into_bytes(),
                is_text: true,
            })
        }
        ExportFormat::Dbml => {
            let emission = io::dbml::emit_dbml(diagram);
            Ok(ExportArtifact {
                format,
                suggested_stem: stem,
                bytes: emission.dbml.into_bytes(),
                is_text: true,
            })
        }
    }
}

/// A fresh diagram id for imports (Spec §4: the client mints ids).
#[must_use]
pub fn fresh_diagram_id() -> sqlly_diagram_model::DiagramId {
    sqlly_diagram_model::DiagramId::new(Uuid::new_v4())
}

/// Builds a file-safe stem from a diagram name: every character outside
/// `[A-Za-z0-9_-]` (and unicode letters/digits) becomes a dash, and dash
/// runs collapse to one.
#[must_use]
pub fn artifact_stem(diagram: &Diagram) -> String {
    let cleaned: String = diagram
        .name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let collapsed = cleaned
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if collapsed.is_empty() {
        "diagram".to_owned()
    } else {
        collapsed
    }
}

fn stem_of(file_name: &str, extension: &str) -> String {
    file_name
        .trim()
        .strip_suffix(extension)
        .map_or_else(
            || file_name.trim().to_owned(),
            |stem| stem.trim_end_matches('.').to_owned(),
        )
        .trim()
        .to_owned()
}

fn with_materialized_layout(diagram: &Diagram) -> Diagram {
    let mut copy = diagram.clone();
    let empty_drag = std::collections::BTreeMap::new();
    for &entity_id in diagram.entities.keys() {
        if let Some(rect) = sqlly_diagram_scene::card_rect(diagram, entity_id, &empty_drag) {
            copy.layout
                .positions
                .entry(entity_id)
                .or_insert_with(|| sqlly_diagram_scene::model_point(rect.origin));
            copy.layout
                .sizes
                .entry(entity_id)
                .or_insert_with(|| sqlly_diagram_scene::model_size(rect.size));
        }
    }
    copy
}

fn export_failed(detail: &str) -> String {
    crate::panels::fmt(
        "diagram_studio.panels.io.export_failed",
        &[("error", detail)],
    )
}

fn import_failed(detail: &str) -> String {
    crate::panels::fmt(
        "diagram_studio.panels.io.import_failed",
        &[("error", detail)],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_diagram_client::{DiagramSession, SessionConfig};
    use sqlly_diagram_model::{ActorId, DiagramId, EntityId, LogicalPx, Point};
    use sqlly_diagram_protocol::wire;

    fn minimal_diagram() -> Diagram {
        let mut diagram = Diagram::new(
            DiagramId::new(Uuid::from_u128(1)),
            "Round trip",
            Dialect::Postgres,
        );
        diagram.layout.positions.insert(
            EntityId::new(Uuid::from_u128(2)),
            Point {
                x: LogicalPx(0),
                y: LogicalPx(0),
            },
        );
        diagram
    }

    fn open_session(diagram: &Diagram) -> DiagramSession {
        let mut session = DiagramSession::new(
            ActorId::new(Uuid::from_u128(9)),
            "tester",
            Box::new(sqlly_diagram_client::engine_api::Reducer),
            SessionConfig::default(),
        );
        let _request = session.connect_request(diagram.id);
        session
            .open_room(wire::OpenRoomResponse {
                session_id: Uuid::from_u128(500).as_bytes().to_vec(),
                revision: 0,
                protocol_minor: sqlly_diagram_protocol::PROTOCOL_MINOR,
                snapshot_required: true,
                capability_mask: DiagramSession::requested_capabilities(),
                role: wire::SessionRole::Editor as i32,
                color_rgba: 0xE548_4DFF,
            })
            .expect("opens");
        let document = wire::Document::try_from(diagram).expect("encodes");
        let bytes = {
            use prost::Message as _;
            document.encode_to_vec()
        };
        session
            .apply_snapshot(&wire::SnapshotResponse {
                revision: 0,
                sha256: sqlly_diagram_client::session::sha256(&bytes).to_vec(),
                payload: Some(wire::snapshot_response::Payload::Document(bytes)),
            })
            .expect("snapshot applies");
        session
    }

    #[test]
    fn a_file_of_another_kind_opens_nothing() {
        for (name, bytes) in [
            ("notes.txt", b"Buy milk, call the bank.".as_slice()),
            ("picture.png", b"\x89PNG\r\n\x1a\n\xff\xfe".as_slice()),
            ("empty.sql", b"".as_slice()),
        ] {
            for format in [
                ImportFormat::NativeContainer,
                ImportFormat::Json,
                ImportFormat::DesignText,
                ImportFormat::SqlDdl,
                ImportFormat::Dbml,
                ImportFormat::SmartQueryJson,
            ] {
                let payload = ImportPayload {
                    bytes: bytes.to_vec(),
                    suggested_name: name.to_owned(),
                };
                let answer = run_import(&payload, format, Dialect::Postgres);
                assert!(answer.is_err(), "{name} as {format:?}");
            }
        }
    }

    #[test]
    fn stem_is_file_safe() {
        let mut diagram = minimal_diagram();
        diagram.name = "My Model/2.0".to_owned();
        assert_eq!(artifact_stem(&diagram), "My-Model-2-0");
        diagram.name = "///".to_owned();
        assert_eq!(artifact_stem(&diagram), "diagram");
    }

    #[test]
    fn json_export_round_trips_through_import() {
        let diagram = minimal_diagram();
        let session = open_session(&diagram);
        let artifact = run_export(&session, ExportFormat::Json).expect("exports");
        assert!(artifact.is_text);

        let payload = ImportPayload {
            bytes: artifact.bytes,
            suggested_name: "Round trip".to_owned(),
        };
        let imported = run_import(&payload, ImportFormat::Json, Dialect::Postgres)
            .expect("imports")
            .into_diagram();
        assert_eq!(imported.name, "Round trip");
        assert_eq!(imported.dialect, Dialect::Postgres);
    }

    #[test]
    fn native_container_sniffs_the_magic() {
        let diagram = minimal_diagram();
        let session = open_session(&diagram);
        let artifact = run_export(&session, ExportFormat::NativeContainer).expect("exports");

        let payload = ImportPayload {
            bytes: artifact.bytes,
            suggested_name: "Round trip".to_owned(),
        };
        // Even when the picker asked for JSON, the container header wins.
        let imported = run_import(&payload, ImportFormat::Json, Dialect::Postgres)
            .expect("imports")
            .into_diagram();
        assert_eq!(imported.id, diagram.id);
    }

    #[test]
    fn ddl_import_builds_a_fresh_diagram() {
        let payload = ImportPayload {
            bytes: b"CREATE TABLE users (id integer primary key);".to_vec(),
            suggested_name: "import.sql".to_owned(),
        };
        let imported = run_import(&payload, ImportFormat::SqlDdl, Dialect::Postgres)
            .expect("imports")
            .into_diagram();
        assert_eq!(imported.entities.len(), 1);
        assert_eq!(imported.name, "import", "the stem names the document");
    }

    #[test]
    fn garbage_fails_with_a_localized_message() {
        let payload = ImportPayload {
            bytes: b"not a diagram at all".to_vec(),
            suggested_name: "junk".to_owned(),
        };
        let error = run_import(&payload, ImportFormat::NativeContainer, Dialect::Postgres)
            .expect_err("container import of garbage fails");
        assert!(error.starts_with("Import failed:"), "{error}");
    }

    #[test]
    fn dbml_import_builds_a_fresh_diagram() {
        let payload = ImportPayload {
            bytes: b"Table users {\n  id integer\n}".to_vec(),
            suggested_name: "import.dbml".to_owned(),
        };
        let imported = run_import(&payload, ImportFormat::Dbml, Dialect::Postgres)
            .expect("imports")
            .into_diagram();
        assert_eq!(imported.entities.len(), 1);
    }
}
