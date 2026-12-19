use pair_pool::{
    DataKey, Error, FeeTier, PairPool, PairPoolClient, Quote, BASE_SLIPPAGE_BPS, FEE_TIERS,
    PRICE_SCALE, STATS_WINDOW_LEDGERS, TTL_EXTEND_TO,
};
use soroban_sdk::testutils::storage::{Instance as _, Persistent as _};
use soroban_sdk::testutils::{Address as _, Ledger as _, MockAuth, MockAuthInvoke};
use soroban_sdk::token::{StellarAssetClient, TokenClient};
use soroban_sdk::{contract, contractimpl, Address, Env, IntoVal};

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
}

// ---------------------------------------------------------------------------
// Amplification ramp (issue #1572)
// ---------------------------------------------------------------------------

fn stable_setup<'a>(amp: u32) -> (Env, PairPoolClient<'a>, Address, Address, Address) {
    let (env, pool, user, a, b) = setup(5);
    env.ledger().set_sequence_number(1_000);
    pool.add_liquidity(&user, &100_000, &100_000);
    pool.set_stable(&amp);
    (env, pool, user, a, b)
}

#[test]
fn ramp_a_interpolates_at_start_midpoint_and_end() {
    let (env, pool, _user, _a, _b) = stable_setup(100);
    let end = 1_000 + 2 * pair_pool::MIN_RAMP_LEDGERS;
    pool.ramp_a(&300, &end);

    assert_eq!(pool.get_current_a(), 100); // start
    env.ledger().set_sequence_number(1_000 + pair_pool::MIN_RAMP_LEDGERS);
    assert_eq!(pool.get_current_a(), 200); // midpoint
    env.ledger().set_sequence_number(end);
    assert_eq!(pool.get_current_a(), 300); // end
    env.ledger().set_sequence_number(end + 1_000);
    assert_eq!(pool.get_current_a(), 300); // stays at target
    assert_eq!(pool.amp(), 300);
}

#[test]
fn ramp_a_down_interpolates() {
    let (env, pool, _user, _a, _b) = stable_setup(400);
    let end = 1_000 + 2 * pair_pool::MIN_RAMP_LEDGERS;
    pool.ramp_a(&100, &end);
    env.ledger().set_sequence_number(1_000 + pair_pool::MIN_RAMP_LEDGERS);
    assert_eq!(pool.get_current_a(), 250);
}

#[test]
fn stop_ramp_a_freezes_current_value() {
    let (env, pool, _user, _a, _b) = stable_setup(100);
    let end = 1_000 + 2 * pair_pool::MIN_RAMP_LEDGERS;
    pool.ramp_a(&300, &end);
    env.ledger().set_sequence_number(1_000 + pair_pool::MIN_RAMP_LEDGERS);
    assert_eq!(pool.stop_ramp_a(), 200);
    env.ledger().set_sequence_number(end + 10);
    assert_eq!(pool.get_current_a(), 200);
    assert_eq!(pool.amp_ramp(), None);
}

#[test]
fn ramp_a_rejects_unsafe_ramps() {
    let (_env, pool, _user, _a, _b) = stable_setup(100);
    let end = 1_000 + pair_pool::MIN_RAMP_LEDGERS;
    assert_eq!(pool.try_ramp_a(&200, &(end - 1)), Err(Ok(Error::RampTooShort)));
    assert_eq!(pool.try_ramp_a(&1_001, &end), Err(Ok(Error::InvalidAmp)));
    assert_eq!(pool.try_ramp_a(&0, &end), Err(Ok(Error::InvalidAmp)));
    pool.ramp_a(&200, &end);
    assert_eq!(pool.try_ramp_a(&150, &(end + 5)), Err(Ok(Error::RampInProgress)));
}

#[test]
fn ramp_a_requires_stable_pool() {
    let (_env, pool, user, _a, _b) = setup(30);
    pool.add_liquidity(&user, &10_000, &10_000);
    assert_eq!(
        pool.try_ramp_a(&200, &(pair_pool::MIN_RAMP_LEDGERS * 2)),
        Err(Ok(Error::NotStablePool))
    );
}

#[test]
fn swaps_price_with_interpolated_a() {
    let (env, pool, _user, a, _b) = stable_setup(10);
    let before = pool.get_amount_out(&a, &10_000);
    let end = 1_000 + 2 * pair_pool::MIN_RAMP_LEDGERS;
    pool.ramp_a(&100, &end);
    env.ledger().set_sequence_number(end);
    // Higher A flattens the curve: same input buys more output.
    assert!(pool.get_amount_out(&a, &10_000) > before);
}

