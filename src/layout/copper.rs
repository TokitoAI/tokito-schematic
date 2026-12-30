//! Copper planning for generated nets — the router-facing half of the
//! generated-wiring pass.
//!
//! # What moved here, and why
//!
//! Every function in this module used to be an `&self` method on
//! `native/src/editor/state.rs`'s `SchematicEditor`, a 7,300-line god object.
//! None of them needed the editor: they read four things — the placed
//! symbols, the copper already on the sheet, the active sheet id, and an
//! orthogonal router — and returned a *plan*, never mutating anything. Being
//! methods on the editor meant they could not be called, tested or reused
//! from outside the GUI crate, which is why `tokito`'s eval harness could
//! grade a netlist and never a drawing (tokito#667 Phase 3).
//!
//! [`CopperPlanner`] is those four things and nothing else. The mutating half
//! of the pass — `commit_generated_copper`, `defer_net_to_name`,
//! `draw_generated_rail`, `place_generated_terminals` — stays on the editor,
//! because it appends to the live projection.
//!
//! # The router seam
//!
//! [`OrthogonalRouter`] exists so this crate does not have to own
//! `EditorCore`. Its two methods are exactly `EditorCore`'s own inherent
//! `route_orthogonal_strict` / `route_orthogonal`, so the `native`-side impl
//! is pure forwarding and no routing behaviour is re-expressed here.

use uuid::Uuid;

use egui::{Pos2, Vec2};

use crate::layout::canvas::{PinEndpoint, Sym, WireSegment};
use crate::layout::generated_wiring as gw;
use crate::layout::layout_cleanup::NetRole;

/// The orthogonal router the copper planner degrades through.
///
/// Both methods mirror `EditorCore`'s inherent methods of the same name
/// one-for-one — this trait is a seam, not a reinterpretation. `native`
/// implements it by forwarding.
pub trait OrthogonalRouter {
    /// Obstacle-respecting A\*. `None` when no clean route exists.
    fn route_orthogonal_strict(
        &self,
        sheet_id: &crate::core::SheetId,
        start: crate::core::Point,
        end: crate::core::Point,
        start_exit: Option<crate::core::Orientation>,
        end_exit: Option<crate::core::Orientation>,
        extra: &[crate::core::Rect],
    ) -> Option<Vec<crate::core::Point>>;

    /// The lenient route, whose own fallback is a plain L. Never fails.
    fn route_orthogonal(
        &self,
        sheet_id: &crate::core::SheetId,
        start: crate::core::Point,
        end: crate::core::Point,
        start_exit: Option<crate::core::Orientation>,
        end_exit: Option<crate::core::Orientation>,
    ) -> Vec<crate::core::Point>;
}

/// Everything the copper planner reads. Borrowed, never owned: the caller
/// keeps mutating its projection between planning calls (each committed net
/// becomes an obstacle for the next), so a planner is built fresh per call.
pub struct CopperPlanner<'a, R: OrthogonalRouter + ?Sized> {
    pub router: &'a R,
    pub sheet_id: &'a str,
    pub symbols: &'a [Sym],
    pub wire_segments: &'a [WireSegment],
    /// Page-level no-go regions (title block today). These remain obstacles
    /// even when routing degrades and allows crossings over existing copper.
    pub fixed_obstacles: Vec<crate::core::Rect>,
    /// Closed drawable-page boundary. Candidate paths are checked against it
    /// after routing, avoiding an expensive artificial wall in the A* index.
    pub route_bounds: Option<crate::core::Rect>,
}

/// One pin's geometry, resolved once per obstacle query by
/// [`CopperPlanner::resolve_pins`]. Never stored across queries.
struct ResolvedPin {
    /// World position of the pin.
    position: Pos2,
    /// World position of the owning symbol, for the pin's exit direction.
    center: Pos2,
    /// The owning symbol's uid, for ganged-sibling site matching.
    uid: Uuid,
    /// Whether the pin is one of the net's own pins.
    own: bool,
}

/// One net of a generated batch: a name and the pins it joins.
#[derive(Clone, Debug)]
pub struct GeneratedNet {
    pub name: String,
    pub endpoints: Vec<PinEndpoint>,
}

/// A [`GeneratedNet`] with its pins resolved to live geometry.
#[derive(Clone, Debug)]
pub struct ResolvedGeneratedNet {
    pub name: String,
    pub role: NetRole,
    pub net_id: Uuid,
    /// The pins this planning unit routes between. `draw_generated_rail`
    /// narrows this to one *cluster* of a rail; everywhere else it is the whole
    /// net.
    pub pins: Vec<PinEndpoint>,
    /// Every pin on the net, never narrowed by clustering. Only the separation
    /// checks use this: a pin of the same net is never a foreign touch, even
    /// when it belongs to a rail cluster this unit is not drawing (board #579).
    pub net_pins: Vec<PinEndpoint>,
    pub sites: Vec<gw::PinSite>,
    pub connected: usize,
}

/// Copper planned for one net, not yet on the canvas. Planning is separated
/// from committing so a net whose route turns out to be undrawable leaves no
/// partial arms behind.
pub struct GeneratedCopper {
    pub net_id: Uuid,
    pub segments: Vec<WireSegment>,
    /// Connections made — the count the caller reports for a drawn net.
    pub hops: usize,
    /// Pin pairs whose previous copper this plan replaces.
    pub replaced: Vec<(PinEndpoint, PinEndpoint)>,
    /// Free end (and its outward direction) a rail's power symbol can hang
    /// from; `None` when the plan has no natural free end.
    pub terminal: Option<(Pos2, Vec2)>,
}

/// A label or power symbol waiting for the collision-aware placement pass.
pub struct GeneratedTerminal {
    /// Deterministic ordering key for the greedy solver.
    pub key: String,
    pub net: String,
    pub net_id: Uuid,
    pub origin: Pos2,
    pub exit: Vec2,
    pub start_pin: Option<PinEndpoint>,
    /// Every pin on this terminal's net, so a separation check can tell a
    /// sibling pin it may legitimately touch from a foreign one it may not.
    pub own_pins: Vec<PinEndpoint>,
    /// The pins that lose their connection to [`Self::net`] if this terminal
    /// is not placed — one pin for a by-name stub, a whole rail cluster for a
    /// power symbol that terminates shared copper.
    ///
    /// Not the same list as [`Self::own_pins`], which is the whole net and
    /// exists only for the separation check. This one is what a refusal has to
    /// be able to *name* to the user (tokito#693): "GND could not be
    /// terminated" is not actionable, "C1.2 is not on GND" is.
    pub covered_pins: Vec<PinEndpoint>,
    pub power: bool,
}

/// The obstacle set a by-name terminal's lead line is routed against —
/// assembled exactly as [`CopperPlanner::plan_hop_copper`] and
/// [`CopperPlanner::plan_trunk_copper`] assemble theirs, so a stub is
/// routed with the same knowledge as every other piece of generated copper.
pub struct TerminalObstacles {
    /// Every pin genuinely foreign to this terminal's net
    /// ([`CopperPlanner::foreign_pin_obstacles`]).
    pub pins: Vec<crate::core::Rect>,
    /// Bodies of symbols that own no pin on this terminal's net. Kept
    /// separate from the inflated pin-exit corridors so the bounded local
    /// router can enforce real body clearance without treating a nearby
    /// sibling pin's preferred escape lane as an electrical short.
    pub bodies: Vec<crate::core::Rect>,
    /// Copper belonging to some **other** net. Own-net copper is deliberately
    /// left out: a stub meeting its own net is not a short, and making it an
    /// obstacle would send the lead line on a detour around the very net it is
    /// joining — including around the sibling stubs of the same by-name net,
    /// which are pushed one at a time inside a single
    /// `place_generated_terminals` pass.
    pub copper: Vec<crate::core::Rect>,
}

/// Obstacle rect for a wire segment, in core integer coordinates.
///
/// A zero-width rect is exactly right: the router tests each one-grid step's
/// bounding box for intersection, so a bare axis-aligned line still blocks a
/// perpendicular crossing without inflating the channel.
pub fn segment_obstacle_rect(seg: &WireSegment) -> crate::core::Rect {
    crate::core::Rect::new(
        crate::core::Point::new(seg.start.x.round() as i64, seg.start.y.round() as i64),
        crate::core::Point::new(seg.end.x.round() as i64, seg.end.y.round() as i64),
    )
}

