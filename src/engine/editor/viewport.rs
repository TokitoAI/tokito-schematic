//! Pan/zoom viewport and fit-to-content.

use egui::{Pos2, Rect, Vec2};

use super::geometry::{content_bounds, FIT_PADDING};
use crate::layout::canvas::CanvasSnapshot;

/// Pan/zoom for the schematic canvas: pure screen state.
///
/// Lived in `canvas.rs` until tokito#667 Phase 3 moved that file into
/// `tokito-schematic-layout`. It came back here because it is the one type
/// in that file that really is GUI state: nothing in the layout engine reads
/// it, and its whole job is world/screen conversion for a widget that has a
/// pointer and a scroll wheel.
#[derive(Default, Clone)]
pub struct Viewport {
    pub pan: Vec2,
    pub zoom: f32,
}

impl Viewport {
    pub fn world_to_screen(&self, origin: Pos2, w: Pos2) -> Pos2 {
        origin + self.pan + (w.to_vec2() * self.zoom)
    }
    pub fn screen_to_world(&self, origin: Pos2, s: Pos2) -> Pos2 {
        let v = (s - origin - self.pan) / self.zoom;
        Pos2::new(v.x, v.y)
    }
}

pub const MIN_ZOOM: f32 = 0.04;
pub const MAX_ZOOM: f32 = 4.0;
/// Multiplier applied to `smooth_scroll_delta.y` per zoom step (#664).
/// egui's native default is 40 points per full wheel "line" notch
/// (`InputOptions::line_scroll_speed`), so the old 0.0015 gave ~6% zoom
/// change per notch — and considerably less on Mac trackpads/precision
/// mice, which report the same gesture as many smaller `PixelDelta`
/// events rather than one `LineDelta` line, matching #664's "~1.5% per
/// tick". This raises a full-notch step to ~16%, closer to how other
/// vector-graphics tools handle wheel zoom, while trackpad deltas (still
/// several times smaller per event) scale up proportionally.
const WHEEL_ZOOM_SPEED: f32 = 0.004;
/// Minimum framed world extent (~12 grid cells at 40 world units/cell) so a
/// point-like ERC target is shown with surrounding context, not zoomed to a dot.
const FRAME_MIN_WORLD: f32 = 480.0;
/// Cap the frame zoom so a small offending item lands at a comfortable scale
/// rather than filling the viewport.
const FRAME_MAX_ZOOM: f32 = 1.5;
/// Cap `fit_content`'s zoom so a tiny drawing (a couple of symbols) doesn't
/// blow up to fill the viewport at 400%. Looser than `FRAME_MAX_ZOOM`
/// because Fit is a deliberate "show me everything" action, not an automatic
/// jump to a single ERC violation — a bit more zoom is still comfortable.
const FIT_MAX_ZOOM: f32 = 2.0;

impl Viewport {
    /// Fit schematic content into `view_rect` (screen space), falling back to
    /// the active sheet only when there is no content (an empty document
    /// should still show the page).
    ///
    /// Prior to tokito#664 this unioned content bounds with the whole sheet,
    /// so a small drawing on an A4 page was framed as if it filled the page
    /// (~0.1 zoom). Frame the content instead.
    pub fn fit_content(
        &mut self,
        view_rect: Rect,
        origin: Pos2,
        snap: &CanvasSnapshot,
        empty_bounds: Rect,
    ) {
        let bounds = content_bounds(snap).unwrap_or(empty_bounds);
        self.fit_bounds(view_rect, origin, bounds);
    }

    /// Frame `bounds` (world units, padding included) in the view.
    pub(crate) fn fit_bounds(&mut self, view_rect: Rect, origin: Pos2, bounds: Rect) {
        let w = bounds.width().max(80.0);
        let h = bounds.height().max(80.0);
        let margin = FIT_PADDING * 0.5;
        let zw = (view_rect.width() - margin * 2.0) / w;
        let zh = (view_rect.height() - margin * 2.0) / h;
        self.zoom = zw.min(zh).clamp(MIN_ZOOM, FIT_MAX_ZOOM);

        let center_world = bounds.center();
        let target_screen = view_rect.center();
        self.pan = target_screen - origin - center_world.to_vec2() * self.zoom;
    }

    /// Center and zoom on a specific world-space `target` rect at a legible
    /// scale — used to frame a single ERC violation rather than the whole sheet.
    /// A point-like target (a pin, a junction) is padded to a minimum extent so
    /// it lands in context instead of zooming to infinity, and the zoom is
    /// capped so a small object never fills the whole viewport.
    pub fn frame_rect(&mut self, view_rect: Rect, origin: Pos2, target: Rect) {
        let w = target.width().max(FRAME_MIN_WORLD);
        let h = target.height().max(FRAME_MIN_WORLD);
        let margin = FIT_PADDING * 0.5;
        let zw = (view_rect.width() - margin * 2.0) / w;
        let zh = (view_rect.height() - margin * 2.0) / h;
        self.zoom = zw.min(zh).clamp(MIN_ZOOM, FRAME_MAX_ZOOM);

        let center_world = target.center();
        let target_screen = view_rect.center();
        self.pan = target_screen - origin - center_world.to_vec2() * self.zoom;
    }

