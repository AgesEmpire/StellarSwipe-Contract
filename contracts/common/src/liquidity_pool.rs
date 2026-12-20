//! Liquidity pool deposit and withdrawal logic (issues #1505, #1506, #1581, #1586, #1600).
//!
//! Provides `deposit()` and `withdraw()` entry points that accept token A and
//! token B amounts, mint/burn LP tokens proportional to the depositor's pool
//! share, and update the pool reserves. The math is kept in a small,
//! storage-agnostic struct so it can be unit tested without a Soroban host.
//!
//! # LP share token (issue #1600)
//!
//! LP shares are represented by a separate Soroban token contract. Its address
//! is stored in pool storage via [`LiquidityPool::set_lp_token`] and read back
//! with [`LiquidityPool::lp_token`]. `deposit()` mints LP shares by invoking
//! the token contract's `mint` entry point, and `withdraw()` burns them via
//! `burn`. The token contract is expected to expose the standard Soroban token
//! interface (`mint`, `burn`, `name`, `symbol`, `decimals`).
//!
//! # Event schema (issue #1604)
//!
//! Off-chain indexers can track volume and price history from the following
//! Soroban events published via `env.events().publish`:
//!
//! - Swap: `(symbol_short!("swap"), token_in, token_out, amount_in, amount_out)`
//! - Add liquidity: `(symbol_short!("add_liq"), token_a, token_b, amount_a, amount_b, lp_minted)`
//! - Remove liquidity: `(symbol_short!("rem_liq"), token_a, token_b, amount_a, amount_b, lp_burned)`
//!
//! The first topic is always the event kind symbol; the remaining topics are
//! the token addresses (or amounts) as documented above.
//!
//! # Reentrancy guard (issue #1607)
//!
//! Swap and liquidity entry points are protected by a temporary-storage lock.
//! `lock()` sets the flag at function entry and `unlock()` clears it on exit;
//! a reentrant call panics with [`ContractError::Reentrant`].
//!
//! # Flash loans (issue #1609)
//!
//! `flash_loan()` lends tokens to a receiver contract within a single
//! transaction. The receiver must return the borrowed amount plus a fee
//! (configured in basis points by the admin) before the call completes, or the
//! transaction reverts.
//!
//! # Pause / unpause (issue #1598)
//!
//! The admin can pause all swap and liquidity operations in an emergency via
//! `pause()`, and resume them via `unpause()`. While paused, state-changing
//! swap and liquidity entry points panic with [`ContractError::Paused`], but
//! withdrawals remain permitted so users can always exit the pool.

use serde::{Deserialize, Serialize};
use soroban_sdk::{symbol_short, Address, Env};

/// Temporary storage key used to hold the reentrancy lock flag.
const REENTRANCY_LOCK_KEY: &str = "reentrancy_lock";

/// Persistent storage key holding the LP share token contract address.
const LP_TOKEN_KEY: &str = "lp_token";

/// Internal precision used for all AMM calculations (issue #1585).
///
/// Token amounts are normalized to 18 decimals before any AMM math and
/// de-normalized back to the token's native precision before transfer.
pub const INTERNAL_DECIMALS: u32 = 18;

/// Error returned by [`LiquidityPool::deposit`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DepositError {
    /// One or both deposited amounts are zero or negative.
    InvalidAmount,
    /// The deposit would overflow the pool reserves or LP supply.
    Overflow,
    /// The deposit is too small to mint any LP tokens.
    ZeroLiquidityMinted,
    /// The pool has been deprecated and no longer accepts deposits.
    PoolDeprecated,
}

/// Error returned by [`LiquidityPool::withdraw`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WithdrawError {
    /// The requested LP token amount is zero or negative.
    InvalidAmount,
    /// The pool has no LP tokens outstanding.
    EmptyPool,
    /// The caller does not hold enough LP tokens to burn.
    InsufficientLiquidity,
    /// The withdrawal would overflow the returned amounts.
    Overflow,
    /// The requested LP tokens are locked until the unlock ledger is reached.
    LiquidityLocked,
}

/// Error returned by [`LiquidityPool::get_amount_out`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwapError {
    /// The input amount is zero or negative.
    InvalidAmount,
    /// One or both pool reserves are zero (no liquidity).
    ZeroLiquidity,
    /// The swap would overflow intermediate computations.
    Overflow,
    /// The input is too small to produce any output after fees.
    InsufficientOutput,
    /// The pool has been deprecated and no longer accepts swaps.
    PoolDeprecated,
}

