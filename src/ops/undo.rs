//! The undo journal (cloud sync P3, ticket T3.4): per-op inverses with a
//! per-register record of who wrote last, so that undoing a step never writes
//! over what someone else changed afterwards.
//!
//! The journal holds the inverse ops of this editor's committed edits. It also
//! keeps, for every key and every register slot it has seen written, a
//! [`Writer`] and a local clock. Undoing a step walks its inverse and keeps
//! only the ops whose target was last written by one of this editor's own
//! steps; everything else is reported as skipped, with who changed it.
//!
//! The clock is local: the server applies last-writer-wins and keeps no
//! per-register versions, but this editor already orders its own steps and the
//! landings it receives, and that order is exactly "written since my step".

use crate::ops::op::{Document, Intent, Op, SlotId};
use crate::ops::wire::encoded_len;
use crate::ops::{apply, diff, ApplyError, Revs, VersionCheck};
use std::collections::{BTreeMap, VecDeque};
use uuid::Uuid;

/// One undo step's identity. The same id names the step on the undo stack
/// and, after it is undone, on the redo stack.
pub type StepId = u64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Writer {
    /// An undoable step of this editor.
    Step(StepId),
    /// This editor, not undoable (a save adopting fields, a put back that was not recorded).
    Here,
    /// Someone else, as a landing reported (`by`: the account, when known).
    Remote { by: Option<Uuid> },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SkipWhy {
    /// Someone else wrote it after this step.
    Changed,
    /// Putting it back would take the design over a size limit.
    Limit,
    /// Someone else removed it.
    Removed,
    /// Someone else connected something to it.
    Connected,
    /// Applied, but the account's history did not reach back far enough to
    /// know: a teammate may have written it since (the server's
    /// `Notes.unsure`). The journal never reports it; the editor adds it when
    /// the server's note on the press arrives.
    Unsure,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Skipped<K> {
    pub key: K,
    pub by: Option<Uuid>,
    pub why: SkipWhy,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UndoVerb {
    Move,
    Rotate,
    Flip,
    Place,
    Delete,
    Wire,
    Edit,
    Rename,
    Paste,
    Other,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UndoLabel {
    pub verb: UndoVerb,
    pub subject: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Direction {
    Undo,
    Redo,
}

impl From<Direction> for Intent {
    fn from(direction: Direction) -> Self {
        match direction {
            Direction::Undo => Intent::Undo,
            Direction::Redo => Intent::Redo,
        }
    }
}

pub struct UndoPlan<D: Document> {
    pub direction: Direction,
    pub step: StepId,
    /// The ops to apply, in the stored inverse's order, minus the skipped.
    pub ops: Vec<Op<D>>,
    pub skipped: Vec<Skipped<D::Key>>,
}

// By hand: a derive would demand `D: Debug` of the document itself.
impl<D: Document> std::fmt::Debug for UndoPlan<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UndoPlan")
            .field("direction", &self.direction)
            .field("step", &self.step)
            .field("ops", &self.ops)
            .field("skipped", &self.skipped)
            .finish()
    }
}

/// Objects that point at another object, so removing it would break them
/// (a wire anchored to a symbol's pin).
pub trait References: Document {
    /// Calls `out` with the key of every object that points at `key`.
    fn referrers(&self, key: &Self::Key, out: &mut dyn FnMut(&Self::Key));

    /// Whether the register places its object (a symbol's position and
    /// orientation) so that what points at the object has to move with it.
    fn is_placement(reg: &Self::Reg) -> bool {
        let _ = reg;
        false
    }

    /// Whether a whole-object replace of this key places its object (a free
    /// wire node moves with its part), the way a placement register does.
    fn is_placement_key(key: &Self::Key) -> bool {
        let _ = key;
        false
    }
}

#[derive(Clone, Debug)]
pub struct JournalLimits {
    pub max_entries: usize,
    pub max_bytes: usize,
    pub max_writer_keys: usize,
}

impl JournalLimits {
    /// Schematic sessions retain every inverse and its writer evidence.
    pub const UNLIMITED: Self = Self {
        max_entries: usize::MAX,
        max_bytes: usize::MAX,
        max_writer_keys: usize::MAX,
    };

    /// The existing PCB and BOM policy.
    pub const PRODUCTION: Self = Self {
        max_entries: 256,
        max_bytes: 32 * 1024 * 1024,
        max_writer_keys: 65_536,
    };
}

type Record = (Writer, u64);

/// What a write of an entry's inverse is about to shadow: the writer the
/// slot or object had before. Undoing the entry hands it back.
#[derive(Clone, Debug)]
enum Shadow<K> {
    Slot {
        key: K,
        slot: SlotId,
        record: Option<Record>,
    },
    Whole {
        key: K,
        writers: Option<KeyWriters>,
    },
}

struct Entry<D: Document> {
    step: StepId,
    inverse: Vec<Op<D>>,
    label: UndoLabel,
    bytes: usize,
    /// The clock when the entry was recorded (or moved between the stacks):
    /// every key in its inverse has a writer record at this clock or later,
    /// and a record at exactly this clock is the entry's own.
    at: u64,
    /// The writers its inverse shadows, to give back when it is undone.
    shadowed: Vec<Shadow<D::Key>>,
}

// By hand: derives would demand `D: Clone + Debug` of the document itself.
impl<D: Document> Clone for Entry<D> {
    fn clone(&self) -> Self {
        Self {
            step: self.step,
            inverse: self.inverse.clone(),
            label: self.label.clone(),
            bytes: self.bytes,
            at: self.at,
            shadowed: self.shadowed.clone(),
        }
    }
}

impl<D: Document> std::fmt::Debug for Entry<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Entry")
            .field("step", &self.step)
            .field("inverse", &self.inverse)
            .field("label", &self.label)
            .field("bytes", &self.bytes)
            .field("at", &self.at)
            .field("shadowed", &self.shadowed)
            .finish()
    }
}

#[derive(Clone, Debug, Default)]
struct KeyWriters {
    /// The last write of the whole object (a create, a replace or a delete).
    whole: Option<Record>,
    /// The last write of each register slot since then.
    regs: BTreeMap<SlotId, Record>,
}

impl KeyWriters {
    fn latest(&self) -> Option<Record> {
        self.regs
            .values()
            .copied()
            .chain(self.whole)
            .max_by_key(|record| record.1)
    }

    /// The writer of one slot: a whole-object write newer than the slot's own
    /// record wins.
    fn slot(&self, slot: &SlotId) -> Option<Record> {
        match (self.whole, self.regs.get(slot).copied()) {
            (Some(whole), Some(reg)) => Some(if whole.1 > reg.1 { whole } else { reg }),
            (whole, reg) => whole.or(reg),
        }
    }

    fn newest(&self) -> u64 {
        self.latest().map_or(0, |record| record.1)
    }

    fn records(&self) -> impl Iterator<Item = Record> + '_ {
        self.regs.values().copied().chain(self.whole)
    }

    /// Whether the object has records and every one is the entry's own.
    fn all_mine(&self, at: u64) -> bool {
        self.records().next().is_some() && self.records().all(|record| mine(Some(record), at))
    }

    /// The account of the newest Remote record: `Some` when anyone else wrote
    /// the object at all, with `None` inside when the landing named no one.
    fn newest_remote(&self) -> Option<Option<Uuid>> {
        self.records()
            .filter(|record| matches!(record.0, Writer::Remote { .. }))
            .max_by_key(|record| record.1)
            .map(|record| remote_by(Some(record)))
    }

    /// Every record stamped at `clock`.
    fn restamped(&self, clock: u64) -> Self {
        Self {
            whole: self.whole.map(|record| (record.0, clock)),
            regs: self
                .regs
                .iter()
                .map(|(slot, record)| (slot.clone(), (record.0, clock)))
                .collect(),
        }
    }
}

