//! Screen-space picking for symbols, pins, wires, and annotations.
//!
//! tokito#504 M2: the object-SELECTION half of what used to be 13
//! independent `pick_*` functions — each walking its own list with its own
//! hard-coded tolerance and call-site-chosen priority — is now one enumerated
//! `Vec<Pickable>` (`enumerate_pickables`) built from the exact same
//! projection fields `render.rs` paints — what draws is hittable by
//! construction. Each `Pickable` carries its own kind and hit-test `Shape`
//! (tolerance is DATA on the item, not 13 separate code paths). Two small
//! generic queries replace the old per-kind selection functions:
//! `first_hit_in_order` (first kind in a caller-supplied priority list that
//! has ANY match — `interaction.rs`'s click dispatch, one array instead of
//! 11 scattered calls) and `closest_hit` (best-by-distance within one kind —
//! `hover_at`'s pin-under-cursor semantics, which was never "first pin in
//! array order"). Three low-level geometric primitives stay standalone —
//! see the comment above their definitions near the bottom of this file for
//! why (`wire_tool.rs`'s separate, already-unified `WireSnap` chain).

use egui::{Pos2, Rect, Vec2};

use crate::engine::editor::viewport::Viewport;
use crate::layout::canvas::{
    display_pins_for_symbol, for_each_display_pin_name, Junction, PinEndpoint, Sym, TextItem,
    WireSegment,
};

use super::state::SchematicEditor;

/// The painted text on screen, never too small to click.
pub fn text_pick_rect(text: &TextItem, viewport: &Viewport, origin: Pos2) -> Rect {
    let world = text.world_rect();
    let drawn = Rect::from_min_max(
        viewport.world_to_screen(origin, world.min),
        viewport.world_to_screen(origin, world.max),
    );
    drawn.union(Rect::from_center_size(
        drawn.center(),
        Vec2::new(36.0, 22.0),
    ))
}

/// Pin hit radius in screen pixels.
pub const PIN_HIT_RADIUS: f32 = 12.0;

/// Wire/bus pick tolerance in screen pixels — ONE constant, ONE place
/// (tokito#504 M2 review fix: this used to be hardcoded 12.0 in three
/// different `pick_*` function bodies and, separately, a stray 14.0 at
/// `state.rs`'s `hovered_net_at_pointer`). Every wire-adjacent pick
/// (`Pickable::Wire`/`BusPath`/`BusEntry` in `enumerate_pickables`,
/// `pick_wire_segment`'s own callers) uses this.
pub const WIRE_PICK_TOLERANCE: f32 = 12.0;

/// Every kind of object the schematic canvas can hit-test, in the SAME order
/// the plan's Step 4 names them: symbol/pin/wire/junction/label/bus/ripper/
/// sheet/port/no-connect/text/erc-marker/power.
///
/// Honesty note on `Pin` (tokito#504 M2 review round): it IS correctly
/// enumerated and consulted — `hover_at` resolves `HoverState.pin` through
/// it, preferring a pin belonging to the hovered symbol exactly like the
/// pre-M2 code did — but nothing downstream currently reads that value.
/// `interaction::handle` keeps only `hover.symbol` (`state.rs`'s
/// `hovered_sym`); the canvas's own pin-hover glow (`render.rs`) is a
/// separate, independent distance check that never touches `Pickable` at
/// all. So today, pin identification in the running app flows through
/// Symbol + render.rs's own math, not through this variant — there is
/// deliberately no dedicated pickability fixture for `Pin` in
/// `input_harness.rs` (a fixture would actually be testing Symbol or that
/// separate check, not this). Wire up a real consumer (a hover tooltip, a
/// status-bar readout) before writing one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PickKind {
    Symbol,
    Pin,
    Wire,
    Junction,
    NetLabel,
    BusPath,
    BusEntry,
    SheetSymbol,
    HierPort,
    NoConnect,
    TextItem,
    ErcMarker,
    PowerSymbol,
}

/// A hit-test shape in SCREEN space. The tolerance/radius lives here, as
/// data, per `Pickable` — never hard-coded into a per-kind function body.
#[derive(Debug, Clone, Copy)]
pub enum Shape {
    Circle { center: Pos2, radius: f32 },
    Rect(Rect),
    Segment { a: Pos2, b: Pos2, radius: f32 },
}

impl Shape {
    fn contains(&self, p: Pos2) -> bool {
        match self {
            Shape::Circle { center, radius } => center.distance(p) <= *radius,
            Shape::Rect(r) => r.contains(p),
            Shape::Segment { a, b, radius } => {
                crate::layout::dist_point_to_segment_px(p, *a, *b) < *radius
            }
        }
    }

