#![no_std]
//! Staking with a halving emission schedule. Each epoch of `epoch_ledgers`
//! ledgers emits at half the previous rate. Rewards never exceed what has been
//! funded.

use soroban_sdk::{contract, contracterror, contractimpl, contracttype, token, Address, Env};

const SCALE: i128 = 1_000_000_000_000;

#[contracterror]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Error {
    InvalidConfig = 1,
    InvalidAmount = 2,
    InsufficientStake = 3,
    Overflow = 4,
}

#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    Config,
    Pool,
    User(Address),
}

#[contracttype]
#[derive(Clone)]
pub struct Config {
    pub stake_token: Address,
    pub reward_token: Address,
    pub initial_rate: i128,
    pub start_ledger: u32,
    pub epoch_ledgers: u32,
}

#[contracttype]
#[derive(Clone)]
pub struct Pool {
    pub total_staked: i128,
    pub reward_per_share: i128,
    pub last_ledger: u32,
    /// Funded rewards not yet assigned to stakers.
    pub budget: i128,
}

#[contracttype]
#[derive(Clone, Default)]
pub struct User {
    pub staked: i128,
    pub paid_per_share: i128,
    pub accrued: i128,
}

/// Rate during the epoch containing `ledger`.
fn rate_at(config: &Config, ledger: u32) -> i128 {
    let epoch = ledger.saturating_sub(config.start_ledger) / config.epoch_ledgers;
    config.initial_rate.checked_shr(epoch).unwrap_or(0)
}

/// Total emitted between two ledgers, split at epoch boundaries.
fn emitted(config: &Config, from: u32, to: u32) -> i128 {
    let mut total: i128 = 0;
    let mut cursor = from;
    while cursor < to {
        let rate = rate_at(config, cursor);
        if rate == 0 {
            break;
        }
        let into = cursor.saturating_sub(config.start_ledger) % config.epoch_ledgers;
        let next = cursor.saturating_add(config.epoch_ledgers - into).min(to);
        total = total.saturating_add(rate.saturating_mul(i128::from(next - cursor)));
        cursor = next;
    }
    total
}

fn config(env: &Env) -> Result<Config, Error> {
    env.storage()
        .instance()
        .get(&DataKey::Config)
        .ok_or(Error::InvalidConfig)
}

fn pool(env: &Env) -> Result<Pool, Error> {
    env.storage()
        .instance()
        .get(&DataKey::Pool)
        .ok_or(Error::InvalidConfig)
}

/// Bring the pool and `who` up to the current ledger.
fn checkpoint(env: &Env, who: &Address) -> Result<(Pool, User), Error> {
    let config = config(env)?;
    let mut pool = pool(env)?;
    let now = env.ledger().sequence();
    if pool.total_staked > 0 {
        let reward = emitted(&config, pool.last_ledger, now).min(pool.budget);
        pool.reward_per_share = pool
            .reward_per_share
            .checked_add(reward.checked_mul(SCALE).ok_or(Error::Overflow)? / pool.total_staked)
            .ok_or(Error::Overflow)?;
        pool.budget -= reward;
    }
    pool.last_ledger = now;
    let mut user: User = env
        .storage()
        .persistent()
        .get(&DataKey::User(who.clone()))
        .unwrap_or_default();
    let owed = user
        .staked
        .checked_mul(pool.reward_per_share - user.paid_per_share)
        .ok_or(Error::Overflow)?
        / SCALE;
    user.accrued = user.accrued.checked_add(owed).ok_or(Error::Overflow)?;
    user.paid_per_share = pool.reward_per_share;
    Ok((pool, user))
}

fn save(env: &Env, who: &Address, pool: &Pool, user: &User) {
    env.storage().instance().set(&DataKey::Pool, pool);
    env.storage()
        .persistent()
        .set(&DataKey::User(who.clone()), user);
}

#[contract]
pub struct EmissionStaking;

#[contractimpl]
impl EmissionStaking {
    pub fn __constructor(
        env: Env,
        stake_token: Address,
        reward_token: Address,
        initial_rate: i128,
        epoch_ledgers: u32,
    ) -> Result<(), Error> {
        if initial_rate <= 0 || epoch_ledgers == 0 {
            return Err(Error::InvalidConfig);
        }
        let now = env.ledger().sequence();
        env.storage().instance().set(
            &DataKey::Config,
            &Config {
                stake_token,
                reward_token,
                initial_rate,
                start_ledger: now,
                epoch_ledgers,
            },
        );
        env.storage().instance().set(
            &DataKey::Pool,
            &Pool {
                total_staked: 0,
                reward_per_share: 0,
                last_ledger: now,
                budget: 0,
            },
        );
        Ok(())
    }

    /// Emission per ledger at the current ledger.
    pub fn current_emission_rate(env: Env) -> Result<i128, Error> {
        Ok(rate_at(&config(&env)?, env.ledger().sequence()))
    }

    /// Add reward tokens to be emitted.
    pub fn fund(env: Env, from: Address, amount: i128) -> Result<(), Error> {
        from.require_auth();
        if amount <= 0 {
            return Err(Error::InvalidAmount);
        }
        let (mut pool, user) = checkpoint(&env, &from)?;
        token::Client::new(&env, &config(&env)?.reward_token).transfer(
            &from,
            &env.current_contract_address(),
            &amount,
        );
        pool.budget = pool.budget.checked_add(amount).ok_or(Error::Overflow)?;
        save(&env, &from, &pool, &user);
        Ok(())
    }

    pub fn stake(env: Env, who: Address, amount: i128) -> Result<(), Error> {
        who.require_auth();
        if amount <= 0 {
            return Err(Error::InvalidAmount);
        }
        let (mut pool, mut user) = checkpoint(&env, &who)?;
        token::Client::new(&env, &config(&env)?.stake_token).transfer(
            &who,
            &env.current_contract_address(),
            &amount,
        );
        user.staked = user.staked.checked_add(amount).ok_or(Error::Overflow)?;
        pool.total_staked = pool
            .total_staked
            .checked_add(amount)
            .ok_or(Error::Overflow)?;
        save(&env, &who, &pool, &user);
        Ok(())
    }

    pub fn unstake(env: Env, who: Address, amount: i128) -> Result<(), Error> {
        who.require_auth();
        let (mut pool, mut user) = checkpoint(&env, &who)?;
        if amount <= 0 || amount > user.staked {
            return Err(Error::InsufficientStake);
        }
        user.staked -= amount;
        pool.total_staked -= amount;
        save(&env, &who, &pool, &user);
        token::Client::new(&env, &config(&env)?.stake_token).transfer(
            &env.current_contract_address(),
            &who,
            &amount,
        );
        Ok(())
    }

    pub fn claim_rewards(env: Env, who: Address) -> Result<i128, Error> {
        who.require_auth();
        let (pool, mut user) = checkpoint(&env, &who)?;
        let amount = user.accrued;
        user.accrued = 0;
        save(&env, &who, &pool, &user);
        if amount > 0 {
            token::Client::new(&env, &config(&env)?.reward_token).transfer(
                &env.current_contract_address(),
                &who,
                &amount,
            );
        }
        Ok(amount)
    }
}
