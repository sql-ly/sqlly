//! Similarity search around an anchor item and the review grids.

use super::*;

impl MediaExplorerView {
    pub(super) fn load_neighbors(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let Some(gallery) = self.gallery.clone() else {
            self.status = Some("lance.media.load_gallery_first");
            cx.notify();
            return;
        };
        let Some(anchor_id) = self.anchor_id.clone() else {
            return;
        };
        let Some(schema) = self.schema.clone() else {
            return;
        };
        match self.form.similarity_request(&anchor_id, &schema) {
            Ok(request) => {
                self.validation = None;
                self.spawn_operation(
                    |this| &mut this.similar_operation,
                    move |cancellation| async move {
                        backend.similar(request, &gallery, cancellation).await
                    },
                    |this, generation, result, cx| match result {
                        Ok(report) => {
                            if !this.similar_operation.succeed(generation) {
                                return;
                            }
                            this.errors.similar = None;
                            this.apply_similarity(report, cx);
                            cx.notify();
                        }
                        Err(error) => {
                            if Self::fail(
                                &mut this.errors.similar,
                                &mut this.similar_operation,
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

    pub(super) fn apply_similarity(
        &mut self,
        report: MediaSimilarityReport,
        cx: &mut Context<Self>,
    ) {
        self.similarity = Some(report.clone());
        if let Some(gallery) = self.gallery.clone() {
            self.reasons = review_reasons(&gallery, Some(&report));
            self.refresh_after_reasons(&gallery);
            self.rebuild_review_grid(cx);
        }
        self.neighbor_grid = neighbor_grid(&neighbor_rows(&report.hits), cx);
        self.status = Some("lance.media.neighbors_loaded");
    }

    /// Makes the row selected in the neighbours grid the new anchor.
    pub(super) fn anchor_on_selected_neighbor(&mut self, cx: &mut Context<Self>) {
        let Some(grid) = self.neighbor_grid.clone() else {
            self.status = Some("lance.media.select_neighbor_first");
            cx.notify();
            return;
        };
        let Some(index) = selected_source_row(&grid, cx) else {
            self.status = Some("lance.media.select_neighbor_first");
            cx.notify();
            return;
        };
        let Some(report) = self.similarity.as_ref() else {
            return;
        };
        let Some(hit) = report.hits.get(index) else {
            return;
        };
        // Neighbors are searched from the anchor's loaded vector, so a hit
        // outside the loaded gallery can't take its place.
        let loaded = self.gallery_index_by_id.contains_key(&hit.id);
        if !loaded {
            self.status = Some("lance.media.neighbor_not_loaded");
            cx.notify();
            return;
        }
        let anchor_id = hit.id.clone();
        self.anchor_id = Some(anchor_id);
        self.carried_id = self.carried_selection(cx);
        self.status = None;
        self.load_neighbors(cx);
    }

    pub(super) fn back_to_gallery(&mut self, cx: &mut Context<Self>) {
        self.show_section(MediaSection::Gallery, cx);
        cx.notify();
    }

    pub(super) fn rebuild_list_grid(&mut self, cx: &mut Context<Self>) {
        self.list_grid = if self.gallery_view == GalleryView::List {
            list_grid(&self.items, cx)
        } else {
            None
        };
    }

    pub(super) fn rebuild_review_grid(&mut self, cx: &mut Context<Self>) {
        self.review_grid = self.gallery.as_ref().and_then(|gallery| {
            let status_of = |id: &str| {
                self.gallery_index_by_id
                    .get(id)
                    .and_then(|&index| gallery.items.get(index))
                    .map(|item| item.status.clone())
            };
            review_grid(
                &review_rows(gallery, self.similarity.as_ref()),
                status_of,
                |row| same_bytes_as(gallery, row),
                cx,
            )
        });
    }
}
