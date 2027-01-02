//! Refuse new cross-sheet joins between Local-only nets (tokito#1534).

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::core::{
    Anchor, CoreDocument, NetId, NetLabelKind as CoreNetLabelKind, PinKey, Point, SheetId,
    SymbolId, WirePathId,
};
use crate::models::NetLabelKind;
use uuid::Uuid;

/// Namespace for a net first named by a Local label on one sheet.
pub const LOCAL_NAMED_NET_NS: Uuid = Uuid::from_u128(0x7c4e_1534_a1b2_c3d4_e5f6_7890_abcd_ef01);

/// Derive a stable net id from sheet and name (Local-first naming).
pub fn local_net_id(sheet_id: &str, name: &str) -> Uuid {
    Uuid::new_v5(
        &LOCAL_NAMED_NET_NS,
        format!("local-net\0{sheet_id}\0{name}").as_bytes(),
    )
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NamingSources {
    pub local_label: bool,
    pub global_label: bool,
    pub power: bool,
}

impl NamingSources {
    pub fn merge(&mut self, other: Self) {
        self.local_label |= other.local_label;
        self.global_label |= other.global_label;
        self.power |= other.power;
    }

    pub fn add_label(&mut self, kind: NetLabelKind) {
        match kind {
            NetLabelKind::Local => self.local_label = true,
            NetLabelKind::Global => self.global_label = true,
            NetLabelKind::Hierarchical | NetLabelKind::NetClassDirective => {}
        }
    }

    pub fn add_power(&mut self) {
        self.power = true;
    }

    pub fn uses_shared_name_derivation(self) -> bool {
        self.global_label || self.power
    }

    pub fn is_local_only_act(self) -> bool {
        self.local_label && !self.global_label && !self.power
    }
}

#[derive(Debug, Default, Clone)]
struct Component {
    paths: BTreeSet<WirePathId>,
    local_names: BTreeSet<String>,
    has_non_local_label: bool,
    has_power: bool,
}

impl Component {
    fn is_local_only(&self) -> bool {
        !self.local_names.is_empty() && !self.has_non_local_label && !self.has_power
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum ConnectionPoint {
    Pin(SymbolId, PinKey),
    Node(crate::core::NodeId),
    SheetPin(crate::core::SheetSymbolId, crate::core::SheetPinId),
    Port(crate::core::HierarchicalPortId),
    BusEntry(crate::core::BusEntryId),
}

impl From<&Anchor> for ConnectionPoint {
    fn from(anchor: &Anchor) -> Self {
        match anchor {
            Anchor::Pin(pin) => Self::Pin(pin.symbol_id, pin.pin.clone()),
            Anchor::Junction(id) | Anchor::Free(id) => Self::Node(*id),
            // Keep the physical edge on this sheet, without following a hierarchy binding.
            Anchor::SheetPin(pin) => Self::SheetPin(pin.sheet_symbol, pin.pin),
            Anchor::Port(port) => Self::Port(*port),
            Anchor::BusEntry(entry) => Self::BusEntry(*entry),
        }
    }
}

fn single_component_at(
    endpoints: &BTreeMap<Point, BTreeSet<usize>>,
    position: Point,
) -> Option<usize> {
    match endpoints.get(&position).map(|set| set.len()) {
        Some(1) => endpoints
            .get(&position)
            .and_then(|set| set.first().copied()),
        _ => None,
    }
}

fn collect_sheet_components(doc: &CoreDocument, sheet_id: &SheetId) -> Vec<Component> {
    let sheet = &doc.sheets[sheet_id];
    let promoted = crate::core::promoted_imported_labels(doc, sheet_id);
    let mut adjacency = BTreeMap::<ConnectionPoint, BTreeSet<ConnectionPoint>>::new();
    let mut point_positions = BTreeMap::<ConnectionPoint, Point>::new();

    for symbol in sheet.symbols.values() {
        for key in &symbol.pin_order {
            let Some(position) = symbol.absolute_pin_position(key) else {
                continue;
            };
            let point = ConnectionPoint::Pin(symbol.id, key.clone());
            adjacency.entry(point.clone()).or_default();
            point_positions.insert(point, position);
        }
    }

    let mut edge_records = Vec::new();
    let mut edges_by_point = BTreeMap::<ConnectionPoint, Vec<usize>>::new();
    for (&path_id, path) in &sheet.wire_paths {
        for edge in path.edges.values() {
            let start = ConnectionPoint::from(&edge.start.anchor);
            let end = ConnectionPoint::from(&edge.end.anchor);
            adjacency
                .entry(start.clone())
                .or_default()
                .insert(end.clone());
            adjacency
                .entry(end.clone())
                .or_default()
                .insert(start.clone());
            point_positions.insert(start.clone(), edge.start.position);
            point_positions.insert(end.clone(), edge.end.position);
            let record_index = edge_records.len();
            edges_by_point
                .entry(start.clone())
                .or_default()
                .push(record_index);
            edges_by_point
                .entry(end.clone())
                .or_default()
                .push(record_index);
            edge_records.push(path_id);
        }
    }

    let mut endpoint_components = BTreeMap::<Point, BTreeSet<usize>>::new();
    let mut components = Vec::new();
    let mut visited = BTreeSet::new();
    for start in adjacency.keys() {
        if visited.contains(start) {
            continue;
        }
        let mut queue = VecDeque::from([start.clone()]);
        let mut points = BTreeSet::new();
        while let Some(point) = queue.pop_front() {
            if !visited.insert(point.clone()) {
                continue;
            }
            points.insert(point.clone());
            if let Some(neighbors) = adjacency.get(&point) {
                queue.extend(neighbors.iter().cloned());
            }
        }

        let component_index = components.len();
        let mut component = Component::default();
        let component_edges: BTreeSet<usize> = points
            .iter()
            .filter_map(|point| edges_by_point.get(point))
            .flatten()
            .copied()
            .collect();
        component
            .paths
            .extend(component_edges.into_iter().map(|index| edge_records[index]));
        for point in &points {
            if let Some(position) = point_positions.get(point) {
                endpoint_components
                    .entry(*position)
                    .or_default()
                    .insert(component_index);
            }
        }
        components.push(component);
    }

    for label in sheet.labels.values() {
        let Some(index) = single_component_at(&endpoint_components, label.position) else {
            continue;
        };
        match label.electrical_kind(promoted.contains(&label.id)) {
            CoreNetLabelKind::Local => {
                components[index].local_names.insert(label.name.clone());
            }
            CoreNetLabelKind::Global => components[index].has_non_local_label = true,
            CoreNetLabelKind::Hierarchical | CoreNetLabelKind::NetClassDirective => {}
        }
    }
    for port in sheet.power_ports.values() {
        let Some(index) = single_component_at(&endpoint_components, port.position) else {
            continue;
        };
        components[index].has_power = true;
    }

    components
}

type NetSheets<'a> = BTreeMap<NetId, BTreeMap<&'a SheetId, bool>>;
type JoinPairs = BTreeSet<(NetId, SheetId, SheetId)>;

fn add_component_nets<'a>(
    by_net: &mut NetSheets<'a>,
    sheet: &'a SheetId,
    components: &[Component],
    net_for_path: impl Fn(WirePathId) -> Option<NetId>,
) {
    for component in components {
        for net in component
            .paths
            .iter()
            .filter_map(|&path| net_for_path(path))
        {
            *by_net.entry(net).or_default().entry(sheet).or_default() |= component.is_local_only();
        }
    }
}

pub fn local_cross_sheet_join_pairs(doc: &CoreDocument) -> JoinPairs {
    let mut by_net = NetSheets::new();
    for (id, sheet) in &doc.sheets {
        add_component_nets(
            &mut by_net,
            id,
            &collect_sheet_components(doc, id),
            |path| sheet.wire_paths[&path].logical_net,
        );
    }
    join_pairs(by_net)
}

fn join_pairs(by_net: NetSheets<'_>) -> JoinPairs {
    let mut out = BTreeSet::new();
    for (net, sheets) in by_net {
        for (&local, &has_local) in &sheets {
            if !has_local {
                continue;
            }
            for &other in sheets.keys() {
                if other != local {
                    out.insert((net, local.min(other).clone(), local.max(other).clone()));
                }
            }
        }
    }
    out
}

/// Topology for replaying wire-only naming trials against the same projection.
pub(super) struct NamingJoinTrial<'a> {
    active: &'a SheetId,
    active_components: Vec<Component>,
    foreign_nets: NetSheets<'a>,
    before_pairs: JoinPairs,
    foreign_refused: bool,
}

impl<'a> NamingJoinTrial<'a> {
    pub(super) fn new(
        before: &CoreDocument,
        trial: &'a CoreDocument,
        active: &str,
    ) -> Option<Self> {
        let (active, _) = trial
            .sheets
            .get_key_value(&SheetId::new(active.to_owned()))?;
        let mut foreign_nets = NetSheets::new();
        for (id, sheet) in &trial.sheets {
            if id != active {
                add_component_nets(
                    &mut foreign_nets,
                    id,
                    &collect_sheet_components(trial, id),
                    |path| sheet.wire_paths[&path].logical_net,
                );
            }
        }
        let before_pairs = local_cross_sheet_join_pairs(before);
        let foreign_refused = !join_pairs(foreign_nets.clone()).is_subset(&before_pairs);
        Some(Self {
            active,
            active_components: collect_sheet_components(trial, active),
            foreign_nets,
            before_pairs,
            foreign_refused,
        })
    }

    pub(super) fn refused(&self, net_for_path: impl Fn(WirePathId) -> Option<NetId>) -> bool {
        self.foreign_refused
            || self.active_components.iter().any(|component| {
                component
                    .paths
                    .iter()
                    .filter_map(|&path| net_for_path(path))
                    .any(|net| {
                        self.foreign_nets.get(&net).is_some_and(|sheets| {
                            sheets.iter().any(|(&other, &has_local)| {
                                (has_local || component.is_local_only())
                                    && !self.before_pairs.contains(&(
                                        net,
                                        self.active.min(other).clone(),
                                        self.active.max(other).clone(),
                                    ))
                            })
                        })
                    })
            })
    }
}

fn net_display_name(doc: &CoreDocument, net: NetId) -> String {
    doc.logical_nets
        .get(&net)
        .and_then(|n| n.name.clone())
        .unwrap_or_else(|| "NET".to_string())
}

fn new_local_cross_sheet_joins(
    active: &str,
    before_doc: &CoreDocument,
    after_doc: &CoreDocument,
) -> Option<(SheetId, String)> {
    let after_pairs = local_cross_sheet_join_pairs(after_doc);
    if after_pairs.is_empty() {
        return None;
    }
    let before_pairs = local_cross_sheet_join_pairs(before_doc);
    after_pairs
        .difference(&before_pairs)
        .next()
        .map(|(net, a, b)| {
            let other = if a.as_str() == active { b } else { a };
            (other.clone(), net_display_name(after_doc, *net))
        })
}

fn sheet_exposes_net_name(doc: &CoreDocument, sheet_id: &SheetId, name: &str) -> bool {
    let Some(sheet) = doc.sheets.get(sheet_id) else {
        return false;
    };
    if sheet.labels.values().any(|label| label.name == name) {
        return true;
    }
    if sheet.power_ports.values().any(|port| port.name == name) {
        return true;
    }
    sheet.wire_paths.values().any(|path| {
        path.logical_net
            .and_then(|net| doc.logical_nets.get(&net))
            .is_some_and(|net| net.name.as_deref() == Some(name))
    })
}

fn other_sheet_exposing_name(doc: &CoreDocument, name: &str, except: &str) -> Option<SheetId> {
    doc.sheets
        .iter()
        .filter(|(sheet_id, _)| sheet_id.as_str() != except)
        .find(|(sheet_id, _)| sheet_exposes_net_name(doc, sheet_id, name))
        .map(|(sheet_id, _)| sheet_id.clone())
}

// A matching name on an unrelated sheet is not evidence of a join.
// Intersect the IDs already present here with all foreign Local components
// of this name, independently of sheet ordering.
pub(super) fn shared_local_ids(doc: &CoreDocument, here: &SheetId, name: &str) -> BTreeSet<NetId> {
    let Some(sheet) = doc.sheets.get(here) else {
        return BTreeSet::new();
    };
    let present: BTreeSet<_> = sheet
        .wire_paths
        .values()
        .filter_map(|path| path.logical_net)
        .collect();
    doc.sheets
        .iter()
        .filter(|(id, _)| *id != here && local_labels(doc, id).any(|label| label.name == name))
        .flat_map(|(id, _)| saved_local_ids(doc, id.as_str(), name))
        .filter(|id| present.contains(id))
        .collect()
}

fn local_labels<'a>(
    doc: &'a CoreDocument,
    id: &SheetId,
) -> impl Iterator<Item = &'a crate::core::NetLabel> {
    let promoted = crate::core::promoted_imported_labels(doc, id);
    doc.sheets
        .get(id)
        .into_iter()
        .flat_map(|sheet| sheet.labels.values())
        .filter(move |label| label.kind == CoreNetLabelKind::Local && !promoted.contains(&label.id))
}

