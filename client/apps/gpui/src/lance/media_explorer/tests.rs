use sqlly_lance::media::{MediaDescriptor, MediaKind};

use super::files::filter_path_for;
use super::gallery::decode_thumbnail;
use super::*;

fn card(status: MediaItemStatus, kind: Option<MediaKind>, has_preview: bool) -> GalleryCard {
    GalleryCard {
        id: "product-0001".into(),
        label: Some("sneaker".into()),
        expected_label: Some("boot".into()),
        label_mismatch: true,
        status,
        decode_error: None,
        sha256: Some("abc".into()),
        descriptor: kind.map(|kind| MediaDescriptor {
            kind,
            byte_length: 128,
            dimensions: None,
        }),
        source_reference: None,
        has_preview,
        duplicate_group: Some((1, 2)),
    }
}

#[test]
fn media_sections_round_trip_through_tab_indices() {
    for section in MediaSection::ALL {
        assert_eq!(MediaSection::at(section.index()), Some(section));
        assert!(section.tab_key().starts_with("lance.media."));
    }
    assert!(MediaSection::at(MediaSection::ALL.len()).is_none());
}

#[test]
fn metric_indices_round_trip() {
    let metrics = [
        DistanceMetric::L2,
        DistanceMetric::Cosine,
        DistanceMetric::Dot,
    ];
    for metric in metrics {
        assert_eq!(metric_at(metric_index(metric)), Some(metric));
    }
    assert_eq!(metric_at(metrics.len()), None);
}

#[test]
fn placeholder_keys_name_every_case_without_an_image() {
    let cases = [
        (
            card(MediaItemStatus::NullMedia, Some(MediaKind::Png), false),
            "lance.media.status_null_media",
        ),
        (
            card(
                MediaItemStatus::BlockedRemoteUri {
                    reason: "https://example.test/a.png".into(),
                },
                Some(MediaKind::Png),
                false,
            ),
            "lance.media.status_blocked_remote",
        ),
        (
            card(
                MediaItemStatus::MissingApprovedRoot,
                Some(MediaKind::Png),
                false,
            ),
            "lance.media.status_missing_root",
        ),
        (
            card(
                MediaItemStatus::CorruptOrUnsupported {
                    reason: "truncated".into(),
                },
                None,
                false,
            ),
            "lance.media.status_corrupt",
        ),
        (
            card(MediaItemStatus::Valid, Some(MediaKind::Bmp), true),
            "lance.media.preview_unsupported",
        ),
        (
            card(MediaItemStatus::Valid, Some(MediaKind::Png), false),
            "lance.media.preview_too_large",
        ),
    ];
    for (card, expected) in &cases {
        assert_eq!(placeholder_key(card, false), *expected);
    }
    let png = card(MediaItemStatus::Valid, Some(MediaKind::Png), true);
    assert_eq!(placeholder_key(&png, false), "lance.media.preview_decoding");
    assert_eq!(placeholder_key(&png, true), "lance.media.preview_evicted");
}

#[test]
fn filter_file_sits_next_to_its_manifest() {
    let manifest = Path::new("/tmp/exports/products-media-review.jsonl");
    assert_eq!(
        filter_path_for(manifest),
        PathBuf::from("/tmp/exports/products-media-review-filter.json")
    );
    assert_eq!(
        filter_path_for(Path::new("review.jsonl")),
        PathBuf::from("review-filter.json")
    );
}

#[test]
fn review_reason_details_carry_data_not_labels() {
    let reason = ReviewReason::NearDuplicateCandidate {
        anchor_id: "product-0003".into(),
        distance_milli: 1250,
    };
    let _english = crate::localization::test_language(sqlly_i18n::Language::English);
    assert_eq!(review_reason_detail(&reason), "product-0003 (1.2500)");
}

