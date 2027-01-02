//! World-unit geometry for KiCad-style annotation graphics (net labels, power
//! symbols) — tokito#667 Phase 4.
//!
//! # One set of numbers, two consumers
//!
//! [`label_placement`](crate::layout::label_placement) models a label's/power flag's
//! footprint as a world-space collision rect; `native::editor::annot_graphics`
//! paints the same flag with `egui::Painter`. Before this module existed the
//! painter carried its own pixel offsets and the solver carried its own
//! world-rect formulas, and the two agreed only at zoom 1 — the app calls
//! `request_zoom_fit()` after a generated batch, which for a sheet-sized fit
//! lands well below 1, so every flag's real on-screen footprint was `1/zoom`
//! times what the solver certified clear. (`src/eval/legibility.rs` documents
//! that mismatch as the reason label overprint was left ungraded.)
//!
//! Every constant below is in **world units**, scaled by `zoom` at paint time,
//! KiCad-style: the flag is a fixed patch of the drawing and shrinks on screen
//! as you zoom out. Both consumers multiply by the SAME numbers — that is the
//! entire point of this module living in `tokito-schematic-layout`, where
//! both the solver (this crate) and the painter (`native`, which depends on
//! this crate) can reach it, rather than as a second copy in either.
//!
//! The accepted cost of world-scaling is that labels get small at low zoom;
//! [`crate::layout::canvas::MIN_LEGIBLE_TEXT_PX`] is the floor below which the *name*
//! is dropped rather than painted as an unreadable speck — dropping it
//! shrinks the painted footprint, which is the safe direction for a collision
//! bound.

use egui::Vec2;

/// Cap height of a label's name, in world units (an 11 px proportional font at
/// zoom 1, which is what `annot_graphics` has always drawn).
pub const LABEL_TEXT_SIZE: f32 = 11.0;
/// Smaller name text: hierarchical-port and ground labels.
pub const SMALL_TEXT_SIZE: f32 = 10.0;

/// Local-label flag: a triangle `LOCAL_TAIL` behind the anchor, `LOCAL_APEX`
/// tall, with the name sitting above it.
pub const LOCAL_TAIL: f32 = 22.0;
pub const LOCAL_APEX: f32 = 10.0;
pub const LOCAL_TEXT_LEAD: f32 = 6.0;
pub const LOCAL_TEXT_BASELINE: f32 = 12.0;

/// Clearance from the wire for an authored local label, in ems.
/// KiCad's default 1.27 mm label baseline is about 0.35 mm from its anchor.
pub const AUTHORED_LOCAL_CLEARANCE_EM: f32 = 0.275;

/// Global-label flag: an arrowhead `GLOBAL_BACK` behind the anchor plus a
/// `GLOBAL_STUB` tail, name `GLOBAL_TEXT_LEAD` forward of the anchor.
pub const GLOBAL_BACK: f32 = 18.0;
pub const GLOBAL_HALF_HEIGHT: f32 = 8.0;
pub const GLOBAL_STUB: f32 = 8.0;
pub const GLOBAL_TEXT_LEAD: f32 = 8.0;

/// Hierarchical port: a box forward of the anchor with the name inside it.
pub const HIER_WIDTH: f32 = 28.0;
pub const HIER_HEIGHT: f32 = 18.0;
pub const HIER_TEXT_INSET: Vec2 = Vec2::new(4.0, 2.0);

/// Ground graphic: a stem down to `GROUND_STEM`, then three bars.
pub const GROUND_STEM: f32 = 10.0;
pub const GROUND_HALF_WIDTH: f32 = 12.0;
pub const GROUND_BAR_STEP: f32 = 5.0;
/// The name sits to the RIGHT of the bars, not centred over them.
pub const GROUND_TEXT_LEAD: f32 = 14.0;
pub const GROUND_TEXT_CENTRE_Y: f32 = 8.0;

/// Supply graphic: a stem down to `SUPPLY_DROP` and a bar, name centred ABOVE.
pub const SUPPLY_DROP: f32 = 16.0;
pub const SUPPLY_HALF_WIDTH: f32 = 8.0;
pub const SUPPLY_TEXT_RISE: f32 = 6.0;

/// Does `annot_graphics::paint_power_by_name` draw this name as a ground, or
/// as a supply arrow? [`crate::layout::label_placement::power_world_rect`] dispatches
/// on the same predicate — the two graphics have different footprints, so
/// guessing wrong mis-models the rect.
pub fn is_ground_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("gnd") || lower == "vss" || lower == "ground"
}
