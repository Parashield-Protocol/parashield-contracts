#![cfg(test)]

// Tests that effective_bps is clamped to 10 000 when partial_payout_bps > 10 000.
// Passing Some(20_000) must result in a full payout equal to the coverage amount.

use parashield_claims_processor::{ClaimResult, ClaimStatus, ClaimsProcessor, ClaimsProcessorClient};
use parashield_oracle_verifier::{OracleVerifier, OracleVerifierClient};
use parashield_policy_engine::{
    CreateProductParams, PolicyEngine, PolicyEngineClient, TriggerComparison, TriggerType,
};
use parashield_risk_pool::{RiskPool, RiskPoolClient};
use soroban_sdk::{
    symbol_short,
    testutils::{Address as _, Ledger},
    token::{self, StellarAssetClient},
    Address, Env, Symbol,
};

const NOW: u64 = 1_748_736_000;

struct W {
    env: Env,
    admin: Address,
    lp: Address,
    oracle_node: Address,
    usdc: Address,
    oracle: Address,
    policy: Address,
    pool: Address,
    claims: Address,
}

fn setup() -> W {
    let env = Env::default();
    env.mock_all_auths();
    env.cost_estimate().budget().reset_unlimited();
    env.ledger().set_timestamp(NOW);

    let admin = Address::generate(&env);
    let lp = Address::generate(&env);
    let oracle_node = Address::generate(&env);

    let usdc = env.register_stellar_asset_contract_v2(admin.clone()).address();
    let backstop = env.register_stellar_asset_contract_v2(admin.clone()).address();
    let treasury = Address::generate(&env);

    let oracle_id = env.register(OracleVerifier, ());
    let policy_id = env.register(PolicyEngine, ());
    let pool_id = env.register(RiskPool, ());
    let claims_id = env.register(ClaimsProcessor, ());

    OracleVerifierClient::new(&env, &oracle_id).initialize(&admin);
    OracleVerifierClient::new(&env, &oracle_id).add_oracle(
        &admin,
        &oracle_node,
        &symbol_short!("weather"),
        &90u32,
    );

    RiskPoolClient::new(&env, &pool_id).initialize(
        &admin,
        &usdc,
        &treasury,
        &backstop,
        &Symbol::new(&env, "crop"),
        &policy_id,
        &claims_id,
    );

    // initialize validates the token with a 1-stroop self-transfer; mint first.
    StellarAssetClient::new(&env, &usdc).mint(&policy_id, &1i128);
    PolicyEngineClient::new(&env, &policy_id).initialize(&admin, &usdc, &oracle_id);

    ClaimsProcessorClient::new(&env, &claims_id).initialize(
        &admin,
        &policy_id,
        &pool_id,
        &oracle_id,
        &604_800u64,
    );
    ClaimsProcessorClient::new(&env, &claims_id).add_keeper(&admin, &admin);
    ClaimsProcessorClient::new(&env, &claims_id).register_claim_type(&admin, &symbol_short!("crop"));
    PolicyEngineClient::new(&env, &policy_id).set_claims_processor(&admin, &claims_id);

    W { env, admin, lp, oracle_node, usdc, oracle: oracle_id, policy: policy_id, pool: pool_id, claims: claims_id }
}

#[test]
fn bps_above_10000_clamps_to_full_payout() {
    let w = setup();
    let claims_client = ClaimsProcessorClient::new(&w.env, &w.claims);
    let policy_client = PolicyEngineClient::new(&w.env, &w.policy);
    let oracle_client = OracleVerifierClient::new(&w.env, &w.oracle);
    let pool_client = RiskPoolClient::new(&w.env, &w.pool);
    let usdc_mint = StellarAssetClient::new(&w.env, &w.usdc);

    let coverage = 10_000_000_000i128;

    let prod_id = policy_client.create_product(
        &w.admin,
        &CreateProductParams {
            name: soroban_sdk::String::from_str(&w.env, "drght2"),
            category: symbol_short!("crop"),
            oracle_key: symbol_short!("kis2606"),
            expected_token: w.usdc.clone(),
            trigger_type: TriggerType::Threshold,
            oracle_data_type: symbol_short!("weather"),
            trigger_threshold: 500_000_000i128,
            trigger_comparison: TriggerComparison::LessThan,
            coverage_min: 1_000_000_000i128,
            coverage_max: 100_000_000_000i128,
            premium_rate_bps: 300u32,
            max_duration_days: 180u32,
        },
    );

    // Submit a reading that fires the trigger (30M < 500M threshold).
    oracle_client.submit_data(
        &w.oracle_node,
        &symbol_short!("weather"),
        &soroban_sdk::String::from_str(&w.env, "kis2606"),
        &30_000_000i128,
        &95u32,
        &NOW,
    );

    let farmer = Address::generate(&w.env);
    usdc_mint.mint(&w.lp, &100_000_000_000i128);
    pool_client.deposit(&w.lp, &100_000_000_000i128, &0i128, &false);
    usdc_mint.mint(&w.policy, &100_000_000_000i128);
    usdc_mint.mint(&farmer, &1_000_000_000_000i128);

    let policy_id = policy_client.buy_policy(
        &farmer,
        &prod_id,
        &coverage,
        &30u32,
        &symbol_short!("kis2606"),
        &w.usdc,
    );

    pool_client.lock_for_policy(&w.admin, &policy_id, &coverage);

    let claim_id = claims_client.submit_claim(&farmer, &policy_id);

    // 20_000 bps is above the 10_000 ceiling — must clamp to 10_000 and pay full coverage.
    let result = claims_client.process_claim(&w.admin, &claim_id, &Some(20_000u32));
    assert_eq!(result, ClaimResult::Paid);

    let claim = claims_client.get_claim(&claim_id);
    assert_eq!(claim.status, ClaimStatus::Paid);
    assert_eq!(claim.paid_amount, Some(coverage));
    assert_eq!(claim.partial_payout_bps, Some(10_000u32));
}
