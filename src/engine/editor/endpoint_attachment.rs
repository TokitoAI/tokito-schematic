//! Prepare a local, explicit attachment of a loose wire end.

use std::sync::Arc;

use crate::core::{
    Anchor, Command, CoreDocument, ElectricalPinType, NodeId, NodeKind, PinAnchor, PinIdentity,
    Point, SheetId, WireEdge, WireEdgeId, WireEndpoint, WirePath,
};
use uuid::Uuid;

use super::core_runtime::{CoreRuntimeError, EditorCore};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireEnd {
    Start,
    End,
}

impl WireEnd {
    fn endpoints(self, edge: &WireEdge) -> (&WireEndpoint, &WireEndpoint) {
        match self {
            Self::Start => (&edge.start, &edge.end),
            Self::End => (&edge.end, &edge.start),
        }
    }
}

#[derive(Clone, Debug)]
pub struct LooseWireEnd {
    document: Arc<CoreDocument>,
    epoch: u64,
    sheet: SheetId,
    edge: WireEdgeId,
    end: WireEnd,
}

#[derive(Clone, Debug)]
pub struct EndpointAttachment {
    source: LooseWireEnd,
    path: WirePath,
    legs: Vec<[Point; 2]>,
}

#[derive(Debug, thiserror::Error)]
pub enum AttachmentError {
    #[error("The schematic changed during the endpoint drag.")]
    Stale,
    #[error("This pin is explicitly marked as unconnected.")]
    NoConnect,
    #[error("The wire and pin belong to different nets.")]
    NetConflict,
    #[error("The attachment would disturb another connection.")]
    Obstructed,
    #[error(transparent)]
    Core(#[from] CoreRuntimeError),
}

impl LooseWireEnd {
    pub fn capture(
        core: &EditorCore,
        sheet: SheetId,
        edge: WireEdgeId,
        end: WireEnd,
    ) -> Option<Self> {
        let doc = core.document();
        let (path, _) = core.wire_edge_location(&sheet, edge)?;
        let data = doc.sheets.get(&sheet)?;
        let source = data.wire_paths.get(&path)?.edges.get(&edge)?;
        let (loose, fixed) = end.endpoints(source);
        let Anchor::Free(node) = &loose.anchor else {
            return None;
        };
        if !source.is_orthogonal()
            || loose.position == fixed.position
            || data.nodes.get(node)?.kind != NodeKind::Free
            || data
                .wire_paths
                .values()
                .flat_map(|path| path.edges.values())
                .flat_map(|edge| [&edge.start, &edge.end])
                .any(|ep| ep.position == loose.position && !std::ptr::eq(ep, loose))
            || data
                .labels
                .values()
                .any(|label| label.position == loose.position)
            || data
                .power_ports
                .values()
                .any(|port| port.position == loose.position)
            || data
                .no_connects
                .values()
                .any(|marker| marker.position == loose.position)
        {
            return None;
        }
        Some(Self {
            document: core.document_shared(),
            epoch: core.edit_epoch(),
            sheet,
            edge,
            end,
        })
    }

    pub fn is_current(&self, core: &EditorCore, sheet: &SheetId) -> bool {
        &self.sheet == sheet
            && !core.has_pending_stage()
            && self.epoch == core.edit_epoch()
            && std::ptr::eq(self.document.as_ref(), core.document())
    }

    /// Pick the uniquely closest pin within the hit radius, if it is visible.
    /// A hidden pin can still make a terminal ambiguous. The caller converts
    /// the hit radius from screen points to world units.
    pub fn nearest_pin(&self, x: f32, y: f32, radius: f32) -> Option<(PinIdentity, Point)> {
        let mut best = None;
        let mut best_distance = radius * radius;
        let mut tied = false;
        for symbol in self.document.sheets[&self.sheet].symbols.values() {
            for (key, pin) in &symbol.pins {
                let Some(position) = symbol.absolute_pin_position(key) else {
                    continue;
                };
                let distance = (position.x as f32 - x).powi(2) + (position.y as f32 - y).powi(2);
                if distance > best_distance + 0.0001 {
                    continue;
                }
                if best.is_some() && (distance - best_distance).abs() <= 0.0001 {
                    tied = true;
                } else {
                    best = Some((
                        PinIdentity {
                            symbol: symbol.id,
                            key: key.clone(),
                        },
                        position,
                        pin.visible,
                    ));
                    best_distance = distance;
                    tied = false;
                }
            }
        }
        best.filter(|(_, _, visible)| *visible && !tied)
            .map(|(pin, position, _)| (pin, position))
    }

