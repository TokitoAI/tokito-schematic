//! Remote-landing tests: undo.

use super::*;

#[test]
fn undo_takes_back_only_the_local_step() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    let r1_before = position(&clients[0].editor.core, r1);
    assert!(drag(&mut clients[0].editor.core, r1, 1));
    publish(&mut clients, &mut server, 0);
    assert!(drag(&mut clients[1].editor.core, r2, 2));
    let r2_by_b = position(&clients[1].editor.core, r2);
    publish(&mut clients, &mut server, 1);

    clients[0].editor.undo();
    let a = &clients[0].editor.core;
    assert_eq!(position(a, r1), r1_before, "A's own move is undone");
    assert_eq!(position(a, r2), r2_by_b, "B's move stays");
    // The undo travels like any edit, and everyone converges on it.
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
    assert_eq!(position(&clients[1].editor.core, r1), r1_before);
}

fn select_only(editor: &mut SchematicEditor, ids: &[SymbolId]) {
    editor.selected_syms = ids.iter().map(|id| id.into_uuid()).collect();
    editor.selected_sym = ids.first().map(|id| id.into_uuid());
}

#[test]
fn undo_never_touches_selection() {
    let (_server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    assert!(drag(&mut clients[0].editor.core, r2, 2));
    select_only(&mut clients[0].editor, &[r1]);

    assert!(clients[0].editor.undo().is_some());
    let a = &clients[0].editor;
    assert_eq!(a.selected_syms, HashSet::from([r1.into_uuid()]));
    assert_eq!(a.selected_sym, Some(r1.into_uuid()), "the primary stays");
}

#[test]
fn undo_drops_only_the_selected_ids_it_removes() {
    let (_server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let at = position(&clients[0].editor.core, r1).unwrap();
    let far = Point::new(at.x + 6_000, at.y + 6_000);
    let r5 = place_like(&mut clients[0].editor.core, r1, "R5", 0x5555, far).unwrap();
    // The canvas shows R5, then R1 and R5 are selected with R5 last (primary).
    clients[0].editor.restore_projection_from_core();
    assert!(clients[0]
        .editor
        .symbols
        .iter()
        .any(|s| s.uid == r5.into_uuid()));
    select_only(&mut clients[0].editor, &[r1, r5]);
    clients[0].editor.selected_sym = Some(r5.into_uuid());
    let both = HashSet::from([r1.into_uuid(), r5.into_uuid()]);
    assert_eq!(clients[0].editor.selected_syms, both);

    assert!(clients[0].editor.undo().is_some());
    let a = &clients[0].editor;
    assert!(position(&a.core, r5).is_none(), "the undo removed R5");
    assert_eq!(a.selected_syms, HashSet::from([r1.into_uuid()]));
    // prune_selection clears a primary that is gone; it does not fall back.
    assert_eq!(a.selected_sym, None);
}

#[test]
fn redo_never_touches_selection() {
    let (_server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    assert!(drag(&mut clients[0].editor.core, r2, 2));
    assert!(clients[0].editor.undo().is_some());
    select_only(&mut clients[0].editor, &[r1]);

    assert!(clients[0].editor.redo().is_some());
    let a = &clients[0].editor;
    assert_eq!(a.selected_syms, HashSet::from([r1.into_uuid()]));
    assert_eq!(a.selected_sym, Some(r1.into_uuid()), "the primary stays");
}

#[test]
fn undo_never_reverts_what_someone_else_wrote_over_it() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    assert!(set_value(&mut clients[0].editor.core, r1, "11k"));
    publish(&mut clients, &mut server, 0);
    assert!(set_value(&mut clients[1].editor.core, r1, "22k"));
    publish(&mut clients, &mut server, 1);

    let a = &mut clients[0].editor;
    assert!(a.core.can_undo());
    a.undo();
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
        value(&a.core),
        Some("22k".into()),
        "B's value is not reverted"
    );
    assert!(!a.core.can_undo(), "the overwritten step is used up");
    assert!(a.core.captured_ops().iter().all(Vec::is_empty));
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
}

#[test]
fn redo_after_a_remote_change_keeps_it() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    assert!(drag(&mut clients[0].editor.core, r1, 1));
    let r1_moved = position(&clients[0].editor.core, r1);
    clients[0].editor.undo();
    publish(&mut clients, &mut server, 0);
    assert!(drag(&mut clients[1].editor.core, r2, 3));
    let r2_by_b = position(&clients[1].editor.core, r2);
    publish(&mut clients, &mut server, 1);

    clients[0].editor.redo();
    assert_eq!(position(&clients[0].editor.core, r1), r1_moved);
    assert_eq!(position(&clients[0].editor.core, r2), r2_by_b);
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
}

