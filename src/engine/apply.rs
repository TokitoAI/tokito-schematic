//! Reviewed batch application over the real desktop domain engine.
//!
//! Nothing is persisted here. Hosts atomically compare the resource version and
//! persist the returned document plus command receipt. A failure returns no
//! document, so no partially placed/routed circuit can leak into persistence.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::layout::canvas::{
    effective_pin_layout, snap_symbol_pins_to_grid, snap_world_pos, try_symbol_pin_world,
    NoConnect, PinEndpoint, Sym,
};
use crate::layout::copper::GeneratedNet;
use crate::layout::layout_cleanup::NetPlan;
use crate::models::{ElectricalPinType, SchematicDocument, SchematicEditBatch, SchematicEditOp};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::engine::{
    component_value,
    editor::{document, live_erc},
    SchematicEditor,
};

/// Complete catalog facts resolved by the host, keyed by operation index.
/// A caller may not replace a missing symbol with a generic one. Pin keys,
/// names and orientations retain the catalog convention used by desktop.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResolvedSymbol {
    pub symbol_id: String,
    /// Exact resolved library artifact, retained for offline rendering/export.
    pub library_source: String,
    pub pin_layout: Vec<(String, f32, f32)>,
    pub pin_electrical: HashMap<String, ElectricalPinType>,
    pub fields: BTreeMap<String, String>,
    pub default_value: String,
    pub footprint_ref: Option<String>,
    pub part_id: Option<Uuid>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApplyRejection {
    pub op_index: usize,
    pub reason: String,
}

#[derive(Debug)]
pub struct ApplyResult {
    /// Present only after every selected operation passed and committed.
    pub document: Option<SchematicDocument>,
    pub applied: Vec<usize>,
    pub unchanged: Vec<usize>,
    pub rejected: Vec<ApplyRejection>,
    pub erc: Vec<crate::models::ErcViolation>,
}

pub struct ApplyRequest<'a> {
    pub document: &'a SchematicDocument,
    pub batch: &'a SchematicEditBatch,
    pub selected_indices: &'a [usize],
    pub resolved_symbols: &'a BTreeMap<usize, ResolvedSymbol>,
    pub active_sheet_id: &'a str,
    pub command_id: Uuid,
}

/// Apply to isolated domain state. On any rejected operation, discard the
/// entire staged state and mark the other selected operations rolled back.
const LOCAL_JOIN_BATCH_REFUSAL: &str =
    "No changes applied. This would connect to a Local net on another sheet. Choose a different net name.";

/// Both desktop and hosted batches roll back the entire selection on a Local join.
pub fn local_join_batch_refusal(editor: &SchematicEditor) -> Option<&'static str> {
    editor
        .last_core_error()
        .filter(|error| {
            crate::engine::editor::local_join_guard::is_local_cross_sheet_refusal(error)
        })
        .map(|_| LOCAL_JOIN_BATCH_REFUSAL)
}

fn reviewed_batch_commit_error(editor: &SchematicEditor) -> String {
    local_join_batch_refusal(editor)
        .or_else(|| editor.last_core_error())
        .unwrap_or("Canonical staging rejected")
        .to_owned()
}

pub fn apply_reviewed_batch(request: ApplyRequest<'_>) -> ApplyResult {
    let rejected = |failed: Option<usize>, reason: String| ApplyResult {
        document: None,
        applied: vec![],
        unchanged: vec![],
        erc: vec![],
        rejected: request
            .selected_indices
            .iter()
            .map(|&op_index| ApplyRejection {
                op_index,
                reason: if failed.is_none() || failed == Some(op_index) {
                    reason.clone()
                } else {
                    format!("Batch rolled back: {reason}")
                },
            })
            .collect(),
    };
    if request.selected_indices.is_empty() {
        return rejected(None, "No operations selected".into());
    }
    let selected: HashSet<usize> = request.selected_indices.iter().copied().collect();
    if selected.len() != request.selected_indices.len()
        || selected.iter().any(|i| *i >= request.batch.ops.len())
    {
        return rejected(
            None,
            "Selected operation indices must be unique and in range".into(),
        );
    }
    if !request
        .document
        .sheets
        .iter()
        .any(|s| s.id == request.active_sheet_id)
    {
        return rejected(None, "Active sheet does not exist".into());
    }
    let mut editor = SchematicEditor::default();
    // Routing is a batch phase (layout sees every selected component). Reject
    // interleaved edits rather than silently moving them before earlier wires.
    let mut wiring_started = false;
    for (index, op) in request
        .batch
        .ops
        .iter()
        .enumerate()
        .filter(|(index, _)| selected.contains(index))
    {
        if matches!(
            op,
            SchematicEditOp::ConnectPins { .. } | SchematicEditOp::MarkNoConnect { .. }
        ) {
            wiring_started = true;
        } else if wiring_started {
            return rejected(Some(index), "Unsupported operation order: component/net edits must precede connections and no-connect marks; split dependent edits into a subsequent reviewed batch".into());
        }
    }
    editor.active_sheet_id = request.active_sheet_id.to_string();
    if let Err(error) = document::load_document(&mut editor, request.document.clone()) {
        return rejected(None, error);
    }
    // Pseudo power terminals must reserve references just like real symbols,
    // across every sheet and independent of operation ordering.
    let mut references: HashSet<&str> = request
        .document
        .symbols
        .iter()
        .map(|s| s.ref_des.as_str())
        .collect();
    for &index in request.selected_indices {
        if let SchematicEditOp::AddInstance {
            ref_des,
            part_id,
            symbol_id,
            value,
            ..
        } = &request.batch.ops[index]
        {
            if !references.insert(ref_des) {
                return rejected(Some(index), format!("Duplicate instance {ref_des}"));
            }
            if planned_power_net(ref_des, *part_id, symbol_id.as_deref(), value.as_deref())
                .is_some_and(|name| name.eq_ignore_ascii_case("PWR_FLAG"))
                || symbol_id.as_deref().is_some_and(|id| {
                    id.rsplit(':')
                        .next()
                        .is_some_and(|name| name.eq_ignore_ascii_case("PWR_FLAG"))
                })
            {
                return rejected(Some(index), "PWR_FLAG power-driver semantics are not supported by reviewed batch application; no changes were applied".into());
            }
        }
    }
    let mut movable = HashSet::new();
    let mut connects = Vec::new();
    let mut no_connects = Vec::new();
    let mut power = HashMap::new();
    let mut power_attachments: HashMap<String, Vec<(String, String)>> = HashMap::new();
    let mut applied = Vec::new();
    let mut unchanged = Vec::new();
    for (index, op) in request
        .batch
        .ops
        .iter()
        .enumerate()
        .filter(|(i, _)| selected.contains(i))
    {
        match op {
            SchematicEditOp::ConnectPins { net_name, pins, .. } => {
                connects.push((index, net_name.clone(), pins.clone()));
                continue;
            }
            SchematicEditOp::MarkNoConnect {
                ref_des, pin_name, ..
            } => {
                no_connects.push((index, ref_des.clone(), pin_name.clone()));
                continue;
            }
            SchematicEditOp::AddInstance {
                ref_des,
                part_id,
                symbol_id,
                value,
                ..
            } => {
                if let Some(net) =
                    planned_power_net(ref_des, *part_id, symbol_id.as_deref(), value.as_deref())
                {
                    if power.insert(ref_des.clone(), (index, net)).is_some()
                        || editor.symbols.iter().any(|s| s.ref_des == *ref_des)
                    {
                        return rejected(Some(index), format!("Duplicate instance {ref_des}"));
                    }
                    continue;
                }
            }
            _ => {}
        }
        if let SchematicEditOp::RenameInstance { to_ref_des, .. } = op {
            if power.contains_key(to_ref_des) {
                return rejected(Some(index), format!("Duplicate instance {to_ref_des}"));
            }
        }
        let before = editor.snapshot();
        let mut current = request.document.clone();
        document::export_document(&editor, &HashMap::new(), &mut current);
        if let Err(error) = crate::services::schematic_validate::validate_op(op, &current) {
            return rejected(Some(index), error.to_string());
        }
        if let Err(error) = apply_non_wiring_op(&mut editor, op, index, &request, &mut movable) {
            return rejected(Some(index), error);
        }
        // Export and gesture methods read the canonical core, not just the
        // projection. Publish each staged mutation inside this isolated editor
        // so the next operation sees it. Host persistence remains all-or-none.
        if !editor.commit_projection() {
            return rejected(Some(index), reviewed_batch_commit_error(&editor));
        }
        if editor.snapshot().content_eq(&before) {
            unchanged.push(index);
        } else {
            applied.push(index);
        }
    }
    for (index, net, pins) in &mut connects {
        let mut actual = Vec::new();
        let mut referenced_power = Vec::new();
        for (reference, pin) in pins.iter() {
            if let Some((_, expected_net)) = power.get(reference) {
                if !power_names_match(expected_net, net) {
                    return rejected(
                        Some(*index),
                        format!("Power {reference} is {expected_net}, not {net}"),
                    );
                }
                if pin != "1" {
                    return rejected(Some(*index), format!("Unknown power pin {reference}.{pin}"));
                }
                referenced_power.push(reference.clone());
                continue;
            }
            match canonical_pin(&editor, reference, pin) {
                Ok(key) => actual.push((reference.clone(), key)),
                Err(error) => return rejected(Some(*index), error),
            }
        }
        actual.sort();
        actual.dedup();
        if net.trim().is_empty() || actual.is_empty() {
            return rejected(
                Some(*index),
                "Net requires a name and at least one real pin".into(),
            );
        }
        for reference in referenced_power {
            power_attachments
                .entry(reference)
                .or_default()
                .extend(actual.iter().cloned());
        }
        *pins = actual;
    }
    if request.document.symbols.is_empty()
        && movable.len() > 1
        && !connects
            .iter()
            .any(|(_, _, pins)| pins.iter().map(|(r, _)| r).collect::<HashSet<_>>().len() >= 2)
    {
        return rejected(
            None,
            "Generated schematic places multiple components but connects none of them".into(),
        );
    }
    let plans: Vec<NetPlan> = connects
        .iter()
        .map(|(_, name, pins)| NetPlan {
            name: name.clone(),
            pins: pins.clone(),
        })
        .collect();
    if !movable.is_empty() {
        // A refused layout keeps the parts where they were placed. The page-fit
        // check below still rejects any that now overlap, and then says the
        // layout was refused rather than blaming the page size (tokito#673).
        let layout_refusal = editor
            .cleanup_generated_symbol_layout(Some(&movable), &plans)
            .err();
        if let Some(reason) = &layout_refusal {
            tracing::warn!(%reason, "generated layout refused; parts keep their placed positions");
        }
        let sheet = editor.active_sheet_bounds_world();
        let keepouts: Vec<_> = crate::layout::canvas::title_block_world_rect(sheet)
            .into_iter()
            .collect();
        if !crate::layout::layout_cleanup::generated_layout_is_clear(
            &editor.symbols,
            &movable,
            sheet,
            &keepouts,
        ) {
            return rejected(None, match layout_refusal {
                Some(reason) => format!("Generated components could not be laid out ({reason}) and overlap where they were placed; no changes were applied."),
                None => "Generated components cannot fit clearly on the active drawing page. Choose a larger page or split the proposal; no changes were applied.".into(),
            });
        }
    }
    for (index, reference, pin) in no_connects {
        let key = match canonical_pin(&editor, &reference, &pin) {
            Ok(key) => key,
            Err(error) => return rejected(Some(index), error),
        };
        let sym = editor
            .symbols
            .iter()
            .find(|s| s.ref_des == reference)
            .expect("canonical pin checked");
        let Some(position) = try_symbol_pin_world(sym, &key) else {
            return rejected(
                Some(index),
                format!("Missing geometry for {reference}.{key}"),
            );
        };
        if editor
            .no_connects
            .iter()
            .any(|nc| nc.pos.distance(position) < 0.5)
        {
            unchanged.push(index);
        } else {
            editor.no_connects.push(NoConnect {
                id: Uuid::new_v5(
                    &request.command_id,
                    format!("no-connect:{index}").as_bytes(),
                ),
                pos: position,
            });
            applied.push(index);
        }
    }
    let nets: Vec<GeneratedNet> = connects
        .iter()
        .map(|(_, name, pins)| GeneratedNet {
            name: name.clone(),
            endpoints: pins
                .iter()
                .map(|(r, p)| {
                    let sym = editor
                        .symbols
                        .iter()
                        .find(|s| s.ref_des == *r)
                        .expect("canonical pin checked");
                    PinEndpoint::of(sym, p.clone())
                })
                .collect(),
        })
        .collect();
    let connected = editor.route_generated_nets(nets);
    let warnings = editor.take_generated_warnings();
    if !warnings.is_empty() {
        return rejected(None, format!("Routing refused: {}", warnings.join("; ")));
    }
    if !editor.commit_projection() {
        return rejected(None, reviewed_batch_commit_error(&editor));
    }
    // Router counts mean hops for copper and pins for named terminals. Neither
    // is proof of connectivity: validate every requested pin against the
    // committed graph, including retries that created no new geometry.
    for ((index, name, pins), count) in connects.iter().zip(connected) {
        let mut expected_id = None;
        for pin in pins {
            let Some(id) = editor.connectivity_pin_net.get(pin) else {
                return rejected(
                    Some(*index),
                    format!("Net {name}: {}.{} is not connected", pin.0, pin.1),
                );
            };
            if expected_id.is_some_and(|expected| expected != *id)
                || !editor
                    .connectivity_net_names
                    .get(id)
                    .is_some_and(|actual| actual == name || power_names_match(actual, name))
            {
                return rejected(
                    Some(*index),
                    format!(
                        "Net {name}: {}.{} did not join the requested net",
                        pin.0, pin.1
                    ),
                );
            }
            expected_id = Some(*id);
        }
        if count == 0 {
            unchanged.push(*index);
        } else {
            applied.push(*index);
        }
    }
    for (reference, (index, net)) in power {
        let attached = power_attachments.get(&reference).and_then(|pins| {
            editor.power_symbols.iter().find(|terminal| {
                power_names_match(&terminal.name, &net)
                    && terminal.anchor.as_ref().is_some_and(|anchor| {
                        pins.contains(&(anchor.pin.ref_des.clone(), anchor.pin.pin_name.clone()))
                    })
            })
        });
        let Some(terminal) = attached else {
            return rejected(
                Some(index),
                format!("Power terminal {reference} ({net}) was not attached to a requested pin"),
            );
        };
        if request
            .document
            .power_symbols
            .iter()
            .any(|existing| existing.id == terminal.id)
        {
            unchanged.push(index);
        } else {
            applied.push(index);
        }
    }
    live_erc::refresh_live_erc_markers(&mut editor);
    let mut output = request.document.clone();
    document::export_document(&editor, &HashMap::new(), &mut output);
    for index in &applied {
        if let Some(symbol) = request.resolved_symbols.get(index) {
            if output
                .symbols
                .iter()
                .any(|placed| placed.symbol_id.as_deref() == Some(&symbol.symbol_id))
            {
                output
                    .lib_symbols
                    .insert(symbol.symbol_id.clone(), symbol.library_source.clone());
            }
        }
    }
    if let Err(error) = crate::services::schematic_validate::validate_document_geometry(&output) {
        return rejected(None, error.to_string());
    }
    // The persisted/exported graph is the acceptance boundary, not merely the
    // router's pre-export projection. Naming-anchor materialization and v2
    // normalization must not turn a reviewed signal into another net (#1000).
    let graph = output.to_replace_schematic().0;
    for (index, name, pins) in &connects {
        for (reference, pin) in pins {
            if !graph.pins.iter().any(|actual| {
                actual.instance_ref == *reference
                    && actual.pin_name == *pin
                    && (actual.net_name == *name || power_names_match(&actual.net_name, name))
            }) {
                return rejected(Some(*index), format!(
                    "Net {name}: {reference}.{pin} did not retain the requested connection in the persisted document; no changes were applied"
                ));
            }
        }
    }
    let erc = match live_erc::collect_document_erc(&output) {
        Ok(erc) => erc,
        Err(error) => return rejected(None, format!("Document ERC could not complete: {error}")),
    };
    applied.sort_unstable();
    applied.dedup();
    unchanged.sort_unstable();
    ApplyResult {
        document: Some(output),
        applied,
        unchanged,
        rejected: vec![],
        erc,
    }
}

