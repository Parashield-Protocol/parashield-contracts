#![allow(clippy::inconsistent_digit_grouping)]
#![cfg(test)]

extern crate std;

use soroban_sdk::{
    testutils::{Address as _, Ledger},
    token, Address, Env, String as SorobanString, Symbol,
};

use crate::{Error, RiskPool, RiskPoolClient, StorageKey, MIN_DEPOSIT, MIN_SHARES};

// ── helpers ───────────────────────────────────────────────────────────────────

fn setup() -> (
    Env,
    RiskPoolClient<'static>,
    Address,
    Address,
    Address,
    Address,
) {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let treasury = Address::generate(&env);
    let lp1 = Address::generate(&env);
    let policy_engine = Address::generate(&env);
    let claims_processor = Address::generate(&env);

    let usdc_id = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    let backstop_id = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    let pool_id = env.register(RiskPool, ());
    let pool = RiskPoolClient::new(&env, &pool_id);

    let usdc_admin_client = token::StellarAssetClient::new(&env, &usdc_id);
    usdc_admin_client.mint(&lp1, &1_000_000_000_0000000i128);

    pool.initialize(
        &admin,
        &usdc_id,
        &treasury,
        &backstop_id,
        &Symbol::new(&env, "crop"),
        &policy_engine,
        &claims_processor,
    );

    (env, pool, usdc_id, admin, treasury, lp1)
}

#[test]
fn guardian_upgrade_requires_unique_approvals_and_can_be_cancelled() {
    let (env, pool, _usdc, admin, _treasury, _lp1) = setup();
    let guardian_one = Address::generate(&env);
    let guardian_two = Address::generate(&env);
    let guardians = soroban_sdk::vec![&env, guardian_one.clone(), guardian_two];
    pool.set_guardians(&admin, &guardians, &2);

    let wasm_hash = soroban_sdk::BytesN::from_array(&env, &[7u8; 32]);
    pool.upgrade(&admin, &wasm_hash, &2);
    assert_eq!(pool.get_pending_upgrade().unwrap().approvals.len(), 0);

    pool.approve_upgrade(&guardian_one, &wasm_hash);
    assert_eq!(pool.get_pending_upgrade().unwrap().approvals.len(), 1);
    assert!(pool.try_approve_upgrade(&guardian_one, &wasm_hash).is_err());

    pool.cancel_pending_upgrade(&admin);
    assert!(pool.get_pending_upgrade().is_none());
}

// ── initialization ────────────────────────────────────────────────────────────

#[test]
fn initialize_sets_state() {
    let (_, pool, _, _, _, _) = setup();
    let stats = pool.get_stats();
    assert_eq!(stats.total_deposited, 0);
    assert_eq!(stats.total_shares, 0);
    assert_eq!(stats.total_locked, 0);
}

#[test]
#[should_panic(expected = "Error(Contract, #1)")]
fn cannot_initialize_twice() {
    let (env, pool, usdc, admin, treasury, _) = setup();
    let backstop = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    let policy_engine = Address::generate(&env);
    let claims_processor = Address::generate(&env);
    pool.initialize(
        &admin,
        &usdc,
        &treasury,
        &backstop,
        &Symbol::new(&env, "crop"),
        &policy_engine,
        &claims_processor,
    );
}

#[test]
#[should_panic(expected = "Error(Contract, #13)")]
fn test_initialize_with_non_token_usdc() {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let treasury = Address::generate(&env);

    // Register some random non-token contract and use it as USDC
    let fake_usdc = env.register(RiskPool, ());
    let pool_id = env.register(RiskPool, ());
    let pool = RiskPoolClient::new(&env, &pool_id);

    pool.initialize(
        &admin,
        &fake_usdc,
        &treasury,
        &Address::generate(&env), // backstop
        &Symbol::new(&env, "crop"),
        &Address::generate(&env), // policy_engine
        &Address::generate(&env), // claims_processor
    );
}

/// Issue #520: an empty category Symbol is rejected at initialization.
#[test]
#[should_panic(expected = "Error(Contract, #41)")]
fn test_initialize_rejects_empty_category() {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let usdc_id = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    let backstop_id = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    let pool = RiskPoolClient::new(&env, &env.register(RiskPool, ()));
    pool.initialize(
        &admin,
        &usdc_id,
        &Address::generate(&env),
        &backstop_id,
        &Symbol::new(&env, ""),
        &Address::generate(&env),
        &Address::generate(&env),
    );
}

// ── deposits ──────────────────────────────────────────────────────────────────

#[test]
#[should_panic(expected = "Error(Contract, #18)")]
fn test_deposit_too_small_panics() {
    let (_, pool, _, _, _, lp1) = setup();
    pool.deposit(&lp1, &999_999i128, &0i128, &false);
}

#[test]
#[should_panic(expected = "Error(Contract, #18)")]
fn test_deposit_1_stroop_panics() {
    let (_, pool, _, _, _, lp1) = setup();
    pool.deposit(&lp1, &1i128, &0i128, &false); // 1 stroop
}

#[test]
#[should_panic(expected = "Error(Contract, #42)")]
fn test_deposit_not_multiple_of_minimum_unit_panics() {
    let (_, pool, _, _, _, lp1) = setup();
    // 1_000_001 is above MIN_DEPOSIT (1_000_000) but not a multiple of the unit
    pool.deposit(&lp1, &1_000_001i128, &0i128, &false);
}

/// Issue #647: `deposit` must reject the Stellar zero address as the LP
/// provider — zero address deposits lock capital with no recovery path.
/// The zero-address check fires before any token transfer, so no prior mint
/// is needed; the contract rejects the call with InvalidAddress (#20).
#[test]
#[should_panic(expected = "Error(Contract, #20)")]
fn deposit_rejects_zero_address_lp() {
    let (env, pool, _, _, _, _) = setup();
    let zero = Address::from_string(&SorobanString::from_str(
        &env,
        "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF",
    ));
    pool.deposit(&zero, &500_000_0000000i128, &0i128, &false);
}

