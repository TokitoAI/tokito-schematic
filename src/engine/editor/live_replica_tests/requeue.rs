//! Remote-landing tests: requeue.

use super::*;

/// The shrunk case of a failing interleaving. A drags a part (a new free
/// node on a wire) and its save marks the design; A drags again, the wire
/// now anchored to that node. The save after the mark must queue nothing, as
/// the outbox does: queued and sent ahead of the requeue, the wire would
/// reach the server anchored to a node it lacks, the server would repair it
/// within A's own transaction, and A, taking its own transaction as in its
/// document already, would never land the repair.
#[test]
fn a_save_after_a_mark_waits_for_the_requeue() {
    use Step::*;
    let server = run(&[
        Undo(0),
        Move(0, 3662223927097037719),
        CatchUp(0),
        SaveMarked(0),
        Move(0, 17617735341103518961),
    ]);
    assert_eq!(
        server.log.len(),
        1,
        "one requeue carries both drags: {:?}",
        server.log
    );
}

/// conv-F2: A deletes a part and undoes it; B's move draws a wire to that
/// part's pin. A's delete lands at B and frees the wire's end onto a new
/// free node (a repair B holds for its unanswered write). A's undo reaches
/// the server first, so B's write of the wire is stored as sent, part back.
/// B holds a drag across that confirm, so nothing lands, and B's save then
/// marks the design with an edit of its own. The next connection requeues
/// before any landing: the repair must not go up as B's write. It did, and
/// both servers refused the whole requeue (a node write to a missing node),
/// B's marked edit with it.
#[test]
fn a_requeue_before_the_landing_never_sends_an_answered_repair() {
    use Step::*;
    let (mut server, mut clients) = pair();
    play(
        &mut server,
        &mut clients,
        &[
            Delete(0, 16624628764171346628),
            Save(0),
            Send(0),
            Undo(0),
            Save(0),
            Move(1, 1661457918712614885),
            CatchUp(1),
            Send(0),
            Save(1),
            Send(1),
        ],
    );
    let repaired = clients[1].editor.core.replica().unwrap().repaired.clone();
    assert!(
        repaired
            .keys()
            .any(|key| matches!(key, SchematicKey::Node(_))),
        "B holds a repair with a new free node: {repaired:?}"
    );
    // A part neither A's delete nor B's move wrote: B edits it, and
    // grabs it.
    let written: HashSet<SchematicKey> = server
        .log
        .iter()
        .flat_map(|entry| entry.ops.iter().flatten())
        .map(|op| op.key().clone())
        .collect();
    let other = symbols(&clients[1].editor.core)
        .into_iter()
        .find(|id| !written.contains(&SchematicKey::Symbol(*id)))
        .unwrap();
    assert!(set_value(&mut clients[1].editor.core, other, "marked"));
    clients[1].editor.restore_projection_from_core();
    let grab = clients[1]
        .editor
        .symbols
        .iter()
        .position(|symbol| symbol.uid == other.0)
        .unwrap() as u64;
    play(
        &mut server,
        &mut clients,
        &[Grab(1, grab), CatchUp(1), SaveMarked(1), CatchUp(1)],
    );
    assert!(
        clients[1].editor.has_primary_symbol_drag(),
        "the drag held the landing"
    );
    let requeued: Vec<&SchematicOp> = clients[1].queue.iter().flat_map(|tx| &tx.ops).collect();
    assert!(
        requeued.iter().all(|op| !repaired.contains_key(op.key())),
        "the requeue sends no part of the repair: {requeued:?}"
    );
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
    let refused: Vec<&String> = server
        .log
        .iter()
        .filter_map(|entry| entry.reason.as_ref())
        .collect();
    assert!(refused.is_empty(), "nothing is refused: {refused:?}");
    assert_eq!(
        value_of(&clients[1].editor.core, other).as_deref(),
        Some("marked"),
        "B's marked edit reached the server"
    );
    for key in repaired.keys() {
        if matches!(key, SchematicKey::Node(_)) {
            assert!(
                !crate::ops::Document::contains(&server.doc, key),
                "the repair's free node never reached the server"
            );
        }
    }
}

