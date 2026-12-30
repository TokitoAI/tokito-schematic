//! Geometry-authority orchestration built on the stateless [`crate::core::route`] core.
//!
//! Planning is pure and read-only over a borrowed [`CoreDocument`].
//! The preview projection ([`preview_move`]) never mutates, and the commit
//! helpers ([`reroute_net`], [`simplify_wire_paths`], [`infer_junctions`])
//! only *emit* [`Command`]s for the caller to run through the validating
//! command engine. [`NetRoutePlan::apply`] runs that engine atomically.
//! Connectivity is derived from anchors, never from where
//! copper currently overlaps (plan §2.4).

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::atomic::AtomicBool,
};

use uuid::Uuid;

use crate::core::{
    routing::{check_cancel, route_excluding},
    Anchor, Command, ConnectivitySnapshot, ControlledRouteError, Coord, CoreDocument, NetId,
    NodeId, NodeKind, PinAnchor, PinIdentity, Point, PreviewState, Rect, RouteEndpoint,
    RouteRequest, Sheet, SheetId, SpatialIndex, SymbolId, SymbolInstance, TopologyNode, Vector,
    WireEdge, WireEdgeId, WireEndpoint, WirePath, WirePathId,
};

/// Deterministic namespace for engine-generated topology ids.
const ENGINE_NS: Uuid = Uuid::from_u128(0x6b2f_1d84_9c3a_4e57_8f10_2a6b_5c4d_3e2f);

fn v5(parts: &str) -> Uuid {
    Uuid::new_v5(&ENGINE_NS, parts.as_bytes())
}

/// Stable obstacle id for a symbol body, so index sync is per-symbol (§4.9).
pub fn symbol_obstacle_id(id: SymbolId) -> crate::core::ObstacleId {
    crate::core::ObstacleId(id.0)
}

/// Builds the routing obstacle set for a sheet from symbol body rects (§4.1).
/// The core derives its own obstacles; native never has to supply them.
pub fn build_obstacle_index(
    sheet: &Sheet,
    bucket_size: Coord,
) -> Result<SpatialIndex, crate::core::RouteError> {
    obstacle_index(sheet, bucket_size, None).map_err(ControlledRouteError::legacy)
}

fn obstacle_index(
    sheet: &Sheet,
    bucket_size: Coord,
    cancel: Option<&AtomicBool>,
) -> Result<SpatialIndex, ControlledRouteError> {
    let mut index = SpatialIndex::new(bucket_size)?;
    for symbol in sheet.symbols.values() {
        check_cancel(cancel)?;
        if let Some(rect) = symbol.absolute_body_rect() {
            index.try_insert(symbol_obstacle_id(symbol.id), rect)?;
        }
    }
    Ok(index)
}

/// Incrementally syncs one symbol's obstacle rect (insert/remove that symbol's
/// rect only). The next spatial query rebuilds the cached hierarchy.
pub fn sync_symbol_obstacle(
    index: &mut SpatialIndex,
    symbol: &SymbolInstance,
) -> Result<(), crate::core::RouteError> {
    match symbol.absolute_body_rect() {
        Some(rect) => index.insert(symbol_obstacle_id(symbol.id), rect),
        None => {
            index.remove(symbol_obstacle_id(symbol.id));
            Ok(())
        }
    }
}

/// The exact wire paths a symbol move touches (plan §4.8): every path with an
/// endpoint anchored to one of the symbol's pins. Keeps reroute/simplify scoped
/// so a move never reaches a whole net wholesale (plan §2.3).
pub fn affected_wire_paths(document: &CoreDocument, symbol: SymbolId) -> Vec<WirePathId> {
    let mut result = Vec::new();
    for sheet in document.sheets.values() {
        for (path_id, path) in &sheet.wire_paths {
            let touches = path.edges.values().any(|edge| {
                endpoint_on_symbol(&edge.start, symbol) || endpoint_on_symbol(&edge.end, symbol)
            });
            if touches {
                result.push(*path_id);
            }
        }
    }
    result
}

fn endpoint_on_symbol(endpoint: &WireEndpoint, symbol: SymbolId) -> bool {
    matches!(&endpoint.anchor, Anchor::Pin(pin) if pin.symbol_id == symbol)
}

/// Ordered polyline endpoints of a continuous path, following `edge_order`.
fn path_endpoints(path: &WirePath) -> Vec<WireEndpoint> {
    let mut points = Vec::new();
    for (index, edge_id) in path.edge_order.iter().enumerate() {
        let Some(edge) = path.edges.get(edge_id) else {
            continue;
        };
        if index == 0 {
            points.push(edge.start.clone());
        }
        points.push(edge.end.clone());
    }
    points
}

// ---------------------------------------------------------------------------
// Preview (plan §4.2) — cheap, borrowing, zero mutation.
// ---------------------------------------------------------------------------

// Match CoreDocument::symbol even when an id occurs on multiple sheets.
// Keep single-sheet gestures allocation-free for this lookup.
pub(crate) fn symbol_lookup<'a>(
    document: &'a CoreDocument,
) -> impl FnMut(SymbolId) -> Option<&'a SymbolInstance> {
    let mut lookup = try_symbol_lookup(document, None);
    move |id| lookup(id).expect("unable to allocate symbol index")
}

