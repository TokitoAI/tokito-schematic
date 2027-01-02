//! Canonical schematic-core ownership for the native editor.
//!
//! The egui-facing vectors are a projection. Persistent state, connectivity,
//! and undo/redo are owned here and are only published through validated core
//! commands.

use super::live_replica::LiveReplica;
use super::op_capture::{OpCapture, Recorded};
use super::undo_outcome::RemovedPlaces;
use crate::ops::undo::{Journal, JournalLimits};
use crate::ops::Intent;

mod history;
mod install;
mod live;
use crate::core::{
    build_obstacle_index, infer_junctions, route, simplify_wire_paths, symbol_obstacle_id, Anchor,
    BusEntryId, BusPathId, Command, CommandError, ConnectivitySnapshot, CoreDocument, Grid, NetId,
    ObstacleId, Orientation, PinAnchor, PinIdentity, Point, PreviewState, Rect, RouteEndpoint,
    RouteRequest, Sheet, SheetId, SpatialIndex, WireEdgeId, WirePathId,
};
use crate::models::{
    core_from_v2, v2_from_core, CompatibilityDiagnostic, CompatibilityError, SchematicDocument,
};
pub use history::CoreStep;
pub use live::{LandingJob, PreparedLanding};
use std::collections::BTreeSet;
use std::sync::Arc;

/// High UUID prefix for the synthetic obstacles the generated-wiring pass adds
/// (board #540). Kept far away from `symbol_obstacle_id`'s symbol-derived ids
/// so an extra obstacle can never evict a real symbol from the index.
const GENERATED_OBSTACLE_NAMESPACE: u128 = 0xf5a0_0000_0000_0000_0000_0000_0000_0000;

/// High UUID prefix for the synthetic obstacles the INTERACTIVE reroute (board
/// #562) adds on top of core's own symbol-body index — foreign pins and other
/// nets' existing copper. A sibling to [`GENERATED_OBSTACLE_NAMESPACE`], kept
/// in a distinct high byte so the two families can never collide even though
/// they never actually coexist in the same `SpatialIndex` (each is scoped to
/// its own short-lived clone).
const REROUTE_OBSTACLE_NAMESPACE: u128 = 0xf5a1_0000_0000_0000_0000_0000_0000_0000;

/// Board #562 review (F1): libavoid (Wybrow et al., GD 2009) treats a
/// crossing as a *penalty* a weighted router trades off against extra
/// length/bends, never a hard wall. `route_hop_degrading`'s step 1 is a hard
/// constraint standing in for that weight (this router's cost function takes
/// no weights), which means — unpatched — it had no way to say no to an
/// available-but-absurdly-long detour around a single foreign obstacle (e.g.
/// a long foreign bus wire): measured up to 640 -> 7920 units (2ms -> 149ms)
/// for one hop skirting the far end of one such wire instead of crossing it.
/// `MAX_DETOUR_FACTOR` reintroduces the tradeoff cheaply: step 1's route is
/// only accepted if it costs at most this many times step 2's
/// (copper-crossing-allowed) length; past that ratio a crossing is cheaper
/// by libavoid's own tradeoff, so degrade straight to it instead.
const MAX_DETOUR_FACTOR: u64 = 2;

/// How far a copper-avoiding hop may exceed the straight-line minimum between
/// its two pins, as a numerator/denominator pair (3/2 = 1.5x).
///
/// tokito#667. `MAX_DETOUR_FACTOR` bounds a hop against the crossing-allowed
/// route, which is a *relative* bound: when that alternative is itself long,
/// the cap is loose, and when it is optimal the cap is loosest in ratio terms
/// exactly where a detour is least defensible. This is the absolute bound —
/// Manhattan distance is the shortest any orthogonal route between two points
/// could possibly be, so it is the honest denominator (and the same one
/// `detour_ratio` uses in the eval harness).
///
/// 1.5 rather than 2: measured on the #667 drag fixture, a 2x bound still
/// accepts a 1280-unit hop over a 720-unit minimum. Crossing another net is
/// normal in a schematic; a wire that wanders half again its own length to
/// avoid touching one is not.
const MAX_DETOUR_OVER_DIRECT_NUM: u64 = 3;
const MAX_DETOUR_OVER_DIRECT_DEN: u64 = 2;

/// The longest copper-avoiding route worth taking between two points, before a
/// crossing becomes the better drawing.
fn max_detour_over_direct(a: Point, b: Point) -> u64 {
    let manhattan = (a.x - b.x).unsigned_abs() + (a.y - b.y).unsigned_abs();
    manhattan.max(1).saturating_mul(MAX_DETOUR_OVER_DIRECT_NUM) / MAX_DETOUR_OVER_DIRECT_DEN
}

/// A route no longer than `limit` cannot leave this rectangle: reaching a
/// point outside the endpoint bounds costs twice its perpendicular excursion
/// in addition to the Manhattan minimum. Search walls prune only candidates
/// which the existing route-length policy would reject anyway (#1006).
fn route_search_walls(a: Point, b: Point, limit: u64) -> Option<[Rect; 4]> {
    let minimum = a.x.abs_diff(b.x).saturating_add(a.y.abs_diff(b.y));
    let excursion = i64::try_from(limit.checked_sub(minimum)? / 2).ok()?;
    let left = a.x.min(b.x).checked_sub(excursion)?.checked_sub(1)?;
    let right = a.x.max(b.x).checked_add(excursion)?.checked_add(1)?;
    let top = a.y.min(b.y).checked_sub(excursion)?.checked_sub(1)?;
    let bottom = a.y.max(b.y).checked_add(excursion)?.checked_add(1)?;
    Some([
        Rect::new(Point::new(left, top), Point::new(right, top)),
        Rect::new(Point::new(left, bottom), Point::new(right, bottom)),
        Rect::new(Point::new(left, top), Point::new(left, bottom)),
        Rect::new(Point::new(right, top), Point::new(right, bottom)),
    ])
}

/// Board #582 (repeated-drag crowding): how much extra route length, in
/// multiples of one grid spacing, `route_hop_degrading` will spend to buy a
/// full extra grid of standoff from foreign copper/pins over the bare
/// hard-avoidance route — libavoid's (Wybrow et al., GD 2009) nudging pass
/// exists precisely so settled routes end up with breathing room instead of
/// touching the moment they merely don't overlap; this router has no
/// post-hoc pass, so the preference is requested up front and kept
/// deliberately cheap (unlike `MAX_DETOUR_FACTOR`, a hard correctness bound,
/// this is pure cosmetic preference and always has a working fallback).
const SOFT_CLEARANCE_SLACK_GRIDS: u64 = 2;

/// Whole-document work done on this thread, counted for tests: a
/// validation, a connectivity build, a copy, a diff or a re-projection. A
/// landing must do none of it on the frame.
#[cfg(test)]
pub(crate) mod whole_document_work {
    use std::cell::Cell;

    thread_local! {
        static COUNT: Cell<usize> = const { Cell::new(0) };
    }

    pub(crate) fn note() {
        COUNT.with(|count| count.set(count.get() + 1));
    }

    pub(crate) fn count() -> usize {
        COUNT.with(Cell::get)
    }
}

/// `document` to write: copied first if anything else holds it
/// ([`Arc::make_mut`]).
pub(crate) fn writable(document: &mut Arc<CoreDocument>) -> &mut CoreDocument {
    #[cfg(test)]
    if Arc::strong_count(document) > 1 {
        whole_document_work::note();
    }
    Arc::make_mut(document)
}

#[derive(Debug, thiserror::Error)]
pub enum CoreRuntimeError {
    #[error(transparent)]
    Compatibility(#[from] CompatibilityError),
    #[error(transparent)]
    Command(#[from] CommandError),
    #[error("could not reroute between ({start_x}, {start_y}) and ({end_x}, {end_y}) without touching a foreign pin; move the obstructing part manually")]
    RouteRefused {
        start_x: i64,
        start_y: i64,
        end_x: i64,
        end_y: i64,
    },
    #[error("the primary symbol move owns the current schematic projection")]
    PrimaryMoveActive,
}

#[derive(Debug, Clone)]
struct SymbolMovePreview {
    sheet: SheetId,
    // None means not built yet; Err remains a refusal for this staged sheet.
    obstacles: Option<Result<std::sync::Arc<SpatialIndex>, crate::core::RouteError>>,
}

#[derive(Debug, Clone)]
pub(super) struct PrimarySymbolMoveOwner(std::sync::Arc<()>);

#[derive(Debug, Clone)]
pub struct EditorCore {
    /// Shared with a remote landing being prepared ([`Self::begin_landing`])
    /// until it has copied the document, and with clones of this core (a
    /// chat apply's original, the routed staged editor) and a pending
    /// stage. Every edit writes through [`writable`], which copies it only
    /// while it is shared.
    document: Arc<CoreDocument>,
    /// Monotonic committed-edit signal, independent of undo history.
    /// Preview/staging and persistence-only derived fields do not advance it.
    edit_epoch: u64,
    /// tokito#667 Phase 2 regression fix: the canonical document as it stood
    /// immediately BEFORE the current gesture's `stage_v2` call(s), held here
    /// only while a staged-but-not-yet-really-committed edit is pending.
    /// `stage_v2` installs its result straight into `document` (so every
    /// gesture-time canonicality check keeps working unchanged) but does so
    /// through a direct, untracked `execute` — nothing is recorded on
    /// the `journal`. That would make the staged edit permanently un-undoable on
    /// its own, so whichever call closes the gesture (`commit_symbol_gesture`
    /// or `commit_v2`) swaps `document` back to this baseline immediately
    /// before its own `execute`, then clears this field. The single
    /// resulting undo entry's `before` is therefore the true pre-gesture
    /// state, not the staged intermediate — one Ctrl+Z undoes the staging AND
    /// the gesture together, matching "one gesture is one transaction."
    pre_stage_document: Option<Arc<CoreDocument>>,
    /// Undo and redo: the inverse ops of each committed edit, and who wrote
    /// each register last (doc-ops `undo`).
    journal: Journal<CoreDocument>,
    /// Where teammates' landings last saw the items they removed, for an
    /// undo that must keep one (T3.4 E3). Cleared with the journal.
    removed: RemovedPlaces,
    connectivity: ConnectivitySnapshot,
    pub preview: PreviewState,
    primary_symbol_move_owner: Option<PrimarySymbolMoveOwner>,
    symbol_move_preview: Option<SymbolMovePreview>,
    #[cfg(test)]
    symbol_preview_obstacle_builds: usize,
    pub diagnostics: Vec<CompatibilityDiagnostic>,
    /// Cloud sync seam (T2.3): each committed change as replicated ops, and
    /// the inverse that is its undo step. Always on; the outbox queue inside
    /// it is kept only while live docs are on.
    /// `None` on a detached core until something asks for it ([`captured`]):
    /// a landing's core is projected and taken apart, never edited, so it
    /// copies no document for a capture.
    capture: Option<Box<OpCapture>>,
    /// Cloud sync seam (T2.5): the confirmed copy and the marks that let the
    /// account's changes land in place. Only while `capture` is queueing.
    replica: Option<Box<LiveReplica>>,
}

/// The capture, made from `document` as it is the first time a detached core
/// needs one. Takes the fields, so a caller can hold the replica as well.
fn captured<'a>(
    capture: &'a mut Option<Box<OpCapture>>,
    document: &CoreDocument,
) -> &'a mut OpCapture {
    capture.get_or_insert_with(|| Box::new(OpCapture::new(document)))
}

/// The document as last committed: the one before a pending `stage_v2`,
/// which may still be discarded. Takes the fields, so a caller can hold
/// others.
fn committed<'a>(
    pre_stage_document: &'a Option<Arc<CoreDocument>>,
    document: &'a Arc<CoreDocument>,
) -> &'a Arc<CoreDocument> {
    pre_stage_document.as_ref().unwrap_or(document)
}

impl Default for EditorCore {
    fn default() -> Self {
        Self::from_v2(&SchematicDocument::empty())
            .expect("the built-in empty schematic document must be core-compatible")
    }
}

impl EditorCore {
    pub fn from_v2(source: &SchematicDocument) -> Result<Self, CoreRuntimeError> {
        let imported = core_from_v2(source)?;
        let connectivity = ConnectivitySnapshot::build(&imported.document);
        let capture = Some(Box::new(OpCapture::new(&imported.document)));
        Ok(Self::new_core(
            imported.document,
            connectivity,
            imported.diagnostics,
            capture,
        ))
    }

    /// A core holding `document`, with no history, no replica and no gesture
    /// in progress.
    fn new_core(
        document: CoreDocument,
        connectivity: ConnectivitySnapshot,
        diagnostics: Vec<CompatibilityDiagnostic>,
        capture: Option<Box<OpCapture>>,
    ) -> Self {
        Self {
            document: Arc::new(document),
            edit_epoch: 0,
            pre_stage_document: None,
            journal: Journal::new(JournalLimits::UNLIMITED),
            removed: RemovedPlaces::default(),
            connectivity,
            preview: PreviewState::default(),
            primary_symbol_move_owner: None,
            symbol_move_preview: None,
            #[cfg(test)]
            symbol_preview_obstacle_builds: 0,
            diagnostics,
            capture,
            replica: None,
        }
    }

    /// A core holding `document` and its `connectivity`, with no history
    /// and no replica: where a landing prepared off the frame is
    /// projected before the editor takes it.
    pub(crate) fn detached(document: CoreDocument, connectivity: ConnectivitySnapshot) -> Self {
        Self::new_core(document, connectivity, Vec::new(), None)
    }

    pub fn document(&self) -> &CoreDocument {
        &self.document
    }

    /// The document, shared: a reader off the frame holds it without a
    /// copy, and the next edit copies it only while it is held.
    pub fn document_shared(&self) -> Arc<CoreDocument> {
        Arc::clone(&self.document)
    }

    pub fn edit_epoch(&self) -> u64 {
        self.edit_epoch
    }

    /// Start or stop queueing each committed change as replicated ops for the
    /// outbox (cloud sync, T2.3). Starting queues from the current baseline,
    /// with no back-fill; stopping drops anything not yet taken, and the
    /// replica.
    pub fn set_queueing(&mut self, on: bool) {
        if !on && self.capture.as_deref().is_some_and(OpCapture::queueing) {
            self.replica = None;
        }
        if on || self.capture.is_some() {
            captured(&mut self.capture, &self.document).set_queueing(on);
        }
    }

    /// Capture again from the document as it is now, dropping anything not
    /// drained. The live replica (if any) and the object versions stay: its
    /// confirmed copy is still the account's.
    pub fn restart_queue(&mut self) {
        let mut capture = Box::new(OpCapture::new(&self.document));
        if let Some(old) = self.capture.as_deref() {
            capture.adopt_versions(old);
        }
        capture.set_queueing(true);
        self.capture = Some(capture);
    }

    pub fn queueing(&self) -> bool {
        self.capture.as_deref().is_some_and(OpCapture::queueing)
    }

    /// Drop the op batches captured since the last take.
    pub fn discard_captured(&mut self) {
        drop(self.take_captured_edits());
    }

    /// The op batches captured since the last call, one per commit, oldest
    /// first, each with what made it: an edit, or this editor's undo or
    /// redo. Empty while the capture is not queueing.
    pub fn take_captured_edits(
        &mut self,
    ) -> Vec<(Intent, Vec<crate::ops::schematic::SchematicOp>)> {
        let committed = committed(&self.pre_stage_document, &self.document);
        self.capture
            .as_deref_mut()
            .map_or_else(Vec::new, |capture| capture.drain(committed))
    }

    /// The document as last committed ([`committed`]).
    pub(crate) fn committed_document(&self) -> &Arc<CoreDocument> {
        committed(&self.pre_stage_document, &self.document)
    }

    /// Records what the last commit wrote and what undoes it. The replica
    /// learns every local write from the same ops.
    fn capture_ops(&mut self, intent: Intent) -> Option<Recorded> {
        debug_assert!(self.capture.is_some(), "a detached core is never edited");
        // The document as last committed: a pending `stage_v2` is not an
        // edit yet and may still be discarded (tokito#673), so it is never
        // captured.
        let committed = committed(&self.pre_stage_document, &self.document);
        let recorded = captured(&mut self.capture, committed).record_with(intent, committed)?;
        if let Some(replica) = self.replica.as_deref_mut() {
            replica.note_local(&recorded.ops);
        }
        Some(recorded)
    }

    /// Does the canonical document hold any copper on `sheet`?
    ///
    /// Asked by `SchematicEditor::stage_projection_for_gesture` (tokito#667
    /// Phase 2): staging a not-yet-canonical projection exists so that an
    /// existing net has a canonical "before" to reroute FROM. A sheet with no
    /// wire paths has nothing to reroute either way, so staging it would only
    /// add a transaction with no behavioural difference.
    pub fn sheet_has_copper(&self, sheet: &SheetId) -> bool {
        self.document
            .sheets
            .get(sheet)
            .is_some_and(|sheet| !sheet.wire_paths.is_empty())
    }

    pub(super) fn begin_symbol_move_preview(&mut self, sheet: SheetId) {
        self.symbol_move_preview = Some(SymbolMovePreview {
            sheet,
            obstacles: None,
        });
    }

    pub(super) fn symbol_move_preview_matches(&self, sheet: &str) -> bool {
        self.symbol_move_preview
            .as_ref()
            .is_some_and(|preview| preview.sheet.as_str() == sheet)
    }

    pub(super) fn end_symbol_move_preview(&mut self) {
        self.symbol_move_preview = None;
    }

    pub(super) fn claim_primary_symbol_move(&mut self) -> PrimarySymbolMoveOwner {
        let owner = PrimarySymbolMoveOwner(std::sync::Arc::new(()));
        self.primary_symbol_move_owner = Some(owner.clone());
        owner
    }

    pub(super) fn owns_primary_symbol_move(&self, owner: &PrimarySymbolMoveOwner) -> bool {
        self.primary_symbol_move_owner
            .as_ref()
            .is_some_and(|current| std::sync::Arc::ptr_eq(&current.0, &owner.0))
    }

    pub(super) fn discard_primary_symbol_move(
        &mut self,
        owner: &PrimarySymbolMoveOwner,
        owns_stage: bool,
    ) -> bool {
        if !self.owns_primary_symbol_move(owner) {
            return false;
        }
        self.primary_symbol_move_owner = None;
        if owns_stage {
            if let Some(previous) = self.pre_stage_document.take() {
                self.document = previous;
            }
            // A rejected final command may already have moved the baseline
            // back into `document` without refreshing staging's derived state.
            self.rebuild_derived();
        }
        true
    }

    /// Orthogonal drag-preview projection (plan §3, §4.2). Runs the cheap,
    /// borrowing, zero-mutation core `preview_move` over the affected symbols
    /// and returns (a) the rubber-banded route polylines (core world units) and
    /// (b) the set of native wire-segment ids (= core `WireEdge` ids on the
    /// active sheet) that those previewed paths cover, so the renderer can hide
    /// the stale underlying copper and draw the preview instead. No document
    /// mutation happens here (§2.2 / §2.7).
    pub fn preview_symbol_move(
        &mut self,
        sheet_id: &SheetId,
        moves: &[(crate::core::SymbolId, crate::core::Point)],
    ) -> (Vec<Vec<crate::core::Point>>, BTreeSet<uuid::Uuid>) {
        let Some(sheet) = self.document.sheets.get(sheet_id) else {
            return (Vec::new(), BTreeSet::new());
        };
        let Some(preview) = self.symbol_move_preview.as_mut() else {
            return (Vec::new(), BTreeSet::new());
        };
        if preview.sheet != *sheet_id {
            self.end_symbol_move_preview();
            return (Vec::new(), BTreeSet::new());
        }
        if preview.obstacles.is_none() {
            #[cfg(test)]
            {
                self.symbol_preview_obstacle_builds += 1;
            }
            let spacing = sheet.grid.spacing().max(1);
            preview.obstacles = Some(build_obstacle_index(sheet, spacing).map(std::sync::Arc::new));
        }
        let Some(Ok(index)) = preview.obstacles.as_ref() else {
            return (Vec::new(), BTreeSet::new());
        };
        let preview = crate::core::preview_move(&self.document, moves, index.as_ref());
        let mut routes = Vec::with_capacity(preview.routes.len());
        let mut suppressed = BTreeSet::new();
        for (path_id, points) in &preview.routes {
            if points.len() >= 2 {
                routes.push(points.clone());
            }
            if let Some(path) = sheet.wire_paths.get(path_id) {
                for edge_id in path.edges.keys() {
                    suppressed.insert(edge_id.0);
                }
            }
        }
        (routes, suppressed)
    }

    /// Route an orthogonal polyline between two world points over the active
    /// sheet's obstacle set (symbol bodies), via the core router (plan §3, §4).
    /// This is the SOLE wire-geometry source for the native gesture layer — it
    /// replaces the deleted native `manhattan_*` routing. The caller supplies
    /// pin-exit orientations (derived from the live gesture-layer symbols, which
    /// during staging may not yet be canonical); a supplied exit forces a
    /// KiCad-style side standoff. A symbol owning a pin at either endpoint is
    /// dropped from the obstacle set so a wire can leave its own pin. Falls back
    /// to a simple L when the router finds no path. Read-only borrow, no
    /// document clone, no `execute` (plan §2.7).
    pub fn route_orthogonal(
        &self,
        sheet_id: &SheetId,
        start: crate::core::Point,
        end: crate::core::Point,
        start_exit: Option<crate::core::Orientation>,
        end_exit: Option<crate::core::Orientation>,
    ) -> Vec<crate::core::Point> {
        let Some(sheet) = self.document.sheets.get(sheet_id) else {
            return manual_terminal_l(start, end);
        };
        let spacing = sheet.grid.spacing().max(1);
        let mut index = crate::core::build_obstacle_index(sheet, spacing).unwrap_or_else(|_| {
            crate::core::SpatialIndex::new(spacing).expect("positive bucket size")
        });
        for point in [start, end] {
            if let Some(id) = symbol_owning_pin_at(sheet, point) {
                index.remove(crate::core::symbol_obstacle_id(id));
            }
        }
        let start_ep = route_endpoint(start, start_exit);
        let end_ep = route_endpoint(end, end_exit);
        let request = crate::core::RouteRequest::new(start_ep, end_ep, sheet.grid);
        crate::core::route(request, &index).unwrap_or_else(|_| manual_terminal_l(start, end))
    }

