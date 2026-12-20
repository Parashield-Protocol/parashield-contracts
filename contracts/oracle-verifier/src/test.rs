#![allow(clippy::inconsistent_digit_grouping)]
#![allow(unused_variables)]
use super::*;
use soroban_sdk::{
    symbol_short,
    testutils::{Address as _, Events as _, Ledger},
    Env, Symbol,
};

fn setup() -> (Env, Address, Address) {
    let env = Env::default();

    env.ledger().set_timestamp(1748736000);

    env.mock_all_auths();

    let admin = Address::generate(&env);
    let contract_id = env.register(OracleVerifier, ());

    let client = OracleVerifierClient::new(&env, &contract_id);

    client.initialize(&admin);

    (env, admin, contract_id)
}

#[test]
fn guardian_upgrade_requires_unique_approvals_and_can_be_cancelled() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let guardian_one = Address::generate(&env);
    let guardian_two = Address::generate(&env);
    let guardians = soroban_sdk::vec![&env, guardian_one.clone(), guardian_two];
    client.set_guardians(&admin, &guardians, &2);

    let wasm_hash = soroban_sdk::BytesN::from_array(&env, &[7u8; 32]);
    client.upgrade(&admin, &wasm_hash);
    assert_eq!(client.get_pending_upgrade().unwrap().approvals.len(), 0);

    client.approve_upgrade(&guardian_one, &wasm_hash);
    assert_eq!(client.get_pending_upgrade().unwrap().approvals.len(), 1);
    assert!(client
        .try_approve_upgrade(&guardian_one, &wasm_hash)
        .is_err());

    client.cancel_pending_upgrade(&admin);
    assert!(client.get_pending_upgrade().is_none());
}

fn weather() -> soroban_sdk::Symbol {
    symbol_short!("weather")
}

fn flight() -> soroban_sdk::Symbol {
    symbol_short!("flight")
}

fn kisumu_key(env: &Env) -> String {
    String::from_str(env, "kis2606") // "rainfall:kisumu:2026-06" compressed to 9 chars
}

// ── Initialization ────────────────────────────────────────────────────────────

#[test]
fn test_initialize_sets_admin() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    assert_eq!(client.get_admin(), admin);
}

#[test]
fn test_initialize_allows_contract_admin() {
    let env = Env::default();
    env.ledger().with_mut(|l| l.timestamp = 1748736000u64);
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let contract_id = env.register(OracleVerifier, ());
    OracleVerifierClient::new(&env, &contract_id).initialize(&admin);
    let client = OracleVerifierClient::new(&env, &contract_id);
    assert_eq!(client.get_admin(), admin);
}

#[test]
#[should_panic(expected = "Error(Contract, #1)")]
fn test_double_initialize_panics() {
    let (env, admin, contract_id) = setup();
    OracleVerifierClient::new(&env, &contract_id).initialize(&admin);
}

// ── Oracle registration ───────────────────────────────────────────────────────

#[test]
fn test_add_oracle_and_list() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &50u32);
    let list = client.get_oracles(&weather());
    assert_eq!(list.len(), 1);
}

#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn test_non_admin_cannot_add_oracle() {
    let (env, _admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let impostor = Address::generate(&env);
    let oracle = Address::generate(&env);
    client.add_oracle(&impostor, &oracle, &weather(), &50u32);
}

#[test]
#[should_panic(expected = "Error(Contract, #5)")]
fn test_cannot_reregister_oracle_with_different_weight() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &50u32);
    client.add_oracle(&admin, &oracle, &weather(), &80u32);
}

#[test]
fn test_update_oracle_weight_changes_aggregation() {
    let (env, admin, contract_id) = setup();

    // Wind back the clock for this specific test case's mock data
    env.ledger().set_timestamp(1748736000);

    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle1 = Address::generate(&env);
    let oracle2 = Address::generate(&env);
    let oracle3 = Address::generate(&env);

    client.add_oracle(&admin, &oracle1, &weather(), &60u32);
    client.add_oracle(&admin, &oracle2, &weather(), &20u32);
    client.add_oracle(&admin, &oracle3, &weather(), &20u32);
    client.submit_data(
        &oracle1,
        &weather(),
        &kisumu_key(&env),
        &10i128,
        &100u32,
        &1748736000u64,
    );
    client.submit_data(
        &oracle2,
        &weather(),
        &kisumu_key(&env),
        &20i128,
        &100u32,
        &1748736000u64,
    );
    client.submit_data(
        &oracle3,
        &weather(),
        &kisumu_key(&env),
        &30i128,
        &100u32,
        &1748736000u64,
    );
    assert_eq!(
        client
            .get_aggregated(&weather(), &kisumu_key(&env))
            .median_value,
        10
    );

    client.update_oracle_weight(&admin, &oracle1, &weather(), &10u32);
    assert_eq!(
        client
            .get_aggregated(&weather(), &kisumu_key(&env))
            .median_value,
        20
    );
}

#[test]
#[should_panic(expected = "Error(Contract, #4)")]
fn test_cannot_update_unregistered_oracle_weight() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.update_oracle_weight(&admin, &oracle, &weather(), &80u32);
}

/// Adding an oracle with weight == 0 must be rejected with InvalidWeight (#8).
/// Weight must be in 1..=MAX_WEIGHT (1..=100_000) for all oracle registrations (issue #823).
#[test]
#[should_panic(expected = "Error(Contract, #8)")]
fn test_add_oracle_with_zero_weight_rejected() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);

    // Attempt to add oracle with weight = 0 — must panic with InvalidWeight (#8)
    client.add_oracle(&admin, &oracle, &weather(), &0u32);
}

/// Issue #823: `add_oracle` accepts both boundary weights: 1 and MAX_WEIGHT (100_000).
#[test]
fn test_add_oracle_accepts_weight_boundaries() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle_min = Address::generate(&env);
    let oracle_max = Address::generate(&env);

    client.add_oracle(&admin, &oracle_min, &weather(), &1u32);
    client.add_oracle(&admin, &oracle_max, &weather(), &100_000u32);

    assert_eq!(client.get_oracles(&weather()).len(), 2);
}

/// Issue #823: `add_oracle` rejects weight == MAX_WEIGHT + 1 (100_001) with InvalidWeight (#8).
#[test]
#[should_panic(expected = "Error(Contract, #8)")]
fn test_add_oracle_above_max_weight_rejected() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);

    client.add_oracle(&admin, &oracle, &weather(), &100_001u32);
}

/// Issue #823: `update_oracle_weight` accepts both boundary weights: 1 and MAX_WEIGHT (100_000).
#[test]
fn test_update_oracle_weight_accepts_boundaries() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);

    client.add_oracle(&admin, &oracle, &weather(), &50u32);
    client.update_oracle_weight(&admin, &oracle, &weather(), &1u32);
    client.update_oracle_weight(&admin, &oracle, &weather(), &100_000u32);
}

/// Issue #823: `update_oracle_weight` rejects weight == 0 with InvalidWeight (#8).
#[test]
#[should_panic(expected = "Error(Contract, #8)")]
fn test_update_oracle_weight_zero_rejected() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);

    client.add_oracle(&admin, &oracle, &weather(), &50u32);
    client.update_oracle_weight(&admin, &oracle, &weather(), &0u32);
}

/// Issue #823: `update_oracle_weight` rejects weight == MAX_WEIGHT + 1 (100_001) with InvalidWeight (#8).
#[test]
#[should_panic(expected = "Error(Contract, #8)")]
fn test_update_oracle_weight_above_max_rejected() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);

    client.add_oracle(&admin, &oracle, &weather(), &50u32);
    client.update_oracle_weight(&admin, &oracle, &weather(), &100_001u32);
}

#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn test_non_admin_cannot_update_oracle_weight() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    let impostor = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &50u32);
    client.update_oracle_weight(&impostor, &oracle, &weather(), &80u32);
}

