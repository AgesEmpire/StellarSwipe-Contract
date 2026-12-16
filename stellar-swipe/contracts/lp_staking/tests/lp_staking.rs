use lp_staking::{LpStaking, LpStakingClient};
use soroban_sdk::testutils::{Address as _, Ledger as _};
use soroban_sdk::token::StellarAssetClient;
use soroban_sdk::{Address, Env};

#[test]
fn rewards_follow_stake_size() {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let x = Address::generate(&env);
    let y = Address::generate(&env);
    let stake = env.register_stellar_asset_contract_v2(admin.clone()).address();
    let reward = env.register_stellar_asset_contract_v2(admin.clone()).address();
    StellarAssetClient::new(&env, &stake).mint(&x, &100);
    StellarAssetClient::new(&env, &stake).mint(&y, &300);
    StellarAssetClient::new(&env, &reward).mint(&admin, &10_000);
    let c = LpStakingClient::new(&env, &env.register(LpStaking, (stake, reward, 40i128)));
    c.fund(&admin, &10_000);
    c.stake(&x, &100);
    c.stake(&y, &300);
    env.ledger().with_mut(|l| l.timestamp += 100);
    assert_eq!(c.claim_rewards(&x), 1_000);
    assert_eq!(c.claim_rewards(&y), 3_000);
}
