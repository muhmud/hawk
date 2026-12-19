//! A decimal number, kept exactly.
//!
//! Glossary:
//!   mantissa   the digits of a decimal as a whole number, e.g. 1250 for `12.50`
//!   scale      how many of those digits come after the point, e.g. 2 for `12.50`
//!   small      a decimal whose mantissa is within `MANTISSA` and whose scale is within
//!              `SCALE`, which is held without an allocation and which Lua holds as a
//!              number; see `vendor/README.md`
//!   big        any other decimal, e.g. one of 30 digits

use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;

use bigdecimal::num_bigint::BigInt;
use bigdecimal::{BigDecimal, ToPrimitive};

/// The largest mantissa of a small decimal, either side of zero.
///
/// NOTE: this is `DECMAX` of hawk's Lua, in `lobject.c`.
pub const MANTISSA: i64 = (1 << 55) - 1;

/// The largest scale of a small decimal.
///
/// NOTE: this is `LUA_DECSCALE` of hawk's Lua, in `lobject.h`.
pub const SCALE: u8 = 18;

/// The significant digits a division is rounded to when it does not come out, as in
/// `1 / 3`. A division of big decimals with more digits than this keeps as many as they have.
pub const QUOTIENT_DIGITS: u32 = 34;

/// The largest scale, either side of zero, of a big decimal read from bytes from
/// outside hawk, as one written out has a digit or a zero for each place of its scale.
pub const BIG_SCALE: i64 = 1 << 16;

/// A decimal that can be small always is, so that two equal decimals of one scale are
/// the same variant. `Small` and `Big` keep that, as only this module makes them: make a
/// decimal with `fit()`, `From<BigDecimal>` or `Small::new()`.
#[derive(Clone, Debug)]
pub enum Decimal {
    Small(Small),
    Big(Big),
}

/// The mantissa and the scale of a small decimal.
///
/// NOTE: hawk's Lua reads the scale as a place in a table of 19 powers of ten, so
/// `new()` keeps it within `SCALE`, and the mantissa within `MANTISSA`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Small {
    mantissa: i64,
    scale: u8,
}

impl Small {
    /// The small decimal of `mantissa` and `scale`, if they are one.
    pub fn new(mantissa: i64, scale: u8) -> Option<Small> {
        ((-MANTISSA..=MANTISSA).contains(&mantissa) && scale <= SCALE).then_some(Small { mantissa, scale })
    }

    pub fn mantissa(self) -> i64 {
        self.mantissa
    }

    pub fn scale(self) -> u8 {
        self.scale
    }

    /// The mantissa and the scale.
    pub fn parts(self) -> (i64, u8) {
        (self.mantissa, self.scale)
    }
}

/// A decimal that cannot be small.
#[derive(Clone, Debug)]
pub struct Big(BigDecimal);

impl std::ops::Deref for Big {
    type Target = BigDecimal;

    fn deref(&self) -> &BigDecimal {
        &self.0
    }
}

fn power(scale: u8) -> i128 {
    10i128.pow(u32::from(scale))
}

impl Decimal {
    /// The decimal of a mantissa and a scale, small if it can be.
    pub fn fit(mantissa: i128, scale: i64) -> Decimal {
        let small = i64::try_from(mantissa)
            .ok()
            .zip(u8::try_from(scale).ok())
            .and_then(|(mantissa, scale)| Small::new(mantissa, scale));
        match small {
            Some(small) => Decimal::Small(small),
            None => Decimal::Big(Big(BigDecimal::new(BigInt::from(mantissa), scale))),
        }
    }

    pub fn big(&self) -> BigDecimal {
        match self {
            Decimal::Small(small) => BigDecimal::new(BigInt::from(small.mantissa), i64::from(small.scale)),
            Decimal::Big(big) => big.0.clone(),
        }
    }

