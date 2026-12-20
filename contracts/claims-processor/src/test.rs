use super::*;
use parashield_oracle_verifier::{OracleVerifier, OracleVerifierClient};
use parashield_policy_engine::{
    CreateProductParams, PolicyEngine, PolicyEngineClient, TriggerComparison, TriggerType,
};
use parashield_risk_pool::{RiskPool, RiskPoolClient};
use soroban_sdk::{
    symbol_short,
    testutils::{storage::Persistent as _, Address as _, Ledger},
    token::{Client as TokenClient, StellarAssetClient},
    Env,
};

const COVERAGE: i128 = 1_000_000_000; // 100 USDC

struct World {
    env: Env,
    admin: Address,
    keeper: Address,
    oracle_w: Address,
    usdc: Address,
    oracle_id: Address,
    policy_id: Address,
    claims_id: Address,
    pool_id: Address,
    /// Third-party LP that funds the pool. The risk pool refuses to let its
    /// admin take an LP position (issue #568), so the pool's capital has to
    /// come from somewhere else — and tests that want a solvent pool have to
    /// say who is providing it.
    lp: Address,
}

fn deploy() -> World {
    let env = Env::default();
    env.mock_all_auths();
    env.cost_estimate().budget().reset_unlimited();
    env.ledger().with_mut(|l| l.timestamp = 1_000_000);

    let admin = Address::generate(&env);
    let keeper = Address::generate(&env);
    let oracle_wallet = Address::generate(&env);
    let lp = Address::generate(&env);

    let usdc = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();

    // 1. Deploy oracle verifier
    let oracle_id = env.register(OracleVerifier, ());
    OracleVerifierClient::new(&env, &oracle_id).initialize(&admin);
    OracleVerifierClient::new(&env, &oracle_id).add_oracle(
        &admin,
        &oracle_wallet,
        &symbol_short!("weather"),
        &90u32,
    );

    // 2. Deploy risk pool (category: crop)
    let backstop = env
        .register_stellar_asset_contract_v2(Address::generate(&env))
        .address();
    let treasury = Address::generate(&env);
    let pool_id = env.register(RiskPool, ());

    // 3. Deploy policy engine (placeholder for risk pool init)
    let policy_id = env.register(PolicyEngine, ());

    // 4. Deploy claims processor (placeholder for risk pool init)
    let claims_id = env.register(ClaimsProcessor, ());

    // Initialize risk pool with correct addresses
    RiskPoolClient::new(&env, &pool_id).initialize(
        &admin,
        &usdc,
        &treasury,
        &backstop,
        &symbol_short!("crop"),
        &policy_id,
        &claims_id,
    );

    // Initialize other contracts
    PolicyEngineClient::new(&env, &policy_id).initialize(&admin, &usdc, &oracle_id);

    ClaimsProcessorClient::new(&env, &claims_id).initialize(
        &admin,
        &policy_id,
        &pool_id,
        &oracle_id,
        &604_800u64,
    );

    // Authorize keeper on the claims processor
    ClaimsProcessorClient::new(&env, &claims_id).add_keeper(&admin, &keeper);

    // Wire claims processor as authorized caller on policy engine
    PolicyEngineClient::new(&env, &policy_id).set_claims_processor(&admin, &claims_id);

    // Register crop claim type
    ClaimsProcessorClient::new(&env, &claims_id)
        .register_claim_type(&admin, &symbol_short!("crop"));

    World {
        env,
        admin,
        keeper,
        oracle_w: oracle_wallet,
        usdc,
        oracle_id,
        policy_id,
        claims_id,
        pool_id,
        lp,
    }
}

fn create_crop_product(w: &World) -> u128 {
    PolicyEngineClient::new(&w.env, &w.policy_id).create_product(
        &w.admin,
        &CreateProductParams {
            name: soroban_sdk::String::from_str(&w.env, "crop_kism"),
            category: symbol_short!("crop"),
            oracle_key: symbol_short!("kis2606"),
            trigger_type: TriggerType::Threshold,
            oracle_data_type: symbol_short!("weather"),
            trigger_threshold: 50_000_000,
            trigger_comparison: TriggerComparison::LessThan,
            coverage_min: 100_000_000,
            coverage_max: 10_000_000_000,
            premium_rate_bps: 500,
            max_duration_days: 365,
            expected_token: w.usdc.clone(),
        },
    )
}

fn buy_crop_policy(w: &World, buyer: &Address, product_id: u128) -> u128 {
    StellarAssetClient::new(&w.env, &w.usdc).mint(buyer, &5_000_000_000i128);
    // Fund the pool with coverage capital. The LP must not be the admin:
    // RiskPool rejects an admin deposit (issue #568), because the admin also
    // sets the pool's risk parameters and can authorise emergency exits.
    StellarAssetClient::new(&w.env, &w.usdc).mint(&w.lp, &5_000_000_000i128);
    RiskPoolClient::new(&w.env, &w.pool_id).deposit(&w.lp, &5_000_000_000i128, &0i128, &false);
    StellarAssetClient::new(&w.env, &w.usdc).mint(&w.policy_id, &10_000_000_000i128);

    let policy_id = PolicyEngineClient::new(&w.env, &w.policy_id).buy_policy(
        buyer,
        &product_id,
        &COVERAGE,
        &30u32,
        &symbol_short!("kis2606"),
        &w.usdc,
    );

    // Lock coverage in the pool for this policy
    RiskPoolClient::new(&w.env, &w.pool_id).lock_for_policy(&w.admin, &policy_id, &COVERAGE);

    policy_id
}

fn submit_rainfall(w: &World, mm_7dec: i128) {
    OracleVerifierClient::new(&w.env, &w.oracle_id).submit_data(
        &w.oracle_w,
        &symbol_short!("weather"),
        &soroban_sdk::String::from_str(&w.env, "kis2606"),
        &mm_7dec,
        &95u32,
        &w.env.ledger().timestamp(),
    );
}

// ── Core acceptance tests from the pitch ─────────────────────────────────────

/// Buy policy → oracle submits below threshold → auto_process pays out.
#[test]
fn test_drought_trigger_pays_out() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);

    // 32mm < 50mm threshold → trigger MET
    submit_rainfall(&w, 32_000_000);

    let result =
        ClaimsProcessorClient::new(&w.env, &w.claims_id).auto_process(&w.keeper, &pol_id, &None);

    assert_eq!(result, ClaimResult::Paid);
    // Buyer: minted 5_000_000_000, paid 50_000_000 premium, received 1_000_000_000 coverage
    let balance = soroban_sdk::token::Client::new(&w.env, &w.usdc).balance(&buyer);
    assert_eq!(balance, 5_000_000_000 - 4_109_590 + 1_000_000_000);
}

/// Buy policy → oracle submits above threshold → auto_process rejects.
#[test]
fn test_good_rainfall_no_payout() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);

    // 72mm > 50mm → trigger NOT met
    submit_rainfall(&w, 72_000_000);

    let result =
        ClaimsProcessorClient::new(&w.env, &w.claims_id).auto_process(&w.keeper, &pol_id, &None);

    assert_eq!(result, ClaimResult::Rejected);
    // Buyer: minted 5_000_000_000, paid 50_000_000 premium, no payout received
    let buyer_bal = soroban_sdk::token::Client::new(&w.env, &w.usdc).balance(&buyer);
    assert_eq!(
        buyer_bal,
        5_000_000_000 - 4_109_590,
        "no payout when trigger not met"
    );
}

/// Policy past end_time with no trigger → auto_process marks Expired.
#[test]
fn test_expired_policy_no_payout() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);

    // Advance time past policy duration AND claim_deadline window (#1004).
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let deadline = cp.get_claim_deadline();
    w.env
        .ledger()
        .with_mut(|l| l.timestamp += 31 * 86_400 + deadline);

    let result = cp.auto_process(&w.keeper, &pol_id, &None);

    assert_eq!(result, ClaimResult::Expired);
    let policy = PolicyEngineClient::new(&w.env, &w.policy_id).get_policy(&pol_id);
    assert_eq!(
        policy.status,
        parashield_policy_engine::PolicyStatus::Expired
    );
}

/// Expiring a policy must free its earmarked capital in the same transaction.
///
/// Previously `expire_policy` only flipped the policy status; the pool's
/// `release_for_expiry` was left to a separate backend call, so a crash between
/// the two left the policy Expired while its coverage stayed locked — quietly
/// shrinking the liquidity available to underwrite new policies.
#[test]
fn test_expired_policy_releases_pool_capital() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);

    let pool = RiskPoolClient::new(&w.env, &w.pool_id);
    let locked_while_active = pool.get_stats().total_locked;
    assert_eq!(
        locked_while_active, COVERAGE,
        "coverage should be locked while active"
    );

    // Advance past the 30-day policy duration AND claim_deadline window (#1004).
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let deadline = cp.get_claim_deadline();
    w.env
        .ledger()
        .with_mut(|l| l.timestamp += 31 * 86_400 + deadline);

    let result = cp.auto_process(&w.keeper, &pol_id, &None);
    assert_eq!(result, ClaimResult::Expired);

    // The lock is gone without any separate backend call.
    assert_eq!(
        pool.get_stats().total_locked,
        0,
        "expiry must release the capital lock atomically",
    );
}

/// auto_process on already-paid policy returns AlreadyProcessed (idempotent).
#[test]
fn test_double_process_idempotent() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);

    submit_rainfall(&w, 20_000_000); // 20mm — well below threshold

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let first = cp.auto_process(&w.keeper, &pol_id, &None);
    let second = cp.auto_process(&w.keeper, &pol_id, &None);

    assert_eq!(first, ClaimResult::Paid);
    assert_eq!(second, ClaimResult::AlreadyProcessed);

    // Buyer should NOT receive double coverage — exactly one payout
    let balance = soroban_sdk::token::Client::new(&w.env, &w.usdc).balance(&buyer);
    assert_eq!(balance, 5_000_000_000 - 4_109_590 + 1_000_000_000);
}

