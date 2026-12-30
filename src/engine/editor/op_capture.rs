//! Cloud sync seam (tokito#1421, T2.3): every committed change to the
//! editor's canonical document, as replicated ops.
//!
//! Always on: every commit costs one diff against `baseline` (an ordered
//! pass over both documents, cloning only what changed) and applying those
//! ops to it in place; the inverse it yields is the undo step. The outbox
//! queue is kept only while live docs are on (`queueing`): the app turns it
//! on for each new core while the live-docs outbox is on (T2.4) and drains
//! it into the outbox with each save. Remote changes landing in place (T2.5,
//! `live_replica`) record their versions in `revs` and move `baseline` with
//! them, so they are never captured as this editor's edits.
//!
//! There is no per-commit document clone: the baseline is kept current by
//! the very ops it emits, the property `apply(before, diff(before, after))
//! == after` that tokito-doc-ops tests. When the queue fills, the baseline
//! still follows every commit (the undo steps need their inverses); the
//! queue instead keeps the document as it was when it filled, and the next
//! drain diffs that gap. While behind, one extra document copy is held.

use crate::core::CoreDocument;
use crate::ops::schematic::{synced_projection, SchematicKey, SchematicOp};
use crate::ops::wire::encoded_len;
use crate::ops::{apply, diff, Intent, Revs, VersionCheck};
use std::collections::VecDeque;

/// Edits held before the consumer drains them. Past this the capture stops
/// diffing and the next drain returns everything since as one coalesced edit:
/// bounded memory, nothing lost (ops carry absolute values).
pub const MAX_CAPTURED_EDITS: usize = 256;
/// The same bound by encoded size: a few large edits (a paste, an AI apply)
/// can hold more than many small ones.
pub const MAX_CAPTURED_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct OpCapture {
    /// The document the captured ops lead to. Derived ERC markers aside,
    /// equal to the editor's document after every recorded commit.
    baseline: CoreDocument,
    /// Object versions this editor has seen; each op carries its object's.
    revs: Revs<SchematicKey>,
    /// Each with what made it: an edit, or the editor's undo or redo.
    edits: VecDeque<(Intent, Vec<SchematicOp>)>,
    /// The encoded size of `edits`.
    bytes: usize,
    /// The queue filled: the document as `baseline` was when it did (plus
    /// the landings since), so the next drain diffs the gap. Only while
    /// queueing.
    overflow_base: Option<CoreDocument>,
    /// Whether commits are kept for the outbox. The diff and the inverse are
    /// computed either way.
    queueing: bool,
}

/// What one commit wrote and what undoes it.
#[derive(Debug, Clone)]
pub struct Recorded {
    pub ops: Vec<SchematicOp>,
    pub inverse: Vec<SchematicOp>,
}

impl OpCapture {
    pub fn new(document: &CoreDocument) -> Self {
        Self {
            baseline: synced_projection(document),
            revs: Revs::new(),
            edits: VecDeque::new(),
            bytes: 0,
            overflow_base: None,
            queueing: false,
        }
    }

    /// Whether commits are being kept for the outbox.
    pub fn queueing(&self) -> bool {
        self.queueing
    }

    /// Start or stop keeping commits for the outbox. Starting queues from the
    /// baseline as it is now, with no back-fill; stopping drops whatever was
    /// queued and not taken.
    pub fn set_queueing(&mut self, on: bool) {
        self.queueing = on;
        if !on {
            self.edits.clear();
            self.bytes = 0;
            self.overflow_base = None;
        }
    }

    /// Record whatever `document` changed since the last recorded commit.
    /// `None` when nothing changed (or the change did not replay on the
    /// baseline, and the step is not undoable). While queueing, the ops join
    /// the queue; when the queue is full they wait for the next drain's
    /// difference.
    pub fn record_with(&mut self, intent: Intent, document: &CoreDocument) -> Option<Recorded> {
        if self.queueing
            && self.overflow_base.is_none()
            && (self.edits.len() >= MAX_CAPTURED_EDITS || self.bytes >= MAX_CAPTURED_BYTES)
        {
            self.overflow_base = Some(self.baseline.clone());
        }
        let (ops, inverse) = self.advance(document)?;
        if self.queueing && self.overflow_base.is_none() {
            self.bytes += encoded_len(&ops);
            self.edits.push_back((intent, ops.clone()));
        }
        Some(Recorded { ops, inverse })
    }

