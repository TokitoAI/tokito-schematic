//! Undo and redo presses on the editor, and what they leave to report.

use super::core_runtime::{CoreStep, EditorCore};
use super::state::SchematicEditor;
use super::undo_outcome::{outcome_of, pad_points, projected_bounds, Skip, UndoLabel, UndoOutcome};
use crate::ops::undo::Direction;

impl SchematicEditor {
    /// One undo press. `None` when there is nothing to undo; `Some` for any
    /// press, even a fully kept one that changed nothing.
    pub fn undo(&mut self) -> Option<UndoOutcome> {
        self.cancel_primary_symbol_drag();
        self.pending_edit_snapshot = None;
        let step = self.core.undo().ok()??;
        self.finish_history_press(step)
    }

    pub fn redo(&mut self) -> Option<UndoOutcome> {
        self.cancel_primary_symbol_drag();
        self.pending_edit_snapshot = None;
        let step = self.core.redo().ok()??;
        self.finish_history_press(step)
    }

    fn finish_history_press(&mut self, step: CoreStep) -> Option<UndoOutcome> {
        let bounds = projected_bounds(self, &step.applied);
        if !step.applied.is_empty() {
            let selection = self.selection_by_ids();
            self.restore_projection_from_core();
            self.restore_selection_by_ids(selection);
        }
        let mut outcome = outcome_of(
            &step,
            self.core.document(),
            self,
            self.core.removed_places(),
        );
        pad_points(&mut outcome, &bounds);
        Some(outcome)
    }

    pub fn peek_undo_label(&self) -> Option<UndoLabel> {
        self.core.journal().peek_label(Direction::Undo).cloned()
    }

    pub fn peek_redo_label(&self) -> Option<UndoLabel> {
        self.core.journal().peek_label(Direction::Redo).cloned()
    }

    pub fn can_undo(&self) -> bool {
        self.core.can_undo()
    }

    pub fn can_redo(&self) -> bool {
        self.core.can_redo()
    }

    /// Changes whenever the undo or redo stack does, so a menu can tell its
    /// labels went stale.
    pub fn history_epoch(&self) -> u64 {
        self.history_epoch_base + self.core.journal().epoch()
    }

    /// Swaps in a new core; `history_epoch` keeps rising across the swap.
    pub(super) fn replace_core(&mut self, core: EditorCore) {
        self.history_epoch_base = self.history_epoch() + 1;
        self.core = core;
    }

    /// Late word on an undo press, drained by the canvas: items the
    /// server kept, and (`SkipWhy::Unsure`) items it applied that a teammate may have written.
    pub fn take_undo_corrections(&mut self) -> Vec<Skip> {
        std::mem::take(&mut self.undo_corrections)
    }
}
