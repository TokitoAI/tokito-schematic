use crate::core;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use uuid::Uuid;

use super::{
    Position, ReplaceSchematic, SchematicInstanceInput, SchematicNetInput, SchematicPinInput,
};

pub const SCHEMATIC_DOCUMENT_SCHEMA_VERSION: u32 = 2;

/// `DocumentSymbol.fields` key marking a placement whose requested
/// `symbol_id` the catalog couldn't resolve — a generic placeholder was
/// drawn instead, using whatever pins the plan's `NETS:` block actually
/// referenced. Shared with `native`'s app layer (which sets/clears it) so
/// ERC (this crate) and the editor (native) agree on what counts as
/// "we don't actually know this symbol" without duplicating the string.
pub const MISSING_SYMBOL_FIELD: &str = "MissingSymbol";

const NET_LABEL_LINK_FIELD: &str = "tokito_net_label_id";
const POWER_SYMBOL_LINK_FIELD: &str = "tokito_power_id";
pub const DEFAULT_SHEET_ID: &str = "root";
const GRID: f64 = 40.0;
const SCH_MM_PER_GRID: f64 = 1.27;
const PIN_SPACING: f64 = 20.0;
const SYMBOL_HALF_WIDTH: f64 = 70.0;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchematicDocument {
    pub schema_version: u32,
    pub sheets: Vec<SchematicSheet>,
    pub symbols: Vec<DocumentSymbol>,
    #[serde(default)]
    pub wire_segments: Vec<DocumentWireSegment>,
    #[serde(default)]
    pub junctions: Vec<DocumentJunction>,
    #[serde(default)]
    pub net_labels: Vec<DocumentNetLabel>,
    #[serde(default)]
    pub power_symbols: Vec<DocumentPowerSymbol>,
    #[serde(default)]
    pub no_connects: Vec<DocumentNoConnect>,
    #[serde(default)]
    pub text_items: Vec<DocumentTextItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artwork: Vec<DocumentArtwork>,
    #[serde(default)]
    pub buses: Vec<DocumentBusSegment>,
    /// P5 buses: real routed buses carrying member semantics (`BusName`).
    /// `#[serde(default)]` so pre-P5 documents load. The legacy fixed-length
    /// `buses` above stay only as migration input.
    #[serde(default)]
    pub bus_paths: Vec<DocumentBusPath>,
    /// P5 buses: rippers, each tapping one member of a [`DocumentBusPath`].
    #[serde(default)]
    pub bus_entries: Vec<DocumentBusEntry>,
    #[serde(default)]
    pub erc_markers: Vec<DocumentErcMarker>,
    /// P4 hierarchy: parent-side sheet-symbol instances (a placed rectangle that
    /// stands in for a child sheet and exposes [`DocumentSheetPin`]s).
    #[serde(default)]
    pub sheet_symbols: Vec<DocumentSheetSymbol>,
    /// P4 hierarchy: child-side hierarchical ports (the boundary crossings a
    /// parent sheet pin binds to by name).
    #[serde(default)]
    pub hierarchical_ports: Vec<DocumentHierarchicalPort>,
    /// Embedded symbol cache: library id (`Device:R`) → single-symbol
    /// `.tokito_sym` library text. Like KiCad's `lib_symbols` section, this
    /// keeps the document renderable and the netlist stable when the
    /// installed library changes or is missing.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub lib_symbols: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchematicSheet {
    pub id: String,
    pub name: String,
    pub path: String,
    pub page_size: PageSize,
    pub grid: f64,
    #[serde(default)]
    pub title_block: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PageSize {
    pub width: f64,
    pub height: f64,
}

impl PageSize {
    pub fn from_mm(width_mm: f64, height_mm: f64) -> Self {
        Self {
            width: width_mm * GRID / SCH_MM_PER_GRID,
            height: height_mm * GRID / SCH_MM_PER_GRID,
        }
    }

    pub fn a4_landscape() -> Self {
        Self::from_mm(297.0, 210.0)
    }

    pub fn a5_landscape() -> Self {
        Self::from_mm(210.0, 148.0)
    }

    pub fn a3_landscape() -> Self {
        Self::from_mm(420.0, 297.0)
    }

    pub fn a2_landscape() -> Self {
        Self::from_mm(594.0, 420.0)
    }

    pub fn letter_landscape() -> Self {
        Self::from_mm(279.4, 215.9)
    }

    pub fn legal_landscape() -> Self {
        Self::from_mm(355.6, 215.9)
    }

    pub fn ledger_landscape() -> Self {
        Self::from_mm(431.8, 279.4)
    }

    pub fn to_mm(&self) -> (f64, f64) {
        (
            self.width * SCH_MM_PER_GRID / GRID,
            self.height * SCH_MM_PER_GRID / GRID,
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocumentSymbol {
    pub id: Uuid,
    pub sheet_id: String,
    pub part_id: Option<Uuid>,
    pub symbol_id: Option<String>,
    pub ref_des: String,
    pub value: Option<String>,
    pub position: DocumentPoint,
    pub rotation: f64,
    pub mirror: MirrorMode,
    #[serde(default)]
    pub fields: BTreeMap<String, String>,
    pub footprint_ref: Option<String>,
    #[serde(default)]
    pub pins: Vec<DocumentPin>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocumentPin {
    /// Stable instance-local identity used by anchors. Older documents derive
    /// this from number/name during import.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub number: Option<String>,
    pub name: String,
    pub electrical_type: ElectricalPinType,
    /// Pin location relative to the symbol origin before rotation/mirror.
    pub offset: DocumentPoint,
    pub orientation: PinOrientation,
    pub visible: bool,
}

/// Pin anchor for a wire endpoint (schematic instance refdes + pin name).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DocumentPinAnchor {
    pub ref_des: String,
    pub pin_name: String,
    /// Stable symbol instance id (`DocumentSymbol::id`) — survives refdes
    /// renames. Absent on documents written before uid tracking.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol_id: Option<Uuid>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocumentWireSegment {
    pub id: Uuid,
    pub sheet_id: String,
    pub start: DocumentPoint,
    pub end: DocumentPoint,
    /// Optional explicit net seed, useful when importing older graph data.
    pub net_name: Option<String>,
    /// Stable topological net id (assigned by connectivity rebuild).
    #[serde(default)]
    pub net_id: Option<Uuid>,
    /// When set, `start` is derived from this pin when the symbol moves.
    #[serde(default)]
    pub start_pin: Option<DocumentPinAnchor>,
    #[serde(default)]
    pub end_pin: Option<DocumentPinAnchor>,
    /// P4 hierarchy: when set, the endpoint anchors to a sheet-symbol pin or a
    /// hierarchical port rather than a symbol pin. Takes precedence over
    /// `start_pin`/`end_pin` on import (they are mutually exclusive per endpoint).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_hier: Option<DocumentHierAnchor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_hier: Option<DocumentHierAnchor>,
}

/// P4 hierarchy wire-endpoint anchor: either a parent-side sheet-symbol pin or a
/// child-side hierarchical port.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DocumentHierAnchor {
    SheetPin {
        sheet_symbol: Uuid,
        pin: Uuid,
    },
    Port {
        port: Uuid,
    },
    /// P5 buses: a wire endpoint tapping a bus member via its ripper.
    BusEntry {
        entry: Uuid,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocumentJunction {
    pub id: Uuid,
    pub sheet_id: String,
    pub position: DocumentPoint,
}

pub use crate::core::GlobalLabelShape;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocumentNetLabel {
    /// A KiCad local label that shares the electrical scope of a global label.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub kicad_global_scope: bool,
    /// Authored glyph height in nanometres. Absent labels keep the default size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_height_nm: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shape: Option<GlobalLabelShape>,
    pub id: Uuid,
    pub sheet_id: String,
    pub name: String,
    pub kind: NetLabelKind,
    pub position: DocumentPoint,
    pub orientation: PinOrientation,
    /// The pin this label was placed for, when it was placed for one
    /// (tokito#669). Absent on hand-placed labels and on every document
    /// written before this field existed — like [`DocumentPin::key`], absence
    /// is a first-class state, not a missing value to be repaired.
    ///
    /// Only the pin identity is persisted. The label's offset from that pin is
    /// derived on load from the label's own `position` and the pin's live
    /// geometry, so the saved document never carries two facts that can
    /// disagree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<DocumentPinAnchor>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocumentPowerSymbol {
    pub id: Uuid,
    pub sheet_id: String,
    pub name: String,
    pub position: DocumentPoint,
    /// See [`DocumentNetLabel::anchor`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<DocumentPinAnchor>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocumentNoConnect {
    pub id: Uuid,
    pub sheet_id: String,
    pub position: DocumentPoint,
}

pub use crate::core::{
    ArtColor, ArtFill, ArtImage, ArtLineStyle, ArtPoint, ArtPolyline, ArtStroke, ArtworkShape,
};
pub use crate::core::{TextHAlign, TextLayout, TextVAlign};

/// A drawing or picture on a sheet, with no electrical meaning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentArtwork {
    pub id: Uuid,
    pub sheet_id: String,
    pub shape: ArtworkShape,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocumentTextItem {
    pub id: Uuid,
    pub sheet_id: String,
    pub text: String,
    pub position: DocumentPoint,
    /// Clockwise degrees.
    pub rotation: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<TextLayout>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocumentBusSegment {
    pub id: Uuid,
    pub sheet_id: String,
    pub start: DocumentPoint,
    pub end: DocumentPoint,
    pub name: Option<String>,
}

/// P5 buses: a routed bus with member semantics. `name` is the canonical
/// `BusName`(crate::core::BusName) string (`DATA[0..3]`,
/// `USB{DP DM}`), parsed on import. `edges` are pure orthogonal geometry in
/// document order — buses never participate in the wire node lifecycle.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocumentBusPath {
    pub id: Uuid,
    pub sheet_id: String,
    pub name: String,
    #[serde(default)]
    pub edges: Vec<DocumentBusEdge>,
}

/// P5 buses: one orthogonal segment of a [`DocumentBusPath`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocumentBusEdge {
    pub id: Uuid,
    pub start: DocumentPoint,
    pub end: DocumentPoint,
}

/// P5 buses: a ripper tapping one member of a [`DocumentBusPath`]. `bus_point`
/// sits on a bus edge; `wire_point` is the wire-attachable free end a wire binds
/// to via [`DocumentHierAnchor::BusEntry`]. `member` is the tapped member's
/// canonical net name.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocumentBusEntry {
    pub id: Uuid,
    pub sheet_id: String,
    pub bus: Uuid,
    pub member: String,
    pub bus_point: DocumentPoint,
    pub wire_point: DocumentPoint,
}

/// P4 hierarchy: the typed direction of a hierarchy connection point.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum PortDirection {
    Input,
    Output,
    Bidirectional,
    #[default]
    Passive,
}

/// P4 hierarchy: which body edge a sheet pin sits on (presentational only).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum SheetPinSide {
    #[default]
    Left,
    Right,
    Top,
    Bottom,
}

/// Axis-aligned rectangle in a hierarchy object's own coordinates.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct DocumentRect {
    pub min: DocumentPoint,
    pub max: DocumentPoint,
}