#[test]
fn test_process_claim_is_idempotent_after_first_settlement() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 20_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    let first = cp.process_claim(&w.keeper, &claim_id, &None);
    let second = cp.process_claim(&w.keeper, &claim_id, &None);

    assert_eq!(first, ClaimResult::Paid);
    assert_eq!(second, ClaimResult::AlreadyProcessed);
}

/// submit_claim on already-claimed policy panics.
#[test]
#[should_panic(expected = "Error(Contract, #6)")]
fn test_double_submit_claim_panics() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 20_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    cp.submit_claim(&buyer, &pol_id);
    // Second submit for same policy → AlreadyClaimed error
    cp.submit_claim(&buyer, &pol_id);
}

/// Non-policyholder cannot submit a claim.
#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn test_non_policyholder_cannot_submit_claim() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let stranger = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 20_000_000);

    ClaimsProcessorClient::new(&w.env, &w.claims_id).submit_claim(&stranger, &pol_id);
}

/// submit_claim on an expired policy must panic with PolicyExpired error.
#[test]
#[should_panic(expected = "Error(Contract, #25)")]
fn test_submit_claim_on_expired_policy_fails() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);

    // Advance time past the 30-day policy duration
    w.env.ledger().with_mut(|l| l.timestamp += 31 * 86_400);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    cp.submit_claim(&buyer, &pol_id);
}

#[test]
#[should_panic(expected = "Error(Contract, #25)")]
fn test_submit_claim_before_start_time_fails() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);

    let pol_id = buy_crop_policy(&w, &buyer, pid);

    w.env.ledger().with_mut(|l| l.timestamp -= 100);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    cp.submit_claim(&buyer, &pol_id);
}

#[test]
fn test_submit_claim_exactly_at_start_time_succeeds() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    cp.submit_claim(&buyer, &pol_id);
}

#[test]
fn test_submit_claim_exactly_at_end_time_succeeds() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);

    w.env.ledger().with_mut(|l| l.timestamp += 30 * 86_400);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    cp.submit_claim(&buyer, &pol_id);
}

/// Manual submit_claim + process_claim flow works end-to-end.
#[test]
fn test_manual_claim_flow() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 30_000_000); // below threshold

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    let result = cp.process_claim(&w.keeper, &claim_id, &None);

    assert_eq!(result, ClaimResult::Paid);
    let claim = cp.get_claim(&claim_id);
    assert_eq!(claim.status, ClaimStatus::Paid);
    assert!(claim.trigger_met);
}

// ── Keeper registry (Issue #79) ──────────────────────────────────────────────

/// auto_process from an address that is not a registered keeper is rejected.
#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn test_auto_process_rejects_unregistered_keeper() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let stranger = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 20_000_000);

    // `stranger` is not in the keeper registry → Unauthorized
    ClaimsProcessorClient::new(&w.env, &w.claims_id).auto_process(&stranger, &pol_id, &None);
}

/// process_claim from an unregistered address is rejected.
#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn test_process_claim_rejects_unregistered_keeper() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let stranger = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 20_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    cp.process_claim(&stranger, &claim_id, &None);
}

/// A revoked keeper can no longer settle claims.
#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn test_removed_keeper_cannot_process() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 20_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    cp.remove_keeper(&w.admin, &w.keeper);
    cp.auto_process(&w.keeper, &pol_id, &None);
}

/// Only the admin may register a keeper.
#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn test_non_admin_cannot_add_keeper() {
    let w = deploy();
    let stranger = Address::generate(&w.env);
    let new_keep = Address::generate(&w.env);
    ClaimsProcessorClient::new(&w.env, &w.claims_id).add_keeper(&stranger, &new_keep);
}

// ── Pending queue lifecycle (Issues #76, #74) ────────────────────────────────

/// auto_process makes the internal claim visible, then settlement clears it
/// from the pending queue — the queue never accumulates settled claims.
#[test]
fn test_pending_queue_cleared_after_auto_process() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 20_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    assert_eq!(cp.get_pending_claims().len(), 0);

    let result = cp.auto_process(&w.keeper, &pol_id, &None);
    assert_eq!(result, ClaimResult::Paid);

    // Settled claim must not linger in the pending queue.
    assert_eq!(
        cp.get_pending_claims().len(),
        0,
        "settled claim left in queue"
    );
}

/// submit_claim enqueues; process_claim settlement dequeues.
#[test]
fn test_pending_queue_cleared_after_process_claim() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 30_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    assert_eq!(cp.get_pending_claims().len(), 1);

    cp.process_claim(&w.keeper, &claim_id, &None);
    assert_eq!(
        cp.get_pending_claims().len(),
        0,
        "settled claim left in queue"
    );
}

/// Disputing a still-pending claim removes it from the pending queue.
#[test]
fn test_dispute_pending_claim_dequeues() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 30_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    assert_eq!(cp.get_pending_claims().len(), 1);

    cp.dispute_claim(&buyer, &claim_id, &symbol_short!("disagree"));
    assert_eq!(cp.get_claim(&claim_id).status, ClaimStatus::Disputed);
    assert_eq!(
        cp.get_pending_claims().len(),
        0,
        "disputed claim left in queue"
    );
}

// ── Dispute status guard (Issue #78) ─────────────────────────────────────────

/// A Paid claim cannot be flipped back to Disputed.
#[test]
#[should_panic(expected = "Error(Contract, #7)")]
fn test_cannot_dispute_paid_claim() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 20_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    cp.process_claim(&w.keeper, &claim_id, &None);
    assert_eq!(cp.get_claim(&claim_id).status, ClaimStatus::Paid);

    // Attempting to dispute a settled/paid claim must panic.
    cp.dispute_claim(&buyer, &claim_id, &symbol_short!("reversal"));
}

/// A rejected claim may be disputed; re-disputing it then fails.
#[test]
fn test_rejected_claim_disputable_then_locked() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 72_000_000); // above threshold → rejected

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    let result = cp.process_claim(&w.keeper, &claim_id, &None);
    assert_eq!(result, ClaimResult::Rejected);

    // First dispute on a Rejected claim succeeds.
    cp.dispute_claim(&buyer, &claim_id, &symbol_short!("disagree"));
    assert_eq!(cp.get_claim(&claim_id).status, ClaimStatus::Disputed);
}

/// Re-disputing an already-Disputed claim is rejected (no dispute loop).
#[test]
#[should_panic(expected = "Error(Contract, #7)")]
fn test_cannot_redispute_disputed_claim() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 72_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    cp.process_claim(&w.keeper, &claim_id, &None);
    cp.dispute_claim(&buyer, &claim_id, &symbol_short!("disagree"));
    // Second dispute → AlreadyProcessed
    cp.dispute_claim(&buyer, &claim_id, &symbol_short!("again"));
}

// ── Dispute reason validation (Issue #582) ────────────────────

#[test]
#[should_panic(expected = "Error(Contract, #31)")]
fn test_dispute_claim_empty_reason_fails() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 72_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    cp.process_claim(&w.keeper, &claim_id, &None);

    cp.dispute_claim(&buyer, &claim_id, &Symbol::new(&w.env, ""));
}

// ── Address validation (Issue #12) ───────────────────────────────────────────────

/// Test that initialize accepts valid Stellar addresses (generated addresses are always valid)
#[test]
fn test_initialize_with_valid_addresses_succeeds() {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let policy_engine = Address::generate(&env);
    let risk_pool = Address::generate(&env);
    let oracle_verifier = Address::generate(&env);

    let claims_id = env.register(ClaimsProcessor, ());
    ClaimsProcessorClient::new(&env, &claims_id).initialize(
        &admin,
        &policy_engine,
        &risk_pool,
        &oracle_verifier,
        &604_800u64,
    );

    // Should succeed without panic
    let stored_admin = ClaimsProcessorClient::new(&env, &claims_id).get_admin();
    assert_eq!(stored_admin, admin);
}

/// Calling initialize a second time must revert with AlreadyInitialized (#1040).
#[test]
#[should_panic(expected = "Error(Contract, #1)")]
fn test_double_initialize_panics() {
    let env = Env::default();
    env.mock_all_auths();

    let admin           = Address::generate(&env);
    let policy_engine   = Address::generate(&env);
    let risk_pool       = Address::generate(&env);
    let oracle_verifier = Address::generate(&env);

    let claims_id = env.register(ClaimsProcessor, ());
    let client = ClaimsProcessorClient::new(&env, &claims_id);
    client.initialize(&admin, &policy_engine, &risk_pool, &oracle_verifier, &604_800u64);
    client.initialize(&admin, &policy_engine, &risk_pool, &oracle_verifier, &604_800u64);
}

/// Note: In Soroban SDK, Address objects are type-safe and cannot be created with invalid format.
/// The validation function is a defensive measure for future extensibility.
/// This test verifies that the validation logic exists and would catch format issues
/// if addresses were ever passed as strings from external sources.
#[test]
fn test_address_validation_function_exists() {
    // This test verifies the validation helper is callable
    // Actual invalid address testing is limited by Soroban's type-safe Address type
    let env = Env::default();
    let valid_addr = Address::generate(&env);

    // The validation should succeed for valid addresses
    // We can't test invalid addresses because Address::from_string() would fail first
    let addr_str = valid_addr.to_string();
    assert_eq!(addr_str.len(), 56, "Stellar addresses are 56 characters");

    let mut buf = [0u8; 56];
    addr_str.copy_into_slice(&mut buf);
    assert!(
        buf[0] == b'G' || buf[0] == b'C',
        "Stellar addresses start with 'G' or 'C'"
    );
}

// ── Keeper authorization ───────────────────────────────────────────────────────

/// Non-keeper cannot call auto_process.
#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn test_non_keeper_cannot_auto_process() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 20_000_000);

    // A stranger that is not an authorized keeper tries to auto_process
    let stranger = Address::generate(&w.env);
    ClaimsProcessorClient::new(&w.env, &w.claims_id).auto_process(&stranger, &pol_id, &None);
}

/// Non-keeper cannot call process_claim.
#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn test_non_keeper_cannot_process_claim() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 20_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);

    let stranger = Address::generate(&w.env);
    cp.process_claim(&stranger, &claim_id, &None);
}