/// conv-F2, reopened: the same repair is in B's saved document when the
/// design, closed while marked, opens again after B's write of the wire was
/// stored as sent. The saved document lacks that write, so the wire is left
/// out of the requeue; the free node only it ends on must be left out too,
/// never sent as B's create (a stray node on the server), and the landing
/// brings in the server's document.
#[test]
fn a_reopened_marked_design_never_sends_an_answered_repair() {
    use Step::*;
    let (mut server, mut clients) = pair();
    play(
        &mut server,
        &mut clients,
        &[
            Delete(0, 16624628764171346628),
            Save(0),
            Send(0),
            Undo(0),
            Save(0),
            Move(1, 1661457918712614885),
            CatchUp(1),
            Send(0),
            Save(1),
            Send(1),
        ],
    );
    let repaired = clients[1].editor.core.replica().unwrap().repaired.clone();
    assert!(
        repaired
            .keys()
            .any(|key| matches!(key, SchematicKey::Node(_))),
        "B holds a repair with a new free node: {repaired:?}"
    );
    // Saved here, then closed while marked; it opens again with what the
    // stored log holds after the seq it was saved at.
    let saved = clients[1].editor.core.clone();
    let saved_at = saved.landed_seq().unwrap() as usize;
    let lacks: Vec<Vec<SchematicOp>> = server.log[saved_at..]
        .iter()
        .map(|entry| entry.ops.clone().unwrap_or_default())
        .collect();
    let mut editor = SchematicEditor {
        core: saved,
        ..SchematicEditor::default()
    };
    editor.restore_projection_from_core();
    editor
        .core
        .start_replica_marked(&server.doc, server.log.len() as i64, Some(&lacks));
    let ops = editor.unqueued(&[]);
    assert!(
        ops.is_empty(),
        "nothing of B's own is left to send: {ops:?}"
    );
    let mark = editor.queued_mark();
    editor.rebase(vec![], mark);
    land(&mut editor);
    assert_eq!(synced_projection(editor.core.document()), server.doc);
}

/// A places two copies of a part, unwired, far from the rest, and both
/// clients take them: every pin of the fixture is wired, and these are not.
/// Returns them with the first copy's first pin.
fn two_placed_parts(
    server: &mut Server,
    clients: &mut [Client],
) -> (SymbolId, SymbolId, crate::core::PinKey) {
    let core = &mut clients[0].editor.core;
    let like = by_reference(core, "R1");
    let at = position(core, like).unwrap();
    let placed: Vec<SymbolId> = [(0u128, "R90"), (1, "R91")]
        .into_iter()
        .map(|(n, reference)| {
            place_like(
                core,
                like,
                reference,
                0x5EED_2000_0000_0000_0000_0000_0000_0000 + n,
                Point::new(at.x + 2_000 * (1 + n as i64), at.y + 3_000),
            )
            .expect("a copy placed")
        })
        .collect();
    clients[0].editor.restore_projection_from_core();
    publish(clients, server, 0);
    let core = &clients[1].editor.core;
    let pin = core
        .document()
        .sheets
        .values()
        .find_map(|sheet| sheet.symbols.get(&placed[0]))
        .expect("B took the copies")
        .pin_order
        .first()
        .unwrap()
        .clone();
    (placed[0], placed[1], pin)
}

/// Draw a new wire from a new free node to `symbol`'s pin `pin`, as one
/// step ([`wire_to`] with the pin chosen).
fn wire_to_pin(
    core: &mut EditorCore,
    symbol: SymbolId,
    pin: &crate::core::PinKey,
    seed: u128,
) -> bool {
    use crate::core::{
        Anchor, NodeId, NodeKind, PinAnchor, TopologyNode, WireEdge, WireEdgeId, WireEndpoint,
        WirePath, WirePathId,
    };
    let Some(sheet) = sheet_of(core, symbol) else {
        return false;
    };
    let Some(at) = core.document().sheets[&sheet].symbols[&symbol].absolute_pin_position(pin)
    else {
        return false;
    };
    replace(core, |doc| {
        let edge = WireEdgeId::new(Uuid::from_u128(seed + 1));
        let node = NodeId::new(Uuid::from_u128(seed + 2));
        let from = Point::new(at.x + 400, at.y);
        let path = WirePath {
            id: WirePathId::new(Uuid::from_u128(seed)),
            logical_net: None,
            edges: std::collections::BTreeMap::from([(
                edge,
                WireEdge {
                    id: edge,
                    start: WireEndpoint {
                        position: from,
                        anchor: Anchor::Free(node),
                    },
                    end: WireEndpoint {
                        position: at,
                        anchor: Anchor::Pin(PinAnchor {
                            symbol_id: symbol,
                            pin: pin.clone(),
                            legacy: None,
                        }),
                    },
                },
            )]),
            edge_order: vec![edge],
        };
        let sheet = doc.sheets.get_mut(&sheet).unwrap();
        sheet.nodes.insert(
            node,
            TopologyNode {
                id: node,
                kind: NodeKind::Free,
                position: from,
            },
        );
        sheet.wire_paths.insert(path.id, path);
    })
}

