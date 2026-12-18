#![no_std]
//! Concentrated liquidity pool with a time-weighted average price.
//!
//! A position provides liquidity only while the price is inside its tick range
//! `[lower_tick, upper_tick]`, where the price of token0 in token1 at a tick is
//! `1.0001^tick`. No swap fee is charged.

use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, token, Address, Env, Vec,
};

/// Fixed-point scale of square-root prices and prices.
pub const SCALE: i128 = 1_000_000_000_000;
/// sqrt(1.0001) scaled by `SCALE`.
const SQRT_BASE: i128 = 1_000_049_998_750;
pub const MAX_TICK: i32 = 100_000;
pub const MAX_LIQUIDITY: i128 = 1_000_000_000_000_000_000;
pub const MAX_POSITIONS: u32 = 50;
const MAX_OBSERVATIONS: u32 = 32;

#[contracterror]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Error {
    InvalidRange = 1,
    InvalidAmount = 2,
    TooManyPositions = 3,
    PositionNotFound = 4,
    InsufficientLiquidity = 5,
    SlippageExceeded = 6,
    WindowTooLong = 7,
    NotInitialized = 8,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PositionKey {
    pub owner: Address,
    pub lower_tick: i32,
    pub upper_tick: i32,
}

/// Price state from `timestamp` until the next observation.
#[contracttype]
#[derive(Clone)]
pub struct Observation {
    pub timestamp: u64,
    pub price_cumulative: i128,
    pub price: i128,
}

#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    Token0,
    Token1,
    SqrtPrice,
    Positions,
    Position(PositionKey),
    Observations,
}

/// sqrt(1.0001^tick) scaled by `SCALE`.
pub fn sqrt_price_at(tick: i32) -> i128 {
    let mut result = SCALE;
    let mut base = SQRT_BASE;
    let mut n = tick.unsigned_abs();
    while n > 0 {
        if n & 1 == 1 {
            result = result * base / SCALE;
        }
        n >>= 1;
        if n > 0 {
            base = base * base / SCALE;
        }
    }
    if tick < 0 {
        SCALE * SCALE / result
    } else {
        result
    }
}

fn amount0(liquidity: i128, low: i128, high: i128) -> i128 {
    liquidity * SCALE / low - liquidity * SCALE / high
}

fn amount1(liquidity: i128, low: i128, high: i128) -> i128 {
    liquidity * (high - low) / SCALE
}

fn get<T: soroban_sdk::TryFromVal<Env, soroban_sdk::Val>>(
    env: &Env,
    key: &DataKey,
) -> Result<T, Error> {
    env.storage()
        .instance()
        .get(key)
        .ok_or(Error::NotInitialized)
}

fn positions(env: &Env) -> Vec<PositionKey> {
    env.storage()
        .instance()
        .get(&DataKey::Positions)
        .unwrap_or_else(|| Vec::new(env))
}

fn liquidity_of(env: &Env, key: &PositionKey) -> i128 {
    env.storage()
        .persistent()
        .get(&DataKey::Position(key.clone()))
        .unwrap_or(0)
}

/// Liquidity in use when the price moves from `price` in the given direction.
fn active(env: &Env, price: i128, down: bool) -> i128 {
    let mut total: i128 = 0;
    for p in positions(env).iter() {
        let low = sqrt_price_at(p.lower_tick);
        let high = sqrt_price_at(p.upper_tick);
        let inside = if down {
            low < price && price <= high
        } else {
            low <= price && price < high
        };
        if inside {
            total += liquidity_of(env, &p);
        }
    }
    total
}

fn next_boundary(env: &Env, price: i128, down: bool) -> Option<i128> {
    let mut best: Option<i128> = None;
    for p in positions(env).iter() {
        for tick in [p.lower_tick, p.upper_tick] {
            let b = sqrt_price_at(tick);
            if down && b < price {
                best = Some(best.map_or(b, |x| x.max(b)));
            } else if !down && b > price {
                best = Some(best.map_or(b, |x| x.min(b)));
            }
        }
    }
    best
}