#[test]
fn undo_without_remote_changes_is_unchanged() {
    let (_server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let before = clients[0].editor.core.document().clone();
    assert!(drag(&mut clients[0].editor.core, r1, 1));
    clients[0].editor.undo();
    assert_eq!(clients[0].editor.core.document(), &before);
    assert!(clients[0].editor.core.can_redo());
}

/// E2b: a step deleted my wire to R1 and changed R2's value; a teammate then
/// deleted R1. The undo cannot bring the wire back (its end would name a
/// part that is gone): it is skipped as changed, the node only it ended on
/// stays gone, and the rest of the step is undone.
#[test]
fn an_undo_skips_a_wire_whose_part_a_teammate_deleted_and_takes_the_rest() {
    let mut editor = open(&fixture());
    let core = &mut editor.core;
    let r1 = by_reference(core, "R1");
    let r2 = by_reference(core, "R2");
    let seed = 0xe2b0_0000_u128;
    assert!(wire_to(core, r1, seed));
    let path = crate::core::WirePathId::new(Uuid::from_u128(seed));
    let node = crate::core::NodeId::new(Uuid::from_u128(seed + 2));
    let wire_sheet = sheet_of(core, r1).unwrap();
    let r2_sheet = sheet_of(core, r2).unwrap();
    let value_before = core.document().sheets[&r2_sheet].symbols[&r2].value.clone();
    assert!(replace(core, |doc| {
        let sheet = doc.sheets.get_mut(&wire_sheet).unwrap();
        sheet.wire_paths.remove(&path);
        sheet.nodes.remove(&node);
        doc.sheets
            .get_mut(&r2_sheet)
            .unwrap()
            .symbols
            .get_mut(&r2)
            .unwrap()
            .value = Some("E2B".into());
    }));
    // The teammate deletes R1 with every wire still on it.
    let mut theirs = core.clone();
    assert!(delete_symbol(&mut theirs, r1));
    let ops = crate::ops::diff(core.document(), theirs.document(), &Revs::new());
    core.land_remote_for_test(ops, Uuid::from_u128(0xb0b));

    let step = core.undo().unwrap().expect("a step to undo");
    assert_eq!(
        step.applied,
        vec![SchematicKey::Symbol(r2)],
        "the rest is undone"
    );
    assert_eq!(step.skipped.len(), 1, "{:?}", step.skipped);
    assert_eq!(step.skipped[0].key, SchematicKey::WirePath(path));
    assert_eq!(step.skipped[0].why, SkipWhy::Changed);
    assert_eq!(step.skipped[0].by, None);
    let document = core.document();
    assert!(
        !document.sheets[&wire_sheet].wire_paths.contains_key(&path),
        "the wire stays gone"
    );
    assert!(
        !document.sheets[&wire_sheet].nodes.contains_key(&node),
        "its loose end goes with it"
    );
    assert_eq!(
        document.sheets[&r2_sheet].symbols[&r2].value, value_before,
        "R2 is undone"
    );
    assert!(document.validate().is_empty());
    assert!(core.can_redo(), "what was undone can be redone");
}

/// E2b r1 F2 (pin): my step pulled a wire's end off R1 onto a new free end and
/// changed R2; a teammate then deleted R1. The wire is skipped and keeps its
/// free end; R2 is still undone.
#[test]
fn an_undo_keeps_the_free_end_a_skipped_wire_still_ends_on() {
    let mut editor = open(&fixture());
    let core = &mut editor.core;
    let r1 = by_reference(core, "R1");
    let r2 = by_reference(core, "R2");
    let seed = 0xe2b2_0000_u128;
    assert!(wire_to(core, r1, seed));
    let path = crate::core::WirePathId::new(Uuid::from_u128(seed));
    let edge = crate::core::WireEdgeId::new(Uuid::from_u128(seed + 1));
    let loose = crate::core::NodeId::new(Uuid::from_u128(seed + 3));
    let wire_sheet = sheet_of(core, r1).unwrap();
    let r2_sheet = sheet_of(core, r2).unwrap();
    let value_before = core.document().sheets[&r2_sheet].symbols[&r2].value.clone();
    assert!(replace(core, |doc| {
        let sheet = doc.sheets.get_mut(&wire_sheet).unwrap();
        let edge = sheet
            .wire_paths
            .get_mut(&path)
            .unwrap()
            .edges
            .get_mut(&edge)
            .unwrap();
        // Straight down from the wire's other end, so the wire stays orthogonal.
        let at = Point::new(edge.start.position.x, edge.start.position.y + 400);
        let end = &mut edge.end;
        end.position = at;
        end.anchor = crate::core::Anchor::Free(loose);
        sheet.nodes.insert(
            loose,
            crate::core::TopologyNode {
                id: loose,
                kind: crate::core::NodeKind::Free,
                position: at,
            },
        );
        doc.sheets
            .get_mut(&r2_sheet)
            .unwrap()
            .symbols
            .get_mut(&r2)
            .unwrap()
            .value = Some("E2B".into());
    }));
    let mut theirs = core.clone();
    assert!(delete_symbol(&mut theirs, r1));
    let ops = crate::ops::diff(core.document(), theirs.document(), &Revs::new());
    core.land_remote_for_test(ops, Uuid::from_u128(0xb0b));

    let step = core.undo().unwrap().expect("a step to undo");
    assert_eq!(
        step.applied,
        vec![SchematicKey::Symbol(r2)],
        "the rest is undone"
    );
    assert!(
        step.skipped
            .iter()
            .any(|s| s.key == SchematicKey::WirePath(path)),
        "{:?}",
        step.skipped
    );
    assert!(
        step.skipped
            .iter()
            .all(|s| matches!(s.key, SchematicKey::WirePath(_) | SchematicKey::Node(_))),
        "{:?}",
        step.skipped
    );
    let document = core.document();
    assert!(
        document.sheets[&wire_sheet].nodes.contains_key(&loose),
        "the wire keeps its free end"
    );
    assert_eq!(document.sheets[&r2_sheet].symbols[&r2].value, value_before);
    assert!(document.validate().is_empty());
}

/// E2b r1 F3a: a node the skipped wire shares with another wire the undo
/// brings back stays; only a node no other end uses goes with the skip.
#[test]
fn an_undo_keeps_a_node_another_restored_wire_ends_on() {
    let mut editor = open(&fixture());
    let core = &mut editor.core;
    let r1 = by_reference(core, "R1");
    let seed = 0xe2b1_0000_u128;
    assert!(wire_to(core, r1, seed));
    let first = crate::core::WirePathId::new(Uuid::from_u128(seed));
    let shared = crate::core::NodeId::new(Uuid::from_u128(seed + 2));
    let second = crate::core::WirePathId::new(Uuid::from_u128(seed + 10));
    let far = crate::core::NodeId::new(Uuid::from_u128(seed + 12));
    let wire_sheet = sheet_of(core, r1).unwrap();
    let at = core.document().sheets[&wire_sheet].nodes[&shared].position;
    let far_at = Point::new(at.x, at.y + 400);
    assert!(replace(core, |doc| {
        let edge = crate::core::WireEdgeId::new(Uuid::from_u128(seed + 11));
        let sheet = doc.sheets.get_mut(&wire_sheet).unwrap();
        sheet.nodes.insert(
            far,
            crate::core::TopologyNode {
                id: far,
                kind: crate::core::NodeKind::Free,
                position: far_at,
            },
        );
        sheet.wire_paths.insert(
            second,
            crate::core::WirePath {
                id: second,
                logical_net: None,
                edges: std::collections::BTreeMap::from([(
                    edge,
                    crate::core::WireEdge {
                        id: edge,
                        start: crate::core::WireEndpoint {
                            position: at,
                            anchor: crate::core::Anchor::Free(shared),
                        },
                        end: crate::core::WireEndpoint {
                            position: far_at,
                            anchor: crate::core::Anchor::Free(far),
                        },
                    },
                )]),
                edge_order: vec![edge],
            },
        );
    }));
    // My step removes both wires and both nodes.
    assert!(replace(core, |doc| {
        let sheet = doc.sheets.get_mut(&wire_sheet).unwrap();
        sheet.wire_paths.remove(&first);
        sheet.wire_paths.remove(&second);
        sheet.nodes.remove(&shared);
        sheet.nodes.remove(&far);
    }));
    let mut theirs = core.clone();
    assert!(delete_symbol(&mut theirs, r1));
    let ops = crate::ops::diff(core.document(), theirs.document(), &Revs::new());
    core.land_remote_for_test(ops, Uuid::from_u128(0xb0b));

    let step = core.undo().unwrap().expect("a step to undo");
    assert_eq!(step.skipped.len(), 1, "{:?}", step.skipped);
    assert_eq!(step.skipped[0].key, SchematicKey::WirePath(first));
    let document = core.document();
    assert!(
        document.sheets[&wire_sheet]
            .wire_paths
            .contains_key(&second),
        "the other wire is back"
    );
    assert!(
        document.sheets[&wire_sheet].nodes.contains_key(&shared),
        "with the node it ends on"
    );
    assert!(document.validate().is_empty());
}

#[test]
fn undo_keeps_a_teammates_later_move() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    assert!(drag(&mut clients[0].editor.core, r1, 1));
    publish(&mut clients, &mut server, 0);
    assert!(drag(&mut clients[1].editor.core, r1, 2));
    let by_b = position(&clients[1].editor.core, r1);
    publish(&mut clients, &mut server, 1);

    let a = &mut clients[0].editor.core;
    assert_eq!(position(a, r1), by_b, "B's move landed on A");
    assert!(a.can_undo());
    let step = press(a);
    let skipped = skipped_of(&step, r1).expect("R1 is skipped");
    assert_eq!(skipped.why, SkipWhy::Changed);
    assert_eq!(skipped.by, Some(account_of_b()));
    assert!(!step.applied.contains(&SchematicKey::Symbol(r1)));
    assert_eq!(position(a, r1), by_b, "R1 stays where B put it");
    assert!(!a.can_undo(), "the step is used up");
}

