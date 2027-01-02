use std::collections::{BTreeMap, BTreeSet};

use tokito_schematic::core::*;
use uuid::Uuid;

fn id(seed: u128) -> Uuid {
    Uuid::from_u128(seed)
}

fn empty_doc() -> (CoreDocument, SheetId) {
    let sid = SheetId::new("root");
    let mut doc = CoreDocument::empty();
    doc.sheets
        .insert(sid.clone(), Sheet::empty(sid.clone(), "Root", "/"));
    doc.sheet_order.push(sid.clone());
    (doc, sid)
}

fn one_pin_symbol(seed: u128, pos: Point) -> SymbolInstance {
    let sym_id = SymbolId::new(id(seed));
    let key = PinKey::new("1");
    SymbolInstance {
        id: sym_id,
        part_id: None,
        library_id: Some("Test:Sym".into()),
        reference: format!("U{seed}"),
        value: Some("10k".into()),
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
                name: "P1".into(),
                electrical_type: ElectricalPinType::Passive,
                offset: Point::ORIGIN,
                orientation: Orientation::Right,
                visible: true,
            },
        )]),
        pin_order: vec![key],
        body: Some(Rect::new(Point::new(-20, -20), Point::new(20, 20))),
    }
}

// ---------------------------------------------------------------------------
// 1. ResourceLimits removal + LEGACY_BOUNDED preservation
// ---------------------------------------------------------------------------

#[test]
fn legacy_bounded_preserves_exact_historical_values_and_production_is_unlimited() {
    assert_eq!(ResourceLimits::PRODUCTION, ResourceLimits::UNLIMITED);
    assert!(ResourceLimits::PRODUCTION.is_unlimited());
    assert!(!ResourceLimits::LEGACY_BOUNDED.is_unlimited());

    let legacy = ResourceLimits::LEGACY_BOUNDED;
    assert_eq!(legacy.max_sheets, 128);
    assert_eq!(legacy.max_symbols, 100_000);
    assert_eq!(legacy.max_nodes, 500_000);
    assert_eq!(legacy.max_wire_paths, 500_000);
    assert_eq!(legacy.max_wire_edges, 1_000_000);
    assert_eq!(legacy.max_other_items, 500_000);
    assert_eq!(legacy.max_string_bytes, 64 * 1024 * 1024);
    assert_eq!(legacy.max_embedded_symbol_bytes, 64 * 1024 * 1024);
    assert_eq!(legacy.max_bus_vector_span, 4096);
}

#[test]
fn production_limits_accept_documents_past_old_sheet_embedded_and_string_caps() {
    let (mut doc, root_id) = empty_doc();
    for i in 1..=130 {
        let sid = SheetId::new(format!("sheet-{i:03}"));
        doc.sheets.insert(
            sid.clone(),
            Sheet::empty(sid.clone(), format!("Sheet {i}"), format!("/s{i}")),
        );
        doc.sheet_order.push(sid);
    }
    // 131 sheets exceeds the old 128-sheet cap.
    assert!(doc
        .check_resource_limits(ResourceLimits::PRODUCTION)
        .is_ok());
    assert!(matches!(
        doc.check_resource_limits(ResourceLimits::LEGACY_BOUNDED),
        Err(ResourceLimitError::ItemCount {
            kind: "sheet",
            actual: 131,
            limit: 128
        })
    ));

    // >64 MiB embedded symbol data exceeds the old embedded cap.
    let (mut big_embedded, _) = empty_doc();
    big_embedded
        .embedded_symbols
        .insert("Big:Sym".into(), "A".repeat(65 * 1024 * 1024));
    assert!(big_embedded
        .check_resource_limits(ResourceLimits::PRODUCTION)
        .is_ok());
    assert!(matches!(
        big_embedded.check_resource_limits(ResourceLimits::LEGACY_BOUNDED),
        Err(ResourceLimitError::EmbeddedSymbolBytes { limit }) if limit == 64 * 1024 * 1024
    ));

    // >64 MiB string data exceeds the old string cap.
    let (mut big_text, text_root) = empty_doc();
    let tid = TextId::new(id(900));
    big_text
        .sheets
        .get_mut(&text_root)
        .unwrap()
        .text_items
        .insert(
            tid,
            TextItem {
                id: tid,
                text: "T".repeat(65 * 1024 * 1024),
                position: Point::ORIGIN,
                rotation: Rotation::R0,
                layout: None,
            },
        );
    assert!(big_text
        .check_resource_limits(ResourceLimits::PRODUCTION)
        .is_ok());
    assert!(matches!(
        big_text.check_resource_limits(ResourceLimits::LEGACY_BOUNDED),
        Err(ResourceLimitError::StringBytes { limit }) if limit == 64 * 1024 * 1024
    ));

    // Editing, validating, checking connectivity, and round-tripping the 131-sheet
    // document all succeed under production defaults.
    let sym = one_pin_symbol(42, Point::new(40, 40));
    let mut stack = CommandStack::default();
    stack
        .execute(
            &mut doc,
            Command::PlaceSymbol {
                sheet: root_id,
                symbol: sym,
            },
        )
        .expect("place symbol on >128-sheet doc");
    assert!(doc.validate().is_empty());
    let snap = ConnectivitySnapshot::build(&doc);
    assert_eq!(snap.nets.len(), 1);
    let json = serde_json::to_vec(&doc).expect("save");
    let loaded: CoreDocument = serde_json::from_slice(&json).expect("load");
    assert_eq!(loaded, doc);
    stack.undo(&mut doc).expect("undo");
    assert!(doc.sheets[&SheetId::new("root")].symbols.is_empty());
}

// ---------------------------------------------------------------------------
// 2. Bus range cap removal + lazy member expansion
// ---------------------------------------------------------------------------

#[test]
fn wide_bus_vector_opens_connects_edits_saves_and_undoes_without_expanding() {
    let wide = BusName::parse("D[0..1000000]").expect("1M+ vector bus parses");
    assert_eq!(wide, BusName::parse("D[1000000..0]").unwrap());
    assert_eq!(wide.member_count(), 1_000_001);
    assert_eq!(wide.vector_span(), Some(1_000_001));
    assert_eq!(wide.to_string(), "D[0..1000000]");

    // Lazy iteration & indexed access without allocating 1,000,001 strings.
    assert_eq!(wide.member_net(0).as_deref(), Some("D0"));
    assert_eq!(wide.member_net(500_000).as_deref(), Some("D500000"));
    assert_eq!(wide.member_net(1_000_000).as_deref(), Some("D1000000"));
    assert_eq!(wide.member_net(1_000_001), None);
    let tail: Vec<String> = wide.member_nets_iter().skip(999_998).collect();
    assert_eq!(tail, vec!["D999998", "D999999", "D1000000"]);
    let rev_head: Vec<String> = wide.member_nets_iter().rev().take(3).collect();
    assert_eq!(rev_head, vec!["D1000000", "D999999", "D999998"]);

    // Full document lifecycle with a D[0..1000000] bus and tapped member D500000.
    let (mut doc, sid) = empty_doc();
    let bus_id = BusPathId::new(id(10));
    let bus_edge_id = BusEdgeId::new(id(11));
    let entry_ok_id = BusEntryId::new(id(12));
    let entry_bad_id = BusEntryId::new(id(13));
    let node_id = NodeId::new(id(14));
    let wire_edge_id = WireEdgeId::new(id(15));
    let wire_path_id = WirePathId::new(id(16));
    let label_id = LabelId::new(id(17));
    let node_b_id = NodeId::new(id(18));
    let node_c_id = NodeId::new(id(19));
    let wire2_edge_id = WireEdgeId::new(id(20));
    let wire2_path_id = WirePathId::new(id(21));

    let mut stack = CommandStack::default();
    stack
        .execute(
            &mut doc,
            Command::Batch(vec![
                Command::PutBusPath {
                    sheet: sid.clone(),
                    bus_path: Box::new(BusPath {
                        id: bus_id,
                        name: wide.clone(),
                        edges: BTreeMap::from([(
                            bus_edge_id,
                            BusEdge {
                                id: bus_edge_id,
                                start: Point::new(0, 0),
                                end: Point::new(400, 0),
                            },
                        )]),
                        edge_order: vec![bus_edge_id],
                    }),
                },
                Command::AddBusEntry {
                    sheet: sid.clone(),
                    entry: Box::new(BusEntry {
                        id: entry_ok_id,
                        bus: bus_id,
                        member: "D500000".into(),
                        bus_point: Point::new(80, 0),
                        wire_point: Point::new(80, 40),
                    }),
                },
                Command::AddBusEntry {
                    sheet: sid.clone(),
                    entry: Box::new(BusEntry {
                        id: entry_bad_id,
                        bus: bus_id,
                        member: "D1000001".into(),
                        bus_point: Point::new(160, 0),
                        wire_point: Point::new(160, 40),
                    }),
                },
                Command::PutWirePath {
                    sheet: sid.clone(),
                    path: WirePath {
                        id: wire_path_id,
                        logical_net: None,
                        edges: BTreeMap::from([(
                            wire_edge_id,
                            WireEdge {
                                id: wire_edge_id,
                                start: WireEndpoint {
                                    position: Point::new(80, 40),
                                    anchor: Anchor::BusEntry(entry_ok_id),
                                },
                                end: WireEndpoint {
                                    position: Point::new(80, 120),
                                    anchor: Anchor::Free(node_id),
                                },
                            },
                        )]),
                        edge_order: vec![wire_edge_id],
                    },
                },
                Command::PutWirePath {
                    sheet: sid.clone(),
                    path: WirePath {
                        id: wire2_path_id,
                        logical_net: None,
                        edges: BTreeMap::from([(
                            wire2_edge_id,
                            WireEdge {
                                id: wire2_edge_id,
                                start: WireEndpoint {
                                    position: Point::new(240, 120),
                                    anchor: Anchor::Free(node_b_id),
                                },
                                end: WireEndpoint {
                                    position: Point::new(280, 120),
                                    anchor: Anchor::Free(node_c_id),
                                },
                            },
                        )]),
                        edge_order: vec![wire2_edge_id],
                    },
                },
            ]),
        )
        .expect("commit wide bus transaction");
    doc.sheets.get_mut(&sid).unwrap().labels.insert(
        label_id,
        NetLabel {
            kicad_global_scope: false,
            text_height_nm: None,
            shape: None,
            id: label_id,
            name: "D500000".into(),
            kind: NetLabelKind::Local,
            position: Point::new(240, 120),
            orientation: Orientation::Right,
        },
    );

    assert!(doc.validate().is_empty());
    let snap = ConnectivitySnapshot::build(&doc);
    let net_from_ripper = snap.edge_nets[&(sid.clone(), wire_edge_id)];
    let net_from_label = snap.edge_nets[&(sid.clone(), wire2_edge_id)];
    assert_eq!(net_from_ripper, net_from_label, "ripper unifies with label");
    assert_eq!(snap.nets[&net_from_ripper].name.as_deref(), Some("D500000"));
    assert!(snap.diagnostics.iter().any(|d| matches!(
        d,
        ConnectivityDiagnostic::BusEntryMemberNotInBus { entry, member, .. }
            if *entry == entry_bad_id && member == "D1000001"
    )));

    let json = serde_json::to_vec(&doc).expect("serialize wide bus doc");
    let decoded: CoreDocument = serde_json::from_slice(&json).expect("deserialize wide bus doc");
    assert_eq!(decoded, doc);

    // RenameBus accepts another >4096 vector range too.
    stack
        .execute(
            &mut doc,
            Command::RenameBus {
                sheet: sid.clone(),
                bus_path: bus_id,
                name: "ADDR[0..2000000]".into(),
            },
        )
        .expect("rename to wider range");
    stack.undo(&mut doc).expect("undo rename");
    assert_eq!(doc.sheets[&sid].bus_paths[&bus_id].name, wide);
}

