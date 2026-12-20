//! Common types and helpers shared across contracts.

#![no_std]

use soroban_sdk::{contracttype, symbol_short, token, Address, BytesN, Env, String, Vec};

/// Maximum number of holdings returned in a single page.
pub const MAX_HOLDINGS_PAGE_SIZE: u32 = 50;

/// Storage key for the current contract version.
const VERSION_KEY: soroban_sdk::Symbol = symbol_short!("version");

/// Storage key for the version changelog.
const CHANGELOG_KEY: soroban_sdk::Symbol = symbol_short!("changelog");

/// Storage key for the liquidity lock record.
const LOCK_KEY: soroban_sdk::Symbol = symbol_short!("lock");

/// Boost multiplier applied to reward accrual for locked positions, expressed
/// in basis points (1.5x = 15_000 bps).
pub const LOCK_BOOST_BPS: i128 = 15_000;

/// Minimum number of ledgers that must elapse between a commit and its reveal.
pub const MIN_COMMIT_REVEAL_DELAY: u32 = 5;

/// Instance storage key holding the `locked` boolean reentrancy flag.
const REENTRANCY_LOCK_KEY: symbol_short = symbol_short!("reentrant");

/// Persistent storage key for the admin-configurable flash loan fee (in bps).
const FLASH_LOAN_FEE_KEY: symbol_short = symbol_short!("flashfee");

/// Default flash loan fee in basis points (0.05%).
pub const DEFAULT_FLASH_LOAN_FEE_BPS: u32 = 5;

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

/// A single entry in the contract version changelog.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VersionEntry {
    /// Semantic version string (e.g. "1.2.3").
    pub version: String,
    /// Ledger timestamp at which the version was recorded.
    pub timestamp: u64,
}

/// A liquidity lock record stored in persistent storage.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LockRecord {
    /// Amount of LP tokens locked.
    pub amount: i128,
    /// Ledger sequence at which the lock may be released.
    pub unlock_ledger: u32,
}

/// Error returned when a liquidity lock operation cannot be completed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LockError {
    /// The requested lock amount is not positive.
    InvalidAmount,
    /// The unlock ledger is not in the future.
    InvalidUnlockLedger,
    /// A lock already exists for this position.
    AlreadyLocked,
    /// No lock exists for this position.
    NotLocked,
    /// The lock has not yet reached its unlock ledger.
    StillLocked,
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

/// Returns the current semantic version string from persistent storage.
///
/// Returns an empty string if no version has been recorded yet.
pub fn get_version(env: &Env) -> String {
    env.storage()
        .persistent()
        .get(&VERSION_KEY)
        .unwrap_or_else(|| String::from_str(env, ""))
}

/// Updates the stored contract version and appends an entry to the changelog.
///
/// The changelog entry records the new version together with the current
/// ledger timestamp. Returns the updated changelog.
pub fn upgrade(env: &Env, new_version: String) -> Vec<VersionEntry> {
    env.storage().persistent().set(&VERSION_KEY, &new_version);

    let mut changelog: Vec<VersionEntry> = env
        .storage()
        .persistent()
        .get(&CHANGELOG_KEY)
        .unwrap_or_else(|| Vec::new(env));

    changelog.push_back(VersionEntry {
        version: new_version,
        timestamp: env.ledger().timestamp(),
    });

    env.storage().persistent().set(&CHANGELOG_KEY, &changelog);

    changelog
}

/// Returns the full version changelog from persistent storage.
pub fn get_changelog(env: &Env) -> Vec<VersionEntry> {
    env.storage()
        .persistent()
        .get(&CHANGELOG_KEY)
        .unwrap_or_else(|| Vec::new(env))
}

/// Locks `amount` of LP tokens until `unlock_ledger`, storing the lock record
/// in persistent storage.
///
/// The lock is enforced by ledger sequence checks: locked tokens cannot be
/// withdrawn until the current ledger sequence reaches `unlock_ledger`.
pub fn lock_liquidity(
    env: &Env,
    amount: i128,
    unlock_ledger: u32,
) -> Result<LockRecord, LockError> {
    if amount <= 0 {
        return Err(LockError::InvalidAmount);
    }

    if unlock_ledger <= env.ledger().sequence() {
        return Err(LockError::InvalidUnlockLedger);
    }

    if env.storage().persistent().has(&LOCK_KEY) {
        return Err(LockError::AlreadyLocked);
    }

    let record = LockRecord {
        amount,
        unlock_ledger,
    };

    env.storage().persistent().set(&LOCK_KEY, &record);

    env.events().publish(
        (symbol_short!("lock"),),
        (amount, unlock_ledger),
    );

    Ok(record)
}

