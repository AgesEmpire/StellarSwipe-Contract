#![no_std]
//! Balancer-style two-token weighted pool.
//!
//! Each token carries a weight in basis points (weights sum to 10_000, i.e.
//! 100%). The pool keeps the weighted invariant
//! `k = reserve_a ^ w_a * reserve_b ^ w_b` constant (minus fees) across swaps:
//!
//! `amount_out = reserve_out * (1 - (reserve_in / (reserve_in + amount_in_net)) ^ (w_in / w_out))`
//!
//! Spot price (token_b per token_a) is `(reserve_b / w_b) / (reserve_a / w_a)`.
//!
//! # Arbitrage surcharge
//! A keeper publishes a reference price taken from external pools. When a
//! swap would leave the pool's spot price more than `threshold_bps` away from
//! a fresh reference price, an extra `surcharge_bps` fee is charged on top of
//! the base fee. Like the base fee, the surcharge stays in the reserves, so it
//! is distributed to LPs pro rata to their shares.

mod math;

#[cfg(test)]
mod test;

use math::{mul_div, ONE};
use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, symbol_short, token, Address, Env,
};

pub use math::ONE as PRICE_SCALE;

const BPS: i128 = 10_000;
/// Weights are expressed in basis points and must sum to this value.
pub const TOTAL_WEIGHT: u32 = 10_000;
/// Each weight must be at least 1% so that `w_in / w_out` stays bounded.
pub const MIN_WEIGHT: u32 = 100;
pub const MAX_FEE_BPS: u32 = 1_000;
/// Output is reduced by this relative amount (1e-12) to absorb rounding in
/// the fixed-point `pow`, so the invariant can never decrease.
const ROUNDING_GUARD: i128 = 1_000_000;

/// Ledgers per day at about five seconds per ledger.
pub const DAY_IN_LEDGERS: u32 = 17_280;
/// Instance storage (config, reserves, arbitrage state) is bumped every call.
pub const INSTANCE_TTL_EXTEND_TO: u32 = 30 * DAY_IN_LEDGERS;
pub const INSTANCE_TTL_THRESHOLD: u32 = INSTANCE_TTL_EXTEND_TO - DAY_IN_LEDGERS;
/// LP share balances must survive long inactivity.
pub const SHARES_TTL_EXTEND_TO: u32 = 180 * DAY_IN_LEDGERS;
pub const SHARES_TTL_THRESHOLD: u32 = SHARES_TTL_EXTEND_TO - 30 * DAY_IN_LEDGERS;

#[contracterror]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Error {
    InvalidConfig = 1,
    InvalidAmount = 2,
    InsufficientShares = 3,
    InsufficientLiquidity = 4,
    SlippageExceeded = 5,
    UnknownToken = 6,
    Overflow = 7,
    NotInitialized = 8,
    InvalidPrice = 9,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Config {
    pub admin: Address,
    pub token_a: Address,
    pub token_b: Address,
    pub weight_a: u32,
    pub weight_b: u32,
    pub fee_bps: u32,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Reserves {
    pub a: i128,
    pub b: i128,
    pub total_shares: i128,
}

/// Arbitrage detection parameters and the keeper-maintained reference price.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArbConfig {
    pub keeper: Address,
    /// Deviation from the reference price (bps) above which the surcharge applies.
    pub threshold_bps: u32,
    /// Extra fee (bps) charged on swaps that trip the threshold.
    pub surcharge_bps: u32,
    /// Reference prices older than this are ignored.
    pub max_age_secs: u64,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReferencePrice {
    /// token_b per token_a, scaled by `PRICE_SCALE`.
    pub price: i128,
    pub updated_at: u64,
}

/// Cumulative surcharge retained in reserves on behalf of LPs.
#[contracttype]
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SurchargeTotals {
    pub a: i128,
    pub b: i128,
}

#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    Config,
    Reserves,
    Shares(Address),
    ArbConfig,
    ReferencePrice,
    Surcharge,
}

