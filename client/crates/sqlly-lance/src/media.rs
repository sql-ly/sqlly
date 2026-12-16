use std::fs;
use std::io::{BufRead, BufReader, Read, Seek};
use std::path::{Component, Path};

use serde::{Deserialize, Serialize};

use crate::error::{LanceError, Result};

pub const DEFAULT_MEDIA_BYTE_LIMIT: usize = 32 * 1024 * 1024;
pub const MAX_MEDIA_PIXELS: u64 = 100_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Png,
    Jpeg,
    Gif,
    WebP,
    Bmp,
}

impl MediaKind {
    pub fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::WebP => "image/webp",
            Self::Bmp => "image/bmp",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaDimensions {
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaDescriptor {
    pub kind: MediaKind,
    pub byte_length: usize,
    pub dimensions: Option<MediaDimensions>,
}

pub fn inspect_bytes(bytes: &[u8]) -> Result<MediaDescriptor> {
    inspect_bytes_with_limit(bytes, DEFAULT_MEDIA_BYTE_LIMIT)
}

pub fn inspect_bytes_with_limit(bytes: &[u8], limit: usize) -> Result<MediaDescriptor> {
    inspect_bytes_with_budget(bytes, limit, MAX_MEDIA_PIXELS)
}

/// Sniffs `bytes` and enforces both the byte limit and a pixel budget read
/// from the header, before any decoder sees the data. `max_pixels` must be in
/// `1..=MAX_MEDIA_PIXELS`.
pub fn inspect_bytes_with_budget(
    bytes: &[u8],
    limit: usize,
    max_pixels: u64,
) -> Result<MediaDescriptor> {
    if bytes.is_empty() {
        return Err(LanceError::invalid_input("media", "image bytes are empty"));
    }
    if limit == 0 || limit > DEFAULT_MEDIA_BYTE_LIMIT {
        return Err(LanceError::invalid_input(
            "limit",
            format!("media byte limit must be in 1..={DEFAULT_MEDIA_BYTE_LIMIT}"),
        ));
    }
    validate_pixel_budget(max_pixels)?;
    if bytes.len() > limit {
        return Err(LanceError::invalid_input(
            "media",
            format!(
                "image is {} bytes; the selected limit is {limit}",
                bytes.len()
            ),
        ));
    }
    let (kind, dimensions) = sniff(bytes)?;
    if let Some(dimensions) = dimensions {
        enforce_frame_budget(dimensions, animation_frames(kind, bytes), max_pixels)?;
    }
    Ok(MediaDescriptor {
        kind,
        byte_length: bytes.len(),
        dimensions,
    })
}

/// Decompression-bomb guard for callers about to decode an image: the header
/// must declare dimensions, and their product must fit `max_pixels`. Images
/// whose size is unknown from the header (for example a JPEG without a frame
/// header before its scan, or a WebP with an unrecognized first chunk) are
/// refused rather than decoded blind.
pub fn check_decode_budget(
    descriptor: &MediaDescriptor,
    max_pixels: u64,
) -> Result<MediaDimensions> {
    validate_pixel_budget(max_pixels)?;
    let dimensions = descriptor.dimensions.ok_or_else(|| {
        LanceError::invalid_input(
            "media",
            "image dimensions are not declared in the header; it will not be decoded",
        )
    })?;
    enforce_pixel_budget(dimensions, max_pixels)?;
    Ok(dimensions)
}

fn validate_pixel_budget(max_pixels: u64) -> Result<()> {
    if max_pixels == 0 || max_pixels > MAX_MEDIA_PIXELS {
        return Err(LanceError::invalid_input(
            "max_pixels",
            format!("pixel budget must be in 1..={MAX_MEDIA_PIXELS}"),
        ));
    }
    Ok(())
}

/// Animated images decode every frame, so the budget covers
/// `width * height * frames` (frames counted from the bytes given).
pub(crate) fn enforce_frame_budget(
    dimensions: MediaDimensions,
    frames: u64,
    max_pixels: u64,
) -> Result<()> {
    enforce_pixel_budget(dimensions, max_pixels)?;
    let pixels = u64::from(dimensions.width) * u64::from(dimensions.height);
    if frames > 1 && pixels.saturating_mul(frames) > max_pixels {
        return Err(LanceError::invalid_input(
            "media",
            format!("{frames} animation frames exceed the {max_pixels}-pixel limit"),
        ));
    }
    Ok(())
}

/// Number of frames in an animated GIF or WebP found in `bytes` (at least 1).
/// Walks block and chunk headers only; a truncated stream counts the frames
/// seen so far.
pub fn animation_frames(kind: MediaKind, bytes: &[u8]) -> u64 {
    let frames = match kind {
        MediaKind::Gif => gif_frames(bytes),
        MediaKind::WebP => webp_frames(bytes),
        _ => 1,
    };
    frames.max(1)
}

struct GifWalk {
    frames: u64,
    reached_trailer: bool,
}

fn walk_gif(bytes: &[u8]) -> GifWalk {
    // Header (6) + logical screen descriptor (7), then the global color table.
    let Some(&flags) = bytes.get(10) else {
        return GifWalk {
            frames: 0,
            reached_trailer: false,
        };
    };
    let mut offset = 13_usize;
    if flags & 0x80 != 0 {
        offset += 3 << ((flags & 0x07) + 1);
    }
    let mut frames = 0_u64;
    let skip_sub_blocks = |mut offset: usize| -> Option<usize> {
        loop {
            let length = usize::from(*bytes.get(offset)?);
            offset += 1;
            if length == 0 {
                return Some(offset);
            }
            offset = offset.checked_add(length)?;
        }
    };
    loop {
        match bytes.get(offset) {
            Some(0x3b) => {
                return GifWalk {
                    frames,
                    reached_trailer: true,
                };
            }
            Some(0x21) => {
                // Extension: introducer, label, then data sub-blocks.
                let Some(next) = skip_sub_blocks(offset + 2) else {
                    return GifWalk {
                        frames,
                        reached_trailer: false,
                    };
                };
                offset = next;
            }
            Some(0x2c) => {
                frames += 1;
                let Some(&local) = bytes.get(offset + 9) else {
                    return GifWalk {
                        frames,
                        reached_trailer: false,
                    };
                };
                offset += 10;
                if local & 0x80 != 0 {
                    offset += 3 << ((local & 0x07) + 1);
                }
                // LZW minimum code size, then image data sub-blocks.
                let Some(next) = skip_sub_blocks(offset + 1) else {
                    return GifWalk {
                        frames,
                        reached_trailer: false,
                    };
                };
                offset = next;
            }
            _ => {
                return GifWalk {
                    frames,
                    reached_trailer: false,
                };
            }
        }
    }
}

fn gif_frames(bytes: &[u8]) -> u64 {
    walk_gif(bytes).frames
}

fn webp_frames(bytes: &[u8]) -> u64 {
    if bytes.get(12..16) != Some(b"VP8X") || bytes.get(20).is_none_or(|flags| flags & 0x02 == 0) {
        return 1;
    }
    let mut frames = 0_u64;
    let mut offset = 12_usize;
    while let Some(header) = bytes.get(offset..offset + 8) {
        if &header[..4] == b"ANMF" {
            frames += 1;
        }
        let size = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
        offset = offset.saturating_add(8).saturating_add(size + (size & 1));
    }
    frames
}

/// Reads JPEG frame-header dimensions from a stream, skipping segment payloads
/// without buffering them and stopping after `max_scan_bytes`. Used when a
/// JPEG's metadata segments push its frame header past an in-memory window.
pub fn jpeg_dimensions_from_reader(
    reader: impl Read,
    max_scan_bytes: u64,
) -> Result<Option<MediaDimensions>> {
    let reader = BufReader::with_capacity(8 * 1024, reader.take(max_scan_bytes));
    jpeg_dimensions_from_buf_read(reader)
}

/// Like [`jpeg_dimensions_from_reader`], but seeks past skipped segment payloads
/// on an already-open seekable file instead of reading them byte by byte.
pub(crate) fn jpeg_dimensions_from_seekable<R: Read + Seek>(
    reader: &mut R,
    max_scan_bytes: u64,
) -> Result<Option<MediaDimensions>> {
    let mut reader = BufReader::with_capacity(8 * 1024, reader);
    let mut remaining = max_scan_bytes;
    let read_exact_bounded = |reader: &mut BufReader<&mut R>,
                              remaining: &mut u64,
                              buf: &mut [u8],
                              kind: &'static str|
     -> Result<()> {
        if *remaining < buf.len() as u64 {
            return Err(truncated(kind));
        }
        reader.read_exact(buf).map_err(|_| truncated(kind))?;
        *remaining -= buf.len() as u64;
        Ok(())
    };
    let mut soi = [0_u8; 2];
    read_exact_bounded(&mut reader, &mut remaining, &mut soi, "JPEG")?;
    if soi != [0xff, 0xd8] {
        return Err(LanceError::invalid_input("media", "not a JPEG stream"));
    }
    let mut one = [0_u8; 1];
    loop {
        read_exact_bounded(&mut reader, &mut remaining, &mut one, "JPEG")?;
        if one[0] != 0xff {
            return Err(LanceError::invalid_input(
                "media",
                "JPEG segment marker is malformed",
            ));
        }
        let mut marker = 0xff_u8;
        while marker == 0xff {
            read_exact_bounded(&mut reader, &mut remaining, &mut one, "JPEG")?;
            marker = one[0];
        }
        if marker == 0xd9 || marker == 0xda {
            return Ok(None);
        }
        if marker == 0x01 || (0xd0..=0xd8).contains(&marker) {
            continue;
        }
        let mut len_bytes = [0_u8; 2];
        read_exact_bounded(&mut reader, &mut remaining, &mut len_bytes, "JPEG")?;
        let length = u16::from_be_bytes(len_bytes);
        if length < 2 {
            return Err(LanceError::invalid_input(
                "media",
                "JPEG segment length is invalid",
            ));
        }
        if is_start_of_frame(marker) {
            if length < 7 {
                return Err(truncated("JPEG frame header"));
            }
            let mut header = [0_u8; 5];
            read_exact_bounded(
                &mut reader,
                &mut remaining,
                &mut header,
                "JPEG frame header",
            )?;
            return Ok(Some(MediaDimensions {
                height: u32::from(u16::from_be_bytes([header[1], header[2]])),
                width: u32::from(u16::from_be_bytes([header[3], header[4]])),
            }));
        }
        let skip = u64::from(length - 2);
        if skip > remaining {
            return Err(truncated("JPEG"));
        }
        if skip <= reader.buffer().len() as u64 {
            reader.consume(skip as usize);
        } else {
            reader
                .seek_relative(skip as i64)
                .map_err(|_| truncated("JPEG"))?;
        }
        remaining -= skip;
    }
}

fn jpeg_dimensions_from_buf_read(mut reader: impl BufRead) -> Result<Option<MediaDimensions>> {
    let mut soi = [0_u8; 2];
    reader.read_exact(&mut soi).map_err(|_| truncated("JPEG"))?;
    if soi != [0xff, 0xd8] {
        return Err(LanceError::invalid_input("media", "not a JPEG stream"));
    }
    let mut one = [0_u8; 1];
    loop {
        reader.read_exact(&mut one).map_err(|_| truncated("JPEG"))?;
        if one[0] != 0xff {
            return Err(LanceError::invalid_input(
                "media",
                "JPEG segment marker is malformed",
            ));
        }
        let mut marker = 0xff_u8;
        while marker == 0xff {
            reader.read_exact(&mut one).map_err(|_| truncated("JPEG"))?;
            marker = one[0];
        }
        if marker == 0xd9 || marker == 0xda {
            return Ok(None);
        }
        if marker == 0x01 || (0xd0..=0xd8).contains(&marker) {
            continue;
        }
        let mut len_bytes = [0_u8; 2];
        reader
            .read_exact(&mut len_bytes)
            .map_err(|_| truncated("JPEG"))?;
        let length = u16::from_be_bytes(len_bytes);
        if length < 2 {
            return Err(LanceError::invalid_input(
                "media",
                "JPEG segment length is invalid",
            ));
        }
        if is_start_of_frame(marker) {
            if length < 7 {
                return Err(truncated("JPEG frame header"));
            }
            let mut header = [0_u8; 5];
            reader
                .read_exact(&mut header)
                .map_err(|_| truncated("JPEG frame header"))?;
            return Ok(Some(MediaDimensions {
                height: u32::from(u16::from_be_bytes([header[1], header[2]])),
                width: u32::from(u16::from_be_bytes([header[3], header[4]])),
            }));
        }
        let mut skip = u64::from(length - 2);
        while skip > 0 {
            let available = reader.fill_buf().map_err(|_| truncated("JPEG"))?;
            if available.is_empty() {
                return Err(truncated("JPEG"));
            }
            let take = (available.len() as u64).min(skip) as usize;
            reader.consume(take);
            skip -= take as u64;
        }
    }
}

fn is_start_of_frame(marker: u8) -> bool {
    matches!(
        marker,
        0xc0 | 0xc1 | 0xc2 | 0xc3 | 0xc5 | 0xc6 | 0xc7 | 0xc9 | 0xca | 0xcb | 0xcd | 0xce | 0xcf
    )
}

fn enforce_pixel_budget(dimensions: MediaDimensions, max_pixels: u64) -> Result<()> {
    let pixels = u64::from(dimensions.width) * u64::from(dimensions.height);
    if dimensions.width == 0 || dimensions.height == 0 {
        return Err(LanceError::invalid_input(
            "media",
            "image declares a zero width or height",
        ));
    }
    if pixels > max_pixels {
        return Err(LanceError::invalid_input(
            "media",
            format!("image dimensions exceed the {max_pixels}-pixel limit"),
        ));
    }
    Ok(())
}

pub fn read_scoped_image(root: &Path, relative: &Path, limit: usize) -> Result<Vec<u8>> {
    if relative.is_absolute()
        || relative.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
        || relative.as_os_str().is_empty()
    {
        return Err(LanceError::invalid_input(
            "media",
            "local media must be a nonempty relative path inside the approved root",
        ));
    }
    if limit == 0 || limit > DEFAULT_MEDIA_BYTE_LIMIT {
        return Err(LanceError::invalid_input(
            "limit",
            format!("media byte limit must be in 1..={DEFAULT_MEDIA_BYTE_LIMIT}"),
        ));
    }
    let root = fs::canonicalize(root).map_err(|source| LanceError::Io {
        operation: "resolve approved media root",
        path: root.to_path_buf(),
        source,
    })?;
    let resolved = fs::canonicalize(root.join(relative)).map_err(|source| LanceError::Io {
        operation: "resolve scoped media file",
        path: root.join(relative),
        source,
    })?;
    if !resolved.starts_with(&root) {
        return Err(LanceError::invalid_input(
            "media",
            "media path or symlink resolves outside the approved root",
        ));
    }
    let file = fs::File::open(&resolved).map_err(|source| LanceError::Io {
        operation: "open scoped media file",
        path: resolved.clone(),
        source,
    })?;
    let metadata = file.metadata().map_err(|source| LanceError::Io {
        operation: "inspect scoped media file",
        path: resolved.clone(),
        source,
    })?;
    if !metadata.is_file() {
        return Err(LanceError::invalid_input(
            "media",
            "media source is not a regular file",
        ));
    }
    let mut bytes = Vec::with_capacity(metadata.len().min(limit as u64) as usize);
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| LanceError::Io {
            operation: "read scoped media file",
            path: resolved,
            source,
        })?;
    inspect_bytes_with_limit(&bytes, limit)?;
    Ok(bytes)
}

pub fn remote_media_unavailable() -> LanceError {
    LanceError::unsupported(
        "remote media",
        "remote URLs are never fetched by the local media inspector",
    )
}

/// Media type recognized from leading magic bytes only (never from the file
/// extension). `image` is set for the formats [`inspect_bytes`] can size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedMediaType {
    pub mime: &'static str,
    pub image: Option<MediaKind>,
}