/// Put a no-connect on `symbol`'s pin `pin`, as one step.
fn no_connect_on(
    core: &mut EditorCore,
    symbol: SymbolId,
    pin: &crate::core::PinKey,
    id: u128,
) -> Option<crate::core::NoConnectId> {
    use crate::core::{Anchor, NoConnect, NoConnectId, PinAnchor};
    let sheet = sheet_of(core, symbol)?;
    let at = core.document().sheets[&sheet].symbols[&symbol].absolute_pin_position(pin)?;
    let id = NoConnectId::new(Uuid::from_u128(id));
    replace(core, |doc| {
        doc.sheets.get_mut(&sheet).unwrap().no_connects.insert(
            id,
            NoConnect {
                id,
                position: at,
                anchor: Some(Anchor::Pin(PinAnchor {
                    symbol_id: symbol,
                    pin: pin.clone(),
                    legacy: None,
                })),
            },
        );
    })
    .then_some(id)
}

/// Drop pin `pin` from `symbol`'s definition, as one step: a part swapped
/// for one without that pin. No delete.
fn drop_pin(core: &mut EditorCore, symbol: SymbolId, pin: &crate::core::PinKey) -> bool {
    let Some(sheet) = sheet_of(core, symbol) else {
        return false;
    };
    replace(core, |doc| {
        let part = doc
            .sheets
            .get_mut(&sheet)
            .unwrap()
            .symbols
            .get_mut(&symbol)
            .unwrap();
        part.pins.remove(pin);
        part.pin_order.retain(|key| key != pin);
    })
}

/// The tail both pin-drop repros share, from B's as-sent confirm on: B
/// edits a part no one wrote ("marked") and grabs it, so the drag holds the
/// landing across the confirm; B's save marks the design and the next
/// connection requeues before any landing. Returns the part B edited and
/// what the requeue queued.
fn mark_and_requeue_under_a_drag(
    server: &mut Server,
    clients: &mut [Client],
) -> (SymbolId, Vec<SchematicOp>) {
    use Step::*;
    let written: HashSet<SchematicKey> = server
        .log
        .iter()
        .flat_map(|entry| entry.ops.iter().flatten())
        .map(|op| op.key().clone())
        .collect();
    let other = symbols(&clients[1].editor.core)
        .into_iter()
        .find(|id| !written.contains(&SchematicKey::Symbol(*id)))
        .unwrap();
    assert!(set_value(&mut clients[1].editor.core, other, "marked"));
    clients[1].editor.restore_projection_from_core();
    let grab = clients[1]
        .editor
        .symbols
        .iter()
        .position(|symbol| symbol.uid == other.0)
        .unwrap() as u64;
    play(
        server,
        clients,
        &[Grab(1, grab), CatchUp(1), SaveMarked(1), CatchUp(1)],
    );
    assert!(
        clients[1].editor.has_primary_symbol_drag(),
        "the drag held the landing"
    );
    let requeued: Vec<SchematicOp> = clients[1]
        .queue
        .iter()
        .flat_map(|tx| tx.ops.clone())
        .collect();
    (other, requeued)
}

