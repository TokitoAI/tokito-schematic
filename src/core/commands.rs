use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::hash::Hash;
use std::sync::Arc;

use uuid::Uuid;

use crate::core::{
    Anchor, BusEntry, BusEntryId, BusName, BusNameError, BusPath, BusPathId, CoreDocument,
    HierarchicalPort, HierarchicalPortId, LogicalNet, Mirror, NetId, NodeId, NodeKind, PinKey,
    Point, ResourceLimitError, ResourceLimits, Rotation, Sheet, SheetId, SheetPinId, SheetSymbol,
    SheetSymbolId, SymbolId, SymbolInstance, TopologyNode, ValidationError, Vector, WireEdge,
    WireEdgeId, WireEndpoint, WirePath, WirePathId,
};

/// A semantic edit accepted by the canonical core.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// Atomically publishes a fully adapted document. This is the migration
    /// boundary for callers that already stage a semantic edit batch in their
    /// own format; it still validates and records one reversible transaction.
    ReplaceDocument {
        document: Box<CoreDocument>,
    },
    PlaceSymbol {
        sheet: SheetId,
        symbol: SymbolInstance,
    },
    RemoveSymbol {
        sheet: SheetId,
        symbol: SymbolId,
    },
    MoveSymbol {
        sheet: SheetId,
        symbol: SymbolId,
        to: Point,
    },
    /// Batched multi-move (plan §4.3). Transforms every co-selected symbol in
    /// one shot: wires whose *both* endpoints co-move by the same delta are
    /// pure-translated (no re-bending), avoiding the bend accumulation that
    /// sequential single moves cause. The sheet is resolved per symbol.
    MoveSymbols(Vec<(SymbolId, Point)>),
    /// Segment nudge (plan §4.4). Moves one wire edge along its perpendicular,
    /// pin-anchor-scoped: it touches only that edge's bend nodes and the edges
    /// sharing them, never the rest of the net.
    MoveWireEdge {
        sheet: SheetId,
        path: WirePathId,
        edge: WireEdgeId,
        to: Point,
    },
    RotateSymbol {
        sheet: SheetId,
        symbol: SymbolId,
        rotation: Rotation,
    },
    MirrorSymbol {
        sheet: SheetId,
        symbol: SymbolId,
        mirror: Mirror,
    },
    PutWirePath {
        sheet: SheetId,
        path: WirePath,
    },
    RemoveWirePath {
        sheet: SheetId,
        path: WirePathId,
    },
    SplitEdge {
        sheet: SheetId,
        path: WirePathId,
        edge: WireEdgeId,
        at: Point,
        junction: NodeId,
        first_edge: WireEdgeId,
        second_edge: WireEdgeId,
    },
    AddJunction {
        sheet: SheetId,
        junction: TopologyNode,
    },
    RemoveJunction {
        sheet: SheetId,
        junction: NodeId,
    },
    PutLogicalNet(LogicalNet),
    RenameNet {
        net: NetId,
        name: Option<String>,
    },
    // --- P4 hierarchy (§7 P4) ---
    /// Place a sheet-symbol instance (parent-side) on a sheet. Validation
    /// rejects a dangling child reference, duplicate sheet-pin names, etc.
    AddSheetSymbol {
        sheet: SheetId,
        sheet_symbol: Box<SheetSymbol>,
    },
    /// Remove a sheet symbol. Refused (not cascaded) while a wire anchors to any
    /// of its pins — mirrors `RemoveSymbol`'s `SymbolInUse` safety.
    RemoveSheetSymbol {
        sheet: SheetId,
        sheet_symbol: SheetSymbolId,
    },
    /// Move a sheet symbol; anchored wire endpoints follow its pins and moved
    /// legs re-orthogonalize with an inserted bend, like `MoveSymbol`.
    MoveSheetSymbol {
        sheet: SheetId,
        sheet_symbol: SheetSymbolId,
        to: Point,
    },
    /// Rename one sheet pin. Binding is by name, so this may bind/unbind the pin
    /// from its child port; the change is local and never cascades (see
    /// `RenameHierarchicalPort`).
    RenameSheetPin {
        sheet: SheetId,
        sheet_symbol: SheetSymbolId,
        pin: SheetPinId,
        name: String,
    },
    /// Add a hierarchical port (child-side) to a sheet.
    AddHierarchicalPort {
        sheet: SheetId,
        port: Box<HierarchicalPort>,
    },
    /// Remove a hierarchical port. Refused while a wire anchors to it.
    RemoveHierarchicalPort {
        sheet: SheetId,
        port: HierarchicalPortId,
    },
    /// Move a hierarchical port; anchored wire endpoints follow it.
    MoveHierarchicalPort {
        sheet: SheetId,
        port: HierarchicalPortId,
        to: Point,
    },
    /// Rename a hierarchical port. Renaming does NOT auto-rename bound sheet
    /// pins: binding is by name, so a rename simply re-binds/un-binds and the
    /// next `ConnectivitySnapshot` surfaces any `UnboundSheetPin` /
    /// `UnboundHierarchicalPort` diagnostic. Keeping the edit local makes it
    /// atomic and cleanly reversible (KiCad behaves the same way).
    RenameHierarchicalPort {
        sheet: SheetId,
        port: HierarchicalPortId,
        name: String,
    },
    // --- P5 buses (§7 P5) ---
    /// Place (or replace) a routed bus with member semantics. Buses have no
    /// topology nodes of their own, so unlike `PutWirePath` there is no node
    /// vivify/GC — the insert is self-contained.
    PutBusPath {
        sheet: SheetId,
        bus_path: Box<BusPath>,
    },
    /// Remove a bus. Refused (not cascaded) while a ripper still taps it,
    /// mirroring `RemoveSymbol`'s in-use safety.
    RemoveBusPath {
        sheet: SheetId,
        bus_path: BusPathId,
    },
    /// Add a bus ripper tapping one member of a bus.
    AddBusEntry {
        sheet: SheetId,
        entry: Box<BusEntry>,
    },
    /// Remove a ripper. Refused while a wire anchors to it.
    RemoveBusEntry {
        sheet: SheetId,
        entry: BusEntryId,
    },
    /// Move a ripper's bus-side and wire-side points; anchored wire endpoints
    /// follow the wire point and moved legs re-orthogonalize with a bend.
    MoveBusEntry {
        sheet: SheetId,
        entry: BusEntryId,
        bus_point: Point,
        wire_point: Point,
    },
    /// Re-parse a bus's name and rebind its members. Rippers keep their `member`
    /// strings; any that a now-missing member orphans surface
    /// `BusEntryMemberNotInBus` on the next snapshot. The rename never cascades
    /// into rippers — consistent with `RenameHierarchicalPort`.
    RenameBus {
        sheet: SheetId,
        bus_path: BusPathId,
        name: String,
    },
    Batch(Vec<Command>),
}

/// A successfully validated transaction. The snapshots are private so callers
/// cannot bypass the command engine; they make rollback exact and deterministic.
#[derive(Debug, Clone)]
pub struct CommittedTransaction {
    command: Command,
    before: CoreDocument,
    after: CoreDocument,
    estimated_bytes: usize,
}

