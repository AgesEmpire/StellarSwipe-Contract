use soroban_sdk::testutils::Address as _;
use soroban_sdk::token::StellarAssetClient;
use soroban_sdk::{Address, Env};
use token_vault::{TokenVault, TokenVaultClient, VaultError};

fn setup<'a>() -> (Env, TokenVaultClient<'a>, Address, Address, Address) {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let user = Address::generate(&env);
    let vault = TokenVaultClient::new(&env, &env.register(TokenVault, ()));
    vault.initialize(&admin);
    let mut tokens = [admin.clone(), admin.clone()];
    for slot in tokens.iter_mut() {
        let token = env.register_stellar_asset_contract_v2(admin.clone()).address();
        vault.add_allowed_token(&token);
        StellarAssetClient::new(&env, &token).mint(&admin, &1_000_000);
        StellarAssetClient::new(&env, &token).mint(&user, &100_000);
        vault.fund_reserve(&token, &1_000_000);
        vault.deposit(&user, &token, &50_000);
        *slot = token;
    }
    let [a, b] = tokens;
    (env, vault, user, a, b)
}

use soroban_sdk::testutils::Ledger as _;

#[test]
fn stats_accumulate_and_reset() {
    let (_env, vault, user, a, b) = setup();
    vault.set_swap_fee(&30);
    vault.swap(&user, &a, &b, &10_000, &0);
    let stats = vault.get_pool_stats(&a, &b);
    assert_eq!(stats.volume_a + stats.volume_b, 10_000);
    assert_eq!(stats.fees_a + stats.fees_b, 30);
    vault.reset_pool_stats(&a, &b);
    assert_eq!(vault.get_pool_stats(&a, &b), Default::default());
}

#[test]
fn orders_execute_at_the_target_expire_and_cancel() {
    let (env, vault, user, a, b) = setup();
    let high = vault.place_order(&user, &a, &b, &1_000, &20_000_000, &100);
    assert_eq!(
        vault.try_execute_order(&high),
        Err(Ok(VaultError::PriceNotMet))
    );
    let ok = vault.place_order(&user, &a, &b, &1_000, &9_000_000, &100);
    assert!(vault.execute_order(&ok) >= 900);
    env.ledger().with_mut(|l| l.timestamp = 100);
    assert_eq!(
        vault.try_execute_order(&high),
        Err(Ok(VaultError::OrderExpired))
    );
    vault.cancel_order(&high);
    assert_eq!(vault.balance(&user, &a), 49_000);
}

#[test]
fn privileged_and_user_calls_require_the_right_auth() {
    let (env, vault, user, a, b) = setup();
    vault.swap(&user, &a, &b, &1_000, &0);
    assert_eq!(env.auths().first().map(|x| x.0.clone()), Some(user.clone()));
    env.set_auths(&[]);
    assert!(vault.try_swap(&user, &a, &b, &1_000, &0).is_err());
    assert!(vault.try_set_swap_fee(&1).is_err());
}
