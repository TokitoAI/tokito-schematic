//! World-space bounds and routing helpers for the schematic canvas.

use egui::{Pos2, Rect, Vec2};

use crate::layout::canvas::GRID_PX;
use crate::layout::canvas::{CanvasSnapshot, Sym, WireSegment};

/// Padding around content when fitting the viewport (world units).
pub const FIT_PADDING: f32 = 48.0;

/// Union bounding box of all schematic geometry on the canvas.
pub fn content_bounds(snap: &CanvasSnapshot) -> Option<Rect> {
    let mut r = Rect::NOTHING;
    let mut any = false;

    for s in &snap.symbols {
        r = r.union(symbol_bounds_world(s));
        any = true;
    }

    for seg in &snap.wire_segments {
        r = r.union(Rect::from_two_pos(seg.start, seg.end));
        any = true;
    }

    for label in &snap.net_labels {
        r = r.union(match label.text_height_nm {
            None => Rect::from_center_size(label.pos, egui::vec2(48.0, 24.0)),
            Some(height) => crate::layout::label_placement::sized_label_world_rect(
                &label.name,
                label.kind,
                label.shape,
                Some(height),
                label.pos,
                label.rotation_deg,
            ),
        });
        any = true;
    }

    for j in &snap.junctions {
        r = r.union(Rect::from_center_size(j.pos, egui::vec2(12.0, 12.0)));
        any = true;
    }

    for nc in &snap.no_connects {
        r = r.union(Rect::from_center_size(nc.pos, egui::vec2(16.0, 16.0)));
        any = true;
    }

    for p in &snap.power_symbols {
        let wpm = crate::layout::canvas::sch_world_per_mm();
        let lower = p.name.trim().to_ascii_lowercase();
        let is_ground = lower.contains("gnd") || lower == "ground" || lower == "vss";
        let bounds = if is_ground {
            Rect::from_min_max(
                p.pos + egui::vec2(-1.5 * wpm, -0.8 * wpm),
                p.pos + egui::vec2(1.5 * wpm, 2.6 * wpm),
            )
        } else {
            Rect::from_min_max(
                p.pos + egui::vec2(-1.8 * wpm, -3.0 * wpm),
                p.pos + egui::vec2(1.8 * wpm, 0.6 * wpm),
            )
        };
        r = r.union(bounds);
        any = true;
    }

    for t in &snap.text_items {
        r = r.union(t.world_rect());
        any = true;
    }

    for bus in &snap.bus_paths {
        for edge in &bus.edges {
            r = r.union(Rect::from_two_pos(edge.start, edge.end));
            any = true;
        }
    }

    for entry in &snap.bus_entries {
        r = r.union(Rect::from_two_pos(entry.bus_point, entry.wire_point));
        any = true;
    }
    for sheet in &snap.sheet_symbols {
        r = r.union(Rect::from_two_pos(
            sheet.pos + sheet.body_min,
            sheet.pos + sheet.body_max,
        ));
        for pin in &sheet.pins {
            r = r.union(Rect::from_center_size(
                sheet.pin_pos(pin),
                Vec2::splat(16.0),
            ));
        }
        any = true;
    }
    for port in &snap.hier_ports {
        let dir = match port.orientation {
            crate::models::PinOrientation::Right => Vec2::new(1.0, 0.0),
            crate::models::PinOrientation::Left => Vec2::new(-1.0, 0.0),
            crate::models::PinOrientation::Up => Vec2::new(0.0, -1.0),
            crate::models::PinOrientation::Down => Vec2::new(0.0, 1.0),
        };
        r = r.union(Rect::from_two_pos(port.pos, port.pos + dir * 26.0).expand(8.0));
        let text_width = (port.name.chars().count() as f32 * 7.0).max(24.0);
        r = r.union(Rect::from_center_size(
            port.pos + dir * 30.0,
            Vec2::new(text_width, 22.0),
        ));
        any = true;
    }

    if any {
        Some(r.expand(FIT_PADDING))
    } else {
        None
    }
}

/// Axis-aligned bounds of a symbol in world space (for hit testing / marquee).
pub fn symbol_bounds_world(sym: &Sym) -> Rect {
    crate::layout::layout_cleanup::body_rect(sym)
}

