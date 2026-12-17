#![no_std]
//! A two-token constant-product pool with a fee tier fixed at creation.
//!
//! Reserves are tracked in storage, so tokens sent directly to the contract are
//! not part of the pool and can be recovered by the admin.

use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, symbol_short, token, Address, Env,
};

const BPS: i128 = 10_000;
/// Supported fee tiers: 0.05%, 0.3% and 1%.
pub const FEE_TIERS: [u32; 3] = [5, 30, 100];

/// Ledgers per day at about five seconds per ledger.
pub const DAY_IN_LEDGERS: u32 = 17_280;
/// Entries are extended to this many ledgers.
pub const TTL_EXTEND_TO: u32 = 30 * DAY_IN_LEDGERS;
/// Extension happens once the remaining TTL drops below this.
pub const TTL_THRESHOLD: u32 = TTL_EXTEND_TO - DAY_IN_LEDGERS;

#[contracterror]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Error {
    InvalidConfig = 1,
    InvalidAmount = 2,
    RatioOutOfTolerance = 3,
    InsufficientShares = 4,
    InsufficientLiquidity = 5,
    SlippageExceeded = 6,
    UnknownToken = 7,
    ReservedForPool = 8,
    Overflow = 9,
    CallerNotAllowed = 10,
}

#[contracttype]
#[derive(Clone)]
pub struct Config {
    pub admin: Address,
    pub token_a: Address,
    pub token_b: Address,
    pub fee_bps: u32,
    pub tolerance_bps: u32,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Reserves {
    pub a: i128,
    pub b: i128,
    pub total_shares: i128,
}

#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    Config,
    Reserves,
    Shares(Address),
    Router(Address),
}

fn mul_div(x: i128, y: i128, d: i128) -> Result<i128, Error> {
    x.checked_mul(y)
        .ok_or(Error::Overflow)?
        .checked_div(d)
        .ok_or(Error::Overflow)
}

