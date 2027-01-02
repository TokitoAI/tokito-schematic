//! The account's committed changes, landing in place (cloud sync T2.5,
//! tokito#1421). The rules are in [`crate::engine::editor::live_replica`]; this is
//! where they meet the core: the confirmed copy is kept beside the document,
//! remote changes land without reloading it, and the undo journal records
//! them as someone else's.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

use crate::core::{
    BusEntryId, BusPathId, ConnectivitySnapshot, CoreDocument, HierarchicalPortId, LabelId,
    NoConnectId, NodeId, PowerPortId, SheetSymbolId, SymbolId, TextId, WirePathId,
};
use crate::ops::schematic::{SchematicKey, SchematicOp, SchematicReg};
use crate::ops::{apply, diff, Op, Revs, VersionCheck};

use super::install::{install, install_freeing_anchors, nodes_only_on, RepairCause};
use super::{captured, EditorCore};
use crate::engine::editor::live_replica::{
    sheets_holding, Landed, LandingBasis, LiveReplica, Names, Who,
};
use crate::engine::editor::undo_outcome::note_landing;

impl EditorCore {
    /// Start keeping a confirmed copy for the account's changes to land on:
    /// `confirmed` is the server's document at `seq`. Turns queueing on; edits
    /// captured and not yet drained count as this editor's unanswered writes.
    pub fn start_replica(&mut self, confirmed: &CoreDocument, seq: i64) {
        self.set_queueing(true);
        let mut replica = LiveReplica::new(confirmed, seq);
        for ops in captured(&mut self.capture, &self.document).undrained() {
            replica.note_local(ops);
        }
        self.replica = Some(Box::new(replica));
    }

    /// The document was opened from a saved document that lacks what `lacks`
    /// writes (`LiveReplica::lacking`): those count as unlanded until they
    /// land, so a requeue before then never sends the saved document's older
    /// values. For a replica started unmarked ([`Self::start_replica`]); a
    /// marked start takes them itself.
    pub fn note_lacking(&mut self, lacks: Option<&[Vec<SchematicOp>]>) {
        if let Some(replica) = self.replica.as_deref_mut() {
            replica.lacking(lacks);
        }
    }

    /// Start the confirmed copy for a marked design: its first time live on
    /// this computer (cloud sync T2.2), or one reopened before the requeue of
    /// a mark. The connection first queues what the document holds beyond
    /// `confirmed` as one difference. That difference is this editor's own
    /// writes, unqueued until then, and what it creates is counted as created
    /// here, so it goes up as creates; except what `lacks` writes: the
    /// changes confirmed after the saved document was saved
    /// (`LiveReplica::lacking`, tokito#1462), which land instead. One
    /// difference of the whole document, once per start.
    pub fn start_replica_marked(
        &mut self,
        confirmed: &CoreDocument,
        seq: i64,
        lacks: Option<&[Vec<SchematicOp>]>,
    ) {
        self.start_replica(confirmed, seq);
        if let Some(replica) = self.replica.as_deref_mut() {
            replica.lacking(lacks);
            let changes = diff(replica.confirmed(), &self.document, &Revs::new());
            // A wire the requeue leaves out takes with it the new free nodes
            // only it ends on: a landing's repair of a wire this editor's own
            // answered write holds as sent (conv-F2), never this editor's
            // create. They land instead. Only an op that carries the wire's
            // ends counts: a register write such as its net leaves the ends
            // going up.
            let left_out: BTreeSet<SchematicKey> = changes
                .iter()
                .filter(|op| {
                    !matches!(op, Op::Set { reg, .. } if !matches!(reg, SchematicReg::WireGeometry(_)))
                })
                .filter(|op| replica.unlanded_in_the_way(op))
                .map(|op| op.key().clone())
                .collect();
            let only_on_left_out = nodes_only_on(&self.document, &left_out);
            let repair: Vec<SchematicKey> = changes
                .iter()
                .filter(|op| matches!(op, Op::Put { base_rev: None, .. }))
                .filter(|op| only_on_left_out.contains(op.key()))
                .map(|op| op.key().clone())
                .collect();
            replica.unlanded_objects(repair);
            let own: Vec<SchematicOp> = changes
                .into_iter()
                .filter(|op| !replica.unlanded_in_the_way(op))
                .collect();
            if !own.is_empty() {
                replica.note_local(&own);
            }
            replica.marked();
        }
    }

    /// This core is a copy that replaced `previous` (a routed chat apply):
    /// take over its confirmed copy and versions, which kept following the
    /// account while the copy was out.
    pub fn adopt_replica(&mut self, previous: &mut EditorCore) {
        let Some(mut replica) = previous.replica.take() else {
            return;
        };
        if let Some(copy) = self.replica.take() {
            replica.absorb(*copy);
        } else {
            replica.stale = true;
            // This core's document never saw what landed in `previous`.
            replica.landed_seq = None;
        }
        self.set_queueing(true);
        if let Some(theirs) = previous.capture.as_deref() {
            captured(&mut self.capture, &self.document).adopt_versions(theirs);
        }
        self.replica = Some(replica);
    }

