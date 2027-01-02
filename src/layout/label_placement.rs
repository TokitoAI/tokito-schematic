//! Net label geometry: wire-aligned rotation, plus collision-aware placement.
//!
//! # Collision-aware placement (board #540)
//!
//! Generated schematics used to drop every net label one grid off its pin at
//! rotation 0 with no collision test at all, which is why the 2026-08-21
//! USB-C PD output had `VBUS`/`SHIELD` jumbled over each other and labels
//! sitting on top of existing user symbols.
//!
//! [`place_labels`] is the textbook **point-feature label placement** (PFLP)
//! scheme:
//!
//! * Christensen, Marks & Shieber, "An Empirical Study of Algorithms for
//!   Point-Feature Label Placement", *ACM TOG* 14(3), 1995 — the ranked
//!   candidate-position model, the conflict graph over candidates, and the
//!   greedy assignment. Their measurements are why we do not reach for
//!   simulated annealing: greedy lands within a few percent of it at a
//!   fraction of the cost, and unlike annealing it is deterministic.
//! * Wagner, Wolff, Kapoor & Strijk, "Three Rules Suffice for Good Label
//!   Placement", *Algorithmica* 30:334–349, 2001 — the ranked-greedy rules
//!   (place the most constrained first; take the highest-preference
//!   conflict-free candidate; never leave a feature unlabelled if any
//!   candidate is free).
//!
//! No Rust crate implements PFLP, so this is written here; it is a small,
//! fully-specified algorithm.
//!
//! # Label rectangles (tokito#667 Phase 3 / Phase 4)
//!
//! Label rectangles are built from the metrics in
//! [`annot_metrics`](crate::layout::annot_metrics) — literally the same constants
//! `native::editor::annot_graphics` paints with, imported as `annot::*`, not a
//! second copy. (Phase 3 first drew this line at the `native`/layout crate
//! boundary; Phase 4 moved the metrics themselves into this crate so both
//! sides of the boundary can reach the one copy — see `annot_metrics` for
//! why.)
//!
//! That used to read "those are screen-space sizes at zoom 1, which is exactly
//! one world unit per pixel, so the collision model matches the drawing at
//! reference zoom" — and every word of it was true *only at zoom 1*. The
//! painter used fixed PIXEL offsets, so at zoom *z* a flag's real world
//! footprint was `1/z` times what this module reserved, and after
//! `request_zoom_fit()` (well below 1 for a sheet-sized fit) the solver
//! cheerfully certified labels clear that overprinted on screen.
//! `annot_graphics` now scales those metrics by zoom, so the agreement holds
//! at every zoom rather than at one.

use std::collections::BTreeSet;

use crate::models::{GlobalLabelShape, NetLabelKind};
use egui::{pos2, vec2, Pos2, Rect, Vec2};

use crate::layout::annot_metrics as annot;
use crate::layout::canvas::{WireSegment, GRID_PX};

/// At a wire end, point the flag tip into the wire, leaving its body on the
/// free side. A wire segment is undirected; storage order is not orientation.
/// An interior attachment has no free end, so use a stable axis direction.
pub fn wire_aligned_rotation(world: Pos2, segments: &[WireSegment]) -> f32 {
    let mut best_dist = f32::MAX;
    let mut best_angle = 0.0_f32;
    for seg in segments {
        let delta = seg.end - seg.start;
        if delta.length_sq() <= 1e-6 {
            continue;
        }
        let d = point_segment_distance(world, seg.start, seg.end);
        let facing = if world.distance_sq(seg.start) <= 0.25 * 0.25 {
            delta
        } else if world.distance_sq(seg.end) <= 0.25 * 0.25 {
            -delta
        } else if delta.x.abs() >= delta.y.abs() {
            Vec2::X
        } else {
            Vec2::Y
        };
        let angle = rotation_for(facing);
        if d < best_dist || (d == best_dist && angle < best_angle) {
            best_dist = d;
            best_angle = angle;
        }
    }
    if best_dist > crate::layout::canvas::GRID_PX * 1.5 {
        return 0.0;
    }
    best_angle
}

/// Orientation for a hierarchical port, aligned with the wire under `world`
/// (KiCad ports point back along their wire). Defaults to `Right`.
pub fn wire_aligned_orientation(
    world: Pos2,
    segments: &[WireSegment],
) -> crate::models::PinOrientation {
    use crate::models::PinOrientation;
    match wire_aligned_rotation(world, segments) as i32 {
        90 => PinOrientation::Down,
        180 => PinOrientation::Left,
        270 => PinOrientation::Up,
        _ => PinOrientation::Right,
    }
}

fn point_segment_distance(p: Pos2, a: Pos2, b: Pos2) -> f32 {
    let ab = b - a;
    let len_sq = ab.length_sq();
    if len_sq < 1e-6 {
        return p.distance(a);
    }
    let t = ((p - a).dot(ab) / len_sq).clamp(0.0, 1.0);
    let proj = a + ab * t;
    p.distance(proj)
}

// ---------------------------------------------------------------------------
// Label geometry
// ---------------------------------------------------------------------------

/// Per-character advance of the proportional font `annot_graphics` uses for
/// label text, as a fraction of the font size (an "em"). Measured against the
/// real galleys the painter produces — the advance is exactly proportional to
/// the requested size, which is why one ratio covers both label text sizes:
///
/// | name | em/char |  | name | em/char |
/// |---|---|---|---|---|
/// | `IIIII`   | 0.25 |  | `VBUS`      | 0.61 |
/// | `-12V`    | 0.51 |  | `SWDIO`     | 0.63 |
/// | `SHIELD`  | 0.54 |  | `GND`       | 0.69 |
/// | `NET_SEL` | 0.55 |  | `MMMMM`     | 0.87 |
/// | `+3V3`    | 0.58 |  | `WWWWW`     | 0.93 |
///
/// 0.70 bounds every realistic schematic identifier (the widest measured is
/// `GND` at 0.6896) with a little headroom. It deliberately does NOT bound a
/// pathological all-`M`/all-`W` name: an exact bound would need the font
/// context, which the solver does not have, and 0.95 would inflate every label
/// rect by two thirds and quietly change placement policy — out of scope for
/// this slice. `tests::modelled_text_width_bounds_the_real_font` pins this
/// against the real painter for a corpus of realistic names, so a font change
/// or a careless edit fails loudly instead of silently under-reporting.
///
/// The previous value implied 0.564 em, which under-reported `GND` — the model
/// claimed a ground's name ended 1.4 world units before the ink did.
const CHAR_ADVANCE_EM: f32 = 0.70;
/// Galley height as a fraction of font size, rounded UP: egui returns 1.10x at
/// size 10 and 1.18x at size 11 (whole-pixel rounding), so 1.3 is a bound
/// across the sizes and zooms these labels are laid out at.
const TEXT_HEIGHT_PER_TEXT_UNIT: f32 = 1.3;

#[inline]
fn text_width(name: &str, size: f32) -> f32 {
    name.chars().count() as f32 * size * CHAR_ADVANCE_EM
}

#[inline]
fn text_height(size: f32) -> f32 {
    size * TEXT_HEIGHT_PER_TEXT_UNIT
}

/// Half the width of the stroke these graphics are drawn with. The metrics
/// above describe centre-lines; the ink straddles them, and this rect exists to
/// bound INK, so every extent is grown by half a line width.
///
/// (`canvas::MIN_STROKE_PX` floors the on-screen width, so below zoom ~0.21 the
/// ink is marginally wider in world units than this pad. That is a sub-pixel
/// concession at a zoom where the whole flag is a few pixels across, and it
/// errs on the side of drawing something rather than nothing.)
const INK_HALF_WIDTH: f32 = crate::layout::canvas::WIRE_WIDTH_WORLD * 0.5;

/// Axis-aligned world rect a net label occupies when drawn at `anchor` with
/// `rotation_deg`.
///
/// Every number comes from [`annot_metrics`](crate::layout::annot_metrics) — the same
/// constants `native::editor::annot_graphics` multiplies by zoom when it
/// paints — so the collision model and the drawing cannot drift apart.
/// `annot_graphics::tests` (in `native`, next to the painter) pins the two
/// together against the real painter output at four zoom levels
/// (tokito#667 Phase 3/4).
///
/// The extents are **asymmetric about the wire axis**, because the graphics
/// are. A native local label draws its triangle and name entirely ABOVE the wire
/// and nothing at all below it; modelling that as a symmetric `±14` box was
/// wrong in both directions at once — it under-reported the top (the name's
/// galley reaches 26 units up, not 14) while reserving 14 units of empty space
/// underneath that no ink ever occupies.
pub fn label_world_rect(name: &str, kind: NetLabelKind, anchor: Pos2, rotation_deg: f32) -> Rect {
    label_world_rect_with_shape(name, kind, None, anchor, rotation_deg)
}

