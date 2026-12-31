#!/usr/bin/env bash

# Interactive Regtest Environment for CDK with Direct Process Management
# Supports CLI flags, environment variables (CDK_REGTEST_*), and .env files.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

source "$SCRIPT_DIR/regtest_config.sh"

# Parse CLI flags, load .env file, apply defaults, and validate
regtest_parse_and_resolve "$PROJECT_ROOT" "$@"

case "$CDK_REGTEST_ACTION" in
    help)
        regtest_show_usage
        exit 0
        ;;
    setup)
        exec bash "$SCRIPT_DIR/regtest_setup.sh"
        ;;
    print-config)
        regtest_print_config
        exit 0
        ;;
esac

# Function to wait for HTTP endpoint
wait_for_endpoint() {
    local url=$1
    local timeout=${2:-60}
    local pid=${3:-}
    local start_time
    start_time=$(date +%s)

    while true; do
        local current_time
        current_time=$(date +%s)
        local elapsed_time=$((current_time - start_time))

        if [ "$elapsed_time" -ge "$timeout" ]; then
            echo "❌ Timeout waiting for $url"
            return 1
        fi

        if [ -n "$pid" ] && ! kill -0 "$pid" 2>/dev/null; then
            echo "❌ Process $pid exited while waiting for $url"
            return 1
        fi

        local http_status
        http_status=$(curl -o /dev/null -s -w "%{http_code}" "$url" 2>/dev/null || echo "000")

        if [ "$http_status" -eq 200 ]; then
            echo "✓ $url is ready"
            return 0
        fi

        sleep 2
    done
}

CDK_REGTEST_PID=""
CDK_MINTD_PID=""
CDK_MINTD_LND_PID=""
CDK_MINTD_LDK_PID=""
CDK_ITESTS_DIR=""

# Function to perform cleanup
cleanup() {
    echo "Cleaning up..."

    # Remove state file for other sessions
    rm -f "$CDK_REGTEST_ENV_STATE_FILE"

    local pid
    for pid in "$CDK_MINTD_PID" "$CDK_MINTD_LND_PID" "$CDK_MINTD_LDK_PID"; do
        if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
            kill -2 "$pid" 2>/dev/null || true
            wait "$pid" 2>/dev/null || true
        fi
    done

    if [ -n "$CDK_REGTEST_PID" ] && kill -0 "$CDK_REGTEST_PID" 2>/dev/null; then
        echo "Killing the cdk regtest"
        kill -2 "$CDK_REGTEST_PID" 2>/dev/null || true
        wait "$CDK_REGTEST_PID" 2>/dev/null || true
    fi

    echo "Environment terminated"

    if [ -n "$CDK_ITESTS_DIR" ]; then
        if [ "$CDK_REGTEST_KEEP_DATA" = "true" ]; then
            echo "Preserving regtest directory: $CDK_ITESTS_DIR"
        else
            rm -rf "$CDK_ITESTS_DIR"
            echo "Temp directory removed: $CDK_ITESTS_DIR"
        fi
    fi
}

# Set up trap to call cleanup on script exit
trap cleanup EXIT

export CDK_TEST_REGTEST=1

# Check for mprocs when running in TUI mode
if [ "$CDK_REGTEST_HEADLESS" != "true" ] && ! command -v mprocs >/dev/null 2>&1; then
    echo "⚠️  mprocs not found - this tool is required for TUI process management"
    echo "Install it with: cargo install mprocs (or pass --headless)"
    echo
    read -p "Would you like to install mprocs now? (y/n): " -n 1 -r
    echo
    if [[ $REPLY =~ ^[Yy]$ ]]; then
        echo "Installing mprocs..."
        if cargo install mprocs; then
            echo "✓ mprocs installed successfully"
        else
            echo "❌ Failed to install mprocs."
            exit 1
        fi
    else
        echo "❌ mprocs is required for TUI mode. Re-run with --headless or install mprocs."
        exit 1
    fi
    echo
fi

# Create or reuse working directory
if [ -n "$CDK_REGTEST_WORK_DIR" ]; then
    mkdir -p "$CDK_REGTEST_WORK_DIR"
    export CDK_ITESTS_DIR="$CDK_REGTEST_WORK_DIR"
