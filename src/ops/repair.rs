//! Repairs for schematic edits that land on a document someone else changed
//! (cloud sync T3.5): delete wins, a wire never keeps an anchor on a deleted
//! part, and two parts never share an automatic reference.
//!
//! All rules are pure functions of the document and the ops; the owner of the
//! document applies them to a tx and stores [`Notes`] with it, so the author
//! hears what changed.

use crate::core::{
    Anchor, CoreDocument, NetId, NoConnectId, NodeId, NodeKind, Sheet, SheetId, SymbolId,
    SymbolInstance, TopologyNode, WirePath, WirePathId,
};
use crate::ops::apply::{apply, ApplyError, VersionCheck};
use crate::ops::op::Document;
use crate::ops::refdes;
use crate::ops::schematic::{
    OnSheet, SchematicKey, SchematicOp, SchematicReg, SchematicValue, WireGeometry,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// What the server did to a tx so it could apply (and what the author is told).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Notes {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dropped: Vec<Dropped>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub renumbered: Vec<Renumbered>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kept: Vec<Kept>,
    /// Undo or redo ops applied on a copy older than the recorded history:
    /// a teammate may have written these since.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unsure: Vec<SchematicKey>,
}

impl Notes {
    /// Nothing was done to the tx.
    pub fn is_empty(&self) -> bool {
        self.dropped.is_empty()
            && self.renumbered.is_empty()
            && self.kept.is_empty()
            && self.unsure.is_empty()
    }
}

/// Ops on an object someone had deleted, left out; `restore` puts it back with
/// the author's change applied (absent when the deleted value is not known).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Dropped {
    pub key: SchematicKey,
    /// Indexes into the batch that was sent.
    pub ops: Vec<u32>,
    pub by: Option<Uuid>,
    pub restore: Option<Vec<SchematicOp>>,
    /// Every dropped op wrote the object's placement: the person moved it.
    #[serde(default)]
    pub moved: bool,
}

/// A created part whose reference was taken, given the next free number.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Renumbered {
    pub symbol: SymbolId,
    pub from: String,
    pub to: String,
}

/// An undo or redo op not applied because someone else wrote it since.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Kept {
    pub key: SchematicKey,
    pub by: Option<Uuid>,
    pub removed: bool,
}

/// A deleted object's last value and who deleted it (the server's tombstones).
pub trait Tombstones {
    fn last(&self, key: &SchematicKey) -> Option<(&SchematicValue, Option<Uuid>)>;
}

/// Split `ops` before applying: ops on objects missing from `doc` (Set, Put
/// replace) are dropped and reported; creates and deletes pass. An object
/// created or deleted earlier in the same batch counts as it stands there.
/// Each op comes with its index in the batch the client sent (an undo filter
/// may have removed some), and `Dropped.ops` reports those indexes.
pub fn drop_on_deleted(
    doc: &CoreDocument,
    ops: &[(u32, SchematicOp)],
    graves: &dyn Tombstones,
) -> (Vec<SchematicOp>, Vec<Dropped>) {
    let mut kept = Vec::with_capacity(ops.len());
    let mut by_key: BTreeMap<SchematicKey, Vec<(u32, SchematicOp)>> = BTreeMap::new();
    let mut order: Vec<SchematicKey> = Vec::new();
    let mut created = BTreeSet::new();
    let mut deleted = BTreeSet::new();
    for (index, op) in ops.iter().cloned() {
        let key = op.key().clone();
        let present = (doc.contains(&key) || created.contains(&key)) && !deleted.contains(&key);
        match &op {
            SchematicOp::Put { base_rev: None, .. } => {
                deleted.remove(&key);
                created.insert(key);
                kept.push(op);
            }
            SchematicOp::Delete { .. } => {
                created.remove(&key);
                deleted.insert(key);
                kept.push(op);
            }
            SchematicOp::Put { .. } | SchematicOp::Set { .. } if present => kept.push(op),
            SchematicOp::Put { .. } | SchematicOp::Set { .. } => {
                if !by_key.contains_key(&key) {
                    order.push(key.clone());
                }
                by_key.entry(key).or_default().push((index, op));
            }
        }
    }
    let dropped = order
        .into_iter()
        .map(|key| {
            let dropped = by_key.remove(&key).expect("every ordered key has ops");
            let grave = graves.last(&key);
            let restore = restore_ops(doc, &key, grave.map(|(value, _)| value), &dropped);
            Dropped {
                key,
                ops: dropped.iter().map(|(index, _)| *index).collect(),
                by: grave.and_then(|(_, by)| by),
                restore,
                moved: dropped.iter().all(|(_, op)| {
                    matches!(op, SchematicOp::Set { reg, .. } if <CoreDocument as crate::ops::undo::References>::is_placement(reg))
                }),
            }
        })
        .collect();
    (kept, dropped)
}

