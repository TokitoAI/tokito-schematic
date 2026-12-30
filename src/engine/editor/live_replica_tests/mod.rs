//! Remote changes landing in the editor in place (cloud sync T2.5,
//! tokito#1421): convergence, gestures, undo, sheet ids, cost.

use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};

use crate::core::{Command, CoreDocument, Point, Sheet, SheetId, SymbolId};
use crate::models::SchematicDocument;
use crate::ops::coalesce;
use crate::ops::pipeline::{Author, SchematicPipeline};
use crate::ops::repair::Notes;
use crate::ops::schematic::{synced_projection, SchematicKey, SchematicOp, SchematicReg};
use crate::ops::undo::{SkipWhy, Skipped};
use crate::ops::MAX_TX_BYTES;
use crate::ops::{apply, Intent, Op, Revs, VersionCheck};
use crate::services::live_docs::{Confirm, Replica};
use crate::store::doc_outbox::ENVELOPE_BYTES;
use proptest::prelude::*;
use uuid::Uuid;

use crate::engine::editor::core_runtime::{whole_document_work, CoreStep, EditorCore};
use crate::engine::editor::live_replica::Landed;
use crate::engine::editor::sheets::hydrate_active_sheet;
use crate::engine::editor::{PreparedRemoteLanding, SchematicEditor};

mod abandon;
mod convergence;
mod glow;
mod landing;
mod repairs;
mod requeue;
mod undo;

fn fixture() -> SchematicDocument {
    serde_json::from_str(include_str!(
        "../../../../tests/fixtures/qa-analog-cloud-v5.json"
    ))
    .unwrap()
}

fn open(document: &SchematicDocument) -> SchematicEditor {
    let mut editor = SchematicEditor::default();
    hydrate_active_sheet(&mut editor, document, "root").unwrap();
    editor
}

/// What the server logged for one transaction.
#[derive(Clone, Debug)]
struct Entry {
    seq: i64,
    client: usize,
    ops: Option<Vec<SchematicOp>>,
    notes: Option<Notes>,
    reason: Option<String>,
}

/// The account's server: an ordered log. Every transaction goes through the owner pipeline
/// (`crate::ops::pipeline`), as the server's live commit does.
struct Server {
    doc: CoreDocument,
    log: Vec<Entry>,
    pipeline: SchematicPipeline,
    /// A symbol value its validators refuse.
    refuse_value: Option<String>,
    /// Clients whose changes the server names no account for.
    nameless: Vec<usize>,
}

impl Server {
    fn new(doc: &CoreDocument) -> Self {
        Self {
            doc: synced_projection(doc),
            log: Vec::new(),
            pipeline: SchematicPipeline::new(),
            refuse_value: None,
            nameless: Vec::new(),
        }
    }

    fn commit(&mut self, client: usize, tx: &Tx) {
        let seq = self.log.len() as i64 + 1;
        let refused = self.refuse_value.as_ref().is_some_and(|value| {
            tx.ops.iter().any(|op| {
                matches!(op, SchematicOp::Set {
                    reg: crate::ops::schematic::SchematicReg::SymbolValue(Some(v)),
                    ..
                } if v == value)
            })
        });
        let outcome = if refused {
            Err("invariant: the validators refuse this value".to_string())
        } else {
            self.pipeline
                .commit(
                    &mut self.doc,
                    tx.ops.clone(),
                    Author {
                        client_id: client_id(client),
                        actor: actor_of(client),
                        base_seq: tx.base_seq,
                        intent: tx.intent,
                    },
                    seq,
                )
                .map(|committed| (committed.stored, committed.notes))
        };
        self.log.push(match outcome {
            Ok((stored, notes)) => Entry {
                seq,
                client,
                ops: Some(stored),
                notes,
                reason: None,
            },
            Err(reason) => Entry {
                seq,
                client,
                ops: None,
                notes: None,
                reason: Some(reason),
            },
        });
    }

    /// The log is pruned through its head, as `fake.rs` `prune` does: the
    /// owner pipeline forgets the writers so far. The log itself stays,
    /// since the clients read it by seq (a snapshot would bring them the
    /// same document).
    fn prune(&mut self) {
        let head = self.log.len() as i64;
        self.pipeline.forget_through(head);
    }
}

fn client_id(client: usize) -> Uuid {
    Uuid::from_u128(0xC0 + client as u128)
}

fn actor_of(client: usize) -> Uuid {
    Uuid::from_u128(0xB0 + client as u128)
}

/// A committed transaction with nothing known beyond its ops: no actor,
/// no send, no notes.
fn tx(seq: i64, mine: bool, ops: Vec<SchematicOp>) -> Confirm<CoreDocument> {
    Confirm {
        seq,
        mine,
        actor: None,
        sent: None,
        notes: None,
        ops,
    }
}

