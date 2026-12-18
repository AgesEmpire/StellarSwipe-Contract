//! Stake vault contract.
//!
//! Holds delegated stake per provider and enforces a per-provider
//! concentration limit so that no single provider can accumulate an
//! unbounded share of the total delegated stake.
//!
//! ## Address validation (issue #1171)
//!
//! Every state-changing entrypoint rejects sentinel addresses — the all-zero
//! account ([`ZERO_ACCOUNT_STRKEY`]), the all-zero contract
//! ([`ZERO_CONTRACT_STRKEY`]), and the vault's own address — with
//! [`VaultError::InvalidAddress`] before any authorization check or storage
//! write. Read-only queries never fail on a sentinel; they report the empty
//! position because no sentinel can ever hold stake. The full inventory is in
//! `docs/address_validation_audit.md`.

#![no_std]

use soroban_sdk::{contract, contracterror, contractimpl, contracttype, Address, Env, Symbol};

/// Issue #1171: strkey of the account whose ed25519 public key is all zero
/// bytes. It has no usable signer and is the conventional "zero address".
pub const ZERO_ACCOUNT_STRKEY: &str = "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF";

/// Issue #1171: strkey of the contract whose 32-byte id is all zero bytes.
pub const ZERO_CONTRACT_STRKEY: &str = "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABSC4";

/// Storage keys used by the stake vault.
#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    /// Address of the admin allowed to update configuration.
    Admin,
    /// Maximum share of total stake a single provider may hold, in basis
    /// points (1 bps = 0.01%). `10_000` means 100% (no limit).
    MaxProviderShareBps,
    /// Total amount of stake currently delegated across all providers.
    TotalStake,
    /// Amount of stake currently delegated to a given provider.
    ProviderStake(Address),
    /// Emergency pause flag (issue #1266). When `true`, new delegations are
    /// rejected while withdrawals remain available.
    Paused,
}

/// Errors returned by the stake vault.
#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum VaultError {
    /// Caller is not the configured admin.
    NotAdmin = 1,
    /// Delegation would push a provider above the concentration limit.
    ConcentrationLimitExceeded = 2,
    /// Amount must be strictly positive.
    InvalidAmount = 3,
    /// Withdrawal exceeds the provider's delegated stake.
    InsufficientStake = 4,
    /// Configured share is outside the valid basis-point range.
    InvalidShare = 5,
    /// New delegations are rejected while the vault is paused (issue #1266).
    VaultPaused = 6,
    /// An arithmetic operation on stake totals or the concentration comparison
    /// overflowed its representable range. No state was mutated.
    ArithmeticOverflow = 7,
    /// Issue #1171: an address argument is a sentinel (all-zero account,
    /// all-zero contract, or this contract). Shared code across contracts.
    InvalidAddress = 100,
}

/// Auditable event emitted when the emergency pause state changes (issue #1266).
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PauseChanged {
    pub paused: bool,
    pub actor: Address,
}

/// Structured payload for stake lifecycle events (issue #1262).
///
/// Carries the operation, the provider whose position changed, the amount
/// applied, and the resulting provider and total balances so indexers can
/// rebuild accounting from the event stream alone.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StakeChangedEvent {
    pub operation: Symbol,
    pub provider: Address,
    pub amount: i128,
    pub provider_balance: i128,
    pub total_balance: i128,
}

#[contract]
pub struct StakeVault;

#[contractimpl]
impl StakeVault {
    /// Initialise the vault with an admin and a per-provider concentration
    /// limit expressed in basis points of total delegated stake.
    ///
    /// `max_provider_share_bps` must be in `1..=10_000`.
    pub fn initialize(env: Env, admin: Address, max_provider_share_bps: u32) -> Result<(), VaultError> {
        Self::require_valid_address(&env, &admin)?;
        if max_provider_share_bps == 0 || max_provider_share_bps > 10_000 {
            return Err(VaultError::InvalidShare);
        }
        env.storage().instance().set(&DataKey::Admin, &admin);
        env.storage()
            .instance()
            .set(&DataKey::MaxProviderShareBps, &max_provider_share_bps);
        env.storage().instance().set(&DataKey::TotalStake, &0i128);
        Ok(())
    }

