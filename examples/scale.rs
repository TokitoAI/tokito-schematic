//! Reproducible fresh-process scale benchmark for `tokito-schematic`.
//!
//! Run via `scripts/benchmark.sh`. Each invocation builds one deterministic
//! multi-sheet mixed-signal schematic (40 symbols, 112 pins, and 40 routed
//! point-to-point nets per sheet, linked across sheets via hierarchical ports),
//! runs three timed phases across the unified crate API, validates every
//! output, and prints one JSON object to stdout:
//!
//! 1. `layout` (`tokito_schematic::layout::*`): Sugiyama layered placement,
//!    satellite extraction/attachment, group relaxation, and page/title-block
//!    constraint fitting on every sheet.
//! 2. `route` (`tokito_schematic::core::*`): spatial obstacle indexing from
//!    symbol bodies, obstacle-avoiding orthogonal A* routing for every
//!    signal and local-rail net, and atomic batch commit via `core::execute`.
//! 3. `connectivity` (`tokito_schematic::core::*`, `tokito_schematic::models::*`):
//!    resource-limit check, full canonical validation, multi-sheet hierarchical
//!    `ConnectivitySnapshot::build`, and `v2_from_core` export.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::error::Error;
use std::fs;
use std::thread;
use std::time::Instant;

use egui::pos2;
use tokito_schematic::core::{
    self, Anchor, Command, ConnectivitySnapshot, Coord, Grid, NodeId, PinAnchor, PinKey, Point,
    ResourceLimits, RouteEndpoint, RouteRequest, SheetId, SymbolId, WireEdge, WireEdgeId,
    WireEndpoint, WirePath, WirePathId,
};
use tokito_schematic::layout::canvas::{
    sheet_bounds_world, symbol_pin_world, title_block_world_rect, Sym, GRID_PX,
};
use tokito_schematic::layout::layout_cleanup::{
    arrange_generated_symbols, constrain_generated_symbols, generated_layout_is_clear, NetPlan,
};
use tokito_schematic::models::{
    core_from_v2, v2_from_core, CompatibilitySeverity, DocumentHierAnchor,
    DocumentHierarchicalPort, DocumentPin, DocumentPoint, DocumentPowerSymbol, DocumentRect,
    DocumentSheetPin, DocumentSheetSymbol, DocumentSymbol, DocumentWireSegment, ElectricalPinType,
    MirrorMode, PageSize, PinOrientation, PortDirection, SchematicDocument, SchematicSheet,
    SheetPinSide,
};
use uuid::Uuid;

const GRID_UNITS: Coord = 40;
const BLOCKS_PER_SHEET: usize = 2;
const SYMBOLS_PER_BLOCK: usize = 20;
const SYMBOLS_PER_SHEET: usize = BLOCKS_PER_SHEET * SYMBOLS_PER_BLOCK;
const PINS_PER_BLOCK: usize = 56;
const PINS_PER_SHEET: usize = BLOCKS_PER_SHEET * PINS_PER_BLOCK;
const ROUTED_NETS_PER_BLOCK: usize = 20;
const ROUTED_NETS_PER_SHEET: usize = BLOCKS_PER_SHEET * ROUTED_NETS_PER_BLOCK;
const GND_PINS_PER_BLOCK: usize = 16;
const GND_PINS_PER_SHEET: usize = BLOCKS_PER_SHEET * GND_PINS_PER_BLOCK;

/// Deterministic non-zero UUID generator so fixtures and transactions never
/// depend on OS entropy and never collide across sheets or item kinds.
struct IdGen(u128);

impl IdGen {
    fn new() -> Self {
        Self(0)
    }

    fn next(&mut self) -> Uuid {
        self.0 += 1;
        Uuid::from_u128(self.0)
    }
}

#[derive(Clone, Copy)]
enum SymbolKind {
    StageIc,
    SeriesResistor,
    SatellitePassive,
}

#[derive(Clone, Copy)]
struct PinSpec {
    name: &'static str,
    number: &'static str,
    dx: f32,
    dy: f32,
    orientation: PinOrientation,
    electrical_type: ElectricalPinType,
}