/// Whether the op places its object: a placement register's write, or a
/// whole-object replace of a key whose replace places it.
fn places<D: References>(op: &Op<D>) -> bool {
    match op {
        Op::Set { reg, .. } => D::is_placement(reg),
        Op::Put {
            key,
            base_rev: Some(_),
            ..
        } => D::is_placement_key(key),
        _ => false,
    }
}

/// The writer's account when it is someone else.
fn remote_by(record: Option<Record>) -> Option<Uuid> {
    match record {
        Some((Writer::Remote { by }, _)) => by,
        _ => None,
    }
}

/// Whether the record belongs to the entry at clock `at`: one of this
/// editor's own undoable steps (any step counts, not only the one being
/// undone: the step being undone is the top of the stack, so a newer step
/// record is one of my own later steps that was already undone), or a record
/// stamped at the entry's own clock (what an undo handed back, which the
/// entry's redo may write over).
fn mine(record: Option<Record>, at: u64) -> bool {
    match record {
        Some((Writer::Step(_), _)) => true,
        Some((_, clock)) => clock == at,
        None => false,
    }
}

/// Whether `applied` wrote what the shadow stands for: its slot, or (for a
/// whole-object shadow) the object itself.
fn shadow_written<D: Document>(shadow: &Shadow<D::Key>, applied: &[Op<D>]) -> bool {
    match shadow {
        Shadow::Slot { key, slot, .. } => applied.iter().any(
            |op| matches!(op, Op::Set { reg, .. } if op.key() == key && D::reg_slot(reg).id() == *slot),
        ),
        Shadow::Whole { key, .. } => applied
            .iter()
            .any(|op| !matches!(op, Op::Set { .. }) && op.key() == key),
    }
}