/// P4 hierarchy: a parent-side sheet-symbol instance placed on a sheet.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocumentSheetSymbol {
    pub id: Uuid,
    /// The parent sheet this instance is placed on.
    pub sheet_id: String,
    /// The child sheet this instance represents.
    pub child_sheet_id: String,
    pub position: DocumentPoint,
    /// Body outline in the instance's own coordinates, relative to `position`.
    pub body: DocumentRect,
    /// Sheet pins in display order.
    #[serde(default)]
    pub pins: Vec<DocumentSheetPin>,
}

/// P4 hierarchy: a parent-side connection point on a [`DocumentSheetSymbol`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocumentSheetPin {
    pub id: Uuid,
    /// The binding key: matched against child hierarchical-port names.
    pub name: String,
    pub direction: PortDirection,
    pub side: SheetPinSide,
    /// Connection-point offset from the owning instance's `position`.
    pub offset: DocumentPoint,
}

/// P4 hierarchy: a child-side hierarchical port defined in a sheet.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocumentHierarchicalPort {
    pub id: Uuid,
    pub sheet_id: String,
    pub name: String,
    pub direction: PortDirection,
    pub position: DocumentPoint,
    pub orientation: PinOrientation,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocumentErcMarker {
    pub id: Uuid,
    pub sheet_id: String,
    pub severity: String,
    pub code: String,
    pub message: String,
    pub position: DocumentPoint,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_name: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct DocumentPoint {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum MirrorMode {
    #[default]
    None,
    X,
    Y,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ElectricalPinType {
    Input,
    Output,
    Bidirectional,
    TriState,
    Passive,
    PowerIn,
    PowerOut,
    OpenCollector,
    OpenEmitter,
    NoConnect,
    #[default]
    Unspecified,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum PinOrientation {
    Up,
    Down,
    #[default]
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum NetLabelKind {
    #[default]
    Local,
    Global,
    Hierarchical,
    NetClassDirective,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DocumentDiagnostic {
    pub code: &'static str,
    pub message: String,
}

/// One resolved stack. The original members let a sheet projection
/// locate the target even when its derived net IDs differ from the document.
pub struct StackedPinAssignment {
    pub target: core::NetId,
    pub name: String,
    pub members: Vec<core::PinIdentity>,
    pub changes: Vec<(core::PinIdentity, Option<core::NetId>)>,
}

fn excluded_pins(document: &core::CoreDocument) -> BTreeSet<core::PinIdentity> {
    document
        .sheets
        .values()
        .flat_map(|sheet| sheet.no_connects.values())
        .filter_map(|marker| match &marker.anchor {
            Some(core::Anchor::Pin(pin)) => Some(core::PinIdentity {
                symbol: pin.symbol_id,
                key: pin.pin.clone(),
            }),
            _ => None,
        })
        .collect()
}

impl SchematicDocument {
    /// Apply schema migrations (K.5: v1 labels/power → aux symbol instances).
    pub fn upgrade_to_current(mut doc: Self) -> Self {
        if doc.schema_version >= SCHEMATIC_DOCUMENT_SCHEMA_VERSION {
            return doc;
        }
        if doc.schema_version < 2 {
            upgrade_v1_to_v2(&mut doc);
        }
        doc.schema_version = SCHEMATIC_DOCUMENT_SCHEMA_VERSION;
        doc
    }

    pub fn empty() -> Self {
        Self {
            schema_version: SCHEMATIC_DOCUMENT_SCHEMA_VERSION,
            sheets: vec![SchematicSheet::default_root()],
            symbols: vec![],
            wire_segments: vec![],
            junctions: vec![],
            net_labels: vec![],
            power_symbols: vec![],
            no_connects: vec![],
            text_items: vec![],
            artwork: vec![],
            buses: vec![],
            bus_paths: vec![],
            bus_entries: vec![],
            erc_markers: vec![],
            sheet_symbols: vec![],
            hierarchical_ports: vec![],
            lib_symbols: BTreeMap::new(),
        }
    }

    pub fn from_replace_schematic(s: &ReplaceSchematic) -> Self {
        let mut doc = Self::empty();
        let mut pins_by_ref: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut nets: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();

        for pin in &s.pins {
            pins_by_ref
                .entry(pin.instance_ref.clone())
                .or_default()
                .insert(pin.pin_name.clone());
            nets.entry(pin.net_name.clone())
                .or_default()
                .push((pin.instance_ref.clone(), pin.pin_name.clone()));
        }

        doc.symbols = s
            .instances
            .iter()
            .enumerate()
            .map(|(idx, inst)| {
                let position = inst
                    .position
                    .as_ref()
                    .map(DocumentPoint::from)
                    .unwrap_or_else(|| DocumentPoint {
                        x: GRID * (idx as f64 + 2.0),
                        y: GRID * 3.0,
                    });
                let pin_names = pins_by_ref.remove(&inst.ref_des).unwrap_or_default();
                let symbol_id = metadata_string(inst, "symbol_id");
                let value = metadata_string(inst, "value");
                let footprint_ref = metadata_string(inst, "footprint_ref");
                let fields = metadata_fields(inst);
                let mirror = metadata_mirror(inst).unwrap_or_default();
                DocumentSymbol {
                    id: inst.id.unwrap_or_else(Uuid::new_v4),
                    sheet_id: DEFAULT_SHEET_ID.to_string(),
                    part_id: inst.part_id,
                    symbol_id,
                    ref_des: inst.ref_des.clone(),
                    value,
                    position,
                    rotation: inst.rotation,
                    mirror,
                    fields,
                    footprint_ref,
                    pins: generic_pins(pin_names.into_iter().collect()),
                }
            })
            .collect();

        let mut pin_positions = HashMap::new();
        for symbol in &doc.symbols {
            for pin in &symbol.pins {
                pin_positions.insert(
                    (symbol.ref_des.clone(), pin.name.clone()),
                    symbol.absolute_pin_position(pin),
                );
            }
        }

        for (net_name, pins) in nets {
            let mut points: Vec<DocumentPoint> = pins
                .iter()
                .filter_map(|key| pin_positions.get(key).copied())
                .collect();
            points.dedup_by(|a, b| point_key(*a) == point_key(*b));
            for pair in points.windows(2) {
                let a = pair[0];
                let b = pair[1];
                let mid = DocumentPoint { x: b.x, y: a.y };
                for (start, end) in [(a, mid), (mid, b)] {
                    if point_key(start) == point_key(end) {
                        continue;
                    }
                    doc.wire_segments.push(DocumentWireSegment {
                        start_hier: None,
                        end_hier: None,
                        id: Uuid::new_v4(),
                        sheet_id: DEFAULT_SHEET_ID.to_string(),
                        start,
                        end,
                        net_name: Some(net_name.clone()),
                        net_id: None,
                        start_pin: None,
                        end_pin: None,
                    });
                }
            }
            if points.len() == 1 {
                doc.net_labels.push(DocumentNetLabel {
                    kicad_global_scope: false,
                    text_height_nm: None,
                    shape: None,
                    id: Uuid::new_v4(),
                    sheet_id: DEFAULT_SHEET_ID.to_string(),
                    name: net_name,
                    kind: NetLabelKind::Local,
                    position: points[0],
                    orientation: PinOrientation::Right,
                    anchor: None,
                });
            }
        }

        doc
    }

    pub fn normalize_stacked_pin_nets(
        &self,
        snapshot: &mut core::ConnectivitySnapshot,
        excluded: &BTreeSet<core::PinIdentity>,
    ) -> Vec<DocumentDiagnostic> {
        let no_connect_sites = self
            .no_connects
            .iter()
            .map(|marker| (marker.sheet_id.as_str(), point_key(marker.position)))
            .collect();
        let (assignments, diagnostics) = self.stack_assignments(
            snapshot,
            Some(&no_connect_sites),
            false,
            |_, pin, identity| {
                pin.electrical_type == ElectricalPinType::NoConnect || excluded.contains(identity)
            },
        );
        for assignment in assignments {
            for (pin, previous) in assignment.changes {
                if let Some(previous) = previous {
                    // Only isolated pin nets are reassigned.
                    snapshot.nets.remove(&previous);
                }
                snapshot.pin_nets.insert(pin.clone(), assignment.target);
                if let Some(group) = snapshot.nets.get_mut(&assignment.target) {
                    group.pins.insert(pin);
                }
            }
        }
        diagnostics
    }

    /// Use the same first-pin tie break as the canvas for a marker on a
    /// stack. Core intentionally leaves ambiguous markers unanchored.
    pub fn erc_marked_pins(&self) -> HashSet<(String, String)> {
        let mut marked = HashSet::new();
        for marker in &self.no_connects {
            let mut nearest = None;
            for symbol in self
                .symbols
                .iter()
                .filter(|s| s.sheet_id == marker.sheet_id)
            {
                for pin in &symbol.pins {
                    let at = symbol.absolute_pin_position(pin);
                    let distance = (at.x - marker.position.x).hypot(at.y - marker.position.y);
                    // Matches PIN_ATTACH_RADIUS in layout/src/canvas.rs.
                    if distance <= 18.0 && nearest.is_none_or(|(d, _, _)| distance < d) {
                        nearest = Some((distance, symbol.ref_des.as_str(), pin.identity_key()));
                    }
                }
            }
            if let Some((_, reference, pin)) = nearest {
                marked.insert((reference.to_owned(), pin.to_owned()));
            }
        }
        marked
    }

    pub(crate) fn extend_erc_marked_pins(
        &self,
        snapshot: &core::ConnectivitySnapshot,
        marked: &mut HashSet<(String, String)>,
    ) {
        if self.no_connects.is_empty() {
            return;
        }
        let sites = self
            .no_connects
            .iter()
            .map(|marker| (marker.sheet_id.as_str(), point_key(marker.position)))
            .collect();
        let (stacks, _) = self.stack_assignments(snapshot, Some(&sites), true, |_, pin, _| {
            pin.electrical_type == ElectricalPinType::NoConnect
        });
        let references: HashMap<_, _> = self
            .symbols
            .iter()
            .map(|symbol| (core::SymbolId::new(symbol.id), &symbol.ref_des))
            .collect();
        for stack in stacks {
            for pin in stack
                .members
                .into_iter()
                .chain(stack.changes.into_iter().map(|(pin, _)| pin))
            {
                marked.insert((references[&pin.symbol].clone(), pin.key.0));
            }
        }
    }

    pub fn erc_stack_assignments(
        &self,
        snapshot: &core::ConnectivitySnapshot,
        marked: &HashSet<(String, String)>,
    ) -> Vec<StackedPinAssignment> {
        self.stack_assignments(snapshot, None, false, |symbol, pin, identity| {
            pin.electrical_type == ElectricalPinType::NoConnect
                || (!marked.is_empty()
                    && marked.contains(&(symbol.ref_des.clone(), identity.key.0.clone())))
        })
        .0
    }

    fn stack_assignments(
        &self,
        snapshot: &core::ConnectivitySnapshot,
        no_connect_sites: Option<&BTreeSet<(&str, PointKey)>>,
        isolated_only: bool,
        excluded: impl Fn(&DocumentSymbol, &DocumentPin, &core::PinIdentity) -> bool,
    ) -> (Vec<StackedPinAssignment>, Vec<DocumentDiagnostic>) {
        let mut assignments = Vec::new();
        let mut diagnostics = Vec::new();
        for symbol in &self.symbols {
            let mut groups = BTreeMap::<(PointKey, String), Vec<core::PinIdentity>>::new();
            for pin in &symbol.pins {
                let Some(key) = pin.key.as_deref().or(pin.number.as_deref()) else {
                    continue;
                };
                let name = pin.name.trim().to_ascii_uppercase();
                let identity = core::PinIdentity {
                    symbol: core::SymbolId::new(symbol.id),
                    key: core::PinKey(key.into()),
                };
                if excluded(symbol, pin, &identity) {
                    continue;
                }
                let site = point_key(symbol.absolute_pin_position(pin));
                if (isolated_only || name.is_empty())
                    && !no_connect_sites
                        .is_some_and(|sites| sites.contains(&(symbol.sheet_id.as_str(), site)))
                {
                    continue;
                }
                // KiCad import uses "~" to identify an explicit unnamed stack.
                groups.entry((site, name)).or_default().push(identity);
            }
            for ((site, name), pins) in groups {
                if pins.len() < 2 {
                    continue;
                }
                let nets: BTreeSet<_> = pins
                    .iter()
                    .filter_map(|pin| snapshot.pin_nets.get(pin).copied())
                    .collect();
                let mut connected = nets.iter().copied().filter(|id| {
                    let net = &snapshot.nets[id];
                    net.name.is_some()
                        || net.pins.len() != 1
                        || !net.paths.is_empty()
                        || !net.logical_members.is_empty()
                        || !net.sheet_pins.is_empty()
                        || !net.ports.is_empty()
                        || !net.bus_entries.is_empty()
                });
                let connected_target = connected.next();
                // Blank names only identify a stack at an unwired NC site.
                if connected_target.is_some() && (isolated_only || name.is_empty()) {
                    continue;
                }
                if connected.next().is_some() {
                    diagnostics.push(DocumentDiagnostic {
                        code: "DOC_CONFLICTING_STACKED_PIN_NETS",
                        message: format!(
                            "Stacked pins {} ({name}) have conflicting nets",
                            symbol.ref_des
                        ),
                    });
                    continue;
                }
                let marked = no_connect_sites
                    .is_some_and(|sites| sites.contains(&(symbol.sheet_id.as_str(), site)));
                let Some(target) = connected_target.or_else(|| {
                    // Preserve a stack of otherwise isolated pads at one explicit NC point.
                    nets.first().copied().filter(|_| marked)
                }) else {
                    continue;
                };
                let target_name = snapshot.nets[&target].name.as_deref();
                let (members, changed): (Vec<_>, Vec<_>) = pins
                    .into_iter()
                    .partition(|pin| snapshot.pin_nets.get(pin) == Some(&target));
                if !changed.is_empty() {
                    assignments.push(StackedPinAssignment {
                        target,
                        name: target_name.unwrap_or_default().to_owned(),
                        members,
                        changes: changed
                            .into_iter()
                            .map(|pin| {
                                let previous = snapshot.pin_nets.get(&pin).copied();
                                (pin, previous)
                            })
                            .collect(),
                    });
                }
            }
        }
        (assignments, diagnostics)
    }

    pub fn to_replace_schematic(&self) -> (ReplaceSchematic, Vec<DocumentDiagnostic>) {
        self.project_schematic(|_, _, _| {})
    }

    pub fn project_schematic(
        &self,
        visit_raw: impl FnOnce(
            &core::CoreDocument,
            &core::ConnectivitySnapshot,
            &BTreeSet<core::PinIdentity>,
        ),
    ) -> (ReplaceSchematic, Vec<DocumentDiagnostic>) {
        let instances = self
            .symbols
            .iter()
            .map(|s| SchematicInstanceInput {
                id: Some(s.id),
                part_id: s.part_id,
                ref_des: s.ref_des.clone(),
                position: Some(Position {
                    x: s.position.x,
                    y: s.position.y,
                }),
                rotation: s.rotation,
                meta: Some(serde_json::json!({
                    "symbol_id": s.symbol_id,
                    "value": s.value,
                    "fields": s.fields,
                    "footprint_ref": s.footprint_ref,
                    "mirror": s.mirror,
                })),
            })
            .collect::<Vec<_>>();

        let imported = match super::core_from_v2(self) {
            Ok(imported) => imported,
            Err(error) => {
                return (
                    ReplaceSchematic {
                        instances,
                        nets: Vec::new(),
                        pins: Vec::new(),
                    },
                    vec![DocumentDiagnostic {
                        code: "DOC_CORE_CONNECTIVITY_FAILED",
                        message: format!(
                            "Canonical connectivity could not be derived; normalized nets were omitted: {error}"
                        ),
                    }],
                );
            }
        };
        let mut snapshot = core::ConnectivitySnapshot::build(&imported.document);
        let excluded_pins = excluded_pins(&imported.document);
        visit_raw(&imported.document, &snapshot, &excluded_pins);
        let mut diagnostics = self.normalize_stacked_pin_nets(&mut snapshot, &excluded_pins);
        for diagnostic in &snapshot.diagnostics {
            if let core::ConnectivityDiagnostic::ConflictingNames { chosen, names, .. } = diagnostic
            {
                diagnostics.push(DocumentDiagnostic {
                    code: "DOC_CONFLICTING_NET_LABELS",
                    message: format!(
                        "Connected node has multiple net labels ({}); using '{}'",
                        names.iter().cloned().collect::<Vec<_>>().join(", "),
                        chosen
                    ),
                });
            }
        }

        let mut pins = Vec::new();
        let mut net_set: BTreeSet<String> = self
            .wire_segments
            .iter()
            .filter_map(|segment| normalized_net_name(segment.net_name.as_deref()))
            .chain(self.net_labels.iter().filter_map(|label| {
                let name = label.name.trim();
                (!name.is_empty()).then(|| name.to_string())
            }))
            .chain(self.power_symbols.iter().filter_map(|power| {
                let name = power.name.trim();
                (!name.is_empty()).then(|| name.to_string())
            }))
            .collect();
        // Reserve every explicit name first: a later net may already own an N$k.
        let mut reserved: HashSet<String> = net_set
            .iter()
            .map(String::as_str)
            .chain(snapshot.nets.values().filter_map(|net| net.name.as_deref()))
            .map(|name| name.trim().to_ascii_uppercase())
            .collect();
        // Each resolved group needs its own storage name. Give the bare name
        // to a global or power net first, with stable net ID order as the tie-breaker.
        let mut bare_names = BTreeMap::new();
        for net in snapshot.nets.values() {
            if let Some(name) = normalized_net_name(net.name.as_deref()) {
                let is_local = !matches!(
                    net.name_source,
                    Some(core::NameSource::Global | core::NameSource::Power)
                );
                let candidate = (is_local, net.id);
                let owner = bare_names.entry(name).or_insert(candidate);
                *owner = (*owner).min(candidate);
            }
        }

        let mut unnamed_idx = 1usize;
        let mut suffixes = BTreeMap::new();
        for net in snapshot.nets.values() {
            let net_name = match normalized_net_name(net.name.as_deref()) {
                Some(name) if bare_names[&name].1 == net.id => name,
                Some(name) => {
                    let suffix = suffixes.entry(name.clone()).or_insert(2usize);
                    loop {
                        let key = format!("{name}~{suffix}");
                        *suffix += 1;
                        if reserved.insert(key.to_ascii_uppercase()) {
                            break key;
                        }
                    }
                }
                None => loop {
                    let name = format!("N${unnamed_idx}");
                    unnamed_idx += 1;
                    if reserved.insert(name.clone()) {
                        break name;
                    }
                },
            };
            net_set.insert(net_name.clone());
            for identity in &net.pins {
                if excluded_pins.contains(identity) {
                    continue;
                }
                let Some(symbol) = imported.document.symbol(identity.symbol) else {
                    continue;
                };
                let Some(pin) = symbol.pins.get(&identity.key) else {
                    continue;
                };
                pins.push(SchematicPinInput {
                    instance_ref: symbol.reference.clone(),
                    // The pin's IDENTITY key (number-derived, disambiguated by
                    // the adapter), never its display name — "pin numbers are
                    // the wiring keys; names are labels only". A real part can
                    // legitimately stack several pins under one name (a USB-C
                    // receptacle has GND on both A1 and B1); writing the name
                    // here produced two rows with the same
                    // `(instance, pin_name)`, which `validate_topology` and the
                    // table's own `UNIQUE (instance_id, pin_name)` both reject
                    // — so the whole save was refused before the transaction
                    // opened and the design was never persisted at all
                    // (tokito#560/#561). This is also the value KiCad's netlist
                    // `(pin "...")` node wants, and the value the legacy reopen
                    // path resolves first (`pin_key_for_legacy`).
                    pin_name: pin.key.as_str().to_string(),
                    net_name: net_name.clone(),
                });
            }
        }

        let nets = net_set
            .into_iter()
            .map(|name| SchematicNetInput { id: None, name })
            .collect();

        (
            ReplaceSchematic {
                instances,
                nets,
                pins,
            },
            diagnostics,
        )
    }
}

impl SchematicSheet {
    pub fn default_root() -> Self {
        Self {
            id: DEFAULT_SHEET_ID.to_string(),
            name: "Root".to_string(),
            path: "/".to_string(),
            page_size: PageSize::a4_landscape(),
            grid: GRID,
            title_block: BTreeMap::new(),
        }
    }
}

impl DocumentPin {
    /// The pin's instance-local **identity** key: the explicit `key`, else the
    /// pin NUMBER, else — only for legacy documents that carry neither — the
    /// name. This is what `schematic_core_adapter` builds `core::PinKey` from,
    /// what wire anchors resolve against, and what the normalized graph stores
    /// in `schematic_pins.pin_name`. Display names are labels only and are NOT
    /// unique within an instance (tokito#561).
    pub fn identity_key(&self) -> &str {
        if let Some(key) = self
            .key
            .as_deref()
            .map(str::trim)
            .filter(|key| !key.is_empty())
        {
            return key;
        }
        self.number
            .as_deref()
            .map(str::trim)
            .filter(|number| !number.is_empty())
            .unwrap_or_else(|| self.name.trim())
    }
}

impl DocumentSymbol {
    pub fn absolute_pin_position(&self, pin: &DocumentPin) -> DocumentPoint {
        let mut x = pin.offset.x;
        let mut y = pin.offset.y;
        match self.mirror {
            MirrorMode::None => {}
            MirrorMode::X => y = -y,
            MirrorMode::Y => x = -x,
        }

        let turns = ((self.rotation / 90.0).round() as i32).rem_euclid(4);
        let (rx, ry) = match turns {
            1 => (-y, x),
            2 => (-x, -y),
            3 => (y, -x),
            _ => (x, y),
        };
        DocumentPoint {
            x: snap(self.position.x + rx),
            y: snap(self.position.y + ry),
        }
    }
}

impl From<&Position> for DocumentPoint {
    fn from(value: &Position) -> Self {
        Self {
            x: value.x,
            y: value.y,
        }
    }
}

type PointKey = (i64, i64);

/// Quantization step for electrical coincidence (world units; grid is 40).
/// Mirrors the deleted `connectivity::POINT_QUANTUM` exactly.
const POINT_QUANTUM: f64 = 1.0;

fn point_key_xy(x: f64, y: f64) -> PointKey {
    (
        (x / POINT_QUANTUM).round() as i64,
        (y / POINT_QUANTUM).round() as i64,
    )
}

pub(crate) fn point_key(point: DocumentPoint) -> PointKey {
    point_key_xy(point.x, point.y)
}

fn snap(v: f64) -> f64 {
    (v / 0.001).round() * 0.001
}

fn normalized_net_name(name: Option<&str>) -> Option<String> {
    let trimmed = name?.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn generic_pins(pin_names: Vec<String>) -> Vec<DocumentPin> {
    let count = pin_names.len().max(2);
    let top = -((count as f64 - 1.0) * PIN_SPACING) / 2.0;
    let names = if pin_names.is_empty() {
        vec!["1".to_string(), "2".to_string()]
    } else {
        pin_names
    };

    names
        .into_iter()
        .enumerate()
        .map(|(idx, name)| {
            let left_side = idx % 2 == 0;
            let row = idx / 2;
            DocumentPin {
                key: Some((idx + 1).to_string()),
                number: Some((idx + 1).to_string()),
                name,
                electrical_type: ElectricalPinType::Unspecified,
                offset: DocumentPoint {
                    x: if left_side {
                        -SYMBOL_HALF_WIDTH
                    } else {
                        SYMBOL_HALF_WIDTH
                    },
                    y: top + row as f64 * PIN_SPACING,
                },
                orientation: if left_side {
                    PinOrientation::Left
                } else {
                    PinOrientation::Right
                },
                visible: true,
            }
        })
        .collect()
}

fn metadata_string(inst: &SchematicInstanceInput, key: &str) -> Option<String> {
    inst.meta
        .as_ref()
        .and_then(|m| m.get(key))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn metadata_fields(inst: &SchematicInstanceInput) -> BTreeMap<String, String> {
    let Some(obj) = inst
        .meta
        .as_ref()
        .and_then(|m| m.get("fields"))
        .and_then(|v| v.as_object())
    else {
        return BTreeMap::new();
    };
    obj.iter()
        .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
        .collect()
}

fn metadata_mirror(inst: &SchematicInstanceInput) -> Option<MirrorMode> {
    let raw = inst
        .meta
        .as_ref()
        .and_then(|m| m.get("mirror"))
        .and_then(|v| v.as_str())?;
    match raw {
        "x" | "X" => Some(MirrorMode::X),
        "y" | "Y" => Some(MirrorMode::Y),
        "none" | "None" | "NONE" => Some(MirrorMode::None),
        _ => None,
    }
}

fn upgrade_v1_to_v2(doc: &mut SchematicDocument) {
    let mut lbl_idx = doc
        .symbols
        .iter()
        .filter(|s| s.ref_des.starts_with("LBL"))
        .count();
    for label in &doc.net_labels {
        if doc.symbols.iter().any(|s| {
            s.fields
                .get(NET_LABEL_LINK_FIELD)
                .map(|v| v == &label.id.to_string())
                .unwrap_or(false)
        }) {
            continue;
        }
        lbl_idx += 1;
        let lib = aux_library_for_label(label.kind);
        doc.symbols.push(DocumentSymbol {
            id: Uuid::new_v4(),
            sheet_id: label.sheet_id.clone(),
            part_id: None,
            symbol_id: Some(lib.into()),
            ref_des: format!("LBL{lbl_idx:04}"),
            value: Some(label.name.clone()),
            position: label.position,
            rotation: orientation_degrees(label.orientation),
            mirror: MirrorMode::None,
            fields: BTreeMap::from([(NET_LABEL_LINK_FIELD.to_string(), label.id.to_string())]),
            footprint_ref: None,
            pins: vec![aux_attachment_pin()],
        });
    }

    let mut pwr_idx = doc
        .symbols
        .iter()
        .filter(|s| s.ref_des.starts_with("PWR"))
        .count();
    for pwr in &doc.power_symbols {
        if doc.symbols.iter().any(|s| {
            s.fields
                .get(POWER_SYMBOL_LINK_FIELD)
                .map(|v| v == &pwr.id.to_string())
                .unwrap_or(false)
        }) {
            continue;
        }
        pwr_idx += 1;
        doc.symbols.push(DocumentSymbol {
            id: Uuid::new_v4(),
            sheet_id: pwr.sheet_id.clone(),
            part_id: None,
            symbol_id: Some(aux_library_for_power(&pwr.name).into()),
            ref_des: format!("PWR{pwr_idx:04}"),
            value: Some(pwr.name.clone()),
            position: pwr.position,
            rotation: 0.0,
            mirror: MirrorMode::None,
            fields: BTreeMap::from([(POWER_SYMBOL_LINK_FIELD.to_string(), pwr.id.to_string())]),
            footprint_ref: None,
            pins: vec![aux_attachment_pin()],
        });
    }
}

fn aux_library_for_label(kind: NetLabelKind) -> &'static str {
    match kind {
        NetLabelKind::Global => "aux:Label_Global",
        NetLabelKind::Hierarchical => "aux:Label_Hierarchical",
        NetLabelKind::Local | NetLabelKind::NetClassDirective => "aux:Label_Local",
    }
}

fn aux_library_for_power(name: &str) -> &'static str {
    let u = name.to_ascii_uppercase();
    if u.contains("GND") {
        "aux:Power_GND"
    } else if u.contains("3V3") || u.contains("3.3") {
        "aux:Power_VCC_3V3"
    } else {
        "aux:Power_VCC"
    }
}

fn orientation_degrees(o: PinOrientation) -> f64 {
    match o {
        PinOrientation::Up => 270.0,
        PinOrientation::Down => 90.0,
        PinOrientation::Left => 180.0,
        PinOrientation::Right => 0.0,
    }
}

fn aux_attachment_pin() -> DocumentPin {
    DocumentPin {
        key: Some("1".into()),
        number: Some("1".into()),
        name: "1".into(),
        electrical_type: ElectricalPinType::Passive,
        offset: DocumentPoint { x: 0.0, y: 0.0 },
        orientation: PinOrientation::Right,
        visible: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn two_pin_doc() -> SchematicDocument {
        let mut doc = SchematicDocument::empty();
        doc.symbols.push(DocumentSymbol {
            id: Uuid::new_v4(),
            sheet_id: DEFAULT_SHEET_ID.to_string(),
            part_id: None,
            symbol_id: Some("generic:R".to_string()),
            ref_des: "R1".to_string(),
            value: Some("10k".to_string()),
            position: DocumentPoint { x: 120.0, y: 120.0 },
            rotation: 0.0,
            mirror: MirrorMode::None,
            fields: BTreeMap::new(),
            footprint_ref: None,
            pins: generic_pins(vec!["1".to_string(), "2".to_string()]),
        });
        doc.symbols.push(DocumentSymbol {
            id: Uuid::new_v4(),
            sheet_id: DEFAULT_SHEET_ID.to_string(),
            part_id: None,
            symbol_id: Some("generic:C".to_string()),
            ref_des: "C1".to_string(),
            value: Some("100n".to_string()),
            position: DocumentPoint { x: 320.0, y: 120.0 },
            rotation: 0.0,
            mirror: MirrorMode::None,
            fields: BTreeMap::new(),
            footprint_ref: None,
            pins: generic_pins(vec!["1".to_string(), "2".to_string()]),
        });
        doc
    }

    #[test]
    fn stacked_pads_follow_one_unnamed_wire_but_preserve_independent_wires() {
        assert_stacked_pads_follow_one_unnamed_wire("SHIELD", true);
        assert_stacked_pads_follow_one_unnamed_wire("~", true);
        assert_stacked_pads_follow_one_unnamed_wire("", false);
    }

    fn assert_stacked_pads_follow_one_unnamed_wire(name: &str, explicit_stack: bool) {
        let mut doc = two_pin_doc();
        let symbol = &mut doc.symbols[0];
        symbol.pins[0].name = name.into();
        symbol.pins[1].name = name.into();
        symbol.pins[1].offset = symbol.pins[0].offset;
        let position = symbol.absolute_pin_position(&symbol.pins[0]);
        let first_wire = DocumentWireSegment {
            start_hier: None,
            end_hier: None,
            id: Uuid::new_v4(),
            sheet_id: DEFAULT_SHEET_ID.into(),
            start: position,
            end: DocumentPoint {
                x: position.x - 40.0,
                y: position.y,
            },
            net_name: None,
            net_id: None,
            start_pin: Some(DocumentPinAnchor {
                ref_des: symbol.ref_des.clone(),
                pin_name: "1".into(),
                symbol_id: Some(symbol.id),
            }),
            end_pin: None,
        };
        doc.wire_segments.push(first_wire.clone());
        let pad_nets = |replace: ReplaceSchematic| {
            replace
                .pins
                .into_iter()
                .filter(|pin| pin.instance_ref == "R1")
                .map(|pin| (pin.pin_name, pin.net_name))
                .collect::<BTreeMap<_, _>>()
        };
        let (replace, diagnostics) = doc.to_replace_schematic();
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let nets = pad_nets(replace);
        assert_eq!(nets["1"] == nets["2"], explicit_stack, "{name:?}");

        let mut second_wire = first_wire;
        second_wire.id = Uuid::new_v4();
        second_wire.end = DocumentPoint {
            x: position.x,
            y: position.y + 40.0,
        };
        second_wire.start_pin.as_mut().unwrap().pin_name = "2".into();
        doc.wire_segments.push(second_wire);
        if name.is_empty() {
            doc.no_connects.push(DocumentNoConnect {
                id: Uuid::new_v4(),
                sheet_id: DEFAULT_SHEET_ID.into(),
                position,
            });
        }
        let (replace, diagnostics) = doc.to_replace_schematic();
        assert_eq!(
            diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "DOC_CONFLICTING_STACKED_PIN_NETS"),
            explicit_stack,
            "{name:?}"
        );
        let nets = pad_nets(replace);
        assert_ne!(nets["1"], nets["2"]);
    }

    #[test]
    fn unnamed_nets_skip_explicit_generated_style_names() {
        let mut doc = two_pin_doc();
        let position = doc.symbols[1].absolute_pin_position(&doc.symbols[1].pins[1]);
        doc.net_labels.push(DocumentNetLabel {
            kicad_global_scope: false,
            text_height_nm: None,
            shape: None,
            id: Uuid::new_v4(),
            sheet_id: DEFAULT_SHEET_ID.to_string(),
            name: "N$1".into(),
            kind: NetLabelKind::Local,
            position,
            orientation: PinOrientation::Right,
            anchor: None,
        });
        let (replace, _) = doc.to_replace_schematic();
        let owners: Vec<_> = replace
            .pins
            .iter()
            .filter(|pin| pin.net_name == "N$1")
            .map(|pin| (pin.instance_ref.as_str(), pin.pin_name.as_str()))
            .collect();
        assert_eq!(owners, [("C1", "2")]);
        let distinct: BTreeSet<_> = replace.pins.iter().map(|pin| &pin.net_name).collect();
        assert_eq!(distinct.len(), 4);
    }

    #[test]
    fn no_connect_stacks_group_only_matching_pads_at_each_marked_point() {
        let mut doc = two_pin_doc();
        let symbol = &mut doc.symbols[0];
        let left = symbol.pins[0].offset;
        let right = symbol.pins[1].offset;
        symbol.pins = generic_pins((1..=6).map(|number| number.to_string()).collect());
        for (index, pin) in symbol.pins.iter_mut().enumerate() {
            pin.name = if index == 4 {
                "OTHER".into()
            } else {
                String::new()
            };
            pin.offset = match index {
                0 | 1 | 4 => left,
                2 | 3 => right,
                _ => DocumentPoint {
                    x: right.x,
                    y: right.y + 1.0,
                },
            };
        }
        for index in [0, 2] {
            let mut position = symbol.absolute_pin_position(&symbol.pins[index]);
            position.x += 0.125;
            doc.no_connects.push(DocumentNoConnect {
                id: Uuid::new_v4(),
                sheet_id: DEFAULT_SHEET_ID.into(),
                position,
            });
        }
        let (replace, diagnostics) = doc.to_replace_schematic();
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let nets: BTreeMap<_, _> = replace
            .pins
            .iter()
            .filter(|pin| pin.instance_ref == "R1")
            .map(|pin| (pin.pin_name.as_str(), pin.net_name.as_str()))
            .collect();
        assert_eq!(nets["1"], nets["2"]);
        assert_eq!(nets["3"], nets["4"]);
        assert_ne!(nets["1"], nets["3"]);
        assert_ne!(nets["1"], nets["5"]);
        assert_ne!(nets["3"], nets["6"]);
    }

    #[test]
    fn derives_replace_schematic_from_pin_geometry_and_label() {
        let mut doc = two_pin_doc();
        let r1_pin2 = doc.symbols[0].absolute_pin_position(&doc.symbols[0].pins[1]);
        let c1_pin1 = doc.symbols[1].absolute_pin_position(&doc.symbols[1].pins[0]);
        doc.wire_segments.push(DocumentWireSegment {
            start_hier: None,
            end_hier: None,
            id: Uuid::new_v4(),
            sheet_id: DEFAULT_SHEET_ID.to_string(),
            start: r1_pin2,
            end: c1_pin1,
            net_name: None,
            net_id: None,
            start_pin: None,
            end_pin: None,
        });
        doc.net_labels.push(DocumentNetLabel {
            kicad_global_scope: false,
            text_height_nm: None,
            shape: None,
            id: Uuid::new_v4(),
            sheet_id: DEFAULT_SHEET_ID.to_string(),
            name: "SENSE".to_string(),
            kind: NetLabelKind::Local,
            position: r1_pin2,
            orientation: PinOrientation::Right,
            anchor: None,
        });

        let (replace, diagnostics) = doc.to_replace_schematic();
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert!(replace.nets.iter().any(|n| n.name == "SENSE"));
        assert!(replace
            .pins
            .iter()
            .any(|p| { p.instance_ref == "R1" && p.pin_name == "2" && p.net_name == "SENSE" }));
        assert!(replace
            .pins
            .iter()
            .any(|p| { p.instance_ref == "C1" && p.pin_name == "1" && p.net_name == "SENSE" }));
    }

    #[test]
    fn no_connect_excludes_pin_from_normalized_graph() {
        let mut doc = two_pin_doc();
        let p = doc.symbols[0].absolute_pin_position(&doc.symbols[0].pins[0]);
        doc.no_connects.push(DocumentNoConnect {
            id: Uuid::new_v4(),
            sheet_id: DEFAULT_SHEET_ID.to_string(),
            position: p,
        });

        let (replace, _) = doc.to_replace_schematic();
        assert!(!replace
            .pins
            .iter()
            .any(|pin| pin.instance_ref == "R1" && pin.pin_name == "1"));
    }

    #[test]
    fn power_symbol_on_pin_names_pin_net() {
        let mut doc = two_pin_doc();
        let pin = doc.symbols[0].absolute_pin_position(&doc.symbols[0].pins[0]);
        doc.power_symbols.push(DocumentPowerSymbol {
            id: Uuid::new_v4(),
            sheet_id: DEFAULT_SHEET_ID.to_string(),
            name: "GND".into(),
            position: pin,
            anchor: None,
        });

        let (replace, diagnostics) = doc.to_replace_schematic();

        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert!(replace.nets.iter().any(|net| net.name == "GND"));
        assert!(replace
            .pins
            .iter()
            .any(|p| { p.instance_ref == "R1" && p.pin_name == "1" && p.net_name == "GND" }));
    }

    #[test]
    fn net_label_on_wire_interior_names_connected_pins() {
        let mut doc = two_pin_doc();
        let r1_pin2 = doc.symbols[0].absolute_pin_position(&doc.symbols[0].pins[1]);
        let c1_pin1 = doc.symbols[1].absolute_pin_position(&doc.symbols[1].pins[0]);
        let mid = DocumentPoint {
            x: (r1_pin2.x + c1_pin1.x) * 0.5,
            y: r1_pin2.y,
        };
        doc.wire_segments.push(DocumentWireSegment {
            start_hier: None,
            end_hier: None,
            id: Uuid::new_v4(),
            sheet_id: DEFAULT_SHEET_ID.to_string(),
            start: r1_pin2,
            end: c1_pin1,
            net_name: None,
            net_id: None,
            start_pin: None,
            end_pin: None,
        });
        doc.net_labels.push(DocumentNetLabel {
            kicad_global_scope: false,
            text_height_nm: None,
            shape: None,
            id: Uuid::new_v4(),
            sheet_id: DEFAULT_SHEET_ID.to_string(),
            name: "MID_NET".to_string(),
            kind: NetLabelKind::Local,
            position: mid,
            orientation: PinOrientation::Right,
            anchor: None,
        });

        let (replace, diagnostics) = doc.to_replace_schematic();
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert!(replace
            .pins
            .iter()
            .any(|p| { p.instance_ref == "R1" && p.pin_name == "2" && p.net_name == "MID_NET" }));
        assert!(replace
            .pins
            .iter()
            .any(|p| { p.instance_ref == "C1" && p.pin_name == "1" && p.net_name == "MID_NET" }));
    }

    fn two_sheet_gnd_document() -> SchematicDocument {
        let mut doc = SchematicDocument::empty();
        doc.sheets.push(SchematicSheet {
            id: "S2".into(),
            name: "Power".into(),
            path: "/S2".into(),
            page_size: PageSize {
                width: 1160.0,
                height: 820.0,
            },
            grid: GRID,
            title_block: BTreeMap::new(),
        });
        doc.symbols.push(DocumentSymbol {
            id: Uuid::new_v4(),
            sheet_id: DEFAULT_SHEET_ID.to_string(),
            part_id: None,
            symbol_id: None,
            ref_des: "R1".into(),
            value: None,
            position: DocumentPoint { x: 80.0, y: 80.0 },
            rotation: 0.0,
            mirror: MirrorMode::None,
            fields: BTreeMap::new(),
            footprint_ref: None,
            pins: generic_pins(vec!["1".into(), "2".into()]),
        });
        doc.symbols.push(DocumentSymbol {
            id: Uuid::new_v4(),
            sheet_id: "S2".into(),
            part_id: None,
            symbol_id: None,
            ref_des: "R2".into(),
            value: None,
            position: DocumentPoint { x: 80.0, y: 80.0 },
            rotation: 0.0,
            mirror: MirrorMode::None,
            fields: BTreeMap::new(),
            footprint_ref: None,
            pins: generic_pins(vec!["1".into(), "2".into()]),
        });
        let r1_pin = doc.symbols[0].absolute_pin_position(&doc.symbols[0].pins[0]);
        let r2_pin = doc.symbols[1].absolute_pin_position(&doc.symbols[1].pins[0]);
        doc.net_labels.push(DocumentNetLabel {
            kicad_global_scope: false,
            text_height_nm: None,
            shape: None,
            id: Uuid::new_v4(),
            sheet_id: DEFAULT_SHEET_ID.to_string(),
            name: "GND".into(),
            kind: NetLabelKind::Global,
            position: r1_pin,
            orientation: PinOrientation::Right,
            anchor: None,
        });
        doc.net_labels.push(DocumentNetLabel {
            kicad_global_scope: false,
            text_height_nm: None,
            shape: None,
            id: Uuid::new_v4(),
            sheet_id: "S2".into(),
            name: "GND".into(),
            kind: NetLabelKind::Global,
            position: r2_pin,
            orientation: PinOrientation::Right,
            anchor: None,
        });

        doc
    }

    #[test]
    fn global_net_labels_connect_across_sheets() {
        let doc = two_sheet_gnd_document();
        let (replace, _) = doc.to_replace_schematic();
        let gnd_pins: Vec<_> = replace
            .pins
            .iter()
            .filter(|p| p.net_name == "GND")
            .collect();
        assert!(
            gnd_pins.iter().any(|p| p.instance_ref == "R1"),
            "R1 should be on GND"
        );
        assert!(
            gnd_pins.iter().any(|p| p.instance_ref == "R2"),
            "R2 on sheet 2 should share global GND"
        );
    }

    #[test]
    fn repeated_display_names_keep_distinct_storage_nets() {
        let mut doc = two_sheet_gnd_document();
        doc.net_labels[1].kind = NetLabelKind::Local;
        let mut explicit = doc.net_labels[1].clone();
        explicit.id = Uuid::new_v4();
        explicit.name = "GND~2".into();
        explicit.position = doc.symbols[1].absolute_pin_position(&doc.symbols[1].pins[1]);
        doc.net_labels.push(explicit);

        let projected_keys = |doc: &SchematicDocument| {
            doc.to_replace_schematic()
                .0
                .pins
                .into_iter()
                .map(|pin| ((pin.instance_ref, pin.pin_name), pin.net_name))
                .collect::<BTreeMap<_, _>>()
        };
        let keys = projected_keys(&doc);
        assert_eq!(keys[&("R1".into(), "1".into())], "GND");
        assert_eq!(keys[&("R2".into(), "1".into())], "GND~3");
        assert_eq!(keys[&("R2".into(), "2".into())], "GND~2");
        assert_eq!(doc.net_labels[1].name, "GND");

        doc.net_labels[0].kind = NetLabelKind::Local;
        let keys = projected_keys(&doc);
        assert_ne!(
            keys[&("R1".into(), "1".into())],
            keys[&("R2".into(), "1".into())]
        );
        doc.symbols.reverse();
        doc.net_labels.reverse();
        assert_eq!(projected_keys(&doc), keys);
    }

    #[test]
    fn no_connect_on_wire_interior_does_not_remove_connected_pins() {
        let mut doc = two_pin_doc();
        let r1_pin2 = doc.symbols[0].absolute_pin_position(&doc.symbols[0].pins[1]);
        let c1_pin1 = doc.symbols[1].absolute_pin_position(&doc.symbols[1].pins[0]);
        let mid = DocumentPoint {
            x: (r1_pin2.x + c1_pin1.x) * 0.5,
            y: r1_pin2.y,
        };
        doc.wire_segments.push(DocumentWireSegment {
            start_hier: None,
            end_hier: None,
            id: Uuid::new_v4(),
            sheet_id: DEFAULT_SHEET_ID.to_string(),
            start: r1_pin2,
            end: c1_pin1,
            net_name: Some("KEEP".to_string()),
            net_id: None,
            start_pin: None,
            end_pin: None,
        });
        doc.no_connects.push(DocumentNoConnect {
            id: Uuid::new_v4(),
            sheet_id: DEFAULT_SHEET_ID.to_string(),
            position: mid,
        });

        let (replace, _) = doc.to_replace_schematic();
        assert!(replace
            .pins
            .iter()
            .any(|p| { p.instance_ref == "R1" && p.pin_name == "2" && p.net_name == "KEEP" }));
        assert!(replace
            .pins
            .iter()
            .any(|p| { p.instance_ref == "C1" && p.pin_name == "1" && p.net_name == "KEEP" }));
    }

    #[test]
    fn round_trips_replace_schematic_shape() {
        let replace = ReplaceSchematic {
            instances: vec![
                SchematicInstanceInput {
                    id: None,
                    part_id: None,
                    ref_des: "U1".to_string(),
                    position: Some(Position { x: 80.0, y: 120.0 }),
                    rotation: 0.0,
                    meta: None,
                },
                SchematicInstanceInput {
                    id: None,
                    part_id: None,
                    ref_des: "J1".to_string(),
                    position: Some(Position { x: 280.0, y: 120.0 }),
                    rotation: 0.0,
                    meta: None,
                },
            ],
            nets: vec![SchematicNetInput {
                id: None,
                name: "VCC".to_string(),
            }],
            pins: vec![
                SchematicPinInput {
                    instance_ref: "U1".to_string(),
                    pin_name: "VDD".to_string(),
                    net_name: "VCC".to_string(),
                },
                SchematicPinInput {
                    instance_ref: "J1".to_string(),
                    pin_name: "1".to_string(),
                    net_name: "VCC".to_string(),
                },
            ],
        };

        let doc = SchematicDocument::from_replace_schematic(&replace);
        let (normalized, diagnostics) = doc.to_replace_schematic();
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(normalized.instances.len(), 2);
        assert!(normalized.nets.iter().any(|n| n.name == "VCC"));
        assert_eq!(normalized.pins.len(), 2);
    }

    #[test]
    fn upgrade_v1_adds_aux_symbols_for_labels_and_power() {
        let mut doc = SchematicDocument::empty();
        doc.schema_version = 1;
        let label_id = Uuid::new_v4();
        doc.net_labels.push(DocumentNetLabel {
            kicad_global_scope: false,
            text_height_nm: None,
            shape: None,
            id: label_id,
            sheet_id: DEFAULT_SHEET_ID.to_string(),
            name: "SDA".into(),
            kind: NetLabelKind::Global,
            position: DocumentPoint { x: 120.0, y: 40.0 },
            orientation: PinOrientation::Right,
            anchor: None,
        });
        doc.power_symbols.push(DocumentPowerSymbol {
            id: Uuid::new_v4(),
            sheet_id: DEFAULT_SHEET_ID.to_string(),
            name: "GND".into(),
            position: DocumentPoint { x: 80.0, y: 200.0 },
            anchor: None,
        });
        let upgraded = SchematicDocument::upgrade_to_current(doc);
        assert_eq!(upgraded.schema_version, 2);
        assert_eq!(upgraded.net_labels.len(), 1);
        assert!(upgraded
            .symbols
            .iter()
            .any(|s| s.symbol_id.as_deref() == Some("aux:Label_Global")));
        assert!(upgraded
            .symbols
            .iter()
            .any(|s| s.symbol_id.as_deref() == Some("aux:Power_GND")));
        assert!(upgraded.symbols.iter().any(|s| {
            s.fields
                .get(NET_LABEL_LINK_FIELD)
                .map(|v| v == &label_id.to_string())
                .unwrap_or(false)
        }));
    }

    #[test]
    fn erc_markers_persist_instance_ref_through_json_round_trip() {
        let mut doc = SchematicDocument::empty();
        doc.erc_markers.push(DocumentErcMarker {
            id: Uuid::new_v4(),
            sheet_id: DEFAULT_SHEET_ID.to_string(),
            severity: "error".into(),
            code: "ERC001".into(),
            message: "test".into(),
            position: DocumentPoint { x: 10.0, y: 20.0 },
            instance_ref: Some("U1".into()),
            net_name: Some("VCC".into()),
        });
        let json = serde_json::to_string(&doc).unwrap();
        let doc2: SchematicDocument = serde_json::from_str(&json).unwrap();
        assert_eq!(doc2.erc_markers.len(), 1);
        assert_eq!(doc2.erc_markers[0].instance_ref.as_deref(), Some("U1"));
        assert_eq!(doc2.erc_markers[0].net_name.as_deref(), Some("VCC"));
    }

    #[test]
    fn wire_segment_pin_anchor_json_round_trip() {
        let seg = DocumentWireSegment {
            start_hier: None,
            end_hier: None,
            id: Uuid::new_v4(),
            sheet_id: DEFAULT_SHEET_ID.to_string(),
            start: DocumentPoint { x: 0.0, y: 0.0 },
            end: DocumentPoint { x: 40.0, y: 0.0 },
            net_name: Some("NET_A".into()),
            net_id: Some(Uuid::new_v4()),
            start_pin: Some(DocumentPinAnchor {
                ref_des: "R1".into(),
                pin_name: "2".into(),
                symbol_id: Some(Uuid::new_v4()),
            }),
            end_pin: None,
        };
        let json = serde_json::to_string(&seg).unwrap();
        let back: DocumentWireSegment = serde_json::from_str(&json).unwrap();
        assert_eq!(back.start_pin.as_ref().unwrap().ref_des, "R1");
        assert_eq!(back.start_pin.as_ref().unwrap().pin_name, "2");
        assert!(back.end_pin.is_none());
        assert_eq!(back.net_id, seg.net_id);
    }
}
