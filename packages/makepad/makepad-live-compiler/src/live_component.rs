use {
    std::{
        any::{Any, TypeId},
        cell::RefCell,
        rc::Rc,
        collections::{
            BTreeSet,
            HashMap,
        }
    },
    crate::{
        makepad_live_tokenizer::{LiveId},
        LiveType,
        live_ptr::LiveModuleId,
    }
};

#[derive(Clone)]
pub struct LiveComponentInfo {
    pub name: LiveId,
    pub module_id: LiveModuleId,
}

pub trait LiveComponentRegistry: Any {
    fn get_component_info(&self, name: LiveId) -> Option<LiveComponentInfo>;
    fn component_type(&self) -> LiveId;
    fn get_module_set(&self, set: &mut BTreeSet<LiveModuleId>);
}

#[derive(Default, Clone)]
pub struct LiveComponentRegistries(pub Rc<RefCell<HashMap<LiveType, Box<dyn LiveComponentRegistry >> >>);


impl LiveComponentRegistries {
    pub fn find_component(&self, ty: LiveId, name: LiveId) -> Option<LiveComponentInfo> {
        let reg = self.0.borrow();
        for entry in reg.values() {
            if entry.component_type() == ty {
                return entry.get_component_info(name)
            }
        }
        None
    }
    
    pub fn new() -> Self {
        Self (Rc::new(RefCell::new(HashMap::new())))
    }
    
    pub fn get<T: 'static + LiveComponentRegistry >(&self) -> std::cell::Ref<'_, T> {
        std::cell::Ref::map(
            self.0.borrow(),
            |registries| {
                let registry: &dyn Any = registries[&TypeId::of::<T>()].as_ref();
                registry.downcast_ref().unwrap()
            }
        )
    }
    
    pub fn get_or_create<T: 'static + Default + LiveComponentRegistry>(&self) -> std::cell::RefMut<'_, T>
    {
        let reg = self.0.borrow_mut();
        std::cell::RefMut::map(
            reg,
            |registries| {
                let entry = registries.entry(TypeId::of::<T>()).or_insert_with(|| Box::<T>::default());
                let registry: &mut dyn Any = entry.as_mut();
                registry.downcast_mut().unwrap()
            }
        )
    }
}

