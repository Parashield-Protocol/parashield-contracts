#![cfg(test)]

//! #966: a paused data type must never satisfy a trigger.
//!
//! `verify_trigger_fresh` calls `require_data_type_active` before it reads any
//! data point, so a paused data type is refused with `DataTypePaused` (32)
//! regardless of what data is stored. These tests pin that behaviour, confirm
//! the pause is scoped to its own data type, and confirm the refusal lifts on
//! resume.

use parashield_oracle_verifier::{
    Error, OracleVerifier, OracleVerifierClient, TriggerComparison, TriggerCondition,
};
use soroban_sdk::{
    symbol_short,
    testutils::{Address as _, Ledger},
    Address, Env, String, Symbol,
};

const NOW_TS: u64 = 1_748_736_000;

fn weather() -> Symbol {
    symbol_short!("weather")
}

fn condition(env: &Env, data_type: Symbol) -> TriggerCondition {
    TriggerCondition {
        data_type,
        key: String::from_str(env, "rain"),
        threshold: 0,
        comparison: TriggerComparison::GreaterThan,
        tolerance: 0,
    }
}

fn setup() -> (Env, OracleVerifierClient<'static>, Address) {
    let env = Env::default();
    env.ledger().set_timestamp(NOW_TS);
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let contract_id = env.register(OracleVerifier, ());
    let client = OracleVerifierClient::new(&env, &contract_id);
    client.initialize(&admin);
    (env, client, admin)
}

#[test]
fn paused_data_type_refuses_trigger_verification() {
    let (env, client, admin) = setup();
    client.pause_data_type(&admin, &weather());
    assert!(client.is_data_type_paused(&weather()));

    let refused = client.try_verify_trigger_fresh(
        &weather(),
        &String::from_str(&env, "rain"),
        &condition(&env, weather()),
        &3600u64,
    );
    assert_eq!(refused, Err(Ok(Error::DataTypePaused.into())));
}

#[test]
fn pause_is_scoped_to_its_own_data_type() {
    let (env, client, admin) = setup();
    client.pause_data_type(&admin, &weather());

    // A different data type gets past the pause check and fails for another
    // reason (no data stored), never with DataTypePaused.
    let quake = symbol_short!("quake");
    let other = client.try_verify_trigger_fresh(
        &quake,
        &String::from_str(&env, "rain"),
        &condition(&env, quake.clone()),
        &3600u64,
    );
    assert_ne!(other, Err(Ok(Error::DataTypePaused.into())));
}

#[test]
fn resuming_lifts_the_trigger_refusal() {
    let (env, client, admin) = setup();
    client.pause_data_type(&admin, &weather());
    client.resume_data_type(&admin, &weather());
    assert!(!client.is_data_type_paused(&weather()));

    let after = client.try_verify_trigger_fresh(
        &weather(),
        &String::from_str(&env, "rain"),
        &condition(&env, weather()),
        &3600u64,
    );
    assert_ne!(after, Err(Ok(Error::DataTypePaused.into())));
}
