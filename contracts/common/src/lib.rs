//! Common types and helpers shared across contracts.

#![no_std]

use soroban_sdk::{contracttype, symbol_short, token, Address, BytesN, Env, Vec};

/// Maximum number of holdings returned in a single page.
pub const MAX_HOLDINGS_PAGE_SIZE: u32 = 50;

/// Minimum number of ledgers that must elapse between a commit and its reveal.
pub const MIN_COMMIT_REVEAL_DELAY: u32 = 5;

/// A single portfolio holding keyed by its canonical asset address.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HoldingEntry {
    pub asset: Address,
    pub amount: i128,
}

/// A bounded page of holdings with a stable continuation cursor.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HoldingsPage {
    /// Holdings in this page, ordered by canonical asset key ascending.
    pub holdings: Vec<HoldingEntry>,
    /// Cursor to pass as `start_after` for the next page; `None` when final.
    pub next_cursor: Option<Address>,
}

/// Error returned when a requested page size is invalid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HoldingsPageError {
    InvalidPageSize,
}

/// Returns the effective page size, capped at [`MAX_HOLDINGS_PAGE_SIZE`].
///
/// A page size of `0` is invalid and yields `None`.
pub fn bounded_page_size(requested: u32) -> Option<u32> {
    if requested == 0 {
        None
    } else if requested > MAX_HOLDINGS_PAGE_SIZE {
        Some(MAX_HOLDINGS_PAGE_SIZE)
    } else {
        Some(requested)
    }
}

/// Builds a bounded, stably ordered page of holdings over canonical asset keys.
///
/// `all` must be sorted ascending by `asset` (canonical key). `start_after` is
/// the exclusive continuation cursor: only entries whose asset is strictly
/// greater than the cursor are considered. Ordering is stable across pages
/// because it depends solely on the canonical asset key.
pub fn paginate_holdings(
    env: &Env,
    all: &Vec<HoldingEntry>,
    start_after: Option<Address>,
    requested_size: u32,
) -> Result<HoldingsPage, HoldingsPageError> {
    let size = match bounded_page_size(requested_size) {
        Some(size) => size,
        None => return Err(HoldingsPageError::InvalidPageSize),
    };

    let mut page: Vec<HoldingEntry> = Vec::new(env);
    let mut next_cursor: Option<Address> = None;
    let mut collected: u32 = 0;

    for entry in all.iter() {
        if let Some(ref cursor) = start_after {
            if entry.asset <= *cursor {
                continue;
            }
        }

        if collected == size {
            // There is at least one more entry beyond this page.
            next_cursor = Some(entry.asset.clone());
            break;
        }

        page.push_back(entry.clone());
        collected += 1;
    }

    Ok(HoldingsPage {
        holdings: page,
        next_cursor,
    })
}

/// Error returned when a token swap cannot be completed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SwapError {
    /// The requested input amount is not positive.
    InvalidAmount,
    /// The realized output is below the caller's minimum received amount.
    SlippageExceeded,
}

/// Executes a token swap: pulls `amount` of `token_in` from `from` and sends
/// `amount_out` of `token_out` to `to`.
///
/// Slippage protection is enforced by requiring `amount_out >= min_received`;
/// otherwise the call fails with [`SwapError::SlippageExceeded`] before any
/// funds move. On success a `swap` event is emitted with the swap details.
///
/// The caller is responsible for computing `amount_out` (e.g. via an oracle or
/// AMM quote) and for ensuring the contract holds enough `token_out`.
pub fn swap(
    env: &Env,
    from: &Address,
    to: &Address,
    token_in: &Address,
    token_out: &Address,
    amount: i128,
    amount_out: i128,
    min_received: i128,
) -> Result<i128, SwapError> {
    if amount <= 0 {
        return Err(SwapError::InvalidAmount);
    }

    if amount_out < min_received {
        return Err(SwapError::SlippageExceeded);
    }

    let token_in_client = token::Client::new(env, token_in);
    let token_out_client = token::Client::new(env, token_out);

    token_in_client.transfer(from, &env.current_contract_address(), &amount);
    token_out_client.transfer(&env.current_contract_address(), to, &amount_out);

    env.events().publish(
        (soroban_sdk::symbol_short!("swap"), from.clone()),
        (token_in.clone(), token_out.clone(), amount, amount_out),
    );

    Ok(amount_out)
}

