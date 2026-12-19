use super::*;
use parashield_common::ZERO_ADDRESS;
use soroban_sdk::{
    symbol_short,
    testutils::{Address as _, Ledger},
    token::{Client as TokenClient, StellarAssetClient},
    Env, String as SorobanString,
};

const COVERAGE: i128 = 1_000_000_000; // 100 USDC (7-decimal)
                                      // const PREMIUM:  i128 =    50_000_000; //   5 USDC (5% rate) - now computed with duration

fn setup() -> (Env, Address, Address, Address, Address) {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let oracle = Address::generate(&env);

    // Deploy a real SAC test token for USDC
    let usdc = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();

    let contract_id = env.register(PolicyEngine, ());
    PolicyEngineClient::new(&env, &contract_id).initialize(&admin, &usdc, &oracle);

    (env, admin, oracle, usdc, contract_id)
}

fn create_crop_product(_env: &Env, client: &PolicyEngineClient, admin: &Address) -> u128 {
    client.create_product(
        admin,
        &CreateProductParams {
            name: symbol_short!("crop_kism"),
            category: symbol_short!("crop"),
            oracle_key: symbol_short!("kis2606"), payment_token: w.usdc.address.clone(), expected_token: w.usdc.address.clone(),
            trigger_type: TriggerType::Threshold,
            oracle_data_type: symbol_short!("weather"),
            trigger_threshold: 50_000_000,
            trigger_comparison: TriggerComparison::LessThan,
            coverage_min: 100_000_000,
            coverage_max: 10_000_000_000,
            premium_rate_bps: 500,
            max_duration_days: 365,
        },
    )
}

// ── Initialization ────────────────────────────────────────────────────────────

#[test]
fn test_initialize_sets_admin_and_oracle() {
    let (env, admin, oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    assert_eq!(client.get_admin(), admin);
    assert_eq!(client.get_oracle(), oracle);
}

#[test]
fn claims_processor_can_only_be_set_once() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let first = Address::generate(&env);
    let second = Address::generate(&env);

    client.set_claims_processor(&admin, &first);
    let result = client.try_set_claims_processor(&admin, &second);

    assert_eq!(
        result.unwrap_err().unwrap(),
        soroban_sdk::Error::from_contract_error(Error::AlreadyInitialized as u32)
    );
}

#[test]
fn test_initialize_accepts_any_address_type() {
    // Soroban's Address type is inherently valid; no prefix validation needed.
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let usdc = env
        .register_stellar_asset_contract_v2(Address::generate(&env))
        .address();
    let oracle = env
        .register_stellar_asset_contract_v2(Address::generate(&env))
        .address();
    let contract_id = env.register(PolicyEngine, ());
    PolicyEngineClient::new(&env, &contract_id).initialize(&admin, &usdc, &oracle);
    assert_eq!(
        PolicyEngineClient::new(&env, &contract_id).get_admin(),
        admin
    );
}

/// Issue #646: `initialize` must reject a non-contract oracle_address.
/// Passing a 'G'-prefixed account address must fail with InvalidAddress (#25).
#[test]
#[should_panic(expected = "Error(Contract, #25)")]
fn test_initialize_rejects_account_address_as_oracle() {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let usdc = env
        .register_stellar_asset_contract_v2(Address::generate(&env))
        .address();
    // Use the Stellar zero account address (G-prefix) as the oracle — must be rejected.
    let account_oracle = Address::from_string(&SorobanString::from_str(
        &env,
        "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF",
    ));
    let contract_id = env.register(PolicyEngine, ());
    PolicyEngineClient::new(&env, &contract_id).initialize(&admin, &usdc, &account_oracle);
}

#[test]
#[should_panic(expected = "Error(Contract, #17)")]
fn test_initialize_with_non_token_usdc() {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);

    // Register some random non-token contract (e.g. PolicyEngine itself) and use it as USDC
    let fake_usdc = env.register(PolicyEngine, ());
    let oracle = env.register(PolicyEngine, ());

    let contract_id = env.register(PolicyEngine, ());
    PolicyEngineClient::new(&env, &contract_id).initialize(&admin, &fake_usdc, &oracle);
}

#[test]
#[should_panic(expected = "Error(Contract, #1)")]
fn test_double_initialize_panics() {
    let (env, admin, oracle, usdc, contract_id) = setup();
    PolicyEngineClient::new(&env, &contract_id).initialize(&admin, &usdc, &oracle);
}

#[test]
#[should_panic(expected = "Error(Contract, #35)")]
fn test_create_product_binary_invalid_comparison_panics() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let params = CreateProductParams {
        name: symbol_short!("flight_1"),
        category: symbol_short!("flight"),
        oracle_key: symbol_short!("f123"),
        trigger_type: TriggerType::Binary,
        oracle_data_type: symbol_short!("flight"),
        trigger_threshold: 1_000_000,
        trigger_comparison: TriggerComparison::LessThan,
        coverage_min: 100_000_000,
        coverage_max: 10_000_000_000,
        premium_rate_bps: 500,
        max_duration_days: 365,
    };
    client.create_product(&admin, &params);
}

#[test]
#[should_panic(expected = "Error(Contract, #35)")]
fn test_create_product_threshold_invalid_comparison_panics() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let params = CreateProductParams {
        name: symbol_short!("crop_1"),
        category: symbol_short!("crop"),
        oracle_key: symbol_short!("c123"),
        trigger_type: TriggerType::Threshold,
        oracle_data_type: symbol_short!("weather"),
        trigger_threshold: 50_000_000,
        trigger_comparison: TriggerComparison::Equal,
        coverage_min: 100_000_000,
        coverage_max: 10_000_000_000,
        premium_rate_bps: 500,
        max_duration_days: 365,
    };
    client.create_product(&admin, &params);
}

// ── Product management ────────────────────────────────────────────────────────

#[test]
fn test_create_product_returns_id() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let id = create_crop_product(&env, &client, &admin);
    assert_eq!(id, 1);
    let products = client.get_active_products();
    assert_eq!(products.len(), 1);
}

#[test]
fn max_products_per_pool_blocks_unbounded_category_growth() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    client.set_max_products_per_pool(&admin, &2u32);

    let mut params = CreateProductParams {
        name: symbol_short!("crop_a"),
        category: symbol_short!("crop"),
        oracle_key: symbol_short!("kis2606"), payment_token: w.usdc.address.clone(), expected_token: w.usdc.address.clone(),
        trigger_type: TriggerType::Threshold,
        oracle_data_type: symbol_short!("weather"),
        trigger_threshold: 50_000_000,
        trigger_comparison: TriggerComparison::LessThan,
        coverage_min: 100_000_000,
        coverage_max: 10_000_000_000,
        premium_rate_bps: 500,
        max_duration_days: 365,
    };

    client.create_product(&admin, &params);
    params.name = symbol_short!("crop_b");
    params.oracle_key = symbol_short!("kis2607");
    client.create_product(&admin, &params);

    assert_eq!(client.get_pool_product_count(&symbol_short!("crop")), 2);
    params.name = symbol_short!("crop_c");
    params.oracle_key = symbol_short!("kis2608");
    let result = client.try_create_product(&admin, &params);
    assert!(result.is_err());
}

#[test]
fn deprecating_product_releases_pool_product_slot() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    client.set_max_products_per_pool(&admin, &1u32);

    let mut params = CreateProductParams {
        name: symbol_short!("crop_a"),
        category: symbol_short!("crop"),
        oracle_key: symbol_short!("kis2606"), payment_token: w.usdc.address.clone(), expected_token: w.usdc.address.clone(),
        trigger_type: TriggerType::Threshold,
        oracle_data_type: symbol_short!("weather"),
        trigger_threshold: 50_000_000,
        trigger_comparison: TriggerComparison::LessThan,
        coverage_min: 100_000_000,
        coverage_max: 10_000_000_000,
        premium_rate_bps: 500,
        max_duration_days: 365,
    };

    let first = client.create_product(&admin, &params);
    client.deprecate_product(&admin, &first);
    assert_eq!(client.get_pool_product_count(&symbol_short!("crop")), 0);

    params.name = symbol_short!("crop_b");
    params.oracle_key = symbol_short!("kis2607");
    let second = client.create_product(&admin, &params);
    assert_eq!(second, 2);
    assert_eq!(client.get_pool_product_count(&symbol_short!("crop")), 1);
}

#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn test_non_admin_cannot_create_product() {
    let (env, _admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let impostor = Address::generate(&env);
    create_crop_product(&env, &client, &impostor);
}

#[test]
#[should_panic(expected = "Error(Contract, #5)")]
fn test_pause_product_blocks_purchase() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);
    client.pause_product(&admin, &pid);

    let buyer = Address::generate(&env);
    StellarAssetClient::new(&env, &usdc).mint(&buyer, &1_000_000_000i128);
    client.buy_policy(&buyer, &pid, &COVERAGE, &30u32, &symbol_short!("kis2606"));
}

// ── Policy purchase ───────────────────────────────────────────────────────────

