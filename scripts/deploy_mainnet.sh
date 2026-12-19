#!/usr/bin/env bash
# deploy_mainnet.sh — Production deployment with safety checks.
#
# DANGER: This script targets Stellar Mainnet (Pubnet).
# Ensure you have thoroughly tested on Testnet before running.
#
# Prerequisites:
#   - stellar CLI installed
#   - DEPLOYER_SECRET set to a key NAME (not the secret key itself)
#     Generate one with: stellar keys generate deployer --network mainnet
#   - All contracts passing `make test` and `make lint`
#
# Usage:
#   ./scripts/deploy_mainnet.sh --dry-run   # test, build, print the plan, stop
#   ./scripts/deploy_mainnet.sh             # same, then confirm and deploy
#
# Contract IDs are derived from the deployer address and a fixed salt, so the
# plan shows the exact ID of every contract before anything is uploaded.
# To deploy a second, independent set from the same deployer, set
# DEPLOY_SALT_LABEL to a new value.

set -euo pipefail

usage() {
  cat <<'USAGE'
Usage: deploy_mainnet.sh [--dry-run] [--help]

  --dry-run   Run tests, build, and print the deployment plan (WASM hashes and
              contract IDs). Submits no transaction and writes no state.
  --help      Show this message.

Environment:
  DEPLOYER_SECRET     Key NAME of the deployer (required)
  GOV_TOKEN_ADDRESS   Governance token; DAO initialization is skipped if unset
  DAO_ADMIN_ADDRESS   DAO admin (default: the deployer)
  DEPLOY_SALT_LABEL   Changes the derived contract IDs (default: v1)
USAGE
}

