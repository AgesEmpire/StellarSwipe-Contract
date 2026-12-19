#![cfg(test)]
extern crate std;

use super::*;
use soroban_sdk::{testutils::Address as _, token::StellarAssetClient};

struct Ctx {
    env: Env,
    pool: LiquidityPoolClient<'static>,
    ta: token::Client<'static>,
    tb: token::Client<'static>,
}

fn setup() -> Ctx {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let a = env.register_stellar_asset_contract_v2(admin.clone()).address();
    let b = env.register_stellar_asset_contract_v2(admin).address();
    let id = env.register(LiquidityPool, ());
    Ctx {
        pool: LiquidityPoolClient::new(&env, &id),
        ta: token::Client::new(&env, &a),
        tb: token::Client::new(&env, &b),
        env,
    }
}

/// Mint to `user` and approve the pool to pull via `transfer_from`.
fn fund(c: &Ctx, user: &Address, amount: i128) {
    let exp = c.env.ledger().sequence() + 10_000;
    for t in [&c.ta, &c.tb] {
        StellarAssetClient::new(&c.env, &t.address).mint(user, &amount);
        t.approve(user, &c.pool.address, &amount, &exp);
    }
}

#[test]
fn storage_round_trip() {
    let c = setup();
    let data = PoolData {
        reserve_a: 11,
        reserve_b: 22,
        total_shares: 33,
    };
    c.env.as_contract(&c.pool.address, || {
        assert_eq!(read_pool(&c.env, &c.ta.address, &c.tb.address), None);
        write_pool(&c.env, &c.ta.address, &c.tb.address, &data);
        assert_eq!(read_pool(&c.env, &c.ta.address, &c.tb.address), Some(data.clone()));
        let stored: PoolData = c
            .env
            .storage()
            .persistent()
            .get(&DataKey::Pool(c.ta.address.clone(), c.tb.address.clone()))
            .unwrap();
        assert_eq!(stored, data);
    });
}

#[test]
fn first_deposit_uses_geometric_mean() {
    let c = setup();
    let u = Address::generate(&c.env);
    fund(&c, &u, 10_000);
    let (a, b, s) = c
        .pool
        .add_liquidity(&u, &c.ta.address, &c.tb.address, &1_000, &4_000, &0);
    assert_eq!((a, b, s), (1_000, 4_000, 2_000));
    assert_eq!(c.ta.balance(&c.pool.address), 1_000);
    assert_eq!(c.tb.balance(&c.pool.address), 4_000);
    assert_eq!(c.ta.balance(&u), 9_000);
    // Allowance consumed by transfer_from.
    assert_eq!(c.ta.allowance(&u, &c.pool.address), 9_000);
    let p = c.pool.get_pool(&c.ta.address, &c.tb.address);
    assert_eq!((p.reserve_a, p.reserve_b, p.total_shares), (1_000, 4_000, 2_000));
    assert_eq!(c.pool.shares(&c.ta.address, &c.tb.address, &u), 2_000);
}

#[test]
fn subsequent_deposit_is_proportional() {
    let c = setup();
    let u1 = Address::generate(&c.env);
    let u2 = Address::generate(&c.env);
    fund(&c, &u1, 10_000);
    fund(&c, &u2, 10_000);
    c.pool
        .add_liquidity(&u1, &c.ta.address, &c.tb.address, &1_000, &4_000, &0);
    // Offers excess B; only the proportional 2_000 B is pulled.
    let (a, b, s) = c
        .pool
        .add_liquidity(&u2, &c.ta.address, &c.tb.address, &500, &5_000, &1_000);
    assert_eq!((a, b, s), (500, 2_000, 1_000));
    assert_eq!(c.tb.balance(&u2), 8_000);
    let p = c.pool.get_pool(&c.ta.address, &c.tb.address);
    assert_eq!((p.reserve_a, p.reserve_b, p.total_shares), (1_500, 6_000, 3_000));
}

#[test]
fn reversed_token_order_hits_same_pool() {
    let c = setup();
    let u = Address::generate(&c.env);
    fund(&c, &u, 10_000);
    c.pool
        .add_liquidity(&u, &c.ta.address, &c.tb.address, &1_000, &4_000, &0);
    let (b, a, _) = c
        .pool
        .add_liquidity(&u, &c.tb.address, &c.ta.address, &400, &100, &0);
    assert_eq!((a, b), (100, 400));
    let p = c.pool.get_pool(&c.tb.address, &c.ta.address);
    assert_eq!((p.reserve_a, p.reserve_b), (4_400, 1_100));
}