/// Obstacle rect for a symbol's drawn body (pins included), in core integer
/// coordinates.
///
/// Board: generated-net routing only ever fed the planner point obstacles
/// for OTHER symbols' individual pins (`foreign_pin_obstacles`) and rects for
/// already-drawn copper — never the drawn body of a symbol the route simply
/// passes near. A route between two far-apart pins can cross straight
/// through an unrelated symbol sitting between them without ever touching
/// one of its pins, landing inside that body and tripping
/// `DOC_WIRE_INSIDE_SYMBOL_BODY` at save time. Feeding every OTHER symbol's
/// [`crate::layout::layout_cleanup::body_rect`] into the same `copper` obstacle list
/// `plan_generated_copper` already avoids-around makes the router treat a
/// symbol's footprint the same way it treats existing wires: something to
/// route around, not through.
pub fn symbol_body_obstacle_rect(sym: &crate::layout::canvas::Sym) -> crate::core::Rect {
    let body = crate::layout::layout_cleanup::body_rect(sym);
    crate::core::Rect::new(
        crate::core::Point::new(body.min.x.round() as i64, body.min.y.round() as i64),
        crate::core::Point::new(body.max.x.round() as i64, body.max.y.round() as i64),
    )
}

/// The plain L a by-name terminal's lead line falls back to when the router
/// cannot help: out along the pin's own axis, one bend, in to the anchor.
///
/// Orthogonality is a core invariant and a generated pin can sit off-grid, so
/// the bend is taken on the pin's own axes — snapping both axes is what
/// produced the diagonal edge that used to get a whole projection rejected as
/// `NonOrthogonalEdge`. Bending on the *exit* axis (rather than always
/// horizontal-first, as core's own `manual_terminal_l` does) is also what
/// keeps the lead line from turning straight back across the symbol it just
/// left.
pub fn terminal_stub_l(origin: Pos2, anchor: Pos2, exit: Vec2) -> Vec<Pos2> {
    let corner = if exit.x.abs() > exit.y.abs() {
        Pos2::new(anchor.x, origin.y)
    } else {
        Pos2::new(origin.x, anchor.y)
    };
    let mut points = vec![origin];
    if corner.distance(origin) > 0.5 {
        points.push(corner);
    }
    if let Some(last) = points.last().copied() {
        if last.distance(anchor) > 0.5 {
            points.push(anchor);
        }
    }
    points
}

/// Strip a router polyline down to a strictly alternating orthogonal run:
/// no repeated vertices, no redundant vertex in the middle of a straight
/// stretch. That alternation is what makes [`repinned_route_ends`]'s edit a
/// local, well-defined one. `None` if what is left is not a usable orthogonal
/// polyline at all.
fn simplified_orthogonal_run(route: &[Pos2]) -> Option<Vec<Pos2>> {
    const EPS: f32 = 0.01;
    let mut points: Vec<Pos2> = Vec::with_capacity(route.len());
    for point in route {
        if points
            .last()
            .is_some_and(|last| last.distance(*point) <= EPS)
        {
            continue;
        }
        if points.len() >= 2 {
            let a = points[points.len() - 2];
            let b = points[points.len() - 1];
            let straight_x = (a.x - b.x).abs() <= EPS && (b.x - point.x).abs() <= EPS;
            let straight_y = (a.y - b.y).abs() <= EPS && (b.y - point.y).abs() <= EPS;
            if straight_x || straight_y {
                points.pop();
            }
        }
        points.push(*point);
    }
    if points.len() < 2 {
        return None;
    }
    points
        .windows(2)
        .all(|pair| (pair[0].x - pair[1].x).abs() <= EPS || (pair[0].y - pair[1].y).abs() <= EPS)
        .then_some(points)
}

/// Put a router polyline's ends back on the **exact** `origin` and `anchor`.
///
/// Core's router works in integers and refuses an off-grid endpoint outright,
/// so [`CopperPlanner::generated_route`] rounds both ends before asking.
/// Rounding a terminal's ends is not acceptable here the way it is for a
/// pin-to-pin hop: the pin end of a stub is the pin, and a lead line that
/// starts half a pixel off it is a wire that no longer leaves the pad.
///
/// An orthogonal polyline is fully determined by its corner coordinates, so
/// restoring an exact end only moves the one corner next to it, along the one
/// axis that corner shares with it. `None` when the shape cannot absorb that
/// (a single straight run has no corner to move), and the caller falls back to
/// [`terminal_stub_l`].
pub fn repinned_route_ends(route: &[Pos2], origin: Pos2, anchor: Pos2) -> Option<Vec<Pos2>> {
    const EPS: f32 = 0.01;
    let mut points = simplified_orthogonal_run(route)?;
    let last = points.len() - 1;
    if last < 2 {
        return None;
    }
    let leading_horizontal = (points[0].y - points[1].y).abs() <= EPS;
    let trailing_horizontal = (points[last - 1].y - points[last].y).abs() <= EPS;
    // The run alternates, so when the two edits land on the same corner
    // (a three-point L) they touch different axes and cannot fight.
    if leading_horizontal {
        points[1].y = origin.y;
    } else {
        points[1].x = origin.x;
    }
    if trailing_horizontal {
        points[last - 1].y = anchor.y;
    } else {
        points[last - 1].x = anchor.x;
    }
    points[0] = origin;
    points[last] = anchor;
    // Orthogonality is a core invariant, not a preference: prove it on the
    // way out rather than trusting the reasoning above.
    points
        .windows(2)
        .all(|pair| (pair[0].x - pair[1].x).abs() <= EPS || (pair[0].y - pair[1].y).abs() <= EPS)
        .then_some(points)
}

/// Cardinal core `Orientation` for a world-space direction vector. World y
/// increases downward, matching core's convention (Up = -y, Down = +y).
pub fn vec2_to_orientation(v: Vec2) -> crate::core::Orientation {
    use crate::core::Orientation;
    if v.x.abs() >= v.y.abs() {
        if v.x >= 0.0 {
            Orientation::Right
        } else {
            Orientation::Left
        }
    } else if v.y >= 0.0 {
        Orientation::Down
    } else {
        Orientation::Up
    }
}

/// Cardinal world-space unit vector for a core `Orientation` (world y
/// increases downward, matching core: Up = -y, Down = +y).
pub fn orientation_to_vec2(o: crate::core::Orientation) -> Vec2 {
    use crate::core::Orientation;
    match o {
        Orientation::Right => Vec2::new(1.0, 0.0),
        Orientation::Left => Vec2::new(-1.0, 0.0),
        Orientation::Down => Vec2::new(0.0, 1.0),
        Orientation::Up => Vec2::new(0.0, -1.0),
    }
}

