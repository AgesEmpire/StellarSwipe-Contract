//! Common types and helpers shared across contracts.

#![no_std]

use soroban_sdk::{contracttype, symbol_short, token, Address, Env, String, Vec};

/// Maximum number of holdings returned in a single page.
pub const MAX_HOLDINGS_PAGE_SIZE: u32 = 50;

/// Storage key for the current contract version.
const VERSION_KEY: soroban_sdk::Symbol = symbol_short!("version");

/// Storage key for the version changelog.
const CHANGELOG_KEY: soroban_sdk::Symbol = symbol_short!("changelog");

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
}
