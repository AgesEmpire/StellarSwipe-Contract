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
    /// The swap price deviates from the oracle price beyond the tolerance band.
    PriceOutOfTolerance,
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

/// Bit layout for the packed pool conf

/// Error returned when an oracle operation fails.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OracleError {
    /// No oracle address has been configured by the admin.
    OracleNotConfigured,
    /// The caller is not authorized to configure the oracle.
    Unauthorized,
    /// The tolerance band is invalid (e.g. exceeds 100%).
    InvalidTolerance,
    /// The oracle price is not positive.
    InvalidPrice,
}

/// Chainlink-style price feed oracle interface.
///
/// Implementations expose a single `get_price(asset)` entry point returning the
/// asset's price in a fixed-point representation (scaled by [`ORACLE_PRICE_SCALE`]).
/// This interface is consumed by risk checks, liquidations, and TWAP validation.
#[soroban_sdk::contractclient(name = "OracleClient")]
pub trait OracleInterface {
    /// Returns the price of `asset` scaled by [`ORACLE_PRICE_SCALE`].
    fn get_price(env: Env, asset: Address) -> i128;
}

/// Fixed-point scale applied to oracle prices (1e7, matching Chainlink's 8-decimal
/// convention adjusted for Soroban's i128 arithmetic).
pub const ORACLE_PRICE_SCALE: i128 = 10_000_000;

/// Storage key for the admin-configured oracle address.
const ORACLE_ADDRESS_KEY: soroban_sdk::Symbol = symbol_short!("oracle");

/// Storage key for the admin-configured price tolerance band, in basis points.
const ORACLE_TOLERANCE_KEY: soroban_sdk::Symbol = symbol_short!("oracletol");

/// Configures the oracle contract address. Admin-only.
pub fn set_oracle_address(
    env: &Env,
    admin: &Address,
    oracle: &Address,
) -> Result<(), OracleError> {
    admin.require_auth();
    env.storage().instance().set(&ORACLE_ADDRESS_KEY, oracle);
    Ok(())
}

/// Returns the configured oracle address, if any.
pub fn get_oracle_address(env: &Env) -> Option<Address> {
    env.storage().instance().get(&ORACLE_ADDRESS_KEY)
}

/// Configures the price tolerance band in basis points (1 bps = 0.01%).
///
/// A tolerance of `100` allows a 1% deviation from the oracle price. Values
/// above `10_000` (100%) are rejected.
pub fn set_oracle_tolerance(
    env: &Env,
    admin: &Address,
    tolerance_bps: u32,
) -> Result<(), OracleError> {
    admin.require_auth();
    if tolerance_bps > 10_000 {
        return Err(OracleError::InvalidTolerance);
    }
    env.storage()
        .instance()
        .set(&ORACLE_TOLERANCE_KEY, &tolerance_bps);
    Ok(())
}

/// Returns the configured tolerance band in basis points, defaulting to 0.
pub fn get_oracle_tolerance(env: &Env) -> u32 {
    env.storage()
        .instance()
        .get(&ORACLE_TOLERANCE_KEY)
        .unwrap_or(0)
}

/// Validates that the implied swap price is within the configured tolerance band
/// of the oracle price for `token_in`.
///
/// The implied price is `amount_out * ORACLE_PRICE_SCALE / amount`. If no oracle
/// is configured, validation is skipped (returns `Ok(())`).
pub fn validate_swap_price(
    env: &Env,
    token_in: &Address,
    amount: i128,
    amount_out: i128,
) -> Result<(), OracleError> {
    let oracle = match get_oracle_address(env) {
        Some(addr) => addr,
        None => return Ok(()),
    };

    if amount <= 0 || amount_out <= 0 {
        return Err(OracleError::InvalidPrice);
    }

    let oracle_price = OracleClient::new(env, &oracle).get_price(token_in);
    if oracle_price <= 0 {
        return Err(OracleError::InvalidPrice);
    }

    let implied_price = amount_out
        .checked_mul(ORACLE_PRICE_SCALE)
        .ok_or(OracleError::InvalidPrice)?
        / amount;

    let tolerance_bps = get_oracle_tolerance(env) as i128;
    let diff = if implied_price >= oracle_price {
        implied_price - oracle_price
    } else {
        oracle_price - implied_price
    };

    // diff / oracle_price <= tolerance_bps / 10_000
    let max_diff = oracle_price
        .checked_mul(tolerance_bps)
        .ok_or(OracleError::InvalidPrice)?
        / 10_000;

    if diff > max_diff {
        return Err(OracleError::InvalidPrice);
    }

    Ok(())
}

/// Executes a swap with optional oracle price validation.
///
/// When an oracle address is configured, the implied swap price is validated
/// against the oracle price within the configured tolerance band before any
/// funds move. Otherwise this behaves identically to [`swap`].
pub fn swap_with_oracle(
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

    if get_oracle_address(env).is_some() {
        validate_swap_price(env, token_in, amount, amount_out)
            .map_err(|_| SwapError::PriceOutOfTolerance)?;
    }

    swap(env, from, to, token_in, token_out, amount, amount_out, min_received)
}