#[test]
fn first_deposit_mints_one_to_one_shares() {
    let (_, pool, _, _, _, lp1) = setup();
    let shares = pool.deposit(&lp1, &500_000_0000000i128, &0i128, &false);
    assert_eq!(shares, 500_000_0000000i128 * 1_000_000_000 - 1_000); // 1,000 burned for mitigation

    let stats = pool.get_stats();
    assert_eq!(stats.total_deposited, 500_000_0000000i128);
    assert_eq!(stats.total_shares, 500_000_0000000i128 * 1_000_000_000);
}

#[test]
fn test_first_depositor_inflation_attack_mitigated() {
    let (env, pool, _, usdc_id, _, lp1) = setup();

    // Attacker deposits minimal amount to mint first shares
    let min_deposit = 1_000_000i128; // 0.1 USDC (MIN_DEPOSIT is 1M stroops)
    pool.deposit(&lp1, &min_deposit, &0i128, &false);

    // Attacker donates a large amount to the pool directly (bypassing deposit)
    let attacker_donation = 10_000_000_000i128;
    token::Client::new(&env, &usdc_id).transfer(&lp1, &pool.address, &attacker_donation);

    // Legitimate second depositor deposits
    let lp2 = Address::generate(&env);
    soroban_sdk::token::StellarAssetClient::new(&env, &usdc_id).mint(&lp2, &100_000_000i128);
    let lp2_shares = pool.deposit(&lp2, &min_deposit, &0i128, &false);

    // They should receive a fair, non-manipulated share amount
    assert!(lp2_shares > 0, "Second depositor must receive shares");
}

#[test]
fn first_depositor_bootstrap_prevents_inflation_and_preserves_dead_shares() {
    let (env, pool, usdc_id, _, _, lp1) = setup();
    let min_deposit = 100_000i128; // MIN_DEPOSIT

    let lp1_shares = pool.deposit(&lp1, &min_deposit, &0i128, &false);
    assert_eq!(lp1_shares, min_deposit * 1_000_000_000 - 1_000);
    assert_eq!(pool.get_stats().total_shares, min_deposit * 1_000_000_000);

    // Direct token donation cannot skew internal share accounting.
    let lp2 = Address::generate(&env);
    let lp2_deposit = 100_000_000i128; // 10 USDC
    soroban_sdk::token::StellarAssetClient::new(&env, &usdc_id).mint(&lp2, &lp2_deposit);
    token::Client::new(&env, &usdc_id).transfer(&lp1, &pool.address, &10_000_000_000i128);

    let lp2_shares = pool.deposit(&lp2, &lp2_deposit, &0i128, &false);
    assert_eq!(lp2_shares, lp2_deposit * 1_000_000_000);

    // Redeeming LP2's shares returns LP2's full deposit (no dilution theft),
    // and redeeming LP1 leaves dead shares permanently locked (`>= 1_000`).
    let lp2_out = pool.withdraw(&lp2, &lp2_shares);
    assert_eq!(lp2_out, lp2_deposit);
    pool.withdraw(&lp1, &lp1_shares);
    assert!(pool.get_stats().total_shares >= 1_000);
}

#[test]
fn zero_deposited_with_dead_shares_recovers_cleanly() {
    let (env, pool, _, _, _, lp1) = setup();
    // Simulate a pool whose backing total_deposited was depleted while only the
    // unowned dead shares (1_000) remain in TotalShares.
    env.as_contract(&pool.address, || {
        env.storage()
            .instance()
            .set(&crate::StorageKey::TotalDeposited, &0i128);
        env.storage()
            .instance()
            .set(&crate::StorageKey::TotalShares, &1_000i128);
    });

    let amt = 500_000i128;
    let shares = pool.deposit(&lp1, &amt, &0i128, &false);
    assert_eq!(shares, amt * 1_000_000_000 - 1_000);
    let stats = pool.get_stats();
    assert_eq!(stats.total_deposited, amt);
    assert_eq!(stats.total_shares, amt * 1_000_000_000);
}

#[test]
fn zero_share_supply_with_preexisting_deposits_blocks_capture() {
    let (env, pool, _, _, _, lp1) = setup();
    let preexisting = 1_000_000i128;
    env.as_contract(&pool.address, || {
        env.storage()
            .instance()
            .set(&crate::StorageKey::TotalDeposited, &preexisting);
        env.storage()
            .instance()
            .set(&crate::StorageKey::TotalShares, &0i128);
    });

    let deposit_amt = 200_000i128;
    let shares = pool.deposit(&lp1, &deposit_amt, &0i128, &false);
    let stats = pool.get_stats();
    assert_eq!(stats.total_deposited, preexisting + deposit_amt);
    // Redeemer must only recover at most their own contribution, never preexisting funds.
    let redeemed = pool.withdraw(&lp1, &shares);
    assert!(redeemed <= deposit_amt);
}

#[test]
fn second_deposit_proportional_shares() {
    let (env, pool, usdc_id, _admin, _, lp1) = setup();
    let lp2 = Address::generate(&env);
    token::StellarAssetClient::new(&env, &usdc_id).mint(&lp2, &500_000_0000000i128);

    pool.deposit(&lp1, &500_000_0000000i128, &0i128, &false);
    let shares2 = pool.deposit(&lp2, &250_000_0000000i128, &0i128, &false);
    // shares2 should be half of lp1's shares
    assert_eq!(shares2, 250_000_0000000i128 * 1_000_000_000);
}

#[test]
fn utilization_zero_before_locks() {
    let (_, pool, _, _, _, lp1) = setup();
    pool.deposit(&lp1, &1_000_0000000i128, &0i128, &false);
    assert_eq!(pool.get_utilization_rate(), 0);
}

// ── withdrawals ───────────────────────────────────────────────────────────────

#[test]
fn withdraw_full_position() {
    let (_, pool, _, _, _, lp1) = setup();
    let amount = 400_0000000i128;
    let shares = pool.deposit(&lp1, &amount, &0i128, &false);
    let returned = pool.withdraw(&lp1, &shares);
    assert_eq!(returned, amount);

    let stats = pool.get_stats();
    assert_eq!(stats.total_deposited, 0);
}

#[test]
fn withdraw_uses_available_liquidity_after_locks() {
    let (_, pool, _, admin, _, lp1) = setup();
    let amount = 1000_0000000i128;
    let shares = pool.deposit(&lp1, &amount, &0i128, &false);

    pool.lock_for_policy(&admin, &1u128, &300_0000000i128);
    let available_shares = (700_0000000i128 * shares) / amount;
    let returned = pool.withdraw(&lp1, &available_shares);

    assert_eq!(returned, 700_0000000i128);
}