    /// Strict routing with caller-supplied extra obstacles (board #540).
    ///
    /// Two differences from [`Self::route_orthogonal`]:
    ///
    /// 1. `extra` rectangles join the obstacle set. The generated-wiring pass
    ///    feeds it the copper it has already laid down, which is how each net
    ///    becomes aware of the previous ones — core's own obstacle index is
    ///    symbol bodies only, so without this every generated net routes as if
    ///    the sheet were empty.
    /// 2. It returns `None` instead of falling back to a body-crossing L, so
    ///    the caller can choose between "route it another way", "accept a
    ///    crossing", and "connect this net by name" rather than silently
    ///    drawing a wire through a part.
    ///
    /// Read-only borrow, no document clone, no `execute` (plan §2.7).
    /// Obstacle ids for `extra` are derived from the index, never random, so
    /// two identical calls produce byte-identical routes.
    pub fn route_orthogonal_strict(
        &self,
        sheet_id: &SheetId,
        start: Point,
        end: Point,
        start_exit: Option<crate::core::Orientation>,
        end_exit: Option<crate::core::Orientation>,
        extra: &[crate::core::Rect],
    ) -> Option<Vec<Point>> {
        let sheet = self.document.sheets.get(sheet_id)?;
        let started = std::time::Instant::now();
        let spacing = sheet.grid.spacing().max(1);
        let mut index = crate::core::build_obstacle_index(sheet, spacing).ok()?;
        for point in [start, end] {
            if let Some(id) = symbol_owning_pin_at(sheet, point) {
                index.remove(crate::core::symbol_obstacle_id(id));
            }
        }
        for (offset, rect) in extra.iter().enumerate() {
            // An extra obstacle sitting on one of our own endpoints would make
            // the route trivially unsatisfiable; the router's `allowed` set
            // only exempts the endpoints themselves, not a rect that swallows
            // the exit standoff.
            if rect.contains(start) || rect.contains(end) {
                continue;
            }
            let id = crate::core::ObstacleId(uuid::Uuid::from_u128(
                GENERATED_OBSTACLE_NAMESPACE | offset as u128,
            ));
            if index.insert(id, *rect).is_err() {
                return None;
            }
        }
        let request = crate::core::RouteRequest::new(
            route_endpoint(start, start_exit),
            route_endpoint(end, end_exit),
            sheet.grid,
        );
        let index_elapsed = started.elapsed();
        let route_started = std::time::Instant::now();
        let result = crate::core::route(request, &index).ok();
        tracing::trace!(
            index_us = index_elapsed.as_micros() as u64,
            search_us = route_started.elapsed().as_micros() as u64,
            extra_obstacles = extra.len(),
            found = result.is_some(),
            "strict route completed"
        );
        result
    }

    /// Publish a segment nudge (plan §4.4) as ONE undoable core transaction:
    /// surgically move a single wire edge perpendicular via `MoveWireEdge`
    /// (pin-anchor-scoped — it errors on pin endpoints and non-orthogonal edges,
    /// which is exactly the never-auto-connect / immovable-pin enforcement), then
    /// infer junctions and simplify on the post-move document. The whole thing is
    /// one `Batch` so it is a single undo step. No sanitize / prune / global
    /// cleanup runs (plan §2.2).
    pub fn commit_wire_edge_move(
        &mut self,
        sheet: &SheetId,
        path: WirePathId,
        edge: WireEdgeId,
        to: Point,
    ) -> Result<(), CoreRuntimeError> {
        let mut scratch = CoreDocument::clone(&self.document);
        let mv = Command::MoveWireEdge {
            sheet: sheet.clone(),
            path,
            edge,
            to,
        };
        crate::core::execute(&mut scratch, mv.clone())?;
        let mut executed = vec![mv];

        let mut cleanup = infer_junctions(&scratch, sheet);
        cleanup.extend(simplify_wire_paths(&scratch, sheet));
        if !cleanup.is_empty() {
            let batch = Command::Batch(cleanup);
            crate::core::execute(&mut scratch, batch.clone())?;
            executed.push(batch);
        }

        self.execute(Command::Batch(executed))
    }

    /// P5: move a bus ripper via `MoveBusEntry` (anchored wire endpoints follow
    /// the new wire point and any leg made non-orthogonal gains a bend — the
    /// core contract), then infer junctions + simplify on the post-move document,
    /// all as one undo step. Mirrors `commit_wire_edge_move`.
    pub fn commit_bus_entry_move(
        &mut self,
        sheet: &SheetId,
        entry: BusEntryId,
        bus_point: Point,
        wire_point: Point,
    ) -> Result<(), CoreRuntimeError> {
        let mut scratch = CoreDocument::clone(&self.document);
        let mv = Command::MoveBusEntry {
            sheet: sheet.clone(),
            entry,
            bus_point,
            wire_point,
        };
        crate::core::execute(&mut scratch, mv.clone())?;
        let mut executed = vec![mv];
        let mut cleanup = infer_junctions(&scratch, sheet);
        cleanup.extend(simplify_wire_paths(&scratch, sheet));
        if !cleanup.is_empty() {
            let batch = Command::Batch(cleanup);
            crate::core::execute(&mut scratch, batch.clone())?;
            executed.push(batch);
        }
        self.execute(Command::Batch(executed))
    }

    /// P5: re-parse and rename a bus via `RenameBus`. Errors (InvalidBusName /
    /// missing) leave the document untouched; stale rippers surface
    /// `BusEntryMemberNotInBus` on the next snapshot (never cascaded).
    pub fn commit_bus_rename(
        &mut self,
        sheet: &SheetId,
        bus_path: BusPathId,
        name: String,
    ) -> Result<(), CoreRuntimeError> {
        let rename = Command::RenameBus {
            sheet: sheet.clone(),
            bus_path,
            name,
        };
        self.execute(rename)
    }

    /// The `(path, edge)` on `sheet` whose leaf `WireEdge` id equals `edge_id`
    /// (native `WireSegment.id` ↔ core `WireEdge.id`, P2a). Targets a segment
    /// nudge at the exact core edge the user grabbed.
    pub fn wire_edge_location(
        &self,
        sheet: &SheetId,
        edge_id: WireEdgeId,
    ) -> Option<(WirePathId, WireEdgeId)> {
        let sheet = self.document.sheets.get(sheet)?;
        sheet.wire_paths.iter().find_map(|(path_id, path)| {
            path.edges
                .contains_key(&edge_id)
                .then_some((*path_id, edge_id))
        })
    }

    pub fn connectivity(&self) -> &ConnectivitySnapshot {
        &self.connectivity
    }

    pub fn export_v2(&self) -> Result<SchematicDocument, CoreRuntimeError> {
        Ok(v2_from_core(&self.document)?.document)
    }

    /// The canonical document `staged` would become, without installing it:
    /// the import `commit_v2` performs, before its cleanup.
    pub(crate) fn imported_v2(&self, staged: &SchematicDocument) -> Option<CoreDocument> {
        core_from_v2(staged).ok().map(|imported| imported.document)
    }

    fn clean_changed_sheets(
        base: &CoreDocument,
        mut document: CoreDocument,
    ) -> Result<CoreDocument, CoreRuntimeError> {
        let changed_sheets: Vec<SheetId> = document
            .sheets
            .iter()
            .filter(|(id, sheet)| base.sheets.get(*id) != Some(*sheet))
            .map(|(id, _)| id.clone())
            .collect();
        for sheet in changed_sheets {
            let mut cleanup = infer_junctions(&document, &sheet);
            cleanup.extend(simplify_wire_paths(&document, &sheet));
            if !cleanup.is_empty() {
                crate::core::execute(&mut document, Command::Batch(cleanup))?;
            }
        }
        crate::core::retain_imported_label_scope(base, &mut document);
        Ok(document)
    }

    /// Import and per-sheet cleanup for `staged`, matching [`Self::commit_v2`]
    /// without installing the result — used by join guards and rename trials.
    pub(crate) fn trial_v2_after_staged(&self, staged: &SchematicDocument) -> Option<CoreDocument> {
        let imported = core_from_v2(staged).ok()?;
        Self::clean_changed_sheets(&self.document, imported.document).ok()
    }

    pub fn execute(&mut self, command: Command) -> Result<(), CoreRuntimeError> {
        crate::core::execute(writable(&mut self.document), command).map(drop)?;
        self.finish_committed_edit();
        Ok(())
    }

    /// Publish a symbol transform gesture (move / rotate / mirror / multi-drag)
    /// as ONE undoable core transaction, mirroring the P0 `commit_drag`
    /// orchestration (plan §3 lifecycle): apply the transform, reroute each
    /// affected multi-pin net over the *post-transform* document, then infer
    /// junctions and simplify — each stage computed on the document the prior
    /// stage produced. The flattened command list is executed once through the
    /// validating command stack, so the whole gesture is a single undo step and
    /// the preview path never mutated anything (plan §2.2, §2.7). No legacy
    /// repair, sanitize, prune, or MST-materialize runs anywhere in here.
    pub fn commit_symbol_gesture(
        &mut self,
        sheet: &SheetId,
        transform: Vec<Command>,
        changed: &[crate::core::SymbolId],
    ) -> Result<(), CoreRuntimeError> {
        if transform.is_empty() {
            self.rebuild_derived();
            return Ok(());
        }

        // Stage on a scratch clone so reroute / junction inference / simplify
        // each observe the document their predecessor produced. Commit is a
        // pure, order-free function of the emitted batch (P0
        // prop_commit_equals_replayed_batch), so executing the flat list once
        // on the real stack is equivalent to the staged sequence.
        let mut scratch = CoreDocument::clone(&self.document);
        let mut executed: Vec<Command> = Vec::new();

        let transform_batch = Command::Batch(transform);
        crate::core::execute(&mut scratch, transform_batch.clone())?;
        executed.push(transform_batch);

        // Reroute physical paths, never whole electrical nets (#774). AI
        // generation commonly gives several spatially independent branches
        // one logical id so selecting the net highlights all of them. That is
        // electrical identity, not geometry ownership: rebuilding the entire
        // net as an MST after a local move deleted unrelated branches and
        // drew new page-spanning connections. Core's affected-wire-path query
        // is the authoritative gesture scope. A one-path branch keeps its id
        // and anchors; a local generated tree is rebuilt only from that
        // component's pins, never from remote same-net paths.
        let path_reroute = reroute_affected_paths(&scratch, sheet, changed)?;
        if !path_reroute.is_empty() {
            let batch = Command::Batch(path_reroute);
            crate::core::execute(&mut scratch, batch.clone())?;
            executed.push(batch);
        }

        let mut cleanup = infer_junctions(&scratch, sheet);
        cleanup.extend(simplify_wire_paths(&scratch, sheet));
        if !cleanup.is_empty() {
            let batch = Command::Batch(cleanup);
            crate::core::execute(&mut scratch, batch.clone())?;
            executed.push(batch);
        }

        // tokito#667 Phase 2 regression fix: `scratch` was cloned from
        // `self.document`, which a pending `stage_v2` may have already
        // advanced past the true pre-gesture state (see `pre_stage_document`'s
        // doc comment). When that's the case, swap `self.document` BACK to
        // that baseline right before the one real `execute` below,
        // and publish the fully-computed `scratch` as one `ReplaceDocument`
        // instead of replaying `executed` incrementally — replaying it would
        // fail validation anyway, since some of those commands reference
        // symbols (e.g. a freshly staged `AddInstance`) that this reverted
        // `self.document` doesn't have yet. Either way this is ONE
        // `execute` call, so the capture's baseline is the true pre-gesture
        // state and the document the fully staged+moved+rerouted result —
        // one undo step for the whole gesture, staging included.
        if self.pre_stage_document.is_some() {
            self.commit_replacement(scratch)
        } else {
            self.execute(Command::Batch(executed))
        }
    }

    /// Install `document` as ONE undoable `ReplaceDocument`, over the
    /// pre-staging baseline when a `stage_v2` is pending (the baseline is
    /// swapped back in first, so it is the transaction's true `before`).
    fn commit_replacement(&mut self, mut document: CoreDocument) -> Result<(), CoreRuntimeError> {
        crate::core::retain_imported_label_scope(&self.document, &mut document);
        if let Some(pre_stage) = self.pre_stage_document.take() {
            self.document = pre_stage;
        }
        self.execute(Command::ReplaceDocument {
            document: Box::new(document),
        })
    }

    /// Replace symbol facts and repair attached paths before validation. Unlike
    /// a transform command, a replacement can change pin offsets themselves.
    pub fn commit_symbol_replacement(
        &mut self,
        sheet: &SheetId,
        mut replacement: CoreDocument,
        changed: crate::core::SymbolId,
    ) -> Result<(), CoreRuntimeError> {
        collapse_replaced_pin_terminals(&mut replacement, sheet, changed);
        let reroute = reroute_affected_paths(&replacement, sheet, &[changed])?;
        if !reroute.is_empty() {
            crate::core::execute(&mut replacement, Command::Batch(reroute))?;
        }
        let mut cleanup = infer_junctions(&replacement, sheet);
        cleanup.extend(simplify_wire_paths(&replacement, sheet));
        if !cleanup.is_empty() {
            crate::core::execute(&mut replacement, Command::Batch(cleanup))?;
        }
        self.commit_replacement(replacement)
    }

    /// Import a staged v2 projection, apply commit-time junction inference +
    /// simplify per changed sheet, and return the resulting `CoreDocument`
    /// ready to install. Shared by [`Self::commit_v2`] (undoable) and
    /// [`Self::stage_v2`] (not undoable) so both take identical validation +
    /// cleanup — they differ only in how the result is installed.
    ///
    /// `Ok(None)` means the projection round-tripped to a no-op: diagnostics
    /// and derived state are already refreshed, and the caller must not
    /// publish anything (a second identical `ReplaceDocument` would still be
    /// well-formed, but for `commit_v2` it would add a spurious undo step —
    /// plan §2.2/§2.7 — and for `stage_v2` it is simply wasted work).
    ///
    /// tokito#504 M2: junction inference is commit-time-authoritative HERE —
    /// this is the single place, since every native gesture and AI apply
    /// that doesn't self-commit through one of the specialized
    /// `commit_wire_edge_move`/`commit_symbol_gesture`/`commit_bus_entry_move`
    /// paths (which already ran `infer_junctions` on their own scratch
    /// before committing) ultimately publishes through `commit_v2` via
    /// `SchematicEditor::commit_projection`, or through `stage_v2` via the
    /// tokito#667 Phase 2 gesture-start staging seam. Before this fix
    /// `commit_v2` never called `infer_junctions`/`simplify_wire_paths`
    /// itself, so a T-join reaching core any other way got only a
    /// projection-only, add-only visual dot
    /// (`net_sync::ensure_junctions_from_core`) with no backing core `Node`
    /// — the accepted M1 gap. Junctions now materialize as real core Nodes
    /// as part of THIS ONE transaction, for every sheet the imported
    /// document touches, before the whole thing lands as a single
    /// `ReplaceDocument`.
    fn prepare_v2_publish(
        &mut self,
        staged: &SchematicDocument,
    ) -> Result<Option<CoreDocument>, CoreRuntimeError> {
        let imported = core_from_v2(staged)?;
        self.diagnostics = imported.diagnostics;
        if imported.document == *self.document {
            self.rebuild_derived();
            return Ok(None);
        }

        Ok(Some(Self::clean_changed_sheets(
            &self.document,
            imported.document,
        )?))
    }

    /// Publish an already-staged native/AI edit as one validated, undoable
    /// transaction (one `ReplaceDocument` — one undo step, per plan
    /// §2.2/§2.7 — no separate cleanup transaction). See
    /// `Self::prepare_v2_publish` for the shared validation/cleanup this
    /// runs before installing.
    ///
    /// tokito#667 Phase 2 regression fix: this is also where a pending
    /// `stage_v2` gets folded in when NOTHING later closed it as part of a
    /// `commit_symbol_gesture` (e.g. an AI `AddInstance` that needed no
    /// move/rotate/mirror — a plain "add and wire" batch). See
    /// `pre_stage_document`'s doc comment for the swap-back mechanics; the
    /// two cases below are `prepare_v2_publish` returning `Some` (this
    /// projection carries a real further change on top of whatever was
    /// staged) and `None` (nothing further changed, but a stage is still
    /// pending and must still become its own undo step now that the gesture
    /// is closing).
    pub fn commit_v2(&mut self, staged: &SchematicDocument) -> Result<(), CoreRuntimeError> {
        match self.prepare_v2_publish(staged)? {
            Some(cleaned) => self.commit_replacement(cleaned),
            None => match self.pre_stage_document.take() {
                Some(pre_stage) => {
                    let staged_document = std::mem::replace(&mut self.document, pre_stage);
                    self.commit_replacement(Arc::unwrap_or_clone(staged_document))
                }
                None => Ok(()),
            },
        }
    }

    /// Publish an already-staged projection as canonical WITHOUT adding a
    /// user-visible undo step of ITS OWN — same validation and per-sheet
    /// junction-inference/simplify cleanup as [`Self::commit_v2`] (via
    /// `Self::prepare_v2_publish`), installed into `self.document` by
    /// calling `crate::core::execute` directly instead of going
    /// through `Self::finish_committed_edit` (the undo journal).
    ///
    /// tokito#667 Phase 2 regression fix: this is the vehicle for the
    /// gesture-start staging seam (`SchematicEditor::stage_projection_for_gesture`
    /// via `commit_projection_in_place`). Staging is not itself a user edit —
    /// it exists only to make the projection canonical so the *real* gesture
    /// that follows has a canonical "before" to diff/reroute against.
    /// Publishing it through `commit_v2` (as Phase 2 originally did) landed
    /// it as a real, separately-undoable `ReplaceDocument`, so one Ctrl+Z
    /// after an AI apply or a rotate/mirror left a part placed but unwired
    /// instead of returning all the way to the pre-batch state.
    ///
    /// A bare untracked install is NOT enough by itself, though: it would
    /// make the staged edit permanently un-undoable (nothing in the journal
    /// ever refers to the pre-staging document again). So this ALSO records
    /// the pre-staging baseline in `pre_stage_document` (first stage of a
    /// gesture only — see its doc comment) for `commit_symbol_gesture` /
    /// `commit_v2` to fold back in as the real `before` when the gesture
    /// closes.
    ///
    /// `publish_derived_v2` (below) is NOT the right vehicle for this: it
    /// skips both the no-op guard and the per-sheet junction-
    /// inference/simplify cleanup that `commit_v2` performs, and staging
    /// depends on that cleanup — the reroute step that follows staging reads
    /// the staged document's junctions to know what is already connected.
    pub fn stage_v2(&mut self, staged: &SchematicDocument) -> Result<(), CoreRuntimeError> {
        if self.primary_symbol_move_owner.is_some() {
            return Err(CoreRuntimeError::PrimaryMoveActive);
        }
        let Some(cleaned) = self.prepare_v2_publish(staged)? else {
            return Ok(());
        };
        let previous = self
            .pre_stage_document
            .is_none()
            .then(|| self.document.clone());
        crate::core::execute(
            writable(&mut self.document),
            Command::ReplaceDocument {
                document: Box::new(cleaned),
            },
        )?;
        if let Some(previous) = previous {
            self.pre_stage_document = Some(previous);
        }
        self.rebuild_derived();
        Ok(())
    }

    /// Store again each `(id, text)` drawing the document lacks. It is nobody's
    /// edit: no undo step, redo stands, and it is queued like any local write.
    /// `false` when nothing changed, which includes while a stage is pending
    /// or a primary move owns the document.
    pub fn restore_drawings(
        &mut self,
        drawings: Vec<(String, String)>,
    ) -> Result<bool, CoreRuntimeError> {
        if drawings.is_empty()
            || self.has_pending_stage()
            || self.primary_symbol_move_owner.is_some()
        {
            return Ok(false);
        }
        let mut next = (*self.document).clone();
        let before = next.embedded_symbols.len();
        for (id, text) in drawings {
            next.embedded_symbols.entry(id).or_insert(text);
        }
        if next.embedded_symbols.len() == before {
            return Ok(false);
        }
        crate::core::execute(
            writable(&mut self.document),
            Command::ReplaceDocument {
                document: Box::new(next),
            },
        )?;
        if let Some(recorded) = self.capture_ops(Intent::Edit) {
            self.journal.note_here(&recorded.ops);
        }
        self.rebuild_derived();
        Ok(true)
    }

    /// Publish persistence-only derived fields (currently ERC markers) without
    /// adding a user-visible undo step. A save's own writes go through
    /// [`Self::publish_saved_v2`] instead.
    pub fn publish_derived_v2(
        &mut self,
        staged: &SchematicDocument,
    ) -> Result<(), CoreRuntimeError> {
        self.publish_v2(staged, false)
    }

    /// [`Self::publish_derived_v2`] for the document a save stored, when the
    /// save queued what it changed itself (cloud sync D17): the change is
    /// never captured again as this editor's write, so it goes up once.
    pub fn publish_saved_v2(&mut self, saved: &SchematicDocument) -> Result<(), CoreRuntimeError> {
        self.publish_v2(saved, true)
    }