/// Shared by paint and input: field-layout helpers intentionally remain local,
/// but selection, picking and framing use the transformed world envelope.
pub fn symbol_bounds_screen(sym: &Sym, viewport: &super::viewport::Viewport, origin: Pos2) -> Rect {
    let world = symbol_bounds_world(sym);
    Rect::from_two_pos(
        viewport.world_to_screen(origin, world.min),
        viewport.world_to_screen(origin, world.max),
    )
}

/// Whether a symbol is inside a marquee (enclosed = full bounds inside, else intersects).
pub fn symbol_in_marquee(sym: &Sym, marquee: Rect, enclosed: bool) -> bool {
    let b = symbol_bounds_world(sym);
    if enclosed {
        marquee.contains(b.min) && marquee.contains(b.max)
    } else {
        marquee.intersects(b)
    }
}

/// Whether a wire segment is inside / touched by a marquee.
pub fn segment_in_marquee(seg: &WireSegment, marquee: Rect, enclosed: bool) -> bool {
    if enclosed {
        return marquee.contains(seg.start) && marquee.contains(seg.end);
    }
    marquee.contains(seg.start)
        || marquee.contains(seg.end)
        || segment_intersects_rect(seg.start, seg.end, marquee)
}

fn segment_intersects_rect(a: Pos2, b: Pos2, r: Rect) -> bool {
    if r.contains(a) || r.contains(b) {
        return true;
    }
    let edges = [
        (r.left_top(), r.right_top()),
        (r.right_top(), r.right_bottom()),
        (r.right_bottom(), r.left_bottom()),
        (r.left_bottom(), r.left_top()),
    ];
    edges.iter().any(|&(p, q)| segments_intersect(a, b, p, q))
}

fn segments_intersect(a: Pos2, b: Pos2, c: Pos2, d: Pos2) -> bool {
    fn cross(o: Pos2, a: Pos2, b: Pos2) -> f32 {
        (a.x - o.x) * (b.y - o.y) - (a.y - o.y) * (b.x - o.x)
    }
    let d1 = cross(c, d, a);
    let d2 = cross(c, d, b);
    let d3 = cross(a, b, c);
    let d4 = cross(a, b, d);
    if ((d1 > 0.0 && d2 < 0.0) || (d1 < 0.0 && d2 > 0.0))
        && ((d3 > 0.0 && d4 < 0.0) || (d3 < 0.0 && d4 > 0.0))
    {
        return true;
    }
    false
}

/// Default paste nudge (one grid step).
pub fn paste_nudge() -> Vec2 {
    Vec2::new(GRID_PX * 2.0, GRID_PX * 2.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::MirrorMode;

    #[test]
    fn oriented_symbol_bounds_match_pins_screen_and_marquee_949() {
        let mut sym = Sym::new_placed(
            "X1".into(),
            None,
            String::new(),
            Pos2::new(640., 480.),
            vec!["1".into(), "2".into()],
            vec![("1".into(), 0., -200.), ("2".into(), 0., 200.)],
        );
        let viewport = super::super::viewport::Viewport {
            pan: Vec2::new(25., -15.),
            zoom: 0.5,
        };
        let origin = Pos2::new(100., 50.);
        for angle in [0., 90., 180., 270.] {
            for mirror in [MirrorMode::None, MirrorMode::X, MirrorMode::Y] {
                sym.rotation_deg = angle;
                sym.mirror = mirror;
                let world = symbol_bounds_world(&sym);
                for pin in &sym.pins {
                    assert!(world.contains(crate::layout::canvas::symbol_pin_world(&sym, pin)));
                }
                assert_eq!(
                    world.width() > world.height(),
                    angle == 90. || angle == 270.
                );
                assert!(symbol_in_marquee(&sym, world.expand(1.), true));
                assert!(!symbol_in_marquee(
                    &sym,
                    Rect::from_center_size(sym.pos, Vec2::splat(80.)),
                    true
                ));
                let screen = symbol_bounds_screen(&sym, &viewport, origin);
                assert_eq!(screen.min, viewport.world_to_screen(origin, world.min));
                assert_eq!(screen.max, viewport.world_to_screen(origin, world.max));
            }
        }
    }

    #[test]
    fn symbols_without_pin_geometry_rotate_the_fallback_bounds_949() {
        let mut sym = Sym::new_placed("X1".into(), None, String::new(), Pos2::ZERO, vec![], vec![]);
        let before = symbol_bounds_world(&sym);
        sym.rotation_deg = 90.;
        let after = symbol_bounds_world(&sym);
        assert_eq!(before.width(), after.height());
        assert_eq!(before.height(), after.width());
    }
}
