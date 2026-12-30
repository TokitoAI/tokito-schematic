//! Generic schematic layout hygiene for generated edits.
//!
//! This pass is intentionally circuit-agnostic: it does not special-case LED
//! circuits, power trees, or any other topology. It measures each symbol's
//! rendered pin/body extents, adds a grid-derived clearance envelope, and
//! deterministically relaxes overlapping envelopes. Callers choose which
//! refdes are movable so applying a small generated edit does not reshuffle
//! unrelated user-drawn circuitry.
//!
//! # Connectivity-aware placement (board #540)
//!
//! [`arrange_generated_symbols`] implements the classical **layered (Sugiyama)
//! drawing pipeline**, not a bespoke heuristic:
//!
//! * Sugiyama, Tagawa & Toda, "Methods for Visual Understanding of
//!   Hierarchical System Structures", *IEEE Trans. SMC* SMC-11(2):109–125,
//!   1981 — the original 4-phase pipeline.
//! * Gansner, Koutsofios, North & Vo, "A Technique for Drawing Directed
//!   Graphs", *IEEE TSE* 19(3):214–230, 1993 — the `dot` algorithm. Phase
//!   names below follow ELK's `org.eclipse.elk.layered` documentation
//!   (EPL-2.0; algorithms published openly, no code borrowed).
//! * Eades & Wormald, "Edge crossings in drawings of bipartite graphs",
//!   *Algorithmica* 11:379–403, 1994 — the median crossing-reduction
//!   heuristic (3-approximation) used in `order_layers`, with the standard
//!   `transpose` post-pass.
//! * Zink, Walter, Baumeister & Wolff, "Layered Drawing of Undirected Graphs
//!   with Generalized Port Constraints", *CGTA* 2022 (arXiv:2008.10583) — a
//!   net graph is undirected and ELK Layered has no undirected mode, so the
//!   graph is oriented first. We use a deterministic schematic-specific root
//!   rule (most pins, then highest degree, then refdes) rather than their full
//!   port-constraint heuristics: at ≤ ~30 symbols the difference is not
//!   observable and the simple rule is trivially reproducible.
//! * Gulgonul, "Weave: Verified Netlist-to-Schematic Conversion via Layered
//!   Graph Layout", arXiv:2607.03835, 2026 — net-role classification before
//!   layout (rails/ground never enter the layering graph) and "placement
//!   patterns" for structures that would otherwise fight the layered layout.
//!   [`extract_satellites`] is our instance of that architecture.
//!
//! Deliberate simplifications, all recorded so a later pass can upgrade them:
//! longest-path layering instead of `dot`'s network simplex, and the
//! priority/median coordinate method (Sugiyama's original, refined by Carpano)
//! instead of Brandes & Köpf, "Fast and Simple Horizontal Coordinate
//! Assignment", GD 2001 (LNCS 2265; erratum arXiv:2008.01252).
//!
//! Hyperedges (a net joins N pins) use **star expansion** — one dummy net node
//! per net — which is lossless and keeps a multi-terminal net on the same
//! dummy-chain machinery Sugiyama already uses for long edges. Clique
//! expansion would be O(k²) per k-pin net and would discard hyperedge
//! identity.
//!
//! Everything here is a pure function over plain data: no egui context, no
//! `SchematicEditor`, no document. Every map/set is a `BTree*` so iteration
//! order — and therefore the emitted geometry — is deterministic.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};

use egui::{pos2, vec2, Pos2, Rect, Vec2};

use crate::layout::canvas::{
    sch_world_per_mm, sheet_bounds_world, snap_world_pos, sym_offset_to_world,
    symbol_hit_half_extents, symbol_pin_world, Sym, GRID_PX, SCH_FIELD_FONT_MM,
};

const MIN_CLEARANCE_GRIDS: f32 = 2.0;
const MAX_RELAX_ITERS: usize = 80;
const MONO_FIELD_CHAR_WIDTH_EM: f32 = 0.62;
/// Height of the Reference-plus-Value field stack, in field-font heights: two
/// lines at 1.2 galley heights each.
const FIELD_STACK_LINE_HEIGHTS: f32 = 2.4;
/// One of those two lines — what the LOD form actually paints
/// ([`field_text_rect`]). Derived rather than written out again so the galley
/// height these graphics are measured in has exactly one value in this file.
const FIELD_LINE_HEIGHTS: f32 = FIELD_STACK_LINE_HEIGHTS * 0.5;
pub const GRAPH_COLUMN_GAP_GRIDS: f32 = 6.0;
const GRAPH_ROW_GAP_GRIDS: f32 = 4.0;
const GRAPH_COMPONENT_GAP_GRIDS: f32 = 8.0;
/// Breathing gap between a host's clearance envelope and an attached passive.
const SATELLITE_GAP_GRIDS: f32 = 1.0;
/// Crossing-reduction sweeps (down/up alternating). ELK and `dot` both run a
/// couple of dozen; our layer counts are single-digit, so this converges long
/// before the cap.
const MAX_ORDERING_SWEEPS: usize = 8;
/// Coordinate-assignment refinement passes (forward + backward count as one).
const COORD_REFINE_PASSES: usize = 3;

// ---------------------------------------------------------------------------
// Net roles (Weave-style classification, run before any layout)
// ---------------------------------------------------------------------------

/// What a net *is*, decided from its name before layout runs.
///
/// Rails and ground never enter the layering graph: they connect nearly
/// everything, so leaving them in makes every symbol adjacent to every other
/// symbol and destroys the signal structure the drawing is supposed to show.
///
/// Hoisted into the shared `tokito` lib crate (board #620) — `native`
/// already depends on `tokito` (path dependency), and the eval harness
/// needed this exact classifier for its ERC named-endpoint exemption but
/// couldn't depend on this heavy GUI crate (egui/winit/wgpu) just to reuse
/// one small, pure, stateless string classifier, so it hand-copied it
/// instead. That copy silently drifted from this one (board #612's drift
/// class). Re-exported here so every existing
/// `layout_cleanup::{classify_net_role, NetRole}` call site in this crate
/// keeps working unchanged.
pub use crate::net_role::{classify_net_role, NetRole};

/// A net exactly as the generated batch describes it: a name plus the
/// `(ref_des, pin)` pairs it joins.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetPlan {
    pub name: String,
    pub pins: Vec<(String, String)>,
}

impl NetPlan {
    pub fn new(name: impl Into<String>, pins: Vec<(String, String)>) -> Self {
        Self {
            name: name.into(),
            pins,
        }
    }

    pub fn role(&self) -> NetRole {
        classify_net_role(&self.name)
    }
}

// ---------------------------------------------------------------------------
// Overlap relaxation (group-aware)
// ---------------------------------------------------------------------------

/// Spread overlapping symbols on the schematic grid.
///
/// `movable_refs == None` means every symbol may move (appropriate for a full
/// AI-generated replacement). `Some(set)` restricts motion to just those
/// generated/added symbols.
pub fn relax_symbol_layout(symbols: &mut [Sym], movable_refs: Option<&HashSet<String>>) -> bool {
    let groups: Vec<Vec<usize>> = (0..symbols.len()).map(|idx| vec![idx]).collect();
    relax_symbol_groups(symbols, &groups, movable_refs)
}

/// Group-aware overlap spreading (board #540).
///
/// Each group moves as a rigid body, so a host symbol and the passives
/// clustered around its pins keep their relative geometry. This is the fix for
/// an ordering dependency: clustering must
/// happen *before* spreading, and the spread must not undo it.
///
/// `groups` must partition `0..symbols.len()`; symbols missing from it are
/// treated as singleton groups.
pub fn relax_symbol_groups(
    symbols: &mut [Sym],
    groups: &[Vec<usize>],
    movable_refs: Option<&HashSet<String>>,
) -> bool {
    if symbols.len() < 2 {
        return false;
    }
    let groups = normalized_groups(symbols.len(), groups);
    if groups.len() < 2 {
        return false;
    }

    let movable_symbol = |sym: &Sym| {
        movable_refs
            .map(|refs| refs.contains(&sym.ref_des))
            .unwrap_or(true)
    };
    // A group moves only if every member may move — a group straddling a
    // pinned user symbol must not drag it.
    let group_movable: Vec<bool> = groups
        .iter()
        .map(|members| members.iter().all(|idx| movable_symbol(&symbols[*idx])))
        .collect();
    if !group_movable.iter().any(|m| *m) {
        return false;
    }

    // Offsets of every member relative to its group's reference point, so a
    // group translation keeps the cluster rigid.
    let anchors: Vec<Pos2> = groups
        .iter()
        .map(|members| symbols[members[0]].pos)
        .collect();
    let mut positions = anchors.clone();
    let mut moved = false;

    for _ in 0..MAX_RELAX_ITERS {
        let mut changed_this_iter = false;
        for i in 0..groups.len() {
            for j in (i + 1)..groups.len() {
                if !group_movable[i] && !group_movable[j] {
                    continue;
                }
                let a = group_envelope(symbols, &groups[i], positions[i] - anchors[i]);
                let b = group_envelope(symbols, &groups[j], positions[j] - anchors[j]);
                let Some(push) = separation_vector(
                    a,
                    b,
                    &symbols[groups[i][0]].ref_des,
                    &symbols[groups[j][0]].ref_des,
                ) else {
                    continue;
                };
                match (group_movable[i], group_movable[j]) {
                    (true, true) => {
                        positions[i] -= push * 0.5;
                        positions[j] += push * 0.5;
                    }
                    (true, false) => positions[i] -= push,
                    (false, true) => positions[j] += push,
                    (false, false) => {}
                }
                changed_this_iter = true;
                moved = true;
            }
        }

        for (idx, pos) in positions.iter_mut().enumerate() {
            if group_movable[idx] {
                *pos = clamp_to_sheet(*pos);
            }
        }

        if !changed_this_iter {
            break;
        }
    }

    if !moved {
        return false;
    }

    let mut committed = false;
    for (group_idx, members) in groups.iter().enumerate() {
        if !group_movable[group_idx] {
            continue;
        }
        let snapped_anchor = snap_world_pos(clamp_to_sheet(positions[group_idx]));
        let delta = snapped_anchor - anchors[group_idx];
        if delta.length() <= 0.5 {
            continue;
        }
        for idx in members {
            let target = snap_world_pos(clamp_to_sheet(symbols[*idx].pos + delta));
            if symbols[*idx].pos.distance(target) > 0.5 {
                symbols[*idx].pos = target;
                committed = true;
            }
        }
    }
    committed
}

fn normalized_groups(len: usize, groups: &[Vec<usize>]) -> Vec<Vec<usize>> {
    let mut seen = vec![false; len];
    let mut out: Vec<Vec<usize>> = Vec::with_capacity(groups.len());
    for members in groups {
        let mut kept: Vec<usize> = Vec::with_capacity(members.len());
        for idx in members {
            if *idx < len && !seen[*idx] {
                seen[*idx] = true;
                kept.push(*idx);
            }
        }
        if !kept.is_empty() {
            out.push(kept);
        }
    }
    for (idx, taken) in seen.iter().enumerate() {
        if !taken {
            out.push(vec![idx]);
        }
    }
    out
}

fn group_envelope(symbols: &[Sym], members: &[usize], delta: Vec2) -> Rect {
    let mut bounds = Rect::NOTHING;
    for idx in members {
        bounds = bounds.union(envelope(&symbols[*idx], symbols[*idx].pos + delta));
    }
    bounds
}