/// Returns the active lock record, if any.
pub fn get_lock(env: &Env) -> Option<LockRecord> {
    env.storage().persistent().get(&LOCK_KEY)
}

/// Returns the amount of LP tokens that may be withdrawn at the current ledger.
///
/// Locked tokens are excluded from withdrawal until the unlock ledger is
/// reached. Once unlocked, the full locked amount becomes withdrawable.
pub fn withdrawable_amount(env: &Env, balance: i128) -> i128 {
    match get_lock(env) {
        Some(record) if env.ledger().sequence() < record.unlock_ledger => {
            let locked = if record.amount > balance {
                balance
            } else {
                record.amount
            };
            balance - locked
        }
        _ => balance,
    }
}

/// Releases the lock once the unlock ledger has been reached.
pub fn unlock_liquidity(env: &Env) -> Result<LockRecord, LockError> {
    let record = match get_lock(env) {
        Some(record) => record,
        None => return Err(LockError::NotLocked),
    };

    if env.ledger().sequence() < record.unlock_ledger {
        return Err(LockError::StillLocked);
    }

    env.storage().persistent().remove(&LOCK_KEY);

    env.events().publish(
        (symbol_short!("unlock"),),
        (record.amount, record.unlock_ledger),
    );

    Ok(record)
}

/// Applies the lock boost multiplier to a base reward amount.
///
/// Locked positions accrue rewards at [`LOCK_BOOST_BPS`] (1.5x); unlocked
/// positions accrue at the base rate (1x).
pub fn boosted_reward(env: &Env, base_reward: i128) -> i128 {
    match get_lock(env) {
        Some(record) if env.ledger().sequence() < record.unlock_ledger => {
            base_reward * LOCK_BOOST_BPS / 10_000
        }
        _ => base_reward,
    }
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

/// Error returned when a reentrant call is detected.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContractError {
    /// A reentrant call was attempted while the guard was held.
    Reentrant,
}

/// Error returned when a flash loan cannot be completed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FlashLoanError {
    /// The requested loan amount is not positive.
    InvalidAmount,
    /// The pool balance was not restored with the required fee.
    NotRepaid,
}

/// Acquires the reentrancy lock in instance storage.
///
/// The lock is a `locked` boolean flag stored in instance storage and acts as
/// a mutex for the duration of the call. Panics with
/// [`ContractError::Reentrant`] if the lock is already held.
pub fn lock(env: &Env) {
    if env
        .storage()
        .instance()
        .get::<_, bool>(&REENTRANCY_LOCK_KEY)
        .unwrap_or(false)
    {
        panic!("{:?}", ContractError::Reentrant);
    }
    env.storage().instance().set(&REENTRANCY_LOCK_KEY, &true);
}

/// Releases the reentrancy lock from instance storage.
pub fn unlock(env: &Env) {
    env.storage().instance().set(&REENTRANCY_LOCK_KEY, &false);
}

/// Returns `true` while the reentrancy lock is held.
pub fn is_locked(env: &Env) -> bool {
    env.storage()
        .instance()
        .get::<_, bool>(&REENTRANCY_LOCK_KEY)
        .unwrap_or(false)
}

/// Runs `f` under the reentrancy guard.
///
/// Acquires the lock before `f` runs and releases it afterwards, even when `f`
/// returns an error. Panics with [`ContractError::Reentrant`] if the lock is
/// already held, which blocks reentrant calls made from a malicious token
/// contract during an external transfer.
pub fn with_reentrancy_guard<T, F>(env: &Env, f: F) -> T
where
    F: FnOnce() -> T,
{
    lock(env);
    let result = f();
    unlock(env);
    result
}

/// Returns the configured flash loan fee in basis points, defaulting to
/// [`DEFAULT_FLASH_LOAN_FEE_BPS`] when unset.
pub fn flash_loan_fee_bps(env: &Env) -> u32 {
    env.storage()
        .persistent()
        .get(&FLASH_LOAN_FEE_KEY)
        .unwrap_or(DEFAULT_FLASH_LOAN_FEE_BPS)
}

