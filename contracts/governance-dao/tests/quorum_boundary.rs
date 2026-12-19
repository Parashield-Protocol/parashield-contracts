#![cfg(test)]

//! Issue #1018: a proposal with votes equal to the quorum threshold passes.
//!
//! Quorum is computed as `total_supply * quorum_bps / 10_000` and the check
//! is `total_votes < quorum_needed`, so hitting the threshold exactly must
//! settle as Passed while one stroop below it must settle as Failed.

use parashield_governance_dao::{
    DaoConfig, GovernanceDao, GovernanceDaoClient, ProposalStatus, VoteChoice,
};
use soroban_sdk::{
    testutils::{Address as _, Ledger},
    token, Address, Bytes, Env, Symbol, Val, Vec,
};

const VOTING_PERIOD: u64 = 7 * 24 * 3600;
const TOTAL_SUPPLY: i128 = 1_000_0000000;
const QUORUM_BPS: u32 = 1_000; // 10%
const QUORUM_EXACT: i128 = 100_0000000;

#[soroban_sdk::contract]
pub struct MockTarget;

#[soroban_sdk::contractimpl]
impl MockTarget {
    pub fn update(_env: Env) {}
    pub fn partial(_env: Env) -> u32 {
        5_000
    }
}

fn setup() -> (
    Env,
    GovernanceDaoClient<'static>,
    Address,
    Address,
    Address,
    Address,
    Address,
) {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let proposer = Address::generate(&env);
    let exact_voter = Address::generate(&env);
    let below_voter = Address::generate(&env);
    let target = env.register(MockTarget, ());

    let gov_token_id = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    let gov = token::StellarAssetClient::new(&env, &gov_token_id);
    gov.mint(&proposer, &500_0000000i128);
    gov.mint(&exact_voter, &QUORUM_EXACT);
    gov.mint(&below_voter, &(QUORUM_EXACT - 1));

    let dao_id = env.register(GovernanceDao, ());
    let dao = GovernanceDaoClient::new(&env, &dao_id);
    dao.initialize(
        &admin,
        &DaoConfig {
            gov_token: gov_token_id,
            total_supply: TOTAL_SUPPLY,
            proposal_threshold: 10_0000000i128,
            quorum_bps: QUORUM_BPS,
            majority_bps: 5_100u32,
            voting_period: VOTING_PERIOD,
            proposal_timelock: 0,
            discussion_period: 0,
            vote_weight_cap: 0,
        },
    );

    (env, dao, admin, proposer, exact_voter, below_voter, target)
}

fn finalize_after_window(env: &Env, dao: &GovernanceDaoClient<'static>, pid: u64) {
    env.ledger()
        .with_mut(|l| l.timestamp += VOTING_PERIOD + 24 * 3600 + 1);
    dao.finalize(&pid);
}

#[test]
fn quorum_met_exactly_settles_as_passed() {
    let (env, dao, _admin, proposer, exact_voter, _below_voter, target) = setup();
    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &proposer,
        &Bytes::from_slice(&env, b"Exact quorum proposal"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: exact quorum boundary."),
    );

    dao.vote(&exact_voter, &pid, &VoteChoice::For);
    assert_eq!(dao.get_proposal(&pid).votes_for, QUORUM_EXACT);

    finalize_after_window(&env, &dao, pid);
    assert_eq!(dao.get_proposal(&pid).status, ProposalStatus::Passed);
}

#[test]
fn one_stroop_below_quorum_settles_as_failed() {
    let (env, dao, _admin, proposer, _exact_voter, below_voter, target) = setup();
    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &proposer,
        &Bytes::from_slice(&env, b"Below quorum proposal"),
        &target,
        &Symbol::new(&env, "partial"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: below quorum boundary."),
    );

    dao.vote(&below_voter, &pid, &VoteChoice::For);
    assert_eq!(dao.get_proposal(&pid).votes_for, QUORUM_EXACT - 1);

    finalize_after_window(&env, &dao, pid);
    assert_eq!(dao.get_proposal(&pid).status, ProposalStatus::Failed);
}