/// conv-F2 F2, pin drop: A swaps part S for one without pin P (a
/// definition write, no delete) in the same save as deleting another part
/// on that sheet, and sends it. A undoes both and saves, unsent. B draws a
/// new wire W onto P. A's change lands at B: the delete makes the landing
/// free every dangling end on the sheet, so W's end on P moves onto a new
/// free node N; but the freed anchor named S, which no op deletes, so the
/// repair is never recorded (`repair_causes_of`). A's undo reaches the
/// server first, so B's write of W is stored as sent, P back. B holds a drag
/// across that confirm and marks the design with an edit of its own. The
/// requeue before any landing must not send the repair as B's write, and B's
/// marked edit must reach the server.
#[test]
fn a_requeue_never_sends_a_repair_a_dropped_pin_made() {
    let (mut server, mut clients) = pair();
    let (part, gone, pin) = two_placed_parts(&mut server, &mut clients);
    // A: delete another part, swap S for one without P; send.
    assert!(delete_symbol(&mut clients[0].editor.core, gone));
    assert!(drop_pin(&mut clients[0].editor.core, part, &pin));
    clients[0].editor.restore_projection_from_core();
    clients[0].save();
    while clients[0].sent < clients[0].queue.len() {
        clients[0].send(&mut server);
    }
    assert!(
        server.log.iter().all(|entry| entry.reason.is_none()),
        "A's swap is accepted: {:?}",
        server.log
    );
    // A undoes both; saved, not sent.
    clients[0].editor.undo();
    clients[0].editor.undo();
    clients[0].editor.restore_projection_from_core();
    clients[0].save();
    // B draws W onto P, unsent, and A's swap lands.
    let seed = 0x5EED_0000_0000_0000_0000_0000_0000_0000u128;
    let wire = SchematicKey::WirePath(crate::core::WirePathId::new(Uuid::from_u128(seed)));
    assert!(wire_to_pin(&mut clients[1].editor.core, part, &pin, seed));
    clients[1].editor.restore_projection_from_core();
    clients[1].catch_up(&server);
    let freed: Vec<SchematicKey> = {
        use crate::core::Anchor;
        let doc = clients[1].editor.core.document();
        let path = doc
            .sheets
            .values()
            .find_map(|sheet| {
                sheet
                    .wire_paths
                    .get(&crate::core::WirePathId::new(Uuid::from_u128(seed)))
            })
            .expect("B still holds W");
        path.edges
            .values()
            .flat_map(|edge| [&edge.start.anchor, &edge.end.anchor])
            .filter_map(|anchor| match anchor {
                Anchor::Free(node)
                    if *node != crate::core::NodeId::new(Uuid::from_u128(seed + 2)) =>
                {
                    Some(SchematicKey::Node(*node))
                }
                _ => None,
            })
            .collect()
    };
    assert_eq!(
        freed.len(),
        1,
        "the landing freed W's end on P onto a new node"
    );
    // A's undo reaches the server; then B's write of W, stored as sent.
    while clients[0].sent < clients[0].queue.len() {
        clients[0].send(&mut server);
    }
    clients[1].save();
    while clients[1].sent < clients[1].queue.len() {
        clients[1].send(&mut server);
    }
    let last = server.log.last().unwrap();
    assert_eq!(last.client, 1);
    assert!(
        last.ops
            .as_ref()
            .is_some_and(|ops| ops.iter().any(|op| *op.key() == wire)),
        "B's write of W is stored: {last:?}"
    );
    let (other, requeued) = mark_and_requeue_under_a_drag(&mut server, &mut clients);
    assert!(
        requeued
            .iter()
            .all(|op| *op.key() != wire && !freed.contains(op.key())),
        "the requeue sends no part of the repair: {requeued:?}"
    );
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
    let refused: Vec<&String> = server
        .log
        .iter()
        .filter_map(|entry| entry.reason.as_ref())
        .collect();
    assert!(refused.is_empty(), "nothing is refused: {refused:?}");
    assert_eq!(
        value_of(&clients[1].editor.core, other).as_deref(),
        Some("marked"),
        "B's marked edit reached the server"
    );
}

/// conv-F2 F2, no-connect: A deletes part S and sends it, then undoes it
/// and saves, unsent. B puts a no-connect on S's pin P. A's delete lands at
/// B, and the landing's repair deletes B's no-connect (its pin is gone);
/// `repaired` records it, held by the no-connect itself. A's
/// undo reaches the server first, so B's create of the no-connect is stored
/// as sent, S back. B holds a drag across that confirm and marks the design.
/// The requeue before any landing must not send the repair's delete of B's
/// own no-connect as B's write.
#[test]
fn a_requeue_never_sends_a_repairs_delete_of_my_no_connect() {
    let (mut server, mut clients) = pair();
    let (part, _, pin) = two_placed_parts(&mut server, &mut clients);
    assert!(delete_symbol(&mut clients[0].editor.core, part));
    clients[0].editor.restore_projection_from_core();
    clients[0].save();
    while clients[0].sent < clients[0].queue.len() {
        clients[0].send(&mut server);
    }
    clients[0].editor.undo();
    clients[0].editor.restore_projection_from_core();
    clients[0].save();
    let mark = no_connect_on(
        &mut clients[1].editor.core,
        part,
        &pin,
        0x5EED_1000_0000_0000_0000_0000_0000_0000,
    )
    .expect("B's no-connect");
    let mark = SchematicKey::NoConnect(mark);
    clients[1].editor.restore_projection_from_core();
    clients[1].catch_up(&server);
    assert!(
        !crate::ops::Document::contains(clients[1].editor.core.document(), &mark),
        "the landing's repair deleted B's no-connect"
    );
    while clients[0].sent < clients[0].queue.len() {
        clients[0].send(&mut server);
    }
    clients[1].save();
    while clients[1].sent < clients[1].queue.len() {
        clients[1].send(&mut server);
    }
    assert!(
        crate::ops::Document::contains(&server.doc, &mark),
        "B's create of the no-connect is stored, S back: {:?}",
        server.log.last()
    );
    let (_, requeued) = mark_and_requeue_under_a_drag(&mut server, &mut clients);
    assert!(
        requeued.iter().all(|op| *op.key() != mark),
        "the requeue sends no part of the repair: {requeued:?}"
    );
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
    assert!(
        crate::ops::Document::contains(&server.doc, &mark),
        "B's own no-connect survives on the server"
    );
}

