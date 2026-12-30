use crate::ops::{repair::Notes, Intent};
use uuid::Uuid;

/// The wire envelope around a transaction's ops (`{"format":3,"doc":
/// "schematic","ops":[` and `]}`), with room to spare. Each op adds a comma,
/// counted with the op.
pub const ENVELOPE_BYTES: usize = 64;

/// A transaction the account refused, or applied with notes, kept for the
/// person.
#[derive(Clone, Debug, PartialEq)]
pub struct Refusal {
    pub client_seq: i64,
    /// Why it was refused; empty for an applied-with-notes row (state 3).
    pub reason: String,
    /// What the account did to it so it could apply; `None` for a refusal.
    pub notes: Option<Notes>,
    pub intent: Intent,
    /// Net identified from the retained transaction, even if it never landed.
    pub refused_net: Option<Uuid>,
}