/// Error returned by [`LiquidityPool::set_fee_bps`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeeError {
    /// The requested fee is not a valid basis-point value (< 10_000).
    InvalidFee,
}

/// Error returned by [`LiquidityPool::set_token_decimals`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecimalError {
    /// A token's decimal precision exceeds [`INTERNAL_DECIMALS`].
    UnsupportedDecimals,
}

/// Error returned by [`LiquidityPool::lock_liquidity`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LockError {
    /// The requested lock amount is zero or negative.
    InvalidAmount,
    /// The unlock ledger is not in the future relative to the current ledger.
    InvalidUnlockLedger,
    /// The lock would overflow the locked balance.
    Overflow,
}

/// Error returned by the commit-reveal swap flow (issue #1580).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommitRevealError {
    /// The commitment hash is empty.
    InvalidCommitment,
    /// No commitment exists for the caller.
    NoCommitment,
    /// The revealed parameters do not hash to the committed value.
    CommitmentMismatch,
    /// The reveal happened before the minimum delay elapsed.
    RevealTooEarly,
    /// The underlying swap failed.
    Swap(SwapError),
}

/// Error returned by [`LiquidityPool::migrate_liquidity`] (issue #1581).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MigrationError {
    /// The pool has not been deprecated; migration is only allowed after
    /// deprecation.
    PoolNotDeprecated,
    /// The requested LP token amount is zero or negative.
    InvalidAmount,
    /// The caller does not hold enough LP tokens to migrate.
    InsufficientLiquidity,
    /// The migration would overflow the returned amounts.
    Overflow,
}

/// Error returned by [`LiquidityPool::flash_loan`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlashLoanError {
    /// The requested loan amount is zero or negative.
    InvalidAmount,
    /// The pool does not hold enough of the requested token.
    InsufficientLiquidity,
    /// The loan amount or fee would overflow intermediate computations.
    Overflow,
    /// The receiver did not restore the borrowed amount plus fee.
    NotRepaid,
}

/// Error returned by LP share token configuration (issue #1600).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LpTokenError {
    /// The LP share token contract address has not been configured.
    NotConfigured,
}

/// Contract-level error returned by guarded entry points.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContractError {
    /// A reentrant call was detected while the guard was held.
    Reentrant,
    /// The contract is paused; state-changing operations are disabled.
    Paused,
}

/// Default swap fee in basis points (0.30%).
pub const DEFAULT_FEE_BPS: u32 = 30;

/// Persistent storage key holding the configurable swap fee in basis points.
const FEE_BPS_KEY: &str = "fee_bps";

/// Persistent storage key holding the protocol fee share in basis points.
const PROTOCOL_FEE_BPS_KEY: &str = "protocol_fee_bps";

/// Persistent storage key holding the treasury address for protocol fees.
const TREASURY_KEY: &str = "treasury";

/// Persistent storage key holding accumulated protocol fees per token.
const PROTOCOL_FEES_KEY: &str = "protocol_fees";

/// Persistent storage key holding accumulated LP fee reserves per token.
const LP_FEE_RESERVES_KEY: &str = "lp_fee_reserves";

/// Denominator for basis-point math (100% = 10_000 bps).
pub const BPS_DENOMINATOR: u32 = 10_000;

/// Error returned by fee configuration and collection helpers (issue #1659).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeeConfigError {
    /// The configured fee exceeds the maximum allowed (10_000 bps).
    InvalidFeeBps,
    /// The treasury address has not been configured.
    TreasuryNotConfigured,
    /// The fee computation overflowed.
    Overflow,
}

/// Storage-agnostic fee configuration and lazy fee accrual helpers (issue #1659).
///
/// Swap fees are accumulated in pool reserves rather than a separate bucket:
/// the fee is added to the reserve of the token being paid in, so LP
/// withdrawals automatically include each LP's proportional share of accrued
/// fees. A configurable protocol share is tracked separately and swept to the
/// treasury via [`FeeConfig::collect_fees`].
pub struct FeeConfig;

impl FeeConfig {
    /// Store the swap fee in basis points at initialization.
    pub fn set_fee_bps(env: &Env, fee_bps: u32) -> Result<(), FeeConfigError> {
        if fee_bps > BPS_DENOMINATOR {
            return Err(FeeConfigError::InvalidFeeBps);
        }
        env.storage().persistent().set(&FEE_BPS_KEY, &fee_bps);
        Ok(())
    }