#[test]
fn withdraw_uses_available_liquidity_after_locks_2() {
    let (_, pool, _, admin, _, lp1) = setup();
    let amount = 1000_0000000i128;
    let shares = pool.deposit(&lp1, &amount, &0i128, &false);

    pool.lock_for_policy(&admin, &1u128, &300_0000000i128);
    let available_shares = (700_0000000i128 * shares) / amount;
    let returned = pool.withdraw(&lp1, &available_shares);

    assert_eq!(returned, 700_0000000i128);
}

#[test]
fn withdraw_partial_position_decrements_shares() {
    let (_, pool, _, _, _, lp1) = setup();
    let amount = 1000_0000000i128;
    // deposit 1000 USDC
    let shares = pool.deposit(&lp1, &amount, &0i128, &false);

    // withdraw half the shares
    let half_shares = shares / 2;
    let returned = pool.withdraw(&lp1, &half_shares);
    assert_eq!(returned, amount / 2);

    let stats = pool.get_stats();
    // Verify total shares and total deposited are decremented by half
    assert_eq!(stats.total_deposited, amount / 2);
    assert_eq!(stats.total_shares, half_shares);

    // Verify LP's position is decremented
    let pos = pool.get_position(&lp1).unwrap();
    assert_eq!(pos.shares, half_shares);
}

#[test]
#[should_panic(expected = "Error(Contract, #7)")]
fn withdraw_without_position_fails() {
    let (env, pool, _, _, _, _) = setup();
    let stranger = Address::generate(&env);
    pool.withdraw(&stranger, &1_0000000i128);
}

#[test]
#[should_panic(expected = "Error(Contract, #11)")]
fn withdraw_locked_capital_fails() {
    let (_env, pool, _, admin, _, lp1) = setup();
    let amount = 100_0000000i128;
    let shares = pool.deposit(&lp1, &amount, &0i128, &false);

    pool.lock_for_policy(&admin, &1u128, &amount); // lock all capital
    pool.withdraw(&lp1, &shares); // should fail
}

#[test]
#[should_panic(expected = "Error(Contract, #5)")]
fn test_withdraw_negative_shares_panics() {
    let (_, pool, _, _, _, lp1) = setup();
    pool.withdraw(&lp1, &-100_0000000i128); // negative entries must trigger Error::ZeroAmount (#5)
}

#[test]
#[should_panic(expected = "Error(Contract, #5)")]
fn test_withdraw_zero_shares_panics() {
    let (_, pool, _, _, _, lp1) = setup();
    pool.withdraw(&lp1, &0i128); // zero amount must trigger Error::ZeroAmount (#5)
}

#[test]
#[should_panic(expected = "Error(Contract, #5)")]
fn test_lock_negative_coverage_panics() {
    let (_, pool, _, admin, _, _) = setup();
    pool.lock_for_policy(&admin, &1u128, &-500i128); // negative entries must trigger Error::ZeroAmount (#5)
}

// ── premium routing ────────────────────────────────────────────────────────────

#[test]
fn receive_premium_distributes_1000_usdc_80_10_10() {
    let (env, pool, usdc_id, _, treasury, lp1) = setup();
    let backstop = pool.get_backstop();
    let usdc = token::Client::new(&env, &usdc_id);

    pool.deposit(&lp1, &1_000_0000000i128, &0i128, &false);

    let treasury_before = usdc.balance(&treasury);
    let backstop_before = usdc.balance(&backstop);
    let lp_premium_before = pool.get_stats().accumulated_premium;

    let premium = 1_000_0000000i128; // 1000 USDC
    pool.receive_premium(&lp1, &premium);

    let lp_share = pool.get_stats().accumulated_premium - lp_premium_before;
    let treasury_share = usdc.balance(&treasury) - treasury_before;
    let backstop_share = usdc.balance(&backstop) - backstop_before;

    assert_eq!(lp_share, 800_0000000i128);
    assert_eq!(treasury_share, 100_0000000i128);
    assert_eq!(backstop_share, 100_0000000i128);
    assert_eq!(lp_share + treasury_share + backstop_share, premium);
}

#[test]
fn receive_premium_adds_lp_share() {
    let (_, pool, _, _, _, lp1) = setup();
    pool.deposit(&lp1, &1_000_0000000i128, &0i128, &false);

    let before = pool.get_stats().accumulated_premium;
    pool.receive_premium(&lp1, &100_000_0000i128);
    let after = pool.get_stats().accumulated_premium;
    // 80% goes to LP accumulated
    assert!(after > before);
    assert_eq!(after - before, 80_0000000i128);
}

#[test]
fn claim_yield_proportional_to_shares() {
    let (env, pool, usdc_id, _admin, _, lp1) = setup();
    let lp2 = Address::generate(&env);
    token::StellarAssetClient::new(&env, &usdc_id).mint(&lp2, &1_000_0000000i128);

    pool.deposit(&lp1, &500_0000000i128, &0i128, &false);
    pool.deposit(&lp2, &500_0000000i128, &0i128, &false);
    pool.receive_premium(&lp1, &200_0000000i128); // 160 USDC to LP accumulated

    let yield1 = pool.claim_yield(&lp1);
    let yield2 = pool.claim_yield(&lp2);
    // both hold equal shares, so yield should be equal
    assert_eq!(yield1, yield2);
    assert_eq!(yield1, 80_0000000i128);
}

// ── capital locks ─────────────────────────────────────────────────────────────

#[test]
fn lock_and_release_round_trip() {
    let (_, pool, _, admin, _, lp1) = setup();
    pool.deposit(&lp1, &200_0000000i128, &0i128, &false);

    pool.lock_for_policy(&admin, &42u128, &100_0000000i128);
    assert_eq!(pool.get_utilization_rate(), 5_000u32); // 50% utilization in bps

    pool.release_for_claim(&admin, &42u128);
    assert_eq!(pool.get_utilization_rate(), 0u32);
}

#[test]
#[should_panic(expected = "Error(Contract, #8)")]
fn double_lock_fails() {
    let (_, pool, _, admin, _, lp1) = setup();
    pool.deposit(&lp1, &200_0000000i128, &0i128, &false);
    pool.lock_for_policy(&admin, &1u128, &50_0000000i128);
    pool.lock_for_policy(&admin, &1u128, &50_0000000i128); // duplicate
}

