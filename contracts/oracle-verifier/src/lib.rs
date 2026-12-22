//! Parashield Oracle Verifier
//!
//! Authorized oracle addresses submit real-world data (rainfall, flight status,
//! on-chain metrics). The contract stores submissions and exposes a
//! `verify_trigger` function used by the Claims Processor to determine whether
//! a policy's payout condition has been met.
//!
//! Design notes
//! ─────────────
//! - Multiple oracles can submit the same key; the contract computes a
//!   weight-based median for aggregation (oracle weight, not submission confidence).
//! - Only the admin can register/remove oracle addresses.
//! - Any oracle already registered for a (data_type) may submit data.
//! - Duplicate submissions from the same oracle overwrite the previous value.
// Address/state validation must fail with a typed contract error so callers
// can match on it programmatically, never with a raw panic! and a string
// message.
#![deny(clippy::panic)]
#![no_std]
extern crate alloc;

#[cfg_attr(feature = "library", allow(unused_imports))]
use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, panic_with_error, token, xdr::ToXdr,
    Address, Bytes, BytesN, Env, String, Symbol, SymbolStr, TryFromVal, Vec,
};

pub mod types;
pub use types::*;

// ─── Storage TTL ──────────────────────────────────────────────────────────────
// Shared protocol constants — single source of truth in parashield-common (issue #342).
use parashield_common::{
    ADMIN_TRANSFER_TIMELOCK, MAX_ORACLE_VERIFY_BATCH, TTL_EXTEND_TO, TTL_THRESHOLD,
};

/// Maximum number of registered oracles. Bounds the median aggregation loop and
/// the worst-case weighted sum (MAX_ORACLES * max_weight * max_value) so it
/// cannot overflow i128.
#[allow(dead_code)]
const MAX_ORACLES: u32 = 100;
/// Maximum number of registered oracles per key or data type (issue #727).
pub const MAX_ORACLES_PER_DATA_TYPE: u32 = 10;
/// Maximum number of data points stored per (data_type, key).
const MAX_DATA_POINTS: u32 = 100;

/// Maximum length, in bytes, of the `key` a submission may carry (issue #565).
///
/// Keys are `String`, which the host does not bound, so the limit has to be
/// enforced here (issue #992): a key is half of a persistent storage key
/// (`DataPoints(data_type, key)`). 64 bytes fits every key the backend
/// produces (e.g. `temperature:-90.000000,-180.000000:2026-12`) while keeping
/// the widest entry, `LastReadingTimestamp(data_type, key, oracle)`, inside
/// the network's 250-byte ledger-key limit. An unbounded key space is a storage-bloat
/// vector: every distinct key a registered oracle invents is a new persistent
/// entry the protocol pays rent on, and the oracles that would have to be
/// trusted to police it are exactly the ones feeding claims. The same check
/// also rejects the empty key, which would otherwise collapse every reading
/// for a data_type into one shared bucket that any oracle can overwrite.
const MAX_KEY_LEN: u32 = 64;

/// Default outlier-rejection threshold, expressed as a *multiplier* of the
/// median absolute deviation (MAD) in basis points: 10_000 = 1.0x the MAD,
/// so 50_000 = 5.0x the MAD. It is not a percentage of the value or of the
/// median. `filter_outliers` flags a submission once
/// `|value - median| * 10_000 > threshold * MAD`, i.e. once its distance from
/// the median exceeds 5.0x the MAD; a deviation of exactly 5.0x is kept.
///
/// 5.0x approximates the standard Iglewicz-Hoaglin modified z-score cutoff
/// of 3.5 (which is expressed in MAD-equivalent standard-deviation units via
/// a 0.6745 consistency constant: 3.5 / 0.6745 ≈ 5.19, rounded down for a
/// slightly more conservative default that keeps borderline genuine
/// variation in).
///
/// Renamed from `DEFAULT_OUTLIER_THRESHOLD_BPS` (issue #829) to state the
/// unit; the value and behavior are unchanged. The public
/// `OutlierConfig::threshold_bps` field and the `set_outlier_config`
/// parameter of the same name keep their names, since they are part of the
/// contract interface and of stored data.
const DEFAULT_OUTLIER_THRESHOLD_MULTIPLIER_BPS: u32 = 50_000;

/// Maximum absolute value for oracle data submissions (global fallback ceiling).
/// Lowered from 10^27 (issue #839) to 10^21 (1_000_000_000_000_000_000_000), which
/// matches the largest legitimate value across all supported data types at their scale:
/// - weather:   10,000 mm rainfall / 1000°C = 10^10 (DEFAULT_ORACLE_MAX_WEATHER)
/// - flight:    48h delay in seconds = 1.728 * 10^11 (DEFAULT_ORACLE_MAX_FLIGHT)
/// - disaster:  binary/magnitude = 10^8 (DEFAULT_ORACLE_MAX_DISASTER)
/// - health:    health metrics = 10^9 (DEFAULT_ORACLE_MAX_HEALTH)
/// - onchain:   on-chain balances / TVL = 10^21 (DEFAULT_ORACLE_MAX_ONCHAIN)
/// - defi:      DeFi protocol values / TVL = 10^21 (DEFAULT_ORACLE_MAX_DEFI, also matches
///   policy-engine's MAX_TRIGGER_THRESHOLD of 10^21)
///
/// Overflow headroom: with MAX_WEIGHT = 100_000 and MAX_DATA_POINTS = 100, the worst-case
/// weighted sum in aggregation is 10^21 * 100_000 * 100 = 10^28, which easily fits within
/// i128::MAX (~1.7014 * 10^38), leaving 10 orders of magnitude of safety headroom.
pub const MAX_DATA_VALUE: i128 = 1_000_000_000_000_000_000_000i128; // 10^21

// Compile-time check that worst-case weighted sum in aggregation cannot overflow i128 (issue #839)
const _: () = {
    let worst_case = MAX_DATA_VALUE * (100_000i128) * (100i128); // 10^28
    assert!(worst_case < i128::MAX);
};
/// Outlier filtering is skipped below this many eligible submissions —
/// with too few points neither the median nor the MAD used to judge
/// deviation is a meaningful reference, so filtering would be as likely to
/// discard a legitimate value as a bad one. Matches the minimum enforced by
/// set_outlier_config (issue #889).
const DEFAULT_OUTLIER_MIN_SAMPLE_SIZE: u32 = 3;

/// Default challenge period for stake withdrawals: 7 days in seconds (#681).
pub const DEFAULT_CHALLENGE_PERIOD: u64 = 7 * 24 * 60 * 60;

/// Default minimum number of seconds a single oracle must wait between
/// submissions for the same data_type, used when no admin override has been
/// set via `set_min_submit_interval`. Chosen well below any realistic
/// real-world observation cadence (rainfall, flight status, etc.) while still
/// bounding how much storage/instruction budget a single misbehaving oracle
/// can consume by flooding submissions.
const DEFAULT_MIN_SUBMIT_INTERVAL: u64 = 30;

// Default per-data-type range limits live in parashield-common so this
// contract and policy-engine share one registry (#1039). Admin can override
// them via set_data_type_range.

// ─── Storage keys ─────────────────────────────────────────────────────────────

#[contracttype]
enum StorageKey {
    Initialized,
    Admin,
    /// OracleEntry for (data_type, oracle_address)
    Oracle(Symbol, Address),
    /// Vec<OracleDataPoint> — all submissions for (data_type, key)
    DataPoints(Symbol, String),
    /// Vec<Address> — registered oracle addresses for a specific data_type
    OracleList(Symbol),
    /// Global minimum confidence threshold (u32)
    MinConfidence,
    MaxDataAge,
    PendingAdmin,
    /// Ledger timestamp (u64) at which the current `PendingAdmin` was set,
    /// used to enforce `ADMIN_TRANSFER_TIMELOCK` before `accept_admin`.
    PendingAdminSince,
    MinOracleCount,
    /// Minimum seconds between submissions from the same oracle for a given
    /// data_type (u64)
    MinSubmitInterval,
    /// Timestamp (u64) of an oracle's last accepted submission for a
    /// data_type — (data_type, oracle) → last submission time.
    /// Used by `oracle_offline` to track per-data-type oracle activity.
    LastSubmission(Symbol, Address),
    /// Monotonic guard: the latest reading-timestamp (u64) this oracle has
    /// published for a specific (data_type, key) stream. Any subsequent
    /// `submit_data` must carry a strictly greater `timestamp` or a stale
    /// reading could silently overwrite a fresher one (issue #775).
    LastReadingTimestamp(Symbol, String, Address),
    /// Token used for oracle stake deposits (Address). Unset = staking disabled.
    StakeToken,
    /// Minimum stake (i128) an oracle must hold for a data_type before
    /// `add_oracle` will register it. Defaults to 0 (disabled).
    MinStake,
    /// Amount of stake token (i128) currently deposited by an oracle for a
    /// given data_type — (data_type, oracle) → amount.
    OracleStakeAmt(Symbol, Address),
    /// Address slashed stake is transferred to. Unset = slashed stake is
    /// retained by the contract (effectively burned).
    SlashTreasury,
    /// Guardian addresses authorized to approve critical actions (Vec<Address>).
    Guardians,
    /// Number of guardian approvals required to execute a critical action
    /// (u32). 0 means guardian multisig is disabled (admin acts alone).
    GuardianThreshold,
    /// A pending, not-yet-executed contract upgrade awaiting guardian approvals.
    PendingUpgrade,
    /// A pending admin-transfer proposal awaiting guardian approvals.
    PendingAdminChange,
    /// OracleReputation for (data_type, oracle_address).
    Reputation(Symbol, Address),
    /// Per-data-type max data age override (u64 seconds). Falls back to the
    /// global `MaxDataAge` when unset. A flight-status feed goes stale in
    /// minutes while a monthly rainfall total is valid for weeks — one global
    /// number cannot serve both.
    DataTypeMaxAge(Symbol),
    /// Per-data-type max timestamp age override (u64 seconds). Falls back to
    /// the global `MaxTimestampAge` when unset. Flight delay data goes stale
    /// in minutes (should use 3600 = 1 hour) while weather data can be valid
    /// for days (should use 604800 = 7 days).
    DataTypeMaxTimestampAge(Symbol),
    /// Per-data-type aggregation method. Falls back to `WeightedMedian`.
    AggregationMethod(Symbol),
    /// Whether plaintext `submit_data`/`batch_submit_data` is refused for a
    /// data_type (bool). Off by default — an existing deployment keeps
    /// submitting plaintext until it opts a sensitive data_type in.
    EncryptionRequired(Symbol),
    /// Vec<EncryptedOracleDataPoint> — ciphertext submissions for
    /// (data_type, key), stored separately from plaintext `DataPoints` since
    /// they are never aggregated or compared on-chain.
    EncryptedDataPoints(Symbol, String),
    /// Maximum age (in seconds) for oracle submission timestamps to be accepted.
    /// Submissions older than `now - MaxTimestampAge` are rejected. Defaults to
    /// 90 days. Admin-configurable via `set_max_timestamp_age`.
    MaxTimestampAge,
    /// Maximum number of seconds into the future a submission timestamp may be.
    /// Protects against submissions with clocks far ahead of the ledger.
    /// Defaults to 60 seconds. Admin-configurable via `set_timestamp_future_buffer`.
    TimestampFutureBuffer,
    /// Per-data-type minimum oracle participation count for valid aggregation
    /// (u32). Falls back to the global `MinOracleCount` when unset. A data
    /// type with high-value triggers may require more independent submissions
    /// before the aggregation is considered valid.
    DataTypeMinOracleCount(Symbol),
    /// Per-product consensus threshold configuration (ConsensusThreshold).
    /// Specifies different oracle agreement levels for different data types/products.
    ConsensusThreshold(Symbol),
    /// Per-data-type outlier-detection configuration (OutlierConfig). Falls
    /// back to disabled when unset, so an existing data type's aggregation
    /// does not change until an admin opts it in.
    OutlierConfig(Symbol),
    /// Cross-validation rule between two data types — (source, target) → CrossValidationRule.
    CrossValidationRule(Symbol, Symbol),
    /// List of target data types that a source data type has cross-validation rules for.
    CrossValidationTargets(Symbol),
    /// Geographic weighting multiplier in basis points for (data_type, oracle, region).
    GeoWeight(Symbol, Address, Symbol),
    /// Whether a data_type is paused (bool). Unset = active. This is the
    /// per-data-source circuit breaker: `pause_data_type` / `resume_data_type`
    /// trip and reset it, and `get_breaker_state` (#1050) reports it.
    DataTypePaused(Symbol),
    /// Number of consecutive stale submissions for an oracle/data type.
    StaleCount(Symbol, Address),
    /// Consecutive stale submissions required before penalties apply (global default).
    StaleThreshold,
    /// Per-data-type override for stale threshold (u32). Falls back to global
    /// `StaleThreshold` when unset. Different data types may need different
    /// staleness tolerances (e.g., flight data vs rainfall data).
    DataTypeStaleThreshold(Symbol),
    /// Stake amount slashed after the stale threshold is reached.
    StaleSlashAmount,
    /// Reputation points removed after the stale threshold is reached.
    StaleReputationPenalty,
    /// Seconds an oracle may go without submitting before it is treated as
    /// offline (u64). 0 or unset = offline detection disabled.
    OracleInactivityLimit,
    /// Per-data-type value range limits (min, max) as (i128, i128).
    /// Validates submissions against data-type-specific bounds to prevent
    /// overflow in calculations specific to that data type.
    DataTypeRange(Symbol),
    /// Challenge period in seconds before stake withdrawal can be executed (u64).
    ChallengePeriod,
    /// Pending stake withdrawal request for (data_type, oracle).
    StakeWithdrawalReq(Symbol, Address),
    /// Timestamp (u64) of an oracle's last accepted submission for a specific
    /// (data_type, key) stream — used to enforce `MinSubmitInterval` per stream
    /// rather than across all keys of a data_type (issue #834).
    LastKeySubmission(Symbol, String, Address),
    /// Expected maximum silence window (seconds) before withholding data incurs
    /// a missed-slot penalty (#1000). 0 or unset = disabled.
    HeartbeatInterval,
    /// Optional stake slash for missed heartbeat slots; falls back to `StaleSlashAmount`.
    HeartbeatSlashAmount,
    /// Optional reputation penalty for missed heartbeat slots; falls back to `StaleReputationPenalty`.
    HeartbeatReputationPenalty,
    /// Registration timestamp (u64) for `(data_type, oracle)` so newly registered
    /// oracles cannot evade missed-slot penalties by never submitting.
    OracleRegisteredAt(Symbol, Address),
    /// Ledger timestamp when a missed-slot penalty was last applied for `(data_type, oracle)`.
    LastHeartbeatPenalty(Symbol, Address),
}

// ─── Errors ───────────────────────────────────────────────────────────────────

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum Error {
    AlreadyInitialized = 1,
    NotInitialized = 2,
    Unauthorized = 3,
    OracleNotRegistered = 4,
    OracleAlreadyExists = 5,
    NoDataAvailable = 6,
    InvalidConfidence = 7,
    InvalidWeight = 8,
    StaleData = 9,
    TooManyOracles = 10,
    InvalidTimestamp = 11,
    InvalidAddress = 12,
    RateLimited = 13,
    InsufficientStake = 14,
    StakeTokenNotSet = 15,
    NoStake = 16,
    InvalidStakeAmount = 17,
    OracleStillActive = 18,
    NotGuardian = 19,
    AlreadyApprovedAction = 20,
    NoPendingUpgrade = 21,
    InvalidThreshold = 22,
    AdminTimelockNotExpired = 23,
    InvalidMaxAge = 24,
    EncryptionRequiredForType = 25,
    TimestampOutOfRange = 26,
    InvalidOutlierConfig = 27,
    InvalidInput = 28,
    CrossValidationFailed = 29,
    /// An admin transfer was proposed while another one is still pending,
    /// which would reset the transfer timelock (issue #457).
    AdminTransferPending = 30,
    /// A `data_type` was empty or longer than 32 bytes (#502), or a `key` was
    /// empty or longer than `MAX_KEY_LEN` bytes (#565, #992).
    InvalidSymbolLength = 31,
    /// The data_type is paused: submissions and trigger checks are refused.
    DataTypePaused = 32,
    /// Challenge period has not elapsed yet (#681).
    ChallengePeriodNotElapsed = 33,
    /// No stake withdrawal request was found (#681).
    NoStakeWithdrawalRequest = 34,
    /// Stake withdrawal has already been requested (#681).
    WithdrawalAlreadyRequested = 35,
    /// Oracle reputation score is out of bounds (0-1000 bps) (issue #749).
    InvalidReputation = 36,
    /// A submission arrived with a timestamp older than or equal to the most
    /// recent reading this oracle already published for the same (data_type,
    /// key) tuple. Readings for a single stream must advance monotonically or
    /// a stale reading can overwrite a fresher one (issue #775).
    StaleReadingTimestamp = 37,
    /// More than `MAX_ORACLE_VERIFY_BATCH` queries in one batch (issue #982).
    BatchTooLarge = 38,
}

// ─── Contract ─────────────────────────────────────────────────────────────────

#[contract]
pub struct OracleVerifier;

#[contractimpl]
impl OracleVerifier {
    // ── Lifecycle ────────────────────────────────────────────────────────────

    /// One-time initialisation. Caller becomes admin.
    pub fn initialize(env: Env, admin: Address) {
        if env.storage().instance().has(&StorageKey::Initialized) {
            panic_with_error!(&env, Error::AlreadyInitialized);
        }

        Self::validate_stellar_address(&env, &admin);
        admin.require_auth();

        env.storage()
            .instance()
            .set(&StorageKey::Initialized, &true);
        env.storage().instance().set(&StorageKey::Admin, &admin);

        env.events().publish(
            (Symbol::new(&env, "initialized"),),
            Initialized {
                admin: admin.clone(),
            },
        );
    }

    // ── Oracle Management (admin only) ───────────────────────────────────────