/// Whether `op` writes what `other` writes: the same key, and for two
/// register writes the same slot. A whole-object write on either side
/// covers the key.
fn same_target<D: Document>(op: &Op<D>, other: &Op<D>) -> bool {
    if op.key() != other.key() {
        return false;
    }
    match (op, other) {
        (Op::Set { reg: a, .. }, Op::Set { reg: b, .. }) => {
            D::reg_slot(a).id() == D::reg_slot(b).id()
        }
        _ => true,
    }
}

pub struct Journal<D: Document> {
    undo: VecDeque<Entry<D>>,
    redo: Vec<Entry<D>>,
    writers: BTreeMap<D::Key, KeyWriters>,
    clock: u64,
    next_step: StepId,
    bytes: usize,
    epoch: u64,
    /// How many times the writer limit cleared the journal.
    cleared: u64,
    limits: JournalLimits,
}

// By hand: derives would demand `D: Clone + Debug` of the document itself.
impl<D: Document> Clone for Journal<D> {
    fn clone(&self) -> Self {
        Self {
            undo: self.undo.clone(),
            redo: self.redo.clone(),
            writers: self.writers.clone(),
            clock: self.clock,
            next_step: self.next_step,
            bytes: self.bytes,
            epoch: self.epoch,
            cleared: self.cleared,
            limits: self.limits.clone(),
        }
    }
}

impl<D: Document> std::fmt::Debug for Journal<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Journal")
            .field("undo", &self.undo)
            .field("redo", &self.redo)
            .field("writers", &self.writers)
            .field("clock", &self.clock)
            .field("next_step", &self.next_step)
            .field("bytes", &self.bytes)
            .field("epoch", &self.epoch)
            .field("cleared", &self.cleared)
            .field("limits", &self.limits)
            .finish()
    }
}

impl<D: Document> Journal<D> {
    pub fn new(limits: JournalLimits) -> Self {
        Self {
            undo: VecDeque::new(),
            redo: Vec::new(),
            writers: BTreeMap::new(),
            clock: 0,
            next_step: 1,
            bytes: 0,
            epoch: 0,
            cleared: 0,
            limits,
        }
    }

