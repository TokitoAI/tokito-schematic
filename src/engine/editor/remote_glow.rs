//! What someone else changed, marked once on the canvas (cloud sync T2.5).

use std::collections::{HashMap, VecDeque};
use uuid::Uuid;

/// What someone else changed, marked once on the canvas (cloud sync T2.5,
/// ux-plan §2.6; never a toast). An item in view when its change lands glows
/// then; one out of view (another sheet, or scrolled away) glows once when it
/// first comes into view, if that is within [`RemoteGlow::DEFERRED_SECONDS`].
/// Your own edits never land here. Bounded: at most
/// [`RemoteGlow::MAX_ITEMS`] items, the oldest dropped.
#[derive(Clone, Debug, Default)]
pub struct RemoteGlow {
    items: HashMap<Uuid, GlowItem>,
    /// Landings in arrival order, for the regions: each a frame time.
    next_batch: u64,
    /// The latest batches, oldest first, for deciding which one names its
    /// person (capped at `MAX_GLOWS + MAX_REGIONS + MAX_DEFERRED`).
    batches: VecDeque<Batch>,
    /// When each person's name tag last showed, oldest first (capped at 64).
    last_tag: Vec<(Option<Uuid>, f64)>,
}

/// One person's changes from one landing.
#[derive(Clone, Copy, Debug)]
struct Batch {
    id: u64,
    by: Option<Uuid>,
    /// The frame time of the latest glow start that earned the person's name
    /// tag; the tag shows on the first glow that started then.
    tag_at: Option<f64>,
}

#[derive(Clone, Copy, Debug)]
struct GlowItem {
    batch: u64,
    /// Who made the change, when known.
    by: Option<Uuid>,
    /// My own undo or redo took it back: drawn in my selection colour.
    mine: bool,
    /// Frame time the change landed.
    landed: f64,
    /// Frame time it started glowing.
    shown: Option<f64>,
    /// Whether the first frame after the landing judged it: in view (glows
    /// now) or not (deferred).
    judged: bool,
}

/// One glow to draw this frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GlowNow {
    pub id: Uuid,
    /// Which landing it came from: more than [`RemoteGlow::MAX_SEPARATE`]
    /// items of one batch draw as one region.
    pub batch: u64,
    /// Who made the change, when known.
    pub by: Option<Uuid>,
    /// My own undo or redo took it back: no author, never tagged.
    pub mine: bool,
    /// Whether this glow carries the person's name tag: true only on a
    /// tagged batch's first glow.
    pub tag: bool,
    /// 1.0 when it starts, falling to 0.0.
    pub strength: f32,
}

impl RemoteGlow {
    /// How long a glow lasts (ux-plan §2.6).
    pub const SECONDS: f64 = 1.2;
    /// Past this many items of one landing the mark is one soft region.
    pub const MAX_SEPARATE: usize = 8;
    /// At most this many single glows and regions at once (ux-plan §2.6,
    /// 13 Dec); past that, a batch's glows become its region.
    pub const MAX_GLOWS: usize = 12;
    pub const MAX_REGIONS: usize = 4;
    /// A change out of view glows when it first comes into view, if it is
    /// at most this old.
    pub const DEFERRED_SECONDS: f64 = 600.0;
    /// My own undo waits at most this long for the glide to bring it into
    /// view; after that it is dropped.
    pub const MINE_DEFER_MAX: f64 = 1.0;

    /// How long an item may wait, unseen, for its first glow.
    fn defer_limit(item: &GlowItem) -> f64 {
        if item.mine {
            Self::MINE_DEFER_MAX
        } else {
            Self::DEFERRED_SECONDS
        }
    }
    /// Deferred glows kept, the oldest dropped.
    pub const MAX_DEFERRED: usize = 12;
    /// Items held at all, the oldest dropped.
    pub const MAX_ITEMS: usize = 4_096;
    /// One name tag per person per this many seconds (ux §2.6).
    pub const TAG_EVERY: f64 = 3.0;
    /// Persons whose last tag time is kept.
    const MAX_TAGGED: usize = 64;

    /// A landing changed `items` at frame time `now`, each with who changed
    /// it, when known. One batch per person.
    pub fn landed(&mut self, items: impl IntoIterator<Item = (Uuid, Option<Uuid>)>, now: f64) {
        self.land_items(items, now, false);
    }

    /// My own undo or redo took `ids` back: they glow once, in my selection
    /// colour, with no name. Same caps and timing as any landing.
    pub fn mine(&mut self, ids: impl IntoIterator<Item = Uuid>, now: f64) {
        self.land_items(ids.into_iter().map(|id| (id, None)), now, true);
    }