    /// Distance from `p` to the shape's boundary/reference point, for
    /// best-of-several tie-breaking (`closest_hit`, and `first_hit_in_order`
    /// for the kinds where distance decides among several overlapping
    /// candidates of the SAME kind — see `CLOSEST_WINS_KINDS`).
    ///
    /// `Rect`'s distance is to its CENTER, not its nearest edge/corner — a
    /// coarse approximation. Harmless today because no `Rect`-shaped
    /// `PickKind` (label/power/sheet/port/no-connect/text/erc-marker) is
    /// ever compared for closeness against another of the same kind at the
    /// same point (each of those pick lists is sparse enough that
    /// first-match, not closest, is what every caller has always wanted —
    /// see `CLOSEST_WINS_KINDS`). If a `Rect` kind is ever added to that set,
    /// replace this with true nearest-point-on-rect-boundary distance first.
    fn distance(&self, p: Pos2) -> f32 {
        match self {
            Shape::Circle { center, .. } => center.distance(p),
            Shape::Rect(r) => r.center().distance(p),
            Shape::Segment { a, b, .. } => crate::layout::dist_point_to_segment_px(p, *a, *b),
        }
    }
}

/// Extra payload some callers need beyond `kind` + `index`: a pin's stable
/// endpoint identity, or a bus edge's nearest world-space point (for
/// placing a ripper there).
#[derive(Debug, Clone)]
pub enum PickExtra {
    None,
    Pin(PinEndpoint),
    /// A bus edge's WORLD-space endpoints — the actual ripper attach point
    /// depends on where the pointer landed along the edge, so it is resolved
    /// at query time via `bus_edge_point`, not baked in at enumeration time.
    BusEdge {
        start: Pos2,
        end: Pos2,
    },
}