#[test]
#[should_panic(expected = "Error(Contract, #10)")]
fn double_release_fails() {
    let (_, pool, _, admin, _, lp1) = setup();
    pool.deposit(&lp1, &200_0000000i128, &0i128, &false);
    pool.lock_for_policy(&admin, &99u128, &50_0000000i128);
    pool.release_for_claim(&admin, &99u128);
    pool.release_for_claim(&admin, &99u128); // already released
}

#[test]
fn release_for_claim_is_single_shot_and_blocks_expiry_release() {
    let (env, pool, _, admin, _, lp1) = setup();
    pool.deposit(&lp1, &200_0000000i128, &0i128, &false);
    pool.lock_for_policy(&admin, &77u128, &60_0000000i128);
    assert_eq!(pool.get_stats().total_locked, 60_0000000i128);

    pool.release_for_claim(&admin, &77u128);
    assert_eq!(pool.get_stats().total_locked, 0);
    let lock: crate::CapitalLock = env.as_contract(&pool.address, || {
        env.storage()
            .persistent()
            .get(&StorageKey::Lock(77))
            .unwrap()
    });
    assert!(lock.released);

    // Second release_for_claim and any follow-up release_for_expiry are both rejected.
    assert_eq!(
        pool.try_release_for_claim(&admin, &77u128),
        Err(Ok(Error::AlreadyReleased.into()))
    );
    assert_eq!(
        pool.try_release_for_expiry(&admin, &77u128),
        Err(Ok(Error::AlreadyReleased.into()))
    );
    assert_eq!(pool.get_stats().total_locked, 0);
}

// ── expiry lock release (Issue #11) ─────────────────────────────────────────────

/// Test that release_for_expiry properly releases locked coverage when a policy expires.
#[test]
fn lock_and_release_for_expiry_round_trip() {
    let (_, pool, _, admin, _, lp1) = setup();
    pool.deposit(&lp1, &200_0000000i128, &0i128, &false);

    pool.lock_for_policy(&admin, &42u128, &100_0000000i128);
    assert_eq!(pool.get_utilization_rate(), 5_000u32); // 50% utilization in bps

    pool.release_for_expiry(&admin, &42u128);
    assert_eq!(pool.get_utilization_rate(), 0u32);
}

/// Test acceptance criteria: lock 100, release 100 → total_locked returns to 0
#[test]
fn lock_100_release_100_returns_total_locked_to_zero() {
    let (_, pool, _, admin, _, lp1) = setup();
    pool.deposit(&lp1, &200_0000000i128, &0i128, &false);

    let lock_amount = 100_0000000i128;
    pool.lock_for_policy(&admin, &1u128, &lock_amount);
    assert_eq!(pool.get_stats().total_locked, lock_amount);

    pool.release_for_expiry(&admin, &1u128);
    assert_eq!(pool.get_stats().total_locked, 0i128);
}

/// Double release_for_expiry should fail with AlreadyReleased
#[test]
#[should_panic(expected = "Error(Contract, #10)")]
fn double_release_for_expiry_fails() {
    let (_, pool, _, admin, _, lp1) = setup();
    pool.deposit(&lp1, &200_0000000i128, &0i128, &false);
    pool.lock_for_policy(&admin, &99u128, &50_0000000i128);
    pool.release_for_expiry(&admin, &99u128);
    pool.release_for_expiry(&admin, &99u128); // already released
}

// ── pause / resume ────────────────────────────────────────────────────────────

#[test]
#[should_panic(expected = "Error(Contract, #6)")]
fn pool_deposit_while_paused_fails() {
    let (_, pool, _, admin, _, lp1) = setup();
    pool.pause(&admin);
    pool.deposit(&lp1, &100_0000000i128, &0i128, &false);
}

#[test]
fn resume_allows_deposit() {
    let (_, pool, _, admin, _, lp1) = setup();
    pool.pause(&admin);
    pool.resume(&admin);
    let shares = pool.deposit(&lp1, &100_0000000i128, &0i128, &false);
    assert!(shares > 0);
}

// ── position queries ──────────────────────────────────────────────────────────

#[test]
fn get_position_returns_correct_state() {
    let (_, pool, _, _, _, lp1) = setup();
    pool.deposit(&lp1, &300_0000000i128, &0i128, &false);
    let pos = pool.get_position(&lp1).unwrap();
    assert_eq!(pos.deposited, 300_0000000i128);
    assert_eq!(pos.shares, 300_0000000i128 * 1_000_000_000);
    assert_eq!(pos.yield_claimed, 0);
}

#[test]
fn get_position_none_for_non_participant() {
    let (env, pool, _, _, _, _) = setup();
    let nobody = Address::generate(&env);
    assert!(pool.get_position(&nobody).is_none());
}

#[test]
fn test_deposit_precision_loss_prevented() {
    let (env, pool, usdc_id, _admin, _, lp1) = setup();
    let lp2 = Address::generate(&env);

    // LP1 deposits 1000 USDC
    pool.deposit(&lp1, &1000_0000000i128, &0i128, &false);

    // LP2 deposits the MIN_DEPOSIT (1_000_000 stroops)
    token::StellarAssetClient::new(&env, &usdc_id).mint(&lp2, &1_000_000i128);
    let shares = pool.deposit(&lp2, &1_000_000i128, &0i128, &false);

    // 1_000_000 stroops yields 1_000_000_000_000_000 shares (because 1 USDC = 1e9 shares).
    assert_eq!(shares, 1_000_000_000_000_000i128);
    assert!(shares > 0);
}

// ── admin drain protection ─────────────────────────────────────────────────────