/// The put that brings a deleted object back with the author's dropped ops
/// applied, or `None` when neither the deleted value nor a whole replacement
/// among the dropped ops is known.
fn restore_ops(
    doc: &CoreDocument,
    key: &SchematicKey,
    grave: Option<&SchematicValue>,
    dropped: &[(u32, SchematicOp)],
) -> Option<Vec<SchematicOp>> {
    let mut value = grave.cloned();
    for (_, op) in dropped {
        match op {
            SchematicOp::Put { value: next, .. } => value = Some(next.clone()),
            SchematicOp::Set { reg, .. } => {
                if let Some(current) = value.take() {
                    value = Some(with_register(doc, key, current, reg.clone()));
                }
            }
            SchematicOp::Delete { .. } => {}
        }
    }
    value.map(|value| {
        vec![SchematicOp::Put {
            key: key.clone(),
            value,
            base_rev: None,
        }]
    })
}

/// `value` with one register written, by putting it into a scratch document
/// that holds only that object and the sheets (empty) the document has, then
/// taking it out again. A register the object refuses leaves it unchanged.
fn with_register(
    doc: &CoreDocument,
    key: &SchematicKey,
    value: SchematicValue,
    reg: SchematicReg,
) -> SchematicValue {
    let mut scratch = CoreDocument::empty();
    for id in doc.sheets.keys() {
        scratch
            .sheets
            .insert(id.clone(), Sheet::empty(id.clone(), "", ""));
        scratch.sheet_order.push(id.clone());
    }
    if let Some(sheet) = value_sheet(&value) {
        if !scratch.sheets.contains_key(sheet) {
            scratch
                .sheets
                .insert(sheet.clone(), Sheet::empty(sheet.clone(), "", ""));
            scratch.sheet_order.push(sheet.clone());
        }
    }
    let original = value.clone();
    if scratch.put(key, value).is_err() {
        return original;
    }
    // The register may name a sheet the document no longer has: the object
    // then stays where it was.
    let _ = scratch.set(key, reg);
    scratch.delete(key).unwrap_or(original)
}

/// After applying a tx: every wire endpoint whose anchor names a missing
/// symbol pin, node, port, sheet pin or bus entry becomes a free end at its
/// own position. Scans the wire paths the tx wrote and, when the tx deleted
/// an anchor target, every wire path on `deleted_from` (the sheets the
/// deleted targets were on). A no-connect mark whose anchor is missing is
/// deleted (a delete wins over a mark on the deleted pin). Applies the repair
/// ops to `doc` and returns them (append them to the stored batch); the apply
/// can only fail on a document the plan was not made for, and then reports it.
pub fn free_dangling_anchors(
    doc: &mut CoreDocument,
    touched: &[(SchematicKey, bool)],
    deleted_from: &BTreeSet<SheetId>,
) -> Result<Vec<SchematicOp>, ApplyError<SchematicKey>> {
    let repairs = plan_anchor_repairs(doc, touched, deleted_from);
    if repairs.is_empty() {
        return Ok(repairs);
    }
    apply(doc, repairs.clone(), VersionCheck::Skip, 0)?;
    Ok(repairs)
}

