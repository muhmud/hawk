//! Loops over the values of a column, compiled for each instruction set the processor
//! may have, with the one it has chosen as the program runs; see `fearless_simd`.
//!
//! Glossary:
//!   kernel   one such loop, e.g. `total()`. It is generic over `Simd`, marked
//!            `#[simd]`, and called through `dispatch!`
//!   level    the instruction set of the processor hawk is running on, e.g. AVX2
//!
//! NOTE: a kernel must give what the plain loop it stands for gives. Integer kernels
//! wrap, so a caller that needs an exact answer checks with `range()` that nothing
//! can overflow, and floats are never added in another order.
//!
//! An integer kernel that folds values keeps `CHAINS` accumulators and combines them at
//! the end, so that each step need not wait for the one before. Integers give the same
//! answer in any order.

use std::sync::OnceLock;

use fearless_simd::{dispatch, prelude::*, Level};

use crate::bits::{packed, Bits};
use fearless_simd_macros::simd;

/// How many accumulators a kernel that folds values keeps.
const CHAINS: usize = 4;

/// The lane masks for the rows that `word`, a word of `Bits`, sets in a run of
/// `S::i64s::LEN` rows starting at `row`: all ones for a set row and zero otherwise.
#[inline(always)]
fn chosen<S: Simd>(simd: S, word: u64, row: usize, places: S::i64s) -> <S::i64s as SimdBase<S>>::Mask {
    (S::i64s::splat(simd, (word >> row) as i64) & places).simd_ne(S::i64s::splat(simd, 0))
}

/// The vector whose lane `n` is `1 << n`, for `chosen()`.
#[inline(always)]
fn places<S: Simd>(simd: S) -> S::i64s {
    let mut places = [0i64; 64];
    for (lane, place) in places.iter_mut().enumerate().take(S::i64s::LEN) {
        *place = 1 << lane;
    }
    S::i64s::from_slice(simd, &places[..S::i64s::LEN])
}

fn level() -> Level {
    static LEVEL: OnceLock<Level> = OnceLock::new();
    *LEVEL.get_or_init(Level::new)
}

#[simd]
fn range_kernel<S: Simd>(simd: S, values: &[i64]) -> (i64, i64) {
    let width = S::i64s::LEN;
    let mut blocks = values.chunks_exact(CHAINS * width);
    let mut least = [S::i64s::splat(simd, i64::MAX); CHAINS];
    let mut most = [S::i64s::splat(simd, i64::MIN); CHAINS];
    for block in &mut blocks {
        for chain in 0..CHAINS {
            let lanes = S::i64s::from_slice(simd, &block[chain * width..(chain + 1) * width]);
            least[chain] = least[chain].min(lanes);
            most[chain] = most[chain].max(lanes);
        }
    }
    let mut least = least.into_iter().reduce(|a, b| a.min(b)).expect("there are chains");
    let mut most = most.into_iter().reduce(|a, b| a.max(b)).expect("there are chains");
    let mut chunks = blocks.remainder().chunks_exact(width);
    for chunk in &mut chunks {
        let lanes = S::i64s::from_slice(simd, chunk);
        least = least.min(lanes);
        most = most.max(lanes);
    }
    let (mut least, mut most) = (least.reduce_min(), most.reduce_max());
    for value in chunks.remainder() {
        least = least.min(*value);
        most = most.max(*value);
    }
    (least, most)
}

/// The least and the greatest of `values`, or `None` if there are none.
pub fn range(values: &[i64]) -> Option<(i64, i64)> {
    let level = level();
    (!values.is_empty()).then(|| dispatch!(level, simd => range_kernel(simd, values)))
}

/// The greatest distance from zero among `values`.
pub fn reach(values: &[i64]) -> u64 {
    range(values).map_or(0, |(least, most)| least.unsigned_abs().max(most.unsigned_abs()))
}

#[simd]
fn total_kernel<S: Simd>(simd: S, values: &[i64]) -> i64 {
    let mut chunks = values.chunks_exact(S::i64s::LEN);
    let mut totals = S::i64s::splat(simd, 0);
    for chunk in &mut chunks {
        totals += S::i64s::from_slice(simd, chunk);
    }
    let lanes = totals
        .as_slice()
        .iter()
        .fold(0i64, |total, lane| total.wrapping_add(*lane));
    chunks
        .remainder()
        .iter()
        .fold(lanes, |total, value| total.wrapping_add(*value))
}