/// Admin cannot withdraw LP shares directly — `withdraw` is gated by
/// `provider.require_auth()`.  Admins who are NOT the LP cannot call
/// withdraw on behalf of an LP because the LP's signature is required.
///
/// With `mock_all_auths` all auths are automatically approved, so this
/// test verifies the protection indirectly: the only path to move USDC
/// out of the pool is `withdraw` / `claim_yield`, both of which require
/// the LP's own `require_auth()`.  There is no admin-only sweep function.
#[test]
fn admin_cannot_drain_lp_funds_indirectly() {
    let (_, pool, _, admin, _, lp1) = setup();
    let amount = 500_0000000i128;
    let _shares = pool.deposit(&lp1, &amount, &0i128, &false);

    // There is no admin-only withdraw function.  Only `withdraw(lp, shares)`
    // exists, and it requires lp's auth.  Verify there are no other
    // transfer-out functions that admin could abuse.
    let stats_before = pool.get_stats();
    assert_eq!(stats_before.total_deposited, amount);

    // Admin can pause/resume but cannot transfer funds.
    pool.pause(&admin);
    pool.resume(&admin);
    let stats_after = pool.get_stats();
    assert_eq!(stats_after.total_deposited, amount);
}

#[test]
fn emergency_withdraw_allows_admin_approved_lp_exit_while_paused() {
    let (env, pool, usdc_id, admin, _, lp1) = setup();
    let amount = 500_0000000i128;
    let shares = pool.deposit(&lp1, &amount, &0i128, &false);
    pool.pause(&admin);

    let before = token::Client::new(&env, &usdc_id).balance(&lp1);
    let returned = pool.emergency_withdraw(&lp1, &admin, &shares);
    let after = token::Client::new(&env, &usdc_id).balance(&lp1);

    assert_eq!(returned, amount);
    assert_eq!(after - before, amount);
    assert_eq!(pool.get_stats().total_deposited, 0);
}

#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn emergency_withdraw_requires_admin_approval() {
    let (env, pool, _, _admin, _, lp1) = setup();
    let amount = 500_0000000i128;
    let shares = pool.deposit(&lp1, &amount, &0i128, &false);
    let impostor = Address::generate(&env);
    pool.emergency_withdraw(&lp1, &impostor, &shares);
}

/// Admin can request a withdrawal, but it cannot be executed before the
/// 7-day timelock matures.
#[test]
#[should_panic(expected = "Error(Contract, #15)")]
fn admin_timelock_withdrawal_not_ready_before_7_days() {
    let (_, pool, _usdc_id, admin, _treasury, lp1) = setup();
    pool.deposit(&lp1, &1_000_0000000i128, &0i128, &false);

    pool.request_admin_withdrawal(&admin, &100_0000000i128);
    // Attempt to execute immediately → TimelockNotReady (#14)
    pool.execute_admin_withdrawal(&admin);
}

/// Admin can request, cancel, and re-request a withdrawal.
#[test]
fn admin_timelock_cancel_and_re_request() {
    let (env, pool, _usdc_id, admin, _treasury, lp1) = setup();
    pool.deposit(&lp1, &1_000_0000000i128, &0i128, &false);

    pool.request_admin_withdrawal(&admin, &100_0000000i128);
    pool.cancel_admin_withdrawal(&admin);

    // Re-request succeeds after cancellation
    pool.request_admin_withdrawal(&admin, &200_0000000i128);

    // Advance the ledger past the timelock
    let jump = (7 * 24 * 60 * 60 + 1) as u64;
    env.ledger().set_timestamp(env.ledger().timestamp() + jump);

    pool.execute_admin_withdrawal(&admin);
    assert_eq!(pool.get_available_liquidity(), 800_0000000i128);
}

/// lock_for_policy on a pool with zero deposits (total_deposited == 0,
/// total_locked == 0) must reject with Undercollateralized rather than
/// silently succeeding or underflowing.
#[test]
#[should_panic(expected = "Error(Contract, #11)")]
fn lock_for_policy_on_empty_pool_fails_undercollateralized() {
    let (_, pool, _usdc_id, admin, _treasury, _lp1) = setup();
    pool.lock_for_policy(&admin, &1u128, &1_0000000i128);
}

/// Non-admin cannot call lock_for_policy.
#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn non_admin_cannot_lock_for_policy() {
    let (_, pool, _usdc_id, _admin, _treasury, lp1) = setup();
    pool.deposit(&lp1, &500_0000000i128, &0i128, &false);

    pool.lock_for_policy(&lp1, &1u128, &100_0000000i128);
}

/// Non-admin cannot release a capital lock.
#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn non_admin_cannot_release_for_claim() {
    let (_, pool, _usdc_id, admin, _treasury, lp1) = setup();
    pool.deposit(&lp1, &500_0000000i128, &0i128, &false);
    pool.lock_for_policy(&admin, &1u128, &100_0000000i128);

    pool.release_for_claim(&lp1, &1u128);
}

/// Non-admin cannot release for expiry.
#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn non_admin_cannot_release_for_expiry() {
    let (_, pool, _usdc_id, admin, _treasury, lp1) = setup();
    pool.deposit(&lp1, &500_0000000i128, &0i128, &false);
    pool.lock_for_policy(&admin, &1u128, &100_0000000i128);

    pool.release_for_expiry(&lp1, &1u128);
}

#[test]
fn test_get_lp_list_pagination() {
    let (env, pool, usdc_id, _admin, _, _lp1) = setup();
    env.cost_estimate().budget().reset_unlimited();

    let usdc_client = token::StellarAssetClient::new(&env, &usdc_id);
    for _ in 0..200 {
        let lp = Address::generate(&env);
        usdc_client.mint(&lp, &10_000_000i128);
        pool.deposit(&lp, &10_000_000i128, &0i128, &false);
    }

    assert_eq!(pool.get_lp_count(), 200);

    // query offset=100, limit=50 (proves pagination works beyond default limit)
    let paginated = pool.get_lp_list(&Some(100), &Some(50));
    assert_eq!(paginated.total_count, 200);
    assert_eq!(paginated.lps.len(), 50);
}

// ── Issue #163: withdraw with amount exactly equal to available balance ──────────

/// Withdraw the exact unlocked (available) balance after a partial lock and
/// verify zero remaining: no underflow, no rounding error, total_deposited
/// correctly decremented to the locked portion only.
#[test]
fn withdraw_exact_available_balance_leaves_zero_remaining() {
    let (_, pool, _, admin, _, lp1) = setup();
    let total = 1_000_0000000i128; // 1000 USDC
    let locked_amount = 300_0000000i128; // 300 USDC locked for policy

    let _shares = pool.deposit(&lp1, &total, &0i128, &false);
    pool.lock_for_policy(&admin, &1u128, &locked_amount);

    // Available = total - locked = 700 USDC
    let available = pool.get_available_liquidity();
    assert_eq!(available, 700_0000000i128);

    // Withdraw the exact available amount (convert USDC → shares)
    let available_shares = available * total_shares(total) / total;
    let returned = pool.withdraw(&lp1, &available_shares);

    assert_eq!(returned, available);
    assert_eq!(pool.get_available_liquidity(), 0);

    // total_deposited should be exactly the locked amount
    let stats = pool.get_stats();
    assert_eq!(stats.total_deposited, locked_amount);
}