// ---------------------------------------------------------------------------
// Satellite (attached-passive) extraction
// ---------------------------------------------------------------------------

/// A two-terminal passive bound to one pin of a larger symbol.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SatelliteBinding {
    /// Index of the passive.
    pub satellite: usize,
    /// Index of the symbol it hangs off.
    pub host: usize,
    /// Pin on the host it attaches to.
    pub host_pin: String,
    /// The satellite's own pin facing the host.
    pub near_pin: String,
    /// The satellite's other pin (the one heading for the rail).
    pub far_pin: String,
}

/// Detect passives that should be drawn beside a specific host pin rather than
/// laid out as independent graph nodes.
///
/// Two published-pattern cases, both instances of Weave's "placement pattern"
/// idea (arXiv:2607.03835) — the predicates themselves are ours; the survey
/// found no canonical citable algorithm for schematic satellite grouping, only
/// ALIGN's proximity/symmetry *constraint groups* (arXiv:2008.10682), which
/// target GDSII layout rather than diagram legibility.
///
/// 1. **Signal satellite** — one pin on a rail/ground net, the other on a
///    signal net whose only other member is one symbol. This is the pull-down
///    / pull-up / series-termination shape (`R` on `CC1` to `GND`).
/// 2. **Rail satellite** — both pins on rail/ground nets. This is the
///    decoupling / bulk / bleeder shape; connectivity alone cannot say which
///    device it serves, so it binds to the highest-pin-count symbol on the
///    non-ground rail (the biggest consumer of that rail).
///
/// Chains are refused: a satellite may not host another satellite, and a
/// symbol that is already a host may not become a satellite.
pub fn extract_satellites(symbols: &[Sym], nets: &[NetPlan]) -> Vec<SatelliteBinding> {
    let by_ref = index_by_refdes(symbols);
    let mut nets_of_symbol: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
    let mut members_of_net: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); nets.len()];
    // (symbol, pin) -> net indexes.
    let mut nets_of_pin: BTreeMap<(usize, String), BTreeSet<usize>> = BTreeMap::new();
    for (net_idx, net) in nets.iter().enumerate() {
        for (ref_des, pin) in &net.pins {
            let Some(sym_idx) = by_ref.get(ref_des.as_str()).copied() else {
                continue;
            };
            members_of_net[net_idx].insert(sym_idx);
            nets_of_symbol.entry(sym_idx).or_default().insert(net_idx);
            nets_of_pin
                .entry((sym_idx, pin.clone()))
                .or_default()
                .insert(net_idx);
        }
    }
    let roles: Vec<NetRole> = nets.iter().map(NetPlan::role).collect();

    // Candidates in refdes order so the outcome cannot depend on symbol
    // insertion order.
    let mut candidates: Vec<usize> = (0..symbols.len())
        .filter(|idx| is_two_terminal_passive(&symbols[*idx]))
        .collect();
    candidates.sort_by(|a, b| symbols[*a].ref_des.cmp(&symbols[*b].ref_des));

    let mut bindings: Vec<SatelliteBinding> = Vec::new();
    let mut is_satellite = vec![false; symbols.len()];
    let mut is_host = vec![false; symbols.len()];

    for sat in candidates {
        if is_host[sat] {
            continue;
        }
        let pins = &symbols[sat].pins;
        if pins.len() != 2 {
            continue;
        }
        let mut resolved: Option<SatelliteBinding> = None;
        for (near_idx, far_idx) in [(0usize, 1usize), (1, 0)] {
            let near_pin = &pins[near_idx];
            let far_pin = &pins[far_idx];
            let far_nets = nets_of_pin.get(&(sat, far_pin.clone()));
            let far_is_power = far_nets
                .map(|set| set.iter().any(|n| roles[*n].is_power()))
                .unwrap_or(false);
            if !far_is_power {
                continue;
            }
            let Some(near_nets) = nets_of_pin.get(&(sat, near_pin.clone())) else {
                continue;
            };
            // Case 1: near pin on a signal net with exactly one other member.
            for net_idx in near_nets {
                if roles[*net_idx] != NetRole::Signal {
                    continue;
                }
                let others: Vec<usize> = members_of_net[*net_idx]
                    .iter()
                    .copied()
                    .filter(|idx| *idx != sat)
                    .collect();
                if others.len() != 1 {
                    continue;
                }
                let host = others[0];
                if is_satellite[host] || host == sat {
                    continue;
                }
                let Some(host_pin) = pin_of_symbol_on_net(nets, *net_idx, &symbols[host].ref_des)
                else {
                    continue;
                };
                resolved = Some(SatelliteBinding {
                    satellite: sat,
                    host,
                    host_pin,
                    near_pin: near_pin.clone(),
                    far_pin: far_pin.clone(),
                });
                break;
            }
            if resolved.is_some() {
                break;
            }
            // Case 2: both pins on power nets — bind to the biggest consumer
            // of the near pin's non-ground rail.
            let mut rail_choice: Option<usize> = None;
            for net_idx in near_nets {
                if roles[*net_idx] == NetRole::Rail {
                    rail_choice = Some(*net_idx);
                    break;
                }
            }
            let rail = rail_choice.or_else(|| {
                near_nets
                    .iter()
                    .copied()
                    .find(|net_idx| roles[*net_idx] == NetRole::Ground)
            });
            let Some(rail) = rail else { continue };
            let host = members_of_net[rail]
                .iter()
                .copied()
                .filter(|idx| *idx != sat && !is_satellite[*idx])
                .filter(|idx| !is_two_terminal_passive(&symbols[*idx]))
                .max_by(|a, b| {
                    symbols[*a]
                        .pins
                        .len()
                        .cmp(&symbols[*b].pins.len())
                        .then_with(|| symbols[*b].ref_des.cmp(&symbols[*a].ref_des))
                });
            let Some(host) = host else { continue };
            let Some(host_pin) = pin_of_symbol_on_net(nets, rail, &symbols[host].ref_des) else {
                continue;
            };
            resolved = Some(SatelliteBinding {
                satellite: sat,
                host,
                host_pin,
                near_pin: near_pin.clone(),
                far_pin: far_pin.clone(),
            });
            break;
        }
        if let Some(binding) = resolved {
            is_satellite[binding.satellite] = true;
            is_host[binding.host] = true;
            bindings.push(binding);
        }
    }

    bindings.sort_by(|a, b| {
        symbols[a.host]
            .ref_des
            .cmp(&symbols[b.host].ref_des)
            .then_with(|| a.host_pin.cmp(&b.host_pin))
            .then_with(|| {
                symbols[a.satellite]
                    .ref_des
                    .cmp(&symbols[b.satellite].ref_des)
            })
    });
    bindings
}

fn pin_of_symbol_on_net(nets: &[NetPlan], net_idx: usize, ref_des: &str) -> Option<String> {
    let mut pins: Vec<&String> = nets[net_idx]
        .pins
        .iter()
        .filter(|(r, _)| r == ref_des)
        .map(|(_, p)| p)
        .collect();
    pins.sort();
    pins.first().map(|p| (*p).clone())
}

fn is_two_terminal_passive(sym: &Sym) -> bool {
    if sym.pins.len() != 2 {
        return false;
    }
    matches!(
        sym.ref_des.chars().next().map(|c| c.to_ascii_uppercase()),
        Some('R') | Some('C') | Some('L')
    )
}

fn index_by_refdes(symbols: &[Sym]) -> BTreeMap<&str, usize> {
    let mut out = BTreeMap::new();
    for (idx, sym) in symbols.iter().enumerate() {
        out.entry(sym.ref_des.as_str()).or_insert(idx);
    }
    out
}

// ---------------------------------------------------------------------------
// The layered pipeline
// ---------------------------------------------------------------------------

/// Arrange a fully generated schematic from connectivity alone.
///
/// Placement proceeds in this order:
/// **classify → extract satellites → layer → order →
/// coordinates → attach satellites → group-relax**. Relaxing before clustering
/// (what the app did before #540) destroys the clusters.
///
/// Returns `true` when any symbol actually moved.
pub fn arrange_generated_symbols(symbols: &mut [Sym], nets: &[NetPlan]) -> bool {
    if symbols.len() < 2 {
        return false;
    }

    let bindings = extract_satellites(symbols, nets);
    let mut satellite_of = vec![None; symbols.len()];
    for (order, binding) in bindings.iter().enumerate() {
        satellite_of[binding.satellite] = Some(order);
    }
    let core_nodes: Vec<usize> = (0..symbols.len())
        .filter(|idx| satellite_of[*idx].is_none())
        .collect();
    if core_nodes.is_empty() {
        return false;
    }

    let placements = layout_core_nodes(symbols, nets, &core_nodes);
    let mut moved = false;
    for (idx, pos) in &placements {
        let snapped = snap_world_pos(*pos);
        if symbols[*idx].pos.distance(snapped) > 0.5 {
            symbols[*idx].pos = snapped;
            moved = true;
        }
    }

    // Satellites settle against their now-final host geometry.
    moved |= attach_satellites(symbols, &bindings);

    // Groups: host + its satellites move rigidly from here on.
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut group_of_host: BTreeMap<usize, usize> = BTreeMap::new();
    for idx in &core_nodes {
        group_of_host.insert(*idx, groups.len());
        groups.push(vec![*idx]);
    }
    for binding in &bindings {
        if let Some(group) = group_of_host.get(&binding.host) {
            groups[*group].push(binding.satellite);
        } else {
            groups.push(vec![binding.satellite]);
        }
    }
    moved |= relax_symbol_groups(symbols, &groups, None);

    // Centre the finished drawing on the page.
    let mut bounds = Rect::NOTHING;
    for sym in symbols.iter() {
        bounds = bounds.union(envelope(sym, sym.pos));
    }
    let shift = -bounds.center().to_vec2();
    if shift.length() > 0.5 {
        for sym in symbols.iter_mut() {
            let target = snap_world_pos(clamp_to_sheet(sym.pos + shift));
            if sym.pos.distance(target) > 0.5 {
                sym.pos = target;
                moved = true;
            }
        }
    }
    moved
}