/// The world-space point on a `PickExtra::BusEdge` nearest `pointer_world` —
/// where a ripper opened from this pick should attach. Mirrors the old
/// `pick_bus_path`'s per-click computation exactly.
pub fn bus_edge_point(extra: &PickExtra, pointer_world: Pos2) -> Option<Pos2> {
    match extra {
        PickExtra::BusEdge { start, end } => {
            Some(nearest_point_on_segment(pointer_world, *start, *end))
        }
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub struct Pickable {
    pub kind: PickKind,
    /// Index into the source projection Vec for this kind (bus edges are
    /// indexed by their owning bus path, matching `pick_bus_path`'s old
    /// contract — a ripper picker only needs to know which bus).
    pub index: usize,
    pub shape: Shape,
    pub extra: PickExtra,
}

impl Pickable {
    fn hits(&self, pointer: Pos2) -> bool {
        self.shape.contains(pointer)
    }
}

pub fn power_symbol_hit_rect(anchor: Pos2, name: &str) -> Rect {
    let lower = name.trim().to_ascii_lowercase();
    let is_ground = lower.contains("gnd") || lower == "ground" || lower == "vss";
    let center_y = if is_ground { 18.0 } else { -18.0 };
    Rect::from_center_size(anchor + Vec2::new(0.0, center_y), Vec2::new(56.0, 56.0))
}

/// Clamp `point` to the orthogonal segment `a`-`b` (world space).
fn nearest_point_on_segment(point: Pos2, a: Pos2, b: Pos2) -> Pos2 {
    if (a.x - b.x).abs() <= 0.5 {
        Pos2::new(a.x, point.y.clamp(a.y.min(b.y), a.y.max(b.y)))
    } else if (a.y - b.y).abs() <= 0.5 {
        Pos2::new(point.x.clamp(a.x.min(b.x), a.x.max(b.x)), a.y)
    } else {
        point
    }
}

// Test-only mutation-testing hook (tokito#504 M2 review round): while the
// returned guard (`exclude_kind_for_test`, below) is alive,
// `enumerate_pickables` retain-filters `kind` out of every list it builds —
// anywhere in the process, on any thread that touches this thread-local —
// so an input-harness fixture can prove its click genuinely depends on that
// kind being enumerated, not on some OTHER code path (a per-object
// `ui.interact` widget, the marquee's own position checks) coincidentally
// producing the same selection. Every `pick_*_504` fixture in
// `input_harness.rs` runs its click twice: once with the kind excluded
// (must NOT select), once without (must select) — that is the actual,
// ongoing regression guard; the click points alone are not trusted to
// prove it.
#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static EXCLUDE_KIND_FOR_TEST: std::cell::Cell<Option<PickKind>> = const { std::cell::Cell::new(None) };
}

#[cfg(any(test, feature = "test-support"))]
pub fn exclude_kind_for_test(kind: PickKind) -> impl Drop {
    EXCLUDE_KIND_FOR_TEST.with(|cell| cell.set(Some(kind)));
    struct ClearOnDrop;
    impl Drop for ClearOnDrop {
        fn drop(&mut self) {
            EXCLUDE_KIND_FOR_TEST.with(|cell| cell.set(None));
        }
    }
    ClearOnDrop
}

/// Build every pickable object on the active sheet, in SCREEN space, from
/// the exact projection fields `render.rs` paints. Order within each kind
/// matches source array order (topmost-last kinds — sheet symbols, hier
/// ports — are reversed, matching the old `pick_sheet_symbol`/`pick_hier_port`
/// "last placed wins" behavior); order ACROSS kinds does not itself imply
/// priority — callers pick a priority via `first_hit_in_order`.
pub fn enumerate_pickables(
    editor: &SchematicEditor,
    origin: Pos2,
    viewport: &Viewport,
) -> Vec<Pickable> {
    // Presize from the cheap collection lengths that are already at hand —
    // this list is rebuilt from scratch every frame the canvas repaints
    // (board #545), so avoiding the doubling reallocations `Vec::push` would
    // otherwise do as the list grows is a free win. A lower-bound estimate
    // (per-symbol pin count and bus edge counts aren't known without
    // walking them) is fine: it only needs to cut down reallocations, not
    // eliminate every last one.
    let capacity_hint = editor.symbols.len() * 3
        + editor.wire_segments.len()
        + editor.junctions.len()
        + editor.net_labels.len()
        + editor.bus_paths.len()
        + editor.bus_entries.len()
        + editor.sheet_symbols.len()
        + editor.hier_ports.len()
        + editor.no_connects.len()
        + editor.text_items.len()
        + editor.erc_markers.len()
        + editor.power_symbols.len();
    let mut out = Vec::with_capacity(capacity_hint);

    for (index, sym) in editor.symbols.iter().enumerate() {
        let bounds = super::geometry::symbol_bounds_screen(sym, viewport, origin);
        // A small margin beyond the exact body rect (tokito#504 M2 review):
        // `interaction.rs`'s per-symbol click/drag widget uses this SAME
        // transformed symbol bounds unshrunk (its clickable area should
        // stay exactly the visible body, no UX-risky change there) — a
        // pick shape identical to that widget would mean the widget always
        // claims the pointer first and this Pickable could never actually be
        // consulted, in production or in tests. The margin also has real
        // product value on its own: a pointer press JUST outside the exact
        // body (e.g. a drag intended to grab the symbol, off by a couple of
        // pixels) should still be recognized as "on the symbol" for the
        // marquee-vs-drag decision (`symbol_hit`, in `interaction::handle`'s
        // drag-start gate) instead of accidentally starting a marquee.
        out.push(Pickable {
            kind: PickKind::Symbol,
            index,
            shape: Shape::Rect(bounds.expand(8.0)),
            extra: PickExtra::None,
        });
        let pins_before = out.len();
        for_each_display_pin_name(sym, |pin_name| {
            // A pin whose geometry is unknown is not pickable (tokito#667)
            // — see `pick_pin_on_symbol`'s matching guard and
            // `try_symbol_pin_world`'s doc comment; the two are the same
            // exposure through the two independent picking paths this file
            // maintains (module doc comment above).
            let Some(pin_world) = crate::layout::canvas::try_symbol_pin_world(sym, pin_name) else {
                return;
            };
            let pin_screen = viewport.world_to_screen(origin, pin_world);
            out.push(Pickable {
                kind: PickKind::Pin,
                index,
                shape: Shape::Circle {
                    center: pin_screen,
                    radius: PIN_HIT_RADIUS,
                },
                extra: PickExtra::Pin(PinEndpoint::of(sym, pin_name)),
            });
        });
        // Every name `for_each_display_pin_name` offered was unresolvable —
        // only possible when the raw `pin_layout` it read (unconditionally,
        // no corruption check — the shared contract `render.rs` also
        // depends on, see `pick_pin_on_symbol`'s matching comment for why
        // that function isn't the fix) shares no names with the symbol's
        // OWN current `sym.pins`. `effective_pin_layout`'s repaired
        // substitute is always keyed by `sym.pins` exactly, so retrying
        // with it directly recovers every real current pin as pickable
        // instead of leaving this symbol with zero pin Pickables
        // (tokito#667) — scoped to this picking list, not the shared
        // enumeration function.
        if out.len() == pins_before && !sym.pins.is_empty() {
            for pin_name in &sym.pins {
                let Some(pin_world) = crate::layout::canvas::try_symbol_pin_world(sym, pin_name)
                else {
                    continue;
                };
                let pin_screen = viewport.world_to_screen(origin, pin_world);
                out.push(Pickable {
                    kind: PickKind::Pin,
                    index,
                    shape: Shape::Circle {
                        center: pin_screen,
                        radius: PIN_HIT_RADIUS,
                    },
                    extra: PickExtra::Pin(PinEndpoint::of(sym, pin_name.clone())),
                });
            }
        }
    }

    for (index, seg) in editor.wire_segments.iter().enumerate() {
        out.push(Pickable {
            kind: PickKind::Wire,
            index,
            shape: Shape::Segment {
                a: viewport.world_to_screen(origin, seg.start),
                b: viewport.world_to_screen(origin, seg.end),
                radius: WIRE_PICK_TOLERANCE,
            },
            extra: PickExtra::None,
        });
    }

    for (index, j) in editor.junctions.iter().enumerate() {
        out.push(Pickable {
            kind: PickKind::Junction,
            index,
            shape: Shape::Circle {
                center: viewport.world_to_screen(origin, j.pos),
                radius: 10.0,
            },
            extra: PickExtra::None,
        });
    }

    for (index, label) in editor.net_labels.iter().enumerate() {
        let p = viewport.world_to_screen(origin, label.pos);
        let mut rect = Rect::from_center_size(p, Vec2::new(64.0, 48.0));
        if label.text_height_nm.is_some() {
            let world = crate::layout::label_placement::sized_label_world_rect(
                &label.name,
                label.kind,
                label.shape,
                label.text_height_nm,
                label.pos,
                label.rotation_deg,
            );
            rect = Rect::from_two_pos(
                viewport.world_to_screen(origin, world.min),
                viewport.world_to_screen(origin, world.max),
            );
        }
        out.push(Pickable {
            kind: PickKind::NetLabel,
            index,
            shape: Shape::Rect(rect),
            extra: PickExtra::None,
        });
    }

    for (index, bus) in editor.bus_paths.iter().enumerate() {
        for edge in &bus.edges {
            let a = viewport.world_to_screen(origin, edge.start);
            let b = viewport.world_to_screen(origin, edge.end);
            out.push(Pickable {
                kind: PickKind::BusPath,
                index,
                shape: Shape::Segment {
                    a,
                    b,
                    radius: WIRE_PICK_TOLERANCE,
                },
                extra: PickExtra::BusEdge {
                    start: edge.start,
                    end: edge.end,
                },
            });
        }
    }

    for (index, entry) in editor.bus_entries.iter().enumerate() {
        out.push(Pickable {
            kind: PickKind::BusEntry,
            index,
            shape: Shape::Segment {
                a: viewport.world_to_screen(origin, entry.bus_point),
                b: viewport.world_to_screen(origin, entry.wire_point),
                radius: WIRE_PICK_TOLERANCE,
            },
            extra: PickExtra::None,
        });
    }

    for (index, ss) in editor.sheet_symbols.iter().enumerate().rev() {
        let rect = Rect::from_two_pos(
            viewport.world_to_screen(origin, ss.pos + ss.body_min),
            viewport.world_to_screen(origin, ss.pos + ss.body_max),
        );
        out.push(Pickable {
            kind: PickKind::SheetSymbol,
            index,
            shape: Shape::Rect(rect.expand(2.0)),
            extra: PickExtra::None,
        });
    }

    for (index, port) in editor.hier_ports.iter().enumerate().rev() {
        let p = viewport.world_to_screen(origin, port.pos);
        out.push(Pickable {
            kind: PickKind::HierPort,
            index,
            shape: Shape::Rect(Rect::from_center_size(p, Vec2::new(64.0, 32.0))),
            extra: PickExtra::None,
        });
    }

    for (index, nc) in editor.no_connects.iter().enumerate() {
        out.push(Pickable {
            kind: PickKind::NoConnect,
            index,
            shape: Shape::Circle {
                center: viewport.world_to_screen(origin, nc.pos),
                radius: 10.0,
            },
            extra: PickExtra::None,
        });
    }

    for (index, text) in editor.text_items.iter().enumerate() {
        out.push(Pickable {
            kind: PickKind::TextItem,
            index,
            shape: Shape::Rect(text_pick_rect(text, viewport, origin)),
            extra: PickExtra::None,
        });
    }

    for (index, m) in editor.erc_markers.iter().enumerate() {
        let p = viewport.world_to_screen(origin, m.position);
        out.push(Pickable {
            kind: PickKind::ErcMarker,
            index,
            shape: Shape::Rect(Rect::from_center_size(p, Vec2::new(24.0, 24.0))),
            extra: PickExtra::None,
        });
    }

    for (index, pwr) in editor.power_symbols.iter().enumerate() {
        let anchor = viewport.world_to_screen(origin, pwr.pos);
        out.push(Pickable {
            kind: PickKind::PowerSymbol,
            index,
            shape: Shape::Rect(power_symbol_hit_rect(anchor, &pwr.name)),
            extra: PickExtra::None,
        });
    }

    #[cfg(any(test, feature = "test-support"))]
    {
        let excluded = EXCLUDE_KIND_FOR_TEST.with(|cell| cell.get());
        out.retain(|p| Some(p.kind) != excluded);
    }

    out
}

/// The first pickable, scanning `priority` in order and each matching kind
/// in enumeration order, whose shape contains `pointer`. This is every
/// former `pick_*` call site's actual contract: one kind (a 1-element
/// priority slice) or a short explicit priority chain (the old nested
/// `if let ... else if let ...` in `interaction.rs`'s click dispatch, now
/// one array instead of 13 scattered calls).
/// Kinds whose pre-M2 `pick_*` function picked the CLOSEST candidate among
/// several overlapping matches, not the first in array order:
/// `pick_wire_segment`, `pick_bus_path`, `pick_bus_entry`. Every other kind's
/// original function (`pick_net_label`, `pick_junction`, `pick_no_connect`,
/// `pick_power_symbol`, `pick_sheet_symbol`, `pick_hier_port`,
/// `pick_text_item`, `pick_erc_marker`, plus symbol/pin picking in
/// `hover_at`) returned the first match — those pick lists are sparse point
/// targets where overlap is rare and array order (placement order) is a fine
/// tie-break. Line-shaped Wire/BusPath/BusEntry pick zones commonly overlap
/// (parallel or crossing copper within the shared pick tolerance), where
/// "whichever was drawn first" is a surprising, review-caught regression
/// (tokito#504 M2 review round) — `first_hit_in_order` must reproduce
/// closest-within-kind exactly for these three.
const CLOSEST_WINS_KINDS: [PickKind; 3] = [PickKind::Wire, PickKind::BusPath, PickKind::BusEntry];

pub fn first_hit_in_order<'a>(
    pointer: Pos2,
    list: &'a [Pickable],
    priority: &[PickKind],
) -> Option<&'a Pickable> {
    for kind in priority {
        let hit = if CLOSEST_WINS_KINDS.contains(kind) {
            closest_hit(pointer, list, *kind)
        } else {
            list.iter().find(|p| p.kind == *kind && p.hits(pointer))
        };
        if hit.is_some() {
            return hit;
        }
    }
    None
}

