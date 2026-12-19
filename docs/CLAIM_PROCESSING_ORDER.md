# Claim Processing Order (FIFO, No Priority Lane)

This document explains the order in which the Claims Processor settles claims
(`#1035`). Operators and keepers need to know this order because it decides
which claims use the limited batch and oracle-call budget first.

## `batch_auto_process` — FIFO by submission time

`batch_auto_process(keeper, limit)` processes pending claims in
**First-In-First-Out (FIFO)** order:

1. It reads the `PendingClaims` queue, which is maintained in submission order.
2. When `limit == 1`, it processes the queue head directly without sorting,
   so the oldest queued claim goes first.
3. When `limit > 1`, it loads each claim's `submitted_at` timestamp and sorts
   the queue by `submitted_at` ascending: oldest claims first.
4. Ties are broken by `claim_id` ascending. Claims submitted in the same
   ledger share a `submitted_at`, and `claim_id` comes from a monotonic
   counter, so the result is a total order that matches submission order.
5. It writes the sorted queue back to storage, then processes the first
   `min(limit, MAX_BATCH_SIZE)` claims in that order.

Important rules:

- There is **no priority lane**. Any keeper, admin, or premium caller goes
  through the same FIFO order.
- `limit` is clamped to `MAX_BATCH_SIZE` (`50`). A larger `limit` is not an
  error. Call the function again to process the next slice of the queue.
- Each claim runs in its own sub-invocation. If one claim fails (for example,
  stale oracle data or a coverage mismatch), the batch skips that claim and
  continues with the rest. Failed claims stay pending for a later attempt.
- Claims that are no longer `Pending` are skipped without using a
  sub-invocation.

## `batch_process_claims` — caller-supplied order

`batch_process_claims(keeper, claim_ids, partial_payout_bps)` does **not**
sort. It processes the IDs in the exact order the caller passes them, up to
`MAX_BATCH_SIZE`. A keeper that wants a different order for a specific batch
can build `claim_ids` in that order. This is explicit caller ordering, not a
protocol-level priority system. `batch_process_claims_overrides` works the
same way for its `(claim_id, Option<bps>)` list.

## `auto_process` — single claim

`auto_process(keeper, policy_id, partial_payout_bps)` handles one policy and
does not touch queue order. It is limited by the per-policy cooldown
(`AutoProcessCooldown`, default 300 seconds).

## Operator guidance

- Expect older claims to settle first in every `batch_auto_process` call.
- To drain a large queue, call `batch_auto_process` repeatedly with
  `limit = MAX_BATCH_SIZE` until it returns fewer than `limit` results.
- Do not rely on queue position for time-sensitive claims; use
  `batch_process_claims` with an explicit ID list when order must be chosen
  for that transaction.
