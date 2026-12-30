use crate::ops::op::{Change, Document, Op};
use crate::ops::revs::Revs;
use std::collections::BTreeMap;

/// The minimal op list that turns `before` into `after`.
///
/// Each op carries the version `revs` records for its object, the version
/// the author saw. Unchanged objects and registers produce no op. The cost is
/// one ordered pass over both documents' object maps plus a clone of each
/// changed value; nothing is allocated for unchanged objects.
pub fn diff<D: Document>(before: &D, after: &D, revs: &Revs<D::Key>) -> Vec<Op<D>> {
    let mut ops = Vec::new();
    D::changes(before, after, &mut |change| {
        ops.push(match change {
            Change::Create(key, value) => Op::Put {
                key,
                value,
                base_rev: None,
            },
            Change::Replace(key, value) => {
                let base_rev = Some(revs.get(&key));
                Op::Put {
                    key,
                    value,
                    base_rev,
                }
            }
            Change::Set(key, reg) => {
                let base_rev = revs.get(&key);
                Op::Set { key, reg, base_rev }
            }
            Change::Delete(key) => {
                let base_rev = revs.get(&key);
                Op::Delete { key, base_rev }
            }
        })
    });
    ops
}

/// One id met while walking two id-ordered maps together.
#[doc(hidden)]
pub enum Pair<'a, K, V> {
    /// In both maps, with different values.
    Changed(&'a K, &'a V, &'a V),
    /// Only in the `after` map.
    Added(&'a K, &'a V),
    /// Only in the `before` map.
    Removed(&'a K, &'a V),
}

/// Walk two id-ordered maps together, reporting every id whose presence or
/// value differs. Linear in the two maps; values are compared, never cloned.
#[doc(hidden)]
pub fn merge_maps<'a, K: Ord, V: PartialEq>(
    before: &'a BTreeMap<K, V>,
    after: &'a BTreeMap<K, V>,
    mut each: impl FnMut(Pair<'a, K, V>),
) {
    let mut left = before.iter().peekable();
    let mut right = after.iter().peekable();
    loop {
        match (left.peek(), right.peek()) {
            (Some(&(lk, lv)), Some(&(rk, rv))) => match lk.cmp(rk) {
                std::cmp::Ordering::Less => {
                    each(Pair::Removed(lk, lv));
                    left.next();
                }
                std::cmp::Ordering::Greater => {
                    each(Pair::Added(rk, rv));
                    right.next();
                }
                std::cmp::Ordering::Equal => {
                    if lv != rv {
                        each(Pair::Changed(lk, lv, rv));
                    }
                    left.next();
                    right.next();
                }
            },
            (Some(&(lk, lv)), None) => {
                each(Pair::Removed(lk, lv));
                left.next();
            }
            (None, Some(&(rk, rv))) => {
                each(Pair::Added(rk, rv));
                right.next();
            }
            (None, None) => break,
        }
    }
}

/// Diff a map of objects that have no registers: create, replace, delete.
#[doc(hidden)]
pub fn diff_whole<D: Document, K: Ord, V: PartialEq>(
    before: &BTreeMap<K, V>,
    after: &BTreeMap<K, V>,
    key: impl Fn(&K) -> D::Key,
    value: impl Fn(&V) -> D::Value,
    out: &mut dyn FnMut(Change<D>),
) {
    merge_maps(before, after, |pair| match pair {
        Pair::Changed(id, _, now) => out(Change::Replace(key(id), value(now))),
        Pair::Added(id, now) => out(Change::Create(key(id), value(now))),
        Pair::Removed(id, _) => out(Change::Delete(key(id))),
    });
}

/// Diff a string-keyed map held inside one object, one register per entry
/// (`None` removes the entry): symbol fields, a sheet's title block.
pub(crate) fn diff_entries<D: Document>(
    before: &BTreeMap<String, String>,
    after: &BTreeMap<String, String>,
    key: &D::Key,
    reg: impl Fn(&str, Option<&str>) -> D::Reg,
    out: &mut dyn FnMut(Change<D>),
) {
    merge_maps(before, after, |pair| match pair {
        Pair::Changed(name, _, now) | Pair::Added(name, now) => {
            out(Change::Set(key.clone(), reg(name, Some(now))))
        }
        Pair::Removed(name, _) => out(Change::Set(key.clone(), reg(name, None))),
    });
}