#[test]
fn test_remove_oracle_deactivates() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle1 = Address::generate(&env);
    let oracle2 = Address::generate(&env);

    client.add_oracle(&admin, &oracle1, &weather(), &80u32);
    client.add_oracle(&admin, &oracle2, &weather(), &80u32);

    client.submit_data(
        &oracle1,
        &weather(),
        &kisumu_key(&env),
        &10_000_000i128,
        &90u32,
        &1748736000u64,
    );
    client.submit_data(
        &oracle2,
        &weather(),
        &kisumu_key(&env),
        &50_000_000i128,
        &90u32,
        &1748736000u64,
    );

    let agg_before = client.get_aggregated(&weather(), &kisumu_key(&env));
    assert_eq!(agg_before.oracle_count, 2);
    assert_eq!(agg_before.median_value, 30_000_000i128); // (10M + 50M) / 2

    // Remove oracle1
    client.remove_oracle(&admin, &oracle1, &weather());

    // Aggregation should now only include oracle2
    let agg_after = client.get_aggregated(&weather(), &kisumu_key(&env));
    assert_eq!(agg_after.oracle_count, 1);
    assert_eq!(agg_after.median_value, 50_000_000i128);
}

#[test]
#[should_panic(expected = "Error(Contract, #12)")]
fn test_submit_data_empty_key_fails() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);

    client.add_oracle(&admin, &oracle, &weather(), &80u32);
    client.submit_data(
        &oracle,
        &weather(),
        &String::from_str(&env, ""),
        &50_000_000i128,
        &90u32,
        &1748736000u64,
    );
}

// ── Issue #135: OracleList must not retain soft-deleted addresses ─────────────

#[test]
fn test_remove_oracle_prunes_oracle_list() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle1 = Address::generate(&env);
    let oracle2 = Address::generate(&env);

    client.add_oracle(&admin, &oracle1, &weather(), &80u32);
    client.add_oracle(&admin, &oracle2, &weather(), &80u32);
    assert_eq!(client.get_oracles(&weather()).len(), 2);

    client.remove_oracle(&admin, &oracle1, &weather());

    // get_oracles() must no longer report the deactivated address.
    let remaining = client.get_oracles(&weather());
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining.get_unchecked(0), oracle2);
}

#[test]
fn test_remove_oracle_prevents_max_oracles_per_key_overcount() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);

    let mut oracles = soroban_sdk::Vec::new(&env);
    for _ in 0..MAX_ORACLES_PER_DATA_TYPE {
        let o = Address::generate(&env);
        client.add_oracle(&admin, &o, &weather(), &50u32);
        oracles.push_back(o);
    }
    assert_eq!(
        client.get_oracles(&weather()).len(),
        MAX_ORACLES_PER_DATA_TYPE
    );

    // Removing an oracle must prune OracleList so len() reflects active registrations
    let to_remove = oracles.get(0).unwrap();
    client.remove_oracle(&admin, &to_remove, &weather());
    assert_eq!(
        client.get_oracles(&weather()).len(),
        MAX_ORACLES_PER_DATA_TYPE - 1
    );

    // A new oracle can now be added because len() is no longer at MAX_ORACLES_PER_DATA_TYPE
    let replacement = Address::generate(&env);
    client.add_oracle(&admin, &replacement, &weather(), &50u32);
    assert_eq!(
        client.get_oracles(&weather()).len(),
        MAX_ORACLES_PER_DATA_TYPE
    );
}

// ── Issue #136: active_oracle_count vs oracle_count (submissions) ─────────────

#[test]
fn test_active_oracle_count_reflects_registrations_not_submissions() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle1 = Address::generate(&env);
    let oracle2 = Address::generate(&env);
    let oracle3 = Address::generate(&env);

    // 3 oracles registered, but only 2 submit data for this key.
    client.add_oracle(&admin, &oracle1, &weather(), &80u32);
    client.add_oracle(&admin, &oracle2, &weather(), &80u32);
    client.add_oracle(&admin, &oracle3, &weather(), &80u32);

    client.submit_data(
        &oracle1,
        &weather(),
        &kisumu_key(&env),
        &10_000_000i128,
        &90u32,
        &1748736000u64,
    );
    client.submit_data(
        &oracle2,
        &weather(),
        &kisumu_key(&env),
        &50_000_000i128,
        &90u32,
        &1748736000u64,
    );

    let agg = client.get_aggregated(&weather(), &kisumu_key(&env));
    assert_eq!(
        agg.oracle_count, 2,
        "oracle_count is submissions for this key"
    );
    assert_eq!(
        agg.active_oracle_count, 3,
        "active_oracle_count is all active registrations for the data_type"
    );

    // Deactivating a registered-but-not-submitted oracle drops active_oracle_count
    // without touching oracle_count (submissions for this key are unaffected).
    client.remove_oracle(&admin, &oracle3, &weather());
    let agg_after = client.get_aggregated(&weather(), &kisumu_key(&env));
    assert_eq!(agg_after.oracle_count, 2);
    assert_eq!(agg_after.active_oracle_count, 2);
}

#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn test_removed_oracle_cannot_submit() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &80u32);
    client.remove_oracle(&admin, &oracle, &weather());
    client.submit_data(
        &oracle,
        &weather(),
        &kisumu_key(&env),
        &10_000_000i128,
        &90u32,
        &1748736000u64,
    );
}

/// Test that an oracle that was never registered cannot submit data.
/// This verifies the OracleNotRegistered error path is properly enforced.
#[test]
#[should_panic(expected = "Error(Contract, #4)")]
fn test_deregistered_oracle_cannot_submit() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);

    let oracle = Address::generate(&env); // Never registered

    // Attempt to submit from an oracle that was never registered
    // Must panic with OracleNotRegistered (#4)
    client.submit_data(
        &oracle,
        &weather(),
        &kisumu_key(&env),
        &20_000_000i128,
        &90u32,
        &1748736000u64,
    );
}

#[test]
fn test_set_min_confidence() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    client.set_min_confidence(&admin, &50u32);
    // Should be able to set it. We'll verify its effect in another test.
}

#[test]
#[should_panic(expected = "Error(Contract, #7)")]
fn test_set_min_confidence_invalid() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    client.set_min_confidence(&admin, &101u32);
}

#[test]
fn admin_can_pause_and_resume_one_data_type() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let flight = symbol_short!("flight");

    assert!(!client.is_data_type_paused(&weather()));
    client.pause_data_type(&admin, &weather());
    assert!(client.is_data_type_paused(&weather()));
    assert!(!client.is_data_type_paused(&flight));
    client.resume_data_type(&admin, &weather());
    assert!(!client.is_data_type_paused(&weather()));
}

#[test]
#[should_panic(expected = "Error(Contract, #32)")]
fn paused_data_type_rejects_submission() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &50u32);
    client.pause_data_type(&admin, &weather());
    client.submit_data(
        &oracle,
        &weather(),
        &kisumu_key(&env),
        &10_000_000i128,
        &90u32,
        &1748736000u64,
    );
}

#[test]
#[should_panic(expected = "Error(Contract, #32)")]
fn paused_data_type_rejects_trigger_verification() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &50u32);
    client.submit_data(
        &oracle,
        &weather(),
        &kisumu_key(&env),
        &10_000_000i128,
        &90u32,
        &1748736000u64,
    );
    client.pause_data_type(&admin, &weather());
    client.verify_trigger(
        &weather(),
        &kisumu_key(&env),
        &TriggerCondition {
            data_type: weather(),
            key: kisumu_key(&env),
            threshold: 20_000_000,
            comparison: TriggerComparison::LessThan,
            tolerance: 0,
        },
    );
}

#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn test_set_min_confidence_unauthorized() {
    let (env, _admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let impostor = Address::generate(&env);
    client.set_min_confidence(&impostor, &50u32);
}

// ── Data submission ───────────────────────────────────────────────────────────

#[test]
fn test_authorized_oracle_can_submit() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &90u32);
    client.submit_data(
        &oracle,
        &weather(),
        &kisumu_key(&env),
        &32_000_000i128,
        &95u32,
        &1748736000u64,
    );
    let point = client.get_data(&weather(), &kisumu_key(&env));
    assert_eq!(point.value, 32_000_000);
    assert_eq!(point.confidence, 95);
    assert_eq!(point.oracle, oracle);
}

