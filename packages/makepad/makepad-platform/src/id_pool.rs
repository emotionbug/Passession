use std::{
    cell::RefCell,
    rc::Rc,
    ops::Deref,
    ops::DerefMut,
};

#[derive(Clone, Default, Debug, PartialEq)]
pub struct IdPoolFree(Rc<RefCell<FreeSlots>>);

#[derive(Default, Debug, PartialEq)]
struct FreeSlots {
    ids: Vec<usize>,
    // Only the prefix has already released resources on the render thread.
    visited: usize,
}

impl FreeSlots {
    fn remove(&mut self, index: usize) -> usize {
        // Keep the unvisited suffix intact when reusing an older free slot.
        if index < self.visited {
            self.visited -= 1;
            self.ids.swap(index, self.visited);
            return self.ids.swap_remove(self.visited);
        }
        self.ids.swap_remove(index)
    }
}

#[derive(Default, Debug)]
pub struct IdPool<T> where T: Default {
    pub pool: Vec<IdPoolItem<T >>,
    pub free: IdPoolFree
}

#[derive(Debug, PartialEq)]
pub struct IdPoolItem<T> {
    pub item: T,
    pub generation: u64,
}

impl<T> Deref for IdPoolItem<T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {&self.item}
}

impl<T> DerefMut for IdPoolItem<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {&mut self.item}
}

#[derive(Debug, PartialEq)]
pub struct PoolId {
    pub id: usize,
    pub generation: u64,
    pub free: IdPoolFree
}

impl Drop for PoolId {
    fn drop(&mut self) {
        self.free.0.borrow_mut().ids.push(self.id)
    }
}

impl<T> IdPool<T> where T: Default {
    pub(crate) fn for_each_newly_freed(&mut self, mut release: impl FnMut(&mut T)) {
        self.for_each_newly_freed_slot(|_, item| release(item));
    }

    pub(crate) fn for_each_newly_freed_slot(&mut self, mut release: impl FnMut(usize, &mut T)) {
        let mut free = self.free.0.borrow_mut();
        for &id in &free.ids[free.visited..] {
            release(id, &mut self.pool[id].item);
        }
        free.visited = free.ids.len();
    }

    pub fn alloc(&mut self) -> PoolId {
        let last_from_free_pool = {
            let mut free = self.free.0.borrow_mut();
            let id = free.ids.pop();
            free.visited = free.visited.min(free.ids.len());
            id
        };
        if let Some(id) = last_from_free_pool {
            self.pool[id].generation += 1;
            PoolId {
                id,
                generation: self.pool[id].generation,
                free: self.free.clone()
            }
        }
        else {
            self.alloc_new(None)
        }
    }

    pub fn alloc_new(&mut self, item: Option<T>) -> PoolId {
        let id = self.pool.len();
        self.pool.push(IdPoolItem {
            generation: 0,
            item: item.unwrap_or_else(|| T::default())
        });
        PoolId {
            id,
            generation: 0,
            free: self.free.clone()
        }
    }

    /// Allocates an item in the pool, potentially reusing an existing slot.
    ///
    /// This method attempts to find a reusable slot in the pool that satisfies the given filter.
    /// If a suitable slot is found, it's reused; otherwise, a new slot is allocated.
    ///
    /// # Arguments
    /// * `filter` - A closure that determines if an existing item can be reused.
    /// * `item` - The new item to be stored in the pool.
    ///
    /// # Returns
    /// A tuple containing:
    /// - `PoolId`: The ID of the allocated or reused slot.
    /// - `Option<T>`: The previous item if a slot was reused, or None if a new slot was allocated.
    pub fn alloc_with_reuse_filter<F>(&mut self, mut filter: F, item: T) -> (PoolId, Option<T>)
    where F: FnMut(&IdPoolItem<T>) -> bool {
        let maybe_free_id = self.free.0.borrow().ids
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, &id)| {
                if filter(&self.pool[id]) {
                    Some((index, id))
                } else {
                    None
                }
            });
    
        if let Some((index, id)) = maybe_free_id {
            self.free.0.borrow_mut().remove(index);
            self.pool[id].generation += 1;
            let old_item = std::mem::replace(&mut self.pool[id].item, item);

            let pool_id = PoolId {
                id,
                generation: self.pool[id].generation,
                free: self.free.clone()
            };
            (pool_id, Some(old_item))
        } else {
            (self.alloc_new(Some(item)), None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_skips_reallocated_slots_but_keeps_other_pending_drops() {
        let mut pool = IdPool::<usize>::default();
        let a = pool.alloc_new(Some(1));
        let b = pool.alloc_new(Some(2));
        let c = pool.alloc_new(Some(3));
        let d = pool.alloc_new(Some(4));
        drop((a, b));
        pool.for_each_newly_freed(|value| *value += 10);
        drop((c, d));
        let (reused, old) = pool.alloc_with_reuse_filter(|v| **v == 11, 5);
        assert_eq!(old, Some(11));
        let claimed = pool.alloc();
        pool.for_each_newly_freed(|value| *value += 20);
        pool.for_each_newly_freed(|_| panic!("already released"));
        assert_eq!(*pool.pool[reused.id], 5);
        assert_eq!(*pool.pool[1], 12);
        for (id, original) in [(2, 3), (3, 4)] {
            let expected = if id == claimed.id { original } else { original + 20 };
            assert_eq!(*pool.pool[id], expected);
        }
    }
}
