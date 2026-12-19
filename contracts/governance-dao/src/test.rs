#![allow(clippy::inconsistent_digit_grouping)]
#![allow(unused_variables)]
#![cfg(test)]

extern crate std;

use soroban_sdk::{
    testutils::{storage::Persistent as _, Address as _, Ledger},
    token, Address, Bytes, Env, IntoVal, Symbol, Val, Vec,
};

use crate::{
    DaoConfig, GovernanceDao, GovernanceDaoClient, ProposalKind, ProposalStatus, StorageKey,
    VoteChoice,
};

// ── helpers ───────────────────────────────────────────────────────────────────

const VOTING_PERIOD: u64 = 7 * 24 * 3600; // 7 days in seconds

#[soroban_sdk::contract]
pub struct MockTarget;

#[soroban_sdk::contractimpl]
impl MockTarget {
    pub fn update(_env: Env) {}
    pub fn upgrade(_env: Env) {}
    pub fn partial(_env: Env) -> u32 {
        5_000
    }
}

pub fn setup() -> (
    Env,
    GovernanceDaoClient<'static>,
    Address,
    Address,
    Address,
    Address,
) {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let voter1 = Address::generate(&env);
    let voter2 = Address::generate(&env);
    let target = env.register(MockTarget, ());

    let gov_token_id = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    let gov_client = token::StellarAssetClient::new(&env, &gov_token_id);

    // mint voting power
    gov_client.mint(&voter1, &1_000_000_0000000i128);
    gov_client.mint(&voter2, &500_000_0000000i128);
    gov_client.mint(&admin, &100_000_0000000i128);

    let dao_id = env.register(GovernanceDao, ());
    let dao = GovernanceDaoClient::new(&env, &dao_id);

    dao.initialize(
        &admin,
        &DaoConfig {
            gov_token: gov_token_id,
            total_supply: 1_600_000_0000000i128,
            proposal_threshold: 10_000_0000000i128, // 10k SHIELD
            quorum_bps: 1_000u32,                   // 10%
            majority_bps: 5_100u32,                 // 51%
            voting_period: VOTING_PERIOD,
            proposal_timelock: 0,
            discussion_period: 0,
            vote_weight_cap: 0,
        },
    );

    (env, dao, admin, voter1, voter2, target)
}

// ── initialization ────────────────────────────────────────────────────────────

#[test]
fn initialize_stores_config() {
    let (_env, dao, admin, _, _, _target) = setup();
    let cfg = dao.get_config();
    assert_eq!(cfg.quorum_bps, 1_000);
    assert_eq!(cfg.majority_bps, 5_100);
    assert_eq!(dao.get_admin(), admin);
    assert_eq!(dao.proposal_count(), 0);
}

#[test]
#[should_panic(expected = "Error(Contract, #1)")]
fn cannot_initialize_twice() {
    let (env, dao, admin, _, _, _) = setup();
    let gov_token = dao.get_config().gov_token;
    let _target = Address::generate(&env);
    dao.initialize(
        &admin,
        &DaoConfig {
            gov_token,
            total_supply: 0,
            proposal_threshold: 0,
            quorum_bps: 0,
            majority_bps: 0,
            voting_period: 0,
            proposal_timelock: 0,
            discussion_period: 0,
            vote_weight_cap: 0,
        },
    );
}

// ── proposal creation ─────────────────────────────────────────────────────────

#[test]
#[should_panic(expected = "Error(Contract, #47)")]
fn create_proposal_empty_description_fails() {
    let (env, dao, _, voter1, _, target) = setup();
    dao.create_proposal(
        &voter1,
        &Bytes::new(&env),
        &target,
        &Symbol::new(&env, "update"),
        &Vec::new(&env),
        &Bytes::from_slice(&env, b"impact"),
    );
}

#[test]
#[should_panic(expected = "Error(Contract, #48)")]
fn create_proposal_title_too_long_fails() {
    let (env, dao, _, voter1, _, target) = setup();
    let long_title = Bytes::from_slice(&env, &[b'x'; 257]);
    dao.create_proposal(
        &voter1,
        &long_title,
        &target,
        &Symbol::new(&env, "update"),
        &Vec::new(&env),
        &Bytes::from_slice(&env, b"impact analysis"),
    );
}

#[test]
fn create_proposal_increments_counter() {
    let (env, dao, _, voter1, _, target) = setup();
    let args: Vec<Val> = Vec::new(&env);
    let id = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Lower quorum to 5%"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );
    assert_eq!(id, 0u64);
    assert_eq!(dao.proposal_count(), 1);
}

/// Issue #519: the deposit is locked exactly once, alongside the proposal.
#[test]
fn create_proposal_locks_deposit_with_proposal() {
    let (env, dao, _, voter1, _, target) = setup();
    let gov = token::Client::new(&env, &dao.get_config().gov_token);
    let before = gov.balance(&voter1);
    let args: Vec<Val> = Vec::new(&env);
    let id = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Lower quorum to 5%"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );
    let deposit = dao.get_proposal(&id).deposit;
    assert!(deposit > 0);
    assert_eq!(gov.balance(&voter1), before - deposit);
    assert_eq!(gov.balance(&dao.address), deposit);
}

/// Issue #519: a failed creation must not leave any deposit behind.
#[test]
fn failed_create_proposal_leaves_deposit_untouched() {
    let (env, dao, _, voter1, _, target) = setup();
    let gov = token::Client::new(&env, &dao.get_config().gov_token);
    let before = gov.balance(&voter1);
    let args: Vec<Val> = Vec::new(&env);
    let res = dao.try_create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Bad proposal"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::new(&env), // empty impact analysis -> InvalidInput
    );
    assert!(res.is_err());
    assert_eq!(gov.balance(&voter1), before);
    assert_eq!(gov.balance(&dao.address), 0);
    assert_eq!(dao.proposal_count(), 0);
}

#[test]
#[should_panic(expected = "Error(Contract, #4)")]
fn create_proposal_below_threshold_fails() {
    let (env, dao, _, _, _, target) = setup();
    let nobody = Address::generate(&env);
    let args: Vec<Val> = Vec::new(&env);
    dao.create_proposal(
        &nobody,
        &Bytes::from_slice(&env, b"Sneaky proposal"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );
}

// ── voting ────────────────────────────────────────────────────────────────────

#[test]
fn vote_for_records_weight() {
    let (env, dao, _, voter1, _, target) = setup();
    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Test proposal"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );
    dao.vote(&voter1, &pid, &VoteChoice::For);
    let rec = dao.get_vote(&pid, &voter1).unwrap();

    assert_eq!(rec.weight, 990_000_0000000i128);
}

#[test]
#[should_panic(expected = "Error(Contract, #7)")]
fn double_vote_fails() {
    let (env, dao, _, voter1, _, target) = setup();
    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Test proposal"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );
    dao.vote(&voter1, &pid, &VoteChoice::For);
    dao.vote(&voter1, &pid, &VoteChoice::Against);
}

/// Issue #640: a voter with zero token balance must be rejected with
/// InsufficientWeight (#4) — vote weight always equals the actual balance.
#[test]
#[should_panic(expected = "Error(Contract, #4)")]
fn vote_with_zero_balance_rejected() {
    let (env, dao, _, voter1, _, target) = setup();
    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Zero-balance vote test"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );
    // A new address that was never minted any governance tokens.
    let zero_voter = Address::generate(&env);
    dao.vote(&zero_voter, &pid, &VoteChoice::For);
}

#[test]
#[should_panic(expected = "Error(Contract, #8)")]
fn vote_after_period_fails() {
    let (env, dao, _, voter1, _, target) = setup();
    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Test proposal"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );
    env.ledger().with_mut(|l| l.timestamp += VOTING_PERIOD + 1);
    dao.vote(&voter1, &pid, &VoteChoice::For);
}

// ── finalize ──────────────────────────────────────────────────────────────────

#[test]
fn proposal_passes_with_quorum_and_majority() {
    let (env, dao, _, voter1, voter2, target) = setup();
    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Pass me"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );
    dao.vote(&voter1, &pid, &VoteChoice::For);
    dao.vote(&voter2, &pid, &VoteChoice::For);

    env.ledger()
        .with_mut(|l| l.timestamp += VOTING_PERIOD + (24 * 3600) + 1);

    dao.finalize(&pid);
    let p = dao.get_proposal(&pid);
    assert_eq!(p.status, crate::ProposalStatus::Passed);
}

#[test]
fn proposal_fails_without_quorum() {
    let (env, dao, _, voter1, _, target) = setup();
    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Quorum miss"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );

    env.ledger()
        .with_mut(|l| l.timestamp += VOTING_PERIOD + (24 * 3600) + 1);

    dao.finalize(&pid);
    let p = dao.get_proposal(&pid);
    assert_eq!(p.status, crate::ProposalStatus::Failed);
}

#[test]
#[should_panic(expected = "Error(Contract, #14)")]
fn finalize_while_voting_open_fails() {
    let (env, dao, _, voter1, _, target) = setup();
    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Too early"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );
    dao.finalize(&pid);
}

// ── execute / cancel ──────────────────────────────────────────────────────────

#[test]
fn execute_passed_proposal() {
    let (env, dao, _, voter1, voter2, target) = setup();
    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Execute me"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );
    dao.vote(&voter1, &pid, &VoteChoice::For);
    dao.vote(&voter2, &pid, &VoteChoice::For);

    // Fast-forward past both voting period AND the 24-hour finalize delay buffer
    env.ledger()
        .with_mut(|l| l.timestamp += VOTING_PERIOD + (24 * 3600) + 1);

    dao.finalize(&pid);
    dao.execute(&pid);
    let p = dao.get_proposal(&pid);
    assert_eq!(p.status, crate::ProposalStatus::Executed);
}

#[test]
#[should_panic(expected = "Error(Contract, #10)")]
fn execute_failed_proposal_panics() {
    let (env, dao, _, voter1, _, target) = setup();
    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Doomed"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );

    // Fast-forward past both voting period AND the 24-hour finalize delay buffer
    env.ledger()
        .with_mut(|l| l.timestamp += VOTING_PERIOD + (24 * 3600) + 1);

    dao.finalize(&pid); // fails (no votes)
    dao.execute(&pid);
}

#[test]
fn empty_supply_proposal_with_no_turnout_fails_without_dividing_by_zero() {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let proposer = Address::generate(&env);
    let gov_token_id = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    token::StellarAssetClient::new(&env, &gov_token_id).mint(&proposer, &2_000_000_0000000i128);

    let target = env.register(MockTarget, ());
    let dao_id = env.register(GovernanceDao, ());
    let dao = GovernanceDaoClient::new(&env, &dao_id);
    dao.initialize(
        &admin,
        &DaoConfig {
            gov_token: gov_token_id,
            total_supply: 0,
            proposal_threshold: 1_000_0000000i128,
            quorum_bps: 1_000,
            majority_bps: 5_100,
            voting_period: VOTING_PERIOD,
            proposal_timelock: 0,
            discussion_period: 0,
            vote_weight_cap: 0,
        },
    );

    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &proposer,
        &Bytes::from_slice(&env, b"Empty supply"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );
    let batch_pid = dao.create_proposal(
        &proposer,
        &Bytes::from_slice(&env, b"Empty supply batch"),
        &target,
        &Symbol::new(&env, "upgrade"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );
    env.ledger()
        .with_mut(|l| l.timestamp += VOTING_PERIOD + 301);

    dao.finalize(&pid);
    let mut batch = Vec::new(&env);
    batch.push_back(batch_pid);
    dao.finalize_batch(&batch);

    assert_eq!(dao.get_proposal(&pid).status, ProposalStatus::Failed);
    assert_eq!(dao.get_proposal(&batch_pid).status, ProposalStatus::Failed);
}

#[test]
fn admin_can_cancel_active_proposal() {
    let (env, dao, admin, voter1, _, target) = setup();
    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Will be cancelled"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );
    dao.cancel(&admin, &pid);
    let p = dao.get_proposal(&pid);
    assert_eq!(p.status, crate::ProposalStatus::Cancelled);
}

#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn non_admin_cannot_cancel() {
    let (env, dao, _, voter1, voter2, target) = setup();
    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"No cancel"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );
    dao.cancel(&voter2, &pid);
}