else
    export CDK_ITESTS_DIR
    CDK_ITESTS_DIR=$(mktemp -d)
fi

if [[ ! -d "$CDK_ITESTS_DIR" ]]; then
    echo "Failed to create working directory: $CDK_ITESTS_DIR"
    exit 1
fi

export CDK_MINTD_DATABASE="$CDK_REGTEST_DB"
export CDK_ITESTS_MINT_ADDR="$CDK_REGTEST_HOST"
export CDK_ITESTS_MINT_PORT_0="$CDK_REGTEST_CLN_MINT_PORT"
export CDK_ITESTS_MINT_PORT_1="$CDK_REGTEST_LND_MINT_PORT"
export CDK_ITESTS_MINT_PORT_2="$CDK_REGTEST_LDK_MINT_PORT"

echo "=============================================="
echo "Starting CDK Regtest Environment"
echo "=============================================="
if [ -n "$CDK_REGTEST_LOADED_ENV_FILE" ]; then
    echo "Config file:    $CDK_REGTEST_LOADED_ENV_FILE"
fi
echo "Work directory: $CDK_ITESTS_DIR (keep on exit: $CDK_REGTEST_KEEP_DATA)"
echo "Database type:  $CDK_REGTEST_DB"
echo "Listen host:    $CDK_REGTEST_HOST"
echo "Enabled mints:  $CDK_REGTEST_MINTS"
echo "Runtime mode:   $([ "$CDK_REGTEST_HEADLESS" = "true" ] && echo "headless" || echo "mprocs")"
echo

# Build the necessary binaries
if [ "$CDK_REGTEST_SKIP_BUILD" != "true" ]; then
    echo "Building binaries..."
    cargo build -p cdk-integration-tests --bin start_regtest
    if regtest_mint_enabled ldk; then
        cargo build --bin cdk-mintd --features ldk-node
    elif regtest_mint_enabled cln || regtest_mint_enabled lnd; then
        cargo build --bin cdk-mintd
    fi
else
    echo "Skipping cargo build (--skip-build)"
fi

# Clean up any leftover pipe/signal files when reusing a persistent work dir
rm -f "$CDK_ITESTS_DIR/progress_pipe" "$CDK_ITESTS_DIR/signal_received"
mkfifo "$CDK_ITESTS_DIR/progress_pipe"

# Assemble start_regtest arguments
START_REGTEST_ARGS=(
    --enable-logging
    --bitcoind-rpc-host "$CDK_REGTEST_BITCOIND_RPC_HOST"
    --bitcoind-rpc-port "$CDK_REGTEST_BITCOIND_RPC_PORT"
    --bitcoind-rpc-user "$CDK_REGTEST_BITCOIND_RPC_USER"
    --bitcoind-rpc-password "$CDK_REGTEST_BITCOIND_RPC_PASSWORD"
    --zmq-raw-block-port "$CDK_REGTEST_ZMQ_RAW_BLOCK_PORT"
    --zmq-raw-tx-port "$CDK_REGTEST_ZMQ_RAW_TX_PORT"
    --initial-blocks "$CDK_REGTEST_INITIAL_BLOCKS"
    --cln1-port "$CDK_REGTEST_CLN1_PORT"
    --cln2-port "$CDK_REGTEST_CLN2_PORT"
    --lnd1-port "$CDK_REGTEST_LND1_PORT"
    --lnd1-rpc-port "$CDK_REGTEST_LND1_RPC_PORT"
    --lnd2-port "$CDK_REGTEST_LND2_PORT"
    --lnd2-rpc-port "$CDK_REGTEST_LND2_RPC_PORT"
    --ldk-setup-port "$CDK_REGTEST_LDK_SETUP_PORT"
)

if [ "$CDK_REGTEST_SKIP_LN" = "true" ]; then
    START_REGTEST_ARGS+=(--skip-ln)
elif ! regtest_mint_enabled ldk; then
    START_REGTEST_ARGS+=(--skip-ldk)
fi

START_REGTEST_ARGS+=("$CDK_ITESTS_DIR")

echo "Starting regtest network (Bitcoin + Lightning nodes)..."
cargo run --bin start_regtest -- "${START_REGTEST_ARGS[@]}" &
export CDK_REGTEST_PID=$!

