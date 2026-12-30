//! Remote-landing tests: repairs.

use super::*;

/// The shrunk case of a failing interleaving. A drags a part, creating a
/// wire to the part B then deletes (with its wires); A's save marks the
/// design. At the next round A requeues its edits, lands B's delete, and
/// frees its new wire's dangling end there (a repair it holds). The server
/// refuses A's requeued transaction. The hold must end with the refusal: A's
/// next landing takes the server's document, its repair and its own edits
/// gone. The server drops A's ops on the deleted part.
#[test]
fn a_repair_held_for_my_refused_write_is_let_go() {
    use Step::*;
    run(&[
        Grab(0, 0),
        Delete(1, 6893017179581910840),
        Grab(0, 4),
        Move(1, 18010454771273277488),
        Move(0, 6179232945699774524),
        SaveMarked(0),
    ]);
}

/// Two clients, both caught up on the fixture.
/// Seed 304fe636: A deletes a part with its wires and saves, then undoes the
/// delete and saves again. B's move draws a new wire to that part's pin.
/// A's delete lands at B and frees the new wire's end (a repair B holds for
/// its unanswered write). A's undo lands, and then B's write of the wire
/// reaches the server, which stores it as sent: the part is back. B's
/// document still holds the repair, so the confirm must rebuild it: B takes
/// the wire as the server stored it.
#[test]
fn a_repair_lets_go_when_my_wire_is_kept_as_sent() {
    use Step::*;
    run(&[
        Delete(0, 16624628764171346628),
        Save(0),
        Send(0),
        Undo(0),
        Save(0),
        Move(1, 1661457918712614885),
        CatchUp(1),
        Send(0),
        CatchUp(1),
    ]);
}

#[test]
fn a_removed_part_stays_removed() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    assert!(drag(&mut clients[0].editor.core, r1, 1));
    publish(&mut clients, &mut server, 0);
    assert!(delete_symbol(&mut clients[1].editor.core, r1));
    publish(&mut clients, &mut server, 1);
    assert!(position(&clients[0].editor.core, r1).is_none());

    let a = &mut clients[0].editor.core;
    let step = press(a);
    let skipped = skipped_of(&step, r1).expect("R1 is skipped");
    assert_eq!(skipped.why, SkipWhy::Removed);
    assert_eq!(skipped.by, Some(account_of_b()));
    assert!(position(a, r1).is_none(), "R1 stays removed");
}

#[test]
fn a_refused_change_comes_back_to_the_servers_copy() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let value = |core: &EditorCore| {
        core.document()
            .sheets
            .values()
            .find_map(|s| s.symbols.get(&r1))
            .unwrap()
            .value
            .clone()
    };
    let before = value(&clients[0].editor.core);
    // The server's validators refuse this one ("A change wasn't added").
    server.refuse_value = Some("refused".into());
    assert!(set_value(&mut clients[0].editor.core, r1, "refused"));
    publish(&mut clients, &mut server, 0);
    assert_eq!(
        value(&clients[0].editor.core),
        before,
        "the refused change leaves the canvas"
    );
    assert!(clients[0].queue.is_empty());
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
}

#[test]
fn a_removed_item_has_its_last_place() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    assert!(drag(&mut clients[0].editor.core, r1, 1));
    publish(&mut clients, &mut server, 0);
    assert!(delete_symbol(&mut clients[1].editor.core, r1));
    publish(&mut clients, &mut server, 1);

    let outcome = clients[0].editor.undo().expect("a press");
    let skip = outcome
        .skipped
        .iter()
        .find(|skip| skip.item.canvas_id == Some(r1.into_uuid()))
        .expect("R1 is skipped");
    assert_eq!(skip.why, SkipWhy::Removed);
    assert!(skip.item.last_world.is_some());
    assert!(skip.item.sheet.is_some());
    assert_eq!(skip.item.label.as_deref(), Some("R1"));
}

#[test]
fn a_recreated_item_leaves_the_removed_map() {
    let mut editor = open(&fixture());
    let r1 = by_reference(&editor.core, "R1");
    let at = position(&editor.core, r1).unwrap();
    let r5 = place_like(
        &mut editor.core,
        r1,
        "R5",
        0x5555,
        Point::new(at.x + 6_000, at.y + 6_000),
    )
    .unwrap();
    let key = SchematicKey::Symbol(r5);
    let sheet = sheet_of(&editor.core, r5).unwrap();
    let before = editor.core.document().clone();
    let mut without = before.clone();
    without.sheets.get_mut(&sheet).unwrap().symbols.remove(&r5);
    let delete = crate::ops::diff(&before, &without, &Revs::new());
    editor.land_remote_for_test(delete, account_of_b());
    assert!(editor.core.removed_places().get(&key).is_some());

    let recreate = crate::ops::diff(&without, &before, &Revs::new());
    editor.land_remote_for_test(recreate, account_of_b());
    assert!(editor.core.removed_places().get(&key).is_none());
}