/// Number of leading bytes [`detect_media_type`] may look at.
pub const MEDIA_SNIFF_BYTES: usize = 32;

/// Identifies common image, audio, video and document containers from their
/// signatures. Returns `None` for anything unrecognized, including text formats
/// such as SVG or HTML, which can carry script and are never labelled as media.
pub fn detect_media_type(bytes: &[u8]) -> Option<DetectedMediaType> {
    let image = |kind: MediaKind| {
        Some(DetectedMediaType {
            mime: kind.mime(),
            image: Some(kind),
        })
    };
    let other = |mime: &'static str| Some(DetectedMediaType { mime, image: None });
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return image(MediaKind::Png);
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return image(MediaKind::Jpeg);
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return image(MediaKind::Gif);
    }
    if bytes.starts_with(b"BM") && bytes.len() >= 26 {
        return image(MediaKind::Bmp);
    }
    if bytes.starts_with(b"RIFF") {
        return match bytes.get(8..12) {
            Some(b"WEBP") => image(MediaKind::WebP),
            Some(b"WAVE") => other("audio/wav"),
            Some(b"AVI ") => other("video/x-msvideo"),
            _ => None,
        };
    }
    if bytes.starts_with(b"%PDF-") {
        return other("application/pdf");
    }
    if bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*") {
        return other("image/tiff");
    }
    if bytes.starts_with(b"OggS") {
        return other("audio/ogg");
    }
    if bytes.starts_with(b"fLaC") {
        return other("audio/flac");
    }
    if bytes.starts_with(b"ID3")
        || (bytes.len() >= 2 && bytes[0] == 0xff && matches!(bytes[1], 0xfb | 0xf3 | 0xf2))
    {
        return other("audio/mpeg");
    }
    if bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
        return other("video/x-matroska");
    }
    if bytes.get(4..8) == Some(b"ftyp") {
        return match bytes.get(8..12) {
            Some(b"qt  ") => other("video/quicktime"),
            Some(b"avif") | Some(b"avis") => other("image/avif"),
            Some(b"heic") | Some(b"heix") | Some(b"mif1") | Some(b"msf1") => other("image/heif"),
            Some(b"M4A ") => other("audio/mp4"),
            Some(_) => other("video/mp4"),
            None => None,
        };
    }
    None
}

