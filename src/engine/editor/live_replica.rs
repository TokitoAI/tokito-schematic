//! Cloud sync T2.5 (tokito#1421): the bookkeeping that lets the account's
//! committed changes land in the open editor in place.
//!
//! The editor's document is the *confirmed* copy (the server's, at the
//! confirmed seq) with this client's unanswered writes on top. This module
//! keeps the confirmed copy and two sets of marks, each a clock per object
//! and register:
//!
//! - **local**: what this editor wrote and the server has not yet answered.
//!   A remote write to a register with a local write does not land: the local
//!   write reaches the server later and wins there ("the latest arrival
//!   wins"). A remote delete does land over local writes ("a delete beats a
//!   concurrent edit"): the local write stays queued, is refused, and is kept
//!   in history. The exception is an object with local writes the outbox does
//!   not hold yet; its delete waits for the next save to queue them.
//!
//! Who wrote a register last, for undo, is the core's journal (doc-ops
//! `undo`); a landing reaches it through `EditorCore::finish_landing`.
//!
//! A confirmed change from someone else makes a landing due; once the editor
//! is idle it lands as the difference between the editor's document and the
//! confirmed copy, each op through `fate`. The frame only starts a landing
//! and swaps its result in: the difference, the merge, its validation, the
//! connectivity and the re-projection are prepared off the frame from a
//! `LandingBasis`, and a result whose basis changed meanwhile (anything
//! but a confirm bumps `LiveReplica::generation`) is not installed. A
//! third set of marks, **unlanded**, keeps what those changes wrote until
//! they land, so the requeue of a marked design never sends them back as
//! this editor's writes.
//!
//! Which local writes are unanswered is re-read at every connection round
//! (`LiveReplica::rebase`): those in the outbox's pending transactions, and
//! those the outbox does not hold yet, by clock. A save that queued its
//! edits moves that clock (`LiveReplica::queued`); one that could only
//! mark the design freezes it until the requeue
//! (`LiveReplica::requeued`).

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::core::CoreDocument;
use crate::ops::schematic::{synced_projection, SchematicKey, SchematicOp, SchematicReg};
use crate::ops::{apply, Document, Op, VersionCheck};

/// Objects whose unlanded remote writes are remembered. Past this the next
/// requeue keeps only what this editor's own marks hold.
pub const MAX_UNLANDED_MARKS: usize = 65_536;

