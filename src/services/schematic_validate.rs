//! Validate projected schematic edits and report electrical rule violations.

use crate::models::{
    DocumentDiagnostic, DocumentNetLabel, DocumentPinAnchor, DocumentPoint, DocumentPowerSymbol,
    DocumentSymbol, DocumentWireSegment, ElectricalPinType, ErcSeverity, ErcViolation, MirrorMode,
    NetLabelKind, Position, ReplaceSchematic, SchematicDocument, SchematicEditBatch,
    SchematicEditOp, SchematicValidationReport,
};
use std::collections::{BTreeSet, HashMap, HashSet};
use uuid::Uuid;

/// A rejected schematic operation or invalid document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationError(pub String);

impl std::fmt::Display for ValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ValidationError {}

type ValidationResult<T> = Result<T, ValidationError>;

/// Internal field set by the KiCad importer after resolving the symbol body.
pub const IMPORTED_POWER_FLAG_FIELD: &str = "tokito_imported_power_flag";

/// Identifies KiCad's virtual power flag without excluding physical parts.
pub fn is_virtual_power_flag_identity(
    symbol_id: Option<&str>,
    has_part: bool,
    has_footprint: bool,
    imported_marker: Option<&str>,
) -> bool {
    (symbol_id == Some("power:PWR_FLAG") || imported_marker == Some("true"))
        && !has_part
        && !has_footprint
}

/// World-unit grid (matches `SchematicSheet::default_root().grid` and the
/// `GRID` constant in `models::schematic_document`). All instance positions
/// and post-move positions must land on a multiple of this value.
pub const SCHEMATIC_GRID: f64 = 40.0;

/// Round a world-units value to the nearest [`SCHEMATIC_GRID`] multiple,
/// breaking ties away from zero. Returns `None` if `v` is not finite —
/// callers should bounce `NaN`/`±Inf` back as fixable validation errors.
///
/// Used by `validate_op` for `MoveInstance` post-move grid checks and by
/// `apply_op_to_projected` so virtually-applied positions stay on-grid for
/// subsequent ops in the same buffer.
pub fn round_to_grid(v: f64) -> Option<f64> {
    if !v.is_finite() {
        return None;
    }
    Some((v / SCHEMATIC_GRID).round() * SCHEMATIC_GRID)
}

/// True iff `v` lies on the world-units grid (within a tight float
/// tolerance). Off-grid positions are rejected by [`validate_op`] for
/// `AddInstance` and `MoveInstance`.
fn is_on_grid(v: f64) -> bool {
    if !v.is_finite() {
        return false;
    }
    let rounded = (v / SCHEMATIC_GRID).round() * SCHEMATIC_GRID;
    (v - rounded).abs() < 1e-6
}

/// True iff `degrees` is one of the four KiCad-supported orthogonal
/// orientations. The variant constrains the type (`i32`), so the runtime
/// check is the value-set enforcer.
fn is_valid_rotation_deg(degrees: i32) -> bool {
    matches!(degrees, 0 | 90 | 180 | 270)
}

/// True iff `ref_des` matches `^[A-Z]+[0-9]+$` — letters followed by digits
/// with no separators (`U3`, `R12`, `LDO1`). Refdes uniqueness is checked
/// against the projected doc separately.
fn is_valid_refdes(ref_des: &str) -> bool {
    let bytes = ref_des.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_uppercase() {
        i += 1;
    }
    if i == 0 || i == bytes.len() {
        return false;
    }
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() {
            return false;
        }
        i += 1;
    }
    true
}

/// Set of every net name visible in `doc`, drawn from wire-segment
/// `net_name`s, every `net_label.name`, and every `power_symbol.name`.
fn net_names_in_doc(doc: &SchematicDocument) -> BTreeSet<String> {
    let mut nets: BTreeSet<String> = BTreeSet::new();
    for seg in &doc.wire_segments {
        if let Some(name) = seg.net_name.as_ref().map(|s| s.trim()) {
            if !name.is_empty() {
                nets.insert(name.to_string());
            }
        }
    }
    for lbl in &doc.net_labels {
        let n = lbl.name.trim();
        if !n.is_empty() {
            nets.insert(n.to_string());
        }
    }
    for pwr in &doc.power_symbols {
        let n = pwr.name.trim();
        if !n.is_empty() {
            nets.insert(n.to_string());
        }
    }
    nets
}

/// Find the symbol with this refdes (case-sensitive — refdes uniqueness in
/// `validate_op` is also case-sensitive). Returns `None` if absent.
fn find_symbol<'a>(doc: &'a SchematicDocument, ref_des: &str) -> Option<&'a DocumentSymbol> {
    doc.symbols.iter().find(|s| s.ref_des == ref_des)
}

fn find_symbol_mut<'a>(
    doc: &'a mut SchematicDocument,
    ref_des: &str,
) -> Option<&'a mut DocumentSymbol> {
    doc.symbols.iter_mut().find(|s| s.ref_des == ref_des)
}

/// True iff `(ref_des, pin_name)` currently sits on a wire segment carrying
/// any non-empty `net_name`. Used by `DisconnectPin` validation — we cannot
/// disconnect a pin that's already floating.
fn pin_is_connected(doc: &SchematicDocument, ref_des: &str, pin_name: &str) -> bool {
    let Some(sym) = find_symbol(doc, ref_des) else {
        return false;
    };
    let Some(pin) = sym.pins.iter().find(|p| p.name == pin_name) else {
        return false;
    };
    let pos = sym.absolute_pin_position(pin);
    doc.wire_segments.iter().any(|seg| {
        seg.net_name
            .as_ref()
            .map(|n| !n.trim().is_empty())
            .unwrap_or(false)
            && (point_eq(seg.start, pos) || point_eq(seg.end, pos))
    }) || doc
        .net_labels
        .iter()
        .any(|label| !label.name.trim().is_empty() && point_eq(label.position, pos))
        || doc
            .power_symbols
            .iter()
            .any(|power| !power.name.trim().is_empty() && point_eq(power.position, pos))
}

fn point_eq(a: DocumentPoint, b: DocumentPoint) -> bool {
    (a.x - b.x).abs() < 1e-6 && (a.y - b.y).abs() < 1e-6
}

/// Validate a single [`SchematicEditOp`] against a *projected* schematic
/// document (the base snapshot with every already-buffered op virtually
/// applied). Cross-op conflicts (two `propose_add_instance{"U3"}` in a row)
/// are caught at the second call here, not at apply time.
///
/// Returns a validation error with a diagnostic the host can display.
pub fn validate_op(op: &SchematicEditOp, projected: &SchematicDocument) -> ValidationResult<()> {
    match op {
        SchematicEditOp::AddInstance {
            ref_des,
            part_id: _,
            symbol_id: _,
            value: _,
            position,
            rotation,
            ..
        } => validate_add_instance(ref_des, position, *rotation, projected),
        SchematicEditOp::RemoveInstance { ref_des, .. } => {
            require_instance_exists(ref_des, projected)
        }
        SchematicEditOp::MoveInstance {
            ref_des, dx, dy, ..
        } => validate_move_instance(ref_des, *dx, *dy, projected),
        SchematicEditOp::RotateInstance {
            ref_des, degrees, ..
        } => validate_rotate_instance(ref_des, *degrees, projected),
        SchematicEditOp::ConnectPins { net_name, pins, .. } => {
            validate_connect_pins(net_name, pins, projected)
        }
        SchematicEditOp::MarkNoConnect {
            ref_des, pin_name, ..
        } => validate_mark_no_connect(ref_des, pin_name, projected),
        SchematicEditOp::DisconnectPin {
            ref_des, pin_name, ..
        } => validate_disconnect_pin(ref_des, pin_name, projected),
        SchematicEditOp::SetInstanceField { ref_des, field, .. } => {
            validate_set_instance_field(ref_des, field, projected)
        }
        SchematicEditOp::RenameNet { from, to, .. } => validate_rename_net(from, to, projected),
        SchematicEditOp::RenameInstance {
            from_ref_des,
            to_ref_des,
            ..
        } => validate_rename_instance(from_ref_des, to_ref_des, projected),
        SchematicEditOp::SwapPart { ref_des, .. } => {
            // `new_part_id`'s UUID-ness is enforced by `Uuid` deserialisation
            // upstream; catalog membership is slice-7 MCP work.
            require_instance_exists(ref_des, projected)
        }
    }
}

/// Re-run [`validate_op`] for every op in `batch`, building a fresh
/// projected document by virtually applying ops in order on top of `doc`.
/// Catches cross-op conflicts the editor never sent through the buffer
/// (e.g. two `AddInstance` with the same `ref_des` in the same batch).
///
/// Each op-failure carries its index for the editor's `failure_note`.
pub fn validate_batch_against(
    batch: &SchematicEditBatch,
    doc: &SchematicDocument,
) -> ValidationResult<()> {
    let mut projected = doc.clone();
    for (idx, op) in batch.ops.iter().enumerate() {
        if let Err(e) = validate_op(op, &projected) {
            return Err(ValidationError(format!("op[{idx}]: {e}")));
        }
        apply_op_to_projected(&mut projected, op);
    }
    Ok(())
}

// ────────────────── per-variant validators ──────────────────

fn validate_add_instance(
    ref_des: &str,
    position: &Position,
    rotation: f64,
    projected: &SchematicDocument,
) -> ValidationResult<()> {
    if !is_valid_refdes(ref_des) {
        return Err(ValidationError(format!(
            "ref_des '{ref_des}' must match ^[A-Z]+[0-9]+$"
        )));
    }
    if find_symbol(projected, ref_des).is_some() {
        return Err(ValidationError(format!(
            "ref_des '{ref_des}' already exists in this batch"
        )));
    }
    if !is_on_grid(position.x) || !is_on_grid(position.y) {
        return Err(ValidationError(format!(
            "position ({}, {}) must land on the {SCHEMATIC_GRID}-unit grid",
            position.x, position.y
        )));
    }
    let rot_int = rotation as i32;
    if (rotation - rot_int as f64).abs() > 1e-6 || !is_valid_rotation_deg(rot_int) {
        return Err(ValidationError(format!(
            "rotation {rotation} must be one of {{0, 90, 180, 270}}"
        )));
    }
    Ok(())
}

fn require_instance_exists(ref_des: &str, projected: &SchematicDocument) -> ValidationResult<()> {
    if find_symbol(projected, ref_des).is_none() {
        return Err(ValidationError(format!("instance '{ref_des}' not found")));
    }
    Ok(())
}

fn validate_move_instance(
    ref_des: &str,
    dx: f64,
    dy: f64,
    projected: &SchematicDocument,
) -> ValidationResult<()> {
    let sym = find_symbol(projected, ref_des)
        .ok_or_else(|| ValidationError(format!("instance '{ref_des}' not found")))?;
    if !dx.is_finite() || !dy.is_finite() {
        return Err(ValidationError(
            "move delta must be finite (no NaN/Inf)".into(),
        ));
    }
    // Round each axis independently. Snapshots store positions
    // pre-rounding; only the *post-move* position must land on grid.
    let new_x = sym.position.x + dx;
    let new_y = sym.position.y + dy;
    let Some(rx) = round_to_grid(new_x) else {
        return Err(ValidationError("post-move position must be finite".into()));
    };
    let Some(ry) = round_to_grid(new_y) else {
        return Err(ValidationError("post-move position must be finite".into()));
    };
    if (new_x - rx).abs() > 1e-6 || (new_y - ry).abs() > 1e-6 {
        return Err(ValidationError(format!(
            "post-move position ({new_x}, {new_y}) must land on the {SCHEMATIC_GRID}-unit grid"
        )));
    }
    Ok(())
}

fn validate_rotate_instance(
    ref_des: &str,
    degrees: i32,
    projected: &SchematicDocument,
) -> ValidationResult<()> {
    require_instance_exists(ref_des, projected)?;
    if !is_valid_rotation_deg(degrees) {
        return Err(ValidationError(format!(
            "degrees {degrees} must be one of {{0, 90, 180, 270}}"
        )));
    }
    Ok(())
}

fn validate_connect_pins(
    net_name: &str,
    pins: &[(String, String)],
    projected: &SchematicDocument,
) -> ValidationResult<()> {
    if net_name.trim().is_empty() {
        return Err(ValidationError("net_name must be non-empty".into()));
    }
    if pins.is_empty() {
        return Err(ValidationError(
            "ConnectPins requires at least one (ref_des, pin_name) pair".into(),
        ));
    }
    for (ref_des, pin_name) in pins {
        if find_symbol(projected, ref_des).is_none() {
            return Err(ValidationError(format!(
                "pin reference ({ref_des}, {pin_name}): instance '{ref_des}' not found"
            )));
        }
        // NOTE: validating that the pin name actually exists on the
        // symbol's pinout is slice-7 work (requires catalog resolution).
        let _ = pin_name;
    }
    Ok(())
}

fn validate_disconnect_pin(
    ref_des: &str,
    pin_name: &str,
    projected: &SchematicDocument,
) -> ValidationResult<()> {
    require_instance_exists(ref_des, projected)?;
    if !pin_is_connected(projected, ref_des, pin_name) {
        return Err(ValidationError(format!(
            "pin '{pin_name}' on '{ref_des}' is not currently connected to a net"
        )));
    }
    Ok(())
}

fn validate_mark_no_connect(
    ref_des: &str,
    pin_name: &str,
    projected: &SchematicDocument,
) -> ValidationResult<()> {
    let symbol = find_symbol(projected, ref_des)
        .ok_or_else(|| ValidationError(format!("instance '{ref_des}' not found")))?;
    let pin = symbol.pins.iter().find(|pin| {
        pin.key.as_deref() == Some(pin_name)
            || pin.number.as_deref() == Some(pin_name)
            || pin.name == pin_name
    });
    if symbol.pins.is_empty() || pin.is_some() {
        Ok(())
    } else {
        Err(ValidationError(format!(
            "pin '{pin_name}' on '{ref_des}' does not exist"
        )))
    }
}

fn validate_set_instance_field(
    ref_des: &str,
    field: &str,
    projected: &SchematicDocument,
) -> ValidationResult<()> {
    require_instance_exists(ref_des, projected)?;
    if field.trim().is_empty() {
        return Err(ValidationError("field name must be non-empty".into()));
    }
    Ok(())
}

fn validate_rename_net(
    from: &str,
    to: &str,
    projected: &SchematicDocument,
) -> ValidationResult<()> {
    let from = from.trim();
    let to = to.trim();
    if from.is_empty() || to.is_empty() {
        return Err(ValidationError(
            "RenameNet requires non-empty from + to".into(),
        ));
    }
    let nets = net_names_in_doc(projected);
    if !nets.contains(from) {
        return Err(ValidationError(format!(
            "net '{from}' not found in projected doc"
        )));
    }
    if nets.contains(to) {
        return Err(ValidationError(format!(
            "net '{to}' already exists — RenameNet does not merge"
        )));
    }
    Ok(())
}

