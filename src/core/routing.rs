use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap},
    sync::{
        atomic::{AtomicBool, Ordering},
        OnceLock,
    },
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::core::{Coord, Grid, Orientation, Point, Vector};

/// Historical bucket limit for source compatibility. The index no longer uses buckets.
pub const MAX_SPATIAL_BUCKETS_PER_OPERATION: usize = 1_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObstacleId(pub Uuid);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub min: Point,
    pub max: Point,
}

impl Rect {
    pub fn new(first: Point, second: Point) -> Self {
        Self {
            min: Point::new(first.x.min(second.x), first.y.min(second.y)),
            max: Point::new(first.x.max(second.x), first.y.max(second.y)),
        }
    }

    pub fn expanded(self, amount: Coord) -> Self {
        Self {
            min: Point::new(
                self.min.x.saturating_sub(amount),
                self.min.y.saturating_sub(amount),
            ),
            max: Point::new(
                self.max.x.saturating_add(amount),
                self.max.y.saturating_add(amount),
            ),
        }
    }

    pub fn intersects(self, other: Self) -> bool {
        self.min.x <= other.max.x
            && self.max.x >= other.min.x
            && self.min.y <= other.max.y
            && self.max.y >= other.min.y
    }

    pub fn contains(self, point: Point) -> bool {
        point.x >= self.min.x
            && point.x <= self.max.x
            && point.y >= self.min.y
            && point.y <= self.max.y
    }
}

/// Immutable queries share a packed bounding-volume hierarchy. Edits invalidate
/// it once, so bulk inserts and per-symbol updates don't each rebuild the tree.
#[derive(Debug, Clone, Default)]
pub struct SpatialIndex {
    obstacles: HashMap<ObstacleId, Rect>,
    tree: OnceLock<Bvh>,
}

impl SpatialIndex {
    /// The bucket size is validated for compatibility, but no longer partitions space.
    pub fn new(bucket_size: Coord) -> Result<Self, RouteError> {
        if bucket_size <= 0 {
            return Err(RouteError::InvalidBucketSize(bucket_size));
        }
        Ok(Self::default())
    }

    /// Bulk load and build the hierarchy before the first query.
    pub fn from_obstacles(
        entries: impl IntoIterator<Item = (ObstacleId, Rect)>,
    ) -> Result<Self, ControlledRouteError> {
        let mut index = Self::default();
        for (id, rect) in entries {
            index.try_insert(id, rect)?;
        }
        index.tree(None)?;
        Ok(index)
    }

    pub fn insert(&mut self, id: ObstacleId, bounds: Rect) -> Result<(), RouteError> {
        self.try_insert(id, bounds)
            .map_err(ControlledRouteError::legacy)
    }

    pub(crate) fn try_insert(
        &mut self,
        id: ObstacleId,
        bounds: Rect,
    ) -> Result<(), ControlledRouteError> {
        if let Some(existing) = self.obstacles.get_mut(&id) {
            *existing = bounds;
        } else {
            self.obstacles.try_reserve(1)?;
            self.obstacles.insert(id, bounds);
        }
        self.tree.take();
        Ok(())
    }

    pub fn remove(&mut self, id: ObstacleId) -> Option<Rect> {
        let bounds = self.obstacles.remove(&id)?;
        self.tree.take();
        Some(bounds)
    }

    pub fn query(&self, bounds: Rect) -> Result<Vec<(ObstacleId, Rect)>, RouteError> {
        self.try_query(bounds).map_err(ControlledRouteError::legacy)
    }

    fn try_query(&self, bounds: Rect) -> Result<Vec<(ObstacleId, Rect)>, ControlledRouteError> {
        let mut hits = Vec::new();
        self.tree(None)?.visit(bounds, None, |id, rect| {
            hits.try_reserve(1)?;
            hits.push((id, rect));
            Ok(false)
        })?;
        hits.sort_unstable_by_key(|&(id, _)| id);
        Ok(hits)
    }

