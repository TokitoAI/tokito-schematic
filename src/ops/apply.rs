use crate::ops::op::{Document, Op, Refusal, Rev};
use crate::ops::revs::Revs;
use std::collections::BTreeSet;

/// How [`apply`] treats an op whose `base_rev` is not the object's current
/// version.
#[derive(Debug)]
pub enum VersionCheck<'a, K> {
    /// Do not look at versions (replaying a local edit onto a local copy).
    Skip,
    /// Refuse the whole batch (agent and system writes; model §3.7 step 3).
    Strict(&'a Revs<K>),
    /// Apply anyway, reporting the overwritten objects (a person's edit:
    /// the last writer wins, and the overlap is recorded).
    LastWriterWins(&'a Revs<K>),
}

// By hand: a derive would demand `K: Copy`, and keys own strings.
impl<K> Clone for VersionCheck<'_, K> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<K> Copy for VersionCheck<'_, K> {}

/// The result of a successful [`apply`].
pub struct Applied<D: Document> {
    /// Ops that undo this batch, in the order to apply them. Each expects
    /// `stamp`, the version this batch gives every object it writes; the
    /// inverse of a delete is a create (`base_rev: None`).
    pub inverse: Vec<Op<D>>,
    /// Objects written over a version their author had not seen, under
    /// [`VersionCheck::LastWriterWins`]. Each key at most once.
    pub overlaps: Vec<D::Key>,
    /// Every op's object, in order, with `true` where the op deleted it.
    /// Feed to [`Revs::record`] once the batch is committed.
    pub touched: Vec<(D::Key, bool)>,
}

impl<D: Document> std::fmt::Debug for Applied<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Applied")
            .field("inverse", &self.inverse)
            .field("overlaps", &self.overlaps)
            .field("touched", &self.touched)
            .finish()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ApplyError<K: std::fmt::Debug> {
    #[error("op {index} on {key:?} expected version {expected}, found {actual}")]
    Stale {
        index: usize,
        key: K,
        expected: Rev,
        actual: Rev,
    },
    #[error("op {index} on {key:?} refused: {reason}")]
    Refused {
        index: usize,
        key: K,
        reason: Refusal,
    },
}

/// Apply `ops` to `doc` in place, as one atomic batch.
///
/// Every op's target must exist (a create's must not). Under
/// [`VersionCheck::LastWriterWins`] two exceptions are reported as overlaps:
/// a create of a content-addressed object that exists replaces it (two
/// people adding the same library symbol), and a delete of an object that is
/// already gone is skipped. Values no replica can hold are refused
/// ([`Document::admit_value`]). Every op's `base_rev` is checked against the object's
/// version before the batch, so the several registers of one object a batch
/// writes all carry the same version; ops on an object this batch created
/// are not checked. On any refusal, the ops already applied are undone in
/// reverse, so `doc` is left as it was (derived ERC markers of a deleted
/// sheet excepted; they are recomputed). Applying never clones the document.
///
/// This checks shape and versions only. The editing invariants (core
/// `validate()`, resource limits, name uniqueness) are the validation
/// pipeline's job, on the result, before anything is committed.
pub fn apply<D: Document>(
    doc: &mut D,
    ops: Vec<Op<D>>,
    check: VersionCheck<'_, D::Key>,
    stamp: Rev,
) -> Result<Applied<D>, ApplyError<D::Key>> {
    let mut inverse = Vec::with_capacity(ops.len());
    let mut overlaps = Vec::new();
    let mut touched = Vec::with_capacity(ops.len());
    let mut created = BTreeSet::new();
    for (index, op) in ops.into_iter().enumerate() {
        match step(doc, op, check, stamp, &mut created, &mut overlaps, index) {
            Ok(Some((undo, key, deleted))) => {
                inverse.push(undo);
                touched.push((key, deleted));
            }
            Ok(None) => {}
            Err(error) => {
                for undo in inverse.into_iter().rev() {
                    raw(doc, undo).expect("the inverse of an applied op always applies");
                }
                return Err(error);
            }
        }
    }
    inverse.reverse();
    Ok(Applied {
        inverse,
        overlaps,
        touched,
    })
}

/// Apply `batches` to `doc` in order, last writer wins with no versions (the
/// replicas' mode). A batch that does not apply is skipped whole, as every
/// replica skips it, and the next one still applies.
pub fn apply_lww<D: Document>(doc: &mut D, batches: impl IntoIterator<Item = Vec<Op<D>>>) {
    let revs = Revs::new();
    for batch in batches {
        let _ = apply(doc, batch, VersionCheck::LastWriterWins(&revs), 0);
    }
}

/// A copy of `source` with `batches` on top, as [`apply_lww`].
pub fn with_batches<D: Document + Clone>(source: &D, batches: Vec<Vec<Op<D>>>) -> D {
    let mut doc = source.clone();
    apply_lww(&mut doc, batches);
    doc
}

/// One applied op: its inverse, its key and whether it deleted the object.
type Step<D> = (Op<D>, <D as Document>::Key, bool);

/// Check and apply one op; `None` when it was skipped as already done.
fn step<D: Document>(
    doc: &mut D,
    op: Op<D>,
    check: VersionCheck<'_, D::Key>,
    stamp: Rev,
    created: &mut BTreeSet<D::Key>,
    overlaps: &mut Vec<D::Key>,
    index: usize,
) -> Result<Option<Step<D>>, ApplyError<D::Key>> {
    let key = op.key().clone();
    let refused = |reason| ApplyError::Refused {
        index,
        key: key.clone(),
        reason,
    };
    let exists = doc.contains(&key);
    let mut op = op;
    let mut overlap = false;
    let last_writer_wins = matches!(check, VersionCheck::LastWriterWins(_));
    match (&mut op, exists) {
        (Op::Put { base_rev, .. }, true) if base_rev.is_none() => {
            let VersionCheck::LastWriterWins(revs) = check else {
                return Err(refused(Refusal::Exists));
            };
            if !D::content_addressed(&key) {
                return Err(refused(Refusal::Exists));
            }
            *base_rev = Some(revs.get(&key));
            overlap = true;
        }
        // Someone else deleted it first: the delete is already done.
        (Op::Delete { .. }, false) if last_writer_wins => {
            if !overlaps.contains(&key) {
                overlaps.push(key);
            }
            return Ok(None);
        }
        (
            Op::Put {
                base_rev: Some(_), ..
            }
            | Op::Set { .. }
            | Op::Delete { .. },
            false,
        ) => return Err(refused(Refusal::Missing)),
        _ => {}
    }
    if !created.contains(&key) {
        if let (Some(expected), VersionCheck::Strict(revs) | VersionCheck::LastWriterWins(revs)) =
            (op.base_rev(), check)
        {
            let actual = revs.get(&key);
            if actual != expected {
                if let VersionCheck::Strict(_) = check {
                    return Err(ApplyError::Stale {
                        index,
                        key,
                        expected,
                        actual,
                    });
                }
                overlap = true;
            }
        }
    }
    if overlap && !overlaps.contains(&key) {
        overlaps.push(key.clone());
    }
    if matches!(op, Op::Put { base_rev: None, .. }) {
        created.insert(key.clone());
    }
    match &op {
        Op::Put { value, .. } => D::admit_value(value).map_err(refused)?,
        Op::Set { reg, .. } => D::admit_reg(reg).map_err(refused)?,
        Op::Delete { .. } => {}
    }
    let deleted = matches!(op, Op::Delete { .. });
    let undo = invert(doc, op, stamp).map_err(refused)?;
    Ok(Some((undo, key, deleted)))
}

/// Apply one op with no checks beyond the document's own, returning its
/// inverse stamped with `stamp`.
fn invert<D: Document>(doc: &mut D, op: Op<D>, stamp: Rev) -> Result<Op<D>, Refusal> {
    Ok(match op {
        Op::Put { key, value, .. } => match doc.put(&key, value)? {
            Some(previous) => Op::Put {
                key,
                value: previous,
                base_rev: Some(stamp),
            },
            None => Op::Delete {
                key,
                base_rev: stamp,
            },
        },
        Op::Set { key, reg, .. } => {
            let previous = doc.set(&key, reg)?;
            Op::Set {
                key,
                reg: previous,
                base_rev: stamp,
            }
        }
        Op::Delete { key, .. } => {
            let previous = doc.delete(&key)?;
            Op::Put {
                key,
                value: previous,
                base_rev: None,
            }
        }
    })
}

/// Undo one applied op during rollback.
fn raw<D: Document>(doc: &mut D, op: Op<D>) -> Result<(), Refusal> {
    invert(doc, op, 0).map(drop)
}