    /// Update the per-provider concentration limit.
    ///
    /// Policy: configuration updates are forward-looking only. Lowering the
    /// limit never forces existing positions to unwind; it only prevents new
    /// delegations that would breach the new limit. Existing providers that
    /// are already above the limit may still withdraw, and may not receive
    /// further delegations until their share falls back under the limit.
    pub fn set_max_provider_share_bps(env: Env, max_provider_share_bps: u32) -> Result<(), VaultError> {
        let admin: Address = env.storage().instance().get(&DataKey::Admin).unwrap();
        admin.require_auth();
        if max_provider_share_bps == 0 || max_provider_share_bps > 10_000 {
            return Err(VaultError::InvalidShare);
        }
        env.storage()
            .instance()
            .set(&DataKey::MaxProviderShareBps, &max_provider_share_bps);
        Ok(())
    }

    /// Issue #1266: change the emergency pause state.
    ///
    /// Only the authorized administrator can toggle the pause. While paused new
    /// delegations are rejected, but withdrawals stay available so providers
    /// always retain a path to exit. The change emits an auditable event.
    pub fn set_paused(env: Env, paused: bool) -> Result<(), VaultError> {
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .ok_or(VaultError::NotAdmin)?;
        admin.require_auth();
        env.storage().instance().set(&DataKey::Paused, &paused);
        env.events().publish(
            (Symbol::new(&env, "pause_changed"),),
            PauseChanged {
                paused,
                actor: admin,
            },
        );
        Ok(())
    }

    /// Issue #1266: report whether new delegations are currently paused.
    pub fn is_paused(env: Env) -> bool {
        env.storage()
            .instance()
            .get(&DataKey::Paused)
            .unwrap_or(false)
    }

    /// Delegate `amount` of stake to `provider`.
    ///
    /// The concentration limit is enforced *before* any state is mutated:
    /// if the resulting provider share would exceed the configured limit the
    /// call fails and no balances change.
    pub fn delegate(env: Env, provider: Address, amount: i128) -> Result<(), VaultError> {
        Self::require_valid_address(&env, &provider)?;
        if amount <= 0 {
            return Err(VaultError::InvalidAmount);
        }

        // Issue #1266: reject new delegations while the emergency pause is
        // active. Withdrawals are intentionally unaffected.
        let paused: bool = env
            .storage()
            .instance()
            .get(&DataKey::Paused)
            .unwrap_or(false);
        if paused {
            return Err(VaultError::VaultPaused);
        }

        let total: i128 = env.storage().instance().get(&DataKey::TotalStake).unwrap_or(0);
        let current: i128 = env
            .storage()
            .persistent()
            .get(&DataKey::ProviderStake(provider.clone()))
            .unwrap_or(0);

        // Issue #1261: use checked arithmetic and fail before any persistent
        // write when a value cannot be represented.
        let new_total = total
            .checked_add(amount)
            .ok_or(VaultError::ArithmeticOverflow)?;
        let new_provider = current
            .checked_add(amount)
            .ok_or(VaultError::ArithmeticOverflow)?;

        // Enforce the concentration limit before mutating any state.
        let max_bps: u32 = env
            .storage()
            .instance()
            .get(&DataKey::MaxProviderShareBps)
            .unwrap_or(10_000);
        let max_share = new_total
            .checked_mul(max_bps as i128)
            .ok_or(VaultError::ArithmeticOverflow)?;
        let provider_scaled = new_provider
            .checked_mul(10_000)
            .ok_or(VaultError::ArithmeticOverflow)?;
        if provider_scaled > max_share {
            return Err(VaultError::ConcentrationLimitExceeded);
        }

        env.storage()
            .persistent()
            .set(&DataKey::ProviderStake(provider.clone()), &new_provider);
        env.storage().instance().set(&DataKey::TotalStake, &new_total);
        env.events().publish(
            (Symbol::new(&env, "stake_changed"),),
            StakeChangedEvent {
                operation: Symbol::new(&env, "delegate"),
                provider,
                amount,
                provider_balance: new_provider,
                total_balance: new_total,
            },
        );
        Ok(())
    }

