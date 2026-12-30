//! The owner's commit pipeline for one schematic tx (cloud sync T3.4/T3.5): the
//! P3 rules in the order the plan fixes, then the validation and limit checks
//! of tokito-api's `Confirmed::check`. The server's owner
//! (`companion::live::confirmed`), the desktop's fake server and the engine's
//! test server run it.
//!
//! The steps of [`SchematicPipeline::commit`]:
//!
//! 0. An empty tx is applied as is and recorded nowhere.
//! 1. Undo or redo only: skip what a teammate wrote since (`filter_undo`).
//! 2. Drop ops on objects a teammate deleted (`drop_on_deleted`).
//! 3. Renumber colliding creates (`renumber_creates`).
//! 4. Refuse a taken net name or reference (`name_taken`, `reference_taken`).
//! 5. Remember the validation errors and limit state the document had.
//! 6. Apply last-writer-wins to a copy; an error is a refusal.
//! 7. Free dangling anchors (`plan_anchor_repairs`) on the copy.
//! 8. Refuse errors the tx added to `validate()`.
//! 9. Refuse a new resource-limit breach.
//! 10. Commit: keep the copy, bury and unbury tombstones, record the writers.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::core::{CoreDocument, ResourceLimits};
use uuid::Uuid;

use crate::ops::repair::{
    deleted_sheets, drop_on_deleted, name_taken, plan_anchor_repairs, reference_taken,
    renumber_creates, Kept, Notes, Taken, Tombstones,
};
use crate::ops::schematic::{SchematicKey, SchematicOp, SchematicValue};
use crate::ops::writers::RegWriters;
use crate::ops::{apply, ApplyError, Document, Intent, Refusal, Revs, VersionCheck};

/// Who sent a transaction and what it was made on.
#[derive(Clone, Copy, Debug)]
pub struct Author {
    pub client_id: Uuid,
    /// The account the client is signed in as.
    pub actor: Uuid,
    pub base_seq: i64,
    pub intent: Intent,
}

/// What the pipeline stored for one transaction.
#[derive(Clone, Debug)]
pub struct Committed {
    /// The ops that went in: the kept ones, then the repair ops.
    pub stored: Vec<SchematicOp>,
    pub notes: Option<Notes>,
}

/// What a document was before a tx: the validation errors it already had and
/// whether it already broke the resource limits. A tx is refused only for what
/// it adds.
pub struct Baseline {
    errors: Vec<String>,
    over_limits: bool,
}

impl Baseline {
    pub fn of(doc: &CoreDocument, limits: ResourceLimits) -> Self {
        Self {
            errors: doc.validate().iter().map(ToString::to_string).collect(),
            over_limits: doc.check_resource_limits(limits).is_err(),
        }
    }

    /// The refusal text (`invariant: ...` or `limit: ...`) for `trial`, the
    /// document after the tx, or `None` when it adds no error and no new
    /// resource-limit breach.
    pub fn refusal(&self, trial: &CoreDocument, limits: ResourceLimits) -> Option<String> {
        let fresh: Vec<String> = trial
            .validate()
            .iter()
            .map(ToString::to_string)
            .filter(|error| !self.errors.contains(error))
            .collect();
        if let Some(first) = fresh.first() {
            return Some(if fresh.len() > 1 {
                format!("invariant: {first} (and {} more)", fresh.len() - 1)
            } else {
                format!("invariant: {first}")
            });
        }
        if !self.over_limits {
            if let Err(error) = trial.check_resource_limits(limits) {
                return Some(format!("limit: {error}"));
            }
        }
        None
    }
}

/// The oldest tombstones go first past this many.
pub const GRAVES: usize = 4_096;

/// The owner's state for one schematic: who wrote what, and the tombstones.
pub struct SchematicPipeline {
    writers: RegWriters<SchematicKey>,
    graves: BTreeMap<SchematicKey, (SchematicValue, Uuid)>,
    order: VecDeque<SchematicKey>,
    limits: ResourceLimits,
}

struct Graves<'a>(&'a BTreeMap<SchematicKey, (SchematicValue, Uuid)>);

impl Tombstones for Graves<'_> {
    fn last(&self, key: &SchematicKey) -> Option<(&SchematicValue, Option<Uuid>)> {
        self.0.get(key).map(|(value, by)| (value, Some(*by)))
    }
}

/// An apply error as the owner's refusal text (tokito-api `confirmed.rs` `refused`).
pub fn apply_refusal<K: std::fmt::Debug>(error: &ApplyError<K>) -> String {
    match error {
        ApplyError::Stale { index, .. } => {
            format!("stale: op {index}: written over a newer version")
        }
        ApplyError::Refused { index, reason, .. } => match reason {
            Refusal::Missing | Refusal::Exists | Refusal::MissingSheet | Refusal::SheetNotEmpty => {
                format!("stale: op {index}: {reason}")
            }
            Refusal::WrongRegister
            | Refusal::WrongValue
            | Refusal::IdMismatch
            | Refusal::Singleton
            | Refusal::InvalidValue => format!("invariant: op {index}: {reason}"),
        },
    }
}

