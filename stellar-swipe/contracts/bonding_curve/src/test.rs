use super::*;
use soroban_sdk::testutils::Address as _;
use soroban_sdk::token::{StellarAssetClient, TokenClient};

const BASE_PRICE: i128 = PRICE_SCALE; // 1 quote per token
const SLOPE: i128 = 1; // +1e-9 quote per token sold
const CURVE_SUPPLY: i128 = 1_000_000_000;
const AMM_SUPPLY: i128 = 200_000_000;
const TARGET: i128 = 600_000_000;

struct Setup {
    env: Env,
    curve: BondingCurveClient<'static>,
    token: Address,
    quote: Address,
}

fn setup() -> Setup {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let token = env.register_stellar_asset_contract_v2(admin.clone()).address();
    let quote = env.register_stellar_asset_contract_v2(admin.clone()).address();
    StellarAssetClient::new(&env, &token).mint(&admin, &(CURVE_SUPPLY + AMM_SUPPLY));
    let id = env.register(
        BondingCurve,
        (
            admin,
            token.clone(),
            quote.clone(),
            BASE_PRICE,
            SLOPE,
            CURVE_SUPPLY,
            AMM_SUPPLY,
            TARGET,
            30u32,
        ),
    );
    let curve = BondingCurveClient::new(&env, &id);
    curve.fund();
    Setup {
        env,
        curve,
        token,
        quote,
    }
}

fn user_with_quote(s: &Setup, amount: i128) -> Address {
    let u = Address::generate(&s.env);
    StellarAssetClient::new(&s.env, &s.quote).mint(&u, &amount);
    u
}

#[test]
fn buy_requires_funding() {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let token = env.register_stellar_asset_contract_v2(admin.clone()).address();
    let quote = env.register_stellar_asset_contract_v2(admin.clone()).address();
    let id = env.register(
        BondingCurve,
        (admin, token, quote, BASE_PRICE, SLOPE, CURVE_SUPPLY, AMM_SUPPLY, TARGET, 30u32),
    );
    let curve = BondingCurveClient::new(&env, &id);
    let buyer = Address::generate(&env);
    assert_eq!(curve.try_buy(&buyer, &1, &i128::MAX), Err(Ok(Error::NotFunded)));
}

#[test]
fn price_increases_linearly_with_supply() {
    let s = setup();
    assert_eq!(s.curve.current_price(), BASE_PRICE);
    let buyer = user_with_quote(&s, 1_000_000_000);

    let first = s.curve.buy(&buyer, &100_000_000, &i128::MAX);
    assert_eq!(first, 105_000_000); // 100M * 1 + 100M^2 / 2e9
    assert_eq!(s.curve.current_price(), BASE_PRICE + SLOPE * 100_000_000);

    let second = s.curve.buy(&buyer, &100_000_000, &i128::MAX);
    assert_eq!(second, 115_000_000);
    assert!(second > first);
    assert_eq!(s.curve.current_price(), BASE_PRICE + SLOPE * 200_000_000);
    assert_eq!(TokenClient::new(&s.env, &s.token).balance(&buyer), 200_000_000);

    let st = s.curve.state();
    assert_eq!(st.sold, 200_000_000);
    assert_eq!(st.quote_reserve, 220_000_000);
    assert!(!st.graduated);
}

#[test]
fn sell_walks_back_down_the_curve() {
    let s = setup();
    let buyer = user_with_quote(&s, 1_000_000_000);
    let paid = s.curve.buy(&buyer, &200_000_000, &i128::MAX);
    assert_eq!(paid, 220_000_000);

    let proceeds = s.curve.sell(&buyer, &100_000_000, &0);
    assert_eq!(proceeds, 115_000_000); // price of the last 100M bought
    assert_eq!(s.curve.current_price(), BASE_PRICE + SLOPE * 100_000_000);
    let st = s.curve.state();
    assert_eq!(st.quote_reserve, 105_000_000);
    assert_eq!(s.curve.quote_sell(&100_000_000), st.quote_reserve);
}

#[test]
fn slippage_limits_are_enforced() {
    let s = setup();
    let buyer = user_with_quote(&s, 1_000_000_000);
    assert_eq!(
        s.curve.try_buy(&buyer, &100_000_000, &104_999_999),
        Err(Ok(Error::SlippageExceeded))
    );
    s.curve.buy(&buyer, &100_000_000, &105_000_000);
    assert_eq!(
        s.curve.try_sell(&buyer, &100_000_000, &105_000_001),
        Err(Ok(Error::SlippageExceeded))
    );
}

#[test]
fn reaching_target_graduates_to_amm() {
    let s = setup();
    let buyer = user_with_quote(&s, 1_000_000_000);
    // 500M units cost 500M + 500M^2 / 2e9 = 625M >= 600M target.
    let cost = s.curve.buy(&buyer, &500_000_000, &i128::MAX);
    assert_eq!(cost, 625_000_000);

    let st = s.curve.state();
    assert!(st.graduated);
    assert_eq!(st.quote_reserve, 0);
    assert_eq!(st.amm_quote, 625_000_000);
    assert_eq!(st.amm_token, AMM_SUPPLY + (CURVE_SUPPLY - 500_000_000));

    // Curve trading is closed after graduation.
    assert_eq!(s.curve.try_buy(&buyer, &1, &i128::MAX), Err(Ok(Error::Graduated)));
    assert_eq!(s.curve.try_sell(&buyer, &1, &0), Err(Ok(Error::Graduated)));

    // The AMM is live: selling tokens into it pays out quote along x*y=k.
    let out = s.curve.swap(&buyer, &s.token, &10_000_000, &1);
    let net = 10_000_000 * 9_970 / 10_000;
    assert_eq!(out, 625_000_000 * net / (700_000_000 + net));
    let st2 = s.curve.state();
    assert_eq!(st2.amm_token, 710_000_000);
    assert_eq!(st2.amm_quote, 625_000_000 - out);
}

#[test]
fn below_target_does_not_graduate_and_swap_is_closed() {
    let s = setup();
    let buyer = user_with_quote(&s, 1_000_000_000);
    s.curve.buy(&buyer, &400_000_000, &i128::MAX); // 480M < 600M
    assert!(!s.curve.state().graduated);
    assert_eq!(
        s.curve.try_swap(&buyer, &s.quote, &1_000, &1),
        Err(Ok(Error::NotGraduated))
    );
}

#[test]
fn cannot_buy_past_curve_supply() {
    let s = setup();
    let buyer = user_with_quote(&s, 10_000_000_000);
    assert_eq!(
        s.curve.try_buy(&buyer, &(CURVE_SUPPLY + 1), &i128::MAX),
        Err(Ok(Error::ExceedsSupply))
    );
}
