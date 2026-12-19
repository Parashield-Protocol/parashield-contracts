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
//! use parashield_common::{
//!     LEDGER_SECONDS, TTL_THRESHOLD, TTL_EXTEND_TO, ADMIN_TRANSFER_TIMELOCK,
//! };
//! ```
#![no_std]

// ─── Storage TTL ──────────────────────────────────────────────────────────────

/// Approximate Stellar ledger close time in seconds.
///
/// TTLs below are derived from wall-clock durations using this shared value so
/// contracts do not silently assume different ledger timing.
pub const LEDGER_SECONDS: u64 = 5;

/// Wall-clock time before persistent entries are extended.
pub const TTL_THRESHOLD_SECONDS: u64 = 30 * 24 * 60 * 60;

/// Wall-clock lifetime to which persistent entries are extended.
pub const TTL_EXTEND_TO_SECONDS: u64 = 365 * 24 * 60 * 60;

/// Extend a persistent entry's TTL once it has fewer than ~30 days of life
/// left.
///
/// Used by every contract that writes to `storage().persistent()`. When
/// a persistent entry's remaining TTL falls below this value the contract
/// extends it on the next write, preventing silent storage eviction.
pub const TTL_THRESHOLD: u32 = (TTL_THRESHOLD_SECONDS / LEDGER_SECONDS) as u32;

/// Extend persistent entries out to one year.
///
/// Paired with [`TTL_THRESHOLD`]: once the threshold is crossed the entry
/// is extended to this target, giving it roughly a year of life from the
/// moment it was last touched.
pub const TTL_EXTEND_TO: u32 = (TTL_EXTEND_TO_SECONDS / LEDGER_SECONDS) as u32;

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

/// Stellar's canonical all-zero C-address (C...).
pub const ZERO_CONTRACT_ADDRESS: &str = "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABSC4";

/// Returns `true` when `bytes` is a syntactically well-formed 56-character Stellar strkey (`G...` or `C...`).
pub fn is_well_formed_strkey(bytes: &[u8]) -> bool {
    if bytes.len() != 56 {
        return false;
    }
    if bytes[0] != b'G' && bytes[0] != b'C' {
        return false;
    }
    bytes
        .iter()
        .all(|&b| matches!(b, b'A'..=b'Z' | b'2'..=b'7'))
}