/// Land what waits, prepared on another thread as the app does, and check
/// the result against a full rebuild of the landed document: valid, its
/// connectivity rebuilt from scratch, and, where the active sheet shows the
/// change, the canvas re-projected in place as a local commit would.
fn land(editor: &mut SchematicEditor) -> Option<Landed> {
    let landing = editor.begin_remote_landing()?;
    let mut prepared = std::thread::spawn(move || landing.prepare())
        .join()
        .unwrap();
    let landed = editor.finish_remote_landing(&mut prepared)?;
    assert_matches_a_full_rebuild(editor, &landed);
    Some(landed)
}

fn assert_matches_a_full_rebuild(editor: &SchematicEditor, landed: &Landed) {
    let doc = editor.core.document();
    assert!(doc.validate().is_empty(), "the landed document is valid");
    let connectivity = crate::core::ConnectivitySnapshot::build(doc);
    assert!(
        editor.core.connectivity() == &connectivity,
        "the connectivity is the landed document's"
    );
    if !landed.shows_on(&editor.active_sheet_id) {
        return;
    }
    let mut rebuilt = editor.clone();
    rebuilt.restore_projection_from_core();
    assert_eq!(editor.active_sheet_id, rebuilt.active_sheet_id);
    assert!(canvas(editor).content_eq(&canvas(&rebuilt)), "the canvas");
    assert_eq!(net_groups(editor), net_groups(&rebuilt), "the wires' nets");
    assert_eq!(
        editor.clone().take_generated_warnings(),
        rebuilt.take_generated_warnings(),
        "the re-projection's warnings"
    );
    assert!(editor.sheets == rebuilt.sheets, "the sheets");
    assert_eq!(editor.connectivity_pin_net, rebuilt.connectivity_pin_net);
    assert_eq!(
        editor.connectivity_net_names,
        rebuilt.connectivity_net_names
    );
    assert_eq!(editor.unplaced_terminals(), rebuilt.unplaced_terminals());
    let markers = |editor: &SchematicEditor| {
        let mut markers: Vec<_> = editor
            .erc_markers
            .iter()
            .map(|m| {
                let at = (m.position.x.to_bits(), m.position.y.to_bits());
                (m.code.clone(), unnamed_nets_masked(&m.message), at)
            })
            .collect();
        markers.sort();
        markers
    };
    assert_eq!(markers(editor), markers(&rebuilt), "the ERC markers");
    assert!(
        editor.projection_matches_core(),
        "the canvas is the core's, as after a re-projection"
    );
}

/// The wire segments grouped by net: which wires share a net, whatever the
/// net's id.
fn net_groups(editor: &SchematicEditor) -> std::collections::BTreeSet<Vec<Uuid>> {
    let mut groups: std::collections::BTreeMap<Uuid, Vec<Uuid>> = Default::default();
    for segment in &editor.wire_segments {
        groups.entry(segment.net_id).or_default().push(segment.id);
    }
    groups
        .into_values()
        .map(|mut group| {
            group.sort();
            group
        })
        .collect()
}

/// The canvas, less what differs between any two re-projections of one
/// document: a net with no name is called `N$<n>` in the order a hash map
/// hands it out, and a junction dot core infers without a node gets a
/// fresh id (`net_sync::ensure_junctions_from_core`). Those names are
/// masked, and junctions compared by place.
fn canvas(editor: &SchematicEditor) -> crate::layout::canvas::CanvasSnapshot {
    let mut snapshot = editor.snapshot();
    for segment in &mut snapshot.wire_segments {
        segment.net = unnamed_nets_masked(&segment.net);
    }
    for junction in &mut snapshot.junctions {
        junction.id = Uuid::nil();
    }
    snapshot
}

fn unnamed_nets_masked(text: &str) -> String {
    let mut masked = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("N$") {
        masked.push_str(&rest[..at + 2]);
        rest = rest[at + 2..].trim_start_matches(|c: char| c.is_ascii_digit());
        masked.push('?');
    }
    masked.push_str(rest);
    masked
}

/// One queued transaction: what made it, the confirmed seq it was queued on, its ops.
#[derive(Clone, Debug)]
struct Tx {
    intent: Intent,
    base_seq: i64,
    ops: Vec<SchematicOp>,
    /// Sent, holding a barrier, or queued before a requeue: nothing before
    /// it merges into later ones.
    frozen: bool,
}

/// An op's coalescing metadata, as `doc_outbox::encode` builds it.
fn meta(op: &SchematicOp) -> coalesce::Queued<SchematicKey> {
    coalesce::Queued {
        key: op.key().clone(),
        action: coalesce::Action::of(op),
        bytes: serde_json::to_vec(op).unwrap().len() + 1,
    }
}

/// One desktop: the editor, its outbox (unanswered transactions, oldest
/// first, of which the first `sent` are with the server) and its cursor.
struct Client {
    id: usize,
    editor: SchematicEditor,
    queue: VecDeque<Tx>,
    sent: usize,
    seq: i64,
    /// No round has run yet: the first rebuilds, as `sync_document`'s does.
    first: bool,
    /// A save marked the design: the next connection requeues the
    /// difference.
    marked: bool,
    /// Values written since the last save that queued its edits.
    since_save: Vec<(SymbolId, String)>,
    /// Values a marked save carried that no later local step touched: the
    /// requeue must send each.
    owed: Vec<(SymbolId, String)>,
    /// A landing prepared and not yet finished, as one held by the app's
    /// worker while the editor moves on.
    in_flight: Option<PreparedRemoteLanding>,
    /// Every value write this client ever put in its outbox.
    queued_values: HashSet<(SymbolId, String)>,
}

