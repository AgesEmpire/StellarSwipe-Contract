#![no_std]
//! Multi-pair constant-product liquidity pool.
//!
//! * #1591 — persistent storage schema: one `PoolData` per token pair under
//!   `DataKey::Pool(token_a, token_b)`, LP balances under `DataKey::Shares`.
//! * #1592 — `add_liquidity`: geometric-mean shares on first deposit,
//!   proportional shares afterwards.
//! * #1593 — `remove_liquidity`: burns shares, updates reserves atomically and
//!   enforces minimum outputs.
//! * #1594 — every asset movement goes through `token::Client`; deposits are
//!   pulled with `transfer_from` against the user's allowance, withdrawals are
//!   paid with `transfer`. Reserves are only ever changed together with a
//!   matching token transfer.
//!
//! Pairs are stored in canonical order (lower address first) so `(A, B)` and
//! `(B, A)` resolve to the same pool. Public functions accept either order and
//! return amounts in the order the caller passed the tokens.

use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, symbol_short, token, Address, Env,
};

const TTL_THRESHOLD: u32 = 17_280; // ~1 day
const TTL_EXTEND_TO: u32 = 518_400; // ~30 days

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum Error {
    InvalidAmount = 1,
    IdenticalTokens = 2,
    PoolNotFound = 3,
    InsufficientShares = 4,
    SlippageExceeded = 5,
    InsufficientLiquidity = 6,
    Overflow = 7,
}

/// Storage keys. Token pairs are always stored in canonical order.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DataKey {
    /// `PoolData` for the pair `(token_a, token_b)`.
    Pool(Address, Address),
    /// LP share balance of `owner` in the pair `(token_a, token_b)`.
    Shares(Address, Address, Address),
}

#[contracttype]
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PoolData {
    pub reserve_a: i128,
    pub reserve_b: i128,
    pub total_shares: i128,
}

// ---------------------------------------------------------------------------
// Storage helpers (#1591)
// ---------------------------------------------------------------------------

/// Returns the pair in canonical order and whether the input was flipped.
fn sort_pair(token_a: &Address, token_b: &Address) -> Result<(Address, Address, bool), Error> {
    if token_a == token_b {
        return Err(Error::IdenticalTokens);
    }
    if token_a < token_b {
        Ok((token_a.clone(), token_b.clone(), false))
    } else {
        Ok((token_b.clone(), token_a.clone(), true))
    }
}

pub fn read_pool(env: &Env, token_a: &Address, token_b: &Address) -> Option<PoolData> {
    let key = DataKey::Pool(token_a.clone(), token_b.clone());
    let storage = env.storage().persistent();
    let pool: Option<PoolData> = storage.get(&key);
    if pool.is_some() {
        storage.extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
    }
    pool
}

pub fn write_pool(env: &Env, token_a: &Address, token_b: &Address, pool: &PoolData) {
    let key = DataKey::Pool(token_a.clone(), token_b.clone());
    let storage = env.storage().persistent();
    storage.set(&key, pool);
    storage.extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
}

fn read_shares(env: &Env, token_a: &Address, token_b: &Address, owner: &Address) -> i128 {
    let key = DataKey::Shares(token_a.clone(), token_b.clone(), owner.clone());
    let storage = env.storage().persistent();
    match storage.get(&key) {
        Some(s) => {
            storage.extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
            s
        }
        None => 0,
    }
}

fn write_shares(env: &Env, token_a: &Address, token_b: &Address, owner: &Address, shares: i128) {
    let key = DataKey::Shares(token_a.clone(), token_b.clone(), owner.clone());
    let storage = env.storage().persistent();
    if shares == 0 {
        storage.remove(&key);
    } else {
        storage.set(&key, &shares);
        storage.extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
    }
}

// ---------------------------------------------------------------------------
// Math
// ---------------------------------------------------------------------------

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

fn mul_div(a: i128, b: i128, c: i128) -> Result<i128, Error> {
    a.checked_mul(b)
        .and_then(|p| p.checked_div(c))
        .ok_or(Error::Overflow)
}

// ---------------------------------------------------------------------------
// Token movements (#1594) — the only places balances change.
// ---------------------------------------------------------------------------

/// Pull `amount` of `token` from `from` into the pool using the allowance the
/// user granted to this contract.
fn pull(env: &Env, token: &Address, from: &Address, amount: i128) {
    let this = env.current_contract_address();
    token::Client::new(env, token).transfer_from(&this, from, &this, &amount);
}

fn push(env: &Env, token: &Address, to: &Address, amount: i128) {
    token::Client::new(env, token).transfer(&env.current_contract_address(), to, &amount);
}

#[contract]
pub struct LiquidityPool;