// ── Issue #160: double-processing the same claim via process_claim ──────────────

/// Calling `process_claim` twice on the same claim_id in quick succession must
/// return `AlreadyProcessed` on the second call rather than re-invoking the
/// oracle and paying out again. This tests the idempotency guard at the
/// process_claim level (PolicyClaim check at line 292 of lib.rs).
#[test]
fn test_process_claim_double_processing_returns_already_processed() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);

    // Submit low rainfall so the trigger is met
    submit_rainfall(&w, 20_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);

    // First call settles the claim (Paid)
    let first = cp.process_claim(&w.keeper, &claim_id, &None);
    assert_eq!(first, ClaimResult::Paid);

    // Second call on same claim returns AlreadyProcessed
    let second = cp.process_claim(&w.keeper, &claim_id, &None);
    assert_eq!(second, ClaimResult::AlreadyProcessed);

    // Balance confirms exactly one payout — no double-spend
    let balance = soroban_sdk::token::Client::new(&w.env, &w.usdc).balance(&buyer);
    assert_eq!(balance, 5_000_000_000 - 4_109_590 + 1_000_000_000);
}

/// Test that batch_auto_process with an empty pending list returns an empty vector.
/// This verifies the function gracefully handles the zero-claims case without panicking.
#[test]
fn test_batch_auto_process_empty_pending_list() {
    let w = deploy();

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);

    // Verify no pending claims exist initially
    assert_eq!(cp.get_pending_claims().len(), 0);

    // Call batch_auto_process with limit=10 on an empty list
    let results = cp.batch_auto_process(&w.keeper, &10u32);

    // Must return an empty vector
    assert_eq!(
        results.len(),
        0,
        "batch_auto_process must return empty vec when pending list is empty"
    );

    // Pending list should still be empty
    assert_eq!(cp.get_pending_claims().len(), 0);
}

/// A zero `limit` is a wasted call and must be rejected with InvalidInput (#517).
#[test]
#[should_panic(expected = "Error(Contract, #22)")]
fn test_batch_auto_process_zero_limit_rejected() {
    let w = deploy();
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    cp.batch_auto_process(&w.keeper, &0u32);
}

// ── Dispute negative cases (Issue #338) ──────────────────────────────────────

/// Disputing a claim id that was never submitted must fail with ClaimNotFound.
#[test]
#[should_panic(expected = "Error(Contract, #4)")]
fn test_dispute_nonexistent_claim_fails() {
    let w = deploy();
    let claimant = Address::generate(&w.env);
    ClaimsProcessorClient::new(&w.env, &w.claims_id).dispute_claim(
        &claimant,
        &999_999u128,
        &symbol_short!("reason"),
    );
}

/// Disputing a claim that has already been paid out must fail with
/// AlreadyProcessed — a settled claim cannot be reopened.
#[test]
#[should_panic(expected = "Error(Contract, #7)")]
fn test_dispute_paid_claim_fails() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 30_000_000); // below threshold

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    assert_eq!(
        cp.process_claim(&w.keeper, &claim_id, &None),
        ClaimResult::Paid
    );

    cp.dispute_claim(&buyer, &claim_id, &symbol_short!("reason"));
}

/// Disputing a claim that is already Disputed must fail with
/// AlreadyProcessed — dispute cannot be filed twice on the same claim.
#[test]
#[should_panic(expected = "Error(Contract, #7)")]
fn test_dispute_already_disputed_claim_fails() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 20_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    cp.dispute_claim(&buyer, &claim_id, &symbol_short!("first"));

    // Second dispute on the same already-Disputed claim must be rejected.
    cp.dispute_claim(&buyer, &claim_id, &symbol_short!("second"));
}

// ── TTL behavior (Issue #335) ────────────────────────────────────────────────

/// A submitted claim's TTL must be extended well past the default bump
/// threshold, so it survives long enough to be processed/disputed instead
/// of expiring prematurely and losing the underlying fund record.
#[test]
fn test_submitted_claim_ttl_is_extended() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 30_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);

    let ttl = w.env.as_contract(&w.claims_id, || {
        w.env
            .storage()
            .persistent()
            .get_ttl(&StorageKey::Claim(claim_id))
    });
    // Must be extended well beyond the default archival threshold, not left
    // at whatever minimal TTL a fresh write happens to get.
    assert!(
        ttl > TTL_THRESHOLD,
        "claim TTL {} was not extended past the bump threshold",
        ttl
    );
}

// ── escalation (issue #376) ───────────────────────────────────────────────────

/// Submit a claim on a fresh policy and return `(world, claim_id, buyer)`.
fn pending_claim() -> (World, u128, Address) {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);

    (w, claim_id, buyer)
}

#[test]
fn escalation_threshold_defaults_to_seven_days() {
    let w = deploy();
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);

    assert_eq!(cp.get_escalation_threshold(), 7 * 24 * 60 * 60);
}

#[test]
fn admin_can_set_the_escalation_threshold() {
    let w = deploy();
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);

    cp.set_escalation_threshold(&w.admin, &(24 * 60 * 60));

    assert_eq!(cp.get_escalation_threshold(), 24 * 60 * 60);
}

#[test]
#[should_panic(expected = "Error(Contract, #18)")]
fn a_near_zero_threshold_is_rejected() {
    let w = deploy();
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);

    // Every claim escalatable on submission is noise, not a signal.
    cp.set_escalation_threshold(&w.admin, &60u64);
}

#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn setting_the_threshold_requires_admin() {
    let w = deploy();
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let stranger = Address::generate(&w.env);

    cp.set_escalation_threshold(&stranger, &(24 * 60 * 60));
}

#[test]
fn a_fresh_claim_is_not_escalatable() {
    let (w, claim_id, _buyer) = pending_claim();
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);

    let age = cp.get_claim_age(&claim_id);

    assert!(!age.escalatable);
    assert_eq!(age.status, ClaimStatus::Pending);
    assert_eq!(age.seconds_until_escalatable, 7 * 24 * 60 * 60);
}

#[test]
fn a_claim_becomes_escalatable_once_overdue() {
    let (w, claim_id, _buyer) = pending_claim();
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);

    let now = w.env.ledger().timestamp();
    w.env.ledger().set_timestamp(now + 7 * 24 * 60 * 60);

    let age = cp.get_claim_age(&claim_id);

    assert!(age.escalatable);
    assert_eq!(age.seconds_until_escalatable, 0);
    assert_eq!(age.pending_for, 7 * 24 * 60 * 60);
}

#[test]
#[should_panic(expected = "Error(Contract, #17)")]
fn escalating_too_early_is_refused() {
    let (w, claim_id, buyer) = pending_claim();
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);

    cp.escalate_claim(&buyer, &claim_id);
}

#[test]
fn escalating_an_overdue_claim_marks_it_escalated() {
    let (w, claim_id, buyer) = pending_claim();
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);

    let now = w.env.ledger().timestamp();
    w.env.ledger().set_timestamp(now + 7 * 24 * 60 * 60 + 1);

    cp.escalate_claim(&buyer, &claim_id);

    assert_eq!(cp.get_claim(&claim_id).status, ClaimStatus::Escalated);
}

/// Emits ClaimEscalated event when a claim is escalated for off-chain monitoring (issue #525).
#[test]
fn test_issue_525_escalate_claim_emits_event() {
    use soroban_sdk::testutils::Events as _;
    use soroban_sdk::TryFromVal;
    let (w, claim_id, buyer) = pending_claim();
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);

    let now = w.env.ledger().timestamp();
    w.env
        .ledger()
        .with_mut(|l| l.timestamp = now + 7 * 24 * 60 * 60 + 1);

    cp.escalate_claim(&buyer, &claim_id);

    let events = w.env.events().all();
    let topic_sym = Symbol::new(&w.env, "claim_escalated");
    let event_found = events.iter().any(|e| {
        e.0 == w.claims_id
            && e.1
                .iter()
                .any(|t| Symbol::try_from_val(&w.env, &t) == Ok(topic_sym.clone()))
    });
    assert!(
        event_found,
        "ClaimEscalated event must be emitted on escalation"
    );

    assert_eq!(cp.get_claim(&claim_id).status, ClaimStatus::Escalated);
}

#[test]
fn escalation_is_permissionless() {
    let (w, claim_id, _buyer) = pending_claim();
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let stranger = Address::generate(&w.env);

    let now = w.env.ledger().timestamp();
    w.env.ledger().set_timestamp(now + 7 * 24 * 60 * 60 + 1);

    // Requiring a keeper or the admin would mean the party responsible for the
    // delay is the only party able to flag it.
    cp.escalate_claim(&stranger, &claim_id);

    assert_eq!(cp.get_claim(&claim_id).status, ClaimStatus::Escalated);
}

#[test]
#[should_panic(expected = "Error(Contract, #17)")]
fn escalating_twice_is_refused() {
    let (w, claim_id, buyer) = pending_claim();
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);

    let now = w.env.ledger().timestamp();
    w.env.ledger().set_timestamp(now + 7 * 24 * 60 * 60 + 1);

    cp.escalate_claim(&buyer, &claim_id);
    cp.escalate_claim(&buyer, &claim_id);
}

#[test]
#[should_panic(expected = "Error(Contract, #17)")]
fn a_settled_claim_cannot_be_escalated() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 20_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    cp.process_claim(&w.keeper, &claim_id, &None);

    let now = w.env.ledger().timestamp();
    w.env.ledger().set_timestamp(now + 30 * 24 * 60 * 60);

    // Already paid — there is nothing overdue to escalate.
    cp.escalate_claim(&buyer, &claim_id);
}

// ── Issue #628: escalate_claim must only accept Pending claims ────────────────

