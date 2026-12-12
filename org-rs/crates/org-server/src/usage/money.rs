//! Preserve the JSON number lexeme. A float conversion could silently round a
//! charge down at a cap or make two different payloads appear identical.
use org_core::ApiError;
use serde::{Serialize, Serializer};
use serde_json::value::RawValue;

pub(super) fn micros(number: &RawValue) -> Result<i64, ApiError> {
    parse(number.get()).ok_or_else(|| {
        ApiError::bad_request(
            "invalid_amount",
            "expected a nonnegative number representable in whole microcurrency units",
        )
    })
}

fn parse(raw: &str) -> Option<i64> {
    // RawValue guarantees JSON syntax, but also permits non-number JSON types.
    if !raw.as_bytes().first()?.is_ascii_digit() {
        return None;
    }
    let (mantissa, exponent) = match raw.split_once(['e', 'E']) {
        Some((m, e)) => (m, e.parse::<i32>().ok()?),
        None => (raw, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{whole}{fraction}");
    let significant = digits.trim_start_matches('0');
    if significant.is_empty() {
        return Some(0);
    }
    let trimmed = significant.trim_end_matches('0');
    let scale = 6_i64 + i64::from(exponent) - fraction.len() as i64
        + (significant.len() - trimmed.len()) as i64;
    let factor = 10_i64.checked_pow(scale.try_into().ok()?)?;
    trimmed.parse::<i64>().ok()?.checked_mul(factor)
}

#[derive(Clone, Copy)]
pub(super) struct Amount(pub i128);

impl Serialize for Amount {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let decimal = format!("{}.{:06}", self.0 / 1_000_000, self.0 % 1_000_000);
        RawValue::from_string(decimal)
            .map_err(serde::ser::Error::custom)?
            .serialize(serializer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_decimal_and_exponent_limits() {
        assert_eq!(parse("9.0000010"), Some(9_000_001));
        assert_eq!(parse("10e-7"), Some(1));
        assert_eq!(parse("1E+2"), Some(100_000_000));
        assert_eq!(parse("9223372036854.775807"), Some(i64::MAX));
        for raw in [
            "-1",
            "1e-7",
            "1e999",
            "1e-2147483648",
            "1.000000000000000001",
            "9223372036854.775808",
            "null",
            "true",
            "\"1\"",
        ] {
            assert_eq!(parse(raw), None, "{raw}");
        }
        assert_eq!(
            serde_json::to_string(&Amount(i128::from(i64::MAX))).unwrap(),
            "9223372036854.775807"
        );
    }
}
