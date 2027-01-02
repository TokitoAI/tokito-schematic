//! Remote-landing tests: landing.

use super::*;

/// The shrunk case of a failing interleaving. A deletes a part and undoes
/// it before catching up on B's requeued drag, which reroutes two wires onto
/// that part's pin. A's landing keeps them anchored (the part is back here),
/// but the delete and its undo reach the server as two transactions: the
/// delete, applied after B's wires, frees their ends within A's own
/// transaction, and the undo brings the part back with the ends still free.
/// What the server added to A's own transaction must land at A.
#[test]
fn what_the_server_adds_to_my_own_transaction_lands() {
    use Step::*;
    let server = run(&[
        Move(1, 18093799438290852040),
        SaveMarked(1),
        Delete(0, 6378694211614346277),
        Delete(0, 12544687002218057959),
        Grab(0, 8772409006684137269),
        Save(0),
        Send(0),
        Send(0),
        CatchUp(1),
        Grab(1, 2864175882649240132),
        Grab(0, 14031572014844520844),
        Delete(0, 16287594503329176218),
        Grab(0, 12647749955607498297),
        Grab(0, 1962718607547605090),
        Send(1),
        Undo(0),
        CatchUp(0),
    ]);
    let freed_in_a_delete = |ops: &Vec<SchematicOp>| {
        let deletes_a_part = ops.iter().any(|op| {
            matches!(op, SchematicOp::Delete { .. }) && matches!(op.key(), SchematicKey::Symbol(_))
        });
        let puts_a_node = ops.iter().any(|op| {
            matches!(op, SchematicOp::Put { .. }) && matches!(op.key(), SchematicKey::Node(_))
        });
        deletes_a_part && puts_a_node
    };
    assert!(
        server
            .log
            .iter()
            .any(|entry| entry.client == 0 && entry.ops.as_ref().is_some_and(freed_in_a_delete)),
        "the server freed B's wire ends within A's delete"
    );
}

#[test]
fn a_fully_kept_step_is_used_up_by_its_press() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    let r1_before = position(&clients[0].editor.core, r1);
    assert!(drag(&mut clients[0].editor.core, r1, 1));
    assert!(drag(&mut clients[0].editor.core, r2, 2));
    publish(&mut clients, &mut server, 0);
    assert!(drag(&mut clients[1].editor.core, r2, 3));
    let r2_by_b = position(&clients[1].editor.core, r2);
    publish(&mut clients, &mut server, 1);

    let a = &mut clients[0].editor.core;
    let document = a.document().clone();
    let first = press(a);
    assert_eq!(a.document(), &document, "nothing changes");
    assert!(first.applied.is_empty());
    assert!(skipped_of(&first, r2).is_some());
    assert_eq!(position(a, r2), r2_by_b);
    let second = press(a);
    assert!(second.applied.contains(&SchematicKey::Symbol(r1)));
    assert_eq!(position(a, r1), r1_before, "the second press takes R1 back");
}

#[test]
fn queued_edits_to_one_part_travel_as_one_transaction() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    assert!(set_value(&mut clients[0].editor.core, r1, "a"));
    clients[0].save();
    assert!(set_value(&mut clients[0].editor.core, r1, "b"));
    clients[0].save();
    assert_eq!(clients[0].queue.len(), 1, "both writes are one transaction");
    let values: Vec<&SchematicOp> = clients[0].queue[0]
        .ops
        .iter()
        .filter(|op| {
            matches!(
                op,
                SchematicOp::Set {
                    reg: crate::ops::schematic::SchematicReg::SymbolValue(_),
                    ..
                }
            )
        })
        .collect();
    assert_eq!(values.len(), 1, "one value write: {values:?}");
    assert!(matches!(
        values[0],
        SchematicOp::Set {
            reg: crate::ops::schematic::SchematicReg::SymbolValue(Some(v)),
            ..
        } if v == "b"
    ));
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
    assert_eq!(
        server.log.iter().filter(|e| e.client == 0).count(),
        1,
        "one entry from client 0"
    );
}

#[test]
fn a_sent_transaction_never_merges() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    assert!(set_value(&mut clients[0].editor.core, r1, "a"));
    clients[0].save();
    clients[0].send(&mut server);
    assert!(set_value(&mut clients[0].editor.core, r1, "b"));
    clients[0].save();
    assert_eq!(clients[0].queue.len(), 2, "the sent one stays on its own");
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
}

#[test]
fn nothing_merges_across_a_new_sheet() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    assert!(drag(&mut clients[0].editor.core, r1, 1));
    clients[0].save();
    assert!(add_sheet(&mut clients[0].editor));
    clients[0].save();
    assert!(drag(&mut clients[0].editor.core, r1, 2));
    clients[0].save();
    assert_eq!(clients[0].queue.len(), 3, "the new sheet is a barrier");
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
}

#[test]
fn a_batch_over_the_byte_limit_stands_alone() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let limit = MAX_TX_BYTES - ENVELOPE_BYTES;
    // Each write fits alone; together (the first is not replaced, being
    // another key's op in the same transaction) they pass the limit.
    assert!(drag(&mut clients[0].editor.core, r1, 1));
    assert!(set_value(&mut clients[0].editor.core, r1, "a"));
    clients[0].save();
    assert_eq!(clients[0].queue.len(), 1);
    assert!(set_value(
        &mut clients[0].editor.core,
        r1,
        &"b".repeat(limit - 512)
    ));
    clients[0].save();
    assert_eq!(clients[0].queue.len(), 2, "over the limit it stands alone");
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
}

#[test]
fn a_part_deleted_while_being_dragged_ends_the_drag_cleanly() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let a = &mut clients[0].editor;
    assert!(a.begin_primary_symbol_drag(r1.into_uuid(), &HashSet::from([r1.into_uuid()])));
    a.move_primary_symbol_drag_by(egui::vec2(40.0, 0.0));
    assert!(delete_symbol(&mut clients[1].editor.core, r1));
    publish(&mut clients, &mut server, 1);

    let a = &mut clients[0].editor;
    assert!(!a.has_primary_symbol_drag(), "the drag ended");
    assert!(!a.interaction_in_progress());
    assert!(!a.core.has_pending_stage());
    assert!(position(&a.core, r1).is_none(), "the delete landed");
    assert!(a.symbols.iter().all(|s| s.uid != r1.into_uuid()));
    assert!(a.selected_syms.iter().all(|id| *id != r1.into_uuid()));
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
}

/// A drag that takes hold of a part while the landing that deletes it is
/// being prepared ends when it lands, as one already holding it would.
#[test]
fn a_part_grabbed_while_its_delete_is_prepared_is_let_go() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    assert!(delete_symbol(&mut clients[1].editor.core, r1));
    publish_without_landing(&mut clients, &mut server, 1);

    let a = &mut clients[0].editor;
    let mut planned = a.begin_remote_landing().unwrap().prepare();
    assert!(a.begin_primary_symbol_drag(r1.into_uuid(), &HashSet::from([r1.into_uuid()])));
    a.move_primary_symbol_drag_by(egui::vec2(40.0, 0.0));
    assert!(a.finish_remote_landing(&mut planned).is_some());
    assert!(!a.has_primary_symbol_drag(), "the drag ended");
    assert!(!a.interaction_in_progress());
    assert!(position(&a.core, r1).is_none(), "the delete landed");
    assert!(a.symbols.iter().all(|s| s.uid != r1.into_uuid()));
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
}

/// A delete confirmed after the landing began is not that landing's: the
/// drag on the part goes on until the landing that carries the delete.
#[test]
fn a_drag_is_ended_only_by_the_landing_that_deletes_its_part() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    assert!(set_value(&mut clients[1].editor.core, r2, "100n"));
    publish_without_landing(&mut clients, &mut server, 1);
    let mut older = clients[0].editor.begin_remote_landing().unwrap().prepare();
    assert!(delete_symbol(&mut clients[1].editor.core, r1));
    publish_without_landing(&mut clients, &mut server, 1);

    let a = &mut clients[0].editor;
    assert!(a.begin_primary_symbol_drag(r1.into_uuid(), &HashSet::from([r1.into_uuid()])));
    a.move_primary_symbol_drag_by(egui::vec2(40.0, 0.0));
    assert!(a.finish_remote_landing(&mut older).is_none());
    assert!(a.has_primary_symbol_drag(), "not this landing's delete");
    assert!(land(a).is_some());
    assert!(
        !a.has_primary_symbol_drag(),
        "the landing that deletes it ends it"
    );
    assert!(position(&a.core, r1).is_none());
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
}

#[test]
fn a_drag_keeps_going_while_other_changes_wait() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    let a = &mut clients[0].editor;
    assert!(a.begin_primary_symbol_drag(r1.into_uuid(), &HashSet::from([r1.into_uuid()])));
    a.move_primary_symbol_drag_by(egui::vec2(80.0, 0.0));
    assert!(drag(&mut clients[1].editor.core, r2, 2));
    let r2_by_b = position(&clients[1].editor.core, r2);
    publish(&mut clients, &mut server, 1);

    let a = &mut clients[0].editor;
    assert!(a.has_primary_symbol_drag(), "the drag survives");
    assert!(a.core.remote_waiting(), "the change waits for the gesture");
    assert!(a.finish_primary_symbol_drag());
    assert!(land(a).is_some());
    assert_eq!(position(&a.core, r2), r2_by_b);
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
}

/// Divergence 2 (the shrunk case of `two_editors_converge_while_placing_parts`). Both clients
/// place a part (a copy under the next free reference), B moves one; A's save marks the design
/// and it then writes a value. The pipeline renumbers a placed part whose reference the other
/// took (`notes.renumbered`): the author lands the renumber of its own part (E6c), as in
/// divergence 1.
#[test]
fn divergence_2_placed_parts_renumbered_by_the_server_diverge() {
    use Step::*;
    run(&[
        Move(0, 5391648179056574692),
        Grab(1, 2644489360160306912),
        Grab(1, 8095251721598413503),
        Place(1, 2073424673635815190),
        Move(1, 5778462251093617075),
        Place(0, 16013745872817566769),
        SaveMarked(0),
        Value(0, 6841897890168172801),
    ]);
}

/// A teammate's name survives a differing own confirm: A changed two
/// objects (seq 1), then my own transaction over them came back changed
/// (seq 2). What the server changed lands, and the objects still say A made
/// them. The own transaction's keys do not take A's name off.
#[test]
fn a_differing_own_confirm_keeps_a_teammates_name() {
    let mut editor = landed_editor();
    let ids = symbols(&editor.core);
    let a = actor_of(0);
    editor
        .apply_confirmed(Confirm {
            actor: Some(a),
            ..tx(1, false, value_ops(&ids, 2, "theirs"))
        })
        .unwrap();
    editor
        .apply_confirmed(Confirm {
            sent: Some(value_ops(&ids, 2, "sent")),
            ..tx(2, false, value_ops(&ids, 2, "stored"))
        })
        .unwrap();
    editor.rebase(Vec::new(), 0);
    let landed = land(&mut editor).expect("it lands");
    for id in ids.iter().take(2) {
        assert_eq!(
            landed.by.get(&SchematicKey::Symbol(*id)),
            Some(&a),
            "a teammate's name survives"
        );
    }
}

/// Like [`set_value`], writing the reference.
fn set_reference(core: &mut EditorCore, symbol: SymbolId, reference: &str) -> bool {
    let Some(sheet) = sheet_of(core, symbol) else {
        return false;
    };
    replace(core, |doc| {
        doc.sheets
            .get_mut(&sheet)
            .unwrap()
            .symbols
            .get_mut(&symbol)
            .unwrap()
            .reference = reference.into();
    })
}

/// The server drops an edit made on a part deleted before it.
#[test]
fn the_server_drops_my_edit_on_a_part_deleted_before_it() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    assert!(set_value(&mut clients[0].editor.core, r1, "1M"));
    clients[0].save();
    assert!(delete_symbol(&mut clients[1].editor.core, r1));
    publish(&mut clients, &mut server, 1);
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
    let entry = server.log.iter().find(|e| e.client == 0).unwrap();
    assert!(entry.reason.is_none(), "{entry:?}");
    assert!(
        entry
            .ops
            .iter()
            .flatten()
            .all(|op| *op.key() != SchematicKey::Symbol(r1)),
        "{entry:?}"
    );
    let dropped = &entry.notes.as_ref().expect("a note").dropped;
    assert_eq!(dropped[0].key, SchematicKey::Symbol(r1));
}

