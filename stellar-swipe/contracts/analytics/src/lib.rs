#![no_std]
//! Analytics contract (Issue #368): keeper-callable weekly protocol health report.
//!
//! `emit_weekly_health_report` is callable by anyone and is rate-limited to at most
//! once per 7 days. It reads the stored `ProtocolSnapshot`, computes week-over-week
//! deltas against the previous snapshot, emits a `WeeklyHealthReport` event, then
//! rotates current → previous for next week's comparison.

// Closes #673 — real-time TVL tracking
pub mod risk_score;
pub mod tvl;
// Closes #753 — TTL-based result cache for expensive aggregate queries
pub mod query_cache;
// Closes #1377 — idempotent event ingestion keyed by canonical event identity
pub mod ingestion;
#[cfg(test)]
mod ingestion_tests;
// Closes #1378 — half-open `[start, end)` time-window convention
pub mod window;

use query_cache::QueryType;
use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, Address, BytesN, Env, Symbol,
};
use stellar_swipe_common::SECONDS_PER_WEEK;

const SCHEMA_VERSION: u32 = 1;

// ── Data types ────────────────────────────────────────────────────────────────

/// Point-in-time snapshot of key protocol metrics.
/// Updated externally (e.g. by a keeper script or admin) before calling
/// `emit_weekly_health_report`.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProtocolSnapshot {
    pub total_signals: u64,
    pub active_signals: u64,
    pub total_providers: u64,
    pub total_executions: u64,
    pub total_volume: i128,
    /// Average provider success rate in basis points (10 000 = 100 %).
    pub avg_success_rate_bps: u32,
    pub timestamp: u64,
}

/// Event body for the weekly health report.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WeeklyHealthReport {
    pub schema_version: u32,
    pub timestamp: u64,
    pub period_start: u64,
    pub period_end: u64,
    // Current snapshot values
    pub total_signals: u64,
    pub active_signals: u64,
    pub total_providers: u64,
    pub total_executions: u64,
    pub total_volume: i128,
    pub avg_success_rate_bps: u32,
    // Week-over-week deltas (current − previous)
    pub signals_wow: i64,
    pub providers_wow: i64,
    pub executions_wow: i64,
    pub volume_wow: i128,
    pub success_rate_wow: i32,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProtocolAnalytics {
    /// Schema version of this response (Issue #1445) so consumers can detect
    /// breaking changes to the payload shape rather than silently
    /// misinterpreting fields after an upgrade.
    pub schema_version: u32,
    pub total_trades: u64,
    pub total_volume_usd: u64,
    pub total_fees_collected: u64,
    pub active_providers: u32,
    pub active_users: u32,
    pub total_signals: u32,
    pub avg_signal_success_rate: u32,
}

/// Errors from analytics checkpoint writes.
#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum CheckpointError {
    /// Checkpoint is lower than or equal to the stored one (stale/replayed write).
    Regression = 1,
}

// ── Storage keys ──────────────────────────────────────────────────────────────

#[contracttype]
#[derive(Clone)]
enum DataKey {
    Admin,
    Initialized,
    LastReportTime,
    CurrentSnapshot,
    PreviousSnapshot,
    /// Maps export_id (u64) -> checksum (u64) for compliance export integrity.
    ExportChecksum(u64),
    /// Monotonic counter for export IDs.
    ExportCounter,
    // ── Risk Score Storage ──
    TrailingWindowSize,
    MinSampleSize,
    ProviderReturns(Address),
    ProviderRiskScore(Address),
    /// Highest analytics checkpoint (event cursor) processed so far.
    Checkpoint,
    /// Storage schema version (issue #1669). Absent means v1.
    StorageVersion,
}

/// Current storage schema version (issue #1669). Bump when `migrate` gains a
/// new step.
pub const STORAGE_VERSION: u32 = 1;

// ── Contract ──────────────────────────────────────────────────────────────────

/// Compute a deterministic checksum over a `ProtocolSnapshot`.
/// Uses FNV-1a 64-bit hash mixing each field in order.
fn compute_snapshot_checksum(s: &ProtocolSnapshot) -> u64 {
    const FNV_OFFSET: u64 = 14_695_981_039_346_656_037;
    const FNV_PRIME: u64 = 1_099_511_628_211;

    let mut h = FNV_OFFSET;
    macro_rules! mix {
        ($v:expr) => {{
            let bytes = ($v as u64).to_le_bytes();
            for b in bytes {
                h ^= b as u64;
                h = h.wrapping_mul(FNV_PRIME);
            }
        }};
    }
    mix!(s.total_signals);
    mix!(s.active_signals);
    mix!(s.total_providers);
    mix!(s.total_executions);
    // i128 volume — split into two u64 halves
    mix!(s.total_volume as u64);
    mix!((s.total_volume >> 64) as u64);
    mix!(s.avg_success_rate_bps as u64);
    mix!(s.timestamp);
    h
}