fn apply_non_wiring_op(
    editor: &mut SchematicEditor,
    op: &SchematicEditOp,
    index: usize,
    request: &ApplyRequest<'_>,
    movable: &mut HashSet<String>,
) -> Result<(), String> {
    match op {
        SchematicEditOp::AddInstance {
            ref_des,
            part_id,
            symbol_id,
            value,
            position,
            rotation,
            ..
        } => {
            let resolved = require_symbol(request, index, *part_id, symbol_id.as_deref())?;
            let prefix: String = ref_des
                .chars()
                .take_while(|c| c.is_ascii_alphabetic())
                .collect();
            let value = component_value::normalize_component_value(
                &prefix,
                value.as_deref().unwrap_or(&resolved.default_value),
            )?;
            let mut sym = Sym {
                uid: Uuid::new_v5(&request.command_id, format!("instance:{index}").as_bytes()),
                ref_des: ref_des.clone(),
                part_id: *part_id,
                pos: snap_world_pos(egui::pos2(position.x as f32, position.y as f32)),
                rotation_deg: *rotation as f32,
                mirror: crate::models::MirrorMode::None,
                pins: resolved
                    .pin_layout
                    .iter()
                    .map(|(p, _, _)| p.clone())
                    .collect(),
                footprint_ref: resolved.footprint_ref.clone(),
                symbol_id: Some(resolved.symbol_id.clone()),
                pin_layout: resolved.pin_layout.clone(),
                pin_electrical: resolved.pin_electrical.clone(),
                value,
                fields: resolved.fields.clone(),
            };
            // A placement with a part makes a link: stamp it (BOM decision
            // table, `crate::services::bom_sync`).
            if let Some(part_id) = part_id {
                crate::services::bom_sync::stamp_new_link(&mut sym.fields, *part_id);
            }
            snap_symbol_pins_to_grid(&mut sym);
            editor.symbols.push(sym);
            movable.insert(ref_des.clone());
        }
        SchematicEditOp::RemoveInstance { ref_des, .. } => {
            if !editor.remove_symbol_by_refdes(ref_des) {
                return Err(format!("Could not remove {ref_des}"));
            }
        }
        SchematicEditOp::MoveInstance {
            ref_des, dx, dy, ..
        } => {
            if !editor.move_symbol_by_delta(ref_des, egui::vec2(*dx as f32, *dy as f32)) {
                return Err(format!("Could not move {ref_des}"));
            }
        }
        SchematicEditOp::RotateInstance {
            ref_des, degrees, ..
        } => {
            if !editor.rotate_symbol_by_delta(ref_des, *degrees as f32) {
                return Err(format!("Could not rotate {ref_des}"));
            }
        }
        SchematicEditOp::DisconnectPin {
            ref_des, pin_name, ..
        } => {
            let pin = canonical_pin(editor, ref_des, pin_name)?;
            editor.disconnect_pin(ref_des, &pin);
        }
        SchematicEditOp::RenameNet { from, to, .. } => {
            if from.trim() != to.trim() && !editor.rename_net_in_place(from, to) {
                return Err(format!("Could not rename net {from} to {to}"));
            }
        }
        SchematicEditOp::RenameInstance {
            from_ref_des,
            to_ref_des,
            ..
        } => {
            if from_ref_des != to_ref_des
                && !editor.rename_symbol_in_batch(from_ref_des, to_ref_des)
            {
                return Err(format!("Could not rename {from_ref_des} to {to_ref_des}"));
            }
        }
        SchematicEditOp::SetInstanceField {
            ref_des,
            field,
            value,
            ..
        } => {
            let sym = editor
                .symbols
                .iter_mut()
                .find(|s| s.ref_des == *ref_des)
                .ok_or_else(|| format!("Unknown instance {ref_des}"))?;
            let prefix: String = ref_des
                .chars()
                .take_while(|c| c.is_ascii_alphabetic())
                .collect();
            match component_value::normalize_instance_field(&prefix, field, value)? {
                component_value::InstanceFieldUpdate::Value(value) => sym.value = value,
                component_value::InstanceFieldUpdate::Footprint(value) => sym.footprint_ref = value,
                component_value::InstanceFieldUpdate::Custom { key, value } => {
                    if let Some(value) = value {
                        sym.fields.insert(key, value);
                    } else {
                        sym.fields.remove(&key);
                    }
                }
            }
        }
        SchematicEditOp::SwapPart {
            ref_des,
            new_part_id,
            ..
        } => {
            let resolved = require_symbol(request, index, Some(*new_part_id), None)?;
            let sym = editor
                .symbols
                .iter()
                .find(|s| s.ref_des == *ref_des)
                .ok_or_else(|| format!("Unknown instance {ref_des}"))?;
            // Existing pin identities must survive replacement; no rewiring by position.
            if sym
                .pins
                .iter()
                .any(|pin| !resolved.pin_layout.iter().any(|(p, _, _)| p == pin))
            {
                return Err(format!("Replacement for {ref_des} lacks existing pins"));
            }
            let uid = sym.uid;
            editor.prepare_wires_for_symbol_move(&HashSet::from([uid]));
            let sym = editor
                .symbols
                .iter_mut()
                .find(|s| s.ref_des == *ref_des)
                .expect("checked");
            sym.part_id = Some(*new_part_id);
            sym.symbol_id = Some(resolved.symbol_id.clone());
            sym.pin_layout = resolved.pin_layout.clone();
            sym.pins = resolved
                .pin_layout
                .iter()
                .map(|(p, _, _)| p.clone())
                .collect();
            sym.pin_electrical = resolved.pin_electrical.clone();
            sym.fields.retain(|key, _| !key.starts_with("tokito_pin_"));
            sym.fields.extend(resolved.fields.clone());
            // A new choice: the next save keeps it over stale MPN fields and
            // rewrites them to the new part (BOM v2).
            crate::services::bom_sync::stamp_new_link(&mut sym.fields, *new_part_id);
            sym.value = resolved.default_value.clone();
            sym.footprint_ref = resolved.footprint_ref.clone();
            snap_symbol_pins_to_grid(sym);
            editor.sync_wires_after_symbol_move();
            editor.finish_symbol_replacement(ref_des);
        }
        SchematicEditOp::ConnectPins { .. } | SchematicEditOp::MarkNoConnect { .. } => {
            unreachable!("deferred wiring")
        }
    }
    if let Some(error) = editor.last_core_error() {
        return Err(error.into());
    }
    Ok(())
}

