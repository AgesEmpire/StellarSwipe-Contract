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

use soroban_sdk::{contract, contractimpl, token::TokenClient, vec};
use token_vault::SwapParams;

#[contract]
struct FixedOracle;

#[contractimpl]
impl FixedOracle {
    pub fn get_reference_price(_env: Env, _token: Address) -> i128 {
        100
    }
}

#[test]
fn breaker_trips_above_the_threshold() {
    let (_env, vault, user, a, b) = setup();
    vault.set_max_price_impact(&100);
    assert_eq!(
        vault.try_swap(&user, &a, &b, &20_000, &0),
        Err(Ok(VaultError::PriceImpactTooHigh))
    );
    vault.swap(&user, &a, &b, &5_000, &0);
}

#[test]
fn oracle_shortfall_is_rejected() {
    let (env, vault, user, a, b) = setup();
    vault.set_oracle(&env.register(FixedOracle, ()), &100);
    assert_eq!(
        vault.try_swap(&user, &a, &b, &50_000, &0),
        Err(Ok(VaultError::OracleDeviation))
    );
    vault.swap(&user, &a, &b, &1_000, &0);
}

#[test]
fn a_failing_leg_reverts_the_batch() {
    let (env, vault, user, a, b) = setup();
    let leg = |amount_in, min_out| SwapParams {
        from_token: a.clone(),
        to_token: b.clone(),
        amount_in,
        min_out,
    };
    let bad = vec![&env, leg(1_000, 0), leg(1_000, 1_000_000)];
    assert!(vault.try_batch_swap(&user, &bad).is_err());
    assert_eq!(vault.balance(&user, &a), 50_000);
    let good = vec![&env, leg(1_000, 0), leg(1_000, 0)];
    assert_eq!(vault.batch_swap(&user, &good).len(), 2);
}

#[test]
fn a_donation_does_not_move_reserves_until_synced() {
    let (env, vault, user, a, _b) = setup();
    TokenClient::new(&env, &a).transfer(&user, &vault.address, &10_000);
    assert_eq!(vault.reserve(&a), 1_000_000);
    assert_eq!(vault.sync(&a), 1_010_000);
}
