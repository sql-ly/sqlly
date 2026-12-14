//! Deterministic automatic layout: connected components, SCC cycle handling,
//! DAG layering, barycentric ordering, spacing from card sizes, optional area
//! grouping, and component packing (Spec §9 "Automatic layout").
//!
//! `layout` is a pure function with no system state: identical inputs produce
//! identical output regardless of call order, iteration order of the input
//! slices, or platform. Tie-breaks resolve to node ID throughout.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use petgraph::algo::condensation;
use petgraph::graph::{DiGraph, NodeIndex};
use petgraph::visit::EdgeRef;
use rstar::{AABB, RTree, RTreeObject};

use crate::Cancelled;
use crate::fixed::{Fixed, Point, Rect, Size, UNITS_PER_PIXEL};

/// Node placement mode.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum LayoutMode {
    /// Sugiyama-style: DAG layering of the SCC condensation, barycentric
    /// ordering; edges flow from sources (top) toward sinks (bottom).
    #[default]
    DependencyLayered,
    /// Even grid ordered by node ID, ignoring edge directions entirely.
    CompactGrid,
}

/// Card size used when `sizes` has no entry for a node, and the size each
/// dimension clamps to when a given size is not positive.
pub const DEFAULT_NODE_SIZE: Size = Size::new(
    Fixed::from_raw(200 * UNITS_PER_PIXEL),
    Fixed::from_raw(120 * UNITS_PER_PIXEL),
);

/// Options for [`layout`]. Generic over the node ID because the hidden, pin,
/// and area-group sets name nodes.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct LayoutOptions<N: Copy + Ord> {
    /// Placement mode.
    pub mode: LayoutMode,
    /// Gap between cards in the same layer (and grid cells).
    pub node_gap: Fixed,
    /// Vertical gap between layers, and between packed component rows.
    pub layer_gap: Fixed,
    /// Hidden nodes: omitted from the output and from the layout graph
    /// entirely; edges touching them are dropped. Compact cards simply carry
    /// smaller sizes.
    pub hidden: BTreeSet<N>,
    /// Locked nodes: placed at exactly these positions, never moved, treated
    /// as obstacles during packing. Edges touching pinned nodes do not
    /// influence layering.
    pub pins: BTreeMap<N, Point>,
    /// Optional area/group memberships: when non-empty, visible unpinned
    /// members of each group are laid out cohesively inside a disjoint block
    /// so area bounding boxes do not overlap one another or ungrouped nodes.
    pub groups: Vec<Vec<N>>,
}

impl<N: Copy + Ord> Default for LayoutOptions<N> {
    fn default() -> Self {
        LayoutOptions {
            mode: LayoutMode::default(),
            node_gap: Fixed::from_raw(24 * UNITS_PER_PIXEL),
            layer_gap: Fixed::from_raw(48 * UNITS_PER_PIXEL),
            hidden: BTreeSet::new(),
            pins: BTreeMap::new(),
            groups: Vec::new(),
        }
    }
}

impl<N: Copy + Ord> LayoutOptions<N> {
    /// Attaches area/group memberships to these layout options.
    pub fn with_groups(mut self, groups: Vec<Vec<N>>) -> Self {
        self.groups = groups;
        self
    }
}

/// Row-wrap threshold for component packing: a new row starts when adding the
/// next block would push the row's width-to-height aspect past this value.
const MAX_ROW_ASPECT: f64 = 8.0;

/// Dense layer buckets for one component (indexed by layer number).
type LayerVec = Vec<Vec<usize>>;

/// One packed component: its sorted node list plus its dense layered layout.
type ComponentBlock = (Vec<usize>, LayerVec);

/// Barycentric ordering sweep count (alternating top-down / bottom-up).
const BARYCENTER_PASSES: usize = 8;

/// Upper bound on the pin-collision resolution scan per placed block; the
/// downward shifts are monotonic, so this is only a safety bound.
const PIN_RESOLVE_LIMIT: usize = 4096;

