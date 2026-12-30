//! Wiring decisions for generated (AI-applied) schematics — board #540.
//!
//! This module holds the *decisions* only: which nets become copper, in what
//! order they are routed, where a shared trunk sits, and how a rail's pins
//! cluster. It is pure geometry over plain data — no `SchematicEditor`, no
//! core document, no egui — so every rule here is unit-testable without a GUI.
//! `state.rs` owns the mutation that carries a decision out.
//!
//! # Provenance
//!
//! * Wybrow, Marriott & Stuckey, "Orthogonal Connector Routing", *Graph
//!   Drawing 2009*, LNCS 5849:219–231. We reuse its three-stage shape —
//!   obstacle-aware search, then an ordering/nudging pass that keeps
//!   same-direction segments from overlapping — on top of
//!   `crate::core::route`, which is already GD'09 §5's A* (bend
//!   term, admissible Manhattan estimator, fully-ordered tie-break) on a
//!   uniform grid instead of §4's orthogonal visibility graph. At A4 /
//!   40-unit-grid scale the visibility graph buys nothing, so core is
//!   unchanged. libavoid (the paper's implementation) is LGPL-2.1 and is NOT
//!   vendored; only the published algorithm is used.
//! * The paper's final placement step (§6.2) projects desired segment
//!   positions onto separation constraints with `satisfy_VPSC` (Dwyer,
//!   Marriott & Stuckey, "Fast Node Overlap Removal", GD 2005). We do not add
//!   a constraint solver for a handful of nets: [`TrackAllocator`] is the
//!   greedy "walk the order, take the nearest free line" stand-in, O(s log s).
//! * Wybrow, Marriott & Stuckey, "Orthogonal Hyperedge Routing", *Diagrams
//!   2012*, LNCS 7352:219–231 — explicitly about electrical circuit diagrams.
//!   A net with N > 2 terminals is a tree, and their "segment shifting"
//!   transformation is what merges independently-drawn taps into one trunk.
//!   [`plan_trunk`] is the cheap end of that spectrum (median trunk line +
//!   perpendicular taps); the expensive end is their shortest-path terminal
//!   forest + extended Kruskal MST, and our fallback when a trunk cannot be
//!   drawn is exactly an MST of pairwise hops, which is also core's own
//!   `reroute_net` policy.
//! * Abel, "On the ordering of connections for automatic wire routing", *IEEE
//!   Trans. Computers* C-21(11), 1972 — routing order matters. [`order_nets`]
//!   routes signal nets first (shortest span first), rails and ground last, so
//!   a rail can never claim the channel a signal needed.
//! * Gulgonul, "Weave: Verified Netlist-to-Schematic Conversion via Layered
//!   Graph Layout", arXiv:2607.03835, 2026 — net-role classification decides
//!   rendering before anything is drawn; rails are realised as power symbols
//!   rather than wires across the sheet.

use std::collections::BTreeSet;

use egui::{pos2, vec2, Pos2, Vec2};

use crate::layout::canvas::GRID_PX;
use crate::layout::layout_cleanup::NetRole;

/// Widest pin-to-pin bounding span, in grids, that is still drawn as copper.
///
/// Raised from the old `FAR_NET_SPAN_GRIDS` (24 grids = 960 world units, about
/// 10% of an A4 sheet's width) because that threshold, combined with the
/// connectivity-blind spread, labelled *every* multi-part net — the #540
/// symptom. The router still has the final say: a net that cannot be routed
/// cleanly falls back to by-name regardless of span.
pub const NEAR_NET_SPAN_GRIDS: f32 = 48.0;
/// Above this pin count a signal net is a bus in all but name; drawing it
/// produces spaghetti, so it connects by name.
pub const MAX_WIRED_NET_PINS: usize = 6;
/// Single-linkage radius, in grids, for grouping a rail's pins into one
/// locally-drawn rail with a single power symbol.
pub const RAIL_CLUSTER_GRIDS: f32 = 14.0;
/// How far a trunk track may be nudged from its median before the plan is
/// abandoned.
const MAX_TRACK_SEARCH_STEPS: i64 = 12;

/// One pin as the router sees it: where it is and which way it leaves its body.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PinSite {
    pub pos: Pos2,
    /// Unit cardinal direction away from the symbol body.
    pub exit: Vec2,
}

impl PinSite {
    pub fn new(pos: Pos2, exit: Vec2) -> Self {
        Self { pos, exit }
    }