// ---------------------------------------------------------------------------
// 3. HistoryLimits removal (step count & transaction cost)
// ---------------------------------------------------------------------------

#[test]
fn history_production_keeps_past_256_steps_and_never_refuses_large_transactions() {
    let (mut doc, _) = empty_doc();
    let net_id = NetId::new(id(500));
    doc.logical_nets.insert(
        net_id,
        LogicalNet {
            id: net_id,
            name: Some("INIT".into()),
        },
    );
    let original = doc.clone();

    let mut stack = CommandStack::default();
    assert_eq!(HistoryLimits::PRODUCTION, HistoryLimits::UNLIMITED);
    assert_eq!(HistoryLimits::LEGACY_BOUNDED.max_entries, 256);
    assert_eq!(HistoryLimits::LEGACY_BOUNDED.max_bytes, 256 * 1024 * 1024);

    // 300 steps > old 256-step limit, all retained and reversible.
    for step in 0..300 {
        stack
            .execute(
                &mut doc,
                Command::RenameNet {
                    net: net_id,
                    name: Some(format!("STEP_{step}")),
                },
            )
            .expect("step accepted");
    }
    assert_eq!(stack.undo_len(), 300);
    let after_300 = doc.clone();
    for _ in 0..300 {
        stack.undo(&mut doc).expect("undo");
    }
    assert_eq!(doc, original);
    for _ in 0..300 {
        stack.redo(&mut doc).expect("redo");
    }
    assert_eq!(doc, after_300);

    // A single transaction whose before + after estimate exceeds the old
    // 256 MiB HistoryLimits::LEGACY_BOUNDED.max_bytes is accepted by PRODUCTION
    // and rejected by LEGACY_BOUNDED.
    // `estimated_size_bytes()` applies a 2x container multiplier, so a 66 MiB
    // embedded symbol produces ~132 MiB per snapshot (~264 MiB per transaction).
    let (mut heavy, _) = empty_doc();
    heavy.logical_nets.insert(
        net_id,
        LogicalNet {
            id: net_id,
            name: Some("A".into()),
        },
    );
    heavy
        .embedded_symbols
        .insert("Huge:Lib".into(), "Z".repeat(66 * 1024 * 1024));
    assert!(
        heavy.estimated_size_bytes() * 2 > HistoryLimits::LEGACY_BOUNDED.max_bytes,
        "fixture must exceed legacy 256 MiB transaction budget"
    );

    let mut bounded = CommandStack::with_limits(HistoryLimits::LEGACY_BOUNDED);
    assert!(matches!(
        bounded.execute(
            &mut heavy,
            Command::RenameNet {
                net: net_id,
                name: Some("B".into()),
            }
        ),
        Err(CommandError::HistoryLimit { limit_bytes, .. })
            if limit_bytes == HistoryLimits::LEGACY_BOUNDED.max_bytes
    ));

    let mut prod = CommandStack::default();
    prod.execute(
        &mut heavy,
        Command::RenameNet {
            net: net_id,
            name: Some("B".into()),
        },
    )
    .expect("production stack refuses no transaction for history cost");
    assert_eq!(heavy.logical_nets[&net_id].name.as_deref(), Some("B"));
    prod.undo(&mut heavy).expect("undo heavy transaction");
    assert_eq!(heavy.logical_nets[&net_id].name.as_deref(), Some("A"));
}

// ---------------------------------------------------------------------------
// 4. Saved format byte-identity inside old limits + validation preserved
// ---------------------------------------------------------------------------

#[test]
fn saved_json_format_stays_byte_identical_for_documents_inside_old_limits() {
    let (mut doc, sid) = empty_doc();
    let net_id = NetId::new(id(1));
    doc.logical_nets.insert(
        net_id,
        LogicalNet {
            id: net_id,
            name: Some("DATA0".into()),
        },
    );
    let bus_id = BusPathId::new(id(2));
    let bus_edge_id = BusEdgeId::new(id(3));
    let sheet = doc.sheets.get_mut(&sid).unwrap();
    sheet.bus_paths.insert(
        bus_id,
        BusPath {
            id: bus_id,
            name: BusName::parse("DATA[3..0]").unwrap(),
            edges: BTreeMap::from([(
                bus_edge_id,
                BusEdge {
                    id: bus_edge_id,
                    start: Point::new(0, 0),
                    end: Point::new(80, 0),
                },
            )]),
            edge_order: vec![bus_edge_id],
        },
    );
    let json = serde_json::to_string(&doc).expect("serialize");
    let expected = concat!(
        r#"{"sheets":{"root":{"id":"root","name":"Root","path":"/","#,
        r#""page_size":{"width":9354.0,"height":6614.0},"grid":{"spacing":40},"#,
        r#""title_block":{},"symbols":{},"nodes":{},"wire_paths":{},"labels":{},"#,
        r#""power_ports":{},"no_connects":{},"text_items":{},"buses":{},"markers":{},"#,
        r#""sheet_symbols":{},"hierarchical_ports":{},"#,
        r#""bus_paths":{"00000000-0000-0000-0000-000000000002":{"#,
        r#""id":"00000000-0000-0000-0000-000000000002","name":"DATA[0..3]","#,
        r#""edges":{"00000000-0000-0000-0000-000000000003":{"#,
        r#""id":"00000000-0000-0000-0000-000000000003","#,
        r#""start":{"x":0,"y":0},"end":{"x":80,"y":0}}},"#,
        r#""edge_order":["00000000-0000-0000-0000-000000000003"]}},"#,
        r#""bus_entries":{}}},"sheet_order":["root"],"#,
        r#""logical_nets":{"00000000-0000-0000-0000-000000000001":{"#,
        r#""id":"00000000-0000-0000-0000-000000000001","name":"DATA0"}},"#,
        r#""embedded_symbols":{}}"#
    );
    assert_eq!(json, expected);
}

// ---------------------------------------------------------------------------
// 5. Differential tests against reference (pre-optimization) algorithms
// ---------------------------------------------------------------------------

fn reference_naive_mst(points: &[Point]) -> Vec<(usize, usize)> {
    let count = points.len();
    if count < 2 {
        return Vec::new();
    }
    let mut in_tree = vec![false; count];
    let mut hops = Vec::with_capacity(count - 1);
    in_tree[0] = true;
    for _ in 1..count {
        let mut best: Option<(u64, usize, usize)> = None;
        for i in 0..count {
            if !in_tree[i] {
                continue;
            }
            for j in 0..count {
                if in_tree[j] {
                    continue;
                }
                let distance = points[i]
                    .x
                    .abs_diff(points[j].x)
                    .saturating_add(points[i].y.abs_diff(points[j].y));
                let candidate = (distance, i.min(j), i.max(j));
                if best.is_none_or(|current| candidate < current) {
                    best = Some(candidate);
                }
            }
        }
        let Some((_, from, to)) = best else { break };
        let outside = if in_tree[from] { to } else { from };
        in_tree[outside] = true;
        hops.push((from, to));
    }
    hops
}

#[test]
fn differential_minimum_spanning_hops_matches_reference_prim() {
    let mut state = 0x51a7_9b12_34cd_ef01_u64;
    let mut next_u64 = || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        state
    };

    // Edge cases: empty, single, duplicates, grid ties, negative coords.
    let fixed_cases = vec![
        vec![],
        vec![Point::new(0, 0)],
        vec![Point::new(0, 0), Point::new(0, 0), Point::new(0, 0)],
        vec![
            Point::new(0, 0),
            Point::new(10, 0),
            Point::new(0, 10),
            Point::new(10, 10),
        ],
        vec![
            Point::new(-40, -40),
            Point::new(0, -40),
            Point::new(40, -40),
            Point::new(-40, 0),
            Point::new(0, 0),
            Point::new(40, 0),
        ],
    ];
    for pts in fixed_cases {
        assert_eq!(minimum_spanning_hops(&pts), reference_naive_mst(&pts));
    }

    for case in 0..48_usize {
        let len = (case % 32) + 2;
        let modulus = if case % 3 == 0 { 4 } else { 100 };
        let pts: Vec<Point> = (0..len)
            .map(|_| {
                let x = ((next_u64() % modulus) as i64 - (modulus as i64 / 2)) * 40;
                let y = ((next_u64() % modulus) as i64 - (modulus as i64 / 2)) * 40;
                Point::new(x, y)
            })
            .collect();
        assert_eq!(
            minimum_spanning_hops(&pts),
            reference_naive_mst(&pts),
            "mismatch on seed case {case}"
        );
    }
}

fn reference_cycle_sheets(doc: &CoreDocument) -> Vec<SheetId> {
    let mut adjacency: BTreeMap<&SheetId, BTreeSet<&SheetId>> = BTreeMap::new();
    for (sheet_id, sheet) in &doc.sheets {
        let children = adjacency.entry(sheet_id).or_default();
        for sheet_symbol in sheet.sheet_symbols.values() {
            if &sheet_symbol.child != sheet_id && doc.sheets.contains_key(&sheet_symbol.child) {
                children.insert(&sheet_symbol.child);
            }
        }
    }
    let mut result = Vec::new();
    for start in doc.sheets.keys() {
        let mut stack: Vec<&SheetId> = adjacency
            .get(start)
            .into_iter()
            .flatten()
            .copied()
            .collect();
        let mut seen: BTreeSet<&SheetId> = BTreeSet::new();
        let mut on_cycle = false;
        while let Some(node) = stack.pop() {
            if node == start {
                on_cycle = true;
                break;
            }
            if !seen.insert(node) {
                continue;
            }
            if let Some(next) = adjacency.get(node) {
                stack.extend(next.iter().copied());
            }
        }
        if on_cycle {
            result.push(start.clone());
        }
    }
    result
}

