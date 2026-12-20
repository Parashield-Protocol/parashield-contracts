#![allow(clippy::inconsistent_digit_grouping)]
//! Advanced policy-engine tests: emergency pause, product deprecation, cancel.
#![cfg(test)]

extern crate std;

use soroban_sdk::{
    testutils::{Address as _, Events as _, Ledger as _},
    token, vec, Address, Env, String, Symbol, TryFromVal,
};

use crate::{
    BatchBuyItem, CreateProductParams, PolicyEngine, PolicyEngineClient, ProductStatus,
    TriggerComparison, TriggerType, COOLING_OFF_REFUND_SECONDS,
};
use soroban_sdk::symbol_short;

fn basic_params(env: &Env, usdc: &Address) -> CreateProductParams {
    CreateProductParams {
        name: String::from_str(env, "crop"),
        category: symbol_short!("crop"),
        oracle_key: symbol_short!("kis2606"),
        expected_token: usdc.clone(),
        trigger_type: TriggerType::Threshold,
        oracle_data_type: symbol_short!("weather"),
        trigger_threshold: 500_000_000i128,
        trigger_comparison: TriggerComparison::LessThan,
        coverage_min: 100_0000000i128,
        coverage_max: 100_000_0000000i128,
        premium_rate_bps: 300u32,
        max_duration_days: 90u32,
    }
}

fn setup() -> (
    Env,
    PolicyEngineClient<'static>,
    Address,
    Address,
    Address,
    Address,
) {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let oracle = Address::generate(&env);
    let user = Address::generate(&env);

    let usdc = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    token::StellarAssetClient::new(&env, &usdc).mint(&user, &10_000_0000000i128);
    token::StellarAssetClient::new(&env, &usdc).mint(&admin, &1_000_000_0000000i128);

    let pe_id = env.register(PolicyEngine, ());
    let pe = PolicyEngineClient::new(&env, &pe_id);
    pe.initialize(&admin, &usdc, &oracle);

    // fund the contract for coverage payouts
    token::StellarAssetClient::new(&env, &usdc).mint(&pe_id, &1_000_000_0000000i128);

    (env, pe, admin, oracle, user, usdc)
}

#[test]
#[should_panic(expected = "Error(Contract, #25)")]
fn zero_contract_address_cannot_be_proposed_as_oracle() {
    let (env, pe, admin, _, _, _) = setup();
    let zero_contract = Address::from_string(&String::from_str(
        &env,
        "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABSC4",
    ));

    pe.propose_oracle_change(&admin, &zero_contract);
}

// ── emergency pause ────────────────────────────────────────────────────────────

#[test]
fn is_paused_defaults_to_false() {
    let (_, pe, _, _, _, _) = setup();
    assert!(!pe.is_paused());
}

#[test]
fn emergency_pause_sets_paused_flag() {
    let (_, pe, admin, _, _, _) = setup();
    pe.emergency_pause(&admin);
    assert!(pe.is_paused());
}

#[test]
fn emergency_resume_clears_paused_flag() {
    let (_, pe, admin, _, _, _) = setup();
    pe.emergency_pause(&admin);
    pe.emergency_resume(&admin);
    assert!(!pe.is_paused());
}

#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn non_admin_cannot_pause() {
    let (_env, pe, _, _, user, _) = setup();
    pe.emergency_pause(&user);
}

// ── product lifecycle ──────────────────────────────────────────────────────────

#[test]
fn deprecate_product_removes_from_active_list() {
    let (env, pe, admin, _, _, usdc) = setup();
    let prod_id = pe.create_product(&admin, &basic_params(&env, &usdc));
    assert_eq!(pe.get_active_products().len(), 1);
    pe.deprecate_product(&admin, &prod_id);
    assert_eq!(pe.get_active_products().len(), 0);
    let prod = pe.get_product(&prod_id);
    assert_eq!(prod.status, ProductStatus::Deprecated);
}