    pub fn replica(&self) -> Option<&LiveReplica> {
        self.replica.as_deref()
    }

    /// The seq up to which the document holds every confirmed change, for a
    /// save to record ([`LiveReplica::landed_seq`]).
    pub fn landed_seq(&self) -> Option<i64> {
        self.replica.as_deref().and_then(LiveReplica::landed_seq)
    }

    /// The clock of this editor's newest local write. A save that drains the
    /// capture at this clock tells [`Self::note_queued`] once it committed.
    pub fn local_clock(&self) -> u64 {
        self.replica.as_deref().map_or(0, |replica| replica.clock)
    }

    /// The outbox now holds every local write up to `clock`.
    pub fn note_queued(&mut self, clock: u64) {
        if let Some(replica) = self.replica.as_deref_mut() {
            replica.queued(clock);
        }
    }

    /// A save marked the design instead of queueing its edits: they reach
    /// the outbox only at the next connection's requeue, so until then they
    /// stay unanswered whatever later saves queue.
    pub fn note_marked(&mut self) {
        if let Some(replica) = self.replica.as_deref_mut() {
            replica.marked();
        }
    }

    /// A transaction the account committed at `seq`. It changes the
    /// confirmed copy now; another client's (`!mine`) lands in the document
    /// at the next landing ([`Self::begin_landing`]). `mine`: this client's
    /// own, stored as it was sent, so in the document already. One of its
    /// own the server stored differently (a renumbered part, an op dropped
    /// or filtered out, a repair added) comes as `!mine` with no `actor`:
    /// what the server changed lands like a change from someone else, and
    /// the caller rebases, so this editor's answered writes no longer hold
    /// it. `sent`: what this editor sent of such a transaction, when known:
    /// only the ops that differ from it (one the server added, changed or
    /// dropped) land, and no teammate's name is taken off them; unknown
    /// (`None`, a restart), the whole transaction lands. `false` when the
    /// confirmed copy skipped it. `notes`: what the account said about one of
    /// this client's own transactions it stored differently (its entry's
    /// notes), when it says. A renumbered create stays this editor's own
    /// (`Who::Mine`), and a dropped or kept op's object takes the teammate
    /// the notes name.
    pub fn apply_confirmed(
        &mut self,
        tx: crate::services::live_docs::Confirm<CoreDocument>,
    ) -> Result<bool, String> {
        use crate::engine::editor::live_replica::Confirmed;
        let crate::services::live_docs::Confirm {
            seq,
            mine,
            actor,
            sent,
            notes,
            ops,
        } = tx;
        let notes = notes.as_ref();
        let replica = self
            .replica
            .as_deref_mut()
            .ok_or("no confirmed copy is kept")?;
        // A differing own transaction with a known send: only what differs
        // from it lands (an op the server added or changed, and one it
        // dropped), and teammates' names stay.
        let differing_own = !mine && actor.is_none() && sent.is_some();
        // One of this client's own the server rewrote: its notes name what
        // they can (a restart's own transaction, sent unknown, included).
        let own_rewritten = !mine && actor.is_none() && (sent.is_some() || notes.is_some());
        let named = notes
            .filter(|_| own_rewritten)
            .map(own_names)
            .unwrap_or_default();
        let remote = (!mine).then(|| remote_part(&ops, sent.as_deref(), differing_own));
        // This client's own write replaces an older remote name for the
        // same object: nobody else changed what it holds now.
        let own_keys: Vec<SchematicKey> = if mine && !replica.unlanded_by.is_empty() {
            ops.iter().map(|op| op.key().clone()).collect()
        } else {
            Vec::new()
        };
        // Creates of objects someone else confirmed first ([`own_recreates`]).
        let creates = if mine {
            own_recreates(replica, &ops)
        } else {
            Vec::new()
        };
        // One of this client's own, stored as sent, that writes a wire a
        // landing repaired meanwhile: the document holds the repair, not
        // what was sent (what the wire was freed from came back before it
        // arrived, so the account kept it as sent). The repair was held for
        // this write; only a rebase lets go of it.
        // Until a landing brings the confirmed copy in, the repair counts as
        // unlanded, so a requeue never sends it back as this editor's write
        // (conv-F2).
        let answered = if mine {
            answered_repairs(replica, &ops)
        } else {
            BTreeSet::new()
        };
        let unlike_sent = !answered.is_empty();
        // One of this client's own, stored as sent, that writes the sheet
        // order: while it was unanswered a landing left the order to it, so a
        // sheet that landed meanwhile went last here, while the account put it
        // before the sheets this editor added after the order. A rebase lets
        // the next landing take the account's order.
        let answers_order = mine && writes_sheet_order(&ops);
        let before = replica.seq;
        let confirmed = replica.confirm(seq, ops)?;
        // This client's own transaction, stored as sent, is in the document
        // already, and a skipped one changed nothing: a document that held
        // everything up to `before` still does (tokito#1462). An own order
        // write answered as sent does not count: the landing it held off has
        // yet to run.
        if ((mine && !unlike_sent && !answers_order) || matches!(confirmed, Confirmed::Skipped))
            && !matches!(confirmed, Confirmed::Before)
            && replica.landed_seq == Some(before)
        {
            replica.landed_seq = Some(seq);
        }
        let applied = match confirmed {
            Confirmed::Before => return Ok(true),
            Confirmed::Skipped => return Ok(false),
            Confirmed::Applied(applied) => applied,
        };
        if answers_order {
            // Until the next landing the document may still show a sheet
            // that landed meanwhile in the order our write left it: the
            // document's order is not the account's, so it is unlanded, and
            // the document does not hold everything up to `seq` (above).
            replica.unlanded_objects([SchematicKey::Document]);
            replica.rebase_due = true;
        }
        if unlike_sent {
            replica.rebase_due = true;
            let repair: Vec<SchematicKey> = replica
                .repaired
                .iter()
                .filter(|(_, wire)| answered.contains(*wire))
                .map(|(key, _)| key.clone())
                .collect();
            replica.unlanded_objects(repair);
        }
        // A create of ours that met an object someone else had created first
        // (a derived id) replaced theirs: it is theirs too, so undoing our step
        // must not remove it.
        let replaced: Vec<SchematicOp> = creates
            .into_iter()
            .filter(|op| applied.overlaps.contains(op.key()))
            .collect();
        if !replaced.is_empty() && self.journal.note_remote(&replaced, &|_| None) {
            self.removed.clear();
        }
        captured(&mut self.capture, &self.document)
            .record_versions(&applied.touched, u64::try_from(seq).unwrap_or(0));
        for key in &own_keys {
            // A renumber of this editor's own create stays its own.
            if replica
                .unlanded_by
                .get(key)
                .is_some_and(|(who, _)| *who != Who::Mine)
            {
                replica.unlanded_by.remove(key);
            }
        }
        if let Some(ops) = remote {
            let names = if own_rewritten {
                Names::Own {
                    named: &named,
                    keep_others: differing_own,
                }
            } else {
                Names::Author(actor)
            };
            replica.remote_confirmed(&ops, seq, names);
            replica.rebase_due = true;
        }
        Ok(true)
    }