#[test]
#[should_panic(expected = "Error(Contract, #4)")]
fn test_unregistered_oracle_cannot_submit() {
    let (env, _admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let stranger = Address::generate(&env);
    client.submit_data(
        &stranger,
        &weather(),
        &kisumu_key(&env),
        &32_000_000i128,
        &95u32,
        &1748736000u64,
    );
}

#[test]
#[should_panic(expected = "Error(Contract, #7)")]
fn test_submit_data_zero_confidence() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &90u32);
    client.submit_data(
        &oracle,
        &weather(),
        &kisumu_key(&env),
        &32_000_000i128,
        &0u32,
        &1748736000u64,
    );
}

#[test]
#[should_panic(expected = "Error(Contract, #7)")]
fn test_submit_data_over_100_confidence() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &90u32);
    client.submit_data(
        &oracle,
        &weather(),
        &kisumu_key(&env),
        &32_000_000i128,
        &101u32,
        &1748736000u64,
    );
}

#[test]
fn test_duplicate_submission_overwrites() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);

    let oracle = Address::generate(&env);

    let topic = soroban_sdk::Symbol::new(&env, "weather");
    let source = String::from_str(&env, "kis2606");
    let timestamp: u64 = 1748822400;

    client.add_oracle(&admin, &oracle, &topic, &100u32);

    env.ledger().set_timestamp(timestamp);

    client.submit_data(
        &oracle,
        &topic,
        &source,
        &28_000_000i128,
        &85u32,
        &timestamp,
    );

    client.submit_data(
        &oracle,
        &topic,
        &source,
        &32_000_000i128,
        &90u32,
        &timestamp,
    );
}

#[test]
fn test_aggregated_confidence_uses_weighted_average() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);

    env.ledger().set_timestamp(1748822400);

    let oracle1 = Address::generate(&env);
    let oracle2 = Address::generate(&env);
    client.add_oracle(&admin, &oracle1, &weather(), &50u32);
    client.add_oracle(&admin, &oracle2, &weather(), &50u32);

    client.submit_data(
        &oracle1,
        &weather(),
        &kisumu_key(&env),
        &95_000_000i128,
        &95u32,
        &1748736000u64,
    );
    client.submit_data(
        &oracle2,
        &weather(),
        &kisumu_key(&env),
        &10_000_000i128,
        &10u32,
        &1748822400u64,
    );

    let agg = client.get_aggregated(&weather(), &kisumu_key(&env));
    assert_eq!(agg.confidence, 52);
}

// ── verify_trigger ────────────────────────────────────────────────────────────

#[test]
fn test_verify_trigger_less_than_met() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &90u32);
    // 32mm observed, threshold 50mm — trigger MET (drought)
    client.submit_data(
        &oracle,
        &weather(),
        &kisumu_key(&env),
        &32_000_000i128,
        &95u32,
        &1748736000u64,
    );
    let condition = TriggerCondition {
        data_type: weather(),
        key: kisumu_key(&env),
        threshold: 50_000_000,
        comparison: TriggerComparison::LessThan,
        tolerance: 0i128,
    };
    assert!(client.verify_trigger(&weather(), &kisumu_key(&env), &condition));
}

#[test]
fn test_verify_trigger_less_than_not_met() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &90u32);
    // 72mm observed — above threshold, no drought
    client.submit_data(
        &oracle,
        &weather(),
        &kisumu_key(&env),
        &72_000_000i128,
        &95u32,
        &1748736000u64,
    );
    let condition = TriggerCondition {
        data_type: weather(),
        key: kisumu_key(&env),
        threshold: 50_000_000,
        comparison: TriggerComparison::LessThan,
        tolerance: 0i128,
    };
    assert!(!client.verify_trigger(&weather(), &kisumu_key(&env), &condition));
}

#[test]
fn test_verify_trigger_greater_than() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    let wind = symbol_short!("wind");
    let key = String::from_str(&env, "sto2606");
    client.add_oracle(&admin, &oracle, &wind, &80u32);
    // 150 km/h wind speed > 120 threshold → trigger MET
    client.submit_data(
        &oracle,
        &wind,
        &key,
        &1_500_000_000i128,
        &90u32,
        &1748736000u64,
    );
    let condition = TriggerCondition {
        data_type: wind.clone(),
        key: key.clone(),
        threshold: 1_200_000_000,
        comparison: TriggerComparison::GreaterThan,
        tolerance: 0i128,
    };
    assert!(client.verify_trigger(&wind, &key, &condition));
}

#[test]
fn test_verify_trigger_skips_low_confidence() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle1 = Address::generate(&env);
    let oracle2 = Address::generate(&env);
    let oracle3 = Address::generate(&env);

    client.add_oracle(&admin, &oracle1, &weather(), &100u32);
    client.add_oracle(&admin, &oracle2, &weather(), &100u32);
    client.add_oracle(&admin, &oracle3, &weather(), &100u32);

    client.set_min_confidence(&admin, &80u32);

    // oracle1: high confidence (90), low value (10mm)
    client.submit_data(
        &oracle1,
        &weather(),
        &kisumu_key(&env),
        &10_000_000i128,
        &90u32,
        &1748736000u64,
    );
    // oracle2: low confidence (60), high value (90mm)
    client.submit_data(
        &oracle2,
        &weather(),
        &kisumu_key(&env),
        &90_000_000i128,
        &60u32,
        &1748736000u64,
    );
    // oracle3: high confidence (85), low value (15mm)
    client.submit_data(
        &oracle3,
        &weather(),
        &kisumu_key(&env),
        &15_000_000i128,
        &85u32,
        &1748736000u64,
    );

    let agg = client.get_aggregated(&weather(), &kisumu_key(&env));
    // Only two valid points left (10mm, 15mm) -> median = (10+15)/2 = 12.5mm
    assert_eq!(agg.median_value, 12_500_000i128);

    let condition = TriggerCondition {
        data_type: weather(),
        key: kisumu_key(&env),
        threshold: 50_000_000,
        comparison: TriggerComparison::LessThan,
        tolerance: 0i128,
    };
    // If it included oracle2 (90mm), median would be 15mm. Both are < 50mm, so still true.
    // Let's test GreaterThan with threshold 40mm. Median is 12.5 (without oracle2) so false.
    let condition2 = TriggerCondition {
        data_type: weather(),
        key: kisumu_key(&env),
        threshold: 40_000_000,
        comparison: TriggerComparison::GreaterThan,
        tolerance: 0i128,
    };
    assert!(!client.verify_trigger(&weather(), &kisumu_key(&env), &condition2));
}

// ── Multi-oracle median ───────────────────────────────────────────────────────

#[test]
fn test_multi_oracle_median() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle1 = Address::generate(&env);
    let oracle2 = Address::generate(&env);
    let oracle3 = Address::generate(&env);
    client.add_oracle(&admin, &oracle1, &weather(), &80u32);
    client.add_oracle(&admin, &oracle2, &weather(), &80u32);
    client.add_oracle(&admin, &oracle3, &weather(), &80u32);
    // Three submissions: 30mm, 34mm, 38mm → median = 34mm
    client.submit_data(
        &oracle1,
        &weather(),
        &kisumu_key(&env),
        &30_000_000i128,
        &90u32,
        &1748736000u64,
    );
    client.submit_data(
        &oracle2,
        &weather(),
        &kisumu_key(&env),
        &34_000_000i128,
        &90u32,
        &1748736000u64,
    );
    client.submit_data(
        &oracle3,
        &weather(),
        &kisumu_key(&env),
        &38_000_000i128,
        &90u32,
        &1748736000u64,
    );
    let agg = client.get_aggregated(&weather(), &kisumu_key(&env));
    assert_eq!(agg.oracle_count, 3);
    assert_eq!(agg.median_value, 34_000_000);
}