/// Keep complete generated symbol envelopes inside the active page and out of
/// reserved drawing areas such as the title block. Unlike the historical
/// center-point clamp, this accounts for pins, field text, and clearance.
pub fn constrain_generated_symbols(
    symbols: &mut [Sym],
    movable_refs: Option<&HashSet<String>>,
    sheet: Rect,
    keepouts: &[Rect],
) -> bool {
    let usable = sheet.shrink(GRID_PX * 2.0);
    let mut moved = false;
    for sym in symbols.iter_mut() {
        if movable_refs.is_some_and(|refs| !refs.contains(&sym.ref_des)) {
            continue;
        }
        let original = sym.pos;
        let mut target = fit_envelope_in_rect(sym, sym.pos, usable);
        for keepout in keepouts {
            let current = envelope(sym, target);
            if !current.intersects(*keepout) {
                continue;
            }
            let candidates = [
                vec2(0.0, keepout.top() - current.bottom() - GRID_PX),
                vec2(keepout.left() - current.right() - GRID_PX, 0.0),
                vec2(keepout.right() - current.left() + GRID_PX, 0.0),
                vec2(0.0, keepout.bottom() - current.top() + GRID_PX),
            ];
            target = candidates
                .into_iter()
                .map(|delta| fit_envelope_in_rect(sym, target + delta, usable))
                .filter(|candidate| !envelope(sym, *candidate).intersects(*keepout))
                .min_by(|a, b| {
                    a.distance(target)
                        .partial_cmp(&b.distance(target))
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .unwrap_or(target);
        }
        target = fit_envelope_in_rect(sym, target, usable);
        if original.distance(target) > 0.5 {
            sym.pos = target;
            moved = true;
        }
    }
    moved |= repair_constrained_overlaps(symbols, movable_refs, usable, keepouts);
    moved
}

/// Per-component page/keepout fitting may break the separation established by
/// the graph layout. Move only colliding generated components, preferring the
/// smaller component and the nearest legal grid position. No identity or pin
/// orientation changes are involved; the caller reroutes the resulting move.
fn repair_constrained_overlaps(
    symbols: &mut [Sym],
    movable_refs: Option<&HashSet<String>>,
    usable: Rect,
    keepouts: &[Rect],
) -> bool {
    let mut order: Vec<_> = (0..symbols.len())
        .filter(|&i| movable_refs.is_none_or(|refs| refs.contains(&symbols[i].ref_des)))
        .collect();
    order.sort_by(|&a, &b| {
        envelope(&symbols[a], symbols[a].pos)
            .area()
            .total_cmp(&envelope(&symbols[b], symbols[b].pos).area())
            .then_with(|| symbols[a].ref_des.cmp(&symbols[b].ref_des))
    });
    let mut moved = false;
    for index in order {
        let sym = &symbols[index];
        let current = envelope(sym, sym.pos);
        let obstacles: Vec<_> = symbols
            .iter()
            .enumerate()
            .filter(|(other, _)| *other != index)
            .map(|(_, other)| envelope(other, other.pos))
            .chain(keepouts.iter().copied())
            .collect();
        if !obstacles.iter().any(|other| current.intersects(*other)) {
            continue;
        }
        let half = current.size() * 0.5;
        let mut candidates = Vec::with_capacity(obstacles.len() * 8 + 4);
        for obstacle in &obstacles {
            let left = obstacle.left() - half.x - GRID_PX;
            let right = obstacle.right() + half.x + GRID_PX;
            let top = obstacle.top() - half.y - GRID_PX;
            let bottom = obstacle.bottom() + half.y + GRID_PX;
            candidates.extend([
                pos2(left, sym.pos.y),
                pos2(right, sym.pos.y),
                pos2(sym.pos.x, top),
                pos2(sym.pos.x, bottom),
                pos2(left, top),
                pos2(left, bottom),
                pos2(right, top),
                pos2(right, bottom),
            ]);
        }
        for x in [usable.left() + half.x, usable.right() - half.x] {
            for y in [usable.top() + half.y, usable.bottom() - half.y] {
                candidates.push(pos2(x, y));
            }
        }
        let target = candidates
            .into_iter()
            .map(|point| fit_envelope_in_rect(sym, point, usable))
            .filter(|point| {
                let rect = envelope(sym, *point);
                usable.contains_rect(rect) && !obstacles.iter().any(|other| rect.intersects(*other))
            })
            .min_by(|a, b| {
                a.distance_sq(sym.pos)
                    .total_cmp(&b.distance_sq(sym.pos))
                    .then_with(|| a.x.total_cmp(&b.x))
                    .then_with(|| a.y.total_cmp(&b.y))
            });
        if let Some(target) = target.filter(|point| point.distance(sym.pos) > 0.5) {
            symbols[index].pos = target;
            moved = true;
        }
    }
    moved
}

/// Qualification for generated placement, after fitting and before routing.
/// Existing unrelated overlaps do not invalidate an incremental edit, but a
/// generated/moved part must fit with its clearance and may not hide in another
/// component or the page title block. An impossible fit is reported, not scaled.
pub fn generated_layout_is_clear(
    symbols: &[Sym],
    movable_refs: &HashSet<String>,
    sheet: Rect,
    keepouts: &[Rect],
) -> bool {
    let usable = sheet.shrink(GRID_PX * 2.0);
    symbols.iter().enumerate().all(|(index, symbol)| {
        if !movable_refs.contains(&symbol.ref_des) {
            return true;
        }
        let rect = envelope(symbol, symbol.pos);
        usable.contains_rect(rect)
            && !keepouts.iter().any(|keepout| rect.intersects(*keepout))
            && !symbols.iter().enumerate().any(|(other_index, other)| {
                other_index != index && rect.intersects(envelope(other, other.pos))
            })
    })
}

fn fit_envelope_in_rect(sym: &Sym, center: Pos2, bounds: Rect) -> Pos2 {
    let env = envelope(sym, center);
    let min_x = ((bounds.left() + env.width() * 0.5) / GRID_PX).ceil() * GRID_PX;
    let max_x = ((bounds.right() - env.width() * 0.5) / GRID_PX).floor() * GRID_PX;
    let min_y = ((bounds.top() + env.height() * 0.5) / GRID_PX).ceil() * GRID_PX;
    let max_y = ((bounds.bottom() - env.height() * 0.5) / GRID_PX).floor() * GRID_PX;
    let snapped = snap_world_pos(center);
    // When the symbol's envelope is wider/taller than `bounds` (a keepout- or
    // title-block-carved rect can be smaller than a big symbol's envelope),
    // min_x/min_y end up past max_x/max_y and `.clamp()` panics on
    // `min > max`. Clamping into the min/max-normalized range instead of the
    // raw (possibly inverted) one degrades to "nearest edge" rather than
    // crashing — there is no position that fits, so pin to the closest one.
    pos2(
        snapped.x.clamp(min_x.min(max_x), min_x.max(max_x)),
        snapped.y.clamp(min_y.min(max_y), min_y.max(max_y)),
    )
}

/// Phase 1–4 of the layered pipeline over the non-satellite symbols.
fn layout_core_nodes(
    symbols: &[Sym],
    nets: &[NetPlan],
    core_nodes: &[usize],
) -> Vec<(usize, Pos2)> {
    let star = StarGraph::build(symbols, nets, core_nodes);
    let mut out: Vec<(usize, Pos2)> = Vec::new();
    let mut next_component_top = 0.0_f32;

    for component in star.components() {
        let layers = star.layer_assignment(symbols, &component);
        let layers = order_layers(symbols, &star, layers);
        let placed = assign_coordinates(symbols, &star, &layers);
        if placed.is_empty() {
            continue;
        }
        let mut bounds = Rect::NOTHING;
        for (idx, pos) in &placed {
            bounds = bounds.union(envelope(&symbols[*idx], *pos));
        }
        let shift = next_component_top - bounds.min.y;
        for (idx, pos) in placed {
            out.push((idx, pos2(pos.x, pos.y + shift)));
        }
        next_component_top += bounds.height() + GRID_PX * GRAPH_COMPONENT_GAP_GRIDS;
    }
    out
}

/// Star-expanded bipartite graph: symbol nodes `0..symbol_count`, net nodes
/// `symbol_count..symbol_count + net_count`.
struct StarGraph {
    /// Node id -> adjacency, over the *node* index space.
    adjacency: Vec<BTreeSet<usize>>,
    /// Node id -> symbol index, when the node is a symbol.
    symbol_of_node: Vec<Option<usize>>,
}

impl StarGraph {
    fn build(symbols: &[Sym], nets: &[NetPlan], core_nodes: &[usize]) -> Self {
        let by_ref = index_by_refdes(symbols);
        let core: BTreeSet<usize> = core_nodes.iter().copied().collect();
        // Node ids: one per core symbol (in core_nodes order), then one per
        // signal net that joins ≥2 distinct core symbols.
        let mut node_of_symbol: BTreeMap<usize, usize> = BTreeMap::new();
        let mut symbol_of_node: Vec<Option<usize>> = Vec::new();
        let mut symbol_nodes = Vec::new();
        let mut ordered: Vec<usize> = core_nodes.to_vec();
        ordered.sort_by(|a, b| symbols[*a].ref_des.cmp(&symbols[*b].ref_des));
        for idx in ordered {
            node_of_symbol.insert(idx, symbol_of_node.len());
            symbol_nodes.push(symbol_of_node.len());
            symbol_of_node.push(Some(idx));
        }

        // Each net's membership restricted to the core symbols, computed once:
        // both passes below need it, and the rescue pass ranks nets by it.
        let members_of_net: Vec<BTreeSet<usize>> = nets
            .iter()
            .map(|net| {
                let mut members: BTreeSet<usize> = BTreeSet::new();
                for (ref_des, _) in &net.pins {
                    if let Some(idx) = by_ref.get(ref_des.as_str()).copied() {
                        if core.contains(&idx) {
                            members.insert(idx);
                        }
                    }
                }
                members
            })
            .collect();

        let mut adjacency: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); symbol_of_node.len()];
        // Pass 1 — Weave's rule: rails and ground never enter the layering
        // graph. This is the whole graph for any design that has signal nets.
        for (net_idx, net) in nets.iter().enumerate() {
            if net.role().is_power() {
                continue;
            }
            if members_of_net[net_idx].len() < 2 {
                continue;
            }
            attach_net_node(
                &mut symbol_of_node,
                &mut adjacency,
                &node_of_symbol,
                &members_of_net[net_idx],
            );
        }

        Self::rescue_isolated_symbols(
            nets,
            &members_of_net,
            &node_of_symbol,
            &symbol_nodes,
            &mut symbol_of_node,
            &mut adjacency,
        );

        Self {
            adjacency,
            symbol_of_node,
        }
    }

    /// Admit the *fewest, smallest* power nets that give every core symbol an
    /// edge (tokito#647).
    ///
    /// Excluding rails is right whenever there is signal structure to protect,
    /// and wrong when the rails *are* the circuit. A regulator stage, a USB
    /// adapter, any board whose netlist is `+5V` / `GND` / `+3V3` has no signal
    /// nets at all: pass 1 produces zero edges, every symbol becomes its own
    /// connected component, and [`layout_core_nodes`] stacks those components
    /// vertically at x = 0 in refdes order. That is the shipped #647 drawing —
    /// J1 at (0, -1000), J2 at (0, -240), U1 at (0, 680), with the header 1727
    /// units from the regulator, far past `RAIL_CLUSTER_GRIDS`, so the wiring
    /// pass gave each pin a lone power flag instead of a wire.
    ///
    /// The trigger is **symbol isolation, not edge count**. A core symbol with
    /// no edge has no structural anchor whatsoever and can only be stacked; a
    /// symbol that is merely in a *small* component is in a component the
    /// layered pass drew on purpose, and two genuinely disjoint signal blocks
    /// stacking vertically is the intended output, not a bug. Keying on
    /// isolation therefore repairs exactly the degenerate case — one signal net
    /// among eight rails leaves seven isolated symbols and is repaired too —
    /// while leaving every signal-rich design byte-identical, which is what
    /// keeps the USB-PD goldens green.
    ///
    /// The repair is minimal and rail-aware. Candidates are ranked by **core
    /// fan-out ascending**, and admitted only while some symbol is still
    /// isolated. That is what preserves the reason the exclusion exists: a
    /// global GND touching every symbol is the *last* net considered, and in
    /// practice never reached — on the #647 stage `+3V3` (2 symbols) and `+5V`
    /// (2 symbols) connect J1—U1—J2 into one chain, and the 7-pin GND is never
    /// admitted, so it cannot flatten the layering into a star. A net wide
    /// enough to be a star only enters when it is the only thing standing
    /// between a symbol and the vertical stack, and a 3-layer star beats an
    /// n-component column every time.
    fn rescue_isolated_symbols(
        nets: &[NetPlan],
        members_of_net: &[BTreeSet<usize>],
        node_of_symbol: &BTreeMap<usize, usize>,
        symbol_nodes: &[usize],
        symbol_of_node: &mut Vec<Option<usize>>,
        adjacency: &mut Vec<BTreeSet<usize>>,
    ) {
        let mut isolated: BTreeSet<usize> = symbol_nodes
            .iter()
            .filter(|node| adjacency[**node].is_empty())
            .filter_map(|node| symbol_of_node[*node])
            .collect();
        if isolated.is_empty() {
            return;
        }

        let mut candidates: Vec<usize> = (0..nets.len())
            .filter(|idx| nets[*idx].role().is_power() && members_of_net[*idx].len() >= 2)
            .collect();
        // Smallest fan-out first; name then index so the choice is a pure
        // function of the batch, never of net order in the plan.
        candidates.sort_by(|a, b| {
            members_of_net[*a]
                .len()
                .cmp(&members_of_net[*b].len())
                .then_with(|| nets[*a].name.cmp(&nets[*b].name))
                .then_with(|| a.cmp(b))
        });

        for net_idx in candidates {
            if isolated.is_empty() {
                break;
            }
            // Only nets that actually rescue something; a rail joining two
            // already-anchored symbols would add edges without earning them.
            if !members_of_net[net_idx]
                .iter()
                .any(|member| isolated.contains(member))
            {
                continue;
            }
            attach_net_node(
                symbol_of_node,
                adjacency,
                node_of_symbol,
                &members_of_net[net_idx],
            );
            for member in &members_of_net[net_idx] {
                isolated.remove(member);
            }
        }
    }

    fn is_symbol(&self, node: usize) -> bool {
        self.symbol_of_node[node].is_some()
    }

    /// Connected components over the star graph, each returned as its node set
    /// sorted ascending. Components are ordered by their lowest node id, which
    /// is refdes-sorted, so the vertical stacking of disjoint circuits is
    /// deterministic.
    fn components(&self) -> Vec<Vec<usize>> {
        let mut seen = vec![false; self.adjacency.len()];
        let mut out = Vec::new();
        for start in 0..self.adjacency.len() {
            if seen[start] {
                continue;
            }
            seen[start] = true;
            let mut queue = VecDeque::from([start]);
            let mut component = Vec::new();
            while let Some(node) = queue.pop_front() {
                component.push(node);
                for next in &self.adjacency[node] {
                    if !seen[*next] {
                        seen[*next] = true;
                        queue.push_back(*next);
                    }
                }
            }
            component.sort_unstable();
            out.push(component);
        }
        out.retain(|component| component.iter().any(|node| self.is_symbol(*node)));
        out
    }

    /// Phase 2, longest-path layering from a deterministically chosen root.
    ///
    /// The graph is undirected, so it is oriented first (Zink et al. 2022).
    /// Root rule, in order: **highest eccentricity**, then most pins, then
    /// highest degree, then lowest refdes.
    ///
    /// Rooting at a peripheral vertex is the textbook orientation for an
    /// undirected graph — it lays the graph's longest path along the layer
    /// axis, which for a schematic is left-to-right signal flow. Pin count is
    /// the tiebreak *among* peripheral vertices, and that is what still sends
    /// the connector/IC to the left on a hub-shaped drawing like the USB-PD
    /// golden, where every candidate is equally peripheral.
    ///
    /// These two keys used to be the other way round, which was correct for a
    /// hub and wrong for a chain: on the tokito#647 regulator stage the
    /// highest-pin part (U1, 3 pins) is the *middle* of J1—U1—J2, so rooting
    /// there put both headers in one column on the regulator's output side —
    /// the input header on the wrong side of the part, 1456 units from the pin
    /// it feeds. Rooting at an end lays the stage out as J1 → U1 → J2. The
    /// previous ordering's own doc comment already wanted this ("a series
    /// string lays out left-to-right instead of fanning out from its middle");
    /// it just could not reach it, because pin count decided first and a chain
    /// rarely ties on it.
    fn layer_assignment(&self, symbols: &[Sym], component: &[usize]) -> Vec<Vec<usize>> {
        let root = component
            .iter()
            .copied()
            .filter(|node| self.is_symbol(*node))
            .max_by(|a, b| {
                let sa = &symbols[self.symbol_of_node[*a].expect("symbol node")];
                let sb = &symbols[self.symbol_of_node[*b].expect("symbol node")];
                self.eccentricity(*a)
                    .cmp(&self.eccentricity(*b))
                    .then_with(|| sa.pins.len().cmp(&sb.pins.len()))
                    .then_with(|| self.adjacency[*a].len().cmp(&self.adjacency[*b].len()))
                    .then_with(|| sb.ref_des.cmp(&sa.ref_des))
            });
        let Some(root) = root else {
            return Vec::new();
        };

        let distance = self.bfs_distances(root);

        let mut layers: Vec<Vec<usize>> = Vec::new();
        for node in component {
            let layer = distance.get(node).copied().unwrap_or(0);
            if layers.len() <= layer {
                layers.resize_with(layer + 1, Vec::new);
            }
            layers[layer].push(*node);
        }
        for layer in &mut layers {
            layer.sort_by(|a, b| {
                node_sort_key(symbols, self, *a).cmp(&node_sort_key(symbols, self, *b))
            });
        }
        layers.retain(|layer| !layer.is_empty());
        layers
    }

    fn bfs_distances(&self, root: usize) -> BTreeMap<usize, usize> {
        let mut distance: BTreeMap<usize, usize> = BTreeMap::from([(root, 0)]);
        let mut queue = VecDeque::from([root]);
        while let Some(node) = queue.pop_front() {
            let next_distance = distance[&node] + 1;
            for next in &self.adjacency[node] {
                if !distance.contains_key(next) {
                    distance.insert(*next, next_distance);
                    queue.push_back(*next);
                }
            }
        }
        distance
    }

    fn eccentricity(&self, root: usize) -> usize {
        self.bfs_distances(root)
            .values()
            .copied()
            .max()
            .unwrap_or(0)
    }
}