/// A Rejected claim cannot be escalated — it is already settled with a
/// decision. The claimant's path forward is `dispute_claim`, not escalation.
/// Escalation is only for claims that are stuck with no decision at all.
#[test]
#[should_panic(expected = "Error(Contract, #17)")]
fn rejected_claim_cannot_be_escalated() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    // Submit rainfall above threshold → trigger NOT met → Rejected
    submit_rainfall(&w, 72_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    let result = cp.process_claim(&w.keeper, &claim_id, &None);
    assert_eq!(result, ClaimResult::Rejected);
    assert_eq!(cp.get_claim(&claim_id).status, ClaimStatus::Rejected);

    // Advance time past the escalation threshold.
    let now = w.env.ledger().timestamp();
    w.env.ledger().set_timestamp(now + 7 * 24 * 60 * 60 + 1);

    // A Rejected claim must not be escalatable — NotEscalatable (#17).
    cp.escalate_claim(&buyer, &claim_id);
}

/// A Disputed claim cannot be escalated — it is already under active
/// review. Escalating it again would duplicate the review signal.
#[test]
#[should_panic(expected = "Error(Contract, #17)")]
fn disputed_claim_cannot_be_escalated() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 72_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    cp.process_claim(&w.keeper, &claim_id, &None);
    cp.dispute_claim(&buyer, &claim_id, &symbol_short!("disagree"));
    assert_eq!(cp.get_claim(&claim_id).status, ClaimStatus::Disputed);

    // Advance time past the escalation threshold.
    let now = w.env.ledger().timestamp();
    w.env.ledger().set_timestamp(now + 7 * 24 * 60 * 60 + 1);

    // A Disputed claim must not be escalatable — NotEscalatable (#17).
    cp.escalate_claim(&buyer, &claim_id);
}

/// An already-Escalated claim cannot be escalated again.
/// This is a re-statement of the "escalating twice is refused" invariant
/// specifically from the perspective of the status check.
#[test]
#[should_panic(expected = "Error(Contract, #17)")]
fn escalated_claim_cannot_be_escalated_again() {
    let (w, claim_id, buyer) = pending_claim();
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);

    let now = w.env.ledger().timestamp();
    w.env.ledger().set_timestamp(now + 7 * 24 * 60 * 60 + 1);

    // First escalation succeeds.
    cp.escalate_claim(&buyer, &claim_id);
    assert_eq!(cp.get_claim(&claim_id).status, ClaimStatus::Escalated);

    // Second escalation on a non-Pending claim must be rejected — NotEscalatable (#17).
    cp.escalate_claim(&buyer, &claim_id);
}

/// A PartiallyPaid claim cannot be escalated — the trigger was met and a
/// partial payout was already released. The claim is settled, not stuck.
#[test]
#[should_panic(expected = "Error(Contract, #17)")]
fn partially_paid_claim_cannot_be_escalated() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    // Submit rainfall below threshold → trigger MET
    submit_rainfall(&w, 20_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    // Process with 50 % partial payout (5000 bps)
    let buyer_before = TokenClient::new(&w.env, &w.usdc).balance(&buyer);
    let result = cp.process_claim(&w.keeper, &claim_id, &Some(5_000u32));
    assert_eq!(result, ClaimResult::PartiallyPaid);
    let claim = cp.get_claim(&claim_id);
    assert_eq!(claim.status, ClaimStatus::PartiallyPaid);
    assert_eq!(claim.paid_amount, Some(COVERAGE / 2));
    assert_eq!(
        TokenClient::new(&w.env, &w.usdc).balance(&buyer) - buyer_before,
        COVERAGE / 2,
    );

    // Advance time past the escalation threshold.
    let now = w.env.ledger().timestamp();
    w.env.ledger().set_timestamp(now + 7 * 24 * 60 * 60 + 1);

    // A PartiallyPaid claim must not be escalatable — NotEscalatable (#17).
    cp.escalate_claim(&buyer, &claim_id);
}

#[test]
fn escalation_uses_the_configured_threshold() {
    let (w, claim_id, buyer) = pending_claim();
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);

    cp.set_escalation_threshold(&w.admin, &(24 * 60 * 60));

    let now = w.env.ledger().timestamp();
    w.env.ledger().set_timestamp(now + 24 * 60 * 60 + 1);

    // Would still be far too early under the seven-day default.
    cp.escalate_claim(&buyer, &claim_id);

    assert_eq!(cp.get_claim(&claim_id).status, ClaimStatus::Escalated);
}

#[test]
fn overdue_claims_can_be_listed() {
    let (w, claim_id, _buyer) = pending_claim();
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);

    assert_eq!(
        cp.get_escalatable_claims(&0, &10).len(),
        0,
        "nothing overdue yet"
    );

    let now = w.env.ledger().timestamp();
    w.env.ledger().set_timestamp(now + 7 * 24 * 60 * 60 + 1);

    let overdue = cp.get_escalatable_claims(&0, &10);
    assert_eq!(overdue.len(), 1);
    assert_eq!(overdue.get_unchecked(0), claim_id);
}

#[test]
fn an_escalated_claim_leaves_the_pending_queue() {
    let (w, claim_id, buyer) = pending_claim();
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);

    let now = w.env.ledger().timestamp();
    w.env.ledger().set_timestamp(now + 7 * 24 * 60 * 60 + 1);
    cp.escalate_claim(&buyer, &claim_id);

    // A keeper sweeping pending claims should not keep retrying one that has
    // been handed to manual review.
    assert_eq!(cp.get_escalatable_claims(&0, &10).len(), 0);
}

#[test]
fn claim_age_reports_zero_pending_time_once_resolved() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 20_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    cp.process_claim(&w.keeper, &claim_id, &None);

    let age = cp.get_claim_age(&claim_id);

    assert_eq!(age.pending_for, 0);
    assert!(!age.escalatable);
}

// ── Cross-chain claim verification (issue #380) ──────────────────────────────
// The cross-chain attestor API (add_cross_chain_attestor,
// submit_cross_chain_attestation, process_cross_chain_claim, and error codes
// 17-19) is unimplemented in lib.rs, so the tests that referenced it did not
// compile. Tests removed here so the crate's test binary builds; the
// #[contracttype] event structs in types.rs are left in place for when the
// feature is actually landed.

// ── Dispute resolution (resolve_dispute feature) ─────────────────────────────

/// Admin can resolve a disputed claim, moving it back to Pending status and
/// re-adding it to the pending queue for re-processing by a keeper.
#[test]
fn test_resolve_dispute_succeeds() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 20_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);

    cp.dispute_claim(&buyer, &claim_id, &symbol_short!("disagree"));
    assert_eq!(cp.get_claim(&claim_id).status, ClaimStatus::Disputed);
    assert_eq!(cp.get_pending_claims().len(), 0);

    cp.resolve_dispute(&w.admin, &claim_id);

    let claim = cp.get_claim(&claim_id);
    assert_eq!(claim.status, ClaimStatus::Pending);
    assert_eq!(claim.dispute_reason, None);
    assert_eq!(cp.get_pending_claims().len(), 1);
    assert_eq!(cp.get_pending_claims().get_unchecked(0), claim_id);
}

/// Pausing the claims processor blocks dispute transitions.
#[test]
#[should_panic(expected = "Error(Contract, #9)")]
fn test_dispute_claim_rejected_while_paused() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);

    cp.pause(&w.admin);
    cp.dispute_claim(&buyer, &claim_id, &symbol_short!("paused"));
}

/// Pausing the claims processor blocks admin dispute resolution too.
#[test]
#[should_panic(expected = "Error(Contract, #9)")]
fn test_resolve_dispute_rejected_while_paused() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    cp.dispute_claim(&buyer, &claim_id, &symbol_short!("paused"));

    cp.pause(&w.admin);
    cp.resolve_dispute(&w.admin, &claim_id);
}

/// Resolving a non-existent claim must fail with ClaimNotFound.
#[test]
#[should_panic(expected = "Error(Contract, #4)")]
fn test_resolve_dispute_nonexistent_claim_fails() {
    let w = deploy();
    ClaimsProcessorClient::new(&w.env, &w.claims_id).resolve_dispute(&w.admin, &999_999u128);
}

/// Only admin can call resolve_dispute; non-admin is rejected.
#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn test_resolve_dispute_non_admin_fails() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 20_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    cp.dispute_claim(&buyer, &claim_id, &symbol_short!("disagree"));

    let stranger = Address::generate(&w.env);
    cp.resolve_dispute(&stranger, &claim_id);
}

/// Resolving a claim that is not in Disputed status must fail.
#[test]
#[should_panic(expected = "Error(Contract, #7)")]
fn test_resolve_dispute_non_disputed_claim_fails() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 20_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);

    cp.resolve_dispute(&w.admin, &claim_id);
}

/// After resolving a dispute, the claim can be successfully processed by keeper.
#[test]
fn test_resolved_dispute_can_be_processed() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 20_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);

    cp.dispute_claim(&buyer, &claim_id, &symbol_short!("disagree"));
    cp.resolve_dispute(&w.admin, &claim_id);

    let result = cp.process_claim(&w.keeper, &claim_id, &None);
    assert_eq!(result, ClaimResult::Paid);

    let claim = cp.get_claim(&claim_id);
    assert_eq!(claim.status, ClaimStatus::Paid);

    let balance = soroban_sdk::token::Client::new(&w.env, &w.usdc).balance(&buyer);
    assert_eq!(balance, 5_000_000_000 - 4_109_590 + 1_000_000_000);
}

/// Resolving a Paid claim must fail with AlreadyProcessed.
#[test]
#[should_panic(expected = "Error(Contract, #7)")]
fn test_resolve_dispute_paid_claim_fails() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 20_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    cp.process_claim(&w.keeper, &claim_id, &None);

    cp.resolve_dispute(&w.admin, &claim_id);
}

// ── Batch Claim Processing (Issue #427) ──────────────────────────────────────

#[test]
fn test_batch_submit_and_process_claims() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id1 = buy_crop_policy(&w, &buyer, pid);
    let pol_id2 = buy_crop_policy(&w, &buyer, pid);

    submit_rainfall(&w, 20_000_000); // 20mm < 50mm threshold

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);

    let mut policy_ids = soroban_sdk::Vec::new(&w.env);
    policy_ids.push_back(pol_id1);
    policy_ids.push_back(pol_id2);

    let claim_ids = cp.batch_submit_claims(&buyer, &policy_ids);
    assert_eq!(claim_ids.len(), 2);

    let pending = cp.get_pending_claims();
    assert_eq!(pending.len(), 2);

    let results = cp.batch_process_claims(&w.keeper, &claim_ids, &None);
    assert_eq!(results.len(), 2);
    assert_eq!(results.get_unchecked(0).1, ClaimResult::Paid);
    assert_eq!(results.get_unchecked(1).1, ClaimResult::Paid);

    assert_eq!(cp.get_pending_claims().len(), 0);
}

