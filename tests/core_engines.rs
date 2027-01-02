use std::collections::BTreeMap;

use tokito_schematic::core::*;
use uuid::Uuid;

fn uuid(value: u128) -> Uuid {
    Uuid::from_u128(value)
}

fn node(value: u128, kind: NodeKind, position: Point) -> TopologyNode {
    TopologyNode {
        id: NodeId::new(uuid(value)),
        kind,
        position,
    }
}

fn endpoint(node: &TopologyNode) -> WireEndpoint {
    WireEndpoint {
        position: node.position,
        anchor: match node.kind {
            NodeKind::Junction => Anchor::Junction(node.id),
            NodeKind::Free => Anchor::Free(node.id),
        },
    }
}

fn path(
    path_id: u128,
    net: Option<NetId>,
    edges: Vec<(u128, WireEndpoint, WireEndpoint)>,
) -> WirePath {
    let edges: Vec<_> = edges
        .into_iter()
        .map(|(id, start, end)| {
            let id = WireEdgeId::new(uuid(id));
            (id, WireEdge { id, start, end })
        })
        .collect();
    WirePath {
        id: WirePathId::new(uuid(path_id)),
        logical_net: net,
        edge_order: edges.iter().map(|(id, _)| *id).collect(),
        edges: edges.into_iter().collect(),
    }
}

fn document_with_sheet() -> (CoreDocument, SheetId) {
    let sheet_id = SheetId::new("root");
    let mut document = CoreDocument::empty();
    document.sheets.insert(
        sheet_id.clone(),
        Sheet::empty(sheet_id.clone(), "Root", "/"),
    );
    document.sheet_order.push(sheet_id.clone());
    (document, sheet_id)
}

fn simple_symbol(id: u128, position: Point) -> SymbolInstance {
    let id = SymbolId::new(uuid(id));
    let key = PinKey::new("1");
    SymbolInstance {
        id,
        part_id: None,
        library_id: Some("Device:R".into()),
        reference: format!("R{id}"),
        value: None,
        position,
        rotation: Rotation::R0,
        mirror: Mirror::None,
        fields: BTreeMap::new(),
        footprint_ref: None,
        pins: BTreeMap::from([(
            key.clone(),
            Pin {
                key: key.clone(),
                number: Some("1".into()),
                name: "A".into(),
                electrical_type: ElectricalPinType::Passive,
                offset: Point::ORIGIN,
                orientation: Orientation::Right,
                visible: true,
            },
        )]),
        pin_order: vec![key],
        body: None,
    }
}

#[test]
fn invalid_transaction_rolls_back_and_history_round_trips() {
    let (mut document, sheet_id) = document_with_sheet();
    let net_id = NetId::new(uuid(10));
    document.logical_nets.insert(
        net_id,
        LogicalNet {
            id: net_id,
            name: Some("SIG".into()),
        },
    );
    let symbol = simple_symbol(11, Point::new(0, 0));
    let symbol_id = symbol.id;
    let free = node(12, NodeKind::Free, Point::new(80, 0));
    let pin = WireEndpoint {
        position: Point::new(0, 0),
        anchor: Anchor::Pin(PinAnchor {
            symbol_id,
            pin: PinKey::new("1"),
            legacy: None,
        }),
    };
    let wire = path(13, Some(net_id), vec![(14, pin, endpoint(&free))]);
    let sheet = document.sheets.get_mut(&sheet_id).unwrap();
    sheet.symbols.insert(symbol_id, symbol);
    sheet.nodes.insert(free.id, free);
    sheet.wire_paths.insert(wire.id, wire);
    assert!(document.validate().is_empty());

    let original = document.clone();
    let mut stack = CommandStack::default();
    let error = stack
        .execute(
            &mut document,
            Command::RemoveSymbol {
                sheet: sheet_id.clone(),
                symbol: symbol_id,
            },
        )
        .unwrap_err();
    assert!(matches!(error, CommandError::SymbolInUse(id) if id == symbol_id));
    assert_eq!(document, original);
    assert!(!stack.can_undo());

    stack
        .execute(
            &mut document,
            Command::MoveSymbol {
                sheet: sheet_id,
                symbol: symbol_id,
                to: Point::new(40, 0),
            },
        )
        .unwrap();
    let moved = document.clone();
    assert_ne!(moved, original);
    assert_eq!(
        ConnectivitySnapshot::build(&document)
            .pin_nets
            .get(&PinIdentity {
                symbol: symbol_id,
                key: PinKey::new("1"),
            }),
        Some(&net_id)
    );

    stack.undo(&mut document).unwrap();
    assert_eq!(document, original);
    stack.redo(&mut document).unwrap();
    assert_eq!(document, moved);
}