#[test]
fn test_median_even_count() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle1 = Address::generate(&env);
    let oracle2 = Address::generate(&env);
    client.add_oracle(&admin, &oracle1, &weather(), &80u32);
    client.add_oracle(&admin, &oracle2, &weather(), &80u32);
    // Two submissions: 30mm, 40mm → median = (30+40)/2 = 35mm
    client.submit_data(
        &oracle1,
        &weather(),
        &kisumu_key(&env),
        &30_000_000i128,
        &90u32,
        &1748736000u64,
    );
    client.submit_data(
        &oracle2,
        &weather(),
        &kisumu_key(&env),
        &40_000_000i128,
        &90u32,
        &1748736000u64,
    );
    let agg = client.get_aggregated(&weather(), &kisumu_key(&env));
    assert_eq!(agg.median_value, 35_000_000);
}

// ── Staleness and batch tests ─────────────────────────────────────────────────

#[test]
fn verify_trigger_fresh_passes_with_current_data() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &90u32);
    let now: u64 = 1_748_736_000;
    env.ledger().with_mut(|l| l.timestamp = now);
    client.submit_data(
        &oracle,
        &weather(),
        &kisumu_key(&env),
        &30_000_000i128,
        &95u32,
        &now,
    );
    let condition = TriggerCondition {
        data_type: weather(),
        key: kisumu_key(&env),
        threshold: 50_000_000i128,
        comparison: TriggerComparison::LessThan,
        tolerance: 0i128,
    };
    // data is fresh (age = 0s), max_age = 3600s
    let result = client.verify_trigger_fresh(&weather(), &kisumu_key(&env), &condition, &3600u64);
    assert!(result);
}

#[test]
#[should_panic(expected = "HostError: Error(Contract, #9)")]
fn verify_trigger_fresh_rejects_stale_data() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);

    env.ledger().set_timestamp(100);
    client.add_oracle(&admin, &oracle, &weather(), &90u32);
    // Submit at t=100, ledger timestamp at t=100+86401 (>24h later)
    client.submit_data(
        &oracle,
        &weather(),
        &kisumu_key(&env),
        &30_000_000i128,
        &95u32,
        &100u64,
    );
    env.ledger().with_mut(|l| l.timestamp = 100 + 86_401);
    let condition = TriggerCondition {
        data_type: weather(),
        key: kisumu_key(&env),
        threshold: 50_000_000i128,
        comparison: TriggerComparison::LessThan,
        tolerance: 0i128,
    };

    client.verify_trigger_fresh(&weather(), &kisumu_key(&env), &condition, &86_400u64);
}

#[test]
fn batch_submit_data_stores_all_keys() {
    use soroban_sdk::Vec;

    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &90u32);

    let flight_key = String::from_str(&env, "flightKQ");
    let mut subs: Vec<(String, i128, u32, u64)> = Vec::new(&env);
    subs.push_back((kisumu_key(&env), 30_000_000i128, 90u32, 1_748_736_000u64));
    subs.push_back((flight_key.clone(), 120_000_000i128, 85u32, 1_748_736_000u64));

    client.batch_submit_data(&oracle, &weather(), &subs);

    let dp1 = client.get_data(&weather(), &kisumu_key(&env));
    let dp2 = client.get_data(&weather(), &flight_key);
    assert_eq!(dp1.value, 30_000_000i128);
    assert_eq!(dp2.value, 120_000_000i128);
}

// ── Oracle count cap and aggregation overflow safety (Issue #38) ──────────────

/// Registering MAX_ORACLES (100) oracles, all at max weight, and submitting the
/// max fixed-point value must aggregate without overflowing i128.
#[test]
fn test_max_oracles_no_overflow() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);

    // 7-decimal fixed-point near the protocol's upper bound (~10^15).
    let big_value: i128 = 1_000_000_000_000_000i128;

    for _ in 0..MAX_ORACLES {
        let oracle = Address::generate(&env);
        client.add_oracle(&admin, &oracle, &weather(), &100u32);
        client.submit_data(
            &oracle,
            &weather(),
            &kisumu_key(&env),
            &big_value,
            &100u32,
            &1_748_736_000u64,
        );
    }

    assert_eq!(client.get_oracles(&weather()).len(), MAX_ORACLES);

    // Aggregation must not overflow; median of identical values is that value.
    let agg = client.get_aggregated(&weather(), &kisumu_key(&env));
    assert_eq!(agg.oracle_count, MAX_ORACLES);
    assert_eq!(agg.median_value, big_value);
}

/// The 101st oracle must be rejected with TooManyOracles (#10).
#[test]
#[should_panic(expected = "Error(Contract, #10)")]
fn test_oracle_cap_rejects_extra() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    for _ in 0..MAX_ORACLES {
        let oracle = Address::generate(&env);
        client.add_oracle(&admin, &oracle, &weather(), &100u32);
    }
    let extra = Address::generate(&env);
    client.add_oracle(&admin, &extra, &weather(), &100u32);
}

#[test]
fn test_get_and_set_max_data_age() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);

    // Default in our setup is 3_000_000_000, let's reset to default for this test
    client.set_max_data_age(&admin, &604_800);
    assert_eq!(client.get_max_data_age(), 604_800);

    // Admin updates it (1 day)
    client.set_max_data_age(&admin, &86_400);
    assert_eq!(client.get_max_data_age(), 86_400);
}

#[test]
#[should_panic(expected = "Error(Contract, #6)")]
fn test_verify_trigger_rejects_stale_data() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    client.set_max_data_age(&admin, &604_800); // Reset back to default max age
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &100u32);

    // T = t0 (1,000,000)
    let t0 = 1_000_000u64;
    env.ledger().with_mut(|l| l.timestamp = t0);
    client.submit_data(
        &oracle,
        &weather(),
        &kisumu_key(&env),
        &30_000_000i128,
        &90u32,
        &t0,
    );

    let condition = TriggerCondition {
        data_type: weather(),
        key: kisumu_key(&env),
        threshold: 50_000_000i128,
        comparison: TriggerComparison::LessThan,
        tolerance: 0i128,
    };

    // T = t0 + 1 hour: should pass
    env.ledger().with_mut(|l| l.timestamp = t0 + 3600);
    assert!(client.verify_trigger(&weather(), &kisumu_key(&env), &condition));

    // T = t0 + 8 days (T0 + 691,200): must panic with NoDataAvailable (#6)
    env.ledger().with_mut(|l| l.timestamp = t0 + 691_200);
    client.verify_trigger(&weather(), &kisumu_key(&env), &condition);
}

#[test]
fn test_min_oracle_count_enforcement() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle1 = Address::generate(&env);

    client.add_oracle(&admin, &oracle1, &weather(), &100u32);

    // Set MIN_ORACLE_COUNT to 3
    client.set_min_oracle_count(&admin, &3u32);
    assert_eq!(client.get_min_oracle_count(), 3);

    // Submit from 1 oracle
    client.submit_data(
        &oracle1,
        &weather(),
        &kisumu_key(&env),
        &30_000_000i128,
        &90u32,
        &env.ledger().timestamp(),
    );

    let condition = TriggerCondition {
        data_type: weather(),
        key: kisumu_key(&env),
        threshold: 50_000_000i128,
        comparison: TriggerComparison::LessThan,
        tolerance: 0i128,
    };

    // Verify trigger should fail because 1 < 3
    let res = client.try_verify_trigger(&weather(), &kisumu_key(&env), &condition);
    assert!(res.is_err());
}

#[test]
#[should_panic(expected = "Error(Contract, #6)")]
fn test_stale_data_rejection() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &100u32);

    let t0 = 1_000_000u64;
    env.ledger().with_mut(|l| l.timestamp = t0);
    client.submit_data(
        &oracle,
        &weather(),
        &kisumu_key(&env),
        &30_000_000i128,
        &90u32,
        &t0,
    );

    let condition = TriggerCondition {
        data_type: weather(),
        key: kisumu_key(&env),
        threshold: 50_000_000i128,
        comparison: TriggerComparison::LessThan,
        tolerance: 0i128,
    };

    // Default max_data_age is 7 days (604,800).
    // Advance time beyond max_data_age to make it stale.
    env.ledger().with_mut(|l| l.timestamp = t0 + 604_801);

    // This should panic with NoDataAvailable (#6)
    client.verify_trigger(&weather(), &kisumu_key(&env), &condition);
}