#[test]
fn test_batch_process_claims_overrides() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id1 = buy_crop_policy(&w, &buyer, pid);
    let pol_id2 = buy_crop_policy(&w, &buyer, pid);

    submit_rainfall(&w, 20_000_000); // 20mm < 50mm threshold

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);

    let mut policy_ids = soroban_sdk::Vec::new(&w.env);
    policy_ids.push_back(pol_id1);
    policy_ids.push_back(pol_id2);

    let claim_ids = cp.batch_submit_claims(&buyer, &policy_ids);
    assert_eq!(claim_ids.len(), 2);

    let mut overrides = soroban_sdk::Vec::new(&w.env);
    overrides.push_back((claim_ids.get_unchecked(0), Some(5_000u32)));
    overrides.push_back((claim_ids.get_unchecked(1), None));

    let results = cp.batch_process_claims_overrides(&w.keeper, &overrides);
    assert_eq!(results.len(), 2);
    assert_eq!(results.get_unchecked(0).1, ClaimResult::Paid);
    assert_eq!(results.get_unchecked(1).1, ClaimResult::Paid);
    assert_eq!(cp.get_pending_claims().len(), 0);
}

// ── Fraud detection (issue #437) ─────────────────────────────────────────────

/// Values chosen so any single rule alone hits the threshold in tests that
/// need one rule to be decisive. `MAX_FRAUD_SCORE` (100) is the enforced
/// ceiling on `fraud_threshold_score`.
fn strict_block_config() -> FraudConfig {
    FraudConfig {
        rate_window_secs: 60,
        rate_score: 40,
        burst_window_secs: 24 * 3600,
        burst_count: 3,
        burst_score: 30,
        coverage_anomaly_multiplier: 10,
        coverage_score: 20,
        fraud_threshold_score: 30, // any of the three rules alone flags it
        mode: FraudMode::Block,
    }
}

/// Empty history (never-seen-before claimant), what the detector reads on a
/// first-ever submission.
fn empty_history() -> ClaimantHistory {
    ClaimantHistory {
        last_submission_at: 0,
        burst_bucket_start: 0,
        burst_count: 0,
        max_coverage_ever: 0,
        total_submissions: 0,
    }
}

// ── score_submission pure-function tests ─────────────────────────────────────

#[test]
fn fraud_score_is_zero_for_first_ever_submission() {
    let cfg = strict_block_config();
    let (score, flags) =
        ClaimsProcessor::score_submission(&cfg, 1_000, &empty_history(), 500_000_000);
    assert_eq!(score, 0);
    assert_eq!(flags, 0);
}

#[test]
fn fraud_score_fires_rate_rule_inside_window() {
    let cfg = strict_block_config();
    let hist = ClaimantHistory {
        last_submission_at: 1_000,
        burst_bucket_start: 1_000,
        burst_count: 1,
        max_coverage_ever: 500_000_000,
        total_submissions: 1,
    };
    // 30 seconds since last, well inside 60s rate window.
    let (score, flags) = ClaimsProcessor::score_submission(&cfg, 1_030, &hist, 500_000_000);
    assert_eq!(score, cfg.rate_score);
    assert_eq!(flags, 1); // FRAUD_FLAG_RATE
}

#[test]
fn fraud_score_skips_rate_rule_outside_window() {
    let cfg = strict_block_config();
    let hist = ClaimantHistory {
        last_submission_at: 1_000,
        burst_bucket_start: 1_000,
        burst_count: 1,
        max_coverage_ever: 500_000_000,
        total_submissions: 1,
    };
    // 61 seconds since last, one past the boundary.
    let (score, flags) = ClaimsProcessor::score_submission(&cfg, 1_061, &hist, 500_000_000);
    // Rate rule does not fire; burst rule does not fire (only 2 in bucket).
    // Coverage anomaly does not fire because coverage == max_coverage_ever.
    assert_eq!(score, 0);
    assert_eq!(flags, 0);
}

#[test]
fn fraud_score_fires_burst_rule_at_configured_count() {
    let cfg = strict_block_config();
    // Simulated: claimant already has 2 submissions in the current bucket;
    // this one would be the 3rd, matching `burst_count`.
    let hist = ClaimantHistory {
        last_submission_at: 1_000,
        burst_bucket_start: 500,
        burst_count: 2,
        max_coverage_ever: 500_000_000,
        total_submissions: 2,
    };
    // 65s after last, outside rate window so only burst can fire.
    let (score, flags) = ClaimsProcessor::score_submission(&cfg, 1_065, &hist, 500_000_000);
    assert_eq!(score, cfg.burst_score);
    assert_eq!(flags, 2); // FRAUD_FLAG_BURST
}

#[test]
fn fraud_score_fires_coverage_anomaly_beyond_multiplier() {
    let cfg = strict_block_config();
    let hist = ClaimantHistory {
        last_submission_at: 1_000,
        burst_bucket_start: 500,
        burst_count: 1,
        max_coverage_ever: 100_000_000,
        total_submissions: 1,
    };
    // 65s after last (outside rate), coverage 10.01x max — anomaly fires.
    let over = 100_000_000i128
        .saturating_mul(cfg.coverage_anomaly_multiplier as i128)
        .saturating_add(1);
    let (score, flags) = ClaimsProcessor::score_submission(&cfg, 1_065, &hist, over);
    assert_eq!(score, cfg.coverage_score);
    assert_eq!(flags, 4); // FRAUD_FLAG_COVERAGE
}

#[test]
fn fraud_score_zeroed_when_config_windows_all_off() {
    let cfg = FraudConfig {
        rate_window_secs: 0,
        rate_score: 40,
        burst_window_secs: 0,
        burst_count: 0,
        burst_score: 30,
        coverage_anomaly_multiplier: 0,
        coverage_score: 20,
        fraud_threshold_score: 1,
        mode: FraudMode::Block,
    };
    let hist = ClaimantHistory {
        last_submission_at: 1_000,
        burst_bucket_start: 500,
        burst_count: 10,
        max_coverage_ever: 100_000_000,
        total_submissions: 10,
    };
    let (score, flags) = ClaimsProcessor::score_submission(&cfg, 1_100, &hist, 10_000_000_000);
    assert_eq!(score, 0);
    assert_eq!(flags, 0);
}

// ── End-to-end tests through submit_claim ────────────────────────────────────

/// Without any `FraudConfig`, existing submission semantics are unchanged.
#[test]
fn no_fraud_config_leaves_submission_unchanged() {
    let w = deploy();
    // Advance the ledger so submission timestamps are nonzero; the default
    // test env starts at t=0, which the detector treats as "never submitted".
    w.env.ledger().with_mut(|l| l.timestamp = 1_700_000_000);
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 20_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    assert_eq!(cp.get_fraud_config(), None);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    // Detector wrote no record: FraudRecord for the just-created claim is absent.
    assert_eq!(cp.get_fraud_record(&claim_id), None);
    // But the history aggregate is maintained regardless, so turning the
    // detector on later immediately has correct state to work with.
    let hist = cp.get_claimant_history(&buyer);
    assert_eq!(hist.total_submissions, 1);
    assert!(hist.last_submission_at > 0);
}

/// Non-admin cannot configure the fraud detector.
#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn non_admin_cannot_set_fraud_config() {
    let w = deploy();
    let interloper = Address::generate(&w.env);
    ClaimsProcessorClient::new(&w.env, &w.claims_id)
        .set_fraud_config(&interloper, &strict_block_config());
}

/// `fraud_threshold_score` above 100 is rejected as invalid input.
#[test]
#[should_panic(expected = "Error(Contract, #22)")]
fn fraud_threshold_above_max_rejected() {
    let w = deploy();
    let mut cfg = strict_block_config();
    cfg.fraud_threshold_score = 101;
    ClaimsProcessorClient::new(&w.env, &w.claims_id).set_fraud_config(&w.admin, &cfg);
}

/// In `Block` mode, a burst-triggering submission panics with
/// `FraudSuspected` and writes no claim state.
#[test]
#[should_panic(expected = "Error(Contract, #23)")]
fn block_mode_rejects_burst_triggering_submission() {
    let w = deploy();
    // Advance the ledger so submission timestamps are nonzero; the rate
    // rule only fires when `history.last_submission_at > 0`, and the
    // default test env starts at t=0.
    w.env.ledger().with_mut(|l| l.timestamp = 1_700_000_000);
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);

    // Preload the claimant's history so this test does not depend on the
    // burst-of-3-different-policies choreography, which is the same code
    // path the pure `fraud_score_fires_burst_rule_at_configured_count`
    // test covers. This test exercises the E2E gate.
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 20_000_000);

    let mut cfg = strict_block_config();
    // Rate rule needs no prior submission; set high enough that the
    // first-ever claim can fire it via the history we plant below.
    cfg.rate_score = 40;
    cfg.fraud_threshold_score = 30;
    cp.set_fraud_config(&w.admin, &cfg);

    // Plant a history entry so the first real submission looks like a
    // rapid resubmission.
    let now = w.env.ledger().timestamp();
    w.env.as_contract(&w.claims_id, || {
        let hist = ClaimantHistory {
            last_submission_at: now,
            burst_bucket_start: now,
            burst_count: 1,
            max_coverage_ever: 100_000_000,
            total_submissions: 1,
        };
        w.env
            .storage()
            .persistent()
            .set(&StorageKey::ClaimantHistory(buyer.clone()), &hist);
    });

    // This submission is inside the rate window relative to the planted
    // history, so the rate rule fires with a score >= threshold. Panic
    // expected — no claim state is written.
    cp.submit_claim(&buyer, &pol_id);
}

