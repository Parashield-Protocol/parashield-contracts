//! Issue #982: batch oracle verification is bounded, and the largest allowed
//! batch fits the network's per-transaction limits in the worst case.
#![cfg(test)]

use parashield_claims_processor::{
    ClaimResult, ClaimsProcessor, ClaimsProcessorClient, Error as ClaimsError,
};
use parashield_common::MAX_ORACLE_VERIFY_BATCH;
use parashield_oracle_verifier::{
    Error as OracleError, OracleReadingQuery, OracleVerifier, OracleVerifierClient,
    TriggerComparison as OracleComparison, TriggerCondition, MAX_ORACLES_PER_DATA_TYPE,
};
use parashield_policy_engine::{
    CreateProductParams, PolicyEngine, PolicyEngineClient, TriggerComparison, TriggerType,
};
use parashield_risk_pool::{RiskPool, RiskPoolClient};
use soroban_sdk::{
    symbol_short,
    testutils::{Address as _, Ledger},
    token, Address, Env, String, Symbol, Vec,
};

// Stellar mainnet per-transaction limits, read from the live network config
// (`stellar network settings --network mainnet`) on 2026-12-18.
const TX_MAX_INSTRUCTIONS: i64 = 400_000_000;
const TX_MEMORY_LIMIT: i64 = 41_943_040;
const TX_MAX_ENTRIES: u32 = 200;
const TX_MAX_WRITE_BYTES: u32 = 132_096;
const TX_MAX_EVENT_BYTES: u32 = 16_384;

const NOW: u64 = 1_748_736_000;

struct World {
    env: Env,
    admin: Address,
    usdc: Address,
    oracle: OracleVerifierClient<'static>,
    policy: PolicyEngineClient<'static>,
    claims: ClaimsProcessorClient<'static>,
    pool: RiskPoolClient<'static>,
}

fn setup() -> World {
    let env = Env::default();
    env.mock_all_auths();
    env.cost_estimate().budget().reset_unlimited();
    env.ledger().set_timestamp(NOW);

    let admin = Address::generate(&env);
    let usdc = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    let backstop = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    let oracle_id = env.register(OracleVerifier, ());
    let policy_id = env.register(PolicyEngine, ());
    let claims_id = env.register(ClaimsProcessor, ());
    let pool_id = env.register(RiskPool, ());

    let oracle = OracleVerifierClient::new(&env, &oracle_id);
    let policy = PolicyEngineClient::new(&env, &policy_id);
    let claims = ClaimsProcessorClient::new(&env, &claims_id);

    oracle.initialize(&admin);
    // `initialize` probes the token with a 1-stroop self-transfer.
    token::StellarAssetClient::new(&env, &usdc).mint(&policy_id, &1);
    policy.initialize(&admin, &usdc, &oracle_id);
    let pool = RiskPoolClient::new(&env, &pool_id);
    pool.initialize(
        &admin,
        &usdc,
        &Address::generate(&env),
        &backstop,
        &symbol_short!("crop"),
        &policy_id,
        &claims_id,
    );
    claims.initialize(&admin, &policy_id, &pool_id, &oracle_id, &604_800);
    claims.add_keeper(&admin, &admin);
    claims.register_claim_type(&admin, &symbol_short!("crop"));
    policy.set_claims_processor(&admin, &claims_id);

    World {
        env,
        admin,
        usdc,
        oracle,
        policy,
        claims,
        pool,
    }
}

/// Worst case: every reading is on its own data type (nothing shared in the
/// footprint), every data type has the maximum number of oracles, and every
/// data type (32 bytes) and key (64 bytes) is as long as allowed.
fn worst_case_queries(w: &World, count: u32) -> Vec<OracleReadingQuery> {
    let mut queries = Vec::new(&w.env);
    for n in 0..count {
        let data_type = Symbol::new(&w.env, &format!("data_type_padded_to_32_bytes_{n:03}"));
        let key = String::from_str(&w.env, &format!("{n:0>64}"));
        for _ in 0..MAX_ORACLES_PER_DATA_TYPE {
            let node = Address::generate(&w.env);
            w.oracle.add_oracle(&w.admin, &node, &data_type, &100);
            w.oracle
                .submit_data(&node, &data_type, &key, &120, &100, &NOW);
        }
        queries.push_back(OracleReadingQuery {
            data_type: data_type.clone(),
            key: key.clone(),
            condition: TriggerCondition {
                data_type,
                key,
                threshold: 100,
                comparison: OracleComparison::GreaterThan,
                tolerance: 0,
            },
            staleness_threshold: 3600,
        });
    }
    queries
}