#[test]
fn command_sequence_is_fully_reversible() {
    let (mut document, _) = document_with_sheet();
    let net = NetId::new(uuid(20));
    document.logical_nets.insert(
        net,
        LogicalNet {
            id: net,
            name: None,
        },
    );
    let original = document.clone();
    let mut stack = CommandStack::default();
    for index in 0..32 {
        stack
            .execute(
                &mut document,
                Command::RenameNet {
                    net,
                    name: Some(format!("N{index}")),
                },
            )
            .unwrap();
    }
    let final_document = document.clone();
    for _ in 0..32 {
        stack.undo(&mut document).unwrap();
    }
    assert_eq!(document, original);
    for _ in 0..32 {
        stack.redo(&mut document).unwrap();
    }
    assert_eq!(document, final_document);
}

#[test]
fn visual_crossing_is_electrically_isolated() {
    let (mut document, sheet_id) = document_with_sheet();
    let left = node(30, NodeKind::Free, Point::new(-40, 0));
    let right = node(31, NodeKind::Free, Point::new(40, 0));
    let top = node(32, NodeKind::Free, Point::new(0, -40));
    let bottom = node(33, NodeKind::Free, Point::new(0, 40));
    let horizontal = path(34, None, vec![(35, endpoint(&left), endpoint(&right))]);
    let vertical = path(36, None, vec![(37, endpoint(&top), endpoint(&bottom))]);
    let sheet = document.sheets.get_mut(&sheet_id).unwrap();
    for item in [left, right, top, bottom] {
        sheet.nodes.insert(item.id, item);
    }
    sheet.wire_paths.insert(horizontal.id, horizontal);
    sheet.wire_paths.insert(vertical.id, vertical);

    let snapshot = ConnectivitySnapshot::build(&document);
    assert_eq!(snapshot.nets.len(), 2);
    assert_ne!(
        snapshot.edge_nets[&(sheet_id.clone(), WireEdgeId::new(uuid(35)))],
        snapshot.edge_nets[&(sheet_id, WireEdgeId::new(uuid(37)))]
    );
}

#[test]
fn explicit_t_junction_splits_and_connects_paths() {
    let (mut document, sheet_id) = document_with_sheet();
    let left = node(40, NodeKind::Free, Point::new(-80, 0));
    let right = node(41, NodeKind::Free, Point::new(80, 0));
    let branch = node(42, NodeKind::Free, Point::new(0, 80));
    let junction = node(43, NodeKind::Junction, Point::new(0, 0));
    let main = path(
        44,
        None,
        vec![
            (45, endpoint(&left), endpoint(&junction)),
            (46, endpoint(&junction), endpoint(&right)),
        ],
    );
    let branch_path = path(47, None, vec![(48, endpoint(&junction), endpoint(&branch))]);
    let sheet = document.sheets.get_mut(&sheet_id).unwrap();
    for item in [left, right, branch, junction] {
        sheet.nodes.insert(item.id, item);
    }
    sheet.wire_paths.insert(main.id, main);
    sheet.wire_paths.insert(branch_path.id, branch_path);

    let snapshot = ConnectivitySnapshot::build(&document);
    assert_eq!(snapshot.nets.len(), 1);
    assert_eq!(snapshot.nets.values().next().unwrap().edges.len(), 3);
}