/// The sixth critique: the Review queue's Detail column showed the
/// engine's "invalid value for `media`: …" text. Detail now says the
/// problem as the gallery card does; the engine's text moves to the last
/// column.
#[test]
fn review_detail_states_the_problem_and_keeps_the_engine_text_apart() {
    let raw = "invalid value for `media`: PNG image is truncated or malformed";
    let reason = ReviewReason::CorruptOrBlocked { detail: raw.into() };
    let status = MediaItemStatus::CorruptOrUnsupported { reason: raw.into() };
    let (words, original) = review_detail(&reason, Some(&status), &[]);
    assert_eq!(
        words,
        crate::localization::format(
            "lance.media.status_unreadable_truncated",
            &[("format", "PNG")]
        )
    );
    assert!(!words.contains("invalid value"), "{words}");
    assert_eq!(original.as_deref(), Some(raw));
    // Without the item in the gallery the engine text is still read.
    assert_eq!(review_detail(&reason, None, &[]).0, words);
    let blocked = MediaItemStatus::BlockedRemoteUri {
        reason: "remote media is disabled".into(),
    };
    assert_eq!(
        review_detail(&reason, Some(&blocked), &[]).0,
        text("lance.media.status_blocked_remote")
    );
    // Other reasons are plain data and have no engine message.
    let mismatch = ReviewReason::LabelMismatch {
        stored: "cat".into(),
        expected: "dog".into(),
    };
    assert_eq!(
        review_detail(&mismatch, None, &[]),
        ("cat -> dog".into(), None)
    );
    // An exact duplicate names its twin; the hash moves to the last column.
    let duplicate = ReviewReason::ExactByteDuplicate {
        sha256: "ab".repeat(32),
    };
    let (words, original) = review_detail(&duplicate, None, &["product-0001".to_string()]);
    assert_eq!(
        words,
        crate::localization::format(
            "lance.media.review_same_bytes_as",
            &[("id", "product-0001")]
        )
    );
    assert_eq!(original, Some("ab".repeat(32)));
    let (words, _) = review_detail(
        &duplicate,
        None,
        &[
            "product-0001".to_string(),
            "product-0007".to_string(),
            "product-0009".to_string(),
        ],
    );
    assert_eq!(
        words,
        crate::localization::format(
            "lance.media.review_same_bytes_as_more",
            &[("id", "product-0001"), ("count", "2")]
        )
    );
    // Without the group, the hash stays in Detail as before.
    assert_eq!(
        review_detail(&duplicate, None, &[]),
        ("ab".repeat(32), None)
    );
}

#[test]
fn decode_reports_unsupported_bytes_instead_of_panicking() {
    assert!(decode_thumbnail(b"not an image").is_err());
}

fn encoded(format: image::ImageFormat) -> Vec<u8> {
    let pixels =
        image::RgbImage::from_fn(40, 20, |x, y| image::Rgb([x as u8 * 6, y as u8 * 12, 90]));
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(pixels)
        .write_to(&mut bytes, format)
        .unwrap();
    bytes.into_inner()
}

#[test]
fn jpeg_gif_and_webp_photos_decode_to_thumbnails() {
    for format in [
        image::ImageFormat::Png,
        image::ImageFormat::Jpeg,
        image::ImageFormat::Gif,
        image::ImageFormat::WebP,
    ] {
        let bytes = encoded(format);
        let descriptor = sqlly_lance::media::inspect_bytes(&bytes).unwrap();
        assert!(decodable(descriptor.kind), "{format:?}");
        let (_, width, height) = decode_thumbnail(&bytes).unwrap_or_else(|error| {
            panic!(
                "{format:?} did not decode: {}",
                crate::localization::message(&error)
            )
        });
        assert_eq!((width, height), (40, 20), "{format:?}");
    }
}