#[test]
fn test_buy_policy_transfers_premium() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);

    let buyer = Address::generate(&env);
    StellarAssetClient::new(&env, &usdc).mint(&buyer, &1_000_000_000i128);
    let buyer_before = TokenClient::new(&env, &usdc).balance(&buyer);

    let duration_days = 30u32;
    let numerator = COVERAGE
        .checked_mul(500i128) // premium_rate_bps = 500
        .expect("overflow")
        .checked_mul(duration_days as i128)
        .expect("overflow");
    let divisor = 365i128 * 10_000;
    let expected_premium = (numerator + divisor - 1) / divisor;
    assert_eq!(expected_premium, 4_109_590);
    client.buy_policy(
        &buyer,
        &pid,
        &COVERAGE,
        &duration_days,
        &symbol_short!("kis2606"),
    );

    let buyer_after = TokenClient::new(&env, &usdc).balance(&buyer);
    let contract_bal = client.get_contract_balance();

    assert_eq!(buyer_before - buyer_after, expected_premium);
    assert_eq!(contract_bal, expected_premium);
}

#[test]
fn test_buy_policy_records_correct_fields() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);

    let buyer = Address::generate(&env);
    StellarAssetClient::new(&env, &usdc).mint(&buyer, &1_000_000_000i128);

    let duration_days = 30u32;
    let expected_premium = COVERAGE
        .checked_mul(500i128) // premium_rate_bps = 500
        .expect("overflow")
        .checked_mul(duration_days as i128)
        .expect("overflow")
        .checked_div(365)
        .expect("div by zero")
        .checked_div(10_000)
        .expect("div by zero");

    env.ledger().with_mut(|l| l.timestamp = 1_748_736_000); // fixed timestamp

    let policy_id = client.buy_policy(
        &buyer,
        &pid,
        &COVERAGE,
        &duration_days,
        &symbol_short!("kis2606"),
    );
    let policy = client.get_policy(&policy_id);

    assert_eq!(policy.policyholder, buyer);
    assert_eq!(policy.coverage_amount, COVERAGE);
    assert_eq!(policy.premium_paid, expected_premium);
    assert_eq!(policy.status, PolicyStatus::Active);
    assert_eq!(
        policy.end_time,
        1_748_736_000u64 + (duration_days as u64) * 86_400
    );
}

/// Issue #522: `buy_policy` takes no start time; a policy always starts at the
/// current ledger time and can never be backdated.
#[test]
fn test_buy_policy_start_time_is_current_ledger_time() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);
    let buyer = Address::generate(&env);
    StellarAssetClient::new(&env, &usdc).mint(&buyer, &1_000_000_000i128);

    env.ledger().with_mut(|l| l.timestamp = 1_748_736_000);
    let first = client.buy_policy(&buyer, &pid, &COVERAGE, &30u32, &symbol_short!("kis2606"));
    env.ledger().with_mut(|l| l.timestamp = 1_748_736_000 + 86_400);
    let second = client.buy_policy(&buyer, &pid, &COVERAGE, &30u32, &symbol_short!("kis2606"));

    let p1 = client.get_policy(&first);
    let p2 = client.get_policy(&second);
    assert_eq!(p1.start_time, 1_748_736_000);
    assert_eq!(p2.start_time, 1_748_736_000 + 86_400);
    assert!(p2.start_time >= p1.start_time);
}

/// Issue #522: a scheduled policy starts at the requested future time.
#[test]
fn test_buy_policy_scheduled_future_start() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);
    let buyer = Address::generate(&env);
    StellarAssetClient::new(&env, &usdc).mint(&buyer, &1_000_000_000i128);

    env.ledger().with_mut(|l| l.timestamp = 1_748_736_000);
    let start = 1_748_736_000 + 7 * 86_400;
    let id = client.buy_policy_scheduled(
        &buyer, &pid, &COVERAGE, &30u32, &symbol_short!("kis2606"), &start,
    );
    let p = client.get_policy(&id);
    assert_eq!(p.start_time, start);
    assert_eq!(p.end_time, start + 30 * 86_400);
    assert_eq!(p.created_at, 1_748_736_000);
}

/// Issue #522: a start equal to the current ledger time is accepted.
#[test]
fn test_buy_policy_scheduled_start_now_ok() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);
    let buyer = Address::generate(&env);
    StellarAssetClient::new(&env, &usdc).mint(&buyer, &1_000_000_000i128);

    env.ledger().with_mut(|l| l.timestamp = 1_748_736_000);
    let id = client.buy_policy_scheduled(
        &buyer, &pid, &COVERAGE, &30u32, &symbol_short!("kis2606"), &1_748_736_000u64,
    );
    assert_eq!(client.get_policy(&id).start_time, 1_748_736_000);
}

/// Issue #522: a backdated start is rejected and no premium is taken.
#[test]
fn test_buy_policy_scheduled_past_start_rejected() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);
    let buyer = Address::generate(&env);
    StellarAssetClient::new(&env, &usdc).mint(&buyer, &1_000_000_000i128);

    env.ledger().with_mut(|l| l.timestamp = 1_748_736_000);
    let res = client.try_buy_policy_scheduled(
        &buyer, &pid, &COVERAGE, &30u32, &symbol_short!("kis2606"), &1_748_735_999u64,
    );
    assert_eq!(res.unwrap_err().unwrap(), soroban_sdk::Error::from_contract_error(Error::InvalidStartTime as u32));
    assert_eq!(TokenClient::new(&env, &usdc).balance(&buyer), 1_000_000_000i128);
}

/// Issue #576: the admin cannot buy a policy on a product they control.
#[test]
fn test_admin_cannot_buy_policy() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);
    StellarAssetClient::new(&env, &usdc).mint(&admin, &1_000_000_000i128);

    let result = client.try_buy_policy(
        &admin, &pid, &COVERAGE, &30u32, &symbol_short!("kis2606"),
    );
    assert_eq!(
        result.unwrap_err().unwrap(),
        soroban_sdk::Error::from_contract_error(Error::AdminCannotBuyPolicy as u32)
    );
}

#[test]
fn test_settlement_roles_cannot_buy_policy() {
    let (env, admin, oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);
    let guardian = Address::generate(&env);
    let claims_processor = Address::generate(&env);
    client.set_oracle_guardian(&admin, &guardian);
    client.set_claims_processor(&admin, &claims_processor);
    StellarAssetClient::new(&env, &usdc).mint(&guardian, &1_000_000_000i128);
    StellarAssetClient::new(&env, &usdc).mint(&claims_processor, &1_000_000_000i128);

    for buyer in [oracle, guardian, claims_processor].iter() {
        let result = client.try_buy_policy(
            buyer,
            &pid,
            &COVERAGE,
            &30u32,
            &symbol_short!("kis2606"),
        );
        assert_eq!(
            result.unwrap_err().unwrap(),
            soroban_sdk::Error::from_contract_error(
                Error::PrivilegedAddressCannotBuyPolicy as u32
            )
        );
    }
}

#[test]
fn test_buy_policy_appears_in_user_list() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);

    let buyer = Address::generate(&env);
    StellarAssetClient::new(&env, &usdc).mint(&buyer, &5_000_000_000i128);

    client.buy_policy(&buyer, &pid, &COVERAGE, &30u32, &symbol_short!("kis2606"));
    client.buy_policy(&buyer, &pid, &COVERAGE, &60u32, &symbol_short!("kis2607"));

    let policies = client.get_user_policies(&buyer, &0u32, &10u32);
    assert_eq!(policies.len(), 2);
}

#[test]
#[should_panic(expected = "Error(Contract, #8)")]
fn test_coverage_below_min_panics() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);

    let buyer = Address::generate(&env);
    StellarAssetClient::new(&env, &usdc).mint(&buyer, &1_000_000_000i128);
    // coverage_min is 100_000_000; send 50_000_000 (5 USDC) — should panic
    client.buy_policy(
        &buyer,
        &pid,
        &50_000_000i128,
        &30u32,
        &symbol_short!("kis2606"),
    );
}

#[test]
#[should_panic(expected = "Error(Contract, #8)")]
fn test_coverage_above_max_panics() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);

    let buyer = Address::generate(&env);
    StellarAssetClient::new(&env, &usdc).mint(&buyer, &100_000_000_000i128);
    // coverage_max is 10_000_000_000; send 10_000_000_001 — should panic
    client.buy_policy(
        &buyer,
        &pid,
        &10_000_000_001i128,
        &30u32,
        &symbol_short!("kis2606"),
    );
}

#[test]
#[should_panic(expected = "Error(Contract, #9)")]
fn test_duration_above_max_panics() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);

    let buyer = Address::generate(&env);
    StellarAssetClient::new(&env, &usdc).mint(&buyer, &1_000_000_000i128);
    // max_duration_days is 365; request 400 days
    client.buy_policy(&buyer, &pid, &COVERAGE, &400u32, &symbol_short!("kis2606"));
}

// ── Issue #46: max_duration_days validation ─────────────────────────────────────

