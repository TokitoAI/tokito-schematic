//! Live ERC markers on the canvas (light checks from editor connectivity).

use std::collections::{HashMap, HashSet};

use crate::models::{
    ElectricalPinType, ReplaceSchematic, SchematicDocument, SchematicInstanceInput,
    SchematicNetInput, StackedPinAssignment,
};
use crate::services::schematic_validate::{erc_light_on_nets, ErcEndpoints, ErcMembership, ErcNet};
use egui::{Pos2, Vec2};

use crate::layout::canvas::{
    effective_pin_layout, sym_offset_to_world, try_symbol_pin_world, PinEndpoint, Sym,
    PIN_ATTACH_RADIUS,
};

use super::state::{ErcMarkerOnCanvas, SchematicEditor};

/// Rebuild advisory ERC markers from the current sheet geometry and
/// connectivity graph. Carries per-pin electrical types from the editor
/// so SINGLE_PIN_NET only fires for *real* floating stubs — pins typed
/// `no_connect` / `unspecified` on auto-named placeholder nets are the
/// legitimately-unused pins of a multi-pin part and are silently skipped.
/// `passive` pins (ordinary R/L/C pins) are NOT skipped (tokito#604): a
/// two-pin passive with both pins stranded on their own placeholder nets
/// is a genuinely floating component, not unused-connector-pin noise. See
/// `schematic_validate::erc_light_with_context`'s doc comment for the
/// full history of that exemption and its known tokito#612/#613 gaps.
pub fn refresh_live_erc_markers(editor: &mut SchematicEditor) {
    let violations = collect_topology_erc(editor);
    refresh_markers_from_violations(editor, violations);
}

fn collect_topology_erc(editor: &SchematicEditor) -> Vec<crate::models::ErcViolation> {
    let snapshot = editor.core.connectivity();
    let endpoints = ErcEndpoints::resolve(editor.core.document(), snapshot);
    sheet_erc(editor, &endpoints)
}

fn sheet_erc(
    editor: &SchematicEditor,
    endpoints: &ErcEndpoints,
) -> Vec<crate::models::ErcViolation> {
    let mut marked = collect_no_connect_pins(editor, effective_pin_layout);
    // Connectivity is committed, but the canvas can have pending edits to
    // pin names, types and offsets. Only project possible stacks.
    let mut candidates = SchematicDocument::empty();
    let cache = HashMap::new();
    for symbol in &editor.symbols {
        let mut projected =
            super::sheets::symbol_to_document(symbol, &editor.active_sheet_id, &cache);
        // On load the canvas spreads coincident blank-name pins because their
        // names alone cannot establish a stack. ERC also has the explicit marker
        // and raw connectivity, so recover those pins' committed offsets.
        if symbol.pin_layout.is_empty() && !editor.no_connects.is_empty() {
            if let Some(committed) = editor
                .core
                .document()
                .symbol(crate::core::SymbolId::new(symbol.uid))
            {
                for pin in &mut projected.pins {
                    if pin.name.trim().is_empty() {
                        if let Some(raw) = committed
                            .pins
                            .get(&crate::core::PinKey::new(pin.identity_key()))
                        {
                            pin.offset = crate::models::DocumentPoint {
                                x: raw.offset.x as f64,
                                y: raw.offset.y as f64,
                            };
                        }
                    }
                }
            }
        }
        let symbol = projected;
        let mut sites = HashSet::new();
        if symbol
            .pins
            .iter()
            .any(|pin| !sites.insert(crate::models::point_key(symbol.absolute_pin_position(pin))))
        {
            candidates.symbols.push(symbol);
        }
    }
    candidates.no_connects = editor
        .no_connects
        .iter()
        .map(|marker| crate::models::DocumentNoConnect {
            id: marker.id,
            sheet_id: editor.active_sheet_id.clone(),
            position: crate::models::DocumentPoint {
                x: f64::from(marker.pos.x),
                y: f64::from(marker.pos.y),
            },
        })
        .collect();
    candidates.extend_erc_marked_pins(editor.core.connectivity(), &mut marked);
    let assignments = candidates.erc_stack_assignments(editor.core.connectivity(), &marked);
    let pin_types = collect_pin_types(editor);
    let (replace, nets) = editor_erc_nets(editor, &assignments, &marked, endpoints);
    let mut violations = erc_light_on_nets(&replace, &nets, &pin_types);
    violations.extend(unresolved_pin_type_erc(editor));
    violations
}

/// Current-sheet diagnostics plus whole-document hierarchy warnings, including
/// warnings hidden on canvas. Use `collect_document_erc` for approval reports
/// that must include electrical issues on inactive sheets too.
pub fn collect_erc_violations(editor: &SchematicEditor) -> Vec<crate::models::ErcViolation> {
    let mut violations = collect_topology_erc(editor);
    violations.extend(hierarchy_erc_entries(editor).into_iter().map(|entry| {
        crate::models::ErcViolation {
            code: entry.code.into(),
            severity: crate::models::ErcSeverity::Warning,
            message: entry.message,
            detail: entry.sheet.map(|sheet| format!("Sheet: {sheet}")),
            instance_ref: None,
            net_name: entry.name,
            pin_name: None,
        }
    }));
    violations.extend(
        unplaced_terminal_erc(editor)
            .into_iter()
            .map(|(violation, _)| violation),
    );
    violations.extend(
        free_wire_end_erc(editor)
            .into_iter()
            .map(|(violation, _)| violation),
    );
    violations
}

/// Read-only whole-document report. Rehydrates each sheet independently so
/// inactive sheets cannot disappear from approval diagnostics. Canonical
/// hierarchy diagnostics already cover the whole document and are added once.
pub fn collect_document_erc(
    document: &crate::models::SchematicDocument,
) -> Result<Vec<crate::models::ErcViolation>, String> {
    let mut violations = Vec::new();
    let mut editor = SchematicEditor::default();
    let core = super::core_runtime::EditorCore::from_v2(document).map_err(|e| e.to_string())?;
    let endpoints = ErcEndpoints::resolve(core.document(), core.connectivity());
    editor.replace_core(core);
    for (index, sheet) in document.sheets.iter().enumerate() {
        // Reuse one immutable canonical core instead of rebuilding the entire
        // graph once per sheet. Only the isolated display projection changes.
        super::sheets::hydrate_sheet_geometry(&mut editor, document, &sheet.id);
        (editor.connectivity_pin_net, editor.connectivity_net_names) =
            super::net_sync::pin_and_net_names(&editor.symbols, editor.core.connectivity());
        let mut sheet_violations = sheet_erc(&editor, &endpoints);
        sheet_violations.extend(
            free_wire_end_erc(&editor)
                .into_iter()
                .map(|(violation, _)| violation),
        );
        for violation in &mut sheet_violations {
            let context = format!("Sheet: {} ({})", sheet.name, sheet.id);
            violation.detail = Some(match violation.detail.take() {
                Some(detail) => format!("{context}\n{detail}"),
                None => context,
            });
        }
        violations.extend(sheet_violations);
        if index == 0 {
            violations.extend(hierarchy_erc_entries(&editor).into_iter().map(|entry| {
                crate::models::ErcViolation {
                    code: entry.code.into(),
                    severity: crate::models::ErcSeverity::Warning,
                    message: entry.message,
                    detail: entry.sheet.map(|sheet| format!("Sheet: {sheet}")),
                    instance_ref: None,
                    net_name: entry.name,
                    pin_name: None,
                }
            }));
        }
    }
    Ok(violations)
}

fn refresh_markers_from_violations(
    editor: &mut SchematicEditor,
    violations: Vec<crate::models::ErcViolation>,
) {
    // Also skip `ERC_MISSING_PART_ID` markers on the canvas — those are
    // the normal state right after a chat-driven design lands (planner
    // emits topology, MPN fill-in is a separate flow). The dedicated
    // ERC panel still tallies them; we just don't pollute the canvas
    // with dots for every freshly-placed instance.
    editor.erc_markers = violations
        .iter()
        .filter(|v| v.code != "ERC_MISSING_PART_ID")
        .filter_map(|v| violation_to_canvas_marker(v, editor))
        .collect();
    editor
        .erc_markers
        .extend(hierarchy_erc_entries(editor).into_iter().filter_map(|e| {
            e.position.map(|position| super::state::ErcMarkerOnCanvas {
                code: e.code.to_string(),
                message: e.message,
                severity: "warning".to_string(),
                position,
                instance_ref: None,
                net_name: e.name,
            })
        }));
    // tokito#693: a terminal the placer refused is a pin that is not on its
    // net. Retire the ones that have since been wired, then mark the rest.
    // This runs on every connectivity rebuild, so the marker stays on the
    // canvas for as long as the fault does, rather than living and dying with
    // one toast on the apply path.
    editor.retire_terminated_pins();
    editor
        .erc_markers
        .extend(
            unplaced_terminal_erc(editor)
                .into_iter()
                .map(|(violation, position)| super::state::ErcMarkerOnCanvas {
                    code: violation.code,
                    message: violation.message,
                    severity: "error".to_string(),
                    position,
                    instance_ref: violation.instance_ref,
                    net_name: violation.net_name,
                }),
        );
    editor
        .erc_markers
        .extend(
            free_wire_end_erc(editor)
                .into_iter()
                .map(|(violation, position)| super::state::ErcMarkerOnCanvas {
                    code: violation.code,
                    message: violation.message,
                    severity: "warning".to_string(),
                    position,
                    instance_ref: None,
                    net_name: None,
                }),
        );
}

pub const ERC_PIN_TYPES_UNRESOLVED: &str = "ERC_PIN_TYPES_UNRESOLVED";

fn unresolved_pin_type_erc(editor: &SchematicEditor) -> Vec<crate::models::ErcViolation> {
    use crate::models::{ErcSeverity, ErcViolation};

    editor
        .symbols
        .iter()
        .filter_map(|symbol| {
            let missing: Vec<&str> = symbol
                .pins
                .iter()
                .filter(|key| !symbol.pin_electrical.contains_key(key.as_str()))
                .map(String::as_str)
                .collect();
            if missing.is_empty() {
                return None;
            }
            Some(ErcViolation {
                code: ERC_PIN_TYPES_UNRESOLVED.to_string(),
                severity: ErcSeverity::Warning,
                message: format!(
                    "ERC coverage is incomplete for {}: electrical types are unresolved for pin(s) {}",
                    symbol.ref_des,
                    missing.join(", ")
                ),
                detail: Some(
                    "Reconnect to the symbol catalog or choose a resolved library symbol. Floating-pin checks remain conservative until these pin types are known."
                        .to_string(),
                ),
                instance_ref: Some(symbol.ref_des.clone()),
                net_name: None,
                pin_name: missing.first().map(|pin| (*pin).to_string()),
            })
        })
        .collect()
}

/// A pin the generated-wiring pass could not put on its net, because every
/// place its label or power symbol could go would have shorted another net.
pub const ERC_UNTERMINATED_PIN: &str = "ERC_UNTERMINATED_PIN";