#[test]
fn undo_takes_only_my_part_of_a_step() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let sheet = sheet_of(&clients[0].editor.core, r1).unwrap();
    // Two parts with no wire, so a move writes the part alone.
    let at = position(&clients[0].editor.core, r1).unwrap();
    let far = |dx: i64| Point::new(at.x + 6_000 + dx, at.y + 6_000);
    let r5 = place_like(&mut clients[0].editor.core, r1, "R5", 0x5555, far(0)).unwrap();
    let r6 = place_like(&mut clients[0].editor.core, r1, "R6", 0x6666, far(1_000)).unwrap();
    publish(&mut clients, &mut server, 0);
    let (r5_before, r6_before) = (
        position(&clients[0].editor.core, r5).unwrap(),
        position(&clients[0].editor.core, r6).unwrap(),
    );
    // One gesture moves both.
    let steps = clients[0].editor.core.undo_len();
    clients[0]
        .editor
        .core
        .execute(Command::Batch(vec![
            Command::MoveSymbol {
                sheet: sheet.clone(),
                symbol: r5,
                to: far(200),
            },
            Command::MoveSymbol {
                sheet: sheet.clone(),
                symbol: r6,
                to: far(1_200),
            },
        ]))
        .unwrap();
    assert_eq!(clients[0].editor.core.undo_len(), steps + 1);
    publish(&mut clients, &mut server, 0);
    clients[1]
        .editor
        .core
        .execute(Command::MoveSymbol {
            sheet: sheet.clone(),
            symbol: r6,
            to: far(1_400),
        })
        .unwrap();
    let r6_by_b = position(&clients[1].editor.core, r6);
    publish(&mut clients, &mut server, 1);

    let a = &mut clients[0].editor.core;
    let step = press(a);
    assert_eq!(position(a, r5), Some(r5_before), "my part is back");
    assert_eq!(position(a, r6), r6_by_b, "B's part stays");
    assert_ne!(Some(r6_before), r6_by_b);
    assert_eq!(step.applied, vec![SchematicKey::Symbol(r5)]);
    assert_eq!(
        skipped_of(&step, r6).map(|skipped| skipped.by),
        Some(Some(account_of_b()))
    );
}