/// max_duration_days of 0 must be rejected with InvalidDurationRange (#19).
#[test]
#[should_panic(expected = "Error(Contract, #19)")]
fn test_create_product_zero_duration_panics() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    client.create_product(
        &admin,
        &CreateProductParams {
            name: symbol_short!("bad"),
            category: symbol_short!("crop"),
            oracle_key: symbol_short!("kis2606"), payment_token: w.usdc.address.clone(), expected_token: w.usdc.address.clone(),
            trigger_type: TriggerType::Threshold,
            oracle_data_type: symbol_short!("weather"),
            trigger_threshold: 50_000_000,
            trigger_comparison: TriggerComparison::LessThan,
            coverage_min: 100_000_000,
            coverage_max: 10_000_000_000,
            premium_rate_bps: 500,
            max_duration_days: 0, // ← invalid: zero
        },
    );
}

/// max_duration_days > 3650 (10 years) must be rejected with InvalidDurationRange (#19).
#[test]
#[should_panic(expected = "Error(Contract, #19)")]
fn test_create_product_duration_too_long_panics() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    client.create_product(
        &admin,
        &CreateProductParams {
            name: symbol_short!("bad"),
            category: symbol_short!("crop"),
            oracle_key: symbol_short!("kis2606"), payment_token: w.usdc.address.clone(), expected_token: w.usdc.address.clone(),
            trigger_type: TriggerType::Threshold,
            oracle_data_type: symbol_short!("weather"),
            trigger_threshold: 50_000_000,
            trigger_comparison: TriggerComparison::LessThan,
            coverage_min: 100_000_000,
            coverage_max: 10_000_000_000,
            premium_rate_bps: 500,
            max_duration_days: 3651, // ← invalid: exceeds 10 years
        },
    );
}

/// Valid max_duration_days values (1-3650) should be accepted.
#[test]
fn test_create_product_valid_duration_succeeds() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);

    // Test minimum valid duration (1 day)
    let id1 = client.create_product(
        &admin,
        &CreateProductParams {
            name: symbol_short!("min"),
            category: symbol_short!("crop"),
            oracle_key: symbol_short!("kis2606"), payment_token: w.usdc.address.clone(), expected_token: w.usdc.address.clone(),
            trigger_type: TriggerType::Threshold,
            oracle_data_type: symbol_short!("weather"),
            trigger_threshold: 50_000_000,
            trigger_comparison: TriggerComparison::LessThan,
            coverage_min: 100_000_000,
            coverage_max: 10_000_000_000,
            premium_rate_bps: 500,
            max_duration_days: 1,
        },
    );
    assert_eq!(id1, 1);

    // Test maximum valid duration (3650 days = 10 years)
    let id2 = client.create_product(
        &admin,
        &CreateProductParams {
            name: symbol_short!("max"),
            category: symbol_short!("crop"),
            oracle_key: symbol_short!("kis2607"),
            trigger_type: TriggerType::Threshold,
            oracle_data_type: symbol_short!("weather"),
            trigger_threshold: 50_000_000,
            trigger_comparison: TriggerComparison::LessThan,
            coverage_min: 100_000_000,
            coverage_max: 10_000_000_000,
            premium_rate_bps: 500,
            max_duration_days: 3650,
        },
    );
    assert_eq!(id2, 2);
}

// ── Policy cancellation ───────────────────────────────────────────────────────

#[test]
fn test_cancel_policy_refunds_premium() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);

    let buyer = Address::generate(&env);
    StellarAssetClient::new(&env, &usdc).mint(&buyer, &1_000_000_000i128);
    let buyer_before = TokenClient::new(&env, &usdc).balance(&buyer);

    let policy_id = client.buy_policy(&buyer, &pid, &COVERAGE, &30u32, &symbol_short!("kis2606"));
    client.cancel_policy(&buyer, &policy_id, &soroban_sdk::Bytes::new(&env));

    let buyer_after = TokenClient::new(&env, &usdc).balance(&buyer);
    assert_eq!(buyer_after, buyer_before); // premium returned in full
    assert_eq!(
        client.get_policy(&policy_id).status,
        PolicyStatus::Cancelled
    );
}

/// Cancelling a policy after its end_time has passed (expired policy) refunds 0.
/// This tests the elapsed.min(total_duration) capping logic to ensure refund is 0
/// when elapsed >= total_duration.
#[test]
fn test_cancel_expired_policy_after_end_time() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);

    let buyer = Address::generate(&env);
    StellarAssetClient::new(&env, &usdc).mint(&buyer, &1_000_000_000i128);

    // Set timestamp and create a 30-day policy
    env.ledger().with_mut(|l| l.timestamp = 1_000_000);
    let policy_id = client.buy_policy(&buyer, &pid, &COVERAGE, &30u32, &symbol_short!("kis2606"));

    let policy = client.get_policy(&policy_id);
    let end_time = policy.end_time;
    
    // Advance time well past the policy end_time (simulate an expired policy)
    let days_past_expiry = 10u64;
    let new_timestamp = end_time + (days_past_expiry * 86_400);
    env.ledger().with_mut(|l| l.timestamp = new_timestamp);

    let buyer_before = TokenClient::new(&env, &usdc).balance(&buyer);
    
    // Cancel the expired policy
    let refund = client.cancel_policy(&buyer, &policy_id, &soroban_sdk::Bytes::new(&env));
    assert_eq!(refund, 0, "fully-elapsed policy must refund nothing");
    assert_eq!(
        client.get_policy(&policy_id).status,
        PolicyStatus::Cancelled
    );
}

#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn test_non_policyholder_cannot_cancel() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);
    let buyer = Address::generate(&env);
    let impostor = Address::generate(&env);
    StellarAssetClient::new(&env, &usdc).mint(&buyer, &1_000_000_000i128);
    let policy_id = client.buy_policy(&buyer, &pid, &COVERAGE, &30u32, &symbol_short!("kis2606"));
    client.cancel_policy(&impostor, &policy_id, &soroban_sdk::Bytes::new(&env));
}

// ── Re-entrancy / double-processing guard (Issue #1) ─────────────────────────

#[test]
fn test_pay_claim_transfers_usdc() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);
    let buyer = Address::generate(&env);

    // Buyer needs initial funds to buy policy
    StellarAssetClient::new(&env, &usdc).mint(&buyer, &10_000_000_000i128);
    // Contract needs funds to pay out the coverage
    StellarAssetClient::new(&env, &usdc).mint(&contract_id, &10_000_000_000i128);

    let claims_processor = Address::generate(&env);
    client.set_claims_processor(&admin, &claims_processor);

    let policy_id = client.buy_policy(&buyer, &pid, &COVERAGE, &30u32, &symbol_short!("kis2606"));

    let buyer_balance_before = TokenClient::new(&env, &usdc).balance(&buyer);
    let contract_balance_before = TokenClient::new(&env, &usdc).balance(&contract_id);

    client.pay_claim(&claims_processor, &policy_id);

    let buyer_balance_after = TokenClient::new(&env, &usdc).balance(&buyer);
    let contract_balance_after = TokenClient::new(&env, &usdc).balance(&contract_id);

    // Verify USDC was transferred from contract to buyer (policyholder)
    assert_eq!(buyer_balance_after - buyer_balance_before, COVERAGE);
    assert_eq!(contract_balance_before - contract_balance_after, COVERAGE);

    // Verify status updated
    let policy = client.get_policy(&policy_id);
    assert_eq!(policy.status, PolicyStatus::Claimed);
    let cancel_result = client.try_cancel_policy(
        &buyer,
        &policy_id,
        &soroban_sdk::Bytes::from_slice(&env, b"claim already paid"),
    );
    assert_eq!(
        cancel_result.unwrap_err().unwrap(),
        soroban_sdk::Error::from_contract_error(Error::PolicyNotActive as u32)
    );
}

/// pay_claim on an already-claimed policy must return AlreadyClaimed error,
/// preventing double-payout (re-entrancy guard via state transition check).
#[test]
#[should_panic(expected = "Error(Contract, #11)")]
fn test_double_pay_claim_panics_with_already_claimed() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);
    let buyer = Address::generate(&env);
    StellarAssetClient::new(&env, &usdc).mint(&buyer, &10_000_000_000i128);
    // Pre-fund the contract with coverage capital
    StellarAssetClient::new(&env, &usdc).mint(&contract_id, &10_000_000_000i128);

    let claims_processor = Address::generate(&env);
    client.set_claims_processor(&admin, &claims_processor);

    let policy_id = client.buy_policy(&buyer, &pid, &COVERAGE, &30u32, &symbol_short!("kis2606"));

    // First call: succeeds (Active → Claimed)
    client.pay_claim(&claims_processor, &policy_id);
    // Second call: must panic with AlreadyClaimed (#11)
    client.pay_claim(&claims_processor, &policy_id);
}