fn try_symbol_lookup<'a>(
    document: &'a CoreDocument,
    cancel: Option<&'a AtomicBool>,
) -> impl FnMut(SymbolId) -> Result<Option<&'a SymbolInstance>, ControlledRouteError> {
    let mut sheets = document.sheets.values();
    let first = sheets.next();
    let mut populated = Vec::new();
    let mut others: Option<HashMap<SymbolId, &SymbolInstance>> = None;
    let mut scans_left = None;
    move |id| {
        if let Some(instance) = first.and_then(|sheet| sheet.symbols.get(&id)) {
            return Ok(Some(instance));
        }
        // Consume the remaining sheets only on the first miss.
        for sheet in sheets.by_ref() {
            check_cancel(cancel)?;
            if !sheet.symbols.is_empty() {
                populated.try_reserve(1)?;
                populated.push(sheet);
            }
        }
        if let Some(index) = &others {
            return Ok(index.get(&id).copied());
        }
        if crate::core::commands::scan_for_symbol(&mut scans_left, populated.iter().copied()) {
            return Ok(populated.iter().find_map(|sheet| sheet.symbols.get(&id)));
        }
        #[cfg(test)]
        crate::core::commands::count_symbol_index_build();
        let mut index = HashMap::new();
        for sheet in &populated {
            index.try_reserve(sheet.symbols.len())?;
            for (&key, instance) in &sheet.symbols {
                check_cancel(cancel)?;
                index.entry(key).or_insert(instance);
            }
        }
        let result = index.get(&id).copied();
        others = Some(index);
        Ok(result)
    }
}

/// Rubber-bands attached wire endpoints for the duration of a gesture. Cheap,
/// borrows `document`, clones nothing, validates nothing, mutates nothing
/// (plan §2.2, §2.7). Fidelity target is "orthogonal and legible" per the
/// decision gateway, not the final committed route (the settle-jump is by
/// design, plan §8).
pub fn preview_move(
    document: &CoreDocument,
    moves: &[(SymbolId, Point)],
    index: &SpatialIndex,
) -> PreviewState {
    let mut state = PreviewState::default();
    let mut deltas: BTreeMap<SymbolId, Vector> = BTreeMap::new();
    let mut lookup = symbol_lookup(document);
    for (symbol, to) in moves {
        if let Some(instance) = lookup(*symbol) {
            deltas.insert(
                *symbol,
                Vector::new(to.x - instance.position.x, to.y - instance.position.y),
            );
            state.symbol_positions.insert(*symbol, *to);
        }
    }

    for sheet in document.sheets.values() {
        for (path_id, path) in &sheet.wire_paths {
            let endpoints = path_endpoints(path);
            if endpoints.len() < 2 {
                continue;
            }
            // Per-vertex translation: only pin endpoints on a moved symbol move.
            let vertex_delta = |endpoint: &WireEndpoint| -> Option<Vector> {
                if let Anchor::Pin(pin) = &endpoint.anchor {
                    deltas.get(&pin.symbol_id).copied()
                } else {
                    None
                }
            };
            let first_delta = vertex_delta(&endpoints[0]);
            let last_delta = vertex_delta(&endpoints[endpoints.len() - 1]);
            let interior_moves = endpoints[1..endpoints.len() - 1]
                .iter()
                .any(|endpoint| vertex_delta(endpoint).is_some());
            if first_delta.is_none() && last_delta.is_none() && !interior_moves {
                continue; // path untouched by this move
            }

            let points: Vec<Point> = endpoints.iter().map(|e| e.position).collect();
            // Pure-translate when both ends co-move by the same delta (§4.3).
            let preview = match (first_delta, last_delta) {
                (Some(a), Some(b)) if a == b => {
                    points.iter().map(|p| translate(*p, a)).collect::<Vec<_>>()
                }
                _ => {
                    let moved: Vec<Point> = endpoints
                        .iter()
                        .map(|endpoint| match vertex_delta(endpoint) {
                            Some(delta) => translate(endpoint.position, delta),
                            None => endpoint.position,
                        })
                        .collect();
                    orthogonal_rubber_band(&moved, index)
                }
            };
            state
                .routes
                .insert(*path_id, crate::core::normalize(preview));
        }
    }
    state
}

fn translate(point: Point, delta: Vector) -> Point {
    Point::new(
        point.x.saturating_add(delta.dx),
        point.y.saturating_add(delta.dy),
    )
}

/// Reconnects a moved polyline with orthogonal L-bends, choosing a bend that
/// avoids obstacles when possible (keeps the preview legible).
fn orthogonal_rubber_band(points: &[Point], index: &SpatialIndex) -> Vec<Point> {
    let mut result: Vec<Point> = Vec::new();
    for (i, &point) in points.iter().enumerate() {
        if i == 0 {
            result.push(point);
            continue;
        }
        let previous = *result.last().expect("non-empty");
        if previous.x == point.x || previous.y == point.y {
            result.push(point);
            continue;
        }
        let bend_h = Point::new(point.x, previous.y);
        let bend_v = Point::new(previous.x, point.y);
        let bend = if segment_clear(index, previous, bend_h) && segment_clear(index, bend_h, point)
        {
            bend_h
        } else if segment_clear(index, previous, bend_v) && segment_clear(index, bend_v, point) {
            bend_v
        } else {
            bend_h
        };
        result.push(bend);
        result.push(point);
    }
    result
}

fn segment_clear(index: &SpatialIndex, a: Point, b: Point) -> bool {
    index
        .query(Rect::new(a, b))
        .is_ok_and(|hits| hits.is_empty())
}

// ---------------------------------------------------------------------------
// Junction inference (plan §4.5).
// ---------------------------------------------------------------------------

