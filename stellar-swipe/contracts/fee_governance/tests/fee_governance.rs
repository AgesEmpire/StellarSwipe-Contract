use fee_governance::{Error, FeeGovernance, FeeGovernanceClient};
use soroban_sdk::testutils::{Address as _, Ledger as _};
use soroban_sdk::{contract, contractimpl, symbol_short, Address, Env};

#[contract]
struct Pool;

/// Stands in for both the share token (100 per holder, 400 total) and the pool.
#[contractimpl]
impl Pool {
    pub fn balance(_env: Env, _id: Address) -> i128 {
        100
    }
    pub fn total_supply(_env: Env) -> i128 {
        400
    }
    pub fn set_fee_bps(env: Env, fee_bps: u32) {
        env.storage().instance().set(&symbol_short!("fee"), &fee_bps);
    }
}

#[test]
fn proposal_lifecycle() {
    let env = Env::default();
    env.mock_all_auths();
    let pool = env.register(Pool, ());
    let id = env.register(FeeGovernance, (pool.clone(), pool.clone(), 100u64, 5_000u32));
    let gov = FeeGovernanceClient::new(&env, &id);
    let x = Address::generate(&env);
    let y = Address::generate(&env);

    let p = gov.propose_fee_change(&x, &50);
    gov.vote(&x, &p, &true);
    assert_eq!(gov.try_vote(&x, &p, &true), Err(Ok(Error::AlreadyVoted)));
    assert_eq!(gov.try_execute_proposal(&p), Err(Ok(Error::VotingOpen)));
    gov.vote(&y, &p, &true);
    env.ledger().with_mut(|l| l.timestamp = 100);
    gov.execute_proposal(&p);
    env.as_contract(&pool, || {
        let fee: u32 = env.storage().instance().get(&symbol_short!("fee")).unwrap();
        assert_eq!(fee, 50);
    });
    assert_eq!(gov.try_execute_proposal(&p), Err(Ok(Error::AlreadyExecuted)));
}