/// The closest pickable of `kind` whose shape contains `pointer` —
/// `hover_at`'s and the wire tool's "which pin is the cursor over" semantics
/// (best-by-distance, never "first pin in array order"), and — via
/// `first_hit_in_order` — every `CLOSEST_WINS_KINDS` kind too.
pub fn closest_hit(pointer: Pos2, list: &[Pickable], kind: PickKind) -> Option<&Pickable> {
    list.iter()
        .filter(|p| p.kind == kind && p.hits(pointer))
        .min_by(|a, b| {
            a.shape
                .distance(pointer)
                .total_cmp(&b.shape.distance(pointer))
        })
}

pub struct HoverState {
    /// Stable ID of the hovered symbol.
    pub symbol: Option<uuid::Uuid>,
    /// Correctly computed (see `hover_at` below) but no production consumer
    /// reads it yet — no hover tooltip or status-bar readout exists. Product
    /// gap, not dead code: tracked at #687. Do not delete; see the #504 M2
    /// review note at `input_harness.rs` near `PickKind::Pin` for why no
    /// fixture was added either.
    #[allow(dead_code)]
    pub pin: Option<PinEndpoint>,
}

/// Hovered symbol (by containing rect) and pin (closest within radius,
/// preferring one that belongs to the hovered symbol, matching the pre-M2
/// two-pass behavior exactly).
pub fn hover_at(
    pointer: Pos2,
    canvas_rect: Rect,
    list: &[Pickable],
    editor: &SchematicEditor,
) -> HoverState {
    if !canvas_rect.contains(pointer) {
        return HoverState {
            symbol: None,
            pin: None,
        };
    }

    let containing_symbol = list
        .iter()
        .find(|p| p.kind == PickKind::Symbol && p.hits(pointer))
        .map(|p| p.index);

    let closest_pin = closest_hit(pointer, list, PickKind::Pin);
    let pin_endpoint = |p: &Pickable| match &p.extra {
        PickExtra::Pin(ep) => Some(ep.clone()),
        _ => None,
    };

    if let Some(sym_index) = containing_symbol {
        // Prefer a pin that belongs to the hovered symbol (matches the old
        // per-symbol `pick_pin_on_symbol` scan before falling back to any
        // pin), otherwise still report the symbol as hovered.
        if let Some(pin) = list
            .iter()
            .filter(|p| p.kind == PickKind::Pin && p.index == sym_index && p.hits(pointer))
            .min_by(|a, b| {
                a.shape
                    .distance(pointer)
                    .total_cmp(&b.shape.distance(pointer))
            })
            .and_then(pin_endpoint)
        {
            return HoverState {
                symbol: Some(editor.symbols[sym_index].uid),
                pin: Some(pin),
            };
        }
        return HoverState {
            symbol: Some(editor.symbols[sym_index].uid),
            pin: None,
        };
    }

    if let Some(hit) = closest_pin {
        return HoverState {
            symbol: Some(editor.symbols[hit.index].uid),
            pin: pin_endpoint(hit),
        };
    }

    HoverState {
        symbol: None,
        pin: None,
    }
}

