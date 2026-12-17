//! Common types and helpers shared across contracts.

#![no_std]

use soroban_sdk::{contracttype, symbol_short, token, Address, Env, String, Vec};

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

#[cfg(test)]
mod tests {
    use super::*;
    use soroban_sdk::testutils::Ledger;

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
}