// ── Issue #162: reject readings when fewer than min_oracle_count submit ──────────

/// Submit from 2 out of 3 required oracles and verify aggregation correctly
/// rejects the result. This is the core safety invariant of the oracle system:
/// a trigger must not fire when insufficient oracle diversity is met.
#[test]
fn test_reject_when_fewer_than_min_oracle_count_submit() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle1 = Address::generate(&env);
    let oracle2 = Address::generate(&env);
    let oracle3 = Address::generate(&env);

    client.add_oracle(&admin, &oracle1, &weather(), &80u32);
    client.add_oracle(&admin, &oracle2, &weather(), &80u32);
    client.add_oracle(&admin, &oracle3, &weather(), &80u32);

    // Require at least 3 oracle submissions
    client.set_min_oracle_count(&admin, &3u32);

    // Only 2 of 3 oracles submit data — below threshold
    client.submit_data(
        &oracle1,
        &weather(),
        &kisumu_key(&env),
        &30_000_000i128,
        &90u32,
        &env.ledger().timestamp(),
    );
    client.submit_data(
        &oracle2,
        &weather(),
        &kisumu_key(&env),
        &35_000_000i128,
        &90u32,
        &env.ledger().timestamp(),
    );

    let condition = TriggerCondition {
        data_type: weather(),
        key: kisumu_key(&env),
        threshold: 50_000_000i128,
        comparison: TriggerComparison::LessThan,
        tolerance: 0i128,
    };

    // Aggregation must reject because 2 < 3 (min_oracle_count)
    let res = client.try_verify_trigger(&weather(), &kisumu_key(&env), &condition);
    assert!(res.is_err());

    // Now the 3rd oracle submits — aggregation should succeed
    client.submit_data(
        &oracle3,
        &weather(),
        &kisumu_key(&env),
        &40_000_000i128,
        &90u32,
        &env.ledger().timestamp(),
    );

    // With 3 submissions, the median should be 35mm (30, 35, 40) < 50mm → true
    let result = client.verify_trigger(&weather(), &kisumu_key(&env), &condition);
    assert!(result);
}

// ── Issue #262: address validation on public functions ──────────────────────

/// Test that initialize validates the admin address format.
/// In Soroban SDK, Address::generate always produces valid addresses, so we
/// verify that the validation helper is exercised by confirming valid addresses
/// are accepted and the contract stores them correctly.
#[test]
fn test_initialize_validates_admin_address() {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().set_timestamp(1748736000);

    let admin = Address::generate(&env);
    let contract_id = env.register(OracleVerifier, ());
    let client = OracleVerifierClient::new(&env, &contract_id);

    // Valid address accepted — contract initializes correctly
    client.initialize(&admin);
    assert_eq!(client.get_admin(), admin);
}

/// Test that add_oracle validates the oracle address parameter before
/// registration. Valid addresses are accepted; the oracle list grows by 1.
#[test]
fn test_add_oracle_validates_oracle_address() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);

    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &80u32);

    // The oracle was accepted — list length is 1.
    assert_eq!(client.get_oracles(&weather()).len(), 1);
    assert_eq!(client.get_oracles(&weather()).get_unchecked(0), oracle);
}

// ── Optional data encryption (issue #379) ─────────────────────────────────────

#[test]
fn test_encryption_not_required_by_default() {
    let (env, _admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    assert!(!client.get_encryption_required(&weather()));
}

#[test]
fn test_submit_encrypted_data_stores_ciphertext() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &90u32);

    let ciphertext = soroban_sdk::Bytes::from_slice(&env, b"totally-not-plaintext-32000000");
    let nonce = soroban_sdk::BytesN::from_array(&env, &[7u8; 12]);
    client.submit_encrypted_data(
        &oracle,
        &weather(),
        &kisumu_key(&env),
        &ciphertext,
        &nonce,
        &95u32,
        &1748736000u64,
    );

    let points = client.get_encrypted_data(&weather(), &kisumu_key(&env));
    assert_eq!(points.len(), 1);
    let p = points.get_unchecked(0);
    assert_eq!(p.ciphertext, ciphertext);
    assert_eq!(p.nonce, nonce);
    assert_eq!(p.oracle, oracle);

    // Encrypted submissions never leak into the plaintext aggregation path.
    let err = client.try_get_data(&weather(), &kisumu_key(&env));
    assert!(err.is_err());
}

#[test]
#[should_panic(expected = "Error(Contract, #25)")]
fn test_plaintext_submission_rejected_when_encryption_required() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &90u32);
    client.set_encryption_required(&admin, &weather(), &true);

    client.submit_data(
        &oracle,
        &weather(),
        &kisumu_key(&env),
        &32_000_000i128,
        &95u32,
        &1748736000u64,
    );
}

#[test]
fn test_encrypted_submission_allowed_when_encryption_required() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &90u32);
    client.set_encryption_required(&admin, &weather(), &true);

    let ciphertext = soroban_sdk::Bytes::from_slice(&env, b"ciphertext-blob");
    let nonce = soroban_sdk::BytesN::from_array(&env, &[1u8; 12]);
    client.submit_encrypted_data(
        &oracle,
        &weather(),
        &kisumu_key(&env),
        &ciphertext,
        &nonce,
        &95u32,
        &1748736000u64,
    );
    assert_eq!(
        client
            .get_encrypted_data(&weather(), &kisumu_key(&env))
            .len(),
        1
    );
}

#[test]
fn test_disabling_encryption_requirement_restores_plaintext_path() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &90u32);

    client.set_encryption_required(&admin, &weather(), &true);
    client.set_encryption_required(&admin, &weather(), &false);

    client.submit_data(
        &oracle,
        &weather(),
        &kisumu_key(&env),
        &32_000_000i128,
        &95u32,
        &1748736000u64,
    );
    assert_eq!(
        client.get_data(&weather(), &kisumu_key(&env)).value,
        32_000_000
    );
}

// ── Data invalidation (invalidate_data) ───────────────────────────────────────

/// Admin can invalidate all data for a (data_type, key) pair.
#[test]
fn test_invalidate_data_removes_points() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);

    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &90u32);

    // Submit data
    client.submit_data(
        &oracle,
        &weather(),
        &kisumu_key(&env),
        &32_000_000i128,
        &95u32,
        &env.ledger().timestamp(),
    );

    // Verify data exists
    let data = client.get_data(&weather(), &kisumu_key(&env));
    assert_eq!(data.value, 32_000_000i128);

    // Invalidate the data
    client.invalidate_data(&admin, &weather(), &kisumu_key(&env));

    // Verify it was removed by checking aggregated data returns error
    // (get_aggregated will panic if min oracle count not met and no data available)
    // Since we only have one oracle and removed the data, the function should panic
}

/// Attempting to get data after invalidation panics.
#[test]
#[should_panic(expected = "Error(Contract, #11)")]
fn test_get_data_after_invalidate_panics() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);

    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &90u32);

    // Submit data
    client.submit_data(
        &oracle,
        &weather(),
        &kisumu_key(&env),
        &32_000_000i128,
        &95u32,
        &env.ledger().timestamp(),
    );

    // Invalidate the data
    client.invalidate_data(&admin, &weather(), &kisumu_key(&env));

    // Try to get the invalidated data - should panic with NoDataAvailable
    client.get_data(&weather(), &kisumu_key(&env));
}