    fn publish_v2(
        &mut self,
        staged: &SchematicDocument,
        queued: bool,
    ) -> Result<(), CoreRuntimeError> {
        let imported = core_from_v2(staged)?;
        let unchanged = imported.document == *self.document;
        // The persistence adapter can replace the complete document, not
        // merely the ERC list. Only an unchanged import is safe while a
        // physical drag owns a potentially provisional document.
        if self.primary_symbol_move_owner.is_some() && !unchanged {
            return Err(CoreRuntimeError::PrimaryMoveActive);
        }
        self.diagnostics = imported.diagnostics;
        if unchanged {
            // The adapter already validated this exact canonical document.
            // Retain its storage rather than cloning it for a discarded transaction.
            drop(imported.document);
        } else {
            crate::core::execute(
                writable(&mut self.document),
                Command::ReplaceDocument {
                    document: Box::new(imported.document),
                },
            )?;
            // Not undoable, but replicated: what a save wrote is already
            // queued (`queued`); anything else is this editor's write. Either
            // way it folds into the newest undo step. ERC markers alone
            // produce no op.
            if queued {
                self.note_saved_writes();
            } else if let Some(recorded) = self.capture_ops(Intent::Edit) {
                self.adopt(recorded);
            }
        }
        self.rebuild_derived();
        Ok(())
    }

    /// Is a `stage_v2` still waiting to be folded into a real, undoable
    /// commit (`commit_v2` or `commit_symbol_gesture`)? tokito#667 Phase 2
    /// regression fix: `SchematicEditor::commit_projection_with_mode`'s
    /// no-spurious-second-transaction guard compares the live projection
    /// against `core_synced_snapshot` and returns early on a match — correct
    /// when nothing changed, but WRONG while a stage is pending, since the
    /// projection can perfectly match `self.document` (staging already
    /// installed it there) even though that staged edit has never become an
    /// undo step. The guard consults this to know it must not skip the real
    /// publish call in that case.
    pub fn has_pending_stage(&self) -> bool {
        self.pre_stage_document.is_some()
    }

    /// Drop a pending `stage_v2` and reinstate the document it replaced, for
    /// an edit that is being reported as rejected (tokito#673). Its staged
    /// content must not be folded into a later, unrelated commit.
    pub(super) fn discard_pending_stage(&mut self) {
        if let Some(previous) = self.pre_stage_document.take() {
            self.document = previous;
            self.rebuild_derived();
        }
    }

    /// The end of every committed change: it reaches the capture, so the
    /// outbox and the replica know it, and the connectivity is rebuilt. A new
    /// edit then records its step (`finish_committed_edit`); an undo or redo
    /// ends here, because the journal has moved the step itself.
    fn finish_history_step(&mut self, intent: Intent) -> Option<Recorded> {
        if self.primary_symbol_move_owner.take().is_some() {
            // An authoritative commit supersedes this pointer's staging;
            // a later Escape must never restore its previous document.
            self.pre_stage_document = None;
        }
        self.edit_epoch = self.edit_epoch.wrapping_add(1);
        let recorded = self.capture_ops(intent);
        self.rebuild_derived();
        recorded
    }

    fn rebuild_derived(&mut self) {
        #[cfg(test)]
        whole_document_work::note();
        self.connectivity = ConnectivitySnapshot::build(&self.document);
        self.derived_rebuilt();
    }

    /// The connectivity was rebuilt for a new document.
    fn derived_rebuilt(&mut self) {
        // Stage and derived replacement can change the canonical obstacle
        // owner without incrementing the committed edit epoch.
        self.end_symbol_move_preview();
        self.preview.clear();
    }
}

/// Deterministic namespace for native-side reroute-emitted topology ids
/// (bend nodes / edges for both the single-pin terminal reroute below and
/// the multi-pin net reroute, board #562 — `reroute_net_avoiding` mints its
/// path ids from this namespace too, distinguished by its own format-string
/// prefix, so the two families never collide despite sharing a namespace).
const TERMINAL_REROUTE_NS: uuid::Uuid =
    uuid::Uuid::from_u128(0x0f0e_2c17_5a44_4d9b_9c31_7e6b_1a2d_3f40);

/// Rebuilds every physical wire path incident to a moved symbol over the
/// stateless core `route()`. Pure: emits `PutWirePath` commands for the
/// caller's batch, never mutates. Scope is the moved symbols' incident paths
/// only (plan §2.3) — logical-net siblings elsewhere on the sheet are not
/// geometry owned by this gesture (#774).
///
/// Obstacle-aware (board #562): each terminal wire avoids every foreign pin
/// and every OTHER path's copper on the sheet. "Every other path" means
/// every path that is NOT itself about to be rewritten by this same call
/// (board #562 review, B1) — not just its own single path — so a multi-net
/// drag that reroutes several single-pin terminals at once never has hop 2
/// dodge hop 1's about-to-be-replaced (and therefore stale, soon gone) old
/// copper; both are excluded from both hops' obstacle sets from the start.
/// Degrades through the same three steps `reroute_net_avoiding`/
/// `route_hop_degrading` use.
/// A replaced pin can land exactly on the node at the other end of its
/// existing path. Transfer that node's incident anchors to the actual pin;
/// positional coincidence elsewhere is deliberately not considered.
fn collapse_replaced_pin_terminals(
    document: &mut CoreDocument,
    sheet_id: &SheetId,
    changed: crate::core::SymbolId,
) {
    let Some(sheet) = document.sheets.get_mut(sheet_id) else {
        return;
    };
    loop {
        let collapse = sheet.wire_paths.iter().find_map(|(id, path)| {
            let first = path.edges.get(path.edge_order.first()?)?;
            let last = path.edges.get(path.edge_order.last()?)?;
            for (pin_end, node_end) in [(&first.start, &last.end), (&last.end, &first.start)] {
                let Anchor::Pin(pin) = &pin_end.anchor else {
                    continue;
                };
                if pin.symbol_id != changed {
                    continue;
                }
                let (Anchor::Free(node) | Anchor::Junction(node)) = &node_end.anchor else {
                    continue;
                };
                let position = sheet
                    .symbols
                    .get(&changed)?
                    .absolute_pin_position(&pin.pin)?;
                if position == node_end.position {
                    // Do not erase a tap in the interior of a multi-edge path.
                    // Such topology needs its own explicit path split first.
                    let tapped_interior = path
                        .edges
                        .values()
                        .flat_map(|edge| [&edge.start.anchor, &edge.end.anchor])
                        .filter(|anchor| **anchor != pin_end.anchor && **anchor != node_end.anchor)
                        .any(|anchor| {
                            sheet
                                .wire_paths
                                .iter()
                                .filter(|(other, _)| *other != id)
                                .any(|(_, other)| {
                                    other.edges.values().any(|edge| {
                                        &edge.start.anchor == anchor || &edge.end.anchor == anchor
                                    })
                                })
                        });
                    if tapped_interior {
                        continue;
                    }
                    return Some((*id, *node, pin_end.anchor.clone(), position));
                }
            }
            None
        });
        let Some((path_id, node, pin, position)) = collapse else {
            break;
        };
        sheet.wire_paths.remove(&path_id);
        let same_node = |anchor: &Anchor| matches!(anchor, Anchor::Free(id) | Anchor::Junction(id) if *id == node);
        for path in sheet.wire_paths.values_mut() {
            for edge in path.edges.values_mut() {
                for endpoint in [&mut edge.start, &mut edge.end] {
                    if same_node(&endpoint.anchor) {
                        endpoint.anchor = pin.clone();
                        endpoint.position = position;
                    }
                }
            }
        }
        for mark in sheet.no_connects.values_mut() {
            if mark.anchor.as_ref().is_some_and(same_node) {
                mark.anchor = Some(pin.clone());
            }
        }
        sheet.nodes.remove(&node);
    }
}

fn reroute_affected_paths(
    scratch: &CoreDocument,
    sheet_id: &SheetId,
    changed: &[crate::core::SymbolId],
) -> Result<Vec<Command>, CoreRuntimeError> {
    use crate::core::affected_wire_paths;

    let Some(sheet) = scratch.sheets.get(sheet_id) else {
        return Ok(Vec::new());
    };
    let spacing = sheet.grid.spacing().max(1);
    let base_index = build_obstacle_index(sheet, spacing)
        .unwrap_or_else(|_| SpatialIndex::new(spacing).expect("positive bucket size"));

    struct PathHop {
        path_id: WirePathId,
        start: Point,
        start_exit: Option<Orientation>,
        end: Point,
        end_exit: Option<Orientation>,
        start_anchor: Anchor,
        end_anchor: Anchor,
        own_pins: Vec<PinIdentity>,
        endpoint_bodies: Vec<Rect>,
        net: Option<NetId>,
    }

    let endpoint = |wire: &crate::core::WireEndpoint| {
        let Anchor::Pin(pin) = &wire.anchor else {
            return (wire.position, None, None, Vec::<Rect>::new());
        };
        let identity = PinIdentity {
            symbol: pin.symbol_id,
            key: pin.pin.clone(),
        };
        let Some(instance) = scratch.symbol(pin.symbol_id) else {
            return (wire.position, None, Some(identity), Vec::new());
        };
        let Some(position) = instance.absolute_pin_position(&pin.pin) else {
            return (wire.position, None, Some(identity), Vec::new());
        };
        let Some(core_pin) = instance.pins.get(&pin.pin) else {
            return (position, None, Some(identity), Vec::new());
        };
        let exit = core_pin
            .orientation
            .transformed(instance.mirror, instance.rotation);
        (
            position,
            Some(exit),
            Some(identity),
            notched_body_obstacles(sheet, pin.symbol_id, position, spacing),
        )
    };

    let path_terminals = |path: &crate::core::WirePath| {
        let (first, last) = (path.edge_order.first()?, path.edge_order.last()?);
        let (first_edge, last_edge) = (path.edges.get(first)?, path.edges.get(last)?);
        Some((first_edge.start.clone(), last_edge.end.clone()))
    };

    // Begin with paths directly pin-anchored to a moved symbol. Also include a
    // stationary path only when the moved body or one of its pins now occupies
    // that path's copper. This is the smallest safe geometry scope: following
    // a logical id rewrites remote orange branches, while following every
    // shared junction rewrites copper between stationary parts (#774).
    let mut seen: BTreeSet<WirePathId> = BTreeSet::new();
    for &symbol in changed {
        for path_id in affected_wire_paths(scratch, symbol) {
            if sheet.wire_paths.contains_key(&path_id) {
                seen.insert(path_id);
            }
        }
    }
    let moved_pin_points: Vec<Point> = changed
        .iter()
        .filter_map(|symbol| sheet.symbols.get(symbol))
        .flat_map(|symbol| {
            symbol
                .pin_order
                .iter()
                .filter_map(|key| symbol.absolute_pin_position(key))
        })
        .collect();
    let moved_body_interiors: Vec<Rect> = changed
        .iter()
        .filter_map(|id| sheet.symbols.get(id)?.absolute_body_rect())
        .filter_map(|body| {
            let min = Point::new(body.min.x.saturating_add(1), body.min.y.saturating_add(1));
            let max = Point::new(body.max.x.saturating_sub(1), body.max.y.saturating_sub(1));
            (min.x <= max.x && min.y <= max.y).then(|| Rect::new(min, max))
        })
        .collect();
    let mut displaced_foreign = BTreeSet::new();
    for (path_id, path) in &sheet.wire_paths {
        if seen.contains(path_id) {
            continue;
        }
        if path.edges.values().any(|edge| {
            let copper = Rect::new(edge.start.position, edge.end.position);
            moved_body_interiors
                .iter()
                .any(|body| copper.intersects(*body))
                || moved_pin_points.iter().any(|point| {
                    *point != edge.start.position
                        && *point != edge.end.position
                        && copper.contains(*point)
                })
        }) {
            seen.insert(*path_id);
            displaced_foreign.insert(*path_id);
        }
    }
    let mut commands = Vec::new();
    let mut added_copper = Vec::new();
    let mut rebuilt_collision_paths = BTreeSet::new();
    let mut ignored_displacements = BTreeSet::new();

    // A displaced foreign path may end at a generated free node now buried
    // inside the moved symbol (the reported orange grouped-line shape). Such
    // a node cannot be detoured: all four orthogonal exits can be occupied by
    // the symbol's pins. Rebuild only that path's anchor-connected LOCAL tree
    // from its real pins. Logical-net siblings not connected by anchors are
    // intentionally absent from the isolated document (#774).
    for seed in &displaced_foreign {
        if rebuilt_collision_paths.contains(seed) {
            continue;
        }
        let Some(seed_path) = sheet.wire_paths.get(seed) else {
            continue;
        };
        let Some(logical) = seed_path.logical_net else {
            continue;
        };
        let mut component = BTreeSet::from([*seed]);
        let mut anchors: Vec<Anchor> = path_terminals(seed_path)
            .map(|(start, end)| vec![start.anchor, end.anchor])
            .unwrap_or_default();
        loop {
            let additions: Vec<_> = sheet
                .wire_paths
                .iter()
                .filter(|(id, path)| {
                    !component.contains(id)
                        && path.logical_net == Some(logical)
                        && path_terminals(path).is_some_and(|(start, end)| {
                            anchors
                                .iter()
                                .any(|anchor| *anchor == start.anchor || *anchor == end.anchor)
                        })
                })
                .map(|(id, _)| *id)
                .collect();
            if additions.is_empty() {
                break;
            }
            for id in additions {
                component.insert(id);
                if let Some((start, end)) = sheet.wire_paths.get(&id).and_then(path_terminals) {
                    anchors.extend([start.anchor, end.anchor]);
                }
            }
        }
        let mut isolated = scratch.clone();
        let Some(isolated_sheet) = isolated.sheets.get_mut(sheet_id) else {
            continue;
        };
        isolated_sheet
            .wire_paths
            .retain(|id, _| component.contains(id));
        let snapshot = ConnectivitySnapshot::build(&isolated);
        let pin_count = snapshot
            .nets
            .values()
            .find(|net| net.id == logical || net.logical_members.contains(&logical))
            .map_or(0, |net| net.pins.len());
        if pin_count < 2 {
            ignored_displacements.insert(*seed);
            continue;
        }
        let mut obstacles = copper_obstacles_excluding(scratch, sheet_id, &component);
        obstacles.extend_from_slice(&added_copper);
        let (local_commands, local_copper) = reroute_net_avoiding(&isolated, logical, &obstacles)?;
        commands.extend(local_commands);
        added_copper.extend(local_copper);
        rebuilt_collision_paths.extend(component);
    }
    for path_id in &ignored_displacements {
        displaced_foreign.remove(path_id);
        seen.remove(path_id);
    }

    // Materialize hops only after the component scope is complete: routing
    // needs the full rewrite set before it can classify old versus live copper.
    let mut hops: Vec<PathHop> = Vec::with_capacity(seen.len());
    for path_id in displaced_foreign
        .iter()
        .chain(seen.difference(&displaced_foreign))
    {
        if rebuilt_collision_paths.contains(path_id) {
            continue;
        }
        if let Some(path) = sheet.wire_paths.get(path_id) {
            let Some((start_ep, end_ep)) = path_terminals(path) else {
                continue;
            };
            let (start, start_exit, start_pin, mut start_bodies) = endpoint(&start_ep);
            let (end, end_exit, end_pin, end_bodies) = endpoint(&end_ep);
            start_bodies.extend(end_bodies);
            let own_pins: Vec<PinIdentity> = start_pin.into_iter().chain(end_pin).collect();

            // Only this path's actual endpoint pins are "own" pins. Shared
            // generated grouping must never make a coincident pin on another
            // path exempt from foreign-pin avoidance (#774).
            // Rebuild each endpoint symbol body ONCE with every legitimate
            // component exit punched out. Stacking one separately-notched
            // copy per pin is incorrect: the copies overlap and each fills
            // the other pin's hole. Include this hop's free/junction ends too
            // when they sit inside an owning body (generated trees can split
            // a pin arm at such a structural node).
            start_bodies.clear();
            let endpoint_symbols: BTreeSet<_> = own_pins.iter().map(|pin| pin.symbol).collect();
            for symbol_id in endpoint_symbols {
                let Some(instance) = sheet.symbols.get(&symbol_id) else {
                    continue;
                };
                let Some(body) = instance.absolute_body_rect() else {
                    continue;
                };
                let mut holes: Vec<Point> = own_pins
                    .iter()
                    .filter(|pin| pin.symbol == symbol_id)
                    .filter_map(|pin| instance.absolute_pin_position(&pin.key))
                    .collect();
                holes.extend(
                    [start, end]
                        .into_iter()
                        .filter(|point| body.contains(*point)),
                );
                let mut pieces = vec![body];
                for hole in holes {
                    pieces = pieces
                        .into_iter()
                        .flat_map(|piece| {
                            rect_minus(piece, Rect::new(hole, hole).expanded(spacing))
                        })
                        .collect();
                }
                start_bodies.extend(pieces);
            }
            hops.push(PathHop {
                path_id: *path_id,
                start,
                start_exit,
                end,
                end_exit,
                start_anchor: start_ep.anchor,
                end_anchor: end_ep.anchor,
                own_pins,
                endpoint_bodies: start_bodies,
                net: path.logical_net,
            });
        }
    }

    let mut rewritten = rebuilt_collision_paths;
    for hop in &hops {
        // Keep not-yet-routed incident paths as obstacles. Excluding the whole
        // gesture up front lets the first route occupy copper that a later
        // route still owns; when that later route is rebuilt the two can end
        // on each other and accidentally short. Only the current path and
        // paths already replaced are stale. Their fresh replacements live in
        // `added_copper` and remain obstacles for every subsequent hop.
        let mut excluded = rewritten.clone();
        excluded.insert(hop.path_id);
        if displaced_foreign.contains(&hop.path_id) {
            // This stationary path is being displaced specifically because a
            // moved pin now sits on its old copper. Every path attached to
            // that moved pin is stale geometry for this first repair pass;
            // keeping it as an obstacle makes the displacement impossible.
            // Its fresh replacement is routed afterwards and sees this
            // path's newly-added copper (#774).
            excluded.extend(seen.iter().copied());
        }
        let copper = copper_obstacles_excluding(scratch, sheet_id, &excluded);
        let mut index = base_index.clone();
        for pin in &hop.own_pins {
            index.remove(symbol_obstacle_id(pin.symbol));
        }
        let foreign_pins = foreign_pin_obstacles(sheet, &hop.own_pins);
        let occupied_standoffs: Vec<Rect> = copper
            .iter()
            .chain(&added_copper)
            .chain(&foreign_pins)
            .copied()
            .collect();
        let start = hop.start_exit.map_or_else(
            || RouteEndpoint::free(hop.start),
            |exit| {
                pin_endpoint_unless_standoff_is_blocked(
                    hop.start,
                    exit,
                    spacing,
                    &occupied_standoffs,
                )
            },
        );
        let end = hop.end_exit.map_or_else(
            || RouteEndpoint::free(hop.end),
            |exit| {
                pin_endpoint_unless_standoff_is_blocked(hop.end, exit, spacing, &occupied_standoffs)
            },
        );
        let routed = route_hop_degrading(
            &index,
            sheet.grid,
            start,
            end,
            &foreign_pins,
            &copper,
            &added_copper,
            &hop.endpoint_bodies,
        );
        let points = match routed {
            Ok(points) => points,
            Err(original) if displaced_foreign.contains(&hop.path_id) => {
                let offsets = [
                    spacing,
                    -spacing,
                    spacing * 2,
                    -spacing * 2,
                    spacing * 3,
                    -spacing * 3,
                    spacing * 4,
                    -spacing * 4,
                    spacing * 6,
                    -spacing * 6,
                    spacing * 8,
                    -spacing * 8,
                    spacing * 16,
                    -spacing * 16,
                    spacing * 32,
                    -spacing * 32,
                ];
                let mut repair = None;
                for offset in offsets {
                    let mut candidates = Vec::new();
                    if hop.start.y == hop.end.y {
                        candidates.push(vec![
                            hop.start,
                            Point::new(hop.start.x, hop.start.y + offset),
                            Point::new(hop.end.x, hop.end.y + offset),
                            hop.end,
                        ]);
                        for margin in [spacing, spacing * 2, spacing * 4, spacing * 8, spacing * 16]
                        {
                            let direction = (hop.start.x - hop.end.x).signum();
                            candidates.push(vec![
                                hop.start,
                                Point::new(hop.start.x + direction * margin, hop.start.y),
                                Point::new(hop.start.x + direction * margin, hop.start.y + offset),
                                Point::new(hop.end.x, hop.end.y + offset),
                                hop.end,
                            ]);
                            candidates.push(vec![
                                hop.start,
                                Point::new(hop.start.x, hop.start.y + offset),
                                Point::new(hop.end.x - direction * margin, hop.end.y + offset),
                                Point::new(hop.end.x - direction * margin, hop.end.y),
                                hop.end,
                            ]);
                            candidates.push(vec![
                                hop.start,
                                Point::new(hop.start.x + direction * margin, hop.start.y),
                                Point::new(hop.start.x + direction * margin, hop.start.y + offset),
                                Point::new(hop.end.x - direction * margin, hop.end.y + offset),
                                Point::new(hop.end.x - direction * margin, hop.end.y),
                                hop.end,
                            ]);
                        }
                    } else if hop.start.x == hop.end.x {
                        candidates.push(vec![
                            hop.start,
                            Point::new(hop.start.x + offset, hop.start.y),
                            Point::new(hop.end.x + offset, hop.end.y),
                            hop.end,
                        ]);
                        for margin in [spacing, spacing * 2, spacing * 4, spacing * 8, spacing * 16]
                        {
                            let direction = (hop.start.y - hop.end.y).signum();
                            candidates.push(vec![
                                hop.start,
                                Point::new(hop.start.x, hop.start.y + direction * margin),
                                Point::new(hop.start.x + offset, hop.start.y + direction * margin),
                                Point::new(hop.end.x + offset, hop.end.y),
                                hop.end,
                            ]);
                            candidates.push(vec![
                                hop.start,
                                Point::new(hop.start.x + offset, hop.start.y),
                                Point::new(hop.end.x + offset, hop.end.y - direction * margin),
                                Point::new(hop.end.x, hop.end.y - direction * margin),
                                hop.end,
                            ]);
                            candidates.push(vec![
                                hop.start,
                                Point::new(hop.start.x, hop.start.y + direction * margin),
                                Point::new(hop.start.x + offset, hop.start.y + direction * margin),
                                Point::new(hop.end.x + offset, hop.end.y - direction * margin),
                                Point::new(hop.end.x, hop.end.y - direction * margin),
                                hop.end,
                            ]);
                        }
                    } else {
                        continue;
                    }
                    for candidate in candidates {
                        let hits_body = candidate.windows(2).any(|pair| {
                            let segment = Rect::new(pair[0], pair[1]);
                            hop.endpoint_bodies
                                .iter()
                                .any(|body| segment.intersects(*body))
                        });
                        if hits_body {
                            continue;
                        }
                        let mut live_copper = copper.clone();
                        live_copper.extend_from_slice(&added_copper);
                        if let Ok(candidate) = safe_lenient_route(
                            hop.start,
                            hop.end,
                            candidate,
                            &foreign_pins,
                            &live_copper,
                            spacing,
                        ) {
                            repair = Some(candidate);
                            break;
                        }
                    }
                    if repair.is_some() {
                        break;
                    }
                }
                repair.ok_or(original)?
            }
            Err(error) => {
                let transformed_is_orthogonal =
                    sheet.wire_paths.get(&hop.path_id).is_some_and(|path| {
                        path.edges.values().all(|edge| {
                            edge.start.position.x == edge.end.position.x
                                || edge.start.position.y == edge.end.position.y
                        })
                    });
                if transformed_is_orthogonal {
                    // `MoveSymbols` already produced a valid local rubber-band
                    // route. Refusing the entire drag is worse than retaining
                    // that orthogonal path when obstacle-aware cleanup has no
                    // legal improvement (notably dense drag-out/back scenes).
                    continue;
                }
                return Err(error);
            }
        };
        let new_path = build_terminal_path(
            hop.path_id,
            hop.net,
            &points,
            hop.start_anchor.clone(),
            hop.end_anchor.clone(),
        );
        added_copper.extend(
            new_path
                .edges
                .values()
                .map(|edge| Rect::new(edge.start.position, edge.end.position)),
        );
        commands.push(Command::PutWirePath {
            sheet: sheet_id.clone(),
            path: new_path,
        });
        rewritten.insert(hop.path_id);
    }
    Ok(commands)
}

