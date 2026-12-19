NETWORK   ?= testnet
SOURCE    ?= deployer
WASM_DIR  := contracts/target/wasm32v1-none/release

.PHONY: build test test-verbose lint fmt clean deploy check-tools

## Build all contracts for release (WASM)
build:
	@echo "Building contracts..."
	cd contracts && cargo build -p parashield-policy-engine --target wasm32v1-none --release --quiet
	cd contracts && cargo build -p parashield-oracle-verifier --target wasm32v1-none --release --quiet
	cd contracts && cargo build -p parashield-claims-processor --target wasm32v1-none --release --quiet
	cd contracts && cargo build -p parashield-risk-pool --target wasm32v1-none --release --quiet
	cd contracts && cargo build -p parashield-governance-dao --target wasm32v1-none --release --quiet
	@echo "Build complete. WASMs in $(WASM_DIR)/"

## Build with debug assertions (for detailed error messages during dev)
build-debug:
	cd contracts && cargo build -p parashield-policy-engine --target wasm32v1-none --profile release-with-logs
	cd contracts && cargo build -p parashield-oracle-verifier --target wasm32v1-none --profile release-with-logs
	cd contracts && cargo build -p parashield-claims-processor --target wasm32v1-none --profile release-with-logs
	cd contracts && cargo build -p parashield-risk-pool --target wasm32v1-none --profile release-with-logs
	cd contracts && cargo build -p parashield-governance-dao --target wasm32v1-none --profile release-with-logs

## Run all contract tests including integration tests in tests/ subdirectories
test:
	cd contracts && cargo test --workspace --quiet 2>&1 | tail -20

## Run tests with full output
test-verbose:
	cd contracts && cargo test -- --nocapture

## Run tests for a specific contract
test-oracle:
	cd contracts && cargo test -p parashield-oracle-verifier -- --nocapture

test-policy:
	cd contracts && cargo test -p parashield-policy-engine -- --nocapture

test-claims:
	cd contracts && cargo test -p parashield-claims-processor -- --nocapture

test-pool:
	cd contracts && cargo test -p parashield-risk-pool -- --nocapture

test-dao:
	cd contracts && cargo test -p parashield-governance-dao -- --nocapture

## Run Clippy linter
lint:
	cd contracts && cargo clippy --workspace --all-targets -- -D warnings

## Format Rust source
fmt:
	cd contracts && cargo fmt --all

## Check formatting without modifying files
fmt-check:
	cd contracts && cargo fmt --all -- --check

## Remove build artifacts
clean:
	cd contracts && cargo clean

## Deploy to testnet (requires stellar CLI and funded deployer key)
deploy:
	./scripts/deploy_testnet.sh

## Check required tools are installed
check-tools:
	@which stellar > /dev/null || (echo "Error: stellar CLI not found. Install from https://github.com/stellar/stellar-cli" && exit 1)
	@which cargo   > /dev/null || (echo "Error: cargo not found. Install Rust from https://rustup.rs" && exit 1)
	@rustup target list --installed | grep -q wasm32v1-none || (echo "Adding wasm32v1-none target..." && rustup target add wasm32v1-none)
	@echo "All required tools found."

## Run full pre-release check: tests + lint + wasm-sizes
pre-release: test lint wasm-sizes
	@echo "==> Pre-release checks passed. Ready to tag."

## Deploy to Mainnet — requires DEPLOYER_SECRET env var
deploy-mainnet:
	./scripts/deploy_mainnet.sh

## Submit oracle data (see scripts/submit_oracle_data.sh for env vars)
submit-oracle:
	./scripts/submit_oracle_data.sh

## Check deployed contract balances
check-balances:
	./scripts/check_balances.sh

## Print sizes of compiled WASMs
wasm-sizes: build
	@echo "Contract WASM sizes:"
	@ls -lh $(WASM_DIR)/*.wasm 2>/dev/null || echo "No WASMs built yet. Run 'make build' first."

# Soroban's hard network limit is 128 KB per contract.  We enforce 100 KB here
# to leave headroom before hitting that wall (issue #1022).
WASM_SIZE_BUDGET_KB ?= 100

## Fail the build if any compiled WASM exceeds WASM_SIZE_BUDGET_KB kilobytes
wasm-size-check: build
	@echo "Checking WASM binary sizes (budget: $(WASM_SIZE_BUDGET_KB) KB)..."
	@failed=0; \
	for f in $(WASM_DIR)/*.wasm; do \
	  name=$$(basename "$$f"); \
	  size=$$(du -k "$$f" | cut -f1); \
	  if [ "$$size" -gt "$(WASM_SIZE_BUDGET_KB)" ]; then \
	    echo "  FAIL $$name: $${size} KB exceeds budget of $(WASM_SIZE_BUDGET_KB) KB"; \
	    failed=1; \
	  else \
	    echo "  OK   $$name: $${size} KB"; \
	  fi; \
	done; \
	if [ "$$failed" -eq 1 ]; then \
	  echo "One or more contracts exceed the WASM size budget."; \
	  exit 1; \
	fi
	@echo "All contracts within budget."
