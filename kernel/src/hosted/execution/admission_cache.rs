//! Publication caching independent of worker transport. Unknown owner versions
//! are rescanned on every admission; equal extents do not rebuild publication.
//!
//! Entries are kept by key, so that bringing a range up to date costs what
//! changed in it, not what lies after it: an address space can hold thousands
//! of maps.
use alloc::collections::{BTreeMap, BTreeSet};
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
    entries: BTreeMap<usize, Entry<M, V>>,
    /// Keys of the entries whose owners can change their extents.
    owner_checks: BTreeSet<usize>,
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
            entries: BTreeMap::new(),
            owner_checks: BTreeSet::new(),
        }
    }
}

impl<M: Snapshot, V: PartialEq> Cache<M, V> {
    /// `refresh(map, since, value)` brings `value`, built when the map's
    /// owner was at version `since`, up to the owner's current view in place,
    /// returning the parts it took out and put in; `None` when it cannot,
    /// and `build` must rebuild the value whole.
    pub(super) fn update(
        &mut self,
        generation: u64,
        maps: impl FnOnce() -> Vec<M>,
        mut version: impl FnMut(&M) -> Option<u64>,
        mut build: impl FnMut(&M) -> V,
        mut refresh: impl FnMut(&M, u64, &mut V) -> Option<(V, V)>,
    ) -> bool {
        let mut changed = self.generation != Some(generation);
        if changed {
            // Both sides are in key order: walk them together, and build the
            // new tree from its sorted entries in one pass.
            let mut previous = core::mem::take(&mut self.entries).into_values().peekable();
            let mut checks = Vec::new();
            let entries: Vec<(usize, Entry<M, V>)> = maps()
                .into_iter()
                .map(|map| {
                    let key = map.key();
                    while previous.peek().is_some_and(|old| old.map.key() < key) {
                        previous.next();
                    }
                    let mut entry = match previous.next_if(|old| old.map.key() == key) {
                        Some(old) if map.same(&old.map) => old,
                        _ => Entry {
                            map,
                            version: None,
                            value: None,
                        },
                    };
                    if entry.map.needs_owner_check() {
                        checks.push(key);
                    } else if entry.value.is_none() {
                        // Descriptor replacement is the only invalidation for these extents.
                        entry.value = Some(build(&entry.map));
                    }
                    (key, entry)
                })
                .collect();
            self.entries = entries.into_iter().collect();
            self.owner_checks = checks.into_iter().collect();
            self.generation = Some(generation);
        }
        for key in &self.owner_checks {
            let entry = self.entries.get_mut(key).expect("checked entry");
            let before = version(&entry.map);
            if before.is_some() && entry.version == before && entry.value.is_some() {
                continue;
            }
            if let (Some(since), Some(value)) = (entry.version, entry.value.as_mut())
                && before.is_some()
                && let Some((out, into)) = refresh(&entry.map, since, value)
            {
                changed |= out != into;
            } else {
                let value = build(&entry.map);
                if entry.value.as_ref() != Some(&value) {
                    entry.value = Some(value);
                    changed = true;
                }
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
        mut refresh: impl FnMut(&M, u64, &mut V) -> Option<(V, V)>,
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
            // The entries of the range: those keyed in it, and the one before
            // it if that one reaches into it.
            let before = self
                .entries
                .range(..start)
                .next_back()
                .map(|(&key, entry)| (key, entry.map.overlaps(start, end)));
            let low = match before {
                Some((key, true)) => key,
                _ => start,
            };
            let kept_before = match before {
                Some((key, false)) => Some(key),
                _ => self.entries.range(..low).next_back().map(|(&key, _)| key),
            };
            let kept_after = end
                .checked_add(1)
                .and_then(|next| self.entries.range(next..).next().map(|(&key, _)| key));
            let current = maps(start, end);
            // The range is the extent of what changed: maps reaching outside
            // it, into entries kept, mean it was not.
            let first = current.first().map(|map| map.key());
            let fits = current.windows(2).all(|pair| pair[0].key() < pair[1].key())
                && kept_before.is_none_or(|key| {
                    first.is_none_or(|first| !self.entries[&key].map.overlaps(first, first))
                })
                && current
                    .last()
                    .is_none_or(|last| kept_after.is_none_or(|next| !last.overlaps(next, next)));
            if !fits {
                self.generation = None;
                return false;
            }
            let keys: Vec<usize> = self.entries.range(low..=end).map(|(&key, _)| key).collect();
            let mut old: BTreeMap<usize, Entry<M, V>> = BTreeMap::new();
            for key in keys {
                old.insert(key, self.entries.remove(&key).unwrap());
                self.owner_checks.remove(&key);
            }
            for map in current {
                let key = map.key();
                let entry = match old.remove(&key) {
                    Some(entry) if map.same(&entry.map) => entry,
                    other => {
                        if let Some(value) = other.and_then(|entry| entry.value) {
                            retired.push(value);
                        }
                        let before = version(&map);
                        let value = build(&map);
                        fresh.push(value.clone());
                        let version = before.filter(|_| version(&map) == before);
                        Entry {
                            map,
                            version,
                            value: Some(value),
                        }
                    }
                };
                if entry.map.needs_owner_check() {
                    self.owner_checks.insert(key);
                }
                self.entries.insert(key, entry);
            }
            retired.extend(old.into_values().filter_map(|entry| entry.value));
        }
        for key in &self.owner_checks {
            let entry = self.entries.get_mut(key).expect("checked entry");
            let before = version(&entry.map);
            if before.is_some() && entry.version == before && entry.value.is_some() {
                continue;
            }
            if let (Some(since), Some(value)) = (entry.version, entry.value.as_mut())
                && before.is_some()
                && let Some((out, into)) = refresh(&entry.map, since, value)
            {
                retired.push(out);
                fresh.push(into);
            } else {
                let value = build(&entry.map);
                if entry.value.as_ref() != Some(&value) {
                    if let Some(old) = entry.value.replace(value.clone()) {
                        retired.push(old);
                    }
                    fresh.push(value);
                }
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
        self.owner_checks.iter().all(|key| {
            let entry = &self.entries[key];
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
            .values()
            .map(|entry| entry.value.as_ref().unwrap())
    }
}