    pub fn prepare(
        &self,
        core: &EditorCore,
        pin: PinIdentity,
    ) -> Result<EndpointAttachment, AttachmentError> {
        if !self.is_current(core, &self.sheet) {
            return Err(AttachmentError::Stale);
        }
        let sheet = &self.document.sheets[&self.sheet];
        let symbol = sheet
            .symbols
            .get(&pin.symbol)
            .ok_or(AttachmentError::Obstructed)?;
        let position = symbol
            .absolute_pin_position(&pin.key)
            .ok_or(AttachmentError::Obstructed)?;
        if self
            .nearest_pin(position.x as f32, position.y as f32, 0.0)
            .as_ref()
            .map(|(id, _)| id)
            != Some(&pin)
        {
            return Err(AttachmentError::Obstructed);
        }
        let anchor = Anchor::Pin(PinAnchor {
            symbol_id: pin.symbol,
            pin: pin.key.clone(),
            legacy: None,
        });
        if symbol.pins[&pin.key].electrical_type == ElectricalPinType::NoConnect
            || sheet
                .no_connects
                .values()
                .any(|marker| marker.position == position)
        {
            return Err(AttachmentError::NoConnect);
        }
        let connectivity = core.connectivity();
        let source_net = connectivity.edge_nets.get(&(self.sheet.clone(), self.edge));
        let pin_net = connectivity.pin_nets.get(&pin);
        if let (Some(a), Some(b)) = (source_net, pin_net) {
            let source = &connectivity.nets[a];
            let target = &connectivity.nets[b];
            if a != b
                && ((source.name.is_some() && target.name.is_some() && source.name != target.name)
                    || (!source.logical_members.is_empty()
                        && !target.logical_members.is_empty()
                        && source.logical_members.is_disjoint(&target.logical_members)))
            {
                return Err(AttachmentError::NetConflict);
            }
        }

        let (path_id, _) = core
            .wire_edge_location(&self.sheet, self.edge)
            .ok_or(AttachmentError::Stale)?;
        let mut path = sheet.wire_paths[&path_id].clone();
        let edge = &path.edges[&self.edge];
        let (loose, fixed) = self.end.endpoints(edge);
        if position == fixed.position {
            return Err(AttachmentError::Obstructed);
        }
        let bend = if fixed.position.y == loose.position.y {
            Point::new(position.x, fixed.position.y)
        } else {
            Point::new(fixed.position.x, position.y)
        };
        let legs = if bend == fixed.position || bend == position {
            vec![[fixed.position, position]]
        } else {
            vec![[fixed.position, bend], [bend, position]]
        };

        let touches = |point: Point| {
            point != fixed.position
                && legs
                    .iter()
                    .any(|[a, b]| point.is_on_orthogonal_segment(*a, *b))
        };
        // V2 import can join endpoints at pin or junction coordinates. Leave
        // only interior-to-interior crossings, plus the two intended contacts.
        for other in sheet
            .wire_paths
            .values()
            .flat_map(|path| path.edges.values())
            .filter(|edge| edge.id != self.edge)
        {
            if [&other.start, &other.end].into_iter().any(|ep| {
                touches(ep.position)
                    && !(ep.position == position
                        && matches!(&ep.anchor, Anchor::Pin(existing)
                        if existing.symbol_id == pin.symbol && existing.pin == pin.key))
            }) || legs.iter().any(|[a, b]| {
                [*a, *b].into_iter().any(|p| {
                    p != fixed.position
                        && p != other.start.position
                        && p != other.end.position
                        && p.is_on_orthogonal_segment(other.start.position, other.end.position)
                }) || overlaps(*a, *b, other.start.position, other.end.position)
            }) {
                return Err(AttachmentError::Obstructed);
            }
        }
        if sheet
            .nodes
            .values()
            .any(|node| node.kind == NodeKind::Junction && touches(node.position))
            || sheet.symbols.values().any(|symbol| {
                symbol.pins.keys().any(|key| {
                    (symbol.id != pin.symbol || key != &pin.key)
                        && symbol.absolute_pin_position(key).is_some_and(touches)
                })
            })
            || sheet
                .labels
                .values()
                .map(|label| label.position)
                .chain(sheet.power_ports.values().map(|port| port.position))
                .any(|point| {
                    touches(point)
                        || (point != fixed.position
                            && point.is_on_orthogonal_segment(loose.position, fixed.position))
                })
        {
            return Err(AttachmentError::Obstructed);
        }

        let target = WireEndpoint { position, anchor };
        let replacement = if legs.len() == 1 {
            target.clone()
        } else {
            WireEndpoint {
                position: bend,
                anchor: Anchor::Free(NodeId::new(Uuid::new_v4())),
            }
        };
        let mut changed = edge.clone();
        match self.end {
            WireEnd::Start => changed.start = replacement.clone(),
            WireEnd::End => changed.end = replacement.clone(),
        }
        path.edges.insert(self.edge, changed);
        if legs.len() == 2 {
            let id = WireEdgeId::new(Uuid::new_v4());
            path.edges.insert(
                id,
                WireEdge {
                    id,
                    start: replacement,
                    end: target,
                },
            );
            path.edge_order.push(id);
        }
        let mut scratch = CoreDocument::clone(&self.document);
        crate::core::execute(
            &mut scratch,
            Command::PutWirePath {
                sheet: self.sheet.clone(),
                path: path.clone(),
            },
        )
        .map_err(CoreRuntimeError::from)?;
        Ok(EndpointAttachment {
            source: self.clone(),
            path,
            legs,
        })
    }
}

impl EndpointAttachment {
    pub fn legs(&self) -> &[[Point; 2]] {
        &self.legs
    }

