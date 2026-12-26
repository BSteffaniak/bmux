//! What the host keeps for objects of scripts: as long as the object is there, or until it is
//! over.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

use bmux_js::{Runtime, Value};

/// The class of these objects.
const CLASS: u32 = 1;

#[derive(Default)]
pub struct Held {
    all: RefCell<BTreeMap<u64, Rc<dyn Any>>>,
    next: Cell<u64>,
}

impl Held {
    /// An object that `kept` is kept for.
    pub fn add(&self, rt: &mut Runtime, kept: Rc<dyn Any>) -> Value {
        self.sweep(rt);
        let id = self.next.get() + 1;
        self.next.set(id);
        self.all.borrow_mut().insert(id, kept);
        let object = rt.new_host_object(None, CLASS, id);
        rt.set_host_wrapper(id, &object);
        object
    }

    /// Drops what was kept for objects that are gone.
    pub fn sweep(&self, rt: &mut Runtime) {
        for gone in rt.take_freed_host_keys() {
            self.all.borrow_mut().remove(&gone);
        }
    }

    /// What is kept for `object`, if that is a `T`.
    pub fn get<T: Any>(&self, rt: &Runtime, object: Option<&Value>) -> Option<Rc<T>> {
        let kept = Rc::clone(self.all.borrow().get(&id_of(rt, object?)?)?);
        kept.downcast().ok()
    }

    /// The same, which is not kept any longer.
    pub fn take<T: Any>(&self, rt: &Runtime, object: Option<&Value>) -> Option<Rc<T>> {
        let kept = self.get(rt, object)?;
        self.all.borrow_mut().remove(&id_of(rt, object?)?);
        Some(kept)
    }
}

fn id_of(rt: &Runtime, object: &Value) -> Option<u64> {
    let (class, id) = rt.host_object(object)?;
    (class == CLASS).then_some(id)
}