#[test]
fn naming_sources_resolve_by_priority_and_report_conflicts() {
    let (mut document, sheet_id) = document_with_sheet();
    let start = node(90, NodeKind::Free, Point::new(0, 0));
    let end = node(91, NodeKind::Free, Point::new(80, 0));
    let wire = path(92, None, vec![(93, endpoint(&start), endpoint(&end))]);
    let sheet = document.sheets.get_mut(&sheet_id).unwrap();
    sheet.nodes.insert(start.id, start);
    sheet.nodes.insert(end.id, end);
    sheet.wire_paths.insert(wire.id, wire);
    for (id, name, kind) in [
        (94, "LOCAL", NetLabelKind::Local),
        (95, "HIER", NetLabelKind::Hierarchical),
        (96, "GLOBAL", NetLabelKind::Global),
    ] {
        let id = LabelId::new(uuid(id));
        sheet.labels.insert(
            id,
            NetLabel {
                kicad_global_scope: false,
                text_height_nm: None,
                shape: None,
                id,
                name: name.into(),
                kind,
                position: Point::new(0, 0),
                orientation: Orientation::Right,
            },
        );
    }
    let power_id = PowerPortId::new(uuid(97));
    sheet.power_ports.insert(
        power_id,
        PowerPort {
            id: power_id,
            name: "POWER".into(),
            position: Point::new(0, 0),
        },
    );

    let snapshot = ConnectivitySnapshot::build(&document);
    let net = snapshot.nets.values().next().unwrap();
    assert_eq!(net.name.as_deref(), Some("POWER"));
    assert_eq!(net.name_source, Some(NameSource::Power));
    assert!(snapshot.diagnostics.iter().any(|diagnostic| {
        matches!(
            diagnostic,
            ConnectivityDiagnostic::ConflictingNames { names, .. }
                if names.len() == 4
        )
    }));
}

#[test]
fn junction_inference_scales_across_large_parallel_sheets() {
    let (mut document, sheet_id) = document_with_sheet();
    let sheet = document.sheets.get_mut(&sheet_id).unwrap();
    for index in 0..2_000_u128 {
        let y = (index as i64) * 40;
        let left = node(10_000 + index * 4, NodeKind::Free, Point::new(0, y));
        let right = node(10_001 + index * 4, NodeKind::Free, Point::new(80, y));
        let wire = path(
            10_002 + index * 4,
            None,
            vec![(10_003 + index * 4, endpoint(&left), endpoint(&right))],
        );
        sheet.nodes.insert(left.id, left);
        sheet.nodes.insert(right.id, right);
        sheet.wire_paths.insert(wire.id, wire);
    }

    assert!(infer_junctions(&document, &sheet_id).is_empty());
}

