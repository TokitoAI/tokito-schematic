//! Authoritative schematic domain engine shared by desktop and hosted apply.
//!
//! This crate owns mutation, canonical transaction/rollback, routing and ERC.
//! It does not initialize a GUI, open a window, resolve network symbols, or
//! persist projects. Hosts supply catalog evidence and own revision-checked
//! persistence. The desktop consumes these same types rather than a fork.

pub mod apply;
pub mod component_value;
pub mod editor;
pub mod util;

pub use editor::SchematicEditor;