    /// Withdraw `amount` of stake from `provider`.
    ///
    /// Withdrawals remain available while the vault is paused so providers
    /// always retain a path to exit.
    pub fn withdraw(env: Env, provider: Address, amount: i128) -> Result<(), VaultError> {
        Self::require_valid_address(&env, &provider)?;
        if amount <= 0 {
            return Err(VaultError::InvalidAmount);
        }
        let current: i128 = env
            .storage()
            .persistent()
            .get(&DataKey::ProviderStake(provider.clone()))
            .unwrap_or(0);
        if amount > current {
            return Err(VaultError::InsufficientStake);
        }
        let total: i128 = env.storage().instance().get(&DataKey::TotalStake).unwrap_or(0);
        let new_provider = current
            .checked_sub(amount)
            .ok_or(VaultError::ArithmeticOverflow)?;
        let new_total = total
            .checked_sub(amount)
            .ok_or(VaultError::ArithmeticOverflow)?;
        env.storage()
            .persistent()
            .set(&DataKey::ProviderStake(provider.clone()), &new_provider);
        env.storage().instance().set(&DataKey::TotalStake, &new_total);
        env.events().publish(
            (Symbol::new(&env, "stake_changed"),),
            StakeChangedEvent {
                operation: Symbol::new(&env, "withdraw"),
                provider,
                amount,
                provider_balance: new_provider,
                total_balance: new_total,
            },
        );
        Ok(())
    }

    /// Return the stake currently delegated to `provider`.
    pub fn provider_stake(env: Env, provider: Address) -> i128 {
        env.storage()
            .persistent()
            .get(&DataKey::ProviderStake(provider))
            .unwrap_or(0)
    }

    /// Return the total stake delegated across all providers.
    pub fn total_stake(env: Env) -> i128 {
        env.storage().instance().get(&DataKey::TotalStake).unwrap_or(0)
    }

