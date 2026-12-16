#![no_std]
//! Stake LP share tokens to earn a fixed reward rate per second, split in
//! proportion to stake. Rewards never exceed what has been funded.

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
    pub rate: i128,
}

#[contracttype]
#[derive(Clone)]
pub struct Pool {
    pub total_staked: i128,
    pub reward_per_share: i128,
    pub last_time: u64,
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

fn config(env: &Env) -> Result<Config, Error> {
    env.storage()
        .instance()
        .get(&DataKey::Config)
        .ok_or(Error::InvalidConfig)
}

fn checkpoint(env: &Env, who: &Address) -> Result<(Pool, User), Error> {
    let config = config(env)?;
    let mut pool: Pool = env
        .storage()
        .instance()
        .get(&DataKey::Pool)
        .ok_or(Error::InvalidConfig)?;
    let now = env.ledger().timestamp();
    if pool.total_staked > 0 {
        let reward = config
            .rate
            .saturating_mul(i128::from(now - pool.last_time))
            .min(pool.budget);
        pool.reward_per_share = pool
            .reward_per_share
            .checked_add(reward.checked_mul(SCALE).ok_or(Error::Overflow)? / pool.total_staked)
            .ok_or(Error::Overflow)?;
        pool.budget -= reward;
    }
    pool.last_time = now;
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
pub struct LpStaking;

#[contractimpl]
impl LpStaking {
    pub fn __constructor(
        env: Env,
        stake_token: Address,
        reward_token: Address,
        rate: i128,
    ) -> Result<(), Error> {
        if rate <= 0 {
            return Err(Error::InvalidConfig);
        }
        env.storage().instance().set(
            &DataKey::Config,
            &Config {
                stake_token,
                reward_token,
                rate,
            },
        );
        env.storage().instance().set(
            &DataKey::Pool,
            &Pool {
                total_staked: 0,
                reward_per_share: 0,
                last_time: env.ledger().timestamp(),
                budget: 0,
            },
        );
        Ok(())
    }

    /// Add reward tokens to be distributed.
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
