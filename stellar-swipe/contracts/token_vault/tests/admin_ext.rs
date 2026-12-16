use soroban_sdk::testutils::Address as _;
use soroban_sdk::{Address, BytesN, Env};
use token_vault::{TokenVault, TokenVaultClient, VaultError};

#[test]
fn whitelist_and_upgrade_are_admin_only() {
    let env = Env::default();
    env.mock_all_auths();
    let vault = TokenVaultClient::new(&env, &env.register(TokenVault, ()));
    vault.initialize(&Address::generate(&env));
    let token = Address::generate(&env);
    vault.add_token(&token);
    assert!(vault.is_whitelisted(&token));
    vault.remove_token(&token);
    assert!(!vault.is_whitelisted(&token));
    assert_eq!(
        vault.try_upgrade(&BytesN::from_array(&env, &[0; 32])),
        Err(Ok(VaultError::InvalidWasmHash))
    );
    env.set_auths(&[]);
    assert!(vault.try_add_token(&token).is_err());
    assert!(vault.try_upgrade(&BytesN::from_array(&env, &[1; 32])).is_err());
}