    /// Start the confirmed copy again from the server's snapshot at `seq`.
    pub fn reset_confirmed(&mut self, seq: i64, snapshot: CoreDocument) {
        if let Some(replica) = self.replica.as_deref_mut() {
            replica.reset(seq, snapshot);
        }
    }

    /// `pending` are this client's unanswered transactions in the outbox,
    /// read after `queued_mark` ([`LiveReplica::queued_mark`]): the document
    /// is rebuilt as the confirmed copy with them, and with the local writes
    /// after `queued_mark`, on top.
    pub fn rebase(&mut self, pending: &[Vec<SchematicOp>], queued_mark: u64) {
        if let Some(replica) = self.replica.as_deref_mut() {
            replica.rebase(pending, queued_mark);
        }
    }

    /// What the committed document holds beyond the confirmed copy with
    /// `pending` on top, for the requeue of a marked design; from then on
    /// every local write so far counts as queued, and the edits captured
    /// since the last save are dropped: the requeue carries them, so a save
    /// must not queue them again (the owner holds this call while a save is
    /// in flight, and drops the edits a failed save carries). Changes from
    /// others that are confirmed but have not landed yet are left out: they
    /// are not this editor's to send. A pending transaction the confirmed
    /// copy refuses is left out of the base, so the outbox queues the result
    /// after `pending`, never merged into them (`doc_outbox::requeue`). One
    /// clone of the confirmed copy and a whole-document diff on the caller's
    /// thread, once per requeue of a marked design.
    pub fn unqueued(&mut self, pending: &[Vec<SchematicOp>]) -> Vec<SchematicOp> {
        self.note_unrecorded();
        let capture = captured(&mut self.capture, &self.document);
        let Some(replica) = self.replica.as_deref() else {
            return Vec::new();
        };
        let mut base = replica.confirmed().clone();
        let revs = Revs::new();
        for ops in pending {
            // One the confirmed copy no longer takes is refused by the
            // server too.
            let _ = apply(
                &mut base,
                ops.clone(),
                VersionCheck::LastWriterWins(&revs),
                0,
            );
        }
        let committed = super::committed(&self.pre_stage_document, &self.document);
        // Left out only because nothing unlanded is known op by op (what the
        // saved document lacks is not known, a snapshot, the cap; tokito#1462):
        // own edits among them are dropped, so say so.
        let mut unknown = 0usize;
        let ops: Vec<SchematicOp> = diff(&base, committed, capture.revs())
            .into_iter()
            .filter(|op| {
                let out = replica.unlanded_in_the_way(op);
                unknown += usize::from(out && replica.unlanded_all);
                !out
            })
            .map(|op| match op {
                // Here only because its delete waits for this requeue: send
                // the edit as a write of the object, which the account
                // refuses (a delete beats an edit) and keeps in history,
                // never as a create that would bring it back.
                Op::Put {
                    key,
                    value,
                    base_rev: None,
                } if !replica.created(&key) => Op::Put {
                    base_rev: Some(capture.revs().get(&key)),
                    key,
                    value,
                },
                op => op,
            })
            .collect();
        if unknown > 0 {
            tracing::warn!(
                left_out = unknown,
                "live docs: the requeue left out writes it cannot tell from unlanded changes; their confirmed values land instead"
            );
        }
        if let Some(replica) = self.replica.as_deref_mut() {
            replica.requeued(&ops);
        }
        self.discard_captured();
        ops
    }

