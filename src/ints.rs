//! Numbers for keys that are whole numbers.

use std::hash::{BuildHasher, Hasher};

/// Gives each distinct key, a list of `width` whole numbers, a number from 0 in the order the
/// keys are first met.
pub struct Ints {
    width: usize,
    /// The keys in the order of their numbers, one after the other.
    keys: Vec<i64>,
    count: usize,
    lookup: Lookup,
}

enum Lookup {
    /// The number of each key from the first to the last, or `Ints::NONE`.
    Near(i64, Vec<u32>),
    Hashed(hashbrown::HashTable<u32>),
}

impl Ints {
    /// In place of a number.
    pub const NONE: u32 = u32::MAX;

    pub fn new(width: usize) -> Ints {
        Ints {
            width,
            keys: Vec::new(),
            count: 0,
            lookup: Lookup::Hashed(hashbrown::HashTable::new()),
        }
    }

    /// For keys of one number from `least` to `most`, which takes room for every number
    /// between them.
    pub fn between(least: i64, most: i64) -> Ints {
        Ints {
            lookup: Lookup::Near(least, vec![Self::NONE; most.abs_diff(least) as usize + 1]),
            ..Ints::new(1)
        }
    }

    /// The keys in the order of their numbers, one after the other.
    pub fn keys(&self) -> &[i64] {
        &self.keys
    }

    /// How many keys have been met.
    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The number of `key`, which is `len()` as it was before if the key is new.
    pub fn number(&mut self, key: &[i64]) -> u32 {
        let next = self.count as u32;
        let (keys, width) = (&self.keys, self.width);
        let held = |number: u32| &keys[number as usize * width..][..width];
        let found = match &mut self.lookup {
            Lookup::Near(least, numbers) => {
                let slot = &mut numbers[key[0].abs_diff(*least) as usize];
                if *slot == Self::NONE {
                    *slot = next;
                }
                *slot
            }
            Lookup::Hashed(table) => {
                let same = |number: &u32| held(*number) == key;
                let entry = table.entry(hashed(key), same, |number| hashed(held(*number)));
                *entry.or_insert(next).get()
            }
        };
        if found == next {
            self.keys.extend_from_slice(key);
            self.count += 1;
        }
        found
    }

    /// The number of `key`, or `NONE` if it has not been met.
    pub fn find(&self, key: &[i64]) -> u32 {
        match &self.lookup {
            Lookup::Near(least, numbers) => match key[0].checked_sub(*least).map(usize::try_from) {
                Some(Ok(at)) => numbers.get(at).copied().unwrap_or(Self::NONE),
                _ => Self::NONE,
            },
            Lookup::Hashed(table) => {
                let held = |number: &u32| &self.keys[*number as usize * self.width..][..self.width];
                let found = table.find(hashed(key), |number| held(number) == key);
                found.copied().unwrap_or(Self::NONE)
            }
        }
    }
}

fn hashed(key: &[i64]) -> u64 {
    let mut hasher = foldhash::fast::FixedState::default().build_hasher();
    key.iter().for_each(|value| hasher.write_i64(*value));
    hasher.finish()
}