/// expire_policy on an already-expired policy must return AlreadyExpired error.
#[test]
#[should_panic(expected = "Error(Contract, #12)")]
fn test_double_expire_policy_panics_with_already_expired() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);
    let buyer = Address::generate(&env);
    StellarAssetClient::new(&env, &usdc).mint(&buyer, &10_000_000_000i128);

    let claims_processor = Address::generate(&env);
    client.set_claims_processor(&admin, &claims_processor);

    let policy_id = client.buy_policy(&buyer, &pid, &COVERAGE, &30u32, &symbol_short!("kis2606"));

    // First call: succeeds (Active → Expired)
    client.expire_policy(&claims_processor, &policy_id);
    // Second call: must panic with AlreadyExpired (#12)
    client.expire_policy(&claims_processor, &policy_id);
}

// ── Premium transfer verification (Issue #2) ─────────────────────────────────

/// buy_policy without sufficient USDC balance must revert — free policies impossible.
#[test]
#[should_panic]
fn test_buy_policy_without_funds_panics() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);

    // Buyer has zero USDC — no mint, no approval
    let broke_buyer = Address::generate(&env);
    client.buy_policy(
        &broke_buyer,
        &pid,
        &COVERAGE,
        &30u32,
        &symbol_short!("kis2606"),
    );
}

// ── trigger_threshold bounds checking (Issue #4) ──────────────────────────────

/// trigger_threshold of zero must be rejected with InvalidTriggerThreshold (#14).
#[test]
#[should_panic(expected = "Error(Contract, #14)")]
fn test_create_product_zero_threshold_panics() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    client.create_product(
        &admin,
        &CreateProductParams {
            name: symbol_short!("bad"),
            category: symbol_short!("crop"),
            oracle_key: symbol_short!("kis2606"), payment_token: w.usdc.address.clone(), expected_token: w.usdc.address.clone(),
            trigger_type: TriggerType::Threshold,
            oracle_data_type: symbol_short!("weather"),
            trigger_threshold: 0i128, // ← invalid: zero
            trigger_comparison: TriggerComparison::LessThan,
            coverage_min: 100_000_000,
            coverage_max: 10_000_000_000,
            premium_rate_bps: 500,
            max_duration_days: 365,
        },
    );
}

/// Negative trigger_threshold must be rejected with InvalidTriggerThreshold (#14).
#[test]
#[should_panic(expected = "Error(Contract, #14)")]
fn test_create_product_negative_threshold_panics() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    client.create_product(
        &admin,
        &CreateProductParams {
            name: symbol_short!("bad"),
            category: symbol_short!("crop"),
            oracle_key: symbol_short!("kis2606"), payment_token: w.usdc.address.clone(), expected_token: w.usdc.address.clone(),
            trigger_type: TriggerType::Threshold,
            oracle_data_type: symbol_short!("weather"),
            trigger_threshold: -1i128, // ← invalid: negative
            trigger_comparison: TriggerComparison::LessThan,
            coverage_min: 100_000_000,
            coverage_max: 10_000_000_000,
            premium_rate_bps: 500,
            max_duration_days: 365,
        },
    );
}

/// Absurdly large trigger_threshold must be rejected with InvalidTriggerThreshold (#14).
#[test]
#[should_panic(expected = "Error(Contract, #14)")]
fn test_create_product_overflow_threshold_panics() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    client.create_product(
        &admin,
        &CreateProductParams {
            name: symbol_short!("bad"),
            category: symbol_short!("crop"),
            oracle_key: symbol_short!("kis2606"), payment_token: w.usdc.address.clone(), expected_token: w.usdc.address.clone(),
            trigger_type: TriggerType::Threshold,
            oracle_data_type: symbol_short!("weather"),
            trigger_threshold: i128::MAX, // ← invalid: overflows protocol range
            trigger_comparison: TriggerComparison::LessThan,
            coverage_min: 100_000_000,
            coverage_max: 10_000_000_000,
            premium_rate_bps: 500,
            max_duration_days: 365,
        },
    );
}

// ── Product category/oracle_key uniqueness (Issue #10) ───────────────────────────

/// Creating a product with duplicate (category, oracle_key) must panic with DuplicateProductKey (#15).
#[test]
#[should_panic(expected = "Error(Contract, #15)")]
fn test_duplicate_category_oracle_key_panics() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);

    // Create product A with (category: "crop", oracle_key: "kis2606")
    client.create_product(
        &admin,
        &CreateProductParams {
            name: symbol_short!("crop_k_a"),
            category: symbol_short!("crop"),
            oracle_key: symbol_short!("kis2606"), payment_token: w.usdc.address.clone(), expected_token: w.usdc.address.clone(),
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

    // Attempt to create product B with same (category, oracle_key) — should panic
    client.create_product(
        &admin,
        &CreateProductParams {
            name: symbol_short!("crop_k_b"),
            category: symbol_short!("crop"),
            oracle_key: symbol_short!("kis2606"), payment_token: w.usdc.address.clone(), expected_token: w.usdc.address.clone(), // ← duplicate key
            trigger_type: TriggerType::Threshold,
            oracle_data_type: symbol_short!("weather"),
            trigger_threshold: 60_000_000,
            trigger_comparison: TriggerComparison::LessThan,
            coverage_min: 100_000_000,
            coverage_max: 10_000_000_000,
            premium_rate_bps: 600,
            max_duration_days: 365,
        },
    );
}

/// Creating products with different oracle_keys but same category should succeed.
#[test]
fn test_different_oracle_keys_same_category_succeeds() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);

    // Create product A with (category: "crop", oracle_key: "kis2606")
    client.create_product(
        &admin,
        &CreateProductParams {
            name: symbol_short!("crop_kis"),
            category: symbol_short!("crop"),
            oracle_key: symbol_short!("kis2606"), payment_token: w.usdc.address.clone(), expected_token: w.usdc.address.clone(),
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

    // Create product B with (category: "crop", oracle_key: "nak2607") — different key, should succeed
    client.create_product(
        &admin,
        &CreateProductParams {
            name: symbol_short!("crop_nak"),
            category: symbol_short!("crop"),
            oracle_key: symbol_short!("nak2607"), // ← different key
            trigger_type: TriggerType::Threshold,
            oracle_data_type: symbol_short!("weather"),
            trigger_threshold: 60_000_000,
            trigger_comparison: TriggerComparison::LessThan,
            coverage_min: 100_000_000,
            coverage_max: 10_000_000_000,
            premium_rate_bps: 600,
            max_duration_days: 365,
        },
    );

    assert_eq!(client.get_active_products().len(), 2);
}

/// After deprecating a product, its (category, oracle_key) can be reused.
#[test]
fn test_deprecated_product_key_can_be_reused() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);

    // Create product A with (category: "crop", oracle_key: "kis2606")
    let product_a_id = client.create_product(
        &admin,
        &CreateProductParams {
            name: symbol_short!("crop_k_v1"),
            category: symbol_short!("crop"),
            oracle_key: symbol_short!("kis2606"), payment_token: w.usdc.address.clone(), expected_token: w.usdc.address.clone(),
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

    // Deprecate product A
    client.deprecate_product(&admin, &product_a_id);

    // Create product B with same (category, oracle_key) — should succeed after deprecation
    client.create_product(
        &admin,
        &CreateProductParams {
            name: symbol_short!("crop_k_v2"),
            category: symbol_short!("crop"),
            oracle_key: symbol_short!("kis2606"), payment_token: w.usdc.address.clone(), expected_token: w.usdc.address.clone(), // ← reused key
            trigger_type: TriggerType::Threshold,
            oracle_data_type: symbol_short!("weather"),
            trigger_threshold: 60_000_000,
            trigger_comparison: TriggerComparison::LessThan,
            coverage_min: 100_000_000,
            coverage_max: 10_000_000_000,
            premium_rate_bps: 600,
            max_duration_days: 365,
        },
    );

    assert_eq!(client.get_active_products().len(), 1);
}

#[test]
fn test_premium_matches_formula() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);

    let buyer = Address::generate(&env);
    let coverage = 10_000_000_000i128;
    let rate_bps = 500i128;
    let duration_days = 30u32;
    let expected_premium = coverage
        .checked_mul(rate_bps)
        .expect("overflow")
        .checked_mul(duration_days as i128)
        .expect("overflow")
        .checked_div(365)
        .expect("div by zero")
        .checked_div(10_000)
        .expect("div by zero");
    let amount = expected_premium + 1_000_000_000i128;
    StellarAssetClient::new(&env, &usdc).mint(&buyer, &amount);

    let buyer_before = TokenClient::new(&env, &usdc).balance(&buyer);

    client.buy_policy(
        &buyer,
        &pid,
        &coverage,
        &duration_days,
        &symbol_short!("kis2606"),
    );

    let buyer_after = TokenClient::new(&env, &usdc).balance(&buyer);
    let contract_bal = client.get_contract_balance();

    assert_eq!(buyer_before - buyer_after, expected_premium);
    assert_eq!(contract_bal, expected_premium);
}

// ── Issue #161: buy_policy with zero premium (premium_rate_bps = 0) ─────────────

