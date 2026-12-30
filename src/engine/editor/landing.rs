//! Landing the account's committed changes in the open editor (cloud sync
//! T2.5): the off-frame preparation and the in-frame swap.

use crate::layout::canvas::snap_world_pos;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

use super::core_runtime::EditorCore;
use super::live_replica::canvas_ids_on;
use super::state::{SchematicEditor, UnplacedTerminal};

/// A landing of the account's changes, to prepare off the frame
/// ([`SchematicEditor::begin_remote_landing`]).
pub struct RemoteLanding {
    core: super::core_runtime::LandingJob,
    active_sheet_id: String,
    unplaced_terminals: Vec<UnplacedTerminal>,
}

impl RemoteLanding {
    /// Merge, validate and rebuild the connectivity off the frame, and when
    /// the active sheet shows the change, re-project it there too, through
    /// the same [`SchematicEditor::restore_projection_from_core`] a local
    /// commit runs, on an editor of its own.
    pub fn prepare(self) -> PreparedRemoteLanding {
        let RemoteLanding {
            core,
            active_sheet_id,
            unplaced_terminals,
        } = self;
        let mut core = core.prepare();
        let shows = core
            .landed()
            .is_some_and(|landed| landed.shows_on(&active_sheet_id));
        let projection = shows
            .then(|| core.take_landed_core())
            .flatten()
            .map(|landed_core| {
                let mut projection = Box::new(SchematicEditor::projecting(
                    landed_core,
                    active_sheet_id.clone(),
                    unplaced_terminals.clone(),
                ));
                core.restore_landed_core(std::mem::take(&mut projection.core));
                projection
            });
        PreparedRemoteLanding {
            core,
            active_sheet_id,
            unplaced_terminals,
            projection,
        }
    }
}

/// A landing [`RemoteLanding::prepare`] made, for
/// [`SchematicEditor::finish_remote_landing`].
pub struct PreparedRemoteLanding {
    core: super::core_runtime::PreparedLanding,
    active_sheet_id: String,
    unplaced_terminals: Vec<UnplacedTerminal>,
    /// The active sheet re-projected from the landed document.
    projection: Option<Box<SchematicEditor>>,
}

#[cfg(test)]
impl PreparedRemoteLanding {
    /// Whether it landed and holds the document and canvas it replaced.
    pub(crate) fn holds_what_it_replaced(&self) -> bool {
        self.core.holds_what_it_replaced() && self.projection.is_some()
    }
}

/// Every ID-keyed selection, kept across a remote change's re-projection
/// (cloud sync T2.5): someone else's edit never changes what you picked.
pub(super) struct SelectionByIds {
    sets: [HashSet<Uuid>; 11],
    primaries: [Option<Uuid>; 11],
}

impl SchematicEditor {
    /// Start landing the account's committed changes waiting in the core
    /// (cloud sync T2.5). The work happens in [`RemoteLanding::prepare`],
    /// off the frame; [`Self::finish_remote_landing`] puts it in place. Only
    /// what the landing reads is taken here, without copying the document.
    ///
    /// While input owns the projection (a gesture, a wire or bus chain, a
    /// marquee, an edit not yet committed) the changes wait, unless one
    /// deletes an object the gesture holds: then the gesture ends first,
    /// cleanly, and the landing starts.
    pub fn begin_remote_landing(&mut self) -> Option<RemoteLanding> {
        self.landing_selection = None;
        if !self.core.remote_waiting() {
            return None;
        }
        // Before the way is cleared: ending a gesture re-projects, which
        // clears the selection.
        let must_wait = self.remote_changes_must_wait();
        let selected = self.selected_unheld_ids();
        if !self.clear_way_for_landing(None) {
            return None;
        }
        self.landing_selection = must_wait.then_some(selected);
        Some(RemoteLanding {
            core: self.core.begin_landing()?,
            active_sheet_id: self.active_sheet_id.clone(),
            unplaced_terminals: self.unplaced_terminals.clone(),
        })
    }