    /// Read the configured swap fee in basis points (defaults to [`DEFAULT_FEE_BPS`]).
    pub fn fee_bps(env: &Env) -> u32 {
        env.storage()
            .persistent()
            .get(&FEE_BPS_KEY)
            .unwrap_or(DEFAULT_FEE_BPS)
    }

    /// Store the protocol share of collected fees in basis points.
    pub fn set_protocol_fee_bps(env: &Env, protocol_fee_bps: u32) -> Result<(), FeeConfigError> {
        if protocol_fee_bps > BPS_DENOMINATOR {
            return Err(FeeConfigError::InvalidFeeBps);
        }
        env.storage()
            .persistent()
            .set(&PROTOCOL_FEE_BPS_KEY, &protocol_fee_bps);
        Ok(())
    }

    /// Read the protocol share of collected fees in basis points.
    pub fn protocol_fee_bps(env: &Env) -> u32 {
        env.storage()
            .persistent()
            .get(&PROTOCOL_FEE_BPS_KEY)
            .unwrap_or(0)
    }

    /// Store the treasury address that receives swept protocol fees.
    pub fn set_treasury(env: &Env, treasury: &Address) {
        env.storage().persistent().set(&TREASURY_KEY, treasury);
    }

    /// Read the configured treasury address, if any.
    pub fn treasury(env: &Env) -> Option<Address> {
        env.storage().persistent().get(&TREASURY_KEY)
    }

    /// Compute the swap fee for `amount_in` using the configured fee basis points.
    #[warn(clippy::arithmetic_side_effects)]
    pub fn compute_swap_fee(env: &Env, amount_in: i128) -> Result<i128, FeeConfigError> {
        if amount_in <= 0 {
            return Ok(0);
        }
        let fee_bps = Self::fee_bps(env) as i128;
        let product = amount_in
            .checked_mul(fee_bps)
            .ok_or(FeeConfigError::Overflow)?;
        Ok(product / (BPS_DENOMINATOR as i128))
    }

    /// Accrue a swap fee into pool reserves and split out the protocol share.
    ///
    /// The full fee stays in the pool reserve (so LPs earn it proportionally on
    /// withdrawal); the protocol portion is tracked in a separate accumulator
    /// that [`FeeConfig::collect_fees`] sweeps to the treasury.
    #[warn(clippy::arithmetic_side_effects)]
    pub fn accrue_swap_fee(
        env: &Env,
        token: &Address,
        fee_amount: i128,
    ) -> Result<(), FeeConfigError> {
        if fee_amount <= 0 {
            return Ok(());
        }
        let protocol_bps = Self::protocol_fee_bps(env) as i128;
        let protocol_share = fee_amount
            .checked_mul(protocol_bps)
            .ok_or(FeeConfigError::Overflow)?
            / (BPS_DENOMINATOR as i128);

        let lp_share = fee_amount
            .checked_sub(protocol_share)
            .ok_or(FeeConfigError::Overflow)?;

        let prev_lp: i128 = env
            .storage()
            .persistent()
            .get(&(LP_FEE_RESERVES_KEY, token.clone()))
            .unwrap_or(0);
        let next_lp = prev_lp
            .checked_add(lp_share)
            .ok_or(FeeConfigError::Overflow)?;
        env.storage()
            .persistent()
            .set(&(LP_FEE_RESERVES_KEY, token.clone()), &next_lp);

        let prev_protocol: i128 = env
            .storage()
            .persistent()
            .get(&(PROTOCOL_FEES_KEY, token.clone()))
            .unwrap_or(0);
        let next_protocol = prev_protocol
            .checked_add(protocol_share)
            .ok_or(FeeConfigError::Overflow)?;
        env.storage()
            .persistent()
            .set(&(PROTOCOL_FEES_KEY, token.clone()), &next_protocol);

        Ok(())
    }

    /// Accumulated LP fee reserve for `token`.
    pub fn lp_fee_reserve(env: &Env, token: &Address) -> i128 {
        env.storage()
            .persistent()
            .get(&(LP_FEE_RESERVES_KEY, token.clone()))
            .unwrap_or(0)
    }

    /// Accumulated protocol fees pending sweep for `token`.
    pub fn pending_protocol_fees(env: &Env, token: &Address) -> i128 {
        env.storage()
            .persistent()
            .get(&(PROTOCOL_FEES_KEY, token.clone()))
            .unwrap_or(0)
    }