#[test]
fn the_removed_map_is_bounded() {
    use crate::engine::editor::undo_outcome::{ItemKind, ItemRef, RemovedPlaces};
    let item = ItemRef {
        canvas_id: None,
        kind: ItemKind::Part,
        label: None,
        sheet: None,
        last_world: Some([0.0; 4]),
    };
    let key = |n: u128| SchematicKey::Symbol(SymbolId::new(Uuid::from_u128(n)));
    let mut places = RemovedPlaces::default();
    for n in 0..=1024 {
        places.insert(key(n), item.clone());
    }
    assert!(places.get(&key(0)).is_none(), "the oldest is gone");
    assert!(places.get(&key(1)).is_some());
    assert!(places.get(&key(1024)).is_some());
}

/// ERC-free-end: a loose wire's end is listed, and the end a teammate's
/// delete frees is listed where the pin was: in the report, and as a canvas
/// warning.
#[test]
fn the_erc_lists_the_end_a_delete_landing_frees() {
    use crate::engine::editor::live_erc::{
        collect_erc_violations, free_wire_end_erc, refresh_live_erc_markers, ERC_FREE_WIRE_END,
    };
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let seed = 0xe7c0_0000_u128;
    assert!(wire_to(&mut clients[0].editor.core, r1, seed));
    let path = crate::core::WirePathId::new(Uuid::from_u128(seed));
    let pin = clients[0]
        .editor
        .core
        .document()
        .sheets
        .values()
        .find_map(|sheet| sheet.wire_paths.get(&path))
        .and_then(|wire| wire.edges.values().next())
        .map(|edge| edge.end.position)
        .unwrap();
    assert_eq!(
        Some(SheetId::new(clients[0].editor.active_sheet_id.clone())),
        sheet_of(&clients[0].editor.core, r1),
        "R1 is on the active sheet"
    );
    let pin_at = egui::Pos2::new(pin.x as f32, pin.y as f32);
    let loose_at = egui::Pos2::new((pin.x + 400) as f32, pin.y as f32);
    let listed_at = |editor: &SchematicEditor| -> Vec<egui::Pos2> {
        free_wire_end_erc(editor)
            .into_iter()
            .map(|(_, at)| at)
            .collect()
    };
    let before = listed_at(&clients[0].editor);
    assert!(before.contains(&loose_at), "the wire's loose end is listed");
    assert!(!before.contains(&pin_at), "its end on R1 is not free");
    clients[0].save();
    assert!(delete_symbol(&mut clients[1].editor.core, r1));
    publish_without_landing(&mut clients, &mut server, 1);
    land(&mut clients[0].editor).expect("the delete lands");

    let a = &mut clients[0].editor;
    let listed = free_wire_end_erc(a);
    let (violation, _) = listed
        .iter()
        .find(|(_, at)| *at == pin_at)
        .expect("the freed end is listed where the pin was");
    assert_eq!(violation.code, ERC_FREE_WIRE_END);
    assert!(matches!(
        violation.severity,
        crate::models::ErcSeverity::Warning
    ));
    assert!(
        collect_erc_violations(a)
            .iter()
            .any(|v| v.code == ERC_FREE_WIRE_END),
        "the report lists it"
    );
    let warned_at_pin = |editor: &SchematicEditor| {
        editor.erc_markers.iter().any(|marker| {
            marker.code == ERC_FREE_WIRE_END
                && marker.position == pin_at
                && marker.severity == "warning"
        })
    };
    assert!(
        warned_at_pin(a),
        "the landing itself puts a canvas warning where the pin was"
    );
    refresh_live_erc_markers(a);
    assert!(warned_at_pin(a), "a refresh keeps it");
    // Fixed: the loose wire goes, and its warnings go with it.
    let sheet = SheetId::new(a.active_sheet_id.clone());
    assert!(replace(&mut a.core, |doc| {
        let sheet = doc.sheets.get_mut(&sheet).unwrap();
        let wire = sheet.wire_paths.remove(&path).unwrap();
        for edge in wire.edges.values() {
            for end in [&edge.start, &edge.end] {
                if let crate::core::Anchor::Free(node) = &end.anchor {
                    sheet.nodes.remove(node);
                }
            }
        }
    }));
    a.restore_projection_from_core();
    assert!(
        !a.erc_markers
            .iter()
            .any(|marker| marker.code == ERC_FREE_WIRE_END
                && (marker.position == pin_at || marker.position == loose_at)),
        "a fixed end's marker is cleared"
    );
}

