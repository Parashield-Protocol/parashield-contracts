# Oracle Key Format Reference

Two contracts handle oracle keys, with different types:

| Contract | Type | Limit |
|---|---|---|
| oracle-verifier (`submit_data` and every other `key`) | `String` | 1–64 bytes |
| policy-engine (`oracle_key` on products and policies) | `Symbol` | 3–9 alphanumeric characters |

The claims-processor converts a policy's `Symbol` to a `String` with the same
text before querying the oracle-verifier. A policy therefore settles only against
readings submitted under its exact `oracle_key`, such as `kis2606`. Longer keys
like `rainfall:-0.0917,34.7680:2026-06` can be submitted and read, but no policy
can reference them while the policy-engine limit stands.

## Encoding `key` for `submit_data`

Encode `data_type` as a `Symbol` and `key` as a **`String`**:

```ts
nativeToScVal(reading.dataType, { type: 'symbol' }),
nativeToScVal(reading.key,      { type: 'string' }), // not 'symbol'
```

A `Symbol` allows only `[A-Za-z0-9_]` and 32 characters, so it cannot carry `:`,
`,`, `.` or `-`. The two types are not interchangeable: the contract rejects a
`Symbol` key even when its text would be valid (#992).

## Short Key Convention (policy-engine)

```
<type><location><period>
```

| Component  | Chars | Example           |
|------------|-------|-------------------|
| type       | 1–2   | `r` (rainfall)    |
| location   | 3–5   | `kis` (Kisumu)    |
| period     | 4     | `2606` (Jun 2026) |

## Registered Keys

### Weather

| Key       | Description                            | Unit       |
|-----------|----------------------------------------|------------|
| `kis2606` | Kisumu rainfall, June 2026             | mm × 10⁷   |
| `nbi2606` | Nairobi temperature, June 2026         | °C × 10⁷   |
| `msa2607` | Mombasa wind speed, July 2026          | km/h × 10⁷ |

### Flight

| Key       | Description                    | Unit              |
|-----------|--------------------------------|-------------------|
| `kq1002606` | Kenya Airways KQ100 Jun 2026 | delay_min × 10⁷   |
| `et3002606` | Ethiopian Airlines Jun 2026  | delay_min × 10⁷   |

### On-chain (DeFi)

| Key       | Description                        | Unit              |
|-----------|------------------------------------|-------------------|
| `aavetvl` | Aave protocol TVL drop %           | % × 10⁷ (0-100)  |
| `comptvl` | Compound protocol TVL drop %       | % × 10⁷ (0-100)  |

### Disaster

| Key       | Description              | Unit                   |
|-----------|--------------------------|------------------------|
| `nbi2606` | Nairobi seismic data     | Richter × 10⁷          |
| `msa2606` | Mombasa flood level      | meters × 10⁷           |

## Adding a New Key

1. Choose a key of at most 9 characters that encodes type + location + period.
2. Register a corresponding oracle node with `add_oracle`.
3. Document it in this file and in `ARCHITECTURE.md § Oracle Key Table`.
4. Update the frontend `src/lib/constants.ts` oracle key registry.
