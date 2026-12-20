#!/usr/bin/env bash
# test_oracle_scripts.sh — Stubbed CLI regression tests for register_oracle.sh (#1043)
# and submit_oracle_data.sh (#1044).

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

STUB_BIN="$TMP_DIR/bin"
mkdir -p "$STUB_BIN"
CALL_LOG="$TMP_DIR/stellar_calls.log"

cat > "$STUB_BIN/stellar" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
echo "CALL:$*" >> "$STUB_CALL_LOG"
if [[ "${1:-}" == "keys" && "${2:-}" == "address" ]]; then
  echo "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF"
  exit 0
fi
if [[ "${STUB_FAIL:-0}" == "1" ]]; then
  echo "simulated stellar failure" >&2
  exit 1
fi
echo "ok"
EOF
chmod +x "$STUB_BIN/stellar"

export PATH="$STUB_BIN:$PATH"
export STUB_CALL_LOG="$CALL_LOG"

pass=0
fail=0

assert_eq() {
  local expected="$1"
  local actual="$2"
  local msg="$3"
  if [[ "$expected" == "$actual" ]]; then
    pass=$((pass + 1))
  else
    echo "FAIL: $msg (expected='$expected', actual='$actual')" >&2
    fail=$((fail + 1))
  fi
}

assert_not_contains() {
  local needle="$1"
  local haystack="$2"
  local msg="$3"
  if [[ "$haystack" == *"$needle"* ]]; then
    echo "FAIL: $msg (found forbidden substring)" >&2
    fail=$((fail + 1))
  else
    pass=$((pass + 1))
  fi
}

# ── #1043: register_oracle.sh key format validation ──────────────────────────

run_register() {
  local key="$1"
  : > "$CALL_LOG"
  set +e
  ORACLE_VERIFIER_ID="CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABSC4" \
  ORACLE_ADDRESS="GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF" \
  ORACLE_KEY="$key" \
    "$ROOT/scripts/register_oracle.sh" >"$TMP_DIR/reg.out" 2>"$TMP_DIR/reg.err"
  local rc=$?
  set -e
  echo "$rc"
}

# Invalid keys must fail BEFORE invoking stellar
for bad_key in "" "ab" "abcdef1234" "kis-2606" "kis_2606" "kis:2606" "kis 2606" " kis2606" "123456"; do
  rc="$(run_register "$bad_key")"
  assert_eq "1" "$rc" "register_oracle.sh rejects '$bad_key'"
  calls="$(wc -l < "$CALL_LOG" | tr -d ' ')"
  assert_eq "0" "$calls" "register_oracle.sh does not invoke stellar for '$bad_key'"
done

# Valid boundary keys (len 3 and len 9) must succeed and invoke stellar
for good_key in "abc" "kis2606" "abcdef123"; do
  rc="$(run_register "$good_key")"
  assert_eq "0" "$rc" "register_oracle.sh accepts '$good_key'"
  calls="$(wc -l < "$CALL_LOG" | tr -d ' ')"
  assert_eq "2" "$calls" "register_oracle.sh invokes stellar for '$good_key'"
done

# ── #1044: submit_oracle_data.sh secret handling ─────────────────────────────

DUMMY_SKEY="SAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"

# 1. Normal SKEY submission with xtrace enabled in caller
: > "$CALL_LOG"
set +e
OUT_COMBINED="$(
  SKEY="$DUMMY_SKEY" \
  ORACLE_VERIFIER_ID="CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABSC4" \
  ORACLE_ADDR="GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF" \
  KEY="kis2606" \
  VALUE="30000000" \
    bash -x "$ROOT/scripts/submit_oracle_data.sh" 2>&1
)"
rc=$?
set -e
assert_eq "0" "$rc" "submit_oracle_data.sh succeeds with SKEY env var"
assert_not_contains "$DUMMY_SKEY" "$OUT_COMBINED" "SKEY never appears in stdout/stderr even under bash -x"
CALL_LOG_CONTENTS="$(cat "$CALL_LOG")"
assert_not_contains "$DUMMY_SKEY" "$CALL_LOG_CONTENTS" "SKEY never passed in stellar CLI args"

# 2. Failure path must not leak SKEY
: > "$CALL_LOG"
set +e
OUT_FAIL="$(
  STUB_FAIL=1 \
  SKEY="$DUMMY_SKEY" \
  ORACLE_VERIFIER_ID="CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABSC4" \
  ORACLE_ADDR="GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF" \
  KEY="kis2606" \
  VALUE="30000000" \
    "$ROOT/scripts/submit_oracle_data.sh" 2>&1
)"
rc=$?
set -e
assert_eq "1" "$rc" "submit_oracle_data.sh propagates stellar failure"
assert_not_contains "$DUMMY_SKEY" "$OUT_FAIL" "SKEY never appears in failure output"

# 3. Raw secret key in ORACLE_KEY must be rejected without echoing it
: > "$CALL_LOG"
set +e
OUT_BAD_KEY="$(
  ORACLE_VERIFIER_ID="CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABSC4" \
  ORACLE_KEY="$DUMMY_SKEY" \
  KEY="kis2606" \
  VALUE="30000000" \
    "$ROOT/scripts/submit_oracle_data.sh" 2>&1
)"
rc=$?
set -e
assert_eq "1" "$rc" "submit_oracle_data.sh rejects raw secret in ORACLE_KEY"
assert_not_contains "$DUMMY_SKEY" "$OUT_BAD_KEY" "Raw secret in ORACLE_KEY is not echoed"

echo "Passed: $pass, Failed: $fail"
if [[ "$fail" -ne 0 ]]; then
  exit 1
fi