#[test]
fn pause_product_removes_from_active_list() {
    let (env, pe, admin, _, _, usdc) = setup();
    let prod_id = pe.create_product(&admin, &basic_params(&env, &usdc));
    assert_eq!(pe.get_active_products().len(), 1);
    pe.pause_product(&admin, &prod_id);
    let prod = pe.get_product(&prod_id);
    assert_eq!(prod.status, ProductStatus::Paused);
    assert_eq!(pe.get_active_products().len(), 0);
}

// ── policy cancellation ────────────────────────────────────────────────────────

#[test]
fn cancel_policy_returns_premium_to_holder() {
    let (env, pe, admin, _, user, usdc) = setup();
    let prod_id = pe.create_product(&admin, &basic_params(&env, &usdc));
    let policy_id = pe.buy_policy(
        &user,
        &prod_id,
        &1_000_0000000i128,
        &30u32,
        &symbol_short!("kis2606"),
        &usdc,
    );
    pe.cancel_policy(&user, &policy_id, &soroban_sdk::Bytes::new(&env));
    let policy = pe.get_policy(&policy_id);
    assert_eq!(policy.status, crate::PolicyStatus::Cancelled);
}

// ── user policy query ─────────────────────────────────────────────────────────

#[test]
fn get_user_policies_tracks_multiple_policies() {
    let (env, pe, admin, _, user, usdc) = setup();
    let prod_id = pe.create_product(&admin, &basic_params(&env, &usdc));
    pe.buy_policy(
        &user,
        &prod_id,
        &200_0000000i128,
        &30u32,
        &symbol_short!("kis2606"),
        &usdc,
    );
    pe.buy_policy(
        &user,
        &prod_id,
        &300_0000000i128,
        &30u32,
        &symbol_short!("kis2606"),
        &usdc,
    );
    // Verify first page (limit 1)
    let p1 = pe.get_user_policies(&user, &0u32, &1u32);
    assert_eq!(p1.len(), 1);

    // Verify second page (limit 1, offset 1)
    let p2 = pe.get_user_policies(&user, &1u32, &1u32);
    assert_eq!(p2.len(), 1);
    assert_ne!(p1.get(0), p2.get(0));

    // A very large page size must not overflow when added to a nonzero offset.
    let remaining = pe.get_user_policies(&user, &1u32, &u32::MAX);
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining.get(0), p2.get(0));

    // Verify offset out of bounds
    let p3 = pe.get_user_policies(&user, &2u32, &1u32);
    assert_eq!(p3.len(), 0);
}

// ── pro-rated cancellation refund ──────────────────────────────────────────────

/// Cancelling halfway through the coverage period must refund only the *unearned*
/// portion of the premium — never 100%. Guards against free-coverage exploit.
#[test]
fn cancel_policy_prorates_refund_by_elapsed_time() {
    use soroban_sdk::testutils::Ledger as _;

    let (env, pe, admin, _, user, usdc) = setup();
    let prod_id = pe.create_product(&admin, &basic_params(&env, &usdc));

    // Buy at t=0 with a 30-day policy.
    env.ledger().with_mut(|l| l.timestamp = 0);
    let policy_id = pe.buy_policy(
        &user,
        &prod_id,
        &1_000_0000000i128,
        &30u32,
        &symbol_short!("kis2606"),
        &usdc,
    );

    let policy = pe.get_policy(&policy_id);
    let premium = policy.premium_paid;
    assert!(premium > 0);

    // Advance to the exact midpoint of the coverage window.
    let midpoint = policy.start_time + (policy.end_time - policy.start_time) / 2;
    env.ledger().with_mut(|l| l.timestamp = midpoint);

    let refund = pe.cancel_policy(&user, &policy_id, &soroban_sdk::Bytes::new(&env));

    // Refund must be strictly partial: roughly half the premium (allow ±1 stroop
    // rounding), and never the full amount.
    assert!(refund > 0, "half-elapsed refund should be positive");
    assert!(refund < premium, "half-elapsed refund must not be 100%");
    let expected_half = premium / 2;
    assert!(
        (refund - expected_half).abs() <= 1,
        "refund should be ~half the premium"
    );
}