/// ERC violations for the terminals [`SchematicEditor::unplaced_terminals`]
/// records, each with the world position its canvas marker belongs at
/// (tokito#693).
///
/// The single source of truth for both the canvas markers and the Messages
/// panel entries, exactly as [`hierarchy_erc_entries`] is for hierarchy — one
/// list, so the dot on the sheet and the row in the panel can never disagree.
///
/// `Error`, not `Warning`: the netlist is missing a connection the design
/// asked for. Everything downstream — export, PCB layout — inherits it.
pub fn unplaced_terminal_erc(editor: &SchematicEditor) -> Vec<(crate::models::ErcViolation, Pos2)> {
    use crate::models::{ErcSeverity, ErcViolation};

    editor
        .unplaced_terminals()
        .iter()
        .map(|entry| {
            let pins = entry
                .pins
                .iter()
                .map(|(ref_des, pin_name)| format!("{ref_des}.{pin_name}"))
                .collect::<Vec<_>>()
                .join(", ");
            let violation = ErcViolation {
                code: ERC_UNTERMINATED_PIN.to_string(),
                severity: ErcSeverity::Error,
                message: format!(
                    "'{}' could not be terminated at {pins} — every position for its \
                     label would have touched another net, so no label was drawn and \
                     {pins} is NOT on '{}'.",
                    entry.net, entry.net
                ),
                detail: Some(
                    "The netlist is missing this connection. Wire the pin by hand, or \
                     move the surrounding parts apart and re-apply — the pass refuses \
                     rather than drawing a lead line that would short two nets."
                        .to_string(),
                ),
                instance_ref: entry.pins.first().map(|(ref_des, _)| ref_des.clone()),
                net_name: Some(entry.net.clone()),
                pin_name: entry.pins.first().map(|(_, pin_name)| pin_name.clone()),
            };
            (violation, entry.pos)
        })
        .collect()
}

/// A wire end that touches nothing (KiCad: an unconnected wire endpoint).
/// Deleting a part under a wire leaves one: the wire stays and its end on
/// the part is freed (T3.5 E6a).
pub const ERC_FREE_WIRE_END: &str = "ERC_FREE_WIRE_END";

/// [`ERC_FREE_WIRE_END`] for each free end on the active sheet, with the
/// world position its canvas marker belongs at: the one source for the
/// canvas markers and the Messages panel entries, as
/// [`unplaced_terminal_erc`] is for its faults.
pub fn free_wire_end_erc(editor: &SchematicEditor) -> Vec<(crate::models::ErcViolation, Pos2)> {
    use crate::models::{ErcSeverity, ErcViolation};

    let sheet_id = crate::core::SheetId::new(editor.active_sheet_id.clone());
    let Some(sheet) = editor.core.document().sheets.get(&sheet_id) else {
        return Vec::new();
    };
    free_wire_ends(sheet)
        .into_iter()
        .map(|at| {
            let violation = ErcViolation {
                code: ERC_FREE_WIRE_END.to_string(),
                severity: ErcSeverity::Warning,
                message: "A wire end is not connected to anything".to_string(),
                detail: Some(
                    "Connect it to a pin, wire or label, or delete the loose wire.".to_string(),
                ),
                instance_ref: None,
                net_name: None,
                pin_name: None,
            };
            // Projection units are core units.
            (violation, Pos2::new(at.x as f32, at.y as f32))
        })
        .collect()
}

/// The positions of the wire ends on `sheet` that touch nothing: anchored
/// `Free`, the only wire end on their node, with no label, power port or
/// no-connect flag on them (labels and power ports bind by position).
fn free_wire_ends(sheet: &crate::core::Sheet) -> Vec<crate::core::Point> {
    use crate::core::{Anchor, NodeId, Point};
    use std::collections::{BTreeMap, BTreeSet};

    // Every node a wire end sits on, Free or Junction: a junction dot with one
    // wire end on it joins nothing either.
    let mut ends: BTreeMap<NodeId, (usize, Point)> = BTreeMap::new();
    for path in sheet.wire_paths.values() {
        for edge in path.edges.values() {
            for end in [&edge.start, &edge.end] {
                if let Anchor::Free(node) | Anchor::Junction(node) = &end.anchor {
                    ends.entry(*node).or_insert((0, end.position)).0 += 1;
                }
            }
        }
    }
    let mut marked: BTreeSet<Point> = BTreeSet::new();
    marked.extend(sheet.labels.values().map(|label| label.position));
    marked.extend(sheet.power_ports.values().map(|port| port.position));
    marked.extend(sheet.no_connects.values().map(|mark| mark.position));
    let flagged: BTreeSet<NodeId> = sheet
        .no_connects
        .values()
        .filter_map(|mark| match &mark.anchor {
            Some(Anchor::Free(node) | Anchor::Junction(node)) => Some(*node),
            _ => None,
        })
        .collect();
    // One entry per point: a delete frees each end on the pin onto its own node
    // (doc-ops `free_path`), and two stacked warnings for one spot are noise.
    // Live core keeps coincident ends apart until the next v2 re-import binds
    // them by position, so this list may briefly exceed the document ERC's.
    ends.into_iter()
        .filter(|(node, (count, at))| {
            *count == 1 && !marked.contains(at) && !flagged.contains(node)
        })
        .map(|(_, (_, at))| at)
        .collect::<BTreeSet<Point>>()
        .into_iter()
        .collect()
}

/// One hierarchy ERC diagnostic mapped to its editor-facing shape: the ONE
/// source of truth for both the messages-panel entries and the canvas markers.
pub struct HierarchyErc {
    pub code: &'static str,
    pub message: String,
    /// Net (pin/port) name — `None` for `MultipleSheetInstances`.
    pub name: Option<String>,
    /// Offender's connection point, `Some` only when it is on the active sheet.
    pub position: Option<egui::Pos2>,
    /// Offender's sheet id (for navigate-to-offender across sheets).
    pub sheet: Option<String>,
}

/// P4: map the core connectivity snapshot's hierarchy diagnostics
/// (UnboundSheetPin / UnboundHierarchicalPort / MultipleSheetInstances) into
/// editor-facing ERC entries. Marker + panel + navigate all derive from this so
/// there is a single source of truth (no double markers).
pub fn hierarchy_erc_entries(editor: &SchematicEditor) -> Vec<HierarchyErc> {
    use crate::core::ConnectivityDiagnostic as D;
    let document = editor.core.document();
    let active_sheet = editor.active_sheet_id.as_str();
    let mut entries = Vec::new();
    for diag in &editor.core.connectivity().diagnostics {
        let entry = match diag {
            D::UnboundSheetPin {
                sheet_symbol,
                pin,
                name,
                ..
            } => {
                let sheet = document
                    .sheet_id_of_sheet_symbol(*sheet_symbol)
                    .map(|s| s.0.clone());
                let position = (sheet.as_deref() == Some(active_sheet))
                    .then(|| {
                        editor.sheet_symbols.iter().find_map(|ss| {
                            (ss.id == sheet_symbol.0)
                                .then(|| {
                                    ss.pins
                                        .iter()
                                        .find(|p| p.id == pin.0)
                                        .map(|p| ss.pin_pos(p))
                                })
                                .flatten()
                        })
                    })
                    .flatten();
                HierarchyErc {
                    code: "ERC_UNBOUND_SHEET_PIN",
                    message: format!(
                        "Sheet pin '{name}' has no matching hierarchical port in its child sheet"
                    ),
                    name: Some(name.clone()),
                    position,
                    sheet,
                }
            }
            D::UnboundHierarchicalPort {
                port, child, name, ..
            } => {
                let sheet = child.0.clone();
                let position = (sheet == active_sheet)
                    .then(|| {
                        editor
                            .hier_ports
                            .iter()
                            .find(|p| p.id == port.0)
                            .map(|p| p.pos)
                    })
                    .flatten();
                HierarchyErc {
                    code: "ERC_UNBOUND_HIER_PORT",
                    message: format!(
                        "Hierarchical port '{name}' has no matching pin on the parent sheet symbol"
                    ),
                    name: Some(name.clone()),
                    position,
                    sheet: Some(sheet),
                }
            }
            D::MultipleSheetInstances { child, instances } => {
                let position = editor
                    .sheet_symbols
                    .iter()
                    .find_map(|ss| instances.iter().any(|id| id.0 == ss.id).then_some(ss.pos));
                let sheet = position
                    .is_some()
                    .then(|| active_sheet.to_string())
                    .or_else(|| {
                        instances
                            .first()
                            .and_then(|id| document.sheet_id_of_sheet_symbol(*id))
                            .map(|s| s.0.clone())
                    });
                HierarchyErc {
                    code: "ERC_MULTIPLE_SHEET_INSTANCES",
                    message: format!(
                        "Child sheet '{}' is instantiated by {} sheet symbols; hierarchy binding skipped",
                        child.0,
                        instances.len()
                    ),
                    name: None,
                    position,
                    sheet,
                }
            }
            D::BusEntryMemberNotInBus {
                sheet,
                entry,
                member,
                ..
            } => {
                let position = (sheet.0 == active_sheet)
                    .then(|| {
                        editor
                            .bus_entries
                            .iter()
                            .find(|be| be.id == entry.0)
                            .map(|be| be.wire_point)
                    })
                    .flatten();
                HierarchyErc {
                    code: "ERC_BUS_ENTRY_MEMBER_NOT_IN_BUS",
                    message: format!(
                        "Bus ripper taps member '{member}', which is not declared in its bus"
                    ),
                    name: Some(member.clone()),
                    position,
                    sheet: Some(sheet.0.clone()),
                }
            }
            D::BusThroughHierarchyUnsupported { sheet, name } => {
                // Offender: a sheet-symbol pin or hierarchical port named like a bus.
                // Match only on the diagnostic's own sheet: a same-named object on
                // the active sheet is a different offender, not this warning's target.
                let position = (sheet.0 == active_sheet)
                    .then(|| {
                        editor
                            .hier_ports
                            .iter()
                            .find(|p| p.name == *name)
                            .map(|p| p.pos)
                            .or_else(|| {
                                editor.sheet_symbols.iter().find_map(|ss| {
                                    ss.pins
                                        .iter()
                                        .find(|p| p.name == *name)
                                        .map(|p| ss.pin_pos(p))
                                })
                            })
                    })
                    .flatten();
                HierarchyErc {
                    code: "ERC_BUS_THROUGH_HIERARCHY_UNSUPPORTED",
                    message: format!(
                        "Bus name '{name}' on a hierarchy boundary is unsupported; \
                         bus members stay sheet-local"
                    ),
                    name: Some(name.clone()),
                    position,
                    sheet: Some(sheet.0.clone()),
                }
            }
            _ => continue,
        };
        entries.push(entry);
    }
    entries
}

/// Flatten editor.symbols' per-pin electrical map into the
/// `(ref_des, pin_name) → ElectricalPinType` shape ERC consumes.
/// Missing pins fall through to `Unspecified` at the ERC layer.
fn collect_pin_types(editor: &SchematicEditor) -> HashMap<(String, String), ElectricalPinType> {
    let mut map = HashMap::new();
    for sym in &editor.symbols {
        for (pin_key, et) in &sym.pin_electrical {
            map.insert((sym.ref_des.clone(), pin_key.clone()), *et);
        }
    }
    map
}