    /// A committed undoable edit: `inverse` undoes it. Every key and slot it
    /// writes becomes this step's, the redo stack is emptied (a new edit ends
    /// the redo chain; a teammate's change does not), and the oldest steps go
    /// when the limits are exceeded. An empty `inverse` records nothing.
    pub fn record(&mut self, inverse: Vec<Op<D>>, label: UndoLabel) -> StepId {
        let step = self.next_step;
        if inverse.is_empty() {
            return step;
        }
        self.next_step += 1;
        self.clock += 1;
        let shadowed = self.capture(&inverse);
        self.mark(&inverse, |_| Writer::Step(step));
        for entry in self.redo.drain(..) {
            self.bytes -= entry.bytes;
        }
        let bytes = encoded_len(&inverse);
        self.bytes += bytes;
        self.undo.push_back(Entry {
            step,
            inverse,
            label,
            bytes,
            at: self.clock,
            shadowed,
        });
        self.epoch += 1;
        self.evict();
        self.prune();
        self.clear_if_too_many_keys();
        step
    }

    /// Writes of this editor that cannot be undone: the slots they touch are
    /// no longer any step's, so an older step leaves them alone.
    pub fn note_here(&mut self, ops: &[Op<D>]) {
        self.clock += 1;
        self.mark(ops, |_| Writer::Here);
        self.prune();
        self.clear_if_too_many_keys();
    }

    /// A persistence adoption (a save re-deriving what the document holds):
    /// `adopted` is the document after it and `inverse` takes it back. The
    /// newest undo step is rebased onto `adopted`: its inverse becomes the
    /// difference from `adopted` to the document before the step (the
    /// adoption taken back, then the step's own inverse), so one undo lands
    /// where the step started, and each op is planned against the document
    /// it will meet. Every key and slot that difference writes becomes the
    /// step's, except one whose newest writer is a teammate: it stays
    /// theirs, so the undo still skips it. The redo stack no longer applies
    /// to the adopted document, so it is emptied. The limits and overflow
    /// rules are those of [`Self::record`].
    ///
    /// The step's inverse replays op by op: an op a teammate made impossible
    /// (they deleted its object) stays in the inverse unstamped, so the undo
    /// reports it as theirs. Keys the adoption took back are handed back to
    /// the writers they shadowed, and a step left with nothing is dropped.
    ///
    /// `Ok(false)` when there is no undo step, and an error when the
    /// adoption's own inverse does not replay; both change nothing, and the
    /// caller then notes the write with [`Self::note_here`].
    pub fn fold_into_top(
        &mut self,
        inverse: Vec<Op<D>>,
        adopted: &D,
    ) -> Result<bool, ApplyError<D::Key>>
    where
        D: Clone,
    {
        let Some(top) = self.undo.back() else {
            return Ok(false);
        };
        let step = top.step;
        let old = top.inverse.clone();
        let mut start = adopted.clone();
        // The adoption's own inverse replays on the document it came from.
        let undone = apply(&mut start, inverse, VersionCheck::Skip, 0);
        debug_assert!(undone.is_ok(), "an adoption's inverse does not replay");
        undone?;
        // The step's inverse goes op by op: one a teammate made impossible
        // (they deleted the object) is refused alone and stays in the
        // inverse, unstamped, so the undo still reports it as theirs.
        let mut refused = Vec::new();
        for op in old.iter().cloned() {
            if apply(&mut start, vec![op.clone()], VersionCheck::Skip, 0).is_err() {
                refused.push(op);
            }
        }
        let mut rebased = diff(adopted, &start, &Revs::new());
        rebased.extend(refused);
        self.clock += 1;
        // Taken before marking. The step's own shadows come after these, so
        // where it wrote a key first, the writer from before the step wins.
        let mut shadowed = self.capture(&rebased);
        // A teammate's newest write is protected only where the step itself
        // wrote; what only the adoption wrote is the step's.
        let ours: Vec<Op<D>> = rebased
            .iter()
            .filter(|op| {
                !(old.iter().any(|written| same_target(op, written))
                    && self.teammate_wrote_last(op))
            })
            .cloned()
            .collect();
        self.mark(&ours, |_| Writer::Step(step));
        // What the step wrote and the adoption took back is no longer the
        // step's: its shadows are handed back.
        let taken_back: Vec<Op<D>> = old
            .iter()
            .filter(|written| !rebased.iter().any(|op| same_target(op, written)))
            .cloned()
            .collect();
        for entry in self.redo.drain(..) {
            self.bytes -= entry.bytes;
        }
        let top = self.undo.back_mut().expect("the top was just read");
        let (handed, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut top.shadowed)
            .into_iter()
            .partition(|shadow| shadow_written(shadow, &taken_back));
        self.bytes -= top.bytes;
        if rebased.is_empty() {
            self.undo.pop_back();
        } else {
            top.bytes = encoded_len(&rebased);
            top.inverse = rebased;
            shadowed.extend(kept);
            top.shadowed = shadowed;
            self.bytes += top.bytes;
        }
        // A key someone wrote after the step keeps that newer record: only
        // where the step is still the newest writer does the writer it
        // shadowed come back, with any slot written since kept on top.
        let handed: Vec<Shadow<D::Key>> = handed
            .into_iter()
            .filter_map(|shadow| self.hand_back(shadow, step))
            .collect();
        self.restore(&handed, &taken_back);
        self.epoch += 1;
        self.evict();
        self.prune();
        self.clear_if_too_many_keys();
        Ok(true)
    }