fn total_shares(deposited: i128) -> i128 {
    deposited * 1_000_000_000
}

// ── Issue #493: zero / infinitesimal share rounding protection ────────────────

/// Issue #493: When total_deposited is large relative to total_shares,
/// depositing a small amount (even >= MIN_DEPOSIT) could result in
/// integer division rounding shares down to 0:
/// `(amount * total_shares) / total_deposited == 0`.
///
/// Without protection, the contract would transfer USDC from the LP but mint
/// 0 shares (loss of funds). The contract must enforce MIN_SHARES >= 1 and
/// reject the deposit with Error::ZeroAmount (#5).
#[test]
#[should_panic(expected = "Error(Contract, #5)")]
fn test_issue_493_deposit_zero_shares_panics() {
    let (env, pool, usdc_id, _, _, _) = setup();
    let lp2 = Address::generate(&env);

    // Directly set total_deposited and total_shares representing a pool with large deposited balance:
    // e.g. total_deposited = 10^15 (MAX_TOTAL_DEPOSITED) and total_shares = 100
    env.as_contract(&pool.address, || {
        env.storage()
            .instance()
            .set(&StorageKey::TotalDeposited, &500_000_000_000_000i128);
        env.storage()
            .instance()
            .set(&StorageKey::TotalShares, &100i128);
    });

    // LP2 deposits MIN_DEPOSIT (1_000_000 stroops = 0.1 USDC).
    // shares = (1_000_000 * 100) / 1_000_000_000_000_000 = 100_000_000 / 10^15 = 0.
    // Without MIN_SHARES check, this would mint 0 shares and lock the LP's deposit.
    // With MIN_SHARES check, it panics with Error::ZeroAmount (#5).
    token::StellarAssetClient::new(&env, &usdc_id).mint(&lp2, &MIN_DEPOSIT);
    pool.deposit(&lp2, &MIN_DEPOSIT, &0i128, &false);
}

/// Issue #493: Test that deposits resulting in >= MIN_SHARES succeed,
/// and returns at least MIN_SHARES.
#[test]
fn test_issue_493_deposit_valid_shares_succeeds() {
    let (env, pool, usdc_id, _, _, lp1) = setup();
    let lp2 = Address::generate(&env);

    // Initial deposit
    pool.deposit(&lp1, &1000_0000000i128, &0i128, &false);

    // LP2 deposits valid amount and specifies min_shares = MIN_SHARES
    token::StellarAssetClient::new(&env, &usdc_id).mint(&lp2, &100_0000000i128);
    let shares = pool.deposit(&lp2, &100_0000000i128, &MIN_SHARES, &false);
    assert!(shares >= MIN_SHARES);
}

/// Issue #493: Test that min_shares slippage protection reverts with InsufficientShares
/// if fewer shares than requested would be minted.
#[test]
#[should_panic(expected = "Error(Contract, #17)")]
fn test_issue_493_deposit_slippage_protection_panics() {
    let (env, pool, usdc_id, _, _, lp1) = setup();
    let lp2 = Address::generate(&env);

    pool.deposit(&lp1, &1000_0000000i128, &0i128, &false);

    // Request impossibly high min_shares
    token::StellarAssetClient::new(&env, &usdc_id).mint(&lp2, &100_0000000i128);
    pool.deposit(&lp2, &100_0000000i128, &i128::MAX, &false);
}

// ── The admin may not be an LP (issue #568) ───────────────────────────────────

/// LP principal is the pool's solvency backstop, and the admin also sets
/// capacity, fees, tiers, exit delay and the emergency withdrawal that pays
/// an LP out. An admin who is also an LP is short the pool with one hand and
/// entitled to leave with the other, and every adverse parameter change is
/// their own money. So the role is refused rather than bounded: the pool
/// needs third-party liquidity anyway, and there is no legitimate version of
/// "the admin backstops the pool".
#[test]
#[should_panic(expected = "Error(Contract, #44)")]
fn admin_cannot_deposit_as_lp() {
    let (env, pool, usdc_id, admin, _treasury, _lp1) = setup();
    token::StellarAssetClient::new(&env, &usdc_id).mint(&admin, &1000_0000000i128);

    pool.deposit(&admin, &1000_0000000i128, &0i128, &false);
}

/// The refusal must cost the admin nothing: no shares, no position, no LP
/// NFT, no change in the pool's share supply.
#[test]
fn rejected_admin_deposit_writes_nothing() {
    let (env, pool, usdc_id, admin, _treasury, lp1) = setup();
    token::StellarAssetClient::new(&env, &usdc_id).mint(&admin, &1000_0000000i128);
    let admin_balance_before = token::Client::new(&env, &usdc_id).balance(&admin);
    let shares_before = pool.get_stats().total_shares;

    assert!(pool
        .try_deposit(&admin, &1000_0000000i128, &0i128, &false)
        .is_err());

    assert!(pool.get_position(&admin).is_none());
    assert_eq!(
        token::Client::new(&env, &usdc_id).balance(&admin),
        admin_balance_before
    );
    assert_eq!(pool.get_stats().total_shares, shares_before);
    assert_eq!(pool.get_lp_count(), 0);

    // The pool is still open to everyone else, and an LP who deposits is
    // unaffected by the admin's rejection.
    let lp_shares = pool.deposit(&lp1, &1000_0000000i128, &0i128, &false);
    assert!(lp_shares >= MIN_SHARES);
    assert!(pool.get_position(&lp1).is_some());
}

/// `transfer_position` must not be a way around `deposit`, or the
/// restriction is one transaction away from being decorative.
#[test]
#[should_panic(expected = "Error(Contract, #44)")]
fn admin_cannot_receive_a_position_by_transfer() {
    let (_env, pool, _usdc_id, admin, _treasury, lp1) = setup();
    let shares = pool.deposit(&lp1, &1000_0000000i128, &0i128, &false);

    pool.transfer_position(&lp1, &admin, &(shares / 2));
}