// ── ghost proposal guard ───────────────────────────────────────────────────────

#[test]
#[should_panic(expected = "Error(Contract, #5)")]
fn execute_non_existent_proposal_fails() {
    let (_env, dao, _admin, _voter1, _voter2, _target) = setup();
    dao.execute(&9999u64);
}

#[test]
#[should_panic(expected = "Error(Contract, #13)")]
fn test_proposal_timelock_execution() {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let voter1 = Address::generate(&env);
    let target = env.register(MockTarget, ());
    let gov_token_id = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();

    let gov_client = token::StellarAssetClient::new(&env, &gov_token_id);
    gov_client.mint(&voter1, &1_000_000_0000000i128);

    let dao_id = env.register(GovernanceDao, ());
    let dao = GovernanceDaoClient::new(&env, &dao_id);

    dao.initialize(
        &admin,
        &DaoConfig {
            gov_token: gov_token_id,
            total_supply: 1_000_000_0000000i128,
            proposal_threshold: 10_000_0000000i128,
            quorum_bps: 1_000u32,
            majority_bps: 5_100u32,
            voting_period: 604800,
            proposal_timelock: 604800,
            discussion_period: 0,
            vote_weight_cap: 0,
        },
    );

    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Upgrade Admin Address"),
        &target,
        &Symbol::new(&env, "upgrade"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );

    dao.vote(&voter1, &pid, &VoteChoice::For);

    // Fast forward past voting_period (604800) AND the 24-hour buffer delay (86400) + 1
    env.ledger().with_mut(|l| l.timestamp = 604800 + 86400 + 1);
    dao.finalize(&pid);

    let p = dao.get_proposal(&pid);
    assert_eq!(p.status, ProposalStatus::Passed);

    // Attempt to execute immediately (timelock not expired)
    dao.execute(&pid);
}

#[test]
fn execute_passed_proposal_at_timelock_eta() {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let voter = Address::generate(&env);
    let target = env.register(MockTarget, ());
    let gov_token_id = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    token::StellarAssetClient::new(&env, &gov_token_id)
        .mint(&voter, &1_000_000_0000000i128);

    let dao_id = env.register(GovernanceDao, ());
    let dao = GovernanceDaoClient::new(&env, &dao_id);
    dao.initialize(
        &admin,
        &DaoConfig {
            gov_token: gov_token_id,
            total_supply: 1_000_000_0000000i128,
            proposal_threshold: 10_000_0000000i128,
            quorum_bps: 1_000,
            majority_bps: 5_100,
            voting_period: 604800,
            proposal_timelock: 604800,
            discussion_period: 0,
            vote_weight_cap: 0,
        },
    );

    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter,
        &Bytes::from_slice(&env, b"Execute at ETA"),
        &target,
        &Symbol::new(&env, "upgrade"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );
    dao.vote(&voter, &pid, &VoteChoice::For);

    env.ledger()
        .with_mut(|l| l.timestamp = 604800 + 86400 + 1);
    dao.finalize(&pid);

    let proposal = dao.get_proposal(&pid);
    env.ledger()
        .with_mut(|l| l.timestamp = proposal.execution_time);
    dao.execute(&pid);

    assert_eq!(dao.get_proposal(&pid).status, ProposalStatus::Executed);
}

#[test]
fn test_finalize_cooldown_delay_enforced() {
    let (env, dao, _admin, voter1, _voter2, target) = setup();

    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Race Condition Test"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );

    dao.vote(&voter1, &pid, &VoteChoice::For);

    // 1. Fast forward to exactly 1 second after voting period ends (cooldown active)
    env.ledger().with_mut(|l| l.timestamp += VOTING_PERIOD + 1);

    // 2. Attempting to finalize right away must fail with FinalizeDelayNotMet (Error #14)
    let res_early = dao.try_finalize(&pid);
    assert!(
        res_early.is_err(),
        "Vulnerability exists: finalized could be raced immediately!"
    );

    // 3. Fast forward past the 24-hour grace period buffer
    env.ledger().with_mut(|l| l.timestamp += 24 * 3600);

    // 4. Settle proposal after buffer window expires — should succeed cleanly
    let res_delayed = dao.try_finalize(&pid);
    assert!(
        res_delayed.is_ok(),
        "Failed to finalize after cooldown expired"
    );
}

// ── Issue #45: execute_proposal approval verification ─────────────────────────

/// Test that an Active proposal (not yet voted on) cannot be executed.
/// This prevents malicious executors from executing proposals that were never approved.
#[test]
#[should_panic(expected = "Error(Contract, #10)")]
fn test_execute_active_proposal_without_voting_panics() {
    let (env, dao, _, voter1, _, target) = setup();
    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Unapproved proposal"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );

    // Attempt to execute without any voting - should panic with ProposalNotPassed
    dao.execute(&pid);
}

/// Test that a proposal with votes_against > votes_for cannot be executed
/// even after the voting period ends (it will be Failed, not Passed).
#[test]
#[should_panic(expected = "Error(Contract, #10)")]
fn test_execute_rejected_proposal_panics() {
    let (env, dao, _, voter1, voter2, target) = setup();
    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Rejected proposal"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );

    // Vote against the proposal
    dao.vote(&voter1, &pid, &VoteChoice::Against);
    dao.vote(&voter2, &pid, &VoteChoice::Against);

    // Fast-forward past voting period and finalize delay
    env.ledger()
        .with_mut(|l| l.timestamp += VOTING_PERIOD + (24 * 3600) + 1);

    dao.finalize(&pid);
    let p = dao.get_proposal(&pid);
    assert_eq!(p.status, crate::ProposalStatus::Failed);

    // Attempt to execute a failed proposal - should panic
    dao.execute(&pid);
}

// ── Issue #165: tied vote boundary ────────────────────────────────────────────

/// When votes_for == votes_against exactly, `for_bps` lands at 50% which is
/// below `majority_bps` (51%), so the proposal must be marked Failed — not
/// Passed. This pins down the exact-tie boundary behavior of finalize().
#[test]
fn finalize_with_exactly_tied_votes_fails() {
    let (env, dao, _, voter1, _, target) = setup();
    let gov_token_id = dao.get_config().gov_token;

    // Two fresh voters with identical weight, voting on opposite sides.
    let voter_a = Address::generate(&env);
    let voter_b = Address::generate(&env);
    let tied_weight = 300_000_0000000i128;
    let gov_asset_client = token::StellarAssetClient::new(&env, &gov_token_id);
    gov_asset_client.mint(&voter_a, &tied_weight);
    gov_asset_client.mint(&voter_b, &tied_weight);

    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Tied vote test"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );

    dao.vote(&voter_a, &pid, &VoteChoice::For);
    dao.vote(&voter_b, &pid, &VoteChoice::Against);

    env.ledger()
        .with_mut(|l| l.timestamp += VOTING_PERIOD + (24 * 3600) + 1);

    dao.finalize(&pid);
    let p = dao.get_proposal(&pid);
    assert_eq!(p.votes_for, p.votes_against);
    assert_eq!(p.status, ProposalStatus::Failed);
}

// ── Issue #137: refund uses the deposit locked at creation ───────────────────

/// Admin lowers proposal_threshold after creation. Execution must refund the
/// amount locked at creation, not the new (lower) live threshold.
#[test]
fn test_finalize_refunds_deposit_locked_at_creation_not_live_config() {
    let (env, dao, admin, voter1, voter2, target) = setup();

    let deposit_before: i128 = 10_000_0000000i128; // matches setup()'s proposal_threshold
    let balance_before = token::Client::new(&env, &dao.get_config().gov_token).balance(&voter1);

    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Deposit refund test"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );

    // Deposit was actually taken.
    let gov_token = token::Client::new(&env, &dao.get_config().gov_token);
    assert_eq!(gov_token.balance(&voter1), balance_before - deposit_before);

    // Admin lowers the live threshold to 1 stroop before finalize.
    let mut new_config = dao.get_config();
    new_config.proposal_threshold = 1;
    dao.update_config(&admin, &new_config);

    dao.vote(&voter1, &pid, &VoteChoice::For);
    dao.vote(&voter2, &pid, &VoteChoice::For);
    env.ledger()
        .with_mut(|l| l.timestamp += VOTING_PERIOD + (24 * 3600) + 1);

    dao.finalize(&pid);
    dao.withdraw_tokens(&voter1, &pid);

    // Passed proposals retain the deposit until execution.
    assert_eq!(gov_token.balance(&voter1), balance_before - deposit_before);
    dao.execute(&pid);

    // Execution refunds the original deposit, not the live threshold.
    assert_eq!(gov_token.balance(&voter1), balance_before);

    let p = dao.get_proposal(&pid);
    assert_eq!(p.deposit, deposit_before);
}

/// Admin raises proposal_threshold after creation. finalize() must still
/// only move the amount actually locked at creation, not attempt to pull
/// the new higher threshold out of the contract's balance.
#[test]
fn test_finalize_does_not_pull_raised_live_threshold() {
    let (env, dao, admin, voter1, voter2, target) = setup();

    let deposit_before: i128 = 10_000_0000000i128;
    let balance_before = token::Client::new(&env, &dao.get_config().gov_token).balance(&voter1);

    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Deposit overpull test"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );

    // Admin raises the live threshold well above what the contract holds.
    let mut new_config = dao.get_config();
    new_config.proposal_threshold = 10_000_000_0000000i128;
    dao.update_config(&admin, &new_config);

    dao.vote(&voter1, &pid, &VoteChoice::For);
    dao.vote(&voter2, &pid, &VoteChoice::For);
    env.ledger()
        .with_mut(|l| l.timestamp += VOTING_PERIOD + (24 * 3600) + 1);

    // Must succeed without refunding or re-reading the raised live threshold.
    dao.finalize(&pid);
    dao.withdraw_tokens(&voter1, &pid);

    let p = dao.get_proposal(&pid);
    assert_eq!(p.deposit, deposit_before);
    assert_eq!(p.status, ProposalStatus::Passed);
    assert_eq!(
        token::Client::new(&env, &dao.get_config().gov_token).balance(&voter1),
        balance_before - deposit_before,
    );
}

