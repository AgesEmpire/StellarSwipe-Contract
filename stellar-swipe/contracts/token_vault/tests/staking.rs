//! Governance-token staking and fee discount tiers (issue #1545).

use soroban_sdk::testutils::{Address as _, Ledger as _};
use soroban_sdk::token::StellarAssetClient;
use soroban_sdk::{Address, Env};
use token_vault::{staking, TokenVault, TokenVaultClient, VaultError};

const RESERVE: i128 = 1_000_000;

struct Setup<'a> {
    env: Env,
    vault: TokenVaultClient<'a>,
    vault_id: Address,
    admin: Address,
    user: Address,
    gov: Address,
    token_a: Address,
    token_b: Address,
}

fn setup<'a>() -> Setup<'a> {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let user = Address::generate(&env);
    let gov = env.register_stellar_asset_contract_v2(admin.clone()).address();
    let token_a = env.register_stellar_asset_contract_v2(admin.clone()).address();
    let token_b = env.register_stellar_asset_contract_v2(admin.clone()).address();
    let vault_id = env.register(TokenVault, ());
    let vault = TokenVaultClient::new(&env, &vault_id);
    vault.initialize(&admin);
    vault.add_allowed_token(&token_a);
    vault.add_allowed_token(&token_b);
    vault.set_governance_token(&gov);
    StellarAssetClient::new(&env, &token_a).mint(&admin, &RESERVE);
    StellarAssetClient::new(&env, &token_b).mint(&admin, &RESERVE);
    vault.fund_reserve(&token_a, &RESERVE);
    vault.fund_reserve(&token_b, &RESERVE);
    StellarAssetClient::new(&env, &gov).mint(&user, &200_000);
    Setup {
        env,
        vault,
        vault_id,
        admin,
        user,
        gov,
        token_a,
        token_b,
    }
}

#[test]
fn staking_unlocks_each_discount_tier() {
    let s = setup();
    assert_eq!(s.vault.fee_discount_bps(&s.user), 0);
    for (amount, expected) in [
        (100, staking::TIER_1_DISCOUNT_BPS),
        (900, staking::TIER_2_DISCOUNT_BPS),
        (9_000, staking::TIER_3_DISCOUNT_BPS),
        (90_000, staking::TIER_4_DISCOUNT_BPS),
    ] {
        s.vault.stake(&s.user, &amount);
        assert_eq!(s.vault.fee_discount_bps(&s.user), expected);
    }
    assert_eq!(s.vault.staked_balance(&s.user), 100_000);
    assert_eq!(
        soroban_sdk::token::TokenClient::new(&s.env, &s.gov).balance(&s.vault_id),
        100_000
    );
}

#[test]
fn discount_is_applied_to_swap_fee() {
    let s = setup();
    s.vault.set_swap_fee_bps(&1_000); // 10%
    s.vault.stake(&s.user, &1_000); // tier 2: 25% discount -> 7.5% fee
    StellarAssetClient::new(&s.env, &s.token_a).mint(&s.user, &10_000);
    s.vault.deposit(&s.user, &s.token_a, &10_000);
    let amount_after_fee = 9_250;
    assert_eq!(
        s.vault.swap(&s.user, &s.token_a, &s.token_b, &10_000, &0),
        RESERVE * amount_after_fee / (RESERVE + amount_after_fee)
    );
}

#[test]
fn unstake_enforces_configurable_cooldown() {
    let s = setup();
    s.vault.set_stake_cooldown(&10);
    s.vault.stake(&s.user, &500);
    s.vault.request_unstake(&s.user, &500);
    assert_eq!(
        s.vault.try_unstake(&s.user),
        Err(Ok(VaultError::CooldownActive))
    );
    s.env.ledger().with_mut(|l| l.sequence_number += 9);
    assert_eq!(
        s.vault.try_unstake(&s.user),
        Err(Ok(VaultError::CooldownActive))
    );
    s.env.ledger().with_mut(|l| l.sequence_number += 1);
    assert_eq!(s.vault.unstake(&s.user), 500);
    assert_eq!(s.vault.staked_balance(&s.user), 0);
    assert_eq!(
        soroban_sdk::token::TokenClient::new(&s.env, &s.gov).balance(&s.user),
        200_000
    );
    assert_eq!(
        s.vault.try_unstake(&s.user),
        Err(Ok(VaultError::NoPendingUnstake))
    );
}