/// A save that could only mark the design leaves its edits unanswered
/// until the requeue: a rebuild before it keeps them.
#[test]
fn an_edit_a_marked_save_carried_survives_until_the_requeue() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    assert!(set_value(&mut clients[0].editor.core, r1, "mine"));
    clients[0].since_save.push((r1, "mine".into()));
    clients[0].save_marked();
    // The mark came in mid-connection: its requeue waits for the next one.
    clients[0].marked = false;
    // Later saves queue newer edits; the marked one is still owed.
    clients[0].save();
    // B moves something else; A's round rebuilds before any requeue.
    assert!(drag(&mut clients[1].editor.core, r2, 2));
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
    assert_eq!(value(&clients[0].editor.core), Some("mine".into()));
    // The next connection requeues it (the harness checks it is sent).
    clients[0].marked = true;
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
    assert_eq!(value(&clients[0].editor.core), Some("mine".into()));
}

/// A delete from someone else waits while the object has an edit only a
/// marked save carried, even when a later save queued newer edits: the
/// requeue must still find it there.
#[test]
fn a_delete_waits_for_an_edit_only_a_marked_save_carried() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    assert!(set_value(&mut clients[0].editor.core, r1, "mine"));
    clients[0].since_save.push((r1, "mine".into()));
    clients[0].save_marked();
    clients[0].marked = false;
    assert!(drag(&mut clients[0].editor.core, r2, 3));
    clients[0].save();
    assert!(delete_symbol(&mut clients[1].editor.core, r1));
    publish(&mut clients, &mut server, 1);
    assert!(
        position(&clients[0].editor.core, r1).is_some(),
        "the delete waits for the requeue"
    );
    clients[0].marked = true;
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
}

/// A routed chat apply's copy replaces the core while a save drained from
/// the old one is in flight: that save's clock (on the old core's timeline)
/// never counts the copy's own edits as queued.
#[test]
fn a_routed_copys_edits_stay_unanswered_after_an_older_save() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    assert!(drag(&mut clients[0].editor.core, r2, 1));
    let mut copy = clients[0].editor.core.clone();
    assert!(drag(&mut clients[0].editor.core, r2, 2));
    assert!(drag(&mut clients[0].editor.core, r2, 3));
    // The old core's save drains here; it commits after the swap.
    let clock = clients[0].editor.core.local_clock();
    let drained = clients[0].editor.core.take_captured_edits();
    assert!(set_value(&mut copy, r1, "routed"));
    copy.adopt_replica(&mut clients[0].editor.core);
    clients[0].editor.core = copy;
    clients[0].editor.restore_projection_from_core();
    for (intent, ops) in drained {
        clients[0].push(intent, ops);
    }
    clients[0].editor.core.note_queued(clock);
    // The next round re-reads what is unanswered: the copy's edit is.
    let queued_mark = clients[0].editor.queued_mark();
    let pending = clients[0].pending();
    clients[0].editor.rebase(pending, queued_mark);
    let replica = clients[0].editor.core.replica().unwrap();
    assert!(
        replica.local.get(&SchematicKey::Symbol(r1)).is_some(),
        "the copy's edit was counted as queued"
    );
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
}

/// The requeue of a marked design never sends back a change from someone
/// else that is confirmed but waits to land (here, under a drag).
#[test]
fn the_requeue_leaves_out_changes_still_waiting_to_land() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    assert!(set_value(&mut clients[0].editor.core, r1, "mine"));
    clients[0].since_save.push((r1, "mine".into()));
    clients[0].save_marked();
    let a = &mut clients[0].editor;
    assert!(a.begin_primary_symbol_drag(r1.into_uuid(), &HashSet::from([r1.into_uuid()])));
    assert!(drag(&mut clients[1].editor.core, r2, 2));
    publish(&mut clients, &mut server, 1);
    assert!(
        clients[0].editor.core.remote_waiting(),
        "B's move waits for the drag"
    );
    let ops = clients[0].editor.unqueued(&[]);
    assert!(
        ops.iter()
            .any(|op| matches!(op.key(), SchematicKey::Symbol(id) if *id == r1)),
        "the marked edit is requeued: {ops:?}"
    );
    let r2_paths: HashSet<_> =
        crate::core::affected_wire_paths(clients[0].editor.core.document(), r2)
            .into_iter()
            .collect();
    assert!(
        !ops.iter().any(|op| match op.key() {
            SchematicKey::Symbol(id) => *id == r2,
            SchematicKey::WirePath(path) => r2_paths.contains(path),
            _ => false,
        }),
        "B's waiting move is not sent back: {ops:?}"
    );
}

