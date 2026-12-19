//! Layout dependencies outlive cached pixels, but not the documents using them.
//! Neither measuring a resource nor receiving a size change touches the texture LRU.
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Metrics {
    Loading,
    Ready(usize, usize),
    Alt,
    Error(Rc<str>),
}

/// One flag per layout, allocated only for documents containing images.
#[derive(Default)]
pub(crate) struct Changes(OnceCell<Rc<Cell<bool>>>);

impl Changes {
    pub(crate) fn take(&self) -> bool {
        self.0.get().is_some_and(|dirty| dirty.replace(false))
    }
}

type Index = RefCell<HashMap<Rc<str>, Weak<Resource>>>;

#[derive(Default)]
pub(crate) struct Resources(Rc<Index>);

#[derive(Debug)]
pub(crate) struct Resource {
    pub(crate) key: Rc<str>,
    index: Weak<Index>,
    metrics: RefCell<Metrics>,
    observers: RefCell<Vec<Weak<Cell<bool>>>>,
}

impl Drop for Resource {
    fn drop(&mut self) {
        if let Some(index) = self.index.upgrade() {
            index.borrow_mut().remove(&self.key);
        }
    }
}

impl Resource {
    pub(crate) fn metrics(&self) -> Metrics {
        self.metrics.borrow().clone()
    }

    pub(crate) fn observe(&self, changes: &Changes) {
        let dirty = changes.0.get_or_init(Default::default);
        let mut observers = self.observers.borrow_mut();
        if !observers.iter().any(|o| o.as_ptr() == Rc::as_ptr(dirty)) {
            observers.retain(|o| o.strong_count() > 0);
            observers.push(Rc::downgrade(dirty));
        }
    }

    fn update(&self, next: Metrics) {
        let mut current = self.metrics.borrow_mut();
        if *current == next {
            return;
        }
        *current = next;
        self.observers.borrow_mut().retain(|observer| {
            if let Some(dirty) = observer.upgrade() {
                dirty.set(true);
                true
            } else {
                false
            }
        });
    }
}

impl Resources {
    fn get(&self, key: &str) -> Option<Rc<Resource>> {
        self.0.borrow().get(key).and_then(Weak::upgrade)
    }

    pub(crate) fn observe(
        &self,
        key: &str,
        changes: &Changes,
        initial: impl FnOnce() -> Metrics,
    ) -> Rc<Resource> {
        let resource = self.get(key).unwrap_or_else(|| {
            let resource = Rc::new(Resource {
                key: key.into(),
                index: Rc::downgrade(&self.0),
                metrics: RefCell::new(initial()),
                observers: RefCell::default(),
            });
            self.0
                .borrow_mut()
                .insert(resource.key.clone(), Rc::downgrade(&resource));
            resource
        });
        resource.observe(changes);
        resource
    }

    pub(crate) fn settle(&self, key: &str, metrics: impl FnOnce() -> Metrics) {
        if let Some(resource) = self.get(key) {
            resource.update(metrics());
        }
    }

    pub(crate) fn remove(&self, key: &str) {
        if let Some(resource) = self.get(key)
            && !matches!(resource.metrics(), Metrics::Ready(..))
        {
            // A discarded failure must become retryable. Evicting pixels, on
            // the other hand, does not change the measured box.
            resource.update(Metrics::Loading);
        }
    }
}
