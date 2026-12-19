use lp_airdrop::{leaf_hash, node_hash, Error, LpAirdrop, LpAirdropClient};
use soroban_sdk::testutils::{Address as _, BytesN as _};
use soroban_sdk::token::{StellarAssetClient, TokenClient};
use soroban_sdk::{vec, Address, BytesN, Env};

struct Setup<'a> {
    env: Env,
    token: Address,
    client: LpAirdropClient<'a>,
    x: Address,
    y: Address,
    z: Address,
}

/// Three-leaf tree: root = H(H(lx, ly), lz).
fn setup<'a>() -> (Setup<'a>, BytesN<32>, BytesN<32>, BytesN<32>, BytesN<32>) {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let x = Address::generate(&env);
    let y = Address::generate(&env);
    let z = Address::generate(&env);
    let token = env.register_stellar_asset_contract_v2(admin.clone()).address();
    let id = env.register(LpAirdrop, ());
    let client = LpAirdropClient::new(&env, &id);
    client.initialize(&admin, &token);
    StellarAssetClient::new(&env, &token).mint(&id, &600);

    let lx = leaf_hash(&env, &x, 100);
    let ly = leaf_hash(&env, &y, 200);
    let lz = leaf_hash(&env, &z, 300);
    let xy = node_hash(&env, &lx, &ly);
    let root = node_hash(&env, &xy, &lz);
    client.set_root(&root);
    (Setup { env, token, client, x, y, z }, lx, ly, lz, xy)
}

#[test]
fn valid_proofs_are_accepted() {
    let (s, lx, ly, lz, xy) = setup();
    s.client.claim(&s.x, &vec![&s.env, ly, lz.clone()], &100);
    s.client.claim(&s.y, &vec![&s.env, lx, lz], &200);
    s.client.claim(&s.z, &vec![&s.env, xy], &300);
    let t = TokenClient::new(&s.env, &s.token);
    assert_eq!(t.balance(&s.x), 100);
    assert_eq!(t.balance(&s.y), 200);
    assert_eq!(t.balance(&s.z), 300);
    assert!(s.client.is_claimed(&s.x));
}

#[test]
fn invalid_proofs_are_rejected() {
    let (s, _lx, ly, lz, _xy) = setup();
    // Wrong amount.
    assert_eq!(
        s.client.try_claim(&s.x, &vec![&s.env, ly.clone(), lz.clone()], &101),
        Err(Ok(Error::InvalidProof))
    );
    // Proof for another address.
    assert_eq!(
        s.client.try_claim(&s.y, &vec![&s.env, ly, lz], &100),
        Err(Ok(Error::InvalidProof))
    );
    // Garbage sibling.
    let junk = BytesN::<32>::random(&s.env);
    assert_eq!(
        s.client.try_claim(&s.z, &vec![&s.env, junk], &300),
        Err(Ok(Error::InvalidProof))
    );
    assert_eq!(TokenClient::new(&s.env, &s.token).balance(&s.x), 0);
    assert!(!s.client.is_claimed(&s.x));
}

#[test]
fn double_claims_are_rejected() {
    let (s, _lx, _ly, _lz, xy) = setup();
    let proof = vec![&s.env, xy];
    s.client.claim(&s.z, &proof, &300);
    assert_eq!(
        s.client.try_claim(&s.z, &proof, &300),
        Err(Ok(Error::AlreadyClaimed))
    );
}

#[test]
fn new_root_opens_new_round() {
    let (s, _lx, _ly, _lz, xy) = setup();
    s.client.claim(&s.z, &vec![&s.env, xy], &300);
    let root2 = leaf_hash(&s.env, &s.z, 50);
    assert_eq!(s.client.set_root(&root2), 2);
    assert!(!s.client.is_claimed(&s.z));
    s.client.claim(&s.z, &vec![&s.env], &50);
    assert_eq!(TokenClient::new(&s.env, &s.token).balance(&s.z), 350);
}

#[test]
fn claim_before_root_fails() {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let token = env.register_stellar_asset_contract_v2(admin.clone()).address();
    let client = LpAirdropClient::new(&env, &env.register(LpAirdrop, ()));
    client.initialize(&admin, &token);
    assert_eq!(
        client.try_claim(&admin, &vec![&env], &1),
        Err(Ok(Error::RootNotSet))
    );
    assert_eq!(
        client.try_initialize(&admin, &token),
        Err(Ok(Error::AlreadyInitialized))
    );
}
