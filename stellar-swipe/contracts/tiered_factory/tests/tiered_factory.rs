use soroban_sdk::testutils::Address as _;
use soroban_sdk::{Address, BytesN, Env};
use tiered_factory::{Error, TieredFactory, TieredFactoryClient, FEE_TIERS};

#[test]
fn every_tier_has_its_own_slot() {
    let env = Env::default();
    let admin = Address::generate(&env);
    let wasm = BytesN::from_array(&env, &[1; 32]);
    let f = TieredFactoryClient::new(&env, &env.register(TieredFactory, (admin, wasm)));
    let a = Address::generate(&env);
    let b = Address::generate(&env);
    for fee in FEE_TIERS {
        assert_eq!(f.try_get_pool(&a, &b, &fee), Err(Ok(Error::PoolNotFound)));
    }
    assert_eq!(f.try_get_pool(&a, &b, &7), Err(Ok(Error::InvalidFeeTier)));
    assert_eq!(f.try_get_pool(&a, &a, &30), Err(Ok(Error::IdenticalTokens)));
}