#[test]
fn differential_cycle_detection_matches_per_vertex_dfs() {
    let mut state = 0xfeed_face_cafe_babe_u64;
    let mut next_u64 = || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        state
    };

    for graph_seed in 0..40_usize {
        let n = (graph_seed % 14) + 2;
        let mut doc = CoreDocument::empty();
        let mut next_uuid = 1_u128;
        for i in 0..n {
            let sid = SheetId::new(format!("s{i:02}"));
            doc.sheets
                .insert(sid.clone(), Sheet::empty(sid.clone(), format!("S{i}"), "/"));
            doc.sheet_order.push(sid);
        }
        for i in 0..n {
            let sid = SheetId::new(format!("s{i:02}"));
            let out_edges = (next_u64() % 3) as usize;
            for _ in 0..out_edges {
                let target = (next_u64() as usize) % n;
                let ss_id = SheetSymbolId::new(id(next_uuid));
                next_uuid += 1;
                doc.sheets.get_mut(&sid).unwrap().sheet_symbols.insert(
                    ss_id,
                    SheetSymbol {
                        id: ss_id,
                        child: SheetId::new(format!("s{target:02}")),
                        position: Point::ORIGIN,
                        body: Rect::new(Point::ORIGIN, Point::new(40, 40)),
                        pins: BTreeMap::new(),
                        pin_order: Vec::new(),
                    },
                );
            }
        }

        let actual: Vec<SheetId> = doc
            .validate()
            .into_iter()
            .filter_map(|err| match err {
                ValidationError::SheetInstantiationCycle { sheet } => Some(sheet),
                _ => None,
            })
            .collect();
        let expected = reference_cycle_sheets(&doc);
        assert_eq!(actual, expected, "cycle mismatch on graph {graph_seed}");
    }
}

#[test]
fn differential_bus_entry_validation_matches_linear_edge_contains() {
    let (mut doc, sid) = empty_doc();
    let bus_id = BusPathId::new(id(1));
    let mut edges = BTreeMap::new();
    let mut edge_order = Vec::new();
    // Build a 24-edge L-zig-zag bus (> threshold 8) with horizontal & vertical legs.
    let mut cur = Point::new(0, 0);
    for i in 0..24_u128 {
        let next = if i % 2 == 0 {
            Point::new(cur.x + 80, cur.y)
        } else {
            Point::new(cur.x, cur.y + 80)
        };
        let eid = BusEdgeId::new(id(100 + i));
        edges.insert(
            eid,
            BusEdge {
                id: eid,
                start: cur,
                end: next,
            },
        );
        edge_order.push(eid);
        cur = next;
    }
    let bus = BusPath {
        id: bus_id,
        name: BusName::parse("D[0..10000]").unwrap(),
        edges,
        edge_order,
    };
    let sheet = doc.sheets.get_mut(&sid).unwrap();
    sheet.bus_paths.insert(bus_id, bus.clone());

    let mut expected_bad = Vec::new();
    let mut entry_seed = 10_000_u128;
    for y in (-40..=400).step_by(40) {
        for x in (-40..=400).step_by(40) {
            let pt = Point::new(x, y);
            let eid = BusEntryId::new(id(entry_seed));
            entry_seed += 1;
            if !bus.edge_contains(pt) {
                expected_bad.push(eid);
            }
            sheet.bus_entries.insert(
                eid,
                BusEntry {
                    id: eid,
                    bus: bus_id,
                    member: "D0".into(),
                    bus_point: pt,
                    wire_point: Point::new(x, y + 40),
                },
            );
        }
    }

    let actual_bad: Vec<BusEntryId> = doc
        .validate()
        .into_iter()
        .filter_map(|err| match err {
            ValidationError::BusEntryNotOnBus { entry, .. } => Some(entry),
            _ => None,
        })
        .collect();
    assert_eq!(actual_bad, expected_bad);
}

#[test]
fn differential_batch_commands_and_move_symbols_match_sequential_execution() {
    let (mut doc_batch, sid) = empty_doc();
    let sym_a = one_pin_symbol(10, Point::new(0, 0));
    let sym_b = one_pin_symbol(20, Point::new(160, 0));
    let sym_c = one_pin_symbol(30, Point::new(0, 160));
    let sheet = doc_batch.sheets.get_mut(&sid).unwrap();
    sheet.symbols.insert(sym_a.id, sym_a.clone());
    sheet.symbols.insert(sym_b.id, sym_b.clone());
    sheet.symbols.insert(sym_c.id, sym_c.clone());
    let j_stale = NodeId::new(id(40));
    sheet.nodes.insert(
        j_stale,
        TopologyNode {
            id: j_stale,
            kind: NodeKind::Junction,
            position: Point::new(400, 400),
        },
    );

    let mut doc_seq = doc_batch.clone();

    let p1 = WirePathId::new(id(50));
    let e1 = WireEdgeId::new(id(51));
    let p2 = WirePathId::new(id(60));
    let e2 = WireEdgeId::new(id(61));
    let f_end = NodeId::new(id(62));
    let j_new = NodeId::new(id(70));
    let e1a = WireEdgeId::new(id(71));
    let e1b = WireEdgeId::new(id(72));

    let commands = vec![
        Command::PutWirePath {
            sheet: sid.clone(),
            path: WirePath {
                id: p1,
                logical_net: None,
                edges: BTreeMap::from([(
                    e1,
                    WireEdge {
                        id: e1,
                        start: WireEndpoint {
                            position: Point::new(0, 0),
                            anchor: Anchor::Pin(PinAnchor {
                                symbol_id: sym_a.id,
                                pin: PinKey::new("1"),
                                legacy: None,
                            }),
                        },
                        end: WireEndpoint {
                            position: Point::new(160, 0),
                            anchor: Anchor::Pin(PinAnchor {
                                symbol_id: sym_b.id,
                                pin: PinKey::new("1"),
                                legacy: None,
                            }),
                        },
                    },
                )]),
                edge_order: vec![e1],
            },
        },
        Command::PutWirePath {
            sheet: sid.clone(),
            path: WirePath {
                id: p2,
                logical_net: None,
                edges: BTreeMap::from([(
                    e2,
                    WireEdge {
                        id: e2,
                        start: WireEndpoint {
                            position: Point::new(0, 160),
                            anchor: Anchor::Pin(PinAnchor {
                                symbol_id: sym_c.id,
                                pin: PinKey::new("1"),
                                legacy: None,
                            }),
                        },
                        end: WireEndpoint {
                            position: Point::new(120, 160),
                            anchor: Anchor::Free(f_end),
                        },
                    },
                )]),
                edge_order: vec![e2],
            },
        },
        Command::RemoveJunction {
            sheet: sid.clone(),
            junction: j_stale,
        },
        Command::SplitEdge {
            sheet: sid.clone(),
            path: p1,
            edge: e1,
            at: Point::new(80, 0),
            junction: j_new,
            first_edge: e1a,
            second_edge: e1b,
        },
        Command::MoveSymbols(vec![
            (sym_a.id, Point::new(40, 40)),
            (sym_b.id, Point::new(200, 40)),
            (sym_c.id, Point::new(0, 200)),
        ]),
    ];

    execute(&mut doc_batch, Command::Batch(commands.clone())).expect("batch succeeds");
    for cmd in commands {
        execute(&mut doc_seq, cmd).expect("sequential succeeds");
    }
    assert_eq!(doc_batch, doc_seq);
    assert_eq!(
        ConnectivitySnapshot::build(&doc_batch),
        ConnectivitySnapshot::build(&doc_seq)
    );
}

// ---------------------------------------------------------------------------
// 6. Review finding regression tests (PR #17 findings 1-5)
// ---------------------------------------------------------------------------

fn bent_path(
    path_seed: u128,
    edge_seed: u128,
    bend_id: u128,
    bend: Point,
    ends: (u128, u128),
    off: i64,
) -> WirePath {
    let ep = |n: u128, pt: Point| WireEndpoint {
        position: pt,
        anchor: Anchor::Free(NodeId::new(id(n))),
    };
    let a = WireEdge {
        id: WireEdgeId::new(id(edge_seed)),
        start: ep(ends.0, Point::new(bend.x - off, bend.y)),
        end: ep(bend_id, bend),
    };
    let b = WireEdge {
        id: WireEdgeId::new(id(edge_seed + 1)),
        start: ep(bend_id, bend),
        end: ep(ends.1, Point::new(bend.x, bend.y + off)),
    };
    WirePath {
        id: WirePathId::new(id(path_seed)),
        logical_net: None,
        edge_order: vec![a.id, b.id],
        edges: BTreeMap::from([(a.id, a), (b.id, b)]),
    }
}

#[test]
fn finding1_batch_remove_then_put_reusing_free_bend_at_new_position() {
    for second_path_id in [2_u128, 1_u128] {
        let (mut doc, sid) = empty_doc();
        let mut stack = CommandStack::default();
        stack
            .execute(
                &mut doc,
                Command::PutWirePath {
                    sheet: sid.clone(),
                    path: bent_path(1, 10, 500, Point::new(100, 100), (501, 502), 40),
                },
            )
            .expect("initial wire");
        let batch = Command::Batch(vec![
            Command::RemoveWirePath {
                sheet: sid.clone(),
                path: WirePathId::new(id(1)),
            },
            Command::PutWirePath {
                sheet: sid.clone(),
                path: bent_path(
                    second_path_id,
                    20,
                    500,
                    Point::new(200, 300),
                    (503, 504),
                    40,
                ),
            },
        ]);
        stack
            .execute(&mut doc, batch)
            .expect("remove then put reusing freed bend node must succeed");
        assert_eq!(
            doc.sheets[&sid].nodes[&NodeId::new(id(500))].position,
            Point::new(200, 300)
        );
    }
}

