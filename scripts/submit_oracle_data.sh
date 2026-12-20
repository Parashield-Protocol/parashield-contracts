#!/usr/bin/env bash
# submit_oracle_data.sh — Submit a data point to the OracleVerifier contract.
#
# Usage (key name):
#   ORACLE_VERIFIER_ID=<id> ORACLE_KEY=<stellar-key-name> \
#   DATA_TYPE=weather KEY=kis2606 VALUE=30000000 CONFIDENCE=92 \
#   NETWORK=testnet \
#     ./scripts/submit_oracle_data.sh
#
# Usage (environment secret — never pass SKEY on the command line):
#   ORACLE_VERIFIER_ID=<id> SKEY=<S...> ORACLE_ADDR=<G...> \
#   DATA_TYPE=weather KEY=kis2606 VALUE=30000000 CONFIDENCE=92 \
#   NETWORK=testnet \
#     ./scripts/submit_oracle_data.sh
#
# VALUE is in 7-decimal fixed point: 30000000 = 30.0000000 mm rainfall

set -euo pipefail
# Never allow shell tracing (xtrace) to echo SKEY or STELLAR_SECRET_KEY.
set +x

ORACLE_VERIFIER_ID="${ORACLE_VERIFIER_ID:-}"
ORACLE_KEY="${ORACLE_KEY:-oracle}"
ORACLE_ADDR="${ORACLE_ADDR:-}"
DATA_TYPE="${DATA_TYPE:-weather}"
KEY="${KEY:-}"
VALUE="${VALUE:-}"
CONFIDENCE="${CONFIDENCE:-80}"
NETWORK="${NETWORK:-testnet}"

[[ -n "$ORACLE_VERIFIER_ID" ]] || { echo "Error: ORACLE_VERIFIER_ID not set" >&2; exit 1; }
[[ -n "$KEY"   ]] || { echo "Error: KEY not set (e.g. kis2606)" >&2; exit 1; }
[[ -n "$VALUE" ]] || { echo "Error: VALUE not set (7-decimal stroops)" >&2; exit 1; }

# Refuse raw Stellar secret keys in ORACLE_KEY so they never appear in CLI args.
if [[ "$ORACLE_KEY" =~ ^S[A-Z0-9]{55}$ ]]; then
  echo "Error: ORACLE_KEY must be a key name, not a secret key; pass secret keys via SKEY or STELLAR_SECRET_KEY" >&2
  exit 1
fi

# Pass secrets via STELLAR_SECRET_KEY in the environment rather than CLI args.
USE_ENV_SECRET=0
if [[ -n "${SKEY:-}" ]]; then
  export STELLAR_SECRET_KEY="$SKEY"
  unset SKEY
  USE_ENV_SECRET=1
elif [[ -n "${STELLAR_SECRET_KEY:-}" ]]; then
  export STELLAR_SECRET_KEY
  USE_ENV_SECRET=1
fi

format_decimal() {
  local val="$1"
  if command -v awk >/dev/null 2>&1; then
    awk -v v="$val" 'BEGIN { gsub(/"/, "", v); printf "%.7f", v / 10000000 }'
  elif command -v python3 >/dev/null 2>&1; then
    python3 -c "import sys; v=sys.argv[1].strip('\"'); print(f'{float(v) / 10000000:.7f}')" "$val"
  elif command -v bc >/dev/null 2>&1; then
    echo "scale=7; $val / 10000000" | bc
  else
    echo "Error: decimal formatting requires awk, python3, or bc" >&2
    exit 1
  fi
}

if [[ -z "$ORACLE_ADDR" ]]; then
  if [[ "$USE_ENV_SECRET" -eq 1 ]]; then
    ORACLE_ADDR="$(stellar keys address 2>/dev/null || true)"
  else
    ORACLE_ADDR="$(stellar keys address "$ORACLE_KEY")"
  fi
fi
[[ -n "$ORACLE_ADDR" ]] || { echo "Error: ORACLE_ADDR could not be resolved; set ORACLE_ADDR when using SKEY" >&2; exit 1; }

TIMESTAMP="$(date +%s)"

log() { echo "[oracle-submit] $*"; }

log "Submitting oracle data:"
log "  Contract:   $ORACLE_VERIFIER_ID"
log "  Oracle:     $ORACLE_ADDR"
log "  Data type:  $DATA_TYPE"
log "  Key:        $KEY"
log "  Value:      $VALUE (= $(format_decimal "$VALUE"))"
log "  Confidence: $CONFIDENCE / 100"
log "  Timestamp:  $TIMESTAMP ($(date -r "$TIMESTAMP" 2>/dev/null || date -d "@$TIMESTAMP"))"
log "  Network:    $NETWORK"

INVOKE_ARGS=(
  --id "$ORACLE_VERIFIER_ID"
  --network "$NETWORK"
)
if [[ "$USE_ENV_SECRET" -eq 0 ]]; then
  INVOKE_ARGS+=(--source "$ORACLE_KEY")
fi

stellar contract invoke \
  "${INVOKE_ARGS[@]}" \
  -- submit_data \
  --oracle "$ORACLE_ADDR" \
  --data_type "$DATA_TYPE" \
  --key "$KEY" \
  --value "$VALUE" \
  --confidence "$CONFIDENCE" \
  --timestamp "$TIMESTAMP"

log ""
log "Data submitted successfully."