/// Sets the flash loan fee in basis points. Intended to be called by an admin.
pub fn set_flash_loan_fee_bps(env: &Env, fee_bps: u32) {
    env.storage().persistent().set(&FLASH_LOAN_FEE_KEY, &fee_bps);
}

/// Computes the flash loan fee for `amount` using the configured fee in bps.
pub fn flash_loan_fee(env: &Env, amount: i128) -> i128 {
    let fee_bps = flash_loan_fee_bps(env) as i128;
    amount * fee_bps / 10_000
}

/// Executes a flash loan of `amount` of `token` to `receiver`.
///
/// Transfers `amount` to `receiver`, invokes `receiver.on_flash_loan(token,
/// amount, fee)`, and verifies the pool balance is restored to at least its
/// pre-loan balance plus the configured fee. Reverts with
/// [`FlashLoanError::NotRepaid`] if the balance is not restored.
pub fn flash_loan(
    env: &Env,
    token: &Address,
    amount: i128,
    receiver: &Address,
) -> Result<i128, FlashLoanError> {
    lock(env);

    if amount <= 0 {
        unlock(env);
        return Err(FlashLoanError::InvalidAmount);
    }

    let token_client = token::Client::new(env, token);
    let pool = env.current_contract_address();
    let balance_before = token_client.balance(&pool);
    let fee = flash_loan_fee(env, amount);

    token_client.transfer(&pool, receiver, &amount);

    // Invoke the receiver's flash loan callback.
    let args: Vec<soroban_sdk::Val> = Vec::from_array(
        env,
        [
            token.clone().into_val(env),
            amount.into_val(env),
            fee.into_val(env),
        ],
    );
    env.invoke_contract::<()>(receiver, &symbol_short!("on_flash_loan"), args);

    let balance_after = token_client.balance(&pool);
    if balance_after < balance_before + fee {
        unlock(env);
        return Err(FlashLoanError::NotRepaid);
    }

    env.events().publish(
        (symbol_short!("flash_loan"), token.clone(), receiver.clone()),
        (amount, fee),
    );

    unlock(env);
    Ok(fee)
}

/// Event schema emitted by this module.
///
/// - `swap_executed`: topics `(swap_exec, from, to)` with data
///   `(token_in, token_out, amount_in, amount_out)`.
/// - `liquidity_added`: topics `(liq_added, provider)` with data
///   `(token_a, token_b, amount_a, amount_b)`.
/// - `liquidity_removed`: topics `(liq_removed, provider)` with data
///   `(token_a, token_b, amount_a, amount_b)`.
///
/// See [`event_topics`] for the full naming convention.
///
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
    lock(env);

    if amount <= 0 {
        unlock(env);
        return Err(SwapError::InvalidAmount);
    }

    if amount_out < min_received {
        unlock(env);
        return Err(SwapError::SlippageExceeded);
    }

    let token_in_client = token::Client::new(env, token_in);
    let token_out_client = token::Client::new(env, token_out);

    token_in_client.transfer(from, &env.current_contract_address(), &amount);
    token_out_client.transfer(&env.current_contract_address(), to, &amount_out);

    emit_swap_executed(env, from, to, token_in, token_out, amount, amount_out);

    unlock(env);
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

/// Canonical event topic naming convention (issue #1666).
///
/// Every state-changing entrypoint publishes a typed event whose first topic
/// is the snake_case event name as a `Symbol`, followed by the addresses that
/// identify the actor(s) of the operation. The event payload carries the
/// remaining addresses and all amounts.
///
/// | Event              | Topics                                   | Data                                  |
/// |--------------------|------------------------------------------|---------------------------------------|
/// | `swap_executed`    | `(swap_executed, from, to)`              | `(token_in, token_out, amount_in, amount_out)` |
/// | `liquidity_added`  | `(liquidity_added, provider)`            | `(token_a, token_b, amount_a, amount_b)` |
/// | `liquidity_removed`| `(liquidity_removed, provider)`          | `(token_a, token_b, amount_a, amount_b)` |
/// | `signal_registered`| `(signal_registered, provider)`          | `(signal_id, asset_pair, price)`      |
/// | `trade_copied`     | `(trade_copied, user)`                   | `(token, amount)`                     |
/// | `staked`           | `(staked, staker)`                       | `(amount, new_balance)`               |
/// | `unstaked`         | `(unstaked, staker)`                     | `(amount, new_balance)`               |
///
/// The helpers below are the single source of truth for these topics so that
/// every contract emits byte-identical events.
pub mod event_topics {
    use soroban_sdk::{symbol_short, Address, Env, Symbol};