/// A landing prepared before a save queued this editor's writes is out of
/// date though the document is the same: installed, it would park the
/// delete that the save lets through.
#[test]
fn a_landing_overtaken_by_a_save_waits_for_the_next() {
    let (mut server, mut clients) = pair();
    let r1 = by_reference(&clients[0].editor.core, "R1");
    let r2 = unrelated(&clients[0].editor.core, r1);
    // A's edit of R1 is not saved yet when B deletes R1 and edits R2.
    assert!(set_value(&mut clients[0].editor.core, r1, "1M"));
    assert!(delete_symbol(&mut clients[1].editor.core, r1));
    assert!(set_value(&mut clients[1].editor.core, r2, "100n"));
    publish_without_landing(&mut clients, &mut server, 1);

    let a = &mut clients[0];
    let mut planned = a.editor.begin_remote_landing().unwrap().prepare();
    a.save();
    assert!(
        a.editor.finish_remote_landing(&mut planned).is_none(),
        "planned before the save"
    );
    assert!(land(&mut a.editor).is_some());
    assert!(position(&a.editor.core, r1).is_none(), "the delete landed");
    assert_eq!(value_of(&a.editor.core, r2).as_deref(), Some("100n"));
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
}

/// tokito#1462: a design closed while marked, whose saved document lacks a
/// change someone else made after it was saved, opens again. The requeue
/// sends only this editor's own write, never the saved document's older
/// value over the other person's newer one, and the landing brings that
/// change in.
#[test]
fn a_reopened_marked_design_never_sends_back_what_its_save_lacked() {
    let document = fixture();
    let start = EditorCore::from_v2(&document).unwrap();
    let r1 = by_reference(&start, "R1");
    let r2 = unrelated(&start, r1);
    // Saved here (marked) at seq 0, with an edit of this editor's own.
    let mut saved = start.clone();
    assert!(set_value(&mut saved, r2, "mine"));
    // Someone else's newer change, confirmed after that save.
    let theirs = SchematicOp::Set {
        key: SchematicKey::Symbol(r1),
        reg: crate::ops::schematic::SchematicReg::SymbolValue(Some("theirs".into())),
        base_rev: 0,
    };
    let mut confirmed = start.document().clone();
    apply(
        &mut confirmed,
        vec![theirs.clone()],
        VersionCheck::LastWriterWins(&Revs::new()),
        1,
    )
    .unwrap();

    // The design opens again from its saved document.
    let mut editor = SchematicEditor {
        core: saved,
        ..SchematicEditor::default()
    };
    editor.restore_projection_from_core();
    editor
        .core
        .start_replica_marked(&confirmed, 1, Some(&[vec![theirs]]));
    let ops = editor.unqueued(&[]);
    assert!(
        !ops.iter()
            .any(|op| matches!(op.key(), SchematicKey::Symbol(id) if *id == r1)),
        "the saved document's older value is not sent: {ops:?}"
    );
    assert!(
        ops.iter()
            .any(|op| matches!(op.key(), SchematicKey::Symbol(id) if *id == r2)),
        "this editor's own edit is: {ops:?}"
    );
    let mark = editor.queued_mark();
    editor.rebase(vec![ops], mark);
    assert_eq!(editor.core.landed_seq(), None, "nothing has landed yet");
    land(&mut editor);
    assert_eq!(value_of(&editor.core, r1).as_deref(), Some("theirs"));
    assert_eq!(value_of(&editor.core, r2).as_deref(), Some("mine"));
    assert_eq!(
        editor.core.landed_seq(),
        Some(1),
        "a save now records that the document holds seq 1"
    );
}

