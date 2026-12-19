use soroban_sdk::testutils::Address as _;
use soroban_sdk::token::{StellarAssetClient, TokenClient};
use soroban_sdk::{symbol_short, Address, Env};
use stellar_swipe::{amount_out, Error, StellarSwipeContract, StellarSwipeContractClient};

struct Ctx<'a> {
    env: Env,
    client: StellarSwipeContractClient<'a>,
    a: Address,
    b: Address,
    trader: Address,
}

fn setup<'a>() -> Ctx<'a> {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let trader = Address::generate(&env);
    let a = env.register_stellar_asset_contract_v2(admin.clone()).address();
    let b = env.register_stellar_asset_contract_v2(admin.clone()).address();
    StellarAssetClient::new(&env, &a).mint(&admin, &1_000_000);
    StellarAssetClient::new(&env, &b).mint(&admin, &1_000_000);
    StellarAssetClient::new(&env, &a).mint(&trader, &10_000);

    let client = StellarSwipeContractClient::new(&env, &env.register(StellarSwipeContract, ()));
    client.initialize(&admin, &30);
    client.add_liquidity(&a, &b, &100_000, &200_000);
    Ctx { env, client, a, b, trader }
}

#[test]
fn entry_point_initializes() {
    let c = setup();
    assert_eq!(c.client.ping(), symbol_short!("pong"));
    assert_eq!(c.client.version(), 1);
    assert_eq!(c.client.get_fee_bps(), 30);
    let other = Address::generate(&c.env);
    assert_eq!(
        c.client.try_initialize(&other, &30),
        Err(Ok(Error::AlreadyInitialized))
    );
}

#[test]
fn swap_happy_path() {
    let c = setup();
    let expected = amount_out(1_000, 100_000, 200_000, 30).unwrap();
    assert_eq!(c.client.quote(&c.a, &c.b, &1_000), expected);
    let out = c.client.swap(&c.trader, &c.a, &c.b, &1_000, &expected);
    assert_eq!(out, expected);
    assert!(out > 1_900 && out < 2_000);
    assert_eq!(TokenClient::new(&c.env, &c.b).balance(&c.trader), out);
    assert_eq!(TokenClient::new(&c.env, &c.a).balance(&c.trader), 9_000);
    assert_eq!(c.client.get_reserves(&c.a, &c.b), (101_000, 200_000 - out));
    assert_eq!(c.client.get_reserves(&c.b, &c.a), (200_000 - out, 101_000));
}

#[test]
fn swap_reverse_direction() {
    let c = setup();
    StellarAssetClient::new(&c.env, &c.b).mint(&c.trader, &5_000);
    let out = c.client.swap(&c.trader, &c.b, &c.a, &2_000, &1);
    assert_eq!(out, amount_out(2_000, 200_000, 100_000, 30).unwrap());
    assert_eq!(c.client.get_reserves(&c.a, &c.b), (100_000 - out, 202_000));
}

#[test]
fn swap_reverts_on_slippage() {
    let c = setup();
    let expected = c.client.quote(&c.a, &c.b, &1_000);
    assert_eq!(
        c.client.try_swap(&c.trader, &c.a, &c.b, &1_000, &(expected + 1)),
        Err(Ok(Error::SlippageExceeded))
    );
    // Nothing moved.
    assert_eq!(TokenClient::new(&c.env, &c.a).balance(&c.trader), 10_000);
    assert_eq!(c.client.get_reserves(&c.a, &c.b), (100_000, 200_000));
}

#[test]
fn swap_rejects_bad_input() {
    let c = setup();
    let x = Address::generate(&c.env);
    assert_eq!(
        c.client.try_swap(&c.trader, &c.a, &c.a, &1_000, &0),
        Err(Ok(Error::SameToken))
    );
    assert_eq!(
        c.client.try_swap(&c.trader, &c.a, &c.b, &0, &0),
        Err(Ok(Error::InvalidAmount))
    );
    assert_eq!(
        c.client.try_swap(&c.trader, &c.a, &x, &1_000, &0),
        Err(Ok(Error::PoolNotFound))
    );
}
