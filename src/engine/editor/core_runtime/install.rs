//! Applying ops to a core document and keeping the result only when the core
//! accepts it: the one rule for every apply the editor makes (a landing, a
//! put back, an undo or redo, the repairs that free anchors).

use std::collections::{BTreeMap, BTreeSet};

use crate::core::{Anchor, CoreDocument, NodeId, ResourceLimits};
use crate::ops::schematic::{SchematicKey, SchematicOp, SchematicReg};
use crate::ops::{apply, Op, VersionCheck};

use crate::engine::editor::live_replica::sheet_of;

/// Why the core does not accept a document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// It does not validate.
    Invalid,
    /// It validates and is over a resource limit.
    Limits,
}

/// Why the core does not accept `document`, `None` when it does: it must
/// validate and stay within [`ResourceLimits::PRODUCTION`].
pub(crate) fn refusal(document: &CoreDocument) -> Option<Refusal> {
    if !document.validate().is_empty() {
        Some(Refusal::Invalid)
    } else if over_limits(document) {
        Some(Refusal::Limits)
    } else {
        None
    }
}

/// Whether the core accepts `document`.
pub(crate) fn accepted(document: &CoreDocument) -> bool {
    refusal(document).is_none()
}

/// Whether `document` is over a resource limit.
fn over_limits(document: &CoreDocument) -> bool {
    document
        .check_resource_limits(ResourceLimits::PRODUCTION)
        .is_err()
}

/// Apply `inverse` (the inverse of a batch just applied) to put `document`
/// back exactly.
pub(crate) fn roll_back(document: &mut CoreDocument, inverse: Vec<SchematicOp>) {
    apply(document, inverse, VersionCheck::Skip, 0)
        .expect("the inverse of an applied batch always applies");
}

/// Apply `ops` to `document` in place, keeping it only if the core accepts
/// the result; otherwise put it back exactly.
pub(crate) fn install(document: &mut CoreDocument, ops: &[SchematicOp]) -> Result<(), ()> {
    if ops.is_empty() {
        return Ok(());
    }
    #[cfg(test)]
    super::whole_document_work::note();
    let applied = apply(document, ops.to_vec(), VersionCheck::Skip, 0).map_err(drop)?;
    if accepted(document) {
        return Ok(());
    }
    roll_back(document, applied.inverse);
    Err(())
}

/// One repaired object: the wire path or no-connect whose own write holds
/// it, and the deleted object that caused the repair, if `ops` deleted one
/// (`None` for a pin dropped by a definition change).
#[derive(Debug, Clone)]
pub(crate) struct RepairCause {
    pub(crate) repaired: SchematicKey,
    pub(crate) held_by: SchematicKey,
    pub(crate) deleted: Option<SchematicKey>,
}

/// Apply `ops` to `document` and then the repairs that free the wire ends
/// anchored to what they delete, keeping the result only if the core accepts
/// it; otherwise put the document back exactly. Returns the repair ops
/// (`None` when there are none to make, or the result is refused anyway),
/// with each repaired object's [`RepairCause`].
pub(crate) fn install_freeing_anchors(
    document: &mut CoreDocument,
    ops: &[SchematicOp],
) -> Option<(Vec<SchematicOp>, Vec<RepairCause>)> {
    let touched: Vec<(SchematicKey, bool)> = ops
        .iter()
        .map(|op| (op.key().clone(), matches!(op, Op::Delete { .. })))
        .collect();
    let deleted_from: BTreeSet<_> = ops
        .iter()
        .filter(|op| matches!(op, Op::Delete { .. }))
        .filter_map(|op| sheet_of(document, op.key()))
        .collect();
    let applied = apply(document, ops.to_vec(), VersionCheck::Skip, 0).ok()?;
    let repairs = crate::ops::repair::plan_anchor_repairs(document, &touched, &deleted_from);
    let causes = repair_causes_of(document, ops, &repairs);
    if repairs.is_empty() {
        roll_back(document, applied.inverse);
        return None;
    }
    let Ok(repaired) = apply(document, repairs.clone(), VersionCheck::Skip, 0) else {
        roll_back(document, applied.inverse);
        return None;
    };
    if accepted(document) {
        return Some((repairs, causes));
    }
    roll_back(document, repaired.inverse);
    roll_back(document, applied.inverse);
    None
}