/// ERC-free-end: the whole-document report (apply and approval) lists a
/// loose wire end, with its sheet.
#[test]
fn the_document_erc_lists_a_loose_wire_end_with_its_sheet() {
    use crate::engine::editor::live_erc::{collect_document_erc, ERC_FREE_WIRE_END};
    let mut editor = open(&fixture());
    let r1 = by_reference(&editor.core, "R1");
    let count = |editor: &SchematicEditor| -> Vec<crate::models::ErcViolation> {
        collect_document_erc(&editor.core.export_v2().unwrap())
            .unwrap()
            .into_iter()
            .filter(|v| v.code == ERC_FREE_WIRE_END)
            .collect()
    };
    let before = count(&editor).len();
    assert!(wire_to(&mut editor.core, r1, 0xe7c1_0000));
    let after = count(&editor);
    assert_eq!(after.len(), before + 1, "the loose end is reported");
    assert!(after.iter().all(|v| v
        .detail
        .as_deref()
        .is_some_and(|detail| detail.starts_with("Sheet: "))));
}

/// ERC-free-end: the whole-document report finds a loose end on a sheet that
/// is not open, once, under that sheet's name.
#[test]
fn the_document_erc_lists_a_loose_end_on_an_inactive_sheet_once() {
    use crate::engine::editor::live_erc::{collect_document_erc, ERC_FREE_WIRE_END};
    use crate::models::{DocumentPoint, DocumentWireSegment, SchematicSheet};
    let free_ends = |document: &SchematicDocument| -> Vec<crate::models::ErcViolation> {
        collect_document_erc(document)
            .unwrap()
            .into_iter()
            .filter(|v| v.code == ERC_FREE_WIRE_END)
            .collect()
    };
    let mut document = fixture();
    let before = free_ends(&document).len();
    let mut power = SchematicSheet::default_root();
    power.id = "second".into();
    power.name = "Power".into();
    power.path = "/Power".into();
    document.sheets.push(power);
    document.wire_segments.push(DocumentWireSegment {
        id: Uuid::from_u128(0xe7c2_0000),
        sheet_id: "second".into(),
        start: DocumentPoint { x: 0.0, y: 0.0 },
        end: DocumentPoint { x: 400.0, y: 0.0 },
        net_name: None,
        net_id: None,
        start_pin: None,
        end_pin: None,
        start_hier: None,
        end_hier: None,
    });
    let listed = free_ends(&document);
    let on_power = listed
        .iter()
        .filter(|v| {
            v.detail
                .as_deref()
                .is_some_and(|detail| detail.starts_with("Sheet: Power (second)"))
        })
        .count();
    assert_eq!(
        on_power, 2,
        "both ends of the loose wire, under its own sheet"
    );
    assert_eq!(listed.len(), before + 2, "and no other sheet repeats them");
}

#[test]
fn a_remote_delete_ends_my_drag_with_put_back() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let before = position(&clients[0].editor.core, r1).unwrap();
    let a = &mut clients[0].editor;
    assert!(a.begin_primary_symbol_drag(r1.into_uuid(), &HashSet::from([r1.into_uuid()])));
    a.move_primary_symbol_drag_by(egui::vec2(40.0, 0.0));
    assert!(delete_symbol(&mut clients[1].editor.core, r1));
    publish(&mut clients, &mut server, 1);

    let a = &mut clients[0].editor;
    assert!(position(&a.core, r1).is_none(), "the delete landed");
    let crate::engine::editor::repairs::RepairEvent::RemovedWhile {
        item,
        verb,
        by,
        token,
        noted,
        ..
    } = only_removed_while(a)
    else {
        unreachable!()
    };
    assert_eq!(verb, crate::engine::editor::repairs::DropVerb::Move);
    assert_eq!(item.label.as_deref(), Some("R1"));
    assert_eq!(item.canvas_id, Some(r1.into_uuid()));
    assert!(item.last_world.is_some());
    assert_eq!(by, Some(account_of_b()));
    assert_eq!(noted, None);
    assert!(a.can_put_back(&token));

    let undo_before = a.core.undo_len();
    a.put_back(&token).expect("it puts back");
    assert_eq!(
        position(&a.core, r1),
        Some(Point::new(before.x + 40, before.y)),
        "at the dragged position"
    );
    assert!(a.symbols.iter().any(|sym| sym.uid == r1.into_uuid()));
    assert_eq!(a.core.undo_len(), undo_before + 1, "one undoable edit");
    assert!(a.undo().is_some());
    assert!(position(&a.core, r1).is_none(), "undo removes it again");
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
}

