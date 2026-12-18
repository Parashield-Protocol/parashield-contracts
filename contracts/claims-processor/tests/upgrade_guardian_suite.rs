//! Issue #983: one upgrade / admin-transfer suite run against all four core
//! contracts, so a divergence in the guardian multisig pattern fails a test.
//!
//! It lives in claims-processor because that crate already depends on the
//! other three.
#![cfg(test)]

use parashield_claims_processor::{ClaimsProcessor, ClaimsProcessorClient};
use parashield_common::ADMIN_TRANSFER_TIMELOCK;
use parashield_oracle_verifier::{OracleVerifier, OracleVerifierClient};
use parashield_policy_engine::{PolicyEngine, PolicyEngineClient};
use parashield_risk_pool::{RiskPool, RiskPoolClient};
use soroban_sdk::{
    symbol_short,
    testutils::{Address as _, Ledger},
    token::StellarAssetClient,
    Address, Bytes, BytesN, Env, Symbol,
};

/// Smallest module the host accepts as a contract: the Wasm header plus a
/// `contractenvmetav0` section declaring protocol 22.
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

/// Read a unit-variant `StorageKey` from instance storage. Works after an
/// upgrade, when the old contract's getters no longer exist.
fn stored<T: soroban_sdk::TryFromVal<Env, soroban_sdk::Val>>(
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

fn token(env: &Env, admin: &Address) -> Address {
    env.register_stellar_asset_contract_v2(admin.clone())
        .address()
}

macro_rules! guardian_suite {
    (
        $name:ident, $client:ident,
        setup: |$env:ident, $admin:ident| $setup:expr,
        upgrade_args: ($($version:expr)?),
        stored_version: $stored_version:expr
    ) => {
        mod $name {
            use super::*;

            fn setup() -> (Env, Address, $client<'static>) {
                let $env = new_env();
                let $admin = Address::generate(&$env);
                let id = $setup;
                let client = $client::new(&$env, &id);
                ($env, $admin, client)
            }

            /// Two-of-three guardians.
            fn with_guardians(env: &Env, admin: &Address, client: &$client) -> [Address; 3] {
                let g = [
                    Address::generate(env),
                    Address::generate(env),
                    Address::generate(env),
                ];
                client.set_guardians(admin, &soroban_sdk::vec![env, g[0].clone(), g[1].clone(), g[2].clone()], &2);
                g
            }

            fn is_upgraded(env: &Env, client: &$client) -> bool {
                // The replacement module exports nothing, so calls fail once it runs.
                let upgraded = client.try_get_admin().is_err();
                if upgraded {
                    assert_eq!(stored::<u32>(env, &client.address, "Version"), $stored_version);
                }
                upgraded
            }

            // ── Upgrade ──────────────────────────────────────────────────

            #[test]
            fn admin_upgrades_alone_without_guardians_and_storage_survives() {
                let (env, admin, client) = setup();
                client.upgrade(&admin, &upload(&env) $(, &$version)?);
                assert!(is_upgraded(&env, &client));
                assert_eq!(stored(&env, &client.address, "Admin"), Some(admin));
            }

            #[test]
            fn upgrade_waits_for_guardian_threshold_and_storage_survives() {
                let (env, admin, client) = setup();
                let g = with_guardians(&env, &admin, &client);
                let hash = upload(&env);

                client.upgrade(&admin, &hash $(, &$version)?);
                assert!(!is_upgraded(&env, &client));
                client.approve_upgrade(&g[0], &hash);
                assert!(!is_upgraded(&env, &client));
                client.approve_upgrade(&g[1], &hash);

                assert!(is_upgraded(&env, &client));
                assert_eq!(stored(&env, &client.address, "Admin"), Some(admin));
                assert_eq!(stored::<u32>(&env, &client.address, "GuardianThreshold"), Some(2));
            }

            #[test]
            fn upgrade_rejects_duplicate_outsider_and_mismatched_approvals() {
                let (env, admin, client) = setup();
                let g = with_guardians(&env, &admin, &client);
                let hash = upload(&env);
                client.upgrade(&admin, &hash $(, &$version)?);

                client.approve_upgrade(&g[0], &hash);
                assert!(client.try_approve_upgrade(&g[0], &hash).is_err());
                assert!(client.try_approve_upgrade(&admin, &hash).is_err());
                let other = BytesN::from_array(&env, &[7; 32]);
                assert!(client.try_approve_upgrade(&g[1], &other).is_err());
                assert_eq!(client.get_pending_upgrade().unwrap().approvals.len(), 1);
            }

            #[test]
            fn cancelled_upgrade_cannot_be_approved() {
                let (env, admin, client) = setup();
                let g = with_guardians(&env, &admin, &client);
                let hash = upload(&env);
                client.upgrade(&admin, &hash $(, &$version)?);

                assert!(client.try_cancel_pending_upgrade(&g[0]).is_err());
                client.cancel_pending_upgrade(&admin);
                assert!(client.get_pending_upgrade().is_none());
                assert!(client.try_approve_upgrade(&g[0], &hash).is_err());
            }

            #[test]
            fn only_admin_can_start_an_upgrade() {
                let (env, _admin, client) = setup();
                let outsider = Address::generate(&env);
                assert!(client.try_upgrade(&outsider, &upload(&env) $(, &$version)?).is_err());
            }

            // ── Admin transfer ───────────────────────────────────────────

            #[test]
            fn admin_transfer_uses_the_shared_timelock() {
                let (env, admin, client) = setup();
                let next = Address::generate(&env);
                client.propose_new_admin(&admin, &next);
                let armed = env.ledger().timestamp();
                assert_eq!(client.get_pending_admin_since(), armed);

                env.ledger().set_timestamp(armed + ADMIN_TRANSFER_TIMELOCK - 1);
                assert!(client.try_accept_admin(&next).is_err());
                assert_eq!(client.get_admin(), admin);

                env.ledger().set_timestamp(armed + ADMIN_TRANSFER_TIMELOCK);
                client.accept_admin(&next);
                assert_eq!(client.get_admin(), next);
            }

            #[test]
            fn admin_transfer_timelock_starts_at_the_final_guardian_approval() {
                let (env, admin, client) = setup();
                let g = with_guardians(&env, &admin, &client);
                let next = Address::generate(&env);
                let outsider = Address::generate(&env);
                client.propose_new_admin(&admin, &next);
                client.approve_admin_change(&g[0], &next);
                assert!(client.try_approve_admin_change(&g[0], &next).is_err());
                assert!(client.try_approve_admin_change(&outsider, &next).is_err());
                assert!(client.try_approve_admin_change(&g[1], &outsider).is_err());

                // Below threshold nothing is armed, however long it waits.
                let armed = env.ledger().timestamp() + 2 * ADMIN_TRANSFER_TIMELOCK;
                env.ledger().set_timestamp(armed);
                assert!(client.try_accept_admin(&next).is_err());

                client.approve_admin_change(&g[1], &next);
                assert_eq!(client.get_pending_admin_since(), armed);
                env.ledger().set_timestamp(armed + ADMIN_TRANSFER_TIMELOCK - 1);
                assert!(client.try_accept_admin(&next).is_err());
                env.ledger().set_timestamp(armed + ADMIN_TRANSFER_TIMELOCK);
                client.accept_admin(&next);
                assert_eq!(client.get_admin(), next);
            }

            #[test]
            fn pending_admin_change_cannot_be_replaced_but_can_be_cancelled() {
                let (env, admin, client) = setup();
                let g = with_guardians(&env, &admin, &client);
                let first = Address::generate(&env);
                let second = Address::generate(&env);
                client.propose_new_admin(&admin, &first);
                client.approve_admin_change(&g[0], &first);
                assert!(client.try_propose_new_admin(&admin, &second).is_err());

                assert!(client.try_cancel_pending_admin_change(&g[0]).is_err());
                client.cancel_pending_admin_change(&admin);
                assert!(client.try_approve_admin_change(&g[1], &first).is_err());
                client.propose_new_admin(&admin, &second);
            }
        }
    };
}

guardian_suite!(
    claims_processor, ClaimsProcessorClient,
    setup: |env, admin| {
        let id = env.register(ClaimsProcessor, ());
        ClaimsProcessorClient::new(&env, &id).initialize(
            &admin,
            &Address::generate(&env),
            &Address::generate(&env),
            &Address::generate(&env),
            &3600,
        );
        id
    },
    upgrade_args: (2u32),
    stored_version: Some(2)
);

guardian_suite!(
    policy_engine, PolicyEngineClient,
    setup: |env, admin| {
        let id = env.register(PolicyEngine, ());
        let usdc = token(&env, &admin);
        // `initialize` probes the token with a 1-stroop self-transfer.
        StellarAssetClient::new(&env, &usdc).mint(&id, &1);
        PolicyEngineClient::new(&env, &id).initialize(
            &admin,
            &usdc,
            &Address::generate(&env),
        );
        id
    },
    upgrade_args: (2u32),
    stored_version: Some(2)
);

guardian_suite!(
    risk_pool, RiskPoolClient,
    setup: |env, admin| {
        let id = env.register(RiskPool, ());
        RiskPoolClient::new(&env, &id).initialize(
            &admin,
            &token(&env, &admin),
            &Address::generate(&env),
            &token(&env, &admin),
            &symbol_short!("crop"),
            &Address::generate(&env),
            &Address::generate(&env),
        );
        id
    },
    upgrade_args: (2u32),
    stored_version: Some(2)
);

// oracle-verifier has no storage version, so its `upgrade` takes only a hash.
guardian_suite!(
    oracle_verifier, OracleVerifierClient,
    setup: |env, admin| {
        let id = env.register(OracleVerifier, ());
        OracleVerifierClient::new(&env, &id).initialize(&admin);
        id
    },
    upgrade_args: (),
    stored_version: None
);
