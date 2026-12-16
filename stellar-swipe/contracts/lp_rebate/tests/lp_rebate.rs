use lp_rebate::{rebate_bps, LpRebate, LpRebateClient};
use soroban_sdk::testutils::Address as _;
use soroban_sdk::token::{StellarAssetClient, TokenClient};
use soroban_sdk::{Address, Env};

#[test]
fn tiers_follow_pool_share() {
    assert_eq!(rebate_bps(10, 100), 0);
    assert_eq!(rebate_bps(11, 100), 2_000);
    assert_eq!(rebate_bps(26, 100), 3_000);
}

#[test]
fn rebates_accrue_and_are_claimed() {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let big = Address::generate(&env);
    let small = Address::generate(&env);
    let pool = Address::generate(&env);
    let token = env.register_stellar_asset_contract_v2(admin).address();
    let id = env.register(LpRebate, (pool, token.clone()));
    StellarAssetClient::new(&env, &token).mint(&id, &1_000);
    let c = LpRebateClient::new(&env, &id);
    c.set_shares(&big, &95);
    c.set_shares(&small, &5);
    c.on_swap_fee(&1_000);
    assert_eq!(c.accrued(&small), 0);
    assert_eq!(c.claim(&big), 285);
    assert_eq!(TokenClient::new(&env, &token).balance(&big), 285);
}
