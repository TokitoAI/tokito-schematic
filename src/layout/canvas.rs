//! Schematic canvas types and viewport math (world ↔ screen, grid snap).

use std::collections::{BTreeMap, HashMap};

use crate::models::MirrorMode;
use egui::{Pos2, Rect, Vec2};
use uuid::Uuid;

/// Canonical schematic grid (aligned with LLM + schematic_gen guidance).
pub const GRID_PX: f32 = 40.0;
pub const CANVAS_UNDO_CAP: usize = 100;

/// Standard schematic grid pitch in millimetres (50 mil — same as common ECAD editors).
pub const SCH_MM_PER_GRID: f32 = 1.27;
/// Default pin-to-body spacing in millimetres (150 mil).
pub const SCH_PIN_PITCH_MM: f32 = 3.81;

/// World units per millimetre of library geometry (pins and graphics share this).
#[inline]
pub fn sch_world_per_mm() -> f32 {
    GRID_PX / SCH_MM_PER_GRID
}

/// ISO A4 schematic page (matches common ECAD sheet size in mm).
pub const SHEET_WIDTH_MM: f32 = 297.0;
pub const SHEET_HEIGHT_MM: f32 = 210.0;

/// Sheet border size in world units (centered on origin).
#[inline]
pub fn sheet_size_world() -> (f32, f32) {
    let wpm = sch_world_per_mm();
    (SHEET_WIDTH_MM * wpm, SHEET_HEIGHT_MM * wpm)
}

#[inline]
pub fn sheet_bounds_world() -> egui::Rect {
    let (w, h) = sheet_size_world();
    egui::Rect::from_center_size(egui::Pos2::ZERO, egui::vec2(w, h))
}

/// Reserved title-block area shared by rendering, generated placement, and
/// generated routing. Keeping this geometry here prevents those three systems
/// from drifting into subtly different definitions of "usable sheet".
pub fn title_block_world_rect(sheet_world: egui::Rect) -> Option<egui::Rect> {
    if !sheet_world.is_positive() {
        return None;
    }
    let page_w = sheet_world.width();
    let page_h = sheet_world.height();
    let margin = (page_w.min(page_h) * 0.012).clamp(GRID_PX, GRID_PX * 3.0);
    let max_w = (page_w - margin * 2.0).max(GRID_PX * 4.0);
    let max_h = (page_h - margin * 2.0).max(GRID_PX * 3.0);
    let min_w = (page_w * 0.25).min(max_w);
    let min_h = (GRID_PX * 7.0).min(max_h);
    let block_w = (page_w * 0.42).min(max_w).max(min_w);
    let block_h = (page_h * 0.16).min(max_h).max(min_h);
    Some(egui::Rect::from_min_max(
        egui::Pos2::new(
            sheet_world.max.x - margin - block_w,
            sheet_world.max.y - margin - block_h,
        ),
        egui::Pos2::new(sheet_world.max.x - margin, sheet_world.max.y - margin),
    ))
}

/// World-space symbol body half-extents fallback when pins are unknown.
pub const SYM_HALF_W: f32 = 56.0;
pub const SYM_HALF_H: f32 = 25.0;
/// Default pin distance from symbol origin for generated fallbacks.
pub fn pin_pitch_world() -> f32 {
    SCH_PIN_PITCH_MM * sch_world_per_mm()
}
pub const PIN_EDGE_WORLD: f32 = SCH_PIN_PITCH_MM * (GRID_PX / SCH_MM_PER_GRID);

/// Default schematic field height in mm (50 mil).
pub const SCH_FIELD_FONT_MM: f32 = 1.27;
/// Pin connection dot radius on canvas (screen px, before zoom clamp).
pub const PIN_VIS_RADIUS: f32 = 2.25;
pub const PIN_VIS_RADIUS_HOVER: f32 = 3.25;
/// Extra hit/paint margin around symbol pin bounds (world units).
pub const SYMBOL_HIT_PAD: f32 = 6.0;

// ---------------------------------------------------------------------------
// Conventional schematic line weights (tokito#667 Phase 3)
// ---------------------------------------------------------------------------
//
// Everything a schematic *draws* is sized in WORLD units and multiplied by
// zoom at paint time, so the drawing keeps its proportions at every zoom and
// the collision model in `editor::label_placement` (which is world-space)
// describes the same rectangle the painter fills. Fixed-pixel sizes are
// reserved for UI affordances that are deliberately NOT part of the drawing —
// the grid, selection rings and handles, hover rings, drag-preview
// rubber-bands, the sheet-name/title-block text.
//
// The widths come from KiCad, which is the de-facto convention:
// `eeschema/default_values.h` (wire 6 mil, bus 12 mil, graphic line 6 mil)
// and the KiCad Library Convention (symbol body outline 10 mil). The junction
// dot is KiCad's "auto" size, 6x the wire width.
//
// Only three line weights may appear in the drawing: wire, symbol body, bus.
// A fourth is a defect — see
// `editor::render::tests::stroke_weights::drawing_uses_exactly_three_world_scaled_weights`.

/// World units per mil. The unit key above fixes 1 grid = [`GRID_PX`] world
/// units = [`SCH_MM_PER_GRID`] mm = 50 mil, so a mil is `GRID_PX / 50`.
pub const WORLD_PER_MIL: f32 = GRID_PX / 50.0;

/// Wire (and non-electrical graphic line): 6 mil / 0.1524 mm.
pub const WIRE_WIDTH_WORLD: f32 = 6.0 * WORLD_PER_MIL;
/// Symbol body outline: 10 mil / 0.254 mm.
pub const SYMBOL_BODY_WIDTH_WORLD: f32 = 10.0 * WORLD_PER_MIL;
/// Bus: 12 mil — exactly 2x the wire, which is the whole point of the ratio.
pub const BUS_WIDTH_WORLD: f32 = 12.0 * WORLD_PER_MIL;
/// Junction dot diameter: 6x the wire width (36 mil).
pub const JUNCTION_DIAMETER_WORLD: f32 = 6.0 * WIRE_WIDTH_WORLD;

/// Floor for any world-scaled stroke, in screen px. Below ~1 px a line stops
/// being a line and starts being a dither pattern; the ratios between the
/// three weights are meaningless at sub-pixel widths anyway, so clamping the
/// floor costs nothing above z ~= 0.21 and keeps the drawing visible below it.
/// There is deliberately NO ceiling: zooming in makes copper fatter, exactly
/// as it does in every ECAD tool, and a ceiling would invert the weight
/// ordering (which is the bug this replaced).
pub const MIN_STROKE_PX: f32 = 1.0;

/// Smallest on-screen text size, in px, that is still worth painting.
///
/// This is the single legibility floor for the whole canvas. Text drawn
/// smaller than this is not readable — it degrades into ink noise that makes
/// an overview zoom *less* legible, not more — so it is skipped entirely
/// rather than shrunk further or clamped to a minimum size. Skipping is also
/// the only safe direction for the label collision model: it makes the painted
/// footprint SMALLER than `label_placement`'s rect, and that rect is a bound.
/// Clamping the font instead would make paint exceed the model at low zoom,
/// which is precisely the tokito#667 defect.
pub const MIN_LEGIBLE_TEXT_PX: f32 = 6.0;

/// Screen width for a world-space line weight at `zoom`.
#[inline]
pub fn stroke_px(world_width: f32, zoom: f32) -> f32 {
    (world_width * zoom).max(MIN_STROKE_PX)
}

#[inline]
pub fn wire_stroke_px(zoom: f32) -> f32 {
    stroke_px(WIRE_WIDTH_WORLD, zoom)
}

#[inline]
pub fn symbol_body_stroke_px(zoom: f32) -> f32 {
    stroke_px(SYMBOL_BODY_WIDTH_WORLD, zoom)
}

#[inline]
pub fn bus_stroke_px(zoom: f32) -> f32 {
    stroke_px(BUS_WIDTH_WORLD, zoom)
}

/// Screen size for a world-space text height at `zoom`, or `None` when it
/// falls below [`MIN_LEGIBLE_TEXT_PX`] and must not be painted at all.
#[inline]
pub fn legible_text_px(world_height: f32, zoom: f32) -> Option<f32> {
    let px = world_height * zoom;
    (px >= MIN_LEGIBLE_TEXT_PX).then_some(px)
}

#[inline]
pub fn snap_world_pos(p: Pos2) -> Pos2 {
    Pos2::new(
        (p.x / GRID_PX).round() * GRID_PX,
        (p.y / GRID_PX).round() * GRID_PX,
    )
}

/// Half-size of symbol hit/paint bounds from pin layout (world units).
///
/// tokito#551: reads the same `effective_pin_layout` wire-snap and painting
/// use, not the raw `sym.pin_layout` — a corrupted/empty layout used to
/// fall back to the generic `SYM_HALF_W`/`SYM_HALF_H` box here while every
/// other consumer (paint, wire-snap) had already moved on to the safe
/// placeholder spread, so the pickable rect, selection ring, marquee
/// bounds, label bounds, and ERC jump-to could all disagree with where the
/// pins actually are.
pub fn symbol_hit_half_extents(sym: &Sym) -> (f32, f32) {
    let layout = effective_pin_layout(sym);
    if layout.is_empty() {
        return (SYM_HALF_W, SYM_HALF_H);
    }
    let mut hx = 16.0_f32;
    let mut hy = 16.0_f32;
    for (_, x, y) in &layout {
        hx = hx.max(x.abs());
        hy = hy.max(y.abs());
    }
    (hx + SYMBOL_HIT_PAD, hy + SYMBOL_HIT_PAD)
}

/// After placement, nudge the symbol so its first pin sits on the schematic grid.
pub fn snap_symbol_pins_to_grid(sym: &mut Sym) {
    sym.pos = snap_world_pos(sym.pos);
    let Some((ref pin_name, _, _)) = sym.pin_layout.first() else {
        return;
    };
    let pin_world = symbol_pin_world(sym, pin_name);
    let snapped = snap_world_pos(pin_world);
    sym.pos += snapped - pin_world;
}

#[derive(Clone, PartialEq)]
pub struct Sym {
    /// Stable instance identity — survives refdes renames and save/load
    /// round trips (persisted as `DocumentSymbol::id`).
    pub uid: Uuid,
    pub ref_des: String,
    pub part_id: Option<Uuid>,
    pub pos: Pos2, // world coords
    /// Stored as degrees (matches `SchematicInstanceInput.rotation`).
    /// Only 90° steps are meaningful (KiCad orientation model).
    pub rotation_deg: f32,
    /// Mirror applied **before** rotation (Tokito transform order).
    pub mirror: MirrorMode,
    pub pins: Vec<String>,
    pub footprint_ref: Option<String>,
    /// Library symbol id (e.g. `Device:R`).
    pub symbol_id: Option<String>,
    /// Pin number + local world offset relative to symbol origin before
    /// mirror/rotation (Y down).
    pub pin_layout: Vec<(String, f32, f32)>,
    /// Per-pin electrical type from the catalog (`passive`, `power_in`,
    /// `no_connect`, ...). Keyed by the same string used in `pin_layout`
    /// (pin number when unnamed, otherwise pin name). Sparse — pins
    /// missing from the map default to `Unspecified` at the ERC layer.
    /// Populated at placement time from `BaseSymbolLibrary::pin_electrical_for`.
    pub pin_electrical: HashMap<String, crate::models::ElectricalPinType>,
    /// Schematic **Value** field (e.g. `10k`, `100n`, `MCP6002`).
    pub value: String,
    /// Extra symbol fields (`Footprint`, `Datasheet`, …).
    pub fields: BTreeMap<String, String>,
}

impl Sym {
    pub fn new_placed(
        ref_des: String,
        symbol_id: Option<String>,
        value: String,
        pos: Pos2,
        pins: Vec<String>,
        pin_layout: Vec<(String, f32, f32)>,
    ) -> Self {
        Self {
            uid: Uuid::new_v4(),
            ref_des,
            part_id: None,
            pos,
            rotation_deg: 0.0,
            mirror: MirrorMode::None,
            pins,
            footprint_ref: None,
            symbol_id,
            pin_layout,
            pin_electrical: HashMap::new(),
            value,
            fields: BTreeMap::new(),
        }
    }

    pub fn pin_number(&self, key: &str) -> String {
        self.fields
            .get(&format!("tokito_pin_number:{key}"))
            .cloned()
            .unwrap_or_else(|| key.to_string())
    }

    pub fn pin_display_name(&self, key: &str) -> String {
        self.fields
            .get(&format!("tokito_pin_name:{key}"))
            .cloned()
            .unwrap_or_else(|| key.to_string())
    }

    pub fn set_pin_metadata(&mut self, key: &str, number: &str, name: &str) -> Result<(), String> {
        let number = number.trim();
        let name = name.trim();
        if number.is_empty() {
            return Err("pin number cannot be empty".into());
        }
        if name.is_empty() {
            return Err("pin name cannot be empty".into());
        }
        if self
            .pin_layout
            .iter()
            .map(|(other, _, _)| other)
            .any(|other| other != key && self.pin_number(other) == number)
        {
            return Err(format!(
                "pin number '{number}' is already used by this instance"
            ));
        }
        self.fields
            .insert(format!("tokito_pin_number:{key}"), number.to_string());
        self.fields
            .insert(format!("tokito_pin_name:{key}"), name.to_string());
        Ok(())
    }
}