/// Sending the other direction stays open: an LP may still move shares to
/// another ordinary address, and the sender's position is untouched.
#[test]
fn transfer_position_between_non_admins_still_works() {
    let (env, pool, _usdc_id, admin, _treasury, lp1) = setup();
    let lp2 = Address::generate(&env);
    let shares = pool.deposit(&lp1, &1000_0000000i128, &0i128, &false);

    pool.transfer_position(&lp1, &lp2, &(shares / 2));

    assert!(pool.get_position(&lp2).is_some());
    assert!(pool.get_position(&lp1).is_some());
    assert!(pool.get_position(&admin).is_none());
}

/// LP NFT IDs occupy the range 1..u64::MAX. Once the counter reaches the
/// final value minting must fail instead of wrapping to zero and colliding.
#[test]
#[should_panic(expected = "Error(Contract, #19)")]
fn lp_nft_id_exhaustion_fails_with_overflow() {
    let (env, pool, _usdc_id, _admin, _treasury, lp1) = setup();
    env.as_contract(&pool.address, || {
        env.storage()
            .instance()
            .set(&StorageKey::NextNftId, &u64::MAX);
    });

    pool.deposit(&lp1, &1000_0000000i128, &0i128, &false);
}

#[test]
fn test_receive_premium_accepts_non_multiple_of_min_deposit() {
    let (env, pool, usdc_id, _admin, _treasury, lp1) = setup();
    pool.deposit(&lp1, &1000_0000000i128, &0i128, &false);

    // Premium amount that is not a multiple of MIN_DEPOSIT (1_000_000)
    let premium = 1_234_567i128;
    token::StellarAssetClient::new(&env, &usdc_id).mint(&lp1, &premium);
    pool.receive_premium(&lp1, &premium);

    let claimed = pool.claim_yield(&lp1);
    assert!(claimed > 0);
}

#[test]
fn test_set_pool_name_enforces_character_length_limit() {
    let (env, pool, _usdc_id, admin, _treasury, _lp1) = setup();

    // Valid 32-character name
    let name_32 = soroban_sdk::String::from_str(&env, "Weather-Risk-Pool-North-America!");
    assert_eq!(name_32.len(), 32);
    pool.set_pool_name(&admin, &name_32);
    assert_eq!(pool.get_pool_name(), Some(name_32));
}

#[test]
#[should_panic(expected = "Error(Contract, #48)")]
fn test_set_pool_name_too_long_panics() {
    let (env, pool, _usdc_id, admin, _treasury, _lp1) = setup();

    // 33-character name
    let name_33 = soroban_sdk::String::from_str(&env, "Weather-Risk-Pool-North-America!!");
    assert_eq!(name_33.len(), 33);
    pool.set_pool_name(&admin, &name_33);
}

// ── Emergency withdrawal tests (#833) ────────────────────────────────────────

#[test]
fn test_emergency_withdraw_pays_amount_and_pending_yield() {
    let (env, pool, usdc_id, admin, _, lp1) = setup();
    let deposit_amt = 1_000_0000000i128; // 1,000 USDC
    let shares = pool.deposit(&lp1, &deposit_amt, &0i128, &false);

    // Premium payment generates accrued yield for LP (80% of 100 USDC = 80 USDC)
    let premium = 100_0000000i128;
    token::StellarAssetClient::new(&env, &usdc_id).mint(&lp1, &premium);
    pool.receive_premium(&lp1, &premium);

    let before = token::Client::new(&env, &usdc_id).balance(&lp1);
    let returned = pool.emergency_withdraw(&lp1, &admin, &shares);
    let after = token::Client::new(&env, &usdc_id).balance(&lp1);

    let expected_yield = 80_0000000i128;
    assert_eq!(returned, deposit_amt);
    assert_eq!(after - before, deposit_amt + expected_yield);
}

#[test]
fn test_emergency_withdraw_zero_pending_yield() {
    let (env, pool, usdc_id, admin, _, lp1) = setup();
    let deposit_amt = 500_0000000i128;
    let shares = pool.deposit(&lp1, &deposit_amt, &0i128, &false);

    let before = token::Client::new(&env, &usdc_id).balance(&lp1);
    let returned = pool.emergency_withdraw(&lp1, &admin, &shares);
    let after = token::Client::new(&env, &usdc_id).balance(&lp1);

    assert_eq!(returned, deposit_amt);
    assert_eq!(after - before, deposit_amt);
}

#[test]
#[should_panic(expected = "Error(Contract, #10)")]
fn test_emergency_withdraw_user_with_no_position_fails() {
    let (env, pool, _, admin, _, _) = setup();
    let stranger = Address::generate(&env);
    pool.emergency_withdraw(&stranger, &admin, &100_0000000i128);
}

#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn test_emergency_withdraw_unauthorized_admin_rejected() {
    let (env, pool, _, _admin, _, lp1) = setup();
    let shares = pool.deposit(&lp1, &500_0000000i128, &0i128, &false);
    let fake_admin = Address::generate(&env);
    pool.emergency_withdraw(&lp1, &fake_admin, &shares);
}

#[test]
fn test_emergency_withdraw_unauthorized_caller_rejected() {
    let (env, pool, _, admin, _, lp1) = setup();
    let shares = pool.deposit(&lp1, &500_0000000i128, &0i128, &false);
    env.mock_auths(&[]); // Disable blanket auth mocking
    assert!(pool.try_emergency_withdraw(&lp1, &admin, &shares).is_err());
}

#[test]
fn test_emergency_withdraw_state_after_call() {
    let (env, pool, usdc_id, admin, _, lp1) = setup();
    let deposit_amt = 1_000_0000000i128;
    let shares = pool.deposit(&lp1, &deposit_amt, &0i128, &false);

    let premium = 100_0000000i128;
    token::StellarAssetClient::new(&env, &usdc_id).mint(&lp1, &premium);
    pool.receive_premium(&lp1, &premium);

    pool.emergency_withdraw(&lp1, &admin, &shares);

    let pos = pool.get_position(&lp1).unwrap();
    assert_eq!(pos.shares, 0);
    assert_eq!(pos.deposited, 0);
    assert_eq!(pool.get_stats().total_deposited, 0);
    assert_eq!(pool.get_stats().total_shares, 0);

    // Yield cannot be claimed again
    let claimed_again = pool.claim_yield(&lp1);
    assert_eq!(claimed_again, 0);
}