// --- Low-level geometric primitives kept standalone ---
//
// Three of the original 13 functions — `pick_wire_segment`, `pick_junction`,
// `pick_pin_on_symbol` — stay as plain functions rather than folding into
// `enumerate_pickables`/`Pickable`. They are not part of the duplicated
// object-SELECTION dispatch this issue targets: `wire_tool.rs`'s `WireSnap`
// (the click-routed wire tool's OWN already-unified, already-prioritized
// snap chain — pin / sheet-pin / port / bus-entry / named-terminal /
// junction / wire-interior) uses them to build its
// candidates, and `state.rs` has one direct wire-segment lookup. Folding
// those into `Pickable` would mean threading a `Vec<Pickable>` through
// `wire_tool.rs`'s free functions (which take raw slices, not
// `&SchematicEditor`) for a system that was never one of the 13 duplicated
// paths — out of this step's scope. The hit-test math itself is unchanged
// (same tolerances, same `crate::layout::dist_point_to_segment_px`/distance checks
// `Shape` uses above).

pub fn pick_wire_segment(
    pointer: Pos2,
    origin: Pos2,
    viewport: &Viewport,
    segments: &[WireSegment],
    threshold: f32,
) -> Option<usize> {
    let mut best: Option<(usize, f32)> = None;
    for (i, seg) in segments.iter().enumerate() {
        let a = viewport.world_to_screen(origin, seg.start);
        let b = viewport.world_to_screen(origin, seg.end);
        let d = crate::layout::dist_point_to_segment_px(pointer, a, b);
        if d < threshold && best.as_ref().map(|(_, bd)| d < *bd).unwrap_or(true) {
            best = Some((i, d));
        }
    }
    best.map(|(i, _)| i)
}