/// Computes positions for `nodes` connected by directed `edges` (duplicates
/// and self-loops are ignored). `sizes` supplies card extents; missing entries
/// and non-positive dimensions fall back to [`DEFAULT_NODE_SIZE`]. `progress`
/// is polled at each stage with a 0.0..=1.0 fraction; **returning false
/// cancels** and yields [`Cancelled`].
///
/// The result contains every non-hidden node present in `nodes`: free nodes at
/// computed positions, pinned nodes at their pinned positions. Hidden nodes
/// (even if also present in `pins`) and pin entries for IDs absent from
/// `nodes` are excluded. Coordinates land in a fresh frame anchored at the
/// origin, or at the active pinned nodes' bounding box when pins exist; callers
/// translate if they want to preserve another anchor.
pub fn layout<N: Copy + Ord>(
    nodes: &[N],
    edges: &[(N, N)],
    sizes: &BTreeMap<N, Size>,
    options: &LayoutOptions<N>,
    progress: &dyn Fn(f32) -> bool,
) -> Result<BTreeMap<N, Point>, Cancelled> {
    stage(progress, 0.0)?;

    // Only non-hidden nodes present in `nodes` participate or appear in output.
    let mut visible_nodes: Vec<N> = if options.hidden.is_empty() {
        nodes.to_vec()
    } else {
        nodes
            .iter()
            .copied()
            .filter(|n| !options.hidden.contains(n))
            .collect()
    };
    visible_nodes.sort_unstable();
    visible_nodes.dedup();

    let active_pins: BTreeMap<N, Point> = if options.pins.is_empty() {
        BTreeMap::new()
    } else {
        options
            .pins
            .iter()
            .filter(|(n, _)| visible_nodes.binary_search(n).is_ok())
            .map(|(&n, &p)| (n, p))
            .collect()
    };
    let ids: Vec<N> = if active_pins.is_empty() {
        visible_nodes
    } else {
        visible_nodes
            .into_iter()
            .filter(|n| !active_pins.contains_key(n))
            .collect()
    };

    // Precompute sanitized node sizes once in dense index order.
    let node_sizes: Vec<Size> = ids
        .iter()
        .map(|id| sanitize_size(sizes.get(id).copied().unwrap_or(DEFAULT_NODE_SIZE)))
        .collect();

    // Canonicalize optional area/group memberships to disjoint sorted index
    // lists independent of input group/member ordering.
    let canonical_groups = canonicalize_groups(&options.groups, &ids);

    // Deduplicated edges over live (unpinned, visible) nodes; self-loops never
    // affect placement. Skip edge normalization when running plain CompactGrid.
    let edge_list: Vec<(usize, usize)> =
        if options.mode == LayoutMode::CompactGrid && canonical_groups.is_empty() {
            Vec::new()
        } else {
            let mut list: Vec<(usize, usize)> = Vec::with_capacity(edges.len());
            for (from, to) in edges {
                if let (Ok(f), Ok(t)) = (ids.binary_search(from), ids.binary_search(to))
                    && f != t
                {
                    list.push((f, t));
                }
            }
            list.sort_unstable();
            list.dedup();
            list
        };

    stage(progress, 0.05)?;

    let mut positions: Vec<Point> = vec![Point::ORIGIN; ids.len()];
    if !canonical_groups.is_empty() {
        layout_grouped(
            ids.len(),
            &edge_list,
            &node_sizes,
            sizes,
            &active_pins,
            options,
            &canonical_groups,
            progress,
            &mut positions,
        )?;
    } else {
        match options.mode {
            LayoutMode::CompactGrid => layout_grid(
                &node_sizes,
                sizes,
                &active_pins,
                options,
                progress,
                &mut positions,
            ),
            LayoutMode::DependencyLayered => layout_layered(
                ids.len(),
                &edge_list,
                &node_sizes,
                sizes,
                &active_pins,
                options,
                progress,
                &mut positions,
            ),
        }?;
    }

    // Assemble output: active pinned nodes at their pins, free nodes at computed spots.
    let mut out = active_pins;
    for (i, id) in ids.iter().enumerate() {
        out.insert(*id, positions[i]);
    }

    stage(progress, 1.0)?;
    Ok(out)
}

/// Clamps non-positive dimensions back to [`DEFAULT_NODE_SIZE`].
#[inline]
fn sanitize_size(d: Size) -> Size {
    Size::new(
        if d.w > Fixed::ZERO {
            d.w
        } else {
            DEFAULT_NODE_SIZE.w
        },
        if d.h > Fixed::ZERO {
            d.h
        } else {
            DEFAULT_NODE_SIZE.h
        },
    )
}

/// Canonicalizes caller-supplied groups into deterministic, disjoint, nonempty
/// sorted index lists over live nodes.
fn canonicalize_groups<N: Copy + Ord>(groups: &[Vec<N>], ids: &[N]) -> Vec<Vec<usize>> {
    if groups.is_empty() {
        return Vec::new();
    }
    let mut raw: Vec<Vec<usize>> = groups
        .iter()
        .filter_map(|g| {
            let mut members: Vec<usize> =
                g.iter().filter_map(|n| ids.binary_search(n).ok()).collect();
            if members.is_empty() {
                None
            } else {
                members.sort_unstable();
                members.dedup();
                Some(members)
            }
        })
        .collect();
    raw.sort();
    let mut seen = vec![false; ids.len()];
    let mut out: Vec<Vec<usize>> = Vec::with_capacity(raw.len());
    for g in raw {
        let unique: Vec<usize> = g
            .into_iter()
            .filter(|&n| {
                if seen[n] {
                    false
                } else {
                    seen[n] = true;
                    true
                }
            })
            .collect();
        if !unique.is_empty() {
            out.push(unique);
        }
    }
    out
}

/// Computes connected components over `0..node_count` using `edge_list`,
/// returned in ascending minimum-node order with each component sorted.
fn connected_components(node_count: usize, edge_list: &[(usize, usize)]) -> Vec<Vec<usize>> {
    let mut undirected: Vec<Vec<usize>> = vec![Vec::new(); node_count];
    for &(f, t) in edge_list {
        undirected[f].push(t);
        undirected[t].push(f);
    }
    let mut components: Vec<Vec<usize>> = Vec::new();
    let mut comp_of = vec![usize::MAX; node_count];
    let mut frontier = Vec::new();
    for start in 0..node_count {
        if comp_of[start] != usize::MAX {
            continue;
        }
        let comp_id = components.len();
        let mut comp = Vec::new();
        frontier.push(start);
        comp_of[start] = comp_id;
        while let Some(n) = frontier.pop() {
            comp.push(n);
            for &nb in &undirected[n] {
                if comp_of[nb] == usize::MAX {
                    comp_of[nb] = comp_id;
                    frontier.push(nb);
                }
            }
        }
        comp.sort_unstable();
        components.push(comp);
    }
    components
}