/// Nominal space for a global label's name, including wide glyphs. The
/// painter can grow this when the actual font needs additional space.
pub fn global_label_text_size(name: &str) -> Vec2 {
    vec2(
        name.chars().count() as f32 * annot::LABEL_TEXT_SIZE,
        text_height(annot::LABEL_TEXT_SIZE),
    )
}

/// How much larger than the default a label draws. The outline, the offsets
/// and the name all grow by this. A label with no authored height is 1.
pub fn label_text_scale(kind: NetLabelKind, text_height_nm: Option<u32>) -> f32 {
    let default = match kind {
        NetLabelKind::Hierarchical => annot::SMALL_TEXT_SIZE,
        _ => annot::LABEL_TEXT_SIZE,
    };
    text_height_nm.map_or(1.0, |nm| {
        nm as f32 / 1e6 * crate::layout::canvas::sch_world_per_mm() / default
    })
}

/// Global flag outline and text placement in drawing units. Rotation is
/// clockwise from the wire-facing axis, so the body is behind the anchor.
pub struct GlobalLabelGeometry {
    pub outline: [Pos2; 6],
    pub text_center: Pos2,
    pub text_angle: f32,
}

pub fn global_label_geometry(
    shape: GlobalLabelShape,
    anchor: Pos2,
    rotation_deg: f32,
    text_size: Vec2,
    scale: f32,
) -> GlobalLabelGeometry {
    let padding = 4.0 * scale;
    let half_height = text_size.y * 0.5 + padding;
    let near = match shape {
        GlobalLabelShape::Input | GlobalLabelShape::Bidirectional | GlobalLabelShape::TriState => {
            half_height
        }
        _ => 0.0,
    };
    let far_tip = match shape {
        GlobalLabelShape::Output | GlobalLabelShape::Bidirectional | GlobalLabelShape::TriState => {
            half_height
        }
        _ => 0.0,
    };
    let body_length = text_size.x + 2.0 * padding;
    let far = near + body_length;
    // The wire-facing axis is an authored quarter-turn. Exact basis vectors
    // keep every outline vertex on or behind the connection plane.
    let direction = match (rotation_deg.rem_euclid(360.0) / 90.0).round() as i32 % 4 {
        1 => Vec2::Y,
        2 => -Vec2::X,
        3 => -Vec2::Y,
        _ => Vec2::X,
    };
    let across = vec2(-direction.y, direction.x);
    let point = |back, cross| anchor - direction * back + across * cross;
    GlobalLabelGeometry {
        outline: [
            anchor,
            point(near, -half_height),
            point(far, -half_height),
            point(far + far_tip, 0.0),
            point(far, half_height),
            point(near, half_height),
        ],
        text_center: point(near + body_length * 0.5, 0.0),
        // Vertical text reads bottom-to-top on either side of the wire.
        text_angle: if direction.x == 0.0 {
            -std::f32::consts::FRAC_PI_2
        } else {
            0.0
        },
    }
}

pub fn label_world_rect_with_shape(
    name: &str,
    kind: NetLabelKind,
    shape: Option<GlobalLabelShape>,
    anchor: Pos2,
    rotation_deg: f32,
) -> Rect {
    sized_label_world_rect(name, kind, shape, None, anchor, rotation_deg)
}

/// [`label_world_rect_with_shape`] for a label with an authored text height.
pub fn sized_label_world_rect(
    name: &str,
    kind: NetLabelKind,
    shape: Option<GlobalLabelShape>,
    text_height_nm: Option<u32>,
    anchor: Pos2,
    rotation_deg: f32,
) -> Rect {
    let scale = label_text_scale(kind, text_height_nm);
    let (back, forward, up, down) = match kind {
        NetLabelKind::Global => {
            let geometry = global_label_geometry(
                shape.unwrap_or_default(),
                anchor,
                rotation_deg,
                global_label_text_size(name) * scale,
                scale,
            );
            return Rect::from_points(&geometry.outline).expand(INK_HALF_WIDTH);
        }
        NetLabelKind::Hierarchical => {
            // A box drawn forward and DOWN from the anchor, name inside it.
            let text = annot::HIER_TEXT_INSET.x + text_width(name, annot::SMALL_TEXT_SIZE);
            (
                0.0,
                annot::HIER_WIDTH.max(text),
                0.0,
                annot::HIER_HEIGHT
                    .max(annot::HIER_TEXT_INSET.y + text_height(annot::SMALL_TEXT_SIZE)),
            )
        }
        NetLabelKind::Local if text_height_nm.is_some() => (
            0.0,
            text_width(name, annot::LABEL_TEXT_SIZE),
            annot::LABEL_TEXT_SIZE * annot::AUTHORED_LOCAL_CLEARANCE_EM
                + text_height(annot::LABEL_TEXT_SIZE),
            0.0,
        ),
        NetLabelKind::Local | NetLabelKind::NetClassDirective => {
            // Triangle behind the anchor, name `LEFT_BOTTOM` above it: the
            // galley grows UPWARD from the `LOCAL_TEXT_BASELINE` baseline.
            (
                annot::LOCAL_TAIL,
                annot::LOCAL_TEXT_LEAD + text_width(name, annot::LABEL_TEXT_SIZE),
                annot::LOCAL_APEX
                    .max(annot::LOCAL_TEXT_BASELINE + text_height(annot::LABEL_TEXT_SIZE)),
                0.0,
            )
        }
    };
    oriented_rect(
        anchor,
        rotation_deg,
        back * scale,
        forward * scale,
        up * scale,
        down * scale,
    )
    .expand(INK_HALF_WIDTH)
}

/// Axis-aligned world rect a power symbol occupies (name text included).
///
/// The two variants `paint_power_by_name` dispatches to are **asymmetric in
/// opposite directions**, and modelling them with one symmetric box got both
/// wrong (tokito#647):
///
/// * a ground draws its name to the *right* of the bars (`+14` lead,
///   `LEFT_CENTER`), so `GND` really reaches ~31 units right of the anchor —
///   the old rect claimed 16, understating it by half — while nothing at all
///   is drawn above the anchor, where the old rect claimed 12 units;
/// * a supply draws its name *above* the anchor (`CENTER_BOTTOM`, 6 up), so it
///   reaches ~20 units up where the old rect claimed 12, and only ±8 wide
///   below.
///
/// Under-reporting the width is what lets the solver seat two flags with less
/// clearance than they need, which is how a `+5V` and a `GND` a few tens of
/// units apart end up overprinting. The rect is a collision bound, so each
/// component is the union of graphic and text, over-approximating rather than
/// under-approximating wherever the font metric is inexact.
pub fn power_world_rect(name: &str, anchor: Pos2) -> Rect {
    let (min, max) = if annot::is_ground_name(name) {
        // Bars below the anchor; name `LEFT_CENTER` to their right.
        let text = text_width(name, annot::SMALL_TEXT_SIZE);
        let half_text = text_height(annot::SMALL_TEXT_SIZE) * 0.5;
        let bars_drop = annot::GROUND_STEM + annot::GROUND_BAR_STEP * 2.0;
        (
            pos2(
                anchor.x - annot::GROUND_HALF_WIDTH,
                anchor
                    .y
                    .min(anchor.y + annot::GROUND_TEXT_CENTRE_Y - half_text),
            ),
            pos2(
                anchor.x + annot::GROUND_HALF_WIDTH.max(annot::GROUND_TEXT_LEAD + text),
                anchor.y + bars_drop.max(annot::GROUND_TEXT_CENTRE_Y + half_text),
            ),
        )
    } else {
        // Stem + bar below the anchor; name `CENTER_BOTTOM` above it.
        let text = text_width(name, annot::LABEL_TEXT_SIZE);
        let half_w = annot::SUPPLY_HALF_WIDTH.max(text * 0.5);
        (
            pos2(
                anchor.x - half_w,
                anchor.y - annot::SUPPLY_TEXT_RISE - text_height(annot::LABEL_TEXT_SIZE),
            ),
            pos2(anchor.x + half_w, anchor.y + annot::SUPPLY_DROP),
        )
    };
    Rect::from_min_max(min, max).expand(INK_HALF_WIDTH)
}