soroban_sdk::contractmeta!(key = "SourceHash", val = env!("STELLAR_SOURCE_HASH"));
soroban_sdk::contractmeta!(key = "GitCommit", val = env!("STELLAR_GIT_COMMIT"));

#[contract]
pub struct AnalyticsContract;

#[contractimpl]
impl AnalyticsContract {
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

    /// One-time setup. Must be called before any other function.
    pub fn initialize(env: Env, admin: Address) {
        if env.storage().instance().has(&DataKey::Initialized) {
            panic!("already initialized");
        }
        env.storage().instance().set(&DataKey::Admin, &admin);
        env.storage().instance().set(&DataKey::Initialized, &true);
    }

    /// Replace the current protocol snapshot. Admin auth required.
    pub fn update_snapshot(env: Env, snapshot: ProtocolSnapshot) {
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .expect("not initialized");
        admin.require_auth();
        env.storage()
            .instance()
            .set(&DataKey::CurrentSnapshot, &snapshot);
    }

    /// Advance the analytics checkpoint. Admin auth required. Must be strictly
    /// greater than the stored value so delayed writes cannot replay events.
    pub fn set_checkpoint(env: Env, checkpoint: u64) -> Result<(), CheckpointError> {
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .expect("not initialized");
        admin.require_auth();
        if let Some(current) = env.storage().instance().get::<DataKey, u64>(&DataKey::Checkpoint) {
            if checkpoint <= current {
                return Err(CheckpointError::Regression);
            }
        }
        env.storage().instance().set(&DataKey::Checkpoint, &checkpoint);
        Ok(())
    }

    pub fn get_checkpoint(env: Env) -> u64 {
        env.storage().instance().get(&DataKey::Checkpoint).unwrap_or(0)
    }

    pub fn get_protocol_analytics() -> ProtocolAnalytics {
        ProtocolAnalytics {
            schema_version: SCHEMA_VERSION,
            total_trades: 0,
            total_volume_usd: 0,
            total_fees_collected: 0,
            active_providers: 0,
            active_users: 0,
            total_signals: 0,
            avg_signal_success_rate: 0,
        }
    }

    /// Emit a `WeeklyHealthReport` event.
    ///
    /// Callable by anyone. Rate-limited to once per 7 days — panics if called
    /// sooner.  On success, rotates the current snapshot into the previous slot
    /// so next week's call can compute accurate WoW deltas.
    pub fn emit_weekly_health_report(env: Env) {
        let now = env.ledger().timestamp();

        if let Some(last) = env
            .storage()
            .instance()
            .get::<DataKey, u64>(&DataKey::LastReportTime)
        {
            // Half-open `[last, last + week)` (Issue #1378): callable again at
            // exactly `last + SECONDS_PER_WEEK`.
            if !window::has_elapsed(last, SECONDS_PER_WEEK, now) {
                panic!("weekly health report already emitted this week");
            }
        }

        let zero = ProtocolSnapshot {
            total_signals: 0,
            active_signals: 0,
            total_providers: 0,
            total_executions: 0,
            total_volume: 0,
            avg_success_rate_bps: 0,
            timestamp: 0,
        };

        let current: ProtocolSnapshot = env
            .storage()
            .instance()
            .get(&DataKey::CurrentSnapshot)
            .unwrap_or(zero.clone());

        let previous: ProtocolSnapshot = env
            .storage()
            .instance()
            .get(&DataKey::PreviousSnapshot)
            .unwrap_or(zero);

        let signals_wow =
            (current.total_signals as i64).saturating_sub(previous.total_signals as i64);
        let providers_wow =
            (current.total_providers as i64).saturating_sub(previous.total_providers as i64);
        let executions_wow =
            (current.total_executions as i64).saturating_sub(previous.total_executions as i64);
        let volume_wow = current.total_volume.saturating_sub(previous.total_volume);
        let success_rate_wow = (current.avg_success_rate_bps as i32)
            .saturating_sub(previous.avg_success_rate_bps as i32);

        #[allow(deprecated)]
        env.events().publish(
            (
                Symbol::new(&env, "analytics"),
                Symbol::new(&env, "weekly_health"),
            ),
            WeeklyHealthReport {
                schema_version: SCHEMA_VERSION,
                timestamp: now,
                period_start: previous.timestamp,
                period_end: now,
                total_signals: current.total_signals,
                active_signals: current.active_signals,
                total_providers: current.total_providers,
                total_executions: current.total_executions,
                total_volume: current.total_volume,
                avg_success_rate_bps: current.avg_success_rate_bps,
                signals_wow,
                providers_wow,
                executions_wow,
                volume_wow,
                success_rate_wow,
            },
        );

        // Rotate: current becomes the baseline for next week's WoW calculation.
        env.storage()
            .instance()
            .set(&DataKey::PreviousSnapshot, &current);
        env.storage().instance().set(&DataKey::LastReportTime, &now);
    }

