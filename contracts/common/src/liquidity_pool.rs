//! Liquidity pool deposit and withdrawal logic (issues #1505, #1506, #1581).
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

use serde::{Deserialize, Serialize};
use soroban_sdk::{symbol_short, Address, Env};

/// Temporary storage key used to hold the reentrancy lock flag.
const REENTRANCY_LOCK_KEY: &str = "reentrancy_lock";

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
}

/// Default swap fee in basis points (0.30%).
pub const DEFAULT_FEE_BPS: u32 = 30;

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
/// - bits 24..32: `flags` (u8 bitfield)
///
/// Packing these small values into one ledger entry reduces storage entry
/// count and the associated ledger read/write costs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackedPoolConfig {
    /// Raw packed representation.
    pub raw: u64,
}

impl PackedPoolConfig {
    /// Pack the given configuration values into a single `u64`.
    pub fn pack(fee_bps: u32, token_decimals: u8, flags: u8) -> Self {
        let raw = ((fee_bps as u64) & FEE_BPS_MASK) << FEE_BPS_SHIFT
            | ((token_decimals as u64) & TOKEN_DECIMALS_MASK) << TOKEN_DECIMALS_SHIFT
            | ((flags as u64) & FLAGS_MASK) << FLAGS_SHIFT;
        Self { raw }
    }

    /// Unpack the configuration values from the raw representation.
    pub fn unpack(&self) -> (u32, u8, u8) {
        let fee_bps = ((self.raw >> FEE_BPS_SHIFT) & FEE_BPS_MASK) as u32;
        let token_decimals = ((self.raw >> TOKEN_DECIMALS_SHIFT) & TOKEN_DECIMALS_MASK) as u8;
        let flags = ((self.raw >> FLAGS_SHIFT) & FLAGS_MASK) as u8;
        (fee_bps, token_decimals, flags)
    }

    /// Return the packed swap fee in basis points.
    pub fn fee_bps(&self) -> u32 {
        self.unpack().0
    }

    /// Return the packed token decimals.
    pub fn token_decimals(&self) -> u8 {
        self.unpack().1
    }

    /// Return the packed flags bitfield.
    pub fn flags(&self) -> u8 {
        self.unpack().2
    }

    /// Set the packed swap fee in basis points.
    pub fn set_fee_bps(&mut self, fee_bps: u32) {
        self.raw = (self.raw & !(FEE_BPS_MASK << FEE_BPS_SHIFT))
            | (((fee_bps as u64) & FEE_BPS_MASK) << FEE_BPS_SHIFT);
    }

    /// Set the packed token decimals.
    pub fn set_token_decimals(&mut self, token_decimals: u8) {
        self.raw = (self.raw & !(TOKEN_DECIMALS_MASK << TOKEN_DECIMALS_SHIFT))
            | (((token_decimals as u64) & TOKEN_DECIMALS_MASK) << TOKEN_DECIMALS_SHIFT);
    }

    /// Set the packed flags bitfield.
    pub fn set_flags(&mut self, flags: u8) {
        self.raw = (self.raw & !(FLAGS_MASK << FLAGS_SHIFT))
            | (((flags as u64) & FLAGS_MASK) << FLAGS_SHIFT);
    }

    /// Return whether the deprecated flag is set.
    pub fn is_deprecated(&self) -> bool {
        self.flags() & FLAG_DEPRECATED != 0
    }

    /// Set or clear the deprecated flag.
    pub fn set_deprecated(&mut self, deprecated: bool) {
        let mut flags = self.flags();
        if deprecated {
            flags |= FLAG_DEPRECATED;
        } else {
            flags &= !FLAG_DEPRECATED;
        }
        self.set_flags(flags);
    }
}

/// A pending swap commitment stored until it is revealed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwapCommitment {
    /// Hash of the swap parameters committed by the user.
    pub hash: [u8; 32],
    /// Ledger timestamp at which the commitment was recorded.
    pub committed_at: u32,

/// Default flash loan fee in basis points (0.09%).
pub const DEFAULT_FLASH_LOAN_FEE_BPS: u32 = 9;