fn sniff(bytes: &[u8]) -> Result<(MediaKind, Option<MediaDimensions>)> {
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";
    if bytes.starts_with(PNG) {
        if bytes.len() < 24 {
            return Err(truncated("PNG"));
        }
        return Ok((
            MediaKind::Png,
            Some(MediaDimensions {
                width: u32::from_be_bytes(bytes[16..20].try_into().expect("four bytes")),
                height: u32::from_be_bytes(bytes[20..24].try_into().expect("four bytes")),
            }),
        ));
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Ok((MediaKind::Jpeg, jpeg_dimensions(bytes)?));
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        if bytes.len() < 10 {
            return Err(truncated("GIF"));
        }
        return Ok((
            MediaKind::Gif,
            Some(MediaDimensions {
                width: u32::from(u16::from_le_bytes([bytes[6], bytes[7]])),
                height: u32::from(u16::from_le_bytes([bytes[8], bytes[9]])),
            }),
        ));
    }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        if bytes.len() < 16 {
            return Err(truncated("WebP"));
        }
        return Ok((MediaKind::WebP, webp_dimensions(bytes)?));
    }
    if bytes.starts_with(b"BM") {
        if bytes.len() < 26 {
            return Err(truncated("BMP"));
        }
        let width = i32::from_le_bytes(bytes[18..22].try_into().expect("four bytes"));
        let height = i32::from_le_bytes(bytes[22..26].try_into().expect("four bytes"));
        let width = width.unsigned_abs();
        let height = height.unsigned_abs();
        return Ok((MediaKind::Bmp, Some(MediaDimensions { width, height })));
    }
    Err(LanceError::unsupported(
        "media preview",
        "only PNG, JPEG, GIF, WebP, and BMP image bytes are accepted",
    ))
}

