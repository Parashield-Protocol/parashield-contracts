#![cfg(test)]

//! #968: reinsurance / claims accounting invariant on `total_locked`.
//!
//! The pool's `TotalLocked` is the sum of every unreleased `CapitalLock`.
//! Observable through `get_available_liquidity() = total_deposited - total_locked`,
//! the tests below check, after every step of a lock / release sequence:
//!
//! - `available == deposited - sum(unreleased locks)`;
//! - `available` never exceeds `deposited`;
//! - releasing a lock twice is rejected and does not change `available`.

use parashield_risk_pool::{Error, RiskPool, RiskPoolClient};
use soroban_sdk::{testutils::Address as _, token, Address, Env, Symbol};

/// Smallest deposit the pool accepts; every deposit must be a multiple of this.
const UNIT: i128 = 100_000;

struct Fixture {
    env: Env,
    pool: RiskPoolClient<'static>,
    usdc: Address,
    claims_processor: Address,
}

fn setup() -> Fixture {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let treasury = Address::generate(&env);
    let policy_engine = Address::generate(&env);
    let claims_processor = Address::generate(&env);

    let usdc = env.register_stellar_asset_contract_v2(admin.clone()).address();
    let backstop = env.register_stellar_asset_contract_v2(admin.clone()).address();
    let pool_id = env.register(RiskPool, ());
    let pool = RiskPoolClient::new(&env, &pool_id);

    pool.initialize(
        &admin,
        &usdc,
        &treasury,
        &backstop,
        &Symbol::new(&env, "crop"),
        &policy_engine,
        &claims_processor,
    );

    Fixture { env, pool, usdc, claims_processor }
}

fn deposit(f: &Fixture, amount: i128) {
    let provider = Address::generate(&f.env);
    token::StellarAssetClient::new(&f.env, &f.usdc).mint(&provider, &amount);
    f.pool.deposit(&provider, &amount, &0i128, &false);
}

#[test]
fn available_liquidity_tracks_unreleased_locks_through_a_full_sequence() {
    let f = setup();
    let deposited = UNIT * 100;
    deposit(&f, deposited);

    // (policy_id, amount) pairs; lock amounts are arbitrary, not unit multiples.
    let locks: [(u128, i128); 4] = [(1, 300_000), (2, 1_250_000), (3, 50_000), (4, 700_000)];
    let mut unreleased: i128 = 0;

    for (policy_id, amount) in locks {
        f.pool.lock_for_policy(&f.claims_processor, &policy_id, &amount);
        unreleased += amount;
        assert_eq!(f.pool.get_available_liquidity(), deposited - unreleased);
    }

    // Release policy 2 as a paid claim, policy 3 by expiry.
    f.pool.release_for_claim(&f.claims_processor, &2);
    unreleased -= 1_250_000;
    assert_eq!(f.pool.get_available_liquidity(), deposited - unreleased);

    f.pool.release_for_expiry(&f.claims_processor, &3);
    unreleased -= 50_000;
    assert_eq!(f.pool.get_available_liquidity(), deposited - unreleased);

    // Remaining unreleased locks are 1 and 4.
    assert_eq!(unreleased, 300_000 + 700_000);
    assert!(f.pool.get_available_liquidity() <= deposited);
}

#[test]
fn double_release_is_rejected_and_leaves_accounting_unchanged() {
    let f = setup();
    let deposited = UNIT * 5;
    deposit(&f, deposited);

    f.pool.lock_for_policy(&f.claims_processor, &7, &400_000);
    f.pool.release_for_claim(&f.claims_processor, &7);
    let after_first = f.pool.get_available_liquidity();
    assert_eq!(after_first, deposited);

    let second = f.pool.try_release_for_claim(&f.claims_processor, &7);
    assert_eq!(second, Err(Ok(Error::AlreadyReleased.into())));
    assert_eq!(f.pool.get_available_liquidity(), after_first);
}

#[test]
fn lock_beyond_available_capital_is_rejected() {
    let f = setup();
    let deposited = UNIT * 2;
    deposit(&f, deposited);

    f.pool.lock_for_policy(&f.claims_processor, &1, &150_000);
    let over = f.pool.try_lock_for_policy(&f.claims_processor, &2, &(deposited));
    assert_eq!(over, Err(Ok(Error::Undercollateralized.into())));
    assert_eq!(f.pool.get_available_liquidity(), deposited - 150_000);
}
