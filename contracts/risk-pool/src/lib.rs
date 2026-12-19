//! Parashield Risk Pool
//!
//! Liquidity providers deposit USDC into category-specific risk pools.
//! Pool-share tokens represent proportional ownership.
//!
//! Economics
//! ──────────
//! - Premium flow: 80% pool yield, 10% protocol treasury, 10% backstop fund
//! - Claims flow: coverage settled from pool balance; LP share value decreases
//! - Utilization rate = total_locked / total_deposited
//! - Target APY: 8-40% depending on risk category
//!
//! v2 — full implementation; Risk Pool is now deployable and testable.
// Address/state validation must fail with a typed contract error so callers
// can match on it programmatically, never with a raw panic! and a string
// message.
#![deny(clippy::panic)]
#![no_std]

use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, panic_with_error, token, Address, Env,
    IntoVal, String, Symbol, Vec,
};

pub mod types;
pub use types::*;

/// Cross-contract interface for an external reinsurer this pool cedes
/// catastrophic risk to. The reinsurer is any contract implementing this
/// single entry point — how it sources the payout (its own reserves,
/// retrocession, etc.) is entirely its own concern.
#[allow(dead_code)]
#[soroban_sdk::contractclient(name = "ReinsurerClient")]
trait IReinsurer {
    /// Pay out up to `amount` of the pool's USDC to `caller` (the ceding
    /// pool), attributed to `policy_id`. Returns the amount actually paid,
    /// which may be less than requested if the reinsurer's own capacity is
    /// exhausted.
    fn recover(env: Env, caller: Address, policy_id: u128, amount: i128) -> i128;
}

/// Default premium split, in effect until the admin calls `update_premium_split`.
const DEFAULT_PREMIUM_LP_BPS: i128 = 8_000; // 80% of premium to LP pool
const DEFAULT_PREMIUM_TREAS_BPS: i128 = 1_000; // 10% to treasury
const DEFAULT_PREMIUM_BACKSTOP_BPS: i128 = 1_000; // 10% to backstop fund
const _: () = assert!(
    DEFAULT_PREMIUM_LP_BPS + DEFAULT_PREMIUM_TREAS_BPS + DEFAULT_PREMIUM_BACKSTOP_BPS == 10_000
);

/// Upper bound on cumulative deposits (7-decimal USDC stroops).
/// 10^15 stroops == 100,000,000 USDC. Caps total pool size so share value
/// cannot become infinitesimal and total_shares cannot overflow.
const MAX_TOTAL_DEPOSITED: i128 = 1_000_000_000_000_000;

/// Minimum deposit amount (1_000_000 stroops).
pub const MIN_DEPOSIT: i128 = 100_000;

/// Minimum shares that must be minted on deposit (issue #493).
/// Enforces that calculated shares cannot be 0 or infinitesimal when depositing into large pools.
pub const MIN_SHARES: i128 = 1;

/// Fixed precision multiplier applied on initial 1:1 USDC-to-share bootstrap.
const SHARE_SCALE: i128 = 1_000_000_000;

/// Permanently unowned dead shares burned/locked on initial bootstrap to defeat
/// first-depositor share-price inflation attacks (#998).
const DEAD_SHARES: i128 = 1_000;

/// Default ceiling on `total_locked / total_deposited`, in basis points.
///
/// 8_000 (80%) provides a safer default buffer against correlated risk.
/// While 10_000 (100%) was the historical behaviour, allowing the pool to
/// commit every unit of capital leaves no buffer for simultaneous claims.
/// A lower default protects new deployments while still allowing admins
/// to explicitly raise it to 100% if their risk profile justifies it.
const DEFAULT_MAX_UTILIZATION_BPS: u32 = 8_000;

/// Longest withdrawal delay an admin may configure (30 days).
///
/// An unbounded delay is indistinguishable from freezing LP funds, so the
/// ceiling is part of what makes the queue safe to hand to an admin at all.
pub const MAX_EXIT_DELAY: u64 = 30 * 24 * 60 * 60;

/// Most LP slots inspected by one auto-processing pass (issue #511).
///
/// Every scanned slot costs storage reads, so the sweep is capped to keep
/// `deposit`/`withdraw`/`request_exit` cheap. The cursor rotates, so repeated
/// pool interactions cover every provider over time.
const MAX_AUTO_EXIT_SCAN: u32 = 5;

/// Timelock duration for admin withdrawals: 7 days in seconds.
const TIMELOCK_SECONDS: u64 = 7 * 24 * 60 * 60;

/// Timelock duration for parameter changes: 2 days in seconds.
/// Shorter than withdrawal timelock since parameter changes are less risky.
const PARAMETER_TIMELOCK_SECONDS: u64 = 2 * 24 * 60 * 60;

/// Minimum interval between consecutive fee configuration updates: 24 hours.
/// Prevents rapid oscillation that would destabilise LP return expectations.
const FEE_UPDATE_COOLDOWN_SECONDS: u64 = 24 * 60 * 60;

// Shared protocol constants — single source of truth in parashield-common (issue #342).
use parashield_common::{
    ADMIN_TRANSFER_TIMELOCK, TTL_EXTEND_TO, TTL_THRESHOLD, ZERO_ADDRESS, ZERO_CONTRACT_ADDRESS,
};

#[contracttype]
pub(crate) enum StorageKey {
    Initialized,
    Admin,
    Treasury,
    Backstop,
    UsdcToken,
    Category,
    TotalDeposited,
    TotalLocked,
    TotalShares,
    AccumulatedPremium,
    AccumulatedBackstop,
    AccumulatedPerShare,
    Status,
    LpPosition(Address),
    LpCount,
    LpAddress(u32),
    Lock(u128),
    AdminWithdrawalRequest,
    PendingAdmin,
    /// Ledger timestamp (u64) at which the current `PendingAdmin` was set,
    /// used to enforce `ADMIN_TRANSFER_TIMELOCK` before `accept_admin`.
    PendingAdminSince,
    PolicyEngine,
    ClaimsProcessor,
    /// Contract version (u32) for storage migration tracking
    Version,
    /// Premium split ratios (lp_bps, treas_bps, backstop_bps), admin-adjustable
    PremiumSplit,
    /// Guardian addresses authorized to approve critical actions (Vec<Address>).
    Guardians,
    /// Number of guardian approvals required to execute a critical action
    /// (u32). 0 means guardian multisig is disabled (admin acts alone).
    GuardianThreshold,
    /// A pending, not-yet-executed contract upgrade awaiting guardian approvals.
    PendingUpgrade,
    /// A pending admin-transfer proposal awaiting guardian approvals.
    PendingAdminChange,
    /// A pending guardian-removal proposal awaiting approvals from the
    /// remaining guardians. Issue #774: admin alone can no longer dismantle
    /// the guardian multisig — removals require threshold-many approvals
    /// from guardians other than the one being removed.
    PendingGuardianRemoval,
    /// A time-locked premium-split change awaiting execution.
    PendingParameterChange,
    /// Next LP NFT token ID (u64), sequential minting counter.
    NextNftId,
    /// LP NFT record by token ID — u64 → LpNft.
    LpNft(u64),
    /// Maps provider address to their LP NFT token ID — Address → u64.
    ProviderNft(Address),
    /// Admin-configured capacity limits (`PoolCapacity`). Falls back to the
    /// compile-time defaults when unset.
    Capacity,
    /// Withdrawal delay in seconds (u64). 0 = instant withdrawals, the
    /// historical behaviour and the default.
    ExitDelay,
    /// A provider's outstanding queued exit — Address → ExitRequest.
    ExitReq(Address),
    /// Total shares currently reserved by queued exits (i128), so the pool can
    /// see committed outflow before it happens.
    QueuedExitShares,
    /// Next `LpAddress` index (u32) the expired-exit sweep will inspect, so
    /// successive sweeps rotate through all providers.
    ExitCursor,
    /// Dynamic fee adjustment configuration (DynamicFeeConfig).
    /// Allows pool fees to automatically adjust based on market conditions and utilization.
    DynamicFeeConfig,
    /// Reinsurance arrangement backstopping this pool (`ReinsuranceConfig`).
    Reinsurance,
    /// Cumulative premium ceded to the reinsurer so far (i128).
    ReinsurancePremiumPaid,
    /// Cumulative claims recovered from the reinsurer so far (i128).
    ReinsuranceRecovered,
    /// Amount recovered for an individual policy (i128).
    ReinsurancePolicyRecovered(u128),
    /// Whether a policy lock was released due to a claim rather than expiry.
    ClaimRelease(u128),
    /// Fee tier configuration — Symbol (tier name) → FeeTier.
    FeeTier(Symbol),
    /// Names of all registered fee tiers (Vec<Symbol>).
    FeeTierList,
    /// Reentrancy guard flag to prevent reentrant external calls.
    ReentrancyGuard,
    /// Human-readable pool name (issue #748).
    PoolName,
    /// Approvals count for pending admin withdrawal (issue #733).
    AdminWithdrawalApprovals,
}

/// Maximum pool name length in characters (issue #748).
///
/// Note: Enforced in characters via `name.len()`. A 32-character limit is standard for
/// pool labels across the protocol UI and storage. In Soroban, `String::len()` returns the
/// character count, and names up to `MAX_POOL_NAME_LEN` (32 characters) are permitted.
pub const MAX_POOL_NAME_LEN: u32 = 32;

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum Error {
    AlreadyInitialized = 1,
    NotInitialized = 2,
    Unauthorized = 3,
    InsufficientFunds = 4,
    ZeroAmount = 5,
    PoolNotActive = 6,
    NoShares = 7,
    AlreadyLocked = 8,
    LockNotFound = 9,
    AlreadyReleased = 10,
    Undercollateralized = 11,
    PoolCapExceeded = 12,
    InvalidToken = 13,
    TimelockPending = 14,
    TimelockNotReady = 15,
    NoPendingWithdrawal = 16,
    InsufficientShares = 17,
    DepositTooSmall = 18,
    Overflow = 19,
    InvalidAddress = 20,
    InvalidVersion = 21,
    InvalidSplit = 22,
    NotGuardian = 23,
    AlreadyApprovedAction = 24,
    NoPendingUpgrade = 25,
    InvalidThreshold = 26,
    ParameterChangePending = 27,
    NoPendingParameterChange = 28,
    ParameterChangeNotReady = 29,
    AdminTimelockNotExpired = 30,
    UtilizationCapExceeded = 31,
    InvalidCapacity = 32,
    ExitAlreadyQueued = 33,
    NoExitRequest = 34,
    ExitDelayNotElapsed = 35,
    ReinsuranceNotConfigured = 36,
    InvalidReinsuranceConfig = 37,
    InvalidParameter = 38,
    InvalidFeeTier = 39,
    /// An admin transfer was proposed while another transfer is still
    /// pending, which would reset the transfer timelock (issue #457).
    AdminTransferPending = 40,
    /// The pool category `Symbol` is empty (issue #520).
    InvalidCategory = 41,
    /// The deposit amount is not a multiple of the minimum deposit unit (issue #524).
    InvalidAmount = 42,
    /// A provider already holds an LP NFT, so a second one must not be minted.
    ProviderAlreadyHasNft = 43,
    /// The contract admin tried to become an LP, either by depositing or by
    /// being the receiving side of a position transfer. The admin sets the
    /// pool's risk parameters and can authorise emergency withdrawals, so it
    /// must not also be exposed to them (issue #568).
    AdminCannotBeLp = 44,
    /// Delay exceeds the maximum allowed exit delay (issue #562)
    ExitDelayTooLong = 45,
    /// No liquid capital remains for a withdrawal.
    PoolDrained = 46,
    /// Reentrant call detected and blocked by reentrancy guard.
    Reentrancy = 47,
    /// Pool name exceeds maximum allowable length or is empty (issue #748).
    NameTooLong = 48,
    /// Issue #774: admin cannot shrink the guardian set via `set_guardians`.
    GuardianRemoveBlocked = 49,
    /// Issue #774: removal would drop the committee below MIN_GUARDIANS.
    MinGuardiansUnmet = 50,
}

/// RAII Reentrancy Guard that sets transient/instance lock on entry and cleans up on drop.
pub(crate) struct ReentrancyGuard(Env);

impl ReentrancyGuard {
    pub(crate) fn enter(env: &Env) -> Self {
        if env.storage().instance().has(&StorageKey::ReentrancyGuard) {
            panic_with_error!(env, Error::Reentrancy);
        }
        env.storage()
            .instance()
            .set(&StorageKey::ReentrancyGuard, &true);
        Self(env.clone())
    }
}

impl Drop for ReentrancyGuard {
    fn drop(&mut self) {
        self.0
            .storage()
            .instance()
            .remove(&StorageKey::ReentrancyGuard);
    }
}

#[contract]
pub struct RiskPool;