#[test]
fn finding1_batch_two_puts_moving_free_node_without_remove_is_refused() {
    let (mut doc, sid) = empty_doc();
    let before = doc.clone();
    let batch = Command::Batch(vec![
        Command::PutWirePath {
            sheet: sid.clone(),
            path: bent_path(1, 10, 500, Point::new(100, 100), (501, 502), 40),
        },
        Command::PutWirePath {
            sheet: sid.clone(),
            path: bent_path(1, 20, 500, Point::new(200, 300), (503, 504), 40),
        },
    ]);
    let err = execute(&mut doc, batch)
        .expect_err("overwriting path with moved Free node without remove must fail");
    assert!(
        matches!(
            err,
            CommandError::Validation(ref errors)
                if errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::AnchorPositionMismatch { .. }))
        ),
        "expected AnchorPositionMismatch, got {err:?}"
    );
    assert_eq!(doc, before);
}

#[test]
fn finding2_batch_split_edge_counts_shared_edge_ids_across_paths() {
    let (mut doc, sid) = empty_doc();
    let before = doc.clone();
    let shared_edge = WireEdgeId::new(id(900));
    let p1 = WirePathId::new(id(1));
    let p2 = WirePathId::new(id(2));

    let make_horiz = |path_id: WirePathId, y: i64, n0: u128, n1: u128| WirePath {
        id: path_id,
        logical_net: None,
        edge_order: vec![shared_edge],
        edges: BTreeMap::from([(
            shared_edge,
            WireEdge {
                id: shared_edge,
                start: WireEndpoint {
                    position: Point::new(0, y),
                    anchor: Anchor::Free(NodeId::new(id(n0))),
                },
                end: WireEndpoint {
                    position: Point::new(160, y),
                    anchor: Anchor::Free(NodeId::new(id(n1))),
                },
            },
        )]),
    };

    let e1 = WireEdgeId::new(id(901));
    let e2 = WireEdgeId::new(id(902));
    let e3 = WireEdgeId::new(id(903));

    let batch = Command::Batch(vec![
        Command::PutWirePath {
            sheet: sid.clone(),
            path: make_horiz(p1, 0, 10, 11),
        },
        Command::PutWirePath {
            sheet: sid.clone(),
            path: make_horiz(p2, 80, 12, 13),
        },
        Command::SplitEdge {
            sheet: sid.clone(),
            path: p1,
            edge: shared_edge,
            at: Point::new(80, 0),
            junction: NodeId::new(id(50)),
            first_edge: e1,
            second_edge: e2,
        },
        // `shared_edge` still exists in `p2`, so reusing it here must be refused.
        Command::SplitEdge {
            sheet: sid.clone(),
            path: p1,
            edge: e1,
            at: Point::new(40, 0),
            junction: NodeId::new(id(51)),
            first_edge: shared_edge,
            second_edge: e3,
        },
        Command::RemoveWirePath {
            sheet: sid.clone(),
            path: p2,
        },
    ]);

    let err = execute(&mut doc, batch)
        .expect_err("reusing edge id still present on another path must be refused");
    assert_eq!(err, CommandError::DuplicateEdgeId);
    assert_eq!(doc, before);
}

#[test]
fn finding3_bus_group_contains_member_for_unsorted_members() {
    let unsorted = BusName::Group {
        base: "G".into(),
        members: vec!["Z".into(), "A".into()],
    };
    assert!(unsorted.contains_member("G.Z"));
    assert!(unsorted.contains_member("G.A"));
    assert!(!unsorted.contains_member("G.M"));
    assert!(!unsorted.contains_member("H.Z"));

    let larger = BusName::Group {
        base: "BUS".into(),
        members: vec![
            "M".into(),
            "A".into(),
            "Z".into(),
            "B".into(),
            "Y".into(),
            "C".into(),
        ],
    };
    for m in ["M", "A", "Z", "B", "Y", "C"] {
        assert!(larger.contains_member(&format!("BUS.{m}")));
    }
    assert!(!larger.contains_member("BUS.MISSING"));
}

#[test]
fn finding4_connectivity_duplicate_sheet_symbol_id_keeps_first_instance() {
    let mut doc = CoreDocument::empty();
    let sheet_a = SheetId::new("a");
    let sheet_b = SheetId::new("b");
    let child_1 = SheetId::new("child1");
    let child_2 = SheetId::new("child2");
    for (sid, name, path) in [
        (&sheet_a, "A", "/a"),
        (&sheet_b, "B", "/b"),
        (&child_1, "C1", "/c1"),
        (&child_2, "C2", "/c2"),
    ] {
        doc.sheets
            .insert(sid.clone(), Sheet::empty(sid.clone(), name, path));
        doc.sheet_order.push(sid.clone());
    }

    let dup_ss = SheetSymbolId::new(id(777));
    let pin_a = SheetPinId::new(id(778));
    let pin_b = SheetPinId::new(id(779));
    let port_c2 = HierarchicalPortId::new(id(780));

    doc.sheets.get_mut(&sheet_a).unwrap().sheet_symbols.insert(
        dup_ss,
        SheetSymbol {
            id: dup_ss,
            child: child_1.clone(),
            position: Point::ORIGIN,
            body: Rect::new(Point::ORIGIN, Point::new(80, 80)),
            pins: BTreeMap::from([(
                pin_a,
                SheetPin {
                    id: pin_a,
                    name: "SIG_A".into(),
                    direction: PortDirection::Bidirectional,
                    side: SheetPinSide::Left,
                    offset: Point::new(0, 40),
                },
            )]),
            pin_order: vec![pin_a],
        },
    );

    doc.sheets.get_mut(&sheet_b).unwrap().sheet_symbols.insert(
        dup_ss,
        SheetSymbol {
            id: dup_ss,
            child: child_2.clone(),
            position: Point::ORIGIN,
            body: Rect::new(Point::ORIGIN, Point::new(80, 80)),
            pins: BTreeMap::from([(
                pin_b,
                SheetPin {
                    id: pin_b,
                    name: "SIG_B".into(),
                    direction: PortDirection::Bidirectional,
                    side: SheetPinSide::Left,
                    offset: Point::new(0, 40),
                },
            )]),
            pin_order: vec![pin_b],
        },
    );

    doc.sheets
        .get_mut(&child_2)
        .unwrap()
        .hierarchical_ports
        .insert(
            port_c2,
            HierarchicalPort {
                id: port_c2,
                name: "SIG_B".into(),
                direction: PortDirection::Bidirectional,
                position: Point::ORIGIN,
                orientation: Orientation::Left,
            },
        );

    // Base `document.sheet_symbol(dup_ss)` always resolves to sheet "a"'s
    // instance (pin "SIG_A"), so both children are checked against "SIG_A".
    let snap = ConnectivitySnapshot::build(&doc);
    assert!(
        snap.diagnostics
            .contains(&ConnectivityDiagnostic::UnboundSheetPin {
                sheet_symbol: dup_ss,
                pin: pin_a,
                child: child_2.clone(),
                name: "SIG_A".into(),
            }),
        "expected child2 to bind against first instance's pin SIG_A, got {:?}",
        snap.diagnostics
    );
    assert!(
        snap.diagnostics
            .contains(&ConnectivityDiagnostic::UnboundHierarchicalPort {
                child: child_2,
                port: port_c2,
                sheet_symbol: dup_ss,
                name: "SIG_B".into(),
            }),
        "expected child2's SIG_B port to be unbound against first instance, got {:?}",
        snap.diagnostics
    );
}

#[test]
fn finding5_migration_competing_prefixed_labels_non_quadratic_and_exact() {
    // Parents `z/aN` and `z/z/aN` both compete for child sheet `z`'s labels
    // named `z/aN`. With two child labels per `z/aN` (low & high LabelId),
    // `aN` must claim the lower LabelId and `z/aN` must claim the higher one,
    // without triggering an O(N^2) fallback scan over `child.labels`.
    const N: usize = 2_000;
    let mut doc = CoreDocument::empty();
    let parent_id = SheetId::new("root");
    let child_id = SheetId::new("z");
    let mut parent = Sheet::empty(parent_id.clone(), "Root", "/");
    let mut child = Sheet::empty(child_id.clone(), "Z", "/z");

    let mut next_id = 1_u128;
    let mut alloc = || {
        let v = next_id;
        next_id += 1;
        id(v)
    };

    let mut expected_low = BTreeMap::new();
    let mut expected_high = BTreeMap::new();

    for i in 0..N {
        let p1 = LabelId::new(alloc());
        parent.labels.insert(
            p1,
            NetLabel {
                kicad_global_scope: false,
                text_height_nm: None,
                shape: None,
                id: p1,
                name: format!("z/a{i:04}"),
                kind: NetLabelKind::Hierarchical,
                position: Point::new(0, (i as i64) * 40),
                orientation: Orientation::Right,
            },
        );
        let p2 = LabelId::new(alloc());
        parent.labels.insert(
            p2,
            NetLabel {
                kicad_global_scope: false,
                text_height_nm: None,
                shape: None,
                id: p2,
                name: format!("z/z/a{i:04}"),
                kind: NetLabelKind::Hierarchical,
                position: Point::new(40, (i as i64) * 40),
                orientation: Orientation::Right,
            },
        );

        let low = LabelId::new(alloc());
        let high = LabelId::new(alloc());
        assert!(low < high);
        child.labels.insert(
            low,
            NetLabel {
                kicad_global_scope: false,
                text_height_nm: None,
                shape: None,
                id: low,
                name: format!("z/a{i:04}"),
                kind: NetLabelKind::Hierarchical,
                position: Point::new(0, (i as i64) * 40),
                orientation: Orientation::Left,
            },
        );
        child.labels.insert(
            high,
            NetLabel {
                kicad_global_scope: false,
                text_height_nm: None,
                shape: None,
                id: high,
                name: format!("z/a{i:04}"),
                kind: NetLabelKind::Hierarchical,
                position: Point::new(80, (i as i64) * 40),
                orientation: Orientation::Left,
            },
        );
        expected_low.insert(format!("a{i:04}"), low);
        expected_high.insert(format!("z/a{i:04}"), high);
    }

    doc.sheets.insert(parent_id.clone(), parent);
    doc.sheets.insert(child_id.clone(), child);
    doc.sheet_order = vec![parent_id, child_id.clone()];

    let started = std::time::Instant::now();
    let report = migrate_legacy_hierarchical_labels(&mut doc);
    let elapsed = started.elapsed();

    assert_eq!(report.created_ports.len(), 2 * N);
    assert!(doc.sheets[&child_id].labels.is_empty());
    for created in &report.created_ports {
        if let Some(&low) = expected_low.get(&created.name) {
            assert_eq!(created.from_label, low);
        } else if let Some(&high) = expected_high.get(&created.name) {
            assert_eq!(created.from_label, high);
        } else {
            panic!("unexpected created port {}", created.name);
        }
    }
    // Linear indexed migration finishes in tens of ms even in debug mode;
    // the quadratic fallback scan on 2693def takes multiple seconds.
    assert!(
        elapsed < std::time::Duration::from_secs(1),
        "competing prefixed labels migration took {:?} (expected <1s)",
        elapsed
    );
}