/// The sum of `values`, exactly.
pub fn total(values: &[i64]) -> i128 {
    // No sum of this many values this far from zero can pass the largest integer.
    if u128::from(reach(values)) * values.len() as u128 > i64::MAX as u128 {
        return values.iter().map(|value| i128::from(*value)).sum();
    }
    let level = level();
    i128::from(dispatch!(level, simd => total_kernel(simd, values)))
}

/// NOTE: a word covers 64 rows, which `CHAINS` runs of `S::i64s::LEN` lanes divide
/// for every level. The rows of a last word that covers fewer are added one at a time.
#[simd]
fn masked_total_kernel<S: Simd>(simd: S, values: &[i64], words: &[u64], absolute: bool) -> i64 {
    let width = S::i64s::LEN;
    let (places, zero) = (places(simd), S::i64s::splat(simd, 0));
    let mut totals = [zero; CHAINS];
    let mut rest = 0i64;
    for (word, chunk) in words.iter().zip(values.chunks(64)) {
        let word = *word;
        if word == 0 {
            continue;
        }
        if chunk.len() < 64 {
            for (row, value) in chunk.iter().enumerate() {
                let value = if absolute { value.wrapping_abs() } else { *value };
                rest = rest.wrapping_add(value & ((word >> row) & 1).wrapping_neg() as i64);
            }
            continue;
        }
        for (block, values) in chunk.chunks_exact(CHAINS * width).enumerate() {
            for chain in 0..CHAINS {
                let mut lanes = S::i64s::from_slice(simd, &values[chain * width..(chain + 1) * width]);
                if absolute {
                    lanes = lanes.simd_lt(zero).select(zero - lanes, lanes);
                }
                totals[chain] += match word {
                    u64::MAX => lanes,
                    _ => chosen(simd, word, (block * CHAINS + chain) * width, places).select(lanes, zero),
                };
            }
        }
    }
    let totals = totals.into_iter().reduce(|a, b| a + b).expect("there are chains");
    totals
        .as_slice()
        .iter()
        .fold(rest, |total, lane| total.wrapping_add(*lane))
}

/// The sum of the `values` whose rows `mask` sets, exactly, or with `absolute` the sum
/// of their distances from zero.
pub fn masked_total(values: &[i64], mask: &Bits, absolute: bool) -> i128 {
    let count = mask.count() as u128;
    // The kernel wraps, so it is used only when no sum of this many values this far
    // from zero can pass the largest integer.
    if u128::from(reach(values)) * count > i64::MAX as u128 {
        let chosen = mask.places(0).into_iter().map(|row| values[row as usize]);
        return match absolute {
            true => chosen.map(|value| i128::from(value.unsigned_abs())).sum(),
            false => chosen.map(i128::from).sum(),
        };
    }
    let level = level();
    i128::from(dispatch!(level, simd => masked_total_kernel(simd, values, mask.words(), absolute)))
}

/// NOTE: words are taken as `masked_total_kernel()` takes them.
#[simd]
fn masked_bound_kernel<S: Simd>(simd: S, values: &[i64], words: &[u64], least: bool) -> i64 {
    let width = S::i64s::LEN;
    let none = if least { i64::MAX } else { i64::MIN };
    let (places, nones) = (places(simd), S::i64s::splat(simd, none));
    let bound = |a: S::i64s, b: S::i64s| if least { a.min(b) } else { a.max(b) };
    let mut bounds = [nones; CHAINS];
    let mut rest = none;
    for (word, chunk) in words.iter().zip(values.chunks(64)) {
        let word = *word;
        if word == 0 {
            continue;
        }
        if chunk.len() < 64 {
            for (row, value) in chunk.iter().enumerate() {
                if (word >> row) & 1 == 1 {
                    rest = if least { rest.min(*value) } else { rest.max(*value) };
                }
            }
            continue;
        }
        for (block, values) in chunk.chunks_exact(CHAINS * width).enumerate() {
            for chain in 0..CHAINS {
                let lanes = S::i64s::from_slice(simd, &values[chain * width..(chain + 1) * width]);
                let chosen = chosen(simd, word, (block * CHAINS + chain) * width, places).select(lanes, nones);
                bounds[chain] = bound(bounds[chain], chosen);
            }
        }
    }
    let bounds = bounds.into_iter().reduce(bound).expect("there are chains");
    match least {
        true => rest.min(bounds.reduce_min()),
        false => rest.max(bounds.reduce_max()),
    }
}