    /// Put a landing [`RemoteLanding::prepare`] made in place, in swaps:
    /// the viewport, tool, active sheet, undo history and the selection of
    /// objects that still exist are kept. A landing that is out of date
    /// (the document, the active sheet or the local writes changed since it
    /// began) or that arrives under input changes nothing; the changes stay
    /// waiting for the next one. Input that took hold of an object the
    /// landing deletes ends first, as at the start. Once it lands,
    /// `prepared` holds what it replaced, the whole previous document and
    /// projection; drop it off the frame either way. Returns what changed;
    /// `None` when nothing landed.
    pub fn finish_remote_landing(
        &mut self,
        prepared: &mut PreparedRemoteLanding,
    ) -> Option<super::live_replica::Landed> {
        // Before the way is cleared: ending a gesture re-projects, which
        // clears the selection, and a selected object the landing deletes
        // alongside a held one would get no notice.
        let at_begin = self.landing_selection.take().unwrap_or_default();
        let removed = self.selected_the_landing_deletes(prepared, at_begin);
        if !self.clear_way_for_landing(Some(prepared))
            || self.active_sheet_id != prepared.active_sheet_id
            || self.unplaced_terminals != prepared.unplaced_terminals
        {
            return None;
        }
        let landed = self.core.finish_landing(&mut prepared.core)?;
        if let Some(projection) = prepared.projection.as_deref_mut() {
            let selection = self.selection_by_ids();
            self.swap_projection(projection);
            self.restore_selection_by_ids(selection);
        }
        for (key, item) in removed {
            if !crate::ops::Document::contains(self.core.document(), &key) {
                if let Some(at) = self.noted_removals.iter().position(|k| *k == key) {
                    // The account's note said so already, with Put it back.
                    self.noted_removals.remove(at);
                    continue;
                }
                let by = landed.by.get(&key).copied();
                self.repair_events
                    .push(super::repairs::RepairEvent::Removed { item, by });
            }
        }
        self.noted_removals
            .retain(|k| crate::ops::Document::contains(self.core.document(), k));
        Some(landed)
    }

    /// A new editor showing `active_sheet_id` of `core`, re-projected as a
    /// local commit re-projects; `unplaced_terminals` are the faults the
    /// placer left, which the re-projection retires once wired.
    fn projecting(
        core: EditorCore,
        active_sheet_id: String,
        unplaced_terminals: Vec<UnplacedTerminal>,
    ) -> Self {
        let mut editor = SchematicEditor {
            core,
            active_sheet_id,
            unplaced_terminals,
            ..SchematicEditor::default()
        };
        editor.restore_projection_from_core();
        editor
    }

    /// Whether the canvas is the core's, as a re-projection leaves it.
    #[cfg(test)]
    pub(crate) fn projection_matches_core(&self) -> bool {
        self.sheets == self.core_synced_sheets
            && self
                .core_synced_snapshot
                .as_ref()
                .is_some_and(|synced| synced.content_eq(&self.snapshot()))
    }

    /// Whether nothing holds remote changes back: no input owns the
    /// projection, or the input that does held an object the account
    /// deleted, and has been ended for it. Finishing `prepared`, only for a
    /// delete that landing carries: a newer one ends it at its own landing.
    fn clear_way_for_landing(&mut self, prepared: Option<&PreparedRemoteLanding>) -> bool {
        if !self.remote_changes_must_wait() {
            return true;
        }
        let held = self.held_object_ids();
        if !self.core.remotely_deleted(&held) {
            return false;
        }
        if let Some(prepared) = prepared {
            let carried = prepared.core.landed().is_some_and(|landed| {
                self.landed_canvas_ids(landed)
                    .iter()
                    .any(|(id, _)| held.contains(id))
            });
            if !carried {
                return false;
            }
        }
        self.end_interaction_for_remote_delete(prepared.and_then(|p| p.core.landed()));
        !self.remote_changes_must_wait()
    }