#[test]
fn an_unrelated_own_confirm_keeps_the_repair_held() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    // A queues an unrelated edit first, then the wire to R1.
    assert!(set_value(&mut clients[0].editor.core, r2, "10k"));
    clients[0].save();
    let seed = 0x6e57_2000_u128;
    assert!(wire_to(&mut clients[0].editor.core, r1, seed));
    let path = crate::core::WirePathId::new(Uuid::from_u128(seed));
    clients[0].save();
    assert!(delete_symbol(&mut clients[1].editor.core, r1));
    publish_without_landing(&mut clients, &mut server, 1);
    let first = land(&mut clients[0].editor).expect("the delete lands");
    assert!(first.changed.contains(&SchematicKey::WirePath(path)));

    // Only the unrelated write is sent and confirmed: A's wire write is
    // still unanswered, so the repair stays held, and B's later delete of
    // the part A edited lands past it.
    clients[0].send(&mut server);
    for client in clients.iter_mut() {
        client.receive(&server);
    }
    assert!(delete_symbol(&mut clients[1].editor.core, r2));
    publish_without_landing(&mut clients, &mut server, 1);
    let nodes = nodes_of(&clients[0].editor.core, path);
    let second = land(&mut clients[0].editor).expect("the later delete lands");
    assert!(second.changed.contains(&SchematicKey::Symbol(r2)));
    assert!(
        position(&clients[0].editor.core, r2).is_none(),
        "R2 is gone"
    );
    assert!(
        !second.changed.contains(&SchematicKey::WirePath(path)),
        "the wire is not churned: {:?}",
        second.changed
    );
    assert!(
        !second.changed.iter().any(|key| nodes.contains(key)),
        "the free node is not churned: {:?}",
        second.changed
    );
}

/// The two notices one landing owes: R1 (held by my drag) and R2 (only
/// selected) are both gone.
fn assert_both_notices(a: &mut SchematicEditor, r1: SymbolId, r2: SymbolId) {
    use crate::engine::editor::repairs::RepairEvent;
    assert!(position(&a.core, r1).is_none());
    assert!(position(&a.core, r2).is_none());
    let events = a.take_repair_events();
    assert_eq!(events.len(), 2, "{events:?}");
    assert!(events.iter().any(|e| matches!(
        e,
        RepairEvent::RemovedWhile { item, .. } if item.canvas_id == Some(r1.into_uuid())
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        RepairEvent::Removed { item, by }
            if item.canvas_id == Some(r2.into_uuid()) && *by == Some(account_of_b())
    )));
}

/// E6b item 1: the notices are read against the selection as it was before
/// anything is cleared. R2 is only selected, R1 is the one I drag; both are
/// deleted by one landing.
#[test]
fn a_selected_part_removed_with_the_one_i_drag_is_reported_too() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    let a = &mut clients[0].editor;
    assert!(a.begin_primary_symbol_drag(r1.into_uuid(), &HashSet::from([r1.into_uuid()])));
    a.move_primary_symbol_drag_by(egui::vec2(40.0, 0.0));
    a.selected_syms.insert(r2.into_uuid());
    assert!(delete_symbol(&mut clients[1].editor.core, r1));
    assert!(delete_symbol(&mut clients[1].editor.core, r2));
    publish(&mut clients, &mut server, 1);
    assert_both_notices(&mut clients[0].editor, r1, r2);
}

/// The same, with the drag starting while the landing is being prepared.
#[test]
fn a_selected_part_removed_with_the_one_i_drag_is_reported_too_when_the_drag_starts_mid_landing() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    assert!(delete_symbol(&mut clients[1].editor.core, r1));
    assert!(delete_symbol(&mut clients[1].editor.core, r2));
    publish_without_landing(&mut clients, &mut server, 1);
    let landing = clients[0].editor.begin_remote_landing().unwrap();
    let mut prepared = std::thread::spawn(move || landing.prepare())
        .join()
        .unwrap();
    let a = &mut clients[0].editor;
    assert!(a.begin_primary_symbol_drag(r1.into_uuid(), &HashSet::from([r1.into_uuid()])));
    a.move_primary_symbol_drag_by(egui::vec2(40.0, 0.0));
    a.selected_syms.insert(r2.into_uuid());
    assert!(a.finish_remote_landing(&mut prepared).is_some());
    assert_both_notices(&mut clients[0].editor, r1, r2);
}

/// The selection snapshot is taken only when beginning ended a gesture: a
/// part deselected while an idle landing is prepared raises no notice.
#[test]
fn a_part_deselected_during_the_landing_raises_no_removed_notice() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    clients[0].editor.selected_syms.insert(r2.into_uuid());
    assert!(delete_symbol(&mut clients[1].editor.core, r2));
    publish_without_landing(&mut clients, &mut server, 1);
    let landing = clients[0].editor.begin_remote_landing().unwrap();
    let mut prepared = std::thread::spawn(move || landing.prepare())
        .join()
        .unwrap();
    let a = &mut clients[0].editor;
    a.selected_syms.clear();
    assert!(a.finish_remote_landing(&mut prepared).is_some());
    assert!(position(&a.core, r2).is_none(), "the delete landed");
    let events = a.take_repair_events();
    assert!(
        events.iter().all(|e| !matches!(
            e,
            crate::engine::editor::repairs::RepairEvent::Removed { .. }
                | crate::engine::editor::repairs::RepairEvent::RemovedWhile { .. }
        )),
        "no notice for a part no longer selected: {events:?}"
    );
}

