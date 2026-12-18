# Contract security controls

## Policy buyer role separation

The configured admin, oracle, oracle guardian, and claims processor cannot buy
policies. The admin controls product configuration, the oracle and guardian
influence settlement data, and the claims processor evaluates claims; keeping
these addresses out of the buyer role reduces self-dealing risk. Guardian and
claims-processor checks apply once those roles are configured. Any future role
that can influence product or claim settlement must also be excluded from
policy purchases.

## Policy cancellation refunds

Cancellation within `COOLING_OFF_REFUND_SECONDS` (10 minutes after purchase)
returns the full premium. Later cancellation refunds the unearned pro-rata
premium. Refunds use the payment token configured on the policy's product.
Only Active policies may be cancelled; a policy already marked Claimed cannot
be cancelled.

## Policy oracle changes

Oracle rotation is a three-step operation. The admin calls
`propose_oracle_change`, the independently configured oracle guardian calls
`approve_oracle_change`, and the admin calls `execute_oracle_change` after the
48-hour review period. A pending proposal cannot be replaced, an unapproved
proposal cannot execute, and changing the guardian does not bypass the delay.

## Immutable policy trigger terms

There is no `update_product` entry point: product trigger terms cannot be
changed after creation. `buy_policy` also copies the oracle data type,
threshold, and comparison into each policy, and claim evaluation uses those
policy snapshots. To offer different trigger terms, create a successor product;
existing policies keep their original trigger configuration.

The policy engine's claims-processor address is also one-time configuration.
Set it to the deployed claims processor; it cannot later be reassigned through
`set_claims_processor`.

## Keeper registry cap

The claims processor allows at most 50 registered keepers. Removing a keeper
frees a slot. When upgrading a deployment that predates the bounded registry,
the admin must call `migrate_keeper_registry` with the legacy keepers to retain
their authority; omitted legacy keepers are disabled. The import is limited to
the same 50-keeper cap.

## Claims processor guardian multisig

The admin bootstraps the initial guardian set with `set_guardians`. Each
non-empty set must have a threshold from 1 through the set size, and duplicate
guardian addresses are rejected. After bootstrap, `set_guardians` only proposes
a replacement; the currently configured threshold must approve it through
`approve_guardian_config` before it takes effect. An active guardian set cannot
be cleared or disabled by setting its threshold to zero. The initial
admin-controlled bootstrap is the only configuration change that does not
require approval from an existing set. `guardian_config_proposed` and
`guardian_config_approved` report the change and approval progress;
`guardians_updated` is emitted only when the change takes effect.

## Upgrade and admin-transfer controls across contracts

claims-processor, policy-engine, risk-pool and oracle-verifier share one
pattern, checked by a single suite that runs against all four:
`contracts/claims-processor/tests/upgrade_guardian_suite.rs`.

- With a guardian threshold of 0, the admin upgrades alone. Otherwise
  `upgrade` only records a proposal, and the WASM is replaced when the
  threshold is reached through `approve_upgrade`.
- `propose_new_admin` follows the same rule through `approve_admin_change`.
  The 48-hour `ADMIN_TRANSFER_TIMELOCK` (defined once, in `parashield-common`)
  starts when the transfer is armed: at the proposal without guardians, or at
  the final approval with them.
- A guardian can approve once. A pending admin change cannot be replaced, only
  withdrawn with `cancel_pending_admin_change`.

The contracts still differ in how the guardian set itself is protected:

| Contract | What the admin can do alone after guardians are configured |
|---|---|
| claims-processor | Lower the threshold to 1 with `set_guardian_threshold`. Replacing the set needs guardian approval. |
| risk-pool | Add guardians or set any threshold, including 0, with `set_guardians`. Removing a guardian needs guardian approval. |
| policy-engine | Replace or clear the set with `set_guardians`. |
| oracle-verifier | Replace or clear the set with `set_guardians`. |

Until these are aligned, the guardian multisig does not fully protect against
a compromised admin key: the admin can first weaken the guardian set and then
upgrade or transfer.

## Policy expiration event