fn labels_existing_join(
    before: &CoreDocument,
    after: &CoreDocument,
    here: &SheetId,
    name: &str,
) -> bool {
    let labelled = saved_local_ids(after, here.as_str(), name);
    !labelled.is_empty() && labelled.is_subset(&shared_local_ids(before, here, name))
}

fn new_local_label_on_foreign_named_sheet(
    before: &CoreDocument,
    after: &CoreDocument,
) -> Option<(SheetId, String)> {
    for sheet_id in after.sheets.keys() {
        for label in local_labels(after, sheet_id) {
            // An existing imported label can lose promotion after its counterpart is edited.
            if before
                .sheets
                .get(sheet_id)
                .and_then(|sheet| sheet.labels.get(&label.id))
                .is_some_and(|old| old.kind == CoreNetLabelKind::Local && old.name == label.name)
            {
                continue;
            }
            if document_has_local_label_on_sheet(before, &label.name, sheet_id.as_str()) {
                continue;
            }
            let Some(other_sheet) =
                other_sheet_exposing_name(before, &label.name, sheet_id.as_str())
            else {
                continue;
            };
            if labels_existing_join(before, after, sheet_id, &label.name) {
                continue;
            }
            let name = label.name.clone();
            return Some((other_sheet, name));
        }
    }
    None
}

