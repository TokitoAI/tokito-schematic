//! Folding a new op batch into a queue of unsent transactions (cloud sync
//! T2.4, tokito#1421): the rules the desktop outbox coalesces by.
//!
//! Ops carry absolute values, so a write that a later queued write of the
//! same register replaces never needs to travel. But the server validates
//! each transaction on its own result (core invariants, name uniqueness), so
//! dropping a write from one transaction because a *later* one rewrites it
//! would leave an intermediate state that nobody made, and that may not be
//! valid (two symbols briefly sharing a reference). Writes are therefore only
//! ever dropped inside one transaction, whose result is unchanged by it:
//!
//! - A new batch that touches an object some queued transaction also touches
//!   is **merged** with that transaction and every one after it into a
//!   single transaction. Afterwards no two queued transactions touch the same
//!   object, so the queue is bounded by how much of the document changed,
//!   not by how long it was edited.
//! - Inside the merged transaction a write is dropped when a later one covers
//!   it: a `Set` by a later `Set` of the same slot, a `Set` or a replacing
//!   `Put` by a later replacing `Put` or `Delete` of its object. A create
//!   followed by a delete of the same object drops the create and everything
//!   on that object between them; the delete stays, since another editor may
//!   have created the same id meanwhile.
//!
//! What is not merged:
//! - transactions handed to the transport: a retry must resend exactly the
//!   same transaction under the same `(client_id, client_seq)`;
//! - transactions holding a container create or delete (a schematic sheet,
//!   [`Document::container`]), and anything before them: `apply` checks
//!   sheet existence and emptiness op by op, so a sheet delete depends on
//!   the earlier moves off that sheet, which must not be dropped for a
//!   later rewrite;
//! - anything that would make one transaction larger than the server takes
//!   (the batch then merges with a shorter suffix, or stands alone).
//!
//! A batch is never cut into smaller transactions: a cut can fall between
//! two writes that are only valid together (two symbols swapping their
//! references). So every transaction ends at a state the editor committed.
//! A batch over the server's cap on its own is not queued; the outbox falls
//! back to sending the difference (see the desktop store).
//!
//! The caller supplies the queue after the last such transaction (the
//! "window"). With the `test-support` feature, `Window` is the same
//! bookkeeping in memory: the property tests check the rules on it, and the
//! desktop store is checked against it.

use crate::ops::op::{Document, Intent, Op};
use std::collections::BTreeMap;

/// What an op does to its object, as an outbox records it beside the op.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum Action {
    /// `Put` with no base version.
    Create,
    /// `Put` over an existing object.
    Replace,
    /// `Set` of one slot: the register's wire name, with the map entry for a
    /// map register (`symbol_field[MPN]`).
    Set(String),
    Delete,
}

impl Action {
    pub fn of<D: Document>(op: &Op<D>) -> Self {
        match op {
            Op::Put { base_rev: None, .. } => Self::Create,
            Op::Put { .. } => Self::Replace,
            Op::Set { reg, .. } => {
                let slot = D::reg_slot(reg);
                Self::Set(match slot.entry {
                    Some(entry) => format!("{}[{entry}]", slot.name),
                    None => slot.name.to_owned(),
                })
            }
            Op::Delete { .. } => Self::Delete,
        }
    }

    /// A small stable code, for storage beside [`Action::slot`].
    pub fn code(&self) -> i16 {
        match self {
            Self::Create => 0,
            Self::Replace => 1,
            Self::Set(_) => 2,
            Self::Delete => 3,
        }
    }

    /// The slot of a `Set`, empty otherwise.
    pub fn slot(&self) -> &str {
        match self {
            Self::Set(slot) => slot,
            _ => "",
        }
    }

    /// Back from [`Action::code`] and [`Action::slot`].
    pub fn from_parts(code: i16, slot: String) -> Option<Self> {
        Some(match code {
            0 => Self::Create,
            1 => Self::Replace,
            2 => Self::Set(slot),
            3 => Self::Delete,
            _ => return None,
        })
    }
}

