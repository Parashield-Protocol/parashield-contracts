//! Parashield Policy Engine
//!
//! Manages insurance products and policies.
//!
//! Flow
//! ─────
//! 1. Admin calls `create_product` to define a new insurance product.
//! 2. User calls `buy_policy` — transfers premium to this contract,
//!    and the contract locks coverage USDC from its pool balance.
//! 3. The Claims Processor calls `pay_claim` / `expire_policy` to update
//!    policy status after processing. It also performs the USDC transfer.
//!
//! Architecture note on Claimable Balances
//! ─────────────────────────────────────────
//! Stellar's ClaimPredicate cannot encode data-driven conditions
//! (e.g., "rainfall < 50mm"). Therefore this contract acts as the
//! escrow: it holds USDC and the Claims Processor calls `token.transfer`
//! to pay the policyholder when the oracle confirms a trigger.
// Address/state validation must fail with a typed contract error so callers
#![deny(clippy::panic)]
#![no_std]

extern crate alloc;

use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, panic_with_error, symbol_short, token,
    Address, BytesN, Env, IntoVal, String, Symbol, SymbolStr, TryFromVal, Vec,
};
use unicode_normalization::UnicodeNormalization;

pub mod types;
pub use types::*;

// ─── Storage TTL ──────────────────────────────────────────────────────────────

// Shared protocol constants — single source of truth in parashield-common (issue #342).
use parashield_common::{ADMIN_TRANSFER_TIMELOCK, TTL_EXTEND_TO, TTL_THRESHOLD, ZERO_ADDRESS};
const DEFAULT_MAX_PRODUCTS_PER_POOL: u32 = 100;
const CURRENT_STORAGE_VERSION: u32 = 5;
const MAX_BATCH_BUY: u32 = 20;
const DEFAULT_EXPIRY_WARNING_WINDOW: u64 = 7 * 24 * 60 * 60;
const MAX_EXPIRY_SCAN: u32 = 50;
/// Maximum number of policy IDs scanned per `backfill_product_stats` call (issue #821).
pub const MAX_BACKFILL_BATCH: u32 = 100;
/// Upper bound on a product's `coverage_max`. A product with an absurdly high
/// ceiling would let a single policy lock up unbounded pool capital and create
/// unrealistic exposure (issue #616). Matches the per-policy cap enforced in
/// `buy_policy_inner`.
const MAX_COVERAGE_LIMIT: i128 = 1_000_000_000_000;
/// Minimum time a buyer must wait between two policy purchases on the same
/// oracle key. Without it a buyer can stack many policies on one oracle
/// reading in quick succession, e.g. right before a trigger looks likely
/// (issue #671).
const PURCHASE_COOLING_OFF_SECONDS: u64 = 24 * 60 * 60;
/// Cancellation during this period from purchase receives a full premium refund.
pub const COOLING_OFF_REFUND_SECONDS: u64 = 10 * 60;

// ─── Storage keys ─────────────────────────────────────────────────────────────

#[contracttype]
enum StorageKey {
    Initialized,
    Admin,
    UsdcToken,
    OracleAddress,
    ClaimsProcessor,
    /// InsuranceProduct
    Product(u128),
    /// Policy
    Policy(u128),
    /// Vec<u128> — product IDs for a user
    UserPolicies(Address),
    /// Vec<u128> — all active product IDs
    ActiveProducts,
    NextProductId,
    NextPolicyId,
    Paused,
    /// Maps (category, oracle_key) -> product_id for uniqueness constraint
    ProductKey((Symbol, Symbol)),
    PendingAdmin,
    /// Ledger timestamp (u64) at which `PendingAdmin` was set, used to enforce
    /// `ADMIN_TRANSFER_TIMELOCK` before `accept_admin` succeeds (issue #356).
    PendingAdminSince,
    MaxProductsPerPool,
    PoolProductCount(Symbol),
    /// Contract version (u32) for storage migration tracking
    Version,
    ExpiryWarningWindow,
    ExpiryWarned(u128),
    /// Maps product name -> product_id, so names stay unique (issue #514, #804).
    ProductName(String),
    /// Maps lowercase NFKC product name -> product_id (issue #850).
    NormalizedProductName(String),
    /// Ledger timestamp (u64) of a buyer's last purchase on an oracle key,
    /// used to enforce `PURCHASE_COOLING_OFF_SECONDS` (issue #671).
    LastPurchase((Address, Symbol)),
    /// Independent approver for oracle rotations.
    OracleGuardian,
    /// Proposed oracle rotation waiting for approval and its timelock.
    PendingOracleChange,
    Guardians,
    GuardianThreshold,
    PendingUpgrade,
    /// A pending admin-transfer proposal awaiting guardian approvals.
    PendingAdminChange,
    /// Maps category Symbol -> bool (whether registered)
    RegisteredCategory(Symbol),
    /// Vec<Symbol> of all registered categories
    CategoryRegistry,
    /// Maps oracle_data_type Symbol -> bool (whether registered) (issue #745)
    RegisteredOracleDataType(Symbol),
    /// Maps each oracle data type to the trigger class accepted by its readings.
    OracleDataTypeTriggerType(Symbol),
    /// Vec<Symbol> of all registered oracle data types (issue #745)
    OracleDataTypeRegistry,
    /// Per-product aggregated statistics maintained incrementally in O(1) (issue #821).
    ProductStats(u128),
    /// Tracks whether `Policy(policy_id)` has been accounted for in `ProductStats` (issue #821).
    PolicyStatsCounted(u128),
}

// ─── Errors ───────────────────────────────────────────────────────────────────

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum Error {
    AlreadyInitialized = 1,
    NotInitialized = 2,
    Unauthorized = 3,
    ProductNotFound = 4,
    ProductNotActive = 5,
    PolicyNotFound = 6,
    PolicyNotActive = 7,
    CoverageOutOfRange = 8,
    DurationTooLong = 9,
    InsufficientPool = 10,
    AlreadyClaimed = 11,
    AlreadyExpired = 12,
    InvalidPremiumRate = 13,
    InvalidTriggerThreshold = 14,
    DuplicateProductKey = 15,
    InvalidCoverageRange = 16,
    InvalidToken = 17,
    ClaimsProcessorNotSet = 18,
    InvalidDurationRange = 19,
    InvalidOracleKey = 20,
    Overflow = 21,
    TooManyProducts = 22,
    InvalidMaxProducts = 23,
    AdminTimelockNotExpired = 24,
    InvalidAddress = 25,
    InvalidVersion = 26,
    /// An admin transfer was proposed while another one is still pending,
    /// which would reset the transfer timelock (issue #457).
    AdminTransferPending = 27,
    /// Reserved to preserve the published error-code sequence.
    Reserved28 = 28,
    EmptyBatch = 29,
    BatchTooLarge = 30,
    NotExpiringSoon = 31,
    InvalidWarningWindow = 32,
    ReasonTooLong = 33,
    /// A product with this name already exists (issue #514).
    DuplicateProductName = 34,
    InvalidTriggerCombination = 35,
    /// The product category is not one of the supported categories (issue #549).
    InvalidCategory = 36,
    /// A scheduled policy start time is earlier than the current ledger time (issue #522).
    InvalidStartTime = 37,
    /// Premium rate cannot be zero. (issue #564)
    ZeroPremiumRate = 38,
    /// The buyer already bought a policy on this oracle key within the
    /// cooling-off period (issue #671).
    CoolingOffActive = 39,
    OracleChangePending = 40,
    NoPendingOracleChange = 41,
    OracleTimelockNotExpired = 42,
    NotOracleGuardian = 43,
    OracleApprovalRequired = 44,
    AdminCannotBuyPolicy = 45,
    /// Product description / name cannot be empty (issue #755).
    EmptyDescription = 46,
    /// Product description / name is too short (issue #755).
    InvalidDescription = 47,
    /// Oracle `data_type` is not registered on the oracle verifier.
    UnregisteredOracleDataType = 48,
    /// Generic rejected input — malformed, out of range, or wrong type.
    InvalidInput = 49,
    PrivilegedAddressCannotBuyPolicy = 50,
}

/// Guardian multisig errors. These live in their own enum because the contract
/// spec caps an error enum at 50 cases and [`Error`] is already full. Codes
/// continue from `Error` so every code this contract returns stays unique.
#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum GuardianError {
    NotGuardian = 51,
    AlreadyApprovedAction = 52,
    /// No upgrade or admin change is pending, or the pending one does not match.
    NoPendingUpgrade = 53,
    InvalidThreshold = 54,
}

// SECURITY: 48-hour timelock on critical admin actions (create_product, update_product).
// Prevents an instantly-compromised admin key from immediately deploying malicious products.
// Users have time to detect the compromise and intervene.
// Not enforced yet: no entry point reads this constant.
#[allow(dead_code)]
const ADMIN_ACTION_TIMELOCK_SECONDS: u64 = 48 * 60 * 60;
/// Oracle substitutions are equally security-sensitive: a replacement can
/// determine every subsequent policy outcome, so users receive 48 hours to
/// inspect an independently approved change before it executes.
pub const ORACLE_CHANGE_TIMELOCK_SECONDS: u64 = 48 * 60 * 60;

// ─── Contract ─────────────────────────────────────────────────────────────────

#[contract]
pub struct PolicyEngine;

#[contractimpl]
impl PolicyEngine {
    // ── Lifecycle ────────────────────────────────────────────────────────────

    /// One-time initialisation. Wires up the USDC token and oracle contracts.
    /// Panics with `AlreadyInitialized` on a second call, or `InvalidToken` if
    /// `usdc_token` does not expose a `balance` entry-point.
    pub fn initialize(env: Env, admin: Address, usdc_token: Address, oracle_address: Address) {
        if env.storage().instance().has(&StorageKey::Initialized) {
            panic_with_error!(&env, Error::AlreadyInitialized);
        }

        let admin_str = admin.to_string();
        if admin_str.len() != 56 {
            panic_with_error!(&env, Error::InvalidAddress);
        }
        let mut admin_buf = [0u8; 56];
        admin_str.copy_into_slice(&mut admin_buf);
        if admin_buf[0] != b'G' && admin_buf[0] != b'C' {
            panic_with_error!(&env, Error::InvalidAddress);
        }

        let usdc_str = usdc_token.to_string();
        if usdc_str.len() != 56 {
            panic_with_error!(&env, Error::InvalidAddress);
        }
        let mut usdc_buf = [0u8; 56];
        usdc_str.copy_into_slice(&mut usdc_buf);
        if usdc_buf[0] != b'C' {
            panic_with_error!(&env, Error::InvalidAddress);
        }

        let oracle_str = oracle_address.to_string();
        if oracle_str.len() != 56 {
            panic_with_error!(&env, Error::InvalidAddress);
        }
        let mut oracle_buf = [0u8; 56];
        oracle_str.copy_into_slice(&mut oracle_buf);
        if oracle_buf[0] != b'C' {
            panic_with_error!(&env, Error::InvalidAddress);
        }
        // Reject zero address as oracle (issue #730)
        Self::require_not_zero_address(&env, &oracle_address);

        let balance_res = env.try_invoke_contract::<i128, soroban_sdk::Error>(
            &usdc_token,
            &Symbol::new(&env, "balance"),
            soroban_sdk::vec![&env, env.current_contract_address().to_val()],
        );
        if balance_res.is_err() {
            panic_with_error!(&env, Error::InvalidToken);
        }

        // Verify the token implements transfer — required for premium collection,
        // claim payouts, and refunds. A contract with balance but no transfer
        // would fail silently on buy_policy or pay_claim.
        //
        // We use amount = 1 (1 stroop, self-to-self) rather than 0 because some
        // token contracts reject zero-amount transfers with an error, which would
        // cause initialization to fail even for valid tokens (issue #792).
        // A 1-stroop self-transfer is a no-op economically and always accepted.
        let transfer_res = env.try_invoke_contract::<(), soroban_sdk::Error>(
            &usdc_token,
            &Symbol::new(&env, "transfer"),
            soroban_sdk::vec![
                &env,
                env.current_contract_address().into_val(&env),
                env.current_contract_address().into_val(&env),
                1i128.into_val(&env),
            ],
        );
        if transfer_res.is_err() {
            panic_with_error!(&env, Error::InvalidToken);
        }

        admin.require_auth();
        env.storage()
            .instance()
            .set(&StorageKey::Initialized, &true);
        env.storage().instance().set(&StorageKey::Admin, &admin);
        env.storage()
            .instance()
            .set(&StorageKey::UsdcToken, &usdc_token);
        env.storage()
            .instance()
            .set(&StorageKey::OracleAddress, &oracle_address);
        env.storage()
            .instance()
            .set(&StorageKey::NextProductId, &1u128);
        env.storage()
            .instance()
            .set(&StorageKey::NextPolicyId, &1u128);
        env.storage()
            .instance()
            .set(&StorageKey::ActiveProducts, &Vec::<u128>::new(&env));
        env.storage().instance().set(
            &StorageKey::MaxProductsPerPool,
            &DEFAULT_MAX_PRODUCTS_PER_POOL,
        );
        // No pending admin initially
        env.storage().instance().remove(&StorageKey::PendingAdmin);

        // Initialize default registered categories (#682)
        let default_categories = soroban_sdk::vec![
            &env,
            symbol_short!("crop"),
            symbol_short!("flight"),
            symbol_short!("disaster"),
            symbol_short!("health"),
            symbol_short!("defi"),
        ];
        for i in 0..default_categories.len() {
            let cat = default_categories.get_unchecked(i);
            env.storage()
                .persistent()
                .set(&StorageKey::RegisteredCategory(cat.clone()), &true);
            Self::extend_to_max(&env, &StorageKey::RegisteredCategory(cat));
        }
        env.storage()
            .instance()
            .set(&StorageKey::CategoryRegistry, &default_categories);

        let default_types: Vec<Symbol> = soroban_sdk::vec![
            &env,
            symbol_short!("weather"),
            symbol_short!("flight"),
            symbol_short!("disaster"),
            symbol_short!("onchain"),
            symbol_short!("defi"),
            symbol_short!("health"),
        ];
        for i in 0..default_types.len() {
            let dt = default_types.get_unchecked(i);
            env.storage()
                .persistent()
                .set(&StorageKey::RegisteredOracleDataType(dt.clone()), &true);
            Self::extend_to_max(&env, &StorageKey::RegisteredOracleDataType(dt.clone()));
            let trigger_type = if dt == symbol_short!("flight")
                || dt == symbol_short!("disaster")
                || dt == symbol_short!("health")
            {
                TriggerType::Binary
            } else {
                TriggerType::Threshold
            };
            let trigger_key = StorageKey::OracleDataTypeTriggerType(dt);
            env.storage().persistent().set(&trigger_key, &trigger_type);
            Self::extend_to_max(&env, &trigger_key);
        }
        env.storage()
            .instance()
            .set(&StorageKey::OracleDataTypeRegistry, &default_types);

        env.events().publish(
            (Symbol::new(&env, "initialized"),),
            Initialized {
                admin: admin.clone(),
                usdc_token: usdc_token.clone(),
                oracle_address: oracle_address.clone(),
            },
        );
    }