    pub fn zoom_at_pointer(&mut self, origin: Pos2, pointer: Pos2, scroll_delta_y: f32) {
        if scroll_delta_y.abs() <= f32::EPSILON {
            return;
        }
        let before = self.screen_to_world(origin, pointer);
        self.zoom =
            (self.zoom * (1.0 + scroll_delta_y * WHEEL_ZOOM_SPEED)).clamp(MIN_ZOOM, MAX_ZOOM);
        let after = self.world_to_screen(origin, before);
        self.pan += pointer - after;
    }

    pub fn pan_by(&mut self, delta: Vec2) {
        self.pan += delta;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::canvas::Sym;

    fn empty_snapshot() -> CanvasSnapshot {
        CanvasSnapshot {
            symbols: vec![],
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
        }
    }

    #[test]
    fn frame_rect_centers_and_zooms_into_a_small_target() {
        let mut viewport = Viewport::default();
        let view_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 700.0));
        // A point-like target far from the origin (a pin/junction ERC hit).
        let target = Rect::from_center_size(Pos2::new(4000.0, 3000.0), Vec2::splat(1.0));
        viewport.frame_rect(view_rect, Pos2::ZERO, target);

        // Zoomed in well past a whole-sheet fit, but capped (not infinite).
        assert!(
            viewport.zoom > 0.5,
            "framing a small item zooms in, got {}",
            viewport.zoom
        );
        assert!(
            viewport.zoom <= 1.5 + 1e-3,
            "frame zoom is capped, got {}",
            viewport.zoom
        );

