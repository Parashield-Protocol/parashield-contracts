# Contract error-code namespaces

Soroban contract error numbers are scoped to the contract that emitted them.
Clients must therefore handle an error as the pair `(contract, code)` rather
than treating a numeric discriminant as globally unique.

| Contract | Namespace key |
| --- | --- |
| `policy-engine` | `policy-engine:<code>` |
| `claims-processor` | `claims-processor:<code>` |
| `oracle-verifier` | `oracle-verifier:<code>` |
| `risk-pool` | `risk-pool:<code>` |
| `governance-dao` | `governance-dao:<code>` |

When adding an error, keep its discriminant stable inside its contract and
update that contract's public error documentation. Do not reuse a code for a
different meaning, and do not infer the meaning of a code without the contract
namespace. This keeps off-chain clients safe when multiple contract errors are
returned by one transaction.

The policy-engine also removes terminal policies from the per-user active
index, and the claims processor persists a `FraudRecord` in `FlagOnly` mode;
those lifecycle guarantees should be preserved when extending either flow.