    pub fn commit(self, core: &mut EditorCore, sheet: &SheetId) -> Result<(), AttachmentError> {
        if !self.source.is_current(core, sheet) {
            return Err(AttachmentError::Stale);
        }
        core.execute(Command::PutWirePath {
            sheet: sheet.clone(),
            path: self.path,
        })?;
        Ok(())
    }
}

fn overlaps(a: Point, b: Point, c: Point, d: Point) -> bool {
    let interval = |a: i64, b: i64, c: i64, d: i64| a.min(b).max(c.min(d)) < a.max(b).min(c.max(d));
    (a.x == b.x && b.x == c.x && c.x == d.x && interval(a.y, b.y, c.y, d.y))
        || (a.y == b.y && b.y == c.y && c.y == d.y && interval(a.x, b.x, c.x, d.x))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{
        ConnectivitySnapshot, Mirror, NetId, NodeId, Orientation, Pin, PinKey, Rotation, Sheet,
        SymbolId, SymbolInstance, WirePathId,
    };

    fn symbol(id: u128, position: Point, offset: Point) -> (PinIdentity, SymbolInstance) {
        let symbol = SymbolId::new(Uuid::from_u128(id));
        let key = PinKey::new("1");
        let pin = Pin {
            key: key.clone(),
            number: Some("1".into()),
            name: "1".into(),
            electrical_type: ElectricalPinType::Passive,
            offset,
            orientation: Orientation::Right,
            visible: true,
        };
        let identity = PinIdentity {
            symbol,
            key: key.clone(),
        };
        (
            identity,
            SymbolInstance {
                id: symbol,
                part_id: None,
                library_id: None,
                reference: format!("J{id}"),
                value: None,
                position,
                rotation: Rotation::R0,
                mirror: Mirror::None,
                fields: Default::default(),
                footprint_ref: None,
                pins: [(key.clone(), pin)].into(),
                pin_order: vec![key],
                body: None,
            },
        )
    }

    fn free(id: u128, x: i64, y: i64) -> WireEndpoint {
        WireEndpoint {
            position: Point::new(x, y),
            anchor: Anchor::Free(NodeId::new(Uuid::from_u128(id))),
        }
    }

    fn terminal(pin: &PinIdentity, position: Point) -> WireEndpoint {
        WireEndpoint {
            position,
            anchor: Anchor::Pin(PinAnchor {
                symbol_id: pin.symbol,
                pin: pin.key.clone(),
                legacy: None,
            }),
        }
    }

    fn wire(id: u128, start: WireEndpoint, end: WireEndpoint) -> (WireEdgeId, WirePath) {
        let edge = WireEdgeId::new(Uuid::from_u128(id));
        (
            edge,
            WirePath {
                id: WirePathId::new(Uuid::from_u128(id + 100)),
                logical_net: None,
                edges: [(
                    edge,
                    WireEdge {
                        id: edge,
                        start,
                        end,
                    },
                )]
                .into(),
                edge_order: vec![edge],
            },
        )
    }

    fn scene(
        rotation: Rotation,
        mirror: Mirror,
    ) -> (
        EditorCore,
        SheetId,
        WireEdgeId,
        WireEdgeId,
        PinIdentity,
        PinIdentity,
    ) {
        let sheet_id = SheetId::new(crate::models::DEFAULT_SHEET_ID);
        let sheet = Sheet::empty(sheet_id.clone(), "Root", "/");
        let mut document = CoreDocument::empty();
        document.sheet_order.push(sheet_id.clone());
        document.sheets.insert(sheet_id.clone(), sheet);
        let (_, fixed) = symbol(1, Point::new(0, 0), Point::new(0, 0));
        let (target, mut placed) = symbol(2, Point::new(240, 120), Point::new(17, 11));
        placed.rotation = rotation;
        placed.mirror = mirror;
        let (branch_pin, branch_symbol) = symbol(3, Point::new(0, -120), Point::new(0, 0));
        let (fixed_pin, _) = symbol(1, Point::new(0, 0), Point::new(0, 0));
        for symbol in [fixed, placed, branch_symbol] {
            crate::core::execute(
                &mut document,
                Command::PlaceSymbol {
                    sheet: sheet_id.clone(),
                    symbol,
                },
            )
            .unwrap();
        }
        let fixed = terminal(&fixed_pin, Point::new(0, 0));
        let (edge, source) = wire(20, fixed.clone(), free(30, 160, 0));
        let (_, branch) = wire(21, fixed, terminal(&branch_pin, Point::new(0, -120)));
        let (crossing, foreign) = wire(22, free(31, 200, -80), free(32, 200, 80));
        for path in [source, branch, foreign] {
            crate::core::execute(
                &mut document,
                Command::PutWirePath {
                    sheet: sheet_id.clone(),
                    path,
                },
            )
            .unwrap();
        }
        let connectivity = ConnectivitySnapshot::build(&document);
        let mut core = EditorCore::detached(document, connectivity);
        core.restart_queue();
        (core, sheet_id, edge, crossing, target, branch_pin)
    }

    #[test]
    fn exact_transformed_attachment_preserves_branch_and_plain_crossing_through_reopen() {
        for rotation in [Rotation::R0, Rotation::R90, Rotation::R180, Rotation::R270] {
            for mirror in [Mirror::None, Mirror::X, Mirror::Y] {
                let (mut core, sheet, edge, crossing, target, branch_pin) = scene(rotation, mirror);
                let original = core.document_shared();
                let gesture =
                    LooseWireEnd::capture(&core, sheet.clone(), edge, WireEnd::End).unwrap();
                assert!(
                    LooseWireEnd::capture(&core, sheet.clone(), edge, WireEnd::Start).is_none()
                );
                let position = original
                    .symbol(target.symbol)
                    .unwrap()
                    .absolute_pin_position(&target.key)
                    .unwrap();
                assert_eq!(
                    gesture.nearest_pin(position.x as f32 + 3.0, position.y as f32, 8.0),
                    Some((target.clone(), position))
                );
                assert!(gesture
                    .nearest_pin(position.x as f32 + 9.0, position.y as f32, 8.0)
                    .is_none());
                let preview = gesture.prepare(&core, target.clone()).unwrap();
                assert_eq!(
                    preview.legs(),
                    &[
                        [Point::ORIGIN, Point::new(position.x, 0)],
                        [Point::new(position.x, 0), position]
                    ]
                );
                assert_eq!(core.undo_len(), 0);
                preview.commit(&mut core, &sheet).unwrap();
                assert_eq!(core.undo_len(), 1);
                let assert_connectivity = |core: &EditorCore| {
                    let snapshot = core.connectivity();
                    assert_eq!(snapshot.pin_nets[&target], snapshot.pin_nets[&branch_pin]);
                    assert_eq!(
                        snapshot.pin_nets[&target],
                        snapshot.edge_nets[&(sheet.clone(), edge)]
                    );
                    assert_ne!(
                        snapshot.pin_nets[&target],
                        snapshot.edge_nets[&(sheet.clone(), crossing)]
                    );
                };
                assert_connectivity(&core);
                let saved = core.export_v2().unwrap();
                assert_connectivity(&EditorCore::from_v2(&saved).unwrap());
                core.undo().unwrap();
                assert_eq!(core.document(), original.as_ref());
                core.redo().unwrap();
                assert_connectivity(&core);
            }
        }
    }

    #[test]
    fn stacked_and_equidistant_pins_leave_no_target_and_stale_plans_cannot_commit() {
        let (mut core, sheet, edge, _, target, _) = scene(Rotation::R0, Mirror::None);
        let source = LooseWireEnd::capture(&core, sheet.clone(), edge, WireEnd::End).unwrap();
        let prepared = source.prepare(&core, target).unwrap();
        let (_, stacked) = symbol(4, Point::new(257, 131), Point::ORIGIN);
        let (_, other) = symbol(5, Point::new(267, 131), Point::ORIGIN);
        for symbol in [stacked, other] {
            core.execute(Command::PlaceSymbol {
                sheet: sheet.clone(),
                symbol,
            })
            .unwrap();
        }
        let current = LooseWireEnd::capture(&core, sheet.clone(), edge, WireEnd::End).unwrap();
        assert!(current.nearest_pin(257.0, 131.0, 8.0).is_none());
        assert!(current.nearest_pin(262.0, 131.0, 8.0).is_none());
        assert_eq!(
            current.nearest_pin(266.0, 131.0, 8.0).unwrap().0.symbol,
            SymbolId::new(Uuid::from_u128(5))
        );
        assert!(matches!(
            prepared.commit(&mut core, &sheet),
            Err(AttachmentError::Stale)
        ));
        assert_eq!(core.undo_len(), 2);
    }

    #[test]
    fn conflicting_nets_and_shared_ends_are_refused() {
        let (mut core, sheet, edge, _, target, _) = scene(Rotation::R0, Mirror::None);
        let net = |id| NetId::new(Uuid::from_u128(id));
        let source_path = core.wire_edge_location(&sheet, edge).unwrap().0;
        let mut source_path = core.document().sheets[&sheet].wire_paths[&source_path].clone();
        source_path.logical_net = Some(net(201));
        let (_, mut target_path) = wire(
            24,
            terminal(&target, Point::new(257, 131)),
            free(34, 360, 131),
        );
        target_path.logical_net = Some(net(202));
        core.execute(Command::Batch(vec![
            Command::PutLogicalNet(crate::core::LogicalNet {
                id: net(201),
                name: Some("SIG".into()),
            }),
            Command::PutLogicalNet(crate::core::LogicalNet {
                id: net(202),
                name: Some("GND".into()),
            }),
            Command::PutWirePath {
                sheet: sheet.clone(),
                path: source_path,
            },
            Command::PutWirePath {
                sheet: sheet.clone(),
                path: target_path,
            },
        ]))
        .unwrap();
        let gesture = LooseWireEnd::capture(&core, sheet.clone(), edge, WireEnd::End).unwrap();
        assert!(matches!(
            gesture.prepare(&core, target),
            Err(AttachmentError::NetConflict)
        ));
        let (_, continuation) = wire(25, free(30, 160, 0), free(35, 160, 80));
        core.execute(Command::PutWirePath {
            sheet: sheet.clone(),
            path: continuation,
        })
        .unwrap();
        assert!(LooseWireEnd::capture(&core, sheet, edge, WireEnd::End).is_none());
    }
}
