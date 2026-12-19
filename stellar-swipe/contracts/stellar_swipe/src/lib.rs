#![no_std]
//! `StellarSwipeContract`: main Soroban entry point for StellarSwipe.
//!
//! Provides initialization/health entry points (`initialize`, `version`,
//! `ping`, `get_admin`) and the core token swap: a constant-product pool per
//! token pair, funded by the admin, with a configurable fee and a
//! `min_amount_out` slippage guard that reverts the whole transaction.

use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, symbol_short, token, Address, Env,
    Symbol,
};

const DAY_IN_LEDGERS: u32 = 17_280;
const TTL_EXTEND_TO: u32 = 30 * DAY_IN_LEDGERS;
const TTL_THRESHOLD: u32 = TTL_EXTEND_TO - DAY_IN_LEDGERS;
const BPS: i128 = 10_000;
/// Default swap fee: 0.30%.
pub const DEFAULT_FEE_BPS: u32 = 30;
pub const CONTRACT_VERSION: u32 = 1;

#[contracterror]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Error {
    AlreadyInitialized = 1,
    NotInitialized = 2,
    InvalidAmount = 3,
    SameToken = 4,
    PoolNotFound = 5,
    InsufficientLiquidity = 6,
    SlippageExceeded = 7,
    InvalidFee = 8,
    Overflow = 9,
}

#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    Admin,
    FeeBps,
    /// Pool keyed by the sorted token pair `(lower, higher)`.
    Pool(Address, Address),
}

/// Reserves of a pair, stored in sorted-token order.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Pool {
    pub reserve_a: i128,
    pub reserve_b: i128,
}

fn sorted(a: Address, b: Address) -> (Address, Address, bool) {
    if a < b {
        (a, b, false)
    } else {
        (b, a, true)
    }
}

fn admin(env: &Env) -> Result<Address, Error> {
    env.storage()
        .instance()
        .get(&DataKey::Admin)
        .ok_or(Error::NotInitialized)
}

fn fee_bps(env: &Env) -> u32 {
    env.storage()
        .instance()
        .get(&DataKey::FeeBps)
        .unwrap_or(DEFAULT_FEE_BPS)
}

fn load_pool(env: &Env, key: &DataKey) -> Pool {
    env.storage().persistent().get(key).unwrap_or(Pool {
        reserve_a: 0,
        reserve_b: 0,
    })
}

fn save_pool(env: &Env, key: &DataKey, pool: &Pool) {
    env.storage().persistent().set(key, pool);
    env.storage()
        .persistent()
        .extend_ttl(key, TTL_THRESHOLD, TTL_EXTEND_TO);
    env.storage()
        .instance()
        .extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
}

/// Constant-product output for `amount_in` after the fee.
pub fn amount_out(
    amount_in: i128,
    reserve_in: i128,
    reserve_out: i128,
    fee_bps: u32,
) -> Result<i128, Error> {
    if amount_in <= 0 {
        return Err(Error::InvalidAmount);
    }
    if reserve_in <= 0 || reserve_out <= 0 {
        return Err(Error::InsufficientLiquidity);
    }
    let in_with_fee = amount_in
        .checked_mul(BPS - fee_bps as i128)
        .ok_or(Error::Overflow)?;
    let num = in_with_fee.checked_mul(reserve_out).ok_or(Error::Overflow)?;
    let den = reserve_in
        .checked_mul(BPS)
        .and_then(|v| v.checked_add(in_with_fee))
        .ok_or(Error::Overflow)?;
    Ok(num / den)
}

#[contract]
pub struct StellarSwipeContract;

#[contractimpl]
impl StellarSwipeContract {
    /// One-time setup. `fee_bps` must be below 10_000 (pass 30 for 0.30%).
    pub fn initialize(env: Env, admin: Address, fee_bps: u32) -> Result<(), Error> {
        if env.storage().instance().has(&DataKey::Admin) {
            return Err(Error::AlreadyInitialized);
        }
        if fee_bps as i128 >= BPS {
            return Err(Error::InvalidFee);
        }
        admin.require_auth();
        env.storage().instance().set(&DataKey::Admin, &admin);
        env.storage().instance().set(&DataKey::FeeBps, &fee_bps);
        env.storage()
            .instance()
            .extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
        env.events().publish((symbol_short!("init"),), admin);
        Ok(())
    }

