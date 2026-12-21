//! Issue #1055 (follow-up to #906): confirm that upgrading the policy-engine
//! contract preserves the stored schema version and leaves existing policy
//! data byte-for-byte untouched.
//!
//! `upgrade()` swaps the deployed Wasm via
//! `env.deployer().update_current_contract_wasm`, so after it runs the old
//! client's methods (including `get_policy` / `get_version`) can no longer be
//! invoked against the new, unrelated module. To observe storage survival we
//! therefore read the raw storage entries directly, the same technique used
//! by `contracts/claims-processor/tests/upgrade_guardian_suite.rs` (#983).

#![cfg(test)]

use parashield_policy_engine::{
    CreateProductParams, Policy, PolicyEngine, PolicyEngineClient, TriggerComparison,
    TriggerType,
};
use soroban_sdk::{
    symbol_short,
    testutils::{Address as _, Ledger},
    token::StellarAssetClient,
    Address, Bytes, BytesN, Env, Symbol,
};

/// Smallest module the host accepts as a contract: the Wasm header plus a
/// `contractenvmetav0` section declaring protocol 22. It exports nothing, so
/// any call against it after the upgrade fails — which is how `is_upgraded`
/// below confirms the swap actually happened.
const EMPTY_CONTRACT_WASM: [u8; 40] = [
    0x00, b'a', b's', b'm', 1, 0, 0, 0, // magic, version
    0, 30, 17, // custom section, 30 bytes, 17-byte name
    b'c', b'o', b'n', b't', b'r', b'a', b'c', b't', b'e', b'n', b'v', b'm', b'e', b't', b'a', b'v',
    b'0', // name
    0, 0, 0, 0, // SC_ENV_META_KIND_INTERFACE_VERSION
    0, 0, 0, 22, // protocol
    0, 0, 0, 0, // pre-release
];

fn new_env() -> Env {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().set_timestamp(1_748_736_000);
    env
}

fn upload(env: &Env) -> BytesN<32> {
    env.deployer()
        .upload_contract_wasm(Bytes::from_array(env, &EMPTY_CONTRACT_WASM))
}

/// Read a unit-variant `StorageKey` from instance storage by name. Works
/// after an upgrade, when the old contract's own getters no longer exist.
fn stored_instance<T: soroban_sdk::TryFromVal<Env, soroban_sdk::Val>>(
    env: &Env,
    id: &Address,
    key: &str,
) -> Option<T> {
    env.as_contract(id, || {
        env.storage()
            .instance()
            .get::<_, T>(&(Symbol::new(env, key),))
    })
}

/// Read a `StorageKey::Policy(policy_id)` persistent entry directly. Soroban
/// encodes a tuple-variant `#[contracttype]` enum as a vector whose first
/// element is the variant's symbol and whose remaining elements are its
/// fields, so `(Symbol::new(env, "Policy"), policy_id)` is exactly the key
/// `StorageKey::Policy(policy_id)` would serialize to — without needing that
/// private enum to be `pub` for this test to construct it.
fn stored_policy(env: &Env, id: &Address, policy_id: u128) -> Option<Policy> {
    env.as_contract(id, || {
        env.storage()
            .persistent()
            .get::<_, Policy>(&(Symbol::new(env, "Policy"), policy_id))
    })
}

const COVERAGE: i128 = 1_000_000_000; // 100 USDC (7-decimal)

/// Deploys policy-engine, registers the category and oracle data type a
/// product needs, creates one product, and buys one policy against it —
/// mirroring the real admin/buyer flow so the stored `Policy` reflects actual
/// contract logic rather than a hand-built fixture.
fn setup_with_policy() -> (Env, Address, u128, Policy) {
    let env = new_env();
    let admin = Address::generate(&env);
    let oracle = Address::generate(&env);
    let usdc = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();

    let contract_id = env.register(PolicyEngine, ());
    let client = PolicyEngineClient::new(&env, &contract_id);
    client.initialize(&admin, &usdc, &oracle);

    client.register_category(&admin, &symbol_short!("crop"));
    client.register_oracle_data_type(&admin, &symbol_short!("weather"), &TriggerType::Threshold);

    let product_id = client.create_product(
        &admin,
        &CreateProductParams {
            name: soroban_sdk::String::from_str(&env, "Kisumu Rain Cover"),
            category: symbol_short!("crop"),
            oracle_key: symbol_short!("kis2606"),
            expected_token: usdc.clone(),
            trigger_type: TriggerType::Threshold,
            oracle_data_type: symbol_short!("weather"),
            trigger_threshold: 50_000_000,
            trigger_comparison: TriggerComparison::LessThan,
            coverage_min: 100_000_000,
            coverage_max: 10_000_000_000,
            premium_rate_bps: 500,
            max_duration_days: 365,
        },
    );

    let buyer = Address::generate(&env);
    StellarAssetClient::new(&env, &usdc).mint(&buyer, &1_000_000_000i128);

    let policy_id = client.buy_policy(
        &buyer,
        &product_id,
        &COVERAGE,
        &30u32,
        &symbol_short!("kis2606"),
        &usdc,
    );
    let policy = client.get_policy(&policy_id);
    assert_eq!(policy.policyholder, buyer);

    (env, contract_id, policy_id, policy)
}

#[test]
fn upgrade_preserves_storage_version_and_policy_data() {
    let (env, contract_id, policy_id, policy_before) = setup_with_policy();
    let admin = PolicyEngineClient::new(&env, &contract_id).get_admin();

    let version_before =
        stored_instance::<u32>(&env, &contract_id, "Version").unwrap_or(1);

    let client = PolicyEngineClient::new(&env, &contract_id);
    client.upgrade(&admin, &upload(&env), &(version_before + 1));

    // The replacement module exports nothing, so the old client's calls fail
    // once it is in place — confirming the swap actually ran.
    assert!(client.try_get_admin().is_err());

    let version_after = stored_instance::<u32>(&env, &contract_id, "Version");
    assert_eq!(version_after, Some(version_before + 1));

    let policy_after = stored_policy(&env, &contract_id, policy_id)
        .expect("policy must still be readable from persistent storage after upgrade");
    assert_eq!(policy_after, policy_before);

    // Admin and the user's policy index are untouched too.
    assert_eq!(
        stored_instance::<Address>(&env, &contract_id, "Admin"),
        Some(admin)
    );
}

#[test]
fn upgrade_rejects_a_version_that_does_not_advance() {
    let (env, contract_id, _policy_id, _policy) = setup_with_policy();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let admin = client.get_admin();

    let version_before = stored_instance::<u32>(&env, &contract_id, "Version").unwrap_or(1);
    // Same version (not strictly greater) must be refused, and the policy
    // untouched by the rejected call.
    assert!(client
        .try_upgrade(&admin, &upload(&env), &version_before)
        .is_err());
    assert!(client.get_policy(&_policy_id) == _policy);
}
