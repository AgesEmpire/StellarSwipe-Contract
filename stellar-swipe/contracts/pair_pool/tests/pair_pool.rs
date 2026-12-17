use pair_pool::{
    DataKey, Error, FeeTier, PairPool, PairPoolClient, Quote, FEE_TIERS, TTL_EXTEND_TO,
};
use soroban_sdk::testutils::storage::{Instance as _, Persistent as _};
use soroban_sdk::testutils::Address as _;
use soroban_sdk::token::{StellarAssetClient, TokenClient};
use soroban_sdk::{Address, Env};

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
fn fee_tier_enum_maps_and_outputs_match_tiers() {
    // Enum covers the supported tiers.
    assert_eq!(FeeTier::FiveBps.bps(), 5);
    assert_eq!(FeeTier::ThirtyBps.bps(), 30);
    assert_eq!(FeeTier::OneHundredBps.bps(), 100);
    assert_eq!(FeeTier::from_bps(5), Some(FeeTier::FiveBps));
    assert_eq!(FeeTier::from_bps(30), Some(FeeTier::ThirtyBps));
    assert_eq!(FeeTier::from_bps(100), Some(FeeTier::OneHundredBps));
    assert_eq!(FeeTier::from_bps(7), None);

    // Each fee tier produces the expected swap output (same inputs, different fee).
    // Pool: 100_000 / 100_000, swap in 10_000 of token A.
    // out = reserve_out * net / (reserve_in + net), net = amount_in * (10000-fee)/10000
    let expected = |fee_bps: u32| -> i128 {
        let amount_in: i128 = 10_000;
        let reserve_in: i128 = 100_000;
        let reserve_out: i128 = 100_000;
        let net = amount_in * (10_000 - fee_bps as i128) / 10_000;
        reserve_out * net / (reserve_in + net)
    };

    for tier in [FeeTier::FiveBps, FeeTier::ThirtyBps, FeeTier::OneHundredBps] {
        let (_env, pool, user, a, _b) = setup(tier.bps());
        assert_eq!(pool.fee_bps(), tier.bps());
        pool.add_liquidity(&user, &100_000, &100_000);
        let out = pool.swap(&user, &a, &10_000, &0);
        assert_eq!(out, expected(tier.bps()));
    }

    // Higher fee => lower output.
    let out_5 = {
        let (_e, p, u, a, _b) = setup(5);
        p.add_liquidity(&u, &100_000, &100_000);
        p.swap(&u, &a, &10_000, &0)
    };
    let out_30 = {
        let (_e, p, u, a, _b) = setup(30);
        p.add_liquidity(&u, &100_000, &100_000);
        p.swap(&u, &a, &10_000, &0)
    };
    let out_100 = {
        let (_e, p, u, a, _b) = setup(100);
        p.add_liquidity(&u, &100_000, &100_000);
        p.swap(&u, &a, &10_000, &0)
    };
    assert!(out_5 > out_30 && out_30 > out_100);
}

#[test]
fn skim_transfers_surplus_without_touching_reserves() {
    let (env, pool, user, a, b) = setup(30);
    pool.add_liquidity(&user, &10_000, &10_000);

    // Donate tokens directly to the pool (above tracked reserves).
    TokenClient::new(&env, &a).transfer(&user, &pool.address, &500);
    TokenClient::new(&env, &b).transfer(&user, &pool.address, &200);

    let recipient = Address::generate(&env);
    let skimmed = pool.skim(&recipient);
    assert_eq!(skimmed, (500, 200));

    // Surplus went to recipient; reserves stayed the same.
    assert_eq!(TokenClient::new(&env, &a).balance(&recipient), 500);
    assert_eq!(TokenClient::new(&env, &b).balance(&recipient), 200);
    let reserves = pool.reserves();
    assert_eq!((reserves.a, reserves.b), (10_000, 10_000));

    // Second skim has nothing to move.
    let skimmed_again = pool.skim(&recipient);
    assert_eq!(skimmed_again, (0, 0));
}

#[test]
fn quote_matches_swap_and_does_not_change_state() {
    let (env, pool, user, a, b) = setup(30);
    pool.add_liquidity(&user, &100_000, &100_000);

    let reserves_before = pool.reserves();
    let q = pool.quote(&a, &10_000, &b);
    let reserves_after = pool.reserves();

    // Read-only: no state changes.
    assert_eq!(reserves_before, reserves_after);
    assert_eq!(TokenClient::new(&env, &a).balance(&user), 900_000);

    // Quote reflects fee tier and price impact.
    let expected_out = {
        let amount_in: i128 = 10_000;
        let reserve_in: i128 = 100_000;
        let reserve_out: i128 = 100_000;
        let net = amount_in * (10_000 - 30) / 10_000;
        reserve_out * net / (reserve_in + net)
    };
    let ideal_out = 10_000i128 * 100_000 / 100_000;
    let expected_impact = (ideal_out - expected_out) * 10_000 / ideal_out;
    assert_eq!(
        q,
        Quote {
            output: expected_out,
            price_impact_bps: expected_impact,
        }
    );

    // Actual swap matches quoted output.
    let out = pool.swap(&user, &a, &10_000, &0);
    assert_eq!(out, q.output);
}

#[test]
fn quote_rejects_unknown_token_pair() {
    let (_env, pool, user, a, _b) = setup(30);
    pool.add_liquidity(&user, &100_000, &100_000);
    // token_out must be the other pool token
    assert_eq!(
        pool.try_quote(&a, &1_000, &a),
        Err(Ok(Error::UnknownToken))
    );
}