/// Acquire the reentrancy lock in temporary storage.
///
/// Panics with [`ContractError::Reentrant`] if the lock is already held.
/// The flag is stored in Soroban temporary storage so it is automatically
/// discarded at the end of the transaction.
pub fn lock(env: &Env) {
    let key = symbol_short!("reentrancy_lock");
    if env.storage().temporary().has(&key) {
        panic!("{:?}", ContractError::Reentrant);
    }
    env.storage().temporary().set(&key, &true);
}

/// Release the reentrancy lock from temporary storage.
pub fn unlock(env: &Env) {
    let key = symbol_short!("reentrancy_lock");
    env.storage().temporary().remove(&key);
}

/// Pool reserves and LP token supply.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiquidityPool {
    /// Reserve of token A held by the pool.
    pub reserve_a: i128,
    /// Reserve of token B held by the pool.
    pub reserve_b: i128,
    /// Total supply of LP tokens outstanding.
    pub total_lp_supply: i128,
    /// Swap fee in basis points (e.g. `30` = 0.30%).
    pub fee_bps: u32,
    /// Accumulated swap fees collected for token A.
    pub accumulated_fee_a: i128,
    /// Accumulated swap fees collected for token B.
    pub accumulated_fee_b: i128,
    /// Whether the pool has been deprecated (issue #1581).
    pub deprecated: bool,
    /// Flash loan fee in basis points (e.g. `9` = 0.09%).
    pub flash_loan_fee_bps: u32,
}

impl LiquidityPool {
    /// Create an empty pool with the default swap fee.
    pub fn new() -> Self {
        Self {
            fee_bps: DEFAULT_FEE_BPS,
            flash_loan_fee_bps: DEFAULT_FLASH_LOAN_FEE_BPS,
            ..Self::default()
        }
    }

    /// Return the configured swap fee in basis points.
    pub fn fee_bps(&self) -> u32 {
        self.fee_bps
    }

    /// Set the swap fee in basis points. Admin-only at the contract layer;
    /// this storage-agnostic helper validates the value.
    pub fn set_fee_bps(&mut self, fee_bps: u32) -> Result<(), FeeError> {
        if fee_bps >= 10_000 {
            return Err(FeeError::InvalidFee);
        }
        self.fee_bps = fee_bps;
        Ok(())
    }

    /// Return the configured flash loan fee in basis points.
    pub fn flash_loan_fee_bps(&self) -> u32 {
        self.flash_loan_fee_bps
    }

    /// Set the flash loan fee in basis points. Admin-only at the contract
    /// layer; this storage-agnostic helper validates the value.
    pub fn set_flash_loan_fee_bps(&mut self, fee_bps: u32) -> Result<(), FeeError> {
        if fee_bps >= 10_000 {
            return Err(FeeError::InvalidFee);
        }
        self.flash_loan_fee_bps = fee_bps;
        Ok(())
    }

    /// Compute the flash loan fee owed for borrowing `amount`.
    pub fn flash_loan_fee(&self, amount: i128) -> Result<i128, FlashLoanError> {
        if amount <= 0 {
            return Err(FlashLoanError::InvalidAmount);
        }
        let fee = amount
            .checked_mul(self.flash_loan_fee_bps as i128)
            .ok_or(FlashLoanError::Overflow)?
            / 10_000;
        Ok(fee)
    }

    /// Return the accumulated fees collected for token A and token B.
    pub fn accumulated_fees(&self) -> (i128, i128) {
        (self.accumulated_fee_a, self.accumulated_fee_b)
    }

    /// Deprecate the pool (issue #1581). Admin-only at the contract layer.
    ///
    /// Once deprecated, new deposits and swaps are rejected while existing
    /// LPs may still withdraw or migrate their liquidity.
    pub fn deprecate(&mut self) {
        self.deprecated = true;
    }

    /// Return whether the pool has been deprecated.
    pub fn is_deprecated(&self) -> bool {
        self.deprecated
    }