/// Resolve a pin endpoint's symbol: stable uid first, refdes as legacy fallback.
pub fn find_endpoint_symbol<'a>(symbols: &'a [Sym], ep: &PinEndpoint) -> Option<&'a Sym> {
    if !ep.sym_uid.is_nil() {
        if let Some(sym) = symbols.iter().find(|s| s.uid == ep.sym_uid) {
            return Some(sym);
        }
    }
    symbols.iter().find(|s| s.ref_des == ep.ref_des)
}

/// Mirror a local offset (world orientation, Y down). `X` flips vertically
/// (negates y), `Y` flips horizontally (negates x) — matches
/// `DocumentSymbol::absolute_pin_position`.
#[inline]
pub fn mirror_offset(v: Vec2, mirror: MirrorMode) -> Vec2 {
    match mirror {
        MirrorMode::None => v,
        MirrorMode::X => Vec2::new(v.x, -v.y),
        MirrorMode::Y => Vec2::new(-v.x, v.y),
    }
}

/// Rotate a local offset by the symbol rotation, quantized to 90° steps.
/// Exact swap/negate keeps grid-aligned offsets grid-aligned (no float drift).
#[inline]
pub fn rotate_offset_90(v: Vec2, rotation_deg: f32) -> Vec2 {
    let turns = ((rotation_deg / 90.0).round() as i32).rem_euclid(4);
    match turns {
        1 => Vec2::new(-v.y, v.x),
        2 => Vec2::new(-v.x, -v.y),
        3 => Vec2::new(v.y, -v.x),
        _ => v,
    }
}

/// Full symbol transform: mirror first, then rotate (KiCad rotates first, then mirrors).
#[inline]
pub fn sym_offset_to_world(v: Vec2, rotation_deg: f32, mirror: MirrorMode) -> Vec2 {
    rotate_offset_90(mirror_offset(v, mirror), rotation_deg)
}

/// Compose a world-space flip onto an existing (rotation, mirror) state.
/// `vertical` flips across the X axis (negates world y); otherwise across the
/// Y axis (negates world x). Covers KiCad's 8 canonical orientations.
pub fn compose_world_flip(
    rotation_deg: f32,
    mirror: MirrorMode,
    vertical: bool,
) -> (f32, MirrorMode) {
    let rot = rotation_deg.rem_euclid(360.0);
    let flip = if vertical {
        MirrorMode::X
    } else {
        MirrorMode::Y
    };
    // world = R(θ)·M; new = F·R(θ)·M = R(−θ)·(F·M).
    let new_rot = (-rot).rem_euclid(360.0);
    let combined = match (flip, mirror) {
        (f, MirrorMode::None) => Some(f),
        (MirrorMode::X, MirrorMode::X) | (MirrorMode::Y, MirrorMode::Y) => None,
        // X·Y = point reflection = R(180).
        (MirrorMode::X, MirrorMode::Y) | (MirrorMode::Y, MirrorMode::X) => {
            return ((new_rot + 180.0).rem_euclid(360.0), MirrorMode::None);
        }
        (MirrorMode::None, m) => Some(m),
    };
    (new_rot, combined.unwrap_or(MirrorMode::None))
}

/// First-class orthogonal wire segment (CAD geometry).
#[derive(Clone)]
pub struct WireSegment {
    pub id: uuid::Uuid,
    pub start: Pos2,
    pub end: Pos2,
    /// Topological net identity (stable across connected copper).
    pub net_id: uuid::Uuid,
    /// Human-readable net name (from labels / power / hints).
    pub net: String,
    /// Pin-attached start; position follows symbol when set.
    pub start_pin: Option<PinEndpoint>,
    /// Pin-attached end; position follows symbol when set.
    pub end_pin: Option<PinEndpoint>,
    /// P4 hierarchy: start anchored to a sheet-symbol pin or a hierarchical port;
    /// position follows that terminal. Mutually exclusive with `start_pin`.
    pub start_hier: Option<HierAnchorRef>,
    /// P4 hierarchy: end anchored to a sheet-symbol pin or a hierarchical port.
    pub end_hier: Option<HierAnchorRef>,
}

/// P4 hierarchy: identity of a wire endpoint anchored to a sheet-symbol pin or a
/// hierarchical port (mirrors the core `Anchor::SheetPin` / `Anchor::Port`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HierAnchorRef {
    SheetPin {
        sheet_symbol: Uuid,
        pin: Uuid,
    },
    Port(Uuid),
    /// P5 buses: end anchored to a bus ripper; position follows the ripper's
    /// `wire_point` (mirrors the core `Anchor::BusEntry`).
    BusEntry(Uuid),
}

impl WireSegment {
    pub fn new(start: Pos2, end: Pos2, net: impl Into<String>) -> Self {
        Self {
            id: uuid::Uuid::new_v4(),
            start,
            end,
            net_id: uuid::Uuid::new_v4(),
            net: net.into(),
            start_pin: None,
            end_pin: None,
            start_hier: None,
            end_hier: None,
        }
    }
}

/// The world position of `pin` on `sym`, or `None` when the symbol's
/// effective layout does not carry that pin (see `symbol_pin_local_offset`).
fn anchored_pin_world(symbols: &[Sym], pin: &PinEndpoint) -> Option<Pos2> {
    let sym = find_endpoint_symbol(symbols, pin)?;
    let local = symbol_pin_local_offset(sym, &pin.pin_name)?;
    Some(sym.pos + sym_offset_to_world(local, sym.rotation_deg, sym.mirror))
}

/// Report — never repair — how far the projection's wire geometry has drifted
/// from the symbol geometry it is anchored to (tokito#667 Phase 2).
///
/// This is the read-only half of [`sync_anchored_wire_endpoints`], and it
/// exists because a projection *refresh* must not be allowed to move copper.
/// Until Phase 2, `editor::net_sync::refresh_connectivity` opened by calling
/// the mutating version, so every commit, undo, redo, sheet switch and design
/// load teleported every pin-anchored endpoint onto whatever the projection
/// currently believed that pin's position to be — with no reroute. When the
/// projection's idea of a pin disagreed with the canonical document's (a
/// hosted-catalog symbol streaming in with different geometry under a wire
/// already anchored to it), the teleport left the segment diagonal, core
/// refused the whole projection, `restore_projection_from_core` re-projected
/// the good geometry, and the refresh that follows it immediately performed
/// the same teleport again. That loop is why the corruption survived core
/// rejecting it.
///
/// Returns `(drifted_endpoints, non_orthogonal_segments)`, logging each via
/// `tracing::error!`: both are real production conditions (a stale library, a
/// legacy document `EditorCore::from_v2` imported without validating), so
/// neither may panic — but neither may pass silently either.
pub fn report_anchored_geometry_drift(segments: &[WireSegment], symbols: &[Sym]) -> (usize, usize) {
    let mut drifted = 0;
    for seg in segments {
        for (side, endpoint, anchor) in [
            ("start", seg.start, seg.start_pin.as_ref()),
            ("end", seg.end, seg.end_pin.as_ref()),
        ] {
            let Some(anchor) = anchor else { continue };
            let Some(pin_world) = anchored_pin_world(symbols, anchor) else {
                continue;
            };
            if endpoint.distance(pin_world) > ORTHO_EPS {
                drifted += 1;
                tracing::error!(
                    segment_id = %seg.id,
                    net = %seg.net,
                    side,
                    ref_des = %anchor.ref_des,
                    pin = %anchor.pin_name,
                    endpoint = ?endpoint,
                    pin_world = ?pin_world,
                    "projected wire endpoint is not on the pin it is anchored to"
                );
            }
        }
    }

    let mut non_orthogonal = 0;
    for seg in segments {
        if !segment_is_orthogonal(seg) {
            non_orthogonal += 1;
            tracing::error!(
                segment_id = %seg.id,
                net = %seg.net,
                net_id = %seg.net_id,
                start = ?seg.start,
                end = ?seg.end,
                "projected wire segment is non-orthogonal"
            );
        }
    }
    (drifted, non_orthogonal)
}

/// Update segment endpoints that are anchored to symbol pins.
///
/// **Gesture-local only** (tokito#667 Phase 2). This is the rubber band: it
/// belongs to a symbol/hierarchy drag that is *in flight* between
/// `prepare_wires_for_symbol_move` and the single committing transaction, and
/// to nothing else. The write it makes never outlives that gesture — the
/// commit either lands (core owns the geometry from then on) or is refused
/// and `restore_projection_from_core` re-projects over it. Projection
/// refreshes deliberately no longer call this; they call
/// [`report_anchored_geometry_drift`] instead, which reports the same
/// condition without editing anything.
///
/// An endpoint whose anchored pin has no resolvable geometry (e.g. a stale
/// anchor left over after a library swap dropped that pin) is left exactly
/// where it was — see `symbol_pin_local_offset`'s doc comment. Moving it
/// would snap it onto every other unresolved pin's endpoint, coincident
/// inside the symbol body (tokito#667).
///
/// Returns the number of segments that ended this pass non-orthogonal
/// (`segment_is_orthogonal`), logging each one via `tracing::error!` so the
/// regression is visible in production, not only under test.
pub fn sync_anchored_wire_endpoints(segments: &mut [WireSegment], symbols: &[Sym]) -> usize {
    for seg in segments.iter_mut() {
        if let Some(pin) = &seg.start_pin {
            if let Some(sym) = find_endpoint_symbol(symbols, pin) {
                if let Some(local) = symbol_pin_local_offset(sym, &pin.pin_name) {
                    seg.start = sym.pos + sym_offset_to_world(local, sym.rotation_deg, sym.mirror);
                }
            }
        }
        if let Some(pin) = &seg.end_pin {
            if let Some(sym) = find_endpoint_symbol(symbols, pin) {
                if let Some(local) = symbol_pin_local_offset(sym, &pin.pin_name) {
                    seg.end = sym.pos + sym_offset_to_world(local, sym.rotation_deg, sym.mirror);
                }
            }
        }
    }

    let mut non_orthogonal = 0;
    for seg in segments.iter() {
        if !segment_is_orthogonal(seg) {
            non_orthogonal += 1;
            // DEBUG, not ERROR (tokito#706). Every caller of this function is
            // a gesture in flight — `drag_*_by_delta`, `finish_*_drag`,
            // `sync_wires_after_symbol_move` — and dragging one end of a
            // horizontal wire downward makes it diagonal. That is what a
            // rubber band IS; the canonical orthogonal route is computed once
            // at commit, by the core, exactly as this function's own doc
            // comment says.
            //
            // At ERROR it fired per segment per drag frame: a clean v0.0.14
            // session logged fifteen of these from a couple of drags, and the
            // release build now writes a log FILE, so it would fill it. Worse,
            // it buried the message that does mean corruption —
            // `report_anchored_geometry_drift`'s "projected wire segment is
            // non-orthogonal", which fires on a projection refresh, where
            // copper must never be diagonal. Same words, opposite meaning; one
            // of them had to stop shouting.
            //
            // The count is still returned, so a caller that wants to treat
            // this as a fault can — none does today.
            tracing::debug!(
                segment_id = %seg.id,
                net = %seg.net,
                net_id = %seg.net_id,
                start = ?seg.start,
                end = ?seg.end,
                "wire segment is non-orthogonal mid-gesture (rubber band; \
                 commit reroutes)"
            );
        }
    }
    non_orthogonal
}

/// The world position of `pin`, or `None` when no symbol in `symbols` carries
/// it (a stale anchor left behind by a library swap). Public so the editor can
/// re-derive a [`LabelAnchor`]'s offset against live geometry.
pub fn pin_world_position(symbols: &[Sym], pin: &PinEndpoint) -> Option<Pos2> {
    anchored_pin_world(symbols, pin)
}

/// Build the anchor for a label that a terminal solver just placed at `pos`
/// for `pin`. Returns `None` when the pin has no resolvable geometry, so an
/// unresolvable anchor is never recorded (an anchor with a made-up offset is
/// worse than no anchor: the next sync pass would act on it).
pub fn label_anchor_for(symbols: &[Sym], pin: &PinEndpoint, pos: Pos2) -> Option<LabelAnchor> {
    let pin_world = anchored_pin_world(symbols, pin)?;
    Some(LabelAnchor {
        pin: pin.clone(),
        offset: pos - pin_world,
    })
}