/// The least of the `values` whose rows `mask` sets, or with `least` false the
/// greatest, or `None` if it sets none.
pub fn masked_bound(values: &[i64], mask: &Bits, least: bool) -> Option<i64> {
    if mask.count() == 0 {
        return None;
    }
    let level = level();
    Some(dispatch!(level, simd => masked_bound_kernel(simd, values, mask.words(), least)))
}

/// A comparison of two values.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Test {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// Compares 64 pairs at a time into a flag for each, which vectorises, and packs the
/// flags into a word of `Bits`.
macro_rules! compare {
    ($name:ident, $kind:ty) => {
        #[simd]
        fn $name<S: Simd>(_: S, test: Test, a: &[$kind], b: &[$kind], out: &mut [u64]) {
            let mut flags = [0u8; 64];
            for ((word, a), b) in out.iter_mut().zip(a.chunks(64)).zip(b.chunks(64)) {
                let each = flags.iter_mut().zip(a).zip(b);
                match test {
                    Test::Eq => each.for_each(|((flag, a), b)| *flag = u8::from(a == b)),
                    Test::Ne => each.for_each(|((flag, a), b)| *flag = u8::from(a != b)),
                    Test::Lt => each.for_each(|((flag, a), b)| *flag = u8::from(a < b)),
                    Test::Le => each.for_each(|((flag, a), b)| *flag = u8::from(a <= b)),
                    Test::Gt => each.for_each(|((flag, a), b)| *flag = u8::from(a > b)),
                    Test::Ge => each.for_each(|((flag, a), b)| *flag = u8::from(a >= b)),
                }
                *word = flags[..a.len()]
                    .chunks(8)
                    .enumerate()
                    .fold(0, |word, (byte, flags)| word | packed(flags) << (8 * byte));
            }
        }
    };
}

compare!(compare_wholes, i64);
compare!(compare_floats, f64);

/// Whether `test` holds of each pair of `a` and `b`, which are as long as each other.
pub fn wholes(test: Test, a: &[i64], b: &[i64]) -> Bits {
    let mut words = vec![0; a.len().div_ceil(64)];
    let level = level();
    dispatch!(level, simd => compare_wholes(simd, test, a, b, &mut words));
    Bits::from_words(words, a.len())
}

/// As `wholes()`. A pair with a float that is not a number passes only `Test::Ne`.
pub fn floats(test: Test, a: &[f64], b: &[f64]) -> Bits {
    let mut words = vec![0; a.len().div_ceil(64)];
    let level = level();
    dispatch!(level, simd => compare_floats(simd, test, a, b, &mut words));
    Bits::from_words(words, a.len())
}

/// One of the four operations of arithmetic.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Work {
    Add,
    Sub,
    Mul,
    Div,
}

#[simd]
fn work_wholes<S: Simd>(_: S, work: Work, a: &[i64], b: &[i64], out: &mut [i64]) {
    let each = out.iter_mut().zip(a).zip(b);
    match work {
        Work::Add => each.for_each(|((out, a), b)| *out = a.wrapping_add(*b)),
        Work::Sub => each.for_each(|((out, a), b)| *out = a.wrapping_sub(*b)),
        Work::Mul => each.for_each(|((out, a), b)| *out = a.wrapping_mul(*b)),
        Work::Div => unreachable!("whole numbers divide to decimals, which Lua works out"),
    }
}

/// `a work b` for each pair, wrapping as Lua's integers do. `work` is not `Work::Div`.
pub fn worked(work: Work, a: &[i64], b: &[i64]) -> Vec<i64> {
    let mut out = vec![0; a.len()];
    let level = level();
    dispatch!(level, simd => work_wholes(simd, work, a, b, &mut out));
    out
}