fn move_token(env: &Env, token: &Address, from: &Address, to: &Address, amount: i128) {
    if amount > 0 {
        token::Client::new(env, token).transfer(from, to, &amount);
    }
}

fn observe(env: &Env, sqrt_price: i128) -> Result<(), Error> {
    let mut list: Vec<Observation> = get(env, &DataKey::Observations)?;
    let last = list.last().ok_or(Error::NotInitialized)?;
    let now = env.ledger().timestamp();
    let elapsed = i128::from(now - last.timestamp);
    let next = Observation {
        timestamp: now,
        price_cumulative: last
            .price_cumulative
            .wrapping_add(last.price.wrapping_mul(elapsed)),
        price: sqrt_price * sqrt_price / SCALE,
    };
    if now == last.timestamp {
        list.pop_back();
    } else if list.len() >= MAX_OBSERVATIONS {
        list.pop_front();
    }
    list.push_back(next);
    env.storage().instance().set(&DataKey::Observations, &list);
    Ok(())
}

#[contract]
pub struct RangePool;

#[contractimpl]
impl RangePool {
    pub fn __constructor(
        env: Env,
        token0: Address,
        token1: Address,
        initial_tick: i32,
    ) -> Result<(), Error> {
        if token0 == token1 || initial_tick.unsigned_abs() > MAX_TICK as u32 {
            return Err(Error::InvalidRange);
        }
        let sqrt_price = sqrt_price_at(initial_tick);
        let storage = env.storage().instance();
        storage.set(&DataKey::Token0, &token0);
        storage.set(&DataKey::Token1, &token1);
        storage.set(&DataKey::SqrtPrice, &sqrt_price);
        let mut list = Vec::new(&env);
        list.push_back(Observation {
            timestamp: env.ledger().timestamp(),
            price_cumulative: 0,
            price: sqrt_price * sqrt_price / SCALE,
        });
        storage.set(&DataKey::Observations, &list);
        Ok(())
    }

    /// Add liquidity over a range. Returns the token amounts taken.
    pub fn mint_position(
        env: Env,
        owner: Address,
        lower_tick: i32,
        upper_tick: i32,
        liquidity: i128,
    ) -> Result<(i128, i128), Error> {
        owner.require_auth();
        if lower_tick >= upper_tick || lower_tick < -MAX_TICK || upper_tick > MAX_TICK {
            return Err(Error::InvalidRange);
        }
        if liquidity <= 0 || liquidity > MAX_LIQUIDITY {
            return Err(Error::InvalidAmount);
        }
        let price: i128 = get(&env, &DataKey::SqrtPrice)?;
        let low = sqrt_price_at(lower_tick);
        let high = sqrt_price_at(upper_tick);
        // Round up so the pool is never short.
        let (in0, in1) = if price <= low {
            (amount0(liquidity, low, high) + 1, 0)
        } else if price >= high {
            (0, amount1(liquidity, low, high) + 1)
        } else {
            (
                amount0(liquidity, price, high) + 1,
                amount1(liquidity, low, price) + 1,
            )
        };
        let key = PositionKey {
            owner: owner.clone(),
            lower_tick,
            upper_tick,
        };
        let held = liquidity_of(&env, &key);
        if held == 0 {
            let mut list = positions(&env);
            if list.len() >= MAX_POSITIONS {
                return Err(Error::TooManyPositions);
            }
            list.push_back(key.clone());
            env.storage().instance().set(&DataKey::Positions, &list);
        }
        if held + liquidity > MAX_LIQUIDITY {
            return Err(Error::InvalidAmount);
        }
        env.storage()
            .persistent()
            .set(&DataKey::Position(key), &(held + liquidity));
        let pool = env.current_contract_address();
        move_token(&env, &get(&env, &DataKey::Token0)?, &owner, &pool, in0);
        move_token(&env, &get(&env, &DataKey::Token1)?, &owner, &pool, in1);
        Ok((in0, in1))
    }