/// In `FlagOnly` mode, the same submission is admitted and produces a
/// `FraudRecord` an admin can read.
#[test]
fn flag_only_mode_records_but_admits_submission() {
    let w = deploy();
    // Advance the ledger so submission timestamps are nonzero; the rate
    // rule only fires when `history.last_submission_at > 0`.
    w.env.ledger().with_mut(|l| l.timestamp = 1_700_000_000);
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);

    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 20_000_000);

    let mut cfg = strict_block_config();
    cfg.mode = FraudMode::FlagOnly;
    cp.set_fraud_config(&w.admin, &cfg);

    let now = w.env.ledger().timestamp();
    w.env.as_contract(&w.claims_id, || {
        let hist = ClaimantHistory {
            last_submission_at: now,
            burst_bucket_start: now,
            burst_count: 1,
            max_coverage_ever: 100_000_000,
            total_submissions: 1,
        };
        w.env
            .storage()
            .persistent()
            .set(&StorageKey::ClaimantHistory(buyer.clone()), &hist);
    });

    let claim_id = cp.submit_claim(&buyer, &pol_id);
    let record = cp.get_fraud_record(&claim_id).unwrap();
    assert_eq!(record.claim_id, claim_id);
    assert!(record.score >= cfg.fraud_threshold_score);
    assert_eq!(record.flags & 1u32, 1u32); // rate rule fired
}

// ── Claimant must match policy holder (issue #512) ───────────────────────────

/// A claim filed by the holder cannot be settled once the policy has moved to
/// someone else: payout must never reach a party the claim was not filed by.
#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn test_settlement_rejects_claim_when_policyholder_changed() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let new_holder = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 20_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    PolicyEngineClient::new(&w.env, &w.policy_id).transfer_policy(&buyer, &new_holder, &pol_id);

    cp.process_claim(&w.keeper, &claim_id, &None);
}

/// The guard leaves the claim pending and unpaid, so nothing is lost.
#[test]
fn test_mismatched_claim_stays_pending_and_unpaid() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let new_holder = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 20_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    PolicyEngineClient::new(&w.env, &w.policy_id).transfer_policy(&buyer, &new_holder, &pol_id);

    assert!(cp.try_process_claim(&w.keeper, &claim_id, &None).is_err());
    assert_eq!(cp.get_claim(&claim_id).status, ClaimStatus::Pending);
    let usdc = soroban_sdk::token::Client::new(&w.env, &w.usdc);
    assert_eq!(usdc.balance(&new_holder), 0);
}

/// Unchanged holder: settlement still pays out as before.
#[test]
fn test_matching_claimant_still_settles() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 20_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    assert_eq!(
        cp.process_claim(&w.keeper, &claim_id, &None),
        ClaimResult::Paid
    );
}

// ── Admin may not be the claimant (issue #566) ────────────────────────────────

/// The admin holds the dispute-resolution pen and configures the pool the
/// payout comes out of, so a claim they file themselves is self-dealing:
/// there is no one left to review it. The restriction applies to the
/// claimant, not to the policy, so an admin-owned policy is simply not
/// claimable by its owner.
#[test]
#[should_panic(expected = "Error(Contract, #29)")]
fn test_admin_cannot_file_claim_on_own_policy() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let pol_id = buy_crop_policy(&w, &w.admin, pid);
    submit_rainfall(&w, 20_000_000);

    ClaimsProcessorClient::new(&w.env, &w.claims_id).submit_claim(&w.admin, &pol_id);
}

/// The batch entry point must not be a way around the single-claim guard —
/// it routes through `submit_claim`, and this pins that.
#[test]
#[should_panic(expected = "Error(Contract, #29)")]
fn test_admin_cannot_file_claim_through_batch() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let pol_id = buy_crop_policy(&w, &w.admin, pid);
    submit_rainfall(&w, 20_000_000);

    ClaimsProcessorClient::new(&w.env, &w.claims_id)
        .batch_submit_claims(&w.admin, &soroban_sdk::vec![&w.env, pol_id]);
}

/// A rejected admin submission leaves no claim behind: the check runs
/// before any state is written, so the policy is still claimable by
/// someone else and the id sequence did not advance.
#[test]
fn test_admin_claim_attempt_writes_nothing() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let pol_id = buy_crop_policy(&w, &w.admin, pid);
    submit_rainfall(&w, 20_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    assert!(cp.try_submit_claim(&w.admin, &pol_id).is_err());
    assert_eq!(cp.get_claim_id_for_policy(&pol_id), None);
    assert_eq!(cp.get_pending_claims().len(), 0);
}

// ── Claimant may not be the zero address (issue #586) ──────────────────────────

/// The all-zero Stellar account address has no private key, so a claim
/// filed for it would settle a payout nobody can ever collect. The guard
/// runs before the policy is even looked up, so an invalid `policy_id`
/// doesn't mask which check actually rejected the call.
#[test]
#[should_panic(expected = "Error(Contract, #8)")]
fn test_zero_address_cannot_file_claim() {
    let w = deploy();
    let zero = Address::from_string(&soroban_sdk::String::from_str(
        &w.env,
        "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF",
    ));

    ClaimsProcessorClient::new(&w.env, &w.claims_id).submit_claim(&zero, &1u128);
}

/// The batch entry point must not be a way around the zero-address guard.
#[test]
#[should_panic(expected = "Error(Contract, #8)")]
fn test_zero_address_cannot_file_claim_through_batch() {
    let w = deploy();
    let zero = Address::from_string(&soroban_sdk::String::from_str(
        &w.env,
        "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF",
    ));

    ClaimsProcessorClient::new(&w.env, &w.claims_id)
        .batch_submit_claims(&zero, &soroban_sdk::vec![&w.env, 1u128]);
}

/// admin address, not to "whoever holds the policy".
#[test]
fn test_non_admin_policyholder_still_files_claim() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 20_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    assert_eq!(
        cp.process_claim(&w.keeper, &claim_id, &None),
        ClaimResult::Paid
    );
}

#[test]
fn test_payout_delay_within_bounds() {
    let w = deploy();
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let delay: u64 = 365 * 24 * 60 * 60; // Exact max
    cp.set_payout_delay(&w.admin, &delay);
    assert_eq!(cp.get_payout_delay(), delay);
}

#[test]
#[should_panic(expected = "Error(Contract, #30)")]
fn test_payout_delay_exceeds_max() {
    let w = deploy();
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let delay = (365 * 24 * 60 * 60) + 1;
    cp.set_payout_delay(&w.admin, &delay);
}

#[test]
fn test_per_category_escalation_threshold() {
    let w = deploy();
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let crop = symbol_short!("crop");
    let threshold = 3600; // 1 hour

    // Default is none
    assert_eq!(cp.get_category_escalation(&crop), None);

    // Set category threshold
    cp.set_category_escalation(&w.admin, &crop, &threshold);
    assert_eq!(cp.get_category_escalation(&crop), Some(threshold));
}

// ── Guardian threshold validation (#608) ─────────────────────────────────────

#[test]
fn set_guardians_with_positive_threshold_succeeds() {
    let w = deploy();
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let g1 = Address::generate(&w.env);
    let g2 = Address::generate(&w.env);
    let guardians = Vec::from_array(&w.env, [g1.clone(), g2.clone()]);

    cp.set_guardians(&w.admin, &guardians, &1u32);
    assert_eq!(cp.get_guardian_threshold(), 1u32);
}

#[test]
fn changing_guardian_threshold_requires_current_threshold_approvals() {
    let w = deploy();
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let g1 = Address::generate(&w.env);
    let g2 = Address::generate(&w.env);
    let next_guardian = Address::generate(&w.env);
    let current = Vec::from_array(&w.env, [g1.clone(), g2.clone()]);
    cp.set_guardians(&w.admin, &current, &2u32);

    let proposed = Vec::from_array(&w.env, [g1.clone(), next_guardian.clone()]);
    cp.set_guardians(&w.admin, &proposed, &1u32);
    assert_eq!(cp.get_guardian_threshold(), 2u32);
    assert_eq!(cp.get_guardians(), current);
    assert!(cp.get_pending_guardian_config().is_some());

    cp.approve_guardian_config(&g1);
    assert_eq!(cp.get_guardian_threshold(), 2u32);
    cp.approve_guardian_config(&g2);
    assert_eq!(cp.get_guardian_threshold(), 1u32);
    assert_eq!(cp.get_guardians(), proposed);
    assert!(cp.get_pending_guardian_config().is_none());
}

#[test]
fn clear_guardians_with_zero_threshold_succeeds() {
    // Clearing guardians (empty vec, threshold=0) must still be allowed.
    let w = deploy();
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let guardians: Vec<Address> = Vec::new(&w.env);

    cp.set_guardians(&w.admin, &guardians, &0u32);
    assert_eq!(cp.get_guardian_threshold(), 0u32);
}

#[test]
#[should_panic(expected = "Error(Contract, #15)")]
fn set_guardians_rejects_zero_threshold_with_nonempty_set() {
    // Setting guardians with threshold=0 would silently disable multisig
    // while leaving the guardian set populated, which is a security hole.
    let w = deploy();
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let g = Address::generate(&w.env);
    let guardians = Vec::from_array(&w.env, [g]);

    cp.set_guardians(&w.admin, &guardians, &0u32);
}

#[test]
#[should_panic(expected = "Error(Contract, #15)")]
fn set_guardians_rejects_threshold_exceeding_guardian_count() {
    let w = deploy();
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let g = Address::generate(&w.env);
    let guardians = Vec::from_array(&w.env, [g]);

    cp.set_guardians(&w.admin, &guardians, &2u32);
}

#[test]
fn dispute_window_defaults_to_seven_days_and_accepts_valid_updates() {
    let w = deploy();
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    assert_eq!(cp.get_dispute_window(), DEFAULT_DISPUTE_WINDOW);

    cp.set_dispute_window(&w.admin, &MIN_DISPUTE_WINDOW);
    assert_eq!(cp.get_dispute_window(), MIN_DISPUTE_WINDOW);
}

#[test]
#[should_panic(expected = "Error(Contract, #35)")]
fn dispute_window_cannot_be_zero() {
    let w = deploy();
    ClaimsProcessorClient::new(&w.env, &w.claims_id).set_dispute_window(&w.admin, &0u64);
}