impl<R: OrthogonalRouter + ?Sized> CopperPlanner<'_, R> {
    /// Plan a signal net's copper: a shared trunk with one tap per pin when
    /// that is drawable, otherwise an MST of pairwise hops.
    ///
    /// Trunk + taps is the cheap end of Wybrow, Marriott & Stuckey, "Orthogonal
    /// Hyperedge Routing" (Diagrams 2012) — a net with N > 2 terminals is a
    /// tree, and merging independently-drawn arms onto one shared run is what
    /// makes it read as a bus rather than N crossing point-to-point wires. The
    /// MST fallback is that paper's Heuristic 1 in miniature, and is also
    /// core's own `reroute_net` policy, so a generated net and a rerouted one
    /// agree on shape.
    ///
    /// The `Err` arm names *why* the net could not be drawn, so the caller can
    /// count deferral reasons instead of only observing that a fallback fired
    /// (tokito#667 Phase 3 — see [`CopperRefusal`]).
    pub fn plan_generated_copper(
        &self,
        net: &ResolvedGeneratedNet,
        tracks: &mut gw::TrackAllocator,
        copper: &[crate::core::Rect],
    ) -> Result<GeneratedCopper, CopperRefusal> {
        if net.pins.len() < 2 {
            return Err(CopperRefusal::SinglePin);
        }
        // A direct, crossing-free hop is the nicest drawing there is, so try it
        // first for a simple two-pin net.
        if net.pins.len() == 2 {
            if let Ok(drawn) = self.plan_hop_copper(net, copper, true) {
                return Ok(drawn);
            }
        }
        // Otherwise put the net on its own track. For N > 2 this is the shared
        // trunk; for N == 2 it is the classic Z-route, and taking a track is
        // what stops several runs between the same two parts from collapsing
        // onto one line — which is not merely ugly, it is a short.
        let trunk = gw::plan_trunk(&net.sites, tracks);
        if let Some(plan) = trunk.as_ref() {
            if let Ok(drawn) = self.plan_trunk_copper(net, plan, copper) {
                return Ok(drawn);
            }
        }
        // The MST fallback is the last word, so its refusal is the net's
        // refusal — except when no track was ever available, which is a
        // distinct exhaustion worth counting on its own.
        self.plan_hop_copper(net, copper, false).map_err(|refusal| {
            if trunk.is_none() && refusal == CopperRefusal::RouterRefused {
                CopperRefusal::NoTrackAvailable
            } else {
                refusal
            }
        })
    }

    /// MST of pairwise hops. `clean_only` forbids the degraded routes — no
    /// crossing-tolerant retry, no plain-L fallback — so a caller can ask for
    /// "the good drawing or nothing".
    pub fn plan_hop_copper(
        &self,
        net: &ResolvedGeneratedNet,
        copper: &[crate::core::Rect],
        clean_only: bool,
    ) -> Result<GeneratedCopper, CopperRefusal> {
        let pin_obstacles = self.foreign_pin_obstacles(&net.net_pins);
        let mut segments = Vec::new();
        let mut replaced = Vec::new();
        let mut hops = 0usize;
        for (a, b) in gw::spanning_hops(&net.sites) {
            let route = self
                .generated_route(
                    net.sites[a].pos,
                    net.sites[b].pos,
                    Some(vec2_to_orientation(net.sites[a].exit)),
                    Some(vec2_to_orientation(net.sites[b].exit)),
                    copper,
                    &pin_obstacles,
                    clean_only,
                )
                .ok_or(CopperRefusal::RouterRefused)?;
            let mut arm = self.segments_from_points(&route, &net.name, net.net_id);
            if arm.is_empty() {
                continue;
            }
            if let Some(first) = arm.first_mut() {
                first.start_pin = Some(net.pins[a].clone());
            }
            if let Some(last) = arm.last_mut() {
                last.end_pin = Some(net.pins[b].clone());
            }
            replaced.push((net.pins[a].clone(), net.pins[b].clone()));
            segments.extend(arm);
            hops += 1;
        }
        if hops == 0 {
            return Err(CopperRefusal::RouterRefused);
        }
        if self.touches_foreign_copper(&segments, net.net_id, &net.net_pins) {
            return Err(CopperRefusal::PostRouteRejected);
        }
        Ok(GeneratedCopper {
            net_id: net.net_id,
            segments,
            hops,
            replaced,
            terminal: None,
        })
    }

    pub fn plan_trunk_copper(
        &self,
        net: &ResolvedGeneratedNet,
        plan: &gw::TrunkPlan,
        copper: &[crate::core::Rect],
    ) -> Result<GeneratedCopper, CopperRefusal> {
        let pin_obstacles = self.foreign_pin_obstacles(&net.net_pins);
        let mut segments = Vec::new();
        let mut satisfied = 0usize;
        for (index, site) in net.sites.iter().enumerate() {
            let tap = plan.taps[index];
            // Clean routes only: a tap that cannot be drawn without cutting
            // through a body or another net means the whole trunk is the wrong
            // shape, and the MST fallback gets its turn.
            let route = self
                .generated_route(
                    site.pos,
                    tap,
                    Some(vec2_to_orientation(site.exit)),
                    None,
                    copper,
                    &pin_obstacles,
                    true,
                )
                .ok_or(CopperRefusal::RouterRefused)?;
            satisfied += 1;
            let mut arm = self.segments_from_points(&route, &net.name, net.net_id);
            if arm.is_empty() {
                continue;
            }
            if let Some(first) = arm.first_mut() {
                first.start_pin = Some(net.pins[index].clone());
            }
            segments.extend(arm);
        }
        if satisfied != net.sites.len() {
            return Err(CopperRefusal::RouterRefused);
        }
        let trunk = plan.segments();
        let terminal = trunk.last().map(|(start, end)| {
            let direction = (*end - *start).normalized();
            (*end, gw::cardinal_exit(direction))
        });
        for (start, end) in trunk {
            let mut seg = WireSegment::new(start, end, net.name.clone());
            seg.net_id = net.net_id;
            segments.push(seg);
        }
        if self.touches_foreign_copper(&segments, net.net_id, &net.net_pins) {
            return Err(CopperRefusal::PostRouteRejected);
        }
        Ok(GeneratedCopper {
            net_id: net.net_id,
            segments,
            hops: net.sites.len().saturating_sub(1),
            replaced: Vec::new(),
            terminal,
        })
    }

    pub fn terminal_obstacles(&self, terminal: &GeneratedTerminal) -> TerminalObstacles {
        TerminalObstacles {
            pins: self.foreign_pin_obstacles(&terminal.own_pins),
            bodies: self.foreign_symbol_body_obstacles(&terminal.own_pins),
            copper: self
                .wire_segments
                .iter()
                .filter(|seg| seg.net_id != terminal.net_id)
                .map(segment_obstacle_rect)
                .collect(),
        }
    }

    pub fn terminal_stub_segments(
        &self,
        terminal: &GeneratedTerminal,
        anchor: Pos2,
        obstacles: &TerminalObstacles,
    ) -> Vec<WireSegment> {
        let points = self.terminal_stub_points(terminal, anchor, obstacles);
        if points.len() < 2 {
            return Vec::new();
        }
        let mut segs = self.segments_from_points(&points, &terminal.net, terminal.net_id);
        if let Some(first) = segs.first_mut() {
            first.start_pin = terminal.start_pin.clone();
        }
        segs
    }

    /// The polyline a terminal's lead line takes, through the **same**
    /// obstacle-aware core A\* every other piece of generated copper uses
    /// ([`Self::generated_route`]) — tokito#667 Phase 2.
    ///
    /// Before this, the stub was a hand-built L. It was orthogonal by
    /// construction, which is why it never tripped core's `NonOrthogonalEdge`
    /// invariant, but it was **obstacle-blind**: it drew origin → corner →
    /// anchor through whatever stood in between, and nothing downstream caught
    /// it. `separated_terminal_anchor` rejects a candidate only on electrical
    /// *contact*, and a run straight through a symbol body whose pins are off
    /// the run is not contact.
    ///
    /// Three documented rungs, mirroring `generated_route`'s own degradation:
    ///
    /// 1. Avoid foreign copper, foreign pins and every symbol body.
    /// 2. Foreign pins and bodies only — a crossing is accepted when it is
    ///    unavoidable. (`touches_foreign_copper` is still the electrical
    ///    backstop over the result, so this can never merge two nets.)
    /// 3. The plain exit-axis L, exactly as before.
    ///
    /// Rung 3 is a **fallback, never a refusal**, and it is the project's
    /// standing "degrade rather than hard-refuse" call. A stub that cuts a
    /// body is ugly; a label with no lead line is a pin silently off its own
    /// net, which is an electrical fault in the exported netlist. So the L
    /// survives as the floor, and it must: core's router rejects an off-grid
    /// endpoint outright (`RouteError::EndpointOffGrid`), and a generated pin
    /// is routinely off-grid, so rungs 1 and 2 are simply unavailable there.
    ///
    /// Deliberately *not* `generated_route`'s own `clean_only = false` ladder:
    /// its last rung is core's `manual_terminal_l`, which always bends
    /// horizontal-first and ignores the pin exit. For a vertically-exiting
    /// off-grid pin that turns the lead line straight back across its own
    /// symbol — the regression
    /// `by_name_net_stubs_stay_orthogonal_for_off_grid_pins` guards.
    pub fn terminal_stub_points(
        &self,
        terminal: &GeneratedTerminal,
        anchor: Pos2,
        obstacles: &TerminalObstacles,
    ) -> Vec<Pos2> {
        let origin = terminal.origin;
        if origin.distance(anchor) < 1.0 {
            return Vec::new();
        }
        // A terminal lead is a tiny local route. Running the sheet-wide A*
        // for every PFLP candidate made label placement 12.5 s of the 13.2 s
        // 50-symbol generated-design rehearsal (#787). Try the finite family
        // of conventional exit-respecting doglegs first. Each candidate is
        // checked against the *same* explicit foreign pin/body, fixed, copper
        // and page-boundary constraints as the router; A* remains the rare
        // fallback when local doglegs are genuinely boxed in.
        let route_is_clear = |points: &[Pos2], avoid_crossings: bool| {
            let core: Vec<crate::core::Point> = points
                .iter()
                .map(|point| {
                    crate::core::Point::new(point.x.round() as i64, point.y.round() as i64)
                })
                .collect();
            if route_intersects_any(&core, &obstacles.bodies)
                || route_intersects_any(&core, &self.fixed_obstacles)
                || (avoid_crossings && route_intersects_any(&core, &obstacles.copper))
                || !route_is_within(&core, self.route_bounds)
            {
                return false;
            }
            let segments = self.segments_from_points(points, &terminal.net, terminal.net_id);
            !self.touches_foreign_copper(&segments, terminal.net_id, &terminal.own_pins)
        };
        for avoid_crossings in [true, false] {
            let direct = terminal_stub_l(origin, anchor, terminal.exit);
            if route_is_clear(&direct, avoid_crossings) {
                return direct;
            }
            let exit = terminal.exit.normalized();
            for grids in 1..=14 {
                let departure = origin + exit * (crate::layout::canvas::GRID_PX * grids as f32);
                let turn = if exit.x.abs() > exit.y.abs() {
                    Pos2::new(departure.x, anchor.y)
                } else {
                    Pos2::new(anchor.x, departure.y)
                };
                let mut candidate = vec![origin, departure];
                if turn.distance(departure) > 0.5 {
                    candidate.push(turn);
                }
                if candidate
                    .last()
                    .is_some_and(|last| last.distance(anchor) > 0.5)
                {
                    candidate.push(anchor);
                }
                if route_is_clear(&candidate, avoid_crossings) {
                    return candidate;
                }
            }
        }
        let exit = Some(vec2_to_orientation(terminal.exit));
        for copper in [obstacles.copper.as_slice(), &[][..]] {
            let routed =
                self.generated_route(origin, anchor, exit, None, copper, &obstacles.pins, true);
            if let Some(points) = routed
                .as_deref()
                .and_then(|route| repinned_route_ends(route, origin, anchor))
            {
                return points;
            }
        }
        terminal_stub_l(origin, anchor, terminal.exit)
    }

    /// Route one arm through the core A*, degrading in three documented steps.
    ///
    /// 1. Avoid every other net's copper — GD 2009's crossing *penalty* as a
    ///    hard constraint, which is the cheap way to express it on a router
    ///    whose cost function takes no weights.
    /// 2. Symbol bodies only — a crossing is accepted when it is unavoidable.
    /// 3. The lenient `route_orthogonal`, whose own fallback is a plain L.
    ///
    /// `clean_only` stops after step 1, for callers that want the good drawing
    /// or nothing — a trunk tap that would need a degraded route means the
    /// trunk itself is the wrong shape, and the caller has a better option.
    pub fn generated_route(
        &self,
        a: Pos2,
        b: Pos2,
        start_exit: Option<crate::core::Orientation>,
        end_exit: Option<crate::core::Orientation>,
        copper: &[crate::core::Rect],
        pin_obstacles: &[crate::core::Rect],
        clean_only: bool,
    ) -> Option<Vec<Pos2>> {
        let sheet = crate::core::SheetId::new(self.sheet_id.to_string());
        let start = crate::core::Point::new(a.x.round() as i64, a.y.round() as i64);
        let end = crate::core::Point::new(b.x.round() as i64, b.y.round() as i64);
        if start == end {
            return Some(Vec::new());
        }
        // Foreign pins are obstacles in their own right. Core's router drops
        // the *whole body* of a symbol owning either endpoint so a wire can
        // leave its own pin — which also uncovers that symbol's other pins, and
        // a wire crossing one of those is a short, not a cosmetic flaw. Feeding
        // them in explicitly makes the router route around them instead of
        // producing a path the caller has to throw away.
        let mut obstacles = pin_obstacles.to_vec();
        obstacles.extend_from_slice(&self.fixed_obstacles);
        obstacles.extend_from_slice(copper);
        let clean = self
            .router
            .route_orthogonal_strict(&sheet, start, end, start_exit, end_exit, &obstacles)
            .filter(|route| route_is_within(route, self.route_bounds));
        if clean_only && clean.is_none() {
            return None;
        }
        let points = clean
            .or_else(|| {
                // Crossings allowed, foreign pins still not.
                // With no copper obstacles, this would repeat the exact
                // strict request that already returned no in-bounds route.
                if copper.is_empty() {
                    return None;
                }
                self.router
                    .route_orthogonal_strict(&sheet, start, end, start_exit, end_exit, &{
                        let mut fixed = pin_obstacles.to_vec();
                        fixed.extend_from_slice(&self.fixed_obstacles);
                        fixed
                    })
                    .filter(|route| route_is_within(route, self.route_bounds))
            })
            .or_else(|| {
                let fallback = self
                    .router
                    .route_orthogonal(&sheet, start, end, start_exit, end_exit);
                (!route_intersects_any(&fallback, &self.fixed_obstacles)
                    && route_is_within(&fallback, self.route_bounds))
                .then_some(fallback)
            })?;
        Some(
            points
                .into_iter()
                .map(|p| Pos2::new(p.x as f32, p.y as f32))
                .collect(),
        )
    }

    /// World position of every pin on the sheet that is genuinely **foreign**
    /// to `own_pins` — the one place that question is answered, shared by the
    /// router's obstacle set ([`Self::foreign_pin_obstacles`]) and the
    /// electrical backstop ([`Self::touches_foreign_copper`]).
    ///
    /// Testing only membership in `own_pins` misses ganged pins. Connector and MCU symbols can gang several distinct-keyed
    /// pads onto one offset — a USB-C receptacle's four VBUS pads
    /// (A4/A9/B4/B9) and four GND pads (A1/A12/B1/B12), an STM32's VSS gang.
    /// `canvas::pin_layout_is_corrupt` exists precisely to certify that shape
    /// as correct catalog data rather than corruption (tokito#551/#553). A
    /// generated net names *one* of those pads, so the other three are "not in
    /// `own_pins`" while sitting at **exactly** the position the net's own pin
    /// occupies. Every stub a terminal could possibly draw leaves from that
    /// point, so every candidate "touched a foreign pin",
    /// `separated_terminal_anchor` exhausted its ladder, and the connection was
    /// refused — silently floating the supply rail of every connector-bearing
    /// design (netlist-proven in the 2026-08-30 release audit: VBUS reached
    /// C1/C2/R3/J2 and no J1 pad at all).
    ///
    /// A ganged sibling is the same electrical node: it is tied to our pin
    /// *inside the physical part*, any wire reaching one necessarily reaches
    /// the other, and connecting to the pad means connecting to the whole
    /// stack. It can never be a short. This is the same exemption
    /// `core_runtime::route_hop_degrading` already applies on the interactive
    /// drag-reroute path (board #560/#569, "a foreign pin exactly stacked on
    /// `a` or `b` … is not a short, it is the hop's own anchor") — #569 only
    /// ever threaded it through the route backstop, never through the
    /// terminal/label separation path this feeds.
    ///
    /// Coincidence is required to be **within one symbol**: two different
    /// parts' pins landing on one point is a genuine placement short, not a
    /// gang, and stays foreign. Coincidence *inside* a symbol can only be a
    /// gang by the time it reaches here, because `canvas::symbol_pin_world`
    /// resolves through `effective_pin_layout`, which substitutes a
    /// non-coincident placeholder layout for any symbol whose coincident pins
    /// are differently *named* (tokito#319/#551).
    pub fn foreign_pin_positions(&self, own_pins: &[PinEndpoint]) -> Vec<Pos2> {
        let resolved = self.resolve_pins(own_pins, crate::layout::canvas::symbol_pin_world);
        Self::foreign_pins(&resolved)
            .into_iter()
            .map(|pin| pin.position)
            .collect()
    }

    /// Resolve every pin's world position exactly once, in symbol and pin
    /// order. `own` is decided once per pin through `PinEndpoint`'s own
    /// equality, which falls back to refdes for legacy nil uids; comparing the
    /// raw fields silently treats a net's own pin as foreign and rejects a
    /// perfectly good route. Nothing is retained between queries, so a moved
    /// symbol is always re-resolved.
    fn resolve_pins(
        &self,
        own_pins: &[PinEndpoint],
        mut resolve: impl FnMut(&Sym, &str) -> Pos2,
    ) -> Vec<ResolvedPin> {
        let mut resolved = Vec::new();
        for sym in self.symbols {
            for pin in &sym.pins {
                let endpoint = PinEndpoint::of(sym, pin.clone());
                let own = own_pins.contains(&endpoint);
                resolved.push(ResolvedPin {
                    position: resolve(sym, pin.as_str()),
                    center: sym.pos,
                    uid: sym.uid,
                    own,
                });
            }
        }
        resolved
    }

    /// The pins of `resolved` that are foreign to the net, in original order.
    /// See [`Self::foreign_pin_positions`] for what "foreign" means.
    fn foreign_pins(resolved: &[ResolvedPin]) -> Vec<&ResolvedPin> {
        // `(symbol uid, integer world point)` of the net's own pins. Keyed on
        // the resolved `Sym` rather than on `PinEndpoint`, whose uid is nil for
        // anchors loaded from legacy documents.
        let site = |pin: &ResolvedPin| {
            (
                pin.uid,
                pin.position.x.round() as i64,
                pin.position.y.round() as i64,
            )
        };
        let own_sites: std::collections::BTreeSet<(Uuid, i64, i64)> =
            resolved.iter().filter(|pin| pin.own).map(site).collect();
        resolved
            .iter()
            // A ganged sibling shares an own pin's site; see the doc comment
            // on `foreign_pin_positions`.
            .filter(|pin| !pin.own && !own_sites.contains(&site(pin)))
            .collect()
    }

    /// One-grid exit-corridor obstacles for every pin that is genuinely foreign
    /// to `own_pins`,
    /// PLUS a body-rect obstacle for every symbol that owns none of
    /// `own_pins`.
    ///
    /// Board: this used to return only point obstacles for foreign pins —
    /// nothing represented an unrelated symbol's drawn body between two
    /// pins the router IS trying to connect. A route between two far-apart
    /// pins could cross straight through a bystander symbol sitting in
    /// between without ever touching one of its pins, landing inside that
    /// body and tripping `DOC_WIRE_INSIDE_SYMBOL_BODY` at save time — the
    /// router had no reason not to, since nothing there registered as an
    /// obstacle. Every call site already treats this method's return value
    /// as "extra obstacles for this net," so folding body rects in here
    /// (rather than adding a fourth call site to remember) covers hop
    /// routing, trunk routing, and terminal/label placement in one place.
    ///
    /// See [`Self::generated_route`] for why the router needs pin
    /// obstacles explicitly, and [`Self::foreign_pin_positions`] for what
    /// "foreign" means for pins. A symbol counts as foreign here whenever
    /// none of its own pins appear in `own_pins` — i.e. it is a genuine
    /// bystander, not one of the endpoints this net is connecting.
    pub fn foreign_pin_obstacles(&self, own_pins: &[PinEndpoint]) -> Vec<crate::core::Rect> {
        self.foreign_pin_obstacles_with(own_pins, crate::layout::canvas::symbol_pin_world)
    }

    /// [`Self::foreign_pin_obstacles`] with the pin resolver injected, so a
    /// test can count resolutions. Production passes
    /// `canvas::symbol_pin_world`.
    fn foreign_pin_obstacles_with(
        &self,
        own_pins: &[PinEndpoint],
        resolve: impl FnMut(&Sym, &str) -> Pos2,
    ) -> Vec<crate::core::Rect> {
        let resolved = self.resolve_pins(own_pins, resolve);
        let mut out: Vec<crate::core::Rect> = Self::foreign_pins(&resolved)
            .into_iter()
            .map(|foreign| {
                let position = foreign.position;
                // Reserve the pin's first grid of escape, not just its exact
                // point. A signal route one grid in front of an unrelated pin
                // is electrically legal by itself, but it makes every later
                // power/net-terminal lead from that pin cross the signal. The
                // RC-filter QA in tokito#755 exposed this: OUT occupied the
                // first grid below C1.2, so the GND terminal had no legal
                // candidate and the generated netlist was incomplete.
                let exit = resolved
                    .iter()
                    .find(|pin| pin.position.distance(position) <= 0.5)
                    .map(|pin| {
                        let delta = pin.position - pin.center;
                        if delta.x.abs() >= delta.y.abs() {
                            egui::vec2(delta.x.signum(), 0.0)
                        } else {
                            egui::vec2(0.0, delta.y.signum())
                        }
                    })
                    .filter(|exit| exit.length_sq() > 0.0)
                    .unwrap_or_else(|| egui::vec2(1.0, 0.0));
                let end = position + exit * crate::layout::canvas::GRID_PX;
                crate::core::Rect::new(
                    crate::core::Point::new(position.x.round() as i64, position.y.round() as i64),
                    crate::core::Point::new(end.x.round() as i64, end.y.round() as i64),
                )
            })
            .collect();
        out.extend(self.foreign_symbol_body_obstacles(own_pins));
        out
    }

    fn foreign_symbol_body_obstacles(&self, own_pins: &[PinEndpoint]) -> Vec<crate::core::Rect> {
        self.symbols
            .iter()
            .filter(|sym| {
                !sym.pins.iter().any(|pin| {
                    own_pins
                        .iter()
                        .any(|owned| owned == &PinEndpoint::of(sym, pin.clone()))
                })
            })
            .map(symbol_body_obstacle_rect)
            .collect()
    }

    /// True when `segments` would make electrical contact with copper of a
    /// different net.
    ///
    /// Contact means a shared endpoint, or an endpoint landing on the interior
    /// of a foreign wire — the T that core's `infer_junctions` turns into a
    /// real junction, and therefore a short. A pure `+` crossing is
    /// deliberately NOT contact: KiCad and core both leave crossing wires
    /// isolated unless a junction says otherwise.
    ///
    /// This is a correctness backstop, not the primary mechanism. Obstacle-
    /// aware routing is what normally keeps nets apart; this catches the cases
    /// where the router had to degrade to a crossing-tolerant or L-shaped
    /// fallback.
    pub fn touches_foreign_copper(
        &self,
        segments: &[WireSegment],
        net_id: Uuid,
        own_pins: &[PinEndpoint],
    ) -> bool {
        const EPS: f32 = 0.5;
        let on =
            |p: Pos2, a: Pos2, b: Pos2| crate::layout::dist_point_to_segment_px(p, a, b) <= EPS;

        // A wire crossing a pin that is FOREIGN to this net is a short: the
        // v2→core adapter materializes a pin sitting on a wire's interior as a
        // real `Anchor::Pin` attachment. Symbol bodies are obstacles for the
        // router, but a degraded fallback route — or a label stub leaving along
        // an exit that points at a sibling pin — can still land on one. A pad
        // *ganged* onto one of this net's own pins is not foreign and never a
        // short; see [`Self::foreign_pin_positions`] (board #579).
        for position in self.foreign_pin_positions(own_pins) {
            if segments
                .iter()
                .any(|candidate| on(position, candidate.start, candidate.end))
            {
                return true;
            }
        }

        for existing in self.wire_segments {
            if existing.net_id == net_id {
                continue;
            }
            for candidate in segments {
                for point in [candidate.start, candidate.end] {
                    if on(point, existing.start, existing.end) {
                        return true;
                    }
                }
                for point in [existing.start, existing.end] {
                    if on(point, candidate.start, candidate.end) {
                        return true;
                    }
                }
            }
        }
        false
    }

    pub fn segments_from_points(
        &self,
        points: &[Pos2],
        net: &str,
        net_id: Uuid,
    ) -> Vec<WireSegment> {
        let mut out = Vec::new();
        for pair in points.windows(2) {
            if pair[0].distance(pair[1]) <= 0.5 {
                continue;
            }
            let mut seg = WireSegment::new(pair[0], pair[1], net.to_string());
            seg.net_id = net_id;
            out.push(seg);
        }
        out
    }
}