    pub fn obstacles(&self) -> impl Iterator<Item = (ObstacleId, Rect)> + '_ {
        let mut entries: Vec<_> = self
            .obstacles
            .iter()
            .map(|(&id, &rect)| (id, rect))
            .collect();
        entries.sort_unstable_by_key(|&(id, _)| id);
        entries.into_iter()
    }

    fn tree(&self, cancel: Option<&AtomicBool>) -> Result<&Bvh, ControlledRouteError> {
        if let Some(tree) = self.tree.get() {
            return Ok(tree);
        }
        // Never cache a cancelled or failed build. Concurrent readers can
        // race to publish, but only the first complete tree is retained.
        let tree = Bvh::build(&self.obstacles, cancel)?;
        check_cancel(cancel)?;
        Ok(self.tree.get_or_init(|| tree))
    }
}

#[derive(Debug, Clone)]
struct Bvh {
    entries: Vec<(ObstacleId, Rect)>,
    nodes: Vec<Node>,
}

#[derive(Debug, Clone)]
struct Node {
    bounds: Rect,
    // Preorder layout: skip the entire subtree on a miss, descend by
    // advancing one slot on a hit. Querying needs no stack or allocation.
    past: usize,
    leaf: std::ops::Range<usize>,
}

impl Bvh {
    fn build(
        obstacles: &HashMap<ObstacleId, Rect>,
        cancel: Option<&AtomicBool>,
    ) -> Result<Self, ControlledRouteError> {
        let mut entries = Vec::new();
        entries.try_reserve_exact(obstacles.len())?;
        for (&id, &rect) in obstacles {
            check_cancel(cancel)?;
            entries.push((id, rect));
        }
        let mut nodes = Vec::new();
        if !entries.is_empty() {
            Self::partition(&mut entries, 0, &mut nodes, cancel)?;
        }
        Ok(Self { entries, nodes })
    }

    fn partition(
        entries: &mut [(ObstacleId, Rect)],
        first: usize,
        nodes: &mut Vec<Node>,
        cancel: Option<&AtomicBool>,
    ) -> Result<(), ControlledRouteError> {
        let mut bounds = entries[0].1;
        for &(_, r) in entries.iter() {
            check_cancel(cancel)?;
            bounds.min.x = bounds.min.x.min(r.min.x);
            bounds.min.y = bounds.min.y.min(r.min.y);
            bounds.max.x = bounds.max.x.max(r.max.x);
            bounds.max.y = bounds.max.y.max(r.max.y);
        }
        let root = nodes.len();
        nodes.try_reserve(1)?;
        nodes.push(Node {
            bounds,
            past: root + 1,
            leaf: first..first + entries.len(),
        });
        if entries.len() > 8 {
            let split_x =
                bounds.max.x.abs_diff(bounds.min.x) >= bounds.max.y.abs_diff(bounds.min.y);
            let mid = entries.len() / 2;
            entries.select_nth_unstable_by_key(mid, |&(id, r)| {
                let (a, b) = if split_x {
                    (r.min.x, r.max.x)
                } else {
                    (r.min.y, r.max.y)
                };
                (i128::from(a) + i128::from(b), id)
            });
            let (left, right) = entries.split_at_mut(mid);
            Self::partition(left, first, nodes, cancel)?;
            Self::partition(right, first + mid, nodes, cancel)?;
            nodes[root].leaf = 0..0;
            nodes[root].past = nodes.len();
        }
        Ok(())
    }