/// The server renumbers a part created with a reference a teammate took first.
/// Divergence 1: A and B both place R2 (B's id 0xB001); the server renumbers B's to R3 (the
/// Entry's `notes.renumbered`). B's own transaction comes back stored differently from how it was
/// sent, so it lands as a change and B's part becomes R3 (E6c); before, B took it as already in
/// its document and kept R2.
#[test]
fn the_server_renumbers_a_part_placed_with_a_taken_reference() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let at = position(&clients[0].editor.core, r1).unwrap();
    let refs = |core: &EditorCore| -> Vec<String> {
        symbols(core)
            .into_iter()
            .map(|s| reference_of(core, s))
            .collect()
    };
    let next = crate::ops::refdes::next_free(
        "R",
        refs(&clients[0].editor.core).iter().map(String::as_str),
    );
    assert_eq!(
        next,
        crate::ops::refdes::next_free(
            "R",
            refs(&clients[1].editor.core).iter().map(String::as_str),
        )
    );
    let (prefix, n) = crate::ops::refdes::split(&next).unwrap();
    let to = format!("{prefix}{}", n + 1);
    let a_new = SymbolId::new(Uuid::from_u128(0xA001));
    let b_new = SymbolId::new(Uuid::from_u128(0xB001));
    assert!(place_like(
        &mut clients[0].editor.core,
        r1,
        &next,
        0xA001,
        Point::new(at.x + 6_000, at.y + 6_000)
    )
    .is_some());
    assert!(place_like(
        &mut clients[1].editor.core,
        r1,
        &next,
        0xB001,
        Point::new(at.x + 9_000, at.y + 6_000)
    )
    .is_some());
    clients[1].save();
    publish(&mut clients, &mut server, 0);
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
    let entry = server.log.iter().find(|e| e.client == 1).unwrap();
    let renumbered = &entry.notes.as_ref().expect("a note").renumbered;
    assert_eq!(
        *renumbered,
        vec![crate::ops::repair::Renumbered {
            symbol: b_new,
            from: next.clone(),
            to: to.clone()
        }]
    );
    for client in &clients {
        assert_eq!(reference_of(&client.editor.core, b_new), to);
        assert_eq!(reference_of(&client.editor.core, a_new), next);
    }
}

/// The server refuses a rename to a reference a teammate took first.
#[test]
fn the_server_refuses_a_rename_to_a_reference_just_taken() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let other = unrelated(&clients[0].editor.core, r1);
    let fixture_reference = reference_of(&clients[0].editor.core, other);
    assert!(set_reference(&mut clients[0].editor.core, r1, "X9"));
    assert!(set_reference(&mut clients[1].editor.core, other, "X9"));
    publish(&mut clients, &mut server, 0);
    publish(&mut clients, &mut server, 1);
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
    let entry = server.log.iter().find(|e| e.client == 1).unwrap();
    assert!(entry.ops.is_none(), "{entry:?}");
    assert!(
        entry.reason.as_ref().unwrap().starts_with("name_taken"),
        "{entry:?}"
    );
    for client in &clients {
        assert_eq!(reference_of(&client.editor.core, other), fixture_reference);
    }
    // A part's reference clash is not a net's: no net name event.
    let events = clients[1].editor.take_repair_events();
    assert!(
        !events.iter().any(|event| matches!(
            event,
            crate::engine::editor::repairs::RepairEvent::NetNameTaken { .. }
        )),
        "{events:?}"
    );
}

/// The server frees a wire end anchored to a part a teammate deleted under it.
#[test]
fn the_server_frees_a_wire_end_on_a_part_deleted_under_it() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    assert!(delete_symbol(&mut clients[1].editor.core, r1));
    clients[1].save();
    let sent = clients[1].queue[0].ops.len();
    assert!(wire_to(&mut clients[0].editor.core, r1, 1));
    publish(&mut clients, &mut server, 0);
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
    let entry = server.log.iter().find(|e| e.client == 1).unwrap();
    assert!(entry.ops.as_ref().unwrap().len() > sent, "{entry:?}");
}

#[test]
fn a_delete_waits_for_unsaved_edits_to_be_queued() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    // A's edit is not saved yet when the delete arrives.
    assert!(set_value(&mut clients[0].editor.core, r1, "1M"));
    assert!(delete_symbol(&mut clients[1].editor.core, r1));
    publish(&mut clients, &mut server, 1);
    assert!(
        position(&clients[0].editor.core, r1).is_some(),
        "kept until queued"
    );
    clients[0].save();
    land(&mut clients[0].editor);
    assert!(
        position(&clients[0].editor.core, r1).is_none(),
        "then it lands"
    );
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
}

#[test]
fn the_latest_arrival_wins_a_register() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    assert!(set_value(&mut clients[0].editor.core, r1, "A"));
    clients[0].save();
    assert!(set_value(&mut clients[1].editor.core, r1, "B"));
    publish(&mut clients, &mut server, 1);
    let value = |core: &EditorCore| {
        core.document()
            .sheets
            .values()
            .find_map(|s| s.symbols.get(&r1))
            .unwrap()
            .value
            .clone()
    };
    assert_eq!(
        value(&clients[0].editor.core),
        Some("A".into()),
        "A's unanswered write holds"
    );
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
    assert_eq!(
        value(&clients[1].editor.core),
        Some("A".into()),
        "A arrived last"
    );
}

#[test]
fn two_new_sheets_at_once_never_collide() {
    let (mut server, mut clients) = pair();
    assert!(add_sheet(&mut clients[0].editor));
    assert!(add_sheet(&mut clients[1].editor));
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
    assert!(
        server.log.iter().all(|entry| entry.ops.is_some()),
        "neither create was refused"
    );
    assert_eq!(server.doc.sheets.len(), 3);
}

/// The editor's state after a remote change, as a golden file: what the
/// person sees must not move when someone else edits.
#[test]
fn the_editor_after_a_remote_change_matches_its_golden() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    let u1 = by_reference(&clients[0].editor.core, "U1");
    clients[0]
        .editor
        .selected_syms
        .extend([r1.into_uuid(), u1.into_uuid()]);
    clients[0].editor.selected_sym = Some(u1.into_uuid());
    clients[0].editor.viewport.pan = egui::vec2(10.0, 20.0);
    assert!(set_value(&mut clients[1].editor.core, r2, "4k7"));
    assert!(delete_symbol(&mut clients[1].editor.core, u1));
    publish(&mut clients, &mut server, 1);

    let a = &clients[0].editor;
    let mut selected: Vec<String> = a.selected_syms.iter().map(Uuid::to_string).collect();
    selected.sort();
    let mut symbols: Vec<serde_json::Value> = a
        .symbols
        .iter()
        .map(
            |s| serde_json::json!({"ref": s.ref_des, "x": s.pos.x, "y": s.pos.y, "value": s.value}),
        )
        .collect();
    symbols.sort_by_key(|s| s["ref"].as_str().unwrap_or_default().to_owned());
    let state = serde_json::json!({
        "active_sheet": a.active_sheet_id,
        "pan": [a.viewport.pan.x, a.viewport.pan.y],
        "zoom": a.viewport.zoom,
        "tool": format!("{:?}", a.tool),
        "selected": selected,
        "primary": a.selected_sym.map(|id| id.to_string()),
        "symbols": symbols,
        "wire_segments": a.wire_segments.len(),
        "can_undo": a.core.can_undo(),
    });
    let pretty = serde_json::to_string_pretty(&state).unwrap() + "\n";
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden/remote_change_lands.json");
    if std::env::var_os("TOKITO_UPDATE_GOLDEN").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &pretty).unwrap();
    }
    let golden = std::fs::read_to_string(&path).unwrap_or_else(|_| {
        panic!(
            "missing {}; regenerate with TOKITO_UPDATE_GOLDEN=1",
            path.display()
        )
    });
    assert_eq!(golden, pretty);
}

/// A sheet rename not yet committed (the sheet manager commits at save)
/// survives a change landing on the active sheet: it waits.
#[test]
fn an_uncommitted_sheet_rename_survives_a_remote_change() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    clients[0].editor.set_active_sheet_name("Renamed by A");
    assert!(set_value(&mut clients[1].editor.core, r1, "4k7"));
    publish(&mut clients, &mut server, 1);
    let a = &clients[0].editor;
    let name = a
        .sheets
        .iter()
        .find(|sheet| sheet.id == a.active_sheet_id)
        .map(|sheet| sheet.name.clone());
    assert_eq!(name.as_deref(), Some("Renamed by A"));
    assert!(
        a.core.remote_waiting(),
        "the change waits for the rename's commit"
    );
}

/// T3.3 S1: the account that made a change reaches the landing, and the
/// canvas ids it marks.
#[test]
fn a_landing_names_who_made_each_change() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    assert!(drag(&mut clients[1].editor.core, r2, 2));
    publish_without_landing(&mut clients, &mut server, 1);
    let landed = land(&mut clients[0].editor).expect("B's change lands on A");
    let b = Uuid::from_u128(0xB1);
    assert_eq!(landed.by[&SchematicKey::Symbol(r2)], b);
    assert!(clients[0]
        .editor
        .landed_canvas_ids(&landed)
        .contains(&(r2.into_uuid(), Some(b))));
}

/// T3.3 S1: a landing with two people's changes makes two batches, each
/// with its own name tag on its first glow only.
#[test]
fn two_people_in_one_landing_make_two_batches() {
    use crate::engine::editor::RemoteGlow;
    let (a, b, c) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
    let (x, y) = (Uuid::from_u128(0xB1), Uuid::from_u128(0xB2));
    let mut glow = RemoteGlow::default();
    glow.landed([(a, Some(x)), (b, Some(y)), (c, Some(x))], 0.0);
    let now = glow.frame(0.0, |_| true);
    assert_eq!(now.len(), 3);
    let of = |id: Uuid| now.iter().find(|g| g.id == id).unwrap();
    assert_eq!(of(a).batch, of(c).batch, "one person, one batch");
    assert_ne!(of(a).batch, of(b).batch, "another person, another batch");
    assert_eq!((of(a).by, of(b).by), (Some(x), Some(y)));
    for batch in [of(a).batch, of(b).batch] {
        let tags: Vec<bool> = now
            .iter()
            .filter(|g| g.batch == batch)
            .map(|g| g.tag)
            .collect();
        assert_eq!(tags.iter().filter(|tag| **tag).count(), 1, "one tag");
        assert!(tags[0], "on the batch's first glow");
    }
}

/// T3.3 S1: a snapshot replaces the confirmed copy, so what it changed is
/// not known op by op: nobody is named for it.
#[test]
fn a_snapshot_reset_forgets_who() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    assert!(drag(&mut clients[1].editor.core, r2, 2));
    publish_without_landing(&mut clients, &mut server, 1);
    let seq = server.log.len() as i64;
    clients[0].editor.reset_confirmed(seq, server.doc.clone());
    let landed = land(&mut clients[0].editor).expect("the snapshot lands on A");
    assert!(
        landed.changed.contains(&SchematicKey::Symbol(r2)),
        "the change came with the snapshot"
    );
    assert!(landed.by.is_empty(), "nobody is named for a snapshot");
}

/// Three clients, all caught up on the fixture.
fn trio() -> (Server, Vec<Client>) {
    let document = fixture();
    let start = EditorCore::from_v2(&document).unwrap();
    let server = Server::new(start.document());
    let clients = (0..3)
        .map(|id| Client::new(id, &document, &server))
        .collect();
    (server, clients)
}

fn unlanded_by(
    client: &Client,
) -> &std::collections::BTreeMap<SchematicKey, (crate::engine::editor::live_replica::Who, i64)> {
    &client.editor.core.replica().unwrap().unlanded_by
}

