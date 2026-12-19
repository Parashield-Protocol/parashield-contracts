#![allow(clippy::inconsistent_digit_grouping)]
//! Extended integration tests for the Claims Processor.
//! Covers batch processing, edge cases, and cross-contract error propagation.
#![cfg(test)]

extern crate std;

use soroban_sdk::{
    testutils::{Address as _, Ledger as _},
    token, Address, Env,
};

use crate::{ClaimResult, ClaimsProcessor, ClaimsProcessorClient};
use parashield_oracle_verifier::{OracleVerifier, OracleVerifierClient};
use parashield_policy_engine::{
    CreateProductParams, PolicyEngine, PolicyEngineClient, TriggerComparison, TriggerType,
};
use parashield_risk_pool::{RiskPool, RiskPoolClient};

// ── helpers ───────────────────────────────────────────────────────────────────

use soroban_sdk::{symbol_short, Symbol};

fn weather() -> Symbol {
    symbol_short!("weather")
}

struct TestEnv {
    env: Env,
    oracle: Address,
    policy: Address,
    claims: Address,
    admin: Address,
    usdc: Address,
    oracle_node: Address,
}

fn full_setup() -> TestEnv {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let oracle_node = Address::generate(&env);

    let usdc_id = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    let oracle_id = env.register(OracleVerifier, ());
    let policy_id = env.register(PolicyEngine, ());
    let claims_id = env.register(ClaimsProcessor, ());
    let backstop = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    let treasury = Address::generate(&env);
    let pool_id = env.register(RiskPool, ());

    OracleVerifierClient::new(&env, &oracle_id).initialize(&admin);
    PolicyEngineClient::new(&env, &policy_id).initialize(&admin, &usdc_id, &oracle_id);

    // Initialize risk pool (will be reinitialized with correct addresses later)
    RiskPoolClient::new(&env, &pool_id).initialize(
        &admin,
        &usdc_id,
        &treasury,
        &backstop,
        &Symbol::new(&env, "crop"),
        &policy_id,
        &claims_id,
    );

    ClaimsProcessorClient::new(&env, &claims_id).initialize(
        &admin,
        &policy_id,
        &pool_id,
        &oracle_id,
        &604_800u64,
    );
    // Authorize admin as a keeper for tests
    ClaimsProcessorClient::new(&env, &claims_id).add_keeper(&admin, &admin);
    PolicyEngineClient::new(&env, &policy_id).set_claims_processor(&admin, &claims_id);
    // The integration tests drive settlement through the admin address.
    ClaimsProcessorClient::new(&env, &claims_id).add_keeper(&admin, &admin);

    TestEnv {
        env,
        oracle: oracle_id,
        policy: policy_id,
        claims: claims_id,
        admin,
        usdc: usdc_id,
        oracle_node,
    }
}

fn create_drought_product(te: &TestEnv) -> u128 {
    PolicyEngineClient::new(&te.env, &te.policy).create_product(
        &te.admin,
        &CreateProductParams {
            name: soroban_sdk::String::from_str(&te.env, "drght"),
            category: symbol_short!("crop"),
            oracle_key: symbol_short!("kis2606"),
            expected_token: te.usdc.clone(),
            trigger_type: TriggerType::Threshold,
            oracle_data_type: weather(),
            trigger_threshold: 500_000_000i128,
            trigger_comparison: TriggerComparison::LessThan,
            coverage_min: 1_000_0000000i128,
            coverage_max: 100_000_0000000i128,
            premium_rate_bps: 300u32,
            max_duration_days: 180u32,
        },
    )
}

// ── batch_auto_process tests ──────────────────────────────────────────────────

#[test]
fn guardian_upgrade_requires_unique_approvals_and_can_be_cancelled() {
    let world = full_setup();
    let client = ClaimsProcessorClient::new(&world.env, &world.claims);
    let guardian_one = Address::generate(&world.env);
    let guardian_two = Address::generate(&world.env);
    let guardians = soroban_sdk::vec![&world.env, guardian_one.clone(), guardian_two];
    client.set_guardians(&world.admin, &guardians, &2);

    let wasm_hash = soroban_sdk::BytesN::from_array(&world.env, &[7u8; 32]);
    client.upgrade(&world.admin, &wasm_hash, &2);
    assert_eq!(client.get_pending_upgrade().unwrap().approvals.len(), 0);

    client.approve_upgrade(&guardian_one, &wasm_hash);
    assert_eq!(client.get_pending_upgrade().unwrap().approvals.len(), 1);
    assert!(client
        .try_approve_upgrade(&guardian_one, &wasm_hash)
        .is_err());

    client.cancel_pending_upgrade(&world.admin);
    assert!(client.get_pending_upgrade().is_none());
}

