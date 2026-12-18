# Claim deadline and policy expiry

This note documents how the claim submission window in `claims-processor` interacts
with `expire_policy` in `policy-engine` (#965). It describes current behaviour; it does
not change it.

## The two clocks

- **Claim window.** `submit_claim` accepts a claim while
  `now <= policy.end_time + claim_deadline`. `claim_deadline` defaults to
  `DEFAULT_CLAIM_DEADLINE = 30 days` and is admin-configurable up to a ceiling.
- **Policy status.** `expire_policy` (callable only by the claims processor) sets
  `PolicyStatus::Expired`. Nothing in the policy engine does this automatically; it
  runs when the claims processor or an off-chain expiry job calls it.

## What happens to a late claim

`submit_claim` reads the policy status before it checks the window:

1. `Cancelled` is rejected.
2. Anything other than `Active` is rejected. An `Expired` policy is refused even if the
   claim is still inside `end_time + claim_deadline`.
3. Only then is the time window checked.

So the claim window only protects claims while the policy is still `Active`.

## The race

If `expire_policy` runs before a claimant files, the claim is refused even though the
contractual claim window is still open. Concretely, with the default 30 days:

| Time                      | Status  | Claim accepted? |
|---------------------------|---------|-----------------|
| before `end_time`         | Active  | yes (if trigger met) |
| `end_time` to `+30 days`  | Active  | yes |
| `end_time` to `+30 days`, after `expire_policy` | Expired | no |
| after `end_time + 30 days`| either  | no |

Any expiry job that runs at `end_time` therefore removes the claim window for every
policy, not only the ones whose claim window has closed.

## Operational guidance

- Do not run `expire_policy` for a policy until `end_time + claim_deadline` has passed.
  Any expiry job should use that value as its cutoff.
- The policy engine has no reopen path for an expired policy (none found in
  `policy-engine/src/lib.rs`). Treat an early expiry as a loss of that policy's claim
  window.
- Changing `claim_deadline` does not affect policies already expired.

## Open decisions

The issue proposed either blocking `expire_policy` while the claim window is open, or
allowing a reopen. Both change contract behaviour and need a product decision; neither
is implemented here.