fn validate_rename_instance(
    from_ref_des: &str,
    to_ref_des: &str,
    projected: &SchematicDocument,
) -> ValidationResult<()> {
    require_instance_exists(from_ref_des, projected)?;
    if !is_valid_refdes(to_ref_des) {
        return Err(ValidationError(format!(
            "to_ref_des '{to_ref_des}' must match ^[A-Z]+[0-9]+$"
        )));
    }
    if find_symbol(projected, to_ref_des).is_some() {
        return Err(ValidationError(format!(
            "ref_des '{to_ref_des}' already exists in projected doc"
        )));
    }
    Ok(())
}

// ────────────────── virtual apply ──────────────────

/// Virtually apply `op` to `doc` so the next `validate_op` against the
/// same projected state sees the change. Best-effort: mirrors the apply
/// path closely enough to catch cross-op conflicts (refdes uniqueness,
/// net-name uniqueness on rename, pin connectivity for disconnect).
///
/// **Not** a substitute for the real apply path — geometry is
/// approximated (added instances land at the requested position with a
/// minimal pin stub), and ERC / topology are not re-run here. The
/// authoritative apply still happens at `SchematicEditor::apply_*`.
pub fn apply_op_to_projected(doc: &mut SchematicDocument, op: &SchematicEditOp) {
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
            doc.symbols.push(DocumentSymbol {
                id: Uuid::new_v4(),
                sheet_id: doc
                    .sheets
                    .first()
                    .map(|s| s.id.clone())
                    .unwrap_or_else(|| "root".into()),
                part_id: *part_id,
                symbol_id: symbol_id.clone(),
                ref_des: ref_des.clone(),
                value: value.clone(),
                position: DocumentPoint {
                    x: position.x,
                    y: position.y,
                },
                rotation: *rotation,
                mirror: MirrorMode::None,
                fields: Default::default(),
                footprint_ref: None,
                pins: Vec::new(),
            });
        }
        SchematicEditOp::RemoveInstance { ref_des, .. } => {
            doc.symbols.retain(|s| &s.ref_des != ref_des);
        }
        SchematicEditOp::MoveInstance {
            ref_des, dx, dy, ..
        } => {
            if let Some(sym) = find_symbol_mut(doc, ref_des) {
                let new_x = sym.position.x + dx;
                let new_y = sym.position.y + dy;
                sym.position = DocumentPoint {
                    x: round_to_grid(new_x).unwrap_or(new_x),
                    y: round_to_grid(new_y).unwrap_or(new_y),
                };
            }
        }
        SchematicEditOp::RotateInstance {
            ref_des, degrees, ..
        } => {
            if let Some(sym) = find_symbol_mut(doc, ref_des) {
                sym.rotation = ((sym.rotation as i32 + degrees).rem_euclid(360)) as f64;
            }
        }
        SchematicEditOp::ConnectPins { net_name, pins, .. } => {
            // Drop a single-segment wire stub per pin so the projected doc
            // reports the net as present. Geometry is approximate — the
            // real apply path resolves anchors / segments properly.
            for (ref_des, _pin_name) in pins {
                if let Some(sym) = find_symbol(doc, ref_des) {
                    let p = sym.position;
                    doc.wire_segments.push(DocumentWireSegment {
                        start_hier: None,
                        end_hier: None,
                        id: Uuid::new_v4(),
                        sheet_id: sym.sheet_id.clone(),
                        start: p,
                        end: p,
                        net_name: Some(net_name.clone()),
                        net_id: None,
                        start_pin: None,
                        end_pin: None,
                    });
                }
            }
        }
        SchematicEditOp::MarkNoConnect {
            ref_des, pin_name, ..
        } => {
            if let Some(sym) = find_symbol(doc, ref_des) {
                if let Some(pin) = sym.pins.iter().find(|pin| {
                    pin.key.as_deref() == Some(pin_name.as_str())
                        || pin.number.as_deref() == Some(pin_name.as_str())
                        || pin.name == *pin_name
                }) {
                    doc.no_connects.push(crate::models::DocumentNoConnect {
                        id: Uuid::new_v4(),
                        sheet_id: sym.sheet_id.clone(),
                        position: sym.absolute_pin_position(pin),
                    });
                }
            }
        }
        SchematicEditOp::DisconnectPin {
            ref_des, pin_name, ..
        } => {
            if let Some(sym) = find_symbol(doc, ref_des) {
                if let Some(pin) = sym.pins.iter().find(|p| p.name == *pin_name) {
                    let pos = sym.absolute_pin_position(pin);
                    doc.wire_segments
                        .retain(|seg| !(point_eq(seg.start, pos) || point_eq(seg.end, pos)));
                }
            }
        }
        SchematicEditOp::SetInstanceField {
            ref_des,
            field,
            value,
            ..
        } => {
            if let Some(sym) = find_symbol_mut(doc, ref_des) {
                sym.fields.insert(field.clone(), value.clone());
            }
        }
        SchematicEditOp::RenameNet { from, to, .. } => {
            for seg in &mut doc.wire_segments {
                if seg.net_name.as_deref() == Some(from.as_str()) {
                    seg.net_name = Some(to.clone());
                }
            }
            rename_in_labels(&mut doc.net_labels, from, to);
            rename_in_power(&mut doc.power_symbols, from, to);
        }
        SchematicEditOp::RenameInstance {
            from_ref_des,
            to_ref_des,
            ..
        } => {
            if let Some(sym) = find_symbol_mut(doc, from_ref_des) {
                sym.ref_des = to_ref_des.clone();
            }
        }
        SchematicEditOp::SwapPart {
            ref_des,
            new_part_id,
            ..
        } => {
            if let Some(sym) = find_symbol_mut(doc, ref_des) {
                sym.part_id = Some(*new_part_id);
            }
        }
    }
}

fn rename_in_labels(labels: &mut [DocumentNetLabel], from: &str, to: &str) {
    for lbl in labels.iter_mut() {
        if lbl.name == from {
            lbl.name = to.to_string();
        }
    }
}

fn rename_in_power(power: &mut [DocumentPowerSymbol], from: &str, to: &str) {
    for p in power.iter_mut() {
        if p.name == from {
            p.name = to.to_string();
        }
    }
}

/// Structural checks before persist or copilot accept.
pub fn validate_topology(s: &ReplaceSchematic) -> ValidationResult<()> {
    let mut refs = HashSet::new();
    for inst in &s.instances {
        let r = inst.ref_des.trim();
        if r.is_empty() {
            return Err(ValidationError("empty ref_des".into()));
        }
        if !refs.insert(r.to_string()) {
            return Err(ValidationError(format!("duplicate ref_des {r}")));
        }
    }
    let mut nets = HashSet::new();
    for n in &s.nets {
        let name = n.name.trim();
        if name.is_empty() {
            return Err(ValidationError("empty net name".into()));
        }
        if !nets.insert(name.to_string()) {
            return Err(ValidationError(format!("duplicate net {name}")));
        }
    }

    let mut pin_keys = HashSet::new();
    for p in &s.pins {
        let iref = p.instance_ref.trim();
        let nname = p.net_name.trim();
        if !refs.contains(iref) {
            return Err(ValidationError(format!(
                "pin references unknown instance {}",
                p.instance_ref
            )));
        }
        if !nets.contains(nname) {
            return Err(ValidationError(format!(
                "pin references unknown net {}",
                p.net_name
            )));
        }
        if p.pin_name.trim().is_empty() {
            return Err(ValidationError("empty pin_name".into()));
        }
        // `pin_name` carries the pin's IDENTITY key (its number), not its
        // display name — names are labels and a real part may stack several
        // pins under one (GND on A1 and B1 of a USB-C receptacle). Duplicate
        // identities are still a hard error: `schematic_pins` is
        // `UNIQUE (instance_id, pin_name)`, so two rows would abort the insert
        // anyway (tokito#561).
        let pk = (iref.to_string(), p.pin_name.trim().to_string());
        if !pin_keys.insert(pk) {
            return Err(ValidationError(format!(
                "duplicate pin '{}' on instance {} (pin identities must be unique \
                 within an instance; pin numbers are the wiring keys, names are labels)",
                p.pin_name.trim(),
                p.instance_ref
            )));
        }
    }

    Ok(())
}

/// Geometric invariants of the document's own drawing (tokito#667), separate
/// from [`validate_topology`]'s checks on the normalized `ReplaceSchematic`
/// graph — this function needs `SchematicDocument` geometry (symbol
/// positions, wire endpoints) that `ReplaceSchematic` does not carry at all.
///
/// Runs on every `SchematicDocument` write path that owns fresh document
/// content — `store::schematic::replace_with_document` and
/// `store::schematic_document::upsert` — so a whole-document write always
/// gets orthogonality-checked and geometry-diagnosed, the same as a
/// single-op `AddInstance`/`MoveInstance` gets grid-checked on the AI
/// tool-call path. It deliberately does NOT run on the internal
/// schema-upgrade backfill inside
/// `store::schematic_document::backup_and_upgrade` — that path re-persists
/// content that already made it into the database under an older schema
/// version, sometimes from before this check existed, and a read-triggered
/// upgrade must not turn an already-stored (if geometrically imperfect)
/// document into a 500 on `GET`.
///
/// Only orthogonality is a hard rejection here — it mirrors a rule
/// [`validate_op`]'s single-op path *cannot* currently express as a document
/// check either (`ReplaceSchematic` carries no wire geometry at all), and it
/// is also what the `core` module enforces at its
/// own command boundary (`core::WireEdge::is_orthogonal`), which only the
/// `replace_with_document` path reaches via `core_from_v2`; this adds the
/// same rule directly to the root crate so it also covers `upsert` and gives
/// a document-shaped error message instead of an opaque `InvalidCore`.
///
/// The other two checks are recorded as [`DocumentDiagnostic`]s, not hard
/// rejections (tokito#667 phase 1 slice C fix round — see the epic for the
/// product decision). Both are demoted because they reject documents the
/// product legitimately produces and there is no in-app repair path for a
/// rejected save:
///
/// 1. On-grid: `SchematicDocument::from_replace_schematic` synthesizes pin
///    geometry from `PIN_SPACING`/`SYMBOL_HALF_WIDTH`, neither of which is a
///    multiple of [`SCHEMATIC_GRID`], so *every* wire endpoint derived from a
///    plain `PUT .../schematic` is off-grid by construction. That endpoint
///    (`handlers::designs::put_schematic`) is documented public API — it
///    cannot 400 on its own synthesized output.
/// 2. Body intrusion: reuses [`crate::models::pin_world`] /
///    [`crate::models::symbol_body_rect`] from `eval::legibility`'s hoisted
///    geometry (tokito#667) rather than a second copy of the same math. This
///    check is entirely new — no `validate_op` rule mirrors it — and it is
///    drawable in the ordinary course of using the wire tool (grid-snapped
///    free ends can land on another symbol's on-grid origin), so a false
///    positive here is a permanent lockout, not a self-correctable tool
///    error. An endpoint sitting exactly on a body's boundary is not
///    flagged: that is where the symbol's own pins live (`symbol_body_rect`'s
///    doc comment), and a wire must be able to leave from one.
pub fn validate_document_geometry(
    doc: &SchematicDocument,
) -> ValidationResult<Vec<DocumentDiagnostic>> {
    let mut diagnostics = Vec::new();

    for sym in &doc.symbols {
        if !is_on_grid(sym.position.x) || !is_on_grid(sym.position.y) {
            diagnostics.push(DocumentDiagnostic {
                code: "DOC_SYMBOL_OFF_GRID",
                message: format!(
                    "symbol '{}' position ({}, {}) is not on the {SCHEMATIC_GRID}-unit grid",
                    sym.ref_des, sym.position.x, sym.position.y
                ),
            });
        }
    }

    for seg in &doc.wire_segments {
        if !is_on_grid(seg.start.x)
            || !is_on_grid(seg.start.y)
            || !is_on_grid(seg.end.x)
            || !is_on_grid(seg.end.y)
        {
            diagnostics.push(DocumentDiagnostic {
                code: "DOC_WIRE_OFF_GRID",
                message: format!(
                    "wire segment {} from ({}, {}) to ({}, {}) is not on the \
                     {SCHEMATIC_GRID}-unit grid",
                    seg.id, seg.start.x, seg.start.y, seg.end.x, seg.end.y
                ),
            });
        }
        if (seg.start.x - seg.end.x).abs() > 1e-6 && (seg.start.y - seg.end.y).abs() > 1e-6 {
            return Err(ValidationError(format!(
                "wire segment {} from ({}, {}) to ({}, {}) is not axis-aligned",
                seg.id, seg.start.x, seg.start.y, seg.end.x, seg.end.y
            )));
        }
        if let Some(sym) = wire_endpoint_inside_unrelated_symbol(
            doc,
            &seg.sheet_id,
            seg.start,
            seg.start_pin.as_ref(),
            seg.net_id,
        ) {
            diagnostics.push(DocumentDiagnostic {
                code: "DOC_WIRE_INSIDE_SYMBOL_BODY",
                message: format!(
                    "wire segment {} start ({}, {}) lands inside symbol '{}' body",
                    seg.id, seg.start.x, seg.start.y, sym.ref_des
                ),
            });
        }
        if let Some(sym) = wire_endpoint_inside_unrelated_symbol(
            doc,
            &seg.sheet_id,
            seg.end,
            seg.end_pin.as_ref(),
            seg.net_id,
        ) {
            diagnostics.push(DocumentDiagnostic {
                code: "DOC_WIRE_INSIDE_SYMBOL_BODY",
                message: format!(
                    "wire segment {} end ({}, {}) lands inside symbol '{}' body",
                    seg.id, seg.end.x, seg.end.y, sym.ref_des
                ),
            });
        }
    }

    Ok(diagnostics)
}

