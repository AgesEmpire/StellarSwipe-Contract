#![no_std]

#[cfg(target_family = "wasm")]
#[global_allocator]
static ALLOC: dlmalloc::GlobalDlmalloc = dlmalloc::GlobalDlmalloc;

mod admin;
mod analytics;
pub mod param_bounds;
pub use param_bounds::{ParamBounds, get_param_bounds};
mod categories;
pub mod reward_ledger;
mod churn_risk;
mod cohort_retention;
mod collaboration;
mod combos;
mod community_voting;
mod contests;
mod cross_chain;
mod errors;
#[allow(deprecated)]
mod events;
mod expiry;
mod fees;
mod import;
mod leaderboard;
mod migration;
mod ml_scoring;
mod multisig_approvals;
mod performance;
mod provider_onboarding;
mod providers;
pub mod provider_status;
mod query;
/// Contract-wide cross-contract reentrancy guard (Issue #781).
mod reentrancy;
mod reports;
pub mod reputation;
mod scheduling;
mod scoring;
mod social;
mod stake;
/// Storage-layout XDR snapshot regression tests (Issue #580).
#[cfg(test)]
mod storage_layout_tests;
mod storage_monitor;
mod submission;
pub mod submission_quota;
/// Appeal window for provider suspension decisions (Issue #1420).
pub mod suspension_appeal;
mod template_presets;
mod templates;
/// Active signal provider cap tests (Issue #743).
#[cfg(test)]
mod test_active_signal_cap;
/// Contest entrant freeze tests (Issue #1421).
#[cfg(test)]
mod test_contest_entrants;
/// Suspension appeal tests (Issue #1420).
#[cfg(test)]
mod test_suspension_appeal;
/// Category-specific submission quota tests (Issue #1422).
#[cfg(test)]
mod test_category_quota;
/// Signal amendment history tests (Issue #1419).
#[cfg(test)]
mod test_signal_amendment_history;
mod test_reputation;
/// Provider submission cooldown tests (Issue #661).
#[cfg(test)]
mod test_submission_cooldown;
mod types;
mod validation;
mod versioning;

pub use admin::{AdminConfig, AdminRole};
pub use categories::{RiskLevel, SignalCategory};
/// Re-exported so downstream / integration-test callers (e.g.
/// `contracts/integration_tests`) can pattern-match on contract errors —
/// including `AdminError::ReentrancyDetected` — without duplicating the enum.
pub use errors::AdminError;
pub use expiry::SignalExpiryState;
pub use migration::{MigrationSnapshot, MigrationVerification, UpgradePreflight, UpgradeReadiness};
pub use multisig_approvals::CriticalActionPayload;
pub use suspension_appeal::{AppealOutcome, AppealPolicy, AppealState, SuspensionAppeal};
pub use types::SignalAction;
pub use types::{FeeBreakdown, ProviderPerformance, SignalOutcome, SignalStatus};
/// Re-exported so migration tooling and tests can seed legacy v1 records and
/// build query arguments.
pub use types::{SignalV1, SortOption};

use admin::{
    get_admin, get_admin_config, init_admin, is_trading_paused,
    require_not_paused_legacy as require_not_paused,
};
use shared::version::{
    emit_contract_upgraded, get_contract_version as shared_get_contract_version, guard_upgrade,
    set_contract_version, SIGNAL_REGISTRY_VERSION,
};
use stellar_swipe_common::emergency::{PauseState, CAT_SIGNALS, CAT_TRADING};
use stellar_swipe_common::rate_limit::{self as rl, ActionType as RLAction, RateLimitConfig};
use stellar_swipe_common::SECONDS_PER_30_DAY_MONTH;
use stellar_swipe_common::{emit_health_event, HealthStatus};

use combos::{
    cancel_combo, create_combo_signal, execute_combo_signal, get_combo, get_combo_executions_pub,
    get_combo_performance, ComboExecution, ComboPerformanceSummary, ComboSignal, ComboType,
    ComponentExecution, ComponentSignal,
};
use community_voting::{
    get_dispute, process_appeal_timeout, resolve_appeal, resolve_dispute, submit_appeal,
    DisputeError, DisputeRecord,
};
use contests::{Contest, ContestEntry, ContestMetric, ContestStatus};
use errors::{
    AiScoreError, ComboError, ContestError, CrossChainError, SignalCancelError, SignalEditError,
    SignalOutcomeError, TemplateError, VersioningError,
};
pub use leaderboard::{
    get_leaderboard as get_leaderboard_internal, update_leaderboard_index, LeaderboardMetric,
    ProviderLeaderboard, ProviderLeaderboardEntry, ProviderMetric,
};
pub use ml_scoring::{MLModel, SignalFeatures, SignalScore};
use providers::VerificationEligibility;
use reputation::{
    calculate_trust_score, get_trust_score, update_median_values, update_trust_score,
    ReputationSnapshot, TrustScoreDetails, TrustScoreTier,
};
use soroban_sdk::{
    contract, contractimpl, contracttype, Address, Bytes, BytesN, Env, IntoVal, Map, String,
    Symbol, Val, Vec,
};
use stellar_swipe_common::placeholder_admin;
use stellar_swipe_common::{validate_asset_pair as validate_asset_pair_common, AssetPairError};
use stellar_swipe_common::{ApprovalProposal, MultisigTimelockConfig, ProposalStatus};
pub use template_presets::{SignalTemplateOverrides, SignalTemplatePreset, StoredSignalTemplate};
pub use templates::SignalTemplate;
use templates::DEFAULT_TEMPLATE_EXPIRY_HOURS;
use types::{
    AddressMapping, Asset, CrossChainSignal, ImportResultView, ProviderMonthlyReport,
    RecurrencePattern, RegistryHealthStatus, Signal, SignalDataV2, SignalEditInput,
    SignalPerformanceView, SignalSummary, SyncStatus, TradeExecution,
};
// SignalData is a type alias for SignalDataV2; keep the alias re-export for
// any external clients compiled against the old name (Issue #568).
pub use cohort_retention::{get_cohort_retention as cohort_retention_get, CohortRetention};
pub use types::SignalData;
use versioning::{CopyRecord, SignalVersion};

const MAX_EXPIRY_SECONDS: u64 = SECONDS_PER_30_DAY_MONTH;
const WARNING_WINDOW_LEDGERS: u64 = 720;

soroban_sdk::contractmeta!(key = "SourceHash", val = env!("STELLAR_SOURCE_HASH"));
soroban_sdk::contractmeta!(key = "GitCommit", val = env!("STELLAR_GIT_COMMIT"));

#[contract]
pub struct SignalRegistry;

#[contracttype]
#[derive(Clone)]
pub enum StorageKey {
    PendingRewards(Address),
    SignalCounter,
    Signals,
    /// Legacy v1 signal map (pre-upgrade). Cleared as rows migrate to [`StorageKey::Signals`].
    SignalsV1,
    /// Next signal id to scan for v1→v2 migration (1-based, advances per batch).
    MigrationCursor,
    /// Snapshot count of v1 keys at migration start (for `MigrationProgress.total_count`).
    MigrationV1TargetTotal,
    /// Pre-migration invariant snapshot, captured at migration start (issue #597).
    MigrationPreSnapshot,
    /// Result of reconciling the pre-migration snapshot against migrated v2 data (issue #597).
    MigrationVerification,
    /// Issue #812: on-chain storage schema version. Checked by
    /// `migration::verify_storage_layout` before any migration logic runs.
    /// See [`migration::SIGNAL_SCHEMA_V1`] / [`migration::SIGNAL_SCHEMA_V2`].
    SchemaVersion,
    ProviderStats,
    /// Per-provider stake balances for trust and submission gates.
    ProviderStakes,
    TradeExecutions,
    SignalTemplates,
    TradeCounter,
    TemplateCounter,
    Templates,
    ExternalIdMappings,
    ComboCounter,
    Combos,
    ComboExecutions(u64),
    CrossChainSignals(String, String), // (source_chain, source_signal_id)
    AddressMappings(String, String),   // (source_chain, source_address)
    /// Per-category index of active signal IDs for efficient filtering (Issue #171)
    ActiveSignalsByCategory,
    /// Nonce check for adoption increments to prevent double-counting (Issue #169)
    AdoptionNonces,
    /// Authorized TradeExecutor contract address (set by admin).
    TradeExecutor,
    /// Canonical UserPortfolio used for PREMIUM subscription checks (`check_subscription`).
    UserPortfolio,
    /// Recorded post-close outcomes per signal (Issue #170).
    RecordedSignalOutcomes,
    /// Rolling reputation score per provider (Issue #170).
    ProviderReputationScore(Address),
    /// Minimum number of seconds a signal must remain active before the provider
    /// may cancel it. Set by admin; 0 means no minimum (issue #687).
    MinSignalLifetime,
    /// Minimum number of seconds a provider must wait between signal submissions.
    /// 0 (default) disables cooldown enforcement (issue #661).
    SubmissionCooldown,
    /// Timestamp of a provider's most recent successful signal submission (issue #661).
    ProviderLastSignal(Address),
    /// Keeper addresses allowlisted (by the admin) to call
    /// `prune_expired_signals` alongside the admin (issue #779).
    PruneKeepers,
    /// Admin-configured maximum signals a provider may create per ledger day.
    /// 0 (default) disables the daily cap (issue #778).
    DailySignalLimit,
    /// Per-provider count of signals created on the current ledger day (issue #778).
    /// Key: (provider, day_bucket) where day_bucket = timestamp / 86400.
    ProviderDailySignalCount(Address, u64),
    /// Last signal id examined by `cleanup_expired_signals` (issue #1219).
    ExpiryCleanupCursor,
    /// Last signal id examined by `archive_old_signals` (issue #1219).
    ArchiveCursor,
    /// Per-trader reputation stats (issue #1672).
    TraderStats(Address),
    /// Admin-configured minimum reputation score required to register a signal
    /// (issue #1672). 0 (default) disables the gate.
    MinReputationScore,
}

/// On-chain trader reputation counters (issue #1672).
#[contracttype]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TraderStats {
    pub total_signals: u32,
    pub profitable_signals: u32,
    pub total_volume: i128,
}

#[contracttype]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingRewards {
    pub fee: i128,
    pub roi: i128,
}
#[contractimpl]
impl SignalRegistry {
    /* =========================
       INITIALIZATION
    ========================== */

    /// # Summary
    /// One-time contract initialization. Sets the admin address.
    ///
    /// # Parameters
    /// - `env`: Soroban environment.
    /// - `admin`: Address that will hold admin privileges.
    ///
    /// # Returns
    /// `Ok(())` on success.
    ///
    /// # Errors
    /// - [`AdminError::AlreadyInitialized`] if the contract has already been initialized.
    pub fn initialize(env: Env, admin: Address) -> Result<(), AdminError> {
        init_admin(&env, admin)?;
        set_contract_version(&env, SIGNAL_REGISTRY_VERSION);
        // Issue #812: a freshly-deployed contract has no legacy `SignalsV1`
        // rows (new signals are written directly in the current `Signal`
        // (v2) shape), so it starts at the current schema version. Contracts
        // upgraded in place from before this guard existed never call
        // `initialize` again; for them `migration::get_schema_version`
        // defaults to `SIGNAL_SCHEMA_V1`, which is what they actually are.
        migration::set_schema_version(&env, migration::SIGNAL_SCHEMA_V2);
        Ok(())
    }

    // ── Issue #811: upgrade-safe contract versioning ─────────────────────────

    /// Returns this contract's stored version. Cross-contract callers can use
    /// this to enforce a minimum compatible version before invoking this
    /// contract (see `shared::version::validate_callee_version`).
    pub fn get_contract_version(env: Env) -> u32 {
        shared_get_contract_version(&env)
    }

    /// Admin-only: replace this contract's executable with `new_wasm_hash`
    /// (previously uploaded via `Deployer::upload_contract_wasm`) and record
    /// `new_version` as the contract's version.
    ///
    /// `new_version` must be strictly greater than the currently stored
    /// version, rejecting accidental or malicious downgrades.
    ///
    /// # Errors
    /// - [`AdminError::Unauthorized`] — caller is not the admin.
    /// - [`AdminError::IncompatibleContractVersion`] — `new_version` is not
    ///   strictly greater than the currently stored version.
    pub fn upgrade(
        env: Env,
        caller: Address,
        new_wasm_hash: BytesN<32>,
        new_version: u32,
    ) -> Result<(), AdminError> {
        admin::require_admin(&env, &caller)?;
        caller.require_auth();

        let current_version = shared_get_contract_version(&env);
        guard_upgrade(current_version, new_version)
            .map_err(|_| AdminError::IncompatibleContractVersion)?;

        env.deployer().update_current_contract_wasm(new_wasm_hash);
        set_contract_version(&env, new_version);
        emit_contract_upgraded(&env, current_version, new_version);
        Ok(())
    }

    /// Register the TradeExecutor contract address (admin only). Required before `increment_adoption`.
    pub fn set_trade_executor(
        env: Env,
        caller: Address,
        executor: Address,
    ) -> Result<(), AdminError> {
        admin::require_config_admin(&env, &caller)?;
        caller.require_auth();
        env.storage()
            .instance()
            .set(&StorageKey::TradeExecutor, &executor);
        Ok(())
    }

    /// Register the UserPortfolio contract used for PREMIUM subscription checks.
    pub fn set_user_portfolio(
        env: Env,
        caller: Address,
        portfolio: Address,
    ) -> Result<(), AdminError> {
        admin::require_config_admin(&env, &caller)?;
        caller.require_auth();
        env.storage()
            .instance()
            .set(&StorageKey::UserPortfolio, &portfolio);
        Ok(())
    }

    /// Admin: migrate batched v1 signal records from [`StorageKey::SignalsV1`] into v2
    /// [`StorageKey::Signals`]. Idempotent; safe to call until all v1 rows are gone.
    pub fn migrate_signals_v1_to_v2(
        env: Env,
        caller: Address,
        batch_size: u32,
    ) -> Result<(), AdminError> {
        admin::require_config_admin(&env, &caller)?;
        caller.require_auth();
        migration::migrate_signals_v1_to_v2(&env, &caller, batch_size)
    }

    /// Result of the most recently completed v1→v2 migration's post-migration
    /// invariant check (issue #597): `None` until a migration run has fully
    /// drained v1 at least once; `verified: false` flags a reconciliation
    /// mismatch that needs manual review.
    pub fn get_migration_verification(env: Env) -> Option<migration::MigrationVerification> {
        migration::get_migration_verification(&env)
    }

    /// Read-only upgrade preflight (issue #1223): reports the stored contract
    /// version, whether `target_version` is accepted, and the v1→v2 migration
    /// state. Performs no storage writes, emits no events and requires no
    /// authorization, so operators can simulate it before calling `upgrade`.
    pub fn upgrade_preflight(env: Env, target_version: u32) -> UpgradePreflight {
        migration::upgrade_preflight(&env, target_version)
    }

    /* =========================
       ADMIN FUNCTIONS
    ========================== */

    /// Check storage usage across instance maps. Emits `StorageCapacityWarning`
    /// if total entry count exceeds 80% of the configured limit.
    pub fn check_storage_capacity(env: Env) -> storage_monitor::StorageUsage {
        storage_monitor::check_storage_capacity(&env)
    }

    /// Admin: archive old expired signals to free instance storage.
    /// Returns the number of signals removed.
    pub fn admin_cleanup_storage(
        env: Env,
        caller: Address,
        batch_size: u32,
    ) -> Result<u32, AdminError> {
        admin::require_config_admin(&env, &caller)?;
        caller.require_auth();
        Ok(storage_monitor::admin_cleanup_storage(&env, batch_size))
    }

    /// Admin: declare the legal [min, max] range for a named strategy parameter.
    /// Subsequent calls to `validate_strategy_param` will enforce this range.
    ///
    /// # Errors
    /// - [`AdminError::Unauthorized`] — caller is not the config admin.
    /// - [`AdminError::InvalidParameter`] — min > max.
    pub fn set_param_bounds(
        env: Env,
        caller: Address,
        param: Symbol,
        min: i128,
        max: i128,
    ) -> Result<(), AdminError> {
        admin::require_config_admin(&env, &caller)?;
        caller.require_auth();
        param_bounds::set_param_bounds(&env, param, param_bounds::ParamBounds { min, max })
    }

    /// Validate `value` against the declared bounds for `param`.
    /// Returns `Ok(())` if within range or no bounds declared.
    ///
    /// # Errors
    /// - [`AdminError::InvalidParameter`] — value is outside [min, max].
    pub fn validate_strategy_param(
        env: Env,
        param: Symbol,
        value: i128,
    ) -> Result<(), AdminError> {
        param_bounds::validate_param(&env, param, value)
    }

    pub fn set_min_stake(env: Env, caller: Address, new_amount: i128) -> Result<(), AdminError> {
        admin::set_min_stake(&env, &caller, new_amount)
    }

    /// Admin: configure the minimum seconds between signal submissions per provider.
    /// A value of 0 disables cooldown enforcement (issue #661).
    pub fn set_submission_cooldown(
        env: Env,
        caller: Address,
        cooldown_secs: u64,
    ) -> Result<(), AdminError> {
        admin::require_config_admin(&env, &caller)?;
        caller.require_auth();
        env.storage()
            .instance()
            .set(&StorageKey::SubmissionCooldown, &cooldown_secs);
        Ok(())
    }

