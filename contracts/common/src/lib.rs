//! Common types and helpers shared across contracts.

#![no_std]

use soroban_sdk::{contracttype, symbol_short, token, Address, Env, Vec};

/// Maximum number of holdings returned in a single page.
pub const MAX_HOLDINGS_PAGE_SIZE: u32 = 50;

/// Temporary storage key used to track an active reentrancy lock.
const REENTRANCY_LOCK_KEY: symbol_short = symbol_short!("reentrant");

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

/// Error returned when a reentrant call is detected.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContractError {
    /// A reentrant call was attempted while the guard was held.
    Reentrant,
}

/// Acquires the reentrancy lock in temporary storage.
///
/// Panics with [`ContractError::Reentrant`] if the lock is already held.
pub fn lock(env: &Env) {
    if env.storage().temporary().has(&REENTRANCY_LOCK_KEY) {
        panic!("{:?}", ContractError::Reentrant);
    }
    env.storage().temporary().set(&REENTRANCY_LOCK_KEY, &true);
}

/// Releases the reentrancy lock from temporary storage.
pub fn unlock(env: &Env) {
    env.storage().temporary().remove(&REENTRANCY_LOCK_KEY);
}

/// Event schema emitted by this module.
///
/// - `swap`: topics `(symbol_short!("swap"), token_in, token_out)` with data
///   `(amount_in, amount_out)`.
/// - `add_liquidity`: topics `(symbol_short!("add_liquidity"), token_a, token_b)`
///   with data `(amount_a, amount_b)`.
/// - `remove_liquidity`: topics `(symbol_short!("remove_liquidity"), token_a, token_b)`
///   with data `(amount_a, amount_b)`.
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

    env.events().publish(
        (symbol_short!("swap"), token_in.clone(), token_out.clone()),
        (amount, amount_out),
    );

    unlock(env);
    Ok(amount_out)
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
        (symbol_short!("add_liquidity"), token_a.clone(), token_b.clone()),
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
    use soroban_sdk::testutils::Events;
    use soroban_sdk::{symbol_short, Env};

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
            topics.len() == 3 && topics.get(0) == Some(symbol_short!("add_liquidity").into())
        }));
        assert!(events.iter().any(|(_, topics, _)| {
            topics.len() == 3 && topics.get(0) == Some(symbol_short!("remove_liquidity").into())
        }));
    }

    #[test]
    #[should_panic]
    fn reentrant_call_panics() {
        let env = Env::default();
        let contract_id = env.register_contract(None, DummyContract);

        env.as_contract(&contract_id, || {
            lock(&env);
            // Simulate a reentrant call while the lock is still held.
            lock(&env);
        });
    }

    #[soroban_sdk::contract]
    struct DummyContract;

    #[soroban_sdk::contractimpl]
    impl DummyContract {}
}