    /// What of `shadow` comes back when an adoption took the step's write
    /// back. Nothing where someone wrote it after the step (the slot's
    /// writer, or a newer whole write); for a whole object whose whole
    /// record is still the step's, its old writers plus every slot written
    /// since, so that newer record is kept.
    fn hand_back(&self, shadow: Shadow<D::Key>, step: StepId) -> Option<Shadow<D::Key>> {
        let mine = |record: Record| record.0 == Writer::Step(step);
        match shadow {
            Shadow::Slot { key, slot, record } => {
                let still = self
                    .writers
                    .get(&key)
                    .and_then(|writers| writers.slot(&slot))
                    .is_some_and(mine);
                still.then_some(Shadow::Slot { key, slot, record })
            }
            Shadow::Whole { key, writers } => {
                let now = self.writers.get(&key)?;
                if !now.whole.is_some_and(mine) {
                    return None;
                }
                let newer: Vec<(SlotId, Record)> = now
                    .regs
                    .iter()
                    .filter(|(_, record)| !mine(**record))
                    .map(|(slot, record)| (slot.clone(), *record))
                    .collect();
                if newer.is_empty() {
                    return Some(Shadow::Whole { key, writers });
                }
                let mut merged = writers.unwrap_or_else(|| KeyWriters {
                    whole: Some((Writer::Here, 0)),
                    regs: BTreeMap::new(),
                });
                merged.regs.extend(newer);
                Some(Shadow::Whole {
                    key,
                    writers: Some(merged),
                })
            }
        }
    }

    /// Whether the newest record of what `op` writes is a teammate's: for a
    /// register, the slot's writer; for a whole object, any record on it.
    fn teammate_wrote_last(&self, op: &Op<D>) -> bool {
        let Some(writers) = self.writers.get(op.key()) else {
            return false;
        };
        let remote = |record: Record| matches!(record.0, Writer::Remote { .. });
        match op {
            Op::Set { reg, .. } => writers.slot(&D::reg_slot(reg).id()).is_some_and(remote),
            Op::Put { .. } | Op::Delete { .. } => writers.records().any(remote),
        }
    }

    /// A landing: someone else wrote `ops`, and `by` names the account per
    /// key. It never touches the stacks, so a teammate's change never clears
    /// the history. Only when the writer records outgrow
    /// [`JournalLimits::max_writer_keys`] is the whole journal cleared:
    /// bounded memory beats an undo that could revert someone's work.
    ///
    /// Returns whether it cleared the journal, so the caller can tell its
    /// undo menu the history is gone.
    pub fn note_remote(&mut self, ops: &[Op<D>], by: &dyn Fn(&D::Key) -> Option<Uuid>) -> bool {
        self.clock += 1;
        self.mark(ops, |key| Writer::Remote { by: by(key) });
        self.prune();
        self.clear_if_too_many_keys()
    }