    /// The point one grid off the pin, along its exit — where the router is
    /// actually free to turn.
    pub fn exit_point(&self) -> Pos2 {
        self.pos + self.exit * GRID_PX
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Axis {
    Horizontal,
    Vertical,
}

/// A shared trunk plus one tap target per pin (parallel to the input order).
#[derive(Clone, Debug, PartialEq)]
pub struct TrunkPlan {
    pub axis: Axis,
    /// The trunk's fixed coordinate: `y` for a horizontal trunk, `x` for a
    /// vertical one.
    pub coord: f32,
    pub taps: Vec<Pos2>,
}

impl TrunkPlan {
    /// Trunk copper: one segment between each pair of consecutive distinct tap
    /// points, ordered along the trunk. Tap routes end exactly on these points,
    /// so the shared endpoints merge into one node at the v2→core boundary —
    /// the same mechanism the wire tool's click chains use. Nothing here relies
    /// on positional coincidence *between different nets*.
    pub fn segments(&self) -> Vec<(Pos2, Pos2)> {
        let mut along: Vec<f32> = self
            .taps
            .iter()
            .map(|p| match self.axis {
                Axis::Horizontal => p.x,
                Axis::Vertical => p.y,
            })
            .collect();
        along.sort_by(f32::total_cmp);
        along.dedup_by(|a, b| (*a - *b).abs() < 0.5);
        along
            .windows(2)
            .map(|pair| match self.axis {
                Axis::Horizontal => (pos2(pair[0], self.coord), pos2(pair[1], self.coord)),
                Axis::Vertical => (pos2(self.coord, pair[0]), pos2(self.coord, pair[1])),
            })
            .collect()
    }

    /// Furthest-along end of the trunk, used as the natural home for a rail's
    /// single power symbol.
    pub fn far_end(&self) -> Option<Pos2> {
        self.segments().last().map(|(_, end)| *end)
    }
}

/// Greedy stand-in for GD'09 §6's constraint-solved nudging: remembers which
/// grid lines are already carrying a trunk so the next net takes the nearest
/// free one instead of stacking on top.
#[derive(Debug, Default, Clone)]
pub struct TrackAllocator {
    used: BTreeSet<(Axis, i64)>,
}

impl TrackAllocator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Claim a track near `preferred`. Searches outward in whole grid steps,
    /// positive direction first, so the result is a pure function of the call
    /// order. Returns `None` if nothing is free within the search window.
    pub fn allocate(&mut self, axis: Axis, preferred: f32) -> Option<f32> {
        let base = (preferred / GRID_PX).round() as i64;
        for step in 0..=MAX_TRACK_SEARCH_STEPS {
            for candidate in [base + step, base - step] {
                if self.used.insert((axis, candidate)) {
                    return Some(candidate as f32 * GRID_PX);
                }
            }
        }
        None
    }

    /// Mark a track as taken without allocating (used for pre-existing copper).
    pub fn reserve(&mut self, axis: Axis, coord: f32) {
        self.used.insert((axis, (coord / GRID_PX).round() as i64));
    }
}

/// Bounding span of a net's pins — the larger of its width and height.
pub fn net_span(sites: &[PinSite]) -> f32 {
    if sites.len() < 2 {
        return 0.0;
    }
    let (mut min, mut max) = (sites[0].pos, sites[0].pos);
    for site in sites {
        min.x = min.x.min(site.pos.x);
        min.y = min.y.min(site.pos.y);
        max.x = max.x.max(site.pos.x);
        max.y = max.y.max(site.pos.y);
    }
    (max.x - min.x).max(max.y - min.y)
}

/// Should this net be attempted as copper at all?
///
/// A `false` here is final (the net connects by name). A `true` is only an
/// intent — the router may still fail, and `state.rs` then falls back to
/// by-name, which is why this is a cheap pre-filter rather than the decision.
pub fn should_draw_as_copper(sites: &[PinSite], role: NetRole) -> bool {
    if sites.len() < 2 {
        return false;
    }
    if sites.len() > MAX_WIRED_NET_PINS {
        return false;
    }
    if role.is_power() {
        // Rails are drawn locally per cluster, never as one net across the
        // sheet — see `cluster_sites`.
        return false;
    }
    net_span(sites) <= NEAR_NET_SPAN_GRIDS * GRID_PX
}

/// Sort key for one net in the routing order.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NetOrderKey {
    pub role: NetRole,
    pub span: f32,
    pub pins: usize,
}

