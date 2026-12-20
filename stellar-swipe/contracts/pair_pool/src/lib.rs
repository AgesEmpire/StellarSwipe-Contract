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

/// Configurable pool fee tiers.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum FeeTier {
    /// 0.05%
    FiveBps = 5,
    /// 0.30%
    ThirtyBps = 30,
    /// 1.00%
    OneHundredBps = 100,
}

impl FeeTier {
    pub const fn bps(self) -> u32 {
        self as u32
    }

    pub fn from_bps(bps: u32) -> Option<Self> {
        match bps {
            5 => Some(Self::FiveBps),
            30 => Some(Self::ThirtyBps),
            100 => Some(Self::OneHundredBps),
            _ => None,
        }
    }
}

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
    InvalidFee = 11,
    /// An amplification ramp is already in progress (issue #1572).
    RampInProgress = 12,
    /// The ramp ends sooner than `MIN_RAMP_LEDGERS` from now.
    RampTooShort = 13,
    /// The ramp changes A by more than `MAX_AMP_CHANGE`x, or A is out of range.
    InvalidAmp = 14,
    /// Amplification ramps only apply to StableSwap pools.
    NotStablePool = 15,
    /// A fee-on-transfer token delivered less than the exact input required
    /// (issue #1573).
    InsufficientInputReceived = 16,
    /// The token is on the admin-managed blacklist (issue #1568).
    TokenBlacklisted = 17,
    /// Storage is already at the current schema version (issue #1567).
    AlreadyMigrated = 18,
    /// No limit order exists for the given id (issue #1570).
    OrderNotFound = 19,
    /// The pool price has not reached the order's target price.
    PriceNotReached = 20,
    /// Only the order owner may cancel it.
    NotOrderOwner = 21,
    /// The requested token pair is not served by this pool.
    PoolNotFound = 22,
    /// The swap deadline has passed (issue #1656).
    DeadlineExpired = 23,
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
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Quote {
    pub output: i128,
    pub price_impact_bps: i128,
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
    Router(Address),
    FlashLoanFeeBps,
    TwapObservations,
    /// Rolling swap volume / fee statistics.
    PoolStats,
    /// Spot prices observed after the most recent swaps.
    RecentPrices,
    /// Whether adaptive slippage protection is enforced on `swap`.
    SlippageProtection,
    /// Set membership for blacklisted token contracts (issue #1568).
    Blacklist(Address),
    /// Swap fees held outside the reserves until `compound` (issue #1569).
    AccruedFees,
    /// Storage schema version (issue #1567).
    StorageVersion,
    /// Pre-v2 config layout, read and removed by `migrate` (issue #1567).
    LegacyConfig,
    /// Limit orders keyed by id (issue #1570).
    LimitOrder(u64),
    NextOrderId,
    /// Total token_in escrowed by open limit orders, per token.
    OrderEscrow(Address),
    AmpRamp,
    /// Protocol fee in basis points, deducted from swap output (issue #1673).
    ProtocolFeeBps,
    /// Treasury address receiving protocol fees (issue #1673).
    Treasury,
}

/// Maximum protocol fee, in basis points (1%).
pub const MAX_PROTOCOL_FEE_BPS: u32 = 100;

/// Largest allowed StableSwap amplification coefficient.
pub const MAX_AMP: u32 = 1_000_000;
/// Maximum multiplicative change of A within a single ramp.
pub const MAX_AMP_CHANGE: u32 = 10;
/// Minimum ramp duration (~1 day of ledgers).
pub const MIN_RAMP_LEDGERS: u32 = DAY_IN_LEDGERS;

/// Linear ramp of the StableSwap amplification coefficient (issue #1572).
///
/// A moves from `initial_a` at `initial_ledger` to `future_a` at
/// `future_ledger`, so an A change can never be applied in a single block and
/// sandwiched.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AmpRamp {
    pub initial_a: u32,
    pub future_a: u32,
    pub initial_ledger: u32,
    pub future_ledger: u32,
}

impl AmpRamp {
    /// Effective A at `ledger`, linearly interpolated.
    pub fn a_at(&self, ledger: u32) -> u32 {
        if ledger >= self.future_ledger || self.future_ledger <= self.initial_ledger {
            return self.future_a;
        }
        if ledger <= self.initial_ledger {
            return self.initial_a;
        }
        let elapsed = u64::from(ledger - self.initial_ledger);
        let duration = u64::from(self.future_ledger - self.initial_ledger);
        let a0 = u64::from(self.initial_a);
        let a1 = u64::from(self.future_a);
        let a = if a1 >= a0 {
            a0 + (a1 - a0) * elapsed / duration
        } else {
            a0 - (a0 - a1) * elapsed / duration
        };
        a as u32
    }
}

/// Effective amplification coefficient for the current ledger.
fn current_amp(env: &Env, config: &Config) -> u32 {
    match env
        .storage()
        .instance()
        .get::<_, AmpRamp>(&DataKey::AmpRamp)
    {
        Some(ramp) => ramp.a_at(env.ledger().sequence()),
        None => config.amp,
    }
}

/// Structured diagnostic events for off-chain debugging (issue #1574).
///
/// Topic convention: every diagnostic is published as `("diag", <kind>)`.
/// The fixed first topic lets indexers subscribe to all diagnostics with one
/// filter without colliding with business events (`flash`, `sync`, ...);
/// `<kind>` is a lowercase `symbol_short!` naming the execution point.
/// Data is always a tuple so fields can be appended without breaking
/// decoders.
///
/// | kind       | data                                                         |
/// |------------|--------------------------------------------------------------|
/// | `swap`     | `(token_in, token_out, amount_in, received_in, amount_out)`  |
/// | `deposit`  | `(user, received_a, received_b, shares)`                     |
/// | `withdraw` | `(user, shares, out_a, out_b)`                               |
/// | `reserves` | `(reserve_a, reserve_b, total_shares)` after every update    |
/// | `fee`      | `(amount_in, fee_bps, fee)`                                  |
/// | `auth`     | `(caller, granted)` for allowlist / admin checks             |
/// | `error`    | `(op, error_code)` where `op` is the failing entry point     |
///
/// `error` events are published right before an entry point returns `Err`.
/// The failed invocation's events are rolled back from the ledger, but the
/// host keeps them in the diagnostic event stream (flagged as failed), which
/// is what transaction tracing and simulation tooling display.
pub mod diag {
    use super::{Error, Reserves};
    use soroban_sdk::{symbol_short, Address, Env, Symbol};

    pub const TOPIC: Symbol = symbol_short!("diag");
    pub const SWAP: Symbol = symbol_short!("swap");
    pub const DEPOSIT: Symbol = symbol_short!("deposit");
    pub const WITHDRAW: Symbol = symbol_short!("withdraw");
    pub const RESERVES: Symbol = symbol_short!("reserves");
    pub const FEE: Symbol = symbol_short!("fee");
    pub const AUTH: Symbol = symbol_short!("auth");
    pub const ERROR: Symbol = symbol_short!("error");

    pub fn swap(
        env: &Env,
        token_in: &Address,
        token_out: &Address,
        amount_in: i128,
        received_in: i128,
        amount_out: i128,
    ) {
        env.events().publish(
            (TOPIC, SWAP),
            (token_in.clone(), token_out.clone(), amount_in, received_in, amount_out),
        );
    }

    pub fn deposit(env: &Env, user: &Address, received_a: i128, received_b: i128, shares: i128) {
        env.events()
            .publish((TOPIC, DEPOSIT), (user.clone(), received_a, received_b, shares));
    }

