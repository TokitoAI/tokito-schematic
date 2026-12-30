//! Live schematic connectivity: projects core's `ConnectivitySnapshot` — the
//! sole connectivity authority (tokito#504 M2) — onto the native canvas
//! (wire segment net id/name display fields + junction dots).
//!
//! Before M2 this module ran its own second union-find engine
//! (`crate::connectivity`, deleted) fed by raw projection geometry, entirely
//! independent of `crate::core::ConnectivitySnapshot`. That engine
//! connected on positional coincidence (`POINT_QUANTUM` proximity), which is
//! exactly what plan §2 invariant 4 bans ("geometry MUST NEVER decide
//! topology"). `refresh_connectivity` now takes the caller's already-built
//! `&ConnectivitySnapshot` (`EditorCore::connectivity()`, rebuilt from the
//! canonical core document on every commit/undo/redo — see
//! `core_runtime::rebuild_derived`) and only *projects* it onto the native
//! `WireSegment`/pin-name shapes the rest of the editor consumes. No net
//! grouping happens in this file anymore.

use crate::core::{Command, ConnectivitySnapshot, CoreDocument, SheetId, WireEdgeId};
use crate::layout::canvas::{Junction, Sym, WireSegment};

/// Flattened core connectivity, in the shapes the native editor's
/// selection/ERC/UI code consumes: `(ref_des, pin_name) -> net id` and
/// `net id -> display name`.
pub struct ConnectivityProjection {
    pub pin_net: std::collections::HashMap<(String, String), uuid::Uuid>,
    pub net_names: std::collections::HashMap<uuid::Uuid, String>,
}

/// Project core's junction inference and core's net graph onto the canvas.
///
/// Connectivity refreshes must not create new pin ownership (plan §2.4):
/// wire endpoints conduct through the anchors they already carry, never
/// through positional proximity to a pin.
///
/// **And they must not move copper** (tokito#667 Phase 2). Until Phase 2 the
/// first statement of this function was
/// `canvas::sync_anchored_wire_endpoints`, which teleported every
/// pin-anchored endpoint onto its pin's current *projected* position with no
/// reroute — on every commit, undo, redo, sheet switch and design load. A
/// refresh is a projection of the canonical document, and the canonical
/// document already places every anchored endpoint exactly on its pin (core
/// validation rejects an `AnchorPositionMismatch`), so there was nothing
/// legitimate for the write to do. What it actually did was re-apply the
/// damage core had just refused: `commit_projection` rejected the diagonal
/// segment, `restore_projection_from_core` re-projected the good geometry,
/// and this refresh dragged the endpoint straight back off the grid. That is
/// the loop that made the corruption self-sustaining.
///
/// The same condition is still *detected* — `report_anchored_geometry_drift`
/// logs every endpoint that has drifted off its pin and every segment left
/// non-orthogonal — it is simply no longer "repaired" by a blind teleport.
/// Geometry changes belong to a gesture, which reroutes them through core.
///
/// Junction *dots* are inferred by core's `infer_junctions` (tokito#503):
/// `core_document`/`sheet` identify the last core-committed geometry for the
/// active sheet; only `AddJunction` results are applied here (add-only —
/// stale-dot culling is a commit-time-only concern already handled wherever
/// `core_document` was produced).
pub fn refresh_connectivity(
    symbols: &[Sym],
    segments: &mut [WireSegment],
    junctions: &mut Vec<Junction>,
    core_document: &CoreDocument,
    connectivity: &ConnectivitySnapshot,
    sheet: &SheetId,
) -> ConnectivityProjection {
    let _drift = crate::layout::canvas::report_anchored_geometry_drift(segments, symbols);
    ensure_junctions_from_core(core_document, sheet, junctions);
    apply_connectivity_projection(symbols, segments, connectivity, sheet)
}

/// Add a projection `Junction` dot for every `AddJunction` core's real
/// `infer_junctions` reports for `sheet`, skipping any point already carrying
/// a dot. `RemoveJunction` results are intentionally ignored — see the
/// doc comment on `refresh_connectivity`.
fn ensure_junctions_from_core(
    document: &CoreDocument,
    sheet: &SheetId,
    junctions: &mut Vec<Junction>,
) {
    for command in crate::core::infer_junctions(document, sheet) {
        let Command::AddJunction { junction, .. } = command else {
            continue;
        };
        let pos = egui::Pos2::new(junction.position.x as f32, junction.position.y as f32);
        if !junctions.iter().any(|j| j.pos.distance(pos) <= 0.5) {
            junctions.push(Junction::at(pos));
        }
    }
}

/// Project `connectivity` (already built from the canonical core document —
/// callers own the rebuild) onto `segments`' display `net_id`/`net` fields
/// (matched by `WireSegment.id` == core `WireEdgeId`, P2a) and into the flat
/// `(ref_des, pin_name) -> net id` / `net id -> name` maps the rest of the
/// editor reads.
///
/// A segment whose id has no entry in `connectivity.edge_nets` is geometry
/// the last core commit does not know about yet (e.g. a freshly-pushed,
/// not-yet-committed projection edge); its existing `net_id`/`net` are left
/// untouched rather than invented here — those fields are cosmetic display
/// state, never topology (plan §2.4), and the next commit will populate them
/// for real.
fn apply_connectivity_projection(
    symbols: &[Sym],
    segments: &mut [WireSegment],
    connectivity: &ConnectivitySnapshot,
    sheet: &SheetId,
) -> ConnectivityProjection {
    for seg in segments.iter_mut() {
        let edge = WireEdgeId::new(seg.id);
        if let Some(net_id) = connectivity.edge_nets.get(&(sheet.clone(), edge)) {
            seg.net_id = net_id.into_uuid();
            seg.net = connectivity
                .nets
                .get(net_id)
                .and_then(|resolved| resolved.name.clone())
                .unwrap_or_else(|| "NET".to_string());
        }
    }
    let (pin_net, net_names) = pin_and_net_names(symbols, connectivity);
    ConnectivityProjection { pin_net, net_names }
}