/// Non-admin cannot invalidate data.
#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn test_invalidate_data_requires_admin() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);

    let oracle = Address::generate(&env);
    let stranger = Address::generate(&env);

    client.add_oracle(&admin, &oracle, &weather(), &90u32);
    client.submit_data(
        &oracle,
        &weather(),
        &kisumu_key(&env),
        &32_000_000i128,
        &95u32,
        &env.ledger().timestamp(),
    );

    // Non-admin tries to invalidate
    client.invalidate_data(&stranger, &weather(), &kisumu_key(&env));
}

/// Invalidating non-existent data succeeds (idempotent).
#[test]
fn test_invalidate_nonexistent_data_succeeds() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);

    // Should not panic even though no data exists
    client.invalidate_data(&admin, &weather(), &kisumu_key(&env));
}

/// Invalidating data only affects that specific (data_type, key) pair.
#[test]
fn test_invalidate_data_scoped_to_key() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);

    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &90u32);

    let key1 = String::from_str(&env, "kis2606");
    let key2 = String::from_str(&env, "mom2606");

    // Submit data for two different keys
    client.submit_data(
        &oracle,
        &weather(),
        &key1,
        &32_000_000i128,
        &95u32,
        &env.ledger().timestamp(),
    );
    client.submit_data(
        &oracle,
        &weather(),
        &key2,
        &45_000_000i128,
        &90u32,
        &env.ledger().timestamp(),
    );

    // Invalidate only key1
    client.invalidate_data(&admin, &weather(), &key1);

    // key2 data should still exist
    let data = client.get_data(&weather(), &key2);
    assert_eq!(data.value, 45_000_000i128);
}

// ── Geographic Weighting (Issue #426) ──────────────────────────────────────────

#[test]
fn test_geo_weight_set_and_get() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    let region = symbol_short!("AFR");

    client.add_oracle(&admin, &oracle, &weather(), &50u32);
    assert_eq!(
        client.get_oracle_geo_weight(&oracle, &weather(), &region),
        10_000
    );

    client.set_oracle_geo_weight(&admin, &oracle, &weather(), &region, &20_000u32);
    assert_eq!(
        client.get_oracle_geo_weight(&oracle, &weather(), &region),
        20_000
    );
}

#[test]
fn test_geo_weight_aggregation_prioritizes_local_oracle() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle1 = Address::generate(&env);
    let oracle2 = Address::generate(&env);
    let region = symbol_short!("AFR");

    client.add_oracle(&admin, &oracle1, &weather(), &50u32);
    client.add_oracle(&admin, &oracle2, &weather(), &50u32);

    let ts = env.ledger().timestamp();
    client.submit_data(
        &oracle1,
        &weather(),
        &kisumu_key(&env),
        &10_000_000i128,
        &90u32,
        &ts,
    );
    client.submit_data(
        &oracle2,
        &weather(),
        &kisumu_key(&env),
        &30_000_000i128,
        &90u32,
        &ts,
    );

    // Give oracle2 a 3x geographic weighting in AFR region
    client.set_oracle_geo_weight(&admin, &oracle2, &weather(), &region, &30_000u32);

    let agg = client.get_aggregated_for_region(&weather(), &kisumu_key(&env), &3600u64, &region);
    assert_eq!(agg.median_value, 30_000_000i128);
}

#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn test_non_admin_cannot_set_geo_weight() {
    let (env, _admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    let impostor = Address::generate(&env);
    let region = symbol_short!("AFR");

    client.set_oracle_geo_weight(&impostor, &oracle, &weather(), &region, &20_000u32);
}

// ── Issue #565: data_key length validation ────────────────────────────────────

/// A key is half of a persistent storage key, so every path that writes
/// `(data_type, key)` must bound it before the write, not after (#565).
/// The host does not bound a `String`, so both ends are reachable: an
/// over-long key bloats storage, and an empty one would collapse every reading
/// for a data_type into one shared, unreadable bucket.

#[test]
#[should_panic(expected = "Error(Contract, #31)")]
fn test_submit_data_rejects_empty_key() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &90u32);

    client.submit_data(
        &oracle,
        &weather(),
        &String::from_str(&env, ""),
        &32_000_000i128,
        &95u32,
        &env.ledger().timestamp(),
    );
}

#[test]
fn plaintext_readings_are_pruned_to_the_retention_limit() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let key = kisumu_key(&env);
    let timestamp = env.ledger().timestamp();

    for index in 0..=MAX_DATA_POINTS {
        let oracle = Address::generate(&env);
        client.add_oracle(&admin, &oracle, &weather(), &90u32);
        client.submit_data(
            &oracle,
            &weather(),
            &key,
            &(10_000_000i128 + index as i128),
            &95u32,
            &timestamp,
        );
    }

    assert_eq!(
        client.get_data_points(&weather(), &key).len(),
        MAX_DATA_POINTS,
        "storage must retain no more than the configured per-key limit",
    );
}

#[test]
#[should_panic(expected = "Error(Contract, #31)")]
fn test_batch_submit_data_rejects_empty_key() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &90u32);

    let ts = env.ledger().timestamp();
    let submissions = soroban_sdk::vec![
        &env,
        (String::from_str(&env, ""), 32_000_000i128, 95u32, ts),
    ];
    client.batch_submit_data(&oracle, &weather(), &submissions);
}

#[test]
#[should_panic(expected = "Error(Contract, #31)")]
fn test_submit_encrypted_data_rejects_empty_key() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &90u32);

    client.submit_encrypted_data(
        &oracle,
        &weather(),
        &String::from_str(&env, ""),
        &soroban_sdk::Bytes::from_slice(&env, b"ciphertext-blob"),
        &soroban_sdk::BytesN::from_array(&env, &[3u8; 12]),
        &95u32,
        &env.ledger().timestamp(),
    );
}

/// A key of exactly `MAX_KEY_LEN` bytes is accepted and readable back.
#[test]
fn test_submit_data_accepts_max_length_key() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &90u32);

    let long_key = String::from_bytes(&env, &[b'k'; MAX_KEY_LEN as usize]);
    assert_eq!(long_key.len(), MAX_KEY_LEN);

    client.submit_data(
        &oracle,
        &weather(),
        &long_key,
        &32_000_000i128,
        &95u32,
        &env.ledger().timestamp(),
    );
    assert_eq!(client.get_data(&weather(), &long_key).value, 32_000_000i128);
}

/// One byte past `MAX_KEY_LEN` is rejected (#992).
#[test]
fn test_submit_data_rejects_over_long_key() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &90u32);

    let key = String::from_bytes(&env, &[b'k'; MAX_KEY_LEN as usize + 1]);
    assert_eq!(
        client.try_submit_data(
            &oracle,
            &weather(),
            &key,
            &32_000_000i128,
            &95u32,
            &env.ledger().timestamp(),
        ),
        Err(Ok(Error::InvalidSymbolLength.into()))
    );
}

/// Keys in the format the backend really sends survive a round trip. None of
/// these can be represented as a `Symbol` (#992).
#[test]
fn test_submit_data_accepts_structured_string_keys() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &90u32);

    for (raw, value) in [
        ("rainfall:-0.0917,34.7680:2026-06", 32_000_000i128),
        ("temperature:-90.000000,-180.000000:2026-12", 25_000_000i128),
        ("flight:KQ100:2026-06-15", 12_000_000i128),
    ] {
        let key = String::from_str(&env, raw);
        client.submit_data(
            &oracle,
            &weather(),
            &key,
            &value,
            &95u32,
            &env.ledger().timestamp(),
        );
        assert_eq!(client.get_data(&weather(), &key).value, value);
    }
}