/// Re-anchor annotations whose owning pin moved, dragging the copper endpoint
/// each one terminates along with it (tokito#669).
///
/// The label half of [`sync_anchored_wire_endpoints`], and deliberately its
/// exact shape: same gesture-local contract, same "leave an unresolvable
/// anchor alone" rule, same single call site
/// (`SchematicEditor::sync_anchored_wire_endpoints`). It must run *after* that
/// function, so the pin ends of the stubs are already where the pins are.
///
/// The solved offset is replayed, never recomputed — `place_labels` is the
/// only thing allowed to choose where a label sits (tokito#667 Phase 4
/// part 2), and this reproduces its choice rather than second-guessing it.
///
/// **Why the copper moves too, and why that is not "geometry deciding
/// topology".** `crate::core`'s `ConnectivitySnapshot::attach_names`
/// binds a label to a net by *exact position coincidence* with the copper. A
/// label placed by `place_generated_terminals` sits exactly on the free end of
/// its own lead line. Moving the label alone would therefore break the binding
/// and silently un-name the net — strictly worse than the cosmetic stranding
/// it set out to fix. So the endpoints already coincident with the annotation
/// move by the same delta: this *preserves* an existing binding, it never
/// creates one, and coincidence is exact-integer (`points_coincide_exactly`),
/// the same rule core itself applies — no tolerance, so nothing merely nearby
/// is ever captured.
///
/// **The orthogonality guard.** Dragging one end of a bent lead line can leave
/// a segment diagonal, and a diagonal segment is refused by
/// `EditorCore::commit_v2` — which would revert the whole projection, the
/// corruption loop this epic exists to close. So each annotation's move is
/// applied tentatively and kept only when every segment it touched is
/// orthogonal afterwards; otherwise annotation and copper are both put back
/// and it is left exactly as it is today. A stranded label is a legibility
/// problem; a refused projection is a data-loss one.
///
/// Returns the number of annotations actually moved, so a caller can tell a
/// no-op pass from a real one.
pub fn sync_anchored_annotations(
    labels: &mut [NetLabel],
    power_symbols: &mut [PowerSymbol],
    segments: &mut [WireSegment],
    symbols: &[Sym],
) -> usize {
    let mut moved = 0;
    for (anchor, pos, name) in labels
        .iter_mut()
        .map(|l| (l.anchor.as_ref(), &mut l.pos, &l.name))
        .chain(
            power_symbols
                .iter_mut()
                .map(|p| (p.anchor.as_ref(), &mut p.pos, &p.name)),
        )
    {
        let Some(anchor) = anchor else { continue };
        // A pin whose geometry cannot be resolved leaves the annotation
        // exactly where it is, for the same reason
        // `sync_anchored_wire_endpoints` leaves such an endpoint alone: a
        // fabricated position is a regression, not a repair.
        let Some(pin_world) = anchored_pin_world(symbols, &anchor.pin) else {
            continue;
        };
        let target = pin_world + anchor.offset;
        let from = *pos;
        if target == from {
            continue;
        }

        // Which endpoints the annotation is currently sitting on, and so which
        // must travel with it to keep the binding core reads.
        let mut touched: Vec<(usize, bool)> = Vec::new();
        for (index, seg) in segments.iter().enumerate() {
            if points_coincide_exactly(seg.start, from) {
                touched.push((index, true));
            }
            if points_coincide_exactly(seg.end, from) {
                touched.push((index, false));
            }
        }

        *pos = target;
        for &(index, is_start) in &touched {
            let seg = &mut segments[index];
            if is_start {
                seg.start = target;
            } else {
                seg.end = target;
            }
        }

        let ok = touched
            .iter()
            .all(|&(index, _)| segment_is_orthogonal(&segments[index]));
        if ok {
            moved += 1;
            continue;
        }

        *pos = from;
        for &(index, is_start) in &touched {
            let seg = &mut segments[index];
            if is_start {
                seg.start = from;
            } else {
                seg.end = from;
            }
        }
        // DEBUG for the same reason as the segment case above (tokito#706):
        // this only runs mid-gesture, the refusal to follow is the CORRECT
        // outcome — a lead line that bent off-axis would be worse than a
        // label briefly left behind — and the commit reroute settles it. It
        // was firing seven times in one short session at ERROR.
        tracing::debug!(
            annotation = %name,
            ref_des = %anchor.pin.ref_des,
            pin = %anchor.pin.pin_name,
            from = ?from,
            target = ?target,
            "annotation did not follow its pin mid-gesture: the lead line \
             would have bent off-axis (commit reroutes)"
        );
    }
    moved
}

/// P4: update segment endpoints anchored to sheet-symbol pins / hierarchical
/// ports so they track the terminal's current projection position.
pub fn sync_anchored_hier_endpoints(
    segments: &mut [WireSegment],
    sheet_symbols: &[SheetSymbolProj],
    hier_ports: &[HierPortProj],
) {
    let resolve = |anchor: &HierAnchorRef| -> Option<Pos2> {
        match anchor {
            HierAnchorRef::SheetPin { sheet_symbol, pin } => sheet_symbols
                .iter()
                .find(|ss| ss.id == *sheet_symbol)
                .and_then(|ss| ss.pins.iter().find(|p| p.id == *pin).map(|p| ss.pin_pos(p))),
            HierAnchorRef::Port(id) => hier_ports.iter().find(|p| p.id == *id).map(|p| p.pos),
            // Bus rippers are not part of the P4 sheet-symbol/port drag path; a
            // ripper move syncs its anchored wires through the core MoveBusEntry
            // command instead.
            HierAnchorRef::BusEntry(_) => None,
        }
    };
    for seg in segments.iter_mut() {
        if let Some(anchor) = &seg.start_hier {
            if let Some(pos) = resolve(anchor) {
                seg.start = pos;
            }
        }
        if let Some(anchor) = &seg.end_hier {
            if let Some(pos) = resolve(anchor) {
                seg.end = pos;
            }
        }
    }
}

const ORTHO_EPS: f32 = 0.5;

/// True when a segment is strictly horizontal or vertical.
pub fn segment_is_orthogonal(seg: &WireSegment) -> bool {
    (seg.start.x - seg.end.x).abs() <= ORTHO_EPS || (seg.start.y - seg.end.y).abs() <= ORTHO_EPS
}

/// Tolerance for treating two wire endpoints as the same junction vertex.
pub const VERTEX_JOIN_EPS: f32 = 2.0;

pub const PIN_ATTACH_RADIUS: f32 = 18.0;

/// Wirable pin numbers for a symbol: the pin layout when present, else the
/// declared pin list, else a generic two-pin fallback. Implemented on top of
/// [`for_each_display_pin_name`] so the allocating and zero-allocation forms
/// can never drift (board #545 perf review: this used to duplicate the
/// precedence logic with its own `.clone()`s, one `Vec<String>`-allocating
/// call per symbol per frame from both the hit-test and render hot paths).
pub fn display_pins_for_symbol(sym: &Sym, _segments: &[WireSegment]) -> Vec<String> {
    let mut out = Vec::new();
    for_each_display_pin_name(sym, |name| out.push(name.to_string()));
    out
}

/// Zero-allocation twin of [`display_pins_for_symbol`] for per-frame hot
/// paths (hit-testing, rendering) that only need to visit each pin name, not
/// own a fresh `Vec<String>` of them — `enumerate_pickables` and
/// `paint_symbols` used to call the allocating form once per symbol on
/// *every* frame the canvas repaints (board #545), cloning every pin name
/// (and the whole `pins`/`pin_layout` collection, for the common cases) just
/// to immediately iterate it once and drop it. `display_pins_for_symbol`
/// delegates to this function, so the two can't drift by construction; the
/// precedence contract this function itself implements (pin_layout, then
/// pins, then a synthesized fallback) is pinned against concrete expected
/// output by
/// `for_each_display_pin_name_follows_precedence_pin_layout_then_pins_then_fallback`
/// below.
pub fn for_each_display_pin_name(sym: &Sym, mut visit: impl FnMut(&str)) {
    if !sym.pin_layout.is_empty() {
        for (name, _, _) in &sym.pin_layout {
            visit(name);
        }
        return;
    }
    if !sym.pins.is_empty() {
        for name in &sym.pins {
            visit(name);
        }
        return;
    }
    visit("1");
    visit("2");
}

/// Exact-integer point equality — world coordinates are always integers at
/// the persistence boundary (`sheets::doc_point`), so `.round()` recovers
/// the true grid-exact value from any float drift instead of guessing with a
/// distance tolerance.
fn points_coincide_exactly(p: Pos2, q: Pos2) -> bool {
    p.x.round() as i64 == q.x.round() as i64 && p.y.round() as i64 == q.y.round() as i64
}

/// Whether `p` lies EXACTLY on the orthogonal segment `a`-`b`, at integer
/// world-unit resolution — the same "no tolerance, coordinates are already
/// exact" rule `crate::core::infer_junctions` uses, not a pixel
/// near-miss.
pub fn point_exactly_on_segment(p: Pos2, a: Pos2, b: Pos2) -> bool {
    let (px, py) = (p.x.round() as i64, p.y.round() as i64);
    let (ax, ay) = (a.x.round() as i64, a.y.round() as i64);
    let (bx, by) = (b.x.round() as i64, b.y.round() as i64);
    if ax == bx {
        px == ax && py >= ay.min(by) && py <= ay.max(by)
    } else if ay == by {
        py == ay && px >= ax.min(bx) && px <= ax.max(bx)
    } else {
        false
    }
}

/// `p` lands exactly on `a`-`b`'s INTERIOR — on the segment, but not at
/// either of its own endpoints (a plain shared endpoint is not a T-join).
fn point_exactly_interior(p: Pos2, a: Pos2, b: Pos2) -> bool {
    point_exactly_on_segment(p, a, b)
        && !points_coincide_exactly(p, a)
        && !points_coincide_exactly(p, b)
}

/// RENDER-ONLY preview of T-junction dots (tokito#504 M2, fixed in the
/// review round): for every endpoint of the segments in `segments[gesture_start..]`
/// — the geometry belonging to the ACTIVE, uncommitted wire-draw gesture,
/// never the whole document — that lands exactly on another segment's
/// interior, deduplicated. `gesture_start` is
/// `editor.wire_chain_segment_start.unwrap_or(segments.len())`, so when no
/// chain is active the slice is empty and this returns nothing — the
/// earlier version scanned every committed segment against every other
/// committed segment on EVERY frame regardless of whether a gesture was even
/// in progress (O(n²) on the whole document, not the gesture) and used a
/// 4px/6px pixel-distance near-miss, so a genuinely disconnected endpoint
/// merely within a few world units of another wire rendered a dot forever,
/// with nothing in core ever backing it. Coincidence is now exact-integer
/// (`point_exactly_interior`), matching
/// `crate::core::infer_junctions`'s own rule — no tolerance, so no
/// phantom dot: this can only ever show a point core's real inference would
/// also draw once the gesture commits (this is the sole surviving use of the
/// deleted `junction_at_wire_crossing`'s intent, not its distance-based
/// implementation). It is still allowed to MUTATE nothing — the old
/// `state::maybe_add_junction` pushed a real, persisted `Junction` into the
/// projection mid-gesture, which is exactly the geometry-decides-topology
/// mid-gesture mutation plan §2.2 bans; committed truth for junction dots
/// comes only from core's `infer_junctions`, run authoritatively inside
/// `EditorCore::commit_v2` on every commit.
pub fn preview_junction_points(segments: &[WireSegment], gesture_start: usize) -> Vec<Pos2> {
    let mut points: Vec<Pos2> = Vec::new();
    let gesture = segments.get(gesture_start..).unwrap_or(&[]);
    for seg in gesture {
        for pos in [seg.start, seg.end] {
            if points
                .iter()
                .any(|p: &Pos2| points_coincide_exactly(*p, pos))
            {
                continue;
            }
            let touches_other_interior = segments
                .iter()
                .any(|other| point_exactly_interior(pos, other.start, other.end));
            if touches_other_interior {
                points.push(pos);
            }
        }
    }
    points
}

#[derive(Clone, Debug, Eq)]
pub struct PinEndpoint {
    /// Stable symbol uid (`Uuid::nil()` on anchors loaded from legacy
    /// documents that predate uid tracking).
    pub sym_uid: Uuid,
    pub ref_des: String,
    pub pin_name: String,
}

impl PinEndpoint {
    pub fn of(sym: &Sym, pin_name: impl Into<String>) -> Self {
        Self {
            sym_uid: sym.uid,
            ref_des: sym.ref_des.clone(),
            pin_name: pin_name.into(),
        }
    }
}

impl PartialEq for PinEndpoint {
    fn eq(&self, other: &Self) -> bool {
        if self.pin_name != other.pin_name {
            return false;
        }
        if !self.sym_uid.is_nil() && !other.sym_uid.is_nil() {
            self.sym_uid == other.sym_uid
        } else {
            self.ref_des == other.ref_des
        }
    }
}

/// The pin a net label / power symbol was solved *for*, plus the offset the
/// solver put between them (tokito#669).
///
/// `WireSegment` has carried `start_pin`/`end_pin` since the beginning, so
/// copper follows a pin whose geometry changes — a hosted-catalog symbol
/// streaming in with a different body, a part swap, a symbol drag. Labels
/// carried nothing, so the wire end moved and the label stayed behind: the
/// "labels stranded in empty space while the copper moved" symptom. This is
/// the label's half of that anchor.
///
/// `offset` is *not* a placement decision. `label_placement::place_labels`
/// owns where a label goes; this records where it put it, relative to the pin,
/// so the same solved position can be reconstituted after the pin moves
/// instead of being silently abandoned. It is refreshed whenever anything
/// other than the re-anchor pass moves the label (a user drag), and derived
/// from live geometry on load, so it never needs to be persisted itself.
#[derive(Clone, Debug, PartialEq)]
pub struct LabelAnchor {
    pub pin: PinEndpoint,
    pub offset: Vec2,
}

#[derive(Clone)]
pub struct NetLabel {
    /// Electrical scope retained through editor hydration and save.
    pub kicad_global_scope: bool,
    /// Authored glyph height in nanometres. `None` keeps the default size.
    pub text_height_nm: Option<u32>,
    pub shape: Option<crate::models::GlobalLabelShape>,
    /// Stable identity preserved across save/load (diff-friendly documents).
    pub id: Uuid,
    pub name: String,
    pub pos: Pos2,
    pub kind: crate::models::NetLabelKind,
    pub rotation_deg: f32,
    /// The pin this label names, when it was placed for one (tokito#669).
    /// `None` for a hand-placed label, and for every label loaded from a
    /// document written before this field existed — both behave exactly as
    /// they did before: nothing re-anchors them.
    pub anchor: Option<LabelAnchor>,
}

