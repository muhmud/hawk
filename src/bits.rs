//! Truths about the rows of a batch, one bit a row: which rows a test passes, which
//! are null, and which Lua must work out.
//!
//! Glossary:
//!   word   the bits of 64 rows, the first row in the lowest bit
//!
//! NOTE: the bits past `len()` in the last word are always 0. `count()`, `places()`
//! and `PartialEq` rely on it, so every way of making or changing `Bits` keeps it.

use std::ops::Range;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Bits {
    words: Vec<u64>,
    len: usize,
}

/// The mask of the bits of a last word that hold rows, for `len` rows.
fn tail(len: usize) -> u64 {
    match len % 64 {
        0 => u64::MAX,
        used => (1 << used) - 1,
    }
}

/// The bits of up to eight flags, each 0 or 1, the first in the lowest bit. Each flag
/// is moved by the multiplication to a place of its own in the top byte, with no carry.
#[inline]
pub fn packed(flags: &[u8]) -> u64 {
    let mut bytes = [0u8; 8];
    bytes[..flags.len()].copy_from_slice(flags);
    u64::from_le_bytes(bytes).wrapping_mul(0x0102_0408_1020_4080) >> 56
}

impl Bits {
    /// `len` rows, none of them set.
    pub fn zeros(len: usize) -> Bits {
        Bits {
            words: vec![0; len.div_ceil(64)],
            len,
        }
    }

    /// `len` rows, every one set.
    pub fn ones(len: usize) -> Bits {
        let mut bits = Bits {
            words: vec![u64::MAX; len.div_ceil(64)],
            len,
        };
        bits.trim();
        bits
    }

    /// `len` rows, each set as `truth` says of it.
    pub fn of(len: usize, truth: impl Fn(usize) -> bool) -> Bits {
        let words = (0..len.div_ceil(64))
            .map(|word| {
                let start = word * 64;
                (start..len.min(start + 64)).fold(0u64, |bits, row| bits | (u64::from(truth(row)) << (row - start)))
            })
            .collect();
        Bits { words, len }
    }

    /// The rows of `words`, of which the first `len` bits are rows.
    pub fn from_words(words: Vec<u64>, len: usize) -> Bits {
        debug_assert_eq!(words.len(), len.div_ceil(64));
        let mut bits = Bits { words, len };
        bits.trim();
        bits
    }