/// One queued op, without its value: what coalescing needs to know.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Queued<K> {
    pub key: K,
    pub action: Action,
    /// Its encoded size, which counts toward the transaction's cap.
    pub bytes: usize,
}

#[cfg(feature = "test-support")]
impl<K: Clone> Queued<K> {
    pub fn of<D: Document<Key = K>>(op: &Op<D>, bytes: usize) -> Self {
        Self {
            key: op.key().clone(),
            action: Action::of(op),
            bytes,
        }
    }
}

/// A queued transaction the new batch may be merged with.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueuedTx<K> {
    /// Its `client_seq`.
    pub seq: i64,
    /// `Intent::code`: transactions of different intents never merge.
    pub intent: u8,
    pub ops: Vec<Queued<K>>,
}

/// What to do with a new batch.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Plan {
    /// Queued transactions (a suffix of the window, oldest first) whose
    /// remaining ops move into the new transaction, ahead of the batch's.
    /// Empty: the batch becomes a transaction of its own.
    pub merged: Vec<i64>,
    /// Ops of the merged transactions to drop, as `(seq, index)`.
    pub dropped: Vec<(i64, usize)>,
    /// Which of the batch's ops to keep, by position.
    pub keep: Vec<bool>,
}

/// Plan how `batch` joins `window`: the queued, unsent transactions after
/// the last barrier, oldest first. Merges the suffix from the oldest
/// transaction sharing an object with the batch; when that would make a
/// transaction over `max_tx_bytes`, from the next one sharing an object, and
/// so on. When no merge fits, the batch stands alone. Only transactions of
/// the batch's `intent` merge with it.
pub fn plan<K: Ord + Clone>(
    window: &[QueuedTx<K>],
    batch: &[Queued<K>],
    intent: u8,
    max_tx_bytes: usize,
) -> Plan {
    let overlapping = window.iter().enumerate().filter(|(_, tx)| {
        tx.ops
            .iter()
            .any(|queued| batch.iter().any(|op| op.key == queued.key))
    });
    for (first, _) in overlapping {
        if let Some(plan) = merge(&window[first..], batch, intent, max_tx_bytes) {
            return plan;
        }
    }
    Plan {
        keep: vec![true; batch.len()],
        ..Plan::default()
    }
}

/// Merge `suffix` and `batch` into one transaction, unless it would be over
/// `max_tx_bytes`.
fn merge<K: Ord + Clone>(
    suffix: &[QueuedTx<K>],
    batch: &[Queued<K>],
    intent: u8,
    max_tx_bytes: usize,
) -> Option<Plan> {
    // Only edits merge: an undo or redo is its own transaction.
    if intent != Intent::Edit.code() || suffix.iter().any(|tx| tx.intent != intent) {
        return None;
    }
    // Every op of the merged transaction, in order.
    let sequence: Vec<(At, &Queued<K>)> = suffix
        .iter()
        .flat_map(|tx| {
            tx.ops
                .iter()
                .enumerate()
                .map(move |(index, op)| (At::Queued(tx.seq, index), op))
        })
        .chain(batch.iter().map(|op| (At::New, op)))
        .collect();
    let alive = dedupe(sequence.iter().map(|(_, op)| *op));
    let bytes: usize = sequence
        .iter()
        .zip(&alive)
        .filter(|(_, alive)| **alive)
        .map(|((_, op), _)| op.bytes)
        .sum();
    if bytes > max_tx_bytes {
        return None;
    }
    let mut plan = Plan {
        merged: suffix.iter().map(|tx| tx.seq).collect(),
        dropped: Vec::new(),
        keep: Vec::with_capacity(batch.len()),
    };
    for ((at, _), alive) in sequence.iter().zip(alive) {
        match at {
            At::New => plan.keep.push(alive),
            At::Queued(seq, index) if !alive => plan.dropped.push((*seq, *index)),
            At::Queued(..) => {}
        }
    }
    Some(plan)
}