    pub fn to_f64(&self) -> Option<f64> {
        match self {
            Decimal::Small(small) => Some(small.mantissa as f64 / power(small.scale) as f64),
            Decimal::Big(big) => big.to_f64(),
        }
    }

    /// The text of the decimal without the zeros that end its fraction, which is the
    /// same for decimals that are equal, e.g. `1.5` for `1.50`.
    pub fn canonical(&self) -> String {
        match self {
            Decimal::Small(small) => {
                let (mut mantissa, mut scale) = small.parts();
                while scale > 0 && mantissa % 10 == 0 {
                    mantissa /= 10;
                    scale -= 1;
                }
                Decimal::Small(Small { mantissa, scale }).to_string()
            }
            Decimal::Big(big) => big.normalized().to_plain_string(),
        }
    }

    /// `self + other`, `self - other` with `negate`, if both are small. `None` leaves
    /// it to `BigDecimal`.
    pub fn sum(&self, other: &Decimal, negate: bool) -> Option<Decimal> {
        let (Decimal::Small(a), Decimal::Small(b)) = (self, other) else {
            return None;
        };
        let wider = a.scale.max(b.scale);
        let (a, b) = (
            i128::from(a.mantissa) * power(wider - a.scale),
            i128::from(b.mantissa) * power(wider - b.scale),
        );
        Some(Decimal::fit(if negate { a - b } else { a + b }, i64::from(wider)))
    }

    /// `self * other`, if both are small.
    pub fn product(&self, other: &Decimal) -> Option<Decimal> {
        let (Decimal::Small(a), Decimal::Small(b)) = (self, other) else {
            return None;
        };
        Some(Decimal::fit(
            i128::from(a.mantissa) * i128::from(b.mantissa),
            i64::from(a.scale) + i64::from(b.scale),
        ))
    }

    /// `self / other`, if both are small and `other` is not 0. A quotient that does not come
    /// out is rounded to `QUOTIENT_DIGITS`, half away from zero. `None` leaves it to
    /// `BigDecimal`, whose scale it has.
    pub fn quotient(&self, other: &Decimal) -> Option<Decimal> {
        let (Decimal::Small(a), Decimal::Small(b)) = (self, other) else {
            return None;
        };
        if b.mantissa == 0 {
            return None;
        }
        if a.mantissa == 0 || i128::from(b.mantissa) == power(b.scale) {
            return Some(self.clone());
        }
        let mut scale = i64::from(a.scale) - i64::from(b.scale);
        let divisor = u128::from(b.mantissa.unsigned_abs());
        let mut dividend = u128::from(a.mantissa.unsigned_abs());
        while dividend < divisor {
            dividend *= 10;
            scale += 1;
        }
        let (mut digits, mut left) = (dividend / divisor, dividend % divisor);
        let whole = scale;
        let mut room = QUOTIENT_DIGITS - digits.ilog10() - 1;
        while left > 0 && room > 0 {
            // As many digits at once as a remainder, which is less than 2^57, leaves room for.
            let more = room.min(18);
            let shifted = left * 10u128.pow(more);
            digits = digits * 10u128.pow(more) + shifted / divisor;
            left = shifted % divisor;
            room -= more;
            scale += i64::from(more);
        }
        if left == 0 {
            while scale > whole && digits % 10 == 0 {
                digits /= 10;
                scale -= 1;
            }
        } else if left * 2 >= divisor {
            digits += 1;
            if digits == 10u128.pow(QUOTIENT_DIGITS) {
                return None;
            }
        }
        let digits = digits as i128;
        let negative = (a.mantissa < 0) != (b.mantissa < 0);
        Some(Decimal::fit(if negative { -digits } else { digits }, scale))
    }
}

impl From<BigDecimal> for Decimal {
    fn from(big: BigDecimal) -> Self {
        let (mantissa, scale) = big.as_bigint_and_exponent();
        let small = mantissa
            .to_i64()
            .zip(u8::try_from(scale).ok())
            .and_then(|(mantissa, scale)| Small::new(mantissa, scale));
        match small {
            Some(small) => Decimal::Small(small),
            None => Decimal::Big(Big(big)),
        }
    }
}