    /// Clears the journal when the writer records outgrow the limit; whether
    /// it did.
    fn clear_if_too_many_keys(&mut self) -> bool {
        let over = self.writers.len() > self.limits.max_writer_keys;
        if over {
            self.clear();
            self.cleared += 1;
        }
        over
    }

    /// How many times the writer limit has cleared the journal, whether a
    /// landing or a local write did it.
    pub fn overflow_clears(&self) -> u64 {
        self.cleared
    }

    /// What undoing (or redoing) the newest step would do right now, or `None`
    /// when that stack is empty. Each op of the stored inverse is kept only
    /// when its target was last written by one of this editor's own steps;
    /// the rest is skipped, naming who changed it (the skip rule):
    ///
    /// - A register write is kept when the slot's writer is a step of mine
    ///   (a whole-object write newer than the slot's record counts as the
    ///   writer). A removed object is skipped as `Removed`; anyone else's
    ///   write as `Changed`.
    /// - A replace of an object is kept when the object's latest writer is a
    ///   step of mine; otherwise `Changed`, or `Removed` when it is gone.
    /// - A re-creation of a deleted object is kept when it is still absent
    ///   and the deletion was a step of mine; otherwise `Changed`.
    /// - A removal (the inverse of a create) is kept when the object's latest
    ///   writer is a step of mine and nobody else's object points at it;
    ///   a teammate's wire to a part I placed keeps the part (`Connected`).
    ///
    /// A key is reported once, by the first op that skipped it.
    pub fn plan(&self, direction: Direction, doc: &D) -> Option<UndoPlan<D>>
    where
        D: References,
    {
        let entry = match direction {
            Direction::Undo => self.undo.back()?,
            Direction::Redo => self.redo.last()?,
        };
        let mut ops = Vec::new();
        let mut skipped: Vec<Skipped<D::Key>> = Vec::new();
        for op in &entry.inverse {
            match self.classify(op, entry.at, doc) {
                None => ops.push(op.clone()),
                Some((why, by)) => {
                    let key = op.key();
                    if !skipped.iter().any(|s| s.key == *key) {
                        skipped.push(Skipped {
                            key: key.clone(),
                            by,
                            why,
                        });
                    }
                }
            }
        }
        // Coupled registers skip together: when an op on something that
        // points at an object was skipped (a teammate moved its wire), the
        // object's own placement stays too, or the two would come apart.
        let mut coupled: Vec<(D::Key, Option<Uuid>)> = Vec::new();
        for op in &entry.inverse {
            let key = op.key();
            if !places::<D>(op) || coupled.iter().any(|(k, _)| k == key) {
                continue;
            }
            let mut hit: Option<Option<Uuid>> = None;
            doc.referrers(key, &mut |referrer| {
                if hit.is_none() {
                    hit = skipped.iter().find(|s| s.key == *referrer).map(|s| s.by);
                }
            });
            if let Some(by) = hit {
                coupled.push((key.clone(), by));
            }
        }
        for (key, by) in coupled {
            ops.retain(|op| !(op.key() == &key && places::<D>(op)));
            if !skipped.iter().any(|s| s.key == key) {
                skipped.push(Skipped {
                    key,
                    by,
                    why: SkipWhy::Changed,
                });
            }
        }
        Some(UndoPlan {
            direction,
            step: entry.step,
            ops,
            skipped,
        })
    }