/// Every wire edge's obstacle rect on `sheet_id`, except edges belonging to a
/// path in `exclude` (board #562). Shared base for both interactive reroute
/// paths: the multi-pin net reroute excludes every path of the net(s) about
/// to be replaced (own-net copper is never an obstacle to itself), and the
/// single-pin terminal reroute excludes every path it is about to overwrite
/// (board #562 review, B1).
///
/// Bus paths are deliberately NOT obstacles here — only `sheet.wire_paths`
/// (plain copper) is walked, the same limitation board #554's own generated-
/// wiring obstacle set has (`SchematicEditor::generated_route`'s `copper` is
/// built from `self.wire_segments` alone; see tokito#554 for the symmetry).
/// A bus trunk is not copper a net can short against the way a foreign wire
/// is, so this mirrors, rather than diverges from, the established policy —
/// tracked for future revisit alongside #554, not a #562-specific gap.
fn copper_obstacles_excluding(
    document: &CoreDocument,
    sheet_id: &SheetId,
    exclude: &BTreeSet<WirePathId>,
) -> Vec<Rect> {
    let Some(sheet) = document.sheets.get(sheet_id) else {
        return Vec::new();
    };
    sheet
        .wire_paths
        .iter()
        .filter(|(id, _)| !exclude.contains(id))
        .flat_map(|(_, path)| {
            path.edges
                .values()
                .map(|edge| Rect::new(edge.start.position, edge.end.position))
        })
        .collect()
}

/// Point obstacles for every pin on `sheet` that is not in `own` (board
/// #562/#554). Core's router drops the *whole body* of a symbol owning
/// either routed endpoint so a wire can leave its own pin — which also
/// uncovers that symbol's other pins, and a wire landing on one of those (or
/// on any other symbol's pin) is a short, not a cosmetic flaw. Feeding them
/// in explicitly makes the router route around them instead of producing a
/// path the caller has to throw away.
fn foreign_pin_obstacles(sheet: &Sheet, own: &[PinIdentity]) -> Vec<Rect> {
    let own_set: BTreeSet<PinIdentity> = own.iter().cloned().collect();
    let mut out = Vec::new();
    for symbol in sheet.symbols.values() {
        for key in &symbol.pin_order {
            let identity = PinIdentity {
                symbol: symbol.id,
                key: key.clone(),
            };
            if own_set.contains(&identity) {
                continue;
            }
            if let Some(position) = symbol.absolute_pin_position(key) {
                out.push(Rect::new(position, position));
            }
        }
    }
    out
}

/// `body` minus an inclusive `hole`, as up to four disjoint sub-rects.
///
/// `Rect` bounds are inclusive on both ends (`Rect::contains` uses `<=`), so
/// each slab stops one unit short of the hole rather than at it.
fn rect_minus(body: Rect, hole: Rect) -> Vec<Rect> {
    if !body.intersects(hole) {
        return vec![body];
    }
    let mut out = Vec::with_capacity(4);
    // Full-width slabs above and below the hole.
    if hole.min.y > body.min.y {
        out.push(Rect::new(
            body.min,
            Point::new(body.max.x, hole.min.y.saturating_sub(1)),
        ));
    }
    if hole.max.y < body.max.y {
        out.push(Rect::new(
            Point::new(body.min.x, hole.max.y.saturating_add(1)),
            body.max,
        ));
    }
    // Left and right slabs, spanning only the hole's own rows so they do not
    // overlap the slabs above.
    let band_min_y = body.min.y.max(hole.min.y);
    let band_max_y = body.max.y.min(hole.max.y);
    if band_min_y <= band_max_y {
        if hole.min.x > body.min.x {
            out.push(Rect::new(
                Point::new(body.min.x, band_min_y),
                Point::new(hole.min.x.saturating_sub(1), band_max_y),
            ));
        }
        if hole.max.x < body.max.x {
            out.push(Rect::new(
                Point::new(hole.max.x.saturating_add(1), band_min_y),
                Point::new(body.max.x, band_max_y),
            ));
        }
    }
    out
}

/// Body obstacles for a symbol owning one end of the hop being routed, with a
/// notch cut at the pin the wire has to leave from (board #662).
///
/// The reroute must drop `symbol_obstacle_id(sym)` from the index or the wire
/// could never escape its own pin: core stores exactly ONE rect per symbol —
/// the whole body — and a pin sits on that body's edge. Dropping it wholesale
/// is what let a wire cut straight across a 16-pin USB-C connector. For a hop
/// between `R1` and `J1`, `J1` stopped being an obstacle for the entire hop,
/// so the router was free to run right through it.
///
/// #554/#562 already noticed half of this and re-added the uncovered *pins*
/// as point obstacles ([`foreign_pin_obstacles`]) — but only pins, never
/// bodies, and never for the symbols owning the endpoints. This closes the
/// other half: the same body, minus a one-grid-radius hole at the routed pin,
/// so the wire still gets out and the rest of the body stays solid.
fn notched_body_obstacles(
    sheet: &Sheet,
    symbol: crate::core::SymbolId,
    pin: Point,
    spacing: crate::core::Coord,
) -> Vec<Rect> {
    let Some(instance) = sheet.symbols.get(&symbol) else {
        return Vec::new();
    };
    let Some(body) = instance.absolute_body_rect() else {
        return Vec::new();
    };
    // One grid in every direction: frees the pin cell itself and the standoff
    // cell the router needs on whichever side the pin exits, without having to
    // reason about the exit orientation (which mirroring and rotation would
    // otherwise make fiddly to get right).
    let hole = Rect::new(pin, pin).expanded(spacing.max(1));
    rect_minus(body, hole)
}

/// True if the orthogonal polyline `route` (Manhattan-adjacent points) passes
/// through `point`, at an interior point, a bend, or an endpoint. Used as the
/// wire-through-foreign-pin backstop (board #554/#562): this is only
/// consulted after obstacle-aware routing has already failed twice, so it can
/// still coincidentally graze a foreign pin's exact grid point.
fn route_touches_point(route: &[Point], point: Point) -> bool {
    route.windows(2).any(|pair| {
        let (a, b) = (pair[0], pair[1]);
        if a.x == b.x {
            point.x == a.x && point.y >= a.y.min(b.y) && point.y <= a.y.max(b.y)
        } else if a.y == b.y {
            point.y == a.y && point.x >= a.x.min(b.x) && point.x <= a.x.max(b.x)
        } else {
            false
        }
    })
}

/// A copper crossing is safe only when it is a true interior `+` crossing.
/// If a route vertex (a bend or an internal chain endpoint) lands on foreign
/// copper, junction inference can turn the visual touch into a connection.
fn route_has_internal_vertex_on_copper(route: &[Point], copper: &[Rect]) -> bool {
    route
        .iter()
        .skip(1)
        .take(route.len().saturating_sub(2))
        .any(|point| copper.iter().any(|rect| rect.contains(*point)))
}

fn route_touches_foreign_copper_endpoint(
    route: &[Point],
    copper: &[Rect],
    own_start: Point,
    own_end: Point,
) -> bool {
    copper.iter().any(|rect| {
        [rect.min, rect.max].into_iter().any(|point| {
            point != own_start && point != own_end && route_touches_point(route, point)
        })
    })
}

fn safe_lenient_route(
    a: Point,
    b: Point,
    lenient: Vec<Point>,
    foreign_pins: &[Rect],
    foreign_copper: &[Rect],
    spacing: crate::core::Coord,
) -> Result<Vec<Point>, CoreRuntimeError> {
    let safe = |route: &[Point]| {
        !foreign_pins
            .iter()
            .any(|pin| pin.min != a && pin.min != b && route_touches_point(route, pin.min))
            && !route_has_internal_vertex_on_copper(route, foreign_copper)
            && !route_touches_foreign_copper_endpoint(route, foreign_copper, a, b)
    };
    if safe(&lenient) {
        return Ok(lenient);
    }

    // There are two equally short orthogonal Ls between diagonal endpoints.
    // The old fallback tried only the horizontal-first bend, so a single
    // foreign pin on that bend rejected the whole symbol move even when the
    // vertical-first bend was clear. Which bend the preceding A* attempt
    // returned can vary with stable-but-random document UUID ordering, making
    // the same legal gesture flaky across newly-created projects. Try both
    // minimal shapes before declaring the route impossible.
    let mut direct_candidates = vec![manual_terminal_l(a, b)];
    if a.x != b.x && a.y != b.y {
        direct_candidates.push(vec![a, Point::new(a.x, b.y), b]);
    }
    // Dense generated schematics can block both minimal Ls. Search a bounded
    // set of three-bend doglegs on either axis before refusing. Every candidate
    // still passes the same foreign-pin/copper safety predicate above.
    let spacing = spacing.max(1);
    for multiplier in [1, -1, 2, -2, 4, -4, 8, -8, 16, -16, 32, -32] {
        let offset = spacing.saturating_mul(multiplier);
        direct_candidates.push(vec![
            a,
            Point::new(a.x.saturating_add(offset), a.y),
            Point::new(a.x.saturating_add(offset), b.y),
            b,
        ]);
        direct_candidates.push(vec![
            a,
            Point::new(a.x, b.y.saturating_add(offset)),
            Point::new(b.x, b.y.saturating_add(offset)),
            b,
        ]);
    }
    if let Some(direct) = direct_candidates.into_iter().find(|route| safe(route)) {
        Ok(direct)
    } else {
        tracing::warn!(
            start = ?a,
            end = ?b,
            "refusing impossible reroute because every fallback touches a foreign pin or terminates on foreign copper"
        );
        Err(CoreRuntimeError::RouteRefused {
            start_x: a.x,
            start_y: a.y,
            end_x: b.x,
            end_y: b.y,
        })
    }
}

fn pin_endpoint_unless_standoff_is_blocked(
    point: Point,
    orientation: Orientation,
    spacing: crate::core::Coord,
    copper: &[Rect],
) -> RouteEndpoint {
    let vector = orientation.as_vector();
    let standoff = Point::new(
        point.x.saturating_add(vector.dx.saturating_mul(spacing)),
        point.y.saturating_add(vector.dy.saturating_mul(spacing)),
    );
    if copper.iter().any(|rect| rect.contains(standoff)) {
        // The preferred pin-side standoff is already occupied by another net.
        // Forcing it would make the first bend a junction. Let A* turn at the
        // pin instead; the notched endpoint body still prevents routing through
        // the owning symbol.
        RouteEndpoint::free(point)
    } else {
        RouteEndpoint::pin(point, orientation)
    }
}

/// Routes one hop through the core A*, degrading in three documented steps —
/// exactly `SchematicEditor::generated_route`'s policy (board #554), reused
/// here rather than reinvented (board #562):
///
/// 1. Avoid every foreign pin AND every other net's copper — a hard
///    constraint, the cheap way to express GD 2009's crossing *penalty* on a
///    router whose cost function takes no weights. Bounded (board #562
///    review, F1): rejected in favor of step 2 when it costs more than
///    `MAX_DETOUR_FACTOR` times step 2's length — see that const's doc. Board
///    #582: whenever this step is the one taken, a soft-clearance variant is
///    tried first — see [`SOFT_CLEARANCE_SLACK_GRIDS`]'s doc below.
/// 2. Foreign pins only — a copper crossing is accepted (a pure `+` crossing
///    never conducts, M2 invariant) when step 1 has no route, or step 1's
///    route is an unbounded detour per F1 above.
/// 3. Symbol bodies only (`body_index`, unchanged) — the old, pre-#562
///    lenient routing. If even this fails, a plain L between the endpoints.
///
/// Backstop: if step 3's result lands on a foreign pin (the only one of the
/// three that doesn't already forbid it), prefer the plain direct L instead
/// of silently drawing a wire that would conduct onto someone else's pin.
/// The route's own endpoints are exempt from this check — a foreign pin
/// exactly stacked on `a` or `b` (board #560's stacked-same-name-pins case)
/// is not a short, it is the hop's own anchor, and any candidate route
/// necessarily touches it too, so treating it as a hit would downgrade to
/// the plain L pointlessly every single time.
fn route_hop_degrading(
    body_index: &SpatialIndex,
    grid: Grid,
    start: RouteEndpoint,
    end: RouteEndpoint,
    foreign_pins: &[Rect],
    base_copper: &[Rect],
    gesture_copper: &[Rect],
    endpoint_bodies: &[Rect],
) -> Result<Vec<Point>, CoreRuntimeError> {
    let (a, b) = (start.point, end.point);
    // `pad` inflates each COPPER rect via `Rect::expanded` (board #582) AFTER
    // the own-endpoint skip check below, which always runs against the
    // ORIGINAL rect. Padding first and checking containment second would
    // make an obstacle merely close to (not originally touching) our own
    // endpoint get inflated until it touches that endpoint and then get
    // skipped entirely — silently dropping a real, nearby obstacle instead
    // of just nudging around it. Checking against the original rect first
    // preserves the exact skip semantics `route_hop_degrading`'s other
    // (unpadded) callers already rely on. Pins are never padded here (kept
    // as a separate `pins` list, always inserted at their exact extent): a
    // symbol's own pins can sit only one grid apart from each other (this
    // fixture's four-sided layout does), so inflating a FOREIGN pin by a
    // full grid can swallow the mandatory one-grid exit standoff of a
    // neighboring pin on the very same symbol. Because the padded attempt
    // below is wrapped in `Option` with an unconditional fallback to the
    // already-accepted strict route, this could only ever FORFEIT the
    // soft-clearance preference for that hop (falling back to the
    // 1-grid-clearance strict route) — never break routing or produce
    // `NoPath` — but it is still worth avoiding: copper never sits that
    // close to a pin by construction, so there is no reason to give up the
    // preference over it.
    let try_route = |pins: &[Rect],
                     copper: &[Rect],
                     bodies: &[Rect],
                     pad: crate::core::Coord,
                     length_limit: Option<u64>|
     -> Option<Vec<Point>> {
        #[cfg(test)]
        if pad > 0 {
            tests::PADDED_SEARCH_LIMIT.set(Some(length_limit));
        }
        let mut index = body_index.clone();
        let mut offset = 0usize;
        // Endpoint-symbol bodies (board #662), notched at the routed pins by
        // the caller. Inserted on the same own-endpoint skip rule as
        // everything else: a body that still swallowed one of our own
        // endpoints would make the hop trivially unsatisfiable.
        for rect in bodies {
            if rect.contains(a) || rect.contains(b) {
                continue;
            }
            let id = ObstacleId(uuid::Uuid::from_u128(
                REROUTE_OBSTACLE_NAMESPACE | offset as u128,
            ));
            offset += 1;
            if index.insert(id, *rect).is_err() {
                return None;
            }
        }
        for rect in pins {
            if rect.contains(a) || rect.contains(b) {
                continue;
            }
            let id = ObstacleId(uuid::Uuid::from_u128(
                REROUTE_OBSTACLE_NAMESPACE | offset as u128,
            ));
            offset += 1;
            if index.insert(id, *rect).is_err() {
                return None;
            }
        }
        for rect in copper {
            // Copper may legitimately terminate at this path's free/junction
            // endpoint. Dropping that WHOLE obstacle lets the new route leave
            // the node by retracing the foreign arm, creating duplicate
            // opposite-direction segments. Cut only the exact endpoint cell
            // out and keep the rest of the arm solid (#774).
            let mut pieces = vec![*rect];
            for point in [a, b] {
                pieces = pieces
                    .into_iter()
                    .flat_map(|piece| {
                        if piece.contains(point) {
                            rect_minus(piece, Rect::new(point, point))
                        } else {
                            vec![piece]
                        }
                    })
                    .collect();
            }
            for piece in pieces {
                let id = ObstacleId(uuid::Uuid::from_u128(
                    REROUTE_OBSTACLE_NAMESPACE | offset as u128,
                ));
                offset += 1;
                let insert_rect = if pad > 0 { piece.expanded(pad) } else { piece };
                if index.insert(id, insert_rect).is_err() {
                    return None;
                }
            }
        }
        if let Some(limit) = length_limit {
            for wall in route_search_walls(a, b, limit)? {
                let id = ObstacleId(uuid::Uuid::from_u128(
                    REROUTE_OBSTACLE_NAMESPACE | offset as u128,
                ));
                offset += 1;
                index.insert(id, wall).ok()?;
            }
        }
        let request = RouteRequest::new(start, end, grid);
        route(request, &index).ok()
    };

    let mut clean_copper = base_copper.to_vec();
    clean_copper.extend_from_slice(gesture_copper);
    // Compute step 2 first, not only after step 1 fails: it both measures a
    // successful strict detour and bounds that preference's search before
    // spending work on routes the length policy would reject (#1006).
    //
    // `endpoint_bodies` is honoured here too (board #662): "crossing" has
    // always meant *copper* crossing, and letting a wire cut through a part
    // to save length was never the intended escape hatch.
    let crossing = try_route(foreign_pins, &[], endpoint_bodies, 0, None).filter(|route| {
        !route_has_internal_vertex_on_copper(route, &clean_copper)
            && !route_touches_foreign_copper_endpoint(route, &clean_copper, a, b)
    });
    let strict_limit = crossing.as_ref().map(|alternative| {
        MAX_DETOUR_FACTOR
            .saturating_mul(route_length(alternative).max(1))
            .min(max_detour_over_direct(a, b))
    });
    let strict = try_route(
        foreign_pins,
        &clean_copper,
        endpoint_bodies,
        0,
        strict_limit,
    );
    if let Some(points) = &strict {
        let within_bound = match &crossing {
            Some(alt) => {
                let strict_len = route_length(points);
                // Bounded against the crossing-allowed alternative AND against
                // the straight-line minimum. tokito#667: the first bound alone
                // is not enough, because it is relative to a route that can
                // itself already be inflated — and when the alternative is
                // *optimal* the cap is at its most generous exactly where the
                // detour is least justified. Measured on the #667 drag
                // fixture: `strict=1280 crossing=720 manhattan=720 cap=1440`
                // sailed through, as did `strict=560 crossing=320
                // manhattan=160` — 3.5x the minimum.
                //
                // Crossing another net's copper is ordinary in a schematic and
                // reads fine; a wire that wanders to avoid touching one does
                // not. Past this ratio the crossing is the better drawing.
                strict_len <= MAX_DETOUR_FACTOR.saturating_mul(route_length(alt).max(1))
                    && strict_len <= max_detour_over_direct(a, b)
            }
            // No crossing-allowed alternative exists either; step 1's route
            // is the only route there is.
            None => true,
        };
        if within_bound {
            // Board #582: a bare hard-avoidance route has no reason to keep
            // any standoff from foreign copper beyond "not literally
            // touching it" — measured live as a symbol dragged repeatedly
            // producing routes that hug another net's copper exactly one
            // grid away for long runs ("crowding"). libavoid (Wybrow et al.,
            // GD 2009) has an explicit post-hoc *nudging* pass that spreads
            // settled routes apart; this router has no such pass, so the
            // buffer is requested up front instead, cheaply: retry the SAME
            // step-1 obstacle set with every COPPER rect inflated by one grid
            // (`pad = spacing`, see `try_route`'s own doc for why pins are
            // excluded from padding and why the own-endpoint skip check still
            // uses each obstacle's ORIGINAL extent). This is a PREFERENCE,
            // not a second hard constraint: it is only taken when it does not
            // cost much extra (`SOFT_CLEARANCE_SLACK_GRIDS`) and it always
            // falls back to the already-accepted strict route otherwise.
            //
            // Board #592 review (F1): the slack check alone is not enough —
            // `strict_len` can itself already sit right at F1's
            // `MAX_DETOUR_FACTOR` cap (the `within_bound` check above is
            // `<=`, not `<`), and adding `SOFT_CLEARANCE_SLACK_GRIDS` more on
            // top of THAT can push the padded route past the cap (measured:
            // 145/40,000 probed geometries landed up to 2.5x the
            // crossing-allowed length against a 2x cap). #569's detour cap is
            // load-bearing (F1 in that review) and this preference must never
            // reopen it, so padded acceptance is re-checked against the exact
            // same crossing bound the strict route was, not just the slack —
            // it can only ever produce an equal-or-better-spaced route than
            // the strict one, never a worse-or-longer one by more than the
            // slack AND never one that breaches the detour cap, and never
            // changes whether a route exists at all.
            let spacing = grid.spacing();
            let slack_limit = route_length(points)
                .saturating_add(SOFT_CLEARANCE_SLACK_GRIDS.saturating_mul(spacing.max(1) as u64));
            // The strict route is already accepted. Even without a safe
            // crossing, padding can never justify looking beyond its slack.
            let padded_limit = crossing.as_ref().map_or(slack_limit, |alternative| {
                slack_limit.min(MAX_DETOUR_FACTOR.saturating_mul(route_length(alternative).max(1)))
            });
            if let Some(padded) = try_route(
                foreign_pins,
                &clean_copper,
                endpoint_bodies,
                spacing,
                Some(padded_limit),
            ) {
                let padded_len = route_length(&padded);
                let within_slack = padded_len <= slack_limit;
                let within_detour_cap = crossing.as_ref().is_none_or(|alt| {
                    padded_len <= MAX_DETOUR_FACTOR.saturating_mul(route_length(alt).max(1))
                });
                if within_slack && within_detour_cap {
                    return Ok(padded);
                }
            }
            return Ok(points.clone());
        }
    }
    if let Some(points) = crossing {
        return Ok(points);
    }
    // Last resort drops EVERYTHING, endpoint bodies included (board #662).
    // Keeping them here would be the one change that could turn a hop that
    // routes today into one that does not; this tier exists precisely to
    // guarantee a wire always appears, so body-awareness stops at the two
    // preferred tiers above and routability is unchanged.
    let lenient = try_route(&[], &[], &[], 0, None).unwrap_or_else(|| {
        tracing::warn!(
            start = ?a,
            end = ?b,
            "route_hop_degrading: no route found even with every obstacle \
             dropped; falling back to a plain L between the endpoints \
             (full refusal UX tracked by tokito#571)"
        );
        manual_terminal_l(a, b)
    });
    safe_lenient_route(a, b, lenient, foreign_pins, &clean_copper, grid.spacing())
}

