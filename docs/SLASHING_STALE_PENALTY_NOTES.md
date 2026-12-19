# Oracle Stale Penalty Implementation Alignment (#1025)

In `contracts/oracle-verifier/src/lib.rs`:
- When `StaleThreshold == 0`, stale penalties are disabled while `get_stale_count` telemetry continues to increment.
- When `StaleThreshold > 0` and an oracle's stale count reaches `StaleThreshold`, `apply_penalty_internal` deducts `StaleSlashAmount` and `StaleReputationPenalty`.
- The per-oracle stale counter resets to `0` (one-shot per window) and emits `stale_penalty_applied`.