#[test]
fn only_imported_local_label_joins_same_sheet_global_label() {
    let (mut document, root_id) = document_with_sheet();
    let other_id = SheetId::new("other");
    document.sheets.insert(
        other_id.clone(),
        Sheet::empty(other_id.clone(), "Other", "/other"),
    );
    document.sheet_order.push(other_id.clone());

    let local_symbol = simple_symbol(1_000, Point::new(0, 0));
    let global_symbol = simple_symbol(1_001, Point::new(120, 0));
    let root = document.sheets.get_mut(&root_id).unwrap();
    root.symbols.insert(local_symbol.id, local_symbol);
    root.symbols.insert(global_symbol.id, global_symbol);
    for (id, name, kind, shape, position) in [
        (
            1_100,
            "PDC_MISO",
            NetLabelKind::Local,
            None,
            Point::new(0, 0),
        ),
        (
            1_101,
            "PDC_MISO",
            NetLabelKind::Global,
            Some(GlobalLabelShape::Output),
            Point::new(120, 0),
        ),
    ] {
        let id = LabelId::new(uuid(id));
        root.labels.insert(
            id,
            NetLabel {
                kicad_global_scope: false,
                text_height_nm: None,
                shape,
                id,
                name: name.into(),
                kind,
                position,
                orientation: Orientation::Right,
            },
        );
    }

    let other_symbol = simple_symbol(1_002, Point::new(0, 0));
    let other = document.sheets.get_mut(&other_id).unwrap();
    other.symbols.insert(other_symbol.id, other_symbol);
    let other_label = LabelId::new(uuid(1_102));
    other.labels.insert(
        other_label,
        NetLabel {
            kicad_global_scope: false,
            text_height_nm: None,
            shape: None,
            id: other_label,
            name: "PDC_MISO".into(),
            kind: NetLabelKind::Local,
            position: Point::new(0, 0),
            orientation: Orientation::Right,
        },
    );

    let pin_net = |snapshot: &ConnectivitySnapshot, id: u128| {
        snapshot.pin_nets[&PinIdentity {
            symbol: SymbolId::new(uuid(id)),
            key: PinKey::new("1"),
        }]
    };
    let native_snapshot = ConnectivitySnapshot::build(&document);
    assert_ne!(
        pin_net(&native_snapshot, 1_000),
        pin_net(&native_snapshot, 1_001),
        "a native Local label must stay isolated from a same-named Global label"
    );

    let local_label = LabelId::new(uuid(1_100));
    document
        .sheets
        .get_mut(&root_id)
        .unwrap()
        .labels
        .get_mut(&local_label)
        .unwrap()
        .kicad_global_scope = true;

    let snapshot = ConnectivitySnapshot::build(&document);
    let local_net = pin_net(&snapshot, 1_000);
    let global_net = pin_net(&snapshot, 1_001);
    let other_net = pin_net(&snapshot, 1_002);
    assert_eq!(
        local_net, global_net,
        "an imported Local label joins a same-named Global label on its sheet"
    );
    let joined = &snapshot.nets[&local_net];
    assert_eq!(joined.name.as_deref(), Some("PDC_MISO"));
    assert_eq!(joined.name_source, Some(NameSource::Global));
    assert_eq!(joined.pins.len(), 2);
    assert!(
        !snapshot.diagnostics.iter().any(|diagnostic| matches!(
            diagnostic,
            ConnectivityDiagnostic::ConflictingNames { .. }
        )),
        "{:?}",
        snapshot.diagnostics
    );

    assert_ne!(
        other_net, local_net,
        "a same-named Local label on another sheet must stay isolated"
    );
    let isolated = &snapshot.nets[&other_net];
    assert_eq!(isolated.name.as_deref(), Some("PDC_MISO"));
    assert_eq!(isolated.name_source, Some(NameSource::Local));
    assert_eq!(isolated.pins.len(), 1);
    assert_eq!(
        document.sheets[&root_id].labels[&local_label].kind,
        NetLabelKind::Local
    );
    assert_eq!(
        document.sheets[&root_id].labels[&LabelId::new(uuid(1_101))].shape,
        Some(GlobalLabelShape::Output)
    );
    assert_eq!(
        document.sheets[&other_id].labels[&other_label].kind,
        NetLabelKind::Local
    );

    let foreign_global = document
        .sheets
        .get_mut(&other_id)
        .unwrap()
        .labels
        .get_mut(&other_label)
        .unwrap();
    foreign_global.kind = NetLabelKind::Global;
    let global_label = LabelId::new(uuid(1_101));
    let source = tokito_schematic::models::v2_from_core(&document)
        .unwrap()
        .document;
    for edit in ["rename", "detach", "remove"] {
        let mut editor =
            tokito_schematic::engine::editor::core_runtime::EditorCore::from_v2(&source).unwrap();
        let mut staged = editor.export_v2().unwrap();
        let index = staged
            .net_labels
            .iter()
            .position(|label| label.id == global_label.into_uuid())
            .unwrap();
        let mut replacement = staged.net_labels[index].clone();
        match edit {
            "rename" => staged.net_labels[index].name = "RENAMED".into(),
            "detach" => {
                staged.net_labels[index].position =
                    tokito_schematic::models::DocumentPoint { x: 500.0, y: 500.0 };
            }
            "remove" => {
                staged.net_labels.remove(index);
            }
            _ => unreachable!(),
        }
        editor.commit_v2(&staged).unwrap();
        assert!(
            !editor.document().sheets[&root_id].labels[&local_label].kicad_global_scope,
            "{edit}"
        );

        replacement.id = uuid(1_104);
        let mut staged = editor.export_v2().unwrap();
        staged.net_labels.push(replacement);
        editor.commit_v2(&staged).unwrap();
        assert_ne!(
            pin_net(editor.connectivity(), 1_000),
            pin_net(editor.connectivity(), 1_001),
            "{edit}"
        );
    }

    for edit in ["rename", "detach", "remove", "paste"] {
        let mut edited = document.clone();
        let root = edited.sheets.get_mut(&root_id).unwrap();
        match edit {
            "rename" => {
                root.labels.get_mut(&local_label).unwrap().name = "RENAMED".into();
                edited
                    .sheets
                    .get_mut(&other_id)
                    .unwrap()
                    .labels
                    .get_mut(&other_label)
                    .unwrap()
                    .name = "RENAMED".into();
            }
            "detach" => {
                root.labels.get_mut(&global_label).unwrap().position = Point::new(500, 500);
            }
            "remove" => {
                root.labels.remove(&global_label);
            }
            "paste" => {
                let mut pasted = root.labels[&local_label].clone();
                pasted.id = LabelId::new(uuid(1_103));
                pasted.position = Point::new(120, 0);
                root.labels.clear();
                root.labels.insert(pasted.id, pasted);
            }
            _ => unreachable!(),
        }
        let snapshot = ConnectivitySnapshot::build(&edited);
        let local_pin = if edit == "paste" { 1_001 } else { 1_000 };
        let local_net = pin_net(&snapshot, local_pin);
        assert_ne!(local_net, pin_net(&snapshot, 1_002), "{edit}");
        assert_eq!(
            snapshot.nets[&local_net].name_source,
            Some(NameSource::Local),
            "{edit}"
        );
    }
}