#[test]
fn batch_processes_multiple_pending_claims() {
    let te = full_setup();
    let claims_client = ClaimsProcessorClient::new(&te.env, &te.claims);
    let policy_client = PolicyEngineClient::new(&te.env, &te.policy);
    let oracle_client = OracleVerifierClient::new(&te.env, &te.oracle);

    let prod_id = create_drought_product(&te);

    oracle_client.add_oracle(&te.admin, &te.oracle_node, &weather(), &90u32);
    oracle_client.submit_data(
        &te.oracle_node,
        &weather(),
        &soroban_sdk::String::from_str(&te.env, "kis2606"),
        &30_000_000i128,
        &95u32,
        &te.env.ledger().timestamp(),
    );

    let farmer1 = Address::generate(&te.env);
    let farmer2 = Address::generate(&te.env);
    token::StellarAssetClient::new(&te.env, &te.usdc).mint(&farmer1, &10_000_0000000i128);
    token::StellarAssetClient::new(&te.env, &te.usdc).mint(&farmer2, &10_000_0000000i128);
    token::StellarAssetClient::new(&te.env, &te.usdc).mint(&te.policy, &1_000_000_0000000i128);

    let p1 = policy_client.buy_policy(
        &farmer1,
        &prod_id,
        &1_000_0000000i128,
        &30u32,
        &symbol_short!("kis2606"),
        &te.usdc,
    );
    let p2 = policy_client.buy_policy(
        &farmer2,
        &prod_id,
        &2_000_0000000i128,
        &30u32,
        &symbol_short!("kis2606"),
        &te.usdc,
    );

    claims_client.submit_claim(&farmer1, &p1);
    claims_client.submit_claim(&farmer2, &p2);

    let results = claims_client.batch_auto_process(&te.admin, &10u32);
    assert_eq!(results.len(), 2);
    // Both should trigger (rainfall 30mm < 50mm threshold)
    for i in 0..results.len() {
        let (_cid, result) = results.get_unchecked(i);
        assert_eq!(result, ClaimResult::Paid);
    }
}

#[test]
fn batch_skips_non_pending_claims() {
    let te = full_setup();
    let claims_client = ClaimsProcessorClient::new(&te.env, &te.claims);
    let policy_client = PolicyEngineClient::new(&te.env, &te.policy);
    let oracle_client = OracleVerifierClient::new(&te.env, &te.oracle);

    let prod_id = create_drought_product(&te);

    oracle_client.add_oracle(&te.admin, &te.oracle_node, &weather(), &90u32);
    oracle_client.submit_data(
        &te.oracle_node,
        &weather(),
        &soroban_sdk::String::from_str(&te.env, "kis2606"),
        &30_000_000i128,
        &95u32,
        &te.env.ledger().timestamp(),
    );

    let farmer = Address::generate(&te.env);
    token::StellarAssetClient::new(&te.env, &te.usdc).mint(&farmer, &10_000_0000000i128);
    token::StellarAssetClient::new(&te.env, &te.usdc).mint(&te.policy, &1_000_000_0000000i128);

    let p1 = policy_client.buy_policy(
        &farmer,
        &prod_id,
        &1_000_0000000i128,
        &30u32,
        &symbol_short!("kis2606"),
        &te.usdc,
    );
    let _claim_id = claims_client.submit_claim(&farmer, &p1);
    // Process it once
    claims_client.auto_process(&te.admin, &p1, &None);
    // Batch with limit=10 should return 0 results (already processed)
    let results = claims_client.batch_auto_process(&te.admin, &10u32);
    assert_eq!(results.len(), 0);
}

// ── Oracle staleness rejection (Issue #3) ─────────────────────────────────────