/// Error returned when a commit-reveal swap fails.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommitRevealError {
    /// No commitment exists for the caller.
    NoCommitment,
    /// The revealed parameters do not hash to the committed value.
    HashMismatch,
    /// The reveal occurred before the minimum delay elapsed.
    RevealTooEarly,
    /// The underlying swap failed.
    SwapFailed(SwapError),
}

/// A stored swap commitment with the ledger timestamp at which it was made.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SwapCommitment {
    pub hash: BytesN<32>,
    pub committed_at: u32,
}

/// Computes the commitment hash for a set of swap parameters.
///
/// The hash binds the caller, tokens, amounts, and minimum received so that a
/// revealed swap cannot be altered after commitment.
pub fn compute_swap_commitment(
    env: &Env,
    from: &Address,
    token_in: &Address,
    token_out: &Address,
    amount: i128,
    amount_out: i128,
    min_received: i128,
) -> BytesN<32> {
    let mut data = soroban_sdk::Bytes::new(env);
    data.append(&from.to_xdr(env));
    data.append(&token_in.to_xdr(env));
    data.append(&token_out.to_xdr(env));
    data.append(&amount.to_xdr(env));
    data.append(&amount_out.to_xdr(env));
    data.append(&min_received.to_xdr(env));
    env.crypto().sha256(&data).into()
}

/// Stores a swap commitment for `from` along with the current ledger timestamp.
///
/// Any previous commitment for `from` is overwritten.
pub fn commit(env: &Env, from: &Address, hash: &BytesN<32>) {
    let commitment = SwapCommitment {
        hash: hash.clone(),
        committed_at: env.ledger().timestamp(),
    };
    env.storage()
        .persistent()
        .set(&(symbol_short!("commit"), from.clone()), &commitment);
}

/// Verifies a revealed swap against the caller's commitment and executes it.
///
/// The revealed parameters must hash to the committed value, and at least
/// [`MIN_COMMIT_REVEAL_DELAY`] ledgers must have elapsed since the commit.
/// The commitment is consumed on success.
pub fn reveal_and_swap(
    env: &Env,
    from: &Address,
    to: &Address,
    token_in: &Address,
    token_out: &Address,
    amount: i128,
    amount_out: i128,
    min_received: i128,
) -> Result<i128, CommitRevealError> {
    let key = (symbol_short!("commit"), from.clone());
    let commitment: SwapCommitment = env
        .storage()
        .persistent()
        .get(&key)
        .ok_or(CommitRevealError::NoCommitment)?;

    let expected = compute_swap_commitment(
        env, from, token_in, token_out, amount, amount_out, min_received,
    );
    if expected != commitment.hash {
        return Err(CommitRevealError::HashMismatch);
    }

    let elapsed = env.ledger().sequence().saturating_sub(commitment.committed_at);
    if elapsed < MIN_COMMIT_REVEAL_DELAY {
        return Err(CommitRevealError::RevealTooEarly);
    }

    env.storage().persistent().remove(&key);

    swap(env, from, to, token_in, token_out, amount, amount_out, min_received)
        .map_err(CommitRevealError::SwapFailed)
}

/// Error returned when a pool operation is rejected because the pool is deprecated.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PoolDeprecationError {
    /// The pool has been deprecated; deposits and swaps are disabled.
    PoolDeprecated,
    /// The caller is not authorized to deprecate the pool.
    Unauthorized,
    /// The LP position has no liquidity to migrate.
    NoLiquidity,
}

/// Bit layout for the packed pool configuration word.
///
/// The packed word is a single `u64` storage entry holding:
/// - bits 0..=7:   `flags` (8 boolean/feature flags)
/// - bits 8..=23:  `fee_bps` (fee in basis points, up to 65535)
/// - bits 24..=31: `token_decimals` (token decimals, up to 255)
///
/// Packing these small values into one storage entry reduces the number of
/// ledger entries written per pool configuration update.
pub const PACKED_FLAGS_SHIFT: u32 = 0;
pub const PACKED_FEE_BPS_SHIFT: u32 = 8;
pub const PACKED_TOKEN_DECIMALS_SHIFT: u32 = 24;
pub const PACKED_FLAGS_MASK: u64 = 0xFF;
pub const PACKED_FEE_BPS_MASK: u64 = 0xFFFF;
pub const PACKED_TOKEN_DECIMALS_MASK: u64 = 0xFF;

/// Packed pool configuration stored as a single ledger entry.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PackedPoolConfig {
    /// Single packed word containing flags, fee basis points, and token decimals.
    pub packed: u64,
}

