//! What the editor tells the person when a teammate's change took something
//! of theirs, and how to put it back (cloud sync T3.5, §B and §C).

use std::sync::Arc;
use std::time::Instant;

use crate::core::{CoreDocument, NetId, Point};
use crate::ops::repair::Dropped;
use crate::ops::schematic::{SchematicKey, SchematicOp, SchematicValue};
use crate::ops::{Document, Op};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::undo_outcome::{item_ref, item_ref_of_value, ItemRef, RemovedPlaces, Skip, SkipWhy};
use super::SchematicEditor;

/// What the person was doing to an object when it was removed.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum DropVerb {
    Move,
    /// Not produced yet: rotate and mirror commit at once.
    Rotate,
    Edit,
    Other,
}

/// Self-contained: the ops that put the object back with this person's
/// change applied.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PutBackToken(pub Arc<[SchematicOp]>);

/// What [`SchematicEditor::put_back`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PutBackDone {
    /// The ops were applied, as one undo entry.
    Applied,
    /// Everything was already in the document: nothing applied, no undo entry.
    AlreadyThere,
}

#[derive(Debug, thiserror::Error)]
#[error("it can no longer be put back")]
pub struct PutBackGone;

#[derive(Clone, Debug, PartialEq)]
pub struct RenumberedPart {
    pub item: ItemRef,
    pub from: String,
    pub to: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum RepairEvent {
    /// A teammate deleted what this person was changing.
    RemovedWhile {
        item: ItemRef,
        verb: DropVerb,
        by: Option<Uuid>,
        token: PutBackToken,
        made_at: Instant,
        /// The noted outbox row this came from (its `client_seq`): once
        /// the hint is shown, the app calls `App::see_noted` with it so the
        /// header never raises it. `None` for a gesture a landing ended.
        noted: Option<i64>,
    },
    /// A selected-only object someone deleted.
    Removed {
        item: ItemRef,
        by: Option<Uuid>,
    },
    Renumbered {
        parts: Vec<RenumberedPart>,
    },
    NetNameTaken {
        net: Uuid,
        typed: String,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct DroppedSummary {
    pub item: ItemRef,
    pub verb: DropVerb,
    pub by: Option<Uuid>,
    pub token: Option<PutBackToken>,
}

impl PutBackToken {
    /// The keys the token puts back.
    fn keys(&self) -> impl Iterator<Item = &SchematicKey> {
        self.0.iter().map(Op::key)
    }
}

/// The event for `key`, an object of `doc` a landing deletes while the
/// person works on it: the token puts it back as `doc` holds it (their change
/// applied), at `at` when the canvas shows it somewhere `doc` does not yet.
pub(crate) fn removed_while(
    doc: &CoreDocument,
    key: &SchematicKey,
    verb: DropVerb,
    by: Option<Uuid>,
    at: Option<Point>,
    made_at: Instant,
    projection: &SchematicEditor,
) -> Option<RepairEvent> {
    let item = item_ref(doc, key, Some(projection))?;
    let mut scratch = CoreDocument::clone(doc);
    let mut value = scratch.delete(key).ok()?;
    if let (SchematicValue::Symbol(on), Some(at)) = (&mut value, at) {
        on.item.position = at;
    }
    Some(RepairEvent::RemovedWhile {
        item,
        verb,
        by,
        token: PutBackToken(Arc::from(vec![Op::Put {
            key: key.clone(),
            value,
            base_rev: None,
        }])),
        made_at,
        noted: None,
    })
}

/// What the canvas can say about `key`: as `doc` holds it, else as
/// `restore` would put it back, else as a landing last removed it, else a
/// bare item.
fn noted_item(
    doc: &CoreDocument,
    key: &SchematicKey,
    restore: Option<&[SchematicOp]>,
    projection: Option<&SchematicEditor>,
    removed: Option<&RemovedPlaces>,
) -> ItemRef {
    item_ref(doc, key, projection)
        .or_else(|| {
            restore.and_then(|ops| {
                ops.iter().find_map(|op| match op {
                    Op::Put { key: k, value, .. } if k == key => item_ref_of_value(doc, key, value),
                    _ => None,
                })
            })
        })
        .or_else(|| removed.and_then(|r| r.get(key).cloned()))
        .unwrap_or_else(ItemRef::other)
}

fn drop_verb(dropped: &Dropped) -> DropVerb {
    if dropped.moved {
        DropVerb::Move
    } else {
        DropVerb::Edit
    }
}

/// A rejected placement may have no confirmed net. Part references use
/// the same refusal code, so require one unambiguous retained net write.
fn taken_net_name(doc: &CoreDocument, row: &crate::store::doc_outbox::Refusal) -> Option<String> {
    let (uuid, typed) = crate::services::live_docs::parse_name_taken(&row.reason)?;
    let id = NetId::new(uuid);
    if doc.logical_nets.contains_key(&id) {
        return Some(typed);
    }
    (row.refused_net == Some(uuid)).then_some(typed)
}

/// The header's rows (§C) from the kept outbox rows alone, so they hold
/// across a restart. Pass `refusals()` and `noted()` merged in `client_seq`
/// order: for each row with dropped changes or a net name
/// refusal, in `client_seq` order, its dropped items (each with Put it back
/// when the account sent the value) and the refused net name.
pub fn dropped_summaries(
    rows: &[crate::store::doc_outbox::Refusal],
    doc: &CoreDocument,
) -> Vec<(i64, Vec<DroppedSummary>, Option<String>)> {
    let mut out = Vec::new();
    for row in rows {
        let drops: Vec<DroppedSummary> = row
            .notes
            .iter()
            .flat_map(|n| &n.dropped)
            .map(|d| DroppedSummary {
                item: noted_item(doc, &d.key, d.restore.as_deref(), None, None),
                verb: drop_verb(d),
                by: d.by,
                token: d.restore.clone().map(|ops| PutBackToken(ops.into())),
            })
            .collect();
        let name = taken_net_name(doc, row);
        if !drops.is_empty() || name.is_some() {
            out.push((row.client_seq, drops, name));
        }
    }
    out
}

impl SchematicEditor {
    /// What the account said about one of this person's own changes (a
    /// note from `LiveStatus::notes_since`, each handed over once): a dropped
    /// change becomes `RemovedWhile` (made when the person made it), renumbered
    /// parts one `Renumbered`, a net name refusal `NetNameTaken`, and each kept
    /// undo op an undo correction; each unsure key (an undo that applied over
    /// history the account no longer holds) an undo correction with
    /// `SkipWhy::Unsure`. Notes on other documents are left.
    pub fn apply_live_note(&mut self, note: &crate::services::live_docs::LiveNote, now: Instant) {
        if note.doc != crate::ops::DocKind::Schematic {
            return;
        }
        let ago = std::time::SystemTime::now()
            .duration_since(note.made_at)
            .unwrap_or_default();
        let made_at = now.checked_sub(ago).unwrap_or(now);
        let doc = self.core.document_shared();
        for dropped in &note.notes.dropped {
            let item = noted_item(
                &doc,
                &dropped.key,
                dropped.restore.as_deref(),
                Some(self),
                Some(self.core.removed_places()),
            );
            if crate::ops::Document::contains(&*doc, &dropped.key) {
                self.noted_removals.push_back(dropped.key.clone());
                if self.noted_removals.len() > 64 {
                    self.noted_removals.pop_front();
                }
            }
            self.repair_events.push(RepairEvent::RemovedWhile {
                item,
                verb: drop_verb(dropped),
                by: dropped.by,
                token: PutBackToken(dropped.restore.clone().unwrap_or_default().into()),
                made_at,
                noted: Some(note.client_seq),
            });
        }
        let parts: Vec<RenumberedPart> = note
            .notes
            .renumbered
            .iter()
            .filter_map(|r| {
                item_ref(&doc, &SchematicKey::Symbol(r.symbol), Some(self)).map(|item| {
                    RenumberedPart {
                        item,
                        from: r.from.clone(),
                        to: r.to.clone(),
                    }
                })
            })
            .collect();
        if !parts.is_empty() {
            self.repair_events.push(RepairEvent::Renumbered { parts });
        }
        if let Some((net, typed)) = note.refused_name.as_ref() {
            if doc.logical_nets.contains_key(&NetId::new(*net)) {
                self.repair_events.push(RepairEvent::NetNameTaken {
                    net: *net,
                    typed: typed.clone(),
                });
            }
        }
        for kept in &note.notes.kept {
            let item = noted_item(
                &doc,
                &kept.key,
                None,
                Some(self),
                Some(self.core.removed_places()),
            );
            self.undo_corrections.push(Skip {
                item,
                by: kept.by,
                why: if kept.removed {
                    SkipWhy::Removed
                } else {
                    SkipWhy::Changed
                },
            });
        }
        let dropped: std::collections::BTreeSet<&SchematicKey> =
            note.notes.dropped.iter().map(|d| &d.key).collect();
        let mut seen = std::collections::BTreeSet::new();
        for key in &note.notes.unsure {
            // An op that was dropped did not apply; one key is one item.
            if dropped.contains(key) || !seen.insert(key) {
                continue;
            }
            let item = noted_item(
                &doc,
                key,
                None,
                Some(self),
                Some(self.core.removed_places()),
            );
            self.undo_corrections.push(Skip {
                item,
                by: None,
                why: SkipWhy::Unsure,
            });
        }
    }

    /// What the teammates' changes did to this person's work since the last
    /// call.
    pub fn take_repair_events(&mut self) -> Vec<RepairEvent> {
        std::mem::take(&mut self.repair_events)
    }

    /// Whether [`Self::put_back`] would work now: the token has ops and the
    /// document accepts them (or already holds everything they put back).
    /// Clones and validates the document: call it on click, not every frame.
    pub fn can_put_back(&self, token: &PutBackToken) -> bool {
        if token.0.is_empty() {
            return false;
        }
        self.holds_all(token) || self.core.can_reapply(&token.0)
    }

    /// Put back what a teammate removed, with this person's change on it, as
    /// an ordinary undoable edit. Already back is fine.
    pub fn put_back(&mut self, token: &PutBackToken) -> Result<PutBackDone, PutBackGone> {
        if token.0.is_empty() {
            return Err(PutBackGone);
        }
        if self.holds_all(token) {
            return Ok(PutBackDone::AlreadyThere);
        }
        // Refused before input ends: a token the document no longer takes
        // leaves a drag or an inspector edit in progress as it was.
        if !self.core.can_reapply(&token.0) {
            return Err(PutBackGone);
        }
        // End input first, as `undo()` does: a drag or an edit in progress
        // is dropped.
        self.cancel_primary_symbol_drag();
        self.core.discard_pending_stage();
        self.pending_edit_snapshot = None;
        self.discard_wire_chain();
        self.cancel_bus_chain();
        self.core.reapply(&token.0)?;
        self.restore_projection_from_core();
        Ok(PutBackDone::Applied)
    }

    fn holds_all(&self, token: &PutBackToken) -> bool {
        token.keys().all(|key| self.core.document().contains(key))
    }
}
