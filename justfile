set positional-arguments

alias b := build
alias c := check
alias t := test

default:
  @just --list

# Prepare and sign a local JJ merge; message and local checks are optional.
merge +args:
  bash misc/merge.sh "$@"

# Test local merge tooling (nix develop .#merge-tools).
test-merge:
  python3 -B -m unittest discover -s misc/tests -p 'test_merge*.py'

# Enter a Nix development shell without copying ignored files from JJ workspaces.
develop shell="stable":
  #!/usr/bin/env bash
  set -euo pipefail

  shell_name={{quote(shell)}}
  case "$shell_name" in
    ""|*[!a-zA-Z0-9._-]*)
      echo "Error: invalid development shell name: $shell_name" >&2
      exit 2
      ;;
  esac

  flake_ref=".#${shell_name}"
  if command -v jj >/dev/null 2>&1 && jj root >/dev/null 2>&1; then
    revision=$(jj log -r @ --no-graph -T commit_id)

    if git_dir=$(jj git root 2>/dev/null); then
      case "$git_dir" in
        */.git)
          git_source=${git_dir%/.git}
          ;;
        *)
          git_source=$git_dir
          ;;
      esac

      flake_ref="git+file://${git_source}?rev=${revision}#${shell_name}"
    else
      echo "Warning: JJ repository is not Git-backed; using the workspace path." >&2
    fi
  fi

  exec nix develop "$flake_ref" -c "${SHELL:-bash}"

# Create a new SQL migration file
new-migration target name:
  #!/usr/bin/env bash
  set -euo pipefail
  if [ "{{target}}" != "mint" ] && [ "{{target}}" != "wallet" ]; then
    echo "Error: target must be either 'mint' or 'wallet'"
    exit 1
  fi

  timestamp=$(date +%Y%m%d%H%M%S)
  migration_path="./crates/cdk-sql-common/src/{{target}}/migrations/${timestamp}_{{name}}.sql"

  # Create the file
  mkdir -p "$(dirname "$migration_path")"
  touch "$migration_path"
  echo "Created new migration: $migration_path"


final-check: lint clippy test

quick-check: lint clippy test-units

# Compile the mint management RPC schemas.
proto-build:
  buf build

# Check mint management RPC compatibility against a local Git revision.
proto-breaking base="upstream/main":
  #!/usr/bin/env bash
  set -euo pipefail

  base_ref={{quote(base)}}
  if command -v jj >/dev/null 2>&1 && jj root --ignore-working-copy >/dev/null 2>&1; then
    git_dir=$(jj git root --ignore-working-copy)
  else
    git_dir=$(git rev-parse --git-common-dir)
  fi

  if ! baseline=$(git --git-dir="$git_dir" rev-parse --verify --quiet --end-of-options "${base_ref}^{commit}"); then
    echo "Error: baseline '$base_ref' is unavailable locally." >&2
    echo "Set up and fetch the remote, or choose an existing ref: just proto-breaking <ref>" >&2
    exit 1
  fi

  buf breaking --against "${git_dir}#format=git,ref=${baseline},subdir=crates/cdk-mint-rpc/src/proto"

# run `cargo build` on everything
build *ARGS="--workspace --all-targets":
  #!/usr/bin/env bash
  set -euo pipefail
  if [ ! -f Cargo.toml ]; then
    cd {{invocation_directory()}}
  fi
  cargo build {{ARGS}}

# Build the default Nix package.
nix-build:
  nix build --accept-flake-config

# Build and push the default package and reusable Crane dependency artifacts to Attic.
attic-push:
  #!/usr/bin/env bash
  set -euo pipefail
  cd "{{justfile_directory()}}"
  targets=(
    '.#default'
    '.#deps-ci'
    '.#itest-deps-ci'
    '.#deps-msrv'
    '.#deps-wasm'
    '.#deps-ci-doc-tests'
    '.#deps-ci-examples'
    '.#deps-ci-ffi'
    '.#deps-ci-itest-harness'
    '.#examples'
    '.#cdk-ffi-python'
    '.#dart-bindings'
    '.#kotlin-bindings'
    '.#go-bindings'
    '.#itest-archive'
    '.#nutshell-archive'
    '.#start-fake-mint'
    '.#start-regtest-mints'
    '.#start-fake-auth-mint'
    '.#start-regtest'
    '.#signatory'
    '.#cdk-payment-processor'
    '.#cdk-mintd-grpc'
  )
  system="$(nix eval --impure --raw --expr builtins.currentSystem)"
  if [[ "$system" == *-linux ]]; then
    targets+=('.#deps-static')
  elif [[ "$system" == *-darwin ]]; then
    targets+=('.#deps-darwin-static')
  fi
  nix build --accept-flake-config --json --no-link "${targets[@]}" \
    | jq -r '.[].outputs | to_entries[].value' \
    | attic push --stdin cashudevkit-cache:cashudevkit

