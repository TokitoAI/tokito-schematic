//! Schematic ops over [`CoreDocument`], the canonical editing model.
//!
//! **Objects.** Every object is keyed by its stable id ([`SchematicKey`]):
//! sheets by their string id, everything else by UUID. Ids are unique across
//! the whole document (core validation's `DuplicateItemId`), so an object's
//! key does not name its sheet; the sheet is part of one register (or of the
//! whole value), and changing it moves the object.
//!
//! **Registers** ([`SchematicReg`]) group the fields that must change
//! together, so a last-writer-wins merge never mixes two edits into an
//! invalid state:
//!
//! | Object | Registers |
//! |---|---|
//! | document (singleton) | `sheet_order` |
//! | sheet | `sheet_name`, `sheet_path`, `sheet_page_size`, `sheet_grid`, `title_block[k]` |
//! | symbol | `symbol_placement` (sheet, position, rotation, mirror), `symbol_reference`, `symbol_value`, `symbol_footprint`, `symbol_definition` (part, library, pins, pin order, body), `symbol_field[k]` |
//! | wire path | `wire_geometry` (sheet, edges, edge order), `wire_net` |
//! | net label | `label_placement` (sheet, position, orientation), `label_text` (name, kind), `label_shape` (local only), `label_text_height` (local only) |
//! | power port | `power_port_placement` (sheet, position), `power_port_name` |
//! | text | `text_placement` (sheet, position, rotation, optional local-only layout), `text_body` |
//! | sheet symbol | `sheet_symbol_placement` (sheet, position), `sheet_symbol_child`, `sheet_symbol_body`, `sheet_symbol_pins` (pins, pin order) |
//! | hierarchical port | `port_placement` (sheet, position, orientation), `port_name` (name, direction) |
//! | bus path | `bus_geometry` (sheet, edges, edge order), `bus_name` |
//!
//! Nets, embedded symbol sources, topology nodes, no-connects, legacy bus
//! stubs, bus entries and artwork have no registers: they are put whole.
//! Artwork is local only, like text layouts: a format 3 account does not know
//! the kind, so a batch that names it is never sent there.
//!
//! **Sheet order** is one register, but creating or deleting a sheet keeps
//! its membership and every write is normalized, so concurrent sheet adds
//! and deletes stay valid. Diff and rollback are exact for documents whose
//! `sheet_order` lists every sheet once, which core validation requires.
//!
//! **Derived data is not replicated:** a sheet's `markers` (ERC markers and
//! import notes) are recomputed by each replica and never appear in an op.

use crate::core::{
    ArtworkId, Bus, BusEdge, BusEdgeId, BusEntry, BusEntryId, BusId, BusName, BusPath, BusPathId,
    CoreDocument, Grid, HierarchicalPort, HierarchicalPortId, LabelId, LogicalNet, Mirror, NetId,
    NetLabel, NetLabelKind, NoConnect, NoConnectId, NodeId, Orientation, Pin, PinKey, Point,
    PortDirection, PowerPort, PowerPortId, Rect, Rotation, Sheet, SheetArtwork, SheetId, SheetPin,
    SheetPinId, SheetSymbol, SheetSymbolId, Size, SymbolId, SymbolInstance, TextId, TextItem,
    TopologyNode, WireEdge, WireEdgeId, WirePath, WirePathId,
};
use crate::ops::diff::{diff_entries, diff_whole, merge_maps, Pair};
use crate::ops::op::{Change, DocKind, Document, Refusal, RegSlot};
use crate::ops::undo::{UndoLabel, UndoVerb};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::mem::replace;
use uuid::Uuid;

pub type SchematicOp = crate::ops::Op<CoreDocument>;

#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(
    tag = "kind",
    content = "id",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum SchematicKey {
    /// The document itself: one object that always exists.
    Document,
    Sheet(SheetId),
    Net(NetId),
    /// Embedded symbol source text, keyed by library id (`Device:R`).
    EmbeddedSymbol(String),
    Symbol(SymbolId),
    Node(NodeId),
    WirePath(WirePathId),
    Label(LabelId),
    PowerPort(PowerPortId),
    NoConnect(NoConnectId),
    Text(TextId),
    Bus(BusId),
    SheetSymbol(SheetSymbolId),
    HierarchicalPort(HierarchicalPortId),
    BusPath(BusPathId),
    BusEntry(BusEntryId),
    Artwork(ArtworkId),
}

/// An object that lives on a sheet, with that sheet.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OnSheet<T> {
    pub sheet: SheetId,
    pub item: T,
}

/// A sheet's own fields. Its contents are separate objects.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SheetProps {
    pub name: String,
    pub path: String,
    #[serde(serialize_with = "crate::ops::op::finite_size")]
    pub page_size: Size,
    pub grid: Grid,
    pub title_block: BTreeMap<String, String>,
    /// Where a created sheet goes in `sheet_order`; absent puts it last.
    /// Only the inverse of a sheet delete carries it, so undoing the delete
    /// puts the sheet back where it was. A replace ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<u32>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(
    tag = "kind",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum SchematicValue {
    Sheet(SheetProps),
    Net(LogicalNet),
    EmbeddedSymbol(String),
    Symbol(OnSheet<SymbolInstance>),
    Node(OnSheet<TopologyNode>),
    WirePath(OnSheet<WirePath>),
    Label(OnSheet<NetLabel>),
    PowerPort(OnSheet<PowerPort>),
    NoConnect(OnSheet<NoConnect>),
    Text(OnSheet<TextItem>),
    Bus(OnSheet<Bus>),
    SheetSymbol(OnSheet<SheetSymbol>),
    HierarchicalPort(OnSheet<HierarchicalPort>),
    BusPath(OnSheet<BusPath>),
    BusEntry(OnSheet<BusEntry>),
    Artwork(OnSheet<SheetArtwork>),
}

/// One entry of a string map inside an object; `None` removes it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub key: String,
    pub value: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolPlacement {
    pub sheet: SheetId,
    pub position: Point,
    pub rotation: Rotation,
    pub mirror: Mirror,
}

/// A part swap changes all of these together.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolDefinition {
    pub part_id: Option<Uuid>,
    pub library_id: Option<String>,
    pub pins: BTreeMap<PinKey, Pin>,
    pub pin_order: Vec<PinKey>,
    pub body: Option<Rect>,
}