/// The ops [`free_dangling_anchors`] would apply, without applying them.
pub fn plan_anchor_repairs(
    doc: &CoreDocument,
    touched: &[(SchematicKey, bool)],
    deleted_from: &BTreeSet<SheetId>,
) -> Vec<SchematicOp> {
    let mut scan: BTreeSet<(SheetId, WirePathId)> = BTreeSet::new();
    let mut marks: BTreeSet<(SheetId, NoConnectId)> = BTreeSet::new();
    for (key, was_deleted) in touched {
        if *was_deleted {
            continue;
        }
        match key {
            SchematicKey::WirePath(id) => {
                if let Some(sheet) = doc
                    .sheets
                    .values()
                    .find(|sheet| sheet.wire_paths.contains_key(id))
                {
                    scan.insert((sheet.id.clone(), *id));
                }
            }
            SchematicKey::NoConnect(id) => {
                if let Some(sheet) = doc
                    .sheets
                    .values()
                    .find(|sheet| sheet.no_connects.contains_key(id))
                {
                    marks.insert((sheet.id.clone(), *id));
                }
            }
            _ => {}
        }
    }
    for sheet_id in deleted_from {
        if let Some(sheet) = doc.sheets.get(sheet_id) {
            scan.extend(sheet.wire_paths.keys().map(|id| (sheet_id.clone(), *id)));
            marks.extend(sheet.no_connects.keys().map(|id| (sheet_id.clone(), *id)));
        }
    }

    let mut repairs = Vec::new();
    for (sheet_id, path_id) in scan {
        let Some(sheet) = doc.sheets.get(&sheet_id) else {
            continue;
        };
        let Some(path) = sheet.wire_paths.get(&path_id) else {
            continue;
        };
        if let Some(fixed) = free_path(doc, sheet, path) {
            repairs.extend(fixed);
        }
    }
    for (sheet_id, mark_id) in marks {
        let dangling = doc
            .sheets
            .get(&sheet_id)
            .and_then(|sheet| {
                let anchor = sheet.no_connects.get(&mark_id)?.anchor.as_ref()?;
                Some(is_dangling(sheet, anchor))
            })
            .unwrap_or(false);
        if dangling {
            repairs.push(SchematicOp::Delete {
                key: SchematicKey::NoConnect(mark_id),
                base_rev: 0,
            });
        }
    }
    repairs
}

/// The sheets the objects an applied batch deleted were on, read from its
/// inverse (the inverse of a delete is a create of the object on its sheet).
/// Feed to [`free_dangling_anchors`] as `deleted_from`.
pub fn deleted_sheets(inverse: &[SchematicOp]) -> BTreeSet<SheetId> {
    inverse
        .iter()
        .filter_map(|op| {
            let SchematicOp::Put {
                value,
                base_rev: None,
                ..
            } = op
            else {
                return None;
            };
            value_sheet(value).cloned()
        })
        .collect()
}

/// The sheet an object value lives on; `None` for a value that is not on one.
fn value_sheet(value: &SchematicValue) -> Option<&SheetId> {
    match value {
        SchematicValue::Symbol(OnSheet { sheet, .. })
        | SchematicValue::Node(OnSheet { sheet, .. })
        | SchematicValue::WirePath(OnSheet { sheet, .. })
        | SchematicValue::Label(OnSheet { sheet, .. })
        | SchematicValue::PowerPort(OnSheet { sheet, .. })
        | SchematicValue::NoConnect(OnSheet { sheet, .. })
        | SchematicValue::Text(OnSheet { sheet, .. })
        | SchematicValue::Bus(OnSheet { sheet, .. })
        | SchematicValue::SheetSymbol(OnSheet { sheet, .. })
        | SchematicValue::HierarchicalPort(OnSheet { sheet, .. })
        | SchematicValue::BusPath(OnSheet { sheet, .. })
        | SchematicValue::BusEntry(OnSheet { sheet, .. })
        | SchematicValue::Artwork(OnSheet { sheet, .. }) => Some(sheet),
        SchematicValue::Sheet(_) | SchematicValue::Net(_) | SchematicValue::EmbeddedSymbol(_) => {
            None
        }
    }
}

/// The ops that free the dangling ends of one path, or `None` when it has
/// none: first the nodes the freed ends anchor to, then the path's geometry.
fn free_path(doc: &CoreDocument, sheet: &Sheet, path: &WirePath) -> Option<Vec<SchematicOp>> {
    let mut fixed = path.clone();
    let mut nodes: Vec<TopologyNode> = Vec::new();
    for (edge_id, edge) in &mut fixed.edges {
        for (end, name) in [
            (&mut edge.start, &b"start"[..]),
            (&mut edge.end, &b"end"[..]),
        ] {
            if !is_dangling(sheet, &end.anchor) {
                continue;
            }
            let node = NodeId::new(Uuid::new_v5(&edge_id.into_uuid(), name));
            end.anchor = Anchor::Free(node);
            let reusable = sheet
                .nodes
                .get(&node)
                .is_some_and(|have| have.kind == NodeKind::Free && have.position == end.position);
            if !reusable && !nodes.iter().any(|made| made.id == node) {
                nodes.push(TopologyNode {
                    id: node,
                    kind: NodeKind::Free,
                    position: end.position,
                });
            }
        }
    }
    if fixed == *path {
        return None;
    }
    let mut ops: Vec<SchematicOp> = nodes
        .into_iter()
        .map(|node| SchematicOp::Put {
            key: SchematicKey::Node(node.id),
            // A node of that id that is not the free end wanted is replaced.
            base_rev: doc.contains(&SchematicKey::Node(node.id)).then_some(0),
            value: SchematicValue::Node(OnSheet {
                sheet: sheet.id.clone(),
                item: node,
            }),
        })
        .collect();
    ops.push(SchematicOp::Set {
        key: SchematicKey::WirePath(path.id),
        reg: SchematicReg::WireGeometry(WireGeometry {
            sheet: sheet.id.clone(),
            edges: fixed.edges,
            edge_order: fixed.edge_order,
        }),
        base_rev: 0,
    });
    Some(ops)
}