/// Reconciles junction dots against current geometry (plan §4.5). Emits
/// `AddJunction` exactly where a wire endpoint lands on another wire's interior
/// (a T), and `RemoveJunction` for any stale inferred dot that is no longer a T
/// and is not structurally wired in (so a changed layout never accumulates dead
/// dots — this is what keeps repeated drags idempotent). A pure `+` crossing,
/// where neither wire terminates at the crossing, yields nothing. Junctions
/// referenced by a wire endpoint anchor are structural and never removed here.
pub fn infer_junctions(document: &CoreDocument, sheet_id: &SheetId) -> Vec<Command> {
    let Some(sheet) = document.sheets.get(sheet_id) else {
        return Vec::new();
    };
    let mut segments: Vec<(Point, Point)> = Vec::new();
    let mut terminals: BTreeSet<Point> = BTreeSet::new();
    let mut anchored_nodes: BTreeSet<NodeId> = BTreeSet::new();
    for path in sheet.wire_paths.values() {
        // Endpoint degree within the path: bend corners and collinear chain
        // nodes are shared by two edges (degree 2) and are passage, not wire
        // termination. Only a path's true ends (degree 1) may form a T —
        // a rerouted path stepping ACROSS foreign copper must never weld the
        // nets just because a chain node landed on it (§2.4, tokito#318).
        let mut degree: BTreeMap<Point, usize> = BTreeMap::new();
        for edge in path.edges.values() {
            segments.push((edge.start.position, edge.end.position));
            *degree.entry(edge.start.position).or_default() += 1;
            *degree.entry(edge.end.position).or_default() += 1;
            for endpoint in [&edge.start, &edge.end] {
                if let Anchor::Junction(id) | Anchor::Free(id) = &endpoint.anchor {
                    anchored_nodes.insert(*id);
                }
            }
        }
        terminals.extend(
            degree
                .into_iter()
                .filter(|(_, count)| *count == 1)
                .map(|(point, _)| point),
        );
    }

    let existing: BTreeSet<Point> = sheet
        .nodes
        .values()
        .filter(|node| node.kind == NodeKind::Junction)
        .map(|node| node.position)
        .collect();

    // Resolve all terminal/junction stabbing queries in sweeps grouped by the
    // segment's fixed coordinate. The former `points × segments` scan made a
    // projection commit quadratic on large sheets even when no T existed.
    let candidates: BTreeSet<Point> = terminals
        .iter()
        .copied()
        .chain(existing.iter().copied())
        .collect();
    let mut horizontal = BTreeMap::<Coord, Vec<(Coord, Coord)>>::new();
    let mut vertical = BTreeMap::<Coord, Vec<(Coord, Coord)>>::new();
    for (start, end) in &segments {
        if start.y == end.y {
            horizontal
                .entry(start.y)
                .or_default()
                .push((start.x.min(end.x), start.x.max(end.x)));
        } else if start.x == end.x {
            vertical
                .entry(start.x)
                .or_default()
                .push((start.y.min(end.y), start.y.max(end.y)));
        }
    }
    let mut candidate_x_by_y = BTreeMap::<Coord, Vec<Coord>>::new();
    let mut candidate_y_by_x = BTreeMap::<Coord, Vec<Coord>>::new();
    for point in &candidates {
        candidate_x_by_y.entry(point.y).or_default().push(point.x);
        candidate_y_by_x.entry(point.x).or_default().push(point.y);
    }
    let mut tee_points = BTreeSet::new();
    for (y, coordinates) in candidate_x_by_y {
        if let Some(intervals) = horizontal.get_mut(&y) {
            for x in covered_interior_coordinates(intervals, &coordinates) {
                tee_points.insert(Point::new(x, y));
            }
        }
    }
    for (x, coordinates) in candidate_y_by_x {
        if let Some(intervals) = vertical.get_mut(&x) {
            for y in covered_interior_coordinates(intervals, &coordinates) {
                tee_points.insert(Point::new(x, y));
            }
        }
    }

    let mut commands = Vec::new();
    // Cull stale inferred dots: junctions that no wire anchors to and that are
    // no longer sitting on a T.
    for node in sheet.nodes.values() {
        if node.kind != NodeKind::Junction {
            continue;
        }
        if anchored_nodes.contains(&node.id) {
            continue; // structural junction — leave it alone
        }
        if !tee_points.contains(&node.position) {
            commands.push(Command::RemoveJunction {
                sheet: sheet_id.clone(),
                junction: node.id,
            });
        }
    }
    // Add dots for freshly formed Ts.
    for point in terminals {
        if existing.contains(&point) {
            continue;
        }
        if tee_points.contains(&point) {
            let id = NodeId::new(v5(&format!("junction:{sheet_id}:{}:{}", point.x, point.y)));
            commands.push(Command::AddJunction {
                sheet: sheet_id.clone(),
                junction: TopologyNode {
                    id,
                    kind: NodeKind::Junction,
                    position: point,
                },
            });
        }
    }
    commands
}

fn covered_interior_coordinates(
    intervals: &mut [(Coord, Coord)],
    coordinates: &[Coord],
) -> BTreeSet<Coord> {
    intervals.sort_unstable();
    let mut coordinates = coordinates.to_vec();
    coordinates.sort_unstable();
    coordinates.dedup();
    let mut active_ends = BTreeMap::<Coord, usize>::new();
    let mut interval_index = 0usize;
    let mut covered = BTreeSet::new();
    for coordinate in coordinates {
        while interval_index < intervals.len() && intervals[interval_index].0 < coordinate {
            *active_ends.entry(intervals[interval_index].1).or_default() += 1;
            interval_index += 1;
        }
        while active_ends
            .first_key_value()
            .is_some_and(|(&end, _)| end <= coordinate)
        {
            active_ends.pop_first();
        }
        if !active_ends.is_empty() {
            covered.insert(coordinate);
        }
    }
    covered
}

// ---------------------------------------------------------------------------
// Simplify (plan §4.6) — reuses the router's `normalize` rule.
// ---------------------------------------------------------------------------