impl NetLabel {
    pub(crate) fn electrical_kind(&self, promoted: bool) -> crate::models::NetLabelKind {
        if promoted {
            crate::models::NetLabelKind::Global
        } else {
            self.kind
        }
    }
}

#[derive(Clone)]
pub struct Junction {
    pub id: Uuid,
    pub pos: Pos2,
}

impl Junction {
    pub fn at(pos: Pos2) -> Self {
        Self {
            id: Uuid::new_v4(),
            pos,
        }
    }
}

#[derive(Clone)]
pub struct NoConnect {
    pub id: Uuid,
    pub pos: Pos2,
}

#[derive(Clone)]
pub struct PowerSymbol {
    pub id: Uuid,
    pub name: String,
    pub pos: Pos2,
    /// See [`NetLabel::anchor`] — a power symbol is a terminal too, and
    /// `place_generated_terminals` emits it from the same solved placement.
    pub anchor: Option<LabelAnchor>,
}

#[derive(Clone)]
pub struct TextItem {
    pub id: Uuid,
    pub text: String,
    pub pos: Pos2,
    /// Clockwise degrees.
    pub rotation_deg: f32,
    pub layout: Option<crate::models::TextLayout>,
}

impl TextItem {
    /// The box the painted text fills, in world units.
    pub fn world_rect(&self) -> Rect {
        text_world_rect(
            self.pos,
            &self.text,
            f64::from(self.rotation_deg),
            self.layout,
        )
    }
}

/// See [`TextItem::world_rect`]. Glyph widths are estimated on the wide side.
pub fn text_world_rect(
    pos: Pos2,
    text: &str,
    rotation_deg: f64,
    layout: Option<crate::models::TextLayout>,
) -> Rect {
    const CHAR_WIDTH_EM: f32 = 0.62;
    const LINE_HEIGHT_EM: f32 = 1.2;
    let placed = crate::layout::text_placement::PlacedText::sheet_text(rotation_deg, layout);
    let em = placed.height_mm as f32 * sch_world_per_mm();
    let (mut columns, mut lines) = (1, 0);
    for line in text.split('\n') {
        columns = columns.max(line.chars().count());
        lines += 1;
    }
    let (length, height) = (
        columns as f32 * em * CHAR_WIDTH_EM,
        lines as f32 * em * LINE_HEIGHT_EM,
    );
    let [dx, dy] = placed.center_shift(length.into(), height.into());
    let size = if placed.vertical {
        Vec2::new(height, length)
    } else {
        Vec2::new(length, height)
    };
    Rect::from_center_size(pos + Vec2::new(dx as f32, dy as f32), size)
}

/// P4 hierarchy: a parent-side sheet-symbol instance in the render/gesture
/// projection. `pos` is the sheet-space origin; `body_min`/`body_max` and each
/// pin's `offset` are in the instance's own coordinates relative to `pos`.
#[derive(Clone)]
pub struct SheetSymbolProj {
    pub id: Uuid,
    pub child_sheet_id: String,
    /// Child sheet display name (resolved at hydrate for the block title).
    pub child_name: String,
    pub pos: Pos2,
    pub body_min: Vec2,
    pub body_max: Vec2,
    pub pins: Vec<SheetPinProj>,
}

impl SheetSymbolProj {
    /// Absolute (sheet-space) connection point of one of this instance's pins.
    pub fn pin_pos(&self, pin: &SheetPinProj) -> Pos2 {
        self.pos + pin.offset
    }
}

#[derive(Clone)]
pub struct SheetPinProj {
    pub id: Uuid,
    pub name: String,
    pub direction: crate::models::PortDirection,
    pub side: crate::models::SheetPinSide,
    /// Connection-point offset from the owning instance's `pos`.
    pub offset: Vec2,
}

/// P4 hierarchy: a child-side hierarchical port in the render/gesture projection.
#[derive(Clone)]
pub struct HierPortProj {
    pub id: Uuid,
    pub name: String,
    pub direction: crate::models::PortDirection,
    pub pos: Pos2,
    pub orientation: crate::models::PinOrientation,
}

/// P5 buses: a real routed bus in the render/gesture projection. `name` is the
/// canonical [`BusName`](crate::core::BusName) string; `edges` are the
/// bus's orthogonal segments in document order (pure geometry — buses are not in
/// the wire node lifecycle).
#[derive(Clone)]
pub struct BusPathProj {
    pub id: Uuid,
    pub name: String,
    pub edges: Vec<BusEdgeProj>,
}

/// P5 buses: one orthogonal bus segment, carrying its stable core edge id so the
/// flush/hydrate round-trip preserves identity.
#[derive(Clone)]
pub struct BusEdgeProj {
    pub id: Uuid,
    pub start: Pos2,
    pub end: Pos2,
}

/// P5 buses: a ripper tapping one member of a [`BusPathProj`]. `bus_point` sits
/// on a bus edge; `wire_point` is the wire-attachable free end a wire binds to
/// via [`HierAnchorRef::BusEntry`].
#[derive(Clone)]
pub struct BusEntryProj {
    pub id: Uuid,
    pub bus: Uuid,
    pub member: String,
    pub bus_point: Pos2,
    pub wire_point: Pos2,
}

#[derive(Clone)]
pub struct CanvasSnapshot {
    pub symbols: Vec<Sym>,
    pub wire_segments: Vec<WireSegment>,
    pub net_labels: Vec<NetLabel>,
    pub junctions: Vec<Junction>,
    pub no_connects: Vec<NoConnect>,
    pub power_symbols: Vec<PowerSymbol>,
    pub text_items: Vec<TextItem>,
    pub bus_paths: Vec<BusPathProj>,
    pub bus_entries: Vec<BusEntryProj>,
    pub sheet_symbols: Vec<SheetSymbolProj>,
    pub hier_ports: Vec<HierPortProj>,
}

impl CanvasSnapshot {
    /// Persisted-content equality — also used to skip canonical publication.
    /// Metadata-only edits must differ just like geometric gestures (#940).
    pub fn content_eq(&self, other: &Self) -> bool {
        self.symbols.len() == other.symbols.len()
            && self.wire_segments.len() == other.wire_segments.len()
            && self.net_labels.len() == other.net_labels.len()
            && self.junctions.len() == other.junctions.len()
            && self.no_connects.len() == other.no_connects.len()
            && self.power_symbols.len() == other.power_symbols.len()
            && self.text_items.len() == other.text_items.len()
            && self.bus_paths.len() == other.bus_paths.len()
            && self.bus_entries.len() == other.bus_entries.len()
            && self.symbols == other.symbols
            && self
                .wire_segments
                .iter()
                .zip(&other.wire_segments)
                .all(|(a, b)| {
                    a.id == b.id
                        && a.start == b.start
                        && a.end == b.end
                        && a.net == b.net
                        && a.start_pin == b.start_pin
                        && a.end_pin == b.end_pin
                        && a.start_hier == b.start_hier
                        && a.end_hier == b.end_hier
                })
            && self.net_labels.iter().zip(&other.net_labels).all(|(a, b)| {
                a.id == b.id
                    && a.name == b.name
                    && a.pos == b.pos
                    && a.kind == b.kind
                    && a.kicad_global_scope == b.kicad_global_scope
                    && a.shape == b.shape
                    && a.rotation_deg == b.rotation_deg
                    && a.text_height_nm == b.text_height_nm
            })
            && self
                .junctions
                .iter()
                .zip(&other.junctions)
                .all(|(a, b)| a.id == b.id && a.pos == b.pos)
            && self
                .no_connects
                .iter()
                .zip(&other.no_connects)
                .all(|(a, b)| a.id == b.id && a.pos == b.pos)
            && self
                .power_symbols
                .iter()
                .zip(&other.power_symbols)
                .all(|(a, b)| a.id == b.id && a.name == b.name && a.pos == b.pos)
            && self
                .text_items
                .iter()
                .zip(&other.text_items)
                .all(|(a, b)| {
                    a.id == b.id
                        && a.text == b.text
                        && a.pos == b.pos
                        && a.rotation_deg == b.rotation_deg
                        && a.layout == b.layout
                })
            && self.sheet_symbols.len() == other.sheet_symbols.len()
            && self.hier_ports.len() == other.hier_ports.len()
            && self
                .sheet_symbols
                .iter()
                .zip(&other.sheet_symbols)
                .all(|(a, b)| {
                    a.id == b.id
                        && a.pos == b.pos
                        && a.child_sheet_id == b.child_sheet_id
                        && a.pins.len() == b.pins.len()
                        && a.pins
                            .iter()
                            .zip(&b.pins)
                            .all(|(p, q)| p.id == q.id && p.name == q.name && p.offset == q.offset)
                })
            && self
                .hier_ports
                .iter()
                .zip(&other.hier_ports)
                .all(|(a, b)| a.id == b.id && a.name == b.name && a.pos == b.pos)
            // P5 buses: compare per item, not just by length — a same-count
            // rename, reroute or ripper move must register as a real change so
            // it is never mistaken for a no-op gesture and dropped from undo.
            && self.bus_paths.iter().zip(&other.bus_paths).all(|(a, b)| {
                a.id == b.id
                    && a.name == b.name
                    && a.edges.len() == b.edges.len()
                    && a.edges
                        .iter()
                        .zip(&b.edges)
                        .all(|(p, q)| p.id == q.id && p.start == q.start && p.end == q.end)
            })
            && self
                .bus_entries
                .iter()
                .zip(&other.bus_entries)
                .all(|(a, b)| {
                    a.id == b.id
                        && a.bus == b.bus
                        && a.member == b.member
                        && a.bus_point == b.bus_point
                        && a.wire_point == b.wire_point
                })
    }
}

pub fn symbol_pin_world(sym: &Sym, pin_name: &str) -> Pos2 {
    // Unlike `symbol_pin_local_offset` itself, this keeps the historical
    // shared-fallback offset for callers that already know which pin they
    // mean (from data, not from proximity) and need *some* point to paint
    // or place a marker at even when that pin's geometry is unresolved —
    // e.g. `live_erc::marker_position`, which places an ERC violation
    // marker at a caller-supplied `pin_name` it never had to guess.
    //
    // Callers that instead DERIVE pin identity from proximity to this
    // point — hit-testing / wire-snap picking, where two different unknown
    // pins landing on the same fallback point makes the pick ambiguous
    // between two distinct identities, tokito#667 — must use
    // `try_symbol_pin_world` instead, which returns `None` rather than the
    // shared point so an unknown-geometry pin is simply not pickable.
    let local = symbol_pin_local_offset(sym, pin_name)
        .unwrap_or_else(|| Vec2::new(-pin_pitch_world(), 0.0));
    sym.pos + sym_offset_to_world(local, sym.rotation_deg, sym.mirror)
}

/// Like [`symbol_pin_world`], but `None` when `pin_name`'s geometry is
/// genuinely unknown instead of substituting the shared fallback point.
/// Required by every caller that derives pin IDENTITY from proximity to
/// this position (hit-testing, wire-snap picking) — see `symbol_pin_world`'s
/// doc comment and tokito#667: two different unknown-geometry pins sharing
/// one fallback point made a click there resolve to an arbitrary one of
/// them, including pin names that no longer exist on the symbol at all
/// (a stale `pin_layout` left over by a catalog re-enrichment that changed
/// `sym.pins` without it).
pub fn try_symbol_pin_world(sym: &Sym, pin_name: &str) -> Option<Pos2> {
    let local = symbol_pin_local_offset(sym, pin_name)?;
    Some(sym.pos + sym_offset_to_world(local, sym.rotation_deg, sym.mirror))
}

