//! Multi-sheet document merge: flush active sheet into `SchematicDocument`, hydrate editor.

use egui::Pos2;
use uuid::Uuid;

use crate::engine::editor::{ErcMarkerOnCanvas, SchematicEditor, SheetInfo};
use crate::layout::canvas::{
    Junction, NetLabel, NoConnect, PowerSymbol, Sym, TextItem, WireSegment,
};
use crate::models::{
    DocumentHierarchicalPort, DocumentJunction, DocumentNetLabel, DocumentNoConnect, DocumentPin,
    DocumentPinAnchor, DocumentPoint, DocumentPowerSymbol, DocumentSheetPin, DocumentSheetSymbol,
    DocumentSymbol, DocumentTextItem, DocumentWireSegment, ElectricalPinType, PinOrientation,
    SchematicDocument, SchematicSheet, DEFAULT_SHEET_ID,
};

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum DeleteSheetError {
    #[error("sheet '{0}' does not exist")]
    Missing(String),
    #[error("a design must keep at least one sheet")]
    LastSheet,
}

/// Remove a sheet and every document object that would otherwise retain a
/// dangling reference to it. Returns the deterministic replacement active
/// sheet (the next sheet in document order, or the previous final sheet).
pub fn delete_sheet_from_document(
    doc: &mut SchematicDocument,
    sheet_id: &str,
) -> Result<String, DeleteSheetError> {
    let Some(index) = doc.sheets.iter().position(|sheet| sheet.id == sheet_id) else {
        return Err(DeleteSheetError::Missing(sheet_id.to_string()));
    };
    if doc.sheets.len() == 1 {
        return Err(DeleteSheetError::LastSheet);
    }

    let removed_sheet_symbols: std::collections::HashSet<Uuid> = doc
        .sheet_symbols
        .iter()
        .filter(|symbol| symbol.sheet_id == sheet_id || symbol.child_sheet_id == sheet_id)
        .map(|symbol| symbol.id)
        .collect();
    let uses_removed_sheet_symbol = |anchor: &Option<crate::models::DocumentHierAnchor>| matches!(anchor, Some(crate::models::DocumentHierAnchor::SheetPin { sheet_symbol, .. }) if removed_sheet_symbols.contains(sheet_symbol));

    doc.sheets.remove(index);
    doc.symbols.retain(|item| item.sheet_id != sheet_id);
    doc.wire_segments.retain(|item| {
        item.sheet_id != sheet_id
            && !uses_removed_sheet_symbol(&item.start_hier)
            && !uses_removed_sheet_symbol(&item.end_hier)
    });
    doc.junctions.retain(|item| item.sheet_id != sheet_id);
    doc.net_labels.retain(|item| item.sheet_id != sheet_id);
    doc.power_symbols.retain(|item| item.sheet_id != sheet_id);
    doc.no_connects.retain(|item| item.sheet_id != sheet_id);
    doc.text_items.retain(|item| item.sheet_id != sheet_id);
    doc.artwork.retain(|item| item.sheet_id != sheet_id);
    doc.buses.retain(|item| item.sheet_id != sheet_id);
    doc.bus_paths.retain(|item| item.sheet_id != sheet_id);
    doc.bus_entries.retain(|item| item.sheet_id != sheet_id);
    doc.erc_markers.retain(|item| item.sheet_id != sheet_id);
    doc.sheet_symbols
        .retain(|item| !removed_sheet_symbols.contains(&item.id));
    doc.hierarchical_ports
        .retain(|item| item.sheet_id != sheet_id);

    Ok(doc.sheets[index.min(doc.sheets.len() - 1)].id.clone())
}

/// Stand-in library id for a symbol with no resolved catalog identity — a
/// placeholder, or a legacy symbol that never carried one. It is synthetic: no
/// catalog can ever serve it, so export must not look it up and must not
/// report it as a missing part (tokito#329).
pub const SYNTHETIC_GENERIC_SYMBOL_ID: &str = "tokito:generic";

/// Electrical coordinates are integers by invariant (grid 40, integer pin
/// offsets, exact 90° transforms). Round at the persistence boundary so f32
/// noise can never reach the document or the normalized graph.
fn doc_point(p: Pos2) -> DocumentPoint {
    DocumentPoint {
        x: (p.x as f64).round(),
        y: (p.y as f64).round(),
    }
}

fn pin_anchor_to_document(p: &crate::layout::canvas::PinEndpoint) -> DocumentPinAnchor {
    DocumentPinAnchor {
        ref_des: p.ref_des.clone(),
        pin_name: p.pin_name.clone(),
        symbol_id: (!p.sym_uid.is_nil()).then_some(p.sym_uid),
    }
}

/// Rebuild a net label's / power symbol's [`LabelAnchor`] on load (tokito#669).
///
/// The document persists only *which* pin the annotation was solved for; the
/// solved offset is derived here from the annotation's own persisted position
/// against that pin's live geometry — the same shape as `DocumentPin::key`,
/// which older documents also derive rather than store. Deriving keeps a
/// document from ever holding a position and an offset that disagree, and it
/// means a symbol whose geometry changed *while the design was closed* still
/// reloads with the label exactly where the file put it. From then on the pin
/// and the label move together.
///
/// `None` in, or a pin no symbol on the sheet carries, yields `None`: nothing
/// re-anchors it, which is precisely today's behaviour.
fn label_anchor_from_doc(
    symbols: &[Sym],
    pin: Option<crate::layout::canvas::PinEndpoint>,
    pos: Pos2,
) -> Option<crate::layout::canvas::LabelAnchor> {
    crate::layout::canvas::label_anchor_for(symbols, &pin?, pos)
}

fn hier_anchor_to_document(
    a: &crate::layout::canvas::HierAnchorRef,
) -> crate::models::DocumentHierAnchor {
    match a {
        crate::layout::canvas::HierAnchorRef::SheetPin { sheet_symbol, pin } => {
            crate::models::DocumentHierAnchor::SheetPin {
                sheet_symbol: *sheet_symbol,
                pin: *pin,
            }
        }
        crate::layout::canvas::HierAnchorRef::Port(port) => {
            crate::models::DocumentHierAnchor::Port { port: *port }
        }
        crate::layout::canvas::HierAnchorRef::BusEntry(entry) => {
            crate::models::DocumentHierAnchor::BusEntry { entry: *entry }
        }
    }
}

/// Write the active sheet from `editor` into `doc`, replacing prior geometry for that sheet id.
pub fn flush_active_sheet(
    editor: &SchematicEditor,
    doc: &mut SchematicDocument,
    _part_cache: super::state::PartCache<'_>,
) {
    match editor.core.export_v2() {
        Ok(canonical) => *doc = canonical,
        Err(error) => tracing::error!(%error, "could not export canonical schematic core"),
    }
}