    /// Remove a whole position. Returns the token amounts paid out.
    pub fn burn_position(
        env: Env,
        owner: Address,
        lower_tick: i32,
        upper_tick: i32,
    ) -> Result<(i128, i128), Error> {
        owner.require_auth();
        let key = PositionKey {
            owner: owner.clone(),
            lower_tick,
            upper_tick,
        };
        let liquidity = liquidity_of(&env, &key);
        if liquidity == 0 {
            return Err(Error::PositionNotFound);
        }
        let price: i128 = get(&env, &DataKey::SqrtPrice)?;
        let low = sqrt_price_at(lower_tick);
        let high = sqrt_price_at(upper_tick);
        let clamped = price.clamp(low, high);
        let out0 = (amount0(liquidity, clamped, high) - 1).max(0);
        let out1 = (amount1(liquidity, low, clamped) - 1).max(0);
        let mut list = positions(&env);
        if let Some(i) = list.first_index_of(key.clone()) {
            list.remove(i);
        }
        env.storage().instance().set(&DataKey::Positions, &list);
        env.storage().persistent().remove(&DataKey::Position(key));
        let pool = env.current_contract_address();
        move_token(&env, &get(&env, &DataKey::Token0)?, &pool, &owner, out0);
        move_token(&env, &get(&env, &DataKey::Token1)?, &pool, &owner, out1);
        Ok((out0, out1))
    }

    /// Swap token0 for token1 (`zero_for_one`) or the reverse.
    pub fn swap(
        env: Env,
        user: Address,
        zero_for_one: bool,
        amount_in: i128,
        min_out: i128,
    ) -> Result<i128, Error> {
        user.require_auth();
        if amount_in <= 0 || amount_in > MAX_LIQUIDITY {
            return Err(Error::InvalidAmount);
        }
        let mut price: i128 = get(&env, &DataKey::SqrtPrice)?;
        let mut remaining = amount_in;
        let mut out: i128 = 0;
        while remaining > 0 {
            let target =
                next_boundary(&env, price, zero_for_one).ok_or(Error::InsufficientLiquidity)?;
            let l = active(&env, price, zero_for_one);
            if l == 0 {
                price = target;
                continue;
            }
            let needed = if zero_for_one {
                amount0(l, target, price) + 1
            } else {
                amount1(l, price, target) + 1
            };
            let next = if remaining >= needed {
                remaining -= needed;
                target
            } else {
                let next = if zero_for_one {
                    let x = l * SCALE / price + remaining;
                    (l * SCALE + x - 1) / x
                } else {
                    price + remaining * SCALE / l
                };
                remaining = 0;
                next
            };
            out += if zero_for_one {
                amount1(l, next, price)
            } else {
                (amount0(l, price, next) - 1).max(0)
            };
            price = next;
        }
        if out <= 0 || out < min_out {
            return Err(Error::SlippageExceeded);
        }
        env.storage().instance().set(&DataKey::SqrtPrice, &price);
        observe(&env, price)?;
        let token0: Address = get(&env, &DataKey::Token0)?;
        let token1: Address = get(&env, &DataKey::Token1)?;
        let (token_in, token_out) = if zero_for_one {
            (token0, token1)
        } else {
            (token1, token0)
        };
        let pool = env.current_contract_address();
        move_token(&env, &token_in, &user, &pool, amount_in);
        move_token(&env, &token_out, &pool, &user, out);
        Ok(out)
    }

    /// Current price of token0 in token1, scaled by `SCALE`.
    pub fn price(env: Env) -> Result<i128, Error> {
        let sqrt_price: i128 = get(&env, &DataKey::SqrtPrice)?;
        Ok(sqrt_price * sqrt_price / SCALE)
    }

    /// Liquidity in range at the current price.
    pub fn active_liquidity(env: Env) -> Result<i128, Error> {
        let price: i128 = get(&env, &DataKey::SqrtPrice)?;
        Ok(active(&env, price, false))
    }

    pub fn price_cumulative_last(env: Env) -> Result<i128, Error> {
        let list: Vec<Observation> = get(&env, &DataKey::Observations)?;
        Ok(list.last().ok_or(Error::NotInitialized)?.price_cumulative)
    }

    pub fn block_timestamp_last(env: Env) -> Result<u64, Error> {
        let list: Vec<Observation> = get(&env, &DataKey::Observations)?;
        Ok(list.last().ok_or(Error::NotInitialized)?.timestamp)
    }