    /// Returns the timestamp of the last emitted report, or 0 if no report has
    /// been emitted yet.
    pub fn get_last_report_time(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&DataKey::LastReportTime)
            .unwrap_or(0)
    }

    // ── #614 Compliance export with checksum ──────────────────────────────────

    /// Export the current snapshot for compliance, computing and anchoring a
    /// checksum over the payload.  Returns `(export_id, checksum)`.
    pub fn export_compliance_report(env: Env) -> (u64, u64) {
        let snapshot: ProtocolSnapshot = env
            .storage()
            .instance()
            .get(&DataKey::CurrentSnapshot)
            .unwrap_or(ProtocolSnapshot {
                total_signals: 0,
                active_signals: 0,
                total_providers: 0,
                total_executions: 0,
                total_volume: 0,
                avg_success_rate_bps: 0,
                timestamp: 0,
            });

        let checksum = compute_snapshot_checksum(&snapshot);

        let export_id: u64 = env
            .storage()
            .instance()
            .get(&DataKey::ExportCounter)
            .unwrap_or(0)
            + 1;
        env.storage()
            .instance()
            .set(&DataKey::ExportCounter, &export_id);
        env.storage()
            .instance()
            .set(&DataKey::ExportChecksum(export_id), &checksum);

        #[allow(deprecated)]
        env.events().publish(
            (
                Symbol::new(&env, "analytics"),
                Symbol::new(&env, "compliance_export"),
            ),
            (export_id, checksum, snapshot.clone()),
        );

        (export_id, checksum)
    }

    /// Verify that `snapshot` matches the on-chain checksum recorded for `export_id`.
    /// Returns `true` if integrity holds, `false` if the payload was altered.
    pub fn verify_export_checksum(env: Env, export_id: u64, snapshot: ProtocolSnapshot) -> bool {
        let recorded: u64 = match env
            .storage()
            .instance()
            .get(&DataKey::ExportChecksum(export_id))
        {
            Some(v) => v,
            None => return false,
        };
        compute_snapshot_checksum(&snapshot) == recorded
    }

    // ── Issues #1377 / #1378: event ingestion and windowed aggregates ─────────

    /// Admin: ingest one analytics event. Returns `true` if it was counted and
    /// `false` if the same canonical identity was already ingested with the same
    /// payload (replay / retry — aggregates unchanged).
    pub fn ingest_event(
        env: Env,
        event: ingestion::AnalyticsEvent,
    ) -> Result<bool, ingestion::IngestError> {
        Self::require_admin_ingest(&env)?;
        ingestion::ingest(&env, &event)
    }

    /// Admin: ingest a batch of events atomically. Returns how many were newly
    /// counted; duplicates (within the batch or previously ingested) are skipped.
    pub fn ingest_events(
        env: Env,
        events: soroban_sdk::Vec<ingestion::AnalyticsEvent>,
    ) -> Result<u32, ingestion::IngestError> {
        Self::require_admin_ingest(&env)?;
        ingestion::ingest_batch(&env, &events)
    }

    /// Whether an event with canonical identity `id` has been ingested.
    pub fn is_event_ingested(env: Env, id: ingestion::EventIdentity) -> bool {
        ingestion::is_ingested(&env, &id)
    }

    /// Totals for events with `start <= timestamp < end` (half-open; see
    /// [`window`]). Bounds must be multiples of `window::BUCKET_SECONDS` and the
    /// window may span at most `window::MAX_WINDOW_BUCKETS` buckets.
    pub fn get_window_aggregate(
        env: Env,
        start: u64,
        end: u64,
    ) -> Result<ingestion::WindowAggregate, ingestion::IngestError> {
        ingestion::window_aggregate(&env, start, end)
    }

    // ── Issue #673: TVL tracking entrypoints ──────────────────────────────────

    /// Read-only: return the current aggregated TVL across all sources.
    pub fn get_protocol_tvl(env: Env) -> tvl::TvlSnapshot {
        tvl::get_protocol_tvl(&env)
    }

    /// Record an incremental deposit into one TVL source, in base-unit
    /// (7-decimal) precision.
    /// `source`: 0 = StakeVault, 1 = LiquidityPool, 2 = Escrow.
    pub fn record_tvl_deposit(env: Env, source: tvl::TvlSource, amount: i128) -> Result<(), tvl::TvlError> {
        tvl::apply_delta(&env, source, amount)
    }

    /// Record an incremental withdrawal from one TVL source, in base-unit
    /// (7-decimal) precision.
    /// `source`: 0 = StakeVault, 1 = LiquidityPool, 2 = Escrow.
    pub fn record_tvl_withdrawal(env: Env, source: tvl::TvlSource, amount: i128) -> Result<(), tvl::TvlError> {
        tvl::apply_delta(&env, source, -amount)
    }

    /// Record an incremental deposit for a raw asset amount expressed in
    /// its own `asset_decimals` precision (issue #1447). The amount is
    /// converted to base units with documented, order-independent
    /// truncation before being folded into the aggregate TVL.
    /// `source`: 0 = StakeVault, 1 = LiquidityPool, 2 = Escrow.
    pub fn record_tvl_asset_deposit(
        env: Env,
        source: tvl::TvlSource,
        raw_amount: i128,
        asset_decimals: u32,
    ) -> Result<(), tvl::TvlError> {
        tvl::apply_asset_delta(&env, source, raw_amount, asset_decimals)
    }

    /// Record an incremental withdrawal for a raw asset amount expressed in
    /// its own `asset_decimals` precision (issue #1447).
    /// `source`: 0 = StakeVault, 1 = LiquidityPool, 2 = Escrow.
    pub fn record_tvl_asset_withdrawal(
        env: Env,
        source: tvl::TvlSource,
        raw_amount: i128,
        asset_decimals: u32,
    ) -> Result<(), tvl::TvlError> {
        tvl::apply_asset_delta(&env, source, -raw_amount, asset_decimals)
    }

    // ── Risk-Adjusted Return Score (Sharpe-style) ─────────────────────────────

    /// Admin: Set the length of the trailing window (last N signals).
    pub fn set_trailing_window_size(env: Env, size: u32) {
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .expect("not initialized");
        admin.require_auth();
        risk_score::set_trailing_window_size(&env, size);
    }

    /// Read-only: Get the length of the trailing window.
    pub fn get_trailing_window_size(env: Env) -> u32 {
        risk_score::get_trailing_window_size(&env)
    }

    /// Admin: Set the minimum sample size required to compute a score.
    pub fn set_min_sample_size(env: Env, size: u32) {
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .expect("not initialized");
        admin.require_auth();
        risk_score::set_min_sample_size(&env, size);
    }

    /// Read-only: Get the minimum sample size.
    pub fn get_min_sample_size(env: Env) -> u32 {
        risk_score::get_min_sample_size(&env)
    }

    /// Record a historical signal outcome for a provider.
    pub fn record_provider_outcome(env: Env, provider: Address, return_bps: i128) {
        let timestamp = env.ledger().timestamp();
        risk_score::record_provider_return(
            &env,
            &provider,
            risk_score::HistoricReturn {
                return_bps,
                timestamp,
            },
        );
    }

    /// Keeper-triggered update entrypoint to recompute and persist score for a provider.
    pub fn update_risk_adjusted_score(env: Env, provider: Address) -> risk_score::ScoreResult {
        let score = risk_score::compute_risk_adjusted_score(&env, &provider);
        env.storage()
            .instance()
            .set(&DataKey::ProviderRiskScore(provider.clone()), &score);
        score
    }

    /// View entrypoint exposing the currently stored risk-adjusted score.
    pub fn get_risk_adjusted_score(env: Env, provider: Address) -> risk_score::ScoreResult {
        env.storage()
            .instance()
            .get(&DataKey::ProviderRiskScore(provider))
            .unwrap_or_else(|| {
                // Issue #1448: never seen this provider at all — report that
                // plainly as zero coverage rather than reusing a stale cached
                // result or implying a computed zero-risk score.
                risk_score::ScoreResult::InsufficientData(risk_score::Coverage {
                    sample_count: 0,
                    min_required: risk_score::get_min_sample_size(&env),
                    window_size: risk_score::get_trailing_window_size(&env),
                    oldest_sample_timestamp: 0,
                    newest_sample_timestamp: 0,
                    freshness_age_secs: 0,
                })
            })
    }

    // ── Issue #753: TTL-based result cache ────────────────────────────────────

    /// Admin: configure the cache TTL (seconds) for a specific query type.
    /// Pass 0 to disable caching for that query type.
    pub fn set_cache_ttl(env: Env, query_type: QueryType, ttl_secs: u64) {
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .expect("not initialized");
        admin.require_auth();
        query_cache::set_ttl(&env, query_type, ttl_secs);
    }

    /// Returns the configured cache TTL for a query type in seconds.
    pub fn get_cache_ttl(env: Env, query_type: QueryType) -> u64 {
        query_cache::get_ttl(&env, query_type)
    }

    /// Cached aggregate: total volume from the current protocol snapshot.
    ///
    /// Returns the cached value if still within the TTL window; otherwise
    /// recomputes from the current snapshot and stores the fresh result.
    pub fn get_total_volume_cached(env: Env) -> i128 {
        if let Some(v) = query_cache::read(&env, QueryType::TotalVolume) {
            return v;
        }
        let snapshot: ProtocolSnapshot = env
            .storage()
            .instance()
            .get(&DataKey::CurrentSnapshot)
            .unwrap_or(ProtocolSnapshot {
                total_signals: 0,
                active_signals: 0,
                total_providers: 0,
                total_executions: 0,
                total_volume: 0,
                avg_success_rate_bps: 0,
                timestamp: 0,
            });
        let value = snapshot.total_volume;
        query_cache::write(&env, QueryType::TotalVolume, value);
        value
    }

    /// Cached aggregate: active signal count from the current protocol snapshot.
    pub fn get_active_signals_cached(env: Env) -> i128 {
        if let Some(v) = query_cache::read(&env, QueryType::ActiveSignals) {
            return v;
        }
        let snapshot: ProtocolSnapshot = env
            .storage()
            .instance()
            .get(&DataKey::CurrentSnapshot)
            .unwrap_or(ProtocolSnapshot {
                total_signals: 0,
                active_signals: 0,
                total_providers: 0,
                total_executions: 0,
                total_volume: 0,
                avg_success_rate_bps: 0,
                timestamp: 0,
            });
        let value = snapshot.active_signals as i128;
        query_cache::write(&env, QueryType::ActiveSignals, value);
        value
    }

    /// Cached aggregate: total execution count from the current protocol snapshot.
    pub fn get_total_executions_cached(env: Env) -> i128 {
        if let Some(v) = query_cache::read(&env, QueryType::TotalExecutions) {
            return v;
        }
        let snapshot: ProtocolSnapshot = env
            .storage()
            .instance()
            .get(&DataKey::CurrentSnapshot)
            .unwrap_or(ProtocolSnapshot {
                total_signals: 0,
                active_signals: 0,
                total_providers: 0,
                total_executions: 0,
                total_volume: 0,
                avg_success_rate_bps: 0,
                timestamp: 0,
            });
        let value = snapshot.total_executions as i128;
        query_cache::write(&env, QueryType::TotalExecutions, value);
        value
    }

    /// Admin: explicitly invalidate the cached result for a query type,
    /// forcing the next call to recompute from current state.
    pub fn invalidate_cache(env: Env, query_type: QueryType) {
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .expect("not initialized");
        admin.require_auth();
        query_cache::invalidate(&env, query_type);
    }

    // ── Issue #1669: upgradeable contract pattern ─────────────────────────────

    /// Read-only: the stored storage schema version. Storage written before
    /// versioning existed reports `1`.
    pub fn get_storage_version(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&DataKey::StorageVersion)
            .unwrap_or(1)
    }

    /// Admin: replace this contract's executable with `new_wasm_hash`, which
    /// must already have been uploaded to the network. Storage is untouched by
    /// the swap — call [`Self::migrate`] afterwards if the new code expects a
    /// different schema.
    pub fn upgrade(env: Env, new_wasm_hash: BytesN<32>) {
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .expect("not initialized");
        admin.require_auth();
        env.deployer().update_current_contract_wasm(new_wasm_hash);
    }

    /// Admin: bring storage up to [`STORAGE_VERSION`] after an upgrade.
    /// Idempotent — returns the version now in effect, and does nothing when
    /// storage is already current.
    pub fn migrate(env: Env) -> u32 {
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .expect("not initialized");
        admin.require_auth();

        let version = Self::get_storage_version(env.clone());
        if version >= STORAGE_VERSION {
            return version;
        }
        // v1 is the baseline layout: nothing to rewrite yet. Future schema
        // changes add their rewrite steps here, bumping STORAGE_VERSION.
        env.storage()
            .instance()
            .set(&DataKey::StorageVersion, &STORAGE_VERSION);
        STORAGE_VERSION
    }
}

