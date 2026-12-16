#![no_std]
//! Extra rebate for large liquidity providers. The pool reports share balances
//! and swap fees; rebates accrue per provider and are claimed here, separately
//! from ordinary LP fees. The rebate is paid from tokens held by this
//! contract, so it must be funded by a plain token transfer.

use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, token, Address, Env, Vec,
};

const BPS: i128 = 10_000;
/// Providers tracked, which bounds the work done per swap.
pub const MAX_PROVIDERS: u32 = 50;

#[contracterror]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Error {
    NotInitialized = 1,
    InvalidAmount = 2,
    TooManyProviders = 3,
}

#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    Pool,
    Token,
    Providers,
    TotalShares,
    Shares(Address),
    Accrued(Address),
}

/// Rebate on a provider's part of each fee, by share of the pool:
/// over 25% earns 30%, over 10% earns 20%.
pub fn rebate_bps(shares: i128, total: i128) -> i128 {
    if total <= 0 || shares <= 0 {
        return 0;
    }
    let share = shares.saturating_mul(BPS) / total;
    if share > 2_500 {
        3_000
    } else if share > 1_000 {
        2_000
    } else {
        0
    }
}

fn get_i128(env: &Env, key: &DataKey) -> i128 {
    env.storage().persistent().get(key).unwrap_or(0)
}

fn require_pool(env: &Env) -> Result<(), Error> {
    let pool: Address = env
        .storage()
        .instance()
        .get(&DataKey::Pool)
        .ok_or(Error::NotInitialized)?;
    pool.require_auth();
    Ok(())
}

fn providers(env: &Env) -> Vec<Address> {
    env.storage()
        .instance()
        .get(&DataKey::Providers)
        .unwrap_or_else(|| Vec::new(env))
}

#[contract]
pub struct LpRebate;

#[contractimpl]
impl LpRebate {
    pub fn __constructor(env: Env, pool: Address, token: Address) {
        env.storage().instance().set(&DataKey::Pool, &pool);
        env.storage().instance().set(&DataKey::Token, &token);
    }

    /// Pool: record a provider's current share balance.
    pub fn set_shares(env: Env, provider: Address, shares: i128) -> Result<(), Error> {
        require_pool(&env)?;
        if shares < 0 {
            return Err(Error::InvalidAmount);
        }
        let mut list = providers(&env);
        let index = list.first_index_of(provider.clone());
        match index {
            None if shares > 0 => {
                if list.len() >= MAX_PROVIDERS {
                    return Err(Error::TooManyProviders);
                }
                list.push_back(provider.clone());
            }
            Some(i) if shares == 0 => {
                list.remove(i);
            }
            _ => {}
        }
        env.storage().instance().set(&DataKey::Providers, &list);
        let key = DataKey::Shares(provider);
        let total: i128 = env
            .storage()
            .instance()
            .get(&DataKey::TotalShares)
            .unwrap_or(0);
        env.storage().instance().set(
            &DataKey::TotalShares,
            &(total - get_i128(&env, &key) + shares),
        );
        env.storage().persistent().set(&key, &shares);
        Ok(())
    }

    /// Pool: accrue rebates for the fee of one swap.
    pub fn on_swap_fee(env: Env, fee: i128) -> Result<(), Error> {
        require_pool(&env)?;
        if fee <= 0 {
            return Err(Error::InvalidAmount);
        }
        let total: i128 = env
            .storage()
            .instance()
            .get(&DataKey::TotalShares)
            .unwrap_or(0);
        for provider in providers(&env).iter() {
            let shares = get_i128(&env, &DataKey::Shares(provider.clone()));
            let bps = rebate_bps(shares, total);
            if bps == 0 {
                continue;
            }
            let part = fee.saturating_mul(shares) / total;
            let key = DataKey::Accrued(provider);
            let rebate = part.saturating_mul(bps) / BPS;
            env.storage()
                .persistent()
                .set(&key, &(get_i128(&env, &key) + rebate));
        }
        Ok(())
    }

    pub fn accrued(env: Env, provider: Address) -> i128 {
        get_i128(&env, &DataKey::Accrued(provider))
    }

    pub fn claim(env: Env, provider: Address) -> Result<i128, Error> {
        provider.require_auth();
        let key = DataKey::Accrued(provider.clone());
        let amount = get_i128(&env, &key);
        if amount > 0 {
            let token: Address = env
                .storage()
                .instance()
                .get(&DataKey::Token)
                .ok_or(Error::NotInitialized)?;
            env.storage().persistent().set(&key, &0i128);
            token::Client::new(&env, &token).transfer(
                &env.current_contract_address(),
                &provider,
                &amount,
            );
        }
        Ok(amount)
    }
}
