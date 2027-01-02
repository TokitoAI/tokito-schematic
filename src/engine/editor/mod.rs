//! Schematic domain state and geometry; no rendering or UI primitives.

pub mod connectivity;
pub mod core_runtime;
pub mod document;
pub mod endpoint_attachment;
pub mod geometry;
mod history;
pub mod hit_test;
mod landing;
pub mod live_erc;
pub mod live_replica;
pub mod local_join_guard;
pub mod net_sync;
pub mod op_capture;
mod remote_glow;
pub mod repairs;
pub mod sheets;
pub mod state;
#[cfg(any(test, feature = "test-support"))]
mod test_support;
pub mod tools;
pub mod undo_outcome;
pub mod viewport;

pub use landing::{PreparedRemoteLanding, RemoteLanding};
pub use remote_glow::{GlowNow, RemoteGlow};
pub use state::{
    ErcMarkerOnCanvas, PlaceSymbolRequest, SchematicEditor, SheetInfo, UnplacedTerminal,
};
pub use tools::CanvasTool;
