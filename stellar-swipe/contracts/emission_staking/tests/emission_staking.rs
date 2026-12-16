use emission_staking::{EmissionStaking, EmissionStakingClient};
use soroban_sdk::testutils::{Address as _, Ledger as _};
use soroban_sdk::token::StellarAssetClient;
use soroban_sdk::{Address, Env};

#[test]
fn the_rate_halves_at_each_epoch_boundary() {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let user = Address::generate(&env);
    let stake = env.register_stellar_asset_contract_v2(admin.clone()).address();
    let reward = env.register_stellar_asset_contract_v2(admin.clone()).address();
    StellarAssetClient::new(&env, &stake).mint(&user, &10);
    StellarAssetClient::new(&env, &reward).mint(&admin, &10_000);
    let start = env.ledger().sequence();
    let c = EmissionStakingClient::new(
        &env,
        &env.register(EmissionStaking, (stake, reward, 100i128, 10u32)),
    );
    c.fund(&admin, &10_000);
    c.stake(&user, &10);
    assert_eq!(c.current_emission_rate(), 100);
    env.ledger().with_mut(|l| l.sequence_number = start + 10);
    assert_eq!(c.current_emission_rate(), 50);
    env.ledger().with_mut(|l| l.sequence_number = start + 20);
    assert_eq!(c.claim_rewards(&user), 1_500);
}