    /// Swap in everything [`Self::restore_projection_from_core`] writes
    /// from `other`, an editor that just ran it on the core this one now
    /// holds; `other` keeps what it replaced.
    pub(super) fn swap_projection(&mut self, other: &mut SchematicEditor) {
        use std::mem::swap;
        // As a re-projection does: no gesture survives it.
        self.invalidate_symbol_move_preview();
        self.symbol_gesture_before = None;
        swap(&mut self.active_sheet_id, &mut other.active_sheet_id);
        swap(&mut self.sheets, &mut other.sheets);
        swap(&mut self.symbols, &mut other.symbols);
        swap(&mut self.wire_segments, &mut other.wire_segments);
        swap(&mut self.net_labels, &mut other.net_labels);
        swap(&mut self.junctions, &mut other.junctions);
        swap(&mut self.no_connects, &mut other.no_connects);
        swap(&mut self.power_symbols, &mut other.power_symbols);
        swap(&mut self.text_items, &mut other.text_items);
        swap(&mut self.bus_paths, &mut other.bus_paths);
        swap(&mut self.bus_entries, &mut other.bus_entries);
        swap(&mut self.sheet_symbols, &mut other.sheet_symbols);
        swap(&mut self.hier_ports, &mut other.hier_ports);
        swap(&mut self.erc_markers, &mut other.erc_markers);
        swap(
            &mut self.connectivity_pin_net,
            &mut other.connectivity_pin_net,
        );
        swap(
            &mut self.connectivity_net_names,
            &mut other.connectivity_net_names,
        );
        swap(&mut self.unplaced_terminals, &mut other.unplaced_terminals);
        swap(
            &mut self.core_synced_snapshot,
            &mut other.core_synced_snapshot,
        );
        swap(&mut self.core_synced_sheets, &mut other.core_synced_sheets);
        // Appended, as a re-projection here would append them.
        for warning in other.generated_warnings.drain(..) {
            if !self.generated_warnings.contains(&warning) {
                self.generated_warnings.push(warning);
            }
        }
        self.clear_selection();
    }

    /// The selected objects `prepared` changes that no gesture holds, with
    /// what the canvas shows of each now: the ones a landing may delete.
    fn selected_the_landing_deletes(
        &self,
        prepared: &PreparedRemoteLanding,
        at_begin: HashSet<Uuid>,
    ) -> Vec<(
        crate::ops::schematic::SchematicKey,
        super::undo_outcome::ItemRef,
    )> {
        let Some(landed) = prepared.core.landed() else {
            return Vec::new();
        };
        // What was selected when the landing began, and what is now (a
        // gesture may have started since).
        let mut selected = self.selected_unheld_ids();
        let held = self.held_object_ids();
        selected.extend(at_begin.into_iter().filter(|id| !held.contains(id)));
        let mut removed = Vec::new();
        for key in &landed.changed {
            let ids: Vec<Uuid> = self
                .core
                .document()
                .sheets
                .values()
                .flat_map(|sheet| canvas_ids_on(sheet, key))
                .collect();
            if !ids.iter().any(|id| selected.contains(id)) {
                continue;
            }
            if let Some(item) = super::undo_outcome::item_ref(self.core.document(), key, Some(self))
            {
                removed.push((key.clone(), item));
            }
        }
        removed
    }

    /// The canvas objects `landed` changed, on any sheet: symbols, wire
    /// segments (by edge), labels and the other annotations. What the canvas
    /// marks once (on another sheet, when it is next shown), each with who
    /// changed it, when known.
    pub fn landed_canvas_ids(
        &self,
        landed: &super::live_replica::Landed,
    ) -> Vec<(Uuid, Option<Uuid>)> {
        let mut ids = Vec::new();
        for sheet in self.core.document().sheets.values() {
            for key in &landed.changed {
                let by = landed.by.get(key).copied();
                ids.extend(canvas_ids_on(sheet, key).into_iter().map(|id| (id, by)));
            }
        }
        ids
    }