/// conv-F2 r1 F1: a design closed while marked, with a drag of a wire's free
/// end onto a new free node. A teammate's write of the wire's net alone
/// (confirmed after the save) is lacked. It does not leave the wire's ends
/// out of the requeue: the new node goes up with the wire, and the server
/// accepts the requeue, so B's marked edits are not lost with it.
#[test]
fn a_reopened_wire_whose_net_alone_was_lacked_still_sends_its_new_end() {
    for lacked in [true, false] {
        let document = fixture();
        let mut start = EditorCore::from_v2(&document).unwrap();
        let r1 = by_reference(&start, "R1");
        let seed = 0xf1f1_0000_u128;
        assert!(wire_to(&mut start, r1, seed));
        let wire = crate::core::WirePathId::new(Uuid::from_u128(seed));
        let edge = crate::core::WireEdgeId::new(Uuid::from_u128(seed + 1));
        let new_end = crate::core::NodeId::new(Uuid::from_u128(seed + 3));
        let sheet = sheet_of(&start, r1).unwrap();
        let net = *start.document().logical_nets.keys().next().unwrap();
        assert!(replace(&mut start, |doc| {
            doc.sheets
                .get_mut(&sheet)
                .unwrap()
                .wire_paths
                .get_mut(&wire)
                .unwrap()
                .logical_net = Some(net);
        }));
        // Saved here (marked) at seq 0: B dragged the wire's free end onto a
        // new free node.
        let mut saved = start.clone();
        assert!(replace(&mut saved, |doc| {
            let sheet = doc.sheets.get_mut(&sheet).unwrap();
            let edge = sheet
                .wire_paths
                .get_mut(&wire)
                .unwrap()
                .edges
                .get_mut(&edge)
                .unwrap();
            let at = Point::new(edge.start.position.x + 400, edge.start.position.y);
            let old = std::mem::replace(&mut edge.start.anchor, crate::core::Anchor::Free(new_end));
            edge.start.position = at;
            if let crate::core::Anchor::Free(old) = old {
                sheet.nodes.remove(&old);
            }
            sheet.nodes.insert(
                new_end,
                crate::core::TopologyNode {
                    id: new_end,
                    kind: crate::core::NodeKind::Free,
                    position: at,
                },
            );
        }));
        // Someone else's write of the wire's net, confirmed after that save.
        let theirs = SchematicOp::Set {
            key: SchematicKey::WirePath(wire),
            reg: crate::ops::schematic::SchematicReg::WireNet(None),
            base_rev: 0,
        };
        let mut confirmed = start.document().clone();
        let lacks: Vec<Vec<SchematicOp>> = if lacked {
            apply(
                &mut confirmed,
                vec![theirs.clone()],
                VersionCheck::LastWriterWins(&Revs::new()),
                1,
            )
            .unwrap();
            vec![vec![theirs]]
        } else {
            Vec::new()
        };

        let mut editor = SchematicEditor {
            core: saved,
            ..SchematicEditor::default()
        };
        editor.restore_projection_from_core();
        editor
            .core
            .start_replica_marked(&confirmed, 1, Some(&lacks));
        let ops = editor.unqueued(&[]);
        assert!(
            ops.iter()
                .any(|op| matches!(op, SchematicOp::Put { key, .. } if *key == SchematicKey::Node(new_end))),
            "lacked {lacked}: the wire's new end goes up: {ops:?}"
        );
        let mut server = confirmed.clone();
        let author = Author {
            client_id: client_id(0),
            actor: actor_of(0),
            base_seq: 1,
            intent: Intent::Edit,
        };
        assert!(
            SchematicPipeline::new()
                .commit(&mut server, ops.clone(), author, 2)
                .is_ok(),
            "lacked {lacked}: the server's pipeline accepts the requeue: {ops:?}"
        );
    }
}

/// A change the saved document lacked at reopen has no known author: the
/// one-author guess never names the next change's author for it.
#[test]
fn a_reopened_designs_missing_change_is_not_named_for_the_live_author() {
    let document = fixture();
    let start = EditorCore::from_v2(&document).unwrap();
    let r1 = by_reference(&start, "R1");
    let r2 = unrelated(&start, r1);
    let theirs = SchematicOp::Set {
        key: SchematicKey::Symbol(r1),
        reg: crate::ops::schematic::SchematicReg::SymbolValue(Some("theirs".into())),
        base_rev: 0,
    };
    let mut confirmed = start.document().clone();
    apply(
        &mut confirmed,
        vec![theirs.clone()],
        VersionCheck::LastWriterWins(&Revs::new()),
        1,
    )
    .unwrap();
    let mut editor = open(&document);
    editor
        .core
        .start_replica_marked(&confirmed, 1, Some(&[vec![theirs]]));
    let ours = editor.unqueued(&[]);
    let mark = editor.queued_mark();
    editor.rebase(vec![ours], mark);
    let b_value = SchematicOp::Set {
        key: SchematicKey::Symbol(r2),
        reg: crate::ops::schematic::SchematicReg::SymbolValue(Some("b's".into())),
        base_rev: 0,
    };
    editor
        .apply_confirmed(Confirm {
            actor: Some(account_of_b()),
            ..tx(2, false, vec![b_value])
        })
        .unwrap();
    let mark = editor.queued_mark();
    editor.rebase(Vec::new(), mark);
    let landed = land(&mut editor).expect("both land");
    assert_eq!(landed.by.get(&SchematicKey::Symbol(r1)), None);
    assert_eq!(
        landed.by.get(&SchematicKey::Symbol(r2)),
        Some(&account_of_b())
    );
}