/// Total Manhattan length of an orthogonal polyline — the cost measure
/// `MAX_DETOUR_FACTOR` compares (board #562 review, F1).
fn route_length(points: &[Point]) -> u64 {
    points
        .windows(2)
        .map(|pair| manhattan(pair[0], pair[1]))
        .sum()
}

fn manhattan(a: Point, b: Point) -> u64 {
    a.x.abs_diff(b.x).saturating_add(a.y.abs_diff(b.y))
}

/// `crate::core::reroute_net` (engine.rs), reimplemented with the
/// obstacle model board #554 gave the generated-wiring path (board #562):
/// foreign pins and other nets' existing copper join the router's obstacle
/// set, not just symbol bodies. `obstacle_copper` is caller-supplied so a
/// multi-net gesture reroute can accumulate — the second net rerouted sees
/// the first net's fresh copper. Returns the emitted commands AND the
/// obstacle rects for the copper this call just laid down, so the caller can
/// fold them into `obstacle_copper` for the next net.
///
/// Built entirely from core's PUBLIC building blocks
/// (`ConnectivitySnapshot::build`, `build_obstacle_index`, `route`,
/// `symbol_obstacle_id`, `Command::{Remove,Put}WirePath`,
/// `minimum_spanning_hops`) plus the small orchestration helper above
/// (`route_hop_degrading`) — core's own `reroute_net` orchestration is
/// mirrored, not invented, because its own obstacle set can't be extended
/// from outside the crate. The repo used to carry three separate MST-over-
/// pins implementations (core's own, this mirror's, and `generated_wiring`'s
/// Kruskal); tokito-schematic-core#9 collapsed them to one by making core's
/// `minimum_spanning_hops` `pub` and decoupling it from `PinIdentity`/
/// `Orientation` down to plain `Point`s (tokito-schematic-core v0.4.4,
/// tokito#667) — this mirror and `generated_wiring::spanning_hops` both call
/// it directly now instead of re-deriving it.
#[cfg_attr(not(test), allow(dead_code))]
fn reroute_net_avoiding(
    document: &CoreDocument,
    net: NetId,
    obstacle_copper: &[Rect],
) -> Result<(Vec<Command>, Vec<Rect>), CoreRuntimeError> {
    let snapshot = ConnectivitySnapshot::build(document);
    let Some(resolved) = snapshot
        .nets
        .values()
        .find(|candidate| candidate.id == net || candidate.logical_members.contains(&net))
    else {
        return Ok((Vec::new(), Vec::new()));
    };

    let mut pins: Vec<(PinIdentity, Point, Orientation)> = Vec::new();
    let mut sheet_id: Option<SheetId> = resolved.paths.iter().next().map(|(s, _)| s.clone());
    for identity in &resolved.pins {
        let Some(instance) = document.symbol(identity.symbol) else {
            continue;
        };
        let Some(position) = instance.absolute_pin_position(&identity.key) else {
            continue;
        };
        let Some(pin) = instance.pins.get(&identity.key) else {
            continue;
        };
        let exit = pin
            .orientation
            .transformed(instance.mirror, instance.rotation);
        if sheet_id.is_none() {
            sheet_id = document.sheet_id_of_symbol(identity.symbol).cloned();
        }
        pins.push((identity.clone(), position, exit));
    }
    let Some(sheet_id) = sheet_id else {
        return Ok((Vec::new(), Vec::new()));
    };
    let Some(sheet) = document.sheets.get(&sheet_id) else {
        return Ok((Vec::new(), Vec::new()));
    };

    let mut commands = Vec::new();
    for (path_sheet, path_id) in &resolved.paths {
        commands.push(Command::RemoveWirePath {
            sheet: path_sheet.clone(),
            path: *path_id,
        });
    }
    if pins.len() < 2 {
        return Ok((commands, Vec::new()));
    }
    pins.sort_by(|a, b| a.0.cmp(&b.0));

    let own_pins: Vec<PinIdentity> = pins.iter().map(|(id, _, _)| id.clone()).collect();
    let foreign_pins = foreign_pin_obstacles(sheet, &own_pins);

    let spacing = sheet.grid.spacing().max(1);
    let base_index = build_obstacle_index(sheet, spacing)
        .unwrap_or_else(|_| SpatialIndex::new(spacing).expect("positive bucket size"));
    let net_field = document.logical_nets.contains_key(&net).then_some(net);

    let mut added_copper: Vec<Rect> = Vec::new();
    let pin_points: Vec<Point> = pins.iter().map(|(_, point, _)| *point).collect();
    for (a, b) in crate::core::minimum_spanning_hops(&pin_points) {
        let (id_a, pos_a, exit_a) = &pins[a];
        let (id_b, pos_b, exit_b) = &pins[b];

        let mut hop_index = base_index.clone();
        hop_index.remove(symbol_obstacle_id(id_a.symbol));
        hop_index.remove(symbol_obstacle_id(id_b.symbol));

        // Board #662: the two removes above are mandatory — core keeps one
        // rect per symbol (the whole body) and a pin sits on its edge, so a
        // wire could not leave its own pin otherwise. But dropping them
        // wholesale also made both endpoint symbols freely crossable for the
        // whole hop, which is how a wire ended up drawn straight through a
        // USB-C connector. Hand the same bodies back with a hole punched at
        // the two pins actually being routed.
        let mut endpoint_bodies = notched_body_obstacles(sheet, id_a.symbol, *pos_a, spacing);
        endpoint_bodies.extend(notched_body_obstacles(sheet, id_b.symbol, *pos_b, spacing));

        let start =
            pin_endpoint_unless_standoff_is_blocked(*pos_a, *exit_a, spacing, obstacle_copper);
        let end =
            pin_endpoint_unless_standoff_is_blocked(*pos_b, *exit_b, spacing, obstacle_copper);
        let points = route_hop_degrading(
            &hop_index,
            sheet.grid,
            start,
            end,
            &foreign_pins,
            obstacle_copper,
            &added_copper,
            &endpoint_bodies,
        )?;

        let path_id = WirePathId::new(uuid::Uuid::new_v5(
            &TERMINAL_REROUTE_NS,
            format!(
                "net-reroute-path:{net}:{}:{}:{}:{}",
                id_a.symbol, id_a.key, id_b.symbol, id_b.key
            )
            .as_bytes(),
        ));
        let start_anchor = Anchor::Pin(PinAnchor {
            symbol_id: id_a.symbol,
            pin: id_a.key.clone(),
            legacy: None,
        });
        let end_anchor = Anchor::Pin(PinAnchor {
            symbol_id: id_b.symbol,
            pin: id_b.key.clone(),
            legacy: None,
        });
        let path = build_terminal_path(path_id, net_field, &points, start_anchor, end_anchor);
        for edge in path.edges.values() {
            added_copper.push(Rect::new(edge.start.position, edge.end.position));
        }
        commands.push(Command::PutWirePath {
            sheet: sheet_id.clone(),
            path,
        });
    }
    Ok((commands, added_copper))
}

/// A supplied exit orientation yields a pin standoff; otherwise the endpoint is
/// a free grid point.
fn route_endpoint(
    point: crate::core::Point,
    exit: Option<crate::core::Orientation>,
) -> crate::core::RouteEndpoint {
    match exit {
        Some(orientation) => crate::core::RouteEndpoint::pin(point, orientation),
        None => crate::core::RouteEndpoint::free(point),
    }
}

/// The id of a canonical symbol owning a pin sitting exactly at `point`, if any,
/// so its body can be dropped from the obstacle set while routing out of it.
fn symbol_owning_pin_at(
    sheet: &crate::core::Sheet,
    point: crate::core::Point,
) -> Option<crate::core::SymbolId> {
    sheet.symbols.values().find_map(|symbol| {
        symbol
            .pin_order
            .iter()
            .any(|key| symbol.absolute_pin_position(key) == Some(point))
            .then_some(symbol.id)
    })
}

fn manual_terminal_l(a: crate::core::Point, b: crate::core::Point) -> Vec<crate::core::Point> {
    use crate::core::Point;
    if a.x == b.x || a.y == b.y {
        vec![a, b]
    } else {
        vec![a, Point::new(b.x, a.y), b]
    }
}

