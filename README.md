# Tokito Schematic

Build a schematic editor, run electrical checks in a batch job, or place symbols from a netlist. Tokito Schematic brings the document model, editor, router and layout algorithms together in **one Rust library**.

![A two-resistor voltage divider generated from the example’s snapped coordinates and transformed pin positions](docs/images/divider.svg)

[Integration guide](docs/integration.md) · [Examples](examples) · [Benchmarks](docs/benchmarks.md) · [Contributing](CONTRIBUTING.md)

## Install

Use Rust 1.95 or newer. Add the library to your project with Cargo.

```sh
cargo add tokito-schematic@0.2.0
```

[API reference](https://docs.rs/tokito-schematic/0.2.0/tokito_schematic/) · [Crate](https://crates.io/crates/tokito-schematic) · [Release notes](CHANGELOG.md)

If you are upgrading from 0.1, see the [0.2.0 migration notes](CHANGELOG.md#020)
for Rust struct and enum changes.

Local documents use unbounded resource limits by default. Apply
`ResourceLimits::LEGACY_BOUNDED` at hosted admission boundaries that still
enforce the historical caps. Keep artwork and authored text and label
metadata in local documents when syncing to a hosted format 3 account.

## Start with a circuit

From the repository root, inspect a saved schematic, generate a drawing and open the API documentation.

```sh
cargo run --locked --example inspect -- tests/fixtures/qa-analog-cloud-v5.json
cargo run --locked --example divider > divider.svg
cargo doc --locked --no-deps --open
```

The [inspection example](examples/inspect.rs) loads the included analog fixture and resolves five nets across 17 mapped pins on one sheet. The [divider example](examples/divider.rs) uses grid snapping and pin transforms to draw the circuit above.

## Where to start in the API

| What you want to do | Entry point |
| --- | --- |
| Load a canonical document and inspect its nets | [`core::CoreDocument` and `ConnectivitySnapshot`](src/core/connectivity.rs) |
| Move a symbol and preview affected wiring | [`core::preview_move`](src/core/engine.rs) |
| Place connected symbols and group nearby passives | [`layout::layout_cleanup`](src/layout/layout_cleanup.rs) |
| Route generated nets or position labels | [Generated wiring](src/layout/generated_wiring.rs) · [Label placement](src/layout/label_placement.rs) |
| Apply reviewed edits to a projected schematic | [`engine::apply`](src/engine/apply.rs) |
| Validate a schematic or run electrical rules | [`services::schematic_validate`](src/services/schematic_validate.rs) |
| Compute a change set, apply it or undo it | [`ops`](src/ops/mod.rs) |

### Coordinates and connectivity

The canonical model uses integer coordinates. The editor and placement code use floating-point geometry. Keep the canonical document as the source of connectivity and rebuild the snapshot after edits. Two paths crossing on the screen do not, by themselves, establish an electrical junction.

```rust
use tokito_schematic::core::{Grid, Point, Rotation, Vector};

let center = Grid::new(20).unwrap().snap(Point::new(219, 181));
let offset = Rotation::R90.apply(Vector::new(40, 0));
let pin = center.checked_add(offset).unwrap();
assert_eq!(pin, Point::new(220, 220));
```

Your application owns the event loop, rendering, catalog access and persistence. The library uses egui geometry types without opening a window. Layout can leave conflicts on constrained sheets. Inspect the result with `generated_layout_is_clear` and review electrical diagnostics before accepting an edit.

## Performance

The [scale benchmark](docs/benchmarks.md) places symbols, routes point-to-point nets and rebuilds connectivity on 1, 10 and 100 sheets. Each sheet has 40 symbols and 112 pins. The harness checks the routed endpoints, layout clearance and cross-sheet connections before recording a sample.

![Median elapsed time, CPU time and peak memory for 40, 400 and 4,000 symbols](docs/images/benchmarks.svg)

On a shared Linux host, the 100-sheet case took a median of **1.66 seconds** across the three measured phases and peaked at a median **110.9 MiB** of resident memory. These are synthetic multi-sheet circuits. See the [15 raw samples](docs/scale-samples.jsonl) for individual runs.

## License

MIT. See [LICENSE](LICENSE) and [LICENSE-DESKTOP](LICENSE-DESKTOP) for the original notices. The [example circuit notes](tests/fixtures/README.md) describe the embedded symbols.
