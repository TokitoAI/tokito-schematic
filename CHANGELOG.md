# Changelog

## 0.2.0

- Preserve sheet artwork, authored text layout, and KiCad label shape, height,
  and global scope in local documents. Local operations can replay and undo
  these edits.
- Resolve stacked pads on the same wire while preserving independent unnamed
  nets and sheet-local label scope.
- Attach a free wire end to a compatible pin in one undoable edit. Leave
  ambiguous connections unchanged.
- Anchor electrical diagnostics to the affected sheet and terminal. Keep
  diagnostics without a known position out of the canvas.
- Avoid redundant connectivity work when navigating between unchanged sheets.

### Rust API migration

Update public struct literals for the new fields. Initialize sheet and document
`artwork` collections with `Default::default()`. Set label
`kicad_global_scope` to `false` for legacy behavior and set `shape` and
`text_height_nm` to `None` when the source supplies neither. Use `layout: None`
for text items and text placements with default layout. Provide the
`rotation_deg` value on canvas text items. Existing serialized documents
default missing artwork and metadata fields.

Extend exhaustive matches on `SchematicKey` and `SchematicValue` for artwork,
and on `SchematicReg` for label scope, shape, and height.

### Hosted limits

Local documents use unbounded resource limits by default. Hosted callers can
enforce the historical caps with
`CoreDocument::check_resource_limits(ResourceLimits::LEGACY_BOUNDED)`.
Artwork contributes to the item and data budgets. Older format 3 readers
cannot preserve the new metadata. The local operation encoder does not
remove it. Applications using these readers must hold affected snapshots
and edits locally until the receiver supports them.

## 0.1.0

The first standalone release combines the schematic document, editor and layout engine in one Rust package.

- Load and validate documents, inspect connectivity and run electrical checks.
- Place symbols, route orthogonal wires and preview edits before committing them.
- Capture and replay operations, undo changes and reconcile remote edits.

Try the [divider example](examples/divider.rs) or reproduce the [placement and routing benchmarks](docs/benchmarks.md).