#[test]
fn local_labels_on_different_sheets_never_join_without_a_same_sheet_global() {
    let (mut document, root_id) = document_with_sheet();
    let other_id = SheetId::new("other");
    document.sheets.insert(
        other_id.clone(),
        Sheet::empty(other_id.clone(), "Other", "/other"),
    );
    document.sheet_order.push(other_id.clone());

    for (sheet_id, symbol_id, label_id) in [(&root_id, 1_200, 1_210), (&other_id, 1_201, 1_211)] {
        let symbol = simple_symbol(symbol_id, Point::new(0, 0));
        let sheet = document.sheets.get_mut(sheet_id).unwrap();
        sheet.symbols.insert(symbol.id, symbol);
        let id = LabelId::new(uuid(label_id));
        sheet.labels.insert(
            id,
            NetLabel {
                kicad_global_scope: false,
                text_height_nm: None,
                shape: None,
                id,
                name: "LOCAL_ONLY".into(),
                kind: NetLabelKind::Local,
                position: Point::new(0, 0),
                orientation: Orientation::Right,
            },
        );
    }

    let snapshot = ConnectivitySnapshot::build(&document);
    let net_of = |id: u128| {
        snapshot.pin_nets[&PinIdentity {
            symbol: SymbolId::new(uuid(id)),
            key: PinKey::new("1"),
        }]
    };
    let root_net = net_of(1_200);
    let other_net = net_of(1_201);
    assert_ne!(
        root_net, other_net,
        "Local labels are sheet-scoped without a same-sheet Global bridge"
    );
    assert_eq!(
        snapshot.nets[&root_net].name_source,
        Some(NameSource::Local)
    );
    assert_eq!(
        snapshot.nets[&other_net].name_source,
        Some(NameSource::Local)
    );
}

#[test]
fn isolated_pin_is_a_component_and_accepts_direct_names() {
    let (mut document, sheet_id) = document_with_sheet();
    let symbol = simple_symbol(98, Point::new(120, 80));
    let symbol_id = symbol.id;
    let label_id = LabelId::new(uuid(99));
    let sheet = document.sheets.get_mut(&sheet_id).unwrap();
    sheet.symbols.insert(symbol_id, symbol);
    sheet.labels.insert(
        label_id,
        NetLabel {
            kicad_global_scope: false,
            text_height_nm: None,
            shape: None,
            id: label_id,
            name: "DIRECT".into(),
            kind: NetLabelKind::Local,
            position: Point::new(120, 80),
            orientation: Orientation::Right,
        },
    );

    let snapshot = ConnectivitySnapshot::build(&document);
    let identity = PinIdentity {
        symbol: symbol_id,
        key: PinKey::new("1"),
    };
    let net_id = snapshot.pin_nets[&identity];
    assert_eq!(snapshot.nets[&net_id].name.as_deref(), Some("DIRECT"));
    assert_eq!(snapshot.nets[&net_id].pins, [identity].into());
}

#[test]
fn split_edge_command_changes_only_the_target_path() {
    let (mut document, sheet_id) = document_with_sheet();
    let left = node(50, NodeKind::Free, Point::new(0, 0));
    let right = node(51, NodeKind::Free, Point::new(80, 0));
    let other_a = node(52, NodeKind::Free, Point::new(0, 80));
    let other_b = node(53, NodeKind::Free, Point::new(80, 80));
    let target = path(54, None, vec![(55, endpoint(&left), endpoint(&right))]);
    let unrelated = path(56, None, vec![(57, endpoint(&other_a), endpoint(&other_b))]);
    let unrelated_before = unrelated.clone();
    let sheet = document.sheets.get_mut(&sheet_id).unwrap();
    for item in [left, right, other_a, other_b] {
        sheet.nodes.insert(item.id, item);
    }
    sheet.wire_paths.insert(target.id, target);
    sheet.wire_paths.insert(unrelated.id, unrelated);

    execute(
        &mut document,
        Command::SplitEdge {
            sheet: sheet_id.clone(),
            path: WirePathId::new(uuid(54)),
            edge: WireEdgeId::new(uuid(55)),
            at: Point::new(40, 0),
            junction: NodeId::new(uuid(58)),
            first_edge: WireEdgeId::new(uuid(59)),
            second_edge: WireEdgeId::new(uuid(60)),
        },
    )
    .unwrap();
    assert_eq!(
        document.sheets[&sheet_id].wire_paths[&WirePathId::new(uuid(56))],
        unrelated_before
    );
}