DRY_RUN=false
while [[ $# -gt 0 ]]; do
  case "$1" in
    --dry-run) DRY_RUN=true ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown argument: $1" >&2; usage >&2; exit 2 ;;
  esac
  shift
done

NETWORK="mainnet"
RPC="https://soroban-mainnet.stellar.org"
PASSPHRASE="Public Global Stellar Network ; September 2015"
SOURCE="${DEPLOYER_SECRET:-}"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
WASM_DIR="$ROOT/contracts/target/wasm32v1-none/release"
STATE_FILE="$ROOT/scripts/.deploy-mainnet-state"
SALT_LABEL="${DEPLOY_SALT_LABEL:-v1}"
CONTRACTS=(
  parashield-oracle-verifier
  parashield-policy-engine
  parashield-claims-processor
  parashield-risk-pool
  parashield-governance-dao
)

# Logs go to stderr: deploy_contract's stdout is captured as the contract ID.
log()  { echo "[mainnet-deploy] $*" >&2; }
die()  { echo "[mainnet-deploy] FATAL: $*" >&2; exit 1; }

# ── Preflight ─────────────────────────────────────────────────────────────────

if [[ -z "$SOURCE" ]]; then
  die "DEPLOYER_SECRET is not set. Set it to a key NAME (e.g., 'deployer'), not the secret key itself."
fi
for tool in stellar cargo sha256sum; do
  command -v "$tool" >/dev/null 2>&1 || die "$tool not found in PATH."
done
DEPLOYER_ADDR=$(stellar keys address "$SOURCE") || die "Could not resolve the deployer key."

# ── Build ─────────────────────────────────────────────────────────────────────

log "Running tests..."
cd "$ROOT/contracts"
if ! cargo test --quiet 2>&1 | tail -5; then
  die "Tests failed"
fi
log "Tests passed."

log "Building optimized WASM..."
cargo build --target wasm32v1-none --release --quiet
log "Build complete."

state_get() { grep "^$1=" "$STATE_FILE" 2>/dev/null | cut -d= -f2- || true; }
state_set() {
  grep -v "^$1=" "$STATE_FILE" 2>/dev/null > "$STATE_FILE.tmp" || true
  echo "$1=$2" >> "$STATE_FILE.tmp"
  mv "$STATE_FILE.tmp" "$STATE_FILE"
}

wasm_path() { echo "$WASM_DIR/${1//-/_}.wasm"; }
sha256_of() { sha256sum | cut -d' ' -f1; }
salt_for()  { printf '%s' "parashield:$SALT_LABEL:$1" | sha256_of; }

# ID the contract will have once deployed. Computed locally, nothing is sent.
predict_id() {
  stellar contract id wasm \
    --salt "$(salt_for "$1")" \
    --source-account "$DEPLOYER_ADDR" \
    --rpc-url "$RPC" \
    --network-passphrase "$PASSPHRASE"
}

deploy_contract() {
  local name="$1"
  local wasm; wasm=$(wasm_path "$name")
  local existing; existing=$(state_get "$name")
  if [[ -n "$existing" ]]; then
    log "$name already deployed at $existing — skipping."
    echo "$existing"; return
  fi
  local expected addr
  # Explicit checks: `set -e` does not apply inside $(deploy_contract ...).
  expected=$(predict_id "$name") || die "Could not derive the contract ID for $name"
  log "Deploying $name to Mainnet..."
  addr=$(stellar contract deploy \
    --wasm "$wasm" \
    --salt "$(salt_for "$name")" \
    --source "$SOURCE" \
    --network "$NETWORK" \
    --rpc-url "$RPC" \
    --network-passphrase "$PASSPHRASE") || die "Deploying $name failed"
  state_set "$name" "$addr"
  [[ "$addr" == "$expected" ]] || die "$name deployed at $addr, but the plan said $expected. Stopping."
  log "$name → $addr"
  echo "$addr"
}

# ── Plan ──────────────────────────────────────────────────────────────────────

echo ""
echo "╔══════════════════════════════════════════════════════════════╗"
echo "║      PARASHIELD MAINNET DEPLOYMENT — THIS IS IRREVERSIBLE    ║"
echo "╚══════════════════════════════════════════════════════════════╝"
echo ""
echo "Network:   $NETWORK"
echo "RPC:       $RPC"
echo "Deployer:  $DEPLOYER_ADDR"
echo "Commit:    $(git -C "$ROOT" describe --always --dirty 2>/dev/null || echo unknown)"
echo ""
for name in "${CONTRACTS[@]}"; do
  wasm=$(wasm_path "$name")
  [[ -f "$wasm" ]] || die "WASM not found: $wasm"
  existing=$(state_get "$name")
  if [[ -n "$existing" ]]; then
    id="$existing"; action="skip (already deployed)"
  else
    id=$(predict_id "$name"); action="deploy"
  fi
  hash=$(sha256_of < "$wasm")
  echo "$name"
  echo "  action:      $action"
  echo "  contract ID: $id"
  echo "  WASM sha256: $hash"
done
echo ""
if [[ -n "${GOV_TOKEN_ADDRESS:-}" ]]; then
  echo "DAO init:  yes (gov token $GOV_TOKEN_ADDRESS, admin ${DAO_ADMIN_ADDRESS:-$DEPLOYER_ADDR})"
else
  echo "DAO init:  skipped (GOV_TOKEN_ADDRESS not set)"
fi
echo ""

if [[ "$DRY_RUN" == true ]]; then
  log "Dry run complete. Nothing was submitted."
  exit 0
fi

# ── Confirm ───────────────────────────────────────────────────────────────────

CONFIRM="" FINAL=""
read -r -p "Have you tested all contracts on Testnet? (yes/no): " CONFIRM || true
[[ "$CONFIRM" == "yes" ]] || die "Aborted."

read -r -p "Type 'DEPLOY MAINNET' to deploy the contracts above: " FINAL || true
[[ "$FINAL" == "DEPLOY MAINNET" ]] || die "Aborted."

touch "$STATE_FILE"

# ── Deploy ────────────────────────────────────────────────────────────────────

ORACLE_ID=$(deploy_contract "parashield-oracle-verifier")
POLICY_ID=$(deploy_contract "parashield-policy-engine")
CLAIMS_ID=$(deploy_contract "parashield-claims-processor")
POOL_ID=$(deploy_contract "parashield-risk-pool")
DAO_ID=$(deploy_contract "parashield-governance-dao")

for id_var in ORACLE_ID POLICY_ID CLAIMS_ID POOL_ID DAO_ID; do
  [[ -n "${!id_var}" ]] || die "$id_var is empty; deployment did not return a contract ID."
done

# ── Initialize Governance DAO ─────────────────────────────────────────────────

log "Initializing Governance DAO..."

# TODO: Replace these placeholder values with actual governance configuration
# GOV_TOKEN_ADDRESS: deployed governance token contract address
# ADMIN_ADDRESS: DAO administrator address (can be same as deployer or multisig)
# These should be set via environment variables before running this script

if [[ -z "${GOV_TOKEN_ADDRESS:-}" ]]; then
  log "WARNING: GOV_TOKEN_ADDRESS not set. Skipping DAO initialization."
  log "The DAO contract is deployed but not initialized."
  log "Run the following command manually to initialize:"
  log "  stellar contract invoke --id $DAO_ID \\"
  log "    --source \$DEPLOYER_SECRET \\"
  log "    --network mainnet \\"
  log "    -- initialize \\"
  log "      --admin <ADMIN_ADDRESS> \\"
  log "      --config '{\"gov_token\": \"<GOV_TOKEN_ADDRESS>\", \"proposal_threshold\": \"1000000000\", \"total_supply\": \"100000000000000\", \"quorum_bps\": 1000, \"majority_bps\": 5100, \"voting_period\": 604800, \"proposal_timelock\": 172800, \"discussion_period\": 86400, \"vote_weight_cap\": 0}'"
else
  # Default DAO configuration values (adjust as needed):
  # - proposal_threshold: 1,000 tokens (1000000000 stroops with 7 decimals)
  # - total_supply: 100M tokens (100000000000000 stroops)
  # - quorum_bps: 1000 = 10% of total supply must vote
  # - majority_bps: 5100 = 51% of votes must be FOR
  # - voting_period: 604800 seconds = 7 days
  # - proposal_timelock: 172800 seconds = 2 days
  # - discussion_period: 86400 seconds = 1 day
  # - vote_weight_cap: 0 = no cap (adjust to prevent whale dominance)
  
  ADMIN_ADDR="${DAO_ADMIN_ADDRESS:-$DEPLOYER_ADDR}"
  
  stellar contract invoke \
    --id "$DAO_ID" \
    --source "$SOURCE" \
    --network "$NETWORK" \
    --rpc-url "$RPC" \
    --network-passphrase "$PASSPHRASE" \
    -- initialize \
      --admin "$ADMIN_ADDR" \
      --config "{\"gov_token\": \"$GOV_TOKEN_ADDRESS\", \"proposal_threshold\": \"1000000000\", \"total_supply\": \"100000000000000\", \"quorum_bps\": 1000, \"majority_bps\": 5100, \"voting_period\": 604800, \"proposal_timelock\": 172800, \"discussion_period\": 86400, \"vote_weight_cap\": 0}" \
    2>&1 | tail -5 >&2
  
  log "Governance DAO initialized."
fi

log ""
log "=== Mainnet deployment complete ==="
log "Oracle Verifier:  $ORACLE_ID"
log "Policy Engine:    $POLICY_ID"
log "Claims Processor: $CLAIMS_ID"
log "Risk Pool:        $POOL_ID"
log "Governance DAO:   $DAO_ID"
log ""
log "State saved to: $STATE_FILE"
log "IMPORTANT: Back up $STATE_FILE — it contains the only record of contract IDs."
