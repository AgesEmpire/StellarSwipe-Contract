//! Referral fee system (issue #1544).

use soroban_sdk::testutils::Address as _;
use soroban_sdk::token::{StellarAssetClient, TokenClient};
use soroban_sdk::{Address, Env};
use token_vault::{TokenVault, TokenVaultClient, VaultError};

const RESERVE: i128 = 1_000_000;
const DEPOSIT: i128 = 10_000;

#[test]
fn referral_fee_is_split_and_claimable() {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let user = Address::generate(&env);
    let referrer = Address::generate(&env);
    let token_a = env.register_stellar_asset_contract_v2(admin.clone()).address();
    let token_b = env.register_stellar_asset_contract_v2(admin.clone()).address();
    let id = env.register(TokenVault, ());
    let vault = TokenVaultClient::new(&env, &id);
    vault.initialize(&admin);
    vault.add_allowed_token(&token_a);
    vault.add_allowed_token(&token_b);
    StellarAssetClient::new(&env, &token_a).mint(&admin, &RESERVE);
    StellarAssetClient::new(&env, &token_b).mint(&admin, &RESERVE);
    StellarAssetClient::new(&env, &token_a).mint(&user, &DEPOSIT);
    vault.fund_reserve(&token_a, &RESERVE);
    vault.fund_reserve(&token_b, &RESERVE);

    // 1% swap fee, 50% of it to the referrer.
    vault.set_swap_fee_bps(&100);
    vault.set_referral_fee_bps(&5_000);
    vault.deposit(&user, &token_a, &DEPOSIT);

    let before = TokenClient::new(&env, &token_a).balance(&referrer);
    vault.swap_with_referral(
        &user,
        &token_a,
        &token_b,
        &DEPOSIT,
        &0,
        &Some(referrer.clone()),
    );
    // fee = 10000 * 1% = 100; referrer share = 50.
    assert_eq!(vault.referral_fees(&referrer, &token_a), 50);
    assert_eq!(TokenClient::new(&env, &token_a).balance(&referrer), before);

    assert_eq!(vault.claim_referral_fees(&referrer, &token_a), 50);
    assert_eq!(vault.referral_fees(&referrer, &token_a), 0);
    assert_eq!(TokenClient::new(&env, &token_a).balance(&referrer), before + 50);
    assert_eq!(
        vault.try_claim_referral_fees(&referrer, &token_a),
        Err(Ok(VaultError::InvalidAmount))
    );
}

#[test]
fn swap_without_referral_accrues_no_fee() {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let user = Address::generate(&env);
    let referrer = Address::generate(&env);
    let token_a = env.register_stellar_asset_contract_v2(admin.clone()).address();
    let token_b = env.register_stellar_asset_contract_v2(admin.clone()).address();
    let id = env.register(TokenVault, ());
    let vault = TokenVaultClient::new(&env, &id);
    vault.initialize(&admin);
    vault.add_allowed_token(&token_a);
    vault.add_allowed_token(&token_b);
    StellarAssetClient::new(&env, &token_a).mint(&admin, &RESERVE);
    StellarAssetClient::new(&env, &token_b).mint(&admin, &RESERVE);
    StellarAssetClient::new(&env, &token_a).mint(&user, &DEPOSIT);
    vault.fund_reserve(&token_a, &RESERVE);
    vault.fund_reserve(&token_b, &RESERVE);
    vault.set_swap_fee_bps(&100);
    vault.set_referral_fee_bps(&5_000);
    vault.deposit(&user, &token_a, &DEPOSIT);

    let out = vault.swap_with_referral(&user, &token_a, &token_b, &DEPOSIT, &0, &None);
    assert_eq!(out, RESERVE * 9_900 / (RESERVE + 9_900));
    assert_eq!(vault.referral_fees(&referrer, &token_a), 0);
}