/// Cancel at a known elapsed duration (10 of 30 days) and assert the exact
/// refund amount against a hand-calculated expected value. This catches an
/// off-by-one or integer-division bug in the pro-rating formula that a mere
/// "cancellation succeeds" test would miss.
#[test]
fn cancel_policy_refund_matches_hand_calculated_value_at_known_elapsed() {
    use soroban_sdk::testutils::Ledger as _;

    let (env, pe, admin, _, user, usdc) = setup();
    let prod_id = pe.create_product(&admin, &basic_params(&env, &usdc));

    env.ledger().with_mut(|l| l.timestamp = 0);
    let policy_id = pe.buy_policy(
        &user,
        &prod_id,
        &1_000_0000000i128,
        &30u32,
        &symbol_short!("kis2606"),
        &usdc,
    );

    let policy = pe.get_policy(&policy_id);
    // Hand-calculated: premium = coverage * rate_bps * duration_days / 365 / 10_000
    //   = 10_000_000_000 * 300 * 30 / 365 / 10_000 = 24_657_534
    assert_eq!(policy.premium_paid, 24_657_534i128);

    // Advance 10 of the 30 days (864_000 of 2_592_000 seconds elapsed).
    env.ledger().with_mut(|l| l.timestamp = 864_000);

    let refund = pe.cancel_policy(&user, &policy_id, &soroban_sdk::Bytes::new(&env));

    // earned = premium_paid * elapsed_capped / total_duration
    //        = 24_657_534 * 864_000 / 2_592_000 = 8_219_178
    // refund = premium_paid - earned = 16_438_356
    assert_eq!(refund, 16_438_356i128);
}

/// buy_policy must be rejected while the contract is under emergency pause.
#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn buy_policy_blocked_while_paused() {
    let (env, pe, admin, _, user, usdc) = setup();
    let prod_id = pe.create_product(&admin, &basic_params(&env, &usdc));
    pe.emergency_pause(&admin);
    // Purchasing while paused must panic with Unauthorized (#3).
    pe.buy_policy(
        &user,
        &prod_id,
        &1_000_0000000i128,
        &30u32,
        &symbol_short!("kis2606"),
        &usdc,
    );
}

#[test]
fn test_pay_claim_insufficient_funds_reverts_policy_active() {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let oracle = Address::generate(&env);
    let user = Address::generate(&env);

    let usdc = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    token::StellarAssetClient::new(&env, &usdc).mint(&user, &10_000_0000000i128);

    let pe_id = env.register(PolicyEngine, ());
    let pe = PolicyEngineClient::new(&env, &pe_id);
    pe.initialize(&admin, &usdc, &oracle);

    let prod_id = pe.create_product(&admin, &basic_params(&env, &usdc));
    let policy_id = pe.buy_policy(
        &user,
        &prod_id,
        &1_000_0000000i128,
        &30u32,
        &symbol_short!("kis2606"),
        &usdc,
    );

    let claims_processor = Address::generate(&env);
    pe.set_claims_processor(&admin, &claims_processor);

    // Call pay_claim from claims_processor. Should fail since contract has no payout funds.
    let res = pe.try_pay_claim(&claims_processor, &policy_id);
    assert!(res.is_err());

    // Verify policy remains Active (reverted)
    let policy = pe.get_policy(&policy_id);
    assert_eq!(policy.status, crate::PolicyStatus::Active);
}

// ── #357: batch_buy_policy ────────────────────────────────────────────────────

