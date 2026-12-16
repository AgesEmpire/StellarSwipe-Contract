use range_pool::{RangePool, RangePoolClient, SCALE};
use soroban_sdk::testutils::{Address as _, Ledger as _};
use soroban_sdk::token::StellarAssetClient;
use soroban_sdk::{Address, Env};

fn setup<'a>() -> (Env, RangePoolClient<'a>, Address) {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let user = Address::generate(&env);
    let t0 = env.register_stellar_asset_contract_v2(admin.clone()).address();
    let t1 = env.register_stellar_asset_contract_v2(admin.clone()).address();
    StellarAssetClient::new(&env, &t0).mint(&user, &1_000_000_000);
    StellarAssetClient::new(&env, &t1).mint(&user, &1_000_000_000);
    let id = env.register(RangePool, (t0, t1, 0i32));
    let pool = RangePoolClient::new(&env, &id);
    (env, pool, user)
}

#[test]
fn liquidity_is_inactive_outside_its_range() {
    let (_env, pool, user) = setup();
    let (in0, in1) = pool.mint_position(&user, &1_000, &2_000, &1_000_000_000);
    assert!(in0 > 0);
    assert_eq!(in1, 0);
    assert_eq!(pool.active_liquidity(), 0);
    pool.mint_position(&user, &-100, &100, &500_000_000);
    assert_eq!(pool.active_liquidity(), 500_000_000);
    pool.burn_position(&user, &-100, &100);
    assert_eq!(pool.active_liquidity(), 0);
}

#[test]
fn twap_weights_each_price_by_time() {
    let (env, pool, user) = setup();
    pool.mint_position(&user, &-1_000, &1_000, &1_000_000_000);
    env.ledger().with_mut(|l| l.timestamp = 100);
    pool.swap(&user, &true, &1_000_000, &0);
    let after = pool.price();
    assert!(after < SCALE);
    env.ledger().with_mut(|l| l.timestamp = 200);
    assert_eq!(pool.get_twap(&100), after);
    assert_eq!(pool.get_twap(&200), (SCALE + after) / 2);
}