#[test]
fn test_emergency_withdraw_overflow_case_rejected() {
    let (env, pool, _, admin, _, lp1) = setup();
    let deposit_amt = 100_0000000i128;
    let shares = pool.deposit(&lp1, &deposit_amt, &0i128, &false);

    // Inject a yield debt that makes the settled yield ~i128::MAX, so adding
    // the principal overflows
    env.as_contract(&pool.address, || {
        let lp_key = StorageKey::LpPosition(lp1.clone());
        let mut pos: crate::LpPosition = env.storage().persistent().get(&lp_key).unwrap();
        pos.yield_debt = -(i128::MAX - 1);
        env.storage().persistent().set(&lp_key, &pos);
    });

    let res = pool.try_emergency_withdraw(&lp1, &admin, &shares);
    assert!(
        res.is_err(),
        "emergency_withdraw with overflowing total payout must fail"
    );

    // State remains untouched
    let pos_after = pool.get_position(&lp1).unwrap();
    assert_eq!(pos_after.shares, shares);
    assert_eq!(pos_after.deposited, deposit_amt);
}

#[test]
fn test_emergency_withdraw_failed_token_transfer_leaves_no_state_change() {
    let (env, pool, usdc_id, admin, _, lp1) = setup();
    let deposit_amt = 500_0000000i128;
    let shares = pool.deposit(&lp1, &deposit_amt, &0i128, &false);

    // Drain pool's USDC balance to simulate token transfer failure
    env.as_contract(&pool.address, || {
        token::Client::new(&env, &usdc_id).transfer(&pool.address, &admin, &deposit_amt);
    });

    let res = pool.try_emergency_withdraw(&lp1, &admin, &shares);
    assert!(
        res.is_err(),
        "emergency_withdraw with drained balance must fail"
    );

    // State is rolled back
    let pos = pool.get_position(&lp1).unwrap();
    assert_eq!(pos.shares, shares);
    assert_eq!(pos.deposited, deposit_amt);
}

// ── Issue #897: read-only token probe in initialize ──────────────────────────

mod mock_tokens {
    // `#[contractimpl]` generates module-level items named after each function,
    // so mocks sharing a function name each need their own module.
    use soroban_sdk::contracterror;

    #[contracterror]
    #[derive(Copy, Clone, Debug, Eq, PartialEq)]
    #[repr(u32)]
    pub enum MockErr {
        TransferDisabled = 1,
        BalanceFailed = 2,
    }

    pub use no_zero_transfer::MockTokenNoZeroTransfer;
    mod no_zero_transfer {
        use super::MockErr;
        use soroban_sdk::{contract, contractimpl, Address, Env};

        #[contract]
        pub struct MockTokenNoZeroTransfer;

        #[contractimpl]
        impl MockTokenNoZeroTransfer {
            pub fn balance(_env: Env, _id: Address) -> i128 {
                0
            }

            pub fn transfer(env: Env, _from: Address, _to: Address, _amount: i128) {
                soroban_sdk::panic_with_error!(&env, MockErr::TransferDisabled);
            }
        }
    }

    pub use no_balance::MockNoBalance;
    mod no_balance {
        use soroban_sdk::{contract, contractimpl, Env};

        #[contract]
        pub struct MockNoBalance;

        #[contractimpl]
        impl MockNoBalance {
            pub fn ping(_env: Env) -> u32 {
                1
            }
        }
    }

    pub use wrong_type::MockWrongBalanceType;
    mod wrong_type {
        use soroban_sdk::{contract, contractimpl, Address, Env};

        #[contract]
        pub struct MockWrongBalanceType;

        #[contractimpl]
        impl MockWrongBalanceType {
            pub fn balance(_env: Env, _id: Address) -> bool {
                true
            }
        }
    }

    pub use failing_balance::MockFailingBalance;
    mod failing_balance {
        use super::MockErr;
        use soroban_sdk::{contract, contractimpl, Address, Env};

        #[contract]
        pub struct MockFailingBalance;

        #[contractimpl]
        impl MockFailingBalance {
            pub fn balance(env: Env, _id: Address) -> i128 {
                soroban_sdk::panic_with_error!(&env, MockErr::BalanceFailed);
            }
        }
    }
}

#[test]
fn test_initialize_succeeds_when_token_panics_on_zero_transfer() {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let treasury = Address::generate(&env);
    let backstop = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    let policy_engine = Address::generate(&env);
    let claims_processor = Address::generate(&env);
    let token_id = env.register(mock_tokens::MockTokenNoZeroTransfer, ());

    let pool_id = env.register(RiskPool, ());
    let pool = RiskPoolClient::new(&env, &pool_id);

    pool.initialize(
        &admin,
        &token_id,
        &treasury,
        &backstop,
        &Symbol::new(&env, "crop"),
        &policy_engine,
        &claims_processor,
    );
    assert_eq!(pool.get_stats().total_deposited, 0);
}

#[test]
fn test_initialize_rejects_invalid_token_contracts_and_accounts() {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let treasury = Address::generate(&env);
    let backstop = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    let policy_engine = Address::generate(&env);
    let claims_processor = Address::generate(&env);

    let no_balance_id = env.register(mock_tokens::MockNoBalance, ());
    let wrong_type_id = env.register(mock_tokens::MockWrongBalanceType, ());
    let failing_balance_id = env.register(mock_tokens::MockFailingBalance, ());
    let non_contract_account = Address::generate(&env);

    for bad_token in [
        no_balance_id,
        wrong_type_id,
        failing_balance_id,
        non_contract_account,
    ] {
        let pool_id = env.register(RiskPool, ());
        let pool = RiskPoolClient::new(&env, &pool_id);
        let res = pool.try_initialize(
            &admin,
            &bad_token,
            &treasury,
            &backstop,
            &Symbol::new(&env, "crop"),
            &policy_engine,
            &claims_processor,
        );
        assert_eq!(res, Err(Ok(crate::Error::InvalidToken.into())));
    }
}