    /// Register an oracle address for a given data type with a relative weight.
    /// `weight` must be in `1..=MAX_WEIGHT` (`MAX_WEIGHT = 100_000`, inclusive);
    /// values outside this range panic with `Error::InvalidWeight`.
    /// Higher-weight oracles contribute more to the median.
    pub fn add_oracle(env: Env, admin: Address, oracle: Address, data_type: Symbol, weight: u32) {
        Self::require_admin(&env, &admin);
        Self::validate_contract_address(&env, &oracle);
        // SECURITY FIX: Enforce maximum weight bounds to prevent oracle domination
        const MAX_WEIGHT: u32 = 100_000;
        if weight == 0 || weight > MAX_WEIGHT {
            panic_with_error!(&env, Error::InvalidWeight);
        }
        // Validate data_type Symbol length (#502)
        Self::validate_symbol_len(&env, &data_type);

        // SECURITY FIX: Check if oracle is already registered for this data type.
        // This prevents duplicate registrations which could cause issues with
        // oracle list management and aggregation calculations.
        let key = StorageKey::Oracle(data_type.clone(), oracle.clone());
        if env.storage().persistent().has(&key) {
            panic_with_error!(&env, Error::OracleAlreadyExists);
        }

        // Sybil detection: Track which addresses control each oracle to prevent
        // the same entity from registering multiple oracles for the same data type.
        // This is a simplified check — in production, you'd likely require external
        // identity verification or proof-of-humanity, but checking for concentrated
        // control is a basic safeguard.
        //
        // For now, we check if this oracle's account controller already manages
        // too many oracles for this data type. A simple limit of 1 oracle per
        // entity per data type prevents basic Sybil attacks.
        //
        // issue #811: read OracleList once and reuse for both the count check and the push.
        let mut list: Vec<Address> = env
            .storage()
            .instance()
            .get(&StorageKey::OracleList(data_type.clone()))
            .unwrap_or_else(|| Vec::new(&env));

        // Count how many oracles are already registered for this data_type (issue #727).
        // Limit to MAX_ORACLES_PER_DATA_TYPE to prevent Sybil attacks and oracle domination.
        let oracle_count = list.len();
        if oracle_count >= MAX_ORACLES_PER_DATA_TYPE {
            panic_with_error!(&env, Error::TooManyOracles);
        }

        // Enforce a minimum economic stake so oracles have skin in the game (issue #721).
        // Reject zero-stake registration when minimum stake is enforced.
        let min_stake: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::MinStake)
            .unwrap_or(0);
        if min_stake > 0 {
            let staked: i128 = env
                .storage()
                .persistent()
                .get(&StorageKey::OracleStakeAmt(
                    data_type.clone(),
                    oracle.clone(),
                ))
                .unwrap_or(0);
            if staked <= 0 || staked < min_stake {
                panic_with_error!(&env, Error::InsufficientStake);
            }
        }
        let entry = OracleEntry {
            oracle: oracle.clone(),
            data_type: data_type.clone(),
            weight,
            active: true,
        };
        env.storage().persistent().set(&key, &entry);
        env.storage()
            .persistent()
            .extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);

        // Reuse the list already read above — no second storage read (issue #811).
        let mut already_present = false;
        for i in 0..list.len() {
            if list.get_unchecked(i) == oracle {
                already_present = true;
                break;
            }
        }
        if !already_present {
            if list.len() >= MAX_ORACLES {
                panic_with_error!(&env, Error::TooManyOracles);
            }
            list.push_back(oracle.clone());
            env.storage()
                .instance()
                .set(&StorageKey::OracleList(data_type.clone()), &list);
        }

        let reg_key = StorageKey::OracleRegisteredAt(data_type.clone(), oracle.clone());
        let reg_ts = env.ledger().timestamp();
        env.storage().persistent().set(&reg_key, &reg_ts);
        env.storage()
            .persistent()
            .extend_ttl(&reg_key, TTL_THRESHOLD, TTL_EXTEND_TO);

        env.events().publish(
            (Symbol::new(&env, "oracle_added"),),
            OracleAdded {
                oracle,
                data_type,
                weight,
            },
        );
    }

    /// Update the relative weight of an existing oracle registration.
    /// `weight` must be in `1..=MAX_WEIGHT` (`MAX_WEIGHT = 100_000`, inclusive);
    /// values outside this range panic with `Error::InvalidWeight`.
    /// Use `add_oracle` only for new registrations.
    pub fn update_oracle_weight(
        env: Env,
        admin: Address,
        oracle: Address,
        data_type: Symbol,
        weight: u32,
    ) {
        Self::require_admin(&env, &admin);
        Self::validate_symbol_len(&env, &data_type);
        // SECURITY FIX: Add maximum weight bounds to prevent one oracle from dominating
        // the weighted median calculation. Weight must be between 1 and 100,000.
        // This ensures no single oracle can have disproportionate influence.
        const MAX_WEIGHT: u32 = 100_000;
        if weight == 0 || weight > MAX_WEIGHT {
            panic_with_error!(&env, Error::InvalidWeight);
        }

        let key = StorageKey::Oracle(data_type, oracle);
        let mut entry: OracleEntry = env
            .storage()
            .persistent()
            .get(&key)
            .unwrap_or_else(|| panic_with_error!(&env, Error::OracleNotRegistered));
        entry.weight = weight;
        env.storage().persistent().set(&key, &entry);
        env.storage()
            .persistent()
            .extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
    }

    /// Remove an oracle registration for `data_type` (hard delete).
    ///
    /// The `OracleEntry` and the oracle's `LastSubmission` marker are deleted
    /// from persistent storage and the oracle is pruned from the data type's
    /// oracle list, so frequent oracle rotation does not grow storage without
    /// bound. Every aggregation path already treats a missing entry exactly
    /// like an inactive one, so readings the oracle submitted earlier are
    /// retained but no longer counted.
    ///
    /// Deliberately kept: the oracle's stake (`OracleStakeAmt`) and any
    /// pending withdrawal request, so it can still withdraw through the normal
    /// challenge period, and its `Reputation`, so re-registering cannot be
    /// used to reset a bad track record.
    ///
    /// Also works on an entry that was already deactivated by slashing or
    /// offline detection, which lets the admin purge those entries too.
    /// Panics with `OracleNotRegistered` if no entry exists.
    pub fn remove_oracle(env: Env, admin: Address, oracle: Address, data_type: Symbol) {
        Self::require_admin(&env, &admin);
        Self::delete_oracle(&env, &data_type, &oracle);

        env.events().publish(
            (Symbol::new(&env, "oracle_removed"),),
            OracleRemoved { oracle, data_type },
        );
    }

    /// Admin-only: refuse submissions and trigger checks for one data_type.
    pub fn pause_data_type(env: Env, admin: Address, data_type: Symbol) {
        Self::require_admin(&env, &admin);
        env.storage()
            .instance()
            .set(&StorageKey::DataTypePaused(data_type.clone()), &true);
        env.events()
            .publish((Symbol::new(&env, "data_type_paused"),), data_type);
    }

    /// Admin-only: lift a `pause_data_type`.
    pub fn resume_data_type(env: Env, admin: Address, data_type: Symbol) {
        Self::require_admin(&env, &admin);
        env.storage()
            .instance()
            .set(&StorageKey::DataTypePaused(data_type.clone()), &false);
        env.events()
            .publish((Symbol::new(&env, "data_type_resumed"),), data_type);
    }

    /// Whether `data_type` is currently paused.
    pub fn is_data_type_paused(env: Env, data_type: Symbol) -> bool {
        env.storage()
            .instance()
            .get(&StorageKey::DataTypePaused(data_type))
            .unwrap_or(false)
    }

    /// Read-only view of the per-data-source circuit breaker (#1050).
    ///
    /// `pause_data_type` / `resume_data_type` are the breaker's trip/reset
    /// controls, keyed per data source (data_type); this returns its current
    /// state for a given source so off-chain monitoring can poll one typed
    /// view instead of calling `is_data_type_paused` and re-attaching the
    /// data_type itself. Equivalent to
    /// `BreakerState { data_type, tripped: is_data_type_paused(data_type) }`.
    pub fn get_breaker_state(env: Env, data_type: Symbol) -> BreakerState {
        let tripped = Self::is_data_type_paused(env.clone(), data_type.clone());
        BreakerState { data_type, tripped }
    }

    // ── Offline detection (issue #513) ───────────────────────────────────────

    /// Admin-only: set how long (seconds) an oracle may go without submitting
    /// before it is treated as offline. 0 disables offline detection, which is
    /// the default so existing deployments keep their behaviour until opted in.
    ///
    /// An offline oracle is ignored by every aggregation and trigger check,
    /// and `deactivate_inactive_oracles` persists the deactivation.
    pub fn set_oracle_inactivity_limit(env: Env, admin: Address, seconds: u64) {
        Self::require_admin(&env, &admin);
        env.storage()
            .instance()
            .set(&StorageKey::OracleInactivityLimit, &seconds);
        env.events().publish(
            (Symbol::new(&env, "oracle_inactivity_limit_updated"),),
            seconds,
        );
    }

    /// Configured inactivity limit in seconds (0 = disabled).
    pub fn get_oracle_inactivity_limit(env: Env) -> u64 {
        Self::inactivity_limit(&env)
    }

    /// Whether `oracle` has gone silent for longer than the inactivity limit.
    /// An oracle that has never submitted, or any oracle while the limit is
    /// disabled, is not considered offline.
    pub fn is_oracle_offline(env: Env, oracle: Address, data_type: Symbol) -> bool {
        Self::oracle_offline(&env, &data_type, &oracle)
    }

    /// Permissionless: deactivate every oracle of `data_type` that has been
    /// offline longer than the inactivity limit, and return their addresses.
    ///
    /// Deactivated oracles are removed from the data_type's oracle list like
    /// `remove_oracle`; the admin can re-register them with `add_oracle`.
    pub fn deactivate_inactive_oracles(env: Env, data_type: Symbol) -> Vec<Address> {
        let list: Vec<Address> = env
            .storage()
            .instance()
            .get(&StorageKey::OracleList(data_type.clone()))
            .unwrap_or_else(|| Vec::new(&env));
        // issue #810: collect offline oracles first, then deactivate after the
        // loop so deactivate_oracle's mutation of OracleList does not interfere
        // with the iteration over the snapshot.
        let mut to_deactivate: Vec<Address> = Vec::new(&env);
        for oracle in list.iter() {
            if Self::oracle_offline(&env, &data_type, &oracle) {
                to_deactivate.push_back(oracle);
            }
        }
        let mut deactivated: Vec<Address> = Vec::new(&env);
        let interval = Self::heartbeat_interval_secs(&env);
        for oracle in to_deactivate.iter() {
            if interval > 0 {
                let _ = Self::apply_missed_slot_penalty_inner(&env, &data_type, &oracle);
            }
            Self::deactivate_oracle(&env, &data_type, &oracle);
            env.events().publish(
                (Symbol::new(&env, "oracle_auto_deactivated"),),
                OracleRemoved {
                    oracle: oracle.clone(),
                    data_type: data_type.clone(),
                },
            );
            deactivated.push_back(oracle);
        }
        deactivated
    }

    // ── Contract Settings (admin only) ───────────────────────────────────────

    /// Set the global minimum confidence threshold for oracle data.
    pub fn set_min_confidence(env: Env, admin: Address, threshold: u32) {
        Self::require_admin(&env, &admin);
        if threshold > 100 {
            panic_with_error!(&env, Error::InvalidConfidence);
        }
        env.storage()
            .instance()
            .set(&StorageKey::MinConfidence, &threshold);
        env.events().publish(
            (Symbol::new(&env, "min_confidence_updated"),),
            MinConfidenceUpdated { threshold },
        );
    }

    /// Set the maximum data age in seconds.
    pub fn set_max_data_age(env: Env, admin: Address, max_age: u64) {
        Self::require_admin(&env, &admin);
        env.storage()
            .instance()
            .set(&StorageKey::MaxDataAge, &max_age);
        env.events().publish(
            (Symbol::new(&env, "max_data_age_updated"),),
            MaxDataAgeUpdated { max_age },
        );
    }

    /// Set the maximum acceptable age for oracle submission timestamps (in seconds).
    /// Submissions with timestamps older than `now - max_timestamp_age` are rejected.
    /// Defaults to 90 days (7,776,000 seconds). Admin-only.
    pub fn set_max_timestamp_age(env: Env, admin: Address, max_timestamp_age: u64) {
        Self::require_admin(&env, &admin);
        env.storage()
            .instance()
            .set(&StorageKey::MaxTimestampAge, &max_timestamp_age);
        env.events().publish(
            (Symbol::new(&env, "max_timestamp_age_updated"),),
            MaxTimestampAgeUpdated { max_timestamp_age },
        );
    }

    /// Return the configured max timestamp age (defaults to 90 days).
    pub fn get_max_timestamp_age(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&StorageKey::MaxTimestampAge)
            .unwrap_or(90 * 24 * 60 * 60)
    }

    /// Set per-data-type max timestamp age override. When set, submissions for
    /// this data_type use this value instead of the global MaxTimestampAge.
    /// Use tighter limits for time-sensitive data (flight: 3600 = 1 hour,
    /// weather: 604800 = 7 days) to prevent stale data from being accepted.
    /// Set to 0 to remove the override and fall back to the global value.
    pub fn set_data_type_max_timestamp_age(
        env: Env,
        admin: Address,
        data_type: Symbol,
        max_timestamp_age: u64,
    ) {
        Self::require_admin(&env, &admin);

        if max_timestamp_age == 0 {
            env.storage()
                .instance()
                .remove(&StorageKey::DataTypeMaxTimestampAge(data_type.clone()));
        } else {
            env.storage().instance().set(
                &StorageKey::DataTypeMaxTimestampAge(data_type.clone()),
                &max_timestamp_age,
            );
        }

        env.events().publish(
            (Symbol::new(&env, "dt_max_timestamp_age_updated"),),
            DataTypeMaxTimestampAgeUpdated {
                data_type,
                max_timestamp_age,
            },
        );
    }

    /// Get the effective max timestamp age for a data_type (per-type override
    /// if set, otherwise global MaxTimestampAge).
    pub fn get_data_type_max_timestamp_age(env: Env, data_type: Symbol) -> u64 {
        Self::effective_max_timestamp_age(&env, &data_type)
    }

    /// Set the maximum number of seconds a submission timestamp may be ahead of
    /// the ledger. Protects against oracles with clocks far ahead of reality.
    /// Defaults to 60 seconds. Admin-only.
    pub fn set_timestamp_future_buffer(env: Env, admin: Address, seconds: u64) {
        Self::require_admin(&env, &admin);
        env.storage()
            .instance()
            .set(&StorageKey::TimestampFutureBuffer, &seconds);
        env.events().publish(
            (Symbol::new(&env, "timestamp_future_buffer_updated"),),
            TimestampFutureBufferUpdated { seconds },
        );
    }

    /// Return the configured future buffer (defaults to 60 seconds).
    pub fn get_timestamp_future_buffer(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&StorageKey::TimestampFutureBuffer)
            .unwrap_or(60)
    }

    /// Propose a new admin. Only the current admin can call this.
    ///
    /// If a guardian threshold > 0 is configured (`set_guardians`), this does
    /// not activate the proposal immediately — it requires `threshold`
    /// guardians to call `approve_admin_change` first, guarding this
    /// takeover-capable operation against a single compromised admin key.
    /// With no guardians configured (default), behavior is unchanged.
    ///
    /// Panics with `AdminTransferPending` while a transfer is already armed:
    /// re-proposing over an armed transfer would rewrite `PendingAdminSince`
    /// and reset the `ADMIN_TRANSFER_TIMELOCK` (issue #457).
    pub fn propose_new_admin(env: Env, admin: Address, new_admin: Address) {
        Self::require_admin(&env, &admin);
        Self::validate_stellar_address(&env, &new_admin);

        // Issue #457: reject a fresh proposal while one is already pending —
        // the armed transfer must complete (be accepted) before another can
        // be made, so the timelock clock can never be reset by re-proposing.
        // Read as `Option<Address>` because `accept_admin` below clears the
        // slot by writing `None` rather than removing the key.
        let pending: Option<Address> = env
            .storage()
            .instance()
            .get(&StorageKey::PendingAdmin)
            .unwrap_or(None);
        if pending.is_some() {
            panic_with_error!(&env, Error::AdminTransferPending);
        }
        if env
            .storage()
            .instance()
            .has(&StorageKey::PendingAdminChange)
        {
            panic_with_error!(&env, Error::AdminTransferPending);
        }
        let threshold: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::GuardianThreshold)
            .unwrap_or(0);
        if threshold == 0 {
            env.storage()
                .instance()
                .set(&StorageKey::PendingAdmin, &new_admin);
            env.storage()
                .instance()
                .set(&StorageKey::PendingAdminSince, &env.ledger().timestamp());
            return;
        }

        let pending = PendingAdminChange {
            new_admin,
            approvals: Vec::new(&env),
        };
        env.storage()
            .instance()
            .set(&StorageKey::PendingAdminChange, &pending);
    }

    /// Guardian approval for a pending admin-change proposal. Once enough
    /// guardians have approved (>= threshold), the change is activated —
    /// `new_admin` must then still call `accept_admin` to take effect.
    pub fn approve_admin_change(env: Env, guardian: Address, new_admin: Address) {
        guardian.require_auth();

        let guardians: Vec<Address> = env
            .storage()
            .instance()
            .get(&StorageKey::Guardians)
            .unwrap_or_else(|| Vec::new(&env));
        let mut is_guardian = false;
        for g in guardians.iter() {
            if g == guardian {
                is_guardian = true;
                break;
            }
        }
        if !is_guardian {
            panic_with_error!(&env, Error::NotGuardian);
        }

        let mut pending: PendingAdminChange = env
            .storage()
            .instance()
            .get(&StorageKey::PendingAdminChange)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NoPendingUpgrade));
        if pending.new_admin != new_admin {
            panic_with_error!(&env, Error::NoPendingUpgrade);
        }
        for a in pending.approvals.iter() {
            if a == guardian {
                panic_with_error!(&env, Error::AlreadyApprovedAction);
            }
        }
        pending.approvals.push_back(guardian);

        let threshold: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::GuardianThreshold)
            .unwrap_or(0);

        if pending.approvals.len() >= threshold {
            env.storage()
                .instance()
                .remove(&StorageKey::PendingAdminChange);
            env.storage()
                .instance()
                .set(&StorageKey::PendingAdmin, &new_admin);
            // Issue #457: arm the timelock at most once per transfer — never
            // overwrite an already-armed `PendingAdminSince`, or the
            // `ADMIN_TRANSFER_TIMELOCK` would restart from this later moment.
            if !env.storage().instance().has(&StorageKey::PendingAdminSince) {
                env.storage()
                    .instance()
                    .set(&StorageKey::PendingAdminSince, &env.ledger().timestamp());
            }
        } else {
            env.storage()
                .instance()
                .set(&StorageKey::PendingAdminChange, &pending);
        }
    }

    /// Accept the proposed admin. Only the proposed admin can call this.
    pub fn accept_admin(env: Env, admin: Address) {
        // Correct way to read an Optional field from Soroban instance storage
        let pending_admin_opt: Option<Address> = env
            .storage()
            .instance()
            .get(&StorageKey::PendingAdmin)
            .unwrap_or(None); // If key doesn't exist, evaluates to None

        let pending_admin = match pending_admin_opt {
            Some(addr) => addr,
            None => panic_with_error!(&env, Error::Unauthorized),
        };

        if admin != pending_admin {
            panic_with_error!(&env, Error::Unauthorized);
        }

        admin.require_auth();

        if !env.storage().instance().has(&StorageKey::Initialized) {
            panic_with_error!(&env, Error::NotInitialized);
        }

        // Enforce the admin-rotation timelock (issue #356).
        let since: u64 = env
            .storage()
            .instance()
            .get(&StorageKey::PendingAdminSince)
            .unwrap_or(0);
        if env.ledger().timestamp() < since.saturating_add(ADMIN_TRANSFER_TIMELOCK) {
            panic_with_error!(&env, Error::AdminTimelockNotExpired);
        }

        env.storage().instance().set(&StorageKey::Admin, &admin);

        // Clear the slot explicitly using a clean None type hint
        let no_pending: Option<Address> = None;
        env.storage()
            .instance()
            .set(&StorageKey::PendingAdmin, &no_pending);
        env.storage()
            .instance()
            .remove(&StorageKey::PendingAdminSince);

        env.events().publish(
            (Symbol::new(&env, "admin_updated"),),
            AdminUpdated { new_admin: admin },
        );
    }

    /// Get the maximum data age in seconds (defaults to 7 days = 604,800 seconds).
    pub fn get_max_data_age(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&StorageKey::MaxDataAge)
            .unwrap_or(604_800)
    }

    /// Set a max-data-age override for a single data type, in seconds.
    ///
    /// Freshness is not one number. A flight-status feed is worthless minutes
    /// after the gate closes; a monthly rainfall total stays valid for weeks.
    /// A single global `max_data_age` has to be loose enough for the slowest
    /// feed, which leaves the fastest one accepting data long past the point
    /// it describes reality.
    ///
    /// Pass `max_age = 0` to clear the override and fall back to the global
    /// value.
    pub fn set_data_type_max_age(env: Env, admin: Address, data_type: Symbol, max_age: u64) {
        Self::require_admin(&env, &admin);

        if max_age == 0 {
            env.storage()
                .instance()
                .remove(&StorageKey::DataTypeMaxAge(data_type.clone()));
        } else {
            env.storage()
                .instance()
                .set(&StorageKey::DataTypeMaxAge(data_type.clone()), &max_age);
        }

        env.events().publish(
            (Symbol::new(&env, "dt_max_age_updated"),),
            DataTypeMaxAgeUpdated { data_type, max_age },
        );
    }

    /// The max data age actually applied to a data type: the per-type override
    /// when one is set, otherwise the global value.
    pub fn get_data_type_max_age(env: Env, data_type: Symbol) -> u64 {
        Self::effective_max_age(&env, &data_type)
    }

    /// Choose how submissions for a data type are combined into one value.
    ///
    /// Defaults to [`AggregationMethod::WeightedMedian`], which is the safe
    /// choice against a minority of bad or adversarial oracles. Switch to an
    /// average only for feeds where every reporter is trusted and small
    /// genuine variations should be reflected rather than discarded.
    pub fn set_aggregation_method(
        env: Env,
        admin: Address,
        data_type: Symbol,
        method: AggregationMethod,
    ) {
        Self::require_admin(&env, &admin);

        env.storage()
            .instance()
            .set(&StorageKey::AggregationMethod(data_type.clone()), &method);

        env.events().publish(
            (Symbol::new(&env, "agg_method_updated"),),
            AggregationMethodUpdated { data_type, method },
        );
    }

    /// The aggregation method applied to a data type (default: weighted median).
    pub fn get_aggregation_method(env: Env, data_type: Symbol) -> AggregationMethod {
        Self::effective_aggregation_method(&env, &data_type)
    }

    /// Configure outlier rejection for a data type, applied before
    /// aggregation regardless of `AggregationMethod` (issue #383).
    ///
    /// `WeightedMedian` already resists a minority of outliers by
    /// construction, but `Mean`/`WeightedAverage`/`TimeWeightedAverage`
    /// have no such protection, and even a median can still be dragged if
    /// close to half the submissions for a key are bad. This runs as a
    /// preprocessing step ahead of whichever method is configured.
    ///
    /// `threshold_bps` is a multiplier of the median absolute deviation
    /// (MAD) in basis points — 10_000 = 1.0x the MAD, 50_000 = 5.0x (the
    /// default) — see [`OutlierConfig`]. `min_sample_size` must be at least 3;
    /// below that, neither a median nor a MAD is a meaningful reference to
    /// judge deviation against.
    pub fn set_outlier_config(
        env: Env,
        admin: Address,
        data_type: Symbol,
        enabled: bool,
        threshold_bps: u32,
        min_sample_size: u32,
    ) {
        Self::require_admin(&env, &admin);
        if threshold_bps == 0 || min_sample_size < 3 {
            panic_with_error!(&env, Error::InvalidOutlierConfig);
        }

        env.storage().instance().set(
            &StorageKey::OutlierConfig(data_type.clone()),
            &OutlierConfig {
                enabled,
                threshold_bps,
                min_sample_size,
            },
        );

        env.events().publish(
            (Symbol::new(&env, "outlier_config_updated"),),
            OutlierConfigUpdated {
                data_type,
                enabled,
                threshold_bps,
                min_sample_size,
            },
        );
    }

    /// The outlier-rejection configuration applied to a data type. Disabled
    /// with the compiled-in defaults until an admin calls
    /// `set_outlier_config`.
    pub fn get_outlier_config(env: Env, data_type: Symbol) -> OutlierConfig {
        Self::effective_outlier_config(&env, &data_type)
    }

    /// Admin-only: set per-data-type value range limits.
    /// Extreme values can cause overflow in aggregation calculations.
    /// Use this to enforce realistic bounds for specific data types.
    ///
    /// `min` and `max` are absolute value bounds in 7-decimal fixed point.
    /// Values submitted outside this range will be rejected with InvalidInput.
    ///
    /// Always stores the given range, including `[0, 0]` — a legitimate
    /// range for binary and disaster data types where only a reading of 0 is
    /// acceptable (issue #831). Earlier versions treated `[0, 0]` as a
    /// "clear the override" sentinel; use `clear_data_type_range` for that.
    pub fn set_data_type_range(env: Env, admin: Address, data_type: Symbol, min: i128, max: i128) {
        Self::require_admin(&env, &admin);

        // Validate the range makes sense
        if min < 0 || max < 0 {
            panic_with_error!(&env, Error::InvalidInput);
        }
        if min > max {
            panic_with_error!(&env, Error::InvalidInput);
        }
        if max > MAX_DATA_VALUE {
            panic_with_error!(&env, Error::InvalidInput);
        }

        let range_key = StorageKey::DataTypeRange(data_type.clone());

        // No sentinel values: `[0, 0]` is stored as a real range (issue #831).
        // Clearing is done explicitly via `clear_data_type_range`.
        env.storage().persistent().set(&range_key, &(min, max));
        env.storage()
            .persistent()
            .extend_ttl(&range_key, TTL_THRESHOLD, TTL_EXTEND_TO);

        env.events().publish(
            (Symbol::new(&env, "data_type_range_updated"),),
            (data_type, min, max),
        );
    }

    /// Admin-only: remove the per-data-type range override set by
    /// `set_data_type_range`, so submissions for `data_type` fall back to
    /// the compiled-in default bound for that data type name (or
    /// `MAX_DATA_VALUE` for unknown names) (issue #831).
    ///
    /// Idempotent: clearing a data type that has no override is a clean
    /// no-op — no error, no state change and no event — mirroring how the
    /// other per-data-type overrides (`set_data_type_max_age(0)`,
    /// `set_data_type_min_oracle_count(0)`) silently fall back to defaults.
    /// The `data_type_range_cleared` event is emitted only when an
    /// override was actually removed.
    pub fn clear_data_type_range(env: Env, admin: Address, data_type: Symbol) {
        Self::require_admin(&env, &admin);

        let range_key = StorageKey::DataTypeRange(data_type.clone());
        if !env.storage().persistent().has(&range_key) {
            return;
        }
        env.storage().persistent().remove(&range_key);

        env.events()
            .publish((Symbol::new(&env, "data_type_range_cleared"),), data_type);
    }

    /// Get the configured value range for a data type.
    /// Returns (min, max) or None if using defaults.
    pub fn get_data_type_range(env: Env, data_type: Symbol) -> Option<(i128, i128)> {
        env.storage()
            .persistent()
            .get(&StorageKey::DataTypeRange(data_type))
    }

    /// Report whether the data for `(data_type, key)` is fresh enough to use,
    /// without panicking.
    ///
    /// Every other read path — `get_data`, `get_aggregated`, `verify_trigger` —
    /// aborts the transaction when data is missing or stale. That is correct
    /// for a claim evaluation but useless for a caller that wants to *decide*
    /// whether to evaluate. This returns the same facts as a value, so a
    /// front-end or a keeper can check first and a batch job can skip one
    /// policy instead of losing the whole batch.
    ///
    /// A key with no submissions at all reports `is_fresh: false` and
    /// `newest_age: u64::MAX` rather than failing.
    pub fn check_freshness(env: Env, data_type: Symbol, key: String) -> FreshnessReport {
        let points: Vec<OracleDataPoint> = env
            .storage()
            .persistent()
            .get(&StorageKey::DataPoints(data_type.clone(), key.clone()))
            .unwrap_or_else(|| Vec::new(&env));

        let max_age = Self::effective_max_age(&env, &data_type);
        let now = env.ledger().timestamp();
        let min_oracle_count: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::MinOracleCount)
            .unwrap_or(1);

        let mut newest_age = u64::MAX;
        let mut fresh_count = 0u32;

        for i in 0..points.len() {
            let p = points.get_unchecked(i);
            // A future-dated point has age 0 — it is not stale, and
            // `submit_data` already rejects timestamps ahead of the ledger.
            let age = now.saturating_sub(p.timestamp);
            if age < newest_age {
                newest_age = age;
            }
            if age <= max_age {
                fresh_count += 1;
            }
        }

        FreshnessReport {
            data_type,
            key,
            is_fresh: fresh_count >= min_oracle_count.max(1),
            newest_age,
            fresh_count,
            total_count: points.len(),
            max_age,
        }
    }

    /// Check for stale oracle data across all submissions for a key.
    ///
    /// Unlike `check_freshness` which counts individual fresh submissions,
    /// this provides a holistic staleness report that includes the ratio
    /// of fresh to stale data and the age range of submissions. Useful for
    /// monitoring dashboards and automated alerts.
    ///
    /// Data is considered stale when its age exceeds the effective max_age
    /// for the data type. If more than half the submissions are stale, the
    /// entire data set is flagged as stale.
    pub fn check_staleness(env: Env, data_type: Symbol, key: String) -> StalenessReport {
        let points: Vec<OracleDataPoint> = env
            .storage()
            .persistent()
            .get(&StorageKey::DataPoints(data_type.clone(), key.clone()))
            .unwrap_or_else(|| Vec::new(&env));

        let max_age = Self::effective_max_age(&env, &data_type);
        let now = env.ledger().timestamp();

        let mut stale_count = 0u32;
        let mut newest_age = u64::MAX;
        let mut oldest_fresh_age = 0u64;
        let total_count = points.len();

        for i in 0..points.len() {
            let p = points.get_unchecked(i);
            let age = now.saturating_sub(p.timestamp);

            if age < newest_age {
                newest_age = age;
            }

            if age > max_age {
                stale_count += 1;
            } else {
                if age > oldest_fresh_age {
                    oldest_fresh_age = age;
                }
            }
        }

        // If no submissions, report as stale with max ages
        if total_count == 0 {
            return StalenessReport {
                data_type,
                key,
                is_stale: true,
                oldest_fresh_age: 0,
                newest_age: u64::MAX,
                stale_count: 0,
                total_count: 0,
                max_age,
                freshness_ratio_bps: 0,
            };
        }

        let fresh_count = total_count.saturating_sub(stale_count);
        let freshness_ratio_bps = if total_count > 0 {
            (fresh_count as u64 * 10_000 / total_count as u64) as u32
        } else {
            0
        };

        // Data is stale if more than half of submissions are stale
        let is_stale = stale_count > total_count / 2;

        // Note (issue #825): check_staleness is a read/query function and does not
        // emit stale_data_detected events, avoiding unnecessary resource consumption
        // and side-effects during transactions.

        StalenessReport {
            data_type,
            key,
            is_stale,
            oldest_fresh_age,
            newest_age,
            stale_count,
            total_count,
            max_age,
            freshness_ratio_bps,
        }
    }

    /// Set the minimum number of oracle submissions required to form a consensus value.
    /// `min_count` must be at least 1; the default is 1.
    ///
    /// SECURITY FIX: Enforces min_count >= 1 to prevent claims from being processed
    /// without any oracle verification. A value of 0 would allow unverified claims.
    pub fn set_min_oracle_count(env: Env, admin: Address, min_count: u32) {
        Self::require_admin(&env, &admin);

        // SECURITY FIX: Validate min_count is at least 1 to ensure oracle verification
        // is always required. Without this check, setting 0 would bypass oracle checks.
        if min_count == 0 {
            panic_with_error!(&env, Error::InvalidThreshold);
        }

        env.storage()
            .instance()
            .set(&StorageKey::MinOracleCount, &min_count);
        env.events().publish(
            (Symbol::new(&env, "min_oracle_count_updated"),),
            MinOracleCountUpdated { min_count },
        );
    }

    /// Return the minimum number of oracle submissions required for consensus (defaults to 1).
    pub fn get_min_oracle_count(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&StorageKey::MinOracleCount)
            .unwrap_or(1)
    }

    /// Set a per-data-type minimum oracle participation count override.
    ///
    /// Different data types have different risk profiles: a high-value
    /// crop-insurance trigger may require 3+ independent oracle submissions
    /// before the aggregation is trusted, while a low-stakes weather feed
    /// may be fine with the global default.
    ///
    /// Pass `min_count = 0` to clear the override and fall back to the
    /// global `MinOracleCount` value.
    pub fn set_data_type_min_oracle_count(
        env: Env,
        admin: Address,
        data_type: Symbol,
        min_count: u32,
    ) {
        Self::require_admin(&env, &admin);
        if min_count == 0 {
            env.storage()
                .instance()
                .remove(&StorageKey::DataTypeMinOracleCount(data_type.clone()));
        } else {
            env.storage().instance().set(
                &StorageKey::DataTypeMinOracleCount(data_type.clone()),
                &min_count,
            );
        }
        env.events().publish(
            (Symbol::new(&env, "dt_min_oracle_count_updated"),),
            DataTypeMinOracleCountUpdated {
                data_type,
                min_count,
            },
        );
    }

    /// The effective minimum oracle count for a data type: the per-type
    /// override when set, otherwise the global value (default 1).
    pub fn get_data_type_min_oracle_count(env: Env, data_type: Symbol) -> u32 {
        Self::effective_min_oracle_count(&env, &data_type)
    }

    /// Set per-product configurable consensus threshold for oracle agreement.
    /// Allows specifying different consensus requirements for different data types/products.
    ///
    /// The threshold is in basis points: 10000 = unanimous, 5000 = majority, etc.
    /// This replaces fixed consensus thresholds with flexible, per-product configuration.
    pub fn set_consensus_threshold(
        env: Env,
        admin: Address,
        data_type: Symbol,
        agreement_threshold_bps: u32,
    ) {
        Self::require_admin(&env, &admin);

        // Validate threshold is between 0 and 10000 basis points
        if agreement_threshold_bps > 10000 {
            panic_with_error!(&env, Error::InvalidInput);
        }

        let threshold = ConsensusThreshold {
            data_type: data_type.clone(),
            agreement_threshold_bps,
        };

        env.storage().instance().set(
            &StorageKey::ConsensusThreshold(data_type.clone()),
            &threshold,
        );

        env.events().publish(
            (Symbol::new(&env, "consensus_threshold_updated"),),
            ConsensusThresholdUpdated {
                data_type,
                agreement_threshold_bps,
            },
        );
    }

    /// Get the consensus threshold for a specific data type/product.
    /// Returns the configured threshold, or a default of 5000 (50%, simple majority) if not configured.
    pub fn get_consensus_threshold(env: Env, data_type: Symbol) -> ConsensusThreshold {
        match env
            .storage()
            .instance()
            .get::<_, ConsensusThreshold>(&StorageKey::ConsensusThreshold(data_type.clone()))
        {
            Some(threshold) => threshold,
            None => ConsensusThreshold {
                data_type,
                agreement_threshold_bps: 5000, // Default to simple majority
            },
        }
    }

    // ── Cross-Validation (issue #430) ────────────────────────────────────────

    /// Add or update a cross-validation rule between two data types.
    ///
    /// When data is submitted for `source_type`, the aggregated values for
    /// `source_type` and `target_type` on the same key must not differ by
    /// more than `max_variance`. This catches inconsistent oracle data
    /// across correlated feeds (e.g. rainfall vs. temperature).
    pub fn set_cross_validation_rule(
        env: Env,
        admin: Address,
        source_type: Symbol,
        target_type: Symbol,
        max_variance: i128,
        description: Bytes,
    ) {
        Self::require_admin(&env, &admin);
        if max_variance < 0 {
            panic_with_error!(&env, Error::InvalidInput);
        }
        if source_type == target_type {
            panic_with_error!(&env, Error::InvalidInput);
        }

        let rule = CrossValidationRule {
            source_type: source_type.clone(),
            target_type: target_type.clone(),
            max_variance,
            description,
        };
        env.storage().instance().set(
            &StorageKey::CrossValidationRule(source_type.clone(), target_type.clone()),
            &rule,
        );

        // Track which targets this source has rules for
        let mut targets: Vec<Symbol> = env
            .storage()
            .instance()
            .get(&StorageKey::CrossValidationTargets(source_type.clone()))
            .unwrap_or_else(|| Vec::new(&env));
        let mut found = false;
        for i in 0..targets.len() {
            if targets.get_unchecked(i) == target_type {
                found = true;
                break;
            }
        }
        if !found {
            targets.push_back(target_type.clone());
            env.storage().instance().set(
                &StorageKey::CrossValidationTargets(source_type.clone()),
                &targets,
            );
        }

        env.events().publish(
            (Symbol::new(&env, "cross_validation_rule_added"),),
            CrossValidationRuleAdded {
                source_type,
                target_type,
                max_variance,
            },
        );
    }

    /// Remove a cross-validation rule between two data types.
    pub fn remove_cross_validation_rule(
        env: Env,
        admin: Address,
        source_type: Symbol,
        target_type: Symbol,
    ) {
        Self::require_admin(&env, &admin);
        let key = StorageKey::CrossValidationRule(source_type.clone(), target_type.clone());
        if !env.storage().instance().has(&key) {
            panic_with_error!(&env, Error::InvalidInput);
        }
        env.storage().instance().remove(&key);

        // Remove from targets list
        let targets: Vec<Symbol> = env
            .storage()
            .instance()
            .get(&StorageKey::CrossValidationTargets(source_type.clone()))
            .unwrap_or_else(|| Vec::new(&env));
        let mut pruned: Vec<Symbol> = Vec::new(&env);
        for i in 0..targets.len() {
            if targets.get_unchecked(i) != target_type {
                pruned.push_back(targets.get_unchecked(i));
            }
        }
        env.storage().instance().set(
            &StorageKey::CrossValidationTargets(source_type.clone()),
            &pruned,
        );

        env.events().publish(
            (Symbol::new(&env, "cross_validation_rule_removed"),),
            CrossValidationRuleRemoved {
                source_type,
                target_type,
            },
        );
    }

    /// Get the cross-validation rule between two data types, if one exists.
    pub fn get_cross_validation_rule(
        env: Env,
        source_type: Symbol,
        target_type: Symbol,
    ) -> Option<CrossValidationRule> {
        env.storage()
            .instance()
            .get(&StorageKey::CrossValidationRule(source_type, target_type))
    }

    /// Get all cross-validation targets for a given source data type.
    pub fn get_cross_validation_targets(env: Env, source_type: Symbol) -> Vec<Symbol> {
        env.storage()
            .instance()
            .get(&StorageKey::CrossValidationTargets(source_type))
            .unwrap_or_else(|| Vec::new(&env))
    }

    /// Check cross-validation rules between a source data type and all its
    /// configured targets for a given key. Returns Ok(()) if all rules pass,
    /// or the first failing rule's details.
    ///
    /// Called internally after aggregation to detect inconsistent oracle data
    /// across correlated feeds. Panics with `CrossValidationFailed` if any
    /// rule is violated.
    fn check_cross_validation(env: &Env, source_type: &Symbol, key: &String) {
        let targets: Vec<Symbol> = env
            .storage()
            .instance()
            .get(&StorageKey::CrossValidationTargets(source_type.clone()))
            .unwrap_or_else(|| Vec::new(env));

        if targets.is_empty() {
            return;
        }

        // SECURITY FIX (#853): guard on whether `get_median_value` would
        // actually have eligible data to aggregate, not just whether the raw
        // DataPoints list is non-empty. A source with only stale, low
        // confidence, or inactive-oracle submissions still has a non-empty
        // list but no eligible points, and `get_median_value` panics in that
        // case — the stored-list check alone let that panic through.
        if !Self::has_eligible_oracle_data(env, source_type, key) {
            // No usable data for this source type yet — skip validation
            return;
        }

        // Get source aggregated value
        let source_value = Self::get_median_value(env, source_type, key);

        for i in 0..targets.len() {
            let target_type = targets.get_unchecked(i);
            let rule: CrossValidationRule =
                match env
                    .storage()
                    .instance()
                    .get(&StorageKey::CrossValidationRule(
                        source_type.clone(),
                        target_type.clone(),
                    )) {
                    Some(r) => r,
                    None => continue,
                };

            // SECURITY FIX (#853): same eligible-data guard as the source
            // check above — the target may have a non-empty DataPoints list
            // made up entirely of stale/low-confidence/inactive submissions,
            // which would still panic in `get_median_value`.
            if !Self::has_eligible_oracle_data(env, &target_type, key) {
                // No usable data for this target type yet — skip validation.
                // The source data may be valid independently; cross-validation
                // can succeed on a retry once target data is available.
                continue;
            }

            let target_value = Self::get_median_value(env, &target_type, key);
            let variance = source_value.saturating_sub(target_value).abs();

            if variance > rule.max_variance {
                panic_with_error!(env, Error::CrossValidationFailed);
            }
        }
    }

    /// Set the minimum number of seconds a single oracle must wait between
    /// submissions for the same data_type. Guards against a malicious or
    /// malfunctioning oracle flooding the contract with submissions to
    /// consume storage/instruction budget (griefing).
    pub fn set_min_submit_interval(env: Env, admin: Address, seconds: u64) {
        Self::require_admin(&env, &admin);
        // Issue #624: reject zero -- a zero interval removes the per-oracle
        // rate-limit guard and allows unlimited oracle submissions per block.
        if seconds == 0 {
            panic_with_error!(&env, Error::InvalidInput);
        }
        env.storage()
            .instance()
            .set(&StorageKey::MinSubmitInterval, &seconds);
        env.events().publish(
            (Symbol::new(&env, "min_submit_interval_updated"),),
            MinSubmitIntervalUpdated { seconds },
        );
    }

    /// Return the minimum number of seconds required between submissions
    /// from the same oracle for a data_type (defaults to 30).
    pub fn get_min_submit_interval(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&StorageKey::MinSubmitInterval)
            .unwrap_or(DEFAULT_MIN_SUBMIT_INTERVAL)
    }

    // ── Oracle Staking (economic security) ───────────────────────────────────

    /// Set the token used for oracle stake deposits. Admin-only.
    pub fn set_stake_token(env: Env, admin: Address, token: Address) {
        Self::require_admin(&env, &admin);
        env.storage()
            .instance()
            .set(&StorageKey::StakeToken, &token);
        env.events().publish(
            (Symbol::new(&env, "stake_token_updated"),),
            StakeTokenUpdated { token },
        );
    }

    /// Return the configured stake token, if any.
    pub fn get_stake_token(env: Env) -> Option<Address> {
        env.storage().instance().get(&StorageKey::StakeToken)
    }

    /// Set the minimum stake an oracle must hold for a data_type before
    /// `add_oracle` will register it. 0 disables the requirement (default).
    pub fn set_min_stake(env: Env, admin: Address, min_stake: i128) {
        Self::require_admin(&env, &admin);
        if min_stake < 0 {
            panic_with_error!(&env, Error::InvalidStakeAmount);
        }
        env.storage()
            .instance()
            .set(&StorageKey::MinStake, &min_stake);
        env.events().publish(
            (Symbol::new(&env, "min_stake_updated"),),
            MinStakeUpdated { min_stake },
        );
    }

    /// Return the currently configured minimum oracle stake (defaults to 0).
    pub fn get_min_stake(env: Env) -> i128 {
        env.storage()
            .instance()
            .get(&StorageKey::MinStake)
            .unwrap_or(0)
    }

    /// Set the address slashed stake is transferred to. Admin-only. If never
    /// set, slashed stake stays locked in the contract.
    pub fn set_slash_treasury(env: Env, admin: Address, treasury: Address) {
        Self::require_admin(&env, &admin);
        env.storage()
            .instance()
            .set(&StorageKey::SlashTreasury, &treasury);
    }

    /// Deposit `amount` of the configured stake token toward `oracle`'s stake
    /// for `data_type`. Callable by anyone but requires the oracle's own
    /// authorization, so only the oracle (or someone it has delegated to)
    /// can grow its own stake.
    pub fn stake(env: Env, oracle: Address, data_type: Symbol, amount: i128) {
        oracle.require_auth();
        if amount <= 0 {
            panic_with_error!(&env, Error::InvalidStakeAmount);
        }
        let token_addr: Address = env
            .storage()
            .instance()
            .get(&StorageKey::StakeToken)
            .unwrap_or_else(|| panic_with_error!(&env, Error::StakeTokenNotSet));

        token::Client::new(&env, &token_addr).transfer(
            &oracle,
            &env.current_contract_address(),
            &amount,
        );

        let stake_key = StorageKey::OracleStakeAmt(data_type.clone(), oracle.clone());
        let current: i128 = env.storage().persistent().get(&stake_key).unwrap_or(0);
        let total_stake = current + amount;
        env.storage().persistent().set(&stake_key, &total_stake);
        env.storage()
            .persistent()
            .extend_ttl(&stake_key, TTL_THRESHOLD, TTL_EXTEND_TO);

        env.events().publish(
            (Symbol::new(&env, "stake_deposited"),),
            StakeDeposited {
                oracle,
                data_type,
                amount,
                total_stake,
            },
        );
    }

    /// Return the amount currently staked by `oracle` for `data_type`.
    pub fn get_oracle_stake(env: Env, data_type: Symbol, oracle: Address) -> i128 {
        env.storage()
            .persistent()
            .get(&StorageKey::OracleStakeAmt(data_type, oracle))
            .unwrap_or(0)
    }

    // ── Geographic Weighting (Issue #426) ───────────────────────────────────

    /// Admin-only: Set geographic weighting multiplier for an oracle in basis points (10000 = 1.0x).
    pub fn set_oracle_geo_weight(
        env: Env,
        admin: Address,
        oracle: Address,
        data_type: Symbol,
        region: Symbol,
        geo_weight_bps: u32,
    ) {
        Self::require_admin(&env, &admin);
        if geo_weight_bps == 0 {
            panic_with_error!(&env, Error::InvalidConfidence);
        }
        let key = StorageKey::GeoWeight(data_type.clone(), oracle.clone(), region.clone());
        env.storage().persistent().set(&key, &geo_weight_bps);
        env.storage()
            .persistent()
            .extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);

        env.events().publish(
            (Symbol::new(&env, "geo_weight_updated"),),
            GeoWeightUpdated {
                oracle,
                data_type,
                region,
                geo_weight_bps,
            },
        );
    }

    /// Return the geographic weighting multiplier in basis points for (data_type, oracle, region).
    /// Defaults to 10,000 (1.0x baseline weight) if unconfigured.
    pub fn get_oracle_geo_weight(
        env: Env,
        oracle: Address,
        data_type: Symbol,
        region: Symbol,
    ) -> u32 {
        env.storage()
            .persistent()
            .get(&StorageKey::GeoWeight(data_type, oracle, region))
            .unwrap_or(10_000)
    }

    /// Return aggregated data for a specific geographic region, applying geographic weighting to active oracles.
    pub fn get_aggregated_for_region(
        env: Env,
        data_type: Symbol,
        key: String,
        max_age_seconds: u64,
        target_region: Symbol,
    ) -> AggregatedData {
        let points: Vec<OracleDataPoint> = env
            .storage()
            .persistent()
            .get(&StorageKey::DataPoints(data_type.clone(), key.clone()))
            .unwrap_or_else(|| panic_with_error!(&env, Error::NoDataAvailable));
        if points.is_empty() {
            panic_with_error!(&env, Error::NoDataAvailable);
        }

        let now = env.ledger().timestamp();
        let min_confidence: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::MinConfidence)
            .unwrap_or(0);

        let mut values = [(0i128, 0u32); 100];
        let mut count: usize = 0;
        let mut total_effective_weight: u32 = 0;
        let mut weighted_confidence_sum: u64 = 0;
        let mut min_conf: u32 = 100;
        let mut newest_timestamp: u64 = 0;

        for i in 0..points.len() {
            let p = points.get_unchecked(i);
            let age = now.saturating_sub(p.timestamp);
            if age <= max_age_seconds && p.confidence >= min_confidence {
                let oracle_key = StorageKey::Oracle(data_type.clone(), p.oracle.clone());
                let base_weight = match env
                    .storage()
                    .persistent()
                    .get::<_, OracleEntry>(&oracle_key)
                {
                    Some(entry) if entry.active => entry.weight,
                    _ => continue,
                };

                let geo_multiplier = Self::get_oracle_geo_weight(
                    env.clone(),
                    p.oracle.clone(),
                    data_type.clone(),
                    target_region.clone(),
                );
                let effective_weight =
                    ((base_weight as u64 * geo_multiplier as u64) / 10_000) as u32;
                let effective_weight = if effective_weight == 0 {
                    1
                } else {
                    effective_weight
                };

                if count < 100 {
                    values[count] = (p.value, effective_weight);
                    count += 1;
                }

                total_effective_weight += effective_weight;
                weighted_confidence_sum += p.confidence as u64 * effective_weight as u64;
                if p.confidence < min_conf {
                    min_conf = p.confidence;
                }
                if p.timestamp > newest_timestamp {
                    newest_timestamp = p.timestamp;
                }
            }
        }

        if count == 0 {
            panic_with_error!(&env, Error::NoDataAvailable);
        }

        let slice = &mut values[..count];
        slice.sort_by_key(|a| a.0);

        let half_weight = total_effective_weight / 2;
        let mut accum: u32 = 0;
        let mut median: i128 = slice[0].0;
        for &(val, weight) in slice.iter() {
            accum += weight;
            if accum >= half_weight {
                median = val;
                break;
            }
        }

        let avg_confidence = if total_effective_weight > 0 {
            (weighted_confidence_sum / total_effective_weight as u64) as u32
        } else {
            0
        };

        let (ci_lower, ci_upper) =
            Self::calculate_confidence_interval(slice, total_effective_weight, median);

        AggregatedData {
            median_value: median,
            oracle_count: count as u32,
            active_oracle_count: count as u32,
            confidence: avg_confidence,
            min_confidence: min_conf,
            last_updated: newest_timestamp,
            confidence_interval_lower: ci_lower,
            confidence_interval_upper: ci_upper,
        }
    }

    // ── Stake Withdrawal Challenge Period & Slashing Protection (#681) ───────

    /// Admin-only: configure the challenge period duration in seconds for stake withdrawals.
    pub fn set_challenge_period(env: Env, admin: Address, period_seconds: u64) {
        Self::require_admin(&env, &admin);
        env.storage()
            .instance()
            .set(&StorageKey::ChallengePeriod, &period_seconds);
        env.events().publish(
            (Symbol::new(&env, "challenge_period_updated"),),
            ChallengePeriodUpdated { period_seconds },
        );
    }

    /// Return the currently configured challenge period in seconds (defaults to 7 days).
    pub fn get_challenge_period(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&StorageKey::ChallengePeriod)
            .unwrap_or(DEFAULT_CHALLENGE_PERIOD)
    }

    /// Return an oracle's pending stake withdrawal request, if one exists.
    pub fn get_stake_withdrawal_request(
        env: Env,
        data_type: Symbol,
        oracle: Address,
    ) -> Option<StakeWithdrawalRequest> {
        env.storage()
            .persistent()
            .get(&StorageKey::StakeWithdrawalReq(data_type, oracle))
    }

    /// Request withdrawal of the caller's stake for `data_type`.
    /// Starts a challenge period during which the stake remains subject to slashing
    /// if fraudulent or malicious data is confirmed.
    pub fn request_stake_withdrawal(env: Env, oracle: Address, data_type: Symbol) {
        oracle.require_auth();

        let oracle_key = StorageKey::Oracle(data_type.clone(), oracle.clone());
        if let Some(entry) = env
            .storage()
            .persistent()
            .get::<_, OracleEntry>(&oracle_key)
        {
            if entry.active {
                panic_with_error!(&env, Error::OracleStillActive);
            }
        }

        let stake_key = StorageKey::OracleStakeAmt(data_type.clone(), oracle.clone());
        let amount: i128 = env.storage().persistent().get(&stake_key).unwrap_or(0);
        if amount <= 0 {
            panic_with_error!(&env, Error::NoStake);
        }

        let req_key = StorageKey::StakeWithdrawalReq(data_type.clone(), oracle.clone());
        if env.storage().persistent().has(&req_key) {
            panic_with_error!(&env, Error::WithdrawalAlreadyRequested);
        }

        let challenge_period = Self::get_challenge_period(env.clone());
        let now = env.ledger().timestamp();
        let unlock_at = now.saturating_add(challenge_period);

        let req = StakeWithdrawalRequest {
            oracle: oracle.clone(),
            data_type: data_type.clone(),
            amount,
            requested_at: now,
            unlock_at,
        };
        env.storage().persistent().set(&req_key, &req);
        env.storage()
            .persistent()
            .extend_ttl(&req_key, TTL_THRESHOLD, TTL_EXTEND_TO);

        env.events().publish(
            (Symbol::new(&env, "stake_withdrawal_requested"),),
            StakeWithdrawalRequested {
                oracle,
                data_type,
                amount,
                unlock_at,
            },
        );
    }

    /// Cancel an outstanding stake withdrawal request.
    pub fn cancel_stake_withdrawal(env: Env, oracle: Address, data_type: Symbol) {
        oracle.require_auth();

        let req_key = StorageKey::StakeWithdrawalReq(data_type.clone(), oracle.clone());
        if !env.storage().persistent().has(&req_key) {
            panic_with_error!(&env, Error::NoStakeWithdrawalRequest);
        }
        env.storage().persistent().remove(&req_key);

        env.events().publish(
            (Symbol::new(&env, "stake_withdrawal_cancelled"),),
            StakeWithdrawalCancelled { oracle, data_type },
        );
    }

    /// Complete a stake withdrawal after the challenge period has elapsed (#681).
    /// If bad data was submitted and slashed during the challenge period, the oracle
    /// can only withdraw whatever remaining stake is left after the slash deduction.
    pub fn withdraw_stake(env: Env, oracle: Address, data_type: Symbol) {
        oracle.require_auth();

        let oracle_key = StorageKey::Oracle(data_type.clone(), oracle.clone());
        if let Some(entry) = env
            .storage()
            .persistent()
            .get::<_, OracleEntry>(&oracle_key)
        {
            if entry.active {
                panic_with_error!(&env, Error::OracleStillActive);
            }
        }

        let req_key = StorageKey::StakeWithdrawalReq(data_type.clone(), oracle.clone());
        let req: StakeWithdrawalRequest = env
            .storage()
            .persistent()
            .get(&req_key)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NoStakeWithdrawalRequest));

        let now = env.ledger().timestamp();
        if now < req.unlock_at {
            panic_with_error!(&env, Error::ChallengePeriodNotElapsed);
        }

        let stake_key = StorageKey::OracleStakeAmt(data_type.clone(), oracle.clone());
        let current: i128 = env.storage().persistent().get(&stake_key).unwrap_or(0);
        if current <= 0 {
            env.storage().persistent().remove(&req_key);
            panic_with_error!(&env, Error::NoStake);
        }

        let to_withdraw = current.min(req.amount);
        let remaining = current - to_withdraw;
        if remaining == 0 {
            env.storage().persistent().remove(&stake_key);
        } else {
            env.storage().persistent().set(&stake_key, &remaining);
        }
        env.storage().persistent().remove(&req_key);

        let token_addr: Address = env
            .storage()
            .instance()
            .get(&StorageKey::StakeToken)
            .unwrap_or_else(|| panic_with_error!(&env, Error::StakeTokenNotSet));

        token::Client::new(&env, &token_addr).transfer(
            &env.current_contract_address(),
            &oracle,
            &to_withdraw,
        );

        env.events().publish(
            (Symbol::new(&env, "stake_withdrawn"),),
            StakeWithdrawn {
                oracle,
                data_type,
                amount: to_withdraw,
            },
        );
    }

    /// Slash `amount` from `oracle`'s stake for `data_type` as a penalty for
    /// provably incorrect data (verified off-chain / via governance and
    /// submitted by the admin). Caps at the oracle's current stake. If a
    /// stake withdrawal is pending in its challenge period, the pending withdrawal
    /// amount is also reduced accordingly (#681).
    pub fn slash_oracle(
        env: Env,
        admin: Address,
        oracle: Address,
        data_type: Symbol,
        amount: i128,
        reason: Symbol,
    ) {
        Self::require_admin(&env, &admin);
        if amount <= 0 {
            panic_with_error!(&env, Error::InvalidStakeAmount);
        }

        let stake_key = StorageKey::OracleStakeAmt(data_type.clone(), oracle.clone());
        let current: i128 = env.storage().persistent().get(&stake_key).unwrap_or(0);
        if current <= 0 {
            panic_with_error!(&env, Error::NoStake);
        }
        let slashed = amount.min(current);
        let remaining = current - slashed;
        env.storage().persistent().set(&stake_key, &remaining);
        let req_key = StorageKey::StakeWithdrawalReq(data_type.clone(), oracle.clone());
        if let Some(mut req) = env
            .storage()
            .persistent()
            .get::<_, StakeWithdrawalRequest>(&req_key)
        {
            req.amount = req.amount.saturating_sub(slashed);
            if req.amount <= 0 {
                env.storage().persistent().remove(&req_key);
            } else {
                env.storage().persistent().set(&req_key, &req);
            }
        }

        if let Some(token_addr) = env
            .storage()
            .instance()
            .get::<_, Address>(&StorageKey::StakeToken)
        {
            if let Some(treasury) = env
                .storage()
                .instance()
                .get::<_, Address>(&StorageKey::SlashTreasury)
            {
                token::Client::new(&env, &token_addr).transfer(
                    &env.current_contract_address(),
                    &treasury,
                    &slashed,
                );
            }
        }

        let min_stake: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::MinStake)
            .unwrap_or(0);
        if min_stake > 0 && remaining < min_stake {
            let oracle_key = StorageKey::Oracle(data_type.clone(), oracle.clone());
            if let Some(mut entry) = env
                .storage()
                .persistent()
                .get::<_, OracleEntry>(&oracle_key)
            {
                if entry.active {
                    entry.active = false;
                    env.storage().persistent().set(&oracle_key, &entry);

                    let list: Vec<Address> = env
                        .storage()
                        .instance()
                        .get(&StorageKey::OracleList(data_type.clone()))
                        .unwrap_or_else(|| Vec::new(&env));
                    let mut pruned: Vec<Address> = Vec::new(&env);
                    for addr in list.iter() {
                        if addr != oracle {
                            pruned.push_back(addr);
                        }
                    }
                    env.storage()
                        .instance()
                        .set(&StorageKey::OracleList(data_type.clone()), &pruned);
                }
            }
        }

        env.events().publish(
            (Symbol::new(&env, "oracle_slashed"),),
            OracleSlashed {
                oracle,
                data_type,
                amount: slashed,
                remaining_stake: remaining,
                reason,
            },
        );
    }

    // ── Stale-submission penalty (issue #459) ────────────────────────────────

    /// Configure how many consecutive stale submissions from the same oracle
    /// trigger the automated stale-path penalty (slash + reputation drop).
    /// `0` disables the feature entirely so existing deployments keep their
    /// pre-#459 behaviour until an admin opts in. Admin-only.
    pub fn set_stale_threshold(env: Env, admin: Address, threshold: u32) {
        Self::require_admin(&env, &admin);
        env.storage()
            .instance()
            .set(&StorageKey::StaleThreshold, &threshold);
        env.events().publish(
            (Symbol::new(&env, "stale_threshold_updated"),),
            StaleThresholdUpdated { threshold },
        );
    }

    /// Current stale-submission threshold (`0` when unset / disabled).
    pub fn get_stale_threshold(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&StorageKey::StaleThreshold)
            .unwrap_or(0)
    }

    /// Set a per-data-type stale-submission threshold override.
    /// Different data types may require different staleness tolerances.
    /// For example, flight data may need a lower threshold than rainfall data
    /// because flight updates are more frequent.
    ///
    /// When set, this overrides the global `StaleThreshold` for the specified
    /// data type. When unset (or set to 0), the global threshold is used.
    /// Admin-only.
    pub fn set_data_type_stale_threshold(
        env: Env,
        admin: Address,
        data_type: Symbol,
        threshold: u32,
    ) {
        Self::require_admin(&env, &admin);
        let key = StorageKey::DataTypeStaleThreshold(data_type.clone());
        env.storage().instance().set(&key, &threshold);
        env.events().publish(
            (Symbol::new(&env, "data_type_stale_threshold_updated"),),
            DataTypeStaleThresholdUpdated {
                data_type,
                threshold,
            },
        );
    }

    /// Get the effective stale threshold for a data type.
    /// Returns the per-type override if set, otherwise falls back to the
    /// global stale threshold. If neither is set, returns 0 (disabled).
    pub fn get_data_type_stale_threshold(env: Env, data_type: Symbol) -> u32 {
        let key = StorageKey::DataTypeStaleThreshold(data_type.clone());
        let per_type: Option<u32> = env.storage().instance().get(&key);

        // If per-type threshold is explicitly set (even to 0), use it
        if let Some(threshold) = per_type {
            return threshold;
        }

        // Otherwise fall back to global threshold
        Self::get_stale_threshold(env)
    }

    /// Stake amount subtracted from an oracle's stake when the stale-
    /// submission threshold is reached. Capped by the oracle's current stake
    /// at the call site, so a large amount here never panics on a low-stake
    /// oracle. Negative values rejected. Admin-only.
    pub fn set_stale_slash_amount(env: Env, admin: Address, amount: i128) {
        Self::require_admin(&env, &admin);
        if amount < 0 {
            panic_with_error!(&env, Error::InvalidStakeAmount);
        }
        env.storage()
            .instance()
            .set(&StorageKey::StaleSlashAmount, &amount);
        env.events().publish(
            (Symbol::new(&env, "stale_slash_amount_updated"),),
            StaleSlashAmountUpdated { amount },
        );
    }

    /// Currently configured stale-path slash amount (`0` if unset).
    pub fn get_stale_slash_amount(env: Env) -> i128 {
        env.storage()
            .instance()
            .get(&StorageKey::StaleSlashAmount)
            .unwrap_or(0)
    }

    /// Reputation basis points subtracted from `OracleReputation.score` when
    /// the stale-submission threshold is reached. Clamped to 0 on subtract.
    /// Admin-only.
    pub fn set_stale_reputation_penalty(env: Env, admin: Address, reputation_lost: u32) {
        Self::require_admin(&env, &admin);
        if reputation_lost > 1_000 {
            panic_with_error!(&env, Error::InvalidReputation);
        }
        env.storage()
            .instance()
            .set(&StorageKey::StaleReputationPenalty, &reputation_lost);
        env.events().publish(
            (Symbol::new(&env, "stale_reputation_penalty_updated"),),
            StaleReputationPenaltyUpdated { reputation_lost },
        );
    }

    /// Admin-only: explicitly set or override an oracle's reputation score (0..=1000 bps) (issue #749).
    pub fn set_reputation(
        env: Env,
        admin: Address,
        oracle: Address,
        data_type: Symbol,
        score: u32,
    ) {
        Self::require_admin(&env, &admin);
        if score > 1_000 {
            panic_with_error!(&env, Error::InvalidReputation);
        }
        let key = StorageKey::Reputation(data_type.clone(), oracle.clone());
        let mut rep: OracleReputation =
            env.storage()
                .persistent()
                .get(&key)
                .unwrap_or(OracleReputation {
                    oracle: oracle.clone(),
                    data_type: data_type.clone(),
                    total_submissions: 0,
                    accurate_submissions: 0,
                    score: 500,
                    last_updated: 0,
                });
        rep.score = score;
        rep.last_updated = env.ledger().timestamp();
        env.storage().persistent().set(&key, &rep);
        env.storage()
            .persistent()
            .extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
    }

    /// Currently configured reputation basis-point penalty (`0` if unset).
    pub fn get_stale_reputation_penalty(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&StorageKey::StaleReputationPenalty)
            .unwrap_or(0)
    }

    /// Running count of consecutive stale submissions from `oracle` for
    /// `data_type` since their last accepted fresh submission. Exposed for
    /// off-chain monitors that want to see how close an oracle is to the
    /// threshold before the penalty fires.
    pub fn get_stale_count(env: Env, data_type: Symbol, oracle: Address) -> u32 {
        env.storage()
            .persistent()
            .get(&StorageKey::StaleCount(data_type, oracle))
            .unwrap_or(0)
    }

    /// Increment the stale-submission counter for this oracle + data_type
    /// and, if the threshold is reached, slash stake and drop reputation.
    /// Always emits `StaleSubmissionDetected`; emits `StalePenaltyApplied`
    /// only when the penalty is actually applied. Returns after the caller's
    /// `submit_data*` should stop processing this submission (the stale
    /// point is not added to `DataPoints`).
    ///
    /// This function does NOT panic. Any panic here would revert the counter
    /// increment we just made, so no penalty could ever accumulate; the
    /// caller function returns normally after this so the state changes
    /// persist. Callers surface the rejection through the event stream, not
    /// the return value.
    fn handle_stale_submission(
        env: &Env,
        oracle: &Address,
        data_type: &Symbol,
        submitted_ts: u64,
        max_age: u64,
    ) {
        let count_key = StorageKey::StaleCount(data_type.clone(), oracle.clone());
        let prev: u32 = env.storage().persistent().get(&count_key).unwrap_or(0);
        let count = prev.saturating_add(1);
        env.storage().persistent().set(&count_key, &count);
        env.storage()
            .persistent()
            .extend_ttl(&count_key, TTL_THRESHOLD, TTL_EXTEND_TO);

        env.events().publish(
            (Symbol::new(env, "stale_submission_detected"),),
            StaleSubmissionDetected {
                oracle: oracle.clone(),
                data_type: data_type.clone(),
                submitted_ts,
                max_age,
                count,
            },
        );

        let threshold: u32 = Self::get_data_type_stale_threshold(env.clone(), data_type.clone());
        // `threshold == 0` keeps the feature off entirely — even the count
        // still ticks (so the read-only `get_stale_count` telemetry works),
        // but no penalty ever fires.
        if threshold == 0 || count < threshold {
            return;
        }

        let slash_amount: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::StaleSlashAmount)
            .unwrap_or(0);
        let rep_penalty: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::StaleReputationPenalty)
            .unwrap_or(0);

        let (slashed, reputation_lost) =
            Self::apply_penalty_internal(env, oracle, data_type, slash_amount, rep_penalty);

        // Reset the counter so the next stale submission starts a fresh
        // window rather than triggering the penalty on every subsequent
        // stale point. This is analogous to how the existing `slash_oracle`
        // is one-shot per admin call rather than every-block.
        env.storage().persistent().set(&count_key, &0u32);

        env.events().publish(
            (Symbol::new(env, "stale_penalty_applied"),),
            StalePenaltyApplied {
                oracle: oracle.clone(),
                data_type: data_type.clone(),
                count,
                slashed,
                reputation_lost,
            },
        );
    }

    /// Configure the heartbeat interval (seconds) after which withholding
    /// submissions incurs a missed-slot penalty (#1000). `0` disables it.
    pub fn set_heartbeat_interval(env: Env, admin: Address, interval: u64) {
        Self::require_admin(&env, &admin);
        env.storage()
            .instance()
            .set(&StorageKey::HeartbeatInterval, &interval);
        env.events().publish(
            (Symbol::new(&env, "heartbeat_interval_updated"),),
            HeartbeatIntervalUpdated { interval },
        );
    }

    /// Configured heartbeat interval in seconds (`0` = disabled).
    pub fn get_heartbeat_interval(env: Env) -> u64 {
        Self::heartbeat_interval_secs(&env)
    }

    /// Configure dedicated slash/reputation penalties for missed heartbeat slots.
    pub fn set_missed_slot_penalty(
        env: Env,
        admin: Address,
        slash_amount: i128,
        reputation_lost: u32,
    ) {
        Self::require_admin(&env, &admin);
        if slash_amount < 0 {
            panic_with_error!(&env, Error::InvalidStakeAmount);
        }
        if reputation_lost > 1_000 {
            panic_with_error!(&env, Error::InvalidReputation);
        }
        env.storage()
            .instance()
            .set(&StorageKey::HeartbeatSlashAmount, &slash_amount);
        env.storage()
            .instance()
            .set(&StorageKey::HeartbeatReputationPenalty, &reputation_lost);
    }

    /// Permissionless enforcement for oracles that withhold data past
    /// `HeartbeatInterval`, ensuring silent operators cannot evade stale
    /// penalties by withholding submissions altogether. Returns `(slashed, reputation_lost)`.
    pub fn penalize_missed_heartbeat(env: Env, data_type: Symbol, oracle: Address) -> (i128, u32) {
        let entry: OracleEntry = env
            .storage()
            .persistent()
            .get(&StorageKey::Oracle(data_type.clone(), oracle.clone()))
            .unwrap_or_else(|| panic_with_error!(&env, Error::OracleNotRegistered));
        if !entry.active {
            panic_with_error!(&env, Error::OracleNotRegistered);
        }
        Self::apply_missed_slot_penalty_inner(&env, &data_type, &oracle)
    }

    fn heartbeat_interval_secs(env: &Env) -> u64 {
        env.storage()
            .instance()
            .get(&StorageKey::HeartbeatInterval)
            .unwrap_or(0)
    }

    fn apply_missed_slot_penalty_inner(
        env: &Env,
        data_type: &Symbol,
        oracle: &Address,
    ) -> (i128, u32) {
        let interval = Self::heartbeat_interval_secs(env);
        if interval == 0 {
            return (0, 0);
        }
        let now = env.ledger().timestamp();
        let baseline: u64 = env
            .storage()
            .persistent()
            .get::<_, u64>(&StorageKey::LastSubmission(
                data_type.clone(),
                oracle.clone(),
            ))
            .or_else(|| {
                env.storage()
                    .persistent()
                    .get::<_, u64>(&StorageKey::OracleRegisteredAt(
                        data_type.clone(),
                        oracle.clone(),
                    ))
            })
            .unwrap_or(now);
        let penalty_key = StorageKey::LastHeartbeatPenalty(data_type.clone(), oracle.clone());
        let last_penalized: u64 = env
            .storage()
            .persistent()
            .get(&penalty_key)
            .unwrap_or(baseline);
        let active_since = baseline.max(last_penalized);
        if now <= active_since.saturating_add(interval) {
            return (0, 0);
        }

        let slash_amount: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::HeartbeatSlashAmount)
            .unwrap_or_else(|| {
                env.storage()
                    .instance()
                    .get(&StorageKey::StaleSlashAmount)
                    .unwrap_or(0)
            });
        let rep_penalty: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::HeartbeatReputationPenalty)
            .unwrap_or_else(|| {
                env.storage()
                    .instance()
                    .get(&StorageKey::StaleReputationPenalty)
                    .unwrap_or(0)
            });

        let (slashed, reputation_lost) =
            Self::apply_penalty_internal(env, oracle, data_type, slash_amount, rep_penalty);
        env.storage().persistent().set(&penalty_key, &now);
        env.storage()
            .persistent()
            .extend_ttl(&penalty_key, TTL_THRESHOLD, TTL_EXTEND_TO);

        env.events().publish(
            (Symbol::new(env, "missed_slot_penalty_applied"),),
            MissedSlotPenaltyApplied {
                oracle: oracle.clone(),
                data_type: data_type.clone(),
                last_active_ts: active_since,
                interval,
                slashed,
                reputation_lost,
            },
        );
        (slashed, reputation_lost)
    }

    fn apply_penalty_internal(
        env: &Env,
        oracle: &Address,
        data_type: &Symbol,
        slash_amount: i128,
        rep_penalty: u32,
    ) -> (i128, u32) {
        let stake_key = StorageKey::OracleStakeAmt(data_type.clone(), oracle.clone());
        let current_stake: i128 = env.storage().persistent().get(&stake_key).unwrap_or(0);
        let slashed = if slash_amount > 0 && current_stake > 0 {
            let s = slash_amount.min(current_stake);
            env.storage()
                .persistent()
                .set(&stake_key, &(current_stake - s));
            if let Some(token_addr) = env
                .storage()
                .instance()
                .get::<_, Address>(&StorageKey::StakeToken)
            {
                if let Some(treasury) = env
                    .storage()
                    .instance()
                    .get::<_, Address>(&StorageKey::SlashTreasury)
                {
                    token::Client::new(env, &token_addr).transfer(
                        &env.current_contract_address(),
                        &treasury,
                        &s,
                    );
                }
            }
            s
        } else {
            0
        };

        let rep_key = StorageKey::Reputation(data_type.clone(), oracle.clone());
        let reputation_lost = if rep_penalty > 0 {
            let mut rep: OracleReputation =
                env.storage()
                    .persistent()
                    .get(&rep_key)
                    .unwrap_or(OracleReputation {
                        oracle: oracle.clone(),
                        data_type: data_type.clone(),
                        total_submissions: 0,
                        accurate_submissions: 0,
                        score: 500,
                        last_updated: 0,
                    });
            let applied = rep.score.min(rep_penalty);
            rep.score = rep.score.saturating_sub(rep_penalty);
            rep.last_updated = env.ledger().timestamp();
            env.storage().persistent().set(&rep_key, &rep);
            env.storage()
                .persistent()
                .extend_ttl(&rep_key, TTL_THRESHOLD, TTL_EXTEND_TO);
            applied
        } else {
            0
        };

        (slashed, reputation_lost)
    }

    /// Clear the stale-submission counter for this oracle + data_type. Called
    /// on every successful fresh submission so a well-behaved oracle never
    /// accumulates a lingering count.
    fn reset_stale_count(env: &Env, oracle: &Address, data_type: &Symbol) {
        let key = StorageKey::StaleCount(data_type.clone(), oracle.clone());
        if env.storage().persistent().has(&key) {
            env.storage().persistent().set(&key, &0u32);
        }
    }

    // ── Guardian Multisig (critical actions) ─────────────────────────────────

    /// Configure the guardian set and approval threshold required for
    /// critical actions (currently: contract upgrades). Admin-only.
    /// `threshold == 0` disables the guardian requirement (default), so the
    /// admin alone can act — preserves existing single-admin behavior until
    /// guardians are explicitly configured.
    pub fn set_guardians(env: Env, admin: Address, guardians: Vec<Address>, threshold: u32) {
        Self::require_admin(&env, &admin);
        if threshold > guardians.len() {
            panic_with_error!(&env, Error::InvalidThreshold);
        }
        env.storage()
            .instance()
            .set(&StorageKey::Guardians, &guardians);
        env.storage()
            .instance()
            .set(&StorageKey::GuardianThreshold, &threshold);
        env.events().publish(
            (Symbol::new(&env, "guardians_updated"),),
            GuardiansUpdated {
                guardians,
                threshold,
            },
        );
    }

    /// Return the current guardian set.
    pub fn get_guardians(env: Env) -> Vec<Address> {
        env.storage()
            .instance()
            .get(&StorageKey::Guardians)
            .unwrap_or_else(|| Vec::new(&env))
    }

    /// Return the current guardian approval threshold (0 = disabled).
    pub fn get_guardian_threshold(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&StorageKey::GuardianThreshold)
            .unwrap_or(0)
    }

    /// Return the pending upgrade awaiting guardian approvals, if any.
    pub fn get_pending_upgrade(env: Env) -> Option<PendingUpgrade> {
        env.storage().instance().get(&StorageKey::PendingUpgrade)
    }

    /// Ledger timestamp at which the current pending admin transfer was
    /// registered, or `0` if none. `accept_admin` succeeds only once
    /// `now >= this + ADMIN_TRANSFER_TIMELOCK` (issue #356).
    pub fn get_pending_admin_since(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&StorageKey::PendingAdminSince)
            .unwrap_or(0)
    }

    /// Guardian approval for the pending upgrade. Once enough guardians have
    /// approved (>= threshold), the upgrade executes immediately.
    pub fn approve_upgrade(env: Env, guardian: Address, new_wasm_hash: BytesN<32>) {
        guardian.require_auth();

        let guardians: Vec<Address> = env
            .storage()
            .instance()
            .get(&StorageKey::Guardians)
            .unwrap_or_else(|| Vec::new(&env));
        let mut is_guardian = false;
        for g in guardians.iter() {
            if g == guardian {
                is_guardian = true;
                break;
            }
        }
        if !is_guardian {
            panic_with_error!(&env, Error::NotGuardian);
        }

        let mut pending: PendingUpgrade = env
            .storage()
            .instance()
            .get(&StorageKey::PendingUpgrade)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NoPendingUpgrade));
        if pending.new_wasm_hash != new_wasm_hash {
            panic_with_error!(&env, Error::NoPendingUpgrade);
        }

        for a in pending.approvals.iter() {
            if a == guardian {
                panic_with_error!(&env, Error::AlreadyApprovedAction);
            }
        }
        pending.approvals.push_back(guardian.clone());

        let threshold: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::GuardianThreshold)
            .unwrap_or(0);

        env.events().publish(
            (Symbol::new(&env, "upgrade_approved"),),
            UpgradeApproved {
                new_wasm_hash: new_wasm_hash.clone(),
                approver: guardian,
                approvals: pending.approvals.len(),
                threshold,
            },
        );

        if pending.approvals.len() >= threshold {
            env.storage().instance().remove(&StorageKey::PendingUpgrade);
            env.deployer().update_current_contract_wasm(new_wasm_hash);
        } else {
            env.storage()
                .instance()
                .set(&StorageKey::PendingUpgrade, &pending);
        }
    }

    /// Admin-only: cancel a pending upgrade before it collects enough
    /// guardian approvals.
    pub fn cancel_pending_upgrade(env: Env, admin: Address) {
        Self::require_admin(&env, &admin);
        if !env.storage().instance().has(&StorageKey::PendingUpgrade) {
            panic_with_error!(&env, Error::NoPendingUpgrade);
        }
        env.storage().instance().remove(&StorageKey::PendingUpgrade);
    }

    /// Cancel a pending guardian approval for an admin change.
    pub fn cancel_pending_admin_change(env: Env, admin: Address) {
        Self::require_admin(&env, &admin);
        if !env
            .storage()
            .instance()
            .has(&StorageKey::PendingAdminChange)
        {
            panic_with_error!(&env, Error::NoPendingUpgrade);
        }
        env.storage()
            .instance()
            .remove(&StorageKey::PendingAdminChange);
    }

    // ── Data Submission ───────────────────────────────────────────────────────

    /// Submit a data point for a (data_type, key) pair.
    ///
    /// This function stores one reading from a registered oracle for a specific
    /// observation key. Multiple oracles may submit values for the same key;
    /// later aggregation does not discard or "average out" conflicting values
    /// by default. Instead, the contract computes a weighted median over all
    /// eligible submissions for that key, so a small number of contradictory
    /// readings do not dominate the result unless their assigned oracle weights
    /// do.
    ///
    /// For a reading to be considered during aggregation, the submission must
    /// be fresh enough for the configured max-data-age window, from an active
    /// oracle, and at or above the configured minimum confidence threshold. The
    /// aggregation logic also requires at least `min_oracle_count` eligible
    /// submissions before it will return a consensus value; if fewer are
    /// available, the call fails with `NoDataAvailable`.
    ///
    /// The final value is the weighted median of the eligible submissions, where
    /// each oracle's registered weight influences its position in the ordered
    /// set. If the total weight is even, the midpoint between the two middle
    /// values is returned.
    ///
    /// - `data_type`: category — "weather", "flight", "onchain", "disaster"
    /// - `key`: specific measurement — "rainfall:-0.0917,34.7680:2026-06",
    ///   "flight:KQ100:2026-06-15". Must be non-empty and at most
    ///   [`MAX_KEY_LEN`] bytes (#565).
    ///
    ///   **`key` is a `String`, not a `Symbol` (#992).** Clients must encode it
    ///   as `ScVal::String` — `nativeToScVal(key, { type: 'string' })` in the JS
    ///   SDK. A `Symbol` only allows `[A-Za-z0-9_]` and 32 characters, so it
    ///   cannot carry the `:`, `,`, `.` and `-` these keys use. The host does not
    ///   convert between the two: an `ScVal::Symbol` key is rejected before
    ///   this function runs. `data_type` remains a `Symbol`.
    /// - `value`: 7-decimal fixed point (same precision as Stellar assets)
    /// - `confidence`: 0-100 reliability score
    /// - `timestamp`: Unix timestamp of the real-world observation
    pub fn submit_data(
        env: Env,
        oracle: Address,
        data_type: Symbol,
        key: String,
        value: i128,
        confidence: u32,
        timestamp: u64,
    ) {
        Self::require_oracle_for_plain_submit(&env, &oracle, &data_type);
        let now = env.ledger().timestamp();
        if Self::validate_and_store_plain_reading(
            &env, &oracle, &data_type, &key, value, confidence, timestamp, now,
        ) {
            // Issue #459: a fresh accepted submission clears any accumulated
            // stale count for this oracle + data_type, so a well-behaved oracle
            // recovering from a bad batch does not carry a lingering count into
            // the next window.
            Self::reset_stale_count(&env, &oracle, &data_type);
        }
    }

    // ── Data Encryption (issue #379) ──────────────────────────────────────────

    /// Require (or stop requiring) encrypted submissions for a data_type.
    ///
    /// Off by default — plaintext `submit_data`/`batch_submit_data` behave
    /// exactly as before for any data_type that never opts in. Once enabled,
    /// plaintext submissions for that data_type are refused and only
    /// `submit_encrypted_data` is accepted, for data types whose values are
    /// sensitive (private valuations, confidential off-chain metrics, etc.)
    /// and should not sit in plaintext on a public ledger.
    pub fn set_encryption_required(env: Env, admin: Address, data_type: Symbol, required: bool) {
        Self::require_admin(&env, &admin);
        env.storage().instance().set(
            &StorageKey::EncryptionRequired(data_type.clone()),
            &required,
        );
        env.events().publish(
            (Symbol::new(&env, "encryption_required_updated"),),
            EncryptionRequiredUpdated {
                data_type,
                required,
            },
        );
    }

    /// Whether `data_type` currently requires encrypted submissions.
    pub fn get_encryption_required(env: Env, data_type: Symbol) -> bool {
        Self::encryption_required(&env, &data_type)
    }

    /// Admin-only: Invalidate all oracle data points for a given (data_type, key) pair.
    /// This removes bad or stale data from storage, preventing it from being used
    /// in future trigger verifications or aggregations.
    pub fn invalidate_data(env: Env, admin: Address, data_type: Symbol, key: String) {
        Self::require_admin(&env, &admin);

        let storage_key = StorageKey::DataPoints(data_type.clone(), key.clone());
        env.storage().persistent().remove(&storage_key);

        env.events().publish(
            (Symbol::new(&env, "oracle_data_invalidated"),),
            (data_type, key),
        );
    }

    /// Submit an encrypted data point for a (data_type, key) pair.
    ///
    /// The contract never sees the plaintext value: `ciphertext` and `nonce`
    /// are opaque to it and stored as-is. Encryption/decryption happens
    /// entirely off-chain, between whichever parties hold the key for this
    /// data_type — the contract's only job is tamper-evident storage and
    /// making explicit, at the type level, that a submission is encrypted so
    /// a consumer never mistakes ciphertext for a usable value. Encrypted
    /// submissions are not fed into `verify_trigger`/`get_aggregated`, since
    /// aggregation and threshold comparison require the plaintext value.
    ///
    /// Confidence and timestamp validation mirror `submit_data`.
    pub fn submit_encrypted_data(
        env: Env,
        oracle: Address,
        data_type: Symbol,
        key: String,
        ciphertext: Bytes,
        nonce: BytesN<12>,
        confidence: u32,
        timestamp: u64,
    ) {
        oracle.require_auth();
        Self::require_data_type_active(&env, &data_type);
        if confidence == 0 || confidence > 100 {
            panic_with_error!(&env, Error::InvalidConfidence);
        }

        // Validate Symbol lengths (#502, #565).
        Self::validate_symbol_len(&env, &data_type);
        Self::validate_key_len(&env, &key);

        if timestamp == 0 {
            panic_with_error!(&env, Error::InvalidTimestamp);
        }

        let now = env.ledger().timestamp();
        if timestamp > now {
            panic_with_error!(&env, Error::InvalidTimestamp);
        }
        let ninety_days = 90 * 24 * 60 * 60;
        if timestamp < now.saturating_sub(ninety_days) {
            panic_with_error!(&env, Error::InvalidTimestamp);
        }

        let oracle_key = StorageKey::Oracle(data_type.clone(), oracle.clone());
        let entry: OracleEntry = env
            .storage()
            .persistent()
            .get(&oracle_key)
            .unwrap_or_else(|| panic_with_error!(&env, Error::OracleNotRegistered));
        if !entry.active {
            panic_with_error!(&env, Error::Unauthorized);
        }
        env.storage()
            .persistent()
            .extend_ttl(&oracle_key, TTL_THRESHOLD, TTL_EXTEND_TO);

        Self::enforce_rate_limit(&env, &data_type, &key, &oracle, now);

        // Issue #459: same stale-submission gate as `submit_data`.
        let max_data_age = Self::effective_max_age(&env, &data_type);
        if now.saturating_sub(timestamp) > max_data_age {
            Self::handle_stale_submission(&env, &oracle, &data_type, timestamp, max_data_age);
            return;
        }

        let dp_key = StorageKey::EncryptedDataPoints(data_type.clone(), key.clone());
        let points: Vec<EncryptedOracleDataPoint> = env
            .storage()
            .persistent()
            .get(&dp_key)
            .unwrap_or_else(|| Vec::new(&env));

        let new_point = EncryptedOracleDataPoint {
            oracle: oracle.clone(),
            ciphertext,
            nonce,
            confidence,
            timestamp,
        };
        let mut retained: Vec<EncryptedOracleDataPoint> = Vec::new(&env);
        for i in 0..points.len() {
            let point = points.get_unchecked(i);
            if point.oracle == oracle || now.saturating_sub(point.timestamp) > max_data_age {
                continue;
            }
            let oracle_key = StorageKey::Oracle(data_type.clone(), point.oracle.clone());
            if env
                .storage()
                .persistent()
                .get::<_, OracleEntry>(&oracle_key)
                .map(|entry| entry.active)
                .unwrap_or(false)
            {
                retained.push_back(point);
            }
        }
        while retained.len() >= MAX_DATA_POINTS {
            retained.pop_front();
        }
        retained.push_back(new_point);

        env.storage().persistent().set(&dp_key, &retained);
        env.storage()
            .persistent()
            .extend_ttl(&dp_key, TTL_THRESHOLD, TTL_EXTEND_TO);

        // Issue #459: fresh submission clears any accumulated stale count.
        Self::reset_stale_count(&env, &oracle, &data_type);

        env.events().publish(
            (Symbol::new(&env, "oracle_encrypted_data_submitted"),),
            OracleEncryptedDataSubmitted {
                oracle,
                data_type,
                key,
                confidence,
                timestamp,
            },
        );
    }

    /// Return all encrypted submissions stored for (data_type, key), for an
    /// off-chain consumer holding the decryption key to decrypt and verify.
    pub fn get_encrypted_data(
        env: Env,
        data_type: Symbol,
        key: String,
    ) -> Vec<EncryptedOracleDataPoint> {
        env.storage()
            .persistent()
            .get(&StorageKey::EncryptedDataPoints(data_type, key))
            .unwrap_or_else(|| Vec::new(&env))
    }

    /// Return the retained plaintext readings for (data_type, key).
    pub fn get_data_points(env: Env, data_type: Symbol, key: String) -> Vec<OracleDataPoint> {
        env.storage()
            .persistent()
            .get(&StorageKey::DataPoints(data_type, key))
            .unwrap_or_else(|| Vec::new(&env))
    }

    /// Resolve conflicting oracle readings for the same key using consensus/median (#689).
    pub fn resolve_conflicting_readings(env: Env, data_type: Symbol, key: String) -> i128 {
        Self::get_median_value(&env, &data_type, &key)
    }

    // ── Verification ─────────────────────────────────────────────────────────

    /// Evaluate whether the aggregated oracle value satisfies a trigger condition.
    ///
    /// This is the single entry point the Claims Processor uses to decide
    /// whether a policy should payout. The function reads the aggregated value
    /// for the requested `(data_type, key)` pair and compares it to the
    /// configured threshold using the requested comparison operator.
    ///
    /// The comparison is performed on the same fixed-point numeric units used
    /// for oracle submissions, so the threshold and observed value should be
    /// expressed in the same precision. `LessThan`, `GreaterThan`, and `Equal`
    /// apply the standard relational comparison directly, while
    /// `EqualWithTolerance` treats the condition as satisfied when the
    /// absolute difference between the aggregated value and the threshold is
    /// less than or equal to the supplied tolerance.
    ///
    /// The return value is `true` when the condition is met and `false`
    /// otherwise.
    pub fn verify_trigger(
        env: Env,
        data_type: Symbol,
        key: String,
        condition: TriggerCondition,
    ) -> bool {
        Self::require_data_type_active(&env, &data_type);
        // Reject evaluation when EncryptionRequired is enabled — plaintext
        // DataPoints from before the flag was set must not be used (#463).
        if Self::encryption_required(&env, &data_type) {
            panic_with_error!(&env, Error::NoDataAvailable);
        }

        // Enforce minimum oracle participation before aggregation so a single
        // oracle cannot unilaterally determine the outcome.
        let min_count = Self::effective_min_oracle_count(&env, &data_type);
        let points: Vec<OracleDataPoint> = env
            .storage()
            .persistent()
            .get(&StorageKey::DataPoints(data_type.clone(), key.clone()))
            .unwrap_or_else(|| panic_with_error!(&env, Error::NoDataAvailable));
        let max_data_age = Self::effective_max_age(&env, &data_type);
        let now = env.ledger().timestamp();
        let min_confidence_val: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::MinConfidence)
            .unwrap_or(0);
        let mut eligible_count = 0u32;
        for i in 0..points.len() {
            let p = points.get_unchecked(i);
            if now.saturating_sub(p.timestamp) <= max_data_age && p.confidence >= min_confidence_val
            {
                let oracle_key = StorageKey::Oracle(data_type.clone(), p.oracle.clone());
                if let Some(entry) = env
                    .storage()
                    .persistent()
                    .get::<_, OracleEntry>(&oracle_key)
                {
                    if entry.active && !Self::oracle_offline(&env, &data_type, &p.oracle) {
                        eligible_count += 1;
                    }
                }
            }
        }
        if eligible_count < min_count {
            panic_with_error!(&env, Error::NoDataAvailable);
        }

        let median = Self::get_median_value(&env, &data_type, &key);
        let result = match condition.comparison {
            TriggerComparison::LessThan => median < condition.threshold,
            TriggerComparison::GreaterThan => median > condition.threshold,
            TriggerComparison::Equal => median == condition.threshold,
            TriggerComparison::EqualWithTolerance => {
                let diff = median.saturating_sub(condition.threshold);
                diff.abs() <= condition.tolerance
            }
        };

        // Update reputation for all contributing oracles
        let points: Vec<OracleDataPoint> = env
            .storage()
            .persistent()
            .get(&StorageKey::DataPoints(data_type.clone(), key.clone()))
            .unwrap_or_else(|| Vec::new(&env));

        let max_data_age = Self::effective_max_age(&env, &data_type);
        let now = env.ledger().timestamp();
        let min_confidence: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::MinConfidence)
            .unwrap_or(0);

        let tolerance = condition.tolerance;
        for i in 0..points.len() {
            let p = points.get_unchecked(i);
            if now.saturating_sub(p.timestamp) <= max_data_age && p.confidence >= min_confidence {
                let oracle_key = StorageKey::Oracle(data_type.clone(), p.oracle.clone());
                if let Some(entry) = env
                    .storage()
                    .persistent()
                    .get::<_, OracleEntry>(&oracle_key)
                {
                    if entry.active {
                        // Oracle is accurate if its value is within tolerance of the median
                        let diff = (p.value - median).abs();
                        let accurate = diff <= tolerance;
                        Self::update_reputation(&env, &p.oracle, &data_type, accurate);
                    }
                }
            }
        }

        result
    }

    /// Like `verify_trigger` but also returns the aggregated oracle data —
    /// including the aggregated `confidence` score — alongside the boolean
    /// verdict. A caller can thus act on the trigger result and reason about how
    /// trustworthy that result is in a single call, instead of having to call
    /// `get_aggregated` separately to obtain the confidence (issue #388).
    pub fn verify_trigger_with_confidence(
        env: Env,
        data_type: Symbol,
        key: String,
        condition: TriggerCondition,
    ) -> (bool, AggregatedData) {
        Self::require_data_type_active(&env, &data_type);
        let agg = Self::get_aggregated(env.clone(), data_type.clone(), key.clone());
        let median = agg.median_value;
        let result = match condition.comparison {
            TriggerComparison::LessThan => median < condition.threshold,
            TriggerComparison::GreaterThan => median > condition.threshold,
            TriggerComparison::Equal => median == condition.threshold,
            TriggerComparison::EqualWithTolerance => {
                let diff = median.saturating_sub(condition.threshold);
                diff.abs() <= condition.tolerance
            }
        };
        (result, agg)
    }

    /// Get weighted confidence score taking oracle reputation into account.
    /// Confidence scores from higher-reputation oracles contribute more weight
    /// to the final confidence value.
    pub fn reputation_weighted_confidence(env: Env, data_type: Symbol, key: String) -> u32 {
        let points: Vec<OracleDataPoint> = env
            .storage()
            .persistent()
            .get(&StorageKey::DataPoints(data_type.clone(), key.clone()))
            .unwrap_or_else(|| panic_with_error!(&env, Error::NoDataAvailable));
        if points.is_empty() {
            panic_with_error!(&env, Error::NoDataAvailable);
        }

        let max_data_age = Self::effective_max_age(&env, &data_type);
        let now = env.ledger().timestamp();
        let min_confidence: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::MinConfidence)
            .unwrap_or(0);

        let mut weighted_sum: u64 = 0;
        let mut total_weight: u64 = 0;

        for i in 0..points.len().min(100) {
            let p = points.get_unchecked(i);
            if now.saturating_sub(p.timestamp) <= max_data_age && p.confidence >= min_confidence {
                let oracle_key = StorageKey::Oracle(data_type.clone(), p.oracle.clone());
                if let Some(entry) = env
                    .storage()
                    .persistent()
                    .get::<_, OracleEntry>(&oracle_key)
                {
                    if entry.active && !Self::oracle_offline(&env, &data_type, &p.oracle) {
                        // Use effective weight which factors in oracle reputation
                        let effective_weight = Self::get_effective_weight(
                            env.clone(),
                            p.oracle.clone(),
                            data_type.clone(),
                        );
                        weighted_sum = weighted_sum
                            .saturating_add((p.confidence as u64) * (effective_weight as u64));
                        total_weight = total_weight.saturating_add(effective_weight as u64);
                    }
                }
            }
        }

        if total_weight == 0 {
            return 0;
        }

        ((weighted_sum / total_weight) as u32).min(1000)
    }

    /// Return the most recent submission from any oracle for (data_type, key).
    /// Panics with NoDataAvailable if no submissions exist.
    pub fn get_data(env: Env, data_type: Symbol, key: String) -> OracleDataPoint {
        let points: Vec<OracleDataPoint> = env
            .storage()
            .persistent()
            .get(&StorageKey::DataPoints(data_type.clone(), key))
            .unwrap_or_else(|| panic_with_error!(&env, Error::NoDataAvailable));
        if points.is_empty() {
            panic_with_error!(&env, Error::NoDataAvailable);
        }
        // Return the most recently timestamped submission
        let mut latest = points.get_unchecked(0);
        for i in 1..points.len() {
            let p = points.get_unchecked(i);
            if p.timestamp > latest.timestamp {
                latest = p;
            }
        }
        let max_data_age = Self::effective_max_age(&env, &data_type);
        let now = env.ledger().timestamp();
        if now.saturating_sub(latest.timestamp) > max_data_age {
            panic_with_error!(&env, Error::NoDataAvailable);
        }
        latest
    }

    /// Return aggregated statistics across all oracle submissions for (data_type, key).
    pub fn get_aggregated(env: Env, data_type: Symbol, key: String) -> AggregatedData {
        // When EncryptionRequired is enabled for this data type, old plaintext
        // submissions stored before the flag was set must not be included in
        // aggregation — they would leak sensitive data alongside new encrypted
        // submissions (#463). EncryptedDataPoints are ciphertext and cannot be
        // aggregated on-chain, so this function has nothing to aggregate.
        if Self::encryption_required(&env, &data_type) {
            panic_with_error!(&env, Error::NoDataAvailable);
        }

        let points: Vec<OracleDataPoint> = env
            .storage()
            .persistent()
            .get(&StorageKey::DataPoints(data_type.clone(), key.clone()))
            .unwrap_or_else(|| panic_with_error!(&env, Error::NoDataAvailable));
        if points.is_empty() {
            panic_with_error!(&env, Error::NoDataAvailable);
        }

        let max_data_age = Self::effective_max_age(&env, &data_type);
        let now = env.ledger().timestamp();
        let min_confidence: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::MinConfidence)
            .unwrap_or(0);

        let mut values = [(0i128, 0u32); 100];
        let mut timestamps = [0u64; 100];
        let mut n = 0;

        let mut oracle_count = 0u32;
        let mut min_confidence_val = 100u32;
        let mut weighted_confidence_sum: u128 = 0;
        let mut total_weight_sum: u128 = 0;
        let mut last_updated = 0u64;

        let points_cap = points.len().min(MAX_DATA_POINTS);
        for i in 0..points_cap {
            let p = points.get_unchecked(i);
            if now.saturating_sub(p.timestamp) <= max_data_age && p.confidence >= min_confidence {
                let oracle_key = StorageKey::Oracle(data_type.clone(), p.oracle.clone());
                if let Some(entry) = env
                    .storage()
                    .persistent()
                    .get::<_, OracleEntry>(&oracle_key)
                {
                    if entry.active && !Self::oracle_offline(&env, &data_type, &p.oracle) {
                        oracle_count += 1;
                        min_confidence_val = min_confidence_val.min(p.confidence);
                        last_updated = last_updated.max(p.timestamp);
                        weighted_confidence_sum += (p.confidence as u128) * (entry.weight as u128);
                        total_weight_sum += entry.weight as u128;

                        if n >= 100 {
                            panic_with_error!(env, Error::TooManyOracles);
                        }
                        values[n] = (p.value, entry.weight);
                        timestamps[n] = p.timestamp;
                        n += 1;
                    }
                }
            }
        }

        n = Self::filter_outliers(&env, &data_type, &mut values, &mut timestamps, n);
        let total_weight: u32 = values[0..n].iter().map(|&(_, wt)| wt).sum();

        let min_oracle_count: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::MinOracleCount)
            .unwrap_or(1);
        if (n as u32) < min_oracle_count || n == 0 || total_weight == 0 {
            panic_with_error!(env, Error::NoDataAvailable);
        }

        // Aggregate through the same dispatcher `verify_trigger` uses, so the
        // value reported here can never disagree with the value a claim is
        // actually evaluated against. This previously computed its own median
        // inline, which silently ignored the configured aggregation method.
        let active_values = &mut values[0..n];
        let active_timestamps = &timestamps[0..n];
        let median_value = match Self::effective_aggregation_method(&env, &data_type) {
            AggregationMethod::WeightedMedian => Self::weighted_median(active_values, total_weight),
            AggregationMethod::WeightedAverage => {
                Self::weighted_average(active_values, total_weight)
            }
            AggregationMethod::Mean => Self::mean(active_values),
            AggregationMethod::TimeWeightedAverage => {
                Self::time_weighted_average(&env, active_values, active_timestamps)
            }
        };

        let confidence = match weighted_confidence_sum.checked_div(total_weight_sum) {
            Some(c) => u32::try_from(c).unwrap_or(u32::MAX),
            None => 0u32,
        };

        let oracle_list: Vec<Address> = env
            .storage()
            .instance()
            .get(&StorageKey::OracleList(data_type))
            .unwrap_or_else(|| Vec::new(&env));
        let active_oracle_count: u32 = oracle_list.len();

        // Calculate 95% confidence interval based on value spread and sample size
        let (ci_lower, ci_upper) =
            Self::calculate_confidence_interval(&mut values[0..n], total_weight, median_value);

        AggregatedData {
            median_value,
            oracle_count,
            active_oracle_count,
            confidence,
            min_confidence: min_confidence_val,
            last_updated,
            confidence_interval_lower: ci_lower,
            confidence_interval_upper: ci_upper,
        }
    }

    /// Like `verify_trigger` but panics with `StaleData` if the newest submission
    /// is older than `max_age_seconds`. Use this in parametric claim paths that
    /// require fresh oracle data.
    pub fn verify_trigger_fresh(
        env: Env,
        data_type: Symbol,
        key: String,
        condition: TriggerCondition,
        max_age_seconds: u64,
    ) -> bool {
        Self::require_data_type_active(&env, &data_type);
        // Reject evaluation when EncryptionRequired is enabled — plaintext
        // DataPoints from before the flag was set must not be used for
        // trigger evaluation (#463).
        if Self::encryption_required(&env, &data_type) {
            panic_with_error!(&env, Error::NoDataAvailable);
        }

        let dp_key = StorageKey::DataPoints(data_type.clone(), key.clone());
        let points: Vec<OracleDataPoint> = env
            .storage()
            .persistent()
            .get(&dp_key)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NoDataAvailable));
        if points.is_empty() {
            panic_with_error!(&env, Error::NoDataAvailable);
        }

        // Enforce minimum oracle participation before aggregation so a single
        // oracle cannot unilaterally determine the outcome.
        let min_count = Self::effective_min_oracle_count(&env, &data_type);
        let now = env.ledger().timestamp();
        let max_data_age = Self::effective_max_age(&env, &data_type);
        let min_confidence_val: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::MinConfidence)
            .unwrap_or(0);
        let mut eligible_count = 0u32;
        for i in 0..points.len() {
            let p = points.get_unchecked(i);
            if now.saturating_sub(p.timestamp) <= max_data_age && p.confidence >= min_confidence_val
            {
                let oracle_key = StorageKey::Oracle(data_type.clone(), p.oracle.clone());
                if let Some(entry) = env
                    .storage()
                    .persistent()
                    .get::<_, OracleEntry>(&oracle_key)
                {
                    if entry.active && !Self::oracle_offline(&env, &data_type, &p.oracle) {
                        eligible_count += 1;
                    }
                }
            }
        }
        if eligible_count < min_count {
            panic_with_error!(&env, Error::NoDataAvailable);
        }

        let mut latest_ts = 0u64;
        for i in 0..points.len() {
            let ts = points.get_unchecked(i).timestamp;
            if ts > latest_ts {
                latest_ts = ts;
            }
        }
        if now.saturating_sub(latest_ts) > max_age_seconds {
            panic_with_error!(&env, Error::StaleData);
        }

        let median = Self::get_median_value(&env, &data_type, &key);
        let result = match condition.comparison {
            TriggerComparison::LessThan => median < condition.threshold,
            TriggerComparison::GreaterThan => median > condition.threshold,
            TriggerComparison::Equal => median == condition.threshold,
            TriggerComparison::EqualWithTolerance => {
                let diff = median.saturating_sub(condition.threshold);
                diff.abs() <= condition.tolerance
            }
        };

        // Emit event for verification result to enable monitoring and auditing
        env.events().publish(
            (Symbol::new(&env, "verification_result"),),
            (data_type.clone(), key, result, median, condition.threshold),
        );

        // Update reputation for all contributing oracles
        let max_data_age = Self::effective_max_age(&env, &data_type);
        let min_confidence: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::MinConfidence)
            .unwrap_or(0);

        let tolerance = condition.tolerance;
        for i in 0..points.len() {
            let p = points.get_unchecked(i);
            if now.saturating_sub(p.timestamp) <= max_data_age && p.confidence >= min_confidence {
                let oracle_key = StorageKey::Oracle(data_type.clone(), p.oracle.clone());
                if let Some(entry) = env
                    .storage()
                    .persistent()
                    .get::<_, OracleEntry>(&oracle_key)
                {
                    if entry.active {
                        let diff = (p.value - median).abs();
                        let accurate = diff <= tolerance;
                        Self::update_reputation(&env, &p.oracle, &data_type, accurate);
                    }
                }
            }
        }

        result
    }

    /// Batch-verify multiple oracle readings in a single invocation (#683).
    /// Eliminates per-reading cross-contract call overhead for complex claims.
    ///
    /// Panics with `BatchTooLarge` above `MAX_ORACLE_VERIFY_BATCH` queries so an
    /// oversized batch fails with a typed error instead of exhausting the
    /// network's per-transaction limits (issue #982).
    pub fn batch_verify_fresh(env: Env, queries: Vec<OracleReadingQuery>) -> Vec<bool> {
        if queries.len() > MAX_ORACLE_VERIFY_BATCH {
            panic_with_error!(&env, Error::BatchTooLarge);
        }
        let mut results = Vec::new(&env);
        for i in 0..queries.len() {
            let q = queries.get_unchecked(i);
            let res = Self::verify_trigger_fresh(
                env.clone(),
                q.data_type,
                q.key,
                q.condition,
                q.staleness_threshold,
            );
            results.push_back(res);
        }
        results
    }

    /// Submit data for multiple keys in one call.
    /// Each tuple: (key, value, confidence, timestamp). Every item goes through
    /// the exact same validation, rate-limit, monotonic-timestamp, staleness,
    /// and cross-validation pipeline as `submit_data`.
    ///
    /// Atomicity: Soroban reverts the entire transaction on any panic/error, so
    /// an invalid element aborts the whole batch with zero partial writes.
    pub fn batch_submit_data(
        env: Env,
        oracle: Address,
        data_type: Symbol,
        submissions: Vec<(String, i128, u32, u64)>,
    ) {
        Self::require_oracle_for_plain_submit(&env, &oracle, &data_type);
        let now = env.ledger().timestamp();
        let mut any_stored = false;

        for i in 0..submissions.len() {
            let (key, value, confidence, timestamp) = submissions.get_unchecked(i);
            if Self::validate_and_store_plain_reading(
                &env, &oracle, &data_type, &key, value, confidence, timestamp, now,
            ) {
                any_stored = true;
            }
        }

        if any_stored {
            Self::reset_stale_count(&env, &oracle, &data_type);
        }
    }

    /// Shared pre-flight authorization and data-type checks for `submit_data`
    /// and `batch_submit_data` (#898).
    fn require_oracle_for_plain_submit(env: &Env, oracle: &Address, data_type: &Symbol) {
        oracle.require_auth();
        // Validate data_type is non-empty before any storage lookup (#588).
        Self::validate_symbol_len(env, data_type);
        Self::require_data_type_active(env, data_type);
        if Self::encryption_required(env, data_type) {
            panic_with_error!(env, Error::EncryptionRequiredForType);
        }
        // SECURITY FIX: Verify oracle is registered and active for THIS specific data_type.
        let oracle_key = StorageKey::Oracle(data_type.clone(), oracle.clone());
        let entry: OracleEntry = env
            .storage()
            .persistent()
            .get(&oracle_key)
            .unwrap_or_else(|| panic_with_error!(env, Error::OracleNotRegistered));
        if !entry.active {
            panic_with_error!(env, Error::Unauthorized);
        }
        // Keep the registration alive alongside the readings it authorized.
        env.storage()
            .persistent()
            .extend_ttl(&oracle_key, TTL_THRESHOLD, TTL_EXTEND_TO);
    }

    /// Single source of truth for per-reading validation, rate limiting,
    /// monotonic timestamp checking, staleness handling, storage, cross-validation,
    /// and event emission for both `submit_data` and `batch_submit_data` (#898).
    /// Returns `true` if the reading was stored, or `false` if it was handled
    /// as a stale submission.
    #[allow(clippy::too_many_arguments)]
    fn validate_and_store_plain_reading(
        env: &Env,
        oracle: &Address,
        data_type: &Symbol,
        key: &String,
        value: i128,
        confidence: u32,
        timestamp: u64,
        now: u64,
    ) -> bool {
        // Bound the key before it is used to build a persistent storage entry (#565).
        Self::validate_key_len(env, key);
        if confidence == 0 || confidence > 100 {
            panic_with_error!(env, Error::InvalidConfidence);
        }

        // Check global MAX_DATA_VALUE first so `value.abs()` cannot overflow on `i128::MIN`.
        if !(-MAX_DATA_VALUE..=MAX_DATA_VALUE).contains(&value) {
            panic_with_error!(env, Error::InvalidInput);
        }
        // SECURITY FIX (issue #839): Validate data_value against per-data-type range.
        let type_max = Self::get_data_type_max(env, data_type);
        if value.abs() > type_max {
            panic_with_error!(env, Error::InvalidInput);
        }

        // Zero-timestamp oracle readings are rejected (issue #735).
        if timestamp == 0 {
            panic_with_error!(env, Error::InvalidTimestamp);
        }

        let future_buffer: u64 = env
            .storage()
            .instance()
            .get(&StorageKey::TimestampFutureBuffer)
            .unwrap_or(60);
        if timestamp > now.saturating_add(future_buffer) {
            panic_with_error!(env, Error::InvalidTimestamp);
        }
        let max_timestamp_age: u64 = Self::effective_max_timestamp_age(env, data_type);
        if timestamp < now.saturating_sub(max_timestamp_age) {
            panic_with_error!(env, Error::InvalidTimestamp);
        }

        Self::enforce_rate_limit(env, data_type, key, oracle, now);

        // Issue #775: monotonic reading-timestamp per (data_type, key, oracle).
        Self::require_strictly_newer_reading(env, data_type, key, oracle, timestamp);

        // Issue #459: stale-submission gate.
        let max_data_age = Self::effective_max_age(env, data_type);
        if now.saturating_sub(timestamp) > max_data_age {
            Self::handle_stale_submission(env, oracle, data_type, timestamp, max_data_age);
            return false;
        }

        let new_point = OracleDataPoint {
            oracle: oracle.clone(),
            value,
            confidence,
            timestamp,
        };
        Self::store_plain_reading(env, data_type, key, new_point, now, max_data_age);
        Self::record_reading_timestamp(env, data_type, key, oracle, timestamp);

        // Check cross-validation rules after storing new data.
        Self::check_cross_validation(env, data_type, key);

        env.events().publish(
            (Symbol::new(env, "oracle_data_submitted"),),
            OracleDataSubmitted {
                oracle: oracle.clone(),
                data_type: data_type.clone(),
                key: key.clone(),
                value,
                confidence,
                timestamp,
            },
        );

        true
    }

    /// Upgrade the contract WASM in-place. Only the admin may call this.
    /// Storage is preserved across upgrades; only the execution code changes.
    ///
    /// If a guardian threshold > 0 is configured (`set_guardians`), this call
    /// does not upgrade immediately — it registers the upgrade as pending and
    /// requires `threshold` guardians to call `approve_upgrade` before the
    /// WASM is actually replaced, guarding this irreversible operation
    /// against a single compromised admin key.
    pub fn upgrade(env: Env, admin: Address, new_wasm_hash: BytesN<32>) {
        Self::require_admin(&env, &admin);

        let threshold: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::GuardianThreshold)
            .unwrap_or(0);
        if threshold == 0 {
            env.deployer().update_current_contract_wasm(new_wasm_hash);
            return;
        }

        let pending = PendingUpgrade {
            new_wasm_hash,
            approvals: Vec::new(&env),
        };
        env.storage()
            .instance()
            .set(&StorageKey::PendingUpgrade, &pending);
    }

    /// List all registered oracle addresses for a specific data_type.
    pub fn get_oracles(env: Env, data_type: Symbol) -> Vec<Address> {
        env.storage()
            .instance()
            .get(&StorageKey::OracleList(data_type))
            .unwrap_or_else(|| Vec::new(&env))
    }

    /// Return the current admin address. Panics with `NotInitialized` if the contract has not been set up.
    pub fn get_admin(env: Env) -> Address {
        env.storage()
            .instance()
            .get(&StorageKey::Admin)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotInitialized))
    }

    // ── Oracle Reputation ────────────────────────────────────────────────────

    /// Get the reputation score for an oracle.
    pub fn get_reputation(env: Env, oracle: Address, data_type: Symbol) -> OracleReputation {
        let key = StorageKey::Reputation(data_type.clone(), oracle.clone());
        env.storage()
            .persistent()
            .get(&key)
            .unwrap_or(OracleReputation {
                oracle,
                data_type,
                total_submissions: 0,
                accurate_submissions: 0,
                score: 500, // Default 50% score for new oracles
                last_updated: 0,
            })
    }

    /// Update oracle reputation based on whether submission was accurate.
    /// Called internally after aggregation to track oracle performance.
    fn update_reputation(env: &Env, oracle: &Address, data_type: &Symbol, accurate: bool) {
        let key = StorageKey::Reputation(data_type.clone(), oracle.clone());
        let mut rep: OracleReputation =
            env.storage()
                .persistent()
                .get(&key)
                .unwrap_or(OracleReputation {
                    oracle: oracle.clone(),
                    data_type: data_type.clone(),
                    total_submissions: 0,
                    accurate_submissions: 0,
                    score: 500,
                    last_updated: 0,
                });

        rep.total_submissions += 1;
        if accurate {
            rep.accurate_submissions += 1;
        }
        // Calculate score as basis points (0-1000)
        if let Some(score) = (rep.accurate_submissions * 1000).checked_div(rep.total_submissions) {
            rep.score = score as u32;
        }
        rep.last_updated = env.ledger().timestamp();

        env.storage().persistent().set(&key, &rep);
        env.storage()
            .persistent()
            .extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);

        env.events().publish(
            (Symbol::new(env, "reputation_updated"),),
            ReputationUpdated {
                oracle: oracle.clone(),
                data_type: data_type.clone(),
                score: rep.score,
                accurate: rep.accurate_submissions,
                total: rep.total_submissions,
            },
        );
    }

    /// Get the effective weight of an oracle, adjusted by reputation.
    /// Oracles with higher reputation get higher effective weights.
    pub fn get_effective_weight(env: Env, oracle: Address, data_type: Symbol) -> u32 {
        let oracle_key = StorageKey::Oracle(data_type.clone(), oracle.clone());
        let entry: OracleEntry = env
            .storage()
            .persistent()
            .get(&oracle_key)
            .unwrap_or_else(|| panic_with_error!(&env, Error::OracleNotRegistered));

        let rep = Self::get_reputation(env.clone(), oracle.clone(), data_type);
        // Effective weight = base weight * (score / 1000), minimum 1
        let effective = (entry.weight as u64 * rep.score as u64) / 1000;
        core::cmp::max(effective as u32, 1)
    }

    // ── Internal helpers ─────────────────────────────────────────────────────

    /// Validate that an address has a valid Stellar format (56-char, starts with G or C).
    fn validate_stellar_address(env: &Env, address: &Address) {
        let addr_str = address.to_string();

        if addr_str.len() != 56 {
            panic_with_error!(env, Error::InvalidAddress);
        }

        let mut buf = [0u8; 56];
        addr_str.copy_into_slice(&mut buf);

        if buf[0] != b'G' && buf[0] != b'C' {
            panic_with_error!(env, Error::InvalidAddress);
        }
    }

    fn validate_contract_address(env: &Env, address: &Address) {
        let addr_str = address.to_string();

        if addr_str.len() != 56 {
            panic_with_error!(env, Error::InvalidAddress);
        }

        let mut buf = [0u8; 56];
        addr_str.copy_into_slice(&mut buf);

        if buf[0] != b'C' {
            panic_with_error!(env, Error::InvalidAddress);
        }
    }

    /// Issue #775: panic with `StaleReadingTimestamp` if this `oracle` has
    /// already published a reading for `(data_type, key)` whose timestamp is
    /// greater than or equal to `new_timestamp`. First submission (no prior
    /// value) is always accepted. Call before `store_plain_reading` so stale
    /// readings never reach the aggregator.
    fn require_strictly_newer_reading(
        env: &Env,
        data_type: &Symbol,
        key: &String,
        oracle: &Address,
        new_timestamp: u64,
    ) {
        let storage_key =
            StorageKey::LastReadingTimestamp(data_type.clone(), key.clone(), oracle.clone());
        if let Some(last) = env.storage().persistent().get::<_, u64>(&storage_key) {
            if new_timestamp <= last {
                panic_with_error!(env, Error::StaleReadingTimestamp);
            }
        }
    }

    /// Issue #775: record the accepted reading's timestamp as the oracle's
    /// new high-water mark for this stream. Only called after every other
    /// gate accepts the submission so a rejected reading does not advance
    /// the monotonic guard and let a later legitimate reading be rejected.
    fn record_reading_timestamp(
        env: &Env,
        data_type: &Symbol,
        key: &String,
        oracle: &Address,
        timestamp: u64,
    ) {
        let storage_key =
            StorageKey::LastReadingTimestamp(data_type.clone(), key.clone(), oracle.clone());
        env.storage().persistent().set(&storage_key, &timestamp);
        env.storage()
            .persistent()
            .extend_ttl(&storage_key, TTL_THRESHOLD, TTL_EXTEND_TO);
    }

    /// Enforce the per-(data_type, key, oracle) submission cooldown: panics with
    /// `RateLimited` if `oracle` submitted for this `(data_type, key)` stream
    /// more recently than `get_min_submit_interval()` seconds ago, otherwise
    /// records `now` as the new last-submission time for the stream and updates
    /// the per-(data_type, oracle) activity timestamp used by `oracle_offline`
    /// (issue #834).
    fn enforce_rate_limit(env: &Env, data_type: &Symbol, key: &String, oracle: &Address, now: u64) {
        let min_interval = Self::get_min_submit_interval(env.clone());
        let rate_key =
            StorageKey::LastKeySubmission(data_type.clone(), key.clone(), oracle.clone());
        if let Some(last) = env.storage().persistent().get::<_, u64>(&rate_key) {
            if now.saturating_sub(last) < min_interval {
                panic_with_error!(env, Error::RateLimited);
            }
        }
        env.storage().persistent().set(&rate_key, &now);
        env.storage()
            .persistent()
            .extend_ttl(&rate_key, TTL_THRESHOLD, TTL_EXTEND_TO);

        let activity_key = StorageKey::LastSubmission(data_type.clone(), oracle.clone());
        env.storage().persistent().set(&activity_key, &now);
        env.storage()
            .persistent()
            .extend_ttl(&activity_key, TTL_THRESHOLD, TTL_EXTEND_TO);
    }

    /// Delete an oracle's registration entry and activity marker and drop it
    /// from its data_type's oracle list. Used by `remove_oracle`; see its
    /// docs for what is intentionally retained. Panics if the oracle was
    /// never registered.
    fn delete_oracle(env: &Env, data_type: &Symbol, oracle: &Address) {
        let key = StorageKey::Oracle(data_type.clone(), oracle.clone());
        if !env.storage().persistent().has(&key) {
            panic_with_error!(env, Error::OracleNotRegistered);
        }
        env.storage().persistent().remove(&key);
        env.storage()
            .persistent()
            .remove(&StorageKey::LastSubmission(
                data_type.clone(),
                oracle.clone(),
            ));

        let list_key = StorageKey::OracleList(data_type.clone());
        let list: Vec<Address> = env
            .storage()
            .instance()
            .get(&list_key)
            .unwrap_or_else(|| Vec::new(env));
        let mut pruned: Vec<Address> = Vec::new(env);
        for addr in list.iter() {
            if addr != *oracle {
                pruned.push_back(addr);
            }
        }
        env.storage().instance().set(&list_key, &pruned);
    }

    /// Mark an oracle inactive and drop it from its data_type's oracle list.
    /// Historical data is retained. Panics if the oracle was never registered.
    fn deactivate_oracle(env: &Env, data_type: &Symbol, oracle: &Address) {
        let env = env.clone();
        let data_type = data_type.clone();
        let oracle = oracle.clone();
        let key = StorageKey::Oracle(data_type.clone(), oracle.clone());
        let mut entry: OracleEntry = env
            .storage()
            .persistent()
            .get(&key)
            .unwrap_or_else(|| panic_with_error!(&env, Error::OracleNotRegistered));
        entry.active = false;
        env.storage().persistent().set(&key, &entry);
        env.storage()
            .persistent()
            .extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);

        let list: Vec<Address> = env
            .storage()
            .instance()
            .get(&StorageKey::OracleList(data_type.clone()))
            .unwrap_or_else(|| Vec::new(&env));
        let mut pruned: Vec<Address> = Vec::new(&env);
        for addr in list.iter() {
            if addr != oracle {
                pruned.push_back(addr);
            }
        }
        env.storage()
            .instance()
            .set(&StorageKey::OracleList(data_type.clone()), &pruned);
    }

    fn inactivity_limit(env: &Env) -> u64 {
        env.storage()
            .instance()
            .get(&StorageKey::OracleInactivityLimit)
            .unwrap_or(0)
    }

    /// True when offline detection is on and the oracle's last accepted
    /// submission is older than the limit.
    fn oracle_offline(env: &Env, data_type: &Symbol, oracle: &Address) -> bool {
        let limit = Self::inactivity_limit(env);
        if limit == 0 {
            return false;
        }
        let Some(last) = env
            .storage()
            .persistent()
            .get::<_, u64>(&StorageKey::LastSubmission(
                data_type.clone(),
                oracle.clone(),
            ))
        else {
            // No accepted submission means there is no inactivity interval to
            // measure; newly registered oracles are not auto-deactivated.
            return false;
        };

        let now = env.ledger().timestamp();
        // Treat a clock moving backwards as zero elapsed time rather than
        // allowing unsigned arithmetic to classify the oracle as offline.
        now > last && now - last > limit
    }

    /// Symbols are capped at 32 bytes by the host; the check that matters is
    /// that an oracle identifier is never empty (#502).
    fn validate_symbol_len(env: &Env, symbol: &Symbol) {
        let xdr_len = ToXdr::to_xdr(symbol.clone(), env).len();
        // XDR: 4-byte type tag + 4-byte length + bytes padded to a multiple of 4.
        if xdr_len <= 8 || xdr_len > 8 + 32 {
            panic_with_error!(env, Error::InvalidSymbolLength);
        }
    }

    /// Reject a submission `key` that is empty or longer than [`MAX_KEY_LEN`]
    /// (issue #565), or a long-form `flight:<flight_number>:<YYYY-MM-DD>` key
    /// with a malformed or impossible calendar date such as `2026-02-31` (#1047).
    ///
    /// Applied by every entry point that writes a `(data_type, key)` storage
    /// entry, so a key is bounded and validated before it can be persisted.
    fn validate_key_len(env: &Env, key: &String) {
        if key.is_empty() || key.len() > MAX_KEY_LEN {
            panic_with_error!(env, Error::InvalidSymbolLength);
        }
        Self::validate_flight_key_date(env, key);
    }

    /// Validate that any `flight:`-prefixed key follows
    /// `flight:<flight_number>:<YYYY-MM-DD>` with a valid Gregorian date.
    pub(crate) fn validate_flight_key_date(env: &Env, key: &String) {
        let len = key.len() as usize;
        if len < 7 {
            return;
        }
        let mut buf = [0u8; MAX_KEY_LEN as usize];
        key.copy_into_slice(&mut buf[..len]);
        let bytes = &buf[..len];
        if !bytes.starts_with(b"flight:") {
            return;
        }

        // Must have exactly three ':'-separated segments: flight, flight_number, YYYY-MM-DD
        let rest = &bytes[7..];
        let mut colon_pos = None;
        for (i, &b) in rest.iter().enumerate() {
            if b == b':' {
                if colon_pos.is_some() {
                    panic_with_error!(env, Error::InvalidInput);
                }
                colon_pos = Some(i);
            }
        }
        let sep = match colon_pos {
            Some(pos) if pos > 0 => pos,
            _ => panic_with_error!(env, Error::InvalidInput),
        };
        let date = &rest[sep + 1..];
        if date.len() != 10 || date[4] != b'-' || date[7] != b'-' {
            panic_with_error!(env, Error::InvalidInput);
        }

        let year = parse_ascii_u32(env, &date[0..4]);
        let month = parse_ascii_u32(env, &date[5..7]);
        let day = parse_ascii_u32(env, &date[8..10]);

        if year == 0 || !(1..=12).contains(&month) {
            panic_with_error!(env, Error::InvalidInput);
        }
        let max_day = match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 => {
                let is_leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
                if is_leap {
                    29
                } else {
                    28
                }
            }
            _ => unreachable!(),
        };
        if day == 0 || day > max_day {
            panic_with_error!(env, Error::InvalidInput);
        }
    }

    fn require_data_type_active(env: &Env, data_type: &Symbol) {
        let paused: bool = env
            .storage()
            .instance()
            .get(&StorageKey::DataTypePaused(data_type.clone()))
            .unwrap_or(false);
        if paused {
            panic_with_error!(env, Error::DataTypePaused);
        }
    }

    fn require_admin(env: &Env, caller: &Address) {
        let admin: Address = env
            .storage()
            .instance()
            .get(&StorageKey::Admin)
            .unwrap_or_else(|| panic_with_error!(env, Error::NotInitialized));
        if *caller != admin {
            panic_with_error!(env, Error::Unauthorized);
        }
        caller.require_auth();
    }

    /// Whether `data_type` currently requires `submit_encrypted_data` instead
    /// of plaintext submission. Off by default.
    fn encryption_required(env: &Env, data_type: &Symbol) -> bool {
        env.storage()
            .instance()
            .get(&StorageKey::EncryptionRequired(data_type.clone()))
            .unwrap_or(false)
    }

    /// The max data age that applies to a data type: the per-type override
    /// when set, otherwise the global value (default 7 days).
    fn effective_max_age(env: &Env, data_type: &Symbol) -> u64 {
        env.storage()
            .instance()
            .get(&StorageKey::DataTypeMaxAge(data_type.clone()))
            .unwrap_or_else(|| {
                env.storage()
                    .instance()
                    .get(&StorageKey::MaxDataAge)
                    .unwrap_or(604_800)
            })
    }

    /// The max timestamp age configured for a data type, or the global
    /// MaxTimestampAge if no per-type override is set. Defaults to 90 days.
    fn effective_max_timestamp_age(env: &Env, data_type: &Symbol) -> u64 {
        env.storage()
            .instance()
            .get(&StorageKey::DataTypeMaxTimestampAge(data_type.clone()))
            .unwrap_or_else(|| {
                env.storage()
                    .instance()
                    .get(&StorageKey::MaxTimestampAge)
                    .unwrap_or(90 * 24 * 60 * 60)
            })
    }

    /// The aggregation method configured for a data type. Weighted median is
    /// the default because it is the only one a minority of bad oracles
    /// cannot move.
    fn effective_aggregation_method(env: &Env, data_type: &Symbol) -> AggregationMethod {
        env.storage()
            .instance()
            .get(&StorageKey::AggregationMethod(data_type.clone()))
            .unwrap_or(AggregationMethod::WeightedMedian)
    }

    /// The outlier-rejection config for a data type, or disabled with the
    /// compiled-in defaults if never configured.
    fn effective_outlier_config(env: &Env, data_type: &Symbol) -> OutlierConfig {
        env.storage()
            .instance()
            .get(&StorageKey::OutlierConfig(data_type.clone()))
            .unwrap_or(OutlierConfig {
                enabled: false,
                threshold_bps: DEFAULT_OUTLIER_THRESHOLD_MULTIPLIER_BPS,
                min_sample_size: DEFAULT_OUTLIER_MIN_SAMPLE_SIZE,
            })
    }

    /// Get the maximum allowed absolute value for a data type.
    /// Returns the per-type override when set, otherwise returns a default
    /// based on the data type name, falling back to MAX_DATA_VALUE.
    fn get_data_type_max(env: &Env, data_type: &Symbol) -> i128 {
        // Check for explicit admin-configured range override
        if let Some((_, max)) = env
            .storage()
            .persistent()
            .get::<_, (i128, i128)>(&StorageKey::DataTypeRange(data_type.clone()))
        {
            return max;
        }

        // Use the shared data type registry defaults, falling back to the
        // global ceiling for unregistered data types (#1039).
        let sym_val = data_type.to_symbol_val();
        if let Ok(sym_str) = SymbolStr::try_from_val(env, &sym_val) {
            let s_str: &str = sym_str.as_ref();
            parashield_common::default_max_for_oracle_data_type(s_str)
                .unwrap_or(MAX_DATA_VALUE)
        } else {
            MAX_DATA_VALUE
        }
    }

    /// Drop statistical outliers from a batch of collected oracle values
    /// ahead of aggregation, using a MAD-based (median absolute deviation)
    /// modified z-score (issue #383). `values`/`timestamps` are the same
    /// parallel, stack-allocated buffers the aggregation methods consume;
    /// only the first `n` entries of each are live.
    ///
    /// A no-op when outlier detection is disabled for `data_type` or below
    /// `min_sample_size` live entries. Never drops enough points to leave
    /// fewer than `min_sample_size` behind — the worst offenders are
    /// removed first, so a data type in genuine turmoil still yields some
    /// aggregate rather than an empty set.
    ///
    /// Returns the number of live entries remaining at the front of each
    /// buffer; relative order among the survivors is otherwise preserved,
    /// which does not matter since every aggregation method sorts (or sums
    /// order-independently) afterward.
    fn filter_outliers(
        env: &Env,
        data_type: &Symbol,
        values: &mut [(i128, u32)],
        timestamps: &mut [u64],
        n: usize,
    ) -> usize {
        let config = Self::effective_outlier_config(env, data_type);
        if !config.enabled || n < 3 || n < config.min_sample_size as usize {
            return n;
        }

        let mut sorted_vals = [0i128; 100];
        for i in 0..n {
            sorted_vals[i] = values[i].0;
        }
        let sorted_vals = &mut sorted_vals[0..n];
        sorted_vals.sort_unstable();
        let median = if n % 2 == 1 {
            sorted_vals[n / 2]
        } else {
            (sorted_vals[n / 2 - 1] + sorted_vals[n / 2]) / 2
        };

        let mut deviations = [0i128; 100];
        for i in 0..n {
            deviations[i] = (values[i].0 - median).abs();
        }
        let dev_slice = &mut deviations[0..n];
        dev_slice.sort_unstable();
        let mad = if n % 2 == 1 {
            dev_slice[n / 2]
        } else {
            (dev_slice[n / 2 - 1] + dev_slice[n / 2]) / 2
        };
        // Deliberately no `mad == 0` short-circuit: a MAD of 0 means at
        // least half the live submissions agree exactly, which is the
        // clearest possible signal, not a reason to abstain. With
        // threshold * mad == 0, any submission that differs from the
        // median at all is flagged below — exactly right when the
        // majority is unanimous and one value is clearly not.

        let threshold = config.threshold_bps as i128;
        let min_keep = (config.min_sample_size as usize).max(1);

        // Rank live entries by deviation, worst first, so trimming toward
        // `min_keep` always drops the most extreme values. Ties are broken
        // by value, then weight: when `min_keep` cuts through a run of equally
        // deviant submissions, which of them survive must depend only on the
        // submission set, not on the order oracles happened to submit in —
        // otherwise the filtered set (and the median computed from it) would
        // be order-dependent (issue #455).
        let mut order = [0usize; 100];
        for (i, slot) in order.iter_mut().enumerate().take(n) {
            *slot = i;
        }
        let order_slice = &mut order[0..n];
        order_slice.sort_by(|&a, &b| {
            let dev_a = (values[a].0 - median).abs();
            let dev_b = (values[b].0 - median).abs();
            core::cmp::Reverse(dev_a)
                .cmp(&core::cmp::Reverse(dev_b))
                .then(values[a].0.cmp(&values[b].0))
                .then(values[a].1.cmp(&values[b].1))
        });

        let mut is_outlier = [false; 100];
        let mut flagged = 0usize;
        for &i in order_slice.iter() {
            if n - flagged <= min_keep {
                break;
            }
            let deviation = (values[i].0 - median).abs();
            if deviation.saturating_mul(10_000) > threshold.saturating_mul(mad) {
                is_outlier[i] = true;
                flagged += 1;
            } else {
                // Sorted by deviation descending — once one entry is inside
                // the threshold, every entry after it is too.
                break;
            }
        }
        if flagged == 0 {
            return n;
        }

        let mut write = 0usize;
        for read in 0..n {
            if !is_outlier[read] {
                values[write] = values[read];
                timestamps[write] = timestamps[read];
                write += 1;
            }
        }
        write
    }

    /// The effective minimum oracle count for a data type: the per-type
    /// override when set, otherwise the global value (default 1).
    fn effective_min_oracle_count(env: &Env, data_type: &Symbol) -> u32 {
        env.storage()
            .instance()
            .get(&StorageKey::DataTypeMinOracleCount(data_type.clone()))
            .unwrap_or_else(|| {
                env.storage()
                    .instance()
                    .get(&StorageKey::MinOracleCount)
                    .unwrap_or(1)
            })
    }

    /// Replace the oracle's previous reading and retain only fresh, active
    /// oracle entries up to the per-key storage cap.
    fn store_plain_reading(
        env: &Env,
        data_type: &Symbol,
        key: &String,
        new_point: OracleDataPoint,
        now: u64,
        max_data_age: u64,
    ) {
        let storage_key = StorageKey::DataPoints(data_type.clone(), key.clone());
        let points: Vec<OracleDataPoint> = env
            .storage()
            .persistent()
            .get(&storage_key)
            .unwrap_or_else(|| Vec::new(env));
        let mut retained = Vec::new(env);
        for i in 0..points.len() {
            let point = points.get_unchecked(i);
            if point.oracle == new_point.oracle
                || now.saturating_sub(point.timestamp) > max_data_age
            {
                continue;
            }
            let oracle_key = StorageKey::Oracle(data_type.clone(), point.oracle.clone());
            if env
                .storage()
                .persistent()
                .get::<_, OracleEntry>(&oracle_key)
                .map(|entry| entry.active)
                .unwrap_or(false)
            {
                retained.push_back(point);
            }
        }
        while retained.len() >= MAX_DATA_POINTS {
            retained.pop_front();
        }
        retained.push_back(new_point);
        env.storage().persistent().set(&storage_key, &retained);
        env.storage()
            .persistent()
            .extend_ttl(&storage_key, TTL_THRESHOLD, TTL_EXTEND_TO);
    }

    /// True when `get_median_value(env, data_type, key)` has enough eligible
    /// submissions to return a value instead of panicking with
    /// `NoDataAvailable`. Mirrors the freshness/confidence/active-oracle
    /// filter and `MinOracleCount` gate that `get_median_value` applies
    /// internally, so callers that need to skip rather than panic on missing
    /// or stale data (e.g. `check_cross_validation`, #853) can check first.
    fn has_eligible_oracle_data(env: &Env, data_type: &Symbol, key: &String) -> bool {
        let points: Vec<OracleDataPoint> = match env
            .storage()
            .persistent()
            .get(&StorageKey::DataPoints(data_type.clone(), key.clone()))
        {
            Some(pts) => pts,
            None => return false,
        };
        if points.is_empty() {
            return false;
        }

        let max_data_age = Self::effective_max_age(env, data_type);
        let now = env.ledger().timestamp();
        let min_confidence: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::MinConfidence)
            .unwrap_or(0);
        let min_oracle_count: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::MinOracleCount)
            .unwrap_or(1);

        let mut eligible_count: u32 = 0;
        let points_cap = points.len().min(MAX_DATA_POINTS);
        for i in 0..points_cap {
            let p = points.get_unchecked(i);
            if now.saturating_sub(p.timestamp) <= max_data_age && p.confidence >= min_confidence {
                let oracle_key = StorageKey::Oracle(data_type.clone(), p.oracle.clone());
                if let Some(entry) = env
                    .storage()
                    .persistent()
                    .get::<_, OracleEntry>(&oracle_key)
                {
                    if entry.active && !Self::oracle_offline(env, data_type, &p.oracle) {
                        eligible_count += 1;
                    }
                }
            }
        }

        eligible_count > 0 && eligible_count >= min_oracle_count
    }

    /// Compute the weighted median of active, sufficiently fresh submissions.
    fn get_median_value(env: &Env, data_type: &Symbol, key: &String) -> i128 {
        let points: Vec<OracleDataPoint> = env
            .storage()
            .persistent()
            .get(&StorageKey::DataPoints(data_type.clone(), key.clone()))
            .unwrap_or_else(|| panic_with_error!(env, Error::NoDataAvailable));
        if points.is_empty() {
            panic_with_error!(env, Error::NoDataAvailable);
        }

        let max_data_age = Self::effective_max_age(env, data_type);
        let now = env.ledger().timestamp();
        let min_confidence: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::MinConfidence)
            .unwrap_or(0);

        // Collect values and weights on the stack (capped by MAX_DATA_POINTS)
        let mut values = [(0i128, 0u32); 100];
        let mut timestamps = [0u64; 100];
        let mut n = 0;

        let points_cap = points.len().min(MAX_DATA_POINTS);
        for i in 0..points_cap {
            let p = points.get_unchecked(i);
            if now.saturating_sub(p.timestamp) <= max_data_age && p.confidence >= min_confidence {
                let oracle_key = StorageKey::Oracle(data_type.clone(), p.oracle.clone());
                if let Some(entry) = env
                    .storage()
                    .persistent()
                    .get::<_, OracleEntry>(&oracle_key)
                {
                    if entry.active && !Self::oracle_offline(env, data_type, &p.oracle) {
                        if n >= 100 {
                            panic_with_error!(env, Error::TooManyOracles);
                        }
                        // Use effective weight which factors in oracle reputation
                        let effective_weight = Self::get_effective_weight(
                            env.clone(),
                            p.oracle.clone(),
                            data_type.clone(),
                        );
                        values[n] = (p.value, effective_weight);
                        timestamps[n] = p.timestamp;
                        n += 1;
                    }
                }
            }
        }

        n = Self::filter_outliers(env, data_type, &mut values, &mut timestamps, n);
        let total_weight: u32 = values[0..n].iter().map(|&(_, wt)| wt).sum();

        let min_oracle_count: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::MinOracleCount)
            .unwrap_or(1);
        if (n as u32) < min_oracle_count || n == 0 || total_weight == 0 {
            panic_with_error!(env, Error::NoDataAvailable);
        }

        let active_values = &mut values[0..n];
        let active_timestamps = &timestamps[0..n];

        match Self::effective_aggregation_method(env, data_type) {
            AggregationMethod::WeightedMedian => Self::weighted_median(active_values, total_weight),
            AggregationMethod::WeightedAverage => {
                Self::weighted_average(active_values, total_weight)
            }
            AggregationMethod::Mean => Self::mean(active_values),
            AggregationMethod::TimeWeightedAverage => {
                Self::time_weighted_average(env, active_values, active_timestamps)
            }
        }
    }

    /// The value at the middle of cumulative weight.
    ///
    /// Because it picks an actual reported value rather than blending them, a
    /// minority of oracles cannot move the result no matter how extreme their
    /// submissions are. That property is why this is the default.
    fn weighted_median(values: &mut [(i128, u32)], total_weight: u32) -> i128 {
        // Sort on a total order — value first, then weight — so the sorted
        // sequence (and therefore the median) is a pure function of the set
        // of submissions, never of the order the storage vector happened to
        // be enumerated in (issue #455). Sorting on value alone with an
        // unstable sort leaves equal-valued entries in an arbitrary order,
        // and the exact-halves branch below — which averages `val` with its
        // successor — can then return a different answer for the same data
        // depending on oracle submission order.
        values.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
        let n = values.len();

        let half = total_weight / 2;
        let mut cumulative = 0;
        for i in 0..n {
            let (val, wt) = values[i];
            cumulative += wt;
            if cumulative > half {
                return val;
            } else if cumulative == half && total_weight.is_multiple_of(2) {
                if i + 1 < n {
                    return (val + values[i + 1].0) / 2;
                } else {
                    return val;
                }
            }
        }

        values[n - 1].0
    }

    /// `sum(value * weight) / sum(weight)`, rounded toward zero.
    ///
    /// Every submission contributes in proportion to its registered weight, so
    /// small genuine variations show up instead of being discarded. The
    /// trade-off is the one the median avoids: a single extreme value drags
    /// the result, in proportion to that oracle's weight.
    ///
    /// The accumulator is i128 and the caller has already capped the input at
    /// `MAX_DATA_POINTS` (100) with weights bounded to 100, so the running sum
    /// cannot overflow for any value an oracle can submit. `saturating_*` is
    /// used regardless rather than trusting that reasoning to hold if those
    /// bounds ever change.
    fn weighted_average(values: &[(i128, u32)], total_weight: u32) -> i128 {
        let mut weighted_sum: i128 = 0;
        for &(val, wt) in values.iter() {
            weighted_sum = weighted_sum.saturating_add(val.saturating_mul(wt as i128));
        }
        weighted_sum / (total_weight as i128)
    }

    /// Unweighted arithmetic mean — every valid submission counts equally.
    ///
    /// Use when registered weights carry no meaning for a data type and
    /// treating them as significance would be misleading.
    fn mean(values: &[(i128, u32)]) -> i128 {
        let mut sum: i128 = 0;
        for &(val, _) in values.iter() {
            sum = sum.saturating_add(val);
        }
        sum / (values.len() as i128)
    }

    /// Oracle-weight- and time-weighted average.
    ///
    /// Oracles only ever submit point-in-time observations — there is no
    /// interval or duration attached to a single reading. TWA reconstructs
    /// a time-weighted average from those snapshots: sorted by timestamp,
    /// each value is treated as holding from its own timestamp until the
    /// next (later) submission's timestamp, or until "now" for the newest
    /// one, and contributes to the average in proportion to that duration
    /// times its oracle's registered weight. A plain average (weighted or
    /// not) would let a burst of submissions clustered in a short window
    /// dominate the result as heavily as one that held for hours; TWA
    /// corrects for that by weighting on how long each value actually
    /// prevailed.
    ///
    /// `values` and `timestamps` are parallel slices (same length, same
    /// index refers to the same submission) — callers build them from the
    /// same loop that already collects `(value, weight` pairs for the
    /// other aggregation methods.
    fn time_weighted_average(env: &Env, values: &[(i128, u32)], timestamps: &[u64]) -> i128 {
        let n = values.len();
        if n == 1 {
            return values[0].0;
        }

        // Pair each (value, weight) with its timestamp and sort by time —
        // `values`/`timestamps` are capped at MAX_DATA_POINTS (100), so
        // this stays on the stack like the other aggregation methods.
        let mut by_time = [(0i128, 0u32, 0u64); 100];
        for i in 0..n {
            let (val, wt) = values[i];
            by_time[i] = (val, wt, timestamps[i]);
        }
        let active = &mut by_time[0..n];
        active.sort_unstable_by_key(|&(_, _, ts)| ts);

        let now = env.ledger().timestamp();
        let mut weighted_sum: i128 = 0;
        let mut total_weighted_duration: i128 = 0;
        for i in 0..n {
            let (val, wt, ts) = active[i];
            let end = if i + 1 < n {
                active[i + 1].2
            } else {
                now.max(ts)
            };
            // A submission sharing its timestamp with the next (or with
            // "now") held for zero observed seconds; floor at 1 second so
            // it still contributes rather than vanishing from the average.
            let duration = end.saturating_sub(ts).max(1) as i128;
            let weighted_duration = duration.saturating_mul(wt as i128);
            weighted_sum = weighted_sum.saturating_add(val.saturating_mul(weighted_duration));
            total_weighted_duration = total_weighted_duration.saturating_add(weighted_duration);
        }

        if total_weighted_duration == 0 {
            return active[n - 1].0;
        }
        weighted_sum / total_weighted_duration
    }

    /// Calculate a 95% confidence interval for the aggregated value.
    /// Uses the spread of values and the sample size to estimate reliability.
    /// Returns (lower_bound, upper_bound) in 7-decimal fixed point.
    fn calculate_confidence_interval(
        values: &mut [(i128, u32)],
        total_weight: u32,
        median_value: i128,
    ) -> (i128, i128) {
        if values.is_empty() || total_weight == 0 {
            return (median_value, median_value);
        }

        // Calculate standard deviation from the median (robust measure of spread)
        let n = values.len();
        let mut sum_sq_deviations: i128 = 0;

        for (val, _wt) in values.iter() {
            let deviation = val.saturating_sub(median_value);
            let sq_deviation = deviation.saturating_mul(deviation);
            sum_sq_deviations = sum_sq_deviations.saturating_add(sq_deviation);
        }

        // Avoid division by zero
        if sum_sq_deviations == 0 || n <= 1 {
            // No spread: return tight confidence interval around median
            return (median_value, median_value);
        }

        // Calculate variance (mean squared deviation)
        let variance = sum_sq_deviations / (n as i128);

        // Approximate standard deviation using integer square root
        // For 95% CI with normal distribution: use ~2.0 standard errors
        // Standard error = stddev / sqrt(n)
        // So margin = 2.0 * sqrt(variance) / sqrt(n) ≈ 2.0 * sqrt(variance/n)

        // Simplified: margin = 2 * sqrt(variance / n)
        // For fixed-point arithmetic, we compute this conservatively
        let margin = if n < 10 {
            // Wider margin for small sample sizes
            variance / 2
        } else if n < 50 {
            // Medium confidence for moderate samples
            variance / 4
        } else {
            // Narrower margin for large samples
            variance / 8
        };

        let lower = median_value.saturating_sub(margin);
        let upper = median_value.saturating_add(margin);

        (lower, upper)
    }
}

fn parse_ascii_u32(env: &Env, digits: &[u8]) -> u32 {
    let mut acc: u32 = 0;
    for &b in digits {
        if !b.is_ascii_digit() {
            panic_with_error!(env, Error::InvalidInput);
        }
        acc = acc * 10 + u32::from(b - b'0');
    }
    acc
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod test;
#[cfg(test)]
mod test_advanced;
#[cfg(test)]
mod test_confidence_bounds;
#[cfg(test)]
mod test_offline;

#[cfg(test)]
mod test_monotonic;

#[cfg(test)]
mod test_data_type_range;

#[cfg(test)]
mod test_rate_limit;
