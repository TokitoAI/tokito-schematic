//! Remote-landing tests: abandoning what the hand holds.

use crate::layout::canvas::{BusEntryProj, HierPortProj};
use crate::models::{PinOrientation, PortDirection};
use egui::{pos2, vec2};
use uuid::Uuid;

use super::*;
use crate::engine::editor::state::AnnotationDragTarget;
use crate::engine::editor::CanvasTool;

/// Two editors in step, A's holding one of everything a gesture can hold.
fn rig() -> (Server, Vec<Client>) {
    let (mut server, mut clients) = pair();
    let a = &mut clients[0].editor;
    assert!(add_sheet(a));
    a.restore_projection_from_core();
    let child = a.core.document().sheet_order.last().unwrap().to_string();
    assert!(a.place_sheet_symbol(&child, pos2(4000.0, 4000.0)));
    a.hier_ports.push(HierPortProj {
        id: Uuid::new_v4(),
        name: "PORT".into(),
        direction: PortDirection::Input,
        pos: pos2(5000.0, 4000.0),
        orientation: PinOrientation::Left,
    });
    a.start_bus_chain(pos2(4000.0, 5000.0), "D[0..3]".into());
    a.append_bus_point(pos2(4800.0, 5000.0));
    assert!(a.finish_bus_chain());
    a.bus_entries.push(BusEntryProj {
        id: Uuid::new_v4(),
        bus: a.bus_paths[0].id,
        member: "D0".into(),
        bus_point: pos2(4200.0, 5000.0),
        wire_point: pos2(4280.0, 5080.0),
    });
    assert!(a.commit_projection());
    settle(&mut clients, &mut server);
    let a = &clients[0].editor;
    assert!(!a.sheet_symbols.is_empty() && !a.hier_ports.is_empty());
    assert!(!a.bus_entries.is_empty() && !a.power_symbols.is_empty());
    (server, clients)
}

/// `start` picks something up; a teammate's change waits; abandoning leaves
/// the design as it was and lets the change land.
fn abandoned(start: impl FnOnce(&mut SchematicEditor)) {
    let (mut server, mut clients) = rig();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    let a = &mut clients[0].editor;
    let document = a.core.document().clone();
    let view = canvas(a);
    let epoch = a.core.edit_epoch();

    start(a);
    assert!(a.interaction_in_progress());
    assert!(drag(&mut clients[1].editor.core, r2, 2));
    let r2_by_b = position(&clients[1].editor.core, r2);
    publish(&mut clients, &mut server, 1);

    let a = &mut clients[0].editor;
    assert!(a.core.remote_waiting(), "the change waits for the gesture");
    a.abandon_interaction();
    assert!(!a.interaction_in_progress());
    assert!(!a.core.has_pending_stage());
    assert_eq!(a.core.document(), &document);
    assert!(canvas(a).content_eq(&view), "the canvas");
    assert_eq!(a.core.edit_epoch(), epoch, "nothing was committed");
    assert!(land(a).is_some());
    assert_eq!(position(&a.core, r2), r2_by_b);
}

fn r1(editor: &SchematicEditor) -> Uuid {
    by_reference(&editor.core, "R1").into_uuid()
}

#[test]
fn a_wire_chain_is_abandoned() {
    abandoned(|a| {
        a.tool = CanvasTool::Wire;
        a.before_edit();
        a.start_wire_from_point(pos2(6000.0, 6000.0));
        assert!(a.append_wire_point(pos2(6400.0, 6000.0), String::new()));
    });
}

#[test]
fn a_bus_chain_is_abandoned() {
    abandoned(|a| {
        a.start_bus_chain(pos2(6000.0, 6000.0), "A[0..1]".into());
        a.append_bus_point(pos2(6400.0, 6000.0));
    });
}

#[test]
fn a_symbol_drag_is_abandoned() {
    abandoned(|a| {
        let uid = r1(a);
        assert!(a.begin_primary_symbol_drag(uid, &HashSet::from([uid])));
        a.move_primary_symbol_drag_by(vec2(80.0, 0.0));
    });
}

#[test]
fn a_segment_drag_is_abandoned() {
    abandoned(|a| {
        a.before_edit();
        a.dragging_segment = Some(0);
        a.wire_segments[0].start += vec2(80.0, 80.0);
        a.wire_segments[0].end += vec2(80.0, 80.0);
    });
}

#[test]
fn an_annotation_drag_is_abandoned() {
    abandoned(|a| {
        let target = AnnotationDragTarget::PowerSymbol(0);
        a.before_edit();
        a.prepare_annotation_move(target);
        a.dragging_annotation = Some(target);
        a.drag_annotation_by_delta(target, vec2(80.0, 80.0));
    });
}

#[test]
fn a_sheet_symbol_drag_is_abandoned() {
    abandoned(|a| {
        a.before_edit();
        a.dragging_sheet_symbol = Some(0);
        a.drag_sheet_symbol_by_delta(0, vec2(80.0, 80.0));
    });
}

#[test]
fn a_port_drag_is_abandoned() {
    abandoned(|a| {
        a.before_edit();
        a.dragging_hier_port = Some(0);
        a.drag_hier_port_by_delta(0, vec2(80.0, 80.0));
    });
}

#[test]
fn a_ripper_drag_is_abandoned() {
    abandoned(|a| {
        a.before_edit();
        a.dragging_ripper = Some(0);
        a.preview_ripper_drag(0, pos2(4600.0, 5000.0));
    });
}

#[test]
fn a_box_select_is_abandoned() {
    abandoned(|a| {
        a.box_select_start = Some(pos2(0.0, 0.0));
        a.box_select_current = Some(pos2(500.0, 500.0));
    });
}

/// A keyboard move that had to stage an unpublished part first: the stage
/// goes, and the draft with it.
#[test]
fn a_staged_keyboard_move_is_abandoned() {
    abandoned(|a| {
        let mut draft = a.symbols[0].clone();
        draft.uid = Uuid::from_u128(0xD1);
        draft.ref_des = "R99".into();
        draft.pos += vec2(6000.0, 6000.0);
        a.symbols.push(draft);
        let uid = r1(a);
        a.before_edit();
        a.prepare_wires_for_symbol_move(&HashSet::from([uid]));
        assert!(a.core.has_pending_stage(), "the draft was staged");
        for symbol in &mut a.symbols {
            if symbol.uid == uid {
                symbol.pos += vec2(80.0, 0.0);
            }
        }
    });
}

#[test]
fn a_pending_placement_is_dropped() {
    let (_server, mut clients) = pair();
    let a = &mut clients[0].editor;
    a.tool = CanvasTool::Power;
    a.place_sheet_symbol_child = Some("child".into());
    a.abandon_interaction();
    assert_eq!(a.tool, CanvasTool::Select);
    assert_eq!(a.place_sheet_symbol_child, None);
}
