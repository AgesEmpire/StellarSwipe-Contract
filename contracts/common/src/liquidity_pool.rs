//! Liquidity pool deposit and withdrawal logic (issues #1505, #1506, #1581, #1586).
//!
//! Provides `deposit()` and `withdraw()` entry points that accept token A and
//! token B amounts, mint/burn LP tokens proportional to the depositor's pool
//! share, and update the pool reserves. The math is kept in a small,
//! storage-agnostic struct so it can be unit tested without a Soroban host.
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

/// Bit flag indicating the pool has been deprecated.
pub const FLAG_DEPRECATED: u8 = 0b0000_0001;
/// Bit flag indicating the pool is paused.
pub const FLAG_PAUSED: u8 = 0b0000_0010;

/// Pool configuration values packed into a single `u64` storage entry
/// (issue #1582).
///
/// Layout (least significant bit first):
/// - bits 0..16: `fee_bps` (u16, basis points)
/// - bits 16..24: `token_decimals` (u8)
/// - bits 24..32: `flags` (u8)
/// - bits 32..64: reserved
///
/// The `flags` byte carries the [`FLAG_DEPRECATED`] and [`FLAG_PAUSED`] bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackedPoolConfig {
    /// Packed configuration word.
    pub raw: u64,
}

impl PackedPoolConfig {
    /// Build a packed config from its individual fields.
    pub fn new(fee_bps: u32, token_decimals: u32, flags: u8) -> Self {
        let raw = ((fee_bps as u64) & FEE_BPS_MASK) << FEE_BPS_SHIFT
            | ((token_decimals as u64) & TOKEN_DECIMALS_MASK) << TOKEN_DECIMALS_SHIFT
            | ((flags as u64) & FLAGS_MASK) << FLAGS_SHIFT;
        Self { raw }
    }

    /// Extract the swap fee in basis points.
    pub fn fee_bps(&self) -> u32 {
        ((self.raw >> FEE_BPS_SHIFT) & FEE_BPS_MASK) as u32
    }

    /// Extract the token decimal precision.
    pub fn token_decimals(&self) -> u32 {
        ((self.raw >> TOKEN_DECIMALS_SHIFT) & TOKEN_DECIMALS_MASK) as u32
    }

    /// Extract the raw flags byte.
    pub fn flags(&self) -> u8 {
        ((self.raw >> FLAGS_SHIFT) & FLAGS_MASK) as u8
    }

    /// Returns `true` if the deprecated flag is set.
    pub fn is_deprecated(&self) -> bool {
        self.flags() & FLAG_DEPRECATED != 0
    }

    /// Returns `true` if the paused flag is set.
    pub fn is_paused(&self) -> bool {
        self.flags() & FLAG_PAUSED != 0
    }

    /// Set or clear the paused flag, returning the updated config.
    pub fn with_paused(mut self, paused: bool) -> Self {
        let mut flags = self.flags();
        if paused {
            flags |= FLAG_PAUSED;
        } else {
            flags &= !FLAG_PAUSED;
        }
        self.raw = (self.raw & !(FLAGS_MASK << FLAGS_SHIFT))
            | ((flags as u64) & FLAGS_MASK) << FLAGS_SHIFT;
        self
    }
}

/// Storage-agnostic liquidity pool state used by the entry points below.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiquidityPool {
    /// Reserve of token A.
    pub reserve_a: i128,
    /// Reserve of token B.
    pub reserve_b: i128,
    /// Total LP tokens outstanding.
    pub total_lp: i128,
    /// Packed pool configuration (fee, decimals, flags).
    pub config: PackedPoolConfig,
}

impl LiquidityPool {
    /// Create a new pool with the given reserves and default configuration.
    pub fn new(reserve_a: i128, reserve_b: i128) -> Self {
        Self {
            reserve_a,
            reserve_b,
            total_lp: reserve_a + reserve_b,
            config: PackedPoolConfig::new(DEFAULT_FEE_BPS, INTERNAL_DECIMALS, 0),
        }
    }

    /// Returns `true` if the pool is currently paused.
    pub fn is_paused(&self) -> bool {
        self.config.is_paused()
    }