/// Push one star-expansion net node joining `members`, wiring it both ways.
fn attach_net_node(
    symbol_of_node: &mut Vec<Option<usize>>,
    adjacency: &mut Vec<BTreeSet<usize>>,
    node_of_symbol: &BTreeMap<usize, usize>,
    members: &BTreeSet<usize>,
) {
    let net_node = symbol_of_node.len();
    symbol_of_node.push(None);
    adjacency.push(BTreeSet::new());
    for member in members {
        let sym_node = node_of_symbol[member];
        adjacency[net_node].insert(sym_node);
        adjacency[sym_node].insert(net_node);
    }
}

fn node_sort_key(symbols: &[Sym], star: &StarGraph, node: usize) -> (u8, String, usize) {
    match star.symbol_of_node[node] {
        Some(idx) => (0, symbols[idx].ref_des.clone(), node),
        None => (1, String::new(), node),
    }
}

/// Phase 3: crossing minimisation — median heuristic (Eades & Wormald 1994)
/// with alternating down/up sweeps and a `transpose` post-pass, keeping the
/// ordering with the fewest measured crossings. Every tie is broken on the
/// stable node sort key, never on iteration order.
fn order_layers(symbols: &[Sym], star: &StarGraph, layers: Vec<Vec<usize>>) -> Vec<Vec<usize>> {
    if layers.len() < 2 {
        return layers;
    }
    let mut current = layers;
    let mut best = current.clone();
    let mut best_crossings = total_crossings(star, &best);

    for sweep in 0..MAX_ORDERING_SWEEPS {
        if sweep % 2 == 0 {
            for layer_idx in 1..current.len() {
                let fixed = current[layer_idx - 1].clone();
                order_layer_by_median(symbols, star, &fixed, &mut current[layer_idx]);
            }
        } else {
            for layer_idx in (0..current.len() - 1).rev() {
                let fixed = current[layer_idx + 1].clone();
                order_layer_by_median(symbols, star, &fixed, &mut current[layer_idx]);
            }
        }
        transpose(star, &mut current);
        let crossings = total_crossings(star, &current);
        if crossings < best_crossings {
            best_crossings = crossings;
            best = current.clone();
        }
        if best_crossings == 0 {
            break;
        }
    }
    best
}

fn order_layer_by_median(symbols: &[Sym], star: &StarGraph, fixed: &[usize], layer: &mut [usize]) {
    let position: BTreeMap<usize, usize> = fixed
        .iter()
        .enumerate()
        .map(|(pos, node)| (*node, pos))
        .collect();
    let mut keyed: Vec<(f32, (u8, String, usize), usize)> = layer
        .iter()
        .enumerate()
        .map(|(current_pos, node)| {
            let mut neighbours: Vec<usize> = star.adjacency[*node]
                .iter()
                .filter_map(|n| position.get(n).copied())
                .collect();
            neighbours.sort_unstable();
            let key = if neighbours.is_empty() {
                // Fixed point: a node with no neighbour in the reference layer
                // keeps its place (standard Sugiyama treatment).
                current_pos as f32
            } else {
                let mid = neighbours.len() / 2;
                if neighbours.len() % 2 == 1 {
                    neighbours[mid] as f32
                } else {
                    (neighbours[mid - 1] + neighbours[mid]) as f32 * 0.5
                }
            };
            (key, node_sort_key(symbols, star, *node), *node)
        })
        .collect();
    keyed.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    for (slot, (_, _, node)) in keyed.into_iter().enumerate() {
        layer[slot] = node;
    }
}

/// Greedy adjacent-swap pass (`dot`'s `transpose`). Only accepts a strict
/// improvement, so it is idempotent and order-independent.
fn transpose(star: &StarGraph, layers: &mut [Vec<usize>]) {
    let mut improved = true;
    let mut guard = 0;
    while improved && guard < 16 {
        improved = false;
        guard += 1;
        for layer_idx in 0..layers.len() {
            for slot in 0..layers[layer_idx].len().saturating_sub(1) {
                let before = local_crossings(star, layers, layer_idx);
                layers[layer_idx].swap(slot, slot + 1);
                let after = local_crossings(star, layers, layer_idx);
                if after < before {
                    improved = true;
                } else {
                    layers[layer_idx].swap(slot, slot + 1);
                }
            }
        }
    }
}

fn local_crossings(star: &StarGraph, layers: &[Vec<usize>], layer_idx: usize) -> usize {
    let mut total = 0;
    if layer_idx > 0 {
        total += crossings_between(star, &layers[layer_idx - 1], &layers[layer_idx]);
    }
    if layer_idx + 1 < layers.len() {
        total += crossings_between(star, &layers[layer_idx], &layers[layer_idx + 1]);
    }
    total
}

fn total_crossings(star: &StarGraph, layers: &[Vec<usize>]) -> usize {
    let mut total = 0;
    for window in layers.windows(2) {
        total += crossings_between(star, &window[0], &window[1]);
    }
    total
}

fn crossings_between(star: &StarGraph, upper: &[usize], lower: &[usize]) -> usize {
    let lower_pos: BTreeMap<usize, usize> = lower
        .iter()
        .enumerate()
        .map(|(pos, node)| (*node, pos))
        .collect();
    let mut edges: Vec<(usize, usize)> = Vec::new();
    for (upper_pos, node) in upper.iter().enumerate() {
        for neighbour in &star.adjacency[*node] {
            if let Some(pos) = lower_pos.get(neighbour) {
                edges.push((upper_pos, *pos));
            }
        }
    }
    let mut crossings = 0;
    for i in 0..edges.len() {
        for j in (i + 1)..edges.len() {
            let (a_up, a_low) = edges[i];
            let (b_up, b_low) = edges[j];
            if (a_up < b_up && a_low > b_low) || (a_up > b_up && a_low < b_low) {
                crossings += 1;
            }
        }
    }
    crossings
}