#[test]
fn batch_buy_policy_creates_all_policies_and_pulls_premium() {
    let (env, pe, admin, _oracle, user, usdc) = setup();
    let prod_id = pe.create_product(&admin, &basic_params(&env, &usdc));

    let items = vec![
        &env,
        BatchBuyItem {
            product_id: prod_id,
            coverage_amount: 200_0000000i128,
            duration_days: 30,
            oracle_key: symbol_short!("kis2606"),
            payment_token: usdc.clone(),
            start_time: None,
        },
        BatchBuyItem {
            product_id: prod_id,
            coverage_amount: 300_0000000i128,
            duration_days: 45,
            oracle_key: symbol_short!("kis2607"),
            payment_token: usdc.clone(),
            start_time: None,
        },
    ];

    let ids = pe.batch_buy_policy(&user, &items);
    assert_eq!(ids.len(), 2);

    let listed = pe.get_user_policies(&user, &0u32, &10u32);
    assert_eq!(listed.len(), 2);
    assert_eq!(
        pe.get_policy(&ids.get_unchecked(0)).coverage_amount,
        200_0000000i128
    );
    assert_eq!(
        pe.get_policy(&ids.get_unchecked(1)).coverage_amount,
        300_0000000i128
    );
}

#[test]
fn batch_buy_policy_honors_each_optional_start_time() {
    let (env, pe, admin, _oracle, user, usdc) = setup();
    let prod_id = pe.create_product(&admin, &basic_params(&env, &usdc));
    let now = env.ledger().timestamp();
    let scheduled_start = now + 3_600;
    let items = vec![
        &env,
        BatchBuyItem {
            product_id: prod_id,
            coverage_amount: 200_0000000i128,
            duration_days: 30,
            oracle_key: symbol_short!("kis2606"),
            payment_token: usdc.clone(),
            start_time: Some(scheduled_start),
        },
        BatchBuyItem {
            product_id: prod_id,
            coverage_amount: 300_0000000i128,
            duration_days: 30,
            oracle_key: symbol_short!("kis2607"),
            payment_token: usdc,
            start_time: None,
        },
    ];

    let ids = pe.batch_buy_policy(&user, &items);
    assert_eq!(
        pe.get_policy(&ids.get_unchecked(0)).start_time,
        scheduled_start
    );
    assert_eq!(pe.get_policy(&ids.get_unchecked(1)).start_time, now);
}

#[test]
fn cancellation_refunds_product_token_during_cooling_off_window() {
    let (env, pe, admin, _oracle, user, usdc) = setup();
    let alternate_token = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    token::StellarAssetClient::new(&env, &alternate_token).mint(&user, &10_000_0000000i128);
    let mut params = basic_params(&env, &usdc);
    params.expected_token = alternate_token.clone();
    let product_id = pe.create_product(&admin, &params);
    let alternate_before = token::Client::new(&env, &alternate_token).balance(&user);
    let usdc_before = token::Client::new(&env, &usdc).balance(&user);

    let policy_id = pe.buy_policy(
        &user,
        &product_id,
        &1_000_0000000i128,
        &30u32,
        &symbol_short!("kis2606"),
        &alternate_token,
    );
    let premium = pe.get_policy(&policy_id).premium_paid;
    env.ledger().with_mut(|ledger| {
        ledger.timestamp += COOLING_OFF_REFUND_SECONDS - 1;
    });

    let refund = pe.cancel_policy(&user, &policy_id, &soroban_sdk::Bytes::new(&env));

    assert_eq!(refund, premium);
    assert_eq!(
        token::Client::new(&env, &alternate_token).balance(&user),
        alternate_before
    );
    assert_eq!(token::Client::new(&env, &usdc).balance(&user), usdc_before);
}

#[test]
fn pay_claim_uses_product_expected_token() {
    let (env, pe, admin, _oracle, user, usdc) = setup();
    let alternate_token = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    token::StellarAssetClient::new(&env, &alternate_token).mint(&user, &10_000_0000000i128);
    token::StellarAssetClient::new(&env, &alternate_token)
        .mint(&pe.address, &1_000_000_0000000i128);
    let mut params = basic_params(&env, &usdc);
    params.expected_token = alternate_token.clone();
    let product_id = pe.create_product(&admin, &params);
    let claims_processor = Address::generate(&env);
    pe.set_claims_processor(&admin, &claims_processor);
    let policy_id = pe.buy_policy(
        &user,
        &product_id,
        &500_0000000i128,
        &30u32,
        &symbol_short!("kis2606"),
        &alternate_token,
    );

    let user_alternate_before = token::Client::new(&env, &alternate_token).balance(&user);
    let user_usdc_before = token::Client::new(&env, &usdc).balance(&user);
    pe.pay_claim(&claims_processor, &policy_id);

    assert_eq!(
        token::Client::new(&env, &alternate_token).balance(&user) - user_alternate_before,
        500_0000000i128
    );
    assert_eq!(token::Client::new(&env, &usdc).balance(&user), user_usdc_before);
}

