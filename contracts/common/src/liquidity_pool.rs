//! Liquidity pool deposit and withdrawal logic (issues #1505, #1506, #1586).
//!
//! Provides `deposit()` and `withdraw()` entry points that accept token A and
//! token B amounts, mint/burn LP tokens proportional to the depositor's pool
//! share, and update the pool reserves. The math is kept in a small,
//! storage-agnostic struct so it can be unit tested without a Soroban host.

use serde::{Deserialize, Serialize};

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

/// Default swap fee in basis points (0.30%).
pub const DEFAULT_FEE_BPS: u32 = 30;

/// Boost multiplier applied to reward accrual for locked positions, expressed
/// in basis points (2x = 20_000 bps).
pub const LOCK_BOOST_BPS: u32 = 20_000;

/// A time-based liquidity lock record (issue #1586).
///
/// Locked LP tokens are excluded from withdrawal until `unlock_ledger` is
/// reached, and earn a boosted reward multiplier while locked.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiquidityLock {
    /// Amount of LP tokens locked.
    pub amount: i128,
    /// Ledger sequence at which the lock expires.
    pub unlock_ledger: u32,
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
    /// Native decimal precision of token A (read from its contract).
    pub decimals_a: u32,
    /// Native decimal precision of token B (read from its contract).
    pub decimals_b: u32,
    /// Active liquidity lock record, if any (issue #1586).
    pub lock: Option<LiquidityLock>,
}

impl LiquidityPool {
    /// Create an empty pool with the default swap fee.
    pub fn new() -> Self {
        Self {
            fee_bps: DEFAULT_FEE_BPS,
            ..Self::default()
        }
    }

    /// Store the native decimal precisions of token A and token B at pool
    /// initialization (issue #1585).
    ///
    /// The decimals are read from each token contract by the caller and
    /// recorded here so all AMM calculations can normalize amounts to
    /// [`INTERNAL_DECIMALS`].
    pub fn set_token_decimals(&mut self, decimals_a: u32, decimals_b: u32) -> Result<(), DecimalError> {
        if decimals_a > INTERNAL_DECIMALS || decimals_b > INTERNAL_DECIMALS {
            return Err(DecimalError::UnsupportedDecimals);
        }
        self.decimals_a = decimals_a;
        self.decimals_b = decimals_b;
        Ok(())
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

    /// Return the accumulated fees collected for token A and token B.
    pub fn accumulated_fees(&self) -> (i128, i128) {
        (self.accumulated_fee_a, self.accumulated_fee_b)
    }

    /// Voluntarily lock `amount` LP tokens until `unlock_ledger` (issue #1586).
    ///
    /// The lock record is stored in the pool's persistent state. Locked LP
    /// tokens are excluded from withdrawal until the current ledger reaches
    /// `unlock_ledger`, and earn a boosted reward multiplier while locked.
    pub fn lock_liquidity(
        &mut self,
        amount: i128,
        unlock_ledger: u32,
        current_ledger: u32,
    ) -> Result<(), LockError> {
        if amount <= 0 {
            return Err(LockError::InvalidAmount);
        }
        if unlock_ledger <= current_ledger {
            return Err(LockError::InvalidUnlockLedger);
        }
        let existing = self.lock.map(|l| l.amount).unwrap_or(0);
        let total = existing.checked_add(amount).ok_or(LockError::Overflow)?;
        self.lock = Some(LiquidityLock {
            amount: total,
            unlock_ledger,
        });
        Ok(())
    }

    /// Return the amount of LP tokens currently locked at `current_ledger`.
    pub fn locked_amount(&self, current_ledger: u32) -> i128 {
        match self.lock {
            Some(lock) if current_ledger < lock.unlock_ledger => lock.amount,
            _ => 0,
        }
    }

    /// Return the reward boost multiplier in basis points for the current
    /// ledger. Locked positions earn [`LOCK_BOOST_BPS`]; unlocked positions
    /// earn the base multiplier (10_000 bps = 1x).
    pub fn reward_boost_bps(&self, current_ledger: u32) -> u32 {
        if self.locked_amount(current_ledger) > 0 {
            LOCK_BOOST_BPS
        } else {
            10_000
        }
    }

    /// Accrue rewards for `base_reward` at `current_ledger`, applying the
    /// boost multiplier for locked positions (issue #1586).
    pub fn accrue_reward(&self, base_reward: i128, current_ledger: u32) -> i128 {
        let boost = self.reward_boost_bps(current_ledger) as i128;
        base_reward.saturating_mul(boost) / 10_000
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
    /// Amounts are normalized to [`INTERNAL_DECIMALS`] before the AMM math so
    /// mixed-decimal pools (e.g. USDC 6 vs XLM 7) are handled correctly.
    ///
    /// Returns the number of LP tokens minted.
    pub fn deposit(&mut self, amount_a: i128, amount_b: i128) -> Result<i128, DepositError> {
        if amount_a <= 0 || amount_b <= 0 {
            return Err(DepositError::InvalidAmount);
        }

        let norm_a = normalize_amount(amount_a, self.decimals_a).ok_or(DepositError::Overflow)?;
        let norm_b = normalize_amount(amount_b, self.decimals_b).ok_or(DepositError::Overflow)?;
        let norm_reserve_a = normalize_amount(self.reserve_a, self.decimals_a).ok_or(DepositError::Overflow)?;
        let norm_reserve_b = normalize_amount(self.reserve_b, self.decimals_b).ok_or(DepositError::Overflow)?;

        let minted = if self.total_lp_supply == 0 {
            // Initial deposit: LP tokens = sqrt(amount_a * amount_b).
            let product = norm_a
                .checked_mul(norm_b)
                .ok_or(DepositError::Overflow)?;
            integer_sqrt(product)
        } else {
            // Proportional mint: min(amount_a * supply / reserve_a,
            //                       amount_b * supply / reserve_b).
            let share_a = norm_a
                .checked_mul(self.total_lp_supply)
                .ok_or(DepositError::Overflow)?
                / norm_reserve_a;
            let share_b = norm_b
                .checked_mul(self.total_lp_supply)
                .ok_or(DepositError::Overflow)?
                / norm_reserve_b;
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
    /// The returned amounts are comp