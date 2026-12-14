//! The `.sqllydiagram` v1 container (Spec §11): a single portable binary
//! file built from three parts:
//!
//! ```text
//! offset  size  field
//!      0     8  magic "SQLLYDGM"
//!      8     2  u16 LE container major version (1)
//!     10     2  u16 LE container minor version (0)
//!     12     4  u32 LE flags (codec: 0 none, 1 zstd)
//!     16     4  u32 LE manifest byte length (uncompressed)
//!     20     8  u64 LE stored payload length (compressed form)
//!     28     8  u64 LE uncompressed payload length
//!     36    32  SHA-256 of the uncompressed payload
//!     68   ...  manifest bytes (UTF-8 JSON, never compressed)
//!    ...   ...  payload bytes (codec per flags)
//! ```
//!
//! The fixed header is exactly [`HEADER_LEN`] = 68 bytes. The payload is the
//! deterministic Protobuf wire `Document` (`sqlly-diagram-protocol`, Spec
//! §11: "payload is deterministic Protobuf document snapshot with stable
//! ordering"), converted with the protocol crate's total `TryFrom`
//! conversions; the manifest carries document id, name, dialect, document
//! schema version, producer version, encoding and feature flags — never
//! connection references, tokens, personal viewport or session identity.
//!
//! # Untrusted input
//!
//! `decode` validates everything before allocating from attacker-controlled
//! lengths: magic, version, codec flags, declared lengths (against
//! [`MAX_MANIFEST_BYTES`] / [`MAX_UNCOMPRESSED_BYTES`]) and the exact total
//! length are all checked while the file is still a borrowed slice. The only
//! allocation before the hash check is the bounded decompressed payload, and
//! the hash is verified before the protobuf payload is decoded or any model
//! value is constructed. Hash checks are corruption detection, not
//! authentication (Spec §11).
//!
//! # Compression
//!
//! zstd is wired behind the default-off `zstd-compression` cargo feature
//! (zstd does not build for `wasm32-unknown-unknown`; see
//! `docs/diagram-studio/dependency-review.md`). A container carrying the
//! zstd flag decodes to [`IoError::ZstdUnavailable`] on a feature-off build —
//! never a silent passthrough — and `Codec::Zstd` fails the same way on
//! encode. The manifest is never compressed.

use std::borrow::Cow;

use prost::Message as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlly_diagram_model::{Diagram, Dialect, FORMAT_VERSION};
use sqlly_diagram_protocol::wire;

use crate::IoError;
use crate::migrations::{
    MigrationOutcome, MigrationRegistry, migrate_document_value_with_registry,
};

/// The eight magic bytes every `.sqllydiagram` file starts with.
pub const MAGIC: [u8; 8] = *b"SQLLYDGM";

/// Container major version this crate writes; other majors are rejected.
pub const CONTAINER_MAJOR: u16 = 1;

/// Container minor version this crate writes; smaller minors are accepted,
/// larger ones rejected (additive-change policy).
pub const CONTAINER_MINOR: u16 = 0;

/// The fixed header length in bytes: 8 + 2 + 2 + 4 + 4 + 8 + 8 + 32.
pub const HEADER_LEN: usize = 68;

/// Codec flag: payload stored uncompressed.
pub const CODEC_NONE: u32 = 0;

/// Codec flag: payload stored zstd-compressed (needs the
/// `zstd-compression` feature to decode).
pub const CODEC_ZSTD: u32 = 1;

/// Maximum manifest size accepted on read (and enforceable on write): the
/// manifest is a handful of short fields.
pub const MAX_MANIFEST_BYTES: usize = 1024 * 1024;

/// Maximum uncompressed payload size accepted on read: diagrams are bounded
/// documents, and the limit is enforced before any decompression buffer is
/// allocated.
pub const MAX_UNCOMPRESSED_BYTES: usize = 256 * 1024 * 1024;

/// The payload encoding this build writes; a manifest naming anything else
/// is rejected on read with a clear error.
pub const PAYLOAD_ENCODING: &str = "protobuf+diagram.v1";

/// Zstd compression level used on encode; a fixed level keeps output
/// byte-deterministic for a fixed zstd build.
#[cfg(feature = "zstd-compression")]
const ZSTD_LEVEL: i32 = 3;

/// Whether this build can decode (and encode) the zstd codec.
const ZSTD_ENABLED: bool = cfg!(feature = "zstd-compression");