/// Creating a product with `premium_rate_bps = 0` is rejected with
/// `InvalidPremiumRate`. This is the safety invariant that prevents free
/// (zero-cost) policies from being issued — the premium calculation requires
/// a positive rate to produce a non-zero transfer, and `create_product`
/// validates this at creation time.
#[test]
#[should_panic(expected = "Error(Contract, #38)")]
fn test_create_product_zero_premium_rate_panics() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    client.create_product(
        &admin,
        &CreateProductParams {
            name: symbol_short!("free_pol"),
            category: symbol_short!("crop"),
            oracle_key: symbol_short!("kis2606"), payment_token: w.usdc.address.clone(), expected_token: w.usdc.address.clone(),
            trigger_type: TriggerType::Threshold,
            oracle_data_type: symbol_short!("weather"),
            trigger_threshold: 50_000_000,
            trigger_comparison: TriggerComparison::LessThan,
            coverage_min: 100_000_000,
            coverage_max: 10_000_000_000,
            premium_rate_bps: 0, // ← zero premium: must be rejected
            max_duration_days: 365,
        },
    );
}

// ── Issue #58: atomic product ID generation ────────────────────────────────

#[test]
fn sequential_create_product_ids_are_unique_and_monotone() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);

    let params = |n: u32| CreateProductParams {
        name: symbol_short!("prod"),
        category: symbol_short!("crop"),
        oracle_key: symbol_short!("key"),
        trigger_type: TriggerType::Threshold,
        oracle_data_type: symbol_short!("weather"),
        trigger_threshold: 50_000_000,
        trigger_comparison: TriggerComparison::LessThan,
        coverage_min: 100_000_000,
        coverage_max: 10_000_000_000,
        // Each call needs a distinct (category, oracle_key) pair to avoid DuplicateProductKey
        premium_rate_bps: 500 + n,
        max_duration_days: 365,
    };

    // Use distinct oracle_key per product to avoid DuplicateProductKey error
    let id1 = client.create_product(
        &admin,
        &CreateProductParams {
            name: symbol_short!("prod_1"),
            oracle_key: symbol_short!("k01"),
            ..params(0)
        },
    );
    let id2 = client.create_product(
        &admin,
        &CreateProductParams {
            name: symbol_short!("prod_2"),
            oracle_key: symbol_short!("k02"),
            ..params(1)
        },
    );
    let id3 = client.create_product(
        &admin,
        &CreateProductParams {
            name: symbol_short!("prod_3"),
            oracle_key: symbol_short!("k03"),
            ..params(2)
        },
    );

    // IDs must be unique
    assert_ne!(id1, id2);
    assert_ne!(id2, id3);
    // IDs must be monotonically increasing (atomic increment property)
    assert!(id2 > id1);
    assert!(id3 > id2);
}

#[test]
fn test_policy_expires_at_exact_boundary() {
    use soroban_sdk::testutils::Events as _;
    use soroban_sdk::TryFromVal;

    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);
    let buyer = Address::generate(&env);
    StellarAssetClient::new(&env, &usdc).mint(&buyer, &1_000_000_000i128);
    
    let now = 1_748_736_000;
    env.ledger().with_mut(|l| l.timestamp = now);
    let duration = 30u32;
    let policy_id = client.buy_policy(&buyer, &pid, &COVERAGE, &duration, &symbol_short!("kis2606"));
    
    let claims_processor = Address::generate(&env);
    client.set_claims_processor(&admin, &claims_processor);
    
    let expired_at = now + duration as u64 * 86_400;
    env.ledger().with_mut(|l| l.timestamp = expired_at);

    client.expire_policy(&claims_processor, &policy_id);
    let policy = client.get_policy(&policy_id);
    assert_eq!(policy.status, PolicyStatus::Expired);

    let topic = Symbol::new(&env, "policy_expired");
    let event_found = env.events().all().iter().any(|event| {
        event.0 == contract_id
            && event.1.iter().any(|value| Symbol::try_from_val(&env, &value) == Ok(topic.clone()))
            && match PolicyExpired::try_from_val(&env, &event.2) {
                Ok(data) => data == (PolicyExpired { policy_id, timestamp: expired_at }),
                Err(_) => false,
            }
    });
    assert!(event_found, "expiration event must include policy ID and timestamp");
}

// ── Versioning tests ─────────────────────────────────────────────────────────

#[test]
fn test_initial_version_is_one() {
    let (env, _admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    assert_eq!(client.get_version(), 1);
}

#[test]
#[should_panic(expected = "Error(Contract, #26)")]
fn test_upgrade_to_same_version_panics() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    // Try to upgrade to same version (1)
    client.upgrade(&admin, &BytesN::from_array(&env, &[0u8; 32]), &1);
}

#[test]
#[should_panic(expected = "Error(Contract, #26)")]
fn test_upgrade_to_lower_version_panics() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    // Try to upgrade to version 0 (lower than current 1)
    client.upgrade(&admin, &BytesN::from_array(&env, &[0u8; 32]), &0);
}

#[test]
fn test_guardian_upgrade_requires_unique_approvals_and_can_be_cancelled() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let guardian_one = Address::generate(&env);
    let guardian_two = Address::generate(&env);
    let guardians = soroban_sdk::vec![&env, guardian_one.clone(), guardian_two];
    client.set_guardians(&admin, &guardians, &2);

    assert_eq!(client.get_guardian_threshold(), 2);
    let wasm_hash = BytesN::from_array(&env, &[7u8; 32]);
    client.upgrade(&admin, &wasm_hash, &2);
    assert_eq!(client.get_pending_upgrade().unwrap().approvals.len(), 0);

    client.approve_upgrade(&guardian_one, &wasm_hash);
    assert_eq!(client.get_pending_upgrade().unwrap().approvals.len(), 1);
    assert!(client.try_approve_upgrade(&guardian_one, &wasm_hash).is_err());

    client.cancel_pending_upgrade(&admin);
    assert!(client.get_pending_upgrade().is_none());
}

#[test]
fn test_v3_to_v4_migration_preserves_products_and_backfills_normalized_names() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let product_id = create_crop_product(&env, &client, &admin);
    let original = client.get_product(&product_id);

    let normalized_key = StorageKey::NormalizedProductName(
        PolicyEngine::normalize_product_name(&env, &original.name),
    );
    env.storage().persistent().remove(&normalized_key);
    env.storage().instance().set(&StorageKey::Version, &3u32);
    PolicyEngine::run_migrations(&env, 3, 4);
    env.storage().instance().set(&StorageKey::Version, &4u32);

    assert_eq!(client.get_product(&product_id), original);
    let mut lookalike = CreateProductParams {
        name: soroban_sdk::String::from_str(&env, "CROP_KISM"),
        category: symbol_short!("crop"),
        oracle_key: symbol_short!("nextkey"),
        expected_token: _usdc,
        trigger_type: TriggerType::Threshold,
        oracle_data_type: symbol_short!("weather"),
        trigger_threshold: 50_000_000,
        trigger_comparison: TriggerComparison::LessThan,
        coverage_min: 100_000_000,
        coverage_max: 10_000_000_000,
        premium_rate_bps: 500,
        max_duration_days: 365,
    };
    lookalike.name = soroban_sdk::String::from_str(&env, "CROP_KISM");
    assert!(client.try_create_product(&admin, &lookalike).is_err());
}

#[test]
#[ignore]
fn test_upgrade_increments_version() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);

    assert_eq!(client.get_version(), 1);
    client.upgrade(&admin, &BytesN::from_array(&env, &[0u8; 32]), &2);
    assert_eq!(client.get_version(), 2);
}

#[test]
#[ignore]
fn test_multiple_upgrades_track_version_correctly() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);

    assert_eq!(client.get_version(), 1);
    client.upgrade(&admin, &BytesN::from_array(&env, &[1u8; 32]), &2);
    assert_eq!(client.get_version(), 2);
    client.upgrade(&admin, &BytesN::from_array(&env, &[2u8; 32]), &3);
    assert_eq!(client.get_version(), 3);
}

// ── oracle_key validation tests (#173) ───────────────────────────────────────