/// Build a rect around a wire-aligned graphic. `up`/`down` are the extents
/// perpendicular to the wire, on the `-perp` and `+perp` side respectively;
/// they are separate because these graphics are not symmetric about the wire.
fn oriented_rect(
    anchor: Pos2,
    rotation_deg: f32,
    back: f32,
    forward: f32,
    up: f32,
    down: f32,
) -> Rect {
    let rot = rotation_deg.rem_euclid(360.0);
    let (dir, perp) = if (rot - 90.0).abs() < 0.5 {
        (vec2(0.0, 1.0), vec2(1.0, 0.0))
    } else if (rot - 180.0).abs() < 0.5 {
        (vec2(-1.0, 0.0), vec2(0.0, 1.0))
    } else if (rot - 270.0).abs() < 0.5 {
        (vec2(0.0, -1.0), vec2(1.0, 0.0))
    } else {
        (vec2(1.0, 0.0), vec2(0.0, 1.0))
    };
    let a = anchor + dir * forward + perp * down;
    let b = anchor - dir * back - perp * up;
    Rect::from_two_pos(a, b)
}

/// Rect around a wire segment, thick enough that a label sitting on the copper
/// counts as a collision.
pub fn wire_world_rect(seg: &WireSegment) -> Rect {
    Rect::from_two_pos(seg.start, seg.end).expand(4.0)
}

// ---------------------------------------------------------------------------
// PFLP solver
// ---------------------------------------------------------------------------

/// Which terminal graphic is being placed. Power symbols and net labels share
/// the solver but have different footprints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LabelShape {
    Net(NetLabelKind),
    Power,
}

/// Axis-aligned world rect for either terminal graphic.
pub fn terminal_world_rect(name: &str, shape: LabelShape, anchor: Pos2, rotation_deg: f32) -> Rect {
    match shape {
        LabelShape::Net(kind) => label_world_rect(name, kind, anchor, rotation_deg),
        LabelShape::Power => power_world_rect(name, anchor),
    }
}

/// A rectangle a label must avoid.
///
/// `same_net_copper` names the net when the rectangle is a wire. A terminal is
/// *supposed* to sit on its own net's copper — that is the connection — so its
/// own net's wires must not count against it. Treating them as conflicts made
/// every terminal come back `forced`, which made the flag meaningless and
/// pushed labels away from the very wire they name.
#[derive(Clone, Debug)]
pub struct LabelObstacle {
    pub rect: Rect,
    pub same_net_copper: Option<String>,
}

impl LabelObstacle {
    pub fn fixed(rect: Rect) -> Self {
        Self {
            rect,
            same_net_copper: None,
        }
    }

    pub fn copper(rect: Rect, net: impl Into<String>) -> Self {
        Self {
            rect,
            same_net_copper: Some(net.into()),
        }
    }

    fn blocks(&self, net: &str, rect: Rect) -> bool {
        if self
            .same_net_copper
            .as_deref()
            .is_some_and(|owner| owner == net)
        {
            return false;
        }
        rect.intersects(self.rect)
    }
}

/// One label to place.
#[derive(Clone, Debug)]
pub struct LabelRequest {
    /// Stable ordering key — the greedy pass must not depend on caller order.
    pub key: String,
    pub name: String,
    pub shape: LabelShape,
    /// Where the label's own copper stub starts (the pin, usually).
    pub origin: Pos2,
    /// Unit cardinal direction the stub leaves in.
    pub exit: Vec2,
}

/// Where a label ended up.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LabelPlacement {
    /// Anchor point for the label graphic — also the far end of its stub.
    pub anchor: Pos2,
    pub rotation_deg: f32,
    /// True when no candidate was conflict-free and the least-bad one was
    /// taken. Callers may surface this; the label is still placed.
    pub forced: bool,
}

/// Standoffs, in grids, tried for each label before rotating it. Ordered by
/// cartographic preference: closest to the feature first.
///
/// Unchanged by the tokito#667 Phase 4 authority collapse, which is worth
/// saying because the obvious guess is that it should have grown: the
/// `separated_terminal_anchor` ladder that collapse deleted walked up to eight
/// grids along the exit. But that ladder had one ray and sixteen rungs, and
/// what replaced it prunes the whole forty-two-candidate set — thirty-six of
/// which step sideways. Reach along the exit was never the scarce resource,
/// and lengthening it only buys longer lead lines.
const STANDOFF_GRIDS: [f32; 6] = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0];
/// Perpendicular steps tried once a label has to move off its pin's exit ray.
const SIDE_STEP_GRIDS: [f32; 6] = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0];

/// Reach along the exit for the last-resort ladder (tokito#693). Picks up
/// where [`STANDOFF_GRIDS`] stops.
const FAR_STANDOFF_GRIDS: [f32; 8] = [7.0, 8.0, 9.0, 10.0, 11.0, 12.0, 13.0, 14.0];
/// Perpendicular reach for the last-resort ladder. Picks up where
/// [`SIDE_STEP_GRIDS`] stops.
const FAR_SIDE_STEP_GRIDS: [f32; 4] = [7.0, 8.0, 9.0, 10.0];

/// The non-visual half of terminal placement: whether a candidate anchor is
/// electrically usable, and a running record of what has been seated.
///
/// [`place_labels`] owns *where* a label goes; this owns whether a given
/// "where" is legal for reasons the geometry alone cannot express. In the app
/// that means routing the terminal's real lead line and asking whether it
/// would make contact with another net — rectangles that do not overlap can
/// still have wires that touch, and a touching stub is a short
/// (`DOC_CONFLICTING_NET_LABELS` in the exported document).
///
/// The pass is **incremental**, exactly as [`place_labels`]'s own `blocked`
/// set is: [`Self::accept`] is called once per seated label, in the order the
/// pass seats them, and everything asked about afterwards must account for it.
/// Without that, one batch's terminals cannot see each other's lead lines and
/// two of them will happily be routed onto the same copper — which is not a
/// cosmetic defect but a netlist merge.
pub trait TerminalSeparation {
    /// May `requests[idx]` be seated at `anchor` with `rotation_deg`?
    ///
    /// Takes `&mut self` so implementations may cache; it must stay a pure
    /// question, with no effect on what [`Self::accept`] later records.
    fn is_separated(&mut self, idx: usize, anchor: Pos2, rotation_deg: f32) -> bool;

    /// Count foreign copper crossings for a legal seat, or reject the seat.
    fn candidate_crossings(
        &mut self,
        idx: usize,
        anchor: Pos2,
        rotation_deg: f32,
    ) -> Option<usize> {
        self.is_separated(idx, anchor, rotation_deg).then_some(0)
    }

    /// `requests[idx]` has been seated at `anchor`. Every later
    /// [`Self::is_separated`] must treat whatever this label brings with it —
    /// in the app, its lead line — as part of the sheet.
    fn accept(&mut self, idx: usize, anchor: Pos2, rotation_deg: f32);
}