#[test]
fn undo_of_a_placement_a_teammate_wired_to_keeps_the_part() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let at = position(&clients[0].editor.core, r1).unwrap();
    let r9 = place_like(
        &mut clients[0].editor.core,
        r1,
        "R9",
        0x9999,
        Point::new(at.x + 6_000, at.y + 6_000),
    )
    .expect("the part is placed");
    publish(&mut clients, &mut server, 0);
    assert!(
        wire_to(&mut clients[1].editor.core, r9, 0x7700),
        "B wires to the new part"
    );
    publish(&mut clients, &mut server, 1);

    let a = &mut clients[0].editor.core;
    let step = press(a);
    let skipped = skipped_of(&step, r9).expect("the part is skipped");
    assert_eq!(skipped.why, SkipWhy::Connected);
    assert_eq!(skipped.by, Some(account_of_b()));
    assert!(position(a, r9).is_some(), "the part stays");
    let anchored = a.document().sheets.values().any(|sheet| {
        sheet.wire_paths.values().any(|path| {
            path.edges.values().any(|edge| {
                matches!(
                    &edge.end.anchor,
                    crate::core::Anchor::Pin(pin) if pin.symbol_id == r9
                )
            })
        })
    });
    assert!(anchored, "B's wire is still anchored");
}

#[test]
fn history_survives_a_teammates_edits() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    for seed in 1..=3 {
        assert!(drag(&mut clients[0].editor.core, r1, seed));
    }
    publish(&mut clients, &mut server, 0);
    for seed in 1..=10 {
        assert!(drag(&mut clients[1].editor.core, r2, seed));
        publish(&mut clients, &mut server, 1);
    }
    for press_no in 0..3 {
        let a = &mut clients[0].editor.core;
        assert!(a.can_undo(), "press {press_no}");
        let step = press(a);
        assert!(!step.applied.is_empty(), "press {press_no} applies");
        assert!(step.skipped.is_empty(), "press {press_no} skips nothing");
    }
    assert!(!clients[0].editor.core.can_undo());
}

#[test]
fn redo_restores_what_undo_changed() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    assert!(drag(&mut clients[0].editor.core, r1, 1));
    let r1_moved = position(&clients[0].editor.core, r1);
    press(&mut clients[0].editor.core);
    clients[0]
        .editor
        .core
        .redo()
        .unwrap()
        .expect("a step to redo");
    assert_eq!(position(&clients[0].editor.core, r1), r1_moved);
    // With a teammate's move of another part in between, redo touches only R1.
    press(&mut clients[0].editor.core);
    publish(&mut clients, &mut server, 0);
    assert!(drag(&mut clients[1].editor.core, r2, 3));
    let r2_by_b = position(&clients[1].editor.core, r2);
    publish(&mut clients, &mut server, 1);
    let step = clients[0]
        .editor
        .core
        .redo()
        .unwrap()
        .expect("a step to redo");
    assert!(step.applied.contains(&SchematicKey::Symbol(r1)));
    assert!(!step.applied.contains(&SchematicKey::Symbol(r2)));
    assert_eq!(position(&clients[0].editor.core, r1), r1_moved);
    assert_eq!(position(&clients[0].editor.core, r2), r2_by_b);
}

