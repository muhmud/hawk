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

use std::sync::OnceLock;

use fearless_simd::{dispatch, prelude::*, Level};
use fearless_simd_macros::simd;

fn level() -> Level {
    static LEVEL: OnceLock<Level> = OnceLock::new();
    *LEVEL.get_or_init(Level::new)
}

#[simd]
fn range_kernel<S: Simd>(simd: S, values: &[i64]) -> (i64, i64) {
    let mut chunks = values.chunks_exact(S::i64s::LEN);
    let mut least = S::i64s::splat(simd, i64::MAX);
    let mut most = S::i64s::splat(simd, i64::MIN);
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

macro_rules! compare {
    ($name:ident, $kind:ty) => {
        #[simd]
        fn $name<S: Simd>(_: S, test: Test, a: &[$kind], b: &[$kind], out: &mut [bool]) {
            let each = out.iter_mut().zip(a).zip(b);
            match test {
                Test::Eq => each.for_each(|((out, a), b)| *out = a == b),
                Test::Ne => each.for_each(|((out, a), b)| *out = a != b),
                Test::Lt => each.for_each(|((out, a), b)| *out = a < b),
                Test::Le => each.for_each(|((out, a), b)| *out = a <= b),
                Test::Gt => each.for_each(|((out, a), b)| *out = a > b),
                Test::Ge => each.for_each(|((out, a), b)| *out = a >= b),
            }
        }
    };
}

compare!(compare_wholes, i64);
compare!(compare_floats, f64);

/// Whether `test` holds of each pair of `a` and `b`, which are as long as each other.
pub fn wholes(test: Test, a: &[i64], b: &[i64]) -> Vec<bool> {
    let mut out = vec![false; a.len()];
    let level = level();
    dispatch!(level, simd => compare_wholes(simd, test, a, b, &mut out));
    out
}

/// As `wholes()`. A pair with a float that is not a number passes only `Test::Ne`.
pub fn floats(test: Test, a: &[f64], b: &[f64]) -> Vec<bool> {
    let mut out = vec![false; a.len()];
    let level = level();
    dispatch!(level, simd => compare_floats(simd, test, a, b, &mut out));
    out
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
        Work::Div => unreachable!("whole numbers are divided as floats"),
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

/// How two truths are joined.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Join {
    And,
    Or,
    /// The first and not the second.
    AndNot,
}

#[simd]
fn join_kernel<S: Simd>(_: S, join: Join, a: &[bool], b: &[bool], out: &mut [bool]) {
    let each = out.iter_mut().zip(a).zip(b);
    match join {
        Join::And => each.for_each(|((out, a), b)| *out = *a & *b),
        Join::Or => each.for_each(|((out, a), b)| *out = *a | *b),
        Join::AndNot => each.for_each(|((out, a), b)| *out = *a & !*b),
    }
}

pub fn joined(join: Join, a: &[bool], b: &[bool]) -> Vec<bool> {
    let mut out = vec![false; a.len()];
    let level = level();
    dispatch!(level, simd => join_kernel(simd, join, a, b, &mut out));
    out
}

/// The places of the true entries of `truths`, in order. Every place is written and
/// the count moves on only past a true one, so there is no branch to predict.
pub fn chosen(truths: &[bool]) -> Vec<u32> {
    let mut places = vec![0u32; truths.len()];
    let mut count = 0;
    for (place, truth) in truths.iter().enumerate() {
        places[count] = place as u32;
        count += usize::from(*truth);
    }
    places.truncate(count);
    places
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
                assert_eq!(wholes(test, &a, &b), whole, "{test:?}");
                assert_eq!(floats(test, &x, &y), float, "{test:?}");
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
            let (p, q): (Vec<bool>, Vec<bool>) = (
                a.iter().map(|value| value % 2 == 0).collect(),
                b.iter().map(|value| value % 3 == 0).collect(),
            );
            assert_eq!(
                joined(Join::And, &p, &q),
                p.iter().zip(&q).map(|(a, b)| *a && *b).collect::<Vec<_>>()
            );
            assert_eq!(
                joined(Join::Or, &p, &q),
                p.iter().zip(&q).map(|(a, b)| *a || *b).collect::<Vec<_>>()
            );
            let places: Vec<u32> = (0..count as u32).filter(|place| p[*place as usize]).collect();
            assert_eq!(chosen(&p), places);
        }
        assert_eq!(total(&[i64::MAX, i64::MAX, 1]), 2 * i128::from(i64::MAX) + 1);
        assert_eq!(total(&[i64::MIN, i64::MIN]), 2 * i128::from(i64::MIN));
    }
}