const IC_PINS: &[PinSpec] = &[
    PinSpec {
        name: "IN_A",
        number: "1",
        dx: -80.0,
        dy: -40.0,
        orientation: PinOrientation::Left,
        electrical_type: ElectricalPinType::Input,
    },
    PinSpec {
        name: "IN_B",
        number: "2",
        dx: -80.0,
        dy: 40.0,
        orientation: PinOrientation::Left,
        electrical_type: ElectricalPinType::Input,
    },
    PinSpec {
        name: "OUT_A",
        number: "3",
        dx: 80.0,
        dy: -40.0,
        orientation: PinOrientation::Right,
        electrical_type: ElectricalPinType::Output,
    },
    PinSpec {
        name: "OUT_B",
        number: "4",
        dx: 80.0,
        dy: 40.0,
        orientation: PinOrientation::Right,
        electrical_type: ElectricalPinType::Output,
    },
    PinSpec {
        name: "VDD",
        number: "5",
        dx: 0.0,
        dy: -80.0,
        orientation: PinOrientation::Up,
        electrical_type: ElectricalPinType::PowerIn,
    },
    PinSpec {
        name: "GND",
        number: "6",
        dx: 0.0,
        dy: 80.0,
        orientation: PinOrientation::Down,
        electrical_type: ElectricalPinType::PowerIn,
    },
];

const SERIES_RESISTOR_PINS: &[PinSpec] = &[
    PinSpec {
        name: "1",
        number: "1",
        dx: -80.0,
        dy: 0.0,
        orientation: PinOrientation::Left,
        electrical_type: ElectricalPinType::Passive,
    },
    PinSpec {
        name: "2",
        number: "2",
        dx: 80.0,
        dy: 0.0,
        orientation: PinOrientation::Right,
        electrical_type: ElectricalPinType::Passive,
    },
];

const SATELLITE_PASSIVE_PINS: &[PinSpec] = &[
    PinSpec {
        name: "1",
        number: "1",
        dx: 0.0,
        dy: -80.0,
        orientation: PinOrientation::Up,
        electrical_type: ElectricalPinType::Passive,
    },
    PinSpec {
        name: "2",
        number: "2",
        dx: 0.0,
        dy: 80.0,
        orientation: PinOrientation::Down,
        electrical_type: ElectricalPinType::Passive,
    },
];

fn pin_specs(kind: SymbolKind) -> &'static [PinSpec] {
    match kind {
        SymbolKind::StageIc => IC_PINS,
        SymbolKind::SeriesResistor => SERIES_RESISTOR_PINS,
        SymbolKind::SatellitePassive => SATELLITE_PASSIVE_PINS,
    }
}

struct SheetFixture {
    sheet_id: String,
    symbols: Vec<Sym>,
    kinds: Vec<SymbolKind>,
    nets: Vec<NetPlan>,
    routed_pairs: Vec<(String, String, String, String)>,
    gnd_pins: Vec<(String, String)>,
}

fn make_sym(
    ids: &mut IdGen,
    ref_des: String,
    symbol_id: &str,
    value: &str,
    kind: SymbolKind,
) -> Sym {
    let specs = pin_specs(kind);
    let pins: Vec<String> = specs.iter().map(|p| p.name.to_string()).collect();
    let pin_layout: Vec<(String, f32, f32)> = specs
        .iter()
        .map(|p| (p.name.to_string(), p.dx, p.dy))
        .collect();
    let mut sym = Sym::new_placed(
        ref_des,
        Some(symbol_id.to_string()),
        value.to_string(),
        pos2(0.0, 0.0),
        pins,
        pin_layout,
    );
    sym.uid = ids.next();
    sym
}