/// True when a NON-EMPTY `pin_layout` is internally broken: missing an
/// entry for one of the symbol's own pins (keyed by `pins`' first tuple
/// element), or two pins with *different NAMES* placed at the same offset.
/// Empty is not "corrupt" here — that's the ordinary unresolved case,
/// already handled by the placeholder fallback below.
///
/// `pins` is `(key, name)` pairs — the wiring KEY (pin number, falling back
/// to name) that `pin_layout` is itself keyed by, alongside the pin's real
/// KiCad NAME **when actually known** (`None` when we have no positive
/// signal either way — see below). These differ on purpose: real catalog
/// parts legitimately **stack** several distinct-keyed pins that share one
/// name at the exact same offset — e.g. `USB_C_Receptacle_USB2.0_16P`'s four
/// GND pins (A1/A12/B1/B12) or an STM32's several VSS pins, all internally
/// ganged to one electrical point in the physical part. That's correct
/// catalog data, not corruption — coincidence only signals broken data when
/// the coincident pins are supposed to be electrically DISTINCT, i.e. their
/// names differ too (tokito#319's diode repro: key/name "K" vs "A", still
/// caught below).
///
/// `None` (as opposed to `Some(the key itself)`) matters: a freshly PLACED
/// symbol this session has no `tokito_pin_name:{key}` override yet (that
/// field is only ever written by document load and — after this fix — by
/// placement; see `keyed_pin_names`), so its name is genuinely UNKNOWN, not
/// "equal to its own key". Treating unknown as "name == key" would make
/// every stacked-but-differently-keyed pin (A1 vs A12) compare as
/// different-named and reintroduce this function's whole false-positive —
/// caught live against a freshly placed USB-C in review. When a name is
/// unknown for either side of a coincident pair, this falls back to the
/// maximally-degenerate signal instead of guessing: flag only when EVERY pin
/// on the symbol shares that one point (a fresh 2-pin diode with both pins
/// unresolved-and-coincident still trips this; a fresh 16-pin USB-C, where
/// only a few pins legitimately coincide, does not).
///
/// This exists for data that was never caught by tokito#319's fix, which
/// only stops a FRESH synthesis from producing coincident pins. A document
/// saved by a pre-#319 build (or corrupted by any other bug in that era)
/// persists its bad, already-coincident offsets verbatim — `pin_layout` is
/// non-empty, so nothing downstream ever re-derives it, and a diode's K/A
/// stay glued to the same point forever (tokito#551). Treating that shape as
/// equivalent to "unresolved" lets every existing safe-fallback and
/// unresolved-warning code path handle it for free.
pub fn pin_layout_is_corrupt(
    pins: &[(String, Option<String>)],
    pin_layout: &[(String, f32, f32)],
) -> bool {
    if pin_layout.is_empty() || pins.is_empty() {
        return false;
    }
    if pins
        .iter()
        .any(|(key, _)| !pin_layout.iter().any(|(k, _, _)| k == key))
    {
        return true;
    }
    let name_of = |key: &str| -> Option<&str> {
        pins.iter()
            .find(|(k, _)| k == key)
            .and_then(|(_, name)| name.as_deref())
    };
    for i in 0..pin_layout.len() {
        for j in (i + 1)..pin_layout.len() {
            let (ka, xa, ya) = &pin_layout[i];
            let (kb, xb, yb) = &pin_layout[j];
            if ka == kb {
                continue; // same key twice isn't a distinct-pin coincidence
            }
            if (xa - xb).abs() >= 1.0 || (ya - yb).abs() >= 1.0 {
                continue;
            }
            match (name_of(ka), name_of(kb)) {
                (Some(na), Some(nb)) if na != nb => return true,
                // Names unavailable for one/both sides: fall back to
                // flagging only the maximally-degenerate case (every pin on
                // the symbol crushed onto ONE shared point) rather than
                // guessing at any two-pin coincidence — see the doc comment
                // above and the "Alternative fallback" note in tokito#551's
                // review.
                (Some(na), Some(nb)) if na == nb => {}
                _ if pin_layout.len() == pins.len() && all_coincident(pin_layout) => {
                    return true;
                }
                _ => {}
            }
        }
    }
    false
}

fn all_coincident(pin_layout: &[(String, f32, f32)]) -> bool {
    let Some((_, x0, y0)) = pin_layout.first() else {
        return false;
    };
    pin_layout
        .iter()
        .all(|(_, x, y)| (x - x0).abs() < 1.0 && (y - y0).abs() < 1.0)
}

/// (key, real KiCad display NAME **if known**) pairs for every pin on `sym`,
/// for `pin_layout_is_corrupt`'s name-aware coincidence check. Deliberately
/// does NOT use `Sym::pin_display_name` here — that method falls back to the
/// key itself for DISPLAY (correct: an unnamed pin's shown name is its own
/// key), but that same fallback would make this corruption check treat
/// "never told a name" as "name provably equals key", which is wrong for a
/// freshly placed symbol with no `tokito_pin_name:{key}` override yet
/// (tokito#551 review — a fresh USB-C's four differently-keyed GND pins
/// would then compare as four different names and false-positive). `None`
/// here means genuinely unknown; only a REAL stored override counts as
/// `Some`.
fn keyed_pin_names(sym: &Sym) -> Vec<(String, Option<String>)> {
    sym.pins
        .iter()
        .map(|key| {
            let name = sym.fields.get(&format!("tokito_pin_name:{key}")).cloned();
            (key.clone(), name)
        })
        .collect()
}

/// True when a symbol's pin geometry cannot be trusted as-is: `pin_layout`
/// is empty (never resolved) OR non-empty but corrupt
/// (`pin_layout_is_corrupt`, per-symbol name-aware). One predicate shared by
/// `effective_pin_layout` (what geometry to actually use) and the
/// "unresolved" warning/toast (`App::enrich_symbols_from_library`) — a
/// symbol flagged unresolved to the user is exactly the same set of symbols
/// that get the safe placeholder substituted, never a silent one without
/// the other (tokito#551 review).
pub fn pin_layout_needs_repair(sym: &Sym) -> bool {
    sym.pin_layout.is_empty() || pin_layout_is_corrupt(&keyed_pin_names(sym), &sym.pin_layout)
}

/// Single source of pin geometry for both painting and wire-snap: the
/// symbol's own `pin_layout` when it is present and internally sane,
/// otherwise the safe non-coincident synthetic spread
/// (`placeholder_pin_layout`). A rendered pin stub and a wire-snap target for
/// the same pin name must always agree — see tokito#551.
pub fn effective_pin_layout(sym: &Sym) -> Vec<(String, f32, f32)> {
    if !pin_layout_needs_repair(sym) {
        return sym.pin_layout.clone();
    }
    placeholder_pin_layout(&sym.pins)
}

/// A pin's local (unrotated, unmirrored) offset from the symbol origin, or
/// `None` when `pin_name` isn't in the symbol's effective layout — a stale
/// anchor left over after the symbol's pin set changed underneath it (a
/// library swap, a footprint edit) rather than an unresolved-geometry
/// symbol (`effective_pin_layout` already substitutes the safe placeholder
/// spread for those, so every one of *its own* pins always resolves here).
///
/// Deliberately returns `Option` instead of substituting a fallback offset:
/// a shared fallback for every unmatched name is exactly the tokito#667 bug
/// — two different missing pins collapsing onto the same point, anchoring
/// their wires inside the body and shorting their nets when connectivity
/// treats the coincident endpoints as one node. Callers that only need a
/// display point for an unresolved pin (painting, hit-testing) should use
/// `symbol_pin_world`, which keeps the historical single-point fallback;
/// callers making a connectivity decision (`sync_anchored_wire_endpoints`,
/// `layout_cleanup::satellite_axis`) must use this function directly so
/// they can tell "unknown" apart from "known".
pub fn symbol_pin_local_offset(sym: &Sym, pin_name: &str) -> Option<Vec2> {
    effective_pin_layout(sym)
        .into_iter()
        .find(|(n, _, _)| n == pin_name)
        .map(|(_, x, y)| Vec2::new(x, y))
}

/// Synthesize a pin layout for a symbol whose real geometry is unavailable.
///
/// Two pins must NEVER share an offset: coincident pins anchor wires inside
/// the body, stack their net labels on one point (shorting those nets), and
/// fire spurious ERC conflicts — tokito#319 (a diode's K and A both landed
/// left) and tokito#323 (a 16-pin USB-C receptacle replaced by a 2-pin part
/// piled seven labels on one coordinate). Conventional names keep their
/// expected side; the rest split first-half-left / second-half-right, and each
/// side staggers one grid per pin, centred on the body.
pub fn placeholder_pin_layout(pin_names: &[String]) -> Vec<(String, f32, f32)> {
    let n = pin_names.len();
    if n == 0 {
        return vec![];
    }
    let on_right = |index: usize, name: &str| -> bool {
        let lower = name.trim().to_ascii_lowercase();
        let named_right = matches!(
            lower.as_str(),
            "2" | "b" | "k" | "out" | "vout" | "sda" | "scl" | "tx" | "miso"
        ) || name.ends_with("_b");
        let named_left = matches!(lower.as_str(), "1" | "a" | "in" | "vin" | "rx" | "mosi")
            || name.ends_with("_a");
        named_right || (!named_left && index >= n.div_ceil(2))
    };

    let sides: Vec<bool> = pin_names
        .iter()
        .enumerate()
        .map(|(i, name)| on_right(i, name))
        .collect();
    let left_count = sides.iter().filter(|r| !**r).count();
    let right_count = n - left_count;

    let mut left_slot = 0usize;
    let mut right_slot = 0usize;
    let mut layout = Vec::with_capacity(n);
    for (name, right) in pin_names.iter().zip(sides.iter()) {
        let column_height = left_count.max(right_count);
        let (slot, count) = if *right {
            let s = right_slot;
            right_slot += 1;
            (s, right_count)
        } else {
            let s = left_slot;
            left_slot += 1;
            (s, left_count)
        };
        // Centre each side's column on the origin, in WHOLE grid steps.
        // Half-grid centring (odd pin counts) puts pins off the 40-unit grid,
        // where user-drawn wires cannot land on them.
        let y = (slot as f32 - (count.saturating_sub(1) / 2) as f32) * GRID_PX;
        // Push the column out far enough that every pin's exit stays
        // HORIZONTAL. `pin_exit_orientation` picks the dominant axis, so once a
        // column grows taller than the x offset (about 10 pins a side) the exit
        // flips vertical and the net stub — and its label — lands on the
        // neighbouring pin (tokito#331).
        // Integer centring leaves the lower half one slot taller, so the true
        // extent is ceil((n-1)/2), not floor.
        let last_slot = column_height.saturating_sub(1);
        let half_height = (last_slot - last_slot / 2) as f32 * GRID_PX;
        let x_magnitude = pin_pitch_world().max(half_height + GRID_PX);
        let x = if *right { x_magnitude } else { -x_magnitude };
        layout.push((name.clone(), x, y));
    }
    layout
}

/// `USB_C_Receptacle_USB2.0_16P` pin geometry as `(key, name, dx, dy)` —
/// the real catalog part's STACKED power pins, checked in for tokito#551/#553
/// and reused by tokito#579's generated-wiring fixtures.
///
/// Only GND (A1/A12/B1/B12) and VBUS (A4/A9/B4/B9) are actually ganged in the
/// real symbol. D+/D- are NOT ganged across the A/B halves — A6 and B6 (both
/// named "D+") sit at distinct offsets, likewise A7/B7 ("D-") — confirmed
/// live; an earlier draft of this table wrongly stacked them.
///
/// Offsets are illustrative world-unit placeholders (the sandbox has no
/// network access to the hosted MCP catalog to pull exact geometry), but the
/// key/name pairing and **which keys share an offset** matches the real
/// symbol, which is the only property every consumer of this table depends on.
pub const USB_C_RECEPTACLE_16P_ROWS: &[(&str, &str, f32, f32)] = &[
    ("A1", "GND", -80.0, 200.0),
    ("A12", "GND", -80.0, 200.0),
    ("B1", "GND", -80.0, 200.0),
    ("B12", "GND", -80.0, 200.0),
    ("A4", "VBUS", -80.0, 160.0),
    ("A9", "VBUS", -80.0, 160.0),
    ("B4", "VBUS", -80.0, 160.0),
    ("B9", "VBUS", -80.0, 160.0),
    ("A5", "CC1", 80.0, 40.0),
    ("B5", "CC2", 80.0, 0.0),
    ("A6", "D+", 80.0, -40.0),
    ("B6", "D+", 80.0, -80.0),
    ("A7", "D-", 80.0, -120.0),
    ("B7", "D-", 80.0, -160.0),
    ("A8", "SBU1", 80.0, -200.0),
    ("B8", "SBU2", 80.0, -240.0),
];

#[cfg(test)]
mod tests {
    use super::*;
    use egui::Pos2;

    #[test]
    fn snapshot_detects_every_symbol_metadata_edit_940() {
        let baseline = CanvasSnapshot {
            symbols: vec![Sym::new_placed(
                "R1".into(),
                Some("Device:R".into()),
                "1k".into(),
                Pos2::ZERO,
                vec!["1".into(), "2".into()],
                vec![("1".into(), 0.0, -20.0), ("2".into(), 0.0, 20.0)],
            )],
            wire_segments: vec![],
            net_labels: vec![],
            junctions: vec![],
            no_connects: vec![],
            power_symbols: vec![],
            text_items: vec![],
            bus_paths: vec![],
            bus_entries: vec![],
            sheet_symbols: vec![],
            hier_ports: vec![],
        };
        assert!(baseline.content_eq(&baseline.clone()));
        let edits: [fn(&mut Sym); 5] = [
            |s| s.footprint_ref = Some("Resistor_SMD:R_0603_1608Metric".into()),
            |s| s.part_id = Some(Uuid::new_v4()),
            |s| s.pins.push("3".into()),
            |s| s.pin_layout[0].1 = -40.0,
            |s| {
                s.pin_electrical
                    .insert("1".into(), crate::models::ElectricalPinType::Passive);
            },
        ];
        for edit in edits {
            let mut changed = baseline.clone();
            edit(&mut changed.symbols[0]);
            assert!(!baseline.content_eq(&changed));
        }
    }

    #[test]
    fn snapshot_detects_label_size_and_note_layout_edits() {
        let baseline = CanvasSnapshot {
            symbols: vec![],
            wire_segments: vec![],
            net_labels: vec![NetLabel {
                kicad_global_scope: false,
                text_height_nm: None,
                shape: None,
                id: Uuid::new_v4(),
                name: "SIG".into(),
                pos: Pos2::ZERO,
                kind: Default::default(),
                rotation_deg: 0.0,
                anchor: None,
            }],
            junctions: vec![],
            no_connects: vec![],
            power_symbols: vec![],
            text_items: vec![TextItem {
                id: Uuid::new_v4(),
                text: "note".into(),
                pos: Pos2::ZERO,
                rotation_deg: 0.0,
                layout: None,
            }],
            bus_paths: vec![],
            bus_entries: vec![],
            sheet_symbols: vec![],
            hier_ports: vec![],
        };
        assert!(baseline.content_eq(&baseline.clone()));
        let edits: [fn(&mut CanvasSnapshot); 4] = [
            |s| s.net_labels[0].kicad_global_scope = true,
            |s| s.net_labels[0].text_height_nm = Some(2_540_000),
            |s| s.text_items[0].rotation_deg = 90.0,
            |s| s.text_items[0].layout = Some(Default::default()),
        ];
        for edit in edits {
            let mut changed = baseline.clone();
            edit(&mut changed);
            assert!(!baseline.content_eq(&changed));
        }
    }