# Start reading from pipe in background
(while read -r line; do
    case "$line" in
        "checkpoint1")
            echo "✓ Regtest network is ready"
            touch "$CDK_ITESTS_DIR/signal_received"
            exit 0
            ;;
    esac
done < "$CDK_ITESTS_DIR/progress_pipe") &

# Wait for regtest setup (up to 220 seconds)
echo "Waiting for regtest network to be ready..."
for ((i=0; i<220; i++)); do
    if [ -f "$CDK_ITESTS_DIR/signal_received" ]; then
        break
    fi
    if ! kill -0 "$CDK_REGTEST_PID" 2>/dev/null; then
        echo "❌ start_regtest exited unexpectedly"
        exit 1
    fi
    sleep 1
done

if [ ! -f "$CDK_ITESTS_DIR/signal_received" ]; then
    echo "❌ Timeout waiting for regtest network"
    exit 1
fi

export CDK_TEST_MINT_URL=""
export CDK_TEST_MINT_URL_2=""
export CDK_TEST_MINT_URL_3=""

# Configure CLN Mint
if regtest_mint_enabled cln; then
    mkdir -p "$CDK_ITESTS_DIR/cln_mint"
    export CDK_TEST_MINT_URL="http://$CDK_REGTEST_HOST:$CDK_REGTEST_CLN_MINT_PORT"

    cat > "$CDK_ITESTS_DIR/cln_mint/config.toml" << EOF
[info]
url = "$CDK_TEST_MINT_URL"
listen_host = "$CDK_REGTEST_HOST"
listen_port = $CDK_REGTEST_CLN_MINT_PORT
mnemonic = "env:CDK_MINTD_MNEMONIC"
input_fee_ppk = $CDK_REGTEST_INPUT_FEE_PPK

[info.logging]
output = "$CDK_REGTEST_LOG_OUTPUT"
console_level = "$CDK_REGTEST_CONSOLE_LOG_LEVEL"
file_level = "$CDK_REGTEST_FILE_LOG_LEVEL"

[database]
engine = "$CDK_REGTEST_DB"

[database.postgres]
url = "env:CDK_MINTD_DATABASE_URL"

[[payment_backend]]
backend = "cln"
unit = "sat"

[cln]
rpc_path = "$CDK_ITESTS_DIR/cln/one/regtest/lightning-rpc"

[onchain]
onchain_backend = "bdk"

[bdk]
mnemonic = "env:CDK_MINTD_MNEMONIC"
network = "regtest"
chain_source_type = "bitcoinrpc"
bitcoind_rpc_host = "$CDK_REGTEST_BITCOIND_RPC_HOST"
bitcoind_rpc_port = $CDK_REGTEST_BITCOIND_RPC_PORT
bitcoind_rpc_user = "$CDK_REGTEST_BITCOIND_RPC_USER"
bitcoind_rpc_password = "env:CDK_REGTEST_BITCOIND_RPC_PASSWORD"
num_confs = $CDK_REGTEST_BDK_NUM_CONFS
EOF

    cat > "$CDK_ITESTS_DIR/start_cln_mint.sh" << EOF
#!/usr/bin/env bash
set -e

cd "$PROJECT_ROOT"
export CDK_MINTD_WORK_DIR="$CDK_ITESTS_DIR/cln_mint"
export CDK_MINTD_MNEMONIC="$CDK_REGTEST_CLN_MNEMONIC"
export RUST_BACKTRACE=1
export CDK_MINTD_DATABASE="$CDK_REGTEST_DB"
export CDK_MINTD_DATABASE_URL="$CDK_REGTEST_CLN_POSTGRES_URL"
export CDK_REGTEST_BITCOIND_RPC_PASSWORD="$CDK_REGTEST_BITCOIND_RPC_PASSWORD"

echo "Starting CLN Mint on $CDK_REGTEST_HOST:$CDK_REGTEST_CLN_MINT_PORT..."
echo "Project root: $PROJECT_ROOT"
echo "Working directory: \$CDK_MINTD_WORK_DIR"
echo "Database type: \$CDK_MINTD_DATABASE"
echo "---"

