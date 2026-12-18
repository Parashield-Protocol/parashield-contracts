# Security Policy

## Reporting a Vulnerability

**Do not open a public GitHub issue for security vulnerabilities.**

Email: security@parashield.xyz  
PGP:   Available on request.

We aim to respond within 48 hours and will coordinate a disclosure timeline with you.

## Scope

- Oracle manipulation (false triggers, timestamp injection)
- Reentrancy or double-spend in claim settlement
- Admin key compromise / privilege escalation
- LP fund drainage via share arithmetic edge cases
- Governance proposal execution bypasses

## Out of Scope

- Stellar network-level issues
- Social engineering attacks
- Theoretical issues without a working PoC
- Issues in third-party dependencies not controllable by this codebase

## Bug Bounty

Critical vulnerabilities may be eligible for a bounty.
Details announced at launch.


## Supported Versions

| Version | Supported          |
|---------|--------------------|
| v2.x    | :white_check_mark: |
| v1.x    | :x:                |

## Key Compromise Runbook

For operators. Use it when a privileged key is leaked, lost, or signs something
nobody on the team authorized. If unsure, treat the key as compromised.

| Compromised key | Go to | Takes effect |
|---|---|---|
| Admin (any contract) | [Admin](#admin-key) | 48 hours after the transfer is armed |
| Guardian | [Guardian](#guardian-key) | Immediately, or after guardian approvals |
| Oracle guardian (policy-engine) | [Oracle guardian](#oracle-guardian-key) | Immediately |
| Keeper | [Keeper](#keeper-key) | Immediately |
| Oracle operator | [Oracle operator](#oracle-operator-key) | Immediately |

All calls below use this form, signed by the role named in the step:

```bash
stellar contract invoke --id "$CONTRACT_ID" --source "$SIGNER" --network mainnet \
  -- <function> --<argument> <value>
```

### First response (every case)

1. Open a private incident channel and name one person in charge. Do not
   discuss the incident publicly until the key is rotated.
2. Generate the replacement key on a clean device, preferably a hardware
   wallet or multisig. Never reuse the compromised machine or seed phrase.
3. Pause what the key can affect. All pauses need the admin key.

   | Contract | Call | What it stops |
   |---|---|---|
   | claims-processor | `pause(admin)` | Claim submission, processing and disputes |
   | policy-engine | `emergency_pause(admin)` | Policy purchases and transfers. Payouts requested by the claims-processor continue, so pause that contract too |
   | risk-pool | `pause(admin)` | Deposits, `withdraw` and `request_exit` |
   | oracle-verifier | `pause_data_type(admin, data_type)` | Submissions and trigger checks for one data type; call it for each type |
   | governance-dao | none | Stop individual proposals with `cancel(admin, proposal_id)` or, as a guardian, `veto_proposal(guardian, proposal_id, reason)`. Both work only before voting closes |

4. Save the transaction history of the compromised address and the contract
   events from the last known-good date onward.

### Admin key

The attacker holds the same key you do and can undo a pause, so speed matters.
Each contract stores its own admin: repeat these steps on claims-processor,
policy-engine, risk-pool and oracle-verifier.

1. **Look for hostile changes** and cancel them with the current admin key:

   | Check | Cancel with |
   |---|---|
   | `get_pending_upgrade` (all contracts) | `cancel_pending_upgrade` |
   | `get_pending_admin_since` is not `0` (a transfer is armed) | policy-engine only: `cancel_admin_transfer`. See the warning below |
   | `propose_new_admin` calls still waiting for guardians | `cancel_pending_admin_change` |
   | `admin_withdrawal_scheduled` event (risk-pool, 7-day delay) | `cancel_admin_withdrawal` |
   | `get_pending_parameter_change` (risk-pool, 2-day delay) | `cancel_parameter_change` |
   | `get_pending_guardian_removal` (risk-pool) | `cancel_pending_guardian_removal` |
   | `get_guardians` and `get_guardian_threshold` differ from your records | Restore them, see [Guardian](#guardian-key) |

2. **Start the transfer** with `propose_new_admin(admin, new_admin)`. Do this
   at once: only one transfer can be pending, so yours also blocks the
   attacker's.
3. **Collect approvals.** If the guardian threshold is above 0, that many
   guardians call `approve_admin_change(guardian, new_admin)`. Guardians must
   check `new_admin` over a second channel before signing.
4. **Wait 48 hours.** The timelock starts at the proposal when there are no
   guardians, or at the final approval when there are. Until it ends, watch
   for new events from the old key and repeat step 1 as needed.
5. **Finish** by calling `accept_admin(admin)` with the *new* key, then confirm
   that `get_admin` returns the new address.
6. Review what the old key changed: guardians, keepers, attesters, oracles,
   products, `set_claims_processor`, and premium split. Then resume each
   contract.

> **Warning: hostile transfer already armed.** On claims-processor, risk-pool
> and oracle-verifier an armed transfer cannot be cancelled or replaced. The
> only remedy is to `upgrade` to a WASM that clears it before the 48 hours
> end. Keep guardians configured on every contract: with a threshold above 0,
> the transfer cannot be armed without their approval.

> **governance-dao has no admin transfer.** Replacing its admin takes an
> `upgrade` that adds one, or a redeployment. Until then, use guardian vetoes
> against hostile proposals. Guardians must also refuse to approve any upgrade
> they cannot verify.

If the admin key is lost but not leaked, there is no recovery path: the current
admin must sign the proposal. Keep the admin a multisig.

### Guardian key

One guardian cannot act alone while the threshold is 2 or more. Rotate anyway,
because the remaining safety margin is smaller.

1. Cancel every pending upgrade and admin change the compromised guardian
   approved, then propose it again. Approvals already recorded still count
   after that guardian is removed.
2. Replace the guardian on each contract:

   | Contract | Steps |
   |---|---|
   | claims-processor | Admin calls `set_guardians` with the new set. Current guardians call `approve_guardian_config` until the current threshold is met |
   | risk-pool | Admin calls `set_guardians` with the full old set plus the replacement, then `propose_remove_guardian`. The other guardians call `approve_remove_guardian` until the threshold is met. At least 2 guardians must remain |
   | policy-engine, oracle-verifier, governance-dao | Admin calls `set_guardians` with the new set. It applies immediately |

3. Confirm with `get_guardians` and `get_guardian_threshold`. Check that the
   threshold was not lowered.

If compromised guardians reach the threshold, treat it as an admin compromise
as well.

### Oracle guardian key

This is the single address in policy-engine that approves oracle contract
changes. It is separate from the guardian set above.

1. Admin calls `set_oracle_guardian(admin, guardian)` with the new address. It
   must differ from the admin.
2. Call `get_pending_oracle_change`. If a hostile change is pending, **do not
   call `execute_oracle_change`**. An approval already given stays valid after
   the guardian is replaced, and there is no cancel call. The change needs the
   admin to execute it, so it is harmless while the admin key is safe, but it
   blocks new oracle changes until policy-engine is upgraded.
3. If the admin key is compromised too, the change can be executed 48 hours
   after it was proposed. Finish the [admin](#admin-key) steps first.

### Keeper key

A keeper can settle claims, so a stolen key can trigger payouts.

1. Admin calls `claims-processor.pause(admin)`.
2. Admin calls `remove_keeper(admin, keeper)`. Confirm that `is_keeper(keeper)`
   returns `false`.
3. Review every claim the old keeper processed since the last known-good date.
4. Admin calls `add_keeper(admin, keeper)` with the new address, and the keeper
   service switches to the new key.
5. Admin calls `claims-processor.resume(admin)`.

For a compromised identity attester, use `remove_authorized_attester` and
`add_authorized_attester` in the same way.

### Oracle operator key

A stolen oracle key can submit false readings that trigger or block payouts.
Registrations are per data type, so repeat for every type the oracle serves.

1. Admin calls `oracle-verifier.pause_data_type(admin, data_type)`, and pauses
   claims-processor if any false reading may already be in use.
2. Admin calls `remove_oracle(admin, oracle, data_type)`. Its earlier readings
   no longer count in aggregation.
3. Protect the stake. Removal keeps it in the contract, and the stolen key can
   request a withdrawal that unlocks after the challenge period (7 days by
   default). Check `get_stake_withdrawal_request` and decide within that time
   whether to call `slash_oracle`.
4. If a key's data cannot be trusted at all, call
   `invalidate_data(admin, data_type, key)`. This deletes the readings of
   **every** oracle for that key, so honest oracles must submit again.
5. Admin calls `add_oracle(admin, oracle, data_type, weight)` with the
   replacement, which must be a contract address (`C...`).
6. Check that enough oracles remain for `get_min_oracle_count` and
   `get_data_type_min_oracle_count`, then call
   `resume_data_type(admin, data_type)` and resume claims-processor.

### Afterwards

- [ ] Every contract the old key had a role on has been checked
- [ ] The old key is removed from CI, servers, and local key stores
- [ ] All pauses have been lifted
- [ ] Affected users and LPs have been told what happened and what changed
- [ ] A post-mortem is written, and this runbook is corrected where it fell short

See [docs/SECURITY_CONTROLS.md](docs/SECURITY_CONTROLS.md) for the approval and
timelock rules behind these steps.