/// One register of one object: its wire name and, for a map register, the
/// entry.
type Reg = (&'static str, Option<String>);

fn reg_of(reg: &SchematicReg) -> Reg {
    let slot = CoreDocument::reg_slot(reg);
    (slot.name, slot.entry.map(str::to_owned))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Whole {
    /// Created here (a new object, or one an undo brought back): it holds
    /// against a delete, since it reaches the server after it.
    Created,
    /// Replaced or re-created whole.
    Written,
    Deleted,
}

/// The writes one side made to one object, each with its clock.
#[derive(Clone, Debug, Default, PartialEq)]
struct Mark {
    whole: Option<(Whole, u64)>,
    regs: BTreeMap<Reg, u64>,
}

impl Mark {
    fn latest(&self) -> u64 {
        let whole = self.whole.map_or(0, |(_, at)| at);
        self.regs.values().copied().fold(whole, u64::max)
    }

    /// Does this side hold a value for what `op` writes?
    fn holds(&self, op: &SchematicOp) -> bool {
        match op {
            Op::Set { reg, .. } => self.whole.is_some() || self.regs.contains_key(&reg_of(reg)),
            Op::Put { .. } | Op::Delete { .. } => true,
        }
    }
}

/// Marks per object.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Marks(BTreeMap<SchematicKey, Mark>);

impl Marks {
    /// Record that `op` was written at `clock`.
    fn note(&mut self, op: &SchematicOp, clock: u64) {
        let mark = self.0.entry(op.key().clone()).or_default();
        match op {
            Op::Put { base_rev: None, .. } => {
                mark.whole = Some((Whole::Created, clock));
                mark.regs.clear();
            }
            Op::Put { .. } => {
                let kind = match mark.whole {
                    Some((Whole::Created, _)) => Whole::Created,
                    _ => Whole::Written,
                };
                mark.whole = Some((kind, clock));
                mark.regs.clear();
            }
            Op::Set { reg, .. } => {
                mark.regs.insert(reg_of(reg), clock);
            }
            Op::Delete { .. } => {
                mark.whole = Some((Whole::Deleted, clock));
                mark.regs.clear();
            }
        }
    }

    /// Record a write of all of `key`, known by object only (an unlanded
    /// mark: no clock).
    fn note_whole(&mut self, key: SchematicKey) {
        let mark = self.0.entry(key).or_default();
        mark.whole = Some((Whole::Written, 0));
        mark.regs.clear();
    }

    fn get(&self, key: &SchematicKey) -> Option<&Mark> {
        self.0.get(key)
    }

    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    /// Both sides' writes, the later of each.
    fn merge(&mut self, other: Marks) {
        for (key, theirs) in other.0 {
            let mine = self.0.entry(key).or_default();
            if theirs.whole.map(|(_, at)| at) > mine.whole.map(|(_, at)| at) {
                mine.whole = theirs.whole;
            }
            for (reg, at) in theirs.regs {
                let slot = mine.regs.entry(reg).or_insert(at);
                *slot = (*slot).max(at);
            }
        }
    }
}

/// What becomes of one remote op on the editor's document.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Fate {
    /// Apply it.
    Land,
    /// The local copy holds this register: its write reaches the server
    /// later and wins there.
    Hold,
    /// Not now: the object has writes the outbox does not hold yet, or it is
    /// not where the op expects it. Retried at the next rebuild.
    Wait,
    /// Already true here.
    Gone,
}

/// The fate of `op`, given whether its object is in the editor's document
/// (`present`), this editor's unanswered writes `local`
/// and the clock up to which the outbox holds them.
pub(crate) fn fate(op: &SchematicOp, present: bool, local: &Marks, queued_through: u64) -> Fate {
    let mark = local.get(op.key());
    match op {
        Op::Delete { .. } => match mark {
            _ if !present => Fate::Gone,
            None => Fate::Land,
            // Created (or brought back) here after the delete: this arrives
            // last.
            Some(Mark {
                whole: Some((Whole::Created, _)),
                ..
            }) => Fate::Hold,
            Some(mark) if mark.latest() > queued_through => Fate::Wait,
            Some(_) => Fate::Land,
        },
        Op::Put { base_rev: None, .. } => match mark {
            // Only writes to what already existed (registers, or a whole
            // replace), to an object the document lacks: the outbox's, under
            // a delete that landed. The account applies them to this create,
            // so it lands with them ([`LiveReplica::orphaned`]).
            Some(Mark {
                whole: None | Some((Whole::Written, _)),
                ..
            }) if !present => Fate::Land,
            Some(_) => Fate::Hold,
            None => Fate::Land,
        },
        Op::Put { .. } | Op::Set { .. } => match mark {
            Some(mark) if mark.holds(op) => Fate::Hold,
            _ if !present => Fate::Wait,
            _ => Fate::Land,
        },
    }
}

/// Who wrote a change still waiting to land.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Who {
    /// A teammate's account (or this account on another computer).
    By(uuid::Uuid),
    /// This editor's own write that the server rewrote (a renumbered
    /// create): not a teammate's change, so it neither glows nor counts
    /// against this editor's undo.
    Mine,
}

/// How a confirmed change names who made what it writes.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Names<'a> {
    /// Someone else's transaction; `None` when the server named no one.
    Author(Option<uuid::Uuid>),
    /// What the server changed in this client's own transaction: an
    /// object `named` lists takes that name (a `By` only where no name is
    /// waiting); any other keeps a teammate's name already on it when
    /// `keep_others`, or loses it.
    Own {
        named: &'a BTreeMap<SchematicKey, Who>,
        keep_others: bool,
    },
}

/// What one landing did.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Landed {
    /// Objects the landing changed, in op order, each once. This editor's own
    /// writes the server rewrote (a renumbered create) change in place and
    /// are not listed.
    pub changed: Vec<SchematicKey>,
    /// The sheets the changed objects were on, before or after.
    pub sheets: std::collections::BTreeSet<crate::core::SheetId>,
    /// Something not on one sheet changed: the sheets themselves, their
    /// order, a net or a library symbol.
    pub document_wide: bool,
    /// Who made each changed object, for those the account named. An
    /// object missing here was changed by someone unknown.
    pub by: BTreeMap<SchematicKey, uuid::Uuid>,
}

impl Landed {
    /// What `ops` changed: each object once, in op order, with no names yet.
    /// `sheets_before` are the sheets the ops' objects were on before them
    /// ([`sheets_holding`]); `after` is the document with them landed.
    pub(crate) fn of(
        ops: &[SchematicOp],
        sheets_before: std::collections::BTreeSet<crate::core::SheetId>,
        after: &CoreDocument,
    ) -> Self {
        let mut landed = Self {
            sheets: sheets_before,
            ..Self::default()
        };
        let mut seen: std::collections::HashSet<&SchematicKey> = std::collections::HashSet::new();
        for op in ops {
            let key = op.key();
            if seen.insert(key) {
                landed.changed.push(key.clone());
            }
            landed.sheets.extend(sheet_of(after, key));
            landed.document_wide |= matches!(
                key,
                SchematicKey::Document
                    | SchematicKey::Sheet(_)
                    | SchematicKey::Net(_)
                    | SchematicKey::EmbeddedSymbol(_)
            );
        }
        landed
    }

