use std::sync::Mutex;

// Clone the owning reference under the lock. Neither calls into the Activity
// nor deletion of a retired global reference may block the next publication.
pub(crate) struct ActivitySlot<T>(Mutex<Option<T>>);

impl<T: Clone> ActivitySlot<T> {
    pub(crate) const fn new() -> Self {
        Self(Mutex::new(None))
    }

    pub(crate) fn snapshot(&self) -> Option<T> {
        self.0.lock().unwrap().clone()
    }

    pub(crate) fn replace(&self, activity: Option<T>) {
        let retired = std::mem::replace(&mut *self.0.lock().unwrap(), activity);
        drop(retired);
    }

    pub(crate) fn clear_if(&self, matches: impl FnOnce(&T) -> bool) -> bool {
        let retired = self.0.lock().unwrap().take_if(|current| matches(current));
        retired.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::ActivitySlot;
    use std::{sync::Arc, thread};

    #[test]
    fn replacement_and_destroy_do_not_invalidate_in_flight_activity_calls() {
        let slot = ActivitySlot::new();
        let first = Arc::new(1);
        let retired = Arc::downgrade(&first);
        slot.replace(Some(first));
        let worker = slot.snapshot().unwrap();
        thread::scope(|scope| {
            scope.spawn(|| {
                slot.replace(Some(Arc::new(2)));
                assert!(!slot.clear_if(|current| **current == 1));
                let render = slot.snapshot().unwrap();
                let destroyed = Arc::downgrade(&render);
                assert!(slot.clear_if(|current| **current == 2));
                assert!(slot.snapshot().is_none());
                assert_eq!(*render, 2);
                drop(render);
                assert!(destroyed.upgrade().is_none());
            });
        });
        assert_eq!(*worker, 1);
        drop(worker);
        assert!(retired.upgrade().is_none());
    }
}