/// T3.3 S1 review F1: a landing names only what it brings in. B changes R1
/// and the landing is prepared; C changes R1 (a later seq) before it
/// finishes. The landing brings B's change, so it names B, never C; C is
/// named by the landing that brings C's change.
#[test]
fn a_change_confirmed_during_a_landing_is_not_named_for_it() {
    let (mut server, mut clients) = trio();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    let (b, c) = (Uuid::from_u128(0xB1), Uuid::from_u128(0xB2));
    assert!(drag(&mut clients[1].editor.core, r1, 2));
    assert!(drag(&mut clients[1].editor.core, r2, 3));
    publish_without_landing(&mut clients, &mut server, 1);
    let landing = clients[0].editor.begin_remote_landing().unwrap();
    let mut prepared = std::thread::spawn(move || landing.prepare())
        .join()
        .unwrap();
    // C's change arrives while the landing waits to finish.
    assert!(drag(&mut clients[2].editor.core, r1, 5));
    publish_without_landing(&mut clients, &mut server, 2);
    let first = clients[0]
        .editor
        .finish_remote_landing(&mut prepared)
        .expect("B's change lands");
    assert!(first.changed.contains(&SchematicKey::Symbol(r1)));
    assert_eq!(
        first.by.get(&SchematicKey::Symbol(r1)),
        Some(&b),
        "B's, not C's: this landing brings only B's changes"
    );
    assert_eq!(first.by.get(&SchematicKey::Symbol(r2)), Some(&b));
    // What the landing used is forgotten; what it did not bring waits.
    let waiting = unlanded_by(&clients[0]);
    assert!(
        !waiting.contains_key(&SchematicKey::Symbol(r2)),
        "B's name was used by the landing that brought it"
    );
    // B's two drags are seqs 1 and 2; C's is seq 3.
    assert_eq!(
        waiting.get(&SchematicKey::Symbol(r1)),
        Some(&(crate::engine::editor::live_replica::Who::By(c), 3))
    );
    let second = land(&mut clients[0].editor).expect("C's change lands next");
    assert_eq!(second.by.get(&SchematicKey::Symbol(r1)), Some(&c));
}

/// T3.3 S1 review F2: a change the server names no one for clears the name
/// of an earlier change to the same object.
#[test]
fn a_change_with_no_actor_clears_the_name() {
    let (mut server, mut clients) = trio();
    server.nameless.push(2);
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    assert!(drag(&mut clients[1].editor.core, r2, 2));
    publish_without_landing(&mut clients, &mut server, 1);
    assert!(drag(&mut clients[2].editor.core, r2, 5));
    publish_without_landing(&mut clients, &mut server, 2);
    let landed = land(&mut clients[0].editor).expect("both changes land");
    assert!(landed.changed.contains(&SchematicKey::Symbol(r2)));
    assert_eq!(landed.by.get(&SchematicKey::Symbol(r2)), None);
}

/// E6b item 3: one author names what a landing changed, but never past an
/// unknown one. B's change to R1 is named; C's to R2 has no author.
#[test]
fn a_landing_with_a_nameless_change_names_no_one_for_it() {
    let (mut server, mut clients) = trio();
    server.nameless.push(2);
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    assert!(drag(&mut clients[1].editor.core, r1, 2));
    publish_without_landing(&mut clients, &mut server, 1);
    assert!(drag(&mut clients[2].editor.core, r2, 3));
    publish_without_landing(&mut clients, &mut server, 2);
    let landed = land(&mut clients[0].editor).unwrap();
    assert_eq!(
        landed.by.get(&SchematicKey::Symbol(r1)),
        Some(&account_of_b())
    );
    assert!(landed.changed.contains(&SchematicKey::Symbol(r2)));
    assert_eq!(
        landed.by.get(&SchematicKey::Symbol(r2)),
        None,
        "C is unknown: B is not named for it"
    );
}

/// T3.3 S1 review F3: this client's own confirmed write replaces an older
/// remote name for the same object.
#[test]
fn my_own_confirmed_write_clears_an_older_remote_name() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    assert!(drag(&mut clients[1].editor.core, r2, 2));
    publish_without_landing(&mut clients, &mut server, 1);
    assert!(unlanded_by(&clients[0]).contains_key(&SchematicKey::Symbol(r2)));
    assert!(drag(&mut clients[0].editor.core, r2, 5));
    publish_without_landing(&mut clients, &mut server, 0);
    assert!(
        !unlanded_by(&clients[0]).contains_key(&SchematicKey::Symbol(r2)),
        "my write is the latest: nobody else is named for it"
    );
}

/// T3.3 S1 review F5: a landing that moves wires names who changed them,
/// and the canvas ids of the wire's edges carry the name.
#[test]
fn a_wire_path_landing_names_its_actor() {
    let (mut server, mut clients) = pair();
    let wired = {
        let core = &clients[0].editor.core;
        symbols(core)
            .into_iter()
            .find(|s| !crate::core::affected_wire_paths(core.document(), *s).is_empty())
            .expect("the fixture has a wired part")
    };
    assert!(drag(&mut clients[1].editor.core, wired, 2));
    publish_without_landing(&mut clients, &mut server, 1);
    let landed = land(&mut clients[0].editor).expect("B's move lands on A");
    let b = Uuid::from_u128(0xB1);
    let paths: Vec<_> = landed
        .changed
        .iter()
        .filter(|key| matches!(key, SchematicKey::WirePath(_)))
        .collect();
    assert!(!paths.is_empty(), "the move changed wire paths");
    for key in &paths {
        assert_eq!(landed.by.get(*key), Some(&b), "{key:?}");
    }
    let ids = clients[0].editor.landed_canvas_ids(&landed);
    let SchematicKey::WirePath(path) = paths[0] else {
        unreachable!()
    };
    let edges: Vec<Uuid> = clients[0]
        .editor
        .core
        .document()
        .sheets
        .values()
        .filter_map(|sheet| sheet.wire_paths.get(path))
        .flat_map(|path| path.edges.keys().map(|edge| edge.into_uuid()))
        .collect();
    assert!(!edges.is_empty());
    for edge in edges {
        assert!(ids.contains(&(edge, Some(b))), "edge {edge}");
    }
}

fn many_ops(count: u128) -> Vec<SchematicOp> {
    (0..count)
        .map(|n| SchematicOp::Set {
            key: SchematicKey::Symbol(SymbolId::new(Uuid::from_u128(0x1000 + n))),
            reg: crate::ops::schematic::SchematicReg::SymbolValue(Some("v".into())),
            base_rev: 0,
        })
        .collect()
}

fn replica_naming(who: &SchematicKey) -> crate::engine::editor::live_replica::LiveReplica {
    let core = EditorCore::from_v2(&fixture()).unwrap();
    let mut replica = crate::engine::editor::live_replica::LiveReplica::new(core.document(), 0);
    let op = SchematicOp::Set {
        key: who.clone(),
        reg: crate::ops::schematic::SchematicReg::SymbolValue(Some("v".into())),
        base_rev: 0,
    };
    replica.remote_confirmed(
        &[op],
        1,
        crate::engine::editor::live_replica::Names::Author(Some(Uuid::from_u128(0xB1))),
    );
    assert_eq!(replica.unlanded_by.len(), 1);
    replica
}

/// T3.3 S1 review F5: every place that forgets what is unlanded forgets
/// who made it: a landing that leaves nothing waiting.
#[test]
fn a_landing_with_nothing_waiting_forgets_who() {
    let key = SchematicKey::Symbol(SymbolId::new(Uuid::from_u128(0x77)));
    let mut replica = replica_naming(&key);
    // Still waiting: kept.
    replica.landed(true, false);
    assert_eq!(replica.unlanded_by.len(), 1, "something still waits");
    replica.landed(false, false);
    assert!(replica.unlanded_by.is_empty());
}

/// T3.3 S1 review F5: past the cap of unlanded marks nobody is named.
#[test]
fn outgrowing_the_unlanded_cap_forgets_who() {
    let key = SchematicKey::Symbol(SymbolId::new(Uuid::from_u128(0x77)));
    let mut replica = replica_naming(&key);
    let over = (crate::engine::editor::live_replica::MAX_UNLANDED_MARKS + 1) as u128;
    replica.remote_confirmed(
        &many_ops(over),
        2,
        crate::engine::editor::live_replica::Names::Author(Some(Uuid::from_u128(0xB2))),
    );
    assert!(replica.unlanded_all);
    assert!(replica.unlanded_by.is_empty());
}

/// T3.3 S1 review F5: a design opened lacking changes forgets who, whether
/// what it lacks is unknown or outgrows the cap.
#[test]
fn opening_lacking_changes_forgets_who() {
    let key = SchematicKey::Symbol(SymbolId::new(Uuid::from_u128(0x77)));
    let mut replica = replica_naming(&key);
    replica.lacking(None);
    assert!(replica.unlanded_all);
    assert!(replica.unlanded_by.is_empty());

    let mut replica = replica_naming(&key);
    let over = (crate::engine::editor::live_replica::MAX_UNLANDED_MARKS + 1) as u128;
    replica.lacking(Some(&[many_ops(over)]));
    assert!(replica.unlanded_all);
    assert!(replica.unlanded_by.is_empty());
}

/// The real fixture tiled to about `copies * 7` symbols on one sheet.
fn tiled(copies: usize) -> SchematicDocument {
    crate::engine::editor::op_capture::tests_support::tiled(copies)
}

/// I3: the frame's share of a landing is moves and bookkeeping. The merge,
/// its validation, the connectivity and the re-projection all happen where
/// the landing is prepared, here another thread, and what the landing
/// replaced is handed back to be dropped there too.
#[test]
fn a_landing_does_no_whole_document_work_on_the_frame() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    assert!(set_value(&mut clients[1].editor.core, r1, "4k7"));
    assert!(drag(&mut clients[1].editor.core, r2, 3));
    let moved = position(&clients[1].editor.core, r2);
    publish_without_landing(&mut clients, &mut server, 1);
    let a = &mut clients[0];

    let frame = whole_document_work::count();
    let landing = a.editor.begin_remote_landing().unwrap();
    let mut prepared = std::thread::spawn(move || {
        let prepared = landing.prepare();
        assert!(whole_document_work::count() >= 4, "the work happened here");
        prepared
    })
    .join()
    .unwrap();
    let landed = a.editor.finish_remote_landing(&mut prepared).unwrap();
    assert_eq!(
        whole_document_work::count(),
        frame,
        "no validation, connectivity build, copy, diff or re-projection on the frame"
    );
    assert!(
        prepared.holds_what_it_replaced(),
        "what it replaced is dropped where the landing is"
    );
    std::thread::spawn(move || drop(prepared)).join().unwrap();
    assert!(landed.shows_on(&a.editor.active_sheet_id));
    assert_eq!(position(&a.editor.core, r2), moved);
    let shown = a.editor.symbol_by_id(r1.into_uuid()).unwrap();
    assert_eq!(shown.value, "4k7", "the canvas shows it");
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
}

/// A landing prepared before a local commit is out of date by the time it
/// is finished: it changes nothing and the changes still wait; the next
/// one lands them over the commit. One prepared before another change was
/// confirmed still lands; the newer change waits for the next.
#[test]
fn a_landing_overtaken_by_a_local_commit_waits_and_one_by_a_confirm_lands() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    assert!(set_value(&mut clients[1].editor.core, r1, "4k7"));
    publish_without_landing(&mut clients, &mut server, 1);

    let a = &mut clients[0].editor;
    let mut stale = a.begin_remote_landing().unwrap().prepare();
    assert!(set_value(&mut a.core, r2, "100n"));
    a.restore_projection_from_core();
    assert!(a.finish_remote_landing(&mut stale).is_none());
    assert!(a.core.remote_waiting(), "the change still waits");
    assert!(land(a).is_some());
    assert_eq!(value_of(&a.core, r1).as_deref(), Some("4k7"));
    assert_eq!(
        value_of(&a.core, r2).as_deref(),
        Some("100n"),
        "the commit stays"
    );

    assert!(set_value(&mut clients[1].editor.core, r1, "10k"));
    publish_without_landing(&mut clients, &mut server, 1);
    let mut older = clients[0].editor.begin_remote_landing().unwrap().prepare();
    assert!(set_value(&mut clients[1].editor.core, r1, "22k"));
    publish_without_landing(&mut clients, &mut server, 1);
    let a = &mut clients[0].editor;
    assert!(a.finish_remote_landing(&mut older).is_some());
    assert_eq!(value_of(&a.core, r1).as_deref(), Some("10k"));
    assert!(a.core.remote_waiting(), "the newer change waits");
    assert!(land(a).is_some());
    assert_eq!(value_of(&a.core, r1).as_deref(), Some("22k"));
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
}