    /// Stop early when a hit satisfies the visitor (e.g. a blocked edge).
    fn visit(
        &self,
        bounds: Rect,
        cancel: Option<&AtomicBool>,
        mut hit: impl FnMut(ObstacleId, Rect) -> Result<bool, ControlledRouteError>,
    ) -> Result<bool, ControlledRouteError> {
        let mut i = 0;
        while let Some(node) = self.nodes.get(i) {
            check_cancel(cancel)?;
            if !node.bounds.intersects(bounds) {
                i = node.past;
                continue;
            }
            for &(id, rect) in &self.entries[node.leaf.clone()] {
                if rect.intersects(bounds) && hit(id, rect)? {
                    return Ok(true);
                }
            }
            i += 1;
        }
        Ok(false)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BendMode {
    HorizontalFirst,
    VerticalFirst,
    #[default]
    Auto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteEndpoint {
    pub point: Point,
    /// Direction away from a pin body. `None` means an unconstrained endpoint.
    pub exit: Option<Orientation>,
}

impl RouteEndpoint {
    pub const fn free(point: Point) -> Self {
        Self { point, exit: None }
    }

    pub const fn pin(point: Point, exit: Orientation) -> Self {
        Self {
            point,
            exit: Some(exit),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RouteRequest {
    pub start: RouteEndpoint,
    pub end: RouteEndpoint,
    pub grid: Grid,
    pub bend_mode: BendMode,
    pub clearance: Coord,
    /// Ignored. Use [`route_controlled`] to cancel work.
    #[deprecated(note = "finite routing no longer has an expansion limit")]
    pub max_expansions: usize,
}

impl RouteRequest {
    #[allow(deprecated)]
    pub fn new(start: RouteEndpoint, end: RouteEndpoint, grid: Grid) -> Self {
        Self {
            start,
            end,
            grid,
            bend_mode: BendMode::Auto,
            clearance: 0,
            max_expansions: usize::MAX,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RouteError {
    #[error("spatial bucket size must be positive, got {0}")]
    InvalidBucketSize(Coord),
    #[error("route endpoints must be on the requested grid")]
    EndpointOffGrid,
    #[error("clearance must not be negative")]
    NegativeClearance,
    #[error("route coordinate overflow")]
    CoordinateOverflow,
    /// The legacy API cannot reserve routing storage. Box spans alone are no longer limited.
    #[error("spatial operation exceeds available storage")]
    SpatialQueryTooLarge,
    #[error("no orthogonal path exists")]
    NoPath,
}

/// Controlled calls distinguish interruption from a completed search.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ControlledRouteError {
    #[error(transparent)]
    Route(#[from] RouteError),
    #[error("route search cancelled")]
    Cancelled,
    #[error("out of memory while routing")]
    OutOfMemory,
}

impl ControlledRouteError {
    pub(crate) fn legacy(self) -> RouteError {
        match self {
            Self::Route(error) => error,
            Self::OutOfMemory => RouteError::SpatialQueryTooLarge,
            Self::Cancelled => unreachable!("legacy calls have no cancellation flag"),
        }
    }
}

impl From<std::collections::TryReserveError> for ControlledRouteError {
    fn from(_: std::collections::TryReserveError) -> Self {
        Self::OutOfMemory
    }
}

/// Cooperative control for a route. Progress counts queue pops across both
/// search passes. The callback may set the cancel flag.
pub struct RouteControl<'a> {
    pub cancel: &'a AtomicBool,
    pub on_progress: Option<&'a mut dyn FnMut(usize)>,
}

pub(crate) fn check_cancel(cancel: Option<&AtomicBool>) -> Result<(), ControlledRouteError> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return Err(ControlledRouteError::Cancelled);
    }
    Ok(())
}

/// Routes one local orthogonal connection without mutating document topology.
/// Storage failures map to [`RouteError::SpatialQueryTooLarge`]. Use
/// [`route_controlled`] to distinguish allocation failure explicitly.
pub fn route(request: RouteRequest, obstacles: &SpatialIndex) -> Result<Vec<Point>, RouteError> {
    route_controlled(request, obstacles, None).map_err(ControlledRouteError::legacy)
}

/// Like [`route`], with cancellation and optional progress. No partial path is returned.
pub fn route_controlled(
    request: RouteRequest,
    obstacles: &SpatialIndex,
    control: Option<&mut RouteControl<'_>>,
) -> Result<Vec<Point>, ControlledRouteError> {
    let cancel = control.as_ref().map(|c| c.cancel);
    let result = route_excluding(request, obstacles, &[], control);
    check_cancel(cancel)?;
    result
}

pub(crate) fn route_excluding(
    request: RouteRequest,
    obstacles: &SpatialIndex,
    excluded: &[ObstacleId],
    mut control: Option<&mut RouteControl<'_>>,
) -> Result<Vec<Point>, ControlledRouteError> {
    let cancel = control.as_ref().map(|c| c.cancel);
    check_cancel(cancel)?;
    let spacing = request.grid.spacing();
    let on_grid = |p: Point| spacing > 0 && p.x % spacing == 0 && p.y % spacing == 0;
    if !on_grid(request.start.point) || !on_grid(request.end.point) {
        return Err(RouteError::EndpointOffGrid.into());
    }
    if request.clearance < 0 {
        return Err(RouteError::NegativeClearance.into());
    }
    let start = exit_point(request.start, spacing)?;
    let end = exit_point(request.end, spacing)?;
    let tree = obstacles.tree(cancel)?;
    check_cancel(cancel)?;
    let scene = Scene {
        tree,
        excluded,
        allowed: [request.start.point, start, end, request.end.point],
        request,
        cancel,
    };
    if !scene.clear(request.start.point, start)? || !scene.clear(end, request.end.point)? {
        return Err(RouteError::NoPath.into());
    }

    // Any route leaving the four-step corridor costs at least ten extra
    // steps. Only accept a local optimum when no outside route can tie it.
    let corridor =
        (0..CORRIDOR_STEPS).fold(Rect::new(start, end), |bounds, _| bounds.expanded(spacing));
    let mut pops = 0_usize;
    let mut progress = || {
        pops = pops.saturating_add(1);
        if let Some(callback) = control.as_mut().and_then(|c| c.on_progress.as_mut()) {
            callback(pops);
        }
        check_cancel(cancel)
    };
    let (local, complete) = scene.axes(corridor)?;
    if let Some(path) = scene.search(&local, !complete, &mut progress)? {
        return Ok(path);
    }
    if complete {
        return Err(RouteError::NoPath.into());
    }
    drop(local);
    let (full, _) = scene.axes(Rect::new(
        Point::new(Coord::MIN, Coord::MIN),
        Point::new(Coord::MAX, Coord::MAX),
    ))?;
    scene
        .search(&full, false, &mut progress)?
        .ok_or(RouteError::NoPath.into())
}

const CORRIDOR_STEPS: u128 = 4;

struct Scene<'a> {
    tree: &'a Bvh,
    excluded: &'a [ObstacleId],
    allowed: [Point; 4],
    request: RouteRequest,
    cancel: Option<&'a AtomicBool>,
}

impl Scene<'_> {
    // Expand the query for the broad phase and only inflate intersecting
    // obstacles. This keeps a single shared index for all clearances.
    fn visit(
        &self,
        bounds: Rect,
        mut hit: impl FnMut(Rect) -> Result<bool, ControlledRouteError>,
    ) -> Result<bool, ControlledRouteError> {
        let clearance = self.request.clearance;
        self.tree
            .visit(bounds.expanded(clearance), self.cancel, |id, rect| {
                if self.excluded.contains(&id) {
                    return Ok(false);
                }
                hit(rect.expanded(clearance))
            })
    }

    fn clear(&self, start: Point, end: Point) -> Result<bool, ControlledRouteError> {
        let bounds = Rect::new(start, end);
        let start_allowed = self.allowed.contains(&start);
        let end_allowed = self.allowed.contains(&end);
        if start == end && start_allowed {
            return Ok(true);
        }
        Ok(!self.visit(bounds, |r| {
            Ok(
                !((start_allowed && r.contains(start) && !r.contains(end) && bounds != r)
                    || (end_allowed && r.contains(end) && !r.contains(start) && bounds != r)),
            )
        })?)
    }

    fn axes(&self, bounds: Rect) -> Result<(Axes, bool), ControlledRouteError> {
        let spacing = self.request.grid.spacing();
        let mut axes = Axes::default();
        for point in self.allowed {
            // Adjacent lines keep every edge touching an exemption exactly
            // one grid step long, even inside a very large obstacle.
            for (axis, value) in [(&mut axes.x, point.x), (&mut axes.y, point.y)] {
                axis.try_reserve(3)?;
                axis.push(value);
                axis.extend(value.checked_sub(spacing));
                axis.extend(value.checked_add(spacing));
            }
        }
        let mut count = 0;
        self.visit(bounds, |rect| {
            axes.add(rect, spacing)?;
            count += 1;
            Ok(false)
        })?;
        for axis in [&mut axes.x, &mut axes.y] {
            check_cancel(self.cancel)?;
            axis.sort_unstable();
            axis.dedup();
            check_cancel(self.cancel)?;
        }
        Ok((axes, count == self.tree.entries.len()))
    }
}

#[derive(Default)]
struct Axes {
    x: Vec<Coord>,
    y: Vec<Coord>,
}

impl Axes {
    // A bend in an empty strip can slide to a terminal or the closest
    // outside grid line of a rectangle without adding length or bends.
    // The outermost such lines also bound all useful detours. Only omit
    // lines outside the representable grid, never round them onto a wall.
    fn add(&mut self, rect: Rect, spacing: Coord) -> Result<(), ControlledRouteError> {
        let s = i128::from(spacing);
        for (axis, lo, hi) in [
            (&mut self.x, rect.min.x, rect.max.x),
            (&mut self.y, rect.min.y, rect.max.y),
        ] {
            axis.try_reserve(2)?;
            let before = (i128::from(lo) - 1).div_euclid(s) * s;
            let after = (i128::from(hi).div_euclid(s) + 1) * s;
            axis.extend(Coord::try_from(before));
            axis.extend(Coord::try_from(after));
        }
        Ok(())
    }
}

fn exit_point(endpoint: RouteEndpoint, spacing: Coord) -> Result<Point, RouteError> {
    let Some(direction) = endpoint.exit else {
        return Ok(endpoint.point);
    };
    let unit = direction.as_vector();
    endpoint
        .point
        .checked_add(Vector::new(
            unit.dx
                .checked_mul(spacing)
                .ok_or(RouteError::CoordinateOverflow)?,
            unit.dy
                .checked_mul(spacing)
                .ok_or(RouteError::CoordinateOverflow)?,
        ))
        .ok_or(RouteError::CoordinateOverflow)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Direction {
    None,
    Horizontal,
    Vertical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct QueueKey {
    estimated_steps: u128,
    bends: usize,
    direction_preference: u8,
    steps: u128,
    y: Coord,
    x: Coord,
    direction: Direction,
}

type SearchState = (Point, Direction);

#[derive(Clone, Copy)]
struct SearchVisit {
    cost: (u128, usize),
    parent: Option<SearchState>,
}

impl Scene<'_> {
    fn search(
        &self,
        axes: &Axes,
        local: bool,
        progress: &mut impl FnMut() -> Result<(), ControlledRouteError>,
    ) -> Result<Option<Vec<Point>>, ControlledRouteError> {
        let [_, start, end, _] = self.allowed;
        let spacing = self.request.grid.spacing();
        let bend_mode = self.request.bend_mode;
        let mut frontier = BinaryHeap::new();
        let first = queue_key(start, end, Direction::None, 0, 0, spacing, bend_mode);
        frontier.try_reserve(1)?;
        frontier.push(Reverse(first));
        // Only the heap drives traversal. Allocate states on discovery,
        // never the Cartesian product of the two axes.
        let mut visits = HashMap::new();
        visits.try_reserve(1)?;
        visits.insert(
            (start, Direction::None),
            SearchVisit {
                cost: (0, 0),
                parent: None,
            },
        );

        while let Some(Reverse(key)) = frontier.pop() {
            progress()?;
            if local && key.estimated_steps > first.estimated_steps + 2 * CORRIDOR_STEPS {
                return Ok(None);
            }
            let point = Point::new(key.x, key.y);
            let direction = key.direction;
            let state = (point, direction);
            let (steps, bends) = visits[&state].cost;
            if (steps, bends) != (key.steps, key.bends) {
                continue;
            }
            if point == end {
                let mut points = Vec::new();
                points.try_reserve(2)?;
                points.push(self.request.end.point);
                let mut cursor = Some(state);
                while let Some(current) = cursor {
                    check_cancel(self.cancel)?;
                    points.try_reserve(2)?;
                    points.push(current.0);
                    cursor = visits[&current].parent;
                }
                points.push(self.request.start.point);
                points.reverse();
                return Ok(Some(normalize(points)));
            }

            let x = axes
                .x
                .binary_search(&point.x)
                .expect("search stays on grid");
            let y = axes
                .y
                .binary_search(&point.y)
                .expect("search stays on grid");
            for (next_direction, delta) in neighbor_order(bend_mode) {
                let Some(&nx) = axes.x.get(x.wrapping_add_signed(delta.dx as isize)) else {
                    continue;
                };
                let Some(&ny) = axes.y.get(y.wrapping_add_signed(delta.dy as isize)) else {
                    continue;
                };
                let next = Point::new(nx, ny);
                let next_steps = steps + distance(point, next, spacing);
                let next_bends = bends
                    + usize::from(direction != Direction::None && direction != next_direction)
                    + usize::from(
                        direction == Direction::None && disfavored(bend_mode, next_direction),
                    );
                let next_state = (next, next_direction);
                let next_cost = (next_steps, next_bends);
                if visits
                    .get(&next_state)
                    .is_some_and(|existing| existing.cost <= next_cost)
                    || !self.clear(point, next)?
                {
                    continue;
                }
                visits.try_reserve(1)?;
                visits.insert(
                    next_state,
                    SearchVisit {
                        cost: next_cost,
                        parent: Some(state),
                    },
                );
                frontier.try_reserve(1)?;
                frontier.push(Reverse(queue_key(
                    next,
                    end,
                    next_direction,
                    next_steps,
                    next_bends,
                    spacing,
                    bend_mode,
                )));
            }
        }
        Ok(None)
    }
}

fn distance(point: Point, end: Point, spacing: Coord) -> u128 {
    (u128::from(point.x.abs_diff(end.x)) + u128::from(point.y.abs_diff(end.y))) / spacing as u128
}

fn disfavored(mode: BendMode, direction: Direction) -> bool {
    matches!(
        (mode, direction),
        (BendMode::HorizontalFirst, Direction::Vertical)
            | (BendMode::VerticalFirst, Direction::Horizontal)
    )
}

fn queue_key(
    point: Point,
    end: Point,
    direction: Direction,
    steps: u128,
    bends: usize,
    spacing: Coord,
    bend_mode: BendMode,
) -> QueueKey {
    QueueKey {
        estimated_steps: steps + distance(point, end, spacing),
        bends,
        direction_preference: u8::from(disfavored(bend_mode, direction)),
        steps,
        y: point.y,
        x: point.x,
        direction,
    }
}

fn neighbor_order(mode: BendMode) -> [(Direction, Vector); 4] {
    let horizontal = [
        (Direction::Horizontal, Vector::new(1, 0)),
        (Direction::Horizontal, Vector::new(-1, 0)),
    ];
    let vertical = [
        (Direction::Vertical, Vector::new(0, 1)),
        (Direction::Vertical, Vector::new(0, -1)),
    ];
    match mode {
        BendMode::VerticalFirst => [vertical[0], vertical[1], horizontal[0], horizontal[1]],
        BendMode::HorizontalFirst | BendMode::Auto => {
            [horizontal[0], horizontal[1], vertical[0], vertical[1]]
        }
    }
}

/// Collapses duplicate and colinear points so a polyline keeps only its
/// corners. Exposed (plan §4.6, gateway ruling) so `simplify_wire_paths` can
/// reuse the router's exact bend-reduction rule instead of duplicating it.
pub fn normalize(mut points: Vec<Point>) -> Vec<Point> {
    let mut len = 0;
    for i in 0..points.len() {
        let point = points[i];
        if len > 0 && points[len - 1] == point {
            continue;
        }
        if len >= 2 {
            let a = points[len - 2];
            let b = points[len - 1];
            if (a.x == b.x && b.x == point.x) || (a.y == b.y && b.y == point.y) {
                len -= 1;
            }
        }
        points[len] = point;
        len += 1;
    }
    points.truncate(len);
    points
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compressed_search_matches_unit_grid_paths() {
        // Compare with one-step neighbors throughout a box known to include
        // every useful detour. Vary overlapping walls, clearance and tie breaks.
        let unit = Axes {
            x: (-12..=12).collect(),
            y: (-12..=12).collect(),
        };
        let start = Point::new(-9, -4);
        let end = Point::new(9, 4);
        let mut request = RouteRequest::new(
            RouteEndpoint::free(start),
            RouteEndpoint::free(end),
            Grid::new(1).unwrap(),
        );
        let mut seed = 42_u64;
        let mut draw = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 32) as i64
        };
        for case in 0..96 {
            let index = SpatialIndex::from_obstacles((0..8).map(|id| {
                let x = draw() % 13 - 6;
                let y = draw() % 13 - 6;
                let bounds =
                    Rect::new(Point::new(x, y), Point::new(x + draw() % 3, y + draw() % 4));
                (ObstacleId(Uuid::from_u128(id)), bounds)
            }))
            .unwrap();
            request.bend_mode = [
                BendMode::HorizontalFirst,
                BendMode::VerticalFirst,
                BendMode::Auto,
            ][case % 3];
            request.clearance = (case % 2) as Coord;
            let scene = Scene {
                tree: index.tree(None).unwrap(),
                excluded: &[],
                allowed: [start, start, end, end],
                request,
                cancel: None,
            };
            let expected = scene
                .search(&unit, false, &mut || Ok(()))
                .unwrap()
                .ok_or(RouteError::NoPath);
            assert_eq!(route(request, &index), expected, "case {case}");
        }
    }

    #[test]
    fn edge_intersections_match_the_public_query_with_overlapping_boxes() {
        let mut index = SpatialIndex::new(10).unwrap();
        for (i, ((x1, y1), (x2, y2))) in [
            ((-20, -5), (0, 10)),
            ((-3, 0), (12, 0)),
            ((10, 0), (20, 20)),
        ]
        .into_iter()
        .enumerate()
        {
            index
                .insert(
                    ObstacleId(Uuid::from_u128(i as u128)),
                    Rect::new(Point::new(x1, y1), Point::new(x2, y2)),
                )
                .unwrap();
        }
        for y in [-10, 0, 10, 20] {
            for x in [-25, -10, 0, 10, 20] {
                let bounds = Rect::new(Point::new(x, y), Point::new(x + 10, y));
                let blocks = |rect: Rect| !rect.contains(bounds.min);
                assert_eq!(
                    index
                        .tree(None)
                        .unwrap()
                        .visit(bounds, None, |_, r| Ok(blocks(r)))
                        .unwrap(),
                    index.query(bounds).unwrap().iter().any(|(_, r)| blocks(*r)),
                );
            }
        }
        let oversized = Rect::new(Point::new(i64::MIN, 0), Point::new(i64::MAX, 0));
        assert!(index
            .tree(None)
            .unwrap()
            .visit(oversized, None, |_, _| Ok(true))
            .unwrap());
    }
}