# Build a statically-linked binary by profile name (requires nix)
# Profiles: cdk-mintd-static, cdk-mintd-ldk-static, cdk-cli-static
build-static profile:
  #!/usr/bin/env bash
  set -euo pipefail
  nix build .#{{profile}}
  mkdir -p ./static-bin
  cp -f ./result/bin/* ./static-bin/
  echo "Static binaries in ./static-bin/:"
  ls -la ./static-bin/

# Build all statically-linked binaries and generate checksums (requires nix)
build-static-all: (build-static "cdk-mintd-static") (build-static "cdk-mintd-ldk-static") (build-static "cdk-cli-static")
  #!/usr/bin/env bash
  set -euo pipefail
  cd ./static-bin
  sha256sum -- *-x86_64 > SHA256SUMS
  echo "Checksums:"
  cat SHA256SUMS

# Build the CI cache warmup targets locally.
ci-cache-build:
  #!/usr/bin/env bash
  set -euo pipefail
  cd "{{justfile_directory()}}"
  nix build -L --no-link \
    '.#deps-ci' \
    '.#deps-msrv' \
    '.#deps-wasm' \
    '.#deps-ci-ffi' \
    '.#checks.x86_64-linux.workspace-clippy-all-targets' \
    '.#cdk-ffi-python' \
    '.#dart-bindings' \
    '.#kotlin-bindings' \
    '.#go-bindings'

# Push the locally built CI cache warmup targets to Cachix.
ci-cache-push:
  #!/usr/bin/env bash
  set -euo pipefail
  cd "{{justfile_directory()}}"
  nix build --json --no-link \
    '.#deps-ci' \
    '.#deps-msrv' \
    '.#deps-wasm' \
    '.#deps-ci-ffi' \
    '.#checks.x86_64-linux.workspace-clippy-all-targets' \
    '.#cdk-ffi-python' \
    '.#dart-bindings' \
    '.#kotlin-bindings' \
    '.#go-bindings' \
    | jq -r '.[].outputs | to_entries[].value' \
    | cachix push cashudevkit

# Build and push CI cache warmup targets as they complete.
ci-cache-watch:
  #!/usr/bin/env bash
  set -euo pipefail
  cd "{{justfile_directory()}}"
  cachix watch-exec cashudevkit -- just ci-cache-build

# run `cargo check` on everything
check *ARGS="--workspace --all-targets":
  #!/usr/bin/env bash
  set -euo pipefail
  if [ ! -f Cargo.toml ]; then
    cd {{invocation_directory()}}
  fi
  cargo check {{ARGS}}

# run code formatters
format:
  #!/usr/bin/env bash
  set -euo pipefail
  if [ ! -f Cargo.toml ]; then
    cd {{invocation_directory()}}
  fi
  cargo fmt --all
  nixpkgs-fmt $(echo **.nix)

# run workspace unit tests and the mint integration test
test:
  #!/usr/bin/env bash
  set -euo pipefail
  if [ ! -f Cargo.toml ]; then
    cd {{invocation_directory()}}
  fi

  # Unit/lib tests always run from source (not included in the nextest archive)
  cargo test --lib --workspace --exclude cdk-postgres
  cargo test --tests -p cdk-http-client
  cargo test --bins -p cdk-cli
  cargo test --tests -p cdk-mint-rpc

  # Run the mint integration test (from the pre-built nextest archive when
  # CDK_ITEST_ARCHIVE is set, otherwise via cargo test)
  source ./misc/itest_helpers.sh
  run_test mint

test-units:
  #!/usr/bin/env bash
  set -euo pipefail
  if [ ! -f Cargo.toml ]; then
    cd {{invocation_directory()}}
  fi
  cargo test --lib --workspace --exclude cdk-postgres --exclude cdk-integration-tests
  cargo test --tests -p cdk-http-client
  cargo test --bins -p cdk-cli
  cargo test --tests -p cdk-mint-rpc

  # run doc tests
  cargo test --doc

coverage:
  #!/usr/bin/env bash
  set -euo pipefail
  if [ ! -f Cargo.toml ]; then
    cd {{invocation_directory()}}
  fi
  # Clean up previous coverage data
  cargo llvm-cov clean --workspace

  # Start PostgreSQL for cdk-postgres tests
  echo "Starting PostgreSQL for coverage..."
  start-postgres

  # Run unit tests with coverage (all workspace crates including cdk-postgres)
  echo "Running unit tests coverage..."
  cargo llvm-cov --no-report --lib --workspace --exclude cdk-integration-tests
  cargo llvm-cov --no-report --tests -p cdk-http-client
  cargo llvm-cov --no-report --bins -p cdk-cli
  cargo llvm-cov --no-report --tests -p cdk-mint-rpc

  # Run cdk-nostr tests with all features; its npubcash/nwc modules are
  # feature-gated, so the default-feature workspace run does not execute them.
  echo "Running cdk-nostr feature-gated tests coverage..."
  cargo llvm-cov --no-report --lib -p cdk-nostr --all-features

  # Run pure integration tests with coverage (memory backend)
  echo "Running pure integration tests coverage (memory)..."
  CDK_TEST_DB_TYPE=memory cargo llvm-cov --no-report -p cdk-integration-tests --test integration_tests_pure
  CDK_TEST_DB_TYPE=memory cargo llvm-cov --no-report -p cdk-integration-tests --test test_swap_flow -- --test-threads 1
  CDK_TEST_DB_TYPE=memory cargo llvm-cov --no-report -p cdk-integration-tests --test wallet_saga -- --test-threads 1

  # Run pure integration tests with coverage (sqlite backend)
  echo "Running pure integration tests coverage (sqlite)..."
  CDK_TEST_DB_TYPE=sqlite cargo llvm-cov --no-report -p cdk-integration-tests --test integration_tests_pure
  CDK_TEST_DB_TYPE=sqlite cargo llvm-cov --no-report -p cdk-integration-tests --test test_swap_flow -- --test-threads 1
  CDK_TEST_DB_TYPE=sqlite cargo llvm-cov --no-report -p cdk-integration-tests --test wallet_saga -- --test-threads 1

  # Run mint integration tests with coverage
  echo "Running mint integration tests coverage..."
  cargo llvm-cov --no-report -p cdk-integration-tests --test mint

  # Run NWC e2e tests with coverage (requires nostr-rs-relay on PATH)
  echo "Running NWC e2e tests coverage (memory)..."
  CDK_TEST_DB_TYPE=memory cargo llvm-cov --no-report -p cdk-integration-tests --test nwc_e2e

  # Run NIP-17 inbox e2e tests with coverage (requires nostr-rs-relay on PATH)
  echo "Running NIP-17 inbox e2e tests coverage..."
  cargo llvm-cov --no-report -p cdk-integration-tests --test nip17_inbox_e2e

  echo "Running MintConnector parity suites coverage..."
  cargo llvm-cov --no-report -p cdk-integration-tests --test mint_connector_direct
  cargo llvm-cov --no-report -p cdk-integration-tests --test mint_connector_http
  cargo llvm-cov --no-report -p cdk-integration-tests --test mint_ws_shutdown
  cargo llvm-cov --no-report -p cdk-integration-tests --test mint_ws_limits

  # Generate report
  echo "Generating coverage report..."
  cargo llvm-cov report --lcov --output-path lcov.info

test-pure db="memory":
  #!/usr/bin/env bash
  set -euo pipefail
  if [ ! -f Cargo.toml ]; then
    cd {{invocation_directory()}}
  fi

  if [ -n "${CDK_ITEST_ARCHIVE:-}" ] && [ -f "$CDK_ITEST_ARCHIVE" ]; then
    # Run pure integration tests from nextest archive (extracted once, reused)
    source ./misc/itest_helpers.sh
    export CDK_TEST_DB_TYPE={{db}}
    run_test integration_tests_pure -j 1
    run_test test_swap_flow -j 1
    run_test wallet_saga -j 1
    run_test nwc_e2e -j 1
    if [ "{{db}}" = memory ]; then
      run_test nip17_inbox_e2e -j 1
      run_test mint_connector_direct -j 1
      run_test mint_connector_http -j 1
      run_test mint_ws_shutdown -j 1
      run_test mint_ws_limits -j 1
    fi
  else
    # Run pure integration tests (cargo test will only build what's needed for the test)
    CDK_TEST_DB_TYPE={{db}} cargo test -p cdk-integration-tests --test integration_tests_pure -- --test-threads 1

    # Run swap flow tests (detailed testing of swap operation)
    CDK_TEST_DB_TYPE={{db}} cargo test -p cdk-integration-tests --test test_swap_flow -- --test-threads 1

    # Run wallet saga tests
    CDK_TEST_DB_TYPE={{db}} cargo test -p cdk-integration-tests --test wallet_saga -- --test-threads 1

    # Run NWC (NIP-47) e2e tests (requires nostr-rs-relay on PATH; skipped locally if absent)
    CDK_TEST_DB_TYPE={{db}} cargo test -p cdk-integration-tests --test nwc_e2e -- --test-threads 1
    if [ "{{db}}" = memory ]; then
      cargo test -p cdk-integration-tests --test nip17_inbox_e2e -- --test-threads 1
      cargo test -p cdk-integration-tests --test mint_connector_direct -- --test-threads 1
      cargo test -p cdk-integration-tests --test mint_connector_http -- --test-threads 1
      cargo test -p cdk-integration-tests --test mint_ws_shutdown -- --test-threads 1
      cargo test -p cdk-integration-tests --test mint_ws_limits -- --test-threads 1
    fi
  fi

# Run Redis cache clippy and unit tests against both single-node and cluster Redis.
# Starts a single-node Redis (port 6379) and a 3-node cluster (ports 7001-7003)
# using Nix-managed scripts, mirrors both code paths in cdk-axum cache.
test-redis:
  #!/usr/bin/env bash
  set -euo pipefail
  if [ ! -f Cargo.toml ]; then
    cd {{invocation_directory()}}
  fi

  # Start both Redis topologies and stop them on exit
  trap 'stop-redis-single; stop-redis-cluster' EXIT
  start-redis-single
  start-redis-cluster

  # Lint once (compile-time only, topology is irrelevant for clippy)
  CDK_MINTD_CACHE_BACKEND=redis \
  CDK_MINTD_CACHE_REDIS_USE_CLUSTER=false \
  CDK_MINTD_CACHE_REDIS_URL=redis://127.0.0.1:6379 \
    cargo clippy -p cdk-axum --features redis -- -D warnings

  # Run the full lib test suite once with both endpoint vars present.
  # Each test constructs its own topology explicitly so a single invocation
  # exercises both the single-node and cluster paths.
  CDK_MINTD_CACHE_BACKEND=redis \
  CDK_MINTD_CACHE_REDIS_URL=redis://127.0.0.1:6379 \
  CDK_MINTD_CACHE_REDIS_CLUSTER_NODES=redis://127.0.0.1:7001,redis://127.0.0.1:7002,redis://127.0.0.1:7003 \
    cargo test -p cdk-axum --features redis,integration-tests --lib


# Mutation Testing Commands

# Run mutation tests on a specific crate
# Usage: just mutants <crate-name>
# Example: just mutants cashu
mutants CRATE:
  #!/usr/bin/env bash
  set -euo pipefail
  echo "Running mutation tests on crate: {{CRATE}}"
  cargo mutants --package {{CRATE}} -vV

# Run mutation tests on the cashu crate
mutants-cashu:
  #!/usr/bin/env bash
  set -euo pipefail
  echo "Running mutation tests on cashu crate..."
  cargo mutants --package cashu -vV

# Run mutation tests on NUT-27 with wallet+nostr features enabled
mutants-cashu-nut27-nostr:
  #!/usr/bin/env bash
  set -euo pipefail
  echo "Running mutation tests on cashu NUT-27 with Nostr features..."
  cargo mutants --package cashu --no-config --file crates/cashu/src/nuts/nut27.rs --features wallet,nostr -vV

# Run mutation tests on the cdk crate
mutants-cdk:
  #!/usr/bin/env bash
  set -euo pipefail
  echo "Running mutation tests on cdk crate..."
  cargo mutants --package cdk -vV

# Run mutation tests on entire workspace (WARNING: very slow)
mutants-all:
  #!/usr/bin/env bash
  set -euo pipefail
  echo "Running mutation tests on entire workspace..."
  echo "WARNING: This may take a very long time!"
  cargo mutants -vV

# Quick mutation test for current work (alias for mutants-diff)
alias mutants-quick := mutants-diff

# Fuzzing Commands

# Run fuzzing on a specific target
# Usage: just fuzz <target> [duration] [jobs]
# Example: just fuzz fuzz_token
# Example: just fuzz fuzz_token 60
# Example: just fuzz fuzz_token 60 4  (run for 60s on 4 cores)
fuzz TARGET DURATION="0" JOBS="1":
  #!/usr/bin/env bash
  set -euo pipefail
  echo "Running fuzzer on target: {{TARGET}} (jobs: {{JOBS}})"
  cd fuzz
  # Create corpus directory if it doesn't exist
  mkdir -p "corpus/{{TARGET}}"
  # Use seeds directory if it exists
  SEEDS_DIR=""
  if [ -d "seeds/{{TARGET}}" ]; then
    SEEDS_DIR="seeds/{{TARGET}}"
  fi
  FORK_FLAG=""
  if [ "{{JOBS}}" != "1" ]; then
    FORK_FLAG="-fork={{JOBS}}"
  fi
  if [ "{{DURATION}}" = "0" ]; then
    cargo fuzz run {{TARGET}} corpus/{{TARGET}} $SEEDS_DIR -- $FORK_FLAG
  else
    cargo fuzz run {{TARGET}} corpus/{{TARGET}} $SEEDS_DIR -- -max_total_time={{DURATION}} $FORK_FLAG
  fi

# List available fuzz targets
fuzz-list:
  #!/usr/bin/env bash
  set -euo pipefail
  echo "Available fuzz targets:"
  cd fuzz
  cargo fuzz list

# Run all fuzz targets for a short duration (useful for CI)
# Usage: just fuzz-ci [duration] [jobs]
# Example: just fuzz-ci 30 4  (run each target for 30s on 4 cores)
fuzz-ci DURATION="30" JOBS="1":
  #!/usr/bin/env bash
  set -euo pipefail
  echo "Running all fuzz targets for {{DURATION}} seconds each (jobs: {{JOBS}})..."
  cd fuzz
  FORK_FLAG=""
  if [ "{{JOBS}}" != "1" ]; then
    FORK_FLAG="-fork={{JOBS}}"
  fi
  for target in $(cargo fuzz list); do
    echo "Fuzzing $target..."
    mkdir -p "corpus/$target"
    SEEDS_DIR=""
    if [ -d "seeds/$target" ]; then
      SEEDS_DIR="seeds/$target"
    fi
    cargo fuzz run "$target" "corpus/$target" $SEEDS_DIR -- -max_total_time={{DURATION}} $FORK_FLAG
  done
  echo "All fuzz targets completed!"

# Run mutation tests only on changed code since HEAD
mutants-diff:
  #!/usr/bin/env bash
  set -euo pipefail
  echo "Running mutation tests on changed code..."
  cargo mutants --in-diff HEAD -vV

# Run mutation tests and save output to log file
# Usage: just mutants-log <crate-name> <log-suffix>
# Example: just mutants-log cashu baseline
mutants-log CRATE SUFFIX:
  #!/usr/bin/env bash
  set -euo pipefail
  if [ ! -f Cargo.toml ]; then
    cd {{invocation_directory()}}
  fi
  LOG_FILE="mutants-{{CRATE}}-{{SUFFIX}}.log"
  echo "Running mutation tests on {{CRATE}}, saving to $LOG_FILE..."
  cargo mutants --package {{CRATE}} -vV 2>&1 | tee "$LOG_FILE"
  echo "Results saved to $LOG_FILE"

# Mutation test with baseline comparison
# Usage: just mutants-check <crate-name>
# Example: just mutants-check cashu
mutants-check CRATE:
  #!/usr/bin/env bash
  set -euo pipefail
  BASELINE="mutants-{{CRATE}}-baseline.log"
  if [ ! -f "$BASELINE" ]; then
    echo "ERROR: No baseline found at $BASELINE"
    echo "Run: just mutants-log {{CRATE}} baseline"
    exit 1
  fi
  cargo mutants --package {{CRATE}} -vV | tee mutants-{{CRATE}}-current.log
  # Compare results
  echo "=== Baseline vs Current ==="
  diff <(grep "^CAUGHT\|^MISSED" "$BASELINE" | wc -l) \
       <(grep "^CAUGHT\|^MISSED" mutants-{{CRATE}}-current.log | wc -l) || true

test-nutshell:
  #!/usr/bin/env bash
  set -euo pipefail
  source ./misc/itest_helpers.sh

  # Function to cleanup docker containers
  cleanup() {
    echo "Cleaning up docker containers..."
    docker stop nutshell 2>/dev/null || true
    docker rm nutshell 2>/dev/null || true
    unset CDK_ITESTS_DIR
  }

  # Trap to ensure cleanup happens on exit (success or failure)
  trap cleanup EXIT

  # Clean up any leftover containers from previous runs
  docker stop nutshell 2>/dev/null || true
  docker rm nutshell 2>/dev/null || true

  docker run -d --network=host --name nutshell -e MINT_LIGHTNING_BACKEND=FakeWallet -e MINT_LISTEN_HOST=0.0.0.0 -e MINT_LISTEN_PORT=3338 -e MINT_PRIVATE_KEY=TEST_PRIVATE_KEY -e MINT_INPUT_FEE_PPK=100  cashubtc/nutshell:0.22.1 poetry run mint

  export CDK_ITESTS_DIR=$(mktemp -d)

  # Wait for the Nutshell service to be ready
  echo "Waiting for Nutshell to start..."
  if ! wait_for_http_ready "http://127.0.0.1:3338/v1/info" 30; then
    echo "Nutshell failed to start within 30s"
    echo "=== Docker container status ==="
    docker ps -a --filter name=nutshell
    echo "=== Docker logs ==="
    docker logs nutshell 2>&1 || true
    exit 1
  fi
  echo "Nutshell is ready!"

  # Set environment variables and run tests
  export CDK_TEST_MINT_URL=http://127.0.0.1:3338
  export PAYMENT_BACKEND=FAKEWALLET

  # Track test results
  test_exit_code=0

  # Run first test and capture exit code
  # Serialize tests (--test-threads=1) to avoid concurrent writes against
  # Nutshell's SQLite backend, which can cause transient lock-acquisition
  # failures under parallel load.
  echo "Running happy_path_mint_wallet test..."
  if ! run_test happy_path_mint_wallet -- --test-threads=1; then
    echo "ERROR: happy_path_mint_wallet test failed"
    test_exit_code=1
  fi

  # Run second test and capture exit code
  echo "Running test_fees test..."
  if ! run_test test_fees -- --test-threads=1; then
    echo "ERROR: test_fees test failed"
    test_exit_code=1
  fi

  unset CDK_TEST_MINT_URL
  unset PAYMENT_BACKEND

  # Exit with error code if any test failed
  if [ $test_exit_code -ne 0 ]; then
    echo "One or more tests failed"
    exit $test_exit_code
  fi

  echo "All tests passed successfully"


# run `cargo clippy` on everything
clippy *ARGS="--workspace --all-targets":
  cargo clippy {{ARGS}} -- -D warnings

# run `cargo clippy --fix` on everything
clippy-fix *ARGS="--workspace --all-targets":
  cargo clippy {{ARGS}} --fix

typos:
  typos

# fix all typos
[no-exit-message]
typos-fix:
  just typos -w

# check Cargo.lock against the RustSec advisory database (config: deny.toml)
deny *ARGS="advisories":
  cargo deny check {{ARGS}}

# run all linting checks (format check, typos, nix format)
lint:
  #!/usr/bin/env bash
  set -euo pipefail
  if [ ! -f Cargo.toml ]; then
    cd {{invocation_directory()}}
  fi
  echo "Checking Rust formatting..."
  cargo fmt --all -- --check
  echo "Checking Nix formatting..."
  nixpkgs-fmt --check $(echo **.nix)
  echo "Checking for typos..."
  typos
  echo "All checks passed!"

# Refresh stable and MSRV lockfiles, excluding registry releases newer than seven days.
update-msrv-lock:
    #!/usr/bin/env bash
    set -euo pipefail

    nix develop --ignore-environment .#nightly --command bash -euo pipefail <<'EOF'
        export CARGO_REGISTRY_GLOBAL_MIN_PUBLISH_AGE="7 days"
        cargo_update() {
            cargo -Z min-publish-age update "$@"
        }

        cargo_update
        echo "Updated Cargo.lock with a seven-day minimum publish age"

        repo_root="$PWD"
        work_dir=$(mktemp -d "${TMPDIR:-/tmp}/cdk-msrv-lock.XXXXXX")
        cleanup() {
            rm -rf "$work_dir"
        }
        trap cleanup EXIT

        # Stage a symlinked view of the workspace with a stripped copy of
        # crates/cdk-http-client/Cargo.toml so the tracked checkout is never
        # mutated. Keep the strip rules in sync with
        # `commonCraneArgsMsrv.postPatch` in flake.nix.
        for entry in "$repo_root"/* "$repo_root"/.cargo; do
            [ -e "$entry" ] || continue
            base=$(basename "$entry")
            case "$base" in
                crates|Cargo.lock|Cargo.lock.msrv|target) continue ;;
            esac
            ln -s "$entry" "$work_dir/$base"
        done
        mkdir -p "$work_dir/crates"
        for crate_dir in "$repo_root"/crates/*; do
            [ -d "$crate_dir" ] || continue
            crate_name=$(basename "$crate_dir")
            if [ "$crate_name" = "cdk-http-client" ]; then
                mkdir -p "$work_dir/crates/cdk-http-client"
                for item in "$crate_dir"/*; do
                    [ -e "$item" ] || continue
                    item_name=$(basename "$item")
                    [ "$item_name" = "Cargo.toml" ] && continue
                    ln -s "$item" "$work_dir/crates/cdk-http-client/$item_name"
                done
                sed -E \
                    -e '/"dep:(arti-client|tor-rtcompat)",/d' \
                    -e '/^(arti-client|tor-rtcompat)[[:space:]]*=/d' \
                    "$crate_dir/Cargo.toml" > "$work_dir/crates/cdk-http-client/Cargo.toml"
            else
                ln -s "$crate_dir" "$work_dir/crates/$crate_name"
            fi
        done

        cp "$repo_root/Cargo.lock" "$work_dir/Cargo.lock"
        export CARGO_RESOLVER_LOCKFILE_PATH="$work_dir/Cargo.lock"
        export CARGO_RESOLVER_INCOMPATIBLE_RUST_VERSIONS="fallback"

        cd "$work_dir"
        cargo_update
        cargo_update home --precise 0.5.11
        cargo_update cookie_store --precise 0.22.0
        cargo_update time --precise 0.3.44
        cargo_update unicode-segmentation --precise 1.12.0
        cargo_update idna_adapter --precise 1.2.1
        cargo_update icu_normalizer --precise 2.0.1
        cargo_update icu_provider --precise 2.1.1
        cargo_update icu_locale_core --precise 2.1.1
        cargo_update psm --precise 0.1.27
        cp "$work_dir/Cargo.lock" "$repo_root/Cargo.lock.msrv"
        echo "Updated Cargo.lock.msrv for MSRV 1.85.0"
    EOF

itest db suite="all":
  #!/usr/bin/env bash
  set -euo pipefail
  bash ./misc/itests.sh "{{db}}" "{{suite}}"

itest-ln db:
  #!/usr/bin/env bash
  set -euo pipefail
  bash ./misc/itests.sh "{{db}}" ln

itest-onchain db:
  #!/usr/bin/env bash
  set -euo pipefail
  bash ./misc/itests.sh "{{db}}" onchain

fake-mint-itest db:
  #!/usr/bin/env bash
  set -euo pipefail
  bash ./misc/fake_itests.sh "{{db}}"
  bash ./misc/fake_itests.sh "{{db}}" external_signatory

itest-payment-processor ln:
  #!/usr/bin/env bash
  set -euo pipefail
  bash ./misc/mintd_payment_processor.sh "{{ln}}"

fake-auth-mint-itest db openid_discovery:
  #!/usr/bin/env bash
  set -euo pipefail
  bash ./misc/fake_auth_itests.sh "{{db}}" "{{openid_discovery}}"

# Start interactive regtest environment (Bitcoin + 4 LN nodes + 3 CDK mints)
regtest db="sqlite" host="127.0.0.1":
  #!/usr/bin/env bash
  set -euo pipefail
  bash ./misc/interactive_regtest_mprocs.sh {{db}} "{{host}}"

# Lightning Network Commands (require regtest environment to be running)

# Get CLN node 1 info
ln-cln1 *ARGS:
  #!/usr/bin/env bash
  set -euo pipefail
  bash ./misc/regtest_helper.sh ln-cln1 "$@"

# Get CLN node 2 info
ln-cln2 *ARGS:
  #!/usr/bin/env bash
  set -euo pipefail
  bash ./misc/regtest_helper.sh ln-cln2 "$@"

# Get LND node 1 info
ln-lnd1 *ARGS:
  #!/usr/bin/env bash
  set -euo pipefail
  bash ./misc/regtest_helper.sh ln-lnd1 "$@"

# Get LND node 2 info
ln-lnd2 *ARGS:
  #!/usr/bin/env bash
  set -euo pipefail
  bash ./misc/regtest_helper.sh ln-lnd2 "$@"

# Bitcoin regtest commands
btc *ARGS:
  #!/usr/bin/env bash
  set -euo pipefail
  bash ./misc/regtest_helper.sh btc "$@"

# Mine blocks in regtest
btc-mine blocks="10":
  #!/usr/bin/env bash
  set -euo pipefail
  bash ./misc/regtest_helper.sh btc-mine {{blocks}}

# Show mint information
mint-info:
  #!/usr/bin/env bash
  set -euo pipefail
  bash ./misc/regtest_helper.sh mint-info

# Run integration tests against regtest environment
mint-test:
  #!/usr/bin/env bash
  set -euo pipefail
  bash ./misc/regtest_helper.sh mint-test

# Restart mints after recompiling (useful for development)
restart-mints:
  #!/usr/bin/env bash
  set -euo pipefail
  bash ./misc/regtest_helper.sh restart-mints

# Show regtest environment status
regtest-status:
  #!/usr/bin/env bash
  set -euo pipefail
  bash ./misc/regtest_helper.sh show-status

# Show regtest environment logs
regtest-logs:
  #!/usr/bin/env bash
  set -euo pipefail
  bash ./misc/regtest_helper.sh show-logs

run-examples:
  cargo r --example p2pk
  cargo r --example mint-token
  cargo r --example melt-token
  cargo r --example proof-selection
  cargo r --example wallet

check-wasm *ARGS="--target wasm32-unknown-unknown":
  #!/usr/bin/env bash
  set -euo pipefail

  if [ ! -f Cargo.toml ]; then
    cd {{invocation_directory()}}
  fi

  buildargs=(
    "-p cdk"
    "-p cdk --no-default-features"
    "-p cdk --no-default-features --features wallet"
    "-p cdk --no-default-features --features mint"
    "-p cdk-common"
  )

  for arg in "${buildargs[@]}"; do
    echo  "Checking '$arg'"
    cargo check $arg {{ARGS}}
    echo
  done

# Run the wasm unit tests under Node. The flake provides the matching
# wasm-bindgen-cli, so run this from `nix develop`.
test-wasm *ARGS:
  #!/usr/bin/env bash
  set -euo pipefail

  if [ ! -f Cargo.toml ]; then
    cd {{invocation_directory()}}
  fi

  wanted=$(cargo pkgid wasm-bindgen | sed 's/.*[@#]//')
  have=$(wasm-bindgen --version 2>/dev/null | awk '{print $2}' || true)

  if [ "$have" != "$wanted" ]; then
    echo "need wasm-bindgen-cli $wanted, found ${have:-none}." >&2
    echo "The flake pins a matching one; run this inside the Nix environment:" >&2
    echo "  nix develop .#stable --command just test-wasm" >&2
    echo "Or run the sandboxed check directly:" >&2
    echo "  nix build -L .#checks.x86_64-linux.wasm-cdk-common-tests" >&2
    exit 1
  fi

  export CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUNNER=wasm-bindgen-test-runner
  cargo test -p cdk-common -p cdk-http-client --lib --target wasm32-unknown-unknown {{ARGS}}

# Publish release crates; --skip-ci overrides the green-CI requirement.
release *ARGS:
  #!/usr/bin/env bash
  set -euo pipefail

  skip_ci=false
  publish_args=()
  for arg in "$@"; do
    case "$arg" in
      --skip-ci) skip_ci=true ;;
      *) publish_args+=("$arg") ;;
    esac
  done

  # Extract version from the cdk-ffi crate
  VERSION=$(cargo metadata --format-version 1 --no-deps | jq -r '.packages[] | select(.name == "cdk-ffi") | .version')

  if ! git ls-remote --exit-code --tags upstream "refs/tags/v$VERSION" > /dev/null; then
    echo "Tag v$VERSION does not exist on upstream. Push the release tag before publishing crates."
    exit 1
  fi

  # Publish only a clean checkout of the release commit.
  SOURCE_SHA=$(gh api "repos/cashubtc/cdk/commits/v$VERSION" --jq .sha)
  # In a colocated JJ workspace, `jj new <release>` puts Git HEAD at the release.
  WORKTREE_STATUS=$(git status --porcelain --untracked-files=all)
  if [ "$(git rev-parse HEAD)" != "$SOURCE_SHA" ] || [ -n "$WORKTREE_STATUS" ]; then
    echo "Check out the clean release commit $SOURCE_SHA before publishing."
    echo "For a colocated JJ workspace, use: jj new $SOURCE_SHA"
    exit 1
  fi
  if [ "$skip_ci" = true ]; then
    echo "Skipping green-CI requirement for release commit $SOURCE_SHA (--skip-ci)."
  else
    for workflow in ci.yml nutshell_itest.yml; do
      result=$(gh api --paginate --slurp \
        "repos/cashubtc/cdk/actions/workflows/$workflow/runs?head_sha=$SOURCE_SHA&per_page=100" \
        --jq '[.[].workflow_runs[] | select(.event == "workflow_dispatch" or .event == "release" or (.event == "push" and (.head_branch == "main" or ((.head_branch // "") | test("^v[0-9][^/]*[.][0-9][^/]*[.]x$")))))] | max_by(.id) | if . == null then "missing" else (.status + "/" + .conclusion) end')
      if [ "$result" != completed/success ]; then
        echo "$workflow must pass full CI on $SOURCE_SHA before publishing (latest: $result)."
        echo "To override the green-CI requirement, use: just release --skip-ci"
        exit 1
      fi
    done
  fi

  args=(
    "-p cashu"
    "-p cdk-prometheus"
    "-p cdk-http-client"
    "-p cdk-common"
    "-p cdk-nostr"
    "-p cdk-sql-common"
    "-p cdk-sqlite"
    "-p cdk-postgres"
    "-p cdk-redb"
    "-p cdk-signatory"
    "-p cdk-fake-wallet"
    "-p cdk"
    "-p cdk-supabase"
    "-p cdk-ffi"
    "-p cdk-axum"
    "-p cdk-mint-rpc"
    "-p cdk-bdk"
    "-p cdk-cln"
    "-p cdk-lnd"
    "-p cdk-ldk-node"
    "-p cdk-payment-processor"
    "-p cdk-cli"
    "-p cdk-mintd"
  )

  for arg in "${args[@]}";
  do
    echo "Publishing '$arg'"
    cargo publish $arg "${publish_args[@]}"
    echo
  done

  # Trigger all FFI binding releases (Dart, Kotlin, Swift, Go, Python). These build
  # cdk-ffi from the tagged source, not from crates.io, so they do not depend
  # on the publish loop above and can be re-run on their own.
  echo "📦 Triggering all FFI binding releases for version $VERSION..."
  just ffi-release-all $VERSION

check-docs:
  #!/usr/bin/env bash
  set -euo pipefail
  args=(
    "-p cashu"
    "-p cdk-common"
    "-p cdk-http-client"
    "-p cdk-nostr"
    "-p cdk-sql-common"
    "-p cdk-sqlite"
    "-p cdk-postgres"
    "-p cdk-redb"
    "-p cdk-signatory"
    "-p cdk-fake-wallet"
    "-p cdk"
    "-p cdk-supabase"
    "-p cdk-ffi"
    "-p cdk-axum"
    "-p cdk-mint-rpc"
    "-p cdk-bdk"
    "-p cdk-cln"
    "-p cdk-lnd"
    "-p cdk-ldk-node"
    "-p cdk-prometheus"
    "-p cdk-payment-processor"
    "-p cdk-cli"
    "-p cdk-mintd"
  )

  for arg in "${args[@]}"; do
    echo  "Checking '$arg' docs"
    cargo doc $arg --all-features
    echo
  done

# Build docs for all crates and error on warnings
docs-strict:
  #!/usr/bin/env bash
  set -euo pipefail
  args=(
    "-p cashu"
    "-p cdk-common"
    "-p cdk-http-client"
    "-p cdk-nostr"
    "-p cdk-sql-common"
    "-p cdk-sqlite"
    "-p cdk-postgres"
    "-p cdk-redb"
    "-p cdk-signatory"
    "-p cdk-fake-wallet"
    "-p cdk"
    "-p cdk-supabase"
    "-p cdk-ffi"
    "-p cdk-axum"
    "-p cdk-mint-rpc"
    "-p cdk-bdk"
    "-p cdk-cln"
    "-p cdk-lnd"
    "-p cdk-ldk-node"
    "-p cdk-prometheus"
    "-p cdk-payment-processor"
    "-p cdk-cli"
    "-p cdk-mintd"
  )

  for arg in "${args[@]}"; do
    echo "Building docs for $arg with strict warnings"
    RUSTDOCFLAGS="-D warnings" cargo doc $arg --all-features --no-deps
    echo
  done

# =============================================================================
# FFI Commands - CDK Foreign Function Interface bindings
# =============================================================================

# Helper function to get library extension based on platform
_ffi-lib-ext:
  #!/usr/bin/env bash
  if [[ "$OSTYPE" == "darwin"* ]]; then
    echo "dylib"
  else
    echo "so"
  fi

# Build the FFI library
ffi-build *ARGS="--release":
  #!/usr/bin/env bash
  set -euo pipefail

  if [[ "{{ARGS}}" == *"--debug"* ]]; then
    cargo build --package cdk-ffi
  else
    cargo build {{ARGS}} --package cdk-ffi
  fi

# Check the FFI crate
ffi-check:
  cargo check --package cdk-ffi --all-targets

# Generate bindings for a specific language
ffi-generate LANGUAGE *ARGS="--release":
  #!/usr/bin/env bash
  set -euo pipefail
  LANG="{{LANGUAGE}}"

  # Validate language
  case "$LANG" in
    python|swift|kotlin)
      ;;
    *)
      echo "❌ Unsupported language: $LANG"
      echo "Supported languages: python, swift, kotlin"
      exit 1
      ;;
  esac

  # Set emoji and build type
  case "$LANG" in
    python) EMOJI="🐍" ;;
    swift) EMOJI="🍎" ;;
    kotlin) EMOJI="🎯" ;;
  esac

  # Determine build type and library path
  if [[ "{{ARGS}}" == *"--release"* ]] || [[ "{{ARGS}}" == "" ]]; then
    BUILD_TYPE="release"
    CARGO_PROFILE_FLAG="--release"
  else
    BUILD_TYPE="debug"
    CARGO_PROFILE_FLAG=""
  fi

  just ffi-build {{ARGS}}

  LIB_EXT=$(just _ffi-lib-ext)

  echo "$EMOJI Generating $LANG bindings..."
  mkdir -p target/bindings/$LANG

  cargo run $CARGO_PROFILE_FLAG -p cdk-ffi --bin uniffi-bindgen generate \
    --library target/$BUILD_TYPE/libcdk_ffi.$LIB_EXT \
    --language $LANG \
    --out-dir target/bindings/$LANG \
    --no-format

  echo "✅ $LANG bindings generated in target/bindings/$LANG/"

# Generate Python bindings (shorthand)
ffi-generate-python *ARGS="--release":
  just ffi-generate python {{ARGS}}

# Generate Swift bindings and set up SPM package for testing
ffi-generate-swift *ARGS="--release":
  #!/usr/bin/env bash
  set -euo pipefail
  just ffi-generate swift {{ARGS}}

  ROOT="{{justfile_directory()}}"

  # Determine build type
  if [[ "{{ARGS}}" == *"--release"* ]] || [[ "{{ARGS}}" == "" ]]; then
    BUILD_TYPE="release"
  else
    BUILD_TYPE="debug"
  fi

  # Set up SPM-compatible directory structure for testing.
  # Derive the FFI module name from the generated header so the on-disk
  # directory matches the target path written into Package.swift below
  # (the header name follows uniffi.toml's module_name, e.g. CashuDevKitFFI).
  BINDINGS_DIR="$ROOT/target/bindings/swift"
  SWIFT_SRC="$ROOT/Sources/Cdk"
  HEADER_NAME=$(basename "$BINDINGS_DIR/"*FFI.h)
  MODULE_NAME="${HEADER_NAME%.h}"
  FFI_MODULE="$ROOT/Sources/${MODULE_NAME}"
  mkdir -p "$SWIFT_SRC" "$FFI_MODULE"

  # Copy generated Swift sources
  cp "$BINDINGS_DIR/"*.swift "$SWIFT_SRC/"

  # Copy generated FFI header and create modulemap.
  # The modulemap generated by uniffi uses 'link' directives; replace with one
  # that lets SPM link the dylib via Package.swift linkerSettings instead.
  cp "$BINDINGS_DIR/"*FFI.h "$FFI_MODULE/"
  printf 'module %s {\n    header "%s"\n    export *\n}\n' \
    "${MODULE_NAME}" "${HEADER_NAME}" > "$FFI_MODULE/module.modulemap"

  LIB_DIR="$ROOT/target/$BUILD_TYPE"

  # Generate Package.swift for local testing
  {
    echo '// swift-tools-version: 5.9'
    echo '// Auto-generated for local testing — do not commit'
    echo 'import PackageDescription'
    echo ''
    echo 'let package = Package('
    echo '    name: "cdk-swift",'
    echo '    platforms: [.macOS(.v13)],'
    echo '    products: ['
    echo '        .library(name: "Cdk", targets: ["Cdk"]),'
    echo '    ],'
    echo '    targets: ['
    echo '        .systemLibrary('
    echo "            name: \"${MODULE_NAME}\","
    echo "            path: \"Sources/${MODULE_NAME}\""
    echo '        ),'
    echo '        .target('
    echo '            name: "Cdk",'
    echo "            dependencies: [\"${MODULE_NAME}\"],"
    echo '            path: "Sources/Cdk",'
    echo '            linkerSettings: ['
    echo "                .unsafeFlags([\"-L${LIB_DIR}\", \"-lcdk_ffi\"]),"
    echo '            ]'
    echo '        ),'
    echo '        .testTarget('
    echo '            name: "CdkTests",'
    echo '            dependencies: ["Cdk"],'
    echo '            path: "bindings/swift/Tests"'
    echo '        ),'
    echo '    ]'
    echo ')'
  } > "$ROOT/Package.swift"
  echo "📦 SPM package ready for testing"

# Generate Kotlin bindings (shorthand)
ffi-generate-kotlin *ARGS="--release":
  just ffi-generate kotlin {{ARGS}}

# Generate bindings for all supported languages
ffi-generate-all *ARGS="--release":
  @echo "🔧 Generating UniFFI bindings for all languages..."
  just ffi-generate python {{ARGS}}
  just ffi-generate swift {{ARGS}}
  just ffi-generate kotlin {{ARGS}}
  @echo "✅ All bindings generated successfully!"

# Run Python FFI tests
ffi-test *ARGS:
  just test-python "$@"

# Build debug version and generate Python bindings quickly (for development)
ffi-dev-python:
  #!/usr/bin/env bash
  set -euo pipefail

  # Generate Python bindings first
  just ffi-generate python --debug

  # Copy library to Python bindings directory
  LIB_EXT=$(just _ffi-lib-ext)
  echo "📦 Copying library to Python bindings directory..."
  cp target/debug/libcdk_ffi.$LIB_EXT target/bindings/python/

  # Launch Python REPL with CDK FFI loaded
  cd target/bindings/python
  echo "🐍 Launching Python REPL with CDK FFI library loaded..."
  echo "💡 The 'cdk_ffi' module is pre-imported and ready to use!"
  python3 -i -c "from cdk_ffi import *; print('✅ CDK FFI library loaded successfully!');"

# Test language bindings with a simple import
ffi-test-bindings LANGUAGE: (ffi-generate LANGUAGE "--debug")
  #!/usr/bin/env bash
  set -euo pipefail
  LANG="{{LANGUAGE}}"
  LIB_EXT=$(just _ffi-lib-ext)

  echo "📦 Copying library to $LANG bindings directory..."
  cp target/debug/libcdk_ffi.$LIB_EXT target/bindings/$LANG/

  cd target/bindings/$LANG
  echo "🧪 Testing $LANG bindings..."

  case "$LANG" in
    python)
      python3 -c "import cdk_ffi; print('✅ Python bindings work!')"
      ;;
    *)
      echo "✅ $LANG bindings generated (manual testing required)"
      ;;
  esac

# Test Python bindings (shorthand)
ffi-test-python:
  just ffi-test-bindings python

# Run live Python FFI tests against testnut.cashudevkit.org
ffi-test-live-python:
  #!/usr/bin/env bash
  set -euo pipefail

  if [[ -z "${CDK_PYTHON_BINDINGS_DIR:-}" ]] && command -v nix >/dev/null 2>&1; then
    CDK_PYTHON_BINDINGS_DIR=$(nix build -L .#cdk-ffi-python --no-link --print-out-paths)
    export CDK_PYTHON_BINDINGS_DIR
  fi

  export CDK_PYTHON_TEST_MINT_URL="${CDK_PYTHON_TEST_MINT_URL:-https://testnut.cashudevkit.org}"
  echo "🧪 Running live Python FFI tests against ${CDK_PYTHON_TEST_MINT_URL}..."
  just test-python -m live

# Trigger all FFI binding releases (Dart, Kotlin, Swift, Go, Python)
ffi-release-all VERSION:
  #!/usr/bin/env bash
  set -euo pipefail

  echo "🚀 Triggering all FFI binding releases..."
  echo "   Version: {{VERSION}}"
  echo "   Tag: v{{VERSION}}"

  gh workflow run "FFI - Publish All Bindings" \
    --repo cashubtc/cdk \
    --ref "v{{VERSION}}" \
    --field release_tag="v{{VERSION}}" \
    --field cdk_ref="v{{VERSION}}"

  echo "✅ All FFI binding workflows triggered successfully!"

# Trigger Dart Package release workflow
ffi-release-dart VERSION:
  #!/usr/bin/env bash
  set -euo pipefail

  echo "🚀 Triggering Dart bindings workflow..."
  echo "   Version: {{VERSION}}"
  echo "   Tag: v{{VERSION}}"

  gh workflow run "FFI - Dart Bindings" \
    --repo cashubtc/cdk \
    --ref "v{{VERSION}}" \
    --field release_tag="v{{VERSION}}"

  echo "✅ Dart workflow triggered successfully!"

# Trigger Swift Package release workflow
ffi-release-swift VERSION:
  #!/usr/bin/env bash
  set -euo pipefail

  echo "🚀 Triggering FFI - Swift Bindings workflow..."
  echo "   Version: {{VERSION}}"

  # Trigger the workflow using GitHub CLI
  gh workflow run "FFI - Swift Bindings" \
    --repo cashubtc/cdk \
    --ref "v{{VERSION}}" \
    --field release_tag="v{{VERSION}}" \
    --field cdk_ref="v{{VERSION}}"

  echo "✅ Swift workflow triggered successfully!"

# Trigger Kotlin Package release workflow
ffi-release-kotlin VERSION:
  #!/usr/bin/env bash
  set -euo pipefail

  echo "🚀 Triggering Kotlin bindings workflow..."
  echo "   Version: {{VERSION}}"
  echo "   CDK Ref: v{{VERSION}}"

  # Trigger the workflow using GitHub CLI
  gh workflow run "FFI - Kotlin Bindings" \
    --repo cashubtc/cdk \
    --ref "v{{VERSION}}" \
    --field release_tag="v{{VERSION}}" \
    --field cdk_ref="v{{VERSION}}"

  echo "✅ Kotlin workflow triggered successfully!"

# Generate Go FFI bindings
binding-go:
  #!/usr/bin/env bash
  set -euo pipefail
  cd "{{justfile_directory()}}"
  LIB_EXT=$(just _ffi-lib-ext)
  result=$(nix build .#go-bindings --print-out-paths --no-link)
  rm -rf target/bindings/go
  mkdir -p target/bindings/go target/release
  cp -r "$result"/bindings/* target/bindings/go/
  cp "$result/lib/libcdk_ffi_go.${LIB_EXT}" target/release/
  chmod -R u+w target/bindings/go target/release/libcdk_ffi_go.${LIB_EXT}

# Run Go binding tests
test-go:
  #!/usr/bin/env bash
  set -euo pipefail
  cd "{{justfile_directory()}}"
  export CGO_ENABLED=1
  export GO111MODULE=off
  export CGO_LDFLAGS="-L{{justfile_directory()}}/target/release -lcdk_ffi_go"
  export LD_LIBRARY_PATH="{{justfile_directory()}}/target/release"
  BINDINGS_DIR="target/bindings/go/cdkffi"

  echo "🧪 Testing Go bindings compile..."
  cd "$BINDINGS_DIR"
  go build .
  echo "✅ Go bindings compile successfully!"

  echo "🧪 Running Go binding tests..."
  cp "{{justfile_directory()}}/bindings/go/cdk_test.go" .
  go test -v -count=1 -timeout 120s .
  echo "✅ Go binding tests passed!"

# Trigger Go Bindings release workflow
ffi-release-go VERSION:
  #!/usr/bin/env bash
  set -euo pipefail

  echo "🚀 Triggering Go bindings workflow..."
  echo "   Version: {{VERSION}}"
  echo "   Tag: v{{VERSION}}"

  gh workflow run "FFI - Go Bindings" \
    --repo cashubtc/cdk \
    --ref "v{{VERSION}}" \
    --field release_tag="v{{VERSION}}" \
    --field cdk_ref="v{{VERSION}}"

  echo "✅ Go workflow triggered successfully!"

# Generate Dart FFI bindings via nix
binding-dart:
  #!/usr/bin/env bash
  set -euo pipefail
  cd "{{justfile_directory()}}"
  result=$(nix build .#dart-bindings --print-out-paths --no-link)
  cp -r "$result"/* bindings/dart/
  chmod -R u+w bindings/dart/lib/src/generated/ bindings/dart/prebuilt/

# Run Dart binding tests
test-dart:
  #!/usr/bin/env bash
  set -euo pipefail
  cd "{{justfile_directory()}}"
  cp rust-toolchain.toml bindings/dart/rust/rust-toolchain.toml
  trap 'rm -f bindings/dart/rust/rust-toolchain.toml' EXIT
  cd bindings/dart
  dart test

# Generate Kotlin JVM bindings via nix
binding-kotlin:
  #!/usr/bin/env bash
  set -euo pipefail
  cd "{{justfile_directory()}}"
  result=$(nix build .#kotlin-bindings --print-out-paths --no-link)
  cp -r "$result"/* bindings/kotlin/
  chmod -R u+w bindings/kotlin

# Run Kotlin binding tests
test-kotlin:
  #!/usr/bin/env bash
  set -euo pipefail
  cd "{{justfile_directory()}}/bindings/kotlin"
  ./gradlew -PcdkJvmOnly=true :cdk-jvm:test

# Generate Swift bindings and the local SPM package
binding-swift *ARGS="--release":
  just ffi-generate-swift {{ARGS}}

# Run Swift binding tests
test-swift:
  #!/usr/bin/env bash
  set -euo pipefail
  cd "{{justfile_directory()}}"

  # Determine which build dir contains the dylib
  if [[ -f target/release/libcdk_ffi.dylib ]] || [[ -f target/release/libcdk_ffi.so ]]; then
    LIB_DIR="$PWD/target/release"
  else
    LIB_DIR="$PWD/target/debug"
  fi

  if [[ "$(uname)" == "Darwin" ]]; then
    # Use env -i to fully escape the Nix environment. The Nix shell injects
    # SDK paths and compiler flags that conflict with the Xcode Swift compiler.
    env -i \
      HOME="$HOME" \
      PATH="/usr/bin:/bin:/usr/sbin:/sbin" \
      SDKROOT="$(/usr/bin/xcrun --sdk macosx --show-sdk-path)" \
      DEVELOPER_DIR="$(/usr/bin/xcode-select -p)" \
      DYLD_LIBRARY_PATH="$LIB_DIR" \
      /usr/bin/swift test
  else
    DYLD_LIBRARY_PATH="$LIB_DIR" swift test
  fi

# Build the Python wheel for the host platform
binding-python:
  #!/usr/bin/env bash
  set -euo pipefail
  cd "{{justfile_directory()}}"

  case "$(uname -s)" in
    Darwin) LIB_EXT=dylib ;;
    MINGW*|MSYS*|CYGWIN*)
      echo "error: Windows is not a supported platform for the Python bindings." >&2
      echo "  Wheels are built for Linux and macOS only; see bindings/python/README.md." >&2
      exit 1
      ;;
    *)      LIB_EXT=so ;;
  esac

  PKG_DIR="bindings/python/src/cdk"
  # uniffi names the library it loads after the cdk-ffi namespace rather than
  # the wrapper crate, so the built cdylib is renamed on the way into the
  # package.
  # Absolute: the wheel build below runs from bindings/python, and the wheel
  # tag is read back off this file from there.
  INSTALLED="${PWD}/${PKG_DIR}/libcdk_ffi.${LIB_EXT}"

  if [[ -n "${CDK_PYTHON_BINDINGS_DIR:-}" ]]; then
    echo "📦 Using prebuilt cdk-ffi-python bindings from ${CDK_PYTHON_BINDINGS_DIR}..."
    BUILT="${CDK_PYTHON_BINDINGS_DIR}/libcdk_ffi_python.${LIB_EXT}"
    GENERATED="${CDK_PYTHON_BINDINGS_DIR}/cdk_ffi.py"
    if [[ ! -f "$BUILT" ]]; then
      echo "error: prebuilt library not found at $BUILT" >&2
      exit 1
    fi
    if [[ ! -f "$GENERATED" ]]; then
      echo "error: prebuilt bindings not found at $GENERATED" >&2
      exit 1
    fi
  else
    echo "🔨 Building cdk-ffi-python..."
    # Plain release, unlike the release workflow's release-ffi: the LTO that
    # profile turns on costs minutes and changes nothing a local wheel is for.
    #
    # The cdylib path comes out of cargo's own JSON: a configured target triple
    # (CARGO_BUILD_TARGET, or build.target in any config.toml) moves the artifact
    # under target/<triple>/, which an assumed path does not survive.
    BUILT=$(cargo build --locked --release -p cdk-ffi-python --message-format=json-render-diagnostics \
      | python3 -c 'import json,sys; libs=[f for line in sys.stdin for msg in [json.loads(line)] if msg.get("reason") == "compiler-artifact" and (msg.get("target") or {}).get("name") == "cdk_ffi_python" for f in msg.get("filenames") or [] if f.endswith(sys.argv[1])]; print(libs[-1] if libs else "")' ".${LIB_EXT}")

    if [[ ! -f "$BUILT" ]]; then
      echo "error: cargo reported no cdk-ffi-python cdylib ending in .${LIB_EXT}" >&2
      exit 1
    fi

    # The Linux platform tag below is read off the interpreter rather than off the
    # library, so a foreign triple would hand pip a wheel tagged for the host with
    # a library it cannot load. Refuse it here instead.
    HOST_TRIPLE=$(rustc -vV | awk '/^host:/ { print $2 }')
    TARGET_DIR=$(cargo metadata --format-version 1 --no-deps \
      | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')
    case "${BUILT#"${TARGET_DIR}"/}" in
      release/* | "${HOST_TRIPLE}"/release/*) ;;
      *)
        echo "error: $BUILT was not built for the host triple $HOST_TRIPLE." >&2
        echo "  This recipe builds the wheel for the machine it runs on;" >&2
        echo "  cross-built wheels come from the release workflow." >&2
        exit 1
        ;;
    esac

    echo "🔨 Generating Python bindings..."
    rm -rf bindings/python/generated-bindings
    mkdir -p bindings/python/generated-bindings
    cargo run --locked --release -p cdk-ffi-python --bin uniffi-bindgen-python -- \
      generate \
      --library "$BUILT" \
      --language python \
      --out-dir bindings/python/generated-bindings \
      --no-format
    GENERATED="bindings/python/generated-bindings/cdk_ffi.py"
  fi

  if ! grep -q "class Wallet" "$GENERATED"; then
    echo "error: uniffi-bindgen produced no usable bindings." >&2
    echo "  It reads the component interface from the library's symbol table," >&2
    echo "  so a fully stripped build yields nothing. Strip after generating," >&2
    echo "  never through the cargo profile." >&2
    exit 1
  fi

  echo "📦 Assembling the package..."
  rm -rf bindings/python/build bindings/python/dist
  find bindings/python -name '*.egg-info' -type d -prune -exec rm -rf {} +
  rm -f "${PKG_DIR}/cdk_ffi.py"
  find "$PKG_DIR" -type f \
    \( -name '*.so' -o -name '*.dylib' \) -delete
  cp "$GENERATED" "${PKG_DIR}/cdk_ffi.py"
  cp "$BUILT" "$INSTALLED"
  # Prebuilt files copied out of the Nix store are read-only, which would block
  # strip and subsequent runs from overwriting them.
  chmod u+w "${PKG_DIR}/cdk_ffi.py" "$INSTALLED"

  # Best effort: a missing strip costs size, not correctness.
  if command -v strip >/dev/null 2>&1; then
    case "$(uname -s)" in
      Darwin) strip -S "$INSTALLED" ;;
      *)      strip --strip-all "$INSTALLED" ;;
    esac
  else
    echo "note: strip not found, shipping an unstripped library"
  fi

  cd bindings/python

  # The nix ffi shell already provides build, setuptools and wheel. Elsewhere
  # the system interpreter is often externally managed and refuses installs, so
  # fall back to a throwaway venv rather than touching it.
  if python3 -c 'import build, wheel' 2>/dev/null; then
    PY=python3
  else
    BUILD_VENV=".build-venv"
    # Check that the venv actually works rather than that it merely exists: a
    # copied or half-installed one has absolute paths pointing somewhere else.
    if ! "$BUILD_VENV/bin/python" -c 'import build, wheel' 2>/dev/null; then
      rm -rf "$BUILD_VENV"
      python3 -m venv "$BUILD_VENV"
      "$BUILD_VENV/bin/pip" install --quiet --upgrade pip "build" "wheel>=0.42"
    fi
    PY="$BUILD_VENV/bin/python"
  fi

  BUILD_ARGS=(--wheel)
  # Use pinned build dependencies offline when setuptools>=77 (required by
  # pyproject.toml) is already present in $PY, avoiding a PyPI venv fetch.
  if "$PY" -c 'import importlib.metadata, setuptools; raise SystemExit(0 if int(importlib.metadata.version("setuptools").split(".")[0]) >= 77 else 1)' 2>/dev/null; then
    BUILD_ARGS+=(--no-isolation)
  fi

  echo "📦 Building wheel..."
  "$PY" -m build "${BUILD_ARGS[@]}"

  # The library is loaded with ctypes rather than linked as a CPython
  # extension, so the wheel is valid for any Python 3 and is retagged to say so.
  #
  # On macOS the platform tag comes off the library cargo just built, not from
  # sysconfig, which describes the interpreter: a universal2 Python reports two
  # architectures for this single-arch dylib, and reports the macOS version
  # Python itself targets rather than the deployment target Rust stamped. Either
  # mismatch hands pip a wheel it cannot load, or refuses one it could.
  case "$(uname -s)" in
    Darwin)
      ARCHS=$(lipo -archs "$INSTALLED")
      if [[ "$ARCHS" == *" "* ]]; then
        echo "error: $INSTALLED carries architectures '$ARCHS'; expected one" >&2
        exit 1
      fi

      # Which load command carries the minimum depends on the deployment
      # target: arm64 builds get LC_BUILD_VERSION, older x86_64 ones still get
      # LC_VERSION_MIN_MACOSX.
      MINOS=$(vtool -show-build "$INSTALLED" | awk '
        $1 == "cmd" && $2 == "LC_BUILD_VERSION"      { key = "minos";   next }
        $1 == "cmd" && $2 == "LC_VERSION_MIN_MACOSX" { key = "version"; next }
        key != "" && $1 == key                       { print $2; exit }
      ')
      if [[ -z "$MINOS" ]]; then
        echo "error: no macOS version load command in $INSTALLED" >&2
        exit 1
      fi

      IFS=. read -r MAJOR MINOR _ <<< "$MINOS"
      PLATFORM="macosx_${MAJOR}_${MINOR:-0}_${ARCHS}"
      ;;
    *)
      PLATFORM=$("$PY" -c 'import sysconfig; print(sysconfig.get_platform().replace("-", "_").replace(".", "_"))')
      ;;
  esac
  echo "   Platform tag: $PLATFORM"
  "$PY" -m wheel tags \
    --python-tag py3 \
    --abi-tag none \
    --platform-tag "$PLATFORM" \
    --remove \
    dist/*.whl

  echo "✅ Wheel built:"
  ls -1 dist/*.whl

# Run Python binding tests against the built wheel
test-python *ARGS: binding-python
  #!/usr/bin/env bash
  set -euo pipefail
  cd "{{justfile_directory()}}/bindings/python"

  # Installed into a plain directory rather than a venv: nixpkgs builds CPython
  # --without-ensurepip, so a venv there cannot bootstrap pip, and pip's
  # --target path is also the one that skips the EXTERNALLY-MANAGED marker.
  SITE=$(mktemp -d)
  trap 'rm -rf "$SITE"' EXIT

  if ! python3 -m pip --version >/dev/null 2>&1; then
    echo "error: python3 has no pip." >&2
    echo "  Install it, or run inside 'nix develop .#ffi'." >&2
    exit 1
  fi

  echo "🧪 Installing wheel..."
  python3 -m pip install --quiet --no-index --target "$SITE" dist/*.whl
  if ! python3 -c 'import pytest, pytest_asyncio' 2>/dev/null; then
    python3 -m pip install --quiet --target "$SITE" -r requirements-dev.txt
  fi

  # Run from outside the package directory so the tests import the installed
  # package, never the source tree next to them.
  echo "🧪 Running Python binding tests..."
  PYTEST_ARGS=("$PWD/tests" "-c" "$PWD/pytest.ini" "--rootdir" "$PWD")
  (cd "$SITE" && PYTHONPATH="$SITE" python3 -m pytest "${PYTEST_ARGS[@]}" -q "$@")

  PYTHONPATH="$SITE" just examples-python
  echo "✅ Python binding tests passed!"

# Run the offline Python examples as a smoke check
examples-python PYTHON="python3":
  #!/usr/bin/env bash
  set -euo pipefail
  cd "{{justfile_directory()}}/bindings/python"

  if ! "{{PYTHON}}" -c "import cdk" 2>/dev/null; then
    echo "❌ The cdk package is not installed for {{PYTHON}}."
    echo "   Run 'just test-python', which builds the wheel and runs these against it,"
    echo "   or install the wheel yourself: pip install bindings/python/dist/*.whl"
    exit 1
  fi

  echo "🧪 Running offline Python examples..."
  for example in examples/wallet_setup.py examples/token_inspect.py examples/transaction_history.py; do
    echo "  → $example"
    "{{PYTHON}}" "$example" > /dev/null
  done
  echo "✅ Offline examples ran successfully!"

# Trigger Python Bindings release workflow (PUBLISH_TARGET: auto, none, test-pypi, pypi)
ffi-release-python VERSION PUBLISH_TARGET="auto":
  #!/usr/bin/env bash
  set -euo pipefail

  echo "🚀 Triggering Python bindings workflow..."
  echo "   Version: {{VERSION}}"
  echo "   Tag: v{{VERSION}}"
  echo "   Publish target: {{PUBLISH_TARGET}}"

  gh workflow run "FFI - Python Bindings" \
    --repo cashubtc/cdk \
    --ref "v{{VERSION}}" \
    --field release_tag="v{{VERSION}}" \
    --field cdk_ref="v{{VERSION}}" \
    --field publish_target="{{PUBLISH_TARGET}}"

  echo "✅ Python workflow triggered successfully!"