    /// Whether the canvas showing `sheet` must be redrawn from the core.
    pub fn shows_on(&self, sheet: &str) -> bool {
        self.document_wide || self.sheets.iter().any(|id| id.as_str() == sheet)
    }
}

/// The sheets the objects `ops` write are on in `doc`.
pub(crate) fn sheets_holding(
    doc: &CoreDocument,
    ops: &[SchematicOp],
) -> std::collections::BTreeSet<crate::core::SheetId> {
    ops.iter()
        .filter_map(|op| sheet_of(doc, op.key()))
        .collect()
}

/// The sheet `key`'s object is on in `doc`; `None` for objects not on a
/// sheet (or not in `doc`).
pub(crate) fn sheet_of(doc: &CoreDocument, key: &SchematicKey) -> Option<crate::core::SheetId> {
    doc.sheets
        .iter()
        .find(|(_, sheet)| match key {
            SchematicKey::Symbol(id) => sheet.symbols.contains_key(id),
            SchematicKey::Node(id) => sheet.nodes.contains_key(id),
            SchematicKey::WirePath(id) => sheet.wire_paths.contains_key(id),
            SchematicKey::Label(id) => sheet.labels.contains_key(id),
            SchematicKey::PowerPort(id) => sheet.power_ports.contains_key(id),
            SchematicKey::NoConnect(id) => sheet.no_connects.contains_key(id),
            SchematicKey::Text(id) => sheet.text_items.contains_key(id),
            SchematicKey::Bus(id) => sheet.buses.contains_key(id),
            SchematicKey::SheetSymbol(id) => sheet.sheet_symbols.contains_key(id),
            SchematicKey::HierarchicalPort(id) => sheet.hierarchical_ports.contains_key(id),
            SchematicKey::BusPath(id) => sheet.bus_paths.contains_key(id),
            SchematicKey::BusEntry(id) => sheet.bus_entries.contains_key(id),
            SchematicKey::Artwork(id) => sheet.artwork.contains_key(id),
            SchematicKey::Document
            | SchematicKey::Sheet(_)
            | SchematicKey::Net(_)
            | SchematicKey::EmbeddedSymbol(_) => false,
        })
        .map(|(id, _)| id.clone())
}

/// The canvas ids of `key`'s object on `sheet`: its own id, a wire path's edge
/// ids, none when the object is not on `sheet` or is not drawn on the canvas.
pub(crate) fn canvas_ids_on(sheet: &crate::core::Sheet, key: &SchematicKey) -> Vec<uuid::Uuid> {
    use SchematicKey as K;
    match key {
        K::Symbol(id) if sheet.symbols.contains_key(id) => vec![id.into_uuid()],
        K::WirePath(id) => sheet
            .wire_paths
            .get(id)
            .map(|path| path.edges.keys().map(|edge| edge.into_uuid()).collect())
            .unwrap_or_default(),
        K::Label(id) if sheet.labels.contains_key(id) => vec![id.into_uuid()],
        K::PowerPort(id) if sheet.power_ports.contains_key(id) => vec![id.into_uuid()],
        K::Text(id) if sheet.text_items.contains_key(id) => vec![id.into_uuid()],
        K::NoConnect(id) if sheet.no_connects.contains_key(id) => vec![id.into_uuid()],
        K::SheetSymbol(id) if sheet.sheet_symbols.contains_key(id) => vec![id.into_uuid()],
        K::HierarchicalPort(id) if sheet.hierarchical_ports.contains_key(id) => {
            vec![id.into_uuid()]
        }
        _ => Vec::new(),
    }
}