    /// Admin: set the minimum reputation score a provider must hold before
    /// registering a signal (issue #1672). A value of 0 disables the gate.
    pub fn set_min_reputation_score(
        env: Env,
        caller: Address,
        min_score: u32,
    ) -> Result<(), AdminError> {
        admin::require_config_admin(&env, &caller)?;
        caller.require_auth();
        env.storage()
            .instance()
            .set(&StorageKey::MinReputationScore, &min_score);
        Ok(())
    }

    /// Returns the configured minimum reputation score (0 = gate disabled).
    pub fn get_min_reputation_score(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&StorageKey::MinReputationScore)
            .unwrap_or(0u32)
    }

    /// Read-only trader reputation stats for `trader` (issue #1672).
    pub fn get_trader_stats(env: Env, trader: Address) -> TraderStats {
        env.storage()
            .instance()
            .get(&StorageKey::TraderStats(trader))
            .unwrap_or_default()
    }

    /// Returns the current submission cooldown in seconds (0 = disabled).
    pub fn get_submission_cooldown(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&StorageKey::SubmissionCooldown)
            .unwrap_or(0u64)
    }

    /// Admin: set the maximum number of signals a provider may create per ledger day.
    /// A value of 0 disables the daily cap (issue #778).
    pub fn set_daily_signal_limit(env: Env, caller: Address, limit: u32) -> Result<(), AdminError> {
        admin::require_config_admin(&env, &caller)?;
        caller.require_auth();
        env.storage()
            .instance()
            .set(&StorageKey::DailySignalLimit, &limit);
        Ok(())
    }

    /// Admin: configure bounded ledger-window submission quotas (Issue #1138).
    pub fn set_submission_quota(
        env: Env,
        caller: Address,
        config: submission_quota::QuotaConfig,
    ) -> Result<(), AdminError> {
        admin::require_config_admin(&env, &caller)?;
        caller.require_auth();
        submission_quota::set_config(&env, &config)
    }

    /// Returns the configured submission quota, if any.
    pub fn get_submission_quota(env: Env) -> Option<submission_quota::QuotaConfig> {
        submission_quota::get_config(&env)
    }

    /// Returns `(provider_used, global_used)` in the current quota window.
    pub fn get_submission_quota_usage(env: Env, provider: Address) -> (u32, u32) {
        submission_quota::usage(&env, &provider)
    }

    /// Admin: configure a per-category submission ceiling (Issue #1422).
    ///
    /// `category_limit = 0` disables the ceiling for that category.
    /// When a global `QuotaConfig` is active its `window_ledgers` must match
    /// the value supplied here, so both quota types share the same window boundary.
    pub fn set_category_submission_quota(
        env: Env,
        caller: Address,
        category: categories::SignalCategory,
        config: submission_quota::CategoryQuotaConfig,
    ) -> Result<(), AdminError> {
        admin::require_config_admin(&env, &caller)?;
        caller.require_auth();
        submission_quota::set_category_config(&env, &category, &config)
    }

    /// Returns the configured per-category submission quota for `category`, if any.
    pub fn get_category_submission_quota(
        env: Env,
        category: categories::SignalCategory,
    ) -> Option<submission_quota::CategoryQuotaConfig> {
        submission_quota::get_category_config(&env, &category)
    }

    /// Returns the number of submissions recorded for `category` in the current window.
    pub fn get_category_submission_usage(env: Env, category: categories::SignalCategory) -> u32 {
        submission_quota::category_usage(&env, &category)
    }

    /// Transition a provider's lifecycle status (Issue #1137).
    /// Returns the previous status.
    pub fn set_provider_status(
        env: Env,
        caller: Address,
        provider: Address,
        next: provider_status::ProviderStatus,
    ) -> Result<provider_status::ProviderStatus, errors::ProviderStatusError> {
        provider_status::transition(&env, &caller, &provider, next)
    }

    /// Canonical lifecycle status of `provider` (Issue #1137).
    pub fn get_provider_status(env: Env, provider: Address) -> provider_status::ProviderStatus {
        provider_status::get_status(&env, &provider)
    }

    // ── Issue #1420: appeal window for provider suspension decisions ──────────

    /// Admin: configure the appeal window policy (window duration).
    ///
    /// `window_secs` must be in
    /// `[suspension_appeal::MIN_APPEAL_WINDOW_SECS, suspension_appeal::MAX_APPEAL_WINDOW_SECS]`.
    pub fn set_appeal_policy(
        env: Env,
        caller: Address,
        policy: suspension_appeal::AppealPolicy,
    ) -> Result<(), AdminError> {
        admin::require_config_admin(&env, &caller)?;
        caller.require_auth();
        suspension_appeal::set_policy(&env, &policy)
    }

    /// Returns the current appeal policy.
    pub fn get_appeal_policy(env: Env) -> suspension_appeal::AppealPolicy {
        suspension_appeal::get_policy(&env)
    }

    /// Whether `provider` is currently eligible to submit an appeal.
    pub fn is_appeal_eligible(env: Env, provider: Address) -> bool {
        suspension_appeal::is_eligible(&env, &provider)
    }

    /// Suspended provider submits an appeal within the configured window (Issue #1420).
    ///
    /// Returns the created `SuspensionAppeal` record.
    ///
    /// # Errors
    /// - `AdminError::Unauthorized` — provider is not suspended.
    /// - `AdminError::AlreadyApproved` — a prior appeal already exists.
    pub fn submit_suspension_appeal(
        env: Env,
        provider: Address,
    ) -> Result<suspension_appeal::SuspensionAppeal, AdminError> {
        suspension_appeal::submit_appeal(&env, &provider)
    }

    /// Returns the appeal record for `provider`, if one exists.
    pub fn get_suspension_appeal(
        env: Env,
        provider: Address,
    ) -> Option<suspension_appeal::SuspensionAppeal> {
        suspension_appeal::get_appeal(&env, &provider)
    }

    /// Authorized reviewer resolves a pending appeal (Issue #1420).
    ///
    /// On approval the provider's status becomes `Active`.
    /// On denial the provider's status becomes `Banned`.
    /// Late resolution (past deadline) returns `AdminError::PauseExpired` and
    /// records the appeal as auto-denied.
    ///
    /// # Errors
    /// - `AdminError::Unauthorized` — caller is not the admin.
    /// - `AdminError::ProposalNotFound` — no appeal record for this provider.
    /// - `AdminError::ProposalAlreadyExecuted` — appeal already resolved.
    /// - `AdminError::PauseExpired` — appeal deadline has passed.
    pub fn resolve_suspension_appeal(
        env: Env,
        reviewer: Address,
        provider: Address,
        outcome: suspension_appeal::AppealOutcome,
    ) -> Result<(), AdminError> {
        suspension_appeal::resolve_appeal(&env, &reviewer, &provider, outcome)
    }

    /// Returns the current per-provider daily signal creation cap (0 = disabled).
    pub fn get_daily_signal_limit(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&StorageKey::DailySignalLimit)
            .unwrap_or(0u32)
    }

    /// Admin: configure the maximum concurrent active-signal count per provider tier.
    pub fn set_tier_signal_limits(
        env: Env,
        caller: Address,
        bronze: u32,
        silver: u32,
        gold: u32,
    ) -> Result<(), AdminError> {
        admin::set_tier_signal_limits(&env, &caller, bronze, silver, gold)
    }

    /// User stakes tokens. Rate-limited to 5 changes per day.
    ///
    /// # Reentrancy risk assessment (Issue #781)
    /// `amount` is bookkeeping against the in-contract `ProviderStakes` map
    /// only ([`stake::stake`]) — this entrypoint makes **no cross-contract
    /// call** (no token transfer, no `StakeVault` invocation), so there is no
    /// external callee that could reenter during this call. No guard needed.
    /// If a real token transfer is added here in the future, it must go
    /// through [`reentrancy::guarded`] the same way [`Self::ban_provider`] and
    /// [`Self::unstake_tokens`] do.
    pub fn stake_tokens(env: Env, provider: Address, amount: i128) -> Result<(), AdminError> {
        provider.require_auth();
        let trust = reputation::get_trust_score(&env, &provider)
            .map(|d| d.score)
            .unwrap_or(0);
        rl::check_rate_limit(&env, &provider, RLAction::StakeChange, trust)
            .map_err(|_| AdminError::RateLimitExceeded)?;

        let mut stakes = Self::get_provider_stakes_map(&env);
        stake::stake(&env, &mut stakes, &provider, amount).map_err(|e| match e {
            stake::ContractError::InvalidStakeAmount
            | stake::ContractError::NoStakeFound
            | stake::ContractError::StakeLocked
            | stake::ContractError::InsufficientStake
            | stake::ContractError::BelowMinimumStake => AdminError::InvalidParameter,
        })?;
        Self::save_provider_stakes_map(&env, &stakes);
        rl::record_action(&env, &provider, RLAction::StakeChange);
        Ok(())
    }

    /// User unstakes tokens. Rate-limited to 5 changes per day.
    ///
    /// # Reentrancy risk assessment (Issue #781)
    /// Like [`Self::stake_tokens`], this entrypoint makes no cross-contract
    /// call today — `amount` is bookkeeping against the in-contract
    /// `ProviderStakes` map only ([`stake::unstake`]). It is nonetheless
    /// guarded (originally Issue #264, now on the shared
    /// [`reentrancy::guarded`] primitive) as defense in depth for a
    /// fund-affecting flow, and so that a future token transfer added here
    /// is automatically covered by the same contract-wide lock used by
    /// [`Self::ban_provider`].
    pub fn unstake_tokens(env: Env, provider: Address) -> Result<(), AdminError> {
        provider.require_auth();

        reentrancy::guarded(&env, || {
            let trust = reputation::get_trust_score(&env, &provider)
                .map(|d| d.score)
                .unwrap_or(0);
            rl::check_rate_limit(&env, &provider, RLAction::StakeChange, trust)
                .map_err(|_| AdminError::RateLimitExceeded)?;

            let mut stakes = Self::get_provider_stakes_map(&env);
            let _ = stake::unstake(&env, &mut stakes, &provider).map_err(|e| match e {
                stake::ContractError::InvalidStakeAmount
                | stake::ContractError::NoStakeFound
                | stake::ContractError::StakeLocked
                | stake::ContractError::InsufficientStake
                | stake::ContractError::BelowMinimumStake => AdminError::InvalidParameter,
            })?;
            Self::save_provider_stakes_map(&env, &stakes);
            rl::record_action(&env, &provider, RLAction::StakeChange);
            Ok(())
        })
    }

    pub fn set_trade_fee(env: Env, caller: Address, new_fee_bps: u32) -> Result<(), AdminError> {
        admin::set_trade_fee(&env, &caller, new_fee_bps)
    }

    pub fn set_risk_defaults(
        env: Env,
        caller: Address,
        stop_loss: u32,
        position_limit: u32,
    ) -> Result<(), AdminError> {
        admin::set_risk_defaults(&env, &caller, stop_loss, position_limit)
    }

    /// Admin: update rate limit config for an action type.
    pub fn set_rate_limit_config(
        env: Env,
        caller: Address,
        action: RLAction,
        window_secs: u64,
        max_actions: u32,
    ) -> Result<(), AdminError> {
        admin::require_config_admin(&env, &caller)?;
        caller.require_auth();
        rl::set_config(
            &env,
            action,
            RateLimitConfig {
                window_secs,
                max_actions,
            },
        );
        Ok(())
    }

    pub fn pause_trading(env: Env, caller: Address) -> Result<(), AdminError> {
        admin::pause_trading(&env, &caller)
    }

    pub fn unpause_trading(env: Env, caller: Address) -> Result<(), AdminError> {
        admin::unpause_trading(&env, &caller)
    }

    // ── Fee Collection Pause (Issue #189) ────────────────────────────────────

    /// Pause fee collection while allowing reads and position closures.
    pub fn pause_fee_collection(env: Env, caller: Address) -> Result<(), AdminError> {
        admin::pause_fee_collection(&env, &caller)
    }

    /// Resume fee collection.
    pub fn resume_fee_collection(env: Env, caller: Address) -> Result<(), AdminError> {
        admin::resume_fee_collection(&env, &caller)
    }

    /// Check if fee collection is currently paused.
    pub fn is_fee_collection_paused(env: Env) -> bool {
        admin::is_fee_collection_paused(&env)
    }

    pub fn pause_category(
        env: Env,
        caller: Address,
        category: String,
        duration: Option<u64>,
        reason: String,
    ) -> Result<(), AdminError> {
        admin::pause_category(&env, &caller, category, duration, reason)
    }

    pub fn unpause_category(env: Env, caller: Address, category: String) -> Result<(), AdminError> {
        admin::unpause_category(&env, &caller, category)
    }

    pub fn get_pause_states(env: Env) -> Map<String, PauseState> {
        admin::get_pause_states(&env)
    }

    pub fn propose_admin_transfer(
        env: Env,
        caller: Address,
        new_admin: Address,
    ) -> Result<(), AdminError> {
        admin::propose_admin_transfer(&env, &caller, new_admin)
    }

    pub fn accept_admin_transfer(env: Env, caller: Address) -> Result<(), AdminError> {
        admin::accept_admin_transfer(&env, &caller)
    }

    pub fn cancel_admin_transfer(env: Env, caller: Address) -> Result<(), AdminError> {
        admin::cancel_admin_transfer(&env, &caller)
    }

    pub fn set_guardian(env: Env, caller: Address, guardian: Address) -> Result<(), AdminError> {
        admin::set_guardian(&env, &caller, guardian)
    }

    pub fn revoke_guardian(env: Env, caller: Address) -> Result<(), AdminError> {
        admin::revoke_guardian(&env, &caller)
    }

    pub fn get_guardian(env: Env) -> Option<Address> {
        admin::get_guardian(&env)
    }

    pub fn get_admin(env: Env) -> Result<Address, AdminError> {
        get_admin(&env)
    }

    /// Root admin: assign the scoped admin for configuration, emergency, or treasury operations.
    pub fn set_admin_role(
        env: Env,
        caller: Address,
        role: AdminRole,
        account: Address,
    ) -> Result<(), AdminError> {
        admin::set_admin_role(&env, &caller, role, account)
    }

    /// Read the configured scoped admin for a role, if one has been assigned.
    pub fn get_admin_role(env: Env, role: AdminRole) -> Option<Address> {
        admin::get_admin_role(&env, role)
    }

    /// Schedule a signal for future publication. `signal_data` must use the
    /// current V2 shape; stored internally as `VersionedSignalData::V2` so
    /// that legacy V1 records coexist transparently (Issue #568).
    pub fn schedule(
        env: Env,
        provider: Address,
        signal_data: SignalDataV2,
        publish_at: u64,
        recurrence: RecurrencePattern,
    ) -> Result<u64, AdminError> {
        scheduling::schedule_signal(env, provider, signal_data, publish_at, recurrence)
    }

    pub fn trigger_scheduled_publications(env: Env) -> Vec<u64> {
        scheduling::publish_scheduled_signals(env)
    }

    pub fn cancel_schedule(
        env: Env,
        provider: Address,
        schedule_id: u64,
    ) -> Result<(), AdminError> {
        scheduling::cancel_scheduled_signal(env, provider, schedule_id)
    }

    pub fn get_config(env: Env) -> AdminConfig {
        get_admin_config(&env)
    }

    /// Returns the semantic version and git commit hash embedded at build time.
    pub fn get_build_info(env: Env) -> soroban_sdk::Map<soroban_sdk::String, soroban_sdk::String> {
        let mut m = soroban_sdk::Map::new(&env);
        m.set(
            soroban_sdk::String::from_str(&env, "version"),
            soroban_sdk::String::from_str(&env, env!("CARGO_PKG_VERSION")),
        );
        m.set(
            soroban_sdk::String::from_str(&env, "source_hash"),
            soroban_sdk::String::from_str(&env, env!("STELLAR_SOURCE_HASH")),
        );
        m.set(
            soroban_sdk::String::from_str(&env, "git_commit"),
            soroban_sdk::String::from_str(&env, env!("STELLAR_GIT_COMMIT")),
        );
        m
    }

    /// Keeper entrypoint: proactively bump TTL for all hot leaderboard keys.
    ///
    /// Open to any caller — no admin auth required — since this is a purely
    /// additive/protective operation.  Callers pay the transaction fee.
    pub fn bump_leaderboard_ttl(env: Env) {
        leaderboard::bump_all_leaderboard_keys(&env);
    }

    /// Keeper entrypoint: bump TTL for the active-signals storage key.
    ///
    /// Extend the top-level `StorageKey::Signals` map so active signal data
    /// is never unexpectedly archived.  Open to any caller.
    pub fn bump_signals_ttl(env: Env) {
        stellar_swipe_common::ttl_manager::force_bump_persistent(&env, &StorageKey::Signals);
        stellar_swipe_common::ttl_manager::force_bump_persistent(
            &env,
            &StorageKey::ActiveSignalsByCategory,
        );
    }

    /// Read-only health probe for monitoring and front-ends (no auth).
    ///
    /// `expired_signal_count` reports how many stored signals are past their
    /// expiry timestamp and thus reclaimable via `prune_expired_signals`
    /// (issue #779).
    pub fn health_check(env: Env) -> RegistryHealthStatus {
        let version = String::from_str(&env, env!("CARGO_PKG_VERSION"));
        let signals = Self::get_signals_map(&env);
        let expired_signal_count = expiry::count_prunable_signals(&env, &signals);
        if !admin::has_admin(&env) {
            let status = RegistryHealthStatus {
                is_initialized: false,
                is_paused: false,
                version,
                admin: placeholder_admin(&env),
                expired_signal_count,
                initialized_at: 0,
            };
            emit_health_event(
                &env,
                &HealthStatus {
                    is_initialized: status.is_initialized,
                    is_paused: status.is_paused,
                    version: status.version.clone(),
                    admin: status.admin.clone(),
                    initialized_at: status.initialized_at,
                },
            );
            return status;
        }
        let admin_addr = match get_admin(&env) {
            Ok(a) => a,
            Err(_) => placeholder_admin(&env),
        };
        let status = RegistryHealthStatus {
            is_initialized: true,
            is_paused: is_trading_paused(&env),
            version,
            admin: admin_addr,
            expired_signal_count,
            initialized_at: env.ledger().timestamp(),
        };
        emit_health_event(
            &env,
            &HealthStatus {
                is_initialized: status.is_initialized,
                is_paused: status.is_paused,
                version: status.version.clone(),
                admin: status.admin.clone(),
                initialized_at: status.initialized_at,
            },
        );
        status
    }

    /// Permanently remove up to `max_entries` expired signals from instance
    /// storage to bound rent costs and keep `get_active_signals` scans cheap
    /// (issue #779). Only the admin or an allowlisted keeper may call this.
    ///
    /// Pruned signal ids are also dropped from the per-category index.
    /// Returns the number of signals removed; `max_entries == 0` is a no-op
    /// that returns 0.
    ///
    /// # Errors
    /// - [`AdminError::Unauthorized`] if `caller` is neither admin nor an
    ///   allowlisted keeper.
    pub fn prune_expired_signals(
        env: Env,
        caller: Address,
        max_entries: u32,
    ) -> Result<u32, AdminError> {
        caller.require_auth();
        if admin::require_admin(&env, &caller).is_err() && !Self::is_prune_keeper(&env, &caller) {
            return Err(AdminError::Unauthorized);
        }
        if max_entries == 0 {
            return Ok(0);
        }

        let signals = Self::get_signals_map(&env);
        let pruned = expiry::prune_expired_signals(&env, &signals, max_entries);

        if !pruned.is_empty() {
            let mut cat_map = Self::get_category_index_map(&env);
            for signal in pruned.iter() {
                if signal.status == SignalStatus::Active {
                    validation::decrement_provider_active_count(&env, &signal.provider);
                }
                let old_list = cat_map
                    .get(signal.category.clone())
                    .unwrap_or(Vec::new(&env));
                let mut new_list = Vec::new(&env);
                for j in 0..old_list.len() {
                    let sid = old_list.get(j).unwrap();
                    if sid != signal.id {
                        new_list.push_back(sid);
                    }
                }
                cat_map.set(signal.category.clone(), new_list);
            }
            Self::save_category_index_map(&env, &cat_map);
        }

        Ok(pruned.len())
    }

    /// Allowlist a keeper address permitted to call `prune_expired_signals`
    /// (admin only). Adding an already-listed keeper is a no-op.
    pub fn add_prune_keeper(env: Env, caller: Address, keeper: Address) -> Result<(), AdminError> {
        admin::require_config_admin(&env, &caller)?;
        caller.require_auth();
        let mut keepers = Self::get_prune_keepers(env.clone());
        if !keepers.contains(&keeper) {
            keepers.push_back(keeper);
            env.storage()
                .instance()
                .set(&StorageKey::PruneKeepers, &keepers);
        }
        Ok(())
    }

    /// Remove a keeper address from the prune allowlist (admin only).
    pub fn remove_prune_keeper(
        env: Env,
        caller: Address,
        keeper: Address,
    ) -> Result<(), AdminError> {
        admin::require_config_admin(&env, &caller)?;
        caller.require_auth();
        let keepers = Self::get_prune_keepers(env.clone());
        let mut remaining = Vec::new(&env);
        for i in 0..keepers.len() {
            let addr = keepers.get(i).unwrap();
            if addr != keeper {
                remaining.push_back(addr);
            }
        }
        env.storage()
            .instance()
            .set(&StorageKey::PruneKeepers, &remaining);
        Ok(())
    }

    /// Current prune-keeper allowlist (read-only).
    pub fn get_prune_keepers(env: Env) -> Vec<Address> {
        env.storage()
            .instance()
            .get(&StorageKey::PruneKeepers)
            .unwrap_or(Vec::new(&env))
    }

    fn is_prune_keeper(env: &Env, caller: &Address) -> bool {
        Self::get_prune_keepers(env.clone()).contains(caller)
    }

    pub fn set_circuit_breaker_config(
        env: Env,
        caller: Address,
        config: stellar_swipe_common::emergency::CircuitBreakerConfig,
    ) -> Result<(), AdminError> {
        admin::set_circuit_breaker_config(&env, &caller, config)
    }

    pub fn get_circuit_breaker_config(
        env: Env,
    ) -> Option<stellar_swipe_common::emergency::CircuitBreakerConfig> {
        admin::get_circuit_breaker_config(&env)
    }

    pub fn get_circuit_breaker_stats(
        env: Env,
    ) -> stellar_swipe_common::emergency::CircuitBreakerStats {
        admin::get_circuit_breaker_stats(&env)
    }

    pub fn is_paused(env: Env) -> bool {
        is_trading_paused(&env)
    }

    pub fn get_pause_info(env: Env) -> PauseState {
        admin::get_pause_info(&env)
    }

    // Multi-sig functions
    pub fn enable_multisig(
        env: Env,
        caller: Address,
        signers: Vec<Address>,
        threshold: u32,
    ) -> Result<(), AdminError> {
        admin::enable_multisig(&env, &caller, signers, threshold)
    }

    pub fn disable_multisig(env: Env, caller: Address) -> Result<(), AdminError> {
        admin::disable_multisig(&env, &caller)
    }

    pub fn is_multisig_enabled(env: Env) -> bool {
        admin::is_multisig_enabled(&env)
    }

    pub fn get_multisig_signers(env: Env) -> Vec<Address> {
        admin::get_multisig_signers(&env)
    }

    pub fn get_multisig_threshold(env: Env) -> u32 {
        admin::get_multisig_threshold(&env)
    }

    pub fn add_multisig_signer(
        env: Env,
        caller: Address,
        new_signer: Address,
    ) -> Result<(), AdminError> {
        admin::add_multisig_signer(&env, &caller, new_signer)
    }

    pub fn remove_multisig_signer(
        env: Env,
        caller: Address,
        signer_to_remove: Address,
    ) -> Result<(), AdminError> {
        admin::remove_multisig_signer(&env, &caller, signer_to_remove)
    }

    /* =========================
       MULTISIG APPROVAL WORKFLOW
    ========================== */

    /// Propose a critical admin action for M-of-N approval.
    pub fn propose_critical_action(
        env: Env,
        caller: Address,
        payload: multisig_approvals::CriticalActionPayload,
    ) -> Result<u64, AdminError> {
        multisig_approvals::propose_critical_action(&env, &caller, payload)
    }

    /// Approve a pending critical action proposal.
    pub fn approve_proposal(
        env: Env,
        caller: Address,
        proposal_id: u64,
    ) -> Result<ProposalStatus, AdminError> {
        multisig_approvals::approve_proposal(&env, &caller, proposal_id)
    }

    /// Cancel a pending or timelocked proposal.
    pub fn cancel_proposal(env: Env, caller: Address, proposal_id: u64) -> Result<(), AdminError> {
        multisig_approvals::cancel_proposal(&env, &caller, proposal_id)
    }

    /// Execute an approved proposal after the timelock elapses.
    pub fn execute_proposal(env: Env, caller: Address, proposal_id: u64) -> Result<(), AdminError> {
        multisig_approvals::execute_proposal(&env, &caller, proposal_id)
    }

    /// Read a proposal by id.
    pub fn get_approval_proposal(
        env: Env,
        proposal_id: u64,
    ) -> Result<ApprovalProposal, AdminError> {
        multisig_approvals::get_approval_proposal(&env, proposal_id)
    }

    /// Read timelock delay configuration for critical actions.
    pub fn get_multisig_timelock_config(env: Env) -> MultisigTimelockConfig {
        multisig_approvals::get_timelock_config(&env)
    }

    /// Update timelock delays (requires single-admin or direct signer when multisig disabled).
    pub fn set_multisig_timelock_config(
        env: Env,
        caller: Address,
        config: MultisigTimelockConfig,
    ) -> Result<(), AdminError> {
        multisig_approvals::set_timelock_config(&env, &caller, config)
    }

    pub fn claim_pending_rewards(env: Env, caller: Address) -> (i128, i128) {
        caller.require_auth();
        let pending = Self::get_pending_rewards(&env, &caller);
        if pending.fee == 0 && pending.roi == 0 {
            return (0, 0);
        }
        // Clear storage before transfer (reentrancy-safe)
        Self::store_pending_rewards(&env, &caller, &PendingRewards { fee: 0, roi: 0 });

        // TODO: Transfer tokens from the fee collector to the caller.
        // Use the token contract address stored in your contract (e.g., fee_collector).
        // Example:
        // let token_client = TokenClient::new(&env, &fee_collector_address);
        // token_client.transfer(&fee_collector_address, &caller, &pending.fee);
        // Similarly for ROI token.

        (pending.fee, pending.roi)
    }

    /* =========================
       INTERNAL HELPERS
    ========================== */

    /// Allocates the next signal id from a persistent monotonic counter.
    ///
    /// # Invariant (issue #977)
    /// `StorageKey::SignalCounter` only ever increases, and every id it has
    /// ever produced is permanently retired — ids are never reused, even if
    /// the corresponding record is later removed. `migrate_signals_v1_to_v2`
    /// relies on this: it never calls `next_signal_id`, instead re-writing
    /// each legacy `SignalV1` row into the v2 map at its *original* id, so a
    /// migration can only collide with a freshly-created signal if the
    /// counter were smaller than the highest legacy id — which is why the
    /// counter itself (not the v1/v2 map lengths) is the bound the migration
    /// scans against. A restart or replay is safe because the counter is
    /// read fresh from persistent storage on every call; nothing in this
    /// path is order- or session-dependent.
    fn next_signal_id(env: &Env) -> u64 {
        let mut counter: u64 = env
            .storage()
            .instance()
            .get(&StorageKey::SignalCounter)
            .unwrap_or(0);

        counter = counter.checked_add(1).expect("signal id overflow");

        env.storage()
            .instance()
            .set(&StorageKey::SignalCounter, &counter);

        counter
    }

    fn next_trade_id(env: &Env) -> u64 {
        let mut counter: u64 = env
            .storage()
            .instance()
            .get(&StorageKey::TradeCounter)
            .unwrap_or(0);
        counter = counter.checked_add(1).expect("trade id overflow");
        env.storage()
            .instance()
            .set(&StorageKey::TradeCounter, &counter);
        counter
    }

    fn get_trade_executions_map(env: &Env) -> Map<u64, TradeExecution> {
        env.storage()
            .instance()
            .get(&StorageKey::TradeExecutions)
            .unwrap_or(Map::new(env))
    }

    fn save_trade_executions_map(env: &Env, map: &Map<u64, TradeExecution>) {
        env.storage()
            .instance()
            .set(&StorageKey::TradeExecutions, map);
    }

    fn get_signals_map(env: &Env) -> Map<u64, Signal> {
        env.storage()
            .instance()
            .get(&StorageKey::Signals)
            .unwrap_or(Map::new(env))
    }

    fn save_signals_map(env: &Env, map: &Map<u64, Signal>) {
        env.storage().instance().set(&StorageKey::Signals, map);
    }

    fn get_category_index_map(env: &Env) -> Map<SignalCategory, Vec<u64>> {
        env.storage()
            .instance()
            .get(&StorageKey::ActiveSignalsByCategory)
            .unwrap_or(Map::new(env))
    }

    fn save_category_index_map(env: &Env, map: &Map<SignalCategory, Vec<u64>>) {
        env.storage()
            .instance()
            .set(&StorageKey::ActiveSignalsByCategory, map);
    }

    fn get_provider_stakes_map(env: &Env) -> Map<Address, stake::StakeInfo> {
        env.storage()
            .instance()
            .get(&StorageKey::ProviderStakes)
            .unwrap_or(Map::new(env))
    }

    fn save_provider_stakes_map(env: &Env, map: &Map<Address, stake::StakeInfo>) {
        env.storage()
            .instance()
            .set(&StorageKey::ProviderStakes, map);
    }

    fn get_provider_stats_map(env: &Env) -> Map<Address, ProviderPerformance> {
        env.storage()
            .instance()
            .get(&StorageKey::ProviderStats)
            .unwrap_or(Map::new(env))
    }

    fn save_provider_stats_map(env: &Env, map: &Map<Address, ProviderPerformance>) {
        env.storage()
            .instance()
            .set(&StorageKey::ProviderStats, map);
    }

    fn get_signal_templates_map(env: &Env) -> Map<Address, Vec<StoredSignalTemplate>> {
        env.storage()
            .instance()
            .get(&StorageKey::SignalTemplates)
            .unwrap_or(Map::new(env))
    }

    fn save_signal_templates_map(env: &Env, map: &Map<Address, Vec<StoredSignalTemplate>>) {
        env.storage()
            .instance()
            .set(&StorageKey::SignalTemplates, map);
    }

    fn validate_asset_pair(env: &Env, asset_pair: &String) -> Result<(), AdminError> {
        validate_asset_pair_common(env, asset_pair).map_err(|e| match e {
            AssetPairError::InvalidFormat
            | AssetPairError::InvalidAssetCode
            | AssetPairError::InvalidIssuer
            | AssetPairError::SameAssets => AdminError::InvalidAssetPair,
        })
    }

    /// Returns `true` if the Stellar account for `provider` still exists on-chain.
    /// A merged (deleted) account returns `false`.
    fn check_provider_exists(_env: &Env, _provider: &Address) -> bool {
        // Account existence is not queryable from contract WASM; assume present.
        true
    }

    /// Mark a signal as orphaned (provider account deleted), emit the event, and persist.
    fn orphan_signal(env: &Env, signals: &mut Map<u64, Signal>, signal_id: u64) {
        if let Some(mut signal) = signals.get(signal_id) {
            signal.status = SignalStatus::ProviderDeleted;
            signals.set(signal_id, signal);
            Self::save_signals_map(env, signals);
            events::emit_signal_orphaned(
                env,
                signal_id,
                String::from_str(env, "provider_account_deleted"),
            );
        }
    }

    fn get_pending_rewards(env: &Env, address: &Address) -> PendingRewards {
        env.storage()
            .instance()
            .get(&StorageKey::PendingRewards(address.clone()))
            .unwrap_or(PendingRewards { fee: 0, roi: 0 })
    }

    fn store_pending_rewards(env: &Env, address: &Address, rewards: &PendingRewards) {
        env.storage()
            .instance()
            .set(&StorageKey::PendingRewards(address.clone()), rewards);
    }

    fn add_pending_rewards(env: &Env, address: &Address, fee_add: i128, roi_add: i128) {
        let mut current = Self::get_pending_rewards(env, address);
        current.fee += fee_add;
        current.roi += roi_add;
        Self::store_pending_rewards(env, address, &current);
    }

    /* =========================
       PUBLIC API
    ========================== */

    /// # Summary
    /// Create a new trading signal. The provider must authorize the call.
    /// Signals are rate-limited and subject to pause state checks.
    ///
    /// # Reentrancy risk assessment (Issue #781)
    /// The provider's stake tier is read from local storage
    /// (`ProviderStakes` / the provider's `stake_tier` profile field) — this
    /// function makes **no cross-contract call**, so there is no external
    /// callee that could reenter during signal creation. No guard needed.
    ///
    /// # Parameters
    /// - `env`: Soroban environment.
    /// - `provider`: Address of the signal provider (must authorize).
    /// - `asset_pair`: Asset pair string (e.g. `"XLM/USDC"`).
    /// - `action`: [`SignalAction::Buy`] or [`SignalAction::Sell`].
    /// - `price`: Target price for the signal (must be > 0).
    /// - `rationale`: Human-readable rationale for the signal.
    /// - `expiry`: Unix timestamp when the signal expires (must be in the future, max 30 days).
    /// - `category`: Signal category (e.g. SWING, SCALP, PREMIUM).
    /// - `tags`: Up to 10 tags for discoverability.
    /// - `risk_level`: Risk classification (Low, Medium, High).
    ///
    /// # Returns
    /// The new signal ID.
    ///
    /// # Errors
    /// - [`AdminError::TradingPaused`] — signals category is paused.
    /// - [`AdminError::RateLimitExceeded`] — provider has exceeded submission rate limit.
    /// - [`AdminError::InvalidAssetPair`] — asset_pair format is invalid.
    /// - Panics if expiry is in the past or exceeds 30 days.
    pub fn create_signal(
        env: Env,
        provider: Address,
        asset_pair: String,
        action: SignalAction,
        price: i128,
        rationale: String,
        expiry: u64,
        category: SignalCategory,
        tags: Vec<String>,
        risk_level: RiskLevel,
    ) -> Result<u64, AdminError> {
        provider.require_auth();
        // Analytics: session start on first call by this provider
        shared::events::emit_session_started_once(&env, &provider);
        Self::create_signal_internal(
            &env, provider, asset_pair, action, price, rationale, expiry, category, tags,
            risk_level,
        )
    }

    fn create_signal_internal(
        env: &Env,
        provider: Address,
        asset_pair: String,
        action: SignalAction,
        price: i128,
        rationale: String,
        expiry: u64,
        category: SignalCategory,
        tags: Vec<String>,
        risk_level: RiskLevel,
    ) -> Result<u64, AdminError> {
        // Check if signals are paused
        admin::require_not_paused(env, String::from_str(env, CAT_SIGNALS))?;
        admin::require_not_paused(env, String::from_str(env, CAT_TRADING))?;

        // Comprehensive input validation (issue #634)
        validation::validate_signal_input(env, &asset_pair, price, &rationale, expiry, tags.len())
            .map_err(|e| match e {
                errors::SignalValidationError::InvalidAssetPair => AdminError::InvalidAssetPair,
                errors::SignalValidationError::InvalidPrice
                | errors::SignalValidationError::EmptyRationale
                | errors::SignalValidationError::RationaleTooLong
                | errors::SignalValidationError::InvalidExpiry
                | errors::SignalValidationError::TooManyTags => AdminError::InvalidParameter,
                errors::SignalValidationError::DailyLimitExceeded => {
                    AdminError::SignalLimitExceeded
                }
            })?;

        // Issue #424: Banned providers cannot submit signals
        if providers::is_provider_banned(env, &provider) {
            return Err(AdminError::Unauthorized);
        }

        // Issue #1137: canonical lifecycle status must be Active.
        if !provider_status::can_submit(env, &provider) {
            return Err(AdminError::Unauthorized);
        }

        // Issue #1138: ledger-window quotas (read-only check, no writes yet).
        // Issue #1422: also enforces per-category ceilings.
        submission_quota::check(env, &provider, &category)?;

        // Verify provider account still exists on Stellar
        if !Self::check_provider_exists(env, &provider) {
            return Err(AdminError::Unauthorized);
        }

        let provider_stake_tier = providers::get_provider_profile(env, &provider)
            .map(|profile| profile.stake_tier)
            .unwrap_or_else(|| {
                let stakes = Self::get_provider_stakes_map(env);
                let amount = stakes
                    .get(provider.clone())
                    .map(|info| info.amount)
                    .unwrap_or(0);
                if amount >= providers::GOLD_TIER_STAKE {
                    3
                } else if amount >= providers::GOLD_TIER_STAKE / 2 {
                    2
                } else if amount >= providers::GOLD_TIER_STAKE / 10 {
                    1
                } else {
                    0
                }
            });

        validation::validate_provider_signal_limit(
            env,
            &Self::get_signals_map(env),
            &provider,
            provider_stake_tier,
        )?;

        // Submission cooldown check (issue #661)
        {
            let cooldown: u64 = env
                .storage()
                .instance()
                .get(&StorageKey::SubmissionCooldown)
                .unwrap_or(0u64);
            if cooldown > 0 {
                let last_signal_time: u64 = env
                    .storage()
                    .persistent()
                    .get(&StorageKey::ProviderLastSignal(provider.clone()))
                    .unwrap_or(0u64);
                if last_signal_time > 0 && env.ledger().timestamp() < last_signal_time + cooldown {
                    return Err(AdminError::CooldownNotElapsed);
                }
            }
        }

        // Per-provider daily signal creation rate limit (issue #778)
        {
            let daily_limit: u32 = env
                .storage()
                .instance()
                .get(&StorageKey::DailySignalLimit)
                .unwrap_or(0u32);
            if daily_limit > 0 {
                let day_bucket = env.ledger().timestamp() / 86_400;
                let count_key = StorageKey::ProviderDailySignalCount(provider.clone(), day_bucket);
                let daily_count: u32 = env.storage().persistent().get(&count_key).unwrap_or(0u32);
                if daily_count >= daily_limit {
                    return Err(AdminError::SignalLimitExceeded);
                }
            }
        }

        // Issue #1672: minimum reputation score gate for signal registration.
        {
            let min_score: u32 = env
                .storage()
                .instance()
                .get(&StorageKey::MinReputationScore)
                .unwrap_or(0u32);
            if min_score > 0 {
                let score: u32 = env
                    .storage()
                    .instance()
                    .get(&StorageKey::ProviderReputationScore(provider.clone()))
                    .unwrap_or(50);
                if score < min_score {
                    return Err(AdminError::ReputationBelowMinimum);
                }
            }
        }

        // Rate limit: signal submission
        let trust = reputation::get_trust_score(env, &provider)
            .map(|d| d.score)
            .unwrap_or(0);
        rl::check_rate_limit(env, &provider, RLAction::SignalSubmission, trust)
            .map_err(|_| AdminError::RateLimitExceeded)?;
        rl::record_action(env, &provider, RLAction::SignalSubmission);

        Self::validate_asset_pair(env, &asset_pair)?;

        // Validate and deduplicate tags
        categories::validate_tags(&tags)?;
        let unique_tags = categories::deduplicate_tags(env, tags);

        let now = env.ledger().timestamp();

        if expiry <= now {
            panic!("expiry must be in the future");
        }

        if expiry > now + MAX_EXPIRY_SECONDS {
            panic!("expiry exceeds max 30 days");
        }

        let id = Self::next_signal_id(env);
        let rationale_hash = rationale.clone();

        let signal = Signal {
            id,
            provider: provider.clone(),
            asset_pair,
            action,
            price,
            rationale,
            timestamp: now,
            submitted_at: now,
            expiry,
            status: SignalStatus::Active,
            executions: 0,
            successful_executions: 0,
            total_volume: 0,
            total_roi: 0,
            // Categorization fields
            category: category.clone(),
            tags: unique_tags.clone(),
            risk_level,
            is_collaborative: false,
            rationale_hash,
            confidence: 50,
            adoption_count: 0,
            ai_validation_score: None,
            avg_copier_roi_bps: 0,
            copier_closed_count: 0,
            warning_emitted: false,
            benchmark_return_bps: None,
            alpha_bps: None,
        };

        // Auto-enter signal into active contests (before moving signal)
        let _ = contests::auto_enter_signal(env, &signal);

        // Store signal
        let mut signals = Self::get_signals_map(env);
        signals.set(id, signal);
        Self::save_signals_map(env, &signals);
        validation::increment_provider_active_count(env, &provider);

        // Update tag popularity
        categories::increment_tag_popularity(env, &unique_tags);

        // Add to per-category index for efficient filtering (Issue #171)
        let mut cat_map = Self::get_category_index_map(env);
        let mut cat_list = cat_map.get(category.clone()).unwrap_or(Vec::new(env));
        cat_list.push_back(id);
        cat_map.set(category, cat_list);
        Self::save_category_index_map(env, &cat_map);

        // Initialize provider stats on first submission
        let mut stats = Self::get_provider_stats_map(env);
        if !stats.contains_key(provider.clone()) {
            stats.set(provider.clone(), ProviderPerformance::default());
            Self::save_provider_stats_map(env, &stats);

            // Record first signal time for trust score calculation
            reputation::record_first_signal(env, &provider);
        }

        // Record submission timestamp for cooldown tracking (issue #661)
        env.storage()
            .persistent()
            .set(&StorageKey::ProviderLastSignal(provider.clone()), &now);

        // Increment per-provider daily signal count (issue #778)
        {
            let day_bucket = now / 86_400;
            let count_key = StorageKey::ProviderDailySignalCount(provider.clone(), day_bucket);
            let current: u32 = env.storage().persistent().get(&count_key).unwrap_or(0u32);
            env.storage()
                .persistent()
                .set(&count_key, &current.saturating_add(1));
        }

        // Issue #1138 / #1422: consume quota (global + category) only once the submission fully succeeded.
        submission_quota::consume(env, &provider, &category);

        Ok(id)
    }

    pub fn get_signal(env: Env, signal_id: u64) -> Option<Signal> {
        let mut signals = Self::get_signals_map(&env);
        let mut signal = signals.get(signal_id)?;

        // If signal is still active, check whether the provider account still exists.
        // If the provider has merged/deleted their account, orphan the signal in-place.
        if signal.status == SignalStatus::Active
            && !Self::check_provider_exists(&env, &signal.provider)
        {
            Self::orphan_signal(&env, &mut signals, signal_id);
            return signals.get(signal_id);
        }

        // Check for expiry warning (Issue #417)
        let now = env.ledger().timestamp();
        if signal.status == SignalStatus::Active && crate::expiry::is_expired(&env, &signal) {
            crate::expiry::check_and_update_expiry(&env, &mut signal);
            signals.set(signal_id, signal.clone());
            Self::save_signals_map(&env, &signals);
            validation::decrement_provider_active_count(&env, &signal.provider);
        }

        let time_to_expiry = signal.expiry.saturating_sub(now);
        if time_to_expiry <= WARNING_WINDOW_LEDGERS && !signal.warning_emitted {
            events::emit_signal_expiry_warning(
                &env,
                signal_id,
                signal.provider.clone(),
                signal.expiry,
                time_to_expiry,
            );
            signal.warning_emitted = true;
            signals.set(signal_id, signal.clone());
            Self::save_signals_map(&env, &signals);
        }

        Some(signal)
    }

    pub fn save_signal_template(
        env: Env,
        provider: Address,
        template: SignalTemplatePreset,
    ) -> Result<u32, AdminError> {
        provider.require_auth();
        Self::validate_asset_pair(&env, &template.asset_pair)?;

        let mut templates_map = Self::get_signal_templates_map(&env);
        let template_id =
            template_presets::save_signal_template(&env, &mut templates_map, provider, template)
                .map_err(|_| AdminError::InvalidParameter)?;
        Self::save_signal_templates_map(&env, &templates_map);

        Ok(template_id)
    }

    pub fn submit_signal_from_template(
        env: Env,
        provider: Address,
        template_id: u32,
        overrides: SignalTemplateOverrides,
    ) -> Result<u64, AdminError> {
        let templates_map = Self::get_signal_templates_map(&env);
        let template =
            template_presets::get_signal_template(&templates_map, provider.clone(), template_id)
                .map_err(|_| AdminError::InvalidParameter)?;
        let (asset_pair, action, expiry_hours, price, rationale) =
            template_presets::merge_template(template, overrides);
        let expiry = env.ledger().timestamp() + expiry_hours * 60 * 60;
        let tags = Vec::new(&env);

        Self::create_signal(
            env,
            provider,
            asset_pair,
            action,
            price,
            rationale,
            expiry,
            SignalCategory::SWING,
            tags,
            RiskLevel::Medium,
        )
    }

    /* =========================
       PERFORMANCE TRACKING FUNCTIONS
    ========================== */
    /// Get the composite quality score for a signal (0-100).
    ///
    /// Combines success rate, adoption count, stake tier, and AI validation score
    /// into a single quality metric. If AI score is absent, its weight is redistributed
    /// to the success rate component.
    ///
    /// # Parameters
    /// - `env`: Soroban environment
    /// - `signal_id`: ID of the signal to score
    ///
    /// # Returns
    /// Quality score from 0 to 100, or None if signal not found
    pub fn get_signal_quality_score(env: Env, signal_id: u64) -> Option<u32> {
        scoring::get_signal_quality_score(&env, signal_id)
    }

    /// Return the signal if `viewer` is allowed to see it. Non-[`SignalCategory::PREMIUM`]
    /// signals are visible to any viewer. PREMIUM signals require an active on-chain
    /// subscription (via UserPortfolio [`check_subscription`]) unless the viewer is the
    /// signal provider.
    ///
    /// # Reentrancy risk assessment (Issue #781)
    /// Calls out to `UserPortfolio::check_subscription`
    /// ([`Self::invoke_check_subscription`]) for PREMIUM signals. This is a
    /// **read-only query path**: it never authorizes a fund movement or
    /// mutates business-logic state, so it cannot be used to double-spend or
    /// corrupt state via reentrancy regardless of what the callee does. The
    /// one write on this path — `emit_session_started_once`'s per-session
    /// dedup flag — is explicitly documented as "No business-logic state is
    /// changed" (see `shared::events`) and only suppresses a duplicate
    /// analytics event; it carries no reentrancy risk. No guard needed.
    pub fn get_signal_for_viewer(env: Env, signal_id: u64, viewer: Address) -> Option<Signal> {
        let signals = Self::get_signals_map(&env);
        let signal = signals.get(signal_id)?;

        // Analytics: emit session + signal-viewed events (no state changes)
        shared::events::emit_session_started_once(&env, &viewer);
        shared::events::emit_signal_viewed(
            &env,
            shared::events::EvtSignalViewed {
                schema_version: shared::events::SCHEMA_VERSION,
                user: viewer.clone(),
                signal_id,
                timestamp: env.ledger().timestamp(),
            },
        );
        if signal.category != SignalCategory::PREMIUM {
            return Some(signal);
        }
        if viewer == signal.provider {
            return Some(signal);
        }
        let portfolio: Address = env.storage().instance().get(&StorageKey::UserPortfolio)?;
        let allowed = Self::invoke_check_subscription(&env, &portfolio, &viewer, &signal.provider);
        if allowed {
            Some(signal)
        } else {
            None
        }
    }

    fn invoke_check_subscription(
        env: &Env,
        portfolio: &Address,
        user: &Address,
        provider: &Address,
    ) -> bool {
        let sym = Symbol::new(env, "check_subscription");
        let mut args = Vec::<Val>::new(env);
        args.push_back(user.clone().into_val(env));
        args.push_back(provider.clone().into_val(env));
        env.invoke_contract::<bool>(portfolio, &sym, args)
    }

    /// Edit price, rationale hash, or confidence within 60s of `submitted_at` (Issue #168).
    pub fn update_signal(
        env: Env,
        provider: Address,
        signal_id: u64,
        edit: SignalEditInput,
    ) -> Result<(), SignalEditError> {
        provider.require_auth();
        admin::require_not_paused(&env, String::from_str(&env, CAT_SIGNALS))
            .map_err(|_| SignalEditError::TradingPaused)?;

        let mut signals = Self::get_signals_map(&env);
        let mut signal = signals
            .get(signal_id)
            .ok_or(SignalEditError::SignalNotFound)?;
        if signal.provider != provider {
            return Err(SignalEditError::NotSignalOwner);
        }
        if signal.adoption_count > 0 {
            return Err(SignalEditError::SignalAlreadyCopied);
        }
        let now = env.ledger().timestamp();
        if now.saturating_sub(signal.submitted_at) > 60 {
            return Err(SignalEditError::EditWindowClosed);
        }
        if edit.set_price {
            if edit.price <= 0 {
                return Err(SignalEditError::FieldNotEditable);
            }
            signal.price = edit.price;
        }
        if edit.set_rationale_hash {
            let blen = edit.rationale_hash.len();
            if blen == 0 || blen > 128 {
                return Err(SignalEditError::FieldNotEditable);
            }
            signal.rationale_hash = edit.rationale_hash;
        }
        if edit.set_confidence {
            if edit.confidence > 100 {
                return Err(SignalEditError::InvalidConfidence);
            }
            signal.confidence = edit.confidence;
        }
        signals.set(signal_id, signal.clone());
        Self::save_signals_map(&env, &signals);
        events::emit_signal_edited(
            &env,
            signal_id,
            provider.clone(),
            signal.price,
            signal.rationale_hash.clone(),
            signal.confidence,
        );
        Ok(())
    }

    /// Edit signal with an append-only audit trail (Issue #686).
    /// Stores a snapshot of the current signal state before applying changes,
    /// creating a versioned history that can be retrieved via get_signal_version_history.
    /// Only the original provider may edit, and only before any follower has
    /// copy-traded the signal.
    pub fn edit_signal_audit(
        env: Env,
        provider: Address,
        signal_id: u64,
        new_price: Option<i128>,
        new_rationale: Option<soroban_sdk::String>,
        new_expiry: Option<u64>,
    ) -> Result<u32, SignalEditError> {
        provider.require_auth();
        admin::require_not_paused(&env, String::from_str(&env, CAT_SIGNALS))
            .map_err(|_| SignalEditError::TradingPaused)?;

        let mut signals = Self::get_signals_map(&env);
        let mut signal = signals
            .get(signal_id)
            .ok_or(SignalEditError::SignalNotFound)?;

        let new_version = versioning::edit_signal_with_audit(
            &env,
            signal_id,
            &provider,
            new_price,
            new_rationale,
            new_expiry,
            &mut signal,
        )?;

        signals.set(signal_id, signal.clone());
        Self::save_signals_map(&env, &signals);
        Ok(new_version)
    }

    /// Retrieve the full version history for a signal (audit trail, Issue #686).
    /// Returns all stored versions in chronological order.
    pub fn get_signal_version_history(env: Env, signal_id: u64) -> Vec<versioning::SignalVersion> {
        versioning::get_signal_history(&env, signal_id)
    }

    /// Record closed-signal outcome and update provider reputation (Issue #170).
    pub fn record_signal_outcome(
        env: Env,
        caller: Address,
        signal_id: u64,
        outcome: SignalOutcome,
        total_fee: i128,
        total_roi: i128,
    ) -> Result<(), SignalOutcomeError> {
        caller.require_auth();
        let executor: Address = env
            .storage()
            .instance()
            .get(&StorageKey::TradeExecutor)
            .ok_or(SignalOutcomeError::Unauthorized)?;
        if caller != executor {
            return Err(SignalOutcomeError::Unauthorized);
        }

        let mut recorded: Map<u64, bool> = env
            .storage()
            .instance()
            .get(&StorageKey::RecordedSignalOutcomes)
            .unwrap_or_else(|| Map::new(&env));
        if recorded.get(signal_id).unwrap_or(false) {
            return Err(SignalOutcomeError::OutcomeAlreadyRecorded);
        }

        let signals = Self::get_signals_map(&env);
        let signal = signals
            .get(signal_id)
            .ok_or(SignalOutcomeError::SignalNotFound)?;
        if signal.status == SignalStatus::Active {
            return Err(SignalOutcomeError::SignalNotClosed);
        }
        if collaboration::is_collaborative_signal(&env, signal_id) {
            let authors = collaboration::get_collaborative_signal(&env, signal_id)
                .ok_or(SignalOutcomeError::SignalNotFound)?;

            let distributions = collaboration::distribute_collaborative_rewards(
                &env, &authors, total_fee, total_roi,
            );

            // Emit event
            let mut event_data = Vec::new(&env);
            for (addr, fee, roi) in distributions.iter() {
                event_data.push_back((addr.clone(), fee, roi));
            }
            env.events()
                .publish(("CollaborativeRewardDistributed", signal_id), event_data);

            // Credit pending rewards for each author
            for (addr, fee_share, roi_share) in distributions.iter() {
                if fee_share > 0 || roi_share > 0 {
                    Self::add_pending_rewards(&env, &addr, fee_share, roi_share);
                }
            }
        } else {
            // Single-author: credit all to the signal provider
            Self::add_pending_rewards(&env, &signal.provider, total_fee, total_roi);
        }

        let provider = signal.provider.clone();
        let rep_key = StorageKey::ProviderReputationScore(provider.clone());
        let old_score: u32 = env.storage().instance().get(&rep_key).unwrap_or(50);
        let new_score = reputation::next_reputation_score(old_score, &outcome);
        env.storage().instance().set(&rep_key, &new_score);

        recorded.set(signal_id, true);
        env.storage()
            .instance()
            .set(&StorageKey::RecordedSignalOutcomes, &recorded);

        events::emit_reputation_updated(&env, provider.clone(), old_score, new_score);
        Ok(())
    }

    pub fn get_provider_reputation_score(env: Env, provider: Address) -> u32 {
        let rep_key = StorageKey::ProviderReputationScore(provider);
        env.storage().instance().get(&rep_key).unwrap_or(50)
    }

    // ── Minimum signal lifetime (issue #687) ────────────────────────────────────

    /// Admin: set the minimum number of seconds a signal must remain active
    /// before the provider may cancel it. Set to 0 to disable the minimum.
    pub fn set_min_signal_lifetime(
        env: Env,
        caller: Address,
        min_lifetime_secs: u64,
    ) -> Result<(), AdminError> {
        admin::require_config_admin(&env, &caller)?;
        caller.require_auth();
        env.storage()
            .instance()
            .set(&StorageKey::MinSignalLifetime, &min_lifetime_secs);
        Ok(())
    }

    /// Returns the configured minimum signal lifetime in seconds (0 if not set).
    pub fn get_min_signal_lifetime(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&StorageKey::MinSignalLifetime)
            .unwrap_or(0)
    }

    /// Provider-initiated cancellation of an active signal.
    ///
    /// Fails with [`SignalCancelError::LifetimeNotElapsed`] if the signal has not
    /// yet been active for the admin-configured minimum lifetime. Natural expiry
    /// is not affected — signals that pass their `expiry` timestamp are handled
    /// separately by the expiry cleanup path and this restriction does not apply.
    pub fn cancel_signal(
        env: Env,
        provider: Address,
        signal_id: u64,
    ) -> Result<(), SignalCancelError> {
        provider.require_auth();

        let mut signals = Self::get_signals_map(&env);
        let mut signal = signals.get(signal_id).ok_or(SignalCancelError::NotFound)?;

        if signal.provider != provider {
            return Err(SignalCancelError::NotOwner);
        }

        if signal.status != SignalStatus::Active {
            return Err(SignalCancelError::NotActive);
        }

        let min_lifetime: u64 = env
            .storage()
            .instance()
            .get(&StorageKey::MinSignalLifetime)
            .unwrap_or(0);

        let now = env.ledger().timestamp();
        let elapsed = now.saturating_sub(signal.submitted_at);

        if elapsed < min_lifetime {
            return Err(SignalCancelError::LifetimeNotElapsed);
        }

        signal.status = SignalStatus::Cancelled;
        signals.set(signal_id, signal);
        Self::save_signals_map(&env, &signals);

        validation::decrement_provider_active_count(&env, &provider);
        events::emit_signal_cancelled(&env, signal_id, provider);

        Ok(())
    }

    /// Provider appeals an open community-voting dispute against them (Issue #539).
    /// Only the disputed provider may submit the appeal, and only once per dispute.
    /// `evidence_digest` must be non-zero; `evidence_deadline` must fall within
    /// (now, now + APPEAL_WINDOW_SECS].
    pub fn submit_dispute_appeal(
        env: Env,
        provider: Address,
        evidence_digest: BytesN<32>,
        evidence_deadline: u64,
    ) -> Result<(), DisputeError> {
        submit_appeal(&env, provider, evidence_digest, evidence_deadline)
    }

    /// Admin decides a pending dispute appeal (admin only). Approving resolves the
    /// dispute in the provider's favor; rejecting leaves the dispute open for the
    /// admin to resolve separately via `resolve_provider_dispute`.
    pub fn resolve_dispute_appeal(
        env: Env,
        admin: Address,
        provider: Address,
        approve: bool,
    ) -> Result<(), DisputeError> {
        admin::require_admin(&env, &admin).map_err(|_| DisputeError::Unauthorized)?;
        admin.require_auth();
        resolve_appeal(&env, provider, approve, admin)
    }

    /// Auto-rejects a dispute appeal that has sat pending for more than the appeal
    /// window without an admin decision (Issue #539). Callable by anyone — it only
    /// enforces a deterministic timeout, so it can't be misused to change an outcome.
    pub fn process_dispute_appeal_timeout(env: Env, provider: Address) -> Result<(), DisputeError> {
        process_appeal_timeout(&env, provider)
    }

    /// Admin resolves a community-voting dispute directly (admin only). If `restore`
    /// is true, the provider's reputation score is unfrozen and one recovery step is
    /// applied immediately.
    pub fn resolve_provider_dispute(
        env: Env,
        admin: Address,
        provider: Address,
        restore: bool,
    ) -> Result<(), DisputeError> {
        admin::require_admin(&env, &admin).map_err(|_| DisputeError::Unauthorized)?;
        admin.require_auth();
        resolve_dispute(&env, provider, restore, admin)
    }

    /// Get the current community-voting dispute record for a provider, if any.
    pub fn get_provider_dispute(env: Env, provider: Address) -> Option<DisputeRecord> {
        get_dispute(&env, &provider)
    }

    pub fn get_provider_stats(env: Env, provider: Address) -> Option<ProviderPerformance> {
        let stats = Self::get_provider_stats_map(&env);
        stats.get(provider)
    }

    pub fn get_provider_monthly_report(
        env: Env,
        provider: Address,
        month: u32,
        year: u32,
    ) -> types::ProviderMonthlyReport {
        let signals = Self::get_signals_map(&env);
        reports::get_provider_monthly_report(&env, &signals, &provider, month, year)
    }

    pub fn create_template(
        env: Env,
        provider: Address,
        name: String,
        asset_pair: Option<String>,
        rationale_template: String,
    ) -> Result<u64, TemplateError> {
        provider.require_auth();

        if name.len() == 0 || rationale_template.len() == 0 {
            return Err(TemplateError::InvalidTemplate);
        }

        if let Some(ref pair) = asset_pair {
            Self::validate_asset_pair(&env, pair).map_err(|_| TemplateError::InvalidTemplate)?;
        }

        let template_id = templates::get_next_template_id(&env);

        let template = SignalTemplate {
            id: template_id,
            provider: provider.clone(),
            name,
            asset_pair,
            action: None,
            rationale_template,
            default_expiry_hours: DEFAULT_TEMPLATE_EXPIRY_HOURS,
            is_public: false,
            use_count: 0,
        };

        templates::store_template(&env, template_id, &template);
        Ok(template_id)
    }

    pub fn set_template_public(
        env: Env,
        provider: Address,
        template_id: u64,
        is_public: bool,
    ) -> Result<(), TemplateError> {
        provider.require_auth();
        templates::set_template_visibility(&env, &provider, template_id, is_public)
    }

    pub fn get_template(env: Env, template_id: u64) -> Option<SignalTemplate> {
        templates::get_template(&env, template_id)
    }

    pub fn submit_from_template(
        env: Env,
        submitter: Address,
        template_id: u64,
        variables: Map<String, String>,
    ) -> Result<u64, TemplateError> {
        submitter.require_auth();

        let template =
            templates::get_template(&env, template_id).ok_or(TemplateError::TemplateNotFound)?;
        if !template.is_public && template.provider != submitter {
            return Err(TemplateError::PrivateTemplate);
        }

        let asset_pair = match template.asset_pair {
            Some(pair) => pair,
            None => templates::get_variable(&variables, "asset_pair")?
                .ok_or(TemplateError::MissingVariable)?,
        };
        Self::validate_asset_pair(&env, &asset_pair).map_err(|_| TemplateError::InvalidTemplate)?;

        let action = match template.action {
            Some(template_action) => templates::parse_action(&template_action)?,
            None => {
                let action_text = templates::get_variable(&variables, "action")?
                    .ok_or(TemplateError::MissingVariable)?;
                templates::parse_action(&action_text)?
            }
        };

        let price_text =
            templates::get_variable(&variables, "price")?.ok_or(TemplateError::MissingVariable)?;
        let price = templates::parse_price(&price_text)?;

        let rationale =
            templates::replace_variables(&env, &template.rationale_template, &variables)?;

        let expiry = env
            .ledger()
            .timestamp()
            .checked_add((template.default_expiry_hours as u64) * 60 * 60)
            .ok_or(TemplateError::InvalidExpiry)?;
        if expiry > env.ledger().timestamp() + MAX_EXPIRY_SECONDS {
            return Err(TemplateError::InvalidExpiry);
        }

        // Default category, tags, and risk_level for templates
        let category = SignalCategory::SWING;
        let tags = Vec::new(&env);
        let risk_level = RiskLevel::Medium;

        let signal_id = Self::create_signal_internal(
            &env, submitter, asset_pair, action, price, rationale, expiry, category, tags,
            risk_level,
        )
        .map_err(|_| TemplateError::InvalidTemplate)?;

        templates::increment_template_use_count(&env, template_id)?;
        Ok(signal_id)
    }

    /* =========================
       PERFORMANCE TRACKING FUNCTIONS
    ========================== */

    /// Record a trade execution for a signal and update performance stats
    pub fn record_trade_execution(
        env: Env,
        executor: Address,
        signal_id: u64,
        entry_price: i128,
        exit_price: i128,
        volume: i128,
    ) -> Result<(), errors::PerformanceError> {
        // Check if trading is paused
        if admin::is_category_paused(&env, String::from_str(&env, CAT_TRADING)) {
            return Err(errors::PerformanceError::TradingPaused);
        }

        // Require executor authorization
        executor.require_auth();

        // Rate limit: trade execution
        let trust = reputation::get_trust_score(&env, &executor)
            .map(|d| d.score)
            .unwrap_or(0);
        rl::check_rate_limit(&env, &executor, RLAction::TradeExecution, trust)
            .map_err(|_| errors::PerformanceError::TradingPaused)?; // reuse closest error variant
        rl::record_action(&env, &executor, RLAction::TradeExecution);

        // Validate inputs
        if entry_price <= 0 || exit_price <= 0 {
            return Err(errors::PerformanceError::InvalidPrice);
        }
        if volume <= 0 {
            return Err(errors::PerformanceError::InvalidVolume);
        }

        // Oracle price sanity: prices must not exceed 10^18.
        // Prevents overflow in `calculate_roi` which multiplies price_diff by
        // BASIS_POINTS_DENOMINATOR (10 000). Mirrors MAX_ORACLE_PRICE in
        // stellar_swipe_common::oracle so settlement rejects the same values
        // that the oracle layer would reject at ingestion time.
        const MAX_SETTLEMENT_PRICE: i128 = 1_000_000_000_000_000_000;
        if entry_price > MAX_SETTLEMENT_PRICE || exit_price > MAX_SETTLEMENT_PRICE {
            return Err(errors::PerformanceError::OraclePriceOutOfBounds);
        }

        // Load signal
        let mut signals = Self::get_signals_map(&env);
        let mut signal = signals
            .get(signal_id)
            .ok_or(errors::PerformanceError::SignalNotFound)?;

        // Calculate ROI
        let roi = performance::calculate_roi(entry_price, exit_price, &signal.action);

        // Create trade execution record
        let trade = TradeExecution {
            signal_id,
            executor: executor.clone(),
            entry_price,
            exit_price,
            volume,
            roi,
            timestamp: env.ledger().timestamp(),
        };

        // Store old status for comparison
        let old_status = signal.status.clone();

        // Update signal stats (general perf) and copier ROI (Issue #367)
        performance::update_signal_stats(&mut signal, &trade);
        performance::update_copier_roi_stats(
            &mut signal,
            roi.clamp(i32::MIN as i128, i32::MAX as i128) as i32,
        );

        // Evaluate new status
        let now = env.ledger().timestamp();
        let new_status = performance::evaluate_signal_status(&signal, now);
        signal.status = new_status.clone();

        // Save updated signal
        signals.set(signal_id, signal.clone());
        Self::save_signals_map(&env, &signals);

        if old_status == SignalStatus::Active && new_status != SignalStatus::Active {
            validation::decrement_provider_active_count(&env, &signal.provider);
        }

        let provider_for_contest = signal.provider.clone();

        // Emit trade executed event
        events::emit_trade_executed(&env, signal_id, executor.clone(), roi, volume);

        // Analytics: session + trade executed
        shared::events::emit_session_started_once(&env, &executor);
        shared::events::emit_analytics_trade_executed(
            &env,
            shared::events::EvtTradeExecuted {
                schema_version: shared::events::SCHEMA_VERSION,
                user: executor.clone(),
                signal_id,
                timestamp: env.ledger().timestamp(),
            },
        );

        // Check if status changed and update provider stats
        if performance::should_update_provider_stats(&old_status, &new_status) {
            let mut provider_stats_map = Self::get_provider_stats_map(&env);
            let mut provider_stats = provider_stats_map
                .get(signal.provider.clone())
                .unwrap_or_default();

            let signal_avg_roi = performance::get_signal_average_roi(&signal);

            performance::update_provider_performance(
                &mut provider_stats,
                &old_status,
                &new_status,
                signal_avg_roi,
                signal.total_volume,
            );

            provider_stats_map.set(signal.provider.clone(), provider_stats.clone());
            Self::save_provider_stats_map(&env, &provider_stats_map);

            // Update leaderboard index (O(INDEX_CAPACITY) in-memory, O(1) query after)
            update_leaderboard_index(&env, signal.provider.clone(), &provider_stats);

            // Update trust score when performance changes
            Self::update_provider_trust_score(env.clone(), signal.provider.clone());

            // Emit status change event
            events::emit_signal_status_changed(
                &env,
                signal_id,
                signal.provider.clone(),
                old_status as u32,
                new_status as u32,
            );

            // Emit provider stats updated event
            events::emit_provider_stats_updated(
                &env,
                signal.provider,
                provider_stats.success_rate,
                provider_stats.avg_return,
                provider_stats.total_volume,
            );
        }

        contests::apply_trade_to_contest_entries(
            &env,
            signal_id,
            &provider_for_contest,
            roi,
            volume,
        );

        Ok(())
    }

    /// Get signal performance metrics
    pub fn get_signal_performance(env: Env, signal_id: u64) -> Option<SignalPerformanceView> {
        let signals = Self::get_signals_map(&env);
        let signal = signals.get(signal_id)?;

        let average_roi = performance::get_signal_average_roi(&signal);

        Some(SignalPerformanceView {
            signal_id: signal.id,
            executions: signal.executions,
            total_volume: signal.total_volume,
            average_roi,
            status: signal.status,
        })
    }

    /// Get provider performance stats (alias for get_provider_stats)
    pub fn get_provider_performance(env: Env, provider: Address) -> Option<ProviderPerformance> {
        Self::get_provider_stats(env, provider)
    }

    /// Record provider stake amount for verification checks.
    pub fn set_provider_stake(env: Env, provider: Address, amount: i128) -> Result<(), AdminError> {
        provider.require_auth();
        if amount < 0 {
            return Err(AdminError::InvalidParameter);
        }

        let mut stakes = Self::get_provider_stakes_map(&env);
        let mut info = stakes.get(provider.clone()).unwrap_or(stake::StakeInfo {
            amount: 0,
            last_signal_time: 0,
            locked_until: 0,
        });
        info.amount = amount;
        stakes.set(provider, info);
        Self::save_provider_stakes_map(&env, &stakes);
        Ok(())
    }

    /// Read-only: the total staked amount for `provider`, or `0` when not staked.
    pub fn get_stake(env: Env, provider: Address) -> i128 {
        stake::get_stake_info(&env, &provider)
            .map(|info| info.amount)
            .unwrap_or(0)
    }

    // ═══════════════════════════════════════════════════════════════
    // Issue #424: Provider Ban Mechanism
    // ═══════════════════════════════════════════════════════════════

    /// Ban a provider, cancelling all active signals and slashing full stake.
    /// Admin only. Emits `ProviderBanned` event.
    ///
    /// # Reentrancy risk assessment (Issue #781)
    /// This entrypoint makes a cross-contract call into the admin-supplied
    /// `stake_vault` (see [`providers::slash_stake`]), which — unlike a
    /// hardcoded protocol contract — cannot be assumed non-malicious. It is
    /// therefore hardened two ways:
    /// - **Checks-effects-interactions**: the ban reason and every cancelled
    ///   signal ([`providers::apply_ban`]) are persisted *before* the
    ///   `stake_vault` call, so a reentrant call during that call sees the
    ///   fully-banned state, never an intermediate one.
    /// - **Reentrancy guard**: the whole body runs under
    ///   [`reentrancy::guarded`], so any reentrant call back into another
    ///   guarded `signal_registry` entrypoint (including `ban_provider`
    ///   itself) is rejected with [`AdminError::ReentrancyDetected`].
    ///
    /// # Arguments
    /// * `caller` - Must be the current admin.
    /// * `provider` - Provider address to ban.
    /// * `reason_hash` - On-chain evidence hash (e.g. IPFS CID of dispute docs).
    /// * `stake_vault` - Address of the StakeVault contract for slashing.
    pub fn ban_provider(
        env: Env,
        caller: Address,
        provider: Address,
        reason_hash: String,
        stake_vault: Address,
    ) -> Result<(), AdminError> {
        admin::require_emergency_admin(&env, &caller)?;
        caller.require_auth();

        let (signals_cancelled, stake_slashed) = reentrancy::guarded(&env, || {
            // Effects: persist the ban and cancel signals before the external call.
            let mut signals = Self::get_signals_map(&env);
            let signals_cancelled =
                providers::apply_ban(&env, &mut signals, &provider, &reason_hash);
            Self::save_signals_map(&env, &signals);

            // Interaction: cross-contract call to StakeVault to slash the stake.
            let stake_slashed = providers::slash_stake(&env, &provider, &stake_vault);

            Ok((signals_cancelled, stake_slashed))
        })?;

        providers::emit_provider_banned(
            &env,
            &provider,
            &reason_hash,
            signals_cancelled,
            stake_slashed,
        );

        Ok(())
    }

    /// Check if a provider is banned
    pub fn is_provider_banned(env: Env, provider: Address) -> bool {
        providers::is_provider_banned(&env, &provider)
    }

    /// Get the ban reason hash for a provider (None if not banned)
    pub fn get_ban_reason(env: Env, provider: Address) -> Option<String> {
        providers::get_ban_reason(&env, &provider)
    }

    /// Check whether a provider meets automated verification criteria.
    pub fn check_verification_eligibility(env: Env, provider: Address) -> VerificationEligibility {
        let stakes = Self::get_provider_stakes_map(&env);
        let stats = Self::get_provider_stats_map(&env);
        let stake = stakes
            .get(provider.clone())
            .map(|info| info.amount)
            .unwrap_or(0);
        let performance = stats.get(provider.clone()).unwrap_or_default();

        providers::check_verification_eligibility(&env, provider, stake, performance)
    }

    /// Get leaderboard of top providers by metric
    ///
    /// # Arguments
    /// * `metric` - SuccessRate, Volume, or Followers (empty for MVP)
    /// * `limit` - Max providers to return (0 = default 10, max 50)
    ///
    /// # Minimum qualification
    /// - >= 5 signals with terminal status
    /// - success_rate > 0 (exclude all-failed)
    pub fn get_leaderboard(
        env: Env,
        metric: LeaderboardMetric,
        limit: u32,
    ) -> Vec<ProviderLeaderboard> {
        let stats_map = Self::get_provider_stats_map(&env);
        get_leaderboard_internal(&env, &stats_map, metric, limit)
    }

    /// Get top N providers ranked by the requested metric.
    ///
    /// Providers with fewer than 10 closed signals are excluded.
    /// Verified providers (stake >= minimum) are flagged in results.
    pub fn get_provider_leaderboard(
        env: Env,
        metric: ProviderMetric,
        limit: u32,
    ) -> Vec<ProviderLeaderboardEntry> {
        leaderboard::get_provider_leaderboard(&env, metric, limit)
    }

    /// Get top providers sorted by success rate
    pub fn get_top_providers(env: Env, limit: u32) -> Vec<(Address, ProviderPerformance)> {
        let stats_map = Self::get_provider_stats_map(&env);
        let mut providers = Vec::new(&env);

        // Collect all providers
        for key in stats_map.keys() {
            if let Some(stats) = stats_map.get(key.clone()) {
                providers.push_back((key, stats));
            }
        }

        // Sort by success rate (descending)
        // Note: Soroban Vec doesn't have built-in sort, so we implement a simple bubble sort
        let len = providers.len();
        for i in 0..len {
            for j in 0..(len - i - 1) {
                let curr = providers.get(j).unwrap();
                let next = providers.get(j + 1).unwrap();

                if curr.1.success_rate < next.1.success_rate {
                    // Swap
                    let temp = curr.clone();
                    providers.set(j, next);
                    providers.set(j + 1, temp);
                }
            }
        }

        // Return top N
        let result_len = if limit < len { limit } else { len };
        let mut result = Vec::new(&env);
        for i in 0..result_len {
            result.push_back(providers.get(i).unwrap());
        }

        result
    }

    /* =========================
       SIGNAL ADOPTION (Issue #169)
    ========================== */

    /// # Reentrancy risk assessment (Issue #781)
    /// This is an *inbound* trust boundary, not an outbound call site: the
    /// caller must equal the registered `TradeExecutor` address, checked via
    /// `caller.require_auth()` (a signature check, not a cross-contract
    /// invocation). `increment_adoption` itself makes **no cross-contract
    /// call** — nothing here can be reentered mid-execution by an external
    /// contract. No guard needed.
    pub fn increment_adoption(
        env: Env,
        caller: Address,
        signal_id: u64,
        nonce: u64,
    ) -> Result<u32, AdminError> {
        caller.require_auth();
        let executor_address: Address = env
            .storage()
            .instance()
            .get(&StorageKey::TradeExecutor)
            .ok_or(AdminError::Unauthorized)?;
        if caller != executor_address {
            return Err(AdminError::Unauthorized);
        }

        // Check nonce to prevent double-increment
        let nonce_key = (signal_id, nonce);
        let nonces: Map<(u64, u64), bool> = env
            .storage()
            .instance()
            .get(&StorageKey::AdoptionNonces)
            .unwrap_or(Map::new(&env));
        if nonces.contains_key(nonce_key.clone()) {
            return Err(AdminError::InvalidParameter); // Already incremented
        }

        let mut signals = Self::get_signals_map(&env);
        let mut signal = signals.get(signal_id).ok_or(AdminError::InvalidParameter)?;

        if signal.status != SignalStatus::Active {
            return Err(AdminError::InvalidParameter);
        }

        // Block new copies of orphaned signals (provider account deleted)
        if !Self::check_provider_exists(&env, &signal.provider) {
            Self::orphan_signal(&env, &mut signals, signal_id);
            return Err(AdminError::InvalidParameter);
        }

        signal.adoption_count = signal
            .adoption_count
            .checked_add(1)
            .ok_or(AdminError::InvalidParameter)?;
        signals.set(signal_id, signal.clone());
        Self::save_signals_map(&env, &signals);

        let provider = signal.provider.clone();
        let mut provider_stats_map = Self::get_provider_stats_map(&env);
        let mut provider_stats = provider_stats_map.get(provider.clone()).unwrap_or_default();
        provider_stats.total_copies = provider_stats
            .total_copies
            .checked_add(1)
            .ok_or(AdminError::InvalidParameter)?;
        provider_stats_map.set(provider.clone(), provider_stats.clone());
        Self::save_provider_stats_map(&env, &provider_stats_map);
        update_leaderboard_index(&env, provider, &provider_stats);

        // Save nonce
        let mut nonces = nonces;
        nonces.set(nonce_key, true);
        env.storage()
            .instance()
            .set(&StorageKey::AdoptionNonces, &nonces);

        // Analytics: signal swiped (copy-trade initiation, before execution)
        shared::events::emit_signal_swiped(
            &env,
            shared::events::EvtSignalSwiped {
                schema_version: shared::events::SCHEMA_VERSION,
                user: caller.clone(),
                signal_id,
                timestamp: env.ledger().timestamp(),
            },
        );

        // #672: record copy-trade activity for cohort retention
        cohort_retention::record_activity(&env, &signal.provider, &caller);

        // Emit event
        events::emit_signal_adopted(&env, signal_id, caller.clone(), signal.adoption_count);

        Ok(signal.adoption_count)
    }

    /* =========================
       FEE MANAGEMENT FUNCTIONS
    ========================== */

    pub fn set_platform_treasury(
        env: Env,
        caller: Address,
        treasury: Address,
    ) -> Result<(), AdminError> {
        admin::require_treasury_admin(&env, &caller)?;
        caller.require_auth();
        fees::set_platform_treasury(&env, treasury);
        Ok(())
    }

    pub fn get_platform_treasury(env: Env) -> Option<Address> {
        fees::get_platform_treasury(&env)
    }

    pub fn get_treasury_balance(env: Env, asset: Asset) -> i128 {
        fees::get_treasury_balance(&env, asset)
    }

    pub fn get_all_treasury_balances(env: Env) -> Map<Asset, i128> {
        fees::get_all_treasury_balances(&env)
    }

    pub fn calculate_fee_preview(
        _env: Env,
        trade_amount: i128,
    ) -> Result<FeeBreakdown, errors::FeeError> {
        fees::calculate_fee_breakdown(trade_amount)
    }

    /* =========================
       API: QUERY SIGNALS
    ========================== */

    /// Get all active (non-expired) signals for feed, paginated and sorted.
    /// Supports optional category_filter for efficient per-category queries via index.
    pub fn get_active_signals(
        env: Env,
        offset: u32,
        limit: u32,
        sort_by: SortOption,
        provider: Option<Address>,
        category_filter: Option<SignalCategory>,
    ) -> Vec<SignalSummary> {
        let signals_map = Self::get_signals_map(&env);
        query::get_active_signals(
            &env,
            &signals_map,
            provider,
            offset,
            limit,
            sort_by,
            category_filter,
        )
    }

    pub fn get_active_signals_personalized(
        env: Env,
        user: Address,
        offset: u32,
        limit: u32,
        sort_by: SortOption,
        category_filter: Option<SignalCategory>,
    ) -> Vec<SignalSummary> {
        let signals_map = Self::get_signals_map(&env);
        query::get_active_signals_personalized(
            &env,
            &signals_map,
            user,
            offset,
            limit,
            sort_by,
            category_filter,
        )
    }

    /// Legacy fallback if front-ends rely on Old behavior
    /// (Wait, let's keep it as another name if needed, or just let users migrate to the new `get_active_signals`)
    pub fn get_active_signals_archived(
        env: Env,
        user: Address,
        followed_only: bool,
    ) -> Vec<Signal> {
        let signals = Self::get_signals_map(&env);
        if followed_only {
            let followed = social::get_followed_providers(&env, &user);
            expiry::get_active_signals_filtered(&env, &signals, &followed)
        } else {
            expiry::get_active_signals(&env, &signals)
        }
    }

    /// Read-only, cursor-paginated history of all signals a provider has
    /// ever submitted. Newest-first with deterministic ordering; pages are
    /// bounded to at most [`query::MAX_HISTORY_PAGE_SIZE`] records so large
    /// histories do not exceed Soroban resource limits.
    ///
    /// See [`query::get_provider_signal_history`] for the full pagination
    /// semantics (cursor exclusivity, clamping, out-of-range / empty pages).
    pub fn get_provider_signal_history(
        env: Env,
        provider: Address,
        cursor: Option<u64>,
        limit: u32,
    ) -> query::ProviderSignalHistoryPage {
        let signals_map = Self::get_signals_map(&env);
        query::get_provider_signal_history(&env, &signals_map, &provider, cursor, limit)
    }

    /* =========================
       SOCIAL / FOLLOW FUNCTIONS
    ========================== */

    /// Follow a provider. Idempotent if already following.
    pub fn follow_provider(env: Env, user: Address, provider: Address) -> Result<(), AdminError> {
        // Rate limit: follow actions
        let trust = reputation::get_trust_score(&env, &user)
            .map(|d| d.score)
            .unwrap_or(0);
        rl::check_rate_limit(&env, &user, RLAction::FollowAction, trust)
            .map_err(|_| AdminError::RateLimitExceeded)?;
        rl::record_action(&env, &user, RLAction::FollowAction);

        social::follow_provider(&env, user.clone(), provider.clone())
            .map_err(|_| AdminError::CannotFollowSelf)?;

        // #672: record cohort membership on first follow
        cohort_retention::record_follow(&env, &provider, &user);

        Self::sync_provider_social_metrics(&env, &provider);
        Self::update_provider_trust_score(env, provider);

        Ok(())
    }

    /// Unfollow a provider. No error if not following.
    pub fn unfollow_provider(env: Env, user: Address, provider: Address) -> Result<(), AdminError> {
        social::unfollow_provider(&env, user, provider.clone())
            .map_err(|_| AdminError::Unauthorized)?;

        Self::sync_provider_social_metrics(&env, &provider);
        Self::update_provider_trust_score(env, provider);

        Ok(())
    }

    /// Get list of providers user follows
    pub fn get_followed_providers(env: Env, user: Address) -> Vec<Address> {
        social::get_followed_providers(&env, &user)
    }

    /// Get follower count for a provider
    pub fn get_follower_count(env: Env, provider: Address) -> u32 {
        social::get_follower_count(&env, &provider)
    }

    // ── Issue #672: Cohort retention ──────────────────────────────────────────

    /// Read-only: return cohort retention summary for a provider and week slot.
    /// `cohort_week_slot` = first_follow_timestamp / (7 * 24 * 3600).
    pub fn get_cohort_retention(
        env: Env,
        provider: Address,
        cohort_week_slot: u64,
    ) -> cohort_retention::CohortRetention {
        cohort_retention::get_cohort_retention(&env, &provider, cohort_week_slot)
    }

    fn sync_provider_social_metrics(env: &Env, provider: &Address) {
        let mut stats_map = Self::get_provider_stats_map(env);
        let mut stats = stats_map.get(provider.clone()).unwrap_or_default();
        stats.follower_count = social::get_follower_count(env, provider);
        stats_map.set(provider.clone(), stats.clone());
        Self::save_provider_stats_map(env, &stats_map);
        update_leaderboard_index(env, provider.clone(), &stats);
    }

    /// Mark expired `Active` signals as `Expired` in bounded, resumable batches
    /// (at most 100 entries examined per call; see `docs/signal_expiration.md`).
    /// Open to any caller and safe to retry.
    /// Returns (signals_processed, signals_expired)
    pub fn cleanup_expired_signals(env: Env, limit: u32) -> (u32, u32) {
        let signals = Self::get_signals_map(&env);
        let result = expiry::cleanup_expired_signals(&env, &signals, limit);
        for signal in result.expired_signals.iter() {
            validation::decrement_provider_active_count(&env, &signal.provider);
        }
        (result.signals_processed, result.signals_expired)
    }

    /// Archive (remove) signals expired for more than 30 days, in bounded,
    /// resumable batches. Open to any caller and safe to retry.
    /// Returns number of signals archived
    pub fn archive_old_signals(env: Env, limit: u32) -> u32 {
        let signals = Self::get_signals_map(&env);
        expiry::archive_old_signals(&env, &signals, limit)
    }

    /// Read-only: where `signal_id` is in the expiry lifecycle (issue #1219).
    /// `Live` is exactly the set returned by active-signal queries; see
    /// `docs/signal_expiration.md`.
    pub fn get_signal_expiry_state(env: Env, signal_id: u64) -> SignalExpiryState {
        let signals = Self::get_signals_map(&env);
        expiry::expiry_state(&env, &signals, signal_id)
    }

    /// Get count of expired signals
    pub fn get_expired_count(env: Env) -> u32 {
        let signals = Self::get_signals_map(&env);
        expiry::count_expired_signals(&signals)
    }

    /// Get count of signals pending expiry (past expiry time but not marked yet)
    pub fn get_pending_expiry_count(env: Env) -> u32 {
        let signals = Self::get_signals_map(&env);
        expiry::count_signals_pending_expiry(&env, &signals)
    }

    //  ANALYTICS FUNCTIONS

    /// Get provider analytics (requires min 10 signals)
    pub fn get_provider_analytics(
        env: Env,
        provider: Address,
    ) -> Option<analytics::ProviderAnalytics> {
        let signals = Self::get_signals_map(&env);
        analytics::calculate_provider_analytics(&env, &signals, &provider)
    }

    /// Get trending asset pairs in last N hours
    pub fn get_trending_assets(env: Env, window_hours: u64) -> Vec<(String, u32)> {
        let signals = Self::get_signals_map(&env);
        analytics::get_trending_assets(&env, &signals, window_hours)
    }

    /// Get global analytics (24h metrics)
    pub fn get_global_analytics(env: Env) -> analytics::GlobalAnalytics {
        let signals = Self::get_signals_map(&env);
        analytics::calculate_global_analytics(&env, &signals)
    }

    /// Budget-aware, resumable version of `get_global_analytics` (issue #598).
    /// Pass `cursor: None` and `accumulator: None` on the first call; if the
    /// returned `cursor` is `Some`, pass it (and the returned accumulator)
    /// back in to continue from where the previous call left off instead of
    /// risking a mid-query instruction-budget failure on large datasets.
    pub fn get_global_analytics_paginated(
        env: Env,
        cursor: Option<u64>,
        accumulator: Option<analytics::GlobalAnalyticsAccumulator>,
    ) -> analytics::PagedGlobalAnalytics {
        let signals = Self::get_signals_map(&env);
        let acc = accumulator.unwrap_or_else(analytics::GlobalAnalyticsAccumulator::new);
        analytics::calculate_global_analytics_paginated(&env, &signals, cursor, acc)
    }

    /// Get category-level performance analytics (Issue #419)
    /// Returns analytics for the given category, including avg success rate,
    /// avg ROI, total signals, total adopters, and top provider.
    /// Empty categories return zero-valued analytics (no error).
    pub fn get_category_analytics(
        env: Env,
        category: SignalCategory,
    ) -> analytics::CategoryAnalytics {
        let signals = Self::get_signals_map(&env);
        analytics::calculate_category_analytics(&env, &signals, &category)
    }

    // ── Churn-risk scoring (Issue #churn) ────────────────────────────────────

    /// Read-only: compute the churn-risk score for a provider.
    ///
    /// Combines trailing signal-frequency decline (40 %), follower-unsubscribe
    /// rate (30 %), and performance trend (30 %) into a composite 0–100 score.
    /// Emits `churn_risk_elevated` when the composite score meets or exceeds the
    /// admin-configured threshold.
    pub fn get_provider_churn_risk(env: Env, provider: Address) -> churn_risk::ChurnRiskScore {
        let signals = Self::get_signals_map(&env);
        let stats_map = Self::get_provider_stats_map(&env);
        let stats = stats_map.get(provider.clone());
        churn_risk::get_provider_churn_risk(&env, &provider, &signals, stats.as_ref())
    }

    /// Admin: set the composite-score threshold above which `churn_risk_elevated`
    /// is emitted. Valid range 0–100. Default is 67 (high-risk boundary).
    pub fn set_churn_risk_threshold(
        env: Env,
        caller: Address,
        threshold: u32,
    ) -> Result<(), AdminError> {
        admin::require_config_admin(&env, &caller)?;
        caller.require_auth();
        if threshold > 100 {
            return Err(AdminError::InvalidParameter);
        }
        churn_risk::set_churn_threshold(&env, threshold);
        Ok(())
    }

    /// Admin: get the current churn-risk threshold.
    pub fn get_churn_risk_threshold(env: Env) -> u32 {
        churn_risk::get_churn_threshold(&env)
    }

    /* =========================
       CATEGORIZATION & TAGGING FUNCTIONS
    ========================== */

    /// Add tags to an existing signal
    pub fn add_tags_to_signal(
        env: Env,
        provider: Address,
        signal_id: u64,
        tags: Vec<String>,
    ) -> Result<(), AdminError> {
        provider.require_auth();

        let mut signals = Self::get_signals_map(&env);
        let mut signal = signals.get(signal_id).ok_or(AdminError::InvalidParameter)?;

        // Verify provider owns the signal
        if signal.provider != provider {
            return Err(AdminError::Unauthorized);
        }

        // Validate new tags
        categories::validate_tags(&tags)?;

        // Check total tag count
        if signal.tags.len() + tags.len() > 10 {
            return Err(AdminError::InvalidParameter);
        }

        // Add tags (deduplicate)
        let mut combined = Vec::new(&env);
        for i in 0..signal.tags.len() {
            combined.push_back(signal.tags.get(i).unwrap());
        }
        for i in 0..tags.len() {
            combined.push_back(tags.get(i).unwrap());
        }

        signal.tags = categories::deduplicate_tags(&env, combined);
        let tag_count = signal.tags.len();
        signals.set(signal_id, signal);
        Self::save_signals_map(&env, &signals);

        // Update tag popularity
        categories::increment_tag_popularity(&env, &tags);

        // Emit event
        events::emit_tags_added(&env, signal_id, provider, tag_count);

        Ok(())
    }

    /// Get signals filtered by categories, tags, and risk levels
    pub fn get_signals_filtered(
        env: Env,
        categories: Option<Vec<SignalCategory>>,
        tags: Option<Vec<String>>,
        risk_levels: Option<Vec<RiskLevel>>,
        offset: u32,
        limit: u32,
    ) -> Vec<Signal> {
        let signals_map = Self::get_signals_map(&env);
        let mut filtered = Vec::new(&env);
        let now = env.ledger().timestamp();

        // Collect active signals
        for key in signals_map.keys() {
            if let Some(signal) = signals_map.get(key) {
                if signal.status == SignalStatus::Active && signal.expiry > now {
                    filtered.push_back(signal);
                }
            }
        }

        // Filter by categories
        if let Some(cats) = categories {
            let mut temp = Vec::new(&env);
            for i in 0..filtered.len() {
                let signal = filtered.get(i).unwrap();
                for j in 0..cats.len() {
                    if signal.category == cats.get(j).unwrap() {
                        temp.push_back(signal);
                        break;
                    }
                }
            }
            filtered = temp;
        }

        // Filter by tags (any match)
        if let Some(tags_filter) = tags {
            let mut temp = Vec::new(&env);
            for i in 0..filtered.len() {
                let signal = filtered.get(i).unwrap();
                let mut has_tag = false;
                for j in 0..tags_filter.len() {
                    let filter_tag = tags_filter.get(j).unwrap();
                    for k in 0..signal.tags.len() {
                        if signal.tags.get(k).unwrap().to_bytes() == filter_tag.to_bytes() {
                            has_tag = true;
                            break;
                        }
                    }
                    if has_tag {
                        break;
                    }
                }
                if has_tag {
                    temp.push_back(signal);
                }
            }
            filtered = temp;
        }

        // Filter by risk levels
        if let Some(risks) = risk_levels {
            let mut temp = Vec::new(&env);
            for i in 0..filtered.len() {
                let signal = filtered.get(i).unwrap();
                for j in 0..risks.len() {
                    if signal.risk_level == risks.get(j).unwrap() {
                        temp.push_back(signal);
                        break;
                    }
                }
            }
            filtered = temp;
        }

        // Paginate
        let total = filtered.len();
        let start = offset.min(total);
        let end = (offset + limit).min(total);

        let mut result = Vec::new(&env);
        for i in start..end {
            result.push_back(filtered.get(i).unwrap());
        }

        result
    }

    /// Get popular tags
    pub fn get_popular_tags(env: Env, limit: u32) -> Vec<(String, u32)> {
        categories::get_popular_tags(&env, limit)
    }

    /// Auto-suggest tags based on signal rationale
    pub fn suggest_tags(env: Env, rationale: String) -> Vec<String> {
        categories::auto_suggest_tags(&env, &rationale)
    }

    /// Return active, non-expired signals for `category` with pagination.
    ///
    /// Uses the pre-built per-category index (`ActiveSignalsByCategory`) so
    /// callers do not have to scan the entire signals map.  Only signals whose
    /// `status == Active` and `expiry > now` are included in the result.
    ///
    /// `offset` is the number of qualifying signals to skip; `limit` caps how
    /// many are returned (clamped to 50 to bound response size).
    pub fn list_signals_by_category(
        env: Env,
        category: SignalCategory,
        offset: u32,
        limit: u32,
    ) -> Vec<Signal> {
        let limit = limit.min(50);
        let cat_map = Self::get_category_index_map(&env);
        let ids: Vec<u64> = cat_map.get(category).unwrap_or(Vec::new(&env));
        let signals_map = Self::get_signals_map(&env);
        let now = env.ledger().timestamp();

        let mut result = Vec::new(&env);
        let mut seen: u32 = 0;
        for i in 0..ids.len() {
            if result.len() >= limit {
                break;
            }
            let id = ids.get(i).unwrap();
            let Some(signal) = signals_map.get(id) else {
                continue;
            };
            if signal.status != SignalStatus::Active || signal.expiry <= now {
                continue;
            }
            if seen < offset {
                seen += 1;
                continue;
            }
            result.push_back(signal);
        }
        result
    }

    /* =======
       SIGNAL IMPORT FUNCTIONS
    ========================== */

    /// Import signals from CSV format
    pub fn import_signals_csv(
        env: Env,
        provider: Address,
        data: Bytes,
        validate_only: bool,
    ) -> ImportResultView {
        provider.require_auth();

        let result = import::import_signals_csv(&env, &provider, data, validate_only);

        ImportResultView {
            success_count: result.success_count,
            error_count: result.error_count,
            signal_ids: Vec::new(&env),
        }
    }

    /// Import signals from JSON format
    pub fn import_signals_json(
        env: Env,
        provider: Address,
        data: Bytes,
        validate_only: bool,
    ) -> ImportResultView {
        provider.require_auth();

        let result = import::import_signals_json(&env, &provider, data, validate_only);

        ImportResultView {
            success_count: result.success_count,
            error_count: result.error_count,
            signal_ids: Vec::new(&env),
        }
    }

    /// Get signal ID by external ID
    pub fn get_signal_by_external_id(
        env: Env,
        provider: Address,
        external_id: String,
    ) -> Option<u64> {
        import::get_signal_by_external_id(&env, &provider, &external_id)
    }

    /* =========================
       COLLABORATION FUNCTIONS
    ========================== */

    pub fn create_collaborative_signal(
        env: Env,
        primary_author: Address,
        co_authors: Vec<Address>,
        contribution_pcts: Vec<u32>,
        asset_pair: String,
        action: SignalAction,
        price: i128,
        rationale: String,
        expiry: u64,
    ) -> Result<u64, AdminError> {
        primary_author.require_auth();

        let category = SignalCategory::SWING;
        let tags = Vec::new(&env);
        let risk_level = RiskLevel::Medium;

        let signal_id = Self::create_signal_internal(
            &env,
            primary_author.clone(),
            asset_pair,
            action,
            price,
            rationale,
            expiry,
            category,
            tags,
            risk_level,
        )?;

        let mut signals = Self::get_signals_map(&env);
        let mut signal = signals.get(signal_id).unwrap();
        signal.is_collaborative = true;
        signal.status = SignalStatus::Pending;
        signals.set(signal_id, signal);
        Self::save_signals_map(&env, &signals);

        collaboration::create_collaborative_signal(
            &env,
            signal_id,
            primary_author,
            co_authors.clone(),
            contribution_pcts,
        )?;

        events::emit_collaborative_signal_created(&env, signal_id, co_authors);
        Ok(signal_id)
    }

    pub fn approve_collaborative_signal(
        env: Env,
        signal_id: u64,
        approver: Address,
    ) -> Result<(), AdminError> {
        approver.require_auth();

        let all_approved = collaboration::approve_collaborative_signal(&env, signal_id, &approver)?;
        events::emit_collaborative_signal_approved(&env, signal_id, approver);

        if all_approved {
            let mut signals = Self::get_signals_map(&env);
            let mut signal = signals.get(signal_id).ok_or(AdminError::InvalidParameter)?;
            signal.status = SignalStatus::Active;
            signals.set(signal_id, signal);
            Self::save_signals_map(&env, &signals);
            events::emit_collaborative_signal_published(&env, signal_id);
        }

        Ok(())
    }

    pub fn get_collaboration_details(
        env: Env,
        signal_id: u64,
    ) -> Option<Vec<collaboration::Author>> {
        collaboration::get_collaborative_signal(&env, signal_id)
    }

    pub fn is_collaborative_signal(env: Env, signal_id: u64) -> bool {
        collaboration::is_collaborative_signal(&env, signal_id)
    }

    /* =========================
       COMBO SIGNAL FUNCTIONS
    ========================== */

    /// Create a combo signal linking multiple component signals.
    ///
    /// All component signals must belong to `provider` and be Active.
    /// Component weights must sum to exactly 10 000 (100% in basis points).
    pub fn create_combo_signal(
        env: Env,
        provider: Address,
        name: String,
        components: Vec<ComponentSignal>,
        combo_type: ComboType,
    ) -> Result<u64, ComboError> {
        provider.require_auth();

        let count = components.len();
        let combo_id = create_combo_signal(&env, &provider, name, components, combo_type)?;

        events::emit_combo_created(&env, combo_id, provider, count);

        Ok(combo_id)
    }

    /// Execute a combo signal, distributing `total_amount` across components
    /// according to their weights and the combo type.
    pub fn execute_combo_signal(
        env: Env,
        combo_id: u64,
        user: Address,
        total_amount: i128,
    ) -> Result<Vec<ComponentExecution>, ComboError> {
        user.require_auth();

        let executions = execute_combo_signal(&env, combo_id, &user, total_amount)?;

        // Calculate combined ROI for the event (already stored, re-derive for event)
        let execs_stored = get_combo_executions_pub(&env, combo_id);
        let combined_roi =
            if let Some(last) = execs_stored.get(execs_stored.len().saturating_sub(1)) {
                last.combined_roi
            } else {
                0
            };

        events::emit_combo_executed(&env, combo_id, user, combined_roi);

        Ok(executions)
    }

    /// Cancel an active combo. Only the provider who created it may cancel.
    pub fn cancel_combo_signal(
        env: Env,
        combo_id: u64,
        provider: Address,
    ) -> Result<(), ComboError> {
        provider.require_auth();
        cancel_combo(&env, combo_id, &provider)?;
        events::emit_combo_cancelled(&env, combo_id, provider);
        Ok(())
    }

    /// Retrieve a combo signal by ID.
    pub fn get_combo_signal(env: Env, combo_id: u64) -> Option<ComboSignal> {
        get_combo(&env, combo_id)
    }

    /// Get aggregated performance metrics for a combo.
    pub fn get_combo_performance(env: Env, combo_id: u64) -> Option<ComboPerformanceSummary> {
        get_combo_performance(&env, combo_id)
    }

    /// Get the full execution history for a combo.
    pub fn get_combo_executions(env: Env, combo_id: u64) -> Vec<ComboExecution> {
        get_combo_executions_pub(&env, combo_id)
    }

    /* =========================
       CONTEST FUNCTIONS
    ========================== */

    /// Create a new contest
    pub fn create_contest(
        env: Env,
        admin: Address,
        name: String,
        start_time: u64,
        end_time: u64,
        metric: ContestMetric,
        min_signals: u32,
        prize_pool: i128,
    ) -> Result<u64, ContestError> {
        admin.require_auth();

        require_not_paused(&env).map_err(|e| match e {
            AdminError::TradingPaused => ContestError::TradingPaused,
            AdminError::CircuitBreakerTriggered => ContestError::CircuitBreakerTriggered,
            _ => ContestError::ContestNotFound,
        })?;
        contests::create_contest(
            &env,
            name,
            start_time,
            end_time,
            metric,
            min_signals,
            prize_pool,
        )
    }

    /// Finalize a contest and distribute prizes
    pub fn finalize_contest(env: Env, contest_id: u64) -> Result<Vec<Address>, ContestError> {
        contests::finalize_contest(&env, contest_id)
    }

    /// Start a contest: capture a deterministic entrant snapshot and freeze
    /// the participant set so no new entries are accepted (Issue #1421).
    ///
    /// Returns the sorted list of entrant addresses recorded in the snapshot.
    /// The contest must be in `Active` status; calling this twice returns
    /// `ContestError::AlreadyFinalized`.
    pub fn start_contest(env: Env, contest_id: u64) -> Result<Vec<Address>, ContestError> {
        contests::start_contest(&env, contest_id)
    }

    /// Get contest details
    pub fn get_contest(env: Env, contest_id: u64) -> Result<Contest, ContestError> {
        contests::get_contest(&env, contest_id)
    }

    /// Get all active contests
    pub fn get_active_contests(env: Env) -> Vec<u64> {
        contests::get_active_contests(&env)
    }

    /// Get contest leaderboard
    pub fn get_contest_leaderboard(
        env: Env,
        contest_id: u64,
    ) -> Result<Vec<ContestEntry>, ContestError> {
        contests::get_contest_leaderboard(&env, contest_id)
    }

    /// Get provider's prize for a contest
    pub fn get_provider_prize(env: Env, contest_id: u64, provider: Address) -> i128 {
        contests::get_provider_prize(&env, contest_id, provider)
    }

    /* =========================
       VERSIONING FUNCTIONS
    ========================== */

    /// Versioned update (price / rationale / expiry) with history (legacy versioning API).
    pub fn update_signal_versioned(
        env: Env,
        signal_id: u64,
        updater: Address,
        new_price: Option<i128>,
        new_rationale: Option<String>,
        new_expiry: Option<u64>,
    ) -> Result<u32, VersioningError> {
        updater.require_auth();
        let mut signals = Self::get_signals_map(&env);
        let mut signal = signals
            .get(signal_id)
            .ok_or(VersioningError::VersionNotFound)?;

        let new_version = versioning::update_signal(
            &env,
            signal_id,
            &updater,
            new_price,
            new_rationale,
            new_expiry,
            &mut signal,
        )?;

        signals.set(signal_id, signal);
        Self::save_signals_map(&env, &signals);

        Ok(new_version)
    }

    /// Get version history for a signal
    pub fn get_signal_history(env: Env, signal_id: u64) -> Vec<SignalVersion> {
        versioning::get_signal_history(&env, signal_id)
    }

    // ── Issue #1419: immutable amendment revision queries ─────────────────────

    /// Return the `SignalVersion` snapshot for a specific `revision` of `signal_id`.
    ///
    /// Revisions are monotonically numbered from `1`.  Returns `None` when no
    /// snapshot exists for the requested revision.
    pub fn get_signal_revision(env: Env, signal_id: u64, revision: u32) -> Option<SignalVersion> {
        versioning::get_revision(&env, signal_id, revision)
    }

    /// Return the most recently stored amendment snapshot for `signal_id`.
    ///
    /// This is the state captured just before the latest amendment was applied.
    /// Returns `None` if the signal has never been amended.
    pub fn get_signal_current_revision(env: Env, signal_id: u64) -> Option<SignalVersion> {
        versioning::get_current_revision(&env, signal_id)
    }

    /// Return a prior revision bounded by `max_lookback` steps from the current
    /// latest version (Issue #1419).
    ///
    /// `revision` is clamped to `[max(1, latest - max_lookback), latest]`.
    /// Returns `None` when no snapshot is stored for the clamped revision.
    pub fn get_signal_prior_revision(
        env: Env,
        signal_id: u64,
        revision: u32,
        max_lookback: u32,
    ) -> Option<SignalVersion> {
        versioning::get_prior_revision(&env, signal_id, revision, max_lookback)
    }

    /// Record when a user copies a signal
    pub fn record_signal_copy(env: Env, user: Address, signal_id: u64) {
        user.require_auth();
        let version = versioning::get_latest_version(&env, signal_id);
        versioning::record_copy(&env, &user, signal_id, version);
    }

    /// Get pending updates for a user's copied signal
    pub fn get_pending_updates(env: Env, user: Address, signal_id: u64) -> Vec<u32> {
        versioning::get_pending_updates(&env, &user, signal_id)
    }

    /// Get copy record for a user
    pub fn get_copy_record(env: Env, user: Address, signal_id: u64) -> Option<CopyRecord> {
        versioning::get_copy_record(&env, &user, signal_id)
    }

    /// Mark user as notified of an update
    pub fn mark_update_notified(env: Env, user: Address, signal_id: u64, version: u32) {
        versioning::mark_notified(&env, &user, signal_id, version);
    }

    /* =========================
       CROSS-CHAIN SYNC FUNCTIONS
    ========================== */

    pub fn register_cross_chain_address(
        env: Env,
        stellar_address: Address,
        source_chain: String,
        source_address: String,
        proof: Bytes,
    ) -> Result<(), AdminError> {
        stellar_address.require_auth();
        cross_chain::register_address(
            &env,
            stellar_address.clone(),
            source_chain.clone(),
            source_address.clone(),
            proof,
        );
        events::emit_cross_chain_address_registered(
            &env,
            source_chain,
            source_address,
            stellar_address,
        );
        Ok(())
    }

    pub fn request_signal_import(
        env: Env,
        provider: Address,
        source_chain: String,
        source_id: String,
        source_address: String,
        proof: Bytes,
    ) -> Result<(), CrossChainError> {
        provider.require_auth();

        // Ensure address mapping exists
        let mapping = cross_chain::get_address_mapping(&env, &source_chain, &source_address)
            .ok_or(CrossChainError::AddressNotRegistered)?;

        if mapping.stellar_address != provider {
            return Err(CrossChainError::NotSignalOwner);
        }

        if cross_chain::get_cross_chain_signal(&env, &source_chain, &source_id).is_some() {
            return Err(CrossChainError::SignalAlreadyExists);
        }

        let signal = CrossChainSignal {
            source_chain: source_chain.clone(),
            source_signal_id: source_id.clone(),
            stellar_signal_id: 0,
            provider_source_address: source_address,
            stellar_address: provider.clone(),
            verification_proof: proof,
            sync_status: SyncStatus::Pending,
        };

        cross_chain::store_cross_chain_signal(
            &env,
            source_chain.clone(),
            source_id.clone(),
            signal,
        );
        events::emit_cross_chain_signal_requested(&env, source_chain, source_id, provider);

        Ok(())
    }

    pub fn get_cross_chain_signal(
        env: Env,
        source_chain: String,
        source_id: String,
    ) -> Option<CrossChainSignal> {
        cross_chain::get_cross_chain_signal(&env, &source_chain, &source_id)
    }

    pub fn get_cross_chain_address_mapping(
        env: Env,
        source_chain: String,
        source_address: String,
    ) -> Option<AddressMapping> {
        cross_chain::get_address_mapping(&env, &source_chain, &source_address)
    }

    pub fn import_verified_signal(
        env: Env,
        source_chain: String,
        source_id: String,
        asset_pair: String,
        action: SignalAction,
        price: i128,
        rationale: String,
        expiry: u64,
    ) -> Result<u64, CrossChainError> {
        let mut cc_signal = cross_chain::get_cross_chain_signal(&env, &source_chain, &source_id)
            .ok_or(CrossChainError::SignalNotFound)?;

        if cc_signal.sync_status != SyncStatus::Pending {
            return Err(CrossChainError::InvalidSyncStatus);
        }

        // Verify proof (placeholder)
        if !cross_chain::verify_proof(&env, &cc_signal.verification_proof) {
            cc_signal.sync_status = SyncStatus::Failed;
            cross_chain::store_cross_chain_signal(
                &env,
                source_chain.clone(),
                source_id.clone(),
                cc_signal,
            );
            return Err(CrossChainError::VerificationFailed);
        }

        // Create the signal on Stellar
        let category = SignalCategory::SWING;
        let tags = Vec::new(&env);
        let risk_level = RiskLevel::Medium;

        let stellar_id = Self::create_signal_internal(
            &env,
            cc_signal.stellar_address.clone(),
            asset_pair,
            action,
            price,
            rationale,
            expiry,
            category,
            tags,
            risk_level,
        )
        .map_err(|_| CrossChainError::InvalidProof)?;

        cc_signal.stellar_signal_id = stellar_id;
        cc_signal.sync_status = SyncStatus::Imported;
        cross_chain::store_cross_chain_signal(
            &env,
            source_chain.clone(),
            source_id.clone(),
            cc_signal,
        );

        events::emit_cross_chain_signal_imported(&env, source_chain, source_id, stellar_id);

        Ok(stellar_id)
    }

    pub fn sync_signal_update(
        env: Env,
        source_chain: String,
        source_id: String,
        new_price: Option<i128>,
        new_rationale: Option<String>,
    ) -> Result<(), CrossChainError> {
        let cc_signal = cross_chain::get_cross_chain_signal(&env, &source_chain, &source_id)
            .ok_or(CrossChainError::SignalNotFound)?;

        if cc_signal.sync_status != SyncStatus::Imported {
            return Err(CrossChainError::InvalidSyncStatus);
        }

        let mut signals = Self::get_signals_map(&env);
        let mut signal = signals
            .get(cc_signal.stellar_signal_id)
            .ok_or(CrossChainError::SignalNotFound)?;

        if let Some(price) = new_price {
            signal.price = price;
        }
        if let Some(rat) = new_rationale {
            signal.rationale = rat;
        }

        signals.set(cc_signal.stellar_signal_id, signal.clone());
        Self::save_signals_map(&env, &signals);

        events::emit_cross_chain_signal_synced(&env, source_chain, source_id, signal.status as u32);

        Ok(())
    }

    /* =========================
       TRUST SCORE FUNCTIONS
    ========================== */

    /// Get trust score for a provider
    ///
    /// Returns None if provider has insufficient history (< 5 signals)
    /// Trust score ranges from 0-100 with tier classifications
    pub fn get_provider_trust_score(env: Env, provider: Address) -> Option<TrustScoreDetails> {
        let performance = Self::get_provider_stats(env.clone(), provider.clone())?;
        let stake_info = stake::get_stake_info(&env, &provider);

        Some(calculate_trust_score(
            &env,
            &provider,
            &performance,
            &stake_info,
        ))
    }

    /// Cross-contract read-only reputation snapshot (issue #1027).
    ///
    /// Returns a stable, self-describing [`ReputationSnapshot`] for `provider`,
    /// derived entirely from canonical contract state (provider stats, stake and
    /// rolling reputation score) as of the current ledger timestamp. It performs
    /// no authentication and no storage writes, so other contracts can call it
    /// during risk assessment or incentive determination without mutating this
    /// contract. An unknown provider yields a well-formed, zeroed snapshot with
    /// `has_sufficient_history == false`.
    pub fn reputation_snapshot(env: Env, provider: Address) -> ReputationSnapshot {
        let performance =
            Self::get_provider_stats(env.clone(), provider.clone()).unwrap_or_default();
        let stake_info = stake::get_stake_info(&env, &provider);
        let reputation_score = Self::get_provider_reputation_score(env.clone(), provider.clone());

        reputation::build_reputation_snapshot(
            &env,
            &provider,
            &performance,
            &stake_info,
            reputation_score,
        )
    }

    /// Update trust score for a provider (called after performance changes)
    ///
    /// This should be called when:
    /// - Signal status changes (success/failure)
    /// - Follower count changes
    /// - Stake amount changes
    pub fn update_provider_trust_score(env: Env, provider: Address) -> Option<TrustScoreDetails> {
        let performance = Self::get_provider_stats(env.clone(), provider.clone())?;
        let stake_info = stake::get_stake_info(&env, &provider);

        let score_details = calculate_trust_score(&env, &provider, &performance, &stake_info);
        reputation::store_trust_score(&env, &provider, &score_details);

        Some(score_details)
    }

    /// Get leaderboard sorted by trust score
    ///
    /// Returns providers with trust scores, sorted by score descending
    /// Only includes providers with sufficient history (>= 5 signals)
    pub fn get_trust_score_leaderboard(env: Env, limit: u32) -> Vec<(Address, TrustScoreDetails)> {
        // This is a simplified implementation
        // In production, you'd want to cache this or use a more efficient data structure
        let stats_map = Self::get_provider_stats_map(&env);
        let mut providers_with_scores = Vec::new(&env);

        // Collect providers with sufficient history
        for key in stats_map.keys() {
            if let Some(performance) = stats_map.get(key.clone()) {
                if performance.total_signals >= 5 {
                    // MIN_SIGNALS_FOR_TRUST_SCORE
                    let stake_info = stake::get_stake_info(&env, &key);
                    let score_details =
                        calculate_trust_score(&env, &key, &performance, &stake_info);
                    providers_with_scores.push_back((key, score_details));
                }
            }
        }

        // Sort by trust score descending (simple bubble sort)
        let len = providers_with_scores.len();
        for i in 0..len {
            for j in 0..(len - i - 1) {
                let curr = providers_with_scores.get(j).unwrap();
                let next = providers_with_scores.get(j + 1).unwrap();

                if curr.1.score < next.1.score {
                    // Swap
                    let temp = curr.clone();
                    providers_with_scores.set(j, next);
                    providers_with_scores.set(j + 1, temp);
                }
            }
        }

        // Return top N
        let result_len = if limit > 0 && limit < len { limit } else { len };
        let mut result = Vec::new(&env);
        for i in 0..result_len {
            result.push_back(providers_with_scores.get(i).unwrap());
        }

        result
    }

    /// Update global median values for trust score normalization
    ///
    /// Should be called periodically by admin to recalculate medians
    /// This affects stake and follower normalization across all providers
    pub fn update_trust_score_medians(
        env: Env,
        caller: Address,
        median_stake: i128,
        median_followers: u64,
    ) -> Result<(), AdminError> {
        admin::require_config_admin(&env, &caller)?;
        caller.require_auth();

        update_median_values(&env, median_stake, median_followers);
        Ok(())
    }

    /// Get trust score tier distribution
    ///
    /// Returns count of providers in each trust score tier
    pub fn get_trust_score_distribution(env: Env) -> (u32, u32, u32, u32) {
        let stats_map = Self::get_provider_stats_map(&env);
        let mut highly_trusted = 0u32;
        let mut trusted = 0u32;
        let mut emerging = 0u32;
        let mut new_unproven = 0u32;

        for key in stats_map.keys() {
            if let Some(performance) = stats_map.get(key.clone()) {
                if performance.total_signals >= 5 {
                    let stake_info = stake::get_stake_info(&env, &key);
                    let score_details =
                        calculate_trust_score(&env, &key, &performance, &stake_info);

                    match score_details.tier {
                        TrustScoreTier::HighlyTrusted => highly_trusted += 1,
                        TrustScoreTier::Trusted => trusted += 1,
                        TrustScoreTier::Emerging => emerging += 1,
                        TrustScoreTier::NewUnproven => new_unproven += 1,
                    }
                }
            }
        }

        (highly_trusted, trusted, emerging, new_unproven)
    }

    // ── Provider specialization tags (Issue #704) ─────────────────────────────

    /// Admin: add a specialization tag to the admin-defined set.
    pub fn add_specialization_tag(env: Env, admin: Address, tag: String) -> Result<(), AdminError> {
        admin::require_config_admin(&env, &admin)?;
        providers::add_specialization_tag(&env, &admin, tag)
            .map_err(|_| AdminError::InvalidParameter)
    }

    /// Admin: remove a specialization tag from the admin-defined set.
    pub fn remove_specialization_tag(
        env: Env,
        admin: Address,
        tag: String,
    ) -> Result<(), AdminError> {
        admin::require_config_admin(&env, &admin)?;
        providers::remove_specialization_tag(&env, &admin, tag);
        Ok(())
    }

    /// Returns the admin-defined set of specialization tags.
    pub fn get_specialization_tags(env: Env) -> Vec<String> {
        providers::get_specialization_tags(&env)
    }

    /// Provider: set your specialization tags (self-selected).
    /// Replaces any existing tags. Validates against admin-defined set
    /// and enforces the per-provider tag count limit.
    pub fn set_provider_specializations(env: Env, provider: Address, tags: Vec<String>) {
        providers::set_provider_specializations(&env, &provider, tags);
    }

    /// Returns the specialization tags for a given provider.
    pub fn get_provider_specializations(env: Env, provider: Address) -> Vec<String> {
        providers::get_provider_specializations(&env, &provider)
    }

    /// Returns all providers that have selected the given specialization tag.
    pub fn list_providers_by_specialization(env: Env, tag: String) -> Vec<Address> {
        providers::list_providers_by_specialization(&env, tag)
    }

    /* =========================
       STORAGE STATS (Issue #3)
    ========================== */

    /// Returns estimated storage usage metrics.
    ///
    /// # Estimation methodology
    /// - `total_signals`: exact count from Signals map.
    /// - `total_providers`: exact count from ProviderStats map.
    /// - `total_positions`: approximated as total_signals × avg_executions_per_signal (2).
    /// - `estimated_rent_xlm`: entry_count × avg_entry_size_bytes × RENT_RATE_XLM_PER_BYTE.
    ///   avg_entry_size ≈ 256 bytes; rent_rate ≈ 0.00001 XLM/byte (Soroban Protocol 23).
    ///   Result is in stroops (1 XLM = 10_000_000 stroops).
    ///
    /// # Rent cost projection for 10,000 users
    /// Assuming 5 signals/user → 50,000 signal entries + 10,000 provider entries = 60,000 entries.
    /// 60,000 × 256 bytes × 0.00001 XLM/byte ≈ 153.6 XLM total rent.
    pub fn get_storage_stats(env: Env) -> StorageStats {
        let signals = Self::get_signals_map(&env);
        let providers = Self::get_provider_stats_map(&env);

        let total_signals = signals.len();
        let total_providers = providers.len();
        // Approximate: each signal averages 2 trade executions stored
        let total_positions = total_signals.saturating_mul(2);

        // Rent estimate: entries × 256 bytes × 100 stroops/byte
        let entry_count = (total_signals + total_providers) as i128;
        let estimated_rent_xlm = entry_count * 256 * 100;

        StorageStats {
            total_signals,
            total_positions,
            total_providers,
            estimated_rent_xlm,
        }
    }

    // ── Issue #1038: Claimable rewards emission ledger tie-in ─────────────────────

    /// Admin: open a new reward window anchored to the current ledger sequence.
    ///
    /// All claims within this epoch use `anchor_ledger` as their snapshot
    /// reference, ensuring stable, reproducible eligibility calculations.
    pub fn open_reward_window(
        env: Env,
        caller: Address,
        window_duration_ledgers: u32,
        total_pool: i128,
    ) -> Result<reward_ledger::RewardWindow, AdminError> {
        admin::require_config_admin(&env, &caller)?;
        caller.require_auth();
        Ok(reward_ledger::open_reward_window(&env, window_duration_ledgers, total_pool))
    }

    /// Returns the currently active reward window, if any.
    pub fn get_reward_window(env: Env) -> Option<reward_ledger::RewardWindow> {
        reward_ledger::get_active_window(&env)
    }

    /// Provider: claim rewards for the active window.
    ///
    /// Eligibility is validated against the window's `anchor_ledger` snapshot.
    /// Emits `reward_claimed` with the anchor ledger for auditability.
    pub fn claim_ledger_rewards(
        env: Env,
        provider: Address,
        amount: i128,
    ) -> Result<reward_ledger::ClaimRecord, AdminError> {
        provider.require_auth();
        reward_ledger::record_claim(&env, &provider, amount)
            .map_err(|_| AdminError::InvalidParameter)
    }

    /// Returns the claim record for `provider` in `epoch_id`, if any.
    pub fn get_reward_claim_record(
        env: Env,
        provider: Address,
        epoch_id: u64,
    ) -> Option<reward_ledger::ClaimRecord> {
        reward_ledger::get_claim_record(&env, &provider, epoch_id)
    }
}