    pub(super) fn selection_by_ids(&self) -> SelectionByIds {
        SelectionByIds {
            sets: [
                self.selected_syms.clone(),
                self.selected_segments.clone(),
                self.selected_net_labels.clone(),
                self.selected_junctions.clone(),
                self.selected_no_connects.clone(),
                self.selected_power_symbols.clone(),
                self.selected_text_items.clone(),
                self.selected_bus_paths.clone(),
                self.selected_bus_entries.clone(),
                self.selected_sheet_symbols.clone(),
                self.selected_hier_ports.clone(),
            ],
            primaries: [
                self.selected_sym,
                self.selected_segment,
                self.selected_net_label,
                self.selected_junction,
                self.selected_no_connect,
                self.selected_power_symbol,
                self.selected_text_item,
                self.selected_bus_path,
                self.selected_bus_entry,
                self.selected_sheet_symbol,
                self.selected_hier_port,
            ],
        }
    }

    /// Put back a [`SelectionByIds`], keeping only what is still on the
    /// active sheet. ERC marker picks are positions in a list the change
    /// re-derives, so they are not kept.
    pub(super) fn restore_selection_by_ids(&mut self, selection: SelectionByIds) {
        let SelectionByIds { sets, primaries } = selection;
        let [syms, segments, labels, junctions, no_connects, powers, texts, bus_paths, bus_entries, sheet_symbols, hier_ports] =
            sets;
        let [sym, segment, label, junction, no_connect, power, text, bus_path, bus_entry, sheet_symbol, hier_port] =
            primaries;
        (self.selected_syms, self.selected_sym) = (syms, sym);
        (self.selected_segments, self.selected_segment) = (segments, segment);
        (self.selected_net_labels, self.selected_net_label) = (labels, label);
        (self.selected_junctions, self.selected_junction) = (junctions, junction);
        (self.selected_no_connects, self.selected_no_connect) = (no_connects, no_connect);
        (self.selected_power_symbols, self.selected_power_symbol) = (powers, power);
        (self.selected_text_items, self.selected_text_item) = (texts, text);
        (self.selected_bus_paths, self.selected_bus_path) = (bus_paths, bus_path);
        (self.selected_bus_entries, self.selected_bus_entry) = (bus_entries, bus_entry);
        (self.selected_sheet_symbols, self.selected_sheet_symbol) = (sheet_symbols, sheet_symbol);
        (self.selected_hier_ports, self.selected_hier_port) = (hier_ports, hier_port);
        self.prune_selection();
    }

    fn remote_changes_must_wait(&self) -> bool {
        self.interaction_in_progress()
            || self.pending_edit_snapshot.is_some()
            || self.primary_symbol_drag.is_some()
            || self.core.has_pending_stage()
            // Sheet names, title blocks and page sizes the sheet manager
            // edited are committed with the next save.
            || self.sheets != self.core_synced_sheets
    }

    /// The selected objects no gesture holds.
    fn selected_unheld_ids(&self) -> HashSet<Uuid> {
        let held = self.held_object_ids();
        let selection = self.selection_by_ids();
        selection
            .sets
            .iter()
            .flatten()
            .chain(selection.primaries.iter().flatten())
            .copied()
            .filter(|id| !held.contains(id))
            .collect()
    }