// ---------------------------------------------------------------------------
// 7. Seeded random batch differential test against base-semantics reference
// ---------------------------------------------------------------------------

struct Rng64(u64);

impl Rng64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0
    }

    fn range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }

    fn coord(&mut self) -> i64 {
        (self.range(5) as i64) * 40
    }

    fn point(&mut self) -> Point {
        Point::new(self.coord(), self.coord())
    }
}

fn ref_vivify_free_nodes(sheet: &mut Sheet) {
    let mut to_add = Vec::new();
    for path in sheet.wire_paths.values() {
        for edge in path.edges.values() {
            for endpoint in [&edge.start, &edge.end] {
                if let Anchor::Free(nid) = &endpoint.anchor {
                    if !sheet.nodes.contains_key(nid) {
                        to_add.push(TopologyNode {
                            id: *nid,
                            kind: NodeKind::Free,
                            position: endpoint.position,
                        });
                    }
                }
            }
        }
    }
    for node in to_add {
        sheet.nodes.entry(node.id).or_insert(node);
    }
}

fn ref_gc_free_nodes(sheet: &mut Sheet) {
    let mut referenced = BTreeSet::new();
    for path in sheet.wire_paths.values() {
        for edge in path.edges.values() {
            for endpoint in [&edge.start, &edge.end] {
                if let Anchor::Free(nid) | Anchor::Junction(nid) = &endpoint.anchor {
                    referenced.insert(*nid);
                }
            }
        }
    }
    for nc in sheet.no_connects.values() {
        if let Some(Anchor::Free(nid) | Anchor::Junction(nid)) = &nc.anchor {
            referenced.insert(*nid);
        }
    }
    sheet
        .nodes
        .retain(|nid, node| node.kind != NodeKind::Free || referenced.contains(nid));
}

fn ref_orthogonalize_moved_pin_edges(path: &mut WirePath, symbol: SymbolId) -> Vec<TopologyNode> {
    let mut new_nodes = Vec::new();
    let original_order = path.edge_order.clone();
    for edge_id in original_order {
        let Some(edge) = path.edges.get(&edge_id).cloned() else {
            continue;
        };
        let touches = matches!(&edge.start.anchor, Anchor::Pin(p) if p.symbol_id == symbol)
            || matches!(&edge.end.anchor, Anchor::Pin(p) if p.symbol_id == symbol);
        if !touches || edge.is_orthogonal() {
            continue;
        }
        let bend = Point::new(edge.end.position.x, edge.start.position.y);
        let node_id = NodeId::new(Uuid::new_v5(
            &edge_id.0,
            format!("move-bend:{}:{}", bend.x, bend.y).as_bytes(),
        ));
        let second_id = WireEdgeId::new(Uuid::new_v5(
            &edge_id.0,
            format!("move-edge-second:{}:{}", bend.x, bend.y).as_bytes(),
        ));
        let bend_anchor = Anchor::Free(node_id);
        new_nodes.push(TopologyNode {
            id: node_id,
            kind: NodeKind::Free,
            position: bend,
        });
        let first = WireEdge {
            id: edge_id,
            start: edge.start,
            end: WireEndpoint {
                position: bend,
                anchor: bend_anchor.clone(),
            },
        };
        let second = WireEdge {
            id: second_id,
            start: WireEndpoint {
                position: bend,
                anchor: bend_anchor,
            },
            end: edge.end,
        };
        path.edges.insert(edge_id, first);
        path.edges.insert(second_id, second);
        if let Some(index) = path.edge_order.iter().position(|id| *id == edge_id) {
            path.edge_order.insert(index + 1, second_id);
        }
    }
    new_nodes
}

