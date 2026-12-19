extern crate std;

use super::*;
use soroban_sdk::testutils::{Address as _, Ledger};
use soroban_sdk::token::StellarAssetClient;

struct Setup {
    env: Env,
    pool: WeightedPoolClient<'static>,
    token_a: Address,
    token_b: Address,
    lp: Address,
}

const RESERVE_A: i128 = 8_000_000_000;
const RESERVE_B: i128 = 2_000_000_000;

fn setup(weight_a: u32, weight_b: u32, fee_bps: u32, a: i128, b: i128) -> Setup {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let token_a = env.register_stellar_asset_contract_v2(admin.clone()).address();
    let token_b = env.register_stellar_asset_contract_v2(admin.clone()).address();
    let pool_id = env.register(
        WeightedPool,
        (admin, token_a.clone(), token_b.clone(), weight_a, weight_b, fee_bps),
    );
    let pool = WeightedPoolClient::new(&env, &pool_id);
    let lp = Address::generate(&env);
    StellarAssetClient::new(&env, &token_a).mint(&lp, &a);
    StellarAssetClient::new(&env, &token_b).mint(&lp, &b);
    pool.add_liquidity(&lp, &a, &b, &1);
    Setup {
        env,
        pool,
        token_a,
        token_b,
        lp,
    }
}

fn trader(s: &Setup, token: &Address, amount: i128) -> Address {
    let t = Address::generate(&s.env);
    StellarAssetClient::new(&s.env, token).mint(&t, &amount);
    t
}

fn expected_out(r_in: i128, w_in: u32, r_out: i128, w_out: u32, amount_in: i128, fee_bps: u32) -> f64 {
    let net = amount_in as f64 * (10_000.0 - fee_bps as f64) / 10_000.0;
    let base = r_in as f64 / (r_in as f64 + net);
    r_out as f64 * (1.0 - base.powf(w_in as f64 / w_out as f64))
}

fn assert_close(actual: i128, expected: f64) {
    let diff = (actual as f64 - expected).abs();
    assert!(
        diff <= 2.0 + expected * 1e-9,
        "actual {actual} expected {expected}"
    );
    assert!(actual as f64 <= expected + 1.0, "pool must never overpay");
}

#[test]
fn weights_must_sum_to_one_hundred_percent() {
    let env = Env::default();
    let admin = Address::generate(&env);
    let a = Address::generate(&env);
    let b = Address::generate(&env);
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        env.register(WeightedPool, (admin.clone(), a.clone(), b.clone(), 7_000u32, 2_000u32, 30u32));
    }));
    assert!(res.is_err());
}

#[test]
fn math_ln_exp_roundtrip() {
    for x in [ONE / 1_000, ONE / 3, ONE, 2 * ONE, 12_345 * ONE] {
        let back = math::exp(math::ln(x).unwrap()).unwrap();
        let err = (back - x).abs();
        assert!(err <= x / 1_000_000_000_000 + 10, "x={x} back={back}");
    }
    let half_pow = math::pow(ONE / 4, ONE / 2).unwrap(); // 0.25^0.5
    assert!((half_pow - ONE / 2).abs() < 1_000_000);
}

#[test]
fn swap_a_for_b_matches_weighted_formula() {
    let s = setup(8_000, 2_000, 30, RESERVE_A, RESERVE_B);
    let amount = 100_000_000;
    let t = trader(&s, &s.token_a, amount);
    let out = s.pool.swap(&t, &s.token_a, &amount, &1);
    assert_close(out, expected_out(RESERVE_A, 8_000, RESERVE_B, 2_000, amount, 30));
    let r = s.pool.reserves();
    assert_eq!(r.a, RESERVE_A + amount);
    assert_eq!(r.b, RESERVE_B - out);
}

#[test]
fn swap_b_for_a_matches_weighted_formula() {
    let s = setup(8_000, 2_000, 30, RESERVE_A, RESERVE_B);
    let amount = 50_000_000;
    let t = trader(&s, &s.token_b, amount);
    let out = s.pool.swap(&t, &s.token_b, &amount, &1);
    assert_close(out, expected_out(RESERVE_B, 2_000, RESERVE_A, 8_000, amount, 30));
}

#[test]
fn equal_weights_match_constant_product() {
    let s = setup(5_000, 5_000, 0, 1_000_000_000, 1_000_000_000);
    let amount = 10_000_000;
    let t = trader(&s, &s.token_a, amount);
    let out = s.pool.swap(&t, &s.token_a, &amount, &1);
    let cp = 1_000_000_000i128 * amount / (1_000_000_000 + amount);
    assert!((out - cp).abs() <= 2, "out {out} cp {cp}");
}

#[test]
fn invariant_preserved_without_fee_and_grows_with_fee() {
    let s = setup(8_000, 2_000, 0, RESERVE_A, RESERVE_B);
    let k0 = s.pool.invariant_ln();
    let t = trader(&s, &s.token_a, 500_000_000);
    s.pool.swap(&t, &s.token_a, &500_000_000, &1);
    let k1 = s.pool.invariant_ln();
    assert!(k1 >= k0, "invariant must not decrease");
    assert!(k1 - k0 < ONE / 1_000_000_000, "zero-fee swap keeps k: {k0} -> {k1}");

    let f = setup(8_000, 2_000, 30, RESERVE_A, RESERVE_B);
    let k0 = f.pool.invariant_ln();
    let t = trader(&f, &f.token_b, 300_000_000);
    f.pool.swap(&t, &f.token_b, &300_000_000, &1);
    assert!(f.pool.invariant_ln() > k0);
}

