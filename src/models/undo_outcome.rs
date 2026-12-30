//! Undo and redo outcomes for host presentation.

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;

use crate::ops::undo::Skipped;
pub use crate::ops::undo::{SkipWhy, UndoLabel, UndoVerb};
use crate::ops::{Document, Op};
use uuid::Uuid;

/// How many removed items' last places are kept.
pub const REMOVED_PLACES_CAP: usize = 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ItemKind {
    Part,
    Wire,
    Label,
    Text,
    Track,
    Via,
    Footprint,
    Line,
    Other,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ItemRef {
    /// Schematic object id, or PCB component, trace or via id.
    pub canvas_id: Option<Uuid>,
    pub kind: ItemKind,
    /// Reference, net or label name, BOM line label.
    pub label: Option<String>,
    pub sheet: Option<String>,
    /// World rect `[min_x, min_y, max_x, max_y]` (schematic) or mm bounds (PCB);
    /// always set when the item no longer exists after the press. May be
    /// zero-size (a point) when only the core position is known; the canvas
    /// pads it.
    pub last_world: Option<[f32; 4]>,
}

impl ItemRef {
    /// An item the canvas knows nothing about.
    pub fn other() -> Self {
        Self {
            canvas_id: None,
            kind: ItemKind::Other,
            label: None,
            sheet: None,
            last_world: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Skip {
    pub item: ItemRef,
    pub by: Option<Uuid>,
    pub why: SkipWhy,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct UndoOutcome {
    pub applied: Vec<ItemRef>,
    pub skipped: Vec<Skip>,
}

/// The last place of items a landing removed, by key: an undo that must keep
/// such an item skips it as `Removed`, and the item exists in no document the
/// press can read. Oldest entries go first; removing a key again makes it the
/// newest.
#[derive(Clone, Debug)]
pub struct RemovedPlaces<K: Eq + Hash + Clone> {
    places: HashMap<K, ItemRef>,
    order: VecDeque<K>,
}

impl<K: Eq + Hash + Clone> Default for RemovedPlaces<K> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: Eq + Hash + Clone> RemovedPlaces<K> {
    pub fn new() -> Self {
        Self {
            places: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    pub fn insert(&mut self, key: K, item: ItemRef) {
        if self.places.insert(key.clone(), item).is_some() {
            self.order.retain(|queued| queued != &key);
        }
        self.order.push_back(key);
        while self.places.len() > REMOVED_PLACES_CAP {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.places.remove(&oldest);
        }
    }

    pub fn get(&self, key: &K) -> Option<&ItemRef> {
        self.places.get(key)
    }

    /// Drops `key` from the map and from the eviction order.
    pub fn forget(&mut self, key: &K) {
        if self.places.remove(key).is_some() {
            self.order.retain(|queued| queued != key);
        }
    }

    pub fn clear(&mut self) {
        self.places.clear();
        self.order.clear();
    }

    /// `(places, order)` lengths, which must stay equal.
    #[doc(hidden)]
    pub fn lens(&self) -> (usize, usize) {
        (self.places.len(), self.order.len())
    }

    /// A landing of `ops`: each deleted key gets its place from
    /// `item_before`, and a key any Put writes again leaves the map.
    pub fn note_landing<D: Document<Key = K>>(
        &mut self,
        ops: &[Op<D>],
        item_before: impl Fn(&K) -> Option<ItemRef>,
    ) {
        for op in ops {
            match op {
                Op::Delete { key, .. } => {
                    if let Some(item) = item_before(key) {
                        self.insert(key.clone(), item);
                    }
                }
                Op::Put { key, .. } => self.forget(key),
                Op::Set { .. } => {}
            }
        }
    }
}

/// The keys of `ops` in op order, each once.
pub fn keys_in_order<D: Document>(ops: &[Op<D>]) -> Vec<D::Key> {
    let mut keys: Vec<D::Key> = Vec::new();
    for op in ops {
        if !keys.contains(op.key()) {
            keys.push(op.key().clone());
        }
    }
    keys
}

/// The first of `items` for each canvas id, in order; items without one are
/// all kept.
fn deduped<T>(items: Vec<T>, id_of: impl Fn(&T) -> Option<Uuid>) -> Vec<T> {
    let mut seen: Vec<Uuid> = Vec::new();
    items
        .into_iter()
        .filter(|item| match id_of(item) {
            Some(id) => {
                let fresh = !seen.contains(&id);
                seen.push(id);
                fresh
            }
            None => true,
        })
        .collect()
}

/// The outcome of a press: an applied item is read through `after`, or
/// through `before` when the press removed it; a skipped item through
/// `before`, or from `removed`. A skip is never dropped: an item nothing can
/// name is a bare `Other`. Items are deduped by canvas id.
pub fn outcome_of<K: Eq + Hash + Clone>(
    applied: &[K],
    skipped: &[Skipped<K>],
    after: impl Fn(&K) -> Option<ItemRef>,
    before: impl Fn(&K) -> Option<ItemRef>,
    removed: &RemovedPlaces<K>,
) -> UndoOutcome {
    let applied = applied
        .iter()
        .filter_map(|key| after(key).or_else(|| before(key)))
        .collect();
    let skipped = skipped
        .iter()
        .map(|Skipped { key, by, why }| Skip {
            item: before(key)
                .or_else(|| removed.get(key).cloned())
                .unwrap_or_else(ItemRef::other),
            by: *by,
            why: *why,
        })
        .collect();
    UndoOutcome {
        applied: deduped(applied, |item: &ItemRef| item.canvas_id),
        skipped: deduped(skipped, |skip: &Skip| skip.item.canvas_id),
    }
}
