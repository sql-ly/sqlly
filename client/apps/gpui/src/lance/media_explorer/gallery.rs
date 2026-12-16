//! Loading the gallery, filtering it, and decoding visible thumbnails off
//! the UI thread.

use super::*;

impl MediaExplorerView {
    pub(super) fn load(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let table = self.table.clone();
        let version = self.version;
        self.spawn_operation(
            |this| &mut this.load_operation,
            move |cancellation| async move { backend.schema(&table, version, cancellation).await },
            |this, generation, result, cx| match result {
                Ok(schema) => {
                    if !this.load_operation.succeed(generation) {
                        return;
                    }
                    this.errors.load = None;
                    this.form.set_schema(&schema, None);
                    this.schema = Some(schema);
                    this.controls_dirty = true;
                    this.invalidate_gallery();
                    this.load_gallery(cx);
                }
                Err(error) => {
                    if Self::fail(
                        &mut this.errors.load,
                        &mut this.load_operation,
                        generation,
                        error,
                    ) {
                        cx.notify();
                    }
                }
            },
            cx,
        );
    }

    pub(super) fn historical(&self) -> bool {
        self.version.is_some()
    }

    pub(super) fn label_options_for(&self, schema: &LabSchema) -> Vec<String> {
        label_candidates(schema, self.form.id_column.as_deref())
            .into_iter()
            .filter(|column| Some(*column) != self.form.source_column.as_deref())
            .map(ToOwned::to_owned)
            .collect()
    }

    pub(super) fn invalidate_gallery(&mut self) {
        self.gallery = None;
        self.gallery_index_by_id.clear();
        self.drop_similarity();
        self.reasons.clear();
        self.label_values.clear();
        self.filter = GalleryFilter::All;
        self.items.clear();
        self.items_revision = self.items_revision.wrapping_add(1);
        self.list_grid = None;
        self.review_grid = None;
        self.reset_label_preview();
        self.clear_thumbnails();
    }

    pub(super) fn drop_similarity(&mut self) {
        self.similarity = None;
        self.neighbor_grid = None;
        if let Some(gallery) = self.gallery.clone() {
            self.reasons = review_reasons(&gallery, None);
            self.refresh_after_reasons(&gallery);
        }
    }

    pub(super) fn clear_thumbnails(&mut self) {
        self.thumbnails.clear();
        self.thumbnail_sizes.clear();
        self.thumbnail_cache.clear();
        self.decoded.clear();
        self.decoding.clear();
        self.decode_errors.clear();
        self.decode_tasks.clear();
    }

    pub(super) fn refresh_after_reasons(&mut self, gallery: &MediaGalleryReport) {
        self.items = cards(
            &filter_items(&gallery.items, &self.filter, &self.reasons),
            gallery,
        );
        for card in &mut self.items {
            if card.status == MediaItemStatus::Valid
                && let Some(reason) = self.decode_errors.get(&card.id)
            {
                card.decode_error = Some(reason.clone());
            }
        }
        self.items_revision = self.items_revision.wrapping_add(1);
    }

    pub(super) fn load_gallery(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let Some(schema) = self.schema.clone() else {
            return;
        };
        let table = self.table.clone();
        let version = self.version;
        let remote_policy = match self.extras.remote.policy() {
            Ok(policy) => policy,
            Err(message) => {
                self.extras.remote_error = Some(message);
                cx.notify();
                return;
            }
        };
        match self.form.request(&table, version, &schema) {
            Ok(mut request) => {
                request.remote_policy = remote_policy;
                self.validation = None;
                self.status = None;
                self.spawn_operation(
                    |this| &mut this.gallery_operation,
                    move |cancellation| async move { backend.gallery(request, cancellation).await },
                    |this, generation, result, cx| match result {
                        Ok(report) => {
                            if !this.gallery_operation.succeed(generation) {
                                return;
                            }
                            this.errors.gallery = None;
                            this.apply_gallery(report, cx);
                            cx.notify();
                        }
                        Err(error) => {
                            if Self::fail(
                                &mut this.errors.gallery,
                                &mut this.gallery_operation,
                                generation,
                                error,
                            ) {
                                cx.notify();
                            }
                        }
                    },
                    cx,
                );
            }
            Err(error) => {
                self.validation = Some(error);
                cx.notify();
            }
        }
    }

