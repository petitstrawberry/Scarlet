//! Publication caching independent of worker transport. Unknown owner versions
//! are rescanned on every admission; equal extents do not rebuild publication.
use alloc::vec::Vec;

/// Snapshots arrive in strictly increasing key order. Equality must include
/// every descriptor field and owner identity affecting publication.
pub(super) trait Snapshot {
    fn key(&self) -> usize;
    fn same(&self, other: &Self) -> bool;
    /// Can the published extents change without replacing the descriptor?
    fn needs_owner_check(&self) -> bool {
        true
    }
    /// Does the descriptor cover any of `start..=end`?
    fn overlaps(&self, start: usize, end: usize) -> bool;
}

pub(super) struct Cache<M, V> {
    generation: Option<u64>,
    entries: Vec<Entry<M, V>>,
    owner_checks: Vec<usize>,
}

struct Entry<M, V> {
    map: M,
    version: Option<u64>,
    value: Option<V>,
}

impl<M, V> Default for Cache<M, V> {
    fn default() -> Self {
        Self {
            generation: None,
            entries: Vec::new(),
            owner_checks: Vec::new(),
        }
    }
}

impl<M: Snapshot, V: PartialEq> Cache<M, V> {
    pub(super) fn update(
        &mut self,
        generation: u64,
        maps: impl FnOnce() -> Vec<M>,
        mut version: impl FnMut(&M) -> Option<u64>,
        mut build: impl FnMut(&M) -> V,
    ) -> bool {
        let mut changed = self.generation != Some(generation);
        if changed {
            let mut previous = core::mem::take(&mut self.entries).into_iter().peekable();
            self.entries = maps()
                .into_iter()
                .map(|map| {
                    while previous.peek().is_some_and(|old| old.map.key() < map.key()) {
                        previous.next();
                    }
                    if previous
                        .peek()
                        .is_some_and(|old| old.map.key() == map.key())
                    {
                        let old = previous.next().unwrap();
                        if map.same(&old.map) {
                            return old;
                        }
                    }
                    Entry {
                        map,
                        version: None,
                        value: None,
                    }
                })
                .collect();
            self.owner_checks.clear();
            for (index, entry) in self.entries.iter_mut().enumerate() {
                if entry.map.needs_owner_check() {
                    self.owner_checks.push(index);
                } else if entry.value.is_none() {
                    // Descriptor replacement is the only invalidation for these extents.
                    entry.value = Some(build(&entry.map));
                }
            }
            self.generation = Some(generation);
        }
        for &index in &self.owner_checks {
            let entry = &mut self.entries[index];
            let before = version(&entry.map);
            if before.is_some() && entry.version == before && entry.value.is_some() {
                continue;
            }
            let value = build(&entry.map);
            if entry.value.as_ref() != Some(&value) {
                entry.value = Some(value);
                changed = true;
            }
            // Another address space may populate the same owner while we
            // inspect it. Never tag that snapshot with a later generation.
            entry.version = before.filter(|_| version(&entry.map) == before);
        }
        changed
    }

    /// Bring the cache to `generation` when, since its own, only maps
    /// overlapping `ranges` changed; `maps(start, end)` gives those maps now,
    /// in address order. The values of entries that went or changed are
    /// appended to `retired`, those of entries that came or changed to
    /// `fresh`. Returns false when the cache cannot be brought up to date this
    /// way; then [`Cache::update`] must, and will rebuild everything.
    pub(super) fn update_ranges(
        &mut self,
        generation: u64,
        ranges: &[(usize, usize)],
        mut maps: impl FnMut(usize, usize) -> Vec<M>,
        mut version: impl FnMut(&M) -> Option<u64>,
        mut build: impl FnMut(&M) -> V,
        retired: &mut Vec<V>,
        fresh: &mut Vec<V>,
    ) -> bool
    where
        V: Clone,
    {
        if self.generation.is_none() {
            return false;
        }
        for &(start, end) in ranges {
            let mut low = self
                .entries
                .partition_point(|entry| entry.map.key() < start);
            if low > 0 && self.entries[low - 1].map.overlaps(start, end) {
                low -= 1;
            }
            let high = self.entries.partition_point(|entry| entry.map.key() <= end);
            let current = maps(start, end);
            // The range is the extent of what changed: maps reaching outside
            // it, into entries kept, mean it was not.
            let first = current.first().map(|map| map.key());
            let fits = current.windows(2).all(|pair| pair[0].key() < pair[1].key())
                && (low == 0
                    || first.is_none_or(|key| !self.entries[low - 1].map.overlaps(key, key)))
                && current.last().is_none_or(|last| {
                    self.entries
                        .get(high)
                        .is_none_or(|next| !last.overlaps(next.map.key(), next.map.key()))
                });
            if !fits {
                self.generation = None;
                return false;
            }
            let mut old: Vec<Entry<M, V>> = self.entries.drain(low..high).collect();
            let mut replacement = Vec::with_capacity(current.len());
            for map in current {
                if let Some(position) = old
                    .iter()
                    .position(|entry| entry.map.key() == map.key() && map.same(&entry.map))
                {
                    replacement.push(old.swap_remove(position));
                    continue;
                }
                let before = version(&map);
                let value = build(&map);
                fresh.push(value.clone());
                let version = before.filter(|_| version(&map) == before);
                replacement.push(Entry {
                    map,
                    version,
                    value: Some(value),
                });
            }
            retired.extend(old.into_iter().filter_map(|entry| entry.value));
            // Owner checks index entries: replace those of the range and shift
            // the later ones, rather than rescanning every entry.
            let replaced = high - low;
            let added: Vec<usize> = replacement
                .iter()
                .enumerate()
                .filter(|(_, entry)| entry.map.needs_owner_check())
                .map(|(offset, _)| low + offset)
                .collect();
            let first = self.owner_checks.partition_point(|&index| index < low);
            let after = self.owner_checks.partition_point(|&index| index < high);
            let count = replacement.len();
            let later: Vec<usize> = self.owner_checks[after..]
                .iter()
                .map(|&index| index - replaced + count)
                .collect();
            self.owner_checks.truncate(first);
            self.owner_checks.extend(added);
            self.owner_checks.extend(later);
            self.entries.splice(low..low, replacement);
        }
        for &index in &self.owner_checks {
            let entry = &mut self.entries[index];
            let before = version(&entry.map);
            if before.is_some() && entry.version == before && entry.value.is_some() {
                continue;
            }
            let value = build(&entry.map);
            if entry.value.as_ref() != Some(&value) {
                if let Some(old) = entry.value.replace(value.clone()) {
                    retired.push(old);
                }
                fresh.push(value);
            }
            entry.version = before.filter(|_| version(&entry.map) == before);
        }
        self.generation = Some(generation);
        true
    }

    /// Whether every owner-backed entry's owner is still at the version its
    /// value was built for, so that only a new generation could change the
    /// values.
    pub(super) fn owners_current(&self, mut version: impl FnMut(&M) -> Option<u64>) -> bool {
        self.owner_checks.iter().all(|&index| {
            let entry = &self.entries[index];
            let now = version(&entry.map);
            now.is_some() && entry.version == now && entry.value.is_some()
        })
    }

    /// The generation the cache is up to date with, if any.
    pub(super) fn generation(&self) -> Option<u64> {
        self.generation
    }

    pub(super) fn values(&self) -> impl Iterator<Item = &V> {
        self.entries
            .iter()
            .map(|entry| entry.value.as_ref().unwrap())
    }
}