// ---------------------------------------------------------------------------
// Fee-on-transfer tokens (issue #1573)
// ---------------------------------------------------------------------------

/// Minimal token that burns 1% of every transfer.
#[contract]
pub struct FeeOnTransferToken;

#[contractimpl]
impl FeeOnTransferToken {
    pub fn mint(env: Env, to: Address, amount: i128) {
        let bal: i128 = env.storage().persistent().get(&to).unwrap_or(0);
        env.storage().persistent().set(&to, &(bal + amount));
    }

    pub fn balance(env: Env, id: Address) -> i128 {
        env.storage().persistent().get(&id).unwrap_or(0)
    }

    pub fn transfer(env: Env, from: Address, to: Address, amount: i128) {
        from.require_auth();
        let from_bal: i128 = env.storage().persistent().get(&from).unwrap_or(0);
        assert!(from_bal >= amount, "insufficient balance");
        let fee = amount / 100;
        let to_bal: i128 = env.storage().persistent().get(&to).unwrap_or(0);
        env.storage().persistent().set(&from, &(from_bal - amount));
        env.storage().persistent().set(&to, &(to_bal + amount - fee));
    }
}

fn fot_setup<'a>() -> (Env, PairPoolClient<'a>, Address, Address, Address) {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let user = Address::generate(&env);
    let fot = env.register(FeeOnTransferToken, ());
    FeeOnTransferTokenClient::new(&env, &fot).mint(&user, &1_000_000);
    let plain = token(&env, &admin, &user);
    let id = env.register(PairPool, (admin, fot.clone(), plain.clone(), 30u32));
    (env, PairPoolClient::new(&env, &id), user, fot, plain)
}

fn assert_reserves_match_balances(env: &Env, pool: &PairPoolClient, fot: &Address, plain: &Address) {
    let r = pool.reserves();
    assert_eq!(r.a, FeeOnTransferTokenClient::new(env, fot).balance(&pool.address));
    assert_eq!(r.b, TokenClient::new(env, plain).balance(&pool.address));
}

#[test]
fn fot_deposit_credits_actual_received_amount() {
    let (env, pool, user, fot, plain) = fot_setup();
    let (used_a, used_b, _) = pool.add_liquidity(&user, &100_000, &100_000);
    assert_eq!(used_a, 99_000); // 1% burned in transfer
    assert_eq!(used_b, 100_000);
    assert_reserves_match_balances(&env, &pool, &fot, &plain);
}

#[test]
fn fot_swap_prices_from_received_amount() {
    let (env, pool, user, fot, plain) = fot_setup();
    pool.add_liquidity(&user, &100_000, &100_000);
    // The pool only receives 990 of 1_000, so the quote for 990 applies.
    let expected = pool.get_amount_out(&fot, &990);
    let out = pool.swap(&user, &fot, &1_000, &0);
    assert_eq!(out, expected);
    assert_reserves_match_balances(&env, &pool, &fot, &plain);

    // Swapping the other way also keeps reserves equal to balances.
    pool.swap(&user, &plain, &5_000, &1);
    assert_reserves_match_balances(&env, &pool, &fot, &plain);
}

#[test]
fn fot_exact_out_rejects_short_delivery() {
    let (_env, pool, user, fot, plain) = fot_setup();
    pool.add_liquidity(&user, &100_000, &100_000);
    assert_eq!(
        pool.try_swap_exact_out(&user, &fot, &plain, &1_000, &10_000),
        Err(Ok(Error::InsufficientInputReceived))
    );
}

// ---------------------------------------------------------------------------
// Diagnostic events (issue #1574)
// ---------------------------------------------------------------------------

fn diag_events(env: &Env, pool: &Address, kind: soroban_sdk::Symbol) -> soroban_sdk::Vec<soroban_sdk::Val> {
    use soroban_sdk::testutils::Events as _;
    let mut found = soroban_sdk::Vec::new(env);
    for (contract, topics, data) in env.events().all().iter() {
        if &contract == pool
            && topics
                == soroban_sdk::vec![env, pair_pool::diag::TOPIC.into_val(env), kind.into_val(env)]
        {
            found.push_back(data);
        }
    }
    found
}

