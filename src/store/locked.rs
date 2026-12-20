//! What a store's fields are kept in, so that threads can share the store.

use std::marker::PhantomData;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::{RwLock, RwLockReadGuard, RwLockWriteGuard};

/// A value that threads read and write in turn. It is used as a `RefCell` is, and for a value
/// that is `Copy`, as a `Cell` is.
///
/// NOTE: where a `RefCell` panics, as when a thread changes what it has borrowed, this waits
/// for ever. So let what `borrow()` gives go before anything that may change the value.
#[derive(Default)]
pub struct Locked<T>(RwLock<T>);

impl<T> Locked<T> {
    pub const fn new(value: T) -> Locked<T> {
        Locked(RwLock::new(value))
    }

    /// NOTE: a thread may borrow a value that it has borrowed already, even while another
    /// waits to change it.
    pub fn borrow(&self) -> RwLockReadGuard<'_, T> {
        self.0.read_recursive()
    }

    pub fn borrow_mut(&self) -> RwLockWriteGuard<'_, T> {
        self.0.write()
    }

    /// Sets the value, and gives the one there was.
    pub fn replace(&self, value: T) -> T {
        std::mem::replace(&mut *self.0.write(), value)
    }

    pub fn set(&self, value: T) {
        // The one there was is dropped once the lock is let go.
        drop(self.replace(value));
    }
}

impl<T: Copy> Locked<T> {
    pub fn get(&self) -> T {
        *self.borrow()
    }
}

impl<T: Clone> Clone for Locked<T> {
    fn clone(&self) -> Locked<T> {
        Locked::new(self.borrow().clone())
    }
}

/// A number or a flag that threads read and write, used as a `Cell` is.
///
/// NOTE: a `get()` and a `set()` after it are not one change, so only the thread that may
/// write the store does the two.
pub struct Word<T> {
    held: AtomicU64,
    kind: PhantomData<T>,
}

/// What a `Word` can hold.
pub trait Small: Copy {
    fn to(self) -> u64;
    fn of(held: u64) -> Self;
}

impl<T: Small> Word<T> {
    pub fn new(value: T) -> Word<T> {
        Word {
            held: AtomicU64::new(value.to()),
            kind: PhantomData,
        }
    }

    pub fn get(&self) -> T {
        T::of(self.held.load(Ordering::Acquire))
    }

    pub fn set(&self, value: T) {
        self.held.store(value.to(), Ordering::Release);
    }

    /// Sets the value, and gives the one there was.
    pub fn replace(&self, value: T) -> T {
        T::of(self.held.swap(value.to(), Ordering::AcqRel))
    }
}

impl Small for u64 {
    fn to(self) -> u64 {
        self
    }

    fn of(held: u64) -> u64 {
        held
    }
}

impl Small for i64 {
    fn to(self) -> u64 {
        self as u64
    }

    fn of(held: u64) -> i64 {
        held as i64
    }
}

impl Small for usize {
    fn to(self) -> u64 {
        self as u64
    }

    fn of(held: u64) -> usize {
        held as usize
    }
}

impl Small for bool {
    fn to(self) -> u64 {
        self as u64
    }

    fn of(held: u64) -> bool {
        held != 0
    }
}

impl Small for Option<bool> {
    fn to(self) -> u64 {
        match self {
            None => 0,
            Some(flag) => 1 + flag as u64,
        }
    }

    fn of(held: u64) -> Option<bool> {
        (held != 0).then_some(held == 2)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_word_gives_back_what_it_was_set_to() {
        fn check<T: Small + PartialEq + std::fmt::Debug>(values: &[T]) {
            for value in values {
                let word = Word::new(values[0]);
                word.set(*value);
                assert_eq!(word.get(), *value);
                assert_eq!(word.replace(values[0]), *value);
            }
        }
        check(&[0, 1, u64::MAX]);
        check(&[0, -1, i64::MIN, i64::MAX]);
        check(&[0, usize::MAX]);
        check(&[false, true]);
        check(&[None, Some(false), Some(true)]);
    }
}