/// The replica state of one editor core while live documents are on.
#[derive(Clone, Debug)]
pub struct LiveReplica {
    /// Shared with a landing being prepared (`LandingBasis`) until it has
    /// planned; a confirm writes through [`Arc::make_mut`], which copies it
    /// only while it is shared.
    pub(crate) confirmed: Arc<CoreDocument>,
    pub(crate) seq: i64,
    /// Ticks whenever what a landing would do changes, other than by a
    /// confirm: a local write, a save, a rebase that changes the local
    /// marks, a reset, a landing. A landing prepared at another generation
    /// is not installed.
    pub(crate) generation: u64,
    /// Ticks once per local commit and once per landing.
    pub(crate) clock: u64,
    /// Local writes up to this clock are in the outbox (or its marked
    /// difference).
    pub(crate) queued_through: u64,
    /// While a save could only mark the design, the clock the outbox held
    /// before it: the rebase keeps every local write after it until the
    /// next requeue queues the difference.
    pub(crate) marked_from: Option<u64>,
    pub(crate) local: Marks,
    /// What confirmed changes from others wrote that has not landed yet.
    pub(crate) unlanded: Marks,
    /// `unlanded` outgrew its cap, or a snapshot replaced the confirmed
    /// copy: everything not held by a local mark counts as unlanded.
    pub(crate) unlanded_all: bool,
    /// Who made each unlanded change from someone else, the latest per
    /// object, with the seq it was confirmed at, so a landing names only
    /// what it brings in (cloud sync T3.3). Cleared with `unlanded`; empty
    /// while `unlanded_all` (nobody is named then).
    /// `Who::Mine` for this editor's own write the server rewrote.
    pub(crate) unlanded_by: BTreeMap<SchematicKey, (Who, i64)>,
    /// The author of each change from others confirmed and not landed yet,
    /// by seq: `None` when the server named no one, or when an own
    /// transaction it rewrote has an object its notes do not name. A landing
    /// that brings one author's changes and no unknown one names that author
    /// for everything it changed that has no name of its own (cloud sync
    /// E6b). Cleared with `unlanded_by`.
    pub(crate) unlanded_authors: BTreeMap<i64, Option<uuid::Uuid>>,
    /// The editor's document holds every change confirmed up to this seq,
    /// except where this editor's own writes hold a register: set by a
    /// landing that left nothing waiting. A save records it, so a design
    /// reopened marked can tell what its saved document lacks from what this
    /// editor wrote (tokito#1462). `None` until such a landing.
    pub(crate) landed_seq: Option<i64>,
    /// The editor's document must be rebuilt from the confirmed copy: a
    /// change from someone else was confirmed, an op had to wait, or the
    /// local writes were re-read.
    pub(crate) stale: bool,
    /// A confirm that is not this client's own, stored as sent, or one of
    /// its own the document does not hold as sent (a landing repaired a
    /// wire it writes), waits for the connection's rebase: no landing runs
    /// in between, so it never reads marks that still describe the writes
    /// the confirm answered.
    pub(crate) rebase_due: bool,
    /// The last rebuild could not land everything; it is retried once
    /// something changes (a commit, a save, a confirmed change), not every
    /// frame.
    pub(crate) parked: bool,
    /// The objects a landing repaired (wire ends freed or no-connects
    /// deleted because what they were anchored to is gone), each with the
    /// wire path or no-connect whose own write holds it. The repair reaches
    /// the server with this client's own write of that wire, so while that
    /// write is unanswered a later landing holds them rather than undoing the
    /// repair (the wire's own mark holds the wire; the free nodes the repair
    /// made have none). Once it is answered (confirmed or refused), the
    /// confirmed copy has the truth and a rebase lets go of them. An entry
    /// whose holder has no mark of this client's (a repair with no cause) is
    /// let go at the next rebase too.
    pub(crate) repaired: BTreeMap<SchematicKey, SchematicKey>,
    /// The outbox's unanswered writes to objects that already exist (register
    /// `Set`s and whole replaces), by object and in outbox order, as of the
    /// last rebase. Someone else's delete may land under them and their undo
    /// create the object again before they arrive; the account then applies
    /// them to that create, so a landing that brings it in applies them too.
    /// Kept for every object, not only those the document lacks at the
    /// rebase: a landing prepared before the rebase may install the delete
    /// after it.
    pub(crate) orphaned: Arc<BTreeMap<SchematicKey, Vec<SchematicOp>>>,
}

impl LiveReplica {
    pub(crate) fn new(confirmed: &CoreDocument, seq: i64) -> Self {
        Self {
            confirmed: Arc::new(synced_projection(confirmed)),
            seq,
            generation: 0,
            clock: 0,
            queued_through: 0,
            marked_from: None,
            local: Marks::default(),
            unlanded: Marks::default(),
            unlanded_all: false,
            unlanded_by: BTreeMap::new(),
            unlanded_authors: BTreeMap::new(),
            landed_seq: None,
            // The first rebuild waits for the connection's first rebase:
            // only it knows which queued writes are still unanswered.
            stale: false,
            rebase_due: false,
            parked: false,
            repaired: BTreeMap::new(),
            orphaned: Arc::default(),
        }
    }

    pub fn confirmed(&self) -> &CoreDocument {
        &self.confirmed
    }

    pub fn seq(&self) -> i64 {
        self.seq
    }

    /// The local clock up to which the outbox holds this editor's writes.
    pub fn queued_through(&self) -> u64 {
        self.queued_through
    }

    /// The seq up to which the editor's document holds every confirmed
    /// change ([`Self::landed_seq`]).
    pub fn landed_seq(&self) -> Option<i64> {
        self.landed_seq
    }

    /// Whether remote changes wait to land.
    pub fn waiting(&self) -> bool {
        self.stale && !self.parked && !self.rebase_due
    }

    /// The clock up to which the outbox holds this editor's writes, for a
    /// rebase: read it before reading the pending transactions, so a save
    /// that commits in between is never counted as answered.
    pub fn queued_mark(&self) -> u64 {
        self.marked_from
            .map_or(self.queued_through, |from| from.min(self.queued_through))
    }