#[test]
fn spot_price_reflects_weights() {
    let s = setup(8_000, 2_000, 30, RESERVE_A, RESERVE_B);
    // (2e9 / 0.2) / (8e9 / 0.8) = 1
    assert_eq!(s.pool.spot_price(), ONE);
}

#[test]
fn proportional_liquidity_round_trip() {
    let s = setup(8_000, 2_000, 30, RESERVE_A, RESERVE_B);
    let lp2 = Address::generate(&s.env);
    StellarAssetClient::new(&s.env, &s.token_a).mint(&lp2, &800);
    StellarAssetClient::new(&s.env, &s.token_b).mint(&lp2, &1_000);
    let (used_a, used_b, shares) = s.pool.add_liquidity(&lp2, &800, &1_000, &1);
    assert_eq!((used_a, used_b), (800, 200));
    let (out_a, out_b) = s.pool.remove_liquidity(&lp2, &shares, &0, &0);
    assert!(out_a <= used_a && out_b <= used_b);
    assert_eq!(s.pool.shares(&lp2), 0);
    assert!(s.pool.shares(&s.lp) > 0);
}

fn enable_arb(s: &Setup) -> Address {
    let keeper = Address::generate(&s.env);
    s.pool.set_arb_config(&keeper, &100, &70, &600);
    s.pool.update_reference_price(&ONE);
    keeper
}

#[test]
fn small_swap_within_threshold_pays_base_fee() {
    let s = setup(8_000, 2_000, 30, RESERVE_A, RESERVE_B);
    enable_arb(&s);
    let (_, fee) = s.pool.get_amount_out(&s.token_a, &1_000_000);
    assert_eq!(fee, 30);
    let t = trader(&s, &s.token_a, 1_000_000);
    s.pool.swap(&t, &s.token_a, &1_000_000, &1);
    assert_eq!(s.pool.surcharge_totals(), SurchargeTotals::default());
}

#[test]
fn swap_deviating_from_reference_pays_surcharge() {
    let s = setup(8_000, 2_000, 30, RESERVE_A, RESERVE_B);
    enable_arb(&s);
    let amount = 400_000_000; // moves the spot price ~22% below the reference
    let (quoted, fee) = s.pool.get_amount_out(&s.token_a, &amount);
    assert_eq!(fee, 100);
    assert_close(quoted, expected_out(RESERVE_A, 8_000, RESERVE_B, 2_000, amount, 100));
    let t = trader(&s, &s.token_a, amount);
    let out = s.pool.swap(&t, &s.token_a, &amount, &1);
    assert_eq!(out, quoted);
    assert_eq!(
        s.pool.surcharge_totals(),
        SurchargeTotals { a: amount * 70 / 10_000, b: 0 }
    );
}

#[test]
fn stale_reference_price_is_ignored() {
    let s = setup(8_000, 2_000, 30, RESERVE_A, RESERVE_B);
    enable_arb(&s);
    s.env.ledger().with_mut(|l| l.timestamp += 601);
    let (_, fee) = s.pool.get_amount_out(&s.token_a, &400_000_000);
    assert_eq!(fee, 30);
}

#[test]
fn keeper_can_refresh_reference_price() {
    let s = setup(8_000, 2_000, 30, RESERVE_A, RESERVE_B);
    enable_arb(&s);
    s.env.ledger().with_mut(|l| l.timestamp += 500);
    s.pool.update_reference_price(&(ONE * 78 / 100));
    let r = s.pool.reference_price().unwrap();
    assert_eq!(r.price, ONE * 78 / 100);
    assert_eq!(r.updated_at, s.env.ledger().timestamp());
    // The same large swap now moves the price *towards* the reference.
    let (_, fee) = s.pool.get_amount_out(&s.token_a, &400_000_000);
    assert_eq!(fee, 30);
}

#[test]
fn surcharge_is_distributed_to_lps() {
    let amount = 400_000_000;
    let plain = setup(8_000, 2_000, 30, RESERVE_A, RESERVE_B);
    let t = trader(&plain, &plain.token_a, amount);
    plain.pool.swap(&t, &plain.token_a, &amount, &1);

    let arb = setup(8_000, 2_000, 30, RESERVE_A, RESERVE_B);
    enable_arb(&arb);
    let t = trader(&arb, &arb.token_a, amount);
    arb.pool.swap(&t, &arb.token_a, &amount, &1);

    let shares = plain.pool.shares(&plain.lp);
    assert_eq!(shares, arb.pool.shares(&arb.lp));
    let (pa, pb) = plain.pool.remove_liquidity(&plain.lp, &shares, &0, &0);
    let (aa, ab) = arb.pool.remove_liquidity(&arb.lp, &shares, &0, &0);
    // Same token_a in, less token_b paid out: the LP keeps the difference.
    assert_eq!(pa, aa);
    assert!(ab > pb, "LP should earn the surcharge: {ab} vs {pb}");
}