/// Resolve once so both ERC checks see the same (refdes, pin key) for a
/// marker without repeatedly deriving layouts inside the search.
fn collect_no_connect_pins(
    editor: &SchematicEditor,
    layout_for: impl FnMut(&Sym) -> Vec<(String, f32, f32)>,
) -> HashSet<(String, String)> {
    if editor.no_connects.is_empty() {
        return HashSet::new();
    }
    let pins = project_pin_positions(&editor.symbols, layout_for);
    editor
        .no_connects
        .iter()
        .filter_map(|nc| nearest_projected_pin(nc.pos, &pins))
        .map(|pin| (pin.symbol.ref_des.clone(), pin.key.clone()))
        .collect()
}

pub use crate::services::schematic_validate::ERC_NO_CONNECT_STILL_WIRED;

fn editor_erc_nets(
    editor: &SchematicEditor,
    assignments: &[StackedPinAssignment],
    no_connect: &HashSet<(String, String)>,
    endpoints: &ErcEndpoints,
) -> (ReplaceSchematic, Vec<ErcNet>) {
    let mut membership = editor.connectivity_pin_net.clone();
    for stack in assignments {
        let Some(symbol) = editor.symbol_by_id(stack.members[0].symbol.into_uuid()) else {
            continue;
        };
        let pin_key = |p: &crate::core::PinIdentity| (symbol.ref_des.clone(), p.key.0.clone());
        let Some(&target) = editor.connectivity_pin_net.get(&pin_key(&stack.members[0])) else {
            continue;
        };
        // An unnamed net has no entry here and an empty stack name.
        let target_name = editor.connectivity_net_names.get(&target);
        if target_name.map_or("", String::as_str) != stack.name
            || stack.members.iter().any(|p| {
                let key = pin_key(p);
                no_connect.contains(&key) || editor.connectivity_pin_net.get(&key) != Some(&target)
            })
        {
            continue;
        }
        for (pin, previous) in &stack.changes {
            let key = pin_key(pin);
            if no_connect.contains(&key) {
                continue;
            }
            if let Some(id) = membership.get_mut(&key) {
                if previous.map(|net| net.into_uuid()) == Some(*id)
                    && !editor.connectivity_net_names.contains_key(id)
                {
                    *id = target;
                }
            }
        }
    }
    let mut net_id_to_name = editor.connectivity_net_names.clone();
    for seg in &editor.wire_segments {
        net_id_to_name
            .entry(seg.net_id)
            .or_insert_with(|| seg.net.clone());
    }
    let mut nets: Vec<SchematicNetInput> = net_id_to_name
        .values()
        .map(|name| SchematicNetInput {
            id: None,
            name: name.clone(),
        })
        .collect();
    for label in &editor.net_labels {
        let name = label.name.trim();
        if !name.is_empty() && !nets.iter().any(|n| n.name == name) {
            nets.push(SchematicNetInput {
                id: None,
                name: name.to_string(),
            });
        }
    }
    for power in &editor.power_symbols {
        let name = power.name.trim();
        if !name.is_empty() && !nets.iter().any(|n| n.name == name) {
            nets.push(SchematicNetInput {
                id: None,
                name: name.to_string(),
            });
        }
    }
    nets.sort_by(|a, b| a.name.cmp(&b.name));

    let instances: Vec<SchematicInstanceInput> = editor
        .symbols
        .iter()
        .map(|s| SchematicInstanceInput {
            id: None,
            part_id: s.part_id,
            ref_des: s.ref_des.clone(),
            position: Some(crate::models::Position {
                x: s.pos.x as f64,
                y: s.pos.y as f64,
            }),
            rotation: s.rotation_deg as f64,
            meta: s
                .symbol_id
                .as_ref()
                .map(|id| serde_json::json!({ "symbol_id": id, "value": s.value, "footprint_ref": s.footprint_ref, "fields": s.fields })),
        })
        .collect();

    let mut grouped = ErcMembership::default();
    for ((reference, key), id) in membership {
        grouped.add(
            id,
            editor.connectivity_net_names.get(&id).map(String::as_str),
            &reference,
            &key,
        );
    }
    if !no_connect.is_empty() {
        let mut counts = HashMap::new();
        for id in editor.connectivity_pin_net.values() {
            *counts.entry(id).or_insert(0usize) += 1;
        }
        for pin in no_connect {
            if let Some(id) = editor.connectivity_pin_net.get(pin) {
                grouped.mark_no_connect(*id, pin.clone(), counts[id] > 1);
            }
        }
    }
    let groups = grouped.finish(endpoints, nets.iter().map(|n| n.name.as_str()));
    (
        ReplaceSchematic {
            instances,
            nets,
            pins: Vec::new(),
        },
        groups,
    )
}

/// Map one ERC violation to a canvas marker when it has real geometry on
/// the active sheet. Unlocatable diagnostics stay in the issues list only:
/// they never get an invented canvas point.
pub fn violation_to_canvas_marker(
    v: &crate::models::ErcViolation,
    editor: &SchematicEditor,
) -> Option<ErcMarkerOnCanvas> {
    let position = marker_position(v, editor)?;
    Some(ErcMarkerOnCanvas {
        code: v.code.clone(),
        message: v.message.clone(),
        severity: format!("{:?}", v.severity).to_ascii_lowercase(),
        position,
        instance_ref: v.instance_ref.clone(),
        net_name: v.net_name.clone(),
    })
}

/// World position of the active-sheet owner this violation names, or `None`.
pub fn violation_canvas_position(
    v: &crate::models::ErcViolation,
    editor: &SchematicEditor,
) -> Option<Pos2> {
    marker_position(v, editor)
}

fn marker_position(v: &crate::models::ErcViolation, editor: &SchematicEditor) -> Option<Pos2> {
    if let Some(refdes) = &v.instance_ref {
        // An instance-backed diagnostic belongs to its owning symbol. If the
        // owner is not on the active sheet, do not borrow same-named geometry
        // on this sheet (tokito#581 sheet isolation).
        let sym = editor
            .symbols
            .iter()
            .find(|s| s.ref_des.trim() == refdes.trim())?;
        if let Some(pin) = &v.pin_name {
            // Follow the owner's real pin geometry (including repaired/placeholder
            // layout that the renderer draws); a stale pin name is unlocatable.
            return try_symbol_pin_world(sym, pin);
        }
        return Some(sym.pos);
    }
    if let Some(net) = &v.net_name {
        let net = net.trim();
        if net.is_empty() {
            return None;
        }
        if let Some(seg) = editor
            .wire_segments
            .iter()
            .find(|s| s.net.trim().eq_ignore_ascii_case(net))
        {
            return Some(Pos2::new(
                (seg.start.x + seg.end.x) * 0.5,
                (seg.start.y + seg.end.y) * 0.5,
            ));
        }
        if let Some(label) = editor
            .net_labels
            .iter()
            .find(|l| l.name.trim().eq_ignore_ascii_case(net))
        {
            return Some(label.pos);
        }
        if let Some(power) = editor
            .power_symbols
            .iter()
            .find(|p| p.name.trim().eq_ignore_ascii_case(net))
        {
            return Some(power.pos);
        }
    }
    None
}

struct ProjectedPin<'a> {
    symbol: &'a Sym,
    key: String,
    position: Pos2,
}

fn project_pin_positions(
    symbols: &[Sym],
    mut layout_for: impl FnMut(&Sym) -> Vec<(String, f32, f32)>,
) -> Vec<ProjectedPin<'_>> {
    let mut pins = Vec::new();
    for sym in symbols {
        // Effective layout includes the unresolved/corrupt-layout fallback.
        // A repeated key resolves to its first offset, as in symbol_pin_world.
        let layout = layout_for(sym);
        let mut seen = HashSet::with_capacity(layout.len());
        for (key, x, y) in &layout {
            if seen.insert(key.as_str()) {
                pins.push(ProjectedPin {
                    symbol: sym,
                    key: key.clone(),
                    position: sym.pos
                        + sym_offset_to_world(Vec2::new(*x, *y), sym.rotation_deg, sym.mirror),
                });
            }
        }
    }
    pins
}