pub fn pick_junction(
    pointer: Pos2,
    origin: Pos2,
    viewport: &Viewport,
    junctions: &[Junction],
) -> Option<usize> {
    for (i, j) in junctions.iter().enumerate() {
        let p = viewport.world_to_screen(origin, j.pos);
        if p.distance(pointer) <= 10.0 {
            return Some(i);
        }
    }
    None
}

pub fn pick_pin_on_symbol(
    pointer: Pos2,
    origin: Pos2,
    viewport: &Viewport,
    sym: &Sym,
    segments: &[WireSegment],
) -> Option<PinEndpoint> {
    let mut best: Option<(PinEndpoint, f32)> = None;
    let mut any_resolved = false;
    for pin_name in display_pins_for_symbol(sym, segments) {
        // A pin whose geometry is unknown is not pickable (tokito#667):
        // falling back to a shared point here would make the pick
        // ambiguous between it and every other unknown-geometry pin
        // coincident there.
        let Some(pin_world) = crate::layout::canvas::try_symbol_pin_world(sym, &pin_name) else {
            continue;
        };
        any_resolved = true;
        let pin_screen = viewport.world_to_screen(origin, pin_world);
        let d = pin_screen.distance(pointer);
        if d <= PIN_HIT_RADIUS && best.as_ref().map(|(_, bd)| d < *bd).unwrap_or(true) {
            best = Some((PinEndpoint::of(sym, pin_name), d));
        }
    }
    if !any_resolved {
        // `display_pins_for_symbol` (== `for_each_display_pin_name`) reads
        // straight off the RAW `sym.pin_layout` whenever it's non-empty,
        // with no corruption check — it's the shared enumeration authority
        // `render.rs` also consumes, pinned by
        // `for_each_display_pin_name_follows_precedence_pin_layout_then_pins_then_fallback`,
        // and changing IT to follow repair was tried and rejected: that
        // test's own "pin_layout wins over pins" fixture already trips
        // `pin_layout_needs_repair` (verified), so making the shared
        // function repair-aware would silently change its pinned output.
        // `try_symbol_pin_world` resolves against `effective_pin_layout`,
        // which — when `pin_layout_needs_repair` fires (a stale layout left
        // behind by a catalog re-enrichment that changed `sym.pins` without
        // it, tokito#667) — substitutes `placeholder_pin_layout(&sym.pins)`,
        // keyed EXACTLY by the symbol's CURRENT declared pins. So "every
        // enumerated candidate had unknown geometry" can only happen when
        // none of them are in `sym.pins` either, i.e. the raw layout is
        // pure stale cruft: every one of `sym.pins`' own names is
        // guaranteed to resolve against that same placeholder. Retrying
        // with `sym.pins` directly — scoped to picking only, not the
        // shared enumeration authority — recovers the symbol's real pins
        // as pickable instead of leaving it with none at all.
        for pin_name in &sym.pins {
            let Some(pin_world) = crate::layout::canvas::try_symbol_pin_world(sym, pin_name) else {
                continue;
            };
            let pin_screen = viewport.world_to_screen(origin, pin_world);
            let d = pin_screen.distance(pointer);
            if d <= PIN_HIT_RADIUS && best.as_ref().map(|(_, bd)| d < *bd).unwrap_or(true) {
                best = Some((PinEndpoint::of(sym, pin_name.clone()), d));
            }
        }
    }
    best.map(|(pin, _)| pin)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::MirrorMode;
    use std::collections::{BTreeMap, HashMap};
    use uuid::Uuid;

    #[test]
    fn power_symbol_hit_rect_tracks_ground_and_supply_geometry() {
        let anchor = Pos2::ZERO;
        assert!(power_symbol_hit_rect(anchor, "GND").contains(Pos2::new(0.0, 18.0)));
        assert!(!power_symbol_hit_rect(anchor, "GND").contains(Pos2::new(0.0, -42.0)));

        assert!(power_symbol_hit_rect(anchor, "VCC").contains(Pos2::new(0.0, -18.0)));
        assert!(!power_symbol_hit_rect(anchor, "VCC").contains(Pos2::new(0.0, 42.0)));
    }

    // tokito#667: `pin_layout` non-empty-but-stale (referencing pin keys the
    // symbol no longer has, e.g. left behind by a late catalog enrichment
    // that overwrote `sym.pins` without touching `pin_layout`) is exactly
    // the state `pin_layout_needs_repair` flags as corrupt — but
    // `display_pins_for_symbol`/`for_each_display_pin_name` still enumerate
    // names straight off the RAW (stale) `pin_layout`, not the repaired
    // effective one. Every one of those stale names then has unknown
    // geometry (`symbol_pin_local_offset` returns `None`), and used to fall
    // through `symbol_pin_world`'s shared fallback point — two DIFFERENT
    // stale pin identities ("K" and "A", neither of which is even in
    // `sym.pins` any more) both registering as pickable at the exact same
    // screen coordinate. A click there must not resolve to an arbitrary
    // one of them.
    #[test]
    fn pick_pin_on_symbol_recovers_real_pins_when_layout_is_stale() {
        let sym = Sym {
            uid: Uuid::new_v4(),
            ref_des: "D1".into(),
            part_id: None,
            pos: Pos2::new(0.0, 0.0),
            rotation_deg: 0.0,
            mirror: MirrorMode::None,
            // Catalog enrichment moved this part onto pins "1"/"2" ...
            pins: vec!["1".into(), "2".into()],
            footprint_ref: None,
            symbol_id: Some("Device:R".into()),
            // ... but `pin_layout` is stale, still keyed by the old "K"/"A"
            // names — non-empty, so `for_each_display_pin_name` reads it
            // as-is, and corrupt per `pin_layout_needs_repair` (neither "1"
            // nor "2" appears in it), so `effective_pin_layout` substitutes
            // a placeholder keyed by the CURRENT `pins` list instead. "K"
            // and "A" are in neither the raw layout's matching keys nor the
            // placeholder — genuinely unknown geometry.
            pin_layout: vec![("K".into(), -40.0, 0.0), ("A".into(), 40.0, 0.0)],
            pin_electrical: HashMap::new(),
            value: "R".into(),
            fields: BTreeMap::new(),
        };
        assert!(
            crate::layout::canvas::pin_layout_needs_repair(&sym),
            "fixture setup: stale pin_layout must read as needing repair"
        );
        assert_eq!(
            crate::layout::canvas::symbol_pin_local_offset(&sym, "K"),
            None,
            "fixture setup: 'K' has no resolvable geometry"
        );
        assert_eq!(
            crate::layout::canvas::symbol_pin_local_offset(&sym, "A"),
            None,
            "fixture setup: 'A' has no resolvable geometry"
        );

        let viewport = Viewport {
            pan: Vec2::ZERO,
            zoom: 1.0,
        };
        let origin = Pos2::ZERO;
        // The old shared-fallback point both "K" and "A" collapsed onto.
        let fallback_world = sym.pos
            + crate::layout::canvas::sym_offset_to_world(
                Vec2::new(-crate::layout::canvas::pin_pitch_world(), 0.0),
                sym.rotation_deg,
                sym.mirror,
            );
        let pointer = viewport.world_to_screen(origin, fallback_world);

        // "K" and "A" are genuinely unpickable (verified above), but the
        // symbol's REAL current pins ("1"/"2") must not become collateral
        // damage: this must resolve to one of them, deterministically, and
        // never to an arbitrary stale ghost name that isn't even declared
        // on the symbol any more (tokito#667 follow-up — a fix that only
        // suppressed the stale names left the symbol with ZERO pickable
        // pins, which is exactly as unusable as the original ambiguous-pick
        // bug, just failing in the opposite direction).
        let picked = pick_pin_on_symbol(pointer, origin, &viewport, &sym, &[]);
        assert_eq!(
            picked,
            Some(PinEndpoint::of(&sym, "1")),
            "must recover the symbol's real pin '1' — whose placeholder \
             geometry lands exactly on the old shared-fallback point — \
             instead of leaving the symbol with no pickable pins at all"
        );
    }

    // Same recovery, exercised through the general click/drag pick list
    // (`enumerate_pickables`, what `interaction.rs` actually dispatches
    // clicks through) rather than the wire-anchor-specific
    // `pick_pin_on_symbol` — tokito#667: the two independently maintain the
    // same enumeration-then-resolve pattern (module doc comment above), so
    // both needed the same fix.
    #[test]
    fn enumerate_pickables_recovers_real_pins_when_layout_is_stale() {
        let sym = Sym {
            uid: Uuid::new_v4(),
            ref_des: "D1".into(),
            part_id: None,
            pos: Pos2::new(0.0, 0.0),
            rotation_deg: 0.0,
            mirror: MirrorMode::None,
            pins: vec!["1".into(), "2".into()],
            footprint_ref: None,
            symbol_id: Some("Device:R".into()),
            pin_layout: vec![("K".into(), -40.0, 0.0), ("A".into(), 40.0, 0.0)],
            pin_electrical: HashMap::new(),
            value: "R".into(),
            fields: BTreeMap::new(),
        };
        let editor = SchematicEditor {
            symbols: vec![sym],
            ..SchematicEditor::default()
        };
        let origin = Pos2::ZERO;
        let viewport = Viewport {
            pan: Vec2::ZERO,
            zoom: 1.0,
        };

        let pickables = enumerate_pickables(&editor, origin, &viewport);
        let pin_names: Vec<&str> = pickables
            .iter()
            .filter(|p| p.kind == PickKind::Pin)
            .map(|p| match &p.extra {
                PickExtra::Pin(ep) => ep.pin_name.as_str(),
                _ => unreachable!("PickKind::Pin always carries PickExtra::Pin"),
            })
            .collect();

        assert_eq!(
            pin_names.len(),
            2,
            "both of the symbol's real pins must be pickable, not zero \
             (tokito#667): got {pin_names:?}"
        );
        assert!(
            pin_names.contains(&"1") && pin_names.contains(&"2"),
            "recovered pins must be the symbol's REAL current pins, not \
             the stale 'K'/'A' names nothing can resolve: got {pin_names:?}"
        );
    }
}
