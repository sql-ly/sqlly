#![cfg(not(target_arch = "wasm32"))]

use std::fs;
use std::path::Path;

use sqlly_lance::LanceError;
use sqlly_lance::media::{
    MAX_MEDIA_PIXELS, MediaKind, animation_frames, check_complete, check_decode_budget,
    detect_media_type, inspect_bytes, inspect_bytes_with_budget, inspect_bytes_with_limit,
    jpeg_dimensions_from_reader, read_scoped_image, remote_media_unavailable,
};

fn png(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
    bytes
}

#[test]
fn sniffs_supported_formats_and_dimensions() {
    let png = inspect_bytes(&png(640, 480)).unwrap();
    assert_eq!(png.kind, MediaKind::Png);
    assert_eq!(png.dimensions.unwrap().width, 640);
    assert_eq!(png.dimensions.unwrap().height, 480);

    let jpeg = [
        0xff, 0xd8, 0xff, 0xc0, 0x00, 0x11, 0x08, 0x00, 0x02, 0x00, 0x03, 0x01, 0x11, 0x00, 0x02,
        0x11, 0x01, 0x03, 0x11, 0x01, 0xff, 0xd9,
    ];
    let jpeg = inspect_bytes(&jpeg).unwrap();
    assert_eq!(jpeg.kind, MediaKind::Jpeg);
    assert_eq!(jpeg.dimensions.unwrap().width, 3);
    assert_eq!(jpeg.dimensions.unwrap().height, 2);

    let gif = inspect_bytes(b"GIF89a\x20\x00\x10\x00\0\0").unwrap();
    assert_eq!(gif.kind, MediaKind::Gif);
    assert_eq!(gif.dimensions.unwrap().width, 32);
    assert_eq!(gif.dimensions.unwrap().height, 16);

    let mut webp = b"RIFF\x16\0\0\0WEBPVP8X\0\0\0\0\0\0\0\0".to_vec();
    webp.extend_from_slice(&[0x1f, 0x00, 0x00, 0x0f, 0x00, 0x00]);
    let webp = inspect_bytes(&webp).unwrap();
    assert_eq!(webp.kind, MediaKind::WebP);
    assert_eq!(webp.dimensions.unwrap().width, 32);
    assert_eq!(webp.dimensions.unwrap().height, 16);

    let mut bmp = vec![0; 26];
    bmp[..2].copy_from_slice(b"BM");
    bmp[14..18].copy_from_slice(&12_u32.to_le_bytes());
    bmp[18..22].copy_from_slice(&7_i32.to_le_bytes());
    bmp[22..26].copy_from_slice(&(-9_i32).to_le_bytes());
    let bmp = inspect_bytes(&bmp).unwrap();
    assert_eq!(bmp.kind, MediaKind::Bmp);
    assert_eq!(bmp.dimensions.unwrap().width, 7);
    assert_eq!(bmp.dimensions.unwrap().height, 9);
}

#[test]
fn corrupt_and_decompression_bomb_inputs_fail_without_decoding() {
    assert!(inspect_bytes(b"\x89PNG").is_err());
    assert!(inspect_bytes(&[0xff, 0xd8, 0xff, 0xc0, 0x00]).is_err());
    assert!(inspect_bytes(b"<svg onload=alert(1)>").is_err());
    assert!(inspect_bytes(&png(100_000, 100_000)).is_err());
    assert!(inspect_bytes(&png(0, 10)).is_err());
}

#[test]
fn media_reads_are_bounded() {
    let bytes = png(1, 1);
    assert_eq!(
        inspect_bytes_with_limit(&bytes, bytes.len()).unwrap().kind,
        MediaKind::Png
    );
    assert!(inspect_bytes_with_limit(&bytes, bytes.len() - 1).is_err());
    assert!(inspect_bytes_with_limit(&bytes, 0).is_err());
}

#[test]
fn scoped_reads_allow_only_files_under_the_canonical_root() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join("image.png"), png(2, 3)).unwrap();
    let bytes = read_scoped_image(temp.path(), Path::new("image.png"), 1024).unwrap();
    assert_eq!(inspect_bytes(&bytes).unwrap().dimensions.unwrap().height, 3);
    assert!(read_scoped_image(temp.path(), Path::new("../image.png"), 1024).is_err());
    assert!(read_scoped_image(temp.path(), Path::new("/etc/passwd"), 1024).is_err());
    assert!(read_scoped_image(temp.path(), Path::new(""), 1024).is_err());
    assert!(read_scoped_image(temp.path(), Path::new("."), 1024).is_err());
}