impl Client {
    fn new(id: usize, document: &SchematicDocument, server: &Server) -> Self {
        let mut editor = open(document);
        editor.core.start_replica(&server.doc, 0);
        Self::with(id, editor)
    }

    fn with(id: usize, editor: SchematicEditor) -> Self {
        Self {
            id,
            editor,
            queue: VecDeque::new(),
            sent: 0,
            seq: 0,
            first: true,
            marked: false,
            since_save: Vec::new(),
            owed: Vec::new(),
            queued_values: HashSet::new(),
            in_flight: None,
        }
    }

    /// Note the value writes `ops` carry: a value register's write, or a
    /// whole symbol written with that value.
    fn enqueue(&mut self, ops: &[SchematicOp]) {
        let owed: Vec<(SymbolId, String)> =
            self.owed.iter().chain(&self.since_save).cloned().collect();
        for op in ops {
            let SchematicKey::Symbol(id) = op.key() else {
                continue;
            };
            let json = serde_json::to_string(op).unwrap();
            for (symbol, value) in &owed {
                if symbol == id && json.contains(&format!("\"{value}\"")) {
                    self.queued_values.insert((*symbol, value.clone()));
                }
            }
        }
    }

    /// A save that could not carry its edits: it marks the design, as
    /// `LiveDocs::saved` tells the core.
    fn save_marked(&mut self) {
        self.editor.core.discard_captured();
        self.editor.core.note_marked();
        self.marked = true;
        self.owed.append(&mut self.since_save);
    }

    /// A local step other than a value write: what was owed may be changed
    /// by it, so the oracle stops checking it.
    fn touched(&mut self) {
        self.owed.clear();
        self.since_save.clear();
    }

    /// A save: everything captured goes into the outbox. While the design is
    /// marked the outbox queues nothing and marks it again, as
    /// `doc_outbox::queue` does: these edits build on ones only the requeue
    /// sends, so the requeue carries them all.
    fn save(&mut self) {
        if self.marked {
            self.save_marked();
            return;
        }
        let clock = self.editor.core.local_clock();
        for (intent, ops) in self.editor.core.take_captured_edits() {
            if !ops.is_empty() {
                self.enqueue(&ops);
                self.push(intent, ops);
            }
        }
        self.editor.core.note_queued(clock);
        self.since_save.clear();
    }

    /// Queue a transaction on the confirmed seq, folding it into the open
    /// (unsent, after the last barrier) transactions as `doc_outbox::queue`
    /// does: `coalesce::plan` decides what merges and what is dropped.
    fn push(&mut self, intent: Intent, ops: Vec<SchematicOp>) {
        let open_from = self
            .queue
            .iter()
            .rposition(|tx| tx.frozen)
            .map_or(0, |i| i + 1);
        let window: Vec<coalesce::QueuedTx<SchematicKey>> = self
            .queue
            .iter()
            .skip(open_from)
            .enumerate()
            .map(|(n, tx)| coalesce::QueuedTx {
                seq: n as i64,
                intent: tx.intent.code(),
                ops: tx.ops.iter().map(meta).collect(),
            })
            .collect();
        let batch: Vec<coalesce::Queued<SchematicKey>> = ops.iter().map(meta).collect();
        let plan = coalesce::plan(
            &window,
            &batch,
            intent.code(),
            MAX_TX_BYTES - ENVELOPE_BYTES,
        );
        let dropped: HashSet<(i64, usize)> = plan.dropped.iter().copied().collect();
        let cut = self.queue.len() - plan.merged.len();
        let mut next = Tx {
            intent,
            base_seq: self.seq,
            ops: vec![],
            frozen: false,
        };
        for (n, tx) in self.queue.drain(cut..).enumerate() {
            let at = (cut - open_from + n) as i64;
            next.base_seq = next.base_seq.min(tx.base_seq);
            next.ops.extend(
                tx.ops
                    .into_iter()
                    .enumerate()
                    .filter(|(index, _)| !dropped.contains(&(at, *index)))
                    .map(|(_, op)| op),
            );
        }
        for (op, keep) in ops.into_iter().zip(&plan.keep) {
            if *keep {
                next.ops.push(op);
            }
        }
        if next.ops.is_empty() {
            return;
        }
        // A barrier freezes its own transaction: nothing before it merges
        // again (`open_from = txs.len()` in `doc_outbox`).
        next.frozen = next.ops.iter().any(coalesce::is_barrier);
        self.queue.push_back(next);
    }

    /// The unanswered transactions' ops, oldest first.
    fn pending(&self) -> Vec<Vec<SchematicOp>> {
        self.queue.iter().map(|tx| tx.ops.clone()).collect()
    }

    fn send(&mut self, server: &mut Server) {
        if let Some(tx) = self.queue.get_mut(self.sent) {
            tx.frozen = true;
            let tx = tx.clone();
            server.commit(self.id, &tx);
            self.sent += 1;
        }
    }