#[test]
fn router_is_deterministic_and_avoids_obstacles() {
    let mut index = SpatialIndex::new(40).unwrap();
    let obstacle = Rect::new(Point::new(60, -20), Point::new(100, 20));
    index.insert(ObstacleId(uuid(70)), obstacle).unwrap();
    let mut request = RouteRequest::new(
        RouteEndpoint::free(Point::new(0, 0)),
        RouteEndpoint::free(Point::new(160, 0)),
        Grid::new(40).unwrap(),
    );
    request.bend_mode = BendMode::Auto;
    let expected = route(request, &index).unwrap();
    for _ in 0..64 {
        assert_eq!(route(request, &index).unwrap(), expected);
    }
    assert!(expected.len() >= 4);
    for segment in expected.windows(2) {
        assert!(!Rect::new(segment[0], segment[1]).intersects(obstacle));
    }
}

#[test]
fn router_honors_pin_exits_and_spatial_queries() {
    let mut index = SpatialIndex::new(40).unwrap();
    index
        .insert(
            ObstacleId(uuid(80)),
            Rect::new(Point::new(80, 0), Point::new(120, 40)),
        )
        .unwrap();
    assert_eq!(
        index
            .query(Rect::new(Point::new(100, 20), Point::new(100, 20)))
            .unwrap()
            .len(),
        1
    );
    let request = RouteRequest::new(
        RouteEndpoint::pin(Point::new(0, 0), Orientation::Right),
        RouteEndpoint::pin(Point::new(200, 80), Orientation::Left),
        Grid::new(40).unwrap(),
    );
    let points = route(request, &index).unwrap();
    assert!(points[1].x > points[0].x);
    let last = points.len() - 1;
    assert!(points[last - 1].x < points[last].x);
}

#[test]
fn router_bend_modes_choose_stable_first_axis() {
    let index = SpatialIndex::new(40).unwrap();
    let mut request = RouteRequest::new(
        RouteEndpoint::free(Point::new(0, 0)),
        RouteEndpoint::free(Point::new(80, 80)),
        Grid::new(40).unwrap(),
    );
    request.bend_mode = BendMode::HorizontalFirst;
    let horizontal = route(request, &index).unwrap();
    request.bend_mode = BendMode::VerticalFirst;
    let vertical = route(request, &index).unwrap();
    assert_eq!(horizontal[1].y, 0);
    assert_eq!(vertical[1].x, 0);
}

#[test]
fn label_and_power_attach_to_wired_stacked_pins() {
    for (primary, alias) in [("GND", "GND"), ("GND", " gNd "), ("~", "~")] {
        for power in [false, true] {
            let (mut document, sheet_id) = document_with_sheet();
            let sheet = document.sheets.get_mut(&sheet_id).unwrap();
            let mut symbol = simple_symbol(301, Point::ORIGIN);
            let visible = PinKey::new("1");
            symbol.pins.get_mut(&visible).unwrap().name = primary.into();
            for number in ["8", "EP"] {
                let key = PinKey::new(number);
                let mut pin = symbol.pins[&visible].clone();
                pin.name = alias.into();
                pin.key = key.clone();
                pin.number = Some(number.into());
                pin.visible = false;
                symbol.pins.insert(key.clone(), pin);
                symbol.pin_order.push(key);
            }
            let far = node(302, NodeKind::Free, Point::new(100, 0));
            let wire = path(
                303,
                None,
                vec![(
                    304,
                    WireEndpoint {
                        position: Point::ORIGIN,
                        anchor: Anchor::Pin(PinAnchor {
                            symbol_id: symbol.id,
                            pin: visible,
                            legacy: None,
                        }),
                    },
                    endpoint(&far),
                )],
            );
            sheet.nodes.insert(far.id, far);
            sheet.wire_paths.insert(wire.id, wire);
            sheet.symbols.insert(symbol.id, symbol);
            if power {
                let id = PowerPortId::new(uuid(305));
                sheet.power_ports.insert(
                    id,
                    PowerPort {
                        id,
                        name: "GND".into(),
                        position: Point::ORIGIN,
                    },
                );
            } else {
                let id = LabelId::new(uuid(305));
                sheet.labels.insert(
                    id,
                    NetLabel {
                        id,
                        name: "GND".into(),
                        position: Point::ORIGIN,
                        orientation: Orientation::Right,
                        kind: NetLabelKind::Local,
                        kicad_global_scope: false,
                        text_height_nm: None,
                        shape: None,
                    },
                );
            }
            let snapshot = ConnectivitySnapshot::build(&document);
            let net = snapshot
                .nets
                .values()
                .find(|net| net.name.as_deref() == Some("GND"))
                .unwrap();
            assert_eq!(net.pins.len(), 3);
            assert_eq!(net.edges.len(), 1);
        }
    }
}

