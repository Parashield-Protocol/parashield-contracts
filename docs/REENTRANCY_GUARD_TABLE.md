# Reentrancy Guarded Entry Points (#1026)

| Function | External Call / Asset Interaction | Guard Mechanism |
|---|---|---|
| `deposit` | Token transfer in from LP | `ReentrancyGuard::enter` + CEI |
| `withdraw` | Token transfer out to LP | `ReentrancyGuard::enter` + CEI |
| `claim_exit` | Token transfer out for queued exit | `ReentrancyGuard::enter` + CEI |
| `process_expired_exits` | Batch exit payouts | `ReentrancyGuard::enter` + CEI |
| `emergency_withdraw` | Emergency token transfer out | `ReentrancyGuard::enter` + CEI |
| `receive_premium` | Incoming premium transfer | `ReentrancyGuard::enter` + CEI |
| `send_premium_to_treasury` | Outgoing transfer to treasury | `ReentrancyGuard::enter` + CEI |
| `send_premium_to_backstop` | Outgoing transfer to backstop | `ReentrancyGuard::enter` + CEI |
| `claim_yield` | Outgoing yield transfer | `ReentrancyGuard::enter` + CEI |
| `execute_admin_withdrawal` | Timelocked admin token transfer | `ReentrancyGuard::enter` + CEI |
| `send_premium_to_reinsurer` | Outgoing transfer to reinsurer | `ReentrancyGuard::enter` + CEI |
| `request_reinsurance_recovery` | Cross-contract recovery call | `ReentrancyGuard::enter` + CEI |
| `request_exit` | Pool share lock / queue mutation | `ReentrancyGuard::enter` |
| `cancel_exit` | Pool share unlock / queue removal | `ReentrancyGuard::enter` |
