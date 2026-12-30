//! Replicated document ops for cloud sync (epic tokito#1418, ticket T2.3).
//!
//! A document is a set of objects keyed by stable ids. Each object is a small
//! set of **registers**: groups of fields that only ever change together (a
//! symbol's placement, a wire path's geometry). Three ops change a document:
//!
//! - [`Op::Put`] creates an object (`base_rev: None`) or replaces it whole;
//! - [`Op::Set`] writes one register;
//! - [`Op::Delete`] removes an object.
//!
//! Every op carries the object version (`base_rev`, see [`Revs`]) its author
//! last saw, so the receiver can tell a stale write from a fresh one.
//!
//! [`diff`] turns a committed edit's before and after copies into the minimal
//! op list, and [`apply`] replays ops onto a document in place, checking the
//! versions and rolling back on any refusal. Derived data (connectivity, ERC
//! and DRC results, fills, the derived BOM) is never an op: receivers
//! recompute it.
//!
//! The schematic implementation uses [`crate::core::CoreDocument`].
//! [`wire`] encodes versioned op batches.

mod apply;
pub mod coalesce;
#[doc(hidden)]
pub mod diff;
mod op;
pub mod pipeline;
pub mod refdes;
pub mod repair;
mod revs;
pub mod schematic;
mod touched;
pub mod undo;
pub mod wire;
pub mod writers;

pub use apply::{apply, apply_lww, with_batches, Applied, ApplyError, VersionCheck};
pub use diff::diff;
pub use op::{Change, DocKind, Document, Intent, Op, Refusal, RegSlot, Rev};
pub use revs::Revs;
pub use touched::Touched;
pub const MAX_TX_BYTES: usize = 1024 * 1024;
