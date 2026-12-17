//! LP position NFT records (issue #1547).

use soroban_sdk::testutils::{Address as _, Ledger as _};
use soroban_sdk::token::StellarAssetClient;
use soroban_sdk::{Address, Env};
use token_vault::{TokenVault, TokenVaultClient, VaultError};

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
    StellarAssetClient::new(&env, &token_a).mint(&admin, &RESERVE);
    StellarAssetClient::new(&env, &token_b).mint(&admin, &RESERVE);
    StellarAssetClient::new(&env, &token_a).mint(&user, &(DEPOSIT * 2));
    vault.fund_reserve(&token_a, &RESERVE);
    vault.fund_reserve(&token_b, &RESERVE);
    (env, vault, user, token_a, token_b, id)
}

#[test]
fn each_deposit_mints_a_unique_queryable_position() {
    let (env, vault, user, a, _, _) = setup();
    env.ledger().with_mut(|l| l.timestamp = 1_700_000_000);
    vault.deposit(&user, &a, &DEPOSIT);
    vault.deposit(&user, &a, &DEPOSIT);

    let first = vault.get_position(&1);
    assert_eq!(first.id, 1);
    assert_eq!(first.owner, user);
    assert_eq!(first.tokens.get(0), Some(a.clone()));
    assert_eq!(first.amounts.get(0), Some(DEPOSIT));
    assert_eq!(first.created_at, 1_700_000_000);
    let second = vault.get_position(&2);
    assert_eq!(second.id, 2);
    assert_eq!(second.created_at, first.created_at);
    assert_eq!(vault.positions_of(&user).len(), 2);
    assert_eq!(
        vault.try_get_position(&3),
        Err(Ok(VaultError::PositionNotFound))
    );
}

#[test]
fn position_transfer_moves_ownership_and_balances() {
    let (env, vault, user, a, _, _) = setup();
    let new_owner = Address::generate(&env);
    vault.deposit(&user, &a, &DEPOSIT);
    vault.transfer_position(&1, &new_owner);

    let position = vault.get_position(&1);
    assert_eq!(position.owner, new_owner);
    assert_eq!(vault.balance(&user, &a), 0);
    assert_eq!(vault.balance(&new_owner, &a), DEPOSIT);
    assert_eq!(vault.positions_of(&user).len(), 0);
    assert_eq!(vault.positions_of(&new_owner).len(), 1);
    assert!(!vault.is_locked());
}
