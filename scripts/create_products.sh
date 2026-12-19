#!/usr/bin/env bash
# create_products.sh — Seed the four Parashield insurance products.
#
# Usage:
#   POLICY_ENGINE_ID=<contract_id> USDC_TOKEN=<usdc_address> NETWORK=testnet ./scripts/create_products.sh
#
# Prerequisites:
#   - stellar CLI installed and configured
#   - Policy Engine contract initialized
#   - SOURCE key must be the admin key used in initialize()
#   - USDC_TOKEN must be set to the token contract address expected for premium payments
#
# Test Coverage:
#   The JSON parameters in this script are validated against CreateProductParams
#   in contracts/policy-engine/src/test_create_products_json.rs. If the struct
#   changes but this script is not updated, the test will fail at build time.

set -euo pipefail

POLICY_ID="${POLICY_ENGINE_ID:-}"
USDC_TOKEN="${USDC_TOKEN:-}"
NETWORK="${NETWORK:-testnet}"
SOURCE="${SOURCE:-deployer}"

[[ -n "$POLICY_ID" ]] || { echo "Error: POLICY_ENGINE_ID not set" >&2; exit 1; }
[[ -n "$USDC_TOKEN" ]] || { echo "Error: USDC_TOKEN not set" >&2; exit 1; }

# Require jq for parameter validation.
command -v jq >/dev/null 2>&1 || { echo "Error: jq is required but not installed." >&2; exit 1; }

# Validate a single product JSON blob before it reaches stellar contract invoke.
# Checks:
#   premium_rate_bps  — 1..10000 (Parashield caps partial payouts at 10 000 bps)
#   coverage_min      — positive integer
#   coverage_max      — > coverage_min
#   max_duration_days — 1..3650 (matches policy-engine validation in lib.rs)
validate_product_json() {
  local label="$1"
  local json="$2"

  local premium coverage_min coverage_max max_days
  premium=$(echo "$json" | jq -r '.premium_rate_bps // empty')
  coverage_min=$(echo "$json" | jq -r '.coverage_min // empty')
  coverage_max=$(echo "$json" | jq -r '.coverage_max // empty')
  max_days=$(echo "$json" | jq -r '.max_duration_days // empty')

  for field in premium coverage_min coverage_max max_days; do
    [[ -n "${!field}" ]] || { echo "Error [$label]: missing field '$field'" >&2; exit 1; }
  done

  if (( premium < 1 || premium > 10000 )); then
    echo "Error [$label]: premium_rate_bps=$premium is out of range 1..10000" >&2; exit 1
  fi
  if (( coverage_min < 1 )); then
    echo "Error [$label]: coverage_min=$coverage_min must be positive" >&2; exit 1
  fi
  if (( coverage_max <= coverage_min )); then
    echo "Error [$label]: coverage_max=$coverage_max must be greater than coverage_min=$coverage_min" >&2; exit 1
  fi
  if (( max_days < 1 || max_days > 3650 )); then
    echo "Error [$label]: max_duration_days=$max_days is out of range 1..3650" >&2; exit 1
  fi
}

log() { echo "[create-products] $*"; }

invoke() {
  stellar contract invoke \
    --id "$POLICY_ID" \
    --source "$SOURCE" \
    --network "$NETWORK" \
    -- "$@"
}

ADMIN_ADDR=$(stellar keys address "$SOURCE")

# ── Product 1: Crop Drought Insurance ─────────────────────────────────────────
CROP_PARAMS='{
  "name": "Crop_Drought_Insurance",
  "category": "crop",
  "oracle_key": "kis2606",
  "expected_token": "'"$USDC_TOKEN"'",
  "trigger_type": "Threshold",
  "oracle_data_type": "weather",
  "premium_rate_bps": 300,
  "coverage_min": 1000000000,
  "coverage_max": 100000000000,
  "max_duration_days": 180,
  "trigger_threshold": 500000000,
  "trigger_comparison": "LessThan"
}'
validate_product_json "Crop Drought Insurance" "$CROP_PARAMS"
log "Creating: Crop Drought Insurance"
invoke create_product --admin "$ADMIN_ADDR" --params "$CROP_PARAMS"

# ── Product 2: Flight Delay Insurance ────────────────────────────────────────
FLIGHT_PARAMS='{
  "name": "Flight_Delay_Insurance",
  "category": "flight",
  "oracle_key": "flt001",
  "expected_token": "'"$USDC_TOKEN"'",
  "trigger_type": "Binary",
  "oracle_data_type": "flight",
  "premium_rate_bps": 150,
  "coverage_min": 100000000,
  "coverage_max": 10000000000,
  "max_duration_days": 2,
  "trigger_threshold": 1200000000,
  "trigger_comparison": "GreaterThan"
}'
validate_product_json "Flight Delay Insurance" "$FLIGHT_PARAMS"
log "Creating: Flight Delay Insurance"
invoke create_product --admin "$ADMIN_ADDR" --params "$FLIGHT_PARAMS"

# ── Product 3: DeFi Protocol Hack Insurance ───────────────────────────────────
DEFI_PARAMS='{
  "name": "DeFi_Hack_Insurance",
  "category": "defi",
  "oracle_key": "defi001",
  "expected_token": "'"$USDC_TOKEN"'",
  "trigger_type": "Parametric",
  "oracle_data_type": "onchain",
  "premium_rate_bps": 500,
  "coverage_min": 10000000000,
  "coverage_max": 1000000000000,
  "max_duration_days": 365,
  "trigger_threshold": 500000000,
  "trigger_comparison": "GreaterThan"
}'
validate_product_json "DeFi Hack Insurance" "$DEFI_PARAMS"
log "Creating: DeFi Protocol Hack Insurance"
invoke create_product --admin "$ADMIN_ADDR" --params "$DEFI_PARAMS"

# ── Product 4: Natural Disaster Insurance ────────────────────────────────────
DISASTER_PARAMS='{
  "name": "Natural_Disaster_Insurance",
  "category": "disaster",
  "oracle_key": "dis001",
  "expected_token": "'"$USDC_TOKEN"'",
  "trigger_type": "Threshold",
  "oracle_data_type": "disaster",
  "premium_rate_bps": 200,
  "coverage_min": 5000000000,
  "coverage_max": 500000000000,
  "max_duration_days": 365,
  "trigger_threshold": 60000000,
  "trigger_comparison": "GreaterThan"
}'
validate_product_json "Natural Disaster Insurance" "$DISASTER_PARAMS"
log "Creating: Natural Disaster Insurance"
invoke create_product --admin "$ADMIN_ADDR" --params "$DISASTER_PARAMS"

log ""
log "=== 4 products created successfully ==="
log "Verify with:"
log "  stellar contract invoke --id $POLICY_ID --network $NETWORK -- get_active_products"