/// The nodes some wire path of `document` ends on, every such wire path
/// among `wires`.
pub(crate) fn nodes_only_on(
    document: &CoreDocument,
    wires: &BTreeSet<SchematicKey>,
) -> BTreeSet<SchematicKey> {
    if wires.is_empty() {
        return BTreeSet::new();
    }
    let mut only: BTreeMap<SchematicKey, bool> = BTreeMap::new();
    for path in document
        .sheets
        .values()
        .flat_map(|sheet| sheet.wire_paths.values())
    {
        let listed = wires.contains(&SchematicKey::WirePath(path.id));
        for edge in path.edges.values() {
            for anchor in [&edge.start.anchor, &edge.end.anchor] {
                if let Anchor::Junction(node) | Anchor::Free(node) = anchor {
                    let all = only.entry(SchematicKey::Node(*node)).or_insert(true);
                    *all &= listed;
                }
            }
        }
    }
    // A no-connect holds its node: never left out.
    for mark in document
        .sheets
        .values()
        .flat_map(|sheet| sheet.no_connects.values())
    {
        if let Some(Anchor::Junction(node) | Anchor::Free(node)) = &mark.anchor {
            *only.entry(SchematicKey::Node(*node)).or_insert(false) = false;
        }
    }
    only.into_iter()
        .filter_map(|(node, all)| all.then_some(node))
        .collect()
}

/// The deleted object a freed anchor named, as a key.
fn anchor_key(anchor: &Anchor) -> SchematicKey {
    match anchor {
        Anchor::Pin(pin) => SchematicKey::Symbol(pin.symbol_id),
        Anchor::Junction(node) | Anchor::Free(node) => SchematicKey::Node(*node),
        Anchor::SheetPin(pin) => SchematicKey::SheetSymbol(pin.sheet_symbol),
        Anchor::Port(port) => SchematicKey::HierarchicalPort(*port),
        Anchor::BusEntry(entry) => SchematicKey::BusEntry(*entry),
    }
}

/// Every repaired object, with the wire path or no-connect whose own write
/// holds it, and the deleted object (a `Delete` in `ops`) that caused it when
/// one did (the first one a freed end was anchored to); the free nodes the
/// repair puts take their wire and its cause. `document` is
/// the document after `ops` and before `repairs`.
fn repair_causes_of(
    document: &CoreDocument,
    ops: &[SchematicOp],
    repairs: &[SchematicOp],
) -> Vec<RepairCause> {
    let deleted: BTreeSet<&SchematicKey> = ops
        .iter()
        .filter(|op| matches!(op, Op::Delete { .. }))
        .map(|op| op.key())
        .collect();
    let mut causes = Vec::new();
    let mut node_cause: Vec<(NodeId, SchematicKey)> = Vec::new();
    for repair in repairs {
        let Op::Set {
            key: SchematicKey::WirePath(id),
            reg: SchematicReg::WireGeometry(fixed),
            ..
        } = repair
        else {
            continue;
        };
        let Some(path) = document
            .sheets
            .values()
            .find_map(|sheet| sheet.wire_paths.get(id))
        else {
            continue;
        };
        let mut cause = None;
        for (edge_id, was) in &path.edges {
            let Some(now) = fixed.edges.get(edge_id) else {
                continue;
            };
            for (before, after) in [(&was.start, &now.start), (&was.end, &now.end)] {
                if before.anchor == after.anchor {
                    continue;
                }
                if let Anchor::Free(node) = &after.anchor {
                    node_cause.push((*node, SchematicKey::WirePath(*id)));
                }
                let key = anchor_key(&before.anchor);
                if cause.is_none() && deleted.contains(&key) {
                    cause = Some(key);
                }
            }
        }
        let wire = SchematicKey::WirePath(*id);
        causes.push(RepairCause {
            repaired: wire.clone(),
            held_by: wire,
            deleted: cause,
        });
    }
    for (node, wire) in node_cause {
        if let Some(deleted) = causes
            .iter()
            .find(|cause| cause.repaired == wire)
            .map(|cause| cause.deleted.clone())
        {
            causes.push(RepairCause {
                repaired: SchematicKey::Node(node),
                held_by: wire,
                deleted,
            });
        }
    }
    // A no-connect the repair deletes (its anchor is gone) is held by its
    // own write.
    for repair in repairs {
        let Op::Delete {
            key: key @ SchematicKey::NoConnect(id),
            ..
        } = repair
        else {
            continue;
        };
        let cause = document
            .sheets
            .values()
            .find_map(|sheet| sheet.no_connects.get(id))
            .and_then(|mark| mark.anchor.as_ref())
            .map(anchor_key)
            .filter(|key| deleted.contains(key));
        causes.push(RepairCause {
            repaired: key.clone(),
            held_by: key.clone(),
            deleted: cause,
        });
    }
    causes
}