    /// Set the Claims Processor address. Called once after deploying claims contract.
    pub fn set_claims_processor(env: Env, admin: Address, claims_processor: Address) {
        Self::require_admin(&env, &admin);
        if env.storage().instance().has(&StorageKey::ClaimsProcessor) {
            panic_with_error!(&env, Error::AlreadyInitialized);
        }
        env.storage()
            .instance()
            .set(&StorageKey::ClaimsProcessor, &claims_processor);
        env.events().publish(
            (Symbol::new(&env, "claims_processor_updated"),),
            ClaimsProcessorUpdated {
                claims_processor: claims_processor.clone(),
            },
        );
    }

    /// Set the independent guardian that must approve every oracle rotation.
    pub fn set_oracle_guardian(env: Env, admin: Address, guardian: Address) {
        Self::require_admin(&env, &admin);
        if guardian == admin {
            panic_with_error!(&env, Error::NotOracleGuardian);
        }
        env.storage()
            .instance()
            .set(&StorageKey::OracleGuardian, &guardian);
        env.events()
            .publish((Symbol::new(&env, "oracle_guardian_updated"),), guardian);
    }

    /// Propose an oracle contract replacement. A proposal cannot be replaced
    /// while pending, preventing an admin from resetting its review history.
    pub fn propose_oracle_change(env: Env, admin: Address, new_oracle: Address) {
        Self::require_admin(&env, &admin);
        if env
            .storage()
            .instance()
            .has(&StorageKey::PendingOracleChange)
        {
            panic_with_error!(&env, Error::OracleChangePending);
        }
        let oracle_str = new_oracle.to_string();
        if oracle_str.len() != 56 {
            panic_with_error!(&env, Error::InvalidAddress);
        }
        let mut oracle_buf = [0u8; 56];
        oracle_str.copy_into_slice(&mut oracle_buf);
        if oracle_buf[0] != b'C' {
            panic_with_error!(&env, Error::InvalidAddress);
        }
        // Reject zero address as oracle (issue #730)
        Self::require_not_zero_address(&env, &new_oracle);

        let change = PendingOracleChange {
            new_oracle: new_oracle.clone(),
            execute_after: env
                .ledger()
                .timestamp()
                .saturating_add(ORACLE_CHANGE_TIMELOCK_SECONDS),
            guardian_approved: false,
        };
        env.storage()
            .instance()
            .set(&StorageKey::PendingOracleChange, &change);
        env.events()
            .publish((Symbol::new(&env, "oracle_change_proposed"),), change);
    }