fn jpeg_dimensions(bytes: &[u8]) -> Result<Option<MediaDimensions>> {
    jpeg_dimensions_from_buf_read(bytes)
}

/// Reads the canvas size from the first WebP chunk without decoding: `VP8X`
/// (extended), `VP8 ` (lossy key frame) or `VP8L` (lossless). Any other first
/// chunk yields unknown dimensions, which [`check_decode_budget`] refuses.
fn webp_dimensions(bytes: &[u8]) -> Result<Option<MediaDimensions>> {
    match bytes.get(12..16) {
        Some(b"VP8X") => {
            let Some(size) = bytes.get(24..30) else {
                return Err(truncated("WebP VP8X header"));
            };
            let width = 1 + u32::from_le_bytes([size[0], size[1], size[2], 0]);
            let height = 1 + u32::from_le_bytes([size[3], size[4], size[5], 0]);
            Ok(Some(MediaDimensions { width, height }))
        }
        Some(b"VP8 ") => {
            // Frame tag (3 bytes), then the key-frame start code and two
            // little-endian 14-bit sizes with 2-bit scaling in the high bits.
            let Some(header) = bytes.get(20..30) else {
                return Err(truncated("WebP VP8 header"));
            };
            if header[0] & 1 != 0 {
                return Err(LanceError::invalid_input(
                    "media",
                    "WebP VP8 bitstream does not start with a key frame",
                ));
            }
            if header[3..6] != [0x9d, 0x01, 0x2a] {
                return Err(LanceError::invalid_input(
                    "media",
                    "WebP VP8 key-frame start code is missing",
                ));
            }
            let width = u32::from(u16::from_le_bytes([header[6], header[7]]) & 0x3fff);
            let height = u32::from(u16::from_le_bytes([header[8], header[9]]) & 0x3fff);
            Ok(Some(MediaDimensions { width, height }))
        }
        Some(b"VP8L") => {
            // One signature byte, then 14 bits of width-1 and 14 bits of
            // height-1 packed little-endian.
            let Some(header) = bytes.get(20..25) else {
                return Err(truncated("WebP VP8L header"));
            };
            if header[0] != 0x2f {
                return Err(LanceError::invalid_input(
                    "media",
                    "WebP VP8L signature is missing",
                ));
            }
            let bits = u32::from_le_bytes([header[1], header[2], header[3], header[4]]);
            let width = 1 + (bits & 0x3fff);
            let height = 1 + ((bits >> 14) & 0x3fff);
            Ok(Some(MediaDimensions { width, height }))
        }
        _ => Ok(None),
    }
}

