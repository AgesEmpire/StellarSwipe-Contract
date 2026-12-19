#![no_std]
//! Linear bonding curve for initial token distribution with automatic
//! graduation into a constant-product AMM.
//!
//! Before graduation the spot price is `p(s) = base_price + slope * s`, where
//! `s` is the number of token units sold from the curve (both prices scaled by
//! `PRICE_SCALE`). Buying `n` units from supply `s` costs the area under the
//! curve:
//!
//! `cost(s, n) = (base_price * n + slope * n * (2s + n) / 2) / PRICE_SCALE`
//!
//! Buys round up and sells round down, so the quote reserve always covers the
//! tokens in circulation.
//!
//! Graduation happens automatically, inside the buy that pushes the quote
//! reserve to `graduation_target` (or sells out `curve_supply`). The collected
//! quote reserve is paired with the reserved `amm_supply` plus any unsold
//! curve tokens to seed a constant-product pool whose liquidity is locked in
//! this contract. From then on `buy`/`sell` are disabled and trading goes
//! through `swap`.

use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, symbol_short, token, Address, Env,
};

pub const PRICE_SCALE: i128 = 1_000_000_000;
const BPS: i128 = 10_000;
pub const MAX_FEE_BPS: u32 = 1_000;

/// Ledgers per day at about five seconds per ledger.
pub const DAY_IN_LEDGERS: u32 = 17_280;
/// All state lives in instance storage and is extended on every call.
pub const INSTANCE_TTL_EXTEND_TO: u32 = 30 * DAY_IN_LEDGERS;
pub const INSTANCE_TTL_THRESHOLD: u32 = INSTANCE_TTL_EXTEND_TO - DAY_IN_LEDGERS;

#[contracterror]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Error {
    InvalidConfig = 1,
    InvalidAmount = 2,
    NotFunded = 3,
    AlreadyFunded = 4,
    Graduated = 5,
    NotGraduated = 6,
    ExceedsSupply = 7,
    SlippageExceeded = 8,
    UnknownToken = 9,
    Overflow = 10,
    NotInitialized = 11,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Config {
    pub admin: Address,
    /// Token being launched.
    pub token: Address,
    /// Token used to pay (e.g. USDC or XLM).
    pub quote_token: Address,
    /// Price of the first unit, quote per token scaled by `PRICE_SCALE`.
    pub base_price: i128,
    /// Price increase per unit sold, scaled by `PRICE_SCALE`.
    pub slope: i128,
    /// Units sold along the curve.
    pub curve_supply: i128,
    /// Units reserved to seed the AMM at graduation.
    pub amm_supply: i128,
    /// Quote reserve at which the curve graduates.
    pub graduation_target: i128,
    /// Swap fee of the post-graduation AMM.
    pub amm_fee_bps: u32,
}

#[contracttype]
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct State {
    pub funded: bool,
    pub graduated: bool,
    /// Units sold from the curve (net of sells).
    pub sold: i128,
    /// Quote collected by the curve.
    pub quote_reserve: i128,
    /// AMM reserves, populated at graduation.
    pub amm_token: i128,
    pub amm_quote: i128,
}

#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    Config,
    State,
}