/// The same reopen when the stored log no longer reaches back to the save
/// (folded, or the save's seq unknown): nothing in the saved document can be
/// told from what it lacks, so none of the difference is sent, and the
/// confirmed copy lands.
#[test]
fn a_reopened_marked_design_with_no_log_back_to_its_save_sends_nothing() {
    let document = fixture();
    let start = EditorCore::from_v2(&document).unwrap();
    let r1 = by_reference(&start, "R1");
    let mut confirmed = start.document().clone();
    let theirs = SchematicOp::Set {
        key: SchematicKey::Symbol(r1),
        reg: crate::ops::schematic::SchematicReg::SymbolValue(Some("theirs".into())),
        base_rev: 0,
    };
    apply(
        &mut confirmed,
        vec![theirs],
        VersionCheck::LastWriterWins(&Revs::new()),
        1,
    )
    .unwrap();
    let mut editor = open(&document);
    editor.core.start_replica_marked(&confirmed, 1, None);
    assert!(editor.unqueued(&[]).is_empty());
    let mark = editor.queued_mark();
    editor.rebase(Vec::new(), mark);
    land(&mut editor);
    assert_eq!(value_of(&editor.core, r1).as_deref(), Some("theirs"));
}

/// A requeue carries the edits captured since the last save, so it drops
/// them: the next save must not queue them a second time (a create sent
/// twice is skipped by every replica, and the edits merged into it with it).
#[test]
fn a_requeue_takes_the_unsaved_edits_with_it() {
    let mut editor = open(&fixture());
    editor.core.restart_queue();
    let confirmed = editor.core.document().clone();
    editor.core.start_replica(&confirmed, 0);
    editor.core.note_marked();
    let symbol = symbols(&editor.core)[0];
    assert!(set_value(&mut editor.core, symbol, "47k"));
    let ops = editor.unqueued(&[]);
    assert!(!ops.is_empty(), "the requeue carries the unsaved edit");
    assert!(
        editor.core.take_captured_edits().is_empty(),
        "and the next save does not queue it again"
    );
}

fn value_write(symbol: SymbolId, value: &str) -> SchematicOp {
    SchematicOp::Set {
        key: SchematicKey::Symbol(symbol),
        reg: SchematicReg::SymbolValue(Some(value.into())),
        base_rev: 0,
    }
}

/// The first symbol holds the value of my undo, queued; a teammate's value
/// for it lands while the undo is unanswered, then my undo is confirmed,
/// stored without its write. Returns the editor, rebased with nothing
/// pending, and two of its symbols.
fn account_dropped_my_undo() -> (SchematicEditor, SymbolId, SymbolId) {
    let mut editor = landed_editor();
    let ids = symbols(&editor.core);
    let (first, second) = (ids[0], ids[1]);
    assert!(set_value(&mut editor.core, first, "undone"));
    let clock = editor.core.local_clock();
    let undo: Vec<SchematicOp> = editor
        .core
        .take_captured_edits()
        .into_iter()
        .flat_map(|(_, ops)| ops)
        .collect();
    assert!(!undo.is_empty(), "the undo is captured");
    editor.core.note_queued(clock);
    editor
        .apply_confirmed(Confirm {
            actor: Some(actor_of(1)),
            ..tx(1, false, vec![value_write(first, "theirs")])
        })
        .unwrap();
    let mark = editor.queued_mark();
    editor.rebase(vec![undo.clone()], mark);
    // Nothing changes on the canvas: the pending undo holds the value.
    land(&mut editor);
    assert!(
        !editor.core.remote_waiting(),
        "the teammate's change landed"
    );
    assert_eq!(value_of(&editor.core, first).as_deref(), Some("undone"));
    editor
        .apply_confirmed(Confirm {
            sent: Some(undo),
            ..tx(2, false, Vec::new())
        })
        .unwrap();
    let mark = editor.queued_mark();
    editor.rebase(Vec::new(), mark);
    (editor, first, second)
}

/// An undo the account stored without is not an edit still owed: the requeue
/// of a design marked later, before any landing, leaves its symbol alone.
#[test]
fn a_requeue_never_sends_an_undo_the_account_dropped() {
    let (mut editor, first, second) = account_dropped_my_undo();
    editor.core.note_marked();
    assert!(set_value(&mut editor.core, second, "later"));
    let ops = editor.unqueued(&[]);
    assert!(
        !ops.iter()
            .any(|op| *op.key() == SchematicKey::Symbol(first)),
        "{ops:?}"
    );
    assert!(
        ops.iter()
            .any(|op| *op.key() == SchematicKey::Symbol(second)),
        "{ops:?}"
    );
}

/// A newer edit of what the dropped undo wrote is still this editor's to
/// send.
#[test]
fn a_newer_edit_after_an_undo_the_account_dropped_still_goes_out() {
    let (mut editor, first, _) = account_dropped_my_undo();
    editor.core.note_marked();
    assert!(set_value(&mut editor.core, first, "newer"));
    let ops = editor.unqueued(&[]);
    assert!(
        ops.iter().any(|op| matches!(
            op,
            SchematicOp::Set { key, reg: SchematicReg::SymbolValue(Some(value)), .. }
                if *key == SchematicKey::Symbol(first) && value == "newer"
        )),
        "{ops:?}"
    );
}