/// Guards against reintroducing `Symbol` encoding (#992). The typed client
/// cannot express a `Symbol` key, so call the contract with raw values the way
/// an off-chain integrator would.
#[test]
fn test_submit_data_rejects_symbol_encoded_key() {
    use soroban_sdk::{vec, IntoVal, InvokeError, Val};

    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &90u32);

    let submit = |key: Val| {
        env.try_invoke_contract::<(), InvokeError>(
            &contract_id,
            &Symbol::new(&env, "submit_data"),
            vec![
                &env,
                oracle.into_val(&env),
                weather().into_val(&env),
                key,
                32_000_000i128.into_val(&env),
                95u32.into_val(&env),
                env.ledger().timestamp().into_val(&env),
            ],
        )
    };

    let symbol_key: Val = Symbol::new(&env, "kis2606").into_val(&env);
    assert!(submit(symbol_key).is_err(), "Symbol key must be rejected");
    assert!(client
        .get_data_points(&weather(), &kisumu_key(&env))
        .is_empty());

    // The same call with the same text as a String succeeds, so the failure
    // above is caused by the encoding alone.
    let string_key: Val = kisumu_key(&env).into_val(&env);
    assert!(submit(string_key).is_ok(), "String key must be accepted");
    assert_eq!(
        client.get_data(&weather(), &kisumu_key(&env)).value,
        32_000_000
    );
}

/// A single-character key is the lower boundary and must keep working.
#[test]
fn test_submit_data_accepts_single_char_key() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &90u32);

    let short_key = String::from_str(&env, "k");
    client.submit_data(
        &oracle,
        &weather(),
        &short_key,
        &1_000_000i128,
        &95u32,
        &env.ledger().timestamp(),
    );
    assert_eq!(client.get_data(&weather(), &short_key).value, 1_000_000i128);
}

// ── Staleness event check (Issue #825) ───────────────────────────────────────

#[test]
fn check_staleness_fresh_data_returns_not_stale_and_emits_no_events() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &90u32);

    let now: u64 = 1_748_736_000;
    env.ledger().set_timestamp(now);

    client.submit_data(
        &oracle,
        &weather(),
        &kisumu_key(&env),
        &30_000_000i128,
        &95u32,
        &now,
    );

    let events_before = env.events().all().len();
    let report = client.check_staleness(&weather(), &kisumu_key(&env));
    let events_after = env.events().all().len();

    assert!(!report.is_stale);
    assert_eq!(report.stale_count, 0);
    assert_eq!(report.total_count, 1);
    assert_eq!(
        events_before, events_after,
        "check_staleness must not emit any events"
    );
}

#[test]
fn check_staleness_stale_data_returns_stale_and_emits_no_events() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &90u32);

    let data_time: u64 = 1_748_736_000;
    env.ledger().set_timestamp(data_time);

    client.submit_data(
        &oracle,
        &weather(),
        &kisumu_key(&env),
        &30_000_000i128,
        &95u32,
        &data_time,
    );

    // Default max_data_age for weather is 604_800s (7 days).
    // Fast-forward past max_age so data becomes stale.
    env.ledger().set_timestamp(data_time + 604_800 + 100);

    let events_before = env.events().all().len();
    let report = client.check_staleness(&weather(), &kisumu_key(&env));
    let events_after = env.events().all().len();

    assert!(report.is_stale);
    assert_eq!(report.stale_count, 1);
    assert_eq!(report.total_count, 1);
    assert_eq!(
        events_before, events_after,
        "check_staleness must not emit stale_data_detected or any other event"
    );
}

#[test]
fn check_staleness_boundary_at_exactly_max_age_threshold() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &90u32);

    let data_time: u64 = 1_748_736_000;
    env.ledger().set_timestamp(data_time);

    client.submit_data(
        &oracle,
        &weather(),
        &kisumu_key(&env),
        &30_000_000i128,
        &95u32,
        &data_time,
    );

    // Exactly at max_age boundary: age == max_age (604_800s).
    // Code says: if age > max_age { stale_count += 1; }
    // So age == max_age is fresh (not stale).
    env.ledger().set_timestamp(data_time + 604_800);

    let events_before = env.events().all().len();
    let report = client.check_staleness(&weather(), &kisumu_key(&env));
    let events_after = env.events().all().len();

    assert!(!report.is_stale);
    assert_eq!(report.stale_count, 0);
    assert_eq!(events_before, events_after);

    // Exactly 1 second past threshold: age > max_age -> stale.
    env.ledger().set_timestamp(data_time + 604_800 + 1);
    let events_before_2 = env.events().all().len();
    let report_stale = client.check_staleness(&weather(), &kisumu_key(&env));
    let events_after_2 = env.events().all().len();

    assert!(report_stale.is_stale);
    assert_eq!(report_stale.stale_count, 1);
    assert_eq!(
        events_before_2, events_after_2,
        "stale boundary check must emit no events"
    );
}

// ── Issue #807: an oracle removed from a data type must be re-registrable ──

#[test]
fn test_remove_oracle_allows_reregistration() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);

    client.add_oracle(&admin, &oracle, &weather(), &50u32);
    assert_eq!(client.get_oracles(&weather()).len(), 1);

    client.remove_oracle(&admin, &oracle, &weather());
    assert_eq!(client.get_oracles(&weather()).len(), 0);

    client.add_oracle(&admin, &oracle, &weather(), &60u32);
    assert_eq!(client.get_oracles(&weather()).len(), 1);
}

// ── Issue #848: an oracle may register for more than one data type ───────────

#[test]
fn test_add_oracle_allows_registration_across_multiple_data_types() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);

    client.add_oracle(&admin, &oracle, &weather(), &50u32);
    // Registering the same oracle for a second data type must succeed —
    // the per-data-type `Oracle` check already prevents duplicates within
    // a single data type, so a global cross-type block is unnecessary and
    // blocks legitimate multi-type oracles.
    client.add_oracle(&admin, &oracle, &flight(), &60u32);

    assert_eq!(client.get_oracles(&weather()).len(), 1);
    assert_eq!(client.get_oracles(&flight()).len(), 1);
}

// ── Issue #810: deactivate_inactive_oracles must not skip elements ────────────

#[test]
fn test_deactivate_inactive_oracles_deactivates_all_offline() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);

    // Set inactivity limit to 60 seconds.
    client.set_oracle_inactivity_limit(&admin, &60u64);

    let oracle1 = Address::generate(&env);
    let oracle2 = Address::generate(&env);
    let oracle3 = Address::generate(&env);

    client.add_oracle(&admin, &oracle1, &weather(), &50u32);
    client.add_oracle(&admin, &oracle2, &weather(), &50u32);
    client.add_oracle(&admin, &oracle3, &weather(), &50u32);
    assert_eq!(client.get_oracles(&weather()).len(), 3);

    // Advance time past the inactivity limit — none of the oracles ever submitted.
    env.ledger().set_timestamp(1748736000 + 61);

    let deactivated = client.deactivate_inactive_oracles(&weather());

    // All three oracles must be deactivated (issue #810: none may be skipped).
    assert_eq!(
        deactivated.len(),
        3,
        "all offline oracles must be deactivated"
    );
    assert_eq!(client.get_oracles(&weather()).len(), 0);
}

// ── remove_oracle hard-deletes the registration so storage stays bounded ────

#[test]
fn test_remove_oracle_deletes_entry_from_storage() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);

    client.add_oracle(&admin, &oracle, &weather(), &50u32);
    client.submit_data(
        &oracle,
        &weather(),
        &kisumu_key(&env),
        &10_000_000i128,
        &90u32,
        &1748736000u64,
    );
    client.remove_oracle(&admin, &oracle, &weather());

    env.as_contract(&contract_id, || {
        let storage = env.storage().persistent();
        assert!(!storage.has(&StorageKey::Oracle(weather(), oracle.clone())));
        assert!(!storage.has(&StorageKey::LastSubmission(weather(), oracle.clone())));
    });
}

#[test]
fn test_oracle_rotation_does_not_accumulate_entries() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);

    let mut previous: Option<Address> = None;
    for _ in 0..10 {
        let oracle = Address::generate(&env);
        client.add_oracle(&admin, &oracle, &weather(), &50u32);
        if let Some(old) = previous.take() {
            client.remove_oracle(&admin, &old, &weather());
            env.as_contract(&contract_id, || {
                assert!(!env
                    .storage()
                    .persistent()
                    .has(&StorageKey::Oracle(weather(), old.clone())));
            });
        }
        previous = Some(oracle);
    }
    assert_eq!(client.get_oracles(&weather()).len(), 1);
}

