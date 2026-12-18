#![no_std]
//! A two-token constant-product pool with a fee tier fixed at creation.
//!
//! Reserves are tracked in storage, so tokens sent directly to the contract are
//! not part of the pool and can be recovered by the admin.

use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, symbol_short, token, Address, Env,
    IntoVal, Symbol, Vec,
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
    FlashLoanNotRepaid = 10,
    InvalidFee = 11,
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
    FlashLoanFeeBps,
    TwapObservations,
}

/// Price accumulator observation for TWAP oracle.
/// `price_cumulative` accumulates price * elapsed_seconds over time.
#[contracttype]
#[derive(Clone)]
pub struct TwapObservation {
    pub timestamp: u64,
    pub price_cumulative: i128,
    pub price: i128, // token_b per token_a, scaled by PRICE_SCALE
    pub last_ledger: u32,
}

pub const PRICE_SCALE: i128 = 1_000_000_000_000;
const MAX_TWAP_OBSERVATIONS: u32 = 32;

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
        // Default flash loan fee: 0.09% (9 bps)
        storage.set(&DataKey::FlashLoanFeeBps, &9u32);
        let mut obs = soroban_sdk::Vec::new(&env);
        obs.push_back(TwapObservation {
            timestamp: env.ledger().timestamp(),
            price_cumulative: 0,
            price: 0,
            last_ledger: env.ledger().sequence(),
        });
        env.storage().persistent().set(&DataKey::TwapObservations, &obs);
        env.storage().persistent().extend_ttl(&DataKey::TwapObservations, TTL_THRESHOLD, TTL_EXTEND_TO);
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

    /// Admin: configure flash loan fee in basis points.
    pub fn set_flash_loan_fee(env: Env, fee_bps: u32) -> Result<(), Error> {
        let (config, _) = load(&env)?;
        config.admin.require_auth();
        if fee_bps > 10_000 {
            return Err(Error::InvalidFee);
        }
        env.storage()
            .instance()
            .set(&DataKey::FlashLoanFeeBps, &fee_bps);
        Ok(())
    }

    pub fn flash_loan_fee_bps(env: Env) -> Result<u32, Error> {
        load(&env)?;
        Ok(env
            .storage()
            .instance()
            .get(&DataKey::FlashLoanFeeBps)
            .unwrap_or(9u32))
    }

    /// Flash loan: lend `amount` of `token` to `receiver`, invoke callback, then
    /// require repayment of amount + fee within the same transaction.
    /// Callback signature: `on_flash_loan(initiator, token, amount, fee)`.
    pub fn flash_loan(
        env: Env,
        initiator: Address,
        token: Address,
        amount: i128,
        receiver: Address,
    ) -> Result<i128, Error> {
        initiator.require_auth();
        let (config, mut reserves) = load(&env)?;
        if amount <= 0 {
            return Err(Error::InvalidAmount);
        }
        let is_a = token == config.token_a;
        if !is_a && token != config.token_b {
            return Err(Error::UnknownToken);
        }
        let reserve = if is_a { reserves.a } else { reserves.b };
        if amount > reserve {
            return Err(Error::InsufficientLiquidity);
        }

        let fee_bps: u32 = env
            .storage()
            .instance()
            .get(&DataKey::FlashLoanFeeBps)
            .unwrap_or(9u32);
        let fee = mul_div(amount, i128::from(fee_bps), BPS)?;
        let token_client = token::Client::new(&env, &token);
        let balance_before = token_client.balance(&env.current_contract_address());

        // Lend tokens to receiver.
        push(&env, &token, &receiver, amount);

        // Invoke receiver callback: on_flash_loan(initiator, token, amount, fee)
        let mut args: Vec<soroban_sdk::Val> = Vec::new(&env);
        args.push_back(initiator.into_val(&env));
        args.push_back(token.clone().into_val(&env));
        args.push_back(amount.into_val(&env));
        args.push_back(fee.into_val(&env));
        env.invoke_contract::<()>(&receiver, &Symbol::new(&env, "on_flash_loan"), args);

        let balance_after = token_client.balance(&env.current_contract_address());
        let required = balance_before.checked_add(fee).ok_or(Error::Overflow)?;
        if balance_after < required {
            return Err(Error::FlashLoanNotRepaid);
        }

        // Account any returned fee into reserves (repayment principal + fee stays).
        let repaid_extra = balance_after - balance_before;
        if is_a {
            reserves.a = reserves.a.checked_add(repaid_extra).ok_or(Error::Overflow)?;
        } else {
            reserves.b = reserves.b.checked_add(repaid_extra).ok_or(Error::Overflow)?;
        }
        env.storage().instance().set(&DataKey::Reserves, &reserves);
        env.events()
            .publish((symbol_short!("flash"), token, initiator), (amount, fee));
        Ok(fee)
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
        // Update TWAP accumulator after every swap.
        update_twap(&env, &reserves);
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

    /// Returns the time-weighted average price (token_b per token_a, scaled by PRICE_SCALE)
    /// over the last `period_seconds`.
    pub fn get_twap(env: Env, period_seconds: u64) -> Result<i128, Error> {
        if period_seconds == 0 {
            return Err(Error::InvalidAmount);
        }
        let obs: soroban_sdk::Vec<TwapObservation> = env
            .storage()
            .persistent()
            .get(&DataKey::TwapObservations)
            .ok_or(Error::InvalidConfig)?;
        let latest = obs.last().ok_or(Error::InvalidConfig)?;
        let now = env.ledger().timestamp();
        let start = now.checked_sub(period_seconds).ok_or(Error::InvalidAmount)?;
        let at = |o: &TwapObservation, t: u64| {
            o.price_cumulative
                .wrapping_add(o.price.wrapping_mul(i128::from(t.saturating_sub(o.timestamp))))
        };
        let mut base: Option<TwapObservation> = None;
        for o in obs.iter() {
            if o.timestamp <= start {
                base = Some(o);
            }
        }
        let base = base.ok_or(Error::InvalidAmount)?;
        Ok(at(&latest, now).wrapping_sub(at(&base, start)) / i128::from(period_seconds))
    }

    /// Returns the latest TWAP accumulator observation.
    pub fn twap_observation(env: Env) -> Result<TwapObservation, Error> {
        let obs: soroban_sdk::Vec<TwapObservation> = env
            .storage()
            .persistent()
            .get(&DataKey::TwapObservations)
            .ok_or(Error::InvalidConfig)?;
        obs.last().ok_or(Error::InvalidConfig)
    }
}

