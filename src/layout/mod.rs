//! Component placement, wire generation, copper planning and readable labels.
pub mod annot_metrics;
pub mod canvas;
pub mod copper;
pub mod generated_wiring;
pub mod label_placement;
pub mod layout_cleanup;
pub mod text_placement;

/// Distance from a point to a line segment, in world units.
///
/// Moved here from `native/src/util.rs` with the copper planner, which is its
/// only remaining caller inside this crate's electrical backstop
/// ([`copper::CopperPlanner::touches_foreign_copper`]). `native` still has its
/// own hit-testing callers and imports this one.
pub fn dist_point_to_segment_px(p: egui::Pos2, a: egui::Pos2, b: egui::Pos2) -> f32 {
    let vx = b.x - a.x;
    let vy = b.y - a.y;
    let wx = p.x - a.x;
    let wy = p.y - a.y;
    let len2 = vx * vx + vy * vy;
    let t = if len2 > 1e-6 {
        (wx * vx + wy * vy) / len2
    } else {
        0.0
    };
    let t = t.clamp(0.0, 1.0);
    let px = a.x + vx * t;
    let py = a.y + vy * t;
    let dx = p.x - px;
    let dy = p.y - py;
    (dx * dx + dy * dy).sqrt()
}