fn route_intersects_any(points: &[crate::core::Point], obstacles: &[crate::core::Rect]) -> bool {
    points.windows(2).any(|pair| {
        let segment = crate::core::Rect::new(pair[0], pair[1]);
        obstacles
            .iter()
            .any(|obstacle| segment.intersects(*obstacle))
    })
}

fn route_is_within(points: &[crate::core::Point], bounds: Option<crate::core::Rect>) -> bool {
    bounds.is_none_or(|bounds| points.iter().all(|point| bounds.contains(*point)))
}

/// Why a net's copper could not be planned — the missing half of the
/// generated-wiring story.
///
/// Before tokito#667 Phase 3 every one of these exits produced the same
/// observable outcome (a by-name label) through the same `Option::None`, so
/// nobody could say whether the router was refusing routes, whether the pin
/// cap was firing, or whether nets were simply too wide. That distribution is
/// what decides where drawing work should go next, so the planner now names
/// its exit and [`DeferralReason`] carries it out to the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CopperRefusal {
    /// Fewer than two pins resolved to live geometry — there is nothing to
    /// join. Distinct from a router failure: no route was ever attempted.
    SinglePin,
    /// [`gw::TrackAllocator`] had no free grid line within its search window,
    /// so no trunk could be planned, and the MST fallback also failed.
    NoTrackAvailable,
    /// The router itself found no acceptable path for at least one arm.
    RouterRefused,
    /// A complete plan existed and the electrical backstop
    /// ([`CopperPlanner::touches_foreign_copper`]) threw it away. This is a
    /// *different* problem from a router refusal — the geometry was drawable
    /// and would have shorted two nets — and conflating the two is what made
    /// the by-name fallback unreadable as a signal.
    PostRouteRejected,
}