/// Whether the anchor names something `sheet` does not have. Positions are
/// not looked at: a wire that merely disagrees with its anchor is a different
/// fault.
fn is_dangling(sheet: &Sheet, anchor: &Anchor) -> bool {
    match anchor {
        Anchor::Pin(pin) => sheet
            .symbols
            .get(&pin.symbol_id)
            .is_none_or(|symbol| symbol.absolute_pin_position(&pin.pin).is_none()),
        Anchor::Junction(node) | Anchor::Free(node) => !sheet.nodes.contains_key(node),
        Anchor::SheetPin(pin) => sheet
            .sheet_symbols
            .get(&pin.sheet_symbol)
            .is_none_or(|instance| instance.absolute_pin_position(pin.pin).is_none()),
        Anchor::Port(port) => !sheet.hierarchical_ports.contains_key(port),
        Anchor::BusEntry(entry) => !sheet.bus_entries.contains_key(entry),
    }
}

/// Creates of a symbol whose reference another symbol already has get the next
/// free number (only creates: a typed rename is refused, see
/// [`reference_taken`]). Rewrites the Put values in `ops` in place, before
/// applying. Power symbols are renumbered like any part (they keep their
/// prefix); references without a number are left alone.
///
/// The references that already exist are those of the document at the end of
/// the tx: without the symbols it deletes, with its reference sets and
/// replacements applied. A create collides when its reference is among them
/// or an earlier create of the tx claimed it, and then takes the next free
/// number, counting every reference the tx's creates ask for.
pub fn renumber_creates(doc: &CoreDocument, ops: &mut [SchematicOp]) -> Vec<Renumbered> {
    let mut requested: BTreeSet<String> = BTreeSet::new();
    for op in ops.iter() {
        if let Some((_, item)) = symbol_create(op) {
            requested.insert(item.reference.clone());
        }
    }
    if requested.is_empty() {
        return Vec::new();
    }
    let existing: BTreeSet<String> = final_references(doc, ops).into_values().collect();
    let mut claimed: BTreeSet<String> = BTreeSet::new();
    let mut taken: BTreeSet<String> = existing.union(&requested).cloned().collect();
    let mut renumbered = Vec::new();
    for op in ops {
        let SchematicOp::Put {
            key: SchematicKey::Symbol(id),
            value: SchematicValue::Symbol(OnSheet { item, .. }),
            base_rev: None,
        } = op
        else {
            continue;
        };
        if doc.contains(&SchematicKey::Symbol(*id)) {
            continue;
        }
        if let Some((prefix, _)) = refdes::split(&item.reference) {
            if existing.contains(&item.reference) || claimed.contains(&item.reference) {
                let to = refdes::next_free(prefix, taken.iter().map(String::as_str));
                taken.insert(to.clone());
                renumbered.push(Renumbered {
                    symbol: *id,
                    from: std::mem::replace(&mut item.reference, to.clone()),
                    to,
                });
            }
        }
        claimed.insert(item.reference.clone());
    }
    renumbered
}

/// A Put that creates a symbol: its id and the symbol.
fn symbol_create(op: &SchematicOp) -> Option<(SymbolId, &SymbolInstance)> {
    match op {
        SchematicOp::Put {
            key: SchematicKey::Symbol(id),
            value: SchematicValue::Symbol(OnSheet { item, .. }),
            base_rev: None,
        } => Some((*id, item)),
        _ => None,
    }
}