fn require_symbol<'a>(
    request: &'a ApplyRequest<'_>,
    index: usize,
    part_id: Option<Uuid>,
    symbol_id: Option<&str>,
) -> Result<&'a ResolvedSymbol, String> {
    let s = request
        .resolved_symbols
        .get(&index)
        .ok_or_else(|| format!("Operation {index} has no resolved catalog symbol"))?;
    if s.symbol_id.trim().is_empty()
        || s.pin_layout.is_empty()
        || s.part_id != part_id
        || symbol_id.is_some_and(|id| id != s.symbol_id)
    {
        return Err("Resolved catalog symbol does not match the requested part/symbol".into());
    }
    let mut keys = HashSet::new();
    for (pin, x, y) in &s.pin_layout {
        if pin.trim().is_empty()
            || !x.is_finite()
            || !y.is_finite()
            || !keys.insert(pin)
            || !s.pin_electrical.contains_key(pin)
        {
            return Err("Catalog symbol has incomplete, duplicate or invalid pin facts".into());
        }
    }
    let library = crate::symbol_format::SymbolLibFile::parse(&s.library_source)
        .map_err(|_| "Catalog symbol artifact is invalid")?;
    if library.symbols().len() != 1 {
        return Err("Catalog artifact must contain exactly one flattened symbol".into());
    }
    let parsed = library
        .symbols()
        .first()
        .ok_or("Catalog symbol artifact is empty")?;
    // Catalog artifacts use the short name; KiCad-embedded blocks may use the
    // full library identity. Generated namespaces can contain multiple colons.
    let short_name = s.symbol_id.rsplit(':').next().unwrap_or(&s.symbol_id);
    if parsed.extends.is_some() || (parsed.name != short_name && parsed.name != s.symbol_id) {
        return Err(
            "Catalog artifact must be flattened and match the exact symbol identity".into(),
        );
    }
    // Desktop placement excludes hidden pins; the retained artifact still
    // contains them for rendering/export. Compare the same visible projection.
    let visible: Vec<_> = parsed.pins.iter().filter(|pin| !pin.hidden).collect();
    let source_keys: HashSet<_> = visible.iter().map(|pin| pin.key()).collect();
    if source_keys.len() != keys.len() || keys.iter().any(|key| !source_keys.contains(key.as_str()))
    {
        return Err("Catalog symbol artifact does not match resolved pin identities".into());
    }
    let scale = crate::layout::canvas::sch_world_per_mm();
    for pin in visible {
        let (_, x, y) = s
            .pin_layout
            .iter()
            .find(|(key, _, _)| key == pin.key())
            .expect("keys checked");
        if *x != (pin.x * scale).round()
            || *y != (pin.y * scale).round()
            || s.pin_electrical.get(pin.key())
                != Some(&electrical_pin_type_from_symbol_format(pin.electrical))
        {
            return Err(
                "Catalog symbol artifact does not match resolved pin geometry/electrical facts"
                    .into(),
            );
        }
    }
    if request
        .document
        .lib_symbols
        .get(&s.symbol_id)
        .is_some_and(|existing| existing != &s.library_source)
    {
        return Err("Catalog artifact changed for an embedded symbol; explicit revision migration is required".into());
    }
    if request
        .selected_indices
        .iter()
        .filter_map(|index| request.resolved_symbols.get(index))
        .any(|other| other.symbol_id == s.symbol_id && other.library_source != s.library_source)
    {
        return Err("Batch resolves conflicting artifacts for the same symbol identity".into());
    }
    Ok(s)
}

fn canonical_pin(
    editor: &SchematicEditor,
    reference: &str,
    requested: &str,
) -> Result<String, String> {
    let sym = editor
        .symbols
        .iter()
        .find(|s| s.ref_des == reference)
        .ok_or_else(|| format!("Unknown instance {reference}"))?;
    if sym.pins.iter().any(|p| p == requested)
        && sym.pin_layout.iter().any(|(p, _, _)| p == requested)
    {
        let stack = stack_members(sym, requested);
        return Ok(stack_pin(editor, reference, Some(requested), &stack).into());
    }
    let matches: Vec<_> = sym
        .pins
        .iter()
        .filter(|pin| {
            sym.fields
                .get(&format!("tokito_pin_name:{pin}"))
                .is_some_and(|name| name.trim().eq_ignore_ascii_case(requested.trim()))
        })
        .collect();
    // Several matches are fine only when they are all one stacked group.
    if let Some(first) = matches.first() {
        let stack = stack_members(sym, first);
        if matches.iter().all(|pin| stack.contains(&pin.as_str())) {
            let chosen = stack_pin(editor, reference, None, &stack);
            if sym.pin_layout.iter().any(|(p, _, _)| p == chosen) {
                return Ok(chosen.into());
            }
        }
    }
    Err(format!("Unknown or ambiguous pin {reference}.{requested}"))
}

/// `pin`'s stack, in `sym.pins` order: the pins with its position and name, or
/// `pin` alone when it has no name or no geometry. Stacked pins are one
/// electrical node, and the saved document joins them
/// (`normalize_stacked_pin_nets`), so the engine wires and checks one of them.
fn stack_members<'a>(sym: &'a Sym, pin: &'a str) -> Vec<&'a str> {
    // The layout the router and the saved document use: a corrupt one is
    // spread apart, and then nothing is stacked.
    let layout = effective_pin_layout(sym);
    let node = |key: &str| {
        let name = sym.fields.get(&format!("tokito_pin_name:{key}"))?.trim();
        let (_, x, y) = layout.iter().find(|(p, _, _)| p == key)?;
        (!name.is_empty()).then(|| (*x, *y, name.to_ascii_lowercase()))
    };
    let Some(wanted) = node(pin) else {
        return vec![pin];
    };
    sym.pins
        .iter()
        .map(String::as_str)
        .filter(|key| node(key).as_ref() == Some(&wanted))
        .collect()
}

/// The pin of a stack to use: the requested one if it is wired, else the first
/// wired member, else the first. Wired means another pin shares its net, or the
/// net has a name (a label or power symbol, whose other pins may be on another
/// sheet); every pin has a net entry, even a lone one. `stack` is never empty.
fn stack_pin<'a>(
    editor: &SchematicEditor,
    reference: &str,
    requested: Option<&'a str>,
    stack: &[&'a str],
) -> &'a str {
    let nets = &editor.connectivity_pin_net;
    let wired = |pin: &&str| {
        nets.get(&(reference.to_string(), pin.to_string()))
            .is_some_and(|net| {
                editor.connectivity_net_names.contains_key(net)
                    || nets.values().filter(|other| *other == net).count() > 1
            })
    };
    requested
        .into_iter()
        .chain(stack.iter().copied())
        .find(wired)
        .unwrap_or(stack[0])
}

fn planned_power_net(
    reference: &str,
    part: Option<Uuid>,
    symbol: Option<&str>,
    value: Option<&str>,
) -> Option<String> {
    if part.is_some() {
        return None;
    }
    let name = symbol
        .and_then(|s| {
            s.strip_prefix("power:")
                .or_else(|| s.strip_prefix("aux:Power_"))
                .or_else(|| s.strip_prefix("aux:power_"))
        })
        .or_else(|| {
            reference
                .trim()
                .to_ascii_uppercase()
                .starts_with("PWR")
                .then_some(value)
                .flatten()
        })?;
    (!name.trim().is_empty()).then(|| name.trim().to_string())
}