impl From<CopperRefusal> for DeferralReason {
    fn from(refusal: CopperRefusal) -> Self {
        match refusal {
            CopperRefusal::SinglePin => DeferralReason::SinglePin,
            // "No track left" is a router exhaustion from the caller's point
            // of view; the distinction is kept inside `CopperRefusal` for the
            // planner's own callers and folded here.
            CopperRefusal::NoTrackAvailable | CopperRefusal::RouterRefused => {
                DeferralReason::RouterRefused
            }
            CopperRefusal::PostRouteRejected => DeferralReason::PostRouteRejected,
        }
    }
}

/// Why one net ended up connected **by name** instead of by copper.
///
/// Exactly one of these is recorded per net per generated-wiring pass, and
/// they are mutually exclusive by construction: the pass tests them in this
/// order and stops at the first that fires.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum DeferralReason {
    /// The caller asked for labels only ([`crate::layout::generated_wiring`] never saw
    /// the net). Not a drawing failure — a mode.
    LabelsOnlyMode,
    /// Fewer than two distinct pins resolved.
    SinglePin,
    /// More than `MAX_WIRED_NET_PINS` pins: a bus in all but name.
    PinCap,
    /// Bounding span wider than `NEAR_NET_SPAN_GRIDS`.
    SpanCap,
    /// A power/ground net whose local cluster could not be drawn as a rail.
    PowerRole,
    /// The router found no acceptable path (or none was available).
    RouterRefused,
    /// A plan existed and the electrical backstop threw it away.
    PostRouteRejected,
}