/// Returns true when row-packed blocks with gaps `(h_gap, v_gap)` and no pins
/// are mathematically guaranteed to be strictly disjoint without overflow, so
/// conflict tracking and `resolve_conflicts` can be skipped completely.
fn can_skip_row_pack_conflicts(
    node_sizes: &[Size],
    h_gap: Fixed,
    v_gap: Fixed,
    has_pins: bool,
) -> bool {
    if has_pins || h_gap <= Fixed::ZERO || v_gap <= Fixed::ZERO {
        return false;
    }
    let n = node_sizes.len() as i64;
    if n == 0 {
        return true;
    }
    let mut max_w = 0i64;
    let mut max_h = 0i64;
    for s in node_sizes {
        max_w = max_w.max(s.w.raw());
        max_h = max_h.max(s.h.raw());
    }
    let w_ok = max_w
        .checked_add(h_gap.raw())
        .and_then(|step| step.checked_mul(n))
        .is_some();
    let h_ok = max_h
        .checked_add(v_gap.raw())
        .and_then(|step| step.checked_mul(n))
        .is_some();
    w_ok && h_ok
}

/// Even grid by node ID; each node is placed individually and nudged out of
/// pinned rects, polling `progress` on every placement so cancellation responds
/// promptly.
fn layout_grid<N: Copy + Ord>(
    node_sizes: &[Size],
    sizes: &BTreeMap<N, Size>,
    active_pins: &BTreeMap<N, Point>,
    options: &LayoutOptions<N>,
    progress: &dyn Fn(f32) -> bool,
    positions: &mut [Point],
) -> Result<(), Cancelled> {
    let n = positions.len();
    if n == 0 {
        return Ok(());
    }
    let mut cols = 0usize;
    while cols * cols < n {
        cols += 1;
    }
    let (cell_w, cell_h) = node_sizes
        .iter()
        .fold((Fixed::ZERO, Fixed::ZERO), |(w, h), s| {
            (w.max(s.w), h.max(s.h))
        });

    let rows = n.div_ceil(cols);
    let col_step_checked = cell_w.raw().checked_add(options.node_gap.raw());
    let row_step_checked = cell_h.raw().checked_add(options.layer_gap.raw());
    let conflict_free = active_pins.is_empty()
        && options.node_gap > Fixed::ZERO
        && options.layer_gap > Fixed::ZERO
        && col_step_checked
            .and_then(|s| (cols as i64).checked_mul(s))
            .is_some()
        && row_step_checked
            .and_then(|s| (rows as i64).checked_mul(s))
            .is_some();

    let col_step = (cell_w + options.node_gap).raw();
    let row_step = (cell_h + options.layer_gap).raw();

    if conflict_free {
        for (i, pos) in positions.iter_mut().enumerate() {
            let (col, row) = (i % cols, i / cols);
            *pos = Point::new(
                Fixed::from_raw((col as i64).saturating_mul(col_step)),
                Fixed::from_raw((row as i64).saturating_mul(row_step)),
            );
            stage(progress, 0.05 + 0.90 * (i + 1) as f32 / n as f32)?;
        }
        return Ok(());
    }

    let pinned = pinned_rects(sizes, active_pins);
    let mut placed = ConflictIndex::from_initial(&pinned);
    for (i, pos) in positions.iter_mut().enumerate() {
        let (col, row) = (i % cols, i / cols);
        let candidate = Rect::new(
            Point::new(
                Fixed::from_raw((col as i64).saturating_mul(col_step)),
                Fixed::from_raw((row as i64).saturating_mul(row_step)),
            ),
            node_sizes[i],
        );
        let resolved = placed.resolve(candidate, options.node_gap);
        *pos = resolved.origin;
        placed.insert(resolved);
        stage(progress, 0.05 + 0.90 * (i + 1) as f32 / n as f32)?;
    }
    Ok(())
}