    /// The objects a gesture works on: what it moves, and, for an edit not
    /// yet committed (the inspector's), the selection it edits.
    fn held_object_ids(&self) -> HashSet<Uuid> {
        let mut ids: HashSet<Uuid> = self.symbol_drag_moved_ids.clone().unwrap_or_default();
        ids.extend(self.dragging_sym);
        ids.extend(self.primary_symbol_drag.as_ref().map(|drag| drag.symbol));
        if self.pending_edit_snapshot.is_none() {
            return ids;
        }
        for set in [
            &self.selected_syms,
            &self.selected_segments,
            &self.selected_net_labels,
            &self.selected_junctions,
            &self.selected_no_connects,
            &self.selected_power_symbols,
            &self.selected_text_items,
            &self.selected_bus_paths,
            &self.selected_bus_entries,
            &self.selected_sheet_symbols,
            &self.selected_hier_ports,
        ] {
            ids.extend(set.iter().copied());
        }
        ids.extend(
            [
                self.selected_sym,
                self.selected_segment,
                self.selected_net_label,
                self.selected_junction,
                self.selected_no_connect,
                self.selected_power_symbol,
                self.selected_text_item,
                self.selected_bus_path,
                self.selected_bus_entry,
                self.selected_sheet_symbol,
                self.selected_hier_port,
            ]
            .into_iter()
            .flatten(),
        );
        ids
    }

    /// A [`RepairEvent::RemovedWhile`] for each object the gesture holds that
    /// the landing deletes, from the document as the gesture staged it, with
    /// the position the canvas shows. Before the gesture is discarded.
    fn report_removed_while_held(&mut self, landed: Option<&super::live_replica::Landed>) {
        use super::repairs::{removed_while, DropVerb};
        let moving = self.symbol_drag_moved_ids.is_some()
            || self.dragging_sym.is_some()
            || self.primary_symbol_drag.is_some();
        let verb = if moving {
            DropVerb::Move
        } else {
            DropVerb::Edit
        };
        // An inspector edit lives only in the projection until it commits:
        // the token puts the object back as the canvas shows it.
        let projected = self
            .pending_edit_snapshot
            .is_some()
            .then(|| {
                let mut staged = self.core.export_v2().ok()?;
                super::sheets::flush_projection_to_v2(self, &mut staged, &HashMap::new());
                self.core.imported_v2(&staged)
            })
            .flatten();
        let mut events = Vec::new();
        // One time for the whole landing: the UI groups the events on it.
        let made_at = std::time::Instant::now();
        for id in self.held_object_ids() {
            let Some(key) = self.core.remotely_deleted_key(id) else {
                continue;
            };
            if landed.is_some_and(|landed| !landed.changed.contains(&key)) {
                continue;
            }
            let by = self.core.waiting_actor(&key);
            let at = moving
                .then(|| self.symbols.iter().find(|sym| sym.uid == id))
                .flatten()
                .map(|sym| {
                    let p = if self.snap_enabled {
                        snap_world_pos(sym.pos)
                    } else {
                        sym.pos
                    };
                    crate::core::Point::new(p.x.round() as i64, p.y.round() as i64)
                });
            let doc = projected
                .as_ref()
                .filter(|doc| crate::ops::Document::contains(*doc, &key))
                .unwrap_or_else(|| self.core.document());
            events.extend(removed_while(doc, &key, verb, by, at, made_at, self));
        }
        self.repair_events.extend(events);
    }

    /// Someone deleted what the gesture holds: drop the gesture and every
    /// uncommitted change it made, as Escape would.
    fn end_interaction_for_remote_delete(&mut self, landed: Option<&super::live_replica::Landed>) {
        self.report_removed_while_held(landed);
        self.cancel_primary_symbol_drag();
        self.cancel_ripper_drag();
        self.discard_wire_chain();
        self.cancel_bus_chain();
        self.symbol_drag_moved_ids = None;
        self.dragging_sym = None;
        self.dragging_segment = None;
        self.dragging_annotation = None;
        self.annotation_move_snapshot = None;
        self.dragging_sheet_symbol = None;
        self.dragging_hier_port = None;
        self.wire_drag_from = None;
        self.box_select_start = None;
        self.box_select_current = None;
        self.clear_drag_preview();
        self.core.discard_pending_stage();
        self.pending_edit_snapshot = None;
        // The re-projection clears the selection too, so the landing's plain
        // "removed" notice never reports an object reported here.
        self.restore_projection_from_core();
    }
}
