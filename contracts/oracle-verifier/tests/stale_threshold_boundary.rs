#![cfg(test)]

//! Issue #1017: boundary coverage for verify_trigger_fresh staleness checks.
//!
//! The staleness guard is `now - latest_ts > max_age_seconds`, so a reading
//! that is exactly `max_age_seconds` old is still accepted and a reading one
//! second older returns StaleData.

use parashield_oracle_verifier::{
    Error, OracleVerifier, OracleVerifierClient, TriggerComparison, TriggerCondition,
};
use soroban_sdk::{
    symbol_short,
    testutils::{Address as _, Ledger},
    Address, Env, String, Symbol,
};

const NOW_TS: u64 = 1_748_736_000;
const MAX_AGE: u64 = 3_600;

fn weather() -> Symbol {
    symbol_short!("weather")
}

fn condition(env: &Env) -> TriggerCondition {
    TriggerCondition {
        data_type: weather(),
        key: String::from_str(env, "rain"),
        threshold: 10_000_000i128,
        comparison: TriggerComparison::GreaterThan,
        tolerance: 0,
    }
}

fn setup() -> (Env, OracleVerifierClient<'static>, Address, String) {
    let env = Env::default();
    env.ledger().set_timestamp(NOW_TS);
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let contract_id = env.register(OracleVerifier, ());
    let client = OracleVerifierClient::new(&env, &contract_id);
    client.initialize(&admin);

    let oracle = Address::generate(&env);
    client.add_oracle(&admin, &oracle, &weather(), &50u32);
    // Keep submitted readings eligible for aggregation while the freshness
    // check under test uses its own max_age_seconds argument.
    client.set_data_type_max_age(&admin, &weather(), &7_200u64);

    let key = String::from_str(&env, "rain");
    (env, client, oracle, key)
}

#[test]
fn reading_at_exact_staleness_threshold_is_fresh() {
    let (env, client, oracle, key) = setup();
    client.submit_data(
        &oracle,
        &weather(),
        &key,
        &20_000_000i128,
        &90u32,
        &(NOW_TS - MAX_AGE),
    );

    let result = client.verify_trigger_fresh(&weather(), &key, &condition(&env), &MAX_AGE);
    assert!(result);
}

#[test]
fn reading_one_second_past_staleness_threshold_is_stale() {
    let (env, client, oracle, key) = setup();
    client.submit_data(
        &oracle,
        &weather(),
        &key,
        &20_000_000i128,
        &90u32,
        &(NOW_TS - MAX_AGE - 1),
    );

    let result =
        client.try_verify_trigger_fresh(&weather(), &key, &condition(&env), &MAX_AGE);
    assert_eq!(result, Err(Ok(Error::StaleData.into())));
}