/// Area/group-aware layout: each canonical group is laid out cohesively into
/// its own local block, ungrouped nodes form their own block(s), and all blocks
/// are packed disjointly without overlapping one another or active pins.
#[allow(clippy::too_many_arguments)]
fn layout_grouped<N: Copy + Ord>(
    node_count: usize,
    edge_list: &[(usize, usize)],
    node_sizes: &[Size],
    sizes: &BTreeMap<N, Size>,
    active_pins: &BTreeMap<N, Point>,
    options: &LayoutOptions<N>,
    canonical_groups: &[Vec<usize>],
    progress: &dyn Fn(f32) -> bool,
    positions: &mut [Point],
) -> Result<(), Cancelled> {
    let mut in_group = vec![false; node_count];
    for g in canonical_groups {
        for &n in g {
            in_group[n] = true;
        }
    }
    let ungrouped: Vec<usize> = (0..node_count).filter(|&n| !in_group[n]).collect();

    let mut units: Vec<Vec<usize>> = canonical_groups.to_vec();
    if !ungrouped.is_empty() {
        match options.mode {
            LayoutMode::CompactGrid => units.push(ungrouped),
            LayoutMode::DependencyLayered => {
                // Split ungrouped nodes into connected components over edges
                // whose endpoints are both ungrouped.
                let mut local_idx = vec![usize::MAX; node_count];
                for (li, &gi) in ungrouped.iter().enumerate() {
                    local_idx[gi] = li;
                }
                let mut sub_edges: Vec<(usize, usize)> = Vec::new();
                for &(f, t) in edge_list {
                    let lf = local_idx[f];
                    let lt = local_idx[t];
                    if lf != usize::MAX && lt != usize::MAX {
                        sub_edges.push((lf, lt));
                    }
                }
                for comp in connected_components(ungrouped.len(), &sub_edges) {
                    let mut members: Vec<usize> =
                        comp.into_iter().map(|li| ungrouped[li]).collect();
                    members.sort_unstable();
                    units.push(members);
                }
            }
        }
    }
    units.sort_by_key(|u| u[0]);

    // Partition edges across units in a single O(V + E) pass.
    let mut unit_edges: Vec<Vec<(usize, usize)>> = vec![Vec::new(); units.len()];
    if options.mode == LayoutMode::DependencyLayered {
        let mut unit_of = vec![usize::MAX; node_count];
        let mut local_of = vec![0usize; node_count];
        for (ui, unit) in units.iter().enumerate() {
            for (li, &gi) in unit.iter().enumerate() {
                unit_of[gi] = ui;
                local_of[gi] = li;
            }
        }
        for &(f, t) in edge_list {
            let uf = unit_of[f];
            if uf != usize::MAX && uf == unit_of[t] {
                unit_edges[uf].push((local_of[f], local_of[t]));
            }
        }
    }

    let pinned = pinned_rects(sizes, active_pins);
    let pack_origin = Rect::bounding_rect(pinned.iter().copied())
        .map_or((0i64, 0i64), |r| (r.min_x().raw(), r.min_y().raw()));
    let group_gap = options.layer_gap.max(options.node_gap);
    let conflict_free =
        can_skip_row_pack_conflicts(node_sizes, group_gap, group_gap, !active_pins.is_empty());
    let mut placed = if conflict_free {
        None
    } else {
        Some(ConflictIndex::from_initial(&pinned))
    };

    let mut cursor_x = Fixed::from_raw(pack_origin.0);
    let mut cursor_y = Fixed::from_raw(pack_origin.1);
    let mut row_h = Fixed::ZERO;
    let total_units = units.len().max(1);

    for (ui, unit) in units.iter().enumerate() {
        let p_start = 0.05 + 0.90 * (ui as f32) / total_units as f32;
        let p_end = 0.05 + 0.90 * ((ui + 1) as f32) / total_units as f32;
        let (local, block) = layout_unit_local(
            unit,
            &unit_edges[ui],
            node_sizes,
            options,
            p_start,
            p_end,
            progress,
        )?;

        if ui > 0 && row_h > Fixed::ZERO {
            let row_w = (cursor_x - Fixed::from_raw(pack_origin.0)).to_f64();
            let next_aspect = (row_w + block.width().to_f64()) / row_h.max(block.height()).to_f64();
            if next_aspect > MAX_ROW_ASPECT {
                cursor_x = Fixed::from_raw(pack_origin.0);
                cursor_y = cursor_y + row_h + group_gap;
                row_h = Fixed::ZERO;
            }
        }

        let candidate = Rect::new(Point::new(cursor_x, cursor_y), block.size);
        let placed_rect = match placed.as_mut() {
            None => candidate,
            Some(index) => {
                let r = index.resolve(candidate, group_gap);
                index.insert(r);
                r
            }
        };
        let dx = placed_rect.min_x() - block.min_x();
        let dy = placed_rect.min_y() - block.min_y();
        for &(global_id, pt) in &local {
            positions[global_id] = pt.translate(dx, dy);
        }
        cursor_x = placed_rect.max_x() + group_gap;
        row_h = row_h.max(placed_rect.height());
        stage(progress, p_end)?;
    }

    Ok(())
}