    fn land_items(
        &mut self,
        items: impl IntoIterator<Item = (Uuid, Option<Uuid>)>,
        now: f64,
        mine: bool,
    ) {
        let mut groups: Vec<(Option<Uuid>, u64)> = Vec::new();
        for (id, by) in items {
            let batch = match groups.iter().find(|(who, _)| *who == by) {
                Some((_, batch)) => *batch,
                None => {
                    let batch = self.next_batch;
                    self.next_batch += 1;
                    groups.push((by, batch));
                    self.batches.push_back(Batch {
                        id: batch,
                        by,
                        tag_at: None,
                    });
                    batch
                }
            };
            self.items.insert(
                id,
                GlowItem {
                    batch,
                    by,
                    mine,
                    landed: now,
                    shown: None,
                    judged: false,
                },
            );
        }
        while self.batches.len() > Self::MAX_GLOWS + Self::MAX_REGIONS + Self::MAX_DEFERRED {
            self.batches.pop_front();
        }
        if self.items.len() > Self::MAX_ITEMS {
            let mut by_age: Vec<(f64, Uuid)> = self
                .items
                .iter()
                .map(|(id, item)| (item.landed, *id))
                .collect();
            by_age.sort_by(|a, b| a.0.total_cmp(&b.0));
            let excess = self.items.len() - Self::MAX_ITEMS;
            for (_, id) in by_age.into_iter().take(excess) {
                self.items.remove(&id);
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// How many batches are kept, for the cap's test.
    #[cfg(test)]
    pub(crate) fn batch_count(&self) -> usize {
        self.batches.len()
    }

    /// The frame at `now`, with `in_view` saying whether an item is on the
    /// active sheet and inside the viewport. Returns the glows to draw.
    pub fn frame(&mut self, now: f64, in_view: impl Fn(Uuid) -> bool) -> Vec<GlowNow> {
        let mut started: Vec<u64> = Vec::new();
        for (id, item) in &mut self.items {
            let visible = in_view(*id);
            if !item.judged {
                item.judged = true;
                if visible {
                    item.shown = Some(now);
                    started.push(item.batch);
                }
            } else if item.shown.is_none()
                && visible
                && now - item.landed <= Self::defer_limit(item)
            {
                item.shown = Some(now);
                started.push(item.batch);
            }
        }
        // In batch order, so which of one person's batches gets the tag
        // does not depend on the map's order.
        started.sort_unstable();
        started.dedup();
        for id in started {
            self.decide_tag(id, now);
        }
        self.items.retain(|_, item| match item.shown {
            Some(shown) => now - shown < Self::SECONDS,
            None => now - item.landed <= Self::defer_limit(item),
        });
        let mut deferred: Vec<(f64, Uuid)> = self
            .items
            .iter()
            .filter(|(_, item)| item.shown.is_none())
            .map(|(id, item)| (item.landed, *id))
            .collect();
        if deferred.len() > Self::MAX_DEFERRED {
            deferred.sort_by(|a, b| a.0.total_cmp(&b.0));
            let excess = deferred.len() - Self::MAX_DEFERRED;
            for (_, id) in deferred.into_iter().take(excess) {
                self.items.remove(&id);
            }
        }
        let mut glows: Vec<(f64, GlowNow)> = self
            .items
            .iter()
            .filter_map(|(id, item)| {
                let shown = item.shown?;
                Some((
                    shown,
                    GlowNow {
                        id: *id,
                        batch: item.batch,
                        by: item.by,
                        mine: item.mine,
                        tag: false,
                        strength: (1.0 - (now - shown) / Self::SECONDS).clamp(0.0, 1.0) as f32,
                    },
                ))
            })
            .collect();
        glows.sort_by_key(|(_, glow)| (glow.batch, glow.id));
        // The tag shows on the first glow, in (batch, id) order, that
        // started when the batch's tag was earned.
        let mut tagged_batch = None;
        for (shown, glow) in &mut glows {
            if tagged_batch == Some(glow.batch) {
                continue;
            }
            let tag_at = self
                .batches
                .iter()
                .find(|batch| batch.id == glow.batch)
                .and_then(|batch| batch.tag_at);
            if tag_at == Some(*shown) {
                glow.tag = true;
                tagged_batch = Some(glow.batch);
            }
        }
        glows.into_iter().map(|(_, glow)| glow).collect()
    }

    /// A batch's glows started at `now`: the start earns its person's name
    /// tag unless that person's last one showed less than
    /// [`Self::TAG_EVERY`] seconds ago. Decided at every start; an unknown
    /// person is never tagged.
    fn decide_tag(&mut self, batch: u64, now: f64) {
        let Some(entry) = self.batches.iter_mut().find(|entry| entry.id == batch) else {
            return;
        };
        let Some(user) = entry.by else {
            return;
        };
        let recent = self
            .last_tag
            .iter()
            .any(|(who, at)| *who == Some(user) && now - *at < Self::TAG_EVERY);
        if !recent {
            entry.tag_at = Some(now);
            self.last_tag.retain(|(who, _)| *who != Some(user));
            self.last_tag.push((Some(user), now));
            if self.last_tag.len() > Self::MAX_TAGGED {
                self.last_tag.remove(0);
            }
        }
    }
}
