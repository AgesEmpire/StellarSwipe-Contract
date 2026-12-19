//! Pure constant-product (`x * y = k`) math with overflow-checked `i128`
//! arithmetic. Nothing here touches storage, so it can be fuzzed directly.

use crate::Error;

/// Basis-point denominator.
pub const BPS: i128 = 10_000;

/// Output for `amount_in` against `reserve_in` / `reserve_out`:
/// `out = reserve_out * amount_in / (reserve_in + amount_in)`, rounded down so
/// the pool never pays out more than the invariant allows.
///
/// The input is expected to already be net of any fee.
pub fn get_amount_out(amount_in: i128, reserve_in: i128, reserve_out: i128) -> Result<i128, Error> {
    if amount_in <= 0 {
        return Err(Error::InvalidAmount);
    }
    if reserve_in <= 0 || reserve_out <= 0 {
        return Err(Error::InsufficientLiquidity);
    }
    let num = reserve_out.checked_mul(amount_in).ok_or(Error::Overflow)?;
    let den = reserve_in.checked_add(amount_in).ok_or(Error::Overflow)?;
    let out = num / den;
    if out <= 0 || out >= reserve_out {
        return Err(Error::InsufficientLiquidity);
    }
    Ok(out)
}

/// Split `amount_in` into `(net, fee)` where `fee = ceil(amount_in * fee_bps / BPS)`.
/// Rounding the fee up keeps the protocol from losing dust to rounding.
pub fn split_fee(amount_in: i128, fee_bps: u32) -> Result<(i128, i128), Error> {
    if amount_in <= 0 {
        return Err(Error::InvalidAmount);
    }
    let bps = i128::from(fee_bps);
    if bps < 0 || bps >= BPS {
        return Err(Error::InvalidFee);
    }
    let num = amount_in.checked_mul(bps).ok_or(Error::Overflow)?;
    let fee = (num + BPS - 1) / BPS;
    let net = amount_in.checked_sub(fee).ok_or(Error::Overflow)?;
    Ok((net, fee))
}

/// `x * y = k` must never decrease across a swap.
pub fn check_invariant(
    old_in: i128,
    old_out: i128,
    new_in: i128,
    new_out: i128,
) -> Result<(), Error> {
    if new_in <= 0 || new_out <= 0 {
        return Err(Error::InvariantViolated);
    }
    let k_old = old_in.checked_mul(old_out).ok_or(Error::Overflow)?;
    let k_new = new_in.checked_mul(new_out).ok_or(Error::Overflow)?;
    if k_new < k_old {
        return Err(Error::InvariantViolated);
    }
    Ok(())
}

/// Integer square root (floor).
pub fn isqrt(n: i128) -> i128 {
    if n <= 0 {
        return 0;
    }
    let mut x = n;
    let mut y = (x + 1) / 2;
    while y < x {
        x = y;
        y = (x + n / x) / 2;
    }
    x
}