/// The payload codec a container stores its document with.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Codec {
    /// Stored as-is.
    None,
    /// Stored zstd-compressed; requires the `zstd-compression` feature.
    Zstd,
}

impl Codec {
    const fn flag(self) -> u32 {
        match self {
            Codec::None => CODEC_NONE,
            Codec::Zstd => CODEC_ZSTD,
        }
    }

    fn from_flag(flags: u32) -> Result<Self, IoError> {
        match flags {
            CODEC_NONE => Ok(Codec::None),
            CODEC_ZSTD => Ok(Codec::Zstd),
            other => Err(IoError::UnknownFlags { flags: other }),
        }
    }

    fn check_feature(self) -> Result<(), IoError> {
        if self == Codec::Zstd && !ZSTD_ENABLED {
            return Err(IoError::ZstdUnavailable);
        }
        Ok(())
    }
}

/// The uncompressed, human-readable manifest that ships with every container
/// (Spec §11): document identity for fast previews without touching the
/// payload. Serialized as compact UTF-8 JSON; unknown fields from a newer
/// minor are tolerated on read, every known field is required.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    /// The diagram's id, hyphenated UUID text.
    pub document_id: String,
    /// The diagram's name.
    pub name: String,
    /// The diagram's dialect, in its serde (snake_case) form.
    pub dialect: String,
    /// The document schema version the payload was encoded from
    /// (`Diagram::format_version`).
    pub document_schema_version: u32,
    /// The producing build's version string.
    pub producer_version: String,
    /// The payload encoding; this build writes [`PAYLOAD_ENCODING`].
    pub encoding: String,
    /// Codecs/features applied to the payload, sorted; empty for the
    /// uncompressed codec.
    #[serde(default)]
    pub feature_flags: Vec<String>,
}

impl Manifest {
    /// Builds the manifest for `diagram` as this crate would write it.
    #[must_use]
    pub fn build(diagram: &Diagram, producer_version: &str, codec: Codec) -> Self {
        let dialect = match diagram.dialect {
            Dialect::SqlServer => "sql_server",
            Dialect::Postgres => "postgres",
            Dialect::MySql => "my_sql",
            Dialect::MariaDb => "maria_db",
            Dialect::Sqlite => "sqlite",
            Dialect::CockroachDb => "cockroach_db",
            Dialect::ClickHouse => "click_house",
        };
        let feature_flags = match codec {
            Codec::None => Vec::new(),
            Codec::Zstd => vec!["zstd".to_string()],
        };
        Self {
            document_id: diagram.id.to_string(),
            name: diagram.name.clone(),
            dialect: dialect.to_string(),
            document_schema_version: diagram.format_version,
            producer_version: producer_version.to_string(),
            encoding: PAYLOAD_ENCODING.to_string(),
            feature_flags,
        }
    }
}

/// The header's validated fields, everything `decode` needs after the
/// checks that keep untrusted lengths from sizing allocations.
struct Header {
    codec: Codec,
    manifest_len: u64,
    uncompressed_len: u64,
    hash: [u8; 32],
}

/// Encodes `diagram` into a complete `.sqllydiagram` byte stream.
///
/// The manifest is written exactly as provided — build it with
/// [`Manifest::build`] unless you have a reason not to. `Codec::Zstd`
/// requires the `zstd-compression` feature and fails with
/// [`IoError::ZstdUnavailable`] otherwise.
pub fn encode(diagram: &Diagram, manifest: &Manifest, codec: Codec) -> Result<Vec<u8>, IoError> {
    codec.check_feature()?;

    // Portable exports never carry local connection references (Spec §§4, 8, 11).
    let portable = crate::portable_diagram_cow(diagram);
    let wire_document =
        wire::Document::try_from(portable.as_ref()).map_err(|e| IoError::PayloadInvalid {
            message: e.to_string(),
        })?;
    let uncompressed = wire_document.encode_to_vec();
    if uncompressed.len() as u64 > MAX_UNCOMPRESSED_BYTES as u64 {
        return Err(IoError::PayloadTooLarge {
            len: uncompressed.len() as u64,
            max: MAX_UNCOMPRESSED_BYTES,
        });
    }
    let hash: [u8; 32] = Sha256::digest(&uncompressed).into();

    let manifest_bytes = serde_json::to_vec(manifest).map_err(|e| IoError::ManifestJson {
        line: e.line(),
        column: e.column(),
        message: e.to_string(),
    })?;
    let manifest_len =
        u32::try_from(manifest_bytes.len()).map_err(|_| IoError::ManifestTooLarge {
            len: manifest_bytes.len() as u64,
            max: MAX_MANIFEST_BYTES,
        })?;
    if manifest_len > MAX_MANIFEST_BYTES as u32 {
        return Err(IoError::ManifestTooLarge {
            len: u64::from(manifest_len),
            max: MAX_MANIFEST_BYTES,
        });
    }

    let stored = compress(&uncompressed, codec)?;

    let mut out = Vec::with_capacity(HEADER_LEN + manifest_bytes.len() + stored.len());
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&CONTAINER_MAJOR.to_le_bytes());
    out.extend_from_slice(&CONTAINER_MINOR.to_le_bytes());
    out.extend_from_slice(&codec.flag().to_le_bytes());
    out.extend_from_slice(&manifest_len.to_le_bytes());
    out.extend_from_slice(&(stored.len() as u64).to_le_bytes());
    out.extend_from_slice(&(uncompressed.len() as u64).to_le_bytes());
    out.extend_from_slice(&hash);
    out.extend_from_slice(&manifest_bytes);
    out.extend_from_slice(&stored);
    Ok(out)
}

