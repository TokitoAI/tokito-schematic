//! What one undo or redo press did, in terms the canvas can show: which
//! items it took back, and which it kept because a teammate wrote them
//! since (cloud sync T3.4).

use crate::core::{CoreDocument, Point};
use crate::models::undo_outcome as shared;
pub use crate::models::undo_outcome::{ItemKind, ItemRef, Skip, UndoOutcome};
use crate::ops::schematic::{SchematicKey, SchematicOp, SchematicValue};
pub use crate::ops::undo::{SkipWhy, UndoLabel, UndoVerb};
use uuid::Uuid;

use super::core_runtime::CoreStep;
use super::geometry::symbol_bounds_world;
use super::live_replica::sheet_of;
use super::SchematicEditor;

/// A zero-size rect at a core point.
fn point_rect(at: Point) -> [f32; 4] {
    let (x, y) = (at.x as f32, at.y as f32);
    [x, y, x, y]
}

/// The item `key` names in `doc`, as the canvas shows it; `None` for what
/// the canvas does not show (nodes, no-connects, sheet objects, nets, the
/// document) and for a key `doc` does not hold.
pub(crate) fn item_ref(
    doc: &CoreDocument,
    key: &SchematicKey,
    projection: Option<&SchematicEditor>,
) -> Option<ItemRef> {
    let sheet = sheet_of(doc, key)?;
    let on = &doc.sheets[&sheet];
    let (canvas_id, kind, label, last_world) = match key {
        SchematicKey::Symbol(id) => {
            let symbol = on.symbols.get(id)?;
            let uid = id.into_uuid();
            let world = projection
                .and_then(|projection| projection.symbols.iter().find(|sym| sym.uid == uid))
                .map(|sym| {
                    let rect = symbol_bounds_world(sym);
                    [rect.min.x, rect.min.y, rect.max.x, rect.max.y]
                })
                .unwrap_or_else(|| point_rect(symbol.position));
            (uid, ItemKind::Part, Some(symbol.reference.clone()), world)
        }
        SchematicKey::PowerPort(id) => {
            let port = on.power_ports.get(id)?;
            (
                id.into_uuid(),
                ItemKind::Part,
                Some(port.name.clone()),
                point_rect(port.position),
            )
        }
        SchematicKey::WirePath(id) => {
            let path = on.wire_paths.get(id)?;
            let first = path.edge_order.first()?;
            let edge = path.edges.get(first)?;
            let name = path
                .logical_net
                .and_then(|net| doc.logical_nets.get(&net))
                .and_then(|net| net.name.clone());
            (
                first.into_uuid(),
                ItemKind::Wire,
                name,
                point_rect(edge.start.position),
            )
        }
        SchematicKey::Label(id) => {
            let label = on.labels.get(id)?;
            (
                id.into_uuid(),
                ItemKind::Label,
                Some(label.name.clone()),
                point_rect(label.position),
            )
        }
        SchematicKey::Text(id) => {
            let text = on.text_items.get(id)?;
            (
                id.into_uuid(),
                ItemKind::Text,
                Some(text.text.clone()),
                point_rect(text.position),
            )
        }
        _ => return None,
    };
    Some(ItemRef {
        canvas_id: Some(canvas_id),
        kind,
        label,
        sheet: Some(sheet.as_str().to_string()),
        last_world: Some(last_world),
    })
}

/// The item `value` would put back for `key`, as the canvas would show it:
/// for an object no document holds any more.
pub(crate) fn item_ref_of_value(
    doc: &CoreDocument,
    key: &SchematicKey,
    value: &SchematicValue,
) -> Option<ItemRef> {
    let (sheet, canvas_id, kind, label, last_world) = match (key, value) {
        (SchematicKey::Symbol(id), SchematicValue::Symbol(on)) => (
            &on.sheet,
            id.into_uuid(),
            ItemKind::Part,
            Some(on.item.reference.clone()),
            point_rect(on.item.position),
        ),
        (SchematicKey::PowerPort(id), SchematicValue::PowerPort(on)) => (
            &on.sheet,
            id.into_uuid(),
            ItemKind::Part,
            Some(on.item.name.clone()),
            point_rect(on.item.position),
        ),
        (SchematicKey::WirePath(_), SchematicValue::WirePath(on)) => {
            let first = on.item.edge_order.first()?;
            let edge = on.item.edges.get(first)?;
            let name = on
                .item
                .logical_net
                .and_then(|net| doc.logical_nets.get(&net))
                .and_then(|net| net.name.clone());
            (
                &on.sheet,
                first.into_uuid(),
                ItemKind::Wire,
                name,
                point_rect(edge.start.position),
            )
        }
        (SchematicKey::Label(id), SchematicValue::Label(on)) => (
            &on.sheet,
            id.into_uuid(),
            ItemKind::Label,
            Some(on.item.name.clone()),
            point_rect(on.item.position),
        ),
        (SchematicKey::Text(id), SchematicValue::Text(on)) => (
            &on.sheet,
            id.into_uuid(),
            ItemKind::Text,
            Some(on.item.text.clone()),
            point_rect(on.item.position),
        ),
        _ => return None,
    };
    Some(ItemRef {
        canvas_id: Some(canvas_id),
        kind,
        label,
        sheet: Some(sheet.as_str().to_string()),
        last_world: Some(last_world),
    })
}

/// The projection's world bounds of each symbol in `keys` it still shows,
/// read before a press restores the projection.
pub(crate) fn projected_bounds(
    projection: &SchematicEditor,
    keys: &[SchematicKey],
) -> Vec<(Uuid, [f32; 4])> {
    keys.iter()
        .filter_map(|key| {
            let SchematicKey::Symbol(id) = key else {
                return None;
            };
            let uid = id.into_uuid();
            let sym = projection.symbols.iter().find(|sym| sym.uid == uid)?;
            let rect = symbol_bounds_world(sym);
            Some((uid, [rect.min.x, rect.min.y, rect.max.x, rect.max.y]))
        })
        .collect()
}

/// Gives each applied item that only has a point for a place the bounds
/// the projection showed before the press.
pub(crate) fn pad_points(outcome: &mut UndoOutcome, bounds: &[(Uuid, [f32; 4])]) {
    for item in &mut outcome.applied {
        let (Some(id), Some(world)) = (item.canvas_id, item.last_world) else {
            continue;
        };
        if world[0] == world[2] && world[1] == world[3] {
            if let Some((_, rect)) = bounds.iter().find(|(uid, _)| *uid == id) {
                item.last_world = Some(*rect);
            }
        }
    }
}

/// The last place of items a teammate's landing removed, by key.
pub(crate) type RemovedPlaces = shared::RemovedPlaces<SchematicKey>;

/// A landing of `ops` on `before`: each deleted key gets its place from
/// `before`, and a key a Put writes again leaves the map.
pub(crate) fn note_landing(
    removed: &mut RemovedPlaces,
    before: &CoreDocument,
    ops: &[SchematicOp],
) {
    removed.note_landing(ops, |key| item_ref(before, key, None));
}

/// The outcome of `step`, with the projection already restored from `after`.
pub(crate) fn outcome_of(
    step: &CoreStep,
    after: &CoreDocument,
    projection: &SchematicEditor,
    removed: &RemovedPlaces,
) -> UndoOutcome {
    let projection = Some(projection);
    shared::outcome_of(
        &step.applied,
        &step.skipped,
        |key| item_ref(after, key, projection),
        |key| item_ref(&step.before, key, projection),
        removed,
    )
}