if ! cargo run --bin cdk-mintd -- --work-dir "\$CDK_MINTD_WORK_DIR" config show >/dev/null 2>&1; then
    cargo run --bin cdk-mintd -- --work-dir "\$CDK_MINTD_WORK_DIR" config init --new-mint --file "\$CDK_MINTD_WORK_DIR/config.toml"
fi

exec cargo run --bin cdk-mintd -- --work-dir "\$CDK_MINTD_WORK_DIR"
EOF
    chmod +x "$CDK_ITESTS_DIR/start_cln_mint.sh"
fi

# Configure LND Mint
if regtest_mint_enabled lnd; then
    mkdir -p "$CDK_ITESTS_DIR/lnd_mint"
    export CDK_TEST_MINT_URL_2="http://$CDK_REGTEST_HOST:$CDK_REGTEST_LND_MINT_PORT"

    cat > "$CDK_ITESTS_DIR/lnd_mint/config.toml" << EOF
[info]
url = "$CDK_TEST_MINT_URL_2"
listen_host = "$CDK_REGTEST_HOST"
listen_port = $CDK_REGTEST_LND_MINT_PORT
mnemonic = "env:CDK_MINTD_MNEMONIC"
input_fee_ppk = $CDK_REGTEST_INPUT_FEE_PPK

[info.logging]
output = "$CDK_REGTEST_LOG_OUTPUT"
console_level = "$CDK_REGTEST_CONSOLE_LOG_LEVEL"
file_level = "$CDK_REGTEST_FILE_LOG_LEVEL"

[database]
engine = "$CDK_REGTEST_DB"

[database.postgres]
url = "env:CDK_MINTD_DATABASE_URL"

[[payment_backend]]
backend = "lnd"
unit = "sat"

[lnd]
address = "https://localhost:$CDK_REGTEST_LND2_RPC_PORT"
cert_file = "$CDK_ITESTS_DIR/lnd/two/tls.cert"
macaroon_file = "$CDK_ITESTS_DIR/lnd/two/data/chain/bitcoin/regtest/admin.macaroon"

[onchain]
onchain_backend = "bdk"

[bdk]
mnemonic = "env:CDK_MINTD_MNEMONIC"
network = "regtest"
chain_source_type = "bitcoinrpc"
bitcoind_rpc_host = "$CDK_REGTEST_BITCOIND_RPC_HOST"
bitcoind_rpc_port = $CDK_REGTEST_BITCOIND_RPC_PORT
bitcoind_rpc_user = "$CDK_REGTEST_BITCOIND_RPC_USER"
bitcoind_rpc_password = "env:CDK_REGTEST_BITCOIND_RPC_PASSWORD"
num_confs = $CDK_REGTEST_BDK_NUM_CONFS
EOF

    cat > "$CDK_ITESTS_DIR/start_lnd_mint.sh" << EOF
#!/usr/bin/env bash
set -e

cd "$PROJECT_ROOT"
export CDK_MINTD_WORK_DIR="$CDK_ITESTS_DIR/lnd_mint"
export CDK_MINTD_MNEMONIC="$CDK_REGTEST_LND_MNEMONIC"
export RUST_BACKTRACE=1
export CDK_MINTD_DATABASE="$CDK_REGTEST_DB"
export CDK_MINTD_DATABASE_URL="$CDK_REGTEST_LND_POSTGRES_URL"
export CDK_REGTEST_BITCOIND_RPC_PASSWORD="$CDK_REGTEST_BITCOIND_RPC_PASSWORD"

echo "Starting LND Mint on $CDK_REGTEST_HOST:$CDK_REGTEST_LND_MINT_PORT..."
echo "Project root: $PROJECT_ROOT"
echo "Working directory: \$CDK_MINTD_WORK_DIR"
echo "Database type: \$CDK_MINTD_DATABASE"
echo "---"

if ! cargo run --bin cdk-mintd -- --work-dir "\$CDK_MINTD_WORK_DIR" config show >/dev/null 2>&1; then
    cargo run --bin cdk-mintd -- --work-dir "\$CDK_MINTD_WORK_DIR" config init --new-mint --file "\$CDK_MINTD_WORK_DIR/config.toml"
fi

