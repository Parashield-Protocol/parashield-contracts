use parashield_policy_engine::{
    CreateProductParams, Error, PolicyEngine, PolicyEngineClient, TriggerComparison, TriggerType,
};
use soroban_sdk::{
    symbol_short,
    testutils::{Address as _, Ledger},
    token::StellarAssetClient,
    Address, Env,
};

const START_TS: u64 = 2_000_000;

fn setup() -> (Env, Address, Address, PolicyEngineClient<'static>) {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let usdc = env.register_stellar_asset_contract_v2(admin.clone()).address();
    // initialize requires a C-address for the oracle; use a registered contract as placeholder.
    let oracle_placeholder = env.register_stellar_asset_contract_v2(admin.clone()).address();
    let id = env.register(PolicyEngine, ());
    // initialize validates the token with a 1-stroop self-transfer; mint first.
    StellarAssetClient::new(&env, &usdc).mint(&id, &1i128);
    let client = PolicyEngineClient::new(&env, &id);
    client.initialize(&admin, &usdc, &oracle_placeholder);
    (env, admin, usdc, client)
}

#[test]
fn buy_policy_scheduled_time_overflow_returns_overflow_error() {
    let (env, admin, usdc, client) = setup();
    let pid = client.create_product(
        &admin,
        &CreateProductParams {
            name: soroban_sdk::String::from_str(&env, "p_crop"),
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

    env.ledger().with_mut(|l| l.timestamp = 1_000);

    // start_time = u64::MAX causes start_time.checked_add(duration_secs) to overflow.
    // Must return Error::Overflow (#21), not Error::CoverageOutOfRange (#8).
    let res = client.try_buy_policy_scheduled(
        &buyer,
        &pid,
        &1_000_000_000i128,
        &30u32,
        &symbol_short!("kis2606"),
        &u64::MAX,
        &usdc,
    );

    assert_eq!(
        res.unwrap_err().unwrap(),
        soroban_sdk::Error::from_contract_error(Error::Overflow as u32)
    );
}

// max_duration_days = 3650 days * 86 400 s/day = 315 360 000 s, well within u64.
// Verifies the checked_mul path doesn't panic and end_time is computed correctly.
#[test]
fn max_duration_days_3650_computes_correct_end_time() {
    let (env, admin, usdc, client) = setup();
    env.ledger().with_mut(|l| l.timestamp = START_TS);

    let pid = client.create_product(
        &admin,
        &CreateProductParams {
            name: soroban_sdk::String::from_str(&env, "p_max"),
            category: symbol_short!("crop"),
            oracle_key: symbol_short!("kis2606"),
            expected_token: usdc.clone(),
            trigger_type: TriggerType::Threshold,
            oracle_data_type: symbol_short!("weather"),
            trigger_threshold: 50_000_000,
            trigger_comparison: TriggerComparison::LessThan,
            coverage_min: 100_000_000,
            coverage_max: 10_000_000_000,
            premium_rate_bps: 100,
            max_duration_days: 3_650,
        },
    );

    let buyer = Address::generate(&env);
    StellarAssetClient::new(&env, &usdc).mint(&buyer, &10_000_000_000i128);

    let policy_id = client.buy_policy_scheduled(
        &buyer,
        &pid,
        &1_000_000_000i128,
        &3_650u32,
        &symbol_short!("kis2606"),
        &START_TS,
        &usdc,
    );

    let policy = client.get_policy(&policy_id);
    assert_eq!(policy.start_time, START_TS);
    // 3650 * 86_400 = 315_360_000
    assert_eq!(policy.end_time, START_TS + 315_360_000);
}

// Passing duration_days beyond the product's max_duration_days must return
// InvalidDurationRange, not Overflow.
#[test]
fn duration_days_exceeding_product_max_returns_invalid_duration_range() {
    let (env, admin, usdc, client) = setup();
    env.ledger().with_mut(|l| l.timestamp = START_TS);

    let pid = client.create_product(
        &admin,
        &CreateProductParams {
            name: soroban_sdk::String::from_str(&env, "p_short"),
            category: symbol_short!("crop"),
            oracle_key: symbol_short!("kis2606"),
            expected_token: usdc.clone(),
            trigger_type: TriggerType::Threshold,
            oracle_data_type: symbol_short!("weather"),
            trigger_threshold: 50_000_000,
            trigger_comparison: TriggerComparison::LessThan,
            coverage_min: 100_000_000,
            coverage_max: 10_000_000_000,
            premium_rate_bps: 300,
            max_duration_days: 365,
        },
    );

    let buyer = Address::generate(&env);
    StellarAssetClient::new(&env, &usdc).mint(&buyer, &1_000_000_000i128);

    // 366 > 365: must fail with InvalidDurationRange, not Overflow.
    let res = client.try_buy_policy_scheduled(
        &buyer,
        &pid,
        &1_000_000_000i128,
        &366u32,
        &symbol_short!("kis2606"),
        &START_TS,
        &usdc,
    );

    assert_eq!(
        res.unwrap_err().unwrap(),
        soroban_sdk::Error::from_contract_error(Error::DurationTooLong as u32)
    );
}
