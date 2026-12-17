use soroban_sdk::testutils::{Address as _, Ledger as _};
use soroban_sdk::token::{StellarAssetClient, TokenClient};
use soroban_sdk::{Address, Env};
use vesting::{Error, Vesting, VestingClient};

fn setup<'a>() -> (Env, VestingClient<'a>, Address, Address, Address) {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let beneficiary = Address::generate(&env);
    let issuer = Address::generate(&env);
    let token = env
        .register_stellar_asset_contract_v2(issuer.clone())
        .address();
    StellarAssetClient::new(&env, &token).mint(&admin, &1_000_000);

    let id = env.register(Vesting, (admin.clone(), token.clone()));
    let client = VestingClient::new(&env, &id);
    (env, client, admin, beneficiary, token)
}

#[test]
fn linear_release_and_final_claim() {
    let (env, client, _admin, beneficiary, token) = setup();
    env.ledger().with_mut(|l| l.sequence_number = 100);

    client.create_vest(&beneficiary, &1_000, &100, &100);

    // At start: nothing vested.
    assert_eq!(client.try_claim_vested(&beneficiary), Err(Ok(Error::NothingToClaim)));

    // Halfway through vesting.
    env.ledger().with_mut(|l| l.sequence_number = 150);
    let claimed = client.claim_vested(&beneficiary);
    assert_eq!(claimed, 500);
    assert_eq!(TokenClient::new(&env, &token).balance(&beneficiary), 500);

    // No double-claim for same elapsed period.
    assert_eq!(client.try_claim_vested(&beneficiary), Err(Ok(Error::NothingToClaim)));

    // After end: remaining is released.
    env.ledger().with_mut(|l| l.sequence_number = 250);
    let claimed = client.claim_vested(&beneficiary);
    assert_eq!(claimed, 500);
    assert_eq!(TokenClient::new(&env, &token).balance(&beneficiary), 1_000);

    let schedule = client.get_vest(&beneficiary);
    assert_eq!(schedule.total, 1_000);
    assert_eq!(schedule.claimed, 1_000);
}

#[test]
fn early_claim_rejected_before_start() {
    let (env, client, _admin, beneficiary, _token) = setup();
    env.ledger().with_mut(|l| l.sequence_number = 10);

    client.create_vest(&beneficiary, &500, &100, &50);
    // Before start_ledger nothing is claimable.
    assert_eq!(
        client.try_claim_vested(&beneficiary),
        Err(Ok(Error::NothingToClaim))
    );
}

#[test]
fn unvested_tokens_remain_locked_in_contract() {
    let (env, client, _admin, beneficiary, token) = setup();
    env.ledger().with_mut(|l| l.sequence_number = 0);

    client.create_vest(&beneficiary, &1_000, &0, &100);
    env.ledger().with_mut(|l| l.sequence_number = 25);
    let claimed = client.claim_vested(&beneficiary);
    assert_eq!(claimed, 250);

    // Only vested amount left beneficiary; unvested remains in contract.
    assert_eq!(TokenClient::new(&env, &token).balance(&beneficiary), 250);
    assert_eq!(TokenClient::new(&env, &token).balance(&client.address), 750);
}
