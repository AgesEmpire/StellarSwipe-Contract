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

use soroban_sdk::testutils::Events as _;
use soroban_sdk::{symbol_short, Symbol, TryFromVal};

fn diagnostics(env: &Env) -> u32 {
    let mut count = 0;
    for (_, topics, _) in env.events().all().iter() {
        let first = topics.get(0).and_then(|v| Symbol::try_from_val(env, &v).ok());
        if first == Some(symbol_short!("diag")) {
            count += 1;
        }
    }
    count
}

#[test]
fn metadata_is_set_at_initialisation() {
    let (_env, vault, _user, _a, _b) = setup();
    assert_eq!(vault.contract_info().version, 1);
}

#[test]
fn diagnostics_are_emitted_only_when_enabled() {
    let (env, vault, user, a, b) = setup();
    vault.swap(&user, &a, &b, &1_000, &0);
    assert_eq!(diagnostics(&env), 0);
    vault.set_diagnostics(&true);
    vault.swap(&user, &a, &b, &1_000, &0);
    // auth, price and two reserve updates
    assert_eq!(diagnostics(&env), 4);
}