fn update_twap(env: &Env, reserves: &Reserves) {
    if reserves.a <= 0 || reserves.b <= 0 {
        return;
    }
    let price = reserves
        .b
        .checked_mul(PRICE_SCALE)
        .unwrap_or(i128::MAX)
        / reserves.a;
    let mut obs: soroban_sdk::Vec<TwapObservation> = env
        .storage()
        .persistent()
        .get(&DataKey::TwapObservations)
        .unwrap_or_else(|| soroban_sdk::Vec::new(env));
    let now = env.ledger().timestamp();
    let ledger = env.ledger().sequence();
    if let Some(last) = obs.last() {
        let elapsed = i128::from(now.saturating_sub(last.timestamp));
        let next = TwapObservation {
            timestamp: now,
            price_cumulative: last.price_cumulative.wrapping_add(last.price.wrapping_mul(elapsed)),
            price,
            last_ledger: ledger,
        };
        if now == last.timestamp {
            obs.pop_back();
        } else if obs.len() >= MAX_TWAP_OBSERVATIONS {
            obs.pop_front();
        }
        obs.push_back(next);
    } else {
        obs.push_back(TwapObservation {
            timestamp: now,
            price_cumulative: 0,
            price,
            last_ledger: ledger,
        });
    }
    env.storage().persistent().set(&DataKey::TwapObservations, &obs);
    env.storage().persistent().extend_ttl(&DataKey::TwapObservations, TTL_THRESHOLD, TTL_EXTEND_TO);
}

#[cfg(test)]
mod test {
    use super::*;
    use soroban_sdk::testutils::{Address as _, Ledger};
    use soroban_sdk::{contract, contractimpl, Env};

    #[contract]
    struct GoodReceiver;
    #[contractimpl]
    impl GoodReceiver {
        pub fn on_flash_loan(env: Env, _initiator: Address, token: Address, amount: i128, fee: i128) {
            // Repay amount + fee back to the pool (caller).
            let pool = env.current_contract_address(); // not right
            // The pool is the invoker; we need to transfer back to it.
            // In this test setup, we mint/hold funds and pay back to caller context:
            // Actually the pool transferred tokens to this contract; we send back amount+fee.
            // We'll use the token client to transfer to the pool address passed via storage is overkill.
            // Instead, repay to the current invoker by using env.storage is not possible.
            // Simpler: the test will pre-fund this contract and it pays `amount+fee` to `pool` arg.
            let _ = (env, token, amount, fee, pool);
        }
    }