/// All edges and their order: a concurrent geometry edit wins whole, so a
/// path is never a half-merged polyline.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WireGeometry {
    pub sheet: SheetId,
    pub edges: BTreeMap<WireEdgeId, WireEdge>,
    pub edge_order: Vec<WireEdgeId>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BusGeometry {
    pub sheet: SheetId,
    pub edges: BTreeMap<BusEdgeId, BusEdge>,
    pub edge_order: Vec<BusEdgeId>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PointPlacement {
    pub sheet: SheetId,
    pub position: Point,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OrientedPlacement {
    pub sheet: SheetId,
    pub position: Point,
    pub orientation: Orientation,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TextPlacement {
    pub sheet: SheetId,
    pub position: Point,
    pub rotation: Rotation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<crate::core::TextLayout>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LabelText {
    pub name: String,
    pub kind: NetLabelKind,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PortName {
    pub name: String,
    pub direction: PortDirection,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SheetSymbolPins {
    pub pins: BTreeMap<SheetPinId, SheetPin>,
    pub pin_order: Vec<SheetPinId>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(
    tag = "reg",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum SchematicReg {
    SheetOrder(Vec<SheetId>),
    SheetName(String),
    SheetPath(String),
    SheetPageSize(#[serde(serialize_with = "crate::ops::op::finite_size")] Size),
    SheetGrid(Grid),
    TitleBlock(Entry),
    SymbolPlacement(SymbolPlacement),
    SymbolReference(String),
    SymbolValue(Option<String>),
    SymbolFootprint(Option<String>),
    SymbolDefinition(SymbolDefinition),
    SymbolField(Entry),
    WireGeometry(WireGeometry),
    WireNet(Option<NetId>),
    LabelPlacement(OrientedPlacement),
    LabelText(LabelText),
    LabelShape(Option<crate::core::GlobalLabelShape>),
    LabelTextHeight(Option<u32>),
    LabelKicadGlobalScope(bool),
    PowerPortPlacement(PointPlacement),
    PowerPortName(String),
    TextPlacement(TextPlacement),
    TextBody(String),
    SheetSymbolPlacement(PointPlacement),
    SheetSymbolChild(SheetId),
    SheetSymbolBody(Rect),
    SheetSymbolPins(SheetSymbolPins),
    PortPlacement(OrientedPlacement),
    PortName(PortName),
    BusGeometry(BusGeometry),
    BusName(BusName),
}

impl SchematicReg {
    /// The sheet a placement or geometry register puts its object on.
    fn sheet(&self) -> Option<&SheetId> {
        match self {
            Self::SymbolPlacement(SymbolPlacement { sheet, .. })
            | Self::WireGeometry(WireGeometry { sheet, .. })
            | Self::LabelPlacement(OrientedPlacement { sheet, .. })
            | Self::PowerPortPlacement(PointPlacement { sheet, .. })
            | Self::TextPlacement(TextPlacement { sheet, .. })
            | Self::SheetSymbolPlacement(PointPlacement { sheet, .. })
            | Self::PortPlacement(OrientedPlacement { sheet, .. })
            | Self::BusGeometry(BusGeometry { sheet, .. }) => Some(sheet),
            _ => None,
        }
    }
}

type Out<'a> = &'a mut dyn FnMut(Change<CoreDocument>);

/// An object kind stored in a per-sheet map.
trait Item: Clone + PartialEq + Sized {
    type Id: Copy + Ord;
    fn map(sheet: &Sheet) -> &BTreeMap<Self::Id, Self>;
    fn map_mut(sheet: &mut Sheet) -> &mut BTreeMap<Self::Id, Self>;
    fn id(&self) -> Self::Id;
    fn key(id: Self::Id) -> SchematicKey;
    fn wrap(value: OnSheet<Self>) -> SchematicValue;
    fn unwrap(value: SchematicValue) -> Result<OnSheet<Self>, Refusal>;

    /// The changes from `was` to `now`, which differ. Kinds without
    /// registers replace the whole value.
    fn changes(id: Self::Id, was: (&SheetId, &Self), now: (&SheetId, &Self), out: Out<'_>) {
        let _ = was;
        out(Change::Replace(
            Self::key(id),
            Self::wrap(OnSheet {
                sheet: now.0.clone(),
                item: now.1.clone(),
            }),
        ));
    }

    /// Write one register of an object on `sheet`, returning its previous
    /// value. The sheet half of a placement is handled by the caller.
    fn write(&mut self, sheet: &SheetId, reg: SchematicReg) -> Result<SchematicReg, Refusal> {
        let _ = (sheet, reg);
        Err(Refusal::WrongRegister)
    }
}

macro_rules! item_basics {
    ($variant:ident, $id:ty, $field:ident) => {
        type Id = $id;
        fn map(sheet: &Sheet) -> &BTreeMap<$id, Self> {
            &sheet.$field
        }
        fn map_mut(sheet: &mut Sheet) -> &mut BTreeMap<$id, Self> {
            &mut sheet.$field
        }
        fn id(&self) -> $id {
            self.id
        }
        fn key(id: $id) -> SchematicKey {
            SchematicKey::$variant(id)
        }
        fn wrap(value: OnSheet<Self>) -> SchematicValue {
            SchematicValue::$variant(value)
        }
        fn unwrap(value: SchematicValue) -> Result<OnSheet<Self>, Refusal> {
            match value {
                SchematicValue::$variant(value) => Ok(value),
                _ => Err(Refusal::WrongValue),
            }
        }
    };
}

impl Item for SymbolInstance {
    item_basics!(Symbol, SymbolId, symbols);

    fn changes(id: SymbolId, was: (&SheetId, &Self), now: (&SheetId, &Self), out: Out<'_>) {
        let key = SchematicKey::Symbol(id);
        let (was_sheet, was) = was;
        let (sheet, now) = now;
        // Exhaustive, so a new core field fails to compile until it has a register.
        let SymbolInstance {
            id: _,
            part_id,
            library_id,
            reference,
            value,
            position,
            rotation,
            mirror,
            fields,
            footprint_ref,
            pins,
            pin_order,
            body,
        } = now;
        if was_sheet != sheet
            || was.position != *position
            || was.rotation != *rotation
            || was.mirror != *mirror
        {
            out(Change::Set(
                key.clone(),
                SchematicReg::SymbolPlacement(SymbolPlacement {
                    sheet: sheet.clone(),
                    position: *position,
                    rotation: *rotation,
                    mirror: *mirror,
                }),
            ));
        }
        if was.reference != *reference {
            out(Change::Set(
                key.clone(),
                SchematicReg::SymbolReference(reference.clone()),
            ));
        }
        if was.value != *value {
            out(Change::Set(
                key.clone(),
                SchematicReg::SymbolValue(value.clone()),
            ));
        }
        if was.footprint_ref != *footprint_ref {
            out(Change::Set(
                key.clone(),
                SchematicReg::SymbolFootprint(footprint_ref.clone()),
            ));
        }
        if was.part_id != *part_id
            || was.library_id != *library_id
            || was.pins != *pins
            || was.pin_order != *pin_order
            || was.body != *body
        {
            out(Change::Set(
                key.clone(),
                SchematicReg::SymbolDefinition(SymbolDefinition {
                    part_id: *part_id,
                    library_id: library_id.clone(),
                    pins: pins.clone(),
                    pin_order: pin_order.clone(),
                    body: *body,
                }),
            ));
        }
        diff_entries(
            &was.fields,
            fields,
            &key,
            |key, value| {
                SchematicReg::SymbolField(Entry {
                    key: key.to_owned(),
                    value: value.map(str::to_owned),
                })
            },
            out,
        );
    }

    fn write(&mut self, sheet: &SheetId, reg: SchematicReg) -> Result<SchematicReg, Refusal> {
        Ok(match reg {
            SchematicReg::SymbolPlacement(next) => {
                let previous = SymbolPlacement {
                    sheet: sheet.clone(),
                    position: replace(&mut self.position, next.position),
                    rotation: replace(&mut self.rotation, next.rotation),
                    mirror: replace(&mut self.mirror, next.mirror),
                };
                SchematicReg::SymbolPlacement(previous)
            }
            SchematicReg::SymbolReference(next) => {
                SchematicReg::SymbolReference(replace(&mut self.reference, next))
            }
            SchematicReg::SymbolValue(next) => {
                SchematicReg::SymbolValue(replace(&mut self.value, next))
            }
            SchematicReg::SymbolFootprint(next) => {
                SchematicReg::SymbolFootprint(replace(&mut self.footprint_ref, next))
            }
            SchematicReg::SymbolDefinition(next) => {
                SchematicReg::SymbolDefinition(SymbolDefinition {
                    part_id: replace(&mut self.part_id, next.part_id),
                    library_id: replace(&mut self.library_id, next.library_id),
                    pins: replace(&mut self.pins, next.pins),
                    pin_order: replace(&mut self.pin_order, next.pin_order),
                    body: replace(&mut self.body, next.body),
                })
            }
            SchematicReg::SymbolField(entry) => {
                SchematicReg::SymbolField(write_entry(&mut self.fields, entry))
            }
            _ => return Err(Refusal::WrongRegister),
        })
    }
}

impl Item for WirePath {
    item_basics!(WirePath, WirePathId, wire_paths);

    fn changes(id: WirePathId, was: (&SheetId, &Self), now: (&SheetId, &Self), out: Out<'_>) {
        let key = SchematicKey::WirePath(id);
        let (was_sheet, was) = was;
        let (sheet, now) = now;
        let WirePath {
            id: _,
            logical_net,
            edges,
            edge_order,
        } = now;
        if was_sheet != sheet || was.edges != *edges || was.edge_order != *edge_order {
            out(Change::Set(
                key.clone(),
                SchematicReg::WireGeometry(WireGeometry {
                    sheet: sheet.clone(),
                    edges: edges.clone(),
                    edge_order: edge_order.clone(),
                }),
            ));
        }
        if was.logical_net != *logical_net {
            out(Change::Set(key, SchematicReg::WireNet(*logical_net)));
        }
    }

    fn write(&mut self, sheet: &SheetId, reg: SchematicReg) -> Result<SchematicReg, Refusal> {
        Ok(match reg {
            SchematicReg::WireGeometry(next) => SchematicReg::WireGeometry(WireGeometry {
                sheet: sheet.clone(),
                edges: replace(&mut self.edges, next.edges),
                edge_order: replace(&mut self.edge_order, next.edge_order),
            }),
            SchematicReg::WireNet(next) => {
                SchematicReg::WireNet(replace(&mut self.logical_net, next))
            }
            _ => return Err(Refusal::WrongRegister),
        })
    }
}

impl Item for NetLabel {
    item_basics!(Label, LabelId, labels);

    fn changes(id: LabelId, was: (&SheetId, &Self), now: (&SheetId, &Self), out: Out<'_>) {
        let key = SchematicKey::Label(id);
        let (was_sheet, was) = was;
        let (sheet, now) = now;
        let NetLabel {
            kicad_global_scope,
            text_height_nm,
            id: _,
            name,
            kind,
            shape,
            position,
            orientation,
        } = now;
        if was_sheet != sheet || was.position != *position || was.orientation != *orientation {
            out(Change::Set(
                key.clone(),
                SchematicReg::LabelPlacement(OrientedPlacement {
                    sheet: sheet.clone(),
                    position: *position,
                    orientation: *orientation,
                }),
            ));
        }
        if was.name != *name || was.kind != *kind {
            out(Change::Set(
                key.clone(),
                SchematicReg::LabelText(LabelText {
                    name: name.clone(),
                    kind: *kind,
                }),
            ));
        }
        if was.shape != *shape {
            out(Change::Set(key.clone(), SchematicReg::LabelShape(*shape)));
        }
        if was.kicad_global_scope != *kicad_global_scope {
            out(Change::Set(
                key.clone(),
                SchematicReg::LabelKicadGlobalScope(*kicad_global_scope),
            ));
        }
        if was.text_height_nm != *text_height_nm {
            out(Change::Set(
                key,
                SchematicReg::LabelTextHeight(*text_height_nm),
            ));
        }
    }

    fn write(&mut self, sheet: &SheetId, reg: SchematicReg) -> Result<SchematicReg, Refusal> {
        Ok(match reg {
            SchematicReg::LabelPlacement(next) => SchematicReg::LabelPlacement(OrientedPlacement {
                sheet: sheet.clone(),
                position: replace(&mut self.position, next.position),
                orientation: replace(&mut self.orientation, next.orientation),
            }),
            SchematicReg::LabelText(next) => SchematicReg::LabelText(LabelText {
                name: replace(&mut self.name, next.name),
                kind: replace(&mut self.kind, next.kind),
            }),
            SchematicReg::LabelShape(next) => {
                SchematicReg::LabelShape(replace(&mut self.shape, next))
            }
            SchematicReg::LabelKicadGlobalScope(next) => {
                SchematicReg::LabelKicadGlobalScope(replace(&mut self.kicad_global_scope, next))
            }
            SchematicReg::LabelTextHeight(next) => {
                SchematicReg::LabelTextHeight(replace(&mut self.text_height_nm, next))
            }
            _ => return Err(Refusal::WrongRegister),
        })
    }
}

impl Item for PowerPort {
    item_basics!(PowerPort, PowerPortId, power_ports);

    fn changes(id: PowerPortId, was: (&SheetId, &Self), now: (&SheetId, &Self), out: Out<'_>) {
        let key = SchematicKey::PowerPort(id);
        let (was_sheet, was) = was;
        let (sheet, now) = now;
        let PowerPort {
            id: _,
            name,
            position,
        } = now;
        if was_sheet != sheet || was.position != *position {
            out(Change::Set(
                key.clone(),
                SchematicReg::PowerPortPlacement(PointPlacement {
                    sheet: sheet.clone(),
                    position: *position,
                }),
            ));
        }
        if was.name != *name {
            out(Change::Set(key, SchematicReg::PowerPortName(name.clone())));
        }
    }

    fn write(&mut self, sheet: &SheetId, reg: SchematicReg) -> Result<SchematicReg, Refusal> {
        Ok(match reg {
            SchematicReg::PowerPortPlacement(next) => {
                SchematicReg::PowerPortPlacement(PointPlacement {
                    sheet: sheet.clone(),
                    position: replace(&mut self.position, next.position),
                })
            }
            SchematicReg::PowerPortName(next) => {
                SchematicReg::PowerPortName(replace(&mut self.name, next))
            }
            _ => return Err(Refusal::WrongRegister),
        })
    }
}

impl Item for TextItem {
    item_basics!(Text, TextId, text_items);

    fn changes(id: TextId, was: (&SheetId, &Self), now: (&SheetId, &Self), out: Out<'_>) {
        let key = SchematicKey::Text(id);
        let (was_sheet, was) = was;
        let (sheet, now) = now;
        let TextItem {
            id: _,
            text,
            position,
            rotation,
            layout,
        } = now;
        if was_sheet != sheet
            || was.position != *position
            || was.rotation != *rotation
            || was.layout != *layout
        {
            out(Change::Set(
                key.clone(),
                SchematicReg::TextPlacement(TextPlacement {
                    sheet: sheet.clone(),
                    position: *position,
                    rotation: *rotation,
                    layout: *layout,
                }),
            ));
        }
        if was.text != *text {
            out(Change::Set(key, SchematicReg::TextBody(text.clone())));
        }
    }

    fn write(&mut self, sheet: &SheetId, reg: SchematicReg) -> Result<SchematicReg, Refusal> {
        Ok(match reg {
            SchematicReg::TextPlacement(next) => SchematicReg::TextPlacement(TextPlacement {
                sheet: sheet.clone(),
                position: replace(&mut self.position, next.position),
                rotation: replace(&mut self.rotation, next.rotation),
                layout: replace(&mut self.layout, next.layout),
            }),
            SchematicReg::TextBody(next) => SchematicReg::TextBody(replace(&mut self.text, next)),
            _ => return Err(Refusal::WrongRegister),
        })
    }
}

impl Item for SheetSymbol {
    item_basics!(SheetSymbol, SheetSymbolId, sheet_symbols);

    fn changes(id: SheetSymbolId, was: (&SheetId, &Self), now: (&SheetId, &Self), out: Out<'_>) {
        let key = SchematicKey::SheetSymbol(id);
        let (was_sheet, was) = was;
        let (sheet, now) = now;
        let SheetSymbol {
            id: _,
            child,
            position,
            body,
            pins,
            pin_order,
        } = now;
        if was_sheet != sheet || was.position != *position {
            out(Change::Set(
                key.clone(),
                SchematicReg::SheetSymbolPlacement(PointPlacement {
                    sheet: sheet.clone(),
                    position: *position,
                }),
            ));
        }
        if was.child != *child {
            out(Change::Set(
                key.clone(),
                SchematicReg::SheetSymbolChild(child.clone()),
            ));
        }
        if was.body != *body {
            out(Change::Set(
                key.clone(),
                SchematicReg::SheetSymbolBody(*body),
            ));
        }
        if was.pins != *pins || was.pin_order != *pin_order {
            out(Change::Set(
                key,
                SchematicReg::SheetSymbolPins(SheetSymbolPins {
                    pins: pins.clone(),
                    pin_order: pin_order.clone(),
                }),
            ));
        }
    }

    fn write(&mut self, sheet: &SheetId, reg: SchematicReg) -> Result<SchematicReg, Refusal> {
        Ok(match reg {
            SchematicReg::SheetSymbolPlacement(next) => {
                SchematicReg::SheetSymbolPlacement(PointPlacement {
                    sheet: sheet.clone(),
                    position: replace(&mut self.position, next.position),
                })
            }
            SchematicReg::SheetSymbolChild(next) => {
                SchematicReg::SheetSymbolChild(replace(&mut self.child, next))
            }
            SchematicReg::SheetSymbolBody(next) => {
                SchematicReg::SheetSymbolBody(replace(&mut self.body, next))
            }
            SchematicReg::SheetSymbolPins(next) => SchematicReg::SheetSymbolPins(SheetSymbolPins {
                pins: replace(&mut self.pins, next.pins),
                pin_order: replace(&mut self.pin_order, next.pin_order),
            }),
            _ => return Err(Refusal::WrongRegister),
        })
    }
}

impl Item for HierarchicalPort {
    item_basics!(HierarchicalPort, HierarchicalPortId, hierarchical_ports);

    fn changes(
        id: HierarchicalPortId,
        was: (&SheetId, &Self),
        now: (&SheetId, &Self),
        out: Out<'_>,
    ) {
        let key = SchematicKey::HierarchicalPort(id);
        let (was_sheet, was) = was;
        let (sheet, now) = now;
        let HierarchicalPort {
            id: _,
            name,
            direction,
            position,
            orientation,
        } = now;
        if was_sheet != sheet || was.position != *position || was.orientation != *orientation {
            out(Change::Set(
                key.clone(),
                SchematicReg::PortPlacement(OrientedPlacement {
                    sheet: sheet.clone(),
                    position: *position,
                    orientation: *orientation,
                }),
            ));
        }
        if was.name != *name || was.direction != *direction {
            out(Change::Set(
                key,
                SchematicReg::PortName(PortName {
                    name: name.clone(),
                    direction: *direction,
                }),
            ));
        }
    }

    fn write(&mut self, sheet: &SheetId, reg: SchematicReg) -> Result<SchematicReg, Refusal> {
        Ok(match reg {
            SchematicReg::PortPlacement(next) => SchematicReg::PortPlacement(OrientedPlacement {
                sheet: sheet.clone(),
                position: replace(&mut self.position, next.position),
                orientation: replace(&mut self.orientation, next.orientation),
            }),
            SchematicReg::PortName(next) => SchematicReg::PortName(PortName {
                name: replace(&mut self.name, next.name),
                direction: replace(&mut self.direction, next.direction),
            }),
            _ => return Err(Refusal::WrongRegister),
        })
    }
}

impl Item for BusPath {
    item_basics!(BusPath, BusPathId, bus_paths);

    fn changes(id: BusPathId, was: (&SheetId, &Self), now: (&SheetId, &Self), out: Out<'_>) {
        let key = SchematicKey::BusPath(id);
        let (was_sheet, was) = was;
        let (sheet, now) = now;
        let BusPath {
            id: _,
            name,
            edges,
            edge_order,
        } = now;
        if was_sheet != sheet || was.edges != *edges || was.edge_order != *edge_order {
            out(Change::Set(
                key.clone(),
                SchematicReg::BusGeometry(BusGeometry {
                    sheet: sheet.clone(),
                    edges: edges.clone(),
                    edge_order: edge_order.clone(),
                }),
            ));
        }
        if was.name != *name {
            out(Change::Set(key, SchematicReg::BusName(name.clone())));
        }
    }

    fn write(&mut self, sheet: &SheetId, reg: SchematicReg) -> Result<SchematicReg, Refusal> {
        Ok(match reg {
            SchematicReg::BusGeometry(next) => SchematicReg::BusGeometry(BusGeometry {
                sheet: sheet.clone(),
                edges: replace(&mut self.edges, next.edges),
                edge_order: replace(&mut self.edge_order, next.edge_order),
            }),
            SchematicReg::BusName(next) => SchematicReg::BusName(replace(&mut self.name, next)),
            _ => return Err(Refusal::WrongRegister),
        })
    }
}

impl Item for TopologyNode {
    item_basics!(Node, NodeId, nodes);
}

impl Item for NoConnect {
    item_basics!(NoConnect, NoConnectId, no_connects);
}

impl Item for Bus {
    item_basics!(Bus, BusId, buses);
}

impl Item for BusEntry {
    item_basics!(BusEntry, BusEntryId, bus_entries);
}

impl Item for SheetArtwork {
    item_basics!(Artwork, ArtworkId, artwork);
}

fn write_entry(map: &mut BTreeMap<String, String>, entry: Entry) -> Entry {
    let previous = match entry.value {
        Some(value) => map.insert(entry.key.clone(), value),
        None => map.remove(&entry.key),
    };
    Entry {
        key: entry.key,
        value: previous,
    }
}

/// The sheet holding object `id` of kind `T`.
fn locate<T: Item>(doc: &CoreDocument, id: T::Id) -> Option<&SheetId> {
    doc.sheets
        .iter()
        .find_map(|(sheet_id, sheet)| T::map(sheet).contains_key(&id).then_some(sheet_id))
}

fn put_item<T: Item>(
    doc: &mut CoreDocument,
    id: T::Id,
    value: SchematicValue,
) -> Result<Option<SchematicValue>, Refusal> {
    let OnSheet { sheet, item } = T::unwrap(value)?;
    if item.id() != id {
        return Err(Refusal::IdMismatch);
    }
    if !doc.sheets.contains_key(&sheet) {
        return Err(Refusal::MissingSheet);
    }
    let previous = match locate::<T>(doc, id).cloned() {
        Some(current) => {
            let old = T::map_mut(doc.sheets.get_mut(&current).expect("located sheet"))
                .remove(&id)
                .expect("located object");
            Some(T::wrap(OnSheet {
                sheet: current,
                item: old,
            }))
        }
        None => None,
    };
    T::map_mut(doc.sheets.get_mut(&sheet).expect("checked sheet")).insert(id, item);
    Ok(previous)
}

fn set_item<T: Item>(
    doc: &mut CoreDocument,
    id: T::Id,
    reg: SchematicReg,
) -> Result<SchematicReg, Refusal> {
    let current = locate::<T>(doc, id).ok_or(Refusal::Missing)?.clone();
    let target = reg.sheet().filter(|target| **target != current).cloned();
    if target
        .as_ref()
        .is_some_and(|target| !doc.sheets.contains_key(target))
    {
        return Err(Refusal::MissingSheet);
    }
    let map = T::map_mut(doc.sheets.get_mut(&current).expect("located sheet"));
    let Some(target) = target else {
        return map
            .get_mut(&id)
            .expect("located object")
            .write(&current, reg);
    };
    let mut item = map.remove(&id).expect("located object");
    match item.write(&current, reg) {
        Ok(previous) => {
            T::map_mut(doc.sheets.get_mut(&target).expect("checked sheet")).insert(id, item);
            Ok(previous)
        }
        Err(refusal) => {
            map.insert(id, item);
            Err(refusal)
        }
    }
}

fn delete_item<T: Item>(doc: &mut CoreDocument, id: T::Id) -> Result<SchematicValue, Refusal> {
    let current = locate::<T>(doc, id).ok_or(Refusal::Missing)?.clone();
    let item = T::map_mut(doc.sheets.get_mut(&current).expect("located sheet"))
        .remove(&id)
        .expect("located object");
    Ok(T::wrap(OnSheet {
        sheet: current,
        item,
    }))
}

/// Diff one per-sheet kind across every sheet. An object found on a
/// different sheet in `after` is a move, never a delete and a create.
fn diff_items<T: Item>(before: &CoreDocument, after: &CoreDocument, out: Out<'_>) {
    let empty = BTreeMap::new();
    let mut added: BTreeMap<T::Id, (&SheetId, &T)> = BTreeMap::new();
    let mut removed: BTreeMap<T::Id, (&SheetId, &T)> = BTreeMap::new();
    // Every sheet id in either document, each once.
    let sheets = before.sheets.keys().chain(
        after
            .sheets
            .keys()
            .filter(|sheet| !before.sheets.contains_key(*sheet)),
    );
    for sheet in sheets {
        let was = before.sheets.get(sheet).map_or(&empty, T::map);
        let now = after.sheets.get(sheet).map_or(&empty, T::map);
        merge_maps(was, now, |pair| match pair {
            Pair::Changed(id, was, now) => T::changes(*id, (sheet, was), (sheet, now), out),
            Pair::Added(id, now) => {
                added.insert(*id, (sheet, now));
            }
            Pair::Removed(id, was) => {
                removed.insert(*id, (sheet, was));
            }
        });
    }
    for (id, now) in added {
        match removed.remove(&id) {
            Some(was) => T::changes(id, was, now, out),
            None => out(Change::Create(
                T::key(id),
                T::wrap(OnSheet {
                    sheet: now.0.clone(),
                    item: now.1.clone(),
                }),
            )),
        }
    }
    for id in removed.into_keys() {
        out(Change::Delete(T::key(id)));
    }
}

fn props(sheet: &Sheet) -> SheetProps {
    SheetProps {
        name: sheet.name.clone(),
        path: sheet.path.clone(),
        page_size: sheet.page_size,
        grid: sheet.grid,
        title_block: sheet.title_block.clone(),
        order: None,
    }
}

/// Values no replica can hold: a grid that cannot snap (spacing 0 panics in
/// `Grid::snap`; its serde form skips `Grid::new`'s check) and a page size
/// that JSON cannot carry.
fn admit_grid(grid: Grid) -> Result<(), Refusal> {
    if grid.spacing() <= 0 {
        return Err(Refusal::InvalidValue);
    }
    Ok(())
}

fn admit_page_size(size: Size) -> Result<(), Refusal> {
    if !size.width.is_finite() || !size.height.is_finite() {
        return Err(Refusal::InvalidValue);
    }
    Ok(())
}

/// Keep `sheet_order` listing every sheet exactly once: drop ids of missing
/// sheets and repeats, then append unlisted sheets in id order. A valid order
/// is unchanged, so this costs nothing on the single-writer path; under
/// last-writer-wins it is what keeps two concurrent sheet adds valid.
fn normalize_sheet_order(doc: &mut CoreDocument) {
    let mut listed = std::collections::BTreeSet::new();
    let sheets = &doc.sheets;
    doc.sheet_order
        .retain(|id| sheets.contains_key(id) && listed.insert(id.clone()));
    for id in sheets.keys() {
        if !listed.contains(id) {
            doc.sheet_order.push(id.clone());
        }
    }
}

/// The order applying sheet creates and deletes alone leaves: `order`
/// without the sheets that are gone, then the new ones in id order.
fn implied_sheet_order(order: &[SheetId], sheets: &BTreeMap<SheetId, Sheet>) -> Vec<SheetId> {
    let mut listed = std::collections::BTreeSet::new();
    let mut implied: Vec<SheetId> = order
        .iter()
        .filter(|id| sheets.contains_key(*id) && listed.insert((*id).clone()))
        .cloned()
        .collect();
    implied.extend(sheets.keys().filter(|id| !listed.contains(*id)).cloned());
    implied
}

fn diff_sheet(id: &SheetId, was: &Sheet, now: &Sheet, out: Out<'_>) {
    let key = SchematicKey::Sheet(id.clone());
    // Exhaustive, so a new core sheet field fails to compile until it is
    // a register, an object map or declared derived.
    let Sheet {
        id: _,
        name: _,
        path: _,
        page_size: _,
        grid: _,
        title_block: _,
        symbols: _,
        nodes: _,
        wire_paths: _,
        labels: _,
        power_ports: _,
        no_connects: _,
        text_items: _,
        buses: _,
        markers: _,
        sheet_symbols: _,
        hierarchical_ports: _,
        bus_paths: _,
        bus_entries: _,
        artwork: _,
    } = now;
    if was.name != now.name {
        out(Change::Set(
            key.clone(),
            SchematicReg::SheetName(now.name.clone()),
        ));
    }
    if was.path != now.path {
        out(Change::Set(
            key.clone(),
            SchematicReg::SheetPath(now.path.clone()),
        ));
    }
    if was.page_size != now.page_size {
        out(Change::Set(
            key.clone(),
            SchematicReg::SheetPageSize(now.page_size),
        ));
    }
    if was.grid != now.grid {
        out(Change::Set(key.clone(), SchematicReg::SheetGrid(now.grid)));
    }
    diff_entries(
        &was.title_block,
        &now.title_block,
        &key,
        |key, value| {
            SchematicReg::TitleBlock(Entry {
                key: key.to_owned(),
                value: value.map(str::to_owned),
            })
        },
        out,
    );
}

/// Does the sheet hold any replicated object? Markers are derived.
fn sheet_is_empty(sheet: &Sheet) -> bool {
    let Sheet {
        id: _,
        name: _,
        path: _,
        page_size: _,
        grid: _,
        title_block: _,
        symbols,
        nodes,
        wire_paths,
        labels,
        power_ports,
        no_connects,
        text_items,
        buses,
        markers: _,
        sheet_symbols,
        hierarchical_ports,
        bus_paths,
        bus_entries,
        artwork,
    } = sheet;
    symbols.is_empty()
        && nodes.is_empty()
        && wire_paths.is_empty()
        && labels.is_empty()
        && power_ports.is_empty()
        && no_connects.is_empty()
        && text_items.is_empty()
        && buses.is_empty()
        && sheet_symbols.is_empty()
        && hierarchical_ports.is_empty()
        && bus_paths.is_empty()
        && bus_entries.is_empty()
        && artwork.is_empty()
}

impl Document for CoreDocument {
    const KIND: DocKind = DocKind::Schematic;
    type Key = SchematicKey;
    type Value = SchematicValue;
    type Reg = SchematicReg;

    fn changes(before: &Self, after: &Self, out: Out<'_>) {
        // Exhaustive, so a new core field fails to compile until it is diffed.
        let CoreDocument {
            sheets,
            sheet_order,
            logical_nets,
            embedded_symbols,
        } = after;
        // Sheets first, so their contents have somewhere to go.
        // Only the sheets' own fields are compared here; their contents are
        // walked once, per kind, below.
        let mut deleted_sheets = Vec::new();
        for (id, was) in &before.sheets {
            match sheets.get(id) {
                Some(now) => diff_sheet(id, was, now, out),
                None => deleted_sheets.push(id),
            }
        }
        for (id, now) in sheets {
            if !before.sheets.contains_key(id) {
                out(Change::Create(
                    SchematicKey::Sheet(id.clone()),
                    SchematicValue::Sheet(props(now)),
                ));
            }
        }
        // Creating and deleting sheets already keeps the order's membership
        // (`normalize_sheet_order`); write the order only where it differs
        // from what that leaves.
        if *sheet_order != implied_sheet_order(&before.sheet_order, sheets) {
            out(Change::Set(
                SchematicKey::Document,
                SchematicReg::SheetOrder(sheet_order.clone()),
            ));
        }
        diff_whole(
            &before.logical_nets,
            logical_nets,
            |id| SchematicKey::Net(*id),
            |net| SchematicValue::Net(net.clone()),
            out,
        );
        diff_whole(
            &before.embedded_symbols,
            embedded_symbols,
            |id| SchematicKey::EmbeddedSymbol(id.clone()),
            |text| SchematicValue::EmbeddedSymbol(text.clone()),
            out,
        );
        diff_items::<SymbolInstance>(before, after, out);
        diff_items::<TopologyNode>(before, after, out);
        diff_items::<WirePath>(before, after, out);
        diff_items::<NetLabel>(before, after, out);
        diff_items::<PowerPort>(before, after, out);
        diff_items::<NoConnect>(before, after, out);
        diff_items::<TextItem>(before, after, out);
        diff_items::<Bus>(before, after, out);
        diff_items::<SheetSymbol>(before, after, out);
        diff_items::<HierarchicalPort>(before, after, out);
        diff_items::<BusPath>(before, after, out);
        diff_items::<BusEntry>(before, after, out);
        diff_items::<SheetArtwork>(before, after, out);
        // Sheets last, once their contents have gone.
        for id in deleted_sheets {
            out(Change::Delete(SchematicKey::Sheet(id.clone())));
        }
    }

    fn admit_value(value: &SchematicValue) -> Result<(), Refusal> {
        match value {
            SchematicValue::Sheet(props) => {
                admit_grid(props.grid)?;
                admit_page_size(props.page_size)
            }
            _ => Ok(()),
        }
    }

    fn admit_reg(reg: &SchematicReg) -> Result<(), Refusal> {
        match reg {
            SchematicReg::SheetGrid(grid) => admit_grid(*grid),
            SchematicReg::SheetPageSize(size) => admit_page_size(*size),
            _ => Ok(()),
        }
    }

    /// Embedded symbol sources are keyed by library id: two people placing
    /// `Device:R` add the same object. Nodes and wire paths too: a free
    /// node's id comes from its sheet and position, a naming stub's from its
    /// pin (the WirePath id is v5 of the stub segment id, and the segment id
    /// comes from the pin), a rerouted path's from its net and pins (a random
    /// id never meets another), so two people ending a wire at one point, or
    /// naming one bare pin, add the same object, and neither's edit is
    /// refused for it. The second create replaces the first (`applied.overlaps`
    /// lists it; the pipeline does not tell the author). WirePath values can
    /// differ (`logical_net`, route), so the last writer's net and route win.
    /// Sheet ids are not content: two new sheets with one id stay a
    /// collision.
    fn content_addressed(key: &SchematicKey) -> bool {
        matches!(
            key,
            SchematicKey::EmbeddedSymbol(_) | SchematicKey::Node(_) | SchematicKey::WirePath(_)
        )
    }

    fn reg_slot(reg: &SchematicReg) -> RegSlot<'_> {
        match reg {
            SchematicReg::SheetOrder(_) => RegSlot::whole("sheet_order"),
            SchematicReg::SheetName(_) => RegSlot::whole("sheet_name"),
            SchematicReg::SheetPath(_) => RegSlot::whole("sheet_path"),
            SchematicReg::SheetPageSize(_) => RegSlot::whole("sheet_page_size"),
            SchematicReg::SheetGrid(_) => RegSlot::whole("sheet_grid"),
            SchematicReg::TitleBlock(entry) => RegSlot::entry("title_block", &entry.key),
            SchematicReg::SymbolPlacement(_) => RegSlot::whole("symbol_placement"),
            SchematicReg::SymbolReference(_) => RegSlot::whole("symbol_reference"),
            SchematicReg::SymbolValue(_) => RegSlot::whole("symbol_value"),
            SchematicReg::SymbolFootprint(_) => RegSlot::whole("symbol_footprint"),
            SchematicReg::SymbolDefinition(_) => RegSlot::whole("symbol_definition"),
            SchematicReg::SymbolField(entry) => RegSlot::entry("symbol_field", &entry.key),
            SchematicReg::WireGeometry(_) => RegSlot::whole("wire_geometry"),
            SchematicReg::WireNet(_) => RegSlot::whole("wire_net"),
            SchematicReg::LabelPlacement(_) => RegSlot::whole("label_placement"),
            SchematicReg::LabelText(_) => RegSlot::whole("label_text"),
            SchematicReg::LabelShape(_) => RegSlot::whole("label_shape"),
            SchematicReg::LabelTextHeight(_) => RegSlot::whole("label_text_height"),
            SchematicReg::LabelKicadGlobalScope(_) => RegSlot::whole("label_kicad_global_scope"),
            SchematicReg::PowerPortPlacement(_) => RegSlot::whole("power_port_placement"),
            SchematicReg::PowerPortName(_) => RegSlot::whole("power_port_name"),
            SchematicReg::TextPlacement(_) => RegSlot::whole("text_placement"),
            SchematicReg::TextBody(_) => RegSlot::whole("text_body"),
            SchematicReg::SheetSymbolPlacement(_) => RegSlot::whole("sheet_symbol_placement"),
            SchematicReg::SheetSymbolChild(_) => RegSlot::whole("sheet_symbol_child"),
            SchematicReg::SheetSymbolBody(_) => RegSlot::whole("sheet_symbol_body"),
            SchematicReg::SheetSymbolPins(_) => RegSlot::whole("sheet_symbol_pins"),
            SchematicReg::PortPlacement(_) => RegSlot::whole("port_placement"),
            SchematicReg::PortName(_) => RegSlot::whole("port_name"),
            SchematicReg::BusGeometry(_) => RegSlot::whole("bus_geometry"),
            SchematicReg::BusName(_) => RegSlot::whole("bus_name"),
        }
    }

    /// Every other object is placed on a sheet: creating one must come
    /// before anything moves onto it, and deleting one after everything has
    /// moved off.
    fn container(key: &SchematicKey) -> bool {
        matches!(key, SchematicKey::Sheet(_))
    }

    fn contains(&self, key: &SchematicKey) -> bool {
        match key {
            SchematicKey::Document => true,
            SchematicKey::Sheet(id) => self.sheets.contains_key(id),
            SchematicKey::Net(id) => self.logical_nets.contains_key(id),
            SchematicKey::EmbeddedSymbol(id) => self.embedded_symbols.contains_key(id),
            SchematicKey::Symbol(id) => locate::<SymbolInstance>(self, *id).is_some(),
            SchematicKey::Node(id) => locate::<TopologyNode>(self, *id).is_some(),
            SchematicKey::WirePath(id) => locate::<WirePath>(self, *id).is_some(),
            SchematicKey::Label(id) => locate::<NetLabel>(self, *id).is_some(),
            SchematicKey::PowerPort(id) => locate::<PowerPort>(self, *id).is_some(),
            SchematicKey::NoConnect(id) => locate::<NoConnect>(self, *id).is_some(),
            SchematicKey::Text(id) => locate::<TextItem>(self, *id).is_some(),
            SchematicKey::Bus(id) => locate::<Bus>(self, *id).is_some(),
            SchematicKey::SheetSymbol(id) => locate::<SheetSymbol>(self, *id).is_some(),
            SchematicKey::HierarchicalPort(id) => locate::<HierarchicalPort>(self, *id).is_some(),
            SchematicKey::BusPath(id) => locate::<BusPath>(self, *id).is_some(),
            SchematicKey::BusEntry(id) => locate::<BusEntry>(self, *id).is_some(),
            SchematicKey::Artwork(id) => locate::<SheetArtwork>(self, *id).is_some(),
        }
    }

    fn put(
        &mut self,
        key: &SchematicKey,
        value: SchematicValue,
    ) -> Result<Option<SchematicValue>, Refusal> {
        match (key, value) {
            (SchematicKey::Document, _) => Err(Refusal::Singleton),
            (SchematicKey::Sheet(id), SchematicValue::Sheet(next)) => {
                let SheetProps {
                    name,
                    path,
                    page_size,
                    grid,
                    title_block,
                    order,
                } = next;
                Ok(match self.sheets.get_mut(id) {
                    Some(sheet) => Some(SchematicValue::Sheet(SheetProps {
                        name: replace(&mut sheet.name, name),
                        path: replace(&mut sheet.path, path),
                        page_size: replace(&mut sheet.page_size, page_size),
                        grid: replace(&mut sheet.grid, grid),
                        title_block: replace(&mut sheet.title_block, title_block),
                        order: None,
                    })),
                    None => {
                        let mut sheet = Sheet::empty(id.clone(), name, path);
                        sheet.page_size = page_size;
                        sheet.grid = grid;
                        sheet.title_block = title_block;
                        self.sheets.insert(id.clone(), sheet);
                        if let Some(at) = order.filter(|_| !self.sheet_order.contains(id)) {
                            let at = (at as usize).min(self.sheet_order.len());
                            self.sheet_order.insert(at, id.clone());
                        }
                        normalize_sheet_order(self);
                        None
                    }
                })
            }
            (SchematicKey::Net(id), SchematicValue::Net(net)) => {
                if net.id != *id {
                    return Err(Refusal::IdMismatch);
                }
                Ok(self.logical_nets.insert(*id, net).map(SchematicValue::Net))
            }
            (SchematicKey::EmbeddedSymbol(id), SchematicValue::EmbeddedSymbol(text)) => Ok(self
                .embedded_symbols
                .insert(id.clone(), text)
                .map(SchematicValue::EmbeddedSymbol)),
            (SchematicKey::Symbol(id), value) => put_item::<SymbolInstance>(self, *id, value),
            (SchematicKey::Node(id), value) => put_item::<TopologyNode>(self, *id, value),
            (SchematicKey::WirePath(id), value) => put_item::<WirePath>(self, *id, value),
            (SchematicKey::Label(id), value) => put_item::<NetLabel>(self, *id, value),
            (SchematicKey::PowerPort(id), value) => put_item::<PowerPort>(self, *id, value),
            (SchematicKey::NoConnect(id), value) => put_item::<NoConnect>(self, *id, value),
            (SchematicKey::Text(id), value) => put_item::<TextItem>(self, *id, value),
            (SchematicKey::Bus(id), value) => put_item::<Bus>(self, *id, value),
            (SchematicKey::SheetSymbol(id), value) => put_item::<SheetSymbol>(self, *id, value),
            (SchematicKey::HierarchicalPort(id), value) => {
                put_item::<HierarchicalPort>(self, *id, value)
            }
            (SchematicKey::BusPath(id), value) => put_item::<BusPath>(self, *id, value),
            (SchematicKey::BusEntry(id), value) => put_item::<BusEntry>(self, *id, value),
            (SchematicKey::Artwork(id), value) => put_item::<SheetArtwork>(self, *id, value),
            (
                SchematicKey::Sheet(_) | SchematicKey::Net(_) | SchematicKey::EmbeddedSymbol(_),
                _,
            ) => Err(Refusal::WrongValue),
        }
    }

    fn set(&mut self, key: &SchematicKey, reg: SchematicReg) -> Result<SchematicReg, Refusal> {
        match key {
            SchematicKey::Document => match reg {
                SchematicReg::SheetOrder(order) => {
                    let previous = replace(&mut self.sheet_order, order);
                    normalize_sheet_order(self);
                    Ok(SchematicReg::SheetOrder(previous))
                }
                _ => Err(Refusal::WrongRegister),
            },
            SchematicKey::Sheet(id) => {
                let sheet = self.sheets.get_mut(id).ok_or(Refusal::Missing)?;
                Ok(match reg {
                    SchematicReg::SheetName(next) => {
                        SchematicReg::SheetName(replace(&mut sheet.name, next))
                    }
                    SchematicReg::SheetPath(next) => {
                        SchematicReg::SheetPath(replace(&mut sheet.path, next))
                    }
                    SchematicReg::SheetPageSize(next) => {
                        SchematicReg::SheetPageSize(replace(&mut sheet.page_size, next))
                    }
                    SchematicReg::SheetGrid(next) => {
                        SchematicReg::SheetGrid(replace(&mut sheet.grid, next))
                    }
                    SchematicReg::TitleBlock(entry) => {
                        SchematicReg::TitleBlock(write_entry(&mut sheet.title_block, entry))
                    }
                    _ => return Err(Refusal::WrongRegister),
                })
            }
            SchematicKey::Net(_) | SchematicKey::EmbeddedSymbol(_) => Err(Refusal::WrongRegister),
            SchematicKey::Symbol(id) => set_item::<SymbolInstance>(self, *id, reg),
            SchematicKey::Node(id) => set_item::<TopologyNode>(self, *id, reg),
            SchematicKey::WirePath(id) => set_item::<WirePath>(self, *id, reg),
            SchematicKey::Label(id) => set_item::<NetLabel>(self, *id, reg),
            SchematicKey::PowerPort(id) => set_item::<PowerPort>(self, *id, reg),
            SchematicKey::NoConnect(id) => set_item::<NoConnect>(self, *id, reg),
            SchematicKey::Text(id) => set_item::<TextItem>(self, *id, reg),
            SchematicKey::Bus(id) => set_item::<Bus>(self, *id, reg),
            SchematicKey::SheetSymbol(id) => set_item::<SheetSymbol>(self, *id, reg),
            SchematicKey::HierarchicalPort(id) => set_item::<HierarchicalPort>(self, *id, reg),
            SchematicKey::BusPath(id) => set_item::<BusPath>(self, *id, reg),
            SchematicKey::BusEntry(id) => set_item::<BusEntry>(self, *id, reg),
            SchematicKey::Artwork(id) => set_item::<SheetArtwork>(self, *id, reg),
        }
    }

    fn delete(&mut self, key: &SchematicKey) -> Result<SchematicValue, Refusal> {
        match key {
            SchematicKey::Document => Err(Refusal::Singleton),
            SchematicKey::Sheet(id) => {
                let sheet = self.sheets.get(id).ok_or(Refusal::Missing)?;
                if !sheet_is_empty(sheet) {
                    return Err(Refusal::SheetNotEmpty);
                }
                let sheet = self.sheets.remove(id).expect("checked sheet");
                let order = self.sheet_order.iter().position(|listed| listed == id);
                normalize_sheet_order(self);
                Ok(SchematicValue::Sheet(SheetProps {
                    order: order.and_then(|at| u32::try_from(at).ok()),
                    ..props(&sheet)
                }))
            }
            SchematicKey::Net(id) => self
                .logical_nets
                .remove(id)
                .map(SchematicValue::Net)
                .ok_or(Refusal::Missing),
            SchematicKey::EmbeddedSymbol(id) => self
                .embedded_symbols
                .remove(id)
                .map(SchematicValue::EmbeddedSymbol)
                .ok_or(Refusal::Missing),
            SchematicKey::Symbol(id) => delete_item::<SymbolInstance>(self, *id),
            SchematicKey::Node(id) => delete_item::<TopologyNode>(self, *id),
            SchematicKey::WirePath(id) => delete_item::<WirePath>(self, *id),
            SchematicKey::Label(id) => delete_item::<NetLabel>(self, *id),
            SchematicKey::PowerPort(id) => delete_item::<PowerPort>(self, *id),
            SchematicKey::NoConnect(id) => delete_item::<NoConnect>(self, *id),
            SchematicKey::Text(id) => delete_item::<TextItem>(self, *id),
            SchematicKey::Bus(id) => delete_item::<Bus>(self, *id),
            SchematicKey::SheetSymbol(id) => delete_item::<SheetSymbol>(self, *id),
            SchematicKey::HierarchicalPort(id) => delete_item::<HierarchicalPort>(self, *id),
            SchematicKey::BusPath(id) => delete_item::<BusPath>(self, *id),
            SchematicKey::BusEntry(id) => delete_item::<BusEntry>(self, *id),
            SchematicKey::Artwork(id) => delete_item::<SheetArtwork>(self, *id),
        }
    }
}

/// `doc` with every derived field cleared: what replicas compare equal on.
pub fn synced_projection(doc: &CoreDocument) -> CoreDocument {
    let mut doc = doc.clone();
    for sheet in doc.sheets.values_mut() {
        sheet.markers.clear();
    }
    doc
}

/// Whether `anchor` ties a wire to the object `key` names.
fn anchors_to(anchor: &crate::core::Anchor, key: &SchematicKey) -> bool {
    use crate::core::Anchor;
    match (key, anchor) {
        (SchematicKey::Symbol(id), Anchor::Pin(pin)) => pin.symbol_id == *id,
        (SchematicKey::Node(id), Anchor::Junction(node) | Anchor::Free(node)) => node == id,
        (SchematicKey::HierarchicalPort(id), Anchor::Port(port)) => port == id,
        (SchematicKey::SheetSymbol(id), Anchor::SheetPin(pin)) => pin.sheet_symbol == *id,
        (SchematicKey::BusEntry(id), Anchor::BusEntry(entry)) => entry == id,
        _ => false,
    }
}

/// What points at an object: wires and no-connects at the objects they are
/// anchored to, wires at their net, ripper entries at their bus, sheet
/// symbols at the sheet they stand for (and every object on a sheet at the
/// sheet), and symbols at the embedded symbol they use.
impl crate::ops::undo::References for CoreDocument {
    fn referrers(&self, key: &SchematicKey, out: &mut dyn FnMut(&SchematicKey)) {
        match key {
            SchematicKey::Symbol(_)
            | SchematicKey::Node(_)
            | SchematicKey::HierarchicalPort(_)
            | SchematicKey::SheetSymbol(_)
            | SchematicKey::BusEntry(_) => {
                for sheet in self.sheets.values() {
                    for path in sheet.wire_paths.values() {
                        let attached = path.edges.values().any(|edge| {
                            anchors_to(&edge.start.anchor, key) || anchors_to(&edge.end.anchor, key)
                        });
                        if attached {
                            out(&SchematicKey::WirePath(path.id));
                        }
                    }
                    for no_connect in sheet.no_connects.values() {
                        let attached = no_connect
                            .anchor
                            .as_ref()
                            .is_some_and(|anchor| anchors_to(anchor, key));
                        if attached {
                            out(&SchematicKey::NoConnect(no_connect.id));
                        }
                    }
                }
            }
            SchematicKey::Net(id) => {
                for sheet in self.sheets.values() {
                    for path in sheet.wire_paths.values() {
                        if path.logical_net == Some(*id) {
                            out(&SchematicKey::WirePath(path.id));
                        }
                    }
                }
            }
            SchematicKey::BusPath(id) => {
                for sheet in self.sheets.values() {
                    for entry in sheet.bus_entries.values() {
                        if entry.bus == *id {
                            out(&SchematicKey::BusEntry(entry.id));
                        }
                    }
                }
            }
            SchematicKey::Sheet(id) => {
                for sheet in self.sheets.values() {
                    for sheet_symbol in sheet.sheet_symbols.values() {
                        if sheet_symbol.child == *id {
                            out(&SchematicKey::SheetSymbol(sheet_symbol.id));
                        }
                    }
                }
                if let Some(sheet) = self.sheets.get(id) {
                    sheet
                        .symbols
                        .keys()
                        .for_each(|k| out(&SchematicKey::Symbol(*k)));
                    sheet
                        .nodes
                        .keys()
                        .for_each(|k| out(&SchematicKey::Node(*k)));
                    sheet
                        .wire_paths
                        .keys()
                        .for_each(|k| out(&SchematicKey::WirePath(*k)));
                    sheet
                        .labels
                        .keys()
                        .for_each(|k| out(&SchematicKey::Label(*k)));
                    sheet
                        .power_ports
                        .keys()
                        .for_each(|k| out(&SchematicKey::PowerPort(*k)));
                    sheet
                        .no_connects
                        .keys()
                        .for_each(|k| out(&SchematicKey::NoConnect(*k)));
                    sheet
                        .text_items
                        .keys()
                        .for_each(|k| out(&SchematicKey::Text(*k)));
                    sheet.buses.keys().for_each(|k| out(&SchematicKey::Bus(*k)));
                    sheet
                        .sheet_symbols
                        .keys()
                        .for_each(|k| out(&SchematicKey::SheetSymbol(*k)));
                    sheet
                        .hierarchical_ports
                        .keys()
                        .for_each(|k| out(&SchematicKey::HierarchicalPort(*k)));
                    sheet
                        .bus_paths
                        .keys()
                        .for_each(|k| out(&SchematicKey::BusPath(*k)));
                    sheet
                        .bus_entries
                        .keys()
                        .for_each(|k| out(&SchematicKey::BusEntry(*k)));
                    sheet
                        .artwork
                        .keys()
                        .for_each(|k| out(&SchematicKey::Artwork(*k)));
                }
            }
            SchematicKey::EmbeddedSymbol(library_id) => {
                for sheet in self.sheets.values() {
                    for symbol in sheet.symbols.values() {
                        if symbol.library_id.as_deref() == Some(library_id.as_str()) {
                            out(&SchematicKey::Symbol(symbol.id));
                        }
                    }
                }
            }
            SchematicKey::Document
            | SchematicKey::WirePath(_)
            | SchematicKey::Label(_)
            | SchematicKey::PowerPort(_)
            | SchematicKey::NoConnect(_)
            | SchematicKey::Text(_)
            | SchematicKey::Artwork(_)
            | SchematicKey::Bus(_) => {}
        }
    }

    fn is_placement(reg: &SchematicReg) -> bool {
        matches!(
            reg,
            SchematicReg::SymbolPlacement(_)
                | SchematicReg::SheetSymbolPlacement(_)
                | SchematicReg::PortPlacement(_)
                | SchematicReg::PowerPortPlacement(_)
        )
    }

    fn is_placement_key(key: &SchematicKey) -> bool {
        matches!(key, SchematicKey::Node(_))
    }
}

/// The symbol a key names, as its reference designator in `doc`.
fn reference_of(doc: &CoreDocument, key: &SchematicKey) -> Option<String> {
    match key {
        SchematicKey::Symbol(id) => doc.symbol(*id).map(|symbol| symbol.reference.clone()),
        _ => None,
    }
}

/// The only symbol the ops touch, when they touch exactly one object.
fn sole_symbol(ops: &[SchematicOp]) -> Option<&SchematicKey> {
    let first = ops.first()?.key();
    (matches!(first, SchematicKey::Symbol(_)) && ops.iter().all(|op| op.key() == first))
        .then_some(first)
}

/// Name the gesture a committed edit was, from its ops: `forward` is what
/// the edit wrote, `inverse` what undoes it, `after` the document with the
/// edit applied. The first matching rule wins.
pub fn undo_label(
    forward: &[SchematicOp],
    inverse: &[SchematicOp],
    after: &CoreDocument,
) -> UndoLabel {
    label_deleted_symbols(forward, inverse)
        .or_else(|| label_created_symbols(forward, after))
        .or_else(|| label_drawn_wires(forward))
        .or_else(|| label_moved_symbols(forward, inverse, after))
        .or_else(|| label_renamed(forward))
        .unwrap_or_else(|| label_edit(forward, after))
}

fn undo_label_of(verb: UndoVerb, subject: Option<String>) -> UndoLabel {
    UndoLabel { verb, subject }
}

/// Rule 1: deleting symbols.
fn label_deleted_symbols(forward: &[SchematicOp], inverse: &[SchematicOp]) -> Option<UndoLabel> {
    let deleted: Vec<&SchematicKey> = forward
        .iter()
        .filter_map(|op| match op {
            SchematicOp::Delete { key, .. } if matches!(key, SchematicKey::Symbol(_)) => Some(key),
            _ => None,
        })
        .collect();
    if deleted.is_empty() {
        return None;
    }
    let subject = (deleted.len() == 1)
        .then(|| {
            inverse.iter().find_map(|op| match op {
                SchematicOp::Put {
                    key,
                    value: SchematicValue::Symbol(on_sheet),
                    ..
                } if key == deleted[0] => Some(on_sheet.item.reference.clone()),
                _ => None,
            })
        })
        .flatten();
    Some(undo_label_of(UndoVerb::Delete, subject))
}

/// Rule 2: creating symbols.
fn label_created_symbols(forward: &[SchematicOp], after: &CoreDocument) -> Option<UndoLabel> {
    let created: Vec<&SchematicOp> = forward
        .iter()
        .filter(|op| matches!(op, SchematicOp::Put { base_rev: None, .. }))
        .collect();
    let symbols: Vec<&SchematicKey> = created
        .iter()
        .map(|op| op.key())
        .filter(|key| matches!(key, SchematicKey::Symbol(_)))
        .collect();
    if symbols.is_empty() {
        return None;
    }
    if symbols.len() == 1 {
        return Some(undo_label_of(
            UndoVerb::Place,
            reference_of(after, symbols[0]),
        ));
    }
    let kinds: std::collections::HashSet<_> = created
        .iter()
        .map(|op| std::mem::discriminant(op.key()))
        .collect();
    if kinds.len() >= 2 {
        return Some(undo_label_of(UndoVerb::Paste, None));
    }
    Some(undo_label_of(UndoVerb::Place, None))
}

/// Rule 3: drawing wires.
fn label_drawn_wires(forward: &[SchematicOp]) -> Option<UndoLabel> {
    let drawn = !forward.is_empty()
        && forward.iter().all(|op| {
            matches!(
                op,
                SchematicOp::Put {
                    key: SchematicKey::WirePath(_) | SchematicKey::Node(_),
                    base_rev: None,
                    ..
                } | SchematicOp::Set {
                    reg: SchematicReg::WireGeometry(_),
                    ..
                }
            )
        });
    drawn.then(|| undo_label_of(UndoVerb::Wire, None))
}

fn sets_symbol_placement(op: &SchematicOp) -> bool {
    matches!(
        op,
        SchematicOp::Set {
            reg: SchematicReg::SymbolPlacement(_),
            ..
        }
    )
}

/// Rule 4: moving, rotating or flipping symbols. The wires and bend nodes
/// that follow the symbol are part of the gesture.
fn label_moved_symbols(
    forward: &[SchematicOp],
    inverse: &[SchematicOp],
    after: &CoreDocument,
) -> Option<UndoLabel> {
    let is_placement = sets_symbol_placement;
    let moved_gesture = forward.iter().any(is_placement)
        && forward.iter().all(|op| {
            is_placement(op)
                || matches!(
                    op,
                    SchematicOp::Set {
                        reg: SchematicReg::WireGeometry(_),
                        ..
                    }
                )
                || matches!(op.key(), SchematicKey::Node(_))
        });
    if !moved_gesture {
        return None;
    }
    let mut rotated = false;
    let mut flipped = false;
    for op in forward {
        let SchematicOp::Set {
            key,
            reg: SchematicReg::SymbolPlacement(now),
            ..
        } = op
        else {
            continue;
        };
        let was = inverse.iter().find_map(|op| match op {
            SchematicOp::Set {
                key: k,
                reg: SchematicReg::SymbolPlacement(was),
                ..
            } if k == key => Some(was),
            _ => None,
        });
        if let Some(was) = was {
            rotated |= was.rotation != now.rotation;
            flipped |= was.mirror != now.mirror;
        }
    }
    let verb = if rotated {
        UndoVerb::Rotate
    } else if flipped {
        UndoVerb::Flip
    } else {
        UndoVerb::Move
    };
    let mut moved = forward
        .iter()
        .filter(|op| is_placement(op))
        .map(SchematicOp::key);
    let subject = match (moved.next(), moved.next()) {
        (Some(key), None) => reference_of(after, key).filter(|reference| !reference.is_empty()),
        _ => None,
    };
    Some(undo_label_of(verb, subject))
}

/// Rule 5: renaming.
fn label_renamed(forward: &[SchematicOp]) -> Option<UndoLabel> {
    let renames = |op: &SchematicOp| {
        matches!(
            op,
            SchematicOp::Set {
                reg: SchematicReg::SymbolReference(_)
                    | SchematicReg::PowerPortName(_)
                    | SchematicReg::LabelText(_)
                    | SchematicReg::PortName(_)
                    | SchematicReg::BusName(_),
                ..
            } | SchematicOp::Put {
                key: SchematicKey::Net(_),
                base_rev: Some(_),
                ..
            }
        )
    };
    if !forward.iter().any(renames) {
        return None;
    }
    let subject = match forward {
        [SchematicOp::Set { reg, .. }] => match reg {
            SchematicReg::SymbolReference(text) | SchematicReg::PowerPortName(text) => {
                Some(text.clone())
            }
            SchematicReg::LabelText(text) => Some(text.name.clone()),
            SchematicReg::PortName(port) => Some(port.name.clone()),
            SchematicReg::BusName(name) => Some(name.to_string()),
            _ => None,
        },
        [SchematicOp::Put {
            value: SchematicValue::Net(net),
            ..
        }] => net.name.clone(),
        _ => None,
    };
    Some(undo_label_of(UndoVerb::Rename, subject))
}

/// Rule 6: anything else.
fn label_edit(forward: &[SchematicOp], after: &CoreDocument) -> UndoLabel {
    undo_label_of(
        UndoVerb::Edit,
        sole_symbol(forward).and_then(|key| reference_of(after, key)),
    )
}

#[cfg(test)]
mod local_format_tests {
    use super::*;
    use crate::core::GlobalLabelShape;
    use crate::ops::{apply, diff, wire, Revs, VersionCheck};

    #[test]
    fn label_shape_survives_local_op_replay_undo_and_reopen() {
        let id = LabelId::new(Uuid::from_u128(1));
        let sheet_id = SheetId::new("main");
        let mut sheet = Sheet::empty(sheet_id.clone(), "Main", "/");
        sheet.labels.insert(
            id,
            NetLabel {
                kicad_global_scope: false,
                text_height_nm: None,
                id,
                name: "SDA".into(),
                kind: NetLabelKind::Global,
                shape: Some(GlobalLabelShape::Input),
                position: Point::ORIGIN,
                orientation: Orientation::Left,
            },
        );
        let mut original = CoreDocument::empty();
        original.sheet_order.push(sheet_id.clone());
        original.sheets.insert(sheet_id.clone(), sheet);

        let mut reopened = CoreDocument::empty();
        let creates = diff(&reopened, &original, &Revs::new());
        let encoded = wire::encode(&creates).unwrap();
        apply(
            &mut reopened,
            wire::decode::<CoreDocument>(&encoded).unwrap(),
            VersionCheck::Skip,
            1,
        )
        .unwrap();
        assert_eq!(reopened, original);

        let mut edited = original.clone();
        let label = edited
            .sheets
            .get_mut(&sheet_id)
            .unwrap()
            .labels
            .get_mut(&id)
            .unwrap();
        label.name = "SCL".into();
        let rename = diff(&original, &edited, &Revs::new());
        let rename_json = wire::encode(&rename).unwrap();
        assert_eq!(
            std::str::from_utf8(&rename_json).unwrap(),
            r#"{"format":3,"doc":"schematic","ops":[{"op":"set","key":{"kind":"label","id":"00000000-0000-0000-0000-000000000001"},"reg":{"reg":"label_text","value":{"name":"SCL","kind":"global"}},"base_rev":0}]}"#,
        );
        apply(&mut reopened, rename, VersionCheck::Skip, 2).unwrap();
        assert_eq!(reopened, edited);

        let mut cleared = edited.clone();
        cleared
            .sheets
            .get_mut(&sheet_id)
            .unwrap()
            .labels
            .get_mut(&id)
            .unwrap()
            .shape = None;
        let shape_edit = diff(&edited, &cleared, &Revs::new());
        assert!(matches!(
            shape_edit.as_slice(),
            [SchematicOp::Set {
                reg: SchematicReg::LabelShape(None),
                ..
            }]
        ));
        let encoded = wire::encode(&shape_edit).unwrap();
        let applied = apply(
            &mut reopened,
            wire::decode::<CoreDocument>(&encoded).unwrap(),
            VersionCheck::Skip,
            3,
        )
        .unwrap();
        assert_eq!(reopened, cleared);
        apply(&mut reopened, applied.inverse, VersionCheck::Skip, 4).unwrap();
        assert_eq!(reopened, edited);
        let saved = serde_json::to_vec(&reopened).unwrap();
        assert_eq!(
            serde_json::from_slice::<CoreDocument>(&saved).unwrap(),
            edited
        );
    }

    #[test]
    fn text_layout_survives_local_op_replay_undo_and_reopen() {
        let id = TextId::new(Uuid::from_u128(1));
        let sheet_id = SheetId::new("main");
        let mut sheet = Sheet::empty(sheet_id.clone(), "Main", "/");
        let text = TextItem {
            id,
            text: "Note".into(),
            position: Point::ORIGIN,
            rotation: Rotation::R90,
            layout: None,
        };
        sheet.text_items.insert(id, text.clone());
        let mut original = CoreDocument::empty();
        original.sheet_order.push(sheet_id.clone());
        original.sheets.insert(sheet_id.clone(), sheet);

        let mut edited = original.clone();
        edited.sheets.get_mut(&sheet_id).unwrap().text_items.insert(
            id,
            TextItem {
                layout: Some(crate::core::TextLayout::default()),
                ..text
            },
        );
        let encoded = wire::encode(&diff(&original, &edited, &Revs::new())).unwrap();
        let mut replayed = original.clone();
        let applied = apply(
            &mut replayed,
            wire::decode::<CoreDocument>(&encoded).unwrap(),
            VersionCheck::Skip,
            1,
        )
        .unwrap();
        assert_eq!(replayed, edited);
        let saved = serde_json::to_vec(&replayed).unwrap();
        let mut reopened = serde_json::from_slice::<CoreDocument>(&saved).unwrap();
        assert_eq!(reopened, edited);

        let undo = wire::encode(&applied.inverse).unwrap();
        apply(
            &mut reopened,
            wire::decode::<CoreDocument>(&undo).unwrap(),
            VersionCheck::Skip,
            2,
        )
        .unwrap();
        assert_eq!(reopened, original);
    }

    #[test]
    fn artwork_survives_local_op_replay_undo_and_reopen() {
        use crate::core::{ArtImage, ArtPoint, ArtPolyline, ArtworkShape};

        let sheet_id = SheetId::new("main");
        let other_id = SheetId::new("other");
        let mut original = CoreDocument::empty();
        for id in [&sheet_id, &other_id] {
            original.sheet_order.push(id.clone());
            original.sheets.insert(
                id.clone(),
                Sheet::empty(id.clone(), id.as_str(), id.as_str()),
            );
        }
        // No artwork leaves the saved form as it was before artwork existed.
        assert!(!serde_json::to_string(&original)
            .unwrap()
            .contains("artwork"));

        let line = SheetArtwork {
            id: ArtworkId::new(Uuid::from_u128(1)),
            shape: ArtworkShape::Polyline(ArtPolyline {
                points: vec![ArtPoint::new(1, 2), ArtPoint::new(75_915_300, 4)],
                stroke: Default::default(),
                fill: Default::default(),
            }),
        };
        let image = SheetArtwork {
            id: ArtworkId::new(Uuid::from_u128(2)),
            shape: ArtworkShape::Image(ArtImage {
                center: ArtPoint::new(5, 6),
                width_nm: 7,
                height_nm: 8,
                png: "iVBORw0KGgo=".into(),
            }),
        };
        let mut drawn = original.clone();
        let sheet = drawn.sheets.get_mut(&sheet_id).unwrap();
        sheet.artwork.insert(line.id, line.clone());
        sheet.artwork.insert(image.id, image);
        assert!(drawn.validate().is_empty());

        // Create both, then move one to another sheet and delete the other.
        let mut moved = drawn.clone();
        moved.sheets.get_mut(&sheet_id).unwrap().artwork.clear();
        moved
            .sheets
            .get_mut(&other_id)
            .unwrap()
            .artwork
            .insert(line.id, line);

        let reopen = |doc: &CoreDocument| {
            serde_json::from_slice::<CoreDocument>(&serde_json::to_vec(doc).unwrap()).unwrap()
        };
        let mut replayed = original.clone();
        let mut inverses = Vec::new();
        for (seq, (from, to)) in [(&original, &drawn), (&drawn, &moved)].iter().enumerate() {
            let encoded = wire::encode(&diff(*from, *to, &Revs::new())).unwrap();
            let applied = apply(
                &mut replayed,
                wire::decode::<CoreDocument>(&encoded).unwrap(),
                VersionCheck::Skip,
                seq as u64 + 1,
            )
            .unwrap();
            inverses.push(wire::encode(&applied.inverse).unwrap());
            replayed = reopen(&replayed);
            assert_eq!(&replayed, *to);
        }
        for (seq, (undo, want)) in inverses.iter().rev().zip([&drawn, &original]).enumerate() {
            apply(
                &mut replayed,
                wire::decode::<CoreDocument>(undo).unwrap(),
                VersionCheck::Skip,
                seq as u64 + 3,
            )
            .unwrap();
            replayed = reopen(&replayed);
            assert_eq!(&replayed, want);
        }
    }

    #[test]
    fn a_sheet_with_only_artwork_is_not_empty() {
        let sheet_id = SheetId::new("main");
        let mut sheet = Sheet::empty(sheet_id.clone(), "Main", "/");
        let id = ArtworkId::new(Uuid::from_u128(1));
        sheet.artwork.insert(
            id,
            SheetArtwork {
                id,
                shape: crate::core::ArtworkShape::Polyline(crate::core::ArtPolyline {
                    points: vec![],
                    stroke: Default::default(),
                    fill: Default::default(),
                }),
            },
        );
        let mut doc = CoreDocument::empty();
        doc.sheet_order.push(sheet_id.clone());
        doc.sheets.insert(sheet_id.clone(), sheet);
        assert!(matches!(
            doc.delete(&SchematicKey::Sheet(sheet_id.clone())),
            Err(Refusal::SheetNotEmpty)
        ));
        doc.delete(&SchematicKey::Artwork(id)).unwrap();
        doc.delete(&SchematicKey::Sheet(sheet_id)).unwrap();
    }
}
