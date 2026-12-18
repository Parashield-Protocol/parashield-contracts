#![cfg(test)]

// Verifies that accept_admin succeeds when now == since + ADMIN_TRANSFER_TIMELOCK.
// The guard is `timestamp < since + timelock`, so equality must pass through.

use parashield_common::ADMIN_TRANSFER_TIMELOCK;
use parashield_policy_engine::{PolicyEngine, PolicyEngineClient};
use soroban_sdk::{
    testutils::{Address as _, Ledger},
    token::StellarAssetClient,
    Address, Env,
};

const PROPOSE_TS: u64 = 1_000_000;

fn setup() -> (Env, Address, PolicyEngineClient<'static>) {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().set_timestamp(PROPOSE_TS);

    let admin = Address::generate(&env);
    let usdc = env.register_stellar_asset_contract_v2(admin.clone()).address();
    // initialize requires a C-address for the oracle; use a registered contract as placeholder.
    let oracle_placeholder = env.register_stellar_asset_contract_v2(admin.clone()).address();

    let id = env.register(PolicyEngine, ());
    // initialize validates the token with a 1-stroop self-transfer; mint first.
    StellarAssetClient::new(&env, &usdc).mint(&id, &1i128);

    let client = PolicyEngineClient::new(&env, &id);
    client.initialize(&admin, &usdc, &oracle_placeholder);
    (env, admin, client)
}

#[test]
fn accept_admin_succeeds_at_exact_timelock_boundary() {
    let (env, admin, client) = setup();
    let new_admin = Address::generate(&env);

    // Propose at PROPOSE_TS; since = PROPOSE_TS.
    client.propose_new_admin(&admin, &new_admin);

    // Set clock to exactly since + ADMIN_TRANSFER_TIMELOCK.
    // The check is `timestamp < since + timelock`, so this must succeed.
    env.ledger().with_mut(|l| l.timestamp = PROPOSE_TS + ADMIN_TRANSFER_TIMELOCK);

    client.accept_admin(&new_admin);
    assert_eq!(client.get_admin(), new_admin);
}

#[test]
fn accept_admin_fails_one_second_before_boundary() {
    let (env, admin, client) = setup();
    let new_admin = Address::generate(&env);

    client.propose_new_admin(&admin, &new_admin);

    // One second before the boundary: must still be rejected.
    env.ledger()
        .with_mut(|l| l.timestamp = PROPOSE_TS + ADMIN_TRANSFER_TIMELOCK - 1);

    assert!(
        client.try_accept_admin(&new_admin).is_err(),
        "accept_admin must fail one second before the timelock expires"
    );
}