/// A landing belongs to the document it was planned on: an editor opened
/// in its place meanwhile (another design, or this one again) never takes
/// it, even with its replica at the same point.
#[test]
fn a_landing_never_lands_in_another_editor() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let before = value_of(&clients[0].editor.core, r1);
    assert!(set_value(&mut clients[1].editor.core, r1, "4k7"));
    publish_without_landing(&mut clients, &mut server, 1);
    let mut planned = clients[0].editor.begin_remote_landing().unwrap().prepare();

    let mut reopened = Client::new(0, &fixture(), &server);
    reopened.receive(&server);
    assert!(reopened.editor.core.remote_waiting());
    assert!(reopened
        .editor
        .finish_remote_landing(&mut planned)
        .is_none());
    assert_eq!(value_of(&reopened.editor.core, r1), before);
    assert!(
        land(&mut reopened.editor).is_some(),
        "its own landing lands"
    );
    assert_eq!(value_of(&reopened.editor.core, r1).as_deref(), Some("4k7"));
}

/// A landing re-projected for the sheet that was open when it began; once
/// another sheet is open it is out of date, and the sheet stays open.
#[test]
fn a_landing_begun_on_another_sheet_waits_for_the_next() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    assert!(add_sheet(&mut clients[0].editor));
    clients[0].editor.restore_projection_from_core();
    assert!(set_value(&mut clients[1].editor.core, r1, "4k7"));
    publish_without_landing(&mut clients, &mut server, 1);

    let a = &mut clients[0].editor;
    let root = a.active_sheet_id.clone();
    let mut planned = a.begin_remote_landing().unwrap().prepare();
    let added = a
        .sheets
        .iter()
        .map(|sheet| sheet.id.clone())
        .find(|id| *id != root)
        .unwrap();
    a.active_sheet_id = added.clone();
    a.restore_projection_from_core();
    assert!(a.finish_remote_landing(&mut planned).is_none());
    assert_eq!(a.active_sheet_id, added, "the open sheet stays open");
    assert!(land(a).is_some());
    assert_eq!(a.active_sheet_id, added);
    assert_eq!(value_of(&a.core, r1).as_deref(), Some("4k7"));
}

/// A merge the core refuses parks, but not when a newer change was
/// confirmed while it was being prepared: that change may settle it.
#[test]
fn a_refused_merge_does_not_park_over_a_newer_change() {
    let (mut server, mut clients) = pair();
    // A adds a wire to a part B moves: A's new wire holds, so its end would
    // be left off the moved part's pin, which the core refuses, deletes or
    // not.
    let r1 = symbols(&clients[0].editor.core)
        .into_iter()
        .find(|symbol| copy_a_wire_of(&mut clients[0].editor.core, *symbol))
        .expect("the fixture has a wired part");
    let r3 = unrelated(&clients[0].editor.core, r1);
    clients[0].editor.restore_projection_from_core();
    assert!(drag(&mut clients[1].editor.core, r1, 7));
    publish_without_landing(&mut clients, &mut server, 1);

    let mut probe = clients[0].editor.clone();
    let mut parked = probe.begin_remote_landing().unwrap().prepare();
    assert!(probe.finish_remote_landing(&mut parked).is_none());
    assert!(!probe.core.remote_waiting(), "the merge parks");

    let mut planned = clients[0].editor.begin_remote_landing().unwrap().prepare();
    assert!(set_value(&mut clients[1].editor.core, r3, "22p"));
    publish_without_landing(&mut clients, &mut server, 1);
    let a = &mut clients[0].editor;
    assert!(a.finish_remote_landing(&mut planned).is_none());
    assert!(a.core.remote_waiting(), "retried for the newer change");
}

/// Add a copy of a wire anchored to `symbol`, if it has one.
fn copy_a_wire_of(core: &mut EditorCore, symbol: SymbolId) -> bool {
    let Some(sheet) = sheet_of(core, symbol) else {
        return false;
    };
    let Some(path) = crate::core::affected_wire_paths(core.document(), symbol)
        .into_iter()
        .next()
    else {
        return false;
    };
    replace(core, |doc| {
        let paths = &mut doc.sheets.get_mut(&sheet).unwrap().wire_paths;
        let mut copy = paths[&path].clone();
        copy.id = crate::core::WirePathId::new(Uuid::from_u128(0x7e57));
        let renamed: std::collections::BTreeMap<_, _> = copy
            .edges
            .into_values()
            .enumerate()
            .map(|(n, mut edge)| {
                edge.id = crate::core::WireEdgeId::new(Uuid::from_u128(0x7e58 + n as u128));
                (edge.id, edge)
            })
            .collect();
        copy.edge_order = renamed.keys().copied().collect();
        copy.edges = renamed;
        paths.insert(copy.id, copy);
    })
}

/// A remote change of `count` symbol values, written `tag`.
fn value_ops(ids: &[SymbolId], count: usize, tag: &str) -> Vec<SchematicOp> {
    ids.iter()
        .take(count)
        .map(|id| SchematicOp::Set {
            key: SchematicKey::Symbol(*id),
            reg: crate::ops::schematic::SchematicReg::SymbolValue(Some(tag.to_owned())),
            base_rev: 0,
        })
        .collect()
}

fn percentile(samples: &mut [Duration], percent: usize) -> Duration {
    samples.sort();
    samples[(samples.len() * percent / 100).min(samples.len() - 1)]
}