    pub fn withdraw(env: &Env, user: &Address, shares: i128, out_a: i128, out_b: i128) {
        env.events()
            .publish((TOPIC, WITHDRAW), (user.clone(), shares, out_a, out_b));
    }

    pub fn reserves(env: &Env, reserves: &Reserves) {
        env.events().publish(
            (TOPIC, RESERVES),
            (reserves.a, reserves.b, reserves.total_shares),
        );
    }

    pub fn fee(env: &Env, amount_in: i128, fee_bps: u32, fee: i128) {
        env.events().publish((TOPIC, FEE), (amount_in, fee_bps, fee));
    }

    pub fn auth(env: &Env, caller: &Address, granted: bool) {
        env.events().publish((TOPIC, AUTH), (caller.clone(), granted));
    }

    /// Publish an `error` diagnostic and hand the error back for `return Err(..)`.
    pub fn fail(env: &Env, op: Symbol, err: Error) -> Error {
        env.events().publish((TOPIC, ERROR), (op, err as u32));
        err
    }
}

/// Current storage schema version written by the constructor and `migrate`.
pub const STORAGE_VERSION: u32 = 2;

/// Config layout used by storage schema v1 (before stable pools existed).
#[contracttype]
#[derive(Clone)]
pub struct LegacyConfigV1 {
    pub admin: Address,
    pub token_a: Address,
    pub token_b: Address,
    pub fee_bps: u32,
    pub tolerance_bps: u32,
}

/// Swap fees accrued per pool token, not yet reinvested into reserves.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AccruedFees {
    pub a: i128,
    pub b: i128,
}

/// A resting limit order. `target_price` is the minimum amount of `token_out`
/// per unit of `token_in`, scaled by `PRICE_SCALE`.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LimitOrder {
    pub id: u64,
    pub owner: Address,
    pub token_in: Address,
    pub token_out: Address,
    pub amount_in: i128,
    pub target_price: i128,
}

/// Cumulative and windowed pool statistics, per token.
///
/// `volume_*`/`fees_*` cover the current window that started at
/// `window_start_ledger` and lasts [`STATS_WINDOW_LEDGERS`]; the `total_*`
/// fields are never reset.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PoolStats {
    pub window_start_ledger: u32,
    pub volume_a: i128,
    pub volume_b: i128,
    pub fees_a: i128,
    pub fees_b: i128,
    pub total_volume_a: i128,
    pub total_volume_b: i128,
    pub total_fees_a: i128,
    pub total_fees_b: i128,
}

/// Result of [`PairPool::swap_with_partial_fill`].
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PartialFill {
    /// Input actually swapped (pulled from the user).
    pub amount_in: i128,
    /// Output sent to the user.
    pub amount_out: i128,
    /// Input left unswapped (never pulled from the user).
    pub amount_refunded: i128,
}

/// Length of a statistics window: about 24h of ledgers.
pub const STATS_WINDOW_LEDGERS: u32 = DAY_IN_LEDGERS;
/// Number of post-swap prices kept for the volatility estimate.
pub const PRICE_HISTORY_LEN: u32 = 10;
/// Slippage tolerance suggested for a pool with no observed volatility.
pub const BASE_SLIPPAGE_BPS: u32 = 50;
/// Upper bound on the suggested slippage tolerance.
pub const MAX_SLIPPAGE_BPS: u32 = 1_000;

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

const PRECISION: i128 = 1_000_000_000_000; // 1e12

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

/// Transfer `amount` of `token` from `from` into the pool and return the
/// amount actually received (issue #1573).
///
/// Fee-on-transfer (deflationary) tokens deliver less than `amount`, so the
/// pool measures its own balance before and after the transfer and every
/// caller credits reserves / prices swaps with the measured amount instead of
/// trusting the input parameter.
fn pull(env: &Env, token: &Address, from: &Address, amount: i128) -> Result<i128, Error> {
    let client = token::Client::new(env, token);
    let this = env.current_contract_address();
    let before = client.balance(&this);
    client.transfer(from, &this, &amount);
    let received = client
        .balance(&this)
        .checked_sub(before)
        .ok_or(Error::Overflow)?;
    if received <= 0 {
        return Err(Error::InsufficientInputReceived);
    }
    Ok(received)
}

fn push(env: &Env, token: &Address, to: &Address, amount: i128) {
    token::Client::new(env, token).transfer(&env.current_contract_address(), to, &amount);
}

fn is_token_blacklisted(env: &Env, token: &Address) -> bool {
    env.storage()
        .persistent()
        .get(&DataKey::Blacklist(token.clone()))
        .unwrap_or(false)
}

fn ensure_not_blacklisted(env: &Env, token: &Address) -> Result<(), Error> {
    if is_token_blacklisted(env, token) {
        return Err(Error::TokenBlacklisted);
    }
    Ok(())
}

fn ensure_pool_tokens_allowed(env: &Env, config: &Config) -> Result<(), Error> {
    ensure_not_blacklisted(env, &config.token_a)?;
    ensure_not_blacklisted(env, &config.token_b)
}

fn get_accrued_fees(env: &Env) -> AccruedFees {
    env.storage()
        .instance()
        .get(&DataKey::AccruedFees)
        .unwrap_or(AccruedFees { a: 0, b: 0 })
}

fn order_escrow(env: &Env, token: &Address) -> i128 {
    env.storage()
        .persistent()
        .get(&DataKey::OrderEscrow(token.clone()))
        .unwrap_or(0)
}

fn set_order_escrow(env: &Env, token: &Address, amount: i128) {
    let key = DataKey::OrderEscrow(token.clone());
    let storage = env.storage().persistent();
    storage.set(&key, &amount);
    storage.extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
}

/// Tokens held by the contract that belong neither to the reserves nor to
/// surplus: accrued swap fees and limit-order escrow.
fn locked_outside_reserves(env: &Env, config: &Config, token: &Address) -> i128 {
    let fees = get_accrued_fees(env);
    let fee = if *token == config.token_a {
        fees.a
    } else if *token == config.token_b {
        fees.b
    } else {
        0
    };
    fee + order_escrow(env, token)
}

/// Fee portion of a swap input at `fee_bps`.
fn swap_fee(amount_in: i128, fee_bps: u32) -> Result<i128, Error> {
    let net = mul_div(amount_in, BPS - i128::from(fee_bps), BPS)?;
    amount_in.checked_sub(net).ok_or(Error::Overflow)
}

/// Output for `amount_in` of token a (`a_in`) or token b using the pool curve.
fn pool_out(config: &Config, reserves: &Reserves, a_in: bool, amount_in: i128) -> Result<i128, Error> {
    let (reserve_in, reserve_out) = if a_in {
        (reserves.a, reserves.b)
    } else {
        (reserves.b, reserves.a)
    };
    if reserve_in <= 0 || reserve_out <= 0 {
        return Err(Error::InsufficientLiquidity);
    }
    match config.pool_type {
        PoolType::Stable => stable_out(reserve_in, reserve_out, amount_in, config.amp, config.fee_bps),
        PoolType::ConstantProduct => cp_out(reserve_in, reserve_out, amount_in, config.fee_bps),
    }
}

