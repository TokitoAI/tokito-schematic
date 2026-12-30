# Tokito Schematic

Build a schematic editor, run electrical checks in a batch job, or place symbols from a netlist. Tokito Schematic brings the document model, editor, router and layout algorithms together in **one Rust library**.

![A two-resistor voltage divider generated from the example’s snapped coordinates and transformed pin positions](docs/images/divider.svg)

[Integration guide](docs/integration.md) · [Runnable example](examples/divider.rs) · [Contributing](CONTRIBUTING.md)

## Start with a circuit

The [divider example](examples/divider.rs) places two resistors, transforms their local pin offsets into sheet coordinates and connects the midpoint to VOUT. Its SVG is the illustration above. Run it from a checkout with Rust 1.95 or newer.

```sh
cargo run --locked --example divider > divider.svg
cargo doc --locked --no-deps --open
```

**Private preview.** The package is unpublished. With repository access, add a checkout to a neighboring Rust project using `cargo add --path ../tokito-schematic`. For a shared build, pin the reviewed Git commit in your manifest and commit the lockfile.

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

## License

MIT. See [LICENSE](LICENSE) and [LICENSE-DESKTOP](LICENSE-DESKTOP) for the original notices.