    /// The document changed by writes that are already queued another way
    /// (a save's own part links and stamps, cloud sync D17): move the
    /// baseline to it without queueing a batch, and return what changed and
    /// what undoes it. Behind, the caller records instead: the drain's
    /// difference would carry it anyway.
    pub(crate) fn absorb(&mut self, document: &CoreDocument) -> Option<Recorded> {
        debug_assert!(!self.behind(), "absorb is not for a capture that is behind");
        let (ops, inverse) = self.advance(document)?;
        Some(Recorded { ops, inverse })
    }

    /// The edits recorded and not yet drained, oldest first.
    pub(crate) fn undrained(&self) -> impl Iterator<Item = &[SchematicOp]> {
        self.edits.iter().map(|(_, ops)| ops.as_slice())
    }

    /// Whether the queue filled: the last commits' ops are held only as a
    /// difference from `overflow_base`.
    pub(crate) fn behind(&self) -> bool {
        self.overflow_base.is_some()
    }

    /// What the document changed since the queue filled, without taking it.
    pub(crate) fn unrecorded(&self, document: &CoreDocument) -> Vec<SchematicOp> {
        let base = self.overflow_base.as_ref().unwrap_or(&self.baseline);
        diff(base, document, &self.revs)
    }

    /// The document the recorded ops lead to (derived fields cleared).
    pub(crate) fn baseline(&self) -> &CoreDocument {
        &self.baseline
    }

    pub(crate) fn revs(&self) -> &Revs<SchematicKey> {
        &self.revs
    }

    /// Take `other`'s object versions: a copy of this core that replaced
    /// it kept seeing the account's transactions.
    pub(crate) fn adopt_versions(&mut self, other: &OpCapture) {
        self.revs = other.revs.clone();
    }

    /// A committed transaction from the account: its objects now carry its
    /// version.
    pub(crate) fn record_versions(&mut self, touched: &[(SchematicKey, bool)], seq: u64) {
        self.revs.record(touched, seq);
    }

    /// Remote ops landed in the document: move the baseline with them, so
    /// they are never captured as this editor's edits. Behind, the queue's
    /// base is older than the document, so each op is applied to it on its
    /// own and one that does not fit is left to the drain's difference.
    pub(crate) fn follow(&mut self, ops: &[SchematicOp], document: &CoreDocument) {
        if let Err(error) = apply(&mut self.baseline, ops.to_vec(), VersionCheck::Skip, 0) {
            // The baseline equals the document before the landing, so
            // this is unreachable; resync rather than drift.
            debug_assert!(false, "landed ops do not replay on the baseline: {error}");
            tracing::error!(%error, "cloud sync: landed ops do not replay on the capture baseline");
            self.baseline = synced_projection(document);
        }
        if let Some(base) = self.overflow_base.as_mut() {
            for op in ops {
                let _ = apply(base, vec![op.clone()], VersionCheck::Skip, 0);
            }
        }
    }

    /// Every edit recorded since the last drain, oldest first, one op batch
    /// per commit (or one coalesced batch for the stretch after the queue
    /// filled; that one is an edit whatever made its commits).
    pub fn drain(&mut self, document: &CoreDocument) -> Vec<(Intent, Vec<SchematicOp>)> {
        self.bytes = 0;
        let mut edits: Vec<_> = self.edits.drain(..).collect();
        if let Some(base) = self.overflow_base.take() {
            let gap = diff(&base, document, &self.revs);
            if !gap.is_empty() {
                edits.push((Intent::Edit, gap));
            }
        }
        edits
    }

    /// Diff `document` against the baseline and move the baseline to it.
    /// Returns the ops and what undoes them.
    fn advance(&mut self, document: &CoreDocument) -> Option<(Vec<SchematicOp>, Vec<SchematicOp>)> {
        let ops = diff(&self.baseline, document, &self.revs);
        if ops.is_empty() {
            return None;
        }
        let inverse = match apply(&mut self.baseline, ops.clone(), VersionCheck::Skip, 0) {
            Ok(applied) => applied.inverse,
            Err(error) => {
                // A diff that does not apply to its own before is a doc-ops
                // bug; the property tests exist to make this unreachable.
                // Resync rather than drift. The step is not undoable.
                debug_assert!(false, "captured ops do not replay: {error}");
                tracing::error!(%error, "cloud sync: captured schematic ops do not replay");
                self.baseline = synced_projection(document);
                return None;
            }
        };
        Some((ops, inverse))
    }
}

