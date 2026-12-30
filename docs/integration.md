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

## Load a saved design

Run the [inspection example](../examples/inspect.rs) from the repository root.

```sh
cargo run --locked --example inspect -- tests/fixtures/qa-analog-cloud-v5.json
```

The sample reports `Sheets 1 · Nets 5 · Mapped pins 17`. It accepts a serialized
`SchematicDocument`. If your application stores projects in an archive or a
database, extract the schematic JSON before calling the adapter.

1. Convert the projected document with `models::core_from_v2`. Check the returned
   diagnostics even when conversion succeeds.
2. Build a `core::ConnectivitySnapshot` and inspect its diagnostics. Use the
   stable identities in `pin_nets` to link selections to nets across sheets.
3. After editing, rebuild connectivity from the new document. Check the
   diagnostics from `models::v2_from_core` before saving a projected copy.

## Place and route a generated sheet

The [scale example](../examples/scale.rs) builds a complete synthetic design.
It groups related parts with `arrange_generated_symbols`, constrains positions
to the sheet and title block, and checks `generated_layout_is_clear`. Keep
the original sheet available if the candidate fails those checks.

The example builds a spatial index of component bodies before routing. It
submits the wire paths together as a single `Command::Batch`, then checks
the actual pin connections. For an interactive editor, use
`SchematicEditor` to keep previews separate from committed edits.

For a reviewed batch, supply the selected operation indices, resolved symbols,
active sheet and command ID to `engine::apply::apply_reviewed_batch`. If the
result has no document, show the rejection reasons and retain the previous
revision. On success, inspect electrical diagnostics and save the document
and command receipt together after checking the stored revision.