/// The frame's share of a landing (begin plus finish) and the worker's
/// (prepare), for one op and for 500 ops on the 2,100-symbol fixture T2.3
/// measured on; and a local commit, for comparison. Fails when the frame's
/// p95 is over 4 ms. Run with
/// `cargo test -p tokito-schematic-engine --release remote_landing_cost -- --ignored --nocapture`.
#[test]
#[ignore = "timing: run in release on a quiet machine"]
fn remote_landing_cost_on_a_large_design() {
    const FRAME_BUDGET: Duration = Duration::from_millis(4);
    let copies = std::env::var("TOKITO_OP_CAPTURE_COPIES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(300);
    let document = tiled(copies);
    let base = open(&document);
    let start = synced_projection(base.core.document());
    let ids: Vec<SymbolId> = symbols(&base.core);
    {
        let mut editor = open(&document);
        let mut commits = Vec::new();
        let mut undos = Vec::new();
        for round in 0..20u64 {
            let symbol = ids[(round as usize * 37) % ids.len()];
            let t = Instant::now();
            set_value(&mut editor.core, symbol, &format!("local{round}"));
            editor.restore_projection_from_core();
            commits.push(t.elapsed());
            let t = Instant::now();
            editor.undo();
            undos.push(t.elapsed());
        }
        println!(
            "local value commit + re-projection: median {:?} p95 {:?}; undo median {:?} p95 {:?}",
            percentile(&mut commits, 50),
            percentile(&mut commits, 95),
            percentile(&mut undos, 50),
            percentile(&mut undos, 95)
        );
    }
    let mut worst = Duration::ZERO;
    for count in [1usize, 500] {
        let mut frames = Vec::new();
        let mut workers = Vec::new();
        for round in 0..20u64 {
            let mut editor = open(&document);
            editor.core.start_replica(&start, 0);
            editor
                .apply_confirmed(tx(1, false, value_ops(&ids, count, &format!("{round}kz"))))
                .unwrap();
            editor.rebase(Vec::new(), 0);
            let t = Instant::now();
            let landing = editor.begin_remote_landing().unwrap();
            let begin = t.elapsed();
            let t = Instant::now();
            let mut prepared = std::thread::spawn(move || landing.prepare())
                .join()
                .unwrap();
            workers.push(t.elapsed());
            let t = Instant::now();
            let landed = editor.finish_remote_landing(&mut prepared);
            frames.push(begin + t.elapsed());
            // What it replaced is dropped off the frame, as the app does.
            std::thread::spawn(move || drop(prepared));
            assert!(landed.is_some_and(|landed| landed.shows_on(&editor.active_sheet_id)));
        }
        let p95 = percentile(&mut frames, 95);
        worst = worst.max(p95);
        println!(
            "remote landing of {count} op(s) on {} symbols: frame median {:?} p95 {p95:?}; off the frame median {:?} p95 {:?}",
            ids.len(),
            percentile(&mut frames, 50),
            percentile(&mut workers, 50),
            percentile(&mut workers, 95)
        );
    }
    assert!(
        worst <= FRAME_BUDGET,
        "a landing took {worst:?} of the frame at p95, over {FRAME_BUDGET:?}"
    );
}

/// A design's first time live with an empty account (cloud sync T2.2): the
/// replica starts at the blank document, marked, and the requeue sends the
/// whole design as creates, which the blank document takes; nothing lands
/// over it meanwhile.
#[test]
fn a_first_upload_goes_up_as_creates_and_nothing_lands_over_it() {
    let mut editor = open(&fixture());
    let document = editor.core.document().clone();
    editor
        .core
        .start_replica_marked(&CoreDocument::empty(), 0, Some(&[]));
    assert_eq!(editor.queued_mark(), 0, "held until the requeue");
    let ops = editor.unqueued(&[]);
    assert!(!ops.is_empty());
    assert!(
        ops.iter()
            .all(|op| matches!(op, SchematicOp::Put { base_rev: None, .. })),
        "every object goes up as a create"
    );
    let mut blank = CoreDocument::empty();
    apply(
        &mut blank,
        ops.clone(),
        VersionCheck::LastWriterWins(&Revs::new()),
        0,
    )
    .expect("the blank document takes the creates");
    assert_eq!(synced_projection(&blank), synced_projection(&document));
    // The upload is pending until answered: a rebase keeps the document.
    let mark = editor.queued_mark();
    editor.rebase(vec![ops], mark);
    assert!(editor.begin_remote_landing().is_none_or(|landing| {
        let mut prepared = landing.prepare();
        editor.finish_remote_landing(&mut prepared).is_none()
    }));
    assert_eq!(
        synced_projection(editor.core.document()),
        synced_projection(&document)
    );
}

/// tokito#1462: this editor's own confirmed transactions are in its
/// document already, so a document that had landed everything stays landed
/// through them; a change from someone else still waiting stops that until
/// it lands. A save records it, so a reopen never takes this editor's own
/// writes for what its saved document lacks.
#[test]
fn own_confirms_keep_a_landed_document_landed() {
    let mut editor = open(&fixture());
    let confirmed = editor.core.document().clone();
    editor.core.start_replica(&confirmed, 0);
    editor.rebase(Vec::new(), 0);
    land(&mut editor);
    assert_eq!(editor.core.landed_seq(), Some(0));
    let r1 = by_reference(&editor.core, "R1");
    let r2 = unrelated(&editor.core, r1);
    let own = |editor: &mut SchematicEditor, value: &str| {
        assert!(set_value(&mut editor.core, r2, value));
        editor.core.captured_ops().concat()
    };
    let ops = own(&mut editor, "mine 1");
    editor.apply_confirmed(tx(1, true, ops)).unwrap();
    assert_eq!(editor.core.landed_seq(), Some(1), "own: still landed");

    let theirs = SchematicOp::Set {
        key: SchematicKey::Symbol(r1),
        reg: crate::ops::schematic::SchematicReg::SymbolValue(Some("theirs".into())),
        base_rev: 0,
    };
    editor.apply_confirmed(tx(2, false, vec![theirs])).unwrap();
    let ops = own(&mut editor, "mine 2");
    editor.apply_confirmed(tx(3, true, ops)).unwrap();
    assert_eq!(
        editor.core.landed_seq(),
        Some(1),
        "someone else's change waits to land"
    );
    // The connection rebases after a change from someone else; no landing
    // runs before it.
    editor.rebase(Vec::new(), 0);
    land(&mut editor);
    assert_eq!(editor.core.landed_seq(), Some(3));
}

/// An own transaction the server stored differently holds `landed_seq`
/// back until what it changed lands.
#[test]
fn a_differing_own_transaction_holds_landed_seq_until_it_lands() {
    let mut editor = landed_editor();
    let ids = symbols(&editor.core);
    editor
        .apply_confirmed(tx(1, true, value_ops(&ids, 1, "mine")))
        .unwrap();
    assert_eq!(editor.core.landed_seq(), Some(1), "as sent: still landed");
    editor
        .apply_confirmed(Confirm {
            sent: Some(value_ops(&ids, 2, "sent")),
            ..tx(2, false, value_ops(&ids, 2, "stored"))
        })
        .unwrap();
    assert_eq!(
        editor.core.landed_seq(),
        Some(1),
        "what the server changed has not landed"
    );
    editor.rebase(Vec::new(), 0);
    land(&mut editor);
    assert_eq!(editor.core.landed_seq(), Some(2));
}

/// Between a confirm that is not this client's own as sent and the
/// connection's rebase no landing runs: it would read marks that still
/// describe the writes the confirm answered.
#[test]
fn nothing_lands_between_a_differing_confirm_and_its_rebase() {
    let mut editor = landed_editor();
    let ids = symbols(&editor.core);
    editor
        .apply_confirmed(Confirm {
            sent: Some(value_ops(&ids, 3, "sent")),
            ..tx(1, false, value_ops(&ids, 3, "stored"))
        })
        .unwrap();
    assert!(!editor.core.remote_waiting(), "the rebase is due first");
    assert!(editor.begin_remote_landing().is_none(), "nothing lands");
    editor.rebase(Vec::new(), 0);
    assert!(editor.core.remote_waiting());
    assert!(land(&mut editor).is_some(), "after the rebase it lands");
}

/// Of an own transaction of about 50 ops the server changed one: only that
/// object counts as unlanded, the other 49 are in the document as sent.
#[test]
fn a_large_own_tx_with_one_renumber_unlands_one_key() {
    let mut editor = landed_editor();
    let ids = symbols(&editor.core);
    let count = ids.len().min(50);
    assert!(count > 3, "the fixture has parts enough: {}", ids.len());
    let sent = value_ops(&ids, count, "sent");
    let mut stored = sent.clone();
    stored[3] = value_ops(&ids, count, "renumbered")[3].clone();
    editor
        .apply_confirmed(Confirm {
            sent: Some(sent),
            ..tx(1, false, stored)
        })
        .unwrap();
    let replica = editor.core.replica().unwrap();
    assert_eq!(replica.unlanded.len(), 1, "one key");
    assert!(replica
        .unlanded
        .get(&SchematicKey::Symbol(ids[3]))
        .is_some());
}

/// E6b D2: a restart. An own transaction with no known send comes with its
/// notes: the renumber of my create stays mine, so its undo is not skipped.
#[test]
fn a_renumbered_create_with_no_known_send_is_still_mine() {
    let mut editor = landed_editor();
    let r1 = by_reference(&editor.core, "R1");
    let at = position(&editor.core, r1).unwrap();
    let b = place_like(
        &mut editor.core,
        r1,
        "R77",
        0xB077,
        Point::new(at.x + 9_000, at.y + 6_000),
    )
    .unwrap();
    let sheet = sheet_of(&editor.core, b).unwrap();
    let mut item = editor.core.document().sheets[&sheet].symbols[&b].clone();
    item.reference = "R78".into();
    let stored = vec![SchematicOp::Put {
        key: SchematicKey::Symbol(b),
        value: crate::ops::schematic::SchematicValue::Symbol(crate::ops::schematic::OnSheet {
            sheet,
            item,
        }),
        base_rev: None,
    }];
    let notes = Notes {
        renumbered: vec![crate::ops::repair::Renumbered {
            symbol: b,
            from: "R77".into(),
            to: "R78".into(),
        }],
        ..Notes::default()
    };
    // The placement was sent (and is answered below): queued, as in a restart.
    editor.core.discard_captured();
    editor
        .apply_confirmed(Confirm {
            notes: Some(notes),
            ..tx(1, false, stored)
        })
        .unwrap();
    let clock = editor.core.local_clock();
    editor.core.note_queued(clock);
    let mark = editor.queued_mark();
    editor.rebase(Vec::new(), mark);
    land(&mut editor);
    assert_eq!(reference_of(&editor.core, b), "R78");
    let outcome = editor.undo().expect("a press");
    assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
    assert!(!symbols(&editor.core).contains(&b));
}

/// A token is judged against the document as it will be once input ends
/// (the pending stage discarded), not the staged one: a write to a part that
/// exists only in the stage is refused.
#[test]
fn can_reapply_reads_the_document_before_the_stage() {
    let source = fixture();
    let mut core = EditorCore::from_v2(&source).unwrap();
    let r1 = by_reference(&core, "R1");
    let mut staged = source.clone();
    let mut extra = staged.symbols[0].clone();
    extra.id = Uuid::from_u128(0x57A6);
    extra.ref_des = "R9999".into();
    staged.symbols.push(extra);
    core.stage_v2(&staged).unwrap();
    assert!(core.has_pending_stage());
    let staged_only = SymbolId::new(Uuid::from_u128(0x57A6));
    assert!(symbols(&core).contains(&staged_only), "the stage holds it");
    let value = |symbol: SymbolId| {
        vec![SchematicOp::Set {
            key: SchematicKey::Symbol(symbol),
            reg: crate::ops::schematic::SchematicReg::SymbolValue(Some("v".into())),
            base_rev: 0,
        }]
    };
    assert!(core.can_reapply(&value(r1)), "R1 is in both");
    assert!(
        !core.can_reapply(&value(staged_only)),
        "a part only the stage holds is not in the document it falls back to"
    );
}

/// A teammate overwrites my renumbered part while a landing is prepared:
/// the renumber lands without the name it held, so the one-author guess
/// must not name X (whose change shares the landing) for it.
#[test]
fn my_renumbered_part_overwritten_mid_landing_is_named_for_no_guess() {
    let mut editor = landed_editor();
    let r1 = by_reference(&editor.core, "R1");
    let r2 = unrelated(&editor.core, r1);
    let at = position(&editor.core, r1).unwrap();
    let b = place_like(
        &mut editor.core,
        r1,
        "R77",
        0xB077,
        Point::new(at.x + 9_000, at.y + 6_000),
    )
    .unwrap();
    let sheet = sheet_of(&editor.core, b).unwrap();
    let mut item = editor.core.document().sheets[&sheet].symbols[&b].clone();
    item.reference = "R78".into();
    let stored = vec![SchematicOp::Put {
        key: SchematicKey::Symbol(b),
        value: crate::ops::schematic::SchematicValue::Symbol(crate::ops::schematic::OnSheet {
            sheet,
            item,
        }),
        base_rev: None,
    }];
    let notes = Notes {
        renumbered: vec![crate::ops::repair::Renumbered {
            symbol: b,
            from: "R77".into(),
            to: "R78".into(),
        }],
        ..Notes::default()
    };
    let value = |symbol: SymbolId, text: &str| SchematicOp::Set {
        key: SchematicKey::Symbol(symbol),
        reg: crate::ops::schematic::SchematicReg::SymbolValue(Some(text.into())),
        base_rev: 0,
    };
    // The placement was sent and answered with a renumber: mine (seq 1).
    editor.core.discard_captured();
    editor
        .apply_confirmed(Confirm {
            notes: Some(notes),
            ..tx(1, false, stored)
        })
        .unwrap();
    let clock = editor.core.local_clock();
    editor.core.note_queued(clock);
    // X's change (seq 2).
    editor
        .apply_confirmed(Confirm {
            actor: Some(account_of_a()),
            ..tx(2, false, vec![value(r2, "x's")])
        })
        .unwrap();
    let mark = editor.queued_mark();
    editor.rebase(Vec::new(), mark);
    let landing = editor.begin_remote_landing().expect("a landing starts");
    let mut prepared = std::thread::spawn(move || landing.prepare())
        .join()
        .unwrap();
    // B writes the renumbered part while the landing waits to finish (seq 3).
    editor
        .apply_confirmed(Confirm {
            actor: Some(account_of_b()),
            ..tx(3, false, vec![value(b, "k")])
        })
        .unwrap();
    let mark = editor.queued_mark();
    editor.rebase(Vec::new(), mark);
    let landed = editor
        .finish_remote_landing(&mut prepared)
        .expect("the landing finishes");
    assert_ne!(
        landed.by.get(&SchematicKey::Symbol(b)),
        Some(&account_of_a()),
        "X is not named for B's overwrite of my part"
    );
}

/// The account client 0 acts as.
fn account_of_a() -> Uuid {
    actor_of(0)
}

/// A part of mine that a teammate moved after the server renumbered it is
/// theirs to keep: my undo skips it and says who moved it.
#[test]
fn my_renumbered_part_a_teammate_moved_skips_naming_them() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let at = position(&clients[0].editor.core, r1).unwrap();
    let used: Vec<String> = symbols(&clients[0].editor.core)
        .into_iter()
        .map(|s| reference_of(&clients[0].editor.core, s))
        .collect();
    let next = crate::ops::refdes::next_free("R", used.iter().map(String::as_str));
    let b_new = SymbolId::new(Uuid::from_u128(0xB001));
    assert!(place_like(
        &mut clients[0].editor.core,
        r1,
        &next,
        0xA001,
        Point::new(at.x + 6_000, at.y + 6_000)
    )
    .is_some());
    assert!(place_like(
        &mut clients[1].editor.core,
        r1,
        &next,
        0xB001,
        Point::new(at.x + 9_000, at.y + 6_000)
    )
    .is_some());
    clients[1].save();
    publish(&mut clients, &mut server, 0);
    while clients[1].sent < clients[1].queue.len() {
        clients[1].send(&mut server);
    }
    clients[0].catch_up(&server);
    assert!(drag(&mut clients[0].editor.core, b_new, 3));
    publish_without_landing(&mut clients, &mut server, 0);
    land(&mut clients[1].editor).expect("A's move lands on B");
    let outcome = clients[1].editor.undo().expect("a press");
    assert_eq!(outcome.skipped.len(), 1, "{:?}", outcome.skipped);
    assert_eq!(outcome.skipped[0].by, Some(account_of_a()));
    assert!(
        symbols(&clients[1].editor.core).contains(&b_new),
        "the part survives"
    );
}

/// A committed transaction the confirmed copy cannot take (a second first
/// upload of one design) is skipped, leaving the copy as it was: every
/// replica skips it the same way, so they still agree, and the connection
/// goes on (cloud sync T2.2).
#[test]
fn a_committed_transaction_that_cannot_apply_is_skipped() {
    let mut editor = open(&fixture());
    let confirmed = editor.core.document().clone();
    editor.core.start_replica(&confirmed, 0);
    let again = crate::ops::diff(&CoreDocument::empty(), &confirmed, &Revs::new());
    assert_eq!(
        editor.apply_confirmed(tx(1, false, again)),
        Ok(false),
        "skipped, not failed, and reported"
    );
    let replica = editor.core.replica().unwrap();
    assert_eq!(replica.seq(), 1);
    assert_eq!(
        synced_projection(replica.confirmed()),
        synced_projection(&confirmed)
    );
}

#[test]
fn item_refs_name_each_kind_the_canvas_shows() {
    use crate::engine::editor::undo_outcome::{item_ref, ItemKind};
    let mut editor = open(&fixture());
    // The fixture has no net label: add one.
    let label_id = crate::core::LabelId::new(Uuid::from_u128(0x1abe1));
    assert!(replace(&mut editor.core, |doc| {
        let sheet = doc.sheets.values_mut().next().unwrap();
        sheet.labels.insert(
            label_id,
            crate::core::NetLabel {
                kicad_global_scope: false,
                text_height_nm: None,
                shape: None,
                id: label_id,
                name: "SIG_TEST".into(),
                kind: crate::core::NetLabelKind::Local,
                position: Point::new(1_000, 1_000),
                orientation: crate::core::Orientation::Left,
            },
        );
    }));
    editor.restore_projection_from_core();
    let doc = editor.core.document().clone();

    let symbol = doc
        .sheets
        .values()
        .flat_map(|sheet| sheet.symbols.values())
        .find(|symbol| {
            editor
                .symbols
                .iter()
                .any(|sym| sym.uid == symbol.id.into_uuid())
        })
        .expect("a projected symbol");
    let got = item_ref(&doc, &SchematicKey::Symbol(symbol.id), Some(&editor)).unwrap();
    assert_eq!(got.kind, ItemKind::Part);
    assert_eq!(got.label.as_deref(), Some(symbol.reference.as_str()));
    assert_eq!(got.canvas_id, Some(symbol.id.into_uuid()));
    let world = got.last_world.unwrap();
    assert!(world[0] < world[2]);

    let port = doc
        .sheets
        .values()
        .flat_map(|sheet| sheet.power_ports.values())
        .next()
        .expect("a power port");
    let got = item_ref(&doc, &SchematicKey::PowerPort(port.id), Some(&editor)).unwrap();
    assert_eq!(got.kind, ItemKind::Part);
    assert_eq!(got.label.as_deref(), Some(port.name.as_str()));
    assert_eq!(got.canvas_id, Some(port.id.into_uuid()));

    let path = doc
        .sheets
        .values()
        .flat_map(|sheet| sheet.wire_paths.values())
        .find(|path| !path.edge_order.is_empty())
        .expect("a wire");
    let got = item_ref(&doc, &SchematicKey::WirePath(path.id), Some(&editor)).unwrap();
    assert_eq!(got.kind, ItemKind::Wire);
    assert_eq!(got.canvas_id, Some(path.edge_order[0].into_uuid()));
    let net = path
        .logical_net
        .and_then(|net| doc.logical_nets.get(&net))
        .and_then(|net| net.name.clone());
    assert_eq!(got.label, net);

    let label = doc
        .sheets
        .values()
        .flat_map(|sheet| sheet.labels.values())
        .next()
        .expect("a label");
    let got = item_ref(&doc, &SchematicKey::Label(label.id), Some(&editor)).unwrap();
    assert_eq!(got.kind, ItemKind::Label);
    assert_eq!(got.label.as_deref(), Some(label.name.as_str()));
    assert_eq!(got.canvas_id, Some(label.id.into_uuid()));
}