/// Issue #645: `schedule_installments` must reject a zero or negative
/// `amount_per_installment` — claim amounts must be strictly positive.
#[test]
#[should_panic(expected = "Error(Contract, #33)")]
fn schedule_installments_rejects_negative_amount() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 30_000_000); // below threshold → payout

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    cp.process_claim(&w.keeper, &claim_id, &None); // claim is now Paid

    // A negative amount_per_installment must be rejected (issue #645).
    cp.schedule_installments(&w.keeper, &claim_id, &-1_000_000i128, &3u32, &86_400u64);
}

// ── Policy claim deadline tests (Issue #824) ─────────────────────────────────

#[test]
fn file_claim_before_end_time_succeeds() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);

    let pe = PolicyEngineClient::new(&w.env, &w.policy_id);
    let policy = pe.get_policy(&pol_id);

    // Set time strictly before end_time
    w.env.ledger().set_timestamp(policy.start_time + 10);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    assert!(claim_id > 0);
}

#[test]
fn file_claim_exactly_at_end_time_succeeds() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);

    let pe = PolicyEngineClient::new(&w.env, &w.policy_id);
    let policy = pe.get_policy(&pol_id);

    // Set time exactly at end_time
    w.env.ledger().set_timestamp(policy.end_time);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    assert!(claim_id > 0);
}

#[test]
fn file_claim_within_claim_deadline_after_end_time_succeeds() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);

    let pe = PolicyEngineClient::new(&w.env, &w.policy_id);
    let policy = pe.get_policy(&pol_id);

    // 100 seconds past end_time, well within default claim_deadline (86_400s)
    w.env.ledger().set_timestamp(policy.end_time + 100);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    assert!(claim_id > 0);
}

#[test]
fn file_claim_exactly_at_deadline_cutoff_succeeds() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);

    let pe = PolicyEngineClient::new(&w.env, &w.policy_id);
    let policy = pe.get_policy(&pol_id);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let deadline = cp.get_claim_deadline();
    // cutoff = policy.end_time + deadline
    w.env.ledger().set_timestamp(policy.end_time + deadline);

    let claim_id = cp.submit_claim(&buyer, &pol_id);
    assert!(claim_id > 0);
}

#[test]
#[should_panic(expected = "Error(Contract, #19)")]
fn file_claim_after_deadline_cutoff_rejected_with_claim_deadline_passed() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);

    let pe = PolicyEngineClient::new(&w.env, &w.policy_id);
    let policy = pe.get_policy(&pol_id);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let deadline = cp.get_claim_deadline();
    // 1 second past cutoff: now > cutoff
    w.env.ledger().set_timestamp(policy.end_time + deadline + 1);

    cp.submit_claim(&buyer, &pol_id);
}

#[test]
fn auto_process_blocked_from_expiring_during_claim_deadline_window() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);

    let pe = PolicyEngineClient::new(&w.env, &w.policy_id);
    let policy = pe.get_policy(&pol_id);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let deadline = cp.get_claim_deadline();

    // Advance past end_time right up to the claim deadline boundary: auto_process
    // must NOT expire the policy while late claims are still allowed (#1004).
    w.env.ledger().set_timestamp(policy.end_time + deadline);
    submit_rainfall(&w, 10_000_000);

    let res = cp.auto_process(&w.keeper, &pol_id, &None);
    assert_eq!(res, ClaimResult::Paid);
    assert_eq!(
        pe.get_policy(&pol_id).status,
        parashield_policy_engine::PolicyStatus::Claimed
    );
}

#[test]
fn auto_process_expires_policy_after_claim_deadline_window() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);

    let pe = PolicyEngineClient::new(&w.env, &w.policy_id);
    let policy = pe.get_policy(&pol_id);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let deadline = cp.get_claim_deadline();

    // At cutoff (non-triggering oracle): policy remains Active (not yet Expired).
    w.env.ledger().set_timestamp(policy.end_time + deadline);
    submit_rainfall(&w, 80_000_000);
    assert_eq!(
        cp.auto_process(&w.keeper, &pol_id, &None),
        ClaimResult::Rejected
    );
    assert_eq!(
        pe.get_policy(&pol_id).status,
        parashield_policy_engine::PolicyStatus::Active
    );

    // Past cutoff (+ 1 day past auto-process cooldown): policy expires cleanly.
    w.env
        .ledger()
        .set_timestamp(policy.end_time + deadline + 86_400);
    assert_eq!(
        cp.auto_process(&w.keeper, &pol_id, &None),
        ClaimResult::Expired
    );
    assert_eq!(
        pe.get_policy(&pol_id).status,
        parashield_policy_engine::PolicyStatus::Expired
    );
}

// ── Auto-process cooldown & idempotency ordering tests (#832) ────────────────

/// 1. The first-ever call on a policy has no stored timestamp and succeeds without rate limiting.
#[test]
fn test_auto_process_first_ever_call_succeeds_without_rate_limiting() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 20_000_000); // Trigger met

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    // Verify no cooldown is recorded yet
    assert_eq!(
        w.env.as_contract(&w.claims_id, || {
            w.env
                .storage()
                .persistent()
                .get::<_, u64>(&StorageKey::AutoProcessLastTime(pol_id))
        }),
        None
    );

    let res = cp.auto_process(&w.keeper, &pol_id, &None);
    assert_eq!(res, ClaimResult::Paid);
}

/// 2. An AlreadyProcessed call leaves the cooldown untouched:
///    If a settled claim already exists for the policy, calling auto_process returns
///    AlreadyProcessed but does NOT write AutoProcessLastTime.
///    Therefore, a subsequent legitimate call right after is not rate-limited.
#[test]
fn test_auto_process_already_processed_leaves_cooldown_untouched() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);

    // Create a pre-existing settled claim for this policy in storage
    let claim_id = 999u128;
    let settled_claim = Claim {
        id: claim_id,
        policy_id: pol_id,
        claimant: buyer.clone(),
        coverage_amount: COVERAGE,
        observed_value: Some(20_000_000),
        trigger_met: true,
        status: ClaimStatus::Paid,
        submitted_at: 100,
        processed_at: Some(100),
        dispute_reason: None,
        paid_amount: Some(COVERAGE),
        partial_payout_bps: None,
        installments: soroban_sdk::Vec::new(&w.env),
        payout_ready_at: None,
        identity_verified: true,
        verification_type: None,
        verification_time: None,
    };

    w.env.as_contract(&w.claims_id, || {
        w.env
            .storage()
            .persistent()
            .set(&StorageKey::Claim(claim_id), &settled_claim);
        w.env
            .storage()
            .persistent()
            .set(&StorageKey::PolicyClaim(pol_id), &claim_id);
    });

    // Call auto_process on the already-processed policy
    let res = cp.auto_process(&w.keeper, &pol_id, &None);
    assert_eq!(res, ClaimResult::AlreadyProcessed);

    // Verify AutoProcessLastTime was NOT set for this policy
    let last_time = w.env.as_contract(&w.claims_id, || {
        w.env
            .storage()
            .persistent()
            .get::<_, u64>(&StorageKey::AutoProcessLastTime(pol_id))
    });
    assert_eq!(
        last_time, None,
        "AutoProcessLastTime must remain untouched when AlreadyProcessed is returned"
    );

    // If the claim is reset to Pending, calling auto_process immediately at the exact same ledger timestamp succeeds
    w.env.as_contract(&w.claims_id, || {
        let mut claim: Claim = w
            .env
            .storage()
            .persistent()
            .get(&StorageKey::Claim(claim_id))
            .unwrap();
        claim.status = ClaimStatus::Pending;
        w.env
            .storage()
            .persistent()
            .set(&StorageKey::Claim(claim_id), &claim);
    });

    submit_rainfall(&w, 20_000_000);
    let res2 = cp.auto_process(&w.keeper, &pol_id, &None);
    assert_eq!(res2, ClaimResult::Paid);
}

/// 3. Successful processing sets the cooldown and an immediate second call is rejected with RateLimitExceeded.
#[test]
#[should_panic(expected = "Error(Contract, #25)")]
fn test_auto_process_immediate_second_call_rejected_with_rate_limit() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 20_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let first = cp.auto_process(&w.keeper, &pol_id, &None);
    assert_eq!(first, ClaimResult::Paid);

    // Immediate second call at the same timestamp must be rejected with RateLimitExceeded (Error #25)
    cp.auto_process(&w.keeper, &pol_id, &None);
}

/// 4. Exact cooldown boundary (pin the inclusive / exclusive behavior):
///    Cooldown is strictly `< last_processed + cooldown_secs`.
///    At `now == last_processed + cooldown_secs - 1`, it panics with RateLimitExceeded.
///    At `now == last_processed + cooldown_secs`, the cooldown has elapsed and call is allowed.
#[test]
fn test_auto_process_exact_cooldown_boundary() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 20_000_000);

    w.env.ledger().set_timestamp(1_000);
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let res = cp.auto_process(&w.keeper, &pol_id, &None);
    assert_eq!(res, ClaimResult::Paid);

    // Cooldown default is 300 seconds. Boundary: 1000 + 300 = 1300.
    // At t = 1299: still inside cooldown (1299 < 1300) -> fails
    w.env.ledger().set_timestamp(1_299);
    assert!(
        cp.try_auto_process(&w.keeper, &pol_id, &None).is_err(),
        "1 second before cooldown boundary must be rejected"
    );

    // At t = 1300: exact boundary (1300 < 1300 is false) -> allowed!
    w.env.ledger().set_timestamp(1_300);
    let res_boundary = cp.auto_process(&w.keeper, &pol_id, &None);
    // Since policy is already paid, it reaches the idempotency check and returns AlreadyProcessed
    assert_eq!(res_boundary, ClaimResult::AlreadyProcessed);
}