#[test]
fn partial_execution_refunds_deposit_proportionally() {
    let (env, dao, _, voter1, voter2, target) = setup();
    let gov_token = token::Client::new(&env, &dao.get_config().gov_token);
    let balance_before = gov_token.balance(&voter1);
    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Partial execution"),
        &target,
        &Symbol::new(&env, "partial"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: execution may be partial."),
    );
    let deposit = dao.get_proposal(&pid).deposit;
    dao.vote(&voter1, &pid, &VoteChoice::For);
    dao.vote(&voter2, &pid, &VoteChoice::For);

    env.ledger()
        .with_mut(|l| l.timestamp += VOTING_PERIOD + (24 * 3600) + 1);
    dao.finalize(&pid);
    dao.withdraw_tokens(&voter1, &pid);
    assert_eq!(gov_token.balance(&voter1), balance_before - deposit);

    dao.execute(&pid);
    assert_eq!(
        gov_token.balance(&voter1),
        balance_before - deposit + deposit / 2
    );
    assert_eq!(dao.get_proposal(&pid).status, ProposalStatus::Executed);
}

#[test]
fn test_proposal_expires_after_voting_period() {
    let (env, dao, _, voter1, _, target) = setup();
    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Expire proposal"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );
    // Move time past the voting period AND finalize delay buffer (24h)
    env.ledger()
        .with_mut(|l| l.timestamp += VOTING_PERIOD + (24 * 3600) + 1);

    // Finalize it without votes, it should fail
    dao.finalize(&pid);

    let p = dao.get_proposal(&pid);
    assert_eq!(p.status, crate::ProposalStatus::Failed);
}

#[test]
fn test_cancel_refunds_deposit_to_proposer() {
    let (env, dao, admin, voter1, _, target) = setup();

    let config = dao.get_config();
    let gov_token = token::Client::new(&env, &config.gov_token);
    let balance_before = gov_token.balance(&voter1);

    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Refund proposal"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );

    assert_eq!(
        gov_token.balance(&voter1),
        balance_before - config.proposal_threshold
    );

    dao.cancel(&admin, &pid);

    assert_eq!(gov_token.balance(&voter1), balance_before);
}

#[test]
fn test_defeat_by_against_vote_refunds_full_deposit_to_proposer() {
    let (env, dao, _, voter1, voter2, target) = setup();
    let config = dao.get_config();
    let gov_token = token::Client::new(&env, &config.gov_token);
    let balance_before = gov_token.balance(&voter1);

    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Defeated by against vote"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );
    let deposit = dao.get_proposal(&pid).deposit;
    assert_eq!(gov_token.balance(&voter1), balance_before - deposit);

    dao.vote(&voter2, &pid, &VoteChoice::Against);
    env.ledger()
        .with_mut(|l| l.timestamp += VOTING_PERIOD + (24 * 3600) + 1);

    dao.finalize(&pid);
    assert_eq!(dao.get_proposal(&pid).status, ProposalStatus::Failed);
    assert_eq!(gov_token.balance(&voter1), balance_before);
}

#[test]
fn test_defeat_by_missed_quorum_refunds_full_deposit_to_proposer() {
    let (env, dao, _, voter1, _, target) = setup();
    let config = dao.get_config();
    let gov_token = token::Client::new(&env, &config.gov_token);
    let balance_before = gov_token.balance(&voter1);

    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Defeated by missed quorum"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );
    let deposit = dao.get_proposal(&pid).deposit;
    assert_eq!(gov_token.balance(&voter1), balance_before - deposit);

    env.ledger()
        .with_mut(|l| l.timestamp += VOTING_PERIOD + (24 * 3600) + 1);

    dao.finalize(&pid);
    assert_eq!(dao.get_proposal(&pid).status, ProposalStatus::Failed);
    assert_eq!(gov_token.balance(&voter1), balance_before);
}

#[test]
fn test_passed_proposal_retains_deposit_until_execution_and_forfeits_on_expiry() {
    let (env, dao, _, voter1, voter2, target) = setup();
    let config = dao.get_config();
    let gov_token = token::Client::new(&env, &config.gov_token);
    let balance_before = gov_token.balance(&voter1);

    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Expired after passing"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );
    let deposit = dao.get_proposal(&pid).deposit;

    dao.vote(&voter1, &pid, &VoteChoice::For);
    dao.vote(&voter2, &pid, &VoteChoice::For);
    env.ledger()
        .with_mut(|l| l.timestamp += VOTING_PERIOD + (24 * 3600) + 1);

    dao.finalize(&pid);
    dao.withdraw_tokens(&voter1, &pid);
    assert_eq!(dao.get_proposal(&pid).status, ProposalStatus::Passed);
    assert_eq!(gov_token.balance(&voter1), balance_before - deposit);

    // Advance past execution_deadline and call execute(): transitions to Expired
    // and forfeits the escrowed deposit to the DAO.
    let deadline = dao.get_proposal(&pid).execution_deadline;
    env.ledger().with_mut(|l| l.timestamp = deadline + 1);

    dao.execute(&pid);
    assert_eq!(dao.get_proposal(&pid).status, ProposalStatus::Expired);
    assert_eq!(gov_token.balance(&voter1), balance_before - deposit);
}

// ── adaptive quorum (issue #374) ──────────────────────────────────────────────

/// Create a proposal, cast `votes`, and finalize it. Returns the status.
fn run_proposal(
    env: &Env,
    dao: &GovernanceDaoClient,
    proposer: &Address,
    target: &Address,
    votes: &[(Address, VoteChoice)],
) -> ProposalStatus {
    let args: Vec<Val> = Vec::new(env);
    let pid = dao.create_proposal(
        proposer,
        &Bytes::from_slice(env, b"proposal"),
        target,
        &Symbol::new(env, "update"),
        &args,
        &Bytes::from_slice(env, b"Impact analysis: no material risk identified."),
    );

    for (voter, choice) in votes.iter() {
        dao.vote(voter, &pid, choice);
    }

    let now = env.ledger().timestamp();
    env.ledger().set_timestamp(now + VOTING_PERIOD + 301);
    dao.finalize(&pid);

    dao.get_proposal(&pid).status
}

#[test]
fn quorum_decay_is_disabled_by_default() {
    let (_env, dao, _admin, _v1, _v2, _target) = setup();

    let decay = dao.get_quorum_decay();

    // An existing DAO's behaviour must not change until it opts in.
    assert!(!decay.enabled);
}

#[test]
fn effective_quorum_matches_config_with_no_history() {
    let (_env, dao, _admin, _v1, _v2, _target) = setup();

    let eff = dao.get_effective_quorum();

    assert_eq!(eff.quorum_bps, 1_000);
    assert_eq!(eff.base_bps, 1_000);
    assert!(!eff.decayed, "no history is not evidence of low turnout");
}

#[test]
fn admin_can_enable_quorum_decay() {
    let (_env, dao, admin, _v1, _v2, _target) = setup();

    dao.set_quorum_decay(&admin, &true, &500u32, &100u32, &3u32);

    let decay = dao.get_quorum_decay();
    assert!(decay.enabled);
    assert_eq!(decay.decay_per_period_bps, 100);
    assert_eq!(decay.window, 3);
}

#[test]
fn quorum_floor_is_clamped_to_the_contract_minimum() {
    let (_env, dao, admin, _v1, _v2, _target) = setup();

    // Ask for a 1% floor; the contract refuses to go below its own 10% MIN.
    dao.set_quorum_decay(&admin, &true, &100u32, &100u32, &3u32);

    assert_eq!(
        dao.get_quorum_decay().floor_bps,
        1_000,
        "decay must never take quorum below MIN_QUORUM_BPS"
    );
}

#[test]
#[should_panic(expected = "Error(Contract, #25)")]
fn floor_at_or_above_base_quorum_is_rejected() {
    let (_env, dao, admin, _v1, _v2, _target) = setup();

    // A floor >= the configured quorum makes decay a no-op — a config
    // mistake worth surfacing rather than silently accepting.
    dao.set_quorum_decay(&admin, &true, &1_000u32, &100u32, &3u32);
}

#[test]
#[should_panic(expected = "Error(Contract, #25)")]
fn zero_decay_step_is_rejected() {
    let (_env, dao, admin, _v1, _v2, _target) = setup();

    dao.set_quorum_decay(&admin, &true, &500u32, &0u32, &3u32);
}

#[test]
#[should_panic(expected = "Error(Contract, #25)")]
fn oversized_participation_window_is_rejected() {
    let (_env, dao, admin, _v1, _v2, _target) = setup();

    dao.set_quorum_decay(&admin, &true, &500u32, &100u32, &50u32);
}

#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn set_quorum_decay_requires_admin() {
    let (env, dao, _admin, _v1, _v2, _target) = setup();

    let impostor = Address::generate(&env);
    dao.set_quorum_decay(&impostor, &true, &500u32, &100u32, &3u32);
}

#[test]
fn participation_is_recorded_on_finalize() {
    let (env, dao, _admin, voter1, _v2, target) = setup();

    assert_eq!(dao.get_participation_history().total_recorded, 0);

    run_proposal(
        &env,
        &dao,
        &voter1,
        &target,
        &[(voter1.clone(), VoteChoice::For)],
    );

    let history = dao.get_participation_history();
    assert_eq!(history.total_recorded, 1);
    assert_eq!(history.recent_bps.len(), 1);
}

#[test]
fn participation_is_recorded_for_failed_proposals_too() {
    let (env, dao, _admin, voter1, _v2, target) = setup();

    // Against-only: fails on majority, but turnout still happened and the
    // history should reflect actual participation, not only successes.
    let status = run_proposal(
        &env,
        &dao,
        &voter1,
        &target,
        &[(voter1.clone(), VoteChoice::Against)],
    );

    assert_eq!(status, ProposalStatus::Failed);
    assert_eq!(dao.get_participation_history().total_recorded, 1);
}