/// auto_process must not settle when oracle data is older than the staleness
/// threshold. The claim is queued for retry (issue #521) instead of reverting.
#[test]
fn test_stale_oracle_data_rejected() {
    let te = full_setup();
    let claims_client = ClaimsProcessorClient::new(&te.env, &te.claims);
    let policy_client = PolicyEngineClient::new(&te.env, &te.policy);
    let oracle_client = OracleVerifierClient::new(&te.env, &te.oracle);

    let prod_id = create_drought_product(&te);

    oracle_client.add_oracle(&te.admin, &te.oracle_node, &weather(), &90u32);

    // Submit oracle data with an old timestamp (well within a recognisable epoch)
    let data_ts: u64 = 1_000_000;
    oracle_client.submit_data(
        &te.oracle_node,
        &weather(),
        &soroban_sdk::String::from_str(&te.env, "kis2606"),
        &30_000_000i128,
        &95u32,
        &data_ts,
    );

    let farmer = Address::generate(&te.env);
    token::StellarAssetClient::new(&te.env, &te.usdc).mint(&farmer, &10_000_0000000i128);
    token::StellarAssetClient::new(&te.env, &te.usdc).mint(&te.policy, &1_000_000_0000000i128);

    let pol_id = policy_client.buy_policy(
        &farmer,
        &prod_id,
        &1_000_0000000i128,
        &30u32,
        &symbol_short!("kis2606"),
        &te.usdc,
    );

    // Advance ledger to more than staleness_threshold (604_800 s) past the data timestamp
    let stale_now = data_ts + 604_800 + 1;
    te.env.ledger().with_mut(|l| l.timestamp = stale_now);

    // Stale data is refused by oracle-verifier; the claim is queued, not settled.
    let result = claims_client.auto_process(&te.admin, &pol_id, &None);
    assert_eq!(result, ClaimResult::OracleUnavailable);
    let pending = claims_client.get_pending_claims();
    assert_eq!(pending.len(), 1);
    let claim = claims_client.get_claim(&pending.get(0).unwrap());
    assert_eq!(claim.status, crate::ClaimStatus::Pending);
    assert!(claim.processed_at.is_none());
}

/// Issue #521: with no oracle data available at all, processing does not revert;
/// the claim stays pending and settles once the oracle has fresh data.
#[test]
fn test_oracle_unavailable_queues_claim_then_retries() {
    let te = full_setup();
    let claims_client = ClaimsProcessorClient::new(&te.env, &te.claims);
    let policy_client = PolicyEngineClient::new(&te.env, &te.policy);
    let oracle_client = OracleVerifierClient::new(&te.env, &te.oracle);

    let prod_id = create_drought_product(&te);
    oracle_client.add_oracle(&te.admin, &te.oracle_node, &weather(), &90u32);

    let farmer = Address::generate(&te.env);
    token::StellarAssetClient::new(&te.env, &te.usdc).mint(&farmer, &10_000_0000000i128);
    token::StellarAssetClient::new(&te.env, &te.usdc).mint(&te.policy, &1_000_000_0000000i128);
    let pol_id = policy_client.buy_policy(
        &farmer,
        &prod_id,
        &1_000_0000000i128,
        &30u32,
        &symbol_short!("kis2606"),
        &te.usdc,
    );

    // Oracle has never received data: verification errors, claim is queued.
    let first = claims_client.auto_process(&te.admin, &pol_id, &None);
    assert_eq!(first, ClaimResult::OracleUnavailable);
    assert_eq!(claims_client.get_pending_claims().len(), 1);

    // Oracle recovers: the same claim is retried and settled.
    oracle_client.submit_data(
        &te.oracle_node,
        &weather(),
        &soroban_sdk::String::from_str(&te.env, "kis2606"),
        &30_000_000i128,
        &95u32,
        &te.env.ledger().timestamp(),
    );
    let second = claims_client.auto_process(&te.admin, &pol_id, &None);
    assert_ne!(second, ClaimResult::OracleUnavailable);
    assert_eq!(claims_client.get_pending_claims().len(), 0);
}

/// auto_process succeeds when oracle data is within the staleness threshold.
#[test]
fn test_fresh_oracle_data_accepted() {
    let te = full_setup();
    let claims_client = ClaimsProcessorClient::new(&te.env, &te.claims);
    let policy_client = PolicyEngineClient::new(&te.env, &te.policy);
    let oracle_client = OracleVerifierClient::new(&te.env, &te.oracle);

    let prod_id = create_drought_product(&te);

    oracle_client.add_oracle(&te.admin, &te.oracle_node, &weather(), &90u32);

    // Submit oracle data at timestamp 1_000_000
    let data_ts: u64 = 1_000_000;
    te.env.ledger().with_mut(|l| l.timestamp = data_ts);
    oracle_client.submit_data(
        &te.oracle_node,
        &weather(),
        &soroban_sdk::String::from_str(&te.env, "kis2606"),
        &30_000_000i128,
        &95u32,
        &data_ts,
    );

    let farmer = Address::generate(&te.env);
    token::StellarAssetClient::new(&te.env, &te.usdc).mint(&farmer, &10_000_0000000i128);
    token::StellarAssetClient::new(&te.env, &te.usdc).mint(&te.policy, &1_000_000_0000000i128);

    let pol_id = policy_client.buy_policy(
        &farmer,
        &prod_id,
        &1_000_0000000i128,
        &30u32,
        &symbol_short!("kis2606"),
        &te.usdc,
    );

    // Set ledger to within the staleness threshold (data is fresh)
    let fresh_now = data_ts + 3_600; // 1 hour after data timestamp
    te.env.ledger().with_mut(|l| l.timestamp = fresh_now);

    // Should succeed and pay out (30mm < 500mm threshold triggers drought product)
    let result = claims_client.auto_process(&te.admin, &pol_id, &None);
    assert_eq!(result, ClaimResult::Paid);
}