#[test]
fn a_remote_delete_during_an_inspector_edit_keeps_the_edit_in_put_back() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let a = &mut clients[0].editor;
    a.selected_sym = Some(r1.into_uuid());
    a.selected_syms.insert(r1.into_uuid());
    a.before_edit();
    a.symbols
        .iter_mut()
        .find(|sym| sym.uid == r1.into_uuid())
        .expect("R1 is on the canvas")
        .value = "22k".into();
    assert!(delete_symbol(&mut clients[1].editor.core, r1));
    publish(&mut clients, &mut server, 1);

    let a = &mut clients[0].editor;
    assert!(position(&a.core, r1).is_none(), "the delete landed");
    let crate::engine::editor::repairs::RepairEvent::RemovedWhile { verb, token, .. } =
        only_removed_while(a)
    else {
        unreachable!()
    };
    assert_eq!(verb, crate::engine::editor::repairs::DropVerb::Edit);
    assert!(a.selected_sym.is_none());
    assert!(a.selected_syms.is_empty());
    a.put_back(&token).expect("it puts back");
    let sheet = sheet_of(&a.core, r1).expect("R1 is back");
    assert_eq!(
        a.core.document().sheets[&sheet].symbols[&r1]
            .value
            .as_deref(),
        Some("22k"),
        "with the edit"
    );
}

#[test]
fn put_back_during_a_drag_ends_the_drag_first() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    let r2_before = position(&clients[0].editor.core, r2).unwrap();
    let a = &mut clients[0].editor;
    assert!(a.begin_primary_symbol_drag(r1.into_uuid(), &HashSet::from([r1.into_uuid()])));
    a.move_primary_symbol_drag_by(egui::vec2(40.0, 0.0));
    assert!(delete_symbol(&mut clients[1].editor.core, r1));
    publish(&mut clients, &mut server, 1);
    let a = &mut clients[0].editor;
    let crate::engine::editor::repairs::RepairEvent::RemovedWhile { token, .. } =
        only_removed_while(a)
    else {
        unreachable!()
    };

    // A new drag, on another part, is in progress when the click comes.
    assert!(a.begin_primary_symbol_drag(r2.into_uuid(), &HashSet::from([r2.into_uuid()])));
    a.move_primary_symbol_drag_by(egui::vec2(40.0, 0.0));
    let undo_before = a.core.undo_len();
    a.put_back(&token).expect("it puts back");
    assert!(position(&a.core, r1).is_some(), "R1 is back");
    assert_eq!(a.core.undo_len(), undo_before + 1);
    assert!(!a.core.has_pending_stage());
    assert!(a.pending_edit_snapshot.is_none());
    assert_eq!(
        position(&a.core, r2),
        Some(r2_before),
        "the drag ended where it began"
    );
    assert!(a.undo().is_some());
    assert!(position(&a.core, r1).is_none(), "one undo removes only R1");
    assert_eq!(position(&a.core, r2), Some(r2_before));
}

#[test]
fn the_put_back_position_is_snapped() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let before = position(&clients[0].editor.core, r1).unwrap();
    let a = &mut clients[0].editor;
    a.snap_enabled = true;
    assert!(a.begin_primary_symbol_drag(r1.into_uuid(), &HashSet::from([r1.into_uuid()])));
    a.move_primary_symbol_drag_by(egui::vec2(37.0, 0.0));
    assert!(delete_symbol(&mut clients[1].editor.core, r1));
    publish(&mut clients, &mut server, 1);
    let a = &mut clients[0].editor;
    let crate::engine::editor::repairs::RepairEvent::RemovedWhile { token, .. } =
        only_removed_while(a)
    else {
        unreachable!()
    };
    a.put_back(&token).expect("it puts back");
    assert_eq!(
        position(&a.core, r1),
        Some(Point::new(before.x + 40, before.y)),
        "on the grid"
    );
}

