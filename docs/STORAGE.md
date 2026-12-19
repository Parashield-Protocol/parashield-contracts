# Storage TTL and Storage Rent

This document explains how long Parashield persistent storage entries live and
who pays for their storage rent (`#1036`).

## Constants

Defined once in `contracts/parashield-common/src/lib.rs`:

| Constant | Value | Approximate time |
|---|---|---|
| `TTL_THRESHOLD` | `518_400` ledgers | ~30 days at 5 s per ledger |
| `TTL_EXTEND_TO` | `6_312_000` ledgers | ~1 year at 5 s per ledger |

## How extension works

Contracts write persistent entries (claims, policies, products, oracle
submissions, keepers, stakes, and similar records) and then call
`env.storage().persistent().extend_ttl(key, TTL_THRESHOLD, TTL_EXTEND_TO)`.

On Soroban:

- When a persistent entry has less than `TTL_THRESHOLD` ledgers remaining, the
  next write extends it to `TTL_EXTEND_TO` (about one year).
- The entry is only extended when the contract touches it. An entry that is
  never written or extended again can expire after its TTL runs out.
- Instance storage is separate and does not use these per-entry calls.

## Who pays the rent?

**The contract pays persistent storage rent, not the user.**

In Soroban, storage rent for persistent entries is charged to the contract's
own balance when the contract calls `extend_ttl`. Users pay the normal
transaction fee for their call, but they do **not** need to top up or manage
storage rent for individual entries.

This means:

- **Users:** no separate storage top-up is required. Calling a contract
  function normally is enough.
- **Contract operators/admins:** each deployed contract must hold enough XLM
  (or the network's native rent asset) to pay rent for the entries it extends.
  If a contract cannot pay, `extend_ttl` fails and the transaction reverts.
- **Deployers:** fund each contract's balance at deployment, and monitor it as
  the number of live policies, claims, and oracle entries grows.

## Operational checklist

1. Keep a positive balance on every deployed contract account.
2. Monitor contract balance against the number of persistent entries, because
   rent grows with storage use and the number of extensions.
3. Top up the contract balance before it runs low. Do not ask users to pay
   per-entry storage rent.
4. Remember that an entry not touched for longer than its remaining TTL can be
   archived or expire. Read paths that expect the entry will panic with the
   contract's missing-record error until it is restored.
5. Some claims use a 365-day retention target (`CLAIM_RETENTION_SECONDS`,
   capped to the network maximum TTL at call time). This matches the
   `TTL_EXTEND_TO` horizon closely; the contract still pays that rent.