/// Routing order: signal nets first (tightest span first, so short local
/// connections claim their obvious channel before a long one wanders through),
/// then rails and ground last so they cannot wall off signal routing.
pub fn order_nets(keys: &[NetOrderKey]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..keys.len()).collect();
    order.sort_by(|a, b| {
        let ka = keys[*a];
        let kb = keys[*b];
        let group = |role: NetRole| match role {
            NetRole::Signal => 0u8,
            NetRole::Rail => 1,
            NetRole::Ground => 2,
        };
        group(ka.role)
            .cmp(&group(kb.role))
            .then_with(|| ka.span.total_cmp(&kb.span))
            .then_with(|| ka.pins.cmp(&kb.pins))
            .then_with(|| a.cmp(b))
    });
    order
}

/// Choose a trunk line and a tap target per pin.
///
/// The trunk runs along the axis of larger spread (taps then run
/// perpendicular, which is the short direction); its fixed coordinate is the
/// **median** of the pins' exit points on the other axis, then nudged to the
/// nearest free track. Returns `None` when no track is available.
/// Two pins are the degenerate hyperedge: a trunk with exactly two taps is the
/// classic Z-route, and taking a track for it is what keeps parallel runs
/// between the same two parts from collapsing onto one line.
pub fn plan_trunk(sites: &[PinSite], tracks: &mut TrackAllocator) -> Option<TrunkPlan> {
    if sites.len() < 2 {
        return None;
    }
    let exits: Vec<Pos2> = sites.iter().map(PinSite::exit_point).collect();
    let spread = |values: &mut Vec<f32>| -> f32 {
        values.sort_by(f32::total_cmp);
        values.last().copied().unwrap_or(0.0) - values.first().copied().unwrap_or(0.0)
    };
    let mut xs: Vec<f32> = exits.iter().map(|p| p.x).collect();
    let mut ys: Vec<f32> = exits.iter().map(|p| p.y).collect();
    let x_spread = spread(&mut xs.clone());
    let y_spread = spread(&mut ys.clone());
    let axis = if x_spread >= y_spread {
        Axis::Horizontal
    } else {
        Axis::Vertical
    };

    let cross: &mut Vec<f32> = match axis {
        Axis::Horizontal => &mut ys,
        Axis::Vertical => &mut xs,
    };
    cross.sort_by(f32::total_cmp);
    let median = if cross.len() % 2 == 1 {
        cross[cross.len() / 2]
    } else {
        (cross[cross.len() / 2 - 1] + cross[cross.len() / 2]) * 0.5
    };
    let coord = tracks.allocate(axis, median)?;

    let taps = exits
        .iter()
        .map(|p| match axis {
            Axis::Horizontal => pos2(snap(p.x), coord),
            Axis::Vertical => pos2(coord, snap(p.y)),
        })
        .collect();
    Some(TrunkPlan { axis, coord, taps })
}

fn snap(v: f32) -> f32 {
    (v / GRID_PX).round() * GRID_PX
}

/// Single-linkage clustering of a rail's pins.
///
/// A rail is drawn as local copper *within* a cluster and connects by name
/// *between* clusters — which is what an engineer draws: a short bar of GND
/// pins tied together under one ground symbol, and a separate ground symbol
/// wherever else the rail is needed. Clusters come back sorted by their lowest
/// member index so the caller's output order is stable.
pub fn cluster_sites(sites: &[PinSite], radius: f32) -> Vec<Vec<usize>> {
    let mut parent: Vec<usize> = (0..sites.len()).collect();
    fn find(parent: &mut [usize], mut i: usize) -> usize {
        while parent[i] != i {
            parent[i] = parent[parent[i]];
            i = parent[i];
        }
        i
    }
    for i in 0..sites.len() {
        for j in (i + 1)..sites.len() {
            if sites[i].pos.distance(sites[j].pos) <= radius {
                let (a, b) = (find(&mut parent, i), find(&mut parent, j));
                if a != b {
                    parent[a.max(b)] = a.min(b);
                }
            }
        }
    }
    let mut clusters: Vec<Vec<usize>> = Vec::new();
    let mut root_slot: std::collections::BTreeMap<usize, usize> = std::collections::BTreeMap::new();
    for i in 0..sites.len() {
        let root = find(&mut parent, i);
        let slot = *root_slot.entry(root).or_insert_with(|| {
            clusters.push(Vec::new());
            clusters.len() - 1
        });
        clusters[slot].push(i);
    }
    clusters.sort_by_key(|members| members.first().copied().unwrap_or(usize::MAX));
    clusters
}

