# Changelog

## 0.1.0

The first standalone release combines the schematic document, editor and layout engine in one Rust package.

- Load and validate documents, inspect connectivity and run electrical checks.
- Place symbols, route orthogonal wires and preview edits before committing them.
- Capture and replay operations, undo changes and reconcile remote edits.

Try the [divider example](examples/divider.rs) or reproduce the [placement and routing benchmarks](docs/benchmarks.md).
