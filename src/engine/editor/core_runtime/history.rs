//! The undo and redo of the core: one press planned by the journal around what
//! others wrote since, applied to a copy that must be accepted, and the
//! records every committed change leaves in the journal.

use std::collections::BTreeSet;
use std::sync::Arc;

use crate::core::CoreDocument;
use crate::models::undo_outcome::keys_in_order;
use crate::ops::schematic::{undo_label, SchematicKey, SchematicOp};
use crate::ops::undo::{Direction, Journal, References, SkipWhy, Skipped};
use crate::ops::{apply as apply_ops, Intent, VersionCheck};

use super::{captured, install, CoreRuntimeError, EditorCore};
use crate::engine::editor::op_capture::Recorded;
use crate::engine::editor::undo_outcome::RemovedPlaces;

/// Why [`apply_checked`] refused a plan.
enum Refused {
    /// The ops do not apply.
    NotApplied,
    /// They apply, and the result is over a resource limit.
    Limits,
    /// They apply, and this is the result that does not validate.
    Invalid(Box<CoreDocument>),
}

/// A plan applied: the new document and the inverse that undoes it, or why
/// the plan was refused.
type Applied = Result<(CoreDocument, Vec<SchematicOp>), Refused>;

/// `ops` applied to a copy of `document`, with the inverse that undoes them,
/// when the core accepts the result ([`install::refusal`]), as every other
/// apply requires. The editor's document is never over a limit (import,
/// `execute` and `install` all refuse one), so any breach here is new.
fn apply_checked(document: &CoreDocument, ops: Vec<SchematicOp>) -> Applied {
    let mut copy = document.clone();
    let applied =
        apply_ops(&mut copy, ops, VersionCheck::Skip, 0).map_err(|_| Refused::NotApplied)?;
    match install::refusal(&copy) {
        None => Ok((copy, applied.inverse)),
        Some(install::Refusal::Invalid) => Err(Refused::Invalid(Box::new(copy))),
        Some(install::Refusal::Limits) => Err(Refused::Limits),
    }
}

/// Skip `key` for `why`, unless it is already skipped.
fn skip_once(skipped: &mut Vec<Skipped<SchematicKey>>, key: &SchematicKey, why: SkipWhy) {
    if !skipped.iter().any(|item| item.key == *key) {
        skipped.push(Skipped {
            key: key.clone(),
            by: None,
            why,
        });
    }
}

/// The ops of an undo plan to skip because `candidate` (the plan applied)
/// fails on their anchors: each wire path or no-connect flag of the plan
/// that ends on a part, pin, node, port, sheet pin or bus entry `candidate`
/// lacks, and each node of the plan that only those wires end on.
fn anchored_on_removed(candidate: &CoreDocument, ops: &[SchematicOp]) -> BTreeSet<SchematicKey> {
    let touched: Vec<(SchematicKey, bool)> = ops
        .iter()
        .filter(|op| !matches!(op, SchematicOp::Delete { .. }))
        .map(|op| (op.key().clone(), false))
        .collect();
    let mut dropped: BTreeSet<SchematicKey> =
        crate::ops::repair::plan_anchor_repairs(candidate, &touched, &BTreeSet::new())
            .iter()
            .map(SchematicOp::key)
            .filter(|key| matches!(key, SchematicKey::WirePath(_) | SchematicKey::NoConnect(_)))
            .cloned()
            .collect();
    for key in install::nodes_only_on(candidate, &dropped) {
        if ops.iter().any(|op| *op.key() == key) {
            dropped.insert(key);
        }
    }
    dropped
}

/// Something a teammate wired to may be what fails validation: drop the
/// deletes of parts that something outside the plan still refers to (each
/// skipped as connected). A referrer the same plan deletes does not keep the
/// part. `true` when any op was dropped, so the plan is to be applied again.
fn keep_referenced(
    before: &CoreDocument,
    ops: &mut Vec<SchematicOp>,
    skipped: &mut Vec<Skipped<SchematicKey>>,
) -> bool {
    let deleted: Vec<&SchematicKey> = ops
        .iter()
        .filter(|op| matches!(op, SchematicOp::Delete { .. }))
        .map(SchematicOp::key)
        .collect();
    let kept: Vec<SchematicOp> = ops
        .iter()
        .filter(|op| {
            let mut referenced = false;
            if matches!(op, SchematicOp::Delete { .. }) {
                before.referrers(op.key(), &mut |referrer| {
                    referenced |= !deleted.contains(&referrer);
                });
            }
            if referenced {
                skip_once(skipped, op.key(), SkipWhy::Connected);
            }
            !referenced
        })
        .cloned()
        .collect();
    if kept.len() < ops.len() {
        *ops = kept;
        true
    } else {
        false
    }
}