/// Applies `codec` to the uncompressed payload (zero-copy borrow for `Codec::None`).
fn compress(uncompressed: &[u8], codec: Codec) -> Result<Cow<'_, [u8]>, IoError> {
    match codec {
        Codec::None => Ok(Cow::Borrowed(uncompressed)),
        Codec::Zstd => {
            #[cfg(feature = "zstd-compression")]
            {
                use std::io::Write as _;
                let mut out = Vec::with_capacity((uncompressed.len() / 4).clamp(256, 256 * 1024));
                let mut encoder =
                    zstd::stream::write::Encoder::new(&mut out, ZSTD_LEVEL).map_err(|e| {
                        IoError::Compression {
                            message: e.to_string(),
                        }
                    })?;
                encoder
                    .write_all(uncompressed)
                    .map_err(|e| IoError::Compression {
                        message: e.to_string(),
                    })?;
                encoder.finish().map_err(|e| IoError::Compression {
                    message: e.to_string(),
                })?;
                Ok(Cow::Owned(out))
            }
            #[cfg(not(feature = "zstd-compression"))]
            // Checked before this point; kept total so no arm panics.
            Err(IoError::ZstdUnavailable)
        }
    }
}

/// Decodes a `.sqllydiagram` container into its diagram and manifest.
///
/// Every length, version and hash is validated before the payload is
/// decoded (see the module docs); manifest metadata is cross-checked against
/// both header flags and the decoded document, sequential schema migrations
/// are run when needed, and the final diagram is validated against every
/// canonical model invariant.
pub fn decode(bytes: &[u8]) -> Result<(Diagram, Manifest), IoError> {
    let registry = MigrationRegistry::default_registry();
    let (diagram, manifest, _migration) = decode_with_migrations(bytes, &registry)?;
    Ok((diagram, manifest))
}