/// oracle_key shorter than 3 chars must be rejected with InvalidOracleKey (#20).
#[test]
#[should_panic(expected = "Error(Contract, #20)")]
fn test_create_product_short_oracle_key_panics() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    client.create_product(
        &admin,
        &CreateProductParams {
            name: symbol_short!("bad"),
            category: symbol_short!("crop"),
            oracle_key: symbol_short!("ab"), // ← 2 chars, below minimum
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
}

/// oracle_key of exactly 3 chars must be accepted.
#[test]
fn test_create_product_minimum_oracle_key_succeeds() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let id = client.create_product(
        &admin,
        &CreateProductParams {
            name: symbol_short!("ok"),
            category: symbol_short!("crop"),
            oracle_key: symbol_short!("abc"), // ← exactly 3 chars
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
    assert!(id > 0);
}

/// oracle_key of exactly 9 chars must be accepted.
#[test]
fn test_create_product_maximum_oracle_key_succeeds() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let id = client.create_product(
        &admin,
        &CreateProductParams {
            name: symbol_short!("ok"),
            category: symbol_short!("crop"),
            oracle_key: symbol_short!("abcdefghi"),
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
    assert!(id > 0);
}

/// oracle_key longer than 9 chars must be rejected even when Symbol accepts it.
#[test]
#[should_panic(expected = "Error(Contract, #20)")]
fn test_create_product_ten_char_oracle_key_panics() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    client.create_product(
        &admin,
        &CreateProductParams {
            name: symbol_short!("bad"),
            category: symbol_short!("crop"),
            oracle_key: Symbol::new(&env, "abcdefghij"),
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
}

/// Single-char oracle_key must be rejected with InvalidOracleKey (#20).
#[test]
#[should_panic(expected = "Error(Contract, #20)")]
fn test_create_product_single_char_oracle_key_panics() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    client.create_product(
        &admin,
        &CreateProductParams {
            name: symbol_short!("bad"),
            category: symbol_short!("crop"),
            oracle_key: symbol_short!("x"), // ← 1 char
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
}

/// Leading underscore in oracle_key must be rejected (Issue #491).
#[test]
#[should_panic(expected = "Error(Contract, #20)")]
fn test_create_product_leading_underscore_oracle_key_panics() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    client.create_product(
        &admin,
        &CreateProductParams {
            name: symbol_short!("bad"),
            category: symbol_short!("crop"),
            oracle_key: symbol_short!("_crop"),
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
}

/// Trailing underscore in oracle_key must be rejected (Issue #491).
#[test]
#[should_panic(expected = "Error(Contract, #20)")]
fn test_create_product_trailing_underscore_oracle_key_panics() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    client.create_product(
        &admin,
        &CreateProductParams {
            name: symbol_short!("bad"),
            category: symbol_short!("crop"),
            oracle_key: symbol_short!("crop_"),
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
}

/// Consecutive underscores in oracle_key must be rejected (Issue #491).
#[test]
#[should_panic(expected = "Error(Contract, #20)")]
fn test_create_product_consecutive_underscores_oracle_key_panics() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    client.create_product(
        &admin,
        &CreateProductParams {
            name: symbol_short!("bad"),
            category: symbol_short!("crop"),
            oracle_key: symbol_short!("cr__op"),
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
}

/// oracle_key with no alphabetic characters must be rejected (Issue #491).
#[test]
#[should_panic(expected = "Error(Contract, #20)")]
fn test_create_product_no_alphabetic_oracle_key_panics() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    client.create_product(
        &admin,
        &CreateProductParams {
            name: symbol_short!("bad"),
            category: symbol_short!("crop"),
            oracle_key: symbol_short!("12345"),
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
}

/// Valid oracle_key with internal single underscore must be accepted (Issue #491).
#[test]
fn test_create_product_valid_underscore_oracle_key_succeeds() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let id = client.create_product(
        &admin,
        &CreateProductParams {
            name: symbol_short!("ok"),
            category: symbol_short!("crop"),
            oracle_key: symbol_short!("cr_op_1"),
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
    assert!(id > 0);
}

// ── Issue #202: buy_policy minimum duration boundary (duration_days == 1) ─────

#[test]
fn test_buy_policy_minimum_duration_one_day() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid    = create_crop_product(&env, &client, &admin);

    let buyer = Address::generate(&env);
    StellarAssetClient::new(&env, &usdc).mint(&buyer, &1_000_000_000i128);
    let buyer_before = TokenClient::new(&env, &usdc).balance(&buyer);

    let policy_id = client.buy_policy(&buyer, &pid, &COVERAGE, &1u32, &symbol_short!("kis2606"));

    let policy = client.get_policy(&policy_id);
    assert_eq!(
        policy.end_time - policy.start_time,
        86_400,
        "a 1-day policy must span exactly 86,400 seconds"
    );
    assert_eq!(policy.status, PolicyStatus::Active);

    // premium = coverage * rate_bps * duration_days / 365 / 10_000
    let expected_premium = COVERAGE
        .checked_mul(500i128)
        .unwrap()
        .checked_mul(1i128)
        .unwrap()
        .checked_div(365)
        .unwrap()
        .checked_div(10_000)
        .unwrap();
    assert_eq!(policy.premium_paid, expected_premium);

    let buyer_after = TokenClient::new(&env, &usdc).balance(&buyer);
    assert_eq!(buyer_before - buyer_after, expected_premium);
}

/// Issue #526: buy_policy must reject zero duration with InvalidDurationRange (#19).
#[test]
#[should_panic(expected = "Error(Contract, #19)")]
fn test_buy_policy_zero_duration_rejected() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid    = create_crop_product(&env, &client, &admin);

    let buyer = Address::generate(&env);
    StellarAssetClient::new(&env, &usdc).mint(&buyer, &1_000_000_000i128);

    client.buy_policy(&buyer, &pid, &COVERAGE, &0u32, &symbol_short!("kis2606"));
}

/// Issue #526: purchased policy must always satisfy end_time > start_time.
#[test]
fn test_buy_policy_end_time_exceeds_start_time() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid    = create_crop_product(&env, &client, &admin);

    let buyer = Address::generate(&env);
    StellarAssetClient::new(&env, &usdc).mint(&buyer, &1_000_000_000i128);

    let policy_id = client.buy_policy(&buyer, &pid, &COVERAGE, &7u32, &symbol_short!("kis2606"));
    let policy = client.get_policy(&policy_id);
    assert!(policy.end_time > policy.start_time);
}

// ── Issue #203: cancel_policy zero-elapsed and zero-total-duration paths ──────

#[test]
fn test_cancel_policy_zero_total_duration_refunds_full_premium() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid    = create_crop_product(&env, &client, &admin);

    let buyer = Address::generate(&env);
    StellarAssetClient::new(&env, &usdc).mint(&buyer, &1_000_000_000i128);

    let policy_id  = client.buy_policy(&buyer, &pid, &COVERAGE, &30u32, &symbol_short!("kis2606"));
    let premium_paid = client.get_policy(&policy_id).premium_paid;

    // buy_policy can never itself produce a policy with end_time == start_time
    // (duration_days == 0 is rejected before end_time is computed), so the
    // `total_duration == 0` branch in cancel_policy (lines 467-469) is only
    // reachable by forcing that state directly — locking in coverage for a
    // structurally-unreachable-but-defended-against edge case.
    env.as_contract(&contract_id, || {
        let mut policy: Policy = env
            .storage()
            .persistent()
            .get(&StorageKey::Policy(policy_id))
            .unwrap();
        policy.end_time = policy.start_time;
        env.storage()
            .persistent()
            .set(&StorageKey::Policy(policy_id), &policy);
    });

    let refund = client.cancel_policy(&buyer, &policy_id, &soroban_sdk::Bytes::new(&env));
    assert_eq!(
        refund, premium_paid,
        "total_duration == 0 must refund the full premium via the explicit branch"
    );
}

// ── Expiry notification (issue #372) ─────────────────────────────────────────

/// Buy one 30-day policy and return `(buyer, policy_id)`.
fn buy_30_day_policy(
    env: &Env,
    client: &PolicyEngineClient,
    admin: &Address,
    usdc: &Address,
    pid: u128,
) -> (Address, u128) {
    let buyer = Address::generate(env);
    StellarAssetClient::new(env, usdc).mint(&buyer, &10_000_000_000i128);
    let _ = admin;
    let policy_id = client.buy_policy(&buyer, &pid, &COVERAGE, &30u32, &symbol_short!("kis2606"));
    (buyer, policy_id)
}

#[test]
fn test_expiry_warning_window_defaults_to_seven_days() {
    let (env, _admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);

    assert_eq!(client.get_expiry_warning_window(), 7 * 24 * 60 * 60);
}

#[test]
fn test_admin_can_set_expiry_warning_window() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);

    client.set_expiry_warning_window(&admin, &(3 * 24 * 60 * 60));

    assert_eq!(client.get_expiry_warning_window(), 3 * 24 * 60 * 60);
}

#[test]
#[should_panic(expected = "Error(Contract, #32)")]
fn test_zero_expiry_warning_window_is_rejected() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);

    // A zero window would fire the warning at the instant cover lapses,
    // which is exactly what this mechanism exists to avoid.
    client.set_expiry_warning_window(&admin, &0u64);
}

#[test]
fn test_fresh_policy_is_not_expiring_soon() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);
    let (_buyer, policy_id) = buy_30_day_policy(&env, &client, &admin, &usdc, pid);

    let info = client.get_policy_expiry_info(&policy_id);

    assert_eq!(info.state, ExpiryState::Active);
    assert!(!info.warned);
    assert!(info.seconds_remaining > 7 * 24 * 60 * 60);
}

#[test]
fn test_policy_enters_warning_window() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);
    let (_buyer, policy_id) = buy_30_day_policy(&env, &client, &admin, &usdc, pid);

    let end_time = client.get_policy(&policy_id).end_time;
    // Three days out — inside the default seven-day window.
    env.ledger().set_timestamp(end_time - 3 * 24 * 60 * 60);

    let info = client.get_policy_expiry_info(&policy_id);

    assert_eq!(info.state, ExpiryState::ExpiringSoon);
    assert_eq!(info.seconds_remaining, 3 * 24 * 60 * 60);
}