    /// `None` keeps the op; `Some` skips it, with the reason and who.
    fn classify(&self, op: &Op<D>, at: u64, doc: &D) -> Option<(SkipWhy, Option<Uuid>)>
    where
        D: References,
    {
        let key = op.key();
        let writers = self.writers.get(key);
        let latest = writers.and_then(KeyWriters::latest);
        let present = doc.contains(key);
        // The account of the newest teammate record on the object.
        let foreign_by = || writers.and_then(KeyWriters::newest_remote).flatten();
        match op {
            Op::Set { reg, .. } => {
                if !present {
                    return Some((SkipWhy::Removed, remote_by(latest)));
                }
                let slot = writers.and_then(|w| w.slot(&D::reg_slot(reg).id()));
                (!mine(slot, at)).then(|| (SkipWhy::Changed, remote_by(slot)))
            }
            Op::Put {
                base_rev: Some(_), ..
            } => {
                if !present {
                    return Some((SkipWhy::Removed, remote_by(latest)));
                }
                // A whole-object write puts back every register: all of them
                // have to be mine, or it would write over a teammate's.
                (!writers.is_some_and(|w| w.all_mine(at))).then(|| (SkipWhy::Changed, foreign_by()))
            }
            Op::Put { base_rev: None, .. } => {
                if present {
                    return Some((SkipWhy::Changed, remote_by(latest)));
                }
                let whole = writers.and_then(|w| w.whole);
                (!mine(whole, at)).then(|| (SkipWhy::Changed, remote_by(whole)))
            }
            Op::Delete { .. } => {
                if !present {
                    let whole = writers.and_then(|w| w.whole);
                    return Some((SkipWhy::Removed, remote_by(whole)));
                }
                if !writers.is_some_and(|w| w.all_mine(at)) {
                    return Some((SkipWhy::Changed, foreign_by()));
                }
                let mut connected = None;
                doc.referrers(key, &mut |referrer| {
                    if connected.is_some() {
                        return;
                    }
                    // Anything a teammate wrote on the referrer connects it.
                    if let Some(by) = self
                        .writers
                        .get(referrer)
                        .and_then(KeyWriters::newest_remote)
                    {
                        connected = Some(by);
                    }
                });
                connected.map(|by| (SkipWhy::Connected, by))
            }
        }
    }

    /// The writers `ops` are about to shadow, taken before they are marked.
    fn capture(&self, ops: &[Op<D>]) -> Vec<Shadow<D::Key>> {
        ops.iter()
            .map(|op| {
                let key = op.key().clone();
                let writers = self.writers.get(&key);
                match op {
                    Op::Set { reg, .. } => {
                        let slot = D::reg_slot(reg).id();
                        Shadow::Slot {
                            record: writers.and_then(|w| w.slot(&slot)),
                            key,
                            slot,
                        }
                    }
                    Op::Put { .. } | Op::Delete { .. } => Shadow::Whole {
                        writers: writers.cloned(),
                        key,
                    },
                }
            })
            .collect()
    }

    /// Hand back the writers an undone entry shadowed, for what `applied`
    /// really wrote, stamped at the current clock (the clock of the redo the
    /// undo leaves, which owns them). A slot nobody had written is the
    /// editor's own, not undoable.
    fn restore(&mut self, shadowed: &[Shadow<D::Key>], applied: &[Op<D>]) {
        let clock = self.clock;
        for shadow in shadowed {
            let written = shadow_written(shadow, applied);
            match shadow {
                Shadow::Slot { key, slot, record } => {
                    if written {
                        let writer = record.map_or(Writer::Here, |record| record.0);
                        self.writers
                            .entry(key.clone())
                            .or_default()
                            .regs
                            .insert(slot.clone(), (writer, clock));
                    }
                }
                Shadow::Whole { key, writers } => {
                    if written {
                        let restored = writers.as_ref().map_or_else(
                            || KeyWriters {
                                whole: Some((Writer::Here, clock)),
                                regs: BTreeMap::new(),
                            },
                            |writers| writers.restamped(clock),
                        );
                        self.writers.insert(key.clone(), restored);
                    }
                }
            }
        }
    }