fn new_duplicate_local_label_across_sheets(
    before: &CoreDocument,
    after: &CoreDocument,
) -> Option<(SheetId, String)> {
    let mut before_locals = BTreeSet::new();
    for sheet_id in before.sheets.keys() {
        for label in local_labels(before, sheet_id) {
            before_locals.insert((sheet_id.clone(), label.name.clone()));
        }
    }
    for sheet_id in after.sheets.keys() {
        for label in local_labels(after, sheet_id) {
            // An existing imported label can lose promotion after its counterpart is edited.
            if before
                .sheets
                .get(sheet_id)
                .and_then(|sheet| sheet.labels.get(&label.id))
                .is_some_and(|old| old.kind == CoreNetLabelKind::Local && old.name == label.name)
            {
                continue;
            }
            let here = (sheet_id.clone(), label.name.clone());
            if before_locals.contains(&here) {
                continue;
            }
            for other_id in after.sheets.keys() {
                if other_id == sheet_id {
                    continue;
                }
                if local_labels(after, other_id).any(|l| l.name == label.name) {
                    if labels_existing_join(before, after, sheet_id, &label.name) {
                        continue;
                    }
                    let name = label.name.clone();
                    return Some((other_id.clone(), name));
                }
            }
        }
    }
    None
}

const LOCAL_JOIN_PREFIX: &str = "Change not added. This would connect to a Local net across sheets";