/// Collapses redundant colinear bends left behind by a commit, preserving pin
/// and junction anchors (only plain Free bend vertices are removed). Emits a
/// `PutWirePath` per changed path. Runs only at commit, never mid-gesture
/// (plan §2.2, §4.6).
pub fn simplify_wire_paths(document: &CoreDocument, sheet_id: &SheetId) -> Vec<Command> {
    let Some(sheet) = document.sheets.get(sheet_id) else {
        return Vec::new();
    };
    let mut commands = Vec::new();
    for (path_id, path) in &sheet.wire_paths {
        let endpoints = path_endpoints(path);
        if endpoints.len() < 3 {
            continue;
        }
        let mut kept: Vec<WireEndpoint> = Vec::with_capacity(endpoints.len());
        kept.push(endpoints[0].clone());
        for i in 1..endpoints.len() - 1 {
            let previous = kept.last().expect("non-empty").position;
            let current = &endpoints[i];
            let next = endpoints[i + 1].position;
            let colinear = (previous.x == current.position.x && current.position.x == next.x)
                || (previous.y == current.position.y && current.position.y == next.y);
            let removable = colinear && matches!(current.anchor, Anchor::Free(_));
            if !removable {
                kept.push(current.clone());
            }
        }
        kept.push(endpoints[endpoints.len() - 1].clone());
        if kept.len() == endpoints.len() {
            continue;
        }
        commands.push(Command::PutWirePath {
            sheet: sheet_id.clone(),
            path: rebuild_path(*path_id, path.logical_net, &kept),
        });
    }
    commands
}

/// Rebuilds a path from an ordered endpoint list with deterministic edge ids.
fn rebuild_path(path_id: WirePathId, net: Option<NetId>, endpoints: &[WireEndpoint]) -> WirePath {
    let mut edges = BTreeMap::new();
    let mut edge_order = Vec::new();
    for window in endpoints.windows(2) {
        let start = window[0].clone();
        let end = window[1].clone();
        let edge_id = WireEdgeId::new(v5(&format!(
            "edge:{path_id}:{}:{}:{}:{}",
            start.position.x, start.position.y, end.position.x, end.position.y
        )));
        edges.insert(
            edge_id,
            WireEdge {
                id: edge_id,
                start,
                end,
            },
        );
        edge_order.push(edge_id);
    }
    WirePath {
        id: path_id,
        logical_net: net,
        edges,
        edge_order,
    }
}

// ---------------------------------------------------------------------------
// Net reroute (plan §4.7) — MST hops over the stateless router.
// ---------------------------------------------------------------------------

/// Re-routes a whole net as pairwise MST hops over the stateless [`crate::core::route`],
/// never a median trunk through symbol bodies (plan §4.7). Emits the removals
/// of the net's old paths followed by fresh `PutWirePath`s. Deterministic:
/// identical input yields byte-identical commands. Returns no commands on
/// routing failure, wire ID conflicts, changed bend occupancy at a name or
/// changed label or power-port ambiguity. Named sheets require a trial batch.
/// Callers must still validate the batch, including cross-type UUID uniqueness.
/// Snapshot and command construction use infallible allocations.
/// Use [`NetRouteSession`] to keep planning and application on the same document.
pub fn reroute_net(document: &CoreDocument, net: NetId) -> Vec<Command> {
    let snapshot = ConnectivitySnapshot::build(document);
    let Ok(edits) = plan_edits(document, &snapshot, net, None) else {
        return Vec::new();
    };
    let Ok(commands) = edits.into_commands(document, None) else {
        return Vec::new();
    };
    if touches_names(document, &commands) {
        // The legacy API returns detached commands. Simulate them only when
        // named attachments need the same topology check as controlled apply.
        let mut staged = document.clone();
        if crate::core::execute(&mut staged, Command::Batch(commands.clone())).is_err()
            || check_name_ambiguity(&snapshot.diagnostics, &staged).is_err()
        {
            return Vec::new();
        }
    }
    commands
}

/// One connectivity snapshot and the exclusive borrow of its source document.
/// Creating the snapshot uses infallible allocations. Dropping the session or
/// its plan leaves the document unchanged.
///
/// A snapshot cannot be substituted, even from an identical-looking document.
/// ```compile_fail,E0616
/// use crate::core::*;
/// fn substitute(doc: &mut CoreDocument, old: ConnectivitySnapshot) {
///     let mut session = NetRouteSession::new(doc);
///     session.snapshot = old;
/// }
/// ```
/// Edits cannot invalidate the snapshot before planning.
/// ```compile_fail,E0499
/// use crate::core::*;
/// fn edit(doc: &mut CoreDocument, net: NetId) {
///     let session = NetRouteSession::new(doc);
///     doc.sheets.clear();
///     session.plan(net, None).unwrap().apply().unwrap();
/// }
/// ```
pub struct NetRouteSession<'doc> {
    document: &'doc mut CoreDocument,
    snapshot: ConnectivitySnapshot,
}

impl<'doc> NetRouteSession<'doc> {
    pub fn new(document: &'doc mut CoreDocument) -> Self {
        Self {
            snapshot: ConnectivitySnapshot::build(document),
            document,
        }
    }

    /// Plan all hops without modifying the document. Storage reservations are
    /// fallible. Progress restarts at each hop. Callbacks own their allocations.
    /// A path shared with a different resolved net cannot be removed safely
    /// and yields `RouteError::NoPath` before any commands are emitted.
    /// The plan retains the cancellation flag and the exclusive document borrow.
    pub fn plan<'flag>(
        self,
        net: NetId,
        control: Option<&mut crate::core::RouteControl<'flag>>,
    ) -> Result<NetRoutePlan<'doc, 'flag>, ControlledRouteError> {
        let cancel = control.as_ref().map(|c| c.cancel);
        let edits = plan_edits(self.document, &self.snapshot, net, control)?;
        Ok(NetRoutePlan {
            document: self.document,
            diagnostics: self.snapshot.diagnostics,
            edits,
            cancel,
        })
    }
}