#[test]
fn undo_reaches_the_outbox_as_an_edit() {
    let (_server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    assert!(drag(&mut clients[0].editor.core, r1, 1));
    let a = &mut clients[0].editor.core;
    assert_eq!(a.captured_ops().len(), 1, "the move was queued");
    let before = synced_projection(a.document());
    press(a);
    let after = synced_projection(a.document());
    let mut edits = a.captured_ops();
    assert_eq!(edits.len(), 1, "the undo is one queued edit");
    let ops = edits.remove(0);
    assert!(!ops.is_empty());
    let mut replayed = before;
    apply(&mut replayed, ops, VersionCheck::Skip, 0).unwrap();
    assert_eq!(replayed, after, "the queued ops are what the undo wrote");
}

#[test]
fn an_undo_never_merges_with_an_edit() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    assert!(drag(&mut clients[0].editor.core, r1, 1));
    clients[0].save();
    press(&mut clients[0].editor.core);
    clients[0].save();
    let intents: Vec<Intent> = clients[0].queue.iter().map(|tx| tx.intent).collect();
    assert_eq!(intents, vec![Intent::Edit, Intent::Undo]);
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
}

/// Divergence 3 (the shrunk case of `two_editors_converge_in_any_interleaving` at 96 cases, P3
/// server). B adds a sheet and undoes a move, A grabs, moves and deletes parts, B deletes three
/// parts and saves, both send and B catches up. A moved C1 (79e8e2ce..) at seq 1; B's undo of its
/// own move of C1 (intent undo, base 0) is filtered (`filter_undo` keeps A's write after B's
/// base), so the server drops the undo's placement Set and stores repair Sets for C1's two wires
/// in place of the undo's. B, which took its own transaction as already in its document, kept its
/// undone placement and wires: "client 1 diverged from the server by [Set { key: Symbol(79e8..),
/// reg: SymbolPlacement(..) }, Set { key: WirePath(..), reg: WireGeometry(..) }, ..]". It lands
/// what the server stored (E6c).
#[test]
fn divergence_3_deletes_and_undo_under_the_pipeline() {
    use Step::*;
    run(&[
        AddSheet(1),
        Send(0),
        Move(1, 4555379207392560655),
        Undo(1),
        Grab(0, 7846468703740438579),
        Delete(0, 377),
        Grab(0, 652876781912211452),
        Delete(1, 18417005500326717199),
        Delete(1, 14197326115701287923),
        Delete(1, 15381058216644543671),
        Save(1),
        Move(1, 10301287611977134367),
        Save(0),
        Send(0),
        CatchUp(1),
    ]);
}

/// The server keeps a teammate's move over a racing undo.
#[test]
fn the_server_keeps_a_teammates_move_over_my_racing_undo() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let (_, by_b) = racing_undo(&mut server, &mut clients);
    let entry = server.log.iter().rev().find(|e| e.client == 0).unwrap();
    assert!(
        entry
            .ops
            .iter()
            .flatten()
            .all(|op| *op.key() != SchematicKey::Symbol(r1)),
        "{entry:?}"
    );
    let kept = &entry.notes.as_ref().expect("a note").kept;
    assert!(
        kept.iter()
            .any(|k| k.key == SchematicKey::Symbol(r1) && k.by == Some(account_of_b())),
        "{kept:?}"
    );
    assert_eq!(position(&clients[0].editor.core, r1), by_b);
}

/// An undo step taken before the replica started counts as older than
/// every remote change: undoing it keeps them.
#[test]
fn undoing_a_step_from_before_the_replica_keeps_remote_changes() {
    let document = fixture();
    let start = EditorCore::from_v2(&document).unwrap();
    let mut server = Server::new(start.document());
    let mut a = Client::with(0, open(&document));
    let mut b = Client::new(1, &document, &server);
    let r1 = by_reference(&a.editor.core, "R1");
    let r2 = unrelated(&a.editor.core, r1);
    a.editor.core.set_queueing(true);
    assert!(drag(&mut a.editor.core, r1, 1));
    a.editor.core.start_replica(&server.doc, 0);
    a.save();
    while a.sent < a.queue.len() {
        a.send(&mut server);
    }
    a.catch_up(&server);
    b.catch_up(&server);
    assert!(drag(&mut b.editor.core, r2, 2));
    let moved = position(&b.editor.core, r2);
    b.save();
    while b.sent < b.queue.len() {
        b.send(&mut server);
    }
    a.catch_up(&server);
    assert_eq!(position(&a.editor.core, r2), moved, "landed");
    a.editor.undo();
    assert_eq!(
        position(&a.editor.core, r2),
        moved,
        "the undo kept B's move"
    );
    assert_ne!(
        position(&a.editor.core, r1),
        position(&b.editor.core, r1),
        "the undo took back A's own move"
    );
}