    /// Approve the pending replacement as the configured oracle guardian.
    pub fn approve_oracle_change(env: Env, guardian: Address) {
        guardian.require_auth();
        let configured: Address = env
            .storage()
            .instance()
            .get(&StorageKey::OracleGuardian)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotOracleGuardian));
        if guardian != configured {
            panic_with_error!(&env, Error::NotOracleGuardian);
        }
        let mut change: PendingOracleChange = env
            .storage()
            .instance()
            .get(&StorageKey::PendingOracleChange)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NoPendingOracleChange));
        change.guardian_approved = true;
        env.storage()
            .instance()
            .set(&StorageKey::PendingOracleChange, &change);
    }

    /// Execute an approved oracle replacement once its 48-hour review period
    /// has elapsed.
    pub fn execute_oracle_change(env: Env, admin: Address) {
        Self::require_admin(&env, &admin);
        let change: PendingOracleChange = env
            .storage()
            .instance()
            .get(&StorageKey::PendingOracleChange)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NoPendingOracleChange));
        if !change.guardian_approved {
            panic_with_error!(&env, Error::OracleApprovalRequired);
        }
        if env.ledger().timestamp() < change.execute_after {
            panic_with_error!(&env, Error::OracleTimelockNotExpired);
        }
        env.storage()
            .instance()
            .set(&StorageKey::OracleAddress, &change.new_oracle);
        env.storage()
            .instance()
            .remove(&StorageKey::PendingOracleChange);
        env.events()
            .publish((Symbol::new(&env, "oracle_changed"),), change.new_oracle);
    }

    /// Cancel a pending oracle replacement before it is executed. Both the
    /// administrator and configured oracle guardian must sign, so a stuck or
    /// mistaken proposal can be cleared without weakening the approval flow.
    pub fn cancel_oracle_change(env: Env, admin: Address, guardian: Address) {
        Self::require_admin(&env, &admin);
        guardian.require_auth();
        let configured: Address = env
            .storage()
            .instance()
            .get(&StorageKey::OracleGuardian)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotOracleGuardian));
        if guardian != configured {
            panic_with_error!(&env, Error::NotOracleGuardian);
        }
        let change: PendingOracleChange = env
            .storage()
            .instance()
            .get(&StorageKey::PendingOracleChange)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NoPendingOracleChange));
        env.storage()
            .instance()
            .remove(&StorageKey::PendingOracleChange);
        env.events().publish(
            (Symbol::new(&env, "oracle_change_cancelled"),),
            change.new_oracle,
        );
    }

    pub fn get_pending_oracle_change(env: Env) -> Option<PendingOracleChange> {
        env.storage()
            .instance()
            .get(&StorageKey::PendingOracleChange)
    }

    // ── Product Management (admin only) ──────────────────────────────────────

    /// Admin-only: create a new insurance product and return its ID.
    /// `params.premium_rate_bps` must be 1-5000 (i.e. 0.01% to 50%); `params.coverage_amount` must be positive.
    ///
    /// Coverage must describe a real, buyable range: `0 < coverage_min <
    /// coverage_max` (issue #567, #1003). Equal bounds (`coverage_min ==
    /// coverage_max`, i.e. a zero-width range) and inverted ranges are
    /// intentionally rejected with `Error::InvalidCoverageRange` so every
    /// product spans a strictly positive interval; fixed-amount products must set
    /// `coverage_max` strictly above `coverage_min`, and `coverage_min <= 0` is
    /// rejected to prevent free cover.
    pub fn create_product(env: Env, admin: Address, params: CreateProductParams) -> u128 {
        Self::require_admin(&env, &admin);

        // Only registered product categories are accepted (issue #682).
        let category = &params.category;
        if !Self::is_category_registered(env.clone(), category.clone()) {
            panic_with_error!(&env, Error::InvalidCategory);
        }

        // Product name must not be empty or too short (issue #755, #804).
        {
            let name_len = params.name.len();
            if name_len == 0 {
                panic_with_error!(&env, Error::EmptyDescription);
            }
            if name_len < 3 {
                panic_with_error!(&env, Error::InvalidDescription);
            }
        }

        match params.trigger_type {
            TriggerType::Binary => {
                if params.trigger_comparison != TriggerComparison::Equal {
                    panic_with_error!(&env, Error::InvalidTriggerCombination);
                }
            }
            TriggerType::Threshold | TriggerType::Parametric => {
                if params.trigger_comparison == TriggerComparison::Equal {
                    panic_with_error!(&env, Error::InvalidTriggerCombination);
                }
            }
        }

        if !Self::is_oracle_data_type_registered(env.clone(), params.oracle_data_type.clone()) {
            panic_with_error!(&env, Error::UnregisteredOracleDataType);
        }

        let registered_trigger_type: Option<TriggerType> =
            env.storage()
                .persistent()
                .get(&StorageKey::OracleDataTypeTriggerType(
                    params.oracle_data_type.clone(),
                ));
        let trigger_type_matches = match (registered_trigger_type, &params.trigger_type) {
            (Some(TriggerType::Binary), TriggerType::Binary) => true,
            (
                Some(TriggerType::Threshold | TriggerType::Parametric),
                TriggerType::Threshold | TriggerType::Parametric,
            ) => true,
            _ => false,
        };
        if !trigger_type_matches {
            panic_with_error!(&env, Error::InvalidTriggerCombination);
        }

        // SECURITY FIX: Validate premium_rate_bps is positive and within acceptable bounds.
        // Zero or negative (though u32 prevents negative) premium rates are invalid.
        // A zero rate would provide free insurance, which is not economically viable.
        if params.premium_rate_bps == 0 {
            panic_with_error!(&env, Error::ZeroPremiumRate);
        }
        // Issue #626: a premium rate above 50% (5_000 bps) is unrealistic for
        // insurance. The previous ceiling of 10_000 bps (100%) would let an
        // admin configure a product whose premium exceeds the coverage amount
        // for any policy longer than ~365 days, which is not a real insurance
        // product. 5_000 bps is already well above any legitimate parametric
        // or indemnity rate and leaves headroom for high-risk categories.
        if params.premium_rate_bps > 5_000 {
            panic_with_error!(&env, Error::InvalidPremiumRate);
        }
        // trigger_threshold must be strictly positive (issue #619) and within the
        // 7-decimal fixed-point range used across the protocol
        // (1 unit = 0.0000001; max ≈ 1 quadrillion). Zero or negative
        // thresholds would make every policy unconditionally payable.
        if params.trigger_threshold <= 0
            || params.trigger_threshold > 1_000_000_000_000_000_000_000i128
        {
            panic_with_error!(&env, Error::InvalidTriggerThreshold);
        }
        // Coverage bounds must form a valid, strictly positive interval:
        // `0 < coverage_min < coverage_max` (issues #736, #567, #1003).
        // Intentionally rejects zero-width (`coverage_min == coverage_max`),
        // inverted (`coverage_max < coverage_min`), and non-positive (`<= 0`) ranges.
        if params.coverage_min <= 0 || params.coverage_min >= params.coverage_max {
            panic_with_error!(&env, Error::InvalidCoverageRange);
        }
        // Coverage ceiling must be reasonable (issue #616). An unbounded
        // coverage_max would let a single policy lock unbounded pool capital
        // and create unrealistic exposure. Capped at MAX_COVERAGE_LIMIT to
        // match the per-policy limit in buy_policy_inner.
        if params.coverage_max > MAX_COVERAGE_LIMIT {
            panic_with_error!(&env, Error::CoverageOutOfRange);
        }
        // max_duration_days must be positive and less than 3650 (up to 10 years)
        // Rejects 0-day policies and unrealistically long durations
        if params.max_duration_days == 0 || params.max_duration_days > 3650 {
            panic_with_error!(&env, Error::InvalidDurationRange);
        }
        // Oracle keys follow the documented 3..=9 alphanumeric format (issue #896).
        Self::validate_oracle_key(&env, &params.oracle_key);

        // Check for duplicate (category, oracle_key) pair
        let key = (params.category.clone(), params.oracle_key.clone());
        if env
            .storage()
            .persistent()
            .has(&StorageKey::ProductKey(key.clone()))
        {
            panic_with_error!(&env, Error::DuplicateProductKey);
        }

        // Keep the original display name, but index its canonicalized form so
        // case and compatibility variants cannot create lookalike products.
        let name_key = StorageKey::ProductName(params.name.clone());
        let normalized_name = Self::normalize_product_name(&env, &params.name);
        let normalized_name_key = StorageKey::NormalizedProductName(normalized_name);
        if env.storage().persistent().has(&name_key)
            || env.storage().persistent().has(&normalized_name_key)
        {
            panic_with_error!(&env, Error::DuplicateProductName);
        }

        let pool_count_key = StorageKey::PoolProductCount(params.category.clone());
        let pool_count: u32 = env.storage().persistent().get(&pool_count_key).unwrap_or(0);
        let max_products: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::MaxProductsPerPool)
            .unwrap_or(DEFAULT_MAX_PRODUCTS_PER_POOL);
        if pool_count >= max_products {
            panic_with_error!(&env, Error::TooManyProducts);
        }

        let id = Self::next_product_id(&env);
        let product = InsuranceProduct {
            id,
            name: params.name,
            category: params.category,
            oracle_key: params.oracle_key,
            expected_token: params.expected_token,
            trigger_type: params.trigger_type,
            oracle_data_type: params.oracle_data_type,
            trigger_threshold: params.trigger_threshold,
            trigger_comparison: params.trigger_comparison,
            coverage_min: params.coverage_min,
            coverage_max: params.coverage_max,
            premium_rate_bps: params.premium_rate_bps,
            max_duration_days: params.max_duration_days,
            status: ProductStatus::Active,
            created_at: env.ledger().timestamp(),
        };
        env.storage()
            .persistent()
            .set(&StorageKey::Product(id), &product);
        env.storage().persistent().extend_ttl(
            &StorageKey::Product(id),
            TTL_THRESHOLD,
            TTL_EXTEND_TO,
        );

        // Store the (category, oracle_key) -> product_id mapping for uniqueness
        env.storage()
            .persistent()
            .set(&StorageKey::ProductKey(key.clone()), &id);
        env.storage().persistent().extend_ttl(
            &StorageKey::ProductKey(key),
            TTL_THRESHOLD,
            TTL_EXTEND_TO,
        );

        env.storage().persistent().set(&name_key, &id);
        env.storage()
            .persistent()
            .extend_ttl(&name_key, TTL_THRESHOLD, TTL_EXTEND_TO);
        env.storage()
            .persistent()
            .set(&normalized_name_key, &soroban_sdk::vec![&env, id]);
        env.storage()
            .persistent()
            .extend_ttl(&normalized_name_key, TTL_THRESHOLD, TTL_EXTEND_TO);

        let mut products: Vec<u128> = env
            .storage()
            .instance()
            .get(&StorageKey::ActiveProducts)
            .unwrap_or_else(|| Vec::new(&env));
        products.push_back(id);
        env.storage()
            .instance()
            .set(&StorageKey::ActiveProducts, &products);
        env.storage()
            .persistent()
            .set(&pool_count_key, &(pool_count + 1));
        env.storage()
            .persistent()
            .extend_ttl(&pool_count_key, TTL_THRESHOLD, TTL_EXTEND_TO);

        env.events().publish(
            (Symbol::new(&env, "product_created"),),
            ProductCreated {
                product_id: id,
                name: product.name.clone(),
                category: product.category.clone(),
                premium_rate_bps: product.premium_rate_bps,
            },
        );
        id
    }

    /// Admin-only: suspend sales for a product without deleting it.
    /// The product is removed from the active-products list; existing policies are unaffected.
    /// Its category/oracle key and product name remain reserved until deprecation.
    ///
    /// Reversible with `unpause_product`. Only an `Active` product can be
    /// paused; pausing a deprecated one would let `unpause_product` revive it
    /// after its name and oracle key were released (#991).
    pub fn pause_product(env: Env, admin: Address, product_id: u128) {
        Self::require_admin(&env, &admin);
        let mut product: InsuranceProduct = Self::load_product(&env, product_id);
        if product.status != ProductStatus::Active {
            panic_with_error!(&env, Error::ProductNotActive);
        }
        product.status = ProductStatus::Paused;
        env.storage()
            .persistent()
            .set(&StorageKey::Product(product_id), &product);

        let mut products: Vec<u128> = env
            .storage()
            .instance()
            .get(&StorageKey::ActiveProducts)
            .unwrap_or_else(|| Vec::new(&env));
        let mut idx: Option<u32> = None;
        for i in 0..products.len() {
            if products.get_unchecked(i) == product_id {
                idx = Some(i);
                break;
            }
        }
        if let Some(i) = idx {
            products.remove(i);
            env.storage()
                .instance()
                .set(&StorageKey::ActiveProducts, &products);
        }

        env.events().publish(
            (Symbol::new(&env, "product_paused"),),
            ProductPaused { product_id },
        );
    }

    /// Admin-only: resume sales for a paused product (#991).
    ///
    /// The product returns to the active-products list with its terms, name and
    /// oracle key unchanged. Only a `Paused` product can be unpaused;
    /// deprecation is permanent.
    pub fn unpause_product(env: Env, admin: Address, product_id: u128) {
        Self::require_admin(&env, &admin);
        let mut product: InsuranceProduct = Self::load_product(&env, product_id);
        if product.status != ProductStatus::Paused {
            panic_with_error!(&env, Error::InvalidInput);
        }
        // Before #991 a deprecated product could be moved to `Paused`. Its slot
        // may belong to a successor by now, so require that it is still ours.
        let slot = StorageKey::ProductKey((product.category.clone(), product.oracle_key.clone()));
        if env.storage().persistent().get::<_, u128>(&slot) != Some(product_id) {
            panic_with_error!(&env, Error::DuplicateProductKey);
        }
        product.status = ProductStatus::Active;
        env.storage()
            .persistent()
            .set(&StorageKey::Product(product_id), &product);

        let mut products: Vec<u128> = env
            .storage()
            .instance()
            .get(&StorageKey::ActiveProducts)
            .unwrap_or_else(|| Vec::new(&env));
        if !products.contains(product_id) {
            products.push_back(product_id);
            env.storage()
                .instance()
                .set(&StorageKey::ActiveProducts, &products);
        }

        env.events().publish(
            (Symbol::new(&env, "product_unpaused"),),
            ProductUnpaused { product_id },
        );
    }

    /// Admin-only: permanently retire a product. It is removed from the active list and its
    /// `(category, oracle_key)` slot is freed so another product may reuse it.
    ///
    /// The name index is released too (issue #570). Freeing the name matters
    /// as much as freeing the oracle key: `create_product` rejects a name that
    /// is still mapped, so leaving the uniqueness index behind would outlive
    /// the product it describes and the admin could never re-launch the same
    /// product line under the same name. It would also silently reserve a
    /// name that no live product answers to, which is the behaviour users see
    /// as "that name is taken" for a product that no longer exists.
    ///
    /// The `(category, oracle_key)` slot and the pool's product count keep
    /// their existing decrement behaviour, so retiring a product never leaves
    /// the pool's accounting or a live product's key untouched.
    ///
    /// Note on record retention: freeing `ProductKey` and name uniqueness does
    /// **not** delete `StorageKey::Product(product_id)`. The product record
    /// remains readable via `get_product(product_id)` with
    /// `status == ProductStatus::Deprecated` so existing policies, claims, and
    /// off-chain indexers can still inspect historical product terms; new
    /// purchases via `buy_policy` (and variants) are rejected with
    /// `Error::ProductNotActive`.
    ///
    /// Emits `product_deprecated` with the released name, category and oracle
    /// key (#990). A product can be deprecated once: repeating it would release
    /// a slot that may already belong to a successor.
    pub fn deprecate_product(env: Env, admin: Address, product_id: u128) {
        Self::require_admin(&env, &admin);
        let mut product: InsuranceProduct = Self::load_product(&env, product_id);
        if product.status == ProductStatus::Deprecated {
            panic_with_error!(&env, Error::ProductNotActive);
        }
        product.status = ProductStatus::Deprecated;
        env.storage()
            .persistent()
            .set(&StorageKey::Product(product_id), &product);

        // Remove from the ActiveProducts list on deprecation
        let mut products: Vec<u128> = env
            .storage()
            .instance()
            .get(&StorageKey::ActiveProducts)
            .unwrap_or_else(|| Vec::new(&env));
        let mut idx: Option<u32> = None;
        for i in 0..products.len() {
            if products.get_unchecked(i) == product_id {
                idx = Some(i);
                break;
            }
        }
        if let Some(i) = idx {
            products.remove(i);
            env.storage()
                .instance()
                .set(&StorageKey::ActiveProducts, &products);
        }

        // Remove the (category, oracle_key) mapping to allow reuse of the key
        let pool_count_key = StorageKey::PoolProductCount(product.category.clone());
        let pool_count: u32 = env.storage().persistent().get(&pool_count_key).unwrap_or(0);
        if pool_count > 0 {
            env.storage()
                .persistent()
                .set(&pool_count_key, &(pool_count - 1));
            env.storage()
                .persistent()
                .extend_ttl(&pool_count_key, TTL_THRESHOLD, TTL_EXTEND_TO);
        }

        // Release the name so a successor product can take it (issue #570).
        // Only remove the index entry when it still points at *this* product:
        // a stale mapping left by an earlier product must not be dropped just
        // because a different product happened to share the name.
        let name_key = StorageKey::ProductName(product.name.clone());
        if env.storage().persistent().get::<_, u128>(&name_key) == Some(product_id) {
            env.storage().persistent().remove(&name_key);
        }
        let normalized_name = Self::normalize_product_name(&env, &product.name);
        let normalized_name_key = StorageKey::NormalizedProductName(normalized_name);
        if let Some(mut product_ids) = env
            .storage()
            .persistent()
            .get::<_, Vec<u128>>(&normalized_name_key)
        {
            for i in 0..product_ids.len() {
                if product_ids.get_unchecked(i) == product_id {
                    product_ids.remove(i);
                    break;
                }
            }
            if product_ids.is_empty() {
                env.storage().persistent().remove(&normalized_name_key);
            } else {
                env.storage()
                    .persistent()
                    .set(&normalized_name_key, &product_ids);
            }
        }

        let key = (product.category.clone(), product.oracle_key.clone());
        env.storage()
            .persistent()
            .remove(&StorageKey::ProductKey(key));

        env.events().publish(
            (Symbol::new(&env, "product_deprecated"),),
            ProductDeprecated {
                product_id,
                name: product.name,
                category: product.category,
                oracle_key: product.oracle_key,
            },
        );
    }

    // ── Policy Lifecycle ──────────────────────────────────────────────────────

    /// Compute a policy premium using the canonical 365-day annualized ceiling formula.
    ///
    /// `ceil((coverage_amount * premium_rate_bps * duration_days) / (365 * 10_000))`
    pub fn calculate_premium(
        env: Env,
        coverage_amount: i128,
        premium_rate_bps: u32,
        duration_days: u32,
    ) -> i128 {
        Self::compute_premium(&env, coverage_amount, premium_rate_bps, duration_days)
    }

    fn compute_premium(
        env: &Env,
        coverage_amount: i128,
        premium_rate_bps: u32,
        duration_days: u32,
    ) -> i128 {
        if coverage_amount <= 0 {
            panic_with_error!(env, Error::CoverageOutOfRange);
        }
        if duration_days == 0 {
            panic_with_error!(env, Error::InvalidDurationRange);
        }
        if premium_rate_bps == 0 || premium_rate_bps > 5_000 {
            panic_with_error!(env, Error::InvalidPremiumRate);
        }
        let numerator = coverage_amount
            .checked_mul(premium_rate_bps as i128)
            .and_then(|v| v.checked_mul(duration_days as i128))
            .unwrap_or_else(|| panic_with_error!(env, Error::CoverageOutOfRange));
        let divisor: i128 = 365 * 10_000;
        let required_premium = numerator
            .checked_add(divisor - 1)
            .and_then(|v| v.checked_div(divisor))
            .unwrap_or_else(|| panic_with_error!(env, Error::CoverageOutOfRange));
        if required_premium <= 0 {
            panic_with_error!(env, Error::ZeroPremiumRate);
        }
        required_premium
    }

    /// Buy an insurance policy.
    ///
    /// The buyer must have approved this contract to spend `premium` USDC
    /// (or the transaction must include the token transfer auth).
    /// Premium = coverage_amount * premium_rate_bps * duration_days / (365 * 10_000).
    ///
    /// `oracle_key` is the specific measurement key to watch, e.g.
    /// `symbol_short!("kis2606")` for Kisumu June 2026 rainfall.
    pub fn buy_policy(
        env: Env,
        buyer: Address,
        product_id: u128,
        coverage_amount: i128,
        duration_days: u32,
        oracle_key: Symbol,
        payment_token: Address,
    ) -> u128 {
        buyer.require_auth();
        Self::ensure_not_paused(&env);
        let now = env.ledger().timestamp();
        Self::buy_policy_inner(
            &env,
            &buyer,
            product_id,
            coverage_amount,
            duration_days,
            oracle_key,
            now,
            &payment_token,
        )
    }

    /// Buy an insurance policy that starts at `start_time` instead of now.
    ///
    /// `start_time` must be `>= ` the current ledger timestamp; a start in the
    /// past would let a buyer purchase cover for a period that has already
    /// happened (issue #522). The policy runs from `start_time` for
    /// `duration_days`. Claims cannot be filed before `start_time`.
    pub fn buy_policy_scheduled(
        env: Env,
        buyer: Address,
        product_id: u128,
        coverage_amount: i128,
        duration_days: u32,
        oracle_key: Symbol,
        start_time: u64,
        payment_token: Address,
    ) -> u128 {
        buyer.require_auth();
        Self::ensure_not_paused(&env);
        Self::buy_policy_inner(
            &env,
            &buyer,
            product_id,
            coverage_amount,
            duration_days,
            oracle_key,
            start_time,
            &payment_token,
        )
    }

    /// Buy an insurance policy asserting that the premium rate matches product bounds (issue #741).
    pub fn buy_policy_with_rate(
        env: Env,
        buyer: Address,
        product_id: u128,
        coverage_amount: i128,
        duration_days: u32,
        oracle_key: Symbol,
        payment_token: Address,
        rate_bps: u32,
    ) -> u128 {
        buyer.require_auth();
        Self::ensure_not_paused(&env);
        let product: InsuranceProduct = Self::load_product(&env, product_id);
        if rate_bps != product.premium_rate_bps || rate_bps == 0 || rate_bps > 5_000 {
            panic_with_error!(&env, Error::InvalidPremiumRate);
        }
        let now = env.ledger().timestamp();
        Self::buy_policy_inner(
            &env,
            &buyer,
            product_id,
            coverage_amount,
            duration_days,
            oracle_key,
            now,
            &payment_token,
        )
    }

    /// Buy multiple policies in a single atomic transaction.
    ///
    /// Up to `MAX_BATCH_BUY` policies may be purchased at once. If any single
    /// purchase fails (e.g. invalid duration, paused product), the entire batch
    /// reverts.
    pub fn batch_buy_policy(env: Env, buyer: Address, items: Vec<BatchBuyItem>) -> Vec<u128> {
        buyer.require_auth();
        Self::ensure_not_paused(&env);

        let n = items.len();
        if n == 0 {
            panic_with_error!(&env, Error::EmptyBatch);
        }
        if n > MAX_BATCH_BUY {
            panic_with_error!(&env, Error::BatchTooLarge);
        }

        let now = env.ledger().timestamp();
        let mut ids = Vec::new(&env);
        for item in items.iter() {
            ids.push_back(Self::buy_policy_inner(
                &env,
                &buyer,
                item.product_id,
                item.coverage_amount,
                item.duration_days,
                item.oracle_key,
                item.start_time.unwrap_or(now),
                &item.payment_token,
            ));
        }
        ids
    }

    fn buy_policy_inner(
        env: &Env,
        buyer: &Address,
        product_id: u128,
        coverage_amount: i128,
        duration_days: u32,
        oracle_key: Symbol,
        start_time: u64,
        payment_token: &Address,
    ) -> u128 {
        Self::validate_policyholder(env, buyer);
        // Issue #522: never allow a backdated start.
        if start_time < env.ledger().timestamp() {
            panic_with_error!(env, Error::InvalidStartTime);
        }

        // Validate oracle_key: must follow the documented 3..=9 alphanumeric format with at least one letter (issue #896).
        Self::validate_oracle_key(env, &oracle_key);
        // Addresses that control product configuration, oracle selection, or
        // claim settlement must not also take the policyholder role.
        let admin: Address = env
            .storage()
            .instance()
            .get(&StorageKey::Admin)
            .unwrap_or_else(|| panic_with_error!(env, Error::NotInitialized));
        if buyer == &admin {
            panic_with_error!(env, Error::AdminCannotBuyPolicy);
        }
        if let Some(oracle) = env
            .storage()
            .instance()
            .get::<_, Address>(&StorageKey::OracleAddress)
        {
            if buyer == &oracle {
                panic_with_error!(env, Error::PrivilegedAddressCannotBuyPolicy);
            }
        }
        if let Some(guardian) = env
            .storage()
            .instance()
            .get::<_, Address>(&StorageKey::OracleGuardian)
        {
            if buyer == &guardian {
                panic_with_error!(env, Error::PrivilegedAddressCannotBuyPolicy);
            }
        }
        if let Some(claims_processor) = env
            .storage()
            .instance()
            .get::<_, Address>(&StorageKey::ClaimsProcessor)
        {
            if buyer == &claims_processor {
                panic_with_error!(env, Error::PrivilegedAddressCannotBuyPolicy);
            }
        }
        // Issue #671: enforce a cooling-off period between purchases by the
        // same buyer on the same oracle key. Measured from the ledger time of
        // the previous purchase, not its scheduled start, so scheduling
        // policies into the future does not bypass it.
        let purchase_key = StorageKey::LastPurchase((buyer.clone(), oracle_key.clone()));
        let purchased_at = env.ledger().timestamp();
        if let Some(last) = env.storage().persistent().get::<_, u64>(&purchase_key) {
            if purchased_at < last.saturating_add(PURCHASE_COOLING_OFF_SECONDS) {
                panic_with_error!(env, Error::CoolingOffActive);
            }
        }
        let product = Self::load_product(env, product_id);
        if product.status != ProductStatus::Active {
            panic_with_error!(env, Error::ProductNotActive);
        }
        // Defense-in-depth: reject non-positive coverage before range check
        // (#501). A zero or negative amount would pass the range check when
        // coverage_min is zero or negative, creating a free or profit-making
        // policy that drains the pool.
        if coverage_amount <= 0 {
            panic_with_error!(&env, Error::CoverageOutOfRange);
        }
        if coverage_amount < product.coverage_min || coverage_amount > product.coverage_max {
            panic_with_error!(env, Error::CoverageOutOfRange);
        }
        if duration_days == 0 {
            panic_with_error!(env, Error::InvalidDurationRange);
        }
        // Issue #623: validate duration_days against the product ceiling
        // explicitly.  The computed (end_time - start_time) must never
        // exceed max_duration_days * 86_400 seconds.  Checking the
        // parameter here (before any arithmetic) ensures this holds even
        // for scheduled-start policies where start_time != now.
        if duration_days > product.max_duration_days {
            panic_with_error!(env, Error::DurationTooLong);
        }

        if coverage_amount > MAX_COVERAGE_LIMIT {
            panic_with_error!(env, Error::CoverageOutOfRange);
        }

        // SECURITY FIX: Calculate the required premium using the canonical 365-day annualized ceiling formula.
        let required_premium = Self::compute_premium(
            env,
            coverage_amount,
            product.premium_rate_bps,
            duration_days,
        );

        // SECURITY FIX: reject payment if token does not match the product's expected token
        if payment_token != &product.expected_token {
            panic_with_error!(&env, Error::InvalidToken);
        }

        // SECURITY FIX: Transfer the calculated required premium amount, not any caller-provided value.
        // This ensures the premium matches the product's premium_rate.
        token::Client::new(env, payment_token).transfer(
            buyer,
            &env.current_contract_address(),
            &required_premium,
        );

        let now = env.ledger().timestamp();
        let duration_secs = (duration_days as u64)
            .checked_mul(86_400)
            .unwrap_or_else(|| panic_with_error!(env, Error::Overflow));
        let end_time = start_time
            .checked_add(duration_secs)
            .unwrap_or_else(|| panic_with_error!(env, Error::Overflow));

        // SECURITY FIX: Validate that start_time < end_time to prevent invalid policies.
        // Policies with start >= end are meaningless and should be rejected at purchase time.
        // This check protects against arithmetic edge cases and ensures policy duration is positive.
        if end_time <= start_time {
            panic_with_error!(env, Error::InvalidDurationRange);
        }
        // Issue #623: defense-in-depth -- confirm the computed span does
        // not exceed max_duration_days * 86_400 seconds.  This catches any
        // future code path that might compute duration_secs independently.
        let max_duration_secs = (product.max_duration_days as u64).saturating_mul(86_400);
        if end_time.saturating_sub(start_time) > max_duration_secs
            || end_time > start_time.saturating_add(max_duration_secs)
            || duration_days > product.max_duration_days
        {
            panic_with_error!(env, Error::DurationTooLong);
        }
        let policy_id = Self::next_policy_id(env);

        env.storage().persistent().set(&purchase_key, &purchased_at);
        env.storage()
            .persistent()
            .extend_ttl(&purchase_key, TTL_THRESHOLD, TTL_EXTEND_TO);

        let policy = Policy {
            id: policy_id,
            product_id,
            policyholder: buyer.clone(),
            coverage_amount,
            premium_paid: required_premium,
            oracle_key,
            oracle_data_type: product.oracle_data_type,
            trigger_threshold: product.trigger_threshold,
            trigger_comparison: product.trigger_comparison,
            start_time,
            end_time,
            status: PolicyStatus::Active,
            created_at: now,
        };
        env.storage()
            .persistent()
            .set(&StorageKey::Policy(policy_id), &policy);
        env.storage().persistent().extend_ttl(
            &StorageKey::Policy(policy_id),
            TTL_THRESHOLD,
            TTL_EXTEND_TO,
        );
        Self::record_policy_created_in_stats(env, &policy);

        let user_key = StorageKey::UserPolicies(buyer.clone());
        let mut user_policies: Vec<u128> = env
            .storage()
            .persistent()
            .get(&user_key)
            .unwrap_or_else(|| Vec::new(env));
        user_policies.push_back(policy_id);
        env.storage().persistent().set(&user_key, &user_policies);
        env.storage()
            .persistent()
            .extend_ttl(&user_key, TTL_THRESHOLD, TTL_EXTEND_TO);

        env.events().publish(
            (Symbol::new(env, "buy_policy"), buyer.clone()),
            (policy_id, product_id, coverage_amount, required_premium),
        );

        policy_id
    }

    /// Cancel an active policy and refund the premium to the policyholder.
    /// Only the policyholder may cancel, and only while the policy is Active.
    ///
    /// `reason` is validated to be non-empty and at most 256 bytes to bound
    /// calldata/ledger footprint. By design, `reason` is **not** persisted in
    /// contract storage (`Policy` or otherwise) and is not duplicated in the
    /// `policy_cancelled` event; it remains available only in the transaction's
    /// invocation arguments for off-chain auditability.
    pub fn cancel_policy(
        env: Env,
        policyholder: Address,
        policy_id: u128,
        reason: soroban_sdk::Bytes,
    ) -> i128 {
        policyholder.require_auth();

        // Validate reason length to prevent storage exhaustion from extremely long reasons (issue #724)
        if reason.is_empty() {
            panic_with_error!(&env, Error::InvalidInput);
        }
        const MAX_REASON_LENGTH: u32 = 256;
        if reason.len() > MAX_REASON_LENGTH {
            panic_with_error!(&env, Error::ReasonTooLong);
        }

        let mut policy: Policy = Self::load_policy(&env, policy_id);
        if policy.policyholder != policyholder {
            panic_with_error!(&env, Error::Unauthorized);
        }
        if policy.status != PolicyStatus::Active {
            panic_with_error!(&env, Error::PolicyNotActive);
        }
        policy.status = PolicyStatus::Cancelled;
        env.storage()
            .persistent()
            .set(&StorageKey::Policy(policy_id), &policy);
        Self::record_policy_deactivated_in_stats(&env, policy_id, policy.product_id);
        Self::remove_policy_from_user(&env, &policyholder, policy_id);

        let now = env.ledger().timestamp();
        let elapsed = now.saturating_sub(policy.start_time);
        let total_duration = policy.end_time.saturating_sub(policy.start_time);
        let refund = if now.saturating_sub(policy.created_at) <= COOLING_OFF_REFUND_SECONDS
            || total_duration == 0
        {
            policy.premium_paid
        } else {
            let elapsed_capped = elapsed.min(total_duration);
            let earned = policy
                .premium_paid
                .checked_mul(elapsed_capped as i128)
                .and_then(|v| v.checked_div(total_duration as i128))
                .unwrap_or_else(|| panic_with_error!(&env, Error::Overflow));
            // Clamp earned to [0, premium_paid] so integer division rounding
            // can never produce a negative refund or a refund above the premium (#800).
            let earned_clamped = earned.min(policy.premium_paid).max(0);
            policy.premium_paid.saturating_sub(earned_clamped)
        };

        let product = Self::load_product(&env, policy.product_id);
        if refund > 0 {
            token::Client::new(&env, &product.expected_token).transfer(
                &env.current_contract_address(),
                &policyholder,
                &refund,
            );
        }

        env.events().publish(
            (Symbol::new(&env, "policy_cancelled"),),
            PolicyCancelled {
                policy_id,
                policyholder: policyholder.clone(),
                refund_amount: refund,
            },
        );
        refund
    }

    /// Move an active policy to a new policyholder. Requires auth from both parties.
    pub fn transfer_policy(env: Env, from: Address, to: Address, policy_id: u128) {
        from.require_auth();
        to.require_auth();
        Self::ensure_not_paused(&env);

        Self::validate_policyholder(&env, &to);

        let mut policy: Policy = Self::load_policy(&env, policy_id);
        if policy.policyholder != from {
            panic_with_error!(&env, Error::Unauthorized);
        }
        if policy.status != PolicyStatus::Active {
            panic_with_error!(&env, Error::PolicyNotActive);
        }
        if from == to {
            return;
        }

        policy.policyholder = to.clone();
        env.storage()
            .persistent()
            .set(&StorageKey::Policy(policy_id), &policy);
        env.storage().persistent().extend_ttl(
            &StorageKey::Policy(policy_id),
            TTL_THRESHOLD,
            TTL_EXTEND_TO,
        );

        Self::remove_policy_from_user(&env, &from, policy_id);
        let to_key = StorageKey::UserPolicies(to.clone());
        let mut to_policies: Vec<u128> = env
            .storage()
            .persistent()
            .get(&to_key)
            .unwrap_or_else(|| Vec::new(&env));
        to_policies.push_back(policy_id);
        env.storage().persistent().set(&to_key, &to_policies);
        env.storage()
            .persistent()
            .extend_ttl(&to_key, TTL_THRESHOLD, TTL_EXTEND_TO);

        env.events().publish(
            (Symbol::new(&env, "policy_transferred"),),
            PolicyTransferred {
                policy_id,
                from,
                to,
            },
        );
    }

    // ── Status updates (called by Claims Processor) ──────────────────────────

    /// Mark a policy as Claimed and pay coverage to the policyholder.
    /// Only callable by the registered Claims Processor.
    pub fn pay_claim(env: Env, caller: Address, policy_id: u128) {
        Self::pay_claim_inner(&env, &caller, policy_id, None);
    }

    /// Mark a policy as Claimed and pay a bounded partial amount to its holder.
    /// Only callable by the registered Claims Processor.
    pub fn pay_claim_amount(env: Env, caller: Address, policy_id: u128, payout_amount: i128) {
        Self::pay_claim_inner(&env, &caller, policy_id, Some(payout_amount));
    }

    fn pay_claim_inner(
        env: &Env,
        caller: &Address,
        policy_id: u128,
        requested_amount: Option<i128>,
    ) {
        Self::require_claims_processor(env, caller);
        let mut policy: Policy = Self::load_policy(env, policy_id);
        match policy.status {
            PolicyStatus::Claimed => panic_with_error!(&env, Error::AlreadyClaimed),
            PolicyStatus::Expired => panic_with_error!(&env, Error::AlreadyExpired),
            PolicyStatus::Cancelled => panic_with_error!(&env, Error::PolicyNotActive),
            PolicyStatus::Active => {}
        }
        let payout_amount = requested_amount.unwrap_or(policy.coverage_amount);
        if payout_amount < 0 || payout_amount > policy.coverage_amount {
            panic_with_error!(&env, Error::CoverageOutOfRange);
        }
        let product = Self::load_product(env, policy.product_id);
        let token_client = token::Client::new(env, &product.expected_token);
        if payout_amount > 0 {
            match token_client.try_transfer(
                &env.current_contract_address(),
                &policy.policyholder,
                &payout_amount,
            ) {
                Ok(Ok(())) => {}
                _ => {
                    panic_with_error!(&env, Error::InsufficientPool);
                }
            }
        }

        policy.status = PolicyStatus::Claimed;
        env.storage()
            .persistent()
            .set(&StorageKey::Policy(policy_id), &policy);
        Self::record_policy_deactivated_in_stats(env, policy_id, policy.product_id);
        Self::remove_policy_from_user(env, &policy.policyholder, policy_id);

        env.events().publish(
            (Symbol::new(env, "claim_paid"), policy_id),
            (policy.policyholder.clone(), payout_amount),
        );
    }

    /// Mark a policy as Expired (trigger not met before end_time).
    /// Premium remains in the contract as earned pool revenue.
    pub fn expire_policy(env: Env, caller: Address, policy_id: u128) {
        Self::require_claims_processor(&env, &caller);
        let mut policy: Policy = Self::load_policy(&env, policy_id);
        match policy.status {
            PolicyStatus::Claimed => panic_with_error!(&env, Error::AlreadyClaimed),
            PolicyStatus::Expired => panic_with_error!(&env, Error::AlreadyExpired),
            PolicyStatus::Cancelled => panic_with_error!(&env, Error::PolicyNotActive),
            PolicyStatus::Active => {}
        }
        policy.status = PolicyStatus::Expired;
        env.storage()
            .persistent()
            .set(&StorageKey::Policy(policy_id), &policy);
        Self::record_policy_deactivated_in_stats(&env, policy_id, policy.product_id);
        Self::remove_policy_from_user(&env, &policy.policyholder, policy_id);

        let timestamp = env.ledger().timestamp();
        env.events().publish(
            (Symbol::new(&env, "policy_expired"),),
            PolicyExpired {
                policy_id,
                timestamp,
            },
        );
    }

    // ── Queries ───────────────────────────────────────────────────────────────

    /// Return the `InsuranceProduct` for the given ID. Panics if the product does not exist.
    ///
    /// Intentionally returns products in any status (`Active`, `Paused`, or
    /// `Deprecated`) so existing policies, claims, and indexers can still read
    /// historical product metadata after deprecation; new policy purchases for
    /// non-`Active` products are rejected by `buy_policy` with
    /// `Error::ProductNotActive`.
    pub fn get_product(env: Env, product_id: u128) -> InsuranceProduct {
        Self::load_product(&env, product_id)
    }

    /// Return the `Policy` for the given ID. Panics if the policy does not exist.
    pub fn get_policy(env: Env, policy_id: u128) -> Policy {
        Self::load_policy(&env, policy_id)
    }

    /// Return aggregated statistics for a product: total policies, active count,
    /// total coverage, and total premiums collected. Returns zeros if the product
    /// does not exist or has no policies.
    ///
    /// Reads pre-aggregated per-product counters in O(1) rather than scanning
    /// `1..NextPolicyId` (issue #821).
    /// Return aggregate stats for `product_id` in O(1) (#790).
    ///
    /// Counters are maintained incrementally by `buy_policy` / `cancel_policy` /
    /// `pay_claim` / `expire_policy` so this is a single persistent-storage read
    /// regardless of the number of policies. Existing policies created before
    /// incremental tracking was introduced can be backfilled with
    /// `backfill_product_stats`.
    pub fn get_product_stats(env: Env, product_id: u128) -> ProductStats {
        if !env
            .storage()
            .persistent()
            .has(&StorageKey::Product(product_id))
        {
            return ProductStats {
                product_id,
                total_policies: 0,
                active_policies: 0,
                total_coverage: 0,
                total_premium_collected: 0,
            };
        }

        env.storage()
            .persistent()
            .get::<_, ProductStats>(&StorageKey::ProductStats(product_id))
            .unwrap_or(ProductStats {
                product_id,
                total_policies: 0,
                active_policies: 0,
                total_coverage: 0,
                total_premium_collected: 0,
            })
    }

    /// Admin-only: backfill per-product stats counters for pre-existing policies
    /// created before incremental tracking was introduced (issue #821).
    ///
    /// Scans policy IDs in `[start_id.max(1), min(start_id.max(1) + capped_limit, next_id))`,
    /// where `capped_limit = limit.min(MAX_BACKFILL_BATCH)`. Policies already recorded
    /// in `StorageKey::PolicyStatsCounted` are skipped, making this function strictly
    /// idempotent — calling it repeatedly over the same or overlapping ranges will
    /// never double-count. Returns the number of newly backfilled policies.
    pub fn backfill_product_stats(env: Env, admin: Address, start_id: u128, limit: u32) -> u32 {
        Self::require_admin(&env, &admin);
        if limit == 0 {
            return 0;
        }
        let capped = limit.min(MAX_BACKFILL_BATCH) as u128;
        let next_id: u128 = env
            .storage()
            .instance()
            .get(&StorageKey::NextPolicyId)
            .unwrap_or(1);
        let start = start_id.max(1);
        if start >= next_id {
            return 0;
        }
        let end = start.saturating_add(capped).min(next_id);
        let mut backfilled: u32 = 0;

        for pid in start..end {
            let counted_key = StorageKey::PolicyStatsCounted(pid);
            if env
                .storage()
                .persistent()
                .get::<_, bool>(&counted_key)
                .unwrap_or(false)
            {
                continue;
            }
            if let Some(policy) = env
                .storage()
                .persistent()
                .get::<_, Policy>(&StorageKey::Policy(pid))
            {
                Self::record_policy_created_in_stats(&env, &policy);
                backfilled += 1;
            }
        }

        backfilled
    }

    /// Return a paginated slice of policy IDs owned by `user`. `offset` is the zero-based
    /// start index; `limit` caps the number of IDs returned.
    pub fn get_user_policies(env: Env, user: Address, offset: u32, limit: u32) -> Vec<u128> {
        let all: Vec<u128> = env
            .storage()
            .persistent()
            .get(&StorageKey::UserPolicies(user))
            .unwrap_or_else(|| Vec::new(&env));

        let mut paginated = Vec::new(&env);
        let len = all.len();
        if offset >= len {
            return paginated;
        }
        let end = (offset + limit).min(len);
        for i in offset..end {
            paginated.push_back(all.get_unchecked(i));
        }
        paginated
    }

    /// Return the IDs of all products whose status is `Active`.
    pub fn get_active_products(env: Env) -> Vec<u128> {
        env.storage()
            .instance()
            .get(&StorageKey::ActiveProducts)
            .unwrap_or_else(|| Vec::new(&env))
    }

    /// Return the USDC balance held by this contract (7-decimal stroops).
    pub fn get_contract_balance(env: Env) -> i128 {
        let usdc: Address = env
            .storage()
            .instance()
            .get(&StorageKey::UsdcToken)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotInitialized));
        token::Client::new(&env, &usdc).balance(&env.current_contract_address())
    }

    /// Return the current admin address. Panics with `NotInitialized` if not set up.
    pub fn get_admin(env: Env) -> Address {
        env.storage()
            .instance()
            .get(&StorageKey::Admin)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotInitialized))
    }

    pub fn get_pending_admin_since(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&StorageKey::PendingAdminSince)
            .unwrap_or(0)
    }

    /// Return the configured oracle verifier contract address.
    pub fn get_oracle(env: Env) -> Address {
        env.storage()
            .instance()
            .get(&StorageKey::OracleAddress)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotInitialized))
    }

    /// Return `true` if the contract is currently in emergency-pause mode.
    pub fn is_paused(env: Env) -> bool {
        env.storage()
            .instance()
            .get(&StorageKey::Paused)
            .unwrap_or(false)
    }

    /// Return the current storage schema version (defaults to 1 before any migration).
    pub fn get_version(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&StorageKey::Version)
            .unwrap_or(1)
    }

    /// Return the configured maximum number of non-deprecated products per risk pool/category.
    pub fn get_max_products_per_pool(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&StorageKey::MaxProductsPerPool)
            .unwrap_or(DEFAULT_MAX_PRODUCTS_PER_POOL)
    }

    /// Return the current non-deprecated product count for a pool/category.
    pub fn get_pool_product_count(env: Env, category: Symbol) -> u32 {
        env.storage()
            .persistent()
            .get(&StorageKey::PoolProductCount(category))
            .unwrap_or(0)
    }

    // ── Category Registry (issue #682) ────────────────────────────────────────

    /// Admin-only: register a new product category in the protocol category registry.
    pub fn register_category(env: Env, admin: Address, category: Symbol) {
        Self::require_admin(&env, &admin);

        let key = StorageKey::RegisteredCategory(category.clone());
        if !env.storage().persistent().get(&key).unwrap_or(false) {
            env.storage().persistent().set(&key, &true);
            Self::extend_to_max(&env, &key);

            let mut categories: Vec<Symbol> = env
                .storage()
                .instance()
                .get(&StorageKey::CategoryRegistry)
                .unwrap_or_else(|| Vec::new(&env));
            categories.push_back(category.clone());
            env.storage()
                .instance()
                .set(&StorageKey::CategoryRegistry, &categories);

            env.events().publish(
                (Symbol::new(&env, "category_registered"),),
                CategoryRegistered { category },
            );
        }
    }

    /// Admin-only: unregister an existing product category.
    pub fn unregister_category(env: Env, admin: Address, category: Symbol) {
        Self::require_admin(&env, &admin);

        let key = StorageKey::RegisteredCategory(category.clone());
        if !env.storage().persistent().get(&key).unwrap_or(false) {
            panic_with_error!(&env, Error::InvalidCategory);
        }

        env.storage().persistent().set(&key, &false);
        Self::extend_to_max(&env, &key);

        let categories: Vec<Symbol> = env
            .storage()
            .instance()
            .get(&StorageKey::CategoryRegistry)
            .unwrap_or_else(|| Vec::new(&env));
        let mut updated: Vec<Symbol> = Vec::new(&env);
        for i in 0..categories.len() {
            let cat = categories.get_unchecked(i);
            if cat != category {
                updated.push_back(cat);
            }
        }
        env.storage()
            .instance()
            .set(&StorageKey::CategoryRegistry, &updated);

        env.events().publish(
            (Symbol::new(&env, "category_unregistered"),),
            CategoryUnregistered { category },
        );
    }

    /// Return true if `category` is currently registered.
    pub fn is_category_registered(env: Env, category: Symbol) -> bool {
        env.storage()
            .persistent()
            .get(&StorageKey::RegisteredCategory(category))
            .unwrap_or(false)
    }

    /// Return all currently registered product categories.
    pub fn get_registered_categories(env: Env) -> Vec<Symbol> {
        env.storage()
            .instance()
            .get(&StorageKey::CategoryRegistry)
            .unwrap_or_else(|| Vec::new(&env))
    }

    /// Admin-only: register an oracle data type and its trigger class (issue #975).
    ///
    /// `Binary` is for event readings; `Threshold` and `Parametric` are for
    /// measured readings. Registration also classifies existing data types
    /// whose trigger class was not recorded by an older contract version.
    pub fn register_oracle_data_type(
        env: Env,
        admin: Address,
        data_type: Symbol,
        trigger_type: TriggerType,
    ) {
        Self::require_admin(&env, &admin);

        let key = StorageKey::RegisteredOracleDataType(data_type.clone());
        if !env.storage().persistent().get(&key).unwrap_or(false) {
            env.storage().persistent().set(&key, &true);
            Self::extend_to_max(&env, &key);

            let mut types: Vec<Symbol> = env
                .storage()
                .instance()
                .get(&StorageKey::OracleDataTypeRegistry)
                .unwrap_or_else(|| Vec::new(&env));
            types.push_back(data_type.clone());
            env.storage()
                .instance()
                .set(&StorageKey::OracleDataTypeRegistry, &types);
        }
        let trigger_key = StorageKey::OracleDataTypeTriggerType(data_type);
        env.storage().persistent().set(&trigger_key, &trigger_type);
        Self::extend_to_max(&env, &trigger_key);
    }

    /// Return true if `data_type` is currently registered (issue #745).
    pub fn is_oracle_data_type_registered(env: Env, data_type: Symbol) -> bool {
        env.storage()
            .persistent()
            .get(&StorageKey::RegisteredOracleDataType(data_type.clone()))
            .unwrap_or_else(|| {
                data_type == symbol_short!("weather")
                    || data_type == symbol_short!("flight")
                    || data_type == symbol_short!("disaster")
                    || data_type == symbol_short!("onchain")
                    || data_type == symbol_short!("defi")
                    || data_type == symbol_short!("health")
            })
    }

    /// Return all currently registered oracle data types (issue #745).
    pub fn get_registered_oracle_data_types(env: Env) -> Vec<Symbol> {
        env.storage()
            .instance()
            .get(&StorageKey::OracleDataTypeRegistry)
            .unwrap_or_else(|| {
                soroban_sdk::vec![
                    &env,
                    symbol_short!("weather"),
                    symbol_short!("flight"),
                    symbol_short!("disaster"),
                    symbol_short!("onchain"),
                    symbol_short!("defi"),
                    symbol_short!("health"),
                ]
            })
    }

    // ── Admin: emergency controls ─────────────────────────────────────────────

    /// Emergency pause — halts buy_policy for all products.
    pub fn emergency_pause(env: Env, admin: Address) {
        Self::require_admin(&env, &admin);
        env.storage().instance().set(&StorageKey::Paused, &true);
    }

    pub fn emergency_resume(env: Env, admin: Address) {
        Self::require_admin(&env, &admin);
        env.storage().instance().set(&StorageKey::Paused, &false);
    }

    /// Propose a new admin. Only the current admin can call this.
    ///
    /// Panics with `AdminTransferPending` while a transfer is already pending:
    /// re-proposing would rewrite `PendingAdminSince` and reset the
    /// `ADMIN_TRANSFER_TIMELOCK`, letting the current admin keep a transfer
    /// perpetually un-acceptable (issue #457).
    pub fn propose_new_admin(env: Env, admin: Address, new_admin: Address) {
        Self::require_admin(&env, &admin);
        // Issue #457: reject a fresh proposal while one is already pending —
        // the armed transfer must complete (be accepted) before another can
        // be made, so the timelock clock can never be reset by re-proposing.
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

        // Issue #983: same guardian gate as the other three core contracts.
        if Self::get_guardian_threshold(env.clone()) > 0 {
            let pending = PendingAdminChange {
                new_admin,
                approvals: Vec::new(&env),
            };
            env.storage()
                .instance()
                .set(&StorageKey::PendingAdminChange, &pending);
            return;
        }

        // Store the proposed admin and arm the timelock (issue #356).
        env.storage()
            .instance()
            .set(&StorageKey::PendingAdmin, &new_admin);
        env.storage()
            .instance()
            .set(&StorageKey::PendingAdminSince, &env.ledger().timestamp());
    }

    /// Guardian approval for a pending admin-change proposal. Once enough
    /// guardians have approved (>= threshold) the transfer is armed and the
    /// `ADMIN_TRANSFER_TIMELOCK` clock starts; `new_admin` must still call
    /// `accept_admin` (issue #983).
    pub fn approve_admin_change(env: Env, guardian: Address, new_admin: Address) {
        guardian.require_auth();
        let guardians = Self::get_guardians(env.clone());
        if !guardians.iter().any(|member| member == guardian) {
            panic_with_error!(&env, GuardianError::NotGuardian);
        }

        let mut pending: PendingAdminChange = env
            .storage()
            .instance()
            .get(&StorageKey::PendingAdminChange)
            .unwrap_or_else(|| panic_with_error!(&env, GuardianError::NoPendingUpgrade));
        if pending.new_admin != new_admin {
            panic_with_error!(&env, GuardianError::NoPendingUpgrade);
        }
        if pending.approvals.iter().any(|member| member == guardian) {
            panic_with_error!(&env, GuardianError::AlreadyApprovedAction);
        }
        pending.approvals.push_back(guardian);

        if pending.approvals.len() >= Self::get_guardian_threshold(env.clone()) {
            env.storage()
                .instance()
                .remove(&StorageKey::PendingAdminChange);
            env.storage()
                .instance()
                .set(&StorageKey::PendingAdmin, &new_admin);
            env.storage()
                .instance()
                .set(&StorageKey::PendingAdminSince, &env.ledger().timestamp());
        } else {
            env.storage()
                .instance()
                .set(&StorageKey::PendingAdminChange, &pending);
        }
    }

    /// Admin-only: withdraw an admin-change proposal that is still collecting
    /// guardian approvals. Use `cancel_admin_transfer` once it is armed.
    pub fn cancel_pending_admin_change(env: Env, admin: Address) {
        Self::require_admin(&env, &admin);
        if !env
            .storage()
            .instance()
            .has(&StorageKey::PendingAdminChange)
        {
            panic_with_error!(&env, GuardianError::NoPendingUpgrade);
        }
        env.storage()
            .instance()
            .remove(&StorageKey::PendingAdminChange);
    }

    /// Cancel a pending admin transfer during the timelock window (#692).
    pub fn cancel_admin_transfer(env: Env, admin: Address) {
        Self::require_admin(&env, &admin);
        env.storage().instance().remove(&StorageKey::PendingAdmin);
        env.storage()
            .instance()
            .remove(&StorageKey::PendingAdminSince);
    }

    /// Accept the proposed admin. Only the proposed admin can call this, and
    /// only once `ADMIN_TRANSFER_TIMELOCK` has elapsed since the transfer was
    /// proposed (issue #356).
    pub fn accept_admin(env: Env, admin: Address) {
        let pending_admin: Address = env
            .storage()
            .instance()
            .get(&StorageKey::PendingAdmin)
            .unwrap_or_else(|| panic_with_error!(&env, Error::Unauthorized));
        // Only the pending admin can accept
        if pending_admin != admin {
            panic_with_error!(&env, Error::Unauthorized);
        }
        admin.require_auth();
        let since: u64 = env
            .storage()
            .instance()
            .get(&StorageKey::PendingAdminSince)
            .unwrap_or(0);
        if env.ledger().timestamp() < since.saturating_add(ADMIN_TRANSFER_TIMELOCK) {
            panic_with_error!(&env, Error::AdminTimelockNotExpired);
        }
        // Update admin
        env.storage().instance().set(&StorageKey::Admin, &admin);
        // Clear the proposal
        env.storage().instance().remove(&StorageKey::PendingAdmin);
        env.storage()
            .instance()
            .remove(&StorageKey::PendingAdminSince);
        // Emit event
        env.events().publish(
            (Symbol::new(&env, "admin_updated"),),
            AdminUpdated { new_admin: admin },
        );
    }

    /// Admin-only: configure the maximum non-deprecated products per pool/category.
    pub fn set_max_products_per_pool(env: Env, admin: Address, max_products: u32) {
        Self::require_admin(&env, &admin);
        if max_products == 0 {
            panic_with_error!(&env, Error::InvalidMaxProducts);
        }
        env.storage()
            .instance()
            .set(&StorageKey::MaxProductsPerPool, &max_products);
        env.events()
            .publish((Symbol::new(&env, "max_products_updated"),), max_products);
    }

    /// Set how long before `end_time` a policy counts as expiring soon.
    ///
    /// The window must be non-zero: a zero window would make the warning fire
    /// at the same instant cover lapses, which is the situation this mechanism
    /// exists to avoid.
    pub fn set_expiry_warning_window(env: Env, admin: Address, window: u64) {
        Self::require_admin(&env, &admin);
        if window == 0 {
            panic_with_error!(&env, Error::InvalidWarningWindow);
        }
        env.storage()
            .instance()
            .set(&StorageKey::ExpiryWarningWindow, &window);
        env.events().publish(
            (Symbol::new(&env, "expiry_window_updated"),),
            ExpiryWarningWindowUpdated { window },
        );
    }

    /// The configured expiry warning window in seconds (default: 7 days).
    pub fn get_expiry_warning_window(env: Env) -> u64 {
        Self::expiry_warning_window(&env)
    }

    /// Report where a policy sits relative to its own expiry, without panicking
    /// on state and without emitting anything.
    ///
    /// A caller deciding whether to renew, or a keeper deciding whether a
    /// notification is worth paying for, needs this as a value rather than as
    /// a transaction that might abort.
    pub fn get_policy_expiry_info(env: Env, policy_id: u128) -> PolicyExpiryInfo {
        let policy: Policy = Self::load_policy(&env, policy_id);
        let now = env.ledger().timestamp();
        let window = Self::expiry_warning_window(&env);

        let seconds_remaining = policy.end_time.saturating_sub(now);
        let state = if policy.status != PolicyStatus::Active {
            ExpiryState::NotActive
        } else if now >= policy.end_time {
            ExpiryState::Lapsed
        } else if seconds_remaining <= window {
            ExpiryState::ExpiringSoon
        } else {
            ExpiryState::Active
        };

        PolicyExpiryInfo {
            policy_id,
            state,
            end_time: policy.end_time,
            seconds_remaining,
            warned: env
                .storage()
                .persistent()
                .has(&StorageKey::ExpiryWarned(policy_id)),
        }
    }

    /// Emit `PolicyExpiringSoon` for a policy that has entered its warning
    /// window, so off-chain infrastructure can notify the holder.
    ///
    /// Permissionless on purpose. The party who most needs the reminder is the
    /// holder, and requiring the admin to trigger it would make coverage
    /// continuity depend on the admin running a keeper — exactly the kind of
    /// silent dependency that leaves users uncovered.
    ///
    /// Emits at most once per policy: the first successful call records a flag
    /// and later calls panic with `NotExpiringSoon`, so a permissionless entry
    /// point cannot be used to flood the event log.
    ///
    /// Panics with `NotExpiringSoon` when the policy is not Active, has not
    /// yet entered the window, has already lapsed, or has already been warned.
    pub fn notify_policy_expiring(env: Env, policy_id: u128) {
        let policy: Policy = Self::load_policy(&env, policy_id);

        if policy.status != PolicyStatus::Active {
            panic_with_error!(&env, Error::PolicyNotActive);
        }

        let now = env.ledger().timestamp();
        let window = Self::expiry_warning_window(&env);

        // Already lapsed is `expire_policy`'s job, not a warning.
        if now >= policy.end_time {
            panic_with_error!(&env, Error::NotExpiringSoon);
        }

        let seconds_remaining = policy.end_time - now;
        if seconds_remaining > window {
            panic_with_error!(&env, Error::NotExpiringSoon);
        }

        let warned_key = StorageKey::ExpiryWarned(policy_id);
        if env.storage().persistent().has(&warned_key) {
            panic_with_error!(&env, Error::NotExpiringSoon);
        }

        env.storage().persistent().set(&warned_key, &true);
        Self::extend_to_max(&env, &warned_key);

        env.events().publish(
            (Symbol::new(&env, "policy_expiring_soon"),),
            PolicyExpiringSoon {
                policy_id,
                policyholder: policy.policyholder,
                product_id: policy.product_id,
                coverage_amount: policy.coverage_amount,
                end_time: policy.end_time,
                seconds_remaining,
            },
        );
    }

    /// Scan one user's policies and emit `PolicyExpiringSoon` for each that has
    /// entered its warning window and has not been warned yet.
    ///
    /// Returns the number of events emitted. Policies that are ineligible are
    /// skipped rather than aborting the call — a keeper sweeping a user's book
    /// should not lose the whole batch because one policy was already warned.
    ///
    /// Scans at most `MAX_EXPIRY_SCAN` policies per call to bound the
    /// instruction budget of a permissionless entry point.
    pub fn notify_expiring_policies(env: Env, user: Address, offset: u32) -> u32 {
        let ids: Vec<u128> = env
            .storage()
            .persistent()
            .get(&StorageKey::UserPolicies(user))
            .unwrap_or_else(|| Vec::new(&env));

        let now = env.ledger().timestamp();
        let window = Self::expiry_warning_window(&env);
        let mut emitted = 0u32;
        let mut scanned = 0u32;

        let mut i = offset;
        while i < ids.len() && scanned < MAX_EXPIRY_SCAN {
            scanned += 1;
            let policy_id = ids.get_unchecked(i);
            i += 1;

            let policy: Policy = match env
                .storage()
                .persistent()
                .get(&StorageKey::Policy(policy_id))
            {
                Some(p) => p,
                None => continue,
            };

            if policy.status != PolicyStatus::Active || now >= policy.end_time {
                continue;
            }

            let seconds_remaining = policy.end_time - now;
            if seconds_remaining > window {
                continue;
            }

            let warned_key = StorageKey::ExpiryWarned(policy_id);
            if env.storage().persistent().has(&warned_key) {
                continue;
            }

            env.storage().persistent().set(&warned_key, &true);
            Self::extend_to_max(&env, &warned_key);

            env.events().publish(
                (Symbol::new(&env, "policy_expiring_soon"),),
                PolicyExpiringSoon {
                    policy_id,
                    policyholder: policy.policyholder,
                    product_id: policy.product_id,
                    coverage_amount: policy.coverage_amount,
                    end_time: policy.end_time,
                    seconds_remaining,
                },
            );
            emitted += 1;
        }

        emitted
    }

    // ── Internal helpers ─────────────────────────────────────────────────────

    /// Record a newly created (or backfilled) policy in its product's O(1) stats
    /// counters and mark it as counted so backfill remains strictly idempotent (issue #821).
    fn record_policy_created_in_stats(env: &Env, policy: &Policy) {
        let stats_key = StorageKey::ProductStats(policy.product_id);
        let mut stats: ProductStats =
            env.storage()
                .persistent()
                .get(&stats_key)
                .unwrap_or(ProductStats {
                    product_id: policy.product_id,
                    total_policies: 0,
                    active_policies: 0,
                    total_coverage: 0,
                    total_premium_collected: 0,
                });
        stats.total_policies = stats
            .total_policies
            .checked_add(1)
            .unwrap_or_else(|| panic_with_error!(env, Error::Overflow));
        if policy.status == PolicyStatus::Active {
            stats.active_policies = stats
                .active_policies
                .checked_add(1)
                .unwrap_or_else(|| panic_with_error!(env, Error::Overflow));
        }
        stats.total_coverage = stats
            .total_coverage
            .checked_add(policy.coverage_amount)
            .unwrap_or_else(|| panic_with_error!(env, Error::Overflow));
        stats.total_premium_collected = stats
            .total_premium_collected
            .checked_add(policy.premium_paid)
            .unwrap_or_else(|| panic_with_error!(env, Error::Overflow));

        env.storage().persistent().set(&stats_key, &stats);
        env.storage()
            .persistent()
            .extend_ttl(&stats_key, TTL_THRESHOLD, TTL_EXTEND_TO);

        let counted_key = StorageKey::PolicyStatsCounted(policy.id);
        env.storage().persistent().set(&counted_key, &true);
        env.storage()
            .persistent()
            .extend_ttl(&counted_key, TTL_THRESHOLD, TTL_EXTEND_TO);
    }

    /// Decrement `active_policies` when an active policy transitions to
    /// `Cancelled`, `Claimed`, or `Expired` (issue #821). Only decrements if the
    /// policy was already counted, preventing underflow on un-backfilled legacy policies.
    fn record_policy_deactivated_in_stats(env: &Env, policy_id: u128, product_id: u128) {
        let counted_key = StorageKey::PolicyStatsCounted(policy_id);
        if !env
            .storage()
            .persistent()
            .get::<_, bool>(&counted_key)
            .unwrap_or(false)
        {
            return;
        }
        let stats_key = StorageKey::ProductStats(product_id);
        if let Some(mut stats) = env
            .storage()
            .persistent()
            .get::<_, ProductStats>(&stats_key)
        {
            stats.active_policies = stats.active_policies.saturating_sub(1);
            env.storage().persistent().set(&stats_key, &stats);
            env.storage()
                .persistent()
                .extend_ttl(&stats_key, TTL_THRESHOLD, TTL_EXTEND_TO);
        }
    }

    pub(crate) fn validate_oracle_key(env: &Env, oracle_key: &Symbol) {
        let sym_val = oracle_key.to_symbol_val();
        let sym_str: Result<SymbolStr, _> = SymbolStr::try_from_val(env, &sym_val);
        match sym_str {
            Ok(s) => {
                let s_str: &str = s.as_ref();
                let bytes: &[u8] = s_str.as_bytes();
                if bytes.len() < 3 || bytes.len() > 9 {
                    panic_with_error!(env, Error::InvalidOracleKey);
                }
                let mut has_alpha = false;
                for &b in bytes {
                    if b.is_ascii_lowercase() || b.is_ascii_uppercase() {
                        has_alpha = true;
                    } else if !b.is_ascii_digit() {
                        panic_with_error!(env, Error::InvalidOracleKey);
                    }
                }
                if !has_alpha {
                    panic_with_error!(env, Error::InvalidOracleKey);
                }
            }
            Err(_) => {
                panic_with_error!(env, Error::InvalidOracleKey);
            }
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

    fn require_claims_processor(env: &Env, caller: &Address) {
        let cp: Address = env
            .storage()
            .instance()
            .get(&StorageKey::ClaimsProcessor)
            .unwrap_or_else(|| panic_with_error!(env, Error::ClaimsProcessorNotSet));
        if *caller != cp {
            panic_with_error!(env, Error::Unauthorized);
        }
        caller.require_auth();
    }

    fn ensure_not_paused(env: &Env) {
        if env
            .storage()
            .instance()
            .get::<_, bool>(&StorageKey::Paused)
            .unwrap_or(false)
        {
            panic_with_error!(env, Error::Unauthorized);
        }
    }

    fn remove_policy_from_user(env: &Env, user: &Address, policy_id: u128) {
        let key = StorageKey::UserPolicies(user.clone());
        let mut user_policies: Vec<u128> = env
            .storage()
            .persistent()
            .get(&key)
            .unwrap_or_else(|| Vec::new(env));
        let mut pos: Option<u32> = None;
        for i in 0..user_policies.len() {
            if user_policies.get_unchecked(i) == policy_id {
                pos = Some(i);
                break;
            }
        }
        if let Some(i) = pos {
            user_policies.remove(i);
            env.storage().persistent().set(&key, &user_policies);
            Self::extend_to_max(env, &key);
        }
    }

    fn expiry_warning_window(env: &Env) -> u64 {
        env.storage()
            .instance()
            .get(&StorageKey::ExpiryWarningWindow)
            .unwrap_or(DEFAULT_EXPIRY_WARNING_WINDOW)
    }

    fn extend_to_max(env: &Env, key: &StorageKey) {
        let max_ttl = env.storage().max_ttl();
        env.storage().persistent().extend_ttl(key, max_ttl, max_ttl);
    }

    fn load_product(env: &Env, id: u128) -> InsuranceProduct {
        env.storage()
            .persistent()
            .get(&StorageKey::Product(id))
            .unwrap_or_else(|| panic_with_error!(env, Error::ProductNotFound))
    }

    fn load_policy(env: &Env, id: u128) -> Policy {
        env.storage()
            .persistent()
            .get(&StorageKey::Policy(id))
            .unwrap_or_else(|| panic_with_error!(env, Error::PolicyNotFound))
    }

    /// Atomically fetch-and-increment the product ID counter.
    /// Uses storage().update() to guarantee a single read-modify-write operation,
    /// preventing two concurrent ledger entries from reading the same value.
    fn next_product_id(env: &Env) -> u128 {
        let mut id = 0u128;
        env.storage()
            .instance()
            .update(&StorageKey::NextProductId, |v: Option<u128>| {
                id = v.unwrap_or(1);
                id + 1
            });
        id
    }

    fn next_policy_id(env: &Env) -> u128 {
        let mut id = 0u128;
        env.storage()
            .instance()
            .update(&StorageKey::NextPolicyId, |v: Option<u128>| {
                id = v.unwrap_or(1);
                id + 1
            });
        id
    }

    /// Upgrade the contract WASM in-place. Only the admin may call this.
    /// Storage is preserved across upgrades; only the execution code changes.
    /// Runs storage migrations if the new version requires them.
    ///
    /// Upgrade state-preservation guarantees (issue #777).
    ///
    /// Soroban's `env.deployer().update_current_contract_wasm` swaps the
    /// contract's code without touching its storage. Every entry in
    /// `env.storage().instance()`, `env.storage().persistent()`, and
    /// `env.storage().temporary()` survives the swap, so existing policies,
    /// products, and pending-oracle-change records remain readable by the
    /// new WASM.
    ///
    /// Policy data (`StorageKey::Policy(id)`, `StorageKey::PolicyIds`,
    /// `StorageKey::Product(id)`, `StorageKey::ProductIds`) is persistent
    /// and is never removed by this function. Any schema change that
    /// requires rewriting existing policies must land as a new migration
    /// in `run_migrations` (see `migrate_v1_to_v2` for the pattern) so a
    /// freshly-upgraded WASM can read legacy entries.
    ///
    /// Order of operations is deliberate:
    /// 1. Migrations run against the old-WASM storage layout.
    /// 2. The stored version is stamped.
    /// 3. The WASM is swapped.
    ///
    /// Running migrations before the swap means the new WASM never
    /// observes an un-migrated entry; stamping the version before the
    /// swap means a subsequent upgrade sees the correct current_version.
    ///
    /// Upgrade procedure for operators:
    /// - Deploy a new WASM blob to Stellar and record its `BytesN<32>`
    ///   hash.
    /// - Guardians approve the upgrade (if `GuardianThreshold > 0`;
    ///   mirrors the risk-pool approval flow — admin alone can trigger
    ///   when guardians are disabled).
    /// - Admin calls `upgrade(admin, new_wasm_hash, new_version)` with
    ///   the next sequential version number.
    /// - After the transaction commits, confirm `get_version()` reports
    ///   the new value and spot-check that `get_policy(id)` is readable
    ///   for a representative policy id — the three-step order above
    ///   guarantees it, but a sanity check costs nothing.
    pub fn upgrade(env: Env, admin: Address, new_wasm_hash: BytesN<32>, new_version: u32) {
        Self::require_admin(&env, &admin);
        let current_version: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::Version)
            .unwrap_or(1);
        if new_version <= current_version {
            panic_with_error!(&env, Error::InvalidVersion);
        }
        if new_version > CURRENT_STORAGE_VERSION {
            panic_with_error!(&env, Error::InvalidVersion);
        }

        let threshold: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::GuardianThreshold)
            .unwrap_or(0);
        if threshold > 0 {
            env.storage().instance().set(
                &StorageKey::PendingUpgrade,
                &PendingUpgrade {
                    new_wasm_hash,
                    new_version,
                    approvals: Vec::new(&env),
                },
            );
            return;
        }

        // Run migrations from current_version to new_version
        Self::run_migrations(&env, current_version, new_version);

        // Update the stored version
        env.storage()
            .instance()
            .set(&StorageKey::Version, &new_version);

        // Perform the actual WASM upgrade
        env.deployer().update_current_contract_wasm(new_wasm_hash);

        env.events().publish(
            (Symbol::new(&env, "contract_upgraded"),),
            ContractUpgraded {
                old_version: current_version,
                new_version,
            },
        );
    }

    /// Configure guardian approvals required for contract upgrades and admin
    /// transfers.
    pub fn set_guardians(env: Env, admin: Address, guardians: Vec<Address>, threshold: u32) {
        Self::require_admin(&env, &admin);
        if threshold > guardians.len() {
            panic_with_error!(&env, GuardianError::InvalidThreshold);
        }
        for (index, guardian) in guardians.iter().enumerate() {
            for other in guardians.iter().skip(index + 1) {
                if guardian == other {
                    panic_with_error!(&env, GuardianError::InvalidThreshold);
                }
            }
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

    pub fn get_guardians(env: Env) -> Vec<Address> {
        env.storage()
            .instance()
            .get(&StorageKey::Guardians)
            .unwrap_or_else(|| Vec::new(&env))
    }

    pub fn get_guardian_threshold(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&StorageKey::GuardianThreshold)
            .unwrap_or(0)
    }

    pub fn get_pending_upgrade(env: Env) -> Option<PendingUpgrade> {
        env.storage().instance().get(&StorageKey::PendingUpgrade)
    }

    pub fn approve_upgrade(env: Env, guardian: Address, new_wasm_hash: BytesN<32>) {
        guardian.require_auth();
        let guardians = Self::get_guardians(env.clone());
        if !guardians.iter().any(|member| member == guardian) {
            panic_with_error!(&env, GuardianError::NotGuardian);
        }

        let mut pending: PendingUpgrade = env
            .storage()
            .instance()
            .get(&StorageKey::PendingUpgrade)
            .unwrap_or_else(|| panic_with_error!(&env, GuardianError::NoPendingUpgrade));
        if pending.new_wasm_hash != new_wasm_hash {
            panic_with_error!(&env, GuardianError::NoPendingUpgrade);
        }
        if pending.approvals.iter().any(|member| member == guardian) {
            panic_with_error!(&env, GuardianError::AlreadyApprovedAction);
        }
        pending.approvals.push_back(guardian.clone());
        let threshold = Self::get_guardian_threshold(env.clone());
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
            let current_version: u32 = env
                .storage()
                .instance()
                .get(&StorageKey::Version)
                .unwrap_or(1);
            env.storage().instance().remove(&StorageKey::PendingUpgrade);
            Self::run_migrations(&env, current_version, pending.new_version);
            env.storage()
                .instance()
                .set(&StorageKey::Version, &pending.new_version);
            env.deployer().update_current_contract_wasm(new_wasm_hash);
            env.events().publish(
                (Symbol::new(&env, "contract_upgraded"),),
                ContractUpgraded {
                    old_version: current_version,
                    new_version: pending.new_version,
                },
            );
        } else {
            env.storage()
                .instance()
                .set(&StorageKey::PendingUpgrade, &pending);
        }
    }

    pub fn cancel_pending_upgrade(env: Env, admin: Address) {
        Self::require_admin(&env, &admin);
        if !env.storage().instance().has(&StorageKey::PendingUpgrade) {
            panic_with_error!(&env, GuardianError::NoPendingUpgrade);
        }
        env.storage().instance().remove(&StorageKey::PendingUpgrade);
    }

    /// Run storage migrations from old_version to new_version.
    /// Each migration function handles a specific version transition.
    fn run_migrations(env: &Env, old_version: u32, new_version: u32) {
        if old_version == 0 || new_version <= old_version || new_version > CURRENT_STORAGE_VERSION {
            panic_with_error!(env, Error::InvalidVersion);
        }

        let mut version = old_version;
        while version < new_version {
            match version {
                1 => {
                    Self::migrate_v1_to_v2(env);
                    version = 2;
                }
                2 => {
                    Self::migrate_v2_to_v3(env);
                    version = 3;
                }
                3 => {
                    Self::migrate_v3_to_v4(env);
                    version = 4;
                }
                4 => {
                    Self::migrate_v4_to_v5(env);
                    version = 5;
                }
                _ => panic_with_error!(env, Error::InvalidVersion),
            }
        }
    }

    fn migrate_v1_to_v2(env: &Env) {
        if !env
            .storage()
            .instance()
            .has(&StorageKey::MaxProductsPerPool)
        {
            env.storage().instance().set(
                &StorageKey::MaxProductsPerPool,
                &DEFAULT_MAX_PRODUCTS_PER_POOL,
            );
        }
    }

    fn migrate_v2_to_v3(_env: &Env) {}

    fn migrate_v3_to_v4(env: &Env) {
        let next_product_id: u128 = env
            .storage()
            .instance()
            .get(&StorageKey::NextProductId)
            .unwrap_or(1);
        for product_id in 1..next_product_id {
            if let Some(product) = env
                .storage()
                .persistent()
                .get::<_, InsuranceProduct>(&StorageKey::Product(product_id))
            {
                if product.status == ProductStatus::Deprecated {
                    continue;
                }
                let normalized_name = Self::normalize_product_name(env, &product.name);
                let key = StorageKey::NormalizedProductName(normalized_name);
                let mut product_ids: Vec<u128> = env
                    .storage()
                    .persistent()
                    .get(&key)
                    .unwrap_or_else(|| Vec::new(env));
                product_ids.push_back(product_id);
                env.storage().persistent().set(&key, &product_ids);
                if product_ids.len() == 1 {
                    env.storage()
                        .persistent()
                        .extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
                }
            }
        }
    }

    fn migrate_v4_to_v5(env: &Env) {
        for data_type in [
            symbol_short!("weather"),
            symbol_short!("flight"),
            symbol_short!("disaster"),
            symbol_short!("onchain"),
            symbol_short!("defi"),
            symbol_short!("health"),
        ] {
            let trigger_type = if data_type == symbol_short!("flight")
                || data_type == symbol_short!("disaster")
                || data_type == symbol_short!("health")
            {
                TriggerType::Binary
            } else {
                TriggerType::Threshold
            };
            let key = StorageKey::OracleDataTypeTriggerType(data_type);
            env.storage().persistent().set(&key, &trigger_type);
            Self::extend_to_max(env, &key);
        }
    }

    fn normalize_product_name(env: &Env, name: &String) -> String {
        let mut buf = alloc::vec![0u8; name.len() as usize];
        name.copy_into_slice(&mut buf);
        let source = core::str::from_utf8(&buf)
            .unwrap_or_else(|_| panic_with_error!(env, Error::InvalidInput));
        let normalized: alloc::string::String =
            source.nfkc().flat_map(char::to_lowercase).collect();
        String::from_str(env, &normalized)
    }

    /// Require that an address is not the zero address (issue #730).
    fn require_not_zero_address(env: &Env, address: &Address) {
        let zero = Address::from_string(&soroban_sdk::String::from_str(env, ZERO_ADDRESS));
        if *address == zero {
            panic_with_error!(env, Error::InvalidAddress);
        }
    }

    fn validate_policyholder(env: &Env, address: &Address) {
        let address_str = address.to_string();
        if address_str.len() != 56 {
            panic_with_error!(env, Error::InvalidAddress);
        }
        let mut address_buf = [0u8; 56];
        address_str.copy_into_slice(&mut address_buf);
        if address_buf[0] != b'G' {
            panic_with_error!(env, Error::InvalidAddress);
        }
    }
}

// #[cfg(test)]
// mod test;
#[cfg(test)]
mod test_advanced;
// #[cfg(test)]
// mod test_product_names;
// #[cfg(test)]
// mod test_category_validation;
// #[cfg(test)]
// mod test_cooling_off;
// #[cfg(test)]
// mod test_product_stats;
#[cfg(test)]
mod test_admin_transfer;
#[cfg(test)]
mod test_create_products_json;
#[cfg(test)]
mod test_premium_vectors;
#[cfg(test)]
mod test_product_lifecycle;