#[test]
#[should_panic(expected = "Error(Contract, #29)")]
fn batch_buy_policy_rejects_empty_batch() {
    let (env, pe, _admin, _oracle, user, _) = setup();
    let items: soroban_sdk::Vec<BatchBuyItem> = soroban_sdk::Vec::new(&env);
    pe.batch_buy_policy(&user, &items);
}

#[test]
#[should_panic(expected = "Error(Contract, #30)")]
fn batch_buy_policy_rejects_oversized_batch() {
    let (env, pe, admin, _oracle, user, usdc) = setup();
    let prod_id = pe.create_product(&admin, &basic_params(&env, &usdc));
    let mut items = soroban_sdk::Vec::new(&env);
    for _ in 0..21u32 {
        items.push_back(BatchBuyItem {
            product_id: prod_id,
            coverage_amount: 100_0000000i128,
            duration_days: 1,
            oracle_key: symbol_short!("kis2606"),
            payment_token: usdc.clone(),
            start_time: None,
        });
    }
    pe.batch_buy_policy(&user, &items);
}

#[test]
#[should_panic]
fn batch_buy_policy_is_atomic_on_bad_item() {
    let (env, pe, admin, _oracle, user, usdc) = setup();
    let prod_id = pe.create_product(&admin, &basic_params(&env, &usdc));
    // Second item has a bogus product id -> whole batch reverts.
    let items = vec![
        &env,
        BatchBuyItem {
            product_id: prod_id,
            coverage_amount: 200_0000000i128,
            duration_days: 30,
            oracle_key: symbol_short!("kis2606"),
            payment_token: usdc.clone(),
            start_time: None,
        },
        BatchBuyItem {
            product_id: 9_999u128,
            coverage_amount: 200_0000000i128,
            duration_days: 30,
            oracle_key: symbol_short!("kis2607"),
            payment_token: usdc.clone(),
            start_time: None,
        },
    ];
    pe.batch_buy_policy(&user, &items);
}

// ── #358: transfer_policy ─────────────────────────────────────────────────────

#[test]
fn transfer_policy_moves_ownership_and_index() {
    let (env, pe, admin, _oracle, user, usdc) = setup();
    let to = Address::generate(&env);
    let prod_id = pe.create_product(&admin, &basic_params(&env, &usdc));
    let policy_id = pe.buy_policy(
        &user,
        &prod_id,
        &500_0000000i128,
        &30u32,
        &symbol_short!("kis2606"),
        &usdc,
    );

    pe.transfer_policy(&user, &to, &policy_id);

    assert_eq!(pe.get_policy(&policy_id).policyholder, to);
    assert_eq!(pe.get_user_policies(&user, &0u32, &10u32).len(), 0);
    let to_list = pe.get_user_policies(&to, &0u32, &10u32);
    assert_eq!(to_list.len(), 1);
    assert_eq!(to_list.get_unchecked(0), policy_id);
}

#[test]
#[should_panic(expected = "Error(Contract, #25)")]
fn transfer_policy_rejects_contract_policyholder() {
    let (env, pe, admin, _oracle, user, usdc) = setup();
    let contract_holder = env.register(PolicyEngine, ());
    let prod_id = pe.create_product(&admin, &basic_params(&env, &usdc));
    let policy_id = pe.buy_policy(
        &user,
        &prod_id,
        &500_0000000i128,
        &30u32,
        &symbol_short!("kis2606"),
        &usdc,
    );

    pe.transfer_policy(&user, &contract_holder, &policy_id);
}