#[test]
fn hierarchy_binds_direct_symbol_pins_with_and_without_wires() {
    for stacked in [false, true] {
        let (mut document, parent_id) = document_with_sheet();
        let child_id = SheetId::new("child");
        let mut child = Sheet::empty(child_id.clone(), "Child", "/child");
        let port = HierarchicalPortId::new(uuid(310));
        child.hierarchical_ports.insert(
            port,
            HierarchicalPort {
                id: port,
                name: "SIG".into(),
                direction: PortDirection::Input,
                position: Point::ORIGIN,
                orientation: Orientation::Left,
            },
        );
        let mut parent_symbol = simple_symbol(311, Point::ORIGIN);
        let mut child_symbol = simple_symbol(312, Point::ORIGIN);
        if stacked {
            for symbol in [&mut parent_symbol, &mut child_symbol] {
                let primary = symbol.pins.get_mut(&PinKey::new("1")).unwrap();
                primary.name = "SIG".into();
                let mut copy = primary.clone();
                copy.key = PinKey::new("2");
                copy.number = Some("2".into());
                symbol.pin_order.push(copy.key.clone());
                symbol.pins.insert(copy.key.clone(), copy);
            }
        }
        let parent_symbol_id = parent_symbol.id;
        let child_symbol_id = child_symbol.id;
        child.symbols.insert(child_symbol_id, child_symbol);
        document.sheets.insert(child_id.clone(), child);
        document.sheet_order.push(child_id.clone());

        let parent = document.sheets.get_mut(&parent_id).unwrap();
        parent.symbols.insert(parent_symbol_id, parent_symbol);
        let instance = SheetSymbolId::new(uuid(313));
        let pin = SheetPinId::new(uuid(314));
        parent.sheet_symbols.insert(
            instance,
            SheetSymbol {
                id: instance,
                child: child_id,
                position: Point::ORIGIN,
                body: Rect::new(Point::ORIGIN, Point::new(40, 40)),
                pins: BTreeMap::from([(
                    pin,
                    SheetPin {
                        id: pin,
                        name: "SIG".into(),
                        direction: PortDirection::Input,
                        side: SheetPinSide::Left,
                        offset: Point::ORIGIN,
                    },
                )]),
                pin_order: vec![pin],
            },
        );

        for with_wire in [false, true] {
            if with_wire {
                let parent = document.sheets.get_mut(&parent_id).unwrap();
                let far = node(315, NodeKind::Free, Point::new(-100, 0));
                let start = WireEndpoint {
                    position: Point::ORIGIN,
                    anchor: Anchor::Pin(PinAnchor {
                        symbol_id: parent_symbol_id,
                        pin: PinKey::new("1"),
                        legacy: None,
                    }),
                };
                let wire = path(316, None, vec![(317, start, endpoint(&far))]);
                parent.nodes.insert(far.id, far);
                parent.wire_paths.insert(wire.id, wire);
            }
            let snapshot = ConnectivitySnapshot::build(&document);
            let net = snapshot.port_nets[&port];
            assert_eq!(snapshot.sheet_pin_nets[&(instance, pin)], net);
            assert_eq!(snapshot.nets[&net].pins.len(), if stacked { 4 } else { 2 });
            assert_eq!(snapshot.nets[&net].edges.len(), usize::from(with_wire));
        }
    }
}