/// Fixtures shared by the cloud sync tests and timing reports.
#[cfg(test)]
pub(crate) mod tests_support {
    use crate::core::{CoreDocument, Point};
    use crate::engine::editor::core_runtime::EditorCore;
    use crate::models::{v2_from_core, SchematicDocument};

    pub(crate) fn fixture() -> SchematicDocument {
        serde_json::from_str(include_str!(
            "../../../tests/fixtures/qa-analog-cloud-v5.json"
        ))
        .unwrap()
    }

    /// The real fixture tiled `copies` times onto one sheet, each copy with
    /// fresh ids and shifted clear of the others: a large, valid, real design.
    pub(crate) fn tiled(copies: usize) -> SchematicDocument {
        let base = EditorCore::from_v2(&fixture()).unwrap().document().clone();
        let text = serde_json::to_string(&base).unwrap();
        let mut big = base.clone();
        let sheet_id = big.sheets.keys().next().unwrap().clone();
        for copy in 1..copies {
            // Every uuid in the copy is replaced by a derived one, so anchors
            // and net references stay consistent within the copy.
            let mut remapped = String::with_capacity(text.len());
            let mut rest = text.as_str();
            while let Some(start) = rest.find('"') {
                remapped.push_str(&rest[..=start]);
                rest = &rest[start + 1..];
                let end = rest.find('"').unwrap();
                let token = &rest[..end];
                match uuid::Uuid::parse_str(token) {
                    Ok(id) if token.len() == 36 => {
                        remapped.push_str(&uuid::Uuid::new_v5(&id, &copy.to_le_bytes()).to_string())
                    }
                    _ => remapped.push_str(token),
                }
                remapped.push('"');
                rest = &rest[end + 1..];
            }
            remapped.push_str(rest);
            let mut tile: CoreDocument = serde_json::from_str(&remapped).unwrap();
            let dx = 4_000 * (copy as i64 % 20);
            let dy = 3_000 * (copy as i64 / 20);
            let shift = |p: &mut Point| {
                p.x += dx;
                p.y += dy;
            };
            let sheet = tile.sheets.remove(&sheet_id).unwrap();
            let target = big.sheets.get_mut(&sheet_id).unwrap();
            for (id, mut symbol) in sheet.symbols {
                shift(&mut symbol.position);
                target.symbols.insert(id, symbol);
            }
            for (id, mut node) in sheet.nodes {
                shift(&mut node.position);
                target.nodes.insert(id, node);
            }
            for (id, mut path) in sheet.wire_paths {
                for edge in path.edges.values_mut() {
                    shift(&mut edge.start.position);
                    shift(&mut edge.end.position);
                }
                target.wire_paths.insert(id, path);
            }
            for (id, mut port) in sheet.power_ports {
                shift(&mut port.position);
                target.power_ports.insert(id, port);
            }
            for (id, mut label) in sheet.labels {
                shift(&mut label.position);
                target.labels.insert(id, label);
            }
            for (id, mut item) in sheet.no_connects {
                shift(&mut item.position);
                target.no_connects.insert(id, item);
            }
            for (id, mut item) in sheet.text_items {
                shift(&mut item.position);
                target.text_items.insert(id, item);
            }
            big.logical_nets.extend(tile.logical_nets);
        }
        let errors = big.validate();
        assert!(errors.is_empty(), "tiled fixture is valid: {errors:?}");
        v2_from_core(&big).unwrap().document
    }
}

#[cfg(test)]
mod tests {
    use super::tests_support::{fixture, tiled};
    use super::*;
    use crate::core::{Command, Point, SheetId, SymbolId};
    use crate::engine::editor::core_runtime::EditorCore;
    use std::time::Instant;

    fn first_symbol(core: &EditorCore) -> (SheetId, SymbolId, Point) {
        let (sheet_id, sheet) = core
            .document()
            .sheets
            .iter()
            .find(|(_, sheet)| !sheet.symbols.is_empty())
            .unwrap();
        let symbol = sheet.symbols.values().next().unwrap();
        (sheet_id.clone(), symbol.id, symbol.position)
    }

