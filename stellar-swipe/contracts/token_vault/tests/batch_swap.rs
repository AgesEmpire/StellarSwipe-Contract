//! Atomic batch swap coverage (issue #1546).

use soroban_sdk::testutils::Address as _;
use soroban_sdk::token::StellarAssetClient;
use soroban_sdk::{Address, Env, Vec};
use token_vault::{SwapParams, TokenVault, TokenVaultClient, VaultError};

const RESERVE: i128 = 1_000_000;
const DEPOSIT: i128 = 10_000;

fn setup<'a>() -> (Env, TokenVaultClient<'a>, Address, Address, Address, Address) {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let user = Address::generate(&env);
    let token_a = env.register_stellar_asset_contract_v2(admin.clone()).address();
    let token_b = env.register_stellar_asset_contract_v2(admin.clone()).address();
    let id = env.register(TokenVault, ());
    let vault = TokenVaultClient::new(&env, &id);
    vault.initialize(&admin);
    vault.add_allowed_token(&token_a);
    vault.add_allowed_token(&token_b);
    for token in [&token_a, &token_b] {
        StellarAssetClient::new(&env, token).mint(&admin, &RESERVE);
        StellarAssetClient::new(&env, token).mint(&user, &DEPOSIT);
        vault.fund_reserve(token, &RESERVE);
    }
    (env, vault, user, token_a, token_b, id)
}

#[test]
fn batch_swap_executes_each_leg_and_returns_outputs() {
    let (env, vault, user, a, b, _) = setup();
    vault.deposit(&user, &a, &DEPOSIT);
    let first = RESERVE * 4_000 / (RESERVE + 4_000);
    let mut swaps = Vec::new(&env);
    swaps.push_back(SwapParams {
        from_token: a.clone(),
        to_token: b.clone(),
        amount_in: 4_000,
        min_out: first,
    });
    swaps.push_back(SwapParams {
        from_token: b.clone(),
        to_token: a.clone(),
        amount_in: 3_000,
        min_out: 0,
    });
    let outputs = vault.batch_swap(&user, &swaps);
    assert_eq!(outputs.len(), 2);
    assert_eq!(outputs.get(0), Some(first));
    assert!(outputs.get(1).unwrap() > 0);
    assert_eq!(vault.balance(&user, &a), DEPOSIT - 4_000 + outputs.get(1).unwrap());
    assert_eq!(vault.balance(&user, &b), first - 3_000);
}

#[test]
fn failing_leg_reverts_the_entire_batch() {
    let (env, vault, user, a, b, _) = setup();
    vault.deposit(&user, &a, &DEPOSIT);
    let before_reserve_a = vault.reserve(&a);
    let before_reserve_b = vault.reserve(&b);
    let mut swaps = Vec::new(&env);
    swaps.push_back(SwapParams {
        from_token: a.clone(),
        to_token: b.clone(),
        amount_in: 4_000,
        min_out: 0,
    });
    // Insufficient balance: the second leg must undo the first.
    swaps.push_back(SwapParams {
        from_token: b.clone(),
        to_token: a.clone(),
        amount_in: RESERVE,
        min_out: 0,
    });
    assert_eq!(
        vault.try_batch_swap(&user, &swaps),
        Err(Ok(VaultError::InsufficientBalance))
    );
    assert_eq!(vault.balance(&user, &a), DEPOSIT);
    assert_eq!(vault.balance(&user, &b), 0);
    assert_eq!(vault.reserve(&a), before_reserve_a);
    assert_eq!(vault.reserve(&b), before_reserve_b);
    assert!(!vault.is_locked());
}

#[test]
fn batch_larger_than_the_limit_is_rejected() {
    let (env, vault, user, a, b, _) = setup();
    let mut swaps = Vec::new(&env);
    for _ in 0..token_vault::MAX_BATCH + 1 {
        swaps.push_back(SwapParams {
            from_token: a.clone(),
            to_token: b.clone(),
            amount_in: 1,
            min_out: 0,
        });
    }
    assert_eq!(
        vault.try_batch_swap(&user, &swaps),
        Err(Ok(VaultError::BatchTooLarge))
    );
}