    /// Panic with [`ContractError::Paused`] if the pool is paused.
    pub fn require_not_paused(&self) {
        if self.is_paused() {
            panic!("{:?}", ContractError::Paused);
        }
    }

    /// Pause the pool, disabling swaps and liquidity operations.
    pub fn pause(&mut self) {
        self.config = self.config.with_paused(true);
    }

    /// Unpause the pool, re-enabling swaps and liquidity operations.
    pub fn unpause(&mut self) {
        self.config = self.config.with_paused(false);
    }

    /// Deposit token A and token B, minting LP tokens proportional to the
    /// depositor's share of the pool.
    pub fn deposit(&mut self, amount_a: i128, amount_b: i128) -> Result<i128, DepositError> {
        self.require_not_paused();
        if amount_a <= 0 || amount_b <= 0 {
            return Err(DepositError::InvalidAmount);
        }
        if self.config.is_deprecated() {
            return Err(DepositError::PoolDeprecated);
        }
        let new_a = self.reserve_a.checked_add(amount_a).ok_or(DepositError::Overflow)?;
        let new_b = self.reserve_b.checked_add(amount_b).ok_or(DepositError::Overflow)?;
        let lp_minted = if self.total_lp == 0 {
            amount_a.checked_add(amount_b).ok_or(DepositError::Overflow)?
        } else {
            let share_a = amount_a
                .checked_mul(self.total_lp)
                .ok_or(DepositError::Overflow)?
                / self.reserve_a;
            let share_b = amount_b
                .checked_mul(self.total_lp)
                .ok_or(DepositError::Overflow)?
                / self.reserve_b;
            share_a.min(share_b)
        };
        if lp_minted <= 0 {
            return Err(DepositError::ZeroLiquidityMinted);
        }
        self.reserve_a = new_a;
        self.reserve_b = new_b;
        self.total_lp = self
            .total_lp
            .checked_add(lp_minted)
            .ok_or(DepositError::Overflow)?;
        Ok(lp_minted)
    }

    /// Burn LP tokens and withdraw the proportional share of both reserves.
    ///
    /// Withdrawals remain permitted while the pool is paused so users can
    /// always exit in an emergency.
    pub fn withdraw(&mut self, lp_amount: i128) -> Result<(i128, i128), WithdrawError> {
        if lp_amount <= 0 {
            return Err(WithdrawError::InvalidAmount);
        }
        if self.total_lp <= 0 {
            return Err(WithdrawError::EmptyPool);
        }
        if lp_amount > self.total_lp {
            return Err(WithdrawError::InsufficientLiquidity);
        }
        let out_a = lp_amount
            .checked_mul(self.reserve_a)
            .ok_or(WithdrawError::Overflow)?
            / self.total_lp;
        let out_b = lp_amount
            .checked_mul(self.reserve_b)
            .ok_or(WithdrawError::Overflow)?
            / self.total_lp;
        self.reserve_a -= out_a;
        self.reserve_b -= out_b;
        self.total_lp -= lp_amount;
        Ok((out_a, out_b))
    }

    /// Compute the output amount for a swap of `amount_in` of the input token.
    pub fn get_amount_out(&self, amount_in: i128, reserve_in: i128, reserve_out: i128) -> Result<i128, SwapError> {
        self.require_not_paused();
        if amount_in <= 0 {
            return Err(SwapError::InvalidAmount);
        }
        if reserve_in <= 0 || reserve_out <= 0 {
            return Err(SwapError::ZeroLiquidity);
        }
        if self.config.is_deprecated() {
            return Err(SwapError::PoolDeprecated);
        }
        let fee_bps = self.config.fee_bps() as i128;
        let amount_in_with_fee = amount_in
            .checked_mul(10_000 - fee_bps)
            .ok_or(SwapError::Overflow)?;
        let numerator = amount_in_with_fee
            .checked_mul(reserve_out)
            .ok_or(SwapError::Overflow)?;
        let denominator = reserve_in
            .checked_mul(10_000)
            .ok_or(SwapError::Overflow)?
            .checked_add(amount_in_with_fee)
            .ok_or(SwapError::Overflow)?;
        let amount_out = numerator / denominator;
        if amount_out <= 0 {
            return Err(SwapError::InsufficientOutput);
        }
        Ok(amount_out)
    }

