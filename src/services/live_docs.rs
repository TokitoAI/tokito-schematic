use crate::ops::repair::Notes;
use crate::ops::{DocKind, Document, Op};
use std::sync::Arc;
use uuid::Uuid;

/// What the account did to one of this client's own transactions, told to
/// the person: it changed the transaction so it could apply (`notes`), or
/// refused it because a name was taken (`refused_name`: the part it is
/// taken by, and the name that was typed).
#[derive(Clone, Debug, PartialEq)]
pub struct LiveNote {
    /// Set when the status keeps it: later notes have larger values.
    pub seq: u64,
    pub doc: DocKind,
    pub client_seq: i64,
    pub notes: Notes,
    /// When the transaction was queued.
    pub made_at: std::time::SystemTime,
    pub refused_name: Option<(Uuid, String)>,
}

/// The refusal reason `name_taken: <part id> <typed name>` as `(part id,
/// typed name)`.
pub fn parse_name_taken(reason: &str) -> Option<(Uuid, String)> {
    let (net, typed) = reason.strip_prefix("name_taken: ")?.split_once(' ')?;
    Some((net.parse().ok()?, typed.to_owned()))
}

/// This replica's copies of the document: the confirmed one (the server's at
/// the confirmed seq) and the local one the person sees. The editor
/// implements it in place (T2.5, `SchematicEditor`); the fake implements it
/// in memory. Its confirmed copy must start at the seq loaded from the outbox.
pub trait Replica<D: Document> {
    /// A transaction committed at `seq`, in seq order; `mine` when this
    /// client sent it and the account stored it as sent (the local copy
    /// already has it). One of its own stored differently comes as not
    /// `mine`, with no `actor`, and a rebase follows. `false` when the
    /// confirmed copy could not take it and skipped it, left as it was: the
    /// server doesn't validate ops yet, and every replica skips the same
    /// ones, so they all still agree (cloud sync T2.2). `actor`: who made
    /// it, when known. `sent`: for one of its own stored differently, what
    /// this client sent, when known; only what differs from it lands.
    /// `notes`: for one of its own the account stored differently, what the
    /// account said it did (the entry's notes), when it says; `None`
    /// otherwise.
    fn apply_confirmed(&mut self, tx: Confirm<D>) -> Result<bool, String>;
    /// Start again from a snapshot at `seq`.
    fn reset_confirmed(&mut self, seq: i64, snapshot: D);
    /// The confirmed copy with its seq, shared: the connection stores it as
    /// the base the confirmed log builds on (only when the stored confirmed
    /// seq is that seq), encoding it off the replica's thread. Asked for on
    /// a first connection and when the log is due to fold.
    fn confirmed_copy(&self) -> Result<(i64, Arc<D>), String>;
    /// How far the outbox holds the local writes, read before the pending
    /// transactions are, and handed back to [`Self::rebase`] with them.
    fn queued_mark(&self) -> u64;
    /// The local document is the confirmed one with `pending`, this
    /// client's unanswered transactions, on top, oldest first, and the local
    /// writes after `queued_mark`.
    fn rebase(&mut self, pending: Vec<Vec<Op<D>>>, queued_mark: u64);
    /// What the local document holds beyond the confirmed one with
    /// `pending` on top: the changes a queue cleared at its cap lost. The
    /// replica counts them as queued from then on.
    fn unqueued(&mut self, pending: &[Vec<Op<D>>]) -> Vec<Op<D>>;
    /// Whether the local document must be rebuilt after the confirms so
    /// far, even if each was this client's own stored as sent: the replica
    /// found one its local document does not hold as sent (the editor: a
    /// landing repaired a wire it writes). The connection then rebases.
    fn rebase_due(&self) -> bool {
        false
    }
}

/// One committed transaction for the replica's confirmed copy.
#[derive(Clone, Debug)]
pub struct Confirm<D: Document> {
    pub seq: i64,
    /// This client's own, stored as it was sent ([`Replica::apply_confirmed`]).
    pub mine: bool,
    /// The account that made it (`actor_user`), when the server says.
    /// Only another client's change uses it: the glow names them.
    pub actor: Option<Uuid>,
    /// What this client sent, when this is one of its own the account
    /// stored differently and the send is known (`None` otherwise): only
    /// what differs lands. A BOM or board knows it on any connection until
    /// the copy lands, a schematic only on the one that sent it.
    pub sent: Option<Vec<Op<D>>>,
    /// For one of its own the account stored differently, what the account
    /// said it did (the entry's notes), when it says; `None` otherwise
    /// ([`Replica::apply_confirmed`]).
    pub notes: Option<Notes>,
    pub ops: Vec<Op<D>>,
}