    /// Record a local commit's ops.
    pub(crate) fn note_local(&mut self, ops: &[SchematicOp]) {
        self.generation += 1;
        self.clock += 1;
        self.parked = false;
        for op in ops {
            self.local.note(op, self.clock);
        }
    }

    /// Someone else's change was confirmed: it lands once the editor is
    /// idle, and until then the requeue must not send it back. `names`: who
    /// made what it writes ([`Names`]).
    pub(crate) fn remote_confirmed(&mut self, ops: &[SchematicOp], seq: i64, names: Names<'_>) {
        self.stale = true;
        self.parked = false;
        if self.unlanded_all {
            return;
        }
        let mut unknown = false;
        for op in ops {
            self.unlanded.note(op, 0);
            let key = op.key();
            match names {
                Names::Author(Some(user)) => {
                    if let Some(&(Who::Mine, mine_seq)) = self.unlanded_by.get(key) {
                        self.unlanded_authors.insert(mine_seq, None);
                    }
                    self.unlanded_by.insert(key.clone(), (Who::By(user), seq));
                }
                Names::Author(None) => {
                    self.unlanded_by.remove(key);
                }
                Names::Own { named, keep_others } => match named.get(key) {
                    Some(Who::Mine) => {
                        self.unlanded_by.insert(key.clone(), (Who::Mine, seq));
                    }
                    Some(&Who::By(user)) => {
                        self.unlanded_by
                            .entry(key.clone())
                            .or_insert((Who::By(user), seq));
                    }
                    None => {
                        unknown = true;
                        if !keep_others {
                            self.unlanded_by.remove(key);
                        }
                    }
                },
            }
        }
        match names {
            Names::Author(by) => {
                self.unlanded_authors.insert(seq, by);
            }
            Names::Own { .. } if unknown => {
                self.unlanded_authors.insert(seq, None);
            }
            Names::Own { .. } => {}
        }
        if self.unlanded.len() > MAX_UNLANDED_MARKS {
            self.unlanded = Marks::default();
            self.unlanded_by.clear();
            self.unlanded_authors.clear();
            self.unlanded_all = true;
        }
    }

    /// What `keys` name counts as unlanded, known by object only: a
    /// landing's repair the confirmed copy does not hold (conv-F2). A
    /// requeue before the next landing never sends it back as this editor's
    /// write, and that landing brings in the confirmed copy's.
    pub(crate) fn unlanded_objects(&mut self, keys: impl IntoIterator<Item = SchematicKey>) {
        if self.unlanded_all {
            return;
        }
        for key in keys {
            self.unlanded.note_whole(key);
        }
        if self.unlanded.len() > MAX_UNLANDED_MARKS {
            self.unlanded = Marks::default();
            self.unlanded_by.clear();
            self.unlanded_authors.clear();
            self.unlanded_all = true;
        }
    }

    /// The document was opened from a saved document that lacks what
    /// `lacks` writes: changes confirmed after its save, which never landed
    /// in it. They count as unlanded, so the requeue never sends the saved
    /// document's older values back as this editor's writes, and the next
    /// landing brings them in. `None`: what it lacks is not known (the stored
    /// log no longer reaches back to the save), so everything not held by a
    /// local write counts as unlanded.
    pub(crate) fn lacking(&mut self, lacks: Option<&[Vec<SchematicOp>]>) {
        self.generation += 1;
        let Some(lacks) = lacks else {
            self.unlanded = Marks::default();
            self.unlanded_by.clear();
            self.unlanded_authors.clear();
            self.unlanded_all = true;
            return;
        };
        for op in lacks.iter().flatten() {
            self.unlanded.note(op, 0);
        }
        if lacks.iter().any(|ops| !ops.is_empty()) {
            self.unlanded_authors.insert(self.seq, None);
        }
        if self.unlanded.len() > MAX_UNLANDED_MARKS {
            self.unlanded = Marks::default();
            self.unlanded_by.clear();
            self.unlanded_authors.clear();
            self.unlanded_all = true;
        }
    }

    /// A save marked the design instead of queueing its edits.
    pub(crate) fn marked(&mut self) {
        self.generation += 1;
        let from = self.queued_mark();
        self.marked_from = Some(from);
    }

    /// The requeue queued the difference: every local write so far is in
    /// the outbox now.
    pub(crate) fn requeued(&mut self, ops: &[SchematicOp]) {
        self.generation += 1;
        // The diff can include writes without a local mark, such as deletes
        // of nodes from an earlier, now confirmed transaction. Hold those
        // writes too, so a landing cannot undo them before they are answered.
        for op in ops {
            self.local.note(op, self.clock);
        }
        self.marked_from = None;
        self.queued_through = self.clock;
        self.parked = false;
    }

