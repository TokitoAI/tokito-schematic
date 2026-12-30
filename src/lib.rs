//! Headless schematic editing, connectivity, electrical checks and layout.
//!
//! Start with [core] for canonical documents, [engine] for editing, and
//! [layout] for placement and wire generation. Hosts own rendering and storage.
#![forbid(unsafe_code)]
pub mod core;
pub use core::*;
pub mod engine;
pub mod layout;
pub mod models;
pub mod net_role;
pub mod ops;
pub mod services;
pub mod store;
pub mod symbol_format;
pub use engine::SchematicEditor;