#[contracttype]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorageStats {
    pub total_signals: u32,
    pub total_positions: u32,
    pub total_providers: u32,
    /// Estimated rent in stroops (1 XLM = 10_000_000 stroops).
    pub estimated_rent_xlm: i128,
}

#[cfg(test)]
mod test;
#[cfg(test)]
mod test_admin_roles;
#[cfg(test)]
mod test_param_bounds;
#[cfg(test)]
mod test_admin_transfer;
#[cfg(test)]
mod test_adoption;
/// Signal categorization query tests (Issue #660).
#[cfg(test)]
mod test_categorization;
/// Composite churn-risk scoring tests (Issue #944).
#[cfg(test)]
mod test_churn_risk;
/// Collaborative signal reward distribution tests (Issue #957).
#[cfg(test)]
mod test_collaboration;
#[cfg(test)]
mod test_daily_signal_limit;
#[cfg(test)]
mod test_emergency;
#[cfg(test)]
mod test_health;
#[cfg(test)]
mod test_multisig_approval;
/// Paginated signal expiry pruning tests (Issue #779).
#[cfg(test)]
mod test_prune_expiry;
#[cfg(test)]
mod test_reward_stress;
#[cfg(test)]
mod test_scheduling;
#[cfg(test)]
mod test_signal_issues;
#[cfg(test)]
mod tests;