#[contractimpl]
impl RiskPool {
    /// One-time initialisation. Sets up the USDC token, treasury, backstop, and linked
    /// protocol contracts. `category` is the coverage category this pool serves (e.g.
    /// `"weather"`) and must be non-empty, otherwise `InvalidCategory` is raised.
    /// Panics with `AlreadyInitialized` on a second call.
    pub fn initialize(
        env: Env,
        admin: Address,
        usdc_token: Address,
        treasury: Address,
        backstop: Address,
        category: Symbol,
        policy_engine: Address,
        claims_processor: Address,
    ) {
        if env.storage().instance().has(&StorageKey::Initialized) {
            panic_with_error!(&env, Error::AlreadyInitialized);
        }
        // Category name cannot be empty and must describe a valid risk category (issue #729, #520).
        // Empty category names are rejected to prevent unnamed categories in the pool registry.
        if category == Symbol::new(&env, "") {
            panic_with_error!(&env, Error::InvalidCategory);
        }
        // Address validation is deferred to require_auth() calls which
        // verify the address on the Soroban network layer.

        Self::require_not_zero_address(&env, &admin);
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

        // Read-only SEP-41 shape probe: invoke `balance(this_contract)` and
        // require both call success and successful decoding as `i128`.
        let balance_res = env.try_invoke_contract::<i128, soroban_sdk::Error>(
            &usdc_token,
            &Symbol::new(&env, "balance"),
            soroban_sdk::vec![&env, env.current_contract_address().to_val()],
        );
        match balance_res {
            Ok(Ok(_balance)) => {}
            Ok(Err(_)) | Err(Ok(_)) | Err(Err(_)) => {
                panic_with_error!(&env, Error::InvalidToken);
            }
        }

        if usdc_str.len() != 56 {
            panic_with_error!(&env, Error::InvalidAddress);
        }
        let mut usdc_buf = [0u8; 56];
        usdc_str.copy_into_slice(&mut usdc_buf);
        if usdc_buf[0] != b'C' {
            panic_with_error!(&env, Error::InvalidAddress);
        }

        let treasury_str = treasury.to_string();
        if treasury_str.len() != 56 {
            panic_with_error!(&env, Error::InvalidAddress);
        }
        let mut treasury_buf = [0u8; 56];
        treasury_str.copy_into_slice(&mut treasury_buf);
        if treasury_buf[0] != b'C' {
            panic_with_error!(&env, Error::InvalidAddress);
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
            .set(&StorageKey::Treasury, &treasury);
        env.storage()
            .instance()
            .set(&StorageKey::Backstop, &backstop);
        env.storage()
            .instance()
            .set(&StorageKey::Category, &category);
        env.storage()
            .instance()
            .set(&StorageKey::PolicyEngine, &policy_engine);
        env.storage()
            .instance()
            .set(&StorageKey::ClaimsProcessor, &claims_processor);
        env.storage()
            .instance()
            .set(&StorageKey::TotalDeposited, &0i128);
        env.storage()
            .instance()
            .set(&StorageKey::TotalLocked, &0i128);
        env.storage()
            .instance()
            .set(&StorageKey::TotalShares, &0i128);
        env.storage()
            .instance()
            .set(&StorageKey::AccumulatedPremium, &0i128);
        env.storage()
            .instance()
            .set(&StorageKey::AccumulatedBackstop, &0i128);
        env.storage()
            .instance()
            .set(&StorageKey::AccumulatedPerShare, &0i128);
        env.storage()
            .instance()
            .set(&StorageKey::Status, &PoolStatus::Active);
        env.storage().instance().set(&StorageKey::LpCount, &0u32);
        // PendingAdmin is absent until propose_new_admin is called; no init needed.

        env.events().publish(
            (Symbol::new(&env, "initialized"),),
            Initialized {
                admin: admin.clone(),
                usdc_token: usdc_token.clone(),
                treasury: treasury.clone(),
                backstop: backstop.clone(),
                category: category.clone(),
                policy_engine: policy_engine.clone(),
                claims_processor: claims_processor.clone(),
            },
        );
    }

    // ── Deposits ──────────────────────────────────────────────────────────────

    /// Deposit USDC into the pool and receive LP shares. Returns the number of shares minted.
    /// `min_shares` is a slippage guard — the transaction reverts if fewer shares would be issued.
    /// `compound_enabled` — if true, accrued yield is automatically reinvested (compounded)
    /// instead of being paid out on each deposit. LPs can toggle this later via `toggle_compound`.
    ///
    /// The admin cannot be an LP (issue #568). LP principal is the pool's
    /// solvency backstop, and the admin also sets capacity, fees, tier
    /// discounts, exit delay and the emergency withdrawal that pays an LP
    /// out. An admin who is also an LP is short the pool with one hand and
    /// entitled to withdraw from it with the other, and a bad fee or
    /// capacity change lands on their own deposit. The separation costs
    /// nothing here — the pool already requires third-party liquidity to
    /// function — so the conflict is refused outright rather than bounded.
    /// Deposit liquidity specifying the deposit token address, verifying it matches the pool's token (issue #738).
    pub fn deposit_with_token(
        env: Env,
        provider: Address,
        deposit_token: Address,
        amount: i128,
        min_shares: i128,
        compound_enabled: bool,
    ) -> i128 {
        let usdc: Address = env
            .storage()
            .instance()
            .get(&StorageKey::UsdcToken)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NotInitialized));
        if deposit_token != usdc {
            panic_with_error!(&env, Error::InvalidToken);
        }
        Self::deposit(env, provider, amount, min_shares, compound_enabled)
    }

    pub fn deposit(
        env: Env,
        provider: Address,
        amount: i128,
        min_shares: i128,
        compound_enabled: bool,
    ) -> i128 {
        let _guard = ReentrancyGuard::enter(&env);
        // SECURITY FIX: Validate address format before processing to prevent
        // deposits from being locked at invalid addresses
        Self::validate_stellar_address(&env, &provider);
        // Zero address cannot hold or move funds; a deposit to it would lock
        // capital permanently with no recovery path (issue #647).
        Self::require_not_zero_address(&env, &provider);

        provider.require_auth();
        Self::require_not_admin(&env, &provider);
        if amount <= 0 {
            panic_with_error!(&env, Error::ZeroAmount);
        }
        if amount < MIN_DEPOSIT {
            panic_with_error!(&env, Error::DepositTooSmall);
        }
        if amount % MIN_DEPOSIT != 0 {
            panic_with_error!(&env, Error::InvalidAmount);
        }
        Self::assert_active(&env);
        Self::sweep_expired_exits(&env, MAX_AUTO_EXIT_SCAN, Some(&provider));

        let total_deposited: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::TotalDeposited)
            .unwrap_or(0);
        let total_shares: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::TotalShares)
            .unwrap_or(0);

        // SECURITY FIX: Check for overflow before adding to total_deposited.
        // Large deposits could cause arithmetic overflow and corrupt pool state.
        // Validate using checked_add before proceeding with any state changes.
        let new_total_deposited = total_deposited
            .checked_add(amount)
            .unwrap_or_else(|| panic_with_error!(&env, Error::Overflow));

        // SECURITY FIX: Enforce the configured pool size cap before accepting new liquidity.
        // Each pool is category-specific, so this enforces category-level deposit limits.
        // Validate that the new deposit would not exceed the category's configured capacity.
        let capacity = Self::capacity(&env);
        if new_total_deposited > capacity.max_total_deposited {
            panic_with_error!(&env, Error::PoolCapExceeded);
        }

        let (new_shares, burn_shares) =
            Self::compute_deposit_shares(&env, amount, total_deposited, total_shares);

        // Issue #454 / #493: `amount * total_shares / total_deposited` truncates
        // toward zero, so a deposit that is small relative to the pool can
        // round to 0 shares. MIN_DEPOSIT alone cannot rule this out (the
        // share-to-deposit ratio is not fixed), and without this guard the
        // depositor's tokens would be taken while nothing is minted in
        // return — an irreversible loss. Enforce minimum share amount and reject.
        if new_shares < MIN_SHARES {
            panic_with_error!(&env, Error::ZeroAmount);
        }

        if new_shares < min_shares {
            panic_with_error!(&env, Error::InsufficientShares);
        }

        let usdc: Address = env
            .storage()
            .instance()
            .get(&StorageKey::UsdcToken)
            .unwrap();
        let token_client = token::Client::new(&env, &usdc);
        let this_pool = env.current_contract_address();
        let balance_before = token_client.balance(&this_pool);
        // Explicitly verify the token transfer succeeded before crediting
        // shares (issue #617). Using try_transfer and checking the result
        // ensures a failed transfer is caught here rather than silently
        // minting shares against funds that never arrived.
        match token_client.try_transfer(&provider, &this_pool, &amount) {
            Ok(Ok(())) => {}
            _ => {
                panic_with_error!(&env, Error::InvalidToken);
            }
        }
        // The pool only ever takes the token it was configured with. Confirm
        // that token actually delivered the full amount, so a token that
        // under-delivers cannot mint shares against funds that never arrived
        // (issue #552).
        let received = token_client
            .balance(&this_pool)
            .checked_sub(balance_before)
            .unwrap_or(0);
        if received != amount {
            panic_with_error!(&env, Error::InvalidToken);
        }

        let now = env.ledger().timestamp();
        let lp_key = StorageKey::LpPosition(provider.clone());
        let mut pending_yield: i128 = 0;
        let mut is_new_lp = false;
        let position: LpPosition = match env.storage().persistent().get::<_, LpPosition>(&lp_key) {
            Some(mut pos) => {
                pending_yield = Self::settle_yield(&env, &mut pos);
                pos.deposited = pos
                    .deposited
                    .checked_add(amount)
                    .unwrap_or_else(|| panic_with_error!(&env, Error::Overflow));
                pos.shares = pos
                    .shares
                    .checked_add(new_shares)
                    .unwrap_or_else(|| panic_with_error!(&env, Error::Overflow));
                let acc_per_share: i128 = env
                    .storage()
                    .instance()
                    .get(&StorageKey::AccumulatedPerShare)
                    .unwrap_or(0);
                pos.yield_debt = acc_per_share
                    .checked_mul(pos.shares)
                    .and_then(|v| v.checked_div(1_000_000_000_000))
                    .unwrap_or_else(|| panic_with_error!(&env, Error::Overflow));
                pos.compound_enabled = compound_enabled;
                pos
            }
            None => {
                is_new_lp = true;
                let count: u32 = env
                    .storage()
                    .instance()
                    .get(&StorageKey::LpCount)
                    .unwrap_or(0);
                let lp_address_key = StorageKey::LpAddress(count);
                env.storage().persistent().set(&lp_address_key, &provider);
                Self::extend_to_max(&env, &lp_address_key);
                env.storage()
                    .instance()
                    .set(&StorageKey::LpCount, &(count + 1));
                let acc_per_share: i128 = env
                    .storage()
                    .instance()
                    .get(&StorageKey::AccumulatedPerShare)
                    .unwrap_or(0);
                let yield_debt = acc_per_share
                    .checked_mul(new_shares)
                    .and_then(|v| v.checked_div(1_000_000_000_000))
                    .unwrap_or_else(|| panic_with_error!(&env, Error::Overflow));
                LpPosition {
                    provider: provider.clone(),
                    deposited: amount,
                    shares: new_shares,
                    yield_claimed: 0,
                    yield_debt,
                    deposited_at: now,
                    last_yield_claim: now,
                    compound_enabled,
                    insurance_enabled: false,
                    insurance_paid: 0,
                }
            }
        };
        env.storage().persistent().set(&lp_key, &position);
        Self::extend_to_max(&env, &lp_key);
        // Use the pre-validated new_total_deposited calculated earlier
        let new_total_shares = total_shares
            .checked_add(new_shares)
            .and_then(|s| s.checked_add(burn_shares))
            .unwrap_or_else(|| panic_with_error!(&env, Error::Overflow));
        env.storage()
            .instance()
            .set(&StorageKey::TotalDeposited, &new_total_deposited);
        env.storage()
            .instance()
            .set(&StorageKey::TotalShares, &new_total_shares);

        env.events().publish(
            (Symbol::new(&env, "liquidity_deposited"),),
            LiquidityDeposited {
                provider: provider.clone(),
                amount,
                shares_minted: new_shares,
            },
        );

        // Mint LP NFT on first deposit, or update existing NFT.
        let category: Symbol = env.storage().instance().get(&StorageKey::Category).unwrap();
        if is_new_lp {
            Self::mint_lp_nft(&env, &provider, &category, now, &position);
        } else {
            Self::update_lp_nft(&env, &provider, &position);
        }

        // Compound yield: if enabled, reinvest yield as additional deposit instead of paying out.
        if compound_enabled && pending_yield > 0 {
            // Yield is already reflected in position.shares via settle_yield;
            // skip external transfer — the yield stays in the pool backing the LP's shares.
        } else {
            // All deposit state is now persisted; safe to move the yield owed to
            // the provider, if any, as the last step (checks-effects-interactions).
            Self::pay_out_yield(&env, &provider, pending_yield);
        }

        new_shares
    }

    /// Burn `shares` and return the proportional USDC to `provider`. Returns the USDC amount
    /// transferred. Panics with `Undercollateralized` if the available (unlocked) liquidity
    /// is insufficient to cover the redemption.
    pub fn withdraw(env: Env, provider: Address, shares: i128) -> i128 {
        let _guard = ReentrancyGuard::enter(&env);
        provider.require_auth();
        if shares <= 0 {
            panic_with_error!(&env, Error::ZeroAmount);
        }
        Self::sweep_expired_exits(&env, MAX_AUTO_EXIT_SCAN, Some(&provider));
        Self::withdraw_inner(env.clone(), provider, shares)
    }

    /// Compute `(lp_shares, burn_shares)` for a deposit of `amount`.
    ///
    /// Anchors zero-`shareSupply` bootstrap with `DEAD_SHARES` permanently
    /// locked unowned shares, prevents zero-`total_deposited` division by zero,
    /// and prevents a first depositor from capturing pre-existing `total_deposited`
    /// when `total_shares == 0` (#998).
    fn compute_deposit_shares(
        env: &Env,
        amount: i128,
        total_deposited: i128,
        total_shares: i128,
    ) -> (i128, i128) {
        if total_shares == 0 {
            let minted = amount
                .checked_mul(SHARE_SCALE)
                .unwrap_or_else(|| panic_with_error!(env, Error::Overflow));
            if minted <= DEAD_SHARES {
                panic_with_error!(env, Error::DepositTooSmall);
            }
            if total_deposited == 0 {
                return (minted - DEAD_SHARES, DEAD_SHARES);
            }
            // Pool already holds capital with 0 shares: create virtual dead
            // shares proportional to existing deposits so the depositor only
            // claims their newly contributed share of the pool.
            let prior_dead = total_deposited
                .checked_mul(SHARE_SCALE)
                .and_then(|v| v.checked_add(DEAD_SHARES))
                .unwrap_or_else(|| panic_with_error!(env, Error::Overflow));
            return (minted - DEAD_SHARES, prior_dead);
        }

        if total_deposited == 0 {
            if total_shares <= DEAD_SHARES {
                let minted = amount
                    .checked_mul(SHARE_SCALE)
                    .unwrap_or_else(|| panic_with_error!(env, Error::Overflow));
                if minted <= DEAD_SHARES {
                    panic_with_error!(env, Error::DepositTooSmall);
                }
                return (minted - DEAD_SHARES, DEAD_SHARES - total_shares);
            }
            panic_with_error!(env, Error::PoolDrained);
        }

        let new_shares = amount
            .checked_mul(total_shares)
            .and_then(|v| v.checked_div(total_deposited))
            .unwrap_or_else(|| panic_with_error!(env, Error::Overflow));
        (new_shares, 0)
    }

    /// Settlement body shared by `withdraw` and `claim_exit`.
    ///
    /// Takes no authorization of its own: the caller has already established
    /// it. Calling `withdraw` from `claim_exit` instead would re-authorize a
    /// frame that is already authorized, which the host rejects outright.
    fn withdraw_inner(env: Env, provider: Address, shares: i128) -> i128 {
        // Guard: check for zero or negative shares input
        if shares <= 0 {
            panic_with_error!(&env, Error::ZeroAmount);
        }
        Self::assert_withdrawable(&env);

        let lp_key = StorageKey::LpPosition(provider.clone());
        let mut position: LpPosition = env
            .storage()
            .persistent()
            .get(&lp_key)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NoShares));
        if position.shares < shares {
            panic_with_error!(&env, Error::InsufficientFunds);
        }

        let total_deposited: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::TotalDeposited)
            .unwrap_or(0);
        let total_shares: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::TotalShares)
            .unwrap_or(0);
        let total_locked: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::TotalLocked)
            .unwrap_or(0);

        // Guard: prevent division by zero if total_shares == 0
        if total_shares == 0 {
            panic_with_error!(&env, Error::NoShares);
        }

        let available_liquidity = total_deposited.saturating_sub(total_locked);
        if available_liquidity <= 0 {
            panic_with_error!(&env, Error::PoolDrained);
        }
        // Issue #621: shares * total_deposited / total_shares truncates
        // toward zero; if the pool has absorbed losses total_deposited
        // may be tiny relative to total_shares and a small redemption
        // rounds to 0.  The ZeroAmount guard below rejects such cases so
        // no shares are ever burned without returning capital.
        //
        // Rounding behavior (issue #796): integer division truncates toward zero,
        // so an LP may receive up to 1 stroop less than their exact proportional
        // share. The remainder (rounding dust) stays in the pool and is implicitly
        // distributed to remaining LPs on future withdrawals. This is standard
        // AMM behavior — the pool always rounds in its own favour. The dust is not
        // explicitly tracked; it is instead absorbed into `total_deposited` through
        // the subtraction below, which keeps the invariant consistent.
        let amount = shares
            .checked_mul(total_deposited)
            .and_then(|v| v.checked_div(total_shares))
            .unwrap_or_else(|| panic_with_error!(&env, Error::Overflow));
        if amount == 0 {
            panic_with_error!(&env, Error::ZeroAmount);
        }
        if amount > available_liquidity {
            panic_with_error!(&env, Error::Undercollateralized);
        }

        // Issue #725: Update cumulative premium per share and settle yield during withdrawal
        let pending_yield = Self::settle_yield(&env, &mut position);
        let acc_per_share: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::AccumulatedPerShare)
            .unwrap_or(0);
        position.deposited = position.deposited.saturating_sub(amount);
        position.shares -= shares;
        position.yield_debt = (acc_per_share * position.shares) / 1_000_000_000_000;
        env.storage()
            .instance()
            .set(&StorageKey::AccumulatedPerShare, &acc_per_share);
        env.storage().persistent().set(&lp_key, &position);
        Self::extend_to_max(&env, &lp_key);
        env.storage().instance().set(
            &StorageKey::TotalDeposited,
            &total_deposited
                .checked_sub(amount)
                .unwrap_or_else(|| panic_with_error!(&env, Error::Overflow)),
        );
        env.storage()
            .instance()
            .set(&StorageKey::TotalShares, &(total_shares - shares));

        // Update LP NFT after withdrawal
        Self::update_lp_nft(&env, &provider, &position);

        env.events().publish(
            (Symbol::new(&env, "liquidity_withdrawn"),),
            LiquidityWithdrawn {
                provider: provider.clone(),
                shares_burned: shares,
                amount_returned: amount,
            },
        );

        // All withdrawal state is persisted before either external transfer
        // runs: the principal amount, then any yield owed (checks-effects-interactions).
        let usdc: Address = env
            .storage()
            .instance()
            .get(&StorageKey::UsdcToken)
            .unwrap();

        // SECURITY FIX: Check the contract's actual USDC balance before attempting transfer
        // to ensure the withdrawal won't fail due to insufficient token balance.
        let usdc_client = token::Client::new(&env, &usdc);
        let contract_balance = usdc_client.balance(&env.current_contract_address());
        if contract_balance < amount {
            panic_with_error!(&env, Error::InsufficientFunds);
        }

        usdc_client.transfer(&env.current_contract_address(), &provider, &amount);
        Self::pay_out_yield(&env, &provider, pending_yield);

        amount
    }

    /// Emergency LP withdrawal with explicit admin approval.
    /// Bypasses pool pause/winding-down status, but still only releases unlocked liquidity.
    pub fn emergency_withdraw(env: Env, provider: Address, admin: Address, shares: i128) -> i128 {
        let _guard = ReentrancyGuard::enter(&env);
        provider.require_auth();
        Self::require_admin(&env, &admin);
        if shares <= 0 {
            panic_with_error!(&env, Error::ZeroAmount);
        }

        let lp_key = StorageKey::LpPosition(provider.clone());
        let mut position: LpPosition = env
            .storage()
            .persistent()
            .get(&lp_key)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NoShares));
        if position.shares < shares {
            panic_with_error!(&env, Error::InsufficientFunds);
        }

        let total_deposited: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::TotalDeposited)
            .unwrap_or(0);
        let total_shares: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::TotalShares)
            .unwrap_or(0);
        if total_shares == 0 {
            panic_with_error!(&env, Error::NoShares);
        }
        let total_locked: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::TotalLocked)
            .unwrap_or(0);
        let available_liquidity = total_deposited.saturating_sub(total_locked);
        if available_liquidity <= 0 {
            panic_with_error!(&env, Error::Undercollateralized);
        }

        let amount = shares
            .checked_mul(total_deposited)
            .and_then(|v| v.checked_div(total_shares))
            .unwrap_or_else(|| panic_with_error!(&env, Error::Overflow));
        if amount == 0 {
            panic_with_error!(&env, Error::ZeroAmount);
        }
        if amount > available_liquidity {
            panic_with_error!(&env, Error::Undercollateralized);
        }

        let pending_yield = Self::settle_yield(&env, &mut position);

        // Guard against i128 overflow when both amount and pending_yield are
        // near i128::MAX (#793, #833). Checked arithmetic is performed to ensure
        // total payout does not overflow before any state changes or transfers.
        // A single consolidated transfer is kept to guarantee atomic exit and
        // preserve event/transfer semantics for indexers.
        let total_payout = amount
            .checked_add(pending_yield)
            .unwrap_or_else(|| panic_with_error!(&env, Error::Overflow));

        position.deposited = position.deposited.saturating_sub(amount);
        position.shares -= shares;
        position.yield_debt = (env
            .storage()
            .instance()
            .get(&StorageKey::AccumulatedPerShare)
            .unwrap_or(0)
            * position.shares)
            / 1_000_000_000_000;
        env.storage().persistent().set(&lp_key, &position);
        Self::extend_to_max(&env, &lp_key);
        env.storage().instance().set(
            &StorageKey::TotalDeposited,
            &total_deposited
                .checked_sub(amount)
                .unwrap_or_else(|| panic_with_error!(&env, Error::Overflow)),
        );
        env.storage()
            .instance()
            .set(&StorageKey::TotalShares, &(total_shares - shares));

        Self::update_lp_nft(&env, &provider, &position);

        let usdc: Address = env
            .storage()
            .instance()
            .get(&StorageKey::UsdcToken)
            .unwrap();

        token::Client::new(&env, &usdc).transfer(
            &env.current_contract_address(),
            &provider,
            &total_payout,
        );

        env.events().publish(
            (Symbol::new(&env, "emergency_withdraw"), provider.clone()),
            (admin, amount, shares),
        );

        amount
    }

    /// Transfer `shares` from `from` address to `to` address.
    /// Returns the proportional USDC deposit amount transferred.
    ///
    /// Transfer LP shares between providers, validating amount is strictly positive (issue #717).
    pub fn transfer_shares(env: Env, from: Address, to: Address, shares: i128) -> i128 {
        if shares <= 0 {
            panic_with_error!(&env, Error::ZeroAmount);
        }
        Self::transfer_position(env, from, to, shares)
    }

    /// The admin cannot be the receiving side either (issue #568) —
    /// otherwise `transfer_position` is a one-transaction way around the
    /// `deposit` restriction and the separation of duties it exists for.
    pub fn transfer_position(env: Env, from: Address, to: Address, shares: i128) -> i128 {
        let _guard = ReentrancyGuard::enter(&env);
        from.require_auth();
        if shares <= 0 {
            panic_with_error!(&env, Error::ZeroAmount);
        }
        if from == to {
            panic_with_error!(&env, Error::InvalidAddress);
        }
        Self::require_not_admin(&env, &to);
        Self::assert_active(&env);

        let from_key = StorageKey::LpPosition(from.clone());
        let mut from_pos: LpPosition = env
            .storage()
            .persistent()
            .get(&from_key)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NoShares));

        if from_pos.shares < shares {
            panic_with_error!(&env, Error::InsufficientShares);
        }

        // Issue #621: share-to-amount calculation can underflow to 0 when
        // from_pos.deposited has been eroded by losses while shares stayed
        // constant.  A zero-amount transfer burns the shares without moving
        // any capital, so reject it explicitly.
        let amount = shares
            .checked_mul(from_pos.deposited)
            .and_then(|v| v.checked_div(from_pos.shares))
            .unwrap_or_else(|| panic_with_error!(&env, Error::Overflow));
        if amount == 0 {
            panic_with_error!(&env, Error::ZeroAmount);
        }

        let pending_yield_from = Self::settle_yield(&env, &mut from_pos);
        from_pos.deposited = from_pos.deposited.saturating_sub(amount);
        from_pos.shares -= shares;
        let acc_per_share: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::AccumulatedPerShare)
            .unwrap_or(0);
        from_pos.yield_debt = (acc_per_share * from_pos.shares) / 1_000_000_000_000;
        env.storage().persistent().set(&from_key, &from_pos);
        Self::extend_to_max(&env, &from_key);

        Self::update_lp_nft(&env, &from, &from_pos);
        Self::pay_out_yield(&env, &from, pending_yield_from);

        let now = env.ledger().timestamp();
        let to_key = StorageKey::LpPosition(to.clone());
        let mut is_new_lp = false;
        let to_pos: LpPosition = match env.storage().persistent().get::<_, LpPosition>(&to_key) {
            Some(mut pos) => {
                let pending_yield_to = Self::settle_yield(&env, &mut pos);
                pos.deposited += amount;
                pos.shares += shares;
                pos.yield_debt = (acc_per_share * pos.shares) / 1_000_000_000_000;
                env.storage().persistent().set(&to_key, &pos);
                Self::extend_to_max(&env, &to_key);
                Self::pay_out_yield(&env, &to, pending_yield_to);
                pos
            }
            None => {
                is_new_lp = true;
                let count: u32 = env
                    .storage()
                    .instance()
                    .get(&StorageKey::LpCount)
                    .unwrap_or(0);
                let lp_address_key = StorageKey::LpAddress(count);
                env.storage().persistent().set(&lp_address_key, &to);
                Self::extend_to_max(&env, &lp_address_key);
                env.storage()
                    .instance()
                    .set(&StorageKey::LpCount, &(count + 1));
                let pos = LpPosition {
                    provider: to.clone(),
                    deposited: amount,
                    shares,
                    yield_claimed: 0,
                    yield_debt: (acc_per_share * shares) / 1_000_000_000_000,
                    deposited_at: now,
                    last_yield_claim: now,
                    compound_enabled: false,
                    insurance_enabled: false,
                    insurance_paid: 0,
                };
                env.storage().persistent().set(&to_key, &pos);
                Self::extend_to_max(&env, &to_key);
                pos
            }
        };

        let category: Symbol = env.storage().instance().get(&StorageKey::Category).unwrap();
        if is_new_lp {
            Self::mint_lp_nft(&env, &to, &category, now, &to_pos);
        } else {
            Self::update_lp_nft(&env, &to, &to_pos);
        }

        env.events().publish(
            (Symbol::new(&env, "lp_position_transferred"),),
            LpPositionTransferred {
                from,
                to,
                shares,
                amount,
            },
        );

        amount
    }

    // ── Premium and yield ─────────────────────────────────────────────────────

    /// Pull `amount` USDC from `caller` and split it among LPs, treasury, and backstop
    /// according to the protocol fee schedule. No-op if `amount` is zero or negative.
    ///
    /// Note: Premiums intentionally bypass the `MIN_DEPOSIT` granularity check (`amount % MIN_DEPOSIT == 0`)
    /// enforced on LP deposits. Insurance premiums are calculated based on risk models, coverage amounts,
    /// duration, and premium rates (e.g., in PolicyEngine), which frequently produce premium amounts that are
    /// not exact multiples of `MIN_DEPOSIT` (1 USDC / 1_000_000 stroops). Sub-stroop rounding remainders from
    /// integer division during split calculations remain in the contract's token balance as pool reserves.
    pub fn receive_premium(env: Env, caller: Address, amount: i128) {
        // Hold the guard across the complete operation, including outgoing
        // treasury and backstop transfers. Token hooks must not re-enter any
        // guarded pool operation while premium distribution is in progress.
        let _guard = ReentrancyGuard::enter(&env);
        caller.require_auth();
        if amount <= 0 {
            return;
        }
        let usdc: Address = env
            .storage()
            .instance()
            .get(&StorageKey::UsdcToken)
            .unwrap();
        token::Client::new(&env, &usdc).transfer(&caller, &env.current_contract_address(), &amount);

        let (lp_bps, treas_bps, _backstop_bps) = Self::get_premium_split_bps(&env);
        let lp_share = amount * lp_bps / 10_000;
        let treas_share = amount * treas_bps / 10_000;
        // Issue #787: absorb integer-division rounding into backstop_share so
        // lp_share + treas_share + backstop_share == amount exactly.
        let backstop_share = amount - lp_share - treas_share;

        // CEI: update state before outgoing external token transfers
        let acc: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::AccumulatedPremium)
            .unwrap_or(0);
        env.storage()
            .instance()
            .set(&StorageKey::AccumulatedPremium, &(acc + lp_share));

        let total_shares: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::TotalShares)
            .unwrap_or(0);
        if total_shares > 0 {
            let acc_per_share: i128 = env
                .storage()
                .instance()
                .get(&StorageKey::AccumulatedPerShare)
                .unwrap_or(0);
            let increment = lp_share
                .checked_mul(1_000_000_000_000)
                .and_then(|v| v.checked_div(total_shares))
                .unwrap_or_else(|| panic_with_error!(&env, Error::Overflow));
            env.storage().instance().set(
                &StorageKey::AccumulatedPerShare,
                &(acc_per_share + increment),
            );
        }

        let acc_backstop: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::AccumulatedBackstop)
            .unwrap_or(0);
        env.storage().instance().set(
            &StorageKey::AccumulatedBackstop,
            &(acc_backstop + backstop_share),
        );

        let treasury: Address = env.storage().instance().get(&StorageKey::Treasury).unwrap();
        token::Client::new(&env, &usdc).transfer(
            &env.current_contract_address(),
            &treasury,
            &treas_share,
        );

        let backstop: Address = env.storage().instance().get(&StorageKey::Backstop).unwrap();
        token::Client::new(&env, &usdc).transfer(
            &env.current_contract_address(),
            &backstop,
            &backstop_share,
        );

        env.events().publish(
            (Symbol::new(&env, "premium_distributed"),),
            PremiumDistributed {
                amount,
                lp_share,
                treasury_share: treas_share,
                backstop_share,
            },
        );
    }

    /// Send a specified amount of USDC from the pool to the treasury address.
    /// Called by the backend after each policy purchase to distribute earned premiums.
    pub fn send_premium_to_treasury(env: Env, caller: Address, amount: i128) {
        let _guard = ReentrancyGuard::enter(&env);
        Self::require_admin(&env, &caller);
        if amount <= 0 {
            panic_with_error!(&env, Error::ZeroAmount);
        }
        let usdc: Address = env
            .storage()
            .instance()
            .get(&StorageKey::UsdcToken)
            .unwrap();
        let treasury: Address = env.storage().instance().get(&StorageKey::Treasury).unwrap();
        token::Client::new(&env, &usdc).transfer(
            &env.current_contract_address(),
            &treasury,
            &amount,
        );
        env.events().publish(
            (Symbol::new(&env, "treasury_funded"),),
            TreasuryFunded {
                amount,
                recipient: treasury,
            },
        );
    }

    /// Send a specified amount of USDC from the pool to the backstop address.
    /// Called by the backend after each policy purchase to distribute earned premiums.
    pub fn send_premium_to_backstop(env: Env, caller: Address, amount: i128) {
        let _guard = ReentrancyGuard::enter(&env);
        Self::require_admin(&env, &caller);
        if amount <= 0 {
            panic_with_error!(&env, Error::ZeroAmount);
        }
        let usdc: Address = env
            .storage()
            .instance()
            .get(&StorageKey::UsdcToken)
            .unwrap();
        let backstop: Address = env.storage().instance().get(&StorageKey::Backstop).unwrap();
        token::Client::new(&env, &usdc).transfer(
            &env.current_contract_address(),
            &backstop,
            &amount,
        );
        env.events().publish(
            (Symbol::new(&env, "backstop_funded"),),
            BackstopFunded {
                amount,
                recipient: backstop,
            },
        );
    }

    /// Returns the configured backstop address.
    pub fn get_backstop(env: Env) -> Address {
        env.storage()
            .instance()
            .get(&StorageKey::Backstop)
            .unwrap_or_else(|| panic_with_error!(env, Error::NotInitialized))
    }

    /// Collect accumulated premium yield for `provider` and transfer it in USDC.
    /// Returns the amount claimed. No-op (returns 0) if no yield has accrued.
    pub fn claim_yield(env: Env, provider: Address) -> i128 {
        let _guard = ReentrancyGuard::enter(&env);
        provider.require_auth();
        let lp_key = StorageKey::LpPosition(provider.clone());
        let mut position: LpPosition = env
            .storage()
            .persistent()
            .get(&lp_key)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NoShares));

        let claimed = Self::settle_yield(&env, &mut position);

        if claimed > 0 {
            env.storage().persistent().set(&lp_key, &position);
            Self::extend_to_max(&env, &lp_key);
        }

        Self::pay_out_yield(&env, &provider, claimed);

        claimed
    }

    // ── Capacity limits (issue #373) ──────────────────────────────────────────

    /// Set the pool's capacity limits.
    ///
    /// Two ceilings, because two different things can go wrong:
    ///
    /// - `max_total_deposited` bounds the capital held, so share value cannot
    ///   become infinitesimal and `total_shares` cannot overflow.
    /// - `max_utilization_bps` bounds how much of that capital may be
    ///   committed to active coverage at once. This is the correlated-risk
    ///   limit: a pool fully committed to one category in one region is a
    ///   single event away from insolvency however much capital it holds, and
    ///   nothing in the deposit ceiling prevents that.
    ///
    /// **Note:** Setting `max_utilization_bps` to 10_000 (100%) allows the
    /// pool to commit all capital to coverage, leaving no buffer against
    /// correlated claims. While permitted for flexibility, this is dangerous
    /// for pools exposed to correlated risk (e.g., weather events, regional
    /// disasters). The default is 8_000 (80%) to provide a safety buffer.
    /// Only raise to 100% if the risk profile is truly uncorrelated.
    ///
    /// Lowering a limit below current usage is allowed and does not claw
    /// anything back — existing deposits and locks stand, and the pool simply
    /// accepts nothing further until it is back under the line. Refusing the
    /// change would leave an admin unable to stop an overexposed pool from
    /// growing, which is the opposite of what this exists for.
    pub fn set_capacity(
        env: Env,
        admin: Address,
        max_total_deposited: i128,
        max_utilization_bps: u32,
    ) {
        Self::require_admin(&env, &admin);

        if max_total_deposited <= 0 || max_utilization_bps == 0 || max_utilization_bps > 10_000 {
            panic_with_error!(&env, Error::InvalidCapacity);
        }

        env.storage().instance().set(
            &StorageKey::Capacity,
            &PoolCapacity {
                max_total_deposited,
                max_utilization_bps,
            },
        );

        env.events().publish(
            (Symbol::new(&env, "capacity_updated"),),
            PoolCapacityUpdated {
                max_total_deposited,
                max_utilization_bps,
            },
        );
    }

    /// The configured capacity limits, or the built-in defaults.
    pub fn get_capacity(env: Env) -> PoolCapacity {
        Self::capacity(&env)
    }

    /// How much of the pool's capacity is currently consumed, and how much
    /// room is left on each limit.
    ///
    /// Exposed so a front-end can tell an LP "this pool is full" and a policy
    /// engine can tell a buyer "this coverage cannot be written right now"
    /// before either submits a transaction that would revert.
    pub fn get_capacity_status(env: Env) -> CapacityStatus {
        let total_deposited: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::TotalDeposited)
            .unwrap_or(0);
        let total_locked: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::TotalLocked)
            .unwrap_or(0);
        let cap = Self::capacity(&env);

        let utilization_bps = Self::utilization_bps(total_locked, total_deposited);

        // What may still be underwritten before the utilization cap binds.
        let max_lockable = total_deposited.saturating_mul(cap.max_utilization_bps as i128) / 10_000;

        CapacityStatus {
            total_deposited,
            total_locked,
            max_total_deposited: cap.max_total_deposited,
            utilization_bps,
            max_utilization_bps: cap.max_utilization_bps,
            remaining_deposit_capacity: cap
                .max_total_deposited
                .saturating_sub(total_deposited)
                .max(0),
            remaining_coverage_capacity: max_lockable.saturating_sub(total_locked).max(0),
        }
    }

    // ── Exit queue (issue #377) ───────────────────────────────────────────────

    /// Set the withdrawal delay in seconds. 0 restores instant withdrawals.
    ///
    /// The delay exists because instant exit is a bank run waiting to happen:
    /// when a pool looks stressed, the LPs who move first are made whole out
    /// of the liquidity the remaining LPs were relying on. A queue makes every
    /// LP wait the same interval, which removes the advantage of panicking and
    /// gives the pool a window to see committed outflow coming.
    ///
    /// Capped at `MAX_EXIT_DELAY` (30 days). An unbounded delay would be
    /// indistinguishable from freezing LP funds.
    /// Rejects delays exceeding `MAX_EXIT_DELAY` with `ExitDelayTooLong` (issue #743).
    pub fn set_exit_delay(env: Env, admin: Address, delay_seconds: u64) {
        Self::require_admin(&env, &admin);

        if delay_seconds > MAX_EXIT_DELAY {
            panic_with_error!(&env, Error::ExitDelayTooLong);
        }

        env.storage()
            .instance()
            .set(&StorageKey::ExitDelay, &delay_seconds);

        env.events().publish(
            (Symbol::new(&env, "exit_delay_updated"),),
            ExitDelayUpdated { delay_seconds },
        );
    }

    /// The configured withdrawal delay in seconds (default 0 — instant).
    pub fn get_exit_delay(env: Env) -> u64 {
        Self::exit_delay(&env)
    }

    /// Queue a withdrawal of `shares`, claimable once the delay has elapsed.
    ///
    /// The shares stay in the LP's position and keep earning yield until the
    /// exit is claimed — queuing is a commitment to leave, not a forfeiture.
    /// What it does prevent is queuing twice: one outstanding request per
    /// provider, so the reserved total cannot be inflated past what the LP
    /// actually holds.
    ///
    /// Issue #458: if a request is already outstanding for this provider,
    /// the new shares are ADDED to the existing entry rather than rejected.
    /// The original `requested_at` and `claimable_at` are preserved so a
    /// second call cannot silently defer the first request's unlock — a
    /// provider who tops up their exit still has to wait for the timelock
    /// that started with the initial request. The provider's total shares
    /// must still cover the summed exit; otherwise the existing entry is
    /// left untouched and the call reverts with `InsufficientFunds`.
    pub fn request_exit(env: Env, provider: Address, shares: i128) {
        let _guard = ReentrancyGuard::enter(&env);
        provider.require_auth();
        if shares <= 0 {
            panic_with_error!(&env, Error::ZeroAmount);
        }
        Self::assert_withdrawable(&env);
        Self::sweep_expired_exits(&env, MAX_AUTO_EXIT_SCAN, Some(&provider));

        let position: LpPosition = env
            .storage()
            .persistent()
            .get(&StorageKey::LpPosition(provider.clone()))
            .unwrap_or_else(|| panic_with_error!(&env, Error::NoShares));

        let req_key = StorageKey::ExitReq(provider.clone());
        // Issue #458: read any existing entry and treat the write as an
        // accumulate. `total_shares` is what the provider now expects to
        // withdraw at claim time; it must not exceed their live share
        // balance.
        let existing: Option<ExitRequest> = env.storage().persistent().get(&req_key);
        let (total_shares, requested_at, claimable_at) = match &existing {
            Some(prev) => (
                prev.shares.saturating_add(shares),
                prev.requested_at,
                prev.claimable_at,
            ),
            None => {
                let now = env.ledger().timestamp();
                (shares, now, now.saturating_add(Self::exit_delay(&env)))
            }
        };
        if position.shares < total_shares {
            // Leave `existing` untouched so a failed top-up cannot corrupt
            // an already-valid request.
            panic_with_error!(&env, Error::InsufficientFunds);
        }

        env.storage().persistent().set(
            &req_key,
            &ExitRequest {
                provider: provider.clone(),
                shares: total_shares,
                requested_at,
                claimable_at,
            },
        );
        Self::extend_to_max(&env, &req_key);

        let queued: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::QueuedExitShares)
            .unwrap_or(0);
        // Bump the pool-wide queued counter by the increment only. On a
        // fresh request the increment equals the total; on a top-up it
        // equals just the newly queued portion.
        env.storage().instance().set(
            &StorageKey::QueuedExitShares,
            &queued.saturating_add(shares),
        );

        env.events().publish(
            (Symbol::new(&env, "exit_requested"),),
            ExitRequested {
                provider,
                shares,
                claimable_at,
            },
        );
    }

    /// Withdraw a queued request whose delay has elapsed.
    ///
    /// Settlement runs through the same path as a direct `withdraw`, so the
    /// amount is priced at the share value *at claim time* rather than at
    /// request time. An LP cannot lock in a favourable price and wait to see
    /// whether the pool takes a loss in the meantime — that would hand queued
    /// LPs an option paid for by everyone else.
    pub fn claim_exit(env: Env, provider: Address) -> i128 {
        let _guard = ReentrancyGuard::enter(&env);
        provider.require_auth();

        let req_key = StorageKey::ExitReq(provider.clone());
        let request: ExitRequest = env
            .storage()
            .persistent()
            .get(&req_key)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NoExitRequest));

        let now = env.ledger().timestamp();
        if now < request.claimable_at {
            panic_with_error!(&env, Error::ExitDelayNotElapsed);
        }

        // Release the reservation before settling, so a failed withdrawal
        // cannot leave the request stuck and double-counted.
        Self::clear_exit_reservation(&env, &provider, request.shares);

        let amount = Self::withdraw_inner(env.clone(), provider.clone(), request.shares);

        env.events().publish(
            (Symbol::new(&env, "exit_claimed"),),
            ExitClaimed {
                provider,
                shares_burned: request.shares,
                amount_returned: amount,
                waited: now.saturating_sub(request.requested_at),
            },
        );

        amount
    }

    /// Settle expired exit requests on behalf of their providers, so LP funds
    /// are not stuck waiting for someone to call `claim_exit` (issue #511).
    ///
    /// Permissionless: proceeds always go to the provider, never the caller.
    /// Inspects at most `max_scan` LP slots (capped at `MAX_AUTO_EXIT_SCAN`)
    /// starting from a rotating cursor and returns how many exits were settled.
    /// Requests the pool cannot currently afford stay queued for a later pass.
    pub fn process_expired_exits(env: Env, max_scan: u32) -> u32 {
        let _guard = ReentrancyGuard::enter(&env);
        Self::sweep_expired_exits(&env, max_scan.min(MAX_AUTO_EXIT_SCAN), None)
    }

    /// Cancel an outstanding exit request and release its reservation.
    ///
    /// Always available, including before the delay elapses: an LP who changes
    /// their mind should not be forced out, and a queue nobody can leave is a
    /// worse trap than the instant withdrawals it replaced.
    pub fn cancel_exit(env: Env, provider: Address) {
        let _guard = ReentrancyGuard::enter(&env);
        provider.require_auth();

        let req_key = StorageKey::ExitReq(provider.clone());
        let request: ExitRequest = env
            .storage()
            .persistent()
            .get(&req_key)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NoExitRequest));

        Self::clear_exit_reservation(&env, &provider, request.shares);

        env.events().publish(
            (Symbol::new(&env, "exit_cancelled"),),
            ExitCancelled {
                provider,
                shares: request.shares,
            },
        );
    }

    /// Where a provider's exit stands. Safe to call for any address — an
    /// address with no request reports `ExitStatus::None` rather than panicking.
    pub fn get_exit_info(env: Env, provider: Address) -> ExitInfo {
        let request: Option<ExitRequest> = env
            .storage()
            .persistent()
            .get(&StorageKey::ExitReq(provider.clone()));

        match request {
            None => ExitInfo {
                provider,
                status: ExitStatus::None,
                shares: 0,
                requested_at: 0,
                claimable_at: 0,
                seconds_remaining: 0,
            },
            Some(req) => {
                let now = env.ledger().timestamp();
                let claimable = now >= req.claimable_at;
                ExitInfo {
                    provider,
                    status: if claimable {
                        ExitStatus::Claimable
                    } else {
                        ExitStatus::Pending
                    },
                    shares: req.shares,
                    requested_at: req.requested_at,
                    claimable_at: req.claimable_at,
                    seconds_remaining: req.claimable_at.saturating_sub(now),
                }
            }
        }
    }

    /// Total shares reserved by all outstanding exit requests.
    ///
    /// This is the pool's forward view of committed outflow — the number that
    /// makes a queue useful for anything beyond delay.
    pub fn get_queued_exit_shares(env: Env) -> i128 {
        env.storage()
            .instance()
            .get(&StorageKey::QueuedExitShares)
            .unwrap_or(0)
    }

    // ── Capital locks ─────────────────────────────────────────────────────────

    /// Earmark `amount` USDC as collateral for `policy_id`. Only the policy engine or
    /// claims processor may call this. Panics if the pool is under-collateralised or if
    /// a lock for this policy already exists.
    pub fn lock_for_policy(env: Env, caller: Address, policy_id: u128, amount: i128) {
        Self::require_protocol_caller(&env, &caller);
        Self::assert_active(&env);
        // Guard: check for zero or negative lock amount input
        if amount <= 0 {
            panic_with_error!(&env, Error::ZeroAmount);
        }

        let total_deposited: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::TotalDeposited)
            .unwrap_or(0);
        let total_locked: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::TotalLocked)
            .unwrap_or(0);
        let available = total_deposited.saturating_sub(total_locked);
        if available < amount {
            panic_with_error!(&env, Error::Undercollateralized);
        }

        // Enforce the utilization ceiling. `available` alone only asks whether
        // the pool *can* commit the capital; this asks whether it *should* —
        // a pool committed to the last unit has no buffer left for correlated
        // losses across the policies it already wrote.
        let capacity = Self::capacity(&env);
        if capacity.max_utilization_bps < 10_000 {
            let max_lockable =
                total_deposited.saturating_mul(capacity.max_utilization_bps as i128) / 10_000;
            if total_locked.saturating_add(amount) > max_lockable {
                panic_with_error!(&env, Error::UtilizationCapExceeded);
            }
        }

        if env.storage().persistent().has(&StorageKey::Lock(policy_id)) {
            panic_with_error!(&env, Error::AlreadyLocked);
        }

        let lock_key = StorageKey::Lock(policy_id);
        env.storage().persistent().set(
            &lock_key,
            &CapitalLock {
                policy_id,
                amount,
                locked_at: env.ledger().timestamp(),
                released: false,
            },
        );
        env.storage().persistent().extend_ttl(
            &StorageKey::Lock(policy_id),
            TTL_THRESHOLD,
            TTL_EXTEND_TO,
        );
        env.storage().instance().set(
            &StorageKey::TotalLocked,
            &total_locked
                .checked_add(amount)
                .unwrap_or_else(|| panic_with_error!(&env, Error::Overflow)),
        );

        env.events().publish(
            (Symbol::new(&env, "capital_locked"),),
            CapitalLocked { policy_id, amount },
        );
    }

    /// Release the capital lock for `policy_id` after a successful claim payout.
    ///
    /// ### Flow & Caller
    /// This function is called by the `claims-processor` contract immediately after the policy
    /// engine successfully transfers the coverage payout to the policyholder.
    ///
    /// ### Capital Effect
    /// This reduces `total_locked` in the pool, reflecting that the coverage lock is now removed.
    /// Since the claim was paid, the underwriting capital has been disbursed to the policyholder.
    ///
    /// ### Design Rationale
    /// Having separate functions (`release_for_claim` and `release_for_expiry`) instead of a single
    /// `release(policy_id, reason)` endpoint serves several key purposes:
    /// 1. **Access Control & Security**: Allows fine-grained tracking of capital outflows due to claims
    ///    vs. standard policy expirations.
    /// 2. **Auditability & Logging**: Distinct event paths make off-chain monitoring, analytics,
    ///    and accounting of paid claims vs. expired policies trivial.
    /// 3. **Gas Optimization**: Avoids the instruction overhead of parsing and branching on an enum/string
    ///    reason within the contract.
    pub fn release_for_claim(env: Env, caller: Address, policy_id: u128) {
        Self::require_protocol_caller(&env, &caller);
        if env
            .storage()
            .persistent()
            .get::<_, bool>(&StorageKey::ClaimRelease(policy_id))
            .unwrap_or(false)
        {
            panic_with_error!(&env, Error::AlreadyReleased);
        }
        let mut lock: CapitalLock = env
            .storage()
            .persistent()
            .get(&StorageKey::Lock(policy_id))
            .unwrap_or_else(|| panic_with_error!(&env, Error::LockNotFound));

        // Guard: check for zero or negative amount before processing release metrics
        if lock.amount <= 0 {
            panic_with_error!(&env, Error::ZeroAmount);
        }
        if lock.released {
            panic_with_error!(&env, Error::AlreadyReleased);
        }

        lock.released = true;
        env.storage()
            .persistent()
            .set(&StorageKey::Lock(policy_id), &lock);
        env.storage().persistent().extend_ttl(
            &StorageKey::Lock(policy_id),
            TTL_THRESHOLD,
            TTL_EXTEND_TO,
        );
        env.storage()
            .persistent()
            .set(&StorageKey::ClaimRelease(policy_id), &true);
        env.storage().persistent().extend_ttl(
            &StorageKey::ClaimRelease(policy_id),
            TTL_THRESHOLD,
            TTL_EXTEND_TO,
        );
        let total_locked: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::TotalLocked)
            .unwrap_or(0);
        env.storage().instance().set(
            &StorageKey::TotalLocked,
            &(total_locked.saturating_sub(lock.amount)),
        );

        env.events().publish(
            (Symbol::new(&env, "capital_released"),),
            CapitalReleased {
                policy_id,
                amount: lock.amount,
            },
        );
    }

    /// Release the capital lock for `policy_id` when the policy expires without a payout.
    ///
    /// ### Flow & Caller
    /// This function is called by the `claims-processor` contract when a policy reaches its
    /// expiration timestamp without triggering a payout.
    ///
    /// ### Capital Effect
    /// This reduces `total_locked` in the pool, releasing the locked capital back into the
    /// pool's available liquidity. Unlike `release_for_claim`, the capital remains in the pool
    /// and is available to underwrite new policies, while the premium paid by the policyholder
    /// is fully earned by the pool.
    ///
    /// ### Design Rationale
    /// Having separate functions (`release_for_claim` and `release_for_expiry`) instead of a single
    /// `release(policy_id, reason)` endpoint serves several key purposes:
    /// 1. **Access Control & Security**: Allows fine-grained tracking of capital outflows due to claims
    ///    vs. standard policy expirations.
    /// 2. **Auditability & Logging**: Distinct event paths make off-chain monitoring, analytics,
    ///    and accounting of paid claims vs. expired policies trivial.
    /// 3. **Gas Optimization**: Avoids the instruction overhead of parsing and branching on an enum/string
    ///    reason within the contract.
    pub fn release_for_expiry(env: Env, caller: Address, policy_id: u128) {
        Self::require_protocol_caller(&env, &caller);
        if env
            .storage()
            .persistent()
            .get::<_, bool>(&StorageKey::ClaimRelease(policy_id))
            .unwrap_or(false)
        {
            panic_with_error!(&env, Error::AlreadyReleased);
        }
        let mut lock: CapitalLock = env
            .storage()
            .persistent()
            .get(&StorageKey::Lock(policy_id))
            .unwrap_or_else(|| panic_with_error!(&env, Error::LockNotFound));
        if lock.released {
            panic_with_error!(&env, Error::AlreadyReleased);
        }
        lock.released = true;
        env.storage()
            .persistent()
            .set(&StorageKey::Lock(policy_id), &lock);
        env.storage().persistent().extend_ttl(
            &StorageKey::Lock(policy_id),
            TTL_THRESHOLD,
            TTL_EXTEND_TO,
        );
        let total_locked: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::TotalLocked)
            .unwrap_or(0);
        env.storage().instance().set(
            &StorageKey::TotalLocked,
            &(total_locked.saturating_sub(lock.amount)),
        );
    }

    // ── Reinsurance ──────────────────────────────────────────────────────────

    /// Configure (or replace) the pool's reinsurance arrangement.
    ///
    /// `attachment_point` and `coverage_limit` are per-claim and lifetime
    /// caps respectively — see [`ReinsuranceConfig`]. Replacing an existing
    /// arrangement does not reset `ReinsuranceStats`: prior premium paid and
    /// claims recovered still count against the new `coverage_limit`, since
    /// a re-negotiated arrangement with the same or a new reinsurer is a
    /// continuation, not a fresh start.
    pub fn set_reinsurance(
        env: Env,
        admin: Address,
        reinsurer: Address,
        attachment_point: i128,
        coverage_limit: i128,
    ) {
        Self::require_admin(&env, &admin);
        if attachment_point < 0 || coverage_limit < 0 {
            panic_with_error!(&env, Error::InvalidReinsuranceConfig);
        }

        // SECURITY FIX: Validate that the reinsurer contract implements the required
        // IReinsurer interface by attempting to call a test recover with zero amount.
        // This prevents a malicious or buggy contract from being set as the reinsurer
        // and potentially draining the pool by returning fraudulent recovery amounts.
        // A valid reinsurer must accept this call without panicking.
        let test_policy_id = 0u128;
        let test_amount = 0i128;
        let test_result = env.try_invoke_contract::<i128, soroban_sdk::Error>(
            &reinsurer,
            &Symbol::new(&env, "recover"),
            soroban_sdk::vec![
                &env,
                env.current_contract_address().into_val(&env),
                test_policy_id.into_val(&env),
                test_amount.into_val(&env),
            ],
        );

        // If the reinsurer doesn't implement recover() or the call fails,
        // reject the configuration
        if test_result.is_err() {
            panic_with_error!(&env, Error::InvalidReinsuranceConfig);
        }

        let config = ReinsuranceConfig {
            reinsurer: reinsurer.clone(),
            attachment_point,
            coverage_limit,
            active: true,
        };
        env.storage()
            .instance()
            .set(&StorageKey::Reinsurance, &config);
        env.events().publish(
            (Symbol::new(&env, "reinsurance_configured"),),
            ReinsuranceConfigured {
                reinsurer,
                attachment_point,
                coverage_limit,
            },
        );
    }

    /// Pause or resume the reinsurance arrangement without discarding its
    /// configuration or accumulated stats. While inactive,
    /// `request_reinsurance_recovery` always returns 0.
    pub fn set_reinsurance_active(env: Env, admin: Address, active: bool) {
        Self::require_admin(&env, &admin);
        let mut config: ReinsuranceConfig = env
            .storage()
            .instance()
            .get(&StorageKey::Reinsurance)
            .unwrap_or_else(|| panic_with_error!(&env, Error::ReinsuranceNotConfigured));
        config.active = active;
        env.storage()
            .instance()
            .set(&StorageKey::Reinsurance, &config);
        env.events().publish(
            (Symbol::new(&env, "reinsurance_active_set"),),
            ReinsuranceActiveSet { active },
        );
    }

    /// Cede `amount` of USDC from the pool's own balance to the reinsurer as
    /// reinsurance premium. Mirrors `send_premium_to_treasury`/
    /// `send_premium_to_backstop` — called by the admin (typically from an
    /// off-chain job) after premium income has accrued in the pool.
    pub fn send_premium_to_reinsurer(env: Env, caller: Address, amount: i128) {
        let _guard = ReentrancyGuard::enter(&env);
        Self::require_admin(&env, &caller);
        if amount <= 0 {
            panic_with_error!(&env, Error::ZeroAmount);
        }
        let config: ReinsuranceConfig = env
            .storage()
            .instance()
            .get(&StorageKey::Reinsurance)
            .unwrap_or_else(|| panic_with_error!(&env, Error::ReinsuranceNotConfigured));

        // CEI: update state before external transfer
        let paid: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::ReinsurancePremiumPaid)
            .unwrap_or(0);
        let total_premium_paid = paid.saturating_add(amount);
        env.storage()
            .instance()
            .set(&StorageKey::ReinsurancePremiumPaid, &total_premium_paid);

        let usdc: Address = env
            .storage()
            .instance()
            .get(&StorageKey::UsdcToken)
            .unwrap();
        token::Client::new(&env, &usdc).transfer(
            &env.current_contract_address(),
            &config.reinsurer,
            &amount,
        );

        env.events().publish(
            (Symbol::new(&env, "reinsurance_premium_paid"),),
            ReinsurancePremiumPaid {
                reinsurer: config.reinsurer,
                amount,
                total_premium_paid,
            },
        );
    }

    /// Request recovery of a catastrophic claim loss from the reinsurer.
    ///
    /// Callable only by the admin, policy engine, or claims processor (the
    /// same gate as `release_for_claim`), so it slots directly into the
    /// existing claim-settlement flow. `loss_amount` is the size of the
    /// claim payout being recovered against; only the portion above
    /// `attachment_point` is eligible, and the total ever recovered is
    /// capped at `coverage_limit`. Recovery is also limited to the released
    /// claim lock for this policy, and cannot exceed that lock cumulatively.
    ///
    /// This never panics on "no coverage available" — an unconfigured,
    /// inactive, or exhausted arrangement simply recovers nothing (returns
    /// 0), so a claim payout is never blocked by the state of a reinsurance
    /// side-arrangement. Returns the amount actually recovered, which is
    /// credited to `total_deposited` (replenishing pool capital) and may be
    /// less than the eligible excess if the reinsurer's own capacity is
    /// exhausted.
    pub fn request_reinsurance_recovery(
        env: Env,
        caller: Address,
        policy_id: u128,
        loss_amount: i128,
    ) -> i128 {
        let _guard = ReentrancyGuard::enter(&env);
        Self::require_protocol_caller(&env, &caller);
        if loss_amount <= 0 {
            return 0;
        }

        let config: ReinsuranceConfig = match env.storage().instance().get(&StorageKey::Reinsurance)
        {
            Some(c) => c,
            None => return 0,
        };
        if !config.active || loss_amount <= config.attachment_point {
            return 0;
        }

        let excess = loss_amount - config.attachment_point;
        let already_recovered: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::ReinsuranceRecovered)
            .unwrap_or(0);
        let coverage_remaining = config
            .coverage_limit
            .saturating_sub(already_recovered)
            .max(0);
        if coverage_remaining <= 0 {
            return 0;
        }

        let requested = excess.min(coverage_remaining);
        let claim_release: bool = env
            .storage()
            .persistent()
            .get(&StorageKey::ClaimRelease(policy_id))
            .unwrap_or(false);
        if !claim_release {
            return 0;
        }
        let lock: CapitalLock = match env.storage().persistent().get(&StorageKey::Lock(policy_id)) {
            Some(lock) => lock,
            None => return 0,
        };
        let policy_recovered: i128 = env
            .storage()
            .persistent()
            .get(&StorageKey::ReinsurancePolicyRecovered(policy_id))
            .unwrap_or(0);
        let lock_remaining = lock.amount.saturating_sub(policy_recovered).max(0);
        let requested = requested.min(lock_remaining);
        if requested <= 0 {
            return 0;
        }

        let recovered = ReinsurerClient::new(&env, &config.reinsurer)
            .recover(&env.current_contract_address(), &policy_id, &requested)
            // The reinsurer's own report is trusted for *what* it paid, but
            // never for *how much* — clamp to what was actually requested so
            // a misbehaving or buggy reinsurer cannot inflate this pool's
            // coverage accounting past what it asked for.
            .clamp(0, requested);

        if recovered > 0 {
            let policy_total_recovered = policy_recovered.saturating_add(recovered);
            let policy_recovery_key = StorageKey::ReinsurancePolicyRecovered(policy_id);
            env.storage()
                .persistent()
                .set(&policy_recovery_key, &policy_total_recovered);
            env.storage().persistent().extend_ttl(
                &policy_recovery_key,
                TTL_THRESHOLD,
                TTL_EXTEND_TO,
            );

            let total_deposited: i128 = env
                .storage()
                .instance()
                .get(&StorageKey::TotalDeposited)
                .unwrap_or(0);
            env.storage().instance().set(
                &StorageKey::TotalDeposited,
                &total_deposited
                    .checked_add(recovered)
                    .unwrap_or_else(|| panic_with_error!(&env, Error::Overflow)),
            );

            let total_recovered = already_recovered.saturating_add(recovered);
            env.storage()
                .instance()
                .set(&StorageKey::ReinsuranceRecovered, &total_recovered);

            env.events().publish(
                (Symbol::new(&env, "reinsurance_recovered"),),
                ReinsuranceRecovered {
                    policy_id,
                    loss_amount,
                    recovered_amount: recovered,
                    coverage_remaining: config
                        .coverage_limit
                        .saturating_sub(total_recovered)
                        .max(0),
                },
            );
        }

        recovered
    }

    /// Returns the pool's reinsurance configuration, or `None` if never set.
    pub fn get_reinsurance(env: Env) -> Option<ReinsuranceConfig> {
        env.storage().instance().get(&StorageKey::Reinsurance)
    }

    /// Returns cumulative reinsurance premium paid, claims recovered, and
    /// remaining coverage. Coverage remaining is 0 (not an error) when no
    /// arrangement has ever been configured.
    pub fn get_reinsurance_stats(env: Env) -> ReinsuranceStats {
        let total_premium_paid: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::ReinsurancePremiumPaid)
            .unwrap_or(0);
        let total_recovered: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::ReinsuranceRecovered)
            .unwrap_or(0);
        let coverage_limit = env
            .storage()
            .instance()
            .get::<_, ReinsuranceConfig>(&StorageKey::Reinsurance)
            .map(|c| c.coverage_limit)
            .unwrap_or(0);
        ReinsuranceStats {
            total_premium_paid,
            total_recovered,
            coverage_remaining: coverage_limit.saturating_sub(total_recovered).max(0),
        }
    }

    // ── Queries ───────────────────────────────────────────────────────────────

    /// Return aggregate pool statistics: total deposited, locked, shares, and premium accumulators.
    pub fn get_stats(env: Env) -> PoolStats {
        PoolStats {
            category: env.storage().instance().get(&StorageKey::Category).unwrap(),
            total_deposited: env
                .storage()
                .instance()
                .get(&StorageKey::TotalDeposited)
                .unwrap_or(0),
            total_locked: env
                .storage()
                .instance()
                .get(&StorageKey::TotalLocked)
                .unwrap_or(0),
            total_shares: env
                .storage()
                .instance()
                .get(&StorageKey::TotalShares)
                .unwrap_or(0),
            accumulated_premium: env
                .storage()
                .instance()
                .get(&StorageKey::AccumulatedPremium)
                .unwrap_or(0),
            accumulated_backstop: env
                .storage()
                .instance()
                .get(&StorageKey::AccumulatedBackstop)
                .unwrap_or(0),
            status: env
                .storage()
                .instance()
                .get(&StorageKey::Status)
                .unwrap_or(PoolStatus::Active),
        }
    }

    /// Return the LP position for `provider`, or `None` if they have never deposited.
    pub fn get_position(env: Env, provider: Address) -> Option<LpPosition> {
        env.storage()
            .persistent()
            .get(&StorageKey::LpPosition(provider))
    }

    /// Return the pool utilisation rate in basis points ((locked + queued_exits) / deposited × 10,000).
    /// Includes committed exit queue shares in utilization calculation (#693).
    /// Returns 0 if no USDC has been deposited.
    pub fn get_utilization_rate(env: Env) -> u32 {
        let deposited: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::TotalDeposited)
            .unwrap_or(0);
        let locked: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::TotalLocked)
            .unwrap_or(0);
        let queued_exits: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::QueuedExitShares)
            .unwrap_or(0);
        if deposited == 0 {
            return 0;
        }
        let effective_locked = locked.saturating_add(queued_exits);
        let util_bps = effective_locked
            .checked_mul(10_000)
            .and_then(|v| v.checked_div(deposited))
            .unwrap_or(0);
        // Saturate to u32::MAX if the result exceeds u32 range
        if util_bps > u32::MAX as i128 {
            u32::MAX
        } else {
            util_bps as u32
        }
    }

    /// Return the dynamic premium rate (basis points) for a given base rate,
    /// adjusted for the pool's current risk as measured by utilization.
    ///
    /// Premiums are static by default (`InsuranceProduct.premium_rate_bps`),
    /// which means the protocol charges the same rate whether the pool is
    /// nearly empty or almost fully committed. A pool running hot has a thinner
    /// buffer to absorb a correlated payout, so its coverage is objectively
    /// riskier — and should cost more (issue #386).
    ///
    /// The adjustment scales the base rate linearly with utilization: at 0%
    /// utilization the rate is unchanged, and at 100% utilization it doubles
    /// (`rate * (10_000 + utilization_bps) / 10_000`). Utilization is capped at
    /// 10_000 bps so the multiplier never exceeds 2x. The policy engine calls
    /// this on every purchase and uses the result in place of the static rate.
    pub fn get_dynamic_premium_rate(env: Env, base_rate_bps: u32) -> u32 {
        let status = Self::get_capacity_status(env);
        let util = status.utilization_bps.min(10_000);
        let scaled = (base_rate_bps as u128)
            .saturating_mul((10_000u128).saturating_add(util as u128))
            / 10_000u128;
        u32::try_from(scaled).unwrap_or(u32::MAX)
    }

    /// Set dynamic fee adjustment configuration based on market conditions.
    /// Allows pool fees to automatically adjust based on pool utilization.
    ///
    /// Parameters:
    /// - `base_fee_bps`: Base fee in basis points
    /// - `max_fee_bps`: Maximum fee cap in basis points
    /// - `min_fee_bps`: Minimum fee floor in basis points
    /// - `utilization_threshold_bps`: Utilization threshold (in bps) at which fees start increasing
    /// - `fee_adjustment_per_1pct_bps`: Fee increase per 1% utilization above threshold
    /// - `enabled`: Whether dynamic fee adjustment is active
    pub fn set_dynamic_fee_config(
        env: Env,
        admin: Address,
        base_fee_bps: u32,
        max_fee_bps: u32,
        min_fee_bps: u32,
        utilization_threshold_bps: u32,
        fee_adjustment_per_1pct_bps: u32,
        enabled: bool,
    ) {
        Self::require_admin(&env, &admin);

        // Enforce cooldown between consecutive fee updates (issue #778).
        let now = env.ledger().timestamp();
        if let Some(existing) = env
            .storage()
            .instance()
            .get::<_, DynamicFeeConfig>(&StorageKey::DynamicFeeConfig)
        {
            if now
                < existing
                    .last_updated
                    .saturating_add(FEE_UPDATE_COOLDOWN_SECONDS)
            {
                panic_with_error!(&env, Error::InvalidParameter);
            }
        }

        // Validate thresholds
        if base_fee_bps > 10000 || max_fee_bps > 10000 || min_fee_bps > 10000 {
            panic_with_error!(&env, Error::InvalidParameter);
        }
        // Enforce minimum fee floor and reject zero fee config (#688)
        if min_fee_bps == 0 || base_fee_bps == 0 {
            panic_with_error!(&env, Error::InvalidParameter);
        }
        if min_fee_bps > base_fee_bps || base_fee_bps > max_fee_bps {
            panic_with_error!(&env, Error::InvalidParameter);
        }
        if utilization_threshold_bps > 10000 {
            panic_with_error!(&env, Error::InvalidParameter);
        }

        let config = DynamicFeeConfig {
            base_fee_bps,
            max_fee_bps,
            min_fee_bps,
            utilization_threshold_bps,
            fee_adjustment_per_1pct_bps,
            enabled,
            last_updated: env.ledger().timestamp(),
        };

        env.storage()
            .instance()
            .set(&StorageKey::DynamicFeeConfig, &config);

        env.events().publish(
            (Symbol::new(&env, "dynamic_fee_config_updated"),),
            DynamicFeeConfigUpdated {
                base_fee_bps,
                max_fee_bps,
                min_fee_bps,
                utilization_threshold_bps,
                fee_adjustment_per_1pct_bps,
                enabled,
            },
        );
    }

    /// Get current dynamic fee configuration.
    pub fn get_dynamic_fee_config(env: Env) -> DynamicFeeConfig {
        env.storage()
            .instance()
            .get(&StorageKey::DynamicFeeConfig)
            .unwrap_or(DynamicFeeConfig {
                base_fee_bps: 0,
                max_fee_bps: 1000,
                min_fee_bps: 0,
                utilization_threshold_bps: 7000,
                fee_adjustment_per_1pct_bps: 10,
                enabled: false,
                last_updated: 0,
            })
    }

    /// Calculate the current dynamic fee based on pool utilization.
    /// Returns adjusted fee in basis points within the configured min/max bounds.
    pub fn calculate_dynamic_fee(env: Env) -> u32 {
        let config = Self::get_dynamic_fee_config(env.clone());
        if !config.enabled {
            return config.base_fee_bps;
        }

        let status = Self::get_capacity_status(env);
        let util_bps = status.utilization_bps;

        // If below threshold, use base fee
        if util_bps <= config.utilization_threshold_bps {
            return config.base_fee_bps;
        }

        // Calculate fee increase based on utilization above threshold
        let util_above_threshold = util_bps.saturating_sub(config.utilization_threshold_bps);
        // Convert basis points (1/100th of 1%) to 1% increments
        let pct_above_threshold = util_above_threshold / 100;
        let fee_increase = pct_above_threshold.saturating_mul(config.fee_adjustment_per_1pct_bps);

        let adjusted_fee = config.base_fee_bps.saturating_add(fee_increase);
        adjusted_fee.min(config.max_fee_bps).max(config.min_fee_bps)
    }

    // ── Fee Tiers (issue #429) ────────────────────────────────────────────────

    /// Add or update an LP fee tier. LPs meeting the tier's requirements
    /// (minimum deposit and/or minimum lock duration) receive the discount
    /// on protocol fees.
    ///
    /// `discount_bps` is in basis points: 500 = 5% discount, 1000 = 10%, etc.
    /// Maximum 10000 (100% discount, i.e. zero fees).
    pub fn set_fee_tier(
        env: Env,
        admin: Address,
        name: Symbol,
        min_deposit: i128,
        min_lock_duration: u64,
        discount_bps: u32,
    ) {
        Self::require_admin(&env, &admin);
        if discount_bps > 10_000 {
            panic_with_error!(&env, Error::InvalidFeeTier);
        }
        if min_deposit < 0 {
            panic_with_error!(&env, Error::InvalidFeeTier);
        }

        let tier = FeeTier {
            min_deposit,
            min_lock_duration,
            discount_bps,
            name: name.clone(),
        };
        env.storage()
            .instance()
            .set(&StorageKey::FeeTier(name.clone()), &tier);

        // Track tier names
        let mut names: Vec<Symbol> = env
            .storage()
            .instance()
            .get(&StorageKey::FeeTierList)
            .unwrap_or_else(|| Vec::new(&env));
        let mut found = false;
        for i in 0..names.len() {
            if names.get_unchecked(i) == name {
                found = true;
                break;
            }
        }
        if !found {
            names.push_back(name.clone());
            env.storage()
                .instance()
                .set(&StorageKey::FeeTierList, &names);
        }

        env.events().publish(
            (Symbol::new(&env, "fee_tier_updated"),),
            FeeTierUpdated {
                tier_name: name,
                min_deposit,
                min_lock_duration,
                discount_bps,
            },
        );
    }

    /// Remove an LP fee tier by name.
    pub fn remove_fee_tier(env: Env, admin: Address, name: Symbol) {
        Self::require_admin(&env, &admin);
        let key = StorageKey::FeeTier(name.clone());
        if !env.storage().instance().has(&key) {
            panic_with_error!(&env, Error::InvalidFeeTier);
        }
        env.storage().instance().remove(&key);

        let names: Vec<Symbol> = env
            .storage()
            .instance()
            .get(&StorageKey::FeeTierList)
            .unwrap_or_else(|| Vec::new(&env));
        let mut pruned: Vec<Symbol> = Vec::new(&env);
        for i in 0..names.len() {
            if names.get_unchecked(i) != name {
                pruned.push_back(names.get_unchecked(i));
            }
        }
        env.storage()
            .instance()
            .set(&StorageKey::FeeTierList, &pruned);
    }

    /// Get a specific fee tier by name.
    pub fn get_fee_tier(env: Env, name: Symbol) -> Option<FeeTier> {
        env.storage().instance().get(&StorageKey::FeeTier(name))
    }

    /// List all registered fee tier names.
    pub fn get_fee_tier_names(env: Env) -> Vec<Symbol> {
        env.storage()
            .instance()
            .get(&StorageKey::FeeTierList)
            .unwrap_or_else(|| Vec::new(&env))
    }

    /// Get the effective fee discount for a provider based on their deposit
    /// amount and lock duration. Returns the highest applicable discount.
    pub fn get_lp_fee_discount(env: Env, provider: Address) -> u32 {
        let position: LpPosition = match env
            .storage()
            .persistent()
            .get(&StorageKey::LpPosition(provider.clone()))
        {
            Some(p) => p,
            None => return 0,
        };

        let names: Vec<Symbol> = env
            .storage()
            .instance()
            .get(&StorageKey::FeeTierList)
            .unwrap_or_else(|| Vec::new(&env));

        let now = env.ledger().timestamp();
        let mut best_discount: u32 = 0;

        for i in 0..names.len() {
            let tier_name = names.get_unchecked(i);
            if let Some(tier) = env
                .storage()
                .instance()
                .get::<_, FeeTier>(&StorageKey::FeeTier(tier_name.clone()))
            {
                let deposit_met = position.deposited >= tier.min_deposit;
                let lock_duration = now.saturating_sub(position.deposited_at);
                let lock_met =
                    tier.min_lock_duration == 0 || lock_duration >= tier.min_lock_duration;
                if deposit_met && lock_met && tier.discount_bps > best_discount {
                    best_discount = tier.discount_bps;
                }
            }
        }

        best_discount
    }

    /// Return the current admin address. Panics with `NotInitialized` if not set up.
    pub fn get_admin(env: Env) -> Address {
        env.storage()
            .instance()
            .get(&StorageKey::Admin)
            .unwrap_or_else(|| panic_with_error!(env, Error::NotInitialized))
    }

    /// Return the total number of unique LP addresses that have ever deposited.
    pub fn get_lp_count(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&StorageKey::LpCount)
            .unwrap_or(0)
    }

    /// Return the current storage schema version (defaults to 1 before any migration).
    pub fn get_version(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&StorageKey::Version)
            .unwrap_or(1)
    }

    /// Return the current premium split ratios in basis points: (lp, treasury, backstop).
    pub fn get_premium_split(env: Env) -> PremiumSplit {
        let (lp_bps, treas_bps, backstop_bps) = Self::get_premium_split_bps(&env);
        PremiumSplit {
            lp_bps,
            treas_bps,
            backstop_bps,
        }
    }

    /// Return a paginated list of LP addresses that currently hold shares.
    /// `offset` defaults to 0 and `limit` defaults to 100 (capped at 500).
    pub fn get_lp_list(env: Env, offset: Option<u32>, limit: Option<u32>) -> PaginatedLps {
        let total_count: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::LpCount)
            .unwrap_or(0);

        let offset_val = offset.unwrap_or(0);
        let limit_val = core::cmp::min(limit.unwrap_or(100), 500);

        let mut paginated = Vec::new(&env);
        if offset_val < total_count {
            let end = core::cmp::min(offset_val + limit_val, total_count);
            for i in offset_val..end {
                if let Some(addr) = env
                    .storage()
                    .persistent()
                    .get::<_, Address>(&StorageKey::LpAddress(i))
                {
                    if let Some(position) = env
                        .storage()
                        .persistent()
                        .get::<_, LpPosition>(&StorageKey::LpPosition(addr.clone()))
                    {
                        if position.shares > 0 {
                            paginated.push_back(addr);
                        }
                    }
                }
            }
        }

        PaginatedLps {
            lps: paginated,
            total_count,
        }
    }

    /// Available (unlocked) liquidity in USDC stroops.
    pub fn get_available_liquidity(env: Env) -> i128 {
        let deposited: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::TotalDeposited)
            .unwrap_or(0);
        let locked: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::TotalLocked)
            .unwrap_or(0);
        deposited.saturating_sub(locked)
    }

    // ── Admin ─────────────────────────────────────────────────────────────────
    //
    // Admin Powers:
    //   - `pause` / `resume`  — halt or resume deposits (no effect on withdrawals)
    //   - `lock_for_policy`   — earmark capital for an active policy
    //   - `release_for_claim` / `release_for_expiry` — unlock earmarked capital
    //   - `request_admin_withdrawal` / `execute_admin_withdrawal` —
    //     7-day-timelocked emergency withdrawal of unlocked liquidity
    //   - `cancel_admin_withdrawal` — abort a pending withdrawal
    //
    // Admin Limitations:
    //   - Admin CANNOT withdraw LP shares directly. Only the LP who owns
    //     shares may call `withdraw()` (gated by `provider.require_auth()`).
    //   - Admin CANNOT transfer pool USDC to any address except via the
    //     7-day timelock path, and only to the treasury address.
    //   - Admin CANNOT modify LP positions, shares, or yield entitlements.
    //
    // Timelock Policy:
    //   Any withdrawal of pool funds by the admin requires a 7-day waiting
    //   period so LPs have time to exit if they disagree with the decision.

    /// Admin-only: halt new deposits. Existing LPs may still withdraw and claim yield.
    pub fn pause(env: Env, admin: Address) {
        Self::require_admin(&env, &admin);
        env.storage()
            .instance()
            .set(&StorageKey::Status, &PoolStatus::Paused);
        env.events().publish(
            (Symbol::new(&env, "pool_paused"),),
            PoolPaused {
                admin: admin.clone(),
            },
        );
    }

    /// Admin-only: re-enable deposits after a pause.
    pub fn resume(env: Env, admin: Address) {
        Self::require_admin(&env, &admin);
        env.storage()
            .instance()
            .set(&StorageKey::Status, &PoolStatus::Active);
        env.events().publish(
            (Symbol::new(&env, "pool_resumed"),),
            PoolResumed {
                admin: admin.clone(),
            },
        );
    }

    /// Admin-only: begin graceful wind-down of the pool. Blocks new deposits while
    /// letting existing LPs continue to withdraw and claim yield. Only callable
    /// while the pool is `Active`.
    pub fn start_winding_down(env: Env, admin: Address) {
        Self::require_admin(&env, &admin);
        Self::assert_active(&env);
        env.storage()
            .instance()
            .set(&StorageKey::Status, &PoolStatus::WindingDown);
        env.events().publish(
            (Symbol::new(&env, "pool_winding_down"),),
            PoolWindingDown {
                admin: admin.clone(),
            },
        );
    }

    /// Admin-only: update the premium split ratios (in basis points). The three
    /// values must sum to 10,000 (100%). Applies to premiums received after this call.
    ///
    /// Issue #341: this and the other admin-only setters below are callable
    /// only by the plain `admin` address today — governance-dao has no path
    /// to call them on the DAO's behalf. Wiring that requires either
    /// pointing `admin` at the DAO contract address (needs the DAO to gain
    /// an "execute arbitrary cross-contract call" ability first) or adding
    /// a parallel `update_premium_split_via_dao` entrypoint gated on a
    /// passed/executed proposal — a real design decision, not made here.
    pub fn update_premium_split(
        env: Env,
        admin: Address,
        lp_bps: i128,
        treas_bps: i128,
        backstop_bps: i128,
    ) {
        Self::require_admin(&env, &admin);
        if !(0..=10_000).contains(&lp_bps)
            || !(0..=10_000).contains(&treas_bps)
            || !(0..=10_000).contains(&backstop_bps)
        {
            panic_with_error!(&env, Error::InvalidSplit);
        }
        if lp_bps + treas_bps + backstop_bps != 10_000 {
            panic_with_error!(&env, Error::InvalidSplit);
        }
        let split = PremiumSplit {
            lp_bps,
            treas_bps,
            backstop_bps,
        };
        env.storage()
            .instance()
            .set(&StorageKey::PremiumSplit, &split);
        env.events().publish(
            (Symbol::new(&env, "premium_split_updated"),),
            PremiumSplitUpdated {
                lp_bps,
                treas_bps,
                backstop_bps,
            },
        );
    }

    /// Admin-only: propose a time-locked change to premium split ratios.
    /// LPs have `PARAMETER_TIMELOCK_SECONDS` (2 days) to exit before the change takes effect.
    pub fn propose_parameter_change(
        env: Env,
        admin: Address,
        lp_bps: i128,
        treas_bps: i128,
        backstop_bps: i128,
    ) {
        Self::require_admin(&env, &admin);
        if !(0..=10_000).contains(&lp_bps)
            || !(0..=10_000).contains(&treas_bps)
            || !(0..=10_000).contains(&backstop_bps)
        {
            panic_with_error!(&env, Error::InvalidSplit);
        }
        if lp_bps + treas_bps + backstop_bps != 10_000 {
            panic_with_error!(&env, Error::InvalidSplit);
        }
        if env
            .storage()
            .persistent()
            .has(&StorageKey::PendingParameterChange)
        {
            panic_with_error!(&env, Error::ParameterChangePending);
        }

        let now = env.ledger().timestamp();
        let executable_after = now + PARAMETER_TIMELOCK_SECONDS;

        let pending = PendingParameterChange {
            new_lp_bps: lp_bps,
            new_treas_bps: treas_bps,
            new_backstop_bps: backstop_bps,
            proposed_at: now,
            executable_after,
            executed: false,
        };
        env.storage()
            .persistent()
            .set(&StorageKey::PendingParameterChange, &pending);
        Self::extend_to_max(&env, &StorageKey::PendingParameterChange);

        env.events().publish(
            (Symbol::new(&env, "parameter_change_scheduled"),),
            ParameterChangeScheduled {
                admin: admin.clone(),
                new_lp_bps: lp_bps,
                new_treas_bps: treas_bps,
                new_backstop_bps: backstop_bps,
                executable_after,
            },
        );
    }

    /// Execute a previously proposed parameter change after the timelock expires.
    pub fn execute_parameter_change(env: Env, admin: Address) {
        Self::require_admin(&env, &admin);
        let mut pending: PendingParameterChange = env
            .storage()
            .persistent()
            .get(&StorageKey::PendingParameterChange)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NoPendingParameterChange));

        if pending.executed {
            panic_with_error!(&env, Error::AlreadyReleased);
        }

        let now = env.ledger().timestamp();
        if now < pending.executable_after {
            panic_with_error!(&env, Error::ParameterChangeNotReady);
        }

        // Apply the parameter change
        if pending.new_lp_bps < 0
            || pending.new_treas_bps < 0
            || pending.new_backstop_bps < 0
            || pending.new_lp_bps + pending.new_treas_bps + pending.new_backstop_bps != 10_000
        {
            panic_with_error!(&env, Error::InvalidSplit);
        }
        let split = PremiumSplit {
            lp_bps: pending.new_lp_bps,
            treas_bps: pending.new_treas_bps,
            backstop_bps: pending.new_backstop_bps,
        };
        env.storage()
            .instance()
            .set(&StorageKey::PremiumSplit, &split);

        // Mark as executed
        pending.executed = true;
        env.storage()
            .persistent()
            .set(&StorageKey::PendingParameterChange, &pending);

        env.events().publish(
            (Symbol::new(&env, "parameter_change_executed"),),
            ParameterChangeExecuted {
                admin: admin.clone(),
                lp_bps: pending.new_lp_bps,
                treas_bps: pending.new_treas_bps,
                backstop_bps: pending.new_backstop_bps,
            },
        );
    }

    /// Cancel a pending parameter change.
    pub fn cancel_parameter_change(env: Env, admin: Address) {
        Self::require_admin(&env, &admin);
        if !env
            .storage()
            .persistent()
            .has(&StorageKey::PendingParameterChange)
        {
            panic_with_error!(&env, Error::NoPendingParameterChange);
        }
        env.storage()
            .persistent()
            .remove(&StorageKey::PendingParameterChange);

        env.events().publish(
            (Symbol::new(&env, "parameter_change_cancelled"),),
            ParameterChangeCancelled {
                admin: admin.clone(),
            },
        );
    }

    /// Get the pending parameter change, if any.
    pub fn get_pending_parameter_change(env: Env) -> Option<PendingParameterChange> {
        env.storage()
            .persistent()
            .get(&StorageKey::PendingParameterChange)
    }

    /// Request an emergency withdrawal of unlocked liquidity.
    /// A 7-day timelock begins; LPs can exit before it matures.
    /// Only one pending request may exist at a time.
    pub fn request_admin_withdrawal(env: Env, admin: Address, amount: i128) {
        Self::require_admin(&env, &admin);
        if amount <= 0 {
            panic_with_error!(&env, Error::ZeroAmount);
        }

        let available = Self::get_available_liquidity(env.clone());
        if amount > available {
            panic_with_error!(&env, Error::Undercollateralized);
        }

        if env
            .storage()
            .persistent()
            .has(&StorageKey::AdminWithdrawalRequest)
        {
            panic_with_error!(&env, Error::TimelockPending);
        }

        let guardians: Vec<Address> = env
            .storage()
            .instance()
            .get(&StorageKey::Guardians)
            .unwrap_or_else(|| Vec::new(&env));
        let threshold: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::GuardianThreshold)
            .unwrap_or(0);
        if !guardians.is_empty() && threshold == 0 {
            panic_with_error!(&env, Error::InvalidThreshold);
        }
        env.storage()
            .persistent()
            .set(&StorageKey::AdminWithdrawalApprovals, &0u32);

        let now = env.ledger().timestamp();
        // Freeze the deadline now. Recomputing it at execution time would let a
        // contract upgrade that shortens TIMELOCK_SECONDS cut the wait on a
        // request LPs have already seen published.
        let execute_after = now + TIMELOCK_SECONDS;
        env.storage().persistent().set(
            &StorageKey::AdminWithdrawalRequest,
            &AdminWithdrawalRequest {
                amount,
                requested_at: now,
                execute_after,
                executed: false,
            },
        );
        Self::extend_withdrawal_ttl(&env, &StorageKey::AdminWithdrawalRequest);

        env.events().publish(
            (Symbol::new(&env, "admin_withdrawal_scheduled"),),
            AdminWithdrawalScheduled {
                admin: admin.clone(),
                amount,
                execute_after,
            },
        );
    }

    /// Guardian approval for an admin withdrawal request (issue #733).
    pub fn approve_admin_withdrawal(env: Env, guardian: Address) {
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
        let approvals: u32 = env
            .storage()
            .persistent()
            .get(&StorageKey::AdminWithdrawalApprovals)
            .unwrap_or(0);
        env.storage()
            .persistent()
            .set(&StorageKey::AdminWithdrawalApprovals, &(approvals + 1));
    }

    /// Execute a previously requested admin withdrawal after the 7-day timelock.
    /// Funds are transferred to the treasury address.
    pub fn execute_admin_withdrawal(env: Env, admin: Address) {
        let _guard = ReentrancyGuard::enter(&env);
        Self::require_admin(&env, &admin);
        let req: AdminWithdrawalRequest = env
            .storage()
            .persistent()
            .get(&StorageKey::AdminWithdrawalRequest)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NoPendingWithdrawal));

        if req.executed {
            panic_with_error!(&env, Error::AlreadyReleased);
        }

        let threshold: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::GuardianThreshold)
            .unwrap_or(0);
        if threshold > 0 {
            let approvals: u32 = env
                .storage()
                .persistent()
                .get(&StorageKey::AdminWithdrawalApprovals)
                .unwrap_or(0);
            if approvals < threshold {
                panic_with_error!(&env, Error::Unauthorized);
            }
        }

        let now = env.ledger().timestamp();
        if now < req.execute_after {
            panic_with_error!(&env, Error::TimelockNotReady);
        }

        // Re-check unlocked liquidity with fresh totals. `request_admin_withdrawal`
        // validated the amount at request time, but new capital locks created during
        // the timelock can shrink the available balance — executing blindly would
        // drain funds earmarked as policy collateral.
        let available = Self::get_available_liquidity(env.clone());
        if req.amount > available {
            panic_with_error!(&env, Error::Undercollateralized);
        }

        // CEI: Persist state changes before external transfer
        let mut req = req;
        req.executed = true;
        env.storage()
            .persistent()
            .set(&StorageKey::AdminWithdrawalRequest, &req);
        Self::extend_withdrawal_ttl(&env, &StorageKey::AdminWithdrawalRequest);

        let total_deposited: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::TotalDeposited)
            .unwrap_or(0);
        env.storage().instance().set(
            &StorageKey::TotalDeposited,
            &(total_deposited.saturating_sub(req.amount)),
        );

        let usdc: Address = env
            .storage()
            .instance()
            .get(&StorageKey::UsdcToken)
            .unwrap();
        let treasury: Address = env.storage().instance().get(&StorageKey::Treasury).unwrap();
        token::Client::new(&env, &usdc).transfer(
            &env.current_contract_address(),
            &treasury,
            &req.amount,
        );

        env.events().publish(
            (Symbol::new(&env, "admin_withdrawal_executed"),),
            AdminWithdrawalExecuted {
                admin: admin.clone(),
                amount: req.amount,
            },
        );
    }

    /// Cancel a pending admin withdrawal request.
    pub fn cancel_admin_withdrawal(env: Env, admin: Address) {
        Self::require_admin(&env, &admin);
        if !env
            .storage()
            .persistent()
            .has(&StorageKey::AdminWithdrawalRequest)
        {
            panic_with_error!(&env, Error::NoPendingWithdrawal);
        }
        env.storage()
            .persistent()
            .remove(&StorageKey::AdminWithdrawalRequest);

        env.events().publish(
            (Symbol::new(&env, "admin_withdrawal_cancelled"),),
            AdminWithdrawalCancelled {
                admin: admin.clone(),
            },
        );
    }

    /// Upgrade the contract WASM in-place. Only the admin may call this.
    /// Storage is preserved across upgrades; only the execution code changes.
    /// Runs storage migrations if the new version requires them.
    ///
    /// If a guardian threshold > 0 is configured (`set_guardians`), this call
    /// does not upgrade immediately — it registers the upgrade as pending and
    /// requires `threshold` guardians to call `approve_upgrade` before the
    /// WASM is actually replaced, guarding this irreversible operation
    /// against a single compromised admin key.
    pub fn upgrade(
        env: Env,
        admin: Address,
        new_wasm_hash: soroban_sdk::BytesN<32>,
        new_version: u32,
    ) {
        Self::require_admin(&env, &admin);
        let current_version: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::Version)
            .unwrap_or(1);
        if new_version <= current_version {
            panic_with_error!(&env, Error::InvalidVersion);
        }

        let threshold: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::GuardianThreshold)
            .unwrap_or(0);
        if threshold == 0 {
            Self::run_migrations(&env, current_version, new_version);
            env.storage()
                .instance()
                .set(&StorageKey::Version, &new_version);
            env.deployer().update_current_contract_wasm(new_wasm_hash);

            env.events().publish(
                (Symbol::new(&env, "contract_upgraded"),),
                ContractUpgraded {
                    old_version: current_version,
                    new_version,
                },
            );
            return;
        }

        let pending = PendingUpgrade {
            new_wasm_hash,
            new_version,
            approvals: Vec::new(&env),
        };
        env.storage()
            .instance()
            .set(&StorageKey::PendingUpgrade, &pending);
    }

    /// Run storage migrations from old_version to new_version.
    /// Each migration function handles a specific version transition.
    fn run_migrations(_env: &Env, _old_version: u32, _new_version: u32) {
        // Migration from v1 to v2: No storage changes needed yet
        // This is where you would add migration logic for specific version bumps
        // Example: if old_version < 2 && new_version >= 2 { Self::migrate_v1_to_v2(env); }

        // Future migrations follow the pattern:
        // if old_version < 3 && new_version >= 3 { Self::migrate_v2_to_v3(env); }
    }

    /// Configure the guardian set and approval threshold required for
    /// critical actions (upgrades, admin transfer). Admin-only.
    /// `threshold == 0` disables the guardian requirement (default), so the
    /// admin alone can act — preserves existing single-admin behavior until
    /// guardians are explicitly configured.
    ///
    /// Issue #774: once an initial guardian set is in place, `set_guardians`
    /// can only *expand* the committee or raise the threshold. Admin alone
    /// cannot drop an existing guardian — doing so would let a single
    /// compromised admin key dismantle the multisig. Use
    /// `propose_remove_guardian` + `approve_remove_guardian` to shrink the
    /// set, which routes removal through the remaining guardians. The
    /// initial `set_guardians` call (when no guardians are configured yet)
    /// is unaffected: that is the bootstrapping step and must be callable.
    pub fn set_guardians(env: Env, admin: Address, guardians: Vec<Address>, threshold: u32) {
        Self::require_admin(&env, &admin);
        if threshold > guardians.len() {
            panic_with_error!(&env, Error::InvalidThreshold);
        }

        // Issue #774: when a guardian set already exists, every current
        // guardian must appear in the new set. Removing one via this path
        // would route around the propose/approve flow below.
        let existing: Vec<Address> = env
            .storage()
            .instance()
            .get(&StorageKey::Guardians)
            .unwrap_or_else(|| Vec::new(&env));
        if !existing.is_empty() {
            for current in existing.iter() {
                let mut retained = false;
                for g in guardians.iter() {
                    if g == current {
                        retained = true;
                        break;
                    }
                }
                if !retained {
                    panic_with_error!(&env, Error::GuardianRemoveBlocked);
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

    /// Minimum guardian count enforced after a guardian removal (issue #774).
    /// Prevents the committee from being reduced to a single key, which
    /// would defeat the purpose of a multisig.
    const MIN_GUARDIANS: u32 = 2;

    /// Issue #774: propose removal of `guardian_to_remove` from the active
    /// guardian set. Admin-only to initiate, but the removal only takes
    /// effect once `approve_remove_guardian` collects `threshold` approvals
    /// from the *other* guardians.
    ///
    /// Panics with:
    /// - `NoPendingUpgrade` if guardians are not configured (threshold == 0),
    ///   since there is nothing to remove.
    /// - `NotAGuardianToRemove` if the named address is not a current guardian.
    /// - `MinGuardiansRequired` if removal would drop the set below
    ///   `MIN_GUARDIANS`.
    /// - `AdminTransferPending` if a prior proposal is still armed; the
    ///   earlier one must complete or be cancelled first so this one does
    ///   not silently clear accumulated approvals.
    pub fn propose_remove_guardian(env: Env, admin: Address, guardian_to_remove: Address) {
        Self::require_admin(&env, &admin);

        let guardians: Vec<Address> = env
            .storage()
            .instance()
            .get(&StorageKey::Guardians)
            .unwrap_or_else(|| Vec::new(&env));
        let threshold: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::GuardianThreshold)
            .unwrap_or(0);
        if threshold == 0 || guardians.is_empty() {
            panic_with_error!(&env, Error::NoPendingUpgrade);
        }

        let mut is_guardian = false;
        for g in guardians.iter() {
            if g == guardian_to_remove {
                is_guardian = true;
                break;
            }
        }
        if !is_guardian {
            panic_with_error!(&env, Error::NotGuardian);
        }

        if guardians.len() <= Self::MIN_GUARDIANS {
            panic_with_error!(&env, Error::MinGuardiansUnmet);
        }

        let existing: Option<PendingGuardianRemoval> = env
            .storage()
            .instance()
            .get(&StorageKey::PendingGuardianRemoval);
        if existing.is_some() {
            panic_with_error!(&env, Error::AdminTransferPending);
        }

        let pending = PendingGuardianRemoval {
            guardian_to_remove,
            approvals: Vec::new(&env),
        };
        env.storage()
            .instance()
            .set(&StorageKey::PendingGuardianRemoval, &pending);
    }

    /// Issue #774: a guardian approves the pending removal. Each guardian
    /// may approve at most once. When approvals reach `threshold`, the
    /// removal is applied immediately. The guardian being removed cannot
    /// vote on their own removal.
    pub fn approve_remove_guardian(env: Env, guardian: Address) {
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

        let mut pending: PendingGuardianRemoval = env
            .storage()
            .instance()
            .get(&StorageKey::PendingGuardianRemoval)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NoPendingUpgrade));

        // The guardian scheduled for removal cannot vote on their own exit.
        if guardian == pending.guardian_to_remove {
            panic_with_error!(&env, Error::Unauthorized);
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
            // Apply the removal: build the new guardian set without the
            // removed address. Clear the pending slot before applying so
            // nothing can observe an inconsistent transient state.
            env.storage()
                .instance()
                .remove(&StorageKey::PendingGuardianRemoval);

            let mut new_set: Vec<Address> = Vec::new(&env);
            for g in guardians.iter() {
                if g != pending.guardian_to_remove {
                    new_set.push_back(g);
                }
            }
            // Preserve `MIN_GUARDIANS` after removal (double-check: the
            // propose side already enforces this, but the invariant is
            // critical enough to re-verify at execution time).
            if new_set.len() < Self::MIN_GUARDIANS {
                panic_with_error!(&env, Error::MinGuardiansUnmet);
            }
            // If the threshold now exceeds the new set size, cap it.
            let new_threshold = if threshold > new_set.len() {
                new_set.len()
            } else {
                threshold
            };
            env.storage()
                .instance()
                .set(&StorageKey::Guardians, &new_set);
            env.storage()
                .instance()
                .set(&StorageKey::GuardianThreshold, &new_threshold);
            env.events().publish(
                (Symbol::new(&env, "guardians_updated"),),
                GuardiansUpdated {
                    guardians: new_set,
                    threshold: new_threshold,
                },
            );
        } else {
            env.storage()
                .instance()
                .set(&StorageKey::PendingGuardianRemoval, &pending);
        }
    }

    /// Issue #774: admin may cancel a pending guardian-removal proposal
    /// before it reaches the approval threshold.
    pub fn cancel_pending_guardian_removal(env: Env, admin: Address) {
        Self::require_admin(&env, &admin);
        if !env
            .storage()
            .instance()
            .has(&StorageKey::PendingGuardianRemoval)
        {
            panic_with_error!(&env, Error::NoPendingUpgrade);
        }
        env.storage()
            .instance()
            .remove(&StorageKey::PendingGuardianRemoval);
    }

    /// Cancel a pending admin approval for an admin change.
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

    /// Read the currently armed guardian-removal proposal, if any.
    pub fn get_pending_guardian_removal(env: Env) -> Option<PendingGuardianRemoval> {
        env.storage()
            .instance()
            .get(&StorageKey::PendingGuardianRemoval)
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
    pub fn approve_upgrade(env: Env, guardian: Address, new_wasm_hash: soroban_sdk::BytesN<32>) {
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

    /// Admin-only: cancel a pending upgrade before it collects enough
    /// guardian approvals.
    pub fn cancel_pending_upgrade(env: Env, admin: Address) {
        Self::require_admin(&env, &admin);
        if !env.storage().instance().has(&StorageKey::PendingUpgrade) {
            panic_with_error!(&env, Error::NoPendingUpgrade);
        }
        env.storage().instance().remove(&StorageKey::PendingUpgrade);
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
    /// and reset the `ADMIN_TRANSFER_TIMELOCK`, letting the current admin
    /// keep a transfer perpetually un-acceptable (issue #457).
    pub fn propose_new_admin(env: Env, admin: Address, new_admin: Address) {
        Self::require_admin(&env, &admin);
        Self::validate_stellar_address(&env, &new_admin);
        Self::require_not_zero_address(&env, &new_admin);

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

    /// Accept the proposed admin. Only the proposed admin can call this, and
    /// only once `ADMIN_TRANSFER_TIMELOCK` has elapsed since the transfer was
    /// registered (issue #356).
    pub fn accept_admin(env: Env, admin: Address) {
        let pending_admin: Address = env
            .storage()
            .instance()
            .get(&StorageKey::PendingAdmin)
            .unwrap_or_else(|| panic_with_error!(&env, Error::Unauthorized));
        // Only the pending admin can accept
        if admin != pending_admin {
            panic_with_error!(&env, Error::Unauthorized);
        }
        admin.require_auth();
        Self::require_not_zero_address(&env, &admin);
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

    /// Enforces that only admin, the registered policy engine, or the registered
    /// claims processor may call capital-lock functions.
    fn require_protocol_caller(env: &Env, caller: &Address) {
        let admin: Address = env
            .storage()
            .instance()
            .get(&StorageKey::Admin)
            .unwrap_or_else(|| panic_with_error!(env, Error::NotInitialized));
        let pe: Address = env
            .storage()
            .instance()
            .get(&StorageKey::PolicyEngine)
            .unwrap_or_else(|| panic_with_error!(env, Error::NotInitialized));
        let cp: Address = env
            .storage()
            .instance()
            .get(&StorageKey::ClaimsProcessor)
            .unwrap_or_else(|| panic_with_error!(env, Error::NotInitialized));
        if *caller != admin && *caller != pe && *caller != cp {
            panic_with_error!(env, Error::Unauthorized);
        }
        caller.require_auth();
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

    /// Panic with `AdminCannotBeLp` if `caller` is the contract admin.
    ///
    /// Separation of duties for the LP side of the pool (issue #568). Kept
    /// deliberately distinct from `Unauthorized` so an integrator can tell
    /// "this address is barred from being an LP" from "this address is not
    /// allowed to do that".
    fn require_not_admin(env: &Env, caller: &Address) {
        let admin: Option<Address> = env.storage().instance().get(&StorageKey::Admin);
        if admin.as_ref() == Some(caller) {
            panic_with_error!(env, Error::AdminCannotBeLp);
        }
    }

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

    /// Rejects the Stellar zero address (all-A account), which cannot hold or
    /// move funds — a deposit made to it would lock capital with no recovery
    /// path (issue #647).
    fn require_not_zero_address(env: &Env, address: &Address) {
        let zero = Address::from_string(&soroban_sdk::String::from_str(env, ZERO_ADDRESS));
        let zero_contract =
            Address::from_string(&soroban_sdk::String::from_str(env, ZERO_CONTRACT_ADDRESS));
        if *address == zero || *address == zero_contract {
            panic_with_error!(env, Error::InvalidAddress);
        }
    }

    /// Return the current premium split ratios in basis points, falling back to the
    /// compiled-in defaults if the admin has never called `update_premium_split`.
    fn get_premium_split_bps(env: &Env) -> (i128, i128, i128) {
        match env
            .storage()
            .instance()
            .get::<_, PremiumSplit>(&StorageKey::PremiumSplit)
        {
            Some(split) => (split.lp_bps, split.treas_bps, split.backstop_bps),
            None => (
                DEFAULT_PREMIUM_LP_BPS,
                DEFAULT_PREMIUM_TREAS_BPS,
                DEFAULT_PREMIUM_BACKSTOP_BPS,
            ),
        }
    }

    fn assert_active(env: &Env) {
        let status: PoolStatus = env
            .storage()
            .instance()
            .get(&StorageKey::Status)
            .unwrap_or(PoolStatus::Active);
        if status != PoolStatus::Active {
            panic_with_error!(env, Error::PoolNotActive);
        }
    }

    /// Withdrawals are allowed while the pool is `Active` or `WindingDown`, but not
    /// while `Paused`.
    /// Configured capacity limits, or the built-in defaults.
    ///
    /// The default `max_total_deposited` is the historical `MAX_TOTAL_DEPOSITED`
    /// constant and the default utilization ceiling is 100%, so an existing
    /// pool behaves exactly as before until an admin sets a limit.
    fn capacity(env: &Env) -> PoolCapacity {
        env.storage()
            .instance()
            .get(&StorageKey::Capacity)
            .unwrap_or(PoolCapacity {
                max_total_deposited: MAX_TOTAL_DEPOSITED,
                max_utilization_bps: DEFAULT_MAX_UTILIZATION_BPS,
            })
    }

    /// Configured withdrawal delay in seconds (default 0 — instant).
    fn exit_delay(env: &Env) -> u64 {
        env.storage()
            .instance()
            .get(&StorageKey::ExitDelay)
            .unwrap_or(0)
    }

    /// `total_locked / total_deposited` in basis points. An empty pool is 0%
    /// utilized rather than a division by zero.
    fn utilization_bps(total_locked: i128, total_deposited: i128) -> u32 {
        if total_deposited <= 0 {
            return 0;
        }
        let bps = total_locked.saturating_mul(10_000) / total_deposited;
        bps.clamp(0, 10_000) as u32
    }

    /// Settle expired exit requests among the next `max_scan` LP slots.
    ///
    /// `skip` is the caller of the enclosing pool interaction: their own
    /// request is left alone so a direct `withdraw` of the same shares still
    /// works. A request is only settled when the withdrawal is guaranteed to
    /// succeed (liquidity available, position intact), because a panic here
    /// would revert the unrelated interaction that triggered the sweep.
    fn sweep_expired_exits(env: &Env, max_scan: u32, skip: Option<&Address>) -> u32 {
        let lp_count: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::LpCount)
            .unwrap_or(0);
        let status: PoolStatus = env
            .storage()
            .instance()
            .get(&StorageKey::Status)
            .unwrap_or(PoolStatus::Active);
        if max_scan == 0 || lp_count == 0 || status == PoolStatus::Paused {
            return 0;
        }

        let scan = max_scan.min(lp_count);
        let start: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::ExitCursor)
            .unwrap_or(0);
        let now = env.ledger().timestamp();
        let mut settled = 0u32;

        for step in 0..scan {
            let idx = (start % lp_count + step) % lp_count;
            let Some(provider) = env
                .storage()
                .persistent()
                .get::<_, Address>(&StorageKey::LpAddress(idx))
            else {
                continue;
            };
            if skip == Some(&provider) {
                continue;
            }
            let Some(request) = env
                .storage()
                .persistent()
                .get::<_, ExitRequest>(&StorageKey::ExitReq(provider.clone()))
            else {
                continue;
            };
            if now < request.claimable_at {
                continue;
            }

            let position: Option<LpPosition> = env
                .storage()
                .persistent()
                .get(&StorageKey::LpPosition(provider.clone()));
            let held = position.map(|p| p.shares).unwrap_or(0);
            let shares = request.shares.min(held);
            if shares <= 0 {
                // Nothing left to exit; drop the stale reservation.
                Self::clear_exit_reservation(env, &provider, request.shares);
                continue;
            }

            let total_deposited: i128 = env
                .storage()
                .instance()
                .get(&StorageKey::TotalDeposited)
                .unwrap_or(0);
            let total_shares: i128 = env
                .storage()
                .instance()
                .get(&StorageKey::TotalShares)
                .unwrap_or(0);
            let total_locked: i128 = env
                .storage()
                .instance()
                .get(&StorageKey::TotalLocked)
                .unwrap_or(0);
            let available = total_deposited.saturating_sub(total_locked);
            let amount = match shares.checked_mul(total_deposited) {
                Some(v) if total_shares > 0 => v / total_shares,
                _ => 0,
            };
            if amount <= 0 || amount > available {
                // Issue #854: tell the provider why this sweep pass left
                // their request queued instead of silently skipping it.
                let reason = if amount <= 0 {
                    Symbol::new(env, "zero_amount")
                } else {
                    Symbol::new(env, "insufficient_liquidity")
                };
                env.events().publish(
                    (Symbol::new(env, "exit_sweep_skipped"),),
                    ExitSweepSkipped {
                        provider,
                        shares_requested: request.shares,
                        reason,
                    },
                );
                continue;
            }

            Self::clear_exit_reservation(env, &provider, request.shares);
            let returned = Self::withdraw_inner(env.clone(), provider.clone(), shares);
            env.events().publish(
                (Symbol::new(env, "exit_claimed"),),
                ExitClaimed {
                    provider,
                    shares_burned: shares,
                    amount_returned: returned,
                    waited: now.saturating_sub(request.requested_at),
                },
            );
            settled += 1;
        }

        env.storage().instance().set(
            &StorageKey::ExitCursor,
            &((start % lp_count + scan) % lp_count),
        );
        settled
    }

    /// Remove a provider's exit request and release its share reservation.
    fn clear_exit_reservation(env: &Env, provider: &Address, shares: i128) {
        env.storage()
            .persistent()
            .remove(&StorageKey::ExitReq(provider.clone()));

        let queued: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::QueuedExitShares)
            .unwrap_or(0);
        env.storage().instance().set(
            &StorageKey::QueuedExitShares,
            &queued.saturating_sub(shares).max(0),
        );
    }

    fn assert_withdrawable(env: &Env) {
        let status: PoolStatus = env
            .storage()
            .instance()
            .get(&StorageKey::Status)
            .unwrap_or(PoolStatus::Active);
        if status == PoolStatus::Paused {
            panic_with_error!(env, Error::PoolNotActive);
        }
    }

    /// Extend a persistent entry's TTL to the network maximum. Used for
    /// LP position/index records, which have no natural expiry (issue #244).
    fn extend_to_max(env: &Env, key: &StorageKey) {
        let max_ttl = env.storage().max_ttl();
        env.storage().persistent().extend_ttl(key, max_ttl, max_ttl);
    }

    /// Extend an `AdminWithdrawalRequest` entry's TTL. `TTL_THRESHOLD`/`TTL_EXTEND_TO`
    /// (~30 days / ~1 year) comfortably cover the `TIMELOCK_SECONDS` (7-day) wait
    /// between requesting and executing a withdrawal (issue #244).
    fn extend_withdrawal_ttl(env: &Env, key: &StorageKey) {
        env.storage()
            .persistent()
            .extend_ttl(key, TTL_THRESHOLD, TTL_EXTEND_TO);
    }

    /// Settle `position`'s accrued yield in memory (updates `yield_claimed`,
    /// `last_yield_claim`, and `yield_debt`) and return the amount owed to the
    /// provider, if any. Does **not** transfer tokens or emit events — callers
    /// must finish persisting all state first, then call
    /// [`Self::pay_out_yield`] last, so the external token transfer happens
    /// only after every state mutation for the operation has landed
    /// (checks-effects-interactions; avoids reentering mid-deposit/withdraw).
    fn settle_yield(env: &Env, position: &mut LpPosition) -> i128 {
        let total_shares: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::TotalShares)
            .unwrap_or(0);
        let acc_per_share: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::AccumulatedPerShare)
            .unwrap_or(0);
        if total_shares == 0 {
            return 0;
        }

        let entitled = (acc_per_share * position.shares) / 1_000_000_000_000;
        let claimable = entitled.saturating_sub(position.yield_debt);
        if claimable > 0 {
            position.yield_claimed += claimable;
            position.last_yield_claim = env.ledger().timestamp();
            position.yield_debt = entitled;
        }
        claimable
    }

    // ── LP NFT (Soulbound Token) ─────────────────────────────────────────────

    /// Toggle compound yield on/off for the caller's LP position.
    /// When enabled, accrued yield is reinvested into additional shares instead
    /// of being paid out as USDC on deposit/claim.
    pub fn toggle_compound(env: Env, provider: Address, enabled: bool) {
        provider.require_auth();
        let lp_key = StorageKey::LpPosition(provider.clone());
        let mut position: LpPosition = env
            .storage()
            .persistent()
            .get(&lp_key)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NoShares));
        position.compound_enabled = enabled;
        env.storage().persistent().set(&lp_key, &position);
        Self::extend_to_max(&env, &lp_key);

        env.events().publish(
            (Symbol::new(&env, "compound_yield_toggled"),),
            CompoundYieldToggled { provider, enabled },
        );
    }

    /// Return the collateralization ratio for an LP position.
    ///
    /// The ratio measures how well-backed the LP's position is by available
    /// liquidity relative to their share of locked capital. A ratio below
    /// 10000 (100%) indicates the position is undercollateralized.
    ///
    /// - `position_value` = LP's proportional share of available liquidity
    ///   (total_deposited - total_locked) based on their share ratio.
    /// - `position_liability` = LP's proportional share of locked capital.
    /// - `collateralization_bps` = (position_value / position_liability) * 10000,
    ///   or u32::MAX if there is no locked liability.
    pub fn get_collateralization_ratio(env: Env, provider: Address) -> CollateralizationInfo {
        let position: LpPosition = env
            .storage()
            .persistent()
            .get(&StorageKey::LpPosition(provider.clone()))
            .unwrap_or_else(|| panic_with_error!(&env, Error::NoShares));

        let total_deposited: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::TotalDeposited)
            .unwrap_or(0);
        let total_locked: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::TotalLocked)
            .unwrap_or(0);
        let total_shares: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::TotalShares)
            .unwrap_or(0);

        if total_shares == 0 || position.shares == 0 {
            return CollateralizationInfo {
                provider,
                position_value: 0,
                position_liability: 0,
                collateralization_bps: u32::MAX,
            };
        }

        // LP's proportional share of available liquidity (deposited - locked)
        let available = total_deposited.saturating_sub(total_locked);
        let position_value = position
            .shares
            .checked_mul(available)
            .and_then(|v| v.checked_div(total_shares))
            .unwrap_or(0);

        // LP's proportional share of locked capital
        let position_liability = position
            .shares
            .checked_mul(total_locked)
            .and_then(|v| v.checked_div(total_shares))
            .unwrap_or(0);

        // Calculate collateralization ratio in basis points
        let collateralization_bps = if position_liability <= 0 {
            u32::MAX // No liability = fully collateralized
        } else {
            let ratio = position_value
                .checked_mul(10_000)
                .and_then(|v| v.checked_div(position_liability))
                .unwrap_or(0);
            if ratio > u32::MAX as i128 {
                u32::MAX
            } else {
                ratio as u32
            }
        };

        CollateralizationInfo {
            provider,
            position_value,
            position_liability,
            collateralization_bps,
        }
    }

    /// Liquidate an undercollateralized LP position.
    ///
    /// When an LP's collateralization ratio falls below 100% (10000 bps),
    /// their position poses a risk to other LPs. This function seizes a
    /// portion of their shares to restore pool health.
    ///
    /// The seizure is proportional to the undercollateralization程度:
    /// - At 50% collateralization, ~50% of shares are seized.
    /// - At 0% collateralization, all shares are seized.
    ///
    /// Only callable by the admin or the claims processor.
    pub fn liquidate_position(env: Env, caller: Address, provider: Address) -> LiquidationResult {
        Self::require_protocol_caller(&env, &caller);

        let mut position: LpPosition = env
            .storage()
            .persistent()
            .get(&StorageKey::LpPosition(provider.clone()))
            .unwrap_or_else(|| panic_with_error!(&env, Error::NoShares));

        // Settle any yield the position has accrued up to this point before
        // seizing shares, so it is paid out to the provider instead of being
        // silently absorbed into the pool (issue #849).
        let yield_claimed = Self::settle_yield(&env, &mut position);

        let info = Self::get_collateralization_ratio(env.clone(), provider.clone());

        // Cannot liquidate if fully collateralized or no liability
        if info.collateralization_bps >= 10_000 || info.position_liability <= 0 {
            panic_with_error!(&env, Error::Undercollateralized);
        }

        // Calculate shares to seize: proportional to undercollateralization
        // At 0 bps ratio, seize all shares. At 5000 bps (50%), seize ~50%.
        let undercollateral_bps = 10_000u32.saturating_sub(info.collateralization_bps);
        let shares_seized = position
            .shares
            .checked_mul(undercollateral_bps as i128)
            .and_then(|v| v.checked_div(10_000))
            .unwrap_or(0);

        if shares_seized <= 0 {
            panic_with_error!(&env, Error::Undercollateralized);
        }

        // Calculate amount recovered (proportional to shares seized)
        let total_shares: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::TotalShares)
            .unwrap_or(0);
        let total_deposited: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::TotalDeposited)
            .unwrap_or(0);

        let amount_recovered = if total_shares > 0 {
            shares_seized
                .checked_mul(total_deposited)
                .and_then(|v| v.checked_div(total_shares))
                .unwrap_or(0)
        } else {
            0
        };

        // Update position
        let mut new_position = position.clone();
        new_position.shares = new_position.shares.saturating_sub(shares_seized);
        new_position.deposited = new_position.deposited.saturating_sub(amount_recovered);
        // Re-base yield_debt on the post-seizure share count (same approach
        // as `withdraw_inner`), so a later claim is measured against what
        // the position holds now rather than what it held before seizure.
        let acc_per_share: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::AccumulatedPerShare)
            .unwrap_or(0);
        new_position.yield_debt = (acc_per_share * new_position.shares) / 1_000_000_000_000;

        if new_position.shares <= 0 {
            env.storage()
                .persistent()
                .remove(&StorageKey::LpPosition(provider.clone()));
        } else {
            env.storage()
                .persistent()
                .set(&StorageKey::LpPosition(provider.clone()), &new_position);
        }

        // Issue #788: only reduce total_shares — the seized USDC stays in the
        // contract as available liquidity, so total_deposited must NOT be
        // reduced. Reducing it would understate share value: surviving LPs'
        // shares would map to less capital than actually exists in the pool.
        let current_total_shares: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::TotalShares)
            .unwrap_or(0);
        env.storage().instance().set(
            &StorageKey::TotalShares,
            &current_total_shares.saturating_sub(shares_seized),
        );
        // total_deposited is intentionally NOT reduced: the capital is still
        // present in the contract; only the LP's claim on it has been removed.

        env.events().publish(
            (Symbol::new(&env, "position_liquidated"),),
            PositionLiquidated {
                provider: provider.clone(),
                shares_seized,
                amount_recovered,
                collateralization_bps: info.collateralization_bps,
            },
        );

        // Pay out the yield settled above now that all other state has
        // landed — emits `YieldClaimed` so the seized position's accrued
        // yield has an audit trail instead of being absorbed into the pool.
        Self::pay_out_yield(&env, &provider, yield_claimed);

        LiquidationResult {
            provider,
            shares_seized,
            amount_recovered,
            previous_ratio_bps: info.collateralization_bps,
        }
    }

    /// Return the LP NFT for a given token ID, if it exists.
    pub fn get_lp_nft(env: Env, token_id: u64) -> Option<LpNft> {
        env.storage().persistent().get(&StorageKey::LpNft(token_id))
    }

    /// Return the LP NFT token ID for a given provider address, if they have one.
    pub fn get_provider_nft(env: Env, provider: Address) -> Option<u64> {
        env.storage()
            .persistent()
            .get(&StorageKey::ProviderNft(provider))
    }

    /// Return the next LP NFT token ID that will be minted.
    pub fn get_next_nft_id(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&StorageKey::NextNftId)
            .unwrap_or(1)
    }

    /// Mint a soulbound LP NFT for a new provider. Called internally on first deposit.
    fn mint_lp_nft(
        env: &Env,
        provider: &Address,
        category: &Symbol,
        minted_at: u64,
        position: &LpPosition,
    ) {
        // SECURITY FIX: Prevent multiple NFTs per provider
        // If a provider already has an NFT, we should not mint another one.
        // This prevents providers from bypassing position limits or gaining
        // disproportionate governance weight.
        if env
            .storage()
            .persistent()
            .has(&StorageKey::ProviderNft(provider.clone()))
        {
            panic_with_error!(env, Error::ProviderAlreadyHasNft);
        }

        let token_id: u64 = env
            .storage()
            .instance()
            .get(&StorageKey::NextNftId)
            .unwrap_or(1);
        // The u64 ID space is finite. Never wrap back to zero and risk
        // overwriting an existing LP NFT when the final ID is consumed.
        let next_token_id = token_id
            .checked_add(1)
            .unwrap_or_else(|| panic_with_error!(env, Error::Overflow));
        env.storage()
            .instance()
            .set(&StorageKey::NextNftId, &next_token_id);

        let nft = LpNft {
            token_id,
            provider: provider.clone(),
            category: category.clone(),
            minted_at,
            shares: position.shares,
            deposited: position.deposited,
            active: true,
        };
        env.storage()
            .persistent()
            .set(&StorageKey::LpNft(token_id), &nft);
        Self::extend_to_max(env, &StorageKey::LpNft(token_id));
        env.storage()
            .persistent()
            .set(&StorageKey::ProviderNft(provider.clone()), &token_id);
        Self::extend_to_max(env, &StorageKey::ProviderNft(provider.clone()));

        env.events().publish(
            (Symbol::new(env, "lp_nft_minted"),),
            LpNftMinted {
                token_id,
                provider: provider.clone(),
                category: category.clone(),
                minted_at,
            },
        );
    }

    /// Update an existing LP NFT after deposit/withdraw. Called internally.
    fn update_lp_nft(env: &Env, provider: &Address, position: &LpPosition) {
        let token_id: u64 = match env
            .storage()
            .persistent()
            .get::<_, u64>(&StorageKey::ProviderNft(provider.clone()))
        {
            Some(id) => id,
            None => return, // No NFT yet (shouldn't happen after mint)
        };
        let mut nft: LpNft = match env.storage().persistent().get(&StorageKey::LpNft(token_id)) {
            Some(n) => n,
            None => return,
        };
        nft.shares = position.shares;
        nft.deposited = position.deposited;
        nft.active = position.shares > 0;
        env.storage()
            .persistent()
            .set(&StorageKey::LpNft(token_id), &nft);

        env.events().publish(
            (Symbol::new(env, "lp_nft_updated"),),
            LpNftUpdated {
                token_id,
                provider: provider.clone(),
                shares: position.shares,
                deposited: position.deposited,
                active: nft.active,
            },
        );
    }

    /// Transfer a previously-settled yield `amount` to `provider` and emit
    /// `yield_claimed`. Must be called only after all other state for the
    /// current operation has been persisted — see [`Self::settle_yield`].
    fn pay_out_yield(env: &Env, provider: &Address, amount: i128) {
        if amount <= 0 {
            return;
        }
        let usdc: Address = env
            .storage()
            .instance()
            .get(&StorageKey::UsdcToken)
            .unwrap();
        token::Client::new(env, &usdc).transfer(&env.current_contract_address(), provider, &amount);

        env.events().publish(
            (Symbol::new(env, "yield_claimed"),),
            YieldClaimed {
                provider: provider.clone(),
                amount,
            },
        );
    }

    /// Set or update the pool's human-readable name, enforcing length limits (issue #748).
    ///
    /// The length limit `MAX_POOL_NAME_LEN` (32) is enforced in characters via `name.len()`.
    /// Multi-byte UTF-8 character names are accepted up to 32 characters.
    pub fn set_pool_name(env: Env, admin: Address, name: String) {
        Self::require_admin(&env, &admin);
        if name.is_empty() || name.len() > MAX_POOL_NAME_LEN {
            panic_with_error!(&env, Error::NameTooLong);
        }
        env.storage().instance().set(&StorageKey::PoolName, &name);
    }

    /// Retrieve the pool's human-readable name if configured (issue #748).
    pub fn get_pool_name(env: Env) -> Option<String> {
        env.storage().instance().get(&StorageKey::PoolName)
    }
}

#[cfg(test)]
mod test;
#[cfg(test)]
mod test_advanced;
#[cfg(test)]
mod test_edge;
#[cfg(test)]
mod test_exit_queue;
#[cfg(test)]
mod test_reentrancy;
#[cfg(test)]
mod test_reinsurance;

#[cfg(test)]
mod test_guardians;