fn ref_apply_unvalidated(doc: &mut CoreDocument, command: &Command) -> Result<(), CommandError> {
    match command {
        Command::PlaceSymbol { sheet, symbol } => {
            let sheet = doc
                .sheets
                .get_mut(sheet)
                .ok_or_else(|| CommandError::MissingSheet(sheet.clone()))?;
            if sheet.symbols.contains_key(&symbol.id) {
                return Err(CommandError::DuplicateSymbol(symbol.id));
            }
            sheet.symbols.insert(symbol.id, symbol.clone());
        }
        Command::RemoveSymbol { sheet, symbol } => {
            let sheet = doc
                .sheets
                .get_mut(sheet)
                .ok_or_else(|| CommandError::MissingSheet(sheet.clone()))?;
            if sheet.wire_paths.values().any(|p| {
                p.edges.values().any(|e| {
                    matches!(&e.start.anchor, Anchor::Pin(pin) if pin.symbol_id == *symbol)
                        || matches!(&e.end.anchor, Anchor::Pin(pin) if pin.symbol_id == *symbol)
                })
            }) {
                return Err(CommandError::SymbolInUse(*symbol));
            }
            sheet
                .symbols
                .remove(symbol)
                .ok_or(CommandError::MissingSymbol(*symbol))?;
        }
        Command::MoveSymbol { sheet, symbol, to } => {
            let sheet = doc
                .sheets
                .get_mut(sheet)
                .ok_or_else(|| CommandError::MissingSheet(sheet.clone()))?;
            let inst = sheet
                .symbols
                .get_mut(symbol)
                .ok_or(CommandError::MissingSymbol(*symbol))?;
            inst.position = *to;
            let pin_positions: BTreeMap<_, _> = inst
                .pins
                .keys()
                .filter_map(|k| inst.absolute_pin_position(k).map(|p| (k.clone(), p)))
                .collect();
            let mut new_nodes = Vec::new();
            for path in sheet.wire_paths.values_mut() {
                for edge in path.edges.values_mut() {
                    for ep in [&mut edge.start, &mut edge.end] {
                        if let Anchor::Pin(pin) = &ep.anchor {
                            if pin.symbol_id == *symbol {
                                if let Some(pos) = pin_positions.get(&pin.pin) {
                                    ep.position = *pos;
                                }
                            }
                        }
                    }
                }
                new_nodes.extend(ref_orthogonalize_moved_pin_edges(path, *symbol));
            }
            for node in new_nodes {
                sheet.nodes.insert(node.id, node);
            }
        }
        Command::MoveSymbols(moves) => {
            let mut deltas: BTreeMap<SymbolId, Vector> = BTreeMap::new();
            let mut sheet_of: BTreeMap<SymbolId, SheetId> = BTreeMap::new();
            let mut sheets_touched: BTreeSet<SheetId> = BTreeSet::new();
            for (symbol, to) in moves {
                let sheet_id = doc
                    .sheet_id_of_symbol(*symbol)
                    .cloned()
                    .ok_or(CommandError::MissingSymbol(*symbol))?;
                let sheet = doc
                    .sheets
                    .get_mut(&sheet_id)
                    .ok_or_else(|| CommandError::MissingSheet(sheet_id.clone()))?;
                let inst = sheet
                    .symbols
                    .get_mut(symbol)
                    .ok_or(CommandError::MissingSymbol(*symbol))?;
                deltas.insert(
                    *symbol,
                    Vector::new(to.x - inst.position.x, to.y - inst.position.y),
                );
                inst.position = *to;
                sheet_of.insert(*symbol, sheet_id.clone());
                sheets_touched.insert(sheet_id);
            }
            for sheet_id in sheets_touched {
                let sheet = doc.sheets.get_mut(&sheet_id).unwrap();
                let mut pin_positions: BTreeMap<SymbolId, BTreeMap<PinKey, Point>> =
                    BTreeMap::new();
                for sym_id in deltas.keys() {
                    if sheet_of.get(sym_id) != Some(&sheet_id) {
                        continue;
                    }
                    if let Some(inst) = sheet.symbols.get(sym_id) {
                        let map = inst
                            .pins
                            .keys()
                            .filter_map(|k| inst.absolute_pin_position(k).map(|p| (k.clone(), p)))
                            .collect();
                        pin_positions.insert(*sym_id, map);
                    }
                }
                let mut node_translation: BTreeMap<NodeId, Point> = BTreeMap::new();
                let mut new_free_nodes: Vec<TopologyNode> = Vec::new();
                for path in sheet.wire_paths.values_mut() {
                    for edge in path.edges.values_mut() {
                        for ep in [&mut edge.start, &mut edge.end] {
                            if let Anchor::Pin(pin) = &ep.anchor {
                                if let Some(pos) = pin_positions
                                    .get(&pin.symbol_id)
                                    .and_then(|m| m.get(&pin.pin))
                                {
                                    ep.position = *pos;
                                }
                            }
                        }
                    }
                    let term_delta = |ep: &WireEndpoint| -> Option<Vector> {
                        let Anchor::Pin(pin) = &ep.anchor else {
                            return None;
                        };
                        if sheet_of.get(&pin.symbol_id) != Some(&sheet_id) {
                            return None;
                        }
                        deltas.get(&pin.symbol_id).copied()
                    };
                    let co_move = path
                        .edge_order
                        .first()
                        .and_then(|f| path.edges.get(f))
                        .zip(path.edge_order.last().and_then(|l| path.edges.get(l)))
                        .and_then(|(first, last)| {
                            let sd = term_delta(&first.start)?;
                            let ed = term_delta(&last.end)?;
                            (sd == ed).then_some(sd)
                        });
                    match co_move {
                        Some(delta) => {
                            for edge in path.edges.values_mut() {
                                for ep in [&mut edge.start, &mut edge.end] {
                                    if let Anchor::Free(nid) | Anchor::Junction(nid) = &ep.anchor {
                                        let moved = Point::new(
                                            ep.position.x.saturating_add(delta.dx),
                                            ep.position.y.saturating_add(delta.dy),
                                        );
                                        ep.position = moved;
                                        node_translation.insert(*nid, moved);
                                    }
                                }
                            }
                        }
                        None => {
                            for sym_id in pin_positions.keys() {
                                new_free_nodes
                                    .extend(ref_orthogonalize_moved_pin_edges(path, *sym_id));
                            }
                        }
                    }
                }
                for (nid, pos) in node_translation {
                    if let Some(node) = sheet.nodes.get_mut(&nid) {
                        node.position = pos;
                    }
                }
                for node in new_free_nodes {
                    sheet.nodes.insert(node.id, node);
                }
            }
        }
        Command::MoveWireEdge {
            sheet,
            path: path_id,
            edge: edge_id,
            to,
        } => {
            let sheet = doc
                .sheets
                .get_mut(sheet)
                .ok_or_else(|| CommandError::MissingSheet(sheet.clone()))?;
            let path = sheet
                .wire_paths
                .get(path_id)
                .ok_or(CommandError::MissingWirePath(*path_id))?;
            let edge = path
                .edges
                .get(edge_id)
                .ok_or(CommandError::MissingWireEdge(*edge_id))?;
            let horiz = edge.start.position.y == edge.end.position.y;
            let vert = edge.start.position.x == edge.end.position.x;
            if horiz == vert {
                return Err(CommandError::NonOrthogonalEdgeMove(*edge_id));
            }
            let new_start = if horiz {
                Point::new(edge.start.position.x, to.y)
            } else {
                Point::new(to.x, edge.start.position.y)
            };
            let new_end = if horiz {
                Point::new(edge.end.position.x, to.y)
            } else {
                Point::new(to.x, edge.end.position.y)
            };
            let mut node_moves = Vec::new();
            for (ep, target) in [(&edge.start, new_start), (&edge.end, new_end)] {
                match &ep.anchor {
                    Anchor::Pin(p) => return Err(CommandError::ImmovablePinEndpoint(p.symbol_id)),
                    Anchor::SheetPin(_) | Anchor::Port(_) | Anchor::BusEntry(_) => {
                        return Err(CommandError::ImmovableTerminalEndpoint);
                    }
                    Anchor::Free(nid) | Anchor::Junction(nid) => node_moves.push((*nid, target)),
                }
            }
            for (nid, target) in &node_moves {
                if let Some(node) = sheet.nodes.get_mut(nid) {
                    node.position = *target;
                }
            }
            let moved: BTreeMap<NodeId, Point> = node_moves.into_iter().collect();
            for path in sheet.wire_paths.values_mut() {
                for edge in path.edges.values_mut() {
                    for ep in [&mut edge.start, &mut edge.end] {
                        if let Anchor::Free(nid) | Anchor::Junction(nid) = &ep.anchor {
                            if let Some(target) = moved.get(nid) {
                                ep.position = *target;
                            }
                        }
                    }
                }
            }
        }
        Command::PutWirePath { sheet, path } => {
            let sheet = doc
                .sheets
                .get_mut(sheet)
                .ok_or_else(|| CommandError::MissingSheet(sheet.clone()))?;
            sheet.wire_paths.insert(path.id, path.clone());
            ref_vivify_free_nodes(sheet);
            ref_gc_free_nodes(sheet);
        }
        Command::RemoveWirePath { sheet, path } => {
            let sheet = doc
                .sheets
                .get_mut(sheet)
                .ok_or_else(|| CommandError::MissingSheet(sheet.clone()))?;
            sheet
                .wire_paths
                .remove(path)
                .ok_or(CommandError::MissingWirePath(*path))?;
            ref_gc_free_nodes(sheet);
        }
        Command::SplitEdge {
            sheet,
            path: path_id,
            edge: edge_id,
            at,
            junction: junction_id,
            first_edge: first_id,
            second_edge: second_id,
        } => {
            let sheet = doc
                .sheets
                .get_mut(sheet)
                .ok_or_else(|| CommandError::MissingSheet(sheet.clone()))?;
            if first_id == second_id
                || sheet
                    .wire_paths
                    .values()
                    .any(|p| p.edges.contains_key(first_id) || p.edges.contains_key(second_id))
            {
                return Err(CommandError::DuplicateEdgeId);
            }
            if sheet.nodes.contains_key(junction_id) {
                return Err(CommandError::DuplicateNode(*junction_id));
            }
            let path = sheet
                .wire_paths
                .get_mut(path_id)
                .ok_or(CommandError::MissingWirePath(*path_id))?;
            let edge = path
                .edges
                .remove(edge_id)
                .ok_or(CommandError::MissingWireEdge(*edge_id))?;
            if *at == edge.start.position
                || *at == edge.end.position
                || !at.is_on_orthogonal_segment(edge.start.position, edge.end.position)
            {
                return Err(CommandError::InvalidSplitPoint);
            }
            let anchor = Anchor::Junction(*junction_id);
            path.edges.insert(
                *first_id,
                WireEdge {
                    id: *first_id,
                    start: edge.start,
                    end: WireEndpoint {
                        position: *at,
                        anchor: anchor.clone(),
                    },
                },
            );
            path.edges.insert(
                *second_id,
                WireEdge {
                    id: *second_id,
                    start: WireEndpoint {
                        position: *at,
                        anchor,
                    },
                    end: edge.end,
                },
            );
            let idx = path
                .edge_order
                .iter()
                .position(|id| id == edge_id)
                .ok_or(CommandError::MissingWireEdge(*edge_id))?;
            path.edge_order.splice(idx..=idx, [*first_id, *second_id]);
            sheet.nodes.insert(
                *junction_id,
                TopologyNode {
                    id: *junction_id,
                    kind: NodeKind::Junction,
                    position: *at,
                },
            );
        }
        Command::AddJunction { sheet, junction } => {
            if junction.kind != NodeKind::Junction {
                return Err(CommandError::MissingJunction(junction.id));
            }
            let sheet = doc
                .sheets
                .get_mut(sheet)
                .ok_or_else(|| CommandError::MissingSheet(sheet.clone()))?;
            if sheet.nodes.insert(junction.id, junction.clone()).is_some() {
                return Err(CommandError::DuplicateNode(junction.id));
            }
        }
        Command::RemoveJunction { sheet, junction } => {
            let sheet = doc
                .sheets
                .get_mut(sheet)
                .ok_or_else(|| CommandError::MissingSheet(sheet.clone()))?;
            if sheet.wire_paths.values().any(|p| {
                p.edges.values().any(|e| {
                    matches!(e.start.anchor, Anchor::Free(n) | Anchor::Junction(n) if n == *junction)
                        || matches!(e.end.anchor, Anchor::Free(n) | Anchor::Junction(n) if n == *junction)
                })
            }) {
                return Err(CommandError::JunctionInUse(*junction));
            }
            sheet
                .nodes
                .remove(junction)
                .ok_or(CommandError::MissingJunction(*junction))?;
        }
        Command::Batch(cmds) => {
            for cmd in cmds {
                ref_apply_unvalidated(doc, cmd)?;
            }
        }
        other => panic!("unexpected command in random generator: {other:?}"),
    }
    Ok(())
}

fn reference_execute_batch(
    initial: &CoreDocument,
    batch: &Command,
) -> Result<CoreDocument, CommandError> {
    initial.check_resource_limits(ResourceLimits::PRODUCTION)?;
    let mut staged = initial.clone();
    ref_apply_unvalidated(&mut staged, batch)?;
    staged.check_resource_limits(ResourceLimits::PRODUCTION)?;
    let errors = staged.validate();
    if !errors.is_empty() {
        return Err(CommandError::Validation(errors));
    }
    Ok(staged)
}