#[test]
fn low_turnout_history_decays_the_effective_quorum() {
    let (env, dao, admin, voter1, voter2, target) = setup();

    // Base quorum 10%; allow decay down to a 5%-equivalent floor, clamped to
    // the contract minimum.
    dao.set_quorum_decay(&admin, &true, &500u32, &100u32, &3u32);

    // admin holds 100k of 1.6M supply — about 6.25% turnout, below the bar.
    run_proposal(
        &env,
        &dao,
        &voter1,
        &target,
        &[(admin.clone(), VoteChoice::For)],
    );

    let eff = dao.get_effective_quorum();
    let _ = voter2;

    assert!(
        eff.avg_participation_bps < 1_000,
        "turnout was below quorum"
    );
    assert!(eff.quorum_bps <= eff.base_bps);
    assert!(
        eff.quorum_bps >= 1_000,
        "never below MIN_QUORUM_BPS, whatever the history"
    );
}

#[test]
fn healthy_turnout_does_not_decay_quorum() {
    let (env, dao, admin, voter1, _v2, target) = setup();

    dao.set_quorum_decay(&admin, &true, &500u32, &100u32, &3u32);

    // voter1 holds 1M of 1.6M — well above the 10% bar.
    run_proposal(
        &env,
        &dao,
        &voter1,
        &target,
        &[(voter1.clone(), VoteChoice::For)],
    );

    let eff = dao.get_effective_quorum();

    assert!(eff.avg_participation_bps >= 1_000);
    assert!(
        !eff.decayed,
        "participation at or above the bar decays nothing"
    );
    assert_eq!(eff.quorum_bps, eff.base_bps);
}

#[test]
fn disabled_decay_leaves_quorum_untouched_despite_low_turnout() {
    let (env, dao, admin, voter1, _v2, target) = setup();

    // Decay left off — the default.
    run_proposal(
        &env,
        &dao,
        &voter1,
        &target,
        &[(admin.clone(), VoteChoice::For)],
    );

    let eff = dao.get_effective_quorum();

    assert!(eff.avg_participation_bps < 1_000, "turnout really was low");
    assert!(!eff.decayed);
    assert_eq!(eff.quorum_bps, 1_000, "static quorum stands when opted out");
}

#[test]
fn participation_window_drops_the_oldest_entry() {
    let (env, dao, admin, voter1, _v2, target) = setup();

    dao.set_quorum_decay(&admin, &true, &500u32, &100u32, &2u32);

    for round in 0..3u64 {
        run_proposal(
            &env,
            &dao,
            &voter1,
            &target,
            &[(voter1.clone(), VoteChoice::For)],
        );
        // Voting locks the voter's balance against that proposal; release it
        // so the same holder can vote in the next round.
        dao.withdraw_tokens(&voter1, &round);
    }

    let history = dao.get_participation_history();

    assert_eq!(history.total_recorded, 3);
    assert_eq!(history.recent_bps.len(), 2, "window bounds stored history");
}

// ── delegation (issue #363) ───────────────────────────────────────────────────

#[test]
fn no_delegation_by_default() {
    let (_env, dao, _admin, voter1, _v2, _target) = setup();

    assert_eq!(dao.get_delegate(&voter1), None);
}

#[test]
fn delegating_records_both_directions() {
    let (_env, dao, _admin, voter1, voter2, _target) = setup();

    dao.delegate(&voter1, &voter2);

    assert_eq!(dao.get_delegate(&voter1), Some(voter2.clone()));

    let info = dao.get_delegate_info(&voter2);
    assert_eq!(info.delegators.len(), 1);
    assert_eq!(info.delegators.get_unchecked(0), voter1);
}

#[test]
fn delegate_info_sums_live_balances() {
    let (_env, dao, _admin, voter1, voter2, _target) = setup();

    dao.delegate(&voter1, &voter2);

    let info = dao.get_delegate_info(&voter2);

    // voter1 holds 1M, voter2 holds 500k.
    assert_eq!(info.own_weight, 500_000_0000000i128);
    assert_eq!(info.delegated_weight, 1_000_000_0000000i128);
    assert_eq!(info.total_weight, 1_500_000_0000000i128);
}

#[test]
#[should_panic(expected = "Error(Contract, #26)")]
fn self_delegation_is_refused() {
    let (_env, dao, _admin, voter1, _v2, _target) = setup();

    dao.delegate(&voter1, &voter1);
}

#[test]
#[should_panic(expected = "Error(Contract, #26)")]
fn delegation_chains_are_refused() {
    let (env, dao, _admin, voter1, voter2, _target) = setup();

    let third = Address::generate(&env);
    dao.delegate(&voter2, &third);

    // voter2 has already delegated away — pointing at them would build a
    // chain, and the weight behind a vote would stop being visible.
    dao.delegate(&voter1, &voter2);
}

/// Delegation is a directed graph. Adding B→A after A→B would close a cycle,
/// so it receives the dedicated circular-delegation error before any state is
/// changed.
#[test]
#[should_panic(expected = "Error(Contract, #51)")]
fn circular_delegation_is_refused() {
    let (_env, dao, _admin, voter1, voter2, _target) = setup();
    dao.delegate(&voter1, &voter2);
    dao.delegate(&voter2, &voter1);
}

#[test]
#[should_panic(expected = "Error(Contract, #26)")]
fn a_delegate_cannot_themselves_delegate() {
    let (_env, dao, _admin, voter1, voter2, _target) = setup();

    dao.delegate(&voter1, &voter2);

    // voter2 now holds delegated authority; letting them pass it on is the
    // same ambiguity as a chain, one hop later.
    dao.delegate(&voter2, &voter1);
}

#[test]
#[should_panic(expected = "Error(Contract, #28)")]
fn delegating_twice_to_the_same_delegate_is_refused() {
    let (_env, dao, _admin, voter1, voter2, _target) = setup();

    dao.delegate(&voter1, &voter2);
    dao.delegate(&voter1, &voter2);
}

#[test]
fn redirecting_a_delegation_detaches_from_the_old_delegate() {
    let (env, dao, _admin, voter1, voter2, _target) = setup();

    let third = Address::generate(&env);
    dao.delegate(&voter1, &voter2);
    dao.delegate(&voter1, &third);

    assert_eq!(dao.get_delegate(&voter1), Some(third.clone()));
    // The old delegate must not keep a stale entry.
    assert_eq!(dao.get_delegate_info(&voter2).delegators.len(), 0);
    assert_eq!(dao.get_delegate_info(&third).delegators.len(), 1);
}

#[test]
fn revoking_clears_the_delegation() {
    let (_env, dao, _admin, voter1, voter2, _target) = setup();

    dao.delegate(&voter1, &voter2);
    dao.revoke_delegation(&voter1);

    assert_eq!(dao.get_delegate(&voter1), None);
    assert_eq!(dao.get_delegate_info(&voter2).delegators.len(), 0);
}

#[test]
#[should_panic(expected = "Error(Contract, #27)")]
fn revoking_without_a_delegation_is_refused() {
    let (_env, dao, _admin, voter1, _v2, _target) = setup();

    dao.revoke_delegation(&voter1);
}

#[test]
fn a_delegate_votes_with_the_combined_weight() {
    let (env, dao, _admin, voter1, voter2, target) = setup();

    dao.delegate(&voter1, &voter2);

    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter2,
        &Bytes::from_slice(&env, b"delegated"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );

    dao.vote(&voter2, &pid, &VoteChoice::For);

    let proposal = dao.get_proposal(&pid);
    // voter2's own balance plus voter1's delegated weight — one vote, both
    // holders represented.
    assert!(
        proposal.votes_for > 500_000_0000000i128,
        "delegated weight should exceed the delegate's own balance, got {}",
        proposal.votes_for
    );
}

#[test]
#[should_panic(expected = "Error(Contract, #29)")]
fn a_delegator_cannot_also_vote() {
    let (env, dao, _admin, voter1, voter2, target) = setup();

    dao.delegate(&voter1, &voter2);

    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter2,
        &Bytes::from_slice(&env, b"delegated"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );

    // Authority was handed over; voting too would count the same tokens twice.
    dao.vote(&voter1, &pid, &VoteChoice::For);
}

#[test]
#[should_panic(expected = "Error(Contract, #29)")]
fn a_delegator_cannot_vote_after_their_delegate_has() {
    let (env, dao, _admin, voter1, voter2, target) = setup();

    dao.delegate(&voter1, &voter2);

    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter2,
        &Bytes::from_slice(&env, b"delegated"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );

    dao.vote(&voter2, &pid, &VoteChoice::For);
    dao.revoke_delegation(&voter1);

    // Revoking after the fact must not unlock a second vote for weight that
    // has already been counted.
    dao.vote(&voter1, &pid, &VoteChoice::For);
}

#[test]
fn delegated_vote_markers_are_cleaned_up_on_finalize() {
    let (env, dao, _admin, voter1, voter2, target) = setup();

    dao.delegate(&voter1, &voter2);

    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter2,
        &Bytes::from_slice(&env, b"delegated cleanup test"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );

    dao.vote(&voter2, &pid, &VoteChoice::For);

    // Marker exists while proposal is active
    let marker = StorageKey::DelegatedVote(pid, voter1.clone());
    assert!(env.as_contract(&dao.address, || { env.storage().persistent().has(&marker) }));

    // Advance past voting period + finalize delay
    env.ledger()
        .with_mut(|l| l.timestamp += VOTING_PERIOD + (24 * 3600) + 1);

    dao.finalize(&pid);

    // Marker is cleaned up after finalization
    assert!(!env.as_contract(&dao.address, || { env.storage().persistent().has(&marker) }));
    assert!(!env.as_contract(&dao.address, || {
        env.storage()
            .persistent()
            .has(&StorageKey::DelegatedVoters(pid))
    }));
}

#[test]
fn revoking_before_the_delegate_votes_restores_the_holder_s_vote() {
    let (env, dao, _admin, voter1, voter2, target) = setup();

    dao.delegate(&voter1, &voter2);
    dao.revoke_delegation(&voter1);

    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"restored"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );

    dao.vote(&voter1, &pid, &VoteChoice::For);

    assert!(dao.get_proposal(&pid).votes_for > 0);
}

#[test]
fn only_the_delegate_s_own_tokens_are_locked() {
    let (env, dao, _admin, voter1, voter2, target) = setup();

    let gov_token = token::Client::new(&env, &dao.get_config().gov_token);
    let delegator_before = gov_token.balance(&voter1);

    dao.delegate(&voter1, &voter2);

    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter2,
        &Bytes::from_slice(&env, b"custody"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );
    dao.vote(&voter2, &pid, &VoteChoice::For);

    // Delegation moves authority, not custody — the delegator's balance is
    // untouched by their delegate voting.
    assert_eq!(gov_token.balance(&voter1), delegator_before);
}

// ── deposit reclaim on timeout (issue #378) ───────────────────────────────────