exec cargo run --bin cdk-mintd -- --work-dir "\$CDK_MINTD_WORK_DIR"
EOF
    chmod +x "$CDK_ITESTS_DIR/start_lnd_mint.sh"
fi

# Configure LDK Node Mint
if regtest_mint_enabled ldk; then
    mkdir -p "$CDK_ITESTS_DIR/ldk_node_mint"
    export CDK_TEST_MINT_URL_3="http://$CDK_REGTEST_HOST:$CDK_REGTEST_LDK_MINT_PORT"

    cat > "$CDK_ITESTS_DIR/ldk_node_mint/config.toml" << EOF
[info]
url = "$CDK_TEST_MINT_URL_3"
listen_host = "$CDK_REGTEST_HOST"
listen_port = $CDK_REGTEST_LDK_MINT_PORT
mnemonic = "env:CDK_MINTD_MNEMONIC"
input_fee_ppk = $CDK_REGTEST_INPUT_FEE_PPK

[info.logging]
output = "$CDK_REGTEST_LOG_OUTPUT"
console_level = "$CDK_REGTEST_CONSOLE_LOG_LEVEL"
file_level = "$CDK_REGTEST_FILE_LOG_LEVEL"

[database]
engine = "$CDK_REGTEST_DB"

[database.postgres]
url = "env:CDK_MINTD_DATABASE_URL"

[[payment_backend]]
backend = "ldk-node"
unit = "sat"

[ldk_node]
bitcoin_network = "regtest"
chain_source_type = "bitcoinrpc"
bitcoind_rpc_host = "$CDK_REGTEST_BITCOIND_RPC_HOST"
bitcoind_rpc_port = $CDK_REGTEST_BITCOIND_RPC_PORT
bitcoind_rpc_user = "$CDK_REGTEST_BITCOIND_RPC_USER"
bitcoind_rpc_password = "env:CDK_REGTEST_BITCOIND_RPC_PASSWORD"
storage_dir_path = "$CDK_ITESTS_DIR/ldk_mint"
ldk_node_host = "127.0.0.1"
ldk_node_port = $CDK_REGTEST_LDK_NODE_PORT
fee_percent = $CDK_REGTEST_LDK_FEE_PERCENT
reserve_fee_min = $CDK_REGTEST_LDK_RESERVE_FEE_MIN

[onchain]
onchain_backend = "bdk"

[bdk]
mnemonic = "env:CDK_MINTD_MNEMONIC"
network = "regtest"
chain_source_type = "bitcoinrpc"
bitcoind_rpc_host = "$CDK_REGTEST_BITCOIND_RPC_HOST"
bitcoind_rpc_port = $CDK_REGTEST_BITCOIND_RPC_PORT
bitcoind_rpc_user = "$CDK_REGTEST_BITCOIND_RPC_USER"
bitcoind_rpc_password = "env:CDK_REGTEST_BITCOIND_RPC_PASSWORD"
num_confs = $CDK_REGTEST_BDK_NUM_CONFS
EOF

    cat > "$CDK_ITESTS_DIR/start_ldk_node_mint.sh" << EOF
#!/usr/bin/env bash
set -e

cd "$PROJECT_ROOT"
export CDK_MINTD_WORK_DIR="$CDK_ITESTS_DIR/ldk_node_mint"
export CDK_MINTD_MNEMONIC="$CDK_REGTEST_LDK_MNEMONIC"
export RUST_BACKTRACE=1
export CDK_MINTD_DATABASE="$CDK_REGTEST_DB"
export CDK_MINTD_DATABASE_URL="$CDK_REGTEST_LDK_POSTGRES_URL"
export CDK_REGTEST_BITCOIND_RPC_PASSWORD="$CDK_REGTEST_BITCOIND_RPC_PASSWORD"

echo "Starting LDK Node Mint on $CDK_REGTEST_HOST:$CDK_REGTEST_LDK_MINT_PORT..."
echo "Project root: $PROJECT_ROOT"
echo "Working directory: \$CDK_MINTD_WORK_DIR"
echo "Bitcoin RPC: $CDK_REGTEST_BITCOIND_RPC_HOST:$CDK_REGTEST_BITCOIND_RPC_PORT"
echo "LDK Node listen: 127.0.0.1:$CDK_REGTEST_LDK_NODE_PORT"
echo "Storage directory: $CDK_ITESTS_DIR/ldk_mint"
echo "Database type: \$CDK_MINTD_DATABASE"
echo "---"