fn generate_random_batch_case(seed: u64) -> (CoreDocument, Command) {
    let mut rng = Rng64(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0xd1b5_4a32_d192_ed03);
    let (mut doc, sid) = empty_doc();

    // Small ID pools force frequent reuse of Free node ids at new positions,
    // shared/reused edge ids across paths, splits, junctions, removals, moves.
    let path_ids: Vec<WirePathId> = (1..=5).map(|n| WirePathId::new(id(100 + n))).collect();
    let edge_ids: Vec<WireEdgeId> = (1..=10).map(|n| WireEdgeId::new(id(200 + n))).collect();
    let node_ids: Vec<NodeId> = (1..=8).map(|n| NodeId::new(id(300 + n))).collect();
    let sym_ids: Vec<SymbolId> = (1..=2).map(|n| SymbolId::new(id(400 + n))).collect();

    // Seed initial symbols, optional orphan Free node, and optional NoConnect.
    for (idx, &sym_id) in sym_ids.iter().enumerate() {
        let sym = one_pin_symbol(401 + idx as u128, rng.point());
        assert_eq!(sym.id, sym_id);
        doc.sheets
            .get_mut(&sid)
            .unwrap()
            .symbols
            .insert(sym_id, sym);
    }
    if rng.range(5) == 0 {
        let orphan = node_ids[rng.range(node_ids.len())];
        doc.sheets.get_mut(&sid).unwrap().nodes.insert(
            orphan,
            TopologyNode {
                id: orphan,
                kind: NodeKind::Free,
                position: rng.point(),
            },
        );
    }
    if rng.range(6) == 0 {
        let nc_node = node_ids[rng.range(node_ids.len())];
        let pos = rng.point();
        let sheet = doc.sheets.get_mut(&sid).unwrap();
        sheet.nodes.entry(nc_node).or_insert(TopologyNode {
            id: nc_node,
            kind: NodeKind::Free,
            position: pos,
        });
        let nc_id = NoConnectId::new(id(500));
        sheet.no_connects.insert(
            nc_id,
            NoConnect {
                id: nc_id,
                position: pos,
                anchor: Some(Anchor::Free(nc_node)),
            },
        );
    }

    let pick_unused_edge = |rng: &mut Rng64, sheet: &Sheet, allow_reuse: bool| -> WireEdgeId {
        if !allow_reuse {
            let unused: Vec<WireEdgeId> = edge_ids
                .iter()
                .copied()
                .filter(|eid| !sheet.wire_paths.values().any(|p| p.edges.contains_key(eid)))
                .collect();
            if !unused.is_empty() {
                return unused[rng.range(unused.len())];
            }
        }
        edge_ids[rng.range(edge_ids.len())]
    };

    let make_wire_path = |rng: &mut Rng64, sheet: &Sheet, adversarial: bool| -> WirePath {
        // Pick an unused path id most of the time, or overwrite an existing one.
        let pid = if adversarial || rng.range(3) == 0 {
            path_ids[rng.range(path_ids.len())]
        } else {
            let free_pids: Vec<_> = path_ids
                .iter()
                .copied()
                .filter(|p| !sheet.wire_paths.contains_key(p))
                .collect();
            if free_pids.is_empty() {
                path_ids[rng.range(path_ids.len())]
            } else {
                free_pids[rng.range(free_pids.len())]
            }
        };

        let pick_free_anchor = |rng: &mut Rng64, pos: Point, force_reuse: bool| -> WireEndpoint {
            if !force_reuse {
                // Prefer a node id not currently in `sheet.nodes` (including
                // one that was JUST freed by an earlier RemoveWirePath!).
                let unused: Vec<NodeId> = node_ids
                    .iter()
                    .copied()
                    .filter(|nid| !sheet.nodes.contains_key(nid))
                    .collect();
                if !unused.is_empty() {
                    return WireEndpoint {
                        position: pos,
                        anchor: Anchor::Free(unused[rng.range(unused.len())]),
                    };
                }
            }
            // Reuse an existing node id (sometimes at its existing pos, sometimes at `pos`).
            let nid = node_ids[rng.range(node_ids.len())];
            WireEndpoint {
                position: pos,
                anchor: Anchor::Free(nid),
            }
        };

        let horizontal = rng.range(2) == 0;
        let len = (rng.range(2) as i64 + 1) * 80; // 80 or 160 so midpoint is on 40-grid
        let use_pin_start = !sheet.symbols.is_empty() && rng.range(4) == 0;
        let (start, start_ep) = if use_pin_start {
            let syms: Vec<_> = sheet.symbols.values().collect();
            let sym = syms[rng.range(syms.len())];
            (
                sym.position,
                WireEndpoint {
                    position: sym.position,
                    anchor: Anchor::Pin(PinAnchor {
                        symbol_id: sym.id,
                        pin: PinKey::new("1"),
                        legacy: None,
                    }),
                },
            )
        } else {
            let s = rng.point();
            let force_reuse = adversarial && rng.range(2) == 0;
            (s, pick_free_anchor(rng, s, force_reuse))
        };

        let mid = if horizontal {
            Point::new(start.x + len, start.y)
        } else {
            Point::new(start.x, start.y + len)
        };
        let force_mid_reuse = adversarial && rng.range(2) == 0;
        let mid_ep = pick_free_anchor(rng, mid, force_mid_reuse);
        let allow_e1_reuse = adversarial && rng.range(2) == 0;
        let e1 = pick_unused_edge(rng, sheet, allow_e1_reuse);

        let mut edges = BTreeMap::new();
        let mut edge_order = vec![e1];
        edges.insert(
            e1,
            WireEdge {
                id: e1,
                start: start_ep,
                end: mid_ep.clone(),
            },
        );

        // Half the time build a 2-edge L-bend with a shared bend node.
        if rng.range(2) == 0 {
            let allow_e2_reuse = adversarial && rng.range(3) == 0;
            let e2 = pick_unused_edge(rng, sheet, allow_e2_reuse);
            if e2 != e1 {
                let end = if horizontal {
                    Point::new(mid.x, mid.y + (rng.range(2) as i64 + 1) * 80)
                } else {
                    Point::new(mid.x + (rng.range(2) as i64 + 1) * 80, mid.y)
                };
                let end_ep = pick_free_anchor(rng, end, false);
                edges.insert(
                    e2,
                    WireEdge {
                        id: e2,
                        start: mid_ep,
                        end: end_ep,
                    },
                );
                edge_order.push(e2);
            }
        }
        WirePath {
            id: pid,
            logical_net: None,
            edges,
            edge_order,
        }
    };

    // Pre-populate 1..=2 valid wire paths so removals/splits/moves have live targets.
    let init_wires = 1 + rng.range(2);
    for _ in 0..init_wires {
        let path = make_wire_path(&mut rng, &doc.sheets[&sid], false);
        let _ = execute(
            &mut doc,
            Command::PutWirePath {
                sheet: sid.clone(),
                path,
            },
        );
    }

    // Track approximate mid-batch state so generated splits, removals, and moves
    // frequently hit real targets (producing a healthy mix of accepted & refused batches).
    let mut sim = doc.clone();
    let adversarial_batch = rng.range(2) == 0;
    let step_count = 3 + rng.range(6);
    let mut cmds = Vec::with_capacity(step_count);

    for _ in 0..step_count {
        let sheet = &sim.sheets[&sid];
        let live_paths: Vec<WirePathId> = sheet.wire_paths.keys().copied().collect();
        let live_nodes: Vec<NodeId> = sheet.nodes.keys().copied().collect();
        let live_syms: Vec<SymbolId> = sheet.symbols.keys().copied().collect();

        let cmd = match rng.range(11) {
            0..=2 => Command::PutWirePath {
                sheet: sid.clone(),
                path: make_wire_path(&mut rng, sheet, adversarial_batch),
            },
            3..=4 if !live_paths.is_empty() => Command::RemoveWirePath {
                sheet: sid.clone(),
                path: live_paths[rng.range(live_paths.len())],
            },
            5 if !live_paths.is_empty() => {
                let p = live_paths[rng.range(live_paths.len())];
                let path = &sheet.wire_paths[&p];
                let edges: Vec<&WireEdge> = path.edges.values().collect();
                let edge = edges[rng.range(edges.len())];
                let at = Point::new(
                    (edge.start.position.x + edge.end.position.x) / 2,
                    (edge.start.position.y + edge.end.position.y) / 2,
                );
                let allow_f_reuse = adversarial_batch && rng.range(2) == 0;
                let f = pick_unused_edge(&mut rng, sheet, allow_f_reuse);
                let s = edge_ids
                    .iter()
                    .copied()
                    .find(|eid| {
                        *eid != f
                            && (adversarial_batch
                                || !sheet
                                    .wire_paths
                                    .values()
                                    .any(|wp| wp.edges.contains_key(eid)))
                    })
                    .unwrap_or(edge_ids[0]);
                let j = if adversarial_batch && rng.range(3) == 0 {
                    node_ids[rng.range(node_ids.len())]
                } else {
                    node_ids
                        .iter()
                        .copied()
                        .find(|nid| !sheet.nodes.contains_key(nid))
                        .unwrap_or(node_ids[0])
                };
                Command::SplitEdge {
                    sheet: sid.clone(),
                    path: p,
                    edge: edge.id,
                    at,
                    junction: j,
                    first_edge: f,
                    second_edge: s,
                }
            }
            6 => {
                let j = if adversarial_batch && rng.range(2) == 0 {
                    node_ids[rng.range(node_ids.len())]
                } else {
                    node_ids
                        .iter()
                        .copied()
                        .find(|nid| !sheet.nodes.contains_key(nid))
                        .unwrap_or(node_ids[0])
                };
                Command::AddJunction {
                    sheet: sid.clone(),
                    junction: TopologyNode {
                        id: j,
                        kind: NodeKind::Junction,
                        position: rng.point(),
                    },
                }
            }
            7 if !live_nodes.is_empty() => Command::RemoveJunction {
                sheet: sid.clone(),
                junction: live_nodes[rng.range(live_nodes.len())],
            },
            8 if !live_syms.is_empty() => {
                if rng.range(2) == 0 {
                    Command::MoveSymbol {
                        sheet: sid.clone(),
                        symbol: live_syms[rng.range(live_syms.len())],
                        to: rng.point(),
                    }
                } else {
                    Command::MoveSymbols(live_syms.iter().map(|&s| (s, rng.point())).collect())
                }
            }
            9 if !live_paths.is_empty() => {
                let p = live_paths[rng.range(live_paths.len())];
                let path = &sheet.wire_paths[&p];
                let edges: Vec<WireEdgeId> = path.edges.keys().copied().collect();
                Command::MoveWireEdge {
                    sheet: sid.clone(),
                    path: p,
                    edge: edges[rng.range(edges.len())],
                    to: rng.point(),
                }
            }
            _ => {
                // Nested batch: remove a live wire then put a wire reusing its freed node id.
                if let Some(&p) = live_paths.first() {
                    let reused_node = sheet.wire_paths[&p]
                        .edges
                        .values()
                        .flat_map(|e| [&e.start.anchor, &e.end.anchor])
                        .find_map(|a| match a {
                            Anchor::Free(nid) => Some(*nid),
                            _ => None,
                        });
                    let mut new_path = make_wire_path(&mut rng, sheet, false);
                    if let Some(nid) = reused_node {
                        if let Some(first_edge) = new_path.edges.values_mut().next() {
                            first_edge.start.anchor = Anchor::Free(nid);
                        }
                    }
                    Command::Batch(vec![
                        Command::RemoveWirePath {
                            sheet: sid.clone(),
                            path: p,
                        },
                        Command::PutWirePath {
                            sheet: sid.clone(),
                            path: new_path,
                        },
                    ])
                } else if !live_syms.is_empty() && rng.range(2) == 0 {
                    Command::RemoveSymbol {
                        sheet: sid.clone(),
                        symbol: live_syms[rng.range(live_syms.len())],
                    }
                } else {
                    Command::PutWirePath {
                        sheet: sid.clone(),
                        path: make_wire_path(&mut rng, sheet, false),
                    }
                }
            }
        };

        let _ = ref_apply_unvalidated(&mut sim, &cmd);
        cmds.push(cmd);
    }

    (doc, Command::Batch(cmds))
}

#[test]
fn seeded_random_batches_match_base_reference_doc_and_error() {
    let mut accepted = 0_usize;
    let mut refused = 0_usize;
    for seed in 1_u64..=500 {
        let (initial, batch) = if seed <= 300 {
            generate_random_batch_case(seed)
        } else {
            move_batch_case(seed)
        };
        let expected = reference_execute_batch(&initial, &batch);
        let mut actual_doc = initial.clone();
        let actual = execute(&mut actual_doc, batch);
        match (actual, expected) {
            (Ok(_), Ok(expected_doc)) => {
                accepted += 1;
                assert_eq!(actual_doc, expected_doc, "doc mismatch on seed {seed}");
            }
            (Err(actual_err), Err(expected_err)) => {
                refused += 1;
                assert_eq!(actual_err, expected_err, "error mismatch on seed {seed}");
                assert_eq!(
                    actual_doc, initial,
                    "refused batch mutated doc on seed {seed}"
                );
            }
            (actual_res, expected_res) => {
                panic!(
                    "outcome mismatch on seed {seed}:\n  actual={:?}\n  expected={:?}",
                    actual_res.map(|_| "Ok"),
                    expected_res.map(|_| "Ok")
                );
            }
        }
    }
    assert!(
        accepted >= 50,
        "generator should produce accepted batches, got {accepted}"
    );
    assert!(
        refused >= 50,
        "generator should produce refused batches, got {refused}"
    );
}