#[test]
fn a_cut_off_image_fails_to_decode_and_reads_as_unreadable() {
    let bytes = encoded(image::ImageFormat::Png);
    let error =
        crate::localization::message(decode_thumbnail(&bytes[..bytes.len() / 2]).unwrap_err());
    assert!(!error.is_empty());
    let descriptor = sqlly_lance::media::inspect_bytes(&bytes).unwrap();
    let status = undecodable_status(Some(&descriptor), &error);
    let unreadable = unreadable_image(&status).expect("flagged as unreadable");
    assert_eq!(unreadable.truncated_format.as_deref(), Some("PNG"));
    assert!(unreadable.detail.contains(&error));
    assert_eq!(status_key(&status), "lance.media.status_corrupt");
}

#[test]
fn decode_no_pixels_catalog_key_resolves_to_localized_text() {
    let message = crate::localization::deferred_text("lance.media.decode_no_pixels");
    let rendered = crate::localization::message(&message);
    assert!(!rendered.is_empty() && !rendered.starts_with("lance."));
}

#[test]
fn deferred_decode_error_resolves_card_status_at_render_time() {
    let mut item = card(MediaItemStatus::Valid, Some(MediaKind::Png), true);
    assert!(!card_has_status(&item));
    item.decode_error = Some(crate::localization::deferred_text(
        "lance.media.decode_no_pixels",
    ));
    assert!(card_has_status(&item));
    assert_eq!(item.status, MediaItemStatus::Valid);
    let resolved = resolved_card_status(&item);
    assert_eq!(status_key(&resolved), "lance.media.status_corrupt");
    let unreadable = unreadable_image(&resolved).expect("flagged as unreadable");
    assert_eq!(unreadable.truncated_format.as_deref(), Some("PNG"));
    assert!(
        unreadable
            .detail
            .contains(&crate::localization::text("lance.media.decode_no_pixels"))
    );
}

#[test]
fn a_gallery_reload_posts_its_status_only_on_the_gallery_tab() {
    use super::render::gallery_loaded_status;
    assert_eq!(
        gallery_loaded_status(MediaSection::Gallery),
        Some("lance.media.gallery_loaded")
    );
    // A label write on Review reloads the gallery at the new head; the
    // reload must not post "Gallery loaded." over the Review tab.
    for section in MediaSection::ALL {
        if section != MediaSection::Gallery {
            assert_eq!(gallery_loaded_status(section), None);
        }
    }
}

#[test]
fn a_transient_status_stays_on_its_own_tab() {
    use super::render::status_after_switch;
    let loaded = Some("lance.media.gallery_loaded");
    assert_eq!(
        status_after_switch(loaded, MediaSection::Gallery, MediaSection::Gallery),
        loaded
    );
    for to in MediaSection::ALL {
        if to != MediaSection::Gallery {
            assert_eq!(status_after_switch(loaded, MediaSection::Gallery, to), None);
        }
    }
}

#[test]
fn gallery_version_shows_only_when_it_differs_from_the_tab() {
    use super::render::gallery_version_note;
    assert_eq!(gallery_version_note(Some(4), Some(4)), None);
    assert_eq!(gallery_version_note(Some(3), Some(4)), Some(3));
    assert_eq!(gallery_version_note(None, Some(4)), None);
    assert_eq!(gallery_version_note(Some(3), None), None);
}

#[test]
fn review_verdict_sentence_names_problems_or_says_clean() {
    use super::render_review::review_verdict_text;
    let issues = review_verdict_text(ReviewVerdict::Issues {
        duplicate_groups: 1,
        label_mismatches: 0,
        unreadable: 2,
        valid: 60,
        total: 63,
    });
    assert!(issues.contains("1 duplicate group,"), "{issues}");
    assert!(issues.contains("2 unreadable files"), "{issues}");
    assert!(!issues.contains("label mismatch"), "{issues}");
    assert!(issues.contains("60 of 63"), "{issues}");
    let clean = review_verdict_text(ReviewVerdict::Clean { valid: 64 });
    assert!(clean.contains("All 64 items"), "{clean}");
    assert_ne!(
        review_verdict_text(ReviewVerdict::NotLoaded),
        review_verdict_text(ReviewVerdict::Clean { valid: 0 })
    );
}