#[cfg(unix)]
#[test]
fn scoped_reads_reject_symlinks_that_escape_the_root() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("secret.png"), png(1, 1)).unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("secret.png"),
        root.path().join("link.png"),
    )
    .unwrap();
    let error = read_scoped_image(root.path(), Path::new("link.png"), 1024).unwrap_err();
    assert!(error.to_string().contains("outside the approved root"));
}

#[test]
fn remote_urls_are_never_fetched() {
    assert!(matches!(
        remote_media_unavailable(),
        LanceError::UnsupportedOperation { .. }
    ));
}

fn webp(chunk: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut bytes = b"RIFF\0\0\0\0WEBP".to_vec();
    bytes.extend_from_slice(chunk);
    bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

fn webp_lossy(width: u16, height: u16) -> Vec<u8> {
    let mut payload = vec![0x00, 0x00, 0x00, 0x9d, 0x01, 0x2a];
    payload.extend_from_slice(&width.to_le_bytes());
    payload.extend_from_slice(&height.to_le_bytes());
    webp(b"VP8 ", &payload)
}

fn webp_lossless(width: u32, height: u32) -> Vec<u8> {
    let bits = (width - 1) | ((height - 1) << 14);
    let mut payload = vec![0x2f];
    payload.extend_from_slice(&bits.to_le_bytes());
    webp(b"VP8L", &payload)
}

#[test]
fn simple_webp_headers_report_dimensions() {
    let lossy = inspect_bytes(&webp_lossy(32, 16)).unwrap();
    assert_eq!(lossy.kind, MediaKind::WebP);
    assert_eq!(lossy.dimensions.unwrap().width, 32);
    assert_eq!(lossy.dimensions.unwrap().height, 16);

    let lossless = inspect_bytes(&webp_lossless(640, 480)).unwrap();
    assert_eq!(lossless.dimensions.unwrap().width, 640);
    assert_eq!(lossless.dimensions.unwrap().height, 480);

    // The 2-bit scaling bits above the 14-bit VP8 size are not part of it.
    let scaled = inspect_bytes(&webp_lossy(0xc000 | 100, 0x4000 | 50)).unwrap();
    assert_eq!(scaled.dimensions.unwrap().width, 100);
    assert_eq!(scaled.dimensions.unwrap().height, 50);
}

#[test]
fn simple_webp_pixel_limits_apply_and_malformed_headers_fail() {
    let error = inspect_bytes(&webp_lossless(16_384, 16_384)).unwrap_err();
    assert!(error.to_string().contains("pixel limit"), "{error}");
    assert!(inspect_bytes(&webp_lossy(0, 10)).is_err());

    let mut not_key_frame = webp_lossy(8, 8);
    not_key_frame[20] = 0x01;
    assert!(inspect_bytes(&not_key_frame).is_err());
    let mut bad_start_code = webp_lossy(8, 8);
    bad_start_code[23] = 0x00;
    assert!(inspect_bytes(&bad_start_code).is_err());
    let mut bad_signature = webp_lossless(8, 8);
    bad_signature[20] = 0x00;
    assert!(inspect_bytes(&bad_signature).is_err());
    let truncated = &webp_lossy(8, 8)[..26];
    assert!(inspect_bytes(truncated).is_err());
    let truncated = &webp_lossless(8, 8)[..23];
    assert!(inspect_bytes(truncated).is_err());
}

#[test]
fn decode_budget_runs_before_decode_and_refuses_unknown_sizes() {
    let image = png(1_000, 1_000);
    let budget_error = inspect_bytes_with_budget(&image, 1024, 999_999).unwrap_err();
    assert!(
        budget_error.to_string().contains("999999-pixel"),
        "{budget_error}"
    );
    let descriptor = inspect_bytes_with_budget(&image, 1024, 1_000_000).unwrap();
    assert_eq!(
        check_decode_budget(&descriptor, 1_000_000).unwrap().width,
        1_000
    );
    assert!(check_decode_budget(&descriptor, 10).is_err());
    assert!(check_decode_budget(&descriptor, 0).is_err());
    assert!(check_decode_budget(&descriptor, MAX_MEDIA_PIXELS + 1).is_err());
    assert!(inspect_bytes_with_budget(&image, 1024, 0).is_err());

    // A JPEG whose scan starts before any frame header has no declared size.
    let headerless_jpeg = [0xff, 0xd8, 0xff, 0xda, 0x00, 0x02, 0xff, 0xd9];
    let descriptor = inspect_bytes(&headerless_jpeg).unwrap();
    assert!(descriptor.dimensions.is_none());
    assert!(check_decode_budget(&descriptor, MAX_MEDIA_PIXELS).is_err());

    // So does a WebP whose first chunk is not VP8/VP8L/VP8X.
    let unknown_chunk = webp(b"ALPH", &[0; 8]);
    let descriptor = inspect_bytes(&unknown_chunk).unwrap();
    assert!(descriptor.dimensions.is_none());
    assert!(check_decode_budget(&descriptor, MAX_MEDIA_PIXELS).is_err());
}

#[test]
fn media_types_are_detected_from_magic_bytes_only() {
    let detected = |bytes: &[u8]| detect_media_type(bytes).map(|detected| detected.mime);
    assert_eq!(detected(&png(1, 1)), Some("image/png"));
    assert_eq!(
        detect_media_type(&png(1, 1)).unwrap().image,
        Some(MediaKind::Png)
    );
    assert_eq!(detected(&webp_lossy(1, 1)), Some("image/webp"));
    assert_eq!(detected(b"%PDF-1.7\n"), Some("application/pdf"));
    assert_eq!(detected(b"RIFF\0\0\0\0WAVEfmt "), Some("audio/wav"));
    assert_eq!(detected(b"ID3\x04\0\0"), Some("audio/mpeg"));
    assert_eq!(detected(b"\0\0\0\x18ftypisom"), Some("video/mp4"));
    assert_eq!(detected(b"\0\0\0\x18ftypqt  "), Some("video/quicktime"));
    assert_eq!(detected(b"\0\0\0\x18ftypheic"), Some("image/heif"));
    assert_eq!(detected(b"OggS\0"), Some("audio/ogg"));
    assert_eq!(detected(b"II*\0"), Some("image/tiff"));
    assert_eq!(detect_media_type(b"II*\0").unwrap().image, None);
    assert_eq!(detected(b"<svg onload=alert(1)>"), None);
    assert_eq!(detected(b"<html>"), None);
    assert_eq!(detected(b"plain text"), None);
    assert_eq!(detected(b""), None);
}

pub fn animated_gif(width: u16, height: u16, frames: usize) -> Vec<u8> {
    let mut bytes = b"GIF89a".to_vec();
    bytes.extend_from_slice(&width.to_le_bytes());
    bytes.extend_from_slice(&height.to_le_bytes());
    bytes.extend_from_slice(&[0x00, 0x00, 0x00]);
    for _ in 0..frames {
        bytes.extend_from_slice(&[0x21, 0xf9, 0x04, 0, 0, 0, 0, 0x00]);
        bytes.push(0x2c);
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        bytes.extend_from_slice(&width.to_le_bytes());
        bytes.extend_from_slice(&height.to_le_bytes());
        bytes.extend_from_slice(&[0x00, 0x02, 0x01, 0x00, 0x00]);
    }
    bytes.push(0x3b);
    bytes
}

fn animated_webp(width: u32, height: u32, frames: usize) -> Vec<u8> {
    let mut bytes = b"RIFF\0\0\0\0WEBPVP8X\x0a\0\0\0\x02\0\0\0".to_vec();
    bytes.extend_from_slice(&(width - 1).to_le_bytes()[..3]);
    bytes.extend_from_slice(&(height - 1).to_le_bytes()[..3]);
    bytes.extend_from_slice(b"ANIM\x06\0\0\0\0\0\0\0\0\0");
    for _ in 0..frames {
        bytes.extend_from_slice(b"ANMF\x10\0\0\0");
        bytes.extend_from_slice(&[0; 16]);
    }
    bytes
}

#[test]
fn animation_frames_count_toward_the_pixel_budget() {
    let small = animated_gif(1_000, 1_000, 50);
    assert_eq!(animation_frames(MediaKind::Gif, &small), 50);
    assert!(inspect_bytes(&small).is_ok());
    let error = inspect_bytes(&animated_gif(1_000, 1_000, 101)).unwrap_err();
    assert!(
        error.to_string().contains("101 animation frames"),
        "{error}"
    );

    let webp = animated_webp(1_000, 1_000, 3);
    assert_eq!(animation_frames(MediaKind::WebP, &webp), 3);
    let descriptor = inspect_bytes(&webp).unwrap();
    assert_eq!(descriptor.dimensions.unwrap().width, 1_000);
    assert!(inspect_bytes(&animated_webp(1_000, 1_000, 101)).is_err());
    assert!(inspect_bytes_with_budget(&webp, 1 << 20, 2_999_999).is_err());

    // Still images and truncated streams count at least one frame.
    assert_eq!(animation_frames(MediaKind::Png, &png(1, 1)), 1);
    assert_eq!(animation_frames(MediaKind::Gif, b"GIF89a"), 1);
    assert_eq!(animation_frames(MediaKind::WebP, &webp_lossy(2, 2)), 1);
}

/// A JPEG whose metadata segments put the frame header past `prefix` bytes.
pub fn jpeg_with_late_frame_header(prefix: usize, width: u16, height: u16) -> Vec<u8> {
    let mut bytes = vec![0xff, 0xd8];
    while bytes.len() < prefix {
        bytes.extend_from_slice(&[0xff, 0xe1, 0xff, 0xff]);
        bytes.extend(std::iter::repeat_n(0_u8, 0xffff - 2));
    }
    bytes.extend_from_slice(&[0xff, 0xc0, 0x00, 0x11, 0x08]);
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&[0x03, 0x01, 0x11, 0x00, 0x02, 0x11, 0x01, 0x03, 0x11, 0x01]);
    bytes.extend_from_slice(&[0xff, 0xd9]);
    bytes
}