/// Checks that a whole image file is present, not just a valid header: a PNG's
/// chunks run to `IEND`, a JPEG reaches its end-of-image marker after the
/// first scan, a GIF reaches its trailer, and a WebP or BMP holds as many
/// bytes as its header declares. Header sniffing alone passes a file that
/// was cut off mid-stream, which then fails to decode. No pixels are decoded.
pub fn check_complete(kind: MediaKind, bytes: &[u8]) -> Result<()> {
    let complete = match kind {
        MediaKind::Png => png_complete(bytes),
        MediaKind::Jpeg => jpeg_complete(bytes),
        MediaKind::Gif => gif_complete(bytes),
        MediaKind::WebP => riff_complete(bytes),
        MediaKind::Bmp => bmp_complete(bytes),
    };
    if complete {
        Ok(())
    } else {
        let name = match kind {
            MediaKind::Png => "PNG",
            MediaKind::Jpeg => "JPEG",
            MediaKind::Gif => "GIF",
            MediaKind::WebP => "WebP",
            MediaKind::Bmp => "BMP",
        };
        Err(truncated(name))
    }
}

fn png_complete(bytes: &[u8]) -> bool {
    let mut offset = 8_usize;
    while let Some(header) = bytes.get(offset..offset + 8) {
        let length = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let end = offset.saturating_add(12).saturating_add(length);
        if end > bytes.len() {
            return false;
        }
        if &header[4..8] == b"IEND" {
            return true;
        }
        offset = end;
    }
    false
}

