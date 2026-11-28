/// The exact magnitude of a validated unsigned JSON number literal when its
/// decimal value fits an integer.
pub(super) fn exact_magnitude(number: &str) -> Option<u64> {
    magnitude(number, true)
}

#[cfg(feature = "provider-host")]
fn truncated_magnitude(number: &str) -> Option<u64> {
    magnitude(number, false)
}

fn magnitude(number: &str, require_integral: bool) -> Option<u64> {
    let (mantissa, exponent) = number.split_once(['e', 'E']).unwrap_or((number, "0"));
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = whole.bytes().chain(fraction.bytes());
    if digits.clone().all(|byte| byte == b'0') {
        return Some(0);
    }
    if !require_integral {
        // The original integer decoder's decimal fallback handles one
        // compact magnitude. Trailing zeros are moved into its exponent.
        let compact_fraction = fraction.trim_end_matches('0');
        let compact_whole = if compact_fraction.is_empty() {
            whole.trim_end_matches('0')
        } else {
            whole
        };
        digits_to_magnitude(compact_whole.bytes().chain(compact_fraction.bytes()))?;
    }
    let scale = exponent
        .parse::<i64>()
        .ok()?
        .checked_sub(fraction.len().try_into().ok()?)?;
    let mut retained = whole.len() + fraction.len();
    if scale < 0 {
        retained = retained.saturating_sub(scale.unsigned_abs().try_into().ok()?);
        if require_integral && digits.clone().skip(retained).any(|byte| byte != b'0') {
            return None;
        }
    }
    let value = digits_to_magnitude(digits.take(retained))?;
    value.checked_mul(10_u64.checked_pow(scale.max(0).try_into().ok()?)?)
}

fn digits_to_magnitude(mut digits: impl Iterator<Item = u8>) -> Option<u64> {
    digits.try_fold(0_u64, |value, digit| {
        value.checked_mul(10)?.checked_add(u64::from(digit - b'0'))
    })
}

#[cfg(feature = "provider-host")]
pub(super) fn channel_integer(literal: &[u8]) -> Option<i64> {
    let number = serde_json::from_slice::<serde_json::Number>(literal).ok()?;
    if let Some(aid) = number.as_i64() {
        return Some(aid);
    }
    let literal = core::str::from_utf8(literal).ok()?;
    if let Some(aid) = signed(literal, exact_magnitude) {
        return Some(aid);
    }
    let float = number.as_f64()?;
    // The signed upper bound is exclusive because i64::MAX rounds up in f64.
    const LIMIT: f64 = 9_223_372_036_854_775_808.0;
    if !(-LIMIT..LIMIT).contains(&float) || float.fract() != 0.0 {
        return None;
    }
    // For wide integral doubles the original decoder can recover the whole
    // decimal part before trying the rounded binary64 value.
    if float.abs() >= 9_007_199_254_740_992.0 {
        if let Some(integer) = signed(literal, truncated_magnitude) {
            return Some(integer);
        }
    }
    Some(float as i64)
}

#[cfg(feature = "provider-host")]
fn signed(literal: &str, magnitude: impl FnOnce(&str) -> Option<u64>) -> Option<i64> {
    let Some(unsigned) = literal.strip_prefix('-') else {
        return magnitude(literal)?.try_into().ok();
    };
    let magnitude = magnitude(unsigned)?;
    if magnitude == i64::MIN.unsigned_abs() {
        return Some(i64::MIN);
    }
    i64::try_from(magnitude).ok().map(|value| -value)
}

/// PBLite's opaque representation keeps typed integer values before trying
/// its binary64 fallback. The caller can preserve inexact integers as text.
#[cfg(feature = "service-host")]
pub(super) fn channel_opaque_integer(literal: &[u8], number: &serde_json::Number) -> Option<i128> {
    if let Some(value) = number.as_i64() {
        return Some(value.into());
    }
    if let Some(value) = number.as_u64() {
        return Some(value.into());
    }
    let literal = core::str::from_utf8(literal).ok()?;
    let negative = literal.starts_with('-');
    let magnitude = literal.strip_prefix('-').unwrap_or(literal);
    let float = number.as_f64()?;
    const UNSIGNED_CEILING: f64 = 18_446_744_073_709_551_616.0;
    if let Some(value) = exact_magnitude(magnitude) {
        return if negative {
            signed(literal, exact_magnitude).map(i128::from)
        } else {
            // The old decoder's decimal slow path first needs a binary64
            // value inside the unsigned range. Bare integers use its fast path.
            (float < UNSIGNED_CEILING).then_some(value.into())
        };
    }
    let eligible = float.fract() == 0.0
        && if negative {
            (-9_223_372_036_854_775_808.0..=-9_007_199_254_740_992.0).contains(&float)
        } else {
            (9_007_199_254_740_992.0..UNSIGNED_CEILING).contains(&float)
        };
    if !eligible {
        return None;
    }
    if negative {
        signed(literal, truncated_magnitude).map(i128::from)
    } else {
        truncated_magnitude(magnitude).map(i128::from)
    }
}
