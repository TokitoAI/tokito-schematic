use crate::ops::op::Rev;
use std::collections::BTreeMap;

/// The version of every object a replica has seen: the sequence number of the
/// transaction that last wrote it. About 8 bytes plus the key per object.
///
/// An object with no entry reads as version `0`, "no recorded version": a
/// fresh table knows nothing, so a strict check against it refuses any write
/// to an object the server has versioned. Keys are kept in a `BTreeMap`
/// because the PCB id types are ordered but not hashable.
#[derive(Clone, Debug)]
pub struct Revs<K> {
    map: BTreeMap<K, Rev>,
}

impl<K> Default for Revs<K> {
    fn default() -> Self {
        Self {
            map: BTreeMap::new(),
        }
    }
}

impl<K: Ord + Clone> Revs<K> {
    pub fn new() -> Self {
        Self::default()
    }

    /// The version last recorded for `key`, `0` when none is.
    pub fn get(&self, key: &K) -> Rev {
        self.map.get(key).copied().unwrap_or(0)
    }

    pub fn insert(&mut self, key: K, rev: Rev) {
        self.map.insert(key, rev);
    }

    pub fn remove(&mut self, key: &K) {
        self.map.remove(key);
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Record a committed transaction: every object it wrote now has version
    /// `rev`; every object it deleted has none.
    pub fn record(&mut self, touched: &[(K, bool)], rev: Rev) {
        for (key, deleted) in touched {
            if *deleted {
                self.map.remove(key);
            } else {
                self.map.insert(key.clone(), rev);
            }
        }
    }
}