/// Phase 4: coordinate assignment, priority/median method.
///
/// Layer x is cumulative measured half-widths plus a column gap; net-node
/// layers have zero width and contribute the routing channel between two
/// symbol columns. Layer y starts as an in-order stack and is then pulled
/// toward the median of each node's already-placed neighbours, subject to
/// non-overlap.
fn assign_coordinates(
    symbols: &[Sym],
    star: &StarGraph,
    layers: &[Vec<usize>],
) -> Vec<(usize, Pos2)> {
    if layers.is_empty() {
        return Vec::new();
    }
    let half_extents: Vec<Vec<(f32, f32)>> = layers
        .iter()
        .map(|layer| {
            layer
                .iter()
                .map(|node| match star.symbol_of_node[*node] {
                    Some(idx) => symbol_layout_half_extents(&symbols[idx]),
                    None => (0.0, GRID_PX * 0.5),
                })
                .collect()
        })
        .collect();

    let layer_half_w: Vec<f32> = half_extents
        .iter()
        .map(|layer| layer.iter().map(|(hx, _)| *hx).fold(0.0_f32, f32::max))
        .collect();
    let mut layer_x = vec![0.0_f32; layers.len()];
    for i in 1..layers.len() {
        layer_x[i] = layer_x[i - 1]
            + layer_half_w[i - 1]
            + layer_half_w[i]
            + GRID_PX * GRAPH_COLUMN_GAP_GRIDS;
    }

    // Initial stack, centred on 0 per layer.
    let mut y: Vec<Vec<f32>> = Vec::with_capacity(layers.len());
    for halves in &half_extents {
        let total: f32 = halves.iter().map(|(_, hy)| hy * 2.0).sum::<f32>()
            + GRID_PX * GRAPH_ROW_GAP_GRIDS * halves.len().saturating_sub(1) as f32;
        let mut cursor = -total * 0.5;
        let mut column = Vec::with_capacity(halves.len());
        for (_, hy) in halves {
            cursor += hy;
            column.push(cursor);
            cursor += hy + GRID_PX * GRAPH_ROW_GAP_GRIDS;
        }
        y.push(column);
    }

    for pass in 0..COORD_REFINE_PASSES {
        let order: Vec<usize> = if pass % 2 == 0 {
            (1..layers.len()).collect()
        } else {
            (0..layers.len().saturating_sub(1)).rev().collect()
        };
        let reference_delta: isize = if pass % 2 == 0 { -1 } else { 1 };
        for layer_idx in order {
            let reference = (layer_idx as isize + reference_delta) as usize;
            let reference_pos: BTreeMap<usize, f32> = layers[reference]
                .iter()
                .enumerate()
                .map(|(slot, node)| (*node, y[reference][slot]))
                .collect();
            let desired: Vec<f32> = layers[layer_idx]
                .iter()
                .enumerate()
                .map(|(slot, node)| {
                    let mut neighbours: Vec<f32> = star.adjacency[*node]
                        .iter()
                        .filter_map(|n| reference_pos.get(n).copied())
                        .collect();
                    if neighbours.is_empty() {
                        return y[layer_idx][slot];
                    }
                    neighbours.sort_by(f32::total_cmp);
                    let mid = neighbours.len() / 2;
                    if neighbours.len() % 2 == 1 {
                        neighbours[mid]
                    } else {
                        (neighbours[mid - 1] + neighbours[mid]) * 0.5
                    }
                })
                .collect();
            y[layer_idx] = compact(&desired, &half_extents[layer_idx]);
        }
    }

    let mut out = Vec::new();
    for (layer_idx, layer) in layers.iter().enumerate() {
        for (slot, node) in layer.iter().enumerate() {
            if let Some(idx) = star.symbol_of_node[*node] {
                out.push((idx, pos2(layer_x[layer_idx], y[layer_idx][slot])));
            }
        }
    }
    out.sort_by_key(|(idx, _)| *idx);
    out
}