/// Greedy conflict-graph label placement.
///
/// Candidates per label: three standoffs along the pin exit, then the two
/// perpendiculars, then the reverse direction — the exit-aligned 4-position
/// model adapted to a schematic, where the stub direction is not free.
/// Requests are processed most-constrained-first (fewest conflict-free
/// candidates), Wagner–Wolff rule 1; ties break on `key`, never on input order.
///
/// `obstacles` must already contain everything pre-existing on the sheet —
/// symbol envelopes, user labels, power symbols, text and wires. Accepted
/// placements are appended to the obstacle set as the pass proceeds.
///
/// # `separation` — one authority, not two (tokito#667 Phase 4)
///
/// [`TerminalSeparation`] answers "may `requests[i]` be seated here?" for
/// reasons this crate cannot see. It is a **hard filter** — a candidate it
/// refuses is not eligible at any conflict count — and a request with no
/// surviving candidate comes back `None` rather than being placed somewhere
/// unsafe.
///
/// This used to live in `native`'s `separated_terminal_anchor`, which ran
/// *after* this function and overrode its answer by walking its own ladder.
/// That made two authorities over one number, and the second one tested only
/// foreign copper: every rung of its walk could drop a flag onto a sibling
/// label this function had just carefully separated, or onto a symbol body,
/// and nothing rechecked. Worse, because it could only start from the single
/// anchor it was handed, a visually-best candidate that happened to be
/// electrically unusable made it walk — and often exhaust its ladder and
/// refuse the connection outright — where the full candidate set had a
/// perfectly good electrically-clean answer one rank down.
///
/// So the predicate moved here instead. Now visual conflicts *rank* the
/// electrically-legal candidates rather than choosing a candidate that
/// electrical separation then has to argue with, and nothing moves a label
/// after this function returns.
///
/// [`TerminalSeparation::candidate_crossings`] is evaluated in order of flag
/// and estimated lead conflicts. Once a legal candidate has no crossings, or
/// the remaining candidates would add flag overlaps, the search stops.
pub fn place_labels(
    requests: &[LabelRequest],
    obstacles: &[LabelObstacle],
    separation: &mut dyn TerminalSeparation,
) -> Vec<Option<LabelPlacement>> {
    let mut candidates: Vec<Vec<(Pos2, f32)>> = requests.iter().map(candidates_for).collect();
    let reserved: Vec<Rect> = requests.iter().map(exit_reservation).collect();
    let mut blocked: Vec<LabelObstacle> = obstacles.to_vec();
    let mut placed: Vec<Option<LabelPlacement>> = vec![None; requests.len()];
    let mut remaining: BTreeSet<(String, usize)> = requests
        .iter()
        .enumerate()
        .map(|(idx, r)| (r.key.clone(), idx))
        .collect();

    // Cached most-constrained-first scores (tokito#696).
    //
    // This loop used to recompute every remaining request's score on every
    // iteration: R passes over R requests, each scanning every blocked
    // obstacle. Both R and the obstacle set grow with the design, so the
    // solver was cubic — measured at 57ms for 10 symbols, 428ms for 20, 1.7s
    // for 30 and 6-7s for 50, and non-deterministic run to run because
    // `min_by` over recomputed scores is sensitive to tie ordering.
    //
    // A request's score can only change when one of its candidates gains or
    // loses a conflict, and both mutations this loop makes are spatially
    // bounded: seating a label adds its occupied rects to `blocked`, and
    // dropping a request from `remaining` releases its exit reservation. A
    // request whose candidates touch neither region therefore keeps its score
    // exactly. Same search, same placements, same tie-break — only the
    // recomputation is pruned.
    //
    // `spans[i]` is the union of every rect any candidate of `i` would
    // occupy, used solely to decide whether a change could have reached it.
    let spans: Vec<Option<Rect>> = requests
        .iter()
        .enumerate()
        .map(|(idx, request)| {
            let rect_of = request.as_rect_fn();
            let mut span: Option<Rect> = None;
            for (anchor, rotation) in &candidates[idx] {
                for rect in occupied(request, &rect_of, *anchor, *rotation) {
                    span = Some(span.map_or(rect, |s: Rect| s.union(rect)));
                }
            }
            span
        })
        .collect();
    let mut free: Vec<usize> = requests
        .iter()
        .enumerate()
        .map(|(idx, request)| {
            free_candidate_count(
                request,
                &request.as_rect_fn(),
                &candidates[idx],
                &blocked,
                &reserved,
                &remaining,
                idx,
            )
        })
        .collect();

    // Global flag width grows with its character count. When terminals
    // have equally few clear seats, place the longer caption first so a
    // shorter flag cannot occupy the space the longer one needs.
    let caption_lengths: Vec<_> = requests
        .iter()
        .map(|request| request.name.chars().count())
        .collect();

    while !remaining.is_empty() {
        // Most-constrained-first: fewest conflict-free candidates wins.
        let next = remaining
            .iter()
            .min_by(|(key_a, a), (key_b, b)| {
                free[*a]
                    .cmp(&free[*b])
                    .then_with(|| caption_lengths[*b].cmp(&caption_lengths[*a]))
                    .then_with(|| key_a.cmp(key_b))
            })
            .cloned();
        let Some((key, idx)) = next else { break };
        remaining.remove(&(key, idx));

        let request = &requests[idx];
        let rect_of = request.as_rect_fn();
        let preferred = best_separated_candidate(
            request,
            &rect_of,
            &std::mem::take(&mut candidates[idx]),
            &blocked,
            &reserved,
            &remaining,
            idx,
            separation,
        );
        // Search farther when the preferred ladder cannot seat the flag
        // cleanly. Keep the near seat when the far ladder cannot improve its
        // visual score.
        let chosen = match preferred {
            Some((_, _, (0, 0, 0))) => preferred,
            _ => best_separated_candidate(
                request,
                &rect_of,
                &far_candidates_for(request),
                &blocked,
                &reserved,
                &remaining,
                idx,
                separation,
            )
            .filter(|&(_, _, score)| preferred.is_none_or(|(_, _, near)| score < near))
            .or(preferred),
        };
        let Some((anchor, rotation_deg, score)) = chosen else {
            // Every candidate — near ladder and far — was refused by
            // `separated`. There is no honest anchor here, and seating the
            // label anyway would draw its lead line onto another net's copper
            // — a silent merge that changes the netlist. `placed[idx]` stays
            // `None`; the caller MUST surface that as a user-visible fault
            // (tokito#693), because a pin off its net is not something a
            // schematic may quietly ship with.
            //
            // Nothing was added to `blocked`, but `idx` has left `remaining`,
            // so its exit reservation no longer conflicts with anyone
            // (tokito#696).
            rescore(
                requests,
                &candidates,
                &blocked,
                &reserved,
                &remaining,
                &spans,
                reserved[idx],
                &mut free,
            );
            continue;
        };
        separation.accept(idx, anchor, rotation_deg);
        // A placed terminal blocks everyone, including later terminals on its
        // own net: two labels of one net still must not sit on top of each
        // other, and its lead line is real copper the next stub must not join.
        let seated = occupied(request, &rect_of, anchor, rotation_deg);
        blocked.extend(seated.into_iter().map(LabelObstacle::fixed));
        placed[idx] = Some(LabelPlacement {
            anchor,
            rotation_deg,
            forced: score.0 != 0 || score.2 != 0,
        });

        // What just changed: the rects this label now occupies, plus the exit
        // reservation `idx` released by leaving `remaining`.
        let mut dirty = reserved[idx];
        for rect in seated {
            dirty = dirty.union(rect);
        }
        rescore(
            requests,
            &candidates,
            &blocked,
            &reserved,
            &remaining,
            &spans,
            dirty,
            &mut free,
        );
    }

    // Deliberately no `unwrap_or(origin + exit * GRID)` fallback any more.
    // That fallback pre-dated the `separated` veto and was safe only because
    // `separated_terminal_anchor` re-tested whatever came out; with the veto
    // living here, synthesising an untested anchor would be the one way this
    // function can short two nets.
    placed
}

/// The earliest-ranked [`TerminalSeparation`]-legal candidate with the fewest
/// visual conflicts, or `None` when the veto refused every one of them.
///
/// Rank flag overlaps, foreign copper crossings, and estimated lead conflicts
/// in that order. The estimated corridor can overlap the departure symbol
/// even for a legal route.
#[allow(clippy::too_many_arguments)]
fn best_separated_candidate(
    request: &LabelRequest,
    rect_of: &impl Fn(Pos2, f32) -> Rect,
    candidates: &[(Pos2, f32)],
    blocked: &[LabelObstacle],
    reserved: &[Rect],
    remaining: &BTreeSet<(String, usize)>,
    idx: usize,
    separation: &mut dyn TerminalSeparation,
) -> Option<(Pos2, f32, (usize, usize, usize))> {
    // Rank flag overlaps first, then actual copper crossings, then estimated
    // lead conflicts. Within each flag tier a crossing-free seat is final.
    let mut ranked: Vec<_> = candidates
        .iter()
        .copied()
        .enumerate()
        .map(|(rank, (anchor, rotation))| {
            let conflicts = |rect| {
                blocked
                    .iter()
                    .filter(|other| other.blocks(&request.name, rect))
                    .count()
                    + reserved_conflicts(rect, reserved, remaining, idx)
            };
            let [flag, lead] = occupied(request, rect_of, anchor, rotation);
            ((conflicts(flag), conflicts(lead)), rank, anchor, rotation)
        })
        .collect();
    ranked.sort_by_key(|(conflicts, rank, _, _)| (*conflicts, *rank));
    let mut best: Option<(Pos2, f32, (usize, usize, usize))> = None;
    for ((flag, lead), _, anchor, rotation) in ranked {
        if best.is_some_and(|(_, _, score)| flag > score.0) {
            break;
        }
        let Some(crossings) = separation.candidate_crossings(idx, anchor, rotation) else {
            continue;
        };
        let score = (flag, crossings, lead);
        if best.is_none_or(|(_, _, previous)| score < previous) {
            best = Some((anchor, rotation, score));
        }
        if crossings == 0 {
            break;
        }
    }
    best
}

impl LabelRequest {
    fn as_rect_fn(&self) -> impl Fn(Pos2, f32) -> Rect + '_ {
        move |anchor, rotation| terminal_world_rect(&self.name, self.shape, anchor, rotation)
    }
}