/// Lays out one cohesive unit (group or ungrouped component) into a local
/// frame anchored at `(0, 0)` and returns `(vec of (global_index, local_pos), bbox)`.
fn layout_unit_local<N: Copy + Ord>(
    unit: &[usize],
    unit_edges: &[(usize, usize)],
    node_sizes: &[Size],
    options: &LayoutOptions<N>,
    progress_start: f32,
    progress_end: f32,
    progress: &dyn Fn(f32) -> bool,
) -> Result<(Vec<(usize, Point)>, Rect), Cancelled> {
    let n = unit.len();
    let mut local: Vec<(usize, Point)> = Vec::with_capacity(n);
    let mut block = Rect::default();
    if n == 0 {
        return Ok((local, block));
    }

    match options.mode {
        LayoutMode::CompactGrid => {
            let mut cols = 0usize;
            while cols * cols < n {
                cols += 1;
            }
            let (cell_w, cell_h) = unit.iter().fold((Fixed::ZERO, Fixed::ZERO), |(w, h), &gi| {
                let s = node_sizes[gi];
                (w.max(s.w), h.max(s.h))
            });
            let col_step = (cell_w + options.node_gap).raw();
            let row_step = (cell_h + options.layer_gap).raw();
            for (li, &gi) in unit.iter().enumerate() {
                let (col, row) = (li % cols, li / cols);
                let pt = Point::new(
                    Fixed::from_raw((col as i64).saturating_mul(col_step)),
                    Fixed::from_raw((row as i64).saturating_mul(row_step)),
                );
                local.push((gi, pt));
                block = block.union(Rect::new(pt, node_sizes[gi]));
                let frac =
                    progress_start + (progress_end - progress_start) * (li + 1) as f32 / n as f32;
                stage(progress, frac)?;
            }
            Ok((local, block))
        }
        LayoutMode::DependencyLayered => {
            let local_sizes: Vec<Size> = unit.iter().map(|&gi| node_sizes[gi]).collect();
            let blocks =
                compute_layered_blocks(n, unit_edges, progress_start, progress_end, progress)?;

            // Pack internal components of the group tightly into one local box.
            let conflict_free = can_skip_row_pack_conflicts(
                &local_sizes,
                options.node_gap,
                options.layer_gap,
                false,
            );
            let mut placed = if conflict_free {
                None
            } else {
                Some(ConflictIndex::from_initial(&[]))
            };
            let mut cursor_x = Fixed::ZERO;
            let mut cursor_y = Fixed::ZERO;
            let mut row_h = Fixed::ZERO;
            for (bi, (_comp, layers)) in blocks.iter().enumerate() {
                let (comp_local, comp_rect) = place_component_layers(layers, &local_sizes, options);
                if bi > 0 && row_h > Fixed::ZERO {
                    let row_w = cursor_x.to_f64();
                    let next_aspect = (row_w + comp_rect.width().to_f64())
                        / row_h.max(comp_rect.height()).to_f64();
                    if next_aspect > MAX_ROW_ASPECT {
                        cursor_x = Fixed::ZERO;
                        cursor_y = cursor_y + row_h + options.layer_gap;
                        row_h = Fixed::ZERO;
                    }
                }
                let candidate = Rect::new(Point::new(cursor_x, cursor_y), comp_rect.size);
                let placed_rect = match placed.as_mut() {
                    None => candidate,
                    Some(index) => {
                        let r = index.resolve(candidate, options.node_gap);
                        index.insert(r);
                        r
                    }
                };
                let dx = placed_rect.min_x() - comp_rect.min_x();
                let dy = placed_rect.min_y() - comp_rect.min_y();
                for &(li, local_pt) in &comp_local {
                    let pt = local_pt.translate(dx, dy);
                    let gi = unit[li];
                    local.push((gi, pt));
                    block = block.union(Rect::new(pt, node_sizes[gi]));
                }
                cursor_x = placed_rect.max_x() + options.node_gap;
                row_h = row_h.max(placed_rect.height());
            }
            Ok((local, block))
        }
    }
}

/// Rects occupied by active pinned nodes under their sanitized sizes.
fn pinned_rects<N: Copy + Ord>(
    sizes: &BTreeMap<N, Size>,
    active_pins: &BTreeMap<N, Point>,
) -> Vec<Rect> {
    active_pins
        .iter()
        .map(|(id, p)| {
            let s = sanitize_size(sizes.get(id).copied().unwrap_or(DEFAULT_NODE_SIZE));
            Rect::new(*p, s)
        })
        .collect()
}

/// Sugiyama-style pipeline over the SCC condensation.
#[allow(clippy::too_many_arguments)]
fn layout_layered<N: Copy + Ord>(
    node_count: usize,
    edge_list: &[(usize, usize)],
    node_sizes: &[Size],
    sizes: &BTreeMap<N, Size>,
    active_pins: &BTreeMap<N, Point>,
    options: &LayoutOptions<N>,
    progress: &dyn Fn(f32) -> bool,
    positions: &mut [Point],
) -> Result<(), Cancelled> {
    let blocks = compute_layered_blocks(node_count, edge_list, 0.15, 0.70, progress)?;

    let pinned = pinned_rects(sizes, active_pins);
    let pack_origin = Rect::bounding_rect(pinned.iter().copied())
        .map_or((0i64, 0i64), |r| (r.min_x().raw(), r.min_y().raw()));
    let conflict_free = can_skip_row_pack_conflicts(
        node_sizes,
        options.node_gap,
        options.layer_gap,
        !active_pins.is_empty(),
    );
    let mut placed = if conflict_free {
        None
    } else {
        Some(ConflictIndex::from_initial(&pinned))
    };

    let mut cursor_x = Fixed::from_raw(pack_origin.0);
    let mut cursor_y = Fixed::from_raw(pack_origin.1);
    let mut row_h = Fixed::ZERO;
    for (bi, (_comp, layers)) in blocks.iter().enumerate() {
        let (local, block) = place_component_layers(layers, node_sizes, options);

        if bi > 0 && row_h > Fixed::ZERO {
            let row_w = (cursor_x - Fixed::from_raw(pack_origin.0)).to_f64();
            let next_aspect = (row_w + block.width().to_f64()) / row_h.max(block.height()).to_f64();
            if next_aspect > MAX_ROW_ASPECT {
                cursor_x = Fixed::from_raw(pack_origin.0);
                cursor_y = cursor_y + row_h + options.layer_gap;
                row_h = Fixed::ZERO;
            }
        }
        let candidate = Rect::new(Point::new(cursor_x, cursor_y), block.size);
        let placed_rect = match placed.as_mut() {
            None => candidate,
            Some(index) => {
                let r = index.resolve(candidate, options.node_gap);
                index.insert(r);
                r
            }
        };
        let dx = placed_rect.min_x() - block.min_x();
        let dy = placed_rect.min_y() - block.min_y();
        for &(n, pt) in &local {
            positions[n] = pt.translate(dx, dy);
        }
        cursor_x = placed_rect.max_x() + options.node_gap;
        row_h = row_h.max(placed_rect.height());
        stage(
            progress,
            0.7 + 0.25 * (bi + 1) as f32 / blocks.len().max(1) as f32,
        )?;
    }
    Ok(())
}