    /// When the capture queue is full and some local writes are known only
    /// as a difference, note them as the replica's unrecorded ones.
    fn note_unrecorded(&mut self) {
        let capture = captured(&mut self.capture, &self.document);
        if let Some(replica) = self.replica.as_deref_mut() {
            if capture.behind() {
                replica.note_local(&capture.unrecorded(&self.document));
            }
        }
    }

    /// Whether the account's changes wait to land.
    pub fn remote_waiting(&self) -> bool {
        self.replica.as_deref().is_some_and(LiveReplica::waiting)
    }

    /// Whether the account deleted any of the objects `ids` names (wire
    /// segments by their edge) that the document still holds: a gesture on
    /// them must end before the change lands.
    pub fn remotely_deleted(&self, ids: &HashSet<uuid::Uuid>) -> bool {
        ids.iter()
            .any(|id| self.remotely_deleted_key(*id).is_some())
    }

    /// The object `id` names (a wire segment by its edge) when the account
    /// deleted it and the document still holds it.
    pub fn remotely_deleted_key(&self, id: uuid::Uuid) -> Option<SchematicKey> {
        let replica = self.replica.as_deref()?;
        let confirmed = replica.confirmed();
        key_of_canvas_id(&self.document, id, |key| {
            use crate::ops::Document;
            !confirmed.contains(key) && !replica.created(key)
        })
    }

    /// The account that wrote `key` in a change still waiting to land, when
    /// the server named one.
    pub fn waiting_actor(&self, key: &SchematicKey) -> Option<uuid::Uuid> {
        let replica = self.replica.as_deref()?;
        replica
            .unlanded_by
            .get(key)
            .and_then(|&(who, _)| match who {
                Who::By(user) => Some(user),
                Who::Mine => None,
            })
    }

    /// Whether `ops`, put on the document as it will be once input ends (a
    /// pending stage discarded), would be accepted.
    pub fn can_reapply(&self, ops: &[SchematicOp]) -> bool {
        let mut next = CoreDocument::clone(self.committed_document());
        install(&mut next, ops).is_ok()
    }

    /// Apply `ops` to the document as one undoable edit by this person (a
    /// put back). Nothing changes when the core refuses them. Only
    /// `SchematicEditor::put_back` calls it, once it has ended input: no
    /// stage or symbol move is pending.
    pub(crate) fn reapply(
        &mut self,
        ops: &[SchematicOp],
    ) -> Result<(), crate::engine::editor::repairs::PutBackGone> {
        use crate::engine::editor::repairs::PutBackGone;
        let mut next = CoreDocument::clone(&self.document);
        install(&mut next, ops).map_err(|()| PutBackGone)?;
        crate::core::execute(
            super::writable(&mut self.document),
            crate::core::Command::ReplaceDocument {
                document: Box::new(next),
            },
        )
        .map_err(|_| PutBackGone)?;
        self.finish_committed_edit();
        Ok(())
    }

