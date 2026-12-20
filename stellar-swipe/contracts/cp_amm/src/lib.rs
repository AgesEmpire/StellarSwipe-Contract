#![no_std]
//! Two-token constant-product AMM (`x * y = k`) with a configurable protocol
//! fee.
//!
//! * The fee (basis points, admin storage) is deducted from the input before
//!   the AMM formula runs, and accumulates per token in `ProtocolFees`.
//! * After every swap the contract re-checks that `k` did not decrease.
//! * Accumulated fees are tracked outside the reserves and claimable by the
//!   admin.

use soroban_sdk::{contract, contracterror, contractimpl, contracttype, token, Address, Env};

pub mod math;
pub use math::{check_invariant, get_amount_out, split_fee, BPS};

#[cfg(test)]
mod test;

/// Default protocol fee: 0.3%.
pub const DEFAULT_FEE_BPS: u32 = 30;
/// Upper bound the admin may set: 10%.
pub const MAX_FEE_BPS: u32 = 1_000;

#[contracterror]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Error {
    InvalidConfig = 1,
    InvalidAmount = 2,
    InsufficientLiquidity = 3,
    SlippageExceeded = 4,
    UnknownToken = 5,
    Overflow = 6,
    InvalidFee = 7,
    InvariantViolated = 8,
    InsufficientShares = 9,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Reserves {
    pub a: i128,
    pub b: i128,
    pub total_shares: i128,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProtocolFees {
    pub a: i128,
    pub b: i128,
}

#[contracttype]
#[derive(Clone)]
enum DataKey {
    Admin,
    TokenA,
    TokenB,
    FeeBps,
    Reserves,
    ProtocolFees,
    Shares(Address),
}

fn admin(env: &Env) -> Address {
    env.storage().instance().get(&DataKey::Admin).unwrap()
}

fn tokens(env: &Env) -> (Address, Address) {
    let s = env.storage().instance();
    (s.get(&DataKey::TokenA).unwrap(), s.get(&DataKey::TokenB).unwrap())
}

fn reserves(env: &Env) -> Reserves {
    env.storage().instance().get(&DataKey::Reserves).unwrap()
}

fn fees(env: &Env) -> ProtocolFees {
    env.storage()
        .instance()
        .get(&DataKey::ProtocolFees)
        .unwrap_or(ProtocolFees { a: 0, b: 0 })
}

fn fee_bps(env: &Env) -> u32 {
    env.storage()
        .instance()
        .get(&DataKey::FeeBps)
        .unwrap_or(DEFAULT_FEE_BPS)
}

fn shares_of(env: &Env, who: &Address) -> i128 {
    env.storage()
        .persistent()
        .get(&DataKey::Shares(who.clone()))
        .unwrap_or(0)
}

/// Resolve `token_in` to (is_a, token_out) or fail on an unknown token.
fn direction(env: &Env, token_in: &Address) -> Result<(bool, Address), Error> {
    let (a, b) = tokens(env);
    if *token_in == a {
        Ok((true, b))
    } else if *token_in == b {
        Ok((false, a))
    } else {
        Err(Error::UnknownToken)
    }
}

/// Fee-adjusted quote: returns `(amount_out, fee)`.
fn quote(env: &Env, a_in: bool, amount_in: i128) -> Result<(i128, i128), Error> {
    let r = reserves(env);
    let (reserve_in, reserve_out) = if a_in { (r.a, r.b) } else { (r.b, r.a) };
    let (net, fee) = split_fee(amount_in, fee_bps(env))?;
    let out = get_amount_out(net, reserve_in, reserve_out)?;
    Ok((out, fee))
}

#[contract]
pub struct CpAmm;

#[contractimpl]
impl CpAmm {
    pub fn __constructor(
        env: Env,
        admin: Address,
        token_a: Address,
        token_b: Address,
        fee_bps: u32,
    ) -> Result<(), Error> {
        if token_a == token_b {
            return Err(Error::InvalidConfig);
        }
        if fee_bps > MAX_FEE_BPS {
            return Err(Error::InvalidFee);
        }
        let s = env.storage().instance();
        s.set(&DataKey::Admin, &admin);
        s.set(&DataKey::TokenA, &token_a);
        s.set(&DataKey::TokenB, &token_b);
        s.set(&DataKey::FeeBps, &fee_bps);
        s.set(&DataKey::Reserves, &Reserves { a: 0, b: 0, total_shares: 0 });
        s.set(&DataKey::ProtocolFees, &ProtocolFees { a: 0, b: 0 });
        Ok(())
    }

    /// Admin: update the protocol fee (basis points, at most `MAX_FEE_BPS`).
    pub fn set_fee_bps(env: Env, fee_bps: u32) -> Result<(), Error> {
        admin(&env).require_auth();
        if fee_bps > MAX_FEE_BPS {
            return Err(Error::InvalidFee);
        }
        env.storage().instance().set(&DataKey::FeeBps, &fee_bps);
        Ok(())
    }

    pub fn fee_bps(env: Env) -> u32 {
        fee_bps(&env)
    }

    pub fn reserves(env: Env) -> Reserves {
        reserves(&env)
    }

    pub fn protocol_fees(env: Env) -> ProtocolFees {
        fees(&env)
    }

    pub fn shares(env: Env, who: Address) -> i128 {
        shares_of(&env, &who)
    }

    /// Deposit both tokens. The first deposit mints `sqrt(a * b)` shares,
    /// later ones mint in proportion to the smaller side of the pool ratio.
    pub fn add_liquidity(env: Env, provider: Address, amount_a: i128, amount_b: i128) -> Result<i128, Error> {
        provider.require_auth();
        if amount_a <= 0 || amount_b <= 0 {
            return Err(Error::InvalidAmount);
        }
        let mut r = reserves(&env);
        let minted = if r.total_shares == 0 {
            math::isqrt(amount_a.checked_mul(amount_b).ok_or(Error::Overflow)?)
        } else {
            let sa = amount_a.checked_mul(r.total_shares).ok_or(Error::Overflow)? / r.a;
            let sb = amount_b.checked_mul(r.total_shares).ok_or(Error::Overflow)? / r.b;
            sa.min(sb)
        };
        if minted <= 0 {
            return Err(Error::InvalidAmount);
        }
        let (ta, tb) = tokens(&env);
        let me = env.current_contract_address();
        token::Client::new(&env, &ta).transfer(&provider, &me, &amount_a);
        token::Client::new(&env, &tb).transfer(&provider, &me, &amount_b);
        r.a = r.a.checked_add(amount_a).ok_or(Error::Overflow)?;
        r.b = r.b.checked_add(amount_b).ok_or(Error::Overflow)?;
        r.total_shares = r.total_shares.checked_add(minted).ok_or(Error::Overflow)?;
        env.storage().instance().set(&DataKey::Reserves, &r);
        let held = shares_of(&env, &provider) + minted;
        env.storage().persistent().set(&DataKey::Shares(provider), &held);
        Ok(minted)
    }

    /// Burn `shares` for a pro-rata slice of both reserves.
    pub fn remove_liquidity(env: Env, provider: Address, shares: i128) -> Result<(i128, i128), Error> {
        provider.require_auth();
        let held = shares_of(&env, &provider);
        if shares <= 0 || shares > held {
            return Err(Error::InsufficientShares);
        }
        let mut r = reserves(&env);
        let out_a = r.a.checked_mul(shares).ok_or(Error::Overflow)? / r.total_shares;
        let out_b = r.b.checked_mul(shares).ok_or(Error::Overflow)? / r.total_shares;
        r.a -= out_a;
        r.b -= out_b;
        r.total_shares -= shares;
        env.storage().instance().set(&DataKey::Reserves, &r);
        env.storage()
            .persistent()
            .set(&DataKey::Shares(provider.clone()), &(held - shares));
        let (ta, tb) = tokens(&env);
        let me = env.current_contract_address();
        token::Client::new(&env, &ta).transfer(&me, &provider, &out_a);
        token::Client::new(&env, &tb).transfer(&me, &provider, &out_b);
        Ok((out_a, out_b))
    }

    /// Quote the output of a swap, with the protocol fee already deducted.
    pub fn get_amount_out(env: Env, token_in: Address, amount_in: i128) -> Result<i128, Error> {
        let (a_in, _) = direction(&env, &token_in)?;
        Ok(quote(&env, a_in, amount_in)?.0)
    }

    /// Swap `amount_in` of `token_in` for at least `min_out` of the other token.
    pub fn swap(
        env: Env,
        user: Address,
        token_in: Address,
        amount_in: i128,
        min_out: i128,
    ) -> Result<i128, Error> {
        user.require_auth();
        let (a_in, token_out) = direction(&env, &token_in)?;
        let (out, fee) = quote(&env, a_in, amount_in)?;
        if out < min_out {
            return Err(Error::SlippageExceeded);
        }

        let mut r = reserves(&env);
        let mut f = fees(&env);
        let net = amount_in - fee;
        let (old_in, old_out) = if a_in { (r.a, r.b) } else { (r.b, r.a) };
        let new_in = old_in.checked_add(net).ok_or(Error::Overflow)?;
        let new_out = old_out.checked_sub(out).ok_or(Error::Overflow)?;
        check_invariant(old_in, old_out, new_in, new_out)?;
        if a_in {
            r.a = new_in;
            r.b = new_out;
            f.a = f.a.checked_add(fee).ok_or(Error::Overflow)?;
        } else {
            r.b = new_in;
            r.a = new_out;
            f.b = f.b.checked_add(fee).ok_or(Error::Overflow)?;
        }
        let s = env.storage().instance();
        s.set(&DataKey::Reserves, &r);
        s.set(&DataKey::ProtocolFees, &f);

        let me = env.current_contract_address();
        token::Client::new(&env, &token_in).transfer(&user, &me, &amount_in);
        token::Client::new(&env, &token_out).transfer(&me, &user, &out);
        Ok(out)
    }

    /// Admin: transfer all accumulated protocol fees to `to` and reset them.
    pub fn claim_fees(env: Env, to: Address) -> Result<ProtocolFees, Error> {
        admin(&env).require_auth();
        let f = fees(&env);
        env.storage()
            .instance()
            .set(&DataKey::ProtocolFees, &ProtocolFees { a: 0, b: 0 });
        let (ta, tb) = tokens(&env);
        let me = env.current_contract_address();
        if f.a > 0 {
            token::Client::new(&env, &ta).transfer(&me, &to, &f.a);
        }
        if f.b > 0 {
            token::Client::new(&env, &tb).transfer(&me, &to, &f.b);
        }
        Ok(f)
    }
}