    /// Drag `symbol` somewhere near `at` that the core accepts (some spots
    /// collapse a wire to zero length and are refused). Returns how long the
    /// accepted commit took.
    fn drag(
        core: &mut EditorCore,
        sheet: &SheetId,
        symbol: SymbolId,
        at: Point,
        seed: i64,
    ) -> std::time::Duration {
        (0..64)
            .find_map(|n| {
                let k = seed * 7 + n;
                let to = Point::new(at.x + 200 * (k % 9 - 4), at.y + 160 * (k % 5 - 2));
                let started = Instant::now();
                let committed = core.commit_symbol_gesture(
                    sheet,
                    vec![Command::MoveSymbol {
                        sheet: sheet.clone(),
                        symbol,
                        to,
                    }],
                    &[symbol],
                );
                committed.is_ok().then(|| started.elapsed())
            })
            .expect("some nearby spot accepts the symbol")
    }

    /// Replaying every captured batch onto the opening document reproduces
    /// the editor's document, through real gestures, undo and redo.
    #[test]
    fn captured_ops_replay_real_editor_commits() {
        let mut core = EditorCore::from_v2(&fixture()).unwrap();
        let opened = synced_projection(core.document());
        core.set_queueing(true);
        let (sheet, symbol, at) = first_symbol(&core);
        for step in 1..=4i64 {
            drag(&mut core, &sheet, symbol, at, step);
        }
        core.undo().unwrap();
        core.undo().unwrap();
        core.redo().unwrap();
        // An AI-style apply: a whole v2 projection published at once.
        let mut staged = core.export_v2().unwrap();
        staged.symbols[0].value = Some("47k".into());
        core.commit_v2(&staged).unwrap();

        let edits = core.take_captured_edits();
        assert_eq!(edits.len(), 8, "one batch per commit, undo and redo");
        let intents: Vec<Intent> = edits.iter().map(|(intent, _)| *intent).collect();
        assert_eq!(
            intents,
            [
                Intent::Edit,
                Intent::Edit,
                Intent::Edit,
                Intent::Edit,
                Intent::Undo,
                Intent::Undo,
                Intent::Redo,
                Intent::Edit,
            ],
            "what made each batch: four drags, two undos, a redo, the apply"
        );
        let mut replica = opened;
        for (_, ops) in edits {
            apply(&mut replica, ops, VersionCheck::Skip, 0).unwrap();
        }
        assert_eq!(replica, synced_projection(core.document()));
        assert!(core.take_captured_edits().is_empty(), "drained");
    }

    /// A staged projection is not an edit: publishing derived data while it
    /// is pending, then discarding it (tokito#673), emits nothing.
    #[test]
    fn a_discarded_stage_is_never_captured() {
        let mut core = EditorCore::from_v2(&fixture()).unwrap();
        let opened = synced_projection(core.document());
        core.set_queueing(true);
        let mut staged = core.export_v2().unwrap();
        staged.symbols[0].value = Some("staged only".into());
        core.stage_v2(&staged).unwrap();
        assert!(core.has_pending_stage());
        let mut derived = core.export_v2().unwrap();
        derived.erc_markers.push(crate::models::DocumentErcMarker {
            id: uuid::Uuid::from_u128(77),
            sheet_id: crate::models::DEFAULT_SHEET_ID.into(),
            severity: "error".into(),
            code: "ERC_TEST".into(),
            message: "derived".into(),
            position: crate::models::DocumentPoint { x: 0.0, y: 0.0 },
            instance_ref: None,
            net_name: None,
        });
        core.publish_derived_v2(&derived).unwrap();
        assert!(
            core.take_captured_edits().is_empty(),
            "nothing committed yet"
        );
        core.discard_pending_stage();
        assert!(core.take_captured_edits().is_empty());
        assert_eq!(synced_projection(core.document()), opened);
    }