/// Book a swap: the input net of fee joins the reserves, the fee is set aside
/// in `AccruedFees` for `compound`, and `out` leaves the output reserve.
fn settle_swap(
    env: &Env,
    config: &Config,
    reserves: &mut Reserves,
    a_in: bool,
    amount_in: i128,
    out: i128,
) -> Result<(), Error> {
    let fee = swap_fee(amount_in, config.fee_bps)?;
    let net = amount_in - fee;
    let mut fees = get_accrued_fees(env);
    if a_in {
        reserves.a = reserves.a.checked_add(net).ok_or(Error::Overflow)?;
        reserves.b = reserves.b.checked_sub(out).ok_or(Error::Overflow)?;
        fees.a = fees.a.checked_add(fee).ok_or(Error::Overflow)?;
    } else {
        reserves.b = reserves.b.checked_add(net).ok_or(Error::Overflow)?;
        reserves.a = reserves.a.checked_sub(out).ok_or(Error::Overflow)?;
        fees.b = fees.b.checked_add(fee).ok_or(Error::Overflow)?;
    }
    let storage = env.storage().instance();
    storage.set(&DataKey::Reserves, &*reserves);
    storage.set(&DataKey::AccruedFees, &fees);
    Ok(())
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

fn compute_out(config: &Config, reserve_in: i128, reserve_out: i128, amount_in: i128) -> Result<i128, Error> {
    match config.pool_type {
        PoolType::Stable => stable_out(reserve_in, reserve_out, amount_in, config.amp, config.fee_bps),
        PoolType::ConstantProduct => cp_out(reserve_in, reserve_out, amount_in, config.fee_bps),
    }
}

/// Fee charged on `amount_in`.
fn fee_of(config: &Config, amount_in: i128) -> Result<i128, Error> {
    Ok(amount_in - mul_div(amount_in, BPS - i128::from(config.fee_bps), BPS)?)
}

/// Protocol fee in basis points, zero when unset.
fn protocol_fee_bps(env: &Env) -> u32 {
    env.storage()
        .instance()
        .get(&DataKey::ProtocolFeeBps)
        .unwrap_or(0u32)
}

/// Treasury address receiving protocol fees, if configured.
fn treasury(env: &Env) -> Option<Address> {
    env.storage().instance().get(&DataKey::Treasury)
}

/// Protocol fee deducted from a swap's output before the LP fee calculation.
fn protocol_fee_of(env: &Env, out: i128) -> Result<i128, Error> {
    let bps = protocol_fee_bps(env);
    if bps == 0 {
        return Ok(0);
    }
    mul_div(out, i128::from(bps), BPS)
}

/// Slippage of `out` against the pre-trade spot price, in bps, with the pool
/// fee excluded so only the curve's price movement is measured.
fn curve_impact_bps(
    config: &Config,
    reserve_in: i128,
    reserve_out: i128,
    amount_in: i128,
    out: i128,
) -> Result<i128, Error> {
    let net = amount_in - fee_of(config, amount_in)?;
    let ideal = mul_div(net, reserve_out, reserve_in)?;
    if ideal <= 0 {
        return Ok(0);
    }
    Ok(mul_div((ideal - out).max(0), BPS, ideal)?)
}

/// Spot price of token_a in token_b, scaled by `PRICE_SCALE`.
fn spot_price(reserves: &Reserves) -> Option<i128> {
    if reserves.a <= 0 || reserves.b <= 0 {
        return None;
    }
    mul_div(reserves.b, PRICE_SCALE, reserves.a).ok()
}

fn slippage_protection_enabled(env: &Env) -> bool {
    env.storage()
        .instance()
        .get(&DataKey::SlippageProtection)
        .unwrap_or(false)
}

fn recent_prices(env: &Env) -> Vec<i128> {
    env.storage()
        .persistent()
        .get(&DataKey::RecentPrices)
        .unwrap_or_else(|| Vec::new(env))
}

fn push_price(prices: &mut Vec<i128>, price: i128) {
    if prices.len() >= PRICE_HISTORY_LEN {
        prices.pop_front();
    }
    prices.push_back(price);
}

/// `BASE_SLIPPAGE_BPS` plus twice the mean absolute swap-to-swap price move,
/// capped at `MAX_SLIPPAGE_BPS`.
fn suggested_slippage_bps(env: &Env) -> u32 {
    let prices = recent_prices(env);
    if prices.len() < 2 {
        return BASE_SLIPPAGE_BPS;
    }
    let mut sum: i128 = 0;
    let mut prev = prices.get(0).unwrap();
    for price in prices.iter().skip(1) {
        if prev > 0 {
            let change = mul_div((price - prev).abs(), BPS, prev).unwrap_or(BPS);
            sum = sum.saturating_add(change);
        }
        prev = price;
    }
    let mean = sum / i128::from(prices.len() - 1);
    let suggested = i128::from(BASE_SLIPPAGE_BPS).saturating_add(mean.saturating_mul(2));
    suggested.min(i128::from(MAX_SLIPPAGE_BPS)) as u32
}

fn empty_stats(window_start_ledger: u32) -> PoolStats {
    PoolStats {
        window_start_ledger,
        volume_a: 0,
        volume_b: 0,
        fees_a: 0,
        fees_b: 0,
        total_volume_a: 0,
        total_volume_b: 0,
        total_fees_a: 0,
        total_fees_b: 0,
    }
}

/// Stored stats, with the window counters rolled over if it has expired.
fn current_stats(env: &Env) -> PoolStats {
    let now = env.ledger().sequence();
    let mut stats: PoolStats = env
        .storage()
        .persistent()
        .get(&DataKey::PoolStats)
        .unwrap_or_else(|| empty_stats(now));
    if now.saturating_sub(stats.window_start_ledger) >= STATS_WINDOW_LEDGERS {
        stats.window_start_ledger = now;
        stats.volume_a = 0;
        stats.volume_b = 0;
        stats.fees_a = 0;
        stats.fees_b = 0;
    }
    stats
}

fn record_stats(env: &Env, a_in: bool, amount_in: i128, fee: i128) -> Result<(), Error> {
    let mut stats = current_stats(env);
    let add = |x: i128, y: i128| x.checked_add(y).ok_or(Error::Overflow);
    if a_in {
        stats.volume_a = add(stats.volume_a, amount_in)?;
        stats.fees_a = add(stats.fees_a, fee)?;
        stats.total_volume_a = add(stats.total_volume_a, amount_in)?;
        stats.total_fees_a = add(stats.total_fees_a, fee)?;
    } else {
        stats.volume_b = add(stats.volume_b, amount_in)?;
        stats.fees_b = add(stats.fees_b, fee)?;
        stats.total_volume_b = add(stats.total_volume_b, amount_in)?;
        stats.total_fees_b = add(stats.total_fees_b, fee)?;
    }
    let storage = env.storage().persistent();
    storage.set(&DataKey::PoolStats, &stats);
    storage.extend_ttl(&DataKey::PoolStats, TTL_THRESHOLD, TTL_EXTEND_TO);
    Ok(())
}

/// Moves tokens, updates reserves and records TWAP, stats and price history.
#[allow(clippy::too_many_arguments)]
fn settle_swap(
    env: &Env,
    user: &Address,
    config: &Config,
    reserves: &mut Reserves,
    a_in: bool,
    token_in: &Address,
    token_out: &Address,
    amount_in: i128,
    out: i128,
) -> Result<(), Error> {
    let mut prices = recent_prices(env);
    if prices.is_empty() {
        if let Some(price) = spot_price(reserves) {
            push_price(&mut prices, price);
        }
    }
    // Protocol fee is taken from the swap output before the LP fee
    // calculation; when it is zero no transfer to the treasury occurs.
    let protocol_fee = protocol_fee_of(env, out)?;
    let out = out.checked_sub(protocol_fee).ok_or(Error::Overflow)?;
    if protocol_fee > 0 {
        if let Some(treasury) = treasury(env) {
            push(env, token_out, &treasury, protocol_fee);
        }
    }
    pull(env, token_in, user, amount_in);
    push(env, token_out, user, out);
    let (reserve_in, reserve_out) = if a_in {
        (reserves.a, reserves.b)
    } else {
        (reserves.b, reserves.a)
    };
    let new_in = reserve_in.checked_add(amount_in).ok_or(Error::Overflow)?;
    let new_out = reserve_out.checked_sub(out).ok_or(Error::Overflow)?;
    if a_in {
        reserves.a = new_in;
        reserves.b = new_out;
    } else {
        reserves.b = new_in;
        reserves.a = new_out;
    }
    env.storage().instance().set(&DataKey::Reserves, &*reserves);
    update_twap(env, reserves);
    record_stats(env, a_in, amount_in, fee_of(config, amount_in)?)?;
    if let Some(price) = spot_price(reserves) {
        push_price(&mut prices, price);
    }
    let storage = env.storage().persistent();
    storage.set(&DataKey::RecentPrices, &prices);
    storage.extend_ttl(&DataKey::RecentPrices, TTL_THRESHOLD, TTL_EXTEND_TO);
    Ok(())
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
        // Default flash loan fee: 0.09% (9 bps)
        storage.set(&DataKey::FlashLoanFeeBps, &9u32);
        storage.set(&DataKey::AccruedFees, &AccruedFees { a: 0, b: 0 });
        storage.set(&DataKey::StorageVersion, &STORAGE_VERSION);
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

    /// Admin: configure pool as StableSwap with amplification coefficient A.
    pub fn set_stable(env: Env, amp: u32) -> Result<(), Error> {
        let (mut config, _) = load(&env)?;
        config.admin.require_auth();
        if amp == 0 || amp > MAX_AMP {
            return Err(Error::InvalidConfig);
        }
        config.pool_type = PoolType::Stable;
        config.amp = amp;
        env.storage().instance().set(&DataKey::Config, &config);
        env.storage().instance().remove(&DataKey::AmpRamp);
        Ok(())
    }

    /// Admin: start a gradual ramp of the amplification coefficient from its
    /// current value to `new_a`, reaching it at `end_ledger` (issue #1572).
    ///
    /// The ramp must last at least `MIN_RAMP_LEDGERS` and may change A by at
    /// most `MAX_AMP_CHANGE`x in either direction.
    pub fn ramp_a(env: Env, new_a: u32, end_ledger: u32) -> Result<AmpRamp, Error> {
        let (mut config, _) = load(&env)?;
        config.admin.require_auth();
        if config.pool_type != PoolType::Stable {
            return Err(Error::NotStablePool);
        }
        let now = env.ledger().sequence();
        if let Some(ramp) = env.storage().instance().get::<_, AmpRamp>(&DataKey::AmpRamp) {
            if now < ramp.future_ledger {
                return Err(Error::RampInProgress);
            }
        }
        if end_ledger < now.saturating_add(MIN_RAMP_LEDGERS) {
            return Err(Error::RampTooShort);
        }
        if new_a == 0 || new_a > MAX_AMP {
            return Err(Error::InvalidAmp);
        }
        let current = current_amp(&env, &config);
        let (lo, hi) = if new_a > current { (current, new_a) } else { (new_a, current) };
        if u64::from(hi) > u64::from(lo) * u64::from(MAX_AMP_CHANGE) {
            return Err(Error::InvalidAmp);
        }
        let ramp = AmpRamp {
            initial_a: current,
            future_a: new_a,
            initial_ledger: now,
            future_ledger: end_ledger,
        };
        // Keep the stored A at the ramp's starting value; `current_amp`
        // interpolates from the ramp while it exists.
        config.amp = current;
        env.storage().instance().set(&DataKey::Config, &config);
        env.storage().instance().set(&DataKey::AmpRamp, &ramp);
        env.events().publish(
            (symbol_short!("amp_ramp"),),
            (current, new_a, now, end_ledger),
        );
        Ok(ramp)
    }

    /// Admin: stop an in-progress ramp, freezing A at its current
    /// interpolated value. Returns that value.
    pub fn stop_ramp_a(env: Env) -> Result<u32, Error> {
        let (mut config, _) = load(&env)?;
        config.admin.require_auth();
        let current = current_amp(&env, &config);
        config.amp = current;
        env.storage().instance().set(&DataKey::Config, &config);
        env.storage().instance().remove(&DataKey::AmpRamp);
        env.events().publish(
            (symbol_short!("amp_stop"),),
            (current, env.ledger().sequence()),
        );
        Ok(current)
    }

    /// Effective amplification coefficient at the current ledger,
    /// interpolated while a ramp is in progress.
    pub fn get_current_a(env: Env) -> Result<u32, Error> {
        let (config, _) = load(&env)?;
        Ok(current_amp(&env, &config))
    }

    /// Active (or last completed) amplification ramp, if any.
    pub fn amp_ramp(env: Env) -> Result<Option<AmpRamp>, Error> {
        load(&env)?;
        Ok(env.storage().instance().get(&DataKey::AmpRamp))
    }

    /// Admin: set the protocol fee (capped at [`MAX_PROTOCOL_FEE_BPS`]) and the
    /// treasury address that receives it (issue #1673).
    pub fn set_protocol_fee(env: Env, bps: u32, treasury: Address) -> Result<(), Error> {
        let (config, _) = load(&env)?;
        config.admin.require_auth();
        if bps > MAX_PROTOCOL_FEE_BPS {
            return Err(Error::InvalidFee);
        }
        let storage = env.storage().instance();
        storage.set(&DataKey::ProtocolFeeBps, &bps);
        storage.set(&DataKey::Treasury, &treasury);
        Ok(())
    }

    /// Current protocol fee in basis points and treasury address.
    pub fn get_protocol_fee(env: Env) -> Result<(u32, Option<Address>), Error> {
        load(&env)?;
        Ok((protocol_fee_bps(&env), treasury(&env)))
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
        ensure_not_blacklisted(&env, &token)?;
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
        ensure_pool_tokens_allowed(&env, &config)?;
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
            return Err(diag::fail(&env, diag::DEPOSIT, Error::InvalidAmount));
        }
        // Credit and mint from the amounts actually received: for
        // fee-on-transfer tokens these are below `used_a` / `used_b`.
        let received_a = pull(&env, &config.token_a, &user, used_a)?;
        let received_b = pull(&env, &config.token_b, &user, used_b)?;
        let shares = if received_a == used_a && received_b == used_b {
            shares
        } else if reserves.total_shares == 0 {
            isqrt(received_a.checked_mul(received_b).ok_or(Error::Overflow)?)
        } else {
            mul_div(received_a, reserves.total_shares, reserves.a)?.min(mul_div(
                received_b,
                reserves.total_shares,
                reserves.b,
            )?)
        };
        if shares <= 0 {
            return Err(diag::fail(&env, diag::DEPOSIT, Error::InvalidAmount));
        }
        let (used_a, used_b) = (received_a, received_b);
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
        diag::deposit(&env, &user, used_a, used_b, shares);
        diag::reserves(&env, &reserves);
        Ok((used_a, used_b, shares))
    }

    pub fn remove_liquidity(env: Env, user: Address, shares: i128) -> Result<(i128, i128), Error> {
        user.require_auth();
        let (config, mut reserves) = load(&env)?;
        let held = shares_of(&env, &user);
        if shares <= 0 || shares > held {
            return Err(diag::fail(&env, diag::WITHDRAW, Error::InsufficientShares));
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
        diag::withdraw(&env, &user, shares, out_a, out_b);
        diag::reserves(&env, &reserves);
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
            PoolType::Stable => stable_out(
                reserve_in,
                reserve_out,
                amount_in,
                current_amp(&env, &config),
                config.fee_bps,
            )?,
            PoolType::ConstantProduct => cp_out(reserve_in, reserve_out, amount_in, config.fee_bps)?,
        };
        if out <= 0 {
            return Err(Error::InsufficientLiquidity);
        }
        Ok(out)
    }

    /// Swap `amount_in` of `token_in` for the other pool token.
    ///
    /// `min_out` is the slippage tolerance: the minimum acceptable output
    /// amount. If the computed output falls below `min_out` the swap reverts
    /// with `Error::SlippageExceeded`, protecting the caller from front-running
    /// and price movement between quote and execution.
    pub fn swap(
        env: Env,
        user: Address,
        token_in: Address,
        amount_in: i128,
        min_out: i128,
    ) -> Result<i128, Error> {
        user.require_auth();
        let op = diag::SWAP;
        let (config, mut reserves) = load(&env)?;
        let a_in = token_in == config.token_a;
        if !a_in && token_in != config.token_b {
            return Err(diag::fail(&env, op, Error::UnknownToken));
        }
        if amount_in <= 0 {
            return Err(diag::fail(&env, op, Error::InvalidAmount));
        }
        ensure_pool_tokens_allowed(&env, &config)?;
        let token_out = if a_in {
            config.token_b.clone()
        } else {
            (reserves.b, reserves.a, config.token_a.clone())
        };
        if reserve_in <= 0 || reserve_out <= 0 {
            return Err(Error::InsufficientLiquidity);
        }
        let out = compute_out(&config, reserve_in, reserve_out, amount_in)?;
        if out <= 0 || out < min_out {
            return Err(Error::SlippageExceeded);
        }
        // Adaptive slippage protection (#1564): when enabled, the swap's
        // curve slippage may not exceed the volatility-derived tolerance.
        if slippage_protection_enabled(&env) {
            let impact = curve_impact_bps(&config, reserve_in, reserve_out, amount_in, out)?;
            if impact > i128::from(suggested_slippage_bps(&env)) {
                return Err(Error::SlippageExceeded);
            }
        }
        settle_swap(&env, &user, &config, &mut reserves, a_in, &token_in, &token_out, amount_in, out)?;
        Ok(out)
    }

    /// Swap up to `amount_in`, filling only as much as keeps the curve price
    /// impact (fee excluded) at or below `max_price_impact_bps` (#1566).
    ///
    /// Only the filled input is pulled from `user`; the remainder is reported
    /// as `amount_refunded` instead of reverting the whole swap.
    ///
    /// `min_out` is the slippage tolerance: the minimum acceptable output
    /// amount. If the filled output falls below `min_out` the swap reverts
    /// with `Error::SlippageExceeded`.
    pub fn swap_with_partial_fill(
        env: Env,
        user: Address,
        token_in: Address,
        amount_in: i128,
        min_out: i128,
        max_price_impact_bps: u32,
    ) -> Result<PartialFill, Error> {
        user.require_auth();
        let (config, mut reserves) = load(&env)?;
        let a_in = token_in == config.token_a;
        if !a_in && token_in != config.token_b {
            return Err(Error::UnknownToken);
        }
        if amount_in <= 0 || max_price_impact_bps == 0 || i128::from(max_price_impact_bps) > BPS {
            return Err(Error::InvalidAmount);
        }
        let (reserve_in, reserve_out, token_out) = if a_in {
            (reserves.a, reserves.b, config.token_b.clone())
        } else {
            (reserves.b, reserves.a, config.token_a.clone())
        };
        if reserve_in <= 0 || reserve_out <= 0 {
            return Err(diag::fail(&env, op, Error::InsufficientLiquidity));
        }
        let max_impact = i128::from(max_price_impact_bps);
        let fits = |x: i128| -> Result<Option<i128>, Error> {
            let out = match compute_out(&config, reserve_in, reserve_out, x) {
                Ok(out) if out > 0 => out,
                Ok(_) | Err(Error::InsufficientLiquidity) => return Ok(None),
                Err(e) => return Err(e),
            };
            let impact = curve_impact_bps(&config, reserve_in, reserve_out, x, out)?;
            Ok(if impact <= max_impact { Some(out) } else { None })
        };

        // Impact grows with size, so binary search the largest fillable input.
        let (filled, out) = match fits(amount_in)? {
            Some(out) => (amount_in, out),
            None => {
                let (mut lo, mut hi) = (0i128, amount_in);
                let mut best = (0i128, 0i128);
                while lo < hi {
                    let mid = lo + (hi - lo + 1) / 2;
                    match fits(mid)? {
                        Some(out) => {
                            best = (mid, out);
                            lo = mid;
                        }
                        None => hi = mid - 1,
                    }
                }
                best
            }
        };
        if filled == 0 || out < min_out {
            return Err(Error::SlippageExceeded);
        }
        settle_swap(&env, &user, &config, &mut reserves, a_in, &token_in, &token_out, filled, out)?;
        Ok(PartialFill {
            amount_in: filled,
            amount_out: out,
            amount_refunded: amount_in - filled,
        })
    }

    /// Spot prices of the pair derived from reserves (#1601), as fixed-point
    /// values scaled by [`PRICE_SCALE`]: `(price of token_a in token_b,
    /// price of token_b in token_a)`. Read-only.
    pub fn get_price(env: Env, token_a: Address, token_b: Address) -> Result<(i128, i128), Error> {
        let (config, reserves) = load(&env)?;
        let (reserve_x, reserve_y) = if token_a == config.token_a && token_b == config.token_b {
            (reserves.a, reserves.b)
        } else if token_a == config.token_b && token_b == config.token_a {
            (reserves.b, reserves.a)
        } else {
            return Err(Error::PoolNotFound);
        };
        if reserve_x <= 0 || reserve_y <= 0 {
            return Err(Error::InsufficientLiquidity);
        }
        env.storage().instance().set(&DataKey::Reserves, &reserves);
        // Update TWAP accumulator after every swap.
        update_twap(&env, &reserves);
        diag::swap(&env, &token_in, &token_out, amount_in, received, out);
        diag::reserves(&env, &reserves);
        Ok(out)
    }

    /// Volume and fee statistics (#1565). The window fields read as zero once
    /// the current [`STATS_WINDOW_LEDGERS`] window has elapsed.
    pub fn get_pool_stats(env: Env) -> Result<PoolStats, Error> {
        load(&env)?;
        Ok(current_stats(&env))
    }

    /// Total value locked, denominated in `token_b` at the current spot price:
    /// `reserve_b + reserve_a * reserve_b / reserve_a`.
    pub fn get_tvl(env: Env) -> Result<i128, Error> {
        let (_, reserves) = load(&env)?;
        if reserves.a <= 0 || reserves.b <= 0 {
            return Ok(reserves.b.max(0));
        }
        let a_in_b = mul_div(reserves.a, reserves.b, reserves.a)?;
        reserves.b.checked_add(a_in_b).ok_or(Error::Overflow)
    }

    /// Recommended slippage tolerance in bps, derived from the variance of
    /// the last [`PRICE_HISTORY_LEN`] post-swap prices (#1564).
    pub fn get_suggested_slippage(env: Env) -> Result<u32, Error> {
        load(&env)?;
        Ok(suggested_slippage_bps(&env))
    }

    /// Admin: enforce the suggested slippage tolerance on `swap`.
    pub fn set_slippage_protection(env: Env, enabled: bool) -> Result<(), Error> {
        let (config, _) = load(&env)?;
        config.admin.require_auth();
        env.storage().instance().set(&DataKey::SlippageProtection, &enabled);
        Ok(())
    }

    /// Read-only quote for a swap. Returns expected output and price impact (bps).
    /// No state changes; accounts for the pool's configured fee tier.
    pub fn quote(
        env: Env,
        token_in: Address,
        amount_in: i128,
        token_out: Address,
    ) -> Result<Quote, Error> {
        let (config, reserves) = load(&env)?;
        let a_in = token_in == config.token_a;
        if !a_in && token_in != config.token_b {
            return Err(Error::UnknownToken);
        }
        let expected_out = if a_in { &config.token_b } else { &config.token_a };
        if &token_out != expected_out {
            return Err(Error::UnknownToken);
        }
        if amount_in <= 0 {
            return Err(Error::InvalidAmount);
        }
        let output = pool_out(&config, &reserves, a_in, amount_in)?;
        let (reserve_in, reserve_out) = if a_in {
            (reserves.a, reserves.b)
        } else {
            (reserves.b, reserves.a)
        };
        if reserve_in <= 0 || reserve_out <= 0 {
            return Err(Error::InsufficientLiquidity);
        }
        let output = compute_out(&config, reserve_in, reserve_out, amount_in)?;
        let ideal_out = mul_div(amount_in, reserve_out, reserve_in)?;
        let price_impact_bps = if ideal_out > 0 {
            mul_div(ideal_out - output, BPS, ideal_out)?
        } else {
            0
        };
        Ok(Quote {
            output,
            price_impact_bps,
        })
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
        if token_out != expected_out_token {
            return Err(Error::UnknownToken);
        }
        if amount_out <= 0 || max_amount_in <= 0 {
            return Err(Error::InvalidAmount);
        }
        ensure_pool_tokens_allowed(&env, &config)?;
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
            return Err(diag::fail(&env, diag::SWAP, Error::SlippageExceeded));
        }
        // A fee-on-transfer token would deliver less than the input the curve
        // requires for `amount_out`; refuse rather than under-collateralize.
        let received = pull(&env, &token_in, &user, amount_in)?;
        if received < amount_in {
            return Err(diag::fail(&env, diag::SWAP, Error::InsufficientInputReceived));
        }
        settle_swap(&env, &user, &config, &mut reserves, a_in, &token_in, &expected_out, amount_in, amount_out)?;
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
        let allowed = Self::is_router_allowed(env.clone(), caller.clone())?;
        diag::auth(&env, &caller, allowed);
        if !allowed {
            return Err(diag::fail(&env, diag::SWAP, Error::CallerNotAllowed));
        }
        let (config, mut reserves) = load(&env)?;
        let a_in = token_in == config.token_a;
        if !a_in && token_in != config.token_b {
            return Err(Error::UnknownToken);
        }
        if amount_in <= 0 {
            return Err(Error::InvalidAmount);
        }
        ensure_pool_tokens_allowed(&env, &config)?;
        let (reserve_in, reserve_out, token_out) = if a_in {
            (reserves.a, reserves.b, config.token_b.clone())
        } else {
            (reserves.b, reserves.a, config.token_a.clone())
        };
        if reserve_in <= 0 || reserve_out <= 0 {
            return Err(Error::InsufficientLiquidity);
        }
        let received = pull(&env, &token_in, &caller, amount_in)?;
        let net = mul_div(received, BPS - i128::from(config.fee_bps), BPS)?;
        let out = mul_div(reserve_out, net, reserve_in + net)?;
        if out <= 0 || out < min_out {
            return Err(diag::fail(&env, diag::SWAP, Error::SlippageExceeded));
        }
        settle_swap(&env, &caller, &config, &mut reserves, a_in, &token_in, &token_out, amount_in, out)?;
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
        // Accrued fees and limit-order escrow are not part of the reserves.
        reserves.a = actual_a - locked_outside_reserves(&env, &config, &config.token_a);
        reserves.b = actual_b - locked_outside_reserves(&env, &config, &config.token_b);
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
        // do not allow draining configured reward reserve
        let reward_reserved = if let Some(rs) = env.storage().instance().get::<_, RewardState>(&DataKey::RewardState) {
            if rs.reward_token == token { rs.reward_reserve } else { 0 }
        } else { 0 };
        let held = token::Client::new(&env, &token).balance(&env.current_contract_address());
        let locked = locked_outside_reserves(&env, &config, &token);
        if amount > held - reserved - reward_reserved - locked {
            return Err(Error::ReservedForPool);
        }
        push(&env, &token, &recipient, amount);
        env.events().publish(
            (symbol_short!("rescue"), token, recipient.clone()),
            amount,
        );
        Ok(())
    }

    /// Permissionless: transfer any token balance above tracked reserves to `recipient`.
    /// Reserves are unchanged.
    pub fn skim(env: Env, recipient: Address) -> Result<(i128, i128), Error> {
        let (config, reserves) = load(&env)?;
        let contract = env.current_contract_address();

        let held_a = token::Client::new(&env, &config.token_a).balance(&contract);
        let surplus_a = held_a
            .saturating_sub(reserves.a)
            .saturating_sub(locked_outside_reserves(&env, &config, &config.token_a));
        if surplus_a > 0 {
            push(&env, &config.token_a, &recipient, surplus_a);
        }

        let held_b = token::Client::new(&env, &config.token_b).balance(&contract);
        let surplus_b = held_b
            .saturating_sub(reserves.b)
            .saturating_sub(locked_outside_reserves(&env, &config, &config.token_b));
        if surplus_b > 0 {
            push(&env, &config.token_b, &recipient, surplus_b);
        }

        env.events().publish(
            (symbol_short!("skimmed"), recipient.clone()),
            (surplus_a, surplus_b),
        );
        Ok((surplus_a, surplus_b))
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
        ensure_not_blacklisted(&env, &reward_token)?;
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
        ensure_not_blacklisted(&env, &rs.reward_token)?;
        let received = pull(&env, &rs.reward_token, &funder, amount)?;
        rs.reward_reserve = rs.reward_reserve.checked_add(received).ok_or(Error::Overflow)?;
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

    // -------- State migration (issue #1567) --------

    /// Storage schema version. Storage written before versioning is v1.
    pub fn storage_version(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&DataKey::StorageVersion)
            .unwrap_or(1)
    }

    /// Admin: migrate storage from schema v1 to the current version after a
    /// contract upgrade. Reads the legacy `LegacyConfig` layout (if present)
    /// and rewrites it as `Config`, backfills keys added since v1, and records
    /// the new version so the migration can never run twice.
    pub fn migrate(env: Env) -> Result<u32, Error> {
        let storage = env.storage().instance();
        let version: u32 = storage.get(&DataKey::StorageVersion).unwrap_or(1);
        if version >= STORAGE_VERSION {
            return Err(Error::AlreadyMigrated);
        }
        if let Some(legacy) = storage.get::<_, LegacyConfigV1>(&DataKey::LegacyConfig) {
            legacy.admin.require_auth();
            storage.set(
                &DataKey::Config,
                &Config {
                    admin: legacy.admin,
                    token_a: legacy.token_a,
                    token_b: legacy.token_b,
                    fee_bps: legacy.fee_bps,
                    tolerance_bps: legacy.tolerance_bps,
                    pool_type: PoolType::ConstantProduct,
                    amp: 0,
                },
            );
            storage.remove(&DataKey::LegacyConfig);
        } else {
            let config: Config = storage.get(&DataKey::Config).ok_or(Error::InvalidConfig)?;
            config.admin.require_auth();
        }
        if !storage.has(&DataKey::Reserves) {
            storage.set(
                &DataKey::Reserves,
                &Reserves {
                    a: 0,
                    b: 0,
                    total_shares: 0,
                },
            );
        }
        if !storage.has(&DataKey::FlashLoanFeeBps) {
            storage.set(&DataKey::FlashLoanFeeBps, &9u32);
        }
        if !storage.has(&DataKey::AccruedFees) {
            storage.set(&DataKey::AccruedFees, &AccruedFees { a: 0, b: 0 });
        }
        let persistent = env.storage().persistent();
        if !persistent.has(&DataKey::TwapObservations) {
            let mut obs = soroban_sdk::Vec::new(&env);
            obs.push_back(TwapObservation {
                timestamp: env.ledger().timestamp(),
                price_cumulative: 0,
                price: 0,
                last_ledger: env.ledger().sequence(),
            });
            persistent.set(&DataKey::TwapObservations, &obs);
            persistent.extend_ttl(&DataKey::TwapObservations, TTL_THRESHOLD, TTL_EXTEND_TO);
        }
        storage.set(&DataKey::StorageVersion, &STORAGE_VERSION);
        storage.extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
        env.events()
            .publish((symbol_short!("migrated"),), (version, STORAGE_VERSION));
        Ok(STORAGE_VERSION)
    }

    // -------- Token blacklist (issue #1568) --------

    /// Admin: blacklist a token contract. Swaps, deposits, flash loans,
    /// limit orders and reward funding involving it are rejected.
    pub fn add_to_blacklist(env: Env, token: Address) -> Result<(), Error> {
        let (config, _) = load(&env)?;
        config.admin.require_auth();
        let key = DataKey::Blacklist(token.clone());
        let storage = env.storage().persistent();
        storage.set(&key, &true);
        storage.extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
        env.events().publish((symbol_short!("blk_add"), token), ());
        Ok(())
    }

    /// Admin: remove a token from the blacklist.
    pub fn remove_from_blacklist(env: Env, token: Address) -> Result<(), Error> {
        let (config, _) = load(&env)?;
        config.admin.require_auth();
        env.storage()
            .persistent()
            .remove(&DataKey::Blacklist(token.clone()));
        env.events().publish((symbol_short!("blk_rm"), token), ());
        Ok(())
    }

    pub fn is_blacklisted(env: Env, token: Address) -> bool {
        is_token_blacklisted(&env, &token)
    }

    // -------- Fee compounding (issue #1569) --------

    /// Swap fees accrued since the last `compound`.
    pub fn accrued_fees(env: Env) -> Result<AccruedFees, Error> {
        load(&env)?;
        Ok(get_accrued_fees(&env))
    }

    /// Permissionless: reinvest accrued swap fees into the reserves without
    /// minting shares, so every LP share is redeemable for more tokens.
    /// Returns the `(a, b)` amounts compounded.
    pub fn compound(env: Env) -> Result<(i128, i128), Error> {
        let (config, mut reserves) = load(&env)?;
        ensure_pool_tokens_allowed(&env, &config)?;
        let fees = get_accrued_fees(&env);
        if fees.a == 0 && fees.b == 0 {
            return Ok((0, 0));
        }
        if reserves.total_shares <= 0 {
            return Err(Error::InsufficientLiquidity);
        }
        reserves.a = reserves.a.checked_add(fees.a).ok_or(Error::Overflow)?;
        reserves.b = reserves.b.checked_add(fees.b).ok_or(Error::Overflow)?;
        let storage = env.storage().instance();
        storage.set(&DataKey::Reserves, &reserves);
        storage.set(&DataKey::AccruedFees, &AccruedFees { a: 0, b: 0 });
        update_twap(&env, &reserves);
        env.events()
            .publish((symbol_short!("compound"),), (fees.a, fees.b));
        Ok((fees.a, fees.b))
    }

    // -------- Limit orders (issue #1570) --------

    /// Escrow `amount` of `token_in` and rest an order that fills once the pool
    /// pays at least `target_price` `token_out` per `token_in` (scaled by
    /// `PRICE_SCALE`). Returns the order id.
    pub fn place_limit_order(
        env: Env,
        owner: Address,
        token_in: Address,
        token_out: Address,
        amount: i128,
        target_price: i128,
    ) -> Result<u64, Error> {
        owner.require_auth();
        let (config, _) = load(&env)?;
        let a_in = token_in == config.token_a;
        if !a_in && token_in != config.token_b {
            return Err(Error::UnknownToken);
        }
        let expected_out = if a_in { &config.token_b } else { &config.token_a };
        if token_out != *expected_out {
            return Err(Error::UnknownToken);
        }
        if amount <= 0 || target_price <= 0 {
            return Err(Error::InvalidAmount);
        }
        ensure_pool_tokens_allowed(&env, &config)?;
        pull(&env, &token_in, &owner, amount);
        let escrowed = order_escrow(&env, &token_in)
            .checked_add(amount)
            .ok_or(Error::Overflow)?;
        set_order_escrow(&env, &token_in, escrowed);

        let instance = env.storage().instance();
        let id: u64 = instance.get(&DataKey::NextOrderId).unwrap_or(1);
        instance.set(&DataKey::NextOrderId, &(id + 1));
        let order = LimitOrder {
            id,
            owner: owner.clone(),
            token_in,
            token_out,
            amount_in: amount,
            target_price,
        };
        let key = DataKey::LimitOrder(id);
        let persistent = env.storage().persistent();
        persistent.set(&key, &order);
        persistent.extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
        env.events()
            .publish((symbol_short!("lo_place"), owner, id), (amount, target_price));
        Ok(id)
    }

    /// Keeper: fill a resting order against the pool once its price condition
    /// holds. Output goes to the order owner. Returns the output amount.
    pub fn execute_limit_order(env: Env, keeper: Address, order_id: u64) -> Result<i128, Error> {
        keeper.require_auth();
        let (config, mut reserves) = load(&env)?;
        let key = DataKey::LimitOrder(order_id);
        let order: LimitOrder = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(Error::OrderNotFound)?;
        ensure_pool_tokens_allowed(&env, &config)?;
        let a_in = order.token_in == config.token_a;
        let out = pool_out(&config, &reserves, a_in, order.amount_in)?;
        let received = out.checked_mul(PRICE_SCALE).ok_or(Error::Overflow)?;
        let required = order
            .amount_in
            .checked_mul(order.target_price)
            .ok_or(Error::Overflow)?;
        if out <= 0 || received < required {
            return Err(Error::PriceNotReached);
        }
        // The input is already held by the contract; release it from escrow.
        let escrowed = order_escrow(&env, &order.token_in) - order.amount_in;
        set_order_escrow(&env, &order.token_in, escrowed);
        env.storage().persistent().remove(&key);
        settle_swap(&env, &config, &mut reserves, a_in, order.amount_in, out)?;
        push(&env, &order.token_out, &order.owner, out);
        update_twap(&env, &reserves);
        env.events()
            .publish((symbol_short!("lo_exec"), order.owner, order_id), (keeper, out));
        Ok(out)
    }

    /// Owner: cancel a resting order and refund the escrowed input.
    pub fn cancel_limit_order(env: Env, owner: Address, order_id: u64) -> Result<i128, Error> {
        owner.require_auth();
        load(&env)?;
        let key = DataKey::LimitOrder(order_id);
        let order: LimitOrder = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(Error::OrderNotFound)?;
        if order.owner != owner {
            return Err(Error::NotOrderOwner);
        }
        let escrowed = order_escrow(&env, &order.token_in) - order.amount_in;
        set_order_escrow(&env, &order.token_in, escrowed);
        env.storage().persistent().remove(&key);
        push(&env, &order.token_in, &owner, order.amount_in);
        env.events()
            .publish((symbol_short!("lo_cancel"), owner, order_id), order.amount_in);
        Ok(order.amount_in)
    }

    pub fn get_limit_order(env: Env, order_id: u64) -> Option<LimitOrder> {
        env.storage().persistent().get(&DataKey::LimitOrder(order_id))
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

    pub fn pool_type(env: Env) -> Result<PoolType, Error> {
        Ok(load(&env)?.0.pool_type)
    }

    pub fn amp(env: Env) -> Result<u32, Error> {
        let (config, _) = load(&env)?;
        Ok(current_amp(&env, &config))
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

    // -------- issue #1567: state migration --------

    #[test]
    fn migrate_rewrites_legacy_config_and_runs_once() {
        let (env, admin, client, ta, tb, _user) = setup();
        let pool = client.address.clone();
        // Fresh pools are already at the current schema.
        assert_eq!(client.storage_version(), STORAGE_VERSION);
        assert_eq!(client.try_migrate(), Err(Ok(Error::AlreadyMigrated)));

        // Simulate a v1 deployment: legacy config layout, no version, no
        // fee bucket and no flash-loan fee key.
        env.as_contract(&pool, || {
            let storage = env.storage().instance();
            storage.remove(&DataKey::Config);
            storage.remove(&DataKey::StorageVersion);
            storage.remove(&DataKey::AccruedFees);
            storage.remove(&DataKey::FlashLoanFeeBps);
            storage.set(
                &DataKey::LegacyConfig,
                &LegacyConfigV1 {
                    admin: admin.clone(),
                    token_a: ta.address.clone(),
                    token_b: tb.address.clone(),
                    fee_bps: 30,
                    tolerance_bps: 250,
                },
            );
        });
        assert_eq!(client.storage_version(), 1);

        assert_eq!(client.migrate(), STORAGE_VERSION);
        assert_eq!(env.auths()[0].0, admin);

        // Post-migration data integrity.
        assert_eq!(client.storage_version(), STORAGE_VERSION);
        assert_eq!(client.fee_bps(), 30);
        assert_eq!(client.pool_type(), PoolType::ConstantProduct);
        assert_eq!(client.amp(), 0);
        assert_eq!(client.flash_loan_fee_bps(), 9);
        assert_eq!(client.accrued_fees(), AccruedFees { a: 0, b: 0 });
        let r = client.reserves();
        assert_eq!((r.a, r.b, r.total_shares), (10_000, 10_000, 10_000));
        env.as_contract(&pool, || {
            let storage = env.storage().instance();
            assert!(!storage.has(&DataKey::LegacyConfig));
            let config: Config = storage.get(&DataKey::Config).unwrap();
            assert_eq!(config.tolerance_bps, 250);
            assert_eq!(config.token_a, ta.address);
        });

        // Version tracking prevents a re-run.
        assert_eq!(client.try_migrate(), Err(Ok(Error::AlreadyMigrated)));
    }

    // -------- issue #1568: token blacklist --------

    #[test]
    fn blacklisted_token_is_rejected_until_removed() {
        let (env, _admin, client, ta, _tb, user) = setup();
        let trader = Address::generate(&env);
        token::StellarAssetClient::new(&env, &ta.address).mint(&trader, &2_000);

        client.add_to_blacklist(&ta.address);
        assert!(client.is_blacklisted(&ta.address));
        assert_eq!(
            client.try_swap(&trader, &ta.address, &1_000, &1),
            Err(Ok(Error::TokenBlacklisted))
        );
        assert_eq!(
            client.try_add_liquidity(&user, &100, &100),
            Err(Ok(Error::TokenBlacklisted))
        );
        assert_eq!(
            client.try_flash_loan(&trader, &ta.address, &100, &trader),
            Err(Ok(Error::TokenBlacklisted))
        );
        assert_eq!(
            client.try_place_limit_order(&trader, &ta.address, &_tb.address, &100, &1),
            Err(Ok(Error::TokenBlacklisted))
        );
        // LPs can always exit.
        assert!(client.try_remove_liquidity(&user, &1).is_ok());

        client.remove_from_blacklist(&ta.address);
        assert!(!client.is_blacklisted(&ta.address));
        assert!(client.swap(&trader, &ta.address, &1_000, &1) > 0);
    }

    // -------- issue #1569: fee compounding --------

    #[test]
    fn compound_reinvests_fees_and_raises_lp_value() {
        let (env, _admin, client, ta, _tb, user) = setup();
        let trader = Address::generate(&env);
        token::StellarAssetClient::new(&env, &ta.address).mint(&trader, &10_000);
        client.swap(&trader, &ta.address, &10_000, &1);

        // 30 bps of 10_000 is held aside, not in the reserves.
        assert_eq!(client.accrued_fees(), AccruedFees { a: 30, b: 0 });
        let before = client.reserves();
        assert_eq!(before.a, 10_000 + 9_970);
        let value_before = before.a * PRECISION / before.total_shares;

        // Permissionless: any caller can compound.
        assert_eq!(client.compound(), (30, 0));
        let after = client.reserves();
        assert_eq!(after.a, before.a + 30);
        assert_eq!(after.b, before.b);
        assert_eq!(after.total_shares, before.total_shares);
        assert!(after.a * PRECISION / after.total_shares > value_before);
        assert_eq!(client.accrued_fees(), AccruedFees { a: 0, b: 0 });
        assert_eq!(client.compound(), (0, 0));

        // The LP redeems the compounded fees.
        let (out_a, _) = client.remove_liquidity(&user, &10_000);
        assert_eq!(out_a, 20_000);
    }

    // -------- issue #1570: limit orders --------

    #[test]
    fn limit_order_executes_only_at_target_price() {
        let (env, _admin, client, ta, tb, _user) = setup();
        let owner = Address::generate(&env);
        let keeper = Address::generate(&env);
        token::StellarAssetClient::new(&env, &ta.address).mint(&owner, &1_000);

        // Ask for at least 1.5 B per A; spot is ~1.0.
        let target = PRICE_SCALE * 3 / 2;
        let id = client.place_limit_order(&owner, &ta.address, &tb.address, &1_000, &target);
        assert_eq!(ta.balance(&owner), 0);
        let order = client.get_limit_order(&id).unwrap();
        assert_eq!(order.amount_in, 1_000);
        // Escrow is not surplus.
        assert_eq!(client.skim(&keeper), (0, 0));

        assert_eq!(
            client.try_execute_limit_order(&keeper, &id),
            Err(Ok(Error::PriceNotReached))
        );

        // A large B-for-A swap pushes the price of A up.
        let whale = Address::generate(&env);
        token::StellarAssetClient::new(&env, &tb.address).mint(&whale, &10_000);
        client.swap(&whale, &tb.address, &10_000, &1);

        let out = client.execute_limit_order(&keeper, &id);
        assert!(out * PRICE_SCALE >= 1_000 * target);
        assert_eq!(tb.balance(&owner), out);
        assert!(client.get_limit_order(&id).is_none());
        assert_eq!(
            client.try_execute_limit_order(&keeper, &id),
            Err(Ok(Error::OrderNotFound))
        );
    }

    #[test]
    fn limit_order_cancel_refunds_owner_only() {
        let (env, _admin, client, ta, tb, _user) = setup();
        let owner = Address::generate(&env);
        let other = Address::generate(&env);
        token::StellarAssetClient::new(&env, &ta.address).mint(&owner, &500);
        let id = client.place_limit_order(&owner, &ta.address, &tb.address, &500, &PRICE_SCALE);

        assert_eq!(
            client.try_cancel_limit_order(&other, &id),
            Err(Ok(Error::NotOrderOwner))
        );
        assert_eq!(client.cancel_limit_order(&owner, &id), 500);
        assert_eq!(ta.balance(&owner), 500);
        assert!(client.get_limit_order(&id).is_none());
        assert_eq!(
            client.try_cancel_limit_order(&owner, &id),
            Err(Ok(Error::OrderNotFound))
        );
    }
}