fn power_names_match(a: &str, b: &str) -> bool {
    match (
        component_value::normalize_power_name(a),
        component_value::normalize_power_name(b),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => a.trim().eq_ignore_ascii_case(b.trim()),
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod erc_fixture {
    use super::*;
    use crate::models::{Position, DEFAULT_SHEET_ID};

    pub(super) fn add(reference: &str) -> SchematicEditOp {
        SchematicEditOp::AddInstance {
            ref_des: reference.into(),
            part_id: None,
            symbol_id: Some("Device:R".into()),
            value: Some("10k".into()),
            position: Position { x: 0.0, y: 0.0 },
            rotation: 0.0,
            summary: "Add resistor".into(),
        }
    }

    pub(super) fn resistor() -> ResolvedSymbol {
        ResolvedSymbol {
            symbol_id: "Device:R".into(),
            library_source: r#"(kicad_symbol_lib (version 20211014) (generator "fixture")
                (symbol "R" (symbol "R_1_1"
                    (pin passive line (at 0 2.54 270) (length 1.27) (name "~") (number "1"))
                    (pin passive line (at 0 -2.54 90) (length 1.27) (name "~") (number "2")))))"#
                .into(),
            pin_layout: vec![("1".into(), 0.0, -80.0), ("2".into(), 0.0, 80.0)],
            pin_electrical: HashMap::from([
                ("1".into(), ElectricalPinType::Passive),
                ("2".into(), ElectricalPinType::Passive),
            ]),
            fields: BTreeMap::new(),
            default_value: "10k".into(),
            footprint_ref: None,
            part_id: None,
        }
    }

    /// A USB-C style part: VBUS and GND are stacked (same position, same
    /// name), plus a lone shield pin and two same-named pins that are apart.
    pub(super) fn stacked_connector() -> ResolvedSymbol {
        test_connector(&[
            ("A4", "VBUS", -7.62, 5.08),
            ("A9", "VBUS", -7.62, 5.08),
            ("B4", "VBUS", -7.62, 5.08),
            ("B9", "VBUS", -7.62, 5.08),
            ("A1", "GND", -7.62, -5.08),
            ("A12", "GND", -7.62, -5.08),
            ("S1", "SHIELD", -7.62, -10.16),
            ("X1", "NC2", -7.62, 0.0),
            ("X2", "NC2", -7.62, -2.54),
        ])
    }

    /// A "TestConn" symbol from `(key, name, x_mm, y_mm)` pins.
    pub(super) fn test_connector(pins: &[(&str, &str, f32, f32)]) -> ResolvedSymbol {
        let body: String = pins
            .iter()
            .map(|(key, name, x, y)| {
                format!(
                    r#"(pin passive line (at {x} {y} 0) (length 2.54) (name "{name}") (number "{key}"))"#
                )
            })
            .collect();
        let scale = crate::layout::canvas::sch_world_per_mm();
        ResolvedSymbol {
            symbol_id: "Device:TestConn".into(),
            library_source: format!(
                r#"(kicad_symbol_lib (version 20211014) (generator "fixture")
                (symbol "TestConn" (symbol "TestConn_1_1" {body})))"#
            ),
            pin_layout: pins
                .iter()
                .map(|(key, _, x, y)| ((*key).into(), (x * scale).round(), (-y * scale).round()))
                .collect(),
            pin_electrical: pins
                .iter()
                .map(|(key, ..)| ((*key).into(), ElectricalPinType::Passive))
                .collect(),
            fields: pins
                .iter()
                .map(|(key, name, ..)| (format!("tokito_pin_name:{key}"), (*name).into()))
                .collect(),
            default_value: "TestConn".into(),
            footprint_ref: None,
            part_id: None,
        }
    }

    pub(super) fn add_connector() -> SchematicEditOp {
        let mut connector = add("J1");
        if let SchematicEditOp::AddInstance {
            symbol_id, value, ..
        } = &mut connector
        {
            *symbol_id = Some("Device:TestConn".into());
            *value = None;
        }
        connector
    }

    #[cfg(test)]
    pub(super) fn apply_stacked(net: &str, pins: &[(&str, &str)]) -> ApplyResult {
        apply_connector(stacked_connector(), net, pins)
    }

    pub(super) fn apply_connector(
        symbol: ResolvedSymbol,
        net: &str,
        pins: &[(&str, &str)],
    ) -> ApplyResult {
        let connector = add_connector();
        apply(
            vec![
                connector,
                add("R1"),
                SchematicEditOp::ConnectPins {
                    net_name: net.into(),
                    pins: pins
                        .iter()
                        .map(|(r, p)| ((*r).into(), (*p).into()))
                        .collect(),
                    summary: "wire".into(),
                },
            ],
            BTreeMap::from([(0, symbol), (1, resistor())]),
        )
    }

    pub(super) fn apply(
        ops: Vec<SchematicEditOp>,
        resolved_symbols: BTreeMap<usize, ResolvedSymbol>,
    ) -> ApplyResult {
        let document = SchematicDocument::empty();
        let batch = SchematicEditBatch {
            ops,
            ..Default::default()
        };
        let selected: Vec<_> = (0..batch.ops.len()).collect();
        apply_reviewed_batch(ApplyRequest {
            document: &document,
            batch: &batch,
            selected_indices: &selected,
            resolved_symbols: &resolved_symbols,
            active_sheet_id: DEFAULT_SHEET_ID,
            command_id: Uuid::from_u128(123),
        })
    }

    pub fn usb(by_name: bool) -> ApplyResult {
        let connector = add_connector();
        let connect = |net: &str, keys: &[&str], resistor: &str| {
            let pads = if by_name { vec![net] } else { keys.to_vec() };
            SchematicEditOp::ConnectPins {
                net_name: net.into(),
                pins: pads
                    .into_iter()
                    .map(|key| ("J1".into(), key.into()))
                    .chain([("R1".into(), resistor.into())])
                    .collect(),
                summary: "wire".into(),
            }
        };
        apply(
            vec![
                connector,
                add("R1"),
                connect("VBUS", &["A4", "A9", "B4", "B9"], "1"),
                connect("GND", &["A1", "A12"], "2"),
            ],
            BTreeMap::from([(0, stacked_connector()), (1, resistor())]),
        )
    }

    pub fn collision() -> ApplyResult {
        // R1.2 is isolated and receives a generated name. The explicit N$1
        // on the connected pins must be reserved during serialization.
        apply_connector(
            test_connector(&[("A1", "GND", -7.62, 5.08), ("A12", "GND", -7.62, 5.08)]),
            "N$1",
            &[("J1", "A1"), ("J1", "A12"), ("R1", "1")],
        )
    }

    pub fn driven_collision(attach: bool) -> SchematicDocument {
        let mut doc = collision().document.unwrap();
        for sym in &mut doc.symbols {
            for pin in &mut sym.pins {
                pin.electrical_type = if pin.identity_key() == "1" {
                    ElectricalPinType::Output
                } else {
                    ElectricalPinType::Input
                };
            }
        }
        if attach {
            let r = doc.symbols.iter().find(|s| s.ref_des == "R1").unwrap();
            let pin = r.pins.iter().find(|p| p.identity_key() == "2").unwrap();
            let mut driver = r.clone();
            driver.id = Uuid::from_u128(987);
            driver.ref_des = "U1".into();
            driver.pins = vec![pin.clone()];
            driver.pins[0].electrical_type = ElectricalPinType::Output;
            driver.position.x += 400.;
            let anchor = |s: &crate::models::DocumentSymbol| {
                Some(crate::models::DocumentPinAnchor {
                    symbol_id: Some(s.id),
                    ref_des: s.ref_des.clone(),
                    pin_name: "2".into(),
                })
            };
            doc.wire_segments.push(crate::models::DocumentWireSegment {
                id: Uuid::from_u128(988),
                sheet_id: DEFAULT_SHEET_ID.into(),
                start: r.absolute_pin_position(pin),
                end: driver.absolute_pin_position(pin),
                start_pin: anchor(r),
                end_pin: anchor(&driver),
                net_id: None,
                net_name: None,
                start_hier: None,
                end_hier: None,
            });
            doc.symbols.push(driver);
        }
        doc
    }

    pub fn check_usb(doc: &SchematicDocument) {
        let graph = doc.to_replace_schematic().0;
        let usb = doc.symbols.iter().find(|s| s.ref_des == "J1").unwrap();
        for (key, name) in [
            ("A4", "VBUS"),
            ("A9", "VBUS"),
            ("B4", "VBUS"),
            ("B9", "VBUS"),
            ("A1", "GND"),
            ("A12", "GND"),
        ] {
            let pad = usb
                .pins
                .iter()
                .find(|p| p.key.as_deref() == Some(key))
                .unwrap();
            assert_eq!(
                (pad.number.as_deref(), pad.name.as_str()),
                (Some(key), name)
            );
            assert!(graph
                .pins
                .iter()
                .any(|p| p.instance_ref == "J1" && p.pin_name == key && p.net_name == name));
        }
        for (key, name) in [("1", "VBUS"), ("2", "GND")] {
            assert!(graph
                .pins
                .iter()
                .any(|p| p.instance_ref == "R1" && p.pin_name == key && p.net_name == name));
        }
    }

    pub fn check_collision(doc: &SchematicDocument) {
        let graph = doc.to_replace_schematic().0;
        let mut pins: Vec<_> = graph
            .pins
            .iter()
            .map(|p| {
                (
                    p.instance_ref.as_str(),
                    p.pin_name.as_str(),
                    p.net_name.as_str(),
                )
            })
            .collect();
        pins.sort_unstable();
        assert_eq!(
            pins,
            [
                ("J1", "A1", "N$1"),
                ("J1", "A12", "N$1"),
                ("R1", "1", "N$1"),
                ("R1", "2", "N$2"),
            ]
        );

        let mut editor = SchematicEditor::default();
        document::load_document(&mut editor, doc.clone()).unwrap();
        let id = |reference: &str, key: &str| {
            editor.connectivity_pin_net[&(reference.into(), key.into())]
        };
        assert_eq!(id("J1", "A1"), id("R1", "1"));
        assert_ne!(id("R1", "1"), id("R1", "2"));
        assert_eq!(editor.connectivity_net_names[&id("R1", "1")], "N$1");
        assert!(!editor.connectivity_net_names.contains_key(&id("R1", "2")));

        // Live ERC resolves the stacked A12 pad onto the net anchored at A1.
        let findings = live_erc::collect_erc_violations(&editor);
        let single_pin_nets: Vec<_> = findings
            .iter()
            .filter(|v| v.code == "ERC_SINGLE_PIN_NET")
            .map(|v| (v.instance_ref.as_deref(), v.pin_name.as_deref()))
            .collect();
        assert_eq!(single_pin_nets, [(Some("R1"), Some("2"))]);
    }
}

