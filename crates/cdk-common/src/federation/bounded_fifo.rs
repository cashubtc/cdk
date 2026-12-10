//! Bounded FIFO key-value cache shared across federation mint and wallet runtimes.

use std::borrow::Borrow;
use std::collections::{HashMap, VecDeque};
use std::hash::Hash;

/// Bounded FIFO map that evicts the oldest inserted entry when capacity is reached.
///
/// Updates to existing keys preserve their original insertion slot when `replace`
/// is used, or advance them to the newest slot when `insert_refresh` is used.
#[derive(Debug, Clone)]
pub struct BoundedFifoMap<K, V> {
    entries: HashMap<K, (u64, V)>,
    order: VecDeque<(u64, K)>,
    capacity: usize,
    next_generation: u64,
}

impl<K, V> BoundedFifoMap<K, V>
where
    K: Eq + Hash + Clone,
{
    /// Create a bounded FIFO map with the given maximum entry count.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            capacity,
            next_generation: 0,
        }
    }

    /// Return the number of retained entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Return whether the cache has no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Look up a retained value by key.
    #[must_use]
    pub fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.entries.get(key).map(|(_, value)| value)
    }

    /// Look up a mutable retained value by key.
    #[must_use]
    pub fn get_mut<Q>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.entries.get_mut(key).map(|(_, value)| value)
    }

    /// Return whether a key is currently retained.
    #[must_use]
    pub fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.entries.contains_key(key)
    }

    /// Insert or overwrite `key` with `value`, evicting the oldest entry if full.
    pub fn insert(&mut self, key: K, value: V) {
        if self.capacity == 0 {
            return;
        }
        self.next_generation = self.next_generation.wrapping_add(1);
        let generation = self.next_generation;
        self.entries.insert(key.clone(), (generation, value));
        self.order.push_back((generation, key));
        self.evict_excess();
    }

    /// Remove a key if present.
    pub fn remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.entries.remove(key).map(|(_, value)| value)
    }

    /// Remove all retained entries.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }

    fn evict_excess(&mut self) {
        while self.entries.len() > self.capacity {
            let Some((queued_gen, oldest_key)) = self.order.pop_front() else {
                break;
            };
            if self
                .entries
                .get(&oldest_key)
                .is_some_and(|(current_gen, _)| *current_gen == queued_gen)
            {
                self.entries.remove(&oldest_key);
            }
        }
        if self.order.len() > self.capacity.saturating_mul(2) {
            self.order.retain(|(queued_gen, key)| {
                self.entries
                    .get(key)
                    .is_some_and(|(current_gen, _)| *current_gen == *queued_gen)
            });
        }
    }
}