#[test]
#[should_panic(expected = "Error(Contract, #25)")]
fn buy_policy_rejects_contract_policyholder() {
    let (env, pe, admin, _oracle, _user, usdc) = setup();
    let contract_holder = env.register(PolicyEngine, ());
    let prod_id = pe.create_product(&admin, &basic_params(&env, &usdc));

    pe.buy_policy(
        &contract_holder,
        &prod_id,
        &500_0000000i128,
        &30u32,
        &symbol_short!("kis2606"),
        &usdc,
    );
}

#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn transfer_policy_rejects_non_owner() {
    let (env, pe, admin, _oracle, user, usdc) = setup();
    let stranger = Address::generate(&env);
    let to = Address::generate(&env);
    let prod_id = pe.create_product(&admin, &basic_params(&env, &usdc));
    let policy_id = pe.buy_policy(
        &user,
        &prod_id,
        &500_0000000i128,
        &30u32,
        &symbol_short!("kis2606"),
        &usdc,
    );
    pe.transfer_policy(&stranger, &to, &policy_id);
}

#[test]
#[should_panic(expected = "Error(Contract, #7)")]
fn transfer_policy_rejects_cancelled_policy() {
    let (env, pe, admin, _oracle, user, usdc) = setup();
    let to = Address::generate(&env);
    let prod_id = pe.create_product(&admin, &basic_params(&env, &usdc));
    let policy_id = pe.buy_policy(
        &user,
        &prod_id,
        &500_0000000i128,
        &30u32,
        &symbol_short!("kis2606"),
        &usdc,
    );
    pe.cancel_policy(&user, &policy_id, &soroban_sdk::Bytes::new(&env));
    pe.transfer_policy(&user, &to, &policy_id);
}

#[test]
fn transfer_policy_self_transfer_returns_early_without_event() {
    let (env, pe, admin, _oracle, user, usdc) = setup();
    let other = Address::generate(&env);
    let prod_id = pe.create_product(&admin, &basic_params(&env, &usdc));
    let policy_id = pe.buy_policy(
        &user,
        &prod_id,
        &500_0000000i128,
        &30u32,
        &symbol_short!("kis2606"),
        &usdc,
    );

    // Intentional no-op: from == to returns early before emitting policy_transferred.
    pe.transfer_policy(&user, &user, &policy_id);

    assert_eq!(
        env.events().all().len(),
        0,
        "self-transfer early return must not emit any event"
    );
    assert_eq!(pe.get_policy(&policy_id).policyholder, user);
    let user_list = pe.get_user_policies(&user, &0u32, &10u32);
    assert_eq!(user_list.len(), 1);
    assert_eq!(user_list.get_unchecked(0), policy_id);

    // Contrast with a real transfer, which emits the policy_transferred event.
    pe.transfer_policy(&user, &other, &policy_id);
    let topic = Symbol::new(&env, "policy_transferred");
    let emitted = env.events().all().iter().any(|event| {
        event
            .1
            .iter()
            .any(|v| soroban_sdk::Symbol::try_from_val(&env, &v) == Ok(topic.clone()))
    });
    assert!(emitted, "real transfer must emit policy_transferred event");
}

// ── #896: oracle_key validation consistency (create_product & buy_policy) ─────

#[test]
#[should_panic(expected = "Error(Contract, #20)")]
fn buy_policy_rejects_oracle_key_too_short() {
    let (env, pe, admin, _oracle, user, usdc) = setup();
    let prod_id = pe.create_product(&admin, &basic_params(&env, &usdc));
    // 2-character oracle key must be rejected (min 3 chars required)
    pe.buy_policy(
        &user,
        &prod_id,
        &500_0000000i128,
        &30u32,
        &symbol_short!("ab"),
        &usdc,
    );
}

#[test]
#[should_panic(expected = "Error(Contract, #20)")]
fn buy_policy_rejects_oracle_key_all_numeric() {
    let (env, pe, admin, _oracle, user, usdc) = setup();
    let prod_id = pe.create_product(&admin, &basic_params(&env, &usdc));
    // Pure numeric key (no alpha char) must be rejected
    pe.buy_policy(
        &user,
        &prod_id,
        &500_0000000i128,
        &30u32,
        &symbol_short!("12345"),
        &usdc,
    );
}