/// Computes SCC condensation, span-aware DAG layering, and directional
/// barycentric ordering for all connected components of `0..node_count`.
fn compute_layered_blocks(
    node_count: usize,
    edge_list: &[(usize, usize)],
    progress_start: f32,
    progress_end: f32,
    progress: &dyn Fn(f32) -> bool,
) -> Result<Vec<ComponentBlock>, Cancelled> {
    let components = connected_components(node_count, edge_list);

    // Directed adjacency for intra-SCC BFS and directional barycentric sweeps.
    let mut out_adj: Vec<Vec<usize>> = vec![Vec::new(); node_count];
    let mut in_adj: Vec<Vec<usize>> = vec![Vec::new(); node_count];
    for &(f, t) in edge_list {
        out_adj[f].push(t);
        in_adj[t].push(f);
    }

    // Graph whose node weight is the node's own index, so the condensation
    // hands the SCC members back as indices.
    let mut graph: DiGraph<NodeIndex, ()> = DiGraph::with_capacity(node_count, edge_list.len());
    for i in 0..node_count {
        let ix = graph.add_node(NodeIndex::new(usize::MAX));
        graph[ix] = NodeIndex::new(i);
    }
    for &(f, t) in edge_list {
        graph.add_edge(NodeIndex::new(f), NodeIndex::new(t), ());
    }
    let condensed = condensation(graph, true);
    let cond_count = condensed.node_count();

    // Condensation adjacency for weak components and layering (deduplicated).
    let mut cond_out: Vec<Vec<usize>> = vec![Vec::new(); cond_count];
    let mut cond_in: Vec<Vec<usize>> = vec![Vec::new(); cond_count];
    for e in condensed.edge_references() {
        let (s, t) = (e.source().index(), e.target().index());
        cond_out[s].push(t);
        cond_in[t].push(s);
    }
    for adj in &mut cond_out {
        adj.sort_unstable();
        adj.dedup();
    }
    for adj in &mut cond_in {
        adj.sort_unstable();
        adj.dedup();
    }

    // Weak components over condensation nodes, seeds ascending.
    let mut cond_comps: Vec<Vec<usize>> = Vec::new();
    let mut cond_comp_of = vec![usize::MAX; cond_count];
    let mut frontier = Vec::new();
    for start in 0..cond_count {
        if cond_comp_of[start] != usize::MAX {
            continue;
        }
        let cid = cond_comps.len();
        let mut comp = Vec::new();
        frontier.push(start);
        cond_comp_of[start] = cid;
        while let Some(c) = frontier.pop() {
            comp.push(c);
            for &nb in cond_out[c].iter().chain(cond_in[c].iter()) {
                if cond_comp_of[nb] == usize::MAX {
                    cond_comp_of[nb] = cid;
                    frontier.push(nb);
                }
            }
        }
        comp.sort_unstable();
        cond_comps.push(comp);
    }

    stage(progress, progress_start)?;
    let mid_progress = progress_start + (progress_end - progress_start) * 0.4;

    // Flat node -> SCC map in O(V) so multi-node SCC BFS filters `out_adj[m]`
    // in O(1) per edge (total O(V + E) across all SCCs).
    let mut scc_of: Vec<usize> = vec![0; node_count];
    for c in 0..cond_count {
        for &m in &condensed[NodeIndex::new(c)] {
            scc_of[m.index()] = c;
        }
    }

    // Precompute each SCC's intra-SCC BFS offsets and vertical layer span
    // (`max_internal_depth + 1`) so topological layering advances downstream
    // SCCs past every internal layer of upstream cycles.
    let mut intra_offset: Vec<u32> = vec![0; node_count];
    let mut scc_span: Vec<u32> = vec![1; cond_count];
    let mut dist: Vec<u32> = vec![u32::MAX; node_count];
    let mut queue: VecDeque<usize> = VecDeque::new();
    for c in 0..cond_count {
        let members = &condensed[NodeIndex::new(c)];
        if members.len() <= 1 {
            continue;
        }
        // Cycle: BFS from the member with the lowest node ID over the SCC's
        // directed edges (strong connectivity reaches every member); back
        // edges simply point upward.
        let root = members
            .iter()
            .map(|m| m.index())
            .min()
            .expect("nonempty SCC");
        dist[root] = 0;
        queue.push_back(root);
        let mut max_d = 0u32;
        while let Some(m) = queue.pop_front() {
            let d = dist[m];
            intra_offset[m] = d;
            max_d = max_d.max(d);
            for &nb in &out_adj[m] {
                if scc_of[nb] == c && dist[nb] == u32::MAX {
                    dist[nb] = d + 1;
                    queue.push_back(nb);
                }
            }
        }
        scc_span[c] = max_d + 1;
    }

    // Per weak component: span-aware longest-path layering of the condensation
    // DAG, then assign `layer[m] = cond_layer[c] + intra_offset[m]`.
    let mut layer: Vec<u32> = vec![0; node_count];
    let mut indeg: Vec<usize> = cond_in.iter().map(Vec::len).collect();
    let mut cond_layer: Vec<u32> = vec![0; cond_count];
    let total_comps = cond_comps.len().max(1);
    for (ci, comp) in cond_comps.iter().enumerate() {
        queue.clear();
        for &c in comp {
            if indeg[c] == 0 {
                queue.push_back(c);
            }
        }
        while let Some(c) = queue.pop_front() {
            let next = cond_layer[c] + scc_span[c];
            for &nb in &cond_out[c] {
                if next > cond_layer[nb] {
                    cond_layer[nb] = next;
                }
                indeg[nb] -= 1;
                if indeg[nb] == 0 {
                    queue.push_back(nb);
                }
            }
        }
        for &c in comp {
            let base = cond_layer[c];
            for &m in &condensed[NodeIndex::new(c)] {
                layer[m.index()] = base + intra_offset[m.index()];
            }
        }
        stage(
            progress,
            progress_start + (mid_progress - progress_start) * (ci + 1) as f32 / total_comps as f32,
        )?;
    }

    // Barycentric ordering per component: layer lists start ID-sorted with
    // per-layer ordinals `0..layer.len()`, then sweep alternately downward
    // (using predecessors in layer `l - 1`) and upward (using successors in
    // layer `l + 1`), keeping nodes without adjacent-layer neighbors at their
    // current relative position.
    let mut comp_layers: Vec<LayerVec> = components
        .iter()
        .map(|comp| {
            let max_l = comp.iter().map(|&n| layer[n] as usize).max().unwrap_or(0);
            let mut layers: LayerVec = vec![Vec::new(); max_l + 1];
            for &n in comp {
                layers[layer[n] as usize].push(n);
            }
            layers
        })
        .collect();
    let mut order_of: Vec<usize> = vec![0; node_count];
    for layers in &comp_layers {
        for nodes in layers {
            for (pos, &n) in nodes.iter().enumerate() {
                order_of[n] = pos;
            }
        }
    }

    let total_sweeps = (components.len().max(1) * BARYCENTER_PASSES) as f32;
    let mut keyed: Vec<(f64, usize)> = Vec::new();
    for (ci, layers) in comp_layers.iter_mut().enumerate() {
        let num_layers = layers.len();
        for pass in 0..BARYCENTER_PASSES {
            let downward = pass % 2 == 0;
            for step in 0..num_layers {
                let l = if downward {
                    step
                } else {
                    num_layers - 1 - step
                };
                let nodes = &mut layers[l];
                if nodes.len() <= 1 {
                    continue;
                }
                let adj_layer = if downward {
                    (l as u32).checked_sub(1)
                } else {
                    (l as u32).checked_add(1)
                };
                keyed.clear();
                for &n in nodes.iter() {
                    let bary = match adj_layer {
                        Some(target_layer) => {
                            let nbs = if downward { &in_adj[n] } else { &out_adj[n] };
                            let mut sum = 0.0f64;
                            let mut count = 0usize;
                            for &nb in nbs {
                                if layer[nb] == target_layer {
                                    sum += order_of[nb] as f64;
                                    count += 1;
                                }
                            }
                            if count == 0 {
                                order_of[n] as f64
                            } else {
                                sum / count as f64
                            }
                        }
                        None => order_of[n] as f64,
                    };
                    keyed.push((bary, n));
                }
                keyed.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
                nodes.clear();
                for (pos, &(_, n)) in keyed.iter().enumerate() {
                    order_of[n] = pos;
                    nodes.push(n);
                }
            }
            stage(
                progress,
                mid_progress
                    + (progress_end - mid_progress)
                        * (ci as f32 * BARYCENTER_PASSES as f32 + pass as f32 + 1.0)
                        / total_sweeps,
            )?;
        }
    }

    let mut blocks: Vec<ComponentBlock> = components.into_iter().zip(comp_layers).collect();
    blocks.sort_by_key(|(comp, _)| comp[0]);
    Ok(blocks)
}