#[test]
fn diagnostic_events_for_deposit_swap_and_withdraw() {
    let (env, pool, user, a, b) = setup(30);

    let (_, _, shares) = pool.add_liquidity(&user, &10_000, &10_000);
    let dep = diag_events(&env, &pool.address, pair_pool::diag::DEPOSIT);
    assert_eq!(dep.len(), 1);
    let d: (Address, i128, i128, i128) = dep.get(0).unwrap().into_val(&env);
    assert_eq!(d, (user.clone(), 10_000, 10_000, shares));
    let res = diag_events(&env, &pool.address, pair_pool::diag::RESERVES);
    let r: (i128, i128, i128) = res.last().unwrap().into_val(&env);
    assert_eq!(r, (10_000, 10_000, shares));

    let out = pool.swap(&user, &a, &1_000, &0);
    let sw = diag_events(&env, &pool.address, pair_pool::diag::SWAP);
    assert_eq!(sw.len(), 1);
    let s: (Address, Address, i128, i128, i128) = sw.get(0).unwrap().into_val(&env);
    assert_eq!(s, (a.clone(), b.clone(), 1_000, 1_000, out));
    let fee = diag_events(&env, &pool.address, pair_pool::diag::FEE);
    let f: (i128, u32, i128) = fee.last().unwrap().into_val(&env);
    assert_eq!(f, (1_000, 30, 3));
    let reserves = pool.reserves();
    let res = diag_events(&env, &pool.address, pair_pool::diag::RESERVES);
    let r: (i128, i128, i128) = res.last().unwrap().into_val(&env);
    assert_eq!(r, (reserves.a, reserves.b, reserves.total_shares));

    let (out_a, out_b) = pool.remove_liquidity(&user, &100);
    let wd = diag_events(&env, &pool.address, pair_pool::diag::WITHDRAW);
    assert_eq!(wd.len(), 1);
    let w: (Address, i128, i128, i128) = wd.get(0).unwrap().into_val(&env);
    assert_eq!(w, (user, 100, out_a, out_b));
}

#[test]
fn diagnostic_auth_event_for_router_check() {
    let (env, pool, user, a, _b) = setup(30);
    pool.add_liquidity(&user, &10_000, &10_000);
    let router = env.register(MockRouter, ());
    StellarAssetClient::new(&env, &a).mint(&router, &1_000);
    pool.set_router(&router, &true);
    MockRouterClient::new(&env, &router).do_swap(&pool.address, &a, &100, &0);
    let au = diag_events(&env, &pool.address, pair_pool::diag::AUTH);
    assert_eq!(au.len(), 1);
    let v: (Address, bool) = au.get(0).unwrap().into_val(&env);
    assert_eq!(v, (router, true));
}

// ── #1601: spot price view ─────────────────────────────────────────────────

#[test]
fn get_price_returns_both_directions_without_mutating_state() {
    let (env, pool, user, a, b) = setup(30);
    pool.add_liquidity(&user, &10_000, &20_000);
    let before = pool.reserves();

    assert_eq!(pool.get_price(&a, &b), (2 * PRICE_SCALE, PRICE_SCALE / 2));
    assert_eq!(pool.get_price(&b, &a), (PRICE_SCALE / 2, 2 * PRICE_SCALE));
    assert_eq!(pool.reserves(), before);

    let other = Address::generate(&env);
    assert_eq!(pool.try_get_price(&a, &other), Err(Ok(Error::PoolNotFound)));
    assert_eq!(pool.try_get_price(&a, &a), Err(Ok(Error::PoolNotFound)));
}

#[test]
fn get_price_tracks_reserves_after_swap() {
    let (_env, pool, user, a, b) = setup(30);
    pool.add_liquidity(&user, &100_000, &100_000);
    pool.swap(&user, &a, &10_000, &0);
    let r = pool.reserves();
    let (a_in_b, b_in_a) = pool.get_price(&a, &b);
    assert_eq!(a_in_b, r.b * PRICE_SCALE / r.a);
    assert_eq!(b_in_a, r.a * PRICE_SCALE / r.b);
    assert!(a_in_b < PRICE_SCALE);
}

#[test]
fn get_price_on_empty_pool_errors() {
    let (_env, pool, _user, a, b) = setup(30);
    assert_eq!(pool.try_get_price(&a, &b), Err(Ok(Error::InsufficientLiquidity)));
}

// ── #1565: pool statistics ─────────────────────────────────────────────────