impl From<i64> for Decimal {
    fn from(whole: i64) -> Self {
        Decimal::fit(whole.into(), 0)
    }
}

impl FromStr for Decimal {
    type Err = bigdecimal::ParseBigDecimalError;

    /// Reads digits with at most one point and a sign as a small decimal, and anything
    /// else as `BigDecimal` reads it.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let digits = text.strip_prefix(['-', '+']).unwrap_or(text);
        let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
        let plain = !whole.is_empty()
            && whole.len() + fraction.len() <= 16
            && whole
                .bytes()
                .chain(fraction.bytes())
                .all(|digit| digit.is_ascii_digit());
        if !plain {
            return BigDecimal::from_str(text).map(Decimal::from);
        }
        let mantissa = whole
            .bytes()
            .chain(fraction.bytes())
            .fold(0i64, |mantissa, digit| mantissa * 10 + i64::from(digit - b'0'));
        let mantissa = if text.starts_with('-') { -mantissa } else { mantissa };
        Ok(Decimal::fit(mantissa.into(), fraction.len() as i64))
    }
}

impl fmt::Display for Decimal {
    /// Writes every digit and no exponent, e.g. `12.50`.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Decimal::Small(Small { mantissa, scale: 0 }) => write!(formatter, "{mantissa}"),
            Decimal::Small(Small { mantissa, scale }) => {
                let (sign, digits) = (if *mantissa < 0 { "-" } else { "" }, mantissa.unsigned_abs());
                let power = power(*scale) as u64;
                write!(
                    formatter,
                    "{sign}{}.{:0width$}",
                    digits / power,
                    digits % power,
                    width = usize::from(*scale)
                )
            }
            Decimal::Big(big) => write!(formatter, "{}", big.0.to_plain_string()),
        }
    }
}

