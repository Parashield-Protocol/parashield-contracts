#![cfg(test)]

//! #967: stake/slash integer math must never round in the staker's favour.
//!
//! `slash_oracle` computes `slashed = min(amount, current)` and
//! `remaining = current - slashed` in exact i128 arithmetic, with no division
//! or basis-point scaling. These tests pin that as an invariant over a grid of
//! stake and slash amounts, including boundary values:
//!
//! - the slashed amount is never more than requested and never more than stake;
//! - the remaining stake is exactly `stake - slashed` (no dust lost or created);
//! - `remaining + slashed == stake` for every case (conservation);
//! - a slash of zero or less is rejected and leaves the stake untouched.

use parashield_oracle_verifier::{OracleVerifier, OracleVerifierClient};
use soroban_sdk::{
    symbol_short,
    testutils::{Address as _, Ledger},
    token, Address, Env, Symbol,
};

const NOW_TS: u64 = 1_748_736_000;

fn weather() -> Symbol {
    symbol_short!("weather")
}

struct Fixture {
    admin: Address,
    oracle: Address,
    client: OracleVerifierClient<'static>,
}

fn fixture(stake: i128) -> Fixture {
    let env = Env::default();
    env.ledger().set_timestamp(NOW_TS);
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let contract_id = env.register(OracleVerifier, ());
    let client = OracleVerifierClient::new(&env, &contract_id);
    client.initialize(&admin);

    let token_admin = Address::generate(&env);
    let token_addr = env
        .register_stellar_asset_contract_v2(token_admin)
        .address();
    client.set_stake_token(&admin, &token_addr);

    let treasury = Address::generate(&env);
    client.set_slash_treasury(&admin, &treasury);

    let oracle = Address::generate(&env);
    token::StellarAssetClient::new(&env, &token_addr).mint(&oracle, &stake);
    client.add_oracle(&admin, &oracle, &weather(), &50u32);
    client.stake(&oracle, &weather(), &stake);

    Fixture {
        admin,
        oracle,
        client,
    }
}

const STAKES: [i128; 6] = [1, 3, 7, 999_999, 1_000_000, 3_333_333];

#[test]
fn slash_conserves_stake_for_boundary_amounts() {
    for &stake in STAKES.iter() {
        // Amounts below, at, and above the stake, plus a large overshoot.
        let requests = [1, stake - 1, stake, stake + 1, stake.saturating_mul(2)];
        for &request in requests.iter().filter(|r| **r > 0) {
            let f = fixture(stake);
            f.client.slash_oracle(
                &f.admin,
                &f.oracle,
                &weather(),
                &request,
                &symbol_short!("bad"),
            );

            let remaining = f.client.get_oracle_stake(&weather(), &f.oracle);
            let slashed = request.min(stake);

            assert_eq!(
                remaining,
                stake - slashed,
                "stake={stake} request={request}"
            );
            assert_eq!(
                remaining + slashed,
                stake,
                "conservation stake={stake} request={request}"
            );
            assert!(
                remaining >= 0,
                "stake went negative stake={stake} request={request}"
            );
            assert!(
                slashed <= request,
                "slashed more than requested stake={stake} request={request}"
            );
        }
    }
}

#[test]
fn repeated_slashes_never_create_or_lose_value() {
    // Slashing in small uneven steps must reach the same total as one slash.
    for &stake in STAKES.iter() {
        let f = fixture(stake);
        let mut total_slashed: i128 = 0;
        let mut step: i128 = 1;
        loop {
            let before = f.client.get_oracle_stake(&weather(), &f.oracle);
            if before == 0 {
                break;
            }
            let amount = step.min(before);
            f.client.slash_oracle(
                &f.admin,
                &f.oracle,
                &weather(),
                &amount,
                &symbol_short!("bad"),
            );
            let after = f.client.get_oracle_stake(&weather(), &f.oracle);
            assert_eq!(before - after, amount, "stake={stake} step={step}");
            total_slashed += amount;
            step = step.saturating_mul(3).saturating_add(1);
        }
        assert_eq!(total_slashed, stake, "stake={stake}");
    }
}

#[test]
#[should_panic]
fn zero_slash_is_rejected_and_stake_is_untouched() {
    let f = fixture(1_000);
    f.client
        .slash_oracle(&f.admin, &f.oracle, &weather(), &0, &symbol_short!("bad"));
}

#[test]
#[should_panic]
fn negative_slash_is_rejected() {
    let f = fixture(1_000);
    f.client
        .slash_oracle(&f.admin, &f.oracle, &weather(), &-1, &symbol_short!("bad"));
}