    /// Average price over the last `window_seconds`, scaled by `SCALE`. Only
    /// the most recent observations are kept, which bounds the window.
    pub fn get_twap(env: Env, window_seconds: u64) -> Result<i128, Error> {
        if window_seconds == 0 {
            return Err(Error::InvalidAmount);
        }
        let list: Vec<Observation> = get(&env, &DataKey::Observations)?;
        let latest = list.last().ok_or(Error::NotInitialized)?;
        let now = env.ledger().timestamp();
        let start = now
            .checked_sub(window_seconds)
            .ok_or(Error::WindowTooLong)?;
        let at = |o: &Observation, t: u64| {
            o.price_cumulative
                .wrapping_add(o.price.wrapping_mul(i128::from(t - o.timestamp)))
        };
        let mut base: Option<Observation> = None;
        for o in list.iter() {
            if o.timestamp <= start {
                base = Some(o);
            }
        }
        let base = base.ok_or(Error::WindowTooLong)?;
        Ok(at(&latest, now).wrapping_sub(at(&base, start)) / i128::from(window_seconds))
    }

    /// Returns liquidity tracked for a specific LP range position.
    pub fn get_position(
        env: Env,
        owner: Address,
        lower_tick: i32,
        upper_tick: i32,
    ) -> i128 {
        liquidity_of(&env, &PositionKey { owner, lower_tick, upper_tick })
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use soroban_sdk::testutils::Address as _;
    use soroban_sdk::{token, Env};

    fn setup() -> (Env, RangePoolClient<'static>, Address, Address, Address) {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let t0 = env.register_stellar_asset_contract_v2(admin.clone()).address();
        let t1 = env.register_stellar_asset_contract_v2(admin.clone()).address();
        // ensure token0 < token1 ordering not required by constructor, but keep stable
        let (token0, token1) = (t0.clone(), t1.clone());
        let pool_id = env.register(RangePool, (token0.clone(), token1.clone(), 0i32));
        let client = RangePoolClient::new(&env, &pool_id);
        (env, client, token0, token1, admin)
    }

    #[test]
    fn concentrated_liquidity_active_only_in_range() {
        let (env, client, token0, token1, _admin) = setup();
        let lp = Address::generate(&env);
        token::StellarAssetClient::new(&env, &token0).mint(&lp, &1_000_000_000);
        token::StellarAssetClient::new(&env, &token1).mint(&lp, &1_000_000_000);

        // In-range position around tick 0.
        let (in0, in1) = client.mint_position(&lp, &-100, &100, &1_000_000);
        assert!(in0 > 0 && in1 > 0);
        assert_eq!(client.active_liquidity(), 1_000_000);
        assert_eq!(client.get_position(&lp, &-100, &100), 1_000_000);

        // Out-of-range position (above current price): only token0 required, not active.
        let lp2 = Address::generate(&env);
        token::StellarAssetClient::new(&env, &token0).mint(&lp2, &1_000_000_000);
        token::StellarAssetClient::new(&env, &token1).mint(&lp2, &1_000_000_000);
        let (o0, o1) = client.mint_position(&lp2, &1000, &2000, &500_000);
        assert!(o0 > 0);
        assert_eq!(o1, 0);
        // Active liquidity at current price should remain unchanged.
        assert_eq!(client.active_liquidity(), 1_000_000);
        assert_eq!(client.get_position(&lp2, &1000, &2000), 500_000);

        // Out-of-range position below current price: only token1 required, not active.
        let lp3 = Address::generate(&env);
        token::StellarAssetClient::new(&env, &token0).mint(&lp3, &1_000_000_000);
        token::StellarAssetClient::new(&env, &token1).mint(&lp3, &1_000_000_000);
        let (b0, b1) = client.mint_position(&lp3, &-2000, &-1000, &250_000);
        assert_eq!(b0, 0);
        assert!(b1 > 0);
        assert_eq!(client.active_liquidity(), 1_000_000);
        assert_eq!(client.get_position(&lp3, &-2000, &-1000), 250_000);
    }
}