/// Generates one realistic 40-symbol mixed-signal sheet (2 dual-branch 3-stage
/// differential blocks). Every symbol starts stacked at the origin so layout
/// placement performs full Sugiyama layering, satellite extraction/attachment,
/// group relaxation, and keepout fitting.
fn build_sheet_fixture(sheet_index: usize, ids: &mut IdGen) -> SheetFixture {
    let sheet_id = format!("sheet_{sheet_index:04}");
    let mut symbols = Vec::with_capacity(SYMBOLS_PER_SHEET);
    let mut kinds = Vec::with_capacity(SYMBOLS_PER_SHEET);
    let mut nets = Vec::new();
    let mut routed_pairs = Vec::with_capacity(ROUTED_NETS_PER_SHEET);
    let mut gnd_pins = Vec::with_capacity(GND_PINS_PER_SHEET);

    let mut push_sym =
        |ref_des: String, symbol_id: &str, value: &str, kind: SymbolKind| -> String {
            let sym = make_sym(ids, ref_des.clone(), symbol_id, value, kind);
            symbols.push(sym);
            kinds.push(kind);
            ref_des
        };

    for block in 0..BLOCKS_PER_SHEET {
        let base_u = sheet_index * 8 + block * 4 + 1;
        let base_r = sheet_index * 16 + block * 8 + 1;
        let base_c = sheet_index * 16 + block * 8 + 1;
        let tag = format!("S{sheet_index}_B{block}");

        // 4 active 6-pin ICs forming a 3-stage dual-branch diamond pipeline.
        let u_in = push_sym(
            format!("U{base_u}"),
            "Amp:DiffStage",
            "OPAMP",
            SymbolKind::StageIc,
        );
        let u_a1 = push_sym(
            format!("U{}", base_u + 1),
            "Amp:DiffStage",
            "OPAMP",
            SymbolKind::StageIc,
        );
        let u_b1 = push_sym(
            format!("U{}", base_u + 2),
            "Amp:DiffStage",
            "OPAMP",
            SymbolKind::StageIc,
        );
        let u_out = push_sym(
            format!("U{}", base_u + 3),
            "Amp:DiffStage",
            "OPAMP",
            SymbolKind::StageIc,
        );

        // 4 inter-stage series coupling resistors (core Sugiyama nodes).
        let r_a0 = push_sym(
            format!("R{base_r}"),
            "Device:R",
            "10k",
            SymbolKind::SeriesResistor,
        );
        let r_b0 = push_sym(
            format!("R{}", base_r + 1),
            "Device:R",
            "10k",
            SymbolKind::SeriesResistor,
        );
        let r_a1 = push_sym(
            format!("R{}", base_r + 2),
            "Device:R",
            "10k",
            SymbolKind::SeriesResistor,
        );
        let r_b1 = push_sym(
            format!("R{}", base_r + 3),
            "Device:R",
            "10k",
            SymbolKind::SeriesResistor,
        );

        // 4 signal-satellite bias/load resistors (1 per IC -> GND).
        let r_in_pd = push_sym(
            format!("R{}", base_r + 4),
            "Device:R",
            "47k",
            SymbolKind::SatellitePassive,
        );
        let r_a1_pd = push_sym(
            format!("R{}", base_r + 5),
            "Device:R",
            "47k",
            SymbolKind::SatellitePassive,
        );
        let r_b1_pd = push_sym(
            format!("R{}", base_r + 6),
            "Device:R",
            "47k",
            SymbolKind::SatellitePassive,
        );
        let r_out_ld = push_sym(
            format!("R{}", base_r + 7),
            "Device:R",
            "1k",
            SymbolKind::SatellitePassive,
        );

        // 4 signal-satellite filter capacitors (1 per IC -> GND).
        let c_in_f = push_sym(
            format!("C{base_c}"),
            "Device:C",
            "10n",
            SymbolKind::SatellitePassive,
        );
        let c_a1_f = push_sym(
            format!("C{}", base_c + 1),
            "Device:C",
            "10n",
            SymbolKind::SatellitePassive,
        );
        let c_b1_f = push_sym(
            format!("C{}", base_c + 2),
            "Device:C",
            "10n",
            SymbolKind::SatellitePassive,
        );
        let c_out_f = push_sym(
            format!("C{}", base_c + 3),
            "Device:C",
            "10n",
            SymbolKind::SatellitePassive,
        );

        // 4 rail-satellite decoupling capacitors (1 per IC local VDD -> GND).
        let c_d0 = push_sym(
            format!("C{}", base_c + 4),
            "Device:C",
            "100n",
            SymbolKind::SatellitePassive,
        );
        let c_d1 = push_sym(
            format!("C{}", base_c + 5),
            "Device:C",
            "100n",
            SymbolKind::SatellitePassive,
        );
        let c_d2 = push_sym(
            format!("C{}", base_c + 6),
            "Device:C",
            "100n",
            SymbolKind::SatellitePassive,
        );
        let c_d3 = push_sym(
            format!("C{}", base_c + 7),
            "Device:C",
            "100n",
            SymbolKind::SatellitePassive,
        );

        // 8 inter-stage signal nets, 8 satellite signal nets, 4 local VDD rails.
        let pairs: [(&str, &str, &str, &str, String); ROUTED_NETS_PER_BLOCK] = [
            (&u_in, "OUT_A", &r_a0, "1", format!("{tag}_A0_PRE")),
            (&u_in, "OUT_B", &r_b0, "1", format!("{tag}_B0_PRE")),
            (&r_a0, "2", &u_a1, "IN_A", format!("{tag}_A0_IN")),
            (&r_b0, "2", &u_b1, "IN_A", format!("{tag}_B0_IN")),
            (&u_a1, "OUT_A", &r_a1, "1", format!("{tag}_A1_PRE")),
            (&u_b1, "OUT_A", &r_b1, "1", format!("{tag}_B1_PRE")),
            (&r_a1, "2", &u_out, "IN_A", format!("{tag}_A1_IN")),
            (&r_b1, "2", &u_out, "IN_B", format!("{tag}_B1_IN")),
            (&u_in, "IN_A", &r_in_pd, "1", format!("{tag}_IN_BIAS")),
            (&u_in, "IN_B", &c_in_f, "1", format!("{tag}_IN_FILT")),
            (&u_a1, "IN_B", &r_a1_pd, "1", format!("{tag}_A1_BIAS")),
            (&u_a1, "OUT_B", &c_a1_f, "1", format!("{tag}_A1_FILT")),
            (&u_b1, "IN_B", &r_b1_pd, "1", format!("{tag}_B1_BIAS")),
            (&u_b1, "OUT_B", &c_b1_f, "1", format!("{tag}_B1_FILT")),
            (&u_out, "OUT_A", &r_out_ld, "1", format!("{tag}_OUT_LD")),
            (&u_out, "OUT_B", &c_out_f, "1", format!("{tag}_OUT_FILT")),
            (&u_in, "VDD", &c_d0, "1", format!("VDD_{tag}_0")),
            (&u_a1, "VDD", &c_d1, "1", format!("VDD_{tag}_1")),
            (&u_b1, "VDD", &c_d2, "1", format!("VDD_{tag}_2")),
            (&u_out, "VDD", &c_d3, "1", format!("VDD_{tag}_3")),
        ];

        for (a_ref, a_pin, b_ref, b_pin, net_name) in pairs {
            nets.push(NetPlan::new(
                net_name,
                vec![
                    (a_ref.to_string(), a_pin.to_string()),
                    (b_ref.to_string(), b_pin.to_string()),
                ],
            ));
            routed_pairs.push((
                a_ref.to_string(),
                a_pin.to_string(),
                b_ref.to_string(),
                b_pin.to_string(),
            ));
        }

        for ic_ref in [&u_in, &u_a1, &u_b1, &u_out] {
            gnd_pins.push((ic_ref.clone(), "GND".to_string()));
        }
        for sat_ref in [
            &r_in_pd, &r_a1_pd, &r_b1_pd, &r_out_ld, &c_in_f, &c_a1_f, &c_b1_f, &c_out_f, &c_d0,
            &c_d1, &c_d2, &c_d3,
        ] {
            gnd_pins.push((sat_ref.clone(), "2".to_string()));
        }
    }

    nets.push(NetPlan::new("GND", gnd_pins.clone()));
    assert_eq!(symbols.len(), SYMBOLS_PER_SHEET);
    assert_eq!(routed_pairs.len(), ROUTED_NETS_PER_SHEET);
    assert_eq!(gnd_pins.len(), GND_PINS_PER_SHEET);

    SheetFixture {
        sheet_id,
        symbols,
        kinds,
        nets,
        routed_pairs,
        gnd_pins,
    }
}