/// Everything a terminal occupies once placed: its flag graphic **and** the
/// lead line back to its origin.
///
/// Blocking the lead line is not cosmetic. Two terminals whose stubs touch are
/// one node after the v2→core import, which silently shorts two nets — the
/// `DOC_CONFLICTING_NET_LABELS` shape. Rect-only conflict detection let that
/// through.
fn occupied(
    request: &LabelRequest,
    rect_of: &impl Fn(Pos2, f32) -> Rect,
    anchor: Pos2,
    rotation: f32,
) -> [Rect; 2] {
    [
        rect_of(anchor, rotation),
        Rect::from_two_pos(request.origin, anchor).expand(STUB_CLEARANCE),
    ]
}

/// Half-width of the corridor a terminal's lead line reserves.
const STUB_CLEARANCE: f32 = 6.0;

/// The one grid step a terminal *must* be able to leave its pin through.
///
/// Every candidate in [`candidates_for`] starts by walking at least one grid
/// along the pin exit, and the lead line follows, so anything seated on this
/// patch does not merely crowd the terminal — it walls it in. That is not
/// hypothetical: with the field-text band newly in the obstacle set, `CC1`'s
/// flag landed at exactly one grid off `J1.A1` on `A1`'s own exit ray, and
/// every one of `GND`'s forty-two candidates then routed through `CC1`'s
/// endpoint. All forty-two were correctly refused as shorts, and `J1.A1` fell
/// off `GND` entirely (tokito#667 Phase 4).
///
/// A *reservation*, not an obstacle, and only for terminals still waiting:
/// once a terminal has been seated its real footprint is in `blocked` and
/// where it might have gone stops mattering. It is also soft — a forced
/// placement may still take it — because refusing to label a terminal at all
/// is worse than crowding a neighbour.
fn exit_reservation(request: &LabelRequest) -> Rect {
    let exit = if request.exit.length_sq() < 1e-6 {
        vec2(1.0, 0.0)
    } else {
        request.exit
    };
    Rect::from_two_pos(request.origin, request.origin + exit * GRID_PX).expand(STUB_CLEARANCE)
}

/// How many *other* still-unplaced terminals' exits `rect` would wall in.
fn reserved_conflicts(
    rect: Rect,
    reserved: &[Rect],
    remaining: &BTreeSet<(String, usize)>,
    idx: usize,
) -> usize {
    remaining
        .iter()
        .filter(|(_, other)| *other != idx && rect.intersects(reserved[*other]))
        .count()
}

/// Refresh the cached score of every still-unplaced request whose candidates
/// could have been touched by `dirty` (tokito#696).
///
/// Deliberately conservative: a request is rescored whenever its candidate
/// span merely *intersects* the changed region, without checking whether the
/// score actually moved. Over-rescoring costs time; under-rescoring would
/// change which label the solver seats next, and this function exists to make
/// the solver faster, not different.
#[allow(clippy::too_many_arguments)]
fn rescore(
    requests: &[LabelRequest],
    candidates: &[Vec<(Pos2, f32)>],
    blocked: &[LabelObstacle],
    reserved: &[Rect],
    remaining: &BTreeSet<(String, usize)>,
    spans: &[Option<Rect>],
    dirty: Rect,
    free: &mut [usize],
) {
    let touched: Vec<usize> = remaining
        .iter()
        .map(|(_, idx)| *idx)
        .filter(|idx| spans[*idx].is_some_and(|span| span.intersects(dirty)))
        .collect();
    for idx in touched {
        free[idx] = free_candidate_count(
            &requests[idx],
            &requests[idx].as_rect_fn(),
            &candidates[idx],
            blocked,
            reserved,
            remaining,
            idx,
        );
    }
}

fn free_candidate_count(
    request: &LabelRequest,
    rect_of: &impl Fn(Pos2, f32) -> Rect,
    candidates: &[(Pos2, f32)],
    blocked: &[LabelObstacle],
    reserved: &[Rect],
    remaining: &BTreeSet<(String, usize)>,
    idx: usize,
) -> usize {
    candidates
        .iter()
        .filter(|(anchor, rotation)| {
            occupied(request, rect_of, *anchor, *rotation)
                .into_iter()
                .all(|rect| {
                    !blocked
                        .iter()
                        .any(|other| other.blocks(&request.name, rect))
                        && reserved_conflicts(rect, reserved, remaining, idx) == 0
                })
        })
        .count()
}

fn candidates_for(request: &LabelRequest) -> Vec<(Pos2, f32)> {
    let exit = if request.exit.length_sq() < 1e-6 {
        vec2(1.0, 0.0)
    } else {
        request.exit
    };
    let perpendicular = vec2(-exit.y, exit.x);
    let mut out = Vec::new();

    // Rank 0 — straight out along the pin exit, nearest first. This is the
    // drawing everyone expects, so it gets the deepest ladder before we start
    // stepping sideways.
    for grids in STANDOFF_GRIDS {
        out.push((
            snap(request.origin + exit * (GRID_PX * grids)),
            terminal_rotation_for(request.shape, exit),
        ));
    }
    // Ranks 1–2 — out along the exit, then offset perpendicular. The stub keeps
    // leaving along the pin exit and turns once, so it stays orthogonal.
    // Sweeping the two offsets independently (rather than locking them
    // together) is what gives a crowded pin somewhere to go: a connector's pins
    // are a couple of grids apart while a label is several grids long, so the
    // diagonal-only ladder ran out of room and every terminal came back forced.
    for side in [perpendicular, -perpendicular] {
        for along_grids in STANDOFF_GRIDS.iter().take(3) {
            for side_grids in SIDE_STEP_GRIDS {
                let anchor = snap(
                    request.origin + exit * (GRID_PX * along_grids) + side * (GRID_PX * side_grids),
                );
                out.push((anchor, terminal_rotation_for(request.shape, side)));
            }
        }
    }
    // Deliberately no "back along the exit" rank: that anchor lands inside the
    // symbol the pin belongs to, so the flag overlaps its own body. A label
    // pushed further out along a legal direction is always the better answer.
    out
}

/// The last-resort ladder: everything [`candidates_for`] deliberately does not
/// offer, because it is further away than a tidy schematic wants (tokito#693).
///
/// [`place_labels`] reaches for this when the preferred ladder cannot find
/// a visually clear, electrically legal seat. A longer lead can clear a
/// visual conflict or recover a connection that would otherwise be dropped.
///
/// It is deliberately *not* simply "more of the same". A crowded terminal is
/// usually walled in near the pin, so the two axes that matter are reach along
/// the exit (a longer stub that clears the obstruction outright) and sideways
/// room at the standoffs the preferred ladder only ever tries head-on.
///
/// The one thing it does not do is loosen the separation veto: every candidate
/// here still has to survive [`TerminalSeparation::is_separated`]. Drawing a
/// lead line onto another net's copper merges two nets, which is strictly
/// worse than the missing connection this ladder exists to avoid.
fn far_candidates_for(request: &LabelRequest) -> Vec<(Pos2, f32)> {
    let exit = if request.exit.length_sq() < 1e-6 {
        vec2(1.0, 0.0)
    } else {
        request.exit
    };
    let perpendicular = vec2(-exit.y, exit.x);
    let mut out = Vec::new();

    // A KiCad-style flag may attach directly to the pin. Keep this in the
    // fallback ladder so a tidy short lead still wins whenever one exists;
    // direct attachment is the electrically honest answer when the pin's
    // first routing grid is occupied and every lead-line candidate is
    // therefore impossible.
    out.push((request.origin, terminal_rotation_for(request.shape, exit)));

    // Rank 3 — a plainly longer stub straight out along the exit. Still the
    // most legible answer of the three, so it goes first.
    for grids in FAR_STANDOFF_GRIDS {
        out.push((
            snap(request.origin + exit * (GRID_PX * grids)),
            terminal_rotation_for(request.shape, exit),
        ));
    }
    // Rank 4 — sideways room at the standoffs `candidates_for` only ever tries
    // head-on (it stops sweeping perpendicular offsets after three grids of
    // reach), then sideways room beyond its perpendicular reach at every
    // standoff. Between them these cover the L-shaped detours around an
    // obstruction that sits squarely on the pin's exit.
    for side in [perpendicular, -perpendicular] {
        for along_grids in STANDOFF_GRIDS.iter().skip(3) {
            for side_grids in SIDE_STEP_GRIDS {
                let anchor = snap(
                    request.origin + exit * (GRID_PX * along_grids) + side * (GRID_PX * side_grids),
                );
                out.push((anchor, terminal_rotation_for(request.shape, side)));
            }
        }
    }
    for side in [perpendicular, -perpendicular] {
        for along_grids in STANDOFF_GRIDS {
            for side_grids in FAR_SIDE_STEP_GRIDS {
                let anchor = snap(
                    request.origin + exit * (GRID_PX * along_grids) + side * (GRID_PX * side_grids),
                );
                out.push((anchor, terminal_rotation_for(request.shape, side)));
            }
        }
    }
    out
}

