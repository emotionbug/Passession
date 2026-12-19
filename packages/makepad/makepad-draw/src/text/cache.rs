use std::{
    borrow::Borrow,
    collections::{HashMap, VecDeque},
    hash::Hash,
    mem::size_of,
    rc::Rc,
};

// Strong and weak counters in Rc/Arc allocations.
pub(super) const RC_HEADER_BYTES: usize = 2 * size_of::<usize>();

pub(super) fn vec_bytes<T>(values: &Vec<T>) -> usize {
    values.capacity() * size_of::<T>()
}

/// FIFO like the upstream caches. Charge occupied slots and their retained
/// allocations, not allocator overhead, spare table slots or loader-owned fonts.
/// Store the cost at admission: hits, eviction and frame tracing never walk rows.
#[derive(Debug)]
pub(super) struct TextCache<K, V> {
    max_count: usize,
    max_bytes: usize,
    bytes: usize,
    order: VecDeque<(K, usize)>,
    results: HashMap<K, Rc<V>>,
}

impl<K: Clone + Eq + Hash, V> TextCache<K, V> {
    // Key clones share the same text and spans/font list with the result/key.
    const ENTRY_BYTES: usize = size_of::<(K, usize)>() + size_of::<(K, Rc<V>)>()
        + RC_HEADER_BYTES + size_of::<V>();

    pub(super) fn new(max_count: usize, max_bytes: usize) -> Self {
        Self { max_count, max_bytes, bytes: 0, order: VecDeque::new(), results: HashMap::new() }
    }

    pub(super) fn bytes(&self) -> usize {
        self.bytes
    }

    pub(super) fn clear(&mut self) {
        self.order.clear();
        self.results.clear();
        self.bytes = 0;
    }

    pub(super) fn accepts(&self, payload: usize) -> bool {
        // A single document must not displace the entire working set.
        self.max_count != 0 && Self::ENTRY_BYTES + payload <= self.max_bytes / 4
    }

    pub(super) fn get<Q: Eq + Hash + ?Sized>(&self, key: &Q) -> Option<Rc<V>>
    where
        K: Borrow<Q>,
    {
        self.results.get(key).cloned()
    }

    /// Called only on misses, after the final buffer capacities are known.
    pub(super) fn insert(&mut self, key: K, result: &Rc<V>, payload: usize) {
        if !self.accepts(payload) { return; }
        let bytes = Self::ENTRY_BYTES + payload;
        while self.order.len() == self.max_count || self.bytes + bytes > self.max_bytes {
            let (old, cost) = self.order.pop_front().unwrap();
            self.results.remove(&old);
            self.bytes -= cost;
        }
        self.bytes += bytes;
        self.order.push_back((key.clone(), bytes));
        self.results.insert(key, result.clone());
    }
}