    pub(super) fn apply_gallery(&mut self, report: MediaGalleryReport, cx: &mut Context<Self>) {
        self.drop_similarity();
        self.clear_thumbnails();
        let report = Arc::new(report);
        self.gallery_index_by_id = report
            .items
            .iter()
            .enumerate()
            .map(|(index, item)| (item.id.clone(), index))
            .collect();
        self.reasons = review_reasons(&report, None);
        self.label_values = label_values(&report.items);
        if let GalleryFilter::Label(label) = &self.filter
            && !self.label_values.contains(label)
        {
            self.filter = GalleryFilter::All;
        }
        self.refresh_after_reasons(&report);
        self.gallery = Some(report);
        self.form_open = false;
        self.controls_dirty = true;
        self.rebuild_list_grid(cx);
        self.rebuild_review_grid(cx);
        self.prune_label_selection(cx);
        self.status = super::render::gallery_loaded_status(self.section);
        self.schedule_decodes(cx);
    }

    pub(super) fn set_filter(&mut self, filter: GalleryFilter, cx: &mut Context<Self>) {
        self.filter = filter;
        if let Some(gallery) = self.gallery.clone() {
            self.refresh_after_reasons(&gallery);
        }
        self.rebuild_list_grid(cx);
        self.schedule_decodes(cx);
        cx.notify();
    }

    pub(super) fn set_gallery_view(&mut self, view: GalleryView, cx: &mut Context<Self>) {
        self.gallery_view = view;
        if view == GalleryView::List {
            self.rebuild_list_grid(cx);
        }
        self.schedule_decodes(cx);
        cx.notify();
    }

    /// Decodes the next small batch of visible previews off the UI thread.
    /// Items are decoded once per gallery load, so an evicted thumbnail is
    /// never re-decoded in a loop.
    pub(super) fn schedule_decodes(&mut self, cx: &mut Context<Self>) {
        if self.closed
            || self.section != MediaSection::Gallery
            || self.gallery_view != GalleryView::Cards
            || self.decoding.len() >= DECODE_BATCH * 2
        {
            return;
        }
        let Some(gallery) = self.gallery.as_ref() else {
            return;
        };
        // Only what the wall painted (plus a lookahead row) is decoded; before
        // the first paint that is the first couple of rows.
        let visible = if self.visible_rows.is_empty() {
            0..2
        } else {
            self.visible_rows.clone()
        };
        let window = decode_window(visible, self.cards_per_row, self.items.len());
        let mut batch = Vec::new();
        for card in &self.items[window] {
            if batch.len() >= DECODE_BATCH {
                break;
            }
            if self.decoded.contains(&card.id) || self.decoding.contains(&card.id) {
                continue;
            }
            let Some(item) = self
                .gallery_index_by_id
                .get(&card.id)
                .and_then(|&index| gallery.items.get(index))
            else {
                continue;
            };
            if preview_plan(item) != PreviewPlan::Decode {
                continue;
            }
            let Some(bytes) = item.preview_bytes.clone() else {
                continue;
            };
            batch.push((card.id.clone(), bytes));
        }
        if batch.is_empty() {
            return;
        }
        self.decoding.extend(batch.iter().map(|(id, _)| id.clone()));
        let task = cx.background_spawn(async move {
            batch
                .into_iter()
                .map(|(id, bytes)| DecodeBatch {
                    id,
                    image: decode_thumbnail(&bytes),
                })
                .collect::<Vec<_>>()
        });
        // At most two batches are in flight (see the guard above), so the
        // finished handles kept here stay bounded until the next reload.
        self.decode_tasks.retain(|task| !task.is_ready());
        self.decode_tasks.push(cx.spawn(async move |this, cx| {
            let decoded = task.await;
            this.update(cx, |this, cx| this.apply_decoded(decoded, cx))
                .ok();
        }));
    }

