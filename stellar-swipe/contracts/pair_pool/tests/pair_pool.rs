use pair_pool::{DataKey, Error, PairPool, PairPoolClient, FEE_TIERS, TTL_EXTEND_TO};
use soroban_sdk::testutils::storage::{Instance as _, Persistent as _};
use soroban_sdk::testutils::Address as _;
use soroban_sdk::token::{StellarAssetClient, TokenClient};
use soroban_sdk::{contract, contractimpl, Address, Env};

#[contract]
pub struct MockRouter;

#[contractimpl]
impl MockRouter {
    pub fn do_swap(
        env: Env,
        pool: Address,
        token_in: Address,
        amount_in: i128,
        min_out: i128,
    ) -> i128 {
        let client = PairPoolClient::new(&env, &pool);
        let caller = env.current_contract_address();
        client.swap_exact_in(&caller, &token_in, &amount_in, &min_out)
    }
}

fn token(env: &Env, admin: &Address, user: &Address) -> Address {
    let id = env.register_stellar_asset_contract_v2(admin.clone()).address();
    StellarAssetClient::new(env, &id).mint(user, &1_000_000);
    id
}

fn setup<'a>(fee: u32) -> (Env, PairPoolClient<'a>, Address, Address, Address) {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let user = Address::generate(&env);
    let a = token(&env, &admin, &user);
    let b = token(&env, &admin, &user);
    let id = env.register(PairPool, (admin, a.clone(), b.clone(), fee));
    let pool = PairPoolClient::new(&env, &id);
    (env, pool, user, a, b)
}

#[test]
fn ratio_is_enforced_and_excess_is_not_taken() {
    let (_env, pool, user, _a, _b) = setup(30);
    pool.add_liquidity(&user, &10_000, &20_000);
    assert_eq!(
        pool.try_add_liquidity(&user, &1_000, &3_000),
        Err(Ok(Error::RatioOutOfTolerance))
    );
    let (used_a, used_b, _) = pool.add_liquidity(&user, &1_000, &2_000);
    assert_eq!((used_a, used_b), (1_000, 2_000));
    let (used_a, used_b, _) = pool.add_liquidity(&user, &1_000, &2_010);
    assert_eq!((used_a, used_b), (1_000, 2_000));
}

#[test]
fn every_fee_tier_charges_its_own_fee() {
    let mut previous = i128::MAX;
    for fee in FEE_TIERS {
        let (_env, pool, user, a, _b) = setup(fee);
        assert_eq!(pool.fee_bps(), fee);
        pool.add_liquidity(&user, &100_000, &100_000);
        let out = pool.swap(&user, &a, &10_000, &0);
        assert!(out < previous);
        previous = out;
    }
}

#[test]
fn only_surplus_tokens_can_be_recovered() {
    let (env, pool, user, a, _b) = setup(30);
    pool.add_liquidity(&user, &10_000, &10_000);
    assert_eq!(
        pool.try_recover_token(&a, &1, &user),
        Err(Ok(Error::ReservedForPool))
    );
    TokenClient::new(&env, &a).transfer(&user, &pool.address, &500);
    pool.recover_token(&a, &500, &user);
    assert_eq!(pool.reserves().a, 10_000);
}

#[test]
fn rescue_tokens_moves_surplus_and_rejects_reserves() {
    let (env, pool, user, a, _b) = setup(30);
    pool.add_liquidity(&user, &10_000, &10_000);

    // Cannot rescue pool reserves.
    assert_eq!(
        pool.try_rescue_tokens(&a, &1, &user),
        Err(Ok(Error::ReservedForPool))
    );

    // Rescue surplus sent directly to the contract.
    let recipient = Address::generate(&env);
    TokenClient::new(&env, &a).transfer(&user, &pool.address, &500);
    pool.rescue_tokens(&a, &500, &recipient);
    assert_eq!(TokenClient::new(&env, &a).balance(&recipient), 500);
    assert_eq!(pool.reserves().a, 10_000);
}

#[test]
fn ttls_are_extended() {
    let (env, pool, user, _a, _b) = setup(30);
    pool.add_liquidity(&user, &10_000, &10_000);
    env.as_contract(&pool.address, || {
        assert_eq!(env.storage().instance().get_ttl(), TTL_EXTEND_TO);
        let key = DataKey::Shares(user.clone());
        assert_eq!(env.storage().persistent().get_ttl(&key), TTL_EXTEND_TO);
    });
}

#[test]
fn sync_updates_reserves_after_direct_transfer() {
    let (env, pool, user, a, b) = setup(30);
    pool.add_liquidity(&user, &10_000, &10_000);
    // Simulate direct token transfers to the pool (not through swap/liquidity).
    TokenClient::new(&env, &a).transfer(&user, &pool.address, &500);
    TokenClient::new(&env, &b).transfer(&user, &pool.address, &200);

    let before = pool.reserves();
    assert_eq!((before.a, before.b), (10_000, 10_000));

    let synced = pool.sync();
    assert_eq!((synced.a, synced.b), (10_500, 10_200));
    assert_eq!(pool.reserves().a, 10_500);
    assert_eq!(pool.reserves().b, 10_200);
}

#[test]
fn swap_exact_out_delivers_exact_amount_and_enforces_max_input() {
    let (env, pool, user, a, b) = setup(30);
    pool.add_liquidity(&user, &100_000, &100_000);

    let out_before = TokenClient::new(&env, &b).balance(&user);
    let in_before = TokenClient::new(&env, &a).balance(&user);

    // Request exactly 1_000 token_b out.
    let amount_in = pool.swap_exact_out(&user, &a, &b, &1_000, &2_000);

    let out_after = TokenClient::new(&env, &b).balance(&user);
    let in_after = TokenClient::new(&env, &a).balance(&user);

    assert_eq!(out_after - out_before, 1_000);
    assert_eq!(in_before - in_after, amount_in);
    assert!(amount_in > 1_000); // fee + slippage means input > output in balanced pool
    assert!(amount_in <= 2_000);

    // max_amount_in too low should revert.
    assert_eq!(
        pool.try_swap_exact_out(&user, &a, &b, &1_000, &1),
        Err(Ok(Error::SlippageExceeded))
    );
}

#[test]
fn swap_exact_in_allows_only_allowlisted_router_contract() {
    let (env, pool, user, a, b) = setup(30);
    env.mock_all_auths_allowing_non_root_auth();
    pool.add_liquidity(&user, &100_000, &100_000);

    let router_id = env.register(MockRouter, ());
    let router = MockRouterClient::new(&env, &router_id);

    // Fund router contract with token A for the swap.
    TokenClient::new(&env, &a).transfer(&user, &router_id, &5_000);

    // Not allowlisted => rejected.
    assert_eq!(
        pool.try_swap_exact_in(&router_id, &a, &1_000, &0),
        Err(Ok(Error::CallerNotAllowed))
    );

    // Allowlist router and perform cross-contract swap via router contract client.
    pool.set_router(&router_id, &true);
    assert!(pool.is_router_allowed(&router_id));

    let out = router.do_swap(&pool.address, &a, &1_000, &0);
    assert!(out > 0);
    assert_eq!(TokenClient::new(&env, &b).balance(&router_id), out);
}