/// The symbol whose drawn body strictly contains `point`, if any, on the
/// same `sheet_id` as the wire endpoint being checked. `SchematicDocument`
/// is multi-sheet and every sheet is centred on the same world origin, so
/// without the sheet filter, content on one sheet would false-positive
/// against a symbol drawn at the same coordinates on a different sheet.
///
/// `point` is treated as belonging to (and thus exempt from) a symbol in two
/// ways: it exactly coincides with one of that symbol's own pins (pins sit
/// inside their own symbol's [`crate::models::symbol_body_rect`] by design —
/// `SYMBOL_HIT_PAD` padding — so without this a wire's own connection to its
/// source symbol would always misreport as an intrusion), or `anchor`
/// (the endpoint's `start_pin`/`end_pin`) names that symbol directly. The
/// anchor check matters independently of the position check: an anchored
/// endpoint identifies its owning symbol by id/ref_des, not by recomputing
/// the pin's current world position, so it stays exempt even if the raw
/// coordinate has drifted from that recomputation by more than the
/// point-equality tolerance.
fn wire_endpoint_inside_unrelated_symbol<'a>(
    doc: &'a SchematicDocument,
    sheet_id: &str,
    point: DocumentPoint,
    anchor: Option<&DocumentPinAnchor>,
    net_id: Option<Uuid>,
) -> Option<&'a DocumentSymbol> {
    doc.symbols.iter().find(|sym| {
        if sym.sheet_id != sheet_id {
            return false;
        }
        let anchored_here = anchor.is_some_and(|anchor| match anchor.symbol_id {
            Some(symbol_id) => symbol_id == sym.id,
            None => anchor.ref_des == sym.ref_des,
        });
        if anchored_here {
            return false;
        }
        let owns_point = (0..sym.pins.len()).any(|i| {
            let (px, py) = crate::models::pin_world(sym, i);
            (px - point.x).abs() < 1e-6 && (py - point.y).abs() < 1e-6
        });
        if owns_point {
            return false;
        }
        // Board: a connector's repeated same-name pins (multiple VBUS/GND on
        // a USB-C receptacle) are meant to be tied together, and that route
        // often has to cut through the connector's OWN drawn body — the two
        // pins live physically close together on the same part. Neither
        // `anchored_here` (this segment's own endpoint) nor `owns_point`
        // (an exact pin coincidence) catches an interior corner of a
        // multi-segment route that terminates at `sym` via a DIFFERENT
        // segment on the same net — so before this, ganging a connector's
        // own rail pins together (the very thing the planner prompt tells
        // the model to do) tripped this diagnostic on every save. If any
        // OTHER segment sharing this net anchors to `sym`, the net already
        // legitimately terminates here; passing through the body en route
        // to that terminal is self-connection, not a foreign intrusion.
        if let Some(net_id) = net_id {
            let net_terminates_here = doc.wire_segments.iter().any(|other| {
                other.net_id == Some(net_id)
                    && [&other.start_pin, &other.end_pin]
                        .into_iter()
                        .flatten()
                        .any(|a| match a.symbol_id {
                            Some(symbol_id) => symbol_id == sym.id,
                            None => a.ref_des == sym.ref_des,
                        })
            });
            if net_terminates_here {
                return false;
            }
        }
        crate::models::symbol_body_rect(sym).contains_strict(point.x, point.y)
    })
}

fn net_is_gnd_like(name: &str) -> bool {
    let x = name.trim().to_ascii_lowercase();
    x.contains("gnd") || x == "vss" || x == "vee" || x == "ground"
}

fn net_key(name: &str) -> String {
    name.trim().to_ascii_uppercase()
}

fn is_placeholder_net(name: &str) -> bool {
    let net = name.trim();
    net == "NET" || (net.starts_with("N$") && net[2..].chars().all(|c| c.is_ascii_digit()))
}

fn collect_pin_types_from_doc(
    doc: &SchematicDocument,
) -> HashMap<(String, String), ElectricalPinType> {
    let mut pin_types = HashMap::new();
    for sym in &doc.symbols {
        for pin in &sym.pins {
            // Key by the pin's IDENTITY (number-derived) — that is what the
            // normalized graph now stores in `pin_name` (tokito#560/#561).
            pin_types.insert(
                (sym.ref_des.clone(), pin.identity_key().to_string()),
                pin.electrical_type,
            );
        }
    }
    // Display names as a secondary alias, so violations that still travel by
    // name resolve. Never overwrite an identity key, and never let one of
    // several same-named pins clobber another's entry.
    for sym in &doc.symbols {
        for pin in &sym.pins {
            let name = pin.name.trim();
            if name.is_empty() {
                continue;
            }
            pin_types
                .entry((sym.ref_des.clone(), name.to_string()))
                .or_insert(pin.electrical_type);
        }
    }
    pin_types
}

fn named_endpoint_nets_from_doc(doc: &SchematicDocument) -> HashSet<String> {
    let mut nets = HashSet::new();
    for label in &doc.net_labels {
        let name = label.name.trim();
        if !name.is_empty() {
            nets.insert(net_key(name));
        }
    }
    for power in &doc.power_symbols {
        let name = power.name.trim();
        if !name.is_empty() {
            nets.insert(net_key(name));
        }
    }
    nets
}

/// Heuristic ERC; advisory only.
pub fn erc_light(s: &ReplaceSchematic) -> Vec<ErcViolation> {
    erc_light_with_pin_types(s, &HashMap::new())
}

/// ERC pass that knows each pin's electrical type so it can skip benign
/// single-pin nets — `no_connect` / `unspecified` pins on auto-named
/// placeholder nets ("NET", "N$1"…) are *deliberately unconnected* (the
/// planner only wires the pins the circuit needs and leaves the rest
/// floating). Without the type info every unwired pin looks like a
/// forgotten wire, so a USB-C receptacle — or any generic multi-pin
/// connector — with 20 unused pins lights up 20 false warnings. That is
/// the exemption's actual origin (PR #159, 2026-06-26, the hosted-symbols
/// cutover — two months before tokito#589 existed, which the exemption
/// therefore was never written for).
///
/// `Passive` used to be in that same exemption list, quieting the
/// identical unused-pin noise for R/L/C-typed pins on multi-pin parts.
/// tokito#604 removed it: `Passive` is also the ordinary electrical type
/// of an everyday two-pin R/L/C component, so exempting it silently
/// swallowed a genuinely floating passive (e.g. a bypass cap with both
/// pins refused onto their own placeholder nets) right alongside the
/// noise the exemption was meant to quiet. The accepted tradeoff runs the
/// other way now: a multi-pin part (including a generic connector) with
/// legitimately-unused `Passive`-typed pins will warn about each one, in
/// exchange for a fully-floating passive never going silent.
///
/// Pass an empty map and every pin's type resolves to
/// `ElectricalPinType::default()` (`Unspecified`) — which is itself
/// exempt on placeholder nets, so an *unresolved*-type pin on an
/// auto-named net is silently skipped rather than firing. A single-pin
/// net with a real, user-given name always fires regardless of the map.
/// That empty-map/unresolved-type gap is tracked, not fixed, here — see
/// tokito#613 (a hosted-catalog cache miss or a missing symbol produces
/// exactly this empty map on real designs) and tokito#612 (a reload-path
/// key mismatch that degrades a *populated* map to the same effect).
pub fn erc_light_with_pin_types(
    s: &ReplaceSchematic,
    pin_types: &HashMap<(String, String), ElectricalPinType>,
) -> Vec<ErcViolation> {
    erc_light_with_context(s, pin_types, &HashSet::new())
}

/// Endpoints attach at core terminals, before stack inference. A persistent
/// wire name can outrank a label or power port, so name_source alone cannot
/// tell us whether a particular resolved net has either endpoint.
#[derive(Default)]
pub struct ErcEndpoints {
    named: HashSet<Uuid>,
    power: HashSet<Uuid>,
}

impl ErcEndpoints {
    pub fn resolve(
        document: &crate::core::CoreDocument,
        snapshot: &crate::core::ConnectivitySnapshot,
    ) -> Self {
        use crate::core::{ConnectivityDiagnostic as D, PinIdentity};
        let mut endpoints = Self::default();
        let ambiguous: HashSet<_> = snapshot
            .diagnostics
            .iter()
            .filter_map(|d| match d {
                D::AmbiguousLabelAttachment {
                    sheet, position, ..
                }
                | D::AmbiguousPowerAttachment {
                    sheet, position, ..
                } => Some((sheet, *position)),
                _ => None,
            })
            .collect();
        for (id, sheet) in &document.sheets {
            if sheet.labels.is_empty() && sheet.power_ports.is_empty() {
                continue;
            }
            let mut sites = HashMap::new();
            for label in sheet.labels.values() {
                if !label.name.trim().is_empty() {
                    sites.insert(label.position, false);
                }
            }
            for port in sheet.power_ports.values() {
                if !port.name.trim().is_empty() {
                    sites.insert(port.position, true);
                }
            }
            let mut attach = |position, net: &crate::core::NetId| {
                let Some(&power) = sites.get(&position) else {
                    return;
                };
                if ambiguous.contains(&(id, position)) {
                    return;
                }
                // Attachment is physical even when a persistent wire name
                // takes precedence over the power port's display name.
                endpoints.named.insert(net.into_uuid());
                if power {
                    endpoints.power.insert(net.into_uuid());
                }
            };
            for edge in sheet
                .wire_paths
                .values()
                .flat_map(|path| path.edges.values())
            {
                if let Some(net) = snapshot.edge_nets.get(&(id.clone(), edge.id)) {
                    attach(edge.start.position, net);
                    attach(edge.end.position, net);
                }
            }
            for symbol in sheet.symbols.values() {
                for key in &symbol.pin_order {
                    let Some(at) = symbol.absolute_pin_position(key) else {
                        continue;
                    };
                    if sites.contains_key(&at) {
                        let pin = PinIdentity {
                            symbol: symbol.id,
                            key: key.clone(),
                        };
                        if let Some(net) = snapshot.pin_nets.get(&pin) {
                            attach(at, net);
                        }
                    }
                }
            }
        }
        endpoints
    }
}

pub const ERC_NO_CONNECT_STILL_WIRED: &str = "ERC_NO_CONNECT_STILL_WIRED";

struct MarkedPin {
    key: (String, String),
    wired: bool,
}

/// One electrical net. The display name is allocated only after grouping.
pub struct ErcNet {
    pub display: String,
    endpoint: bool,
    powered: bool,
    from_rows: bool,
    name: Option<String>,
    pub pins: Vec<(String, String)>,
    marked: Vec<MarkedPin>,
}

impl ErcNet {
    fn new(name: Option<&str>) -> Self {
        Self {
            endpoint: false,
            powered: false,
            from_rows: false,
            marked: Vec::new(),
            display: name.unwrap_or_default().trim().to_string(),
            name: name.map(|name| name.trim().to_owned()),
            pins: Vec::new(),
        }
    }
}

#[derive(Default)]
pub struct ErcMembership(std::collections::BTreeMap<Uuid, ErcNet>);

impl ErcMembership {
    pub fn add(&mut self, id: Uuid, name: Option<&str>, reference: &str, key: &str) {
        self.0
            .entry(id)
            .or_insert_with(|| ErcNet::new(name))
            .pins
            .push((reference.trim().into(), key.trim().into()));
    }

    /// Keep flagged pins in the topology. Only a second raw pin on the
    /// same net contradicts a flag, never a pad inferred from a stack.
    pub fn mark_no_connect(&mut self, id: Uuid, key: (String, String), wired: bool) {
        if let Some(net) = self.0.get_mut(&id) {
            net.marked.push(MarkedPin { key, wired });
        }
    }

    pub fn finish<'a>(
        self,
        endpoints: &ErcEndpoints,
        declarations: impl Iterator<Item = &'a str>,
    ) -> Vec<ErcNet> {
        let mut reserved: HashSet<_> = declarations.map(net_key).collect();
        reserved.extend(
            self.0
                .values()
                .filter(|n| n.name.is_some())
                .map(|n| net_key(&n.display)),
        );
        let mut next = 1;
        let mut seen = HashSet::new();
        self.0
            .into_iter()
            .map(|(id, mut net)| {
                net.endpoint = endpoints.named.contains(&id);
                net.powered = endpoints.power.contains(&id);
                if net.name.is_none() {
                    loop {
                        let label = format!("N${next}");
                        next += 1;
                        if !reserved.contains(&label) {
                            net.display = label;
                            break;
                        }
                    }
                } else if !seen.insert(net.display.clone()) {
                    net.display = format!("{} ({id})", net.display);
                }
                net
            })
            .collect()
    }
}

// Legacy HTTP and PDF callers supply rows with only a name for identity.
fn row_nets(s: &ReplaceSchematic, named: &HashSet<String>, power: &HashSet<&str>) -> Vec<ErcNet> {
    let mut nets = HashMap::new();
    for p in &s.pins {
        let name = p.net_name.trim();
        nets.entry(name)
            .or_insert_with(|| {
                let mut net = ErcNet::new(Some(name));
                net.endpoint = named.contains(&net_key(name));
                net.powered = power.contains(name);
                net.from_rows = true;
                net
            })
            .pins
            .push((p.instance_ref.trim().into(), p.pin_name.trim().into()));
    }
    nets.into_values().collect()
}

/// ERC pass with document-level named endpoints. A single pin tied to a
/// net label or power symbol is a valid KiCad-style off-page / power-net
/// endpoint, not a floating wire stub.
pub fn erc_light_with_context(
    s: &ReplaceSchematic,
    pin_types: &HashMap<(String, String), ElectricalPinType>,
    named_endpoint_nets: &HashSet<String>,
) -> Vec<ErcViolation> {
    erc_light_on_nets(
        s,
        &row_nets(s, named_endpoint_nets, &HashSet::new()),
        pin_types,
    )
}

pub fn erc_light_on_nets(
    s: &ReplaceSchematic,
    nets: &[ErcNet],
    pin_types: &HashMap<(String, String), ElectricalPinType>,
) -> Vec<ErcViolation> {
    let mut out = Vec::new();
    let mut pins_per_inst: HashMap<_, usize> = s
        .instances
        .iter()
        .map(|i| (i.ref_des.trim().to_string(), 0))
        .collect();
    let mut used_names = HashSet::new();
    for group in nets {
        let net = &group.display;
        if let Some(name) = group.name.as_deref() {
            used_names.insert(name);
        }
        for (reference, _) in &group.pins {
            *pins_per_inst.entry(reference.clone()).or_default() += 1;
        }
        for mark in group.marked.iter().filter(|mark| mark.wired) {
            let (rd, pn) = &mark.key;
            out.push(ErcViolation {
                code: ERC_NO_CONNECT_STILL_WIRED.into(),
                severity: ErcSeverity::Warning,
                message: format!(
                    "{rd}.{pn} is flagged no-connect but is still wired onto net '{net}'"
                ),
                detail: None,
                instance_ref: Some(rd.clone()),
                net_name: Some(net.clone()),
                pin_name: Some(pn.clone()),
            });
        }
        let [owner] = group.pins.as_slice() else {
            continue;
        };
        if group.endpoint || !group.marked.is_empty() {
            continue;
        }
        // Passive singletons are real floating components (#604).
        let placeholder = if group.from_rows {
            is_placeholder_net(net)
        } else {
            group.name.is_none()
        };
        if placeholder
            && matches!(
                pin_types.get(owner).copied().unwrap_or_default(),
                ElectricalPinType::NoConnect | ElectricalPinType::Unspecified
            )
        {
            continue;
        }
        let (rd, pn) = owner;
        out.push(ErcViolation {
            code: "ERC_SINGLE_PIN_NET".into(),
            severity: ErcSeverity::Warning,
            message: format!("Net '{net}' has only one pin connection (floating stub?): {rd}.{pn}"),
            detail: None,
            instance_ref: Some(rd.clone()),
            net_name: Some(net.clone()),
            pin_name: Some(pn.clone()),
        });
    }

    for net in &s.nets {
        let name = net.name.trim();
        // Normalization removes explicitly no-connected pins from the graph,
        // but retains their auto-generated placeholder net declarations.
        // Those declarations are an implementation detail, not an unused
        // user net, so do not replace the correctly-suppressed single-pin
        // warning with ERC_UNUSED_NET noise.
        if is_placeholder_net(name) {
            continue;
        }
        if !used_names.contains(name) {
            out.push(ErcViolation {
                code: "ERC_UNUSED_NET".into(),
                severity: ErcSeverity::Info,
                message: format!("Net '{name}' is declared but has no pins"),
                detail: None,
                instance_ref: None,
                net_name: Some(name.to_string()),
                pin_name: None,
            });
        }
    }

    for (ref_des, count) in &pins_per_inst {
        if *count == 0 {
            out.push(ErcViolation {
                code: "ERC_INSTANCE_NO_PINS".into(),
                severity: ErcSeverity::Warning,
                message: format!("Symbol '{ref_des}' has no pin records"),
                detail: Some(
                    "Add schematic_pins tying pins to nets, or remove the instance.".into(),
                ),
                instance_ref: Some(ref_des.clone()),
                net_name: None,
                pin_name: None,
            });
        }
    }

    let gnd_like: Vec<&str> = s
        .nets
        .iter()
        .map(|n| n.name.trim())
        .filter(|n| net_is_gnd_like(n))
        .collect();
    if gnd_like.len() > 1 {
        out.push(ErcViolation {
            code: "ERC_MULTI_GROUND_NET".into(),
            severity: ErcSeverity::Warning,
            message: format!(
                "Multiple ground-like nets defined ({}) — verify single star ground discipline.",
                gnd_like.join(", ")
            ),
            detail: None,
            instance_ref: None,
            net_name: None,
            pin_name: None,
        });
    }

    for inst in &s.instances {
        let virtual_driver = is_virtual_power_flag_identity(
            inst.meta
                .as_ref()
                .and_then(|meta| meta.get("symbol_id"))
                .and_then(serde_json::Value::as_str),
            inst.part_id.is_some(),
            inst.meta
                .as_ref()
                .and_then(|meta| meta.get("footprint_ref"))
                .is_some_and(|value| !value.is_null()),
            inst.meta
                .as_ref()
                .and_then(|meta| meta.get("fields"))
                .and_then(|fields| fields.get(IMPORTED_POWER_FLAG_FIELD))
                .and_then(serde_json::Value::as_str),
        );
        if inst.part_id.is_none() && !virtual_driver {
            out.push(ErcViolation {
                code: "ERC_MISSING_PART_ID".into(),
                severity: ErcSeverity::Info,
                message: format!("'{0}' has no catalog part_id", inst.ref_des.trim()),
                detail: Some("Link a BOM line or assign part_id for procurement.".into()),
                instance_ref: Some(inst.ref_des.trim().to_string()),
                net_name: None,
                pin_name: None,
            });
        }
    }

    out.sort_by(|a, b| a.code.cmp(&b.code));
    out
}

