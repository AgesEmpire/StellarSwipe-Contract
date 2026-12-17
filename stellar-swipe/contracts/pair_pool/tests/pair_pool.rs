use pair_pool::{DataKey, Error, PairPool, PairPoolClient, FEE_TIERS, TTL_EXTEND_TO};
use soroban_sdk::testutils::storage::{Instance as _, Persistent as _};
use soroban_sdk::testutils::{Address as _, Ledger as _, MockAuth, MockAuthInvoke};
use soroban_sdk::token::{StellarAssetClient, TokenClient};
use soroban_sdk::{Address, Env, IntoVal};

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
fn stable_swap_has_lower_slippage_than_constant_product() {
    // constant product pool
    let (_env1, cp_pool, user1, a1, _b1) = setup(5);
    cp_pool.add_liquidity(&user1, &1_000_000, &1_000_000);
    let cp_out = cp_pool.get_amount_out(&a1, &10_000);

    // stable pool with same reserves/fee
    let (_env2, stable_pool, user2, a2, _b2) = setup(5);
    stable_pool.add_liquidity(&user2, &1_000_000, &1_000_000);
    stable_pool.set_stable(&100);
    let stable_out = stable_pool.get_amount_out(&a2, &10_000);

    // StableSwap should give more output (lower slippage) for pegged assets.
    assert!(stable_out > cp_out);
    // Both should be positive and less than input.
    assert!(cp_out > 0);
    assert!(stable_out < 10_000);
}

#[test]
fn liquidity_mining_rewards_accrue_and_claim() {
    let (env, pool, user, _a, b) = setup(30);
    // user deposits liquidity (gets shares)
    pool.add_liquidity(&user, &100_000, &100_000);

    // configure reward token (use token b as reward token for simplicity) and rate
    // rate = 10 tokens per ledger
    pool.set_reward(&b, &10);
    // fund rewards (admin/user already has tokens; mint/transfer handled by mock auth)
    // fund from user balance
    pool.fund_rewards(&user, &1_000);

    // advance ledgers
    env.ledger().with_mut(|l| l.sequence_number = l.sequence_number + 10);

    let pending = pool.pending_rewards(&user);
    assert_eq!(pending, 100); // 10 ledgers * 10 tokens

    let claimed = pool.claim_rewards(&user);
    assert_eq!(claimed, 100);

    // after claim, no pending (same ledger)
    let pending_after = pool.pending_rewards(&user);
    assert_eq!(pending_after, 0);
}

#[test]
fn permit_style_offchain_auth_allows_swap_without_separate_approval_tx() {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let user = Address::generate(&env);
    let a = token(&env, &admin, &user);
    let b = token(&env, &admin, &user);
    let id = env.register(PairPool, (admin, a.clone(), b.clone(), 30u32));
    let pool = PairPoolClient::new(&env, &id);
    pool.add_liquidity(&user, &10_000, &10_000);

    // Simulate user-signed off-chain authorization entries (no on-chain approval tx).
    // The signed payload authorizes the swap and the token transfer sub-invocation.
    let amount_in: i128 = 1_000;
    let min_out: i128 = 0;
    env.mock_auths(&[MockAuth {
        address: &user,
        invoke: &MockAuthInvoke {
            contract: &pool.address,
            fn_name: "swap",
            args: (&user, &a, &amount_in, &min_out).into_val(&env),
            sub_invokes: &[MockAuthInvoke {
                contract: &a,
                fn_name: "transfer",
                args: (&user, &pool.address, &amount_in).into_val(&env),
                sub_invokes: &[],
            }],
        },
    }]);

    let out = pool.swap(&user, &a, &amount_in, &min_out);
    assert!(out > 0);
}