fn nearest_projected_pin<'p, 's>(
    world: Pos2,
    pins: &'p [ProjectedPin<'s>],
) -> Option<&'p ProjectedPin<'s>> {
    let mut best: Option<(&ProjectedPin<'_>, f32)> = None;
    for pin in pins {
        let distance = pin.position.distance(world);
        // Strictly nearer preserves the first symbol/pin on an exact tie.
        if distance <= PIN_ATTACH_RADIUS && best.is_none_or(|(_, prior)| distance < prior) {
            best = Some((pin, distance));
        }
    }
    best.map(|(pin, _)| pin)
}

/// Snap a dragged wire endpoint to the nearest pin, if within attach radius.
pub fn snap_segment_endpoint_to_pin(world: Pos2, symbols: &[Sym]) -> Option<(Pos2, PinEndpoint)> {
    let pins = project_pin_positions(symbols, effective_pin_layout);
    let pin = nearest_projected_pin(world, &pins)?;
    Some((pin.position, PinEndpoint::of(pin.symbol, pin.key.clone())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::canvas::{symbol_pin_world, PowerSymbol, Sym};
    use crate::models::MirrorMode;

    #[test]
    fn empty_editor_has_no_erc_markers() {
        let mut ed = SchematicEditor::default();
        refresh_live_erc_markers(&mut ed);
        assert!(ed.erc_markers.is_empty());
    }

    fn resistor(ref_des: &str, x: f32, y: f32) -> Sym {
        Sym::new_placed(
            ref_des.to_string(),
            Some("Device:R".into()),
            "1k".into(),
            Pos2::new(x, y),
            vec!["1".into(), "2".into()],
            vec![("1".into(), -40.0, 0.0), ("2".into(), 40.0, 0.0)],
        )
    }

    fn legacy_snap(world: Pos2, symbols: &[Sym]) -> Option<(Pos2, PinEndpoint)> {
        let mut best = None;
        for sym in symbols {
            for (key, _, _) in effective_pin_layout(sym) {
                let position = symbol_pin_world(sym, &key);
                let d = position.distance(world);
                if d <= PIN_ATTACH_RADIUS && best.as_ref().is_none_or(|(_, _, prior)| d < *prior) {
                    best = Some((position, PinEndpoint::of(sym, key), d));
                }
            }
        }
        best.map(|(position, endpoint, _)| (position, endpoint))
    }

    #[test]
    fn projected_pin_snap_matches_legacy_selection_at_ties_and_boundaries() {
        let mut duplicate = resistor("R1", 0.0, 0.0);
        duplicate.pin_layout.push(("1".into(), 0.0, 120.0));
        let stacked = resistor("R2", 0.0, 0.0);
        let mut corrupt = resistor("R3", 400.0, 300.0);
        corrupt.pin_layout.pop();
        assert!(crate::layout::canvas::pin_layout_needs_repair(&corrupt));

        let symbols = [duplicate.clone(), stacked, corrupt];
        let first_world = symbol_pin_world(&duplicate, "1");
        for pos in [
            first_world,
            first_world + Vec2::new(0.0, PIN_ATTACH_RADIUS),
            first_world + Vec2::new(0.0, PIN_ATTACH_RADIUS + 1.0),
            Pos2::new(0.0, 120.0),
            symbol_pin_world(&symbols[2], "2"),
        ] {
            assert_eq!(
                snap_segment_endpoint_to_pin(pos, &symbols),
                legacy_snap(pos, &symbols)
            );
        }
        assert_eq!(
            snap_segment_endpoint_to_pin(first_world, &symbols)
                .unwrap()
                .1
                .sym_uid,
            duplicate.uid
        );
        assert!(snap_segment_endpoint_to_pin(Pos2::new(0.0, 120.0), &symbols).is_none());

        for mirror in [MirrorMode::None, MirrorMode::X, MirrorMode::Y] {
            for rotation in [0.0, 90.0, 180.0, 270.0] {
                duplicate.mirror = mirror;
                duplicate.rotation_deg = rotation;
                let world = symbol_pin_world(&duplicate, "1");
                let candidates = std::slice::from_ref(&duplicate);
                assert_eq!(
                    snap_segment_endpoint_to_pin(world, candidates),
                    legacy_snap(world, candidates)
                );
                assert_eq!(
                    snap_segment_endpoint_to_pin(world, candidates)
                        .unwrap()
                        .1
                        .pin_name,
                    "1"
                );
            }
        }
    }

    #[test]
    fn checking_many_no_connect_markers_derives_each_layout_once() {
        use crate::layout::canvas::NoConnect;
        let mut editor = SchematicEditor::default();
        editor.symbols = (0..40)
            .map(|i| resistor(&format!("R{i}"), i as f32 * 160.0, 0.0))
            .collect();
        editor.no_connects = editor
            .symbols
            .iter()
            .flat_map(|symbol| {
                ["1", "2"].map(|key| NoConnect {
                    id: uuid::Uuid::new_v4(),
                    pos: symbol_pin_world(symbol, key),
                })
            })
            .collect();
        let mut layouts = 0;
        let resolved = collect_no_connect_pins(&editor, |sym| {
            layouts += 1;
            effective_pin_layout(sym)
        });
        assert_eq!(layouts, editor.symbols.len());
        assert_eq!(resolved.len(), editor.no_connects.len());
        assert_eq!(
            resolved,
            editor
                .no_connects
                .iter()
                .filter_map(|mark| legacy_snap(mark.pos, &editor.symbols))
                .map(|(_, endpoint)| (endpoint.ref_des, endpoint.pin_name))
                .collect()
        );
        editor.no_connects.clear();
        assert!(collect_no_connect_pins(&editor, |_| panic!("nothing to resolve")).is_empty());
    }

    #[test]
    fn unresolved_pin_types_emit_an_explicit_coverage_warning_613() {
        let mut editor = SchematicEditor::default();
        editor.symbols.push(resistor("R1", 0.0, 0.0));

        refresh_live_erc_markers(&mut editor);

        let marker = editor
            .erc_markers
            .iter()
            .find(|marker| marker.code == ERC_PIN_TYPES_UNRESOLVED)
            .expect("missing electrical metadata must never silently disable ERC");
        assert_eq!(marker.instance_ref.as_deref(), Some("R1"));
        assert!(marker.message.contains("1, 2"));
    }

    /// Board: `doc.no_connects` / `editor.no_connects` (the "X" flag a user
    /// places on a pin to say "intentionally unrouted") was stored and
    /// rendered but never consulted by ERC at all — a flagged pin with a
    /// dangling stub wire still fired `ERC_SINGLE_PIN_NET` right next to
    /// the flag saying otherwise. A stub wire on a placeholder net at R1.1
    /// with no NC flag must fire; the identical stub WITH an NC flag at
    /// that pin must not.
    #[test]
    fn no_connect_flag_suppresses_single_pin_net_on_a_stub() {
        use crate::layout::canvas::{symbol_pin_world, NoConnect};

        let mut r1 = resistor("R1", 0.0, 0.0);
        // Passive is deliberately NOT exempt on placeholder nets (tokito#604)
        // — without setting this, pin "1" defaults to `Unspecified`, which
        // IS exempt regardless of any NC flag, and the baseline below would
        // pass for the wrong reason (never firing at all, flag or no flag).
        r1.pin_electrical
            .insert("1".into(), ElectricalPinType::Passive);
        let pin1_world = symbol_pin_world(&r1, "1");
        let net_id = uuid::Uuid::new_v4();

        let mut without_flag = SchematicEditor {
            symbols: vec![r1.clone()],
            ..SchematicEditor::default()
        };
        without_flag
            .connectivity_pin_net
            .insert(("R1".into(), "1".into()), net_id);
        without_flag
            .connectivity_net_names
            .insert(net_id, "N$1".into());
        refresh_live_erc_markers(&mut without_flag);
        assert!(
            without_flag
                .erc_markers
                .iter()
                .any(|m| m.code == "ERC_SINGLE_PIN_NET"),
            "a placeholder-net stub with no NC flag must still fire: {:?}",
            without_flag
                .erc_markers
                .iter()
                .map(|m| &m.code)
                .collect::<Vec<_>>()
        );

        let mut with_flag = SchematicEditor {
            symbols: vec![r1],
            connectivity_pin_net: without_flag.connectivity_pin_net.clone(),
            connectivity_net_names: without_flag.connectivity_net_names.clone(),
            no_connects: vec![NoConnect {
                id: uuid::Uuid::new_v4(),
                pos: pin1_world,
            }],
            ..SchematicEditor::default()
        };
        refresh_live_erc_markers(&mut with_flag);
        assert!(
            !with_flag
                .erc_markers
                .iter()
                .any(|m| m.code == "ERC_SINGLE_PIN_NET"),
            "an explicit NC flag on the same stub must suppress it: {:?}",
            with_flag
                .erc_markers
                .iter()
                .map(|m| &m.code)
                .collect::<Vec<_>>()
        );
    }

    /// The other half: an NC flag placed on a pin that is ACTUALLY wired to
    /// something else is a contradiction — KiCad's `ERCE_NOCONNECT_CONNECTED`
    /// — and must fire its own violation rather than silently trusting the
    /// flag over the real connectivity.
    #[test]
    fn no_connect_flag_on_an_actually_wired_pin_fires_a_contradiction() {
        use crate::layout::canvas::{symbol_pin_world, NoConnect};

        let r1 = resistor("R1", 0.0, 0.0);
        let r2 = resistor("R2", 200.0, 0.0);
        let r1_pin1 = symbol_pin_world(&r1, "1");
        let net_id = uuid::Uuid::new_v4();

        let mut editor = SchematicEditor {
            symbols: vec![r1, r2],
            ..SchematicEditor::default()
        };
        editor
            .connectivity_pin_net
            .insert(("R1".into(), "1".into()), net_id);
        editor
            .connectivity_pin_net
            .insert(("R2".into(), "1".into()), net_id);
        editor.connectivity_net_names.insert(net_id, "SIG".into());
        editor.no_connects = vec![NoConnect {
            id: uuid::Uuid::new_v4(),
            pos: r1_pin1,
        }];
        refresh_live_erc_markers(&mut editor);
        assert!(
            editor
                .erc_markers
                .iter()
                .any(|m| m.code == ERC_NO_CONNECT_STILL_WIRED),
            "an NC flag on a pin that's actually wired must be flagged: {:?}",
            editor
                .erc_markers
                .iter()
                .map(|m| &m.code)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn off_member_ripper_surfaces_bus_erc_entry_at_the_ripper() {
        use crate::layout::canvas::WireSegment;
        use crate::layout::canvas::{BusEdgeProj, BusEntryProj, BusPathProj, HierAnchorRef};

        let mut editor = SchematicEditor::default();
        let bus_id = uuid::Uuid::new_v4();
        editor.bus_paths.push(BusPathProj {
            id: bus_id,
            name: "DATA[0..3]".to_string(),
            edges: vec![BusEdgeProj {
                id: uuid::Uuid::new_v4(),
                start: Pos2::new(200.0, 200.0),
                end: Pos2::new(600.0, 200.0),
            }],
        });
        let ripper_id = uuid::Uuid::new_v4();
        editor.bus_entries.push(BusEntryProj {
            id: ripper_id,
            bus: bus_id,
            member: "DATA9".to_string(), // out of range 0..3
            bus_point: Pos2::new(280.0, 200.0),
            wire_point: Pos2::new(280.0, 240.0),
        });
        let mut wire = WireSegment::new(Pos2::new(280.0, 240.0), Pos2::new(280.0, 320.0), "DATA9");
        wire.start_hier = Some(HierAnchorRef::BusEntry(ripper_id));
        editor.wire_segments.push(wire);
        assert!(editor.commit_projection());

        let entries = hierarchy_erc_entries(&editor);
        let entry = entries
            .iter()
            .find(|e| e.code == "ERC_BUS_ENTRY_MEMBER_NOT_IN_BUS")
            .expect("off-member ripper surfaces a bus ERC entry");
        assert_eq!(entry.name.as_deref(), Some("DATA9"));
        assert_eq!(
            entry.position,
            Some(Pos2::new(280.0, 240.0)),
            "the marker frames the ripper's wire point"
        );
    }

    // tokito#514 (fixed, M2 review round): a power symbol constructed
    // directly on a bare pin — no `place_sidebar_annotation` call, no drawn
    // wire, exactly how an AI-generated batch apply or a hand-built test
    // scene might place one — used to rely on core's anchor-only
    // ConnectivitySnapshot alone. `SchematicEditor::sync_naming_acts` (run
    // from every `refresh_wire_connectivity`, not just interactive
    // placement) auto-stubs a real core-valid wire for any power symbol or
    // really-named label sitting on a bare pin, so this connects for real —
    // but only a REAL commit publishes that stub to core, so this now
    // commits instead of only refreshing the projection.
    #[test]
    fn direct_power_terminal_flattens_pin_as_power_net() {
        let sym = Sym {
            uid: uuid::Uuid::new_v4(),
            ref_des: "U1".into(),
            part_id: None,
            pos: Pos2::ZERO,
            rotation_deg: 0.0,
            mirror: MirrorMode::None,
            pins: vec!["VCC".into()],
            footprint_ref: None,
            symbol_id: None,
            pin_layout: vec![("VCC".into(), 0.0, 0.0)],
            pin_electrical: Default::default(),
            value: String::new(),
            fields: Default::default(),
        };
        let pin = symbol_pin_world(&sym, "VCC");
        let mut editor = SchematicEditor {
            symbols: vec![sym],
            power_symbols: vec![PowerSymbol {
                id: uuid::Uuid::new_v4(),
                name: "VCC".into(),
                pos: pin,
                anchor: None,
            }],
            ..SchematicEditor::default()
        };

        assert!(
            editor.commit_projection(),
            "the auto-stubbed pin connection must publish"
        );
        let (replace, groups) =
            editor_erc_nets(&editor, &[], &HashSet::new(), &ErcEndpoints::default());

        assert!(replace.nets.iter().any(|net| net.name == "VCC"));
        assert!(groups
            .iter()
            .any(|net| net.display == "VCC" && net.pins.contains(&("U1".into(), "VCC".into()))));
    }

    // tokito#580: 2026-08-30 release audit — a USB-C receptacle (J1) with 12
    // bare, unwired pins (8 "stacked" same-name power/ground pads at distinct
    // numbers — VBUS on A4/A9/B4/B9, GND on A1/A12/B1/B12 — plus 4 distinct
    // signal pins D_P/D_N/CC1/CC2) is entirely unwired. Every one of the 12
    // is electrically stranded (a single-pin net) and every pin here has a
    // non-exempt electrical type (PowerIn/PowerOut/Bidirectional — never
    // NoConnect/Unspecified/Passive), so none qualify for the placeholder-net
    // exemption in `erc_light_with_context`. Live ERC must flag all 12.
    fn usb_c_stranded_receptacle() -> Sym {
        // (pin number/key, name, x, y, electrical type)
        let pins: Vec<(&str, &str, f32, i32, ElectricalPinType)> = vec![
            ("A4", "VBUS", 0.0, 0, ElectricalPinType::PowerIn),
            ("A9", "VBUS", 0.0, 100, ElectricalPinType::PowerIn),
            ("B4", "VBUS", 0.0, 200, ElectricalPinType::PowerIn),
            ("B9", "VBUS", 0.0, 300, ElectricalPinType::PowerIn),
            ("A1", "GND", 0.0, 400, ElectricalPinType::PowerIn),
            ("A12", "GND", 0.0, 500, ElectricalPinType::PowerIn),
            ("B1", "GND", 0.0, 600, ElectricalPinType::PowerIn),
            ("B12", "GND", 0.0, 700, ElectricalPinType::PowerIn),
            ("A6", "D_P", 0.0, 800, ElectricalPinType::Bidirectional),
            ("A7", "D_N", 0.0, 900, ElectricalPinType::Bidirectional),
            ("A5", "CC1", 0.0, 1000, ElectricalPinType::PowerOut),
            ("B5", "CC2", 0.0, 1100, ElectricalPinType::PowerOut),
        ];
        let mut pin_electrical = HashMap::new();
        let mut pin_layout = Vec::new();
        let mut names = Vec::new();
        for (num, _name, x, y, et) in &pins {
            pin_electrical.insert(num.to_string(), *et);
            pin_layout.push((num.to_string(), *x, *y as f32));
            names.push(num.to_string());
        }
        Sym {
            uid: uuid::Uuid::new_v4(),
            ref_des: "J1".into(),
            part_id: None,
            pos: Pos2::ZERO,
            rotation_deg: 0.0,
            mirror: MirrorMode::None,
            pins: names,
            footprint_ref: None,
            symbol_id: None,
            pin_layout,
            pin_electrical,
            value: String::new(),
            fields: Default::default(),
        }
    }

    /// tokito#580 review: a REAL net legitimately named "N$1" must not
    /// collide with the minted placeholder for an unnamed floating net —
    /// that collision would re-merge buckets and hide the floating pin.
    #[test]
    fn placeholder_minting_skips_names_already_in_use_580() {
        let mut editor = SchematicEditor::default();
        let named_net = uuid::Uuid::new_v4();
        let floating_net = uuid::Uuid::new_v4();
        editor
            .connectivity_pin_net
            .insert(("U1".into(), "1".into()), named_net);
        editor
            .connectivity_pin_net
            .insert(("U2".into(), "1".into()), named_net);
        editor
            .connectivity_net_names
            .insert(named_net, "N$1".into());
        editor
            .connectivity_pin_net
            .insert(("U3".into(), "1".into()), floating_net);
        let (_, groups) = editor_erc_nets(&editor, &[], &HashSet::new(), &ErcEndpoints::default());
        let floating = groups
            .iter()
            .find(|net| net.pins.contains(&("U3".into(), "1".into())))
            .unwrap();
        assert_ne!(floating.display, "N$1");
        assert_eq!(floating.pins.len(), 1);
    }

    fn check_erc_paths(doc: &SchematicDocument, expected: &[(&str, &str)]) {
        let mut editor = SchematicEditor::default();
        super::super::document::load_document(&mut editor, doc.clone()).unwrap();
        let (rows, _, full) = crate::services::schematic_validate::document_erc(doc, true);
        assert_eq!(
            serde_json::to_value(rows).unwrap(),
            serde_json::to_value(doc.to_replace_schematic().0).unwrap()
        );
        for (path, findings) in [
            ("live", collect_erc_violations(&editor)),
            ("receipt", collect_document_erc(doc).unwrap()),
            ("full", full),
        ] {
            let mut singles: Vec<_> = findings
                .iter()
                .filter(|v| v.code == "ERC_SINGLE_PIN_NET")
                .map(|v| {
                    (
                        v.instance_ref.as_deref().unwrap(),
                        v.pin_name.as_deref().unwrap(),
                    )
                })
                .collect();
            singles.sort();
            assert_eq!(singles, expected, "{path}");
        }
    }

    fn isolated_resistor() -> SchematicDocument {
        let mut doc = crate::engine::apply::erc_fixture::collision()
            .document
            .unwrap();
        doc.symbols.retain(|s| s.ref_des == "R1");
        doc.wire_segments.clear();
        doc.net_labels.clear();
        doc.power_symbols.clear();
        doc
    }

    fn mark_pin(doc: &mut SchematicDocument, key: &str) {
        let r = doc.symbols.iter().find(|s| s.ref_des == "R1").unwrap();
        let pin = r.pins.iter().find(|p| p.identity_key() == key).unwrap();
        doc.no_connects.push(crate::models::DocumentNoConnect {
            id: uuid::Uuid::new_v4(),
            sheet_id: r.sheet_id.clone(),
            position: r.absolute_pin_position(pin),
        });
    }

    #[test]
    fn one_no_connect_covers_unwired_unnamed_stacked_pads_in_every_erc_path() {
        for name in ["~", ""] {
            let mut doc = isolated_resistor();
            let symbol = &mut doc.symbols[0];
            let offset = symbol.pins[0].offset;
            for pin in &mut symbol.pins {
                pin.name = name.into();
                pin.electrical_type = crate::models::ElectricalPinType::Passive;
                pin.offset = offset;
            }
            symbol.pins[1].offset.x += 0.125;
            let key = symbol.pins[0].identity_key().to_owned();
            mark_pin(&mut doc, &key);
            check_erc_paths(&doc, &[]);
        }
    }

    #[test]
    fn stacked_pads_follow_their_unnamed_wire_in_every_erc_path() {
        use crate::models::{DocumentPinAnchor, DocumentPoint, DocumentWireSegment};
        let mut doc = isolated_resistor();
        let r = &mut doc.symbols[0];
        let offset = r.pins[0].offset;
        for pin in &mut r.pins {
            pin.name = "SHIELD".into();
            pin.offset = offset;
        }
        let start = r.absolute_pin_position(&r.pins[0]);
        doc.wire_segments.push(DocumentWireSegment {
            id: uuid::Uuid::new_v4(),
            sheet_id: r.sheet_id.clone(),
            start,
            end: DocumentPoint {
                x: start.x + 120.,
                y: start.y,
            },
            start_pin: Some(DocumentPinAnchor {
                symbol_id: Some(r.id),
                ref_des: r.ref_des.clone(),
                pin_name: r.pins[0].identity_key().into(),
            }),
            end_pin: None,
            start_hier: None,
            end_hier: None,
            net_id: None,
            net_name: None,
        });
        check_erc_paths(&doc, &[]);
    }

    #[test]
    fn fully_marked_symbol_still_has_pins_1722() {
        let mut doc = isolated_resistor();
        mark_pin(&mut doc, "1");
        mark_pin(&mut doc, "2");
        check_erc_paths(&doc, &[]);
        for missing in [false, true] {
            if missing {
                doc.symbols[0].pins.clear();
            }
            let mut editor = SchematicEditor::default();
            super::super::document::load_document(&mut editor, doc.clone()).unwrap();
            for findings in [
                collect_erc_violations(&editor),
                collect_document_erc(&doc).unwrap(),
                crate::services::schematic_validate::document_erc(&doc, true).2,
            ] {
                assert_eq!(
                    findings.iter().any(|v| v.code == "ERC_INSTANCE_NO_PINS"),
                    missing
                );
            }
        }
    }

    #[test]
    fn receipt_matches_repaired_pin_layout_1722() {
        let mut doc = isolated_resistor();
        let r = &mut doc.symbols[0];
        r.pins[1].offset = r.pins[0].offset;
        mark_pin(&mut doc, "1");
        let mut editor = SchematicEditor::default();
        super::super::document::load_document(&mut editor, doc.clone()).unwrap();
        let repaired = symbol_pin_world(&editor.symbols[0], "2");
        for expected in [vec!["1", "2"], vec!["1"]] {
            super::super::document::load_document(&mut editor, doc.clone()).unwrap();
            for findings in [
                collect_erc_violations(&editor),
                collect_document_erc(&doc).unwrap(),
            ] {
                let mut pins: Vec<_> = findings
                    .iter()
                    .filter(|v| v.code == "ERC_SINGLE_PIN_NET")
                    .map(|v| v.pin_name.as_deref().unwrap())
                    .collect();
                pins.sort();
                assert_eq!(pins, expected);
            }
            doc.no_connects[0].position = crate::models::DocumentPoint {
                x: repaired.x.into(),
                y: repaired.y.into(),
            };
        }
    }

    #[test]
    fn marked_output_is_wired_but_does_not_drive_1722() {
        let mut doc = crate::engine::apply::erc_fixture::driven_collision(false);
        doc.net_labels.clear();
        doc.power_symbols.clear();
        let full = |doc: &SchematicDocument| {
            crate::services::schematic_validate::document_erc(doc, true).2
        };
        let undriven = |v: &crate::models::ErcViolation| {
            v.code == "ERC_INPUT_NOT_DRIVEN" && v.instance_ref.as_deref() == Some("J1")
        };
        assert!(!full(&doc).iter().any(undriven));
        mark_pin(&mut doc, "1");
        check_erc_paths(&doc, &[("R1", "2")]);
        let findings = full(&doc);
        let mut wired = findings
            .iter()
            .filter(|v| v.code == ERC_NO_CONNECT_STILL_WIRED);
        let output = wired.next().expect("wired output");
        assert_eq!(output.instance_ref.as_deref(), Some("R1"));
        assert_eq!(output.pin_name.as_deref(), Some("1"));
        assert!(wired.next().is_none());
        assert!(findings
            .iter()
            .any(|v| undriven(v) && v.net_name == output.net_name));

        let j = doc.symbols.iter_mut().find(|s| s.ref_des == "J1").unwrap();
        j.pins
            .iter_mut()
            .find(|p| p.identity_key() == "A1")
            .unwrap()
            .electrical_type = ElectricalPinType::Output;
        let short = full(&doc);
        assert!(short.iter().any(|v| v.code == "ERC_PIN_CONFLICT"));
        assert!(short.iter().any(|v| v.code == "ERC_OUTPUT_CONFLICT"));
    }

    fn named_stub() -> SchematicDocument {
        use crate::models::{DocumentPinAnchor, DocumentPoint, DocumentWireSegment};
        let mut doc = crate::engine::apply::erc_fixture::collision()
            .document
            .unwrap();
        doc.net_labels.clear();
        doc.power_symbols.clear();
        let r = doc.symbols.iter().find(|s| s.ref_des == "R1").unwrap();
        let start =
            r.absolute_pin_position(r.pins.iter().find(|p| p.identity_key() == "2").unwrap());
        doc.wire_segments.push(DocumentWireSegment {
            id: uuid::Uuid::from_u128(993),
            sheet_id: r.sheet_id.clone(),
            start,
            end: DocumentPoint {
                x: start.x + 120.,
                y: start.y,
            },
            start_pin: Some(DocumentPinAnchor {
                symbol_id: Some(r.id),
                ref_des: r.ref_des.clone(),
                pin_name: "2".into(),
            }),
            end_pin: None,
            start_hier: None,
            end_hier: None,
            net_id: Some(uuid::Uuid::from_u128(994)),
            net_name: Some("N$1".into()),
        });
        doc
    }

    #[test]
    fn endpoint_exemption_follows_only_the_attached_id_1721() {
        use crate::models::{DocumentNetLabel, NetLabelKind, PinOrientation};
        let mut doc = named_stub();
        let r = doc.symbols.iter().find(|s| s.ref_des == "R1").unwrap();
        doc.net_labels.push(DocumentNetLabel {
            kicad_global_scope: false,
            text_height_nm: None,
            shape: None,
            id: uuid::Uuid::from_u128(995),
            sheet_id: r.sheet_id.clone(),
            position: r
                .absolute_pin_position(r.pins.iter().find(|p| p.identity_key() == "1").unwrap()),
            name: "N$1".into(),
            kind: NetLabelKind::Local,
            orientation: PinOrientation::Right,
            anchor: None,
        });
        check_erc_paths(&doc, &[("R1", "2")]);
        doc.net_labels[0].position = doc.wire_segments.last().unwrap().end;
        check_erc_paths(&doc, &[]);
    }

    #[test]
    fn explicit_placeholder_spelling_is_still_named_1721() {
        let mut doc = named_stub();
        doc.wire_segments.last_mut().unwrap().net_name = Some("N$24".into());
        let r = doc.symbols.iter_mut().find(|s| s.ref_des == "R1").unwrap();
        r.pins
            .iter_mut()
            .find(|p| p.identity_key() == "2")
            .unwrap()
            .electrical_type = ElectricalPinType::Unspecified;
        check_erc_paths(&doc, &[("R1", "2")]);
    }

    #[test]
    fn power_driver_follows_only_the_attached_id_1721() {
        let mut doc = named_stub();
        let stub = doc.wire_segments.pop().unwrap();
        doc.power_symbols.push(crate::models::DocumentPowerSymbol {
            id: uuid::Uuid::from_u128(996),
            sheet_id: stub.sheet_id,
            position: stub.start,
            name: "N$1".into(),
            anchor: None,
        });
        for (kind, code) in [
            (ElectricalPinType::Input, "ERC_INPUT_NOT_DRIVEN"),
            (ElectricalPinType::PowerIn, "ERC_POWER_IN_NO_DRIVER"),
        ] {
            for pin in doc.symbols.iter_mut().flat_map(|s| &mut s.pins) {
                pin.electrical_type = kind;
            }
            check_erc_paths(&doc, &[]);
            let findings = crate::services::schematic_validate::document_erc(&doc, true).2;
            let undriven: Vec<_> = findings.iter().filter(|v| v.code == code).collect();
            assert_eq!(undriven.len(), 1, "{findings:?}");
            assert_ne!(undriven[0].pin_name.as_deref(), Some("2"));
        }
    }

    #[test]
    fn port_drives_its_wire_even_when_the_wire_name_wins() {
        let mut doc = named_stub();
        let stub = doc.wire_segments.last_mut().unwrap();
        stub.net_name = Some("SUPPLY".into());
        doc.power_symbols.push(crate::models::DocumentPowerSymbol {
            id: uuid::Uuid::from_u128(996),
            sheet_id: stub.sheet_id.clone(),
            position: stub.end,
            name: "VCC".into(),
            anchor: None,
        });
        for (kind, code) in [
            (ElectricalPinType::Input, "ERC_INPUT_NOT_DRIVEN"),
            (ElectricalPinType::PowerIn, "ERC_POWER_IN_NO_DRIVER"),
        ] {
            for pin in doc.symbols.iter_mut().flat_map(|s| &mut s.pins) {
                pin.electrical_type = kind;
            }
            let findings = crate::services::schematic_validate::document_erc(&doc, true).2;
            let undriven: Vec<_> = findings.iter().filter(|v| v.code == code).collect();
            assert_eq!(undriven.len(), 1, "{findings:?}");
            assert_ne!(undriven[0].pin_name.as_deref(), Some("2"));
        }
    }

    #[test]
    fn same_named_undriven_nets_mark_their_own_pins_1721() {
        let mut doc = named_stub();
        for pin in doc.symbols.iter_mut().flat_map(|s| &mut s.pins) {
            pin.electrical_type = ElectricalPinType::Input;
        }
        let mut editor = SchematicEditor::default();
        super::super::document::load_document(&mut editor, doc.clone()).unwrap();
        let findings = crate::services::schematic_validate::document_erc(&doc, true).2;
        let markers: Vec<_> = findings
            .iter()
            .filter(|v| v.code == "ERC_INPUT_NOT_DRIVEN")
            .filter_map(|v| violation_to_canvas_marker(v, &editor))
            .collect();
        assert_eq!(markers.len(), 2);
        assert_ne!(markers[0].net_name, markers[1].net_name);
        let pin = |rd: &str, key| {
            symbol_pin_world(
                editor.symbols.iter().find(|s| s.ref_des == rd).unwrap(),
                key,
            )
        };
        assert!(markers.iter().any(|m| m.position == pin("R1", "2")));
        assert!(markers
            .iter()
            .any(|m| m.position == pin("R1", "1") || m.position == pin("J1", "A1")));
    }

    #[test]
    fn explicit_net_name_survives_live_stack_projection_1721() {
        let mut doc = named_stub();
        doc.wire_segments.pop();
        for wire in &mut doc.wire_segments {
            wire.net_name = Some("NET".into());
        }
        check_erc_paths(&doc, &[("R1", "2")]);
    }

    #[test]
    fn typed_no_connect_never_infers_a_conflict_1721() {
        let mut doc = crate::engine::apply::erc_fixture::collision()
            .document
            .unwrap();
        let j = doc.symbols.iter_mut().find(|s| s.ref_des == "J1").unwrap();
        j.pins
            .iter_mut()
            .find(|p| p.identity_key() == "A12")
            .unwrap()
            .electrical_type = ElectricalPinType::NoConnect;
        check_erc_paths(&doc, &[("R1", "2")]);
        let conflicts = |doc: &SchematicDocument| {
            crate::services::schematic_validate::document_erc(doc, true)
                .2
                .into_iter()
                .filter(|v| v.code == "ERC_PIN_CONFLICT")
                .count()
        };
        assert_eq!(conflicts(&doc), 0);
        let j = doc.symbols.iter_mut().find(|s| s.ref_des == "J1").unwrap();
        j.pins
            .iter_mut()
            .find(|p| p.identity_key() == "A1")
            .unwrap()
            .electrical_type = ElectricalPinType::NoConnect;
        assert_eq!(conflicts(&doc), 1);
    }

    #[test]
    fn marked_stack_target_does_not_absorb_other_pads_1721() {
        let mut doc = crate::engine::apply::erc_fixture::collision()
            .document
            .unwrap();
        let j = doc.symbols.iter().find(|s| s.ref_des == "J1").unwrap();
        doc.no_connects.push(crate::models::DocumentNoConnect {
            id: uuid::Uuid::from_u128(998),
            sheet_id: j.sheet_id.clone(),
            position: j
                .absolute_pin_position(j.pins.iter().find(|p| p.identity_key() == "A1").unwrap()),
        });
        check_erc_paths(&doc, &[("J1", "A12"), ("R1", "2")]);
        let findings = collect_document_erc(&doc).unwrap();
        assert!(findings
            .iter()
            .any(|v| v.code == ERC_NO_CONNECT_STILL_WIRED && v.pin_name.as_deref() == Some("A1")));
        // Reversing the stack changes the canvas tie break. The selected
        // floating pad is excused and must not gain a wired contradiction.
        doc.symbols
            .iter_mut()
            .find(|s| s.ref_des == "J1")
            .unwrap()
            .pins
            .reverse();
        check_erc_paths(&doc, &[("R1", "2")]);
        assert!(!collect_document_erc(&doc)
            .unwrap()
            .iter()
            .any(|v| v.code == ERC_NO_CONNECT_STILL_WIRED));
    }

    #[test]
    fn stack_projection_preserves_other_nets_and_tracks_edits_1721() {
        let doc = crate::engine::apply::erc_fixture::collision()
            .document
            .unwrap();
        let mut editor = SchematicEditor::default();
        super::super::document::load_document(&mut editor, doc).unwrap();
        let pad = ("J1".into(), "A12".into());
        let other = uuid::Uuid::new_v4();
        editor
            .connectivity_pin_net
            .insert(("R9".into(), "1".into()), other);
        editor
            .connectivity_pin_net
            .insert(("R9".into(), "2".into()), other);
        let raw = editor.connectivity_pin_net.clone();
        let floating = |editor: &SchematicEditor| {
            let mut pins: Vec<_> = collect_erc_violations(editor)
                .into_iter()
                .filter(|v| v.code == "ERC_SINGLE_PIN_NET")
                .map(|v| (v.instance_ref.unwrap(), v.pin_name.unwrap()))
                .collect();
            pins.sort();
            pins
        };
        let passive = ("R1".to_string(), "2".to_string());
        assert_eq!(floating(&editor), std::slice::from_ref(&passive));
        assert_eq!(editor.connectivity_pin_net, raw);
        // An unrelated live assignment may postdate the projected document.
        editor
            .connectivity_pin_net
            .insert(pad.clone(), uuid::Uuid::new_v4());
        assert_eq!(floating(&editor), [pad.clone(), passive.clone()]);
        editor.connectivity_pin_net = raw;
        let symbol = editor
            .symbols
            .iter_mut()
            .find(|s| s.ref_des == "J1")
            .unwrap();
        symbol
            .fields
            .insert("tokito_pin_name:A12".into(), "OTHER".into());
        assert_eq!(floating(&editor), [pad, passive]);
    }

    #[test]
    fn a_wired_no_connect_and_inactive_sheet_survive_stack_resolution_1721() {
        use crate::models::{DocumentNoConnect, SchematicSheet};
        let mut doc = crate::engine::apply::erc_fixture::usb(false)
            .document
            .unwrap();
        let r = doc.symbols.iter().find(|s| s.ref_des == "R1").unwrap();
        let pin = r.pins.iter().find(|p| p.identity_key() == "1").unwrap();
        doc.no_connects.push(DocumentNoConnect {
            id: uuid::Uuid::new_v4(),
            sheet_id: r.sheet_id.clone(),
            position: r.absolute_pin_position(pin),
        });
        let mut other = r.clone();
        other.id = uuid::Uuid::new_v4();
        other.ref_des = "R2".into();
        other.sheet_id = "child".into();
        doc.sheets.push(SchematicSheet {
            id: "child".into(),
            path: "/child".into(),
            name: "Child".into(),
            ..SchematicSheet::default_root()
        });
        doc.symbols.push(other);
        let report = collect_document_erc(&doc).unwrap();
        let contradictions: Vec<_> = report
            .iter()
            .filter(|v| v.code == ERC_NO_CONNECT_STILL_WIRED)
            .map(|v| (v.instance_ref.as_deref(), v.pin_name.as_deref()))
            .collect();
        assert_eq!(contradictions, [(Some("R1"), Some("1"))]);
        let mut singles: Vec<_> = report
            .iter()
            .filter(|v| v.code == "ERC_SINGLE_PIN_NET")
            .map(|v| {
                (
                    v.instance_ref.as_deref().unwrap(),
                    v.pin_name.as_deref().unwrap(),
                )
            })
            .collect();
        singles.sort();
        assert_eq!(
            singles,
            [
                ("J1", "S1"),
                ("J1", "X1"),
                ("J1", "X2"),
                ("R2", "1"),
                ("R2", "2")
            ]
        );
    }

    #[test]
    fn conflicting_named_members_do_not_absorb_floating_pads_1721() {
        use crate::models::{DocumentPinAnchor, DocumentPoint, DocumentWireSegment};
        let mut doc = crate::engine::apply::erc_fixture::usb(false)
            .document
            .unwrap();
        let usb = doc.symbols.iter().find(|s| s.ref_des == "J1").unwrap();
        let pin = usb.pins.iter().find(|p| p.identity_key() == "A9").unwrap();
        let start = usb.absolute_pin_position(pin);
        doc.wire_segments.push(DocumentWireSegment {
            id: uuid::Uuid::new_v4(),
            sheet_id: usb.sheet_id.clone(),
            start,
            end: DocumentPoint {
                x: start.x,
                y: start.y - 80.,
            },
            start_pin: Some(DocumentPinAnchor {
                ref_des: "J1".into(),
                symbol_id: Some(usb.id),
                pin_name: "A9".into(),
            }),
            net_id: Some(uuid::Uuid::new_v4()),
            net_name: Some("OTHER".into()),
            end_pin: None,
            start_hier: None,
            end_hier: None,
        });
        let (body, diagnostics, full) =
            crate::services::schematic_validate::document_erc(&doc, true);
        assert!(
            diagnostics
                .iter()
                .any(|d| d.code == "DOC_CONFLICTING_STACKED_PIN_NETS"),
            "{diagnostics:?}"
        );
        assert!(body
            .pins
            .iter()
            .any(|p| p.pin_name == "A9" && p.net_name == "OTHER"));
        for findings in [full, collect_document_erc(&doc).unwrap()] {
            for key in ["B4", "B9"] {
                assert!(findings
                    .iter()
                    .any(|v| v.code == "ERC_SINGLE_PIN_NET" && v.pin_name.as_deref() == Some(key)));
            }
            assert!(!findings
                .iter()
                .any(|v| v.code == "ERC_SINGLE_PIN_NET" && v.pin_name.as_deref() == Some("A12")));
        }
    }

    #[test]
    fn live_erc_flags_all_twelve_stranded_usb_c_pins_580() {
        let mut editor = SchematicEditor {
            symbols: vec![usb_c_stranded_receptacle()],
            ..SchematicEditor::default()
        };
        assert!(
            editor.commit_projection(),
            "an unwired symbol placement must still publish"
        );

        refresh_live_erc_markers(&mut editor);

        let flagged_nets: Vec<String> = editor
            .erc_markers
            .iter()
            .filter(|m| m.code == "ERC_SINGLE_PIN_NET")
            .map(|m| m.net_name.clone().unwrap_or_default())
            .collect();
        assert_eq!(
            flagged_nets.len(),
            12,
            "all 12 stranded J1 pins must be flagged as single-pin nets \
             (tokito#580); got {} — net names: {flagged_nets:?}",
            flagged_nets.len()
        );
    }

    // tokito#604: a two-pin passive (e.g. C2, a 100n bypass cap) whose BOTH
    // pins were refused onto their own single-pin placeholder nets — the
    // shape a real design lands in when the generated router honestly
    // refuses a connection (toast: "N connection(s) could not be drawn
    // without shorting another net") and leaves the passive fully
    // unwired. Each of its pins gets minted its own distinct `N$<n>`
    // net by connectivity rebuild — exactly `commit_projection`'s bare-pin
    // minting path, the same one #580's stranded-receptacle fixture
    // exercises. Both pins carry `ElectricalPinType::Passive`, the type
    // ordinary R/L/C pins carry — before the fix that type was in the
    // placeholder-net exemption list alongside `NoConnect` / `Unspecified`
    // (added in PR #159, 2026-06-26, to quiet false positives from a
    // generic connector's unused pins — not for #589, which didn't exist
    // yet), and it silently swallowed this fully-floating component too.
    fn floating_bypass_cap() -> Sym {
        Sym {
            uid: uuid::Uuid::new_v4(),
            ref_des: "C2".into(),
            part_id: None,
            pos: Pos2::ZERO,
            rotation_deg: 0.0,
            mirror: MirrorMode::None,
            pins: vec!["1".into(), "2".into()],
            footprint_ref: None,
            symbol_id: None,
            pin_layout: vec![("1".into(), 0.0, 0.0), ("2".into(), 0.0, 100.0)],
            pin_electrical: HashMap::from([
                ("1".to_string(), ElectricalPinType::Passive),
                ("2".to_string(), ElectricalPinType::Passive),
            ]),
            value: "100n".into(),
            fields: Default::default(),
        }
    }

    #[test]
    fn live_erc_flags_fully_floating_passive_component_604() {
        let mut editor = SchematicEditor {
            symbols: vec![floating_bypass_cap()],
            ..SchematicEditor::default()
        };
        assert!(
            editor.commit_projection(),
            "an unwired symbol placement must still publish"
        );

        refresh_live_erc_markers(&mut editor);

        let flagged: Vec<String> = editor
            .erc_markers
            .iter()
            .filter(|m| m.code == "ERC_SINGLE_PIN_NET")
            .map(|m| m.net_name.clone().unwrap_or_default())
            .collect();
        assert_eq!(
            flagged.len(),
            2,
            "both pins of a fully-floating passive (C2) must be flagged — a component \
             with ZERO connected pins is never silent when its pin electrical types are \
             resolved (tokito#604; the unresolved-type gap is tracked separately as \
             tokito#613); got {} markers: {flagged:?}",
            flagged.len()
        );
    }

    /// ERC-free-end: a sheet with a free node at each of `points` and one
    /// single-edge wire path per `(from, to)` pair of point indices.
    fn wired_sheet(points: &[(i64, i64)], wires: &[(usize, usize)]) -> crate::core::Sheet {
        use crate::core as sc;
        let mut sheet = sc::Sheet::empty(sc::SheetId::new("s"), "S", "/s");
        let nodes: Vec<sc::NodeId> = points
            .iter()
            .enumerate()
            .map(|(i, &(x, y))| {
                let id = sc::NodeId::new(uuid::Uuid::from_u128(0xf0 + i as u128));
                sheet.nodes.insert(
                    id,
                    sc::TopologyNode {
                        id,
                        kind: sc::NodeKind::Free,
                        position: sc::Point::new(x, y),
                    },
                );
                id
            })
            .collect();
        let end = |i: usize| sc::WireEndpoint {
            position: sc::Point::new(points[i].0, points[i].1),
            anchor: sc::Anchor::Free(nodes[i]),
        };
        for (n, &(a, b)) in wires.iter().enumerate() {
            let path = sc::WirePathId::new(uuid::Uuid::from_u128(0x100 + n as u128));
            let edge = sc::WireEdgeId::new(uuid::Uuid::from_u128(0x200 + n as u128));
            sheet.wire_paths.insert(
                path,
                sc::WirePath {
                    id: path,
                    logical_net: None,
                    edges: std::collections::BTreeMap::from([(
                        edge,
                        sc::WireEdge {
                            id: edge,
                            start: end(a),
                            end: end(b),
                        },
                    )]),
                    edge_order: vec![edge],
                },
            );
        }
        sheet
    }

    #[test]
    fn a_loose_wire_has_two_free_ends() {
        use crate::core::Point;
        let sheet = wired_sheet(&[(0, 0), (400, 0)], &[(0, 1)]);
        let ends: HashSet<Point> = free_wire_ends(&sheet).into_iter().collect();
        assert_eq!(ends, HashSet::from([Point::new(0, 0), Point::new(400, 0)]));
    }

    #[test]
    fn a_wire_end_alone_on_a_junction_is_listed() {
        use crate::core as sc;
        // A T whose through wire was deleted: the stem still ends on the dot.
        let mut sheet = wired_sheet(&[(200, 0), (200, 200)], &[(0, 1)]);
        let dot = sc::NodeId::new(uuid::Uuid::from_u128(0xf0));
        sheet.nodes.get_mut(&dot).unwrap().kind = sc::NodeKind::Junction;
        for path in sheet.wire_paths.values_mut() {
            for edge in path.edges.values_mut() {
                for end in [&mut edge.start, &mut edge.end] {
                    if end.anchor == sc::Anchor::Free(dot) {
                        end.anchor = sc::Anchor::Junction(dot);
                    }
                }
            }
        }
        let ends: HashSet<sc::Point> = free_wire_ends(&sheet).into_iter().collect();
        assert!(
            ends.contains(&sc::Point::new(200, 0)),
            "a lone dot joins nothing"
        );
    }

    #[test]
    fn a_stem_ending_on_a_wire_interior_is_listed_until_the_tee_is_joined() {
        use crate::core::Point;
        // Through wire (0,0)-(400,0); stem (200,0)-(200,200) ends on its interior.
        let unjoined = wired_sheet(&[(0, 0), (400, 0), (200, 0), (200, 200)], &[(0, 1), (2, 3)]);
        let ends: HashSet<Point> = free_wire_ends(&unjoined).into_iter().collect();
        assert!(
            ends.contains(&Point::new(200, 0)),
            "core never binds by coincidence: the stem's end touches nothing"
        );
        // Joined: the through wire split at the stem's node.
        let joined = wired_sheet(
            &[(0, 0), (400, 0), (200, 0), (200, 200)],
            &[(0, 2), (2, 1), (2, 3)],
        );
        let ends: HashSet<Point> = free_wire_ends(&joined).into_iter().collect();
        assert_eq!(
            ends,
            HashSet::from([Point::new(0, 0), Point::new(400, 0), Point::new(200, 200)])
        );
    }

    #[test]
    fn free_ends_a_delete_left_on_one_point_are_listed_once() {
        use crate::core::Point;
        // Two wires that both ended on a deleted pin: each end freed onto its
        // own node at the pin's old point.
        let sheet = wired_sheet(&[(0, 0), (-400, 0), (0, 0), (0, 400)], &[(0, 1), (2, 3)]);
        let ends = free_wire_ends(&sheet);
        assert_eq!(ends.iter().filter(|at| **at == Point::new(0, 0)).count(), 1);
    }

    #[test]
    fn a_node_two_wire_ends_share_is_not_a_free_end() {
        use crate::core::Point;
        let sheet = wired_sheet(&[(0, 0), (400, 0), (400, 400)], &[(0, 1), (1, 2)]);
        let ends: HashSet<Point> = free_wire_ends(&sheet).into_iter().collect();
        assert_eq!(
            ends,
            HashSet::from([Point::new(0, 0), Point::new(400, 400)])
        );
    }

    #[test]
    fn a_label_power_port_or_no_connect_flag_closes_a_free_end() {
        use crate::core as sc;
        let mut sheet = wired_sheet(&[(0, 0), (400, 0)], &[(0, 1)]);
        let label = sc::LabelId::new(uuid::Uuid::from_u128(0x301));
        sheet.labels.insert(
            label,
            sc::NetLabel {
                kicad_global_scope: false,
                text_height_nm: None,
                shape: None,
                id: label,
                name: "VIN".into(),
                kind: sc::NetLabelKind::Local,
                position: sc::Point::new(0, 0),
                orientation: sc::Orientation::default(),
            },
        );
        assert_eq!(
            free_wire_ends(&sheet),
            vec![sc::Point::new(400, 0)],
            "the label closes its end"
        );
        let port = sc::PowerPortId::new(uuid::Uuid::from_u128(0x302));
        sheet.power_ports.insert(
            port,
            sc::PowerPort {
                id: port,
                name: "GND".into(),
                position: sc::Point::new(400, 0),
            },
        );
        assert!(
            free_wire_ends(&sheet).is_empty(),
            "the power port closes the other"
        );
        sheet.labels.clear();
        sheet.power_ports.clear();
        let mark = sc::NoConnectId::new(uuid::Uuid::from_u128(0x303));
        sheet.no_connects.insert(
            mark,
            sc::NoConnect {
                id: mark,
                position: sc::Point::new(0, 0),
                anchor: None,
            },
        );
        assert_eq!(
            free_wire_ends(&sheet),
            vec![sc::Point::new(400, 0)],
            "a no-connect flag marks an end open on purpose"
        );
    }

    fn warning_violation(
        code: &str,
        instance_ref: Option<&str>,
        net_name: Option<&str>,
        pin_name: Option<&str>,
    ) -> crate::models::ErcViolation {
        crate::models::ErcViolation {
            code: code.into(),
            severity: crate::models::ErcSeverity::Warning,
            message: format!("{code} marker"),
            detail: None,
            instance_ref: instance_ref.map(str::to_owned),
            net_name: net_name.map(str::to_owned),
            pin_name: pin_name.map(str::to_owned),
        }
    }

    #[test]
    fn stranded_usb_c_markers_sit_on_their_owning_pins_581() {
        let sym = usb_c_stranded_receptacle();
        let pins: Vec<Pos2> = sym
            .pins
            .iter()
            .map(|pin| symbol_pin_world(&sym, pin))
            .collect();
        let mut editor = SchematicEditor {
            symbols: vec![sym],
            ..SchematicEditor::default()
        };
        editor.screen_rect = Some(egui::Rect::from_min_size(
            Pos2::new(360.0, 240.0),
            Vec2::new(900.0, 600.0),
        ));
        editor.viewport.pan = Vec2::new(-1800.0, 720.0);
        editor.viewport.zoom = 2.5;
        assert!(editor.commit_projection());
        refresh_live_erc_markers(&mut editor);

        let markers: Vec<_> = editor
            .erc_markers
            .iter()
            .filter(|marker| marker.code == "ERC_SINGLE_PIN_NET")
            .collect();
        assert_eq!(markers.len(), 12);
        for marker in markers {
            assert!(
                pins.contains(&marker.position),
                "marker {:?} must sit on an owning J1 pin, not a net midpoint or screen point",
                marker.position
            );
        }
        assert!(!editor
            .erc_markers
            .iter()
            .any(|marker| marker.position == Pos2::new(440.0, 320.0)));
    }

    #[test]
    fn marker_follows_owner_pin_in_world_space_under_pan_and_zoom_581() {
        let mut symbol = resistor("R1", 120.0, -80.0);
        symbol.rotation_deg = 90.0;
        symbol.mirror = MirrorMode::X;
        let expected = symbol_pin_world(&symbol, "1");
        let mut editor = SchematicEditor {
            symbols: vec![symbol],
            ..SchematicEditor::default()
        };
        editor
            .wire_segments
            .push(crate::layout::canvas::WireSegment::new(
                Pos2::new(-1200.0, -1200.0),
                Pos2::new(-800.0, -1200.0),
                "SIG",
            ));
        editor.screen_rect = Some(egui::Rect::from_min_size(
            Pos2::new(400.0, 300.0),
            Vec2::new(800.0, 600.0),
        ));
        editor.viewport.pan = Vec2::new(-1500.0, 700.0);
        editor.viewport.zoom = 2.25;
        let violation = warning_violation("ERC_SINGLE_PIN_NET", Some("R1"), Some("SIG"), Some("1"));

        let marker = violation_to_canvas_marker(&violation, &editor).unwrap();
        assert_eq!(marker.position, expected);
        assert_eq!(
            violation_canvas_position(&violation, &editor),
            Some(expected)
        );

        // Pan, zoom and window-size changes do not move a world-space owner pin.
        editor.viewport.pan = Vec2::new(2100.0, -940.0);
        editor.viewport.zoom = 0.5;
        editor.screen_rect = Some(egui::Rect::from_min_size(
            Pos2::new(20.0, 30.0),
            Vec2::new(640.0, 480.0),
        ));
        refresh_markers_from_violations(&mut editor, vec![violation]);
        assert_eq!(editor.erc_markers.len(), 1);
        assert_eq!(editor.erc_markers[0].position, expected);
    }

    #[test]
    fn off_sheet_or_unlocatable_erc_stays_list_only_581() {
        let mut editor = SchematicEditor {
            symbols: vec![resistor("R1", 0.0, 0.0)],
            ..SchematicEditor::default()
        };
        editor
            .wire_segments
            .push(crate::layout::canvas::WireSegment::new(
                Pos2::new(500.0, 0.0),
                Pos2::new(700.0, 0.0),
                "VCC",
            ));
        editor.screen_rect = Some(egui::Rect::from_min_size(
            Pos2::new(320.0, 240.0),
            Vec2::new(800.0, 600.0),
        ));
        editor.viewport.pan = Vec2::new(-900.0, 450.0);
        editor.viewport.zoom = 2.5;

        // A child-sheet owner must not borrow active-sheet copper named VCC.
        let off_sheet = warning_violation("ERC_SINGLE_PIN_NET", Some("R2"), Some("VCC"), Some("1"));
        assert_eq!(violation_canvas_position(&off_sheet, &editor), None);
        assert!(violation_to_canvas_marker(&off_sheet, &editor).is_none());

        // A stale pin name on a known owner is unlocatable, not a fallback dot.
        let stale_pin = warning_violation("ERC_SINGLE_PIN_NET", Some("R1"), Some("VCC"), Some("9"));
        assert_eq!(violation_canvas_position(&stale_pin, &editor), None);
        assert!(violation_to_canvas_marker(&stale_pin, &editor).is_none());

        // Locatable net-only findings still point at active-sheet geometry.
        let net_only = warning_violation("ERC_UNUSED_NET", None, Some("VCC"), None);
        assert_eq!(
            violation_canvas_position(&net_only, &editor),
            Some(Pos2::new(600.0, 0.0))
        );

        // No ids or net name: a panel-row-only warning gets no canvas marker.
        let unlocatable = warning_violation("ERC_MULTI_GROUND_NET", None, None, None);
        assert!(violation_to_canvas_marker(&unlocatable, &editor).is_none());
        refresh_markers_from_violations(&mut editor, vec![unlocatable]);
        assert!(
            editor.erc_markers.is_empty(),
            "unlocatable diagnostics must not invent a screen-derived world point"
        );

        // The same warning is still emitted through the live ERC report path.
        use crate::models::{DocumentNetLabel, NetLabelKind, PinOrientation};
        let mut doc = SchematicDocument::empty();
        for (name, x) in [("GND", 80.0), ("AGND", 320.0)] {
            doc.net_labels.push(DocumentNetLabel {
                kicad_global_scope: false,
                text_height_nm: None,
                shape: None,
                id: uuid::Uuid::new_v4(),
                sheet_id: crate::models::DEFAULT_SHEET_ID.into(),
                position: crate::models::DocumentPoint { x, y: 80.0 },
                name: name.into(),
                kind: NetLabelKind::Local,
                orientation: PinOrientation::Right,
                anchor: None,
            });
        }
        let mut listed = SchematicEditor::default();
        super::super::document::load_document(&mut listed, doc).unwrap();
        refresh_live_erc_markers(&mut listed);
        assert!(collect_erc_violations(&listed)
            .iter()
            .any(|v| v.code == "ERC_MULTI_GROUND_NET"));
        assert!(!listed
            .erc_markers
            .iter()
            .any(|m| m.code == "ERC_MULTI_GROUND_NET"));
    }

    #[test]
    fn real_dangling_wire_ends_still_mark_their_exact_terminals_581() {
        use crate::models::{DocumentPoint, DocumentWireSegment};
        let mut doc = SchematicDocument::empty();
        doc.wire_segments.push(DocumentWireSegment {
            id: uuid::Uuid::new_v4(),
            sheet_id: crate::models::DEFAULT_SHEET_ID.into(),
            start: DocumentPoint { x: 80.0, y: 160.0 },
            end: DocumentPoint { x: 480.0, y: 160.0 },
            net_name: None,
            net_id: None,
            start_pin: None,
            end_pin: None,
            start_hier: None,
            end_hier: None,
        });
        let mut editor = SchematicEditor::default();
        super::super::document::load_document(&mut editor, doc).unwrap();
        editor.screen_rect = Some(egui::Rect::from_min_size(
            Pos2::new(400.0, 260.0),
            Vec2::new(900.0, 600.0),
        ));
        editor.viewport.pan = Vec2::new(-1700.0, 900.0);
        editor.viewport.zoom = 3.0;
        refresh_live_erc_markers(&mut editor);

        let mut marked: Vec<Pos2> = editor
            .erc_markers
            .iter()
            .filter(|marker| marker.code == ERC_FREE_WIRE_END)
            .map(|marker| marker.position)
            .collect();
        marked.sort_by(|a, b| a.x.total_cmp(&b.x).then(a.y.total_cmp(&b.y)));
        assert_eq!(
            marked,
            vec![Pos2::new(80.0, 160.0), Pos2::new(480.0, 160.0)]
        );
        let listed = free_wire_end_erc(&editor);
        assert_eq!(listed.len(), 2);
        assert_eq!(
            collect_erc_violations(&editor)
                .iter()
                .filter(|v| v.code == ERC_FREE_WIRE_END)
                .count(),
            2
        );
        // The raw finding has no owner/net identity; only its explicit free
        // endpoint locates it, so generic marker resolution must not guess.
        assert!(violation_to_canvas_marker(&listed[0].0, &editor).is_none());
    }
}