    /// Whether the requeue must leave out `op` (turning the confirmed copy
    /// into the editor's document): it would write back over a change from
    /// someone else that has not landed yet, and no local write holds it.
    pub(crate) fn unlanded_in_the_way(&self, op: &SchematicOp) -> bool {
        if self.local.get(op.key()).is_some_and(|mark| mark.holds(op)) {
            return false;
        }
        self.unlanded_all
            || self.unlanded.get(op.key()).is_some_and(|mark| match op {
                Op::Set { .. } => mark.holds(op),
                Op::Put { .. } | Op::Delete { .. } => true,
            })
    }

    /// Re-read which local writes are unanswered: those in `pending` (the
    /// outbox's unanswered transactions) and those the outbox does not hold
    /// yet. Anything else was answered, so the confirmed copy has the truth.
    pub(crate) fn rebase(&mut self, pending: &[Vec<SchematicOp>], queued_through: u64) {
        let mut local = Marks::default();
        let mut orphaned: BTreeMap<SchematicKey, Vec<SchematicOp>> = BTreeMap::new();
        for ops in pending {
            for op in ops {
                local.note(op, 0);
                match op {
                    Op::Set { reg, .. } => {
                        let writes = orphaned.entry(op.key().clone()).or_default();
                        // A later write of the same register supersedes it.
                        let slot = reg_of(reg);
                        writes.retain(
                            |was| !matches!(was, Op::Set { reg: r, .. } if reg_of(r) == slot),
                        );
                        writes.push(op.clone());
                    }
                    Op::Put {
                        base_rev: Some(_), ..
                    } => {
                        // A whole replace supersedes everything before it.
                        orphaned.insert(op.key().clone(), vec![op.clone()]);
                    }
                    // A create or delete here marks the object Created or
                    // Deleted, which holds a create from elsewhere anyway.
                    Op::Put { base_rev: None, .. } | Op::Delete { .. } => {
                        orphaned.remove(op.key());
                    }
                }
            }
        }
        if orphaned != *self.orphaned {
            self.orphaned = Arc::new(orphaned);
            self.generation += 1;
        }
        for (key, mark) in &self.local.0 {
            let unqueued = Mark {
                whole: mark.whole.filter(|(_, at)| *at > queued_through),
                regs: mark
                    .regs
                    .iter()
                    .filter(|(_, at)| **at > queued_through)
                    .map(|(reg, at)| (reg.clone(), *at))
                    .collect(),
            };
            if unqueued.whole.is_none() && unqueued.regs.is_empty() {
                continue;
            }
            let into = local.0.entry(key.clone()).or_default();
            if unqueued.whole.is_some() {
                into.whole = unqueued.whole;
                into.regs.clear();
            }
            into.regs.extend(unqueued.regs);
        }
        // The connection rebases at every round with a change from someone
        // else; one that leaves the marks as they were changes no landing.
        if local != self.local {
            self.local = local;
            self.generation += 1;
        }
        // A repair whose wire write was answered (or refused) is the
        // confirmed copy's to settle now.
        let local = &self.local;
        self.repaired.retain(|_, wire| local.get(wire).is_some());
        self.stale = true;
        self.rebase_due = false;
        self.parked = false;
    }

    /// What a landing reads, taken on the frame so that it can be
    /// prepared off it: the confirmed copy is shared, not copied.
    pub(crate) fn basis(&self) -> LandingBasis {
        LandingBasis {
            confirmed: Arc::clone(&self.confirmed),
            local: self.local.clone(),
            queued_mark: self.queued_mark(),
            repaired: self.repaired.clone(),
            orphaned: Arc::clone(&self.orphaned),
            generation: self.generation,
            seq: self.seq,
        }
    }

    /// A landing happened. `waits`: some ops could not land, so a rebuild
    /// stays due, parked until something changes. `newer`: changes were
    /// confirmed after the landing was planned; they still wait, and so do
    /// their unlanded marks.
    pub(crate) fn landed(&mut self, waits: bool, newer: bool) {
        self.generation += 1;
        self.clock += 1;
        if newer {
            self.stale = true;
            self.parked = false;
        } else {
            self.stale = waits;
            self.parked = waits;
            if !waits {
                self.unlanded = Marks::default();
                self.unlanded_by.clear();
                self.unlanded_authors.clear();
                self.unlanded_all = false;
                self.landed_seq = Some(self.seq);
            }
        }
    }

    /// Nothing could land; retry once something changes.
    pub(crate) fn park(&mut self) {
        self.generation += 1;
        self.stale = true;
        self.parked = true;
    }

    /// The outbox now holds every local write up to `clock`.
    pub(crate) fn queued(&mut self, clock: u64) {
        if clock > self.queued_through {
            self.generation += 1;
            self.queued_through = clock;
            self.parked = false;
        }
    }