/// A wire's `.net` string, as a net-name hint worth persisting to core — or
/// `None` when it is still just the `DEFAULT_NET_NAME` placeholder (see the
/// doc comment at this function's call site). Trims and treats an
/// empty/whitespace-only name the same way.
fn real_net_name(net: &str) -> Option<String> {
    let trimmed = net.trim();
    if trimmed.is_empty() || trimmed == super::state::DEFAULT_NET_NAME {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Migration-only staging adapter. Native gesture code writes its active-sheet
/// projection here, then `EditorCore::commit_v2` validates and publishes it.
pub(crate) fn flush_projection_to_v2(
    editor: &SchematicEditor,
    doc: &mut SchematicDocument,
    part_cache: super::state::PartCache<'_>,
) {
    let sheet_id = editor.active_sheet_id.clone();
    let existing_paths: std::collections::BTreeMap<String, String> = doc
        .sheets
        .iter()
        .map(|s| (s.id.clone(), s.path.clone()))
        .collect();

    doc.sheets = editor
        .sheets
        .iter()
        .map(|s| SchematicSheet {
            id: s.id.clone(),
            name: s.name.clone(),
            path: existing_paths.get(&s.id).cloned().unwrap_or_else(|| {
                if s.id == DEFAULT_SHEET_ID {
                    "/".to_string()
                } else {
                    s.id.clone()
                }
            }),
            page_size: s.page_size.clone(),
            grid: s.grid,
            title_block: s.title_block.clone(),
        })
        .collect();

    doc.symbols.retain(|s| s.sheet_id != sheet_id);
    // A resolved imported label can temporarily join wire paths with distinct
    // authored net seeds. Keep those seeds when flushing their display values.
    let imported_names: std::collections::BTreeSet<_> = doc
        .net_labels
        .iter()
        .filter(|label| label.sheet_id == sheet_id && label.kicad_global_scope)
        .map(|label| label.name.as_str())
        .collect();
    let core_sheet = crate::core::SheetId::new(sheet_id.clone());
    let connectivity = editor.core.connectivity();
    let wire_seeds: std::collections::HashMap<_, _> = if imported_names.is_empty() {
        Default::default()
    } else {
        doc.wire_segments
            .iter()
            .filter(|wire| wire.sheet_id == sheet_id)
            .filter_map(|wire| {
                let resolved_id = connectivity
                    .edge_nets
                    .get(&(core_sheet.clone(), crate::core::WireEdgeId::new(wire.id)))?;
                let name = connectivity.nets.get(resolved_id)?.name.as_deref()?;
                imported_names.contains(name).then(|| {
                    (
                        wire.id,
                        (
                            resolved_id.into_uuid(),
                            name.to_owned(),
                            wire.net_id,
                            wire.net_name.clone(),
                        ),
                    )
                })
            })
            .collect()
    };
    doc.wire_segments.retain(|w| w.sheet_id != sheet_id);
    doc.net_labels.retain(|l| l.sheet_id != sheet_id);
    doc.junctions.retain(|j| j.sheet_id != sheet_id);
    doc.no_connects.retain(|n| n.sheet_id != sheet_id);
    doc.power_symbols.retain(|p| p.sheet_id != sheet_id);
    doc.text_items.retain(|t| t.sheet_id != sheet_id);
    // Legacy `doc.buses` are migration input only; the editor never projects
    // them (skipped stubs stay in core and pass through export_v2 untouched), so
    // flush must not retain/re-emit them here. `doc.artwork` is the same: the
    // canvas draws it from core and no gesture edits it.
    doc.bus_paths.retain(|b| b.sheet_id != sheet_id);
    doc.bus_entries.retain(|e| e.sheet_id != sheet_id);
    doc.erc_markers.retain(|m| m.sheet_id != sheet_id);
    doc.sheet_symbols.retain(|s| s.sheet_id != sheet_id);
    doc.hierarchical_ports.retain(|p| p.sheet_id != sheet_id);

    doc.symbols.extend(
        editor
            .symbols
            .iter()
            .map(|s| symbol_to_document(s, &sheet_id, part_cache)),
    );
    doc.wire_segments
        .extend(editor.wire_segments.iter().map(|seg| {
            let saved_seed = wire_seeds
                .get(&seg.id)
                .filter(|(id, name, _, _)| *id == seg.net_id && *name == seg.net);
            DocumentWireSegment {
                id: seg.id,
                sheet_id: sheet_id.clone(),
                start: doc_point(seg.start),
                end: doc_point(seg.end),
                // tokito#504 M2 review fix: never persist the DEFAULT_NET_NAME
                // placeholder ("NET", what an unnamed wire's `.net` field
                // defaults to) as an explicit core net name. Core's
                // `NameSource::Persistent` (an already-set `logical_net.name`)
                // is sticky for that net_id's lifetime — sending the placeholder
                // would permanently lock "NET" as the net's identity and
                // outrank any power port or label placed on it later, which the
                // pre-core native engine never did (it recomputed naming fresh
                // every refresh with no memory). `net_id` still flows through
                // unconditionally so the wire's own persisted identity stays
                // stable across edits; only the NAME hint is suppressed for a
                // still-genuinely-unnamed wire, leaving it free for
                // `ConnectivitySnapshot` to name from a label/power/pin.
                net_name: if let Some((_, _, _, name)) = saved_seed {
                    name.clone()
                } else {
                    real_net_name(&seg.net).and_then(|name| {
                        if super::local_join_guard::suppress_wire_net_name(
                            editor.core.document(),
                            &sheet_id,
                            seg.net_id,
                            &name,
                        ) {
                            None
                        } else {
                            Some(name)
                        }
                    })
                },
                net_id: saved_seed.map_or(Some(seg.net_id), |(_, _, id, _)| *id),
                start_pin: seg.start_pin.as_ref().map(pin_anchor_to_document),
                end_pin: seg.end_pin.as_ref().map(pin_anchor_to_document),
                start_hier: seg.start_hier.as_ref().map(hier_anchor_to_document),
                end_hier: seg.end_hier.as_ref().map(hier_anchor_to_document),
            }
        }));
    doc.net_labels
        .extend(editor.net_labels.iter().map(|l| DocumentNetLabel {
            kicad_global_scope: l.kicad_global_scope,
            text_height_nm: l.text_height_nm,
            shape: l.shape,
            id: l.id,
            sheet_id: sheet_id.clone(),
            name: l.name.clone(),
            kind: l.kind,
            position: doc_point(l.pos),
            // Persist the label's real rotation. This used to be hard-coded to
            // `Right`, so every net label's orientation was silently reset to
            // 0° on every flush — the inverse of `orientation_to_deg`, which
            // hydrate has always used, simply had no writer. A label the user
            // (or the #540 placement solver) deliberately pointed left came
            // back pointing right after the next commit, with its flag and text
            // then overhanging whatever sits on that side.
            orientation: deg_to_orientation(l.rotation_deg),
            // tokito#669: only the pin identity is persisted. The solved
            // offset is re-derived at hydrate from the label's own position
            // against live pin geometry, so a document can never carry an
            // offset that disagrees with the position sitting next to it.
            anchor: l.anchor.as_ref().map(|a| pin_anchor_to_document(&a.pin)),
        }));
    doc.junctions
        .extend(editor.junctions.iter().map(|j| DocumentJunction {
            id: j.id,
            sheet_id: sheet_id.clone(),
            position: doc_point(j.pos),
        }));
    doc.no_connects
        .extend(editor.no_connects.iter().map(|n| DocumentNoConnect {
            id: n.id,
            sheet_id: sheet_id.clone(),
            position: doc_point(n.pos),
        }));
    doc.power_symbols
        .extend(editor.power_symbols.iter().map(|p| DocumentPowerSymbol {
            id: p.id,
            sheet_id: sheet_id.clone(),
            name: p.name.clone(),
            position: doc_point(p.pos),
            anchor: p.anchor.as_ref().map(|a| pin_anchor_to_document(&a.pin)),
        }));
    doc.text_items
        .extend(editor.text_items.iter().map(|t| DocumentTextItem {
            id: t.id,
            sheet_id: sheet_id.clone(),
            text: t.text.clone(),
            position: doc_point(t.pos),
            rotation: f64::from(t.rotation_deg),
            layout: t.layout,
        }));
    doc.bus_paths.extend(editor.bus_paths.iter().map(|b| {
        crate::models::DocumentBusPath {
            id: b.id,
            sheet_id: sheet_id.clone(),
            name: b.name.clone(),
            edges: b
                .edges
                .iter()
                .map(|e| crate::models::DocumentBusEdge {
                    id: e.id,
                    start: doc_point(e.start),
                    end: doc_point(e.end),
                })
                .collect(),
        }
    }));
    doc.bus_entries.extend(
        editor
            .bus_entries
            .iter()
            .map(|e| crate::models::DocumentBusEntry {
                id: e.id,
                sheet_id: sheet_id.clone(),
                bus: e.bus,
                member: e.member.clone(),
                bus_point: doc_point(e.bus_point),
                wire_point: doc_point(e.wire_point),
            }),
    );
    doc.sheet_symbols
        .extend(editor.sheet_symbols.iter().map(|s| {
            DocumentSheetSymbol {
                id: s.id,
                sheet_id: sheet_id.clone(),
                child_sheet_id: s.child_sheet_id.clone(),
                position: doc_point(s.pos),
                body: crate::models::DocumentRect {
                    min: DocumentPoint {
                        x: s.body_min.x as f64,
                        y: s.body_min.y as f64,
                    },
                    max: DocumentPoint {
                        x: s.body_max.x as f64,
                        y: s.body_max.y as f64,
                    },
                },
                pins: s
                    .pins
                    .iter()
                    .map(|p| DocumentSheetPin {
                        id: p.id,
                        name: p.name.clone(),
                        direction: p.direction,
                        side: p.side,
                        offset: DocumentPoint {
                            x: p.offset.x as f64,
                            y: p.offset.y as f64,
                        },
                    })
                    .collect(),
            }
        }));
    doc.hierarchical_ports
        .extend(editor.hier_ports.iter().map(|p| DocumentHierarchicalPort {
            id: p.id,
            sheet_id: sheet_id.clone(),
            name: p.name.clone(),
            direction: p.direction,
            position: doc_point(p.pos),
            orientation: p.orientation,
        }));
    // Live ERC markers are a derived render projection. Persistence regenerates
    // and publishes them after validation; they are not part of user commands.
}

/// Load one sheet from `doc` into live editor geometry (clears prior editor
/// content).
///
/// Returns the conversion error when the document cannot be made canonical. On
/// failure the editor is left provably EMPTY rather than holding whatever was
/// loaded before: a load that silently keeps the previous design on screen
/// reads as a successful open, and the next commit writes that stale document
/// into this design (tokito#327). Callers must surface the returned error.
pub fn hydrate_active_sheet(
    editor: &mut SchematicEditor,
    doc: &SchematicDocument,
    sheet_id: &str,
) -> Result<(), String> {
    match super::core_runtime::EditorCore::from_v2(doc) {
        Ok(core) => editor.replace_core(core),
        Err(error) => {
            tracing::error!(%error, "could not load schematic into canonical core");
            editor.reset_for_design_open();
            return Err(error.to_string());
        }
    }
    // Import can normalize legacy paths (for example split a segment at an
    // explicit junction). Rendering the pre-import input here, but the core
    // export on Undo, gives two different "before" scenes for the same edit.
    // Load and history restoration must project the same canonical document.
    let canonical = match editor.core.export_v2() {
        Ok(canonical) => canonical,
        Err(error) => {
            editor.reset_for_design_open();
            return Err(error.to_string());
        }
    };
    hydrate_projection_from_v2(editor, &canonical, sheet_id);
    editor.refresh_wire_connectivity();
    editor.accept_derived_projection_baseline();
    editor.core.clear_history();
    Ok(())
}

/// User navigation must reveal the destination rather than reuse another
/// sheet's camera. Ordinary save/history hydration deliberately keeps its view.
pub fn hydrate_navigated_sheet(
    editor: &mut SchematicEditor,
    doc: &SchematicDocument,
    sheet_id: &str,
) {
    let settled = if editor.cancel_primary_symbol_drag() {
        // A direct engine caller may have captured `doc` while the source
        // sheet's provisional stage was live. Do not hydrate from that copy.
        editor.core.export_v2().ok()
    } else {
        None
    };
    hydrate_projection_from_v2(editor, settled.as_ref().unwrap_or(doc), sheet_id);
    editor.accept_derived_projection_baseline();
    editor.pending_zoom_frame = None;
    editor.request_zoom_fit();
}

pub fn hydrate_projection_from_v2(
    editor: &mut SchematicEditor,
    doc: &SchematicDocument,
    sheet_id: &str,
) {
    hydrate_sheet_geometry(editor, doc, sheet_id);
    editor.apply_core_connectivity_projection();
}

/// Receipt checks supply their own document-wide stack assignments.
pub(super) fn hydrate_sheet_geometry(
    editor: &mut SchematicEditor,
    doc: &SchematicDocument,
    sheet_id: &str,
) {
    editor.invalidate_symbol_move_preview();
    let resolved_sheet_id = if doc.sheets.iter().any(|s| s.id == sheet_id) {
        sheet_id.to_string()
    } else if doc.sheets.iter().any(|s| s.id == DEFAULT_SHEET_ID) {
        DEFAULT_SHEET_ID.to_string()
    } else {
        doc.sheets
            .first()
            .map(|s| s.id.clone())
            .unwrap_or_else(|| sheet_id.to_string())
    };

    editor.active_sheet_id = resolved_sheet_id.clone();
    editor.sheets = doc.sheets.iter().map(SheetInfo::from_document).collect();
    if editor.sheets.is_empty() {
        editor.sheets.push(SheetInfo::new_named(
            resolved_sheet_id.clone(),
            "Root".to_string(),
            crate::models::PageSize::a4_landscape(),
        ));
    }

    editor.symbols = doc
        .symbols
        .iter()
        .filter(|s| s.sheet_id == resolved_sheet_id)
        .map(document_symbol_to_sym)
        .collect();
    // Legacy anchor upgrade: map refdes → uid for anchors saved before uid tracking.
    let uid_by_ref: std::collections::HashMap<String, Uuid> = editor
        .symbols
        .iter()
        .map(|s| (s.ref_des.clone(), s.uid))
        .collect();
    let anchor_from_doc =
        |p: &crate::models::DocumentPinAnchor| crate::layout::canvas::PinEndpoint {
            sym_uid: p
                .symbol_id
                .or_else(|| uid_by_ref.get(&p.ref_des).copied())
                .unwrap_or_else(Uuid::nil),
            ref_des: p.ref_des.clone(),
            pin_name: p.pin_name.clone(),
        };
    let hier_from_doc = |a: &crate::models::DocumentHierAnchor| match a {
        crate::models::DocumentHierAnchor::SheetPin { sheet_symbol, pin } => {
            crate::layout::canvas::HierAnchorRef::SheetPin {
                sheet_symbol: *sheet_symbol,
                pin: *pin,
            }
        }
        crate::models::DocumentHierAnchor::Port { port } => {
            crate::layout::canvas::HierAnchorRef::Port(*port)
        }
        crate::models::DocumentHierAnchor::BusEntry { entry } => {
            crate::layout::canvas::HierAnchorRef::BusEntry(*entry)
        }
    };
    editor.wire_segments = doc
        .wire_segments
        .iter()
        .filter(|w| w.sheet_id == resolved_sheet_id)
        .map(|w| WireSegment {
            id: w.id,
            start: Pos2::new(w.start.x as f32, w.start.y as f32),
            end: Pos2::new(w.end.x as f32, w.end.y as f32),
            net_id: w.net_id.unwrap_or_else(uuid::Uuid::new_v4),
            net: w.net_name.clone().unwrap_or_else(|| "NET".to_string()),
            start_pin: w.start_pin.as_ref().map(anchor_from_doc),
            end_pin: w.end_pin.as_ref().map(anchor_from_doc),
            start_hier: w.start_hier.as_ref().map(hier_from_doc),
            end_hier: w.end_hier.as_ref().map(hier_from_doc),
        })
        .collect();
    editor.net_labels = doc
        .net_labels
        .iter()
        .filter(|l| l.sheet_id == resolved_sheet_id)
        .map(|l| {
            let pos = Pos2::new(l.position.x as f32, l.position.y as f32);
            let anchor = label_anchor_from_doc(
                &editor.symbols,
                l.anchor.as_ref().map(&anchor_from_doc),
                pos,
            );
            NetLabel {
                kicad_global_scope: l.kicad_global_scope,
                text_height_nm: l.text_height_nm,
                shape: l.shape,
                id: l.id,
                name: l.name.clone(),
                pos,
                kind: l.kind,
                // Orientation is authored presentation state. Anchoring owns
                // position only; inferring a new facing from the anchor makes
                // an ordinary symbol move rotate an otherwise untouched flag.
                rotation_deg: orientation_to_deg(l.orientation),
                anchor,
            }
        })
        .collect();
    editor.junctions = doc
        .junctions
        .iter()
        .filter(|j| j.sheet_id == resolved_sheet_id)
        .map(|j| Junction {
            id: j.id,
            pos: Pos2::new(j.position.x as f32, j.position.y as f32),
        })
        .collect();
    editor.no_connects = doc
        .no_connects
        .iter()
        .filter(|n| n.sheet_id == resolved_sheet_id)
        .map(|n| NoConnect {
            id: n.id,
            pos: Pos2::new(n.position.x as f32, n.position.y as f32),
        })
        .collect();
    editor.power_symbols = doc
        .power_symbols
        .iter()
        .filter(|p| p.sheet_id == resolved_sheet_id)
        .map(|p| PowerSymbol {
            id: p.id,
            name: p.name.clone(),
            pos: Pos2::new(p.position.x as f32, p.position.y as f32),
            anchor: label_anchor_from_doc(
                &editor.symbols,
                p.anchor.as_ref().map(&anchor_from_doc),
                Pos2::new(p.position.x as f32, p.position.y as f32),
            ),
        })
        .collect();
    editor.text_items = doc
        .text_items
        .iter()
        .filter(|t| t.sheet_id == resolved_sheet_id)
        .map(|t| TextItem {
            id: t.id,
            text: t.text.clone(),
            pos: Pos2::new(t.position.x as f32, t.position.y as f32),
            rotation_deg: t.rotation as f32,
            layout: t.layout,
        })
        .collect();
    editor.bus_paths = doc
        .bus_paths
        .iter()
        .filter(|b| b.sheet_id == resolved_sheet_id)
        .map(|b| crate::layout::canvas::BusPathProj {
            id: b.id,
            name: b.name.clone(),
            edges: b
                .edges
                .iter()
                .map(|e| crate::layout::canvas::BusEdgeProj {
                    id: e.id,
                    start: Pos2::new(e.start.x as f32, e.start.y as f32),
                    end: Pos2::new(e.end.x as f32, e.end.y as f32),
                })
                .collect(),
        })
        .collect();
    editor.bus_entries = doc
        .bus_entries
        .iter()
        .filter(|e| e.sheet_id == resolved_sheet_id)
        .map(|e| crate::layout::canvas::BusEntryProj {
            id: e.id,
            bus: e.bus,
            member: e.member.clone(),
            bus_point: Pos2::new(e.bus_point.x as f32, e.bus_point.y as f32),
            wire_point: Pos2::new(e.wire_point.x as f32, e.wire_point.y as f32),
        })
        .collect();
    editor.erc_markers = doc
        .erc_markers
        .iter()
        .filter(|m| m.sheet_id == resolved_sheet_id)
        .map(|m| ErcMarkerOnCanvas {
            code: m.code.clone(),
            message: m.message.clone(),
            severity: m.severity.clone(),
            position: Pos2::new(m.position.x as f32, m.position.y as f32),
            instance_ref: m.instance_ref.clone(),
            net_name: m.net_name.clone(),
        })
        .collect();
    let sheet_name_by_id: std::collections::HashMap<String, String> = doc
        .sheets
        .iter()
        .map(|s| (s.id.clone(), s.name.clone()))
        .collect();
    editor.sheet_symbols = doc
        .sheet_symbols
        .iter()
        .filter(|s| s.sheet_id == resolved_sheet_id)
        .map(|s| crate::layout::canvas::SheetSymbolProj {
            id: s.id,
            child_sheet_id: s.child_sheet_id.clone(),
            child_name: sheet_name_by_id
                .get(&s.child_sheet_id)
                .cloned()
                .unwrap_or_else(|| s.child_sheet_id.clone()),
            pos: Pos2::new(s.position.x as f32, s.position.y as f32),
            body_min: egui::vec2(s.body.min.x as f32, s.body.min.y as f32),
            body_max: egui::vec2(s.body.max.x as f32, s.body.max.y as f32),
            pins: s
                .pins
                .iter()
                .map(|p| crate::layout::canvas::SheetPinProj {
                    id: p.id,
                    name: p.name.clone(),
                    direction: p.direction,
                    side: p.side,
                    offset: egui::vec2(p.offset.x as f32, p.offset.y as f32),
                })
                .collect(),
        })
        .collect();
    editor.hier_ports = doc
        .hierarchical_ports
        .iter()
        .filter(|p| p.sheet_id == resolved_sheet_id)
        .map(|p| crate::layout::canvas::HierPortProj {
            id: p.id,
            name: p.name.clone(),
            direction: p.direction,
            pos: Pos2::new(p.position.x as f32, p.position.y as f32),
            orientation: p.orientation,
        })
        .collect();
    // Anchored endpoints are resolved by the document we are projecting FROM,
    // not re-derived here (tokito#667 Phase 2). Every `start`/`end` above came
    // straight out of `doc`, and core validation already guarantees an
    // anchored endpoint sits exactly on its pin (`AnchorPositionMismatch`), so
    // re-deriving them could only ever *disagree* with the canonical document
    // — which is precisely what it did whenever the projection's idea of a
    // symbol's pin geometry had drifted from the document's. Drift is reported
    // (loudly) rather than silently "repaired" by moving copper.
    let (drifted, non_orthogonal) = crate::layout::canvas::report_anchored_geometry_drift(
        &editor.wire_segments,
        &editor.symbols,
    );
    if drifted > 0 || non_orthogonal > 0 {
        tracing::error!(
            drifted,
            non_orthogonal,
            sheet = %resolved_sheet_id,
            "projected sheet carries wire geometry that disagrees with its symbols"
        );
    }
    editor.clear_selection();
}

fn document_symbol_to_sym(s: &DocumentSymbol) -> Sym {
    // Anchors and metadata use the stable key even when the displayed
    // pad number has been overridden. Legacy pins fall back to number/name.
    let pins: Vec<String> = s.pins.iter().map(|p| p.identity_key().to_owned()).collect();
    let pin_layout: Vec<(String, f32, f32)> = s
        .pins
        .iter()
        .zip(&pins)
        .map(|(p, key)| {
            // Integer world units — keeps pins grid-exact (see library_pins_to_world).
            (
                key.clone(),
                (p.offset.x as f32).round(),
                (p.offset.y as f32).round(),
            )
        })
        .collect();
    // tokito#551 load-time guard: a document saved by a pre-#319 build (or
    // otherwise corrupted) can carry pin offsets that are individually
    // present but collectively broken — e.g. two pins with DIFFERENT NAMES
    // glued to the same point, exactly the shape #319 stopped a FRESH
    // synthesis from producing, but never retroactively cleaned from
    // already-saved documents. Clearing it here routes the symbol through
    // every existing "unresolved" code path (the enrichment warning, the
    // safe placeholder fallback in `canvas::symbol_pin_local_offset`)
    // instead of rendering and wiring confidently off data already known to
    // be broken. Keyed by (key, REAL DocumentPin.name) — NOT by key alone —
    // so real catalog parts that legitimately STACK several distinct-keyed,
    // same-named pins at one offset (USB-C's four GND pins, an STM32's
    // several VSS pins) are never misflagged; only a coincidence between
    // pins that are supposed to be electrically distinct (different names)
    // is broken data.
    // Document data is always AUTHORITATIVE (never "unknown" — unlike a
    // freshly-placed in-memory Sym, see `canvas::keyed_pin_names`), so every
    // entry is `Some`.
    let keyed_names: Vec<(String, Option<String>)> = pins
        .iter()
        .zip(s.pins.iter())
        .map(|(key, p)| {
            // Empty/unnamed (KiCad's "~") falls back to the KEY, matching
            // `Sym::pin_display_name`'s convention — otherwise two
            // genuinely distinct but both-unnamed pins (e.g. a resistor's
            // "1"/"2") would compare equal by empty string and a real
            // coincidence between them would go undetected.
            let name = if p.name.trim().is_empty() {
                key.clone()
            } else {
                p.name.clone()
            };
            (key.clone(), Some(name))
        })
        .collect();
    let pin_layout = if crate::layout::canvas::pin_layout_is_corrupt(&keyed_names, &pin_layout) {
        Vec::new()
    } else {
        pin_layout
    };
    let value = s
        .value
        .clone()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| {
            s.symbol_id
                .as_deref()
                .map(crate::engine::component_value::default_value_for_library_id)
                .unwrap_or_default()
        });
    // Carry pin electrical types from the persisted DocumentPin records so
    // ERC keeps working after reload. The primary key MUST be the same stable
    // number/key used by `pins` and `pin_layout`; name-first made every USB-C
    // lookup miss after save/reopen (tokito#612). Human pin names remain
    // aliases for planner/UI lookups, never replacements for identity.
    let mut pin_electrical: std::collections::HashMap<String, ElectricalPinType> =
        std::collections::HashMap::new();
    for pin in &s.pins {
        if let Some(number) = pin
            .number
            .as_deref()
            .filter(|number| !number.trim().is_empty())
        {
            pin_electrical.insert(number.to_string(), pin.electrical_type);
        }
        if !pin.name.trim().is_empty() {
            pin_electrical.insert(pin.name.trim().to_string(), pin.electrical_type);
        }
    }
    // A display number or name can be another pad's stable key.
    // Resolve aliases first so the real pad always wins, in either order.
    for (pin, key) in s.pins.iter().zip(&pins) {
        if !key.trim().is_empty() {
            pin_electrical.insert(key.clone(), pin.electrical_type);
        }
    }
    // `tokito_label_anchor:` keys are the adapter's transport for annotation
    // anchors across the core round trip (tokito#669) — the projection reads
    // the anchor off `NetLabel`/`PowerSymbol` themselves, so carrying the
    // carrier in would only expose it in the inspector's generic field editor
    // and risk it being flushed back stale.
    let mut fields: std::collections::BTreeMap<String, String> = s
        .fields
        .iter()
        .filter(|(key, _)| !key.starts_with(crate::models::LABEL_ANCHOR_FIELD_PREFIX))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    for (pin, key) in s.pins.iter().zip(&pins) {
        if !pin.visible {
            fields.insert(format!("tokito_pin_hidden:{key}"), "true".into());
        }
        let number = pin.number.clone().unwrap_or_default();
        if &number != key {
            fields.insert(format!("tokito_pin_number:{key}"), number);
        }
        if &pin.name != key {
            fields.insert(format!("tokito_pin_name:{key}"), pin.name.clone());
        }
        fields.insert(
            format!("tokito_pin_orientation:{key}"),
            match pin.orientation {
                PinOrientation::Left => "left",
                PinOrientation::Right => "right",
                PinOrientation::Up => "up",
                PinOrientation::Down => "down",
            }
            .to_string(),
        );
    }
    Sym {
        uid: s.id,
        ref_des: s.ref_des.clone(),
        part_id: s.part_id,
        // Hydration is a projection, not a placement gesture. Wires and
        // no-connect marks are already stored in the same world coordinates.
        pos: Pos2::new(s.position.x as f32, s.position.y as f32),
        rotation_deg: s.rotation as f32,
        mirror: s.mirror,
        pins,
        footprint_ref: s.footprint_ref.clone(),
        symbol_id: s.symbol_id.clone(),
        pin_layout,
        pin_electrical,
        value,
        fields,
    }
}

/// Marks a value stashed by `symbol_to_document` when it had to substitute
/// the safe placeholder spread for a corrupt/empty in-memory `pin_layout`
/// (tokito#551) — preserves the original (broken) offsets for a future
/// repair pass or manual inspection instead of silently discarding them.
const CORRUPT_PIN_LAYOUT_BACKUP_FIELD: &str = "tokito_corrupt_pin_layout_backup";

pub(super) fn symbol_to_document(
    s: &Sym,
    sheet_id: &str,
    _part_cache: super::state::PartCache<'_>,
) -> DocumentSymbol {
    // Single source with the render/wire-snap path
    // (`canvas::effective_pin_layout`) instead of hand-reimplementing the
    // corruption predicate here: the symbol's own `pin_layout` when sane,
    // else the safe SPREAD layout the canvas already uses for painting and
    // wire-snap — never one offset per side (the old name-based rule put
    // every unrecognized pin on the same point, so a layout-less symbol was
    // saved with all its pins coincident: wires unanchored, every net label
    // stacked on one coordinate — tokito#323). Screen and document always
    // agree, and re-saving a symbol whose in-memory `pin_layout` is
    // non-empty but corrupt (tokito#551) can never write the known-broken
    // layout back to disk.
    let display_layout = crate::layout::canvas::effective_pin_layout(s);
    let substituted = display_layout != s.pin_layout;
    let pins: Vec<DocumentPin> = display_layout
        .iter()
        .map(|(name, x, y)| DocumentPin {
            key: Some(name.clone()),
            number: s
                .fields
                .get(&format!("tokito_pin_number:{name}"))
                .cloned()
                .filter(|value| !value.is_empty())
                .or_else(|| Some(name.clone())),
            name: s
                .fields
                .get(&format!("tokito_pin_name:{name}"))
                .cloned()
                .unwrap_or_else(|| name.clone()),
            // Real electrical type from the catalog when known, keyed by
            // this pin's own key — even when its GEOMETRY had to be
            // substituted with the placeholder spread, its electrical role
            // hasn't changed, so this is never reset to Unspecified just
            // because the layout was unresolved/corrupt (tokito#551 review:
            // the placeholder branch used to always reset this,
            // destructively losing an already-resolved electrical type).
            electrical_type: s
                .pin_electrical
                .get(name)
                .copied()
                .unwrap_or(ElectricalPinType::Unspecified),
            offset: DocumentPoint {
                x: f64::from(*x),
                y: f64::from(*y),
            },
            // Catalog orientation is seeded into internal symbol metadata at
            // placement and restored from DocumentPin on load. Falling back
            // to the dominant offset axis keeps old documents correct rather
            // than repeating the former all-Right serialization bug.
            orientation: s
                .fields
                .get(&format!("tokito_pin_orientation:{name}"))
                .and_then(|value| match value.as_str() {
                    "left" => Some(PinOrientation::Left),
                    "right" => Some(PinOrientation::Right),
                    "up" => Some(PinOrientation::Up),
                    "down" => Some(PinOrientation::Down),
                    _ => None,
                })
                .unwrap_or_else(|| {
                    if x.abs() >= y.abs() {
                        if *x >= 0.0 {
                            PinOrientation::Right
                        } else {
                            PinOrientation::Left
                        }
                    } else if *y >= 0.0 {
                        PinOrientation::Down
                    } else {
                        PinOrientation::Up
                    }
                }),
            visible: !s.fields.contains_key(&format!("tokito_pin_hidden:{name}")),
        })
        .collect();

    // Also drops any `CORRUPT_PIN_LAYOUT_BACKUP_FIELD` carried in from a
    // PREVIOUS save — it's re-added below only when THIS save still needs
    // it, so a symbol that's no longer corrupt (e.g. re-resolved by
    // enrichment since) doesn't keep leaking a stale backup into the
    // inspector's generic field editor or KiCad/BOM export forever
    // (tokito#551 review round 2).
    let mut fields: std::collections::BTreeMap<String, String> = s
        .fields
        .iter()
        .filter(|(key, _)| {
            !key.starts_with("tokito_pin_number:")
                && !key.starts_with("tokito_pin_name:")
                && !key.starts_with("tokito_pin_orientation:")
                && !key.starts_with("tokito_pin_hidden:")
                && key.as_str() != CORRUPT_PIN_LAYOUT_BACKUP_FIELD
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    if substituted && !s.pin_layout.is_empty() {
        // Flagging a corrupt layout must never be destructive: stash the
        // original (broken) offsets rather than just overwriting them with
        // a clean spread that erases the evidence.
        let original = s
            .pin_layout
            .iter()
            .map(|(name, x, y)| format!("{name}:{x},{y}"))
            .collect::<Vec<_>>()
            .join(";");
        fields.insert(CORRUPT_PIN_LAYOUT_BACKUP_FIELD.to_string(), original);
    }

    DocumentSymbol {
        id: s.uid,
        sheet_id: sheet_id.to_string(),
        part_id: s.part_id,
        symbol_id: s
            .symbol_id
            .clone()
            .or_else(|| Some(SYNTHETIC_GENERIC_SYMBOL_ID.to_string())),
        ref_des: s.ref_des.clone(),
        value: Some(s.value.clone()).filter(|v| !v.is_empty()),
        position: doc_point(s.pos),
        rotation: s.rotation_deg as f64,
        mirror: s.mirror,
        fields,
        footprint_ref: s.footprint_ref.clone(),
        pins,
    }
}

/// Inverse of [`orientation_to_deg`]. Snaps to the nearest cardinal, so an
/// off-axis value can never round-trip into a wrong quadrant.
fn deg_to_orientation(deg: f32) -> PinOrientation {
    match (deg.rem_euclid(360.0) / 90.0).round() as i32 % 4 {
        1 => PinOrientation::Up,
        2 => PinOrientation::Left,
        3 => PinOrientation::Down,
        _ => PinOrientation::Right,
    }
}

fn orientation_to_deg(o: PinOrientation) -> f32 {
    // Net labels historically persist a KiCad-style angle name, while
    // the canvas rotates in screen coordinates. Do not substitute the
    // orientation conversion for hierarchical ports or pin vectors here.
    match o {
        PinOrientation::Right => 0.0,
        PinOrientation::Up => 90.0,
        PinOrientation::Left => 180.0,
        PinOrientation::Down => 270.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_child_artwork() -> SchematicDocument {
        use crate::core::{ArtImage, ArtPoint, ArtPolyline, ArtworkShape};

        let mut doc = SchematicDocument::empty();
        let mut child = doc.sheets[0].clone();
        child.id = "child".into();
        child.name = "Child".into();
        child.path = "/child".into();
        doc.sheets.push(child);
        for (id, shape) in [
            (
                1,
                ArtworkShape::Polyline(ArtPolyline {
                    points: vec![
                        ArtPoint::new(317_500_001, 0),
                        ArtPoint::new(330_200_000, 12_700_000),
                    ],
                    stroke: Default::default(),
                    fill: Default::default(),
                }),
            ),
            (
                2,
                ArtworkShape::Image(ArtImage {
                    center: ArtPoint::new(317_500_000, -254_000_000),
                    width_nm: 25_400_000,
                    height_nm: 12_700_000,
                    png: "iVBORw0KGgo=".into(),
                }),
            ),
        ] {
            doc.artwork.push(crate::models::DocumentArtwork {
                id: Uuid::from_u128(id),
                sheet_id: "child".into(),
                shape,
            });
        }
        doc
    }

    #[test]
    fn a_sheet_with_only_artwork_opens_framed_on_it() {
        let mut editor = SchematicEditor {
            active_sheet_id: "child".into(),
            ..SchematicEditor::default()
        };
        crate::engine::editor::document::load_document(&mut editor, with_child_artwork()).unwrap();
        editor.pending_zoom_fit = true;
        let view = egui::Rect::from_min_size(Pos2::ZERO, egui::vec2(800.0, 600.0));
        editor.apply_zoom_fit_if_pending(view, Pos2::ZERO);
        // The far corners of the line and the picture, in world units.
        for corner in [Pos2::new(10_400.0, 400.0), Pos2::new(9_600.0, -8_200.0)] {
            let at = editor.viewport.world_to_screen(Pos2::ZERO, corner);
            assert!(view.contains(at), "{at:?}");
        }
    }

    #[test]
    fn artwork_survives_edit_save_and_reopen_and_goes_with_its_sheet() {
        use crate::engine::editor::document::{export_document, load_document};

        let mut saved = with_child_artwork();
        let before = serde_json::to_value(&saved.artwork).unwrap();
        for _ in 0..2 {
            let mut editor = SchematicEditor {
                active_sheet_id: "child".into(),
                ..SchematicEditor::default()
            };
            load_document(&mut editor, saved.clone()).unwrap();
            assert_eq!(editor.active_artwork().count(), 2);
            editor.text_items.push(crate::layout::canvas::TextItem {
                id: Uuid::new_v4(),
                pos: Pos2::new(40.0, 40.0),
                text: "note".into(),
                rotation_deg: 0.0,
                layout: None,
            });
            export_document(&editor, &Default::default(), &mut saved);
            let text = serde_json::to_string(&saved).unwrap();
            saved = serde_json::from_str(&text).unwrap();
            assert_eq!(serde_json::to_value(&saved.artwork).unwrap(), before);
        }
        delete_sheet_from_document(&mut saved, "child").unwrap();
        assert!(saved.artwork.is_empty());
    }

    #[test]
    fn navigation_frames_destination_and_allows_later_erc_focus_990() {
        for populated in [false, true] {
            let mut doc = SchematicDocument::empty();
            let mut child = doc.sheets[0].clone();
            child.id = "child".into();
            child.name = "Child".into();
            child.path = "/child".into();
            doc.sheets.push(child);
            if populated {
                doc.wire_segments.push(DocumentWireSegment {
                    id: Uuid::new_v4(),
                    sheet_id: "child".into(),
                    start: DocumentPoint {
                        x: 10000.0,
                        y: -8000.0,
                    },
                    end: DocumentPoint {
                        x: 10400.0,
                        y: -8000.0,
                    },
                    net_name: Some("SIG".into()),
                    net_id: Some(Uuid::new_v4()),
                    start_pin: None,
                    end_pin: None,
                    start_hier: None,
                    end_hier: None,
                });
            }
            let before = serde_json::to_value(&doc).unwrap();
            let mut editor = SchematicEditor::default();
            editor.viewport.pan = egui::Vec2::new(-40000.0, 30000.0);
            editor.viewport.zoom = 2.0;
            editor.request_zoom_frame(egui::Rect::from_center_size(
                Pos2::new(-10000.0, 10000.0),
                egui::Vec2::splat(100.0),
            ));
            hydrate_navigated_sheet(&mut editor, &doc, "child");
            assert_eq!(editor.active_sheet_id, "child");
            assert!(editor.pending_zoom_fit);
            assert!(editor.pending_zoom_frame.is_none());
            let view = egui::Rect::from_min_size(Pos2::ZERO, egui::vec2(800.0, 600.0));
            editor.apply_zoom_fit_if_pending(view, Pos2::ZERO);
            if populated {
                for point in [Pos2::new(10000.0, -8000.0), Pos2::new(10400.0, -8000.0)] {
                    assert!(view.contains(editor.viewport.world_to_screen(Pos2::ZERO, point)));
                }
            } else {
                let page = editor.active_sheet_bounds_world();
                assert!(view.contains(editor.viewport.world_to_screen(Pos2::ZERO, page.center())));
            }
            let offender =
                egui::Rect::from_center_size(Pos2::new(10100.0, -8000.0), egui::Vec2::splat(20.0));
            editor.request_zoom_frame(offender);
            assert!(!editor.pending_zoom_fit);
            assert_eq!(editor.pending_zoom_frame, Some(offender));
            assert_eq!(
                serde_json::to_value(&doc).unwrap(),
                before,
                "navigation must not edit source geometry"
            );
        }
    }
    use crate::models::{DocumentHierAnchor, DocumentRect, DocumentSheetSymbol};
    use std::collections::HashMap;

    #[test]
    fn electrical_pin_identity_survives_save_and_reload_612() {
        let mut symbol = Sym::new_placed(
            "J1".into(),
            Some("Connector:USB_C_Receptacle".into()),
            "USB-C".into(),
            Pos2::ZERO,
            vec!["A4".into(), "A1".into()],
            vec![("A4".into(), -40.0, 0.0), ("A1".into(), 40.0, 0.0)],
        );
        symbol
            .fields
            .insert("tokito_pin_name:A4".into(), "VBUS".into());
        symbol
            .fields
            .insert("tokito_pin_name:A1".into(), "GND".into());
        symbol
            .pin_electrical
            .insert("A4".into(), ElectricalPinType::PowerIn);
        symbol
            .pin_electrical
            .insert("A1".into(), ElectricalPinType::PowerIn);

        let mut document = symbol_to_document(&symbol, "root", &HashMap::new());
        document.pins[0].visible = false;
        let reopened = document_symbol_to_sym(&document);
        assert_eq!(reopened.pin_layout, symbol.pin_layout);
        let saved = symbol_to_document(&reopened, "root", &HashMap::new());
        assert!(!saved.pins[0].visible);
        assert!(saved.pins[1].visible);
        assert_eq!(saved.fields, document.fields);

        assert_eq!(
            reopened.pin_electrical.get("A4"),
            Some(&ElectricalPinType::PowerIn)
        );
        assert_eq!(
            reopened.pin_electrical.get("A1"),
            Some(&ElectricalPinType::PowerIn)
        );
        assert_eq!(
            reopened.pin_electrical.get("VBUS"),
            Some(&ElectricalPinType::PowerIn),
            "human pin names remain aliases, not identity replacements"
        );
    }

    #[test]
    fn hidden_pin_with_a_display_number_keeps_its_anchor_and_metadata() {
        let symbol = Sym::new_placed(
            "U1".into(),
            Some("MCU:Example".into()),
            "Example".into(),
            Pos2::new(100.0, 80.0),
            vec!["1".into(), "2".into()],
            vec![("1".into(), -40.0, 0.0), ("2".into(), 40.0, 0.0)],
        );
        let mut doc = symbol_to_document(&symbol, "root", &HashMap::new());
        doc.pins[0].number = Some("A1".into());
        doc.pins[0].name = "SENSOR_IN".into();
        doc.pins[0].visible = false;
        doc.pins[0].electrical_type = ElectricalPinType::Input;
        doc.pins[1].number = Some("1".into());
        doc.pins[1].electrical_type = ElectricalPinType::Output;

        let reopened = document_symbol_to_sym(&doc);
        let saved = symbol_to_document(&reopened, "root", &HashMap::new());
        assert!(!saved.pins[0].visible);
        assert_eq!(reopened.pins, symbol.pins);
        assert_eq!(reopened.pin_layout, symbol.pin_layout);
        assert_eq!(
            crate::layout::canvas::try_symbol_pin_world(&reopened, "1"),
            Some(Pos2::new(60.0, 80.0))
        );
        assert_eq!(
            serde_json::to_value(&saved.pins).unwrap(),
            serde_json::to_value(&doc.pins).unwrap()
        );
        assert_eq!(saved.fields, doc.fields);
    }

    #[test]
    fn catalog_pin_orientations_survive_save_and_reload_764() {
        let mut symbol = Sym::new_placed(
            "U1".into(),
            Some("MCU:Example".into()),
            "MCU".into(),
            Pos2::ZERO,
            vec!["L".into(), "R".into(), "U".into(), "D".into()],
            vec![
                ("L".into(), -40.0, 0.0),
                ("R".into(), 40.0, 0.0),
                ("U".into(), 0.0, -40.0),
                ("D".into(), 0.0, 40.0),
            ],
        );
        for (key, value) in [("L", "left"), ("R", "right"), ("U", "up"), ("D", "down")] {
            symbol
                .fields
                .insert(format!("tokito_pin_orientation:{key}"), value.to_string());
        }

        let document = symbol_to_document(&symbol, "root", &HashMap::new());
        assert_eq!(document.pins[0].orientation, PinOrientation::Left);
        assert_eq!(document.pins[1].orientation, PinOrientation::Right);
        assert_eq!(document.pins[2].orientation, PinOrientation::Up);
        assert_eq!(document.pins[3].orientation, PinOrientation::Down);

        let reopened = document_symbol_to_sym(&document);
        for (key, value) in [("L", "left"), ("R", "right"), ("U", "up"), ("D", "down")] {
            assert_eq!(
                reopened
                    .fields
                    .get(&format!("tokito_pin_orientation:{key}"))
                    .map(String::as_str),
                Some(value)
            );
        }
    }

    #[test]
    fn flush_preserves_sheet_page_metadata() {
        let mut editor = SchematicEditor::default();
        // A loaded/previously committed editor has a no-op snapshot. Metadata
        // must invalidate that fast path even when canvas geometry is unchanged.
        assert!(editor.commit_projection());
        editor.restore_projection_from_core();
        let page = crate::models::PageSize::a3_landscape();
        editor.set_active_page_size(page.clone());
        if let Some(sheet) = editor.active_sheet_mut() {
            sheet
                .title_block
                .insert("title".into(), "Power tree".into());
        }
        assert!(editor.commit_projection());

        let mut doc = SchematicDocument::empty();
        flush_active_sheet(&editor, &mut doc, &HashMap::new());

        let sheet = doc
            .sheets
            .iter()
            .find(|s| s.id == editor.active_sheet_id)
            .unwrap();
        assert_eq!(sheet.path, "/");
        assert!((sheet.page_size.width - page.width).abs() <= 1.0);
        assert!((sheet.page_size.height - page.height).abs() <= 1.0);
        assert_eq!(
            sheet.title_block.get("title").map(String::as_str),
            Some("Power tree")
        );
    }

    #[test]
    fn adding_sheet_to_loaded_editor_survives_commit_export_and_history_932() {
        let mut editor = SchematicEditor::default();
        assert!(editor.commit_projection());
        editor.restore_projection_from_core();
        editor.clear_history();
        editor.sheets.push(SheetInfo::new_named(
            "child",
            "Power",
            crate::models::PageSize::a3_landscape(),
        ));
        assert!(editor.commit_projection());
        let saved = editor.core.export_v2().unwrap();
        assert_eq!(saved.sheets.len(), 2);
        assert!(saved
            .sheets
            .iter()
            .any(|s| s.id == "child" && s.name == "Power"));
        editor.undo();
        assert_eq!(editor.sheets.len(), 1);
        editor.redo();
        assert_eq!(editor.sheets.len(), 2);
        editor.set_active_sheet_name("Renamed root");
        editor.set_active_title_block_field("company", "QA company");
        assert!(editor.commit_projection());
        let saved = editor.core.export_v2().unwrap();
        let root = saved
            .sheets
            .iter()
            .find(|s| s.id == DEFAULT_SHEET_ID)
            .unwrap();
        assert_eq!(root.name, "Renamed root");
        assert_eq!(
            root.title_block.get("company").map(String::as_str),
            Some("QA company")
        );
    }

    #[test]
    fn delete_sheet_removes_contents_references_and_anchored_wires() {
        let mut doc = SchematicDocument::empty();
        doc.sheets.push(crate::models::SchematicSheet {
            id: "child".into(),
            name: "Child".into(),
            path: "/child".into(),
            page_size: crate::models::PageSize::a4_landscape(),
            grid: 40.0,
            title_block: Default::default(),
        });
        let sheet_symbol = Uuid::new_v4();
        doc.sheet_symbols.push(DocumentSheetSymbol {
            id: sheet_symbol,
            sheet_id: DEFAULT_SHEET_ID.into(),
            child_sheet_id: "child".into(),
            position: DocumentPoint { x: 0.0, y: 0.0 },
            body: DocumentRect {
                min: DocumentPoint { x: -40.0, y: -40.0 },
                max: DocumentPoint { x: 40.0, y: 40.0 },
            },
            pins: vec![],
        });
        doc.wire_segments.push(DocumentWireSegment {
            id: Uuid::new_v4(),
            sheet_id: DEFAULT_SHEET_ID.into(),
            start: DocumentPoint { x: 0.0, y: 0.0 },
            end: DocumentPoint { x: 40.0, y: 0.0 },
            net_name: Some("N".into()),
            net_id: Some(Uuid::new_v4()),
            start_pin: None,
            end_pin: None,
            start_hier: Some(DocumentHierAnchor::SheetPin {
                sheet_symbol,
                pin: Uuid::new_v4(),
            }),
            end_hier: None,
        });

        assert_eq!(
            delete_sheet_from_document(&mut doc, "child"),
            Ok(DEFAULT_SHEET_ID.into())
        );
        assert_eq!(doc.sheets.len(), 1);
        assert!(doc.sheet_symbols.is_empty());
        assert!(doc.wire_segments.is_empty());
    }

    #[test]
    fn delete_sheet_refuses_the_last_sheet_without_mutation() {
        let mut doc = SchematicDocument::empty();
        let before = serde_json::to_value(&doc).unwrap();

        assert_eq!(
            delete_sheet_from_document(&mut doc, DEFAULT_SHEET_ID),
            Err(DeleteSheetError::LastSheet)
        );
        assert_eq!(serde_json::to_value(&doc).unwrap(), before);
    }

    #[test]
    fn editor_sheet_delete_is_one_undoable_transaction() {
        let mut doc = SchematicDocument::empty();
        doc.sheets.push(crate::models::SchematicSheet {
            id: "child".into(),
            name: "Child".into(),
            path: "/child".into(),
            page_size: crate::models::PageSize::a4_landscape(),
            grid: 40.0,
            title_block: Default::default(),
        });
        let mut editor = SchematicEditor::default();
        hydrate_active_sheet(&mut editor, &doc, "child").unwrap();

        assert_eq!(editor.delete_sheet("child").unwrap(), DEFAULT_SHEET_ID);
        assert_eq!(editor.core.document().sheets.len(), 1);
        assert!(editor.core.can_undo());

        editor.undo();
        assert_eq!(editor.core.document().sheets.len(), 2);
        assert!(editor
            .core
            .document()
            .sheets
            .contains_key(&crate::core::SheetId::new("child")));

        editor.redo();
        assert_eq!(editor.core.document().sheets.len(), 1);
    }

    #[test]
    fn reopens_off_grid_symbol_with_wire_branch_and_no_connect() {
        use crate::layout::canvas::{symbol_pin_world, PinEndpoint};
        use crate::models::MirrorMode;

        for (rotation, mirror) in [
            (0.0, MirrorMode::None),
            (90.0, MirrorMode::X),
            (270.0, MirrorMode::Y),
        ] {
            let mut editor = SchematicEditor::default();
            let origin = Pos2::new(160.0, 220.0);
            let mut symbol = Sym::new_placed(
                "U1".into(),
                None,
                "Example".into(),
                origin,
                vec!["1".into(), "2".into()],
                vec![("1".into(), 40.0, 0.0), ("2".into(), -40.0, 0.0)],
            );
            symbol.pos = origin;
            symbol.rotation_deg = rotation;
            symbol.mirror = mirror;
            let pin = symbol_pin_world(&symbol, "1");
            let nc = symbol_pin_world(&symbol, "2");
            let junction = pin + egui::vec2(80.0, 0.0);
            let net_id = Uuid::new_v4();
            let anchored_id = Uuid::new_v4();
            let uid = symbol.uid;
            editor.symbols.push(symbol);
            for (id, start, end, start_pin) in [
                (
                    anchored_id,
                    pin,
                    junction,
                    Some(PinEndpoint {
                        sym_uid: uid,
                        ref_des: "U1".into(),
                        pin_name: "1".into(),
                    }),
                ),
                (
                    Uuid::new_v4(),
                    junction,
                    junction + egui::vec2(40.0, 0.0),
                    None,
                ),
                (
                    Uuid::new_v4(),
                    junction,
                    junction + egui::vec2(0.0, 40.0),
                    None,
                ),
            ] {
                editor.wire_segments.push(WireSegment {
                    id,
                    start,
                    end,
                    net_id,
                    net: "VIN".into(),
                    start_pin,
                    end_pin: None,
                    start_hier: None,
                    end_hier: None,
                });
            }
            editor.junctions.push(Junction::at(junction));
            editor.no_connects.push(NoConnect {
                id: Uuid::new_v4(),
                pos: nc,
            });
            let mut doc = SchematicDocument::empty();
            flush_projection_to_v2(&editor, &mut doc, &Default::default());
            let decoded = serde_json::from_slice(&serde_json::to_vec(&doc).unwrap()).unwrap();
            let mut reopened = SchematicEditor::default();
            hydrate_active_sheet(&mut reopened, &decoded, DEFAULT_SHEET_ID).unwrap();
            let symbol = &reopened.symbols[0];
            assert_eq!(symbol.pos, origin);
            let wire = reopened
                .wire_segments
                .iter()
                .find(|wire| wire.id == anchored_id)
                .unwrap();
            assert_eq!(wire.start_pin.as_ref().unwrap().sym_uid, uid);
            assert_eq!(wire.start, symbol_pin_world(symbol, "1"));
            assert_eq!(reopened.no_connects[0].pos, symbol_pin_world(symbol, "2"));
            assert_eq!(reopened.junctions[0].pos, junction);
            assert_eq!(
                reopened
                    .wire_segments
                    .iter()
                    .filter(|wire| wire.start == junction || wire.end == junction)
                    .count(),
                3
            );
        }
    }

    #[test]
    fn pin_metadata_override_preserves_anchor_identity_and_round_trips() {
        let mut editor = SchematicEditor::default();
        let mut symbol = Sym::new_placed(
            "U1".into(),
            Some("MCU:Example".into()),
            "Example".into(),
            Pos2::ZERO,
            vec!["1".into()],
            vec![("1".into(), 40.0, 0.0)],
        );
        symbol
            .fields
            .insert("tokito_pin_number:1".into(), "A1".into());
        symbol
            .fields
            .insert("tokito_pin_name:1".into(), "VDD_IO".into());
        let uid = symbol.uid;
        editor.symbols.push(symbol);
        editor.wire_segments.push(WireSegment {
            id: Uuid::new_v4(),
            start: Pos2::new(40.0, 0.0),
            end: Pos2::new(80.0, 0.0),
            net_id: Uuid::new_v4(),
            net: "VDD".into(),
            start_pin: Some(crate::layout::canvas::PinEndpoint {
                sym_uid: uid,
                ref_des: "U1".into(),
                pin_name: "1".into(),
            }),
            end_pin: None,
            start_hier: None,
            end_hier: None,
        });
        assert!(editor.commit_projection());

        let doc = editor.core.export_v2().unwrap();
        let pin = &doc.symbols[0].pins[0];
        assert_eq!(pin.key.as_deref(), Some("1"));
        assert_eq!(pin.number.as_deref(), Some("A1"));
        assert_eq!(pin.name, "VDD_IO");
        assert_eq!(doc.symbols[0].symbol_id.as_deref(), Some("MCU:Example"));
        assert_eq!(
            doc.wire_segments[0].start_pin.as_ref().unwrap().pin_name,
            "1"
        );

        let mut reopened = SchematicEditor::default();
        hydrate_active_sheet(&mut reopened, &doc, DEFAULT_SHEET_ID).unwrap();
        assert_eq!(reopened.symbols[0].pin_number("1"), "A1");
        assert_eq!(reopened.symbols[0].pin_display_name("1"), "VDD_IO");
        assert_eq!(
            reopened.wire_segments[0]
                .start_pin
                .as_ref()
                .unwrap()
                .pin_name,
            "1"
        );
    }

    /// A net label's rotation must survive flush → hydrate.
    ///
    /// `flush_active_sheet` used to write `PinOrientation::Right` for every
    /// label regardless of `rotation_deg`, so any label the user or the #540
    /// placement solver pointed left, up or down snapped back to pointing
    /// right on the next commit — flag and text then overhanging whatever sat
    /// on that side. Hydrate's `orientation_to_deg` had been correct all
    /// along; the writer simply had no inverse.
    #[test]
    fn net_label_rotation_round_trips_through_a_flush() {
        for (rotation, saved_orientation) in [
            (0.0, PinOrientation::Right),
            (90.0, PinOrientation::Up),
            (180.0, PinOrientation::Left),
            (270.0, PinOrientation::Down),
        ] {
            let mut editor = SchematicEditor::default();
            editor.net_labels.push(crate::layout::canvas::NetLabel {
                kicad_global_scope: false,
                text_height_nm: None,
                shape: None,
                id: Uuid::new_v4(),
                name: "SIG".into(),
                pos: Pos2::new(40.0, 40.0),
                kind: crate::models::NetLabelKind::Global,
                rotation_deg: rotation,
                anchor: None,
            });

            let mut doc = SchematicDocument::empty();
            // The staging adapter, which is what actually serialises the
            // projection's annotations; `flush_active_sheet` re-exports from
            // core and would only see committed geometry.
            flush_projection_to_v2(&editor, &mut doc, &HashMap::new());
            assert_eq!(
                doc.net_labels.len(),
                1,
                "the label must reach the document at all"
            );
            assert_eq!(doc.net_labels[0].orientation, saved_orientation);
            let mut reopened = SchematicEditor::default();
            hydrate_active_sheet(&mut reopened, &doc, DEFAULT_SHEET_ID).unwrap();

            assert_eq!(
                reopened.net_labels[0].rotation_deg, rotation,
                "label rotation {rotation} did not survive the round trip"
            );
        }
    }

    #[test]
    fn global_label_shape_survives_save_reopen_and_undo() {
        use crate::models::{GlobalLabelShape, NetLabelKind};

        let mut editor = SchematicEditor::default();
        editor.net_labels.push(NetLabel {
            kicad_global_scope: false,
            text_height_nm: None,
            shape: None,
            id: Uuid::new_v4(),
            name: "BUS".into(),
            pos: Pos2::new(40.0, 40.0),
            kind: NetLabelKind::Global,
            rotation_deg: 270.0,
            anchor: None,
        });
        assert!(editor.commit_projection());
        let old = editor.core.export_v2().unwrap();
        let old_json = serde_json::to_value(&old).unwrap();
        assert!(old_json["net_labels"][0].get("shape").is_none());
        let old: SchematicDocument = serde_json::from_value(old_json).unwrap();
        assert_eq!(old.net_labels[0].shape, None);

        editor.net_labels[0].shape = Some(GlobalLabelShape::TriState);
        assert!(editor.commit_projection());
        let saved = editor.core.export_v2().unwrap();
        let json = serde_json::to_value(&saved).unwrap();
        assert_eq!(json["net_labels"][0]["shape"], "tri_state");
        let saved = serde_json::from_value(json).unwrap();
        let mut reopened = SchematicEditor::default();
        hydrate_active_sheet(&mut reopened, &saved, DEFAULT_SHEET_ID).unwrap();
        assert_eq!(
            reopened.net_labels[0].shape,
            Some(GlobalLabelShape::TriState)
        );
        assert_eq!(reopened.net_labels[0].rotation_deg, 270.0);

        editor.undo().expect("undo shape change");
        assert_eq!(editor.net_labels[0].shape, None);
        editor.redo().expect("redo shape change");
        assert_eq!(editor.net_labels[0].shape, Some(GlobalLabelShape::TriState));
    }

    /// An anchored net label / power symbol built by the editor, plus the
    /// symbol carrying the pin it is anchored to.
    fn anchored_annotation_editor() -> (SchematicEditor, Pos2) {
        let mut editor = SchematicEditor::default();
        let sym = crate::layout::canvas::Sym {
            uid: Uuid::new_v4(),
            ref_des: "U1".into(),
            part_id: None,
            pos: Pos2::new(200.0, 200.0),
            rotation_deg: 0.0,
            mirror: crate::models::MirrorMode::None,
            pins: vec!["1".into(), "2".into()],
            footprint_ref: None,
            symbol_id: Some("MCU:Example".into()),
            pin_layout: vec![("1".into(), -40.0, 0.0), ("2".into(), 40.0, 0.0)],
            pin_electrical: std::collections::HashMap::new(),
            value: "U".into(),
            fields: std::collections::BTreeMap::new(),
        };
        let pin = crate::layout::canvas::symbol_pin_world(&sym, "2");
        let offset = egui::Vec2::new(80.0, 0.0);
        let anchor = Some(crate::layout::canvas::LabelAnchor {
            pin: crate::layout::canvas::PinEndpoint::of(&sym, "2"),
            offset,
        });
        editor.symbols = vec![sym];
        editor.net_labels.push(NetLabel {
            kicad_global_scope: false,
            text_height_nm: None,
            shape: None,
            id: Uuid::new_v4(),
            name: "SIG".into(),
            pos: pin + offset,
            kind: crate::models::NetLabelKind::Global,
            rotation_deg: 0.0,
            anchor: anchor.clone(),
        });
        editor.power_symbols.push(PowerSymbol {
            id: Uuid::new_v4(),
            name: "GND".into(),
            pos: pin + offset,
            anchor,
        });
        (editor, pin)
    }

    /// tokito#669: save → load → save must preserve the anchor.
    ///
    /// The second save is the one that matters. `flush_active_sheet` re-exports
    /// from `EditorCore`, and `crate::core` v0.4.4 has no anchor on
    /// `NetLabel`/`PowerPort` — so a field that only lived on the v2 struct
    /// would be written by the first save and silently dropped by the next.
    /// The anchor rides the anchoring symbol's `tokito_label_anchor:{id}`
    /// field through core to prevent exactly that.
    #[test]
    fn annotation_anchor_survives_save_load_save_669() {
        let (editor, pin) = anchored_annotation_editor();
        let label_id = editor.net_labels[0].id;
        let power_id = editor.power_symbols[0].id;

        let mut staged = SchematicDocument::empty();
        flush_projection_to_v2(&editor, &mut staged, &HashMap::new());
        let mut core = super::super::core_runtime::EditorCore::from_v2(&staged).expect("imports");

        // Save #1.
        let first = core.export_v2().expect("exports");
        let saved_label = first.net_labels[0].anchor.clone().expect("label anchor");
        assert_eq!(saved_label.pin_name, "2");
        assert_eq!(saved_label.ref_des, "U1");
        assert!(first.power_symbols[0].anchor.is_some());

        // Reload through JSON, exactly as a design file does.
        let json = serde_json::to_string(&first).expect("serialises");
        let decoded: SchematicDocument = serde_json::from_str(&json).expect("deserialises");
        let mut reloaded = SchematicEditor::default();
        hydrate_active_sheet(&mut reloaded, &decoded, DEFAULT_SHEET_ID).expect("loads");

        let hydrated = reloaded.net_labels[0].anchor.as_ref().expect("kept");
        assert_eq!(hydrated.pin.pin_name, "2");
        assert_eq!(
            hydrated.offset,
            egui::Vec2::new(80.0, 0.0),
            "the offset must be re-derived from the persisted position and the \
             pin's live geometry"
        );
        assert_eq!(
            reloaded.power_symbols[0].anchor.as_ref().unwrap().offset,
            hydrated.offset
        );
        assert_eq!(reloaded.net_labels[0].pos, pin + egui::Vec2::new(80.0, 0.0));

        // Save #2 — the round trip that used to lose it.
        core = super::super::core_runtime::EditorCore::from_v2(&decoded).expect("re-imports");
        let second = core.export_v2().expect("re-exports");
        assert_eq!(
            second
                .net_labels
                .iter()
                .find(|l| l.id == label_id)
                .and_then(|l| l.anchor.as_ref())
                .map(|a| a.pin_name.as_str()),
            Some("2"),
            "the label anchor must survive a second save"
        );
        assert_eq!(
            second
                .power_symbols
                .iter()
                .find(|p| p.id == power_id)
                .and_then(|p| p.anchor.as_ref())
                .map(|a| a.pin_name.as_str()),
            Some("2"),
            "the power-symbol anchor must survive a second save"
        );
    }

    /// tokito#776: moving an anchored part may move the flag and its lead, but
    /// must never reinterpret the flag's persisted facing as a migration.
    #[test]
    fn moving_an_anchored_part_preserves_net_flag_rotation_776() {
        for rotation in [0.0_f32, 90.0, 180.0, 270.0] {
            let (mut editor, old_pin) = anchored_annotation_editor();
            editor.net_labels[0].rotation_deg = rotation;

            editor.symbols[0].pos += egui::vec2(120.0, -80.0);
            editor.sync_anchored_wire_endpoints();

            assert_eq!(editor.net_labels[0].rotation_deg, rotation);
            assert_eq!(
                editor.net_labels[0].pos,
                old_pin + egui::vec2(120.0, -80.0) + egui::vec2(80.0, 0.0),
                "the flag must follow its pin while retaining its facing"
            );

            let mut staged = SchematicDocument::empty();
            flush_projection_to_v2(&editor, &mut staged, &HashMap::new());
            let mut reopened = SchematicEditor::default();
            hydrate_active_sheet(&mut reopened, &staged, DEFAULT_SHEET_ID).expect("reloads");

            assert_eq!(
                reopened.net_labels[0].rotation_deg, rotation,
                "move commit/reload rotated a {rotation} degree flag"
            );
        }
    }

    /// Backward compatibility: a document written before the field existed
    /// carries no `anchor`, must load cleanly, and must behave exactly as it
    /// did — nothing re-anchors it. Same contract as `DocumentPin::key`.
    #[test]
    fn a_document_without_an_anchor_loads_unanchored_669() {
        let (editor, _) = anchored_annotation_editor();
        let mut staged = SchematicDocument::empty();
        flush_projection_to_v2(&editor, &mut staged, &HashMap::new());

        // Strip the field the way an older writer would have: it is simply
        // absent from the JSON.
        let mut value = serde_json::to_value(&staged).expect("serialises");
        for list in ["net_labels", "power_symbols"] {
            for item in value[list].as_array_mut().expect("array") {
                item.as_object_mut().expect("object").remove("anchor");
            }
        }
        assert!(
            !serde_json::to_string(&value)
                .unwrap()
                .contains("\"anchor\""),
            "fixture precondition: no anchor left in the JSON"
        );
        let older: SchematicDocument = serde_json::from_value(value).expect("older doc loads");
        assert!(older.net_labels[0].anchor.is_none());

        let mut reopened = SchematicEditor::default();
        hydrate_active_sheet(&mut reopened, &older, DEFAULT_SHEET_ID).expect("loads");
        assert!(reopened.net_labels[0].anchor.is_none());
        assert!(reopened.power_symbols[0].anchor.is_none());
    }

    /// Forward compatibility: a document this build writes must still load in
    /// a build that has never heard of `anchor`. Serde ignores unknown fields
    /// unless a struct opts into `deny_unknown_fields`, and nothing in this
    /// workspace does — this pins that, by deserialising a current document
    /// into a stand-in for the older struct.
    #[test]
    fn a_build_without_the_anchor_field_still_loads_our_documents_669() {
        #[derive(serde::Deserialize)]
        #[allow(dead_code)]
        struct OlderNetLabel {
            id: Uuid,
            sheet_id: String,
            name: String,
            kind: crate::models::NetLabelKind,
            position: DocumentPoint,
            orientation: PinOrientation,
        }

        let (editor, _) = anchored_annotation_editor();
        let mut staged = SchematicDocument::empty();
        flush_projection_to_v2(&editor, &mut staged, &HashMap::new());
        assert!(staged.net_labels[0].anchor.is_some());

        let json = serde_json::to_string(&staged.net_labels[0]).expect("serialises");
        assert!(json.contains("\"anchor\""), "fixture precondition");
        let older: OlderNetLabel =
            serde_json::from_str(&json).expect("an older build must still read this label");
        assert_eq!(older.name, "SIG");
    }

    /// BOM v2 (tokito#816): an owed relink reaches every sheet — not only the
    /// active one — as one undoable transaction that rewrites explicit MPN
    /// fields and stamps the new link, leaving other symbols alone.
    #[test]
    fn relinking_designators_reaches_symbols_on_inactive_sheets_816() {
        let mut editor = SchematicEditor::default();
        for (i, ref_des) in ["R1", "R2", "R3"].into_iter().enumerate() {
            let mut symbol = Sym::new_placed(
                ref_des.into(),
                Some("Device:R".into()),
                "10k".into(),
                Pos2::new(200.0 * i as f32, 0.0),
                vec!["1".into(), "2".into()],
                vec![("1".into(), -40.0, 0.0), ("2".into(), 40.0, 0.0)],
            );
            symbol.fields.insert("MPN".into(), "OLD".into());
            editor.symbols.push(symbol);
        }
        assert!(editor.commit_projection());
        let mut doc = editor.core.export_v2().unwrap();
        doc.sheets.push(crate::models::SchematicSheet {
            id: "child".into(),
            name: "Child".into(),
            path: "/child".into(),
            page_size: crate::models::PageSize::a4_landscape(),
            grid: 40.0,
            title_block: Default::default(),
        });
        // R2 lives on the child sheet; the root sheet stays active.
        doc.symbols
            .iter_mut()
            .find(|s| s.ref_des == "R2")
            .unwrap()
            .sheet_id = "child".into();
        hydrate_active_sheet(&mut editor, &doc, DEFAULT_SHEET_ID).unwrap();
        assert!(editor.symbols.iter().all(|s| s.ref_des != "R2"));

        let chosen = Uuid::new_v4();
        let designators = ["R1".to_string(), "R2".to_string()];
        let changed = editor
            .relink_designators_to_part(&designators, chosen, "NEW", "Maker")
            .unwrap();
        assert_eq!(changed, 2);
        let symbol = |doc: &SchematicDocument, r: &str| {
            doc.symbols
                .iter()
                .find(|s| s.ref_des == r)
                .cloned()
                .unwrap()
        };
        let after = editor.core.export_v2().unwrap();
        for r in ["R1", "R2"] {
            let s = symbol(&after, r);
            assert_eq!(s.part_id, Some(chosen), "{r} relinked (any sheet)");
            assert_eq!(s.fields.get("MPN").map(String::as_str), Some("NEW"));
            assert!(s
                .fields
                .get(crate::services::bom_sync::BOM_LINK_FIELD)
                .is_some_and(|stamp| stamp.starts_with(&chosen.to_string())));
        }
        assert_eq!(
            symbol(&after, "R3").part_id,
            None,
            "other designators untouched"
        );
        assert_eq!(
            editor
                .symbols
                .iter()
                .find(|s| s.ref_des == "R1")
                .and_then(|s| s.part_id),
            Some(chosen),
            "active projection reloaded from core"
        );
        // Idempotent, and one undo step that takes the replacement back.
        assert_eq!(
            editor
                .relink_designators_to_part(&designators, chosen, "NEW", "Maker")
                .unwrap(),
            0
        );
        editor.undo();
        let undone = editor.core.export_v2().unwrap();
        assert_eq!(symbol(&undone, "R1").part_id, None);
        assert_eq!(symbol(&undone, "R2").part_id, None);
        assert_eq!(
            symbol(&undone, "R1").fields.get("MPN").map(String::as_str),
            Some("OLD")
        );
    }
}
