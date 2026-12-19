//! 18-decimal fixed-point helpers for the weighted invariant.
//!
//! `pow(x, y) = exp(y * ln(x))`, with `ln` evaluated through the atanh series
//! after range-reducing `x` into `[1, 2)`, and `exp` through a Taylor series
//! after range-reducing by powers of two.

use crate::Error;

pub const ONE: i128 = 1_000_000_000_000_000_000;
pub const LN2: i128 = 693_147_180_559_945_309;
/// exp(40) * 1e18 still fits comfortably in i128.
const MAX_EXP: i128 = 40 * ONE;
/// exp(-42) < 1e-18, i.e. rounds to zero at this precision.
const MIN_EXP: i128 = -42 * ONE;

pub fn mul_div(x: i128, y: i128, d: i128) -> Result<i128, Error> {
    if d == 0 {
        return Err(Error::Overflow);
    }
    x.checked_mul(y)
        .ok_or(Error::Overflow)?
        .checked_div(d)
        .ok_or(Error::Overflow)
}

/// `a * b / ONE` without overflowing when both operands exceed `ONE`.
pub fn mul_fixed(a: i128, b: i128) -> Result<i128, Error> {
    let whole = b / ONE;
    let frac = b % ONE;
    let hi = a.checked_mul(whole).ok_or(Error::Overflow)?;
    let lo = a.checked_mul(frac).ok_or(Error::Overflow)? / ONE;
    hi.checked_add(lo).ok_or(Error::Overflow)
}

/// Natural log of a positive fixed-point number.
pub fn ln(x: i128) -> Result<i128, Error> {
    if x <= 0 {
        return Err(Error::InvalidAmount);
    }
    let mut m = x;
    let mut k: i128 = 0;
    while m >= 2 * ONE {
        m /= 2;
        k += 1;
    }
    while m < ONE {
        m *= 2;
        k -= 1;
    }
    // ln(m) = 2 * atanh(z), z = (m - 1) / (m + 1), 0 <= z < 1/3.
    let z = (m - ONE) * ONE / (m + ONE);
    let z2 = z * z / ONE;
    let mut term = z;
    let mut sum: i128 = 0;
    let mut n: i128 = 1;
    while term != 0 {
        sum += term / n;
        term = term * z2 / ONE;
        n += 2;
    }
    Ok(k * LN2 + 2 * sum)
}

/// e^y for a fixed-point exponent.
pub fn exp(y: i128) -> Result<i128, Error> {
    if y > MAX_EXP {
        return Err(Error::Overflow);
    }
    if y < MIN_EXP {
        return Ok(0);
    }
    let mut n = y / LN2;
    let mut r = y - n * LN2;
    if r < 0 {
        r += LN2;
        n -= 1;
    }
    let mut term = ONE;
    let mut sum = ONE;
    let mut i: i128 = 1;
    while term != 0 {
        term = term * r / ONE / i;
        sum += term;
        i += 1;
    }
    Ok(if n >= 0 {
        sum.checked_shl(n as u32).ok_or(Error::Overflow)?
    } else if -n >= 127 {
        0
    } else {
        sum >> (-n) as u32
    })
}

/// x^y for fixed-point `x > 0` and `y >= 0`.
pub fn pow(x: i128, y: i128) -> Result<i128, Error> {
    if y == 0 {
        return Ok(ONE);
    }
    exp(mul_fixed(ln(x)?, y)?)
}