fn build_v2_document(fixtures: &[SheetFixture], ids: &mut IdGen) -> SchematicDocument {
    let mut doc = SchematicDocument::empty();
    doc.sheets.clear();
    let total_sheets = fixtures.len();

    for (sheet_idx, fixture) in fixtures.iter().enumerate() {
        doc.sheets.push(SchematicSheet {
            id: fixture.sheet_id.clone(),
            name: format!("Stage Sheet {}", sheet_idx + 1),
            path: if sheet_idx == 0 {
                "/".to_string()
            } else {
                format!("/{}", fixture.sheet_id)
            },
            page_size: PageSize::a4_landscape(),
            grid: GRID_UNITS as f64,
            title_block: BTreeMap::new(),
        });

        let mut sym_by_ref: HashMap<&str, &Sym> = HashMap::with_capacity(fixture.symbols.len());
        for (sym, kind) in fixture.symbols.iter().zip(fixture.kinds.iter()) {
            sym_by_ref.insert(sym.ref_des.as_str(), sym);
            let pins = pin_specs(*kind)
                .iter()
                .map(|spec| DocumentPin {
                    key: Some(spec.name.to_string()),
                    number: Some(spec.number.to_string()),
                    name: spec.name.to_string(),
                    electrical_type: spec.electrical_type,
                    offset: DocumentPoint {
                        x: spec.dx as f64,
                        y: spec.dy as f64,
                    },
                    orientation: spec.orientation,
                    visible: true,
                })
                .collect();

            doc.symbols.push(DocumentSymbol {
                id: sym.uid,
                sheet_id: fixture.sheet_id.clone(),
                part_id: None,
                symbol_id: sym.symbol_id.clone(),
                ref_des: sym.ref_des.clone(),
                value: Some(sym.value.clone()),
                position: DocumentPoint {
                    x: sym.pos.x.round() as f64,
                    y: sym.pos.y.round() as f64,
                },
                rotation: sym.rotation_deg as f64,
                mirror: MirrorMode::None,
                fields: BTreeMap::new(),
                footprint_ref: None,
                pins,
            });
        }

        for (ref_des, pin_name) in &fixture.gnd_pins {
            let sym = sym_by_ref
                .get(ref_des.as_str())
                .expect("GND pin refdes must exist");
            let world = symbol_pin_world(sym, pin_name);
            doc.power_symbols.push(DocumentPowerSymbol {
                id: ids.next(),
                sheet_id: fixture.sheet_id.clone(),
                name: "GND".to_string(),
                position: DocumentPoint {
                    x: world.x.round() as f64,
                    y: world.y.round() as f64,
                },
                anchor: None,
            });
        }

        // For multi-sheet designs, chain every adjacent sheet pair via P4
        // hierarchical ports and sheet symbols in the top-left page margin.
        if total_sheets > 1 {
            let port_anchor = if sheet_idx > 0 {
                let port_id = ids.next();
                doc.hierarchical_ports.push(DocumentHierarchicalPort {
                    id: port_id,
                    sheet_id: fixture.sheet_id.clone(),
                    name: "STAGE_BUS".to_string(),
                    direction: PortDirection::Bidirectional,
                    position: DocumentPoint {
                        x: -4400.0,
                        y: -3240.0,
                    },
                    orientation: PinOrientation::Left,
                });
                Some(DocumentHierAnchor::Port { port: port_id })
            } else {
                None
            };

            let sheet_pin_anchor = if sheet_idx + 1 < total_sheets {
                let sheet_sym_id = ids.next();
                let sheet_pin_id = ids.next();
                doc.sheet_symbols.push(DocumentSheetSymbol {
                    id: sheet_sym_id,
                    sheet_id: fixture.sheet_id.clone(),
                    child_sheet_id: fixtures[sheet_idx + 1].sheet_id.clone(),
                    position: DocumentPoint {
                        x: -4200.0,
                        y: -3280.0,
                    },
                    body: DocumentRect {
                        min: DocumentPoint { x: 0.0, y: 0.0 },
                        max: DocumentPoint { x: 80.0, y: 80.0 },
                    },
                    pins: vec![DocumentSheetPin {
                        id: sheet_pin_id,
                        name: "STAGE_BUS".to_string(),
                        direction: PortDirection::Bidirectional,
                        side: SheetPinSide::Left,
                        offset: DocumentPoint { x: 0.0, y: 40.0 },
                    }],
                });
                Some(DocumentHierAnchor::SheetPin {
                    sheet_symbol: sheet_sym_id,
                    pin: sheet_pin_id,
                })
            } else {
                None
            };

            doc.wire_segments.push(DocumentWireSegment {
                id: ids.next(),
                sheet_id: fixture.sheet_id.clone(),
                start: DocumentPoint {
                    x: -4400.0,
                    y: -3240.0,
                },
                end: DocumentPoint {
                    x: -4200.0,
                    y: -3240.0,
                },
                net_name: None,
                net_id: None,
                start_pin: None,
                end_pin: None,
                start_hier: port_anchor,
                end_hier: sheet_pin_anchor,
            });
        }
    }

    doc
}

