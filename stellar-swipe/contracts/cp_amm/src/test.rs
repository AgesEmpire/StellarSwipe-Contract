extern crate std;

use super::*;
use soroban_sdk::testutils::Address as _;
use soroban_sdk::token::{Client as TokenClient, StellarAssetClient};

struct Setup {
    env: Env,
    pool: CpAmmClient<'static>,
    admin: Address,
    token_a: Address,
    token_b: Address,
}

fn setup(fee_bps: u32, a: i128, b: i128) -> Setup {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let token_a = env.register_stellar_asset_contract_v2(admin.clone()).address();
    let token_b = env.register_stellar_asset_contract_v2(admin.clone()).address();
    let id = env.register(CpAmm, (admin.clone(), token_a.clone(), token_b.clone(), fee_bps));
    let pool = CpAmmClient::new(&env, &id);
    let lp = Address::generate(&env);
    StellarAssetClient::new(&env, &token_a).mint(&lp, &a);
    StellarAssetClient::new(&env, &token_b).mint(&lp, &b);
    pool.add_liquidity(&lp, &a, &b);
    Setup { env, pool, admin, token_a, token_b }
}

fn trader(s: &Setup, token: &Address, amount: i128) -> Address {
    let t = Address::generate(&s.env);
    StellarAssetClient::new(&s.env, token).mint(&t, &amount);
    t
}

/// Deterministic xorshift so the fuzz run is reproducible without extra deps.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn range(&mut self, lo: i128, hi: i128) -> i128 {
        lo + (self.next() as i128).rem_euclid(hi - lo)
    }
}

// ---- pure math (#1595) ----

#[test]
fn get_amount_out_matches_formula() {
    // 1_000 * 100 / (1_000 + 100) = 90.9 -> 90
    assert_eq!(get_amount_out(100, 1_000, 1_000), Ok(90));
    assert_eq!(get_amount_out(500, 2_000, 4_000), Ok(800));
}

#[test]
fn get_amount_out_rejects_bad_inputs() {
    assert_eq!(get_amount_out(0, 1_000, 1_000), Err(Error::InvalidAmount));
    assert_eq!(get_amount_out(-5, 1_000, 1_000), Err(Error::InvalidAmount));
    assert_eq!(get_amount_out(10, 0, 1_000), Err(Error::InsufficientLiquidity));
    assert_eq!(get_amount_out(10, 1_000, 0), Err(Error::InsufficientLiquidity));
    // Output would round to zero.
    assert_eq!(get_amount_out(1, 1_000_000, 10), Err(Error::InsufficientLiquidity));
}

#[test]
fn get_amount_out_overflow_is_an_error_not_a_panic() {
    assert_eq!(get_amount_out(i128::MAX, 1, i128::MAX), Err(Error::Overflow));
}

#[test]
fn check_invariant_rejects_decreasing_k() {
    assert_eq!(check_invariant(100, 100, 110, 91), Ok(()));
    assert_eq!(check_invariant(100, 100, 110, 90), Err(Error::InvariantViolated));
    assert_eq!(check_invariant(100, 100, 110, 0), Err(Error::InvariantViolated));
}

#[test]
fn fuzz_invariant_holds_for_random_swaps() {
    let mut rng = Rng(0x5eed_1595);
    for _ in 0..20_000 {
        let reserve_in = rng.range(1_000, 1_000_000_000_000_000);
        let reserve_out = rng.range(1_000, 1_000_000_000_000_000);
        let amount_in = rng.range(1, reserve_in * 4);
        let fee_bps = rng.range(0, MAX_FEE_BPS as i128 + 1) as u32;
        let (net, fee) = split_fee(amount_in, fee_bps).unwrap();
        assert_eq!(net + fee, amount_in);
        assert!(fee >= 0 && net >= 0);
        match get_amount_out(net, reserve_in, reserve_out) {
            Ok(out) => {
                assert!(out > 0 && out < reserve_out);
                check_invariant(reserve_in, reserve_out, reserve_in + net, reserve_out - out)
                    .expect("k must never decrease");
            }
            Err(e) => assert!(e == Error::InsufficientLiquidity || e == Error::InvalidAmount),
        }
    }
}

// ---- protocol fee (#1596) ----

