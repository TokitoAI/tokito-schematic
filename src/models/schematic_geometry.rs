//! Symbol-body / pin-position geometry shared by the save-path document
//! validator (`services::schematic_validate::validate_document_geometry`)
//! and the eval harness's drawing-legibility checks
//! (`eval::legibility::symbol_body_rect` used to define these locally).
//!
//! This is the hoist `eval/legibility.rs`'s module doc comment calls out as
//! "the honest follow-up" to board #620's `net_role` hoist: two independent
//! call sites (this crate's own save-path validation, and the
//! `eval_runner`-only harness that cannot depend on `native`) needed the same
//! "where does this symbol's body sit, where does this pin sit" math, so it
//! lives here once and both call it. See `eval/legibility.rs`'s module doc
//! for the `layout` crate source lines these mirror — `SYMBOL_HIT_PAD` and
//! `MIN_BODY_HALF_EXTENT` stay pinned to `layout/src/canvas.rs` /
//! `layout/src/layout_cleanup.rs` by
//! `eval::legibility::tests::geometry_constants_match_their_native_sources`,
//! not here, since only the `eval` crate can see that crate's source to check
//! drift against it.

use super::{DocumentPoint, DocumentSymbol, MirrorMode};

/// Padding added around a symbol's measured pin extents when computing a
/// body rect. Mirrors `layout/src/canvas.rs:56` (`SYMBOL_HIT_PAD`).
pub const SYMBOL_HIT_PAD: f64 = 6.0;

/// Floor on a body half-extent, so a symbol with all pins on one axis still
/// has a rect with area. Mirrors `layout/src/layout_cleanup.rs:1373-1374`.
pub const MIN_BODY_HALF_EXTENT: f64 = 16.0;

/// Axis-aligned rect in world units.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub min_x: f64,
    pub min_y: f64,
    pub max_x: f64,
    pub max_y: f64,
}

impl Rect {
    pub fn from_center_half(cx: f64, cy: f64, hx: f64, hy: f64) -> Self {
        Self {
            min_x: cx - hx,
            min_y: cy - hy,
            max_x: cx + hx,
            max_y: cy + hy,
        }
    }

    /// Strict overlap: touching edges are not an overlap, so two symbols
    /// placed exactly `2 * half` apart do not read as colliding.
    pub fn intersects(&self, other: &Rect) -> bool {
        self.min_x < other.max_x
            && other.min_x < self.max_x
            && self.min_y < other.max_y
            && other.min_y < self.max_y
    }

    /// True iff `(x, y)` sits strictly inside this rect. Touching the
    /// boundary does not count — a pin sits exactly on the boundary of its
    /// own symbol's body rect (see [`symbol_body_rect`]'s doc comment), and
    /// that is a legitimate connection point, not an intrusion.
    pub fn contains_strict(&self, x: f64, y: f64) -> bool {
        x > self.min_x && x < self.max_x && y > self.min_y && y < self.max_y
    }

    pub fn width(&self) -> f64 {
        self.max_x - self.min_x
    }

    pub fn height(&self) -> f64 {
        self.max_y - self.min_y
    }

    pub fn union(&self, other: &Rect) -> Rect {
        Rect {
            min_x: self.min_x.min(other.min_x),
            min_y: self.min_y.min(other.min_y),
            max_x: self.max_x.max(other.max_x),
            max_y: self.max_y.max(other.max_y),
        }
    }
}

/// Apply a symbol's mirror-then-rotate transform to a local pin offset.
///
/// Mirrors `layout/src/canvas.rs:236` `sym_offset_to_world`
/// (`rotate_offset_90(mirror_offset(v, mirror), rotation_deg)`), including its
/// quantisation of the rotation to whole 90° turns.
pub fn offset_to_world(offset: DocumentPoint, rotation_deg: f64, mirror: MirrorMode) -> (f64, f64) {
    let (mx, my) = match mirror {
        MirrorMode::None => (offset.x, offset.y),
        MirrorMode::X => (offset.x, -offset.y),
        MirrorMode::Y => (-offset.x, offset.y),
    };
    let turns = ((rotation_deg / 90.0).round() as i64).rem_euclid(4);
    match turns {
        1 => (-my, mx),
        2 => (-mx, -my),
        3 => (my, -mx),
        _ => (mx, my),
    }
}

/// World position of one of a symbol's pins.
pub fn pin_world(sym: &DocumentSymbol, pin_index: usize) -> (f64, f64) {
    let (dx, dy) = offset_to_world(sym.pins[pin_index].offset, sym.rotation, sym.mirror);
    (sym.position.x + dx, sym.position.y + dy)
}

/// The symbol's drawn body, pins included, no placement clearance.
///
/// Mirrors `layout/src/layout_cleanup.rs:1354` `body_rect` /
/// `oriented_body_half_extents`: measure every pin offset in world
/// orientation, floor each half-extent at [`MIN_BODY_HALF_EXTENT`], then add
/// [`SYMBOL_HIT_PAD`]. Field text is deliberately excluded — this is the rect
/// an annotation must not land on, not a placement envelope.
pub fn symbol_body_rect(sym: &DocumentSymbol) -> Rect {
    let mut hx = MIN_BODY_HALF_EXTENT;
    let mut hy = MIN_BODY_HALF_EXTENT;
    for pin in &sym.pins {
        let (dx, dy) = offset_to_world(pin.offset, sym.rotation, sym.mirror);
        hx = hx.max(dx.abs());
        hy = hy.max(dy.abs());
    }
    Rect::from_center_half(
        sym.position.x,
        sym.position.y,
        hx + SYMBOL_HIT_PAD,
        hy + SYMBOL_HIT_PAD,
    )
}