    pub(super) fn apply_decoded(&mut self, decoded: Vec<DecodeBatch>, cx: &mut Context<Self>) {
        for DecodeBatch { id, image } in decoded {
            self.decoding.remove(&id);
            // A reloaded gallery no longer knows this item; drop the pixels.
            if !self.gallery_index_by_id.contains_key(&id) {
                continue;
            }
            self.decoded.insert(id.clone());
            let image = match image {
                Ok(image) => Some(image),
                Err(reason) => {
                    self.mark_undecodable(&id, reason);
                    None
                }
            };
            if let Some((image, width, height)) = image {
                let evicted = self.thumbnail_cache.insert(&id, width, height);
                for evicted in evicted {
                    self.thumbnails.remove(&evicted);
                    self.thumbnail_sizes.remove(&evicted);
                }
                self.thumbnails.insert(id.clone(), image);
                self.thumbnail_sizes.insert(id, (width, height));
            }
        }
        self.schedule_decodes(cx);
        cx.notify();
    }

    /// A header that sniffed fine but whose pixels would not decode: the
    /// card shows the unreadable-image status (with the decoder's reason on
    /// hover) instead of a preview that never arrives.
    fn mark_undecodable(&mut self, id: &str, reason: sqlly_core::DisplayMessage) {
        self.decode_errors.insert(id.to_owned(), reason.clone());
        let Some(card) = self.items.iter_mut().find(|card| card.id == id) else {
            return;
        };
        if card.status == MediaItemStatus::Valid {
            card.decode_error = Some(reason);
            self.items_revision = self.items_revision.wrapping_add(1);
        }
    }

    pub(super) fn select_card(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(card) = self.items.get(index) else {
            return;
        };
        let anchor_id = card.id.clone();
        self.anchor_id = Some(anchor_id);
        self.carried_id = self.carried_selection(cx);
        self.section = MediaSection::Neighbors;
        self.status = None;
        self.load_neighbors(cx);
    }
}

/// Decodes a PNG, JPEG, GIF (first frame) or WebP off the UI thread and
/// returns a BGRA thumbnail plus its pixel size. The decoder is capped at
/// the preview pixel budget, so a header that lies about its size cannot
/// allocate past it. A decode failure comes back as the decoder's reason,
/// which the card then shows as an unreadable image.
pub(super) fn decode_thumbnail(
    bytes: &[u8],
) -> Result<(Arc<RenderImage>, u32, u32), sqlly_core::DisplayMessage> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| sqlly_core::DisplayMessage::raw(error.to_string()))?;
    let mut limits = image::Limits::default();
    let edge = u32::try_from(media_explorer_model::MAX_PREVIEW_PIXELS.isqrt()).unwrap_or(u32::MAX);
    limits.max_image_width = Some(edge);
    limits.max_image_height = Some(edge);
    limits.max_alloc = Some(media_explorer_model::MAX_PREVIEW_PIXELS.saturating_mul(4) * 2);
    reader.limits(limits);
    let image = reader
        .decode()
        .map_err(|error| sqlly_core::DisplayMessage::raw(error.to_string()))?;
    let rgba = image.to_rgba8();
    let (width, height) = thumbnail_size(rgba.width(), rgba.height(), THUMBNAIL_EDGE);
    if width == 0 || height == 0 {
        return Err(crate::localization::deferred_text(
            "lance.media.decode_no_pixels",
        ));
    }
    let mut bgra = image::imageops::thumbnail(&rgba, width, height);
    for pixel in bgra.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    let width = bgra.width();
    let height = bgra.height();
    Ok((
        Arc::new(RenderImage::new([image::Frame::new(bgra)])),
        width,
        height,
    ))
}