fn jpeg_complete(bytes: &[u8]) -> bool {
    // Walk the marker segments to the first start-of-scan, then look for the
    // end-of-image marker in the entropy-coded data (where 0xff is always
    // stuffed, so 0xff 0xd9 cannot appear by accident).
    let mut offset = 2_usize;
    loop {
        if bytes.get(offset) != Some(&0xff) {
            return false;
        }
        while bytes.get(offset) == Some(&0xff) {
            offset += 1;
        }
        let Some(&marker) = bytes.get(offset) else {
            return false;
        };
        offset += 1;
        if marker == 0xd9 {
            return true;
        }
        if marker == 0x01 || (0xd0..=0xd8).contains(&marker) {
            continue;
        }
        let Some(length) = bytes.get(offset..offset + 2) else {
            return false;
        };
        let length = usize::from(u16::from_be_bytes([length[0], length[1]]));
        if length < 2 {
            return false;
        }
        offset = offset.saturating_add(length);
        if offset > bytes.len() {
            return false;
        }
        if marker == 0xda {
            return bytes[offset..].windows(2).any(|pair| pair == [0xff, 0xd9]);
        }
    }
}

fn gif_complete(bytes: &[u8]) -> bool {
    walk_gif(bytes).reached_trailer
}

fn riff_complete(bytes: &[u8]) -> bool {
    let Some(size) = bytes.get(4..8) else {
        return false;
    };
    let declared = u32::from_le_bytes([size[0], size[1], size[2], size[3]]) as usize;
    bytes.len() >= declared.saturating_add(8)
}

fn bmp_complete(bytes: &[u8]) -> bool {
    let Some(size) = bytes.get(2..6) else {
        return false;
    };
    let declared = u32::from_le_bytes([size[0], size[1], size[2], size[3]]) as usize;
    // Some writers leave the file-size field at zero; then only the pixel
    // data offset can be checked.
    let pixel_offset = bytes
        .get(10..14)
        .map(|offset| u32::from_le_bytes([offset[0], offset[1], offset[2], offset[3]]) as usize)
        .unwrap_or(usize::MAX);
    bytes.len() >= declared && bytes.len() > pixel_offset
}

fn truncated(kind: &str) -> LanceError {
    LanceError::invalid_input("media", format!("{kind} image is truncated or malformed"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_media_type_recognizes_bmp_within_sniff_window() {
        let mut bmp = vec![0u8; MEDIA_SNIFF_BYTES];
        bmp[0] = b'B';
        bmp[1] = b'M';
        assert_eq!(
            detect_media_type(&bmp),
            Some(DetectedMediaType {
                mime: "image/bmp",
                image: Some(MediaKind::Bmp),
            })
        );
        assert_eq!(detect_media_type(&bmp[..16]), None);
    }
}