    /// A landing with no server (tests): `ops` are applied to the document
    /// as a teammate's write, `by` named for every object they change, and
    /// noted in the journal and followed by the capture as `finish_landing`
    /// does. Panics when the core refuses the ops.
    #[cfg(any(test, feature = "test-support"))]
    pub fn land_remote_for_test(&mut self, ops: Vec<SchematicOp>, by: uuid::Uuid) -> Landed {
        let sheets_before = sheets_holding(&self.document, &ops);
        let mut document = CoreDocument::clone(&self.document);
        install(&mut document, &ops).expect("the core accepts the test landing");
        let mut landed = Landed::of(&ops, sheets_before, &document);
        for key in &landed.changed {
            landed.by.insert(key.clone(), by);
        }
        captured(&mut self.capture, &self.document).follow(&ops, &document);
        note_landing(&mut self.removed, &self.document, &ops);
        if self
            .journal
            .note_remote(&ops, &|key| landed.by.get(key).copied())
        {
            self.removed.clear();
        }
        self.document = Arc::new(document);
        self.rebuild_derived();
        landed
    }

    /// Start landing the account's waiting changes. Only what the landing
    /// reads is taken here, on the frame: the document and the confirmed
    /// copy are shared, and this editor's unanswered marks copied.
    /// [`LandingJob::prepare`] does the work, off the frame;
    /// [`Self::finish_landing`] installs it.
    /// The caller makes sure no gesture owns the projection; a pending stage
    /// or a symbol move refuses.
    pub fn begin_landing(&mut self) -> Option<LandingJob> {
        if self.pre_stage_document.is_some() || self.primary_symbol_move_owner.is_some() {
            return None;
        }
        if !self.replica.as_deref()?.waiting() {
            return None;
        }
        self.note_unrecorded();
        Some(LandingJob {
            base: Arc::clone(&self.document),
            basis: self.replica.as_deref()?.basis(),
        })
    }

    /// Install a landing [`LandingJob::prepare`] made, if nothing it read
    /// has changed since [`Self::begin_landing`]: the document is the one it
    /// started from and no local write, save or rebase came in. A change
    /// confirmed meanwhile does not stop it; that change lands next. A
    /// landing that is out of date is left alone and the changes stay
    /// waiting.
    ///
    /// Costs swaps and bookkeeping only: the merge, its validation and the
    /// connectivity were done off the frame, and what they replace is
    /// swapped into `prepared`, to be dropped off the frame too. Returns
    /// what changed, `None` when nothing did.
    pub fn finish_landing(&mut self, prepared: &mut PreparedLanding) -> Option<Landed> {
        if self.pre_stage_document.is_some()
            || self.primary_symbol_move_owner.is_some()
            || Arc::as_ptr(&self.document) != prepared.base.as_ptr()
        {
            return None;
        }
        let replica = self.replica.as_deref_mut()?;
        let capture = captured(&mut self.capture, &self.document);
        if replica.generation != prepared.generation {
            return None;
        }
        let newer = replica.seq != prepared.seq;
        // Spent either way: the next landing starts from what this one left.
        match std::mem::replace(&mut prepared.outcome, Outcome::Spent(None)) {
            Outcome::Park => {
                // A change confirmed since may settle the merge: retry.
                if !newer {
                    replica.park();
                }
                None
            }
            Outcome::Nothing { waits } => {
                replica.landed(waits, newer);
                None
            }
            Outcome::Land {
                ops,
                waits,
                mut core,
                mut landed,
                repair_causes,
            } => {
                capture.follow(&ops, &core.document);
                // What the landing brings is named by who made it; this
                // editor's own writes the server rewrote are set apart.
                let mut mine: Vec<SchematicKey> = Vec::new();
                for key in &landed.changed {
                    // A change confirmed after this landing's basis is not
                    // in it: its name waits for the landing that brings it.
                    let brought = replica
                        .unlanded_by
                        .get(key)
                        .is_some_and(|&(_, at)| at <= prepared.seq);
                    if brought {
                        match replica.unlanded_by.remove(key) {
                            Some((Who::By(user), _)) => {
                                landed.by.insert(key.clone(), user);
                            }
                            Some((Who::Mine, _)) => mine.push(key.clone()),
                            None => {}
                        }
                    }
                }
                // A repair carries the name of whoever deleted what it freed.
                for RepairCause {
                    repaired,
                    held_by,
                    deleted,
                } in repair_causes
                {
                    if let Some(&user) = deleted.as_ref().and_then(|cause| landed.by.get(cause)) {
                        landed.by.entry(repaired.clone()).or_insert(user);
                    }
                    replica.repaired.insert(repaired, held_by);
                }
                // One author's changes and no unknown one: what the landing
                // changed with no name of its own (an object rewritten with
                // theirs, the sheet order) is theirs too. Never a guess
                // between two, or past an unknown.
                let authors: Vec<Option<uuid::Uuid>> = replica
                    .unlanded_authors
                    .range(..=prepared.seq)
                    .map(|(_, by)| *by)
                    .collect();
                if !waits {
                    replica
                        .unlanded_authors
                        .retain(|&seq, _| seq > prepared.seq);
                }
                if let (false, Some(&Some(only))) = (replica.unlanded_all, authors.first()) {
                    if authors.iter().all(|by| *by == Some(only)) {
                        for key in &landed.changed {
                            if !mine.contains(key) {
                                landed.by.entry(key.clone()).or_insert(only);
                            }
                        }
                    }
                }
                replica.landed(waits, newer);
                // What a teammate wrote is not mine to undo; too many such
                // records clear the journal, as an undo could otherwise
                // revert someone's work.
                //
                // This editor's own writes the server rewrote neither glow nor
                // count as a teammate's: the journal keeps them as the step
                // that made them.
                landed.changed.retain(|key| !mine.contains(key));
                note_landing(&mut self.removed, &self.document, &ops);
                let theirs: Vec<SchematicOp> = ops
                    .iter()
                    .filter(|op| !mine.contains(op.key()))
                    .cloned()
                    .collect();
                if self
                    .journal
                    .note_remote(&theirs, &|key| landed.by.get(key).copied())
                {
                    self.removed.clear();
                }
                std::mem::swap(&mut self.document, &mut core.document);
                std::mem::swap(&mut self.connectivity, &mut core.connectivity);
                self.derived_rebuilt();
                prepared.outcome = Outcome::Spent(Some(core));
                Some(landed)
            }
            Outcome::Spent(core) => {
                prepared.outcome = Outcome::Spent(core);
                None
            }
        }
    }
}