/// Minimum spanning tree over pin sites by Manhattan distance, returned as
/// index pairs.
///
/// This is the fallback when a trunk cannot be drawn. Delegates to core's own
/// `minimum_spanning_hops` (tokito-schematic-core#9, tokito#667) instead of
/// re-deriving an MST here — it really is core's `reroute_net` policy now, by
/// construction, not merely "the same" by two implementations staying in
/// sync.
///
/// **Sites are quantised to the grid on the way in, and that is lossy.** An
/// earlier version of this comment claimed sites "always land on whole grid
/// units", so dividing by `GRID_PX` was exact. That is false: `PinSite` is
/// built at `state.rs`'s `resolve_generated_net` from the raw pin world
/// position with no snap, and `state.rs`'s stub router says so in as many
/// words — *"a generated pin is routinely off-grid"*. The #667 review
/// measured the divergence: over 4000 random nets of 2–7 pins, on-grid sites
/// produced **0** different trees, off-grid sites produced **655** (16%), 649
/// of them strictly longer in pixel space. Three pins sharing one grid cell
/// collapse to coincident points and yield a star where the old pixel-space
/// Kruskal yielded a chain.
///
/// It is kept because no shipped fixture has a ≥3-pin net with off-grid
/// sites, so nothing drawn today changes — not because the round trip is
/// exact. If that stops being true, pass `Point::new(x.round(), y.round())`
/// and let core's Prim work in pixel space instead.
///
/// Core grows the tree with Prim's algorithm (single tree from one seed),
/// not the union-find Kruskal's this replaced; both are valid MSTs, but a
/// tie between candidate edges can break differently between the two. See
/// tokito#667 for the before/after comparison this repo's golden and
/// regression fixtures were re-verified against.
pub fn spanning_hops(sites: &[PinSite]) -> Vec<(usize, usize)> {
    let points: Vec<crate::core::Point> = sites
        .iter()
        .map(|site| {
            crate::core::Point::new(
                (site.pos.x / GRID_PX).round() as i64,
                (site.pos.y / GRID_PX).round() as i64,
            )
        })
        .collect();
    crate::core::minimum_spanning_hops(&points)
}

/// Where a rail cluster's single power symbol should hang: the trunk's far end
/// when the cluster has a trunk, otherwise the lone pin's exit point.
///
/// The symbol never folds copper back through the body, so the pin's own exit
/// always wins over the drawing convention (ground below, rail above) when the
/// two disagree.
pub fn rail_terminal(sites: &[PinSite], trunk: Option<&TrunkPlan>) -> Pos2 {
    if let Some(end) = trunk.and_then(TrunkPlan::far_end) {
        return end;
    }
    sites.first().map(PinSite::exit_point).unwrap_or(Pos2::ZERO)
}