    /// One connection round, as `sync_document` runs it: catch up, then
    /// rebuild when anything but this client's own applied transactions
    /// came in; then the frame lands what it can.
    fn catch_up(&mut self, server: &Server) {
        self.receive(server);
        land(&mut self.editor);
    }

    /// The connection round without the frame's landing: requeue, apply
    /// what the server confirmed, and rebase when anything but this
    /// client's own applied transactions came in.
    fn receive(&mut self, server: &Server) {
        if std::mem::take(&mut self.marked) {
            // A new connection: the marked difference is queued first.
            let pending = self.pending();
            let ops = self.editor.unqueued(&pending);
            self.enqueue(&ops);
            for owed in self.owed.drain(..) {
                let (symbol, value) = &owed;
                assert!(
                    self.queued_values.contains(&owed),
                    "client {}: the marked edit {value} of {symbol:?} is neither queued nor requeued",
                    self.id
                );
            }
            // The difference is taken over every queued transaction as the
            // confirmed copy takes it, one it refuses left out: it never
            // merges into them, as `doc_outbox::requeue` raises the floor.
            if !ops.is_empty() {
                for tx in &mut self.queue {
                    tx.frozen = true;
                }
            }
            self.push(Intent::Edit, ops);
        }
        let mut changed = std::mem::take(&mut self.first);
        for entry in &server.log[self.seq as usize..] {
            let mine = entry.client == self.id;
            if mine {
                // The connection hands the frame the account's notes on this
                // client's own transactions before it confirms them.
                let told = match (&entry.ops, &entry.notes, &entry.reason) {
                    (Some(_), Some(notes), _) if !notes.is_empty() => Some((notes.clone(), None)),
                    (None, _, Some(reason)) => crate::services::live_docs::parse_name_taken(reason)
                        .map(|name| (Notes::default(), Some(name))),
                    _ => None,
                };
                if let Some((notes, refused_name)) = told {
                    self.editor.apply_live_note(
                        &crate::services::live_docs::LiveNote {
                            seq: 0,
                            doc: crate::ops::DocKind::Schematic,
                            client_seq: entry.seq,
                            notes,
                            made_at: std::time::SystemTime::now(),
                            refused_name,
                        },
                        std::time::Instant::now(),
                    );
                }
            }
            if let Some(ops) = &entry.ops {
                // The account the server names for another client's change.
                let actor = (!mine && !server.nameless.contains(&entry.client))
                    .then(|| actor_of(entry.client));
                // One of this client's own the server stored differently
                // from how it was sent lands as a change, as the connection
                // confirms it.
                let as_sent = mine && self.queue.front().is_some_and(|tx| tx.ops == *ops);
                let sent = (mine && !as_sent)
                    .then(|| self.queue.front().map(|tx| tx.ops.clone()))
                    .flatten();
                let notes = (mine && !as_sent).then(|| entry.notes.clone()).flatten();
                self.editor
                    .apply_confirmed(Confirm {
                        seq: entry.seq,
                        mine: as_sent,
                        actor,
                        sent,
                        notes,
                        ops: ops.clone(),
                    })
                    .unwrap();
                changed |= !as_sent;
            } else if mine {
                changed = true;
            }
            if mine {
                self.queue.pop_front();
                self.sent -= 1;
            }
            self.seq = entry.seq;
        }
        // As the connection does after each chunk of confirms.
        changed |= self.editor.rebase_due();
        if changed {
            let queued_mark = self.editor.queued_mark();
            let pending = self.pending();
            self.editor.rebase(pending, queued_mark);
        }
    }

    /// Prepare a landing now and finish it at a later step.
    fn prepare_landing(&mut self) {
        if self.in_flight.is_none() {
            self.in_flight = self
                .editor
                .begin_remote_landing()
                .map(|landing| landing.prepare());
        }
    }

    /// Finish the landing prepared earlier: it lands only if nothing it
    /// read has changed since; otherwise the changes still wait.
    fn finish_landing(&mut self) {
        let Some(mut prepared) = self.in_flight.take() else {
            return;
        };
        if let Some(landed) = self.editor.finish_remote_landing(&mut prepared) {
            assert_matches_a_full_rebuild(&self.editor, &landed);
        }
        assert!(
            self.editor.finish_remote_landing(&mut prepared).is_none(),
            "a landing lands once"
        );
    }
}

fn symbols(core: &EditorCore) -> Vec<SymbolId> {
    core.document()
        .sheets
        .values()
        .flat_map(|sheet| sheet.symbols.keys().copied())
        .collect()
}

fn sheet_of(core: &EditorCore, symbol: SymbolId) -> Option<SheetId> {
    core.document()
        .sheets
        .iter()
        .find(|(_, sheet)| sheet.symbols.contains_key(&symbol))
        .map(|(id, _)| id.clone())
}

