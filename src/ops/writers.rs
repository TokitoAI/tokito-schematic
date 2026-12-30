//! The server's undo skip: who last wrote each register.
//!
//! The owner of a document applies every tx last-writer-wins, so it keeps no
//! per-register versions. An undo or redo is different: it must not overwrite
//! what a teammate wrote after the step it reverses. [`RegWriters`] records,
//! per register, the log sequence number and the client of the last write, so
//! [`RegWriters::filter_undo`] can tell.

use crate::ops::op::{Document, Op, SlotId};
use std::collections::BTreeMap;
use uuid::Uuid;

/// One write: where it sits in the log and who made it.
#[derive(Clone, Copy, Debug)]
struct Write {
    seq: i64,
    client: Uuid,
    actor: Uuid,
}

/// The newest write of one slot, and the newest write by a client other than
/// the newest write's own: the one an undo by the newest writer must look at.
#[derive(Clone, Copy, Debug)]
struct Newest {
    newest: Write,
    newest_other: Option<Write>,
}

impl Newest {
    fn new(write: Write) -> Self {
        Self {
            newest: write,
            newest_other: None,
        }
    }

    fn record(&mut self, write: Write) {
        if write.client != self.newest.client {
            self.newest_other = Some(self.newest);
        }
        self.newest = write;
    }

    /// The newest write by a client other than `client`, if after `base_seq`.
    fn foreign(&self, client: Uuid, base_seq: i64) -> Option<Write> {
        let write = if self.newest.client == client {
            self.newest_other
        } else {
            Some(self.newest)
        };
        write.filter(|write| write.seq > base_seq)
    }

    /// Drop the records at or below `seq`; `None` when nothing is left.
    fn forget_through(mut self, seq: i64) -> Option<Self> {
        if self.newest.seq <= seq {
            return None;
        }
        if self.newest_other.is_some_and(|write| write.seq <= seq) {
            self.newest_other = None;
        }
        Some(self)
    }

    fn len(&self) -> usize {
        1 + usize::from(self.newest_other.is_some())
    }
}

/// What is known of one object's writers.
#[derive(Clone, Debug, Default)]
struct Writers {
    /// The last create, replace or delete of the whole object.
    whole: Option<Newest>,
    /// The last write of each register. A whole-object write does not clear
    /// them: a client's undo must still see a teammate's earlier write.
    slots: BTreeMap<SlotId, Newest>,
}

/// An undo op that was not applied: the object, the account that wrote over
/// it and whether that write was a whole-object write.
pub type Skipped<K> = (K, Uuid, bool);

/// What [`RegWriters::filter_undo`] decided about a batch.
pub struct Filtered<D: Document> {
    /// The ops that stay, each with its index in the batch that was sent.
    pub kept: Vec<(u32, Op<D>)>,
    /// The ops left out.
    pub skipped: Vec<Skipped<D::Key>>,
    /// Kept ops whose history was only partly known (the copy is older than
    /// the oldest recorded write).
    pub unsure: Vec<D::Key>,
}

/// Who last wrote each register, by log seq, for the owner's undo check.
#[derive(Clone, Debug)]
pub struct RegWriters<K> {
    keys: BTreeMap<K, Writers>,
    floor: i64,
}

impl<K: Ord + Clone> RegWriters<K> {
    /// Writes at or below `floor` are unknown (before the copy's snapshot).
    pub fn new(floor: i64) -> Self {
        Self {
            keys: BTreeMap::new(),
            floor,
        }
    }

    /// The seq at or below which writers are unknown.
    pub fn floor(&self) -> i64 {
        self.floor
    }

    /// Whether anyone wrote `key` after `base_seq`: the whole object, or a
    /// register whose slot is not in `ignored`. Unknown history (`base_seq`
    /// below the floor) counts as written.
    pub fn written_since(&self, key: &K, base_seq: i64, ignored: &[&str]) -> bool {
        if base_seq < self.floor {
            return true;
        }
        let Some(writers) = self.keys.get(key) else {
            return false;
        };
        writers
            .slots
            .iter()
            .filter(|((name, _), _)| !ignored.contains(name))
            .map(|(_, slot)| slot)
            .chain(&writers.whole)
            .any(|write| write.newest.seq > base_seq)
    }

    /// Raise the floor to `seq` and drop the records at or below it: the
    /// history a copy can still ask about starts after the oldest copy.
    pub fn forget_through(&mut self, seq: i64) {
        self.floor = self.floor.max(seq);
        self.keys.retain(|_, writers| {
            writers.whole = writers.whole.and_then(|whole| whole.forget_through(seq));
            writers
                .slots
                .retain(|_, slot| match slot.forget_through(seq) {
                    Some(kept) => {
                        *slot = kept;
                        true
                    }
                    None => false,
                });
            writers.whole.is_some() || !writers.slots.is_empty()
        });
    }