// These are positively reviewed outputs of the same internal driver. Do not
// infer them from duplicate display names, arbitrary symbol fields, or net
// names; those also occur on independent outputs. A profile describes source
// identity and numbered pin semantics, not a waiver for the resulting net.
struct ReviewedPowerDriver {
    symbol_id: &'static str,
    footprint: &'static str,
    pins: &'static [(&'static str, &'static str)],
}

const REVIEWED_POWER_DRIVERS: &[ReviewedPowerDriver] = &[
    // ST DS12110 rev 11, LQFP100 pinout and §6.3.2 (stm32h743vi.pdf);
    // ST AN4938 rev 7, §2.2 (dm00337873): with the internal LDO,
    // VCAP1 and VCAP2 are joined and each needs local decoupling.
    ReviewedPowerDriver {
        symbol_id: "MCU_ST_STM32H7:STM32H743VITx",
        footprint: "Package_QFP:LQFP-100_14x14mm_P0.5mm",
        pins: &[("48", "VCAP"), ("73", "VCAP")],
    },
];

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct ReviewedGroup(uuid::Uuid, usize);

type ReviewedPowerDrivers<'a> = HashMap<(&'a str, &'a str), ReviewedGroup>;

fn reviewed_power_drivers<'a>(
    s: &ReplaceSchematic,
    doc: &'a SchematicDocument,
) -> ReviewedPowerDrivers<'a> {
    let mut normalized = HashMap::new();
    for instance in &s.instances {
        normalized
            .entry(instance.ref_des.trim())
            .and_modify(|id| *id = None)
            .or_insert(instance.id);
    }
    let mut doc_ref_counts = HashMap::new();
    let mut doc_id_counts = HashMap::new();
    for symbol in &doc.symbols {
        *doc_ref_counts
            .entry(symbol.ref_des.trim())
            .or_insert(0usize) += 1;
        *doc_id_counts.entry(symbol.id).or_insert(0usize) += 1;
    }

    let mut drivers = HashMap::new();
    for symbol in &doc.symbols {
        let reference = symbol.ref_des.trim();
        if reference.is_empty()
            || symbol.id.is_nil()
            || doc_ref_counts[reference] != 1
            || doc_id_counts[&symbol.id] != 1
            || normalized.get(reference).copied().flatten() != Some(symbol.id)
            || symbol
                .fields
                .contains_key(crate::models::MISSING_SYMBOL_FIELD)
        {
            continue;
        }
        for (index, profile) in REVIEWED_POWER_DRIVERS.iter().enumerate() {
            if symbol.symbol_id.as_deref() != Some(profile.symbol_id)
                || symbol.footprint_ref.as_deref() != Some(profile.footprint)
                || !profile.pins.iter().all(|(key, name)| {
                    let mut matches = symbol.pins.iter().filter(|p| p.identity_key() == *key);
                    matches.next().is_some_and(|pin| {
                        pin.number.as_deref() == Some(*key)
                            && pin.name == *name
                            && pin.electrical_type == ElectricalPinType::PowerOut
                            && matches.next().is_none()
                    })
                })
            {
                continue;
            }
            for (key, _) in profile.pins {
                drivers.insert((reference, *key), ReviewedGroup(symbol.id, index));
            }
        }
    }
    drivers
}

/// Deeper ERC using document geometry and pin electrical classes.
pub fn erc_deep(s: &ReplaceSchematic, doc: &SchematicDocument) -> Vec<ErcViolation> {
    let issues = erc_deep_on_nets(
        s,
        doc,
        &document_row_nets(s, doc),
        &collect_pin_types_from_doc(doc),
    );
    with_dangling_labels(doc, issues).violations
}

fn erc_deep_on_nets(
    s: &ReplaceSchematic,
    doc: &SchematicDocument,
    nets: &[ErcNet],
    pin_types: &HashMap<(String, String), ElectricalPinType>,
) -> Vec<ErcViolation> {
    use ElectricalPinType as T;
    let mut out = Vec::new();
    let reviewed_drivers = reviewed_power_drivers(s, doc);

    // Board: a symbol whose requested `symbol_id` the catalog couldn't
    // resolve degrades to a placeholder with every pin defaulted to
    // `Unspecified` — not because the real part legitimately has vague
    // pin types, but because we don't know the real part at all. That gap
    // is already reported once, in plain English, via the "N part(s) are
    // not in the catalog" summary. Running the pin-conflict matrix on a
    // placeholder's pins anyway restates the SAME single fact once per
    // pin-pair it happens to share a net with — a 4-pin placeholder header
    // wired across GND/SWDIO/etc. produced 44+ near-duplicate
    // `ERC_PIN_CONFLICT` entries for the one already-known gap. Exclude
    // placeholder pins from the matrix; the catalog-miss summary remains
    // the single source of truth for "this symbol is unknown."
    let placeholder_ref_des: HashSet<String> = doc
        .symbols
        .iter()
        .filter(|sym| sym.fields.contains_key(crate::models::MISSING_SYMBOL_FIELD))
        .map(|sym| sym.ref_des.clone())
        .collect();
    for group in nets {
        let net = &group.display;
        let mut reviewed = HashSet::new();
        let mut outputs = 0;
        let mut drives_power = group.powered;
        let mut drives_input = group.powered;
        let mut input = None;
        let mut power_in = None;
        let mut pins = Vec::with_capacity(group.pins.len());
        for key in &group.pins {
            let (rd, pn) = key;
            let et = pin_types.get(key).copied().unwrap_or_default();
            // A flag cannot clear a physical short. Check every pin for
            // conflicts, but only unmarked pins can supply or require drive.
            pins.push((rd.as_str(), pn.as_str(), et));
            if !group.marked.iter().any(|mark| mark.key == *key) {
                match et {
                    T::Output | T::PowerOut | T::OpenCollector | T::OpenEmitter => {
                        drives_power = true
                    }
                    T::Bidirectional | T::TriState | T::Passive => drives_input = true,
                    T::Input if input.is_none() => input = Some((rd, pn)),
                    T::PowerIn if power_in.is_none() => power_in = Some((rd, pn)),
                    _ => {}
                }
            }
            if matches!(et, T::Output | T::PowerOut | T::TriState) {
                let driver = reviewed_drivers
                    .get(&(rd.as_str(), pn.as_str()))
                    .filter(|_| et == T::PowerOut);
                if driver.is_none_or(|id| reviewed.insert(*id)) {
                    outputs += 1;
                }
            }
        }
        out.extend(pin_matrix_violations(
            net,
            &pins,
            &placeholder_ref_des,
            &reviewed_drivers,
        ));
        if let Some((rd, pn)) = input.filter(|_| !drives_power && !drives_input) {
            out.push(ErcViolation {
                code: "ERC_INPUT_NOT_DRIVEN".into(),
                severity: ErcSeverity::Warning,
                message: format!("Net '{net}' connects input pins but has no driver"),
                detail: None,
                instance_ref: (!group.from_rows).then(|| rd.into()),
                net_name: Some(net.clone()),
                pin_name: (!group.from_rows).then(|| pn.into()),
            });
        }
        if let Some((rd, pn)) = power_in.filter(|_| !drives_power) {
            out.push(ErcViolation {
                code: "ERC_POWER_IN_NO_DRIVER".into(),
                severity: ErcSeverity::Warning,
                message: format!(
                    "Power input on net '{net}' has no driver (power symbol or output): {rd}.{pn}"
                ),
                detail: None,
                instance_ref: Some(rd.clone()),
                net_name: Some(net.clone()),
                pin_name: Some(pn.clone()),
            });
        }
        if outputs > 1 {
            let &(rd, pn, _) = pins
                .iter()
                .find(|(_, _, t)| matches!(t, T::Output | T::PowerOut | T::TriState))
                .expect("counted output");
            out.push(ErcViolation {
                code: "ERC_OUTPUT_CONFLICT".into(),
                severity: ErcSeverity::Warning,
                message: format!("Net '{net}' has multiple output drivers ({outputs})"),
                detail: None,
                instance_ref: (!group.from_rows).then(|| rd.into()),
                net_name: Some(net.clone()),
                pin_name: (!group.from_rows).then(|| pn.into()),
            });
        }
    }

    for sym in &doc.symbols {
        let schematic_only = sym.symbol_id.as_deref().is_some_and(|id| {
            id.split_once(':').is_some_and(|(library, _)| {
                library.eq_ignore_ascii_case("power") || library.eq_ignore_ascii_case("aux")
            })
        });
        if !schematic_only
            && sym.footprint_ref.as_deref().unwrap_or("").trim().is_empty()
            && sym.part_id.is_some()
        {
            out.push(ErcViolation {
                code: "ERC_MISSING_FOOTPRINT".into(),
                severity: ErcSeverity::Info,
                message: format!("'{0}' has no footprint assigned", sym.ref_des),
                detail: None,
                instance_ref: Some(sym.ref_des.clone()),
                net_name: None,
                pin_name: None,
            });
        }
    }

    out.sort_by(|a, b| a.code.cmp(&b.code));
    out
}

/// KiCad-style default pin-to-pin conflict matrix (subset of the 12×12
/// `ERC_SETTINGS::m_defaultPinMap`): `None` = OK, otherwise the severity.
fn pin_pair_severity(a: ElectricalPinType, b: ElectricalPinType) -> Option<ErcSeverity> {
    use ElectricalPinType as T;
    let pair = |x: T, y: T| (a == x && b == y) || (a == y && b == x);

    // A no-connect pin wired to anything is always an error.
    if a == T::NoConnect || b == T::NoConnect {
        return Some(ErcSeverity::Error);
    }
    // Driver-vs-driver conflicts.
    if pair(T::Output, T::Output)
        || pair(T::Output, T::PowerOut)
        || pair(T::PowerOut, T::PowerOut)
        || pair(T::Output, T::OpenCollector)
        || pair(T::Output, T::OpenEmitter)
        || pair(T::PowerOut, T::OpenCollector)
        || pair(T::PowerOut, T::OpenEmitter)
    {
        return Some(ErcSeverity::Error);
    }
    if pair(T::Output, T::TriState) || pair(T::TriState, T::TriState) {
        return Some(ErcSeverity::Warning);
    }
    if a == T::Unspecified || b == T::Unspecified {
        // KiCad warns on unspecified pairs; stay quiet against passive to
        // avoid noise from legacy symbols without typed pins.
        if a == T::Passive || b == T::Passive || (a == T::Unspecified && b == T::Unspecified) {
            return None;
        }
        return Some(ErcSeverity::Info);
    }
    None
}

fn pin_matrix_violations(
    net: &str,
    pins: &[(&str, &str, ElectricalPinType)],
    placeholder_ref_des: &HashSet<String>,
    reviewed_drivers: &ReviewedPowerDrivers<'_>,
) -> Vec<ErcViolation> {
    let mut out = Vec::new();
    for i in 0..pins.len() {
        for j in (i + 1)..pins.len() {
            let (ra, pa, ta) = pins[i];
            let (rb, pb, tb) = pins[j];
            if placeholder_ref_des.contains(ra) || placeholder_ref_des.contains(rb) {
                continue;
            }
            let Some(severity) = pin_pair_severity(ta, tb) else {
                continue;
            };
            if ta == ElectricalPinType::PowerOut
                && tb == ElectricalPinType::PowerOut
                && ra == rb
                && pa != pb
                && reviewed_drivers
                    .get(&(ra, pa))
                    .is_some_and(|driver| Some(driver) == reviewed_drivers.get(&(rb, pb)))
            {
                continue;
            }
            out.push(ErcViolation {
                code: "ERC_PIN_CONFLICT".into(),
                severity,
                message: format!(
                    "Net '{net}': {ra}.{pa} ({ta:?}) conflicts with {rb}.{pb} ({tb:?})"
                ),
                detail: None,
                instance_ref: Some(ra.into()),
                net_name: Some(net.into()),
                pin_name: Some(pa.into()),
            });
        }
    }
    out
}

fn point_on_segment(px: f64, py: f64, x1: f64, y1: f64, x2: f64, y2: f64, tol: f64) -> bool {
    let dx = x2 - x1;
    let dy = y2 - y1;
    let len2 = dx * dx + dy * dy;
    if len2 < 1e-9 {
        return (px - x1).hypot(py - y1) <= tol;
    }
    let t = ((px - x1) * dx + (py - y1) * dy) / len2;
    let t = t.clamp(0.0, 1.0);
    let qx = x1 + t * dx;
    let qy = y1 + t * dy;
    (px - qx).hypot(py - qy) <= tol
}

/// Light + deep ERC combined.
pub fn erc_full(s: &ReplaceSchematic, doc: &SchematicDocument) -> Vec<ErcViolation> {
    erc_full_with_options(s, doc, false)
}

pub fn erc_full_with_options(
    s: &ReplaceSchematic,
    doc: &SchematicDocument,
    strict: bool,
) -> Vec<ErcViolation> {
    full_on_nets(s, doc, strict, &document_row_nets(s, doc)).violations
}