#[simd]
fn work_floats<S: Simd>(_: S, work: Work, a: &[f64], b: &[f64], out: &mut [f64]) {
    let each = out.iter_mut().zip(a).zip(b);
    match work {
        Work::Add => each.for_each(|((out, a), b)| *out = a + b),
        Work::Sub => each.for_each(|((out, a), b)| *out = a - b),
        Work::Mul => each.for_each(|((out, a), b)| *out = a * b),
        Work::Div => each.for_each(|((out, a), b)| *out = a / b),
    }
}

pub fn worked_floats(work: Work, a: &[f64], b: &[f64]) -> Vec<f64> {
    let mut out = vec![0.0; a.len()];
    let level = level();
    dispatch!(level, simd => work_floats(simd, work, a, b, &mut out));
    out
}

#[simd]
fn scale_kernel<S: Simd>(_: S, values: &[i64], by: i64, out: &mut [i64]) {
    out.iter_mut()
        .zip(values)
        .for_each(|(out, value)| *out = value.wrapping_mul(by));
}

/// Each of `values` times `by`, wrapping.
pub fn scaled(values: &[i64], by: i64) -> Vec<i64> {
    let mut out = vec![0; values.len()];
    let level = level();
    dispatch!(level, simd => scale_kernel(simd, values, by, &mut out));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn numbers(count: usize) -> Vec<i64> {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        (0..count)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                (seed as i64) >> (seed % 60)
            })
            .collect()
    }

    /// The levels this processor has: the one it chose, and SSE4.2 and the baseline
    /// below it, which have narrower vectors.
    fn levels() -> Vec<Level> {
        let mut levels = vec![level(), Level::baseline()];
        if let Some(sse) = level().as_sse4_2() {
            levels.push(Level::Sse4_2(sse));
        }
        levels
    }

    /// The masked kernels against plain loops at every level, over lengths either side
    /// of a word, with masks that choose no row, every row and some rows.
    #[test]
    fn masked_kernels_give_what_plain_loops_give() {
        for count in [0, 1, 63, 64, 65, 127, 128, 1000, 4096 + 37] {
            let mut values = numbers(count);
            if count > 3 {
                values[3] = i64::MIN;
            }
            for (index, mask) in [
                Bits::of(count, |_| false),
                Bits::of(count, |_| true),
                Bits::of(count, |row| row % 3 != 1),
                Bits::of(count, |row| values[row] % 5 == 0),
            ]
            .iter()
            .enumerate()
            {
                let chosen = || (0..count).filter(|row| mask.get(*row)).map(|row| values[row]);
                let total = chosen().fold(0i64, |total, value| total.wrapping_add(value));
                let reach = chosen().fold(0i64, |total, value| total.wrapping_add(value.wrapping_abs()));
                let least = chosen().min().unwrap_or(i64::MAX);
                let most = chosen().max().unwrap_or(i64::MIN);
                for level in levels() {
                    let words = mask.words();
                    let case = format!("{count} rows, mask {index}, {level:?}");
                    assert_eq!(
                        dispatch!(level, simd => masked_total_kernel(simd, &values, words, false)),
                        total,
                        "{case}"
                    );
                    assert_eq!(
                        dispatch!(level, simd => masked_total_kernel(simd, &values, words, true)),
                        reach,
                        "{case}"
                    );
                    assert_eq!(
                        dispatch!(level, simd => masked_bound_kernel(simd, &values, words, true)),
                        least,
                        "{case}"
                    );
                    assert_eq!(
                        dispatch!(level, simd => masked_bound_kernel(simd, &values, words, false)),
                        most,
                        "{case}"
                    );
                    if count > 0 {
                        let range = dispatch!(level, simd => range_kernel(simd, &values));
                        let plain = (*values.iter().min().unwrap(), *values.iter().max().unwrap());
                        assert_eq!(range, plain, "{case}");
                    }
                }
            }
        }
    }

    /// Every kernel against the plain loop it stands for, at lengths either side of a
    /// vector's width.
    #[test]
    fn kernels_give_what_plain_loops_give() {
        for count in [0, 1, 3, 4, 7, 8, 9, 31, 64, 1000] {
            let (a, b) = (numbers(count), numbers(count + 5)[5..].to_vec());
            assert_eq!(range(&a), a.iter().min().copied().zip(a.iter().max().copied()));
            assert_eq!(total(&a), a.iter().map(|value| i128::from(*value)).sum::<i128>());
            let small: Vec<i64> = a.iter().map(|value| value % 1000).collect();
            assert_eq!(
                total(&small),
                small.iter().map(|value| i128::from(*value)).sum::<i128>()
            );
            let (x, y): (Vec<f64>, Vec<f64>) = (
                a.iter().map(|value| *value as f64 / 7.0).collect(),
                b.iter()
                    .map(|value| if value % 5 == 0 { f64::NAN } else { *value as f64 })
                    .collect(),
            );
            let pairs = || a.iter().zip(&b);
            let reals = || x.iter().zip(&y);
            for (test, whole, float) in [
                (
                    Test::Eq,
                    pairs().map(|(a, b)| a == b).collect::<Vec<_>>(),
                    reals().map(|(a, b)| a == b).collect::<Vec<_>>(),
                ),
                (
                    Test::Ne,
                    pairs().map(|(a, b)| a != b).collect(),
                    reals().map(|(a, b)| a != b).collect(),
                ),
                (
                    Test::Lt,
                    pairs().map(|(a, b)| a < b).collect(),
                    reals().map(|(a, b)| a < b).collect(),
                ),
                (
                    Test::Le,
                    pairs().map(|(a, b)| a <= b).collect(),
                    reals().map(|(a, b)| a <= b).collect(),
                ),
                (
                    Test::Gt,
                    pairs().map(|(a, b)| a > b).collect(),
                    reals().map(|(a, b)| a > b).collect(),
                ),
                (
                    Test::Ge,
                    pairs().map(|(a, b)| a >= b).collect(),
                    reals().map(|(a, b)| a >= b).collect(),
                ),
            ] {
                let of = |truths: &[bool]| Bits::of(truths.len(), |row| truths[row]);
                assert_eq!(wholes(test, &a, &b), of(&whole), "{test:?}");
                assert_eq!(floats(test, &x, &y), of(&float), "{test:?}");
            }
            assert_eq!(
                worked(Work::Add, &a, &b),
                pairs().map(|(a, b)| a.wrapping_add(*b)).collect::<Vec<_>>()
            );
            assert_eq!(
                worked(Work::Sub, &a, &b),
                pairs().map(|(a, b)| a.wrapping_sub(*b)).collect::<Vec<_>>()
            );
            assert_eq!(
                worked(Work::Mul, &a, &b),
                pairs().map(|(a, b)| a.wrapping_mul(*b)).collect::<Vec<_>>()
            );
            assert_eq!(
                scaled(&a, 1000),
                a.iter().map(|value| value.wrapping_mul(1000)).collect::<Vec<_>>()
            );
            let bits = |values: Vec<f64>| values.into_iter().map(f64::to_bits).collect::<Vec<_>>();
            assert_eq!(
                bits(worked_floats(Work::Div, &x, &y)),
                bits(reals().map(|(a, b)| a / b).collect())
            );
            assert_eq!(
                bits(worked_floats(Work::Mul, &x, &y)),
                bits(reals().map(|(a, b)| a * b).collect())
            );
        }
        for count in [0, 1, 63, 64, 65, 200, 1000] {
            let values = numbers(count);
            let small: Vec<i64> = values.iter().map(|value| value % 1000).collect();
            for (seed, every) in [(0, 1), (1, 3), (2, 64), (3, 1_000_000)] {
                let mask = Bits::of(count, |row| (row + seed) % every == 0);
                let set = || (0..count).filter(|row| mask.get(*row));
                for values in [&values, &small] {
                    let expected = (
                        set().map(|row| i128::from(values[row])).sum::<i128>(),
                        set().map(|row| u128::from(values[row].unsigned_abs())).sum::<u128>(),
                    );
                    assert_eq!(masked_total(values, &mask, false), expected.0, "{count} {every}");
                    assert_eq!(masked_total(values, &mask, true) as u128, expected.1, "{count} {every}");
                    assert_eq!(masked_bound(values, &mask, true), set().map(|row| values[row]).min());
                    assert_eq!(masked_bound(values, &mask, false), set().map(|row| values[row]).max());
                }
            }
        }
        assert_eq!(total(&[i64::MAX, i64::MAX, 1]), 2 * i128::from(i64::MAX) + 1);
        assert_eq!(total(&[i64::MIN, i64::MIN]), 2 * i128::from(i64::MIN));
    }
}