/// Move `symbol` through the real gesture commit, somewhere the core
/// accepts. Returns whether it moved.
fn drag(core: &mut EditorCore, symbol: SymbolId, seed: u64) -> bool {
    let Some(sheet) = sheet_of(core, symbol) else {
        return false;
    };
    let at = core.document().sheets[&sheet].symbols[&symbol].position;
    (0..16).any(|n| {
        let k = ((seed % 1_000) * 7 + n) as i64;
        let to = Point::new(at.x + 200 * (k % 9 - 4), at.y + 160 * (k % 5 - 2));
        to != at
            && core
                .commit_symbol_gesture(
                    &sheet,
                    vec![Command::MoveSymbol {
                        sheet: sheet.clone(),
                        symbol,
                        to,
                    }],
                    &[symbol],
                )
                .is_ok()
    })
}

/// Replace the document with `edit` applied, as one undoable step.
fn replace(core: &mut EditorCore, edit: impl FnOnce(&mut CoreDocument)) -> bool {
    let mut next = core.document().clone();
    edit(&mut next);
    core.execute(Command::ReplaceDocument {
        document: Box::new(next),
    })
    .is_ok()
}

fn set_value(core: &mut EditorCore, symbol: SymbolId, value: &str) -> bool {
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
            .value = Some(value.into());
    })
}

/// Delete `symbol` with every wire path anchored to it, in one step.
fn delete_symbol(core: &mut EditorCore, symbol: SymbolId) -> bool {
    let Some(sheet) = sheet_of(core, symbol) else {
        return false;
    };
    let mut batch: Vec<Command> = crate::core::affected_wire_paths(core.document(), symbol)
        .into_iter()
        .map(|path| Command::RemoveWirePath {
            sheet: sheet.clone(),
            path,
        })
        .collect();
    batch.push(Command::RemoveSymbol { sheet, symbol });
    core.execute(Command::Batch(batch)).is_ok()
}

fn add_sheet(editor: &mut SchematicEditor) -> bool {
    let id = SheetId::new(editor.unique_sheet_id());
    replace(&mut editor.core, |doc| {
        doc.sheets.insert(
            id.clone(),
            Sheet::empty(id.clone(), "Added", format!("/{id}")),
        );
        doc.sheet_order.push(id);
    })
}

/// Run until every queue is empty and every client has caught up.
fn settle(clients: &mut [Client], server: &mut Server) {
    for client in clients.iter_mut() {
        client.finish_landing();
        if client.editor.has_primary_symbol_drag() {
            client.editor.finish_primary_symbol_drag();
        }
        client.save();
    }
    for _ in 0..64 {
        for client in clients.iter_mut() {
            while client.sent < client.queue.len() {
                client.send(server);
            }
        }
        for client in clients.iter_mut() {
            client.catch_up(server);
            client.save();
        }
        if clients.iter().all(|c| {
            c.queue.is_empty()
                && c.seq == server.log.len() as i64
                && !c.editor.core.remote_waiting()
        }) {
            return;
        }
    }
    panic!("the clients never settled");
}

fn assert_converged(clients: &[Client], server: &Server) {
    for client in clients {
        let local = synced_projection(client.editor.core.document());
        assert!(
            local == server.doc,
            "client {} diverged from the server by {:?}",
            client.id,
            crate::ops::diff(&server.doc, &local, &Revs::new())
        );
        assert_eq!(
            client.editor.core.replica().unwrap().confirmed(),
            &server.doc
        );
        assert!(client.editor.core.document().validate().is_empty());
    }
}

#[derive(Clone, Debug)]
enum Step {
    Move(usize, u64),
    Value(usize, u64),
    Delete(usize, u64),
    /// Place a copy of a part, under the next free reference.
    Place(usize, u64),
    AddSheet(usize),
    Undo(usize),
    Redo(usize),
    Save(usize),
    /// A save that marks the design instead of queueing.
    SaveMarked(usize),
    Send(usize),
    CatchUp(usize),
    /// Start a pointer drag, or finish the one in progress.
    Grab(usize, u64),
    /// Prepare a landing, as the app's worker does, and hold it.
    Prepare(usize),
    /// Finish the landing held, whatever happened since.
    Finish(usize),
    /// The server prunes its log (writers forgotten).
    Prune,
}

fn step() -> impl Strategy<Value = Step> {
    let c = 0..2usize;
    prop_oneof![
        3 => (c.clone(), any::<u64>()).prop_map(|(c, s)| Step::Move(c, s)),
        2 => (c.clone(), any::<u64>()).prop_map(|(c, s)| Step::Value(c, s)),
        1 => (c.clone(), any::<u64>()).prop_map(|(c, s)| Step::Delete(c, s)),
        1 => c.clone().prop_map(Step::AddSheet),
        2 => c.clone().prop_map(Step::Undo),
        1 => c.clone().prop_map(Step::Redo),
        3 => c.clone().prop_map(Step::Save),
        1 => c.clone().prop_map(Step::SaveMarked),
        3 => c.clone().prop_map(Step::Send),
        3 => c.clone().prop_map(Step::CatchUp),
        2 => (c.clone(), any::<u64>()).prop_map(|(c, s)| Step::Grab(c, s)),
        2 => c.clone().prop_map(Step::Prepare),
        2 => c.prop_map(Step::Finish),
    ]
}

