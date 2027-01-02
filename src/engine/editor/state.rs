//! Schematic editor state: geometry, selection, undo, and viewport.

use crate::models::PageSize;
use egui::{Pos2, Rect, Vec2};
use std::collections::{BTreeMap, HashMap, HashSet};
use uuid::Uuid;

use crate::engine::editor::viewport::Viewport;
use crate::layout::canvas::{
    display_pins_for_symbol, snap_world_pos, sym_offset_to_world, symbol_pin_world, BusEdgeProj,
    BusEntryProj, BusPathProj, CanvasSnapshot, HierPortProj, Junction, NetLabel, NoConnect,
    PinEndpoint, PowerSymbol, SheetSymbolProj, Sym, TextItem, WireSegment, GRID_PX,
    PIN_ATTACH_RADIUS, VERTEX_JOIN_EPS,
};

// The copper planner and its plan types moved to the layout crate
// (tokito#667 Phase 3). They were `&self` methods here purely by accident of
// where they were first written; nothing in them touched the editor beyond
// the four things `CopperPlanner` now borrows. `Self::copper_planner` is the
// one place that borrow is assembled.
use crate::layout::copper::{
    orientation_to_vec2, segment_obstacle_rect, vec2_to_orientation, CopperPlanner, DeferralReason,
    DeferralStats, GeneratedCopper, GeneratedNet, GeneratedTerminal, OrthogonalRouter,
    ResolvedGeneratedNet,
};

use super::core_runtime::{EditorCore, PrimarySymbolMoveOwner};
use super::geometry::paste_nudge;
use super::local_join_guard;
use super::remote_glow::RemoteGlow;
use super::tools::CanvasTool;
use super::undo_outcome::Skip;
use crate::core::CoreDocument;

/// Return the catalog-authored outward direction for a pin after applying the
/// instance transform. Some library symbols have an origin that is not the
/// visual body centre, so deriving this from `pin_world - sym.pos` can point
/// into the body and make the first routed segment look inverted.
fn catalog_pin_exit_orientation(sym: &Sym, pin_name: &str) -> Option<crate::core::Orientation> {
    let value = sym
        .fields
        .get(&format!("tokito_pin_orientation:{pin_name}"))?;
    let local = match value.as_str() {
        "left" => Vec2::new(-1.0, 0.0),
        "right" => Vec2::new(1.0, 0.0),
        "up" => Vec2::new(0.0, -1.0),
        "down" => Vec2::new(0.0, 1.0),
        _ => return None,
    };
    Some(vec2_to_orientation(sym_offset_to_world(
        local,
        sym.rotation_deg,
        sym.mirror,
    )))
}

impl OrthogonalRouter for EditorCore {
    fn route_orthogonal_strict(
        &self,
        sheet_id: &crate::core::SheetId,
        start: crate::core::Point,
        end: crate::core::Point,
        start_exit: Option<crate::core::Orientation>,
        end_exit: Option<crate::core::Orientation>,
        extra: &[crate::core::Rect],
    ) -> Option<Vec<crate::core::Point>> {
        EditorCore::route_orthogonal_strict(self, sheet_id, start, end, start_exit, end_exit, extra)
    }

    fn route_orthogonal(
        &self,
        sheet_id: &crate::core::SheetId,
        start: crate::core::Point,
        end: crate::core::Point,
        start_exit: Option<crate::core::Orientation>,
        end_exit: Option<crate::core::Orientation>,
    ) -> Vec<crate::core::Point> {
        EditorCore::route_orthogonal(self, sheet_id, start, end, start_exit, end_exit)
    }
}

/// In-memory clipboard for canvas copy/cut/paste.
///
/// Carries the full typed set of selected objects — symbols, wires, and every
/// annotation kind (net labels, power symbols, junctions, no-connects, text,
/// buses + rippers) — so copy/cut/paste and duplicate round-trip losslessly
/// (plan §3, §7 P3). Paste mints fresh ids for every object, so deleting the
/// original never disturbs the copy and vice-versa.
#[derive(Clone, Default)]
pub struct CanvasClipboard {
    pub symbols: Vec<Sym>,
    pub wire_segments: Vec<WireSegment>,
    pub net_labels: Vec<NetLabel>,
    pub junctions: Vec<Junction>,
    pub no_connects: Vec<NoConnect>,
    pub power_symbols: Vec<PowerSymbol>,
    pub text_items: Vec<TextItem>,
    /// P5 buses: copied bus paths (fresh ids minted at paste).
    pub bus_paths: Vec<BusPathProj>,
    /// P5 buses: copied rippers. A ripper whose bus is not also in the clipboard
    /// is dropped at paste — a ripper without its bus is not representable
    /// (core `BusEntryMissingBus`).
    pub bus_entries: Vec<BusEntryProj>,
}

impl CanvasClipboard {
    /// How many things it holds.
    pub fn len(&self) -> usize {
        self.symbols.len()
            + self.wire_segments.len()
            + self.net_labels.len()
            + self.junctions.len()
            + self.no_connects.len()
            + self.power_symbols.len()
            + self.text_items.len()
            + self.bus_paths.len()
            + self.bus_entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Pending symbol placement from library / parts catalog.
#[derive(Clone)]
pub struct PlaceSymbolRequest {
    pub prefix: String,
    pub part_id: Option<Uuid>,
    pub symbol_id: Option<String>,
    pub pin_layout: Vec<(String, f32, f32)>,
    /// Per-pin electrical type from the catalog. Keyed by the same
    /// string used in `pin_layout` (pin number when unnamed, otherwise
    /// pin name). Populated by callers from
    /// `BaseSymbolLibrary::pin_electrical_for` at arm time so ERC
    /// classifies pins correctly on the very first placement.
    pub pin_electrical: Vec<(String, crate::models::ElectricalPinType)>,
    pub default_value: String,
    pub footprint_ref: Option<String>,
    pub fields: BTreeMap<String, String>,
}

impl PlaceSymbolRequest {
    /// Materialize the exact document symbol used by pointer placement.
    /// Kept deterministic so the complete placement contract can be tested
    /// without synthesizing egui input.
    pub fn instantiate(&self, uid: Uuid, ref_des: String, world: Pos2) -> Sym {
        let pins = if self.pin_layout.is_empty() {
            vec!["1".to_string(), "2".to_string()]
        } else {
            self.pin_layout
                .iter()
                .map(|(name, _, _)| name.clone())
                .collect()
        };
        let mut symbol = Sym {
            uid,
            ref_des,
            part_id: self.part_id,
            pos: world,
            rotation_deg: 0.0,
            mirror: crate::models::MirrorMode::None,
            pins,
            footprint_ref: self.footprint_ref.clone(),
            symbol_id: self.symbol_id.clone(),
            pin_layout: self.pin_layout.clone(),
            pin_electrical: self.pin_electrical.iter().cloned().collect(),
            value: self.default_value.clone(),
            fields: self.fields.clone(),
        };
        // Placing a catalog part makes a link: stamp it, so the first save
        // keeps it and an MPN typed later reads as an edit (BOM decision
        // table, `crate::services::bom_sync`).
        if let Some(part_id) = self.part_id {
            crate::services::bom_sync::stamp_new_link(&mut symbol.fields, part_id);
        }
        crate::layout::canvas::snap_symbol_pins_to_grid(&mut symbol);
        symbol
    }
}

/// P5 buses: an open ripper member-picker. Built when the bus tool clicks an
/// existing bus edge; the app renders a modal of `members` and calls
/// `place_ripper` with the chosen one.
#[derive(Clone, Debug)]
pub struct PendingRipper {
    pub bus_id: Uuid,
    pub bus_name: String,
    pub bus_point: Pos2,
    /// Perpendicular offset (one grid) from `bus_point` to the wire point.
    pub wire_offset: Vec2,
    pub members: crate::core::BusName,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AnnotationDragTarget {
    NetLabel(usize),
    Junction(usize),
    NoConnect(usize),
    PowerSymbol(usize),
    TextItem(usize),
}

#[derive(Clone)]
struct AnnotationMoveAttachment {
    target: AnnotationDragTarget,
    attach_points: Vec<Pos2>,
}

/// The set of moved annotation terminals plus the wire-endpoint positions that
/// were attached to each one before the drag. Captured cheaply at gesture start
/// (no geometry snapshot); the incident wires are rerouted through the core
/// engine once, at release (plan §3/§8 settle-at-commit).
#[derive(Clone)]
pub(super) struct AnnotationMoveSnapshot {
    attachments: Vec<AnnotationMoveAttachment>,
}

/// See [`SchematicEditor::stable_selection`].
struct StableSelection {
    symbols: HashSet<Uuid>,
    symbol: Option<Uuid>,
    segments: HashSet<Uuid>,
    segment: Option<Uuid>,
}

#[derive(Clone)]
pub(super) struct PrimarySymbolDrag {
    pub(super) symbol: Uuid,
    sheet: String,
    owner: PrimarySymbolMoveOwner,
    before: CanvasSnapshot,
    owns_stage: bool,
}

/// What a reload of the open design carries over: see
/// [`SchematicEditor::take_place`]. ERC markers are left out, being indexes
/// into a list the reload rebuilds.
pub struct CanvasPlace {
    sheet: String,
    viewport: Viewport,
    screen_rect: Option<Rect>,
    pending_zoom_fit: bool,
    pending_zoom_frame: Option<Rect>,
    selected_syms: HashSet<Uuid>,
    selected_segments: HashSet<Uuid>,
    selected_net_labels: HashSet<Uuid>,
    selected_junctions: HashSet<Uuid>,
    selected_no_connects: HashSet<Uuid>,
    selected_power_symbols: HashSet<Uuid>,
    selected_text_items: HashSet<Uuid>,
    selected_bus_paths: HashSet<Uuid>,
    selected_bus_entries: HashSet<Uuid>,
    selected_sheet_symbols: HashSet<Uuid>,
    selected_hier_ports: HashSet<Uuid>,
    selected_net_label: Option<Uuid>,
    selected_junction: Option<Uuid>,
    selected_no_connect: Option<Uuid>,
    selected_power_symbol: Option<Uuid>,
    selected_text_item: Option<Uuid>,
    selected_bus_path: Option<Uuid>,
    selected_bus_entry: Option<Uuid>,
    selected_sheet_symbol: Option<Uuid>,
    selected_hier_port: Option<Uuid>,
    selected_sym: Option<Uuid>,
    selected_segment: Option<Uuid>,
    new_wire_net: String,
    place_request: Option<PlaceSymbolRequest>,
    clipboard: Option<CanvasClipboard>,
    place_sheet_symbol_child: Option<String>,
}

#[derive(Clone)]
pub struct SchematicEditor {
    /// Canonical persistent document, transactional history, and immutable
    /// connectivity. The vectors below are the active-sheet render projection.
    pub core: EditorCore,
    /// Why generated nets were drawn or deferred, accumulated across
    /// generated-wiring passes. Pure instrumentation: nothing reads it to make
    /// a drawing decision. See [`Self::generated_wiring_stats`].
    pub(super) generated_wiring_stats: DeferralStats,
    pub viewport: Viewport,
    pub symbols: Vec<Sym>,
    pub wire_segments: Vec<WireSegment>,
    pub net_labels: Vec<NetLabel>,
    pub junctions: Vec<Junction>,
    pub no_connects: Vec<NoConnect>,
    pub power_symbols: Vec<PowerSymbol>,
    pub text_items: Vec<TextItem>,
    /// P5 buses: real routed buses on the active sheet (projection of the core
    /// `bus_paths`).
    pub bus_paths: Vec<BusPathProj>,
    /// P5 buses: bus rippers on the active sheet (projection of `bus_entries`).
    pub bus_entries: Vec<BusEntryProj>,
    /// P5 buses: in-progress bus-tool chain corner points (orthogonalized, grid
    /// snapped). Empty when no bus is being drawn. Mirrors the wire-tool chain.
    pub bus_chain_points: Vec<Pos2>,
    /// P5 buses: the canonical `BusName` string the in-progress chain will commit
    /// as. Set from the sidebar Net field (parsed) when the chain starts.
    pub bus_chain_name: Option<String>,
    /// P5 buses: last delete refusal (a bus still tapped by a ripper, or a ripper
    /// still wired) for the app to surface as a warning toast. Taken once.
    pub bus_delete_refusal: Option<String>,
    /// P5 buses: rippers skipped by the last paste/duplicate because their bus
    /// was not part of the copied selection, for the app to surface as a
    /// warning toast. Taken once.
    pub paste_ripper_skips: usize,
    /// P5 buses: an open ripper member-picker (set when the bus tool clicks an
    /// existing bus edge). The app renders a modal from this and calls
    /// `place_ripper` on the chosen member.
    pub pending_ripper: Option<PendingRipper>,
    /// P4 hierarchy: parent-side sheet-symbol instances on the active sheet.
    pub sheet_symbols: Vec<SheetSymbolProj>,
    /// P4 hierarchy: child-side hierarchical ports on the active sheet.
    pub hier_ports: Vec<HierPortProj>,

    pub sheets: Vec<SheetInfo>,
    pub active_sheet_id: String,

    /// ERC markers rendered on canvas (from last save / run).
    pub erc_markers: Vec<ErcMarkerOnCanvas>,
    /// Last connectivity rebuild: pin → net id (for live ERC).
    pub connectivity_pin_net: HashMap<(String, String), Uuid>,
    pub connectivity_net_names: HashMap<Uuid, String>,

    /// Selection is keyed by each object's stable document UUID
    /// ([`ObjectId`]), never by refdes or projection index, so it survives a
    /// rename and a reordering of the projection. ERC markers are the one
    /// exception: they are derived, carry no ID and are rebuilt on every
    /// connectivity refresh, so they stay keyed by marker index.
    pub selected_syms: HashSet<Uuid>,
    pub selected_segments: HashSet<Uuid>,
    pub selected_net_labels: HashSet<Uuid>,
    pub selected_junctions: HashSet<Uuid>,
    pub selected_no_connects: HashSet<Uuid>,
    pub selected_power_symbols: HashSet<Uuid>,
    pub selected_text_items: HashSet<Uuid>,
    /// P5 buses: selected bus paths.
    pub selected_bus_paths: HashSet<Uuid>,
    /// P5 buses: selected bus rippers.
    pub selected_bus_entries: HashSet<Uuid>,
    pub selected_erc_markers: HashSet<usize>,
    pub selected_sheet_symbols: HashSet<Uuid>,
    pub selected_hier_ports: HashSet<Uuid>,
    pub selected_net_label: Option<Uuid>,
    pub selected_junction: Option<Uuid>,
    pub selected_no_connect: Option<Uuid>,
    pub selected_power_symbol: Option<Uuid>,
    pub selected_text_item: Option<Uuid>,
    pub selected_bus_path: Option<Uuid>,
    pub selected_bus_entry: Option<Uuid>,
    pub selected_erc_marker: Option<usize>,
    pub selected_sheet_symbol: Option<Uuid>,
    pub selected_hier_port: Option<Uuid>,

    /// Primary selection for inspector (last clicked).
    pub selected_sym: Option<Uuid>,
    pub selected_segment: Option<Uuid>,

    pub dragging_sym: Option<Uuid>,
    pub(super) symbol_drag_moved_ids: Option<HashSet<Uuid>>,
    pub(super) primary_symbol_drag: Option<PrimarySymbolDrag>,
    pub(super) annotation_move_snapshot: Option<AnnotationMoveSnapshot>,
    /// Index of the wire segment currently being nudged (core `MoveWireEdge`).
    pub dragging_segment: Option<usize>,
    pub dragging_annotation: Option<AnnotationDragTarget>,
    /// P4: index of the sheet symbol / hierarchical port being dragged.
    pub dragging_sheet_symbol: Option<usize>,
    pub dragging_hier_port: Option<usize>,
    /// P5 buses: the ripper (projection index) currently being dragged.
    pub dragging_ripper: Option<usize>,
    pub wire_drag_from: Option<PinEndpoint>,
    pub wire_chain_last: Option<Pos2>,
    /// Net name inherited from a first-class named terminal, such as GND/VCC or a net label.
    pub wire_chain_net_hint: Option<String>,
    /// P4: hier anchor to stamp on the first segment when a wire chain starts on a
    /// sheet-symbol pin or hierarchical port (applied at chain commit).
    pub wire_chain_start_hier: Option<crate::layout::canvas::HierAnchorRef>,
    /// `wire_segments.len()` when the current wire chain started (in-progress clicks).
    pub wire_chain_segment_start: Option<usize>,

    /// Orthogonal drag-preview overlay (plan §3, P2). While a symbol drag is in
    /// flight the affected wires are rubber-banded by the core `preview_move`
    /// projection and rendered from these world-space polylines; the underlying
    /// `wire_segments` whose ids are in `drag_preview_suppressed` are hidden so
    /// the canvas shows exactly one route per affected path. Zero document
    /// mutation happens mid-gesture (plan §2.2 / §2.7); both are cleared at
    /// release before the single committing transaction re-projects.
    pub drag_preview_routes: Vec<Vec<Pos2>>,
    pub drag_preview_suppressed: std::collections::BTreeSet<Uuid>,

    pub box_select_start: Option<Pos2>,
    pub box_select_current: Option<Pos2>,

    pub tool: CanvasTool,
    pub show_grid: bool,
    pub snap_enabled: bool,
    pub new_wire_net: String,
    pub label_kind: crate::models::NetLabelKind,
    /// P4: direction applied to the next placed hierarchical port / sheet pin.
    pub port_direction: crate::models::PortDirection,
    /// P4: set when the user double-clicks a sheet symbol; the App consumes it to
    /// navigate into the child sheet (`switch_active_sheet`) after rendering.
    pub pending_navigate_to_sheet: Option<String>,
    /// P4: when set (via the design manager), the next canvas click places a
    /// sheet symbol referencing this child sheet on the active sheet.
    pub place_sheet_symbol_child: Option<String>,
    pub hovered_sym: Option<Uuid>,
    pub pending_zoom_fit: bool,
    /// A world-space rect to frame (center + zoom to a legible scale) on the
    /// next render. Used by ERC-navigate to focus the offending item rather than
    /// zoom-to-fit the whole sheet (plan §7 P3).
    pub pending_zoom_frame: Option<Rect>,
    pub screen_rect: Option<Rect>,
    /// Where the last paint put each symbol's name and value, by index in
    /// `symbols`; `Rect::NOTHING` when it drew none.
    pub field_rects: Vec<Rect>,
    pub cursor_world: Option<Pos2>,
    pub erc_marker_index: Option<usize>,
    pub place_request: Option<PlaceSymbolRequest>,
    pub selection_filter: SelectionFilter,

    /// Set each frame when the schematic canvas panel has keyboard focus.
    pub canvas_has_focus: bool,
    pub clipboard: Option<CanvasClipboard>,

    /// canvas ghost overlay for the chat
    /// suggestion-card hover state. The chat surface sets this when the
    /// user hovers an op row; the render pass paints a translucent
    /// rectangle + label at the affected world position to communicate
    /// "this op touches *here*". Cleared when hover leaves the card.
    pub ghost_overlay: Option<GhostOverlay>,

    /// Projection captured at gesture start. It is never persistence truth.
    pub(super) pending_edit_snapshot: Option<CanvasSnapshot>,
    /// Late word on an undo press (kept items, and applied items a teammate may have written:
    /// `SkipWhy::Unsure`), for the canvas to drain.
    pub(super) undo_corrections: Vec<Skip>,
    /// Added to the journal's epoch so `history_epoch` never repeats across
    /// a core replacement.
    pub(super) history_epoch_base: u64,
    /// Projection as of the last core re-projection. When a following
    /// `commit_projection` finds the projection unchanged against this, it is a
    /// no-op (the geometry was already published by a self-committing gesture),
    /// so a symbol-transform gesture stays exactly one undo step.
    pub(super) core_synced_snapshot: Option<CanvasSnapshot>,
    pub(super) core_synced_sheets: Vec<SheetInfo>,
    /// Most recent canonical publication failure, retained for actionable UX.
    pub(super) last_core_error: Option<String>,
    /// A publish rejected inside the current edit whose caller did not
    /// report it (tokito#673): a gesture's staging or its own publish, or a
    /// part replacement. Its rollback discarded projection content the edit
    /// still believes it holds, so nothing else may publish until the edit's
    /// closing `commit_projection` reports the rejection.
    pub(super) rejected_publish: Option<String>,
    /// The projection a symbol gesture opened on, after staging. A refused
    /// programmatic gesture goes back to it, so refusing the transform never
    /// discards what the edit placed before the gesture (tokito#673).
    pub(super) symbol_gesture_before: Option<CanvasSnapshot>,
    /// Connections the generated-wiring pass deliberately refused to draw
    /// because drawing them would have shorted two nets. Drained by the caller
    /// and surfaced to the user — a missing connection must never be silent.
    pub(super) generated_warnings: Vec<String>,
    /// What teammates' changes did to this person's work, for the app to
    /// show ([`Self::take_repair_events`]).
    pub(super) repair_events: Vec<super::repairs::RepairEvent>,
    /// Objects a note from the account reported removed while this person
    /// changed them (newest last, at most 64): a landing that deletes one
    /// raises no second, plain "removed" notice for it.
    pub(super) noted_removals: std::collections::VecDeque<crate::ops::schematic::SchematicKey>,
    /// What was selected, and not held by a gesture, when the landing began:
    /// beginning it may end a gesture and clear the selection, and a landing
    /// that deletes a selected object still owes its notice. Taken by
    /// [`Self::finish_remote_landing`]; reset by every `begin_remote_landing`.
    pub(super) landing_selection: Option<HashSet<Uuid>>,
    /// Terminals the placement pass could not seat anywhere legal, so the pins
    /// they were carrying are NOT on their net (tokito#693).
    ///
    /// `generated_warnings` above is *drained* by whichever caller happens to
    /// be on the apply path, and it becomes one toast that scrolls away. This
    /// list is not drained: it is standing state that
    /// [`live_erc::refresh_live_erc_markers`](super::live_erc) turns into an
    /// `ERC_UNTERMINATED_PIN` violation on every rebuild, so the design keeps
    /// saying it is unfinished until the pin is actually wired. Entries retire
    /// themselves when the pin reaches its net by any route — see
    /// [`Self::retire_terminated_pins`].
    pub(super) unplaced_terminals: Vec<UnplacedTerminal>,
    /// What someone else just changed, marked for a moment on the canvas.
    pub remote_glow: RemoteGlow,
}

/// One terminal the generated-wiring pass refused to place, and the pins that
/// lost their connection with it (tokito#693).
#[derive(Clone, Debug, PartialEq)]
pub struct UnplacedTerminal {
    /// The net the pins should have been on.
    pub net: String,
    /// `net:ref_des:pin` — the terminal's solver key, stable per pin, so a
    /// re-run of the same batch records one entry rather than a growing pile.
    pub key: String,
    /// Where the terminal would have hung from: the pin, or the free end of
    /// the cluster copper it was terminating. This is where the ERC marker
    /// goes, because it is where the user has to draw the missing wire.
    pub pos: Pos2,
    /// `(ref_des, pin_name)` for every pin left off `net`.
    pub pins: Vec<(String, String)>,
}

/// Immutable active-sheet view consumed by rendering and hit testing. It is a
/// projection of `EditorCore`, never an independently persisted model.
#[derive(Clone, Copy)]
pub struct EditorProjection<'a> {
    pub symbols: &'a [Sym],
    pub wire_segments: &'a [WireSegment],
    pub net_labels: &'a [NetLabel],
    pub junctions: &'a [Junction],
    pub no_connects: &'a [NoConnect],
    pub power_symbols: &'a [PowerSymbol],
    pub text_items: &'a [TextItem],
    pub sheet_symbols: &'a [SheetSymbolProj],
    pub hier_ports: &'a [HierPortProj],
}

/// minimal ghost-preview shape. The render pass
/// paints `world_pos` as a translucent rectangle in `kind`-colored ink with
/// `label` next to it; full dashed-glyph rendering for Add/Move is a
/// follow-up once the V1 hover affordance proves itself.
#[derive(Clone, Debug)]
pub struct GhostOverlay {
    pub world_pos: egui::Pos2,
    pub label: String,
    pub kind: GhostKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GhostKind {
    /// New instance / new BOM line being proposed.
    Add,
    /// Existing instance / line being removed.
    Remove,
    /// Move / rotate / swap of an existing instance.
    Modify,
    /// Connect / disconnect / rename of an existing net.
    Net,
}

#[derive(Clone, PartialEq)]
pub struct SheetInfo {
    pub id: String,
    pub name: String,
    pub page_size: PageSize,
    pub grid: f64,
    pub title_block: BTreeMap<String, String>,
}

impl SheetInfo {
    pub fn from_document(sheet: &crate::models::SchematicSheet) -> Self {
        Self {
            id: sheet.id.clone(),
            name: sheet.name.clone(),
            page_size: sheet.page_size.clone(),
            grid: sheet.grid,
            title_block: sheet.title_block.clone(),
        }
    }

    pub fn root() -> Self {
        Self::from_document(&crate::models::SchematicSheet::default_root())
    }

    pub fn new_named(id: impl Into<String>, name: impl Into<String>, page_size: PageSize) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            page_size,
            grid: 40.0,
            title_block: BTreeMap::new(),
        }
    }

    pub fn with_title_block(mut self, title_block: BTreeMap<String, String>) -> Self {
        self.title_block = title_block;
        self
    }
}

#[derive(Clone)]
pub struct ErcMarkerOnCanvas {
    pub code: String,
    pub message: String,
    pub severity: String,
    pub position: Pos2,
    pub instance_ref: Option<String>,
    pub net_name: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SelectionFilter {
    #[default]
    All,
    Symbols,
    Wires,
    Labels,
    Annotations,
}

impl SelectionFilter {
    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Symbols => "Symbols",
            Self::Wires => "Wires",
            Self::Labels => "Labels",
            Self::Annotations => "Annotations",
        }
    }

    pub fn cycle(self) -> Self {
        match self {
            Self::All => Self::Symbols,
            Self::Symbols => Self::Wires,
            Self::Wires => Self::Labels,
            Self::Labels => Self::Annotations,
            Self::Annotations => Self::All,
        }
    }

    pub fn allows_symbols(self) -> bool {
        matches!(self, Self::All | Self::Symbols)
    }

    pub fn allows_wires(self) -> bool {
        matches!(self, Self::All | Self::Wires)
    }

    pub fn allows_labels(self) -> bool {
        matches!(self, Self::All | Self::Labels)
    }

    pub fn allows_annotations(self) -> bool {
        matches!(self, Self::All | Self::Annotations)
    }
}

/// A projection object's stable document identity: the key every selection
/// and hover uses. It survives refdes renames, re-projection from core and
/// reordering of the projection vectors; a projection index survives none of
/// them.
pub trait ObjectId {
    fn object_id(&self) -> Uuid;
}

impl ObjectId for Sym {
    fn object_id(&self) -> Uuid {
        self.uid
    }
}

macro_rules! object_id_field {
    ($($kind:ty),* $(,)?) => {
        $(impl ObjectId for $kind {
            fn object_id(&self) -> Uuid {
                self.id
            }
        })*
    };
}

object_id_field!(
    WireSegment,
    NetLabel,
    Junction,
    NoConnect,
    PowerSymbol,
    TextItem,
    BusPathProj,
    BusEntryProj,
    SheetSymbolProj,
    HierPortProj,
);

/// Current projection index of the object with `id`, if it is on this sheet.
pub fn position_of<T: ObjectId>(items: &[T], id: Uuid) -> Option<usize> {
    items.iter().position(|item| item.object_id() == id)
}

fn selected_key_count<T: Eq + std::hash::Hash + Copy>(
    indices: &HashSet<T>,
    primary: Option<T>,
) -> usize {
    indices.len() + usize::from(primary.is_some_and(|i| !indices.contains(&i)))
}

fn selected_keys<T: Eq + std::hash::Hash + Copy>(
    indices: &HashSet<T>,
    primary: Option<T>,
) -> HashSet<T> {
    let mut out = indices.clone();
    if let Some(i) = primary {
        out.insert(i);
    }
    out
}

/// Current projection indices of the selected objects (multi-select set plus
/// the primary), for the index-addressed edit paths (delete, drag targets).
fn selected_positions<T: ObjectId>(
    items: &[T],
    ids: &HashSet<Uuid>,
    primary: Option<Uuid>,
) -> HashSet<usize> {
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            let id = item.object_id();
            ids.contains(&id) || primary == Some(id)
        })
        .map(|(i, _)| i)
        .collect()
}

/// Clone the selected objects (multi-select set plus the primary) in
/// projection order, for the clipboard.
fn collect_selected<T: Clone + ObjectId>(
    items: &[T],
    ids: &HashSet<Uuid>,
    primary: Option<Uuid>,
) -> Vec<T> {
    items
        .iter()
        .filter(|item| {
            let id = item.object_id();
            ids.contains(&id) || primary == Some(id)
        })
        .cloned()
        .collect()
}

/// Forget selected IDs that are no longer on the active sheet.
fn retain_present<T: ObjectId>(items: &[T], ids: &mut HashSet<Uuid>, primary: &mut Option<Uuid>) {
    if ids.is_empty() && primary.is_none() {
        return;
    }
    let present: HashSet<Uuid> = items.iter().map(ObjectId::object_id).collect();
    ids.retain(|id| present.contains(id));
    if primary.is_some_and(|id| !present.contains(&id)) {
        *primary = None;
    }
}

fn remove_indices<T>(items: &mut Vec<T>, indices: &HashSet<usize>) {
    if indices.is_empty() {
        return;
    }
    let mut i = 0usize;
    items.retain(|_| {
        let keep = !indices.contains(&i);
        i += 1;
        keep
    });
}

/// Clamp `p` onto the orthogonal segment `a`-`b` (world space).
fn project_point_onto_orthogonal(p: Pos2, a: Pos2, b: Pos2) -> Pos2 {
    if (a.x - b.x).abs() <= 0.5 {
        Pos2::new(a.x, p.y.clamp(a.y.min(b.y), a.y.max(b.y)))
    } else if (a.y - b.y).abs() <= 0.5 {
        Pos2::new(p.x.clamp(a.x.min(b.x), a.x.max(b.x)), a.y)
    } else {
        p
    }
}

/// A grid-snapped `Pos2` to an integer core `Point`.
fn world_point(p: Pos2) -> crate::core::Point {
    crate::core::Point::new(p.x.round() as i64, p.y.round() as i64)
}

/// Whether `p` lies on the orthogonal segment `a`-`b` (with a small tolerance).
fn point_on_segment(p: Pos2, a: Pos2, b: Pos2) -> bool {
    let eps = 0.6;
    if (a.x - b.x).abs() <= eps {
        (p.x - a.x).abs() <= eps && p.y >= a.y.min(b.y) - eps && p.y <= a.y.max(b.y) + eps
    } else if (a.y - b.y).abs() <= eps {
        (p.y - a.y).abs() <= eps && p.x >= a.x.min(b.x) - eps && p.x <= a.x.max(b.x) + eps
    } else {
        false
    }
}

fn nearest_point_on_wire_segment(seg: &WireSegment, point: Pos2) -> Pos2 {
    let min_x = seg.start.x.min(seg.end.x);
    let max_x = seg.start.x.max(seg.end.x);
    let min_y = seg.start.y.min(seg.end.y);
    let max_y = seg.start.y.max(seg.end.y);
    if (seg.start.x - seg.end.x).abs() <= 0.5 {
        Pos2::new(seg.start.x, snap_world_pos(point).y.clamp(min_y, max_y))
    } else if (seg.start.y - seg.end.y).abs() <= 0.5 {
        Pos2::new(snap_world_pos(point).x.clamp(min_x, max_x), seg.start.y)
    } else {
        snap_world_pos(point)
    }
}

impl Default for SchematicEditor {
    fn default() -> Self {
        Self {
            core: EditorCore::default(),
            generated_wiring_stats: DeferralStats::default(),
            viewport: Viewport {
                pan: egui::Vec2::new(40.0, 40.0),
                zoom: 1.0,
            },
            symbols: vec![],
            wire_segments: vec![],
            net_labels: vec![],
            junctions: vec![],
            no_connects: vec![],
            power_symbols: vec![],
            text_items: vec![],
            bus_paths: vec![],
            bus_entries: vec![],
            bus_chain_points: vec![],
            bus_chain_name: None,
            bus_delete_refusal: None,
            paste_ripper_skips: 0,
            pending_ripper: None,
            sheet_symbols: vec![],
            hier_ports: vec![],
            sheets: vec![SheetInfo::root()],
            active_sheet_id: crate::models::DEFAULT_SHEET_ID.to_string(),
            erc_markers: vec![],
            connectivity_pin_net: HashMap::new(),
            connectivity_net_names: HashMap::new(),
            selected_syms: HashSet::new(),
            selected_segments: HashSet::new(),
            selected_net_labels: HashSet::new(),
            selected_junctions: HashSet::new(),
            selected_no_connects: HashSet::new(),
            selected_power_symbols: HashSet::new(),
            selected_text_items: HashSet::new(),
            selected_bus_paths: HashSet::new(),
            selected_bus_entries: HashSet::new(),
            selected_erc_markers: HashSet::new(),
            selected_sheet_symbols: HashSet::new(),
            selected_hier_ports: HashSet::new(),
            selected_net_label: None,
            selected_junction: None,
            selected_no_connect: None,
            selected_power_symbol: None,
            selected_text_item: None,
            selected_bus_path: None,
            selected_bus_entry: None,
            selected_erc_marker: None,
            selected_sheet_symbol: None,
            selected_hier_port: None,
            selected_sym: None,
            selected_segment: None,
            dragging_sym: None,
            symbol_drag_moved_ids: None,
            primary_symbol_drag: None,
            annotation_move_snapshot: None,
            dragging_segment: None,
            dragging_annotation: None,
            wire_drag_from: None,
            dragging_sheet_symbol: None,
            dragging_hier_port: None,
            dragging_ripper: None,
            wire_chain_last: None,
            wire_chain_start_hier: None,
            wire_chain_net_hint: None,
            wire_chain_segment_start: None,
            drag_preview_routes: Vec::new(),
            drag_preview_suppressed: std::collections::BTreeSet::new(),
            box_select_start: None,
            box_select_current: None,
            tool: CanvasTool::default(),
            show_grid: true,
            snap_enabled: true,
            new_wire_net: DEFAULT_NET_NAME.to_string(),
            label_kind: crate::models::NetLabelKind::Local,
            port_direction: crate::models::PortDirection::Bidirectional,
            pending_navigate_to_sheet: None,
            place_sheet_symbol_child: None,
            hovered_sym: None,
            pending_zoom_fit: true,
            pending_zoom_frame: None,
            screen_rect: None,
            field_rects: Vec::new(),
            cursor_world: None,
            erc_marker_index: None,
            place_request: None,
            selection_filter: SelectionFilter::default(),
            canvas_has_focus: false,
            clipboard: None,
            ghost_overlay: None,
            pending_edit_snapshot: None,
            undo_corrections: Vec::new(),
            history_epoch_base: 0,
            core_synced_snapshot: None,
            core_synced_sheets: Vec::new(),
            last_core_error: None,
            rejected_publish: None,
            symbol_gesture_before: None,
            generated_warnings: Vec::new(),
            repair_events: Vec::new(),
            noted_removals: std::collections::VecDeque::new(),
            landing_selection: None,
            unplaced_terminals: Vec::new(),
            remote_glow: RemoteGlow::default(),
        }
    }
}

impl SchematicEditor {
    /// Drop every piece of per-design state before another design is loaded.
    ///
    /// Rebuilt from `Default` so a field added later is reset automatically,
    /// and only genuine cross-design *preferences* (grid, snap, active tool,
    /// selection filter, annotation defaults) are carried over. A
    /// hand-maintained clear list is precisely what let one design's canonical
    /// `core` document survive into the next: `commit_projection` exports the
    /// stale core and flushes the new sheet onto it, so the previous design's
    /// sheets, buses, and hierarchy got written into the design that replaced
    /// it (tokito#327). Callers must run this on EVERY open path, before
    /// either the stored-document or legacy-view branch.
    pub fn reset_for_design_open(&mut self) {
        let show_grid = self.show_grid;
        let snap_enabled = self.snap_enabled;
        let tool = self.tool;
        let selection_filter = self.selection_filter;
        let label_kind = self.label_kind;
        let port_direction = self.port_direction;
        let history_epoch_base = self.history_epoch() + 1;

        *self = Self::default();

        self.history_epoch_base = history_epoch_base;
        self.show_grid = show_grid;
        self.snap_enabled = snap_enabled;
        self.tool = tool;
        self.selection_filter = selection_filter;
        self.label_kind = label_kind;
        self.port_direction = port_direction;
    }

    /// Where the person is and what they hold, to carry over a reload of the
    /// SAME design. Never for another design (tokito#327).
    pub fn take_place(&self) -> CanvasPlace {
        CanvasPlace {
            sheet: self.active_sheet_id.clone(),
            viewport: self.viewport.clone(),
            screen_rect: self.screen_rect,
            pending_zoom_fit: self.pending_zoom_fit,
            pending_zoom_frame: self.pending_zoom_frame,
            selected_syms: self.selected_syms.clone(),
            selected_segments: self.selected_segments.clone(),
            selected_net_labels: self.selected_net_labels.clone(),
            selected_junctions: self.selected_junctions.clone(),
            selected_no_connects: self.selected_no_connects.clone(),
            selected_power_symbols: self.selected_power_symbols.clone(),
            selected_text_items: self.selected_text_items.clone(),
            selected_bus_paths: self.selected_bus_paths.clone(),
            selected_bus_entries: self.selected_bus_entries.clone(),
            selected_sheet_symbols: self.selected_sheet_symbols.clone(),
            selected_hier_ports: self.selected_hier_ports.clone(),
            selected_net_label: self.selected_net_label,
            selected_junction: self.selected_junction,
            selected_no_connect: self.selected_no_connect,
            selected_power_symbol: self.selected_power_symbol,
            selected_text_item: self.selected_text_item,
            selected_bus_path: self.selected_bus_path,
            selected_bus_entry: self.selected_bus_entry,
            selected_sheet_symbol: self.selected_sheet_symbol,
            selected_hier_port: self.selected_hier_port,
            selected_sym: self.selected_sym,
            selected_segment: self.selected_segment,
            new_wire_net: self.new_wire_net.clone(),
            place_request: self.place_request.clone(),
            clipboard: self.clipboard.clone(),
            place_sheet_symbol_child: self.place_sheet_symbol_child.clone(),
        }
    }

    /// Put `place` back on the reloaded document. What is held is kept even
    /// when its sheet is gone; camera and selection only when it is not.
    pub fn restore_place(&mut self, place: CanvasPlace) {
        self.new_wire_net = place.new_wire_net;
        self.place_request = place.place_request;
        self.clipboard = place.clipboard;
        let sheets = &self.sheets;
        let has_sheet = |id: &str| sheets.iter().any(|sheet| sheet.id == id);
        self.place_sheet_symbol_child = place.place_sheet_symbol_child.filter(|id| has_sheet(id));
        if !has_sheet(&place.sheet) {
            return;
        }
        if self.active_sheet_id != place.sheet {
            if let Ok(document) = self.core.export_v2() {
                super::sheets::hydrate_navigated_sheet(self, &document, &place.sheet);
                self.refresh_wire_connectivity();
                self.accept_derived_projection_baseline();
            }
        }
        // After the sheet change, which asks for a zoom fit.
        self.viewport = place.viewport;
        self.screen_rect = place.screen_rect;
        self.pending_zoom_fit = place.pending_zoom_fit;
        self.pending_zoom_frame = place.pending_zoom_frame;
        self.selected_syms = place.selected_syms;
        self.selected_segments = place.selected_segments;
        self.selected_net_labels = place.selected_net_labels;
        self.selected_junctions = place.selected_junctions;
        self.selected_no_connects = place.selected_no_connects;
        self.selected_power_symbols = place.selected_power_symbols;
        self.selected_text_items = place.selected_text_items;
        self.selected_bus_paths = place.selected_bus_paths;
        self.selected_bus_entries = place.selected_bus_entries;
        self.selected_sheet_symbols = place.selected_sheet_symbols;
        self.selected_hier_ports = place.selected_hier_ports;
        self.selected_net_label = place.selected_net_label;
        self.selected_junction = place.selected_junction;
        self.selected_no_connect = place.selected_no_connect;
        self.selected_power_symbol = place.selected_power_symbol;
        self.selected_text_item = place.selected_text_item;
        self.selected_bus_path = place.selected_bus_path;
        self.selected_bus_entry = place.selected_bus_entry;
        self.selected_sheet_symbol = place.selected_sheet_symbol;
        self.selected_hier_port = place.selected_hier_port;
        self.selected_sym = place.selected_sym;
        self.selected_segment = place.selected_segment;
        self.prune_selection();
    }
}

/// A signal net whose pin bounding-box spans more than this many grids is
/// connected by net label instead of drawn wires (#160 Phase 1) — a genuinely
/// sheet-crossing net drawn as copper is spaghetti.
///
/// Derived from the auto-layout's own column gap rather than picked
/// independently: the layout places connected parts one column apart, so a
/// fixed 8-grid budget was smaller than a SINGLE column step once a symbol's
/// body was included (a 16-pin USB-C receptacle is ~10 grids wide on its own).
/// Every multi-part net therefore became labels and the schematic came out
/// with no drawn connections at all. Three columns keeps neighbourly nets as
/// real wires while still labelling the long hauls. Routing them is safe now
/// that the core A* router avoids symbol bodies — the tangle this threshold
/// was written to prevent was a property of the deleted native geometry layer.
/// The wire-vs-label span budget now lives in `generated_wiring` next to the
/// rest of the generated-drawing decisions (board #540); test-only (see
/// `generated_far_multi_pin_net_connects_by_name`) — production code reads
/// the threshold straight from `generated_wiring::NEAR_NET_SPAN_GRIDS`, so
/// this alias is declared right next to its one test use rather than here.
const NAMED_TERMINAL_ATTACH_RADIUS: f32 = GRID_PX;
pub(super) const DEFAULT_NET_NAME: &str = "NET";
/// The namespace a new named net's id is derived from (`net_id_for_name`).
const NAMED_NET_NS: Uuid = Uuid::from_u128(0x45ea_5972_a7c8_4d83_8c8b_743c_ad09_85a9);

/// How a generated batch should be rendered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GeneratedWiring {
    /// Classify per net: copper where it reads well, by-name where it does not.
    Auto,
    /// Force every net by name — the pre-#540 rendering, kept as the
    /// electrical baseline the wired result must match.
    LabelsOnly,
}

/// Normalized integer geometry of a wire run, orientation-independent.
type SegmentGeometryKey = ((i64, i64), (i64, i64));

fn segment_geometry_key(seg: &WireSegment) -> SegmentGeometryKey {
    let a = (seg.start.x.round() as i64, seg.start.y.round() as i64);
    let b = (seg.end.x.round() as i64, seg.end.y.round() as i64);
    if a <= b {
        (a, b)
    } else {
        (b, a)
    }
}

/// What an append to `wire_segments` actually did.
#[derive(Default)]
struct AppendedCopper {
    /// Segments that are now on the canvas because of this call.
    added: Vec<WireSegment>,
    /// Anchors folded onto an already-present identical segment.
    anchors_merged: usize,
    /// Segments refused because identical copper already carries a different
    /// net — appending would have shorted them.
    refused: usize,
}

impl AppendedCopper {
    /// Did this append change the canvas at all?
    fn changed(&self) -> bool {
        !self.added.is_empty() || self.anchors_merged > 0
    }
}

/// Deterministic winner among several naming acts landing on the SAME net
/// (tokito#504 M2 review round) — ported faithfully from the deleted
/// `src/connectivity/rebuild.rs`'s `pick_display_name` (net_name.rs's
/// `sanitize_net_name` is not re-ported: every candidate here already comes
/// from a trimmed, non-empty `NetLabel`/`PowerSymbol` name, not raw
/// user/document input). Priority: a power-style name (GND/VCC or anything
/// starting with `+`/`-`) beats any other non-"NET"-prefixed name, which
/// beats a "NET"-prefixed one; ties break by shortest name, then
/// alphabetically. This is master's exact rule — the pre-core native engine
/// recomputed it fresh from every label/power touching a net on every
/// refresh, with no memory of which act "happened last". Restoring it here
/// (instead of "whichever act `sync_naming_acts` iterates last wins") is
/// what makes a net with two disagreeing acts settle on ONE name forever,
/// rather than toggling between them on every refresh.
fn pick_net_display_name(candidates: &std::collections::BTreeSet<String>) -> Option<String> {
    fn score(s: &str) -> u8 {
        let u = s.to_ascii_uppercase();
        if u == "GND" || u == "VCC" || u.starts_with('+') || u.starts_with('-') {
            0
        } else if !u.starts_with("NET") {
            1
        } else {
            2
        }
    }
    let mut ranked: Vec<&String> = candidates.iter().collect();
    ranked.sort_by(|a, b| {
        score(a)
            .cmp(&score(b))
            .then_with(|| a.len().cmp(&b.len()))
            .then_with(|| a.cmp(b))
    });
    ranked.first().map(|s| (*s).clone())
}

fn looks_like_power_net(name: &str) -> bool {
    let n = name.trim().to_ascii_uppercase();
    n == "VCC"
        || n == "VDD"
        || n == "VEE"
        || n == "VSS"
        || n == "GND"
        || n == "GROUND"
        || n.starts_with('+')
        || n.starts_with('-')
        || n.ends_with("V")
}

/// Cardinal core `Orientation` for a native world-space direction vector. Native
/// world y increases downward, matching core's convention (Up = -y, Down = +y).
fn core_dir_to_v2(d: crate::core::PortDirection) -> crate::models::PortDirection {
    use crate::core::PortDirection as C;
    use crate::models::PortDirection as V;
    match d {
        C::Input => V::Input,
        C::Output => V::Output,
        C::Bidirectional => V::Bidirectional,
        C::Passive => V::Passive,
    }
}

fn terminal_net_matches(segment_net: &str, terminal_net: &str) -> bool {
    let segment_net = segment_net.trim();
    let terminal_net = terminal_net.trim();
    segment_net.is_empty()
        || terminal_net.is_empty()
        || segment_net.eq_ignore_ascii_case(terminal_net)
}

impl SchematicEditor {
    pub fn projection(&self) -> EditorProjection<'_> {
        EditorProjection {
            symbols: &self.symbols,
            wire_segments: &self.wire_segments,
            net_labels: &self.net_labels,
            junctions: &self.junctions,
            no_connects: &self.no_connects,
            power_symbols: &self.power_symbols,
            text_items: &self.text_items,
            sheet_symbols: &self.sheet_symbols,
            hier_ports: &self.hier_ports,
        }
    }

    pub fn select_tool(&mut self, tool: CanvasTool) {
        match tool {
            CanvasTool::NetLabel => {
                self.label_kind = crate::models::NetLabelKind::Local;
                if self.new_wire_net.trim().is_empty() || looks_like_power_net(&self.new_wire_net) {
                    self.new_wire_net = DEFAULT_NET_NAME.to_string();
                }
            }
            CanvasTool::SheetPort => {
                if self.new_wire_net.trim().is_empty() || looks_like_power_net(&self.new_wire_net) {
                    self.new_wire_net = DEFAULT_NET_NAME.to_string();
                }
            }
            CanvasTool::Power => {
                self.new_wire_net = "VCC".to_string();
            }
            _ => {}
        }
        self.tool = tool;
    }

    pub fn snapshot(&self) -> CanvasSnapshot {
        CanvasSnapshot {
            symbols: self.symbols.clone(),
            wire_segments: self.wire_segments.clone(),
            net_labels: self.net_labels.clone(),
            junctions: self.junctions.clone(),
            no_connects: self.no_connects.clone(),
            power_symbols: self.power_symbols.clone(),
            text_items: self.text_items.clone(),
            bus_paths: self.bus_paths.clone(),
            bus_entries: self.bus_entries.clone(),
            sheet_symbols: self.sheet_symbols.clone(),
            hier_ports: self.hier_ports.clone(),
        }
    }

    pub fn restore_snapshot(&mut self, snap: CanvasSnapshot) {
        self.symbols = snap.symbols;
        self.wire_segments = snap.wire_segments;
        self.net_labels = snap.net_labels;
        self.junctions = snap.junctions;
        self.no_connects = snap.no_connects;
        self.power_symbols = snap.power_symbols;
        self.text_items = snap.text_items;
        self.bus_paths = snap.bus_paths;
        self.bus_entries = snap.bus_entries;
        self.sheet_symbols = snap.sheet_symbols;
        self.hier_ports = snap.hier_ports;
        self.prune_selection();
    }

    pub fn before_edit(&mut self) {
        // A new discrete edit starts from authored geometry, not a held
        // pointer's temporary projection.
        self.cancel_primary_symbol_drag();
        if self.pending_edit_snapshot.is_none() {
            self.pending_edit_snapshot = Some(self.snapshot());
        }
    }

    pub fn discard_last_undo_snapshot_if(&mut self, snap: &CanvasSnapshot) {
        if self
            .pending_edit_snapshot
            .as_ref()
            .is_some_and(|pending| pending.content_eq(snap))
        {
            self.pending_edit_snapshot = None;
        }
    }

    /// Publish the active render projection through the canonical command
    /// stack. On adapter/validation failure, roll the projection back to the
    /// last valid core revision.
    ///
    /// This is the closing publish of an edit, so it also reports a publish
    /// rejected earlier in the same edit (tokito#673). That rejection already
    /// rolled the projection back, so what is left may well be a no-op that
    /// would otherwise "succeed" while the edit's content is gone.
    pub fn commit_projection(&mut self) -> bool {
        if let Some(error) = self.rejected_publish.take() {
            self.cancel_primary_symbol_drag();
            self.core.discard_pending_stage();
            self.last_core_error = Some(error);
            self.pending_edit_snapshot = None;
            self.restore_projection_from_core();
            return false;
        }
        self.commit_projection_with_mode(true)
    }

    /// Whether a publish was rejected earlier in the current edit and has not
    /// been reported yet; the next [`Self::commit_projection`] reports it.
    pub fn has_rejected_publish(&self) -> bool {
        self.rejected_publish.is_some()
    }

    /// Record a publish rejection nobody reported yet. The first one wins: it
    /// is the rollback that discarded the edit's content.
    fn record_rejected_publish(&mut self, error: String) {
        self.rejected_publish.get_or_insert(error);
    }

    /// Refuse a publish because the current edit already had one rejected
    /// (tokito#673): publishing on top of the rolled-back projection would
    /// change the canonical document for an edit that is going to be
    /// reported as rejected.
    fn refuse_after_rejected_publish(&mut self) -> bool {
        match self.rejected_publish.clone() {
            Some(error) => {
                self.last_core_error = Some(error);
                true
            }
            None => false,
        }
    }

    /// Validate the current committed edit without refreshing display geometry
    /// or publishing diagnostic/catalog enrichment back as another edit (#953).
    /// Pending inspector edits still commit through the ordinary command path.
    pub fn validation_document(&mut self) -> Result<crate::models::SchematicDocument, String> {
        // Explicit verification can run from the command palette while the
        // primary button is still held. Settle the unpublished drag first;
        // preserve any unrelated projection edits that predated that capture.
        self.cancel_primary_symbol_drag();
        if !self.commit_projection() {
            return Err(self
                .last_core_error()
                .unwrap_or("The current edit could not be committed")
                .to_owned());
        }
        self.core.export_v2().map_err(|error| error.to_string())
    }

    /// Publish the active canvas without re-hydrating wire geometry from core,
    /// and without adding a user-visible undo step (tokito#667 Phase 2
    /// regression fix — see `EditorCore::stage_v2`). Its only caller is
    /// `stage_projection_for_gesture`: this is the gesture-start staging seam,
    /// not a user edit, so it must not land as its own undo step — one Ctrl+Z
    /// after an AI apply or a rotate/mirror must return all the way to the
    /// pre-batch state, not stop on a "placed but unwired" intermediate.
    pub fn commit_projection_in_place(&mut self) -> bool {
        self.commit_projection_with_mode(false)
    }

    fn commit_projection_with_mode(&mut self, reload_from_core: bool) -> bool {
        // `reload_from_core` doubles as "this is a real, undoable user edit"
        // (`commit_projection`, mode=true) vs. "this is the non-undoable
        // gesture-start staging seam" (`commit_projection_in_place`,
        // mode=false) — the two calls are 1:1 today (see the doc comments
        // above), so one flag carries both without a second parameter.
        let undoable = reload_from_core;
        // A self-committing symbol gesture already published its geometry and
        // re-projected. If nothing has changed since, this commit is a no-op —
        // publishing again would add a spurious second undo step (plan §3: one
        // gesture is one transaction).
        //
        // EXCEPT while a stage is still pending (tokito#667 Phase 2 regression
        // fix): `stage_projection_for_gesture` can leave the live projection
        // matching `core_synced_snapshot` (e.g. an AI `AddInstance` that
        // needed no move/rotate to resolve, so `publish_symbol_transforms`
        // took its own no-op early return and re-synced) while the staged
        // edit itself has never become a real, undoable commit. Skipping the
        // publish below in that case would strand it — permanently
        // un-undoable, since nothing else will ever fold it in. See
        // `EditorCore::has_pending_stage`.
        if self.core_synced_snapshot.as_ref().is_some_and(|synced| {
            self.snapshot().content_eq(synced)
                && self
                    .wire_segments
                    .iter()
                    .zip(&synced.wire_segments)
                    .all(|(wire, saved)| wire.net_id == saved.net_id)
                && self.sheets == self.core_synced_sheets
        }) && !self.core.has_pending_stage()
        {
            self.pending_edit_snapshot = None;
            self.last_core_error = None;
            return true;
        }
        self.sync_naming_acts();
        let stable_selection = self.stable_selection();
        let mut staged = match self.core.export_v2() {
            Ok(document) => document,
            Err(error) => {
                let message = format!("could not export the canonical schematic: {error}");
                tracing::error!(%error, "could not stage schematic projection");
                if !undoable {
                    self.record_rejected_publish(message.clone());
                }
                self.last_core_error = Some(message);
                self.pending_edit_snapshot = None;
                self.restore_projection_from_core();
                return false;
            }
        };
        super::sheets::flush_projection_to_v2(self, &mut staged, &HashMap::new());
        if staged.sheets.len() > 1 {
            if let Some(trial_doc) = self.core.trial_v2_after_staged(&staged) {
                if let Some(error) = local_join_guard::refused_local_join(
                    self.core.document(),
                    &trial_doc,
                    &self.active_sheet_id,
                ) {
                    if !undoable {
                        self.record_rejected_publish(error.clone());
                    }
                    self.last_core_error = Some(error);
                    self.pending_edit_snapshot = None;
                    self.restore_projection_from_core();
                    return false;
                }
            }
        }
        let published = if undoable {
            self.core.commit_v2(&staged)
        } else {
            self.core.stage_v2(&staged)
        };
        match published {
            Ok(()) => {
                let continue_wire_chain =
                    self.wire_chain_segment_start.is_some() && self.wire_chain_last.is_some();
                self.last_core_error = None;
                self.pending_edit_snapshot = None;
                if reload_from_core {
                    self.restore_projection_from_core();
                } else {
                    // Skips the wire-geometry reload (see doc comment on
                    // `commit_projection_in_place`) but still needs the same
                    // one authoritative post-commit connectivity refresh
                    // `restore_projection_from_core` performs.
                    self.refresh_wire_connectivity();
                }
                self.restore_stable_selection(stable_selection);
                if continue_wire_chain {
                    self.wire_chain_segment_start = Some(self.wire_segments.len());
                }
                true
            }
            Err(error) => {
                tracing::error!(%error, "rejected invalid schematic projection");
                for seg in &self.wire_segments {
                    let dx = (seg.start.x - seg.end.x).abs();
                    let dy = (seg.start.y - seg.end.y).abs();
                    if dx >= 0.5 && dy >= 0.5 {
                        tracing::error!(
                            id = %seg.id,
                            net = %seg.net,
                            start = ?seg.start,
                            end = ?seg.end,
                            start_pin = ?seg.start_pin,
                            end_pin = ?seg.end_pin,
                            "diagonal wire segment in rejected projection"
                        );
                    }
                }
                // The staging seam's caller swallows this result, so the edit
                // that staged must learn of it at its closing commit. An
                // undoable commit reports to its own caller directly.
                if !undoable {
                    self.record_rejected_publish(error.to_string());
                }
                self.last_core_error = Some(error.to_string());
                self.pending_edit_snapshot = None;
                self.restore_projection_from_core();
                false
            }
        }
    }

    /// Commit symbol transforms (move / rotate / mirror / multi-drag) as one
    /// undoable core transaction. Alias for `Self::publish_symbol_transforms`
    /// kept for the interactive drag-release call site.
    ///
    /// A pointer or keyboard move is a whole edit whose caller reports the
    /// outcome from `last_core_error`, so it also settles any rejection its
    /// gesture recorded rather than leaving it for an unrelated later commit.
    pub fn commit_symbol_transforms(&mut self) -> bool {
        let published = self.publish_symbol_transforms();
        self.rejected_publish = None;
        published
    }

    /// Diff the gesture projection against the canonical document, package the
    /// changed symbols' transforms plus a per-affected-net reroute + junction
    /// inference + simplify as ONE core transaction (the P0 `commit_drag`
    /// order), then re-project. Connectivity comes only from stable anchors —
    /// no geometry-derived repair runs here (plan §2, §3).
    fn publish_symbol_transforms(&mut self) -> bool {
        let stable_selection = self.stable_selection();
        self.clear_drag_preview();
        let moved_ids = self.symbol_drag_moved_ids.take();
        let primary = self.primary_symbol_drag.take();
        let before = self.symbol_gesture_before.take();
        self.pending_edit_snapshot = None;
        self.dragging_sym = None;

        if self.refuse_after_rejected_publish() {
            self.restore_refused_gesture(primary, before);
            self.restore_stable_selection(stable_selection);
            return false;
        }

        if let Some(drag) = primary.as_ref() {
            let moved = moved_ids.as_ref().is_some_and(|ids| {
                // A gesture mutates positions in place; any projection
                // replacement would have invalidated its owner.
                drag.before
                    .symbols
                    .iter()
                    .zip(&self.symbols)
                    .any(|(before, after)| {
                        ids.contains(&before.uid)
                            && before.uid == after.uid
                            && (before.pos != after.pos
                                || before.rotation_deg != after.rotation_deg
                                || before.mirror != after.mirror)
                    })
            });
            let current = self.primary_symbol_drag_is_current(drag);
            if !current || !moved {
                if current {
                    self.last_core_error = None;
                }
                self.restore_refused_primary_drag(primary);
                self.restore_stable_selection(stable_selection);
                return false;
            }
        }

        let sheet = crate::core::SheetId::new(self.active_sheet_id.clone());
        let mut moves: Vec<(crate::core::SymbolId, crate::core::Point)> = Vec::new();
        let mut transform: Vec<crate::core::Command> = Vec::new();
        let mut changed: Vec<crate::core::SymbolId> = Vec::new();
        let mut non_canonical = false;

        for symbol in &self.symbols {
            let id = crate::core::SymbolId::new(symbol.uid);
            let Some(core_symbol) = self.core.document().symbol(id) else {
                non_canonical = true;
                continue;
            };
            let position =
                crate::core::Point::new(symbol.pos.x.round() as i64, symbol.pos.y.round() as i64);
            let rotation = crate::core::Rotation::from_quarter_turns(
                (symbol.rotation_deg / 90.0).round() as i64,
            );
            let mirror = match symbol.mirror {
                crate::models::MirrorMode::None => crate::core::Mirror::None,
                crate::models::MirrorMode::X => crate::core::Mirror::X,
                crate::models::MirrorMode::Y => crate::core::Mirror::Y,
            };
            let mut touched = false;
            if core_symbol.position != position {
                moves.push((id, position));
                touched = true;
            }
            if core_symbol.rotation != rotation {
                transform.push(crate::core::Command::RotateSymbol {
                    sheet: sheet.clone(),
                    symbol: id,
                    rotation,
                });
                touched = true;
            }
            if core_symbol.mirror != mirror {
                transform.push(crate::core::Command::MirrorSymbol {
                    sheet: sheet.clone(),
                    symbol: id,
                    mirror,
                });
                touched = true;
            }
            if touched {
                changed.push(id);
            }
        }

        // A freshly staged (not-yet-canonical) symbol cannot be expressed as an
        // incremental transform; fall back to a full validated document publish.
        //
        // tokito#667 Phase 2 — this exit is now reached only where it is
        // EQUIVALENT to the gesture exit below, and it says so out loud when
        // it is not. `prepare_wires_for_symbol_move` (the one gesture-start
        // seam, called by the pointer drag and by every programmatic
        // transform) publishes a not-yet-canonical projection first, so by the
        // time a gesture reaches here every symbol is canonical — except on a
        // sheet with no copper, where staging is deliberately skipped. There,
        // the two exits do provably the same thing: `commit_symbol_gesture`'s
        // reroute stage has no net to reroute and its single-pin terminal
        // stage has no wire path to rebuild, leaving only the junction
        // inference + simplify that `commit_v2` runs for itself. (Where they
        // still differ, this exit is the SAFER one: it publishes the whole
        // projection, so field edits and wire edits an AI batch made before
        // the layout pass are not thrown away by the re-projection.)
        //
        // Reaching here with copper on the sheet means some transform entry
        // point mutated symbol geometry without opening a gesture, which is
        // exactly the asymmetry this phase removed — so it is an error, not a
        // silent fallback. `input_harness::symbol_move_reroutes_on_both_paths_667`
        // is the end-to-end guard.
        if non_canonical {
            if self.core.sheet_has_copper(&sheet) {
                tracing::error!(
                    sheet = %self.active_sheet_id,
                    "symbol transform published with a non-canonical projection on a sheet \
                     that has copper: this gesture skipped `prepare_wires_for_symbol_move`, \
                     so its wires will NOT be rerouted (tokito#667)"
                );
            }
            // This exit must still PUBLISH — that is the whole basis of the
            // equivalence argued above. Returning without committing leaves the
            // move in the projection only, so core never sees it and the next
            // re-projection reverts it. Guarded by
            // `input_harness::non_canonical_exit_matches_the_gesture_exit_without_copper_667`.
            let ok = self.commit_projection();
            if !ok {
                // `commit_projection` rolled the whole projection back to
                // core, content included, and a programmatic caller may
                // swallow this result (tokito#673).
                if let Some(error) = self.last_core_error.clone() {
                    self.record_rejected_publish(error);
                }
                if primary.is_some() {
                    self.restore_refused_primary_drag(primary);
                }
            }
            self.restore_stable_selection(stable_selection);
            return ok;
        }

        if moves.is_empty() && transform.is_empty() {
            self.restore_refused_primary_drag(primary);
            self.restore_stable_selection(stable_selection);
            return false;
        }

        if !moves.is_empty() {
            transform.insert(0, crate::core::Command::MoveSymbols(moves));
        }

        let transaction_started = std::time::Instant::now();
        match self.core.commit_symbol_gesture(&sheet, transform, &changed) {
            Ok(()) => {
                let transaction_elapsed = transaction_started.elapsed();
                let projection_started = std::time::Instant::now();
                self.last_core_error = None;
                self.restore_projection_from_core();
                self.restore_stable_selection(stable_selection);
                tracing::trace!(
                    moved_symbols = changed.len(),
                    transaction_us = transaction_elapsed.as_micros() as u64,
                    projection_us = projection_started.elapsed().as_micros() as u64,
                    "symbol gesture committed"
                );
                true
            }
            Err(error) => {
                tracing::error!(%error, "rejected symbol transform transaction");
                self.last_core_error = Some(error.to_string());
                // Only the transform is refused: the projection goes back to
                // where the gesture opened, so content the edit placed before
                // it (staged or not) is kept, unmoved (tokito#673).
                self.restore_refused_gesture(primary, before);
                self.restore_stable_selection(stable_selection);
                false
            }
        }
    }

    /// Undo a refused symbol gesture. A pointer drag goes back to its own
    /// capture. A programmatic gesture goes back to the projection it opened
    /// on (after staging), which keeps every edit made before it; only a
    /// gesture that never opened through `prepare_wires_for_symbol_move`
    /// falls back to the canonical document.
    fn restore_refused_gesture(
        &mut self,
        primary: Option<PrimarySymbolDrag>,
        before: Option<CanvasSnapshot>,
    ) {
        match (primary, before) {
            (Some(drag), _) => self.restore_refused_primary_drag(Some(drag)),
            (None, Some(before)) => {
                self.restore_snapshot(before);
                self.apply_core_connectivity_projection();
            }
            (None, None) => self.restore_projection_from_core(),
        }
    }

    pub fn last_core_error(&self) -> Option<&str> {
        self.last_core_error.as_deref()
    }

    /// Take the generated-wiring pass's refusals. See `generated_warnings`.
    pub fn take_generated_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.generated_warnings)
    }

    /// Terminals that could not be seated anywhere legal, so their pins are off
    /// their net. See `unplaced_terminals` (tokito#693).
    ///
    /// Deliberately a borrow, not a take: this is standing evidence of an
    /// unfinished design, not a one-shot notification.
    pub fn unplaced_terminals(&self) -> &[UnplacedTerminal] {
        &self.unplaced_terminals
    }

    /// Forget the refusals whose pins have since reached their net — by hand,
    /// by a later batch, by an undo of whatever crowded them out (tokito#693).
    ///
    /// A record earns its retirement only when EVERY pin it covers is on a net
    /// whose name matches: a rail cluster whose trunk survived still has all
    /// its pins wired to each other and none of them on `GND`, which is
    /// exactly the state the record exists to report. A pin whose symbol has
    /// been deleted is dropped too — there is no longer anything to wire.
    pub fn retire_terminated_pins(&mut self) {
        let pin_net = &self.connectivity_pin_net;
        let net_names = &self.connectivity_net_names;
        let symbols = &self.symbols;
        self.unplaced_terminals.retain(|entry| {
            let live: Vec<&(String, String)> = entry
                .pins
                .iter()
                .filter(|(ref_des, _)| symbols.iter().any(|sym| sym.ref_des == *ref_des))
                .collect();
            if live.is_empty() {
                return false;
            }
            !live.iter().all(|pin| {
                pin_net
                    .get(*pin)
                    .and_then(|net_id| net_names.get(net_id))
                    .is_some_and(|name| name.eq_ignore_ascii_case(&entry.net))
            })
        });
    }

    /// The symbol and wire selection an edit keeps across its re-projection.
    /// Hydrating from core clears every selection; the commit paths that
    /// should not lose the user's symbol and wire picks capture them here and
    /// put them back with [`Self::restore_stable_selection`].
    fn stable_selection(&self) -> StableSelection {
        StableSelection {
            symbols: self.selected_syms.clone(),
            symbol: self.selected_sym,
            segments: self.selected_segments.clone(),
            segment: self.selected_segment,
        }
    }

    /// Put back a [`StableSelection`], keeping only the IDs still on the
    /// active sheet. Keyed by stable ID, a renamed symbol stays selected.
    fn restore_stable_selection(&mut self, selection: StableSelection) {
        self.selected_syms = selection.symbols;
        self.selected_sym = selection.symbol;
        self.selected_segments = selection.segments;
        self.selected_segment = selection.segment;
        retain_present(
            &self.symbols,
            &mut self.selected_syms,
            &mut self.selected_sym,
        );
        retain_present(
            &self.wire_segments,
            &mut self.selected_segments,
            &mut self.selected_segment,
        );
    }

    /// Forget selected IDs that are no longer on the active sheet
    /// (deleted or undone). Everything still present stays selected.
    pub(super) fn prune_selection(&mut self) {
        retain_present(
            &self.symbols,
            &mut self.selected_syms,
            &mut self.selected_sym,
        );
        retain_present(
            &self.wire_segments,
            &mut self.selected_segments,
            &mut self.selected_segment,
        );
        retain_present(
            &self.net_labels,
            &mut self.selected_net_labels,
            &mut self.selected_net_label,
        );
        retain_present(
            &self.junctions,
            &mut self.selected_junctions,
            &mut self.selected_junction,
        );
        retain_present(
            &self.no_connects,
            &mut self.selected_no_connects,
            &mut self.selected_no_connect,
        );
        retain_present(
            &self.power_symbols,
            &mut self.selected_power_symbols,
            &mut self.selected_power_symbol,
        );
        retain_present(
            &self.text_items,
            &mut self.selected_text_items,
            &mut self.selected_text_item,
        );
        retain_present(
            &self.bus_paths,
            &mut self.selected_bus_paths,
            &mut self.selected_bus_path,
        );
        retain_present(
            &self.bus_entries,
            &mut self.selected_bus_entries,
            &mut self.selected_bus_entry,
        );
        retain_present(
            &self.sheet_symbols,
            &mut self.selected_sheet_symbols,
            &mut self.selected_sheet_symbol,
        );
        retain_present(
            &self.hier_ports,
            &mut self.selected_hier_ports,
            &mut self.selected_hier_port,
        );
    }

    /// Stable ID of the symbol with reference designator `ref_des`.
    pub fn symbol_uid(&self, ref_des: &str) -> Option<Uuid> {
        self.symbols
            .iter()
            .find(|symbol| symbol.ref_des == ref_des)
            .map(|symbol| symbol.uid)
    }

    /// The symbol with stable ID `id` on the active sheet.
    pub fn symbol_by_id(&self, id: Uuid) -> Option<&Sym> {
        self.symbols.iter().find(|symbol| symbol.uid == id)
    }

    pub fn restore_projection_from_core(&mut self) {
        #[cfg(test)]
        super::core_runtime::whole_document_work::note();
        self.cancel_primary_symbol_drag();
        // A re-projection ends any open gesture's baseline.
        self.symbol_gesture_before = None;
        if let Ok(document) = self.core.export_v2() {
            let active_sheet = self.active_sheet_id.clone();
            super::sheets::hydrate_projection_from_v2(self, &document, &active_sheet);
        }
        // One authoritative connectivity refresh every time projection is
        // pulled from core — commit, undo/redo, sheet switch, design load
        // (tokito#504 M2): syncs anchored endpoints, projects core's junction
        // inference onto the canvas, and re-derives every net id/name + ERC
        // markers from the just-rebuilt core `ConnectivitySnapshot`. Before
        // M2 this ran from whatever the caller's own (now-deleted) native
        // engine had computed pre-commit against uncommitted geometry; core
        // only knows the last-committed document, so connectivity must be
        // (re)computed AFTER reload, not before.
        self.refresh_wire_connectivity_with_naming(false);
        // Mark the projection as matching the canonical document so an immediate
        // follow-up `commit_projection` (e.g. a batch caller after a
        // self-committing gesture) is a no-op instead of a second transaction.
        self.accept_derived_projection_baseline();
    }

    /// A completed save may enrich the unchanged document with BOM/part
    /// identities. Its already-adopted projection is derived state, not a new
    /// user command. Call only after publishing that exact saved document and
    /// proving no user edit happened while the save was in flight (#940).
    pub fn accept_derived_projection_baseline(&mut self) {
        self.core_synced_snapshot = Some(self.snapshot());
        self.core_synced_sheets = self.sheets.clone();
    }

    pub fn apply_core_connectivity_projection(&mut self) {
        let (pin_net, net_names) =
            super::net_sync::pin_and_net_names(&self.symbols, self.core.connectivity());
        self.connectivity_pin_net = pin_net;
        self.connectivity_net_names = net_names;
        super::live_erc::refresh_live_erc_markers(self);
    }

    pub fn clear_selection(&mut self) {
        self.selected_syms.clear();
        self.selected_segments.clear();
        self.selected_net_labels.clear();
        self.selected_junctions.clear();
        self.selected_no_connects.clear();
        self.selected_power_symbols.clear();
        self.selected_text_items.clear();
        self.selected_bus_paths.clear();
        self.selected_bus_entries.clear();
        self.selected_erc_markers.clear();
        self.selected_sym = None;
        self.selected_segment = None;
        self.selected_net_label = None;
        self.selected_junction = None;
        self.selected_no_connect = None;
        self.selected_power_symbol = None;
        self.selected_text_item = None;
        self.selected_bus_path = None;
        self.selected_bus_entry = None;
        self.selected_erc_marker = None;
        self.selected_sheet_symbols.clear();
        self.selected_hier_ports.clear();
        self.selected_sheet_symbol = None;
        self.selected_hier_port = None;
    }

    /// Marquee / Ctrl+A: select all schematic items on the active sheet.
    pub fn select_all(&mut self) {
        self.clear_selection();
        if self.selection_filter.allows_symbols() {
            for sym in &self.symbols {
                self.selected_syms.insert(sym.uid);
            }
            self.selected_sym = self.symbols.first().map(|s| s.uid);
        }
        if self.selection_filter.allows_wires() {
            for segment in &self.wire_segments {
                self.selected_segments.insert(segment.id);
            }
            self.selected_segment = self.selected_segments.iter().copied().next();
        }
        if self.selection_filter.allows_labels() {
            for item in &self.net_labels {
                self.selected_net_labels.insert(item.object_id());
            }
            self.selected_net_label = self.selected_net_labels.iter().copied().next();

            for item in &self.power_symbols {
                self.selected_power_symbols.insert(item.object_id());
            }
            self.selected_power_symbol = self.selected_power_symbols.iter().copied().next();
        }
        if self.selection_filter.allows_annotations() {
            for item in &self.junctions {
                self.selected_junctions.insert(item.object_id());
            }
            self.selected_junction = self.selected_junctions.iter().copied().next();

            for item in &self.no_connects {
                self.selected_no_connects.insert(item.object_id());
            }
            self.selected_no_connect = self.selected_no_connects.iter().copied().next();

            for item in &self.text_items {
                self.selected_text_items.insert(item.object_id());
            }
            self.selected_text_item = self.selected_text_items.iter().copied().next();

            for i in 0..self.erc_markers.len() {
                self.selected_erc_markers.insert(i);
            }
            self.selected_erc_marker = self.selected_erc_markers.iter().copied().next();
        }
        if self.selection_filter.allows_wires() {
            for item in &self.bus_paths {
                self.selected_bus_paths.insert(item.object_id());
            }
            self.selected_bus_path = self.selected_bus_paths.iter().copied().next();
            for item in &self.bus_entries {
                self.selected_bus_entries.insert(item.object_id());
            }
            self.selected_bus_entry = self.selected_bus_entries.iter().copied().next();
        }
    }

    pub fn has_selection(&self) -> bool {
        self.selection_count() > 0
    }

    /// Gather every selected object — symbols, wires, and all annotation kinds —
    /// into a typed clipboard payload (plan §7 P3). Shared by copy/cut and
    /// duplicate so both round-trip the full selection.
    fn selection_to_clipboard(&self) -> CanvasClipboard {
        let symbols: Vec<Sym> = self
            .symbols
            .iter()
            .filter(|s| self.selected_syms.contains(&s.uid))
            .cloned()
            .collect();
        let wire_segments: Vec<WireSegment> = self
            .wire_segments
            .iter()
            .filter(|segment| self.selected_segments.contains(&segment.id))
            .cloned()
            .collect();
        CanvasClipboard {
            symbols,
            wire_segments,
            net_labels: collect_selected(
                &self.net_labels,
                &self.selected_net_labels,
                self.selected_net_label,
            ),
            junctions: collect_selected(
                &self.junctions,
                &self.selected_junctions,
                self.selected_junction,
            ),
            no_connects: collect_selected(
                &self.no_connects,
                &self.selected_no_connects,
                self.selected_no_connect,
            ),
            power_symbols: collect_selected(
                &self.power_symbols,
                &self.selected_power_symbols,
                self.selected_power_symbol,
            ),
            text_items: collect_selected(
                &self.text_items,
                &self.selected_text_items,
                self.selected_text_item,
            ),
            bus_paths: collect_selected(
                &self.bus_paths,
                &self.selected_bus_paths,
                self.selected_bus_path,
            ),
            bus_entries: collect_selected(
                &self.bus_entries,
                &self.selected_bus_entries,
                self.selected_bus_entry,
            ),
        }
    }

    pub fn copy_selection(&mut self) -> bool {
        let clipboard = self.selection_to_clipboard();
        if clipboard.is_empty() {
            return false;
        }
        self.clipboard = Some(clipboard);
        true
    }

    pub fn paste_clipboard(&mut self) -> usize {
        let Some(cb) = self.clipboard.clone() else {
            return 0;
        };
        if cb.is_empty() {
            return 0;
        }
        self.before_edit();
        let nudge = paste_nudge();
        self.clear_selection();
        self.insert_clipboard_copy(&cb, nudge)
    }

    /// Insert a fresh, id-minted copy of every clipboard object shifted by
    /// `nudge`, re-anchoring pasted wires to the pasted symbols and selecting the
    /// new copies. Shared by paste (pointer nudge) and duplicate (+2 grid). The
    /// same relative offset is applied to every object so the pasted block keeps
    /// its internal geometry; fresh ids guarantee the copy is independent of the
    /// original (plan §7 P3).
    fn insert_clipboard_copy(&mut self, cb: &CanvasClipboard, nudge: Vec2) -> usize {
        // Old refdes → (new uid, new refdes): pasted wires re-anchor to the copies.
        let mut ref_map: HashMap<String, (Uuid, String)> = HashMap::new();
        let mut pasted = 0usize;

        for sym in &cb.symbols {
            let prefix: String = sym
                .ref_des
                .chars()
                .take_while(|c| c.is_ascii_alphabetic())
                .collect();
            let prefix = if prefix.is_empty() {
                "U".to_string()
            } else {
                prefix
            };
            let new_ref = crate::engine::util::next_refdes(&self.symbols, &prefix);
            let new_uid = Uuid::new_v4();
            ref_map.insert(sym.ref_des.clone(), (new_uid, new_ref.clone()));
            let mut dup = sym.clone();
            dup.uid = new_uid;
            dup.ref_des = new_ref.clone();
            dup.pos = snap_world_pos(dup.pos + nudge);
            self.selected_syms.insert(new_uid);
            self.symbols.push(dup);
            pasted += 1;
        }
        self.selected_sym = self
            .symbols
            .iter()
            .find(|s| self.selected_syms.contains(&s.uid))
            .map(|s| s.uid);

        // P5 buses: paste bus paths + rippers BEFORE wires so a pasted wire's
        // BusEntry anchor can be remapped onto the new ripper id.
        let mut bus_map: HashMap<Uuid, Uuid> = HashMap::new();
        for bus in &cb.bus_paths {
            let mut dup = bus.clone();
            dup.id = Uuid::new_v4();
            bus_map.insert(bus.id, dup.id);
            for edge in &mut dup.edges {
                edge.id = Uuid::new_v4();
                edge.start = snap_world_pos(edge.start + nudge);
                edge.end = snap_world_pos(edge.end + nudge);
            }
            self.selected_bus_paths.insert(dup.id);
            self.selected_bus_path = Some(dup.id);
            self.bus_paths.push(dup);
            pasted += 1;
        }

        // Old ripper id → new ripper id, for wire-anchor remapping below.
        let mut entry_map: HashMap<Uuid, Uuid> = HashMap::new();
        for entry in &cb.bus_entries {
            // A ripper is only representable together with its bus: if the bus
            // was not copied too, drop the ripper rather than paste a dangling
            // reference (core `BusEntryMissingBus`). The skip is counted so the
            // app can toast it — reachable via marquee, which selects a ripper
            // by its wire point without requiring its (usually sheet-spanning)
            // bus to be fully enclosed.
            let Some(&new_bus) = bus_map.get(&entry.bus) else {
                self.paste_ripper_skips += 1;
                continue;
            };
            let mut dup = entry.clone();
            dup.id = Uuid::new_v4();
            dup.bus = new_bus;
            dup.bus_point = snap_world_pos(dup.bus_point + nudge);
            dup.wire_point = snap_world_pos(dup.wire_point + nudge);
            entry_map.insert(entry.id, dup.id);
            self.selected_bus_entries.insert(dup.id);
            self.selected_bus_entry = Some(dup.id);
            self.bus_entries.push(dup);
            pasted += 1;
        }

        for seg in &cb.wire_segments {
            let mut seg = seg.clone();
            seg.id = Uuid::new_v4();
            // Hierarchy anchors on a pasted wire are remapped when their target
            // came along, and otherwise CLEARED here — explicitly, at paste. A
            // stale anchor must never reach the core, where it would silently
            // degrade to a Free node at commit and quietly drop the connection.
            for anchor in [&mut seg.start_hier, &mut seg.end_hier] {
                match anchor.as_ref() {
                    Some(crate::layout::canvas::HierAnchorRef::BusEntry(old)) => {
                        *anchor = entry_map
                            .get(old)
                            .map(|new| crate::layout::canvas::HierAnchorRef::BusEntry(*new));
                    }
                    // Sheet symbols and hierarchical ports are never carried by
                    // the clipboard, so any such anchor is stale by construction.
                    Some(_) => *anchor = None,
                    None => {}
                }
            }
            if let Some(ep) = seg.start_pin.as_mut() {
                if let Some((uid, nr)) = ref_map.get(&ep.ref_des) {
                    ep.sym_uid = *uid;
                    ep.ref_des = nr.clone();
                } else {
                    seg.start_pin = None;
                }
            }
            if let Some(ep) = seg.end_pin.as_mut() {
                if let Some((uid, nr)) = ref_map.get(&ep.ref_des) {
                    ep.sym_uid = *uid;
                    ep.ref_des = nr.clone();
                } else {
                    seg.end_pin = None;
                }
            }
            if seg.start_pin.is_none() {
                seg.start += nudge;
            }
            if seg.end_pin.is_none() {
                seg.end += nudge;
            }
            let id = seg.id;
            self.wire_segments.push(seg);
            self.selected_segments.insert(id);
            pasted += 1;
        }

        for label in &cb.net_labels {
            let mut label = label.clone();
            label.id = Uuid::new_v4();
            label.kicad_global_scope = false;
            label.pos = snap_world_pos(label.pos + nudge);
            self.selected_net_labels.insert(label.id);
            self.selected_net_label = Some(label.id);
            self.net_labels.push(label);
            pasted += 1;
        }

        for junction in &cb.junctions {
            let mut junction = junction.clone();
            junction.id = Uuid::new_v4();
            junction.pos = snap_world_pos(junction.pos + nudge);
            self.selected_junctions.insert(junction.id);
            self.selected_junction = Some(junction.id);
            self.junctions.push(junction);
            pasted += 1;
        }

        for no_connect in &cb.no_connects {
            let mut no_connect = no_connect.clone();
            no_connect.id = Uuid::new_v4();
            no_connect.pos = snap_world_pos(no_connect.pos + nudge);
            self.selected_no_connects.insert(no_connect.id);
            self.selected_no_connect = Some(no_connect.id);
            self.no_connects.push(no_connect);
            pasted += 1;
        }

        for power in &cb.power_symbols {
            let mut power = power.clone();
            power.id = Uuid::new_v4();
            power.pos = snap_world_pos(power.pos + nudge);
            self.selected_power_symbols.insert(power.id);
            self.selected_power_symbol = Some(power.id);
            self.power_symbols.push(power);
            pasted += 1;
        }

        for text in &cb.text_items {
            let mut text = text.clone();
            text.id = Uuid::new_v4();
            text.pos = snap_world_pos(text.pos + nudge);
            self.selected_text_items.insert(text.id);
            self.selected_text_item = Some(text.id);
            self.text_items.push(text);
            pasted += 1;
        }

        // The other kinds set theirs above; a wire alone is inspected too.
        if pasted == 1 {
            self.selected_segment = self.selected_segments.iter().next().copied();
        }
        self.refresh_wire_connectivity();
        pasted
    }

    pub fn selection_count(&self) -> usize {
        self.selected_syms.len()
            + selected_key_count(&self.selected_segments, self.selected_segment)
            + selected_key_count(&self.selected_net_labels, self.selected_net_label)
            + selected_key_count(&self.selected_junctions, self.selected_junction)
            + selected_key_count(&self.selected_no_connects, self.selected_no_connect)
            + selected_key_count(&self.selected_power_symbols, self.selected_power_symbol)
            + selected_key_count(&self.selected_text_items, self.selected_text_item)
            + selected_key_count(&self.selected_bus_paths, self.selected_bus_path)
            + selected_key_count(&self.selected_bus_entries, self.selected_bus_entry)
            + selected_key_count(&self.selected_erc_markers, self.selected_erc_marker)
            + selected_key_count(&self.selected_sheet_symbols, self.selected_sheet_symbol)
            + selected_key_count(&self.selected_hier_ports, self.selected_hier_port)
    }

    /// The count to show: warning markers are selectable but are not items.
    pub fn shown_selection_count(&self) -> usize {
        self.selection_count()
            - selected_key_count(&self.selected_erc_markers, self.selected_erc_marker)
    }

    pub fn request_zoom_fit(&mut self) {
        self.pending_zoom_fit = true;
    }

    /// Frame a specific world-space rect (center + zoom to a legible scale) on
    /// the next render. Unlike [`Self::request_zoom_fit`] this focuses one item
    /// (an ERC violation's symbol/net/pin), leaving the rest of the sheet
    /// off-screen.
    pub fn request_zoom_frame(&mut self, world_rect: Rect) {
        self.pending_zoom_frame = Some(world_rect);
        // A frame supersedes any queued fit so the two never fight on one frame.
        self.pending_zoom_fit = false;
    }

    pub fn apply_zoom_fit_if_pending(&mut self, view_rect: Rect, origin: Pos2) {
        if let Some(world_rect) = self.pending_zoom_frame.take() {
            self.viewport.frame_rect(view_rect, origin, world_rect);
            self.pending_zoom_fit = false;
            return;
        }
        if !self.pending_zoom_fit {
            return;
        }
        self.pending_zoom_fit = false;
        let content = super::geometry::content_bounds(&self.snapshot());
        let artwork = self
            .active_artwork_bounds_world()
            .map(|bounds| bounds.expand(super::geometry::FIT_PADDING));
        let bounds = match (content, artwork) {
            (Some(content), Some(artwork)) => content.union(artwork),
            (Some(bounds), None) | (None, Some(bounds)) => bounds,
            (None, None) => self.active_sheet_bounds_world(),
        };
        self.viewport.fit_bounds(view_rect, origin, bounds);
    }

    /// Drawings and pictures on the active sheet, in id order. They are read
    /// from the canonical document: no canvas gesture selects or edits them.
    pub fn active_artwork(&self) -> impl Iterator<Item = &crate::core::SheetArtwork> {
        self.core
            .document()
            .sheets
            .get(&crate::core::SheetId::new(self.active_sheet_id.clone()))
            .into_iter()
            .flat_map(|sheet| sheet.artwork.values())
    }

    /// World extent of [`Self::active_artwork`]; `None` when none would draw.
    pub fn active_artwork_bounds_world(&self) -> Option<Rect> {
        self.active_artwork()
            .filter_map(|artwork| artwork.shape.bounds())
            .map(|(x0, y0, x1, y1)| {
                Rect::from_min_max(
                    Pos2::new(x0 as f32, y0 as f32),
                    Pos2::new(x1 as f32, y1 as f32),
                )
            })
            .reduce(Rect::union)
    }

    pub fn active_sheet(&self) -> Option<&SheetInfo> {
        self.sheets
            .iter()
            .find(|s| s.id == self.active_sheet_id)
            .or_else(|| self.sheets.first())
    }

    pub fn active_sheet_mut(&mut self) -> Option<&mut SheetInfo> {
        let active = self.active_sheet_id.clone();
        if let Some(idx) = self.sheets.iter().position(|s| s.id == active) {
            self.sheets.get_mut(idx)
        } else {
            self.sheets.first_mut()
        }
    }

    pub fn active_page_size(&self) -> PageSize {
        self.active_sheet()
            .map(|s| s.page_size.clone())
            .unwrap_or_else(PageSize::a4_landscape)
    }

    pub fn active_sheet_bounds_world(&self) -> Rect {
        let page = self.active_page_size();
        Rect::from_center_size(
            Pos2::ZERO,
            egui::vec2(page.width as f32, page.height as f32),
        )
    }

    pub fn set_active_page_size(&mut self, page_size: PageSize) {
        if let Some(sheet) = self.active_sheet_mut() {
            sheet.page_size = page_size;
            self.pending_zoom_fit = true;
        }
    }

    pub fn set_active_sheet_name(&mut self, name: impl Into<String>) {
        let name = name.into();
        if let Some(sheet) = self.active_sheet_mut() {
            sheet.name = name;
        }
    }

    pub fn set_active_title_block_field(&mut self, key: &str, value: impl Into<String>) {
        let value = value.into();
        if let Some(sheet) = self.active_sheet_mut() {
            if value.trim().is_empty() {
                sheet.title_block.remove(key);
            } else {
                sheet.title_block.insert(key.to_string(), value);
            }
        }
    }

    /// An id for a new sheet: a UUID, so two people adding a sheet at once
    /// never mint the same id (cloud sync T2.5; the second create would be
    /// refused). Existing sheets keep the ids they have.
    pub fn unique_sheet_id(&self) -> String {
        Uuid::now_v7().to_string()
    }

    /// Delete one sheet as a single canonical, undoable transaction.
    pub fn delete_sheet(&mut self, sheet_id: &str) -> Result<String, String> {
        let mut staged = self.core.export_v2().map_err(|error| error.to_string())?;
        let replacement = super::sheets::delete_sheet_from_document(&mut staged, sheet_id)
            .map_err(|error| error.to_string())?;
        self.core
            .commit_v2(&staged)
            .map_err(|error| error.to_string())?;
        self.active_sheet_id = replacement.clone();
        self.restore_projection_from_core();
        Ok(replacement)
    }

    /// Point every symbol carrying one of `designators` — on **every** sheet,
    /// not just the active one — at `part_id`, as one canonical, undoable
    /// transaction. BOM v2 (tokito#816): an owed relink (Replace part, an AI
    /// `SwapBomPart` on a placed line) reaches the open editor as a user
    /// edit, so undo takes the replacement back like any other edit; a save
    /// adoption, outside the undo history, would be reverted by undoing an
    /// earlier edit after the relink was retired.
    ///
    /// Symbols carrying explicit MPN fields get `mpn` / `manufacturer`
    /// (`bom_sync::rewrite_procurement_fields`), and the link is stamped as a
    /// new choice (`bom_sync::stamp_new_link`), so the save reads it as
    /// carried (decision table row R1). Returns how many symbols changed.
    ///
    /// Callers must not run this while [`Self::interaction_in_progress`]: it
    /// commits the active projection first.
    pub fn relink_designators_to_part(
        &mut self,
        designators: &[String],
        part_id: Uuid,
        mpn: &str,
        manufacturer: &str,
    ) -> Result<usize, String> {
        if !self.commit_projection() {
            return Err("the active sheet could not be committed".into());
        }
        let wanted: std::collections::HashSet<&str> =
            designators.iter().map(|d| d.trim()).collect();
        let mut staged = self.core.export_v2().map_err(|error| error.to_string())?;
        let mut changed = 0usize;
        for symbol in &mut staged.symbols {
            if !wanted.contains(symbol.ref_des.trim()) {
                continue;
            }
            let mut touched = symbol.part_id != Some(part_id);
            symbol.part_id = Some(part_id);
            touched |= crate::services::bom_sync::rewrite_procurement_fields(
                &mut symbol.fields,
                mpn,
                manufacturer,
            );
            if touched {
                crate::services::bom_sync::stamp_new_link(&mut symbol.fields, part_id);
                changed += 1;
            }
        }
        if changed == 0 {
            return Ok(0);
        }
        self.core
            .commit_v2(&staged)
            .map_err(|error| error.to_string())?;
        self.restore_projection_from_core();
        Ok(changed)
    }

    pub fn wire_chain_active(&self) -> bool {
        self.wire_chain_segment_start.is_some() && self.wire_chain_last.is_some()
    }

    /// Whether user input currently owns a mutable editor projection.
    ///
    /// Background work must not enrich symbols, reproject geometry, or open a
    /// second transaction while this is true. A hosted-catalog response used
    /// to replace `symbol_drag_moved_ids` during a pointer drag and publish
    /// the user's unsnapped mid-drag position as if the pointer had been
    /// released (tokito#674/#740).
    pub fn interaction_in_progress(&self) -> bool {
        self.symbol_drag_moved_ids.is_some()
            || self.dragging_sym.is_some()
            || self.dragging_segment.is_some()
            || self.dragging_annotation.is_some()
            || self.dragging_sheet_symbol.is_some()
            || self.dragging_hier_port.is_some()
            || self.dragging_ripper.is_some()
            || self.wire_chain_active()
            || self.bus_chain_active()
            || self.box_select_start.is_some()
    }

    /// End what the hand holds without committing any of it: gestures, a
    /// pending stage and a pending placement. The tool goes back to Select.
    pub fn abandon_interaction(&mut self) {
        self.cancel_primary_symbol_drag();
        self.cancel_ripper_drag();
        self.cancel_wire_tool();
        self.cancel_bus_chain();
        self.cancel_ripper_picker();
        self.symbol_drag_moved_ids = None;
        self.dragging_sym = None;
        self.dragging_segment = None;
        self.dragging_annotation = None;
        self.annotation_move_snapshot = None;
        self.dragging_sheet_symbol = None;
        self.dragging_hier_port = None;
        self.box_select_start = None;
        self.box_select_current = None;
        if let Some(snapshot) = self.pending_edit_snapshot.take() {
            self.restore_snapshot(snapshot);
        }
        self.symbol_gesture_before = None;
        self.clear_drag_preview();
        if self.core.has_pending_stage() {
            self.core.discard_pending_stage();
            self.restore_projection_from_core();
        }
        self.place_sheet_symbol_child = None;
        self.place_request = None;
        self.tool = CanvasTool::Select;
    }

    pub fn snap_world(&self, p: Pos2) -> Pos2 {
        if self.snap_enabled {
            snap_world_pos(p)
        } else {
            p
        }
    }

    pub fn screen_center_world(&self) -> Option<Pos2> {
        let rect = self.screen_rect?;
        let origin = rect.min;
        let p = self.viewport.screen_to_world(origin, rect.center());
        Some(self.snap_world(p))
    }

    pub fn hovered_net_at_pointer(&self, ctx: &egui::Context) -> Option<String> {
        use super::hit_test::{pick_wire_segment, WIRE_PICK_TOLERANCE};
        let rect = self.screen_rect?;
        let pointer = ctx.input(|i| i.pointer.hover_pos())?;
        if !rect.contains(pointer) {
            return None;
        }
        let origin = rect.min;
        let i = pick_wire_segment(
            pointer,
            origin,
            &self.viewport,
            &self.wire_segments,
            WIRE_PICK_TOLERANCE,
        )?;
        let net = self.wire_segments.get(i)?.net.trim();
        if net.is_empty() {
            None
        } else {
            Some(net.to_string())
        }
    }

    pub fn endpoint_world(&self, endpoint: &PinEndpoint) -> Option<Pos2> {
        let sym = crate::layout::canvas::find_endpoint_symbol(&self.symbols, endpoint)?;
        Some(crate::layout::canvas::symbol_pin_world(
            sym,
            &endpoint.pin_name,
        ))
    }

    /// Core exit orientation for a native pin endpoint, derived from the live
    /// gesture-layer symbol geometry (cardinal from body centre through the pin).
    /// This is gesture-layer pin geometry feeding the core router (plan §3), not
    /// a routing decision — the route itself is computed by the core engine.
    fn pin_exit_orientation(&self, endpoint: &PinEndpoint) -> Option<crate::core::Orientation> {
        let sym = crate::layout::canvas::find_endpoint_symbol(&self.symbols, endpoint)?;
        if let Some(orientation) = catalog_pin_exit_orientation(sym, &endpoint.pin_name) {
            return Some(orientation);
        }
        let pin_world = crate::layout::canvas::symbol_pin_world(sym, &endpoint.pin_name);
        Some(vec2_to_orientation(pin_world - sym.pos))
    }

    /// P4: place a sheet symbol on the active sheet referencing `child_id`, with
    /// one sheet pin per hierarchical port defined in the child sheet (read from
    /// the canonical core), stacked on the left/right edge by direction. Returns
    /// false if the child sheet does not exist. Auto-derived pins bind by name.
    pub fn place_sheet_symbol(&mut self, child_id: &str, at: Pos2) -> bool {
        use crate::models::PortDirection;
        let child = crate::core::SheetId::new(child_id.to_string());
        let Some(child_sheet) = self.core.document().sheets.get(&child) else {
            return false;
        };
        let child_name = child_sheet.name.clone();
        // Deterministic order by port name.
        let mut ports: Vec<(String, PortDirection)> = child_sheet
            .hierarchical_ports
            .values()
            .map(|p| (p.name.clone(), core_dir_to_v2(p.direction)))
            .collect();
        ports.sort_by(|a, b| a.0.cmp(&b.0));

        const W: f32 = 240.0;
        const PITCH: f32 = 80.0;
        const MARGIN: f32 = 40.0;
        // Outputs on the right edge; everything else on the left.
        let is_right = |d: PortDirection| matches!(d, PortDirection::Output);
        let left: Vec<&(String, PortDirection)> =
            ports.iter().filter(|(_, d)| !is_right(*d)).collect();
        let right: Vec<&(String, PortDirection)> =
            ports.iter().filter(|(_, d)| is_right(*d)).collect();
        let rows = left.len().max(right.len()).max(1) as f32;
        let height = MARGIN * 2.0 + PITCH * rows;

        let mut pins = Vec::new();
        for (i, (name, dir)) in left.iter().enumerate() {
            pins.push(crate::layout::canvas::SheetPinProj {
                id: Uuid::new_v4(),
                name: name.clone(),
                direction: *dir,
                side: crate::models::SheetPinSide::Left,
                offset: egui::vec2(0.0, MARGIN + PITCH * i as f32),
            });
        }
        for (i, (name, dir)) in right.iter().enumerate() {
            pins.push(crate::layout::canvas::SheetPinProj {
                id: Uuid::new_v4(),
                name: name.clone(),
                direction: *dir,
                side: crate::models::SheetPinSide::Right,
                offset: egui::vec2(W, MARGIN + PITCH * i as f32),
            });
        }

        let pos = self.snap_world(at);
        self.before_edit();
        self.sheet_symbols
            .push(crate::layout::canvas::SheetSymbolProj {
                id: Uuid::new_v4(),
                child_sheet_id: child_id.to_string(),
                child_name,
                pos,
                body_min: egui::vec2(0.0, 0.0),
                body_max: egui::vec2(W, height),
                pins,
            });
        self.clear_selection();
        if let Some(id) = self.sheet_symbols.last().map(|s| s.id) {
            self.selected_sheet_symbols.insert(id);
            self.selected_sheet_symbol = Some(id);
        }
        self.commit_projection()
    }

    /// P4: preview-move a sheet symbol during a drag (zero doc mutation; the
    /// commit happens at release via `commit_projection`). Anchored wire
    /// endpoints follow the moved pins.
    pub fn drag_sheet_symbol_by_delta(&mut self, i: usize, delta: Vec2) {
        if let Some(ss) = self.sheet_symbols.get_mut(i) {
            ss.pos += delta;
        }
        self.sync_anchored_wire_endpoints();
    }

    pub fn drag_hier_port_by_delta(&mut self, i: usize, delta: Vec2) {
        if let Some(port) = self.hier_ports.get_mut(i) {
            port.pos += delta;
        }
        self.sync_anchored_wire_endpoints();
    }

    /// P4: snap the dragged hierarchy object to the grid at release, keeping its
    /// anchored wires attached before the single commit transaction.
    pub fn finish_sheet_symbol_drag(&mut self, i: usize) {
        if let Some(ss) = self.sheet_symbols.get_mut(i) {
            ss.pos = snap_world_pos(ss.pos);
        }
        self.sync_anchored_wire_endpoints();
    }

    pub fn finish_hier_port_drag(&mut self, i: usize) {
        if let Some(port) = self.hier_ports.get_mut(i) {
            port.pos = snap_world_pos(port.pos);
        }
        self.sync_anchored_wire_endpoints();
    }

    pub fn place_sidebar_annotation(&mut self, tool: CanvasTool, requested_pos: Pos2) -> bool {
        let mut terminal_positions = Vec::new();
        self.before_edit();

        // P4: the hierarchical-port tool places a REAL child-side HierarchicalPort
        // (not a fake "{sheet}/{net}" label). Cross-sheet binding is by name via
        // the core snapshot; there is no name-prefix convention anymore.
        if tool == CanvasTool::SheetPort {
            let world = self.snap_annotation_terminal(requested_pos);
            let name = self.new_wire_net.trim();
            let name = if name.is_empty() {
                DEFAULT_NET_NAME.to_string()
            } else {
                name.to_string()
            };
            let orientation = crate::layout::label_placement::wire_aligned_orientation(
                world,
                &self.wire_segments,
            );
            self.hier_ports.push(crate::layout::canvas::HierPortProj {
                id: Uuid::new_v4(),
                name,
                direction: self.port_direction,
                pos: world,
                orientation,
            });
            self.clear_selection();
            if let Some(id) = self.hier_ports.last().map(|p| p.id) {
                self.selected_hier_ports.insert(id);
                self.selected_hier_port = Some(id);
            }
            self.attach_placed_annotation_terminals(vec![world]);
            return true;
        }

        let target = match tool {
            CanvasTool::NetLabel => {
                let world = self.snap_annotation_terminal(requested_pos);
                let typed = self.new_wire_net.trim().to_string();
                let name = if typed.is_empty() {
                    DEFAULT_NET_NAME.to_string()
                } else {
                    typed
                };
                let rot = crate::layout::label_placement::wire_aligned_rotation(
                    world,
                    &self.wire_segments,
                );
                self.net_labels.push(NetLabel {
                    kicad_global_scope: false,
                    text_height_nm: None,
                    shape: None,
                    id: Uuid::new_v4(),
                    name,
                    pos: world,
                    rotation_deg: rot,
                    kind: self.label_kind,
                    anchor: None,
                });
                terminal_positions.push(world);
                AnnotationDragTarget::NetLabel(self.net_labels.len() - 1)
            }
            CanvasTool::Junction => {
                let world = self
                    .nearby_wire_crossing(requested_pos)
                    .unwrap_or_else(|| self.snap_annotation_terminal(requested_pos));
                self.junctions.push(Junction::at(world));
                terminal_positions.push(world);
                AnnotationDragTarget::Junction(self.junctions.len() - 1)
            }
            CanvasTool::Power => {
                let world = self.snap_annotation_terminal(requested_pos);
                let name = self.new_wire_net.trim();
                let name = if name.is_empty() {
                    "VCC".to_string()
                } else {
                    name.to_string()
                };
                self.power_symbols.push(PowerSymbol {
                    id: Uuid::new_v4(),
                    name,
                    pos: world,
                    anchor: None,
                });
                terminal_positions.push(world);
                AnnotationDragTarget::PowerSymbol(self.power_symbols.len() - 1)
            }
            CanvasTool::NoConnect => {
                let world = self.snap_annotation_terminal(requested_pos);
                self.no_connects.push(NoConnect {
                    id: Uuid::new_v4(),
                    pos: world,
                });
                AnnotationDragTarget::NoConnect(self.no_connects.len() - 1)
            }
            CanvasTool::Text => {
                let world = self.snap_world(requested_pos);
                self.text_items.push(TextItem {
                    id: Uuid::new_v4(),
                    text: "Note".to_string(),
                    pos: world,
                    rotation_deg: 0.0,
                    layout: None,
                });
                AnnotationDragTarget::TextItem(self.text_items.len() - 1)
            }
            _ => {
                let snap = self.snapshot();
                self.discard_last_undo_snapshot_if(&snap);
                return false;
            }
        };

        self.clear_selection();
        self.select_annotation_target(target, false);
        // Both branches end in `refresh_wire_connectivity`, which runs
        // `sync_naming_acts` (tokito#504/#514 M2 review fix): placing a power
        // symbol or a really-named label is a naming act that names — and,
        // on a bare pin with nothing else there yet, auto-stubs a real wire
        // for — whatever it just landed on.
        if terminal_positions.is_empty() {
            self.refresh_wire_connectivity();
        } else {
            self.attach_placed_annotation_terminals(terminal_positions);
        }
        true
    }

    fn snap_annotation_terminal(&self, pos: Pos2) -> Pos2 {
        self.nearest_annotation_attachment(pos)
            .unwrap_or_else(|| self.snap_world(pos))
    }

    /// Junction intent prefers the actual crossing of the nearest orthogonal
    /// arms. Grid-rounding either axis can disconnect imported/off-grid copper
    /// (#989). One scan keeps dense-document click handling linear in wire count.
    fn nearby_wire_crossing(&self, pos: Pos2) -> Option<Pos2> {
        let mut horizontal: Option<(&WireSegment, f32)> = None;
        let mut vertical: Option<(&WireSegment, f32)> = None;
        for seg in &self.wire_segments {
            let (slot, projected) = if (seg.start.y - seg.end.y).abs() <= 0.5 {
                (
                    &mut horizontal,
                    Pos2::new(
                        pos.x
                            .clamp(seg.start.x.min(seg.end.x), seg.start.x.max(seg.end.x)),
                        seg.start.y,
                    ),
                )
            } else if (seg.start.x - seg.end.x).abs() <= 0.5 {
                (
                    &mut vertical,
                    Pos2::new(
                        seg.start.x,
                        pos.y
                            .clamp(seg.start.y.min(seg.end.y), seg.start.y.max(seg.end.y)),
                    ),
                )
            } else {
                continue;
            };
            let distance = pos.distance(projected);
            if distance <= PIN_ATTACH_RADIUS
                && slot
                    .as_ref()
                    .is_none_or(|(_, previous)| distance < *previous)
            {
                *slot = Some((seg, distance));
            }
        }
        let (h, _) = horizontal?;
        let (v, _) = vertical?;
        let crossing = Pos2::new(v.start.x, h.start.y);
        (pos.distance(crossing) <= PIN_ATTACH_RADIUS
            && point_on_segment(crossing, h.start, h.end)
            && point_on_segment(crossing, v.start, v.end))
        .then_some(crossing)
    }

    fn nearest_annotation_attachment(&self, pos: Pos2) -> Option<Pos2> {
        let mut best: Option<(Pos2, f32)> = None;
        let mut consider = |point: Pos2| {
            let distance = pos.distance(point);
            if distance <= PIN_ATTACH_RADIUS
                && best
                    .as_ref()
                    .map(|(_, best_distance)| distance < *best_distance)
                    .unwrap_or(true)
            {
                best = Some((point, distance));
            }
        };

        for sym in &self.symbols {
            for pin_name in display_pins_for_symbol(sym, &self.wire_segments) {
                consider(symbol_pin_world(sym, &pin_name));
            }
        }

        for junction in &self.junctions {
            consider(junction.pos);
        }

        for seg in &self.wire_segments {
            consider(seg.start);
            consider(seg.end);
            consider(nearest_point_on_wire_segment(seg, pos));
        }

        best.map(|(point, _)| point)
    }

    /// Rename a symbol's reference designator, keeping wire anchors intact.
    /// All refdes renames must go through here.
    pub fn rename_symbol(&mut self, old_ref: &str, new_ref: &str) -> bool {
        if !self.can_rename_symbol(old_ref, new_ref) {
            return false;
        }
        self.before_edit();
        self.rename_symbol_in_batch(old_ref, new_ref)
    }

    /// Rename inside a caller-owned transaction. This intentionally does not
    /// create a second undo boundary, but applies the exact same source and
    /// duplicate-refdes validation as [`Self::rename_symbol`].
    pub fn rename_symbol_in_batch(&mut self, old_ref: &str, new_ref: &str) -> bool {
        if !self.can_rename_symbol(old_ref, new_ref) {
            return false;
        }
        let new_ref = new_ref.trim();
        let uid = self
            .symbols
            .iter()
            .find(|s| s.ref_des == old_ref)
            .map(|s| s.uid)
            .expect("rename validation guarantees the source symbol exists");
        if let Some(sym) = self.symbols.iter_mut().find(|s| s.uid == uid) {
            sym.ref_des = new_ref.to_string();
        }
        for seg in &mut self.wire_segments {
            for ep in [seg.start_pin.as_mut(), seg.end_pin.as_mut()]
                .into_iter()
                .flatten()
            {
                if ep.sym_uid == uid || (ep.sym_uid.is_nil() && ep.ref_des == old_ref) {
                    ep.sym_uid = uid;
                    ep.ref_des = new_ref.to_string();
                }
            }
        }
        self.refresh_wire_connectivity();
        true
    }

    fn can_rename_symbol(&self, old_ref: &str, new_ref: &str) -> bool {
        let new_ref = new_ref.trim();
        !new_ref.is_empty()
            && new_ref != old_ref
            && self.symbols.iter().any(|s| s.ref_des == old_ref)
            && !self.symbols.iter().any(|s| s.ref_des == new_ref)
    }

    /// Open a programmatic symbol gesture over `moved`, whose partner is
    /// `Self::publish_symbol_transforms`. Delegates to the one gesture-start
    /// seam, [`Self::prepare_wires_for_symbol_move`], so an AI-driven
    /// transform starts from the same canonical document a pointer drag starts
    /// from — and therefore takes the same exit (tokito#667 Phase 2).
    fn begin_symbol_gesture(&mut self, moved: Uuid) {
        self.prepare_wires_for_symbol_move(&HashSet::from([moved]));
    }

    /// Move a single symbol by a snapped world-space delta without pushing an
    /// undo snapshot. Anchored wires follow through the normal reroute path.
    pub fn move_symbol_by_delta(&mut self, ref_des: &str, delta: Vec2) -> bool {
        let Some(uid) = self.symbol_uid(ref_des) else {
            return false;
        };
        self.begin_symbol_gesture(uid);
        let Some(idx) = position_of(&self.symbols, uid) else {
            return false;
        };
        self.symbols[idx].pos = snap_world_pos(self.symbols[idx].pos + delta);
        self.publish_symbol_transforms()
    }

    /// Rotate one symbol by a KiCad-style 90-degree delta. Attached wires follow
    /// through the core reroute path published as one transaction.
    pub fn rotate_symbol_by_delta(&mut self, ref_des: &str, delta_deg: f32) -> bool {
        let Some(uid) = self.symbol_uid(ref_des) else {
            return false;
        };
        self.begin_symbol_gesture(uid);
        let Some(idx) = position_of(&self.symbols, uid) else {
            return false;
        };
        apply_rotation_delta(&mut self.symbols[idx], delta_deg);
        self.publish_symbol_transforms();
        true
    }

    /// Remove a symbol and any wire segments attached to its pins without
    /// pushing an undo snapshot.
    pub fn remove_symbol_by_refdes(&mut self, ref_des: &str) -> bool {
        let Some(sym) = self.symbols.iter().find(|s| s.ref_des == ref_des).cloned() else {
            return false;
        };
        let before_symbols = self.symbols.clone();
        let before_segments = self.wire_segments.clone();
        self.symbols.retain(|s| s.uid != sym.uid);
        self.wire_segments.retain(|seg| {
            let anchored_to_removed = [seg.start_pin.as_ref(), seg.end_pin.as_ref()]
                .into_iter()
                .flatten()
                .any(|ep| ep.sym_uid == sym.uid || ep.ref_des == ref_des);
            if anchored_to_removed {
                return false;
            }
            !(endpoint_near_symbol_pin_static(
                seg.start,
                ref_des,
                &before_symbols,
                &before_segments,
            ) || endpoint_near_symbol_pin_static(
                seg.end,
                ref_des,
                &before_symbols,
                &before_segments,
            ))
        });
        self.selected_syms.remove(&sym.uid);
        if self.selected_sym == Some(sym.uid) {
            self.selected_sym = None;
        }
        self.refresh_wire_connectivity();
        true
    }

    /// Disconnect a pin from the schematic by removing wire segments attached
    /// to that pin endpoint.
    pub fn disconnect_pin(&mut self, ref_des: &str, pin_name: &str) -> bool {
        let Some(sym) = self.symbols.iter().find(|s| s.ref_des == ref_des).cloned() else {
            return false;
        };
        if !sym.pins.iter().any(|p| p == pin_name) {
            return false;
        }
        let pin_world = crate::layout::canvas::symbol_pin_world(&sym, pin_name);
        let before = self.wire_segments.len();
        self.wire_segments.retain(|seg| {
            let anchored = [seg.start_pin.as_ref(), seg.end_pin.as_ref()]
                .into_iter()
                .flatten()
                .any(|ep| {
                    (ep.sym_uid == sym.uid || (ep.sym_uid.is_nil() && ep.ref_des == ref_des))
                        && ep.pin_name == pin_name
                });
            if anchored {
                return false;
            }
            seg.start.distance(pin_world) > 0.5 && seg.end.distance(pin_world) > 0.5
        });
        let changed = self.wire_segments.len() != before;
        if changed {
            self.refresh_wire_connectivity();
        }
        changed
    }

    /// Rename a net across wire hints, net labels, and power symbols without
    /// pushing an undo snapshot.
    /// Rename a net across wire hints, net labels, and power symbols without
    /// pushing an undo snapshot.
    ///
    /// Two bugs found and fixed by tokito#505 review (both applied here so
    /// the AI `RenameNet` path and every human caller share one fix, not
    /// two):
    ///
    /// 1. **No-op for a net with no label/power symbol** — this method used
    ///    to end with `self.refresh_wire_connectivity()`, which projects
    ///    every wire segment's `.net`/`.net_id` display fields from the
    ///    *last core-committed* `ConnectivitySnapshot` (`net_sync::
    ///    apply_connectivity_projection`). For an already-committed net
    ///    (the ordinary case — nothing has renamed it before), that
    ///    snapshot still has the OLD name, so the refresh immediately
    ///    overwrote every rename this method had just made, before the
    ///    caller ever reached `commit_projection`. Purely local to this
    ///    method/state.rs — nothing in `crate::core` is
    ///    involved. Fixed by dropping the trailing refresh: the caller's
    ///    own `commit_projection()` re-derives connectivity from the *new*
    ///    committed name correctly, same as every other in-place mutator in
    ///    this file that doesn't self-refresh.
    /// 2. **Silent net merge** — nothing stopped `to` from already naming a
    ///    DIFFERENT net, which would merge two electrically distinct nets
    ///    under one name (netlist corruption). Now rejected: a rename whose
    ///    target name already belongs to a different net_id (by wire
    ///    segment) or an existing label/power symbol returns `false`
    ///    without mutating anything.
    pub fn rename_net_in_place(&mut self, from: &str, to: &str) -> bool {
        let from = from.trim();
        let to = to.trim();
        if from.is_empty() || to.is_empty() || from == to {
            return false;
        }
        let from_net_ids: HashSet<Uuid> = self
            .wire_segments
            .iter()
            .filter(|seg| seg.net.trim() == from)
            .map(|seg| seg.net_id)
            .collect();
        let collides = self
            .wire_segments
            .iter()
            .any(|seg| seg.net.trim() == to && !from_net_ids.contains(&seg.net_id))
            || self.net_labels.iter().any(|label| label.name.trim() == to)
            || self
                .power_symbols
                .iter()
                .any(|power| power.name.trim() == to);
        if collides {
            return false;
        }
        let mut changed = false;
        for seg in &mut self.wire_segments {
            if seg.net.trim() == from {
                seg.net = to.to_string();
                changed = true;
            }
        }
        for label in &mut self.net_labels {
            if label.name.trim() == from {
                label.name = to.to_string();
                changed = true;
            }
        }
        for power in &mut self.power_symbols {
            if power.name.trim() == from {
                power.name = to.to_string();
                changed = true;
            }
        }
        changed
    }

    /// Select every wire segment (and label) on the same electrical net as `segment_index`.
    pub fn select_net_for_segment(&mut self, segment_index: usize) {
        let Some(seg) = self.wire_segments.get(segment_index) else {
            return;
        };
        let selected_id = seg.id;
        let net_id = seg.net_id;
        let net_name = seg.net.clone();
        self.clear_selection();
        for i in crate::engine::editor::connectivity::segment_indices_for_net_id(
            net_id,
            &self.wire_segments,
        ) {
            if let Some(segment) = self.wire_segments.get(i) {
                self.selected_segments.insert(segment.id);
            }
        }
        self.selected_segment = Some(selected_id);
        for label in &self.net_labels {
            if label.name.trim() == net_name.trim() {
                self.selected_net_label = Some(label.id);
            }
        }
    }

    pub fn highlighted_net(&self) -> Option<String> {
        self.selected_segment
            .and_then(|id| {
                self.wire_segments
                    .iter()
                    .find(|segment| segment.id == id)
                    .map(|segment| segment.net.clone())
            })
            .or_else(|| {
                self.selected_net_label.and_then(|id| {
                    self.net_labels
                        .iter()
                        .find(|label| label.id == id)
                        .map(|label| label.name.clone())
                })
            })
    }

    pub fn annotation_target_selected(&self, target: AnnotationDragTarget) -> bool {
        match target {
            AnnotationDragTarget::NetLabel(i) => self.net_labels.get(i).is_some_and(|item| {
                self.selected_net_label == Some(item.id)
                    || self.selected_net_labels.contains(&item.id)
            }),
            AnnotationDragTarget::Junction(i) => self.junctions.get(i).is_some_and(|item| {
                self.selected_junction == Some(item.id)
                    || self.selected_junctions.contains(&item.id)
            }),
            AnnotationDragTarget::NoConnect(i) => self.no_connects.get(i).is_some_and(|item| {
                self.selected_no_connect == Some(item.id)
                    || self.selected_no_connects.contains(&item.id)
            }),
            AnnotationDragTarget::PowerSymbol(i) => self.power_symbols.get(i).is_some_and(|item| {
                self.selected_power_symbol == Some(item.id)
                    || self.selected_power_symbols.contains(&item.id)
            }),
            AnnotationDragTarget::TextItem(i) => self.text_items.get(i).is_some_and(|item| {
                self.selected_text_item == Some(item.id)
                    || self.selected_text_items.contains(&item.id)
            }),
        }
    }

    pub fn select_annotation_target(&mut self, target: AnnotationDragTarget, extend: bool) {
        if !extend {
            self.clear_selection();
        }
        match target {
            AnnotationDragTarget::NetLabel(i) => {
                if let Some(id) = self.net_labels.get(i).map(|item| item.id) {
                    self.selected_net_labels.insert(id);
                    self.selected_net_label = Some(id);
                }
            }
            AnnotationDragTarget::Junction(i) => {
                if let Some(id) = self.junctions.get(i).map(|item| item.id) {
                    self.selected_junctions.insert(id);
                    self.selected_junction = Some(id);
                }
            }
            AnnotationDragTarget::NoConnect(i) => {
                if let Some(id) = self.no_connects.get(i).map(|item| item.id) {
                    self.selected_no_connects.insert(id);
                    self.selected_no_connect = Some(id);
                }
            }
            AnnotationDragTarget::PowerSymbol(i) => {
                if let Some(id) = self.power_symbols.get(i).map(|item| item.id) {
                    self.selected_power_symbols.insert(id);
                    self.selected_power_symbol = Some(id);
                }
            }
            AnnotationDragTarget::TextItem(i) => {
                if let Some(id) = self.text_items.get(i).map(|item| item.id) {
                    self.selected_text_items.insert(id);
                    self.selected_text_item = Some(id);
                }
            }
        }
        self.cancel_wire_tool();
    }

    fn annotation_drag_targets(&self, target: AnnotationDragTarget) -> Vec<AnnotationDragTarget> {
        match target {
            AnnotationDragTarget::NetLabel(i) => {
                let held = self
                    .net_labels
                    .get(i)
                    .is_some_and(|item| self.selected_net_labels.contains(&item.id));
                let indices = if held {
                    selected_positions(
                        &self.net_labels,
                        &self.selected_net_labels,
                        self.selected_net_label,
                    )
                } else {
                    HashSet::from([i])
                };
                indices
                    .into_iter()
                    .map(AnnotationDragTarget::NetLabel)
                    .collect()
            }
            AnnotationDragTarget::Junction(i) => {
                let held = self
                    .junctions
                    .get(i)
                    .is_some_and(|item| self.selected_junctions.contains(&item.id));
                let indices = if held {
                    selected_positions(
                        &self.junctions,
                        &self.selected_junctions,
                        self.selected_junction,
                    )
                } else {
                    HashSet::from([i])
                };
                indices
                    .into_iter()
                    .map(AnnotationDragTarget::Junction)
                    .collect()
            }
            AnnotationDragTarget::NoConnect(i) => {
                let held = self
                    .no_connects
                    .get(i)
                    .is_some_and(|item| self.selected_no_connects.contains(&item.id));
                let indices = if held {
                    selected_positions(
                        &self.no_connects,
                        &self.selected_no_connects,
                        self.selected_no_connect,
                    )
                } else {
                    HashSet::from([i])
                };
                indices
                    .into_iter()
                    .map(AnnotationDragTarget::NoConnect)
                    .collect()
            }
            AnnotationDragTarget::PowerSymbol(i) => {
                let held = self
                    .power_symbols
                    .get(i)
                    .is_some_and(|item| self.selected_power_symbols.contains(&item.id));
                let indices = if held {
                    selected_positions(
                        &self.power_symbols,
                        &self.selected_power_symbols,
                        self.selected_power_symbol,
                    )
                } else {
                    HashSet::from([i])
                };
                indices
                    .into_iter()
                    .map(AnnotationDragTarget::PowerSymbol)
                    .collect()
            }
            AnnotationDragTarget::TextItem(i) => {
                let held = self
                    .text_items
                    .get(i)
                    .is_some_and(|item| self.selected_text_items.contains(&item.id));
                let indices = if held {
                    selected_positions(
                        &self.text_items,
                        &self.selected_text_items,
                        self.selected_text_item,
                    )
                } else {
                    HashSet::from([i])
                };
                indices
                    .into_iter()
                    .map(AnnotationDragTarget::TextItem)
                    .collect()
            }
        }
    }

    fn annotation_target_pos(&self, target: AnnotationDragTarget) -> Option<Pos2> {
        match target {
            AnnotationDragTarget::NetLabel(i) => self.net_labels.get(i).map(|label| label.pos),
            AnnotationDragTarget::Junction(i) => self.junctions.get(i).map(|junction| junction.pos),
            AnnotationDragTarget::PowerSymbol(i) => {
                self.power_symbols.get(i).map(|power| power.pos)
            }
            AnnotationDragTarget::NoConnect(i) => self.no_connects.get(i).map(|item| item.pos),
            AnnotationDragTarget::TextItem(i) => self.text_items.get(i).map(|item| item.pos),
        }
    }

    fn set_annotation_target_pos(&mut self, target: AnnotationDragTarget, pos: Pos2) {
        match target {
            AnnotationDragTarget::NetLabel(i) => {
                // tokito#669: a hand-move re-solves the offset rather than
                // clearing the anchor. The user is stating where this label
                // belongs relative to its pin; keeping the anchor means the
                // next pin move honours that choice instead of dragging the
                // label back to where the solver had originally put it (and
                // dropping the anchor would strand it all over again).
                let pin_world = self.net_labels.get(i).and_then(|label| {
                    let pin = &label.anchor.as_ref()?.pin;
                    crate::layout::canvas::pin_world_position(&self.symbols, pin)
                });
                if let Some(label) = self.net_labels.get_mut(i) {
                    label.pos = pos;
                    if let (Some(anchor), Some(pin_world)) = (label.anchor.as_mut(), pin_world) {
                        anchor.offset = pos - pin_world;
                    }
                }
            }
            AnnotationDragTarget::Junction(i) => {
                if let Some(junction) = self.junctions.get_mut(i) {
                    junction.pos = pos;
                }
            }
            AnnotationDragTarget::PowerSymbol(i) => {
                // See the net-label arm above.
                let pin_world = self.power_symbols.get(i).and_then(|power| {
                    let pin = &power.anchor.as_ref()?.pin;
                    crate::layout::canvas::pin_world_position(&self.symbols, pin)
                });
                if let Some(power) = self.power_symbols.get_mut(i) {
                    power.pos = pos;
                    if let (Some(anchor), Some(pin_world)) = (power.anchor.as_mut(), pin_world) {
                        anchor.offset = pos - pin_world;
                    }
                }
            }
            AnnotationDragTarget::NoConnect(i) => {
                if let Some(item) = self.no_connects.get_mut(i) {
                    item.pos = pos;
                }
            }
            AnnotationDragTarget::TextItem(i) => {
                if let Some(item) = self.text_items.get_mut(i) {
                    item.pos = pos;
                }
            }
        }
    }

    fn move_annotation_target_by_delta(&mut self, target: AnnotationDragTarget, delta: Vec2) {
        if let Some(pos) = self.annotation_target_pos(target) {
            self.set_annotation_target_pos(target, pos + delta);
        }
    }

    fn annotation_terminal_net(&self, target: AnnotationDragTarget) -> Option<String> {
        match target {
            AnnotationDragTarget::NetLabel(i) => {
                self.net_labels.get(i).map(|label| label.name.clone())
            }
            AnnotationDragTarget::PowerSymbol(i) => {
                self.power_symbols.get(i).map(|power| power.name.clone())
            }
            _ => None,
        }
    }

    /// Capture which wire-endpoint positions are attached to each moved
    /// annotation terminal, before the drag begins. Cheap — no document
    /// geometry snapshot and ZERO wire mutation (plan §2.2/§2.7): the incident
    /// wires are left untouched during the drag and rerouted once, at release,
    /// through the core engine (settle-at-commit, §3/§8 — same lifecycle as the
    /// P1 symbol drag).
    pub fn prepare_annotation_move(&mut self, target: AnnotationDragTarget) {
        let targets = self.annotation_drag_targets(target);
        let mut attachments = Vec::new();
        for target in targets {
            match target {
                AnnotationDragTarget::NetLabel(_)
                | AnnotationDragTarget::Junction(_)
                | AnnotationDragTarget::PowerSymbol(_) => {
                    let Some(pos) = self.annotation_target_pos(target) else {
                        continue;
                    };
                    let net = self.annotation_terminal_net(target);
                    let mut attach_points = if let Some(net) = net.as_deref() {
                        self.wire_endpoint_attach_points_near(pos, net)
                    } else {
                        vec![pos]
                    };
                    // Immovable symbol-pin anchors never settle to the moved
                    // terminal: only the terminal's own wire endpoints follow it
                    // (plan §2.3). A short pin→terminal stub would otherwise treat
                    // the pin end as an attach point and strip its anchor.
                    let pinned = self.pinned_wire_endpoints();
                    attach_points.retain(|point| {
                        !pinned
                            .iter()
                            .any(|pin| pin.distance(*point) <= VERTEX_JOIN_EPS)
                    });
                    if !attach_points
                        .iter()
                        .any(|point| point.distance(pos) <= VERTEX_JOIN_EPS)
                    {
                        attach_points.push(pos);
                    }
                    Self::dedup_wire_points(&mut attach_points);
                    attachments.push(AnnotationMoveAttachment {
                        target,
                        attach_points,
                    });
                }
                _ => {}
            }
        }
        self.annotation_move_snapshot = if attachments.is_empty() {
            None
        } else {
            Some(AnnotationMoveSnapshot { attachments })
        };
    }

    /// Settle-at-commit reroute (plan §3/§8): for each moved annotation
    /// terminal, rebuild its incident wire arms orthogonally through the core
    /// router (`core_route_segments` → `EditorCore::route_orthogonal` — the same
    /// path the symbol drag uses). Pin-anchor-scoped: only segments incident to
    /// the captured attach points move; no net-wide wipe, sanitize, or prune
    /// (plan §2.2/§2.3). A junction (or terminal sitting on a wire interior)
    /// splits the traversed wire into two arms meeting at the moved terminal.
    /// World positions of every wire endpoint that is anchored to a symbol pin.
    /// These are immovable during an annotation-terminal drag (plan §2.3).
    fn pinned_wire_endpoints(&self) -> Vec<Pos2> {
        let mut out = Vec::new();
        for seg in &self.wire_segments {
            if seg.start_pin.is_some() {
                out.push(seg.start);
            }
            if seg.end_pin.is_some() {
                out.push(seg.end);
            }
        }
        out
    }

    fn commit_annotation_terminal_reroute(&mut self, snapshot: &AnnotationMoveSnapshot) {
        for attachment in &snapshot.attachments {
            let Some(new_pos) = self.annotation_target_pos(attachment.target) else {
                continue;
            };
            for attach_point in &attachment.attach_points {
                self.reroute_incident_wire_arms(*attach_point, new_pos);
            }
        }
    }

    /// Reroute every wire arm incident to `attach_point` so it terminates at the
    /// moved terminal `new_pos`, via the core router. Endpoint-incident arms are
    /// re-routed from their far anchor; a wire passing through `attach_point` in
    /// its interior is split into two arms that both meet at `new_pos`.
    fn reroute_incident_wire_arms(&mut self, attach_point: Pos2, new_pos: Pos2) {
        let eps = VERTEX_JOIN_EPS;
        let originals = std::mem::take(&mut self.wire_segments);
        let mut kept = Vec::with_capacity(originals.len());
        let mut rerouted: Vec<WireSegment> = Vec::new();
        for seg in originals {
            let start_at = seg.start.distance(attach_point) <= eps;
            let end_at = seg.end.distance(attach_point) <= eps;
            if start_at && end_at {
                // Degenerate stub sitting on the terminal — drop it.
                continue;
            }
            if start_at {
                rerouted.extend(self.route_terminal_arm(
                    seg.end,
                    new_pos,
                    seg.end_pin.clone(),
                    &seg,
                ));
            } else if end_at {
                rerouted.extend(self.route_terminal_arm(
                    seg.start,
                    new_pos,
                    seg.start_pin.clone(),
                    &seg,
                ));
            } else if crate::layout::dist_point_to_segment_px(attach_point, seg.start, seg.end)
                <= 4.0
            {
                rerouted.extend(self.route_terminal_arm(
                    seg.start,
                    new_pos,
                    seg.start_pin.clone(),
                    &seg,
                ));
                rerouted.extend(self.route_terminal_arm(
                    seg.end,
                    new_pos,
                    seg.end_pin.clone(),
                    &seg,
                ));
            } else {
                kept.push(seg);
            }
        }
        kept.extend(rerouted);
        self.wire_segments = kept;
    }

    /// One orthogonal arm from a fixed `far` anchor to the moved terminal `to`,
    /// routed by the core engine, preserving the far end's pin anchor + net.
    fn route_terminal_arm(
        &self,
        far: Pos2,
        to: Pos2,
        far_pin: Option<PinEndpoint>,
        template: &WireSegment,
    ) -> Vec<WireSegment> {
        if far.distance(to) <= VERTEX_JOIN_EPS {
            return Vec::new();
        }
        let far_exit = far_pin
            .as_ref()
            .and_then(|pin| self.pin_exit_orientation(pin));
        let mut segs =
            self.core_route_segments(far, to, &template.net, template.net_id, far_exit, None);
        if let Some(first) = segs.first_mut() {
            first.start_pin = far_pin;
        }
        segs
    }

    /// tokito#504/#514 M2 review fix: a power port or net label placed
    /// directly on a bare pin — no wire drawn — is a routine, habitual
    /// KiCad-style workflow (power flags are dropped pin-on-pin constantly).
    /// Master's old (deleted) engine connected on raw positional coincidence,
    /// so it always worked with no wire at all. Core's anchor-based
    /// `ConnectivitySnapshot` fundamentally requires a wire-edge endpoint at
    /// a position before anything can attach a name there — a bare pin with
    /// no incident edge never registers as a component. Rather than change
    /// that core semantic (out of scope — see architecture.md), this
    /// preserves the user-visible behavior by auto-stubbing a REAL, short,
    /// core-valid wire from the pin (up to one grid step, in the pin's own exit
    /// direction, so it doesn't visually collide with the symbol body) the
    /// moment a naming act lands exactly on a bare pin with nothing else
    /// there yet. `apply_naming_act_at` (below) then names it normally. A
    /// no-op if a wire (or anything else) already touches `position`, or if
    /// no pin sits there.
    fn ensure_naming_anchor_at(&mut self, position: Pos2) {
        self.ensure_terminal_anchor(position, None);
    }

    fn ensure_terminal_anchor(
        &mut self,
        position: Pos2,
        generated: Option<(&PinEndpoint, Uuid, &str)>,
    ) {
        let already_wired = self.wire_segments.iter().any(|seg| {
            crate::layout::canvas::point_exactly_on_segment(position, seg.start, seg.end)
        });
        if already_wired {
            return;
        }
        let Some((sym, pin_name)) = self.symbols.iter().find_map(|sym| {
            display_pins_for_symbol(sym, &self.wire_segments)
                .into_iter()
                .find(|pin| symbol_pin_world(sym, pin).distance(position) <= VERTEX_JOIN_EPS)
                .map(|pin| (sym.clone(), pin))
        }) else {
            return;
        };
        let endpoint = PinEndpoint::of(&sym, pin_name.clone());
        if generated.is_some_and(|(pin, _, _)| *pin != endpoint) {
            return;
        }
        let exit = self
            .pin_exit_orientation(&endpoint)
            .unwrap_or(crate::core::Orientation::Up);
        let mut stub = WireSegment::new(position, position, DEFAULT_NET_NAME);
        // Named by its pin, so every re-projection of one document draws the
        // same stub: a remote landing's projection, prepared off the frame,
        // must equal the one a local re-projection makes.
        stub.id = Uuid::new_v5(
            &endpoint.sym_uid,
            format!("naming-anchor:{}:{}", endpoint.ref_des, endpoint.pin_name).as_bytes(),
        );
        // A new isolated anchor is not part of another uncommitted wire's
        // default/nil net identity either. Allocate before collision checking.
        stub.net_id = Uuid::new_v4();
        stub.start_pin = Some(endpoint.clone());
        // A direct-on-pin power/label placement was already electrically
        // isolated. Its compatibility anchor must not invent a new contact
        // with a neighboring signal after generated routing's separation pass
        // (#1000). Shorten the invisible anchor before considering any contact;
        // retain the authored exit and the annotation's actual position.
        let mut length = GRID_PX;
        loop {
            stub.end = position + orientation_to_vec2(exit) * length;
            if !self.copper_planner().touches_foreign_copper(
                std::slice::from_ref(&stub),
                stub.net_id,
                std::slice::from_ref(&endpoint),
            ) {
                break;
            }
            if length <= 1.0 {
                // No legal integer-length anchor exists. Leave the pin visibly
                // unconnected rather than silently shorting another net.
                let warning = format!(
                    "No isolated naming anchor fits at {}.{}",
                    endpoint.ref_des, endpoint.pin_name
                );
                if !self.generated_warnings.contains(&warning) {
                    self.generated_warnings.push(warning);
                }
                return;
            }
            length = (length / 2.0).floor().max(1.0);
        }
        // Keep the isolated identity for collision checks. Once admitted, a
        // direct pin label belongs to the same generated net as its lead lines.
        if let Some((_, id, name)) = generated {
            stub.net_id = id;
            stub.net = name.to_owned();
        }
        // Deduped: the generated pass may already have drawn this exact stub,
        // and two identical segments make the compatibility layer mint the
        // same synthetic edge id twice.
        self.extend_wire_segments_deduped(vec![stub]);
    }

    /// The reverse of `ensure_naming_anchor_at` (tokito#504 M2 review,
    /// minor): when a power symbol or net label that landed exactly on a
    /// bare pin is deleted, and the #514 auto-stub it created is STILL
    /// bare — nothing else ever attached to its far end — remove that stub
    /// too, matching master (which left no wire at all for a deleted
    /// power/label with no wire of its own). If the user extended the stub
    /// (drew more wire from its free end, placed a junction/label/power
    /// there, or it now touches anything else), it is real geometry now and
    /// stays untouched. Called from `delete_selected` with each deleted
    /// naming act's position, AFTER the act itself is already removed from
    /// `net_labels`/`power_symbols`.
    fn cleanup_orphaned_naming_stub_at(&mut self, position: Pos2) {
        // `(near_pin_anchored, far_end, far_is_free)` for whichever endpoint
        // of `seg` sits at `position`, if either does.
        fn near_and_far(seg: &WireSegment, position: Pos2) -> Option<(bool, Pos2, bool)> {
            if seg.start.distance(position) <= VERTEX_JOIN_EPS {
                Some((
                    seg.start_pin.is_some(),
                    seg.end,
                    seg.end_pin.is_none() && seg.end_hier.is_none(),
                ))
            } else if seg.end.distance(position) <= VERTEX_JOIN_EPS {
                Some((
                    seg.end_pin.is_some(),
                    seg.start,
                    seg.start_pin.is_none() && seg.start_hier.is_none(),
                ))
            } else {
                None
            }
        }

        let Some((stub_id, free_end)) = self.wire_segments.iter().find_map(|seg| {
            let (near_pin_anchored, far_end, far_is_free) = near_and_far(seg, position)?;
            // `ensure_naming_anchor_at` always anchors the near end to a
            // real pin and leaves the far end free, no farther than one grid
            // step (a collision-constrained anchor can be shorter, #1000).
            (near_pin_anchored && far_is_free && position.distance(far_end) <= GRID_PX + 0.5)
                .then_some((seg.id, far_end))
        }) else {
            return;
        };
        // Confirm nothing else has attached to the free end since creation.
        let untouched = !self.wire_segments.iter().any(|s| {
            s.id != stub_id
                && (s.start.distance(free_end) <= VERTEX_JOIN_EPS
                    || s.end.distance(free_end) <= VERTEX_JOIN_EPS
                    || crate::layout::dist_point_to_segment_px(free_end, s.start, s.end) <= 4.0)
        }) && !self
            .junctions
            .iter()
            .any(|j| j.pos.distance(free_end) <= VERTEX_JOIN_EPS)
            && !self
                .net_labels
                .iter()
                .any(|l| l.pos.distance(free_end) <= VERTEX_JOIN_EPS)
            && !self
                .power_symbols
                .iter()
                .any(|p| p.pos.distance(free_end) <= VERTEX_JOIN_EPS)
            && !self
                .no_connects
                .iter()
                .any(|n| n.pos.distance(free_end) <= VERTEX_JOIN_EPS);
        if untouched {
            self.wire_segments.retain(|s| s.id != stub_id);
        }
    }

    /// The `net_id` of whatever wire segment currently touches `position`
    /// (endpoint or interior), if any — the grouping key `sync_naming_acts`
    /// uses to collect every naming act landing on the SAME physical net
    /// before deciding a winner, so two acts never see each other as
    /// "already settled by someone else" mid-decision.
    fn touched_net_id_at(&self, position: Pos2) -> Option<Uuid> {
        self.wire_segments.iter().find_map(|seg| {
            let touches =
                crate::layout::canvas::point_exactly_on_segment(position, seg.start, seg.end);
            touches.then_some(seg.net_id)
        })
    }

    /// The id a net named `name` takes: the document's net of that name (the
    /// lowest id if legacy duplicates exist), else a wire already carrying
    /// it, else one derived from the name, so two editors naming the same new
    /// net agree. A net name is unique in a document (the P3 server's
    /// `name_taken` refuses a second net with a taken name), so a naming act
    /// joins the net of its name instead of minting another.
    fn net_id_for_name(&self, name: &str) -> Uuid {
        self.core
            .document()
            .logical_nets
            .values()
            .find(|net| net.name.as_deref() == Some(name))
            .map(|net| net.id.into_uuid())
            .or_else(|| {
                self.wire_segments
                    .iter()
                    .find(|seg| seg.net == name)
                    .map(|seg| seg.net_id)
            })
            .unwrap_or_else(|| Uuid::new_v5(&NAMED_NET_NS, name.as_bytes()))
    }

    /// Renames every segment of `net_id` to `name`, moving them all onto the
    /// net of that name (`net_id_for_name`) — but ONLY if `name` actually differs
    /// from the net's current name. This is the sole net-identity mutation
    /// naming acts perform, and it runs at most once per real change: given
    /// `sync_naming_acts` always recomputes the SAME deterministic winner
    /// from the SAME candidate set on every refresh (never toggling between
    /// competing acts — see `pick_net_display_name`), a settled net is a
    /// true no-op here, so `net_id` never churns across refreshes.
    fn rename_net_if_needed(
        &mut self,
        net_id: Uuid,
        name: &str,
        sources: local_join_guard::NamingSources,
        mut refused: Option<&mut dyn FnMut(&Self) -> bool>,
    ) -> bool {
        let already_named = self
            .wire_segments
            .iter()
            .any(|seg| seg.net_id == net_id && seg.net == name);
        if already_named {
            // New named wires can have a fresh ID on a sheet already
            // connected to a saved Local net with this name.
            if !sources.is_local_only_act()
                || !local_join_guard::document_has_local_label_named(
                    self.core.document(),
                    name,
                    &self.active_sheet_id,
                )
            {
                return false;
            }
            let shared = local_join_guard::shared_local_ids(
                self.core.document(),
                &crate::core::SheetId::new(self.active_sheet_id.clone()),
                name,
            );
            if shared.len() != 1 || shared.iter().any(|id| id.into_uuid() == net_id) {
                return false;
            }
        }
        let named = local_join_guard::net_id_for_naming_act(
            self.core.document(),
            &self.active_sheet_id,
            name,
            net_id,
            sources,
            || self.net_id_for_name(name),
        );
        let changes_id = named != net_id;
        if !changes_id || refused.is_none() {
            for seg in &mut self.wire_segments {
                if seg.net_id == net_id {
                    seg.net_id = named;
                    seg.net = name.to_string();
                }
            }
            return changes_id;
        }
        let mut prior = HashMap::new();
        for seg in &mut self.wire_segments {
            if seg.net_id == net_id {
                prior.insert(
                    seg.id,
                    (seg.net_id, std::mem::replace(&mut seg.net, name.to_owned())),
                );
                seg.net_id = named;
            }
        }
        if refused.as_mut().is_some_and(|check| check(self)) {
            for seg in self.wire_segments.iter_mut() {
                if let Some((old_id, old_net)) = prior.get(&seg.id) {
                    seg.net_id = *old_id;
                    seg.net.clone_from(old_net);
                }
            }
        }
        changes_id
    }

    fn naming_trial_refused(&self) -> bool {
        let Some(trial_doc) = self.trial_core_after_projection_wire_ids() else {
            return false;
        };
        self.naming_annotations_unchanged(&trial_doc)
            && local_join_guard::refused_local_join(
                self.core.document(),
                &trial_doc,
                &self.active_sheet_id,
            )
            .is_some()
    }

    fn naming_annotations_unchanged(&self, trial: &CoreDocument) -> bool {
        // The commit guard checks explicit annotation edits as a whole.
        let before = self.core.document();
        trial.sheets.iter().all(|(id, sheet)| {
            before.sheets.get(id).is_some_and(|old| {
                old.labels == sheet.labels
                    && old.power_ports == sheet.power_ports
                    && old.hierarchical_ports == sheet.hierarchical_ports
            })
        })
    }

    fn trial_core_after_projection_wire_ids(&self) -> Option<CoreDocument> {
        self.core
            .trial_v2_after_staged(&self.staged_naming_trial()?)
    }

    fn staged_naming_trial(&self) -> Option<crate::models::SchematicDocument> {
        #[cfg(test)]
        super::core_runtime::whole_document_work::note();
        let mut staged = self.core.export_v2().ok()?;
        super::sheets::flush_projection_to_v2(self, &mut staged, &HashMap::new());
        Some(staged)
    }

    /// Continuously enforces every currently-placed power symbol's and
    /// really-named net label's naming act (tokito#504/#514 M2 review
    /// round), not just at the moment of an interactive placement/drag:
    /// every power symbol (name always real — even the "VCC" fallback is a
    /// genuine electrical identifier) and every net label whose name isn't
    /// the `DEFAULT_NET_NAME` placeholder gets `ensure_naming_anchor_at`
    /// (tokito#514's bare-pin stub), then all acts landing on the SAME net
    /// are grouped and resolved to ONE winning name via
    /// `pick_net_display_name` — master's exact deterministic tie-break
    /// (power-style name, then non-"NET"-prefixed, then shortest, then
    /// alphabetical — ported from the deleted `src/connectivity/rebuild.rs`'s
    /// `pick_display_name`), applied ONCE per net via `rename_net_if_needed`.
    ///
    /// This is NOT "whichever act this loop processes last wins" (the first
    /// review-round bug: iterating net_labels then power_symbols in array
    /// order re-decided the SAME two-way conflict on every single refresh,
    /// alternating the settled name and minting a fresh net_id on EVERY
    /// pass whenever two acts disagreed — e.g. a GND power symbol and a VCC
    /// power symbol on the same net). Grouping by net BEFORE deciding
    /// anything, then deciding once, is what makes this idempotent: given
    /// the same candidate set, the winner is always the same string,
    /// `rename_net_if_needed` sees "already correct", and net_id stays
    /// stable across every subsequent refresh.
    ///
    /// Covers annotations that reach the projection any way other than the
    /// two interactive call sites too — a loaded document, an AI-generated
    /// batch apply (`push_generated_net`), or a directly-constructed test
    /// scene — matching master's old engine, which recomputed naming fresh
    /// from every power/label on every single refresh, not just after a
    /// specific user gesture.
    fn sync_naming_acts(&mut self) {
        let promoted = if self.net_labels.iter().any(|label| label.kicad_global_scope) {
            self.trial_core_after_projection_wire_ids()
                .map(|trial| {
                    crate::core::promoted_imported_labels(
                        &trial,
                        &crate::core::SheetId::new(self.active_sheet_id.clone()),
                    )
                })
                .unwrap_or_default()
        } else {
            Default::default()
        };
        let mut acts: Vec<(Pos2, String, local_join_guard::NamingSources)> = Vec::new();
        for l in &self.net_labels {
            let name = l.name.trim();
            if !name.is_empty() && name != DEFAULT_NET_NAME {
                let mut sources = local_join_guard::NamingSources::default();
                sources.add_label(
                    l.electrical_kind(promoted.contains(&crate::core::LabelId::new(l.id))),
                );
                acts.push((l.pos, name.to_string(), sources));
            }
        }
        for p in &self.power_symbols {
            let name = p.name.trim();
            if !name.is_empty() {
                let mut sources = local_join_guard::NamingSources::default();
                sources.add_power();
                acts.push((p.pos, name.to_string(), sources));
            }
        }

        // Ensure a real anchor exists at every act's landing point (#514)
        // BEFORE grouping — this only ever ADDS a fresh segment, never
        // renames an existing one, so it can't perturb the net_id lookups
        // below regardless of order.
        for (pos, _, _) in &acts {
            self.ensure_naming_anchor_at(*pos);
        }

        let mut names_by_net: std::collections::BTreeMap<Uuid, std::collections::BTreeSet<String>> =
            std::collections::BTreeMap::new();
        let mut sources_by_net: std::collections::BTreeMap<Uuid, local_join_guard::NamingSources> =
            std::collections::BTreeMap::new();
        for (pos, name, sources) in &acts {
            if let Some(net_id) = self.touched_net_id_at(*pos) {
                names_by_net.entry(net_id).or_default().insert(name.clone());
                sources_by_net.entry(net_id).or_default().merge(*sources);
            }
        }

        let renames: Vec<_> = names_by_net
            .into_iter()
            .filter_map(|(net_id, names)| {
                let winner = pick_net_display_name(&names)?;
                let sources = sources_by_net.get(&net_id).copied().unwrap_or_default();
                Some((net_id, winner, sources))
            })
            .collect();
        if renames.is_empty() {
            return;
        }

        let multisheet = self.core.document().sheets.len() > 1;
        let original_wires = multisheet.then(|| self.wire_segments.clone());
        let mut changes_id = false;
        for (net_id, winner, sources) in &renames {
            changes_id |= self.rename_net_if_needed(*net_id, winner, *sources, None);
        }
        // Validate the batch once. Replay a refused batch in the same order
        // so independent names can still apply.
        if let Some(original_wires) = original_wires {
            if changes_id {
                if let Some(trial) = self.trial_core_after_projection_wire_ids() {
                    if self.naming_annotations_unchanged(&trial)
                        && local_join_guard::refused_local_join(
                            self.core.document(),
                            &trial,
                            &self.active_sheet_id,
                        )
                        .is_some()
                    {
                        self.wire_segments = original_wires;
                        self.replay_naming_acts(renames, &trial);
                    }
                }
            }
        }
    }

    fn replay_naming_acts(
        &mut self,
        renames: Vec<(Uuid, String, local_join_guard::NamingSources)>,
        batch: &CoreDocument,
    ) {
        let staged = self.staged_naming_trial();
        let baseline = staged
            .as_ref()
            .and_then(|staged| self.core.trial_v2_after_staged(staged));
        let sheet_id = crate::core::SheetId::new(self.active_sheet_id.clone());
        let indexed = baseline.as_ref().and_then(|baseline| {
            let imported = self.core.imported_v2(staged.as_ref()?)?;
            let raw_sheet = imported.sheets.get(&sheet_id)?;
            let sheet = baseline.sheets.get(&sheet_id)?;
            let paths = batch.sheets.get(&sheet_id)?;
            let indices_by_edge: HashMap<_, _> = self
                .wire_segments
                .iter()
                .enumerate()
                .map(|(index, wire)| (crate::core::WireEdgeId::new(wire.id), index))
                .collect();
            if indices_by_edge.len() != self.wire_segments.len()
                || sheet.wire_paths.len() != self.wire_segments.len()
                || paths.wire_paths.len() != self.wire_segments.len()
                || !self.naming_annotations_unchanged(baseline)
            {
                return None;
            }

            // Import assigns one path per segment. Map its first edge before
            // cleanup, which can simplify edges while preserving the path ID.
            let mut path_indices = HashMap::new();
            for (&id, path) in &sheet.wire_paths {
                let edge = raw_sheet.wire_paths.get(&id)?.edge_order.first()?;
                let index = *indices_by_edge.get(edge)?;
                let batch_path = paths.wire_paths.get(&id)?;
                if path.logical_net
                    != Some(crate::core::NetId::new(self.wire_segments[index].net_id))
                    || path.edges != batch_path.edges
                    || path.edge_order != batch_path.edge_order
                {
                    return None;
                }
                path_indices.insert(id, index);
            }
            if sheet.nodes != paths.nodes {
                return None;
            }
            // All replay candidates use this same geometry. If equality with
            // saved core could toggle cleanup, use the canonical trial.
            if let Some(saved) = self.core.document().sheets.get(&sheet_id) {
                let mut with_saved_ids = raw_sheet.clone();
                for (&id, path) in &mut with_saved_ids.wire_paths {
                    path.logical_net = saved.wire_paths.get(&id).and_then(|path| path.logical_net);
                }
                if &with_saved_ids == saved
                    && (!crate::core::infer_junctions(&imported, &sheet_id).is_empty()
                        || !crate::core::simplify_wire_paths(&imported, &sheet_id).is_empty())
                {
                    return None;
                }
            }
            let guard = local_join_guard::NamingJoinTrial::new(
                self.core.document(),
                baseline,
                &self.active_sheet_id,
            )?;
            Some((guard, path_indices))
        });

        let mut refused = |editor: &Self| {
            if let (Some((guard, indices)), Some(baseline)) = (&indexed, &baseline) {
                // Both complete imports validated these IDs against the same
                // item geometry. Any ID absent from both needs a full trial.
                if editor.wire_segments.iter().all(|wire| {
                    let id = crate::core::NetId::new(wire.net_id);
                    baseline.logical_nets.contains_key(&id) || batch.logical_nets.contains_key(&id)
                }) {
                    return guard.refused(|path| {
                        Some(crate::core::NetId::new(
                            editor.wire_segments[indices[&path]].net_id,
                        ))
                    });
                }
            }
            editor.naming_trial_refused()
        };
        for (net_id, winner, sources) in renames {
            self.rename_net_if_needed(net_id, &winner, sources, Some(&mut refused));
        }
    }

    pub fn drag_annotation_by_delta(&mut self, target: AnnotationDragTarget, delta: Vec2) {
        if self.dragging_annotation != Some(target) {
            return;
        }
        let targets = self.annotation_drag_targets(target);
        match target {
            AnnotationDragTarget::NetLabel(_)
            | AnnotationDragTarget::Junction(_)
            | AnnotationDragTarget::PowerSymbol(_) => {
                if self.annotation_move_snapshot.is_none() {
                    self.prepare_annotation_move(target);
                }
                // Cheap preview: the annotation follows the pointer while its
                // incident wires stay put; the orthogonal route settles at
                // release via the core engine (plan §3/§8, like symbol drag).
                for target in targets {
                    self.move_annotation_target_by_delta(target, delta);
                }
            }
            AnnotationDragTarget::NoConnect(_) | AnnotationDragTarget::TextItem(_) => {
                for target in targets {
                    self.move_annotation_target_by_delta(target, delta);
                }
                self.refresh_wire_connectivity();
            }
        }
    }

    pub fn finish_annotation_drag(&mut self, target: AnnotationDragTarget) {
        if self.dragging_annotation.take() != Some(target) {
            return;
        }
        let targets = self.annotation_drag_targets(target);
        match target {
            AnnotationDragTarget::NetLabel(_)
            | AnnotationDragTarget::Junction(_)
            | AnnotationDragTarget::PowerSymbol(_) => {
                for target in targets.iter().copied() {
                    let Some(pos) = self.annotation_target_pos(target) else {
                        continue;
                    };
                    let snapped = self.snap_annotation_terminal(pos);
                    self.set_annotation_target_pos(target, snapped);
                }
                if let Some(snapshot) = self.annotation_move_snapshot.take() {
                    self.commit_annotation_terminal_reroute(&snapshot);
                }
                // `refresh_wire_connectivity` below runs `sync_naming_acts`
                // (tokito#504/#514 M2 review fix): releasing a power/label
                // drag onto a wire (or a bare pin) is a naming act, applied
                // at the FINAL landed position after the reroute settles.
                self.refresh_wire_connectivity();
            }
            AnnotationDragTarget::NoConnect(_) => {
                for target in targets {
                    let Some(pos) = self.annotation_target_pos(target) else {
                        continue;
                    };
                    let snapped = self.snap_annotation_terminal(pos);
                    self.set_annotation_target_pos(target, snapped);
                }
                self.refresh_wire_connectivity();
            }
            AnnotationDragTarget::TextItem(_) => {
                for target in targets {
                    let Some(pos) = self.annotation_target_pos(target) else {
                        continue;
                    };
                    self.set_annotation_target_pos(target, snap_world_pos(pos));
                }
                self.refresh_wire_connectivity();
            }
        }
    }

    fn wire_endpoint_attach_points_near(&self, terminal: Pos2, terminal_net: &str) -> Vec<Pos2> {
        let mut same_net = Vec::new();
        let mut nearest_fallback: Option<(Pos2, f32)> = None;
        for seg in &self.wire_segments {
            for point in [seg.start, seg.end] {
                let distance = point.distance(terminal);
                if distance > NAMED_TERMINAL_ATTACH_RADIUS {
                    continue;
                }
                if terminal_net_matches(&seg.net, terminal_net) {
                    same_net.push(point);
                } else if nearest_fallback
                    .as_ref()
                    .map(|(_, best)| distance < *best)
                    .unwrap_or(true)
                {
                    nearest_fallback = Some((point, distance));
                }
            }
        }
        if !same_net.is_empty() {
            Self::dedup_wire_points(&mut same_net);
            same_net
        } else {
            nearest_fallback
                .map(|(point, _)| vec![point])
                .unwrap_or_default()
        }
    }

    fn dedup_wire_points(points: &mut Vec<Pos2>) {
        let mut deduped = Vec::new();
        for point in points.drain(..) {
            if !deduped
                .iter()
                .any(|existing: &Pos2| existing.distance(point) <= VERTEX_JOIN_EPS)
            {
                deduped.push(point);
            }
        }
        *points = deduped;
    }

    /// Attach freshly placed sidebar terminals (labels, power, junctions) to the
    /// wires they land on, through the SAME core path annotation-MOVE uses
    /// (`reroute_incident_wire_arms` → `route_terminal_arm` →
    /// `EditorCore::route_orthogonal`, plan §3): a terminal on a wire interior
    /// splits it into two arms meeting at the terminal; endpoint-incident arms
    /// re-route orthogonally to the terminal. Pin-anchor-scoped — no net-wide
    /// wipe, sanitize, or prune (plan §2.2/§2.3). The split + junction round-trip
    /// to core `SplitEdge`/`AddJunction` at `commit_projection`. Replaces the
    /// deleted native `materialize_wire_vertex_at` / `normalize_wire_segments`.
    fn attach_placed_annotation_terminals(&mut self, terminals: Vec<Pos2>) {
        for pos in terminals {
            // Placement already resolved a real pin/copper coordinate (#989).
            // Re-snapping here can move the attachment off that geometry even
            // when the visible junction itself remains at the exact crossing.
            self.reroute_incident_wire_arms(pos, pos);
        }
        self.refresh_wire_connectivity();
    }

    pub fn inherited_wire_net(&self) -> String {
        if let Some(from) = &self.wire_drag_from {
            for seg in &self.wire_segments {
                if seg.start_pin.as_ref() == Some(from) || seg.end_pin.as_ref() == Some(from) {
                    return seg.net.clone();
                }
            }
        }
        if let Some(net) = self.wire_chain_net_hint.as_deref() {
            if !net.trim().is_empty() {
                return net.trim().to_string();
            }
        }
        if let Some(start) = self.wire_chain_segment_start {
            // Segment list can be rebuilt/cleared (symbol-move repair) while a
            // wire-chain index still points past the end — never panic here.
            if start < self.wire_segments.len() {
                for seg in &self.wire_segments[start..] {
                    if !seg.net.is_empty() {
                        return seg.net.clone();
                    }
                }
            }
        }
        let n = self.new_wire_net.trim();
        if n.is_empty() {
            DEFAULT_NET_NAME.to_string()
        } else {
            n.to_string()
        }
    }

    fn net_id_for_wire_route(&self, a: &PinEndpoint, b: &PinEndpoint) -> uuid::Uuid {
        self.wire_segments
            .iter()
            .find(|s| {
                s.start_pin.as_ref().is_some_and(|p| p == a)
                    || s.end_pin.as_ref().is_some_and(|p| p == a)
                    || s.start_pin.as_ref().is_some_and(|p| p == b)
                    || s.end_pin.as_ref().is_some_and(|p| p == b)
            })
            .map(|s| s.net_id)
            .unwrap_or_else(uuid::Uuid::new_v4)
    }

    pub fn push_wire_between(&mut self, a: PinEndpoint, b: PinEndpoint, net: String) {
        let net_id = self.net_id_for_wire_route(&a, &b);
        self.push_wire_between_with_net_id(a, b, net, net_id);
    }

    /// Pin-to-pin hop that keeps a caller-chosen net identity (snapshot rebuilds).
    fn push_wire_between_with_net_id(
        &mut self,
        a: PinEndpoint,
        b: PinEndpoint,
        net: String,
        net_id: Uuid,
    ) {
        let (Some(pa), Some(pb)) = (self.endpoint_world(&a), self.endpoint_world(&b)) else {
            return;
        };
        self.remove_segments_between_pins(&a, &b, net_id);
        self.push_segments_between_with_exits(pa, pb, net, Some(a), Some(b), Some(net_id));
    }

    /// Apply one generated net. Thin wrapper over [`Self::route_generated_nets`]
    /// so single-net callers keep working; a real batch apply must use the
    /// batch form, because routing order and cross-net obstacle awareness only
    /// exist *between* nets (board #540).
    pub fn push_generated_net(&mut self, endpoints: Vec<PinEndpoint>, net: String) -> usize {
        self.route_generated_nets(vec![GeneratedNet {
            name: net,
            endpoints,
        }])
        .first()
        .copied()
        .unwrap_or(0)
    }

    /// Draw a whole generated batch's nets (board #540).
    ///
    /// Two passes, in this order and for these reasons:
    ///
    /// 1. **Copper.** Nets are routed in `generated_wiring::order_nets` order —
    ///    signal nets first, tightest span first; rails and ground last so a
    ///    rail can never claim the channel a signal needed (Abel, "On the
    ///    ordering of connections for automatic wire routing", 1972). Each
    ///    finished net's segments join the obstacle set the router sees, so
    ///    later nets are aware of earlier copper; core's own obstacle index is
    ///    symbol bodies only and would otherwise route every net as if the
    ///    sheet were empty.
    /// 2. **Terminals.** Every by-name net label and rail power symbol is
    ///    placed at the end by the PFLP solver in `label_placement`, against
    ///    the finished copper *and* everything that was already on the sheet.
    ///    This is what stops labels landing on each other, on a wire, or on a
    ///    user's existing symbols.
    ///
    /// Nothing here decides topology from geometry: every drawn arm keeps its
    /// `PinEndpoint` anchor, and the only place two pieces of copper become one
    /// net by touching is a tap meeting its own trunk, which core's
    /// `infer_junctions` resolves authoritatively at commit (plan §2.4).
    ///
    /// Returns, per input net in input order, the same count the old
    /// single-net entry point returned: routed hops for a drawn net, connected
    /// pins for a by-name one.
    pub fn route_generated_nets(&mut self, nets: Vec<GeneratedNet>) -> Vec<usize> {
        self.route_generated_nets_with(nets, GeneratedWiring::Auto)
    }

    /// [`Self::route_generated_nets`] with the rendering choice forced.
    ///
    /// [`GeneratedWiring::LabelsOnly`] reproduces the pre-#540 rendering
    /// exactly — every net by name, a stub and a label or power symbol per pin
    /// — and exists so a test can assert the **electrical** result is
    /// identical either way: only the drawing changes.
    pub fn route_generated_nets_with(
        &mut self,
        nets: Vec<GeneratedNet>,
        mode: GeneratedWiring,
    ) -> Vec<usize> {
        use crate::layout::generated_wiring as gw;
        use crate::layout::layout_cleanup::classify_net_role;
        let _span = tracing::debug_span!(
            "generated_route_batch",
            net_count = nets.len(),
            wiring_mode = ?mode
        )
        .entered();

        let mut resolved: Vec<ResolvedGeneratedNet> = Vec::with_capacity(nets.len());
        for net in nets {
            let mut pins: Vec<PinEndpoint> = Vec::new();
            let mut sites: Vec<gw::PinSite> = Vec::new();
            for endpoint in net.endpoints {
                if pins.contains(&endpoint) {
                    continue;
                }
                let Some(pos) = self.endpoint_world(&endpoint) else {
                    continue;
                };
                let exit = self
                    .pin_exit_orientation(&endpoint)
                    .map(orientation_to_vec2)
                    .unwrap_or(Vec2::new(1.0, 0.0));
                pins.push(endpoint);
                sites.push(gw::PinSite::new(pos, exit));
            }
            let role = classify_net_role(&net.name);
            let net_id = self.route_net_id(pins.first());
            resolved.push(ResolvedGeneratedNet {
                name: net.name,
                role,
                net_id,
                net_pins: pins.clone(),
                pins,
                sites,
                connected: 0,
            });
        }

        let keys: Vec<gw::NetOrderKey> = resolved
            .iter()
            .map(|net| gw::NetOrderKey {
                role: net.role,
                span: gw::net_span(&net.sites),
                pins: net.sites.len(),
            })
            .collect();

        let generated_from = self.wire_segments.len();
        let mut tracks = gw::TrackAllocator::new();
        // Copper already on the sheet counts as an obstacle too — a generated
        // net must route around the user's existing wires, not through them.
        let mut copper: Vec<crate::core::Rect> = self
            .wire_segments
            .iter()
            .map(segment_obstacle_rect)
            .collect();
        let mut terminals: Vec<GeneratedTerminal> = Vec::new();

        for idx in gw::order_nets(&keys) {
            let net = resolved[idx].clone();
            if net.pins.is_empty() {
                continue;
            }
            resolved[idx].connected = if matches!(mode, GeneratedWiring::LabelsOnly) {
                self.generated_wiring_stats
                    .record_deferred(DeferralReason::LabelsOnlyMode);
                self.defer_net_to_name(&net, &net.pins, &net.sites, &mut terminals)
            } else if net.role.is_power() {
                // A rail is drawn per cluster; `draw_generated_rail` records
                // its own per-cluster outcome, since one net can produce both
                // drawn clusters and deferred ones.
                self.draw_generated_rail(&net, &mut tracks, &mut copper, &mut terminals)
            } else if let Some(reason) =
                crate::layout::copper::precopper_deferral_reason(&net.sites, net.role)
            {
                self.generated_wiring_stats.record_deferred(reason);
                self.defer_net_to_name(&net, &net.pins, &net.sites, &mut terminals)
            } else {
                match self
                    .copper_planner()
                    .plan_generated_copper(&net, &mut tracks, &copper)
                {
                    Ok(plan) => {
                        // `record_drawn` must follow the commit, not precede
                        // it: `commit_generated_copper` returns 0 when every
                        // planned segment was deduped away or refused
                        // because it would have shorted a different net's
                        // copper (tokito#667 review) — a plan that landed no
                        // copper is not "drawn".
                        let hops = self.commit_generated_copper(plan, &mut copper);
                        if hops > 0 {
                            self.generated_wiring_stats.record_drawn();
                        } else {
                            self.generated_wiring_stats
                                .record_deferred(DeferralReason::PostRouteRejected);
                        }
                        hops
                    }
                    Err(refusal) => {
                        self.generated_wiring_stats
                            .record_deferred(DeferralReason::from(refusal));
                        self.defer_net_to_name(&net, &net.pins, &net.sites, &mut terminals)
                    }
                }
            };
        }

        self.place_generated_terminals(terminals);
        self.split_generated_copper_at_touchpoints(generated_from);
        resolved.into_iter().map(|net| net.connected).collect()
    }

    /// Everything [`CopperPlanner`] reads, borrowed from this editor.
    ///
    /// Built fresh per call on purpose: each committed net becomes an obstacle
    /// for the next, so a planner cached across calls would plan against a
    /// stale sheet.
    fn copper_planner(&self) -> CopperPlanner<'_, EditorCore> {
        CopperPlanner {
            router: &self.core,
            sheet_id: &self.active_sheet_id,
            symbols: &self.symbols,
            wire_segments: &self.wire_segments,
            fixed_obstacles: self.generated_fixed_obstacles(),
            route_bounds: Some(self.generated_route_bounds()),
        }
    }

    fn generated_fixed_obstacles(&self) -> Vec<crate::core::Rect> {
        let to_core = |rect: Rect| {
            crate::core::Rect::new(
                crate::core::Point::new(rect.min.x.round() as i64, rect.min.y.round() as i64),
                crate::core::Point::new(rect.max.x.round() as i64, rect.max.y.round() as i64),
            )
        };
        crate::layout::canvas::title_block_world_rect(self.active_sheet_bounds_world())
            .into_iter()
            .map(to_core)
            .collect()
    }

    fn generated_route_bounds(&self) -> crate::core::Rect {
        let sheet = self
            .active_sheet_bounds_world()
            .shrink(crate::layout::canvas::GRID_PX * 2.0);
        crate::core::Rect::new(
            crate::core::Point::new(sheet.min.x.round() as i64, sheet.min.y.round() as i64),
            crate::core::Point::new(sheet.max.x.round() as i64, sheet.max.y.round() as i64),
        )
    }

    /// Why each net of every generated-wiring pass since the last
    /// [`Self::take_generated_wiring_stats`] was drawn as copper or deferred
    /// to a by-name label.
    ///
    /// Before tokito#667 Phase 3 all four by-name exits returned the same
    /// `None` through the same call, so the distribution behind the fallback
    /// was unobservable — and it is exactly the distribution that decides
    /// whether drawing work belongs in the router, in the caps, or in
    /// placement.
    pub fn generated_wiring_stats(&self) -> &DeferralStats {
        &self.generated_wiring_stats
    }

    /// Read and reset the accumulator, so a caller can attribute counts to one
    /// apply batch rather than to the editor's whole lifetime.
    pub fn take_generated_wiring_stats(&mut self) -> DeferralStats {
        std::mem::take(&mut self.generated_wiring_stats)
    }

    /// Split freshly generated copper wherever another wire of the SAME net
    /// ends on its interior, so every T meets at a real vertex.
    ///
    /// Electrically this changes nothing — the `SchematicDocument` → core
    /// adapter performs exactly this split itself, at
    /// `interior_semantic_points`. The reason to do it here is that the
    /// adapter's split mints synthetic edge ids derived from the parent
    /// segment's id plus an ordinal, those ids come back into the projection
    /// as ordinary segment ids on the next hydrate, and the following export
    /// then mints the *same* synthetic id again for the parent's split —
    /// `DuplicateItemId { … "wire edge" }`, which makes the whole document
    /// fail validation and silently drops every net from the exported netlist.
    /// Trunk-and-tap wiring produces far more interior touchpoints than the
    /// old one-stub-per-pin rendering ever did, so this went from theoretical
    /// to load-bearing.
    ///
    /// Scoped so it can never act as the banned global cleanup: **only segments
    /// this call created** are considered. Everything already on the sheet is
    /// left exactly as it was.
    ///
    /// It splits at *every* semantic point the adapter itself would use — any
    /// wire endpoint, symbol pin, label, power port, junction or no-connect —
    /// not only same-net ones. That is deliberate and it cannot merge nets:
    /// splitting a segment into collinear pieces is electrically a no-op, and
    /// the adapter performs the identical split a moment later. Restricting it
    /// to same-net points would leave exactly the foreign touchpoints that
    /// trigger the id collision this exists to prevent.
    fn split_generated_copper_at_touchpoints(&mut self, from_index: usize) {
        const EPS: f32 = 0.5;
        if from_index >= self.wire_segments.len() {
            return;
        }
        // Everything the adapter itself treats as a semantic point on a wire:
        // other wires' endpoints, symbol pins, and the annotation terminals.
        // Splitting at all of them — not just same-net endpoints — is what
        // makes the export idempotent, and it is electrically neutral because
        // the adapter would split at exactly these points anyway.
        let mut points: Vec<Pos2> = Vec::new();
        for seg in &self.wire_segments {
            points.push(seg.start);
            points.push(seg.end);
        }
        for sym in &self.symbols {
            for pin in &sym.pins {
                points.push(crate::layout::canvas::symbol_pin_world(sym, pin));
            }
        }
        points.extend(self.net_labels.iter().map(|l| l.pos));
        points.extend(self.power_symbols.iter().map(|p| p.pos));
        points.extend(self.junctions.iter().map(|j| j.pos));
        points.extend(self.no_connects.iter().map(|n| n.pos));

        let tail: Vec<WireSegment> = self.wire_segments.split_off(from_index);
        // Rebuilt pieces go back through the dedupe: two segments that overlap
        // along the same run split at the same points and would otherwise
        // produce identical copper.
        let mut rebuilt: Vec<WireSegment> = Vec::with_capacity(tail.len());
        for seg in tail {
            let horizontal = (seg.start.y - seg.end.y).abs() <= EPS;
            let vertical = (seg.start.x - seg.end.x).abs() <= EPS;
            if !horizontal && !vertical {
                rebuilt.push(seg);
                continue;
            }
            let mut cuts: Vec<Pos2> = points
                .iter()
                .copied()
                .filter(|p| {
                    crate::layout::dist_point_to_segment_px(*p, seg.start, seg.end) <= EPS
                        && p.distance(seg.start) > EPS
                        && p.distance(seg.end) > EPS
                })
                .collect();
            if cuts.is_empty() {
                rebuilt.push(seg);
                continue;
            }
            cuts.sort_by(|a, b| a.distance(seg.start).total_cmp(&b.distance(seg.start)));
            cuts.dedup_by(|a, b| a.distance(*b) <= EPS);

            let mut cursor = seg.start;
            let mut pieces: Vec<WireSegment> = Vec::with_capacity(cuts.len() + 1);
            for cut in cuts.into_iter().chain(std::iter::once(seg.end)) {
                if cursor.distance(cut) <= EPS {
                    continue;
                }
                let mut piece = WireSegment::new(cursor, cut, seg.net.clone());
                piece.net_id = seg.net_id;
                pieces.push(piece);
                cursor = cut;
            }
            if pieces.is_empty() {
                rebuilt.push(seg);
                continue;
            }
            // Anchors live on the outer ends only — the interior joints are
            // free nodes, exactly as the adapter would have made them.
            if let Some(first) = pieces.first_mut() {
                first.start_pin = seg.start_pin.clone();
                first.start_hier = seg.start_hier.clone();
            }
            if let Some(last) = pieces.last_mut() {
                last.end_pin = seg.end_pin.clone();
                last.end_hier = seg.end_hier.clone();
            }
            rebuilt.extend(pieces);
        }
        self.extend_wire_segments_deduped(rebuilt);
        self.mark_generated_tee_junctions(from_index);
    }

    /// Record a junction dot wherever three or more wire ends now meet.
    ///
    /// tokito#697. Core infers a T when a path's *true end* lands in the
    /// **interior** of another segment (`infer_junctions` →
    /// `covered_interior_coordinates`). That is the right rule, and this
    /// function exists because the split above defeats it: having already cut
    /// the crossed run at exactly that point, the meeting place is a shared
    /// ENDPOINT of three segments and interior to none of them, so core
    /// correctly finds no stab and adds no dot.
    ///
    /// The result was that every multi-pin signal net drawn as copper exported
    /// ambiguous — a reader could not tell a connection from a crossing, which
    /// is the one thing a junction dot exists to say. It went unnoticed because
    /// the eval corpus's only multi-pin nets are power rails, deferred to
    /// by-name labels, so nothing drawn as copper had a T to dot.
    ///
    /// Degree is counted over wire ends only. A pin is not a junction (the
    /// symbol is the connection), and neither is a label or power terminal —
    /// those own their own geometry. Three wire ends meeting is a T by
    /// construction, which is precisely what the splitter just built.
    fn mark_generated_tee_junctions(&mut self, from_index: usize) {
        use std::collections::BTreeMap;
        const EPS: f32 = 0.5;

        if from_index >= self.wire_segments.len() {
            return;
        }

        // Quantise to the grid so two ends that agree to within EPS land in
        // the same bucket; float positions never compare equal otherwise.
        let key = |p: Pos2| ((p.x / EPS).round() as i64, (p.y / EPS).round() as i64);
        let mut degree: BTreeMap<(i64, i64), (usize, Pos2)> = BTreeMap::new();
        for seg in &self.wire_segments {
            for end in [seg.start, seg.end] {
                let entry = degree.entry(key(end)).or_insert((0, end));
                entry.0 += 1;
            }
        }

        let pin_positions: Vec<Pos2> = self
            .symbols
            .iter()
            .flat_map(|sym| {
                sym.pins
                    .iter()
                    .map(move |pin| crate::layout::canvas::symbol_pin_world(sym, pin))
            })
            .collect();

        for (count, pos) in degree.into_values() {
            if count < 3 {
                continue;
            }
            if pin_positions.iter().any(|p| p.distance(pos) <= EPS) {
                continue;
            }
            if self.junctions.iter().any(|j| j.pos.distance(pos) <= EPS) {
                continue;
            }
            self.junctions.push(Junction {
                id: Uuid::new_v4(),
                pos,
            });
        }
    }

    fn commit_generated_copper(
        &mut self,
        plan: GeneratedCopper,
        copper: &mut Vec<crate::core::Rect>,
    ) -> usize {
        for (a, b) in &plan.replaced {
            self.remove_segments_between_pins(a, b, plan.net_id);
        }
        let appended = self.extend_wire_segments_deduped(plan.segments);
        copper.extend(appended.added.iter().map(segment_obstacle_rect));
        // Report what landed, not what was planned. A plan whose copper was
        // entirely collapsed into existing identical runs, or refused because
        // it would have shorted, connected nothing new — saying otherwise makes
        // `apply_edit_batch` mark the op applied when the canvas never changed.
        if appended.changed() {
            plan.hops
        } else {
            0
        }
    }

    /// Append copper, collapsing any segment that exactly repeats one already on
    /// the canvas — **without ever losing an anchor**.
    ///
    /// Two pins of a rail cluster can share a coordinate on the trunk axis, so
    /// their taps route onto the same grid line and produce byte-identical
    /// segments. Duplicated copper is never wanted: the v2→core adapter rejects
    /// the whole document over it (`DuplicateItemId { … "wire edge" }`), which
    /// silently drops every net from the exported netlist.
    ///
    /// Collapsing on geometry alone is not safe, though, and that was a real
    /// defect. A segment is identified by geometry **and net id**, and a
    /// collapse *merges* the incoming segment's anchors into the survivor:
    ///
    /// * Same geometry, same net, incoming carries a `PinEndpoint`/hier anchor
    ///   the survivor lacks — the anchor is promoted onto the survivor.
    ///   Dropping the segment outright used to discard that pin anchor, and
    ///   connectivity comes only from anchors (plan §2.4), so the pin quietly
    ///   stopped being on the net.
    /// * Same geometry, **different** net — refuse it. Two coincident segments
    ///   share endpoints, so they would be one node after import: a short. The
    ///   planners are supposed to have prevented this
    ///   ([`Self::touches_foreign_copper`]); this is the last line of defence,
    ///   and dropping is the safe direction.
    ///
    /// Returns the segments that actually landed, so the caller can report what
    /// really happened rather than what it intended.
    fn extend_wire_segments_deduped(&mut self, segments: Vec<WireSegment>) -> AppendedCopper {
        let mut index: std::collections::BTreeMap<SegmentGeometryKey, usize> = self
            .wire_segments
            .iter()
            .enumerate()
            .map(|(idx, seg)| (segment_geometry_key(seg), idx))
            .collect();

        let mut appended = AppendedCopper::default();
        for seg in segments {
            let key = segment_geometry_key(&seg);
            let Some(existing_idx) = index.get(&key).copied() else {
                index.insert(key, self.wire_segments.len());
                appended.added.push(seg.clone());
                self.wire_segments.push(seg);
                continue;
            };
            let existing = &mut self.wire_segments[existing_idx];
            if existing.net_id != seg.net_id {
                appended.refused += 1;
                continue;
            }
            // Same run, same net: keep one segment, keep every anchor. The
            // survivor's own anchors always win — they are already committed
            // geometry — so this only ever fills in a hole.
            let forward = existing.start.distance(seg.start) <= existing.start.distance(seg.end);
            let (incoming_start, incoming_end) = if forward {
                (&seg.start_pin, &seg.end_pin)
            } else {
                (&seg.end_pin, &seg.start_pin)
            };
            let (incoming_start_hier, incoming_end_hier) = if forward {
                (&seg.start_hier, &seg.end_hier)
            } else {
                (&seg.end_hier, &seg.start_hier)
            };
            for (slot, incoming) in [
                (&mut existing.start_pin, incoming_start),
                (&mut existing.end_pin, incoming_end),
            ] {
                if slot.is_none() && incoming.is_some() {
                    *slot = incoming.clone();
                    appended.anchors_merged += 1;
                }
            }
            for (slot, incoming) in [
                (&mut existing.start_hier, incoming_start_hier),
                (&mut existing.end_hier, incoming_end_hier),
            ] {
                if slot.is_none() && incoming.is_some() {
                    *slot = incoming.clone();
                    appended.anchors_merged += 1;
                }
            }
        }
        appended
    }

    /// Rails and ground: local copper per cluster, one power symbol per
    /// cluster, and by-name connection *between* clusters.
    ///
    /// This is the drawing an engineer actually makes, and it is Weave's
    /// (arXiv:2607.03835) rule that ground and supply nets are realised as
    /// flags rather than wires across the sheet. What changes versus the old
    /// pass is that a bar of adjacent ground pins now gets ONE symbol instead
    /// of one per pin, which is where most of the #540 label jumble came from.
    fn draw_generated_rail(
        &mut self,
        net: &ResolvedGeneratedNet,
        tracks: &mut crate::layout::generated_wiring::TrackAllocator,
        copper: &mut Vec<crate::core::Rect>,
        terminals: &mut Vec<GeneratedTerminal>,
    ) -> usize {
        use crate::layout::generated_wiring as gw;
        let clusters = gw::cluster_sites(
            &net.sites,
            crate::layout::canvas::GRID_PX * gw::RAIL_CLUSTER_GRIDS,
        );
        let mut connected = 0usize;
        for members in clusters {
            let pins: Vec<PinEndpoint> = members.iter().map(|i| net.pins[*i].clone()).collect();
            let sites: Vec<gw::PinSite> = members.iter().map(|i| net.sites[*i]).collect();
            let cluster = ResolvedGeneratedNet {
                name: net.name.clone(),
                role: net.role,
                net_id: net.net_id,
                pins: pins.clone(),
                // Never narrowed: another cluster's pin is still this net's
                // pin, and touching it is not a short (board #579).
                net_pins: net.net_pins.clone(),
                sites: sites.clone(),
                connected: 0,
            };
            let mut terminal_origin = sites[0].pos;
            let mut terminal_exit = sites[0].exit;
            let mut terminal_pin = Some(pins[0].clone());
            if sites.len() >= 2 {
                match self
                    .copper_planner()
                    .plan_generated_copper(&cluster, tracks, copper)
                {
                    Ok(plan) => {
                        if let Some((origin, exit)) = plan.terminal {
                            terminal_origin = origin;
                            terminal_exit = exit;
                            terminal_pin = None;
                        } else {
                            // MST fallback: hang the symbol off the last pin's own
                            // exit rather than an arbitrary interior point.
                            let last = sites.len() - 1;
                            terminal_origin = sites[last].pos;
                            terminal_exit = sites[last].exit;
                            terminal_pin = Some(pins[last].clone());
                        }
                        // Same reasoning as the signal-net path above: only
                        // count this cluster as drawn once the commit
                        // reports copper actually landed, not merely that a
                        // plan existed.
                        if self.commit_generated_copper(plan, copper) > 0 {
                            self.generated_wiring_stats.record_drawn_rail();
                        } else {
                            self.generated_wiring_stats
                                .record_deferred(DeferralReason::PostRouteRejected);
                        }
                    }
                    Err(refusal) => {
                        // Cluster copper is undrawable — degrade to the old
                        // one-terminal-per-pin form rather than losing the net.
                        self.generated_wiring_stats
                            .record_deferred(DeferralReason::from(refusal));
                        connected += self.defer_net_to_name(net, &pins, &sites, terminals);
                        continue;
                    }
                }
            } else {
                // A one-pin cluster is a lone power pin: there is no copper to
                // draw, only a flag. Counted as the power role rather than as
                // a router failure, because no route was ever attempted.
                self.generated_wiring_stats
                    .record_deferred(DeferralReason::PowerRole);
            }
            terminals.push(GeneratedTerminal {
                key: format!("{}:{}:{}", net.name, pins[0].ref_des, pins[0].pin_name),
                net: net.name.clone(),
                net_id: net.net_id,
                origin: terminal_origin,
                exit: terminal_exit,
                start_pin: terminal_pin,
                own_pins: net.net_pins.clone(),
                // The whole cluster rides on this one symbol: its pins are
                // wired to each other by the trunk, but nothing puts them on
                // the *named* net until the flag lands (tokito#693).
                covered_pins: pins.clone(),
                power: true,
            });
            connected += pins.len();
        }
        connected
    }

    /// Queue one terminal per pin for the label pass — the genuinely far nets
    /// and buses that stay by-name.
    ///
    /// `pins`/`sites` are the pins to *emit a terminal for* (a single rail
    /// cluster, when `draw_generated_rail` degrades); `net.pins` is what the
    /// separation check may legitimately touch. Those are different lists and
    /// conflating them narrowed `own_pins` to the cluster, so a pin of the very
    /// same net sitting in another cluster counted as a foreign touch — which
    /// it can never be (board #579).
    fn defer_net_to_name(
        &mut self,
        net: &ResolvedGeneratedNet,
        pins: &[PinEndpoint],
        sites: &[crate::layout::generated_wiring::PinSite],
        terminals: &mut Vec<GeneratedTerminal>,
    ) -> usize {
        let power = net.role.is_power();
        for (pin, site) in pins.iter().zip(sites) {
            terminals.push(GeneratedTerminal {
                key: format!("{}:{}:{}", net.name, pin.ref_des, pin.pin_name),
                net: net.name.clone(),
                net_id: net.net_id,
                origin: site.pos,
                exit: site.exit,
                start_pin: Some(pin.clone()),
                own_pins: net.net_pins.clone(),
                covered_pins: vec![pin.clone()],
                power,
            });
        }
        pins.len()
    }

    /// Place every queued terminal at once, conflict-aware, then emit its stub
    /// plus its label or power symbol.
    fn place_generated_terminals(&mut self, terminals: Vec<GeneratedTerminal>) {
        use crate::layout::label_placement as lp;
        if terminals.is_empty() {
            return;
        }
        let mut obstacles: Vec<lp::LabelObstacle> = Vec::new();
        if let Some(title) =
            crate::layout::canvas::title_block_world_rect(self.active_sheet_bounds_world())
        {
            obstacles.push(lp::LabelObstacle::fixed(title));
        }
        for sym in &self.symbols {
            obstacles.push(lp::LabelObstacle::fixed(
                crate::layout::layout_cleanup::body_rect(sym),
            ));
            // ...and the `RefDes · Value` band, which is painted OUTSIDE the
            // body and so is invisible to `body_rect` by that function's own
            // documented design ("pins included, no field text"). Handing the
            // solver bodies alone is what let `VBUS` land across `C2 · 100n`
            // and `C3 · 100n` in the 2026-09-04 report — the text was never in
            // the obstacle set, so nothing was violated as far as the solver
            // knew (tokito#667 Phase 4).
            //
            // Deliberately not `envelope()`: that is a *placement* clearance
            // and every pin sits inside it, so using it here would leave a
            // crowded terminal with no legal candidate at all.
            obstacles.extend(
                crate::layout::layout_cleanup::field_text_rect(sym).map(lp::LabelObstacle::fixed),
            );
        }
        for seg in &self.wire_segments {
            // Tagged with its net: a terminal belongs on its own net's copper.
            obstacles.push(lp::LabelObstacle::copper(
                lp::wire_world_rect(seg),
                seg.net.clone(),
            ));
        }
        for label in &self.net_labels {
            obstacles.push(lp::LabelObstacle::fixed(lp::sized_label_world_rect(
                &label.name,
                label.kind,
                label.shape,
                label.text_height_nm,
                label.pos,
                label.rotation_deg,
            )));
        }
        for power in &self.power_symbols {
            obstacles.push(lp::LabelObstacle::fixed(lp::power_world_rect(
                &power.name,
                power.pos,
            )));
        }
        for text in &self.text_items {
            obstacles.push(lp::LabelObstacle::fixed(Rect::from_center_size(
                text.pos,
                Vec2::new(text.text.chars().count() as f32 * 6.2, 18.0),
            )));
        }

        let requests: Vec<lp::LabelRequest> = terminals
            .iter()
            .map(|terminal| lp::LabelRequest {
                key: terminal.key.clone(),
                name: terminal.net.clone(),
                shape: terminal_label_shape(terminal),
                origin: terminal.origin,
                exit: terminal.exit,
            })
            .collect();
        let (placements, lead_lines) = {
            let mut separation = TerminalSeparator::new(self, &terminals);
            let placements = lp::place_labels(&requests, &obstacles, &mut separation);
            (placements, separation.accepted)
        };

        // The lead lines the separation pass actually approved, in the order it
        // approved them — not re-routed from the anchors. Re-routing was safe
        // only while the checker walked in lock-step with the drawing; the
        // solver seats terminals most-constrained-first, so a stub re-derived
        // in *request* order would be planned against a sheet that does not
        // yet hold the copper it was cleared against, and would not be the
        // copper that was cleared (tokito#667 Phase 4).
        for segments in lead_lines {
            self.extend_wire_segments_deduped(segments);
        }

        for (terminal, placement) in terminals.into_iter().zip(placements) {
            let Some(placement) = placement else {
                // Every candidate would have put this terminal's lead line on
                // another net's copper. Drawing it anyway merges the two nets
                // and changes the netlist — a silent electrical fault is
                // strictly worse than a visibly missing connection, so refuse
                // and say so.
                self.generated_warnings.push(format!(
                    "{} at {} could not be terminated without touching another net; \
                     no label was placed, so that pin is NOT on the net and the \
                     netlist is missing the connection.",
                    terminal.net, terminal.key
                ));
                // ...and record it as standing state, not just as one drained
                // warning string. The warning becomes a toast that scrolls
                // away; this becomes an ERC violation the design carries until
                // the pin is really wired (tokito#693). Silence here is the
                // whole defect: the sheet looks finished and the netlist is
                // short a ground.
                let record = UnplacedTerminal {
                    net: terminal.net.clone(),
                    key: terminal.key.clone(),
                    pos: terminal.origin,
                    pins: terminal
                        .covered_pins
                        .iter()
                        .map(|pin| (pin.ref_des.clone(), pin.pin_name.clone()))
                        .collect(),
                };
                // Keyed, so re-running the same batch replaces its own entry
                // instead of stacking duplicate markers on one pin.
                if let Some(slot) = self
                    .unplaced_terminals
                    .iter_mut()
                    .find(|existing| existing.key == record.key)
                {
                    *slot = record;
                } else {
                    self.unplaced_terminals.push(record);
                }
                continue;
            };
            // tokito#669: record the pin this terminal was solved FOR, and the
            // offset the solver chose, so a later change to that pin's
            // geometry (hosted-catalog enrichment, a part swap, a symbol drag)
            // carries the annotation along instead of stranding it in empty
            // space while the copper moves. `terminal.start_pin` is the pin
            // the site was generated from, so no inference is involved.
            let anchor = terminal.start_pin.as_ref().and_then(|pin| {
                crate::layout::canvas::label_anchor_for(&self.symbols, pin, placement.anchor)
            });
            if placement.anchor == terminal.origin {
                if let Some(pin) = &terminal.start_pin {
                    self.ensure_terminal_anchor(
                        placement.anchor,
                        Some((pin, terminal.net_id, &terminal.net)),
                    );
                }
            }
            if terminal.power {
                self.power_symbols.push(PowerSymbol {
                    id: Uuid::new_v4(),
                    name: terminal.net.clone(),
                    pos: placement.anchor,
                    anchor,
                });
            } else {
                // Global so same-named labels connect across the sheet by name
                // (Local labels only cross-link via hierarchical ports — see
                // connectivity::rebuild). This is what makes the by-name net
                // actually electrically one net.
                self.net_labels.push(NetLabel {
                    kicad_global_scope: false,
                    text_height_nm: None,
                    shape: None,
                    id: Uuid::new_v4(),
                    name: terminal.net.clone(),
                    pos: placement.anchor,
                    kind: crate::models::NetLabelKind::Global,
                    rotation_deg: placement.rotation_deg,
                    anchor,
                });
            }
        }
    }

    /// Pin-to-pin wiring is always pairwise: after a pin lands, stop chaining so
    /// the next click starts a fresh route instead of extending A→B→C.
    fn reset_wire_chain_after_pin_commit(&mut self) {
        self.wire_drag_from = None;
        self.wire_chain_segment_start = None;
        self.wire_chain_last = None;
        self.wire_chain_net_hint = None;
        self.wire_chain_start_hier = None;
    }

    /// P4: start a wire chain on a sheet-symbol pin or hierarchical port. The
    /// anchor is stamped onto the first segment when the chain commits.
    pub fn start_wire_from_hier(
        &mut self,
        point: Pos2,
        net: String,
        anchor: crate::layout::canvas::HierAnchorRef,
    ) {
        self.start_wire_from_named_terminal(point, net);
        self.wire_chain_start_hier = Some(anchor);
    }

    /// P4: finish a wire chain on a sheet-symbol pin or hierarchical port. Tags
    /// the terminal segment's endpoint (and any pending start terminal) with its
    /// hier anchor so the core binds the wire to that boundary crossing. Returns
    /// true when a chain was committed (false when it merely started one).
    pub fn finish_wire_at_hier(
        &mut self,
        point: Pos2,
        net: String,
        anchor: crate::layout::canvas::HierAnchorRef,
    ) -> bool {
        let point = self.snap_world(point);
        let net = net.trim().to_string();
        if !self.wire_chain_active() {
            self.start_wire_from_hier(point, net, anchor);
            return false;
        }
        let chain_start = self.wire_chain_segment_start;
        let _ = self.append_wire_point(point, net.clone());
        if let Some(start) = chain_start.filter(|s| *s < self.wire_segments.len()) {
            if !net.is_empty() {
                for seg in &mut self.wire_segments[start..] {
                    seg.net = net.clone();
                }
            }
            if let Some(a) = self.wire_chain_start_hier.take() {
                self.wire_segments[start].start_hier = Some(a);
            }
            if let Some(last) = self.wire_segments.last_mut() {
                last.end = point;
                last.end_hier = Some(anchor);
            }
        }
        self.reset_wire_chain_after_pin_commit();
        true
    }

    /// Finish a wire chain at a pin. Keeps user-placed bends from in-progress clicks.
    pub fn commit_wire_to_pin(&mut self, from: PinEndpoint, to: PinEndpoint, net: String) {
        let chain_start = self.wire_chain_segment_start;
        let has_chain = chain_start
            .map(|s| s < self.wire_segments.len())
            .unwrap_or(false);

        if has_chain {
            let chain_start = chain_start.unwrap();
            let net_id = self.net_id_for_wire_route(&from, &to);
            let from_world = self.endpoint_world(&from);
            let to_world = self.endpoint_world(&to);
            if let Some(to_world) = to_world {
                let route_start = self
                    .wire_chain_last
                    .or_else(|| self.wire_segments.last().map(|s| s.end));
                if let Some(route_start) = route_start {
                    if route_start.distance(to_world) > 0.5 {
                        self.push_segments_between_with_exits(
                            route_start,
                            to_world,
                            net.clone(),
                            None,
                            Some(to.clone()),
                            Some(net_id),
                        );
                    } else if let Some(last) = self.wire_segments.last_mut() {
                        last.end = to_world;
                        last.end_pin = Some(to.clone());
                    }
                }
            }
            if let Some(first) = self.wire_segments.get_mut(chain_start) {
                first.start_pin = Some(from.clone());
                if let Some(from_world) = from_world {
                    first.start = from_world;
                }
                if let Some(a) = self.wire_chain_start_hier.take() {
                    first.start_hier = Some(a);
                }
            }
            for seg in &mut self.wire_segments[chain_start..] {
                seg.net_id = net_id;
                seg.net = net.clone();
            }
        } else {
            self.discard_wire_chain();
            self.push_wire_between(from, to.clone(), net);
        }

        self.reset_wire_chain_after_pin_commit();
    }

    pub fn start_wire_from_pin(&mut self, pin: PinEndpoint) {
        self.wire_drag_from = Some(pin.clone());
        self.wire_chain_last = self.endpoint_world(&pin);
        self.wire_chain_segment_start = Some(self.wire_segments.len());
        self.wire_chain_net_hint = None;
    }

    pub fn start_wire_from_point(&mut self, point: Pos2) {
        let point = self.snap_world(point);
        self.wire_drag_from = None;
        self.wire_chain_last = Some(point);
        self.wire_chain_segment_start = Some(self.wire_segments.len());
        self.wire_chain_net_hint = None;
    }

    pub fn start_wire_from_named_terminal(&mut self, point: Pos2, net: String) {
        let point = self.snap_world(point);
        self.wire_drag_from = None;
        self.wire_chain_last = Some(point);
        self.wire_chain_segment_start = Some(self.wire_segments.len());
        self.wire_chain_net_hint = Some(net.trim().to_string()).filter(|net| !net.is_empty());
    }

    pub fn retag_wire_chain_net(&mut self, net: &str) {
        let net = net.trim();
        if net.is_empty() {
            return;
        }
        if let Some(start) = self.wire_chain_segment_start {
            if start < self.wire_segments.len() {
                for seg in &mut self.wire_segments[start..] {
                    seg.net = net.to_string();
                }
            }
        }
        self.wire_chain_net_hint = Some(net.to_string());
    }

    pub fn finish_wire_at_named_terminal(&mut self, point: Pos2, net: String) {
        let point = self.snap_world(point);
        let net = net.trim().to_string();
        if net.is_empty() {
            return;
        }

        if !self.wire_chain_active() {
            self.start_wire_from_named_terminal(point, net);
            return;
        }

        let chain_start = self.wire_chain_segment_start;
        let _ = self.append_wire_point(point, net.clone());
        if let Some(start) = chain_start.filter(|start| *start <= self.wire_segments.len()) {
            for seg in &mut self.wire_segments[start..] {
                seg.net = net.clone();
            }
        }
        self.wire_drag_from = None;
        self.wire_chain_last = Some(point);
        self.wire_chain_segment_start = Some(self.wire_segments.len());
        self.wire_chain_net_hint = Some(net);
    }

    pub fn append_wire_point(&mut self, point: Pos2, net: String) -> bool {
        let point = self.snap_world(point);
        let Some(start) = self.wire_chain_last else {
            self.start_wire_from_point(point);
            return false;
        };
        if start.distance(point) <= 0.5 {
            return false;
        }
        let before = self.wire_segments.len();
        let starts_from_pin = self.wire_chain_segment_start == Some(self.wire_segments.len())
            && self.wire_drag_from.is_some();
        let start_pin = if starts_from_pin {
            self.wire_drag_from.clone()
        } else {
            None
        };
        let added = self.push_segments_between_with_exits(start, point, net, start_pin, None, None);
        if added {
            self.wire_chain_last = Some(self.wire_segments.last().map(|s| s.end).unwrap_or(point));
        }
        self.wire_segments.len() > before
    }

    pub fn finish_wire_at_pin(&mut self, pin: PinEndpoint, net: String) {
        if let Some(from) = self.wire_drag_from.clone() {
            if from != pin {
                self.commit_wire_to_pin(from, pin, net);
            }
            return;
        }

        let Some(to_world) = self.endpoint_world(&pin) else {
            return;
        };
        if self.wire_chain_active() {
            let Some(start) = self.wire_chain_last else {
                return;
            };
            let appended = self.push_segments_between_with_exits(
                start,
                to_world,
                net.clone(),
                None,
                Some(pin.clone()),
                None,
            );
            if appended {
                if let Some(last) = self.wire_segments.last_mut() {
                    last.net = net;
                }
            } else if self
                .wire_chain_last
                .is_some_and(|last| last.distance(to_world) <= 0.5)
            {
                if let Some(last) = self.wire_segments.last_mut() {
                    last.end = to_world;
                    last.end_pin = Some(pin.clone());
                    last.net = net;
                }
                self.reset_wire_chain_after_pin_commit();
                return;
            } else {
                return;
            }
            self.reset_wire_chain_after_pin_commit();
        } else {
            self.start_wire_from_pin(pin);
        }
    }

    pub fn ensure_wire_attachment_point(&mut self, seg_idx: usize, point: Pos2) -> Pos2 {
        let Some(seg) = self.wire_segments.get(seg_idx).cloned() else {
            return self.snap_world(point);
        };
        let point = self.snap_world(point);
        if point.distance(seg.start) <= crate::layout::canvas::VERTEX_JOIN_EPS
            || point.distance(seg.end) <= crate::layout::canvas::VERTEX_JOIN_EPS
        {
            return if point.distance(seg.start) <= point.distance(seg.end) {
                seg.start
            } else {
                seg.end
            };
        }
        // Split the existing wire at the colinear attach point into two arms
        // meeting at `point`, routed by the core engine and spliced in place so
        // the temp chain's tail ordering and `wire_chain_segment_start` index
        // stay valid mid-gesture. The split + junction round-trip to core
        // `SplitEdge`/`AddJunction` at commit via `commit_projection` (plan §3);
        // no direct SplitEdge command is authored here (the projection is the
        // gesture-time truth). Colinear points route straight, so this is a pure
        // cut with no route invention — it replaces `canvas::split_wire_segment`.
        let mut arms = self.core_route_segments(seg.start, point, &seg.net, seg.net_id, None, None);
        let tail = self.core_route_segments(point, seg.end, &seg.net, seg.net_id, None, None);
        if arms.is_empty() || tail.is_empty() {
            return point;
        }
        if let Some(head) = arms.first_mut() {
            head.id = seg.id;
            head.start_pin = seg.start_pin.clone();
        }
        arms.extend(tail);
        if let Some(last) = arms.last_mut() {
            last.end_pin = seg.end_pin.clone();
        }
        let added = arms.len().saturating_sub(1);
        self.wire_segments.splice(seg_idx..=seg_idx, arms);
        if let Some(start) = self.wire_chain_segment_start {
            if seg_idx < start {
                self.wire_chain_segment_start = Some(start + added);
            }
        }
        // No direct `junctions.push` here (tokito#504 M2): the split point is
        // a real T-join, so core's `infer_junctions` will add the dot
        // authoritatively at commit; `canvas::preview_junction_points`
        // (render.rs) shows it live in the meantime (§2.2 mid-gesture
        // no-mutation law).
        point
    }

    pub fn discard_wire_chain(&mut self) {
        if let Some(snapshot) = self.pending_edit_snapshot.take() {
            self.restore_snapshot(snapshot);
        } else if let Some(start) = self.wire_chain_segment_start {
            self.wire_segments
                .truncate(start.min(self.wire_segments.len()));
        }
        self.wire_chain_segment_start = None;
        self.wire_chain_last = None;
        self.wire_chain_net_hint = None;
        self.wire_chain_start_hier = None;
    }

    pub fn cancel_wire_tool(&mut self) {
        if self.wire_chain_active() {
            self.discard_wire_chain();
        } else {
            self.wire_chain_segment_start = None;
            self.wire_chain_last = None;
            self.wire_chain_net_hint = None;
        }
        self.wire_drag_from = None;
    }

    // --- P5 bus tool: click-routed bus polyline (mirrors the wire chain UX) ---

    /// Whether a bus chain is being drawn.
    pub fn bus_chain_active(&self) -> bool {
        !self.bus_chain_points.is_empty()
    }

    /// Start a bus chain at `point` with a canonical `BusName` string (already
    /// parsed by the caller). No-op if a chain is already active.
    pub fn start_bus_chain(&mut self, point: Pos2, name: String) {
        if self.bus_chain_active() {
            return;
        }
        self.bus_chain_points = vec![self.snap_world(point)];
        self.bus_chain_name = Some(name);
    }

    /// Append a corner to the in-progress bus chain, inserting an orthogonal
    /// L-bend when the new point is diagonal from the last one (bus edges must be
    /// axis-aligned, like the wire router's manhattan segments).
    pub fn append_bus_point(&mut self, point: Pos2) {
        let point = self.snap_world(point);
        let Some(&last) = self.bus_chain_points.last() else {
            return;
        };
        if last.distance(point) <= 0.5 {
            return;
        }
        // Diagonal move: bend horizontally first, then vertically (KiCad-style).
        if (last.x - point.x).abs() > 0.5 && (last.y - point.y).abs() > 0.5 {
            self.bus_chain_points.push(Pos2::new(point.x, last.y));
        }
        self.bus_chain_points.push(point);
    }

    /// Finish the in-progress bus chain: build a `BusPathProj` from its corners
    /// (each consecutive pair is one orthogonal edge) and add it to the
    /// projection. Returns true when a bus with at least one edge was produced.
    pub fn finish_bus_chain(&mut self) -> bool {
        let points = std::mem::take(&mut self.bus_chain_points);
        let name = self.bus_chain_name.take();
        let (Some(name), true) = (name, points.len() >= 2) else {
            return false;
        };
        let mut edges = Vec::new();
        for pair in points.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            if a.distance(b) <= 0.5 {
                continue;
            }
            edges.push(BusEdgeProj {
                id: Uuid::new_v4(),
                start: a,
                end: b,
            });
        }
        if edges.is_empty() {
            return false;
        }
        self.bus_paths.push(BusPathProj {
            id: Uuid::new_v4(),
            name,
            edges,
        });
        true
    }

    /// Discard the in-progress bus chain (Escape).
    pub fn cancel_bus_chain(&mut self) {
        self.bus_chain_points.clear();
        self.bus_chain_name = None;
    }

    /// Partition selected bus-path indices into (deletable, refused) — a bus is
    /// refused while any ripper still taps it (core `BusPathInUse`).
    fn deletable_bus_paths(&self, selected: HashSet<usize>) -> (HashSet<usize>, usize) {
        let mut deletable = HashSet::new();
        let mut refused = 0usize;
        for index in selected {
            let Some(bus) = self.bus_paths.get(index) else {
                continue;
            };
            if self.bus_entries.iter().any(|entry| entry.bus == bus.id) {
                refused += 1;
            } else {
                deletable.insert(index);
            }
        }
        (deletable, refused)
    }

    /// Partition selected ripper indices into (deletable, refused) — a ripper is
    /// refused while a wire still anchors to it (core `BusEntryInUse`).
    fn deletable_bus_entries(&self, selected: HashSet<usize>) -> (HashSet<usize>, usize) {
        let mut deletable = HashSet::new();
        let mut refused = 0usize;
        for index in selected {
            let Some(entry) = self.bus_entries.get(index) else {
                continue;
            };
            let anchor = crate::layout::canvas::HierAnchorRef::BusEntry(entry.id);
            let wired = self.wire_segments.iter().any(|seg| {
                seg.start_hier.as_ref() == Some(&anchor) || seg.end_hier.as_ref() == Some(&anchor)
            });
            if wired {
                refused += 1;
            } else {
                deletable.insert(index);
            }
        }
        (deletable, refused)
    }

    fn set_bus_delete_refusal(&mut self, paths: usize, entries: usize) {
        self.bus_delete_refusal = match (paths, entries) {
            (0, 0) => None,
            (p, 0) => Some(format!(
                "{p} bus{} still tapped by a ripper — remove the rippers first.",
                if p == 1 { "" } else { "es" }
            )),
            (0, e) => Some(format!(
                "{e} ripper{} still wired — disconnect the wire first.",
                if e == 1 { "" } else { "s" }
            )),
            (p, e) => Some(format!(
                "{p} bus(es) still tapped and {e} ripper(s) still wired — \
                 remove the dependents first."
            )),
        };
    }

    /// Take the pending bus-delete refusal note (for the app to toast).
    pub fn take_bus_delete_refusal(&mut self) -> Option<String> {
        self.bus_delete_refusal.take()
    }

    /// Take the count of rippers skipped by the last paste/duplicate because
    /// their bus was not in the copied selection (for the app to toast).
    pub fn take_paste_ripper_skips(&mut self) -> usize {
        std::mem::take(&mut self.paste_ripper_skips)
    }

    // --- P5 ripper tool: tap a bus member with a ripper ---

    /// Open the ripper member-picker for the bus at projection index `bus_index`,
    /// anchored at `bus_point` (a point on one of its edges). No-op if the bus's
    /// name is not parseable (should not happen for a real projected bus).
    pub fn open_ripper_picker(&mut self, bus_index: usize, bus_point: Pos2) {
        let Some(bus) = self.bus_paths.get(bus_index) else {
            return;
        };
        let Ok(name) = crate::core::BusName::parse(&bus.name) else {
            return;
        };
        let bus_point = self.snap_world(bus_point);
        // Offset perpendicular to the tapped edge by one grid (down for a
        // horizontal edge, right for a vertical one).
        let horizontal = bus
            .edges
            .iter()
            .find(|e| point_on_segment(bus_point, e.start, e.end))
            .map(|e| (e.start.y - e.end.y).abs() <= 0.5)
            .unwrap_or(true);
        let wire_offset = if horizontal {
            Vec2::new(0.0, GRID_PX)
        } else {
            Vec2::new(GRID_PX, 0.0)
        };
        self.pending_ripper = Some(PendingRipper {
            bus_id: bus.id,
            bus_name: bus.name.clone(),
            bus_point,
            wire_offset,
            members: name,
        });
    }

    /// Place a ripper tapping `member` on the pending bus, with `wire_point` one
    /// grid off the bus. Clears the picker. Returns true when a ripper was added.
    pub fn place_ripper(&mut self, member: &str) -> bool {
        let Some(pending) = self.pending_ripper.take() else {
            return false;
        };
        let wire_point = self.snap_world(pending.bus_point + pending.wire_offset);
        self.bus_entries.push(BusEntryProj {
            id: Uuid::new_v4(),
            bus: pending.bus_id,
            member: member.to_string(),
            bus_point: pending.bus_point,
            wire_point,
        });
        true
    }

    /// Dismiss the ripper picker without placing anything.
    pub fn cancel_ripper_picker(&mut self) {
        self.pending_ripper = None;
    }

    /// Abandon an in-progress ripper drag, reverting the uncommitted preview
    /// (the ripper's points and any wire endpoints dragged along with it) to the
    /// projection captured at drag start. Nothing was committed, so this is a
    /// pure projection restore — same contract as `discard_wire_chain`.
    /// Returns true when a drag was actually cancelled.
    pub fn cancel_ripper_drag(&mut self) -> bool {
        if self.dragging_ripper.take().is_none() {
            return false;
        }
        if let Some(snapshot) = self.pending_edit_snapshot.take() {
            self.restore_snapshot(snapshot);
        }
        true
    }

    /// P5: cheap live preview of a ripper drag — slide the projection ripper's
    /// bus point onto its bus under `cursor`, carry the wire point by the same
    /// offset, and drag anchored wire endpoints to follow (no commit).
    pub fn preview_ripper_drag(&mut self, entry_index: usize, cursor: Pos2) {
        let Some(entry) = self.bus_entries.get(entry_index).cloned() else {
            return;
        };
        let Some(bus) = self.bus_paths.iter().find(|b| b.id == entry.bus) else {
            return;
        };
        let mut best: Option<(Pos2, f32)> = None;
        for edge in &bus.edges {
            let p = project_point_onto_orthogonal(cursor, edge.start, edge.end);
            let d = p.distance(cursor);
            if best.as_ref().is_none_or(|(_, bd)| d < *bd) {
                best = Some((p, d));
            }
        }
        let Some((bus_point, _)) = best else {
            return;
        };
        let bus_point = self.snap_world(bus_point);
        let offset = entry.wire_point - entry.bus_point;
        let wire_point = self.snap_world(bus_point + offset);
        self.bus_entries[entry_index].bus_point = bus_point;
        self.bus_entries[entry_index].wire_point = wire_point;
        let anchor = crate::layout::canvas::HierAnchorRef::BusEntry(entry.id);
        for seg in &mut self.wire_segments {
            if seg.start_hier.as_ref() == Some(&anchor) {
                seg.start = wire_point;
            }
            if seg.end_hier.as_ref() == Some(&anchor) {
                seg.end = wire_point;
            }
        }
    }

    /// P5: move a committed ripper by sliding its bus point onto the nearest
    /// point of its bus under `cursor` (keeping it on real copper) and carrying
    /// the wire point by the same offset, committed via the core `MoveBusEntry`
    /// (anchored wires follow the wire point). Reverts on rejection.
    pub fn move_ripper(&mut self, entry_index: usize, cursor: Pos2) -> bool {
        let Some(entry) = self.bus_entries.get(entry_index).cloned() else {
            return false;
        };
        let Some(bus) = self.bus_paths.iter().find(|b| b.id == entry.bus) else {
            return false;
        };
        let mut best: Option<(Pos2, f32)> = None;
        for edge in &bus.edges {
            let p = project_point_onto_orthogonal(cursor, edge.start, edge.end);
            let d = p.distance(cursor);
            if best.as_ref().is_none_or(|(_, bd)| d < *bd) {
                best = Some((p, d));
            }
        }
        let Some((bus_point, _)) = best else {
            return false;
        };
        let bus_point = self.snap_world(bus_point);
        let offset = entry.wire_point - entry.bus_point;
        let wire_point = self.snap_world(bus_point + offset);
        let sheet = crate::core::SheetId::new(self.active_sheet_id.clone());
        let entry_id = crate::core::BusEntryId::new(entry.id);
        let stable = self.stable_selection();
        self.pending_edit_snapshot = None;
        let ok = self
            .core
            .commit_bus_entry_move(
                &sheet,
                entry_id,
                world_point(bus_point),
                world_point(wire_point),
            )
            .map_err(|e| self.last_core_error = Some(e.to_string()))
            .is_ok();
        if ok {
            self.last_core_error = None;
        }
        self.restore_projection_from_core();
        self.restore_stable_selection(stable);
        // Keep the ripper selected across the reproject by id.
        if position_of(&self.bus_entries, entry.id).is_some() {
            self.selected_bus_entries.insert(entry.id);
            self.selected_bus_entry = Some(entry.id);
        }
        ok
    }

    /// P5: re-parse and rename the bus at projection index `bus_index` via the
    /// core `RenameBus`. Returns false (leaving the document untouched) on an
    /// invalid name; stale rippers surface `BusEntryMemberNotInBus` — never
    /// cascaded. Keeps the bus selected across the reproject.
    pub fn rename_bus(&mut self, bus_index: usize, new_name: &str) -> bool {
        let Some(bus) = self.bus_paths.get(bus_index) else {
            return false;
        };
        let bus_uuid = bus.id;
        let bus_id = crate::core::BusPathId::new(bus_uuid);
        let sheet = crate::core::SheetId::new(self.active_sheet_id.clone());
        let stable = self.stable_selection();
        match self
            .core
            .commit_bus_rename(&sheet, bus_id, new_name.trim().to_string())
        {
            Ok(()) => {
                self.last_core_error = None;
                self.restore_projection_from_core();
                self.restore_stable_selection(stable);
                if position_of(&self.bus_paths, bus_uuid).is_some() {
                    self.selected_bus_paths.insert(bus_uuid);
                    self.selected_bus_path = Some(bus_uuid);
                }
                true
            }
            Err(error) => {
                self.last_core_error = Some(error.to_string());
                false
            }
        }
    }

    pub fn push_segments_between(&mut self, start: Pos2, end: Pos2, net: String) {
        self.push_segments_between_with_exits(start, end, net, None, None, None);
    }

    fn route_net_id(&self, start_pin: Option<&PinEndpoint>) -> uuid::Uuid {
        if let Some(chain_start) = self.wire_chain_segment_start {
            if let Some(seg) = self.wire_segments.get(chain_start) {
                return seg.net_id;
            }
        }
        if let Some(pin) = start_pin {
            if let Some(seg) = self.wire_segments.iter().find(|s| {
                s.start_pin.as_ref().is_some_and(|p| p == pin)
                    || s.end_pin.as_ref().is_some_and(|p| p == pin)
            }) {
                return seg.net_id;
            }
        }
        uuid::Uuid::new_v4()
    }

    /// Orthogonal wire geometry between two world points, routed by the core
    /// engine (obstacle-aware, KiCad-style pin standoff resolved by position).
    /// This is the sole native wire-routing entry point — it replaces the
    /// deleted `canvas::manhattan_segments_with_exits`. Pin exits and body
    /// avoidance come from `EditorCore::route_orthogonal` (plan §3, §4).
    /// Orthogonal wire-tool preview polyline from the core router (plan §3, §8).
    /// Read-only; used by the rubber-band overlay. `start_pin` supplies the pin
    /// standoff when the chain starts at a pin.
    pub fn preview_route_points(
        &self,
        start: Pos2,
        end: Pos2,
        start_pin: Option<&PinEndpoint>,
    ) -> Vec<Pos2> {
        let sheet = crate::core::SheetId::new(self.active_sheet_id.clone());
        let s = crate::core::Point::new(start.x.round() as i64, start.y.round() as i64);
        let e = crate::core::Point::new(end.x.round() as i64, end.y.round() as i64);
        if s == e {
            return Vec::new();
        }
        let start_exit = start_pin.and_then(|pin| self.pin_exit_orientation(pin));
        self.core
            .route_orthogonal(&sheet, s, e, start_exit, None)
            .into_iter()
            .map(|p| Pos2::new(p.x as f32, p.y as f32))
            .collect()
    }

    fn core_route_segments(
        &self,
        start: Pos2,
        end: Pos2,
        net: &str,
        net_id: Uuid,
        start_exit: Option<crate::core::Orientation>,
        end_exit: Option<crate::core::Orientation>,
    ) -> Vec<WireSegment> {
        let sheet = crate::core::SheetId::new(self.active_sheet_id.clone());
        let s = crate::core::Point::new(start.x.round() as i64, start.y.round() as i64);
        let e = crate::core::Point::new(end.x.round() as i64, end.y.round() as i64);
        if s == e {
            return Vec::new();
        }
        let points = self
            .core
            .route_orthogonal(&sheet, s, e, start_exit, end_exit);
        let mut out = Vec::new();
        for pair in points.windows(2) {
            if pair[0] == pair[1] {
                continue;
            }
            let a = Pos2::new(pair[0].x as f32, pair[0].y as f32);
            let b = Pos2::new(pair[1].x as f32, pair[1].y as f32);
            let mut seg = WireSegment::new(a, b, net.to_string());
            seg.net_id = net_id;
            out.push(seg);
        }
        out
    }

    fn push_segments_between_with_exits(
        &mut self,
        start: Pos2,
        end: Pos2,
        net: String,
        start_pin: Option<PinEndpoint>,
        end_pin: Option<PinEndpoint>,
        net_id: Option<uuid::Uuid>,
    ) -> bool {
        let net_id = net_id.unwrap_or_else(|| self.route_net_id(start_pin.as_ref()));
        let start_exit = start_pin
            .as_ref()
            .and_then(|pin| self.pin_exit_orientation(pin));
        let end_exit = end_pin
            .as_ref()
            .and_then(|pin| self.pin_exit_orientation(pin));
        let mut segs = self.core_route_segments(start, end, &net, net_id, start_exit, end_exit);
        if segs.is_empty() {
            return false;
        }
        if let Some(first) = segs.first_mut() {
            first.start_pin = start_pin;
        }
        if let Some(last) = segs.last_mut() {
            last.end_pin = end_pin;
        }
        self.push_wire_segments(segs);
        true
    }

    fn push_wire_segments(&mut self, segs: Vec<WireSegment>) {
        // Junction dots are commit-time-authoritative from core (tokito#504
        // M2) — pushing a real `Junction` here mid-gesture is exactly the
        // mid-gesture topology mutation plan §2.2 bans. Live visual feedback
        // for a T-join while drawing comes from `canvas::preview_junction_points`
        // at render time (see render.rs); this just appends the segments.
        self.wire_segments.extend(segs);
    }

    fn remove_segments_between_pins(&mut self, a: &PinEndpoint, b: &PinEndpoint, net_id: Uuid) {
        self.wire_segments.retain(|seg| {
            if seg.net_id != net_id {
                return true;
            }
            let has_a = seg.start_pin.as_ref().is_some_and(|p| p == a)
                || seg.end_pin.as_ref().is_some_and(|p| p == a);
            let has_b = seg.start_pin.as_ref().is_some_and(|p| p == b)
                || seg.end_pin.as_ref().is_some_and(|p| p == b);
            !(has_a && has_b)
        });
    }

    /// Recompute world positions for wire endpoints attached to symbol pins,
    /// and for the net labels / power symbols naming those same pins
    /// (tokito#669).
    ///
    /// Labels ride this pass rather than getting one of their own on purpose.
    /// Phase 2 collapsed AI-placed and hand-placed geometry onto a single
    /// mutation path and demoted `net_sync::refresh_connectivity` to a
    /// read-only reporter; a second pass that moved annotations would rebuild
    /// exactly the second authority that collapse removed. Every caller that
    /// moves a pin already comes through here to drag the copper along —
    /// symbol drag, sheet-symbol drag, hierarchy-port drag, and every
    /// programmatic transform via `prepare_wires_for_symbol_move` — so the
    /// annotation naming that pin now moves on precisely the same events, and
    /// there is nowhere a pin can move that copper follows and its label
    /// does not.
    pub fn sync_anchored_wire_endpoints(&mut self) {
        // Non-orthogonal-segment count is surfaced via `tracing::error!`
        // inside `canvas::sync_anchored_wire_endpoints` itself (tokito#667);
        // not threaded further here yet — Phase 2's concern.
        let _non_orthogonal_after_sync = crate::layout::canvas::sync_anchored_wire_endpoints(
            &mut self.wire_segments,
            &self.symbols,
        );
        crate::layout::canvas::sync_anchored_hier_endpoints(
            &mut self.wire_segments,
            &self.sheet_symbols,
            &self.hier_ports,
        );
        // Runs last, and needs `wire_segments` mutable: an annotation and the
        // copper endpoint it terminates have to move as one, or core stops
        // binding the label to the net (see the function's doc comment).
        crate::layout::canvas::sync_anchored_annotations(
            &mut self.net_labels,
            &mut self.power_symbols,
            &mut self.wire_segments,
            &self.symbols,
        );
    }

    pub fn refresh_wire_connectivity(&mut self) {
        self.refresh_wire_connectivity_with_naming(true);
    }

    fn refresh_wire_connectivity_with_naming(&mut self, sync_naming: bool) {
        let sheet = crate::core::SheetId::new(self.active_sheet_id.clone());
        let core_document = self.core.document();
        let connectivity = self.core.connectivity();
        let projection = super::net_sync::refresh_connectivity(
            &self.symbols,
            &mut self.wire_segments,
            &mut self.junctions,
            core_document,
            connectivity,
            &sheet,
        );
        self.connectivity_pin_net = projection.pin_net;
        self.connectivity_net_names = projection.net_names;
        // Runs AFTER the core projection above, not before: that projection
        // re-derives each segment's net_id/net from core's last-committed
        // ConnectivitySnapshot by `seg.id` (WireEdgeId, unaffected by a
        // naming-act rename), so it would otherwise immediately overwrite
        // any rename `sync_naming_acts` just applied. This display-level
        // correction becomes real (core-committed) on the next
        // `commit_projection` (tokito#504/#514 M2 review fix).
        if sync_naming {
            self.sync_naming_acts();
        }
        super::live_erc::refresh_live_erc_markers(self);
    }

    /// Segment nudge on the core engine (plan §4.4): move the grabbed wire edge
    /// perpendicular via core `MoveWireEdge`, then reproject. Returns `false`
    /// (reverting to the canonical projection) when the move is rejected — a pin
    /// endpoint or a non-orthogonal edge (the never-auto-connect / immovable-pin
    /// guarantee) or a change that fails validation. `to` is the pointer world
    /// position; the core resolves the perpendicular offset. Selection is
    /// preserved across the reproject.
    pub fn nudge_wire_segment(&mut self, seg_id: Uuid, to: Pos2) -> bool {
        let sheet = crate::core::SheetId::new(self.active_sheet_id.clone());
        let edge = crate::core::WireEdgeId::new(seg_id);
        let Some((path_id, edge_id)) = self.core.wire_edge_location(&sheet, edge) else {
            return false;
        };
        let to = self.snap_world(to);
        let to_pt = crate::core::Point::new(to.x.round() as i64, to.y.round() as i64);
        let stable = self.stable_selection();
        self.pending_edit_snapshot = None;
        match self
            .core
            .commit_wire_edge_move(&sheet, path_id, edge_id, to_pt)
        {
            Ok(()) => {
                self.last_core_error = None;
                self.restore_projection_from_core();
                self.restore_stable_selection(stable);
                true
            }
            Err(error) => {
                self.last_core_error = Some(error.to_string());
                self.restore_projection_from_core();
                self.restore_stable_selection(stable);
                false
            }
        }
    }

    /// Publish a not-yet-canonical projection BEFORE a symbol gesture moves
    /// anything, so the gesture is expressible as a transform (tokito#667
    /// Phase 2 — the convergence).
    ///
    /// `publish_symbol_transforms` can only emit `MoveSymbols` /
    /// `RotateSymbol` / `MirrorSymbol` — and therefore only reach
    /// `commit_symbol_gesture`'s per-affected-net reroute — for symbols the
    /// canonical document already knows. An AI apply pushes freshly generated
    /// instances straight into the native projection and commits nothing in
    /// between, so a single not-yet-canonical symbol anywhere on the sheet
    /// used to demote the WHOLE gesture — including the perfectly ordinary
    /// moves of the user's existing, wired parts — to a bare
    /// `commit_projection()` with no reroute at all. That is the asymmetry:
    /// the same move, rerouted when a human made it and not when the AI did.
    ///
    /// Publishing here (in place: the projection array is not re-hydrated, so
    /// a caller holding symbol indices across the call is unaffected) means
    /// the gesture that follows starts from a canonical document on both
    /// paths, and takes the identical exit.
    ///
    /// Two early returns, both principled rather than opportunistic:
    ///
    /// * every symbol already canonical — the ordinary pointer-drag case, and
    ///   the whole cost is one map lookup per symbol;
    /// * no copper on the sheet — staging exists to give an existing net a
    ///   canonical "before" to reroute FROM, and a sheet with no wire paths
    ///   has nothing to reroute whoever moves the symbol. Skipping it keeps a
    ///   greenfield AI generation (an empty sheet, N parts placed, then wired)
    ///   at exactly the transaction count it had before this change.
    fn stage_projection_for_gesture(&mut self) {
        let all_canonical = self.symbols.iter().all(|sym| {
            self.core
                .document()
                .symbol(crate::core::SymbolId::new(sym.uid))
                .is_some()
        });
        if all_canonical {
            return;
        }
        let sheet = crate::core::SheetId::new(self.active_sheet_id.clone());
        if !self.core.sheet_has_copper(&sheet) {
            return;
        }
        if !self.commit_projection_in_place() {
            tracing::error!(
                error = ?self.last_core_error(),
                "could not stage the projection before a symbol gesture; the \
                 gesture will fall back to a full-document publish without a \
                 reroute"
            );
        }
    }

    /// KiCad-style rubber-band: pin anchors follow symbols and connected
    /// chains keep their existing topology.
    pub fn sync_wires_after_symbol_move(&mut self) {
        // Topology-free drag preview: keep pin-anchored wire endpoints attached
        // to the moved symbols' current geometry. No sanitize / prune / MST /
        // reroute / stub rewrite runs mid-gesture (plan §2.2) — the canonical
        // route is computed once at commit inside the core.
        self.sync_anchored_wire_endpoints();
    }

    /// Open a symbol gesture: make the projection canonical (see
    /// `Self::stage_projection_for_gesture`) and record which symbols the
    /// gesture is about to move. The canonical route is rebuilt from stable
    /// anchors at commit, so no geometry snapshot or repair scaffolding is
    /// captured here (plan §2, §3).
    ///
    /// This is the single gesture-start seam: `interaction::handle` calls it
    /// at `drag_started`, and every programmatic transform
    /// (`move_symbol_by_delta`, `rotate_symbol_by_delta`,
    /// `rotate_selected_symbols`, `mirror_selected_symbols`,
    /// `cleanup_generated_symbol_layout`, `App::enrich_symbols_from_library`)
    /// calls it before it mutates anything, via `Self::begin_symbol_gesture`
    /// or directly. Its partner is `Self::publish_symbol_transforms`.
    pub fn prepare_wires_for_symbol_move(&mut self, moved: &HashSet<Uuid>) {
        self.cancel_primary_symbol_drag();
        self.stage_projection_for_gesture();
        self.symbol_gesture_before = Some(self.snapshot());
        self.symbol_drag_moved_ids = Some(moved.clone());
        self.core
            .begin_symbol_move_preview(crate::core::SheetId::new(self.active_sheet_id.clone()));
    }

    /// For a gesture that is a whole interactive edit (pointer drag, keyboard
    /// move): when opening it had its staging refused, report the rejection
    /// now and close the gesture, rather than move parts on the rolled-back
    /// projection or leave the rejection for an unrelated later commit
    /// (tokito#673). Returns whether it did.
    pub fn reject_refused_gesture_start(&mut self) -> bool {
        if !self.has_rejected_publish() {
            return false;
        }
        self.symbol_drag_moved_ids = None;
        self.clear_drag_preview();
        self.commit_projection();
        true
    }

    /// Pointer capture owns one real gesture even when several symbols move.
    /// Preserve its original projection independently of editor undo history.
    pub fn begin_primary_symbol_drag(&mut self, symbol: Uuid, moved: &HashSet<Uuid>) -> bool {
        // A provisional document from another operation cannot become this
        // pointer's cancellation baseline.
        if self.primary_symbol_drag.is_some() || self.core.has_pending_stage() {
            return false;
        }
        let before = self.snapshot();
        self.prepare_wires_for_symbol_move(moved);
        if self.reject_refused_gesture_start() {
            return false;
        }
        self.dragging_sym = (moved.len() == 1).then_some(symbol);
        self.primary_symbol_drag = Some(PrimarySymbolDrag {
            symbol,
            sheet: self.active_sheet_id.clone(),
            owner: self.core.claim_primary_symbol_move(),
            before,
            owns_stage: self.core.has_pending_stage(),
        });
        true
    }

    pub fn primary_symbol_drag_owner(&self) -> Option<Uuid> {
        self.primary_symbol_drag
            .as_ref()
            .filter(|drag| self.primary_symbol_drag_is_current(drag))
            .map(|drag| drag.symbol)
    }

    fn primary_symbol_drag_is_current(&self, drag: &PrimarySymbolDrag) -> bool {
        drag.sheet == self.active_sheet_id && self.core.owns_primary_symbol_move(&drag.owner)
    }

    pub fn has_primary_symbol_drag(&self) -> bool {
        self.primary_symbol_drag.is_some()
    }

    pub fn cancel_primary_symbol_drag(&mut self) -> bool {
        let Some(drag) = self.primary_symbol_drag.take() else {
            return false;
        };
        self.symbol_gesture_before = None;
        self.restore_refused_primary_drag(Some(drag));
        self.symbol_drag_moved_ids = None;
        self.dragging_sym = None;
        self.invalidate_symbol_move_preview();
        true
    }

    fn restore_refused_primary_drag(&mut self, drag: Option<PrimarySymbolDrag>) {
        let Some(drag) = drag else {
            self.restore_projection_from_core();
            return;
        };
        let current_sheet = self.active_sheet_id == drag.sheet;
        let still_owned = self
            .core
            .discard_primary_symbol_move(&drag.owner, drag.owns_stage);
        if current_sheet && still_owned {
            self.restore_snapshot(drag.before);
            if drag.owns_stage {
                self.apply_core_connectivity_projection();
            }
        }
    }

    pub(super) fn invalidate_symbol_move_preview(&mut self) {
        self.cancel_primary_symbol_drag();
        self.dragging_sym = None;
        self.clear_drag_preview();
    }

    /// Refresh the orthogonal drag-preview overlay (plan §3, P2). Projects the
    /// affected wires through the core `preview_move` for the symbols currently
    /// being dragged and stores the rubber-banded routes + the ids of the
    /// underlying segments to suppress. Pure projection — it never mutates the
    /// canonical document (plan §2.2 / §2.7); the mid-drag native rubber-band it
    /// replaces is gone.
    pub fn update_drag_preview(&mut self) {
        self.project_symbol_drag(None);
    }

    pub fn move_primary_symbol_drag_by(&mut self, delta: Vec2) {
        if self.primary_symbol_drag_owner().is_some() {
            self.project_symbol_drag(Some(delta));
        }
    }

    fn project_symbol_drag(&mut self, offset: Option<Vec2>) {
        let Some(ids) = self.symbol_drag_moved_ids.as_ref() else {
            self.clear_drag_preview();
            return;
        };
        let sheet = crate::core::SheetId::new(self.active_sheet_id.clone());
        let mut moves: Vec<(crate::core::SymbolId, crate::core::Point)> =
            Vec::with_capacity(ids.len());
        for sym in &mut self.symbols {
            if ids.contains(&sym.uid) {
                if let Some(delta) = offset {
                    sym.pos += delta;
                }
                moves.push((
                    crate::core::SymbolId::new(sym.uid),
                    crate::core::Point::new(sym.pos.x.round() as i64, sym.pos.y.round() as i64),
                ));
            }
        }
        if moves.is_empty() {
            self.clear_drag_preview();
            return;
        }
        if self.primary_symbol_drag_owner().is_some()
            && !self.core.symbol_move_preview_matches(&self.active_sheet_id)
        {
            self.core.begin_symbol_move_preview(sheet.clone());
        }
        let (routes, suppressed) = self.core.preview_symbol_move(&sheet, &moves);
        self.drag_preview_routes = routes
            .into_iter()
            .map(|points| {
                points
                    .into_iter()
                    .map(|p| Pos2::new(p.x as f32, p.y as f32))
                    .collect()
            })
            .collect();
        self.drag_preview_suppressed = suppressed;
    }

    pub fn finish_primary_symbol_drag(&mut self) -> bool {
        if self.primary_symbol_drag_owner().is_none() {
            self.cancel_primary_symbol_drag();
            return false;
        }
        // Selection may change through shortcuts while the pointer is held.
        // Snap exactly the symbols that owned this gesture from capture.
        if let Some(ids) = self.symbol_drag_moved_ids.as_ref() {
            if self.snap_enabled {
                for symbol in &mut self.symbols {
                    if ids.contains(&symbol.uid) {
                        symbol.pos = snap_world_pos(symbol.pos);
                    }
                }
            }
        }
        self.sync_wires_after_symbol_move();
        self.commit_symbol_transforms()
    }

    /// Tear down the drag-preview overlay at gesture release (or cancel).
    pub fn clear_drag_preview(&mut self) {
        self.drag_preview_routes.clear();
        self.drag_preview_suppressed.clear();
        self.core.end_symbol_move_preview();
    }

    /// Publish a programmatic symbol transform (AI apply / keyboard nudge /
    /// part swap) as one core transaction. Shares the drag-release commit path
    /// end to end: `prepare_wires_for_symbol_move` opened the gesture, this
    /// closes it.
    pub fn finish_symbol_move(&mut self) -> bool {
        self.publish_symbol_transforms()
    }

    /// Publish a catalog replacement, including identity, fields and pin geometry.
    /// A transform-only gesture intentionally ignores these fields (#874).
    /// The replacement transaction reroutes only affected stable paths before
    /// validating and publishing the new symbol geometry.
    pub fn finish_symbol_replacement(&mut self, reference: &str) -> bool {
        let selection = self.stable_selection();
        let before = self.symbol_gesture_before.take();
        let refused = self.rejected_publish.clone();
        let result = (|| {
            if let Some(error) = refused {
                return Err(error);
            }
            let id = self
                .symbols
                .iter()
                .find(|s| s.ref_des == reference)
                .map(|s| crate::core::SymbolId::new(s.uid))
                .ok_or_else(|| "Replacement symbol does not exist".to_owned())?;
            let mut staged = self.core.export_v2().map_err(|e| e.to_string())?;
            super::sheets::flush_projection_to_v2(self, &mut staged, &HashMap::new());
            // Import symbol facts only. Rubber-band projection segments may
            // collapse while pins move; canonical paths are rerouted below.
            staged.wire_segments.clear();
            let imported = crate::models::core_from_v2(&staged).map_err(|e| e.to_string())?;
            let replacement = imported
                .document
                .symbol(id)
                .cloned()
                .ok_or_else(|| "Replacement symbol could not be imported".to_owned())?;
            let sheet = crate::core::SheetId::new(self.active_sheet_id.clone());
            let mut canonical = self.core.document().clone();
            canonical
                .embedded_symbols
                .extend(imported.document.embedded_symbols);
            canonical
                .sheets
                .get_mut(&sheet)
                .ok_or_else(|| "Replacement sheet does not exist".to_owned())?
                .symbols
                .insert(id, replacement);
            self.core
                .commit_symbol_replacement(&sheet, canonical, id)
                .map_err(|e| format!("{e:?}"))
        })();
        self.symbol_drag_moved_ids = None;
        self.cancel_primary_symbol_drag();
        self.clear_drag_preview();
        self.pending_edit_snapshot = None;
        self.last_core_error = result.as_ref().err().cloned();
        match (result.is_err(), before) {
            // A refused replacement keeps what the edit placed before it.
            (true, Some(before)) => {
                self.restore_snapshot(before);
                self.apply_core_connectivity_projection();
            }
            _ => self.restore_projection_from_core(),
        }
        self.restore_stable_selection(selection);
        result.is_ok()
    }

    /// Lay out the symbols a generated batch touched, as ONE symbol gesture.
    ///
    /// Order is the whole point (board #540): connectivity-aware clustering
    /// runs **before** overlap spreading. Spreading first and clustering after
    /// simply destroys the clusters, which is why generated designs came out
    /// as one long strip with every net past the far-net threshold and
    /// therefore drawn as a label.
    ///
    /// A full re-layer only happens for a **greenfield** generation, i.e. a
    /// batch that may move every symbol on the sheet. An incremental "add one
    /// part" edit keeps the spread-only behaviour, so an AI edit never
    /// reshuffles a user's hand-drawn circuitry.
    ///
    /// Lives on `SchematicEditor` (it moved down from `App` in tokito#667
    /// Phase 2) for one reason: it is the AI apply path's symbol gesture —
    /// `prepare_wires_for_symbol_move` … `sync_wires_after_symbol_move` …
    /// `finish_symbol_move`, the exact bracket `interaction::handle` runs for
    /// a pointer drag. Keeping it above the editor put it out of reach of the
    /// both-paths fixtures, so the AI half of "same document in, same
    /// geometry out" could only ever be re-implemented by a test rather than
    /// driven. `App::cleanup_generated_symbol_layout` now delegates here.
    ///
    /// `Ok(moved)` says whether the layout moved anything. `Err(reason)` means
    /// core refused the layout move: the symbols stay where the batch placed
    /// them and the edit keeps its content, so the caller must say the parts
    /// were placed without layout (tokito#673). A rejection that rolled the
    /// content itself back is reported by the closing `commit_projection`.
    pub fn cleanup_generated_symbol_layout(
        &mut self,
        movable_refs: Option<&HashSet<String>>,
        nets: &[crate::layout::layout_cleanup::NetPlan],
    ) -> Result<bool, String> {
        let moved_ids: HashSet<Uuid> = self
            .symbols
            .iter()
            .filter(|sym| movable_refs.is_none_or(|refs| refs.contains(&sym.ref_des)))
            .map(|sym| sym.uid)
            .collect();
        self.prepare_wires_for_symbol_move(&moved_ids);
        let greenfield =
            !self.symbols.is_empty() && self.symbols.iter().all(|sym| moved_ids.contains(&sym.uid));
        let mut moved = if greenfield && !nets.is_empty() {
            crate::layout::layout_cleanup::arrange_generated_symbols(&mut self.symbols, nets)
        } else {
            crate::layout::layout_cleanup::relax_symbol_layout(&mut self.symbols, movable_refs)
        };
        let sheet = self.active_sheet_bounds_world();
        let keepouts: Vec<Rect> = crate::layout::canvas::title_block_world_rect(sheet)
            .into_iter()
            .collect();
        moved |= crate::layout::layout_cleanup::constrain_generated_symbols(
            &mut self.symbols,
            movable_refs,
            sheet,
            &keepouts,
        );
        if moved {
            self.sync_wires_after_symbol_move();
            // A move that nets out to nothing also returns false; only a
            // refusal records an error.
            self.last_core_error = None;
            let published = self.finish_symbol_move();
            self.request_zoom_fit();
            if !published && !self.has_rejected_publish() {
                if let Some(reason) = self.last_core_error.clone() {
                    return Err(reason);
                }
            }
        } else {
            self.finish_symbol_move();
        }
        Ok(moved)
    }

    pub fn delete_selected(&mut self) -> bool {
        // Fast path (tokito#505 M3): a single selected symbol and nothing
        // else routes through the exact method `SchematicEditOp::RemoveInstance`'s
        // apply arm uses (`remove_symbol_by_refdes`) — one mutation
        // vocabulary for "remove this instance," not two hand-rolled
        // implementations that happen to agree today. Kept narrow: a delete
        // spanning multiple object kinds (symbols + wires + annotations in
        // one marquee-select-then-delete) has no single-op vocabulary
        // equivalent yet (`SchematicEditOp` has no RemoveWireSegment /
        // RemoveNetLabel / RemoveJunction / ... — see the #505 inventory),
        // so it stays on the batched inline path below.
        if self.selected_syms.len() == 1
            && self.selected_segments.is_empty()
            && self.selected_segment.is_none()
            && self.selected_net_labels.is_empty()
            && self.selected_net_label.is_none()
            && self.selected_junctions.is_empty()
            && self.selected_junction.is_none()
            && self.selected_no_connects.is_empty()
            && self.selected_no_connect.is_none()
            && self.selected_power_symbols.is_empty()
            && self.selected_power_symbol.is_none()
            && self.selected_text_items.is_empty()
            && self.selected_text_item.is_none()
            && self.selected_bus_paths.is_empty()
            && self.selected_bus_path.is_none()
            && self.selected_bus_entries.is_empty()
            && self.selected_bus_entry.is_none()
            && self.selected_erc_markers.is_empty()
            && self.selected_erc_marker.is_none()
            && self.selected_sheet_symbols.is_empty()
            && self.selected_sheet_symbol.is_none()
            && self.selected_hier_ports.is_empty()
            && self.selected_hier_port.is_none()
        {
            let ref_des = self
                .selected_syms
                .iter()
                .next()
                .and_then(|&id| self.symbol_by_id(id))
                .map(|symbol| symbol.ref_des.clone());
            let Some(ref_des) = ref_des else {
                self.clear_selection();
                return false;
            };
            self.before_edit();
            let removed = self.remove_symbol_by_refdes(&ref_des);
            self.clear_selection();
            return removed;
        }

        let refs: Vec<String> = self
            .symbols
            .iter()
            .filter(|symbol| self.selected_syms.contains(&symbol.uid))
            .map(|symbol| symbol.ref_des.clone())
            .collect();
        let ref_set: HashSet<String> = refs.iter().cloned().collect();
        let segment_ids = selected_keys(&self.selected_segments, self.selected_segment);
        let net_label_indices = selected_positions(
            &self.net_labels,
            &self.selected_net_labels,
            self.selected_net_label,
        );
        let junction_indices = selected_positions(
            &self.junctions,
            &self.selected_junctions,
            self.selected_junction,
        );
        let no_connect_indices = selected_positions(
            &self.no_connects,
            &self.selected_no_connects,
            self.selected_no_connect,
        );
        let power_symbol_indices = selected_positions(
            &self.power_symbols,
            &self.selected_power_symbols,
            self.selected_power_symbol,
        );
        let text_item_indices = selected_positions(
            &self.text_items,
            &self.selected_text_items,
            self.selected_text_item,
        );
        // P5 buses: a ripper still taps a bus (BusPathInUse) or a wire still
        // anchors to a ripper (BusEntryInUse) — refuse those deletes with a
        // friendly note and leave them in place (standard revert).
        let (bus_path_indices, refused_bus_paths) = self.deletable_bus_paths(selected_positions(
            &self.bus_paths,
            &self.selected_bus_paths,
            self.selected_bus_path,
        ));
        let (bus_entry_indices, refused_bus_entries) =
            self.deletable_bus_entries(selected_positions(
                &self.bus_entries,
                &self.selected_bus_entries,
                self.selected_bus_entry,
            ));
        self.set_bus_delete_refusal(refused_bus_paths, refused_bus_entries);
        let erc_marker_indices =
            selected_keys(&self.selected_erc_markers, self.selected_erc_marker);
        let sheet_symbol_indices = selected_positions(
            &self.sheet_symbols,
            &self.selected_sheet_symbols,
            self.selected_sheet_symbol,
        );
        let hier_port_indices = selected_positions(
            &self.hier_ports,
            &self.selected_hier_ports,
            self.selected_hier_port,
        );

        if ref_set.is_empty()
            && segment_ids.is_empty()
            && net_label_indices.is_empty()
            && junction_indices.is_empty()
            && no_connect_indices.is_empty()
            && power_symbol_indices.is_empty()
            && text_item_indices.is_empty()
            && bus_path_indices.is_empty()
            && bus_entry_indices.is_empty()
            && erc_marker_indices.is_empty()
            && sheet_symbol_indices.is_empty()
            && hier_port_indices.is_empty()
        {
            return false;
        }

        self.before_edit();

        if !ref_set.is_empty() {
            let before_symbols = self.symbols.clone();
            let before_segments = self.wire_segments.clone();
            let removed_uids: HashSet<Uuid> = before_symbols
                .iter()
                .filter(|s| ref_set.contains(&s.ref_des))
                .map(|s| s.uid)
                .collect();

            self.symbols.retain(|s| !ref_set.contains(&s.ref_des));
            self.wire_segments = self
                .wire_segments
                .iter()
                .filter(|seg| {
                    if segment_ids.contains(&seg.id) {
                        return false;
                    }
                    let anchored_to_removed = [seg.start_pin.as_ref(), seg.end_pin.as_ref()]
                        .into_iter()
                        .flatten()
                        .any(|ep| {
                            removed_uids.contains(&ep.sym_uid) || ref_set.contains(&ep.ref_des)
                        });
                    if anchored_to_removed {
                        return false;
                    }
                    !refs.iter().any(|r| {
                        endpoint_near_symbol_pin_static(
                            seg.start,
                            r,
                            &before_symbols,
                            &before_segments,
                        ) || endpoint_near_symbol_pin_static(
                            seg.end,
                            r,
                            &before_symbols,
                            &before_segments,
                        )
                    })
                })
                .cloned()
                .collect();
        } else {
            self.wire_segments
                .retain(|segment| !segment_ids.contains(&segment.id));
        }

        // tokito#504 M2 review (minor): capture positions of the naming acts
        // about to be deleted, BEFORE they're gone, so a still-bare #514
        // auto-stub at that position can be cleaned up too — master left no
        // wire at all for a deleted power/label on a bare pin.
        let deleted_naming_act_positions: Vec<Pos2> = net_label_indices
            .iter()
            .filter_map(|&i| self.net_labels.get(i).map(|l| l.pos))
            .chain(
                power_symbol_indices
                    .iter()
                    .filter_map(|&i| self.power_symbols.get(i).map(|p| p.pos)),
            )
            .collect();

        remove_indices(&mut self.net_labels, &net_label_indices);
        remove_indices(&mut self.junctions, &junction_indices);
        remove_indices(&mut self.no_connects, &no_connect_indices);
        remove_indices(&mut self.power_symbols, &power_symbol_indices);
        remove_indices(&mut self.text_items, &text_item_indices);
        for pos in deleted_naming_act_positions {
            self.cleanup_orphaned_naming_stub_at(pos);
        }
        remove_indices(&mut self.bus_paths, &bus_path_indices);
        remove_indices(&mut self.bus_entries, &bus_entry_indices);
        remove_indices(&mut self.erc_markers, &erc_marker_indices);

        // P4 (M2): deleting a sheet symbol / hierarchical port with anchored wires
        // must not orphan a hier-anchor. Drop the anchor (endpoint becomes loose
        // geometry / a Free node on the next commit) so the wire survives visually
        // and connectivity honestly drops the binding — no dangling reference.
        if !sheet_symbol_indices.is_empty() || !hier_port_indices.is_empty() {
            let removed_ss: HashSet<Uuid> = sheet_symbol_indices
                .iter()
                .filter_map(|&i| self.sheet_symbols.get(i).map(|s| s.id))
                .collect();
            let removed_ports: HashSet<Uuid> = hier_port_indices
                .iter()
                .filter_map(|&i| self.hier_ports.get(i).map(|p| p.id))
                .collect();
            for seg in &mut self.wire_segments {
                for anchor in [&mut seg.start_hier, &mut seg.end_hier] {
                    let drop = match anchor.as_ref() {
                        Some(crate::layout::canvas::HierAnchorRef::SheetPin {
                            sheet_symbol,
                            ..
                        }) => removed_ss.contains(sheet_symbol),
                        Some(crate::layout::canvas::HierAnchorRef::Port(id)) => {
                            removed_ports.contains(id)
                        }
                        // Bus rippers are removed via the core RemoveBusEntry path,
                        // not this P4 sheet-symbol/port delete sweep.
                        Some(crate::layout::canvas::HierAnchorRef::BusEntry(_)) => false,
                        None => false,
                    };
                    if drop {
                        *anchor = None;
                    }
                }
            }
            remove_indices(&mut self.sheet_symbols, &sheet_symbol_indices);
            remove_indices(&mut self.hier_ports, &hier_port_indices);
        }

        self.clear_selection();
        self.refresh_wire_connectivity();
        true
    }

    pub fn reset_view(&mut self) {
        self.viewport = Viewport {
            pan: egui::Vec2::new(40.0, 40.0),
            zoom: 1.0,
        };
        self.pending_zoom_fit = true;
    }

    pub fn clear_history(&mut self) {
        self.pending_edit_snapshot = None;
        self.core.clear_history();
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn rotate_selected_symbols(&mut self, delta_deg: f32) {
        if self.selected_syms.is_empty() {
            if let Some(id) = self.selected_sym {
                self.selected_syms.insert(id);
            } else {
                return;
            }
        }
        self.before_edit();
        let selected = self.selected_syms.clone();
        self.prepare_wires_for_symbol_move(&selected);
        for sym in &mut self.symbols {
            if self.selected_syms.contains(&sym.uid) {
                apply_rotation_delta(sym, delta_deg);
            }
        }
        // A whole edit, opened by its own `before_edit`.
        self.commit_symbol_transforms();
    }

    /// Mirror selection across the Y axis (horizontal flip — KiCad "Mirror Y").
    pub fn mirror_selected_symbols_x(&mut self) {
        self.mirror_selected_symbols(false);
    }

    /// Mirror selection across the X axis (vertical flip — KiCad "Mirror X").
    pub fn mirror_selected_symbols_y(&mut self) {
        self.mirror_selected_symbols(true);
    }

    fn mirror_selected_symbols(&mut self, vertical: bool) {
        if self.selected_syms.is_empty() {
            if let Some(id) = self.selected_sym {
                self.selected_syms.insert(id);
            } else {
                return;
            }
        }
        self.before_edit();
        let selected = self.selected_syms.clone();
        self.prepare_wires_for_symbol_move(&selected);
        for sym in &mut self.symbols {
            if self.selected_syms.contains(&sym.uid) {
                let (rot, mirror) = crate::layout::canvas::compose_world_flip(
                    sym.rotation_deg,
                    sym.mirror,
                    vertical,
                );
                sym.rotation_deg = rot;
                sym.mirror = mirror;
            }
        }
        // A whole edit, opened by its own `before_edit`.
        self.commit_symbol_transforms();
    }

    /// Clone the full selection — symbols, wires, and every annotation kind —
    /// offset by `delta_world` (grid units), minting fresh ids and re-anchoring
    /// pasted wires to the duplicated symbols. Same completeness as paste (plan
    /// §7 P3); the resulting mutation is committed as one core transaction by the
    /// caller.
    pub fn duplicate_selected_symbols(&mut self, delta_world: egui::Vec2) -> usize {
        let clipboard = self.selection_to_clipboard();
        if clipboard.is_empty() {
            return 0;
        }
        self.clear_selection();
        self.insert_clipboard_copy(&clipboard, delta_world)
    }
}

/// Apply a KiCad-style 90-degree rotation delta to one symbol's stored
/// orientation. Shared by the human multi-select path
/// (`rotate_selected_symbols`) and the single-instance path
/// (`rotate_symbol_by_delta`, called by both the keyboard/inspector rotate
/// gesture indirectly and `SchematicEditOp::RotateInstance`'s apply arm) so
/// there is exactly one place the rotation math lives (tokito#505 M3).
fn apply_rotation_delta(sym: &mut Sym, delta_deg: f32) {
    sym.rotation_deg = (sym.rotation_deg + delta_deg).rem_euclid(360.0);
}

fn endpoint_near_symbol_pin_static(
    pos: Pos2,
    ref_des: &str,
    symbols: &[Sym],
    segments: &[WireSegment],
) -> bool {
    let Some(sym) = symbols.iter().find(|s| s.ref_des == ref_des) else {
        return false;
    };
    for pin in crate::layout::canvas::display_pins_for_symbol(sym, segments) {
        if crate::layout::canvas::symbol_pin_world(sym, &pin).distance(pos) <= 18.0 {
            return true;
        }
    }
    false
}

/// Keep the original MPN for placement and the BOM. Only the canvas needs
/// to distinguish parts filed under the schematic manufacturer.
#[derive(Debug, Clone)]
pub struct CachedPart {
    pub mpn: String,
    pub schematic: bool,
}

impl CachedPart {
    pub fn from_slug(mpn: impl Into<String>, manufacturer_slug: &str) -> Self {
        Self {
            mpn: mpn.into(),
            schematic: manufacturer_slug == "tokito-schematic",
        }
    }
}

pub type PartCache<'a> = &'a HashMap<Uuid, CachedPart>;

/// Which graphic a queued terminal will be drawn as.
///
/// One place, because the label solver sizes its candidate rects from this and
/// [`terminal_anchor_is_separated`] sizes the rect it clears copper against
/// from it too. Two copies of this `if` would let the flag that is *checked*
/// and the flag that is *drawn* be different shapes.
fn terminal_label_shape(
    terminal: &GeneratedTerminal,
) -> crate::layout::label_placement::LabelShape {
    use crate::layout::label_placement as lp;
    if terminal.power {
        lp::LabelShape::Power
    } else {
        lp::LabelShape::Net(crate::models::NetLabelKind::Global)
    }
}

use crate::layout::label_placement as lp;

/// The electrical half of terminal placement, as the label solver's veto.
///
/// This is what used to be `separated_terminal_anchor` — a pass that ran
/// *after* `place_labels`, took the anchor it was handed, and walked its own
/// 8-step exit / 4-step perpendicular ladder until the lead line stopped
/// touching foreign copper. That made two authorities over one number, and the
/// second one tested only copper: every rung of its walk could drop a flag
/// onto a sibling label the solver had just separated, or onto a symbol body,
/// and nothing rechecked. It also could not see past the single anchor it was
/// given, so a visually-best candidate that happened to be electrically
/// unusable made it walk — and often exhaust the ladder and refuse the
/// connection outright — where the solver's own candidate list held a clean
/// answer one rank down. Adding the field-text band to the obstacle set made
/// that failure fire on the golden fixture: `J1.A4` fell off VBUS entirely.
///
/// As a [`lp::TerminalSeparation`] it prunes instead of overriding. The answer
/// stays the solver's, chosen from candidates that were electrically legal all
/// along.
///
/// `wire_segments` is an owned, **growing** copy for the duration of the pass:
/// each accepted lead line is appended, because a terminal seated later must
/// not be routed onto one seated earlier. The old ladder got that for free by
/// running interleaved with the drawing; losing it merged VBUS into CC1 on the
/// first attempt at this collapse.
struct TerminalSeparator<'a> {
    router: &'a EditorCore,
    sheet_id: &'a str,
    symbols: &'a [Sym],
    terminals: &'a [GeneratedTerminal],
    wire_segments: Vec<WireSegment>,
    /// `terminal_obstacles` for one terminal, valid until the sheet grows.
    /// Re-deriving it per candidate would make a crowded terminal quadratic;
    /// keeping it across an [`Self::accept`] would hide the copper that accept
    /// just added.
    obstacles: Option<(usize, crate::layout::copper::TerminalObstacles)>,
    departure_blocked: Option<(usize, bool)>,
    /// Each accepted terminal's lead line, in the order the pass accepted
    /// them. This is the copper the caller draws — the exact segments the
    /// electrical check ran on, rather than a re-route that merely ought to
    /// match.
    accepted: Vec<Vec<WireSegment>>,
    accepted_flags: Vec<(Uuid, Rect)>,
    fixed_obstacles: Vec<crate::core::Rect>,
    route_bounds: crate::core::Rect,
}

impl<'a> TerminalSeparator<'a> {
    fn new(editor: &'a SchematicEditor, terminals: &'a [GeneratedTerminal]) -> Self {
        Self {
            router: &editor.core,
            sheet_id: &editor.active_sheet_id,
            symbols: &editor.symbols,
            terminals,
            wire_segments: editor.wire_segments.clone(),
            obstacles: None,
            departure_blocked: None,
            accepted: Vec::new(),
            accepted_flags: Vec::new(),
            fixed_obstacles: editor.generated_fixed_obstacles(),
            route_bounds: editor.generated_route_bounds(),
        }
    }

    fn planner(&self) -> CopperPlanner<'_, EditorCore> {
        CopperPlanner {
            router: self.router,
            sheet_id: self.sheet_id,
            symbols: self.symbols,
            wire_segments: &self.wire_segments,
            fixed_obstacles: self.fixed_obstacles.clone(),
            route_bounds: Some(self.route_bounds),
        }
    }

    /// The lead line `terminals[idx]` would be drawn with if seated at
    /// `anchor`, against the sheet as it stands.
    fn lead_line(&mut self, idx: usize, anchor: Pos2) -> Vec<WireSegment> {
        if self.obstacles.as_ref().map(|(cached, _)| *cached) != Some(idx) {
            let fresh = self.planner().terminal_obstacles(&self.terminals[idx]);
            self.obstacles = Some((idx, fresh));
        }
        let (_, obstacles) = self.obstacles.as_ref().expect("just populated");
        self.planner()
            .terminal_stub_segments(&self.terminals[idx], anchor, obstacles)
    }

    /// Whether every grid-routed lead from this pin is impossible before its
    /// first turn. Generated routing is grid based, so all non-direct
    /// candidates share this initial segment. Cache it per terminal instead
    /// of asking A* the same impossible question for every label candidate.
    fn departure_is_blocked(&mut self, idx: usize) -> bool {
        if let Some((cached, blocked)) = self.departure_blocked {
            if cached == idx {
                return blocked;
            }
        }
        let terminal = &self.terminals[idx];
        let blocked = if terminal.exit.length_sq() < 1e-6 {
            false
        } else {
            let exit = terminal.exit.normalized();
            let mut departure = WireSegment::new(
                terminal.origin,
                terminal.origin + exit * crate::layout::canvas::GRID_PX,
                terminal.net.clone(),
            );
            departure.net_id = terminal.net_id;
            self.planner()
                .touches_foreign_copper(&[departure], terminal.net_id, &terminal.own_pins)
        };
        self.departure_blocked = Some((idx, blocked));
        blocked
    }
}

impl lp::TerminalSeparation for TerminalSeparator<'_> {
    fn is_separated(&mut self, idx: usize, anchor: Pos2, rotation_deg: f32) -> bool {
        self.candidate_crossings(idx, anchor, rotation_deg)
            .is_some()
    }

    fn candidate_crossings(
        &mut self,
        idx: usize,
        anchor: Pos2,
        rotation_deg: f32,
    ) -> Option<usize> {
        let direct = anchor.distance(self.terminals[idx].origin) <= 0.5;
        if !direct && self.departure_is_blocked(idx) {
            return None;
        }
        let segments = if direct {
            Vec::new()
        } else {
            self.lead_line(idx, anchor)
        };
        let terminal = &self.terminals[idx];
        if segments.is_empty() && !direct {
            return None;
        }
        if self
            .planner()
            .touches_foreign_copper(&segments, terminal.net_id, &terminal.own_pins)
        {
            return None;
        }
        // The flag itself must also clear other nets' copper. The solver's
        // obstacle set carries those wires too, but as a *soft* conflict a
        // forced placement is allowed to accept; a flag sitting on foreign
        // copper reads as a connection that is not there, so here it is hard.
        // Clear the routed lead against flags already seated on other nets.
        if self.accepted_flags.iter().any(|(net_id, flag)| {
            *net_id != terminal.net_id
                && segments
                    .iter()
                    .any(|seg| flag.intersects(lp::wire_world_rect(seg)))
        }) {
            return None;
        }
        let flag = lp::terminal_world_rect(
            &terminal.net,
            terminal_label_shape(terminal),
            anchor,
            rotation_deg,
        );
        let mut crossings = 0;
        for existing in &self.wire_segments {
            if existing.net_id == terminal.net_id {
                continue;
            }
            if flag.intersects(lp::wire_world_rect(existing)) {
                return None;
            }
            let copper = Rect::from_two_pos(existing.start, existing.end);
            crossings += segments
                .iter()
                .filter(|seg| copper.intersects(Rect::from_two_pos(seg.start, seg.end)))
                .count();
        }
        Some(crossings)
    }

    fn accept(&mut self, idx: usize, anchor: Pos2, rotation_deg: f32) {
        let segments = if anchor.distance(self.terminals[idx].origin) <= 0.5 {
            Vec::new()
        } else {
            self.lead_line(idx, anchor)
        };
        self.wire_segments.extend(segments.iter().cloned());
        self.accepted.push(segments);
        let terminal = &self.terminals[idx];
        self.accepted_flags.push((
            terminal.net_id,
            lp::terminal_world_rect(
                &terminal.net,
                terminal_label_shape(terminal),
                anchor,
                rotation_deg,
            ),
        ));
        // The sheet just grew, so every cached obstacle set is stale.
        self.obstacles = None;
        self.departure_blocked = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::canvas::{
        pin_pitch_world, segment_is_orthogonal, symbol_pin_world, GRID_PX,
    };
    use crate::models::MirrorMode;

    /// The by-name threshold, re-exported for the tests that need to place
    /// symbols on either side of it. Expressed in terms of the real constant
    /// rather than a literal so raising the threshold (to match the
    /// auto-layout's column spacing) cannot silently turn a far-net case into
    /// a drawn net and hollow the test out.
    ///
    /// Test-only: production code reads `NEAR_NET_SPAN_GRIDS` directly.
    const FAR_NET_SPAN_GRIDS: f32 = crate::layout::generated_wiring::NEAR_NET_SPAN_GRIDS;

    /// Stable ID of the symbol `ref_des` on the active sheet.
    fn sym_id(editor: &SchematicEditor, ref_des: &str) -> Uuid {
        editor
            .symbol_uid(ref_des)
            .unwrap_or_else(|| panic!("no symbol {ref_des} on the active sheet"))
    }

    /// Stable IDs of the symbols `refs`, as the gesture APIs take them.
    fn sym_ids(editor: &SchematicEditor, refs: &[&str]) -> HashSet<Uuid> {
        refs.iter().map(|r| sym_id(editor, r)).collect()
    }

    fn four_side_symbol(ref_des: &str, pos: Pos2) -> Sym {
        Sym {
            uid: Uuid::new_v4(),
            ref_des: ref_des.to_string(),
            part_id: None,
            pos,
            rotation_deg: 0.0,
            mirror: MirrorMode::None,
            pins: vec!["L".into(), "R".into(), "T".into(), "B".into()],
            footprint_ref: None,
            symbol_id: Some("Test:FourSide".into()),
            pin_layout: vec![
                ("L".into(), -pin_pitch_world(), 0.0),
                ("R".into(), pin_pitch_world(), 0.0),
                ("T".into(), 0.0, -pin_pitch_world()),
                ("B".into(), 0.0, pin_pitch_world()),
            ],
            pin_electrical: std::collections::HashMap::new(),
            value: "U".into(),
            fields: BTreeMap::new(),
        }
    }

    /// A landing's re-projection runs on an editor of its own; the warnings
    /// it raises are added to this one's, as a re-projection here would add
    /// them.
    #[test]
    fn a_landing_keeps_the_warnings_its_re_projection_raised() {
        let mut editor = SchematicEditor::default();
        editor.generated_warnings.push("kept".into());
        let mut projection = SchematicEditor {
            generated_warnings: vec!["kept".into(), "raised".into()],
            ..Default::default()
        };
        editor.swap_projection(&mut projection);
        assert_eq!(
            editor.take_generated_warnings(),
            vec!["kept".to_string(), "raised".to_string()]
        );
    }

    #[test]
    fn catalog_pin_direction_wins_for_an_off_center_symbol_768() {
        let mut sym = four_side_symbol("U1", Pos2::new(100.0, 100.0));
        sym.pins = vec!["IN".into()];
        // The connection point lies to the right of the library origin, but
        // the body attachment lies farther right: this pin exits left. The
        // former origin-relative heuristic incorrectly returned Right.
        sym.pin_layout = vec![("IN".into(), 20.0, 0.0)];
        sym.fields
            .insert("tokito_pin_orientation:IN".into(), "left".into());

        assert_eq!(
            catalog_pin_exit_orientation(&sym, "IN"),
            Some(crate::core::Orientation::Left)
        );
    }

    #[test]
    fn generated_connector_ground_cannot_capture_adjacent_signal_trunk_1000() {
        let mut symbols = Vec::new();
        for (reference, position, connector) in [
            ("J2", Pos2::new(-80.0, -280.0), true),
            ("C1", Pos2::new(-840.0, -280.0), false),
            ("R1", Pos2::new(-80.0, 280.0), false),
            ("J1", Pos2::new(800.0, 280.0), true),
        ] {
            let mut sym = four_side_symbol(reference, position);
            sym.pins = vec!["1".into(), "2".into()];
            sym.pin_layout = if connector {
                vec![("1".into(), -160.0, 0.0), ("2".into(), -160.0, 80.0)]
            } else {
                vec![("1".into(), 0.0, -120.0), ("2".into(), 0.0, 120.0)]
            };
            for (pin, direction) in [
                ("1", if connector { "left" } else { "up" }),
                ("2", if connector { "left" } else { "down" }),
            ] {
                sym.fields
                    .insert(format!("tokito_pin_orientation:{pin}"), direction.into());
            }
            symbols.push(sym);
        }
        let mut editor = SchematicEditor {
            symbols,
            ..Default::default()
        };
        assert!(editor.commit_projection());
        let plans = [
            ("IN", vec![("J1", "1"), ("R1", "1")]),
            ("OUT", vec![("R1", "2"), ("C1", "1"), ("J2", "1")]),
            ("GND", vec![("J1", "2"), ("C1", "2"), ("J2", "2")]),
        ];
        let nets = plans
            .iter()
            .map(|(name, pins)| GeneratedNet {
                name: (*name).into(),
                endpoints: pins
                    .iter()
                    .map(|(reference, pin)| {
                        PinEndpoint::of(
                            editor
                                .symbols
                                .iter()
                                .find(|s| s.ref_des == *reference)
                                .unwrap(),
                            *pin,
                        )
                    })
                    .collect(),
            })
            .collect();
        editor.route_generated_nets(nets);
        assert!(editor.take_generated_warnings().is_empty());
        assert!(editor.commit_projection(), "{:?}", editor.last_core_error());
        let mut doc = crate::models::SchematicDocument::empty();
        super::super::sheets::flush_active_sheet(&editor, &mut doc, &HashMap::new());
        let graph = doc.to_replace_schematic().0;
        for (name, pins) in plans {
            for (reference, pin) in pins {
                assert!(
                    graph.pins.iter().any(|p| p.instance_ref == reference
                        && p.pin_name == pin
                        && p.net_name == name),
                    "{reference}.{pin} must stay on {name}; graph={:?}; copper={:?}",
                    graph.pins,
                    doc.wire_segments
                );
            }
        }
    }

    #[test]
    fn generated_direct_anchors_keep_their_net_through_naming_and_save() {
        for power in [false, true] {
            let mut editor = SchematicEditor {
                symbols: vec![
                    four_side_symbol("U1", Pos2::ZERO),
                    four_side_symbol("U2", Pos2::new(800., 0.)),
                ],
                ..Default::default()
            };
            let id = Uuid::new_v4();
            for index in 0..2 {
                let sym = &editor.symbols[index];
                let pin = PinEndpoint::of(sym, "R");
                let pos = symbol_pin_world(sym, "R");
                editor.ensure_terminal_anchor(pos, Some((&pin, id, "SHARED")));
                if power {
                    editor.power_symbols.push(PowerSymbol {
                        id: Uuid::new_v4(),
                        name: "SHARED".into(),
                        pos,
                        anchor: None,
                    });
                } else {
                    editor.net_labels.push(NetLabel {
                        kicad_global_scope: false,
                        text_height_nm: None,
                        shape: None,
                        id: Uuid::new_v4(),
                        name: "SHARED".into(),
                        pos,
                        kind: crate::models::NetLabelKind::Global,
                        rotation_deg: 0.,
                        anchor: None,
                    });
                }
            }
            editor.sync_naming_acts();
            assert_eq!(editor.wire_segments.len(), 2);
            assert!(editor
                .wire_segments
                .iter()
                .all(|w| w.net_id == id && w.net == "SHARED"));
            assert!(editor.commit_projection(), "{:?}", editor.last_core_error());
            let mut doc = crate::models::SchematicDocument::empty();
            super::super::sheets::flush_active_sheet(&editor, &mut doc, &HashMap::new());
            assert_eq!(doc.wire_segments.len(), 2);
            assert!(doc.wire_segments.iter().all(|w| w.net_id == Some(id)));
            let imported = crate::models::core_from_v2(&doc).unwrap();
            let snapshot = crate::core::ConnectivitySnapshot::build(&imported.document);
            let connected = snapshot.connected_symbols(&Default::default());
            assert_eq!(connected.len(), 2);
        }
    }

    #[test]
    fn direct_pin_naming_anchor_clears_foreign_copper_in_every_direction_1000() {
        for direction in [Vec2::X, -Vec2::X, Vec2::Y, -Vec2::Y] {
            for gap in [40.0, 20.0, 10.0, 4.0, 2.0, 1.0] {
                for power in [false, true] {
                    let mut sym = four_side_symbol("U1", Pos2::ZERO);
                    sym.pins = vec!["1".into()];
                    sym.pin_layout = vec![("1".into(), direction.x * 80.0, direction.y * 80.0)];
                    let pin = symbol_pin_world(&sym, "1");
                    let barrier = pin + direction * gap;
                    let perpendicular = Vec2::new(-direction.y, direction.x) * 80.0;
                    let mut editor = SchematicEditor {
                        symbols: vec![sym],
                        ..Default::default()
                    };
                    editor.wire_segments.push(WireSegment::new(
                        barrier - perpendicular,
                        barrier + perpendicular,
                        "SIGNAL",
                    ));
                    if power {
                        editor.power_symbols.push(PowerSymbol {
                            id: Uuid::new_v4(),
                            name: "GND".into(),
                            pos: pin,
                            anchor: None,
                        });
                    } else {
                        editor.net_labels.push(NetLabel {
                            kicad_global_scope: false,
                            text_height_nm: None,
                            shape: None,
                            id: Uuid::new_v4(),
                            name: "GND".into(),
                            pos: pin,
                            kind: crate::models::NetLabelKind::Global,
                            rotation_deg: 0.0,
                            anchor: None,
                        });
                    }
                    editor.ensure_naming_anchor_at(pin);
                    let prepared = editor
                        .wire_segments
                        .iter()
                        .find(|wire| wire.start_pin.is_some())
                        .expect("isolated anchor prepared");
                    // A pure '+' crossing is isolated by the core contract;
                    // an endpoint/T contact is not. Check electrical contact,
                    // and retain the foreign-net identity assertion below.
                    assert!(
                        crate::layout::dist_point_to_segment_px(
                            prepared.end,
                            barrier - perpendicular,
                            barrier + perpendicular
                        ) > 0.5,
                        "before commit, power={power}, direction={direction:?}, gap={gap}: {:?} -> {:?}",
                        prepared.start,
                        prepared.end
                    );
                    assert!(editor.commit_projection(), "{:?}", editor.last_core_error());
                    let net = editor.connectivity_pin_net[&("U1".into(), "1".into())];
                    assert_eq!(editor.connectivity_net_names[&net], "GND");
                    let stub = editor
                        .wire_segments
                        .iter()
                        .find(|wire| wire.start_pin.is_some() || wire.end_pin.is_some())
                        .unwrap();
                    assert!(
                        crate::layout::dist_point_to_segment_px(
                            stub.end,
                            barrier - perpendicular,
                            barrier + perpendicular
                        ) > 0.5,
                        "anchor must not terminate on foreign copper: {:?} -> {:?}",
                        stub.start,
                        stub.end
                    );
                    assert!(
                        editor.wire_segments.iter().any(|wire| wire.net == "SIGNAL"),
                        "naming must not rename the foreign net"
                    );
                    if power {
                        editor
                            .selected_power_symbols
                            .insert(editor.power_symbols[0].id);
                        editor.selected_power_symbol = Some(editor.power_symbols[0].id);
                    } else {
                        editor.selected_net_labels.insert(editor.net_labels[0].id);
                        editor.selected_net_label = Some(editor.net_labels[0].id);
                    }
                    assert!(editor.delete_selected());
                    assert_eq!(
                        editor.wire_segments.len(),
                        1,
                        "shortened bare anchor must be removed with its annotation"
                    );
                }
            }
        }
    }

    #[test]
    fn two_fresh_editors_project_the_same_naming_anchor_stub_id() {
        let mut sym = four_side_symbol("U1", Pos2::ZERO);
        sym.pins = vec!["1".into()];
        sym.pin_layout = vec![("1".into(), 80.0, 0.0)];
        let pin = symbol_pin_world(&sym, "1");
        let power = PowerSymbol {
            id: Uuid::new_v4(),
            name: "GND".into(),
            pos: pin,
            anchor: None,
        };
        let stub_id = || {
            let mut editor = SchematicEditor {
                symbols: vec![sym.clone()],
                power_symbols: vec![power.clone()],
                ..Default::default()
            };
            editor.ensure_naming_anchor_at(pin);
            editor
                .wire_segments
                .iter()
                .find(|wire| wire.start_pin.is_some())
                .expect("naming anchor stub projected")
                .id
        };
        assert_eq!(stub_id(), stub_id());
    }

    #[test]
    fn catalog_pin_direction_follows_rotation_and_mirror_768() {
        let mut sym = four_side_symbol("U1", Pos2::new(100.0, 100.0));
        sym.fields
            .insert("tokito_pin_orientation:L".into(), "left".into());

        sym.rotation_deg = 90.0;
        assert_eq!(
            catalog_pin_exit_orientation(&sym, "L"),
            Some(crate::core::Orientation::Up)
        );

        sym.rotation_deg = 0.0;
        sym.mirror = MirrorMode::Y;
        assert_eq!(
            catalog_pin_exit_orientation(&sym, "L"),
            Some(crate::core::Orientation::Right)
        );
    }

    #[test]
    fn routed_stub_leaves_an_off_center_catalog_pin_on_its_authored_side_768() {
        let mut sym = four_side_symbol("U1", Pos2::new(80.0, 80.0));
        sym.pins = vec!["IN".into()];
        sym.pin_layout = vec![("IN".into(), 40.0, 0.0)];
        sym.fields
            .insert("tokito_pin_orientation:IN".into(), "left".into());
        let endpoint = PinEndpoint::of(&sym, "IN");
        let start = symbol_pin_world(&sym, "IN");
        let mut editor = SchematicEditor {
            symbols: vec![sym],
            ..Default::default()
        };
        assert!(editor.commit_projection(), "fixture must publish to core");

        let route = editor.preview_route_points(start, Pos2::new(240.0, 200.0), Some(&endpoint));

        assert!(route.len() >= 2, "router must emit a pin standoff");
        assert!(
            route[1].x < route[0].x,
            "the first segment must leave the pin to the authored left side: {route:?}"
        );
    }

    /// Like `four_side_symbol` but with pins on the exact `GRID_PX` pitch
    /// (matching `regression_fixtures.rs`'s `symbol()`/`input_harness.rs`'s
    /// own `four_side_symbol`) rather than `pin_pitch_world()` — needed for
    /// multi-symbol wire-routing scenes so pin exits land on-grid and the
    /// core router/commit don't silently drop a route.
    fn grid_pitch_symbol(ref_des: &str, pos: Pos2) -> Sym {
        Sym {
            uid: Uuid::new_v4(),
            ref_des: ref_des.to_string(),
            part_id: None,
            pos,
            rotation_deg: 0.0,
            mirror: MirrorMode::None,
            pins: vec!["L".into(), "R".into(), "T".into(), "B".into()],
            footprint_ref: None,
            symbol_id: Some("Test:GridFourSide".into()),
            pin_layout: vec![
                ("L".into(), -GRID_PX, 0.0),
                ("R".into(), GRID_PX, 0.0),
                ("T".into(), 0.0, -GRID_PX),
                ("B".into(), 0.0, GRID_PX),
            ],
            pin_electrical: std::collections::HashMap::new(),
            value: "U".into(),
            fields: BTreeMap::new(),
        }
    }

    /// A part with a **ganged** power stack: `GANG_A`/`GANG_B` are two
    /// distinct pin keys sharing one name at one offset, exactly as a USB-C
    /// receptacle's A4/A9/B4/B9 do (see `canvas::USB_C_RECEPTACLE_16P_ROWS`).
    /// `SIG` sits on its own offset.
    fn ganged_power_symbol(ref_des: &str, pos: Pos2) -> Sym {
        let mut fields = BTreeMap::new();
        fields.insert("tokito_pin_name:GANG_A".to_string(), "VBUS".to_string());
        fields.insert("tokito_pin_name:GANG_B".to_string(), "VBUS".to_string());
        fields.insert("tokito_pin_name:SIG".to_string(), "SIG".to_string());
        Sym {
            uid: Uuid::new_v4(),
            ref_des: ref_des.to_string(),
            part_id: None,
            pos,
            rotation_deg: 0.0,
            mirror: MirrorMode::None,
            pins: vec!["GANG_A".into(), "GANG_B".into(), "SIG".into()],
            footprint_ref: None,
            symbol_id: Some("Test:GangedPower".into()),
            pin_layout: vec![
                ("GANG_A".into(), -GRID_PX * 2.0, 0.0),
                ("GANG_B".into(), -GRID_PX * 2.0, 0.0),
                ("SIG".into(), GRID_PX * 2.0, 0.0),
            ],
            pin_electrical: std::collections::HashMap::new(),
            value: "J".into(),
            fields,
        }
    }

    /// tokito#581 — a refused connection must leave ZERO copper.
    ///
    /// `draw_generated_rail` commits a cluster's trunk copper and only *then*
    /// queues the power symbol that terminates it. If `place_generated_terminals`
    /// later refuses that terminal, the trunk's far end is already on the canvas
    /// with nothing on it: a wire end connected to nothing — the artifact the
    /// 2026-08-30 audit screenshotted near J2.
    ///
    /// The scene boxes the rail in with a dense wall of foreign copper so every
    /// candidate `separated_terminal_anchor` can try is refused.
    #[test]
    fn a_refused_rail_terminal_leaves_no_dangling_copper_581() {
        let (mut editor, endpoints) = walled_in_rail_scene();
        let foreign_count = editor.wire_segments.len();

        editor.push_generated_net(endpoints, "GND".into());
        let warnings = editor.take_generated_warnings();
        assert!(
            !warnings.is_empty(),
            "the scene must actually force a refusal for this fixture to mean \
             anything; it did not"
        );

        // Everything this call added, and what explains each of its endpoints.
        let mut terminal_points: Vec<Pos2> = editor.power_symbols.iter().map(|p| p.pos).collect();
        terminal_points.extend(editor.net_labels.iter().map(|l| l.pos));
        terminal_points.extend(editor.junctions.iter().map(|j| j.pos));
        let pin_points: Vec<Pos2> = editor
            .symbols
            .iter()
            .flat_map(|s| {
                s.pins
                    .iter()
                    .map(move |p| crate::layout::canvas::symbol_pin_world(s, p))
            })
            .collect();
        let generated: Vec<WireSegment> = editor.wire_segments[foreign_count..].to_vec();

        let mut orphans = Vec::new();
        for seg in &generated {
            for (which, point, anchor) in [
                ("start", seg.start, seg.start_pin.as_ref()),
                ("end", seg.end, seg.end_pin.as_ref()),
            ] {
                if anchor.is_some()
                    || pin_points.iter().any(|p| p.distance(point) <= 0.5)
                    || terminal_points.iter().any(|p| p.distance(point) <= 0.5)
                    || generated.iter().any(|other| {
                        !std::ptr::eq(other, seg)
                            && crate::layout::dist_point_to_segment_px(
                                point,
                                other.start,
                                other.end,
                            ) <= 0.5
                    })
                {
                    continue;
                }
                orphans.push(format!("{} {which} at {point:?}", seg.net));
            }
        }
        assert!(
            orphans.is_empty(),
            "a refused connection left copper connected to nothing (tokito#581): \
             {orphans:?}; warnings = {warnings:?}"
        );
    }

    /// tokito#693 — a terminal that genuinely cannot be placed must reach the
    /// USER as an ERC violation, not just a line in a report nobody reads.
    ///
    /// The refusal itself is right and stays: drawing the lead line would put
    /// GND on FOREIGN's copper and merge the two nets. What was wrong is what
    /// happened next — nothing. The pin came off GND, the omission went
    /// straight into the exported netlist, and the sheet looked finished.
    ///
    /// This is the floor the issue names: `place_generated_terminals` may
    /// refuse, but it may not refuse *quietly*. The transient toast on the
    /// apply path is not enough — it scrolls away and the design still carries
    /// the fault. A marker that is rebuilt from standing state on every
    /// connectivity refresh is.
    #[test]
    fn a_refused_terminal_surfaces_as_an_erc_violation_693() {
        let (mut editor, endpoints) = walled_in_rail_scene();
        editor.push_generated_net(endpoints, "GND".into());
        assert!(
            !editor.take_generated_warnings().is_empty(),
            "the scene must actually force a refusal for this fixture to mean \
             anything; it did not"
        );

        let recorded = editor.unplaced_terminals().to_vec();
        assert_eq!(
            recorded.len(),
            1,
            "one rail cluster was refused, so exactly one record is expected: \
             {recorded:?}"
        );
        assert_eq!(recorded[0].net, "GND");
        let named: Vec<String> = recorded[0]
            .pins
            .iter()
            .map(|(ref_des, pin)| format!("{ref_des}.{pin}"))
            .collect();
        assert_eq!(
            named,
            vec!["U1.B", "U2.B", "U3.B"],
            "every pin the refused symbol was carrying must be named — the whole \
             cluster is off GND, not just the one the key happens to mention"
        );

        crate::engine::editor::live_erc::refresh_live_erc_markers(&mut editor);
        let marker = editor
            .erc_markers
            .iter()
            .find(|m| m.code == crate::engine::editor::live_erc::ERC_UNTERMINATED_PIN)
            .unwrap_or_else(|| {
                panic!(
                    "the refused GND terminal is invisible to the user — no \
                     {} marker among {:?} (tokito#693)",
                    crate::engine::editor::live_erc::ERC_UNTERMINATED_PIN,
                    editor
                        .erc_markers
                        .iter()
                        .map(|m| m.code.as_str())
                        .collect::<Vec<_>>()
                )
            });
        assert_eq!(
            marker.severity, "error",
            "a missing netlist connection is not advisory"
        );
        assert!(
            marker.message.contains("GND") && marker.message.contains("U1.B"),
            "the marker must name the net and the pin: {}",
            marker.message
        );
    }

    /// tokito#693 — the marker is evidence of a fault, so it must disappear
    /// the moment the fault does.
    ///
    /// Standing state that never retires is its own defect: a permanent ERC
    /// error on a design the user has since wired by hand teaches them to
    /// ignore the marker, which puts us right back at silence. Dropping one
    /// GND power symbol on the stranded cluster is exactly the repair the
    /// marker's own detail text asks for.
    #[test]
    fn a_refusal_marker_retires_once_the_pin_reaches_its_net_693() {
        let (mut editor, endpoints) = walled_in_rail_scene();
        editor.push_generated_net(endpoints, "GND".into());
        let _ = editor.take_generated_warnings();
        assert_eq!(
            editor.unplaced_terminals().len(),
            1,
            "the fixture must start from a recorded refusal"
        );

        // The user's repair: a GND flag on the stranded cluster's own pin.
        // `sync_naming_acts` stubs the pin connection, so all three pins of
        // the trunk end up on a net actually named GND.
        let pin = symbol_pin_world(&editor.symbols[0], "B");
        editor.power_symbols.push(PowerSymbol {
            id: Uuid::new_v4(),
            name: "GND".into(),
            pos: pin,
            anchor: None,
        });
        assert!(editor.commit_projection(), "the repair must publish");

        crate::engine::editor::live_erc::refresh_live_erc_markers(&mut editor);
        assert!(
            editor.unplaced_terminals().is_empty(),
            "the pins are on GND now, so the refusal record must retire: {:?}",
            editor.unplaced_terminals()
        );
        assert!(
            !editor
                .erc_markers
                .iter()
                .any(|m| m.code == crate::engine::editor::live_erc::ERC_UNTERMINATED_PIN),
            "a repaired connection must not keep an ERC error on the canvas"
        );
    }

    /// Three GND pins boxed in by a dense wall of another net's copper, so
    /// every position the placer could put the rail's power symbol in would
    /// short FOREIGN. Returns the scene and the pins to route as one net.
    fn walled_in_rail_scene() -> (SchematicEditor, Vec<PinEndpoint>) {
        let mut editor = SchematicEditor::default();
        // Three pins, so `plan_generated_copper` takes the TRUNK branch (the
        // two-pin case short-circuits to a direct hop, whose ends are both
        // pins) and the cluster's power symbol hangs off the trunk's free far
        // end rather than off a pin.
        let mut endpoints = Vec::new();
        for (i, refdes) in ["U1", "U2", "U3"].into_iter().enumerate() {
            let sym = grid_pitch_symbol(refdes, Pos2::new(GRID_PX * 4.0 * i as f32, 0.0));
            endpoints.push(PinEndpoint::of(&sym, "B"));
            editor.symbols.push(sym);
        }
        // Pins leave downward; the trunk runs horizontally one grid below them,
        // so its far end leaves in +x. Wall off that whole quadrant with a
        // foreign net's copper — a comb dense enough that every rung of the
        // placement ladder either ends on it or has its flag rect overlapping
        // it. It starts a grid clear of the trunk's end so the trunk itself
        // still routes and does not itself register a foreign touch.
        //
        // The comb has to *cover the ladder*, not merely be dense, and
        // tokito#693 widened that ladder: `far_candidates_for` now reaches 14
        // grids along the pin exit and 10 to either side once the preferred
        // candidates are exhausted. The old comb (17 rows one grid apart,
        // spanning 20 grids of x) stopped well inside that, so the fallback
        // found a clean seat off its top edge and the fixture stopped forcing
        // a refusal at all. Rows every HALF grid, over the whole reachable
        // rectangle with margin, is what "walled in" means now.
        let foreign = Uuid::new_v4();
        let wall_x0 = GRID_PX * 9.0;
        for step in -28..=32 {
            let y = GRID_PX * (2.0 + step as f32 * 0.5);
            let mut seg = WireSegment::new(
                Pos2::new(wall_x0, y),
                Pos2::new(wall_x0 + GRID_PX * 40.0, y),
                "FOREIGN".to_string(),
            );
            seg.net_id = foreign;
            editor.wire_segments.push(seg);
        }
        (editor, endpoints)
    }

    /// tokito#667 review: `record_drawn` used to fire the moment
    /// `plan_generated_copper` returned `Ok`, before `commit_generated_copper`
    /// ran — so a plan that landed ZERO copper was still counted as "drawn".
    ///
    /// Replaying the SAME 3-pin net a second time reproduces this
    /// deterministically: `route_net_id` sees the first call's anchors and
    /// reuses its net_id (this is not a foreign-copper short — it is the
    /// pass re-asked to wire a net it already finished), the planner
    /// re-derives the identical trunk geometry and reports `Ok(plan)` with
    /// `hops > 0` exactly as before, but `commit_generated_copper` finds
    /// every segment's geometry key already present under the SAME net_id
    /// with both anchors already filled — `added` stays empty and
    /// `anchors_merged` stays 0, so `AppendedCopper::changed()` is `false`
    /// and it returns 0. That is the "collapsed into existing identical
    /// runs" half of `commit_generated_copper`'s own doc comment, and it is
    /// genuinely reachable (found empirically: a straightforward 2-pin hop
    /// does NOT reproduce it — that path takes an "already connected"
    /// shortcut that draws a new redundant segment instead of nothing — a
    /// 3-pin trunk does, which is why this fixture uses three symbols).
    ///
    /// Mutation bar: reverting the `Ok(plan)` arm to call `record_drawn()`
    /// unconditionally before `commit_generated_copper` (instead of checking
    /// its returned hop count) turns this red — the second call would also
    /// increment `drawn`, reading 2 total while the second call's own
    /// `net.connected` is 0 and zero new copper reached the sheet.
    #[test]
    fn a_replayed_net_that_lands_no_new_copper_is_not_counted_as_drawn_667() {
        let mut editor = SchematicEditor::default();
        let mut endpoints = Vec::new();
        for (i, refdes) in ["U1", "U2", "U3"].into_iter().enumerate() {
            let sym = grid_pitch_symbol(refdes, Pos2::new(GRID_PX * 4.0 * i as f32, 0.0));
            endpoints.push(PinEndpoint::of(&sym, "B"));
            editor.symbols.push(sym);
        }

        let first_connected = editor.push_generated_net(endpoints.clone(), "SIG".into());
        assert!(
            first_connected > 0,
            "the first pass must actually wire the net"
        );
        assert_eq!(
            editor.generated_wiring_stats().drawn,
            1,
            "one net drawn once: {:?}",
            editor.generated_wiring_stats()
        );
        let segments_after_first = editor.wire_segments.len();

        let second_connected = editor.push_generated_net(endpoints, "SIG".into());

        assert_eq!(
            editor.wire_segments.len(),
            segments_after_first,
            "the scene must actually force a no-new-copper replay for this fixture to \
             mean anything; the segment count changed"
        );
        assert_eq!(
            second_connected, 0,
            "no new copper landed, so the second call's own connected count must be 0"
        );
        let stats = editor.generated_wiring_stats();
        assert_eq!(
            stats.drawn, 1,
            "the replay must NOT increment drawn a second time: {stats:?}"
        );
        assert_eq!(
            stats.count(crate::layout::copper::DeferralReason::PostRouteRejected),
            1,
            "the replay must show up as post_route_rejected instead: {stats:?}"
        );
    }

    /// Same bug, same fixture shape, but through `draw_generated_rail`
    /// instead of the signal-net path — a rail cluster replayed a second
    /// time must not double-count in `drawn`/`drawn_rail` either.
    #[test]
    fn a_replayed_rail_cluster_that_lands_no_new_copper_is_not_counted_as_drawn_667() {
        let mut editor = SchematicEditor::default();
        let mut endpoints = Vec::new();
        for (i, refdes) in ["U1", "U2", "U3"].into_iter().enumerate() {
            let sym = grid_pitch_symbol(refdes, Pos2::new(GRID_PX * 4.0 * i as f32, 0.0));
            endpoints.push(PinEndpoint::of(&sym, "B"));
            editor.symbols.push(sym);
        }

        editor.push_generated_net(endpoints.clone(), "GND".into());
        let stats_after_first = editor.generated_wiring_stats().clone();
        assert_eq!(
            stats_after_first.drawn_rail, 1,
            "the first pass must draw exactly one rail cluster: {stats_after_first:?}"
        );

        editor.push_generated_net(endpoints, "GND".into());

        // Unlike the signal-net version of this fixture, the rail path's
        // second pass adds one small redundant stub near the re-placed
        // power-flag terminal even though the trunk itself fully deduped —
        // a separate, cosmetic replay quirk this test does not chase. What
        // must not happen is the TRUNK being double-counted as drawn, which
        // the stats below pin directly.
        let stats = editor.generated_wiring_stats();
        assert_eq!(
            stats.drawn, 1,
            "the replay must NOT increment drawn a second time: {stats:?}"
        );
        assert_eq!(
            stats.drawn_rail, 1,
            "the replay must NOT increment drawn_rail a second time: {stats:?}"
        );
        assert_eq!(
            stats.count(crate::layout::copper::DeferralReason::PostRouteRejected),
            1,
            "the replay must show up as post_route_rejected instead: {stats:?}"
        );
    }

    /// tokito#579 — a pad ganged onto one of the net's own pins is the same
    /// electrical node and may never count as a foreign touch.
    ///
    /// This is the predicate the whole P0 turned on: with `GANG_B` reported
    /// foreign, it stands on `GANG_A`'s exact position, so *every* candidate
    /// stub `separated_terminal_anchor` can draw "touches a foreign pin", the
    /// ladder exhausts, and the connection is refused.
    #[test]
    fn a_ganged_sibling_of_an_own_pin_is_not_a_foreign_pin_579() {
        let mut editor = SchematicEditor::default();
        let j1 = ganged_power_symbol("J1", Pos2::new(0.0, 0.0));
        let gang = symbol_pin_world(&j1, "GANG_A");
        let sig = symbol_pin_world(&j1, "SIG");
        assert_eq!(
            gang,
            symbol_pin_world(&j1, "GANG_B"),
            "the fixture must actually stack the two pads"
        );
        let own = vec![PinEndpoint::of(&j1, "GANG_A")];
        editor.symbols.push(j1);

        let foreign = editor.copper_planner().foreign_pin_positions(&own);
        assert!(
            !foreign.iter().any(|p| p.distance(gang) < 0.5),
            "GANG_B is ganged onto the net's own pad; it can never be a foreign touch"
        );
        assert!(
            foreign.iter().any(|p| p.distance(sig) < 0.5),
            "SIG is a genuinely different node on the same part and must stay foreign"
        );
    }

    /// The exemption is scoped to ONE symbol. Two different parts' pins landing
    /// on one point is a placement short, not a gang, and must still be
    /// refused — otherwise #579's fix would quietly license welding two nets
    /// together through overlapping symbols.
    #[test]
    fn a_coincident_pin_on_another_symbol_stays_foreign_579() {
        let mut editor = SchematicEditor::default();
        let j1 = ganged_power_symbol("J1", Pos2::new(0.0, 0.0));
        let gang = symbol_pin_world(&j1, "GANG_A");
        let own = vec![PinEndpoint::of(&j1, "GANG_A")];
        // A second part placed so that its own GANG_A lands exactly on J1's.
        let j2 = ganged_power_symbol("J2", Pos2::new(0.0, 0.0));
        assert_eq!(symbol_pin_world(&j2, "GANG_A"), gang);
        editor.symbols.push(j1);
        editor.symbols.push(j2);

        assert!(
            editor
                .copper_planner()
                .foreign_pin_positions(&own)
                .iter()
                .any(|p| p.distance(gang) < 0.5),
            "a DIFFERENT part's pin sitting on our pin is a short, not a gang"
        );
    }

    /// End to end at the mutation boundary: a by-name rail whose pin has ganged
    /// siblings must terminate, not refuse.
    #[test]
    fn a_rail_terminal_on_a_ganged_pad_is_not_refused_579() {
        let mut editor = SchematicEditor::default();
        let j1 = ganged_power_symbol("J1", Pos2::new(0.0, 0.0));
        let endpoint = PinEndpoint::of(&j1, "GANG_A");
        editor.symbols.push(j1);

        let connected = editor.push_generated_net(vec![endpoint], "VBUS".into());
        let warnings = editor.take_generated_warnings();
        assert!(
            warnings.is_empty(),
            "a ganged pad is terminable; the pass refused it: {warnings:?}"
        );
        assert_eq!(connected, 1);
        assert!(
            editor.power_symbols.iter().any(|p| p.name == "VBUS"),
            "the rail must land a power symbol"
        );
    }

    fn wire_endpoint_touches(editor: &SchematicEditor, point: Pos2) -> bool {
        editor
            .wire_segments
            .iter()
            .any(|seg| seg.start.distance(point) < 0.01 || seg.end.distance(point) < 0.01)
    }

    fn wire_segments_touch(a: &WireSegment, b: &WireSegment) -> bool {
        a.start.distance(b.start) <= VERTEX_JOIN_EPS
            || a.start.distance(b.end) <= VERTEX_JOIN_EPS
            || a.end.distance(b.start) <= VERTEX_JOIN_EPS
            || a.end.distance(b.end) <= VERTEX_JOIN_EPS
    }

    fn segment_touches_point(seg: &WireSegment, point: Pos2) -> bool {
        seg.start.distance(point) <= VERTEX_JOIN_EPS || seg.end.distance(point) <= VERTEX_JOIN_EPS
    }

    fn wire_component_connects(editor: &SchematicEditor, a: Pos2, b: Pos2) -> bool {
        let mut stack: Vec<usize> = editor
            .wire_segments
            .iter()
            .enumerate()
            .filter_map(|(idx, seg)| segment_touches_point(seg, a).then_some(idx))
            .collect();
        let mut visited = vec![false; editor.wire_segments.len()];
        while let Some(idx) = stack.pop() {
            if visited[idx] {
                continue;
            }
            visited[idx] = true;
            let seg = &editor.wire_segments[idx];
            if segment_touches_point(seg, b) {
                return true;
            }
            for (other_idx, other) in editor.wire_segments.iter().enumerate() {
                if !visited[other_idx] && wire_segments_touch(seg, other) {
                    stack.push(other_idx);
                }
            }
        }
        false
    }

    /// A part whose pins are on the vertical axis only, so its body straddles
    /// a horizontal run while **no pin sits on that run**. That is the shape
    /// that makes a stub cutting through it invisible to every downstream
    /// check: `touches_foreign_copper` reports electrical *contact*, and a
    /// body crossing that touches no pin and no copper is not contact.
    fn vertical_pin_symbol(ref_des: &str, pos: Pos2) -> Sym {
        Sym {
            uid: Uuid::new_v4(),
            ref_des: ref_des.to_string(),
            part_id: None,
            pos,
            rotation_deg: 0.0,
            mirror: MirrorMode::None,
            pins: vec!["T".into(), "B".into()],
            footprint_ref: None,
            symbol_id: Some("Test:VerticalPins".into()),
            pin_layout: vec![("T".into(), 0.0, -GRID_PX), ("B".into(), 0.0, GRID_PX)],
            pin_electrical: std::collections::HashMap::new(),
            value: "U".into(),
            fields: BTreeMap::new(),
        }
    }

    /// tokito#667 Phase 2 — a by-name terminal stub is generated copper like
    /// every other run, so it must go through the same obstacle-aware core
    /// router (`generated_route`) the trunk/tap and MST paths use.
    ///
    /// The hand-built L this replaced was orthogonal by construction but
    /// **obstacle-blind**: it drew origin → corner → anchor whatever stood in
    /// between. Nothing downstream caught that. `separated_terminal_anchor`'s
    /// ladder only rejects a candidate on electrical *contact*, and a run
    /// straight through a body whose pins are off the run is not contact.
    #[test]
    fn by_name_stub_routes_around_a_blocking_body_667() {
        let mut editor = SchematicEditor::default();
        // U1's R pin at (240, 400) exits +x. U2's body straddles that run at
        // x ∈ [384, 416] (core derives a body from pin extents, floored at
        // ±16 — `schematic_core_adapter::symbol_body_rect`), and its two pins
        // sit at (400, 360) / (400, 440), clear of y = 400.
        editor
            .symbols
            .push(grid_pitch_symbol("U1", Pos2::new(200.0, 400.0)));
        editor
            .symbols
            .push(vertical_pin_symbol("U2", Pos2::new(400.0, 400.0)));

        // Publish before routing, exactly as production does: core's obstacle
        // index is built from the *core* sheet, so a symbol that has not been
        // committed is not an obstacle at all.
        assert!(
            editor.commit_projection(),
            "placement must publish before routing: {:?}",
            editor.last_core_error()
        );

        let u1 = editor
            .symbols
            .iter()
            .find(|s| s.ref_des == "U1")
            .expect("U1 survives the round trip")
            .clone();
        let u2 = editor
            .symbols
            .iter()
            .find(|s| s.ref_des == "U2")
            .expect("U2 survives the round trip")
            .clone();
        let origin = symbol_pin_world(&u1, "R");
        assert_eq!(origin, Pos2::new(240.0, 400.0));

        // Exactly what `defer_net_to_name` queues for a by-name pin.
        let start_pin = PinEndpoint::of(&u1, "R".to_string());
        let terminal = GeneratedTerminal {
            key: "SIG_A:U1:R".into(),
            net: "SIG_A".into(),
            net_id: Uuid::new_v4(),
            origin,
            exit: Vec2::new(1.0, 0.0),
            start_pin: Some(start_pin.clone()),
            own_pins: vec![start_pin.clone()],
            covered_pins: vec![start_pin.clone()],
            power: false,
        };
        // A far standoff on `candidates_for`'s exit ray: on grid, straight out
        // along the pin exit, on the far side of U2. `TerminalSeparator`
        // checks copper contact only, so nothing else stops the solver
        // landing here.
        let anchor = Pos2::new(560.0, 400.0);

        // Exactly the two calls `TerminalSeparator::lead_line` makes and
        // `place_generated_terminals` then draws with.
        let terminals = [terminal];
        let segments = {
            let mut separation = TerminalSeparator::new(&editor, &terminals);
            assert!(
                lp::TerminalSeparation::is_separated(&mut separation, 0, anchor, 0.0),
                "an empty sheet has no foreign copper to touch"
            );
            lp::TerminalSeparation::accept(&mut separation, 0, anchor, 0.0);
            separation.accepted.remove(0)
        };
        editor.extend_wire_segments_deduped(segments);

        assert!(
            !editor.wire_segments.is_empty(),
            "the terminal must still be stubbed — a label with no lead line \
             leaves the pin off its own net"
        );
        let body = crate::layout::layout_cleanup::body_rect(&u2);
        for seg in &editor.wire_segments {
            let (min_x, max_x) = (seg.start.x.min(seg.end.x), seg.start.x.max(seg.end.x));
            let (min_y, max_y) = (seg.start.y.min(seg.end.y), seg.start.y.max(seg.end.y));
            let crosses = min_x <= body.max.x
                && max_x >= body.min.x
                && min_y <= body.max.y
                && max_y >= body.min.y;
            assert!(
                !crosses,
                "stub {:?} -> {:?} cuts through U2's body {body:?}",
                seg.start, seg.end
            );
            assert!(
                segment_is_orthogonal(seg),
                "diagonal stub {:?} -> {:?}",
                seg.start,
                seg.end
            );
        }

        // The electrical outcome is unchanged: the copper still leaves the
        // exact pin, still reaches the exact label anchor, and is still one
        // connected run pin-anchored at the pin end.
        assert!(
            wire_endpoint_touches(&editor, origin),
            "stub must start on the pin itself, not on a rounded neighbour"
        );
        assert!(
            wire_endpoint_touches(&editor, anchor),
            "stub must reach the label anchor"
        );
        assert!(
            wire_component_connects(&editor, origin, anchor),
            "stub must be one connected run from pin to label"
        );
        assert!(
            editor
                .wire_segments
                .iter()
                .any(|seg| seg.start_pin.as_ref() == Some(&start_pin)),
            "the pin end must keep its anchor"
        );
    }

    /// tokito#667 Phase 4 — the separation veto must see the lead lines its
    /// OWN batch has already seated.
    ///
    /// While the electrical check was `separated_terminal_anchor` it got this
    /// for free: it ran interleaved with the drawing, once per terminal, so
    /// terminal *k* was tested against the copper terminals 0..k-1 had already
    /// put on the sheet. Moving the check inside `place_labels` all but
    /// invites losing that — the solver runs to completion before anything is
    /// drawn, so the obvious implementation tests every candidate against a
    /// snapshot taken before the batch started. The first attempt at this
    /// collapse did exactly that and merged VBUS into CC1 on the golden
    /// fixture.
    ///
    /// The property is asserted directly rather than through a drawing,
    /// because a drawing that reproduces it is a coincidence of one fixture:
    /// the same anchor must be separated *before* a neighbouring terminal is
    /// seated and refused *after*, with nothing else changing.
    #[test]
    fn separation_sees_lead_lines_seated_earlier_in_the_same_batch_667() {
        let mut editor = SchematicEditor::default();
        editor
            .symbols
            .push(grid_pitch_symbol("U1", Pos2::new(200.0, 400.0)));
        editor
            .symbols
            .push(grid_pitch_symbol("U2", Pos2::new(360.0, 560.0)));
        assert!(
            editor.commit_projection(),
            "placement must publish before routing: {:?}",
            editor.last_core_error()
        );

        let terminal = |editor: &SchematicEditor, ref_des: &str, pin: &str, exit: Vec2| {
            let sym = editor
                .symbols
                .iter()
                .find(|s| s.ref_des == ref_des)
                .expect("symbol present")
                .clone();
            let endpoint = PinEndpoint::of(&sym, pin.to_string());
            GeneratedTerminal {
                key: format!("{ref_des}:{pin}"),
                net: format!("NET_{ref_des}"),
                net_id: Uuid::new_v4(),
                origin: symbol_pin_world(&sym, pin),
                exit,
                start_pin: Some(endpoint.clone()),
                own_pins: vec![endpoint.clone()],
                covered_pins: vec![endpoint],
                power: false,
            }
        };
        // U1.R leaves +x along y = 400; U2.T leaves -y along x = 360. Their
        // lead lines are perpendicular and meet at (360, 400) — an endpoint of
        // U2's, sitting squarely on the interior of U1's, which is the
        // `infer_junctions` T that merges two nets.
        let terminals = [
            terminal(&editor, "U1", "R", Vec2::new(1.0, 0.0)),
            terminal(&editor, "U2", "T", Vec2::new(0.0, -1.0)),
        ];
        assert_eq!(terminals[0].origin, Pos2::new(240.0, 400.0));
        assert_eq!(terminals[1].origin, Pos2::new(360.0, 520.0));
        let first = Pos2::new(440.0, 400.0);
        let second = Pos2::new(360.0, 400.0);

        let mut separation = TerminalSeparator::new(&editor, &terminals);
        assert!(
            lp::TerminalSeparation::is_separated(&mut separation, 1, second, 270.0),
            "nothing is on the sheet yet, so U2's terminal is free to land here"
        );
        lp::TerminalSeparation::accept(&mut separation, 0, first, 0.0);
        assert!(
            !lp::TerminalSeparation::is_separated(&mut separation, 1, second, 270.0),
            "U1's lead line now runs through {second:?}; landing U2's terminal on it \
             joins two nets, and a veto that cannot see this batch's own copper is \
             no veto at all"
        );
    }

    /// AI-apply regression: by-name nets stub off every pin, and those raw
    /// stubs bypass the core router. With an off-grid pin, snapping both
    /// stub-end axes produced a diagonal edge and core rejected the whole
    /// projection (NonOrthogonalEdge), so "Apply selected" silently no-oped.
    #[test]
    fn by_name_net_stubs_stay_orthogonal_for_off_grid_pins() {
        let mut editor = SchematicEditor::default();
        // Deliberately off-grid symbol position → off-grid pin world coords.
        let sym = four_side_symbol("U1", Pos2::new(37.3, 41.9));
        let uid = sym.uid;
        editor.symbols.push(sym);
        let endpoints: Vec<PinEndpoint> = ["L", "R", "T", "B"]
            .into_iter()
            .map(|pin| PinEndpoint {
                sym_uid: uid,
                ref_des: "U1".into(),
                pin_name: pin.into(),
            })
            .collect();

        // "GND" classifies as a power net → connect_net_by_name stub path.
        let connected = editor.push_generated_net(endpoints, "GND".into());
        assert_eq!(connected, 4);
        assert!(!editor.wire_segments.is_empty());
        for seg in &editor.wire_segments {
            let dx = (seg.start.x - seg.end.x).abs();
            let dy = (seg.start.y - seg.end.y).abs();
            assert!(
                dx < f32::EPSILON || dy < f32::EPSILON,
                "diagonal stub {:?} -> {:?}",
                seg.start,
                seg.end
            );
        }
    }

    #[test]
    fn discard_pending_projection_only_removes_matching_snapshot() {
        let mut editor = SchematicEditor::default();
        let original = editor.snapshot();
        editor.before_edit();
        assert!(editor.pending_edit_snapshot.is_some());

        editor
            .symbols
            .push(four_side_symbol("U1", Pos2::new(40.0, 40.0)));
        let changed = editor.snapshot();
        editor.discard_last_undo_snapshot_if(&changed);
        assert!(editor.pending_edit_snapshot.is_some());

        editor.discard_last_undo_snapshot_if(&original);
        assert!(editor.pending_edit_snapshot.is_none());
    }

    #[test]
    fn select_all_delete_clears_every_canvas_item() {
        let mut editor = SchematicEditor::default();
        editor
            .symbols
            .push(four_side_symbol("U1", Pos2::new(40.0, 40.0)));
        editor.wire_segments.push(WireSegment::new(
            Pos2::new(0.0, 0.0),
            Pos2::new(80.0, 0.0),
            "N",
        ));
        editor.net_labels.push(NetLabel {
            kicad_global_scope: false,
            text_height_nm: None,
            shape: None,
            id: Uuid::new_v4(),
            name: "N".into(),
            pos: Pos2::new(80.0, 0.0),
            kind: crate::models::NetLabelKind::Local,
            rotation_deg: 0.0,
            anchor: None,
        });
        editor.junctions.push(Junction::at(Pos2::new(40.0, 0.0)));
        editor.no_connects.push(NoConnect {
            id: Uuid::new_v4(),
            pos: Pos2::new(120.0, 0.0),
        });
        editor.power_symbols.push(PowerSymbol {
            id: Uuid::new_v4(),
            name: "VCC".into(),
            pos: Pos2::new(160.0, 0.0),
            anchor: None,
        });
        editor.text_items.push(TextItem {
            id: Uuid::new_v4(),
            text: "note".into(),
            pos: Pos2::new(200.0, 0.0),
            rotation_deg: 0.0,
            layout: None,
        });
        editor.bus_paths.push(BusPathProj {
            id: Uuid::new_v4(),
            name: "DATA[0..3]".into(),
            edges: vec![BusEdgeProj {
                id: Uuid::new_v4(),
                start: Pos2::new(0.0, 80.0),
                end: Pos2::new(80.0, 80.0),
            }],
        });
        editor.erc_markers.push(ErcMarkerOnCanvas {
            code: "ERC_TEST".into(),
            message: "marker".into(),
            severity: "warning".into(),
            position: Pos2::new(240.0, 0.0),
            instance_ref: None,
            net_name: None,
        });

        editor.select_all();

        assert_eq!(editor.selection_count(), 9);
        assert!(editor
            .selected_net_labels
            .contains(&editor.net_labels[0].id));
        assert!(editor.selected_junctions.contains(&editor.junctions[0].id));
        assert!(editor
            .selected_no_connects
            .contains(&editor.no_connects[0].id));
        assert!(editor
            .selected_power_symbols
            .contains(&editor.power_symbols[0].id));
        assert!(editor
            .selected_text_items
            .contains(&editor.text_items[0].id));
        assert!(editor.selected_bus_paths.contains(&editor.bus_paths[0].id));
        assert!(editor.selected_erc_markers.contains(&0));

        assert!(editor.delete_selected());

        assert!(editor.symbols.is_empty());
        assert!(editor.wire_segments.is_empty());
        assert!(editor.net_labels.is_empty());
        assert!(editor.junctions.is_empty());
        assert!(editor.no_connects.is_empty());
        assert!(editor.power_symbols.is_empty());
        assert!(editor.text_items.is_empty());
        assert!(editor.bus_paths.is_empty());
        assert!(editor.erc_markers.is_empty());
        assert_eq!(editor.selection_count(), 0);
    }

    #[test]
    fn after_a_paste_only_the_copies_are_selected() {
        let mut editor = SchematicEditor::default();
        editor
            .symbols
            .push(four_side_symbol("U1", Pos2::new(40.0, 40.0)));
        editor.wire_segments.push(WireSegment::new(
            Pos2::new(0.0, 0.0),
            Pos2::new(80.0, 0.0),
            "N",
        ));
        editor.net_labels.push(NetLabel {
            kicad_global_scope: false,
            text_height_nm: None,
            shape: None,
            id: Uuid::new_v4(),
            name: "N".into(),
            pos: Pos2::new(80.0, 0.0),
            kind: crate::models::NetLabelKind::Local,
            rotation_deg: 0.0,
            anchor: None,
        });
        editor.select_all();
        assert!(editor.copy_selection());
        let originals = (
            editor.symbols[0].uid,
            editor.wire_segments[0].id,
            editor.net_labels[0].id,
        );

        assert_eq!(editor.paste_clipboard(), 3);

        let syms: HashSet<Uuid> = editor.symbols.iter().map(|s| s.uid).collect();
        let wires: HashSet<Uuid> = editor.wire_segments.iter().map(|w| w.id).collect();
        let labels: HashSet<Uuid> = editor.net_labels.iter().map(|l| l.id).collect();
        assert_eq!(
            editor.selected_syms,
            &syms - &HashSet::from([originals.0]),
            "symbols"
        );
        assert_eq!(
            editor.selected_segments,
            &wires - &HashSet::from([originals.1]),
            "wires"
        );
        assert_eq!(
            editor.selected_net_labels,
            &labels - &HashSet::from([originals.2]),
            "labels"
        );
        assert_eq!(editor.selection_count(), 3);
    }

    /// The inspector reads the single-selection field, as a click sets it.
    #[test]
    fn one_pasted_or_duplicated_wire_is_the_single_selection() {
        let mut editor = SchematicEditor::default();
        let wire = WireSegment::new(Pos2::new(0.0, 0.0), Pos2::new(80.0, 0.0), "N");
        let original = wire.id;
        editor.wire_segments.push(wire);
        editor.selected_segments.insert(original);
        editor.selected_segment = Some(original);
        assert!(editor.copy_selection());

        assert_eq!(editor.paste_clipboard(), 1);
        let pasted = editor.wire_segments[1].id;
        assert_eq!(editor.selected_segment, Some(pasted), "paste");

        assert_eq!(editor.duplicate_selected_symbols(Vec2::new(40.0, 0.0)), 1);
        let duplicate = editor.wire_segments[2].id;
        assert_eq!(editor.selected_segment, Some(duplicate), "duplicate");
    }

    #[test]
    fn delete_and_undo_remove_a_pasted_wire() {
        let mut editor = SchematicEditor::default();
        let wire = WireSegment::new(Pos2::new(0.0, 0.0), Pos2::new(80.0, 0.0), "N");
        let original = wire.id;
        editor.wire_segments.push(wire);
        assert!(editor.commit_projection(), "fixture must publish");
        editor.selected_segments.insert(original);
        editor.selected_segment = Some(original);
        assert!(editor.copy_selection());
        let before = editor.snapshot();

        assert_eq!(editor.paste_clipboard(), 1);
        assert!(editor.commit_projection(), "paste must publish");
        assert_eq!(editor.wire_segments.len(), 2);
        assert!(editor.delete_selected());
        assert!(editor.commit_projection(), "delete must publish");
        assert!(editor.snapshot().content_eq(&before), "delete");

        assert_eq!(editor.paste_clipboard(), 1);
        assert!(editor.commit_projection(), "paste must publish");
        editor.undo();
        assert!(editor.snapshot().content_eq(&before), "undo");
    }

    #[test]
    fn one_pasted_label_or_symbol_is_the_single_selection() {
        let mut editor = SchematicEditor::default();
        editor
            .symbols
            .push(four_side_symbol("U1", Pos2::new(40.0, 40.0)));
        let original = editor.symbols[0].uid;
        editor.selected_syms.insert(original);
        editor.selected_sym = Some(original);
        assert!(editor.copy_selection());
        assert_eq!(editor.paste_clipboard(), 1);
        assert_eq!(editor.selected_sym, Some(editor.symbols[1].uid));

        editor.clear_selection();
        editor.net_labels.push(NetLabel {
            kicad_global_scope: true,
            text_height_nm: None,
            shape: None,
            id: Uuid::new_v4(),
            name: "N".into(),
            pos: Pos2::new(80.0, 0.0),
            kind: crate::models::NetLabelKind::Local,
            rotation_deg: 0.0,
            anchor: None,
        });
        let original = editor.net_labels[0].id;
        editor.selected_net_labels.insert(original);
        editor.selected_net_label = Some(original);
        assert!(editor.copy_selection());
        assert_eq!(editor.paste_clipboard(), 1);
        assert_eq!(editor.selected_net_label, Some(editor.net_labels[1].id));
        assert!(editor.net_labels[0].kicad_global_scope);
        assert!(!editor.net_labels[1].kicad_global_scope);
    }

    #[test]
    fn a_paste_of_every_kind_selects_exactly_the_copies() {
        let mut editor = SchematicEditor::default();
        editor
            .symbols
            .push(four_side_symbol("U1", Pos2::new(40.0, 40.0)));
        editor.wire_segments.push(WireSegment::new(
            Pos2::new(0.0, 0.0),
            Pos2::new(80.0, 0.0),
            "N",
        ));
        editor.net_labels.push(NetLabel {
            kicad_global_scope: false,
            text_height_nm: None,
            shape: None,
            id: Uuid::new_v4(),
            name: "N".into(),
            pos: Pos2::new(80.0, 0.0),
            kind: crate::models::NetLabelKind::Local,
            rotation_deg: 0.0,
            anchor: None,
        });
        editor.junctions.push(Junction::at(Pos2::new(40.0, 0.0)));
        editor.no_connects.push(NoConnect {
            id: Uuid::new_v4(),
            pos: Pos2::new(120.0, 0.0),
        });
        editor.power_symbols.push(PowerSymbol {
            id: Uuid::new_v4(),
            name: "VCC".into(),
            pos: Pos2::new(160.0, 0.0),
            anchor: None,
        });
        editor.text_items.push(TextItem {
            id: Uuid::new_v4(),
            text: "note".into(),
            pos: Pos2::new(200.0, 0.0),
            rotation_deg: 0.0,
            layout: None,
        });
        let bus = Uuid::new_v4();
        editor.bus_paths.push(BusPathProj {
            id: bus,
            name: "DATA[0..3]".into(),
            edges: vec![BusEdgeProj {
                id: Uuid::new_v4(),
                start: Pos2::new(0.0, 80.0),
                end: Pos2::new(80.0, 80.0),
            }],
        });
        editor.bus_entries.push(BusEntryProj {
            id: Uuid::new_v4(),
            bus,
            member: "DATA0".into(),
            bus_point: Pos2::new(40.0, 80.0),
            wire_point: Pos2::new(40.0, 60.0),
        });
        editor.select_all();
        assert!(editor.copy_selection());
        assert_eq!(editor.clipboard.as_ref().map(CanvasClipboard::len), Some(9));

        assert_eq!(editor.paste_clipboard(), 9);

        macro_rules! copy_selected {
            ($items:ident, $selected:ident, $id:ident) => {
                assert_eq!(editor.$items.len(), 2, stringify!($items));
                assert_eq!(
                    editor.$selected,
                    HashSet::from([editor.$items[1].$id]),
                    stringify!($items)
                );
            };
        }
        copy_selected!(symbols, selected_syms, uid);
        copy_selected!(wire_segments, selected_segments, id);
        copy_selected!(net_labels, selected_net_labels, id);
        copy_selected!(junctions, selected_junctions, id);
        copy_selected!(no_connects, selected_no_connects, id);
        copy_selected!(power_symbols, selected_power_symbols, id);
        copy_selected!(text_items, selected_text_items, id);
        copy_selected!(bus_paths, selected_bus_paths, id);
        copy_selected!(bus_entries, selected_bus_entries, id);
        assert_eq!(editor.selection_count(), 9);
        assert_eq!(editor.selected_segment, None, "several things");
    }

    #[test]
    fn click_routed_chain_leaves_and_enters_pin_sides() {
        let a = four_side_symbol("U1", Pos2::ZERO);
        let b = four_side_symbol("U2", Pos2::new(400.0, 0.0));
        let from = PinEndpoint::of(&a, "R");
        let to = PinEndpoint::of(&b, "L");
        let start = symbol_pin_world(&a, "R");
        let end = symbol_pin_world(&b, "L");

        let mut editor = SchematicEditor {
            symbols: vec![a, b],
            ..Default::default()
        };

        editor.start_wire_from_pin(from.clone());
        assert!(editor.append_wire_point(Pos2::new(200.0, 80.0), "N".into()));
        editor.finish_wire_at_pin(to.clone(), "N".into());

        // Core-routed geometry: the route is orthogonal, keeps both pin anchors,
        // and leaves/enters each pin on its own side (KiCad-style standoff). The
        // standoff is a point on the path, not necessarily a distinct segment —
        // the core router's `normalize` collapses colinear stubs (settle §8), so
        // these assertions are order- and segmentation-independent.
        assert!(editor.wire_segments.iter().all(segment_is_orthogonal));
        assert!(!editor.wire_chain_active());
        assert!(editor.wire_drag_from.is_none());

        // The segment anchored at R leaves horizontally to the right (its free
        // end sits at greater x than the pin) — the wire exits the pin's side.
        let r_seg = editor
            .wire_segments
            .iter()
            .find(|s| s.start_pin.as_ref() == Some(&from) || s.end_pin.as_ref() == Some(&from))
            .expect("a segment must be anchored to R");
        let (r_at, r_far) = if r_seg.start_pin.as_ref() == Some(&from) {
            (r_seg.start, r_seg.end)
        } else {
            (r_seg.end, r_seg.start)
        };
        assert_eq!(r_at, start);
        assert!((r_at.y - r_far.y).abs() < 0.5, "R must exit horizontally");
        assert!(r_far.x > r_at.x, "R must exit to the right (its pin side)");

        // The segment anchored at L is approached horizontally from the left.
        let l_seg = editor
            .wire_segments
            .iter()
            .find(|s| s.start_pin.as_ref() == Some(&to) || s.end_pin.as_ref() == Some(&to))
            .expect("a segment must be anchored to L");
        let (l_at, l_far) = if l_seg.start_pin.as_ref() == Some(&to) {
            (l_seg.start, l_seg.end)
        } else {
            (l_seg.end, l_seg.start)
        };
        assert_eq!(l_at, end);
        assert!(
            (l_at.y - l_far.y).abs() < 0.5,
            "L must be entered horizontally"
        );
        assert!(
            l_far.x < l_at.x,
            "L must be entered from the left (its pin side)"
        );
    }

    #[test]
    fn moving_vertical_pin_pair_does_not_route_through_target_pin_as_bend() {
        let a = four_side_symbol("R1", Pos2::ZERO);
        let b = four_side_symbol("R2", Pos2::new(400.0, 0.0));
        let from = PinEndpoint::of(&a, "B");
        let to = PinEndpoint::of(&b, "T");

        let mut editor = SchematicEditor {
            symbols: vec![a, b],
            ..Default::default()
        };
        editor.push_wire_between(from, to.clone(), "N".into());

        editor.symbols[1].pos = Pos2::new(400.0, 280.0);
        editor.sync_wires_after_symbol_move();

        let target = symbol_pin_world(&editor.symbols[1], "T");
        let target_endpoint_hits = editor
            .wire_segments
            .iter()
            .flat_map(|s| [(s.start, s.start_pin.as_ref()), (s.end, s.end_pin.as_ref())])
            .filter(|(p, _)| p.distance(target) < 0.01)
            .count();

        assert!(editor.wire_segments.iter().all(segment_is_orthogonal));
        assert_eq!(
            target_endpoint_hits, 1,
            "target pin should only appear at the final anchored endpoint"
        );
        assert_eq!(
            editor.wire_segments.last().and_then(|s| s.end_pin.as_ref()),
            Some(&to)
        );
    }

    #[test]
    fn generated_far_multi_pin_net_connects_by_name() {
        // Pins span well beyond FAR_NET_SPAN_GRIDS, so this connects BY NAME
        // (#160 Phase 1): each pin gets a short stub + a Global net label — no
        // cross-sheet wire, no hub junction floating in empty space.
        let far = FAR_NET_SPAN_GRIDS * GRID_PX * 2.0;
        let a = four_side_symbol("U1", Pos2::ZERO);
        let b = four_side_symbol("U2", Pos2::new(far, 0.0));
        let c = four_side_symbol("U3", Pos2::new(far / 2.0, far / 2.0));
        let mut editor = SchematicEditor {
            symbols: vec![a, b, c],
            ..Default::default()
        };
        let endpoints = vec![
            PinEndpoint::of(&editor.symbols[0], "R"),
            PinEndpoint::of(&editor.symbols[1], "L"),
            PinEndpoint::of(&editor.symbols[2], "T"),
            PinEndpoint::of(&editor.symbols[0], "L"),
        ];

        let routed = editor.push_generated_net(endpoints.clone(), "N".into());

        assert_eq!(routed, endpoints.len());
        assert!(editor.wire_segments.iter().all(segment_is_orthogonal));
        assert_eq!(
            editor.net_labels.len(),
            endpoints.len(),
            "by-name net: one Global label per pin"
        );
        assert!(
            editor.junctions.is_empty(),
            "by-name net should create no hub junctions"
        );
        for endpoint in endpoints {
            assert!(
                editor.wire_segments.iter().any(|seg| {
                    seg.start_pin.as_ref() == Some(&endpoint)
                        || seg.end_pin.as_ref() == Some(&endpoint)
                }),
                "each pin keeps a stub anchored to it: {endpoint:?}"
            );
        }
    }

    /// tokito#669 — the reported defect, reproduced.
    ///
    /// A by-name net gives every pin a stub and a Global label solved for that
    /// pin. Then the pin's geometry changes underneath it: this is the
    /// hosted-catalog enrichment shape (`App::enrich_symbols_from_library`
    /// rewrites `pin_layout` from a library that streamed in late, then runs
    /// `sync_wires_after_symbol_move` → `finish_symbol_move` →
    /// `commit_projection`). The stub's pin end follows the pin, because
    /// `WireSegment` has carried `start_pin`/`end_pin` since the beginning.
    /// Before this fix the label carried nothing, so it stayed at the old
    /// coordinate while the copper it names walked away — "labels stranded in
    /// empty space while the copper moved".
    ///
    /// Asserted on geometry, not on "the field is populated": the label must
    /// have MOVED, by the same delta as its pin, and must still be exactly on
    /// the stub end that carries it (core binds a label to a net by exact
    /// position coincidence — `ConnectivitySnapshot::attach_names` — so a
    /// label that stops coinciding with its copper stops naming the net).
    #[test]
    fn label_follows_its_pin_when_pin_geometry_shifts_669() {
        let far = FAR_NET_SPAN_GRIDS * GRID_PX * 2.0;
        let mut editor = SchematicEditor {
            symbols: vec![
                four_side_symbol("U1", Pos2::ZERO),
                four_side_symbol("U2", Pos2::new(far, 0.0)),
                four_side_symbol("U3", Pos2::new(far / 2.0, far / 2.0)),
            ],
            ..Default::default()
        };
        let endpoints = vec![
            PinEndpoint::of(&editor.symbols[0], "R"),
            PinEndpoint::of(&editor.symbols[1], "L"),
            PinEndpoint::of(&editor.symbols[2], "T"),
            PinEndpoint::of(&editor.symbols[0], "L"),
        ];
        assert_eq!(editor.push_generated_net(endpoints.clone(), "N".into()), 4);
        assert_eq!(editor.net_labels.len(), 4, "by-name net: one label per pin");
        assert!(editor.commit_projection());

        // Re-projection reorders `editor.symbols`, so every lookup from here
        // on is by refdes, never by index.
        let u1 = |editor: &SchematicEditor| {
            editor
                .symbols
                .iter()
                .position(|s| s.ref_des == "U1")
                .expect("U1 survives")
        };

        let anchored: Vec<(Uuid, Pos2)> = editor
            .net_labels
            .iter()
            .filter(|label| {
                label
                    .anchor
                    .as_ref()
                    .is_some_and(|a| a.pin.ref_des == "U1" && a.pin.pin_name == "R")
            })
            .map(|label| (label.id, label.pos))
            .collect();
        assert_eq!(
            anchored.len(),
            1,
            "the by-name pass must anchor U1:R's label to the pin it was solved for"
        );
        let (label_id, before) = anchored[0];
        let pin_before = symbol_pin_world(&editor.symbols[u1(&editor)], "R");

        // Enrichment: a late library gives U1 a wider body, so pin "R" moves
        // relative to the symbol origin. Expressed as a pin_layout rewrite —
        // the same thing `apply_pin_layout_decision` does — not a symbol move,
        // because a symbol move is the case core's own reroute already covers.
        let shift = GRID_PX * 3.0;
        let moved: HashSet<Uuid> = editor.symbols.iter().map(|s| s.uid).collect();
        editor.prepare_wires_for_symbol_move(&moved);
        let idx = u1(&editor);
        for (name, x, _) in &mut editor.symbols[idx].pin_layout {
            if name == "R" {
                *x += shift;
            }
        }
        // `sync_wires_after_symbol_move` is the single re-anchor authority
        // (tokito#667 Phase 2); `commit_projection` is the full validated
        // publish enrichment ends on. `finish_symbol_move` is deliberately not
        // in this bracket: it emits only move/rotate/mirror commands, so a
        // pin-layout-only change produces none and it re-projects the change
        // straight back out again.
        editor.sync_wires_after_symbol_move();
        assert!(editor.commit_projection());

        let pin_after = symbol_pin_world(&editor.symbols[u1(&editor)], "R");
        assert_eq!(
            pin_after - pin_before,
            Vec2::new(shift, 0.0),
            "fixture precondition: the pin must actually have moved"
        );
        let after = editor
            .net_labels
            .iter()
            .find(|label| label.id == label_id)
            .expect("the label survives the commit")
            .pos;
        assert_eq!(
            after - before,
            pin_after - pin_before,
            "the label must follow its pin by exactly the pin's delta; it stayed \
             at {before:?} while the pin moved to {pin_after:?}"
        );
        assert!(
            editor
                .wire_segments
                .iter()
                .any(|seg| seg.start == after || seg.end == after),
            "the label must still sit exactly on a copper endpoint, or it stops \
             naming the net: label at {after:?}"
        );
    }

    #[test]
    fn moving_generated_multi_pin_net_keeps_branches_orthogonal() {
        let a = four_side_symbol("U1", Pos2::ZERO);
        let b = four_side_symbol("U2", Pos2::new(480.0, 0.0));
        let c = four_side_symbol("U3", Pos2::new(240.0, 240.0));
        let mut editor = SchematicEditor {
            symbols: vec![a, b, c],
            ..Default::default()
        };
        let moved_endpoint = PinEndpoint::of(&editor.symbols[2], "T");
        let endpoints = vec![
            PinEndpoint::of(&editor.symbols[0], "R"),
            PinEndpoint::of(&editor.symbols[1], "L"),
            moved_endpoint.clone(),
        ];
        editor.push_generated_net(endpoints, "N".into());

        editor.symbols[2].pos = Pos2::new(240.0, 400.0);
        editor.sync_wires_after_symbol_move();

        let moved_pin = symbol_pin_world(&editor.symbols[2], "T");
        assert!(editor.wire_segments.iter().all(segment_is_orthogonal));
        assert!(
            editor.wire_segments.iter().any(|seg| {
                (seg.start_pin.as_ref() == Some(&moved_endpoint)
                    && seg.start.distance(moved_pin) < 0.01)
                    || (seg.end_pin.as_ref() == Some(&moved_endpoint)
                        && seg.end.distance(moved_pin) < 0.01)
            }),
            "moved endpoint should remain attached to its pin"
        );
    }

    #[test]
    fn moving_symbol_over_open_wire_endpoint_does_not_latch_route() {
        let mut sym = four_side_symbol("D1", Pos2::ZERO);
        sym.pin_layout = vec![("A".into(), pin_pitch_world(), 0.0)];
        sym.pins = vec!["A".into()];
        let mut editor = SchematicEditor {
            symbols: vec![sym],
            ..Default::default()
        };
        let original_pin = symbol_pin_world(&editor.symbols[0], "A");
        let open_endpoint = Pos2::new(original_pin.x + GRID_PX * 4.0, original_pin.y);
        editor.wire_segments.push(WireSegment::new(
            open_endpoint + Vec2::new(0.0, GRID_PX * 2.0),
            open_endpoint,
            "N",
        ));

        editor.prepare_wires_for_symbol_move(&sym_ids(&editor, &["D1"]));
        editor.symbols[0].pos =
            snap_world_pos(editor.symbols[0].pos + (open_endpoint - original_pin));
        editor.sync_wires_after_symbol_move();
        editor.refresh_wire_connectivity();
        let endpoint = PinEndpoint::of(&editor.symbols[0], "A");
        assert!(symbol_pin_world(&editor.symbols[0], "A").distance(open_endpoint) < 0.01);
        assert!(wire_endpoint_touches(&editor, open_endpoint));
        assert!(
            editor.wire_segments.iter().all(|seg| {
                seg.start_pin.as_ref() != Some(&endpoint) && seg.end_pin.as_ref() != Some(&endpoint)
            }),
            "hovering a moved symbol over a free route endpoint must not create a pin anchor"
        );

        editor.symbols[0].pos =
            snap_world_pos(editor.symbols[0].pos + Vec2::new(GRID_PX * 2.0, 0.0));
        editor.sync_wires_after_symbol_move();
        editor.finish_symbol_move();
        assert!(wire_endpoint_touches(&editor, open_endpoint));
        assert!(
            editor.wire_segments.iter().all(|seg| {
                seg.start_pin.as_ref() != Some(&endpoint) && seg.end_pin.as_ref() != Some(&endpoint)
            }),
            "the free route endpoint must stay put after the symbol moves away"
        );
    }

    #[test]
    fn wire_chain_from_named_terminal_uses_terminal_net() {
        let mut editor = SchematicEditor::default();

        editor.start_wire_from_named_terminal(Pos2::ZERO, "GND".into());
        assert_eq!(editor.inherited_wire_net(), "GND");

        let net = editor.inherited_wire_net();
        assert!(editor.append_wire_point(Pos2::new(GRID_PX * 2.0, 0.0), net));

        assert!(editor.wire_segments.iter().all(|seg| seg.net == "GND"));
    }

    #[test]
    fn ending_wire_chain_on_named_terminal_retags_previous_bends() {
        let mut editor = SchematicEditor::default();

        editor.start_wire_from_point(Pos2::ZERO);
        assert!(editor.append_wire_point(Pos2::new(GRID_PX * 2.0, 0.0), "NET".into()));
        assert!(editor.append_wire_point(Pos2::new(GRID_PX * 3.0, GRID_PX), "GND".into()));
        editor.retag_wire_chain_net("GND");

        assert!(editor.wire_segments.iter().all(|seg| seg.net == "GND"));
    }

    #[test]
    fn finishing_symbol_to_named_terminal_survives_wire_cancel() {
        let mut sym = four_side_symbol("D1", Pos2::ZERO);
        sym.pin_layout = vec![("A".into(), pin_pitch_world(), 0.0)];
        sym.pins = vec!["A".into()];
        let mut editor = SchematicEditor {
            symbols: vec![sym],
            ..Default::default()
        };
        let endpoint = PinEndpoint::of(&editor.symbols[0], "A");
        let pin = symbol_pin_world(&editor.symbols[0], "A");
        let ground = Pos2::new(pin.x + GRID_PX * 3.0, pin.y + GRID_PX * 3.0);

        editor.start_wire_from_pin(endpoint.clone());
        editor.finish_wire_at_named_terminal(ground, "GND".into());
        let committed_len = editor.wire_segments.len();

        editor.cancel_wire_tool();

        assert_eq!(
            editor.wire_segments.len(),
            committed_len,
            "Esc should not discard a chain once it finishes at a named terminal"
        );
        assert!(editor.wire_segments.iter().all(segment_is_orthogonal));
        assert!(editor.wire_segments.iter().all(|seg| seg.net == "GND"));
        assert!(
            wire_component_connects(&editor, pin, ground),
            "symbol pin should remain wired to the named terminal"
        );
        assert!(
            editor
                .wire_segments
                .iter()
                .any(|seg| seg.start_pin.as_ref() == Some(&endpoint)
                    || seg.end_pin.as_ref() == Some(&endpoint)),
            "committed route should keep the symbol pin anchor"
        );
    }

    #[test]
    fn dragging_power_symbol_keeps_interactive_symbol_route_attached() {
        let mut sym = four_side_symbol("D1", Pos2::ZERO);
        sym.pin_layout = vec![("A".into(), pin_pitch_world(), 0.0)];
        sym.pins = vec!["A".into()];
        let mut editor = SchematicEditor {
            symbols: vec![sym],
            ..Default::default()
        };
        let endpoint = PinEndpoint::of(&editor.symbols[0], "A");
        let pin = symbol_pin_world(&editor.symbols[0], "A");
        let ground = Pos2::new(pin.x + GRID_PX * 3.0, pin.y + GRID_PX * 3.0);
        editor.power_symbols.push(PowerSymbol {
            id: Uuid::new_v4(),
            name: "GND".into(),
            pos: ground,
            anchor: None,
        });

        editor.start_wire_from_pin(endpoint.clone());
        editor.finish_wire_at_named_terminal(ground, "GND".into());
        editor.refresh_wire_connectivity();
        assert!(wire_endpoint_touches(&editor, ground));

        let target = AnnotationDragTarget::PowerSymbol(0);
        editor.select_annotation_target(target, false);
        editor.dragging_annotation = Some(target);
        editor.drag_annotation_by_delta(target, Vec2::new(0.0, GRID_PX * 2.0));

        let expected = ground + Vec2::new(0.0, GRID_PX * 2.0);
        assert!(editor.power_symbols[0].pos.distance(expected) < 0.01);
        // Settle-at-commit (plan §3/§8): the terminal follows the pointer during
        // the drag while its wire stays put; the orthogonal route is rebuilt via
        // the core engine at release, so only post-commit geometry is asserted.

        editor.finish_annotation_drag(target);

        assert!(editor.power_symbols[0].pos.distance(expected) < 0.01);
        assert!(editor.wire_segments.iter().all(segment_is_orthogonal));
        assert!(wire_endpoint_touches(&editor, expected));
        assert!(
            wire_component_connects(&editor, pin, expected),
            "symbol pin should remain routed to the moved power terminal"
        );
        assert!(editor.wire_segments.iter().all(|seg| seg.net == "GND"));
    }

    #[test]
    fn dragging_power_symbol_up_keeps_interactive_symbol_route_attached() {
        let mut sym = four_side_symbol("D1", Pos2::ZERO);
        sym.pin_layout = vec![("A".into(), pin_pitch_world(), 0.0)];
        sym.pins = vec!["A".into()];
        let mut editor = SchematicEditor {
            symbols: vec![sym],
            ..Default::default()
        };
        let endpoint = PinEndpoint::of(&editor.symbols[0], "A");
        let pin = symbol_pin_world(&editor.symbols[0], "A");
        let ground = Pos2::new(pin.x + GRID_PX * 3.0, pin.y + GRID_PX * 3.0);
        editor.power_symbols.push(PowerSymbol {
            id: Uuid::new_v4(),
            name: "GND".into(),
            pos: ground,
            anchor: None,
        });

        editor.start_wire_from_pin(endpoint);
        editor.finish_wire_at_named_terminal(ground, "GND".into());
        editor.refresh_wire_connectivity();
        assert!(wire_endpoint_touches(&editor, ground));

        let target = AnnotationDragTarget::PowerSymbol(0);
        editor.select_annotation_target(target, false);
        editor.dragging_annotation = Some(target);
        editor.drag_annotation_by_delta(target, Vec2::new(0.0, -GRID_PX * 4.0));

        let expected = ground + Vec2::new(0.0, -GRID_PX * 4.0);
        assert!(editor.power_symbols[0].pos.distance(expected) < 0.01);
        // Settle-at-commit (plan §3/§8): mid-drag route not asserted.

        editor.finish_annotation_drag(target);

        assert!(editor.power_symbols[0].pos.distance(expected) < 0.01);
        assert!(editor.wire_segments.iter().all(segment_is_orthogonal));
        assert!(wire_endpoint_touches(&editor, expected));
        assert!(
            wire_component_connects(&editor, pin, expected),
            "symbol pin should remain routed to the upward-moved power terminal"
        );
        assert!(editor.wire_segments.iter().all(|seg| seg.net == "GND"));
    }

    #[test]
    fn dragging_power_symbol_materializes_wire_interior_anchor() {
        let mut editor = SchematicEditor::default();
        let old_power = Pos2::new(GRID_PX * 2.0, GRID_PX * 2.0);
        editor.wire_segments.push(WireSegment::new(
            Pos2::new(0.0, old_power.y),
            Pos2::new(GRID_PX * 4.0, old_power.y),
            "GND",
        ));
        editor.power_symbols.push(PowerSymbol {
            id: Uuid::new_v4(),
            name: "GND".into(),
            pos: old_power,
            anchor: None,
        });
        let target = AnnotationDragTarget::PowerSymbol(0);

        editor.select_annotation_target(target, false);
        editor.dragging_annotation = Some(target);
        editor.drag_annotation_by_delta(target, Vec2::new(GRID_PX, GRID_PX));

        let expected = old_power + Vec2::new(GRID_PX, GRID_PX);
        assert!(editor.power_symbols[0].pos.distance(expected) < 0.01);
        // Settle-at-commit (plan §3/§8): mid-drag route not asserted.

        editor.finish_annotation_drag(target);

        assert!(editor.power_symbols[0].pos.distance(expected) < 0.01);
        assert!(editor.wire_segments.iter().all(segment_is_orthogonal));
        assert!(wire_endpoint_touches(&editor, expected));
    }

    #[test]
    fn dragging_power_symbol_repairs_nearby_stale_endpoint() {
        let mut editor = SchematicEditor::default();
        let old_power = Pos2::new(GRID_PX * 2.0, GRID_PX * 2.0);
        let stale_endpoint = old_power + Vec2::new(0.0, 10.0);
        editor.wire_segments.push(WireSegment::new(
            Pos2::new(0.0, stale_endpoint.y),
            stale_endpoint,
            "GND",
        ));
        editor.power_symbols.push(PowerSymbol {
            id: Uuid::new_v4(),
            name: "GND".into(),
            pos: old_power,
            anchor: None,
        });
        let target = AnnotationDragTarget::PowerSymbol(0);

        editor.select_annotation_target(target, false);
        editor.dragging_annotation = Some(target);
        editor.drag_annotation_by_delta(target, Vec2::new(GRID_PX, 0.0));

        let expected = old_power + Vec2::new(GRID_PX, 0.0);
        assert!(editor.power_symbols[0].pos.distance(expected) < 0.01);
        // Settle-at-commit (plan §3/§8): mid-drag route not asserted.

        editor.finish_annotation_drag(target);

        assert!(editor.power_symbols[0].pos.distance(expected) < 0.01);
        assert!(editor.wire_segments.iter().all(segment_is_orthogonal));
        assert!(wire_endpoint_touches(&editor, expected));
    }

    #[test]
    fn dragging_power_symbol_up_repairs_stale_body_endpoint() {
        let mut editor = SchematicEditor::default();
        let old_power = Pos2::new(GRID_PX * 3.0, GRID_PX * 3.0);
        let stale_endpoint = old_power + Vec2::new(0.0, GRID_PX * 0.75);
        editor.wire_segments.push(WireSegment::new(
            Pos2::new(GRID_PX, stale_endpoint.y),
            stale_endpoint,
            "GND",
        ));
        editor.power_symbols.push(PowerSymbol {
            id: Uuid::new_v4(),
            name: "GND".into(),
            pos: old_power,
            anchor: None,
        });
        let target = AnnotationDragTarget::PowerSymbol(0);

        editor.select_annotation_target(target, false);
        editor.dragging_annotation = Some(target);
        editor.drag_annotation_by_delta(target, Vec2::new(0.0, -GRID_PX));

        let expected = old_power + Vec2::new(0.0, -GRID_PX);
        assert!(editor.power_symbols[0].pos.distance(expected) < 0.01);
        // Settle-at-commit (plan §3/§8): mid-drag route not asserted.

        editor.finish_annotation_drag(target);

        assert!(editor.power_symbols[0].pos.distance(expected) < 0.01);
        assert!(editor.wire_segments.iter().all(segment_is_orthogonal));
        assert!(wire_endpoint_touches(&editor, expected));
    }

    #[test]
    fn dragging_power_route_over_unrelated_crossing_does_not_latch() {
        let mut sym = four_side_symbol("D1", Pos2::ZERO);
        sym.pin_layout = vec![("A".into(), pin_pitch_world(), 0.0)];
        sym.pins = vec!["A".into()];
        let mut editor = SchematicEditor {
            symbols: vec![sym],
            ..Default::default()
        };
        let endpoint = PinEndpoint::of(&editor.symbols[0], "A");
        let pin = symbol_pin_world(&editor.symbols[0], "A");
        let crossing = Pos2::new(pin.x + GRID_PX * 2.0, pin.y);
        let unrelated_start = crossing + Vec2::new(0.0, -GRID_PX);
        let unrelated_end = crossing + Vec2::new(0.0, GRID_PX);
        editor
            .wire_segments
            .push(WireSegment::new(unrelated_start, unrelated_end, "OTHER"));
        let ground = Pos2::new(pin.x + GRID_PX * 4.0, pin.y + GRID_PX * 2.0);
        editor.power_symbols.push(PowerSymbol {
            id: Uuid::new_v4(),
            name: "GND".into(),
            pos: ground,
            anchor: None,
        });

        editor.start_wire_from_pin(endpoint);
        editor.finish_wire_at_named_terminal(ground, "GND".into());
        editor.refresh_wire_connectivity();

        assert!(
            !editor
                .junctions
                .iter()
                .any(|junction| junction.pos.distance(crossing) < 0.01),
            "pure wire crossings must not auto-grow junction dots"
        );
        assert!(
            editor.wire_segments.iter().any(|seg| seg.net == "OTHER"),
            "unrelated crossing route should keep its own net"
        );

        let target = AnnotationDragTarget::PowerSymbol(0);
        editor.select_annotation_target(target, false);
        editor.dragging_annotation = Some(target);
        editor.prepare_annotation_move(target);
        editor.drag_annotation_by_delta(target, Vec2::new(0.0, GRID_PX));
        editor.finish_annotation_drag(target);

        assert!(
            !editor
                .junctions
                .iter()
                .any(|junction| junction.pos.distance(crossing) < 0.01),
            "moving GND across an unrelated route should not latch onto the crossing"
        );
        assert!(
            editor.wire_segments.iter().any(|seg| seg.net == "OTHER"),
            "unrelated route should remain separate after moving the power symbol"
        );
    }

    #[test]
    fn dragging_power_symbol_reroutes_attached_stub_endpoint() {
        let mut sym = four_side_symbol("R1", Pos2::ZERO);
        sym.pin_layout = vec![("1".into(), pin_pitch_world(), 0.0)];
        sym.pins = vec!["1".into()];
        let mut editor = SchematicEditor {
            symbols: vec![sym],
            ..Default::default()
        };
        let endpoint = PinEndpoint::of(&editor.symbols[0], "1");
        editor.push_generated_net(vec![endpoint.clone()], "GND".into());
        let old_power = editor.power_symbols[0].pos;
        let target = AnnotationDragTarget::PowerSymbol(0);

        editor.select_annotation_target(target, false);
        editor.dragging_annotation = Some(target);
        editor.drag_annotation_by_delta(target, Vec2::new(GRID_PX, GRID_PX));

        let expected = old_power + Vec2::new(GRID_PX, GRID_PX);
        assert!(editor.power_symbols[0].pos.distance(expected) < 0.01);
        // Settle-at-commit (plan §3/§8): mid-drag route not asserted.

        editor.finish_annotation_drag(target);

        assert!(editor.power_symbols[0].pos.distance(expected) < 0.01);
        assert!(editor.wire_segments.iter().all(segment_is_orthogonal));
        assert!(wire_endpoint_touches(&editor, expected));
        assert!(
            editor
                .wire_segments
                .iter()
                .any(|seg| seg.start_pin.as_ref() == Some(&endpoint)
                    || seg.end_pin.as_ref() == Some(&endpoint)),
            "generated GND stub should stay pinned"
        );
    }

    #[test]
    fn dragging_net_label_reroutes_free_wire_endpoint() {
        let mut editor = SchematicEditor::default();
        let old_label = Pos2::new(80.0, 0.0);
        editor
            .wire_segments
            .push(WireSegment::new(Pos2::ZERO, old_label, "N"));
        editor.net_labels.push(NetLabel {
            kicad_global_scope: false,
            text_height_nm: None,
            shape: None,
            id: Uuid::new_v4(),
            name: "N".into(),
            pos: old_label,
            kind: crate::models::NetLabelKind::Local,
            rotation_deg: 0.0,
            anchor: None,
        });
        let target = AnnotationDragTarget::NetLabel(0);

        editor.select_annotation_target(target, false);
        editor.dragging_annotation = Some(target);
        editor.drag_annotation_by_delta(target, Vec2::new(GRID_PX, GRID_PX));

        let expected = old_label + Vec2::new(GRID_PX, GRID_PX);
        assert!(editor.net_labels[0].pos.distance(expected) < 0.01);
        // Settle-at-commit (plan §3/§8): mid-drag route not asserted.

        editor.finish_annotation_drag(target);

        assert!(editor.net_labels[0].pos.distance(expected) < 0.01);
        assert!(editor.wire_segments.iter().all(segment_is_orthogonal));
        assert!(wire_endpoint_touches(&editor, expected));
    }

    #[test]
    fn dragging_junction_materializes_and_reroutes_wire_intersections() {
        let mut editor = SchematicEditor::default();
        let old_junction = Pos2::new(80.0, 80.0);
        editor.wire_segments.push(WireSegment::new(
            Pos2::new(0.0, 80.0),
            Pos2::new(160.0, 80.0),
            "N",
        ));
        editor.wire_segments.push(WireSegment::new(
            Pos2::new(80.0, 0.0),
            Pos2::new(80.0, 160.0),
            "N",
        ));
        editor.junctions.push(Junction::at(old_junction));
        let target = AnnotationDragTarget::Junction(0);

        editor.select_annotation_target(target, false);
        editor.dragging_annotation = Some(target);
        editor.drag_annotation_by_delta(target, Vec2::new(GRID_PX, GRID_PX));

        let expected = old_junction + Vec2::new(GRID_PX, GRID_PX);
        assert!(editor.junctions[0].pos.distance(expected) < 0.01);
        // Settle-at-commit (plan §3/§8): mid-drag route not asserted.

        editor.finish_annotation_drag(target);

        assert!(editor.junctions[0].pos.distance(expected) < 0.01);
        assert!(editor.wire_segments.iter().all(segment_is_orthogonal));
        assert!(wire_endpoint_touches(&editor, expected));
    }

    #[test]
    fn placing_power_from_sidebar_snaps_to_nearby_wire_endpoint() {
        let mut editor = SchematicEditor::default();
        let endpoint = Pos2::new(160.0, 0.0);
        // Real, non-placeholder name ("N1", not the DEFAULT_NET_NAME "NET"):
        // proves the general fix (tokito#504 review round), not just the
        // narrower "wire never had any name" case. Placing a power port is
        // an explicit naming act (`SchematicEditor::apply_naming_act_at`) —
        // it renames the wire it lands on and assigns it a fresh net_id, so
        // it wins even over an already-named net, matching the deleted
        // native engine's behavior (which recomputed naming fresh every
        // refresh, always preferring power/ground-style names).
        editor
            .wire_segments
            .push(WireSegment::new(Pos2::ZERO, endpoint, "N1"));
        editor.new_wire_net = "GND".into();

        assert!(
            editor.place_sidebar_annotation(CanvasTool::Power, endpoint + Vec2::new(12.0, 10.0))
        );
        assert_eq!(editor.power_symbols.len(), 1);
        assert!(editor.power_symbols[0].pos.distance(endpoint) < 0.01);
        assert_eq!(
            editor.selected_power_symbol,
            Some(editor.power_symbols[0].id)
        );
        // Connectivity is core-authoritative post-M2 (tokito#504): a commit is
        // required before the power port's name propagates onto the wire it
        // landed on, mirroring what `interaction.rs`'s placement dispatch
        // always does right after `place_sidebar_annotation` returns true.
        // (A full projection reload keeps only the symbol and wire selection,
        // `stable_selection`, so this asserts selection before the commit.)
        assert!(editor.commit_projection());

        assert!(wire_endpoint_touches(&editor, endpoint));
        assert!(
            editor.wire_segments.iter().all(|seg| seg.net == "GND"),
            "power terminal should name the connected wire"
        );
    }

    // tokito#514 (fixed, M2 review round): a power port placed directly on a
    // bare pin with no drawn wire used to rely on core's anchor-only
    // ConnectivitySnapshot alone, which requires a wire-edge endpoint at
    // that position — a bare pin never registers as a component by itself.
    // `SchematicEditor::ensure_naming_anchor_at` now auto-stubs a real,
    // short, core-valid wire from the pin the moment a naming act lands
    // there with nothing else present, so the connection is genuinely real
    // in core's model — preserving the deleted native engine's user-visible
    // behavior (which connected on raw positional coincidence) through the
    // new single-authority architecture.
    #[test]
    fn placing_power_from_sidebar_on_pin_names_live_pin_net() {
        let sym = four_side_symbol("U1", Pos2::ZERO);
        let pin = symbol_pin_world(&sym, "R");
        let mut editor = SchematicEditor {
            symbols: vec![sym],
            ..Default::default()
        };
        editor.new_wire_net = "VCC".into();

        assert!(editor.place_sidebar_annotation(CanvasTool::Power, pin + Vec2::new(6.0, 4.0)));
        assert!(editor.commit_projection());

        let net_id = editor
            .connectivity_pin_net
            .get(&("U1".to_string(), "R".to_string()))
            .expect("power terminal should connect directly to the symbol pin");
        assert_eq!(
            editor
                .connectivity_net_names
                .get(net_id)
                .map(String::as_str),
            Some("VCC")
        );
    }

    // tokito#504 M2 review (minor): deleting a power symbol/label that
    // auto-stubbed a #514 bare-pin wire must clean up that stub too, IF it
    // is still bare — master left no wire at all for a deleted power/label
    // with no wire of its own.
    #[test]
    fn deleting_power_symbol_removes_its_still_bare_514_stub() {
        let sym = four_side_symbol("U1", Pos2::ZERO);
        let pin = symbol_pin_world(&sym, "R");
        let mut editor = SchematicEditor {
            symbols: vec![sym],
            ..Default::default()
        };
        editor.new_wire_net = "VCC".into();
        assert!(editor.place_sidebar_annotation(CanvasTool::Power, pin + Vec2::new(6.0, 4.0)));
        assert!(editor.commit_projection());
        assert_eq!(
            editor.wire_segments.len(),
            1,
            "the naming act must have auto-stubbed a wire onto the bare pin"
        );

        editor
            .selected_power_symbols
            .insert(editor.power_symbols[0].id);
        editor.selected_power_symbol = Some(editor.power_symbols[0].id);
        assert!(editor.delete_selected());

        assert!(
            editor.power_symbols.is_empty(),
            "the power symbol must be gone"
        );
        assert!(
            editor.wire_segments.is_empty(),
            "the still-bare auto-stub must be cleaned up with it, matching \
             master (which never had a wire there at all): {} segments remain",
            editor.wire_segments.len()
        );
    }

    // The opposite case: the stub was extended (a junction placed on its
    // free end, standing in for "the user built on top of it") before the
    // power symbol is deleted — it is real geometry now and must survive.
    #[test]
    fn deleting_power_symbol_keeps_an_extended_514_stub() {
        let sym = four_side_symbol("U1", Pos2::ZERO);
        let pin = symbol_pin_world(&sym, "R");
        let mut editor = SchematicEditor {
            symbols: vec![sym],
            ..Default::default()
        };
        editor.new_wire_net = "VCC".into();
        assert!(editor.place_sidebar_annotation(CanvasTool::Power, pin + Vec2::new(6.0, 4.0)));
        assert!(editor.commit_projection());
        assert_eq!(editor.wire_segments.len(), 1);
        let stub_far_end = editor.wire_segments[0].end;

        // Stand in for "the user extended it": a junction now sits on the
        // stub's free end.
        editor.junctions.push(Junction::at(stub_far_end));

        editor
            .selected_power_symbols
            .insert(editor.power_symbols[0].id);
        editor.selected_power_symbol = Some(editor.power_symbols[0].id);
        assert!(editor.delete_selected());

        assert!(editor.power_symbols.is_empty());
        assert_eq!(
            editor.wire_segments.len(),
            1,
            "a stub with something else attached to its free end is real \
             geometry now, not an orphan — it must survive the delete"
        );
    }

    #[test]
    fn junction_placement_keeps_off_grid_crossing_exact_989() {
        for crossing in [Pos2::new(-2240.0, -1017.0), Pos2::new(213.0, 347.0)] {
            for reversed in [false, true] {
                let wire_segments = vec![
                    WireSegment::new(
                        crossing - Vec2::new(80.0, 0.0),
                        crossing + Vec2::new(80.0, 0.0),
                        "A",
                    ),
                    WireSegment::new(
                        crossing - Vec2::new(0.0, 80.0),
                        crossing + Vec2::new(0.0, 80.0),
                        "B",
                    ),
                ];
                let mut editor = SchematicEditor {
                    wire_segments,
                    ..Default::default()
                };
                if reversed {
                    editor.wire_segments.reverse();
                }
                assert!(editor.place_sidebar_annotation(
                    CanvasTool::Junction,
                    crossing + Vec2::new(0.5, -0.5)
                ));
                assert_eq!(editor.junctions[0].pos, crossing);
                assert!(editor.wire_segments.iter().all(segment_is_orthogonal));
                for axis in [Vec2::X, Vec2::Y] {
                    assert!(editor.wire_segments.iter().any(|s| {
                        (s.start == crossing && (s.end - crossing).dot(axis).abs() > 1.0)
                            || (s.end == crossing && (s.start - crossing).dot(axis).abs() > 1.0)
                    }));
                }
            }
        }
    }

    #[test]
    fn annotation_projection_never_rounds_away_from_off_grid_copper_989() {
        for (start, end, pointer) in [
            (
                Pos2::new(13.0, 17.0),
                Pos2::new(173.0, 17.0),
                Pos2::new(85.0, 19.0),
            ),
            (
                Pos2::new(13.0, 17.0),
                Pos2::new(13.0, 177.0),
                Pos2::new(15.0, 89.0),
            ),
        ] {
            let seg = WireSegment::new(start, end, "SIG");
            let point = nearest_point_on_wire_segment(&seg, pointer);
            assert!(point_on_segment(point, start, end));
        }
    }

    #[test]
    fn placing_junction_from_sidebar_snaps_to_wire_interior() {
        let mut editor = SchematicEditor::default();
        let junction = Pos2::new(80.0, 0.0);
        editor.wire_segments.push(WireSegment::new(
            Pos2::new(0.0, 0.0),
            Pos2::new(160.0, 0.0),
            "N",
        ));

        assert!(
            editor.place_sidebar_annotation(CanvasTool::Junction, junction + Vec2::new(2.0, 12.0))
        );

        assert_eq!(editor.junctions.len(), 1);
        assert!(editor.junctions[0].pos.distance(junction) < 0.01);
        assert_eq!(editor.selected_junction, Some(editor.junctions[0].id));
        assert!(
            wire_endpoint_touches(&editor, junction),
            "placing a junction on a wire should materialize a route vertex"
        );
    }

    #[test]
    fn placing_no_connect_from_sidebar_snaps_to_symbol_pin() {
        let sym = four_side_symbol("U1", Pos2::ZERO);
        let pin = symbol_pin_world(&sym, "R");
        let mut editor = SchematicEditor {
            symbols: vec![sym],
            ..Default::default()
        };

        assert!(editor.place_sidebar_annotation(CanvasTool::NoConnect, pin + Vec2::new(9.0, -8.0)));

        assert_eq!(editor.no_connects.len(), 1);
        assert!(editor.no_connects[0].pos.distance(pin) < 0.01);
        assert_eq!(editor.selected_no_connect, Some(editor.no_connects[0].id));
        assert!(
            !editor
                .connectivity_pin_net
                .contains_key(&("U1".to_string(), "R".to_string())),
            "no-connect marker should attach to the pin coordinate, not float beside it"
        );
    }

    #[test]
    fn rename_batch_rejects_duplicate_refdes_and_commits_as_one_undo_step() {
        let mut editor = SchematicEditor {
            symbols: vec![
                grid_pitch_symbol("U1", Pos2::ZERO),
                grid_pitch_symbol("U2", Pos2::new(GRID_PX * 4.0, 0.0)),
            ],
            ..Default::default()
        };
        assert!(editor.commit_projection(), "fixture must publish");

        let before_collision = editor.snapshot();
        assert!(!editor.rename_symbol_in_batch("U1", " U2 "));
        assert!(editor.snapshot().content_eq(&before_collision));

        assert!(editor.rename_symbol_in_batch("U1", " U7 "));
        assert!(
            editor.commit_projection(),
            "AI-style batch rename must publish"
        );
        assert!(editor.symbols.iter().any(|symbol| symbol.ref_des == "U7"));
        editor.undo();
        assert!(editor.symbols.iter().any(|symbol| symbol.ref_des == "U1"));
        assert!(!editor.symbols.iter().any(|symbol| symbol.ref_des == "U7"));
    }

    /// Three committed symbols, U1..U3, on one sheet.
    fn three_symbol_editor() -> SchematicEditor {
        let mut editor = SchematicEditor {
            symbols: (1..=3)
                .map(|n| {
                    grid_pitch_symbol(&format!("U{n}"), Pos2::new(GRID_PX * 4.0 * n as f32, 0.0))
                })
                .collect(),
            ..Default::default()
        };
        assert!(editor.commit_projection(), "fixture must publish");
        editor
    }

    /// Rename `from` to `to` the way a document change lands from outside
    /// the editor's own rename helper (a remote edit, an import): the
    /// projection simply carries the new refdes into a commit.
    fn rename_outside_editor(editor: &mut SchematicEditor, from: &str, to: &str) {
        let index = position_of(&editor.symbols, sym_id(editor, from)).unwrap();
        editor.symbols[index].ref_des = to.into();
        assert!(editor.commit_projection(), "rename must publish");
    }

    #[test]
    fn renaming_a_selected_symbol_keeps_it_selected() {
        let mut editor = three_symbol_editor();
        let u1 = sym_id(&editor, "U1");
        editor.selected_syms.insert(u1);
        editor.selected_sym = Some(u1);

        rename_outside_editor(&mut editor, "U1", "U9");
        assert_eq!(editor.selected_sym, Some(u1));
        assert_eq!(editor.selected_syms, HashSet::from([u1]));
        assert_eq!(editor.symbol_by_id(u1).unwrap().ref_des, "U9");

        assert!(editor.rename_symbol("U9", "U10"));
        assert!(editor.commit_projection());
        assert_eq!(editor.selected_sym, Some(u1));
        assert_eq!(editor.selected_syms, HashSet::from([u1]));
        assert_eq!(editor.selection_count(), 1);
    }

    #[test]
    fn a_multi_select_survives_a_rename() {
        let mut editor = three_symbol_editor();
        let ids = sym_ids(&editor, &["U1", "U2", "U3"]);
        let u2 = sym_id(&editor, "U2");
        editor.selected_syms = ids.clone();
        editor.selected_sym = Some(u2);

        rename_outside_editor(&mut editor, "U2", "U20");
        rename_outside_editor(&mut editor, "U3", "U30");
        assert_eq!(editor.selected_syms, ids);
        assert_eq!(editor.selected_sym, Some(u2));
        assert_eq!(editor.selection_count(), 3);

        // The surviving selection still drives a group edit: all three turn.
        editor.rotate_selected_symbols(90.0);
        assert!(editor.symbols.iter().all(|s| s.rotation_deg == 90.0));
        assert_eq!(editor.selected_syms, ids);
    }

    #[test]
    fn annotation_selection_follows_its_object_when_the_projection_shifts() {
        let mut editor = SchematicEditor::default();
        for (name, x) in [("A", 0.0), ("B", 40.0)] {
            editor.net_labels.push(NetLabel {
                kicad_global_scope: false,
                text_height_nm: None,
                shape: None,
                id: Uuid::new_v4(),
                name: name.into(),
                pos: Pos2::new(x, 0.0),
                kind: crate::models::NetLabelKind::Local,
                rotation_deg: 0.0,
                anchor: None,
            });
        }
        editor.select_annotation_target(AnnotationDragTarget::NetLabel(1), false);
        editor.net_labels.remove(0);
        assert!(editor.annotation_target_selected(AnnotationDragTarget::NetLabel(0)));
        assert_eq!(editor.selected_net_label, Some(editor.net_labels[0].id));
    }

    #[test]
    fn a_removed_symbol_leaves_the_selection() {
        let mut editor = three_symbol_editor();
        let ids = sym_ids(&editor, &["U1", "U2"]);
        editor.selected_syms = ids;
        editor.selected_sym = Some(sym_id(&editor, "U2"));
        let u2 = position_of(&editor.symbols, sym_id(&editor, "U2")).unwrap();
        editor.symbols.remove(u2);
        assert!(editor.commit_projection());
        assert_eq!(editor.selected_syms, sym_ids(&editor, &["U1"]));
        assert_eq!(editor.selected_sym, None);
    }

    #[test]
    fn releasing_power_drag_near_wire_endpoint_snaps_and_connects() {
        let mut editor = SchematicEditor::default();
        let endpoint = Pos2::new(160.0, 0.0);
        // Real, non-placeholder name — see the identical comment in
        // `placing_power_from_sidebar_snaps_to_nearby_wire_endpoint`
        // (releasing a power drag onto a wire is also an explicit naming
        // act; tokito#504).
        editor
            .wire_segments
            .push(WireSegment::new(Pos2::ZERO, endpoint, "N1"));
        editor.power_symbols.push(PowerSymbol {
            id: Uuid::new_v4(),
            name: "GND".into(),
            pos: Pos2::new(0.0, GRID_PX * 2.0),
            anchor: None,
        });
        let target = AnnotationDragTarget::PowerSymbol(0);

        editor.select_annotation_target(target, false);
        editor.dragging_annotation = Some(target);
        editor.drag_annotation_by_delta(
            target,
            endpoint + Vec2::new(12.0, 10.0) - editor.power_symbols[0].pos,
        );
        editor.finish_annotation_drag(target);
        // Connectivity is core-authoritative post-M2 (tokito#504): a commit is
        // required before the power port's name propagates onto the wire it
        // landed on, mirroring what `interaction.rs`'s drag-stop dispatch
        // always does right after `finish_annotation_drag`.
        assert!(editor.commit_projection());

        assert!(editor.power_symbols[0].pos.distance(endpoint) < 0.01);
        assert!(wire_endpoint_touches(&editor, endpoint));
        assert!(
            editor.wire_segments.iter().all(|seg| seg.net == "GND"),
            "released power terminal should connect and rename the touched route"
        );
    }

    /// Two editors naming the same new net agree on its id; a name the
    /// document already has keeps that net's id.
    #[test]
    fn a_new_named_net_has_one_id_on_every_editor() {
        let a = SchematicEditor::default();
        let b = SchematicEditor::default();
        assert_eq!(a.net_id_for_name("GND"), b.net_id_for_name("GND"));
        assert_ne!(a.net_id_for_name("GND"), a.net_id_for_name("VCC"));
        let mut c = SchematicEditor::default();
        let mut wire = WireSegment::new(Pos2::ZERO, Pos2::new(GRID_PX, 0.0), "GND");
        wire.net_id = Uuid::from_u128(7);
        c.wire_segments.push(wire);
        assert_eq!(c.net_id_for_name("GND"), Uuid::from_u128(7));
        // A net only the document holds (another sheet's) is found too.
        let mut d = SchematicEditor {
            symbols: vec![
                grid_pitch_symbol("U1", Pos2::new(0.0, 0.0)),
                grid_pitch_symbol("U2", Pos2::new(GRID_PX * 6.0, 0.0)),
            ],
            ..Default::default()
        };
        let from = crate::layout::canvas::PinEndpoint::of(&d.symbols[0], "R");
        let to = crate::layout::canvas::PinEndpoint::of(&d.symbols[1], "L");
        d.push_wire_between(from, to, "SIG".into());
        assert!(d.commit_projection());
        let sig = d.wire_segments[0].net_id;
        assert_ne!(sig, a.net_id_for_name("SIG"), "not the derived id");
        d.wire_segments.clear();
        assert_eq!(d.net_id_for_name("SIG"), sig);
    }

    /// Regression for the tokito#505 review finding: the inspector's net
    /// rename used to write `segment.net = new_name` on only the ONE
    /// selected wire segment, so a net spanning more than one segment ended
    /// up split across two names. `rename_net_in_place` (the method now
    /// shared by the inspector and `RenameNet`'s apply arm) renames by
    /// matching the OLD name across every segment, so this must relabel
    /// every one of them, not just the first. Also covers the sibling bug:
    /// this method used to end with a trailing `refresh_wire_connectivity()`
    /// that immediately overwrote the rename from the last-committed core
    /// connectivity snapshot before the caller's `commit_projection` ever
    /// ran — a no-op for any already-committed, label-free net. Asserting
    /// the rename survives a full `commit_projection()` round trip is the
    /// part that would have caught that.
    #[test]
    fn rename_net_in_place_renames_every_segment_and_survives_commit() {
        let mut editor = SchematicEditor {
            symbols: vec![
                grid_pitch_symbol("U1", Pos2::new(0.0, 0.0)),
                grid_pitch_symbol("U2", Pos2::new(GRID_PX * 6.0, 0.0)),
                grid_pitch_symbol("U3", Pos2::new(0.0, GRID_PX * 6.0)),
                grid_pitch_symbol("U4", Pos2::new(GRID_PX * 6.0, GRID_PX * 6.0)),
            ],
            ..Default::default()
        };
        let hop_a = crate::layout::canvas::PinEndpoint::of(&editor.symbols[0], "R");
        let hop_b = crate::layout::canvas::PinEndpoint::of(&editor.symbols[1], "L");
        editor.push_wire_between(hop_a, hop_b, "OLD".into());
        let hop_c = crate::layout::canvas::PinEndpoint::of(&editor.symbols[2], "R");
        let hop_d = crate::layout::canvas::PinEndpoint::of(&editor.symbols[3], "L");
        editor.push_wire_between(hop_c, hop_d, "OLD".into());
        assert!(editor.commit_projection(), "two-hop scene must publish");
        assert_eq!(editor.wire_segments.len(), 2, "two disjoint hops on OLD");

        editor.before_edit();
        assert!(
            editor.rename_net_in_place("OLD", "NEW"),
            "must find and rename the net"
        );
        assert!(editor.commit_projection(), "rename must publish");

        for seg in &editor.wire_segments {
            assert_eq!(
                seg.net, "NEW",
                "every segment on the old net must be renamed, not just \
                 one — segment {:?} is still on {:?}",
                seg.id, seg.net
            );
        }
    }

    /// Regression for the tokito#505 review's silent-merge finding: renaming
    /// a net onto a name that already belongs to a DIFFERENT net must be
    /// refused, not silently merge two electrically distinct nets under one
    /// name.
    #[test]
    fn rename_net_in_place_refuses_a_collision_with_a_different_net() {
        let mut editor = SchematicEditor {
            symbols: vec![
                grid_pitch_symbol("U1", Pos2::new(0.0, 0.0)),
                grid_pitch_symbol("U2", Pos2::new(GRID_PX * 6.0, 0.0)),
                grid_pitch_symbol("U3", Pos2::new(0.0, GRID_PX * 6.0)),
                grid_pitch_symbol("U4", Pos2::new(GRID_PX * 6.0, GRID_PX * 6.0)),
            ],
            ..Default::default()
        };
        let sig_a = crate::layout::canvas::PinEndpoint::of(&editor.symbols[0], "R");
        let sig_b = crate::layout::canvas::PinEndpoint::of(&editor.symbols[1], "L");
        editor.push_wire_between(sig_a, sig_b, "SIG".into());
        let v_a = crate::layout::canvas::PinEndpoint::of(&editor.symbols[2], "R");
        let v_b = crate::layout::canvas::PinEndpoint::of(&editor.symbols[3], "L");
        editor.push_wire_between(v_a, v_b, "V".into());
        assert!(editor.commit_projection(), "two-net scene must publish");

        editor.before_edit();
        assert!(
            !editor.rename_net_in_place("SIG", "V"),
            "renaming SIG onto the already-existing, unrelated net V must be refused"
        );
        assert!(
            editor.wire_segments.iter().any(|seg| seg.net == "SIG"),
            "SIG must be untouched — the refusal must not mutate anything"
        );
        assert!(
            editor
                .wire_segments
                .iter()
                .filter(|seg| seg.net == "V")
                .count()
                == 1,
            "V must still have exactly its own one segment — no merge happened"
        );
    }

    fn primary_drag_with_unpublished_part() -> SchematicEditor {
        let mut editor = SchematicEditor {
            symbols: vec![
                grid_pitch_symbol("U1", Pos2::ZERO),
                grid_pitch_symbol("U2", Pos2::new(GRID_PX * 8.0, 0.0)),
            ],
            ..SchematicEditor::default()
        };
        editor.symbols[0].uid = Uuid::from_u128(1);
        editor.symbols[1].uid = Uuid::from_u128(2);
        let mut wire = WireSegment::new(
            symbol_pin_world(&editor.symbols[0], "R"),
            symbol_pin_world(&editor.symbols[1], "L"),
            "SIGNAL",
        );
        wire.start_pin = Some(PinEndpoint::of(&editor.symbols[0], "R"));
        wire.end_pin = Some(PinEndpoint::of(&editor.symbols[1], "L"));
        editor.wire_segments.push(wire);
        editor.sheets.push(SheetInfo::new_named(
            "child",
            "Child",
            PageSize::a4_landscape(),
        ));
        assert!(editor.commit_projection());
        assert_eq!(
            editor.wire_segments.len(),
            1,
            "fixture needs a direct pin-to-pin wire"
        );
        editor.clear_history();
        // A separate draft symbol already exists in the projection. The
        // gesture must stage it to reroute safely, but Escape must not lose it
        // or accidentally publish either the draft or the moved component.
        let mut draft = grid_pitch_symbol("U3", Pos2::new(0.0, GRID_PX * 10.0));
        draft.uid = Uuid::from_u128(3);
        editor.symbols.push(draft);
        editor
    }

    #[test]
    fn cancelling_primary_move_discards_only_its_stage_1320() {
        let mut editor = primary_drag_with_unpublished_part();
        let original_core = editor.core.document().clone();
        let epoch = editor.core.edit_epoch();
        let original_projection = editor.snapshot();
        assert!(editor.begin_primary_symbol_drag(sym_id(&editor, "U1"), &sym_ids(&editor, &["U1"])));
        assert!(editor.core.has_pending_stage());
        let moving = editor
            .symbols
            .iter_mut()
            .find(|s| s.ref_des == "U1")
            .unwrap();
        moving.pos.y += GRID_PX * 3.0;
        editor.update_drag_preview();
        editor.clear_drag_preview(); // A dropped cache is not dropped ownership.
        assert_eq!(
            editor.primary_symbol_drag_owner(),
            Some(sym_id(&editor, "U1"))
        );
        assert!(editor.cancel_primary_symbol_drag());

        assert!(!editor.core.has_pending_stage());
        assert!(!editor.interaction_in_progress());
        assert_eq!(editor.core.document(), &original_core);
        assert_eq!(editor.core.edit_epoch(), epoch);
        assert!(!editor.core.can_undo());
        assert!(original_projection.content_eq(&editor.snapshot()));
    }

    #[test]
    fn primary_move_retries_after_noop_or_refused_release_1320() {
        for refused in [false, true] {
            let mut editor = primary_drag_with_unpublished_part();
            let original = editor.snapshot();
            let canonical = editor.core.document().clone();
            let epoch = editor.core.edit_epoch();
            let moved = sym_ids(&editor, &["U1"]);
            assert!(editor.begin_primary_symbol_drag(sym_id(&editor, "U1"), &moved));
            assert!(editor.core.has_pending_stage());
            let moving = editor
                .symbols
                .iter()
                .position(|s| s.ref_des == "U1")
                .unwrap();
            if refused {
                // Place the moving pin exactly on its existing peer. The
                // scratch transform's zero-length edge is refused before
                // the core transaction has taken the staging baseline.
                let source = symbol_pin_world(&editor.symbols[moving], "R");
                let peer = editor.symbols.iter().find(|s| s.ref_des == "U2").unwrap();
                let target = symbol_pin_world(peer, "L");
                editor.symbols[moving].pos += target - source;
            }
            editor.sync_wires_after_symbol_move();
            assert!(!editor.commit_symbol_transforms());
            assert_eq!(editor.last_core_error().is_some(), refused);
            assert!(!editor.core.has_pending_stage());
            assert!(!editor.interaction_in_progress());
            assert_eq!(editor.core.document(), &canonical);
            assert_eq!(editor.core.edit_epoch(), epoch);
            assert_eq!(editor.core.undo_len(), 0);
            assert!(original.content_eq(&editor.snapshot()));

            assert!(editor.begin_primary_symbol_drag(sym_id(&editor, "U1"), &moved));
            let moving = editor
                .symbols
                .iter_mut()
                .find(|s| s.ref_des == "U1")
                .unwrap();
            moving.pos.y += GRID_PX * 3.0;
            editor.sync_wires_after_symbol_move();
            assert!(
                editor.commit_symbol_transforms(),
                "{:?}",
                editor.last_core_error()
            );
            assert_eq!(editor.core.undo_len(), 1);
            editor.undo();
            assert_eq!(editor.core.document(), &canonical);
        }
    }

    /// The tokito#673 repro scene: the fixture's wired U1—U2 plus the
    /// unpublished draft U3, with U2 shifted off its row and the pin-anchored
    /// wire rubber-banded after it, so the projection carries a diagonal
    /// segment core will refuse (the #667 Phase 1 corruption shape).
    fn draft_part_beside_a_diagonal_wire_673() -> SchematicEditor {
        let mut editor = primary_drag_with_unpublished_part();
        editor.before_edit();
        let u2 = editor
            .symbols
            .iter()
            .position(|s| s.ref_des == "U2")
            .unwrap();
        editor.symbols[u2].pos.y += GRID_PX * 2.0;
        editor.sync_wires_after_symbol_move();
        assert!(
            editor.wire_segments.iter().any(|seg| {
                (seg.start.x - seg.end.x).abs() >= 0.5 && (seg.start.y - seg.end.y).abs() >= 0.5
            }),
            "the scene needs a diagonal pin-anchored segment"
        );
        editor
    }

    /// tokito#673: the layout gesture's staging is refused, its rollback
    /// deletes the draft part, and the batch's closing commit used to find
    /// nothing left to publish and report success. It must report the
    /// rejection and leave the canonical document untouched.
    #[test]
    fn rejected_staging_fails_the_closing_commit_673() {
        let mut editor = draft_part_beside_a_diagonal_wire_673();
        let canonical = editor.core.document().clone();
        let epoch = editor.core.edit_epoch();

        let movable = HashSet::from(["U3".to_owned()]);
        assert_eq!(
            editor.cleanup_generated_symbol_layout(Some(&movable), &[]),
            Ok(false),
            "a rolled-back stage is not a layout refusal; the closing commit reports it"
        );
        assert!(
            !editor.symbols.iter().any(|s| s.ref_des == "U3"),
            "the rejected stage rolled the draft part back"
        );
        assert!(
            !editor.commit_projection(),
            "the closing commit must not report success for a batch whose part is gone"
        );
        assert!(
            editor.last_core_error().is_some(),
            "the rejection must stay visible"
        );
        assert!(!editor.has_rejected_publish(), "reported exactly once");
        assert!(!editor.core.has_pending_stage());
        assert_eq!(editor.core.document(), &canonical);
        assert_eq!(editor.core.edit_epoch(), epoch);
        assert_eq!(editor.core.undo_len(), 0);
    }

    /// tokito#673: once an edit's publish was rejected, a later gesture in
    /// the same edit must not publish on top of the rolled-back projection.
    /// It would change the document for a batch reported as rejected.
    #[test]
    fn gesture_after_a_rejected_stage_publishes_nothing_673() {
        let mut editor = draft_part_beside_a_diagonal_wire_673();
        let canonical = editor.core.document().clone();

        let movable = HashSet::from(["U3".to_owned()]);
        editor
            .cleanup_generated_symbol_layout(Some(&movable), &[])
            .unwrap();
        assert!(
            !editor.move_symbol_by_delta("U1", Vec2::new(0.0, GRID_PX * 3.0)),
            "a move after a rejected publish in the same edit must be refused"
        );
        assert_eq!(editor.core.document(), &canonical);
        assert_eq!(editor.core.undo_len(), 0);
        assert!(!editor.commit_projection());
        assert_eq!(editor.core.document(), &canonical);
    }

    /// The orchestrator's rule for tokito#673: refusing a transform is not
    /// rolling back content. A programmatic move core refuses must leave an
    /// earlier, unpublished edit of the same batch in place, so the closing
    /// commit publishes it instead of "succeeding" with it gone.
    #[test]
    fn refused_programmatic_move_keeps_earlier_unpublished_edits_673() {
        let mut editor = primary_drag_with_unpublished_part();
        // Drop the draft: with every symbol canonical the gesture does not
        // stage, so the value edit below lives only in the projection.
        editor.symbols.retain(|s| s.ref_des != "U3");
        editor.before_edit();
        let u2 = editor
            .symbols
            .iter()
            .position(|s| s.ref_des == "U2")
            .unwrap();
        editor.symbols[u2].value = "EDITED".into();

        // Put U1's R pin exactly on its peer U2.L: a zero-length edge core
        // refuses (as in `primary_move_retries_after_noop_or_refused_release_1320`).
        let u1 = editor
            .symbols
            .iter()
            .position(|s| s.ref_des == "U1")
            .unwrap();
        let delta =
            symbol_pin_world(&editor.symbols[u2], "L") - symbol_pin_world(&editor.symbols[u1], "R");
        let u1_before = editor.symbols[u1].pos;
        assert!(!editor.move_symbol_by_delta("U1", delta));
        assert!(editor.last_core_error().is_some());
        assert_eq!(symbol_pos_of(&editor, "U1"), u1_before);
        assert_eq!(
            editor.symbols[u2].value, "EDITED",
            "refusing the move must not discard the batch's earlier edit"
        );

        assert!(editor.commit_projection(), "{:?}", editor.last_core_error());
        let exported = editor.core.export_v2().unwrap();
        assert!(
            exported
                .symbols
                .iter()
                .any(|s| s.id == Uuid::from_u128(2) && s.value.as_deref() == Some("EDITED")),
            "the earlier edit must reach the canonical document"
        );
    }

    /// Wired U1 and U2 published on a sheet with no copper, then an edit
    /// that draws a pin-to-pin wire diagonally (core refuses it) and pushes a
    /// draft U3. With no canonical copper a gesture does not stage, so it
    /// closes through the full-document exit.
    fn diagonal_draft_without_copper_673() -> SchematicEditor {
        let mut editor = SchematicEditor {
            symbols: vec![
                grid_pitch_symbol("U1", Pos2::ZERO),
                grid_pitch_symbol("U2", Pos2::new(GRID_PX * 8.0, GRID_PX * 4.0)),
            ],
            ..SchematicEditor::default()
        };
        editor.symbols[0].uid = Uuid::from_u128(1);
        editor.symbols[1].uid = Uuid::from_u128(2);
        assert!(editor.commit_projection());

        editor.before_edit();
        let mut wire = WireSegment::new(
            symbol_pin_world(&editor.symbols[0], "R"),
            symbol_pin_world(&editor.symbols[1], "L"),
            "SIGNAL",
        );
        wire.start_pin = Some(PinEndpoint::of(&editor.symbols[0], "R"));
        wire.end_pin = Some(PinEndpoint::of(&editor.symbols[1], "L"));
        editor.wire_segments.push(wire);
        let mut draft = grid_pitch_symbol("U3", Pos2::new(0.0, GRID_PX * 10.0));
        draft.uid = Uuid::from_u128(3);
        editor.symbols.push(draft);
        editor
    }

    /// A pointer drag is a whole edit. When its staging is refused the drag
    /// must not start on the rolled-back projection, and the rejection is
    /// reported at once instead of lingering to fail an unrelated later
    /// commit (tokito#673).
    #[test]
    fn pointer_drag_with_refused_staging_never_starts_673() {
        let mut editor = draft_part_beside_a_diagonal_wire_673();
        let canonical = editor.core.document().clone();
        assert!(
            !editor.begin_primary_symbol_drag(sym_id(&editor, "U1"), &sym_ids(&editor, &["U1"]))
        );
        assert!(
            editor.last_core_error().is_some(),
            "the rejection is reported"
        );
        assert!(!editor.has_rejected_publish(), "and settled");
        assert!(!editor.interaction_in_progress());
        assert!(!editor.symbols.iter().any(|s| s.ref_des == "U3"));
        assert_eq!(editor.core.document(), &canonical);
    }

    /// A pointer release that closes through a refused full-document exit
    /// reports "Move rejected" itself, so it settles the rejection that exit
    /// records rather than leave it to fail a later commit (tokito#673).
    #[test]
    fn pointer_release_settles_a_rejected_full_document_exit_673() {
        let mut editor = diagonal_draft_without_copper_673();
        assert!(editor.begin_primary_symbol_drag(sym_id(&editor, "U1"), &sym_ids(&editor, &["U1"])));
        let moving = editor
            .symbols
            .iter_mut()
            .find(|s| s.ref_des == "U1")
            .unwrap();
        moving.pos.y += GRID_PX * 3.0;
        editor.sync_wires_after_symbol_move();
        assert!(!editor.commit_symbol_transforms());
        assert!(editor.last_core_error().is_some());
        assert!(!editor.has_rejected_publish());
    }

    /// tokito#673, the orchestrator's rule: when core accepts the batch's
    /// content and refuses only the layout move, the content stays applied
    /// where the batch placed it, and the layout gesture says why so the
    /// caller can warn "placed without layout". The scene is the first
    /// refusal a 400-trial randomized sweep of five wired symbols plus an
    /// overlapping draft produced.
    #[test]
    fn refused_layout_keeps_the_batch_content_and_says_why_673() {
        let g = GRID_PX;
        let mut editor = SchematicEditor::default();
        for (n, (reference, x, y)) in [
            ("U1", 8.0, 6.0),
            ("U2", 18.0, 6.0),
            ("U4", 10.0, 4.0),
            ("U5", 22.0, 10.0),
            ("U6", 2.0, 10.0),
        ]
        .into_iter()
        .enumerate()
        {
            let mut symbol = grid_pitch_symbol(reference, Pos2::new(x * g, y * g));
            symbol.uid = Uuid::from_u128(10 + n as u128);
            editor.symbols.push(symbol);
        }
        for (from, from_pin, to, to_pin, net) in [
            (0, "B", 1, "B", "A"),
            (2, "R", 3, "T", "B"),
            (4, "T", 1, "B", "C"),
            (3, "L", 0, "L", "D"),
        ] {
            let a = PinEndpoint::of(&editor.symbols[from], from_pin);
            let b = PinEndpoint::of(&editor.symbols[to], to_pin);
            editor.push_wire_between(a, b, net.into());
        }
        assert!(editor.commit_projection(), "{:?}", editor.last_core_error());

        editor.before_edit();
        let u2_before = symbol_pos_of(&editor, "U2");
        let mut draft = grid_pitch_symbol("U3", Pos2::new(17.5 * g, 7.0 * g));
        draft.uid = Uuid::from_u128(3);
        let placed = draft.pos;
        editor.symbols.push(draft);

        let movable = HashSet::from(["U2".to_owned(), "U3".to_owned()]);
        let layout = editor.cleanup_generated_symbol_layout(Some(&movable), &[]);
        assert!(
            layout.as_ref().is_err_and(|reason| !reason.is_empty()),
            "core refused the layout move, so the gesture must say why: {layout:?}"
        );
        assert_eq!(symbol_pos_of(&editor, "U3"), placed, "placed, not laid out");
        assert_eq!(symbol_pos_of(&editor, "U2"), u2_before);
        assert!(
            !editor.has_rejected_publish(),
            "the content was not rolled back"
        );

        assert!(
            editor.commit_projection(),
            "the batch's content must still apply: {:?}",
            editor.last_core_error()
        );
        assert!(
            editor
                .core
                .document()
                .symbol(crate::core::SymbolId::new(Uuid::from_u128(3)))
                .is_some(),
            "the draft part must reach the canonical document"
        );
    }

    /// A batch can stage its content in one gesture whose move core refuses
    /// (the stage stays pending, content kept), and then have a later
    /// staging rejected. Reporting the rejected edit must drop that pending
    /// stage too, or a later unrelated commit would fold the rejected
    /// batch's content in (tokito#673).
    #[test]
    fn rejected_edit_discards_a_pending_stage_673() {
        let mut editor = primary_drag_with_unpublished_part();
        let canonical = editor.core.document().clone();
        editor.before_edit();
        let u1 = editor
            .symbols
            .iter()
            .position(|s| s.ref_des == "U1")
            .unwrap();
        let u2 = editor
            .symbols
            .iter()
            .position(|s| s.ref_des == "U2")
            .unwrap();
        let onto_peer =
            symbol_pin_world(&editor.symbols[u2], "L") - symbol_pin_world(&editor.symbols[u1], "R");
        assert!(!editor.move_symbol_by_delta("U1", onto_peer));
        assert!(editor.core.has_pending_stage(), "the draft U3 is staged");
        assert!(
            !editor.has_rejected_publish(),
            "a refused move keeps content"
        );

        let u2 = editor
            .symbols
            .iter()
            .position(|s| s.ref_des == "U2")
            .unwrap();
        editor.symbols[u2].pos.y += GRID_PX * 2.0;
        editor.sync_wires_after_symbol_move();
        let mut u4 = grid_pitch_symbol("U4", Pos2::new(GRID_PX * 20.0, GRID_PX * 10.0));
        u4.uid = Uuid::from_u128(4);
        editor.symbols.push(u4);
        editor
            .cleanup_generated_symbol_layout(Some(&HashSet::from(["U4".to_owned()])), &[])
            .unwrap();
        assert!(
            editor.has_rejected_publish(),
            "the second staging is refused"
        );

        assert!(!editor.commit_projection());
        assert!(!editor.core.has_pending_stage());
        assert_eq!(editor.core.document(), &canonical);
        assert_eq!(editor.core.undo_len(), 0);
    }

    /// On a sheet whose canonical document has no copper the gesture does not
    /// stage, so it closes through the full-document exit. When that publish
    /// is refused its rollback deletes the draft part just as a refused stage
    /// does, and the layout caller swallows the result (tokito#673).
    #[test]
    fn rejected_full_document_exit_fails_the_closing_commit_673() {
        let mut editor = diagonal_draft_without_copper_673();
        let canonical = editor.core.document().clone();
        editor
            .cleanup_generated_symbol_layout(Some(&HashSet::from(["U3".to_owned()])), &[])
            .unwrap();
        assert!(!editor.symbols.iter().any(|s| s.ref_des == "U3"));
        assert!(
            !editor.commit_projection(),
            "the closing commit must not report success for a batch whose part is gone"
        );
        assert!(editor.last_core_error().is_some());
        assert_eq!(editor.core.document(), &canonical);
    }

    /// A part replacement after a rejected publish in the same edit must not
    /// publish either (tokito#673).
    #[test]
    fn replacement_after_a_rejected_stage_publishes_nothing_673() {
        let mut editor = draft_part_beside_a_diagonal_wire_673();
        let canonical = editor.core.document().clone();
        editor
            .cleanup_generated_symbol_layout(Some(&HashSet::from(["U3".to_owned()])), &[])
            .unwrap();
        editor.prepare_wires_for_symbol_move(&sym_ids(&editor, &["U1"]));
        let u1 = editor
            .symbols
            .iter()
            .position(|s| s.ref_des == "U1")
            .unwrap();
        editor.symbols[u1].value = "SWAPPED".into();
        assert!(!editor.finish_symbol_replacement("U1"));
        assert_eq!(editor.core.document(), &canonical);
        assert_eq!(editor.core.undo_len(), 0);
        assert!(!editor.commit_projection());
    }

    /// A replacement core refuses keeps an earlier unpublished edit of the
    /// same batch, as a refused programmatic move does (tokito#673).
    #[test]
    fn refused_replacement_keeps_earlier_unpublished_edits_673() {
        let mut editor = primary_drag_with_unpublished_part();
        editor.symbols.retain(|s| s.ref_des != "U3");
        editor.before_edit();
        let u2 = editor
            .symbols
            .iter()
            .position(|s| s.ref_des == "U2")
            .unwrap();
        editor.symbols[u2].value = "EDITED".into();

        editor.prepare_wires_for_symbol_move(&sym_ids(&editor, &["U1"]));
        let u1 = editor
            .symbols
            .iter()
            .position(|s| s.ref_des == "U1")
            .unwrap();
        // Move U1's R pin exactly onto its peer U2.L: the replacement's
        // reroute then has a zero-length edge core refuses.
        let gap =
            symbol_pin_world(&editor.symbols[u2], "L") - symbol_pin_world(&editor.symbols[u1], "R");
        for pin in &mut editor.symbols[u1].pin_layout {
            if pin.0 == "R" {
                pin.1 += gap.x;
                pin.2 += gap.y;
            }
        }
        editor.sync_wires_after_symbol_move();
        assert!(
            !editor.finish_symbol_replacement("U1"),
            "the fixture needs a replacement core refuses"
        );
        assert!(editor.last_core_error().is_some());
        let u2 = editor
            .symbols
            .iter()
            .position(|s| s.ref_des == "U2")
            .unwrap();
        assert_eq!(
            editor.symbols[u2].value, "EDITED",
            "refusing the replacement must not discard the batch's earlier edit"
        );
        assert!(editor.commit_projection(), "{:?}", editor.last_core_error());
    }

    fn symbol_pos_of(editor: &SchematicEditor, reference: &str) -> Pos2 {
        editor
            .symbols
            .iter()
            .find(|s| s.ref_des == reference)
            .unwrap()
            .pos
    }

    #[test]
    fn sheet_navigation_settles_primary_stage_1320() {
        let mut editor = primary_drag_with_unpublished_part();
        let canonical = editor.core.document().clone();
        assert!(editor.begin_primary_symbol_drag(sym_id(&editor, "U1"), &sym_ids(&editor, &["U1"])));
        assert!(editor.core.has_pending_stage());
        let provisional = editor.core.export_v2().unwrap();
        super::super::sheets::hydrate_navigated_sheet(&mut editor, &provisional, "child");
        assert_eq!(editor.active_sheet_id, "child");
        assert!(!editor.core.has_pending_stage());
        assert!(!editor.interaction_in_progress());
        assert_eq!(editor.core.document(), &canonical);
        assert!(editor.symbols.is_empty());
    }

    #[test]
    fn stale_primary_snapshot_cannot_replace_new_core_owner_1320() {
        let mut editor = primary_drag_with_unpublished_part();
        let mut replacement = editor.core.export_v2().unwrap();
        replacement.sheets[0].name = "Authoritative replacement".to_owned();
        replacement.symbols.clear();
        replacement.wire_segments.clear();
        assert!(editor.begin_primary_symbol_drag(sym_id(&editor, "U1"), &sym_ids(&editor, &["U1"])));
        assert!(editor.core.has_pending_stage());
        editor.core = EditorCore::from_v2(&replacement).unwrap();
        let authoritative = editor.core.document().clone();
        editor.restore_projection_from_core();
        assert_eq!(editor.core.document(), &authoritative);
        assert_eq!(editor.sheets[0].name, "Authoritative replacement");
        assert!(editor.symbols.is_empty());
        assert!(!editor.interaction_in_progress());
    }

    #[test]
    fn symbol_gesture_marks_projection_busy_until_publish_740() {
        let mut editor = SchematicEditor::default();
        assert!(!editor.interaction_in_progress());

        editor.prepare_wires_for_symbol_move(&HashSet::from([Uuid::new_v4()]));
        assert!(
            editor.interaction_in_progress(),
            "catalog completion must be deferred for the whole symbol gesture"
        );

        editor.finish_symbol_move();
        assert!(
            !editor.interaction_in_progress(),
            "a completed/cancelled gesture must release deferred background work"
        );
    }

    #[test]
    fn metadata_only_footprint_and_part_edits_publish_and_undo_940() {
        let mut editor = SchematicEditor {
            symbols: vec![grid_pitch_symbol("R1", Pos2::ZERO)],
            ..Default::default()
        };
        assert!(editor.commit_projection());
        editor.core.clear_history();
        let part_id = Uuid::new_v4();
        editor.before_edit();
        editor.symbols[0].part_id = Some(part_id);
        editor.symbols[0].footprint_ref = Some("Resistor_SMD:R_0603_1608Metric".into());
        assert!(editor.commit_projection());
        let saved = editor.core.export_v2().unwrap();
        assert_eq!(saved.symbols[0].part_id, Some(part_id));
        assert_eq!(
            saved.symbols[0].footprint_ref.as_deref(),
            Some("Resistor_SMD:R_0603_1608Metric")
        );
        editor.undo();
        assert_eq!(editor.symbols[0].part_id, None);
        assert_eq!(editor.symbols[0].footprint_ref, None);
        editor.redo();
        assert_eq!(editor.symbols[0].part_id, Some(part_id));
        assert_eq!(
            editor.symbols[0].footprint_ref.as_deref(),
            Some("Resistor_SMD:R_0603_1608Metric")
        );
        editor.before_edit();
        editor.symbols[0].footprint_ref = None;
        assert!(editor.commit_projection());
        assert_eq!(
            editor.core.export_v2().unwrap().symbols[0].footprint_ref,
            None
        );
    }

    #[test]
    fn derived_save_metadata_does_not_add_a_second_undo_step_940() {
        let mut editor = SchematicEditor {
            symbols: vec![grid_pitch_symbol("R1", Pos2::ZERO)],
            ..Default::default()
        };
        assert!(editor.commit_projection());
        editor.core.clear_history();
        editor.before_edit();
        editor.symbols[0].footprint_ref = Some("Resistor_SMD:R_0603_1608Metric".into());
        assert!(editor.commit_projection());

        let mut saved = editor.core.export_v2().unwrap();
        let saved_part = Uuid::new_v4();
        saved.symbols[0].part_id = Some(saved_part);
        editor.core.publish_derived_v2(&saved).unwrap();
        editor.symbols[0].part_id = Some(saved_part);
        editor.accept_derived_projection_baseline();
        assert!(editor.commit_projection());

        editor.undo();
        assert_eq!(editor.symbols[0].footprint_ref, None);
        editor.redo();
        assert_eq!(
            editor.symbols[0].footprint_ref.as_deref(),
            Some("Resistor_SMD:R_0603_1608Metric")
        );
    }

    mod local_join_guard_tests {
        use super::*;
        use crate::core::{ConnectivitySnapshot, CoreDocument, NetId};
        use crate::engine::editor::sheets::{hydrate_active_sheet, hydrate_navigated_sheet};
        use crate::models::{NetLabelKind, SchematicDocument, DEFAULT_SHEET_ID};
        use std::collections::BTreeSet;

        type Nets = Vec<(NetId, Option<String>, BTreeSet<String>)>;

        fn nets_of(document: &CoreDocument, snapshot: &ConnectivitySnapshot) -> Nets {
            let mut refs = std::collections::HashMap::new();
            for sheet in document.sheets.values() {
                for (id, symbol) in &sheet.symbols {
                    refs.insert(*id, symbol.reference.clone());
                }
            }
            snapshot
                .nets
                .values()
                .filter(|net| net.pins.len() > 1)
                .map(|net| {
                    let pins = net
                        .pins
                        .iter()
                        .map(|pin| format!("{}.{}", refs[&pin.symbol], pin.key.0))
                        .collect();
                    (net.id, net.name.clone(), pins)
                })
                .collect()
        }

        fn nets(editor: &SchematicEditor) -> Nets {
            nets_of(editor.core.document(), editor.core.connectivity())
        }

        fn groups(nets: &Nets) -> BTreeSet<BTreeSet<String>> {
            nets.iter().map(|net| net.2.clone()).collect()
        }

        fn sets(expected: &[&[&str]]) -> BTreeSet<BTreeSet<String>> {
            expected
                .iter()
                .map(|set| set.iter().map(|pin| pin.to_string()).collect())
                .collect()
        }

        fn split() -> BTreeSet<BTreeSet<String>> {
            sets(&[&["U1.R", "U2.L"], &["U3.R", "U4.L"]])
        }

        fn shorted() -> BTreeSet<BTreeSet<String>> {
            sets(&[&["U1.R", "U2.L", "U3.R", "U4.L"]])
        }

        fn navigate(editor: &mut SchematicEditor, sheet: &str) {
            assert!(editor.commit_projection(), "{:?}", editor.last_core_error());
            let document = editor.core.export_v2().unwrap();
            editor.active_sheet_id = sheet.into();
            hydrate_navigated_sheet(editor, &document, sheet);
        }

        fn wire_pair(editor: &mut SchematicEditor, left: &str, right: &str, net: &str) {
            editor.symbols = vec![
                grid_pitch_symbol(left, Pos2::ZERO),
                grid_pitch_symbol(right, Pos2::new(GRID_PX * 6.0, 0.0)),
            ];
            let from = PinEndpoint::of(&editor.symbols[0], "R");
            let to = PinEndpoint::of(&editor.symbols[1], "L");
            editor.push_wire_between(from, to, net.into());
            assert!(editor.commit_projection(), "{:?}", editor.last_core_error());
        }

        fn try_place(editor: &mut SchematicEditor, tool: CanvasTool, name: &str) -> bool {
            editor.new_wire_net = name.into();
            assert!(editor.place_sidebar_annotation(tool, Pos2::new(GRID_PX * 3.0, 0.0)));
            editor.commit_projection()
        }

        fn place(editor: &mut SchematicEditor, tool: CanvasTool, name: &str) {
            assert!(
                try_place(editor, tool, name),
                "{:?}",
                editor.last_core_error()
            );
        }

        fn add_sheet_b(editor: &mut SchematicEditor) {
            editor
                .sheets
                .push(SheetInfo::new_named("b", "B", PageSize::a4_landscape()));
            navigate(editor, "b");
        }

        fn reopened(document: &SchematicDocument, sheet: &str) -> SchematicEditor {
            let json = serde_json::to_string(document).unwrap();
            let document: SchematicDocument = serde_json::from_str(&json).unwrap();
            let mut editor = SchematicEditor::default();
            hydrate_active_sheet(&mut editor, &document, sheet).unwrap();
            editor
        }

        fn sheet_a_local_sig() -> SchematicEditor {
            let mut editor = SchematicEditor {
                label_kind: NetLabelKind::Local,
                ..Default::default()
            };
            wire_pair(&mut editor, "U1", "U2", DEFAULT_NET_NAME);
            place(&mut editor, CanvasTool::NetLabel, "SIG");
            editor
        }

        #[test]
        fn clean_multisheet_save_skips_naming_trials() {
            use crate::engine::editor::core_runtime::whole_document_work;

            let mut editor = sheet_a_local_sig();
            add_sheet_b(&mut editor);
            let document = editor.core.export_v2().unwrap();
            let mut editor = reopened(&document, DEFAULT_SHEET_ID);
            assert_eq!(editor.core.document().sheets.len(), 2);
            assert_eq!(editor.net_labels.len(), 1);
            let before = editor.core.document().clone();
            let work = whole_document_work::count();

            assert!(editor.commit_projection());
            assert_eq!(whole_document_work::count(), work);
            assert_eq!(editor.core.document().sheets, before.sheets);
            assert_eq!(editor.core.document().logical_nets, before.logical_nets);
        }

        #[test]
        fn clean_save_after_sheet_navigation_skips_projection_staging() {
            use crate::engine::editor::core_runtime::whole_document_work;

            let mut editor = sheet_a_local_sig();
            add_sheet_b(&mut editor);
            navigate(&mut editor, DEFAULT_SHEET_ID);
            assert_eq!(editor.net_labels.len(), 1);
            let work = whole_document_work::count();
            let epoch = editor.core.edit_epoch();

            assert!(editor.commit_projection());
            assert_eq!(whole_document_work::count(), work);
            assert_eq!(editor.core.edit_epoch(), epoch);
        }

        #[test]
        fn refused_naming_batch_replays_independent_renames_with_one_staging_pass() {
            use crate::engine::editor::core_runtime::whole_document_work;

            let mut editor = sheet_a_local_sig();
            add_sheet_b(&mut editor);
            wire_pair(&mut editor, "U3", "U4", DEFAULT_NET_NAME);
            let blocked = editor.wire_segments[0].net_id;
            let mut independent = editor.wire_segments[0].clone();
            independent.id = Uuid::new_v4();
            independent.net_id = Uuid::new_v4();
            independent.start += Vec2::new(0.0, GRID_PX * 8.0);
            independent.end += Vec2::new(0.0, GRID_PX * 8.0);
            independent.start_pin = None;
            independent.end_pin = None;
            editor.wire_segments.push(independent.clone());

            let mut sources = local_join_guard::NamingSources::default();
            sources.add_power();
            let renames = vec![
                (blocked, "SIG".to_owned(), sources),
                (independent.net_id, "SAFE".to_owned(), sources),
            ];
            let original = editor.wire_segments.clone();
            for (net, name, sources) in &renames {
                assert!(editor.rename_net_if_needed(*net, name, *sources, None));
            }
            let batch = editor.trial_core_after_projection_wire_ids().unwrap();
            assert!(
                local_join_guard::refused_local_join(editor.core.document(), &batch, "b",)
                    .is_some()
            );
            let safe_id = editor.wire_segments.last().unwrap().net_id;

            editor.wire_segments = original;
            let work = whole_document_work::count();
            editor.replay_naming_acts(renames, &batch);
            assert_eq!(whole_document_work::count() - work, 1);
            assert_eq!(editor.wire_segments[0].net_id, blocked);
            let safe = editor.wire_segments.last().unwrap();
            assert_eq!(safe.id, independent.id);
            assert_eq!(safe.net_id, safe_id);
            assert_eq!(safe.net, "SAFE");
        }

        #[test]
        fn second_local_sig_on_another_sheet_is_refused() {
            let mut editor = sheet_a_local_sig();
            add_sheet_b(&mut editor);
            wire_pair(&mut editor, "U3", "U4", DEFAULT_NET_NAME);
            assert_eq!(groups(&nets(&editor)), split(), "before naming sheet b");
            let before = editor.core.export_v2().unwrap();
            let undo_before = editor.core.undo_len();
            let committed = try_place(&mut editor, CanvasTool::NetLabel, "SIG");
            assert!(
                !committed,
                "attaching sheet B to Local SIG on sheet A must be refused: {:?}",
                editor.last_core_error()
            );
            assert_eq!(groups(&nets(&editor)), split(), "refusal changes nothing");
            assert_eq!(editor.core.undo_len(), undo_before, "no undo step");
            let after = editor.core.export_v2().unwrap();
            assert_eq!(
                serde_json::to_value(&before).unwrap(),
                serde_json::to_value(&after).unwrap(),
                "refused act leaves the document unchanged"
            );
            let err = editor.last_core_error().unwrap_or("");
            assert!(
                err.contains("SIG")
                    && err.contains(&before.sheets[0].name)
                    && !err.contains("name_taken:"),
                "refusal should identify the net and sheet, got {err:?}"
            );
        }

        #[test]
        fn staged_inspector_rename_cannot_join_another_sheet() {
            let mut editor = sheet_a_local_sig();
            add_sheet_b(&mut editor);
            wire_pair(&mut editor, "U3", "U4", DEFAULT_NET_NAME);
            place(&mut editor, CanvasTool::NetLabel, "OTHER");
            let before = editor.core.export_v2().unwrap();
            editor.net_labels[0].name = "SIG".into();
            assert!(!editor.commit_projection_in_place());
            assert!(editor.has_rejected_publish());
            assert!(!editor.commit_projection());
            assert!(editor.last_core_error().unwrap().contains("SIG"));
            assert_eq!(
                serde_json::to_value(editor.core.export_v2().unwrap()).unwrap(),
                serde_json::to_value(before).unwrap()
            );
            assert_eq!(groups(&nets(&editor)), split());
        }

        #[test]
        fn shared_annotation_after_local_is_refused_without_changing_the_document() {
            for (tool, name) in [(CanvasTool::NetLabel, "SIG"), (CanvasTool::Power, "GND")] {
                let mut editor = SchematicEditor {
                    label_kind: NetLabelKind::Local,
                    ..Default::default()
                };
                wire_pair(&mut editor, "U1", "U2", DEFAULT_NET_NAME);
                place(&mut editor, CanvasTool::NetLabel, name);
                add_sheet_b(&mut editor);
                wire_pair(&mut editor, "U3", "U4", DEFAULT_NET_NAME);
                editor.label_kind = NetLabelKind::Global;
                let before = editor.core.export_v2().unwrap();
                let undo_before = editor.core.undo_len();
                assert!(
                    !try_place(&mut editor, tool, name),
                    "unexpected join for {name}"
                );
                assert_eq!(editor.core.undo_len(), undo_before);
                let after = editor.core.export_v2().unwrap();
                assert_eq!(
                    serde_json::to_value(&before).unwrap(),
                    serde_json::to_value(&after).unwrap()
                );
                assert_eq!(groups(&nets(&reopened(&after, "b"))), split());
            }
        }

        #[test]
        fn local_after_global_sig_on_another_sheet_is_refused() {
            let mut editor = SchematicEditor {
                label_kind: NetLabelKind::Global,
                ..Default::default()
            };
            wire_pair(&mut editor, "U1", "U2", DEFAULT_NET_NAME);
            place(&mut editor, CanvasTool::NetLabel, "SIG");
            add_sheet_b(&mut editor);
            wire_pair(&mut editor, "U3", "U4", DEFAULT_NET_NAME);
            editor.label_kind = NetLabelKind::Local;
            assert!(!try_place(&mut editor, CanvasTool::NetLabel, "SIG"));
            assert_eq!(groups(&nets(&editor)), split());
        }

        #[test]
        fn local_after_power_gnd_on_another_sheet_is_refused() {
            let mut editor = SchematicEditor::default();
            wire_pair(&mut editor, "U1", "U2", DEFAULT_NET_NAME);
            place(&mut editor, CanvasTool::Power, "GND");
            add_sheet_b(&mut editor);
            wire_pair(&mut editor, "U3", "U4", DEFAULT_NET_NAME);
            editor.label_kind = NetLabelKind::Local;
            assert!(!try_place(&mut editor, CanvasTool::NetLabel, "GND"));
            assert_eq!(groups(&nets(&editor)), split());
        }

        #[test]
        fn local_after_bare_wire_sig_on_another_sheet_is_refused() {
            let mut editor = SchematicEditor::default();
            wire_pair(&mut editor, "U1", "U2", "SIG");
            add_sheet_b(&mut editor);
            wire_pair(&mut editor, "U3", "U4", DEFAULT_NET_NAME);
            editor.label_kind = NetLabelKind::Local;
            assert!(!try_place(&mut editor, CanvasTool::NetLabel, "SIG"));
            assert_eq!(groups(&nets(&editor)), split());
        }

        #[test]
        fn control_bare_wire_sig_on_two_sheets_is_not_refused() {
            let mut editor = SchematicEditor::default();
            wire_pair(&mut editor, "U1", "U2", "SIG");
            add_sheet_b(&mut editor);
            wire_pair(&mut editor, "U3", "U4", "SIG");
            assert!(editor.last_core_error().is_none());
        }

        #[test]
        fn opening_a_shared_local_id_document_is_not_refused() {
            let mut editor = sheet_a_local_sig();
            add_sheet_b(&mut editor);
            wire_pair(&mut editor, "U3", "U4", DEFAULT_NET_NAME);
            let _ = try_place(&mut editor, CanvasTool::NetLabel, "SIG");
            let mut document = editor.core.export_v2().unwrap();
            let shared = document
                .wire_segments
                .iter()
                .find(|w| w.sheet_id == DEFAULT_SHEET_ID)
                .and_then(|w| w.net_id)
                .expect("sheet A net id");
            for wire in document
                .wire_segments
                .iter_mut()
                .filter(|w| w.sheet_id == "b")
            {
                wire.net_id = Some(shared);
                wire.net_name = Some("SIG".into());
            }
            let mut editor = reopened(&document, "b");
            assert_eq!(
                groups(&nets(&editor)),
                shorted(),
                "old shared Local id stays joined"
            );
            editor.symbols[0].value = "EDITED".into();
            assert!(
                editor.commit_projection(),
                "unrelated edit on a saved shared id must not be refused: {:?}",
                editor.last_core_error()
            );
            assert_eq!(groups(&nets(&editor)), shorted());
        }

        #[test]
        fn attaching_a_third_sheet_to_a_shared_local_id_is_refused() {
            let mut editor = sheet_a_local_sig();
            add_sheet_b(&mut editor);
            wire_pair(&mut editor, "U3", "U4", DEFAULT_NET_NAME);
            let _ = try_place(&mut editor, CanvasTool::NetLabel, "SIG");
            let mut document = editor.core.export_v2().unwrap();
            let shared = document
                .wire_segments
                .iter()
                .find(|w| w.sheet_id == DEFAULT_SHEET_ID)
                .and_then(|w| w.net_id)
                .expect("sheet A net id");
            for wire in document
                .wire_segments
                .iter_mut()
                .filter(|w| w.sheet_id == "b")
            {
                wire.net_id = Some(shared);
                wire.net_name = Some("SIG".into());
            }
            let mut editor = reopened(&document, "b");
            editor
                .sheets
                .push(SheetInfo::new_named("c", "C", PageSize::a4_landscape()));
            navigate(&mut editor, "c");
            wire_pair(&mut editor, "U5", "U6", DEFAULT_NET_NAME);
            editor.label_kind = NetLabelKind::Local;
            assert!(!try_place(&mut editor, CanvasTool::NetLabel, "SIG"));
        }

        #[test]
        fn control_global_labels_join_across_sheets() {
            let mut editor = SchematicEditor {
                label_kind: NetLabelKind::Global,
                ..Default::default()
            };
            wire_pair(&mut editor, "U1", "U2", DEFAULT_NET_NAME);
            place(&mut editor, CanvasTool::NetLabel, "SIG");
            add_sheet_b(&mut editor);
            wire_pair(&mut editor, "U3", "U4", DEFAULT_NET_NAME);
            place(&mut editor, CanvasTool::NetLabel, "SIG");
            assert_eq!(groups(&nets(&editor)), shorted());
            let copy = reopened(&editor.core.export_v2().unwrap(), "b");
            assert_eq!(groups(&nets(&copy)), shorted());
            editor.undo().unwrap();
            assert_eq!(groups(&nets(&editor)), split());
        }

        #[test]
        fn control_power_symbols_join_across_sheets() {
            let mut editor = SchematicEditor::default();
            wire_pair(&mut editor, "U1", "U2", DEFAULT_NET_NAME);
            place(&mut editor, CanvasTool::Power, "GND");
            add_sheet_b(&mut editor);
            wire_pair(&mut editor, "U3", "U4", DEFAULT_NET_NAME);
            place(&mut editor, CanvasTool::Power, "GND");
            assert_eq!(groups(&nets(&editor)), shorted());
        }

        #[test]
        fn control_different_local_names_stay_two_nets() {
            let mut editor = sheet_a_local_sig();
            add_sheet_b(&mut editor);
            wire_pair(&mut editor, "U3", "U4", DEFAULT_NET_NAME);
            assert!(try_place(&mut editor, CanvasTool::NetLabel, "OTHER"));
            assert_eq!(groups(&nets(&editor)), split());
        }

        #[test]
        fn control_same_name_with_distinct_net_ids_does_not_short() {
            let mut editor = sheet_a_local_sig();
            add_sheet_b(&mut editor);
            wire_pair(&mut editor, "U3", "U4", DEFAULT_NET_NAME);
            assert!(editor.commit_projection());
            let mut document = editor.core.export_v2().unwrap();
            let b_net = local_join_guard::local_net_id("b", "SIG");
            use crate::models::{DocumentNetLabel, DocumentPoint, PinOrientation};
            document.net_labels.push(DocumentNetLabel {
                kicad_global_scope: false,
                text_height_nm: None,
                shape: None,
                id: Uuid::new_v4(),
                sheet_id: "b".into(),
                name: "SIG".into(),
                kind: NetLabelKind::Local,
                position: DocumentPoint {
                    x: f64::from(GRID_PX) * 3.0,
                    y: 0.0,
                },
                orientation: PinOrientation::Right,
                anchor: None,
            });
            for wire in document
                .wire_segments
                .iter_mut()
                .filter(|w| w.sheet_id == "b")
            {
                wire.net_id = Some(b_net);
                wire.net_name = None;
            }
            let mut editor = reopened(&document, "b");
            assert_eq!(groups(&nets(&editor)), split());
            editor.symbols[0].value = "EDITED".into();
            assert!(editor.commit_projection());
            assert_eq!(groups(&nets(&editor)), split(), "after an unrelated edit");
            assert!(editor
                .core
                .export_v2()
                .unwrap()
                .wire_segments
                .iter()
                .filter(|w| w.sheet_id == "b")
                .all(|w| w.net_name.is_none()));
        }

        #[test]
        fn switch_sheet_b_unrelated_edit_undo_reopen_keeps_distinct_locals() {
            let mut editor = sheet_a_local_sig();
            add_sheet_b(&mut editor);
            wire_pair(&mut editor, "U3", "U4", DEFAULT_NET_NAME);
            assert!(editor.commit_projection());
            let mut document = editor.core.export_v2().unwrap();
            let a_id = document
                .wire_segments
                .iter()
                .find(|w| w.sheet_id == DEFAULT_SHEET_ID)
                .and_then(|w| w.net_id)
                .unwrap();
            let b_id = Uuid::new_v4();
            use crate::models::{DocumentNetLabel, DocumentPoint, PinOrientation};
            document.net_labels.push(DocumentNetLabel {
                kicad_global_scope: false,
                text_height_nm: None,
                shape: None,
                id: Uuid::new_v4(),
                sheet_id: "b".into(),
                name: "SIG".into(),
                kind: NetLabelKind::Local,
                position: DocumentPoint {
                    x: f64::from(GRID_PX) * 3.0,
                    y: 0.0,
                },
                orientation: PinOrientation::Right,
                anchor: None,
            });
            for wire in document
                .wire_segments
                .iter_mut()
                .filter(|w| w.sheet_id == "b")
            {
                wire.net_id = Some(b_id);
                wire.net_name = None;
            }
            let mut editor = reopened(&document, DEFAULT_SHEET_ID);
            navigate(&mut editor, "b");
            editor.symbols[0].value = "EDITED".into();
            assert!(editor.commit_projection());
            assert_eq!(groups(&nets(&editor)), split());
            let edited = editor.core.export_v2().unwrap();
            assert!(edited.wire_segments.iter().any(|w| w.sheet_id == "b"));
            assert!(edited
                .wire_segments
                .iter()
                .filter(|w| w.sheet_id == "b")
                .all(|w| w.net_id == Some(b_id) && w.net_name.is_none()));
            editor.undo().unwrap();
            assert_eq!(groups(&nets(&editor)), split());
            let exported = editor.core.export_v2().unwrap();
            assert_eq!(groups(&nets(&reopened(&exported, "b"))), split());
            assert_ne!(a_id, b_id);
            assert!(exported
                .wire_segments
                .iter()
                .filter(|w| w.sheet_id == "b")
                .all(|w| w.net_name.is_none()));
        }

        #[test]
        fn switch_sheet_b_unrelated_edit_preserves_shared_local_id() {
            let mut editor = sheet_a_local_sig();
            add_sheet_b(&mut editor);
            wire_pair(&mut editor, "U3", "U4", DEFAULT_NET_NAME);
            assert!(editor.commit_projection());
            let mut document = editor.core.export_v2().unwrap();
            let shared = Uuid::new_v4();
            let mut label = document.net_labels[0].clone();
            label.id = Uuid::new_v4();
            label.sheet_id = "b".into();
            label.anchor = None;
            document.net_labels.push(label);
            for wire in &mut document.wire_segments {
                wire.net_id = Some(shared);
                wire.net_name = None;
            }
            // An unnamed id does not supply a persistent scope key. The
            // net summary is keyed by id and can show only one component
            // for that legacy shape. Check every pin assignment directly.
            let check_identity = |editor: &SchematicEditor| {
                let snapshot = editor.core.connectivity();
                let refs: std::collections::HashMap<_, _> = editor
                    .core
                    .document()
                    .sheets
                    .values()
                    .flat_map(|sheet| sheet.symbols.iter())
                    .map(|(id, symbol)| (*id, symbol.reference.clone()))
                    .collect();
                let attached: BTreeSet<_> = snapshot
                    .pin_nets
                    .iter()
                    .filter(|(_, id)| **id == NetId::new(shared))
                    .map(|(pin, _)| format!("{}.{}", refs[&pin.symbol], pin.key.0))
                    .collect();
                assert_eq!(BTreeSet::from([attached]), shorted());
                let saved = editor.core.export_v2().unwrap();
                for sheet in [DEFAULT_SHEET_ID, "b"] {
                    assert!(saved.wire_segments.iter().any(|w| w.sheet_id == sheet));
                }
                assert!(saved
                    .wire_segments
                    .iter()
                    .all(|w| w.net_id == Some(shared) && w.net_name.is_none()));
            };
            let mut editor = reopened(&document, DEFAULT_SHEET_ID);
            check_identity(&editor);
            navigate(&mut editor, "b");
            check_identity(&editor);
            editor.symbols[0].value = "EDITED".into();
            assert!(editor.commit_projection());
            check_identity(&editor);
            editor.undo().unwrap();
            check_identity(&editor);
            editor.symbols[0].value = "EDITED_AGAIN".into();
            assert!(editor.commit_projection());
            check_identity(&reopened(&editor.core.export_v2().unwrap(), "b"));
            // A second Local on this sheet must reuse the legacy id.
            let y = GRID_PX * 8.0;
            let left = grid_pitch_symbol("U5", Pos2::new(0.0, y));
            let right = grid_pitch_symbol("U6", Pos2::new(GRID_PX * 6.0, y));
            let from = PinEndpoint::of(&left, "R");
            let to = PinEndpoint::of(&right, "L");
            editor.symbols.extend([left, right]);
            editor.push_wire_between(from, to, DEFAULT_NET_NAME.into());
            assert!(editor.commit_projection());
            editor.label_kind = NetLabelKind::Local;
            editor.new_wire_net = "SIG".into();
            assert!(
                editor.place_sidebar_annotation(CanvasTool::NetLabel, Pos2::new(GRID_PX * 3.0, y))
            );
            assert!(editor.commit_projection(), "{:?}", editor.last_core_error());
            let extended = editor.core.export_v2().unwrap();
            assert!(extended
                .wire_segments
                .iter()
                .any(|w| w.start.y == f64::from(y)));
            assert!(extended
                .wire_segments
                .iter()
                .all(|w| w.net_id == Some(shared)));
        }

        #[test]
        fn first_local_label_uses_shared_id_despite_an_unrelated_sheet_with_same_name() {
            let mut editor = sheet_a_local_sig();
            add_sheet_b(&mut editor);
            wire_pair(&mut editor, "U3", "U4", DEFAULT_NET_NAME);
            editor
                .sheets
                .push(SheetInfo::new_named("c", "C", PageSize::a4_landscape()));
            navigate(&mut editor, "c");
            wire_pair(&mut editor, "U5", "U6", DEFAULT_NET_NAME);
            let mut document = editor.core.export_v2().unwrap();
            let shared = Uuid::new_v4();
            let unrelated = Uuid::new_v4();
            for wire in &mut document.wire_segments {
                if wire.sheet_id == "c" {
                    wire.net_id = Some(unrelated);
                    wire.net_name = Some("SIG".to_owned());
                } else {
                    wire.net_id = Some(shared);
                    wire.net_name = None;
                }
            }
            let mut editor = reopened(&document, "b");
            editor.label_kind = NetLabelKind::Local;
            place(&mut editor, CanvasTool::NetLabel, "SIG");
            let saved = editor.core.export_v2().unwrap();
            for wire in &saved.wire_segments {
                assert_eq!(
                    wire.net_name.as_deref(),
                    (wire.sheet_id == "c").then_some("SIG"),
                    "stored name on {}",
                    wire.sheet_id
                );
                assert_eq!(
                    wire.net_id,
                    Some(if wire.sheet_id == "c" {
                        unrelated
                    } else {
                        shared
                    })
                );
            }
        }

        #[test]
        fn first_local_label_on_new_wire_reuses_shared_id() {
            for name in [DEFAULT_NET_NAME, "SIG"] {
                extend_shared_net(name, false);
            }
        }

        #[test]
        fn bare_sig_wire_on_shared_sheet_joins_same_id_before_local_label() {
            extend_shared_net("SIG", true);
        }

        fn extend_shared_net(wire_name: &str, labelled: bool) {
            let mut editor = sheet_a_local_sig();
            add_sheet_b(&mut editor);
            wire_pair(&mut editor, "U3", "U4", DEFAULT_NET_NAME);
            assert!(editor.commit_projection());
            let mut document = editor.core.export_v2().unwrap();
            let shared = Uuid::new_v4();
            for wire in &mut document.wire_segments {
                wire.net_id = Some(shared);
                wire.net_name = None;
            }
            if labelled {
                let mut label = document.net_labels[0].clone();
                label.id = Uuid::new_v4();
                label.sheet_id = "b".into();
                label.anchor = None;
                document.net_labels.push(label);
            }
            let mut editor = reopened(&document, "b");
            editor.symbols[0].value = "EDITED".into();
            assert!(editor.commit_projection());

            let y = GRID_PX * 8.0;
            let left = grid_pitch_symbol("U5", Pos2::new(0.0, y));
            let right = grid_pitch_symbol("U6", Pos2::new(GRID_PX * 6.0, y));
            editor.symbols.extend([left, right]);
            editor.push_wire_between(
                PinEndpoint::of(&editor.symbols[2], "R"),
                PinEndpoint::of(&editor.symbols[3], "L"),
                wire_name.into(),
            );
            assert!(editor.commit_projection());
            editor.label_kind = NetLabelKind::Local;
            editor.new_wire_net = "SIG".into();
            assert!(
                editor.place_sidebar_annotation(CanvasTool::NetLabel, Pos2::new(GRID_PX * 3.0, y)),
                "Local SIG must land on the bare SIG wire"
            );
            assert!(editor.commit_projection(), "{:?}", editor.last_core_error());
            let extended = editor.core.export_v2().unwrap();
            assert!(
                extended
                    .wire_segments
                    .iter()
                    .all(|w| w.net_id == Some(shared)),
                "bare SIG segments must adopt the legacy shared id, not stall in rename_net_if_needed"
            );
        }

        #[test]
        fn local_label_on_sheet_already_carrying_shared_id() {
            let mut editor = sheet_a_local_sig();
            add_sheet_b(&mut editor);
            wire_pair(&mut editor, "U3", "U4", DEFAULT_NET_NAME);
            assert!(editor.commit_projection());
            let mut document = editor.core.export_v2().unwrap();
            let shared = document
                .wire_segments
                .iter()
                .find(|w| w.sheet_id == DEFAULT_SHEET_ID)
                .and_then(|w| w.net_id)
                .expect("sheet A id");
            for wire in document
                .wire_segments
                .iter_mut()
                .filter(|w| w.sheet_id == "b")
            {
                wire.net_id = Some(shared);
                wire.net_name = None;
            }
            let mut editor = reopened(&document, "b");
            assert_eq!(groups(&nets(&editor)), shorted());
            editor.label_kind = NetLabelKind::Local;
            assert!(
                try_place(&mut editor, CanvasTool::NetLabel, "SIG"),
                "labeling an already-joined sheet is not a new cross-sheet join: {:?}",
                editor.last_core_error()
            );
            let saved = editor.core.export_v2().unwrap();
            assert!(saved.wire_segments.iter().all(|w| w.net_id == Some(shared)));

            editor
                .sheets
                .push(SheetInfo::new_named("c", "C", PageSize::a4_landscape()));
            navigate(&mut editor, "c");
            wire_pair(&mut editor, "U5", "U6", DEFAULT_NET_NAME);
            editor.label_kind = NetLabelKind::Local;
            assert!(
                !try_place(&mut editor, CanvasTool::NetLabel, "SIG"),
                "a third sheet must still be refused"
            );

            let mut distinct = sheet_a_local_sig();
            add_sheet_b(&mut distinct);
            wire_pair(&mut distinct, "U3", "U4", DEFAULT_NET_NAME);
            assert!(distinct.commit_projection());
            let mut doc2 = distinct.core.export_v2().unwrap();
            let a_id = doc2
                .wire_segments
                .iter()
                .find(|w| w.sheet_id == DEFAULT_SHEET_ID)
                .and_then(|w| w.net_id)
                .unwrap();
            let b_id = Uuid::new_v4();
            for wire in doc2.wire_segments.iter_mut().filter(|w| w.sheet_id == "b") {
                wire.net_id = Some(b_id);
                wire.net_name = Some("SIG".into());
            }
            let mut sheet_b = reopened(&doc2, "b");
            sheet_b.label_kind = NetLabelKind::Local;
            assert!(
                !try_place(&mut sheet_b, CanvasTool::NetLabel, "SIG"),
                "name-only exposure on B must not bypass refusing a new join onto A's id"
            );
            assert_ne!(a_id, b_id);
            assert_eq!(groups(&nets(&sheet_b)), split());
        }

        #[test]
        fn unrelated_shared_id_does_not_allow_a_second_local_sig() {
            let mut editor = sheet_a_local_sig();
            let y = GRID_PX * 8.0;
            let add_unrelated = |editor: &mut SchematicEditor, left: &str, right: &str| {
                editor.symbols.extend([
                    grid_pitch_symbol(left, Pos2::new(0.0, y)),
                    grid_pitch_symbol(right, Pos2::new(GRID_PX * 6.0, y)),
                ]);
                editor.push_wire_between(
                    PinEndpoint::of(&editor.symbols[2], "R"),
                    PinEndpoint::of(&editor.symbols[3], "L"),
                    DEFAULT_NET_NAME.into(),
                );
                assert!(editor.commit_projection());
            };
            add_unrelated(&mut editor, "U5", "U6");
            add_sheet_b(&mut editor);
            wire_pair(&mut editor, "U3", "U4", DEFAULT_NET_NAME);
            add_unrelated(&mut editor, "U7", "U8");
            let mut document = editor.core.export_v2().unwrap();
            let unrelated = Uuid::new_v4();
            let mut sheets = BTreeSet::new();
            for wire in document
                .wire_segments
                .iter_mut()
                .filter(|w| w.start.y == f64::from(y))
            {
                wire.net_id = Some(unrelated);
                wire.net_name = None;
                sheets.insert(wire.sheet_id.clone());
            }
            assert_eq!(sheets.len(), 2);
            let mut editor = reopened(&document, "b");
            let before = editor.core.export_v2().unwrap();
            editor.label_kind = NetLabelKind::Local;
            assert!(!try_place(&mut editor, CanvasTool::NetLabel, "SIG"));
            assert_eq!(
                serde_json::to_value(editor.core.export_v2().unwrap()).unwrap(),
                serde_json::to_value(before).unwrap()
            );
        }

        #[test]
        fn local_and_hierarchical_on_one_sheet_global_on_other_is_refused() {
            let mut editor = SchematicEditor {
                label_kind: NetLabelKind::Local,
                ..Default::default()
            };
            wire_pair(&mut editor, "U1", "U2", DEFAULT_NET_NAME);
            place(&mut editor, CanvasTool::NetLabel, "SIG");
            editor.label_kind = NetLabelKind::Hierarchical;
            assert!(try_place(&mut editor, CanvasTool::NetLabel, "SIG"));
            add_sheet_b(&mut editor);
            wire_pair(&mut editor, "U3", "U4", DEFAULT_NET_NAME);
            editor.label_kind = NetLabelKind::Global;
            assert!(!try_place(&mut editor, CanvasTool::NetLabel, "SIG"));
            assert_eq!(groups(&nets(&editor)), split());
        }

        #[test]
        fn distinct_unnamed_global_and_local_stay_separate_after_reopen() {
            let mut editor = sheet_a_local_sig();
            add_sheet_b(&mut editor);
            wire_pair(&mut editor, "U3", "U4", DEFAULT_NET_NAME);
            editor.label_kind = NetLabelKind::Global;
            assert!(try_place(&mut editor, CanvasTool::NetLabel, "OTHER"));
            let exported = editor.core.export_v2().unwrap();
            let b_global = exported
                .wire_segments
                .iter()
                .find(|w| w.sheet_id == "b")
                .and_then(|w| w.net_id)
                .unwrap();
            let copy = reopened(&exported, "b");
            assert_eq!(groups(&nets(&copy)), split());
            assert_ne!(
                b_global,
                exported
                    .wire_segments
                    .iter()
                    .find(|w| w.sheet_id == DEFAULT_SHEET_ID)
                    .and_then(|w| w.net_id)
                    .unwrap()
            );
        }
    }
}