/// A landing to prepare off the frame ([`EditorCore::begin_landing`]).
pub struct LandingJob {
    /// The document it lands on, shared with the editor until the landing
    /// has copied it.
    base: Arc<CoreDocument>,
    basis: LandingBasis,
}

impl LandingJob {
    /// The landing as the frame would have done it, on any thread: the
    /// difference between the document and the confirmed copy, each op
    /// through its fate, merged into a copy of the document, validated, and
    /// the connectivity rebuilt. A merge the core refuses is retried
    /// without the deletes; if that is refused too, the landing parks.
    pub fn prepare(self) -> PreparedLanding {
        let LandingJob { base, basis } = self;
        let (generation, seq) = (basis.generation, basis.seq);
        // Keeps the allocation, so its address names this document until
        // the landing is finished; not the document itself.
        let identity = Arc::downgrade(&base);
        PreparedLanding {
            base: identity,
            generation,
            seq,
            outcome: prepare_outcome(base, basis),
        }
    }
}

/// Lets go of the editor's document and confirmed copy as soon as they are
/// read, so an edit or a confirm meanwhile writes them without a copy.
fn prepare_outcome(base: Arc<CoreDocument>, basis: LandingBasis) -> Outcome {
    let mut plan = basis.plan(&base);
    drop(basis);
    if plan.ops.is_empty() {
        return Outcome::Nothing { waits: plan.waits };
    }
    let sheets_before = sheets_holding(&base, &plan.ops);
    #[cfg(test)]
    super::whole_document_work::note();
    let mut document = CoreDocument::clone(&base);
    drop(base);
    let mut refused = install(&mut document, &plan.ops).is_err();
    let mut repair_causes: Vec<RepairCause> = Vec::new();
    if refused {
        // A local wire on a part someone deleted: free the anchors the
        // delete leaves dangling, as the server does, and land with them.
        if let Some((repairs, causes)) = install_freeing_anchors(&mut document, &plan.ops) {
            repair_causes = causes;
            plan.ops.extend(repairs);
            refused = false;
        }
    }
    if refused && !plan.carried.is_empty() {
        // The outbox's writes carried with a create are what the core
        // refuses: land without them; the server's answer settles them.
        let kept: Vec<SchematicOp> = plan
            .ops
            .iter()
            .enumerate()
            .filter(|(at, _)| !plan.carried.contains(at))
            .map(|(_, op)| op.clone())
            .collect();
        if install(&mut document, &kept).is_ok() {
            plan.ops = kept;
            plan.waits = true;
            refused = false;
        }
    }
    if refused {
        // The merge is one the core refuses (a local wire on a part
        // someone deleted): land everything but the deletes, and leave
        // the rest until the server answers the local writes.
        let kept: Vec<SchematicOp> = plan
            .ops
            .iter()
            .enumerate()
            .filter(|(at, op)| !matches!(op, Op::Delete { .. }) && !plan.carried.contains(at))
            .map(|(_, op)| op.clone())
            .collect();
        if kept.len() == plan.ops.len() || install(&mut document, &kept).is_err() {
            return Outcome::Park;
        }
        plan.ops = kept;
        plan.waits = true;
    }
    if plan.ops.is_empty() {
        return Outcome::Nothing { waits: plan.waits };
    }
    let landed = Landed::of(&plan.ops, sheets_before, &document);
    #[cfg(test)]
    super::whole_document_work::note();
    let connectivity = ConnectivitySnapshot::build(&document);
    Outcome::Land {
        ops: plan.ops,
        waits: plan.waits,
        core: Box::new(EditorCore::detached(document, connectivity)),
        landed,
        repair_causes,
    }
}

