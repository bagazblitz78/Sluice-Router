//! Fixed-point money. Balances are integer nano-units (1e-9) of the configured
//! currency; prices are integer pico-units (1e-12) per token, so a price quoted
//! per million tokens is exact to six decimal places. Charges always round up.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::str::FromStr;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("invalid amount {0:?}: expected a non-negative decimal with at most {1} fractional digits")]
pub struct ParseMoneyError(String, u32);

fn parse_fixed(s: &str, digits: u32) -> Result<i64, ParseMoneyError> {
    let err = || ParseMoneyError(s.to_string(), digits);
    let (int, frac) = s.split_once('.').unwrap_or((s, ""));
    let ok = |p: &str| p.bytes().all(|b| b.is_ascii_digit());
    if int.is_empty() || !ok(int) || !ok(frac) || (s.contains('.') && frac.is_empty()) {
        return Err(err());
    }
    let frac = frac.trim_end_matches('0');
    if frac.len() > digits as usize {
        return Err(err());
    }
    let scale = 10i64.pow(digits);
    let whole: i64 = int.parse().map_err(|_| err())?;
    let mut f: i64 = if frac.is_empty() { 0 } else { frac.parse().map_err(|_| err())? };
    f *= 10i64.pow(digits - frac.len() as u32);
    whole.checked_mul(scale).and_then(|w| w.checked_add(f)).ok_or_else(err)
}

fn fmt_fixed(v: i64, digits: u32, min_frac: usize, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    let scale = 10u64.pow(digits);
    let abs = v.unsigned_abs();
    let frac = format!("{:0w$}", abs % scale, w = digits as usize);
    let keep = frac.trim_end_matches('0').len().max(min_frac);
    write!(f, "{}{}.{}", if v < 0 { "-" } else { "" }, abs / scale, &frac[..keep])
}

macro_rules! decimal_serde {
    ($t:ty) => {
        impl Serialize for $t {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.collect_str(self)
            }
        }
        impl<'de> Deserialize<'de> for $t {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                // Strings only: a TOML/JSON float would already have lost precision.
                let s = String::deserialize(d)?;
                s.parse().map_err(serde::de::Error::custom)
            }
        }
    };
}

/// Amount in nano-units of currency.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Hash)]
pub struct Money(pub i64);

impl Money {
    pub const ZERO: Money = Money(0);
    pub fn nanos(self) -> i64 {
        self.0
    }
    pub fn saturating_add(self, o: Money) -> Money {
        Money(self.0.saturating_add(o.0))
    }
}
impl FromStr for Money {
    type Err = ParseMoneyError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_fixed(s, 9).map(Money)
    }
}
impl fmt::Display for Money {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt_fixed(self.0, 9, 2, f)
    }
}
decimal_serde!(Money);

/// Price per one million tokens, stored as pico-units per token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Hash)]
pub struct Price(pub i64);

impl FromStr for Price {
    type Err = ParseMoneyError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_fixed(s, 6).map(Price)
    }
}
impl fmt::Display for Price {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt_fixed(self.0, 6, 2, f)
    }
}
decimal_serde!(Price);

/// Complete price list for a model. Optional components fall back to a
/// conservative neighbour: cached input to input, reasoning to output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Pricing {
    pub input: Price,
    pub output: Price,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input: Option<Price>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<Price>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<Price>,
    #[serde(default)]
    pub per_request: Money,
}

impl Pricing {
    pub const FREE: Pricing =
        Pricing { input: Price(0), output: Price(0), cached_input: None, cache_write: None, reasoning: None, per_request: Money(0) };

    pub fn is_free(&self) -> bool {
        self.input.0 == 0
            && self.output.0 == 0
            && self.per_request.0 == 0
            && [self.cached_input, self.cache_write, self.reasoning].iter().flatten().all(|p| p.0 == 0)
    }

    /// Charge for known usage, rounded up to the next nano-unit.
    pub fn charge(&self, u: &crate::Usage) -> Money {
        let cached = u.cached_input.min(u.input);
        let written = u.cache_write.min(u.input - cached);
        let plain = u.input - cached - written;
        let reasoning = u.reasoning.min(u.output);
        let visible = u.output - reasoning;
        let p = |n: u64, price: Price| n as i128 * price.0 as i128;
        let pico = p(plain, self.input)
            + p(cached, self.cached_input.unwrap_or(self.input))
            + p(written, self.cache_write.unwrap_or(self.input))
            + p(visible, self.output)
            + p(reasoning, self.reasoning.unwrap_or(self.output));
        let nanos = (pico + 999) / 1000 + self.per_request.0 as i128;
        Money(i64::try_from(nanos).unwrap_or(i64::MAX))
    }

    /// Upper bound for a request with at most these token counts, whatever the
    /// split between cached/plain input or visible/reasoning output.
    pub fn max_exposure(&self, max_input: u64, max_output: u64) -> Money {
        let hi_in = [Some(self.input), self.cached_input, self.cache_write].into_iter().flatten().max();
        let hi_out = [Some(self.output), self.reasoning].into_iter().flatten().max();
        let worst = Pricing {
            input: hi_in.unwrap_or_default(),
            output: hi_out.unwrap_or_default(),
            per_request: self.per_request,
            ..Pricing::FREE
        };
        worst.charge(&crate::Usage { input: max_input, output: max_output, ..Default::default() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Usage;
    use proptest::prelude::*;

    #[test]
    fn parses_and_formats_exactly() {
        assert_eq!("5.00".parse::<Money>().unwrap(), Money(5_000_000_000));
        assert_eq!("0.000000001".parse::<Money>().unwrap(), Money(1));
        assert_eq!(Money(100_000_000).to_string(), "0.10");
        assert_eq!("0.0375".parse::<Price>().unwrap(), Price(37_500));
        for bad in ["", ".5", "5.", "-1", "1e3", "1,0", "0.0000000001", "99999999999999"] {
            assert!(bad.parse::<Money>().is_err(), "{bad}");
        }
    }

    #[test]
    fn charges_round_up() {
        let p = Pricing { input: "0.0375".parse().unwrap(), ..Pricing::FREE };
        assert_eq!(p.charge(&Usage { input: 1, ..Default::default() }), Money(38));
    }

    #[test]
    fn splits_cached_and_reasoning() {
        let p = Pricing {
            input: "3".parse().unwrap(),
            output: "15".parse().unwrap(),
            cached_input: Some("0.30".parse().unwrap()),
            ..Pricing::FREE
        };
        let u = Usage { input: 1_000_000, cached_input: 500_000, output: 100_000, reasoning: 50_000, ..Default::default() };
        assert_eq!(p.charge(&u).to_string(), "3.15");
    }

    proptest! {
        #[test]
        fn money_round_trips(n in 0i64..i64::MAX) {
            prop_assert_eq!(Money(n).to_string().parse::<Money>().unwrap(), Money(n));
        }

        #[test]
        fn exposure_bounds_every_charge(
            pi in 0i64..100_000_000, po in 0i64..100_000_000,
            pc in proptest::option::of(0i64..200_000_000), pr in proptest::option::of(0i64..200_000_000),
            i in 0u64..2_000_000, o in 0u64..200_000, c in 0u64..2_000_000, r in 0u64..200_000, w in 0u64..100_000,
        ) {
            let p = Pricing { input: Price(pi), output: Price(po), cached_input: pc.map(Price), cache_write: None, reasoning: pr.map(Price), per_request: Money(7) };
            let u = Usage { input: i, output: o, cached_input: c, cache_write: w, reasoning: r };
            prop_assert!(p.charge(&u) <= p.max_exposure(i, o));
        }
    }
}