/// What is left of a plan may still fail on an anchor: a wire or no-connect
/// flag of the plan ending on something a teammate removed. Skip those (and
/// the nodes only those wires end on) as changed. `true` when any op was
/// dropped, so the rest is to be tried once more.
fn drop_anchored_on_removed(
    ops: &mut Vec<SchematicOp>,
    skipped: &mut Vec<Skipped<SchematicKey>>,
    outcome: &Applied,
) -> bool {
    let dropped = match outcome {
        Err(Refused::Invalid(candidate)) => anchored_on_removed(candidate, ops),
        _ => BTreeSet::new(),
    };
    if dropped.is_empty() {
        return false;
    }
    for op in ops.iter() {
        let key = op.key();
        if dropped.contains(key) && !matches!(key, SchematicKey::Node(_)) {
            skip_once(skipped, key, SkipWhy::Changed);
        }
    }
    ops.retain(|op| !dropped.contains(op.key()));
    true
}

/// What one undo or redo press did to the core document.
#[derive(Debug, Clone)]
pub struct CoreStep {
    /// Objects whose state this press changed, in op order, each once.
    pub applied: Vec<SchematicKey>,
    pub skipped: Vec<Skipped<SchematicKey>>,
    /// The document as it was before the press (for item places).
    pub before: Arc<CoreDocument>,
}

impl EditorCore {
    /// Undo the newest step that is still mine, leaving what teammates wrote
    /// since. `None` when there is nothing to undo.
    pub fn undo(&mut self) -> Result<Option<CoreStep>, CoreRuntimeError> {
        self.step(Direction::Undo)
    }

    /// Redo the step the last undo took back, by the same rule as [`Self::undo`].
    pub fn redo(&mut self) -> Result<Option<CoreStep>, CoreRuntimeError> {
        self.step(Direction::Redo)
    }

    /// One undo or redo press: the journal plans it around what others wrote
    /// since, and the plan is applied to a copy that must validate. What a
    /// teammate made impossible (a part they wired to, a part a wire of the
    /// plan ends on) is skipped and the rest is tried again.
    fn step(&mut self, direction: Direction) -> Result<Option<CoreStep>, CoreRuntimeError> {
        if self.primary_symbol_move_owner.is_some() {
            return Err(CoreRuntimeError::PrimaryMoveActive);
        }
        // Defensive: undo/redo should never interleave with an open gesture's
        // pending stage in practice (gestures run synchronously to
        // completion), but a stale baseline captured against a document that
        // undo/redo is about to replace would corrupt the NEXT gesture's
        // undo `before` if left around — tokito#667 Phase 2. The stage is
        // dropped with its document, so an undo never plans against (or
        // captures) staged content.
        self.discard_pending_stage();
        let Some(mut plan) = self.journal.plan(direction, &self.document) else {
            return Ok(None);
        };
        let before = Arc::clone(&self.document);
        let mut skipped = std::mem::take(&mut plan.skipped);
        let mut ops = std::mem::take(&mut plan.ops);
        if ops.is_empty() {
            // Everything was skipped: the press is used up, nothing changes.
            self.journal.commit(plan, Vec::new());
            return Ok(Some(CoreStep {
                applied: Vec::new(),
                skipped,
                before,
            }));
        }
        let mut outcome = apply_checked(&before, ops.clone());
        if outcome.is_err() && keep_referenced(&before, &mut ops, &mut skipped) {
            outcome = apply_checked(&before, ops.clone());
        }
        if drop_anchored_on_removed(&mut ops, &mut skipped, &outcome) {
            outcome = if ops.is_empty() {
                Err(Refused::NotApplied)
            } else {
                apply_checked(&before, ops.clone())
            };
        }
        let why = if matches!(outcome, Err(Refused::Limits)) {
            SkipWhy::Limit
        } else {
            SkipWhy::Changed
        };
        let Ok((document, inverse)) = outcome else {
            // The plan does not fit the document as it is, or would take it
            // over a size limit: the press is used up and the document stays.
            for op in &ops {
                skip_once(&mut skipped, op.key(), why);
            }
            self.journal.commit(plan, Vec::new());
            return Ok(Some(CoreStep {
                applied: Vec::new(),
                skipped,
                before,
            }));
        };
        let applied = keys_in_order(&ops);
        self.document = Arc::new(document);
        self.journal.commit(plan, inverse);
        self.finish_history_step(match direction {
            Direction::Undo => Intent::Undo,
            Direction::Redo => Intent::Redo,
        });
        Ok(Some(CoreStep {
            applied,
            skipped,
            before,
        }))
    }