#[test]
fn a_recreated_key_leaves_no_stale_order_entry() {
    use crate::engine::editor::undo_outcome::{ItemKind, ItemRef, RemovedPlaces};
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
    let recreate = crate::ops::diff(&without, &before, &Revs::new());

    let mut places = RemovedPlaces::default();
    for _ in 0..10 {
        crate::engine::editor::undo_outcome::note_landing(&mut places, &before, &delete);
        crate::engine::editor::undo_outcome::note_landing(&mut places, &without, &recreate);
    }
    crate::engine::editor::undo_outcome::note_landing(&mut places, &before, &delete);
    assert!(places.get(&key).is_some());
    assert_eq!(places.lens(), (1, 1));

    let item = ItemRef {
        canvas_id: None,
        kind: ItemKind::Part,
        label: None,
        sheet: None,
        last_world: Some([0.0; 4]),
    };
    for n in 0..1023u128 {
        places.insert(
            SchematicKey::Symbol(SymbolId::new(Uuid::from_u128(n + 1))),
            item.clone(),
        );
    }
    assert!(places.get(&key).is_some(), "the key was not evicted early");
}

#[test]
fn a_fully_kept_press_returns_an_outcome() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    assert!(drag(&mut clients[0].editor.core, r2, 2));
    publish(&mut clients, &mut server, 0);
    assert!(drag(&mut clients[1].editor.core, r2, 3));
    publish(&mut clients, &mut server, 1);

    let outcome = clients[0].editor.undo().expect("a press");
    assert!(outcome.applied.is_empty());
    assert!(
        outcome
            .skipped
            .iter()
            .any(|skip| skip.item.canvas_id == Some(r2.into_uuid())),
        "the kept part is named"
    );
}

#[test]
fn the_test_hook_lands_a_write_with_its_author() {
    let mut editor = open(&fixture());
    let r1 = by_reference(&editor.core, "R1");
    let at = position(&editor.core, r1).unwrap();
    let far = Point::new(at.x + 6_000, at.y + 6_000);
    let r5 = place_like(&mut editor.core, r1, "R5", 0x5555, far).unwrap();
    let sheet = sheet_of(&editor.core, r5).unwrap();
    let before = editor.core.document().clone();
    let mut moved = before.clone();
    moved
        .sheets
        .get_mut(&sheet)
        .unwrap()
        .symbols
        .get_mut(&r5)
        .unwrap()
        .position = Point::new(far.x + 400, far.y);
    let ops = crate::ops::diff(&before, &moved, &Revs::new());
    let landed = editor.land_remote_for_test(ops, account_of_b());
    assert_eq!(
        landed.by.get(&SchematicKey::Symbol(r5)),
        Some(&account_of_b())
    );
    assert_eq!(
        position(&editor.core, r5),
        Some(Point::new(far.x + 400, far.y))
    );

    let outcome = editor.undo().expect("a press");
    assert_eq!(outcome.skipped.len(), 1);
    assert_eq!(outcome.skipped[0].by, Some(account_of_b()));
}

#[test]
fn projection_units_are_core_points() {
    let editor = open(&fixture());
    let r1 = by_reference(&editor.core, "R1");
    let at = position(&editor.core, r1).unwrap();
    let sym = editor
        .symbols
        .iter()
        .find(|sym| sym.uid == r1.into_uuid())
        .expect("R1 is on the active sheet");
    assert_eq!((sym.pos.x, sym.pos.y), (at.x as f32, at.y as f32));
}

#[test]
fn a_delete_landing_frees_my_pending_wire() {
    use crate::core::Anchor;
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let seed = 0x6e57_0000_u128;
    assert!(wire_to(&mut clients[0].editor.core, r1, seed));
    let path = crate::core::WirePathId::new(Uuid::from_u128(seed));
    let end_before = clients[0]
        .editor
        .core
        .document()
        .sheets
        .values()
        .find_map(|sheet| sheet.wire_paths.get(&path))
        .and_then(|wire| wire.edges.values().next())
        .map(|edge| edge.end.position)
        .unwrap();
    clients[0].save();
    assert!(delete_symbol(&mut clients[1].editor.core, r1));
    publish_without_landing(&mut clients, &mut server, 1);
    let landed = land(&mut clients[0].editor).expect("the delete lands");
    let wire_key = SchematicKey::WirePath(path);
    assert!(landed.changed.contains(&wire_key), "the repaired wire");
    assert_eq!(
        landed.by.get(&wire_key),
        Some(&account_of_b()),
        "the repair carries its deleter"
    );
    let queued = clients[0].queue.len();
    clients[0].save();
    assert_eq!(
        clients[0].queue.len(),
        queued,
        "the landing queues no edit of mine"
    );

    let a = &mut clients[0].editor;
    assert!(position(&a.core, r1).is_none(), "R1 is gone");
    let wire = a
        .core
        .document()
        .sheets
        .values()
        .find_map(|sheet| sheet.wire_paths.get(&path))
        .expect("my wire stays");
    let edge = wire.edges.values().next().unwrap();
    assert!(
        matches!(edge.end.anchor, Anchor::Free(_)),
        "its end on R1 is free: {:?}",
        edge.end.anchor
    );
    assert!(a.core.document().validate().is_empty());
    assert_eq!(
        edge.end.position, end_before,
        "the free end stays where the pin was"
    );
    assert!(
        a.take_repair_events().is_empty(),
        "a freed wire is not an event"
    );
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
}

#[test]
fn held_removals_of_one_landing_share_their_time() {
    use crate::engine::editor::repairs::RepairEvent;
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = by_reference(&clients[0].editor.core, "R2");
    let both = HashSet::from([r1.into_uuid(), r2.into_uuid()]);
    let a = &mut clients[0].editor;
    assert!(a.begin_primary_symbol_drag(r1.into_uuid(), &both));
    a.move_primary_symbol_drag_by(egui::vec2(40.0, 0.0));
    assert!(delete_symbol(&mut clients[1].editor.core, r1));
    assert!(delete_symbol(&mut clients[1].editor.core, r2));
    publish(&mut clients, &mut server, 1);
    let events = clients[0].editor.take_repair_events();
    let times: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            RepairEvent::RemovedWhile {
                noted: None,
                made_at,
                ..
            } => Some(*made_at),
            _ => None,
        })
        .collect();
    assert_eq!(times.len(), 2, "{events:?}");
    assert_eq!(times[0], times[1]);
}

#[test]
fn a_selected_part_deleted_remotely_is_reported_and_unselected() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let a = &mut clients[0].editor;
    a.selected_sym = Some(r1.into_uuid());
    a.selected_syms.insert(r1.into_uuid());
    assert!(delete_symbol(&mut clients[1].editor.core, r1));
    publish(&mut clients, &mut server, 1);

    let a = &mut clients[0].editor;
    assert!(position(&a.core, r1).is_none());
    let events = a.take_repair_events();
    assert_eq!(events.len(), 1, "{events:?}");
    let crate::engine::editor::repairs::RepairEvent::Removed { item, by } = &events[0] else {
        panic!("a plain removal: {events:?}");
    };
    assert_eq!(item.label.as_deref(), Some("R1"));
    assert_eq!(*by, Some(account_of_b()));
    assert!(a.selected_sym.is_none());
    assert!(a.selected_syms.is_empty(), "it leaves the selection");
    assert!(a.take_repair_events().is_empty(), "drained");
}

#[test]
fn a_later_landing_does_not_churn_the_repaired_wire() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    let seed = 0x6e57_1000_u128;
    assert!(wire_to(&mut clients[0].editor.core, r1, seed));
    let path = crate::core::WirePathId::new(Uuid::from_u128(seed));
    clients[0].save();
    assert!(delete_symbol(&mut clients[1].editor.core, r1));
    publish_without_landing(&mut clients, &mut server, 1);
    let first = land(&mut clients[0].editor).expect("the delete lands");
    assert!(first.changed.contains(&SchematicKey::WirePath(path)));

    // B deletes an unrelated part next: it lands, and the repaired wire and
    // its free node are not touched again. Unheld, the free node's delete
    // would refuse the merge and hold B's delete back with it.
    assert!(delete_symbol(&mut clients[1].editor.core, r2));
    publish_without_landing(&mut clients, &mut server, 1);
    let nodes = nodes_of(&clients[0].editor.core, path);
    let second = land(&mut clients[0].editor).expect("the unrelated delete lands");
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
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
}

#[test]
fn a_remote_delete_of_a_selected_part_in_my_drag_is_one_notice() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let a = &mut clients[0].editor;
    a.selected_sym = Some(r1.into_uuid());
    a.selected_syms.insert(r1.into_uuid());
    assert!(a.begin_primary_symbol_drag(r1.into_uuid(), &HashSet::from([r1.into_uuid()])));
    a.move_primary_symbol_drag_by(egui::vec2(40.0, 0.0));
    assert!(delete_symbol(&mut clients[1].editor.core, r1));
    publish(&mut clients, &mut server, 1);

    let a = &mut clients[0].editor;
    assert!(position(&a.core, r1).is_none());
    // Exactly one event, the RemovedWhile (not also a plain removal).
    only_removed_while(a);
    assert!(a.selected_sym.is_none());
    assert!(a.selected_syms.is_empty());
}

/// A waiting landing keeps the authors of what waited: someone unknown
/// deleted R1 while I was dragging it, so the delete waits; B's later change
/// must not let the landing that brings the delete name B for it.
#[test]
fn a_waiting_nameless_delete_is_not_named_by_a_later_landing() {
    let mut editor = landed_editor();
    let r1 = by_reference(&editor.core, "R1");
    let r2 = unrelated(&editor.core, r1);
    let mut scratch = editor.core.clone();
    assert!(delete_symbol(&mut scratch, r1));
    let delete = scratch.captured_ops().concat();
    let mut scratch = editor.core.clone();
    assert!(set_value(&mut scratch, r2, "b's"));
    let b_change = scratch.captured_ops().concat();
    // My drag of R1, not saved yet.
    assert!(drag(&mut editor.core, r1, 4));
    let clock = editor.core.local_clock();
    let mine = editor.core.captured_ops();
    let rebase = |editor: &mut SchematicEditor, pending: Vec<Vec<SchematicOp>>| {
        let mark = editor.queued_mark();
        editor.rebase(pending, mark);
    };
    // The delete, from no known author, waits behind my write.
    editor.apply_confirmed(tx(1, false, delete)).unwrap();
    rebase(&mut editor, mine.clone());
    land(&mut editor);
    assert!(position(&editor.core, r1).is_some(), "the delete waits");
    // B's change is confirmed after that landing; the delete still waits.
    editor
        .apply_confirmed(Confirm {
            actor: Some(account_of_b()),
            ..tx(2, false, b_change)
        })
        .unwrap();
    // I save and send: my write no longer holds the delete back.
    editor.core.note_queued(clock);
    rebase(&mut editor, mine);
    let landed = land(&mut editor).expect("the delete lands");
    assert!(position(&editor.core, r1).is_none(), "R1 is gone");
    assert_eq!(
        landed.by.get(&SchematicKey::Symbol(r1)),
        None,
        "the author is unknown: B is not named for it"
    );
}