    // A receiver that repays loan + fee to the pool.
    #[contract]
    struct RepayReceiver;
    #[contracttype]
    enum RKey { Pool }
    #[contractimpl]
    impl RepayReceiver {
        pub fn set_pool(env: Env, pool: Address) { env.storage().instance().set(&RKey::Pool, &pool); }
        pub fn on_flash_loan(env: Env, _initiator: Address, token: Address, amount: i128, fee: i128) {
            let pool: Address = env.storage().instance().get(&RKey::Pool).unwrap();
            token::Client::new(&env, &token).transfer(&env.current_contract_address(), &pool, &(amount + fee));
        }
    }

    // A receiver that does NOT repay.
    #[contract]
    struct NoRepayReceiver;
    #[contractimpl]
    impl NoRepayReceiver {
        pub fn on_flash_loan(_env: Env, _initiator: Address, _token: Address, _amount: i128, _fee: i128) {
            // no-op
        }
    }

    fn setup() -> (Env, Address, PairPoolClient<'static>, token::Client<'static>, token::Client<'static>, Address) {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let token_a = env.register_stellar_asset_contract_v2(admin.clone());
        let token_b = env.register_stellar_asset_contract_v2(admin.clone());
        let token_a_addr = token_a.address();
        let token_b_addr = token_b.address();
        let pool_id = env.register(PairPool, (admin.clone(), token_a_addr.clone(), token_b_addr.clone(), 30u32));
        let client = PairPoolClient::new(&env, &pool_id);
        let ta = token::Client::new(&env, &token_a_addr);
        let tb = token::Client::new(&env, &token_b_addr);
        // seed liquidity
        let user = Address::generate(&env);
        token::StellarAssetClient::new(&env, &token_a_addr).mint(&user, &10_000);
        token::StellarAssetClient::new(&env, &token_b_addr).mint(&user, &10_000);
        client.add_liquidity(&user, &10_000, &10_000);
        (env, admin, client, ta, tb, user)
    }

    #[test]
    fn flash_loan_successful_repayment() {
        let (env, _admin, client, ta, _tb, _user) = setup();
        let pool = client.address.clone();
        let receiver_id = env.register(RepayReceiver, ());
        let receiver = RepayReceiverClient::new(&env, &receiver_id);
        receiver.set_pool(&pool);
        // fund receiver with fee (9 bps of 1000 = 0.9 -> 0 with integer; use 10000 to get fee)
        token::StellarAssetClient::new(&env, &ta.address).mint(&receiver_id, &100);

        let initiator = Address::generate(&env);
        let fee = client.flash_loan(&initiator, &ta.address, &1_000, &receiver_id);
        assert_eq!(fee, 0); // 1000 * 9 / 10000 = 0
        // pool should still hold reserves
        let r = client.reserves();
        assert_eq!(r.a, 10_000);
    }

    #[test]
    fn flash_loan_reverts_when_not_repaid() {
        let (env, _admin, client, ta, _tb, _user) = setup();
        let receiver_id = env.register(NoRepayReceiver, ());
        let initiator = Address::generate(&env);
        let res = client.try_flash_loan(&initiator, &ta.address, &1_000, &receiver_id);
        assert_eq!(res, Err(Ok(Error::FlashLoanNotRepaid)));
    }

    #[test]
    fn admin_can_set_flash_loan_fee() {
        let (env, _admin, client, _ta, _tb, _user) = setup();
        client.set_flash_loan_fee(&50);
        assert_eq!(client.flash_loan_fee_bps(), 50);
    }

    #[test]
    fn twap_accumulates_over_swaps() {
        let (env, _admin, client, ta, _tb, _user) = setup();
        // initial observation recorded at construction
        let obs0 = client.twap_observation();
        assert_eq!(obs0.price, 0);

        // advance time, do a swap to establish a price
        env.ledger().with_mut(|l| { l.timestamp = 100; l.sequence_number = 100; });
        let trader = Address::generate(&env);
        token::StellarAssetClient::new(&env, &ta.address).mint(&trader, &1_000);
        client.swap(&trader, &ta.address, &1_000, &1);
        let obs1 = client.twap_observation();
        assert!(obs1.price > 0);
        assert_eq!(obs1.last_ledger, 100);

        let price_after_first = obs1.price;

        // advance time and swap again to change price (more token_a in => token_b/token_a price falls)
        env.ledger().with_mut(|l| { l.timestamp = 200; l.sequence_number = 200; });
        token::StellarAssetClient::new(&env, &ta.address).mint(&trader, &500);
        client.swap(&trader, &ta.address, &500, &1);
        let obs2 = client.twap_observation();
        assert!(obs2.price < price_after_first);
        assert!(obs2.price_cumulative > 0);
        assert_eq!(obs2.last_ledger, 200);

        // TWAP over the last 100s should reflect the first observed price over that window.
        let twap = client.get_twap(&100);
        assert_eq!(twap, price_after_first);
    }
}