    /// A save's own writes, installed through `publish_saved_v2`, are not
    /// this editor's edits again (cloud sync D17).
    #[test]
    fn a_saves_own_writes_are_not_captured_again() {
        let mut core = EditorCore::from_v2(&fixture()).unwrap();
        core.set_queueing(true);
        let mut saved = core.export_v2().unwrap();
        saved.symbols[0]
            .fields
            .insert("MPN".into(), "STAMPED".into());
        core.publish_saved_v2(&saved).unwrap();
        assert!(core.take_captured_edits().is_empty(), "the save queued it");
        let after_save = synced_projection(core.document());
        let mut edited = core.export_v2().unwrap();
        edited.symbols[0].value = Some("47k".into());
        core.commit_v2(&edited).unwrap();
        let edits = core.captured_ops();
        assert_eq!(edits.len(), 1);
        let mut replica = after_save;
        for ops in edits {
            apply(&mut replica, ops, VersionCheck::Skip, 0).unwrap();
        }
        assert_eq!(replica, synced_projection(core.document()));
    }

    #[test]
    fn a_derived_publish_is_still_captured() {
        let mut core = EditorCore::from_v2(&fixture()).unwrap();
        core.set_queueing(true);
        let mut derived = core.export_v2().unwrap();
        derived.symbols[0]
            .fields
            .insert("MPN".into(), "DERIVED".into());
        core.publish_derived_v2(&derived).unwrap();
        assert_eq!(core.captured_ops().len(), 1);
    }

    /// Edits made while the save was out go up after the save's own queue:
    /// the save's writes are captured again after them, so the account ends
    /// where the editor is (cloud sync D17).
    #[test]
    fn a_saves_own_writes_go_up_again_behind_an_undrained_edit() {
        let mut core = EditorCore::from_v2(&fixture()).unwrap();
        core.set_queueing(true);
        // The fixture is not canonical under a round trip: settle it first, so
        // the save's diff and the capture don't both carry the normalisation.
        let settled = core.export_v2().unwrap();
        core.commit_v2(&settled).unwrap();
        core.discard_captured();
        let sent = synced_projection(core.document());
        let original = core.export_v2().unwrap();
        // During the save: MPN set and set back, undrained.
        let mut edited = original.clone();
        edited.symbols[0].fields.insert("MPN".into(), "MINE".into());
        core.commit_v2(&edited).unwrap();
        core.commit_v2(&original).unwrap();
        let mut saved = original.clone();
        saved.symbols[0]
            .fields
            .insert("MPN".into(), "STAMPED".into());
        let stored = synced_projection(EditorCore::from_v2(&saved).unwrap().document());
        core.publish_saved_v2(&saved).unwrap();
        // The account replays the save's own queue first (as
        // `store::schematic::queue_edits` diffs it), then the next drain.
        let mut account = sent.clone();
        apply(
            &mut account,
            diff(&sent, &stored, &Revs::new()),
            VersionCheck::Skip,
            0,
        )
        .unwrap();
        for ops in core.captured_ops() {
            apply(&mut account, ops, VersionCheck::Skip, 0).unwrap();
        }
        assert_eq!(account, synced_projection(core.document()));
    }

    #[test]
    fn capture_is_off_by_default_and_costs_nothing() {
        let mut core = EditorCore::from_v2(&fixture()).unwrap();
        assert!(!core.queueing());
        let (sheet, symbol, at) = first_symbol(&core);
        drag(&mut core, &sheet, symbol, at, 1);
        assert!(core.can_undo(), "the gesture committed");
        assert!(core.take_captured_edits().is_empty());
    }

    /// Past the cap, edits coalesce into one batch: bounded and lossless.
    #[test]
    fn a_full_queue_coalesces_instead_of_dropping() {
        let mut core = EditorCore::from_v2(&fixture()).unwrap();
        let opened = synced_projection(core.document());
        core.set_queueing(true);
        let (sheet, symbol, at) = first_symbol(&core);
        for step in 1..=(MAX_CAPTURED_EDITS as i64 + 5) {
            drag(&mut core, &sheet, symbol, at, step);
        }
        let edits = core.captured_ops();
        assert_eq!(edits.len(), MAX_CAPTURED_EDITS + 1);
        let mut replica = opened;
        for ops in edits {
            apply(&mut replica, ops, VersionCheck::Skip, 0).unwrap();
        }
        assert_eq!(replica, synced_projection(core.document()));
    }