pub fn refused_local_join(
    before_doc: &CoreDocument,
    after_doc: &CoreDocument,
    active: &str,
) -> Option<String> {
    if after_doc.sheets.len() < 2
        || !after_doc
            .sheets
            .keys()
            .any(|id| local_labels(after_doc, id).next().is_some())
    {
        return None;
    }
    let (sheet, name) = new_local_cross_sheet_joins(active, before_doc, after_doc)
        .or_else(|| new_duplicate_local_label_across_sheets(before_doc, after_doc))
        .or_else(|| new_local_label_on_foreign_named_sheet(before_doc, after_doc))?;
    let title = after_doc
        .sheets
        .get(&sheet)
        .map(|s| s.name.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(sheet.as_str());
    Some(format!(
        "{LOCAL_JOIN_PREFIX}. Sheet “{title}” already uses “{name}”. Choose a different net name."
    ))
}

pub fn document_names_net_globally_or_power(doc: &CoreDocument, name: &str) -> bool {
    for sheet in doc.sheets.values() {
        for label in sheet.labels.values() {
            if label.name == name && label.kind != CoreNetLabelKind::Local {
                return true;
            }
        }
        if sheet.power_ports.values().any(|port| port.name == name) {
            return true;
        }
    }
    false
}

pub(crate) fn document_has_local_label_named(
    doc: &CoreDocument,
    name: &str,
    except_sheet: &str,
) -> bool {
    for sheet_id in doc.sheets.keys() {
        if sheet_id.as_str() == except_sheet {
            continue;
        }
        if local_labels(doc, sheet_id).any(|label| label.name == name) {
            return true;
        }
    }
    false
}

pub(crate) fn document_has_local_label_on_sheet(
    doc: &CoreDocument,
    name: &str,
    sheet: &str,
) -> bool {
    local_labels(doc, &SheetId::new(sheet.to_owned())).any(|label| label.name == name)
}

fn other_sheet_has_name(doc: &CoreDocument, name: &str, active_sheet: &str) -> bool {
    document_names_net_globally_or_power(doc, name)
        || document_has_local_label_named(doc, name, active_sheet)
        || other_sheet_exposes_net_name(doc, name, active_sheet)
}

fn other_sheet_exposes_net_name(doc: &CoreDocument, name: &str, except: &str) -> bool {
    other_sheet_exposing_name(doc, name, except).is_some()
}

fn saved_local_ids(doc: &CoreDocument, sheet_id: &str, name: &str) -> BTreeSet<NetId> {
    let key = SheetId::new(sheet_id.to_owned());
    let Some(sheet) = doc.sheets.get(&key) else {
        return BTreeSet::new();
    };
    collect_sheet_components(doc, &key)
        .into_iter()
        .filter(|c| c.is_local_only() && c.local_names.contains(name))
        .flat_map(|c| c.paths)
        .filter_map(|path| sheet.wire_paths[&path].logical_net)
        .collect()
}

fn unnamed_local_only_net_on_sheet(doc: &CoreDocument, sheet_id: &str, name: &str) -> bool {
    let Some(sheet) = doc.sheets.get(&SheetId::new(sheet_id.to_string())) else {
        return false;
    };
    let has_local =
        local_labels(doc, &SheetId::new(sheet_id.to_owned())).any(|label| label.name == name);
    if !has_local {
        return false;
    }
    !sheet
        .labels
        .values()
        .any(|label| label.name == name && matches!(label.kind, CoreNetLabelKind::Global))
        && !sheet.power_ports.values().any(|port| port.name == name)
}

/// Choose the net id a naming act should move wire segments onto.
pub fn net_id_for_naming_act(
    doc: &CoreDocument,
    active_sheet: &str,
    name: &str,
    current: Uuid,
    sources: NamingSources,
    shared_id: impl FnOnce() -> Uuid,
) -> Uuid {
    if sources.uses_shared_name_derivation() {
        return shared_id();
    }
    if sources.is_local_only_act() {
        if document_has_local_label_on_sheet(doc, name, active_sheet) {
            let saved = saved_local_ids(doc, active_sheet, name);
            if saved.contains(&NetId::new(current)) {
                return current;
            }
            if let Some(id) = saved.first() {
                return id.into_uuid();
            }
        }
        if document_has_local_label_named(doc, name, active_sheet) {
            let shared = shared_local_ids(doc, &SheetId::new(active_sheet.to_owned()), name);
            if shared.contains(&NetId::new(current)) {
                return current;
            }
            if shared.len() == 1 {
                return shared.first().unwrap().into_uuid();
            }
            return local_net_id(active_sheet, name);
        }
        if other_sheet_has_name(doc, name, active_sheet) {
            return shared_id();
        }
        return local_net_id(active_sheet, name);
    }
    if document_names_net_globally_or_power(doc, name) {
        return shared_id();
    }
    if let Some(net) = doc
        .logical_nets
        .values()
        .find(|net| net.name.as_deref() == Some(name))
    {
        if !document_has_local_label_named(doc, name, active_sheet) {
            return net.id.into_uuid();
        }
    }
    if document_has_local_label_named(doc, name, active_sheet) {
        return local_net_id(active_sheet, name);
    }
    shared_id()
}

/// Do not persist a wire's net name when it would make two ids share one stored name.
pub fn suppress_wire_net_name(
    doc: &CoreDocument,
    active_sheet: &str,
    net_id: Uuid,
    name: &str,
) -> bool {
    let id = NetId::new(net_id);
    if doc
        .logical_nets
        .get(&id)
        .is_some_and(|net| net.name.as_deref() == Some(name))
    {
        return false;
    }
    if unnamed_local_only_net_on_sheet(doc, active_sheet, name) {
        return other_sheet_exposes_net_name(doc, name, active_sheet);
    }
    // The first Local label on this sheet is still in the projection. Its
    // saved ID can already belong to a Local component on another sheet.
    document_has_local_label_named(doc, name, active_sheet)
        && shared_local_ids(doc, &SheetId::new(active_sheet.to_owned()), name).contains(&id)
}

pub fn is_local_cross_sheet_refusal(error: &str) -> bool {
    error.starts_with(LOCAL_JOIN_PREFIX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{LabelId, LogicalNet, NetLabel, Orientation, Sheet};

    #[test]
    fn local_ids_differ_by_sheet() {
        assert_ne!(local_net_id("a", "SIG"), local_net_id("b", "SIG"));
        assert_eq!(local_net_id("a", "SIG"), local_net_id("a", "SIG"));
    }

    #[test]
    fn suppresses_duplicate_local_name_across_sheets() {
        let mut doc = CoreDocument::default();
        let root = SheetId::new("root");
        let b_sheet_id = SheetId::new("b");
        let mut root_sheet = Sheet::empty(root.clone(), "Root", "/");
        root_sheet.labels.insert(
            LabelId::new(Uuid::new_v4()),
            NetLabel {
                kicad_global_scope: false,
                text_height_nm: None,
                shape: None,
                id: LabelId::new(Uuid::new_v4()),
                name: "SIG".into(),
                kind: CoreNetLabelKind::Local,
                position: Point::default(),
                orientation: Orientation::Right,
            },
        );
        let mut b_sheet = Sheet::empty(b_sheet_id.clone(), "B", "/b");
        b_sheet.labels.insert(
            LabelId::new(Uuid::new_v4()),
            NetLabel {
                kicad_global_scope: false,
                text_height_nm: None,
                shape: None,
                id: LabelId::new(Uuid::new_v4()),
                name: "SIG".into(),
                kind: CoreNetLabelKind::Local,
                position: Point::default(),
                orientation: Orientation::Right,
            },
        );
        doc.sheets.insert(root.clone(), root_sheet);
        doc.sheets.insert(b_sheet_id, b_sheet);
        let a = NetId::new(local_net_id("root", "SIG"));
        let b = NetId::new(local_net_id("b", "SIG"));
        doc.logical_nets.insert(
            a,
            LogicalNet {
                id: a,
                name: Some("SIG".into()),
            },
        );
        assert!(suppress_wire_net_name(&doc, "b", b.into_uuid(), "SIG"));
        assert!(!suppress_wire_net_name(&doc, "root", a.into_uuid(), "SIG"));
    }

    #[test]
    fn unreferenced_logical_name_does_not_count_as_another_sheet() {
        let mut doc = CoreDocument::default();
        let root = SheetId::new("root");
        let b = SheetId::new("b");
        doc.sheets
            .insert(root.clone(), Sheet::empty(root.clone(), "Root", "/"));
        doc.sheets
            .insert(b.clone(), Sheet::empty(b.clone(), "B", "/b"));
        let a_net = NetId::new(local_net_id("root", "SIG"));
        let b_net = NetId::new(local_net_id("b", "SIG"));
        doc.logical_nets.insert(
            a_net,
            LogicalNet {
                id: a_net,
                name: Some("SIG".into()),
            },
        );
        doc.sheets.get_mut(&b).unwrap().labels.insert(
            LabelId::new(Uuid::new_v4()),
            NetLabel {
                kicad_global_scope: false,
                text_height_nm: None,
                shape: None,
                id: LabelId::new(Uuid::new_v4()),
                name: "SIG".into(),
                kind: CoreNetLabelKind::Local,
                position: Point::default(),
                orientation: Orientation::Right,
            },
        );
        assert!(!suppress_wire_net_name(&doc, "b", b_net.into_uuid(), "SIG"));
    }

    #[test]
    fn suppress_global_name_on_another_sheet() {
        let mut doc = CoreDocument::default();
        let root = SheetId::new("root");
        let b = SheetId::new("b");
        let mut root_sheet = Sheet::empty(root.clone(), "Root", "/");
        root_sheet.labels.insert(
            LabelId::new(Uuid::new_v4()),
            NetLabel {
                kicad_global_scope: false,
                text_height_nm: None,
                shape: None,
                id: LabelId::new(Uuid::new_v4()),
                name: "SIG".into(),
                kind: CoreNetLabelKind::Global,
                position: Point::default(),
                orientation: Orientation::Right,
            },
        );
        doc.sheets.insert(root, root_sheet);
        let mut b_sheet = Sheet::empty(b.clone(), "B", "/b");
        b_sheet.labels.insert(
            LabelId::new(Uuid::new_v4()),
            NetLabel {
                kicad_global_scope: false,
                text_height_nm: None,
                shape: None,
                id: LabelId::new(Uuid::new_v4()),
                name: "SIG".into(),
                kind: CoreNetLabelKind::Local,
                position: Point::default(),
                orientation: Orientation::Right,
            },
        );
        doc.sheets.insert(b.clone(), b_sheet);
        let b_net = NetId::new(local_net_id("b", "SIG"));
        assert!(suppress_wire_net_name(&doc, "b", b_net.into_uuid(), "SIG"));
    }
}