/// An own transaction whose send is unknown (a restart): the whole
/// transaction lands, which changes nothing in a document that holds it.
/// The step stays this editor's: its undo is not skipped, and the landing
/// brings `landed_seq` up to it.
#[test]
fn an_own_transaction_of_unknown_send_keeps_its_undo() {
    let mut editor = landed_editor();
    let r1 = by_reference(&editor.core, "R1");
    let before = value_of(&editor.core, r1);
    assert!(set_value(&mut editor.core, r1, "mine"));
    let ops = editor.core.captured_ops().concat();
    editor.apply_confirmed(tx(1, false, ops)).unwrap();
    assert_eq!(editor.core.landed_seq(), Some(0), "waits for the landing");
    let clock = editor.core.local_clock();
    editor.core.note_queued(clock);
    let mark = editor.queued_mark();
    editor.rebase(Vec::new(), mark);
    land(&mut editor);
    assert_eq!(editor.core.landed_seq(), Some(1));
    let outcome = editor.undo().expect("a press");
    assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
    assert_eq!(value_of(&editor.core, r1), before);
}

/// The same setup as `the_server_renumbers_a_part_placed_with_a_taken_
/// reference`: B's part comes back renumbered. B's undo of its own
/// placement then removes it cleanly. The server's renumber is B's own: the
/// journal keeps it as the step that placed the part (E6b).
#[test]
fn my_renumbered_part_undoes_cleanly() {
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
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
    let outcome = clients[1].editor.undo().expect("a press");
    assert!(outcome.skipped.is_empty(), "no skip: {:?}", outcome.skipped);
    assert!(
        !symbols(&clients[1].editor.core).contains(&b_new),
        "the undo removes my part"
    );
    let events = clients[1].editor.take_repair_events();
    assert!(
        events.iter().all(|e| !matches!(
            e,
            crate::engine::editor::repairs::RepairEvent::RemovedWhile { .. }
                | crate::engine::editor::repairs::RepairEvent::Removed { .. }
        )),
        "nothing names someone else: {events:?}"
    );
}

/// E6b item 5: a part of mine moved after its create was sent still undoes,
/// twice, though the server renumbered the create.
#[test]
fn my_renumbered_part_moved_before_it_lands_still_undoes() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let at = position(&clients[0].editor.core, r1).unwrap();
    let used: Vec<String> = symbols(&clients[0].editor.core)
        .into_iter()
        .map(|s| reference_of(&clients[0].editor.core, s))
        .collect();
    let next = crate::ops::refdes::next_free("R", used.iter().map(String::as_str));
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
    clients[1].save();
    clients[1].send(&mut server);
    assert!(drag(&mut clients[1].editor.core, b_new, 3));
    clients[1].save();
    clients[1].send(&mut server);
    assert_eq!(
        server.log.iter().filter(|e| e.client == 1).count(),
        2,
        "the move did not coalesce into the create"
    );
    clients[1].receive(&server);
    land(&mut clients[1].editor);
    assert_eq!(reference_of(&clients[1].editor.core, b_new), to);
    for _ in 0..2 {
        let outcome = clients[1].editor.undo().expect("a press");
        assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
    }
    assert!(!symbols(&clients[1].editor.core).contains(&b_new));
}

// T3.4 E3: the undo API the canvas reads.

fn kept_part_label(outcome: &crate::engine::editor::undo_outcome::UndoOutcome) -> Option<&str> {
    outcome.skipped[0].item.label.as_deref()
}

#[test]
fn undo_outcome_names_the_kept_part_and_who() {
    use crate::engine::editor::undo_outcome::ItemKind;
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let at = position(&clients[0].editor.core, r1).unwrap();
    let r5 = place_like(
        &mut clients[0].editor.core,
        r1,
        "R5",
        0x5555,
        Point::new(at.x + 6_000, at.y + 6_000),
    )
    .unwrap();
    publish(&mut clients, &mut server, 0);
    assert!(drag(&mut clients[1].editor.core, r5, 2));
    publish(&mut clients, &mut server, 1);

    let outcome = clients[0].editor.undo().expect("a press");
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.skipped.len(), 1);
    assert_eq!(kept_part_label(&outcome), Some("R5"));
    assert_eq!(outcome.skipped[0].item.kind, ItemKind::Part);
    assert_eq!(outcome.skipped[0].by, Some(account_of_b()));
    assert_eq!(outcome.skipped[0].why, SkipWhy::Changed);
}

#[test]
fn undoing_a_placement_names_it_with_its_last_place() {
    use crate::engine::editor::undo_outcome::ItemKind;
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
    editor.restore_projection_from_core();
    let outcome = editor.undo().expect("a press");
    let item = outcome
        .applied
        .iter()
        .find(|item| item.canvas_id == Some(r5.into_uuid()))
        .expect("R5 is named");
    assert_eq!(item.label.as_deref(), Some("R5"));
    assert_eq!(item.kind, ItemKind::Part);
    assert!(item.sheet.is_some());
    let world = item.last_world.expect("a last place");
    assert!(
        world[0] < world[2] && world[1] < world[3],
        "the bounds are the symbol's, not a point: {world:?}"
    );
}

#[test]
fn clearing_history_forgets_removed_places() {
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
    editor.core.clear_history();
    assert!(editor.core.removed_places().get(&key).is_none());
}