/// Reads current thread CPU time in nanoseconds on Linux.
///
/// Calls `thread::yield_now()` first so Linux flushes the scheduler's
/// `se.sum_exec_runtime` counter before `/proc/self/schedstat` is read, giving
/// nanosecond resolution even for sub-tick phases. Falls back to
/// `/proc/self/stat` (`utime + stime` at 100 Hz) when schedstats are disabled.
fn read_cpu_ns() -> Result<(u64, &'static str), Box<dyn Error>> {
    thread::yield_now();
    if let Ok(sched) = fs::read_to_string("/proc/self/schedstat") {
        if let Some(exec_ns) = sched
            .split_whitespace()
            .next()
            .and_then(|v| v.parse::<u64>().ok())
        {
            if exec_ns > 0 {
                return Ok((exec_ns, "proc_schedstat"));
            }
        }
    }
    let stat = fs::read_to_string("/proc/self/stat")?;
    let after_comm = stat
        .rsplit_once(')')
        .map(|(_, rest)| rest)
        .ok_or("malformed /proc/self/stat")?;
    let fields: Vec<&str> = after_comm.split_whitespace().collect();
    if fields.len() < 13 {
        return Err("truncated /proc/self/stat".into());
    }
    // After ") ", field 0 is state (field 3 overall); utime is 11, stime is 12.
    let utime: u64 = fields[11].parse()?;
    let stime: u64 = fields[12].parse()?;
    Ok((
        utime.saturating_add(stime).saturating_mul(10_000_000),
        "proc_stat",
    ))
}