#[test]
fn a_token_that_applies_but_fails_validation_is_gone() {
    use crate::engine::editor::repairs::{PutBackGone, PutBackToken};
    let (_server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let seed = 0x6e57_2000_u128;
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
    // The wire's end is anchored to R1's pin; take both away.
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
    let steps = a.core.undo_len();
    assert!(!a.can_put_back(&token), "it applies but is invalid");
    assert!(matches!(a.put_back(&token), Err(PutBackGone)));
    assert_eq!(a.core.undo_len(), steps, "a refusal changes nothing");
}

#[test]
fn the_test_hook_lands_a_teammates_delete_mid_drag() {
    let (_server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let a = &mut clients[0].editor;
    assert!(a.begin_primary_symbol_drag(r1.into_uuid(), &HashSet::from([r1.into_uuid()])));
    a.move_primary_symbol_drag_by(egui::vec2(40.0, 0.0));
    assert!(a.has_primary_symbol_drag());

    assert!(a.land_remote_delete_for_test(&SchematicKey::Symbol(r1), account_of_b()));
    assert!(!a.has_primary_symbol_drag(), "the drag has ended");
    assert!(position(&a.core, r1).is_none(), "R1 is gone");
    let events = a.take_repair_events();
    assert_eq!(events.len(), 1, "one event: {events:?}");
    let crate::engine::editor::repairs::RepairEvent::RemovedWhile { by, token, .. } = &events[0]
    else {
        panic!("a RemovedWhile: {events:?}");
    };
    assert_eq!(*by, Some(account_of_b()));
    assert!(a.can_put_back(token));
    a.put_back(token).expect("it puts back");
    assert!(position(&a.core, r1).is_some(), "R1 is back");
    assert!(a.core.can_undo());
    assert!(a.undo().is_some());
    assert!(position(&a.core, r1).is_none(), "undo removes it again");
}

#[test]
fn the_test_hook_lands_a_teammates_delete_while_idle() {
    let (_server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let a = &mut clients[0].editor;
    a.selected_sym = Some(r1.into_uuid());
    a.selected_syms.insert(r1.into_uuid());
    assert!(a.land_remote_delete_for_test(&SchematicKey::Symbol(r1), account_of_b()));
    assert!(position(&a.core, r1).is_none(), "R1 is gone");
    let events = a.take_repair_events();
    assert_eq!(events.len(), 1, "one event: {events:?}");
    assert!(
        matches!(
            &events[0],
            crate::engine::editor::repairs::RepairEvent::Removed { by: Some(by), .. }
                if *by == account_of_b()
        ),
        "{events:?}"
    );
}

#[test]
fn the_group_hook_lands_one_teammate_delete_of_two_parts_mid_drag() {
    let (_server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = by_reference(&clients[0].editor.core, "R2");
    let a = &mut clients[0].editor;
    let both = HashSet::from([r1.into_uuid(), r2.into_uuid()]);
    assert!(a.begin_primary_symbol_drag(r1.into_uuid(), &both));
    a.move_primary_symbol_drag_by(egui::vec2(40.0, 0.0));
    assert!(a.has_primary_symbol_drag());
    let seq_before = a.core.replica().unwrap().seq();

    assert!(a.land_remote_deletes_for_test(
        &[SchematicKey::Symbol(r1), SchematicKey::Symbol(r2)],
        account_of_b()
    ));
    assert_eq!(
        a.core.replica().unwrap().seq(),
        seq_before + 1,
        "one teammate transaction"
    );
    assert!(!a.has_primary_symbol_drag(), "the drag has ended");
    assert!(position(&a.core, r1).is_none(), "R1 is gone");
    assert!(position(&a.core, r2).is_none(), "R2 is gone");
    let events = a.take_repair_events();
    let tokens: Vec<_> = events
        .iter()
        .map(|event| match event {
            crate::engine::editor::repairs::RepairEvent::RemovedWhile { by, token, .. } => {
                assert_eq!(*by, Some(account_of_b()));
                token.clone()
            }
            other => panic!("a RemovedWhile: {other:?}"),
        })
        .collect();
    assert_eq!(tokens.len(), 2, "one RemovedWhile per part: {events:?}");
    for token in &tokens {
        assert!(a.can_put_back(token));
        a.put_back(token).expect("it puts back");
    }
    assert!(position(&a.core, r1).is_some(), "R1 is back");
    assert!(position(&a.core, r2).is_some(), "R2 is back");
}

#[test]
fn renumbered_note_names_the_parts() {
    use crate::engine::editor::repairs::RepairEvent;
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let at = position(&clients[0].editor.core, r1).unwrap();
    let existing: Vec<String> = symbols(&clients[0].editor.core)
        .into_iter()
        .map(|s| reference_of(&clients[0].editor.core, s))
        .collect();
    let next = crate::ops::refdes::next_free("R", existing.iter().map(String::as_str));
    let (prefix, n) = crate::ops::refdes::split(&next).unwrap();
    let to = format!("{prefix}{}", n + 1);
    let b_new = SymbolId::new(Uuid::from_u128(0xB001));
    assert!(place_like(
        &mut clients[0].editor.core,
        r1,
        &next,
        0xA001,
        Point::new(at.x + 6_000, at.y + 6_000)
    )
    .is_some());
    assert!(place_like(
        &mut clients[1].editor.core,
        r1,
        &next,
        0xB001,
        Point::new(at.x + 9_000, at.y + 6_000)
    )
    .is_some());
    clients[1].save();
    publish(&mut clients, &mut server, 0);
    settle(&mut clients, &mut server);
    let renumbers =
        |events: Vec<RepairEvent>| -> Vec<Vec<crate::engine::editor::repairs::RenumberedPart>> {
            events
                .into_iter()
                .filter_map(|event| match event {
                    RepairEvent::Renumbered { parts } => Some(parts),
                    _ => None,
                })
                .collect()
        };
    let b = renumbers(clients[1].editor.take_repair_events());
    assert_eq!(b.len(), 1, "{b:?}");
    assert_eq!(b[0].len(), 1);
    assert_eq!(b[0][0].item.canvas_id, Some(b_new.into_uuid()));
    assert_eq!(b[0][0].from, next);
    assert_eq!(b[0][0].to, to);
    assert!(renumbers(clients[0].editor.take_repair_events()).is_empty());
}

#[test]
fn name_taken_refusal_becomes_an_event_for_the_segments_net() {
    use crate::core::NetId;
    use crate::engine::editor::repairs::RepairEvent;
    let (mut server, mut clients) = pair();
    let known =
        |core: &EditorCore, net: Uuid| core.document().logical_nets.contains_key(&NetId::new(net));
    let mut picked: Vec<(Uuid, Uuid)> = Vec::new();
    for seg in &clients[0].editor.wire_segments {
        if known(&clients[0].editor.core, seg.net_id)
            && picked.iter().all(|(_, net)| *net != seg.net_id)
        {
            picked.push((seg.id, seg.net_id));
        }
    }
    assert!(picked.len() >= 2, "the fixture has two nets with segments");
    let ((seg_a, net_a), (_, net_b)) = (picked[0], picked[1]);
    assert!(replace(&mut clients[1].editor.core, |doc| {
        doc.logical_nets.get_mut(&NetId::new(net_b)).unwrap().name = Some("X9NET".into());
    }));
    publish(&mut clients, &mut server, 1);
    assert!(replace(&mut clients[0].editor.core, |doc| {
        doc.logical_nets.get_mut(&NetId::new(net_a)).unwrap().name = Some("X9NET".into());
    }));
    publish(&mut clients, &mut server, 0);
    settle(&mut clients, &mut server);
    let events = clients[0].editor.take_repair_events();
    assert!(
        events.iter().any(|event| matches!(
            event,
            RepairEvent::NetNameTaken { net, typed } if *net == net_a && typed == "X9NET"
        )),
        "{events:?}"
    );
    let seg = clients[0]
        .editor
        .wire_segments
        .iter()
        .find(|s| s.id == seg_a)
        .unwrap();
    assert_eq!(seg.net_id, net_a, "the inspector's key");
}

#[test]
fn a_mixed_note_lists_kept_then_unsure() {
    use crate::engine::editor::undo_outcome::SkipWhy;
    use crate::ops::repair::Kept;
    let (_server, mut clients) = pair();
    let a = &mut clients[0].editor;
    let r1 = by_reference(&a.core, "R1");
    let r2 = by_reference(&a.core, "R2");
    let mut note = unsure_note(
        crate::ops::DocKind::Schematic,
        vec![SchematicKey::Symbol(r1)],
        Vec::new(),
    );
    note.notes.kept = vec![
        Kept {
            key: SchematicKey::Symbol(r2),
            by: Some(account_of_b()),
            removed: false,
        },
        Kept {
            key: SchematicKey::Symbol(r1),
            by: Some(account_of_b()),
            removed: false,
        },
    ];
    a.apply_live_note(&note, Instant::now());
    let corrections = a.take_undo_corrections();
    // Kept first, in the note's order; the same item may be kept and unsure.
    let seen: Vec<(Option<String>, SkipWhy)> = corrections
        .iter()
        .map(|c| (c.item.label.clone(), c.why))
        .collect();
    assert_eq!(
        seen,
        vec![
            (Some("R2".to_string()), SkipWhy::Changed),
            (Some("R1".to_string()), SkipWhy::Changed),
            (Some("R1".to_string()), SkipWhy::Unsure),
        ]
    );
}

#[test]
fn a_pcb_unsure_note_is_left() {
    let (_server, mut clients) = pair();
    let a = &mut clients[0].editor;
    let r1 = by_reference(&a.core, "R1");
    let note = unsure_note(
        crate::ops::DocKind::Pcb,
        vec![SchematicKey::Symbol(r1)],
        Vec::new(),
    );
    a.apply_live_note(&note, Instant::now());
    assert!(a.take_undo_corrections().is_empty());
}

/// A replica whose document lacks one part the confirmed copy has (a
/// teammate's delete landed, their undo created it again).
fn orphan_case() -> (
    crate::engine::editor::live_replica::LiveReplica,
    CoreDocument,
    SchematicKey,
) {
    let core = EditorCore::from_v2(&fixture()).unwrap();
    let replica = crate::engine::editor::live_replica::LiveReplica::new(core.document(), 0);
    let confirmed = replica.confirmed().clone();
    let (key, doc) = symbols(&core)
        .into_iter()
        .find_map(|symbol| {
            let key = SchematicKey::Symbol(symbol);
            let mut doc = confirmed.clone();
            apply(
                &mut doc,
                vec![SchematicOp::Delete {
                    key: key.clone(),
                    base_rev: 0,
                }],
                VersionCheck::Skip,
                0,
            )
            .ok()?;
            Some((key, doc))
        })
        .expect("a part deletes on its own");
    (replica, doc, key)
}

fn value_set(key: &SchematicKey) -> SchematicOp {
    SchematicOp::Set {
        key: key.clone(),
        reg: crate::ops::schematic::SchematicReg::SymbolValue(Some("b".into())),
        base_rev: 0,
    }
}

fn create_at(ops: &[SchematicOp], key: &SchematicKey) -> usize {
    ops.iter()
        .position(|op| op.key() == key && matches!(op, SchematicOp::Put { base_rev: None, .. }))
        .expect("the create lands")
}

/// Review F1 (converge-undo): the rebase read the outbox while the document
/// still held the part; the delete landed after it (a landing prepared
/// before the rebase). The create still lands with the outbox's writes.
#[test]
fn a_delete_landed_after_the_rebase_still_brings_the_writes_with_the_create() {
    let (mut replica, doc, key) = orphan_case();
    let set = value_set(&key);
    let mark = replica.queued_mark();
    replica.rebase(&[vec![set.clone()]], mark);
    let plan = replica.basis().plan(&doc);
    let at = create_at(&plan.ops, &key);
    assert_eq!(plan.ops.get(at + 1), Some(&set));
}

/// Review F2 (converge-undo): a whole replace in the outbox (kinds without
/// registers: nodes, no-connects, bus entries) under a landed delete; the
/// create from elsewhere lands with it and the writes after it.
#[test]
fn a_create_under_a_queued_whole_replace_lands_with_it() {
    let (mut replica, doc, key) = orphan_case();
    let Some(SchematicOp::Put { value, .. }) =
        crate::ops::diff(&doc, replica.confirmed(), &Revs::new())
            .into_iter()
            .find(|op| *op.key() == key)
    else {
        panic!("the part's create");
    };
    let replace = SchematicOp::Put {
        key: key.clone(),
        value,
        base_rev: Some(0),
    };
    let set = value_set(&key);
    let mark = replica.queued_mark();
    replica.rebase(&[vec![replace.clone(), set.clone()]], mark);
    let plan = replica.basis().plan(&doc);
    let at = create_at(&plan.ops, &key);
    assert_eq!(plan.ops.get(at + 1..at + 3), Some(&[replace, set][..]));
}

/// Two people put a power port on the same bare pin before either lands the
/// other's: each commit draws the pin's naming stub (`ensure_terminal_anchor`)
/// into the document. The second transaction must still apply on the
/// server, the other edit it carries with it.
#[test]
fn two_naming_stubs_on_one_bare_pin_both_apply() {
    use crate::layout::canvas::{
        display_pins_for_symbol, point_exactly_on_segment, symbol_pin_world, PowerSymbol,
    };
    // The fixture wires every pin: free one first (its wires go).
    let mut base = open(&fixture());
    let pin = base
        .symbols
        .iter()
        .flat_map(|sym| {
            display_pins_for_symbol(sym, &base.wire_segments)
                .into_iter()
                .map(move |pin| symbol_pin_world(sym, &pin))
        })
        .find(|at| {
            !base
                .power_symbols
                .iter()
                .map(|p| p.pos)
                .chain(base.net_labels.iter().map(|l| l.pos))
                .any(|t| t.distance(*at) < 1.0)
        })
        .expect("a pin with nothing named on it");
    base.wire_segments
        .retain(|seg| !point_exactly_on_segment(pin, seg.start, seg.end));
    assert!(base.commit_projection());
    let document = base.core.export_v2().unwrap();
    let mut a = open(&document);
    let mut b = open(&document);
    let mut server = synced_projection(a.core.document());
    let mut ops = Vec::new();
    for (editor, other_edit) in [(&mut a, false), (&mut b, true)] {
        editor.core.set_queueing(true);
        editor.power_symbols.push(PowerSymbol {
            id: Uuid::new_v4(),
            name: "GND".into(),
            pos: pin,
            anchor: None,
        });
        if other_edit {
            editor.symbols[0].value = "an edit of its own".into();
        }
        assert!(editor.commit_projection());
        ops.push(editor.core.captured_ops().concat());
    }
    let stub = |ops: &[SchematicOp]| {
        ops.iter()
            .filter(|op| matches!(op.key(), SchematicKey::WirePath(_)))
            .count()
    };
    assert!(
        stub(&ops[0]) > 0 && stub(&ops[1]) > 0,
        "both commits wrote the stub"
    );
    let mut pipeline = SchematicPipeline::new();
    let author = |client: usize| Author {
        client_id: client_id(client),
        actor: actor_of(client),
        base_seq: 0,
        intent: Intent::Edit,
    };
    pipeline
        .commit(&mut server, ops[0].clone(), author(0), 1)
        .expect("the first lands");
    if let Err(reason) = pipeline.commit(&mut server, ops[1].clone(), author(1), 2) {
        let key = match crate::ops::apply(
            &mut server.clone(),
            ops[1].clone(),
            VersionCheck::LastWriterWins(&Revs::new()),
            0,
        ) {
            Err(crate::ops::ApplyError::Refused { key, .. }) => format!("{key:?}"),
            _ => String::new(),
        };
        panic!("the second transaction was refused: {reason} on {key}");
    }
    assert!(
        server
            .sheets
            .values()
            .flat_map(|sheet| sheet.symbols.values())
            .any(|symbol| symbol.value.as_deref() == Some("an edit of its own")),
        "the second's other edit reached the server"
    );
}

/// A power symbol on a bare pin, its net's name already in the document: its
/// stub joins that net, so the P3 server's `name_taken` has nothing to refuse.
#[test]
fn one_naming_stub_on_a_bare_pin_joins_the_net_of_its_name() {
    use crate::layout::canvas::PowerSymbol;
    let (document, pin) = bare_pin_document();
    let start = EditorCore::from_v2(&document).unwrap();
    let gnd: Vec<_> = start
        .document()
        .logical_nets
        .values()
        .filter(|net| net.name.as_deref() == Some("GND"))
        .map(|net| net.id)
        .collect();
    assert_eq!(gnd.len(), 1, "the fixture has one GND net");
    let mut server = Server::new(start.document());
    let mut clients = vec![Client::new(0, &document, &server)];
    let editor = &mut clients[0].editor;
    editor.power_symbols.push(PowerSymbol {
        id: Uuid::new_v4(),
        name: "GND".into(),
        pos: pin,
        anchor: None,
    });
    assert!(editor.commit_projection());
    settle(&mut clients, &mut server);
    assert!(
        server.log.iter().all(|e| e.reason.is_none()),
        "{:#?}",
        server.log
    );
    assert_converged(&clients, &server);
    let named: Vec<_> = server
        .doc
        .logical_nets
        .values()
        .filter(|net| net.name.as_deref() == Some("GND"))
        .map(|net| net.id)
        .collect();
    assert_eq!(named, gnd, "no second GND net");
    assert!(
        server
            .doc
            .sheets
            .values()
            .flat_map(|s| s.wire_paths.values())
            .filter(|path| path.logical_net == Some(gnd[0]))
            .count()
            > document_paths_on(&start, gnd[0]),
        "the stub is on the GND net"
    );
}

fn document_paths_on(core: &EditorCore, net: crate::core::NetId) -> usize {
    core.document()
        .sheets
        .values()
        .flat_map(|s| s.wire_paths.values())
        .filter(|path| path.logical_net == Some(net))
        .count()
}

#[test]
fn two_naming_stubs_on_one_bare_pin_converge_on_either_server() {
    let (server, clients) = two_on_one_bare_pin();
    assert!(
        server.log.iter().all(|e| e.reason.is_none()),
        "{:#?}",
        server.log
    );
    assert_converged(&clients, &server);
    assert!(server
        .doc
        .sheets
        .values()
        .flat_map(|s| s.symbols.values())
        .any(|s| s.value.as_deref() == Some("an edit of its own")));
}

/// The shrunk case (seed de0a2387…). A adds a sheet, undoes it, lands B's
/// first sheet and redoes it: the redo puts A's sheet back before B's, a
/// sheet-order write A has not sent. B adds a second sheet and sends it; A
/// adds another and lands B's, last, while its order write is unanswered.
/// The account takes B's sheet before A's order write and A's later sheet,
/// so once it answers the order A must move B's sheet before its own.
#[test]
fn regression_sheet_order_held_across_a_remote_sheet() {
    use Step::*;
    run(&[
        Grab(0, 0),
        AddSheet(1),
        Grab(0, 0),
        Save(1),
        Grab(1, 0),
        Send(1),
        AddSheet(0),
        Undo(0),
        CatchUp(0),
        Redo(0),
        Grab(1, 0),
        Grab(0, 0),
        AddSheet(1),
        Send(0),
        Redo(0),
        Move(0, 0),
        Grab(0, 0),
        SaveMarked(1),
        CatchUp(1),
        Send(1),
        AddSheet(0),
        CatchUp(0),
    ]);
}

/// The same, by hand: A holds an unanswered sheet-order write (a redo that
/// put its sheet back before B's), then adds a sheet; B's new sheet,
/// confirmed meanwhile, ends between them, where the account puts it.
#[test]
fn a_remote_sheet_ends_before_my_sheets_added_after_my_held_order() {
    use Step::*;
    run(&[
        AddSheet(1),
        Save(1),
        Send(1),
        AddSheet(0),
        Undo(0),
        CatchUp(0),
        Redo(0),
        AddSheet(1),
        Save(1),
        Send(1),
        AddSheet(0),
        CatchUp(0),
    ]);
}

/// The same with A's writes saved before B's sheet lands: the order write
/// and the sheet after it are in A's outbox, unanswered.
#[test]
fn a_remote_sheet_ends_before_my_queued_sheets_added_after_my_held_order() {
    use Step::*;
    run(&[
        AddSheet(1),
        Save(1),
        Send(1),
        AddSheet(0),
        Undo(0),
        CatchUp(0),
        Redo(0),
        AddSheet(1),
        Save(1),
        Send(1),
        AddSheet(0),
        Save(0),
        CatchUp(0),
    ]);
}

/// Add a sheet with the id `id`, so a test can choose how ids sort.
fn add_sheet_as(editor: &mut SchematicEditor, id: &str) -> bool {
    let id = SheetId::new(id.to_string());
    replace(&mut editor.core, |doc| {
        doc.sheets.insert(
            id.clone(),
            Sheet::empty(id.clone(), "Added", format!("/{id}")),
        );
        doc.sheet_order.push(id);
    })
}

/// A reorders the sheets and adds one; B's sheet, sent first, lands at A
/// only once the account has answered both of A's transactions and nothing
/// else came in. Without a rebase the landing would still count A's order
/// as unanswered and leave B's sheet last, where the account has it before
/// A's `s1`.
#[test]
fn a_landing_after_my_order_write_is_answered_takes_the_accounts_order() {
    let (mut server, mut clients) = pair();
    assert!(add_sheet(&mut clients[0].editor));
    clients[0].editor.restore_projection_from_core();
    clients[0].save();
    clients[0].send(&mut server);
    clients[0].catch_up(&server);
    // A reorders the sheets, then adds one.
    assert!(replace(&mut clients[0].editor.core, |doc| doc
        .sheet_order
        .reverse()));
    assert!(add_sheet_as(&mut clients[0].editor, "s1"));
    clients[0].editor.restore_projection_from_core();
    clients[0].save();
    // B adds one whose id sorts after A's, and sends it first.
    assert!(add_sheet_as(&mut clients[1].editor, "s2"));
    clients[1].editor.restore_projection_from_core();
    clients[1].save();
    clients[1].send(&mut server);
    clients[0].receive(&server);
    // The order and the new sheet go up as two transactions.
    clients[0].send(&mut server);
    clients[0].send(&mut server);
    // Only A's own transactions come in, then the frame lands B's sheet.
    clients[0].receive(&server);
    assert!(land(&mut clients[0].editor).is_some());
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
}

/// After my order write is answered as sent and before the next landing, the
/// document still shows a remote sheet last where the account has it
/// earlier. A marked requeue in that window must not diff the document into a
/// `Set SheetOrder` nobody wrote, which would move the teammate's sheet.
#[test]
fn an_answered_order_write_never_sends_an_order_nobody_wrote() {
    use Step::*;
    let (mut server, mut clients) = pair();
    play(
        &mut server,
        &mut clients,
        &[
            AddSheet(1),
            Save(1),
            Send(1),
            AddSheet(0),
            Undo(0),
            CatchUp(0),
            Redo(0),
            AddSheet(1),
            Save(1),
            Send(1),
            AddSheet(0),
            Save(0),
            CatchUp(0),
        ],
    );
    while clients[0].sent < clients[0].queue.len() {
        clients[0].send(&mut server);
    }
    // The answers come in, with no landing.
    clients[0].receive(&server);
    clients[0].save_marked();
    let order = server.doc.sheet_order.clone();
    clients[0].receive(&server);
    let nobody_wrote = clients[0].pending().iter().flatten().any(|op| {
        matches!(
            op,
            Op::Set {
                reg: SchematicReg::SheetOrder(_),
                ..
            }
        )
    });
    assert!(
        !nobody_wrote,
        "an order nobody wrote was queued: {:?}",
        clients[0].pending()
    );
    while clients[0].sent < clients[0].queue.len() {
        clients[0].send(&mut server);
    }
    assert_eq!(server.doc.sheet_order, order, "the server's order moved");
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
}

/// A big landing names each object once in linear time: `Landed::of`
/// dedupes through a set, as `prepare_outcome` did before Q3.
#[test]
fn landed_of_a_large_landing_is_linear() {
    let doc = CoreDocument::empty();
    let ops: Vec<SchematicOp> = (0..200_000u128)
        .map(|n| SchematicOp::Delete {
            key: SchematicKey::Symbol(SymbolId::new(Uuid::from_u128(n + 1))),
            base_rev: 0,
        })
        .collect();
    let started = Instant::now();
    let landed = Landed::of(&ops, Default::default(), &doc);
    assert_eq!(landed.changed.len(), ops.len());
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
}