#[test]
fn history_epoch_never_repeats_across_a_core_replacement() {
    let mut editor = open(&fixture());
    let r1 = by_reference(&editor.core, "R1");
    assert!(drag(&mut editor.core, r1, 1));
    let first = editor.history_epoch();
    hydrate_active_sheet(&mut editor, &fixture(), "root").unwrap();
    assert_ne!(editor.history_epoch(), first);
    let r1 = by_reference(&editor.core, "R1");
    assert!(drag(&mut editor.core, r1, 1));
    assert_ne!(editor.history_epoch(), first);
}

#[test]
fn labels_follow_the_history() {
    use crate::engine::editor::undo_outcome::{UndoLabel, UndoVerb};
    let mut editor = open(&fixture());
    let r1 = by_reference(&editor.core, "R1");
    assert!(drag(&mut editor.core, r1, 1));
    let label = UndoLabel {
        verb: UndoVerb::Move,
        subject: Some("R1".into()),
    };
    assert_eq!(editor.peek_undo_label(), Some(label.clone()));
    let epoch = editor.history_epoch();
    editor.undo().expect("a press");
    assert_eq!(editor.peek_redo_label(), Some(label));
    assert_ne!(editor.history_epoch(), epoch);
    let epoch = editor.history_epoch();
    editor.redo().expect("a press");
    assert_ne!(editor.history_epoch(), epoch);
    assert!(editor.can_undo());
    assert!(!editor.can_redo());
}

#[test]
fn nothing_to_undo_is_none() {
    let mut editor = open(&fixture());
    assert_eq!(editor.undo(), None);
    assert_eq!(editor.redo(), None);
}

#[test]
fn kept_note_becomes_an_undo_correction() {
    use crate::engine::editor::undo_outcome::SkipWhy;
    let (mut server, mut clients) = pair();
    racing_undo(&mut server, &mut clients);
    // The server keeps B's move of R1 and of what it rewrote with it: the two
    // wire paths (labelled) and two free wire nodes (the canvas shows no item
    // for a node, so those skips are bare).
    let skips = clients[0].editor.take_undo_corrections();
    assert_eq!(skips.len(), 5, "{skips:?}");
    assert!(skips.iter().all(|skip| skip.by == Some(account_of_b())));
    let mut labelled: Vec<(String, SkipWhy)> = skips
        .iter()
        .filter(|skip| skip.item.canvas_id.is_some())
        .map(|skip| (skip.item.label.clone().unwrap_or_default(), skip.why))
        .collect();
    labelled.sort_by(|x, y| x.0.cmp(&y.0));
    assert_eq!(
        labelled,
        vec![
            ("FB".to_string(), SkipWhy::Changed),
            ("R1".to_string(), SkipWhy::Changed),
            ("VOUT".to_string(), SkipWhy::Changed),
        ]
    );
    let bare: Vec<_> = skips
        .iter()
        .filter(|skip| skip.item.canvas_id.is_none())
        .collect();
    assert_eq!(bare.len(), 2, "{skips:?}");
    assert!(bare.iter().all(|skip| skip.why == SkipWhy::Removed
        && skip.item.label.is_none()
        && skip.item.last_world.is_none()));
}

#[test]
fn an_undo_across_a_prune_applies_and_says_it_may_have_replaced_a_change() {
    use crate::engine::editor::undo_outcome::{ItemKind, SkipWhy};
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let fixture_at = position(&clients[0].editor.core, r1);
    race_undo(&mut server, &mut clients, true);
    let entry = server.log.iter().rev().find(|e| e.client == 0).unwrap();
    let ops = entry.ops.as_ref().expect("the undo applied");
    assert!(
        ops.iter().any(|op| op.key() == &SchematicKey::Symbol(r1)),
        "{ops:?}"
    );
    let notes = entry.notes.as_ref().expect("the server's note");
    assert!(notes.kept.is_empty(), "{notes:?}");
    assert!(
        notes.unsure.contains(&SchematicKey::Symbol(r1)),
        "{notes:?}"
    );
    // The undo applied over B's move.
    assert_eq!(position(&clients[0].editor.core, r1), fixture_at);
    assert_eq!(position(&clients[1].editor.core, r1), fixture_at);

    let mut distinct = Vec::new();
    for key in &notes.unsure {
        if !notes.dropped.iter().any(|d| &d.key == key) && !distinct.contains(key) {
            distinct.push(key.clone());
        }
    }
    let corrections = clients[0].editor.take_undo_corrections();
    assert_eq!(corrections.len(), distinct.len(), "{corrections:?}");
    assert!(corrections
        .iter()
        .all(|c| c.why == SkipWhy::Unsure && c.by.is_none()));
    // R1 and the two wires its move rewrote; the bare ones are free nodes.
    let mut labelled: Vec<Option<String>> = corrections
        .iter()
        .filter(|c| c.item.canvas_id.is_some())
        .map(|c| c.item.label.clone())
        .collect();
    labelled.sort();
    assert_eq!(
        labelled,
        vec![
            Some("FB".to_string()),
            Some("R1".to_string()),
            Some("VOUT".to_string())
        ]
    );
    assert!(distinct.len() >= 2, "{notes:?}");
    for c in corrections.iter().filter(|c| c.item.canvas_id.is_none()) {
        assert_eq!(c.item.kind, ItemKind::Other);
        assert!(c.item.label.is_none() && c.item.last_world.is_none());
    }
    assert!(clients[1].editor.take_undo_corrections().is_empty());
    assert!(clients[0].editor.take_repair_events().is_empty());
}