#[test]
fn test_lapsed_policy_reports_lapsed_before_being_marked_expired() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);
    let (_buyer, policy_id) = buy_30_day_policy(&env, &client, &admin, &usdc, pid);

    let end_time = client.get_policy(&policy_id).end_time;
    env.ledger().set_timestamp(end_time + 1);

    let info = client.get_policy_expiry_info(&policy_id);

    // Still `Active` in storage, but cover has actually gone — the gap this
    // issue is about.
    assert_eq!(info.state, ExpiryState::Lapsed);
    assert_eq!(info.seconds_remaining, 0);
}

#[test]
fn test_notify_emits_once_inside_the_window() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);
    let (_buyer, policy_id) = buy_30_day_policy(&env, &client, &admin, &usdc, pid);

    let end_time = client.get_policy(&policy_id).end_time;
    env.ledger().set_timestamp(end_time - 24 * 60 * 60);

    client.notify_policy_expiring(&policy_id);

    assert!(client.get_policy_expiry_info(&policy_id).warned);
}

#[test]
#[should_panic(expected = "Error(Contract, #31)")]
fn test_notify_is_rejected_outside_the_window() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);
    let (_buyer, policy_id) = buy_30_day_policy(&env, &client, &admin, &usdc, pid);

    // 30 days left, 7-day window — far too early.
    client.notify_policy_expiring(&policy_id);
}

#[test]
#[should_panic(expected = "Error(Contract, #31)")]
fn test_notify_cannot_be_repeated_for_the_same_policy() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);
    let (_buyer, policy_id) = buy_30_day_policy(&env, &client, &admin, &usdc, pid);

    let end_time = client.get_policy(&policy_id).end_time;
    env.ledger().set_timestamp(end_time - 24 * 60 * 60);

    client.notify_policy_expiring(&policy_id);
    // A permissionless entry point must not be usable to flood the event log.
    client.notify_policy_expiring(&policy_id);
}

#[test]
#[should_panic(expected = "Error(Contract, #31)")]
fn test_notify_is_rejected_once_the_policy_has_lapsed() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);
    let (_buyer, policy_id) = buy_30_day_policy(&env, &client, &admin, &usdc, pid);

    let end_time = client.get_policy(&policy_id).end_time;
    env.ledger().set_timestamp(end_time + 1);

    // Past end_time this is `expire_policy`'s job, not a warning.
    client.notify_policy_expiring(&policy_id);
}

#[test]
fn test_notify_is_permissionless() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);
    let (_buyer, policy_id) = buy_30_day_policy(&env, &client, &admin, &usdc, pid);

    let end_time = client.get_policy(&policy_id).end_time;
    env.ledger().set_timestamp(end_time - 60);

    // No admin, no policyholder auth — a keeper anyone runs can do this, which
    // is the point: coverage continuity must not depend on the admin.
    client.notify_policy_expiring(&policy_id);

    assert!(client.get_policy_expiry_info(&policy_id).warned);
}

#[test]
fn test_batch_notify_emits_for_eligible_policies_only() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);

    let buyer = Address::generate(&env);
    StellarAssetClient::new(&env, &usdc).mint(&buyer, &100_000_000_000i128);

    // Two policies with different durations, bought at the same moment.
    let short_id = client.buy_policy(&buyer, &pid, &COVERAGE, &10u32, &symbol_short!("kis2606"));
    let long_id = client.buy_policy(&buyer, &pid, &COVERAGE, &90u32, &symbol_short!("kis2606"));

    let short_end = client.get_policy(&short_id).end_time;
    // Inside the window for the 10-day policy, nowhere near it for the 90-day.
    env.ledger().set_timestamp(short_end - 24 * 60 * 60);

    let emitted = client.notify_expiring_policies(&buyer, &0u32);

    assert_eq!(emitted, 1);
    assert!(client.get_policy_expiry_info(&short_id).warned);
    assert!(!client.get_policy_expiry_info(&long_id).warned);
}

#[test]
fn test_batch_notify_skips_already_warned_instead_of_failing() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);
    let (_buyer, policy_id) = buy_30_day_policy(&env, &client, &admin, &usdc, pid);

    let end_time = client.get_policy(&policy_id).end_time;
    env.ledger().set_timestamp(end_time - 24 * 60 * 60);

    assert_eq!(client.notify_expiring_policies(&buyer, &0u32), 1);
    // A second sweep is a no-op rather than an abort — one already-warned
    // policy must not cost a keeper the whole batch.
    assert_eq!(client.notify_expiring_policies(&buyer, &0u32), 0);
}

#[test]
fn test_batch_notify_on_user_with_no_policies_is_a_no_op() {
    let (env, _admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);

    let stranger = Address::generate(&env);

    assert_eq!(client.notify_expiring_policies(&stranger, &0u32), 0);
}

#[test]
fn test_expired_policy_reports_not_active() {
    let (env, admin, oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let pid = create_crop_product(&env, &client, &admin);
    let (_buyer, policy_id) = buy_30_day_policy(&env, &client, &admin, &usdc, pid);

    client.set_claims_processor(&admin, &oracle);
    let end_time = client.get_policy(&policy_id).end_time;
    env.ledger().set_timestamp(end_time + 1);
    client.expire_policy(&oracle, &policy_id);

    assert_eq!(
        client.get_policy_expiry_info(&policy_id).state,
        ExpiryState::NotActive
    );
}


// ── Product statistics (get_product_stats) ────────────────────────────────────

/// get_product_stats returns aggregated statistics for a product.
#[test]
fn test_get_product_stats_returns_zeros_for_nonexistent_product() {
    let (env, _admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    
    let stats = client.get_product_stats(&999_u128);
    assert_eq!(stats.product_id, 999);
    assert_eq!(stats.total_policies, 0);
    assert_eq!(stats.active_policies, 0);
    assert_eq!(stats.total_coverage, 0);
    assert_eq!(stats.total_premium_collected, 0);
}

/// get_product_stats aggregates across multiple policies for a product.
#[test]
fn test_get_product_stats_aggregates_policies() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    
    let pid = create_crop_product(&env, &client, &admin);
    
    // Mint and fund USDC for multiple buyers
    let buyer1 = Address::generate(&env);
    let buyer2 = Address::generate(&env);
    
    StellarAssetClient::new(&env, &usdc).mint(&buyer1, &2_000_000_000i128);
    StellarAssetClient::new(&env, &usdc).mint(&buyer2, &2_000_000_000i128);
    
    // Fund policy engine with coverage capital
    StellarAssetClient::new(&env, &usdc).mint(&contract_id, &5_000_000_000i128);
    
    // Buy two policies
    let pol1 = client.buy_policy(&buyer1, &pid, &COVERAGE, &30u32, &symbol_short!("kis2606"));
    let pol2 = client.buy_policy(&buyer2, &pid, &(2_000_000_000i128), &60u32, &symbol_short!("kis2606"));
    
    // Get stats
    let stats = client.get_product_stats(&pid);
    
    assert_eq!(stats.product_id, pid);
    assert_eq!(stats.total_policies, 2, "should have 2 policies");
    assert_eq!(stats.active_policies, 2, "both policies should be active");
    assert_eq!(stats.total_coverage, COVERAGE + 2_000_000_000i128);
    assert!(stats.total_premium_collected > 0, "premiums should be collected");
}

/// get_product_stats counts only Active policies as active.
#[test]
fn test_get_product_stats_counts_by_status() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    
    let pid = create_crop_product(&env, &client, &admin);
    
    let buyer = Address::generate(&env);
    StellarAssetClient::new(&env, &usdc).mint(&buyer, &2_000_000_000i128);
    StellarAssetClient::new(&env, &usdc).mint(&contract_id, &5_000_000_000i128);
    
    let _pol_id = client.buy_policy(&buyer, &pid, &COVERAGE, &30u32, &symbol_short!("kis2606"));
    
    // Check stats immediately after purchase
    let stats = client.get_product_stats(&pid);
    
    assert_eq!(stats.total_policies, 1, "total count should be 1");
    assert_eq!(stats.active_policies, 1, "newly purchased policy is active");
    assert_eq!(stats.total_coverage, COVERAGE);
    assert!(stats.total_premium_collected > 0);
}


// ── Emergency pause/resume (event emission) ──────────────────────────────────

/// Admin can call emergency_pause and it blocks buy_policy.
#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn test_emergency_pause_blocks_buy_policy() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    
    let pid = create_crop_product(&env, &client, &admin);
    
    let buyer = Address::generate(&env);
    StellarAssetClient::new(&env, &usdc).mint(&buyer, &2_000_000_000i128);
    StellarAssetClient::new(&env, &usdc).mint(&contract_id, &5_000_000_000i128);
    
    // Buy policy succeeds before pause
    let _pol1 = client.buy_policy(&buyer, &pid, &COVERAGE, &30u32, &symbol_short!("kis2606"));
    
    // Pause the contract
    client.emergency_pause(&admin);
    assert!(client.is_paused());
    
    // Buy policy fails after pause (panics with Unauthorized = error 3)
    client.buy_policy(&buyer, &pid, &COVERAGE, &30u32, &symbol_short!("kis2606"));
}

