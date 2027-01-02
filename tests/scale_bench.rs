use std::collections::BTreeMap;
use std::time::Instant;

use tokito_schematic::core::*;
use uuid::Uuid;

fn id(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

fn build_hierarchy_chain(sheet_count: usize) -> CoreDocument {
    let mut doc = CoreDocument::empty();
    let mut next_id = 1_u128;
    let mut alloc = || {
        let v = next_id;
        next_id += 1;
        id(v)
    };

    for i in 0..sheet_count {
        let sid = SheetId::new(format!("s{i:04}"));
        let mut sheet = Sheet::empty(sid.clone(), format!("Sheet {i}"), format!("/s{i:04}"));

        // Child port (except root)
        if i > 0 {
            let port_id = HierarchicalPortId::new(alloc());
            sheet.hierarchical_ports.insert(
                port_id,
                HierarchicalPort {
                    id: port_id,
                    name: "SIG".into(),
                    direction: PortDirection::Bidirectional,
                    position: Point::new(0, 0),
                    orientation: Orientation::Left,
                },
            );
            let free_id = NodeId::new(alloc());
            sheet.nodes.insert(
                free_id,
                TopologyNode {
                    id: free_id,
                    kind: NodeKind::Free,
                    position: Point::new(40, 0),
                },
            );
            let edge_id = WireEdgeId::new(alloc());
            let path_id = WirePathId::new(alloc());
            sheet.wire_paths.insert(
                path_id,
                WirePath {
                    id: path_id,
                    logical_net: None,
                    edges: BTreeMap::from([(
                        edge_id,
                        WireEdge {
                            id: edge_id,
                            start: WireEndpoint {
                                position: Point::new(0, 0),
                                anchor: Anchor::Port(port_id),
                            },
                            end: WireEndpoint {
                                position: Point::new(40, 0),
                                anchor: Anchor::Free(free_id),
                            },
                        },
                    )]),
                    edge_order: vec![edge_id],
                },
            );
        }

        // Parent sheet symbol pointing to i + 1
        if i + 1 < sheet_count {
            let ss_id = SheetSymbolId::new(alloc());
            let sp_id = SheetPinId::new(alloc());
            let child_id = SheetId::new(format!("s{:04}", i + 1));
            sheet.sheet_symbols.insert(
                ss_id,
                SheetSymbol {
                    id: ss_id,
                    child: child_id,
                    position: Point::new(200, 0),
                    body: Rect::new(Point::new(0, 0), Point::new(80, 80)),
                    pins: BTreeMap::from([(
                        sp_id,
                        SheetPin {
                            id: sp_id,
                            name: "SIG".into(),
                            direction: PortDirection::Bidirectional,
                            side: SheetPinSide::Left,
                            offset: Point::new(0, 40),
                        },
                    )]),
                    pin_order: vec![sp_id],
                },
            );
            let free_id = NodeId::new(alloc());
            sheet.nodes.insert(
                free_id,
                TopologyNode {
                    id: free_id,
                    kind: NodeKind::Free,
                    position: Point::new(160, 40),
                },
            );
            let edge_id = WireEdgeId::new(alloc());
            let path_id = WirePathId::new(alloc());
            sheet.wire_paths.insert(
                path_id,
                WirePath {
                    id: path_id,
                    logical_net: None,
                    edges: BTreeMap::from([(
                        edge_id,
                        WireEdge {
                            id: edge_id,
                            start: WireEndpoint {
                                position: Point::new(160, 40),
                                anchor: Anchor::Free(free_id),
                            },
                            end: WireEndpoint {
                                position: Point::new(200, 40),
                                anchor: Anchor::SheetPin(SheetPinAnchor {
                                    sheet_symbol: ss_id,
                                    pin: sp_id,
                                }),
                            },
                        },
                    )]),
                    edge_order: vec![edge_id],
                },
            );
        }

        doc.sheets.insert(sid.clone(), sheet);
        doc.sheet_order.push(sid);
    }
    doc
}

fn build_move_symbols_doc(
    symbol_count: usize,
    wire_count: usize,
) -> (CoreDocument, Vec<(SymbolId, Point)>) {
    let mut doc = CoreDocument::empty();
    let sid = SheetId::new("root");
    let mut sheet = Sheet::empty(sid.clone(), "Root", "/");
    let mut next_id = 1_u128;
    let mut alloc = || {
        let v = next_id;
        next_id += 1;
        id(v)
    };
    let mut moves = Vec::with_capacity(symbol_count);
    for i in 0..symbol_count {
        let sym_id = SymbolId::new(alloc());
        let key = PinKey::new("1");
        let pos = Point::new((i as i64) * 80, 0);
        sheet.symbols.insert(
            sym_id,
            SymbolInstance {
                id: sym_id,
                part_id: None,
                library_id: None,
                reference: format!("U{i}"),
                value: None,
                position: pos,
                rotation: Rotation::R0,
                mirror: Mirror::None,
                fields: BTreeMap::new(),
                footprint_ref: None,
                pins: BTreeMap::from([(
                    key.clone(),
                    Pin {
                        key: key.clone(),
                        number: Some("1".into()),
                        name: "P".into(),
                        electrical_type: ElectricalPinType::Passive,
                        offset: Point::ORIGIN,
                        orientation: Orientation::Right,
                        visible: true,
                    },
                )]),
                pin_order: vec![key],
                body: None,
            },
        );
        moves.push((sym_id, Point::new(pos.x + 40, pos.y + 40)));
    }
    for i in 0..wire_count {
        let y = ((i as i64) + 10) * 40;
        let a = NodeId::new(alloc());
        let b = NodeId::new(alloc());
        sheet.nodes.insert(
            a,
            TopologyNode {
                id: a,
                kind: NodeKind::Free,
                position: Point::new(0, y),
            },
        );
        sheet.nodes.insert(
            b,
            TopologyNode {
                id: b,
                kind: NodeKind::Free,
                position: Point::new(80, y),
            },
        );
        let e = WireEdgeId::new(alloc());
        let p = WirePathId::new(alloc());
        sheet.wire_paths.insert(
            p,
            WirePath {
                id: p,
                logical_net: None,
                edges: BTreeMap::from([(
                    e,
                    WireEdge {
                        id: e,
                        start: WireEndpoint {
                            position: Point::new(0, y),
                            anchor: Anchor::Free(a),
                        },
                        end: WireEndpoint {
                            position: Point::new(80, y),
                            anchor: Anchor::Free(b),
                        },
                    },
                )]),
                edge_order: vec![e],
            },
        );
    }
    doc.sheets.insert(sid.clone(), sheet);
    doc.sheet_order.push(sid);
    (doc, moves)
}

#[test]
#[ignore]
fn bench_quadratic_baseline() {
    // 1. Hierarchy sheets: validate + connectivity (1x=128, 4x=512, 10x=1280)
    for sheets in [128_usize, 512, 1280] {
        let doc = build_hierarchy_chain(sheets);
        let t0 = Instant::now();
        let errs = doc.validate();
        let val_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(errs.is_empty());

        let t1 = Instant::now();
        let snap = ConnectivitySnapshot::build(&doc);
        let conn_ms = t1.elapsed().as_secs_f64() * 1000.0;
        assert!(!snap.nets.is_empty());
        eprintln!(
            "hierarchy_chain sheets={sheets} validate_ms={val_ms:.2} connectivity_ms={conn_ms:.2}"
        );
    }

    // 2. minimum_spanning_hops (256, 1024, 2560)
    for n in [256_usize, 1024, 2560] {
        let pts: Vec<Point> = (0..n)
            .map(|i| Point::new(((i * 37) % 1000) as i64 * 40, ((i * 73) % 1000) as i64 * 40))
            .collect();
        let t0 = Instant::now();
        let hops = minimum_spanning_hops(&pts);
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(hops.len(), n - 1);
        eprintln!("minimum_spanning_hops n={n} ms={ms:.2}");
    }

    // 3. MoveSymbols (128, 512, 1280 moved symbols on 4000-wire sheet)
    for moved in [128_usize, 512, 1280] {
        let (mut doc, moves) = build_move_symbols_doc(moved, 4000);
        let t0 = Instant::now();
        execute(&mut doc, Command::MoveSymbols(moves)).unwrap();
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        eprintln!("move_symbols moved={moved} wires=4000 ms={ms:.2}");
    }

    // 4. Batch PutWirePath (256, 1024, 2560 paths)
    for count in [256_usize, 1024, 2560] {
        let mut doc = CoreDocument::empty();
        let sid = SheetId::new("root");
        doc.sheets
            .insert(sid.clone(), Sheet::empty(sid.clone(), "Root", "/"));
        doc.sheet_order.push(sid.clone());
        let mut cmds = Vec::with_capacity(count);
        for i in 0..count {
            let base = (i as u128 + 1) * 10;
            let a = NodeId::new(id(base));
            let b = NodeId::new(id(base + 1));
            let e = WireEdgeId::new(id(base + 2));
            let p = WirePathId::new(id(base + 3));
            let y = (i as i64) * 40;
            cmds.push(Command::PutWirePath {
                sheet: sid.clone(),
                path: WirePath {
                    id: p,
                    logical_net: None,
                    edges: BTreeMap::from([(
                        e,
                        WireEdge {
                            id: e,
                            start: WireEndpoint {
                                position: Point::new(0, y),
                                anchor: Anchor::Free(a),
                            },
                            end: WireEndpoint {
                                position: Point::new(80, y),
                                anchor: Anchor::Free(b),
                            },
                        },
                    )]),
                    edge_order: vec![e],
                },
            });
        }
        let t0 = Instant::now();
        execute(&mut doc, Command::Batch(cmds)).unwrap();
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        eprintln!("batch_put_wire_path count={count} ms={ms:.2}");
    }

    // 5. Batch RemoveJunction (256, 1024, 2560 junctions on 2000-wire sheet)
    for count in [256_usize, 1024, 2560] {
        let (mut doc, _) = build_move_symbols_doc(0, 2000);
        let sid = SheetId::new("root");
        let sheet = doc.sheets.get_mut(&sid).unwrap();
        let mut cmds = Vec::with_capacity(count);
        for i in 0..count {
            let jid = NodeId::new(id(1_000_000 + i as u128));
            sheet.nodes.insert(
                jid,
                TopologyNode {
                    id: jid,
                    kind: NodeKind::Junction,
                    position: Point::new(-40, (i as i64) * 40),
                },
            );
            cmds.push(Command::RemoveJunction {
                sheet: sid.clone(),
                junction: jid,
            });
        }
        let t0 = Instant::now();
        execute(&mut doc, Command::Batch(cmds)).unwrap();
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        eprintln!("batch_remove_junction count={count} wires=2000 ms={ms:.2}");
    }

    // 6. Bus group parse + contains_member (256, 1024, 2560)
    for count in [256_usize, 1024, 2560] {
        let members: Vec<String> = (0..count).map(|i| format!("SIG{i:04}")).collect();
        let raw = format!("GRP{{{}}}", members.join(" "));
        let t0 = Instant::now();
        let bus = BusName::parse(&raw).unwrap();
        let parse_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let t1 = Instant::now();
        let mut hits = 0;
        for i in 0..count {
            if bus.contains_member(&format!("GRP.SIG{i:04}")) {
                hits += 1;
            }
        }
        let lookup_ms = t1.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(hits, count);
        eprintln!("bus_group members={count} parse_ms={parse_ms:.2} lookup_ms={lookup_ms:.2}");
    }

    // 7. validate_bus_entries (256, 1024, 2560 bus edges & entries)
    for count in [256_usize, 1024, 2560] {
        let mut doc = CoreDocument::empty();
        let sid = SheetId::new("root");
        let mut sheet = Sheet::empty(sid.clone(), "Root", "/");
        let bus_id = BusPathId::new(id(1));
        let mut edges = BTreeMap::new();
        let mut edge_order = Vec::with_capacity(count);
        for i in 0..count {
            let eid = BusEdgeId::new(id(100 + i as u128));
            let x0 = (i as i64) * 40;
            edges.insert(
                eid,
                BusEdge {
                    id: eid,
                    start: Point::new(x0, 0),
                    end: Point::new(x0 + 40, 0),
                },
            );
            edge_order.push(eid);
        }
        sheet.bus_paths.insert(
            bus_id,
            BusPath {
                id: bus_id,
                name: BusName::parse("D[0..4095]").unwrap(),
                edges,
                edge_order,
            },
        );
        for i in 0..count {
            let rid = BusEntryId::new(id(100_000 + i as u128));
            let x = (i as i64) * 40 + 20;
            sheet.bus_entries.insert(
                rid,
                BusEntry {
                    id: rid,
                    bus: bus_id,
                    member: format!("D{i}"),
                    bus_point: Point::new(x, 0),
                    wire_point: Point::new(x, 40),
                },
            );
        }
        doc.sheets.insert(sid.clone(), sheet);
        doc.sheet_order.push(sid);
        let t0 = Instant::now();
        let errs = doc.validate();
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(errs.is_empty());
        eprintln!("validate_bus_entries count={count} ms={ms:.2}");
    }

    // 8. migrate_legacy_hierarchical_labels (128, 512, 1280 ports on 2000-wire child)
    for count in [128_usize, 512, 1280] {
        let mut doc = CoreDocument::empty();
        let parent_id = SheetId::new("root");
        let child_id = SheetId::new("child");
        let mut parent = Sheet::empty(parent_id.clone(), "Root", "/");
        let mut child = Sheet::empty(child_id.clone(), "Child", "/child");
        let mut next_id = 1_u128;
        let mut alloc = || {
            let v = next_id;
            next_id += 1;
            id(v)
        };
        for i in 0..count {
            let pl = LabelId::new(alloc());
            parent.labels.insert(
                pl,
                NetLabel {
                    kicad_global_scope: false,
                    text_height_nm: None,
                    shape: None,
                    id: pl,
                    name: format!("child/N{i}"),
                    kind: NetLabelKind::Hierarchical,
                    position: Point::new(0, (i as i64) * 40),
                    orientation: Orientation::Right,
                },
            );
            let cl = LabelId::new(alloc());
            child.labels.insert(
                cl,
                NetLabel {
                    kicad_global_scope: false,
                    text_height_nm: None,
                    shape: None,
                    id: cl,
                    name: format!("N{i}"),
                    kind: NetLabelKind::Hierarchical,
                    position: Point::new(0, (i as i64) * 40),
                    orientation: Orientation::Left,
                },
            );
        }
        for i in 0..2000_usize {
            let y = (i as i64) * 40;
            let a = NodeId::new(alloc());
            let b = NodeId::new(alloc());
            child.nodes.insert(
                a,
                TopologyNode {
                    id: a,
                    kind: NodeKind::Free,
                    position: Point::new(0, y),
                },
            );
            child.nodes.insert(
                b,
                TopologyNode {
                    id: b,
                    kind: NodeKind::Free,
                    position: Point::new(80, y),
                },
            );
            let e = WireEdgeId::new(alloc());
            let p = WirePathId::new(alloc());
            child.wire_paths.insert(
                p,
                WirePath {
                    id: p,
                    logical_net: None,
                    edges: BTreeMap::from([(
                        e,
                        WireEdge {
                            id: e,
                            start: WireEndpoint {
                                position: Point::new(0, y),
                                anchor: Anchor::Free(a),
                            },
                            end: WireEndpoint {
                                position: Point::new(80, y),
                                anchor: Anchor::Free(b),
                            },
                        },
                    )]),
                    edge_order: vec![e],
                },
            );
        }
        doc.sheets.insert(parent_id.clone(), parent);
        doc.sheets.insert(child_id.clone(), child);
        doc.sheet_order = vec![parent_id, child_id];
        let t0 = Instant::now();
        let report = migrate_legacy_hierarchical_labels(&mut doc);
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(report.created_ports.len(), count);
        eprintln!("migrate_legacy_hier ports={count} wires=2000 ms={ms:.2}");
    }
}

#[test]
#[ignore]
fn bench_1x_4x_10x_past_old_limits() {
    // A. Sheets: 1x (128), 4x (512), 10x (1,280) — full open/validate/connectivity/edit/undo/save.
    for (label, sheets) in [("1x", 128_usize), ("4x", 512), ("10x", 1280)] {
        let mut doc = build_hierarchy_chain(sheets);
        let t_save = Instant::now();
        let bytes = serde_json::to_vec(&doc).unwrap();
        let save_ms = t_save.elapsed().as_secs_f64() * 1000.0;

        let t_open = Instant::now();
        let opened: CoreDocument = serde_json::from_slice(&bytes).unwrap();
        let open_ms = t_open.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(opened.sheets.len(), sheets);

        let t_val = Instant::now();
        assert!(doc
            .check_resource_limits(ResourceLimits::PRODUCTION)
            .is_ok());
        assert!(doc.validate().is_empty());
        let val_ms = t_val.elapsed().as_secs_f64() * 1000.0;

        let t_conn = Instant::now();
        let snap = ConnectivitySnapshot::build(&doc);
        let conn_ms = t_conn.elapsed().as_secs_f64() * 1000.0;
        assert!(!snap.nets.is_empty());

        let net_id = NetId::new(id(99_000_000));
        let mut stack = CommandStack::default();
        let t_edit = Instant::now();
        stack
            .execute(
                &mut doc,
                Command::PutLogicalNet(LogicalNet {
                    id: net_id,
                    name: Some("TOP".into()),
                }),
            )
            .unwrap();
        let edit_ms = t_edit.elapsed().as_secs_f64() * 1000.0;

        let t_undo = Instant::now();
        stack.undo(&mut doc).unwrap();
        let undo_ms = t_undo.elapsed().as_secs_f64() * 1000.0;

        eprintln!(
            "scale_sheets {label} sheets={sheets} open_ms={open_ms:.2} validate_ms={val_ms:.2} connectivity_ms={conn_ms:.2} edit_ms={edit_ms:.2} undo_ms={undo_ms:.2} save_ms={save_ms:.2} json_kb={}",
            bytes.len() / 1024
        );
    }

    // B. Symbols: 1x (100k), 4x (400k), 10x (1M) — check_resource_limits, validate, connectivity.
    for (label, sym_count) in [("1x", 100_000_usize), ("4x", 400_000), ("10x", 1_000_000)] {
        let mut doc = CoreDocument::empty();
        let sid = SheetId::new("root");
        let mut sheet = Sheet::empty(sid.clone(), "Root", "/");
        for i in 0..sym_count {
            let sym_id = SymbolId::new(id(i as u128 + 1));
            let key = PinKey::new("1");
            sheet.symbols.insert(
                sym_id,
                SymbolInstance {
                    id: sym_id,
                    part_id: None,
                    library_id: None,
                    reference: format!("U{i}"),
                    value: None,
                    position: Point::new((i as i64 % 1000) * 80, (i as i64 / 1000) * 80),
                    rotation: Rotation::R0,
                    mirror: Mirror::None,
                    fields: BTreeMap::new(),
                    footprint_ref: None,
                    pins: BTreeMap::from([(
                        key.clone(),
                        Pin {
                            key: key.clone(),
                            number: Some("1".into()),
                            name: "P".into(),
                            electrical_type: ElectricalPinType::Passive,
                            offset: Point::ORIGIN,
                            orientation: Orientation::Right,
                            visible: true,
                        },
                    )]),
                    pin_order: vec![key],
                    body: None,
                },
            );
        }
        doc.sheets.insert(sid.clone(), sheet);
        doc.sheet_order.push(sid);

        let t_lim = Instant::now();
        assert!(doc
            .check_resource_limits(ResourceLimits::PRODUCTION)
            .is_ok());
        let lim_ms = t_lim.elapsed().as_secs_f64() * 1000.0;

        let t_val = Instant::now();
        assert!(doc.validate().is_empty());
        let val_ms = t_val.elapsed().as_secs_f64() * 1000.0;

        let t_conn = Instant::now();
        let snap = ConnectivitySnapshot::build(&doc);
        let conn_ms = t_conn.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(snap.nets.len(), sym_count);

        eprintln!(
            "scale_symbols {label} symbols={sym_count} limits_ms={lim_ms:.3} validate_ms={val_ms:.2} connectivity_ms={conn_ms:.2}"
        );
    }

    // C. Bus vector span: 1x (4,096), 4x (16,384), 10x (40,960), and 1,000,001 (D[0..1000000]).
    for (label, hi) in [
        ("1x", 4_095_u32),
        ("4x", 16_383),
        ("10x", 40_959),
        ("1M", 1_000_000),
    ] {
        let raw = format!("D[0..{hi}]");
        let t_parse = Instant::now();
        let bus = BusName::parse(&raw).unwrap();
        let parse_us = t_parse.elapsed().as_secs_f64() * 1_000_000.0;

        let mid = format!("D{}", hi / 2);
        let t_lookup = Instant::now();
        assert!(bus.contains_member(&mid));
        assert_eq!(
            bus.member_net((hi / 2) as usize).as_deref(),
            Some(mid.as_str())
        );
        let lookup_us = t_lookup.elapsed().as_secs_f64() * 1_000_000.0;

        eprintln!(
            "scale_bus {label} span={} parse_us={parse_us:.1} contains_and_nth_us={lookup_us:.1}",
            bus.member_count()
        );
    }

    // D. Undo steps: 1x (256), 4x (1,024), 10x (2,560) on CommandStack::default().
    for (label, steps) in [("1x", 256_usize), ("4x", 1024), ("10x", 2560)] {
        let mut doc = CoreDocument::empty();
        let sid = SheetId::new("root");
        doc.sheets
            .insert(sid.clone(), Sheet::empty(sid.clone(), "Root", "/"));
        doc.sheet_order.push(sid);
        let net_id = NetId::new(id(1));
        doc.logical_nets.insert(
            net_id,
            LogicalNet {
                id: net_id,
                name: None,
            },
        );
        let original = doc.clone();

        let mut stack = CommandStack::default();
        let t_exec = Instant::now();
        for s in 0..steps {
            stack
                .execute(
                    &mut doc,
                    Command::RenameNet {
                        net: net_id,
                        name: Some(format!("N{s}")),
                    },
                )
                .unwrap();
        }
        let exec_ms = t_exec.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(stack.undo_len(), steps);

        let t_undo = Instant::now();
        for _ in 0..steps {
            stack.undo(&mut doc).unwrap();
        }
        let undo_ms = t_undo.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(doc, original);

        let t_redo = Instant::now();
        for _ in 0..steps {
            stack.redo(&mut doc).unwrap();
        }
        let redo_ms = t_redo.elapsed().as_secs_f64() * 1000.0;

        eprintln!(
            "scale_undo {label} steps={steps} exec_ms={exec_ms:.2} undo_ms={undo_ms:.2} redo_ms={redo_ms:.2}"
        );
    }
}