        // The target's world center lands at the view center.
        let center = viewport.world_to_screen(Pos2::ZERO, Pos2::new(4000.0, 3000.0));
        assert!(
            (center - view_rect.center()).length() < 1.0,
            "target is centered"
        );
    }

    #[test]
    fn fit_content_can_zoom_out_to_a4_sheet_scale() {
        let mut viewport = Viewport::default();
        let view_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 700.0));
        viewport.fit_content(
            view_rect,
            Pos2::ZERO,
            &empty_snapshot(),
            crate::layout::canvas::sheet_bounds_world(),
        );

        assert!(
            viewport.zoom < 0.2,
            "A4 page fit needs to zoom below old floor, got {}",
            viewport.zoom
        );

        // Empty-document fallback still frames the sheet, centered.
        let sheet = crate::layout::canvas::sheet_bounds_world();
        let center = viewport.world_to_screen(Pos2::ZERO, sheet.center());
        assert!(
            (center - view_rect.center()).length() < 1.0,
            "empty document centers the sheet, got pan {:?}",
            viewport.pan
        );
    }

    fn placed(x: f32, y: f32) -> Sym {
        Sym::new_placed(
            "R1".to_string(),
            None,
            "10k".to_string(),
            Pos2::new(x, y),
            vec![],
            vec![],
        )
    }

    #[test]
    fn fit_includes_isolated_hierarchy_and_bus_entries_971() {
        use crate::layout::canvas::{BusEntryProj, HierPortProj, SheetPinProj, SheetSymbolProj};
        use crate::models::{PinOrientation, PortDirection, SheetPinSide};
        let id = uuid::Uuid::new_v4;
        let at = Pos2::new(4000.0, -3000.0);
        let view = Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 700.0));
        let assert_fits = |snap: &CanvasSnapshot| {
            let bounds = content_bounds(snap).expect("nonempty drawing");
            let mut viewport = Viewport::default();
            viewport.fit_content(
                view,
                Pos2::ZERO,
                snap,
                crate::layout::canvas::sheet_bounds_world(),
            );
            assert!(
                viewport.zoom > 0.5,
                "nonempty drawing was fitted as a whole page"
            );
            let center = viewport.world_to_screen(Pos2::ZERO, bounds.center());
            assert!((center - view.center()).length() < 1.0);
            assert!(view.contains(viewport.world_to_screen(Pos2::ZERO, bounds.min)));
            assert!(view.contains(viewport.world_to_screen(Pos2::ZERO, bounds.max)));
        };
        for orientation in [
            PinOrientation::Left,
            PinOrientation::Right,
            PinOrientation::Up,
            PinOrientation::Down,
        ] {
            let mut snap = empty_snapshot();
            snap.hier_ports.push(HierPortProj {
                id: id(),
                name: "QA_INPUT_LONG_NAME".into(),
                direction: PortDirection::Input,
                pos: at,
                orientation,
            });
            assert_fits(&snap);
        }
        let mut snap = empty_snapshot();
        snap.sheet_symbols.push(SheetSymbolProj {
            id: id(),
            child_sheet_id: "child".into(),
            child_name: "Child".into(),
            pos: at,
            body_min: Vec2::ZERO,
            body_max: Vec2::new(300.0, 200.0),
            pins: vec![SheetPinProj {
                id: id(),
                name: "IN".into(),
                direction: PortDirection::Input,
                side: SheetPinSide::Left,
                offset: Vec2::new(-40.0, 80.0),
            }],
        });
        assert_fits(&snap);
        let mut snap = empty_snapshot();
        snap.bus_entries.push(BusEntryProj {
            id: id(),
            bus: id(),
            member: "D0".into(),
            bus_point: at,
            wire_point: at + Vec2::splat(100.0),
        });
        assert_fits(&snap);
    }

    #[test]
    fn fit_content_frames_the_drawing_not_the_whole_a4_sheet() {
        // #664: a small cluster of symbols on an A4 sheet used to be framed
        // as if it filled the page (fit_content unioned content bounds with
        // the whole sheet), landing at ~10% zoom. Fit should frame the
        // content, falling back to the sheet only when there is none.
        let mut viewport = Viewport::default();
        let view_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 700.0));
        let mut snap = empty_snapshot();
        snap.symbols = vec![placed(0.0, 0.0), placed(400.0, 0.0), placed(200.0, 300.0)];

        let sheet = crate::layout::canvas::sheet_bounds_world();
        viewport.fit_content(view_rect, Pos2::ZERO, &snap, sheet);

        // A three-symbol cluster ~550x350 world units should land near/above
        // 1:1 zoom. The old (buggy) sheet-unioned behavior fits the whole
        // ~9360x6620 A4 page instead, landing around 0.1 zoom — well below
        // this floor.
        assert!(
            viewport.zoom > 1.0,
            "small drawing should be framed well above the whole-sheet fit, got {}",
            viewport.zoom
        );

        // The visible world rect after fit should hug the content, not
        // anywhere near the ~9360x6620 sheet.
        let visible = Rect::from_two_pos(
            viewport.screen_to_world(Pos2::ZERO, view_rect.min),
            viewport.screen_to_world(Pos2::ZERO, view_rect.max),
        );
        assert!(
            visible.width() < 1500.0 && visible.height() < 1500.0,
            "visible rect should hug the content, got {visible:?}"
        );

        // The content's own center (not the sheet's) lands at the view
        // center. Symbol half-extents are (78, 36) world units, so the
        // envelope of symbols at (0,0), (400,0), (200,300) is
        // x:[-78,478] y:[-36,336] — center (200, 150), not the symbols'
        // position centroid.
        let content_center = Pos2::new(200.0, 150.0);
        let screen_center = viewport.world_to_screen(Pos2::ZERO, content_center);
        assert!(
            (screen_center - view_rect.center()).length() < 40.0,
            "content is centered, got screen pos {screen_center:?} vs view center {:?}",
            view_rect.center()
        );
    }

    #[test]
    fn wheel_zoom_moves_at_a_usable_rate_per_notch() {
        // #664: manual zoom via the wheel was too slow to recover from a bad
        // fit (~1.5% per tick under the old constant). A full wheel-line
        // notch (egui's native default: 40 points) should now move zoom by
        // roughly 15-17%, not a couple of percent.
        let mut viewport = Viewport {
            zoom: 1.0,
            ..Default::default()
        };
        viewport.zoom_at_pointer(Pos2::ZERO, Pos2::new(500.0, 350.0), 40.0);
        assert!(
            (0.14..=0.18).contains(&(viewport.zoom - 1.0)),
            "one wheel notch should move zoom by ~15-17%, got {}",
            viewport.zoom
        );
    }

    #[test]
    fn fit_content_caps_zoom_for_a_tiny_drawing() {
        // A single point-like symbol should still zoom in a lot, but capped
        // — same spirit as `frame_rect`'s FRAME_MAX_ZOOM, so a two-symbol
        // design doesn't blow up to 400%.
        let mut viewport = Viewport::default();
        let view_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 700.0));
        let mut snap = empty_snapshot();
        snap.symbols = vec![placed(0.0, 0.0)];
        let sheet = crate::layout::canvas::sheet_bounds_world();
        viewport.fit_content(view_rect, Pos2::ZERO, &snap, sheet);

        assert!(
            viewport.zoom <= FIT_MAX_ZOOM + 1e-3,
            "content fit zoom is capped, got {}",
            viewport.zoom
        );
    }
}