    /// Pack the pool's configuration values (fee, token decimals, flags) into
    /// a single storage entry (issue #1582).
    pub fn packed_config(&self, token_decimals: u8) -> PackedPoolConfig {
        let mut flags = 0u8;
        if self.deprecated {
            flags |= FLAG_DEPRECATED;
        }
        PackedPoolConfig::pack(self.fee_bps, token_decimals, flags)
    }

    /// Restore the pool's configuration values from a packed storage entry
    /// (issue #1582).
    pub fn apply_packed_config(&mut self, config: &PackedPoolConfig) {
        let (fee_bps, _token_decimals, flags) = config.unpack();
        self.fee_bps = fee_bps;
        self.deprecated = flags & FLAG_DEPRECATED != 0;
    }

    /// Record a swap commitment hash together with the current ledger
    /// timestamp, preventing front-running via a commit-reveal scheme
    /// (issue #1580).
    pub fn commit(
        &self,
        hash: [u8; 32],
        ledger_timestamp: u32,
    ) -> Result<SwapCommitment, CommitRevealError> {
        if hash == [0u8; 32] {
            return Err(CommitRevealError::InvalidCommitment);
        }
        Ok(SwapCommitment {
            hash,
            committed_at: ledger_timestamp,
        })
    }

    /// Verify a revealed swap against its commitment and execute the swap.
    ///
    /// The revealed parameters are hashed and compared to the committed value;
    /// the reveal is rejected if the minimum delay has not elapsed since the
    /// commitment was recorded.
    pub fn reveal_and_swap(
        &mut self,
        commitment: &SwapCommitment,
        revealed_hash: [u8; 32],
        amount_in: i128,
        reserve_in: i128,
        reserve_out: i128,
        ledger_timestamp: u32,
    ) -> Result<i128, CommitRevealError> {
        if revealed_hash != commitment.hash {
            return Err(CommitRevealError::CommitmentMismatch);
        }
        if ledger_timestamp.saturating_sub(commitment.committed_at) < MIN_COMMIT_REVEAL_DELAY {
            return Err(CommitRevealError::RevealTooEarly);
        }
        self.get_amount_out(amount_in, reserve_in, reserve_out)
            .map_err(CommitRevealError::Swap)
    }

    /// Deposit `amount_a` of token A and `amount_b` of token B, minting LP
    /// tokens proportional to the depositor's share of the pool.
    ///
    /// For the first deposit the minted LP tokens equal the geometric mean of
    /// the two amounts (`sqrt(amount_a * amount_b)`), establishing the initial
    /// share. Subsequent deposits mint LP tokens proportional to the smaller
    /// of the two ratios relative to the existing reserves, so a depositor can
    /// never gain more than their fair share. Reserves and the LP supply are
    /// updated in place on success.
    ///
    /// Returns the number of LP tokens minte

        let minted = if self.total_lp_supply == 0 {
            // Initial deposit: LP tokens = sqrt(amount_a * amount_b).
            let product = amount_a
                .checked_mul(amount_b)
                .ok_or(DepositError::Overflow)?;
            integer_sqrt(product)
        } else {
            // Proportional mint: min(amount_a * supply / reserve_a,
            //                       amount_b * supply / reserve_b).
            let share_a = amount_a
                .checked_mul(self.total_lp_supply)
                .ok_or(DepositError::Overflow)?
                / self.reserve_a;
            let share_b = amount_b
                .checked_mul(self.total_lp_supply)
                .ok_or(DepositError::Overflow)?
                / self.reserve_b;
            share_a.min(share_b)
        };

        if minted <= 0 {
            return Err(DepositError::ZeroLiquidityMinted);
        }

        // Update reserves and LP supply only after all checks pass.
        self.reserve_a = self
            .reserve_a
            .checked_add(amount_a)
            .ok_or(DepositError::Overflow)?;
        self.reserve_b = self
            .reserve_b
            .checked_add(amount_b)
            .ok_or(DepositError::Overflow)?;
        self.total_lp_supply = self
            .total_lp_supply
            .checked_add(minted)
            .ok_or(DepositError::Overflow)?;

        Ok(minted)
    }

    /// Burn `lp_amount` LP tokens and withdraw the caller's proportional share
    /// of the pool reserves.
    ///
    /// The returned amo