fn bump_instance(env: &Env) {
    env.storage()
        .instance()
        .extend_ttl(INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
}

fn load(env: &Env) -> Result<(Config, Reserves), Error> {
    let storage = env.storage().instance();
    let config = storage.get(&DataKey::Config).ok_or(Error::NotInitialized)?;
    let reserves = storage.get(&DataKey::Reserves).ok_or(Error::NotInitialized)?;
    bump_instance(env);
    Ok((config, reserves))
}

fn shares_of(env: &Env, who: &Address) -> i128 {
    let key = DataKey::Shares(who.clone());
    let storage = env.storage().persistent();
    match storage.get(&key) {
        Some(shares) => {
            storage.extend_ttl(&key, SHARES_TTL_THRESHOLD, SHARES_TTL_EXTEND_TO);
            shares
        }
        None => 0,
    }
}

fn set_shares(env: &Env, who: &Address, shares: i128) {
    let key = DataKey::Shares(who.clone());
    let storage = env.storage().persistent();
    if shares == 0 {
        storage.remove(&key);
        return;
    }
    storage.set(&key, &shares);
    storage.extend_ttl(&key, SHARES_TTL_THRESHOLD, SHARES_TTL_EXTEND_TO);
}

fn isqrt(n: i128) -> i128 {
    if n < 2 {
        return n;
    }
    let mut x = n;
    let mut y = n / 2 + 1;
    while y < x {
        x = y;
        y = (x + n / x) / 2;
    }
    x
}

/// Weighted-invariant output for `amount_in` after a total fee of `fee_bps`.
pub fn weighted_out(
    reserve_in: i128,
    weight_in: u32,
    reserve_out: i128,
    weight_out: u32,
    amount_in: i128,
    fee_bps: u32,
) -> Result<i128, Error> {
    if reserve_in <= 0 || reserve_out <= 0 {
        return Err(Error::InsufficientLiquidity);
    }
    let net = mul_div(amount_in, BPS - i128::from(fee_bps), BPS)?;
    let denom = reserve_in.checked_add(net).ok_or(Error::Overflow)?;
    let base = mul_div(reserve_in, ONE, denom)?;
    let exponent = mul_div(i128::from(weight_in), ONE, i128::from(weight_out))?;
    let power = math::pow(base, exponent)?;
    let ratio = ONE - power - ROUNDING_GUARD;
    if ratio <= 0 {
        return Ok(0);
    }
    let out = mul_div(reserve_out, ratio, ONE)?;
    Ok(out.min(reserve_out - 1).max(0))
}

/// Spot price of token_a in token_b, scaled by `PRICE_SCALE`.
pub fn spot_price(config: &Config, a: i128, b: i128) -> Result<i128, Error> {
    if a <= 0 || b <= 0 {
        return Err(Error::InsufficientLiquidity);
    }
    let num = b.checked_mul(i128::from(config.weight_a)).ok_or(Error::Overflow)?;
    let den = a.checked_mul(i128::from(config.weight_b)).ok_or(Error::Overflow)?;
    mul_div(num, ONE, den)
}

/// `|price - reference| / reference` in basis points.
fn deviation_bps(price: i128, reference: i128) -> Result<i128, Error> {
    mul_div((price - reference).abs(), BPS, reference)
}

#[contract]
pub struct WeightedPool;

#[contractimpl]
impl WeightedPool {
    pub fn __constructor(
        env: Env,
        admin: Address,
        token_a: Address,
        token_b: Address,
        weight_a: u32,
        weight_b: u32,
        fee_bps: u32,
    ) -> Result<(), Error> {
        if token_a == token_b
            || weight_a < MIN_WEIGHT
            || weight_b < MIN_WEIGHT
            || weight_a.checked_add(weight_b) != Some(TOTAL_WEIGHT)
            || fee_bps > MAX_FEE_BPS
        {
            return Err(Error::InvalidConfig);
        }
        let storage = env.storage().instance();
        storage.set(
            &DataKey::Config,
            &Config {
                admin,
                token_a,
                token_b,
                weight_a,
                weight_b,
                fee_bps,
            },
        );
        storage.set(
            &DataKey::Reserves,
            &Reserves {
                a: 0,
                b: 0,
                total_shares: 0,
            },
        );
        bump_instance(&env);
        Ok(())
    }

    /// Deposit tokens. The first deposit sets the price (and should reflect the
    /// weights, e.g. 80% of value in token_a for an 80/20 pool); later deposits
    /// are taken in the current reserve ratio so the weights are preserved.
    /// Returns `(used_a, used_b, shares)`.
    pub fn add_liquidity(
        env: Env,
        user: Address,
        amount_a: i128,
        amount_b: i128,
        min_shares: i128,
    ) -> Result<(i128, i128, i128), Error> {
        user.require_auth();
        let (config, mut reserves) = load(&env)?;
        if amount_a <= 0 || amount_b <= 0 {
            return Err(Error::InvalidAmount);
        }
        let (used_a, used_b, shares) = if reserves.total_shares == 0 {
            let shares = isqrt(amount_a.checked_mul(amount_b).ok_or(Error::Overflow)?);
            (amount_a, amount_b, shares)
        } else {
            let by_a = mul_div(amount_a, reserves.total_shares, reserves.a)?;
            let by_b = mul_div(amount_b, reserves.total_shares, reserves.b)?;
            let shares = by_a.min(by_b);
            // Round the pulled amounts up so existing LPs are never diluted.
            let used_a = ceil_div(shares, reserves.a, reserves.total_shares)?;
            let used_b = ceil_div(shares, reserves.b, reserves.total_shares)?;
            (used_a, used_b, shares)
        };
        if shares <= 0 || shares < min_shares {
            return Err(Error::SlippageExceeded);
        }
        let pool = env.current_contract_address();
        token::Client::new(&env, &config.token_a).transfer(&user, &pool, &used_a);
        token::Client::new(&env, &config.token_b).transfer(&user, &pool, &used_b);
        reserves.a = reserves.a.checked_add(used_a).ok_or(Error::Overflow)?;
        reserves.b = reserves.b.checked_add(used_b).ok_or(Error::Overflow)?;
        reserves.total_shares = reserves
            .total_shares
            .checked_add(shares)
            .ok_or(Error::Overflow)?;
        env.storage().instance().set(&DataKey::Reserves, &reserves);
        set_shares(&env, &user, shares_of(&env, &user) + shares);
        Ok((used_a, used_b, shares))
    }

    /// Burn shares for a proportional cut of both reserves (including any
    /// accumulated fees and arbitrage surcharges).
    pub fn remove_liquidity(
        env: Env,
        user: Address,
        shares: i128,
        min_a: i128,
        min_b: i128,
    ) -> Result<(i128, i128), Error> {
        user.require_auth();
        let (config, mut reserves) = load(&env)?;
        let held = shares_of(&env, &user);
        if shares <= 0 || shares > held {
            return Err(Error::InsufficientShares);
        }
        let out_a = mul_div(reserves.a, shares, reserves.total_shares)?;
        let out_b = mul_div(reserves.b, shares, reserves.total_shares)?;
        if out_a < min_a || out_b < min_b {
            return Err(Error::SlippageExceeded);
        }
        reserves.a -= out_a;
        reserves.b -= out_b;
        reserves.total_shares -= shares;
        env.storage().instance().set(&DataKey::Reserves, &reserves);
        set_shares(&env, &user, held - shares);
        let pool = env.current_contract_address();
        token::Client::new(&env, &config.token_a).transfer(&pool, &user, &out_a);
        token::Client::new(&env, &config.token_b).transfer(&pool, &user, &out_b);
        Ok((out_a, out_b))
    }

    /// Quote a swap: returns `(amount_out, fee_bps_applied)`.
    pub fn get_amount_out(env: Env, token_in: Address, amount_in: i128) -> Result<(i128, u32), Error> {
        let (config, reserves) = load(&env)?;
        Self::compute_swap(&env, &config, &reserves, &token_in, amount_in)
    }

    pub fn swap(
        env: Env,
        user: Address,
        token_in: Address,
        amount_in: i128,
        min_out: i128,
    ) -> Result<i128, Error> {
        user.require_auth();
        let (config, mut reserves) = load(&env)?;
        let (out, fee_bps) = Self::compute_swap(&env, &config, &reserves, &token_in, amount_in)?;
        if out <= 0 || out < min_out {
            return Err(Error::SlippageExceeded);
        }
        let a_in = token_in == config.token_a;
        let token_out = if a_in { &config.token_b } else { &config.token_a };
        let pool = env.current_contract_address();
        token::Client::new(&env, &token_in).transfer(&user, &pool, &amount_in);
        token::Client::new(&env, token_out).transfer(&pool, &user, &out);
        if a_in {
            reserves.a += amount_in;
            reserves.b -= out;
        } else {
            reserves.b += amount_in;
            reserves.a -= out;
        }
        env.storage().instance().set(&DataKey::Reserves, &reserves);

        if fee_bps > config.fee_bps {
            let surcharge = mul_div(amount_in, i128::from(fee_bps - config.fee_bps), BPS)?;
            let mut totals: SurchargeTotals = env
                .storage()
                .instance()
                .get(&DataKey::Surcharge)
                .unwrap_or_default();
            if a_in {
                totals.a += surcharge;
            } else {
                totals.b += surcharge;
            }
            env.storage().instance().set(&DataKey::Surcharge, &totals);
            env.events()
                .publish((symbol_short!("arb_fee"), token_in.clone()), surcharge);
        }
        env.events()
            .publish((symbol_short!("swap"), user, token_in), (amount_in, out, fee_bps));
        Ok(out)
    }

    // ---- arbitrage detection -------------------------------------------------

    /// Admin: configure the keeper and surcharge parameters.
    pub fn set_arb_config(
        env: Env,
        keeper: Address,
        threshold_bps: u32,
        surcharge_bps: u32,
        max_age_secs: u64,
    ) -> Result<(), Error> {
        let (config, _) = load(&env)?;
        config.admin.require_auth();
        if threshold_bps == 0
            || config.fee_bps.checked_add(surcharge_bps).map_or(true, |f| f > MAX_FEE_BPS)
            || max_age_secs == 0
        {
            return Err(Error::InvalidConfig);
        }
        env.storage().instance().set(
            &DataKey::ArbConfig,
            &ArbConfig {
                keeper,
                threshold_bps,
                surcharge_bps,
                max_age_secs,
            },
        );
        Ok(())
    }

    /// Keeper: publish the reference price (token_b per token_a, scaled by
    /// `PRICE_SCALE`) observed on external pools.
    pub fn update_reference_price(env: Env, price: i128) -> Result<(), Error> {
        load(&env)?;
        let arb: ArbConfig = env
            .storage()
            .instance()
            .get(&DataKey::ArbConfig)
            .ok_or(Error::NotInitialized)?;
        arb.keeper.require_auth();
        if price <= 0 {
            return Err(Error::InvalidPrice);
        }
        let reference = ReferencePrice {
            price,
            updated_at: env.ledger().timestamp(),
        };
        env.storage().instance().set(&DataKey::ReferencePrice, &reference);
        env.events().publish((symbol_short!("ref_px"),), price);
        Ok(())
    }

    pub fn reference_price(env: Env) -> Option<ReferencePrice> {
        bump_instance(&env);
        env.storage().instance().get(&DataKey::ReferencePrice)
    }

    pub fn arb_config(env: Env) -> Option<ArbConfig> {
        bump_instance(&env);
        env.storage().instance().get(&DataKey::ArbConfig)
    }

    pub fn surcharge_totals(env: Env) -> SurchargeTotals {
        bump_instance(&env);
        env.storage()
            .instance()
            .get(&DataKey::Surcharge)
            .unwrap_or_default()
    }

    // ---- views ---------------------------------------------------------------

    pub fn config(env: Env) -> Result<Config, Error> {
        Ok(load(&env)?.0)
    }

    pub fn reserves(env: Env) -> Result<Reserves, Error> {
        Ok(load(&env)?.1)
    }

    pub fn shares(env: Env, who: Address) -> Result<i128, Error> {
        load(&env)?;
        Ok(shares_of(&env, &who))
    }

    pub fn spot_price(env: Env) -> Result<i128, Error> {
        let (config, reserves) = load(&env)?;
        spot_price(&config, reserves.a, reserves.b)
    }

    /// `ln(k) = w_a * ln(reserve_a) + w_b * ln(reserve_b)`, scaled by 1e18.
    /// Returned in log form because `k` itself overflows for real reserves.
    pub fn invariant_ln(env: Env) -> Result<i128, Error> {
        let (config, reserves) = load(&env)?;
        invariant_ln(&config, reserves.a, reserves.b)
    }
}

impl WeightedPool {
    fn compute_swap(
        env: &Env,
        config: &Config,
        reserves: &Reserves,
        token_in: &Address,
        amount_in: i128,
    ) -> Result<(i128, u32), Error> {
        if amount_in <= 0 {
            return Err(Error::InvalidAmount);
        }
        let a_in = *token_in == config.token_a;
        if !a_in && *token_in != config.token_b {
            return Err(Error::UnknownToken);
        }
        let (r_in, w_in, r_out, w_out) = if a_in {
            (reserves.a, config.weight_a, reserves.b, config.weight_b)
        } else {
            (reserves.b, config.weight_b, reserves.a, config.weight_a)
        };
        let out = weighted_out(r_in, w_in, r_out, w_out, amount_in, config.fee_bps)?;
        let Some((arb, reference)) = Self::active_reference(env) else {
            return Ok((out, config.fee_bps));
        };
        let (post_a, post_b) = if a_in {
            (reserves.a + amount_in, reserves.b - out)
        } else {
            (reserves.a - out, reserves.b + amount_in)
        };
        let post_price = spot_price(config, post_a, post_b)?;
        if deviation_bps(post_price, reference.price)? <= i128::from(arb.threshold_bps) {
            return Ok((out, config.fee_bps));
        }
        let fee = config.fee_bps + arb.surcharge_bps;
        let out = weighted_out(r_in, w_in, r_out, w_out, amount_in, fee)?;
        Ok((out, fee))
    }

    fn active_reference(env: &Env) -> Option<(ArbConfig, ReferencePrice)> {
        let storage = env.storage().instance();
        let arb: ArbConfig = storage.get(&DataKey::ArbConfig)?;
        let reference: ReferencePrice = storage.get(&DataKey::ReferencePrice)?;
        let age = env.ledger().timestamp().saturating_sub(reference.updated_at);
        if age > arb.max_age_secs || arb.surcharge_bps == 0 {
            return None;
        }
        Some((arb, reference))
    }
}

fn ceil_div(x: i128, y: i128, d: i128) -> Result<i128, Error> {
    let num = x.checked_mul(y).ok_or(Error::Overflow)?;
    let q = num / d;
    Ok(if num % d == 0 { q } else { q + 1 })
}

pub fn invariant_ln(config: &Config, a: i128, b: i128) -> Result<i128, Error> {
    if a <= 0 || b <= 0 {
        return Err(Error::InsufficientLiquidity);
    }
    let ln_a = math::ln(a.checked_mul(ONE).ok_or(Error::Overflow)?)?;
    let ln_b = math::ln(b.checked_mul(ONE).ok_or(Error::Overflow)?)?;
    let wa = mul_div(ln_a, i128::from(config.weight_a), BPS)?;
    let wb = mul_div(ln_b, i128::from(config.weight_b), BPS)?;
    wa.checked_add(wb).ok_or(Error::Overflow)
}