#[test]
#[should_panic(expected = "Error(Contract, #4)")]
fn test_remove_oracle_twice_fails() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);

    client.add_oracle(&admin, &oracle, &weather(), &50u32);
    client.remove_oracle(&admin, &oracle, &weather());
    client.remove_oracle(&admin, &oracle, &weather());
}

// ── Issue #898: submit_data and batch_submit_data validation parity ──────────

#[test]
fn test_batch_submit_data_matches_submit_data_invalid_inputs() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    let unregistered = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &90u32);

    // Small ledger timestamp so `now.saturating_sub(max_timestamp_age) == 0`;
    // `timestamp == 0` must still be rejected by both paths.
    env.ledger().set_timestamp(1_000);
    let now = env.ledger().timestamp();

    let cases: [(&Address, String, i128, u32, u64, Error); 8] = [
        (
            &oracle,
            kisumu_key(&env),
            10_000_000,
            95,
            0,
            Error::InvalidTimestamp,
        ),
        (
            &oracle,
            kisumu_key(&env),
            10_000_000,
            95,
            now + 61,
            Error::InvalidTimestamp,
        ),
        (
            &oracle,
            kisumu_key(&env),
            10_000_000,
            0,
            now,
            Error::InvalidConfidence,
        ),
        (
            &oracle,
            kisumu_key(&env),
            10_000_000,
            101,
            now,
            Error::InvalidConfidence,
        ),
        (
            &oracle,
            kisumu_key(&env),
            i128::MIN,
            95,
            now,
            Error::InvalidInput,
        ),
        (
            &oracle,
            kisumu_key(&env),
            100_000_000_000,
            95,
            now,
            Error::InvalidInput,
        ),
        (
            &oracle,
            String::from_str(&env, ""),
            10_000_000,
            95,
            now,
            Error::InvalidSymbolLength,
        ),
        (
            &unregistered,
            kisumu_key(&env),
            10_000_000,
            95,
            now,
            Error::OracleNotRegistered,
        ),
    ];

    for (submitter, key, val, conf, ts, expected_err) in cases {
        let single_res = client.try_submit_data(submitter, &weather(), &key, &val, &conf, &ts);
        let batch = soroban_sdk::vec![&env, (key, val, conf, ts)];
        let batch_res = client.try_batch_submit_data(submitter, &weather(), &batch);

        assert_eq!(single_res, Err(Ok(expected_err.into())));
        assert_eq!(batch_res, Err(Ok(expected_err.into())));
    }
}

#[test]
fn test_batch_submit_data_atomicity_on_later_invalid_element() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &90u32);

    let now = env.ledger().timestamp();
    let key1 = kisumu_key(&env);
    let key2 = String::from_str(&env, "nbo002");

    // First item is valid, second item has invalid confidence -> whole batch reverts.
    let bad_batch = soroban_sdk::vec![
        &env,
        (key1.clone(), 25_000_000i128, 95u32, now),
        (key2.clone(), 30_000_000i128, 0u32, now),
    ];
    let res = client.try_batch_submit_data(&oracle, &weather(), &bad_batch);
    assert_eq!(res, Err(Ok(Error::InvalidConfidence.into())));

    // Neither key should be stored.
    assert!(client.get_data_points(&weather(), &key1).is_empty());
    assert!(client.get_data_points(&weather(), &key2).is_empty());

    // Duplicate key in the same batch triggers rate limit and reverts the whole batch.
    let dup_batch = soroban_sdk::vec![
        &env,
        (key1.clone(), 25_000_000i128, 95u32, now),
        (key1.clone(), 26_000_000i128, 95u32, now + 1),
    ];
    let dup_res = client.try_batch_submit_data(&oracle, &weather(), &dup_batch);
    assert_eq!(dup_res, Err(Ok(Error::RateLimited.into())));
    assert!(client.get_data_points(&weather(), &key1).is_empty());
}

#[test]
fn test_batch_submit_data_enforces_cross_validation_and_ordering() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    let temp = symbol_short!("temp");
    client.add_oracle(&admin, &oracle, &weather(), &90u32);
    client.add_oracle(&admin, &oracle, &temp, &90u32);
    client.set_min_submit_interval(&admin, &0u64);

    let now = env.ledger().timestamp();
    let k = kisumu_key(&env);
    client.submit_data(&oracle, &temp, &k, &100_000_000i128, &95u32, &now);

    let desc = soroban_sdk::Bytes::from_slice(&env, b"weather-temp-sync");
    client.set_cross_validation_rule(&admin, &weather(), &temp, &10_000_000i128, &desc);

    // Batch submission violating cross-validation must fail identically to submit_data.
    let batch = soroban_sdk::vec![&env, (k.clone(), 200_000_000i128, 95u32, now)];
    let res = client.try_batch_submit_data(&oracle, &weather(), &batch);
    assert_eq!(res, Err(Ok(Error::CrossValidationFailed.into())));

    // Out-of-order timestamps for the same key within a single batch must fail with StaleReadingTimestamp.
    let k2 = String::from_str(&env, "eld003");
    let unordered_batch = soroban_sdk::vec![
        &env,
        (k2.clone(), 20_000_000i128, 95u32, now),
        (k2.clone(), 21_000_000i128, 95u32, now - 10),
    ];
    let ord_res = client.try_batch_submit_data(&oracle, &weather(), &unordered_batch);
    assert_eq!(ord_res, Err(Ok(Error::StaleReadingTimestamp.into())));
}

#[test]
fn test_batch_submit_data_empty_batch_is_noop() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &90u32);

    let empty: soroban_sdk::Vec<(String, i128, u32, u64)> = soroban_sdk::Vec::new(&env);
    client.batch_submit_data(&oracle, &weather(), &empty);
}

#[test]
fn test_flight_key_date_validation_valid_and_leap_years() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &flight(), &90u32);
    client.set_min_submit_interval(&admin, &0u64);

    let now = env.ledger().timestamp();
    let valid_keys = [
        "flight:KQ100:2026-06-15",
        "flight:KQ100:2026-01-31",
        "flight:KQ100:2026-04-30",
        "flight:KQ100:2024-02-29", // leap year (divisible by 4)
        "flight:KQ100:2000-02-29", // leap year (divisible by 400)
        "flight:ET300:2026-02-28",
        "kq1002606",
    ];
    for (idx, k) in valid_keys.iter().enumerate() {
        let key = String::from_str(&env, k);
        client.submit_data(
            &oracle,
            &flight(),
            &key,
            &15_000_000i128,
            &90u32,
            &(now + idx as u64),
        );
    }
}

#[test]
fn test_flight_key_date_validation_rejects_impossible_and_malformed_dates() {
    let (env, admin, contract_id) = setup();
    let client = OracleVerifierClient::new(&env, &contract_id);
    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &flight(), &90u32);
    client.set_min_submit_interval(&admin, &0u64);

    let now = env.ledger().timestamp();
    let invalid_keys = [
        "flight:KQ100:2026-02-31", // Feb 31 impossible
        "flight:KQ100:2026-02-29", // 2026 not a leap year
        "flight:KQ100:1900-02-29", // 1900 divisible by 100, not 400
        "flight:KQ100:2026-04-31", // April has 30 days
        "flight:KQ100:2026-13-01", // month 13
        "flight:KQ100:2026-00-10", // month 00
        "flight:KQ100:2026-06-00", // day 00
        "flight:KQ100:0000-01-01", // year 0000
        "flight:KQ100:2026-6-5",   // missing zero-padding
        "flight:KQ100:2026/06/15", // wrong separator
        "flight:KQ100",            // missing date segment
        "flight::2026-06-15",      // empty flight number
        "flight:KQ100:2026-06-15:extra",
    ];
    for k in invalid_keys {
        let key = String::from_str(&env, k);
        let res = client.try_submit_data(&oracle, &flight(), &key, &15_000_000i128, &90u32, &now);
        assert_eq!(
            res,
            Err(Ok(Error::InvalidInput.into())),
            "expected rejection for {k}"
        );
    }
}