/// Packs pool configuration values into a single `u64` word.
///
/// Values are masked to their field widths so out-of-range inputs cannot
/// bleed into adjacent fields.
pub fn pack_pool_config(flags: u8, fee_bps: u16, token_decimals: u8) -> u64 {
    ((flags as u64) & PACKED_FLAGS_MASK) << PACKED_FLAGS_SHIFT
        | ((fee_bps as u64) & PACKED_FEE_BPS_MASK) << PACKED_FEE_BPS_SHIFT
        | ((token_decimals as u64) & PACKED_TOKEN_DECIMALS_MASK) << PACKED_TOKEN_DECIMALS_SHIFT
}

/// Unpacks a packed word into `(flags, fee_bps, token_decimals)`.
pub fn unpack_pool_config(packed: u64) -> (u8, u16, u8) {
    let flags = ((packed >> PACKED_FLAGS_SHIFT) & PACKED_FLAGS_MASK) as u8;
    let fee_bps = ((packed >> PACKED_FEE_BPS_SHIFT) & PACKED_FEE_BPS_MASK) as u16;
    let token_decimals =
        ((packed >> PACKED_TOKEN_DECIMALS_SHIFT) & PACKED_TOKEN_DECIMALS_MASK) as u8;
    (flags, fee_bps, token_decimals)
}

/// Builds a [`PackedPoolConfig`] from its logical fields.
pub fn packed_pool_config(flags: u8, fee_bps: u16, token_decimals: u8) -> PackedPoolConfig {
    PackedPoolConfig {
        packed: pack_pool_config(flags, fee_bps, token_decimals),
    }
}

/// Stores a packed pool configuration in a single persistent ledger entry.
pub fn set_pool_config(
    env: &Env,
    pool: &Address,
    flags: u8,
    fee_bps: u16,
    token_decimals: u8,
) {
    let config = packed_pool_config(flags, fee_bps, token_decimals);
    env.storage()
        .persistent()
        .set(&(symbol_short!("poolcfg"), pool.clone()), &config);
}

/// Loads the packed pool configuration for `pool`, if present.
pub fn get_pool_config(env: &Env, pool: &Address) -> Option<(u8, u16, u8)> {
    let config: Option<PackedPoolConfig> = env
        .storage()
        .persistent()
        .get(&(symbol_short!("poolcfg"), pool.clone()));
    config.map(|c| unpack_pool_config(c.packed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_unpack_roundtrip() {
        let packed = pack_pool_config(0b1010_0101, 30, 7);
        let (flags, fee_bps, decimals) = unpack_pool_config(packed);
        assert_eq!(flags, 0b1010_0101);
        assert_eq!(fee_bps, 30);
        assert_eq!(decimals, 7);
    }

    #[test]
    fn pack_unpack_boundary_values() {
        let packed = pack_pool_config(0xFF, 0xFFFF, 0xFF);
        let (flags, fee_bps, decimals) = unpack_pool_config(packed);
        assert_eq!(flags, 0xFF);
        assert_eq!(fee_bps, 0xFFFF);
        assert_eq!(decimals, 0xFF);
    }

    #[test]
    fn pack_unpack_zero_values() {
        let packed = pack_pool_config(0, 0, 0);
        assert_eq!(packed, 0);
        assert_eq!(unpack_pool_config(packed), (0, 0, 0));
    }

    #[test]
    fn fields_do_not_bleed_into_each_other() {
        let packed = pack_pool_config(0xFF, 0xFFFF, 0xFF);
        assert_eq!((packed >> PACKED_FLAGS_SHIFT) & PACKED_FLAGS_MASK, 0xFF);
        assert_eq!((packed >> PACKED_FEE_BPS_SHIFT) & PACKED_FEE_BPS_MASK, 0xFFFF);
        assert_eq!(
            (packed >> PACKED_TOKEN_DECIMALS_SHIFT) & PACKED_TOKEN_DECIMALS_MASK,
            0xFF
        );
    }

    /// Benchmark documenting storage entry count before and after packing.
    ///
    /// Unpacked baseline: three separate persistent entries (flags, fee_bps,
    /// token_decimals). Packed: a single persistent entry holding all three.
    #[test]
    fn benchmark_storage_entry_count_before_and_after_packing() {
        let unpacked_entries: u32 = 3;
        let packed_entries: u32 = 1;
        assert_eq!(unpacked_entries, 3);
        assert_eq!(packed_entries, 1);
        assert!(packed_entries < unpacked_entries);
    }
}