if ! cargo run --bin cdk-mintd --features ldk-node -- --work-dir "\$CDK_MINTD_WORK_DIR" config show >/dev/null 2>&1; then
    cargo run --bin cdk-mintd --features ldk-node -- --work-dir "\$CDK_MINTD_WORK_DIR" config init --new-mint --file "\$CDK_MINTD_WORK_DIR/config.toml"
fi

exec cargo run --bin cdk-mintd --features ldk-node -- --work-dir "\$CDK_MINTD_WORK_DIR"
EOF
    chmod +x "$CDK_ITESTS_DIR/start_ldk_node_mint.sh"
fi

# Create state file for other terminal sessions
regtest_write_state_file "$CDK_REGTEST_ENV_STATE_FILE"

echo
echo "=============================================="
echo "🎉 CDK Regtest Environment is Ready!"
echo "=============================================="
echo
echo "Network Information:"
echo "  • Bitcoin RPC: $CDK_REGTEST_BITCOIND_RPC_HOST:$CDK_REGTEST_BITCOIND_RPC_PORT (user: $CDK_REGTEST_BITCOIND_RPC_USER)"
if [ "$CDK_REGTEST_SKIP_LN" != "true" ]; then
    echo "  • CLN Node 1:  $CDK_ITESTS_DIR/cln/one/regtest/lightning-rpc"
    echo "  • CLN Node 2:  $CDK_ITESTS_DIR/cln/two/regtest/lightning-rpc"
    echo "  • LND Node 1:  https://localhost:$CDK_REGTEST_LND1_RPC_PORT"
    echo "  • LND Node 2:  https://localhost:$CDK_REGTEST_LND2_RPC_PORT"
fi
echo
echo "CDK Mints:"
[ -n "$CDK_TEST_MINT_URL" ] && echo "  • CLN Mint:       $CDK_TEST_MINT_URL"
[ -n "$CDK_TEST_MINT_URL_2" ] && echo "  • LND Mint:       $CDK_TEST_MINT_URL_2"
[ -n "$CDK_TEST_MINT_URL_3" ] && echo "  • LDK Node Mint:  $CDK_TEST_MINT_URL_3"
if [ "$CDK_REGTEST_MINTS" = "none" ]; then
    echo "  • (none — Bitcoin/LN only)"
fi
echo
echo "Files and Directories:"
echo "  • Working Directory:  $CDK_ITESTS_DIR (keep on exit: $CDK_REGTEST_KEEP_DATA)"
echo "  • State File:         $CDK_REGTEST_ENV_STATE_FILE"
echo "=============================================="

# Headless mode: start enabled mints in background and wait for Ctrl+C
if [ "$CDK_REGTEST_HEADLESS" = "true" ]; then
    if regtest_mint_enabled cln; then
        "$CDK_ITESTS_DIR/start_cln_mint.sh" > "$CDK_ITESTS_DIR/cln_mint/mintd.log" 2>&1 &
        CDK_MINTD_PID=$!
    fi
    if regtest_mint_enabled lnd; then
        "$CDK_ITESTS_DIR/start_lnd_mint.sh" > "$CDK_ITESTS_DIR/lnd_mint/mintd.log" 2>&1 &
        CDK_MINTD_LND_PID=$!
    fi
    if regtest_mint_enabled ldk; then
        "$CDK_ITESTS_DIR/start_ldk_node_mint.sh" > "$CDK_ITESTS_DIR/ldk_node_mint/mintd.log" 2>&1 &
        CDK_MINTD_LDK_PID=$!
    fi

    regtest_write_state_file "$CDK_REGTEST_ENV_STATE_FILE"

    if [ -n "$CDK_TEST_MINT_URL" ]; then
        wait_for_endpoint "$CDK_TEST_MINT_URL/v1/info" 60 "$CDK_MINTD_PID"
    fi
    if [ -n "$CDK_TEST_MINT_URL_2" ]; then
        wait_for_endpoint "$CDK_TEST_MINT_URL_2/v1/info" 60 "$CDK_MINTD_LND_PID"
    fi
    if [ -n "$CDK_TEST_MINT_URL_3" ]; then
        wait_for_endpoint "$CDK_TEST_MINT_URL_3/v1/info" 90 "$CDK_MINTD_LDK_PID"
    fi

    echo
    echo "Headless regtest running. Press Ctrl+C to stop."
    wait "$CDK_REGTEST_PID"
    exit 0