/// Run `steps`, settle, check that everyone converged; the server's log is
/// returned for a test to look at.
fn run(steps: &[Step]) -> Server {
    let document = fixture();
    let start = EditorCore::from_v2(&document).unwrap();
    let mut server = Server::new(start.document());
    let mut clients = vec![
        Client::new(0, &document, &server),
        Client::new(1, &document, &server),
    ];
    play(&mut server, &mut clients, steps);
    settle(&mut clients, &mut server);
    assert_converged(&clients, &server);
    server
}

/// Play `steps` on `clients` and `server`, without settling.
fn play(server: &mut Server, clients: &mut [Client], steps: &[Step]) {
    let mut written = 0u64;
    for step in steps {
        match step.clone() {
            Step::Save(c) => clients[c].save(),
            Step::SaveMarked(c) => clients[c].save_marked(),
            Step::Send(c) => clients[c].send(server),
            Step::CatchUp(c) => clients[c].catch_up(server),
            Step::Prepare(c) => clients[c].prepare_landing(),
            Step::Finish(c) => clients[c].finish_landing(),
            Step::Prune => server.prune(),
            Step::Grab(c, seed) => {
                let editor = &mut clients[c].editor;
                if editor.has_primary_symbol_drag() {
                    editor.move_primary_symbol_drag_by(egui::vec2(0.0, 40.0 * (seed % 5) as f32));
                    editor.finish_primary_symbol_drag();
                } else if let Some(sym) = editor
                    .symbols
                    .get(seed as usize % editor.symbols.len().max(1))
                {
                    let id = sym.uid;
                    editor.begin_primary_symbol_drag(id, &HashSet::from([id]));
                }
            }
            step => {
                let client = &mut clients[step_client(&step)];
                if client.editor.interaction_in_progress()
                    || client.editor.has_primary_symbol_drag()
                {
                    continue;
                }
                written += 1;
                if !matches!(step, Step::Value(..) | Step::Move(..)) {
                    client.touched();
                }
                let core = &mut client.editor.core;
                let all = symbols(core);
                let pick = |seed: u64| all.get(seed as usize % all.len().max(1)).copied();
                match step {
                    Step::Move(_, seed) => {
                        if let Some(symbol) = pick(seed) {
                            drag(core, symbol, seed);
                        }
                    }
                    Step::Value(c, seed) => {
                        if let Some(symbol) = pick(seed) {
                            let value = format!("{c}:{written}");
                            if set_value(core, symbol, &value) {
                                client.owed.retain(|(id, _)| *id != symbol);
                                client.since_save.retain(|(id, _)| *id != symbol);
                                client.since_save.push((symbol, value));
                            }
                        }
                    }
                    Step::Delete(_, seed) => {
                        if let Some(symbol) = pick(seed) {
                            delete_symbol(core, symbol);
                        }
                    }
                    Step::Place(c, seed) => {
                        if let Some(like) = pick(seed) {
                            let reference = reference_of(core, like);
                            if let Some((prefix, _)) = crate::ops::refdes::split(&reference) {
                                let used: Vec<String> = all
                                    .iter()
                                    .map(|symbol| reference_of(core, *symbol))
                                    .collect();
                                let next = crate::ops::refdes::next_free(
                                    prefix,
                                    used.iter().map(String::as_str),
                                );
                                if let Some(at) = position(core, like) {
                                    let at = Point::new(
                                        at.x + 2_000 * (1 + (seed % 5) as i64),
                                        at.y + 3_000,
                                    );
                                    place_like(
                                        core,
                                        like,
                                        &next,
                                        0x9000_0000 + ((c as u128) << 20) + written as u128,
                                        at,
                                    );
                                }
                            }
                        }
                    }
                    Step::AddSheet(_) => {
                        add_sheet(&mut client.editor);
                    }
                    Step::Undo(_) => {
                        client.editor.undo();
                    }
                    Step::Redo(_) => {
                        client.editor.redo();
                    }
                    _ => unreachable!(),
                }
                client.editor.restore_projection_from_core();
            }
        }
    }
}

fn step_client(step: &Step) -> usize {
    match step {
        Step::Move(c, _)
        | Step::Value(c, _)
        | Step::Delete(c, _)
        | Step::Place(c, _)
        | Step::AddSheet(c)
        | Step::Undo(c)
        | Step::Redo(c)
        | Step::Save(c)
        | Step::SaveMarked(c)
        | Step::Send(c)
        | Step::CatchUp(c)
        | Step::Grab(c, _)
        | Step::Prepare(c)
        | Step::Finish(c) => *c,
        Step::Prune => unreachable!("play handles Prune"),
    }
}

/// Proptest cases: `default`, or `PROPTEST_CASES` when set.
fn cases(default: u32) -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn pair() -> (Server, Vec<Client>) {
    let document = fixture();
    let start = EditorCore::from_v2(&document).unwrap();
    let server = Server::new(start.document());
    let clients = vec![
        Client::new(0, &document, &server),
        Client::new(1, &document, &server),
    ];
    (server, clients)
}