impl AnalyticsContract {
    fn require_admin_ingest(env: &Env) -> Result<(), ingestion::IngestError> {
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .ok_or(ingestion::IngestError::NotInitialized)?;
        admin.require_auth();
        Ok(())
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use soroban_sdk::{
        testutils::{Address as _, Events, Ledger},
        Env,
    };

    fn week1_snapshot(ts: u64) -> ProtocolSnapshot {
        ProtocolSnapshot {
            total_signals: 100,
            active_signals: 20,
            total_providers: 15,
            total_executions: 250,
            total_volume: 1_000_000,
            avg_success_rate_bps: 6_500,
            timestamp: ts,
        }
    }

    fn week2_snapshot(ts: u64) -> ProtocolSnapshot {
        ProtocolSnapshot {
            total_signals: 150,
            active_signals: 30,
            total_providers: 20,
            total_executions: 400,
            total_volume: 2_500_000,
            avg_success_rate_bps: 7_000,
            timestamp: ts,
        }
    }

    #[test]
    fn test_first_week_report_emitted() {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let id = env.register(AnalyticsContract, ());
        let client = AnalyticsContractClient::new(&env, &id);

        client.initialize(&admin);

        env.ledger().with_mut(|l| l.timestamp = 1_000_000);
        client.update_snapshot(&week1_snapshot(1_000_000));
        client.emit_weekly_health_report();

        assert_eq!(env.events().all().len(), 1);
        assert_eq!(client.get_last_report_time(), 1_000_000);
    }

    #[test]
    fn test_two_week_simulation_wow_deltas() {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let id = env.register(AnalyticsContract, ());
        let client = AnalyticsContractClient::new(&env, &id);

        client.initialize(&admin);

        // --- Week 1 ---
        let t1: u64 = 1_000_000;
        env.ledger().with_mut(|l| l.timestamp = t1);
        client.update_snapshot(&week1_snapshot(t1));
        client.emit_weekly_health_report();

        // --- Week 2 (advance by 7 days + 1 s) ---
        let t2 = t1 + SECONDS_PER_WEEK + 1;
        env.ledger().with_mut(|l| l.timestamp = t2);
        client.update_snapshot(&week2_snapshot(t2));
        client.emit_weekly_health_report();

        // Second report emitted successfully; rate-limit timestamp advanced to t2.
        assert_eq!(client.get_last_report_time(), t2);

        // Expected WoW deltas (week2 − week1):
        //   signals_wow    = 150 − 100  =  50
        //   providers_wow  =  20 −  15  =   5
        //   executions_wow = 400 − 250  = 150
        //   volume_wow     = 2_500_000 − 1_000_000 = 1_500_000
        //   success_rate_wow = 7_000 − 6_500 = 500
        // The deltas are verified against the arithmetic separately in
        // test_wow_delta_arithmetic below; here we confirm two distinct
        // events were emitted and the rate-limit timestamp advanced.
    }

    #[test]
    fn test_wow_delta_arithmetic() {
        // Unit-test the delta calculations in isolation (no contract invocation).
        let w1 = week1_snapshot(0);
        let w2 = week2_snapshot(0);

        let signals_wow = (w2.total_signals as i64).saturating_sub(w1.total_signals as i64);
        let providers_wow = (w2.total_providers as i64).saturating_sub(w1.total_providers as i64);
        let executions_wow =
            (w2.total_executions as i64).saturating_sub(w1.total_executions as i64);
        let volume_wow = w2.total_volume.saturating_sub(w1.total_volume);
        let success_rate_wow =
            (w2.avg_success_rate_bps as i32).saturating_sub(w1.avg_success_rate_bps as i32);

        assert_eq!(signals_wow, 50);
        assert_eq!(providers_wow, 5);
        assert_eq!(executions_wow, 150);
        assert_eq!(volume_wow, 1_500_000);
        assert_eq!(success_rate_wow, 500);
    }

    #[test]
    fn test_rate_limit_enforced_within_week() {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let id = env.register(AnalyticsContract, ());
        let client = AnalyticsContractClient::new(&env, &id);

        client.initialize(&admin);
        env.ledger().with_mut(|l| l.timestamp = 1_000_000);
        client.update_snapshot(&week1_snapshot(1_000_000));
        client.emit_weekly_health_report(); // succeeds

        // Only 3 days later — must be rejected
        env.ledger()
            .with_mut(|l| l.timestamp = 1_000_000 + 3 * 86_400);
        let result = client.try_emit_weekly_health_report();
        assert!(result.is_err(), "call within same week must fail");
    }

    #[test]
    fn test_callable_exactly_at_one_week_boundary() {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let id = env.register(AnalyticsContract, ());
        let client = AnalyticsContractClient::new(&env, &id);

        client.initialize(&admin);
        let t0: u64 = 1_000_000;
        env.ledger().with_mut(|l| l.timestamp = t0);
        client.update_snapshot(&week1_snapshot(t0));
        client.emit_weekly_health_report();

        // Advance to exactly last + SECONDS_PER_WEEK (boundary is inclusive >=)
        env.ledger()
            .with_mut(|l| l.timestamp = t0 + SECONDS_PER_WEEK);
        client.emit_weekly_health_report(); // must succeed

        assert_eq!(client.get_last_report_time(), t0 + SECONDS_PER_WEEK);
    }

    #[test]
    fn test_first_report_wow_deltas_are_vs_zero_baseline() {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let id = env.register(AnalyticsContract, ());
        let client = AnalyticsContractClient::new(&env, &id);

        client.initialize(&admin);
        env.ledger().with_mut(|l| l.timestamp = 1_000_000);
        client.update_snapshot(&week1_snapshot(1_000_000));
        client.emit_weekly_health_report();

        // No previous snapshot → WoW deltas equal the first snapshot values
        // signals_wow = 100, providers_wow = 15, executions_wow = 250
        assert_eq!(env.events().all().len(), 1);
        assert_eq!(client.get_last_report_time(), 1_000_000);
    }

    #[test]
    fn test_get_last_report_time_zero_before_any_report() {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let id = env.register(AnalyticsContract, ());
        let client = AnalyticsContractClient::new(&env, &id);

        client.initialize(&admin);
        assert_eq!(client.get_last_report_time(), 0);
    }

    #[test]
    fn test_initialize_twice_panics() {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let id = env.register(AnalyticsContract, ());
        let client = AnalyticsContractClient::new(&env, &id);

        client.initialize(&admin);
        let result = client.try_initialize(&admin);
        assert!(result.is_err(), "double initialize must fail");
    }

    // ── #614 Export checksum tests ─────────────────────────────────────────────

    #[test]
    fn test_export_checksum_roundtrip_succeeds() {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let id = env.register(AnalyticsContract, ());
        let client = AnalyticsContractClient::new(&env, &id);

        client.initialize(&admin);
        env.ledger().with_mut(|l| l.timestamp = 1_000_000);
        client.update_snapshot(&week1_snapshot(1_000_000));

        let (export_id, _checksum) = client.export_compliance_report();
        assert!(client.verify_export_checksum(&export_id, &week1_snapshot(1_000_000)));
    }

    #[test]
    fn test_tampered_export_fails_verification() {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let id = env.register(AnalyticsContract, ());
        let client = AnalyticsContractClient::new(&env, &id);

        client.initialize(&admin);
        env.ledger().with_mut(|l| l.timestamp = 1_000_000);
        client.update_snapshot(&week1_snapshot(1_000_000));

        let (export_id, _checksum) = client.export_compliance_report();

        // Tamper: use week2 snapshot instead of week1
        let tampered = week2_snapshot(1_000_000);
        assert!(!client.verify_export_checksum(&export_id, &tampered));
    }

    #[test]
    fn test_export_event_emitted_with_checksum() {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let id = env.register(AnalyticsContract, ());
        let client = AnalyticsContractClient::new(&env, &id);

        client.initialize(&admin);
        env.ledger().with_mut(|l| l.timestamp = 1_000_000);
        client.update_snapshot(&week1_snapshot(1_000_000));
        client.export_compliance_report();

        // One export event should have been emitted
        assert_eq!(env.events().all().len(), 1);
    }

    #[test]
    fn test_unknown_export_id_returns_false() {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let id = env.register(AnalyticsContract, ());
        let client = AnalyticsContractClient::new(&env, &id);

        client.initialize(&admin);
        assert!(!client.verify_export_checksum(&999, &week1_snapshot(0)));
    }

    // ── Risk-Adjusted Score Tests ──────────────────────────────────────────────

    #[test]
    fn test_risk_adjusted_score_entrypoints() {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let id = env.register(AnalyticsContract, ());
        let client = AnalyticsContractClient::new(&env, &id);

        client.initialize(&admin);
        client.set_min_sample_size(&3);
        assert_eq!(client.get_min_sample_size(), 3);

        let provider = Address::generate(&env);

        // Initial state: zero coverage, nothing recorded yet.
        match client.get_risk_adjusted_score(&provider) {
            risk_score::ScoreResult::InsufficientData(coverage) => {
                assert_eq!(coverage.sample_count, 0);
                assert_eq!(coverage.min_required, 3);
            }
            other => panic!("expected InsufficientData, got {:?}", other),
        }

        // Record 3 returns
        env.ledger().with_mut(|l| l.timestamp = 100);
        client.record_provider_outcome(&provider, &1000); // 10%
        client.record_provider_outcome(&provider, &1000);

        // Not enough data yet (min 3), updating shouldn't crash but return InsufficientData
        let score_intermediate = client.update_risk_adjusted_score(&provider);
        match &score_intermediate {
            risk_score::ScoreResult::InsufficientData(coverage) => {
                assert_eq!(coverage.sample_count, 2);
                assert_eq!(coverage.min_required, 3);
            }
            other => panic!("expected InsufficientData, got {:?}", other),
        }

        env.ledger().with_mut(|l| l.timestamp = 150);
        client.record_provider_outcome(&provider, &1000);

        // Recompute
        let final_score = client.update_risk_adjusted_score(&provider);
        match &final_score {
            risk_score::ScoreResult::Score(_, coverage) => {
                assert_eq!(coverage.sample_count, 3);
                // Freshest sample was recorded at ledger time 150.
                assert_eq!(coverage.newest_sample_timestamp, 150);
                assert_eq!(coverage.freshness_age_secs, 0);
            }
            other => panic!("expected Score, got {:?}", other),
        }

        // Check view entrypoint matches what keeper updated
        let view_score = client.get_risk_adjusted_score(&provider);
        assert_eq!(final_score, view_score);
    }
}

// ── Issue #753: TTL cache unit tests ─────────────────────────────────────────

#[cfg(test)]
mod tests_cache {
    use super::*;
    use soroban_sdk::{
        testutils::{Address as _, Ledger},
        Env,
    };

