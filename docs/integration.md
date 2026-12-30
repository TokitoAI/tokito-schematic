# Integrate schematic geometry into a renderer

Tokito Schematic provides exact sheet coordinates, grid snapping and quarter-turn transforms. Your host decides how to draw symbols, route user input to editor commands and display the resulting document. The [voltage divider example](../examples/divider.rs) uses the public geometry API and writes SVG with the Rust standard library.

![Voltage divider with VIN, VOUT and GND terminals, two 10 kΩ resistors and a shared output junction](images/divider.svg)

From the repository root, regenerate the illustration with:

```sh
cargo run --example divider > docs/images/divider.svg
```

## Place a symbol and resolve its pins

The example passes the requested centers through `Grid::snap` using a 20-unit grid. That places R1 at `(220, 180)` and R2 at `(220, 340)`. A resistor's local pin offsets are `(-40, 0)` and `(40, 0)`. Applying `Rotation::R90` gives `(0, -40)` and `(0, 40)` in the example's downward-positive coordinate system. `Point::checked_add` adds each rotated offset to the snapped center and reports coordinate overflow with `None`.

If your host already has a `SymbolInstance`, call `absolute_pin_position` with its `PinKey`. The method applies the instance's mirror, rotation and translation in that order. Use the resolved points for wire endpoints and pin hit targets.

## Render the wires and junction

VIN runs to the upper pin of R1. The lower pin of R1 and upper pin of R2 meet the output branch at `(220, 260)`. The renderer uses that same point for all three VOUT segments and for the filled junction dot. The lower pin of R2 returns to GND. With equal resistors and no output load, VOUT is half of VIN, measured relative to GND.

The example holds the geometry directly in memory. In an editable schematic, represent that three-way connection with a single `TopologyNode` of kind `NodeKind::Junction`. Assign `Anchor::Junction` with the same node ID to all three meeting endpoints and `Anchor::Pin` to endpoints on symbols. Keep each `WireEndpoint.position` aligned with its resolved anchor, and associate the corresponding `WirePath` entries with the same VOUT `LogicalNet` by ID. `CoreDocument::validate` checks the document's topology and geometry before your host stores or renders it.

Keep your viewport transform and styling in the host. This SVG uses sheet coordinates directly as its drawing coordinates, labels each net and selects its palette through `prefers-color-scheme`.