fi

# Wait a moment for everything to settle
sleep 2

# Create mprocs configuration with direct process management
MPROCS_CONFIG="$CDK_ITESTS_DIR/mprocs.yaml"
{
    echo "procs:"
    if regtest_mint_enabled cln; then
        cat << EOF
  cln-mint:
    shell: "$CDK_ITESTS_DIR/start_cln_mint.sh"
    autostart: true
    env:
      CDK_ITESTS_DIR: "$CDK_ITESTS_DIR"
      CDK_MINTD_DATABASE: "$CDK_REGTEST_DB"

EOF
    fi
    if regtest_mint_enabled lnd; then
        cat << EOF
  lnd-mint:
    shell: "$CDK_ITESTS_DIR/start_lnd_mint.sh"
    autostart: true
    env:
      CDK_ITESTS_DIR: "$CDK_ITESTS_DIR"
      CDK_MINTD_DATABASE: "$CDK_REGTEST_DB"

EOF
    fi
    if regtest_mint_enabled ldk; then
        cat << EOF
  ldk-node-mint:
    shell: "$CDK_ITESTS_DIR/start_ldk_node_mint.sh"
    autostart: true
    env:
      CDK_ITESTS_DIR: "$CDK_ITESTS_DIR"
      CDK_MINTD_DATABASE: "$CDK_REGTEST_DB"

EOF
    fi
    cat << EOF
  bitcoind:
    shell: "while [ ! -f $CDK_ITESTS_DIR/bitcoin/regtest/debug.log ]; do sleep 1; done && tail -f $CDK_ITESTS_DIR/bitcoin/regtest/debug.log"
    autostart: true

EOF
    if [ "$CDK_REGTEST_SKIP_LN" != "true" ]; then
        cat << EOF
  cln-one:
    shell: "while [ ! -f $CDK_ITESTS_DIR/cln/one/debug.log ]; do sleep 1; done && tail -f $CDK_ITESTS_DIR/cln/one/debug.log"
    autostart: true

  cln-two:
    shell: "while [ ! -f $CDK_ITESTS_DIR/cln/two/debug.log ]; do sleep 1; done && tail -f $CDK_ITESTS_DIR/cln/two/debug.log"
    autostart: true

  lnd-one:
    shell: "while [ ! -f $CDK_ITESTS_DIR/lnd/one/logs/bitcoin/regtest/lnd.log ]; do sleep 1; done && tail -f $CDK_ITESTS_DIR/lnd/one/logs/bitcoin/regtest/lnd.log"
    autostart: true

  lnd-two:
    shell: "while [ ! -f $CDK_ITESTS_DIR/lnd/two/logs/bitcoin/regtest/lnd.log ]; do sleep 1; done && tail -f $CDK_ITESTS_DIR/lnd/two/logs/bitcoin/regtest/lnd.log"
    autostart: true

EOF
        if regtest_mint_enabled ldk; then
            cat << EOF
  ldk-node:
    shell: "while [ ! -f $CDK_ITESTS_DIR/ldk_mint/ldk_node.log ]; do sleep 1; done && $PROJECT_ROOT/misc/scripts/filtered_ldk_node_log.sh $CDK_ITESTS_DIR/ldk_mint/ldk_node.log"
    autostart: true

EOF
        fi
    fi
    cat << 'EOF'
settings:
  mouse_scroll_speed: 3
  proc_list_width: 20
  hide_keymap_window: false
  keymap_procs:
    toggle_process: 's'
    kill_process: 'k'
    restart_process: 'r'
    focus_process: 'Enter'
    show_keymap: '?'
EOF
} > "$MPROCS_CONFIG"

echo "Starting mprocs..."
cd "$CDK_ITESTS_DIR"
mprocs --config "$MPROCS_CONFIG"