    /// This replica moves to a copy of its core that replaced it (a routed
    /// chat apply). The copy's own writes come with `copy` (its journal comes
    /// with the copy's core); its document never saw what landed here
    /// meanwhile, so it is rebuilt from the confirmed copy at the next
    /// landing.
    pub(crate) fn absorb(&mut self, copy: LiveReplica) {
        // The copy's clock forked from this one: its writes are renumbered
        // above both, so no save drained from this core before the swap
        // (whose clock is on this timeline) counts them as queued.
        self.clock = self.clock.max(copy.clock) + 1;
        let at = self.clock;
        let mut theirs = copy.local;
        for mark in theirs.0.values_mut() {
            if let Some((_, clock)) = &mut mark.whole {
                *clock = at;
            }
            for clock in mark.regs.values_mut() {
                *clock = at;
            }
        }
        self.local.merge(theirs);
        self.generation += 1;
        // The copy's document holds what had landed when it was taken.
        self.landed_seq = copy.landed_seq;
        self.unlanded_authors.insert(self.seq, None);
        self.stale = true;
        self.parked = false;
    }

    /// Whether this editor created `key` and the account has not yet
    /// answered.
    pub(crate) fn created(&self, key: &SchematicKey) -> bool {
        matches!(
            self.local.get(key),
            Some(Mark {
                whole: Some((Whole::Created, _)),
                ..
            })
        )
    }

    /// Apply a committed transaction to the confirmed copy. Seqs at or below
    /// the confirmed one were applied already and are skipped, so a
    /// connection that failed mid-page can replay it.
    pub(crate) fn confirm(&mut self, seq: i64, ops: Vec<SchematicOp>) -> Result<Confirmed, String> {
        if seq <= self.seq {
            return Ok(Confirmed::Before);
        }
        // As the server applied it: a delete of what is already gone is
        // done, not refused. A transaction the copy cannot take (two first
        // uploads of one design, or a write to what someone deleted) is one
        // the server's validators refuse; until they run there, every
        // replica skips it the same way, so all of them still agree
        // (cloud sync T2.2). `apply` leaves the copy as it was.
        let applied = apply(
            crate::engine::editor::core_runtime::writable(&mut self.confirmed),
            ops,
            VersionCheck::LastWriterWins(&crate::ops::Revs::new()),
            u64::try_from(seq).unwrap_or(0),
        );
        self.seq = seq;
        match applied {
            Ok(applied) => Ok(Confirmed::Applied(applied)),
            Err(error) => {
                tracing::warn!(seq, %error, "live docs: skipped a transaction the confirmed copy cannot take");
                Ok(Confirmed::Skipped)
            }
        }
    }

    pub(crate) fn reset(&mut self, seq: i64, snapshot: CoreDocument) {
        self.confirmed = Arc::new(synced_projection(&snapshot));
        self.seq = seq;
        self.generation += 1;
        // What the snapshot changed is not known op by op.
        self.unlanded = Marks::default();
        self.unlanded_by.clear();
        self.unlanded_authors.clear();
        self.unlanded_all = true;
        self.stale = true;
        self.parked = false;
    }
}

/// What a landing reads from the replica ([`LiveReplica::basis`]).
#[derive(Clone, Debug)]
pub(crate) struct LandingBasis {
    pub(crate) confirmed: Arc<CoreDocument>,
    local: Marks,
    queued_mark: u64,
    repaired: BTreeMap<SchematicKey, SchematicKey>,
    orphaned: Arc<BTreeMap<SchematicKey, Vec<SchematicOp>>>,
    pub(crate) generation: u64,
    pub(crate) seq: i64,
}

impl LandingBasis {
    /// The ops to land now: the difference between `doc` and the confirmed
    /// copy, each with its fate on `doc`.
    pub(crate) fn plan(&self, doc: &CoreDocument) -> Plan {
        // Landed ops apply unchecked and only their keys and kinds are kept,
        // so no base revision is needed.
        #[cfg(test)]
        crate::engine::editor::core_runtime::whole_document_work::note();
        let ops = crate::ops::diff(doc, &self.confirmed, &crate::ops::Revs::new());
        let mut plan = Plan {
            ops: Vec::with_capacity(ops.len()),
            waits: false,
            carried: Vec::new(),
        };
        // Whether each object is in the document once the ops planned so far
        // land (a sheet's create comes before what is on it).
        let mut planned: BTreeMap<SchematicKey, bool> = BTreeMap::new();
        for op in ops {
            let present = planned
                .get(op.key())
                .copied()
                .unwrap_or_else(|| doc.contains(op.key()));
            // A repair is held while this editor's own write of its wire is
            // unanswered (a rebase lets go of it once answered): that write
            // brings the repair to the server. Only while the document has
            // the object: one it lacks was deleted here since (held by its
            // own mark while unanswered), and a create of it undoes nothing.
            let op_fate = if present && self.repaired.contains_key(op.key()) {
                Fate::Hold
            } else {
                fate(&op, present, &self.local, self.queued_mark)
            };
            match op_fate {
                Fate::Land => {
                    planned.insert(op.key().clone(), !matches!(op, Op::Delete { .. }));
                    // A create of what the outbox still writes: with them.
                    let orphaned = match &op {
                        Op::Put { base_rev: None, .. } if !present => self.orphaned.get(op.key()),
                        _ => None,
                    };
                    plan.ops.push(match op {
                        // Already here (a content-addressed source both
                        // sides added): write it over.
                        Op::Put {
                            key,
                            value,
                            base_rev: None,
                        } if present => Op::Put {
                            key,
                            value,
                            base_rev: Some(0),
                        },
                        op => op,
                    });
                    let start = plan.ops.len();
                    plan.ops.extend(orphaned.into_iter().flatten().cloned());
                    plan.carried.extend(start..plan.ops.len());
                }
                Fate::Hold | Fate::Gone => {}
                Fate::Wait => plan.waits = true,
            }
        }
        if let Some(order) = self.sheet_order(doc, &planned) {
            plan.ops.push(Op::Set {
                key: SchematicKey::Document,
                reg: SchematicReg::SheetOrder(order),
                base_rev: 0,
            });
        }
        plan
    }