    /// Clears the bits past `len`.
    fn trim(&mut self) {
        if let Some(last) = self.words.last_mut() {
            *last &= tail(self.len);
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn words(&self) -> &[u64] {
        &self.words
    }

    pub fn get(&self, row: usize) -> bool {
        row < self.len && self.words[row / 64] >> (row % 64) & 1 == 1
    }

    pub fn set(&mut self, row: usize) {
        self.words[row / 64] |= 1 << (row % 64);
    }

    pub fn any(&self) -> bool {
        self.words.iter().any(|word| *word != 0)
    }

    pub fn count(&self) -> usize {
        self.words.iter().map(|word| word.count_ones() as usize).sum()
    }

    /// The places of the rows that are set, plus `offset`, in order.
    pub fn places(&self, offset: u32) -> Vec<u32> {
        let mut places = Vec::with_capacity(self.count());
        for (word, bits) in self.words.iter().enumerate() {
            let mut bits = *bits;
            let start = offset + (word * 64) as u32;
            while bits != 0 {
                places.push(start + bits.trailing_zeros());
                bits &= bits - 1;
            }
        }
        places
    }

    fn joined(&self, other: &Bits, join: impl Fn(u64, u64) -> u64) -> Bits {
        debug_assert_eq!(self.len, other.len);
        let words = self.words.iter().zip(&other.words).map(|(a, b)| join(*a, *b)).collect();
        let mut bits = Bits { words, len: self.len };
        bits.trim();
        bits
    }

    pub fn and(&self, other: &Bits) -> Bits {
        self.joined(other, |a, b| a & b)
    }

    pub fn or(&self, other: &Bits) -> Bits {
        self.joined(other, |a, b| a | b)
    }

    /// The rows set here and not in `other`.
    pub fn and_not(&self, other: &Bits) -> Bits {
        self.joined(other, |a, b| a & !b)
    }

    pub fn xor(&self, other: &Bits) -> Bits {
        self.joined(other, |a, b| a ^ b)
    }

    pub fn not(&self) -> Bits {
        let mut bits = Bits {
            words: self.words.iter().map(|word| !word).collect(),
            len: self.len,
        };
        bits.trim();
        bits
    }

    /// Each row as `this` has it where `mask` is set, and as `other` has it elsewhere.
    pub fn select(mask: &Bits, this: &Bits, other: &Bits) -> Bits {
        debug_assert!(mask.len == this.len && this.len == other.len);
        let words = mask
            .words
            .iter()
            .zip(&this.words)
            .zip(&other.words)
            .map(|((mask, this), other)| (mask & this) | (!mask & other))
            .collect();
        Bits { words, len: mask.len }
    }

    /// The rows in `range`.
    pub fn part(&self, range: Range<usize>) -> Bits {
        let len = range.len();
        let (first, shift) = (range.start / 64, range.start % 64);
        let words = (0..len.div_ceil(64))
            .map(|word| {
                let low = self.words[first + word] >> shift;
                match (shift, self.words.get(first + word + 1)) {
                    (0, _) | (_, None) => low,
                    (shift, Some(high)) => low | (high << (64 - shift)),
                }
            })
            .collect();
        let mut bits = Bits { words, len };
        bits.trim();
        bits
    }

    /// Adds `count` rows after these, of which the first is the lowest bit of `word`.
    /// `count` is at most 64.
    pub fn push(&mut self, word: u64, count: usize) {
        if count == 0 {
            return;
        }
        let word = word & tail(count);
        match self.len % 64 {
            0 => self.words.push(word),
            shift => {
                *self
                    .words
                    .last_mut()
                    .expect("a length that is not a multiple of 64 has a word") |= word << shift;
                if shift + count > 64 {
                    self.words.push(word >> (64 - shift));
                }
            }
        }
        self.len += count;
    }

    /// Adds `count` rows after these, each set as `bit` says.
    pub fn push_run(&mut self, bit: bool, count: usize) {
        let word = if bit { u64::MAX } else { 0 };
        let mut left = count;
        while left > 0 {
            let some = left.min(64);
            self.push(word, some);
            left -= some;
        }
    }

    /// Adds the rows of `more` after these.
    pub fn extend(&mut self, more: &Bits) {
        let shift = self.len % 64;
        if shift == 0 {
            self.words.extend_from_slice(&more.words);
        } else {
            for word in &more.words {
                *self
                    .words
                    .last_mut()
                    .expect("a length that is not a multiple of 64 has a word") |= word << shift;
                self.words.push(word >> (64 - shift));
            }
        }
        self.len += more.len;
        self.words.truncate(self.len.div_ceil(64));
        self.trim();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn truths(len: usize, seed: u64) -> Vec<bool> {
        let mut state = seed;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state.is_multiple_of(3)
            })
            .collect()
    }

    fn of(truths: &[bool]) -> Bits {
        Bits::of(truths.len(), |row| truths[row])
    }

    /// Every operation against the same done a row at a time, at lengths either side
    /// of a word.
    #[test]
    fn bits_give_what_rows_of_truths_give() {
        for len in [0, 1, 7, 63, 64, 65, 127, 128, 129, 1000] {
            let (a, b, m) = (truths(len, 7), truths(len, 11), truths(len, 13));
            let (x, y, z) = (of(&a), of(&b), of(&m));
            let rows = |bits: &Bits| (0..len).map(|row| bits.get(row)).collect::<Vec<_>>();
            assert_eq!(rows(&x), a);
            let zipped = |f: fn(bool, bool) -> bool| a.iter().zip(&b).map(|(a, b)| f(*a, *b)).collect::<Vec<_>>();
            assert_eq!(rows(&x.and(&y)), zipped(|a, b| a && b));
            assert_eq!(rows(&x.or(&y)), zipped(|a, b| a || b));
            assert_eq!(rows(&x.and_not(&y)), zipped(|a, b| a && !b));
            assert_eq!(rows(&x.xor(&y)), zipped(|a, b| a != b));
            assert_eq!(x.not(), of(&a.iter().map(|a| !a).collect::<Vec<_>>()));
            let selected: Vec<bool> = (0..len).map(|row| if m[row] { a[row] } else { b[row] }).collect();
            assert_eq!(Bits::select(&z, &x, &y), of(&selected));
            assert_eq!(x.count(), a.iter().filter(|a| **a).count());
            assert_eq!(x.any(), a.contains(&true));
            let places: Vec<u32> = (0..len as u32)
                .filter(|row| a[*row as usize])
                .map(|row| row + 5)
                .collect();
            assert_eq!(x.places(5), places);
            assert_eq!(Bits::ones(len), of(&vec![true; len]));
            assert_eq!(Bits::zeros(len), of(&vec![false; len]));
            for start in [0, 1, 30, 64, 70] {
                for end in [start, start + 1, start + 63, start + 64, start + 200] {
                    if end <= len {
                        assert_eq!(x.part(start..end), of(&a[start..end]), "{len} {start}..{end}");
                    }
                }
            }
            for split in [0, 1, len / 3, len].into_iter().filter(|split| *split <= len) {
                let mut joined = of(&a[..split]);
                joined.extend(&of(&a[split..]));
                assert_eq!(joined, x, "{len} split at {split}");
            }
            // Pieces of every size up to a word, at every offset in a word.
            let mut pushed = Bits::zeros(0);
            let mut at = 0;
            for size in (1..=64).cycle() {
                if at == len {
                    break;
                }
                let end = (at + size).min(len);
                pushed.push(x.part(at..end).words()[0], end - at);
                at = end;
            }
            assert_eq!(pushed, x, "{len} pushed");
            let mut runs = Bits::zeros(0);
            runs.push_run(true, len / 3);
            runs.push_run(false, len - len / 3);
            assert_eq!(runs, Bits::of(len, |row| row < len / 3));
            let flags: Vec<u8> = a.iter().take(8).map(|a| u8::from(*a)).collect();
            let expected = flags
                .iter()
                .enumerate()
                .fold(0, |bits, (row, flag)| bits | u64::from(*flag) << row);
            assert_eq!(packed(&flags), expected);
        }
    }
}