fn by_reference(core: &EditorCore, reference: &str) -> SymbolId {
    core.document()
        .sheets
        .values()
        .flat_map(|sheet| sheet.symbols.values())
        .find(|symbol| symbol.reference == reference)
        .map(|symbol| symbol.id)
        .unwrap()
}

/// A symbol that shares no wire with `with`, so moving both never touches
/// the same object.
fn unrelated(core: &EditorCore, with: SymbolId) -> SymbolId {
    let doc = core.document();
    let paths: HashSet<_> = crate::core::affected_wire_paths(doc, with)
        .into_iter()
        .collect();
    symbols(core)
        .into_iter()
        .find(|other| {
            *other != with
                && crate::core::affected_wire_paths(doc, *other)
                    .iter()
                    .all(|path| !paths.contains(path))
        })
        .expect("the fixture has two unconnected parts")
}

fn position(core: &EditorCore, symbol: SymbolId) -> Option<Point> {
    core.document()
        .sheets
        .values()
        .find_map(|sheet| sheet.symbols.get(&symbol))
        .map(|symbol| symbol.position)
}

/// The reference of `symbol` on whichever sheet holds it ("" when none does).
fn reference_of(core: &EditorCore, symbol: SymbolId) -> String {
    core.document()
        .sheets
        .values()
        .find_map(|sheet| sheet.symbols.get(&symbol))
        .map(|symbol| symbol.reference.clone())
        .unwrap_or_default()
}

/// Client `from` edits, saves and sends; everyone catches up.
fn publish(clients: &mut [Client], server: &mut Server, from: usize) {
    clients[from].save();
    while clients[from].sent < clients[from].queue.len() {
        clients[from].send(server);
    }
    for client in clients.iter_mut() {
        client.catch_up(server);
    }
}

/// The account client 1 acts as (`Client::receive` names `0xB0 + client`).
fn account_of_b() -> Uuid {
    Uuid::from_u128(0xB1)
}

/// One undo press that must find a step.
fn press(core: &mut EditorCore) -> CoreStep {
    core.undo().unwrap().expect("a step to undo")
}

/// A copy of `like` placed at `at` on its sheet under a new id, as one step.
fn place_like(
    core: &mut EditorCore,
    like: SymbolId,
    reference: &str,
    id: u128,
    at: Point,
) -> Option<SymbolId> {
    let sheet = sheet_of(core, like)?;
    let new = SymbolId::new(Uuid::from_u128(id));
    replace(core, |doc| {
        let sheet = doc.sheets.get_mut(&sheet).unwrap();
        let mut copy = sheet.symbols[&like].clone();
        copy.id = new;
        copy.reference = reference.into();
        copy.position = at;
        sheet.symbols.insert(new, copy);
    })
    .then_some(new)
}

/// A wire from a free end to the first pin of `symbol`, as one step.
fn wire_to(core: &mut EditorCore, symbol: SymbolId, seed: u128) -> bool {
    let Some(sheet) = sheet_of(core, symbol) else {
        return false;
    };
    let Some((key, at)) = core.document().sheets[&sheet]
        .symbols
        .get(&symbol)
        .and_then(|symbol| {
            let key = symbol.pin_order.first()?.clone();
            let at = symbol.absolute_pin_position(&key)?;
            Some((key, at))
        })
    else {
        return false;
    };
    replace(core, |doc| {
        let edge: crate::core::WireEdgeId = crate::core::WireEdgeId::new(Uuid::from_u128(seed + 1));
        let path = crate::core::WirePath {
            id: crate::core::WirePathId::new(Uuid::from_u128(seed)),
            logical_net: None,
            edges: std::collections::BTreeMap::from([(
                edge,
                crate::core::WireEdge {
                    id: edge,
                    start: crate::core::WireEndpoint {
                        position: Point::new(at.x + 400, at.y),
                        anchor: crate::core::Anchor::Free(crate::core::NodeId::new(
                            Uuid::from_u128(seed + 2),
                        )),
                    },
                    end: crate::core::WireEndpoint {
                        position: at,
                        anchor: crate::core::Anchor::Pin(crate::core::PinAnchor {
                            symbol_id: symbol,
                            pin: key,
                            legacy: None,
                        }),
                    },
                },
            )]),
            edge_order: vec![edge],
        };
        let sheet = doc.sheets.get_mut(&sheet).unwrap();
        let node = crate::core::NodeId::new(Uuid::from_u128(seed + 2));
        sheet.nodes.insert(
            node,
            crate::core::TopologyNode {
                id: node,
                kind: crate::core::NodeKind::Free,
                position: Point::new(at.x + 400, at.y),
            },
        );
        sheet.wire_paths.insert(path.id, path);
    })
}

fn skipped_of(step: &CoreStep, symbol: SymbolId) -> Option<&Skipped<SchematicKey>> {
    step.skipped
        .iter()
        .find(|skipped| skipped.key == SchematicKey::Symbol(symbol))
}

