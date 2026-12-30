//! A teammate's writes landing in an editor that has no server, for tests.

use super::state::SchematicEditor;
use uuid::Uuid;

#[cfg(test)]
impl super::core_runtime::EditorCore {
    /// The op batches [`Self::take_captured_edits`] takes, without what made
    /// each, for tests that read the ops.
    pub(crate) fn captured_ops(&mut self) -> Vec<Vec<crate::ops::schematic::SchematicOp>> {
        self.take_captured_edits()
            .into_iter()
            .map(|(_, ops)| ops)
            .collect()
    }
}

impl SchematicEditor {
    /// A teammate's write landing, for tests that have no server: the ops
    /// are applied to the core document and noted in the undo journal as
    /// written by `by`.
    pub fn land_remote_for_test(
        &mut self,
        ops: Vec<crate::ops::schematic::SchematicOp>,
        by: Uuid,
    ) -> super::live_replica::Landed {
        let landed = self.core.land_remote_for_test(ops, by);
        self.restore_projection_from_core();
        landed
    }

    /// A teammate `by` deleting the part `key` (with its dependent wires), for
    /// tests that have no server: the delete is built by the editor's own
    /// delete on a scratch copy, confirmed at the next seq as someone else's
    /// transaction (as a catch-up does), and landed through the normal landing
    /// ([`Self::begin_remote_landing`] and [`Self::finish_remote_landing`]),
    /// which ends a gesture holding the part. The core must keep a confirmed
    /// copy (`core.start_replica`). Returns true once the delete has landed.
    #[doc(hidden)]
    pub fn land_remote_delete_for_test(
        &mut self,
        key: &crate::ops::schematic::SchematicKey,
        by: Uuid,
    ) -> bool {
        self.land_remote_deletes_for_test(std::slice::from_ref(key), by)
    }

    /// A teammate `by` deleting every part in `keys` in ONE transaction, landed
    /// as [`Self::land_remote_delete_for_test`] does. Only `Symbol` keys are
    /// accepted; any other key gives false. Returns true once every key is gone.
    #[doc(hidden)]
    pub fn land_remote_deletes_for_test(
        &mut self,
        keys: &[crate::ops::schematic::SchematicKey],
        by: Uuid,
    ) -> bool {
        let mut uids = Vec::new();
        for key in keys {
            let crate::ops::schematic::SchematicKey::Symbol(symbol) = key else {
                return false;
            };
            uids.push(symbol.into_uuid());
        }
        if uids.is_empty() {
            return false;
        }
        let Some(seq) = self.core.replica().map(|replica| replica.seq() + 1) else {
            return false;
        };
        // The delete a teammate's editor would make, on a copy of this one
        // with its input ended.
        let mut scratch = self.clone();
        scratch.cancel_primary_symbol_drag();
        scratch.core.discard_pending_stage();
        scratch.pending_edit_snapshot = None;
        scratch.restore_projection_from_core();
        let base = scratch.core.document().clone();
        scratch.clear_selection();
        scratch.selected_sym = uids.first().copied();
        scratch.selected_syms.extend(uids.iter().copied());
        if !scratch.delete_selected() || !scratch.commit_projection() {
            return false;
        }
        let ops = crate::ops::diff(&base, scratch.core.document(), &crate::ops::Revs::new());
        if ops.is_empty()
            || self
                .core
                .apply_confirmed(crate::services::live_docs::Confirm {
                    seq,
                    mine: false,
                    actor: Some(by),
                    sent: None,
                    notes: None,
                    ops,
                })
                .is_err()
        {
            return false;
        }
        // As the connection does after every teammate confirm. This editor
        // has no outbox; mark 0 keeps every local write marked, the
        // strictest choice: a landing can only be held back more than in
        // the app, never less.
        self.core.rebase(&[], 0);
        for _ in 0..8 {
            if let Some(landing) = self.begin_remote_landing() {
                let mut prepared = landing.prepare();
                self.finish_remote_landing(&mut prepared);
            }
            if keys
                .iter()
                .all(|key| !crate::ops::Document::contains(self.core.document(), key))
            {
                return true;
            }
        }
        false
    }
}