/// Where an op of a merged transaction comes from.
enum At {
    Queued(i64, usize),
    New,
}

/// Which ops of one transaction's sequence survive coalescing.
fn dedupe<'a, K: Ord + Clone + 'a>(ops: impl Iterator<Item = &'a Queued<K>>) -> Vec<bool> {
    let ops: Vec<&Queued<K>> = ops.collect();
    let mut alive = vec![true; ops.len()];
    // Surviving positions per object, in order.
    let mut on: BTreeMap<&K, Vec<usize>> = BTreeMap::new();
    for (at, op) in ops.iter().enumerate() {
        let earlier = on.entry(&op.key).or_default();
        let mut cancelled = false;
        match &op.action {
            Action::Create => {}
            Action::Set(slot) => earlier.retain(|&was| {
                let covered = ops[was].action == Action::Set(slot.clone());
                alive[was] &= !covered;
                !covered
            }),
            Action::Replace | Action::Delete => {
                earlier.retain(|&was| {
                    let covered = matches!(ops[was].action, Action::Set(_) | Action::Replace);
                    alive[was] &= !covered;
                    !covered
                });
                if op.action == Action::Delete {
                    // What is left on the object is at most a delete and a
                    // create after it. The create goes, but not the delete
                    // unless an earlier one stands for it: someone else may
                    // have created the same id meanwhile (ids derived from
                    // content, such as a rerouted wire's bend), and the
                    // server takes a delete of what is gone as done.
                    if let Some(index) = earlier
                        .iter()
                        .position(|&was| ops[was].action == Action::Create)
                    {
                        alive[earlier.remove(index)] = false;
                        cancelled = earlier.iter().any(|&was| ops[was].action == Action::Delete);
                    }
                }
            }
        }
        if cancelled {
            alive[at] = false;
        } else {
            earlier.push(at);
        }
    }
    alive
}

/// Whether a transaction holding `op` ends the window: a container create
/// or delete.
pub fn is_barrier<D: Document>(op: &Op<D>) -> bool {
    D::container(op.key()) && !matches!(op, Op::Set { .. })
}

/// The outbox's bookkeeping in memory: the transactions it holds, in order,
/// with which of them are frozen (sent) and where the last barrier is. The
/// desktop store keeps the same state in Postgres; this is its reference.
#[cfg(feature = "test-support")]
#[derive(Clone, Debug)]
pub struct Window<D: Document> {
    txs: Vec<WindowTx<D>>,
    /// Transactions at or below this seq never merge (sent, or a barrier).
    floor: i64,
    next_seq: i64,
    max_tx_bytes: usize,
}

#[cfg(feature = "test-support")]
#[derive(Clone, Debug)]
struct WindowTx<D: Document> {
    seq: i64,
    intent: u8,
    ops: Vec<(Op<D>, usize)>,
}

#[cfg(feature = "test-support")]
impl<D: Document> Window<D> {
    pub fn new(max_tx_bytes: usize) -> Self {
        Self {
            txs: Vec::new(),
            floor: 0,
            next_seq: 1,
            max_tx_bytes,
        }
    }

    /// Queue one committed batch, each op with its encoded size. A batch
    /// over the cap on its own is not queued: returns `false`, and the
    /// outbox sends the difference instead from then on.
    pub fn push(&mut self, batch: Vec<(Op<D>, usize)>) -> bool {
        self.push_with(Intent::Edit, batch)
    }

