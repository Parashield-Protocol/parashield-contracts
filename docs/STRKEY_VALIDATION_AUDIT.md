# StrKey Validation Audit Note (#1028)

`claims-processor::is_well_formed_strkey` checks length (56 bytes), version byte (`G` or `C`), and base32 alphabet characters. It intentionally omits CRC16 checksum verification because:
- Every `Address` passed to `validate_stellar_address` enters through the Soroban host, which guarantees canonical StrKey encoding.
- No code path in `claims-processor` constructs an `Address` from raw untrusted strings without host validation.