fn snap(p: Pos2) -> Pos2 {
    pos2(
        (p.x / GRID_PX).round() * GRID_PX,
        (p.y / GRID_PX).round() * GRID_PX,
    )
}

fn rotation_for(direction: Vec2) -> f32 {
    if direction.x.abs() >= direction.y.abs() {
        if direction.x < 0.0 {
            180.0
        } else {
            0.0
        }
    } else if direction.y < 0.0 {
        270.0
    } else {
        90.0
    }
}

/// Rotation for a generated net label whose anchor is `lead_from_pin` away
/// from the pin/lead origin. Label graphics anchor at their pointed electrical
/// tip, so that tip faces back toward the lead rather than away from it.
pub fn generated_net_label_rotation(lead_from_pin: Vec2) -> f32 {
    rotation_for(-lead_from_pin)
}

/// Net-label graphics anchor at their pointed electrical tip. A generated
/// label sits at the far end of a lead line, so its tip must face back toward
/// that line rather than continue along the pin's outward exit direction.
/// Power graphics are rotationally symmetric/vertical and keep the placement
/// direction used before this distinction existed.
fn terminal_rotation_for(shape: LabelShape, approach: Vec2) -> f32 {
    match shape {
        LabelShape::Net(_) => generated_net_label_rotation(approach),
        LabelShape::Power => rotation_for(approach),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(key: &str, name: &str, origin: Pos2, exit: Vec2) -> LabelRequest {
        LabelRequest {
            key: key.to_string(),
            name: name.to_string(),
            shape: LabelShape::Net(NetLabelKind::Global),
            origin,
            exit,
        }
    }

    /// A separation policy over a fixed set of forbidden anchors (`None`
    /// refuses everything), and a log of what the pass seated.
    struct Refuse {
        forbidden: Option<Vec<Pos2>>,
        accepted: Vec<(usize, Pos2)>,
    }

    impl Refuse {
        fn nothing() -> Self {
            Self {
                forbidden: Some(Vec::new()),
                accepted: Vec::new(),
            }
        }

        fn these(forbidden: Vec<Pos2>) -> Self {
            Self {
                forbidden: Some(forbidden),
                accepted: Vec::new(),
            }
        }

        fn everything() -> Self {
            Self {
                forbidden: None,
                accepted: Vec::new(),
            }
        }
    }

    impl TerminalSeparation for Refuse {
        fn is_separated(&mut self, _idx: usize, anchor: Pos2, _rotation_deg: f32) -> bool {
            match &self.forbidden {
                None => false,
                Some(points) => !points.iter().any(|p| p.distance(anchor) < GRID_PX * 0.25),
            }
        }

        fn accept(&mut self, idx: usize, anchor: Pos2, _rotation_deg: f32) {
            self.accepted.push((idx, anchor));
        }
    }

    /// A separation policy that refuses every anchor within `radius` of the
    /// origin — a terminal walled in by foreign copper, which is what
    /// `TerminalSeparator` reports in the app when a crowded pin's every short
    /// lead line would touch another net.
    struct RefuseNear {
        radius: f32,
        accepted: Vec<(usize, Pos2)>,
    }

    impl TerminalSeparation for RefuseNear {
        fn is_separated(&mut self, _idx: usize, anchor: Pos2, _rotation_deg: f32) -> bool {
            anchor.distance(Pos2::ZERO) > self.radius
        }

        fn accept(&mut self, idx: usize, anchor: Pos2, _rotation_deg: f32) {
            self.accepted.push((idx, anchor));
        }
    }

    /// `place_labels` with an accept-everything veto — the pure visual solver,
    /// which is what most of these tests are about. Every request must come
    /// back placed: with nothing refused the only way to get `None` is an
    /// empty candidate list, which `candidates_for` never produces.
    fn place_all(requests: &[LabelRequest], obstacles: &[LabelObstacle]) -> Vec<LabelPlacement> {
        place_labels(requests, obstacles, &mut Refuse::nothing())
            .into_iter()
            .map(|p| p.expect("nothing refused, so every request must be placed"))
            .collect()
    }

    fn rects(requests: &[LabelRequest], placements: &[LabelPlacement]) -> Vec<Rect> {
        requests
            .iter()
            .zip(placements)
            .map(|(r, p)| terminal_world_rect(&r.name, r.shape, p.anchor, p.rotation_deg))
            .collect()
    }

    /// The `separated` veto is a HARD filter, not a preference: a refused
    /// anchor must not be taken even when it is the only conflict-free one.
    ///
    /// This is the whole point of the tokito#667 Phase 4 collapse. While the
    /// electrical check lived downstream, the solver was free to pick an
    /// unusable anchor and let something else argue with it; now the answer
    /// has to be legal by construction.
    #[test]
    fn a_refused_anchor_is_never_taken_667() {
        let requests = vec![request("a", "NETA", Pos2::ZERO, vec2(1.0, 0.0))];
        let clean = place_all(&requests, &[]);
        assert_eq!(
            clean[0].anchor,
            pos2(GRID_PX, 0.0),
            "the first standoff is the unconstrained answer"
        );

        let mut separation = Refuse::these(vec![pos2(GRID_PX, 0.0)]);
        let placed = place_labels(&requests, &[], &mut separation);
        let placed = placed[0].expect("the rest of the ladder is still available");
        assert_ne!(
            placed.anchor,
            pos2(GRID_PX, 0.0),
            "a refused anchor was taken anyway"
        );
        assert!(
            !placed.forced,
            "nothing is on the sheet, so the fallback is still conflict-free"
        );
        assert_eq!(
            separation.accepted,
            vec![(0, placed.anchor)],
            "accept must be called exactly once, with the anchor that was seated"
        );
    }

    /// A terminal with nowhere legal to go comes back `None` rather than being
    /// parked somewhere unsafe.
    ///
    /// `place_labels` used to end with an unconditional
    /// `origin + exit * GRID` fallback. That was safe only because the
    /// downstream ladder re-tested whatever came out of it; with the veto
    /// living inside the solver, synthesising an untested anchor is the one
    /// way this function can short two nets. The caller reports the `None` and
    /// leaves the pin visibly unconnected, which beats a silent merge.
    #[test]
    fn a_terminal_with_no_legal_anchor_is_not_placed_667() {
        let requests = vec![request("a", "NETA", Pos2::ZERO, vec2(1.0, 0.0))];
        let mut separation = Refuse::everything();
        let placed = place_labels(&requests, &[], &mut separation);
        assert_eq!(placed, vec![None]);
        assert!(
            separation.accepted.is_empty(),
            "nothing was seated, so nothing may have been accepted"
        );
    }

    /// tokito#693 — a terminal walled in out to the preferred ladder's whole
    /// reach must fall back to a longer stub, not be dropped.
    ///
    /// `candidates_for` never steps more than six grids along the exit nor
    /// more than `sqrt(3² + 6²) ≈ 6.71` grids away in total, so a veto that
    /// refuses everything inside 6.9 grids refuses all forty-two of its
    /// candidates and nothing else. Before this fix that was the end of it:
    /// `place_labels` returned `None`, the caller drew no label, and the pin
    /// came off its net with only an eval-report line to show for it.
    #[test]
    fn a_walled_in_terminal_reaches_further_rather_than_being_dropped_693() {
        let requests = vec![request("a", "GND", Pos2::ZERO, vec2(1.0, 0.0))];
        let mut separation = RefuseNear {
            radius: GRID_PX * 6.9,
            accepted: Vec::new(),
        };
        let placed = place_labels(&requests, &[], &mut separation);
        let placed = placed[0].expect(
            "every near candidate is refused, but a longer stub is legal — the \
             connection must survive (tokito#693)",
        );
        assert!(
            placed.anchor.distance(Pos2::ZERO) > GRID_PX * 6.9,
            "the fallback took a refused anchor at {:?}",
            placed.anchor
        );
        assert_eq!(
            separation.accepted,
            vec![(0, placed.anchor)],
            "accept must be called exactly once, with the anchor that was seated"
        );
    }

    #[test]
    fn clear_fallback_preempts_a_forced_preferred_candidate() {
        let requests = vec![LabelRequest {
            shape: LabelShape::Power,
            ..request("a", "GND", Pos2::ZERO, vec2(1.0, 0.0))
        }];
        // The blocker overlaps the first flag but clears its lead corridor.
        let blocker = Rect::from_min_max(pos2(GRID_PX, 10.0), pos2(GRID_PX + 1.0, 15.0));
        let mut separation = Refuse::these(
            candidates_for(&requests[0])
                .into_iter()
                .map(|(anchor, _)| anchor)
                .chain(std::iter::once(Pos2::ZERO))
                .filter(|anchor| *anchor != pos2(GRID_PX, 0.0))
                .collect(),
        );
        let placed = place_labels(&requests, &[LabelObstacle::fixed(blocker)], &mut separation);
        let placed = placed[0].expect("the far ladder has a clear seat");
        assert_ne!(placed.anchor, Pos2::ZERO);
        assert!(candidates_for(&requests[0])
            .iter()
            .all(|(anchor, _)| *anchor != placed.anchor));
        assert!(!placed.forced);
    }

    #[test]
    fn equally_blocked_far_seats_keep_the_preferred_anchor() {
        let requests = vec![LabelRequest {
            shape: LabelShape::Power,
            ..request("a", "GND", Pos2::ZERO, vec2(1.0, 0.0))
        }];
        let blocker = LabelObstacle::fixed(Rect::EVERYTHING);
        let mut separation = Refuse::nothing();
        let placed = place_labels(&requests, &[blocker], &mut separation);
        let placed = placed[0].expect("all seats are electrically permitted");
        assert!(placed.forced);
        assert_eq!(placed.anchor, pos2(GRID_PX, 0.0));
    }

    /// A label must not park on a still-unplaced terminal's one grid of exit.
    ///
    /// `b`'s pin sits three grids to the right of `a`'s and exits the same
    /// way, so `a`'s natural third standoff lands exactly on the patch `b` has
    /// to leave through. Every candidate `b` could then take runs its lead
    /// line through `a`'s flag. On the golden fixture this is not hypothetical
    /// and not cosmetic: it is how `J1.A1` fell off `GND` altogether
    /// (tokito#667 Phase 4).
    #[test]
    fn a_label_does_not_wall_in_another_terminals_exit_667() {
        let exit = vec2(1.0, 0.0);
        // `a`'s ladder is blocked at its first two standoffs, so the third —
        // right on top of `b`'s pin exit — is the one it would otherwise reach
        // for.
        let blocker =
            Rect::from_min_max(pos2(GRID_PX * 0.5, -GRID_PX), pos2(GRID_PX * 2.5, GRID_PX));
        let requests = vec![
            request("a", "NETA", Pos2::ZERO, exit),
            request("b", "NETB", pos2(GRID_PX * 3.0, 0.0), exit),
        ];
        let placed = place_all(&requests, &[LabelObstacle::fixed(blocker)]);

        let b_exit = exit_reservation(&requests[1]);
        let a_rect = terminal_world_rect(
            &requests[0].name,
            requests[0].shape,
            placed[0].anchor,
            placed[0].rotation_deg,
        );
        assert!(
            !a_rect.intersects(b_exit),
            "a's flag at {:?} ({a_rect:?}) sits on b's only way off its pin ({b_exit:?})",
            placed[0].anchor
        );
    }

    #[test]
    fn stacked_labels_do_not_overlap_each_other() {
        let requests = vec![
            request("a", "VBUS", pos2(0.0, 0.0), vec2(1.0, 0.0)),
            request("b", "SHIELD", pos2(0.0, GRID_PX), vec2(1.0, 0.0)),
            request("c", "GND", pos2(0.0, GRID_PX * 2.0), vec2(1.0, 0.0)),
        ];

        let placed = place_all(&requests, &[]);
        let boxes = rects(&requests, &placed);

        for i in 0..boxes.len() {
            for j in (i + 1)..boxes.len() {
                assert!(
                    !boxes[i].intersects(boxes[j]),
                    "labels {i} and {j} overlap: {:?} vs {:?}",
                    boxes[i],
                    boxes[j]
                );
            }
        }
    }

    #[test]
    fn labels_avoid_pre_existing_user_objects() {
        // A user symbol body squarely on the natural label position.
        let blocker = Rect::from_min_max(pos2(GRID_PX * 0.5, -20.0), pos2(GRID_PX * 4.0, 20.0));
        let requests = vec![request("a", "NETA", Pos2::ZERO, vec2(1.0, 0.0))];

        let placed = place_all(&requests, &[LabelObstacle::fixed(blocker)]);
        let boxes = rects(&requests, &placed);

        assert!(
            !boxes[0].intersects(blocker),
            "label landed on the pre-existing object: {:?}",
            boxes[0]
        );
    }

    #[test]
    fn placement_is_deterministic_and_order_independent() {
        let a = request("a", "VBUS", pos2(0.0, 0.0), vec2(1.0, 0.0));
        let b = request("b", "SHIELD", pos2(0.0, GRID_PX), vec2(1.0, 0.0));
        let forward = place_all(&[a.clone(), b.clone()], &[]);
        let backward = place_all(&[b, a], &[]);
        assert_eq!(forward[0], backward[1]);
        assert_eq!(forward[1], backward[0]);
    }

    #[test]
    fn first_candidate_is_the_closest_standoff_along_the_pin_exit() {
        let requests = vec![request("a", "N", Pos2::ZERO, vec2(1.0, 0.0))];
        let placed = place_all(&requests, &[]);
        assert_eq!(placed[0].anchor, pos2(GRID_PX, 0.0));
        assert_eq!(placed[0].rotation_deg, 180.0);
        assert!(!placed[0].forced);
    }

    #[test]
    fn manual_flag_faces_wire_at_either_end_regardless_of_storage_order() {
        let anchor = pos2(120.0, -40.0);
        for (delta, expected) in [
            (vec2(80.0, 0.0), 0.0),
            (vec2(-80.0, 0.0), 180.0),
            (vec2(0.0, 80.0), 90.0),
            (vec2(0.0, -80.0), 270.0),
        ] {
            let other = anchor + delta;
            let interior = anchor + delta * 0.5;
            let forward = WireSegment::new(anchor, other, "SIG");
            let reverse = WireSegment::new(other, anchor, "SIG");
            assert_eq!(
                wire_aligned_rotation(anchor, std::slice::from_ref(&forward)),
                expected
            );
            assert_eq!(
                wire_aligned_rotation(anchor, std::slice::from_ref(&reverse)),
                expected
            );
            assert_eq!(
                wire_aligned_rotation(interior, &[forward]),
                wire_aligned_rotation(interior, &[reverse]),
            );
        }
    }

    #[test]
    fn generated_net_label_tip_faces_back_toward_its_lead_768() {
        for (exit, expected_rotation) in [
            (vec2(1.0, 0.0), 180.0),
            (vec2(-1.0, 0.0), 0.0),
            (vec2(0.0, 1.0), 270.0),
            (vec2(0.0, -1.0), 90.0),
        ] {
            let request = request("a", "EN", Pos2::ZERO, exit);
            let placed = place_all(&[request], &[]);
            assert_eq!(placed[0].rotation_deg, expected_rotation);
        }
    }

    #[test]
    fn global_label_shape_and_text_stay_behind_the_wire_at_all_rotations() {
        use GlobalLabelShape::*;
        for (shape, near_point, far_point) in [
            (Input, true, false),
            (Output, false, true),
            (Bidirectional, true, true),
            (TriState, true, true),
            (Passive, false, false),
        ] {
            for (rotation, wire) in [
                (0.0, Vec2::X),
                (90.0, Vec2::Y),
                (180.0, -Vec2::X),
                (270.0, -Vec2::Y),
            ] {
                for name in ["A", "WWWWWWWWWWWWWWWWWWWWWWWW"] {
                    let size = global_label_text_size(name);
                    let geometry = global_label_geometry(shape, Pos2::ZERO, rotation, size, 1.0);
                    let back = |p: Pos2| -p.to_vec2().dot(wire);
                    let [tip, near, far, end, _, _] = geometry.outline;
                    assert_eq!(tip, Pos2::ZERO);
                    assert!(geometry.outline.into_iter().all(|p| back(p) >= 0.0));
                    assert_eq!(back(near) > 0.0, near_point);
                    assert_eq!(back(end) > back(far), far_point);
                    assert!(back(geometry.text_center) - size.x * 0.5 > back(near));
                    assert!(back(geometry.text_center) + size.x * 0.5 < back(far));
                    assert_eq!(geometry.text_angle == 0.0, wire.y == 0.0);
                }
            }
        }
    }

    #[test]
    fn authored_height_scales_the_outline_and_absent_height_keeps_the_default() {
        let wpm = crate::layout::canvas::sch_world_per_mm();
        let kind = NetLabelKind::Global;
        assert_eq!(label_text_scale(kind, None), 1.0);
        let scale = label_text_scale(kind, Some(1_270_000));
        assert!((scale * annot::LABEL_TEXT_SIZE - 1.27 * wpm).abs() < 1e-3);
        for rotation in [0.0, 90.0, 180.0, 270.0] {
            let rect =
                |height| sized_label_world_rect("SDA", kind, None, height, Pos2::ZERO, rotation);
            let (small, large) = (rect(None), rect(Some(1_270_000)));
            let pad = 2.0 * INK_HALF_WIDTH;
            assert!((large.width() - pad - (small.width() - pad) * scale).abs() < 0.01);
            assert!((large.height() - pad - (small.height() - pad) * scale).abs() < 0.01);
        }
    }

    #[test]
    fn authored_local_label_bounds_clear_adjacent_wire_in_all_orientations() {
        let anchor = Pos2::ZERO;
        let font = 1.27 * crate::layout::canvas::sch_world_per_mm();
        for (rotation, forward, above) in [
            (0.0, Vec2::X, -Vec2::Y),
            (90.0, Vec2::Y, -Vec2::X),
            (180.0, -Vec2::X, -Vec2::Y),
            (270.0, -Vec2::Y, -Vec2::X),
        ] {
            let rect = sized_label_world_rect(
                "USB_FTDI_N",
                NetLabelKind::Local,
                None,
                Some(1_270_000),
                anchor,
                rotation,
            );
            assert!(rect.contains(anchor));
            assert!(rect.contains(anchor + forward * font + above * font));
            assert!(!rect.contains(anchor - forward * font));
            assert!(!rect.contains(anchor + forward * font + above * (2.0 * font)));
        }
    }

    #[test]
    fn label_rect_grows_with_the_name() {
        let short = label_world_rect("A", NetLabelKind::Global, Pos2::ZERO, 0.0);
        let long = label_world_rect("VERY_LONG_NET", NetLabelKind::Global, Pos2::ZERO, 0.0);
        assert!(long.width() > short.width());
    }

    /// `CHAR_ADVANCE_EM` and `TEXT_HEIGHT_PER_TEXT_UNIT` are the only two
    /// numbers in this module that are guesses about a font rather than
    /// geometry we control. Pin them against the REAL galleys egui produces,
    /// for a corpus of names shaped like the ones generated schematics
    /// actually carry — a font swap or a careless edit must fail here rather
    /// than silently under-report a label's footprint (which is how the
    /// solver comes to certify a clearance that is not there).
    ///
    /// This measures egui's text *shaping*, not painting — no `Painter`, no
    /// window, no `egui_kittest`. A bare [`egui::Context`] run through one
    /// empty pass (`run_ui`, part of plain `egui`, not `eframe`) is enough to
    /// load the default fonts and lay out a galley; that keeps this test next
    /// to the private `text_width`/`text_height` heuristic it pins, in the
    /// crate that owns them, without pulling a GUI test harness into a
    /// no-GUI layout crate (tokito#667 Phase 4).
    #[test]
    fn modelled_text_width_bounds_the_real_font() {
        const CORPUS: &[&str] = &[
            "GND",
            "VSS",
            "VDD",
            "+3V3",
            "+5V",
            "-12V",
            "VBUS",
            "VBAT",
            "SHIELD",
            "NET_SEL",
            "USB_DP",
            "USB_DM",
            "SWDIO",
            "SWCLK",
            "VDDIO_1V8",
            "SDA",
            "SCL",
            "nRESET",
            "CAN_H",
            "XTAL_IN",
        ];

        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            for size in [annot::SMALL_TEXT_SIZE, annot::LABEL_TEXT_SIZE] {
                for name in CORPUS {
                    let galley = ui.painter().layout_no_wrap(
                        (*name).to_string(),
                        egui::FontId::proportional(size),
                        egui::Color32::WHITE,
                    );
                    let modelled_w = text_width(name, size);
                    assert!(
                        modelled_w >= galley.size().x,
                        "text_width({name:?}, {size}) = {modelled_w} but the font \
                         lays it out at {} — the model must BOUND the ink",
                        galley.size().x
                    );
                    let modelled_h = text_height(size);
                    assert!(
                        modelled_h >= galley.size().y,
                        "text_height({size}) = {modelled_h} but the galley is {} tall",
                        galley.size().y
                    );
                }
            }
        });
        output.textures_delta.clear();
    }

    #[test]
    fn rotated_label_rect_is_tall_not_wide() {
        let flat = label_world_rect("SIGNAL", NetLabelKind::Global, Pos2::ZERO, 0.0);
        let upright = label_world_rect("SIGNAL", NetLabelKind::Global, Pos2::ZERO, 90.0);
        assert!(flat.width() > flat.height());
        assert!(upright.height() > upright.width());
    }

    // ---- power flag rects match what annot_graphics actually paints (#647) --
    //
    // These pin `power_world_rect` to the two painters it models. The old rect
    // was one symmetric box (`±16` wide, `-12 .. +30` tall) used for both
    // variants, but a ground and a supply are asymmetric in OPPOSITE
    // directions, so the single box was wrong for each in a different way.
    // Under-reporting a footprint lets the solver seat two flags closer than
    // the graphics need, which is the overprint in board #647.

    #[test]
    fn ground_rect_covers_the_name_painted_to_its_right() {
        // `paint_power_by_name` draws a ground's name at `anchor + (14, 8)`
        // with `LEFT_CENTER`, so the text starts 14 right of the anchor and
        // runs rightward — `GND` reaches ~32.6, not the 16 the old box claimed.
        let r = power_world_rect("GND", Pos2::ZERO);
        let text_end = annot::GROUND_TEXT_LEAD + text_width("GND", annot::SMALL_TEXT_SIZE);
        assert!(
            r.max.x >= text_end,
            "ground rect stops at {} but its name is painted out to {text_end}",
            r.max.x
        );
    }

    #[test]
    fn ground_rect_claims_no_space_above_its_anchor() {
        // The ground graphic hangs entirely BELOW the anchor (stem to +10,
        // bars to +20) and its name sits at +8. Claiming space above the
        // anchor pushes the solver away from seats that are in fact free.
        //
        // tokito#667 Phase 3: the bound is now half a stroke width rather than
        // exactly zero, and that is a correction, not a loosening. The stem's
        // top END is the anchor, so the stroke centred on it really does put
        // ink `INK_HALF_WIDTH` above the anchor. The old assertion was only
        // right for a zero-width line. What this test exists to catch — the
        // rect reserving a whole text height of empty sky, as the pre-#647
        // symmetric box did — is unchanged and still enforced.
        let r = power_world_rect("GND", Pos2::ZERO);
        assert!(
            r.min.y >= -INK_HALF_WIDTH - 1e-3,
            "ground rect claims {} above the anchor, where only the {INK_HALF_WIDTH} \
             of stem ink is painted",
            -r.min.y
        );
    }

    #[test]
    fn supply_rect_covers_the_name_painted_above_it() {
        // `paint_power_symbol` draws the name at `tip + (0, -6)` with
        // `CENTER_BOTTOM`, so it rises a full text height above that baseline.
        let r = power_world_rect("+3V3", Pos2::ZERO);
        let text_top = -(annot::SUPPLY_TEXT_RISE + text_height(annot::LABEL_TEXT_SIZE));
        assert!(
            r.min.y <= text_top,
            "supply rect starts at {} but its name is painted up to {text_top}",
            r.min.y
        );
    }

    #[test]
    fn ground_and_supply_flags_one_pin_pitch_apart_do_not_overprint() {
        // The board #647 shape: a two-pin connector, its pins 2.54 mm apart
        // (one grid), one flagged +5V and the other GND.
        //
        // Honest scope: this is an INVARIANT guard, not a #647 regression test.
        // It stays green under the old symmetric rect too — at one grid of
        // separation the greedy solver already seated these two apart, and the
        // overprint in #647 came from the rect being wrong rather than from
        // this configuration. The three rect tests above are the ones that
        // pin the defect. This one exists so a future change to the candidate
        // ranking cannot quietly start stacking power flags.
        let requests = vec![
            LabelRequest {
                key: "p1".to_string(),
                name: "+5V".to_string(),
                shape: LabelShape::Power,
                origin: Pos2::ZERO,
                exit: vec2(1.0, 0.0),
            },
            LabelRequest {
                key: "p2".to_string(),
                name: "GND".to_string(),
                shape: LabelShape::Power,
                origin: pos2(0.0, GRID_PX),
                exit: vec2(1.0, 0.0),
            },
        ];

        let placed = place_all(&requests, &[]);
        let boxes = rects(&requests, &placed);
        assert!(
            !boxes[0].intersects(boxes[1]),
            "the +5V and GND flags overprint: {:?} vs {:?}",
            boxes[0],
            boxes[1]
        );
    }
}