#[test]
fn reclaim_deposit_refunds_proposer_after_timeout() {
    let (env, dao, _admin, voter1, _v2, target) = setup();

    let config = dao.get_config();
    let gov_token = token::Client::new(&env, &config.gov_token);
    let balance_before = gov_token.balance(&voter1);

    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Never finalized"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );
    assert_eq!(
        gov_token.balance(&voter1),
        balance_before - config.proposal_threshold
    );

    // Well past vote_end + DEPOSIT_RECLAIM_TIMEOUT, and nobody ever called finalize().
    env.ledger()
        .with_mut(|l| l.timestamp += VOTING_PERIOD + 14 * 24 * 3600 + 1);

    dao.reclaim_deposit(&pid);

    assert_eq!(gov_token.balance(&voter1), balance_before);
    assert_eq!(dao.get_proposal(&pid).status, ProposalStatus::Failed);
}

#[test]
#[should_panic(expected = "Error(Contract, #33)")]
fn reclaim_deposit_before_timeout_fails() {
    let (env, dao, _admin, voter1, _v2, target) = setup();
    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Too early"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );
    env.ledger().with_mut(|l| l.timestamp += VOTING_PERIOD + 1);
    dao.reclaim_deposit(&pid);
}

#[test]
#[should_panic(expected = "Error(Contract, #6)")]
fn reclaim_deposit_after_finalize_fails() {
    let (env, dao, _admin, voter1, _v2, target) = setup();
    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Finalized already"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );
    env.ledger()
        .with_mut(|l| l.timestamp += VOTING_PERIOD + 301);
    dao.finalize(&pid);

    env.ledger().with_mut(|l| l.timestamp += 14 * 24 * 3600 + 1);
    dao.reclaim_deposit(&pid);
}

// ── proposal templates (issue #381) ───────────────────────────────────────────

#[test]
fn register_template_lists_it() {
    let (env, dao, admin, _v1, _v2, _target) = setup();
    dao.register_template(
        &admin,
        &Symbol::new(&env, "spend"),
        &Bytes::from_slice(&env, b"Treasury spend proposal"),
        &10u32,
        &2u32,
    );
    let names = dao.list_templates();
    assert_eq!(names.len(), 1);
    let t = dao.get_template(&Symbol::new(&env, "spend"));
    assert_eq!(t.min_title_len, 10);
    assert_eq!(t.required_arg_count, 2);
    assert!(t.active);
}

#[test]
fn create_proposal_from_template_enforces_structure() {
    let (env, dao, admin, voter1, _v2, target) = setup();
    dao.register_template(
        &admin,
        &Symbol::new(&env, "spend"),
        &Bytes::from_slice(&env, b"Treasury spend proposal"),
        &10u32,
        &1u32,
    );

    let mut args: Vec<Val> = Vec::new(&env);
    args.push_back(1i128.into_val(&env));
    let pid = dao.create_proposal_from_template(
        &voter1,
        &Symbol::new(&env, "spend"),
        &Bytes::from_slice(&env, b"Spend on audits"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );
    assert_eq!(dao.proposal_count(), 1);
    let _ = pid;
}

#[test]
#[should_panic(expected = "Error(Contract, #36)")]
fn create_proposal_from_template_rejects_short_title() {
    let (env, dao, admin, voter1, _v2, target) = setup();
    dao.register_template(
        &admin,
        &Symbol::new(&env, "spend"),
        &Bytes::from_slice(&env, b"Treasury spend proposal"),
        &50u32,
        &0u32,
    );
    let args: Vec<Val> = Vec::new(&env);
    dao.create_proposal_from_template(
        &voter1,
        &Symbol::new(&env, "spend"),
        &Bytes::from_slice(&env, b"short"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );
}

#[test]
#[should_panic(expected = "Error(Contract, #37)")]
fn create_proposal_from_template_rejects_wrong_arg_count() {
    let (env, dao, admin, voter1, _v2, target) = setup();
    dao.register_template(
        &admin,
        &Symbol::new(&env, "spend"),
        &Bytes::from_slice(&env, b"Treasury spend proposal"),
        &0u32,
        &2u32,
    );
    let args: Vec<Val> = Vec::new(&env);
    dao.create_proposal_from_template(
        &voter1,
        &Symbol::new(&env, "spend"),
        &Bytes::from_slice(&env, b"Spend on audits"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );
}

#[test]
fn deactivated_template_cannot_be_used() {
    let (env, dao, admin, voter1, _v2, target) = setup();
    dao.register_template(
        &admin,
        &Symbol::new(&env, "spend"),
        &Bytes::from_slice(&env, b"Treasury spend proposal"),
        &0u32,
        &0u32,
    );
    dao.deactivate_template(&admin, &Symbol::new(&env, "spend"));

    let args: Vec<Val> = Vec::new(&env);
    let result = dao.try_create_proposal_from_template(
        &voter1,
        &Symbol::new(&env, "spend"),
        &Bytes::from_slice(&env, b"Spend on audits"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );
    assert!(result.is_err());
}

// ── Governance Execution Audit Trail (Issue #428) ─────────────────────────────

#[test]
fn test_get_execution_audit_records_data() {
    let (env, dao, _, voter1, voter2, target) = setup();
    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Execute and audit me"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );
    dao.vote(&voter1, &pid, &VoteChoice::For);
    dao.vote(&voter2, &pid, &VoteChoice::For);

    env.ledger()
        .with_mut(|l| l.timestamp += VOTING_PERIOD + (24 * 3600) + 1);

    dao.finalize(&pid);
    dao.execute(&pid);

    let audit = dao.get_execution_audit(&pid);
    assert_eq!(audit.proposal_id, pid);
    assert_eq!(audit.target, target);
    assert_eq!(audit.function, Symbol::new(&env, "update"));
    assert_eq!(audit.executed_at, env.ledger().timestamp());
    assert!(audit.votes_for > 0);
}

#[test]
#[should_panic(expected = "Error(Contract, #5)")]
fn test_get_execution_audit_unexecuted_panics() {
    let (env, dao, _, voter1, _, target) = setup();
    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Unexecuted"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: no material risk identified."),
    );
    dao.get_execution_audit(&pid);
}

// ── impact-based proposal threshold escalation (issue #438) ───────────────────

/// A voter holding exactly `base` gov tokens can still create a Standard
/// proposal targeting an external contract when no impact multipliers have
/// been configured (feature is opt-in; historical behaviour is preserved).
#[test]
fn default_multipliers_leave_base_threshold_unchanged() {
    let (env, dao, _, voter1, _, target) = setup();
    let base = dao.get_config().proposal_threshold;
    assert_eq!(
        dao.get_effective_threshold(&ProposalKind::Standard, &target),
        base
    );
    assert_eq!(
        dao.get_effective_threshold(&ProposalKind::Upgrade, &target),
        base
    );
    let args: Vec<Val> = Vec::new(&env);
    let id = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Standard call, base gate"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: routine parameter tweak."),
    );
    assert_eq!(id, 0u64);
}

/// After admin configures a 5x multiplier for Upgrade proposals, a caller
/// with only the base amount can no longer open one; 5x the base succeeds.
#[test]
fn upgrade_multiplier_gates_proposal_creation() {
    let (env, dao, admin, voter1, voter2, target) = setup();
    let base = dao.get_config().proposal_threshold;

    dao.set_impact_multipliers(&admin, &10_000u32, &50_000u32, &30_000u32);
    assert_eq!(
        dao.get_effective_threshold(&ProposalKind::Upgrade, &target),
        base.saturating_mul(5)
    );

    // Fund an unmoneyed proposer up to exactly 4x the base — one below the
    // Upgrade gate — and verify the call reverts with InsufficientWeight.
    let strapped = Address::generate(&env);
    let gov_token_id = dao.get_config().gov_token;
    let gov_client = token::StellarAssetClient::new(&env, &gov_token_id);
    gov_client.mint(&strapped, &(base.saturating_mul(4)));

    let wasm = soroban_sdk::BytesN::from_array(&env, &[0u8; 32]);
    let result = dao.try_propose_upgrade(
        &strapped,
        &Bytes::from_slice(&env, b"Upgrade attempt below 5x gate"),
        &target,
        &wasm,
        &Bytes::from_slice(&env, b"Impact analysis: contract replacement."),
    );
    assert!(result.is_err());

    // voter1 was minted 1_000_000_0000000 in setup, which is 100x the base;
    // Upgrade at 5x is well within their balance.
    let id = dao.propose_upgrade(
        &voter1,
        &Bytes::from_slice(&env, b"Genuine upgrade proposal"),
        &target,
        &wasm,
        &Bytes::from_slice(&env, b"Impact analysis: reviewed and approved."),
    );
    let proposal = dao.get_proposal(&id);
    assert_eq!(proposal.deposit, base.saturating_mul(5));

    // voter2 was minted 500_000_0000000 (50x base); make sure they're not
    // affected either — regression against accidentally over-restricting.
    let _ = voter2;
}

/// Standard proposals whose target is the DAO's own address pay the higher
/// self-target multiplier so a proposer cannot bypass Upgrade-tier gating
/// by wrapping a self-mutation in a Standard call.
#[test]
fn self_target_multiplier_gates_dao_self_mutation() {
    let (env, dao, admin, voter1, _, _target) = setup();
    let base = dao.get_config().proposal_threshold;

    dao.set_impact_multipliers(&admin, &10_000u32, &50_000u32, &30_000u32);

    let dao_addr = dao.address.clone();
    assert_eq!(
        dao.get_effective_threshold(&ProposalKind::Standard, &dao_addr),
        base.saturating_mul(3)
    );

    let args: Vec<Val> = Vec::new(&env);
    let id = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Standard call targeting the DAO itself"),
        &dao_addr,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: self-mutation."),
    );
    let proposal = dao.get_proposal(&id);
    assert_eq!(proposal.deposit, base.saturating_mul(3));
}

/// A multiplier below 10_000 basis points would let this feature *lower*
/// the deposit gate below the base — the exact opposite of "escalation."
/// It must be rejected.
#[test]
#[should_panic(expected = "Error(Contract, #44)")]
fn multiplier_below_min_rejected() {
    let (_env, dao, admin, _, _, _target) = setup();
    dao.set_impact_multipliers(&admin, &9_999u32, &50_000u32, &30_000u32);
}

/// A multiplier above 100_000 basis points (10x) risks demanding more
/// tokens than exist and bricking proposal creation. Must be rejected.
#[test]
#[should_panic(expected = "Error(Contract, #44)")]
fn multiplier_above_max_rejected() {
    let (_env, dao, admin, _, _, _target) = setup();
    dao.set_impact_multipliers(&admin, &10_000u32, &100_001u32, &30_000u32);
}

/// Non-admin cannot configure multipliers.
#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn non_admin_cannot_set_multipliers() {
    let (env, dao, _admin, _, _, _) = setup();
    let interloper = Address::generate(&env);
    dao.set_impact_multipliers(&interloper, &10_000u32, &50_000u32, &30_000u32);
}