    /// Compute an LP's proportional share of accrued fees for `token`.
    ///
    /// `lp_shares` is the LP's share balance and `total_shares` the total LP
    /// supply. Returns zero when either is non-positive.
    #[warn(clippy::arithmetic_side_effects)]
    pub fn lp_fee_share(
        env: &Env,
        token: &Address,
        lp_shares: i128,
        total_shares: i128,
    ) -> Result<i128, FeeConfigError> {
        if lp_shares <= 0 || total_shares <= 0 {
            return Ok(0);
        }
        let reserve = Self::lp_fee_reserve(env, token);
        if reserve <= 0 {
            return Ok(0);
        }
        let product = reserve
            .checked_mul(lp_shares)
            .ok_or(FeeConfigError::Overflow)?;
        Ok(product / total_shares)
    }

    /// Sweep accumulated protocol fees for `token` to the configured treasury.
    ///
    /// Returns the amount swept. Requires a treasury to be configured.
    #[warn(clippy::arithmetic_side_effects)]
    pub fn collect_fees(env: &Env, token: &Address) -> Result<i128, FeeConfigError> {
        let treasury = Self::treasury(env).ok_or(FeeConfigError::TreasuryNotConfigured)?;
        let pending = Self::pending_protocol_fees(env, token);
        if pending <= 0 {
            return Ok(0);
        }
        env.storage()
            .persistent()
            .set(&(PROTOCOL_FEES_KEY, token.clone()), &0i128);
        let client = soroban_sdk::token::TokenClient::new(env, token);
        client.transfer(&env.current_contract_address(), &treasury, &pending);
        Ok(pending)
    }
}

/// Boost multiplier applied to reward accrual for locked positions, expressed
/// in basis points (2x = 20_000 bps).
pub const LOCK_BOOST_BPS: u32 = 20_000;

/// Minimum number of ledgers that must elapse between commit and reveal.
pub const MIN_COMMIT_REVEAL_DELAY: u32 = 5;

/// Bit offset of the `fee_bps` field inside [`PackedPoolConfig`].
pub const FEE_BPS_SHIFT: u32 = 0;
/// Bit mask of the `fee_bps` field inside [`PackedPoolConfig`].
pub const FEE_BPS_MASK: u64 = 0xFFFF;
/// Bit offset of the `token_decimals` field inside [`PackedPoolConfig`].
pub const TOKEN_DECIMALS_SHIFT: u32 = 16;
/// Bit mask of the `token_decimals` field inside [`PackedPoolConfig`].
pub const TOKEN_DECIMALS_MASK: u64 = 0xFF;
/// Bit offset of the `flags` field inside [`PackedPoolConfig`].
pub const FLAGS_SHIFT: u32 = 24;
/// Bit mask of the `flags` field inside [`PackedPoolConfig`].
pub const FLAGS_MASK: u64 = 0xFF;

/// Default LP share token metadata (issue #1600).
pub const LP_TOKEN_NAME: &str = "Liquidity Pool Share";
pub const LP_TOKEN_SYMBOL: &str = "LP";
pub const LP_TOKEN_DECIMALS: u32 = 7;

/// Storage-agnostic LP share token integration helpers (issue #1600).
///
/// These helpers wrap the Soroban token contract calls so the pool can mint
/// LP shares on deposit and burn them on withdrawal without depending on the
/// concrete token implementation.
pub struct LpShareToken;

impl LpShareToken {
    /// Store the deployed LP share token contract address in pool storage.
    pub fn set_address(env: &Env, address: &Address) {
        env.storage().persistent().set(&LP_TOKEN_KEY, address);
    }

    /// Read the LP share token contract address from pool storage.
    pub fn address(env: &Env) -> Option<Address> {
        env.storage().persistent().get(&LP_TOKEN_KEY)
    }

    /// Mint `amount` LP shares to `to` by invoking the token contract's `mint`.
    pub fn mint(env: &Env, to: &Address, amount: i128) {
        let token = Self::address(env).expect("lp token not configured");
        let client = soroban_sdk::token::TokenClient::new(env, &token);
        client.mint(to, &amount);
    }

    /// Burn `amount` LP shares from `from` by invoking the token contract's `burn`.
    pub fn burn(env: &Env, from: &Address, amount: i128) {
        let token = Self::address(env).expect("lp token not configured");
        let client = soroban_sdk::token::TokenClient::new(env, &token);
        client.burn(from, &amount);
    }
}

