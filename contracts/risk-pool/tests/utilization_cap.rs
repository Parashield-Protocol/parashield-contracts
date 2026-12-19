#![cfg(test)]

//! Issue #1019: utilization ceiling coverage for the risk pool.
//!
//! The pool refuses a new capital lock when the pool has no free liquidity or
//! when the lock would push utilization above `max_utilization_bps`.

use parashield_risk_pool::{Error, RiskPool, RiskPoolClient};
use soroban_sdk::{testutils::Address as _, token, Address, Env, Symbol};

fn setup() -> (Env, RiskPoolClient<'static>, Address, Address) {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let treasury = Address::generate(&env);
    let lp = Address::generate(&env);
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
    token::StellarAssetClient::new(&env, &usdc_id).mint(&lp, &10_000_0000000i128);

    pool.initialize(
        &admin,
        &usdc_id,
        &treasury,
        &backstop_id,
        &Symbol::new(&env, "crop"),
        &policy_engine,
        &claims_processor,
    );

    (env, pool, admin, lp)
}

#[test]
fn full_utilization_blocks_new_policy_lock() {
    let (_env, pool, admin, lp) = setup();
    // Allow 100% utilization explicitly so the pool can reach the ceiling.
    pool.set_capacity(&admin, &10_000_0000000i128, &10_000u32);

    let amount = 1_000_0000000i128;
    pool.deposit(&lp, &amount, &0i128, &false);
    pool.lock_for_policy(&admin, &1u128, &amount);
    assert_eq!(pool.get_utilization_rate(), 10_000u32);
    assert_eq!(pool.get_available_liquidity(), 0);

    // No free liquidity remains, so a second policy cannot lock any capital.
    let res = pool.try_lock_for_policy(&admin, &2u128, &100_0000000i128);
    assert_eq!(res, Err(Ok(Error::Undercollateralized.into())));

    // A new deposit adds liquidity back to the pool and the lock can succeed.
    pool.deposit(&lp, &500_0000000i128, &0i128, &false);
    pool.lock_for_policy(&admin, &2u128, &100_0000000i128);
    assert_eq!(pool.get_stats().total_locked, 1_100_0000000i128);
}

#[test]
fn utilization_cap_blocks_lock_at_boundary() {
    let (_env, pool, admin, lp) = setup();
    pool.set_capacity(&admin, &10_000_0000000i128, &5_000u32);

    pool.deposit(&lp, &1_000_0000000i128, &0i128, &false);
    pool.lock_for_policy(&admin, &1u128, &400_0000000i128);
    // Locking up to exactly 50% (5_000 bps) succeeds.
    pool.lock_for_policy(&admin, &2u128, &100_0000000i128);
    assert_eq!(pool.get_stats().total_locked, 500_0000000i128);

    // One stroop over the cap is rejected even though free liquidity exists.
    let res = pool.try_lock_for_policy(&admin, &3u128, &100_000i128);
    assert_eq!(res, Err(Ok(Error::UtilizationCapExceeded.into())));
    assert_eq!(pool.get_stats().total_locked, 500_0000000i128);
}