#[test]
#[should_panic(expected = "Error(Contract, #20)")]
fn create_product_rejects_oracle_key_too_short() {
    let (env, pe, admin, _oracle, _user, usdc) = setup();
    let mut params = basic_params(&env, &usdc);
    params.oracle_key = symbol_short!("ab");
    pe.create_product(&admin, &params);
}

#[test]
#[should_panic(expected = "Error(Contract, #20)")]
fn create_product_rejects_oracle_key_all_numeric() {
    let (env, pe, admin, _oracle, _user, usdc) = setup();
    let mut params = basic_params(&env, &usdc);
    params.oracle_key = symbol_short!("12345");
    pe.create_product(&admin, &params);
}

#[test]
fn buy_policy_accepts_valid_oracle_key() {
    let (env, pe, admin, _oracle, user, usdc) = setup();
    let prod_id = pe.create_product(&admin, &basic_params(&env, &usdc));
    let policy_id = pe.buy_policy(
        &user,
        &prod_id,
        &500_0000000i128,
        &30u32,
        &symbol_short!("kis2606"),
        &usdc,
    );
    assert!(policy_id > 0);
    let policy = pe.get_policy(&policy_id);
    assert_eq!(policy.oracle_key, symbol_short!("kis2606"));
}

// ── #356 / #827: admin transfer timelock ─────────────────────────────────────

#[test]
#[should_panic(expected = "Error(Contract, #24)")]
fn accept_admin_rejected_before_timelock() {
    let (env, pe, admin, _oracle, _user, _) = setup();
    let new_admin = Address::generate(&env);
    pe.propose_new_admin(&admin, &new_admin);
    // Immediately accepting must fail — ADMIN_TRANSFER_TIMELOCK has not elapsed.
    pe.accept_admin(&new_admin);
}

#[test]
#[should_panic(expected = "Error(Contract, #24)")]
fn accept_admin_rejected_one_second_before_timelock() {
    let (env, pe, admin, _oracle, _user, _) = setup();
    let new_admin = Address::generate(&env);
    pe.propose_new_admin(&admin, &new_admin);
    env.ledger()
        .with_mut(|l| l.timestamp += parashield_common::ADMIN_TRANSFER_TIMELOCK - 1);
    pe.accept_admin(&new_admin);
}

#[test]
fn accept_admin_succeeds_exactly_at_and_after_timelock() {
    let (env, pe, admin, _oracle, _user, _) = setup();
    let new_admin = Address::generate(&env);
    pe.propose_new_admin(&admin, &new_admin);
    env.ledger()
        .with_mut(|l| l.timestamp += parashield_common::ADMIN_TRANSFER_TIMELOCK);
    pe.accept_admin(&new_admin);
    assert_eq!(pe.get_admin(), new_admin);
    assert_eq!(pe.get_pending_admin_since(), 0);
}

#[test]
fn accept_admin_succeeds_after_timelock() {
    let (env, pe, admin, _oracle, _user, _) = setup();
    let new_admin = Address::generate(&env);
    pe.propose_new_admin(&admin, &new_admin);
    env.ledger()
        .with_mut(|l| l.timestamp += parashield_common::ADMIN_TRANSFER_TIMELOCK + 1);
    pe.accept_admin(&new_admin);
    assert_eq!(pe.get_admin(), new_admin);
    assert_eq!(pe.get_pending_admin_since(), 0);
}

/// Zero-width coverage bounds (`coverage_min == coverage_max`) are
/// intentionally rejected with `InvalidCoverageRange` (#1003).
#[test]
#[should_panic(expected = "Error(Contract, #9)")]
fn create_product_rejects_equal_coverage_min_and_max() {
    let (env, pe, admin, _oracle, _user, usdc) = setup();
    let mut params = basic_params(&env, &usdc);
    params.coverage_max = params.coverage_min;
    pe.create_product(&admin, &params);
}