#[contractimpl]
impl LiquidityPool {
    /// Deposit both tokens and mint LP shares (#1592).
    ///
    /// The user must have approved this contract for at least `amount_a` /
    /// `amount_b`. On an existing pool only the proportional amounts are
    /// pulled (the excess of one side stays with the user). Returns
    /// `(used_a, used_b, shares)` in the caller's token order.
    pub fn add_liquidity(
        env: Env,
        user: Address,
        token_a: Address,
        token_b: Address,
        amount_a: i128,
        amount_b: i128,
        min_shares: i128,
    ) -> Result<(i128, i128, i128), Error> {
        user.require_auth();
        if amount_a <= 0 || amount_b <= 0 || min_shares < 0 {
            return Err(Error::InvalidAmount);
        }
        let (t0, t1, flipped) = sort_pair(&token_a, &token_b)?;
        let (amt0, amt1) = if flipped {
            (amount_b, amount_a)
        } else {
            (amount_a, amount_b)
        };

        let mut pool = read_pool(&env, &t0, &t1).unwrap_or_default();

        let (used0, used1, shares) = if pool.total_shares == 0 {
            let product = amt0.checked_mul(amt1).ok_or(Error::Overflow)?;
            (amt0, amt1, isqrt(product))
        } else {
            let optimal1 = mul_div(amt0, pool.reserve_b, pool.reserve_a)?;
            let (u0, u1) = if optimal1 <= amt1 {
                (amt0, optimal1)
            } else {
                (mul_div(amt1, pool.reserve_a, pool.reserve_b)?, amt1)
            };
            let s0 = mul_div(u0, pool.total_shares, pool.reserve_a)?;
            let s1 = mul_div(u1, pool.total_shares, pool.reserve_b)?;
            (u0, u1, s0.min(s1))
        };

        if shares <= 0 || used0 <= 0 || used1 <= 0 {
            return Err(Error::InsufficientLiquidity);
        }
        if shares < min_shares {
            return Err(Error::SlippageExceeded);
        }

        pull(&env, &t0, &user, used0);
        pull(&env, &t1, &user, used1);

        pool.reserve_a = pool.reserve_a.checked_add(used0).ok_or(Error::Overflow)?;
        pool.reserve_b = pool.reserve_b.checked_add(used1).ok_or(Error::Overflow)?;
        pool.total_shares = pool.total_shares.checked_add(shares).ok_or(Error::Overflow)?;
        write_pool(&env, &t0, &t1, &pool);

        let held = read_shares(&env, &t0, &t1, &user);
        write_shares(
            &env,
            &t0,
            &t1,
            &user,
            held.checked_add(shares).ok_or(Error::Overflow)?,
        );

        let (out_a, out_b) = if flipped { (used1, used0) } else { (used0, used1) };
        env.events().publish(
            (symbol_short!("liq_add"), user),
            (token_a, token_b, out_a, out_b, shares),
        );
        Ok((out_a, out_b, shares))
    }

    /// Burn `shares` and withdraw the proportional reserves (#1593).
    ///
    /// Reverts with `SlippageExceeded` if either output is below its minimum.
    /// Returns `(amount_a, amount_b)` in the caller's token order.
    pub fn remove_liquidity(
        env: Env,
        user: Address,
        token_a: Address,
        token_b: Address,
        shares: i128,
        min_a: i128,
        min_b: i128,
    ) -> Result<(i128, i128), Error> {
        user.require_auth();
        if shares <= 0 {
            return Err(Error::InvalidAmount);
        }
        let (t0, t1, flipped) = sort_pair(&token_a, &token_b)?;
        let (min0, min1) = if flipped { (min_b, min_a) } else { (min_a, min_b) };

        let mut pool = read_pool(&env, &t0, &t1).ok_or(Error::PoolNotFound)?;
        let held = read_shares(&env, &t0, &t1, &user);
        if shares > held {
            return Err(Error::InsufficientShares);
        }

        let out0 = mul_div(shares, pool.reserve_a, pool.total_shares)?;
        let out1 = mul_div(shares, pool.reserve_b, pool.total_shares)?;
        if out0 < min0 || out1 < min1 {
            return Err(Error::SlippageExceeded);
        }

        pool.reserve_a -= out0;
        pool.reserve_b -= out1;
        pool.total_shares -= shares;
        write_pool(&env, &t0, &t1, &pool);
        write_shares(&env, &t0, &t1, &user, held - shares);

        push(&env, &t0, &user, out0);
        push(&env, &t1, &user, out1);

        let (out_a, out_b) = if flipped { (out1, out0) } else { (out0, out1) };
        env.events().publish(
            (symbol_short!("liq_rem"), user),
            (token_a, token_b, out_a, out_b, shares),
        );
        Ok((out_a, out_b))
    }

    /// Pool state with reserves in the caller's token order.
    pub fn get_pool(env: Env, token_a: Address, token_b: Address) -> Result<PoolData, Error> {
        let (t0, t1, flipped) = sort_pair(&token_a, &token_b)?;
        let pool = read_pool(&env, &t0, &t1).ok_or(Error::PoolNotFound)?;
        Ok(if flipped {
            PoolData {
                reserve_a: pool.reserve_b,
                reserve_b: pool.reserve_a,
                total_shares: pool.total_shares,
            }
        } else {
            pool
        })
    }

    pub fn shares(env: Env, token_a: Address, token_b: Address, owner: Address) -> i128 {
        match sort_pair(&token_a, &token_b) {
            Ok((t0, t1, _)) => read_shares(&env, &t0, &t1, &owner),
            Err(_) => 0,
        }
    }
}

#[cfg(test)]
mod test;