impl DeferralReason {
    /// Stable snake_case key, for report JSON and log lines.
    pub fn key(self) -> &'static str {
        match self {
            Self::LabelsOnlyMode => "labels_only_mode",
            Self::SinglePin => "single_pin",
            Self::PinCap => "pin_cap",
            Self::SpanCap => "span_cap",
            Self::PowerRole => "power_role",
            Self::RouterRefused => "router_refused",
            Self::PostRouteRejected => "post_route_rejected",
        }
    }

    /// Every variant, in declaration order — so a report can print a complete
    /// distribution including the zeroes, which are as informative as the
    /// non-zeroes.
    pub const ALL: [DeferralReason; 7] = [
        Self::LabelsOnlyMode,
        Self::SinglePin,
        Self::PinCap,
        Self::SpanCap,
        Self::PowerRole,
        Self::RouterRefused,
        Self::PostRouteRejected,
    ];
}

/// Why each net of one generated-wiring pass was drawn or deferred.
///
/// `drawn` plus the sum of `deferred` is the number of nets the pass
/// considered — an invariant the pass's own test pins.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DeferralStats {
    pub drawn: usize,
    /// Of `drawn`, how many were rail/ground clusters — drawn per-cluster by
    /// the power-role path, which never calls [`precopper_deferral_reason`]
    /// (a rail is drawn locally per cluster, never as one point-to-point net
    /// across the sheet — see `should_draw_as_copper`'s power-role clause).
    /// `PinCap` and `SpanCap` are consequently structurally unreachable for
    /// every one of these: they are policy checks scoped to the signal-net
    /// path, never consulted here. A power-heavy fixture reading 0 for both
    /// is therefore partly structural, not evidence the caps are doing
    /// anything — this count is what makes that legible instead of silently
    /// assumed.
    pub drawn_rail: usize,
    pub deferred: std::collections::BTreeMap<String, usize>,
}

impl DeferralStats {
    pub fn record_drawn(&mut self) {
        self.drawn += 1;
    }

    /// Like [`Self::record_drawn`], but for a rail/ground cluster the
    /// power-role path drew — see [`Self::drawn_rail`]'s doc comment for why
    /// this distinction exists.
    pub fn record_drawn_rail(&mut self) {
        self.drawn += 1;
        self.drawn_rail += 1;
    }

    pub fn record_deferred(&mut self, reason: DeferralReason) {
        *self.deferred.entry(reason.key().to_string()).or_insert(0) += 1;
    }

    pub fn count(&self, reason: DeferralReason) -> usize {
        self.deferred.get(reason.key()).copied().unwrap_or(0)
    }

    /// Total nets deferred to by-name across every reason.
    pub fn total_deferred(&self) -> usize {
        self.deferred.values().sum()
    }

    /// Fold another pass's counts in (a document is wired one batch at a time).
    pub fn merge(&mut self, other: &DeferralStats) {
        self.drawn += other.drawn;
        self.drawn_rail += other.drawn_rail;
        for (key, count) in &other.deferred {
            *self.deferred.entry(key.clone()).or_insert(0) += count;
        }
    }
}

