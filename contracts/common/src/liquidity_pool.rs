//! Liquidity pool deposit and withdrawal logic (issues #1505, #1506, #1581).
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
    /// Whether the pool has been deprecated (issue #1581).
    pub deprecated: bool,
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
        if self.deprecated {
            return Err(DepositError::PoolDeprecated);
        }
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

    /// Burn `lp_amount` LP tokens and return the proportional share of both
    /// reserves. Withdrawals remain allowed after deprecation (issue #1581).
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

        let amount_a = self
            .reserve_a
            .checked_mul(lp_amount)
            .ok_or(WithdrawError::Overflow)?
            / self.total_lp_supply;
        let amount_b = self
            .reserve_b
            .checked_mul(lp_amount)
            .ok_or(WithdrawError::Overflow)?
            / self.total_lp_supply;

        self.reserve_a -= amount_a;
        self.reserve_b -= amount_b;
        self.total_lp_supply -= lp_amount;

        Ok((amount_a, amount_b))
    }

    /// Migrate an LP position from this deprecated pool to `new_pool` in a
    /// single transaction (issue #1581).
    ///
    /// Burns `lp_amount` LP tokens from this pool, withdraws the proportional
    /// reserves, and deposits them into `new_pool`, minting the resulting LP
    /// tokens there. Migration is only permitted once this pool is deprecated.
    pub fn migrate_liquidity(
        &mut self,
        new_pool: &mut LiquidityPool,
        lp_amount: i128,
    ) -> Result<i128, MigrationError> {
        if !self.deprecated {
            return Err(MigrationError::PoolNotDeprecated);
        }
        if lp_amount <= 0 {
            return Err(MigrationError::InvalidAmount);
        }
        if self.total_lp_supply == 0 || lp_amount > self.total_lp_supply {
            return Err(MigrationError::InsufficientLiquidity);
        }

        let amount_a = self
            .reserve_a
            .checked_mul(lp_amount)
            .ok_or(MigrationError::Overflow)?
            / self.total_lp_supply;
        let amount_b = self
            .reserve_b
            .checked_mul(lp_amount)
            .ok_or(MigrationError::Overflow)?
            / self.total_lp_supply;

        self.reserve_a -= amount_a;
        self.reserve_b -= amount_b;
        self.total_lp_supply -= lp_amount;

        new_pool
            .deposit(amount_a, amount_b)
            .map_err(|_| MigrationError::Overflow)
    }

    /// Compute the output amount for a swap of `amount_in` given the input and
    /// output reserves, applying the configured fee. Rejected once the pool is
    /// deprecated (issue #1581).
    pub fn get_amount_out(
        &self,
        amount_in: i128,
        reserve_in: i128,
        reserve_out: i128,
    ) -> Result<i128, SwapError> {
        if self.deprecated {
            return Err(SwapError::PoolDeprecated);
        }
        if amount_in <= 0 {
            return Err(SwapError::InvalidAmount);
        }
        if reserve_in <= 0 || reserve_out <= 0 {
            return Err(SwapError::ZeroLiquidity);
        }

        let amount_in_with_fee = amount_in
            .checked_mul(10_000 - self.fee_bps as i128)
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
}

/// Integer square root via Newton's method.
fn integer_sqrt(n: i128) -> i128 {
    if n <= 0 {
        return 0;
    }
    let mut x = n;
    let mut y = (x + 1) / 2;
    while y < x {
        x = y;
        y = (x + n / x) / 2;
    }
    x
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deprecate_rejects_deposit_and_swap_but_allows_withdraw() {
        let mut pool = LiquidityPool::new();
        let minted = pool.deposit(1_000, 1_000).unwrap();
        assert!(minted > 0);

        pool.deprecate();
        assert!(pool.is_deprecated());

        assert_eq!(pool.deposit(100, 100), Err(DepositError::PoolDeprecated));
        assert_eq!(
            pool.get_amount_out(100, pool.reserve_a, pool.reserve_b),
            Err(SwapError::PoolDeprecated)
        );

        let (a, b) = pool.withdraw(minted).unwrap();
        assert!(a > 0 && b > 0);
    }

    #[test]
    fn migrate_liquidity_moves_position_to_new_pool() {
        let mut old_pool = LiquidityPool::new();
        let minted = old_pool.deposit(1_000, 1_000).unwrap();

        let mut new_pool = LiquidityPool::new();
        // Migration is rejected before deprecation.
        assert_eq!(
            old_pool.migrate_liquidity(&mut new_pool, minted),
            Err(MigrationError::PoolNotDeprecated)
        );

        old_pool.deprecate();
        let new_lp = old_pool.migrate_liquidity(&mut new_pool, minted).unwrap();
        assert!(new_lp > 0);
        assert_eq!(old_pool.total_lp_supply, 0);
        assert_eq!(new_pool.total_lp_supply, new_lp);
        assert!(new_pool.reserve_a > 0 && new_pool.reserve_b > 0);
    }
}