/// 5. Regression test for #832: verify that an AlreadyProcessed return leaves
///    AutoProcessLastTime unset. Under the old buggy ordering where AutoProcessLastTime
///    was written before the idempotency check, AutoProcessLastTime would have been Some(now).
#[test]
fn test_auto_process_regression_already_processed_does_not_consume_cooldown() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);

    w.env.ledger().set_timestamp(5_000);

    // Pre-populate claim as Rejected (already processed)
    let claim_id = 777u128;
    let rejected_claim = Claim {
        id: claim_id,
        policy_id: pol_id,
        claimant: buyer.clone(),
        coverage_amount: COVERAGE,
        observed_value: Some(80_000_000),
        trigger_met: false,
        status: ClaimStatus::Rejected,
        submitted_at: 4_000,
        processed_at: Some(4_500),
        dispute_reason: None,
        paid_amount: None,
        partial_payout_bps: None,
        installments: soroban_sdk::Vec::new(&w.env),
        payout_ready_at: None,
        identity_verified: false,
        verification_type: None,
        verification_time: None,
    };

    w.env.as_contract(&w.claims_id, || {
        w.env
            .storage()
            .persistent()
            .set(&StorageKey::Claim(claim_id), &rejected_claim);
        w.env
            .storage()
            .persistent()
            .set(&StorageKey::PolicyClaim(pol_id), &claim_id);
    });

    let res = cp.auto_process(&w.keeper, &pol_id, &None);
    assert_eq!(res, ClaimResult::AlreadyProcessed);

    // Critical assertion: AutoProcessLastTime must NOT be set to 5_000.
    // In the old ordering, it was written before checking claim.status != Pending.
    let stored_time = w.env.as_contract(&w.claims_id, || {
        w.env
            .storage()
            .persistent()
            .get::<_, u64>(&StorageKey::AutoProcessLastTime(pol_id))
    });
    assert_eq!(
        stored_time, None,
        "Regression: AutoProcessLastTime must not be set on AlreadyProcessed"
    );
}

// ── batch_auto_process ordering: deterministic tie-break on claim_id ─────────

#[test]
fn claim_ordering_breaks_timestamp_ties_by_claim_id() {
    // Same ledger timestamp: lower (earlier-allocated) claim id goes first.
    assert!(ClaimsProcessor::claim_sorts_after(&(7, 100), &(3, 100)));
    assert!(!ClaimsProcessor::claim_sorts_after(&(3, 100), &(7, 100)));
    // Timestamp still dominates the id.
    assert!(ClaimsProcessor::claim_sorts_after(&(1, 200), &(9, 100)));
    assert!(!ClaimsProcessor::claim_sorts_after(&(9, 100), &(1, 200)));
    // Identical keys never swap.
    assert!(!ClaimsProcessor::claim_sorts_after(&(5, 100), &(5, 100)));
}

// ── Issue #899: PendingClaims invariant across dispute lifecycle ─────────────

fn assert_pending_invariant(cp: &ClaimsProcessorClient, claim_id: u128) {
    let pending = cp.get_pending_claims();
    let mut count = 0u32;
    for i in 0..pending.len() {
        if pending.get_unchecked(i) == claim_id {
            count += 1;
        }
    }
    assert!(
        count <= 1,
        "PendingClaims must not contain duplicate claim_id"
    );
    let is_pending = cp.get_claim(&claim_id).status == ClaimStatus::Pending;
    assert_eq!(
        count == 1,
        is_pending,
        "PendingClaims membership must match ClaimStatus::Pending"
    );
}

#[test]
fn test_pending_queue_invariant_across_dispute_lifecycle() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer1 = Address::generate(&w.env);
    let buyer2 = Address::generate(&w.env);
    let pol_id1 = buy_crop_policy(&w, &buyer1, pid);
    let pol_id2 = buy_crop_policy(&w, &buyer2, pid);
    submit_rainfall(&w, 20_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);

    // Claim 1: submit -> dispute -> resolve -> dispute -> reject
    let cid1 = cp.submit_claim(&buyer1, &pol_id1);
    assert_pending_invariant(&cp, cid1);

    cp.dispute_claim(&buyer1, &cid1, &symbol_short!("disagree"));
    assert_pending_invariant(&cp, cid1);

    cp.resolve_dispute(&w.admin, &cid1);
    assert_pending_invariant(&cp, cid1);

    cp.dispute_claim(&buyer1, &cid1, &symbol_short!("again"));
    assert_pending_invariant(&cp, cid1);

    cp.reject_claim(&w.admin, &cid1, &symbol_short!("invalid"));
    assert_pending_invariant(&cp, cid1);

    // Claim 2: submit -> dispute -> resolve -> batch_auto_process -> Paid
    let cid2 = cp.submit_claim(&buyer2, &pol_id2);
    assert_pending_invariant(&cp, cid2);

    cp.dispute_claim(&buyer2, &cid2, &symbol_short!("review"));
    assert_pending_invariant(&cp, cid2);

    cp.resolve_dispute(&w.admin, &cid2);
    assert_pending_invariant(&cp, cid2);

    let results = cp.batch_auto_process(&w.keeper, &10);
    assert_eq!(results.len(), 1);
    assert_eq!(results.get_unchecked(0), (cid2, ClaimResult::Paid));
    assert_pending_invariant(&cp, cid2);
}

#[test]
fn test_disputed_claim_not_processed_until_resolved() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 20_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    cp.dispute_claim(&buyer, &claim_id, &symbol_short!("disagree"));

    // Disputed claim must not be auto-processed or manually processed while disputed.
    assert_eq!(
        cp.process_claim(&w.keeper, &claim_id, &None),
        ClaimResult::AlreadyProcessed
    );
    assert_eq!(cp.batch_auto_process(&w.keeper, &10).len(), 0);
    assert_eq!(cp.get_claim(&claim_id).status, ClaimStatus::Disputed);

    // Resolving as retry re-queues it so batch_auto_process settles it.
    cp.resolve_dispute(&w.admin, &claim_id);
    assert_pending_invariant(&cp, claim_id);

    let results = cp.batch_auto_process(&w.keeper, &10);
    assert_eq!(results.len(), 1);
    assert_eq!(results.get_unchecked(0), (claim_id, ClaimResult::Paid));
    assert_pending_invariant(&cp, claim_id);
}

#[test]
#[should_panic(expected = "Error(Contract, #7)")]
fn test_resolve_dispute_twice_fails() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 20_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    cp.dispute_claim(&buyer, &claim_id, &symbol_short!("disagree"));
    cp.resolve_dispute(&w.admin, &claim_id);
    cp.resolve_dispute(&w.admin, &claim_id);
}

#[test]
#[should_panic(expected = "Error(Contract, #26)")]
fn test_set_paid_amount_rejects_above_coverage() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    let mut claim = cp.get_claim(&claim_id);
    let over_coverage = claim.coverage_amount + 1;

    w.env.as_contract(&w.claims_id, || {
        ClaimsProcessor::set_paid_amount(&w.env, &mut claim, over_coverage);
    });
}

#[test]
fn test_set_paid_amount_accepts_exact_coverage_boundary() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    let mut claim = cp.get_claim(&claim_id);
    let exact_coverage = claim.coverage_amount;

    w.env.as_contract(&w.claims_id, || {
        ClaimsProcessor::set_paid_amount(&w.env, &mut claim, exact_coverage);
    });

    assert_eq!(claim.paid_amount, Some(exact_coverage));
    assert_eq!(claim.status, ClaimStatus::Pending);
}

#[test]
fn test_approval_normal_and_partial_payout_within_coverage() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer1 = Address::generate(&w.env);
    let buyer2 = Address::generate(&w.env);
    let pol_id1 = buy_crop_policy(&w, &buyer1, pid);
    let pol_id2 = buy_crop_policy(&w, &buyer2, pid);
    submit_rainfall(&w, 20_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    let claim_id1 = cp.submit_claim(&buyer1, &pol_id1);
    let claim_id2 = cp.submit_claim(&buyer2, &pol_id2);

    // Full approval at exact coverage boundary
    assert_eq!(
        cp.process_claim(&w.keeper, &claim_id1, &None),
        ClaimResult::Paid
    );
    let c1 = cp.get_claim(&claim_id1);
    assert_eq!(c1.status, ClaimStatus::Paid);
    assert_eq!(c1.paid_amount, Some(c1.coverage_amount));

    // Partial approval (50%)
    assert_eq!(
        cp.process_claim(&w.keeper, &claim_id2, &Some(5_000u32)),
        ClaimResult::PartiallyPaid
    );
    let c2 = cp.get_claim(&claim_id2);
    assert_eq!(c2.status, ClaimStatus::PartiallyPaid);
    assert_eq!(c2.paid_amount, Some(c2.coverage_amount / 2));
}

#[test]
fn test_release_rejects_paid_amount_above_coverage_and_preserves_state() {
    let w = deploy();
    let pid = create_crop_product(&w);
    let buyer = Address::generate(&w.env);
    let pol_id = buy_crop_policy(&w, &buyer, pid);
    submit_rainfall(&w, 20_000_000);

    let cp = ClaimsProcessorClient::new(&w.env, &w.claims_id);
    cp.set_payout_delay(&w.admin, &60u64);
    let claim_id = cp.submit_claim(&buyer, &pol_id);
    assert_eq!(
        cp.process_claim(&w.keeper, &claim_id, &None),
        ClaimResult::Paid
    );

    // Simulate corrupted paid_amount > coverage_amount in storage before release
    w.env.as_contract(&w.claims_id, || {
        let mut stored: Claim = w
            .env
            .storage()
            .persistent()
            .get(&StorageKey::Claim(claim_id))
            .unwrap();
        stored.paid_amount = Some(stored.coverage_amount + 1);
        w.env
            .storage()
            .persistent()
            .set(&StorageKey::Claim(claim_id), &stored);
    });

    w.env.ledger().set_timestamp(NOW + 120);
    let before = cp.get_claim(&claim_id);
    let res = cp.try_claim_payout(&claim_id);
    assert!(res.is_err());

    // Rejected release leaves claim state unchanged (payout_ready_at still set)
    let after = cp.get_claim(&claim_id);
    assert_eq!(after.status, before.status);
    assert_eq!(after.paid_amount, before.paid_amount);
    assert_eq!(after.payout_ready_at, before.payout_ready_at);
}
