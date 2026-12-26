//! A coin amount an indexer writes as a JSON number of whole coins, as
//! Insight, WhatsOnChain and the Bitcoin Cash REST API do. It is read as the
//! exact text of that number, never through a float, and refused unless it
//! is a whole number of the coin's smallest unit: a negative amount, one
//! with more decimals than the coin has, or one past `u64` fails the answer
//! as undecodable rather than reading as something else.

use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;

/// Every coin these indexers serve counts eight decimals.
const DECIMALS: u32 = 8;

/// The JSON number `number`, in whole coins of `decimals` decimals, as that
/// many smallest units; `None` when it is not a whole number of them.
pub(crate) fn units(number: &str, decimals: u32) -> Option<u64> {
    let (mantissa, exponent) = match number.find(['e', 'E']) {
        Some(at) => (&number[..at], number[at + 1..].parse::<i64>().ok()?),
        None => (number, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if whole.is_empty()
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        // A sign, or not a number at all.
        return None;
    }
    let digits = format!("{whole}{fraction}");
    let significant = digits.trim_start_matches('0').trim_end_matches('0');
    if significant.is_empty() {
        return Some(0);
    }
    let trailing_zeros = digits.len() - digits.trim_end_matches('0').len();
    // Where the smallest unit falls: this many zeros follow the significant
    // digits, or, below zero, that many of them are below the unit.
    let zeros = exponent
        .checked_add(i64::from(decimals))?
        .checked_add(i64::try_from(trailing_zeros).ok()?)?
        .checked_sub(i64::try_from(fraction.len()).ok()?)?;
    // A digit and twenty zeros is past `u64`.
    if !(0..20).contains(&zeros) {
        return None;
    }
    format!("{significant}{}", "0".repeat(zeros as usize))
        .parse()
        .ok()
}

/// `raw`, a JSON number of whole coins, as satoshis.
pub(crate) fn read<E: serde::de::Error>(raw: &RawValue) -> Result<u64, E> {
    units(raw.get().trim(), DECIMALS).ok_or_else(|| {
        E::custom(format!(
            "{} is not an amount of whole coins in satoshis",
            raw.get()
        ))
    })
}

/// `deserialize_with` for a JSON number of whole coins, read as satoshis.
pub(crate) fn satoshis<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    read(&Box::<RawValue>::deserialize(deserializer)?)
}

/// [`satoshis`] for one that may be `null` or absent (with
/// `#[serde(default)]`).
pub(crate) fn optional_satoshis<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u64>, D::Error> {
    Option::<Box<RawValue>>::deserialize(deserializer)?
        .map(|raw| read(&raw))
        .transpose()
}

/// [`satoshis`] for a number an indexer may write as text, digit for digit
/// the same: BitPay's Insight quotes an output's amount.
pub(crate) fn written_satoshis<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<u64, D::Error> {
    let raw = Box::<RawValue>::deserialize(deserializer)?;
    let written = raw.get().trim();
    match written
        .strip_prefix('"')
        .and_then(|text| text.strip_suffix('"'))
    {
        Some(text) => units(text, DECIMALS).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "{written} is not an amount of whole coins in satoshis"
            ))
        }),
        None => read(&raw),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_number_of_whole_coins_reads_as_its_exact_units() {
        let units = |number| units(number, 8);
        assert_eq!(units("0"), Some(0));
        assert_eq!(units("0.0"), Some(0));
        assert_eq!(units("1"), Some(100_000_000));
        assert_eq!(units("0.1"), Some(10_000_000));
        assert_eq!(units("0.00000001"), Some(1));
        assert_eq!(units("1.10000000"), Some(110_000_000));
        assert_eq!(units("1e-8"), Some(1));
        assert_eq!(units("1.5E+2"), Some(15_000_000_000));
        assert_eq!(units("2500e-10"), Some(25));
        // Past an f64's 53 bits, every digit: 92233720368.54775807 coins.
        assert_eq!(
            units("92233720368.54775807"),
            Some(9_223_372_036_854_775_807)
        );
        assert_eq!(units("184467440737.09551615"), Some(u64::MAX));
    }

    #[test]
    fn what_is_not_a_whole_number_of_units_is_refused() {
        let units = |number| units(number, 8);
        // Negative, or below the smallest unit.
        assert_eq!(units("-1"), None);
        assert_eq!(units("-0.0"), None);
        assert_eq!(units("0.000000001"), None);
        assert_eq!(units("1e-9"), None);
        assert_eq!(units("0.30000000000000004"), None);
        // Past `u64`, however it is written.
        assert_eq!(units("184467440737.09551616"), None);
        assert_eq!(units("1e12"), None);
        assert_eq!(units("1e9999999999999999999"), None);
        // Not a number.
        assert_eq!(units("\"1.5\""), None);
        assert_eq!(units("true"), None);
        assert_eq!(units(".5"), None);
    }

    #[derive(Deserialize)]
    struct Output {
        #[serde(deserialize_with = "satoshis")]
        value: u64,
        #[serde(default, deserialize_with = "optional_satoshis")]
        fee: Option<u64>,
    }

    /// An amount written as text reads as the number would, and is refused
    /// where the number would be.
    #[test]
    fn a_quoted_number_reads_as_the_number() {
        #[derive(Deserialize)]
        struct Written {
            #[serde(deserialize_with = "written_satoshis")]
            value: u64,
        }
        let read = |value: &str| {
            serde_json::from_str::<Written>(&format!(r#"{{"value": {value}}}"#)).map(|o| o.value)
        };
        assert_eq!(read(r#""10.00010000""#).unwrap(), 1_000_010_000);
        assert_eq!(read("10.0001").unwrap(), 1_000_010_000);
        for refused in [
            r#""""#,
            r#""-1""#,
            r#"" 1""#,
            r#""0.123456789""#,
            r#""1 DASH""#,
            "-1",
            "null",
        ] {
            assert!(read(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn a_field_reads_the_number_as_written() {
        let read = |json: &str| serde_json::from_str::<Output>(json).map(|o| (o.value, o.fee));
        assert_eq!(read(r#"{"value": 0.3999}"#).unwrap(), (39_990_000, None));
        assert_eq!(
            read(r#"{"value": 1e-8, "fee": 0.0000226}"#).unwrap(),
            (1, Some(2_260))
        );
        assert_eq!(
            read(r#"{"value": 1, "fee": null}"#).unwrap(),
            (100_000_000, None)
        );
        assert!(read(r#"{"value": -0.5}"#).is_err());
        assert!(read(r#"{"value": 0.123456789}"#).is_err());
        assert!(read(r#"{"value": "0.5"}"#).is_err());
        assert!(read(r#"{"value": 1, "fee": -1}"#).is_err());
    }
}