/// A landing [`LandingJob::prepare`] made, for
/// [`EditorCore::finish_landing`].
pub struct PreparedLanding {
    /// The document it landed on, by address only.
    base: std::sync::Weak<CoreDocument>,
    generation: u64,
    seq: i64,
    outcome: Outcome,
}

impl PreparedLanding {
    /// What the landing changes, when it lands anything.
    pub fn landed(&self) -> Option<&Landed> {
        match &self.outcome {
            Outcome::Land { landed, .. } => Some(landed),
            Outcome::Park | Outcome::Nothing { .. } | Outcome::Spent(_) => None,
        }
    }

    /// The landed document in a core of its own, with no history, for a
    /// projection of it built off the frame. Give it back with
    /// [`Self::restore_landed_core`].
    pub(crate) fn take_landed_core(&mut self) -> Option<EditorCore> {
        match &mut self.outcome {
            Outcome::Land { core, .. } => Some(std::mem::take(&mut **core)),
            Outcome::Park | Outcome::Nothing { .. } | Outcome::Spent(_) => None,
        }
    }

    pub(crate) fn restore_landed_core(&mut self, landed: EditorCore) {
        if let Outcome::Land { core, .. } = &mut self.outcome {
            **core = landed;
        }
    }
}

enum Outcome {
    /// The core refuses the merge even without its deletes.
    Park,
    /// Nothing to land now; `waits`: some op must wait.
    Nothing { waits: bool },
    Land {
        ops: Vec<SchematicOp>,
        waits: bool,
        /// The merged document and its connectivity.
        core: Box<EditorCore>,
        landed: Landed,
        /// Every repaired object, with the wire path or no-connect whose own
        /// write holds it, and the deleted object that caused it when one
        /// did, so it carries that deleter's name.
        repair_causes: Vec<RepairCause>,
    },
    /// Finished; when it landed, the core holds what the landing replaced.
    Spent(Option<Box<EditorCore>>),
}

#[cfg(test)]
impl PreparedLanding {
    /// Whether it landed and holds the document it replaced, to be dropped
    /// wherever it is dropped.
    pub(crate) fn holds_what_it_replaced(&self) -> bool {
        matches!(&self.outcome, Outcome::Spent(Some(core)) if self.base.as_ptr() == Arc::as_ptr(&core.document))
    }
}

/// The object `id` names in `doc` (a wire segment by its edge) that `accept`
/// takes.
fn key_of_canvas_id(
    doc: &CoreDocument,
    id: uuid::Uuid,
    accept: impl Fn(&SchematicKey) -> bool,
) -> Option<SchematicKey> {
    use crate::ops::Document;
    [
        SchematicKey::Symbol(SymbolId::new(id)),
        SchematicKey::Label(LabelId::new(id)),
        SchematicKey::Node(NodeId::new(id)),
        SchematicKey::PowerPort(PowerPortId::new(id)),
        SchematicKey::NoConnect(NoConnectId::new(id)),
        SchematicKey::Text(TextId::new(id)),
        SchematicKey::SheetSymbol(SheetSymbolId::new(id)),
        SchematicKey::HierarchicalPort(HierarchicalPortId::new(id)),
        SchematicKey::BusPath(BusPathId::new(id)),
        SchematicKey::BusEntry(BusEntryId::new(id)),
        SchematicKey::WirePath(WirePathId::new(id)),
    ]
    .into_iter()
    .find(|key| doc.contains(key) && accept(key))
    .or_else(|| {
        doc.sheets
            .values()
            .flat_map(|sheet| &sheet.wire_paths)
            .find(|(_, path)| path.edges.keys().any(|edge| edge.into_uuid() == id))
            .map(|(path, _)| SchematicKey::WirePath(*path))
            .filter(|key| accept(key))
    })
}

/// What of a transaction the account committed lands as someone else's. A
/// differing own transaction with a known send: only what differs from it (an
/// op the server added or changed, and one it dropped). Otherwise all of it.
fn remote_part(
    ops: &[SchematicOp],
    sent: Option<&[SchematicOp]>,
    differing_own: bool,
) -> Vec<SchematicOp> {
    match sent {
        Some(sent) if differing_own => ops
            .iter()
            .filter(|op| !sent.contains(op))
            .chain(sent.iter().filter(|op| !ops.contains(op)))
            .cloned()
            .collect(),
        _ => ops.to_vec(),
    }
}