    /// Health check for `stellar contract invoke ... -- ping` (returns `pong`).
    pub fn ping(_env: Env) -> Symbol {
        symbol_short!("pong")
    }

    pub fn version(_env: Env) -> u32 {
        CONTRACT_VERSION
    }

    pub fn get_admin(env: Env) -> Result<Address, Error> {
        admin(&env)
    }

    pub fn get_fee_bps(env: Env) -> u32 {
        fee_bps(&env)
    }

    /// Admin deposits liquidity for a pair (any ratio on the first deposit).
    pub fn add_liquidity(
        env: Env,
        token_a: Address,
        token_b: Address,
        amount_a: i128,
        amount_b: i128,
    ) -> Result<Pool, Error> {
        let admin = admin(&env)?;
        admin.require_auth();
        if token_a == token_b {
            return Err(Error::SameToken);
        }
        if amount_a <= 0 || amount_b <= 0 {
            return Err(Error::InvalidAmount);
        }
        let this = env.current_contract_address();
        token::Client::new(&env, &token_a).transfer(&admin, &this, &amount_a);
        token::Client::new(&env, &token_b).transfer(&admin, &this, &amount_b);

        let (lo, hi, flipped) = sorted(token_a, token_b);
        let (add_lo, add_hi) = if flipped {
            (amount_b, amount_a)
        } else {
            (amount_a, amount_b)
        };
        let key = DataKey::Pool(lo, hi);
        let mut pool = load_pool(&env, &key);
        pool.reserve_a = pool.reserve_a.checked_add(add_lo).ok_or(Error::Overflow)?;
        pool.reserve_b = pool.reserve_b.checked_add(add_hi).ok_or(Error::Overflow)?;
        save_pool(&env, &key, &pool);
        Ok(pool)
    }

    /// Reserves for `(token_a, token_b)`, returned in the caller's order.
    pub fn get_reserves(env: Env, token_a: Address, token_b: Address) -> (i128, i128) {
        let (lo, hi, flipped) = sorted(token_a, token_b);
        let pool = load_pool(&env, &DataKey::Pool(lo, hi));
        if flipped {
            (pool.reserve_b, pool.reserve_a)
        } else {
            (pool.reserve_a, pool.reserve_b)
        }
    }

    /// Expected output of a swap without executing it.
    pub fn quote(
        env: Env,
        token_in: Address,
        token_out: Address,
        amount_in: i128,
    ) -> Result<i128, Error> {
        if token_in == token_out {
            return Err(Error::SameToken);
        }
        let (r_in, r_out) = Self::get_reserves(env.clone(), token_in, token_out);
        if r_in == 0 && r_out == 0 {
            return Err(Error::PoolNotFound);
        }
        amount_out(amount_in, r_in, r_out, fee_bps(&env))
    }

    /// Swap `amount_in` of `token_in` for at least `min_amount_out` of
    /// `token_out`. Reverts with `SlippageExceeded` if the pool would pay
    /// less than `min_amount_out`. Returns the amount paid out.
    pub fn swap(
        env: Env,
        trader: Address,
        token_in: Address,
        token_out: Address,
        amount_in: i128,
        min_amount_out: i128,
    ) -> Result<i128, Error> {
        trader.require_auth();
        if min_amount_out < 0 {
            return Err(Error::InvalidAmount);
        }
        let out = Self::quote(env.clone(), token_in.clone(), token_out.clone(), amount_in)?;
        if out < min_amount_out {
            return Err(Error::SlippageExceeded);
        }
        if out <= 0 {
            return Err(Error::InsufficientLiquidity);
        }

        let this = env.current_contract_address();
        token::Client::new(&env, &token_in).transfer(&trader, &this, &amount_in);
        token::Client::new(&env, &token_out).transfer(&this, &trader, &out);

        let (lo, hi, flipped) = sorted(token_in.clone(), token_out.clone());
        let key = DataKey::Pool(lo, hi);
        let mut pool = load_pool(&env, &key);
        if flipped {
            // token_in is the higher-sorted token (reserve_b).
            pool.reserve_b += amount_in;
            pool.reserve_a -= out;
        } else {
            pool.reserve_a += amount_in;
            pool.reserve_b -= out;
        }
        save_pool(&env, &key, &pool);

        env.events().publish(
            (symbol_short!("swap"), trader),
            (token_in, token_out, amount_in, out),
        );
        Ok(out)
    }
}