/// Computes local coordinates and bounding rect for one layered component.
fn place_component_layers<N: Copy + Ord>(
    layers: &[Vec<usize>],
    node_sizes: &[Size],
    options: &LayoutOptions<N>,
) -> (Vec<(usize, Point)>, Rect) {
    let total_nodes: usize = layers.iter().map(Vec::len).sum();
    let mut local: Vec<(usize, Point)> = Vec::with_capacity(total_nodes);
    let mut y = Fixed::ZERO;
    let mut block = Rect::default();
    for nodes in layers {
        if nodes.is_empty() {
            continue;
        }
        let layer_h = nodes
            .iter()
            .map(|&n| node_sizes[n].h)
            .max()
            .unwrap_or(Fixed::ZERO);
        let mut x = Fixed::ZERO;
        for &n in nodes {
            let s = node_sizes[n];
            let p = Point::new(x, y + (layer_h - s.h) / 2);
            local.push((n, p));
            block = block.union(Rect::new(p, s));
            x += s.w + options.node_gap;
        }
        y += layer_h + options.layer_gap;
    }
    (local, block)
}

/// Placed rectangle tagged with its insertion index so R-tree conflict queries
/// select the exact same minimum-index hit as a linear scan over `obstacles`.
#[derive(Clone, Copy)]
struct IndexedRect {
    idx: usize,
    rect: Rect,
}