fn electrical_pin_type_from_symbol_format(
    p: crate::symbol_format::PinElectrical,
) -> ElectricalPinType {
    use crate::symbol_format::PinElectrical as P;
    match p {
        P::Input => ElectricalPinType::Input,
        P::Output => ElectricalPinType::Output,
        P::Bidirectional => ElectricalPinType::Bidirectional,
        P::TriState => ElectricalPinType::TriState,
        P::Passive => ElectricalPinType::Passive,
        P::PowerIn => ElectricalPinType::PowerIn,
        P::PowerOut => ElectricalPinType::PowerOut,
        P::OpenCollector => ElectricalPinType::OpenCollector,
        P::OpenEmitter => ElectricalPinType::OpenEmitter,
        P::NoConnect => ElectricalPinType::NoConnect,
        P::Free | P::Unspecified => ElectricalPinType::Unspecified,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Position, DEFAULT_SHEET_ID};

    use super::erc_fixture::*;

    #[test]
    fn stacked_receipt_and_live_erc_1721() {
        for by_name in [false, true] {
            let result = usb(by_name);
            let doc = result.document.unwrap();
            check_usb(&doc);
            let mut editor = SchematicEditor::default();
            document::load_document(&mut editor, doc.clone()).unwrap();
            for findings in [result.erc, live_erc::collect_erc_violations(&editor)] {
                let mut pins: Vec<_> = findings
                    .iter()
                    .filter(|v| v.code == "ERC_SINGLE_PIN_NET")
                    .map(|v| {
                        (
                            v.instance_ref.as_deref().unwrap(),
                            v.pin_name.as_deref().unwrap(),
                        )
                    })
                    .collect();
                pins.sort();
                assert_eq!(pins, [("J1", "S1"), ("J1", "X1"), ("J1", "X2")]);
            }
        }
    }

    #[test]
    fn stacked_collision_receipt_1721() {
        let result = collision();
        let mut doc = result.document.unwrap();
        let r = doc.symbols.iter().find(|s| s.ref_des == "R1").unwrap();
        let position =
            r.absolute_pin_position(r.pins.iter().find(|p| p.identity_key() == "1").unwrap());
        doc.power_symbols.push(crate::models::DocumentPowerSymbol {
            id: Uuid::from_u128(990),
            sheet_id: DEFAULT_SHEET_ID.into(),
            name: "N$1".into(),
            position,
            anchor: None,
        });
        check_collision(&doc);
        for findings in [result.erc, live_erc::collect_document_erc(&doc).unwrap()] {
            let pins: Vec<_> = findings
                .iter()
                .filter(|v| v.code == "ERC_SINGLE_PIN_NET")
                .map(|v| (v.instance_ref.as_deref(), v.pin_name.as_deref()))
                .collect();
            assert_eq!(pins, [(Some("R1"), Some("2"))]);
        }
        let r = doc.symbols.iter_mut().find(|s| s.ref_des == "R1").unwrap();
        for pin in &mut r.pins {
            pin.electrical_type = ElectricalPinType::PowerIn;
        }
        let (_, _, full) = crate::services::schematic_validate::document_erc(&doc, true);
        let undriven: Vec<_> = full
            .iter()
            .filter(|v| v.code == "ERC_POWER_IN_NO_DRIVER")
            .map(|v| (v.instance_ref.as_deref(), v.pin_name.as_deref()))
            .collect();
        assert_eq!(undriven, [(Some("R1"), Some("2"))]);
    }

    #[test]
    fn only_the_output_on_the_same_net_drives_an_input_1721() {
        for attach in [false, true] {
            let doc = driven_collision(attach);
            if !attach {
                check_collision(&doc);
            }
            let (body, diagnostics, findings) =
                crate::services::schematic_validate::document_erc(&doc, true);
            assert!(diagnostics.is_empty(), "{diagnostics:?}");
            assert_eq!(body.pins.len(), if attach { 5 } else { 4 });
            let inputs: Vec<_> = findings
                .iter()
                .filter(|v| v.code == "ERC_INPUT_NOT_DRIVEN")
                .map(|v| v.net_name.as_deref().unwrap())
                .collect();
            if attach {
                assert!(inputs.is_empty());
                assert!(!findings.iter().any(|v| matches!(
                    v.code.as_str(),
                    "ERC_SINGLE_PIN_NET" | "ERC_OUTPUT_CONFLICT" | "ERC_PIN_CONFLICT"
                )));
            } else {
                assert_eq!(inputs, ["N$2"]);
            }
        }
    }

    /// Two differently named pins on one spot make the layout corrupt, so the
    /// router and the saved document spread the pins apart and the VBUS stack
    /// is no longer one node.
    #[test]
    fn a_spread_layout_never_leaves_a_stacked_pin_floating() {
        let symbol = test_connector(&[
            ("A4", "VBUS", -7.62, 5.08),
            ("A9", "VBUS", -7.62, 5.08),
            ("D1", "DP", -7.62, -5.08),
            ("D2", "DN", -7.62, -5.08),
        ]);
        let result = apply_connector(symbol, "VBUS", &[("J1", "A4"), ("J1", "A9"), ("R1", "1")]);
        assert!(result.rejected.is_empty(), "{:?}", result.rejected);
        let graph = result
            .document
            .expect("routed document")
            .to_replace_schematic()
            .0;
        for pin in ["A4", "A9"] {
            assert!(
                graph
                    .pins
                    .iter()
                    .any(|p| p.instance_ref == "J1" && p.pin_name == pin && p.net_name == "VBUS"),
                "J1.{pin} is floating: {:?}",
                graph.pins
            );
        }
    }

    /// J1 (the stacked connector), R1 and R2 placed by an earlier batch, with
    /// no J1 pin wired. R1.2 and R2.2 are joined only because a first batch
    /// must connect something.
    fn placed_connector() -> SchematicDocument {
        let connector = add_connector();
        let result = apply(
            vec![
                connector,
                add("R1"),
                add("R2"),
                SchematicEditOp::ConnectPins {
                    net_name: "AUX".into(),
                    pins: vec![("R1".into(), "2".into()), ("R2".into(), "2".into())],
                    summary: "wire".into(),
                },
            ],
            BTreeMap::from([(0, stacked_connector()), (1, resistor()), (2, resistor())]),
        );
        assert!(result.rejected.is_empty(), "{:?}", result.rejected);
        result.document.expect("placed document")
    }

    fn connect(document: &SchematicDocument, net: &str, pins: &[(&str, &str)]) -> ApplyResult {
        let batch = SchematicEditBatch {
            ops: vec![SchematicEditOp::ConnectPins {
                net_name: net.into(),
                pins: pins
                    .iter()
                    .map(|(r, p)| ((*r).into(), (*p).into()))
                    .collect(),
                summary: "wire".into(),
            }],
            ..Default::default()
        };
        apply_reviewed_batch(ApplyRequest {
            document,
            batch: &batch,
            selected_indices: &[0],
            resolved_symbols: &BTreeMap::new(),
            active_sheet_id: DEFAULT_SHEET_ID,
            command_id: Uuid::from_u128(456),
        })
    }

    /// The saved document's net for each of J1's VBUS pins.
    fn vbus_stack_nets(document: &SchematicDocument) -> Vec<Option<String>> {
        let graph = document.to_replace_schematic().0;
        ["A4", "A9", "B4", "B9"]
            .iter()
            .map(|pin| {
                graph
                    .pins
                    .iter()
                    .find(|p| p.instance_ref == "J1" && p.pin_name == *pin)
                    .map(|p| p.net_name.clone())
            })
            .collect()
    }

    /// Every pin has a net entry, even a lone one, so "has an entry" must not
    /// read as "wired": that would stop an unwired stack collapsing.
    #[test]
    fn a_stack_placed_by_an_earlier_batch_connects_as_one_node() {
        let result = connect(
            &placed_connector(),
            "VBUS",
            &[
                ("J1", "A4"),
                ("J1", "A9"),
                ("J1", "B4"),
                ("J1", "B9"),
                ("R1", "1"),
            ],
        );
        assert!(result.rejected.is_empty(), "{:?}", result.rejected);
        let document = result.document.expect("routed document");
        assert_eq!(
            vbus_stack_nets(&document),
            vec![Some("VBUS".to_string()); 4]
        );
    }

    /// A stack wired by hand on a pin that is not the first one keeps that pin.
    #[test]
    fn a_stack_wired_on_a_later_pin_keeps_that_wire() {
        let mut document = placed_connector();
        let pin = |reference: &str, key: &str| {
            let symbol = document
                .symbols
                .iter()
                .find(|s| s.ref_des == reference)
                .unwrap();
            let offset = &symbol.pins.iter().find(|p| p.key.as_deref() == Some(key));
            let offset = &offset.unwrap().offset;
            let anchor = crate::models::DocumentPinAnchor {
                ref_des: reference.into(),
                pin_name: key.into(),
                symbol_id: Some(symbol.id),
            };
            let (x, y) = (symbol.position.x + offset.x, symbol.position.y + offset.y);
            (x, y, anchor)
        };
        let (ax, ay, a9) = pin("J1", "A9");
        let (rx, ry, r1) = pin("R1", "1");
        let above = ay.min(ry) - 400.0;
        let points = [
            (ax, ay),
            (ax - 200.0, ay),
            (ax - 200.0, above),
            (rx, above),
            (rx, ry),
        ];
        for (i, pair) in points.windows(2).enumerate() {
            document
                .wire_segments
                .push(crate::models::DocumentWireSegment {
                    id: Uuid::from_u128(7000 + i as u128),
                    sheet_id: DEFAULT_SHEET_ID.into(),
                    start: crate::models::DocumentPoint {
                        x: pair[0].0,
                        y: pair[0].1,
                    },
                    end: crate::models::DocumentPoint {
                        x: pair[1].0,
                        y: pair[1].1,
                    },
                    net_name: Some("VBUS".into()),
                    net_id: None,
                    start_pin: (i == 0).then(|| a9.clone()),
                    end_pin: (i == 3).then(|| r1.clone()),
                    start_hier: None,
                    end_hier: None,
                });
        }
        let mut editor = SchematicEditor::default();
        document::load_document(&mut editor, document.clone()).unwrap();
        let net = |r: &str, p: &str| editor.connectivity_pin_net[&(r.to_string(), p.to_string())];
        assert_eq!(net("J1", "A9"), net("R1", "1"), "hand wire is connected");
        assert_ne!(net("J1", "A4"), net("J1", "A9"), "only A9 is wired");

        let retry = connect(&document, "VBUS", &[("J1", "A9"), ("R1", "1")]);
        assert!(retry.rejected.is_empty(), "{:?}", retry.rejected);
        let retried = retry.document.expect("retried document");
        assert_eq!(vbus_stack_nets(&retried), vec![Some("VBUS".to_string()); 4]);

        let other = connect(&document, "OTHER", &[("J1", "A4"), ("R2", "1")]);
        // One node cannot be on two nets.
        assert!(other.document.is_none());
        assert_eq!(
            other.rejected[0].reason,
            "Net OTHER: J1.A9 did not join the requested net"
        );
    }

    /// A lone label is a connection too: its other pins may be on another sheet.
    #[test]
    fn a_stack_named_on_a_later_pin_keeps_that_label() {
        let mut document = placed_connector();
        let symbol = document.symbols.iter().find(|s| s.ref_des == "J1").unwrap();
        let a9 = symbol
            .pins
            .iter()
            .find(|p| p.key.as_deref() == Some("A9"))
            .unwrap();
        // At the end of a stub, as the router draws it: a label right on the
        // stack touches four pins at once and core names none of them.
        let start = crate::models::DocumentPoint {
            x: symbol.position.x + a9.offset.x,
            y: symbol.position.y + a9.offset.y,
        };
        let end = crate::models::DocumentPoint {
            x: start.x - 200.0,
            y: start.y,
        };
        let anchor = crate::models::DocumentPinAnchor {
            ref_des: "J1".into(),
            pin_name: "A9".into(),
            symbol_id: Some(symbol.id),
        };
        let label = crate::models::DocumentNetLabel {
            kicad_global_scope: false,
            text_height_nm: None,
            shape: None,
            id: Uuid::from_u128(7100),
            sheet_id: DEFAULT_SHEET_ID.into(),
            name: "LBL".into(),
            kind: crate::models::NetLabelKind::Local,
            position: end,
            orientation: a9.orientation,
            anchor: Some(anchor.clone()),
        };
        let stub = crate::models::DocumentWireSegment {
            id: Uuid::from_u128(7101),
            sheet_id: DEFAULT_SHEET_ID.into(),
            start,
            end,
            net_name: None,
            net_id: None,
            start_pin: Some(anchor),
            end_pin: None,
            start_hier: None,
            end_hier: None,
        };
        document.wire_segments.push(stub);
        document.net_labels.push(label);
        let mut editor = SchematicEditor::default();
        document::load_document(&mut editor, document.clone()).unwrap();
        let net = &editor.connectivity_pin_net[&("J1".into(), "A9".into())];
        assert_eq!(editor.connectivity_net_names[net], "LBL");
        assert_eq!(
            editor
                .connectivity_pin_net
                .values()
                .filter(|other| *other == net)
                .count(),
            1,
            "no other pin on the labelled net"
        );

        let other = connect(&document, "OTHER", &[("J1", "A4"), ("R2", "1")]);
        assert!(other.document.is_none(), "one node cannot be on two nets");
        assert_eq!(
            other.rejected[0].reason,
            "Net OTHER: J1.A9 did not join the requested net"
        );

        let joined = connect(&document, "LBL", &[("J1", "A4"), ("R2", "1")]);
        assert!(joined.rejected.is_empty(), "{:?}", joined.rejected);
        let joined = joined.document.expect("routed document");
        assert_eq!(vbus_stack_nets(&joined), vec![Some("LBL".to_string()); 4]);
    }

    #[test]
    fn stacked_pins_connect_as_one_node_by_number() {
        let result = apply_stacked(
            "VBUS",
            &[
                ("J1", "A4"),
                ("J1", "A9"),
                ("J1", "B4"),
                ("J1", "B9"),
                ("R1", "1"),
            ],
        );
        assert!(result.rejected.is_empty(), "{:?}", result.rejected);
        let graph = result
            .document
            .expect("routed document")
            .to_replace_schematic()
            .0;
        for pin in ["A4", "A9", "B4", "B9"] {
            assert!(
                graph
                    .pins
                    .iter()
                    .any(|p| p.instance_ref == "J1" && p.pin_name == pin && p.net_name == "VBUS"),
                "J1.{pin} is not on VBUS: {:?}",
                graph.pins
            );
        }
    }

    #[test]
    fn stacked_pins_resolve_by_shared_name() {
        let result = apply_stacked("VBUS", &[("J1", "VBUS"), ("R1", "1")]);
        assert!(result.rejected.is_empty(), "{:?}", result.rejected);
    }

    #[test]
    fn stacked_ground_pins_connect_as_one_node() {
        let result = apply_stacked("GND", &[("J1", "A1"), ("J1", "A12"), ("R1", "1")]);
        assert!(result.rejected.is_empty(), "{:?}", result.rejected);
    }

    #[test]
    fn same_name_at_different_positions_stays_ambiguous() {
        let result = apply_stacked("NC", &[("J1", "NC2"), ("R1", "1")]);
        assert!(result.document.is_none());
        assert!(
            result
                .rejected
                .iter()
                .any(|f| f.reason.contains("Unknown or ambiguous pin J1.NC2")),
            "{:?}",
            result.rejected
        );
    }

    #[test]
    fn impossible_generated_page_fit_is_atomic_and_explicit_998() {
        let mut document = SchematicDocument::empty();
        document.sheets[0].page_size = crate::models::PageSize {
            width: 200.0,
            height: 200.0,
        };
        let original = serde_json::to_value(&document).unwrap();
        let batch = SchematicEditBatch {
            ops: vec![add("R1")],
            ..Default::default()
        };
        let result = apply_reviewed_batch(ApplyRequest {
            document: &document,
            batch: &batch,
            selected_indices: &[0],
            resolved_symbols: &BTreeMap::from([(0, resistor())]),
            active_sheet_id: DEFAULT_SHEET_ID,
            command_id: Uuid::from_u128(998),
        });
        assert!(result.document.is_none());
        assert!(result.applied.is_empty());
        assert_eq!(result.rejected.len(), 1);
        assert!(result.rejected[0].reason.contains("Choose a larger page"));
        assert_eq!(serde_json::to_value(&document).unwrap(), original);
    }

    #[test]
    fn verified_symbol_keeps_real_pins_and_reports_erc() {
        let result = apply(vec![add("R1")], BTreeMap::from([(0, resistor())]));
        assert!(result.rejected.is_empty(), "{:?}", result.rejected);
        let document = result.document.expect("canonical document");
        assert_eq!(document.symbols.len(), 1);
        assert_eq!(document.symbols[0].pins.len(), 2);
        assert_eq!(
            document.lib_symbols.get("Device:R"),
            Some(&resistor().library_source)
        );
        assert!(document.symbols[0]
            .pins
            .iter()
            .all(|pin| pin.electrical_type == ElectricalPinType::Passive));
        assert_eq!(result.applied, vec![0]);
        assert!(result.erc.iter().any(|v| v.code == "ERC_MISSING_PART_ID"));
    }

    /// BOM v2 decision table: every path that makes a link stamps it, so an
    /// unstamped link only ever means a pre-v2 document (row L2).
    #[test]
    fn placements_with_a_part_stamp_the_link_816() {
        let part = Uuid::from_u128(9);
        let mut placed = add("R1");
        if let SchematicEditOp::AddInstance { part_id, .. } = &mut placed {
            *part_id = Some(part);
        }
        let mut symbol = resistor();
        symbol.part_id = Some(part);
        symbol
            .fields
            .insert("MPN".into(), "catalog-spelling".into());
        let result = apply(vec![placed], BTreeMap::from([(0, symbol)]));
        assert!(result.rejected.is_empty(), "{:?}", result.rejected);
        let doc = result.document.unwrap();
        let stamp = doc.symbols[0]
            .fields
            .get(crate::services::bom_sync::BOM_LINK_FIELD)
            .cloned();
        assert!(
            stamp
                .as_deref()
                .is_some_and(|s| s.starts_with(&part.to_string())),
            "AI placement left the link unstamped: {stamp:?}"
        );

        let request = crate::engine::editor::PlaceSymbolRequest {
            prefix: "R".into(),
            part_id: Some(part),
            symbol_id: Some("Device:R".into()),
            pin_layout: vec![],
            pin_electrical: vec![],
            default_value: "10k".into(),
            footprint_ref: None,
            fields: BTreeMap::from([("MPN".to_string(), "catalog-spelling".to_string())]),
        };
        let sym = request.instantiate(Uuid::new_v4(), "R2".into(), egui::pos2(0.0, 0.0));
        assert_eq!(
            sym.fields.get(crate::services::bom_sync::BOM_LINK_FIELD),
            stamp.as_ref(),
            "catalog placement stamps the same way"
        );
        let library = crate::engine::editor::PlaceSymbolRequest {
            part_id: None,
            ..request
        };
        let sym = library.instantiate(Uuid::new_v4(), "R3".into(), egui::pos2(0.0, 0.0));
        assert!(!sym
            .fields
            .contains_key(crate::services::bom_sync::BOM_LINK_FIELD));
    }

    #[test]
    fn part_replacement_persists_identity_fields_and_pin_geometry_874() {
        let initial = apply(
            vec![
                add("R1"),
                add("R2"),
                SchematicEditOp::ConnectPins {
                    net_name: "SIG".into(),
                    pins: vec![("R1".into(), "1".into()), ("R2".into(), "1".into())],
                    summary: "wire".into(),
                },
            ],
            BTreeMap::from([(0, resistor()), (1, resistor())]),
        )
        .document
        .unwrap();
        for geometry in [0, 160, 120] {
            let mut replacement = resistor();
            replacement.part_id = Some(Uuid::from_u128(8));
            replacement.default_value = "22k".into();
            replacement
                .fields
                .insert("MPN".into(), "verified-replacement".into());
            if geometry != 0 {
                replacement.symbol_id = "Device:R_alt".into();
                replacement.library_source = replacement
                    .library_source
                    .replace("\"R", "\"R_alt")
                    .replace("2.54", if geometry == 120 { "3.81" } else { "5.08" });
                replacement.pin_layout = vec![
                    ("1".into(), 0.0, -(geometry as f32)),
                    ("2".into(), 0.0, geometry as f32),
                ];
            }
            let batch = SchematicEditBatch {
                ops: vec![SchematicEditOp::SwapPart {
                    ref_des: "R1".into(),
                    new_part_id: Uuid::from_u128(8),
                    summary: "swap".into(),
                }],
                ..Default::default()
            };
            let result = apply_reviewed_batch(ApplyRequest {
                document: &initial,
                batch: &batch,
                selected_indices: &[0],
                resolved_symbols: &BTreeMap::from([(0, replacement.clone())]),
                active_sheet_id: DEFAULT_SHEET_ID,
                command_id: Uuid::from_u128(456),
            });
            assert!(
                result.rejected.is_empty(),
                "geometry={geometry}: {:?}",
                result.rejected
            );
            assert_eq!(result.applied, vec![0]);
            let doc = result.document.unwrap();
            let symbol = doc.symbols.iter().find(|s| s.ref_des == "R1").unwrap();
            assert_eq!(symbol.part_id, Some(Uuid::from_u128(8)));
            assert_eq!(
                symbol.symbol_id.as_deref(),
                Some(replacement.symbol_id.as_str())
            );
            assert_eq!(symbol.value.as_deref(), Some("22k"));
            assert_eq!(
                symbol.fields.get("MPN").map(String::as_str),
                Some("verified-replacement")
            );
            // BOM v2 (#816): the swap is stamped as a new choice, so the next
            // save keeps it over stale MPN fields.
            assert!(symbol
                .fields
                .get(crate::services::bom_sync::BOM_LINK_FIELD)
                .is_some_and(|stamp| stamp.starts_with(&Uuid::from_u128(8).to_string())));
            let graph = doc.to_replace_schematic().0;
            assert!(graph
                .pins
                .iter()
                .any(|p| p.net_name == "SIG" && p.instance_ref == "R1"));
            assert!(graph
                .pins
                .iter()
                .any(|p| p.net_name == "SIG" && p.instance_ref == "R2"));
            let roundtrip =
                crate::models::v2_from_core(&crate::models::core_from_v2(&doc).unwrap().document)
                    .unwrap();
            assert_eq!(
                roundtrip
                    .document
                    .symbols
                    .iter()
                    .find(|s| s.ref_des == "R1")
                    .unwrap()
                    .part_id,
                Some(Uuid::from_u128(8))
            );
        }
    }

    #[test]
    fn replacement_is_one_reversible_canonical_transaction_874() {
        let initial = apply(vec![add("R1")], BTreeMap::from([(0, resistor())]))
            .document
            .unwrap();
        let mut editor = SchematicEditor::default();
        document::load_document(&mut editor, initial).unwrap();
        editor.prepare_wires_for_symbol_move(&HashSet::from([editor.symbol_uid("R1").unwrap()]));
        editor.symbols[0].part_id = Some(Uuid::from_u128(8));
        editor.symbols[0].value = "22k".into();
        assert!(editor.finish_symbol_replacement("R1"));
        assert_eq!(editor.symbols[0].part_id, Some(Uuid::from_u128(8)));
        editor.undo();
        assert_eq!(editor.symbols[0].part_id, None);
        assert_eq!(editor.symbols[0].value, "10k");
        editor.redo();
        assert_eq!(editor.symbols[0].part_id, Some(Uuid::from_u128(8)));
        assert_eq!(editor.symbols[0].value, "22k");
    }

    #[test]
    fn collapsed_pin_terminal_replacement_undo_restores_exact_core_877() {
        let initial = apply(
            vec![
                add("R1"),
                add("R2"),
                SchematicEditOp::ConnectPins {
                    net_name: "SIG".into(),
                    pins: vec![("R1".into(), "1".into()), ("R2".into(), "1".into())],
                    summary: "wire".into(),
                },
            ],
            BTreeMap::from([(0, resistor()), (1, resistor())]),
        )
        .document
        .unwrap();
        let mut editor = SchematicEditor::default();
        document::load_document(&mut editor, initial).unwrap();
        let before = editor.core.document().clone();
        editor.prepare_wires_for_symbol_move(&HashSet::from([editor.symbol_uid("R1").unwrap()]));
        let symbol = editor
            .symbols
            .iter_mut()
            .find(|s| s.ref_des == "R1")
            .unwrap();
        symbol.part_id = Some(Uuid::from_u128(8));
        symbol.pin_layout = vec![("1".into(), 0.0, -120.0), ("2".into(), 0.0, 120.0)];
        assert!(
            editor.finish_symbol_replacement("R1"),
            "{:?}",
            editor.last_core_error()
        );
        let after = editor.core.document().clone();
        assert!(after.validate().is_empty());
        assert_ne!(before, after);
        editor.undo();
        assert_eq!(editor.core.document(), &before);
        editor.redo();
        assert_eq!(editor.core.document(), &after);
    }

    #[test]
    fn missing_catalog_symbol_never_substitutes_a_generic_symbol() {
        let result = apply(vec![add("R1")], BTreeMap::new());
        assert!(result.document.is_none());
        assert!(result.applied.is_empty());
        assert_eq!(result.rejected.len(), 1);
    }

    #[test]
    fn nonexistent_pin_rolls_back_every_selected_operation() {
        let result = apply(
            vec![
                add("R1"),
                SchematicEditOp::ConnectPins {
                    net_name: "VCC".into(),
                    pins: vec![("R1".into(), "A4".into())],
                    summary: "Invalid USB pin".into(),
                },
            ],
            BTreeMap::from([(0, resistor())]),
        );
        assert!(result.document.is_none());
        assert!(result.applied.is_empty());
        assert_eq!(result.rejected.len(), 2);
        assert!(result.rejected[1].reason.contains("R1.A4"));
    }

    #[test]
    fn duplicate_reference_rolls_back_the_initial_placement() {
        let result = apply(
            vec![add("R1"), add("R1")],
            BTreeMap::from([(0, resistor()), (1, resistor())]),
        );
        assert!(result.document.is_none());
        assert_eq!(result.rejected.len(), 2);
        assert!(result.applied.is_empty());
    }

    #[test]
    fn two_pin_connection_uses_committed_connectivity_not_hop_count() {
        let result = apply(
            vec![
                add("R1"),
                add("R2"),
                SchematicEditOp::ConnectPins {
                    net_name: "SIGNAL".into(),
                    pins: vec![("R1".into(), "2".into()), ("R2".into(), "1".into())],
                    summary: "Join resistors".into(),
                },
            ],
            BTreeMap::from([(0, resistor()), (1, resistor())]),
        );
        assert!(result.rejected.is_empty(), "{:?}", result.rejected);
        let document = result.document.expect("routed document");
        assert_eq!(document.symbols.len(), 2);
        assert!(!document.wire_segments.is_empty());
        assert_eq!(result.applied, vec![0, 1, 2]);
    }

    #[test]
    fn later_operation_sees_the_newly_added_symbol() {
        let result = apply(
            vec![
                add("R1"),
                SchematicEditOp::RenameInstance {
                    from_ref_des: "R1".into(),
                    to_ref_des: "R9".into(),
                    summary: "Rename staged instance".into(),
                },
            ],
            BTreeMap::from([(0, resistor())]),
        );
        assert!(result.rejected.is_empty(), "{:?}", result.rejected);
        let document = result.document.expect("renamed document");
        assert_eq!(document.symbols.len(), 1);
        assert_eq!(document.symbols[0].ref_des, "R9");
    }

    #[test]
    fn invalid_catalog_pin_facts_are_rejected() {
        let mut symbol = resistor();
        symbol.pin_layout[0].1 = f32::NAN;
        assert!(apply(vec![add("R1")], BTreeMap::from([(0, symbol)]))
            .document
            .is_none());
        let mut symbol = resistor();
        symbol.pin_electrical.remove("1");
        assert!(apply(vec![add("R1")], BTreeMap::from([(0, symbol)]))
            .document
            .is_none());
    }

    #[test]
    fn explicit_no_connect_is_persisted_with_stable_identity() {
        let run = || {
            apply(
                vec![
                    add("R1"),
                    SchematicEditOp::MarkNoConnect {
                        ref_des: "R1".into(),
                        pin_name: "1".into(),
                        summary: "Intentionally unused".into(),
                    },
                ],
                BTreeMap::from([(0, resistor())]),
            )
        };
        let first = run().document.expect("valid no-connect");
        let second = run().document.expect("repeat staging");
        assert_eq!(first.no_connects.len(), 1);
        assert_eq!(first.no_connects[0].id, second.no_connects[0].id);
    }

    #[test]
    fn symbol_artifact_must_match_the_resolved_pins() {
        let mut symbol = resistor();
        symbol.library_source = "not a symbol".into();
        assert!(apply(vec![add("R1")], BTreeMap::from([(0, symbol)]))
            .document
            .is_none());
        let mut symbol = resistor();
        symbol.library_source = symbol
            .library_source
            .replace("(number \"2\")", "(number \"3\")");
        assert!(apply(vec![add("R1")], BTreeMap::from([(0, symbol)]))
            .document
            .is_none());
    }

    #[test]
    fn large_catalog_symbol_artifact_is_accepted_without_size_cap() {
        let padding = "x".repeat(2 * 1024 * 1024 + 1024);
        let mut symbol = resistor();
        symbol.library_source = symbol.library_source.replacen(
            "(symbol \"R\" ",
            &format!(
                "(symbol \"R\" (property \"Description\" \"{padding}\" (at 0 0 0) (hide yes)) "
            ),
            1,
        );
        assert!(symbol.library_source.len() > 2 * 1024 * 1024);

        let result = apply(vec![add("R1")], BTreeMap::from([(0, symbol.clone())]));
        assert!(result.rejected.is_empty(), "{:?}", result.rejected);
        let document = result.document.expect("large valid symbol accepted");
        assert_eq!(
            document.lib_symbols.get("Device:R"),
            Some(&symbol.library_source)
        );

        let mut invalid = symbol;
        invalid.library_source = invalid
            .library_source
            .replace("(number \"2\")", "(number \"3\")");
        assert!(apply(vec![add("R1")], BTreeMap::from([(0, invalid)]))
            .document
            .is_none());
    }

    fn power(reference: &str, name: &str) -> SchematicEditOp {
        SchematicEditOp::AddInstance {
            ref_des: reference.into(),
            part_id: None,
            symbol_id: Some(format!("power:{name}")),
            value: Some(name.into()),
            position: Position { x: 0.0, y: 0.0 },
            rotation: 0.0,
            summary: "Power terminal".into(),
        }
    }

    #[test]
    fn power_acknowledgement_requires_its_own_requested_attachment() {
        let initial = apply(
            vec![
                add("R1"),
                power("PWR1", "GND"),
                SchematicEditOp::ConnectPins {
                    net_name: "GND".into(),
                    pins: vec![("R1".into(), "1".into()), ("PWR1".into(), "1".into())],
                    summary: "Ground resistor".into(),
                },
            ],
            BTreeMap::from([(0, resistor())]),
        );
        assert!(initial.rejected.is_empty(), "{:?}", initial.rejected);
        let document = initial.document.unwrap();
        assert!(!document.power_symbols.is_empty());
        let batch = SchematicEditBatch {
            ops: vec![power("PWR2", "GND")],
            ..Default::default()
        };
        let result = apply_reviewed_batch(ApplyRequest {
            document: &document,
            batch: &batch,
            selected_indices: &[0],
            resolved_symbols: &BTreeMap::new(),
            active_sheet_id: DEFAULT_SHEET_ID,
            command_id: Uuid::from_u128(456),
        });
        assert!(result.document.is_none());
        assert!(result.rejected[0].reason.contains("not attached"));
    }

    #[test]
    fn power_and_real_symbol_cannot_share_a_reference_in_either_order() {
        for ops in [
            vec![power("J1", "GND"), add("J1")],
            vec![add("J1"), power("J1", "GND")],
        ] {
            let result = apply(ops, BTreeMap::from([(0, resistor()), (1, resistor())]));
            assert!(result.document.is_none());
            assert!(result
                .rejected
                .iter()
                .any(|failure| failure.reason.contains("Duplicate instance")));
        }
    }

    #[test]
    fn power_flag_never_becomes_a_literal_named_supply() {
        let result = apply(vec![power("PWR1", "PWR_FLAG")], BTreeMap::new());
        assert!(result.document.is_none());
        assert!(result.rejected[0].reason.contains("power-driver semantics"));
        let mut flag = power("PWR1", "PWR_FLAG");
        if let SchematicEditOp::AddInstance { symbol_id, .. } = &mut flag {
            *symbol_id = None;
        }
        assert!(apply(vec![flag], BTreeMap::new()).rejected[0]
            .reason
            .contains("power-driver semantics"));
    }

    #[test]
    fn power_pseudo_pin_must_exist() {
        let result = apply(
            vec![
                add("R1"),
                power("PWR1", "GND"),
                SchematicEditOp::ConnectPins {
                    net_name: "GND".into(),
                    pins: vec![("R1".into(), "1".into()), ("PWR1".into(), "A4".into())],
                    summary: "Invalid power pin".into(),
                },
            ],
            BTreeMap::from([(0, resistor())]),
        );
        assert!(result.document.is_none());
        assert!(result
            .rejected
            .iter()
            .any(|failure| failure.reason.contains("Unknown power pin PWR1.A4")));
    }

    #[test]
    fn hidden_artifact_pins_follow_desktop_placement_contract() {
        let mut symbol = resistor();
        symbol.library_source = symbol
            .library_source
            .replace("(number \"2\")", "hide (number \"2\")");
        symbol.pin_layout.retain(|(key, _, _)| key != "2");
        let result = apply(vec![add("R1")], BTreeMap::from([(0, symbol)]));
        assert!(result.rejected.is_empty(), "{:?}", result.rejected);
        assert_eq!(result.document.unwrap().symbols[0].pins.len(), 1);
    }

    #[test]
    fn artifact_geometry_and_electrical_facts_cannot_diverge() {
        let mut symbol = resistor();
        symbol.pin_layout[0].1 += 40.0;
        assert!(apply(vec![add("R1")], BTreeMap::from([(0, symbol)]))
            .document
            .is_none());
        let mut symbol = resistor();
        symbol
            .pin_electrical
            .insert("1".into(), ElectricalPinType::PowerOut);
        assert!(apply(vec![add("R1")], BTreeMap::from([(0, symbol)]))
            .document
            .is_none());
    }

    #[test]
    fn artifact_identity_and_flattening_are_mandatory() {
        let mut wrong = resistor();
        wrong.library_source = wrong
            .library_source
            .replace("(symbol \"R\"", "(symbol \"C\"");
        assert!(apply(vec![add("R1")], BTreeMap::from([(0, wrong)]))
            .document
            .is_none());
        let mut inherited = resistor();
        inherited.library_source = inherited
            .library_source
            .replace("(symbol \"R\"", "(symbol \"R\" (extends \"Other\")");
        assert!(apply(vec![add("R1")], BTreeMap::from([(0, inherited)]))
            .document
            .is_none());
        let mut multiple = resistor();
        multiple.library_source.insert_str(
            multiple.library_source.rfind(')').unwrap(),
            "(symbol \"Extra\")",
        );
        assert!(apply(vec![add("R1")], BTreeMap::from([(0, multiple)]))
            .document
            .is_none());
        let mut qualified = resistor();
        qualified.library_source = qualified
            .library_source
            .replace("(symbol \"R\"", "(symbol \"Device:R\"");
        assert!(apply(vec![add("R1")], BTreeMap::from([(0, qualified)]))
            .document
            .is_some());
    }

    #[test]
    fn dependent_edits_after_routing_are_explicitly_rejected_not_reordered() {
        let result = apply(
            vec![
                add("R1"),
                SchematicEditOp::ConnectPins {
                    net_name: "OLD".into(),
                    pins: vec![("R1".into(), "1".into())],
                    summary: "Connect".into(),
                },
                SchematicEditOp::RenameNet {
                    from: "OLD".into(),
                    to: "NEW".into(),
                    summary: "Rename new net".into(),
                },
            ],
            BTreeMap::from([(0, resistor())]),
        );
        assert!(result.document.is_none());
        assert!(result.rejected[2]
            .reason
            .contains("Unsupported operation order"));
        assert!(result.applied.is_empty());
    }

    #[test]
    fn approval_erc_includes_inactive_sheets_without_mutating_them() {
        let mut document = apply(vec![add("R1")], BTreeMap::from([(0, resistor())]))
            .document
            .unwrap();
        let mut second_sheet = crate::models::SchematicSheet::default_root();
        second_sheet.id = "second".into();
        second_sheet.name = "Power".into();
        second_sheet.path = "/Power".into();
        document.sheets.push(second_sheet);
        let mut other = document.symbols[0].clone();
        other.id = Uuid::from_u128(789);
        other.ref_des = "R2".into();
        other.sheet_id = "second".into();
        document.symbols.push(other.clone());
        let batch = SchematicEditBatch {
            ops: vec![SchematicEditOp::SetInstanceField {
                ref_des: "R1".into(),
                field: "Value".into(),
                value: "22k".into(),
                summary: "Change root resistor".into(),
            }],
            ..Default::default()
        };
        let result = apply_reviewed_batch(ApplyRequest {
            document: &document,
            batch: &batch,
            selected_indices: &[0],
            resolved_symbols: &BTreeMap::new(),
            active_sheet_id: DEFAULT_SHEET_ID,
            command_id: Uuid::from_u128(999),
        });
        assert!(result.rejected.is_empty(), "{:?}", result.rejected);
        assert!(result
            .erc
            .iter()
            .any(|entry| entry.instance_ref.as_deref() == Some("R2")
                && entry
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("Sheet: Power (second)"))));
        let saved = result.document.unwrap();
        assert_eq!(
            serde_json::to_value(
                saved
                    .symbols
                    .iter()
                    .find(|symbol| symbol.ref_des == "R2")
                    .unwrap()
            )
            .unwrap(),
            serde_json::to_value(other).unwrap()
        );
    }
}
