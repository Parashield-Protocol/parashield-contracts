//! Parashield Common — shared protocol-wide constants
//!
//! This crate is the single source of truth for constants that must be
//! identical across all Parashield contracts. Previously each contract
//! defined its own copy with a comment reading "kept in sync by hand"
//! (issue #342). Centralising them here means a change in one place
//! propagates to every contract at compile time, and divergence becomes
//! a compile error rather than a silent runtime discrepancy.
//!
//! # Usage
//!
//! ```rust,ignore
//! use parashield_common::{TTL_THRESHOLD, TTL_EXTEND_TO, ADMIN_TRANSFER_TIMELOCK};
//! ```
#![no_std]

// ─── Storage TTL ──────────────────────────────────────────────────────────────

/// Extend a persistent entry's TTL once it has fewer than ~30 days of life
/// left (at ~5 s/ledger).
///
/// Used by every contract that writes to `storage().persistent()`. When
/// a persistent entry's remaining TTL falls below this value the contract
/// extends it on the next write, preventing silent storage eviction.
pub const TTL_THRESHOLD: u32 = 518_400; // ~30 days at 5 s/ledger

/// Extend persistent entries out to ~1 year (at ~5 s/ledger).
///
/// Paired with [`TTL_THRESHOLD`]: once the threshold is crossed the entry
/// is extended to this target, giving it roughly a year of life from the
/// moment it was last touched.
pub const TTL_EXTEND_TO: u32 = 6_312_000; // ~1 year at 5 s/ledger

// ─── Admin rotation ───────────────────────────────────────────────────────────

/// Grace period between an admin transfer being armed and the proposed
/// admin being able to call `accept_admin` (issue #356, #827).
///
/// 48 hours gives protocol stakeholders a window to notice and respond to
/// a hostile or mistaken rotation before it takes effect. All four
/// contracts that expose admin rotation
/// (claims-processor, risk-pool, oracle-verifier, policy-engine)
/// must use this same value so the security guarantee is uniform.
pub const ADMIN_TRANSFER_TIMELOCK: u64 = 48 * 60 * 60; // 48 hours in seconds

// ─── Oracle batching ────────────────────────────────────────────────────────

/// Maximum number of readings one batch oracle verification may contain
/// (issue #982).
///
/// The binding network limit is contract event size (16,384 bytes per
/// transaction on mainnet), not CPU: every reading emits one
/// `reputation_updated` event per contributing oracle, and a data type may
/// have up to 10 oracles. See `docs/BATCH_ORACLE_VERIFICATION.md` before
/// raising this.
pub const MAX_ORACLE_VERIFY_BATCH: u32 = 4;

// ─── Address constants ──────────────────────────────────────────────────────

/// Stellar's canonical all-zero G-address (G...).
///
/// This value is used for runtime validation because SDK address parsing
/// requires an environment. Centralising the StrKey here keeps every contract
/// in agreement and makes an encoding change easy to update protocol-wide.
pub const ZERO_ADDRESS: &str = "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF";

// ─── Oracle data type registry ────────────────────────────────────────────────

/// Canonical oracle data type names. Every contract that validates, classifies,
/// or applies defaults to an oracle data type must use this registry so the
/// policy-engine and oracle-verifier definitions cannot drift (#1039).
pub const ORACLE_DATA_TYPE_WEATHER: &str = "weather";
pub const ORACLE_DATA_TYPE_FLIGHT: &str = "flight";
pub const ORACLE_DATA_TYPE_ONCHAIN: &str = "onchain";
pub const ORACLE_DATA_TYPE_DEFI: &str = "defi";
pub const ORACLE_DATA_TYPE_DISASTER: &str = "disaster";
pub const ORACLE_DATA_TYPE_HEALTH: &str = "health";

/// Data types that represent discrete events (fit Binary triggers).
pub const EVENT_ORACLE_DATA_TYPES: [&str; 3] = [
    ORACLE_DATA_TYPE_FLIGHT,
    ORACLE_DATA_TYPE_DISASTER,
    ORACLE_DATA_TYPE_HEALTH,
];

/// Data types that represent continuous measurements (fit Threshold/Parametric
/// triggers).
pub const MEASUREMENT_ORACLE_DATA_TYPES: [&str; 3] = [
    ORACLE_DATA_TYPE_WEATHER,
    ORACLE_DATA_TYPE_ONCHAIN,
    ORACLE_DATA_TYPE_DEFI,
];

/// All default oracle data types known to the protocol.
pub const ORACLE_DATA_TYPES: [&str; 6] = [
    ORACLE_DATA_TYPE_WEATHER,
    ORACLE_DATA_TYPE_FLIGHT,
    ORACLE_DATA_TYPE_ONCHAIN,
    ORACLE_DATA_TYPE_DEFI,
    ORACLE_DATA_TYPE_DISASTER,
    ORACLE_DATA_TYPE_HEALTH,
];

/// Default absolute value ceiling for each oracle data type, in 7-decimal
/// fixed point. Used by oracle-verifier when no admin override is set.
pub const DEFAULT_ORACLE_MAX_WEATHER: i128 = 10_000_000_000i128;
pub const DEFAULT_ORACLE_MAX_FLIGHT: i128 = 172_800_000_000i128;
pub const DEFAULT_ORACLE_MAX_ONCHAIN: i128 = 1_000_000_000_000_000_000_000i128;
pub const DEFAULT_ORACLE_MAX_DEFI: i128 = 1_000_000_000_000_000_000_000i128;
pub const DEFAULT_ORACLE_MAX_DISASTER: i128 = 100_000_000i128;
pub const DEFAULT_ORACLE_MAX_HEALTH: i128 = 1_000_000_000i128;

/// Whether `name` is a known oracle data type that represents a discrete event.
pub fn is_event_oracle_data_type(name: &str) -> bool {
    EVENT_ORACLE_DATA_TYPES.contains(&name)
}

/// Whether `name` is a known oracle data type that represents a continuous
/// measurement.
pub fn is_measurement_oracle_data_type(name: &str) -> bool {
    MEASUREMENT_ORACLE_DATA_TYPES.contains(&name)
}

/// Whether `name` is any known oracle data type.
pub fn is_known_oracle_data_type(name: &str) -> bool {
    ORACLE_DATA_TYPES.contains(&name)
}

/// Default value ceiling for `name`, or `None` when the data type has no
/// registered default.
pub fn default_max_for_oracle_data_type(name: &str) -> Option<i128> {
    if name == ORACLE_DATA_TYPE_WEATHER {
        Some(DEFAULT_ORACLE_MAX_WEATHER)
    } else if name == ORACLE_DATA_TYPE_FLIGHT {
        Some(DEFAULT_ORACLE_MAX_FLIGHT)
    } else if name == ORACLE_DATA_TYPE_ONCHAIN {
        Some(DEFAULT_ORACLE_MAX_ONCHAIN)
    } else if name == ORACLE_DATA_TYPE_DEFI {
        Some(DEFAULT_ORACLE_MAX_DEFI)
    } else if name == ORACLE_DATA_TYPE_DISASTER {
        Some(DEFAULT_ORACLE_MAX_DISASTER)
    } else if name == ORACLE_DATA_TYPE_HEALTH {
        Some(DEFAULT_ORACLE_MAX_HEALTH)
    } else {
        None
    }
}