    // tokito#319: pins with no resolved layout must never share a fallback
    // offset — a diode's K and A both fell to the same left slot, anchoring
    // wires inside the body and firing a spurious ERC pin conflict.
    #[test]
    fn fallback_pin_offsets_are_never_coincident() {
        let mk = |pins: Vec<&str>| Sym {
            uid: Uuid::new_v4(),
            ref_des: "D1".into(),
            part_id: None,
            pos: Pos2::new(0.0, 0.0),
            rotation_deg: 0.0,
            mirror: MirrorMode::None,
            pins: pins.into_iter().map(String::from).collect(),
            footprint_ref: None,
            symbol_id: None,
            pin_layout: vec![],
            pin_electrical: HashMap::new(),
            value: String::new(),
            fields: BTreeMap::new(),
        };
        for pins in [
            vec!["K", "A"],
            vec!["1", "2", "3"],
            vec!["IN", "OUT", "GND", "EN", "FB"],
        ] {
            let sym = mk(pins.clone());
            let mut seen: Vec<Pos2> = Vec::new();
            for pin in &sym.pins {
                let p = sym.pos
                    + symbol_pin_local_offset(&sym, pin)
                        .unwrap_or_else(|| panic!("'{pin}' is one of sym.pins, must resolve"));
                assert!(
                    !seen.iter().any(|q| q.distance(p) < 1.0),
                    "pins {pins:?}: '{pin}' coincides with another fallback pin"
                );
                seen.push(p);
            }
        }
        // Anode/cathode keep their conventional sides.
        let diode = mk(vec!["K", "A"]);
        assert!(
            symbol_pin_local_offset(&diode, "A").unwrap().x < 0.0,
            "anode left"
        );
        assert!(
            symbol_pin_local_offset(&diode, "K").unwrap().x > 0.0,
            "cathode right"
        );
    }

    // tokito#551 review: `pin_layout_is_corrupt` must NOT false-positive on
    // real catalog parts that legitimately STACK several distinct-KEYED,
    // same-NAMED pins at one offset — verified live against two production
    // symbols. The USB-C table now lives at module scope
    // (`canvas::USB_C_RECEPTACLE_16P_ROWS`) because tokito#579's
    // generated-wiring fixtures need the identical geometry.
    use super::USB_C_RECEPTACLE_16P_ROWS;

    // STM32F103C8Tx (LQFP48): only VSS 23/35/47 are ganged in the real
    // symbol — pin 8 is VSSA (analog ground, a genuinely separate pin, not
    // part of the VSS gang), and VDD 24/36/48 sit at three DISTINCT offsets,
    // not stacked together. An earlier draft of this fixture wrongly
    // included pin 8 in the VSS gang and stacked all three VDD pins.
    const STM32F103C8TX_ROWS: &[(&str, &str, f32, f32)] = &[
        ("23", "VSS", 0.0, 200.0),
        ("35", "VSS", 0.0, 200.0),
        ("47", "VSS", 0.0, 200.0),
        ("8", "VSSA", 0.0, 240.0),
        ("24", "VDD", 0.0, -200.0),
        ("36", "VDD", 0.0, -160.0),
        ("48", "VDD", 0.0, -120.0),
        ("1", "PC13", -120.0, 120.0),
        ("2", "PC14", -120.0, 80.0),
        ("5", "PD1", -120.0, 40.0),
    ];

    fn named_pairs(rows: &[(&str, &str, f32, f32)]) -> Vec<(String, Option<String>)> {
        rows.iter()
            .map(|(k, n, _, _)| (k.to_string(), Some(n.to_string())))
            .collect()
    }

    fn geometry(rows: &[(&str, &str, f32, f32)]) -> Vec<(String, f32, f32)> {
        rows.iter()
            .map(|(k, _, x, y)| (k.to_string(), *x, *y))
            .collect()
    }

    #[test]
    fn pin_layout_is_corrupt_does_not_flag_real_stacked_pins() {
        assert!(
            !pin_layout_is_corrupt(
                &named_pairs(USB_C_RECEPTACLE_16P_ROWS),
                &geometry(USB_C_RECEPTACLE_16P_ROWS)
            ),
            "USB_C_Receptacle_USB2.0_16P's ganged same-name pins must not be flagged corrupt"
        );
        assert!(
            !pin_layout_is_corrupt(
                &named_pairs(STM32F103C8TX_ROWS),
                &geometry(STM32F103C8TX_ROWS)
            ),
            "STM32F103C8Tx's ganged VSS pins must not be flagged corrupt"
        );
    }

    // The negative case this predicate must still catch: two DIFFERENT-named
    // pins (never ganged in any real part) coincide — tokito#319's diode
    // shape, but as PERSISTED data rather than a fresh synthesis.
    #[test]
    fn pin_layout_is_corrupt_still_flags_different_named_pins_coincident() {
        let names = vec![
            ("K".to_string(), Some("K".to_string())),
            ("A".to_string(), Some("A".to_string())),
        ];
        let layout = vec![("K".to_string(), -40.0, 0.0), ("A".to_string(), -40.0, 0.0)];
        assert!(
            pin_layout_is_corrupt(&names, &layout),
            "two different-named pins coincident must still be flagged corrupt"
        );
    }

    fn mk_sym_with_pin_layout(pins: &[&str], pin_layout: Vec<(String, f32, f32)>) -> Sym {
        Sym {
            uid: Uuid::new_v4(),
            ref_des: "U1".into(),
            part_id: None,
            pos: Pos2::new(0.0, 0.0),
            rotation_deg: 0.0,
            mirror: MirrorMode::None,
            pins: pins.iter().map(|s| s.to_string()).collect(),
            footprint_ref: None,
            symbol_id: None,
            pin_layout,
            pin_electrical: HashMap::new(),
            value: String::new(),
            // Empty on purpose — no `tokito_pin_name:{key}` overrides at
            // all, simulating a FRESHLY PLACED symbol this session, before
            // any save/load round trip ever wrote them.
            fields: BTreeMap::new(),
        }
    }

    // tokito#551 review round 2: the false positive was fully intact on the
    // PRIMARY workflow — a symbol placed and wired THIS SESSION has no
    // `tokito_pin_name:{key}` fields yet (those were only ever written by
    // document load and inspector edit, not placement, until this review
    // round's fix). `pin_layout_needs_repair` must still get this right from
    // `pin_layout_is_corrupt`'s name-unknown fallback alone, with an
    // entirely empty `fields` map — independent of whether placement-time
    // seeding (`BaseSymbolLibrary::seed_pin_name_fields`) ran.
    #[test]
    fn needs_repair_is_false_for_a_freshly_placed_stacked_pin_symbol_with_no_name_fields() {
        let usb_c_pins: Vec<&str> = USB_C_RECEPTACLE_16P_ROWS.iter().map(|(k, ..)| *k).collect();
        let sym = mk_sym_with_pin_layout(&usb_c_pins, geometry(USB_C_RECEPTACLE_16P_ROWS));
        assert!(
            !pin_layout_needs_repair(&sym),
            "a freshly placed USB-C receptacle (no pin-name fields yet) must not be flagged \
             as needing repair just because a handful of its pins legitimately coincide"
        );

        let stm_pins: Vec<&str> = STM32F103C8TX_ROWS.iter().map(|(k, ..)| *k).collect();
        let sym = mk_sym_with_pin_layout(&stm_pins, geometry(STM32F103C8TX_ROWS));
        assert!(
            !pin_layout_needs_repair(&sym),
            "a freshly placed STM32F103C8Tx (no pin-name fields yet) must not be flagged \
             as needing repair just because its VSS pins legitimately coincide"
        );
    }

    #[test]
    fn needs_repair_is_true_for_a_freshly_placed_fully_coincident_two_pin_symbol() {
        // A 2-pin symbol whose ONLY two pins are both coincident, with no
        // name data either — genuinely indistinguishable from real
        // corruption (the tokito#319 diode shape), so the "all pins
        // coincident" fallback must still catch it.
        let sym = mk_sym_with_pin_layout(
            &["A", "K"],
            vec![("A".to_string(), -40.0, 0.0), ("K".to_string(), -40.0, 0.0)],
        );
        assert!(
            pin_layout_needs_repair(&sym),
            "a freshly placed 2-pin symbol whose only two pins are fully coincident, with no \
             name data, must still be flagged as needing repair"
        );
    }

    // tokito#551 review, guard isolation #2: `effective_pin_layout` (and
    // therefore `symbol_pin_world`/`symbol_pin_local_offset`) must itself
    // sanitize a corrupt in-memory `pin_layout`, independent of whether the
    // symbol ever passed through `sheets::document_symbol_to_sym`'s
    // load-time guard. Constructs the `Sym` directly (no document/hydrate
    // involved at all) so this is red iff THIS guard specifically is
    // deleted — the reviewer's mutation-testing note that a single
    // load-through-hydrate fixture leaves either guard individually
    // deletable without turning the suite red.
    #[test]
    fn effective_pin_layout_sanitizes_a_corrupt_in_memory_sym_551() {
        let sym = Sym {
            uid: Uuid::new_v4(),
            ref_des: "D1".into(),
            part_id: None,
            pos: Pos2::new(0.0, 0.0),
            rotation_deg: 0.0,
            mirror: MirrorMode::None,
            pins: vec!["A".into(), "K".into()],
            footprint_ref: None,
            symbol_id: None,
            // Both pins glued to the same offset — never went through
            // `document_symbol_to_sym` at all, so guard #1 (the load-time
            // clear) never ran on this Sym.
            pin_layout: vec![("A".into(), -40.0, 0.0), ("K".into(), -40.0, 0.0)],
            pin_electrical: HashMap::new(),
            value: String::new(),
            fields: BTreeMap::new(),
        };
        let anode = symbol_pin_world(&sym, "A");
        let cathode = symbol_pin_world(&sym, "K");
        assert!(
            anode.distance(cathode) > 1.0,
            "effective_pin_layout must sanitize a corrupt in-memory pin_layout on its own; \
             A={anode:?} K={cathode:?}"
        );
    }

    // Board #545 perf review, corrected in board #537's review pass: this
    // used to compare `display_pins_for_symbol`'s output against
    // `for_each_display_pin_name`'s — but `display_pins_for_symbol` is
    // implemented *by calling* `for_each_display_pin_name` (see its doc
    // comment above), so that comparison was tautological by construction —
    // it could never fail no matter how the shared precedence logic
    // changed, and verified nothing. The real guarantee that the two forms
    // can't drift is structural (one delegates to the other), not
    // test-pinned; what actually needs pinning — and what this test checks
    // now — is `for_each_display_pin_name`'s own precedence contract
    // (pin_layout name, then pins, then a synthesized fallback) against
    // concrete expected pin names, across all three branches.
    #[test]
    fn for_each_display_pin_name_follows_precedence_pin_layout_then_pins_then_fallback() {
        let mk = |pins: Vec<&str>, pin_layout: Vec<(&str, f32, f32)>| Sym {
            uid: Uuid::new_v4(),
            ref_des: "U1".into(),
            part_id: None,
            pos: Pos2::new(0.0, 0.0),
            rotation_deg: 0.0,
            mirror: MirrorMode::None,
            pins: pins.into_iter().map(String::from).collect(),
            footprint_ref: None,
            symbol_id: None,
            pin_layout: pin_layout
                .into_iter()
                .map(|(n, x, y)| (n.to_string(), x, y))
                .collect(),
            pin_electrical: HashMap::new(),
            value: String::new(),
            fields: BTreeMap::new(),
        };
        let cases: [(Sym, &[&str]); 3] = [
            // pin_layout takes precedence over pins when both are present.
            (
                mk(
                    vec!["ignored1", "ignored2"],
                    vec![("1", 0.0, 0.0), ("2", 10.0, 0.0), ("3", 20.0, 0.0)],
                ),
                &["1", "2", "3"],
            ),
            // pins used when pin_layout is empty.
            (mk(vec!["IN", "OUT", "GND"], vec![]), &["IN", "OUT", "GND"]),
            // Neither present: synthesized "1"/"2" fallback.
            (mk(vec![], vec![]), &["1", "2"]),
        ];
        for (sym, expected) in &cases {
            let mut visited: Vec<String> = Vec::new();
            for_each_display_pin_name(sym, |name| visited.push(name.to_string()));
            assert_eq!(
                visited, *expected,
                "for_each_display_pin_name's precedence diverged for {:?}",
                sym.pins
            );
            // Both public forms must agree — trivially true given the
            // delegation, but pins the public API contract, not just the
            // internal helper.
            assert_eq!(display_pins_for_symbol(sym, &[]), visited);
        }
    }