/// Pull a layer's nodes toward `desired` while keeping the layer's fixed order
/// and its minimum separations. Downward sweep then upward sweep — the classic
/// priority-method compaction.
fn compact(desired: &[f32], halves: &[(f32, f32)]) -> Vec<f32> {
    let gap = GRID_PX * GRAPH_ROW_GAP_GRIDS;
    let mut out = desired.to_vec();
    for i in 1..out.len() {
        let floor = out[i - 1] + halves[i - 1].1 + gap + halves[i].1;
        if out[i] < floor {
            out[i] = floor;
        }
    }
    for i in (0..out.len().saturating_sub(1)).rev() {
        let ceiling = out[i + 1] - halves[i + 1].1 - gap - halves[i].1;
        if out[i] > ceiling {
            out[i] = ceiling;
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Satellite attachment
// ---------------------------------------------------------------------------

/// Place each passive beside the host pin it binds to: rotated so its own pin
/// axis is parallel to that pin's exit direction, near pin facing the host,
/// far pin (the rail side) pointing away.
///
/// Satellites hanging off the *same side* of one host share a column and are
/// compacted along it with measured envelopes — the same non-overlap sweep the
/// layered pass uses for a layer. Per-pin stacking is not enough: a connector's
/// pins are one or two grids apart while a passive plus its field text is
/// several grids tall, so satellites on adjacent pins would overlap, and the
/// group relax cannot pull them apart because host and satellites are one rigid
/// group by construction.
fn attach_satellites(symbols: &mut [Sym], bindings: &[SatelliteBinding]) -> bool {
    let mut moved = false;
    // (host, exit direction) -> the bindings sharing that side.
    let mut sides: BTreeMap<(usize, i32, i32), Vec<usize>> = BTreeMap::new();
    for (index, binding) in bindings.iter().enumerate() {
        let host = &symbols[binding.host];
        let exit = cardinal(symbol_pin_world(host, &binding.host_pin) - host.pos);
        sides
            .entry((binding.host, exit.x as i32, exit.y as i32))
            .or_default()
            .push(index);
    }

    for ((host_index, exit_x, exit_y), members) in sides {
        let exit = vec2(exit_x as f32, exit_y as f32);
        let perpendicular = vec2(-exit.y, exit.x);
        let host = &symbols[host_index];
        let host_envelope = envelope(host, host.pos);
        let horizontal = exit.x.abs() > exit.y.abs();

        // Rotate first: every measurement below depends on the final
        // orientation.
        for index in &members {
            let binding = &bindings[*index];
            let rotation = satellite_rotation(&symbols[binding.satellite], binding, exit);
            symbols[binding.satellite].rotation_deg = rotation;
        }

        // Desired perpendicular coordinate is the host pin's own, so a lone
        // satellite lines up exactly with its pin.
        let mut ordered: Vec<(usize, f32, f32, f32)> = members
            .iter()
            .map(|index| {
                let binding = &bindings[*index];
                let host = &symbols[binding.host];
                let pin = symbol_pin_world(host, &binding.host_pin);
                let sat_envelope = envelope(&symbols[binding.satellite], Pos2::ZERO);
                let (along_half, perp_half) = if horizontal {
                    (sat_envelope.width() * 0.5, sat_envelope.height() * 0.5)
                } else {
                    (sat_envelope.height() * 0.5, sat_envelope.width() * 0.5)
                };
                let reach = if horizontal {
                    (host_envelope.width() * 0.5 - (pin.x - host.pos.x).abs()).max(0.0)
                } else {
                    (host_envelope.height() * 0.5 - (pin.y - host.pos.y).abs()).max(0.0)
                };
                let along =
                    pin.to_vec2().dot(exit) + reach + along_half + GRID_PX * SATELLITE_GAP_GRIDS;
                (*index, pin.to_vec2().dot(perpendicular), perp_half, along)
            })
            .collect();
        ordered.sort_by(|a, b| {
            a.1.total_cmp(&b.1).then_with(|| {
                symbols[bindings[a.0].satellite]
                    .ref_des
                    .cmp(&symbols[bindings[b.0].satellite].ref_des)
            })
        });

        // One shared column for the side, then a non-overlap sweep along it.
        let column = ordered
            .iter()
            .map(|(_, _, _, along)| *along)
            .fold(f32::MIN, f32::max);
        let mut cursor = f32::MIN;
        for (index, desired_perp, perp_half, _) in ordered {
            let binding = &bindings[index];
            let perp = if cursor == f32::MIN {
                desired_perp
            } else {
                desired_perp.max(cursor + perp_half)
            };
            cursor = perp + perp_half + GRID_PX * MIN_CLEARANCE_GRIDS;

            let sat = &mut symbols[binding.satellite];
            let before = (sat.pos, sat.rotation_deg);
            sat.pos = snap_world_pos(Pos2::ZERO + exit * column + perpendicular * perp);

            // The near pin MUST face the host. Getting this backwards is not a
            // cosmetic flaw: the arm from the host pin then has to travel past
            // — i.e. straight through — the satellite's other pin, which sits
            // on a different net, and the two nets short at the v2→core
            // boundary.
            let host_pin = symbol_pin_world(&symbols[binding.host], &binding.host_pin);
            let sat = &symbols[binding.satellite];
            let near = symbol_pin_world(sat, &binding.near_pin);
            let far = symbol_pin_world(sat, &binding.far_pin);
            if near.distance(host_pin) > far.distance(host_pin) {
                let sat = &mut symbols[binding.satellite];
                sat.rotation_deg = (sat.rotation_deg + 180.0).rem_euclid(360.0);
            }
            let sat = &symbols[binding.satellite];
            if before.0.distance(sat.pos) > 0.5 || (before.1 - sat.rotation_deg).abs() > 0.5 {
                moved = true;
            }
        }
    }
    moved
}

/// 90°-step rotation that puts the satellite's own pin axis along `exit`.
fn satellite_rotation(sym: &Sym, binding: &SatelliteBinding, exit: Vec2) -> f32 {
    let axis = satellite_axis(sym, binding);
    let horizontal_exit = exit.x.abs() > exit.y.abs();
    let horizontal_axis = axis.x.abs() > axis.y.abs();
    if horizontal_exit == horizontal_axis {
        sym.rotation_deg.rem_euclid(360.0)
    } else {
        (sym.rotation_deg + 90.0).rem_euclid(360.0)
    }
}

/// World-space direction from the satellite's near pin to its far pin.
///
/// Looked up **by pin name** through `symbol_pin_local_offset` — not by
/// `pin_layout[0]`/`[1]` — so it agrees with where the pins are actually
/// painted and snapped. That routes through `canvas::effective_pin_layout`,
/// which substitutes the safe placeholder spread for an empty or corrupt
/// layout (tokito#551); reading the raw layout positionally would put the
/// satellite on an axis nothing else in the editor agrees with, and for a
/// corrupt symbol both offsets can be the same point.
fn satellite_axis(sym: &Sym, binding: &SatelliteBinding) -> Vec2 {
    // Either pin can be unknown (tokito#667: `symbol_pin_local_offset` no
    // longer substitutes a shared fallback offset for a missing pin) — fall
    // back to the same default vertical axis used below for the
    // zero-length-axis case, since there's no real geometry to measure a
    // direction from.
    let (Some(near), Some(far)) = (
        crate::layout::canvas::symbol_pin_local_offset(sym, &binding.near_pin),
        crate::layout::canvas::symbol_pin_local_offset(sym, &binding.far_pin),
    ) else {
        return vec2(0.0, 1.0);
    };
    let axis = sym_offset_to_world(far - near, sym.rotation_deg, sym.mirror);
    if axis.length_sq() < 1e-6 {
        vec2(0.0, 1.0)
    } else {
        axis
    }
}

fn cardinal(v: Vec2) -> Vec2 {
    if v.x.abs() >= v.y.abs() {
        vec2(if v.x < 0.0 { -1.0 } else { 1.0 }, 0.0)
    } else {
        vec2(0.0, if v.y < 0.0 { -1.0 } else { 1.0 })
    }
}

// ---------------------------------------------------------------------------
// Measurement helpers
// ---------------------------------------------------------------------------

/// Above this pin count, a symbol starts needing more placement clearance
/// than [`MIN_CLEARANCE_GRIDS`] gives every part — see [`envelope`].
const DENSE_PIN_COUNT_THRESHOLD: usize = 8;
/// One extra clearance grid per this many pins past the threshold.
const DENSE_PINS_PER_EXTRA_GRID: f32 = 4.0;
/// Hard ceiling on the density bonus, so a pathological pin count (an
/// FPGA-class part) can't blow the placement pass's spacing out to
/// something that no longer fits on the page.
const MAX_DENSE_CLEARANCE_GRIDS: f32 = 12.0;

/// Extra placement clearance for a symbol with many pins, on top of
/// [`MIN_CLEARANCE_GRIDS`].
///
/// Board: `envelope`'s clearance used to be the same flat 2 grids for
/// every symbol regardless of pin count — a 48-pin STM32 got exactly the
/// same placement spacing from its neighbors as a 2-pin resistor. The
/// router needs room for every one of a dense part's wires to fan out
/// without crossing a neighbor's body or copper; a fixed margin sized for
/// a passive gives it none, and the router correctly refuses rather than
/// draw something wrong — one manually-tested design refused 64 of a
/// single STM32's connections this way, with the app's own toast telling
/// the user to "move the parts apart and re-apply" by hand. This is that
/// move, done automatically at placement time instead.
///
/// The formula is a proxy, not a real per-edge lane count (which would
/// need which side each pin's fan-out actually exits from): one extra
/// clearance grid per [`DENSE_PINS_PER_EXTRA_GRID`] pins past
/// [`DENSE_PIN_COUNT_THRESHOLD`], capped at [`MAX_DENSE_CLEARANCE_GRIDS`].
/// A 2-pin passive or a small connector is untouched; a 48-pin MCU gets
/// (48-8)/4 = 10 extra grids (capped at 12) — comfortably more room than
/// the flat 2 grids that produced 64 refusals.
fn density_clearance_bonus_grids(pin_count: usize) -> f32 {
    if pin_count <= DENSE_PIN_COUNT_THRESHOLD {
        return 0.0;
    }
    let extra = (pin_count - DENSE_PIN_COUNT_THRESHOLD) as f32 / DENSE_PINS_PER_EXTRA_GRID;
    extra.ceil().min(MAX_DENSE_CLEARANCE_GRIDS)
}

pub fn envelope(sym: &Sym, center: Pos2) -> Rect {
    let (hx, hy) = symbol_layout_half_extents(sym);
    let clearance_grids = MIN_CLEARANCE_GRIDS + density_clearance_bonus_grids(sym.pins.len());
    let clearance = GRID_PX * clearance_grids;
    Rect::from_center_size(center, vec2((hx * 2.0) + clearance, (hy * 2.0) + clearance))
}

/// The symbol's drawn body (pins included, no field text, no layout
/// clearance). This is the rect a net label must not land on — the full
/// [`envelope`] is a *placement* clearance and is far too greedy to use as a
/// label obstacle, since every pin sits inside it by construction.
pub fn body_rect(sym: &Sym) -> Rect {
    let (hx, hy) = oriented_body_half_extents(sym);
    Rect::from_center_size(sym.pos, vec2(hx * 2.0, hy * 2.0))
}

/// The band of `RefDes · Value` text painted just OUTSIDE the body, or `None`
/// when the symbol has no field text to draw.
///
/// [`body_rect`]'s own doc says it is "pins included, **no field text**", and
/// for a body that is right — but a net label placed only against `body_rect`
/// is free to land squarely on `C3 · 100n`, which is exactly the overprinting
/// the 2026-09-04 USB-PD screenshot shows (tokito#667 Phase 4). The band is
/// its own rect rather than being folded into `body_rect` because `body_rect`
/// is also the *hit* and *routing* body; and it is not [`envelope`], which is
/// a placement clearance so greedy that every pin sits inside it by
/// construction.
///
/// Geometry mirrors `native::base_symbols::paint_symbol_fields_lod` exactly:
/// the anchor is one field-height outside the **unrotated** body half-extent
/// (which is what `editor::render` hands the painter as `bounds_half`), pushed
/// through the symbol's orientation, and the galley is drawn `CENTER_BOTTOM`
/// there — axis-aligned in world space, because egui does not rotate text.
///
/// Width and height come from the same numbers
/// `symbol_layout_half_extents` sizes the layout with, so the label solver
/// and the placement pass cannot disagree about how big a field band is — with
/// the one deliberate difference that this reserves ONE line
/// (`FIELD_LINE_HEIGHTS`) rather than the two-line stack, because that is
/// what the LOD form paints. Like that function it uses the combined
/// `"RefDes · Value"` width unconditionally: when `value` is empty the painter
/// draws the shorter ref-only line, and over-reporting a little is the safe
/// direction for a collision bound.
///
/// Above `FIELD_LOD_ZOOM` the painter instead honours the library's own field
/// property positions, which this crate cannot see (`Sym` carries no
/// properties). Those are conventionally the same band, and the defect this
/// models happens at `request_zoom_fit()` — well inside the LOD path — so the
/// LOD line is the one modelled.
pub fn field_text_rect(sym: &Sym) -> Option<Rect> {
    if sym.ref_des.is_empty() && sym.value.is_empty() {
        return None;
    }
    let wpm = sch_world_per_mm();
    let field_h = SCH_FIELD_FONT_MM.max(0.9) * wpm;
    let combined_field = (sym.ref_des.chars().count() + sym.value.chars().count() + 3) as f32;
    let half_w = combined_field * field_h * MONO_FIELD_CHAR_WIDTH_EM * 0.5;
    // ONE line, not `symbol_layout_half_extents`'s two-line stack: the LOD
    // form composes `RefDes · Value` into a single galley. Reserving the stack
    // height here would block a grid and a half of empty drawing above every
    // symbol, and an obstacle that is too greedy pushes labels into worse
    // places just as surely as one that is too small lets them overprint.
    let line_h = field_h * FIELD_LINE_HEIGHTS;

    // `render.rs` passes the UNROTATED `symbol_hit_half_extents` as
    // `bounds_half`, then `paint_symbol_fields_lod` rotates the offset built
    // from it. Measuring the oriented extent here would put the band somewhere
    // the painter never draws it.
    let (_, unrotated_hy) = symbol_hit_half_extents(sym);
    let baseline = sym.pos
        + sym_offset_to_world(
            vec2(0.0, -(unrotated_hy + field_h)),
            sym.rotation_deg,
            sym.mirror,
        );
    Some(Rect::from_min_max(
        pos2(baseline.x - half_w, baseline.y - line_h),
        pos2(baseline.x + half_w, baseline.y),
    ))
}

/// Body half-extents with the symbol's own rotation/mirror applied.
///
/// This is `canvas::symbol_hit_half_extents` plus the orientation transform:
/// that function measures the *unrotated* layout, so a satellite rotated 90°
/// would be measured on the wrong axis and its envelope would be wrong in both
/// directions. It reads the same `canvas::effective_pin_layout` painting and
/// wire-snap use (tokito#551), so placement can never size a symbol from a
/// corrupt layout that every other consumer has already replaced with the safe
/// placeholder spread.
pub(crate) fn oriented_body_half_extents(sym: &Sym) -> (f32, f32) {
    let layout = crate::layout::canvas::effective_pin_layout(sym);
    if layout.is_empty() {
        let (hx, hy) = symbol_hit_half_extents(sym);
        let mut bounds = vec2(0.0, 0.0);
        for corner in [vec2(hx, hy), vec2(-hx, hy), vec2(hx, -hy), vec2(-hx, -hy)] {
            let world = sym_offset_to_world(corner, sym.rotation_deg, sym.mirror);
            bounds.x = bounds.x.max(world.x.abs());
            bounds.y = bounds.y.max(world.y.abs());
        }
        return (bounds.x, bounds.y);
    }
    let mut hx = 16.0_f32;
    let mut hy = 16.0_f32;
    for (_, x, y) in layout {
        let world = sym_offset_to_world(vec2(x, y), sym.rotation_deg, sym.mirror);
        hx = hx.max(world.x.abs());
        hy = hy.max(world.y.abs());
    }
    (
        hx + crate::layout::canvas::SYMBOL_HIT_PAD,
        hy + crate::layout::canvas::SYMBOL_HIT_PAD,
    )
}

pub(crate) fn symbol_layout_half_extents(sym: &Sym) -> (f32, f32) {
    let (body_hx, body_hy) = oriented_body_half_extents(sym);
    let wpm = sch_world_per_mm();
    let field_h = SCH_FIELD_FONT_MM.max(0.9) * wpm;
    // At low zoom the fields render as a single "RefDes · Value" LOD line, which
    // is wider than either field alone — size the layout for that worst case so
    // labels don't collide when zoomed out (#160 Phase 4). The " · " separator
    // is ~3 chars.
    let combined_field = (sym.ref_des.chars().count() + sym.value.chars().count() + 3) as f32;
    let field_half_w = combined_field * field_h * MONO_FIELD_CHAR_WIDTH_EM * 0.5;
    let field_stack_h = field_h * FIELD_STACK_LINE_HEIGHTS;
    (body_hx.max(field_half_w), body_hy + field_stack_h)
}

fn separation_vector(a: Rect, b: Rect, a_ref: &str, b_ref: &str) -> Option<Vec2> {
    let overlap_x = a.max.x.min(b.max.x) - a.min.x.max(b.min.x);
    let overlap_y = a.max.y.min(b.max.y) - a.min.y.max(b.min.y);
    if overlap_x <= 0.0 || overlap_y <= 0.0 {
        return None;
    }

    let delta = b.center() - a.center();
    let sign_x = signed_axis(delta.x, a_ref, b_ref, true);
    let sign_y = signed_axis(delta.y, a_ref, b_ref, false);
    let extra = GRID_PX;
    if overlap_x <= overlap_y {
        Some(vec2(sign_x * (overlap_x + extra), 0.0))
    } else {
        Some(vec2(0.0, sign_y * (overlap_y + extra)))
    }
}

fn signed_axis(delta: f32, a_ref: &str, b_ref: &str, horizontal: bool) -> f32 {
    if delta.abs() > 0.5 {
        return delta.signum();
    }
    let key = format!("{a_ref}:{b_ref}:{horizontal}");
    if stable_hash(&key) & 1 == 0 {
        1.0
    } else {
        -1.0
    }
}

fn stable_hash(s: &str) -> u64 {
    let mut h = 0xcbf29ce484222325_u64;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn clamp_to_sheet(pos: Pos2) -> Pos2 {
    let bounds = sheet_bounds_world().shrink(GRID_PX * 2.0);
    pos2(
        pos.x.clamp(bounds.left(), bounds.right()),
        pos.y.clamp(bounds.top(), bounds.bottom()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::canvas::Sym;

    fn sym(ref_des: &str, x: f32, y: f32) -> Sym {
        Sym::new_placed(
            ref_des.to_string(),
            Some("Device:R".into()),
            "R".into(),
            pos2(x, y),
            vec!["1".into(), "2".into()],
            vec![("1".into(), 0.0, -120.0), ("2".into(), 0.0, 120.0)],
        )
    }

    /// Real crash found by manual testing: a symbol whose envelope is wider
    /// than the usable rect it's being fit into made `min_x > max_x` inside
    /// `fit_envelope_in_rect`, and `.clamp()` panics on an inverted range
    /// instead of returning a value. Reproduced with a tiny `bounds` rect
    /// (narrower than any real symbol's envelope) — must not panic.
    #[test]
    fn fit_envelope_in_rect_does_not_panic_when_envelope_exceeds_bounds() {
        let oversized = sym("R1", 0.0, 0.0);
        let tiny_bounds = Rect::from_center_size(Pos2::ZERO, vec2(1.0, 1.0));
        let result = fit_envelope_in_rect(&oversized, pos2(0.0, 0.0), tiny_bounds);
        assert!(result.x.is_finite() && result.y.is_finite());
    }

    fn sym_with_pin_count(ref_des: &str, pin_count: usize) -> Sym {
        let pins: Vec<String> = (1..=pin_count).map(|n| n.to_string()).collect();
        let layout: Vec<(String, f32, f32)> = pins
            .iter()
            .enumerate()
            .map(|(i, p)| (p.clone(), 0.0, i as f32 * GRID_PX))
            .collect();
        Sym::new_placed(
            ref_des.to_string(),
            Some("MCU:Generic".into()),
            "-".into(),
            Pos2::ZERO,
            pins,
            layout,
        )
    }

    #[test]
    fn asymmetric_multi_unit_assembly_keeps_satellites_outside_998() {
        // A complete seven-unit physical package, including a separate supply
        // unit. Geometry is intentionally asymmetric about the placement origin.
        let layout: Vec<(String, f32, f32)> = [
            ("1", -240., 0.),
            ("2", 240., 0.),
            ("3", 400., 0.),
            ("4", 880., 0.),
            ("5", 1040., 0.),
            ("6", 1520., 0.),
            ("8", 240., 960.),
            ("9", -240., 960.),
            ("10", 880., 960.),
            ("11", 400., 960.),
            ("12", 1520., 960.),
            ("13", 1040., 960.),
            ("7", 0., 2320.),
            ("14", 0., 1520.),
        ]
        .into_iter()
        .map(|(key, x, y)| (key.into(), x, y))
        .collect();
        let host = Sym::new_placed(
            "U7".into(),
            Some("Test:Assembly".into()),
            "Complete package".into(),
            Pos2::ZERO,
            layout.iter().map(|(key, _, _)| key.clone()).collect(),
            layout,
        );
        let template = vec![
            host,
            sym("C8", 0., 0.),
            sym("R9", 0., 0.),
            sym("C10", 0., 0.),
        ];
        let nets = vec![
            net("+5V", &[("U7", "14"), ("C8", "1")]),
            net("GND", &[("U7", "7"), ("C8", "2"), ("C10", "2")]),
            net("IN", &[("U7", "1"), ("R9", "1"), ("C10", "1")]),
            net("OUT", &[("U7", "2"), ("R9", "2")]),
        ];
        let sheet = sheet_bounds_world();
        let keepouts: Vec<_> = crate::layout::canvas::title_block_world_rect(sheet)
            .into_iter()
            .collect();
        for angle in [0., 90., 180., 270.] {
            for mirror in [
                crate::models::MirrorMode::None,
                crate::models::MirrorMode::X,
                crate::models::MirrorMode::Y,
            ] {
                let mut symbols = template.clone();
                symbols[0].rotation_deg = angle;
                symbols[0].mirror = mirror;
                arrange_generated_symbols(&mut symbols, &nets);
                constrain_generated_symbols(&mut symbols, None, sheet, &keepouts);
                let refs = symbols
                    .iter()
                    .map(|symbol| symbol.ref_des.clone())
                    .collect();
                assert!(
                    generated_layout_is_clear(&symbols, &refs, sheet, &keepouts),
                    "angle={angle} mirror={mirror:?}"
                );
                assert_eq!(symbols[0].rotation_deg, angle);
                assert_eq!(symbols[0].mirror, mirror);
                for (index, a) in symbols.iter().enumerate() {
                    for b in symbols.iter().skip(index + 1) {
                        assert!(
                            !body_rect(a).intersects(body_rect(b)),
                            "{} {:?} overlaps {} {:?}",
                            a.ref_des,
                            body_rect(a),
                            b.ref_des,
                            body_rect(b)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn constrained_repair_preserves_fixed_symbols_and_refuses_impossible_fit_998() {
        let fixed = sym("R1", 0., 0.);
        let mut symbols = vec![fixed.clone(), sym("C2", 0., 0.)];
        let movable = HashSet::from(["C2".to_string()]);
        let sheet = sheet_bounds_world();
        constrain_generated_symbols(&mut symbols, Some(&movable), sheet, &[]);
        assert_eq!(symbols[0].pos, fixed.pos);
        assert!(generated_layout_is_clear(&symbols, &movable, sheet, &[]));
        let tiny = Rect::from_center_size(Pos2::ZERO, vec2(20., 20.));
        constrain_generated_symbols(&mut symbols, Some(&movable), tiny, &[]);
        assert!(!generated_layout_is_clear(&symbols, &movable, tiny, &[]));
    }

    /// Board: a dense part's placement envelope used to carry the same
    /// flat clearance as a 2-pin resistor, leaving the router no room to
    /// fan out dozens of wires without crossing a neighbor — 64 refused
    /// connections on one manually-tested 48-pin MCU. A part at or below
    /// the density threshold must be unaffected (no regression for every
    /// existing small-part fixture); a part past it must get a strictly
    /// bigger envelope than the flat-clearance baseline.
    #[test]
    fn envelope_grows_with_pin_count_past_the_density_threshold() {
        let small = sym_with_pin_count("R1", 2);
        let flat_clearance = GRID_PX * MIN_CLEARANCE_GRIDS;
        let small_env = envelope(&small, Pos2::ZERO);
        let (small_hx, _) = symbol_layout_half_extents(&small);
        assert!(
            (small_env.width() - ((small_hx * 2.0) + flat_clearance)).abs() < 0.01,
            "a part at/below the density threshold must keep the flat clearance: {small_env:?}"
        );

        let dense = sym_with_pin_count("U1", 48);
        let dense_env = envelope(&dense, Pos2::ZERO);
        let (dense_hx, dense_hy) = symbol_layout_half_extents(&dense);
        let dense_flat_only = Rect::from_center_size(
            Pos2::ZERO,
            vec2(
                (dense_hx * 2.0) + flat_clearance,
                (dense_hy * 2.0) + flat_clearance,
            ),
        );
        assert!(
            dense_env.width() > dense_flat_only.width() + GRID_PX * 4.0,
            "a 48-pin part must get meaningfully more clearance than the flat baseline: \
             dense_env={dense_env:?} flat_only={dense_flat_only:?}"
        );
    }

    #[test]
    fn generated_symbol_envelopes_stay_inside_sheet_and_clear_title_block() {
        let sheet = sheet_bounds_world();
        let title = crate::layout::canvas::title_block_world_rect(sheet).expect("title block");
        let mut symbols = vec![sym("R1", sheet.right(), sheet.bottom())];
        assert!(constrain_generated_symbols(
            &mut symbols,
            None,
            sheet,
            &[title]
        ));
        let env = envelope(&symbols[0], symbols[0].pos);
        let usable = sheet.shrink(GRID_PX * 2.0);
        assert!(env.left() >= usable.left() && env.right() <= usable.right());
        assert!(env.top() >= usable.top() && env.bottom() <= usable.bottom());
        assert!(!env.intersects(title), "{env:?} intersects {title:?}");
        assert_eq!(symbols[0].pos, snap_world_pos(symbols[0].pos));
    }

    fn wide(ref_des: &str, pins: &[&str]) -> Sym {
        let layout: Vec<(String, f32, f32)> = pins
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let side = if i % 2 == 0 { -1.0 } else { 1.0 };
                ((*p).to_string(), side * 120.0, (i / 2) as f32 * 80.0 - 80.0)
            })
            .collect();
        Sym::new_placed(
            ref_des.to_string(),
            Some("Conn:X".into()),
            "X".into(),
            pos2(0.0, 0.0),
            pins.iter().map(|p| (*p).to_string()).collect(),
            layout,
        )
    }

    fn net(name: &str, pins: &[(&str, &str)]) -> NetPlan {
        NetPlan::new(
            name,
            pins.iter()
                .map(|(r, p)| ((*r).to_string(), (*p).to_string()))
                .collect(),
        )
    }

    fn no_overlaps(symbols: &[Sym]) {
        for i in 0..symbols.len() {
            for j in (i + 1)..symbols.len() {
                assert!(
                    !envelope(&symbols[i], symbols[i].pos)
                        .intersects(envelope(&symbols[j], symbols[j].pos)),
                    "{} still overlaps {}",
                    symbols[i].ref_des,
                    symbols[j].ref_des
                );
            }
        }
    }

    #[test]
    fn relax_spreads_overlapping_symbols_without_circuit_specific_rules() {
        let mut symbols = vec![
            sym("R1", 0.0, 0.0),
            sym("R2", 0.0, 0.0),
            sym("R3", 0.0, 0.0),
        ];

        assert!(relax_symbol_layout(&mut symbols, None));

        no_overlaps(&symbols);
    }

    #[test]
    fn relax_only_moves_allowed_generated_symbols() {
        let mut symbols = vec![sym("R1", 0.0, 0.0), sym("R2", 0.0, 0.0)];
        let mut movable = HashSet::new();
        movable.insert("R2".to_string());
        let old = symbols[0].pos;

        assert!(relax_symbol_layout(&mut symbols, Some(&movable)));

        assert_eq!(symbols[0].pos, old);
        assert!(symbols[1].pos.distance(old) > GRID_PX);
    }

    #[test]
    fn net_roles_split_rails_ground_and_signal() {
        assert_eq!(classify_net_role("GND"), NetRole::Ground);
        assert_eq!(classify_net_role("agnd"), NetRole::Ground);
        assert_eq!(classify_net_role("VBUS"), NetRole::Rail);
        assert_eq!(classify_net_role("3V3"), NetRole::Rail);
        assert_eq!(classify_net_role("+5V"), NetRole::Rail);
        assert_eq!(classify_net_role("VCC_IO"), NetRole::Rail);
        assert_eq!(classify_net_role("CC1"), NetRole::Signal);
        assert_eq!(classify_net_role("USB_DP"), NetRole::Signal);
        // A signal whose name merely contains a digit is not a rail.
        assert_eq!(classify_net_role("D2"), NetRole::Signal);
    }

    #[test]
    fn connectivity_layout_places_chain_in_separate_layers() {
        let mut symbols = vec![
            sym("R1", 0.0, 0.0),
            sym("R2", 0.0, 0.0),
            sym("R3", 0.0, 0.0),
            sym("R4", 0.0, 0.0),
        ];
        let nets = vec![
            net("N12", &[("R1", "2"), ("R2", "1")]),
            net("N23", &[("R2", "2"), ("R3", "1")]),
            net("N34", &[("R3", "2"), ("R4", "1")]),
        ];

        assert!(arrange_generated_symbols(&mut symbols, &nets));

        let mut xs: Vec<f32> = symbols.iter().map(|s| s.pos.x).collect();
        xs.sort_by(f32::total_cmp);
        xs.dedup_by(|a, b| (*a - *b).abs() < 0.5);
        assert!(
            xs.len() >= 4,
            "chain should become layered left-to-right, got {xs:?}"
        );
        no_overlaps(&symbols);
    }

    #[test]
    fn pulldown_on_a_signal_net_becomes_a_satellite_of_its_host_pin() {
        let symbols = vec![wide("J1", &["A5", "A6", "A4", "GNDP"]), sym("R1", 0.0, 0.0)];
        let nets = vec![
            net("CC1", &[("J1", "A5"), ("R1", "1")]),
            net("GND", &[("R1", "2"), ("J1", "GNDP")]),
            net("USB_DP", &[("J1", "A6")]),
        ];

        let bindings = extract_satellites(&symbols, &nets);

        assert_eq!(bindings.len(), 1, "{bindings:?}");
        assert_eq!(symbols[bindings[0].satellite].ref_des, "R1");
        assert_eq!(symbols[bindings[0].host].ref_des, "J1");
        assert_eq!(bindings[0].host_pin, "A5");
        assert_eq!(bindings[0].near_pin, "1");
        assert_eq!(bindings[0].far_pin, "2");
    }

    #[test]
    fn rail_to_rail_cap_binds_to_the_biggest_consumer_of_that_rail() {
        let symbols = vec![wide("J1", &["A4", "A9", "GNDP", "A5"]), sym("C1", 0.0, 0.0)];
        let nets = vec![
            net("VBUS", &[("J1", "A4"), ("J1", "A9"), ("C1", "1")]),
            net("GND", &[("C1", "2"), ("J1", "GNDP")]),
        ];

        let bindings = extract_satellites(&symbols, &nets);

        assert_eq!(bindings.len(), 1, "{bindings:?}");
        assert_eq!(symbols[bindings[0].satellite].ref_des, "C1");
        assert_eq!(symbols[bindings[0].host].ref_des, "J1");
        // Lowest-sorting VBUS pin on the host.
        assert_eq!(bindings[0].host_pin, "A4");
    }

    /// The satellite orientation rule has teeth (board #540 review, M1).
    ///
    /// Every satellite must end up with its **near** pin closer to the host pin
    /// than its far pin. Getting this backwards is not cosmetic: the arm from
    /// the host pin then has to travel straight through the satellite's other
    /// pin, which sits on a different net, and the two short at the v2→core
    /// boundary. The 180° correction in `attach_satellites` is the only thing
    /// enforcing it, and until this fixture existed deleting that correction
    /// left every other test green.
    #[test]
    fn every_satellite_faces_its_host_with_its_near_pin() {
        // Several satellites, on both sides of the host and on both a signal
        // net and a rail, so the flip is exercised in more than one direction.
        let mut symbols = vec![
            wide("J1", &["A5", "B5", "A4", "GNDP"]),
            sym("R1", 0.0, 0.0),
            sym("R2", 0.0, 0.0),
            sym("C1", 0.0, 0.0),
        ];
        let nets = vec![
            net("CC1", &[("J1", "A5"), ("R1", "1")]),
            net("CC2", &[("J1", "B5"), ("R2", "1")]),
            net("VBUS", &[("J1", "A4"), ("C1", "1")]),
            net(
                "GND",
                &[("R1", "2"), ("R2", "2"), ("C1", "2"), ("J1", "GNDP")],
            ),
        ];

        let bindings = extract_satellites(&symbols, &nets);
        assert!(
            bindings.len() >= 3,
            "fixture must actually produce satellites: {bindings:?}"
        );
        arrange_generated_symbols(&mut symbols, &nets);

        for binding in &bindings {
            let host_pin = symbol_pin_world(&symbols[binding.host], &binding.host_pin);
            let near = symbol_pin_world(&symbols[binding.satellite], &binding.near_pin);
            let far = symbol_pin_world(&symbols[binding.satellite], &binding.far_pin);
            assert!(
                near.distance(host_pin) < far.distance(host_pin),
                "{}'s near pin {} must face host pin {}.{}, but {} is closer \
                 (near {:?} far {:?} host {:?}) — the host's arm would run \
                 through a pin on another net",
                symbols[binding.satellite].ref_des,
                binding.near_pin,
                symbols[binding.host].ref_des,
                binding.host_pin,
                binding.far_pin,
                near,
                far,
                host_pin
            );
        }
    }

    /// tokito#551 × #540: the generated layout must size and orient a symbol
    /// from `canvas::effective_pin_layout`, the same sanitized geometry
    /// painting and wire-snap use — never the raw `pin_layout`. A legacy
    /// document can carry a non-empty but corrupt layout (two differently-named
    /// pins glued to one point). Measuring that raw would give a satellite a
    /// zero-length pin axis and a degenerate body, so it would be rotated
    /// arbitrarily and placed overlapping its host.
    #[test]
    fn corrupt_pin_layout_is_sanitized_before_placement_551() {
        let mut corrupt = sym("R1", 0.0, 0.0);
        // Both pins on one point — exactly the #551 shape.
        corrupt.pin_layout = vec![("1".into(), 0.0, 0.0), ("2".into(), 0.0, 0.0)];
        assert!(
            crate::layout::canvas::pin_layout_needs_repair(&corrupt),
            "fixture must actually be the corrupt shape #551 describes"
        );

        let mut symbols = vec![wide("J1", &["A5", "A6", "A4", "GNDP"]), corrupt];
        let nets = vec![
            net("CC1", &[("J1", "A5"), ("R1", "1")]),
            net("GND", &[("R1", "2"), ("J1", "GNDP")]),
        ];

        arrange_generated_symbols(&mut symbols, &nets);

        // The discriminating assertion: the measured body must actually cover
        // the pins the rest of the editor will paint and snap to. Reading the
        // raw layout here yields a degenerate 16-unit box while the sanitized
        // pins sit a full pin pitch away, so every envelope-based decision —
        // overlap spreading, label obstacles — would be made against a body
        // far smaller than the symbol really is.
        let body = body_rect(&symbols[1]);
        for pin in ["1", "2"] {
            let at = symbol_pin_world(&symbols[1], pin);
            assert!(
                body.contains(at),
                "body {body:?} must cover sanitized pin {pin} at {at:?}"
            );
        }
        let one = symbol_pin_world(&symbols[1], "1");
        let two = symbol_pin_world(&symbols[1], "2");
        assert!(
            one.distance(two) > 1.0,
            "sanitized geometry must give the satellite two distinct pins, got {one:?} / {two:?}"
        );
        no_overlaps(&symbols);
    }

    #[test]
    fn satellites_are_never_chained() {
        let symbols = vec![sym("R1", 0.0, 0.0), sym("R2", 0.0, 0.0)];
        let nets = vec![
            net("MID", &[("R1", "1"), ("R2", "1")]),
            net("GND", &[("R1", "2"), ("R2", "2")]),
        ];

        let bindings = extract_satellites(&symbols, &nets);

        assert!(
            bindings.len() <= 1,
            "a satellite must not host another satellite: {bindings:?}"
        );
    }

    #[test]
    fn satellite_lands_beside_its_host_pin_and_survives_the_spread() {
        let mut symbols = vec![
            wide("J1", &["A5", "A6", "A4", "GNDP"]),
            sym("R1", 3000.0, -2000.0),
        ];
        let nets = vec![
            net("CC1", &[("J1", "A5"), ("R1", "1")]),
            net("GND", &[("R1", "2"), ("J1", "GNDP")]),
        ];

        assert!(arrange_generated_symbols(&mut symbols, &nets));

        let host_pin = symbol_pin_world(&symbols[0], "A5");
        let near = symbol_pin_world(&symbols[1], "1");
        // The satellite's own pin axis lies on the host pin's exit ray, so the
        // arm between them is a single straight wire — the pull-down look.
        assert!(
            (near.y - host_pin.y).abs() < GRID_PX || (near.x - host_pin.x).abs() < GRID_PX,
            "satellite should line up with its host pin: {near:?} vs {host_pin:?}"
        );
        assert!(
            near.distance(host_pin) < GRID_PX * 20.0,
            "satellite drifted away from its host pin: {near:?} vs {host_pin:?}"
        );
        no_overlaps(&symbols);
    }

    #[test]
    fn group_relax_keeps_a_cluster_rigid() {
        let mut symbols = vec![
            sym("R1", 0.0, 0.0),
            sym("R2", 0.0, 200.0),
            sym("R3", 0.0, 0.0),
        ];
        let before = symbols[1].pos - symbols[0].pos;
        let groups = vec![vec![0, 1], vec![2]];

        assert!(relax_symbol_groups(&mut symbols, &groups, None));

        assert_eq!(
            symbols[1].pos - symbols[0].pos,
            before,
            "a group must translate rigidly"
        );
    }

    #[test]
    fn arrangement_is_deterministic_across_runs() {
        let build = || {
            vec![
                wide("J1", &["A5", "A6", "A4", "GNDP"]),
                sym("R1", 0.0, 0.0),
                sym("R2", 0.0, 0.0),
                sym("C1", 0.0, 0.0),
                sym("C2", 0.0, 0.0),
            ]
        };
        let nets = vec![
            net("CC1", &[("J1", "A5"), ("R1", "1")]),
            net("CC2", &[("J1", "A6"), ("R2", "1")]),
            net("VBUS", &[("J1", "A4"), ("C1", "1"), ("C2", "1")]),
            net(
                "GND",
                &[
                    ("R1", "2"),
                    ("R2", "2"),
                    ("C1", "2"),
                    ("C2", "2"),
                    ("J1", "GNDP"),
                ],
            ),
        ];

        let signature = |symbols: &[Sym]| -> Vec<String> {
            let mut out: Vec<String> = symbols
                .iter()
                .map(|s| {
                    format!(
                        "{}:{}:{}:{}",
                        s.ref_des,
                        s.pos.x.round(),
                        s.pos.y.round(),
                        s.rotation_deg.round()
                    )
                })
                .collect();
            out.sort();
            out
        };

        let mut first = build();
        arrange_generated_symbols(&mut first, &nets);
        let expected = signature(&first);
        for run in 0..3 {
            let mut symbols = build();
            arrange_generated_symbols(&mut symbols, &nets);
            assert_eq!(signature(&symbols), expected, "run {run} diverged");
        }
    }

    #[test]
    fn median_ordering_removes_a_crossing() {
        // Two symbol layers wired straight across but supplied crossed.
        let symbols = vec![
            sym("A1", 0.0, 0.0),
            sym("A2", 0.0, 0.0),
            sym("B1", 0.0, 0.0),
            sym("B2", 0.0, 0.0),
        ];
        let nets = vec![
            net("N1", &[("A1", "2"), ("B1", "1")]),
            net("N2", &[("A2", "2"), ("B2", "1")]),
        ];
        let core: Vec<usize> = (0..symbols.len()).collect();
        let star = StarGraph::build(&symbols, &nets, &core);
        let component = star.components().into_iter().next().expect("component");
        let layers = star.layer_assignment(&symbols, &component);
        let ordered = order_layers(&symbols, &star, layers);
        assert_eq!(
            total_crossings(&star, &ordered),
            0,
            "median + transpose must resolve a trivially-planar two-layer graph"
        );
    }
}