#[test]
fn test_equal_comparison() {
    let te = full_setup();
    let claims_client = ClaimsProcessorClient::new(&te.env, &te.claims);
    let policy_client = PolicyEngineClient::new(&te.env, &te.policy);
    let oracle_client = OracleVerifierClient::new(&te.env, &te.oracle);

    let prod_id = policy_client.create_product(
        &te.admin,
        &CreateProductParams {
            name: soroban_sdk::String::from_str(&te.env, "equal"),
            category: symbol_short!("flight"),
            oracle_key: symbol_short!("flight1"),
            expected_token: te.usdc.clone(),
            trigger_type: TriggerType::Threshold,
            oracle_data_type: weather(),
            trigger_threshold: 100_000_000i128,
            trigger_comparison: TriggerComparison::Equal,
            coverage_min: 1_000_0000000i128,
            coverage_max: 100_000_0000000i128,
            premium_rate_bps: 300u32,
            max_duration_days: 180u32,
        },
    );

    oracle_client.add_oracle(&te.admin, &te.oracle_node, &weather(), &90u32);
    let data_ts: u64 = 1_000_000;
    te.env.ledger().with_mut(|l| l.timestamp = data_ts);
    oracle_client.submit_data(
        &te.oracle_node,
        &weather(),
        &soroban_sdk::String::from_str(&te.env, "flight1"),
        &100_000_000i128,
        &95u32,
        &data_ts,
    );

    let farmer = Address::generate(&te.env);
    token::StellarAssetClient::new(&te.env, &te.usdc).mint(&farmer, &10_000_0000000i128);
    token::StellarAssetClient::new(&te.env, &te.usdc).mint(&te.policy, &1_000_000_0000000i128);

    let pol_id = policy_client.buy_policy(
        &farmer,
        &prod_id,
        &1_000_0000000i128,
        &30u32,
        &symbol_short!("flight1"),
        &te.usdc,
    );

    let fresh_now = data_ts + 3_600;
    te.env.ledger().with_mut(|l| l.timestamp = fresh_now);

    let result = claims_client.auto_process(&te.admin, &pol_id, &None);
    assert_eq!(result, ClaimResult::Paid);
}

/// Disputing a pending claim must drop it from the PendingClaims queue so the
/// queue cannot grow without bound with stuck entries.
#[test]
fn dispute_removes_claim_from_pending_queue() {
    let te = full_setup();
    let claims_client = ClaimsProcessorClient::new(&te.env, &te.claims);
    let policy_client = PolicyEngineClient::new(&te.env, &te.policy);

    let prod_id = create_drought_product(&te);

    let farmer = Address::generate(&te.env);
    token::StellarAssetClient::new(&te.env, &te.usdc).mint(&farmer, &10_000_0000000i128);
    token::StellarAssetClient::new(&te.env, &te.usdc).mint(&te.policy, &1_000_000_0000000i128);

    let pol_id = policy_client.buy_policy(
        &farmer,
        &prod_id,
        &1_000_0000000i128,
        &30u32,
        &symbol_short!("kis2606"),
        &te.usdc,
    );

    // Submit enqueues the claim.
    let claim_id = claims_client.submit_claim(&farmer, &pol_id);
    assert_eq!(claims_client.get_pending_claims().len(), 1);

    // Disputing it must remove it from the pending queue.
    claims_client.dispute_claim(&farmer, &claim_id, &symbol_short!("baddata"));
    assert_eq!(
        claims_client.get_pending_claims().len(),
        0,
        "disputed claim must leave the pending queue",
    );
}