    /// After the caller applied `plan.ops`: `applied_inverse` is what applying
    /// them returned. The step moves to the other stack carrying that inverse
    /// (undo leaves a redo, redo leaves an undo), so it redoes only what the
    /// undo changed. A step with nothing left (every op skipped, or nothing
    /// applied) is dropped: it is used up by its press and leaves nothing to
    /// redo.
    pub fn commit(&mut self, plan: UndoPlan<D>, applied_inverse: Vec<Op<D>>) {
        let top = match plan.direction {
            Direction::Undo => self.undo.back(),
            Direction::Redo => self.redo.last(),
        };
        if top.map(|entry| entry.step) != Some(plan.step) {
            debug_assert!(false, "commit of a plan that is not the top of its stack");
            return;
        }
        let entry = match plan.direction {
            Direction::Undo => self.undo.pop_back(),
            Direction::Redo => self.redo.pop(),
        }
        .expect("the top was just checked");
        self.bytes -= entry.bytes;
        self.epoch += 1;
        if applied_inverse.is_empty() {
            return;
        }
        self.clock += 1;
        let step = plan.step;
        // A redo writes over what the undo handed back, so its keys become
        // this step's again and the writers they shadow are kept for the next
        // undo. An undo hands each key and slot back to the writer it shadowed
        // (a teammate's, when the step had written over one), so an older step
        // does not take it for mine.
        let shadowed = match plan.direction {
            Direction::Undo => Vec::new(),
            Direction::Redo => self.capture(&applied_inverse),
        };
        self.mark(&applied_inverse, |_| Writer::Step(step));
        if plan.direction == Direction::Undo {
            self.restore(&entry.shadowed, &applied_inverse);
        }
        let bytes = encoded_len(&applied_inverse);
        self.bytes += bytes;
        let moved = Entry {
            step,
            inverse: applied_inverse,
            label: entry.label,
            bytes,
            at: self.clock,
            shadowed,
        };
        match plan.direction {
            Direction::Undo => self.redo.push(moved),
            Direction::Redo => self.undo.push_back(moved),
        }
        self.evict();
        self.prune();
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn undo_len(&self) -> usize {
        self.undo.len()
    }

    /// The encoded size of the inverse ops held on both stacks.
    pub fn estimated_bytes(&self) -> usize {
        self.bytes
    }

    /// The label of the step a press in `direction` would take.
    pub fn peek_label(&self, direction: Direction) -> Option<&UndoLabel> {
        match direction {
            Direction::Undo => self.undo.back().map(|entry| &entry.label),
            Direction::Redo => self.redo.last().map(|entry| &entry.label),
        }
    }

    /// Changes whenever the stacks do (record, commit, clear, eviction), and
    /// not for `note_*`, so a menu can tell its labels went stale.
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
        self.writers.clear();
        self.bytes = 0;
        self.epoch += 1;
    }

    /// Give every key and slot `ops` write the writer `writer(key)` at the
    /// current clock. A whole-object op supersedes the slot records.
    fn mark(&mut self, ops: &[Op<D>], writer: impl Fn(&D::Key) -> Writer) {
        for op in ops {
            let record = (writer(op.key()), self.clock);
            let writers = self.writers.entry(op.key().clone()).or_default();
            match op {
                Op::Set { reg, .. } => {
                    writers.regs.insert(D::reg_slot(reg).id(), record);
                }
                Op::Put { .. } | Op::Delete { .. } => {
                    writers.whole = Some(record);
                    writers.regs.clear();
                }
            }
        }
    }

    /// Drop the oldest steps while over the limits.
    fn evict(&mut self) {
        while self.undo.len() > self.limits.max_entries || self.bytes > self.limits.max_bytes {
            let Some(entry) = self.undo.pop_front() else {
                break;
            };
            self.bytes -= entry.bytes;
            self.epoch += 1;
        }
    }

    /// Forget writer records no live step can need: every key in a live
    /// step's inverse has a record at that step's clock or later.
    fn prune(&mut self) {
        let oldest = self.undo.iter().chain(self.redo.iter()).map(|e| e.at).min();
        match oldest {
            None => self.writers.clear(),
            Some(oldest) => self.writers.retain(|_, w| w.newest() >= oldest),
        }
    }
}