fn load(env: &Env) -> Result<(Config, State), Error> {
    let storage = env.storage().instance();
    let config = storage.get(&DataKey::Config).ok_or(Error::NotInitialized)?;
    let state = storage.get(&DataKey::State).ok_or(Error::NotInitialized)?;
    storage.extend_ttl(INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
    Ok((config, state))
}

fn save(env: &Env, state: &State) {
    env.storage().instance().set(&DataKey::State, state);
}

/// Area under the curve from `s` to `s + n`, scaled by `PRICE_SCALE`.
fn area(config: &Config, s: i128, n: i128) -> Result<i128, Error> {
    let span = s
        .checked_mul(2)
        .and_then(|x| x.checked_add(n))
        .and_then(|x| x.checked_mul(n))
        .ok_or(Error::Overflow)?;
    let linear = config.slope.checked_mul(span).ok_or(Error::Overflow)?;
    let flat = config.base_price.checked_mul(n).ok_or(Error::Overflow)?;
    // `linear` is divided by two; keep the half unit so rounding stays exact.
    flat.checked_mul(2)
        .and_then(|x| x.checked_add(linear))
        .ok_or(Error::Overflow)
}

/// Quote owed for buying `n` units at supply `s` (rounded up).
pub fn buy_cost(config: &Config, s: i128, n: i128) -> Result<i128, Error> {
    let doubled = area(config, s, n)?;
    let d = 2 * PRICE_SCALE;
    Ok((doubled + d - 1) / d)
}

/// Quote returned for selling `n` units at supply `s` (rounded down).
pub fn sell_proceeds(config: &Config, s: i128, n: i128) -> Result<i128, Error> {
    Ok(area(config, s - n, n)? / (2 * PRICE_SCALE))
}

fn cp_out(reserve_in: i128, reserve_out: i128, amount_in: i128, fee_bps: u32) -> Result<i128, Error> {
    let net = amount_in
        .checked_mul(BPS - i128::from(fee_bps))
        .ok_or(Error::Overflow)?
        / BPS;
    let num = reserve_out.checked_mul(net).ok_or(Error::Overflow)?;
    let den = reserve_in.checked_add(net).ok_or(Error::Overflow)?;
    Ok(num / den)
}

#[contract]
pub struct BondingCurve;

#[contractimpl]
impl BondingCurve {
    #[allow(clippy::too_many_arguments)]
    pub fn __constructor(
        env: Env,
        admin: Address,
        token: Address,
        quote_token: Address,
        base_price: i128,
        slope: i128,
        curve_supply: i128,
        amm_supply: i128,
        graduation_target: i128,
        amm_fee_bps: u32,
    ) -> Result<(), Error> {
        if token == quote_token
            || base_price <= 0
            || slope < 0
            || curve_supply <= 0
            || amm_supply <= 0
            || graduation_target <= 0
            || amm_fee_bps > MAX_FEE_BPS
        {
            return Err(Error::InvalidConfig);
        }
        let config = Config {
            admin,
            token,
            quote_token,
            base_price,
            slope,
            curve_supply,
            amm_supply,
            graduation_target,
            amm_fee_bps,
        };
        // The whole curve must be priceable without overflow.
        buy_cost(&config, 0, curve_supply).map_err(|_| Error::InvalidConfig)?;
        let storage = env.storage().instance();
        storage.set(&DataKey::Config, &config);
        storage.set(&DataKey::State, &State::default());
        storage.extend_ttl(INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        Ok(())
    }

    /// Admin: deposit `curve_supply + amm_supply` launch tokens, opening the curve.
    pub fn fund(env: Env) -> Result<(), Error> {
        let (config, mut state) = load(&env)?;
        config.admin.require_auth();
        if state.funded {
            return Err(Error::AlreadyFunded);
        }
        let total = config
            .curve_supply
            .checked_add(config.amm_supply)
            .ok_or(Error::Overflow)?;
        token::Client::new(&env, &config.token).transfer(
            &config.admin,
            &env.current_contract_address(),
            &total,
        );
        state.funded = true;
        save(&env, &state);
        Ok(())
    }

    /// Buy exactly `amount` tokens from the curve, paying at most `max_cost`
    /// quote. Returns the quote paid. Triggers graduation when the target is
    /// reached.
    pub fn buy(env: Env, buyer: Address, amount: i128, max_cost: i128) -> Result<i128, Error> {
        buyer.require_auth();
        let (config, mut state) = load(&env)?;
        Self::check_curve_open(&state)?;
        if amount <= 0 {
            return Err(Error::InvalidAmount);
        }
        let new_sold = state.sold.checked_add(amount).ok_or(Error::Overflow)?;
        if new_sold > config.curve_supply {
            return Err(Error::ExceedsSupply);
        }
        let cost = buy_cost(&config, state.sold, amount)?;
        if cost > max_cost {
            return Err(Error::SlippageExceeded);
        }
        let this = env.current_contract_address();
        token::Client::new(&env, &config.quote_token).transfer(&buyer, &this, &cost);
        token::Client::new(&env, &config.token).transfer(&this, &buyer, &amount);
        state.sold = new_sold;
        state.quote_reserve = state.quote_reserve.checked_add(cost).ok_or(Error::Overflow)?;
        env.events()
            .publish((symbol_short!("buy"), buyer), (amount, cost));
        if state.quote_reserve >= config.graduation_target || state.sold == config.curve_supply {
            Self::graduate(&env, &config, &mut state);
        }
        save(&env, &state);
        Ok(cost)
    }

    /// Sell `amount` tokens back to the curve for at least `min_proceeds`.
    pub fn sell(env: Env, seller: Address, amount: i128, min_proceeds: i128) -> Result<i128, Error> {
        seller.require_auth();
        let (config, mut state) = load(&env)?;
        Self::check_curve_open(&state)?;
        if amount <= 0 || amount > state.sold {
            return Err(Error::InvalidAmount);
        }
        let proceeds = sell_proceeds(&config, state.sold, amount)?.min(state.quote_reserve);
        if proceeds < min_proceeds {
            return Err(Error::SlippageExceeded);
        }
        let this = env.current_contract_address();
        token::Client::new(&env, &config.token).transfer(&seller, &this, &amount);
        token::Client::new(&env, &config.quote_token).transfer(&this, &seller, &proceeds);
        state.sold -= amount;
        state.quote_reserve -= proceeds;
        save(&env, &state);
        env.events()
            .publish((symbol_short!("sell"), seller), (amount, proceeds));
        Ok(proceeds)
    }

    /// Post-graduation constant-product swap between the launch token and the
    /// quote token.
    pub fn swap(
        env: Env,
        user: Address,
        token_in: Address,
        amount_in: i128,
        min_out: i128,
    ) -> Result<i128, Error> {
        user.require_auth();
        let (config, mut state) = load(&env)?;
        if !state.graduated {
            return Err(Error::NotGraduated);
        }
        if amount_in <= 0 {
            return Err(Error::InvalidAmount);
        }
        let token_side = token_in == config.token;
        if !token_side && token_in != config.quote_token {
            return Err(Error::UnknownToken);
        }
        let (r_in, r_out, token_out) = if token_side {
            (state.amm_token, state.amm_quote, &config.quote_token)
        } else {
            (state.amm_quote, state.amm_token, &config.token)
        };
        let out = cp_out(r_in, r_out, amount_in, config.amm_fee_bps)?;
        if out <= 0 || out < min_out {
            return Err(Error::SlippageExceeded);
        }
        let this = env.current_contract_address();
        token::Client::new(&env, &token_in).transfer(&user, &this, &amount_in);
        token::Client::new(&env, token_out).transfer(&this, &user, &out);
        if token_side {
            state.amm_token += amount_in;
            state.amm_quote -= out;
        } else {
            state.amm_quote += amount_in;
            state.amm_token -= out;
        }
        save(&env, &state);
        Ok(out)
    }

    /// Quote for buying `amount` tokens from the curve right now.
    pub fn quote_buy(env: Env, amount: i128) -> Result<i128, Error> {
        let (config, state) = load(&env)?;
        if amount <= 0 || state.sold + amount > config.curve_supply {
            return Err(Error::InvalidAmount);
        }
        buy_cost(&config, state.sold, amount)
    }

    /// Quote for selling `amount` tokens to the curve right now.
    pub fn quote_sell(env: Env, amount: i128) -> Result<i128, Error> {
        let (config, state) = load(&env)?;
        if amount <= 0 || amount > state.sold {
            return Err(Error::InvalidAmount);
        }
        sell_proceeds(&config, state.sold, amount)
    }

    /// Current marginal price, quote per token scaled by `PRICE_SCALE`. After
    /// graduation this is the AMM spot price.
    pub fn current_price(env: Env) -> Result<i128, Error> {
        let (config, state) = load(&env)?;
        if state.graduated {
            return state
                .amm_quote
                .checked_mul(PRICE_SCALE)
                .map(|x| x / state.amm_token)
                .ok_or(Error::Overflow);
        }
        config
            .slope
            .checked_mul(state.sold)
            .and_then(|x| x.checked_add(config.base_price))
            .ok_or(Error::Overflow)
    }

    pub fn config(env: Env) -> Result<Config, Error> {
        Ok(load(&env)?.0)
    }

    pub fn state(env: Env) -> Result<State, Error> {
        Ok(load(&env)?.1)
    }
}

impl BondingCurve {
    fn check_curve_open(state: &State) -> Result<(), Error> {
        if !state.funded {
            return Err(Error::NotFunded);
        }
        if state.graduated {
            return Err(Error::Graduated);
        }
        Ok(())
    }

    fn graduate(env: &Env, config: &Config, state: &mut State) {
        state.graduated = true;
        state.amm_token = config.amm_supply + (config.curve_supply - state.sold);
        state.amm_quote = state.quote_reserve;
        state.quote_reserve = 0;
        env.events().publish(
            (symbol_short!("graduate"),),
            (state.amm_token, state.amm_quote),
        );
    }
}

#[cfg(test)]
mod test;