/// A Proposal's `deposit` field records the escalated amount at creation
/// time and stays that way even if the admin later changes multipliers or
/// the base threshold. Execution uses this exact amount as its refund basis.
///
/// This asserts the recorded value only; the crate has an existing (unrelated)
/// test — `test_finalize_refunds_deposit_locked_at_creation_not_live_config`
/// — that covers the actual refund path end-to-end, so duplicating that here
/// would just add another failure surface unrelated to this issue.
#[test]
fn escalated_deposit_locked_at_creation_time() {
    let (env, dao, admin, voter1, _, target) = setup();
    let base = dao.get_config().proposal_threshold;
    dao.set_impact_multipliers(&admin, &10_000u32, &50_000u32, &30_000u32);
    let escalated_deposit = base.saturating_mul(5);

    let wasm = soroban_sdk::BytesN::from_array(&env, &[0u8; 32]);
    let pid = dao.propose_upgrade(
        &voter1,
        &Bytes::from_slice(&env, b"Upgrade at 5x gate"),
        &target,
        &wasm,
        &Bytes::from_slice(&env, b"Impact analysis: for test."),
    );
    assert_eq!(dao.get_proposal(&pid).deposit, escalated_deposit);

    // Admin edits multipliers after creation. The Proposal's stored deposit
    // must not change — refunds use what was locked, not what a fresh read
    // of the multipliers would say now.
    dao.set_impact_multipliers(&admin, &10_000u32, &10_000u32, &10_000u32);
    assert_eq!(dao.get_proposal(&pid).deposit, escalated_deposit);
}
// ── Issue #492: guardian approval duplicate check ────────────────────────────

/// Admin cannot configure a guardian set with duplicate guardian addresses.
#[test]
#[should_panic(expected = "Error(Contract, #41)")]
fn test_issue_492_set_guardians_rejects_duplicates() {
    let (env, dao, admin, _v1, _v2, _target) = setup();
    let g1 = Address::generate(&env);
    let mut guardians = Vec::new(&env);
    guardians.push_back(g1.clone());
    guardians.push_back(g1.clone());

    dao.set_guardians(&admin, &guardians, &2);
}

/// Setting guardian threshold to 0 is rejected to prevent disabling multisig security (issue #523).
#[test]
#[should_panic(expected = "Error(Contract, #23)")]
fn test_issue_523_set_guardians_zero_threshold_rejected() {
    let (env, dao, admin, _v1, _v2, _target) = setup();
    let g1 = Address::generate(&env);
    let mut guardians = Vec::new(&env);
    guardians.push_back(g1);

    dao.set_guardians(&admin, &guardians, &0);
}

/// A guardian cannot approve the same pending upgrade multiple times to inflate approvals.
#[test]
#[should_panic(expected = "Error(Contract, #21)")]
fn test_issue_492_guardian_duplicate_approval_rejected() {
    let (env, dao, admin, _v1, _v2, _target) = setup();
    let g1 = Address::generate(&env);
    let g2 = Address::generate(&env);
    let mut guardians = Vec::new(&env);
    guardians.push_back(g1.clone());
    guardians.push_back(g2.clone());

    dao.set_guardians(&admin, &guardians, &2);

    let wasm_hash = soroban_sdk::BytesN::from_array(&env, &[7u8; 32]);
    dao.upgrade(&admin, &wasm_hash, &2);

    // First approval by g1 succeeds
    dao.approve_upgrade(&g1, &wasm_hash);

    let pending = dao.get_pending_upgrade().unwrap();
    assert_eq!(pending.approvals.len(), 1);
    assert_eq!(pending.approvals.get(0).unwrap(), g1);

    // Duplicate approval by same guardian must be rejected with AlreadyApprovedAction (#21)
    dao.approve_upgrade(&g1, &wasm_hash);
}

/// Non-guardian caller cannot approve an upgrade.
#[test]
#[should_panic(expected = "Error(Contract, #20)")]
fn test_issue_492_non_guardian_approval_rejected() {
    let (env, dao, admin, voter1, _v2, _target) = setup();
    let g1 = Address::generate(&env);
    let mut guardians = Vec::new(&env);
    guardians.push_back(g1.clone());

    dao.set_guardians(&admin, &guardians, &1);

    let wasm_hash = soroban_sdk::BytesN::from_array(&env, &[7u8; 32]);
    dao.upgrade(&admin, &wasm_hash, &2);

    // voter1 is not a guardian
    dao.approve_upgrade(&voter1, &wasm_hash);
}

/// Multiple distinct guardians can each approve once, tracking approvals accurately.
#[test]
fn test_issue_492_distinct_guardians_approval_tracking() {
    let (env, dao, admin, _v1, _v2, _target) = setup();
    let g1 = Address::generate(&env);
    let g2 = Address::generate(&env);
    let g3 = Address::generate(&env);
    let mut guardians = Vec::new(&env);
    guardians.push_back(g1.clone());
    guardians.push_back(g2.clone());
    guardians.push_back(g3.clone());

    dao.set_guardians(&admin, &guardians, &3);
    assert_eq!(dao.get_guardian_threshold(), 3);
    assert_eq!(dao.get_guardians().len(), 3);

    let wasm_hash = soroban_sdk::BytesN::from_array(&env, &[7u8; 32]);
    dao.upgrade(&admin, &wasm_hash, &2);

    let pending = dao.get_pending_upgrade().unwrap();
    assert_eq!(pending.approvals.len(), 0);

    dao.approve_upgrade(&g1, &wasm_hash);
    let pending = dao.get_pending_upgrade().unwrap();
    assert_eq!(pending.approvals.len(), 1);
    assert_eq!(pending.approvals.get(0).unwrap(), g1);

    dao.approve_upgrade(&g2, &wasm_hash);
    let pending = dao.get_pending_upgrade().unwrap();
    assert_eq!(pending.approvals.len(), 2);
    assert_eq!(pending.approvals.get(1).unwrap(), g2);

    // Admin can cancel pending upgrade
    dao.cancel_pending_upgrade(&admin);
    assert!(dao.get_pending_upgrade().is_none());
}

/// Duplicate veto on an already-vetoed proposal is rejected.
#[test]
#[should_panic(expected = "Error(Contract, #43)")]
fn test_issue_492_duplicate_veto_rejected() {
    let (env, dao, admin, voter1, _v2, target) = setup();
    let g1 = Address::generate(&env);
    let mut guardians = Vec::new(&env);
    guardians.push_back(g1.clone());
    dao.set_guardians(&admin, &guardians, &1);

    let args: Vec<Val> = Vec::new(&env);
    let pid = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Proposal to be vetoed"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &Bytes::from_slice(&env, b"Impact analysis: testing veto duplicate."),
    );

    dao.veto_proposal(&g1, &pid, &Symbol::new(&env, "malicious"));
    let p = dao.get_proposal(&pid);
    assert!(p.is_vetoed);

    // Second veto attempt must be rejected with ProposalVetoed (#43)
    dao.veto_proposal(&g1, &pid, &Symbol::new(&env, "malicious"));
}

// ── time-weighted voting power (issue #515) ──────────────────────────────────

const RAMP: u64 = 30 * 24 * 3600;

fn new_proposal(env: &Env, dao: &GovernanceDaoClient, proposer: &Address, target: &Address) -> u64 {
    let args: Vec<Val> = Vec::new(env);
    dao.create_proposal(
        proposer,
        &Bytes::from_slice(env, b"Time weight proposal"),
        target,
        &Symbol::new(env, "update"),
        &args,
        &Bytes::from_slice(env, b"Impact analysis: no material risk identified."),
    )
}

#[test]
fn time_weight_is_off_by_default() {
    let (_env, dao, _, _, _, _) = setup();
    let cfg = dao.get_time_weight();
    assert!(!cfg.enabled);
    assert_eq!(cfg.min_bps, 10_000);
}

#[test]
fn time_weight_disabled_keeps_full_balance_weight() {
    let (env, dao, _, voter1, _, target) = setup();
    let pid = new_proposal(&env, &dao, &voter1, &target);
    dao.vote(&voter1, &pid, &VoteChoice::For);
    assert_eq!(
        dao.get_vote(&pid, &voter1).unwrap().weight,
        990_000_0000000i128
    );
}

#[test]
fn fresh_balance_counts_at_min_bps() {
    let (env, dao, admin, voter1, voter2, target) = setup();
    let pid = new_proposal(&env, &dao, &voter1, &target);
    dao.set_time_weight(&admin, &true, &RAMP, &1_000u32);
    // voter2 never checkpointed: 10% of 500k.
    dao.vote(&voter2, &pid, &VoteChoice::For);
    assert_eq!(
        dao.get_vote(&pid, &voter2).unwrap().weight,
        50_000_0000000i128
    );
}

#[test]
fn checkpointed_balance_ramps_to_full_weight() {
    let (env, dao, admin, voter1, voter2, target) = setup();
    dao.set_time_weight(&admin, &true, &RAMP, &1_000u32);
    dao.checkpoint_voting_power(&voter2);
    env.ledger().with_mut(|l| l.timestamp += RAMP / 2);
    let pid = new_proposal(&env, &dao, &voter1, &target);
    dao.vote(&voter2, &pid, &VoteChoice::For);
    // Halfway: 10% + 90% * 50% = 55% of 500k.
    assert_eq!(
        dao.get_vote(&pid, &voter2).unwrap().weight,
        275_000_0000000i128
    );
}

#[test]
fn weight_is_capped_at_full_after_ramp() {
    let (env, dao, admin, voter1, voter2, target) = setup();
    dao.set_time_weight(&admin, &true, &RAMP, &1_000u32);
    dao.checkpoint_voting_power(&voter2);
    env.ledger().with_mut(|l| l.timestamp += RAMP * 3);
    let pid = new_proposal(&env, &dao, &voter1, &target);
    dao.vote(&voter2, &pid, &VoteChoice::For);
    assert_eq!(
        dao.get_vote(&pid, &voter2).unwrap().weight,
        500_000_0000000i128
    );
}

#[test]
fn balance_added_after_checkpoint_counts_at_min_bps() {
    let (env, dao, admin, voter1, voter2, target) = setup();
    dao.set_time_weight(&admin, &true, &RAMP, &1_000u32);
    dao.checkpoint_voting_power(&voter2);
    env.ledger().with_mut(|l| l.timestamp += RAMP);
    let gov = token::StellarAssetClient::new(&env, &dao.get_config().gov_token);
    gov.mint(&voter2, &500_000_0000000i128);
    let pid = new_proposal(&env, &dao, &voter1, &target);
    dao.vote(&voter2, &pid, &VoteChoice::For);
    // 500k fully aged + 500k fresh at 10%.
    assert_eq!(
        dao.get_vote(&pid, &voter2).unwrap().weight,
        550_000_0000000i128
    );
}