/// A single-use plan. No removals can be detached for later execution.
///
/// ```compile_fail,E0499
/// use crate::core::*;
/// fn edit(doc: &mut CoreDocument, net: NetId) {
///     let plan = NetRouteSession::new(doc).plan(net, None).unwrap();
///     doc.sheets.clear();
///     plan.apply().unwrap();
/// }
/// ```
/// The destination cannot be changed at application time.
/// ```compile_fail,E0061
/// use crate::core::*;
/// fn retarget(doc: &mut CoreDocument, other: &mut CoreDocument, net: NetId) {
///     let plan = NetRouteSession::new(doc).plan(net, None).unwrap();
///     plan.apply(other).unwrap();
/// }
/// ```
/// ```compile_fail,E0599
/// use crate::core::*;
/// fn detach(doc: &mut CoreDocument, net: NetId) {
///     let plan = NetRouteSession::new(doc).plan(net, None).unwrap();
///     let commands = plan.into_commands(None);
/// }
/// ```
#[must_use = "apply the plan or drop it to discard the reroute"]
pub struct NetRoutePlan<'doc, 'flag> {
    document: &'doc mut CoreDocument,
    diagnostics: Vec<crate::core::ConnectivityDiagnostic>,
    edits: NetEdits,
    cancel: Option<&'flag AtomicBool>,
}

