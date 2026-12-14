//! The result of an import: normalized objects, snapshot fingerprint and
//! diagnostics with line/object provenance.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::dto::{ImportedCustomType, ImportedPlaceholder, ImportedTable, ImportedView};
use crate::scope::CatalogRef;

/// Stack-buffered writer feeding serialized JSON bytes straight into SHA-256
/// without allocating an intermediate `Vec<u8>`.
struct Sha256Writer {
    hasher: Sha256,
    buf: [u8; 4096],
    pos: usize,
}

impl Sha256Writer {
    fn new() -> Self {
        Self {
            hasher: Sha256::new(),
            buf: [0u8; 4096],
            pos: 0,
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        if self.pos > 0 {
            self.hasher.update(&self.buf[..self.pos]);
            self.pos = 0;
        }
        self.hasher.finalize().into()
    }
}

impl std::io::Write for Sha256Writer {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if data.len() >= self.buf.len() - self.pos {
            if self.pos > 0 {
                self.hasher.update(&self.buf[..self.pos]);
                self.pos = 0;
            }
            if data.len() >= self.buf.len() {
                self.hasher.update(data);
                return Ok(data.len());
            }
        }
        let end = self.pos + data.len();
        self.buf[self.pos..end].copy_from_slice(data);
        self.pos = end;
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if self.pos > 0 {
            self.hasher.update(&self.buf[..self.pos]);
            self.pos = 0;
        }
        Ok(())
    }
}

/// SHA-256 over the canonical JSON encoding of `value` — the fingerprint
/// form shared by per-object provenance and the snapshot fingerprint.
///
/// Deterministic because the DTO vectors are sorted before hashing (see
/// [`ImportResult::new`]) and struct field order is fixed; no floats, no
/// maps with arbitrary order.
#[must_use]
pub fn fingerprint_value(value: &impl Serialize) -> [u8; 32] {
    let mut writer = Sha256Writer::new();
    if serde_json::to_writer(&mut writer, value).is_err() {
        return Sha256::digest([]).into();
    }
    writer.finalize()
}

/// Severity of an import or refresh diagnostic.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticSeverity {
    /// Worth showing, not a problem (e.g. "renamed via user mapping").
    Info,
    /// The import degraded: partial metadata, boundary omissions.
    Warning,
    /// Something the user must decide about (e.g. unusable constraint).
    Error,
}

/// One diagnostic from an import or a refresh, with line/object
/// provenance per Spec §8.
///
/// `code` is a stable machine-readable string; the doc comments on the
/// constructors list the codes this crate emits. Providers emit their own
/// codes for engine-specific findings.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ImportDiagnostic {
    /// How serious this is.
    pub severity: DiagnosticSeverity,
    /// Stable machine-readable code (e.g. `"boundary-denied"`).
    pub code: String,
    /// Human-readable explanation.
    pub message: String,
    /// Qualified name of the object the diagnostic is about — object
    /// provenance.
    pub object: Option<String>,
    /// 1-based line in the DDL/definition text, when the finding came from
    /// parsed text — line provenance.
    pub line: Option<u32>,
}

impl ImportDiagnostic {
    /// Builds a diagnostic; see the `with_*` constructors for the codes
    /// this crate defines.
    #[must_use]
    pub fn new(
        severity: DiagnosticSeverity,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            severity,
            code: code.into(),
            message: message.into(),
            object: None,
            line: None,
        }
    }

    /// Attaches the qualified object name (object provenance).
    #[must_use]
    pub fn about(mut self, object: impl Into<String>) -> Self {
        self.object = Some(object.into());
        self
    }

    /// Attaches a 1-based DDL line (line provenance).
    #[must_use]
    pub const fn at_line(mut self, line: u32) -> Self {
        self.line = Some(line);
        self
    }

    /// `Warning` — the referenced object's kind is denied by the boundary
    /// rules and was not fetched. Code: `"boundary-denied"`.
    #[must_use]
    pub fn boundary_denied(kind: &str, object: impl Into<String>) -> Self {
        Self::new(
            DiagnosticSeverity::Warning,
            "boundary-denied",
            format!("{kind} is denied by the boundary rules and was not imported"),
        )
        .about(object)
    }

    /// `Warning` — an out-of-scope reference was omitted per
    /// [`crate::BoundaryPolicy::Omit`]. Code: `"boundary-omitted"`.
    #[must_use]
    pub fn boundary_omitted(object: impl Into<String>) -> Self {
        Self::new(
            DiagnosticSeverity::Warning,
            "boundary-omitted",
            "referenced object is outside the import scope and the boundary policy omits it",
        )
        .about(object)
    }

    /// `Info` — expansion hit the request's cap; further hops became
    /// placeholders. Code: `"boundary-capped"`.
    #[must_use]
    pub fn boundary_capped(object: impl Into<String>) -> Self {
        Self::new(
            DiagnosticSeverity::Info,
            "boundary-capped",
            "boundary expansion reached its cap; deeper references became placeholders",
        )
        .about(object)
    }

    /// `Warning` — metadata the request asked for could not be read
    /// because of permissions. Code: `"permission-denied"`. Distinct from
    /// a genuinely absent constraint list (Spec §8 step 4).
    #[must_use]
    pub fn permission_denied(area: &str, object: impl Into<String>) -> Self {
        Self::new(
            DiagnosticSeverity::Warning,
            "permission-denied",
            format!("{area} could not be read: permission denied"),
        )
        .about(object)
    }

    /// `Warning` — the native adapter mapped a record whose source is
    /// missing metadata the DTO needs. Code: `"adapter-gap"`.
    #[must_use]
    pub fn adapter_gap(message: impl Into<String>, object: impl Into<String>) -> Self {
        Self::new(DiagnosticSeverity::Warning, "adapter-gap", message).about(object)
    }
}