#[test]
fn stats_accumulate_per_token_and_window_resets() {
    let (env, pool, user, a, b) = setup(30);
    pool.add_liquidity(&user, &100_000, &100_000);
    assert_eq!(pool.get_tvl(), 200_000);

    pool.swap(&user, &a, &10_000, &0);
    pool.swap(&user, &b, &5_000, &0);
    let s = pool.get_pool_stats();
    assert_eq!((s.volume_a, s.fees_a), (10_000, 30));
    assert_eq!((s.volume_b, s.fees_b), (5_000, 15));
    assert_eq!((s.total_volume_a, s.total_volume_b), (10_000, 5_000));

    let r = pool.reserves();
    assert_eq!(pool.get_tvl(), r.b + r.a * r.b / r.a);

    env.ledger().with_mut(|l| l.sequence_number += STATS_WINDOW_LEDGERS);
    let s = pool.get_pool_stats();
    assert_eq!((s.volume_a, s.volume_b, s.fees_a, s.fees_b), (0, 0, 0, 0));
    assert_eq!((s.total_fees_a, s.total_fees_b), (30, 15));

    pool.swap(&user, &a, &1_000, &0);
    let s = pool.get_pool_stats();
    assert_eq!(s.volume_a, 1_000);
    assert_eq!(s.total_volume_a, 11_000);
    assert_eq!(s.window_start_ledger, env.ledger().sequence());
}

// ── #1564: adaptive slippage protection ────────────────────────────────────

#[test]
fn suggested_slippage_rises_with_volatility_and_is_enforced() {
    let (_env, pool, user, a, b) = setup(30);
    pool.add_liquidity(&user, &100_000, &100_000);
    assert_eq!(pool.get_suggested_slippage(), BASE_SLIPPAGE_BPS);

    // Calm market: tiny swaps barely move the price.
    pool.swap(&user, &a, &10, &0);
    pool.swap(&user, &b, &10, &0);
    let calm = pool.get_suggested_slippage();

    // Volatile market: large alternating swaps.
    pool.swap(&user, &a, &20_000, &0);
    pool.swap(&user, &b, &20_000, &0);
    pool.swap(&user, &a, &20_000, &0);
    let volatile = pool.get_suggested_slippage();
    assert!(volatile > calm, "volatile {volatile} <= calm {calm}");

    pool.set_slippage_protection(&true);
    let tolerance = pool.get_suggested_slippage();
    // A swap whose curve slippage exceeds the tolerance reverts.
    assert_eq!(
        pool.try_swap(&user, &b, &90_000, &0),
        Err(Ok(Error::SlippageExceeded))
    );
    // A small swap inside the tolerance still executes.
    assert!(pool.swap(&user, &b, &10, &0) > 0);
    assert!(tolerance >= BASE_SLIPPAGE_BPS);
}

// ── #1566: partial fills ───────────────────────────────────────────────────

#[test]
fn partial_fill_stops_at_price_impact_threshold() {
    let mut last_fill = 0;
    for max_impact in [100u32, 500, 1_000] {
        let (env, pool, user, a, _b) = setup(30);
        pool.add_liquidity(&user, &100_000, &100_000);
        let before = TokenClient::new(&env, &a).balance(&user);

        let fill = pool.swap_with_partial_fill(&user, &a, &50_000, &0, &max_impact);
        assert!(fill.amount_in > 0 && fill.amount_in < 50_000);
        assert_eq!(fill.amount_in + fill.amount_refunded, 50_000);
        assert_eq!(before - TokenClient::new(&env, &a).balance(&user), fill.amount_in);

        // Constant product: curve impact = net / (reserve_in + net).
        let net = fill.amount_in * (10_000 - 30) / 10_000;
        let impact = net * 10_000 / (100_000 + net);
        // Filled right up to (within rounding of) the threshold.
        assert!(impact <= i128::from(max_impact));
        assert!(impact + 1 >= i128::from(max_impact));

        assert!(fill.amount_in > last_fill);
        last_fill = fill.amount_in;
    }
}

#[test]
fn partial_fill_fills_fully_under_threshold_and_validates_inputs() {
    let (_env, pool, user, a, _b) = setup(30);
    pool.add_liquidity(&user, &100_000, &100_000);
    let fill = pool.swap_with_partial_fill(&user, &a, &1_000, &0, &5_000);
    assert_eq!(fill.amount_in, 1_000);
    assert_eq!(fill.amount_refunded, 0);
    assert!(fill.amount_out > 0);

    assert_eq!(
        pool.try_swap_with_partial_fill(&user, &a, &1_000, &0, &0),
        Err(Ok(Error::InvalidAmount))
    );
    assert_eq!(
        pool.try_swap_with_partial_fill(&user, &a, &50_000, &1_000_000, &100),
        Err(Ok(Error::SlippageExceeded))
    );
}
}