/// Builds a wire path from routed points, preserving the given anchor at each
/// end; interior bends become deterministic `Free` nodes that `PutWirePath`
/// vivifies. Despite the name, both anchors need not be a pin+terminal pair —
/// `reroute_net_avoiding` (board #562) reuses this for pin-to-pin net-reroute
/// hops too; the function itself is anchor-agnostic.
fn build_terminal_path(
    path_id: crate::core::WirePathId,
    net: Option<NetId>,
    points: &[crate::core::Point],
    pin_anchor: crate::core::Anchor,
    terminal_anchor: crate::core::Anchor,
) -> crate::core::WirePath {
    use crate::core::{normalize, Anchor, NodeId, WireEdge, WireEdgeId, WireEndpoint, WirePath};
    use std::collections::BTreeMap;

    let normalized = normalize(points.to_vec());
    let last = normalized.len().saturating_sub(1);
    let mut endpoints: Vec<WireEndpoint> = Vec::with_capacity(normalized.len().max(2));
    for (i, point) in normalized.iter().enumerate() {
        let anchor = if i == 0 {
            pin_anchor.clone()
        } else if i == last {
            terminal_anchor.clone()
        } else {
            Anchor::Free(NodeId::new(uuid::Uuid::new_v5(
                &TERMINAL_REROUTE_NS,
                format!("bend:{path_id}:{i}:{}:{}", point.x, point.y).as_bytes(),
            )))
        };
        endpoints.push(WireEndpoint {
            position: *point,
            anchor,
        });
    }
    if endpoints.len() < 2 {
        endpoints = vec![
            WireEndpoint {
                position: normalized
                    .first()
                    .copied()
                    .unwrap_or(crate::core::Point::ORIGIN),
                anchor: pin_anchor,
            },
            WireEndpoint {
                position: normalized
                    .last()
                    .copied()
                    .unwrap_or(crate::core::Point::ORIGIN),
                anchor: terminal_anchor,
            },
        ];
    }

    let mut edges = BTreeMap::new();
    let mut edge_order = Vec::new();
    for window in endpoints.windows(2) {
        let start = window[0].clone();
        let end = window[1].clone();
        let edge_id = WireEdgeId::new(uuid::Uuid::new_v5(
            &TERMINAL_REROUTE_NS,
            format!(
                "edge:{path_id}:{}:{}:{}:{}",
                start.position.x, start.position.y, end.position.x, end.position.y
            )
            .as_bytes(),
        ));
        edges.insert(
            edge_id,
            WireEdge {
                id: edge_id,
                start,
                end,
            },
        );
        edge_order.push(edge_id);
    }
    WirePath {
        id: path_id,
        logical_net: net,
        edges,
        edge_order,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{DocumentPoint, DocumentWireSegment, DEFAULT_SHEET_ID};
    use crate::ops::schematic::{SchematicKey, SchematicOp};
    use crate::ops::undo::{Direction, SkipWhy};
    use crate::ops::{apply as apply_ops, VersionCheck};
    use std::time::{Duration, Instant};

    /// A save's own writes count as queued when every earlier local write is
    /// (cloud sync D17).
    #[test]
    fn a_saves_own_writes_count_as_queued() {
        let mut core =
            EditorCore::from_v2(&crate::engine::editor::op_capture::tests_support::fixture())
                .unwrap();
        core.set_queueing(true);
        let confirmed = core.document().clone();
        core.start_replica(&confirmed, 0);
        core.note_queued(core.local_clock());
        let mut saved = core.export_v2().unwrap();
        saved.symbols[0]
            .fields
            .insert("MPN".into(), "STAMPED".into());
        core.publish_saved_v2(&saved).unwrap();
        assert_eq!(core.local_clock(), 1);
        assert_eq!(core.replica().unwrap().queued_through(), core.local_clock());
        assert!(core.take_captured_edits().is_empty());
    }

    #[test]
    fn a_saves_own_writes_wait_behind_an_unqueued_edit() {
        let mut core =
            EditorCore::from_v2(&crate::engine::editor::op_capture::tests_support::fixture())
                .unwrap();
        core.set_queueing(true);
        let confirmed = core.document().clone();
        core.start_replica(&confirmed, 0);
        let mut edited = core.export_v2().unwrap();
        edited.symbols[0].value = Some("47k".into());
        core.commit_v2(&edited).unwrap();
        // A save took the edit and could only mark the design: drained, not queued.
        core.discard_captured();
        let mut saved = core.export_v2().unwrap();
        saved.symbols[0]
            .fields
            .insert("MPN".into(), "STAMPED".into());
        core.publish_saved_v2(&saved).unwrap();
        assert_eq!(core.local_clock(), 2);
        assert_eq!(core.replica().unwrap().queued_through(), 0);
        assert!(core.take_captured_edits().is_empty(), "the save queued it");
    }

    /// A save's own writes are not captured again, but they still fold into
    /// the newest undo step, so one undo lands where the step started,
    /// the save's stamp taken back with it (cloud sync D17; doc-ops
    /// `an_adoption_folds_into_the_newest_step`).
    #[test]
    fn a_saves_own_writes_still_fold_into_the_undo_step() {
        let mut core =
            EditorCore::from_v2(&crate::engine::editor::op_capture::tests_support::fixture())
                .unwrap();
        core.set_queueing(true);
        let before = core.export_v2().unwrap();
        let mut edited = before.clone();
        edited.symbols[0].value = Some("47k".into());
        core.commit_v2(&edited).unwrap();
        // The save took the edit.
        core.discard_captured();
        let mut saved = core.export_v2().unwrap();
        saved.symbols[0]
            .fields
            .insert("MPN".into(), "STAMPED".into());
        core.publish_saved_v2(&saved).unwrap();
        assert_eq!(core.undo_len(), 1, "the save adds no step of its own");
        core.undo().unwrap().expect("the edit undoes");
        let after = core.export_v2().unwrap();
        assert_eq!(after.symbols[0].value, before.symbols[0].value);
        assert_eq!(
            after.symbols[0].fields.get("MPN"),
            before.symbols[0].fields.get("MPN"),
            "the save's stamp folded into the step: one undo takes it back too"
        );
    }

    std::thread_local! {
        // Unattempted, attempted without a length bound, or attempted with one.
        pub(super) static PADDED_SEARCH_LIMIT: std::cell::Cell<Option<Option<u64>>> =
            const { std::cell::Cell::new(None) };
    }

    #[test]
    fn search_walls_preserve_every_point_within_the_accepted_route_budget_1006() {
        for (a, b) in [
            (Point::new(-80, -40), Point::new(80, 120)),
            (Point::new(80, 120), Point::new(-80, -40)),
            (Point::ORIGIN, Point::new(160, 0)),
            (Point::ORIGIN, Point::ORIGIN),
        ] {
            let minimum = a.x.abs_diff(b.x) + a.y.abs_diff(b.y);
            for extra in [0, 1, 40, 80, 160] {
                let limit = minimum + extra;
                let walls = route_search_walls(a, b, limit).unwrap();
                for x in (-400i64..=400).step_by(20) {
                    for y in (-400i64..=400).step_by(20) {
                        let cost =
                            a.x.abs_diff(x) + a.y.abs_diff(y) + b.x.abs_diff(x) + b.y.abs_diff(y);
                        if cost <= limit {
                            let p = Point::new(x, y);
                            assert!(walls.iter().all(|wall| !wall.contains(p)));
                            assert!(x > walls[2].min.x && x < walls[3].max.x);
                            assert!(y > walls[0].min.y && y < walls[1].max.y);
                        }
                    }
                }
            }
        }
        assert!(route_search_walls(Point::ORIGIN, Point::new(80, 0), 79).is_none());
        assert!(route_search_walls(Point::new(i64::MIN, 0), Point::ORIGIN, u64::MAX).is_none());
    }

    #[test]
    fn search_walls_stop_an_impossible_preference_without_escaping_1006() {
        let a = Point::ORIGIN;
        let b = Point::new(160, 0);
        let mut index = SpatialIndex::new(40).unwrap();
        index
            .insert(
                ObstacleId(uuid::Uuid::from_u128(1)),
                Rect::new(Point::new(80, -400), Point::new(80, 400)),
            )
            .unwrap();
        let request = RouteRequest::new(
            RouteEndpoint::free(a),
            RouteEndpoint::free(b),
            Grid::new(40).unwrap(),
        );
        let long = route(request, &index).expect("a long route exists around the wall");
        assert!(route_length(&long) > max_detour_over_direct(a, b));
        for (n, wall) in route_search_walls(a, b, max_detour_over_direct(a, b))
            .unwrap()
            .into_iter()
            .enumerate()
        {
            index
                .insert(ObstacleId(uuid::Uuid::from_u128(10 + n as u128)), wall)
                .unwrap();
        }
        assert!(
            route(request, &index).is_err(),
            "the rejected long detour must not escape the search region"
        );
    }

    #[test]
    fn moved_body_displaces_stationary_copper_without_rewriting_remote_branch_947() {
        use crate::core::SymbolId;
        use crate::models::{
            DocumentPin, DocumentPinAnchor, DocumentSymbol, ElectricalPinType, MirrorMode,
            PinOrientation,
        };
        use uuid::Uuid;
        for rotation in [0., 90., 180., 270.] {
            for mirror in [MirrorMode::None, MirrorMode::X, MirrorMode::Y] {
                let mut doc = SchematicDocument::empty();
                for (id, name, x, y, offsets) in [
                    (10, "R1", 0., 400., vec![(0., -120.), (0., 120.)]),
                    (11, "J1", -400., 0., vec![(0., 0.)]),
                    (12, "J2", 400., 0., vec![(0., 0.)]),
                    (13, "J3", -400., 800., vec![(0., 0.)]),
                    (14, "J4", 400., 800., vec![(0., 0.)]),
                ] {
                    doc.symbols.push(DocumentSymbol {
                        id: Uuid::from_u128(id),
                        sheet_id: DEFAULT_SHEET_ID.into(),
                        part_id: None,
                        symbol_id: None,
                        ref_des: name.into(),
                        value: None,
                        position: DocumentPoint { x, y },
                        rotation: if id == 10 { rotation } else { 0. },
                        mirror: if id == 10 { mirror } else { MirrorMode::None },
                        fields: Default::default(),
                        footprint_ref: None,
                        pins: offsets
                            .into_iter()
                            .enumerate()
                            .map(|(i, (x, y))| DocumentPin {
                                key: Some((i + 1).to_string()),
                                number: Some((i + 1).to_string()),
                                name: (i + 1).to_string(),
                                electrical_type: ElectricalPinType::Passive,
                                offset: DocumentPoint { x, y },
                                orientation: if i == 0 {
                                    PinOrientation::Up
                                } else {
                                    PinOrientation::Down
                                },
                                visible: true,
                            })
                            .collect(),
                    });
                }
                for (id, y, a, b) in [(20, 0., 11, 12), (21, 800., 13, 14)] {
                    let anchor = |id, reference: &str| {
                        Some(DocumentPinAnchor {
                            ref_des: reference.into(),
                            pin_name: "1".into(),
                            symbol_id: Some(Uuid::from_u128(id)),
                        })
                    };
                    doc.wire_segments.push(DocumentWireSegment {
                        id: Uuid::from_u128(id),
                        sheet_id: DEFAULT_SHEET_ID.into(),
                        start: DocumentPoint { x: -400., y },
                        end: DocumentPoint { x: 400., y },
                        net_name: Some("SENSE".into()),
                        net_id: Some(Uuid::from_u128(99)),
                        start_pin: anchor(a, if a == 11 { "J1" } else { "J3" }),
                        end_pin: anchor(b, if b == 12 { "J2" } else { "J4" }),
                        start_hier: None,
                        end_hier: None,
                    });
                }
                let sheet = SheetId::new(DEFAULT_SHEET_ID);
                let moved = SymbolId::new(Uuid::from_u128(10));
                let mut core = EditorCore::from_v2(&doc).unwrap();
                let before = core.document().clone();
                let before_pins = core.connectivity().pin_nets.clone();
                let remote: Vec<_> = before.sheets[&sheet]
                    .wire_paths
                    .values()
                    .filter(|p| {
                        p.edges
                            .values()
                            .all(|e| e.start.position.y == 800 && e.end.position.y == 800)
                    })
                    .cloned()
                    .collect();
                assert!(!remote.is_empty());
                core.commit_symbol_gesture(
                    &sheet,
                    vec![Command::MoveSymbol {
                        sheet: sheet.clone(),
                        symbol: moved,
                        to: Point::ORIGIN,
                    }],
                    &[moved],
                )
                .unwrap();
                let after = core.document().clone();
                let body = after.sheets[&sheet].symbols[&moved]
                    .absolute_body_rect()
                    .unwrap();
                let interior = Rect::new(
                    Point::new(body.min.x + 1, body.min.y + 1),
                    Point::new(body.max.x - 1, body.max.y - 1),
                );
                assert!(
                    after.sheets[&sheet]
                        .wire_paths
                        .values()
                        .flat_map(|p| p.edges.values())
                        .all(|e| !Rect::new(e.start.position, e.end.position).intersects(interior)),
                    "wire crosses moved body at rotation {rotation}, mirror {mirror:?}"
                );
                assert_eq!(
                    core.connectivity().pin_nets,
                    before_pins,
                    "moving an unwired body must not join nets"
                );
                for path in &remote {
                    assert_eq!(after.sheets[&sheet].wire_paths.get(&path.id), Some(path));
                }
                assert_eq!(core.undo_len(), 1);
                core.undo().unwrap();
                assert_eq!(core.document(), &before);
                core.redo().unwrap();
                assert_eq!(core.document(), &after);
            }
        }
    }

    #[test]
    fn committed_edit_epoch_excludes_staging_and_derived_publication() {
        let mut core = EditorCore::default();
        let mut changed = core.export_v2().unwrap();
        changed.sheets[0].name = "Edited sheet".into();
        core.stage_v2(&changed).unwrap();
        assert_eq!(core.edit_epoch(), 0, "preview is not a completed edit");
        core.commit_v2(&changed).unwrap();
        assert_eq!(core.edit_epoch(), 1);
        core.commit_v2(&changed).unwrap();
        assert_eq!(core.edit_epoch(), 1, "no-op must not schedule another save");
        core.publish_derived_v2(&changed).unwrap();
        assert_eq!(
            core.edit_epoch(),
            1,
            "save-time ERC must not cause a save loop"
        );
        core.undo().unwrap();
        assert_eq!(core.edit_epoch(), 2);
        core.redo().unwrap();
        assert_eq!(core.edit_epoch(), 3);
        core.clear_history();
        assert_eq!(
            core.edit_epoch(),
            3,
            "clearing history must preserve the edit epoch"
        );
        let command = Command::ReplaceDocument {
            document: Box::new(core.document().clone()),
        };
        core.execute(command).unwrap();
        assert_eq!(core.edit_epoch(), 4);
    }

    fn staircase_path(
        core: &mut EditorCore,
        sheet: &SheetId,
        base: u128,
        pts: [Point; 4],
    ) -> (WirePathId, Vec<WireEdgeId>) {
        use crate::core::{Anchor, NodeId, WireEdge, WireEndpoint, WirePath};
        let id = |n: u128| uuid::Uuid::from_u128(base + n);
        let node = |n: u128, p: Point| WireEndpoint {
            position: p,
            anchor: Anchor::Free(NodeId::new(id(n))),
        };
        let mut edges = std::collections::BTreeMap::new();
        let mut order = Vec::new();
        for k in 0..3u128 {
            let e = WireEdgeId::new(id(10 + k));
            edges.insert(
                e,
                WireEdge {
                    id: e,
                    start: node(k, pts[k as usize]),
                    end: node(k + 1, pts[k as usize + 1]),
                },
            );
            order.push(e);
        }
        let path = WirePathId::new(id(20));
        core.execute(Command::PutWirePath {
            sheet: sheet.clone(),
            path: WirePath {
                id: path,
                logical_net: None,
                edges,
                edge_order: order.clone(),
            },
        })
        .unwrap();
        (path, order)
    }

    fn all_orthogonal(core: &EditorCore, sheet: &SheetId) -> bool {
        core.document().sheets[sheet]
            .wire_paths
            .values()
            .flat_map(|path| path.edges.values())
            .all(|edge| {
                edge.start.position.x == edge.end.position.x
                    || edge.start.position.y == edge.end.position.y
            })
    }

    fn junction_count(core: &EditorCore, sheet: &SheetId) -> usize {
        core.document().sheets[sheet]
            .nodes
            .values()
            .filter(|node| node.kind == crate::core::NodeKind::Junction)
            .count()
    }

    fn middle_y(core: &EditorCore, sheet: &SheetId, path: WirePathId, edge: WireEdgeId) -> i64 {
        core.document().sheets[sheet].wire_paths[&path].edges[&edge]
            .start
            .position
            .y
    }

    #[test]
    fn segment_nudge_moves_one_edge_orthogonally_and_reverses() {
        // A valid single multi-edge path (the shape MoveWireEdge is defined for,
        // plan §4.4): nudge the middle horizontal edge; the move is orthogonal,
        // terminals are preserved, and it undoes/redoes byte-for-byte.
        let mut core = EditorCore::default();
        let sheet = core.document().sheets.keys().next().unwrap().clone();
        let (path, edges) = staircase_path(
            &mut core,
            &sheet,
            900,
            [
                Point::new(0, 0),
                Point::new(0, 40),
                Point::new(80, 40),
                Point::new(80, 80),
            ],
        );
        core.clear_history();
        let mid = edges[1];
        assert_eq!(middle_y(&core, &sheet, path, mid), 40);

        core.commit_wire_edge_move(&sheet, path, mid, Point::new(0, 200))
            .unwrap();
        assert!(all_orthogonal(&core, &sheet), "nudge stays orthogonal");
        assert_eq!(middle_y(&core, &sheet, path, mid), 200);

        core.undo().unwrap();
        assert_eq!(middle_y(&core, &sheet, path, mid), 40);
        core.redo().unwrap();
        assert_eq!(middle_y(&core, &sheet, path, mid), 200);
    }

    #[test]
    fn segment_nudge_across_foreign_copper_does_not_auto_connect() {
        // Binding ruling: nudging a segment so it crosses another net's copper is
        // a pure crossing — no junction, no connect (infer_junctions only bonds a
        // wire *endpoint* landing on an interior, never an edge crossing an edge).
        let mut core = EditorCore::default();
        let sheet = core.document().sheets.keys().next().unwrap().clone();
        let (path, edges) = staircase_path(
            &mut core,
            &sheet,
            1000,
            [
                Point::new(0, 0),
                Point::new(0, 40),
                Point::new(80, 40),
                Point::new(80, 80),
            ],
        );
        // A foreign VERTICAL wire at x=40; the nudged horizontal edge will pass
        // straight through it (a pure `+` crossing, no shared endpoint).
        let _foreign = staircase_path(
            &mut core,
            &sheet,
            2000,
            [
                Point::new(40, 100),
                Point::new(40, 160),
                Point::new(40, 240),
                Point::new(40, 300),
            ],
        );
        core.clear_history();
        assert_eq!(junction_count(&core, &sheet), 0);

        core.commit_wire_edge_move(&sheet, path, edges[1], Point::new(0, 200))
            .unwrap();
        assert!(all_orthogonal(&core, &sheet));
        assert_eq!(
            junction_count(&core, &sheet),
            0,
            "an edge crossing foreign copper must never auto-connect"
        );
    }

    #[test]
    fn commit_undo_redo_owns_canonical_document() {
        let mut runtime = EditorCore::default();
        let mut staged = SchematicDocument::empty();
        staged.sheets[0].name = "Changed".into();

        runtime.commit_v2(&staged).unwrap();
        assert_eq!(runtime.export_v2().unwrap().sheets[0].name, "Changed");
        runtime.undo().unwrap();
        assert_ne!(runtime.export_v2().unwrap().sheets[0].name, "Changed");
        runtime.redo().unwrap();
        assert_eq!(runtime.export_v2().unwrap().sheets[0].name, "Changed");
    }

    fn parallel_wire_document(count: usize) -> SchematicDocument {
        let mut document = SchematicDocument::empty();
        for index in 0..count {
            let y = (index as f64) * 40.0;
            document.wire_segments.push(DocumentWireSegment {
                id: uuid::Uuid::from_u128(20_000 + index as u128),
                sheet_id: DEFAULT_SHEET_ID.to_string(),
                start: DocumentPoint { x: 0.0, y },
                end: DocumentPoint { x: 80.0, y },
                net_name: None,
                net_id: None,
                start_pin: None,
                end_pin: None,
                start_hier: None,
                end_hier: None,
            });
        }
        document
    }

    fn derived_publication_fixture() -> SchematicDocument {
        use crate::models::{
            DocumentPin, DocumentPinAnchor, DocumentSymbol, ElectricalPinType, MirrorMode,
            PinOrientation,
        };
        use uuid::Uuid;

        let mut document = parallel_wire_document(2);
        let symbol_id = Uuid::from_u128(1);
        document.symbols.push(DocumentSymbol {
            id: symbol_id,
            sheet_id: DEFAULT_SHEET_ID.into(),
            part_id: None,
            symbol_id: Some("Device:R".into()),
            ref_des: "R1".into(),
            value: Some("4.7k".into()),
            position: DocumentPoint { x: 0.0, y: 0.0 },
            rotation: 0.0,
            mirror: MirrorMode::None,
            fields: Default::default(),
            footprint_ref: None,
            pins: [0.0, 40.0]
                .into_iter()
                .enumerate()
                .map(|(index, y)| {
                    let key = (index + 1).to_string();
                    DocumentPin {
                        key: Some(key.clone()),
                        number: Some(key.clone()),
                        name: key,
                        electrical_type: ElectricalPinType::Passive,
                        offset: DocumentPoint { x: 0.0, y },
                        orientation: PinOrientation::Right,
                        visible: true,
                    }
                })
                .collect(),
        });
        // Embedded text is opaque to canonical import. A nonempty value lets
        // the tests distinguish retaining the document from replacing a clone.
        document
            .lib_symbols
            .insert("Device:R".into(), "Fixture resistor definition".into());
        for (index, wire) in document.wire_segments.iter_mut().enumerate() {
            wire.net_name = Some(format!("SIGNAL_{}", index + 1));
            wire.net_id = Some(Uuid::from_u128(10 + index as u128));
            wire.start_pin = Some(DocumentPinAnchor {
                ref_des: "R1".into(),
                pin_name: (index + 1).to_string(),
                symbol_id: Some(symbol_id),
            });
        }
        document
    }

    #[test]
    fn unchanged_derived_publication_retains_storage_and_rebuilds_1352() {
        let mut document = derived_publication_fixture();
        let mut core = EditorCore::from_v2(&document).unwrap();
        document.sheets[0].name = "First edit".into();
        core.commit_v2(&document).unwrap();
        document.sheets[0].name = "Second edit".into();
        core.commit_v2(&document).unwrap();
        core.undo().unwrap();
        assert!(core.can_undo() && core.can_redo());

        document.sheets[0].name = "Staged title".into();
        core.stage_v2(&document).unwrap();
        assert!(core.has_pending_stage());
        let before = core.document().clone();
        let export = serde_json::to_value(core.export_v2().unwrap()).unwrap();
        let connectivity = core.connectivity().clone();
        assert_eq!(connectivity.pin_nets.len(), 2);
        let imported = core_from_v2(&document).unwrap();
        assert_eq!(
            imported.document, before,
            "the fixture must reach the equal path"
        );
        let diagnostics = imported.diagnostics;
        let undo_len = core.undo_len();
        let history_bytes = core.estimated_history_bytes();
        let epoch = core.edit_epoch();
        let owned_text_address = core.document().embedded_symbols["Device:R"].as_ptr() as usize;

        let root = SheetId::new(DEFAULT_SHEET_ID);
        let owner = core.claim_primary_symbol_move();
        core.begin_symbol_move_preview(root.clone());
        core.preview_symbol_move(&root, &[]);
        assert!(core.symbol_move_preview_matches(DEFAULT_SHEET_ID));
        // Model a stale derived snapshot: the identical path must still
        // rebuild it instead of assuming canonical equality makes it current.
        core.connectivity = ConnectivitySnapshot::default();
        core.preview.symbol_positions.insert(
            crate::core::SymbolId::new(document.symbols[0].id),
            Point::new(40, 0),
        );

        core.publish_derived_v2(&document).unwrap();
        assert_eq!(
            core.document().embedded_symbols["Device:R"].as_ptr() as usize,
            owned_text_address,
            "an identical import must not replace owned canonical storage"
        );
        assert_eq!(core.document(), &before);
        assert_eq!(
            serde_json::to_value(core.export_v2().unwrap()).unwrap(),
            export
        );
        assert_eq!(core.connectivity(), &connectivity);
        assert_eq!(core.diagnostics, diagnostics);
        assert_eq!(core.undo_len(), undo_len);
        assert_eq!(core.estimated_history_bytes(), history_bytes);
        assert_eq!(core.edit_epoch(), epoch);
        assert!(core.can_undo() && core.can_redo() && core.has_pending_stage());
        assert!(core.owns_primary_symbol_move(&owner));
        assert!(!core.symbol_move_preview_matches(DEFAULT_SHEET_ID));
        assert!(core.preview.symbol_positions.is_empty());
    }

    #[test]
    fn identical_canonical_import_still_updates_derived_diagnostics_1352() {
        let mut document = derived_publication_fixture();
        let mut core = EditorCore::from_v2(&document).unwrap();
        let before = core.document().clone();
        let original_diagnostics = core.diagnostics.clone();
        document.symbols[0].position.x += 0.25;
        let quantized = core_from_v2(&document).unwrap();
        assert_eq!(quantized.document, before);
        assert_ne!(quantized.diagnostics, original_diagnostics);
        assert!(quantized
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "V2_COORDINATE_QUANTIZED"));

        core.publish_derived_v2(&document).unwrap();
        assert_eq!(core.diagnostics, quantized.diagnostics);
        assert_eq!(core.document(), &before);
    }

    #[test]
    fn changed_derived_markers_and_bom_stamp_publish_without_history_1352() {
        use crate::models::DocumentErcMarker;
        use uuid::Uuid;

        let mut document = derived_publication_fixture();
        let mut core = EditorCore::from_v2(&document).unwrap();
        let connectivity = core.connectivity().clone();
        let marker_id = Uuid::from_u128(100);
        document.erc_markers.push(DocumentErcMarker {
            id: marker_id,
            sheet_id: DEFAULT_SHEET_ID.into(),
            severity: "error".into(),
            code: "ERC_OUTPUT_CONFLICT".into(),
            message: "Conflicting outputs on SIGNAL_1".into(),
            position: DocumentPoint { x: 120.0, y: 80.0 },
            instance_ref: Some("R1".into()),
            net_name: Some("SIGNAL_1".into()),
        });
        core.publish_derived_v2(&document).unwrap();
        let published_marker = core.export_v2().unwrap().erc_markers.remove(0);
        assert_eq!(published_marker.id, marker_id);
        assert_eq!(published_marker.code, "ERC_OUTPUT_CONFLICT");
        assert_eq!(published_marker.instance_ref.as_deref(), Some("R1"));
        assert_eq!(published_marker.net_name.as_deref(), Some("SIGNAL_1"));
        assert_eq!(core.connectivity(), &connectivity);

        let part_id = Uuid::from_u128(200);
        document.symbols[0].part_id = Some(part_id);
        crate::services::bom_sync::stamp_new_link(&mut document.symbols[0].fields, part_id);
        assert!(!document.symbols[0].fields.is_empty());
        core.publish_derived_v2(&document).unwrap();
        let exported = core.export_v2().unwrap();
        assert_eq!(exported.symbols[0].part_id, Some(part_id));
        assert_eq!(exported.symbols[0].fields, document.symbols[0].fields);
        assert_eq!(exported.erc_markers[0].id, marker_id);
        assert_eq!(core.document(), &core_from_v2(&document).unwrap().document);
        assert_eq!(core.connectivity(), &connectivity);
        assert_eq!(core.edit_epoch(), 0);
        assert!(!core.can_undo() && !core.can_redo() && !core.has_pending_stage());

        let mut invalid = document.clone();
        invalid.erc_markers.push(document.erc_markers[0].clone());
        assert!(core.publish_derived_v2(&invalid).is_err());
        assert_eq!(core.document(), &core_from_v2(&document).unwrap().document);
        assert_eq!(core.connectivity(), &connectivity);
        assert_eq!(core.edit_epoch(), 0);
        assert!(!core.can_undo() && !core.can_redo());
    }

    #[test]
    fn preview_obstacles_belong_to_one_gesture_and_staged_sheet_1320() {
        let mut doc = parallel_wire_document(2);
        let mut child = doc.sheets[0].clone();
        child.id = "child".to_owned();
        child.name = "Child".to_owned();
        child.path = "/child".to_owned();
        doc.sheets.push(child);
        let mut runtime = EditorCore::from_v2(&doc).unwrap();
        let root = SheetId::new(DEFAULT_SHEET_ID);
        let child = SheetId::new("child");

        runtime.begin_symbol_move_preview(root.clone());
        assert_eq!(runtime.symbol_preview_obstacle_builds, 0);
        for _ in 0..5 {
            runtime.preview_symbol_move(&root, &[]);
        }
        assert_eq!(runtime.symbol_preview_obstacle_builds, 1);
        runtime.preview_symbol_move(&child, &[]);
        runtime.preview_symbol_move(&root, &[]);
        assert!(!runtime.symbol_move_preview_matches(DEFAULT_SHEET_ID));
        assert_eq!(runtime.symbol_preview_obstacle_builds, 1);

        runtime.begin_symbol_move_preview(root.clone());
        runtime.preview_symbol_move(&root, &[]);
        assert_eq!(runtime.symbol_preview_obstacle_builds, 2);
        let epoch = runtime.edit_epoch();
        doc.sheets[0].name = "Staged root".to_owned();
        runtime.stage_v2(&doc).unwrap();
        assert_eq!(runtime.edit_epoch(), epoch);
        runtime.preview_symbol_move(&root, &[]);
        assert_eq!(runtime.symbol_preview_obstacle_builds, 2);

        runtime.begin_symbol_move_preview(root.clone());
        runtime.preview_symbol_move(&root, &[]);
        assert_eq!(runtime.symbol_preview_obstacle_builds, 3);
        runtime.end_symbol_move_preview();
        runtime.preview_symbol_move(&root, &[]);
        assert_eq!(runtime.symbol_preview_obstacle_builds, 3);
        assert!(
            !runtime.can_undo(),
            "preview and staging do not add history"
        );
    }

    #[test]
    fn primary_move_owner_survives_unchanged_derived_publication_1320() {
        let mut core = EditorCore::default();
        let root = SheetId::new(DEFAULT_SHEET_ID);
        let owner = core.claim_primary_symbol_move();
        core.begin_symbol_move_preview(root.clone());
        core.preview_symbol_move(&root, &[]);

        let unchanged = core.export_v2().unwrap();
        core.publish_derived_v2(&unchanged).unwrap();
        assert!(!core.symbol_move_preview_matches(DEFAULT_SHEET_ID));
        assert!(core.owns_primary_symbol_move(&owner));

        let mut stale_publication = unchanged;
        stale_publication.sheets[0].name = "Unrelated incoming revision".to_owned();
        assert!(matches!(
            core.publish_derived_v2(&stale_publication),
            Err(CoreRuntimeError::PrimaryMoveActive)
        ));
        assert!(core.discard_primary_symbol_move(&owner, false));
        assert!(!core.owns_primary_symbol_move(&owner));
    }

    fn best_commit_time(count: usize, samples: usize) -> Duration {
        let staged = parallel_wire_document(count);
        (0..samples)
            .map(|_| {
                let mut runtime = EditorCore::default();
                let started = Instant::now();
                runtime.commit_v2(&staged).unwrap();
                started.elapsed()
            })
            .min()
            .unwrap()
    }

    #[test]
    fn commit_projection_scaling_is_bounded() {
        // Both sides take the SAME number of samples. `best_commit_time` keeps
        // the fastest run to shake off scheduler noise, so giving the 200-wire
        // baseline three tries and the 1,600-wire case only two biased the
        // ratio: under load the baseline still found a clean sample while the
        // large case did not, and the test failed on contention rather than on
        // a real regression (tokito#667 Phase 10 added enough parallel tests to
        // make that happen about one run in three). Neither budget below moved.
        let small = best_commit_time(200, 3);
        let large = best_commit_time(1_600, 3);
        assert!(
            large <= small.saturating_mul(10) + Duration::from_millis(100),
            "1,600-wire commit {large:?} regressed against 200-wire baseline {small:?}"
        );
        assert!(
            large < Duration::from_secs(2),
            "1,600-wire debug commit exceeded the production smoke budget: {large:?}"
        );
    }

    /// A wire the journal cannot name a teammate for (a write of this
    /// editor's that no step owns) points at a part this editor placed: the
    /// removal fails validation, so the press keeps the part and reports it
    /// connected.
    #[test]
    fn undo_of_a_placement_keeps_a_part_something_points_at() {
        use crate::core as sc;
        let mut core =
            EditorCore::from_v2(&crate::engine::editor::op_capture::tests_support::fixture())
                .unwrap();
        let (sheet_id, template) = {
            let (id, sheet) = core
                .document()
                .sheets
                .iter()
                .find(|(_, sheet)| !sheet.symbols.is_empty())
                .unwrap();
            (id.clone(), sheet.symbols.values().next().unwrap().clone())
        };
        let part = sc::SymbolId::new(uuid::Uuid::from_u128(0x9a97));
        let mut placed = template;
        placed.id = part;
        placed.reference = "R9".into();
        placed.position = Point::new(900_000, 900_000);
        let mut document = core.document().clone();
        document
            .sheets
            .get_mut(&sheet_id)
            .unwrap()
            .symbols
            .insert(part, placed);
        core.execute(Command::ReplaceDocument {
            document: Box::new(document),
        })
        .unwrap();
        // The adopted write: a wire from a free end to the part's first pin.
        let mut document = core.document().clone();
        let sheet = document.sheets.get_mut(&sheet_id).unwrap();
        let symbol = &sheet.symbols[&part];
        let key = symbol.pin_order.first().unwrap().clone();
        let at = symbol.absolute_pin_position(&key).unwrap();
        let node = sc::NodeId::new(uuid::Uuid::from_u128(0x9a98));
        let edge = sc::WireEdgeId::new(uuid::Uuid::from_u128(0x9a99));
        let path = sc::WirePathId::new(uuid::Uuid::from_u128(0x9a9a));
        sheet.nodes.insert(
            node,
            sc::TopologyNode {
                id: node,
                kind: sc::NodeKind::Free,
                position: Point::new(at.x + 400, at.y),
            },
        );
        sheet.wire_paths.insert(
            path,
            sc::WirePath {
                id: path,
                logical_net: None,
                edges: std::collections::BTreeMap::from([(
                    edge,
                    sc::WireEdge {
                        id: edge,
                        start: sc::WireEndpoint {
                            position: Point::new(at.x + 400, at.y),
                            anchor: sc::Anchor::Free(node),
                        },
                        end: sc::WireEndpoint {
                            position: at,
                            anchor: sc::Anchor::Pin(sc::PinAnchor {
                                symbol_id: part,
                                pin: key,
                                legacy: None,
                            }),
                        },
                    },
                )]),
                edge_order: vec![edge],
            },
        );
        *writable(&mut core.document) = document;
        // A write of this editor's that no step owns: the journal only notes
        // it (as when a save's adoption cannot fold into the newest step).
        let recorded = core
            .finish_history_step(Intent::Edit)
            .expect("the wire was captured");
        core.journal.note_here(&recorded.ops);

        let step = core.undo().unwrap().expect("a step to undo");
        assert!(step.applied.is_empty());
        assert_eq!(step.skipped.len(), 1);
        assert_eq!(step.skipped[0].key, SchematicKey::Symbol(part));
        assert_eq!(step.skipped[0].why, SkipWhy::Connected);
        assert_eq!(step.skipped[0].by, None);
        let sheet = &core.document().sheets[&sheet_id];
        assert!(sheet.symbols.contains_key(&part), "the part stays");
        assert!(sheet.wire_paths.contains_key(&path), "the wire stays");
        assert!(!core.can_undo(), "the press used the step up");
    }

    /// A step placed a part and a wire to it, and an unrelated op of the same
    /// undo fails validation. The wire goes with the part in the same plan,
    /// so the part is not "connected": nothing of the plan fits, and the
    /// press reports all of it as changed.
    #[test]
    fn a_wire_the_same_undo_deletes_does_not_keep_the_part_connected() {
        use crate::core as sc;
        let mut core =
            EditorCore::from_v2(&crate::engine::editor::op_capture::tests_support::fixture())
                .unwrap();
        let (sheet_id, template) = {
            let (id, sheet) = core
                .document()
                .sheets
                .iter()
                .find(|(_, sheet)| !sheet.symbols.is_empty())
                .unwrap();
            (id.clone(), sheet.symbols.values().next().unwrap().clone())
        };
        let part = sc::SymbolId::new(uuid::Uuid::from_u128(0x9a97));
        let mut placed = template.clone();
        placed.id = part;
        placed.reference = "R9".into();
        placed.position = Point::new(900_000, 900_000);
        let mut document = core.document().clone();
        let sheet = document.sheets.get_mut(&sheet_id).unwrap();
        sheet.symbols.insert(part, placed);
        let symbol = &sheet.symbols[&part];
        let key = symbol.pin_order.first().unwrap().clone();
        let at = symbol.absolute_pin_position(&key).unwrap();
        let node = sc::NodeId::new(uuid::Uuid::from_u128(0x9a98));
        let edge = sc::WireEdgeId::new(uuid::Uuid::from_u128(0x9a99));
        let path = sc::WirePathId::new(uuid::Uuid::from_u128(0x9a9a));
        sheet.nodes.insert(
            node,
            sc::TopologyNode {
                id: node,
                kind: sc::NodeKind::Free,
                position: Point::new(at.x + 400, at.y),
            },
        );
        sheet.wire_paths.insert(
            path,
            sc::WirePath {
                id: path,
                logical_net: None,
                edges: std::collections::BTreeMap::from([(
                    edge,
                    sc::WireEdge {
                        id: edge,
                        start: sc::WireEndpoint {
                            position: Point::new(at.x + 400, at.y),
                            anchor: sc::Anchor::Free(node),
                        },
                        end: sc::WireEndpoint {
                            position: at,
                            anchor: sc::Anchor::Pin(sc::PinAnchor {
                                symbol_id: part,
                                pin: key,
                                legacy: None,
                            }),
                        },
                    },
                )]),
                edge_order: vec![edge],
            },
        );
        core.execute(Command::ReplaceDocument {
            document: Box::new(document),
        })
        .unwrap();
        assert_eq!(core.undo_len(), 1, "the part and its wire are one step");
        // The step's own undo, plus an unrelated op that fails validation.
        let mut inverse = core
            .journal
            .plan(Direction::Undo, core.document())
            .unwrap()
            .ops;
        let bad = sc::SymbolId::new(uuid::Uuid::from_u128(0x9a9b));
        let mut broken = template;
        broken.id = bad;
        broken.reference = "R10".into();
        broken.pin_order.push(sc::PinKey::new("not-a-pin"));
        inverse.push(SchematicOp::Put {
            key: SchematicKey::Symbol(bad),
            value: crate::ops::schematic::SchematicValue::Symbol(crate::ops::schematic::OnSheet {
                sheet: sheet_id.clone(),
                item: broken,
            }),
            base_rev: None,
        });
        core.journal.clear();
        core.journal.record(
            inverse,
            crate::ops::undo::UndoLabel {
                verb: crate::ops::undo::UndoVerb::Move,
                subject: None,
            },
        );
        let step = core.undo().unwrap().expect("a step to undo");
        assert!(step.applied.is_empty(), "nothing of the plan fits");
        assert!(!step.skipped.is_empty());
        assert!(
            step.skipped.iter().all(|item| item.why == SkipWhy::Changed),
            "the part's wire goes with it, so it is not connected: {:?}",
            step.skipped
        );
        assert!(core.document().sheets[&sheet_id]
            .symbols
            .contains_key(&part));
    }

    /// Undo drops a pending stage: its staged content is neither kept in the
    /// document nor captured as part of the undo.
    #[test]
    fn undo_discards_a_pending_stage() {
        let mut document = derived_publication_fixture();
        let mut core = EditorCore::from_v2(&document).unwrap();
        core.set_queueing(true);
        let original = core.document().clone();
        document.sheets[0].name = "First edit".into();
        core.commit_v2(&document).unwrap();
        core.discard_captured();
        let committed = core.document().clone();
        document.symbols[0].position.x += 40.0;
        core.stage_v2(&document).unwrap();
        assert!(core.has_pending_stage());
        assert_ne!(core.document(), &committed, "the stage moved the part");

        core.undo().unwrap().expect("a step to undo");
        assert!(!core.has_pending_stage());
        assert_eq!(core.document(), &original, "the staged move is gone");
        let edits = core.captured_ops();
        assert_eq!(edits.len(), 1, "the undo alone is captured");
        let mut replayed = crate::ops::schematic::synced_projection(&committed);
        apply_ops(
            &mut replayed,
            edits.into_iter().next().unwrap(),
            VersionCheck::Skip,
            0,
        )
        .unwrap();
        assert_eq!(
            replayed,
            crate::ops::schematic::synced_projection(core.document())
        );
    }

    /// A save after an undo re-derives the document without touching the
    /// redo it left.
    #[test]
    fn a_save_after_an_undo_keeps_the_redo() {
        let mut document = derived_publication_fixture();
        let mut core = EditorCore::from_v2(&document).unwrap();
        document.sheets[0].name = "First edit".into();
        core.commit_v2(&document).unwrap();
        core.undo().unwrap().expect("a step to undo");
        assert!(core.can_redo());
        let exported = core.export_v2().unwrap();
        core.publish_derived_v2(&exported).unwrap();
        assert!(core.can_redo(), "the save left the redo alone");
        core.redo().unwrap().expect("a step to redo");
        assert_eq!(core.export_v2().unwrap().sheets[0].name, "First edit");
    }

    #[test]
    fn history_undoes_and_redoes_every_move_and_the_initial_replacement() {
        let mut core =
            EditorCore::from_v2(&crate::engine::editor::op_capture::tests_support::tiled(4))
                .unwrap();
        let original = core.document().clone();
        // A part with no wire (a copy of the first one, placed far away), so
        // each move writes that part alone.
        let sheet_id = core
            .document()
            .sheets
            .iter()
            .find(|(_, sheet)| !sheet.symbols.is_empty())
            .map(|(id, _)| id.clone())
            .unwrap();
        let symbol = crate::core::SymbolId::new(uuid::Uuid::from_u128(0x2560));
        let start = Point::new(900_000, 900_000);
        let mut document = core.document().clone();
        let sheet = document.sheets.get_mut(&sheet_id).unwrap();
        let mut part = sheet.symbols.values().next().unwrap().clone();
        part.id = symbol;
        part.reference = "R256".into();
        part.position = start;
        sheet.symbols.insert(symbol, part);
        core.execute(Command::ReplaceDocument {
            document: Box::new(document),
        })
        .unwrap();
        let replaced = core.document().clone();
        let position = |step: i64| Point::new(start.x + 10 * step, start.y);
        let moves = 300;
        for step in 1..=moves {
            core.execute(Command::MoveSymbol {
                sheet: sheet_id.clone(),
                symbol,
                to: position(step),
            })
            .unwrap();
        }
        let moved = core.document().clone();
        assert_eq!(core.undo_len(), moves as usize + 1);
        for step in (0..moves).rev() {
            let undo = core.undo().unwrap().expect("undo move");
            assert_eq!(undo.applied, [SchematicKey::Symbol(symbol)]);
            assert_eq!(
                core.document().symbol(symbol).unwrap().position,
                position(step)
            );
        }
        assert_eq!(core.document(), &replaced);
        core.undo().unwrap().expect("undo replacement");
        assert_eq!(core.document(), &original);
        assert!(!core.can_undo());

        core.redo().unwrap().expect("redo replacement");
        assert_eq!(core.document(), &replaced);
        for step in 1..=moves {
            let redo = core.redo().unwrap().expect("redo move");
            assert_eq!(redo.applied, [SchematicKey::Symbol(symbol)]);
            assert_eq!(
                core.document().symbol(symbol).unwrap().position,
                position(step)
            );
        }
        assert_eq!(core.document(), &moved);
        assert!(!core.can_redo());
    }

    /// Board #562 review (A1): on a fixture with nothing extra to avoid,
    /// `reroute_net_avoiding(doc, net, &[])` must reroute to the SAME
    /// geometry as core's own `crate::core::reroute_net` — direct
    /// proof this is orchestration parity (same Prim MST, same stateless
    /// `route()`), not a silently different router. `route_hop_degrading`'s
    /// step 1 obstacle set is exactly core's own `base_index` when there is
    /// no foreign pin/copper to add (empty `obstacle_copper`), so both must
    /// produce byte-identical hops on this clean, single-net, two-pin
    /// fixture.
    #[test]
    fn reroute_net_avoiding_matches_core_reroute_net_on_a_clean_fixture() {
        use crate::core::{
            ElectricalPinType, LogicalNet, Pin, PinKey, SymbolId, SymbolInstance, WireEdge,
            WireEndpoint, WirePath,
        };
        use std::collections::BTreeMap;

        let sheet_id = SheetId::new("sheet-0");
        let mut sheet = Sheet::empty(sheet_id.clone(), "Sheet 1", "sheet-0");

        let make_symbol = |seed: u128, x: i64, orientation: Orientation| {
            let sym_id = SymbolId::new(uuid::Uuid::from_u128(seed));
            let pin_key = PinKey::new("1");
            let mut pins = BTreeMap::new();
            pins.insert(
                pin_key.clone(),
                Pin {
                    key: pin_key.clone(),
                    number: Some("1".into()),
                    name: "1".into(),
                    electrical_type: ElectricalPinType::Passive,
                    offset: Point::new(0, 0),
                    orientation,
                    visible: true,
                },
            );
            SymbolInstance {
                id: sym_id,
                part_id: None,
                library_id: None,
                reference: format!("U{seed}"),
                value: None,
                position: Point::new(x, 0),
                rotation: Default::default(),
                mirror: Default::default(),
                fields: BTreeMap::new(),
                footprint_ref: None,
                pins,
                pin_order: vec![pin_key],
                body: None,
            }
        };

        let sym_a = make_symbol(
            0x562A_0000_0000_0000_0000_0000_0000_0001,
            0,
            Orientation::Right,
        );
        let sym_b = make_symbol(
            0x562A_0000_0000_0000_0000_0000_0000_0002,
            200,
            Orientation::Left,
        );
        let (id_a, id_b) = (sym_a.id, sym_b.id);
        sheet.symbols.insert(id_a, sym_a);
        sheet.symbols.insert(id_b, sym_b);

        let net_id = NetId::new(uuid::Uuid::from_u128(
            0x562A_0000_0000_0000_0000_0000_0000_0010,
        ));
        let path_id = WirePathId::new(uuid::Uuid::from_u128(
            0x562A_0000_0000_0000_0000_0000_0000_0011,
        ));
        let edge_id = WireEdgeId::new(uuid::Uuid::from_u128(
            0x562A_0000_0000_0000_0000_0000_0000_0012,
        ));
        let start = WireEndpoint {
            position: Point::new(0, 0),
            anchor: Anchor::Pin(PinAnchor {
                symbol_id: id_a,
                pin: PinKey::new("1"),
                legacy: None,
            }),
        };
        let end = WireEndpoint {
            position: Point::new(200, 0),
            anchor: Anchor::Pin(PinAnchor {
                symbol_id: id_b,
                pin: PinKey::new("1"),
                legacy: None,
            }),
        };
        let mut edges = BTreeMap::new();
        edges.insert(
            edge_id,
            WireEdge {
                id: edge_id,
                start,
                end,
            },
        );
        sheet.wire_paths.insert(
            path_id,
            WirePath {
                id: path_id,
                logical_net: Some(net_id),
                edges,
                edge_order: vec![edge_id],
            },
        );

        let mut logical_nets = BTreeMap::new();
        logical_nets.insert(
            net_id,
            LogicalNet {
                id: net_id,
                name: Some("NET".into()),
            },
        );

        let document = CoreDocument {
            sheets: [(sheet_id.clone(), sheet)].into_iter().collect(),
            sheet_order: vec![sheet_id.clone()],
            logical_nets,
            embedded_symbols: BTreeMap::new(),
        };

        let core_commands = crate::core::reroute_net(&document, net_id);
        let (native_commands, _) =
            reroute_net_avoiding(&document, net_id, &[]).expect("fixture must route");
        assert!(!core_commands.is_empty() && !native_commands.is_empty());

        let mut core_doc = document.clone();
        crate::core::execute(&mut core_doc, Command::Batch(core_commands)).unwrap();
        let mut native_doc = document.clone();
        crate::core::execute(&mut native_doc, Command::Batch(native_commands)).unwrap();

        let geometry = |doc: &CoreDocument| -> Vec<(Point, Point)> {
            let mut out: Vec<(Point, Point)> = doc.sheets[&sheet_id]
                .wire_paths
                .values()
                .flat_map(|path| path.edges.values())
                .map(|edge| (edge.start.position, edge.end.position))
                .collect();
            out.sort_by_key(|(a, b)| (a.x, a.y, b.x, b.y));
            out
        };

        assert_eq!(
            geometry(&core_doc),
            geometry(&native_doc),
            "reroute_net_avoiding with no extra obstacles must reroute to \
             the same geometry as core's own reroute_net"
        );
    }

    /// Board #562 review (F1): a long foreign wire sitting directly between
    /// two pins must not make step 1 (strict, copper-hard) accept an
    /// absurdly-long detour around it — see `MAX_DETOUR_FACTOR`'s doc for the
    /// libavoid crossing-penalty rationale and the 640->7920 unit / 2ms->
    /// 149ms measurement this regression pins down. Ground truth for "the
    /// crossing route" is exactly what `route_hop_degrading` computes with NO
    /// copper obstacle at all: step 2 (foreign-pins-only) never consults
    /// `base_copper`/`gesture_copper`, so a call with both empty produces
    /// byte-identical geometry to step 2's own internal attempt, wall or no
    /// wall.
    #[test]
    fn route_hop_degrading_bounds_detour_around_a_long_foreign_wire_562() {
        let grid = Grid::new(40).unwrap();
        let index = SpatialIndex::new(grid.spacing()).expect("positive bucket size");
        let start = RouteEndpoint::pin(Point::new(0, 0), Orientation::Right);
        let end = RouteEndpoint::pin(Point::new(400, 0), Orientation::Left);

        // A 3,200-unit-tall foreign wall straddling the direct corridor
        // (x in [200, 240]): going around either end costs thousands of
        // units even though the direct crossing route is a few hundred.
        let wall = vec![Rect::new(Point::new(200, -1600), Point::new(240, 1600))];

        let clean = route_hop_degrading(&index, grid, start, end, &[], &[], &[], &[])
            .expect("clean fixture must route");
        let with_wall = route_hop_degrading(&index, grid, start, end, &[], &wall, &[], &[])
            .expect("crossing fallback must route");

        let clean_len = route_length(&clean);
        let wall_len = route_length(&with_wall);
        assert!(
            wall_len <= MAX_DETOUR_FACTOR.saturating_mul(clean_len.max(1)),
            "a long foreign wire must not balloon the route into an \
             unbounded detour: clean_len={clean_len} wall_len={wall_len} \
             (bound {}x)",
            MAX_DETOUR_FACTOR
        );
        // Not vacuous: the wall is long enough that going around it actually
        // WOULD cost more than the bound if step 1 were still unconditional
        // — the crossing route must be the one actually chosen, not a cheap
        // detour that happens to satisfy the bound anyway.
        assert!(
            wall_len <= clean_len.saturating_mul(2) + 40,
            "expected the router to prefer the bounded crossing route over \
             any detour here: clean_len={clean_len} wall_len={wall_len}"
        );
    }

    #[test]
    fn route_hop_padded_search_respects_strict_slack_without_safe_crossing_1316() {
        let grid = Grid::new(40).unwrap();
        let index = SpatialIndex::new(grid.spacing()).unwrap();
        let a = Point::new(0, 0);
        let b = Point::new(400, 0);
        let copper = [
            Rect::new(Point::new(200, 0), Point::new(200, 1600)),
            Rect::new(Point::new(-1600, -80), Point::new(1600, -80)),
        ];
        // The direct crossing would join the vertical wire's endpoint. The
        // strict route can use y=-40, but padding either wall closes this lane.
        assert!(route_touches_foreign_copper_endpoint(
            &[a, b],
            &copper,
            a,
            b
        ));
        PADDED_SEARCH_LIMIT.set(None);
        let strict = route_hop_degrading(
            &index,
            grid,
            RouteEndpoint::free(a),
            RouteEndpoint::free(b),
            &[],
            &copper,
            &[],
            &[],
        )
        .expect("the strict route through the one-grid lane must survive");

        assert_eq!(route_length(&strict), 480);
        assert!(route_touches_point(&strict, Point::new(200, -40)));
        assert!(!route_touches_foreign_copper_endpoint(
            &strict, &copper, a, b
        ));
        // Comparing polylines alone would pass even if an unbounded padded
        // attempt spent its search budget and then picked the same strict route.
        assert_eq!(PADDED_SEARCH_LIMIT.take(), Some(Some(560)));
    }

    #[test]
    fn fallback_uses_the_other_minimal_l_when_first_bend_hits_a_foreign_pin_780() {
        let a = Point::new(0, 0);
        let b = Point::new(160, 160);

        // This is the exact last-resort route produced when every obstacle-
        // aware tier fails. It bends at (160, 0), exactly on the unrelated
        // pin below, and therefore used to weld that symbol onto this net.
        let lenient = manual_terminal_l(a, b);
        let foreign_pins = [Rect::new(Point::new(160, 0), Point::new(160, 0))];
        let result = safe_lenient_route(a, b, lenient, &foreign_pins, &[], 40);

        assert_eq!(
            result.expect("the vertical-first minimal L is unobstructed"),
            vec![a, Point::new(0, 160), b]
        );
    }

    #[test]
    fn fallback_uses_a_safe_dogleg_when_both_minimal_ls_are_blocked_780() {
        let a = Point::new(0, 0);
        let b = Point::new(160, 160);
        let lenient = manual_terminal_l(a, b);
        let foreign_pins = [
            Rect::new(Point::new(160, 0), Point::new(160, 0)),
            Rect::new(Point::new(0, 160), Point::new(0, 160)),
        ];

        let route = safe_lenient_route(a, b, lenient, &foreign_pins, &[], 40)
            .expect("a bounded orthogonal dogleg is unobstructed");

        assert!(
            route
                .windows(2)
                .all(|pair| pair[0].x == pair[1].x || pair[0].y == pair[1].y),
            "fallback must remain orthogonal: {route:?}"
        );
        assert!(
            foreign_pins
                .iter()
                .all(|pin| !route_touches_point(&route, pin.min)),
            "fallback must not touch either blocked bend: {route:?}"
        );
    }

    #[test]
    fn impossible_hop_refuses_when_every_bounded_fallback_hits_a_foreign_pin_571() {
        let a = Point::new(0, 0);
        let b = Point::new(160, 160);
        let lenient = manual_terminal_l(a, b);
        let mut foreign_pins = vec![
            Rect::new(Point::new(160, 0), Point::new(160, 0)),
            Rect::new(Point::new(0, 160), Point::new(0, 160)),
        ];
        for multiplier in [1, -1, 2, -2, 4, -4, 8, -8, 16, -16, 32, -32] {
            let offset = 40 * multiplier;
            foreign_pins.push(Rect::new(Point::new(offset, 0), Point::new(offset, 0)));
            foreign_pins.push(Rect::new(
                Point::new(0, 160 + offset),
                Point::new(0, 160 + offset),
            ));
        }
        let result = safe_lenient_route(a, b, lenient, &foreign_pins, &[], 40);

        assert!(
            matches!(result, Err(CoreRuntimeError::RouteRefused { .. })),
            "expected refusal, got {result:?}"
        );
    }

    /// A hop must not be routed straight through the body of the very symbol
    /// it is connecting to (board #662).
    ///
    /// Reproduced live before this fix: dragging a resistor past a USB-C
    /// connector rerouted its net straight across the connector, entering the
    /// body's left edge where that part has no pins at all.
    ///
    /// The mechanism is that `reroute_net_avoiding` MUST drop
    /// `symbol_obstacle_id` for both endpoint symbols — core stores one rect
    /// per symbol (the whole body) and a pin sits on its edge, so the wire
    /// could not otherwise leave its own pin. Dropping it wholesale also made
    /// the part freely crossable for the entire hop.
    /// [`notched_body_obstacles`] hands the body back with a hole at the
    /// routed pin, and this asserts the router uses it.
    #[test]
    fn a_hop_routes_around_an_endpoint_symbols_body_not_through_it_662() {
        let grid = Grid::new(40).unwrap();
        let index = SpatialIndex::new(grid.spacing()).expect("positive bucket size");

        // Two pins facing each other, with the right-hand pin's own symbol
        // body sitting squarely on the straight line between them — the
        // connector geometry from the live repro, reduced.
        let start = RouteEndpoint::pin(Point::new(0, 0), Orientation::Right);
        let end = RouteEndpoint::pin(Point::new(480, 0), Orientation::Left);
        let body = Rect::new(Point::new(160, -200), Point::new(440, 200));
        let notched = rect_minus(
            body,
            Rect::new(Point::new(480, 0), Point::new(480, 0)).expanded(grid.spacing()),
        );

        let through = route_hop_degrading(&index, grid, start, end, &[], &[], &[], &[])
            .expect("unobstructed fixture must route");
        let around = route_hop_degrading(&index, grid, start, end, &[], &[], &[], &notched)
            .expect("notched fixture must route");

        // Not vacuous: with no body obstacle the router really does go
        // straight across, which is the defect. Tested on SEGMENTS, not
        // vertices — the defective route is a single straight run whose two
        // endpoints both sit outside the body while the span crosses it.
        assert!(
            through
                .windows(2)
                .any(|pair| Rect::new(pair[0], pair[1]).intersects(body)),
            "precondition: with the body dropped the route should cut across \
             it — got {through:?}"
        );

        // Every segment of the fixed route must stay out of the body, not
        // merely its vertices: a straight run can clear a rect at both ends
        // and still pass through the middle of it.
        for pair in around.windows(2) {
            let (p, q) = (pair[0], pair[1]);
            let seg = Rect::new(p, q);
            assert!(
                !seg.intersects(body) || segment_only_touches_notch(seg, body, grid.spacing()),
                "the reroute crossed the endpoint symbol's body: segment \
                 {p:?} -> {q:?} against body {body:?} (full route {around:?})"
            );
        }
    }

    /// End-to-end through the real entry point: `reroute_net_avoiding` must
    /// not lay copper across an endpoint symbol's own body (board #662).
    ///
    /// The sibling test above proves the ROUTER honours body obstacles when
    /// it is given them. This one proves the CALL SITE actually builds and
    /// passes them — an earlier draft only had the former, and it stayed
    /// green when `notched_body_obstacles` was stubbed to return nothing,
    /// because it constructed the notch itself and never exercised the
    /// wiring. This one turns red on that mutation.
    ///
    /// Geometry is the live repro reduced: a discrete on the left, and a
    /// connector on the right whose pin faces AWAY from it, so the direct
    /// line from one pin to the other runs the length of the connector body.
    #[test]
    fn reroute_net_avoiding_does_not_lay_copper_across_an_endpoint_body_662() {
        use crate::core::{
            ElectricalPinType, LogicalNet, Pin, PinKey, SymbolId, SymbolInstance, WireEdge,
            WireEndpoint, WirePath,
        };
        use std::collections::BTreeMap;

        let sheet_id = SheetId::new("sheet-0");
        let mut sheet = Sheet::empty(sheet_id.clone(), "Sheet 1", "sheet-0");

        let make_symbol = |seed: u128, x: i64, orientation: Orientation, body: Option<Rect>| {
            let sym_id = SymbolId::new(uuid::Uuid::from_u128(seed));
            let pin_key = PinKey::new("1");
            let mut pins = BTreeMap::new();
            pins.insert(
                pin_key.clone(),
                Pin {
                    key: pin_key.clone(),
                    number: Some("1".into()),
                    name: "1".into(),
                    electrical_type: ElectricalPinType::Passive,
                    offset: Point::new(0, 0),
                    orientation,
                    visible: true,
                },
            );
            SymbolInstance {
                id: sym_id,
                part_id: None,
                library_id: None,
                reference: format!("U{seed}"),
                value: None,
                position: Point::new(x, 0),
                rotation: Default::default(),
                mirror: Default::default(),
                fields: BTreeMap::new(),
                footprint_ref: None,
                pins,
                pin_order: vec![pin_key],
                body,
            }
        };

        // The connector: pin at x = 480 pointing right, body filling
        // x in [160, 440] — squarely across the straight line to the discrete.
        let connector_body = Rect::new(Point::new(-320, -200), Point::new(-40, 200));
        let sym_a = make_symbol(
            0x662A_0000_0000_0000_0000_0000_0000_0001,
            0,
            Orientation::Right,
            None,
        );
        let sym_b = make_symbol(
            0x662A_0000_0000_0000_0000_0000_0000_0002,
            480,
            Orientation::Right,
            Some(connector_body),
        );
        let (id_a, id_b) = (sym_a.id, sym_b.id);
        let body_abs = sym_b
            .absolute_body_rect()
            .expect("the connector fixture has a body");
        sheet.symbols.insert(id_a, sym_a);
        sheet.symbols.insert(id_b, sym_b);

        let net_id = NetId::new(uuid::Uuid::from_u128(
            0x662A_0000_0000_0000_0000_0000_0000_0010,
        ));
        let path_id = WirePathId::new(uuid::Uuid::from_u128(
            0x662A_0000_0000_0000_0000_0000_0000_0011,
        ));
        let edge_id = WireEdgeId::new(uuid::Uuid::from_u128(
            0x662A_0000_0000_0000_0000_0000_0000_0012,
        ));
        let mut edges = BTreeMap::new();
        edges.insert(
            edge_id,
            WireEdge {
                id: edge_id,
                start: WireEndpoint {
                    position: Point::new(0, 0),
                    anchor: Anchor::Pin(PinAnchor {
                        symbol_id: id_a,
                        pin: PinKey::new("1"),
                        legacy: None,
                    }),
                },
                end: WireEndpoint {
                    position: Point::new(480, 0),
                    anchor: Anchor::Pin(PinAnchor {
                        symbol_id: id_b,
                        pin: PinKey::new("1"),
                        legacy: None,
                    }),
                },
            },
        );
        sheet.wire_paths.insert(
            path_id,
            WirePath {
                id: path_id,
                logical_net: Some(net_id),
                edges,
                edge_order: vec![edge_id],
            },
        );

        let mut logical_nets = BTreeMap::new();
        logical_nets.insert(
            net_id,
            LogicalNet {
                id: net_id,
                name: Some("NET".into()),
            },
        );

        let document = CoreDocument {
            sheets: [(sheet_id.clone(), sheet)].into_iter().collect(),
            sheet_order: vec![sheet_id.clone()],
            logical_nets,
            embedded_symbols: BTreeMap::new(),
        };

        let (commands, _) =
            reroute_net_avoiding(&document, net_id, &[]).expect("fixture must route");
        assert!(!commands.is_empty(), "the fixture must produce a reroute");

        let mut routed = document.clone();
        crate::core::execute(&mut routed, Command::Batch(commands))
            .expect("the reroute batch must apply");

        // The notch is the one place copper may legally enter the body: one
        // grid around the routed pin, which is how the wire leaves at all.
        let spacing = routed.sheets[&sheet_id].grid.spacing();
        let notch = Rect::new(Point::new(480, 0), Point::new(480, 0)).expanded(spacing);

        let mut offenders = Vec::new();
        for path in routed.sheets[&sheet_id].wire_paths.values() {
            for edge in path.edges.values() {
                let seg = Rect::new(edge.start.position, edge.end.position);
                if !seg.intersects(body_abs) {
                    continue;
                }
                let ox = (seg.min.x.max(body_abs.min.x), seg.max.x.min(body_abs.max.x));
                let oy = (seg.min.y.max(body_abs.min.y), seg.max.y.min(body_abs.max.y));
                let inside_notch = ox.0 >= notch.min.x
                    && ox.1 <= notch.max.x
                    && oy.0 >= notch.min.y
                    && oy.1 <= notch.max.y;
                if !inside_notch {
                    offenders.push((edge.start.position, edge.end.position));
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "reroute laid copper across the connector body {body_abs:?}: \
             {offenders:?}"
        );
    }

    /// A segment is allowed to enter the body only within one grid of the
    /// routed pin — that is the escape notch, not a crossing.
    fn segment_only_touches_notch(seg: Rect, body: Rect, spacing: crate::core::Coord) -> bool {
        let notch = Rect::new(Point::new(480, 0), Point::new(480, 0)).expanded(spacing);
        let overlap_min_x = seg.min.x.max(body.min.x);
        let overlap_max_x = seg.max.x.min(body.max.x);
        let overlap_min_y = seg.min.y.max(body.min.y);
        let overlap_max_y = seg.max.y.min(body.max.y);
        overlap_min_x >= notch.min.x
            && overlap_max_x <= notch.max.x
            && overlap_min_y >= notch.min.y
            && overlap_max_y <= notch.max.y
    }

    /// `rect_minus` must tile the body exactly: cover everything outside the
    /// hole, and nothing inside it.
    #[test]
    fn rect_minus_covers_the_body_except_the_hole_662() {
        let body = Rect::new(Point::new(0, 0), Point::new(100, 100));
        let hole = Rect::new(Point::new(40, 40), Point::new(60, 60));
        let parts = rect_minus(body, hole);

        for x in 0..=100 {
            for y in 0..=100 {
                let p = Point::new(x, y);
                let covered = parts.iter().any(|r| r.contains(p));
                let in_hole = hole.contains(p);
                assert_eq!(
                    covered, !in_hole,
                    "point {p:?}: covered={covered} in_hole={in_hole}"
                );
            }
        }

        // A hole outside the body leaves it whole; a hole swallowing the body
        // leaves nothing.
        assert_eq!(
            rect_minus(body, Rect::new(Point::new(500, 500), Point::new(600, 600))),
            vec![body]
        );
        assert!(rect_minus(body, body.expanded(10)).is_empty());
    }

    /// Board #592 review (F1): the soft-clearance preference must never
    /// reopen #569's `MAX_DETOUR_FACTOR` cap. `strict`'s own `within_bound`
    /// check is `<=`, so the strict route can legally sit EXACTLY at the
    /// cap; adding `SOFT_CLEARANCE_SLACK_GRIDS` more length on top of that
    /// for the padded attempt can then push the padded route past the cap
    /// even though it is still within slack of `strict_len` — measured on a
    /// probe of 40,000 geometries, 145 landed in violation, the worst at
    /// 2.5x the crossing-allowed length against the 2x cap.
    ///
    /// This geometry is tuned so `strict_len` lands exactly at
    /// `MAX_DETOUR_FACTOR * crossing_len` (a tall wall forces a detour over
    /// its top; the wall height is chosen so that detour's length is exactly
    /// 2x the direct straight-line distance) while the padded route — one
    /// more grid of clearance from the wall's top edge — costs enough extra
    /// to cross the cap while still being within
    /// `SOFT_CLEARANCE_SLACK_GRIDS` of `strict_len`.
    ///
    /// Mutation-verified: removing the `within_detour_cap` guard (accepting
    /// the padded route on the slack check alone, the pre-review behavior)
    /// turns this fixture red.
    #[test]
    fn route_hop_degrading_soft_clearance_never_breaches_the_detour_cap_592() {
        let grid = Grid::new(40).unwrap();
        let index = SpatialIndex::new(grid.spacing()).expect("positive bucket size");
        let start = RouteEndpoint::pin(Point::new(0, 0), Orientation::Right);
        let end = RouteEndpoint::pin(Point::new(800, 0), Orientation::Left);
        // A tall wall, narrow in x, centered between the two pins. Its
        // height (360, empirically tuned) is chosen so the strict detour
        // over its top lands exactly on the 2x cap relative to the
        // 800-unit direct distance (strict_len == 1600 == cap).
        let wall = vec![Rect::new(Point::new(300, -360), Point::new(500, 360))];

        let crossing = route_hop_degrading(&index, grid, start, end, &[], &[], &[], &[])
            .expect("crossing fixture must route");
        let strict_and_padded = route_hop_degrading(&index, grid, start, end, &[], &wall, &[], &[])
            .expect("strict fixture must route");

        let crossing_len = route_length(&crossing);
        let result_len = route_length(&strict_and_padded);
        let cap = MAX_DETOUR_FACTOR.saturating_mul(crossing_len.max(1));

        assert!(
            result_len <= cap,
            "soft-clearance preference breached the #569 detour cap: \
             crossing_len={crossing_len} cap={cap} result_len={result_len} \
             (route: {strict_and_padded:?})"
        );
    }

    /// Board #582 review, corrected in the #592 review: caught during this
    /// fix's own development. A symbol's own pins can sit as little as one
    /// grid apart (any of these fixtures' four-sided `L`/`R`/`T`/`B`
    /// symbols), so naively padding EVERY obstacle — including foreign
    /// pins, not just foreign copper — by a full grid can inflate a
    /// neighboring pin on the SAME foreign symbol until it swallows this
    /// hop's own mandatory one-grid exit standoff. Because the padded
    /// attempt is wrapped in `Option` with an unconditional fallback to the
    /// already-accepted strict route (never a hard requirement),
    /// pin-padding can only ever FORFEIT the soft-clearance preference —
    /// it cannot break routing or produce `NoPath`; an earlier version of
    /// this comment overstated it as a correctness hazard. This reproduces
    /// exactly that shape: two pins six grids apart with a foreign symbol's
    /// OTHER pins sitting one grid off each end's exit standoff (`exit_b:
    /// Right` pointing further right, same direction another of that
    /// symbol's own foreign pins sit), so a naive "pad every obstacle"
    /// implementation silently falls back to the strict, 1-grid-clearance
    /// route instead of achieving the real fix's 2-grid win — a length-only
    /// or non-empty-result assertion cannot tell the two apart (board #592
    /// review, F2: the earlier version of this fixture didn't; both
    /// documented pin-padding mutations left it green). Mutation-verified:
    /// reintroducing pin-padding (passing `foreign_pins` through the
    /// copper-padding path instead of the always-unpadded one) turns this
    /// fixture's clearance assertion red.
    #[test]
    fn route_hop_degrading_never_pads_foreign_pins_582() {
        let grid = Grid::new(40).unwrap();
        let index = SpatialIndex::new(grid.spacing()).expect("positive bucket size");
        let start = RouteEndpoint::pin(Point::new(0, 0), Orientation::Right);
        let end = RouteEndpoint::pin(Point::new(360, 0), Orientation::Right);
        let block = vec![Rect::new(Point::new(160, 0), Point::new(240, 0))];
        let foreign_pins = vec![
            Rect::new(Point::new(-80, 0), Point::new(-80, 0)),
            Rect::new(Point::new(-40, -40), Point::new(-40, -40)),
            Rect::new(Point::new(-40, 40), Point::new(-40, 40)),
            Rect::new(Point::new(440, 0), Point::new(440, 0)),
            Rect::new(Point::new(400, -40), Point::new(400, -40)),
            Rect::new(Point::new(400, 40), Point::new(400, 40)),
        ];
        let result = route_hop_degrading(&index, grid, start, end, &foreign_pins, &block, &[], &[])
            .expect("clearance fixture must route");

        // Board #592 review (F2): asserting merely "a detour exists" does
        // NOT discriminate a pin-padding regression — when a foreign pin's
        // padded rect swallows this hop's own exit standoff (the hazard
        // this fixture is about), the padded `try_route` call fails
        // outright and `route_hop_degrading` gracefully FALLS BACK to the
        // strict (unpadded, 1-grid-clearance) route, which still detours
        // around BLOCK — so a length-only or non-empty-result assertion
        // stays green whether or not pins get padded. What actually
        // distinguishes "padding excluded pins correctly" from "padding
        // pins broke the preference and fell back" is the CLEARANCE
        // achieved: 2 grids (the padded win) vs. 1 grid (the fallback).
        let min_gap = result
            .windows(2)
            .map(|pair| {
                let (a, b) = (pair[0], pair[1]);
                if a.y == b.y && a.x.min(b.x) < 240 && a.x.max(b.x) > 160 {
                    a.y.abs()
                } else {
                    i64::MAX
                }
            })
            .min()
            .unwrap_or(i64::MAX);

        assert_eq!(
            min_gap,
            2 * grid.spacing(),
            "expected the full 2-grid soft-clearance win from padding BLOCK \
             (copper) while leaving the foreign pins unpadded, got a \
             {min_gap}-unit gap — this is exactly what a pin-padding \
             regression looks like: the padded attempt fails because a \
             foreign pin's inflated rect swallows this hop's own exit \
             standoff, and the code silently falls back to the strict \
             (1-grid) route (route: {result:?})"
        );
    }

    /// Board #582: a foreign wire sitting between two pins, with enough room
    /// on either side of it for a genuinely wider berth, must be given that
    /// berth — `route_hop_degrading`'s bare hard-avoidance step only forbids
    /// literally touching foreign copper, so without the soft-clearance
    /// preference the cheapest detour hugs it exactly one grid away for the
    /// obstacle's whole length (measured live on board #582: repeated symbol
    /// drags produced routes running collinear-adjacent, a 0-1 grid gap, to
    /// other nets' copper). With room to spare, the preferred route clears
    /// the obstacle by a full extra grid instead. Mutation-verified: forcing
    /// the padded `try_route` call to always return `None` (as if
    /// `SOFT_CLEARANCE_SLACK_GRIDS` didn't exist) reproduces the pre-fix
    /// one-grid-hug route and turns this fixture red; reverting the mutation
    /// turns it green.
    #[test]
    fn route_hop_degrading_prefers_soft_clearance_when_room_allows_582() {
        let grid = Grid::new(40).unwrap();
        let index = SpatialIndex::new(grid.spacing()).expect("positive bucket size");
        let start = RouteEndpoint::pin(Point::new(0, 0), Orientation::Right);
        let end = RouteEndpoint::pin(Point::new(400, 0), Orientation::Left);
        // Two grids of headroom on each side of the block, so a full extra
        // grid of clearance is genuinely achievable without an unbounded
        // detour.
        let block = vec![Rect::new(Point::new(160, 0), Point::new(240, 0))];

        let result = route_hop_degrading(&index, grid, start, end, &[], &block, &[], &[])
            .expect("clearance fixture must route");

        let min_gap = result
            .windows(2)
            .map(|pair| {
                let (a, b) = (pair[0], pair[1]);
                // Perpendicular distance from this segment to the block's
                // nearest edge (y=0), only meaningful for the detour's
                // horizontal run alongside the block.
                if a.y == b.y && a.x.min(b.x) < 240 && a.x.max(b.x) > 160 {
                    a.y.abs()
                } else {
                    i64::MAX
                }
            })
            .min()
            .unwrap_or(i64::MAX);

        assert_eq!(
            min_gap,
            2 * grid.spacing(),
            "expected a full extra grid of clearance from the foreign wire \
             when the geometry has room for it, got a {min_gap}-unit gap \
             (route: {result:?})"
        );
    }

    /// E2b: a landing's detached core copies no document for a capture; one
    /// is made only when something asks for it.
    #[test]
    fn a_detached_core_makes_its_capture_only_when_asked() {
        let document = EditorCore::default().document().clone();
        let connectivity = ConnectivitySnapshot::build(&document);
        let mut core = EditorCore::detached(document, connectivity);
        assert!(core.capture.is_none(), "no capture, so no document copy");
        assert!(!core.queueing());
        assert!(core.take_captured_edits().is_empty());
        core.set_queueing(true);
        assert!(core.queueing(), "asking for one makes it");
    }
}