    /// Record the writer of each op of one committed tx. Per slot and for the
    /// whole object it keeps the newest write and the newest by another
    /// client; a whole-object write clears nothing.
    pub fn record<D: Document<Key = K>>(
        &mut self,
        ops: &[Op<D>],
        seq: i64,
        client: Uuid,
        actor: Uuid,
    ) {
        let write = Write { seq, client, actor };
        for op in ops {
            let writers = self.keys.entry(op.key().clone()).or_default();
            let entry = match op {
                Op::Put { .. } | Op::Delete { .. } => &mut writers.whole,
                Op::Set { reg, .. } => match writers.slots.entry(D::reg_slot(reg).id()) {
                    std::collections::btree_map::Entry::Occupied(found) => {
                        found.into_mut().record(write);
                        continue;
                    }
                    std::collections::btree_map::Entry::Vacant(vacant) => {
                        vacant.insert(Newest::new(write));
                        continue;
                    }
                },
            };
            match entry {
                Some(newest) => newest.record(write),
                None => *entry = Some(Newest::new(write)),
            }
        }
    }

    /// The ops of an undo or redo by `client`, made on a copy at `base_seq`:
    /// an op is kept unless another client wrote its register (or the whole
    /// object) after `base_seq`. A skipped op is reported as the object, the
    /// account that wrote over it and whether that write was a whole-object
    /// write. A whole-object op (put, delete) conflicts with a foreign write
    /// of any register of the object. An op whose key does not give way
    /// ([`Document::undo_gives_way`]) is kept whoever wrote it.
    ///
    /// Unknown history (`base_seq` below the floor, so the writers in between
    /// were never recorded) keeps the op: an undo that silently does nothing
    /// is worse than one that may overwrite a teammate's change.
    ///
    /// Each kept op comes with its index in `ops`. When `base_seq` is below
    /// the floor the kept ops are also listed as `unsure`: their history was
    /// not fully known.
    pub fn filter_undo<D: Document<Key = K>>(
        &self,
        ops: Vec<Op<D>>,
        base_seq: i64,
        client: Uuid,
    ) -> Filtered<D> {
        let mut kept = Vec::with_capacity(ops.len());
        let mut skipped = Vec::new();
        for (index, op) in ops.into_iter().enumerate() {
            let foreign = if D::undo_gives_way(op.key()) {
                self.foreign_write(&op, base_seq, client)
            } else {
                None
            };
            match foreign {
                Some((write, whole)) => skipped.push((op.key().clone(), write.actor, whole)),
                None => kept.push((
                    u32::try_from(index).expect("a batch has fewer than 2^32 ops"),
                    op,
                )),
            }
        }
        let unsure = if base_seq < self.floor {
            kept.iter().map(|(_, op)| op.key().clone()).collect()
        } else {
            Vec::new()
        };
        Filtered {
            kept,
            skipped,
            unsure,
        }
    }

    /// The newest write another client made to what `op` writes, after
    /// `base_seq`, and whether it was a whole-object write.
    fn foreign_write<D: Document<Key = K>>(
        &self,
        op: &Op<D>,
        base_seq: i64,
        client: Uuid,
    ) -> Option<(Write, bool)> {
        let writers = self.keys.get(op.key())?;
        let whole = writers
            .whole
            .and_then(|whole| whole.foreign(client, base_seq))
            .map(|write| (write, true));
        let slot = match op {
            Op::Set { reg, .. } => {
                let slot = D::reg_slot(reg);
                writers
                    .slots
                    .get(&(slot.name, slot.entry.map(String::from)))
                    .and_then(|slot| slot.foreign(client, base_seq))
                    .map(|write| (write, false))
            }
            Op::Put { .. } | Op::Delete { .. } => writers
                .slots
                .values()
                .filter_map(|slot| slot.foreign(client, base_seq))
                .max_by_key(|write| write.seq)
                .map(|write| (write, false)),
        };
        [whole, slot]
            .into_iter()
            .flatten()
            .max_by_key(|(write, _)| write.seq)
    }

    /// How many write records are held.
    pub fn len(&self) -> usize {
        self.keys
            .values()
            .map(|writers| {
                writers.whole.map_or(0, |whole| whole.len())
                    + writers.slots.values().map(Newest::len).sum::<usize>()
            })
            .sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