/// Deterministic cardinal snap of an arbitrary direction vector.
pub fn cardinal_exit(v: Vec2) -> Vec2 {
    if v.x.abs() >= v.y.abs() {
        vec2(if v.x < 0.0 { -1.0 } else { 1.0 }, 0.0)
    } else {
        vec2(0.0, if v.y < 0.0 { -1.0 } else { 1.0 })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site(x: f32, y: f32, ex: f32, ey: f32) -> PinSite {
        PinSite::new(pos2(x, y), vec2(ex, ey))
    }

    #[test]
    fn near_signal_nets_are_copper_and_far_ones_are_not() {
        let near = vec![
            site(0.0, 0.0, 1.0, 0.0),
            site(GRID_PX * 10.0, 0.0, -1.0, 0.0),
        ];
        assert!(should_draw_as_copper(&near, NetRole::Signal));

        let far = vec![
            site(0.0, 0.0, 1.0, 0.0),
            site(GRID_PX * (NEAR_NET_SPAN_GRIDS + 4.0), 0.0, -1.0, 0.0),
        ];
        assert!(!should_draw_as_copper(&far, NetRole::Signal));
    }

    #[test]
    fn rails_never_draw_as_one_net_across_the_sheet() {
        let sites = vec![site(0.0, 0.0, 0.0, 1.0), site(GRID_PX, 0.0, 0.0, 1.0)];
        assert!(!should_draw_as_copper(&sites, NetRole::Ground));
        assert!(!should_draw_as_copper(&sites, NetRole::Rail));
    }

    #[test]
    fn wide_nets_connect_by_name() {
        let sites: Vec<PinSite> = (0..(MAX_WIRED_NET_PINS + 1))
            .map(|i| site(i as f32 * GRID_PX, 0.0, 0.0, 1.0))
            .collect();
        assert!(!should_draw_as_copper(&sites, NetRole::Signal));
    }

    #[test]
    fn signal_nets_route_before_rails_shortest_first() {
        let keys = vec![
            NetOrderKey {
                role: NetRole::Ground,
                span: 10.0,
                pins: 4,
            },
            NetOrderKey {
                role: NetRole::Signal,
                span: 900.0,
                pins: 2,
            },
            NetOrderKey {
                role: NetRole::Signal,
                span: 120.0,
                pins: 2,
            },
            NetOrderKey {
                role: NetRole::Rail,
                span: 5.0,
                pins: 3,
            },
        ];
        assert_eq!(order_nets(&keys), vec![2, 1, 3, 0]);
    }

    #[test]
    fn trunk_runs_along_the_wide_axis_at_the_median_track() {
        let sites = vec![
            site(0.0, 0.0, 0.0, -1.0),
            site(GRID_PX * 4.0, GRID_PX * 2.0, 0.0, -1.0),
            site(GRID_PX * 8.0, 0.0, 0.0, -1.0),
        ];
        let mut tracks = TrackAllocator::new();
        let plan = plan_trunk(&sites, &mut tracks).expect("trunk");
        assert_eq!(plan.axis, Axis::Horizontal);
        // Exit points sit one grid above each pin: y = -40, 40, -40 → median -40.
        assert_eq!(plan.coord, -GRID_PX);
        assert_eq!(plan.taps.len(), 3);
        assert!(plan.taps.iter().all(|p| (p.y - plan.coord).abs() < 0.01));
        assert_eq!(plan.segments().len(), 2, "three taps → two trunk spans");
    }

    #[test]
    fn a_second_trunk_takes_the_next_free_track() {
        let sites = vec![
            site(0.0, 0.0, 0.0, -1.0),
            site(GRID_PX * 4.0, 0.0, 0.0, -1.0),
            site(GRID_PX * 8.0, 0.0, 0.0, -1.0),
        ];
        let mut tracks = TrackAllocator::new();
        let first = plan_trunk(&sites, &mut tracks).expect("first trunk");
        let second = plan_trunk(&sites, &mut tracks).expect("second trunk");
        assert_ne!(
            first.coord, second.coord,
            "two trunks must not share one grid line"
        );
        assert_eq!(second.coord - first.coord, GRID_PX);
    }

    #[test]
    fn rail_pins_cluster_by_proximity() {
        let sites = vec![
            site(0.0, 0.0, 0.0, 1.0),
            site(GRID_PX * 2.0, 0.0, 0.0, 1.0),
            site(GRID_PX * 60.0, 0.0, 0.0, 1.0),
        ];
        let clusters = cluster_sites(&sites, GRID_PX * RAIL_CLUSTER_GRIDS);
        assert_eq!(clusters, vec![vec![0, 1], vec![2]]);
    }

    #[test]
    fn spanning_hops_connect_every_pin_once() {
        let sites = vec![
            site(0.0, 0.0, 1.0, 0.0),
            site(GRID_PX * 3.0, 0.0, -1.0, 0.0),
            site(GRID_PX * 6.0, 0.0, -1.0, 0.0),
        ];
        let hops = spanning_hops(&sites);
        assert_eq!(hops.len(), 2);
        let mut touched: BTreeSet<usize> = BTreeSet::new();
        for (a, b) in hops {
            touched.insert(a);
            touched.insert(b);
        }
        assert_eq!(touched.len(), 3);
    }

    #[test]
    fn decisions_are_deterministic() {
        let sites = vec![
            site(0.0, 0.0, 0.0, -1.0),
            site(GRID_PX * 4.0, GRID_PX * 2.0, 0.0, -1.0),
            site(GRID_PX * 8.0, 0.0, 0.0, -1.0),
        ];
        let expected = {
            let mut tracks = TrackAllocator::new();
            plan_trunk(&sites, &mut tracks)
        };
        for _ in 0..3 {
            let mut tracks = TrackAllocator::new();
            assert_eq!(plan_trunk(&sites, &mut tracks), expected);
        }
    }
}