    /// Return the configured per-provider concentration limit in basis points.
    pub fn max_provider_share_bps(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&DataKey::MaxProviderShareBps)
            .unwrap_or(10_000)
    }

    /// Issue #1171: reject sentinel addresses before any authorization check or
    /// storage write.
    fn require_valid_address(env: &Env, address: &Address) -> Result<(), VaultError> {
        if *address == env.current_contract_address() {
            return Err(VaultError::InvalidAddress);
        }
        let zero_account = Address::from_str(env, ZERO_ACCOUNT_STRKEY);
        let zero_contract = Address::from_str(env, ZERO_CONTRACT_STRKEY);
        if *address == zero_account || *address == zero_contract {
            return Err(VaultError::InvalidAddress);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use soroban_sdk::testutils::{Address as _, Ledger as _};
    use soroban_sdk::Env;

    fn setup() -> (Env, StakeVaultClient<'static>, Address) {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, StakeVault);
        let client = StakeVaultClient::new(&env, &contract_id);
        let admin = Address::generate(&env);
        client.initialize(&admin, &5_000);
        (env, client, admin)
    }

    #[test]
    fn initialize_happy_path() {
        let (env, client, _admin) = setup();
        assert_eq!(client.max_provider_share_bps(), 5_000);
        assert_eq!(client.total_stake(), 0);
        assert!(!client.is_paused());
        let _ = env;
    }

    #[test]
    fn initialize_rejects_invalid_share() {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, StakeVault);
        let client = StakeVaultClient::new(&env, &contract_id);
        let admin = Address::generate(&env);
        assert_eq!(client.try_initialize(&admin, &0), Err(Ok(VaultError::InvalidShare)));
        assert_eq!(client.try_initialize(&admin, &10_001), Err(Ok(VaultError::InvalidShare)));
    }

    #[test]
    fn initialize_rejects_sentinel_admin() {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, StakeVault);
        let client = StakeVaultClient::new(&env, &contract_id);
        let zero = Address::from_str(&env, ZERO_ACCOUNT_STRKEY);
        assert_eq!(client.try_initialize(&zero, &5_000), Err(Ok(VaultError::InvalidAddress)));
    }

    #[test]
    fn set_max_provider_share_bps_happy_and_failure() {
        let (_env, client, _admin) = setup();
        client.set_max_provider_share_bps(&7_500);
        assert_eq!(client.max_provider_share_bps(), 7_500);
        assert_eq!(client.try_set_max_provider_share_bps(&0), Err(Ok(VaultError::InvalidShare)));
        assert_eq!(client.try_set_max_provider_share_bps(&10_001), Err(Ok(VaultError::InvalidShare)));
    }

    #[test]
    fn set_paused_happy_and_failure() {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, StakeVault);
        let client = StakeVaultClient::new(&env, &contract_id);
        // Not initialized: no admin configured.
        assert_eq!(client.try_set_paused(&true), Err(Ok(VaultError::NotAdmin)));
        let admin = Address::generate(&env);
        client.initialize(&admin, &5_000);
        client.set_paused(&true);
        assert!(client.is_paused());
        client.set_paused(&false);
        assert!(!client.is_paused());
    }

    #[test]
    fn delegate_happy_path_and_queries() {
        let (env, client, _admin) = setup();
        let provider = Address::generate(&env);
        client.delegate(&provider, &1_000);
        assert_eq!(client.provider_stake(&provider), 1_000);
        assert_eq!(client.total_stake(), 1_000);
    }

    #[test]
    fn delegate_rejects_invalid_amount_and_sentinel() {
        let (env, client, _admin) = setup();
        let provider = Address::generate(&env);
        assert_eq!(client.try_delegate(&provider, &0), Err(Ok(VaultError::InvalidAmount)));
        assert_eq!(client.try_delegate(&provider, &-5), Err(Ok(VaultError::InvalidAmount)));
        let zero = Address::from_str(&env, ZERO_ACCOUNT_STRKEY);
        assert_eq!(client.try_delegate(&zero, &10), Err(Ok(VaultError::InvalidAddress)));
    }

    #[test]
    fn delegate_rejects_when_paused() {
        let (env, client, _admin) = setup();
        let provider = Address::generate(&env);
        client.set_paused(&true);
        assert_eq!(client.try_delegate(&provider, &100), Err(Ok(VaultError::VaultPaused)));
    }

    #[test]
    fn delegate_enforces_concentration_limit() {
        let (env, client, _admin) = setup();
        let provider = Address::generate(&env);
        // 5_000 bps = 50% max share; a single provider cannot exceed half.
        assert_eq!(
            client.try_delegate(&provider, &1_000),
            Err(Ok(VaultError::ConcentrationLimitExceeded))
        );
        assert_eq!(client.provider_stake(&provider), 0);
        assert_eq!(client.total_stake(), 0);
    }

    #[test]
    fn delegate_overflow_is_rejected() {
        let (env, client, _admin) = setup();
        let provider = Address::generate(&env);
        client.set_max_provider_share_bps(&10_000);
        client.delegate(&provider, &i128::MAX);
        assert_eq!(
            client.try_delegate(&provider, &1),
            Err(Ok(VaultError::ArithmeticOverflow))
        );
    }

    #[test]
    fn withdraw_happy_path_and_failure() {
        let (env, client, _admin) = setup();
        let provider = Address::generate(&env);
        client.set_max_provider_share_bps(&10_000);
        client.delegate(&provider, &1_000);
        client.withdraw(&provider, &400);
        assert_eq!(client.provider_stake(&provider), 600);
        assert_eq!(client.total_stake(), 600);
        assert_eq!(client.try_withdraw(&provider, &0), Err(Ok(VaultError::InvalidAmount)));
        assert_eq!(client.try_withdraw(&provider, &10_000), Err(Ok(VaultError::InsufficientStake)));
    }

    #[test]
    fn withdraw_allowed_while_paused() {
        let (env, client, _admin) = setup();
        let provider = Address::generate(&env);
        client.set_max_provider_share_bps(&10_000);
        client.delegate(&provider, &500);
        client.set_paused(&true);
        client.withdraw(&provider, &500);
        assert_eq!(client.provider_stake(&provider), 0);
    }

    #[test]
    fn ledger_timestamp_control() {
        let (env, client, _admin) = setup();
        let provider = Address::generate(&env);
        env.ledger().with_mut(|l| {
            l.timestamp = 1_700_000_000;
        });
        assert_eq!(env.ledger().timestamp(), 1_700_000_000);
        client.set_max_provider_share_bps(&10_000);
        client.delegate(&provider, &250);
        env.ledger().with_mut(|l| {
            l.timestamp += 60;
        });
        assert_eq!(env.ledger().timestamp(), 1_700_000_060);
        assert_eq!(client.provider_stake(&provider), 250);
    }
}