/// A cancelled or failed materialization, or a rejected transaction.
#[derive(Debug, thiserror::Error)]
pub enum NetRouteApplyError {
    #[error("routed wire path ID {0} is already in use")]
    PathConflict(WirePathId),
    #[error("routed bend ID {0} is already in use")]
    BendConflict(NodeId),
    #[error("routed edge ID {0} is already in use")]
    EdgeConflict(WireEdgeId),
    #[error("changed wire anchor at a label or power port at {0:?}")]
    NamedAnchor(Point),
    #[error(transparent)]
    Routing(#[from] ControlledRouteError),
    #[error(transparent)]
    Command(#[from] crate::core::CommandError),
}

impl NetRoutePlan<'_, '_> {
    /// Materialize and validate one batch, then publish only if still active.
    /// Conflicting path and bend IDs reject the entire batch.
    /// Formatting IDs, building edge maps and staging the transaction use
    /// infallible allocations and can abort on allocation failure.
    pub fn apply(self) -> Result<(), NetRouteApplyError> {
        let commands = self.edits.into_commands(self.document, self.cancel)?;
        if commands.is_empty() {
            return Ok(());
        }
        // execute publishes on success. Stage separately so cancellation during
        // validation can still discard the entire edit, including removals.
        let verify_names = touches_names(self.document, &commands);
        let mut staged = self.document.clone();
        check_cancel(self.cancel)?;
        crate::core::execute(&mut staged, Command::Batch(commands))?;
        check_cancel(self.cancel)?;
        if verify_names {
            check_name_ambiguity(&self.diagnostics, &staged)?;
            check_cancel(self.cancel)?;
        }
        *self.document = staged;
        Ok(())
    }
}

fn touches_names(document: &CoreDocument, commands: &[Command]) -> bool {
    commands.iter().any(|command| {
        let (Command::PutWirePath { sheet, .. } | Command::RemoveWirePath { sheet, .. }) = command
        else {
            return false;
        };
        let sheet = &document.sheets[sheet];
        !sheet.labels.is_empty() || !sheet.power_ports.is_empty()
    })
}

// An occupied point can change from ambiguous to attached when a route
// joins two physical components. All names at one sheet coordinate share
// the same attachment, and wire edits cannot add or remove the names.
fn check_name_ambiguity(
    before: &[crate::core::ConnectivityDiagnostic],
    staged: &CoreDocument,
) -> Result<(), NetRouteApplyError> {
    use crate::core::ConnectivityDiagnostic::{AmbiguousLabelAttachment, AmbiguousPowerAttachment};
    fn ambiguous_sites(
        diagnostics: &[crate::core::ConnectivityDiagnostic],
    ) -> BTreeSet<(&SheetId, Point)> {
        diagnostics
            .iter()
            .filter_map(|diagnostic| match diagnostic {
                AmbiguousLabelAttachment {
                    sheet, position, ..
                }
                | AmbiguousPowerAttachment {
                    sheet, position, ..
                } => Some((sheet, *position)),
                _ => None,
            })
            .collect()
    }
    let after = ConnectivitySnapshot::build(staged);
    let old = ambiguous_sites(before);
    let new = ambiguous_sites(&after.diagnostics);
    if let Some((_, position)) = old.symmetric_difference(&new).next() {
        return Err(NetRouteApplyError::NamedAnchor(*position));
    }
    Ok(())
}

struct NetEdits {
    net: NetId,
    logical_net: Option<NetId>,
    steps: Vec<PlannedWire>,
}

enum PlannedWire {
    Remove {
        sheet: SheetId,
        path: WirePathId,
    },
    Put {
        sheet: SheetId,
        start: PinIdentity,
        end: PinIdentity,
        points: Vec<Point>,
    },
}

// The plan outlives its snapshot. Reserve before copying variable-length
// identifiers so planning never relies on an infallible String clone.
fn copy_id(value: &str) -> Result<String, ControlledRouteError> {
    let mut owned = String::new();
    owned.try_reserve_exact(value.len())?;
    owned.push_str(value);
    Ok(owned)
}

fn copy_pin(pin: &PinIdentity) -> Result<PinIdentity, ControlledRouteError> {
    Ok(PinIdentity {
        symbol: pin.symbol,
        key: crate::core::PinKey(copy_id(pin.key.as_str())?),
    })
}

impl NetEdits {
    fn into_commands(
        self,
        document: &CoreDocument,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<Command>, NetRouteApplyError> {
        check_cancel(cancel)?;
        let mut commands = Vec::new();
        commands
            .try_reserve_exact(self.steps.len())
            .map_err(ControlledRouteError::from)?;
        for step in self.steps {
            check_cancel(cancel)?;
            commands.push(match step {
                PlannedWire::Remove { sheet, path } => Command::RemoveWirePath { sheet, path },
                PlannedWire::Put {
                    sheet,
                    start,
                    end,
                    points,
                } => {
                    let path_id = WirePathId::new(v5(&format!(
                        "path:{}:{}:{}:{}:{}",
                        self.net, start.symbol, start.key, end.symbol, end.key
                    )));
                    let anchor = |pin: PinIdentity| {
                        Anchor::Pin(PinAnchor {
                            symbol_id: pin.symbol,
                            pin: pin.key,
                            legacy: None,
                        })
                    };
                    let path = routed_path(
                        path_id,
                        self.logical_net,
                        points,
                        anchor(start),
                        anchor(end),
                    )?;
                    Command::PutWirePath { sheet, path }
                }
            });
        }
        check_wire_edits(document, &commands, cancel)?;
        check_cancel(cancel)?;
        Ok(commands)
    }
}

// PutWirePath upserts paths and reuses existing free nodes. Neither action
// may claim a surviving wire, even if its bend is at the requested point.
fn check_wire_edits(
    document: &CoreDocument,
    commands: &[Command],
    cancel: Option<&AtomicBool>,
) -> Result<(), NetRouteApplyError> {
    if commands.is_empty() {
        return Ok(());
    }
    struct Bend<'a> {
        sheet: &'a SheetId,
        position: Point,
        replacing: bool,
    }
    let mut removed = HashSet::new();
    let mut edges = HashSet::new();
    let mut paths = HashMap::new();
    let mut bends = HashMap::new();
    for command in commands {
        check_cancel(cancel)?;
        match command {
            Command::RemoveWirePath { sheet, path } => {
                removed.try_reserve(1).map_err(ControlledRouteError::from)?;
                removed.insert((sheet, *path));
            }
            Command::PutWirePath { sheet, path } => {
                paths.try_reserve(1).map_err(ControlledRouteError::from)?;
                if paths.insert(path.id, sheet).is_some() {
                    return Err(NetRouteApplyError::PathConflict(path.id));
                }
                // Each interior bend ends exactly one edge.
                for edge in path.edges.values() {
                    check_cancel(cancel)?;
                    edges.try_reserve(1).map_err(ControlledRouteError::from)?;
                    if !edges.insert(edge.id) {
                        return Err(NetRouteApplyError::EdgeConflict(edge.id));
                    }
                    if let Anchor::Free(id) = edge.end.anchor {
                        bends.try_reserve(1).map_err(ControlledRouteError::from)?;
                        if bends
                            .insert(
                                id,
                                Bend {
                                    sheet,
                                    position: edge.end.position,
                                    replacing: false,
                                },
                            )
                            .is_some()
                        {
                            return Err(NetRouteApplyError::BendConflict(id));
                        }
                    }
                }
            }
            _ => unreachable!("net routing only emits wire edits"),
        }
    }
    // Names attach by coordinate, unlike wire anchors. Adding a distinct
    // component there can detach a label from an otherwise untouched net.
    // IDs may change at a retained position, and unlabelled bends can move
    // while retaining their IDs. Track ownership and occupancy separately.
    #[derive(Default)]
    struct Occupancy {
        removed: bool,
        added: bool,
    }
    let mut named = HashMap::new();
    for (sheet_id, sheet) in &document.sheets {
        check_cancel(cancel)?;
        for position in sheet
            .labels
            .values()
            .map(|label| label.position)
            .chain(sheet.power_ports.values().map(|port| port.position))
        {
            check_cancel(cancel)?;
            named.try_reserve(1).map_err(ControlledRouteError::from)?;
            named.insert((sheet_id, position), Occupancy::default());
        }
        for path in sheet.wire_paths.values() {
            check_cancel(cancel)?;
            let deleting = removed.contains(&(sheet_id, path.id));
            if let Some(destination) = paths.get(&path.id) {
                if !deleting || *destination != sheet_id {
                    return Err(NetRouteApplyError::PathConflict(path.id));
                }
            }
            for edge in path.edges.values() {
                check_cancel(cancel)?;
                if !deleting && edges.contains(&edge.id) {
                    return Err(NetRouteApplyError::EdgeConflict(edge.id));
                }
                for endpoint in [&edge.start, &edge.end] {
                    let (Anchor::Free(id) | Anchor::Junction(id)) = endpoint.anchor else {
                        continue;
                    };
                    if let Some(bend) = bends.get_mut(&id) {
                        if !deleting || bend.sheet != sheet_id {
                            return Err(NetRouteApplyError::BendConflict(id));
                        }
                        bend.replacing = true;
                    }
                    if deleting {
                        if let Some(site) = named.get_mut(&(sheet_id, endpoint.position)) {
                            site.removed = true;
                        }
                    }
                }
            }
        }
        for node in sheet.nodes.values() {
            check_cancel(cancel)?;
            if let Some(bend) = bends.get(&node.id) {
                if bend.sheet != sheet_id || !bend.replacing || node.kind != NodeKind::Free {
                    return Err(NetRouteApplyError::BendConflict(node.id));
                }
            }
        }
        for mark in sheet.no_connects.values() {
            check_cancel(cancel)?;
            if let Some(Anchor::Free(id)) = mark.anchor {
                if bends.contains_key(&id) {
                    return Err(NetRouteApplyError::BendConflict(id));
                }
            }
        }
    }
    for bend in bends.values() {
        check_cancel(cancel)?;
        if let Some(site) = named.get_mut(&(bend.sheet, bend.position)) {
            site.added = true;
        }
    }
    // Keep the reported conflict deterministic even with multiple labels.
    let mut first = None;
    for ((_, position), site) in named {
        check_cancel(cancel)?;
        if site.removed != site.added {
            first = Some(first.map_or(position, |p: Point| p.min(position)));
        }
    }
    if let Some(position) = first {
        return Err(NetRouteApplyError::NamedAnchor(position));
    }
    Ok(())
}

fn plan_edits(
    document: &CoreDocument,
    snapshot: &ConnectivitySnapshot,
    net: NetId,
    control: Option<&mut crate::core::RouteControl<'_>>,
) -> Result<NetEdits, ControlledRouteError> {
    let cancel = control.as_ref().map(|c| c.cancel);
    check_cancel(cancel)?;
    let mut plan = NetEdits {
        net,
        logical_net: document.logical_nets.contains_key(&net).then_some(net),
        steps: Vec::new(),
    };
    for resolved in snapshot.nets.values() {
        check_cancel(cancel)?;
        if resolved.id == net || resolved.logical_members.contains(&net) {
            // Removal operates on whole paths. Two components can share a
            // path record without sharing an anchor. Every resolved edge
            // belongs to one of these paths, so any excess edge is foreign.
            let mut remaining = resolved.edges.len();
            for (sheet, path) in &resolved.paths {
                check_cancel(cancel)?;
                remaining = remaining
                    .checked_sub(document.sheets[sheet].wire_paths[path].edges.len())
                    .ok_or(crate::core::RouteError::NoPath)?;
            }
            plan_net(document, resolved, &mut plan.steps, control)?;
            break;
        }
    }
    check_cancel(cancel)?;
    Ok(plan)
}

fn plan_net(
    document: &CoreDocument,
    resolved: &crate::core::ResolvedNet,
    steps: &mut Vec<PlannedWire>,
    mut control: Option<&mut crate::core::RouteControl<'_>>,
) -> Result<(), ControlledRouteError> {
    let cancel = control.as_ref().map(|c| c.cancel);
    // ResolvedNet's BTreeSet already provides the stable MST tie-break order.
    let mut pins = Vec::new();
    let mut pin_points = Vec::new();
    let mut sheet_id = resolved.paths.first().map(|(sheet, _)| sheet);
    let mut lookup = try_symbol_lookup(document, cancel);
    for identity in &resolved.pins {
        check_cancel(cancel)?;
        let Some(instance) = lookup(identity.symbol)? else {
            continue;
        };
        let Some(position) = instance.absolute_pin_position(&identity.key) else {
            continue;
        };
        let Some(pin) = instance.pins.get(&identity.key) else {
            continue;
        };
        let exit = pin
            .orientation
            .transformed(instance.mirror, instance.rotation);
        if sheet_id.is_none() {
            sheet_id = document.sheet_id_of_symbol(identity.symbol);
        }
        pins.try_reserve(1)?;
        pins.push((identity, RouteEndpoint::pin(position, exit)));
        pin_points.try_reserve(1)?;
        pin_points.push(position);
    }
    drop(lookup);
    check_cancel(cancel)?;
    let Some(sheet_id) = sheet_id else {
        return Ok(());
    };
    let Some(sheet) = document.sheets.get(sheet_id) else {
        return Ok(());
    };

    steps.try_reserve(resolved.paths.len())?;
    for (sheet, path) in &resolved.paths {
        check_cancel(cancel)?;
        steps.push(PlannedWire::Remove {
            sheet: SheetId(copy_id(sheet.as_str())?),
            path: *path,
        });
    }
    if pins.len() < 2 {
        return Ok(());
    }
    let index = obstacle_index(sheet, sheet.grid.spacing(), cancel)?;
    check_cancel(cancel)?;
    steps.try_reserve(pins.len() - 1)?;
    for (a, b) in spanning_hops(&pin_points, cancel)? {
        check_cancel(cancel)?;
        let (start, from) = pins[a];
        let (end, to) = pins[b];
        let excluded = [
            symbol_obstacle_id(start.symbol),
            symbol_obstacle_id(end.symbol),
        ];
        let request = RouteRequest::new(from, to, sheet.grid);
        let points = route_excluding(request, &index, &excluded, control.as_deref_mut())?;
        check_cancel(cancel)?;
        steps.push(PlannedWire::Put {
            sheet: SheetId(copy_id(sheet_id.as_str())?),
            start: copy_pin(start)?,
            end: copy_pin(end)?,
            points,
        });
    }
    Ok(())
}

/// Builds a wire path from routed points. Terminal anchors are the two pins;
/// interior bend vertices become Free anchors that `PutWirePath` vivifies.
fn routed_path(
    path_id: WirePathId,
    net: Option<NetId>,
    points: Vec<Point>,
    start_anchor: Anchor,
    end_anchor: Anchor,
) -> Result<WirePath, ControlledRouteError> {
    let normalized = crate::core::normalize(points);
    let last = normalized.len().saturating_sub(1);
    let mut endpoints = Vec::new();
    endpoints.try_reserve_exact(normalized.len().max(2))?;
    for (i, point) in normalized.iter().enumerate() {
        let anchor = if i == 0 {
            start_anchor.clone()
        } else if i == last {
            end_anchor.clone()
        } else {
            Anchor::Free(NodeId::new(v5(&format!(
                "bend:{path_id}:{i}:{}:{}",
                point.x, point.y
            ))))
        };
        endpoints.push(WireEndpoint {
            position: *point,
            anchor,
        });
    }
    if endpoints.len() < 2 {
        // Degenerate (coincident pins): keep a valid one-edge path anyway.
        endpoints.clear();
        endpoints.extend([
            WireEndpoint {
                position: normalized.first().copied().unwrap_or(Point::ORIGIN),
                anchor: start_anchor,
            },
            WireEndpoint {
                position: normalized.last().copied().unwrap_or(Point::ORIGIN),
                anchor: end_anchor,
            },
        ]);
    }
    Ok(rebuild_path(path_id, net, &endpoints))
}

/// Prim's MST over 2D points using Manhattan distance; returns index pairs
/// into `points`, one shorter than `points.len()` (or empty for `< 2`
/// points).
///
/// Deterministic and grows a single tree from `points[0]`: each step adds the
/// globally-cheapest frontier edge, ties broken by `(distance, min(i, j),
/// max(i, j))` ascending. This is the one MST-over-pins policy for the whole
/// workspace (tokito#667) — [`reroute_net`] is one caller; native callers
/// (both the interactive-reroute mirror and the generated-wiring trunk
/// fallback) call this directly instead of reimplementing it, Prim's or
/// Kruskal's, on their own point types.
///
/// Deliberately decoupled from [`PinIdentity`]/[`crate::core::Orientation`] — the
/// algorithm only ever needed positions, and a points-only signature is
/// reusable well outside a pin-routing context.
pub fn minimum_spanning_hops(points: &[Point]) -> Vec<(usize, usize)> {
    spanning_hops(points, None).expect("unable to allocate spanning tree")
}

fn spanning_hops(
    points: &[Point],
    cancel: Option<&AtomicBool>,
) -> Result<Vec<(usize, usize)>, ControlledRouteError> {
    let count = points.len();
    if count < 2 {
        return Ok(Vec::new());
    }
    let mut in_tree = Vec::new();
    in_tree.try_reserve_exact(count)?;
    in_tree.resize(count, false);
    in_tree[0] = true;
    // Maintain the globally best frontier edge `(distance, min(i, j), max(i, j))`
    // into each outside vertex `j`, matching the full frontier scan in O(N^2)
    // instead of O(N^3).
    let mut best_edge = Vec::new();
    best_edge.try_reserve_exact(count)?;
    best_edge.extend((0..count).map(|j| (manhattan(points[0], points[j]), 0, j)));
    let mut hops = Vec::new();
    hops.try_reserve_exact(count - 1)?;
    for _ in 1..count {
        check_cancel(cancel)?;
        let mut best: Option<(u64, usize, usize)> = None;
        let mut chosen_outside = 0;
        for j in 1..count {
            if in_tree[j] {
                continue;
            }
            let candidate = best_edge[j];
            if best.is_none_or(|current| candidate < current) {
                best = Some(candidate);
                chosen_outside = j;
            }
        }
        let Some((_, from, to)) = best else { break };
        in_tree[chosen_outside] = true;
        hops.push((from, to));
        let added = points[chosen_outside];
        for j in 1..count {
            if in_tree[j] {
                continue;
            }
            let candidate = (
                manhattan(added, points[j]),
                chosen_outside.min(j),
                chosen_outside.max(j),
            );
            if candidate < best_edge[j] {
                best_edge[j] = candidate;
            }
        }
    }
    Ok(hops)
}

fn manhattan(a: Point, b: Point) -> u64 {
    a.x.abs_diff(b.x).saturating_add(a.y.abs_diff(b.y))
}

#[cfg(test)]
mod minimum_spanning_hops_tests {
    use super::{minimum_spanning_hops, Point};

    #[test]
    fn empty_and_singleton_yield_no_hops() {
        assert_eq!(minimum_spanning_hops(&[]), Vec::new());
        assert_eq!(minimum_spanning_hops(&[Point::new(0, 0)]), Vec::new());
    }

    #[test]
    fn connects_every_point_exactly_once() {
        let points = vec![
            Point::new(0, 0),
            Point::new(30, 0),
            Point::new(60, 0),
            Point::new(30, 40),
        ];
        let hops = minimum_spanning_hops(&points);
        assert_eq!(hops.len(), points.len() - 1);
        let mut touched = std::collections::BTreeSet::new();
        for (a, b) in hops {
            touched.insert(a);
            touched.insert(b);
        }
        assert_eq!(touched.len(), points.len());
    }

    #[test]
    fn ties_break_by_ascending_index_pair() {
        // Three points equally spaced on a line: (0,1) and (1,2) tie at
        // distance 10; Prim from seed 0 must pick (0,1) then (1,2).
        let points = vec![Point::new(0, 0), Point::new(10, 0), Point::new(20, 0)];
        assert_eq!(minimum_spanning_hops(&points), vec![(0, 1), (1, 2)]);
    }

    #[test]
    fn is_deterministic_across_repeated_calls() {
        let points = vec![
            Point::new(5, 5),
            Point::new(-3, 8),
            Point::new(12, -4),
            Point::new(0, 0),
            Point::new(7, 1),
        ];
        let first = minimum_spanning_hops(&points);
        for _ in 0..5 {
            assert_eq!(minimum_spanning_hops(&points), first);
        }
    }
}