    pub fn clear_history(&mut self) {
        if let Some(owner) = self.primary_symbol_move_owner.clone() {
            self.discard_primary_symbol_move(&owner, self.pre_stage_document.is_some());
        }
        self.end_symbol_move_preview();
        self.pre_stage_document = None;
        self.journal.clear();
        self.removed.clear();
    }

    pub(crate) fn removed_places(&self) -> &RemovedPlaces {
        &self.removed
    }

    pub fn can_undo(&self) -> bool {
        self.journal.can_undo()
    }

    pub fn can_redo(&self) -> bool {
        self.journal.can_redo()
    }

    /// Number of undoable transactions on the stack — the undo-step COUNT a
    /// mutation fixture needs (`can_undo` only says whether it is nonzero).
    /// tokito#667 Phase 2 regression fix: this is what
    /// `ai_add_and_connect_is_one_undo_step_667`,
    /// `ai_placement_forcing_reroute_is_one_undo_step_667`,
    /// `rotate_after_staging_is_one_undo_step_667`, and
    /// `mirror_after_staging_is_one_undo_step_667` (input_harness.rs) count.
    pub fn undo_len(&self) -> usize {
        self.journal.undo_len()
    }

    /// Core's own conservative estimate of bytes retained by the undo/redo
    /// history (the encoded inverse ops, bounded by `JournalLimits`). Exposed
    /// for diagnostics/perf probes (board #545) — not consumed by any UI path
    /// today.
    pub fn estimated_history_bytes(&self) -> usize {
        self.journal.estimated_bytes()
    }

    /// The undo journal, for the editor's undo menu.
    pub fn journal(&self) -> &Journal<CoreDocument> {
        &self.journal
    }

    /// A new step on the undo stack.
    pub(super) fn finish_committed_edit(&mut self) {
        let Some(recorded) = self.finish_history_step(Intent::Edit) else {
            return;
        };
        let label = undo_label(&recorded.ops, &recorded.inverse, &self.document);
        self.journal.record(recorded.inverse, label);
    }

    /// A write that is not a step of its own (a save adopting fields): it
    /// folds into the newest undo step (the step is rebased onto the adopted
    /// document), so that step still undoes cleanly over it; with no step to
    /// fold into, the journal only notes it.
    pub(super) fn adopt(&mut self, recorded: Recorded) {
        match self.journal.fold_into_top(
            recorded.inverse,
            captured(&mut self.capture, &self.document).baseline(),
        ) {
            Ok(true) => {}
            Ok(false) => self.journal.note_here(&recorded.ops),
            Err(error) => {
                tracing::warn!(
                    %error,
                    "undo: the newest step does not replay under a save's adoption; \
                     the adoption is noted, not folded"
                );
                self.journal.note_here(&recorded.ops);
            }
        }
    }

    /// A save queued what it changed in the document just installed: the
    /// capture follows it without a batch, and the replica counts it as
    /// this editor's write, held by the outbox when every earlier local
    /// write is. Otherwise it stays unanswered until a later save's queue
    /// covers it, or the requeue of a marked design sends it. Recorded like
    /// any commit instead when it could not go up in order: behind, the
    /// drain's difference carries it again; with edits made during the save
    /// still undrained, they go up after the save's queue and could write
    /// over it, so it goes up again after them. Either way it folds into the
    /// newest undo step, as any save's adoption does.
    pub(super) fn note_saved_writes(&mut self) {
        let capture = captured(&mut self.capture, &self.document);
        if capture.behind() || capture.undrained().next().is_some() {
            if let Some(recorded) = self.capture_ops(Intent::Edit) {
                self.adopt(recorded);
            }
            return;
        }
        let committed = super::committed(&self.pre_stage_document, &self.document);
        let Some(recorded) = captured(&mut self.capture, committed).absorb(committed) else {
            return;
        };
        if let Some(replica) = self.replica.as_deref_mut() {
            let caught_up = replica.queued_through() == replica.clock;
            replica.note_local(&recorded.ops);
            if caught_up {
                replica.queued(replica.clock);
            }
        }
        self.adopt(recorded);
    }
}
