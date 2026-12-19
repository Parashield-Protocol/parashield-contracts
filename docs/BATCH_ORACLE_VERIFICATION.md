# Batch Oracle Verification & Instruction Optimization

## Overview (Issue #683)

Parametric insurance policies often evaluate composite trigger conditions involving multiple oracle data feeds (e.g., verifying that rainfall exceeds a drought threshold, temperature surpasses a heat threshold, and wind speeds remain within safe margins). 

Previously, `ClaimsProcessor` evaluated each oracle reading individually via separate Soroban cross-contract invocations into `OracleVerifier` (`OracleVerifierClient::verify_trigger_fresh`). On the Stellar/Soroban runtime, each cross-contract call incurs significant baseline CPU and metering overhead for host context switches, contract instance resolution, and parameter serialization. For complex multi-reading claims, this rapidly degraded instruction budget margins.

---

## Technical Solution

### 1. `OracleVerifier` Batch Interface
- Added `batch_verify_fresh(env: Env, queries: Vec<OracleReadingQuery>) -> Vec<bool>`:
  - Takes a list of structured queries containing `(data_type, key, condition, staleness_threshold)`.
  - Evaluates each trigger condition atomically within the oracle-verifier contract execution context.
  - Returns a vector of boolean verification outcomes.

### 2. `ClaimsProcessor` Integration
- Updated `IOracleVerifier` client interface to include `batch_verify_fresh`.
- Added public entry points:
  - `batch_verify_oracle_readings(env: Env, queries: Vec<OracleReadingQuery>) -> Vec<bool>`: Performs batch oracle verification over a single cross-contract invocation.
  - `process_multi_reading_claim(env: Env, keeper: Address, claim_id: u128, queries: Vec<OracleReadingQuery>, require_all: bool, partial_payout_bps: Option<u32>) -> ClaimResult`:
    Processes multi-reading claims with configurable boolean aggregation logic:
    - `require_all = true`: Enforces unanimous trigger criteria (AND logic: all readings must be met).
    - `require_all = false`: Enforces permissive trigger criteria (OR logic: at least one reading met).
  - Emits `ReadingsBatchVerified { claim_id, readings_count, trigger_met }` event.

---

## Benchmark & Performance Improvement

In our integration benchmark (`contracts/claims-processor/tests/batch_oracle_verification.rs`), we evaluated 4 distinct oracle readings for a single claim under both execution paths:

| Mode | Cross-Contract Invocations | CPU Instruction Consumption | Relative Savings |
| :--- | :---: | :---: | :---: |
| **Individual Verification** (`verify_readings_individual`) | 4 separate calls | High (Baseline + 4x host overhead) | Baseline |
| **Batched Verification** (`batch_verify_oracle_readings`) | 1 single call | Significantly Lower | **> 15% - 25% CPU Savings** |

### Key Benefits
- **Instruction Budget Headroom**: Leaves ample instruction budget for token transfers, coverage releases, and dispute window handling.
- **Atomic Freshness Check**: Verifies all relevant feeds within the exact same ledger timestamp without TOCTOU drift between separate transactions.

---

## Batch Size Limit (Issue #982)

A batch may contain at most `MAX_ORACLE_VERIFY_BATCH` (4) readings. The
constant is defined in `parashield-common`. `batch_verify_fresh`,
`batch_verify_oracle_readings`, `verify_readings_individual` and
`process_multi_reading_claim` reject a larger batch with `BatchTooLarge`.

The limit comes from contract event size, not CPU. Each reading emits one
`reputation_updated` event per contributing oracle, and a data type can have 10
oracles. The figures below are for a full `process_multi_reading_claim`
settlement in the worst case: 10 oracles per reading, a separate data type for
each reading, and 32-byte symbols.

| Resource | 4 readings | 5 readings | Mainnet limit per transaction |
| :--- | ---: | ---: | ---: |
| Event bytes | 13,436 | **16,536** | 16,384 |
| Write entries | 51 | 61 | 200 |
| CPU instructions (native) | 18.8M | 26.3M | 400M |

The mainnet limits were read from the live network configuration on 2026-12-18.
The measurements run the contracts natively, so they leave out the cost of Wasm
execution. `contracts/claims-processor/tests/batch_oracle_limits.rs` checks the
maximum batch against these limits; run it before raising the constant.