impl PartialEq for Decimal {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Decimal {}

impl PartialOrd for Decimal {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Decimal {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Decimal::Small(a), Decimal::Small(b)) => {
                let wider = a.scale.max(b.scale);
                (i128::from(a.mantissa) * power(wider - a.scale))
                    .cmp(&(i128::from(b.mantissa) * power(wider - b.scale)))
            }
            _ => self.big().cmp(&other.big()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Everything a small decimal does must be what `BigDecimal` does.
    #[test]
    fn a_small_decimal_matches_a_big_one() {
        let texts = [
            "0",
            "-0",
            "0.0",
            "1",
            "-1",
            "12.50",
            "-12.50",
            "0.05",
            "-0.05",
            "100",
            "100.00",
            "+7.5",
            "3.",
            "0.001",
            "99999999.99999999",
            "-99999999.99999999",
            "36028797018963967",
            "0.000000000000000001",
            "1234567.1",
        ];
        for a in texts {
            let (small, big) = (Decimal::from_str(a).unwrap(), BigDecimal::from_str(a).unwrap());
            assert_eq!(small.to_string(), big.to_plain_string(), "{a}");
            assert_eq!(small.canonical(), big.normalized().to_plain_string(), "{a}");
            assert_eq!(small.big(), big, "{a}");
            for b in texts {
                let (other, large) = (Decimal::from_str(b).unwrap(), BigDecimal::from_str(b).unwrap());
                assert_eq!(small.cmp(&other), big.cmp(&large), "{a} {b}");
                // `BigDecimal` drops the zeros that end a fraction when it multiplies by 1.
                let product = match a == "1" || b == "1" {
                    true => None,
                    false => small.product(&other),
                };
                for (ours, theirs) in [
                    (small.sum(&other, false), &big + &large),
                    (small.sum(&other, true), &big - &large),
                    (product, &big * &large),
                ] {
                    if let Some(ours) = ours {
                        assert_eq!(ours.to_string(), theirs.to_plain_string(), "{a} {b}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_decimal_is_small_only_when_it_fits() {
        let small = |text: &str| matches!(Decimal::from_str(text).unwrap(), Decimal::Small(..));
        assert!(small("12.50") && small("36028797018963967") && small("0.000000000000000001"));
        assert!(!small("36028797018963968") && !small("0.0000000000000000001") && !small("1e3"));
        assert!(!small("12345678901234567890.5"));
        assert!(Decimal::from_str("1.2.3").is_err() && Decimal::from_str("ann").is_err());
        let large = Decimal::fit(i128::from(MANTISSA), 0)
            .product(&Decimal::fit(10, 0))
            .unwrap();
        assert!(matches!(large, Decimal::Big(_)) && large.to_string() == "360287970189639670");
        assert!(matches!(
            Decimal::from(BigDecimal::from_str("2.50").unwrap()),
            Decimal::Small(small) if small.parts() == (250, 2)
        ));
    }

    mod properties {
        use proptest::prelude::*;

        use super::*;

        /// A mantissa of a small decimal, the edges and zero among them.
        fn mantissa() -> impl Strategy<Value = i64> {
            prop_oneof![
                Just(0),
                Just(MANTISSA),
                Just(-MANTISSA),
                -1000i64..1000,
                -MANTISSA..=MANTISSA,
            ]
        }

        fn small() -> impl Strategy<Value = Decimal> {
            (mantissa(), 0..=SCALE).prop_map(|(mantissa, scale)| Decimal::fit(mantissa.into(), scale.into()))
        }

        /// `decimal` as `BigDecimal` holds it, with its scale.
        fn exact(decimal: &Decimal) -> (BigDecimal, i64) {
            let big = decimal.big();
            let scale = big.fractional_digit_count();
            (big, scale)
        }

        proptest! {
            /// A small decimal writes, orders and works out what `BigDecimal` does, and a
            /// sum or a product has the scale the guide gives it.
            #[test]
            fn a_small_decimal_is_what_bigdecimal_says(a in small(), b in small()) {
                let (x, scale) = exact(&a);
                let (y, other) = exact(&b);
                prop_assert_eq!(a.to_string(), x.to_plain_string());
                prop_assert_eq!(a.canonical(), x.normalized().to_plain_string());
                prop_assert_eq!(a.cmp(&b), x.cmp(&y));
                prop_assert_eq!(a == b, x == y);
                let wider = scale.max(other);
                let sums = [(a.sum(&b, false), &x + &y), (a.sum(&b, true), &x - &y)];
                for (ours, theirs) in sums {
                    let ours = ours.expect("small decimals add");
                    prop_assert_eq!(exact(&ours), (theirs.with_scale(wider), wider));
                }
                let product = a.product(&b).expect("small decimals multiply");
                prop_assert_eq!(exact(&product), ((&x * &y).with_scale(scale + other), scale + other));
            }

            /// `fit()` gives the value it is given, small exactly when it can be.
            #[test]
            fn fit_gives_its_value_small_when_it_fits(mantissa in any::<i128>(), scale in -40i64..60) {
                let decimal = Decimal::fit(mantissa, scale);
                let big = BigDecimal::new(BigInt::from(mantissa), scale);
                prop_assert_eq!(decimal.big(), big.clone());
                let fits = i64::try_from(mantissa).is_ok_and(|mantissa| (-MANTISSA..=MANTISSA).contains(&mantissa))
                    && (0..=i64::from(SCALE)).contains(&scale);
                prop_assert_eq!(matches!(decimal, Decimal::Small(_)), fits);
                prop_assert!(matches!(
                    (Decimal::from(big), &decimal),
                    (Decimal::Small(a), Decimal::Small(b)) if a == *b
                ) || !fits);
            }
        }
    }
}