#[test]
fn jpeg_frame_headers_are_found_by_a_bounded_stream_scan() {
    let bytes = jpeg_with_late_frame_header(300 * 1024, 640, 480);
    let dimensions = jpeg_dimensions_from_reader(std::io::Cursor::new(&bytes), bytes.len() as u64)
        .unwrap()
        .unwrap();
    assert_eq!((dimensions.width, dimensions.height), (640, 480));
    assert!(jpeg_dimensions_from_reader(std::io::Cursor::new(&bytes), 64 * 1024).is_err());
    assert!(jpeg_dimensions_from_reader(std::io::Cursor::new(&png(1, 1)), 1024).is_err());
    let scan_first = [0xff, 0xd8, 0xff, 0xda, 0x00, 0x02];
    assert!(
        jpeg_dimensions_from_reader(std::io::Cursor::new(&scan_first), 1024)
            .unwrap()
            .is_none()
    );
    // SOF segment with declared length < 7 (only 4 bytes) must fail cleanly instead of reading past the segment.
    let truncated_sof = [0xff, 0xd8, 0xff, 0xc0, 0x00, 0x04, 0x08, 0x00, 0xff, 0xd9];
    assert!(jpeg_dimensions_from_reader(std::io::Cursor::new(&truncated_sof), 1024).is_err());
    assert!(inspect_bytes(&truncated_sof).is_err());
    // Segment length < 2 in jpeg_complete must return truncated/malformed without looping.
    let zero_len_seg = [0xff, 0xd8, 0xff, 0xe0, 0x00, 0x00, 0xff, 0xd9];
    assert!(check_complete(MediaKind::Jpeg, &zero_len_seg).is_err());
}