/// Every existing symbol's reference once `ops` are applied, leaving out what
/// the creates bring: the document's, minus deletes, with reference sets and
/// replacing puts applied in order.
fn final_references(doc: &CoreDocument, ops: &[SchematicOp]) -> BTreeMap<SymbolId, String> {
    let mut references: BTreeMap<SymbolId, String> = doc
        .sheets
        .values()
        .flat_map(|sheet| sheet.symbols.values())
        .map(|symbol| (symbol.id, symbol.reference.clone()))
        .collect();
    for op in ops {
        match op {
            SchematicOp::Delete {
                key: SchematicKey::Symbol(id),
                ..
            } => {
                references.remove(id);
            }
            SchematicOp::Set {
                key: SchematicKey::Symbol(id),
                reg: SchematicReg::SymbolReference(reference),
                ..
            } => {
                if let Some(current) = references.get_mut(id) {
                    current.clone_from(reference);
                }
            }
            SchematicOp::Put {
                key: SchematicKey::Symbol(id),
                value: SchematicValue::Symbol(OnSheet { item, .. }),
                base_rev: Some(_),
            } => {
                references.insert(*id, item.reference.clone());
            }
            _ => {}
        }
    }
    references
}

/// Why a tx is refused for its names: a net name or a part reference some
/// other object has.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Taken {
    Net { net: NetId, typed: String },
    Reference { symbol: SymbolId, typed: String },
}

/// A symbol renamed (a reference set or a replacing put) to a reference
/// another symbol has once the tx is applied. A rename to the symbol's own
/// current reference is not a rename.
pub fn reference_taken(doc: &CoreDocument, ops: &[SchematicOp]) -> Option<Taken> {
    let renames = |op: &SchematicOp| match op {
        SchematicOp::Set {
            key: SchematicKey::Symbol(id),
            reg: SchematicReg::SymbolReference(reference),
            ..
        } => Some((*id, reference.clone())),
        SchematicOp::Put {
            key: SchematicKey::Symbol(id),
            value: SchematicValue::Symbol(OnSheet { item, .. }),
            base_rev: Some(_),
        } => Some((*id, item.reference.clone())),
        _ => None,
    };
    if !ops.iter().any(|op| renames(op).is_some()) {
        return None;
    }
    // Creates are not counted: `renumber_creates` moves them off a reference
    // a rename takes.
    let finals = final_references(doc, ops);
    let current: BTreeMap<SymbolId, &str> = doc
        .sheets
        .values()
        .flat_map(|sheet| sheet.symbols.values())
        .map(|symbol| (symbol.id, symbol.reference.as_str()))
        .collect();
    ops.iter().find_map(|op| {
        let (id, typed) = renames(op)?;
        if current.get(&id) == Some(&typed.as_str()) {
            return None;
        }
        finals
            .iter()
            .any(|(other, reference)| *other != id && *reference == typed)
            .then_some(Taken::Reference { symbol: id, typed })
    })
}

/// A net Put (a create or a rename) naming a name another net has, after the
/// tx's own changes. Names are compared exactly, case-sensitively; a net
/// without a name never clashes, and a net whose name the tx does not change
/// is not looked at (a duplicate that already exists stays allowed). Returns
/// the net and the taken name.
pub fn name_taken(doc: &CoreDocument, ops: &[SchematicOp]) -> Option<Taken> {
    let net_put = |op: &SchematicOp| {
        matches!(
            op,
            SchematicOp::Put {
                key: SchematicKey::Net(_),
                value: SchematicValue::Net(_),
                ..
            }
        )
    };
    if !ops.iter().any(net_put) {
        return None;
    }
    let mut names: BTreeMap<NetId, Option<String>> = doc
        .logical_nets
        .iter()
        .map(|(id, net)| (*id, net.name.clone()))
        .collect();
    for op in ops {
        match op {
            SchematicOp::Put {
                key: SchematicKey::Net(id),
                value: SchematicValue::Net(net),
                ..
            } => {
                names.insert(*id, net.name.clone());
            }
            SchematicOp::Delete {
                key: SchematicKey::Net(id),
                ..
            } => {
                names.remove(id);
            }
            _ => {}
        }
    }
    ops.iter().find_map(|op| {
        let SchematicOp::Put {
            key: SchematicKey::Net(id),
            value: SchematicValue::Net(net),
            ..
        } = op
        else {
            return None;
        };
        let name = net.name.as_ref()?;
        if doc
            .logical_nets
            .get(id)
            .is_some_and(|have| have.name.as_ref() == Some(name))
        {
            return None;
        }
        names
            .iter()
            .any(|(other, other_name)| other != id && other_name.as_ref() == Some(name))
            .then(|| Taken::Net {
                net: *id,
                typed: name.clone(),
            })
    })
}