    /// With the queue full the baseline still follows each commit, so every
    /// edit still adds an undo step and its undo takes it back.
    #[test]
    fn a_full_queue_still_records_undo_steps() {
        let mut core = EditorCore::from_v2(&fixture()).unwrap();
        core.set_queueing(true);
        let (sheet, symbol, at) = first_symbol(&core);
        for step in 1..=(MAX_CAPTURED_EDITS as i64 + 1) {
            drag(&mut core, &sheet, symbol, at, step);
        }
        let position = |core: &EditorCore| core.document().sheets[&sheet].symbols[&symbol].position;
        for step in 1..=3i64 {
            let before = position(&core);
            let epoch = core.journal().epoch();
            drag(&mut core, &sheet, symbol, at, 1_000 + step);
            assert!(
                core.journal().epoch() > epoch,
                "the full queue still records"
            );
            assert_ne!(position(&core), before, "the drag moved the part");
            core.undo().unwrap().expect("a step to undo");
            assert_eq!(position(&core), before, "the undo takes the step back");
            core.redo().unwrap().expect("a step to redo");
        }
    }

    /// A few large edits fill the queue by size before they fill it by
    /// count, and still coalesce rather than drop.
    #[test]
    fn large_edits_fill_the_queue_by_bytes() {
        let mut core = EditorCore::from_v2(&fixture()).unwrap();
        let opened = synced_projection(core.document());
        core.set_queueing(true);
        let mut staged = core.export_v2().unwrap();
        // Each commit rewrites one field to ~1 MiB of text.
        for step in 0..12 {
            staged.symbols[0].value = Some(format!("{step}{}", "x".repeat(1 << 20)));
            core.commit_v2(&staged).unwrap();
        }
        let edits = core.captured_ops();
        let full = MAX_CAPTURED_BYTES / (1 << 20);
        assert!(
            edits.len() <= full + 2,
            "{} batches held past an {MAX_CAPTURED_BYTES}-byte cap",
            edits.len()
        );
        let mut replica = opened;
        for ops in edits {
            apply(&mut replica, ops, VersionCheck::Skip, 0).unwrap();
        }
        assert_eq!(replica, synced_projection(core.document()));
    }

    /// Diff cost per gesture on a large real design. Run with
    /// `cargo test -p tokito-schematic-engine --release op_capture_cost -- --ignored --nocapture`.
    #[test]
    #[ignore = "timing report, not a pass/fail test"]
    fn op_capture_cost_on_a_large_design() {
        let copies = std::env::var("TOKITO_OP_CAPTURE_COPIES")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(300);
        let document = tiled(copies);
        let mut core = EditorCore::from_v2(&document).unwrap();
        let sheet = core.document().sheets.values().next().unwrap();
        let (symbols, paths) = (sheet.symbols.len(), sheet.wire_paths.len());
        let bytes = serde_json::to_vec(core.document()).unwrap().len();
        let (sheet_id, symbol, at) = first_symbol(&core);
        let gestures = 40i64;
        let mut commit = Vec::new();
        let mut diffs = Vec::new();
        let mut applies = Vec::new();
        let mut ops_per_gesture = Vec::new();
        let mut baseline = synced_projection(core.document());
        let started = Instant::now();
        let copy = core.document().clone();
        let clone = started.elapsed();
        drop(copy);
        for step in 0..gestures {
            commit.push(drag(&mut core, &sheet_id, symbol, at, step));
            let started = Instant::now();
            let ops = diff(&baseline, core.document(), &Revs::new());
            diffs.push(started.elapsed());
            ops_per_gesture.push(ops.len());
            let started = Instant::now();
            apply(&mut baseline, ops, VersionCheck::Skip, 0).unwrap();
            applies.push(started.elapsed());
        }
        assert_eq!(baseline, synced_projection(core.document()));
        let median = |samples: &mut Vec<std::time::Duration>| {
            samples.sort();
            samples[samples.len() / 2]
        };
        let worst = |samples: &[std::time::Duration]| *samples.iter().max().unwrap();
        println!(
            "op capture on {symbols} symbols, {paths} wire paths ({bytes} bytes of core JSON), \
             {gestures} symbol-drag gestures: the gesture's own commit median {:?}; one \
             document clone {clone:?}; diff median {:?} (max {:?}); apply to the baseline \
             median {:?} (max {:?}); ops per gesture {:?}",
            median(&mut commit),
            median(&mut diffs),
            worst(&diffs),
            median(&mut applies),
            worst(&applies),
            ops_per_gesture.iter().max(),
        );
    }
}
