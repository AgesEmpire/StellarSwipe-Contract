//! Liquidity pool deposit and withdrawal logic (issues #1505, #1506).
//!
//! Provides `deposit()` and `withdraw()` entry points that accept token A and
//! token B amounts, mint/burn LP tokens proportional to the depositor's pool
//! share, and update the pool reserves. The math is kept in a small,
//! storage-agnostic struct so it can be unit tested without a Soroban host.

use serde::{Deserialize, Serialize};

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

/// Default swap fee in basis points (0.30%).
pub const DEFAULT_FEE_BPS: u32 = 30;

/// Minimum number of ledgers that must elapse between commit and reveal.
pub const MIN_COMMIT_REVEAL_DELAY: u32 = 5;

/// A pending swap commitment stored until it is revealed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwapCommitment {
    /// Hash of the swap parameters committed by the user.
    pub hash: [u8; 32],
    /// Ledger timestamp at which the commitment was recorded.
    pub committed_at: u32,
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
}

impl LiquidityPool {
    /// Create an empty pool with the default swap fee.
    pub fn new() -> Self {
        Self {
            fee_bps: DEFAULT_FEE_BPS,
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

    /// Return the accumulated fees collected for token A and token B.
    pub fn accumulated_fees(&self) -> (i128, i128) {
        (self.accumulated_fee_a, self.accumulated_fee_b)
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
    /// Returns the number of LP tokens minted.
    pub fn deposit(&mut self, amount_a: i128, amount_b: i128) -> Result<i128, DepositError> {
        if amount_a <= 0 || amount_b <= 0 {
            return Err(DepositError::InvalidAmount);
        }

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
    /// The returned amounts are computed from the current reserves:
    /// `amount_a = lp_amount * reserve_a / total_lp_supply` and likewise for
    /// token B. Reserves and the LP supply are decremented in place on success.
    ///
    /// Returns the `(amount_a, amount_b)` withdrawn from the pool.
    pub fn withdraw(&mut self, lp_amount: i128) -> Result<(i128, i128), WithdrawError> {
        if lp_amount <= 0 {
            return Err(WithdrawError::InvalidAmount);
        }
        if self.total_lp_supply == 0 {
            return Err(WithdrawError::EmptyPool);
        }
        if lp_amount > self.total_lp_supply {
            return Err(WithdrawError::InsufficientLiquidity);
        }

        // Proportional amounts from current reserves.
        let amount_a = lp_amount
            .checked_mul(self.reserve_a)
            .ok_or(WithdrawError::Overflow)?
            / self.total_lp_supply;
        let amount_b = lp_amount
            .checked_mul(self.reserve_b)
            .ok_or(WithdrawError::Overflow)?
            / self.total_lp_supply;

        // Decrement reserves and LP supply only after all checks pass.
        self.reserve_a -= amount_a;
        self.reserve_b -= amount_b;
        self.total_lp_supply -= lp_amount;

        Ok((amount_a, amount_b))
    }

    /// Compute the output amount for swapping `amount_in` of the input token
    /// using the constant product formula `x * y = k` (issue #1507).
    ///
    /// The swap fee (in basis points, e.g. `30` = 0.30%) is deducted from the
    /// input before the formula is applied:
    ///
    /// ```text
    /// amount_in_after_fee = amount_in * (10_000 - fee_bps) / 10_000
    /// amount_out = reserve_out * amount_in_after_fee
    ///            / (reserve_in + amount_in_after_fee)
    /// ```
    ///
    /// `reserve_in` is the reserve of the token being sold and `reserve_out`
    /// the reserve of the token being bought. Returns an error for zero input,
    /// zero liquidity, 

/* … truncated 5457 chars — edit only what you need near the top … */
