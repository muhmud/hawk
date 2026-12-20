//! Values that only one thread may use, such as the functions of its Lua, held by what
//! threads share.
//!
//! Glossary:
//!   bound  a value that the thread that made it keeps, with a number by which it finds it
//!          again. Other threads can hold and drop the number, and get nothing by it

use std::any::Any;
use std::cell::RefCell;
use std::collections::HashMap;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};

thread_local! {
    static VALUES: RefCell<HashMap<u64, Rc<dyn Any>>> = RefCell::default();
}

/// See the glossary.
///
/// NOTE: the value is dropped with this, but if another thread drops this, only once the
/// value's own thread ends.
pub struct Bound<T> {
    number: u64,
    /// It holds no `T`, so it is `Send` and `Sync` whatever `T` is.
    kind: PhantomData<fn() -> T>,
}

impl<T: 'static> Bound<T> {
    /// Binds `value` to this thread.
    pub fn new(value: T) -> Bound<T> {
        static NUMBER: AtomicU64 = AtomicU64::new(0);
        let number = NUMBER.fetch_add(1, Ordering::Relaxed);
        VALUES.with_borrow_mut(|values| values.insert(number, Rc::new(value)));
        Bound {
            number,
            kind: PhantomData,
        }
    }

    /// The value. Fails on another thread.
    pub fn get(&self) -> Result<Rc<T>> {
        let value = VALUES.with_borrow(|values| values.get(&self.number).cloned());
        let value = value.context("a function of the program can be called only by the Lua that made it")?;
        Ok(value.downcast().expect("a number is of one value"))
    }
}

impl<T> Drop for Bound<T> {
    fn drop(&mut self) {
        // NOTE: it is dropped once `VALUES` is let go, as it may hold another `Bound`.
        let value = VALUES.try_with(|values| values.borrow_mut().remove(&self.number));
        drop(value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_thread_that_made_a_value_gets_it() {
        let value = Rc::new(5);
        let bound = Bound::new(value.clone());
        assert_eq!(**bound.get().unwrap(), 5);
        std::thread::scope(|scope| scope.spawn(|| assert!(bound.get().is_err())).join().unwrap());
        assert_eq!(Rc::strong_count(&value), 2);
        drop(bound);
        assert_eq!(Rc::strong_count(&value), 1);
    }

    #[test]
    fn a_value_that_holds_a_bound_one_is_dropped_with_it() {
        let value = Rc::new(5);
        let outer = Bound::new(Bound::new(value.clone()));
        drop(outer);
        assert_eq!(Rc::strong_count(&value), 1);
    }
}