fn submit_claim(w: &World) -> u128 {
    let key = symbol_short!("kis2606");
    let product_id = w.policy.create_product(
        &w.admin,
        &CreateProductParams {
            name: String::from_str(&w.env, "drought"),
            category: symbol_short!("crop"),
            oracle_key: key.clone(),
            expected_token: w.usdc.clone(),
            trigger_type: TriggerType::Threshold,
            oracle_data_type: symbol_short!("weather"),
            trigger_threshold: 500_000_000,
            trigger_comparison: TriggerComparison::LessThan,
            coverage_min: 10_000_000_000,
            coverage_max: 1_000_000_000_000,
            premium_rate_bps: 300,
            max_duration_days: 180,
        },
    );
    let farmer = Address::generate(&w.env);
    let usdc = token::StellarAssetClient::new(&w.env, &w.usdc);
    usdc.mint(&farmer, &100_000_000_000);
    usdc.mint(&w.policy.address, &10_000_000_000_000);
    let policy_id = w
        .policy
        .buy_policy(&farmer, &product_id, &10_000_000_000, &30, &key, &w.usdc);

    let lp = Address::generate(&w.env);
    usdc.mint(&lp, &100_000_000_000);
    w.pool.deposit(&lp, &100_000_000_000, &0, &false);
    w.pool
        .lock_for_policy(&w.admin, &policy_id, &10_000_000_000);

    w.claims.submit_claim(&farmer, &policy_id)
}

/// Runs the whole settlement, not just the verification, because claim and
/// token events share the same transaction budget.
#[test]
fn max_batch_claim_settlement_fits_network_limits() {
    let w = setup();
    let claim_id = submit_claim(&w);
    let queries = worst_case_queries(&w, MAX_ORACLE_VERIFY_BATCH);

    w.env.cost_estimate().budget().reset_unlimited();
    let result = w
        .claims
        .process_multi_reading_claim(&w.admin, &claim_id, &queries, &true, &None);
    let used = w.env.cost_estimate().resources();
    println!("max batch settlement: {used:?}");
    assert_eq!(result, ClaimResult::Paid);

    assert!(used.contract_events_size_bytes <= TX_MAX_EVENT_BYTES);
    assert!(used.write_entries <= TX_MAX_ENTRIES);
    assert!(used.read_entries <= TX_MAX_ENTRIES);
    assert!(used.write_bytes <= TX_MAX_WRITE_BYTES);
    // Contracts run natively here, so Wasm execution is not metered. Demand a
    // 2x margin on CPU and memory to leave room for it.
    assert!(used.instructions * 2 <= TX_MAX_INSTRUCTIONS);
    assert!(used.mem_bytes * 2 <= TX_MEMORY_LIMIT);
}

#[test]
fn oversized_batch_is_rejected_by_every_entry_point() {
    let w = setup();
    let claim_id = submit_claim(&w);
    let queries = worst_case_queries(&w, MAX_ORACLE_VERIFY_BATCH + 1);

    assert_eq!(
        w.oracle.try_batch_verify_fresh(&queries),
        Err(Ok(OracleError::BatchTooLarge.into()))
    );
    assert_eq!(
        w.claims.try_batch_verify_oracle_readings(&queries),
        Err(Ok(ClaimsError::BatchTooLarge.into()))
    );
    assert_eq!(
        w.claims.try_verify_readings_individual(&queries),
        Err(Ok(ClaimsError::BatchTooLarge.into()))
    );
    assert_eq!(
        w.claims
            .try_process_multi_reading_claim(&w.admin, &claim_id, &queries, &true, &None),
        Err(Ok(ClaimsError::BatchTooLarge.into()))
    );
}