#[test]
fn move_symbols_uses_first_sheet_during_temporary_duplicates() {
    let (mut doc, first) = empty_doc();
    let x = one_pin_symbol(1, Point::ORIGIN);
    doc.sheets
        .get_mut(&first)
        .unwrap()
        .symbols
        .insert(x.id, x.clone());
    let mut commands = vec![];
    let mut others = vec![];
    for i in 2..=4 {
        let sid = SheetId::new(format!("sheet{i}"));
        let y = one_pin_symbol(i, Point::ORIGIN);
        let mut sheet = Sheet::empty(sid.clone(), "Other", format!("/{i}"));
        sheet.symbols.insert(y.id, y);
        doc.sheets.insert(sid.clone(), sheet);
        doc.sheet_order.insert(0, sid.clone());
        commands.push(Command::PlaceSymbol {
            sheet: sid.clone(),
            symbol: x.clone(),
        });
        others.push(sid);
    }
    let target = Point::new(160, 160);
    for i in [4, 2, 3] {
        commands.push(Command::MoveSymbols(vec![
            (SymbolId::new(id(i)), Point::ORIGIN),
            (x.id, target),
        ]));
    }
    for sheet in others {
        commands.push(Command::RemoveSymbol {
            sheet,
            symbol: x.id,
        });
    }
    execute(&mut doc, Command::Batch(commands)).unwrap();
    assert_eq!(doc.sheets[&first].symbols[&x.id].position, target);
}

fn pin_at(symbol: u128, key: &str, x: i64, y: i64) -> WireEndpoint {
    WireEndpoint {
        position: Point::new(x, y),
        anchor: Anchor::Pin(PinAnchor {
            symbol_id: SymbolId::new(id(symbol)),
            pin: PinKey::new(key),
            legacy: None,
        }),
    }
}

fn connect(sheet: &mut Sheet, vertices: &[WireEndpoint]) -> WirePathId {
    let mut path = WirePath {
        id: WirePathId::new(id(10)),
        logical_net: None,
        edges: BTreeMap::new(),
        edge_order: Vec::new(),
    };
    for (i, pair) in vertices.windows(2).enumerate() {
        let edge = WireEdgeId::new(id(20 + i as u128));
        path.edge_order.push(edge);
        path.edges.insert(
            edge,
            WireEdge {
                id: edge,
                start: pair[0].clone(),
                end: pair[1].clone(),
            },
        );
    }
    let key = path.id;
    sheet.wire_paths.insert(key, path);
    key
}

fn offset_wire() -> CoreDocument {
    let (mut doc, sid) = empty_doc();
    let sheet = doc.sheets.get_mut(&sid).unwrap();
    let mut symbol = one_pin_symbol(1, Point::new(100, 100));
    let pin = symbol.pins.values_mut().next().unwrap();
    pin.offset = Point::new(80, 0);
    let mut second = pin.clone();
    second.offset.y = 80;
    second.key = PinKey::new("2");
    second.number = Some("2".into());
    symbol.pin_order.push(second.key.clone());
    symbol.pins.insert(second.key.clone(), second);
    sheet.symbols.insert(symbol.id, symbol);
    let mut free = |n, y| {
        let id = NodeId::new(id(n));
        let position = Point::new(100, y);
        sheet.nodes.insert(
            id,
            TopologyNode {
                id,
                kind: NodeKind::Free,
                position,
            },
        );
        WireEndpoint {
            position,
            anchor: Anchor::Free(id),
        }
    };
    let vertices = [
        pin_at(1, "1", 180, 100),
        free(30, 100),
        free(31, 180),
        pin_at(1, "2", 180, 180),
    ];
    connect(sheet, &vertices);
    doc
}

fn move_first_symbol(x: i64, y: i64) -> Command {
    Command::MoveSymbols(vec![(SymbolId::new(id(1)), Point::new(x, y))])
}

#[test]
fn overflowing_pin_round_trip_preserves_wire() {
    let mut doc = offset_wire();
    assert!(doc.validate().is_empty());
    let before = doc.clone();
    execute(
        &mut doc,
        Command::Batch(vec![
            move_first_symbol(i64::MAX, 100),
            move_first_symbol(100, 100),
        ]),
    )
    .unwrap();
    assert_eq!(doc, before);
}

#[test]
fn missing_pin_still_translates_junction() {
    let (mut doc, sid) = empty_doc();
    let sheet = doc.sheets.get_mut(&sid).unwrap();
    let symbol = one_pin_symbol(1, Point::ORIGIN);
    sheet.symbols.insert(symbol.id, symbol);
    let j = NodeId::new(id(30));
    let position = Point::new(80, 0);
    sheet.nodes.insert(
        j,
        TopologyNode {
            id: j,
            kind: NodeKind::Junction,
            position,
        },
    );
    let pin = pin_at(1, "missing", 0, 0);
    let path = connect(
        sheet,
        &[
            pin.clone(),
            WireEndpoint {
                position,
                anchor: Anchor::Junction(j),
            },
            pin,
        ],
    );
    execute(
        &mut doc,
        Command::Batch(vec![
            move_first_symbol(0, 80),
            Command::RemoveWirePath {
                sheet: sid.clone(),
                path,
            },
        ]),
    )
    .unwrap();
    assert_eq!(doc.sheets[&sid].nodes[&j].position, Point::new(80, 80));
}

fn connected_pair() -> (CoreDocument, SheetId) {
    let (mut doc, sid) = empty_doc();
    let sheet = doc.sheets.get_mut(&sid).unwrap();
    for (n, x) in [(1, 80), (2, 0)] {
        let symbol = one_pin_symbol(n, Point::new(x, 80));
        sheet.symbols.insert(symbol.id, symbol);
    }
    connect(sheet, &[pin_at(2, "1", 0, 80), pin_at(1, "1", 80, 80)]);
    (doc, sid)
}

fn collision_case() -> (CoreDocument, SheetId, Command) {
    let (mut doc, sid) = connected_pair();
    let x = SymbolId::new(id(2));
    for y in [0, 40] {
        execute(&mut doc, Command::MoveSymbols(vec![(x, Point::new(0, y))])).unwrap();
    }
    (
        doc,
        sid,
        Command::MoveSymbols(vec![
            (x, Point::ORIGIN),
            (SymbolId::new(id(1)), Point::new(120, 80)),
        ]),
    )
}

#[test]
fn colliding_bends_report_discontinuity() {
    let (mut doc, _, cmd) = collision_case();
    let Err(CommandError::Validation(errors)) = execute(&mut doc, cmd) else {
        panic!()
    };
    assert!(errors
        .iter()
        .any(|e| matches!(e, ValidationError::DiscontinuousPath { .. })));
}

#[test]
fn colliding_bends_keep_earlier_symbols_split_edge() {
    let (mut doc, sheet, cmd) = collision_case();
    let path = WirePathId::new(id(10));
    let old = doc.sheets[&sheet].wire_paths[&path].edge_order[2];
    let edge = WireEdgeId::new(Uuid::new_v5(&old.0, b"move-edge-second:120:0"));
    execute(
        &mut doc,
        Command::Batch(vec![
            cmd,
            Command::SplitEdge {
                sheet: sheet.clone(),
                path,
                edge,
                at: Point::new(120, 40),
                junction: NodeId::new(id(40)),
                first_edge: WireEdgeId::new(id(41)),
                second_edge: WireEdgeId::new(id(42)),
            },
            Command::RemoveWirePath { sheet, path },
        ]),
    )
    .unwrap();
}

fn duplicate_pair(x: i64) -> CoreDocument {
    let (mut doc, _) = connected_pair();
    let sid = SheetId::new("first");
    let mut first = Sheet::empty(sid.clone(), "First", "/first");
    let duplicate = one_pin_symbol(2, Point::new(x, 80));
    first.symbols.insert(duplicate.id, duplicate);
    doc.sheet_order.push(sid.clone());
    doc.sheets.insert(sid, first);
    doc
}

#[test]
fn preview_uses_first_duplicate() {
    let doc = duplicate_pair(-80);
    let moves = [
        (SymbolId::new(id(1)), Point::new(80, 80)),
        (SymbolId::new(id(2)), Point::new(-40, 80)),
    ];
    let preview = preview_move(&doc, &moves, &SpatialIndex::new(40).unwrap());
    assert_eq!(
        preview.routes[&WirePathId::new(id(10))][0],
        Point::new(40, 80)
    );
}

#[test]
fn reroute_uses_first_duplicate() {
    let doc = duplicate_pair(-80);
    let snapshot = ConnectivitySnapshot::build(&doc);
    let net = snapshot
        .nets
        .values()
        .find(|n| !n.paths.is_empty())
        .unwrap();
    let commands = reroute_net(&doc, net.id);
    let Some(Command::PutWirePath { path, .. }) = commands.last() else {
        panic!("expected a rerouted wire");
    };
    let last = path.edge_order.last().unwrap();
    assert_eq!(path.edges[last].end.position, Point::new(-80, 80));
}

fn move_batch_case(seed: u64) -> (CoreDocument, Command) {
    let mut rng = Rng64(seed);
    match seed % 4 {
        0 => {
            let offset = rng.range(80) as i64;
            let limit = if seed.is_multiple_of(8) {
                i64::MAX - offset
            } else {
                i64::MIN + 101 + offset
            };
            (
                offset_wire(),
                Command::Batch(vec![
                    move_first_symbol(limit, 100),
                    move_first_symbol(100, 100),
                ]),
            )
        }
        1 => {
            let (mut doc, sid) = connected_pair();
            let path = doc
                .sheets
                .get_mut(&sid)
                .unwrap()
                .wire_paths
                .values_mut()
                .next()
                .unwrap();
            path.edges.values_mut().next().unwrap().start = pin_at(2, "absent", 0, 80);
            let path = path.id;
            let cmd = Command::MoveSymbols(vec![(SymbolId::new(id(2)), rng.point())]);
            (
                doc,
                Command::Batch(vec![cmd, Command::RemoveWirePath { sheet: sid, path }]),
            )
        }
        2 => {
            let (doc, _, collision) = collision_case();
            (
                doc,
                Command::Batch(vec![collision, move_first_symbol(rng.coord(), rng.coord())]),
            )
        }
        _ => {
            let (doc, _) = connected_pair();
            let commands = (0..5)
                .map(|_| {
                    Command::MoveSymbols(vec![
                        (SymbolId::new(id(1)), rng.point()),
                        (SymbolId::new(id(2)), rng.point()),
                    ])
                })
                .collect();
            (doc, Command::Batch(commands))
        }
    }
}