/// Decodes a `.sqllydiagram` container using an explicit [`MigrationRegistry`]
/// and returns the [`MigrationOutcome`] metadata alongside the diagram and
/// manifest (Spec §11).
pub fn decode_with_migrations(
    bytes: &[u8],
    registry: &MigrationRegistry,
) -> Result<(Diagram, Manifest, MigrationOutcome), IoError> {
    let header = read_header(bytes)?;
    header.codec.check_feature()?;

    let manifest_bytes = &bytes[HEADER_LEN..HEADER_LEN + header.manifest_len as usize];
    let manifest = parse_manifest(manifest_bytes)?;
    if manifest.encoding != PAYLOAD_ENCODING {
        return Err(IoError::UnsupportedEncoding {
            found: manifest.encoding.clone(),
            expected: PAYLOAD_ENCODING.to_string(),
        });
    }

    let stored = &bytes[HEADER_LEN + header.manifest_len as usize..];
    let uncompressed = decompress(stored, header.uncompressed_len, header.codec)?;
    verify_hash(&uncompressed, &header.hash)?;

    validate_manifest_codec_flags(&manifest, header.codec)?;

    let document =
        wire::Document::decode(uncompressed.as_ref()).map_err(|e| IoError::PayloadDecode {
            message: e.to_string(),
        })?;
    let mut diagram = Diagram::try_from(document).map_err(|e| IoError::PayloadInvalid {
        message: e.to_string(),
    })?;

    let mut uuid_buf = [0u8; 36];
    let diagram_id_str: &str = diagram
        .id
        .as_uuid()
        .hyphenated()
        .encode_lower(&mut uuid_buf);
    if manifest.document_id != diagram_id_str {
        return Err(IoError::ManifestMismatch {
            field: "document_id",
            manifest: manifest.document_id.clone(),
            payload: diagram_id_str.to_owned(),
        });
    }
    if manifest.document_schema_version != diagram.format_version {
        return Err(IoError::ManifestMismatch {
            field: "document_schema_version",
            manifest: manifest.document_schema_version.to_string(),
            payload: diagram.format_version.to_string(),
        });
    }

    let migration = if diagram.format_version == FORMAT_VERSION {
        MigrationOutcome {
            value: serde_json::Value::Null,
            original_version: diagram.format_version,
            target_version: FORMAT_VERSION,
            steps_applied: Vec::new(),
            migrated: false,
            backup_required: false,
            read_only_recommended: false,
        }
    } else {
        let raw_value = serde_json::to_value(&diagram).map_err(|e| IoError::PayloadInvalid {
            message: e.to_string(),
        })?;
        let outcome = migrate_document_value_with_registry(
            registry,
            diagram.format_version,
            FORMAT_VERSION,
            raw_value,
        )?;
        diagram = serde_json::from_value(outcome.value.clone()).map_err(|e| {
            IoError::MigrationFailed {
                from: outcome.original_version,
                to: outcome.target_version,
                message: e.to_string(),
            }
        })?;
        outcome
    };

    crate::validate_decoded_diagram(&diagram)?;
    Ok((diagram, manifest, migration))
}

/// Cross-checks `manifest.feature_flags` against the header codec flags.
fn validate_manifest_codec_flags(manifest: &Manifest, codec: Codec) -> Result<(), IoError> {
    let has_zstd = manifest.feature_flags.iter().any(|flag| flag == "zstd");
    match codec {
        Codec::None if has_zstd => Err(IoError::ManifestMismatch {
            field: "feature_flags",
            manifest: manifest.feature_flags.join(","),
            payload: "none".to_string(),
        }),
        Codec::Zstd if !has_zstd => Err(IoError::ManifestMismatch {
            field: "feature_flags",
            manifest: manifest.feature_flags.join(","),
            payload: "zstd".to_string(),
        }),
        _ => Ok(()),
    }
}

/// Reads just the manifest of a container — enough to preview a file's
/// identity without touching the payload. The header is fully validated
/// first, so the value returned is as trustworthy as [`decode`]'s.
pub fn decode_manifest(bytes: &[u8]) -> Result<Manifest, IoError> {
    let header = read_header(bytes)?;
    let manifest_bytes = &bytes[HEADER_LEN..HEADER_LEN + header.manifest_len as usize];
    parse_manifest(manifest_bytes)
}

