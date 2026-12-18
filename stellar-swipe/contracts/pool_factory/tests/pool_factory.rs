#![cfg(test)]
use pool_factory::{Error, PoolFactory, PoolFactoryClient};
use soroban_sdk::testutils::Address as _;
use soroban_sdk::{Address, Env};

fn pair_pool_wasm() -> Vec<u8> {
    // Built from the workspace pair_pool contract (wasm32v1-none release).
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/wasm32v1-none/release/pair_pool.wasm");
    std::fs::read(path).expect("pair_pool.wasm must be built for this test")
}

#[test]
fn creates_pool_stores_address_and_rejects_duplicates() {
    let env = Env::default();
    env.mock_all_auths();

    let wasm_hash = env.deployer().upload_contract_wasm(pair_pool_wasm().as_slice());
    let factory = PoolFactoryClient::new(&env, &env.register(PoolFactory, (wasm_hash,)));

    let token_a = Address::generate(&env);
    let token_b = Address::generate(&env);

    // identity guard
    assert_eq!(
        factory.try_create_pool(&token_a, &token_a, &30),
        Err(Ok(Error::IdenticalTokens))
    );

    // deploys a new pool contract via env.deployer()
    let pool = factory.create_pool(&token_a, &token_b, &30);

    // stores mapping of token pair -> pool address (order-independent)
    assert_eq!(factory.get_pool(&token_a, &token_b), pool);
    assert_eq!(factory.get_pool(&token_b, &token_a), pool);

    // duplicate pool creation rejected
    assert_eq!(
        factory.try_create_pool(&token_b, &token_a, &30),
        Err(Ok(Error::PoolExists))
    );
}

#[test]
fn unknown_pair_returns_not_found() {
    let env = Env::default();
    let wasm_hash = env.deployer().upload_contract_wasm(pair_pool_wasm().as_slice());
    let factory = PoolFactoryClient::new(&env, &env.register(PoolFactory, (wasm_hash,)));
    let a = Address::generate(&env);
    let b = Address::generate(&env);
    assert_eq!(factory.try_get_pool(&a, &b), Err(Ok(Error::PoolNotFound)));
}