impl RTreeObject for IndexedRect {
    type Envelope = AABB<[f64; 2]>;

    fn envelope(&self) -> Self::Envelope {
        AABB::from_corners(
            [self.rect.min_x().to_f64(), self.rect.min_y().to_f64()],
            [self.rect.max_x().to_f64(), self.rect.max_y().to_f64()],
        )
    }
}

/// R-tree accelerated obstacle set for `resolve_conflicts`, returning the
/// bit-identical result of scanning obstacles in insertion order.
struct ConflictIndex {
    tree: RTree<IndexedRect>,
    next_idx: usize,
}

impl ConflictIndex {
    fn from_initial(rects: &[Rect]) -> Self {
        let items: Vec<IndexedRect> = rects
            .iter()
            .enumerate()
            .filter(|(_, r)| !r.is_empty())
            .map(|(idx, &rect)| IndexedRect { idx, rect })
            .collect();
        ConflictIndex {
            tree: RTree::bulk_load(items),
            next_idx: rects.len(),
        }
    }

    fn insert(&mut self, rect: Rect) {
        let idx = self.next_idx;
        self.next_idx += 1;
        if !rect.is_empty() {
            self.tree.insert(IndexedRect { idx, rect });
        }
    }

    /// Shifts `candidate` downward until it clears every indexed rect,
    /// matching `obstacles.iter().find(|p| current.intersects(**p))` on every
    /// iteration by picking the intersecting rect with the minimum index.
    fn resolve(&self, candidate: Rect, gap: Fixed) -> Rect {
        if candidate.is_empty() || self.tree.size() == 0 {
            return candidate;
        }
        let mut current = candidate;
        for _ in 0..PIN_RESOLVE_LIMIT {
            let env = AABB::from_corners(
                [current.min_x().to_f64(), current.min_y().to_f64()],
                [current.max_x().to_f64(), current.max_y().to_f64()],
            );
            let hit = self
                .tree
                .locate_in_envelope_intersecting(env)
                .filter(|ir| current.intersects(ir.rect))
                .min_by_key(|ir| ir.idx);
            match hit {
                None => return current,
                Some(ir) => {
                    current =
                        current.translate(Fixed::ZERO, ir.rect.max_y() + gap - current.min_y());
                }
            }
        }
        current
    }
}

/// Polls the progress closure; false cancels.
#[inline]
fn stage(progress: &dyn Fn(f32) -> bool, fraction: f32) -> Result<(), Cancelled> {
    if progress(fraction.clamp(0.0, 1.0)) {
        Ok(())
    } else {
        Err(Cancelled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px(v: i64) -> Fixed {
        Fixed::from_raw(v * UNITS_PER_PIXEL)
    }

    fn rect(x: i64, y: i64, w: i64, h: i64) -> Rect {
        Rect::new(Point::new(px(x), px(y)), Size::new(px(w), px(h)))
    }

    fn ref_resolve_conflicts(candidate: Rect, obstacles: &[Rect], gap: Fixed) -> Rect {
        let mut current = candidate;
        for _ in 0..PIN_RESOLVE_LIMIT {
            let hit = obstacles.iter().find(|p| current.intersects(**p));
            match hit {
                None => return current,
                Some(p) => {
                    current = current.translate(Fixed::ZERO, p.max_y() + gap - current.min_y());
                }
            }
        }
        current
    }

    #[test]
    fn conflict_index_matches_linear_resolve_conflicts_bit_identically() {
        let obstacles = vec![
            rect(0, 0, 100, 50),
            rect(50, 20, 100, 60),
            rect(0, 80, 200, 40),
            rect(20, 140, 80, 30),
            rect(0, 0, 0, 10), // empty rect must be ignored
        ];
        let mut idx = ConflictIndex::from_initial(&obstacles[..2]);
        for &r in &obstacles[2..] {
            idx.insert(r);
        }
        let gap = px(24);
        for &(x, y, w, h) in &[
            (10, 10, 60, 40),
            (0, 0, 200, 200),
            (60, 50, 40, 40),
            (500, 500, 40, 40),
            (0, 80, 10, 10),
        ] {
            let cand = rect(x, y, w, h);
            assert_eq!(
                idx.resolve(cand, gap),
                ref_resolve_conflicts(cand, &obstacles, gap)
            );
        }
    }
}