/// Admin can call emergency_resume to re-enable buy_policy.
#[test]
fn test_emergency_resume_enables_buy_policy() {
    let (env, admin, _oracle, usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    
    let pid = create_crop_product(&env, &client, &admin);
    
    let buyer = Address::generate(&env);
    StellarAssetClient::new(&env, &usdc).mint(&buyer, &2_000_000_000i128);
    StellarAssetClient::new(&env, &usdc).mint(&contract_id, &5_000_000_000i128);
    
    // Pause then resume
    client.emergency_pause(&admin);
    assert!(client.is_paused());
    
    client.emergency_resume(&admin);
    assert!(!client.is_paused());
    
    // Buy policy succeeds after resume
    let _pol = client.buy_policy(&buyer, &pid, &COVERAGE, &30u32, &symbol_short!("kis2606"));
}

/// Non-admin cannot pause contract.
#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn test_non_admin_cannot_pause() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    
    let stranger = Address::generate(&env);
    client.emergency_pause(&stranger);
}

/// Non-admin cannot resume contract.
#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn test_non_admin_cannot_resume() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    
    client.emergency_pause(&admin);
    
    let stranger = Address::generate(&env);
    client.emergency_resume(&stranger);
}

// ── Coverage range must be a real range (issue #567) ───────────────────────────

/// A product is only meaningful if a policyholder can actually buy
/// something: `buy_policy` rejects any coverage below `coverage_min` or
/// above `coverage_max` (line ~631). A product published with
/// `coverage_min > coverage_max` therefore has an empty buyable set — the
/// product exists, is listed as active, and can never be sold, which is
/// indistinguishable from a broken product to an integrator.
///
/// `coverage_min == coverage_max` is the same defect by another route: a
/// single reachable coverage amount, and only if the arithmetic lands
/// exactly. `coverage_min <= 0` is worse still — free cover.
fn params_with_coverage(min: i128, max: i128) -> CreateProductParams {
    CreateProductParams {
        name: symbol_short!("cov_rng"),
        category: symbol_short!("crop"),
        oracle_key: symbol_short!("kis2606"), payment_token: w.usdc.address.clone(), expected_token: w.usdc.address.clone(),
        trigger_type: TriggerType::Threshold,
        oracle_data_type: symbol_short!("weather"),
        trigger_threshold: 50_000_000,
        trigger_comparison: TriggerComparison::LessThan,
        coverage_min: min,
        coverage_max: max,
        premium_rate_bps: 500,
        max_duration_days: 365,
    }
}

/// The reported case: min strictly above max.
#[test]
#[should_panic(expected = "Error(Contract, #16)")]
fn create_product_rejects_inverted_coverage_range() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    PolicyEngineClient::new(&env, &contract_id)
        .create_product(&admin, &params_with_coverage(10_000_000_000, 100_000_000));
}

/// One unit of separation is still a range; only equality is rejected.
#[test]
#[should_panic(expected = "Error(Contract, #16)")]
fn create_product_rejects_zero_width_coverage_range() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    PolicyEngineClient::new(&env, &contract_id)
        .create_product(&admin, &params_with_coverage(1_000_000_000, 1_000_000_000));
}

/// Free cover, and inverted-by-sign nonsense, are the same invariant.
#[test]
fn create_product_rejects_zero_or_negative_coverage_min() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    assert!(client
        .try_create_product(&admin, &params_with_coverage(0, 10_000_000_000))
        .is_err());
    assert!(client
        .try_create_product(&admin, &params_with_coverage(-1, 10_000_000_000))
        .is_err());
}

/// A non-positive `coverage_max` cannot satisfy `0 < min < max` either, so
/// it is rejected by the same check without needing its own branch.
#[test]
#[should_panic(expected = "Error(Contract, #16)")]
fn create_product_rejects_non_positive_coverage_max() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    PolicyEngineClient::new(&env, &contract_id)
        .create_product(&admin, &params_with_coverage(100_000_000, 0));
}

/// The boundary must not be over-tight: adjacent bounds, and the smallest
/// legal range, are both real products and must be accepted.
#[test]
fn create_product_accepts_narrow_but_valid_coverage_ranges() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);

    let id = client.create_product(&admin, &params_with_coverage(1, 2));
    let product = client.get_product(&id);
    assert_eq!(product.coverage_min, 1);
    assert_eq!(product.coverage_max, 2);

    let mut wide = params_with_coverage(999_999, 1_000_000);
    wide.name = symbol_short!("cov_rng2");
    wide.oracle_key = symbol_short!("kis2607");
    let id = client.create_product(&admin, &wide);
    assert_eq!(client.get_product(&id).coverage_min, 999_999);
}

/// A rejected product must leave nothing behind — no active product, and
/// no product id consumed — so a later valid create still gets id 1.
#[test]
fn rejected_coverage_range_writes_nothing() {
    let (env, admin, _oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);

    assert!(client
        .try_create_product(&admin, &params_with_coverage(10_000_000_000, 1_000_000_000))
        .is_err());
    assert_eq!(client.get_active_products().len(), 0);
    assert_eq!(client.create_product(&admin, &params_with_coverage(1_000, 2_000)), 1);
}

#[test]
fn test_buy_policy_correct_token() {
    let w = deploy();
    let product_id = w.pe.create_product(&w.admin, &CreateProductParams {
        name: symbol_short!("test"),
        category: symbol_short!("crop"),
        oracle_key: symbol_short!("kis2606"),
        expected_token: w.usdc.address.clone(),
        trigger_type: TriggerType::Threshold,
        oracle_data_type: symbol_short!("weather"),
        trigger_threshold: 50_000_000,
        trigger_comparison: TriggerComparison::LessThan,
        coverage_min: 100_000_000,
        coverage_max: 500_000_000,
        premium_rate_bps: 500,
        max_duration_days: 90,
    });
    
    // Succeeds
    let policy_id = w.pe.buy_policy(&w.buyer, &product_id, &100_000_000, &30, &symbol_short!("kis2606"), &w.usdc.address);
    assert_eq!(policy_id, 1);
}

#[test]
#[should_panic(expected = "Error(Contract, #17)")]
fn test_buy_policy_incorrect_token() {
    let w = deploy();
    let product_id = w.pe.create_product(&w.admin, &CreateProductParams {
        name: symbol_short!("test"),
        category: symbol_short!("crop"),
        oracle_key: symbol_short!("kis2606"),
        expected_token: w.usdc.address.clone(),
        trigger_type: TriggerType::Threshold,
        oracle_data_type: symbol_short!("weather"),
        trigger_threshold: 50_000_000,
        trigger_comparison: TriggerComparison::LessThan,
        coverage_min: 100_000_000,
        coverage_max: 500_000_000,
        premium_rate_bps: 500,
        max_duration_days: 90,
    });
    
    let wrong_token = Address::generate(&w.env);
    
    w.pe.buy_policy(&w.buyer, &product_id, &100_000_000, &30, &symbol_short!("kis2606"), &wrong_token);
}

#[test]
fn oracle_change_requires_guardian_approval_and_timelock() {
    let (env, admin, old_oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let guardian = Address::generate(&env);
    let new_oracle = env.register(PolicyEngine, ());

    client.set_oracle_guardian(&admin, &guardian);
    client.propose_oracle_change(&admin, &new_oracle);
    assert_eq!(client.get_oracle(), old_oracle);

    client.approve_oracle_change(&guardian);
    assert!(client.try_execute_oracle_change(&admin).is_err());

    env.ledger().with_mut(|ledger| {
        ledger.timestamp += ORACLE_CHANGE_TIMELOCK_SECONDS;
    });
    client.execute_oracle_change(&admin);

    assert_eq!(client.get_oracle(), new_oracle);
    assert_eq!(client.get_pending_oracle_change(), None);
}

#[test]
fn pending_oracle_change_can_be_cancelled_by_admin_and_guardian() {
    let (env, admin, old_oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let guardian = Address::generate(&env);
    let new_oracle = env.register(PolicyEngine, ());

    client.set_oracle_guardian(&admin, &guardian);
    client.propose_oracle_change(&admin, &new_oracle);
    client.cancel_oracle_change(&admin, &guardian);

    assert_eq!(client.get_pending_oracle_change(), None);
    assert_eq!(client.get_oracle(), old_oracle);
}

#[test]
#[should_panic(expected = "Error(Contract, #44)")]
fn oracle_change_cannot_execute_without_guardian_approval() {
    let (env, admin, _old_oracle, _usdc, contract_id) = setup();
    let client = PolicyEngineClient::new(&env, &contract_id);
    let guardian = Address::generate(&env);
    let new_oracle = env.register(PolicyEngine, ());

    client.set_oracle_guardian(&admin, &guardian);
    client.propose_oracle_change(&admin, &new_oracle);
    env.ledger().with_mut(|ledger| {
        ledger.timestamp += ORACLE_CHANGE_TIMELOCK_SECONDS;
    });
    client.execute_oracle_change(&admin);
}