    /// [`Self::push`] for a batch of the given intent: it never merges with
    /// a transaction of another.
    pub fn push_with(&mut self, intent: Intent, batch: Vec<(Op<D>, usize)>) -> bool {
        if batch.iter().map(|(_, bytes)| bytes).sum::<usize>() > self.max_tx_bytes {
            return false;
        }
        if batch.is_empty() {
            return true;
        }
        let start = self
            .txs
            .iter()
            .position(|tx| tx.seq > self.floor)
            .unwrap_or(self.txs.len());
        let window: Vec<QueuedTx<D::Key>> = self.txs[start..]
            .iter()
            .map(|tx| QueuedTx {
                seq: tx.seq,
                intent: tx.intent,
                ops: tx
                    .ops
                    .iter()
                    .map(|(op, bytes)| Queued::of(op, *bytes))
                    .collect(),
            })
            .collect();
        let queued: Vec<_> = batch
            .iter()
            .map(|(op, bytes)| Queued::of(op, *bytes))
            .collect();
        let plan = plan(&window, &queued, intent.code(), self.max_tx_bytes);
        let mut ops = Vec::new();
        let keep_from = self.txs.len() - plan.merged.len();
        for tx in self.txs.drain(keep_from..) {
            for (index, op) in tx.ops.into_iter().enumerate() {
                if !plan.dropped.contains(&(tx.seq, index)) {
                    ops.push(op);
                }
            }
        }
        ops.extend(
            batch
                .into_iter()
                .zip(&plan.keep)
                .filter(|(_, keep)| **keep)
                .map(|(op, _)| op),
        );
        if ops.is_empty() {
            return true;
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        if ops.iter().any(|(op, _)| is_barrier(op)) {
            self.floor = seq;
        }
        self.txs.push(WindowTx {
            seq,
            intent: intent.code(),
            ops,
        });
        true
    }

    /// Hand everything queued so far to the transport: none of it merges
    /// again.
    pub fn freeze(&mut self) {
        self.floor = self.next_seq - 1;
    }

    /// The queued transactions, oldest first, as `(seq, ops)`.
    pub fn txs(&self) -> impl Iterator<Item = (i64, Vec<&Op<D>>)> {
        self.txs
            .iter()
            .map(|tx| (tx.seq, tx.ops.iter().map(|(op, _)| op).collect()))
    }

    /// Transactions after the floor, which may still merge.
    pub fn open_txs(&self) -> impl Iterator<Item = (i64, Vec<&Op<D>>)> {
        let floor = self.floor;
        self.txs().filter(move |(seq, _)| *seq > floor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn op(key: u8, action: Action) -> Queued<u8> {
        Queued {
            key,
            action,
            bytes: 10,
        }
    }

    fn set(key: u8, slot: &str) -> Queued<u8> {
        op(key, Action::Set(slot.into()))
    }

    fn tx(seq: i64, ops: Vec<Queued<u8>>) -> QueuedTx<u8> {
        QueuedTx {
            seq,
            intent: 1,
            ops,
        }
    }

    fn tx_of(seq: i64, intent: u8, ops: Vec<Queued<u8>>) -> QueuedTx<u8> {
        QueuedTx { seq, intent, ops }
    }

    #[test]
    fn transactions_of_another_intent_never_merge() {
        let window = [tx_of(1, 1, vec![set(1, "a")])];
        let plan = plan(&window, &[set(1, "a")], 2, 1 << 20);
        assert!(plan.merged.is_empty(), "an undo stands alone");
        assert_eq!(plan.keep, vec![true]);
        let same = super::plan(&window, &[set(1, "a")], 1, 1 << 20);
        assert_eq!(same.merged, vec![1], "the same intent still merges");
    }

    #[test]
    fn two_undos_stay_two_transactions() {
        let window = [tx_of(1, 2, vec![set(1, "a")])];
        let plan = plan(&window, &[set(1, "a")], 2, 1 << 20);
        assert!(plan.merged.is_empty(), "an undo never merges with an undo");
        assert_eq!(plan.keep, vec![true]);
        let redo = super::plan(
            &[tx_of(1, 3, vec![set(1, "a")])],
            &[set(1, "a")],
            3,
            1 << 20,
        );
        assert!(redo.merged.is_empty(), "nor a redo with a redo");
    }

    #[test]
    fn a_batch_on_new_objects_stands_alone() {
        let window = [tx(1, vec![set(1, "a")])];
        let plan = plan(&window, &[set(2, "a")], 1, 1 << 20);
        assert!(plan.merged.is_empty());
        assert_eq!(plan.keep, vec![true]);
    }

    #[test]
    fn a_rewrite_merges_from_the_first_shared_object_and_drops_the_old_write() {
        let window = [
            tx(1, vec![set(9, "a")]),
            tx(2, vec![set(1, "a"), set(1, "b")]),
            tx(3, vec![set(2, "a")]),
        ];
        let plan = plan(&window, &[set(1, "a")], 1, 1 << 20);
        assert_eq!(plan.merged, vec![2, 3], "tx 1 shares nothing and stays");
        assert_eq!(plan.dropped, vec![(2, 0)], "only the covered slot goes");
        assert_eq!(plan.keep, vec![true]);
    }

    #[test]
    fn a_delete_drops_a_queued_create_but_still_travels() {
        let window = [
            tx(4, vec![op(1, Action::Create)]),
            tx(5, vec![set(1, "a"), op(1, Action::Replace)]),
        ];
        let plan = plan(&window, &[op(1, Action::Delete)], 1, 1 << 20);
        assert_eq!(plan.dropped, vec![(4, 0), (5, 0), (5, 1)]);
        assert_eq!(
            plan.keep,
            vec![true],
            "the delete travels: someone may have created the same id"
        );
    }

    #[test]
    fn a_create_delete_create_delete_keeps_only_the_first_delete() {
        let window = [tx(4, vec![op(1, Action::Create)])];
        let batch = [
            op(1, Action::Delete),
            op(1, Action::Create),
            op(1, Action::Delete),
        ];
        let plan = plan(&window, &batch, 1, 1 << 20);
        assert_eq!(plan.dropped, vec![(4, 0)]);
        assert_eq!(
            plan.keep,
            vec![true, false, false],
            "the first delete stands for both"
        );
    }

    #[test]
    fn a_queued_delete_stands_for_a_new_create_and_delete() {
        let window = [tx(1, vec![op(1, Action::Delete)])];
        let batch = [op(1, Action::Create), op(1, Action::Delete)];
        let plan = plan(&window, &batch, 1, 1 << 20);
        assert!(plan.dropped.is_empty());
        assert_eq!(plan.keep, vec![false, false], "the queued delete stands");
    }

    #[test]
    fn a_delete_before_a_recreate_survives_a_second_delete() {
        let window = [
            tx(1, vec![op(1, Action::Delete)]),
            tx(2, vec![op(1, Action::Create)]),
        ];
        let plan = plan(&window, &[op(1, Action::Delete)], 1, 1 << 20);
        assert_eq!(plan.dropped, vec![(2, 0)]);
        assert_eq!(plan.keep, vec![false], "the first delete stands for both");
    }

    #[test]
    fn a_merge_over_the_transaction_cap_is_not_made() {
        let window = [tx(1, vec![set(1, "a"), set(2, "a")])];
        let plan = plan(&window, &[set(1, "b")], 1, 25);
        assert!(plan.merged.is_empty());
        assert_eq!(plan.keep, vec![true]);
    }

    #[test]
    fn past_the_cap_a_shorter_suffix_merges() {
        let window = [
            tx(1, vec![set(1, "a"), set(2, "a"), set(3, "a")]),
            tx(2, vec![set(1, "b")]),
        ];
        // From tx 1 on the merge would hold 50 bytes; from tx 2 on, 20.
        let plan = plan(&window, &[set(1, "b"), set(4, "a")], 1, 25);
        assert_eq!(plan.merged, vec![2]);
        assert_eq!(plan.dropped, vec![(2, 0)]);
        assert_eq!(plan.keep, vec![true, true]);
    }
}