fn mul_div_ceil(x: i128, y: i128, d: i128) -> Result<i128, Error> {
    let num = x.checked_mul(y).ok_or(Error::Overflow)?;
    let floor = num.checked_div(d).ok_or(Error::Overflow)?;
    if num % d == 0 {
        Ok(floor)
    } else {
        floor.checked_add(1).ok_or(Error::Overflow)
    }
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

/// Load config and reserves, extending the instance TTL on every invocation.
fn load(env: &Env) -> Result<(Config, Reserves), Error> {
    let storage = env.storage().instance();
    storage.extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
    Ok((
        storage.get(&DataKey::Config).ok_or(Error::InvalidConfig)?,
        storage.get(&DataKey::Reserves).ok_or(Error::InvalidConfig)?,
    ))
}

fn shares_of(env: &Env, who: &Address) -> i128 {
    let key = DataKey::Shares(who.clone());
    let storage = env.storage().persistent();
    match storage.get(&key) {
        Some(shares) => {
            storage.extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
            shares
        }
        None => 0,
    }
}

fn set_shares(env: &Env, who: &Address, shares: i128) {
    let key = DataKey::Shares(who.clone());
    let storage = env.storage().persistent();
    storage.set(&key, &shares);
    storage.extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
}

fn pull(env: &Env, token: &Address, from: &Address, amount: i128) {
    token::Client::new(env, token).transfer(from, &env.current_contract_address(), &amount);
}

fn push(env: &Env, token: &Address, to: &Address, amount: i128) {
    token::Client::new(env, token).transfer(&env.current_contract_address(), to, &amount);
}

#[contract]
pub struct PairPool;

#[contractimpl]
impl PairPool {
    pub fn __constructor(
        env: Env,
        admin: Address,
        token_a: Address,
        token_b: Address,
        fee_bps: u32,
    ) -> Result<(), Error> {
        if token_a == token_b || !FEE_TIERS.contains(&fee_bps) {
            return Err(Error::InvalidConfig);
        }
        let storage = env.storage().instance();
        storage.set(
            &DataKey::Config,
            &Config {
                admin,
                token_a,
                token_b,
                fee_bps,
                tolerance_bps: 100,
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
        storage.extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
        Ok(())
    }

    /// Admin: how far a deposit may stray from the pool ratio.
    pub fn set_tolerance(env: Env, tolerance_bps: u32) -> Result<(), Error> {
        let (mut config, _) = load(&env)?;
        config.admin.require_auth();
        if tolerance_bps > 10_000 {
            return Err(Error::InvalidConfig);
        }
        config.tolerance_bps = tolerance_bps;
        env.storage().instance().set(&DataKey::Config, &config);
        Ok(())
    }

    /// Deposit at the pool ratio. Only the in-ratio amounts are taken, so any
    /// excess stays with the depositor. Returns `(used_a, used_b, shares)`.
    pub fn add_liquidity(
        env: Env,
        user: Address,
        amount_a: i128,
        amount_b: i128,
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
            let optimal_b = mul_div(amount_a, reserves.b, reserves.a)?;
            let off = mul_div((amount_b - optimal_b).abs(), BPS, optimal_b.max(1))?;
            if off > i128::from(config.tolerance_bps) {
                return Err(Error::RatioOutOfTolerance);
            }
            let (used_a, used_b) = if amount_b >= optimal_b {
                (amount_a, optimal_b)
            } else {
                (mul_div(amount_b, reserves.a, reserves.b)?, amount_b)
            };
            let shares = mul_div(used_a, reserves.total_shares, reserves.a)?.min(mul_div(
                used_b,
                reserves.total_shares,
                reserves.b,
            )?);
            (used_a, used_b, shares)
        };
        if shares <= 0 || used_a <= 0 || used_b <= 0 {
            return Err(Error::InvalidAmount);
        }
        pull(&env, &config.token_a, &user, used_a);
        pull(&env, &config.token_b, &user, used_b);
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

    pub fn remove_liquidity(env: Env, user: Address, shares: i128) -> Result<(i128, i128), Error> {
        user.require_auth();
        let (config, mut reserves) = load(&env)?;
        let held = shares_of(&env, &user);
        if shares <= 0 || shares > held {
            return Err(Error::InsufficientShares);
        }
        let out_a = mul_div(reserves.a, shares, reserves.total_shares)?;
        let out_b = mul_div(reserves.b, shares, reserves.total_shares)?;
        reserves.a -= out_a;
        reserves.b -= out_b;
        reserves.total_shares -= shares;
        env.storage().instance().set(&DataKey::Reserves, &reserves);
        set_shares(&env, &user, held - shares);
        push(&env, &config.token_a, &user, out_a);
        push(&env, &config.token_b, &user, out_b);
        Ok((out_a, out_b))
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
        let a_in = token_in == config.token_a;
        if !a_in && token_in != config.token_b {
            return Err(Error::UnknownToken);
        }
        if amount_in <= 0 {
            return Err(Error::InvalidAmount);
        }
        let (reserve_in, reserve_out, token_out) = if a_in {
            (reserves.a, reserves.b, config.token_b.clone())
        } else {
            (reserves.b, reserves.a, config.token_a.clone())
        };
        if reserve_in <= 0 || reserve_out <= 0 {
            return Err(Error::InsufficientLiquidity);
        }
        let net = mul_div(amount_in, BPS - i128::from(config.fee_bps), BPS)?;
        let out = mul_div(reserve_out, net, reserve_in + net)?;
        if out <= 0 || out < min_out {
            return Err(Error::SlippageExceeded);
        }
        pull(&env, &token_in, &user, amount_in);
        push(&env, &token_out, &user, out);
        let new_in = reserve_in.checked_add(amount_in).ok_or(Error::Overflow)?;
        if a_in {
            reserves.a = new_in;
            reserves.b = reserve_out - out;
        } else {
            reserves.b = new_in;
            reserves.a = reserve_out - out;
        }
        env.storage().instance().set(&DataKey::Reserves, &reserves);
        Ok(out)
    }

    /// Buy an exact output amount, paying at most `max_amount_in`.
    /// Returns the actual input amount charged.
    pub fn swap_exact_out(
        env: Env,
        user: Address,
        token_in: Address,
        token_out: Address,
        amount_out: i128,
        max_amount_in: i128,
    ) -> Result<i128, Error> {
        user.require_auth();
        let (config, mut reserves) = load(&env)?;
        let a_in = token_in == config.token_a;
        if !a_in && token_in != config.token_b {
            return Err(Error::UnknownToken);
        }
        let expected_out = if a_in {
            config.token_b.clone()
        } else {
            config.token_a.clone()
        };
        if token_out != expected_out {
            return Err(Error::UnknownToken);
        }
        if amount_out <= 0 || max_amount_in <= 0 {
            return Err(Error::InvalidAmount);
        }
        let (reserve_in, reserve_out) = if a_in {
            (reserves.a, reserves.b)
        } else {
            (reserves.b, reserves.a)
        };
        if reserve_in <= 0 || reserve_out <= 0 || amount_out >= reserve_out {
            return Err(Error::InsufficientLiquidity);
        }
        let denom = reserve_out - amount_out;
        let net_in = mul_div_ceil(reserve_in, amount_out, denom)?;
        let fee_denom = BPS - i128::from(config.fee_bps);
        let amount_in = mul_div_ceil(net_in, BPS, fee_denom)?;
        if amount_in <= 0 || amount_in > max_amount_in {
            return Err(Error::SlippageExceeded);
        }
        pull(&env, &token_in, &user, amount_in);
        push(&env, &expected_out, &user, amount_out);
        let new_in = reserve_in.checked_add(amount_in).ok_or(Error::Overflow)?;
        if a_in {
            reserves.a = new_in;
            reserves.b = reserve_out - amount_out;
        } else {
            reserves.b = new_in;
            reserves.a = reserve_out - amount_out;
        }
        env.storage().instance().set(&DataKey::Reserves, &reserves);
        Ok(amount_in)
    }

    /// Admin: allow or revoke a router contract for cross-contract swaps.
    pub fn set_router(env: Env, router: Address, allowed: bool) -> Result<(), Error> {
        let (config, _) = load(&env)?;
        config.admin.require_auth();
        let key = DataKey::Router(router);
        let storage = env.storage().persistent();
        storage.set(&key, &allowed);
        storage.extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
        Ok(())
    }

    /// Returns whether `router` is allowed to call `swap_exact_in`.
    pub fn is_router_allowed(env: Env, router: Address) -> Result<bool, Error> {
        load(&env)?;
        let key = DataKey::Router(router);
        let storage = env.storage().persistent();
        match storage.get(&key) {
            Some(allowed) => {
                storage.extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
                Ok(allowed)
            }
            None => Ok(false),
        }
    }

    /// Swap an exact input amount on behalf of an allowlisted caller contract.
    /// The caller contract address is validated against the router allowlist and
    /// must authorize the invocation.
    pub fn swap_exact_in(
        env: Env,
        caller: Address,
        token_in: Address,
        amount_in: i128,
        min_out: i128,
    ) -> Result<i128, Error> {
        caller.require_auth();
        if !Self::is_router_allowed(env.clone(), caller.clone())? {
            return Err(Error::CallerNotAllowed);
        }
        let (config, mut reserves) = load(&env)?;
        let a_in = token_in == config.token_a;
        if !a_in && token_in != config.token_b {
            return Err(Error::UnknownToken);
        }
        if amount_in <= 0 {
            return Err(Error::InvalidAmount);
        }
        let (reserve_in, reserve_out, token_out) = if a_in {
            (reserves.a, reserves.b, config.token_b.clone())
        } else {
            (reserves.b, reserves.a, config.token_a.clone())
        };
        if reserve_in <= 0 || reserve_out <= 0 {
            return Err(Error::InsufficientLiquidity);
        }
        let net = mul_div(amount_in, BPS - i128::from(config.fee_bps), BPS)?;
        let out = mul_div(reserve_out, net, reserve_in + net)?;
        if out <= 0 || out < min_out {
            return Err(Error::SlippageExceeded);
        }
        pull(&env, &token_in, &caller, amount_in);
        push(&env, &token_out, &caller, out);
        let new_in = reserve_in.checked_add(amount_in).ok_or(Error::Overflow)?;
        if a_in {
            reserves.a = new_in;
            reserves.b = reserve_out - out;
        } else {
            reserves.b = new_in;
            reserves.a = reserve_out - out;
        }
        env.storage().instance().set(&DataKey::Reserves, &reserves);
        Ok(out)
    }

    /// Sync stored reserves to actual token balances held by the contract.
    /// Permissionless: anyone can call to reconcile direct transfers.
    pub fn sync(env: Env) -> Result<Reserves, Error> {
        let (config, mut reserves) = load(&env)?;
        let old = reserves.clone();
        let actual_a =
            token::Client::new(&env, &config.token_a).balance(&env.current_contract_address());
        let actual_b =
            token::Client::new(&env, &config.token_b).balance(&env.current_contract_address());
        reserves.a = actual_a;
        reserves.b = actual_b;
        env.storage().instance().set(&DataKey::Reserves, &reserves);
        env.events().publish(
            (symbol_short!("sync"),),
            (old.a, old.b, reserves.a, reserves.b),
        );
        Ok(reserves)
    }

    /// Admin: rescue tokens accidentally sent to the contract (surplus only).
    pub fn rescue_tokens(
        env: Env,
        token: Address,
        amount: i128,
        recipient: Address,
    ) -> Result<(), Error> {
        let (config, reserves) = load(&env)?;
        config.admin.require_auth();
        if amount <= 0 {
            return Err(Error::InvalidAmount);
        }
        let reserved = if token == config.token_a {
            reserves.a
        } else if token == config.token_b {
            reserves.b
        } else {
            0
        };
        let held = token::Client::new(&env, &token).balance(&env.current_contract_address());
        if amount > held - reserved {
            return Err(Error::ReservedForPool);
        }
        push(&env, &token, &recipient, amount);
        env.events().publish(
            (symbol_short!("rescue"), token, recipient.clone()),
            amount,
        );
        Ok(())
    }

    /// Admin: send out tokens that are not part of the pool's reserves.
    pub fn recover_token(
        env: Env,
        token: Address,
        amount: i128,
        recipient: Address,
    ) -> Result<(), Error> {
        Self::rescue_tokens(env, token, amount, recipient)
    }

    pub fn reserves(env: Env) -> Result<Reserves, Error> {
        Ok(load(&env)?.1)
    }

    pub fn fee_bps(env: Env) -> Result<u32, Error> {
        Ok(load(&env)?.0.fee_bps)
    }

    pub fn shares(env: Env, who: Address) -> Result<i128, Error> {
        load(&env)?;
        Ok(shares_of(&env, &who))
    }
}