When the authorized claims processor expires a policy, PolicyEngine emits the
`policy_expired` event with a `PolicyExpired` payload containing `policy_id`
(`u128`) and `timestamp` (`u64`, the current ledger timestamp).

## Boundary and authorization notes

- Policy purchases on the same `(buyer, oracle_key)` are blocked while the
  24-hour cooling-off window is open; a purchase at exactly 24 hours is
  eligible again (issue #1012).
- Oracle submissions reject zero confidence, and aggregation applies the
  configured minimum confidence threshold before a reading can satisfy a
  trigger (issue #1011).
- `claim_payout` is permissionless by design, while `claim_payout_to` checks
  that the requested recipient is the recorded claimant (issue #1010).
- Policy-engine admin transfers can be cancelled during the pending window via
  `cancel_admin_transfer`, clearing pending state before another proposal is
  accepted (issue #1009).

## Claims processor authorization matrix

"Signature" means the named address must authorize the call
(`require_auth`). A keeper is an address the admin registered with
`add_keeper`; the admin is not a keeper unless registered. Functions marked
"Pausable" fail with `Paused` while the contract is paused.

### Settlement

| Function | Who can call | Signature | Pausable |
|---|---|---|---|
| `process_claim`, `batch_process_claims`, `batch_process_claims_overrides` | Keeper | Keeper | Yes |
| `process_multi_reading_claim` | Keeper | Keeper | Yes |
| `auto_process`, `batch_auto_process` | Keeper | Keeper | Yes |
| `schedule_installments` | Keeper | Keeper | Yes |
| `claim_installment` | Claimant of the claim | Claimant | Yes |
| `claim_payout`, `claim_payout_to`, `claim_payout_with_token` | Anyone | None | Yes |

`process_claim` and `auto_process` have the same auth model. They differ in
input: `process_claim` evaluates a claim that was already submitted, while
`auto_process` takes a policy ID and needs no earlier `submit_claim`.

The `claim_payout*` functions are permissionless by design. The amount and
recipient were fixed at approval, so a caller can only trigger a transfer that
is already due.

In `process_multi_reading_claim` the keeper supplies the oracle queries, and
the contract does not check them against the product's trigger. Keepers are
therefore trusted to choose the outcome of claims they settle this way.

### Claims and disputes

| Function | Who can call | Signature | Pausable |
|---|---|---|---|
| `submit_claim`, `submit_claim_with_ref`, `submit_claim_with_type`, `batch_submit_claims` | Policyholder; the admin is refused | Claimant | Yes |
| `submit_claim_evidence` | Claimant of the claim | Claimant | Yes |
| `dispute_claim` | Claimant or policyholder | Caller | Yes |
| `escalate_claim` | Anyone, once the claim passes the escalation threshold | Caller | Yes |
| `resolve_dispute` | Admin | Admin | Yes |
| `reject_claim` | Admin | Admin | No |
| `verify_claimant_identity` | Admin or authorized attester | Caller | No |

### Oracle checks

| Function | Who can call | Signature | Pausable |
|---|---|---|---|
| `batch_verify_oracle_readings`, `verify_readings_individual` | Anyone | None | No |

These are not read-only. Each reading updates the contributing oracles'
reputation in oracle-verifier, using the tolerance the caller passed in.

### Administration

| Function | Who can call | Signature | Pausable |
|---|---|---|---|
| `initialize` | Anyone, once; the named admin must sign | Admin | No |
| `add_keeper`, `remove_keeper`, `register_claim_type` | Admin | Admin | No |
| `pause`, `resume` | Admin | Admin | No |
| `set_dispute_window`, `set_dispute_deadline`, `set_claim_deadline`, `set_payout_delay`, `set_escalation_threshold`, `set_category_escalation`, `set_fraud_config` | Admin | Admin | No |
| `require_identity_for_category`, `remove_identity_requirement`, `add_authorized_attester`, `remove_authorized_attester` | Admin | Admin | No |
| `upgrade`, `cancel_pending_upgrade`, `propose_new_admin`, `cancel_pending_admin_change`, `set_guardians`, `set_guardian_threshold` | Admin | Admin | No |
| `approve_upgrade`, `approve_admin_change`, `approve_guardian_config` | Guardian | Guardian | No |
| `accept_admin` | Proposed admin, after the timelock | Proposed admin | No |

All `get_*`, `is_*` and `count_*` functions are read-only and open to anyone.

## Claim dispute windows

The claims processor defaults to a seven-day dispute window. The admin may set
the window from one hour (`MIN_DISPUTE_WINDOW`) through 30 days
(`MAX_DISPUTE_WINDOW`), inclusive. Zero is invalid because it would remove a
claimant's opportunity to dispute a rejected or partially paid claim. Pending
claims remain disputable because no decision timestamp exists yet.

## LP NFT ID space

LP NFT IDs are sequential nonzero `u64` values. Minting the final representable
ID fails with `Error::Overflow`; the counter never wraps to zero or overwrites
an earlier NFT. In practice this makes exhaustion theoretical while keeping
the terminal behavior explicit and safe.

## Fraud detection

The claims processor can run an optional, additive rule-based fraud detector
on every `submit_claim` / `batch_submit_claims` call. It is off until the
admin calls `set_fraud_config` with a `FraudConfig`. There is no call to
remove the configuration afterward, so once set, every submission is scored;
setting `fraud_threshold_score` to `0` effectively disables flagging again,
since a claim can only be treated as fraudulent when the threshold is
nonzero.

Each submission is scored against up to three independent rules. A rule only
contributes if its own fields are nonzero, so any subset can be disabled by
zeroing its score or window:

- **Rate (`rate_score`)** — fires when the claimant's previous submission was
  less than `rate_window_secs` ago. Never fires on a claimant's first-ever
  claim, since there is no prior submission to compare against.
- **Burst (`burst_score`)** — fires when this submission would be the
  `burst_count`-th inside the current `burst_window_secs` bucket. The bucket
  resets once `burst_window_secs` elapses since it started; otherwise each
  submission inside the window extends the running count.
- **Coverage anomaly (`coverage_score`)** — fires when `coverage_amount`
  exceeds `coverage_anomaly_multiplier` times the claimant's highest prior
  `coverage_amount`. Never fires on a first-ever claim, since there is no
  prior coverage to compare against.

Rules are additive: every rule that fires adds its score, so a submission
that is both a rapid resubmission *and* a coverage anomaly accumulates both
`rate_score` and `coverage_score`. The claim is treated as fraudulent when
the summed score is at or above `fraud_threshold_score` (capped at 100 by
`set_fraud_config`).

`claimant_history` (last submission time, burst bucket, highest coverage
seen, total submissions) is updated *before* the fraud check runs on every
submission attempt, blocked or not — otherwise a claimant could spam
blocked submissions without ever moving their own rate/burst counters.

### `Block` vs `FlagOnly`

`FraudConfig.mode` decides what happens once the threshold is met:

- **`Block`** (default, safest) — the call panics with `FraudSuspected`
  before any claim state is written. The claimant's history still reflects
  the attempt; nothing else about the world changes.
- **`FlagOnly`** — the claim is admitted normally into the pending queue.
  A `FraudRecord` is persisted and a `FraudFlagged` event is emitted so an
  admin can review and act on the claim later, without blocking a possibly
  legitimate claimant.

### Tuning for different risk profiles

- A low-friction product (fast, low-value payouts) favors a higher
  `fraud_threshold_score` and/or `FlagOnly`, so occasional false positives
  from legitimate repeat claimants don't block them outright.
- A high-value product favors a lower threshold and `Block`, accepting more
  manual-review friction in exchange for stopping a suspected-fraudulent
  claim before any processing state exists for it.
- Setting any rule's score or window to `0` disables that rule without
  affecting the others, so a profile can run with only coverage-anomaly
  detection, only rate limiting, or any other combination.

## Governance delegation

Delegation is deliberately one hop. Self-delegation, delegation to an account
that has delegated onward, and delegation by an account that already receives
delegations are rejected. A proposed edge that points back to its delegator is
identified specifically as `CircularDelegation`, so no cycle can enter the
stored delegation graph or be traversed while calculating voting weight.
