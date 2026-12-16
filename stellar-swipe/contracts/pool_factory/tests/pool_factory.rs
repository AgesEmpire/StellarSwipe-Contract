use pool_factory::{DataKey, Error, PoolFactory, PoolFactoryClient};
use soroban_sdk::testutils::Address as _;
use soroban_sdk::{Address, BytesN, Env};

#[test]
fn lookups_ignore_order_and_duplicates_are_refused() {
    let env = Env::default();
    let wasm = BytesN::from_array(&env, &[1; 32]);
    let f = PoolFactoryClient::new(&env, &env.register(PoolFactory, (wasm,)));
    let a = Address::generate(&env);
    let b = Address::generate(&env);
    assert_eq!(f.try_get_pool(&a, &b), Err(Ok(Error::PoolNotFound)));
    assert_eq!(f.try_create_pool(&a, &a), Err(Ok(Error::IdenticalTokens)));

    let pool = Address::generate(&env);
    let (lo, hi) = if a < b {
        (a.clone(), b.clone())
    } else {
        (b.clone(), a.clone())
    };
    env.as_contract(&f.address, || {
        env.storage().persistent().set(&DataKey::Pool(lo, hi), &pool);
    });
    assert_eq!(f.get_pool(&b, &a), pool);
    assert_eq!(f.try_create_pool(&b, &a), Err(Ok(Error::PoolExists)));
}