/// Only a create of an object already confirmed (someone else's: ours has not
/// landed yet) that this transaction did not delete first. A save folds
/// several steps into one transaction, and a step's re-create of an object an
/// earlier step made is still ours.
fn own_recreates(replica: &LiveReplica, ops: &[SchematicOp]) -> Vec<SchematicOp> {
    let mut deleted = BTreeSet::new();
    ops.iter()
        .filter(|op| match op {
            Op::Delete { key, .. } => {
                deleted.insert(key.clone());
                false
            }
            Op::Put {
                key,
                base_rev: None,
                ..
            } => !deleted.contains(key) && crate::ops::Document::contains(replica.confirmed(), key),
            _ => false,
        })
        .cloned()
        .collect()
}

/// The wires of `ops` that a landing repaired meanwhile (`replica.repaired`
/// holds the repair for the write).
fn answered_repairs(replica: &LiveReplica, ops: &[SchematicOp]) -> BTreeSet<SchematicKey> {
    ops.iter()
        .filter_map(|op| replica.repaired.get(op.key()).cloned())
        .collect()
}

/// Does `ops` write the sheet order?
fn writes_sheet_order(ops: &[SchematicOp]) -> bool {
    ops.iter().any(|op| {
        matches!(
            op,
            Op::Set {
                reg: SchematicReg::SheetOrder(_),
                ..
            }
        )
    })
}

/// The names an own transaction's notes give what the server changed: a
/// renumbered create stays this editor's; a dropped or kept op's object
/// takes the teammate the server names, when it names one.
fn own_names(notes: &crate::ops::repair::Notes) -> BTreeMap<SchematicKey, Who> {
    let mut named = BTreeMap::new();
    for dropped in &notes.dropped {
        if let Some(user) = dropped.by {
            named.insert(dropped.key.clone(), Who::By(user));
        }
    }
    for kept in &notes.kept {
        if let Some(user) = kept.by {
            named.insert(kept.key.clone(), Who::By(user));
        }
    }
    for renumbered in &notes.renumbered {
        named.insert(SchematicKey::Symbol(renumbered.symbol), Who::Mine);
    }
    named
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{
        Anchor, NoConnect, Point, TopologyNode, WireEdge, WireEdgeId, WireEndpoint, WirePath,
    };
    use crate::models::SchematicDocument;
    use uuid::Uuid;

    /// A node a no-connect holds is never only on a left-out wire: the
    /// requeue still sends it with the no-connect.
    #[test]
    fn a_node_a_no_connect_holds_is_never_only_on_a_left_out_wire() {
        let fixture: SchematicDocument = serde_json::from_str(include_str!(
            "../../../../tests/fixtures/qa-analog-cloud-v5.json"
        ))
        .unwrap();
        let mut document = EditorCore::from_v2(&fixture).unwrap().document().clone();
        let sheet_id = document.sheets.keys().next().unwrap().clone();
        let near = NodeId::new(Uuid::from_u128(0xf1b0_0001));
        let far = NodeId::new(Uuid::from_u128(0xf1b0_0002));
        let wire = WirePathId::new(Uuid::from_u128(0xf1b0_0003));
        let edge = WireEdgeId::new(Uuid::from_u128(0xf1b0_0004));
        let sheet = document.sheets.get_mut(&sheet_id).unwrap();
        for (node, x) in [(near, 0), (far, 400)] {
            sheet.nodes.insert(
                node,
                TopologyNode {
                    id: node,
                    kind: crate::core::NodeKind::Free,
                    position: Point::new(x, 0),
                },
            );
        }
        let end = |node: NodeId, x: i64| WireEndpoint {
            position: Point::new(x, 0),
            anchor: Anchor::Free(node),
        };
        sheet.wire_paths.insert(
            wire,
            WirePath {
                id: wire,
                logical_net: None,
                edges: BTreeMap::from([(
                    edge,
                    WireEdge {
                        id: edge,
                        start: end(near, 0),
                        end: end(far, 400),
                    },
                )]),
                edge_order: vec![edge],
            },
        );
        let left_out = BTreeSet::from([SchematicKey::WirePath(wire)]);
        let both = BTreeSet::from([SchematicKey::Node(near), SchematicKey::Node(far)]);
        assert_eq!(nodes_only_on(&document, &left_out), both);

        let mark = NoConnectId::new(Uuid::from_u128(0xf1b0_0005));
        document
            .sheets
            .get_mut(&sheet_id)
            .unwrap()
            .no_connects
            .insert(
                mark,
                NoConnect {
                    id: mark,
                    position: Point::new(0, 0),
                    anchor: Some(Anchor::Free(near)),
                },
            );
        let held = nodes_only_on(&document, &left_out);
        assert!(!held.contains(&SchematicKey::Node(near)), "{held:?}");
        assert!(held.contains(&SchematicKey::Node(far)), "{held:?}");

        document
            .sheets
            .get_mut(&sheet_id)
            .unwrap()
            .no_connects
            .remove(&mark);
        assert_eq!(nodes_only_on(&document, &left_out), both);
    }
}