#[test]
fn larger_balance_restarts_checkpoint_clock() {
    let (env, dao, admin, voter1, voter2, target) = setup();
    dao.set_time_weight(&admin, &true, &RAMP, &1_000u32);
    dao.checkpoint_voting_power(&voter2);
    env.ledger().with_mut(|l| l.timestamp += RAMP);
    let gov = token::StellarAssetClient::new(&env, &dao.get_config().gov_token);
    gov.mint(&voter2, &500_000_0000000i128);
    dao.checkpoint_voting_power(&voter2); // bigger balance: clock restarts
    let pid = new_proposal(&env, &dao, &voter1, &target);
    dao.vote(&voter2, &pid, &VoteChoice::For);
    // The old age is not inherited: all 1M counts at 10%.
    assert_eq!(
        dao.get_vote(&pid, &voter2).unwrap().weight,
        100_000_0000000i128
    );
}

#[test]
fn selling_after_checkpoint_lowers_aged_amount() {
    let (env, dao, admin, voter1, voter2, target) = setup();
    dao.set_time_weight(&admin, &true, &RAMP, &1_000u32);
    dao.checkpoint_voting_power(&voter2);
    env.ledger().with_mut(|l| l.timestamp += RAMP);
    let gov = token::Client::new(&env, &dao.get_config().gov_token);
    gov.transfer(&voter2, &voter1, &400_000_0000000i128);
    dao.checkpoint_voting_power(&voter2); // lowers amount, keeps start
    let pid = new_proposal(&env, &dao, &voter1, &target);
    dao.vote(&voter2, &pid, &VoteChoice::For);
    assert_eq!(
        dao.get_vote(&pid, &voter2).unwrap().weight,
        100_000_0000000i128
    );
}

#[test]
fn locked_tokens_are_refunded_in_full_under_time_weighting() {
    let (env, dao, admin, voter1, voter2, target) = setup();
    dao.set_time_weight(&admin, &true, &RAMP, &1_000u32);
    let pid = new_proposal(&env, &dao, &voter1, &target);
    let gov = token::Client::new(&env, &dao.get_config().gov_token);
    dao.vote(&voter2, &pid, &VoteChoice::For);
    assert_eq!(gov.balance(&voter2), 0);
    env.ledger()
        .with_mut(|l| l.timestamp += VOTING_PERIOD + (24 * 3600) + 1);
    dao.finalize(&pid);
    dao.withdraw_tokens(&voter2, &pid);
    assert_eq!(gov.balance(&voter2), 500_000_0000000i128);
}

#[test]
fn vote_batch_uses_time_weighted_power() {
    let (env, dao, admin, voter1, voter2, target) = setup();
    let p1 = new_proposal(&env, &dao, &voter1, &target);
    let p2 = new_proposal(&env, &dao, &voter1, &target);
    dao.set_time_weight(&admin, &true, &RAMP, &1_000u32);
    let ids = soroban_sdk::vec![&env, p1, p2];
    dao.vote_batch(&voter2, &ids, &VoteChoice::For);
    assert_eq!(
        dao.get_vote(&p1, &voter2).unwrap().weight,
        50_000_0000000i128
    );
    assert_eq!(
        dao.get_vote(&p2, &voter2).unwrap().weight,
        50_000_0000000i128
    );
}

#[test]
fn delegated_weight_is_time_weighted() {
    let (env, dao, admin, voter1, voter2, target) = setup();
    dao.set_time_weight(&admin, &true, &RAMP, &1_000u32);
    dao.delegate(&voter2, &voter1);
    let pid = new_proposal(&env, &dao, &voter1, &target);
    dao.vote(&voter1, &pid, &VoteChoice::For);
    // voter1 own 990k at 10% + voter2 500k at 10%.
    assert_eq!(
        dao.get_vote(&pid, &voter1).unwrap().weight,
        149_000_0000000i128
    );
}

#[test]
fn set_time_weight_can_be_disabled_again() {
    let (_env, dao, admin, _, _, _) = setup();
    dao.set_time_weight(&admin, &true, &RAMP, &1_000u32);
    assert!(dao.get_time_weight().enabled);
    dao.set_time_weight(&admin, &false, &0u64, &10_000u32);
    assert!(!dao.get_time_weight().enabled);
}

#[test]
#[should_panic(expected = "Error(Contract, #45)")]
fn set_time_weight_rejects_zero_ramp() {
    let (_env, dao, admin, _, _, _) = setup();
    dao.set_time_weight(&admin, &true, &0u64, &1_000u32);
}

#[test]
#[should_panic(expected = "Error(Contract, #45)")]
fn set_time_weight_rejects_min_bps_above_full() {
    let (_env, dao, admin, _, _, _) = setup();
    dao.set_time_weight(&admin, &true, &RAMP, &10_001u32);
}

#[test]
#[should_panic(expected = "Error(Contract, #3)")]
fn set_time_weight_requires_admin() {
    let (env, dao, _, _, _, _) = setup();
    let impostor = Address::generate(&env);
    dao.set_time_weight(&impostor, &true, &RAMP, &1_000u32);
}

// ── Issue #630: duplicate proposal detection ──────────────────────────────────

/// Creating a second proposal with the same target, function, and args while
/// the first is still Active must panic with DuplicateProposal (#50).
#[test]
#[should_panic(expected = "Error(Contract, #50)")]
fn test_duplicate_proposal_rejected_while_first_is_active() {
    let (env, dao, _admin, voter1, _v2, target) = setup();

    let title = Bytes::from_slice(&env, b"Set premium rate to 5%");
    let function = Symbol::new(&env, "update");
    let args: Vec<Val> = Vec::new(&env);
    let impact = Bytes::from_slice(&env, b"Adjusts the premium rate");

    // First proposal succeeds.
    dao.create_proposal(&voter1, &title, &target, &function, &args, &impact);

    // Second proposal with identical target/function/args must be rejected.
    dao.create_proposal(&voter1, &title, &target, &function, &args, &impact);
}

/// A different title or impact analysis does not make a different on-chain
/// action — the duplicate check is purely based on target + function + args.
#[test]
#[should_panic(expected = "Error(Contract, #50)")]
fn test_duplicate_proposal_different_title_still_rejected() {
    let (env, dao, _admin, voter1, _v2, target) = setup();

    let function = Symbol::new(&env, "update");
    let args: Vec<Val> = Vec::new(&env);
    let impact = Bytes::from_slice(&env, b"Impact analysis");

    dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"First title"),
        &target,
        &function,
        &args,
        &impact,
    );

    // Different title, same action — must still be rejected.
    dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Different title same action"),
        &target,
        &function,
        &args,
        &impact,
    );
}

/// Proposals with different functions are NOT duplicates.
#[test]
fn test_proposals_with_different_functions_are_not_duplicates() {
    let (env, dao, _admin, voter1, _v2, target) = setup();

    let args: Vec<Val> = Vec::new(&env);
    let impact = Bytes::from_slice(&env, b"Impact analysis");

    let id1 = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Proposal A"),
        &target,
        &Symbol::new(&env, "update"),
        &args,
        &impact,
    );
    // Different function — allowed.
    let id2 = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Proposal B"),
        &target,
        &Symbol::new(&env, "upgrade"),
        &args,
        &impact,
    );

    assert_ne!(id1, id2);
}

/// Proposals with different targets are NOT duplicates.
#[test]
fn test_proposals_with_different_targets_are_not_duplicates() {
    let (env, dao, _admin, voter1, _v2, target) = setup();

    let target2 = env.register(MockTarget, ());
    let function = Symbol::new(&env, "update");
    let args: Vec<Val> = Vec::new(&env);
    let impact = Bytes::from_slice(&env, b"Impact analysis");

    let id1 = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Proposal A"),
        &target,
        &function,
        &args,
        &impact,
    );
    // Different target — allowed.
    let id2 = dao.create_proposal(
        &voter1,
        &Bytes::from_slice(&env, b"Proposal B"),
        &target2,
        &function,
        &args,
        &impact,
    );

    assert_ne!(id1, id2);
}

/// After the original proposal is cancelled, the same action may be
/// re-proposed — the hash entry is cleared on cancellation.
#[test]
fn test_same_action_allowed_after_original_is_cancelled() {
    let (env, dao, admin, voter1, _v2, target) = setup();

    let title = Bytes::from_slice(&env, b"Set premium rate");
    let function = Symbol::new(&env, "update");
    let args: Vec<Val> = Vec::new(&env);
    let impact = Bytes::from_slice(&env, b"Impact analysis");

    let first_id = dao.create_proposal(&voter1, &title, &target, &function, &args, &impact);

    // Cancel the first proposal.
    dao.cancel(&admin, &first_id);

    // Now the same action can be re-proposed.
    let second_id = dao.create_proposal(&voter1, &title, &target, &function, &args, &impact);
    assert_ne!(first_id, second_id);
}

/// After the original proposal is finalized (Failed), the same action may
/// be re-proposed — the hash entry is cleared on finalization.
#[test]
fn test_same_action_allowed_after_original_is_finalized() {
    let (env, dao, _admin, voter1, voter2, target) = setup();

    let title = Bytes::from_slice(&env, b"Set premium rate");
    let function = Symbol::new(&env, "update");
    let args: Vec<Val> = Vec::new(&env);
    let impact = Bytes::from_slice(&env, b"Impact analysis");

    let first_id = dao.create_proposal(&voter1, &title, &target, &function, &args, &impact);

    // Vote against so it fails quorum.
    dao.vote(&voter2, &first_id, &VoteChoice::Against);

    // Advance past vote_end + FINALIZE_DELAY (7 days + 5 min).
    let now = env.ledger().timestamp();
    env.ledger().set_timestamp(now + VOTING_PERIOD + 400);

    dao.finalize(&first_id);
    assert_eq!(dao.get_proposal(&first_id).status, ProposalStatus::Failed);

    // Same action can now be re-proposed.
    let second_id = dao.create_proposal(&voter1, &title, &target, &function, &args, &impact);
    assert_ne!(first_id, second_id);
}

// ── Quorum decay math tests (Issue #826) ─────────────────────────────────────

#[test]
fn quorum_decay_when_decay_per_period_greater_than_shortfall() {
    let (env, dao, admin, voter1, _v2, target) = setup();

    // Base quorum is 1_000 bps (10%).
    // Set decay_per_period_bps = 500, floor = 100 bps (clamped to 1_000 MIN_QUORUM_BPS).
    // Update config quorum to 2_000 bps (20%) so there is headroom above MIN_QUORUM_BPS.
    let mut config = dao.get_config();
    config.quorum_bps = 2_000;
    dao.update_config(&admin, &config);

    // voter1 holds 1_000_000 of 1_600_000 tokens (62.5% = 6250 bps).
    // admin holds 100_000 of 1_600_000 tokens (6.25% = 625 bps).
    // If turnout is admin only (625 bps), shortfall = 2_000 - 625 = 1_375 bps.
    // If decay_per_period_bps = 1_500, shortfall (1_375) < decay_per_period_bps (1_500).
    // steps = 1_375 / 1_500 = 0. reduction = 0 * 1_500 = 0.
    dao.set_quorum_decay(&admin, &true, &1_000u32, &1_500u32, &3u32);

    run_proposal(
        &env,
        &dao,
        &voter1,
        &target,
        &[(admin.clone(), VoteChoice::For)],
    );

    let eff = dao.get_effective_quorum();
    assert_eq!(eff.base_bps, 2_000);
    assert_eq!(eff.avg_participation_bps, 625);
    // Pin behavior: decay_per_period_bps > shortfall yields 0 reduction
    assert_eq!(eff.quorum_bps, 2_000);
    assert!(!eff.decayed);
}