/// `(ref_des, pin_name) -> net id` / `net id -> name`, straight from core's
/// `ConnectivitySnapshot`. Shared by `apply_connectivity_projection` above
/// and `SchematicEditor::apply_core_connectivity_projection` (the
/// post-reload-from-core path) so there is exactly one place that flattens
/// core's `PinIdentity`-keyed maps into the editor's ref_des/pin-name shape.
pub fn pin_and_net_names(
    symbols: &[Sym],
    connectivity: &ConnectivitySnapshot,
) -> (
    std::collections::HashMap<(String, String), uuid::Uuid>,
    std::collections::HashMap<uuid::Uuid, String>,
) {
    let mut pin_net = std::collections::HashMap::new();
    for (pin, net_id) in &connectivity.pin_nets {
        let Some(symbol) = symbols.iter().find(|s| s.uid == pin.symbol.into_uuid()) else {
            continue;
        };
        pin_net.insert(
            (symbol.ref_des.clone(), pin.key.0.clone()),
            net_id.into_uuid(),
        );
    }
    let mut net_names = std::collections::HashMap::new();
    for (id, net) in &connectivity.nets {
        if let Some(name) = net.name.as_ref() {
            net_names.insert(id.into_uuid(), name.clone());
        }
    }
    (pin_net, net_names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::editor::state::SchematicEditor;
    use crate::layout::canvas::PinEndpoint;
    use egui::Pos2;

    fn one_pin_sym(ref_des: &str, pos: Pos2) -> Sym {
        Sym {
            uid: uuid::Uuid::new_v4(),
            ref_des: ref_des.into(),
            part_id: None,
            pos,
            rotation_deg: 0.0,
            mirror: crate::models::MirrorMode::None,
            pins: vec!["1".into()],
            footprint_ref: None,
            symbol_id: None,
            pin_layout: vec![("1".into(), 0.0, 0.0)],
            pin_electrical: std::collections::HashMap::new(),
            value: String::new(),
            fields: Default::default(),
        }
    }

    /// Replaces the pre-M2 `graph_unifies_touching_segments_by_net_id`, which
    /// proved the OLD engine's positional union-find directly (its own
    /// `DisjointSet` fed by raw `WireSegment` positions, independent of core).
    /// This test proves the real replacement: two separately-drawn wires that
    /// share a PIN anchor end up on the one net *core* computes, and
    /// `refresh_connectivity`'s projection carries that net id onto both
    /// segments and into `pin_net`/`net_names`. (Two wires simply touching at
    /// an unanchored endpoint still unify too — v2 import gives every
    /// unanchored endpoint a `Free` node id deterministically derived from
    /// its exact position, so same position still means same anchor; what
    /// core actually forbids is unifying on an *interior* crossing with no
    /// declared split/junction, already covered by
    /// `regression_fixtures::t_connection_gets_a_junction_but_pure_crossing_does_not`.)
    #[test]
    fn pin_anchored_segments_share_core_net_id_and_name() {
        let mut editor = SchematicEditor {
            symbols: vec![
                one_pin_sym("R1", Pos2::new(0.0, 0.0)),
                one_pin_sym("R2", Pos2::new(200.0, 0.0)),
                one_pin_sym("R3", Pos2::new(400.0, 0.0)),
            ],
            ..SchematicEditor::default()
        };
        let r1 = PinEndpoint::of(&editor.symbols[0], "1");
        let r2 = PinEndpoint::of(&editor.symbols[1], "1");
        let r3 = PinEndpoint::of(&editor.symbols[2], "1");
        editor.push_wire_between(r1, r2.clone(), "N1".into());
        editor.push_wire_between(r2, r3, "N1".into());
        assert!(editor.commit_projection());

        assert_eq!(editor.wire_segments.len(), 2);
        assert_eq!(
            editor.wire_segments[0].net_id,
            editor.wire_segments[1].net_id
        );
        assert_eq!(
            editor
                .connectivity_pin_net
                .get(&("R1".to_string(), "1".to_string())),
            editor
                .connectivity_pin_net
                .get(&("R3".to_string(), "1".to_string())),
        );
    }

    // §2.4 regression: a refresh must never mint pin anchors from positional
    // coincidence — a wire endpoint sitting exactly on a pin stays unanchored
    // unless a deliberate edit anchored it.
    #[test]
    fn refresh_never_creates_pin_anchors_from_coincidence() {
        let symbols = vec![Sym {
            uid: uuid::Uuid::new_v4(),
            ref_des: "R1".into(),
            part_id: None,
            pos: Pos2::new(40.0, 0.0),
            rotation_deg: 0.0,
            mirror: crate::models::MirrorMode::None,
            pins: vec!["1".into()],
            footprint_ref: None,
            symbol_id: None,
            pin_layout: vec![("1".into(), 0.0, 0.0)],
            pin_electrical: std::collections::HashMap::new(),
            value: String::new(),
            fields: Default::default(),
        }];
        let mut segs = vec![WireSegment::new(
            Pos2::new(0.0, 0.0),
            Pos2::new(40.0, 0.0),
            "N",
        )];

        let doc = CoreDocument::default();
        let sheet = SheetId::new("test-sheet");
        let connectivity = ConnectivitySnapshot::build(&doc);
        refresh_connectivity(
            &symbols,
            &mut segs,
            &mut vec![],
            &doc,
            &connectivity,
            &sheet,
        );

        assert!(segs[0].start_pin.is_none());
        assert!(segs[0].end_pin.is_none());
    }
}
