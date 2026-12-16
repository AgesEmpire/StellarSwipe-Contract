use merkle_distributor::{leaf_hash, node_hash, Error, MerkleDistributor, MerkleDistributorClient};
use soroban_sdk::testutils::Address as _;
use soroban_sdk::token::{StellarAssetClient, TokenClient};
use soroban_sdk::{vec, Address, Env};

#[test]
fn valid_invalid_and_double_claims() {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let x = Address::generate(&env);
    let y = Address::generate(&env);
    let token = env.register_stellar_asset_contract_v2(admin).address();
    let leaf_x = leaf_hash(&env, 0, &x, 100);
    let leaf_y = leaf_hash(&env, 1, &y, 200);
    let root = node_hash(&env, &leaf_x, &leaf_y);
    let id = env.register(MerkleDistributor, (token.clone(), root));
    StellarAssetClient::new(&env, &token).mint(&id, &300);
    let c = MerkleDistributorClient::new(&env, &id);
    let proof = vec![&env, leaf_y];

    assert_eq!(
        c.try_claim(&0, &x, &101, &proof),
        Err(Ok(Error::InvalidProof))
    );
    c.claim(&0, &x, &100, &proof);
    assert_eq!(TokenClient::new(&env, &token).balance(&x), 100);
    assert!(c.is_claimed(&0));
    assert!(!c.is_claimed(&1));
    assert_eq!(
        c.try_claim(&0, &x, &100, &proof),
        Err(Ok(Error::AlreadyClaimed))
    );
}
