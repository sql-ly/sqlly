//! Personal, local-only view state.
//!
//! [`PersonalView`] is the per-user overlay on top of the canonical document:
//! camera, selection, filters, minimap, theme and panel widths. It is
//! deliberately **not** part of [`crate::Diagram`] and never enters the
//! canonical hash or the collaboration protocol — two collaborators share one
//! document but never one viewport.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::coords::{LogicalPx, Point};
use crate::ids::{AreaId, EntityId, RelationshipId, SchemaId};

/// Camera state as the model stores it: a pan position plus a zoom factor.
///
/// The zoom clamp itself (0.05–4.0) lives in the geometry crate, which owns
/// camera math; the model just stores the value and normalizes it for
/// safety. `f64` is acceptable here because this struct is local-only and
/// never canonical.
#[derive(Copy, Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct CameraState {
    /// World position at the center of the viewport.
    pub pan: Point,
    /// Zoom factor, clamped to [`CameraState::ZOOM_RANGE`].
    pub zoom: f64,
}

impl CameraState {
    /// The allowed zoom range; mirrors the geometry crate's clamp so stored
    /// values are already valid when they reach it.
    pub const ZOOM_RANGE: (f64, f64) = (0.05, 4.0);

    /// The default camera: centered on the origin at 100% zoom.
    pub const fn default_view() -> Self {
        Self {
            pan: Point::ORIGIN,
            zoom: 1.0,
        }
    }

    /// True when the zoom is a finite value inside [`CameraState::ZOOM_RANGE`].
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.zoom.is_finite() && self.zoom >= Self::ZOOM_RANGE.0 && self.zoom <= Self::ZOOM_RANGE.1
    }
}

impl Default for CameraState {
    fn default() -> Self {
        Self::default_view()
    }
}

/// What the user has hidden from the canvas. Filtering never destroys
/// objects — the hidden things stay in the document.
#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ViewFilters {
    /// Schemas hidden from the canvas.
    pub hidden_schemas: Vec<SchemaId>,
    /// Areas hidden from the canvas (members with them).
    pub hidden_areas: Vec<AreaId>,
    /// Individual entities hidden from the canvas.
    pub hidden_entities: Vec<EntityId>,
    /// Whether relationship edges are hidden entirely.
    pub hide_relationships: bool,
}

/// UI theme preference.
#[derive(
    Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ThemePreference {
    /// Follow the operating system setting.
    #[default]
    System,
    /// Force the light theme.
    Light,
    /// Force the dark theme.
    Dark,
}

/// Per-user viewport and workspace state: camera, selection, filters,
/// minimap, theme and panel widths.
///
/// Local only: never canonical, never synchronized, never hashed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PersonalView {
    /// Camera position and zoom.
    pub camera: CameraState,
    /// Currently selected entities, in selection order (the order matters
    /// for group operations like align and distribute).
    pub selection: Vec<EntityId>,
    /// Currently selected relationship edges.
    pub selected_relationships: Vec<RelationshipId>,
    /// Active canvas filters.
    pub filters: ViewFilters,
    /// Whether the minimap panel is visible.
    pub show_minimap: bool,
    /// UI theme preference.
    pub theme: ThemePreference,
    /// Docked panel widths by panel name, in fixed-point logical pixels.
    pub panel_widths: BTreeMap<String, LogicalPx>,
}

impl PersonalView {
    /// The out-of-the-box view: default camera, empty selection, no filters,
    /// minimap visible, system theme.
    pub fn default_view() -> Self {
        Self {
            camera: CameraState::default_view(),
            selection: Vec::new(),
            selected_relationships: Vec::new(),
            filters: ViewFilters::default(),
            show_minimap: true,
            theme: ThemePreference::default(),
            panel_widths: BTreeMap::new(),
        }
    }

    /// A copy with unsafe values repaired: non-finite or out-of-range zoom
    /// becomes the default, and panel widths outside the coordinate range
    /// are dropped. Useful when loading a hand-edited or older file.
    #[must_use]
    pub fn normalized(&self) -> Self {
        let mut view = self.clone();
        if !view.camera.is_valid() {
            view.camera = CameraState::default_view();
        }
        view.panel_widths
            .retain(|_panel, width| width.is_in_range() && width.0 >= 0);
        view
    }
}

impl Default for PersonalView {
    fn default() -> Self {
        Self::default_view()
    }
}