    // tokito#504 M2 review: preview_junction_points must never draw a dot for
    // a "near miss" — nothing in core would ever back it (a phantom dot that
    // renders forever, since it's not really a T-join and no commit ever
    // materializes a real Junction there).
    #[test]
    fn preview_junction_points_ignores_near_miss_not_exact_coincidence() {
        let trunk = WireSegment::new(Pos2::new(0.0, 0.0), Pos2::new(200.0, 0.0), "TRUNK");
        // 2 world units off the trunk's line (y=2, not y=0) — a near miss,
        // not an exact interior coincidence.
        let near_miss = WireSegment::new(Pos2::new(100.0, 2.0), Pos2::new(100.0, 80.0), "BRANCH");
        let segments = vec![trunk, near_miss];
        let points = preview_junction_points(&segments, 0);
        assert!(
            points.is_empty(),
            "an endpoint merely near another wire (not exactly on it) must \
             never preview a junction dot: {points:?}"
        );

        // Sanity: the SAME branch moved to lie exactly on the trunk (y=0)
        // does preview a dot — proves the exact-coincidence path still works.
        let exact = WireSegment::new(Pos2::new(100.0, 0.0), Pos2::new(100.0, 80.0), "BRANCH");
        let segments = vec![segments[0].clone(), exact];
        let points = preview_junction_points(&segments, 0);
        assert_eq!(points, vec![Pos2::new(100.0, 0.0)]);
    }

    // tokito#504 M2 review: preview_junction_points must only consider the
    // ACTIVE gesture's own segments as candidate dot POSITIONS (the
    // `gesture_start..` slice) — never re-scan the whole committed document
    // every frame. A T-join entirely within committed (pre-gesture)
    // segments must not preview a dot (its real dot, if any, already came
    // from `editor.junctions` via core); the identical geometry as the
    // gesture's OWN segments must.
    #[test]
    fn preview_junction_points_only_covers_gesture_range() {
        let trunk = WireSegment::new(Pos2::new(0.0, 0.0), Pos2::new(200.0, 0.0), "TRUNK");
        let branch = WireSegment::new(Pos2::new(100.0, 0.0), Pos2::new(100.0, 80.0), "BRANCH");
        let segments = vec![trunk, branch];

        // gesture_start == segments.len(): no active gesture, nothing to
        // preview even though a real T-join exists in the committed geometry.
        assert!(preview_junction_points(&segments, segments.len()).is_empty());

        // gesture_start == 0: both segments are "in progress" — the branch's
        // endpoint on the trunk previews.
        assert_eq!(
            preview_junction_points(&segments, 0),
            vec![Pos2::new(100.0, 0.0)]
        );
    }

    #[test]
    fn sync_anchored_wire_endpoints_follows_symbol_move() {
        let mut sym = Sym {
            uid: Uuid::new_v4(),
            ref_des: "R1".into(),
            part_id: None,
            pos: Pos2::new(0.0, 0.0),
            rotation_deg: 0.0,
            mirror: MirrorMode::None,
            pins: vec!["1".into(), "2".into()],
            footprint_ref: None,
            symbol_id: Some("Device:R".into()),
            pin_layout: vec![
                ("1".into(), -pin_pitch_world(), 0.0),
                ("2".into(), pin_pitch_world(), 0.0),
            ],
            pin_electrical: HashMap::new(),
            value: "R".into(),
            fields: BTreeMap::new(),
        };
        let pin2 = symbol_pin_world(&sym, "2");
        let mut segments = vec![WireSegment {
            id: Uuid::new_v4(),
            start: Pos2::new(-pin_pitch_world(), 0.0),
            end: pin2,
            net_id: Uuid::new_v4(),
            net: "NET1".into(),
            start_pin: None,
            end_pin: Some(PinEndpoint::of(&sym, "2")),
            start_hier: None,
            end_hier: None,
        }];
        sym.pos = Pos2::new(200.0, 100.0);
        sync_anchored_wire_endpoints(&mut segments, &[sym.clone()]);
        let expected = symbol_pin_world(&sym, "2");
        assert!(
            segments[0].end.distance(expected) < 0.01,
            "end should follow pin after move"
        );
    }

    /// tokito#706: a diagonal here is the rubber band, not a fault.
    ///
    /// Dragging one end of a horizontal wire downward necessarily makes it
    /// diagonal — every caller of `sync_anchored_wire_endpoints` is a gesture
    /// in flight, and the canonical orthogonal route is computed once at
    /// commit by the core. The count is returned so a caller *could* treat it
    /// as a fault; none does, and the log line is DEBUG rather than ERROR.
    ///
    /// This exists so the next person to reach for `tracing::error!` here
    /// reads why it is not. The message that *does* mean corruption is
    /// `report_anchored_geometry_drift`'s "projected wire segment is
    /// non-orthogonal", which runs on a projection refresh where copper must
    /// never be diagonal. Same words, opposite meaning — and at ERROR the
    /// harmless one buried the real one (fifteen from two drags in a clean
    /// v0.0.14 session).
    #[test]
    fn a_mid_gesture_diagonal_is_counted_but_is_not_a_fault_706() {
        let mut sym = Sym {
            uid: Uuid::new_v4(),
            ref_des: "R1".into(),
            part_id: None,
            pos: Pos2::new(0.0, 0.0),
            rotation_deg: 0.0,
            mirror: MirrorMode::None,
            pins: vec!["1".into(), "2".into()],
            footprint_ref: None,
            symbol_id: Some("Device:R".into()),
            pin_layout: vec![
                ("1".into(), -pin_pitch_world(), 0.0),
                ("2".into(), pin_pitch_world(), 0.0),
            ],
            pin_electrical: HashMap::new(),
            value: "R".into(),
            fields: BTreeMap::new(),
        };
        // One end anchored to R1 pin 2, the other pinned in free space.
        let free_end = Pos2::new(-400.0, 0.0);
        let mut segments = vec![WireSegment {
            id: Uuid::new_v4(),
            start: free_end,
            end: symbol_pin_world(&sym, "2"),
            net_id: Uuid::new_v4(),
            net: "NET1".into(),
            start_pin: None,
            end_pin: Some(PinEndpoint::of(&sym, "2")),
            start_hier: None,
            end_hier: None,
        }];
        assert!(
            segment_is_orthogonal(&segments[0]),
            "fixture must start orthogonal or it proves nothing"
        );

        // Drag the symbol DOWN: the anchored end follows, the free end does
        // not, and the segment is now diagonal by construction.
        sym.pos = Pos2::new(0.0, 240.0);
        let non_orthogonal = sync_anchored_wire_endpoints(&mut segments, &[sym.clone()]);

        assert_eq!(
            non_orthogonal, 1,
            "the diagonal must still be COUNTED — downgrading the log must not \
             also drop the signal a caller could act on"
        );
        assert!(
            !segment_is_orthogonal(&segments[0]),
            "and the geometry really is diagonal mid-gesture"
        );
        assert!(
            segments[0].end.distance(symbol_pin_world(&sym, "2")) < 0.01,
            "the anchored end still tracks its pin — that is the whole point \
             of the rubber band"
        );
        assert_eq!(
            segments[0].start, free_end,
            "and the unanchored end stays put"
        );
    }

    // tokito#669: the defect in miniature. A wire end anchored to a pin has
    // always followed that pin; the label naming the same pin had no anchor at
    // all, so it stayed behind — "labels stranded in empty space while the
    // copper moved". Both must move now, and by exactly the same amount, or
    // the label is no longer on the copper it names.
    #[test]
    fn sync_anchored_annotations_follows_symbol_move() {
        let mut sym = Sym {
            uid: Uuid::new_v4(),
            ref_des: "U1".into(),
            part_id: None,
            pos: Pos2::new(0.0, 0.0),
            rotation_deg: 0.0,
            mirror: MirrorMode::None,
            pins: vec!["1".into(), "2".into()],
            footprint_ref: None,
            symbol_id: Some("Device:R".into()),
            pin_layout: vec![
                ("1".into(), -pin_pitch_world(), 0.0),
                ("2".into(), pin_pitch_world(), 0.0),
            ],
            pin_electrical: HashMap::new(),
            value: "R".into(),
            fields: BTreeMap::new(),
        };
        let pin1 = symbol_pin_world(&sym, "1");
        let pin2 = symbol_pin_world(&sym, "2");
        // The offsets a placement solver would have produced: the label sits
        // out past its pin, on the pin's own axis, so its lead line is a
        // straight orthogonal run (what `place_generated_terminals` draws).
        let label_offset = Vec2::new(60.0, 0.0);
        let power_offset = Vec2::new(-60.0, 0.0);

        let mut labels = vec![
            NetLabel {
                kicad_global_scope: false,
                text_height_nm: None,
                shape: None,
                id: Uuid::new_v4(),
                name: "VBUS".into(),
                pos: pin2 + label_offset,
                kind: crate::models::NetLabelKind::Global,
                rotation_deg: 0.0,
                anchor: Some(LabelAnchor {
                    pin: PinEndpoint::of(&sym, "2"),
                    offset: label_offset,
                }),
            },
            // Hand-placed: no anchor, so nothing may move it. This is the
            // "an absent anchor behaves exactly as today" half.
            NetLabel {
                kicad_global_scope: false,
                text_height_nm: None,
                shape: None,
                id: Uuid::new_v4(),
                name: "MANUAL".into(),
                pos: Pos2::new(500.0, 500.0),
                kind: crate::models::NetLabelKind::Local,
                rotation_deg: 0.0,
                anchor: None,
            },
        ];
        let mut powers = vec![PowerSymbol {
            id: Uuid::new_v4(),
            name: "GND".into(),
            pos: pin1 + power_offset,
            anchor: Some(LabelAnchor {
                pin: PinEndpoint::of(&sym, "1"),
                offset: power_offset,
            }),
        }];

        // The lead lines the annotations terminate: each one's free end sits
        // exactly on its annotation, which is how core binds the two.
        let mut segments = vec![
            {
                let mut seg = WireSegment::new(pin2, pin2 + label_offset, "VBUS");
                seg.start_pin = Some(PinEndpoint::of(&sym, "2"));
                seg
            },
            {
                let mut seg = WireSegment::new(pin1, pin1 + power_offset, "GND");
                seg.start_pin = Some(PinEndpoint::of(&sym, "1"));
                seg
            },
        ];

        let delta = Vec2::new(200.0, 100.0);
        sym.pos += delta;
        // Mirrors production ordering: pin ends first, then the annotations.
        sync_anchored_wire_endpoints(&mut segments, &[sym.clone()]);
        let moved =
            sync_anchored_annotations(&mut labels, &mut powers, &mut segments, &[sym.clone()]);

        assert_eq!(moved, 2, "both anchored annotations should have moved");
        assert_eq!(
            labels[0].pos,
            symbol_pin_world(&sym, "2") + label_offset,
            "the anchored label must still sit at its solved offset from the pin it names"
        );
        assert_eq!(
            labels[0].pos,
            pin2 + label_offset + delta,
            "the label must have moved by exactly the symbol's delta"
        );
        assert_eq!(
            powers[0].pos,
            symbol_pin_world(&sym, "1") + power_offset,
            "the anchored power symbol must follow its pin too"
        );
        assert_eq!(
            labels[1].pos,
            Pos2::new(500.0, 500.0),
            "an unanchored label must never be moved by this pass"
        );
        // The whole point of moving the copper with the annotation: core binds
        // a label to a net by exact position coincidence, so a label that
        // stops sitting on its lead line stops naming the net.
        assert_eq!(
            segments[0].end, labels[0].pos,
            "the lead line's free end must have travelled with its label"
        );
        assert_eq!(
            segments[1].end, powers[0].pos,
            "the lead line's free end must have travelled with its power symbol"
        );
        assert!(
            segments.iter().all(segment_is_orthogonal),
            "re-anchoring must never leave a lead line diagonal"
        );
    }

    // The guard that keeps this from ever handing `commit_v2` a diagonal: when
    // following the pin would bend the lead line off-axis, the annotation and
    // its copper are both left exactly where they were. A stranded label is a
    // legibility problem; a refused projection is a data-loss one.
    #[test]
    fn sync_anchored_annotations_refuses_a_move_that_would_bend_the_lead_line() {
        let mut sym = Sym {
            uid: Uuid::new_v4(),
            ref_des: "U1".into(),
            part_id: None,
            pos: Pos2::new(0.0, 0.0),
            rotation_deg: 0.0,
            mirror: MirrorMode::None,
            pins: vec!["1".into(), "2".into()],
            footprint_ref: None,
            symbol_id: Some("Device:R".into()),
            pin_layout: vec![
                ("1".into(), -pin_pitch_world(), 0.0),
                ("2".into(), pin_pitch_world(), 0.0),
            ],
            pin_electrical: HashMap::new(),
            value: "R".into(),
            fields: BTreeMap::new(),
        };
        let pin2 = symbol_pin_world(&sym, "2");
        let label_offset = Vec2::new(80.0, 0.0);
        let label_pos = pin2 + label_offset;
        let mut labels = vec![NetLabel {
            kicad_global_scope: false,
            text_height_nm: None,
            shape: None,
            id: Uuid::new_v4(),
            name: "VBUS".into(),
            pos: label_pos,
            kind: crate::models::NetLabelKind::Global,
            rotation_deg: 0.0,
            anchor: Some(LabelAnchor {
                pin: PinEndpoint::of(&sym, "2"),
                offset: label_offset,
            }),
        }];
        let mut powers: Vec<PowerSymbol> = Vec::new();
        // A second, unrelated wire also lands on the label's point. Moving the
        // label drags this one too, and it cannot stay orthogonal.
        let mut segments = vec![
            {
                let mut seg = WireSegment::new(pin2, label_pos, "VBUS");
                seg.start_pin = Some(PinEndpoint::of(&sym, "2"));
                seg
            },
            WireSegment::new(
                Pos2::new(label_pos.x, label_pos.y + 200.0),
                label_pos,
                "VBUS",
            ),
        ];

        // Move the symbol on BOTH axes so no single translation can keep the
        // vertical branch vertical.
        sym.pos += Vec2::new(40.0, 40.0);
        sync_anchored_wire_endpoints(&mut segments, &[sym.clone()]);
        let moved =
            sync_anchored_annotations(&mut labels, &mut powers, &mut segments, &[sym.clone()]);

        assert_eq!(moved, 0, "the move must have been refused");
        assert_eq!(
            labels[0].pos, label_pos,
            "a refused re-anchor must leave the label exactly where it was"
        );
        assert_eq!(
            segments[1].end, label_pos,
            "a refused re-anchor must put the copper back too"
        );
    }