/// A drags a part, B drags it elsewhere and sends; A's undo then races B's move. Returns what
/// A's undo sent, and where B put the part.
fn racing_undo(server: &mut Server, clients: &mut [Client]) -> (Vec<SchematicOp>, Option<Point>) {
    race_undo(server, clients, false)
}

/// [`racing_undo`]; with `prune`, the server forgets its writers before A's undo lands.
fn race_undo(
    server: &mut Server,
    clients: &mut [Client],
    prune: bool,
) -> (Vec<SchematicOp>, Option<Point>) {
    let r1 = by_reference(&clients[0].editor.core, "R1");
    assert!(drag(&mut clients[0].editor.core, r1, 1));
    publish(clients, server, 0);
    assert!(drag(&mut clients[1].editor.core, r1, 2));
    let by_b = position(&clients[1].editor.core, r1);
    clients[1].save();
    clients[1].send(server);
    press(&mut clients[0].editor.core);
    clients[0].save();
    assert_eq!(clients[0].queue.back().unwrap().intent, Intent::Undo);
    let sent = clients[0].queue.back().unwrap().ops.clone();
    if prune {
        server.prune();
    }
    clients[0].send(server);
    settle(clients, server);
    assert_converged(clients, server);
    (sent, by_b)
}

fn value_of(core: &EditorCore, symbol: SymbolId) -> Option<String> {
    core.document()
        .sheets
        .values()
        .find_map(|sheet| sheet.symbols.get(&symbol))
        .and_then(|symbol| symbol.value.clone())
}

/// Client `from` saves and sends; everyone takes the server's answers, as
/// the connection does, without landing them.
fn publish_without_landing(clients: &mut [Client], server: &mut Server, from: usize) {
    clients[from].save();
    while clients[from].sent < clients[from].queue.len() {
        clients[from].send(server);
    }
    for client in clients.iter_mut() {
        client.receive(server);
    }
}

/// An editor whose document holds everything up to seq 0.
fn landed_editor() -> SchematicEditor {
    let mut editor = open(&fixture());
    let confirmed = editor.core.document().clone();
    editor.core.start_replica(&confirmed, 0);
    editor.rebase(Vec::new(), 0);
    land(&mut editor);
    editor
}

/// T3.5 E6a: the repair events and the put back.
fn only_removed_while(editor: &mut SchematicEditor) -> crate::engine::editor::repairs::RepairEvent {
    let mut events = editor.take_repair_events();
    assert_eq!(events.len(), 1, "one event: {events:?}");
    let event = events.remove(0);
    assert!(matches!(
        event,
        crate::engine::editor::repairs::RepairEvent::RemovedWhile { .. }
    ));
    event
}

/// The nodes `path`'s ends are anchored to (its free ends included).
fn nodes_of(core: &EditorCore, path: crate::core::WirePathId) -> Vec<SchematicKey> {
    use crate::core::Anchor;
    let wire = core
        .document()
        .sheets
        .values()
        .find_map(|sheet| sheet.wire_paths.get(&path))
        .expect("the wire");
    let nodes: Vec<SchematicKey> = wire
        .edges
        .values()
        .flat_map(|edge| [&edge.start.anchor, &edge.end.anchor])
        .filter_map(|anchor| match anchor {
            Anchor::Free(node) | Anchor::Junction(node) => Some(SchematicKey::Node(*node)),
            _ => None,
        })
        .collect();
    assert!(!nodes.is_empty(), "the freed end is on a node");
    nodes
}

/// A note of `unsure` and `dropped` keys, as the account would hand it over.
fn unsure_note(
    doc: crate::ops::DocKind,
    unsure: Vec<SchematicKey>,
    dropped: Vec<SchematicKey>,
) -> crate::services::live_docs::LiveNote {
    use crate::ops::repair::Dropped;
    crate::services::live_docs::LiveNote {
        seq: 0,
        doc,
        client_seq: 1,
        notes: Notes {
            unsure,
            dropped: dropped
                .into_iter()
                .map(|key| Dropped {
                    key,
                    ops: vec![0],
                    by: None,
                    restore: None,
                    moved: false,
                })
                .collect(),
            ..Notes::default()
        },
        made_at: std::time::SystemTime::now(),
        refused_name: None,
    }
}

/// The fixture with one pin's wires removed (its naming stub is drawn on
/// demand), and that pin.
fn bare_pin_document() -> (SchematicDocument, egui::Pos2) {
    use crate::layout::canvas::{
        display_pins_for_symbol, point_exactly_on_segment, symbol_pin_world,
    };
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
    (base.core.export_v2().unwrap(), pin)
}

fn two_on_one_bare_pin() -> (Server, Vec<Client>) {
    use crate::layout::canvas::PowerSymbol;
    let (document, pin) = bare_pin_document();
    let start = EditorCore::from_v2(&document).unwrap();
    let mut server = Server::new(start.document());
    let mut clients = vec![
        Client::new(0, &document, &server),
        Client::new(1, &document, &server),
    ];
    for (client, other_edit) in [(0, false), (1, true)] {
        let editor = &mut clients[client].editor;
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
    }
    // settle saves both, then sends both before either catches up.
    settle(&mut clients, &mut server);
    (server, clients)
}