impl CommittedTransaction {
    pub fn command(&self) -> &Command {
        &self.command
    }
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum CommandError {
    #[error("sheet '{0}' does not exist")]
    MissingSheet(SheetId),
    #[error("symbol {0} does not exist")]
    MissingSymbol(SymbolId),
    #[error("symbol {0} already exists")]
    DuplicateSymbol(SymbolId),
    #[error("symbol {0} is still referenced by a wire")]
    SymbolInUse(SymbolId),
    #[error("wire path {0} does not exist")]
    MissingWirePath(WirePathId),
    #[error("wire edge {0} does not exist")]
    MissingWireEdge(WireEdgeId),
    #[error("logical net {0} does not exist")]
    MissingLogicalNet(NetId),
    #[error("junction {0} does not exist")]
    MissingJunction(NodeId),
    #[error("junction {0} is still referenced")]
    JunctionInUse(NodeId),
    #[error("topology node {0} already exists")]
    DuplicateNode(NodeId),
    #[error("split point must be in the strict interior of the edge")]
    InvalidSplitPoint,
    #[error("split edge identifiers must be distinct and unused")]
    DuplicateEdgeId,
    #[error("wire edge {0} is not orthogonal and cannot be nudged")]
    NonOrthogonalEdgeMove(WireEdgeId),
    #[error("wire edge endpoint anchored to symbol {0} cannot be moved by a segment nudge")]
    ImmovablePinEndpoint(SymbolId),
    #[error(
        "wire edge endpoint anchored to a hierarchy terminal cannot be moved by a segment nudge"
    )]
    ImmovableTerminalEndpoint,
    #[error("transaction failed validation")]
    Validation(Vec<ValidationError>),
    #[error(transparent)]
    ResourceLimit(#[from] ResourceLimitError),
    #[error("transaction needs about {estimated_bytes} bytes, exceeding undo limit {limit_bytes}")]
    HistoryLimit {
        estimated_bytes: usize,
        limit_bytes: usize,
    },
    #[error("undo stack is empty")]
    NothingToUndo,
    #[error("redo stack is empty")]
    NothingToRedo,
    #[error("sheet symbol {0} does not exist")]
    MissingSheetSymbol(SheetSymbolId),
    #[error("sheet symbol {0} already exists")]
    DuplicateSheetSymbol(SheetSymbolId),
    #[error("sheet symbol {0} is still referenced by a wire")]
    SheetSymbolInUse(SheetSymbolId),
    #[error("sheet pin {0} does not exist")]
    MissingSheetPin(SheetPinId),
    #[error("hierarchical port {0} does not exist")]
    MissingHierarchicalPort(HierarchicalPortId),
    #[error("hierarchical port {0} already exists")]
    DuplicateHierarchicalPort(HierarchicalPortId),
    #[error("hierarchical port {0} is still referenced by a wire")]
    PortInUse(HierarchicalPortId),
    #[error("bus path {0} does not exist")]
    MissingBusPath(BusPathId),
    #[error("bus path {0} is still referenced by a ripper")]
    BusPathInUse(BusPathId),
    #[error("bus entry {0} does not exist")]
    MissingBusEntry(BusEntryId),
    #[error("bus entry {0} already exists")]
    DuplicateBusEntry(BusEntryId),
    #[error("bus entry {0} is still referenced by a wire")]
    BusEntryInUse(BusEntryId),
    #[error("bus name is not well-formed: {0}")]
    InvalidBusName(#[from] BusNameError),
}

/// Applies commands to a staged document and publishes only validated results.
pub fn execute(
    document: &mut CoreDocument,
    command: Command,
) -> Result<CommittedTransaction, CommandError> {
    let transaction = prepare_transaction(document, command)?;
    *document = transaction.after.clone();
    Ok(transaction)
}

fn prepare_transaction(
    document: &CoreDocument,
    command: Command,
) -> Result<CommittedTransaction, CommandError> {
    document.check_resource_limits(ResourceLimits::PRODUCTION)?;
    let before = document.clone();
    let after = match &command {
        Command::ReplaceDocument { document: next } => (**next).clone(),
        _ => {
            let mut staged = before.clone();
            let mut ctx = ApplyContext::default();
            apply_unvalidated(&mut staged, &command, &mut ctx)?;
            crate::core::retain_imported_label_scope(&before, &mut staged);
            staged
        }
    };
    after.check_resource_limits(ResourceLimits::PRODUCTION)?;
    let errors = after.validate();
    if !errors.is_empty() {
        return Err(CommandError::Validation(errors));
    }
    let estimated_bytes = before
        .estimated_size_bytes()
        .saturating_add(after.estimated_size_bytes());
    Ok(CommittedTransaction {
        command,
        before,
        after,
        estimated_bytes,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryLimits {
    pub max_entries: usize,
    pub max_bytes: usize,
}

impl HistoryLimits {
    /// Unbounded undo history: keeps every step and refuses no transaction
    /// for its history cost.
    pub const UNLIMITED: Self = Self {
        max_entries: usize::MAX,
        max_bytes: usize::MAX,
    };

    /// Production defaults: unbounded step count and byte budget.
    pub const PRODUCTION: Self = Self::UNLIMITED;

    /// Historical bounded defaults kept for callers that opt into capped
    /// in-memory snapshot stacks.
    pub const LEGACY_BOUNDED: Self = Self {
        max_entries: 256,
        max_bytes: 256 * 1024 * 1024,
    };
}

impl Default for HistoryLimits {
    fn default() -> Self {
        Self::PRODUCTION
    }
}

/// Reversible history over committed, validated transactions.
#[derive(Debug, Clone)]
pub struct CommandStack {
    undo: VecDeque<HistoryEntry>,
    redo: Vec<HistoryEntry>,
    history_bytes: usize,
    limits: HistoryLimits,
}

/// The original command is useful to callers of `execute`, but Undo/Redo
/// only restore snapshots. Keeping it here can retain a third document when
/// the command (or a command inside a batch) is a document replacement.
#[derive(Debug, Clone)]
struct HistoryEntry {
    before: Arc<CoreDocument>,
    after: Arc<CoreDocument>,
    estimated_bytes: usize,
}

fn same_history_snapshot(left: &CoreDocument, right: &CoreDocument) -> bool {
    // Page dimensions are the only floating-point fields in CoreDocument.
    // A repair command may follow an invalid before state, so signed zero
    // can occur at an Undo boundary even though it can't be published.
    left == right
        && left
            .sheets
            .values()
            .zip(right.sheets.values())
            .all(|(a, b)| {
                a.page_size.width.to_bits() == b.page_size.width.to_bits()
                    && a.page_size.height.to_bits() == b.page_size.height.to_bits()
            })
}

impl Default for CommandStack {
    fn default() -> Self {
        Self::with_limits(HistoryLimits::PRODUCTION)
    }
}

impl CommandStack {
    pub fn with_limits(limits: HistoryLimits) -> Self {
        Self {
            undo: VecDeque::new(),
            redo: Vec::new(),
            history_bytes: 0,
            limits,
        }
    }

    pub fn execute(
        &mut self,
        document: &mut CoreDocument,
        command: Command,
    ) -> Result<(), CommandError> {
        let CommittedTransaction {
            before,
            after,
            estimated_bytes,
            ..
        } = prepare_transaction(document, command)?;
        if estimated_bytes > self.limits.max_bytes {
            return Err(CommandError::HistoryLimit {
                estimated_bytes,
                limit_bytes: self.limits.max_bytes,
            });
        }

        // Callers own the live document. In particular, a new edit after
        // Undo can start from a different state than either neighboring
        // entry. Share only after verifying that it restores the same value.
        let retained_before = self
            .redo
            .last()
            .map(|entry| &entry.before)
            .into_iter()
            .chain(self.undo.back().map(|entry| &entry.after))
            .find(|candidate| same_history_snapshot(candidate, &before))
            .cloned()
            .unwrap_or_else(|| Arc::new(before));
        *document = after.clone();
        let entry = HistoryEntry {
            before: retained_before,
            after: Arc::new(after),
            estimated_bytes,
        };
        self.history_bytes = self.history_bytes.saturating_sub(history_bytes(&self.redo));
        self.redo.clear();
        self.history_bytes = self.history_bytes.saturating_add(estimated_bytes);
        self.undo.push_back(entry);
        while self.undo.len() > self.limits.max_entries
            || self.history_bytes > self.limits.max_bytes
        {
            let Some(evicted) = self.undo.pop_front() else {
                break;
            };
            self.history_bytes = self.history_bytes.saturating_sub(evicted.estimated_bytes);
        }
        Ok(())
    }

    pub fn undo(&mut self, document: &mut CoreDocument) -> Result<(), CommandError> {
        let transaction = self.undo.pop_back().ok_or(CommandError::NothingToUndo)?;
        *document = transaction.before.as_ref().clone();
        self.redo.push(transaction);
        Ok(())
    }

    pub fn redo(&mut self, document: &mut CoreDocument) -> Result<(), CommandError> {
        let transaction = self.redo.pop().ok_or(CommandError::NothingToRedo)?;
        *document = transaction.after.as_ref().clone();
        self.undo.push_back(transaction);
        Ok(())
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn undo_len(&self) -> usize {
        self.undo.len()
    }

    /// The logical sum of before/after document estimates for admission and
    /// eviction, even if an exact boundary is shared by adjacent entries.
    pub fn estimated_history_bytes(&self) -> usize {
        self.history_bytes
    }
}

fn history_bytes(transactions: &[HistoryEntry]) -> usize {
    transactions
        .iter()
        .map(|transaction| transaction.estimated_bytes)
        .fold(0_usize, usize::saturating_add)
}

#[cfg(test)]
mod history_tests {
    use super::*;

    fn document(text: &str) -> CoreDocument {
        let mut doc = CoreDocument::empty();
        let root = SheetId::new("root");
        doc.sheets
            .insert(root.clone(), Sheet::empty(root.clone(), "Root", "/"));
        doc.sheet_order.push(root);
        doc.embedded_symbols.insert("test:part".into(), text.into());
        doc
    }

    fn replace(doc: &CoreDocument) -> Command {
        Command::ReplaceDocument {
            document: Box::new(doc.clone()),
        }
    }

    #[test]
    fn shares_exact_adjacent_boundaries_and_discards_private_command_payloads() {
        let original = document("initial library text");
        let middle = document("replacement library text");
        let mut live = original.clone();
        let mut stack = CommandStack::default();
        stack.execute(&mut live, replace(&middle)).unwrap();
        stack
            .execute(&mut live, Command::Batch(Vec::new()))
            .unwrap();
        assert_eq!(stack.undo_len(), 2, "an accepted no-op still records Undo");
        assert!(Arc::ptr_eq(&stack.undo[0].after, &stack.undo[1].before));
        assert_eq!(
            stack.estimated_history_bytes(),
            original.estimated_size_bytes() + 3 * middle.estimated_size_bytes()
        );
        assert!(!format!("{stack:?}").contains("ReplaceDocument"));
        stack.undo(&mut live).unwrap();
        stack.undo(&mut live).unwrap();
        assert_eq!(live, original);
        stack.redo(&mut live).unwrap();
        stack.redo(&mut live).unwrap();
        assert_eq!(live, middle);

        let cmd = replace(&original);
        let transaction = execute(&mut live, cmd.clone()).unwrap();
        assert_eq!(transaction.command(), &cmd);
        assert_eq!(live, original);
    }

    #[test]
    fn shares_verified_redo_boundary_but_not_a_caller_mutation() {
        let original = document("A");
        let middle = document("B");
        let changed = document("C");
        let final_doc = document("D");
        let mut stack = CommandStack::default();
        let mut live = original.clone();
        stack.execute(&mut live, replace(&middle)).unwrap();
        stack.undo(&mut live).unwrap();
        let first_before = Arc::clone(&stack.redo.last().unwrap().before);
        stack.execute(&mut live, replace(&changed)).unwrap();
        assert!(Arc::ptr_eq(&first_before, &stack.undo[0].before));
        assert!(!stack.can_redo());

        live.embedded_symbols
            .insert("test:part".into(), "external".into());
        let supplied = live.clone();
        stack.execute(&mut live, replace(&final_doc)).unwrap();
        assert!(!Arc::ptr_eq(&stack.undo[0].after, &stack.undo[1].before));
        stack.undo(&mut live).unwrap();
        assert_eq!(live, supplied);
        stack.undo(&mut live).unwrap();
        assert_eq!(live, original);
        stack.redo(&mut live).unwrap();
        assert_eq!(live, changed);
        stack.redo(&mut live).unwrap();
        assert_eq!(live, final_doc);
    }

    #[test]
    fn undo_preserves_signed_zero_in_externally_supplied_repair_boundary() {
        let root = SheetId::new("root");
        let repaired = document("valid");
        let mut before = repaired.clone();
        before.sheets.get_mut(&root).unwrap().page_size.width = -0.0;
        let mut stack = CommandStack::default();
        stack.execute(&mut before, replace(&repaired)).unwrap();
        stack.undo(&mut before).unwrap();
        assert_eq!(
            before.sheets[&root].page_size.width.to_bits(),
            (-0.0_f64).to_bits()
        );

        before.sheets.get_mut(&root).unwrap().page_size.width = 0.0;
        assert_eq!(before, *stack.redo.last().unwrap().before);
        stack.execute(&mut before, replace(&repaired)).unwrap();
        stack.undo(&mut before).unwrap();
        assert_eq!(
            before.sheets[&root].page_size.width.to_bits(),
            0.0_f64.to_bits()
        );
    }

    #[test]
    fn refused_edits_preserve_redo_and_oldest_eviction_preserves_exact_states() {
        let original = document("one");
        let second = document("two");
        let third = document("six");
        let last = document("ten");
        let max_bytes = 4 * original.estimated_size_bytes();
        let mut stack = CommandStack::with_limits(HistoryLimits {
            max_entries: 2,
            max_bytes,
        });
        let mut live = original.clone();
        stack.execute(&mut live, replace(&second)).unwrap();
        stack.undo(&mut live).unwrap();
        let before_charge = stack.estimated_history_bytes();

        let oversized = document(&"x".repeat(max_bytes + 1));
        assert!(matches!(stack.execute(&mut live, replace(&oversized)),
            Err(CommandError::HistoryLimit { limit_bytes, .. }) if limit_bytes == max_bytes));
        let mut invalid = third.clone();
        invalid.sheets.values_mut().next().unwrap().page_size.width = 0.0;
        assert!(matches!(
            stack.execute(&mut live, replace(&invalid)),
            Err(CommandError::Validation(_))
        ));
        let failed_batch = Command::Batch(vec![
            replace(&third),
            Command::MoveSymbol {
                sheet: SheetId::new("root"),
                symbol: SymbolId::new(Uuid::nil()),
                to: Point::new(0, 0),
            },
        ]);
        assert!(matches!(
            stack.execute(&mut live, failed_batch),
            Err(CommandError::MissingSymbol(_))
        ));
        assert_eq!(live, original);
        assert_eq!(stack.estimated_history_bytes(), before_charge);
        assert!(!stack.can_undo());
        assert!(stack.can_redo());
        stack.redo(&mut live).unwrap();
        assert_eq!(live, second);

        stack.execute(&mut live, replace(&third)).unwrap();
        stack.execute(&mut live, replace(&last)).unwrap();
        assert_eq!(stack.undo_len(), 2);
        assert_eq!(stack.estimated_history_bytes(), max_bytes);
        stack.undo(&mut live).unwrap();
        assert_eq!(live, third);
        stack.undo(&mut live).unwrap();
        assert_eq!(live, second);
        assert!(matches!(
            stack.undo(&mut live),
            Err(CommandError::NothingToUndo)
        ));
    }
}

/// Gesture-only state. It deliberately contains projections, not a document.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreviewState {
    pub symbol_positions: BTreeMap<SymbolId, Point>,
    pub routes: BTreeMap<WirePathId, Vec<Point>>,
}

impl PreviewState {
    pub fn clear(&mut self) {
        self.symbol_positions.clear();
        self.routes.clear();
    }
}

fn increment_count<K: Eq + Hash>(map: &mut HashMap<K, usize>, key: K) {
    *map.entry(key).or_insert(0) += 1;
}

fn decrement_count<K: Eq + Hash>(map: &mut HashMap<K, usize>, key: &K) -> usize {
    match map.get_mut(key) {
        Some(count) if *count > 1 => {
            *count -= 1;
            *count
        }
        Some(_) => {
            map.remove(key);
            0
        }
        None => 0,
    }
}

#[derive(Default)]
#[cfg_attr(test, derive(Debug, PartialEq))]
struct SheetIndex {
    symbol_refs: HashMap<SymbolId, usize>,
    wire_node_refs: HashMap<NodeId, usize>,
    no_connect_node_refs: HashMap<NodeId, usize>,
    sheet_symbol_refs: HashMap<SheetSymbolId, usize>,
    port_refs: HashMap<HierarchicalPortId, usize>,
    bus_entry_refs: HashMap<BusEntryId, usize>,
    wire_edge_refs: HashMap<WireEdgeId, usize>,
    bus_path_refs: HashMap<BusPathId, usize>,
    /// Pre-existing unreferenced Free nodes present when the index was built;
    /// collected on the first `PutWirePath` or `RemoveWirePath`.
    initial_orphan_free_nodes: Vec<NodeId>,
    /// True if any pre-existing wire path referenced an `Anchor::Free(id)` not
    /// present in `sheet.nodes` when the index was built. Cleared after one
    /// full `vivify_free_nodes` scan on the first `PutWirePath`.
    has_unvivified_wire_free_nodes: bool,
}

impl SheetIndex {
    fn from_sheet(sheet: &Sheet) -> Self {
        let mut index = Self::default();
        for path in sheet.wire_paths.values() {
            for (&edge_id, edge) in &path.edges {
                increment_count(&mut index.wire_edge_refs, edge_id);
                for endpoint in [&edge.start, &edge.end] {
                    if let Anchor::Free(id) = &endpoint.anchor {
                        if !sheet.nodes.contains_key(id) {
                            index.has_unvivified_wire_free_nodes = true;
                        }
                    }
                    index.add_endpoint_ref(endpoint);
                }
            }
        }
        for no_connect in sheet.no_connects.values() {
            if let Some(Anchor::Free(id) | Anchor::Junction(id)) = &no_connect.anchor {
                increment_count(&mut index.no_connect_node_refs, *id);
            }
        }
        for entry in sheet.bus_entries.values() {
            increment_count(&mut index.bus_path_refs, entry.bus);
        }
        for (&id, node) in &sheet.nodes {
            if node.kind == NodeKind::Free && !index.is_node_referenced(&id) {
                index.initial_orphan_free_nodes.push(id);
            }
        }
        index
    }

    fn is_node_referenced(&self, id: &NodeId) -> bool {
        self.wire_node_refs.contains_key(id) || self.no_connect_node_refs.contains_key(id)
    }

    fn add_endpoint_ref(&mut self, endpoint: &WireEndpoint) {
        match &endpoint.anchor {
            Anchor::Pin(pin) => increment_count(&mut self.symbol_refs, pin.symbol_id),
            Anchor::Junction(id) | Anchor::Free(id) => {
                increment_count(&mut self.wire_node_refs, *id)
            }
            Anchor::SheetPin(sheet_pin) => {
                increment_count(&mut self.sheet_symbol_refs, sheet_pin.sheet_symbol)
            }
            Anchor::Port(id) => increment_count(&mut self.port_refs, *id),
            Anchor::BusEntry(id) => increment_count(&mut self.bus_entry_refs, *id),
        }
    }

    fn remove_endpoint_ref(&mut self, endpoint: &WireEndpoint, unreferenced: &mut Vec<NodeId>) {
        match &endpoint.anchor {
            Anchor::Pin(pin) => {
                decrement_count(&mut self.symbol_refs, &pin.symbol_id);
            }
            Anchor::Junction(id) | Anchor::Free(id) => {
                if decrement_count(&mut self.wire_node_refs, id) == 0
                    && !self.no_connect_node_refs.contains_key(id)
                {
                    unreferenced.push(*id);
                }
            }
            Anchor::SheetPin(sheet_pin) => {
                decrement_count(&mut self.sheet_symbol_refs, &sheet_pin.sheet_symbol);
            }
            Anchor::Port(id) => {
                decrement_count(&mut self.port_refs, id);
            }
            Anchor::BusEntry(id) => {
                decrement_count(&mut self.bus_entry_refs, id);
            }
        }
    }

    fn add_path(&mut self, path: &WirePath) {
        for (&edge_id, edge) in &path.edges {
            increment_count(&mut self.wire_edge_refs, edge_id);
            self.add_endpoint_ref(&edge.start);
            self.add_endpoint_ref(&edge.end);
        }
    }

    fn remove_path(&mut self, path: &WirePath, unreferenced: &mut Vec<NodeId>) {
        for (&edge_id, edge) in &path.edges {
            decrement_count(&mut self.wire_edge_refs, &edge_id);
            self.remove_endpoint_ref(&edge.start, unreferenced);
            self.remove_endpoint_ref(&edge.end, unreferenced);
        }
    }

    fn collect_free_nodes(&mut self, sheet: &mut Sheet, candidates: Vec<NodeId>) {
        if !self.initial_orphan_free_nodes.is_empty() {
            let orphans = std::mem::take(&mut self.initial_orphan_free_nodes);
            for id in orphans {
                if !self.is_node_referenced(&id)
                    && sheet
                        .nodes
                        .get(&id)
                        .is_some_and(|n| n.kind == NodeKind::Free)
                {
                    sheet.nodes.remove(&id);
                }
            }
        }
        for id in candidates {
            if !self.is_node_referenced(&id)
                && sheet
                    .nodes
                    .get(&id)
                    .is_some_and(|n| n.kind == NodeKind::Free)
            {
                sheet.nodes.remove(&id);
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    // First-sheet misses before indexing, and index builds.
    pub(crate) static LOOKUP_WORK: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

// A sheet probe is cheaper than inserting a symbol in the index. Budget
// full scans once per document so recounting empty sheets doesn't dominate.
// Always allow one scan, then bound total probes by O(sheets + symbols).
pub(crate) fn scan_for_symbol<'a>(
    remaining: &mut Option<usize>,
    other_sheets: impl Iterator<Item = &'a Sheet>,
) -> bool {
    const PROBES_PER_INSERT: usize = 16;
    // An empty sheet needs no tree search. Still charge for visiting it.
    const EMPTY_PER_PROBE: usize = 4;
    #[cfg(test)]
    {
        let (misses, builds) = LOOKUP_WORK.get();
        LOOKUP_WORK.set((misses + 1, builds));
    }
    let scans = remaining.get_or_insert_with(|| {
        let mut populated = 1;
        let mut empty = 0usize;
        let mut symbols = 0usize;
        for sheet in other_sheets {
            if sheet.symbols.is_empty() {
                empty += 1;
            } else {
                populated += 1;
                symbols += sheet.symbols.len();
            }
        }
        let cost = populated + empty.div_ceil(EMPTY_PER_PROBE);
        (symbols.saturating_mul(PROBES_PER_INSERT) / cost).max(1)
    });
    if *scans == 0 {
        return false;
    }
    *scans -= 1;
    true
}

#[cfg(test)]
pub(crate) fn count_symbol_index_build() {
    let (misses, builds) = LOOKUP_WORK.get();
    LOOKUP_WORK.set((misses, builds + 1));
}

#[derive(Default)]
struct ApplyContext {
    batch_depth: usize,
    // Built lazily for multi-sheet moves. A batch can temporarily contain
    // the same symbol on several sheets, even if its final state is valid.
    symbol_scans_left: Option<usize>,
    symbol_sheets: Option<HashMap<SymbolId, BTreeSet<SheetId>>>,
    sheet_indexes: BTreeMap<SheetId, SheetIndex>,
}

impl ApplyContext {
    fn first_sheet(&mut self, document: &CoreDocument, symbol: SymbolId) -> Option<SheetId> {
        let (first, sheet) = document.sheets.first_key_value()?;
        if sheet.symbols.contains_key(&symbol) {
            return Some(first.clone());
        }
        if self.symbol_sheets.is_none()
            && scan_for_symbol(
                &mut self.symbol_scans_left,
                document.sheets.values().skip(1),
            )
        {
            return document.sheet_id_of_symbol(symbol).cloned();
        }
        let locations = self.symbol_sheets.get_or_insert_with(|| {
            #[cfg(test)]
            count_symbol_index_build();
            let mut locations = HashMap::<SymbolId, BTreeSet<SheetId>>::new();
            for (id, sheet) in document.sheets.iter().skip(1) {
                for &symbol in sheet.symbols.keys() {
                    locations.entry(symbol).or_default().insert(id.clone());
                }
            }
            locations
        });
        locations.get(&symbol)?.first().cloned()
    }

    fn index_for(&mut self, sheet_id: &SheetId, sheet: &Sheet) -> Option<&SheetIndex> {
        if self.batch_depth == 0 {
            return None;
        }
        if !self.sheet_indexes.contains_key(sheet_id) {
            self.sheet_indexes
                .insert(sheet_id.clone(), SheetIndex::from_sheet(sheet));
        }
        self.sheet_indexes.get(sheet_id)
    }

    fn index_for_mut(&mut self, sheet_id: &SheetId, sheet: &Sheet) -> Option<&mut SheetIndex> {
        if self.batch_depth == 0 {
            return None;
        }
        if !self.sheet_indexes.contains_key(sheet_id) {
            self.sheet_indexes
                .insert(sheet_id.clone(), SheetIndex::from_sheet(sheet));
        }
        self.sheet_indexes.get_mut(sheet_id)
    }
}

fn apply_unvalidated(
    document: &mut CoreDocument,
    command: &Command,
    ctx: &mut ApplyContext,
) -> Result<(), CommandError> {
    match command {
        Command::ReplaceDocument { document: next } => {
            ctx.sheet_indexes.clear();
            ctx.symbol_sheets = None;
            ctx.symbol_scans_left = None;
            *document = (**next).clone();
        }
        Command::PlaceSymbol {
            sheet: sheet_id,
            symbol,
        } => {
            let sheet = document
                .sheets
                .get_mut(sheet_id)
                .ok_or_else(|| CommandError::MissingSheet(sheet_id.clone()))?;
            if sheet.symbols.contains_key(&symbol.id) {
                return Err(CommandError::DuplicateSymbol(symbol.id));
            }
            sheet.symbols.insert(symbol.id, symbol.clone());
            if let Some(locations) = &mut ctx.symbol_sheets {
                locations
                    .entry(symbol.id)
                    .or_default()
                    .insert(sheet_id.clone());
            }
        }
        Command::RemoveSymbol {
            sheet: sheet_id,
            symbol,
        } => {
            let sheet = document
                .sheets
                .get_mut(sheet_id)
                .ok_or_else(|| CommandError::MissingSheet(sheet_id.clone()))?;
            let in_use = match ctx.index_for(sheet_id, sheet) {
                Some(index) => index.symbol_refs.contains_key(symbol),
                None => sheet.wire_paths.values().any(|path| {
                    path.edges.values().any(|edge| {
                        endpoint_uses_symbol(&edge.start, *symbol)
                            || endpoint_uses_symbol(&edge.end, *symbol)
                    })
                }),
            };
            if in_use {
                return Err(CommandError::SymbolInUse(*symbol));
            }
            sheet
                .symbols
                .remove(symbol)
                .ok_or(CommandError::MissingSymbol(*symbol))?;
            if let Some(locations) = &mut ctx.symbol_sheets {
                if let Some(ids) = locations.get_mut(symbol) {
                    ids.remove(sheet_id);
                    if ids.is_empty() {
                        locations.remove(symbol);
                    }
                }
            }
        }
        Command::MoveSymbol { sheet, symbol, to } => {
            transform_symbol(
                document,
                sheet,
                ctx.sheet_indexes.get_mut(sheet),
                *symbol,
                |instance| instance.position = *to,
            )?;
        }
        Command::MoveSymbols(moves) => {
            move_symbols(document, moves, ctx)?;
        }
        Command::MoveWireEdge {
            sheet,
            path,
            edge,
            to,
        } => {
            move_wire_edge(document, sheet, *path, *edge, *to)?;
        }
        Command::RotateSymbol {
            sheet,
            symbol,
            rotation,
        } => {
            transform_symbol(
                document,
                sheet,
                ctx.sheet_indexes.get_mut(sheet),
                *symbol,
                |instance| {
                    instance.rotation = *rotation;
                },
            )?;
        }
        Command::MirrorSymbol {
            sheet,
            symbol,
            mirror,
        } => {
            transform_symbol(
                document,
                sheet,
                ctx.sheet_indexes.get_mut(sheet),
                *symbol,
                |instance| {
                    instance.mirror = *mirror;
                },
            )?;
        }
        Command::PutWirePath {
            sheet: sheet_id,
            path,
        } => {
            let sheet = document
                .sheets
                .get_mut(sheet_id)
                .ok_or_else(|| CommandError::MissingSheet(sheet_id.clone()))?;
            if let Some(index) = ctx.index_for_mut(sheet_id, sheet) {
                let old_path = sheet.wire_paths.insert(path.id, path.clone());
                // Match base order exactly: vivify Free nodes before collecting
                // unreferenced Free nodes from any replaced path.
                if index.has_unvivified_wire_free_nodes {
                    vivify_free_nodes(sheet);
                    index.has_unvivified_wire_free_nodes = false;
                } else {
                    for edge in path.edges.values() {
                        for endpoint in [&edge.start, &edge.end] {
                            if let Anchor::Free(id) = &endpoint.anchor {
                                sheet.nodes.entry(*id).or_insert(TopologyNode {
                                    id: *id,
                                    kind: NodeKind::Free,
                                    position: endpoint.position,
                                });
                            }
                        }
                    }
                }
                index.add_path(path);
                let mut candidates = Vec::new();
                if let Some(old) = &old_path {
                    index.remove_path(old, &mut candidates);
                }
                index.collect_free_nodes(sheet, candidates);
            } else {
                sheet.wire_paths.insert(path.id, path.clone());
                vivify_free_nodes(sheet);
                garbage_collect_free_nodes(sheet);
            }
        }
        Command::RemoveWirePath {
            sheet: sheet_id,
            path,
        } => {
            let sheet = document
                .sheets
                .get_mut(sheet_id)
                .ok_or_else(|| CommandError::MissingSheet(sheet_id.clone()))?;
            if !sheet.wire_paths.contains_key(path) {
                return Err(CommandError::MissingWirePath(*path));
            }
            if let Some(index) = ctx.index_for_mut(sheet_id, sheet) {
                let old_path = sheet
                    .wire_paths
                    .remove(path)
                    .ok_or(CommandError::MissingWirePath(*path))?;
                let mut candidates = Vec::new();
                index.remove_path(&old_path, &mut candidates);
                index.collect_free_nodes(sheet, candidates);
            } else {
                sheet
                    .wire_paths
                    .remove(path)
                    .ok_or(CommandError::MissingWirePath(*path))?;
                garbage_collect_free_nodes(sheet);
            }
        }
        Command::SplitEdge {
            sheet,
            path,
            edge,
            at,
            junction,
            first_edge,
            second_edge,
        } => {
            split_edge(
                document,
                sheet,
                *path,
                *edge,
                *at,
                *junction,
                *first_edge,
                *second_edge,
                ctx,
            )?;
        }
        Command::AddJunction { sheet, junction } => {
            if junction.kind != NodeKind::Junction {
                return Err(CommandError::MissingJunction(junction.id));
            }
            let sheet = document
                .sheets
                .get_mut(sheet)
                .ok_or_else(|| CommandError::MissingSheet(sheet.clone()))?;
            if sheet.nodes.insert(junction.id, junction.clone()).is_some() {
                return Err(CommandError::DuplicateNode(junction.id));
            }
        }
        Command::RemoveJunction {
            sheet: sheet_id,
            junction,
        } => {
            let sheet = document
                .sheets
                .get_mut(sheet_id)
                .ok_or_else(|| CommandError::MissingSheet(sheet_id.clone()))?;
            let in_use = match ctx.index_for(sheet_id, sheet) {
                Some(index) => index.wire_node_refs.contains_key(junction),
                None => sheet.wire_paths.values().any(|path| {
                    path.edges.values().any(|edge| {
                        endpoint_uses_node(&edge.start, *junction)
                            || endpoint_uses_node(&edge.end, *junction)
                    })
                }),
            };
            if in_use {
                return Err(CommandError::JunctionInUse(*junction));
            }
            sheet
                .nodes
                .remove(junction)
                .ok_or(CommandError::MissingJunction(*junction))?;
        }
        Command::PutLogicalNet(net) => {
            document.logical_nets.insert(net.id, net.clone());
        }
        Command::RenameNet { net, name } => {
            document
                .logical_nets
                .get_mut(net)
                .ok_or(CommandError::MissingLogicalNet(*net))?
                .name = name.clone();
        }
        Command::AddSheetSymbol {
            sheet,
            sheet_symbol,
        } => {
            let sheet = document
                .sheets
                .get_mut(sheet)
                .ok_or_else(|| CommandError::MissingSheet(sheet.clone()))?;
            if sheet.sheet_symbols.contains_key(&sheet_symbol.id) {
                return Err(CommandError::DuplicateSheetSymbol(sheet_symbol.id));
            }
            sheet
                .sheet_symbols
                .insert(sheet_symbol.id, (**sheet_symbol).clone());
        }
        Command::RemoveSheetSymbol {
            sheet: sheet_id,
            sheet_symbol,
        } => {
            let sheet = document
                .sheets
                .get_mut(sheet_id)
                .ok_or_else(|| CommandError::MissingSheet(sheet_id.clone()))?;
            let in_use = match ctx.index_for(sheet_id, sheet) {
                Some(index) => index.sheet_symbol_refs.contains_key(sheet_symbol),
                None => sheet.wire_paths.values().any(|path| {
                    path.edges.values().any(|edge| {
                        endpoint_uses_sheet_symbol(&edge.start, *sheet_symbol)
                            || endpoint_uses_sheet_symbol(&edge.end, *sheet_symbol)
                    })
                }),
            };
            if in_use {
                return Err(CommandError::SheetSymbolInUse(*sheet_symbol));
            }
            sheet
                .sheet_symbols
                .remove(sheet_symbol)
                .ok_or(CommandError::MissingSheetSymbol(*sheet_symbol))?;
        }
        Command::MoveSheetSymbol {
            sheet,
            sheet_symbol,
            to,
        } => {
            move_sheet_symbol(
                document,
                sheet,
                ctx.sheet_indexes.get_mut(sheet),
                *sheet_symbol,
                *to,
            )?;
        }
        Command::RenameSheetPin {
            sheet,
            sheet_symbol,
            pin,
            name,
        } => {
            let sheet = document
                .sheets
                .get_mut(sheet)
                .ok_or_else(|| CommandError::MissingSheet(sheet.clone()))?;
            let instance = sheet
                .sheet_symbols
                .get_mut(sheet_symbol)
                .ok_or(CommandError::MissingSheetSymbol(*sheet_symbol))?;
            instance
                .pins
                .get_mut(pin)
                .ok_or(CommandError::MissingSheetPin(*pin))?
                .name = name.clone();
        }
        Command::AddHierarchicalPort { sheet, port } => {
            let sheet = document
                .sheets
                .get_mut(sheet)
                .ok_or_else(|| CommandError::MissingSheet(sheet.clone()))?;
            if sheet.hierarchical_ports.contains_key(&port.id) {
                return Err(CommandError::DuplicateHierarchicalPort(port.id));
            }
            sheet.hierarchical_ports.insert(port.id, (**port).clone());
        }
        Command::RemoveHierarchicalPort {
            sheet: sheet_id,
            port,
        } => {
            let sheet = document
                .sheets
                .get_mut(sheet_id)
                .ok_or_else(|| CommandError::MissingSheet(sheet_id.clone()))?;
            let in_use = match ctx.index_for(sheet_id, sheet) {
                Some(index) => index.port_refs.contains_key(port),
                None => sheet.wire_paths.values().any(|path| {
                    path.edges.values().any(|edge| {
                        endpoint_uses_port(&edge.start, *port)
                            || endpoint_uses_port(&edge.end, *port)
                    })
                }),
            };
            if in_use {
                return Err(CommandError::PortInUse(*port));
            }
            sheet
                .hierarchical_ports
                .remove(port)
                .ok_or(CommandError::MissingHierarchicalPort(*port))?;
        }
        Command::MoveHierarchicalPort { sheet, port, to } => {
            move_hierarchical_port(
                document,
                sheet,
                ctx.sheet_indexes.get_mut(sheet),
                *port,
                *to,
            )?;
        }
        Command::RenameHierarchicalPort { sheet, port, name } => {
            let sheet = document
                .sheets
                .get_mut(sheet)
                .ok_or_else(|| CommandError::MissingSheet(sheet.clone()))?;
            sheet
                .hierarchical_ports
                .get_mut(port)
                .ok_or(CommandError::MissingHierarchicalPort(*port))?
                .name = name.clone();
        }
        Command::PutBusPath { sheet, bus_path } => {
            let sheet = document
                .sheets
                .get_mut(sheet)
                .ok_or_else(|| CommandError::MissingSheet(sheet.clone()))?;
            sheet.bus_paths.insert(bus_path.id, (**bus_path).clone());
        }
        Command::RemoveBusPath {
            sheet: sheet_id,
            bus_path,
        } => {
            let sheet = document
                .sheets
                .get_mut(sheet_id)
                .ok_or_else(|| CommandError::MissingSheet(sheet_id.clone()))?;
            let in_use = match ctx.index_for(sheet_id, sheet) {
                Some(index) => index.bus_path_refs.contains_key(bus_path),
                None => sheet
                    .bus_entries
                    .values()
                    .any(|entry| entry.bus == *bus_path),
            };
            if in_use {
                return Err(CommandError::BusPathInUse(*bus_path));
            }
            sheet
                .bus_paths
                .remove(bus_path)
                .ok_or(CommandError::MissingBusPath(*bus_path))?;
        }
        Command::AddBusEntry {
            sheet: sheet_id,
            entry,
        } => {
            let sheet = document
                .sheets
                .get_mut(sheet_id)
                .ok_or_else(|| CommandError::MissingSheet(sheet_id.clone()))?;
            if sheet.bus_entries.contains_key(&entry.id) {
                return Err(CommandError::DuplicateBusEntry(entry.id));
            }
            sheet.bus_entries.insert(entry.id, (**entry).clone());
            if let Some(index) = ctx.sheet_indexes.get_mut(sheet_id) {
                increment_count(&mut index.bus_path_refs, entry.bus);
            }
        }
        Command::RemoveBusEntry {
            sheet: sheet_id,
            entry,
        } => {
            let sheet = document
                .sheets
                .get_mut(sheet_id)
                .ok_or_else(|| CommandError::MissingSheet(sheet_id.clone()))?;
            let in_use = match ctx.index_for(sheet_id, sheet) {
                Some(index) => index.bus_entry_refs.contains_key(entry),
                None => sheet.wire_paths.values().any(|path| {
                    path.edges.values().any(|edge| {
                        endpoint_uses_bus_entry(&edge.start, *entry)
                            || endpoint_uses_bus_entry(&edge.end, *entry)
                    })
                }),
            };
            if in_use {
                return Err(CommandError::BusEntryInUse(*entry));
            }
            let removed = sheet
                .bus_entries
                .remove(entry)
                .ok_or(CommandError::MissingBusEntry(*entry))?;
            if let Some(index) = ctx.sheet_indexes.get_mut(sheet_id) {
                decrement_count(&mut index.bus_path_refs, &removed.bus);
            }
        }
        Command::MoveBusEntry {
            sheet,
            entry,
            bus_point,
            wire_point,
        } => {
            move_bus_entry(
                document,
                sheet,
                ctx.sheet_indexes.get_mut(sheet),
                *entry,
                *bus_point,
                *wire_point,
            )?;
        }
        Command::RenameBus {
            sheet,
            bus_path,
            name,
        } => {
            let parsed = BusName::parse(name)?;
            let sheet = document
                .sheets
                .get_mut(sheet)
                .ok_or_else(|| CommandError::MissingSheet(sheet.clone()))?;
            sheet
                .bus_paths
                .get_mut(bus_path)
                .ok_or(CommandError::MissingBusPath(*bus_path))?
                .name = parsed;
        }
        Command::Batch(commands) => {
            ctx.batch_depth += 1;
            let result = commands
                .iter()
                .try_for_each(|command| apply_unvalidated(document, command, ctx));
            ctx.batch_depth -= 1;
            result?;
        }
    }
    Ok(())
}

/// Move a sheet symbol (P4). Anchored wire endpoints follow the moved pins and
/// any leg made non-orthogonal by the move gains an inserted bend — the same
/// contract as [`transform_symbol`] for ordinary symbols.
fn move_sheet_symbol(
    document: &mut CoreDocument,
    sheet_id: &SheetId,
    mut index: Option<&mut SheetIndex>,
    sheet_symbol: SheetSymbolId,
    to: Point,
) -> Result<(), CommandError> {
    let sheet = document
        .sheets
        .get_mut(sheet_id)
        .ok_or_else(|| CommandError::MissingSheet(sheet_id.clone()))?;
    let pin_positions: BTreeMap<SheetPinId, Point> = {
        let instance = sheet
            .sheet_symbols
            .get_mut(&sheet_symbol)
            .ok_or(CommandError::MissingSheetSymbol(sheet_symbol))?;
        instance.position = to;
        instance
            .pins
            .keys()
            .filter_map(|pin| {
                instance
                    .absolute_pin_position(*pin)
                    .map(|position| (*pin, position))
            })
            .collect()
    };
    let mut new_nodes = Vec::new();
    for path in sheet.wire_paths.values_mut() {
        for edge in path.edges.values_mut() {
            sync_sheet_pin_endpoint(&mut edge.start, sheet_symbol, &pin_positions);
            sync_sheet_pin_endpoint(&mut edge.end, sheet_symbol, &pin_positions);
        }
        new_nodes.extend(orthogonalize_touching_edges(
            path,
            index.as_deref_mut(),
            |endpoint| endpoint_uses_sheet_symbol(endpoint, sheet_symbol),
        ));
    }
    for node in new_nodes {
        sheet.nodes.insert(node.id, node);
    }
    Ok(())
}

/// Move a hierarchical port (P4). Anchored wire endpoints follow it; moved legs
/// re-orthogonalize with an inserted bend.
fn move_hierarchical_port(
    document: &mut CoreDocument,
    sheet_id: &SheetId,
    mut index: Option<&mut SheetIndex>,
    port: HierarchicalPortId,
    to: Point,
) -> Result<(), CommandError> {
    let sheet = document
        .sheets
        .get_mut(sheet_id)
        .ok_or_else(|| CommandError::MissingSheet(sheet_id.clone()))?;
    sheet
        .hierarchical_ports
        .get_mut(&port)
        .ok_or(CommandError::MissingHierarchicalPort(port))?
        .position = to;
    let mut new_nodes = Vec::new();
    for path in sheet.wire_paths.values_mut() {
        for edge in path.edges.values_mut() {
            sync_port_endpoint(&mut edge.start, port, to);
            sync_port_endpoint(&mut edge.end, port, to);
        }
        new_nodes.extend(orthogonalize_touching_edges(
            path,
            index.as_deref_mut(),
            |endpoint| endpoint_uses_port(endpoint, port),
        ));
    }
    for node in new_nodes {
        sheet.nodes.insert(node.id, node);
    }
    Ok(())
}

/// Move a bus ripper (P5). Both the bus-side and wire-side points move; any wire
/// endpoint anchored to this ripper follows the new `wire_point`, and a leg the
/// move left non-orthogonal gains an inserted bend — the same contract as
/// [`move_hierarchical_port`].
fn move_bus_entry(
    document: &mut CoreDocument,
    sheet_id: &SheetId,
    mut index: Option<&mut SheetIndex>,
    entry: BusEntryId,
    bus_point: Point,
    wire_point: Point,
) -> Result<(), CommandError> {
    let sheet = document
        .sheets
        .get_mut(sheet_id)
        .ok_or_else(|| CommandError::MissingSheet(sheet_id.clone()))?;
    {
        let ripper = sheet
            .bus_entries
            .get_mut(&entry)
            .ok_or(CommandError::MissingBusEntry(entry))?;
        ripper.bus_point = bus_point;
        ripper.wire_point = wire_point;
    }
    let mut new_nodes = Vec::new();
    for path in sheet.wire_paths.values_mut() {
        for edge in path.edges.values_mut() {
            sync_bus_entry_endpoint(&mut edge.start, entry, wire_point);
            sync_bus_entry_endpoint(&mut edge.end, entry, wire_point);
        }
        new_nodes.extend(orthogonalize_touching_edges(
            path,
            index.as_deref_mut(),
            |endpoint| endpoint_uses_bus_entry(endpoint, entry),
        ));
    }
    for node in new_nodes {
        sheet.nodes.insert(node.id, node);
    }
    Ok(())
}

fn sync_bus_entry_endpoint(endpoint: &mut WireEndpoint, entry: BusEntryId, wire_point: Point) {
    if endpoint_uses_bus_entry(endpoint, entry) {
        endpoint.position = wire_point;
    }
}

fn endpoint_uses_bus_entry(endpoint: &WireEndpoint, entry: BusEntryId) -> bool {
    matches!(&endpoint.anchor, Anchor::BusEntry(id) if *id == entry)
}

fn sync_sheet_pin_endpoint(
    endpoint: &mut WireEndpoint,
    sheet_symbol: SheetSymbolId,
    positions: &BTreeMap<SheetPinId, Point>,
) {
    if let Anchor::SheetPin(sheet_pin) = &endpoint.anchor {
        if sheet_pin.sheet_symbol == sheet_symbol {
            if let Some(position) = positions.get(&sheet_pin.pin) {
                endpoint.position = *position;
            }
        }
    }
}

fn sync_port_endpoint(endpoint: &mut WireEndpoint, port: HierarchicalPortId, to: Point) {
    if endpoint_uses_port(endpoint, port) {
        endpoint.position = to;
    }
}

fn endpoint_uses_sheet_symbol(endpoint: &WireEndpoint, sheet_symbol: SheetSymbolId) -> bool {
    matches!(&endpoint.anchor, Anchor::SheetPin(sheet_pin) if sheet_pin.sheet_symbol == sheet_symbol)
}

fn endpoint_uses_port(endpoint: &WireEndpoint, port: HierarchicalPortId) -> bool {
    matches!(&endpoint.anchor, Anchor::Port(id) if *id == port)
}

/// Generic orthogonalization: for every edge one of whose endpoints satisfies
/// `touches` (a moved terminal) and that the move left non-orthogonal, insert a
/// single Free bend so the leg is orthogonal again. Deterministic bend ids
/// depend on the original edge and the new bend position.
fn orthogonalize_touching_edges(
    path: &mut WirePath,
    index: Option<&mut SheetIndex>,
    touches: impl Fn(&WireEndpoint) -> bool,
) -> Vec<TopologyNode> {
    orthogonalize_in_order(path, index, |endpoint| touches(endpoint).then_some(()))
}

fn orthogonalize_in_order<K: Ord>(
    path: &mut WirePath,
    mut index: Option<&mut SheetIndex>,
    priority: impl Fn(&WireEndpoint) -> Option<K>,
) -> Vec<TopologyNode> {
    // Each diagonal splits on the first pass touching it. A split can overwrite
    // a later candidate, but both replacement edges are always orthogonal.
    let mut candidates = Vec::new();
    for (slot, id) in path.edge_order.iter().enumerate() {
        let Some(edge) = path.edges.get(id) else {
            continue;
        };
        if edge.is_orthogonal() {
            continue;
        }
        if let Some(key) = priority(&edge.start)
            .into_iter()
            .chain(priority(&edge.end))
            .min()
        {
            candidates.push((key, slot));
        }
    }
    if candidates.is_empty() {
        return Vec::new();
    }
    candidates.sort_unstable();
    let mut new_nodes = Vec::new();
    let mut inserted = vec![None; path.edge_order.len()];
    for (_, slot) in candidates {
        let edge_id = path.edge_order[slot];
        let edge = &path.edges[&edge_id];
        if edge.is_orthogonal() {
            continue;
        }
        let edge = edge.clone();
        let bend = Point::new(edge.end.position.x, edge.start.position.y);
        let node_id = NodeId::new(Uuid::new_v5(
            &edge_id.0,
            format!("move-bend:{}:{}", bend.x, bend.y).as_bytes(),
        ));
        let second_id = WireEdgeId::new(Uuid::new_v5(
            &edge_id.0,
            format!("move-edge-second:{}:{}", bend.x, bend.y).as_bytes(),
        ));
        let bend_anchor = Anchor::Free(node_id);
        new_nodes.push(TopologyNode {
            id: node_id,
            kind: NodeKind::Free,
            position: bend,
        });
        let first = WireEdge {
            id: edge_id,
            start: edge.start,
            end: WireEndpoint {
                position: bend,
                anchor: bend_anchor.clone(),
            },
        };
        let second = WireEdge {
            id: second_id,
            start: WireEndpoint {
                position: bend,
                anchor: bend_anchor,
            },
            end: edge.end,
        };
        path.edges.insert(edge_id, first);
        let replaced = path.edges.insert(second_id, second);
        if let Some(index) = index.as_deref_mut() {
            // Both original terminals survive. Only the two bend endpoints
            // and the second edge are new, unless its deterministic id collided.
            *index.wire_node_refs.entry(node_id).or_default() += 2;
            if let Some(old) = replaced {
                let mut orphans = Vec::new();
                index.remove_endpoint_ref(&old.start, &mut orphans);
                index.remove_endpoint_ref(&old.end, &mut orphans);
                index.initial_orphan_free_nodes.extend(orphans);
            } else {
                increment_count(&mut index.wire_edge_refs, second_id);
            }
        }
        inserted[slot] = Some(second_id);
    }
    let mut next_order = Vec::with_capacity(path.edge_order.len() + new_nodes.len());
    for (id, second) in path.edge_order.drain(..).zip(inserted) {
        next_order.push(id);
        next_order.extend(second);
    }
    path.edge_order = next_order;
    new_nodes
}

fn transform_symbol(
    document: &mut CoreDocument,
    sheet_id: &SheetId,
    mut index: Option<&mut SheetIndex>,
    symbol_id: SymbolId,
    transform: impl FnOnce(&mut SymbolInstance),
) -> Result<(), CommandError> {
    let sheet = document
        .sheets
        .get_mut(sheet_id)
        .ok_or_else(|| CommandError::MissingSheet(sheet_id.clone()))?;
    let symbol = sheet
        .symbols
        .get_mut(&symbol_id)
        .ok_or(CommandError::MissingSymbol(symbol_id))?;
    transform(symbol);
    let pin_positions: BTreeMap<_, _> = symbol
        .pins
        .keys()
        .filter_map(|key| {
            symbol
                .absolute_pin_position(key)
                .map(|position| (key.clone(), position))
        })
        .collect();
    let mut new_nodes = Vec::new();
    for path in sheet.wire_paths.values_mut() {
        for edge in path.edges.values_mut() {
            sync_pin_endpoint(&mut edge.start, symbol_id, &pin_positions);
            sync_pin_endpoint(&mut edge.end, symbol_id, &pin_positions);
        }
        new_nodes.extend(orthogonalize_touching_edges(
            path,
            index.as_deref_mut(),
            |endpoint| endpoint_uses_symbol(endpoint, symbol_id),
        ));
    }
    for node in new_nodes {
        sheet.nodes.insert(node.id, node);
    }
    Ok(())
}

/// Batched multi-move (plan §4.3). Applies every move, then per affected path
/// either pure-translates it (both ends co-move by the same delta) or
/// orthogonalizes the moved-pin legs. Batching is what lets a co-selected drag
/// transform once instead of degrading through N sequential single moves.
fn move_symbols(
    document: &mut CoreDocument,
    moves: &[(SymbolId, Point)],
    ctx: &mut ApplyContext,
) -> Result<(), CommandError> {
    let mut by_sheet = BTreeMap::<SheetId, BTreeMap<SymbolId, Vector>>::new();
    for (symbol, to) in moves {
        let sheet_id = ctx
            .first_sheet(document, *symbol)
            .ok_or(CommandError::MissingSymbol(*symbol))?;
        let sheet = document
            .sheets
            .get_mut(&sheet_id)
            .ok_or_else(|| CommandError::MissingSheet(sheet_id.clone()))?;
        let instance = sheet
            .symbols
            .get_mut(symbol)
            .ok_or(CommandError::MissingSymbol(*symbol))?;
        by_sheet.entry(sheet_id).or_default().insert(
            *symbol,
            Vector::new(to.x - instance.position.x, to.y - instance.position.y),
        );
        instance.position = *to;
    }
    for (sheet_id, deltas) in by_sheet {
        let mut index = ctx.sheet_indexes.get_mut(&sheet_id);
        let sheet = document
            .sheets
            .get_mut(&sheet_id)
            .ok_or_else(|| CommandError::MissingSheet(sheet_id.clone()))?;
        // Pin positions after the move, for every moved symbol on this sheet.
        let mut pin_positions: BTreeMap<SymbolId, BTreeMap<PinKey, Point>> = BTreeMap::new();
        for symbol_id in deltas.keys() {
            if let Some(instance) = sheet.symbols.get(symbol_id) {
                let map = instance
                    .pins
                    .keys()
                    .filter_map(|key| {
                        instance
                            .absolute_pin_position(key)
                            .map(|position| (key.clone(), position))
                    })
                    .collect();
                pin_positions.insert(*symbol_id, map);
            }
        }

        let mut node_translation: BTreeMap<NodeId, Point> = BTreeMap::new();
        let mut new_free_nodes: Vec<TopologyNode> = Vec::new();
        for path in sheet.wire_paths.values_mut() {
            // Phase A: pin endpoints follow their symbols.
            for edge in path.edges.values_mut() {
                sync_moved_pin(&mut edge.start, &pin_positions);
                sync_moved_pin(&mut edge.end, &pin_positions);
            }
            // Phase B: classify co-move vs partial.
            let terminals = path_terminals(path);
            let co_move = terminals.and_then(|(start, end)| {
                let start_delta = terminal_delta(&start, &deltas)?;
                let end_delta = terminal_delta(&end, &deltas)?;
                (start_delta == end_delta).then_some(start_delta)
            });
            match co_move {
                Some(delta) => {
                    // Pure-translate: shift the whole wire, no re-bending.
                    for edge in path.edges.values_mut() {
                        for endpoint in [&mut edge.start, &mut edge.end] {
                            if let Anchor::Free(id) | Anchor::Junction(id) = &endpoint.anchor {
                                let moved = Point::new(
                                    endpoint.position.x.saturating_add(delta.dx),
                                    endpoint.position.y.saturating_add(delta.dy),
                                );
                                endpoint.position = moved;
                                node_translation.insert(*id, moved);
                            }
                        }
                    }
                }
                None => {
                    new_free_nodes.extend(orthogonalize_in_order(
                        path,
                        index.as_deref_mut(),
                        |endpoint| match &endpoint.anchor {
                            Anchor::Pin(pin) if deltas.contains_key(&pin.symbol_id) => {
                                Some(pin.symbol_id)
                            }
                            _ => None,
                        },
                    ));
                }
            }
        }
        for (id, position) in node_translation {
            if let Some(node) = sheet.nodes.get_mut(&id) {
                node.position = position;
            }
        }
        for node in new_free_nodes {
            sheet.nodes.insert(node.id, node);
        }
    }
    Ok(())
}

fn sync_moved_pin(
    endpoint: &mut WireEndpoint,
    pin_positions: &BTreeMap<SymbolId, BTreeMap<PinKey, Point>>,
) {
    if let Anchor::Pin(pin) = &endpoint.anchor {
        if let Some(position) = pin_positions
            .get(&pin.symbol_id)
            .and_then(|map| map.get(&pin.pin))
        {
            endpoint.position = *position;
        }
    }
}

fn path_terminals(path: &WirePath) -> Option<(WireEndpoint, WireEndpoint)> {
    let first = path.edge_order.first()?;
    let last = path.edge_order.last()?;
    let start = path.edges.get(first)?.start.clone();
    let end = path.edges.get(last)?.end.clone();
    Some((start, end))
}

fn terminal_delta(endpoint: &WireEndpoint, deltas: &BTreeMap<SymbolId, Vector>) -> Option<Vector> {
    let Anchor::Pin(pin) = &endpoint.anchor else {
        return None;
    };
    deltas.get(&pin.symbol_id).copied()
}

/// Segment nudge (plan §4.4): moves one edge along its perpendicular. Only the
/// edge's bend nodes (and the edges that share them) move; pins are immovable
/// and the rest of the net is untouched.
fn move_wire_edge(
    document: &mut CoreDocument,
    sheet_id: &SheetId,
    path_id: WirePathId,
    edge_id: WireEdgeId,
    to: Point,
) -> Result<(), CommandError> {
    let sheet = document
        .sheets
        .get_mut(sheet_id)
        .ok_or_else(|| CommandError::MissingSheet(sheet_id.clone()))?;
    let path = sheet
        .wire_paths
        .get(&path_id)
        .ok_or(CommandError::MissingWirePath(path_id))?;
    let edge = path
        .edges
        .get(&edge_id)
        .ok_or(CommandError::MissingWireEdge(edge_id))?;
    let horizontal = edge.start.position.y == edge.end.position.y;
    let vertical = edge.start.position.x == edge.end.position.x;
    if horizontal == vertical {
        // Both (zero-length) or neither (diagonal): not a nudgeable segment.
        return Err(CommandError::NonOrthogonalEdgeMove(edge_id));
    }
    let new_start = if horizontal {
        Point::new(edge.start.position.x, to.y)
    } else {
        Point::new(to.x, edge.start.position.y)
    };
    let new_end = if horizontal {
        Point::new(edge.end.position.x, to.y)
    } else {
        Point::new(to.x, edge.end.position.y)
    };

    let mut node_moves: Vec<(NodeId, Point)> = Vec::new();
    for (endpoint, target) in [(&edge.start, new_start), (&edge.end, new_end)] {
        match &endpoint.anchor {
            Anchor::Pin(pin) => return Err(CommandError::ImmovablePinEndpoint(pin.symbol_id)),
            Anchor::SheetPin(_) | Anchor::Port(_) | Anchor::BusEntry(_) => {
                return Err(CommandError::ImmovableTerminalEndpoint)
            }
            Anchor::Free(id) | Anchor::Junction(id) => node_moves.push((*id, target)),
        }
    }

    for (id, target) in &node_moves {
        if let Some(node) = sheet.nodes.get_mut(id) {
            node.position = *target;
        }
    }
    let moved: BTreeMap<NodeId, Point> = node_moves.into_iter().collect();
    // Sync the cached endpoint position of EVERY path referencing a moved node,
    // not just this edge's own path. A bent native wire imports as sibling
    // single-edge paths that share bend nodes (adapter `endpoint_anchor` mints
    // node id = v5(position)); moving a shared node while a sibling's cached
    // endpoint stays stale trips whole-document validation
    // (`AnchorPositionMismatch`). Mirrors how `MoveSymbols` syncs co-moved nodes.
    for path in sheet.wire_paths.values_mut() {
        for edge in path.edges.values_mut() {
            for endpoint in [&mut edge.start, &mut edge.end] {
                if let Anchor::Free(id) | Anchor::Junction(id) = &endpoint.anchor {
                    if let Some(target) = moved.get(id) {
                        endpoint.position = *target;
                    }
                }
            }
        }
    }
    Ok(())
}

/// Vivifies Free bend nodes a wire path references but that don't yet exist.
fn vivify_free_nodes(sheet: &mut Sheet) {
    let mut to_add: Vec<TopologyNode> = Vec::new();
    for path in sheet.wire_paths.values() {
        for edge in path.edges.values() {
            for endpoint in [&edge.start, &edge.end] {
                if let Anchor::Free(id) = &endpoint.anchor {
                    if !sheet.nodes.contains_key(id) {
                        to_add.push(TopologyNode {
                            id: *id,
                            kind: NodeKind::Free,
                            position: endpoint.position,
                        });
                    }
                }
            }
        }
    }
    for node in to_add {
        sheet.nodes.entry(node.id).or_insert(node);
    }
}

/// Removes Free bend nodes no wire (or no-connect) references anymore. Junction
/// nodes are never collected here — they carry electrical intent and are only
/// removed by an explicit `RemoveJunction`.
fn garbage_collect_free_nodes(sheet: &mut Sheet) {
    let mut referenced: BTreeSet<NodeId> = BTreeSet::new();
    for path in sheet.wire_paths.values() {
        for edge in path.edges.values() {
            for endpoint in [&edge.start, &edge.end] {
                if let Anchor::Free(id) | Anchor::Junction(id) = &endpoint.anchor {
                    referenced.insert(*id);
                }
            }
        }
    }
    for no_connect in sheet.no_connects.values() {
        if let Some(Anchor::Free(id) | Anchor::Junction(id)) = &no_connect.anchor {
            referenced.insert(*id);
        }
    }
    sheet
        .nodes
        .retain(|id, node| node.kind != NodeKind::Free || referenced.contains(id));
}

fn sync_pin_endpoint(
    endpoint: &mut WireEndpoint,
    symbol: SymbolId,
    positions: &BTreeMap<crate::core::PinKey, Point>,
) {
    if let Anchor::Pin(pin) = &endpoint.anchor {
        if pin.symbol_id == symbol {
            if let Some(position) = positions.get(&pin.pin) {
                endpoint.position = *position;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn split_edge(
    document: &mut CoreDocument,
    sheet_id: &SheetId,
    path_id: WirePathId,
    edge_id: WireEdgeId,
    at: Point,
    junction_id: NodeId,
    first_id: WireEdgeId,
    second_id: WireEdgeId,
    ctx: &mut ApplyContext,
) -> Result<(), CommandError> {
    let sheet = document
        .sheets
        .get_mut(sheet_id)
        .ok_or_else(|| CommandError::MissingSheet(sheet_id.clone()))?;
    let duplicate_edge = first_id == second_id
        || match ctx.index_for(sheet_id, sheet) {
            Some(index) => {
                index.wire_edge_refs.contains_key(&first_id)
                    || index.wire_edge_refs.contains_key(&second_id)
            }
            None => sheet.wire_paths.values().any(|path| {
                path.edges.contains_key(&first_id) || path.edges.contains_key(&second_id)
            }),
        };
    if duplicate_edge {
        return Err(CommandError::DuplicateEdgeId);
    }
    if sheet.nodes.contains_key(&junction_id) {
        return Err(CommandError::DuplicateNode(junction_id));
    }
    let path = sheet
        .wire_paths
        .get_mut(&path_id)
        .ok_or(CommandError::MissingWirePath(path_id))?;
    let edge = path
        .edges
        .remove(&edge_id)
        .ok_or(CommandError::MissingWireEdge(edge_id))?;
    if at == edge.start.position
        || at == edge.end.position
        || !at.is_on_orthogonal_segment(edge.start.position, edge.end.position)
    {
        return Err(CommandError::InvalidSplitPoint);
    }
    let anchor = Anchor::Junction(junction_id);
    let first = WireEdge {
        id: first_id,
        start: edge.start,
        end: WireEndpoint {
            position: at,
            anchor: anchor.clone(),
        },
    };
    let second = WireEdge {
        id: second_id,
        start: WireEndpoint {
            position: at,
            anchor,
        },
        end: edge.end,
    };
    path.edges.insert(first_id, first);
    path.edges.insert(second_id, second);
    let order_index = path
        .edge_order
        .iter()
        .position(|id| *id == edge_id)
        .ok_or(CommandError::MissingWireEdge(edge_id))?;
    path.edge_order
        .splice(order_index..=order_index, [first_id, second_id]);
    sheet.nodes.insert(
        junction_id,
        TopologyNode {
            id: junction_id,
            kind: NodeKind::Junction,
            position: at,
        },
    );
    if let Some(index) = ctx.sheet_indexes.get_mut(sheet_id) {
        decrement_count(&mut index.wire_edge_refs, &edge_id);
        increment_count(&mut index.wire_edge_refs, first_id);
        increment_count(&mut index.wire_edge_refs, second_id);
        // `first.end` and `second.start` both anchor to `Anchor::Junction(junction_id)`.
        *index.wire_node_refs.entry(junction_id).or_insert(0) += 2;
    }
    Ok(())
}

fn endpoint_uses_symbol(endpoint: &WireEndpoint, symbol: SymbolId) -> bool {
    matches!(&endpoint.anchor, Anchor::Pin(pin) if pin.symbol_id == symbol)
}

fn endpoint_uses_node(endpoint: &WireEndpoint, node: NodeId) -> bool {
    matches!(endpoint.anchor, Anchor::Junction(id) | Anchor::Free(id) if id == node)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{ElectricalPinType, Orientation, Pin, Rect};
    fn id(seed: u128) -> Uuid {
        Uuid::from_u128(seed)
    }

    fn empty_doc() -> (CoreDocument, SheetId) {
        let sid = SheetId::new("root");
        let mut doc = CoreDocument::empty();
        doc.sheets
            .insert(sid.clone(), Sheet::empty(sid.clone(), "Root", "/"));
        doc.sheet_order.push(sid.clone());
        (doc, sid)
    }

    fn one_pin_symbol(seed: u128, pos: Point) -> SymbolInstance {
        let sym_id = SymbolId::new(id(seed));
        let key = PinKey::new("1");
        SymbolInstance {
            id: sym_id,
            part_id: None,
            library_id: Some("Test:Sym".into()),
            reference: format!("U{seed}"),
            value: Some("10k".into()),
            position: pos,
            rotation: Rotation::R0,
            mirror: Mirror::None,
            fields: BTreeMap::new(),
            footprint_ref: None,
            pins: BTreeMap::from([(
                key.clone(),
                Pin {
                    key: key.clone(),
                    number: Some("1".into()),
                    name: "P1".into(),
                    electrical_type: ElectricalPinType::Passive,
                    offset: Point::ORIGIN,
                    orientation: Orientation::Right,
                    visible: true,
                },
            )]),
            pin_order: vec![key],
            body: Some(Rect::new(Point::new(-20, -20), Point::new(20, 20))),
        }
    }

    fn last_sheet_moves() -> (CoreDocument, Vec<(SymbolId, Point)>) {
        let (mut doc, root) = empty_doc();
        // 32 sheets, 62 symbols outside the first sheet.
        for i in 0..31 {
            let name = format!("a{i:02}");
            let id = SheetId::new(&name);
            doc.sheets
                .insert(id.clone(), Sheet::empty(id.clone(), &name, &name));
            if i != 0 {
                let filler = one_pin_symbol(100 + i, Point::ORIGIN);
                doc.sheets
                    .get_mut(&id)
                    .unwrap()
                    .symbols
                    .insert(filler.id, filler);
            }
            doc.sheet_order.push(id);
        }
        let sheet = doc.sheets.get_mut(&root).unwrap();
        let moves = (1..=32)
            .map(|seed| {
                let symbol = one_pin_symbol(seed, Point::ORIGIN);
                let id = symbol.id;
                sheet.symbols.insert(id, symbol);
                (id, Point::new(80, 80))
            })
            .collect();
        (doc, moves)
    }

    #[test]
    fn preview_last_sheet_lookup_work() {
        let (doc, moves) = last_sheet_moves();
        let index = crate::core::SpatialIndex::new(40).unwrap();
        let work = [1, 31, 32].map(|count| {
            LOOKUP_WORK.set((0, 0));
            let preview = crate::core::preview_move(&doc, &moves[..count], &index);
            assert_eq!(preview.symbol_positions.len(), count);
            LOOKUP_WORK.get()
        });
        assert_eq!(work, [(1, 0), (31, 0), (32, 1)]);
    }

    #[test]
    fn empty_sheets_reduce_lookup_cost() {
        let (mut doc, moves) = last_sheet_moves();
        for sheet in doc.sheets.values_mut().take(31) {
            sheet.symbols.clear();
        }
        LOOKUP_WORK.set((0, 0));
        let preview =
            crate::core::preview_move(&doc, &moves, &crate::core::SpatialIndex::new(40).unwrap());
        assert_eq!(preview.symbol_positions.len(), moves.len());
        assert_eq!(LOOKUP_WORK.get(), (32, 0));

        // Apply must still visit all 30 empty sheets. The budget covers
        // 32 * 16 / (2 + ceil(30 / 4)) = 51 scans.
        let mut ctx = ApplyContext::default();
        for probe in 1..=52 {
            assert_eq!(
                ctx.first_sheet(&doc, moves[0].0),
                Some(SheetId::new("root"))
            );
            assert_eq!(ctx.symbol_sheets.is_some(), probe > 51);
        }
    }

    #[test]
    fn apply_last_sheet_lookup_work() {
        let (mut doc, moves) = last_sheet_moves();
        let work = [1, 31, 32].map(|count| {
            LOOKUP_WORK.set((0, 0));
            apply_unvalidated(
                &mut doc,
                &Command::MoveSymbols(moves[..count].to_vec()),
                &mut ApplyContext::default(),
            )
            .unwrap();
            LOOKUP_WORK.get()
        });
        assert_eq!(work, [(1, 0), (31, 0), (32, 1)]);
    }

    #[test]
    fn duplicate_lookup_across_index_switch_and_edits() {
        let (mut doc, moves) = last_sheet_moves();
        let id = moves[0].0;
        let earlier = SheetId::new("a01");
        let mut ctx = ApplyContext::default();
        let place = Command::PlaceSymbol {
            sheet: earlier.clone(),
            symbol: one_pin_symbol(1, Point::new(40, 40)),
        };
        apply_unvalidated(&mut doc, &place, &mut ctx).unwrap();
        {
            let mut lookup = crate::core::engine::symbol_lookup(&doc);
            for probe in 1..=33 {
                assert_eq!(lookup(id), doc.symbol(id));
                assert_eq!(ctx.first_sheet(&doc, id), Some(earlier.clone()));
                assert_eq!(ctx.symbol_sheets.is_some(), probe > 31);
            }
        }
        apply_unvalidated(
            &mut doc,
            &Command::RemoveSymbol {
                sheet: earlier.clone(),
                symbol: id,
            },
            &mut ctx,
        )
        .unwrap();
        assert_eq!(ctx.first_sheet(&doc, id), Some(SheetId::new("root")));
        apply_unvalidated(&mut doc, &place, &mut ctx).unwrap();
        assert_eq!(ctx.first_sheet(&doc, id), Some(earlier));
    }

    #[test]
    fn alternating_moves_and_removals_build_one_index() {
        let (mut doc, sid) = empty_doc();
        let sheet = doc.sheets.get_mut(&sid).unwrap();
        let mut commands = vec![];
        for i in 0..=64 {
            let sym = one_pin_symbol(i, Point::ORIGIN);
            let node_id = NodeId::new(id(i));
            sheet.nodes.insert(
                node_id,
                TopologyNode {
                    id: node_id,
                    kind: NodeKind::Free,
                    position: Point::ORIGIN,
                },
            );
            if i > 0 {
                commands.push(Command::MoveSymbol {
                    sheet: sid.clone(),
                    symbol: SymbolId::new(id(0)),
                    to: Point::new(i as i64, 0),
                });
                commands.push(Command::RemoveSymbol {
                    sheet: sid.clone(),
                    symbol: sym.id,
                });
            }
            sheet.symbols.insert(sym.id, sym);
        }
        let mut ctx = ApplyContext {
            batch_depth: 1,
            ..Default::default()
        };
        let mut builds = 0;
        for command in commands {
            if matches!(command, Command::RemoveSymbol { .. })
                && !ctx.sheet_indexes.contains_key(&sid)
            {
                builds += 1;
            }
            apply_unvalidated(&mut doc, &command, &mut ctx).unwrap();
        }
        assert_eq!(builds, 1);
    }

    #[test]
    fn moved_anchors_keep_the_same_index_as_a_rebuild() {
        use crate::core::{PinAnchor, SheetPin, SheetPinAnchor};
        let (mut doc, sid) = empty_doc();
        let sheet = doc.sheets.get_mut(&sid).unwrap();
        let mut instance = one_pin_symbol(1, Point::ORIGIN);
        let symbol = instance.id;
        let key = PinKey::new("1");
        instance.pins.get_mut(&key).unwrap().offset = Point::new(40, 0);
        sheet.symbols.insert(symbol, instance);
        let port = HierarchicalPortId::new(id(2));
        sheet.hierarchical_ports.insert(
            port,
            HierarchicalPort {
                id: port,
                name: "P".into(),
                direction: Default::default(),
                position: Point::ORIGIN,
                orientation: Orientation::Right,
            },
        );
        let entry = BusEntryId::new(id(3));
        sheet.bus_entries.insert(
            entry,
            BusEntry {
                id: entry,
                bus: BusPathId::new(id(4)),
                member: "D0".into(),
                bus_point: Point::ORIGIN,
                wire_point: Point::ORIGIN,
            },
        );
        let sheet_symbol = SheetSymbolId::new(id(5));
        let pin = SheetPinId::new(id(6));
        sheet.sheet_symbols.insert(
            sheet_symbol,
            SheetSymbol {
                id: sheet_symbol,
                child: SheetId::new("child"),
                position: Point::ORIGIN,
                body: Rect::new(Point::ORIGIN, Point::new(80, 80)),
                pins: BTreeMap::from([(
                    pin,
                    SheetPin {
                        id: pin,
                        name: "P".into(),
                        direction: Default::default(),
                        side: Default::default(),
                        offset: Point::ORIGIN,
                    },
                )]),
                pin_order: vec![pin],
            },
        );
        let anchors = [
            Anchor::Pin(PinAnchor {
                symbol_id: symbol,
                pin: key,
                legacy: None,
            }),
            Anchor::Port(port),
            Anchor::BusEntry(entry),
            Anchor::SheetPin(SheetPinAnchor { sheet_symbol, pin }),
        ];
        let mut ctx = ApplyContext {
            batch_depth: 1,
            ..Default::default()
        };
        for (i, anchor) in anchors.into_iter().enumerate() {
            let uuid = id(100 + i as u128);
            let edge = WireEdgeId::new(uuid);
            let path = WirePath {
                id: WirePathId::new(uuid),
                logical_net: None,
                edge_order: vec![edge],
                edges: BTreeMap::from([(
                    edge,
                    WireEdge {
                        id: edge,
                        start: WireEndpoint {
                            anchor,
                            position: Point::ORIGIN,
                        },
                        end: WireEndpoint {
                            anchor: Anchor::Free(NodeId::new(uuid)),
                            position: Point::new(800, 0),
                        },
                    },
                )]),
            };
            apply_unvalidated(
                &mut doc,
                &Command::PutWirePath {
                    sheet: sid.clone(),
                    path,
                },
                &mut ctx,
            )
            .unwrap();
        }
        for i in 1..=12 {
            let to = Point::new(i * 80, i * 40);
            for command in [
                Command::MoveSheetSymbol {
                    sheet: sid.clone(),
                    sheet_symbol,
                    to,
                },
                Command::MoveHierarchicalPort {
                    sheet: sid.clone(),
                    port,
                    to,
                },
                Command::MoveBusEntry {
                    sheet: sid.clone(),
                    entry,
                    bus_point: to,
                    wire_point: to,
                },
                Command::MoveSymbol {
                    sheet: sid.clone(),
                    symbol,
                    to,
                },
                Command::RotateSymbol {
                    sheet: sid.clone(),
                    symbol,
                    rotation: if i % 2 == 0 {
                        Rotation::R0
                    } else {
                        Rotation::R90
                    },
                },
                Command::MirrorSymbol {
                    sheet: sid.clone(),
                    symbol,
                    mirror: if i % 2 == 0 { Mirror::None } else { Mirror::X },
                },
                Command::MoveSymbols(vec![(symbol, Point::new(-to.x, -to.y))]),
            ] {
                apply_unvalidated(&mut doc, &command, &mut ctx).unwrap();
                assert_eq!(
                    ctx.sheet_indexes[&sid],
                    SheetIndex::from_sheet(&doc.sheets[&sid]),
                    "{command:?}"
                );
            }
        }
    }
}