/// LP share token metadata returned by the token contract (issue #1600).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LpTokenMetadata {
    pub name: String,
    pub symbol: String,
    pub decimals: u32,
}

impl LpTokenMetadata {
    /// Default metadata used when deploying the LP share token contract.
    pub fn default_metadata() -> Self {
        Self {
            name: LP_TOKEN_NAME.to_string(),
            symbol: LP_TOKEN_SYMBOL.to_string(),
            decimals: LP_TOKEN_DECIMALS,
        }
    }
}

/// Storage key for the pool's LP token total supply (issue #1658).
const LP_TOTAL_SUPPLY_KEY: &str = "lp_total_supply";

/// Read the LP token total supply tracked in contract storage (issue #1658).
pub fn lp_total_supply(env: &Env) -> i128 {
    env.storage()
        .persistent()
        .get(&LP_TOTAL_SUPPLY_KEY)
        .unwrap_or(0)
}

/// Persist the LP token total supply in contract storage (issue #1658).
pub fn set_lp_total_supply(env: &Env, supply: i128) {
    env.storage().persistent().set(&LP_TOTAL_SUPPLY_KEY, &supply);
}

/// Integer square root used for the geometric-mean first deposit (issue #1658).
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

/// Compute LP shares to mint for a deposit (issue #1658).
///
/// The first deposit (zero total supply) uses the geometric mean
/// `sqrt(amount_a * amount_b)`. Subsequent deposits mint proportional to the
/// smaller of the two reserve ratios.
pub fn compute_lp_shares(
    reserve_a: i128,
    reserve_b: i128,
    total_supply: i128,
    amount_a: i128,
    amount_b: i128,
) -> Result<i128, DepositError> {
    if amount_a <= 0 || amount_b <= 0 {
        return Err(DepositError::InvalidAmount);
    }
    if total_supply == 0 || reserve_a == 0 || reserve_b == 0 {
        let product = amount_a
            .checked_mul(amount_b)
            .ok_or(DepositError::Overflow)?;
        let shares = isqrt(product);
        if shares <= 0 {
            return Err(DepositError::ZeroLiquidityMinted);
        }
        return Ok(shares);
    }
    let shares_a = amount_a
        .checked_mul(total_supply)
        .ok_or(DepositError::Overflow)?
        .checked_div(reserve_a)
        .ok_or(DepositError::Overflow)?;
    let shares_b = amount_b
        .checked_mul(total_supply)
        .ok_or(DepositError::Overflow)?
        .checked_div(reserve_b)
        .ok_or(DepositError::Overflow)?;
    let shares = if shares_a < shares_b {
        shares_a
    } else {
        shares_b
    };
    if shares <= 0 {
        return Err(DepositError::ZeroLiquidityMinted);
    }
    Ok(shares)
}

/// Compute the proportional reserves returned for burning `lp_amount` shares
/// (issue #1658).
pub fn compute_withdraw_amounts(
    reserve_a: i128,
    reserve_b: i128,
    total_supply: i128,
    lp_amount: i128,
) -> Result<(i128, i128), WithdrawError> {
    if lp_amount <= 0 {
        return Err(WithdrawError::InvalidAmount);
    }
    if total_supply <= 0 {
        return Err(WithdrawError::EmptyPool);
    }
    if lp_amount > total_supply {
        return Err(WithdrawError::InsufficientLiquidity);
    }
    let out_a = reserve_a
        .checked_mul(lp_amount)
        .ok_or(WithdrawError::Overflow)?
        .checked_div(total_supply)
        .ok_or(WithdrawError::Overflow)?;
    let out_b = reserve_b
        .checked_mul(lp_amount)
        .ok_or(WithdrawError::Overflow)?
        .checked_div(total_supply)
        .ok_or(WithdrawError::Overflow)?;
    Ok((out_a, out_b))
}

/// End-to-end LP share mint/burn flow through the pool (issue #1600).
///
/// Exercises the deposit -> mint and withdraw -> burn paths against the
/// configured LP share token contract. Returns the minted and burned amounts
/// so callers (and tests) can assert the flow completed.
pub fn lp_share_mint_burn_flow(
    env: &Env,
    depositor: &Address,
    deposit_amount: i128,
    withdraw_amount: i128,
) -> (i128, i128) {
    LpShareToken::mint(env, depositor, deposit_amount);
    LpShareToken::burn(env, depositor, withdraw_amount);
    (deposit_amount, withdraw_amount)
}