    // Mirrors `sync_anchored_wire_endpoints_leaves_unknown_pin_untouched`: a
    // stale anchor (the pin was dropped by a library swap) must leave the
    // annotation exactly where it is. Fabricating a position would collapse
    // every unresolved annotation onto the symbol origin.
    #[test]
    fn sync_anchored_annotations_leaves_unknown_pin_untouched() {
        let sym = Sym {
            uid: Uuid::new_v4(),
            ref_des: "U1".into(),
            part_id: None,
            pos: Pos2::new(120.0, 40.0),
            rotation_deg: 0.0,
            mirror: MirrorMode::None,
            pins: vec!["1".into(), "2".into()],
            footprint_ref: None,
            symbol_id: Some("Device:R".into()),
            pin_layout: vec![
                ("1".into(), -pin_pitch_world(), 0.0),
                ("2".into(), pin_pitch_world(), 0.0),
            ],
            pin_electrical: HashMap::new(),
            value: "R".into(),
            fields: BTreeMap::new(),
        };
        let mut labels = vec![NetLabel {
            kicad_global_scope: false,
            text_height_nm: None,
            shape: None,
            id: Uuid::new_v4(),
            name: "VBUS".into(),
            pos: Pos2::new(400.0, 400.0),
            kind: crate::models::NetLabelKind::Global,
            rotation_deg: 0.0,
            anchor: Some(LabelAnchor {
                pin: PinEndpoint {
                    sym_uid: sym.uid,
                    ref_des: "U1".into(),
                    pin_name: "GHOST".into(),
                },
                offset: Vec2::new(10.0, 10.0),
            }),
        }];
        let mut powers: Vec<PowerSymbol> = Vec::new();
        let mut segments: Vec<WireSegment> = Vec::new();

        assert_eq!(
            sync_anchored_annotations(&mut labels, &mut powers, &mut segments, &[sym]),
            0
        );
        assert_eq!(labels[0].pos, Pos2::new(400.0, 400.0));
    }

    // `label_anchor_for` is how both the placement pass and document hydrate
    // record an anchor; an anchor it cannot resolve must be `None` rather than
    // an anchor carrying a fabricated offset, which the sync pass would then
    // act on.
    #[test]
    fn label_anchor_for_refuses_an_unresolvable_pin() {
        let sym = Sym {
            uid: Uuid::new_v4(),
            ref_des: "U1".into(),
            part_id: None,
            pos: Pos2::new(0.0, 0.0),
            rotation_deg: 0.0,
            mirror: MirrorMode::None,
            pins: vec!["1".into(), "2".into()],
            footprint_ref: None,
            symbol_id: Some("Device:R".into()),
            pin_layout: vec![
                ("1".into(), -pin_pitch_world(), 0.0),
                ("2".into(), pin_pitch_world(), 0.0),
            ],
            pin_electrical: HashMap::new(),
            value: "R".into(),
            fields: BTreeMap::new(),
        };
        let pos = Pos2::new(400.0, 400.0);

        let resolved =
            label_anchor_for(std::slice::from_ref(&sym), &PinEndpoint::of(&sym, "2"), pos)
                .expect("a real pin resolves");
        assert_eq!(resolved.offset, pos - symbol_pin_world(&sym, "2"));

        let ghost = PinEndpoint {
            sym_uid: Uuid::new_v4(),
            ref_des: "NOPE".into(),
            pin_name: "1".into(),
        };
        assert!(label_anchor_for(&[sym], &ghost, pos).is_none());
    }

    #[test]
    fn mirror_then_rotate_matches_document_transform() {
        // Pin at (+x, +y); mirror Y negates x, then rotate 90° CW maps (x,y)→(−y,x).
        let v = Vec2::new(80.0, 40.0);
        let out = sym_offset_to_world(v, 90.0, MirrorMode::Y);
        assert_eq!(out, Vec2::new(-40.0, -80.0));
        let out_x = sym_offset_to_world(v, 0.0, MirrorMode::X);
        assert_eq!(out_x, Vec2::new(80.0, -40.0));
    }

    #[test]
    fn rotation_keeps_grid_exact_offsets() {
        let v = Vec2::new(120.0, -40.0);
        for rot in [0.0, 90.0, 180.0, 270.0] {
            let out = rotate_offset_90(v, rot);
            assert_eq!(out.x.fract(), 0.0);
            assert_eq!(out.y.fract(), 0.0);
        }
    }

    // tokito#667: two DIFFERENT pin names absent from a symbol's
    // `pin_layout` must never resolve to the same world point.
    // `symbol_pin_local_offset`'s old fallback (`Vec2::new(-pin_pitch_world(),
    // 0.0)`) returned the identical offset for EVERY unmatched name, so a
    // stale anchor referencing two different removed pins would collapse
    // onto one coordinate — a silent short at import/sync time.
    #[test]
    fn unknown_pin_names_never_share_an_offset() {
        let sym = Sym {
            uid: Uuid::new_v4(),
            ref_des: "U1".into(),
            part_id: None,
            pos: Pos2::new(0.0, 0.0),
            rotation_deg: 0.0,
            mirror: MirrorMode::None,
            // `pin_layout_needs_repair` requires a non-empty, non-corrupt
            // layout that simply doesn't mention "GHOST1"/"GHOST2" — the
            // stale-anchor case (a pin removed from the symbol, e.g. a
            // library swap), not the "never resolved" placeholder case.
            pins: vec!["1".into(), "2".into()],
            footprint_ref: None,
            symbol_id: Some("Device:R".into()),
            pin_layout: vec![
                ("1".into(), -pin_pitch_world(), 0.0),
                ("2".into(), pin_pitch_world(), 0.0),
            ],
            pin_electrical: HashMap::new(),
            value: "R".into(),
            fields: BTreeMap::new(),
        };
        let ghost1 = symbol_pin_local_offset(&sym, "GHOST1");
        let ghost2 = symbol_pin_local_offset(&sym, "GHOST2");
        assert_eq!(ghost1, None, "an unknown pin has no known geometry");
        assert_eq!(ghost2, None, "an unknown pin has no known geometry");
    }

    // tokito#667: `sync_anchored_wire_endpoints` must leave an endpoint
    // exactly where it is when its anchored pin's geometry is unknown
    // (e.g. the symbol lost that pin in a library swap) rather than
    // teleporting it onto the old shared fallback coordinate.
    #[test]
    fn sync_anchored_wire_endpoints_leaves_unknown_pin_untouched() {
        let sym = Sym {
            uid: Uuid::new_v4(),
            ref_des: "U1".into(),
            part_id: None,
            pos: Pos2::new(0.0, 0.0),
            rotation_deg: 0.0,
            mirror: MirrorMode::None,
            pins: vec!["1".into(), "2".into()],
            footprint_ref: None,
            symbol_id: Some("Device:R".into()),
            pin_layout: vec![
                ("1".into(), -pin_pitch_world(), 0.0),
                ("2".into(), pin_pitch_world(), 0.0),
            ],
            pin_electrical: HashMap::new(),
            value: "R".into(),
            fields: BTreeMap::new(),
        };
        let stale_end = Pos2::new(500.0, 500.0);
        let mut segments = vec![WireSegment {
            id: Uuid::new_v4(),
            start: Pos2::new(0.0, 0.0),
            end: stale_end,
            net_id: Uuid::new_v4(),
            net: "NET1".into(),
            start_pin: None,
            end_pin: Some(PinEndpoint::of(&sym, "GHOST")),
            start_hier: None,
            end_hier: None,
        }];
        sync_anchored_wire_endpoints(&mut segments, &[sym]);
        assert_eq!(
            segments[0].end, stale_end,
            "endpoint anchored to an unknown pin must not move"
        );
    }

    // tokito#667: `segment_is_orthogonal` has production teeth now — after
    // `sync_anchored_wire_endpoints` moves a pin-anchored endpoint, a
    // segment that ends up non-orthogonal must be detected and reported via
    // the function's returned count (backing a `tracing::error!` at the
    // call site).
    #[test]
    fn sync_anchored_wire_endpoints_detects_non_orthogonal_result() {
        let sym = Sym {
            uid: Uuid::new_v4(),
            ref_des: "R1".into(),
            part_id: None,
            pos: Pos2::new(0.0, 0.0),
            rotation_deg: 0.0,
            mirror: MirrorMode::None,
            pins: vec!["1".into(), "2".into()],
            footprint_ref: None,
            symbol_id: Some("Device:R".into()),
            pin_layout: vec![
                ("1".into(), -pin_pitch_world(), 0.0),
                ("2".into(), pin_pitch_world(), 0.0),
            ],
            pin_electrical: HashMap::new(),
            value: "R".into(),
            fields: BTreeMap::new(),
        };
        let pin2 = symbol_pin_world(&sym, "2");
        // A wire that free-ends at a point diagonal from the pin — once the
        // anchored endpoint snaps to the pin, this segment is non-orthogonal.
        let mut segments = vec![WireSegment {
            id: Uuid::new_v4(),
            start: Pos2::new(pin2.x + 30.0, pin2.y + 30.0),
            end: pin2,
            net_id: Uuid::new_v4(),
            net: "NET1".into(),
            start_pin: None,
            end_pin: Some(PinEndpoint::of(&sym, "2")),
            start_hier: None,
            end_hier: None,
        }];
        assert!(
            !segment_is_orthogonal(&segments[0]),
            "fixture setup: segment must already be diagonal"
        );
        let non_orthogonal = sync_anchored_wire_endpoints(&mut segments, &[sym]);
        assert_eq!(
            non_orthogonal, 1,
            "sync must report the segment it left non-orthogonal"
        );
    }

    #[test]
    fn pin_metadata_rejects_empty_and_duplicate_numbers() {
        let mut sym = Sym::new_placed(
            "U1".into(),
            Some("MCU:Example".into()),
            "Example".into(),
            Pos2::ZERO,
            vec!["1".into(), "2".into()],
            vec![("1".into(), -40.0, 0.0), ("2".into(), 40.0, 0.0)],
        );

        assert!(sym.set_pin_metadata("1", "", "VIN").is_err());
        assert!(sym.set_pin_metadata("1", "2", "VIN").is_err());
        assert!(sym.set_pin_metadata("1", "A1", "VIN").is_ok());
        assert_eq!(sym.pin_number("1"), "A1");
        assert_eq!(sym.pin_display_name("1"), "VIN");
    }
}

#[cfg(test)]
mod placeholder_tests {
    use super::*;

    // tokito#323: a placeholder built from the pins a design actually wires
    // must give every pin its own reachable position. Coincident pins are what
    // piled 7 net labels + 4 GND symbols onto one coordinate, shorting
    // VBUS/CC1/CC2/SHIELD to GND.
    #[test]
    fn placeholder_pins_are_distinct_for_a_usb_c_receptacle() {
        let names: Vec<String> = [
            "VBUS", "GND", "CC1", "CC2", "DP", "DM", "SBU1", "SBU2", "SHIELD", "A4", "A9", "B4",
            "B5", "A6", "A7", "B6",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();

        let layout = placeholder_pin_layout(&names);
        assert_eq!(layout.len(), names.len(), "every pin is laid out");

        let mut seen: Vec<(f32, f32)> = Vec::new();
        for (name, x, y) in &layout {
            assert!(
                !seen
                    .iter()
                    .any(|(sx, sy)| (sx - x).abs() < 1.0 && (sy - y).abs() < 1.0),
                "pin '{name}' coincides with another pin"
            );
            seen.push((*x, *y));
        }
        // Split across both sides rather than stacked on one.
        assert!(
            layout.iter().any(|(_, x, _)| *x < 0.0) && layout.iter().any(|(_, x, _)| *x > 0.0),
            "pins use both sides of the body"
        );
    }

    // tokito#331: a tall placeholder must keep every pin's exit horizontal.
    // `pin_exit_orientation` picks the dominant axis, so once a column is
    // taller than the x offset the exit flips vertical and the net stub — with
    // its label — lands on the neighbouring pin.
    #[test]
    fn tall_placeholders_keep_pin_exits_horizontal() {
        for n in [20usize, 24, 32, 48, 64] {
            let names: Vec<String> = (0..n).map(|i| format!("P{i}")).collect();
            let layout = placeholder_pin_layout(&names);
            for (name, x, y) in &layout {
                assert!(
                    x.abs() > y.abs(),
                    "n={n}: pin {name} at ({x},{y}) would exit vertically"
                );
            }
        }
    }

    #[test]
    fn placeholder_handles_one_pin_and_empty() {
        assert!(placeholder_pin_layout(&[]).is_empty());
        let one = placeholder_pin_layout(&["A".to_string()]);
        assert_eq!(one.len(), 1);
    }
}