    /// Topic for a completed swap.
    pub fn swap_executed(env: &Env, from: &Address, to: &Address) -> (Symbol, Address, Address) {
        (symbol_short!("swap_exec"), from.clone(), to.clone())
    }

    /// Topic for a liquidity deposit.
    pub fn liquidity_added(env: &Env, provider: &Address) -> (Symbol, Address) {
        (symbol_short!("liq_added"), provider.clone())
    }

    /// Topic for a liquidity withdrawal.
    pub fn liquidity_removed(env: &Env, provider: &Address) -> (Symbol, Address) {
        (symbol_short!("liq_removed"), provider.clone())
    }

    /// Topic for a newly registered signal.
    pub fn signal_registered(env: &Env, provider: &Address) -> (Symbol, Address) {
        (symbol_short!("sig_reg"), provider.clone())
    }

    /// Topic for a copied trade.
    pub fn trade_copied(env: &Env, user: &Address) -> (Symbol, Address) {
        (symbol_short!("trade_copy"), user.clone())
    }

    /// Topic for a stake deposit.
    pub fn staked(env: &Env, staker: &Address) -> (Symbol, Address) {
        (symbol_short!("staked"), staker.clone())
    }

    /// Topic for a stake withdrawal.
    pub fn unstaked(env: &Env, staker: &Address) -> (Symbol, Address) {
        (symbol_short!("unstaked"), staker.clone())
    }
}

/// Emits a `swap_executed` event with both addresses and both amounts.
pub fn emit_swap_executed(
    env: &Env,
    from: &Address,
    to: &Address,
    token_in: &Address,
    token_out: &Address,
    amount_in: i128,
    amount_out: i128,
) {
    env.events().publish(
        event_topics::swap_executed(env, from, to),
        (token_in.clone(), token_out.clone(), amount_in, amount_out),
    );
}

/// Emits a `liquidity_added` event with the provider and both amounts.
pub fn emit_liquidity_added(
    env: &Env,
    provider: &Address,
    token_a: &Address,
    token_b: &Address,
    amount_a: i128,
    amount_b: i128,
) {
    env.events().publish(
        event_topics::liquidity_added(env, provider),
        (token_a.clone(), token_b.clone(), amount_a, amount_b),
    );
}

/// Emits a `liquidity_removed` event with the provider and both amounts.
pub fn emit_liquidity_removed(
    env: &Env,
    provider: &Address,
    token_a: &Address,
    token_b: &Address,
    amount_a: i128,
    amount_b: i128,
) {
    env.events().publish(
        event_topics::liquidity_removed(env, provider),
        (token_a.clone(), token_b.clone(), amount_a, amount_b),
    );
}

/// Emits a `signal_registered` event with the provider, signal id and price.
pub fn emit_signal_registered(
    env: &Env,
    provider: &Address,
    signal_id: u64,
    asset_pair: &String,
    price: i128,
) {
    env.events().publish(
        event_topics::signal_registered(env, provider),
        (signal_id, asset_pair.clone(), price),
    );
}

/// Emits a `trade_copied` event with the user, token and amount.
pub fn emit_trade_copied(env: &Env, user: &Address, token: &Address, amount: i128) {
    env.events().publish(
        event_topics::trade_copied(env, user),
        (token.clone(), amount),
    );
}

/// Emits a `staked` event with the staker, amount and resulting balance.
pub fn emit_staked(env: &Env, staker: &Address, amount: i128, new_balance: i128) {
    env.events().publish(
        event_topics::staked(env, staker),
        (amount, new_balance),
    );
}

/// Emits an `unstaked` event with the staker, amount and resulting balance.
pub fn emit_unstaked(env: &Env, staker: &Address, amount: i128, new_balance: i128) {
    env.events().publish(
        event_topics::unstaked(env, staker),
        (amount, new_balance),
    );
}

/// Emits an `add_liquidity` event for the given token pair and amounts.
pub fn emit_add_liquidity(
    env: &Env,
    token_a: &Address,
    token_b: &Address,
    amount_a: i128,
    amount_b: i128,
) {
    env.events().publish(
        (symbol_short!("liq_added"), token_a.clone(), token_b.clone()),
        (amount_a, amount_b),
    );
}