#[test]
fn undoing_a_place_that_met_a_teammates_stub_keeps_the_stub() {
    let (mut server, mut clients) = two_on_one_bare_pin();
    let paths = |doc: &CoreDocument| {
        doc.sheets
            .values()
            .flat_map(|s| s.wire_paths.keys().copied())
            .collect::<std::collections::BTreeSet<_>>()
    };
    let before = paths(&server.doc);
    clients[1].editor.undo();
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
    assert_eq!(
        paths(&server.doc),
        before,
        "A's GND still stands on its stub"
    );
}

#[test]
fn undo_can_restore_a_sheet_past_the_legacy_limit_after_a_landing() {
    use crate::core::ResourceLimits;
    let mut editor = open(&fixture());
    let core = &mut editor.core;
    let sheets_to = |core: &mut EditorCore, count: usize, tag: &str| {
        let at = core.document().sheets.len();
        assert!(at <= count);
        let mut next = core.document().clone();
        for n in at..count {
            let id = SheetId::new(format!("{tag}-{n}"));
            next.sheets.insert(
                id.clone(),
                Sheet::empty(id.clone(), format!("{tag} {n}"), format!("/{id}")),
            );
            next.sheet_order.push(id);
        }
        core.execute(Command::ReplaceDocument {
            document: Box::new(next),
        })
        .unwrap();
    };
    // One under the limit; the fill itself is not what is undone.
    sheets_to(core, ResourceLimits::LEGACY_BOUNDED.max_sheets - 1, "mine");
    core.clear_history();
    // I delete a sheet, and a teammate lands two more: at the limit.
    let gone = core.document().sheet_order.last().unwrap().clone();
    assert!(replace(core, |doc| {
        doc.sheets.remove(&gone);
        doc.sheet_order.retain(|id| *id != gone);
    }));
    let mut theirs = core.clone();
    sheets_to(
        &mut theirs,
        ResourceLimits::LEGACY_BOUNDED.max_sheets,
        "theirs",
    );
    let ops = crate::ops::diff(core.document(), theirs.document(), &Revs::new());
    core.land_remote_for_test(ops, Uuid::from_u128(0xb0b));
    assert_eq!(
        core.document().sheets.len(),
        ResourceLimits::LEGACY_BOUNDED.max_sheets
    );
    let step = core.undo().unwrap().expect("a step to undo");
    assert!(!step.applied.is_empty());
    assert!(step.skipped.is_empty(), "{:?}", step.skipped);
    assert_eq!(
        core.document().sheets.len(),
        ResourceLimits::LEGACY_BOUNDED.max_sheets + 1
    );
    assert!(core
        .document()
        .check_resource_limits(ResourceLimits::LEGACY_BOUNDED)
        .is_err());
    assert!(core.document().validate().is_empty());
}

#[test]
fn redo_can_restore_a_sheet_past_the_legacy_limit_after_a_landing() {
    use crate::core::ResourceLimits;
    let max = ResourceLimits::LEGACY_BOUNDED.max_sheets;
    let mut editor = open(&fixture());
    let core = &mut editor.core;
    let sheets_to = |core: &mut EditorCore, count: usize, tag: &str| {
        let at = core.document().sheets.len();
        assert!(at <= count);
        let mut next = core.document().clone();
        for n in at..count {
            let id = SheetId::new(format!("{tag}-{n}"));
            next.sheets.insert(
                id.clone(),
                Sheet::empty(id.clone(), format!("{tag} {n}"), format!("/{id}")),
            );
            next.sheet_order.push(id);
        }
        core.execute(Command::ReplaceDocument {
            document: Box::new(next),
        })
        .unwrap();
    };
    sheets_to(core, max - 1, "mine");
    core.clear_history();
    sheets_to(core, max, "added");
    let step = core.undo().unwrap().expect("a step to undo");
    assert!(!step.applied.is_empty());
    let mut theirs = core.clone();
    sheets_to(&mut theirs, max, "theirs");
    let ops = crate::ops::diff(core.document(), theirs.document(), &Revs::new());
    core.land_remote_for_test(ops, Uuid::from_u128(0xb0b));
    assert_eq!(core.document().sheets.len(), max);
    let step = core.redo().unwrap().expect("a step to redo");
    assert!(!step.applied.is_empty());
    assert!(step.skipped.is_empty(), "{:?}", step.skipped);
    assert_eq!(
        core.document().sheets.len(),
        ResourceLimits::LEGACY_BOUNDED.max_sheets + 1
    );
    assert!(core
        .document()
        .check_resource_limits(ResourceLimits::LEGACY_BOUNDED)
        .is_err());
    assert!(core.document().validate().is_empty());
}