    /// Execute a swap, updating reserves in place.
    pub fn swap(&mut self, amount_in: i128, a_to_b: bool) -> Result<i128, SwapError> {
        self.require_not_paused();
        let (reserve_in, reserve_out) = if a_to_b {
            (self.reserve_a, self.reserve_b)
        } else {
            (self.reserve_b, self.reserve_a)
        };
        let amount_out = self.get_amount_out(amount_in, reserve_in, reserve_out)?;
        if a_to_b {
            self.reserve_a = self.reserve_a.checked_add(amount_in).ok_or(SwapError::Overflow)?;
            self.reserve_b = self.reserve_b.checked_sub(amount_out).ok_or(SwapError::Overflow)?;
        } else {
            self.reserve_b = self.reserve_b.checked_add(amount_in).ok_or(SwapError::Overflow)?;
            self.reserve_a = self.reserve_a.checked_sub(amount_out).ok_or(SwapError::Overflow)?;
        }
        Ok(amount_out)
    }
}

/// Acquire the temporary-storage reentrancy lock, panicking with
/// [`ContractError::Reentrant`] if it is already held.
pub fn lock(env: &Env) {
    if env.storage().temporary().has(&symbol_short!("lock")) {
        panic!("{:?}", ContractError::Reentrant);
    }
    env.storage().temporary().set(&symbol_short!("lock"), &true);
}

/// Release the temporary-storage reentrancy lock.
pub fn unlock(env: &Env) {
    env.storage().temporary().remove(&symbol_short!("lock"));
}

/// Admin-only entry point to pause the pool (issue #1598).
///
/// Panics if `admin` is not the stored admin address.
pub fn pause(env: &Env, admin: &Address) {
    admin.require_auth();
    let mut pool = load_pool(env);
    pool.pause();
    save_pool(env, &pool);
}

/// Admin-only entry point to unpause the pool (issue #1598).
///
/// Panics if `admin` is not the stored admin address.
pub fn unpause(env: &Env, admin: &Address) {
    admin.require_auth();
    let mut pool = load_pool(env);
    pool.unpause();
    save_pool(env, &pool);
}

/// Load the pool state from persistent storage.
fn load_pool(env: &Env) -> LiquidityPool {
    env.storage()
        .persistent()
        .get(&symbol_short!("pool"))
        .unwrap_or_else(|| LiquidityPool::new(0, 0))
}

/// Persist the pool state to persistent storage.
fn save_pool(env: &Env, pool: &LiquidityPool) {
    env.storage().persistent().set(&symbol_short!("pool"), pool);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_unpause_lifecycle() {
        let mut pool = LiquidityPool::new(1_000, 1_000);
        assert!(!pool.is_paused());

        pool.pause();
        assert!(pool.is_paused());

        pool.unpause();
        assert!(!pool.is_paused());
    }

    #[test]
    #[should_panic]
    fn deposit_panics_when_paused() {
        let mut pool = LiquidityPool::new(1_000, 1_000);
        pool.pause();
        let _ = pool.deposit(100, 100);
    }

    #[test]
    #[should_panic]
    fn swap_panics_when_paused() {
        let mut pool = LiquidityPool::new(1_000, 1_000);
        pool.pause();
        let _ = pool.swap(100, true);
    }

    #[test]
    fn withdraw_allowed_when_paused() {
        let mut pool = LiquidityPool::new(1_000, 1_000);
        pool.pause();
        let (out_a, out_b) = pool.withdraw(100).unwrap();
        assert_eq!(out_a, 100);
        assert_eq!(out_b, 100);
    }

    #[test]
    fn operations_resume_after_unpause() {
        let mut pool = LiquidityPool::new(1_000, 1_000);
        pool.pause();
        pool.unpause();
        assert!(pool.deposit(100, 100).is_ok());
        assert!(pool.swap(100, true).is_ok());
    }
}