fn document_row_nets(s: &ReplaceSchematic, doc: &SchematicDocument) -> Vec<ErcNet> {
    let power = doc.power_symbols.iter().map(|p| p.name.trim()).collect();
    row_nets(s, &named_endpoint_nets_from_doc(doc), &power)
}

/// Prepare persistence rows and both stages of desktop ERC from one snapshot.
pub fn document_erc(
    doc: &SchematicDocument,
    strict: bool,
) -> (ReplaceSchematic, Vec<DocumentDiagnostic>, Vec<ErcViolation>) {
    let (body, diagnostics, report) = document_erc_with_locations(doc, strict);
    (body, diagnostics, report.violations)
}

/// The desktop keeps label identity by original report index, independent of
/// panel sorting and active-sheet filtering. Protocol violations stay unchanged.
#[derive(Default)]
pub struct LocatedErc {
    pub violations: Vec<ErcViolation>,
    pub dangling_labels: HashMap<usize, DocumentNetLabel>,
}

pub fn document_erc_with_locations(
    doc: &SchematicDocument,
    strict: bool,
) -> (ReplaceSchematic, Vec<DocumentDiagnostic>, LocatedErc) {
    let mut membership = ErcMembership::default();
    let mut endpoints = ErcEndpoints::default();
    let (body, diagnostics) = doc.project_schematic(|core, snapshot, excluded| {
        endpoints = ErcEndpoints::resolve(core, snapshot);
        // Save still normalizes its own rows. ERC excludes typed and marked
        // no-connects from inference without losing raw wired conflicts.
        let mut marked = doc.erc_marked_pins();
        for pin in excluded {
            if let Some(symbol) = core.symbol(pin.symbol) {
                marked.insert((symbol.reference.clone(), pin.key.0.clone()));
            }
        }
        doc.extend_erc_marked_pins(snapshot, &mut marked);
        let mut changes = HashMap::new();
        for stack in doc.erc_stack_assignments(snapshot, &marked) {
            for (pin, _) in stack.changes {
                changes.insert(pin, stack.target);
            }
        }
        for (pin, raw) in &snapshot.pin_nets {
            let Some(symbol) = core.symbol(pin.symbol) else {
                continue;
            };
            let id = changes.get(pin).unwrap_or(raw);
            membership.add(
                id.into_uuid(),
                snapshot.nets[id].name.as_deref(),
                &symbol.reference,
                pin.key.as_str(),
            );
            if !marked.is_empty() {
                let key = (symbol.reference.clone(), pin.key.0.clone());
                if marked.contains(&key) {
                    membership.mark_no_connect(
                        raw.into_uuid(),
                        key,
                        snapshot.nets[raw].pins.len() > 1,
                    );
                }
            }
        }
    });
    let nets = membership.finish(
        &endpoints,
        doc.net_labels
            .iter()
            .map(|l| l.name.as_str())
            .chain(doc.power_symbols.iter().map(|p| p.name.as_str()))
            .chain(
                doc.wire_segments
                    .iter()
                    .filter_map(|w| w.net_name.as_deref()),
            ),
    );
    let findings = full_on_nets(&body, doc, strict, &nets);
    (body, diagnostics, findings)
}

fn full_on_nets(
    s: &ReplaceSchematic,
    doc: &SchematicDocument,
    strict: bool,
    nets: &[ErcNet],
) -> LocatedErc {
    let pin_types = collect_pin_types_from_doc(doc);
    let mut out = erc_light_on_nets(s, nets, &pin_types);
    out.extend(erc_deep_on_nets(s, doc, nets, &pin_types));
    if strict {
        for v in &mut out {
            if v.code == "ERC_OUTPUT_CONFLICT" {
                v.severity = ErcSeverity::Error;
            }
        }
    }
    out.sort_by(|a, b| a.code.cmp(&b.code));
    out.dedup_by(|a, b| a.code == b.code && a.message == b.message);
    with_dangling_labels(doc, out)
}

// Insert after message deduplication. Two distinct labels can have identical
// messages, even on the same sheet.
fn with_dangling_labels(doc: &SchematicDocument, mut violations: Vec<ErcViolation>) -> LocatedErc {
    const CODE: &str = "ERC_DANGLING_LABEL";
    let mut dangling_labels = HashMap::new();
    let first = violations.partition_point(|v| v.code.as_str() < CODE);
    let mut issues = Vec::new();
    for label in &doc.net_labels {
        if label.kind != NetLabelKind::Local {
            continue;
        }
        let pos = label.position;
        let attached = doc.wire_segments.iter().any(|seg| {
            seg.sheet_id == label.sheet_id
                && point_on_segment(
                    pos.x,
                    pos.y,
                    seg.start.x,
                    seg.start.y,
                    seg.end.x,
                    seg.end.y,
                    8.0,
                )
        });
        if !attached {
            dangling_labels.insert(first + issues.len(), label.clone());
            issues.push(ErcViolation {
                code: CODE.into(),
                severity: ErcSeverity::Info,
                message: format!("Label '{}' is not attached to a wire segment", label.name),
                detail: None,
                instance_ref: None,
                net_name: Some(label.name.clone()),
                pin_name: None,
            });
        }
    }
    violations.splice(first..first, issues);
    LocatedErc {
        violations,
        dangling_labels,
    }
}

pub fn has_blocking_erc(violations: &[ErcViolation]) -> bool {
    violations.iter().any(|v| v.severity == ErcSeverity::Error)
}

/// Map ERC violations to document markers for canvas display / persistence.
pub fn violations_to_erc_markers(
    violations: &[ErcViolation],
    sheet_id: &str,
    default_pos: (f64, f64),
) -> Vec<crate::models::DocumentErcMarker> {
    use crate::models::{DocumentErcMarker, DocumentPoint};
    violations
        .iter()
        .map(|v| DocumentErcMarker {
            id: uuid::Uuid::new_v4(),
            sheet_id: sheet_id.to_string(),
            severity: format!("{:?}", v.severity).to_ascii_lowercase(),
            code: v.code.clone(),
            message: v.message.clone(),
            position: DocumentPoint {
                x: default_pos.0,
                y: default_pos.1,
            },
            instance_ref: v.instance_ref.clone(),
            net_name: v.net_name.clone(),
        })
        .collect()
}