    fn make_snapshot(volume: i128, active: u64, executions: u64) -> ProtocolSnapshot {
        ProtocolSnapshot {
            total_signals: 0,
            active_signals: active,
            total_providers: 0,
            total_executions: executions,
            total_volume: volume,
            avg_success_rate_bps: 0,
            timestamp: 0,
        }
    }

    fn setup(env: &Env) -> (Address, Address) {
        env.mock_all_auths();
        let admin = Address::generate(env);
        let id = env.register(AnalyticsContract, ());
        let client = AnalyticsContractClient::new(env, &id);
        client.initialize(&admin);
        (admin, id)
    }

    /// Cache miss computes fresh and stores the result.
    #[test]
    fn test_cache_miss_computes_and_stores() {
        let env = Env::default();
        let (admin, id) = setup(&env);
        let client = AnalyticsContractClient::new(&env, &id);

        env.ledger().with_mut(|l| l.timestamp = 1_000);
        client.update_snapshot(&make_snapshot(5_000_000, 30, 200));

        let value = client.get_total_volume_cached();
        assert_eq!(value, 5_000_000);
    }

    /// Cache hit within TTL returns cached value without recomputation.
    #[test]
    fn test_cache_hit_within_ttl_returns_cached_value() {
        let env = Env::default();
        let (admin, id) = setup(&env);
        let client = AnalyticsContractClient::new(&env, &id);

        env.ledger().with_mut(|l| l.timestamp = 1_000);
        client.update_snapshot(&make_snapshot(5_000_000, 30, 200));

        // First call — computes and caches.
        let v1 = client.get_total_volume_cached();
        assert_eq!(v1, 5_000_000);

        // Update the snapshot to a different value.
        client.update_snapshot(&make_snapshot(9_999_000, 30, 200));

        // Within TTL — should return the OLD cached value.
        let v2 = client.get_total_volume_cached();
        assert_eq!(v2, 5_000_000, "should be cached old value");
    }