/// Which cap a net trips, decided from the same facts
/// [`gw::should_draw_as_copper`] decides from — and, deliberately, decided by
/// re-asking that function rather than by re-implementing its rule.
///
/// `should_draw_as_copper` answers yes/no; this answers *which clause said
/// no*. Keeping them separate means the policy has exactly one home
/// (`generated_wiring`, which tokito#667 Phase 6 owns) and the accounting
/// cannot drift from it: if the function says draw, this returns `None`
/// whatever the clauses below would have said.
pub fn precopper_deferral_reason(sites: &[gw::PinSite], role: NetRole) -> Option<DeferralReason> {
    if gw::should_draw_as_copper(sites, role) {
        return None;
    }
    if sites.len() < 2 {
        return Some(DeferralReason::SinglePin);
    }
    if sites.len() > gw::MAX_WIRED_NET_PINS {
        return Some(DeferralReason::PinCap);
    }
    if role.is_power() {
        return Some(DeferralReason::PowerRole);
    }
    Some(DeferralReason::SpanCap)
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::pos2;

    fn sym_at(ref_des: &str, x: f32, y: f32) -> Sym {
        Sym::new_placed(
            ref_des.to_string(),
            Some("Device:R".into()),
            "1k".into(),
            pos2(x, y),
            vec!["1".into(), "2".into()],
            vec![("1".into(), -40.0, 0.0), ("2".into(), 40.0, 0.0)],
        )
    }

    /// Board: `foreign_pin_obstacles` used to return only point obstacles
    /// for OTHER symbols' pins — nothing represented a bystander symbol's
    /// drawn body sitting between two pins a net is trying to connect. A
    /// generated route between A and B could cross straight through C's
    /// body without ever touching one of C's pins.
    ///
    /// Three symbols in a line: A at x=-200, bystander C at x=0, B at
    /// x=200 — any direct route from A to B's pins passes through x=0.
    /// `own_pins = A ∪ B`'s pins; C owns none of them, so C must be
    /// foreign and its body rect must be in the returned obstacles.
    #[test]
    fn foreign_pin_obstacles_includes_bystander_symbol_bodies() {
        let a = sym_at("A", -200.0, 0.0);
        let c = sym_at("C", 0.0, 0.0);
        let b = sym_at("B", 200.0, 0.0);
        let symbols = vec![a.clone(), c.clone(), b.clone()];

        let router = StubRouter;
        let planner = CopperPlanner {
            router: &router,
            sheet_id: "sheet-1",
            symbols: &symbols,
            wire_segments: &[],
            fixed_obstacles: Vec::new(),
            route_bounds: None,
        };

        let own_pins = vec![
            PinEndpoint::of(&a, "1"),
            PinEndpoint::of(&a, "2"),
            PinEndpoint::of(&b, "1"),
            PinEndpoint::of(&b, "2"),
        ];
        let obstacles = planner.foreign_pin_obstacles(&own_pins);

        let c_body = symbol_body_obstacle_rect(&c);
        assert!(
            obstacles.contains(&c_body),
            "bystander C's body must be an obstacle: {obstacles:?} vs {c_body:?}"
        );
        let a_body = symbol_body_obstacle_rect(&a);
        let b_body = symbol_body_obstacle_rect(&b);
        assert!(
            !obstacles.contains(&a_body),
            "A owns pins in own_pins, so A's own body must not be an obstacle to itself"
        );
        assert!(
            !obstacles.contains(&b_body),
            "B owns pins in own_pins, so B's own body must not be an obstacle to itself"
        );
    }

    // ---- #903: pins are resolved once per obstacle query ------------------
    //
    // `reference_*` below is the pre-#903 scan, copied verbatim apart from
    // being free functions: it re-resolved `symbol_pin_world` for every pair
    // of pins. The production code must return exactly the same ordered
    // output while calling the resolver once per pin.

    struct StubRouter;
    impl OrthogonalRouter for StubRouter {
        fn route_orthogonal_strict(
            &self,
            _: &crate::core::SheetId,
            _: crate::core::Point,
            _: crate::core::Point,
            _: Option<crate::core::Orientation>,
            _: Option<crate::core::Orientation>,
            _: &[crate::core::Rect],
        ) -> Option<Vec<crate::core::Point>> {
            None
        }
        fn route_orthogonal(
            &self,
            _: &crate::core::SheetId,
            _: crate::core::Point,
            _: crate::core::Point,
            _: Option<crate::core::Orientation>,
            _: Option<crate::core::Orientation>,
        ) -> Vec<crate::core::Point> {
            Vec::new()
        }
    }

    fn planner<'a>(router: &'a StubRouter, symbols: &'a [Sym]) -> CopperPlanner<'a, StubRouter> {
        CopperPlanner {
            router,
            sheet_id: "sheet-1",
            symbols,
            wire_segments: &[],
            fixed_obstacles: Vec::new(),
            route_bounds: None,
        }
    }

    /// A symbol whose pins and local offsets are exactly `layout`.
    fn sym_with_layout(ref_des: &str, x: f32, y: f32, layout: &[(&str, f32, f32)]) -> Sym {
        Sym::new_placed(
            ref_des.to_string(),
            Some("Device:R".into()),
            "1k".into(),
            pos2(x, y),
            layout.iter().map(|(name, _, _)| name.to_string()).collect(),
            layout
                .iter()
                .map(|(name, dx, dy)| (name.to_string(), *dx, *dy))
                .collect(),
        )
    }

    fn own_of(sym: &Sym, pins: &[&str]) -> Vec<PinEndpoint> {
        pins.iter().map(|pin| PinEndpoint::of(sym, *pin)).collect()
    }

    fn reference_positions(symbols: &[Sym], own_pins: &[PinEndpoint]) -> Vec<Pos2> {
        let mut own_sites: std::collections::BTreeSet<(Uuid, i64, i64)> =
            std::collections::BTreeSet::new();
        let site = |sym: &Sym, position: Pos2| {
            (
                sym.uid,
                position.x.round() as i64,
                position.y.round() as i64,
            )
        };
        for sym in symbols {
            for pin in &sym.pins {
                if own_pins
                    .iter()
                    .any(|owned| owned == &PinEndpoint::of(sym, pin.clone()))
                {
                    own_sites.insert(site(sym, crate::layout::canvas::symbol_pin_world(sym, pin)));
                }
            }
        }
        let mut out = Vec::new();
        for sym in symbols {
            for pin in &sym.pins {
                let endpoint = PinEndpoint::of(sym, pin.clone());
                if own_pins.iter().any(|owned| owned == &endpoint) {
                    continue;
                }
                let position = crate::layout::canvas::symbol_pin_world(sym, pin);
                if own_sites.contains(&site(sym, position)) {
                    continue;
                }
                out.push(position);
            }
        }
        out
    }

    fn reference_obstacles(
        planner: &CopperPlanner<'_, StubRouter>,
        own_pins: &[PinEndpoint],
    ) -> Vec<crate::core::Rect> {
        let mut out: Vec<crate::core::Rect> = reference_positions(planner.symbols, own_pins)
            .into_iter()
            .map(|position| {
                let exit = planner
                    .symbols
                    .iter()
                    .find_map(|symbol| {
                        symbol.pins.iter().find_map(|pin| {
                            let pin_position = crate::layout::canvas::symbol_pin_world(symbol, pin);
                            (pin_position.distance(position) <= 0.5).then(|| {
                                let delta = pin_position - symbol.pos;
                                if delta.x.abs() >= delta.y.abs() {
                                    egui::vec2(delta.x.signum(), 0.0)
                                } else {
                                    egui::vec2(0.0, delta.y.signum())
                                }
                            })
                        })
                    })
                    .filter(|exit| exit.length_sq() > 0.0)
                    .unwrap_or_else(|| egui::vec2(1.0, 0.0));
                let end = position + exit * crate::layout::canvas::GRID_PX;
                crate::core::Rect::new(
                    crate::core::Point::new(position.x.round() as i64, position.y.round() as i64),
                    crate::core::Point::new(end.x.round() as i64, end.y.round() as i64),
                )
            })
            .collect();
        out.extend(planner.foreign_symbol_body_obstacles(own_pins));
        out
    }

    /// Assert the production positions and obstacles equal the reference scan,
    /// in order, and return the obstacles for fixture-specific assertions.
    fn assert_matches_reference(
        symbols: &[Sym],
        own_pins: &[PinEndpoint],
    ) -> Vec<crate::core::Rect> {
        let router = StubRouter;
        let planner = planner(&router, symbols);
        assert_eq!(
            planner.foreign_pin_positions(own_pins),
            reference_positions(symbols, own_pins),
            "foreign pin positions diverge from the pre-#903 scan"
        );
        let obstacles = planner.foreign_pin_obstacles(own_pins);
        assert_eq!(
            obstacles,
            reference_obstacles(&planner, own_pins),
            "foreign pin obstacles diverge from the pre-#903 scan"
        );
        obstacles
    }

    fn rect(x0: i64, y0: i64, x1: i64, y1: i64) -> crate::core::Rect {
        crate::core::Rect::new(
            crate::core::Point::new(x0, y0),
            crate::core::Point::new(x1, y1),
        )
    }

    #[test]
    fn obstacles_match_the_reference_scan_for_ordinary_symbols_903() {
        let a = sym_at("A", -200.0, 0.0);
        let c = sym_at("C", 0.0, 0.0);
        let b = sym_at("B", 200.0, 80.0);
        let d = sym_at("D", 0.0, 200.0);
        let own = [own_of(&a, &["1"]), own_of(&b, &["2"])].concat();
        let symbols = vec![a, c, b, d];
        let obstacles = assert_matches_reference(&symbols, &own);
        // A.2 (-160,0), C.1/C.2, B.1 (160,80), D.1/D.2: six pin corridors and
        // the C and D bodies (A and B own pins, so they have no body rect).
        assert_eq!(obstacles.len(), 6 + 2);
        assert!(obstacles.contains(&rect(-160, 0, -120, 0)));
        assert!(obstacles.contains(&rect(-40, 0, -80, 0)));
    }

    #[test]
    fn obstacles_match_the_reference_scan_for_rotated_and_mirrored_symbols_903() {
        let mut a = sym_at("A", -200.0, 0.0);
        a.rotation_deg = 180.0;
        let mut c = sym_at("C", 0.0, 0.0);
        c.rotation_deg = 90.0;
        c.mirror = crate::models::MirrorMode::X;
        let mut d = sym_at("D", 0.0, 200.0);
        d.rotation_deg = 270.0;
        d.mirror = crate::models::MirrorMode::Y;
        let mut e = sym_at("E", 200.0, 0.0);
        e.rotation_deg = 90.0;
        let own = own_of(&a, &["1"]);
        let symbols = vec![a, c, d, e];
        let obstacles = assert_matches_reference(&symbols, &own);
        // C, D and E each have two vertical pin corridors.
        let vertical = obstacles
            .iter()
            .filter(|r| r.min.x == r.max.x && r.min.y != r.max.y)
            .count();
        assert!(
            vertical == 6,
            "rotated pins must exit vertically: {obstacles:?}"
        );
    }

    #[test]
    fn obstacles_match_the_reference_scan_for_ganged_own_pins_903() {
        // Pins 1 and 2 are stacked at one point (a gang); naming 1 as the
        // net's own pin must also exempt 2.
        let g = sym_with_layout(
            "J1",
            0.0,
            0.0,
            &[("1", -40.0, 0.0), ("2", -40.0, 0.0), ("3", 40.0, 0.0)],
        );
        let other = sym_at("R1", 0.0, 200.0);
        let own = own_of(&g, &["1"]);
        let symbols = vec![g, other];
        let positions = {
            let router = StubRouter;
            planner(&router, &symbols).foreign_pin_positions(&own)
        };
        assert!(
            !positions.contains(&pos2(-40.0, 0.0)),
            "ganged sibling must not be foreign: {positions:?}"
        );
        assert!(positions.contains(&pos2(40.0, 0.0)));
        assert_matches_reference(&symbols, &own);
    }

    #[test]
    fn obstacles_match_the_reference_scan_for_nil_uid_legacy_ownership_903() {
        let mut a = sym_at("A", -200.0, 0.0);
        let mut b = sym_at("B", 200.0, 0.0);
        let c = sym_at("C", 0.0, 0.0);
        // Legacy anchors carry a nil uid, so identity falls back to refdes.
        let own = vec![
            PinEndpoint {
                sym_uid: Uuid::nil(),
                ref_des: "A".into(),
                pin_name: "1".into(),
            },
            PinEndpoint {
                sym_uid: Uuid::nil(),
                ref_des: "B".into(),
                pin_name: "2".into(),
            },
        ];
        assert_matches_reference(&[a.clone(), b.clone(), c.clone()], &own);
        // Legacy symbols too: two nil-uid symbols whose pins coincide share a
        // site key, exactly as in the old scan.
        a.uid = Uuid::nil();
        b.uid = Uuid::nil();
        b.pos = a.pos;
        let obstacles = assert_matches_reference(&[a.clone(), b, c], &own);
        assert!(!obstacles.is_empty());
        let router = StubRouter;
        let symbols = [a];
        let positions = planner(&router, &symbols).foreign_pin_positions(&own);
        assert_eq!(positions, vec![pos2(-160.0, 0.0)]);
    }

    #[test]
    fn coincident_foreign_pin_takes_the_first_owning_pins_exit_903() {
        // G.1 is the net's own pin at (-40,0), left of G's centre. H.2 lands on
        // the same point from the other side of H, so its own exit would be
        // +x; the first pin in order within 0.5 is G.1, so the corridor runs -x.
        let g = sym_with_layout(
            "J1",
            0.0,
            0.0,
            &[("1", -40.0, 0.0), ("2", -40.0, 0.0), ("3", 40.0, 0.0)],
        );
        let h = sym_at("R1", -80.0, 0.0);
        let own = own_of(&g, &["1"]);
        let symbols = vec![g, h];
        let obstacles = assert_matches_reference(&symbols, &own);
        assert!(obstacles.contains(&rect(-40, 0, -80, 0)), "{obstacles:?}");
        assert!(!obstacles.contains(&rect(-40, 0, 0, 0)), "{obstacles:?}");
    }

    #[test]
    fn exit_match_radius_is_half_a_pixel_inclusive_of_own_pins_903() {
        // X.1 is own at (260,0) and exits -x. Y's single pin sits at
        // (260.5,0) but would exit +x on its own: exactly 0.5 away, so X.1 wins.
        // Z's pin is 0.6 from P.1, so it matches itself and exits +x.
        let x = sym_at("X", 300.0, 0.0);
        let y = sym_with_layout("Y", 220.5, 0.0, &[("1", 40.0, 0.0)]);
        let p = sym_at("P", 500.0, 0.0);
        let z = sym_with_layout("Z", 420.6, 0.0, &[("1", 40.0, 0.0)]);
        let own = [own_of(&x, &["1"]), own_of(&p, &["1"])].concat();
        let symbols = vec![x, y, p, z];
        let obstacles = assert_matches_reference(&symbols, &own);
        assert!(obstacles.contains(&rect(261, 0, 221, 0)), "{obstacles:?}");
        assert!(obstacles.contains(&rect(461, 0, 501, 0)), "{obstacles:?}");
    }

    #[test]
    fn obstacles_follow_a_moved_symbol_903() {
        let a = sym_at("A", -200.0, 0.0);
        let mut c = sym_at("C", 0.0, 0.0);
        let b = sym_at("B", 200.0, 0.0);
        let own = [own_of(&a, &["1", "2"]), own_of(&b, &["1", "2"])].concat();
        let before = {
            let symbols = vec![a.clone(), c.clone(), b.clone()];
            assert_matches_reference(&symbols, &own)
        };
        c.pos = pos2(0.0, 120.0);
        let symbols = vec![a, c, b];
        let after = assert_matches_reference(&symbols, &own);
        assert_ne!(before, after, "moving C must change its obstacles");
        assert!(after.contains(&rect(-40, 120, -80, 120)), "{after:?}");
    }

    #[test]
    fn obstacle_query_resolves_each_pin_once_903() {
        // 60 two-pin symbols, some stacked on each other, a few owned.
        let mut symbols = Vec::new();
        for i in 0..60 {
            let (x, y) = ((i % 10) as f32 * 120.0, (i / 10) as f32 * 80.0);
            let mut sym = sym_at(&format!("R{i}"), x, y);
            if i % 7 == 0 {
                sym.pos = pos2(0.0, 0.0);
            }
            symbols.push(sym);
        }
        let own = [
            own_of(&symbols[0], &["1"]),
            own_of(&symbols[13], &["2"]),
            own_of(&symbols[42], &["1", "2"]),
        ]
        .concat();
        let pin_count: usize = symbols.iter().map(|sym| sym.pins.len()).sum();
        assert_eq!(pin_count, 120);

        let router = StubRouter;
        let planner = planner(&router, &symbols);
        let mut calls = 0usize;
        let obstacles = planner.foreign_pin_obstacles_with(&own, |sym, pin| {
            calls += 1;
            crate::layout::canvas::symbol_pin_world(sym, pin)
        });
        assert_eq!(calls, pin_count, "one resolver call per pin");
        assert_eq!(obstacles, reference_obstacles(&planner, &own));
    }

    #[test]
    fn generated_route_does_not_repeat_an_identical_strict_search() {
        use crate::core::{Orientation, Point, Rect, SheetId};
        use std::cell::Cell;

        #[derive(Default)]
        struct CountingRouter(Cell<usize>, Cell<usize>);
        impl OrthogonalRouter for CountingRouter {
            fn route_orthogonal_strict(
                &self,
                _: &SheetId,
                _: Point,
                _: Point,
                _: Option<Orientation>,
                _: Option<Orientation>,
                _: &[Rect],
            ) -> Option<Vec<Point>> {
                self.0.set(self.0.get() + 1);
                None
            }
            fn route_orthogonal(
                &self,
                _: &SheetId,
                start: Point,
                end: Point,
                _: Option<Orientation>,
                _: Option<Orientation>,
            ) -> Vec<Point> {
                self.1.set(self.1.get() + 1);
                vec![start, end]
            }
        }

        let copper = [Rect::new(Point::new(20, 20), Point::new(40, 40))];
        for (obstacles, clean_only, expected) in [
            (&copper[..0], false, (1, 1)),
            (&copper[..], false, (2, 1)),
            (&copper[..0], true, (1, 0)),
        ] {
            let router = CountingRouter::default();
            let planner = CopperPlanner {
                router: &router,
                sheet_id: "sheet-1",
                symbols: &[],
                wire_segments: &[],
                fixed_obstacles: Vec::new(),
                route_bounds: None,
            };
            let route = planner.generated_route(
                pos2(0.0, 0.0),
                pos2(80.0, 0.0),
                None,
                None,
                obstacles,
                &[],
                clean_only,
            );
            assert_eq!((router.0.get(), router.1.get()), expected);
            assert_eq!(route.is_some(), !clean_only);
        }
    }

    #[test]
    fn generated_route_postconditions_reject_keepouts_and_page_escape() {
        let bounds = crate::core::Rect::new(
            crate::core::Point::new(-100, -100),
            crate::core::Point::new(100, 100),
        );
        let keepout = crate::core::Rect::new(
            crate::core::Point::new(20, 20),
            crate::core::Point::new(60, 60),
        );
        let clean = [
            crate::core::Point::new(-80, 0),
            crate::core::Point::new(80, 0),
        ];
        let crossing = [
            crate::core::Point::new(0, 40),
            crate::core::Point::new(80, 40),
        ];
        let escaped = [
            crate::core::Point::new(0, 0),
            crate::core::Point::new(120, 0),
        ];
        assert!(route_is_within(&clean, Some(bounds)));
        assert!(!route_intersects_any(&clean, &[keepout]));
        assert!(route_intersects_any(&crossing, &[keepout]));
        assert!(!route_is_within(&escaped, Some(bounds)));
    }

    fn site(x: f32, y: f32) -> gw::PinSite {
        gw::PinSite::new(pos2(x, y), Vec2::new(1.0, 0.0))
    }

    /// The pin cap and the span cap are different defects with different
    /// fixes, and before this they were the same `false`. Each clause of
    /// `should_draw_as_copper` must map to its own reason.
    #[test]
    fn precopper_reason_separates_the_pin_cap_from_the_span_cap_667() {
        let over_pin_cap: Vec<gw::PinSite> = (0..=gw::MAX_WIRED_NET_PINS)
            .map(|i| site(i as f32 * 10.0, 0.0))
            .collect();
        assert!(over_pin_cap.len() > gw::MAX_WIRED_NET_PINS);
        assert_eq!(
            precopper_deferral_reason(&over_pin_cap, NetRole::Signal),
            Some(DeferralReason::PinCap),
            "a net past MAX_WIRED_NET_PINS must be counted as the pin cap"
        );

        // Two pins, so the pin cap cannot fire; wider than the span cap.
        let far = vec![
            site(0.0, 0.0),
            site(
                gw::NEAR_NET_SPAN_GRIDS * crate::layout::canvas::GRID_PX * 2.0,
                0.0,
            ),
        ];
        assert_eq!(
            precopper_deferral_reason(&far, NetRole::Signal),
            Some(DeferralReason::SpanCap),
            "a two-pin net wider than NEAR_NET_SPAN_GRIDS must be counted as the span cap"
        );

        assert_eq!(
            precopper_deferral_reason(&[site(0.0, 0.0)], NetRole::Signal),
            Some(DeferralReason::SinglePin)
        );
        assert_eq!(
            precopper_deferral_reason(&[site(0.0, 0.0), site(80.0, 0.0)], NetRole::Ground),
            Some(DeferralReason::PowerRole)
        );
    }

    /// The accounting must never disagree with the policy it reports on: a net
    /// `should_draw_as_copper` accepts has no deferral reason at all.
    #[test]
    fn precopper_reason_is_none_exactly_when_copper_is_attempted_667() {
        let near = vec![site(0.0, 0.0), site(80.0, 0.0)];
        assert!(gw::should_draw_as_copper(&near, NetRole::Signal));
        assert_eq!(precopper_deferral_reason(&near, NetRole::Signal), None);
    }

    #[test]
    fn deferral_stats_count_and_merge() {
        let mut a = DeferralStats::default();
        a.record_drawn();
        a.record_deferred(DeferralReason::PinCap);
        a.record_deferred(DeferralReason::PinCap);
        let mut b = DeferralStats::default();
        b.record_deferred(DeferralReason::SpanCap);
        a.merge(&b);
        assert_eq!(a.drawn, 1);
        assert_eq!(a.count(DeferralReason::PinCap), 2);
        assert_eq!(a.count(DeferralReason::SpanCap), 1);
        assert_eq!(a.total_deferred(), 3);
    }
}
