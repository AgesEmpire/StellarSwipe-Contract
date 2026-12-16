use ed25519_dalek::{Signer, SigningKey};
use soroban_sdk::testutils::{Address as _, Ledger as _};
use soroban_sdk::xdr::ToXdr;
use soroban_sdk::{Address, BytesN, Env};
use token_vault::{TokenVault, TokenVaultClient};

#[test]
fn a_permit_works_once_and_expires() {
    let env = Env::default();
    env.mock_all_auths();
    let vault = TokenVaultClient::new(&env, &env.register(TokenVault, ()));
    let owner = Address::generate(&env);
    let spender = Address::generate(&env);
    let token = Address::generate(&env);
    let signer = SigningKey::from_bytes(&[7; 32]);
    vault.register_permit_key(
        &owner,
        &BytesN::from_array(&env, &signer.verifying_key().to_bytes()),
    );

    let message = (
        vault.address.clone(),
        owner.clone(),
        spender.clone(),
        token.clone(),
        500i128,
        0u64,
        100u64,
    )
        .to_xdr(&env);
    let bytes: Vec<u8> = message.iter().collect();
    let signature = BytesN::from_array(&env, &signer.sign(&bytes).to_bytes());

    vault.permit(&owner, &spender, &token, &500, &100, &signature);
    assert_eq!(vault.permit_nonce(&owner), 1);
    assert!(vault
        .try_permit(&owner, &spender, &token, &500, &100, &signature)
        .is_err());

    env.ledger().with_mut(|l| l.timestamp = 101);
    assert!(vault
        .try_permit(&owner, &spender, &token, &500, &100, &signature)
        .is_err());
}