impl SchematicPipeline {
    pub fn new() -> Self {
        Self::with_limits(ResourceLimits::PRODUCTION)
    }

    pub fn with_limits(limits: ResourceLimits) -> Self {
        Self {
            writers: RegWriters::new(0),
            graves: BTreeMap::new(),
            order: VecDeque::new(),
            limits,
        }
    }

    fn bury(&mut self, key: SchematicKey, value: SchematicValue, by: Uuid) {
        self.order.retain(|have| *have != key);
        self.order.push_back(key.clone());
        self.graves.insert(key, (value, by));
        while self.order.len() > GRAVES {
            if let Some(oldest) = self.order.pop_front() {
                self.graves.remove(&oldest);
            }
        }
    }

    fn unbury(&mut self, key: &SchematicKey) {
        if self.graves.remove(key).is_some() {
            self.order.retain(|have| have != key);
        }
    }

    /// Run the pipeline on `doc` as the commit at `seq`. On `Err(reason)` the
    /// transaction is refused and `doc` is as it was.
    pub fn commit(
        &mut self,
        doc: &mut CoreDocument,
        ops: Vec<SchematicOp>,
        from: Author,
        seq: i64,
    ) -> Result<Committed, String> {
        if ops.is_empty() {
            return Ok(Committed {
                stored: Vec::new(),
                notes: None,
            });
        }
        let mut notes = Notes::default();
        let indexed: Vec<(u32, SchematicOp)> = if from.intent == Intent::Edit {
            (0u32..).zip(ops).collect()
        } else {
            let filtered = self.writers.filter_undo(ops, from.base_seq, from.client_id);
            let mut noted = BTreeSet::new();
            for (key, actor, _whole) in filtered.skipped {
                // One note per object, from its first skipped op.
                if !noted.insert(key.clone()) {
                    continue;
                }
                notes.kept.push(Kept {
                    removed: !doc.contains(&key),
                    key,
                    by: Some(actor),
                });
            }
            notes.unsure = filtered.unsure;
            filtered.kept
        };
        let (mut kept, dropped) = drop_on_deleted(doc, &indexed, &Graves(&self.graves));
        notes.dropped = dropped;
        notes.renumbered = renumber_creates(doc, &mut kept);
        if let Some(Taken::Net { net, typed }) = name_taken(doc, &kept) {
            return Err(format!("name_taken: {} {typed}", net.into_uuid()));
        }
        if let Some(Taken::Reference { symbol, typed }) = reference_taken(doc, &kept) {
            return Err(format!("name_taken: {} {typed}", symbol.into_uuid()));
        }
        let baseline = Baseline::of(doc, self.limits);
        let mut trial = doc.clone();
        let revs = Revs::new();
        let applied = apply(
            &mut trial,
            kept.clone(),
            VersionCheck::LastWriterWins(&revs),
            0,
        )
        .map_err(|error| apply_refusal(&error))?;
        let repairs =
            plan_anchor_repairs(&trial, &applied.touched, &deleted_sheets(&applied.inverse));
        let repaired = if repairs.is_empty() {
            Vec::new()
        } else {
            apply(&mut trial, repairs.clone(), VersionCheck::Skip, 0)
                .map_err(|error| format!("invariant: {error}"))?
                .inverse
        };
        if let Some(refusal) = baseline.refusal(&trial, self.limits) {
            return Err(refusal);
        }
        *doc = trial;

        let mut stored = kept;
        stored.extend(repairs);
        // What the client's ops removed and what the repairs removed.
        let removed: BTreeMap<SchematicKey, SchematicValue> = applied
            .inverse
            .into_iter()
            .chain(repaired)
            .filter_map(|op| match op {
                SchematicOp::Put {
                    key,
                    value,
                    base_rev: None,
                } => Some((key, value)),
                _ => None,
            })
            .collect();
        for op in &stored {
            match op {
                SchematicOp::Delete { key, .. } => {
                    if let Some(value) = removed.get(key) {
                        self.bury(key.clone(), value.clone(), from.actor);
                    }
                }
                SchematicOp::Put {
                    key,
                    base_rev: None,
                    ..
                } => self.unbury(key),
                _ => {}
            }
        }
        self.writers
            .record(&stored, seq, from.client_id, from.actor);
        Ok(Committed {
            stored,
            notes: Some(notes).filter(|notes| !notes.is_empty()),
        })
    }

    /// The log is pruned through `seq`: history at or below it is forgotten.
    pub fn forget_through(&mut self, seq: i64) {
        self.writers.forget_through(seq);
    }
}

impl Default for SchematicPipeline {
    fn default() -> Self {
        Self::new()
    }
}