    /// The sheet order the document must have after a landing, when it
    /// differs. Creating or deleting a sheet changes the order without an op
    /// of its own, so a sheet added here and one added elsewhere would land
    /// in arrival order, which differs per replica. The server's order wins,
    /// with this editor's unanswered new sheets after it, as they will be
    /// once they arrive; unless this editor reordered the sheets itself.
    fn sheet_order(
        &self,
        doc: &CoreDocument,
        planned: &BTreeMap<SchematicKey, bool>,
    ) -> Option<Vec<crate::core::SheetId>> {
        let reorder = Op::Set {
            key: SchematicKey::Document,
            reg: SchematicReg::SheetOrder(Vec::new()),
            base_rev: 0,
        };
        if self
            .local
            .get(&SchematicKey::Document)
            .is_some_and(|mark| mark.holds(&reorder))
        {
            return None;
        }
        let present = |id: &crate::core::SheetId| {
            planned
                .get(&SchematicKey::Sheet(id.clone()))
                .copied()
                .unwrap_or_else(|| doc.sheets.contains_key(id))
        };
        let mut order: Vec<_> = self
            .confirmed
            .sheet_order
            .iter()
            .filter(|id| present(id))
            .cloned()
            .collect();
        for id in &doc.sheet_order {
            if present(id) && !order.contains(id) {
                order.push(id.clone());
            }
        }
        (order != doc.sheet_order).then_some(order)
    }
}

/// The ops one landing applies.
#[derive(Debug)]
pub(crate) struct Plan {
    pub(crate) ops: Vec<SchematicOp>,
    /// Some op had to wait: a rebuild is due later.
    pub(crate) waits: bool,
    /// Indexes in `ops` of the outbox's writes carried with a create
    /// ([`LiveReplica::orphaned`]).
    pub(crate) carried: Vec<usize>,
}

/// What [`LiveReplica::confirm`] did with a committed transaction.
pub(crate) enum Confirmed {
    /// At or below the confirmed seq: already here.
    Before,
    Applied(crate::ops::Applied<CoreDocument>),
    /// The confirmed copy could not take it and was left as it was.
    Skipped,
}

/// The editor as the live-docs connection's replica (T2.4's
/// `crate::services::live_docs::Replica`): the confirmed copy is the core's,
/// and its changes land once the editor is idle
/// ([`crate::engine::editor::SchematicEditor::begin_remote_landing`]), never under a
/// gesture.
impl crate::services::live_docs::Replica<CoreDocument> for crate::engine::editor::SchematicEditor {
    fn apply_confirmed(
        &mut self,
        tx: crate::services::live_docs::Confirm<CoreDocument>,
    ) -> Result<bool, String> {
        self.core.apply_confirmed(tx)
    }

    fn reset_confirmed(&mut self, seq: i64, snapshot: CoreDocument) {
        self.core.reset_confirmed(seq, snapshot);
    }

    fn confirmed_copy(&self) -> Result<(i64, Arc<CoreDocument>), String> {
        let replica = self.core.replica().ok_or("no confirmed copy is kept")?;
        Ok((replica.seq(), Arc::clone(&replica.confirmed)))
    }

    fn queued_mark(&self) -> u64 {
        self.core.replica().map_or(0, LiveReplica::queued_mark)
    }

    fn rebase(&mut self, pending: Vec<Vec<SchematicOp>>, queued_mark: u64) {
        self.core.rebase(&pending, queued_mark);
    }

    fn unqueued(&mut self, pending: &[Vec<SchematicOp>]) -> Vec<SchematicOp> {
        self.core.unqueued(pending)
    }

    fn rebase_due(&self) -> bool {
        self.core
            .replica()
            .is_some_and(|replica| replica.rebase_due)
    }
}

#[cfg(test)]
#[path = "live_replica_tests/mod.rs"]
mod tests;