/// E6b item 2: a token the document no longer takes is refused before input
/// ends, so an edit in progress stays in progress.
#[test]
fn a_gone_put_back_keeps_my_edit_in_progress() {
    use crate::engine::editor::repairs::{PutBackGone, PutBackToken};
    let (_server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    let seed = 0x6e57_2100_u128;
    assert!(wire_to(&mut clients[0].editor.core, r1, seed));
    let path = crate::core::WirePathId::new(Uuid::from_u128(seed));
    let (sheet, item) = clients[0]
        .editor
        .core
        .document()
        .sheets
        .iter()
        .find_map(|(sheet, content)| Some((sheet.clone(), content.wire_paths.get(&path)?.clone())))
        .expect("the wire");
    assert!(delete_symbol(&mut clients[0].editor.core, r1));
    let token = PutBackToken(
        vec![crate::ops::Op::Put {
            key: SchematicKey::WirePath(path),
            value: crate::ops::schematic::SchematicValue::WirePath(
                crate::ops::schematic::OnSheet { sheet, item },
            ),
            base_rev: None,
        }]
        .into(),
    );
    let a = &mut clients[0].editor;
    a.selected_sym = Some(r2.into_uuid());
    a.selected_syms.insert(r2.into_uuid());
    a.before_edit();
    a.symbols
        .iter_mut()
        .find(|sym| sym.uid == r2.into_uuid())
        .expect("R2 is on the canvas")
        .value = "47k".into();
    assert!(matches!(a.put_back(&token), Err(PutBackGone)));
    assert!(
        a.pending_edit_snapshot.is_some(),
        "the edit is still in progress"
    );
    assert_eq!(
        a.symbols
            .iter()
            .find(|sym| sym.uid == r2.into_uuid())
            .map(|sym| sym.value.as_str()),
        Some("47k")
    );
}

#[test]
fn put_back_twice_is_ok_and_an_invalid_token_is_gone() {
    use crate::engine::editor::repairs::{PutBackGone, PutBackToken};
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let a = &mut clients[0].editor;
    assert!(a.begin_primary_symbol_drag(r1.into_uuid(), &HashSet::from([r1.into_uuid()])));
    a.move_primary_symbol_drag_by(egui::vec2(40.0, 0.0));
    assert!(delete_symbol(&mut clients[1].editor.core, r1));
    publish(&mut clients, &mut server, 1);
    let a = &mut clients[0].editor;
    let crate::engine::editor::repairs::RepairEvent::RemovedWhile { token, .. } =
        only_removed_while(a)
    else {
        unreachable!()
    };

    a.put_back(&token).unwrap();
    let steps = a.core.undo_len();
    a.put_back(&token).expect("twice is fine");
    assert_eq!(a.core.undo_len(), steps, "the second adds no step");
    assert!(a.can_put_back(&token));

    // A token whose sheet is gone, and an empty one, cannot.
    let invalid = PutBackToken(
        token
            .0
            .iter()
            .cloned()
            .map(|op| match op {
                crate::ops::Op::Put {
                    key,
                    value: crate::ops::schematic::SchematicValue::Symbol(mut on),
                    base_rev,
                } => {
                    on.sheet = SheetId::new("no-such-sheet");
                    crate::ops::Op::Put {
                        key,
                        value: crate::ops::schematic::SchematicValue::Symbol(on),
                        base_rev,
                    }
                }
                other => other,
            })
            .collect::<Vec<_>>()
            .into(),
    );
    assert!(a.undo().is_some(), "take the symbol away again");
    assert!(position(&a.core, r1).is_none());
    let steps = a.core.undo_len();
    assert!(!a.can_put_back(&invalid));
    assert!(matches!(a.put_back(&invalid), Err(PutBackGone)));
    assert!(!a.can_put_back(&PutBackToken(Vec::new().into())));
    assert!(matches!(
        a.put_back(&PutBackToken(Vec::new().into())),
        Err(PutBackGone)
    ));
    assert_eq!(a.core.undo_len(), steps, "a refusal changes nothing");
    assert!(position(&a.core, r1).is_none());
}

#[test]
fn put_back_reports_applied_then_already_there() {
    use crate::engine::editor::repairs::PutBackDone;
    let (_server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let a = &mut clients[0].editor;
    assert!(a.begin_primary_symbol_drag(r1.into_uuid(), &HashSet::from([r1.into_uuid()])));
    a.move_primary_symbol_drag_by(egui::vec2(40.0, 0.0));
    assert!(a.land_remote_delete_for_test(&SchematicKey::Symbol(r1), account_of_b()));
    let crate::engine::editor::repairs::RepairEvent::RemovedWhile { token, .. } =
        only_removed_while(a)
    else {
        unreachable!()
    };

    let undo_before = a.core.undo_len();
    assert_eq!(a.put_back(&token).unwrap(), PutBackDone::Applied);
    assert_eq!(a.core.undo_len(), undo_before + 1);
    assert_eq!(a.put_back(&token).unwrap(), PutBackDone::AlreadyThere);
    assert_eq!(a.core.undo_len(), undo_before + 1, "nothing more applied");
}

/// E6b-2: B deletes R1; A's drag of it races, and the server drops A's move.
/// With `select`, R1 is also selected on A before A catches up.
fn drop_a_drag_of_r1(server: &mut Server, clients: &mut [Client], select: bool) -> SymbolId {
    let r1 = by_reference(&clients[0].editor.core, "R1");
    assert!(delete_symbol(&mut clients[1].editor.core, r1));
    clients[1].save();
    clients[1].send(server);
    assert!(drag(&mut clients[0].editor.core, r1, 1));
    clients[0].save();
    clients[0].send(server);
    if select {
        clients[0].editor.selected_syms.insert(r1.into_uuid());
        clients[0].editor.selected_sym = Some(r1.into_uuid());
    }
    clients[0].catch_up(server);
    r1
}

#[test]
fn a_dropped_note_becomes_removed_while_with_its_time() {
    use crate::engine::editor::repairs::{DropVerb, RepairEvent};
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    assert!(delete_symbol(&mut clients[1].editor.core, r1));
    clients[1].save();
    clients[1].send(&mut server);
    assert!(drag(&mut clients[0].editor.core, r1, 1));
    let dragged = position(&clients[0].editor.core, r1).unwrap();
    clients[0].save();
    clients[0].send(&mut server);
    clients[0].catch_up(&server);

    let entry = server.log.iter().find(|e| e.client == 0).unwrap();
    let notes = entry.notes.clone().expect("a note for A's entry");
    assert!(!notes.dropped.is_empty(), "the server dropped A's move");
    let a = &mut clients[0].editor;
    let events = a.take_repair_events();
    assert_eq!(events.len(), 3, "R1 and the two wires it drags: {events:?}");
    let mut seen: Vec<(String, DropVerb)> = Vec::new();
    let mut r1_token = None;
    for event in &events {
        let RepairEvent::RemovedWhile {
            item,
            verb,
            by,
            token,
            noted,
            ..
        } = event
        else {
            panic!("a RemovedWhile expected, got {event:?}");
        };
        // The UI groups one gesture's drops on `noted`.
        assert_eq!(*noted, Some(entry.seq));
        assert_eq!(*by, Some(account_of_b()));
        seen.push((item.label.clone().unwrap_or_default(), *verb));
        if item.label.as_deref() == Some("R1") {
            r1_token = Some(token.clone());
        }
    }
    seen.sort_by(|x, y| x.0.cmp(&y.0));
    assert_eq!(
        seen,
        vec![
            ("FB".to_string(), DropVerb::Edit),
            ("R1".to_string(), DropVerb::Move),
            ("VOUT".to_string(), DropVerb::Edit),
        ]
    );
    let token = r1_token.expect("R1's drop");
    assert!(a.can_put_back(&token));
    a.put_back(&token).expect("it puts back");
    assert_eq!(position(&a.core, r1), Some(dragged));

    // The time the person made the change is kept.
    let note = crate::services::live_docs::LiveNote {
        seq: 0,
        doc: crate::ops::DocKind::Schematic,
        client_seq: entry.seq,
        notes,
        made_at: std::time::SystemTime::now() - Duration::from_secs(30),
        refused_name: None,
    };
    let now = Instant::now();
    a.apply_live_note(&note, now);
    let again = a.take_repair_events();
    assert_eq!(again.len(), 3, "{again:?}");
    for event in &again {
        let RepairEvent::RemovedWhile { made_at, .. } = event else {
            panic!("a RemovedWhile expected, got {event:?}");
        };
        assert!(now.duration_since(*made_at) >= Duration::from_secs(29));
    }
}

#[test]
fn a_noted_removal_does_not_hide_a_later_delete() {
    use crate::engine::editor::repairs::RepairEvent;
    let (mut server, mut clients) = pair();
    let r1 = drop_a_drag_of_r1(&mut server, &mut clients, false);
    let events = clients[0].editor.take_repair_events();
    let token = events
        .iter()
        .find_map(|event| match event {
            RepairEvent::RemovedWhile { item, token, .. }
                if item.label.as_deref() == Some("R1") =>
            {
                Some(token.clone())
            }
            _ => None,
        })
        .expect("R1's drop");
    clients[0].editor.put_back(&token).expect("it puts back");
    settle(&mut clients, &mut server);
    let _ = clients[0].editor.take_repair_events();

    clients[0].editor.selected_syms.insert(r1.into_uuid());
    clients[0].editor.selected_sym = Some(r1.into_uuid());
    assert!(delete_symbol(&mut clients[1].editor.core, r1));
    publish(&mut clients, &mut server, 1);

    let events = clients[0].editor.take_repair_events();
    let removed = events
        .iter()
        .filter(|event| {
            matches!(event, RepairEvent::Removed { item, .. } if item.label.as_deref() == Some("R1"))
        })
        .count();
    assert_eq!(removed, 1, "a later delete is told: {events:?}");
}

#[test]
fn a_dropped_move_of_a_selected_part_raises_no_plain_removed_notice() {
    use crate::engine::editor::repairs::RepairEvent;
    let (mut server, mut clients) = pair();
    drop_a_drag_of_r1(&mut server, &mut clients, true);
    let events = clients[0].editor.take_repair_events();
    assert_eq!(events.len(), 3, "R1 and its two wires: {events:?}");
    assert!(
        events
            .iter()
            .all(|event| matches!(event, RepairEvent::RemovedWhile { .. })),
        "no plain Removed: {events:?}"
    );
}

#[test]
fn unsure_corrections_skip_dropped_and_repeated_keys() {
    use crate::engine::editor::undo_outcome::SkipWhy;
    let (_server, mut clients) = pair();
    let a = &mut clients[0].editor;
    let r1 = by_reference(&a.core, "R1");
    let r2 = by_reference(&a.core, "R2");
    let ghost = SchematicKey::Symbol(SymbolId::new(Uuid::from_u128(0xDEAD)));
    // A part a landing removed: the note names it, and it keeps its label.
    let at = position(&a.core, r1).unwrap();
    let r5 = place_like(
        &mut a.core,
        r1,
        "R5",
        0x5555,
        Point::new(at.x + 6_000, at.y + 6_000),
    )
    .unwrap();
    let sheet = sheet_of(&a.core, r5).unwrap();
    let before = a.core.document().clone();
    let mut without = before.clone();
    without.sheets.get_mut(&sheet).unwrap().symbols.remove(&r5);
    let delete = crate::ops::diff(&before, &without, &Revs::new());
    a.land_remote_for_test(delete, account_of_b());
    assert!(a
        .core
        .removed_places()
        .get(&SchematicKey::Symbol(r5))
        .is_some());
    let note = unsure_note(
        crate::ops::DocKind::Schematic,
        vec![
            SchematicKey::Symbol(r1),
            SchematicKey::Symbol(r1),
            SchematicKey::Symbol(r2),
            ghost,
            SchematicKey::Symbol(r5),
        ],
        vec![SchematicKey::Symbol(r2)],
    );
    a.apply_live_note(&note, Instant::now());
    let corrections = a.take_undo_corrections();
    assert_eq!(corrections.len(), 3, "{corrections:?}");
    let third = &corrections[2];
    assert_eq!(third.item.label.as_deref(), Some("R5"));
    assert_eq!(third.item.canvas_id, Some(r5.into_uuid()));
    assert_eq!(third.why, SkipWhy::Unsure);
    let first = &corrections[0];
    assert_eq!(first.item.label.as_deref(), Some("R1"));
    assert_eq!(first.item.canvas_id, Some(r1.into_uuid()));
    assert_eq!(first.why, SkipWhy::Unsure);
    assert_eq!(first.by, None);
    let second = &corrections[1];
    assert_eq!(
        second.item,
        crate::engine::editor::undo_outcome::ItemRef::other()
    );
    assert_eq!(second.why, SkipWhy::Unsure);
    assert_eq!(second.by, None);
}

#[test]
fn dropped_summaries_come_from_the_kept_rows_alone() {
    use crate::engine::editor::repairs::{dropped_summaries, DropVerb};
    use crate::ops::repair::Dropped;
    use crate::ops::schematic::{OnSheet, SchematicValue};
    use crate::store::doc_outbox::Refusal;
    let mut editor = open(&fixture());
    let r1 = by_reference(&editor.core, "R1");
    let sheet = sheet_of(&editor.core, r1).unwrap();
    let mut item = editor.core.document().sheets[&sheet].symbols[&r1].clone();
    item.position = Point::new(item.position.x + 40, item.position.y);
    let moved_to = item.position;
    let restore = vec![SchematicOp::Put {
        key: SchematicKey::Symbol(r1),
        value: SchematicValue::Symbol(OnSheet { sheet, item }),
        base_rev: None,
    }];
    assert!(delete_symbol(&mut editor.core, r1));
    let net = *editor.core.document().logical_nets.keys().next().unwrap();
    let rows = vec![
        Refusal {
            client_seq: 4,
            reason: String::new(),
            notes: Some(Notes {
                dropped: vec![Dropped {
                    key: SchematicKey::Symbol(r1),
                    ops: vec![0],
                    by: Some(account_of_b()),
                    restore: Some(restore),
                    moved: true,
                }],
                ..Notes::default()
            }),
            intent: Intent::Edit,
            refused_net: None,
        },
        Refusal {
            client_seq: 5,
            reason: format!("name_taken: {} X9NET", net.into_uuid()),
            notes: None,
            intent: Intent::Edit,
            refused_net: None,
        },
        Refusal {
            client_seq: 6,
            reason: "stale".into(),
            notes: None,
            intent: Intent::Edit,
            refused_net: None,
        },
    ];
    let out = dropped_summaries(&rows, editor.core.document());
    assert_eq!(out.len(), 2, "{out:?}");
    let (seq, drops, name) = &out[0];
    assert_eq!((*seq, name.as_deref()), (4, None));
    assert_eq!(drops.len(), 1);
    assert_eq!(drops[0].item.label.as_deref(), Some("R1"));
    let (x, y) = (moved_to.x as f32, moved_to.y as f32);
    assert_eq!(drops[0].item.last_world, Some([x, y, x, y]));
    assert_eq!(drops[0].verb, DropVerb::Move);
    assert_eq!(drops[0].by, Some(account_of_b()));
    assert!(drops[0].token.is_some());
    let (seq, drops, name) = &out[1];
    assert_eq!(*seq, 5);
    assert!(drops.is_empty());
    assert_eq!(name.as_deref(), Some("X9NET"));
}