fn read_peak_rss_kib() -> Result<u64, Box<dyn Error>> {
    let status = fs::read_to_string("/proc/self/status")?;
    let kib = status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|value| value.trim().strip_suffix(" kB"))
        .ok_or("missing VmHWM in /proc/self/status")?
        .parse::<u64>()?;
    Ok(kib)
}

fn build_wire_path(
    ids: &mut IdGen,
    points: &[Point],
    start_sym: SymbolId,
    start_pin: &PinKey,
    end_sym: SymbolId,
    end_pin: &PinKey,
) -> WirePath {
    assert!(
        points.len() >= 2,
        "routed path must have at least two points"
    );
    let bend_count = points.len().saturating_sub(2);
    let bend_nodes: Vec<NodeId> = (0..bend_count).map(|_| NodeId::new(ids.next())).collect();
    let mut edges = BTreeMap::new();
    let mut edge_order = Vec::with_capacity(points.len() - 1);

    for seg in 0..(points.len() - 1) {
        let start_anchor = if seg == 0 {
            Anchor::Pin(PinAnchor {
                symbol_id: start_sym,
                pin: start_pin.clone(),
                legacy: None,
            })
        } else {
            Anchor::Free(bend_nodes[seg - 1])
        };
        let end_anchor = if seg + 1 == points.len() - 1 {
            Anchor::Pin(PinAnchor {
                symbol_id: end_sym,
                pin: end_pin.clone(),
                legacy: None,
            })
        } else {
            Anchor::Free(bend_nodes[seg])
        };
        let edge_id = WireEdgeId::new(ids.next());
        let edge = WireEdge {
            id: edge_id,
            start: WireEndpoint {
                position: points[seg],
                anchor: start_anchor,
            },
            end: WireEndpoint {
                position: points[seg + 1],
                anchor: end_anchor,
            },
        };
        assert!(edge.is_orthogonal(), "routed edge must be orthogonal");
        assert_ne!(
            points[seg],
            points[seg + 1],
            "routed edge must have non-zero length"
        );
        edges.insert(edge_id, edge);
        edge_order.push(edge_id);
    }

    WirePath {
        id: WirePathId::new(ids.next()),
        logical_net: None,
        edges,
        edge_order,
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = env::args().skip(1);
    let sheets = args
        .next()
        .ok_or("usage: scale <sheet_count> <run_number>")?
        .parse::<usize>()?;
    let run = args
        .next()
        .ok_or("usage: scale <sheet_count> <run_number>")?
        .parse::<usize>()?;
    if args.next().is_some() || sheets == 0 || run == 0 {
        return Err("usage: scale <positive_sheet_count> <positive_run_number>".into());
    }

    let mut ids = IdGen::new();
    let mut fixtures: Vec<SheetFixture> = (0..sheets)
        .map(|idx| build_sheet_fixture(idx, &mut ids))
        .collect();

    let sheet_bounds = sheet_bounds_world();
    let keepouts: Vec<_> = title_block_world_rect(sheet_bounds).into_iter().collect();

    // Phase 1: Sugiyama layered placement, satellite attachment, group
    // relaxation, and page/title-block constraint fitting across all sheets.
    let (layout_cpu_start, cpu_source) = read_cpu_ns()?;
    let layout_wall_start = Instant::now();
    let mut sheets_moved = 0_usize;
    for fixture in &mut fixtures {
        let moved = arrange_generated_symbols(&mut fixture.symbols, &fixture.nets);
        let constrained =
            constrain_generated_symbols(&mut fixture.symbols, None, sheet_bounds, &keepouts);
        if moved || constrained {
            sheets_moved += 1;
        }
    }
    let layout_wall_ns = layout_wall_start.elapsed().as_nanos();
    let (layout_cpu_end, _) = read_cpu_ns()?;
    let layout_cpu_ns = layout_cpu_end.saturating_sub(layout_cpu_start);

    // Bridge placed layout projection into models::SchematicDocument and
    // import into canonical core::CoreDocument before routing.
    let v2_initial = build_v2_document(&fixtures, &mut ids);
    let imported = core_from_v2(&v2_initial)?;
    let import_errors = imported
        .diagnostics
        .iter()
        .filter(|d| d.severity == CompatibilitySeverity::Error)
        .count();
    assert_eq!(import_errors, 0, "v2->core import must have zero errors");
    let mut core_doc = imported.document;

    let grid = Grid::new(GRID_UNITS)?;

    // Phase 2: Build obstacle BVHs from symbol bodies, route every 2-pin
    // signal and local-rail net with obstacle-avoiding orthogonal A*, and
    // commit all WirePaths in one validated transaction.
    let (route_cpu_start, _) = read_cpu_ns()?;
    let route_wall_start = Instant::now();
    let mut commands = Vec::with_capacity(sheets * ROUTED_NETS_PER_SHEET);
    let mut wire_edges_total = 0_usize;

    for fixture in &fixtures {
        let sheet_id = SheetId::new(fixture.sheet_id.clone());
        let sheet = core_doc
            .sheets
            .get(&sheet_id)
            .ok_or("missing imported sheet")?;
        let obstacles = core::build_obstacle_index(sheet, GRID_UNITS)?;
        let ref_to_id: HashMap<&str, SymbolId> = sheet
            .symbols
            .values()
            .map(|sym| (sym.reference.as_str(), sym.id))
            .collect();

        for (a_ref, a_pin_name, b_ref, b_pin_name) in &fixture.routed_pairs {
            let a_id = *ref_to_id
                .get(a_ref.as_str())
                .ok_or("missing start symbol in core sheet")?;
            let b_id = *ref_to_id
                .get(b_ref.as_str())
                .ok_or("missing end symbol in core sheet")?;
            let a_sym = &sheet.symbols[&a_id];
            let b_sym = &sheet.symbols[&b_id];
            let a_key = PinKey::new(a_pin_name.clone());
            let b_key = PinKey::new(b_pin_name.clone());
            let a_pos = a_sym
                .absolute_pin_position(&a_key)
                .ok_or("missing start pin position")?;
            let b_pos = b_sym
                .absolute_pin_position(&b_key)
                .ok_or("missing end pin position")?;
            let a_exit = a_sym.pins[&a_key]
                .orientation
                .transformed(a_sym.mirror, a_sym.rotation);
            let b_exit = b_sym.pins[&b_key]
                .orientation
                .transformed(b_sym.mirror, b_sym.rotation);

            let request = RouteRequest::new(
                RouteEndpoint::pin(a_pos, a_exit),
                RouteEndpoint::pin(b_pos, b_exit),
                grid,
            );
            let raw_points = core::route(request, &obstacles)?;
            let points = core::normalize(raw_points);
            assert_eq!(points.first().copied(), Some(a_pos));
            assert_eq!(points.last().copied(), Some(b_pos));

            let path = build_wire_path(&mut ids, &points, a_id, &a_key, b_id, &b_key);
            wire_edges_total += path.edges.len();
            commands.push(Command::PutWirePath {
                sheet: sheet_id.clone(),
                path,
            });
        }
    }

    let _tx = core::execute(&mut core_doc, Command::Batch(commands))?;
    let route_wall_ns = route_wall_start.elapsed().as_nanos();
    let (route_cpu_end, _) = read_cpu_ns()?;
    let route_cpu_ns = route_cpu_end.saturating_sub(route_cpu_start);

    // Phase 3: Resource-limit verification, full canonical validation,
    // multi-sheet hierarchical connectivity resolution, and v2 export.
    let (conn_cpu_start, _) = read_cpu_ns()?;
    let conn_wall_start = Instant::now();
    core_doc.check_resource_limits(ResourceLimits::PRODUCTION)?;
    let validation_errors = core_doc.validate();
    let snapshot = ConnectivitySnapshot::build(&core_doc);
    let exported = v2_from_core(&core_doc)?;
    let conn_wall_ns = conn_wall_start.elapsed().as_nanos();
    let (conn_cpu_end, _) = read_cpu_ns()?;
    let conn_cpu_ns = conn_cpu_end.saturating_sub(conn_cpu_start);

    // Capture process peak RSS right after measured phases, before extra
    // post-run verification structures allocate.
    let peak_rss_kib = read_peak_rss_kib()?;

    // Output correctness checks — fail the sample rather than emitting invalid data.
    assert_eq!(sheets_moved, sheets, "every sheet must be placed");
    let mut layout_clear = true;
    for fixture in &fixtures {
        let movable: HashSet<String> = fixture.symbols.iter().map(|s| s.ref_des.clone()).collect();
        for sym in &fixture.symbols {
            assert!(sym.pos.x.is_finite() && sym.pos.y.is_finite());
            assert!(
                (sym.pos.x / GRID_PX - (sym.pos.x / GRID_PX).round()).abs() < 1e-4,
                "symbol {} x off-grid: {}",
                sym.ref_des,
                sym.pos.x
            );
            assert!(
                (sym.pos.y / GRID_PX - (sym.pos.y / GRID_PX).round()).abs() < 1e-4,
                "symbol {} y off-grid: {}",
                sym.ref_des,
                sym.pos.y
            );
        }
        if !generated_layout_is_clear(&fixture.symbols, &movable, sheet_bounds, &keepouts) {
            layout_clear = false;
        }
    }
    assert!(
        layout_clear,
        "placed layout must stay clear of overlaps, margins, and title block"
    );

    let expected_symbols = sheets * SYMBOLS_PER_SHEET;
    let expected_pins = sheets * PINS_PER_SHEET;
    let expected_routed_nets = sheets * ROUTED_NETS_PER_SHEET;
    let expected_gnd_pins = sheets * GND_PINS_PER_SHEET;
    let expected_hier_bindings = sheets.saturating_sub(1);
    let expected_resolved_nets = expected_routed_nets + 1 + usize::from(expected_hier_bindings > 0);

    assert!(
        validation_errors.is_empty(),
        "core validation failed with {} error(s): {:?}",
        validation_errors.len(),
        validation_errors.first()
    );
    assert!(
        snapshot.diagnostics.is_empty(),
        "connectivity produced {} diagnostic(s): {:?}",
        snapshot.diagnostics.len(),
        snapshot.diagnostics.first()
    );
    assert_eq!(snapshot.pin_nets.len(), expected_pins);
    assert_eq!(snapshot.nets.len(), expected_resolved_nets);

    let gnd_net = snapshot
        .nets
        .values()
        .find(|net| net.name.as_deref() == Some("GND"))
        .ok_or("missing unified GND net")?;
    assert_eq!(gnd_net.pins.len(), expected_gnd_pins);

    if expected_hier_bindings > 0 {
        let bus_net = snapshot
            .nets
            .values()
            .find(|net| net.name.as_deref() == Some("STAGE_BUS"))
            .ok_or("missing hierarchical STAGE_BUS net")?;
        assert_eq!(bus_net.sheet_pins.len(), expected_hier_bindings);
        assert_eq!(bus_net.ports.len(), expected_hier_bindings);
    }

    let export_errors = exported
        .diagnostics
        .iter()
        .filter(|d| d.severity == CompatibilitySeverity::Error)
        .count();
    assert_eq!(export_errors, 0, "core->v2 export must have zero errors");
    assert_eq!(exported.document.sheets.len(), sheets);
    assert_eq!(exported.document.symbols.len(), expected_symbols);
    assert!(exported.document.wire_segments.len() >= wire_edges_total);

    let total_wall_ns = layout_wall_ns + route_wall_ns + conn_wall_ns;
    let total_cpu_ns = layout_cpu_ns + route_cpu_ns + conn_cpu_ns;

    println!(
        "{}",
        serde_json::json!({
            "run": run,
            "sheets": sheets,
            "symbols": expected_symbols,
            "pins": expected_pins,
            "routed_nets": expected_routed_nets,
            "wire_edges": wire_edges_total,
            "resolved_nets": snapshot.nets.len(),
            "gnd_pins": gnd_net.pins.len(),
            "hier_bindings": expected_hier_bindings,
            "v2_wire_segments": exported.document.wire_segments.len(),
            "layout_clear": layout_clear,
            "layout_wall_ns": layout_wall_ns,
            "route_wall_ns": route_wall_ns,
            "connectivity_wall_ns": conn_wall_ns,
            "total_wall_ns": total_wall_ns,
            "layout_cpu_ns": layout_cpu_ns,
            "route_cpu_ns": route_cpu_ns,
            "connectivity_cpu_ns": conn_cpu_ns,
            "total_cpu_ns": total_cpu_ns,
            "cpu_source": cpu_source,
            "peak_rss_kib": peak_rss_kib
        })
    );
    Ok(())
}