/// Mirrors what `handlers::designs::put_schematic` -> `replace_with_document`
/// would actually do with this payload — `validate_topology`, then build the
/// same `SchematicDocument` via `from_replace_schematic` and run
/// `validate_document_geometry` on it — so `POST .../schematic/validate`
/// never tells the caller a payload is clean when the write path would
/// record diagnostics (or reject it) for the same document (tokito#667
/// phase 1 slice C fix round; previously this preflight skipped document
/// geometry entirely and could say "valid" right before a write 400'd).
pub fn validation_report(s: &ReplaceSchematic) -> SchematicValidationReport {
    if let Err(e) = validate_topology(s) {
        return SchematicValidationReport {
            topology_ok: false,
            topology_error: Some(e.to_string()),
            document_diagnostics: vec![],
            erc_warnings: vec![],
        };
    }
    let doc = SchematicDocument::from_replace_schematic(s);
    match validate_document_geometry(&doc) {
        Ok(document_diagnostics) => SchematicValidationReport {
            topology_ok: true,
            topology_error: None,
            document_diagnostics,
            erc_warnings: erc_light(s),
        },
        Err(e) => SchematicValidationReport {
            topology_ok: false,
            topology_error: Some(e.to_string()),
            document_diagnostics: vec![],
            erc_warnings: vec![],
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{
        Position, ReplaceSchematic, SchematicInstanceInput, SchematicNetInput, SchematicPinInput,
    };

    fn minimal_ok() -> ReplaceSchematic {
        ReplaceSchematic {
            instances: vec![SchematicInstanceInput {
                id: None,
                part_id: None,
                ref_des: "U1".into(),
                position: Some(Position { x: 0.0, y: 0.0 }),
                rotation: 0.0,
                meta: None,
            }],
            nets: vec![SchematicNetInput {
                id: None,
                name: "GND".into(),
            }],
            pins: vec![SchematicPinInput {
                instance_ref: "U1".into(),
                pin_name: "g".into(),
                net_name: "GND".into(),
            }],
        }
    }

    #[test]
    fn topology_accepts_minimal() {
        validate_topology(&minimal_ok()).unwrap();
    }

    #[test]
    fn erc_does_not_request_a_procurement_part_for_a_virtual_flag() {
        let mut schematic = minimal_ok();
        schematic.instances[0].ref_des = "#FLG01".into();
        schematic.pins[0].instance_ref = "#FLG01".into();
        let check = |schematic: &ReplaceSchematic| {
            erc_light_with_context(schematic, &HashMap::new(), &HashSet::new())
        };
        let physical = check(&schematic);
        assert!(physical.iter().any(|v| v.code == "ERC_MISSING_PART_ID"));
        schematic.instances[0].meta =
            Some(serde_json::json!({"symbol_id": "power:PWR_FLAG", "footprint_ref": null}));
        let virtual_flag = check(&schematic);
        assert!(!virtual_flag.iter().any(|v| v.code == "ERC_MISSING_PART_ID"));
        let electrical_codes = |findings: Vec<ErcViolation>| {
            findings
                .into_iter()
                .map(|v| v.code)
                .filter(|code| code != "ERC_MISSING_PART_ID")
                .collect::<Vec<_>>()
        };
        assert_eq!(electrical_codes(physical), electrical_codes(virtual_flag));
        schematic.instances[0].meta = Some(
            serde_json::json!({"symbol_id": "power:PWR_FLAG", "footprint_ref": "Test:Physical"}),
        );
        assert!(check(&schematic)
            .iter()
            .any(|v| v.code == "ERC_MISSING_PART_ID"));
    }

    #[test]
    fn topology_rejects_duplicate_refdes() {
        let mut s = minimal_ok();
        s.instances.push(SchematicInstanceInput {
            id: None,
            part_id: None,
            ref_des: "U1".into(),
            position: None,
            rotation: 0.0,
            meta: None,
        });
        assert!(validate_topology(&s).is_err());
    }

    #[test]
    fn topology_rejects_unknown_net_on_pin() {
        let mut s = minimal_ok();
        s.pins[0].net_name = "MISSING".into();
        assert!(validate_topology(&s).is_err());
    }

    #[test]
    fn erc_flags_single_pin_net() {
        let w = erc_light(&minimal_ok());
        assert!(w.iter().any(|v| v.code == "ERC_SINGLE_PIN_NET"));
    }

    /// Board: tracking down which part/pin a `ERC_SINGLE_PIN_NET` /
    /// `ERC_POWER_IN_NO_DRIVER` advisory actually pointed at required
    /// reproducing the whole design by hand — both violations carried
    /// `instance_ref`/`pin_name: None`, just a net name, even though the
    /// data to fill them in (`net_owner`, `net_pins`) already existed.
    #[test]
    fn erc_single_pin_net_names_the_owning_pin() {
        let w = erc_light(&minimal_ok());
        let v = w
            .iter()
            .find(|v| v.code == "ERC_SINGLE_PIN_NET")
            .expect("single-pin net fires");
        assert!(v.instance_ref.is_some(), "{v:?}");
        assert!(v.pin_name.is_some(), "{v:?}");
        assert!(
            v.message.contains('.'),
            "message should name ref.pin: {v:?}"
        );
    }

    #[test]
    fn erc_power_in_no_driver_names_the_owning_pin() {
        let doc = doc_with_typed_pins(&[("U1", "VDD", ElectricalPinType::PowerIn)]);
        let s = replace_with_net(&[("U1", "VDD")], "+3V3");
        let v = erc_deep(&s, &doc);
        let violation = v
            .iter()
            .find(|v| v.code == "ERC_POWER_IN_NO_DRIVER")
            .expect("undriven power input fires");
        assert_eq!(violation.instance_ref.as_deref(), Some("U1"));
        assert_eq!(violation.pin_name.as_deref(), Some("VDD"));
    }

    #[test]
    fn erc_missing_footprint_ignores_power_symbols_but_not_components() {
        let mut doc = SchematicDocument::empty();
        let mut rail = test_symbol("PWR1", 0.0, 0.0, (0.0, 40.0));
        rail.part_id = Some(Uuid::new_v4());
        rail.symbol_id = Some("power:+5V".into());
        let mut resistor = test_symbol("R1", 80.0, 0.0, (-40.0, 0.0));
        resistor.part_id = Some(Uuid::new_v4());
        resistor.symbol_id = Some("Device:R".into());
        doc.symbols.extend([rail, resistor]);

        let warnings = erc_deep(&minimal_ok(), &doc);
        assert!(!warnings.iter().any(|v| {
            v.code == "ERC_MISSING_FOOTPRINT" && v.instance_ref.as_deref() == Some("PWR1")
        }));
        assert!(warnings.iter().any(|v| {
            v.code == "ERC_MISSING_FOOTPRINT" && v.instance_ref.as_deref() == Some("R1")
        }));
    }

    #[test]
    fn erc_full_skips_single_pin_net_with_document_label() {
        let s = single_pin_replace("LED_PATH");
        let mut doc = doc_with_typed_pins(&[("J1", "D+", ElectricalPinType::Passive)]);
        doc.net_labels.push(crate::models::DocumentNetLabel {
            kicad_global_scope: false,
            text_height_nm: None,
            shape: None,
            id: Uuid::new_v4(),
            sheet_id: "root".into(),
            name: "LED_PATH".into(),
            kind: NetLabelKind::Local,
            position: DocumentPoint { x: 0.0, y: 0.0 },
            orientation: crate::models::PinOrientation::Right,
            anchor: None,
        });

        let w = erc_full_with_options(&s, &doc, false);
        assert!(
            !w.iter().any(|v| v.code == "ERC_SINGLE_PIN_NET"),
            "net-label endpoint should not look like a floating stub: {w:?}"
        );
    }

    #[test]
    fn erc_full_skips_single_pin_net_with_power_symbol() {
        let s = single_pin_replace("GND");
        let mut doc = doc_with_typed_pins(&[("J1", "GND", ElectricalPinType::PowerIn)]);
        doc.power_symbols.push(crate::models::DocumentPowerSymbol {
            id: Uuid::new_v4(),
            sheet_id: "root".into(),
            name: "GND".into(),
            position: DocumentPoint { x: 0.0, y: 0.0 },
            anchor: None,
        });

        let w = erc_full_with_options(&s, &doc, false);
        assert!(
            !w.iter().any(|v| v.code == "ERC_SINGLE_PIN_NET"),
            "power symbol endpoint should not look like a floating stub: {w:?}"
        );
    }

    // ───────────────────────────────────────────────────────────────────
    // erc_light_with_pin_types — the noise-killer.
    //
    // Setup: a single placed instance with one pin attached to a net,
    // the net name varies between "real" (`VBUS`) and auto-generated
    // placeholder (`NET`, `N$1`). Lone-pin nets fire SINGLE_PIN_NET
    // unconditionally with the empty type map (legacy behaviour) and
    // get filtered by pin electrical type when the map is populated.
    // ───────────────────────────────────────────────────────────────────

    fn single_pin_replace(net_name: &str) -> ReplaceSchematic {
        ReplaceSchematic {
            instances: vec![SchematicInstanceInput {
                id: None,
                part_id: None,
                ref_des: "J1".into(),
                position: Some(Position { x: 0.0, y: 0.0 }),
                rotation: 0.0,
                meta: None,
            }],
            nets: vec![SchematicNetInput {
                id: None,
                name: net_name.into(),
            }],
            pins: vec![SchematicPinInput {
                instance_ref: "J1".into(),
                pin_name: "D+".into(),
                net_name: net_name.into(),
            }],
        }
    }

    fn pin_types(
        rd: &str,
        pn: &str,
        et: ElectricalPinType,
    ) -> HashMap<(String, String), ElectricalPinType> {
        let mut m = HashMap::new();
        m.insert((rd.into(), pn.into()), et);
        m
    }

    #[test]
    fn erc_light_legacy_call_unchanged_with_empty_map() {
        // erc_light(s) must behave exactly like erc_light_with_pin_types(s, &HashMap::new()).
        // This is the back-compat guarantee — existing callers see no change.
        let s = single_pin_replace("VBUS");
        let legacy = erc_light(&s);
        let new = erc_light_with_pin_types(&s, &HashMap::new());
        assert_eq!(
            legacy.iter().map(|v| &v.code).collect::<Vec<_>>(),
            new.iter().map(|v| &v.code).collect::<Vec<_>>(),
            "erc_light and erc_light_with_pin_types(empty) must agree"
        );
    }

    #[test]
    fn erc_skips_single_pin_net_for_no_connect_pin_on_placeholder_net() {
        // The flagship case: USB-C receptacle pin marked as no_connect by
        // the catalog, wired only to an auto-named placeholder net. This
        // is the noise pattern users were drowning in. With the type map
        // populated, ERC must SKIP this warning.
        let s = single_pin_replace("NET");
        let types = pin_types("J1", "D+", ElectricalPinType::NoConnect);
        let w = erc_light_with_pin_types(&s, &types);
        assert!(
            !w.iter().any(|v| v.code == "ERC_SINGLE_PIN_NET"),
            "no_connect pin on placeholder net should be silent, got: {w:?}"
        );
    }

    #[test]
    fn erc_skips_single_pin_net_for_unspecified_pin_on_generated_n_dollar_net() {
        // N$<digits> is the document-side autogen name; `NET` is the
        // connectivity-rebuild fallback. Both are placeholder patterns;
        // both must be filtered for benign pin types.
        let s = single_pin_replace("N$7");
        let types = pin_types("J1", "D+", ElectricalPinType::Unspecified);
        let w = erc_light_with_pin_types(&s, &types);
        assert!(
            !w.iter().any(|v| v.code == "ERC_SINGLE_PIN_NET"),
            "Unspecified pin on N$N net should be silent, got: {w:?}"
        );
    }

    #[test]
    fn erc_keeps_single_pin_net_for_passive_pin_on_placeholder_net() {
        // tokito#604: a Passive-typed pin (the type ordinary R/L/C pins
        // carry) stranded alone on an auto-named placeholder net is a real
        // floating component — e.g. a bypass cap left with both pins
        // refused onto their own N$ nets. It must fire even though the
        // net name looks auto-generated.
        let s = single_pin_replace("NET");
        let types = pin_types("J1", "D+", ElectricalPinType::Passive);
        let w = erc_light_with_pin_types(&s, &types);
        assert!(
            w.iter().any(|v| v.code == "ERC_SINGLE_PIN_NET"),
            "Passive pin on placeholder net should still fire — it's a real floating \
             component, got: {w:?}"
        );
    }

    #[test]
    fn erc_keeps_single_pin_net_for_input_pin_on_placeholder_net() {
        // An Input pin on a placeholder net is a REAL bug — the input is
        // not being driven by anything. Must fire even on placeholder
        // names. Same goes for PowerIn and Output.
        let s = single_pin_replace("NET");
        let types = pin_types("J1", "D+", ElectricalPinType::Input);
        let w = erc_light_with_pin_types(&s, &types);
        assert!(
            w.iter().any(|v| v.code == "ERC_SINGLE_PIN_NET"),
            "Input pin should still fire — it's a real floating input"
        );
    }

    #[test]
    fn erc_keeps_single_pin_net_for_user_named_real_net() {
        // User-named nets fire unconditionally even with benign pin
        // types — if the user wrote `VBUS -> (J1.VBUS)` and forgot the
        // decap, that's a real topology bug, not auto-generated noise.
        let s = single_pin_replace("VBUS");
        let types = pin_types("J1", "D+", ElectricalPinType::NoConnect);
        let w = erc_light_with_pin_types(&s, &types);
        assert!(
            w.iter().any(|v| v.code == "ERC_SINGLE_PIN_NET"),
            "user-named single-pin net should still fire regardless of pin type"
        );
    }

    #[test]
    fn erc_skips_placeholder_named_singleton_even_with_no_pin_type_known() {
        // Edge case: net is placeholder-named but we have no type info
        // for the lone pin (Sym.pin_electrical was empty for that
        // symbol). The connectivity rebuild only emits `NET` / `N$N`
        // for *implicit* groups — those are never user-meaningful nets
        // so we conservatively skip rather than spam. Real connections
        // would have been given a user-defined net name upstream.
        let s = single_pin_replace("NET");
        let w = erc_light_with_pin_types(&s, &HashMap::new());
        assert!(
            !w.iter().any(|v| v.code == "ERC_SINGLE_PIN_NET"),
            "placeholder-named net with unknown lone-pin type should be skipped"
        );
    }

    #[test]
    fn erc_markers_from_violations() {
        let v = erc_light(&minimal_ok());
        let markers = violations_to_erc_markers(&v, "root", (0.0, 0.0));
        assert_eq!(markers.len(), v.len());
    }

    fn doc_with_typed_pins(
        types: &[(&str, &str, ElectricalPinType)],
    ) -> crate::models::SchematicDocument {
        use crate::models::{
            DocumentPin, DocumentPoint, DocumentSymbol, MirrorMode, PinOrientation,
        };
        use std::collections::BTreeMap;
        let mut doc = crate::models::SchematicDocument::empty();
        let mut by_ref: BTreeMap<&str, Vec<(&str, ElectricalPinType)>> = BTreeMap::new();
        for (r, p, t) in types {
            by_ref.entry(r).or_default().push((p, *t));
        }
        for (r, pins) in by_ref {
            doc.symbols.push(DocumentSymbol {
                id: uuid::Uuid::new_v4(),
                sheet_id: "root".into(),
                part_id: None,
                symbol_id: None,
                ref_des: r.to_string(),
                value: None,
                position: DocumentPoint { x: 0.0, y: 0.0 },
                rotation: 0.0,
                mirror: MirrorMode::None,
                fields: BTreeMap::new(),
                footprint_ref: None,
                pins: pins
                    .into_iter()
                    .map(|(p, t)| DocumentPin {
                        key: Some(p.to_string()),
                        number: Some(p.to_string()),
                        name: p.to_string(),
                        electrical_type: t,
                        offset: DocumentPoint { x: 0.0, y: 0.0 },
                        orientation: PinOrientation::Right,
                        visible: true,
                    })
                    .collect(),
            });
        }
        doc
    }

    fn replace_with_net(pins: &[(&str, &str)], net: &str) -> ReplaceSchematic {
        ReplaceSchematic {
            instances: pins
                .iter()
                .map(|(r, _)| SchematicInstanceInput {
                    id: None,
                    part_id: None,
                    ref_des: r.to_string(),
                    position: None,
                    rotation: 0.0,
                    meta: None,
                })
                .collect(),
            nets: vec![SchematicNetInput {
                id: None,
                name: net.into(),
            }],
            pins: pins
                .iter()
                .map(|(r, p)| SchematicPinInput {
                    instance_ref: r.to_string(),
                    pin_name: p.to_string(),
                    net_name: net.into(),
                })
                .collect(),
        }
    }

    #[test]
    fn erc_pin_matrix_flags_output_vs_output() {
        let doc = doc_with_typed_pins(&[
            ("U1", "1", ElectricalPinType::Output),
            ("U2", "1", ElectricalPinType::Output),
        ]);
        let s = replace_with_net(&[("U1", "1"), ("U2", "1")], "CLK");
        let v = erc_deep(&s, &doc);
        assert!(
            v.iter()
                .any(|x| x.code == "ERC_PIN_CONFLICT" && x.severity == ErcSeverity::Error),
            "{v:?}"
        );
    }

    fn reviewed_vcap_fixture(
        pins: &[(&str, &str, ElectricalPinType)],
    ) -> (SchematicDocument, ReplaceSchematic) {
        let mut doc = doc_with_typed_pins(pins);
        let profile = &REVIEWED_POWER_DRIVERS[0];
        for symbol in &mut doc.symbols {
            if symbol.pins.len() == profile.pins.len() {
                symbol.symbol_id = Some(profile.symbol_id.into());
                symbol.footprint_ref = Some(profile.footprint.into());
                for pin in &mut symbol.pins {
                    pin.name = "VCAP".into();
                }
            }
        }
        let mut schematic = replace_with_net(
            &pins.iter().map(|(r, p, _)| (*r, *p)).collect::<Vec<_>>(),
            "NOT_A_MAGIC_NET_NAME",
        );
        schematic.instances = doc.to_replace_schematic().0.instances;
        (doc, schematic)
    }

    #[test]
    fn erc_reviewed_vcap_pair_counts_as_one_driver_even_in_strict_mode() {
        use ElectricalPinType::{PowerIn, PowerOut};
        let (doc, schematic) = reviewed_vcap_fixture(&[
            ("U1", "48", PowerOut),
            ("U1", "73", PowerOut),
            ("U2", "1", PowerIn),
        ]);
        for strict in [false, true] {
            let results = erc_full_with_options(&schematic, &doc, strict);
            assert!(
                !results.iter().any(|v| matches!(
                    v.code.as_str(),
                    "ERC_PIN_CONFLICT" | "ERC_OUTPUT_CONFLICT" | "ERC_POWER_IN_NO_DRIVER"
                )),
                "{results:?}"
            );
        }
    }

    #[test]
    fn erc_reviewed_vcap_does_not_hide_independent_output_or_other_mcu() {
        use ElectricalPinType::{Output, PowerOut};
        for (pins, expected_conflicts) in [
            (
                vec![
                    ("U1", "48", PowerOut),
                    ("U1", "73", PowerOut),
                    ("U2", "1", Output),
                ],
                2,
            ),
            (
                vec![
                    ("U1", "48", PowerOut),
                    ("U1", "73", PowerOut),
                    ("U2", "48", PowerOut),
                    ("U2", "73", PowerOut),
                ],
                4,
            ),
        ] {
            let (doc, schematic) = reviewed_vcap_fixture(&pins);
            let results = erc_full_with_options(&schematic, &doc, true);
            assert_eq!(
                results
                    .iter()
                    .filter(|v| v.code == "ERC_PIN_CONFLICT")
                    .count(),
                expected_conflicts,
                "{results:?}"
            );
            let output = results
                .iter()
                .find(|v| v.code == "ERC_OUTPUT_CONFLICT")
                .unwrap();
            assert_eq!(output.severity, ErcSeverity::Error);
            assert!(output.message.ends_with("(2)"), "{results:?}");
        }
    }

    #[test]
    fn erc_reviewed_vcap_does_not_absorb_power_flags_or_cover_other_rails() {
        use ElectricalPinType::{PowerIn, PowerOut};
        let (doc, mut schematic) = reviewed_vcap_fixture(&[
            ("U1", "48", PowerOut),
            ("U1", "73", PowerOut),
            ("#FLG01", "1", PowerOut),
            ("#FLG02", "1", PowerOut),
            ("U3", "1", PowerIn),
        ]);
        schematic.nets.push(SchematicNetInput {
            id: None,
            name: "OTHER_RAIL".into(),
        });
        schematic.pins.last_mut().unwrap().net_name = "OTHER_RAIL".into();
        let results = erc_full_with_options(&schematic, &doc, true);
        assert!(
            results
                .iter()
                .any(|v| { v.code == "ERC_OUTPUT_CONFLICT" && v.message.ends_with("(3)") }),
            "{results:?}"
        );
        assert!(
            results.iter().any(|v| {
                v.code == "ERC_PIN_CONFLICT"
                    && v.message.contains("#FLG01")
                    && v.message.contains("#FLG02")
            }),
            "{results:?}"
        );
        assert!(
            results.iter().any(|v| {
                v.code == "ERC_POWER_IN_NO_DRIVER" && v.net_name.as_deref() == Some("OTHER_RAIL")
            }),
            "{results:?}"
        );
    }

    #[test]
    fn erc_reviewed_vcap_requires_exact_identity_even_with_same_named_power_outputs() {
        use ElectricalPinType::PowerOut;
        for case in 0..6 {
            let (mut doc, mut schematic) =
                reviewed_vcap_fixture(&[("U1", "48", PowerOut), ("U1", "73", PowerOut)]);
            let symbol = &mut doc.symbols[0];
            match case {
                0 => symbol.symbol_id = Some("MCU_Custom:STM32H743VITx".into()),
                1 => symbol.footprint_ref = Some("Package_QFP:LQFP-144".into()),
                2 => symbol.pins[0].number = Some("47".into()),
                3 => schematic.instances[0].id = Some(uuid::Uuid::new_v4()),
                4 => schematic.instances.push(schematic.instances[0].clone()),
                _ => symbol.pins.push(symbol.pins[0].clone()),
            }
            let results = erc_deep(&schematic, &doc);
            assert!(
                results.iter().any(|v| v.code == "ERC_PIN_CONFLICT"),
                "case {case}: {results:?}"
            );
            assert!(
                results.iter().any(|v| v.code == "ERC_OUTPUT_CONFLICT"),
                "case {case}: {results:?}"
            );
        }
    }

    /// Board: a placeholder symbol (catalog couldn't resolve its
    /// `symbol_id`) defaults every pin to `Unspecified` — not because the
    /// real part has vague pin types, but because the real part is
    /// unknown. That's already reported once via the "N part(s) are not
    /// in the catalog" summary; running the pin-conflict matrix on it too
    /// restated the same fact once per pin-pair (44+ entries for one
    /// 4-pin placeholder header on a design manually tested this way).
    /// A symbol carrying `MISSING_SYMBOL_FIELD` must be excluded from the
    /// matrix even when its `Unspecified` pin would otherwise conflict
    /// with a real `Bidirectional` pin.
    #[test]
    fn erc_pin_matrix_excludes_placeholder_symbol_pins() {
        let mut doc = doc_with_typed_pins(&[
            ("U1", "34", ElectricalPinType::Bidirectional),
            ("J1", "2", ElectricalPinType::Unspecified),
        ]);
        doc.symbols
            .iter_mut()
            .find(|s| s.ref_des == "J1")
            .expect("J1 present")
            .fields
            .insert(
                crate::models::MISSING_SYMBOL_FIELD.to_string(),
                "Connector:Pin_Header".into(),
            );
        let s = replace_with_net(&[("U1", "34"), ("J1", "2")], "SWDIO");
        let v = erc_deep(&s, &doc);
        assert!(
            !v.iter().any(|x| x.code == "ERC_PIN_CONFLICT"),
            "a placeholder symbol's pins must not feed the conflict matrix: {v:?}"
        );
    }

    #[test]
    fn erc_pin_matrix_flags_connected_no_connect_pin() {
        let doc = doc_with_typed_pins(&[
            ("U1", "1", ElectricalPinType::NoConnect),
            ("R1", "1", ElectricalPinType::Passive),
        ]);
        let s = replace_with_net(&[("U1", "1"), ("R1", "1")], "N1");
        let v = erc_deep(&s, &doc);
        assert!(
            v.iter()
                .any(|x| x.code == "ERC_PIN_CONFLICT" && x.severity == ErcSeverity::Error),
            "{v:?}"
        );
    }

    #[test]
    fn erc_input_without_driver_warns_and_passive_drives() {
        let doc = doc_with_typed_pins(&[
            ("U1", "1", ElectricalPinType::Input),
            ("U2", "1", ElectricalPinType::Input),
        ]);
        let s = replace_with_net(&[("U1", "1"), ("U2", "1")], "SIG");
        let v = erc_deep(&s, &doc);
        assert!(v.iter().any(|x| x.code == "ERC_INPUT_NOT_DRIVEN"), "{v:?}");

        let doc = doc_with_typed_pins(&[
            ("U1", "1", ElectricalPinType::Input),
            ("R1", "1", ElectricalPinType::Passive),
        ]);
        let s = replace_with_net(&[("U1", "1"), ("R1", "1")], "SIG");
        let v = erc_deep(&s, &doc);
        assert!(
            !v.iter().any(|x| x.code == "ERC_INPUT_NOT_DRIVEN"),
            "passive drives: {v:?}"
        );
    }

    // ─────────────────────────────────────────────────────────────────────
    // validate_op against a projected document
    // ─────────────────────────────────────────────────────────────────────

    fn doc_with_symbol(ref_des: &str, x: f64, y: f64) -> SchematicDocument {
        use crate::models::{DocumentPin, DocumentPoint, PinOrientation};
        let mut doc = SchematicDocument::empty();
        doc.symbols.push(DocumentSymbol {
            id: Uuid::new_v4(),
            sheet_id: "root".into(),
            part_id: None,
            symbol_id: None,
            ref_des: ref_des.into(),
            value: None,
            position: DocumentPoint { x, y },
            rotation: 0.0,
            mirror: MirrorMode::None,
            fields: Default::default(),
            footprint_ref: None,
            pins: vec![DocumentPin {
                key: Some("1".into()),
                number: Some("1".into()),
                name: "1".into(),
                electrical_type: ElectricalPinType::Passive,
                offset: DocumentPoint { x: 0.0, y: 0.0 },
                orientation: PinOrientation::Right,
                visible: true,
            }],
        });
        doc
    }

    #[test]
    fn validate_add_instance_rejects_duplicate_refdes() {
        let projected = doc_with_symbol("U3", 0.0, 0.0);
        let op = SchematicEditOp::AddInstance {
            ref_des: "U3".into(),
            part_id: None,
            symbol_id: None,
            value: None,
            position: Position { x: 0.0, y: 0.0 },
            rotation: 0.0,
            summary: "dup".into(),
        };
        let err = validate_op(&op, &projected).unwrap_err();
        assert!(!err.0.is_empty(), "{err:?}");
    }

    #[test]
    fn validate_add_instance_rejects_off_grid_position() {
        let projected = SchematicDocument::empty();
        let op = SchematicEditOp::AddInstance {
            ref_des: "U1".into(),
            part_id: None,
            symbol_id: None,
            value: None,
            position: Position { x: 17.0, y: 0.0 },
            rotation: 0.0,
            summary: "off".into(),
        };
        let err = validate_op(&op, &projected).unwrap_err();
        assert!(!err.0.is_empty());
    }

    #[test]
    fn validate_add_instance_rejects_bad_refdes_shape() {
        let projected = SchematicDocument::empty();
        let op = SchematicEditOp::AddInstance {
            ref_des: "U-3".into(),
            part_id: None,
            symbol_id: None,
            value: None,
            position: Position { x: 0.0, y: 0.0 },
            rotation: 0.0,
            summary: "shape".into(),
        };
        assert!(validate_op(&op, &projected).is_err());
    }

    #[test]
    fn validate_rotate_rejects_arbitrary_degrees() {
        let projected = doc_with_symbol("U1", 0.0, 0.0);
        let op = SchematicEditOp::RotateInstance {
            ref_des: "U1".into(),
            degrees: 45,
            summary: "rot45".into(),
        };
        let err = validate_op(&op, &projected).unwrap_err();
        assert!(!err.0.is_empty());
    }

    #[test]
    fn validate_move_rejects_nan_dx() {
        let projected = doc_with_symbol("U1", 0.0, 0.0);
        let op = SchematicEditOp::MoveInstance {
            ref_des: "U1".into(),
            dx: f64::NAN,
            dy: 0.0,
            summary: "nan".into(),
        };
        let err = validate_op(&op, &projected).unwrap_err();
        assert!(!err.0.is_empty());
    }

    #[test]
    fn validate_move_rejects_off_grid_result() {
        let projected = doc_with_symbol("U1", 0.0, 0.0);
        // Pre-position 0 + dx 17 = 17, not on the 40-grid.
        let op = SchematicEditOp::MoveInstance {
            ref_des: "U1".into(),
            dx: 17.0,
            dy: 0.0,
            summary: "off".into(),
        };
        assert!(validate_op(&op, &projected).is_err());
    }

    #[test]
    fn validate_move_accepts_grid_aligned_delta() {
        let projected = doc_with_symbol("U1", 0.0, 0.0);
        let op = SchematicEditOp::MoveInstance {
            ref_des: "U1".into(),
            dx: 40.0,
            dy: -80.0,
            summary: "ok".into(),
        };
        validate_op(&op, &projected).expect("on-grid delta validates");
    }

    #[test]
    fn validate_rename_net_rejects_existing_target() {
        let mut projected = SchematicDocument::empty();
        // Seed the projected doc with both VBUS and VCC via power_symbols.
        projected.power_symbols.push(DocumentPowerSymbol {
            id: Uuid::new_v4(),
            sheet_id: "root".into(),
            name: "VBUS".into(),
            position: DocumentPoint { x: 0.0, y: 0.0 },
            anchor: None,
        });
        projected.power_symbols.push(DocumentPowerSymbol {
            id: Uuid::new_v4(),
            sheet_id: "root".into(),
            name: "VCC".into(),
            position: DocumentPoint { x: 40.0, y: 0.0 },
            anchor: None,
        });
        let op = SchematicEditOp::RenameNet {
            from: "VBUS".into(),
            to: "VCC".into(),
            summary: "merge".into(),
        };
        let err = validate_op(&op, &projected).unwrap_err();
        assert!(!err.0.is_empty());
    }

    #[test]
    fn validate_rename_net_rejects_missing_source() {
        let projected = SchematicDocument::empty();
        let op = SchematicEditOp::RenameNet {
            from: "VBUS".into(),
            to: "VIN".into(),
            summary: "missing".into(),
        };
        assert!(validate_op(&op, &projected).is_err());
    }

    #[test]
    fn validate_rename_instance_rejects_collision() {
        let mut projected = doc_with_symbol("U3", 0.0, 0.0);
        let mut other = doc_with_symbol("U2", 40.0, 0.0);
        projected.symbols.append(&mut other.symbols);
        let op = SchematicEditOp::RenameInstance {
            from_ref_des: "U3".into(),
            to_ref_des: "U2".into(),
            summary: "collide".into(),
        };
        assert!(validate_op(&op, &projected).is_err());
    }

    #[test]
    fn validate_connect_pins_requires_existing_instances() {
        let projected = doc_with_symbol("U1", 0.0, 0.0);
        let op = SchematicEditOp::ConnectPins {
            net_name: "VBUS".into(),
            pins: vec![("U1".into(), "1".into()), ("U2".into(), "1".into())],
            summary: "missing U2".into(),
        };
        assert!(validate_op(&op, &projected).is_err());
    }

    #[test]
    fn erc_does_not_report_an_empty_placeholder_net_as_unused() {
        let mut s = minimal_ok();
        s.nets.push(SchematicNetInput {
            id: None,
            name: "N$42".into(),
        });
        let warnings = erc_light(&s);
        assert!(!warnings
            .iter()
            .any(|v| { v.code == "ERC_UNUSED_NET" && v.net_name.as_deref() == Some("N$42") }));
    }

    #[test]
    fn erc_still_reports_an_empty_user_named_net_as_unused() {
        let mut s = minimal_ok();
        s.nets.push(SchematicNetInput {
            id: None,
            name: "SENSE_BUS".into(),
        });
        let warnings = erc_light(&s);
        assert!(warnings
            .iter()
            .any(|v| { v.code == "ERC_UNUSED_NET" && v.net_name.as_deref() == Some("SENSE_BUS") }));
    }

    #[test]
    fn mark_no_connect_validates_pin_and_projects_marker() {
        let mut projected = doc_with_symbol("J1", 80.0, 120.0);
        let op = SchematicEditOp::MarkNoConnect {
            ref_des: "J1".into(),
            pin_name: "1".into(),
            summary: "unused".into(),
        };
        validate_op(&op, &projected).expect("known pin validates");
        apply_op_to_projected(&mut projected, &op);
        assert_eq!(projected.no_connects.len(), 1);
        assert_eq!(projected.no_connects[0].position.x, 80.0);

        let missing = SchematicEditOp::MarkNoConnect {
            ref_des: "J1".into(),
            pin_name: "99".into(),
            summary: "bad".into(),
        };
        assert!(validate_op(&missing, &projected).is_err());
    }

    #[test]
    fn validate_disconnect_pin_rejects_floating_pin() {
        // pin '1' on U1 has no connected wire in `doc_with_symbol`
        let projected = doc_with_symbol("U1", 0.0, 0.0);
        let op = SchematicEditOp::DisconnectPin {
            ref_des: "U1".into(),
            pin_name: "1".into(),
            summary: "no-op".into(),
        };
        assert!(validate_op(&op, &projected).is_err());
    }

    #[test]
    fn validate_disconnect_pin_accepts_direct_power_terminal() {
        let mut projected = doc_with_symbol("U1", 0.0, 0.0);
        projected.power_symbols.push(DocumentPowerSymbol {
            id: Uuid::new_v4(),
            sheet_id: "root".into(),
            name: "GND".into(),
            position: DocumentPoint { x: 0.0, y: 0.0 },
            anchor: None,
        });
        let op = SchematicEditOp::DisconnectPin {
            ref_des: "U1".into(),
            pin_name: "1".into(),
            summary: "direct power terminal".into(),
        };

        validate_op(&op, &projected).expect("power terminal on pin is a real connection");
    }

    #[test]
    fn validate_batch_against_catches_cross_op_conflict() {
        // Two AddInstance ops with the same refdes.
        let doc = SchematicDocument::empty();
        let op1 = SchematicEditOp::AddInstance {
            ref_des: "U3".into(),
            part_id: None,
            symbol_id: None,
            value: None,
            position: Position { x: 0.0, y: 0.0 },
            rotation: 0.0,
            summary: "first".into(),
        };
        let op2 = SchematicEditOp::AddInstance {
            ref_des: "U3".into(),
            part_id: None,
            symbol_id: None,
            value: None,
            position: Position { x: 40.0, y: 0.0 },
            rotation: 0.0,
            summary: "dup".into(),
        };
        // Each op validates individually against the empty pre-batch doc.
        validate_op(&op1, &doc).expect("op1 standalone");
        validate_op(&op2, &doc).expect("op2 standalone against empty doc");

        let batch = SchematicEditBatch {
            ops: vec![op1, op2],
            op_provenance: vec![],
            provenance: vec![],
            base_document_revision: [0u8; 16],
            failure_note: None,
        };
        let err = validate_batch_against(&batch, &doc).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("op[1]"), "got {msg}");
    }

    #[test]
    fn apply_add_then_validate_move_uses_projected_position() {
        // Virtual apply leaves the new symbol at (40, 0); a MoveInstance
        // with dx=40 then validates against the post-add projected doc.
        let mut projected = SchematicDocument::empty();
        let add = SchematicEditOp::AddInstance {
            ref_des: "C1".into(),
            part_id: None,
            symbol_id: None,
            value: None,
            position: Position { x: 40.0, y: 0.0 },
            rotation: 0.0,
            summary: "add".into(),
        };
        validate_op(&add, &projected).unwrap();
        apply_op_to_projected(&mut projected, &add);

        let mv = SchematicEditOp::MoveInstance {
            ref_des: "C1".into(),
            dx: 40.0,
            dy: 0.0,
            summary: "shift".into(),
        };
        validate_op(&mv, &projected).expect("move sees added symbol");
    }

    // ───────────────────────────────────────────────────────────────────
    // validate_document_geometry — tokito#667
    // ───────────────────────────────────────────────────────────────────

    fn test_symbol(ref_des: &str, x: f64, y: f64, pin_offset: (f64, f64)) -> DocumentSymbol {
        use crate::models::{DocumentPin, PinOrientation};
        DocumentSymbol {
            id: Uuid::new_v4(),
            sheet_id: "root".into(),
            part_id: None,
            symbol_id: None,
            ref_des: ref_des.to_string(),
            value: None,
            position: DocumentPoint { x, y },
            rotation: 0.0,
            mirror: MirrorMode::None,
            fields: Default::default(),
            footprint_ref: None,
            pins: vec![DocumentPin {
                key: Some("1".into()),
                number: Some("1".into()),
                name: "1".into(),
                electrical_type: ElectricalPinType::Passive,
                offset: DocumentPoint {
                    x: pin_offset.0,
                    y: pin_offset.1,
                },
                orientation: PinOrientation::Right,
                visible: true,
            }],
        }
    }

    #[test]
    fn dangling_labels_are_sheet_local_and_survive_equal_messages_1722() {
        let mut doc = SchematicDocument::empty();
        let mut child = doc.sheets[0].clone();
        child.id = "child".into();
        child.path = "/child".into();
        doc.sheets.push(child);
        doc.wire_segments.push(test_wire(
            "root",
            DocumentPoint { x: 0.0, y: 0.0 },
            DocumentPoint { x: 160.0, y: 0.0 },
        ));
        for (sheet, x) in [("root", 80.0), ("child", 80.0), ("child", 320.0)] {
            doc.net_labels.push(DocumentNetLabel {
                kicad_global_scope: false,
                text_height_nm: None,
                shape: None,
                id: Uuid::new_v4(),
                sheet_id: sheet.into(),
                position: DocumentPoint { x, y: 0.0 },
                name: "SENSE".into(),
                kind: NetLabelKind::Local,
                orientation: Default::default(),
                anchor: None,
            });
        }
        let (rows, _, full) = document_erc(&doc, false);
        for report in [erc_deep(&rows, &doc), full] {
            assert_eq!(
                report
                    .iter()
                    .filter(|v| v.code == "ERC_DANGLING_LABEL")
                    .count(),
                2,
                "{report:?}"
            );
        }
    }

    fn test_wire(sheet_id: &str, start: DocumentPoint, end: DocumentPoint) -> DocumentWireSegment {
        DocumentWireSegment {
            id: Uuid::new_v4(),
            sheet_id: sheet_id.into(),
            start,
            end,
            net_name: Some("N1".into()),
            net_id: None,
            start_pin: None,
            end_pin: None,
            start_hier: None,
            end_hier: None,
        }
    }

    /// A document shaped like real drawn content — grid-aligned symbol, a
    /// grid-aligned orthogonal wire leaving the symbol's own pin — passes.
    /// Every negative test below starts from a variant of this and breaks
    /// exactly one invariant, so a rejection can't be blamed on the wrong
    /// check firing.
    fn valid_document() -> SchematicDocument {
        let mut doc = SchematicDocument::empty();
        doc.symbols
            .push(test_symbol("U1", 200.0, 0.0, (-40.0, 0.0)));
        doc.wire_segments.push(test_wire(
            "root",
            DocumentPoint { x: 160.0, y: 0.0 },
            DocumentPoint { x: 80.0, y: 0.0 },
        ));
        doc
    }

    #[test]
    fn document_geometry_accepts_valid_document() {
        let diagnostics = validate_document_geometry(&valid_document()).unwrap();
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
    }

    #[test]
    fn document_geometry_rejects_non_orthogonal_wire() {
        let mut doc = valid_document();
        // Diagonal: x and y both change between the endpoints.
        doc.wire_segments[0].end = DocumentPoint { x: 80.0, y: 40.0 };
        let err = validate_document_geometry(&doc).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("not axis-aligned"), "got: {msg}");
    }

    /// tokito#667 phase 1 slice C fix round: on-grid is demoted from a hard
    /// rejection to a recorded diagnostic — the payload still saves.
    #[test]
    fn document_geometry_off_grid_wire_endpoint_is_a_diagnostic_not_a_rejection() {
        let mut doc = valid_document();
        // 15 world units is not a multiple of the 40-unit grid.
        doc.wire_segments[0].end = DocumentPoint { x: 15.0, y: 0.0 };
        let diagnostics = validate_document_geometry(&doc).expect("off-grid must not reject");
        assert!(
            diagnostics
                .iter()
                .any(|d| d.code == "DOC_WIRE_OFF_GRID" && d.message.contains("grid")),
            "{diagnostics:?}"
        );
    }

    /// tokito#667 phase 1 slice C fix round: on-grid is demoted from a hard
    /// rejection to a recorded diagnostic — the payload still saves.
    #[test]
    fn document_geometry_off_grid_symbol_position_is_a_diagnostic_not_a_rejection() {
        let mut doc = valid_document();
        doc.symbols[0].position = DocumentPoint { x: 201.0, y: 0.0 };
        let diagnostics = validate_document_geometry(&doc).expect("off-grid must not reject");
        assert!(
            diagnostics
                .iter()
                .any(|d| d.code == "DOC_SYMBOL_OFF_GRID" && d.message.contains("grid")),
            "{diagnostics:?}"
        );
    }

    /// tokito#667 phase 1 slice C fix round: body intrusion is demoted from
    /// a hard rejection to a recorded diagnostic — the payload still saves.
    #[test]
    fn document_geometry_wire_endpoint_inside_unrelated_symbol_body_is_a_diagnostic_not_a_rejection(
    ) {
        let mut doc = valid_document();
        // A second symbol placed so U1's wire endpoint at (80, 0) lands
        // squarely inside U2's drawn body — the wire cuts through a part it
        // isn't connected to.
        doc.symbols.push(test_symbol("U2", 80.0, 0.0, (-40.0, 0.0)));
        let diagnostics = validate_document_geometry(&doc).expect("intrusion must not reject");
        assert!(
            diagnostics
                .iter()
                .any(|d| d.code == "DOC_WIRE_INSIDE_SYMBOL_BODY"
                    && d.message.contains("lands inside symbol")
                    && d.message.contains("U2")),
            "{diagnostics:?}"
        );
    }

    #[test]
    fn document_geometry_allows_wire_endpoint_on_its_own_pin() {
        // valid_document()'s wire starts exactly at U1's own pin position
        // (160, 0), which sits inside U1's own hit-padded body rect by
        // construction (SYMBOL_HIT_PAD). That must not self-reject or
        // diagnose.
        let diagnostics = validate_document_geometry(&valid_document()).unwrap();
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
    }

    /// Bug fix (tokito#667 phase 1 slice C fix round, finding 2): the
    /// body-intrusion check must scope symbols to the wire endpoint's own
    /// `sheet_id`. `SchematicDocument` is multi-sheet and every sheet is
    /// centred on the same world origin, so two sheets that each happen to
    /// have a symbol/wire near the same coordinates must not cross-flag.
    #[test]
    fn document_geometry_body_intrusion_check_is_scoped_to_sheet_id() {
        let mut doc = SchematicDocument::empty();
        // Sheet "root": symbol U1's wire leaves from its own pin — clean.
        doc.symbols
            .push(test_symbol("U1", 200.0, 0.0, (-40.0, 0.0)));
        doc.wire_segments.push(test_wire(
            "root",
            DocumentPoint { x: 160.0, y: 0.0 },
            DocumentPoint { x: 80.0, y: 0.0 },
        ));
        // Sheet "sheet-2": a symbol U2 at the *same* world coordinates (80, 0)
        // that U1's root-sheet wire endpoint lands on. Without the sheet_id
        // filter this reads as U1's wire cutting through U2's body even
        // though they are on different sheets and never share a canvas.
        let mut u2 = test_symbol("U2", 80.0, 0.0, (-40.0, 0.0));
        u2.sheet_id = "sheet-2".into();
        doc.symbols.push(u2);
        let diagnostics = validate_document_geometry(&doc).expect("cross-sheet must not reject");
        assert!(
            !diagnostics
                .iter()
                .any(|d| d.code == "DOC_WIRE_INSIDE_SYMBOL_BODY"),
            "cross-sheet coincident content must not flag body intrusion: {diagnostics:?}"
        );
    }

    /// Bug fix (tokito#667 phase 1 slice C fix round, finding 3 follow-up):
    /// an endpoint carrying a `start_pin`/`end_pin` anchor to the symbol
    /// whose body it lands in is exempt, even when the raw coordinate no
    /// longer matches that pin's freshly recomputed world position exactly
    /// (e.g. after a symbol edit desynced the stored point from the anchor).
    #[test]
    fn document_geometry_exempts_endpoint_anchored_to_the_symbol_it_lands_in() {
        let mut doc = SchematicDocument::empty();
        doc.symbols
            .push(test_symbol("U1", 200.0, 0.0, (-40.0, 0.0)));
        // U2's body covers (80, 0) (see the sheet_id test above for the
        // rect math). Anchor the wire's end to U2's own pin "1", but give it
        // a stale coordinate slightly off U2's true pin position — the
        // anchor identity, not position equality, must drive the exemption.
        doc.symbols.push(test_symbol("U2", 80.0, 0.0, (-40.0, 0.0)));
        let u2_id = doc.symbols[1].id;
        let mut wire = test_wire(
            "root",
            DocumentPoint { x: 160.0, y: 0.0 },
            DocumentPoint { x: 80.0, y: 0.0 },
        );
        wire.end_pin = Some(DocumentPinAnchor {
            ref_des: "U2".into(),
            pin_name: "1".into(),
            symbol_id: Some(u2_id),
        });
        doc.wire_segments.push(wire);
        let diagnostics =
            validate_document_geometry(&doc).expect("anchored endpoint must not reject");
        assert!(
            !diagnostics
                .iter()
                .any(|d| d.code == "DOC_WIRE_INSIDE_SYMBOL_BODY"),
            "an endpoint anchored to the symbol it lands in must be exempt: {diagnostics:?}"
        );
    }

    /// Board: ganging a connector's own repeated same-name pins (multiple
    /// VBUS/GND pads on a USB-C receptacle, tied together on purpose per
    /// the planner prompt's multi-pin rule) routes a corner point through
    /// the connector's OWN body — a shape the anchored-endpoint exemption
    /// above doesn't cover, because the CORNER itself carries no pin
    /// anchor; only the net's OTHER segment (to the symbol's second pin)
    /// does. Two segments on the same net_id: one anchored J1.1 -> corner
    /// (unanchored, lands inside J1's body), the other corner -> J1.2
    /// (anchored). The first segment's end must be exempt because the net
    /// it belongs to terminates at J1 via the second segment.
    #[test]
    fn document_geometry_exempts_corner_through_own_body_when_net_terminates_there_via_another_segment(
    ) {
        use crate::models::{DocumentPin, PinOrientation};

        let mut doc = SchematicDocument::empty();
        doc.symbols
            .push(test_symbol("U1", 200.0, 0.0, (-40.0, 0.0)));

        // J1 at (80, 0), same body-covering position the sheet_id test
        // above uses, but with a SECOND pin so a route can terminate at J1
        // via a different segment than the one whose corner cuts through
        // J1's body.
        let mut j1 = test_symbol("J1", 80.0, 0.0, (-40.0, 0.0));
        j1.pins.push(DocumentPin {
            key: Some("2".into()),
            number: Some("2".into()),
            name: "2".into(),
            electrical_type: ElectricalPinType::Passive,
            offset: DocumentPoint { x: 40.0, y: 0.0 },
            orientation: PinOrientation::Right,
            visible: true,
        });
        let j1_id = j1.id;
        doc.symbols.push(j1);

        let shared_net = Uuid::new_v4();

        // Segment 1: U1.1 -> an unanchored corner at (80, 0), squarely
        // inside J1's body. No anchor names J1 here at all.
        let mut seg1 = test_wire(
            "root",
            DocumentPoint { x: 160.0, y: 0.0 },
            DocumentPoint { x: 80.0, y: 0.0 },
        );
        seg1.net_id = Some(shared_net);
        doc.wire_segments.push(seg1);

        // Segment 2: the SAME net's other arm, anchored to J1's pin "2" —
        // this is what makes the corner in segment 1 legitimate self-routing
        // rather than a foreign intrusion.
        let mut seg2 = test_wire(
            "root",
            DocumentPoint { x: 80.0, y: 0.0 },
            DocumentPoint { x: 120.0, y: 0.0 },
        );
        seg2.net_id = Some(shared_net);
        seg2.end_pin = Some(DocumentPinAnchor {
            ref_des: "J1".into(),
            pin_name: "2".into(),
            symbol_id: Some(j1_id),
        });
        doc.wire_segments.push(seg2);

        let diagnostics =
            validate_document_geometry(&doc).expect("self-terminating net must not reject");
        assert!(
            !diagnostics
                .iter()
                .any(|d| d.code == "DOC_WIRE_INSIDE_SYMBOL_BODY"),
            "a corner through J1's own body must be exempt when the same net terminates at \
             J1 via another segment: {diagnostics:?}"
        );
    }

    /// The other half: WITHOUT the shared net_id, the same corner geometry
    /// must still flag — proves the exemption is keyed on the net actually
    /// terminating at the symbol, not merely on some segment somewhere
    /// touching it.
    #[test]
    fn document_geometry_still_flags_corner_through_body_when_nets_are_unrelated() {
        use crate::models::{DocumentPin, PinOrientation};

        let mut doc = SchematicDocument::empty();
        doc.symbols
            .push(test_symbol("U1", 200.0, 0.0, (-40.0, 0.0)));
        let mut j1 = test_symbol("J1", 80.0, 0.0, (-40.0, 0.0));
        j1.pins.push(DocumentPin {
            key: Some("2".into()),
            number: Some("2".into()),
            name: "2".into(),
            electrical_type: ElectricalPinType::Passive,
            offset: DocumentPoint { x: 40.0, y: 0.0 },
            orientation: PinOrientation::Right,
            visible: true,
        });
        let j1_id = j1.id;
        doc.symbols.push(j1);

        let mut seg1 = test_wire(
            "root",
            DocumentPoint { x: 160.0, y: 0.0 },
            DocumentPoint { x: 80.0, y: 0.0 },
        );
        seg1.net_id = Some(Uuid::new_v4()); // a DIFFERENT net from seg2
        doc.wire_segments.push(seg1);

        let mut seg2 = test_wire(
            "root",
            DocumentPoint { x: 80.0, y: 0.0 },
            DocumentPoint { x: 120.0, y: 0.0 },
        );
        seg2.net_id = Some(Uuid::new_v4());
        seg2.end_pin = Some(DocumentPinAnchor {
            ref_des: "J1".into(),
            pin_name: "2".into(),
            symbol_id: Some(j1_id),
        });
        doc.wire_segments.push(seg2);

        let diagnostics = validate_document_geometry(&doc).expect("must not reject");
        assert!(
            diagnostics
                .iter()
                .any(|d| d.code == "DOC_WIRE_INSIDE_SYMBOL_BODY" && d.message.contains("J1")),
            "unrelated nets touching the same symbol must not exempt each other: {diagnostics:?}"
        );
    }

    /// Regression for finding 1: `handlers::designs::put_schematic` builds
    /// its `SchematicDocument` via `from_replace_schematic`, which
    /// synthesizes pin geometry from `PIN_SPACING`/`SYMBOL_HALF_WIDTH` —
    /// neither a multiple of `SCHEMATIC_GRID` — so every wire endpoint on a
    /// wired net is off-grid by construction. That documented public
    /// endpoint must still save: off-grid must surface as a diagnostic, not
    /// reject the whole document.
    #[test]
    fn document_geometry_accepts_document_from_replace_schematic_with_a_wired_net() {
        let replace = ReplaceSchematic {
            instances: vec![
                SchematicInstanceInput {
                    id: None,
                    part_id: None,
                    ref_des: "U1".into(),
                    position: Some(Position { x: 80.0, y: 0.0 }),
                    rotation: 0.0,
                    meta: None,
                },
                SchematicInstanceInput {
                    id: None,
                    part_id: None,
                    ref_des: "U2".into(),
                    position: Some(Position { x: 280.0, y: 0.0 }),
                    rotation: 0.0,
                    meta: None,
                },
            ],
            nets: vec![SchematicNetInput {
                id: None,
                name: "N1".into(),
            }],
            pins: vec![
                SchematicPinInput {
                    instance_ref: "U1".into(),
                    pin_name: "1".into(),
                    net_name: "N1".into(),
                },
                SchematicPinInput {
                    instance_ref: "U2".into(),
                    pin_name: "1".into(),
                    net_name: "N1".into(),
                },
            ],
        };
        let doc = SchematicDocument::from_replace_schematic(&replace);
        assert!(
            !doc.wire_segments.is_empty(),
            "fixture must actually produce a wired net"
        );
        let diagnostics =
            validate_document_geometry(&doc).expect("a from_replace_schematic document must save");
        assert!(
            diagnostics.iter().any(|d| d.code == "DOC_WIRE_OFF_GRID"),
            "expected the synthesized off-grid pin geometry to be recorded as a diagnostic: \
             {diagnostics:?}"
        );
    }
}