#[test]
fn whole_files_pass_and_cut_off_files_are_flagged_as_truncated() {
    // PNG: IHDR (13 bytes + CRC), then IEND.
    let mut png_file = png(16, 16);
    png_file.extend_from_slice(&[0, 0, 0, 0]);
    png_file.extend_from_slice(b"\0\0\0\0IEND\xae\x42\x60\x82");
    assert!(check_complete(MediaKind::Png, &png_file).is_ok());
    // A header that sniffs fine but whose chunks stop short is truncated.
    let cut = &png_file[..png_file.len() - 6];
    assert!(inspect_bytes(cut).is_ok());
    let error = check_complete(MediaKind::Png, cut).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("PNG image is truncated or malformed")
    );

    // JPEG: frame header, a scan, then end-of-image.
    let jpeg = [
        0xff, 0xd8, 0xff, 0xc0, 0x00, 0x0b, 0x08, 0x00, 0x02, 0x00, 0x03, 0x01, 0x01, 0x11, 0x00,
        0xff, 0xda, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3f, 0x00, 0x12, 0x34, 0xff, 0x00, 0xff,
        0xd9,
    ];
    assert!(check_complete(MediaKind::Jpeg, &jpeg).is_ok());
    assert!(check_complete(MediaKind::Jpeg, &jpeg[..jpeg.len() - 2]).is_err());

    // GIF: one frame with no color tables, then the trailer.
    let mut gif = b"GIF89a\x02\x00\x02\x00\x00\x00\x00".to_vec();
    gif.extend_from_slice(&[
        0x2c, 0, 0, 0, 0, 2, 0, 2, 0, 0, 2, 2, 0x4c, 0x01, 0x00, 0x3b,
    ]);
    assert!(check_complete(MediaKind::Gif, &gif).is_ok());
    assert!(check_complete(MediaKind::Gif, &gif[..gif.len() - 1]).is_err());

    // WebP: RIFF size covers the whole file.
    let mut webp = b"RIFF".to_vec();
    webp.extend_from_slice(&8_u32.to_le_bytes());
    webp.extend_from_slice(b"WEBPVP8 ");
    assert!(check_complete(MediaKind::WebP, &webp).is_ok());
    webp[4] = 64;
    assert!(check_complete(MediaKind::WebP, &webp).is_err());
}