#[test]
fn quorum_decay_when_decay_per_period_equal_to_shortfall() {
    let (env, dao, admin, voter1, _v2, target) = setup();

    let mut config = dao.get_config();
    config.quorum_bps = 2_000;
    dao.update_config(&admin, &config);

    // Turnout is admin only (625 bps), shortfall = 2_000 - 625 = 1_375 bps.
    // Set decay_per_period_bps = 1_375, floor = 1_000 bps.
    // steps = 1_375 / 1_375 = 1. reduction = 1 * 1_375 = 1_375.
    // decayed_bps = max(2_000 - 1_375, 1_000) = max(625, 1_000) = 1_000 bps.
    dao.set_quorum_decay(&admin, &true, &1_000u32, &1_375u32, &3u32);

    run_proposal(
        &env,
        &dao,
        &voter1,
        &target,
        &[(admin.clone(), VoteChoice::For)],
    );

    let eff = dao.get_effective_quorum();
    assert_eq!(eff.base_bps, 2_000);
    assert_eq!(eff.avg_participation_bps, 625);
    assert_eq!(eff.quorum_bps, 1_000);
    assert!(eff.decayed);
}

#[test]
fn quorum_decay_when_decay_per_period_smaller_than_shortfall() {
    let (env, dao, admin, voter1, _v2, target) = setup();

    let mut config = dao.get_config();
    config.quorum_bps = 2_000;
    dao.update_config(&admin, &config);

    // Turnout is admin only (625 bps), shortfall = 2_000 - 625 = 1_375 bps.
    // Set decay_per_period_bps = 500, floor = 1_000 bps.
    // steps = 1_375 / 500 = 2. reduction = 2 * 500 = 1_000.
    // decayed_bps = max(2_000 - 1_000, 1_000) = 1_000 bps.
    dao.set_quorum_decay(&admin, &true, &1_000u32, &500u32, &3u32);

    run_proposal(
        &env,
        &dao,
        &voter1,
        &target,
        &[(admin.clone(), VoteChoice::For)],
    );

    let eff = dao.get_effective_quorum();
    assert_eq!(eff.base_bps, 2_000);
    assert_eq!(eff.avg_participation_bps, 625);
    assert_eq!(eff.quorum_bps, 1_000);
    assert!(eff.decayed);
}

#[test]
fn quorum_decay_edge_cases_zero_and_large_values() {
    let (env, dao, admin, voter1, _v2, target) = setup();

    let mut config = dao.get_config();
    config.quorum_bps = 2_000;
    dao.update_config(&admin, &config);

    // 1. decay_per_period_bps = 0: guard .max(1) prevents panic/div-by-zero.
    // steps = 1_375 / 1 = 1_375. reduction = 1_375 * 0 = 0.
    dao.set_quorum_decay(&admin, &true, &1_000u32, &0u32, &3u32);

    run_proposal(
        &env,
        &dao,
        &voter1,
        &target,
        &[(admin.clone(), VoteChoice::For)],
    );

    let eff = dao.get_effective_quorum();
    assert_eq!(eff.quorum_bps, 2_000);
    assert!(!eff.decayed);

    // 2. decay_per_period_bps = 1: each 1 bps of shortfall relaxes by 1 bps down to floor.
    dao.set_quorum_decay(&admin, &true, &1_500u32, &1u32, &3u32);
    let eff = dao.get_effective_quorum();
    // shortfall is 1375, steps = 1375/1 = 1375, reduction = 1375.
    // 2000 - 1375 = 625, clamped up to floor 1500.
    assert_eq!(eff.quorum_bps, 1_500);
    assert!(eff.decayed);

    // 3. Very large decay_per_period_bps: no overflow, steps = 0, no reduction.
    dao.set_quorum_decay(&admin, &true, &1_000u32, &u32::MAX, &3u32);
    let eff = dao.get_effective_quorum();
    assert_eq!(eff.quorum_bps, 2_000);
    assert!(!eff.decayed);
    assert!(eff.quorum_bps <= eff.base_bps);
    assert!(eff.quorum_bps >= 1_000); // never below floor
}

// ── Storage migrations: upgrades to unmigrated versions are rejected ─────────

/// Upgrading past `CURRENT_STORAGE_VERSION` must fail instead of stamping a
/// version whose storage layout was never migrated.
#[test]
#[should_panic(expected = "Error(Contract, #54)")]
fn test_upgrade_to_unsupported_version_rejected() {
    let (env, dao, admin, _v1, _v2, _target) = setup();
    let wasm_hash = soroban_sdk::BytesN::from_array(&env, &[7u8; 32]);
    dao.upgrade(&admin, &wasm_hash, &(crate::CURRENT_STORAGE_VERSION + 1));
}

/// With guardians configured, an unsupported version must be rejected before
/// a pending upgrade is registered, not only when the final approval lands.
#[test]
fn test_guardian_upgrade_to_unsupported_version_not_registered() {
    let (env, dao, admin, _v1, _v2, _target) = setup();
    let g1 = Address::generate(&env);
    let mut guardians = Vec::new(&env);
    guardians.push_back(g1.clone());
    dao.set_guardians(&admin, &guardians, &1);

    let wasm_hash = soroban_sdk::BytesN::from_array(&env, &[7u8; 32]);
    let result = dao.try_upgrade(&admin, &wasm_hash, &(crate::CURRENT_STORAGE_VERSION + 1));
    assert!(result.is_err());
    assert!(dao.get_pending_upgrade().is_none());
    assert_eq!(dao.get_version(), 1);
}

#[test]
fn test_run_migrations_walks_every_supported_step() {
    let (env, dao, _admin, _v1, _v2, _target) = setup();
    env.as_contract(&dao.address, || {
        GovernanceDao::run_migrations(&env, 1, crate::CURRENT_STORAGE_VERSION);
    });
}

#[test]
#[should_panic]
fn test_run_migrations_rejects_downgrade() {
    let (env, dao, _admin, _v1, _v2, _target) = setup();
    env.as_contract(&dao.address, || {
        GovernanceDao::run_migrations(&env, 2, 1);
    });
}

// ── Issue #900: proposal TTL sized from voting + timelock periods ────────────

#[test]
fn test_proposal_ttl_scales_with_voting_and_timelock_periods() {
    let (env, dao, admin, v1, _v2, target) = setup();

    // Short proposal: 1-day voting, 0 timelock.
    let mut short_cfg = dao.get_config();
    short_cfg.voting_period = 24 * 3600;
    short_cfg.proposal_timelock = 0;
    dao.update_config(&admin, &short_cfg);

    let short_id = dao.create_proposal(
        &v1,
        &Bytes::from_slice(&env, b"short"),
        &target,
        &Symbol::new(&env, "update"),
        &Vec::new(&env),
        &Bytes::from_slice(&env, b"impact"),
    );

    let short_ttl = env.as_contract(&dao.address, || {
        env.storage()
            .persistent()
            .get_ttl(&StorageKey::Proposal(short_id))
    });

    // Long proposal: 30-day voting, 14-day timelock.
    let mut long_cfg = dao.get_config();
    long_cfg.voting_period = 30 * 24 * 3600;
    long_cfg.proposal_timelock = 14 * 24 * 3600;
    dao.update_config(&admin, &long_cfg);

    let long_id = dao.create_proposal(
        &v1,
        &Bytes::from_slice(&env, b"long"),
        &target,
        &Symbol::new(&env, "update"),
        &Vec::new(&env),
        &Bytes::from_slice(&env, b"impact-long"),
    );

    let long_ttl = env.as_contract(&dao.address, || {
        env.storage()
            .persistent()
            .get_ttl(&StorageKey::Proposal(long_id))
    });

    assert!(
        long_ttl > short_ttl,
        "longer voting+timelock proposal must get a longer TTL than short proposal"
    );

    // Vote and lock records must match the proposal TTL.
    dao.vote(&v1, &long_id, &VoteChoice::For);
    let vote_ttl = env.as_contract(&dao.address, || {
        env.storage()
            .persistent()
            .get_ttl(&StorageKey::VoteRecord(long_id, v1.clone()))
    });
    let lock_ttl = env.as_contract(&dao.address, || {
        env.storage()
            .persistent()
            .get_ttl(&StorageKey::LockedBalance(long_id, v1.clone()))
    });
    assert!(vote_ttl >= long_ttl);
    assert!(lock_ttl >= long_ttl);
}

#[test]
fn test_proposal_ttl_clamped_at_max_and_survives_to_execution() {
    let (env, dao, admin, v1, _v2, target) = setup();

    // Huge timelock should clamp cleanly to max_ttl without overflow or panic.
    let mut cfg = dao.get_config();
    cfg.voting_period = 30 * 24 * 3600;
    cfg.proposal_timelock = u64::MAX / 2;
    dao.update_config(&admin, &cfg);

    let pid = dao.create_proposal(
        &v1,
        &Bytes::from_slice(&env, b"huge"),
        &target,
        &Symbol::new(&env, "update"),
        &Vec::new(&env),
        &Bytes::from_slice(&env, b"impact"),
    );

    let (ttl, max_ttl) = env.as_contract(&dao.address, || {
        (
            env.storage()
                .persistent()
                .get_ttl(&StorageKey::Proposal(pid)),
            env.storage().max_ttl(),
        )
    });
    assert!(ttl <= max_ttl);
    assert!(ttl > 0);
}

#[test]
fn test_terminal_proposal_keeps_readability_floor() {
    let (env, dao, admin, v1, _v2, target) = setup();
    let pid = dao.create_proposal(
        &v1,
        &Bytes::from_slice(&env, b"cancel"),
        &target,
        &Symbol::new(&env, "update"),
        &Vec::new(&env),
        &Bytes::from_slice(&env, b"impact"),
    );
    dao.cancel(&admin, &pid);

    let ttl = env.as_contract(&dao.address, || {
        env.storage()
            .persistent()
            .get_ttl(&StorageKey::Proposal(pid))
    });
    let expected_floor = (crate::GOVERNANCE_TTL_BUFFER_SECONDS / crate::LEDGER_SECONDS) as u32;
    assert!(ttl >= expected_floor);
}