/// Parses and validates the fixed header, including every length check that
/// can be made while the file is still a borrowed slice.
fn read_header(bytes: &[u8]) -> Result<Header, IoError> {
    if bytes.len() < HEADER_LEN {
        return Err(IoError::TruncatedHeader {
            len: bytes.len(),
            expected: HEADER_LEN,
        });
    }
    let mut magic = [0_u8; 8];
    magic.copy_from_slice(&bytes[..8]);
    if magic != MAGIC {
        return Err(IoError::BadMagic { found: magic });
    }

    let major = u16::from_le_bytes(bytes[8..10].try_into().expect("sliced 2 bytes"));
    let minor = u16::from_le_bytes(bytes[10..12].try_into().expect("sliced 2 bytes"));
    if major != CONTAINER_MAJOR {
        return Err(IoError::UnsupportedContainerVersion {
            found: major,
            supported: CONTAINER_MAJOR,
        });
    }
    if minor > CONTAINER_MINOR {
        return Err(IoError::NewerContainerMinor {
            found: minor,
            supported: CONTAINER_MINOR,
        });
    }

    let flags = u32::from_le_bytes(bytes[12..16].try_into().expect("sliced 4 bytes"));
    let codec = Codec::from_flag(flags)?;

    let manifest_len = u64::from(u32::from_le_bytes(
        bytes[16..20].try_into().expect("sliced 4 bytes"),
    ));
    let stored_len = u64::from_le_bytes(bytes[20..28].try_into().expect("sliced 8 bytes"));
    let uncompressed_len = u64::from_le_bytes(bytes[28..36].try_into().expect("sliced 8 bytes"));

    // Length limits and the exact total come before any payload access, so a
    // hostile header can never size an allocation.
    if manifest_len > MAX_MANIFEST_BYTES as u64 {
        return Err(IoError::ManifestTooLarge {
            len: manifest_len,
            max: MAX_MANIFEST_BYTES,
        });
    }
    if uncompressed_len > MAX_UNCOMPRESSED_BYTES as u64 {
        return Err(IoError::PayloadTooLarge {
            len: uncompressed_len,
            max: MAX_UNCOMPRESSED_BYTES,
        });
    }
    let Some(total) = (HEADER_LEN as u64)
        .checked_add(manifest_len)
        .and_then(|v| v.checked_add(stored_len))
    else {
        return Err(IoError::LengthMismatch {
            file_len: bytes.len(),
            header: HEADER_LEN,
            manifest: manifest_len,
            payload: stored_len,
        });
    };
    if total != bytes.len() as u64 {
        return Err(IoError::LengthMismatch {
            file_len: bytes.len(),
            header: HEADER_LEN,
            manifest: manifest_len,
            payload: stored_len,
        });
    }

    let hash = bytes[36..68].try_into().expect("sliced 32 bytes");
    Ok(Header {
        codec,
        manifest_len,
        uncompressed_len,
        hash,
    })
}

/// Parses the manifest JSON. Unknown fields are tolerated (additive minor
/// versions); every known field is required.
fn parse_manifest(manifest_bytes: &[u8]) -> Result<Manifest, IoError> {
    serde_json::from_slice(manifest_bytes).map_err(|e| IoError::ManifestJson {
        line: e.line(),
        column: e.column(),
        message: e.to_string(),
    })
}

/// Produces the uncompressed payload from the stored bytes, enforcing both
/// [`MAX_UNCOMPRESSED_BYTES`] and the header's declared uncompressed length
/// via a bounded streaming read so a compression bomb can never allocate
/// beyond `uncompressed_len + 1` bytes.
fn decompress<'a>(
    stored: &'a [u8],
    uncompressed_len: u64,
    codec: Codec,
) -> Result<Cow<'a, [u8]>, IoError> {
    if uncompressed_len > MAX_UNCOMPRESSED_BYTES as u64 {
        return Err(IoError::PayloadTooLarge {
            len: uncompressed_len,
            max: MAX_UNCOMPRESSED_BYTES,
        });
    }
    match codec {
        Codec::None => {
            if stored.len() as u64 != uncompressed_len {
                return Err(IoError::PayloadLengthMismatch {
                    expected: uncompressed_len,
                    actual: stored.len(),
                });
            }
            Ok(Cow::Borrowed(stored))
        }
        Codec::Zstd => {
            #[cfg(feature = "zstd-compression")]
            {
                use std::io::Read as _;
                let decoder = zstd::stream::read::Decoder::new(stored).map_err(|e| {
                    IoError::Decompression {
                        message: e.to_string(),
                    }
                })?;
                let limit = uncompressed_len.saturating_add(1);
                let mut limited = decoder.take(limit);
                let initial_cap = (uncompressed_len as usize).min(1024 * 1024);
                let mut data = Vec::with_capacity(initial_cap);
                limited
                    .read_to_end(&mut data)
                    .map_err(|e| IoError::Decompression {
                        message: e.to_string(),
                    })?;
                if data.len() as u64 != uncompressed_len {
                    return Err(IoError::PayloadLengthMismatch {
                        expected: uncompressed_len,
                        actual: data.len(),
                    });
                }
                Ok(Cow::Owned(data))
            }
            #[cfg(not(feature = "zstd-compression"))]
            // Checked before this point; kept total so no arm panics.
            Err(IoError::ZstdUnavailable)
        }
    }
}

/// SHA-256 of the uncompressed payload must match the header before the
/// payload is interpreted in any way (corruption detection, not
/// authentication — Spec §11).
fn verify_hash(uncompressed: &[u8], expected: &[u8; 32]) -> Result<(), IoError> {
    let computed: [u8; 32] = Sha256::digest(uncompressed).into();
    if computed != *expected {
        return Err(IoError::HashMismatch {
            expected: *expected,
            computed,
        });
    }
    Ok(())
}