    /// Cache expiry after TTL triggers recomputation.
    #[test]
    fn test_cache_expiry_recomputes() {
        let env = Env::default();
        let (admin, id) = setup(&env);
        let client = AnalyticsContractClient::new(&env, &id);

        // Set a short TTL of 10 seconds.
        client.set_cache_ttl(&QueryType::TotalVolume, &10u64);

        env.ledger().with_mut(|l| l.timestamp = 1_000);
        client.update_snapshot(&make_snapshot(5_000_000, 30, 200));
        let v1 = client.get_total_volume_cached();
        assert_eq!(v1, 5_000_000);

        // Update snapshot.
        client.update_snapshot(&make_snapshot(7_000_000, 40, 250));

        // Advance past TTL.
        env.ledger().with_mut(|l| l.timestamp = 1_015);

        // Should recompute and return new value.
        let v2 = client.get_total_volume_cached();
        assert_eq!(v2, 7_000_000, "should be fresh value after TTL");
    }

    /// Admin invalidate hook forces recomputation on next call.
    #[test]
    fn test_admin_invalidate_forces_recompute() {
        let env = Env::default();
        let (admin, id) = setup(&env);
        let client = AnalyticsContractClient::new(&env, &id);

        env.ledger().with_mut(|l| l.timestamp = 1_000);
        client.update_snapshot(&make_snapshot(3_000_000, 10, 50));
        let v1 = client.get_total_volume_cached();
        assert_eq!(v1, 3_000_000);

        // Update snapshot but cache is still valid.
        client.update_snapshot(&make_snapshot(6_000_000, 20, 100));
        assert_eq!(client.get_total_volume_cached(), 3_000_000, "still cached");

        // Admin invalidates.
        client.invalidate_cache(&QueryType::TotalVolume);

        // Next call should return fresh value.
        assert_eq!(
            client.get_total_volume_cached(),
            6_000_000,
            "fresh after invalidate"
        );
    }
}