#[test]
fn add_liquidity_min_shares_reverts() {
    let c = setup();
    let u = Address::generate(&c.env);
    fund(&c, &u, 10_000);
    let r = c
        .pool
        .try_add_liquidity(&u, &c.ta.address, &c.tb.address, &1_000, &4_000, &2_001);
    assert_eq!(r, Err(Ok(Error::SlippageExceeded)));
    assert_eq!(c.ta.balance(&u), 10_000);
}

#[test]
fn identical_tokens_rejected() {
    let c = setup();
    let u = Address::generate(&c.env);
    let r = c
        .pool
        .try_add_liquidity(&u, &c.ta.address, &c.ta.address, &1, &1, &0);
    assert_eq!(r, Err(Ok(Error::IdenticalTokens)));
}

#[test]
fn partial_withdrawal() {
    let c = setup();
    let u = Address::generate(&c.env);
    fund(&c, &u, 10_000);
    c.pool
        .add_liquidity(&u, &c.ta.address, &c.tb.address, &1_000, &4_000, &0);
    let (a, b) = c
        .pool
        .remove_liquidity(&u, &c.ta.address, &c.tb.address, &500, &250, &1_000);
    assert_eq!((a, b), (250, 1_000));
    assert_eq!(c.ta.balance(&u), 9_250);
    assert_eq!(c.tb.balance(&u), 7_000);
    assert_eq!(c.pool.shares(&c.ta.address, &c.tb.address, &u), 1_500);
    let p = c.pool.get_pool(&c.ta.address, &c.tb.address);
    assert_eq!((p.reserve_a, p.reserve_b, p.total_shares), (750, 3_000, 1_500));
}

#[test]
fn full_withdrawal() {
    let c = setup();
    let u = Address::generate(&c.env);
    fund(&c, &u, 10_000);
    c.pool
        .add_liquidity(&u, &c.ta.address, &c.tb.address, &1_000, &4_000, &0);
    let (a, b) = c
        .pool
        .remove_liquidity(&u, &c.ta.address, &c.tb.address, &2_000, &0, &0);
    assert_eq!((a, b), (1_000, 4_000));
    assert_eq!(c.ta.balance(&u), 10_000);
    assert_eq!(c.tb.balance(&u), 10_000);
    assert_eq!(c.ta.balance(&c.pool.address), 0);
    assert_eq!(c.pool.shares(&c.ta.address, &c.tb.address, &u), 0);
    let p = c.pool.get_pool(&c.ta.address, &c.tb.address);
    assert_eq!((p.reserve_a, p.reserve_b, p.total_shares), (0, 0, 0));
}

#[test]
fn remove_liquidity_slippage_reverts() {
    let c = setup();
    let u = Address::generate(&c.env);
    fund(&c, &u, 10_000);
    c.pool
        .add_liquidity(&u, &c.ta.address, &c.tb.address, &1_000, &4_000, &0);
    let r = c
        .pool
        .try_remove_liquidity(&u, &c.ta.address, &c.tb.address, &500, &251, &0);
    assert_eq!(r, Err(Ok(Error::SlippageExceeded)));
    let r = c
        .pool
        .try_remove_liquidity(&u, &c.ta.address, &c.tb.address, &500, &0, &1_001);
    assert_eq!(r, Err(Ok(Error::SlippageExceeded)));
    // Nothing changed.
    assert_eq!(c.pool.shares(&c.ta.address, &c.tb.address, &u), 2_000);
    assert_eq!(c.ta.balance(&c.pool.address), 1_000);
}

#[test]
fn remove_more_than_held_reverts() {
    let c = setup();
    let u = Address::generate(&c.env);
    let other = Address::generate(&c.env);
    fund(&c, &u, 10_000);
    c.pool
        .add_liquidity(&u, &c.ta.address, &c.tb.address, &1_000, &4_000, &0);
    let r = c
        .pool
        .try_remove_liquidity(&other, &c.ta.address, &c.tb.address, &1, &0, &0);
    assert_eq!(r, Err(Ok(Error::InsufficientShares)));
}

#[test]
#[should_panic]
fn deposit_without_allowance_fails() {
    let c = setup();
    let u = Address::generate(&c.env);
    StellarAssetClient::new(&c.env, &c.ta.address).mint(&u, &1_000);
    StellarAssetClient::new(&c.env, &c.tb.address).mint(&u, &1_000);
    c.pool
        .add_liquidity(&u, &c.ta.address, &c.tb.address, &100, &100, &0);
}