/// The diagnostics of one import, kept sorted so the same findings always
/// render in the same order.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ImportDiagnostics {
    /// The entries, sorted by severity, code, object, line, message.
    pub entries: Vec<ImportDiagnostic>,
}

impl ImportDiagnostics {
    /// Adds an entry (order is normalized again by [`ImportResult::new`]).
    pub fn push(&mut self, diagnostic: ImportDiagnostic) {
        self.entries.push(diagnostic);
    }

    /// Adds every entry of `other`.
    pub fn extend_from(&mut self, other: &ImportDiagnostics) {
        self.entries.extend(other.entries.iter().cloned());
    }

    /// Normalizes ordering and drops exact duplicates.
    pub fn normalize(&mut self) {
        self.entries.sort();
        self.entries.dedup();
    }

    /// True when nothing was recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// How many entries are recorded.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Number of `Error`-severity entries.
    #[must_use]
    pub fn error_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.severity == DiagnosticSeverity::Error)
            .count()
    }
}

/// Everything one import produced, in deterministic order, with the
/// snapshot fingerprint the refresh comparison keys off.
///
/// Built through [`ImportResult::new`], which sorts every vector, normalizes
/// diagnostics and computes the fingerprint — providers never hand-roll
/// that.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportResult {
    /// The catalog this result came from.
    pub source: CatalogRef,
    /// Fingerprint of the whole imported snapshot (SHA-256 over the
    /// canonical encoding of everything below). Stored as the import
    /// baseline for the three-way refresh merge.
    pub snapshot_fingerprint: [u8; 32],
    /// Imported base tables, sorted by qualified name.
    pub tables: Vec<ImportedTable>,
    /// Imported views/materialized views, sorted by qualified name.
    pub views: Vec<ImportedView>,
    /// Imported user-defined types, sorted by qualified name.
    pub custom_types: Vec<ImportedCustomType>,
    /// Referenced-but-not-imported objects, per the boundary policy,
    /// sorted by qualified name.
    pub placeholders: Vec<ImportedPlaceholder>,
    /// Diagnostics with line/object provenance.
    pub diagnostics: ImportDiagnostics,
}

impl ImportResult {
    /// Assembles a result: sorts vectors deterministically, normalizes
    /// diagnostics and computes the snapshot fingerprint over the sorted
    /// content (so equal imports always fingerprint equal).
    #[must_use]
    pub fn new(
        source: CatalogRef,
        mut tables: Vec<ImportedTable>,
        mut views: Vec<ImportedView>,
        mut custom_types: Vec<ImportedCustomType>,
        mut placeholders: Vec<ImportedPlaceholder>,
        mut diagnostics: ImportDiagnostics,
    ) -> Self {
        tables.sort_by(|a, b| a.schema.cmp(&b.schema).then_with(|| a.name.cmp(&b.name)));
        views.sort_by(|a, b| a.schema.cmp(&b.schema).then_with(|| a.name.cmp(&b.name)));
        custom_types.sort_by(|a, b| a.schema.cmp(&b.schema).then_with(|| a.name.cmp(&b.name)));
        placeholders.sort_by(|a, b| a.schema.cmp(&b.schema).then_with(|| a.name.cmp(&b.name)));
        diagnostics.normalize();

        let snapshot_fingerprint;
        {
            let fingerprint_input = SnapshotFingerprintInput {
                source: &source,
                tables: &tables,
                views: &views,
                custom_types: &custom_types,
                placeholders: &placeholders,
                diagnostics: &diagnostics,
            };
            snapshot_fingerprint = fingerprint_value(&fingerprint_input);
        }
        Self {
            source,
            snapshot_fingerprint,
            tables,
            views,
            custom_types,
            placeholders,
            diagnostics,
        }
    }

    /// True when nothing was imported and no diagnostic was raised.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
            && self.views.is_empty()
            && self.custom_types.is_empty()
            && self.placeholders.is_empty()
            && self.diagnostics.is_empty()
    }
}

#[derive(Serialize)]
struct SnapshotFingerprintInput<'a> {
    source: &'a CatalogRef,
    tables: &'a [ImportedTable],
    views: &'a [ImportedView],
    custom_types: &'a [ImportedCustomType],
    placeholders: &'a [ImportedPlaceholder],
    diagnostics: &'a ImportDiagnostics,
}