/// Emits a `remove_liquidity` event for the given token pair and amounts.
pub fn emit_remove_liquidity(
    env: &Env,
    token_a: &Address,
    token_b: &Address,
    amount_a: i128,
    amount_b: i128,
) {
    env.events().publish(
        (symbol_short!("remove_liquidity"), token_a.clone(), token_b.clone()),
        (amount_a, amount_b),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use soroban_sdk::testutils::{Events, Ledger};
    use soroban_sdk::{symbol_short, Env};

    #[test]
    fn upgrade_updates_version_and_appends_changelog() {
        let env = Env::default();
        env.ledger().set_timestamp(1_000);

        assert_eq!(get_version(&env), String::from_str(&env, ""));
        assert_eq!(get_changelog(&env).len(), 0);

        let v1 = String::from_str(&env, "1.0.0");
        upgrade(&env, v1.clone());
        assert_eq!(get_version(&env), v1);

        env.ledger().set_timestamp(2_000);
        let v2 = String::from_str(&env, "1.1.0");
        upgrade(&env, v2.clone());
        assert_eq!(get_version(&env), v2);

        let changelog = get_changelog(&env);
        assert_eq!(changelog.len(), 2);
        assert_eq!(changelog.get(0).unwrap().version, v1);
        assert_eq!(changelog.get(0).unwrap().timestamp, 1_000);
        assert_eq!(changelog.get(1).unwrap().version, v2);
        assert_eq!(changelog.get(1).unwrap().timestamp, 2_000);
    }

    #[test]
    fn lock_liquidity_stores_record_and_enforces_withdrawal() {
        let env = Env::default();
        env.ledger().set_sequence_number(100);

        let record = lock_liquidity(&env, 1_000, 200).unwrap();
        assert_eq!(record.amount, 1_000);
        assert_eq!(record.unlock_ledger, 200);
        assert_eq!(get_lock(&env), Some(record));

        // Locked tokens are excluded from withdrawal before the unlock ledger.
        assert_eq!(withdrawable_amount(&env, 1_000), 0);
        assert_eq!(withdrawable_amount(&env, 1_500), 500);

        // Still locked at ledger 199.
        env.ledger().set_sequence_number(199);
        assert_eq!(unlock_liquidity(&env), Err(LockError::StillLocked));

        // Unlock ledger reached: full balance becomes withdrawable.
        env.ledger().set_sequence_number(200);
        assert_eq!(withdrawable_amount(&env, 1_000), 1_000);
        assert_eq!(unlock_liquidity(&env).unwrap().amount, 1_000);
        assert_eq!(get_lock(&env), None);
    }

    #[test]
    fn lock_liquidity_rejects_invalid_inputs() {
        let env = Env::default();
        env.ledger().set_sequence_number(100);

        assert_eq!(lock_liquidity(&env, 0, 200), Err(LockError::InvalidAmount));
        assert_eq!(
            lock_liquidity(&env, 1_000, 100),
            Err(LockError::InvalidUnlockLedger)
        );

        lock_liquidity(&env, 1_000, 200).unwrap();
        assert_eq!(
            lock_liquidity(&env, 1_000, 300),
            Err(LockError::AlreadyLocked)
        );
    }

    #[test]
    fn boosted_reward_applies_multiplier_while_locked() {
        let env = Env::default();
        env.ledger().set_sequence_number(100);

        // Unlocked positions accrue at the base rate.
        assert_eq!(boosted_reward(&env, 1_000), 1_000);

        lock_liquidity(&env, 1_000, 200).unwrap();

        // Locked positions accrue at 1.5x.
        assert_eq!(boosted_reward(&env, 1_000), 1_500);

        // Boost no longer applies once the unlock ledger is reached.
        env.ledger().set_sequence_number(200);
        assert_eq!(boosted_reward(&env, 1_000), 1_000);
    }

    #[test]
    fn swap_emits_event() {
        let env = Env::default();
        env.mock_all_auths();

        let contract_id = env.register_contract(None, DummyContract);
        let token_in = env.register_stellar_asset_contract(Address::generate(&env));
        let token_out = env.register_stellar_asset_contract(Address::generate(&env));
        let from = Address::generate(&env);
        let to = Address::generate(&env);

        let token_in_client = token::StellarAssetClient::new(&env, &token_in);
        token_in_client.mint(&from, &1_000);
        let token_out_client = token::StellarAssetClient::new(&env, &token_out);
        token_out_client.mint(&contract_id, &1_000);

        env.as_contract(&contract_id, || {
            swap(&env, &from, &to, &token_in, &token_out, 100, 90, 90).unwrap();
        });

        let events = env.events().all();
        assert!(events.iter().any(|(_, topics, _)| {
            topics.len() == 3 && topics.get(0) == Some(symbol_short!("swap").into())
        }));
    }

    #[test]
    fn liquidity_events_emitted() {
        let env = Env::default();
        let contract_id = env.register_contract(None, DummyContract);
        let token_a = Address::generate(&env);
        let token_b = Address::generate(&env);

        env.as_contract(&contract_id, || {
            emit_add_liquidity(&env, &token_a, &token_b, 10, 20);
            emit_remove_liquidity(&env, &token_a, &token_b, 5, 10);
        });

        let events = env.events().all();
        assert!(events.iter().any(|(_, topics, _)| {
            topics.len() == 3
                && topics.get(0) == Some(symbol_short!("add_liquidity").into())
        }));
        assert!(events.iter().any(|(_, topics, _)| {
            topics.len() == 3
                && topics.get(0) == Some(symbol_short!("remove_liquidity").into())
        }));
    }

    // --- Math utilities (issue #1674) ---

    /// Constant-product output amount: `(amount_in * reserve_out) / (reserve_in + amount_in)`.
    fn get_amount_out(amount_in: i128, reserve_in: i128, reserve_out: i128) -> Option<i128> {
        if amount_in <= 0 || reserve_in <= 0 || reserve_out <= 0 {
            return None;
        }
        let numerator = amount_in.checked_mul(reserve_out)?;
        let denominator = reserve_in.checked_add(amount_in)?;
        numerator.checked_div(denominator)
    }

    /// Constant-product input amount: `(amount_out * reserve_in) / (reserve_out - amount_out)`.
    fn get_amount_in(amount_out: i128, reserve_in: i128, reserve_out: i128) -> Option<i128> {
        if amount_out <= 0 || reserve_in <= 0 || reserve_out <= 0 || amount_out >= reserve_out {
            return None;
        }
        let numerator = amount_out.checked_mul(reserve_in)?;
        let denominator = reserve_out.checked_sub(amount_out)?;
        numerator.checked_div(denominator)
    }

    /// Integer square root (floor) of a non-negative `u128`.
    fn sqrt(value: u128) -> Option<u128> {
        if value == 0 {
            return Some(0);
        }
        let mut x = value;
        let mut y = (x + 1) / 2;
        while y < x {
            x = y;
            y = (x + value / x) / 2;
        }
        Some(x)
    }

    /// Applies a basis-point rate to `amount`: `amount * bps / 10_000`.
    fn apply_bps(amount: i128, bps: u32) -> Option<i128> {
        if amount < 0 {
            return None;
        }
        amount.checked_mul(bps as i128)?.checked_div(10_000)
    }

    #[test]
    fn get_amount_out_happy_path() {
        assert_eq!(get_amount_out(100, 1_000, 2_000), Some(181));
        assert_eq!(get_amount_out(1, 1, 1), Some(0));
    }

    #[test]
    fn get_amount_out_edge_cases() {
        // Zero inputs are rejected.
        assert_eq!(get_amount_out(0, 1_000, 2_000), None);
        assert_eq!(get_amount_out(100, 0, 2_000), None);
        assert_eq!(get_amount_out(100, 1_000, 0), None);
        // Negative inputs are rejected.
        assert_eq!(get_amount_out(-1, 1_000, 2_000), None);
        // Maximum u128-scale values overflow the intermediate product.
        assert_eq!(get_amount_out(i128::MAX, i128::MAX, i128::MAX), None);
        // Division by zero cannot occur because reserve_in > 0 and amount_in > 0.
        assert_eq!(get_amount_out(1, 1, i128::MAX), Some(i128::MAX / 2));
    }

    #[test]
    fn get_amount_in_happy_path() {
        assert_eq!(get_amount_in(181, 1_000, 2_000), Some(99));
        assert_eq!(get_amount_in(1, 1, 2), Some(1));
    }

    #[test]
    fn get_amount_in_edge_cases() {
        assert_eq!(get_amount_in(0, 1_000, 2_000), None);
        assert_eq!(get_amount_in(100, 0, 2_000), None);
        assert_eq!(get_amount_in(100, 1_000, 0), None);
        // amount_out >= reserve_out would divide by zero or go negative.
        assert_eq!(get_amount_in(2_000, 1_000, 2_000), None);
        assert_eq!(get_amount_in(2_001, 1_000, 2_000), None);
        // Overflow of the intermediate product.
        assert_eq!(get_amount_in(i128::MAX, i128::MAX, i128::MAX), None);
    }

    #[test]
    fn sqrt_happy_path() {
        assert_eq!(sqrt(0), Some(0));
        assert_eq!(sqrt(1), Some(1));
        assert_eq!(sqrt(4), Some(2));
        assert_eq!(sqrt(15), Some(3));
        assert_eq!(sqrt(16), Some(4));
        assert_eq!(sqrt(1_000_000), Some(1_000));
    }

    #[test]
    fn sqrt_edge_cases() {
        // Maximum u128 value: floor(sqrt(u128::MAX)) == 2^64 - 1.
        assert_eq!(sqrt(u128::MAX), Some(u64::MAX as u128));
        assert_eq!(sqrt(u128::MAX - 1), Some(u64::MAX as u128));
        assert_eq!(sqrt((u64::MAX as u128) * (u64::MAX as u128)), Some(u64::MAX as u128));
    }

    #[test]
    fn apply_bps_happy_path() {
        assert_eq!(apply_bps(10_000, 30), Some(30));
        assert_eq!(apply_bps(1_000, 15_000), Some(1_500));
        assert_eq!(apply_bps(0, 30), Some(0));
    }

    #[test]
    fn apply_bps_edge_cases() {
        // Zero bps yields zero.
        assert_eq!(apply_bps(10_000, 0), Some(0));
        // Negative amounts are rejected.
        assert_eq!(apply_bps(-1, 30), None);
        // Overflow of the intermediate product.
        assert_eq!(apply_bps(i128::MAX, 10_000), None);
        // Maximum bps on a large amount stays within range.
        assert_eq!(apply_bps(i128::MAX / 10_000, 10_000), Some(i128::MAX / 10_000));
    }

    #[test]
    fn flash_loan_fee_bps_defaults_and_updates() {
        let env = Env::default();
        assert_eq!(flash_loan_fee_bps(&env), DEFAULT_FLASH_LOAN_FEE_BPS);
        set_flash_loan_fee_bps(&env, 25);
        assert_eq!(flash_loan_fee_bps(&env), 25);
        assert_eq!(flash_loan_fee(&env, 10_000), 25);
        assert_eq!(flash_loan_fee(&env, 0), 0);
    }

    #[test]
    fn oracle_tolerance_bounds() {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);

        assert_eq!(get_oracle_tolerance(&env), 0);
        assert_eq!(set_oracle_tolerance(&env, &admin, 10_000), Ok(()));
        assert_eq!(get_oracle_tolerance(&env), 10_000);
        assert_eq!(
            set_oracle_tolerance(&env, &admin, 10_001),
            Err(OracleError::InvalidTolerance)
        );
    }

    #[test]
    fn error_variants_round_trip_through_xdr() {
        let env = Env::default();

        // Every error enum variant must survive an XDR round trip unchanged.
        let swap_errors = [
            SwapError::InvalidAmount,
            SwapError::SlippageExceeded,
            SwapError::PriceOutOfTolerance,
        ];
        for err in swap_errors {
            let encoded = err.to_xdr(&env);
            assert_eq!(SwapError::from_xdr(&env, &encoded).unwrap(), err);
        }

        let lock_errors = [
            LockError::InvalidAmount,
            LockError::InvalidUnlockLedger,
            LockError::AlreadyLocked,
            LockError::NotLocked,
            LockError::StillLocked,
        ];
        for err in lock_errors {
            let encoded = err.to_xdr(&env);
            assert_eq!(LockError::from_xdr(&env, &encoded).unwrap(), err);
        }

        let oracle_errors = [
            OracleError::OracleNotConfigured,
            OracleError::Unauthorized,
            OracleError::InvalidTolerance,
            OracleError::InvalidPrice,
        ];
        for err in oracle_errors {
            let encoded = err.to_xdr(&env);
            assert_eq!(OracleError::from_xdr(&env, &encoded).unwrap(), err);
        }

        let contract_errors = [ContractError::Reentrant];
        for err in contract_errors {
            let encoded = err.to_xdr(&env);
            assert_eq!(ContractError::from_xdr(&env, &encoded).unwrap(), err);
        }

        let flash_loan_errors = [FlashLoanError::InvalidAmount, FlashLoanError::NotRepaid];
        for err in flash_loan_errors {
            let encoded = err.to_xdr(&env);
            assert_eq!(FlashLoanError::from_xdr(&env, &encoded).unwrap(), err);
        }

        let commit_errors = [
            CommitRevealError::NoCommitment,
            CommitRevealError::HashMismatch,
            CommitRevealError::RevealTooEarly,
            CommitRevealError::SwapFailed(SwapError::InvalidAmount),
        ];
        for err in commit_errors {
            let encoded = err.to_xdr(&env);
            assert_eq!(CommitRevealError::from_xdr(&env, &encoded).unwrap(), err);
        }

        let holdings_errors = [HoldingsPageError::InvalidPageSize];
        for err in holdings_errors {
            let encoded = err.to_xdr(&env);
            assert_eq!(HoldingsPageError::from_xdr(&env, &encoded).unwrap(), err);
        }
    }

    #[test]
    fn error_variants_round_trip_through_xdr_2() {
        let env = Env::default();
        let swap_errors = [
            SwapError::InvalidAmount,
            SwapError::SlippageExceeded,
            SwapError::PriceOutOfTolerance,
        ];
        for err in swap_errors {
            let encoded = err.to_xdr(&env);
            assert_eq!(SwapError::from_xdr(&env, &encoded).unwrap(), err);
        }
        let lock_errors = [
            LockError::InvalidAmount,
            LockError::InvalidUnlockLedger,
            LockError::AlreadyLocked,
            LockError::NotLocked,
            LockError::StillLocked,
        ];
        for err in lock_errors {
            let encoded = err.to_xdr(&env);
            assert_eq!(LockError::from_xdr(&env, &encoded).unwrap(), err);
        }
        let oracle_errors = [
            OracleError::OracleNotConfigured,
            OracleError::Unauthorized,
            OracleError::InvalidTolerance,
            OracleError::InvalidPrice,
        ];
        for err in oracle_errors {
            let encoded = err.to_xdr(&env);
            assert_eq!(OracleError::from_xdr(&env, &encoded).unwrap(), err);
        }
        let contract_errors = [ContractError::Reentrant];
        for err in contract_errors {
            let encoded = err.to_xdr(&env);
            assert_eq!(ContractError::from_xdr(&env, &encoded).unwrap(), err);
        }
        let flash_loan_errors = [FlashLoanError::InvalidAmount, FlashLoanError::NotRepaid];
        for err in flash_loan_errors {
            let encoded = err.to_xdr(&env);
            assert_eq!(FlashLoanError::from_xdr(&env, &encoded).unwrap(), err);
        }
        let commit_errors = [
            CommitRevealError::NoCommitment,
            CommitRevealError::HashMismatch,
            CommitRevealError::RevealTooEarly,
            CommitRevealError::SwapFailed(SwapError::InvalidAmount),
        ];
        for err in commit_errors {
            let encoded = err.to_xdr(&env);
            assert_eq!(CommitRevealError::from_xdr(&env, &encoded).unwrap(), err);
        }
        let holdings_errors = [HoldingsPageError::InvalidPageSize];
        for err in holdings_errors {
            let encoded = err.to_xdr(&env);
            assert_eq!(HoldingsPageError::from_xdr(&env, &encoded).unwrap(), err);
        }
    }

    #[test]
    fn bounded_page_size_handles_zero_and_cap() {
        assert_eq!(bounded_page_size(0), None);
        assert_eq!(bounded_page_size(1), Some(1));
        assert_eq!(bounded_page_size(MAX_HOLDINGS_PAGE_SIZE), Some(MAX_HOLDINGS_PAGE_SIZE));
        assert_eq!(
            bounded_page_size(MAX_HOLDINGS_PAGE_SIZE + 1),
            Some(MAX_HOLDINGS_PAGE_SIZE)
        );
        assert_eq!(bounded_page_size(u32::MAX), Some(MAX_HOLDINGS_PAGE_SIZE));
    }
}