#[test]
fn split_fee_rounds_fee_up() {
    assert_eq!(split_fee(10_000, 30), Ok((9_970, 30)));
    assert_eq!(split_fee(1, 30), Ok((0, 1)));
    assert_eq!(split_fee(1_000, 0), Ok((1_000, 0)));
}

#[test]
fn fee_is_deducted_before_amm_and_accumulated() {
    let s = setup(DEFAULT_FEE_BPS, 1_000_000, 1_000_000);
    let t = trader(&s, &s.token_a, 10_000);
    let expected = get_amount_out(9_970, 1_000_000, 1_000_000).unwrap();
    assert_eq!(s.pool.get_amount_out(&s.token_a, &10_000), expected);
    let out = s.pool.swap(&t, &s.token_a, &10_000, &expected);
    assert_eq!(out, expected);
    assert_eq!(s.pool.protocol_fees(), ProtocolFees { a: 30, b: 0 });
    let r = s.pool.reserves();
    assert_eq!(r.a, 1_000_000 + 9_970);
    assert_eq!(r.b, 1_000_000 - out);
    assert!(r.a * r.b >= 1_000_000i128 * 1_000_000);
    assert_eq!(TokenClient::new(&s.env, &s.token_b).balance(&t), out);
}

#[test]
fn admin_claims_accumulated_fees() {
    let s = setup(100, 5_000_000, 5_000_000);
    let ta = trader(&s, &s.token_a, 100_000);
    let tb = trader(&s, &s.token_b, 50_000);
    s.pool.swap(&ta, &s.token_a, &100_000, &0);
    s.pool.swap(&tb, &s.token_b, &50_000, &0);
    assert_eq!(s.pool.protocol_fees(), ProtocolFees { a: 1_000, b: 500 });

    let treasury = Address::generate(&s.env);
    let claimed = s.pool.claim_fees(&treasury);
    assert_eq!(claimed, ProtocolFees { a: 1_000, b: 500 });
    assert_eq!(TokenClient::new(&s.env, &s.token_a).balance(&treasury), 1_000);
    assert_eq!(TokenClient::new(&s.env, &s.token_b).balance(&treasury), 500);
    assert_eq!(s.pool.protocol_fees(), ProtocolFees { a: 0, b: 0 });

    // Reserves are untouched by the claim.
    let r = s.pool.reserves();
    let pool_addr = s.pool.address.clone();
    assert_eq!(TokenClient::new(&s.env, &s.token_a).balance(&pool_addr), r.a);
    assert_eq!(TokenClient::new(&s.env, &s.token_b).balance(&pool_addr), r.b);
}

#[test]
fn fee_bps_is_admin_configurable_and_bounded() {
    let s = setup(DEFAULT_FEE_BPS, 1_000_000, 1_000_000);
    assert_eq!(s.pool.fee_bps(), 30);
    s.pool.set_fee_bps(&5);
    assert_eq!(s.pool.fee_bps(), 5);
    assert_eq!(s.pool.try_set_fee_bps(&(MAX_FEE_BPS + 1)), Err(Ok(Error::InvalidFee)));
    let _ = &s.admin;
}

#[test]
fn swap_respects_min_out_and_unknown_token() {
    let s = setup(DEFAULT_FEE_BPS, 1_000_000, 1_000_000);
    let t = trader(&s, &s.token_a, 10_000);
    let quoted = s.pool.get_amount_out(&s.token_a, &10_000);
    assert_eq!(
        s.pool.try_swap(&t, &s.token_a, &10_000, &(quoted + 1)),
        Err(Ok(Error::SlippageExceeded))
    );
    let other = Address::generate(&s.env);
    assert_eq!(s.pool.try_swap(&t, &other, &10_000, &0), Err(Ok(Error::UnknownToken)));
}

#[test]
fn fuzz_contract_swaps_keep_k_non_decreasing() {
    let s = setup(DEFAULT_FEE_BPS, 1_000_000_000, 3_000_000_000);
    let mut rng = Rng(0xfee_1596);
    let mut k = 1_000_000_000i128 * 3_000_000_000;
    for i in 0..60 {
        let token = if i % 2 == 0 { s.token_a.clone() } else { s.token_b.clone() };
        let amt = rng.range(1_000, 200_000_000);
        let t = trader(&s, &token, amt);
        s.pool.swap(&t, &token, &amt, &0);
        let r = s.pool.reserves();
        let k_new = r.a * r.b;
        assert!(k_new >= k);
        k = k_new;
    }
}
