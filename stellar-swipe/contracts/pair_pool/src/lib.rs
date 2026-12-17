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
}

#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum PoolType {
    ConstantProduct = 0,
    Stable = 1,
}

#[contracttype]
#[derive(Clone)]
pub struct Config {
    pub admin: Address,
    pub token_a: Address,
    pub token_b: Address,
    pub fee_bps: u32,
    pub tolerance_bps: u32,
    pub pool_type: PoolType,
    pub amp: u32,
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
pub struct RewardState {
    pub reward_token: Address,
    pub reward_rate: i128, // tokens per ledger
    pub last_ledger: u32,
    pub acc_reward_per_share: i128, // scaled by PRECISION
    pub reward_reserve: i128,
}

#[contracttype]
#[derive(Clone)]
pub struct UserReward {
    pub pending: i128,
    pub reward_debt: i128,
}

#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    Config,
    Reserves,
    Shares(Address),
    RewardState,
    UserReward(Address),
}

const PRECISION: i128 = 1_000_000_000_000; // 1e12

fn mul_div(x: i128, y: i128, d: i128) -> Result<i128, Error> {
    x.checked_mul(y)
        .ok_or(Error::Overflow)?
        .checked_div(d)
        .ok_or(Error::Overflow)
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

fn get_d(x: i128, y: i128, amp: u32) -> Result<i128, Error> {
    let s = x.checked_add(y).ok_or(Error::Overflow)?;
    if s == 0 {
        return Ok(0);
    }
    let ann = (amp as i128).checked_mul(2).ok_or(Error::Overflow)?; // A * n, n=2
    let mut d = s;
    let mut i = 0;
    while i < 255 {
        // D_P = D^3 / (4 * x * y)
        let d_p = d
            .checked_mul(d).ok_or(Error::Overflow)?
            .checked_div(x.checked_mul(2).ok_or(Error::Overflow)?).ok_or(Error::Overflow)?
            .checked_mul(d).ok_or(Error::Overflow)?
            .checked_div(y.checked_mul(2).ok_or(Error::Overflow)?).ok_or(Error::Overflow)?;
        let d_prev = d;
        let numerator = (ann.checked_mul(s).ok_or(Error::Overflow)?
            .checked_add(d_p.checked_mul(2).ok_or(Error::Overflow)?).ok_or(Error::Overflow)?)
            .checked_mul(d).ok_or(Error::Overflow)?;
        let denominator = (ann.checked_sub(1).ok_or(Error::Overflow)?)
            .checked_mul(d).ok_or(Error::Overflow)?
            .checked_add(d_p.checked_mul(3).ok_or(Error::Overflow)?).ok_or(Error::Overflow)?;
        d = numerator.checked_div(denominator).ok_or(Error::Overflow)?;
        let diff = if d > d_prev { d - d_prev } else { d_prev - d };
        if diff <= 1 {
            return Ok(d);
        }
        i += 1;
    }
    Ok(d)
}

fn get_y(x_new: i128, amp: u32, d: i128) -> Result<i128, Error> {
    let ann = (amp as i128).checked_mul(2).ok_or(Error::Overflow)?; // A*n
    // c = D^3 / (4 * x_new * Ann)
    let c = d
        .checked_mul(d).ok_or(Error::Overflow)?
        .checked_div(x_new.checked_mul(2).ok_or(Error::Overflow)?).ok_or(Error::Overflow)?
        .checked_mul(d).ok_or(Error::Overflow)?
        .checked_div(ann.checked_mul(2).ok_or(Error::Overflow)?).ok_or(Error::Overflow)?;
    let b = x_new.checked_add(d.checked_div(ann).ok_or(Error::Overflow)?).ok_or(Error::Overflow)?;
    let mut y = d;
    let mut i = 0;
    while i < 255 {
        let y_prev = y;
        let numerator = y.checked_mul(y).ok_or(Error::Overflow)?.checked_add(c).ok_or(Error::Overflow)?;
        let denominator = y.checked_mul(2).ok_or(Error::Overflow)?
            .checked_add(b).ok_or(Error::Overflow)?
            .checked_sub(d).ok_or(Error::Overflow)?;
        y = numerator.checked_div(denominator).ok_or(Error::Overflow)?;
        let diff = if y > y_prev { y - y_prev } else { y_prev - y };
        if diff <= 1 {
            return Ok(y);
        }
        i += 1;
    }
    Ok(y)
}

fn stable_out(reserve_in: i128, reserve_out: i128, amount_in: i128, amp: u32, fee_bps: u32) -> Result<i128, Error> {
    let d = get_d(reserve_in, reserve_out, amp)?;
    let net = mul_div(amount_in, BPS - i128::from(fee_bps), BPS)?;
    let x_new = reserve_in.checked_add(net).ok_or(Error::Overflow)?;
    let y_new = get_y(x_new, amp, d)?;
    let out = reserve_out.checked_sub(y_new).ok_or(Error::Overflow)?;
    if out <= 0 {
        return Err(Error::InsufficientLiquidity);
    }
    // Ensure we don't return more than reserve
    if out >= reserve_out {
        return Err(Error::InsufficientLiquidity);
    }
    Ok(out)
}

fn cp_out(reserve_in: i128, reserve_out: i128, amount_in: i128, fee_bps: u32) -> Result<i128, Error> {
    let net = mul_div(amount_in, BPS - i128::from(fee_bps), BPS)?;
    let out = mul_div(reserve_out, net, reserve_in + net)?;
    Ok(out)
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
                pool_type: PoolType::ConstantProduct,
                amp: 0,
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

    /// Admin: configure pool as StableSwap with amplification coefficient A.
    pub fn set_stable(env: Env, amp: u32) -> Result<(), Error> {
        let (mut config, _) = load(&env)?;
        config.admin.require_auth();
        if amp == 0 {
            return Err(Error::InvalidConfig);
        }
        config.pool_type = PoolType::Stable;
        config.amp = amp;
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
        Self::sync_rewards(&env, &reserves);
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
        let before = shares_of(&env, &user);
        reserves.total_shares = reserves
            .total_shares
            .checked_add(shares)
            .ok_or(Error::Overflow)?;
        env.storage().instance().set(&DataKey::Reserves, &reserves);
        let after = before + shares;
        set_shares(&env, &user, after);
        Self::settle_user_reward(&env, &user, before, after);
        Ok((used_a, used_b, shares))
    }

    pub fn remove_liquidity(env: Env, user: Address, shares: i128) -> Result<(i128, i128), Error> {
        user.require_auth();
        let (config, mut reserves) = load(&env)?;
        let held = shares_of(&env, &user);
        if shares <= 0 || shares > held {
            return Err(Error::InsufficientShares);
        }
        Self::sync_rewards(&env, &reserves);
        let out_a = mul_div(reserves.a, shares, reserves.total_shares)?;
        let out_b = mul_div(reserves.b, shares, reserves.total_shares)?;
        reserves.a -= out_a;
        reserves.b -= out_b;
        reserves.total_shares -= shares;
        env.storage().instance().set(&DataKey::Reserves, &reserves);
        let after = held - shares;
        set_shares(&env, &user, after);
        Self::settle_user_reward(&env, &user, held, after);
        push(&env, &config.token_a, &user, out_a);
        push(&env, &config.token_b, &user, out_b);
        Ok((out_a, out_b))
    }

    /// Quote output amount for a swap without executing it.
    pub fn get_amount_out(
        env: Env,
        token_in: Address,
        amount_in: i128,
    ) -> Result<i128, Error> {
        let (config, reserves) = load(&env)?;
        if amount_in <= 0 {
            return Err(Error::InvalidAmount);
        }
        let a_in = token_in == config.token_a;
        if !a_in && token_in != config.token_b {
            return Err(Error::UnknownToken);
        }
        let (reserve_in, reserve_out) = if a_in {
            (reserves.a, reserves.b)
        } else {
            (reserves.b, reserves.a)
        };
        if reserve_in <= 0 || reserve_out <= 0 {
            return Err(Error::InsufficientLiquidity);
        }
        let out = match config.pool_type {
            PoolType::Stable => stable_out(reserve_in, reserve_out, amount_in, config.amp, config.fee_bps)?,
            PoolType::ConstantProduct => cp_out(reserve_in, reserve_out, amount_in, config.fee_bps)?,
        };
        if out <= 0 {
            return Err(Error::InsufficientLiquidity);
        }
        Ok(out)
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
        let out = match config.pool_type {
            PoolType::Stable => stable_out(reserve_in, reserve_out, amount_in, config.amp, config.fee_bps)?,
            PoolType::ConstantProduct => cp_out(reserve_in, reserve_out, amount_in, config.fee_bps)?,
        };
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

    /// Admin: send out tokens that are not part of the pool's reserves.
    pub fn recover_token(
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
        // do not allow draining configured reward reserve
        let reward_reserved = if let Some(rs) = env.storage().instance().get::<_, RewardState>(&DataKey::RewardState) {
            if rs.reward_token == token { rs.reward_reserve } else { 0 }
        } else { 0 };
        let held = token::Client::new(&env, &token).balance(&env.current_contract_address());
        if amount > held - reserved - reward_reserved {
            return Err(Error::ReservedForPool);
        }
        push(&env, &token, &recipient, amount);
        env.events()
            .publish((symbol_short!("recovered"), token, recipient), amount);
        Ok(())
    }

    // -------- Liquidity mining rewards (issue #1550) --------

    /// Admin configures or updates reward distribution.
    /// `reward_rate` is tokens per ledger. Call with same token to update rate.
    pub fn set_reward(env: Env, reward_token: Address, reward_rate: i128) -> Result<(), Error> {
        let (config, reserves) = load(&env)?;
        config.admin.require_auth();
        if reward_rate < 0 {
            return Err(Error::InvalidAmount);
        }
        Self::sync_rewards(&env, &reserves);
        let mut rs = env
            .storage()
            .instance()
            .get::<_, RewardState>(&DataKey::RewardState)
            .unwrap_or(RewardState {
                reward_token: reward_token.clone(),
                reward_rate: 0,
                last_ledger: env.ledger().sequence(),
                acc_reward_per_share: 0,
                reward_reserve: 0,
            });
        rs.reward_token = reward_token;
        rs.reward_rate = reward_rate;
        rs.last_ledger = env.ledger().sequence();
        env.storage().instance().set(&DataKey::RewardState, &rs);
        Ok(())
    }

    /// Fund reward reserve. Anyone can fund.
    pub fn fund_rewards(env: Env, funder: Address, amount: i128) -> Result<(), Error> {
        funder.require_auth();
        let (_, _) = load(&env)?;
        if amount <= 0 {
            return Err(Error::InvalidAmount);
        }
        let mut rs = env
            .storage()
            .instance()
            .get::<_, RewardState>(&DataKey::RewardState)
            .ok_or(Error::InvalidConfig)?;
        pull(&env, &rs.reward_token, &funder, amount);
        rs.reward_reserve = rs.reward_reserve.checked_add(amount).ok_or(Error::Overflow)?;
        env.storage().instance().set(&DataKey::RewardState, &rs);
        Ok(())
    }

    /// Accrued rewards for a user (not yet claimed).
    pub fn pending_rewards(env: Env, who: Address) -> Result<i128, Error> {
        let (_, reserves) = load(&env)?;
        let Some(mut rs) = env.storage().instance().get::<_, RewardState>(&DataKey::RewardState) else {
            return Ok(0);
        };
        Self::update_reward_state(&env, &reserves, &mut rs);
        let shares = shares_of(&env, &who);
        let ur = env.storage().persistent().get::<_, UserReward>(&DataKey::UserReward(who.clone())).unwrap_or(UserReward{pending:0,reward_debt:0});
        let accrued = shares
            .checked_mul(rs.acc_reward_per_share).ok_or(Error::Overflow)?
            .checked_div(PRECISION).ok_or(Error::Overflow)?;
        Ok(ur.pending.checked_add(accrued - ur.reward_debt).ok_or(Error::Overflow)?)
    }

    /// Claim accrued rewards to caller.
    pub fn claim_rewards(env: Env, user: Address) -> Result<i128, Error> {
        user.require_auth();
        let (_, reserves) = load(&env)?;
        Self::sync_rewards(&env, &reserves);
        let before = shares_of(&env, &user);
        Self::settle_user_reward(&env, &user, before, before);
        let key = DataKey::UserReward(user.clone());
        let mut ur = env.storage().persistent().get::<_, UserReward>(&key).unwrap_or(UserReward{pending:0,reward_debt:0});
        let pending = ur.pending;
        if pending <= 0 {
            return Ok(0);
        }
        let mut rs = env.storage().instance().get::<_, RewardState>(&DataKey::RewardState).ok_or(Error::InvalidConfig)?;
        let pay = if pending > rs.reward_reserve { rs.reward_reserve } else { pending };
        if pay <= 0 { return Ok(0); }
        ur.pending -= pay;
        rs.reward_reserve -= pay;
        env.storage().persistent().set(&key, &ur);
        env.storage().persistent().extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
        env.storage().instance().set(&DataKey::RewardState, &rs);
        push(&env, &rs.reward_token, &user, pay);
        Ok(pay)
    }

    fn update_reward_state(env: &Env, reserves: &Reserves, rs: &mut RewardState) {
        let now = env.ledger().sequence();
        if now <= rs.last_ledger {
            return;
        }
        let elapsed = (now - rs.last_ledger) as i128;
        if reserves.total_shares > 0 && rs.reward_rate > 0 {
            let reward = elapsed * rs.reward_rate;
            rs.acc_reward_per_share = rs.acc_reward_per_share + (reward * PRECISION) / reserves.total_shares;
        }
        rs.last_ledger = now;
    }

    fn sync_rewards(env: &Env, reserves: &Reserves) {
        if let Some(mut rs) = env.storage().instance().get::<_, RewardState>(&DataKey::RewardState) {
            Self::update_reward_state(env, reserves, &mut rs);
            env.storage().instance().set(&DataKey::RewardState, &rs);
        }
    }

    fn settle_user_reward(env: &Env, user: &Address, old_shares: i128, new_shares: i128) {
        let Some(rs) = env.storage().instance().get::<_, RewardState>(&DataKey::RewardState) else { return; };
        let key = DataKey::UserReward(user.clone());
        let mut ur = env.storage().persistent().get::<_, UserReward>(&key).unwrap_or(UserReward{pending:0,reward_debt:0});
        let accrued = old_shares * rs.acc_reward_per_share / PRECISION;
        if accrued > ur.reward_debt {
            ur.pending += accrued - ur.reward_debt;
        }
        ur.reward_debt = new_shares * rs.acc_reward_per_share / PRECISION;
        env.storage().persistent().set(&key, &ur);
        env.storage().persistent().extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
    }

    pub fn reserves(env: Env) -> Result<Reserves, Error> {
        Ok(load(&env)?.1)
    }

    pub fn fee_bps(env: Env) -> Result<u32, Error> {
        Ok(load(&env)?.0.fee_bps)
    }

    pub fn pool_type(env: Env) -> Result<PoolType, Error> {
        Ok(load(&env)?.0.pool_type)
    }

    pub fn amp(env: Env) -> Result<u32, Error> {
        Ok(load(&env)?.0.amp)
    }

    pub fn shares(env: Env, who: Address) -> Result<i128, Error> {
        load(&env)?;
        Ok(shares_of(&env, &who))
    }
}
