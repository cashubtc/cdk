#!/usr/bin/env bash

# Helper script for interacting with CDK regtest environment
# Run this after starting interactive_regtest_mprocs.sh

source "$(dirname "$0")/itest_helpers.sh"
source "$(dirname "$0")/regtest_config.sh"

# Check for environment state file first, then environment variable
ENV_FILE="${CDK_REGTEST_ENV_STATE_FILE:-/tmp/cdk_regtest_env}"
if [ -f "$ENV_FILE" ]; then
    source "$ENV_FILE"
elif [ -n "${CDK_ITESTS_DIR:-}" ]; then
    # Environment variable is set, create state file for other sessions
    echo "export CDK_ITESTS_DIR=\"$CDK_ITESTS_DIR\"" > "$ENV_FILE"
    echo "export CDK_TEST_MINT_URL=\"$CDK_TEST_MINT_URL\"" >> "$ENV_FILE"
    echo "export CDK_TEST_MINT_URL_2=\"$CDK_TEST_MINT_URL_2\"" >> "$ENV_FILE"
    echo "export CDK_TEST_MINT_URL_3=\"$CDK_TEST_MINT_URL_3\"" >> "$ENV_FILE"
    echo "export CDK_MINTD_PID=\"$CDK_MINTD_PID\"" >> "$ENV_FILE"
    echo "export CDK_MINTD_LND_PID=\"$CDK_MINTD_LND_PID\"" >> "$ENV_FILE"
    echo "export CDK_MINTD_LDK_PID=\"$CDK_MINTD_LDK_PID\"" >> "$ENV_FILE"
    echo "export CDK_REGTEST_PID=\"$CDK_REGTEST_PID\"" >> "$ENV_FILE"
    echo "export CDK_MINTD_DATABASE=\"$CDK_MINTD_DATABASE\"" >> "$ENV_FILE"
else
    echo "❌ CDK regtest environment not found!"
    echo "Please run './misc/interactive_regtest_mprocs.sh' or 'just regtest' first"
    exit 1
fi

# Validate that the environment is actually running
if [ -z "$CDK_ITESTS_DIR" ] || [ ! -d "$CDK_ITESTS_DIR" ]; then
    echo "❌ CDK regtest environment not found or directory missing!"
    echo "Please run './misc/interactive_regtest_mprocs.sh' or 'just regtest' first"
    [ -f "$ENV_FILE" ] && rm "$ENV_FILE"  # Clean up stale state file
    exit 1
fi

show_help() {
    echo "CDK Regtest Environment Helper"
    echo "============================="
    echo
    echo "Lightning Node Commands:"
    echo "  ln-cln1     <command>   - Execute command on CLN node 1"
    echo "  ln-cln2     <command>   - Execute command on CLN node 2"  
    echo "  ln-lnd1     <command>   - Execute command on LND node 1"
    echo "  ln-lnd2     <command>   - Execute command on LND node 2"
    echo
    echo "Bitcoin Commands:"
    echo "  btc         <command>   - Execute bitcoin-cli command"
    echo "  btc-mine    [blocks]    - Mine blocks (default: 10)"
    echo
    echo "CDK Mint Commands:"
    echo "  mint-info              - Show mint information"
    echo "  mint-test              - Run regtest integration test suites"
    echo "  restart-mints          - Stop, recompile, and restart all mints (log mode)"
    echo 
    echo "Environment Commands:"
    echo "  show-env               - Show environment variables"
    echo "  show-logs              - Show recent mint logs"
    echo "  show-status            - Show status of all components"
    echo "  logs                   - Start mprocs TUI (adapts to current mode)"
    echo
    echo "Environment Modes:"
    echo "  just regtest           - Log tailing mode (mints auto-start, logs to files)"
    echo "  just regtest-mprocs    - Direct management (mprocs controls mint processes)"
    echo
    echo "Examples:"
    echo "  $0 ln-cln1 getinfo"
    echo "  $0 ln-lnd1 getinfo"
    echo "  $0 btc getblockcount"
    echo "  $0 btc-mine 5"
    echo "  $0 mint-info"
    echo "  $0 restart-mints       # Only works in log tailing mode"
    echo "  $0 logs                # Start mprocs viewer"
}

# Bitcoin commands
btc_command() {
    bitcoin-cli -regtest \
        -rpcconnect="${CDK_REGTEST_BITCOIND_RPC_HOST:-127.0.0.1}" \
        -rpcuser="${CDK_REGTEST_BITCOIND_RPC_USER:-testuser}" \
        -rpcpassword="${CDK_REGTEST_BITCOIND_RPC_PASSWORD:-testpass}" \
        -rpcport="${CDK_REGTEST_BITCOIND_RPC_PORT:-18443}" \
        "$@"
}

btc_mine() {
    local blocks=${1:-10}
    local address=$(btc_command getnewaddress)
    btc_command generatetoaddress "$blocks" "$address"
    echo "Mined $blocks blocks"
}

# CLN commands  
cln_command() {
    local node=$1
    shift
    lightning-cli --rpc-file="$CDK_ITESTS_DIR/cln/$node/regtest/lightning-rpc" "$@"
}

# LND commands
lnd_command() {
    local node=$1
    shift
    local port
    case $node in
        "one") port="${CDK_REGTEST_LND1_RPC_PORT:-10009}" ;;
        "two") port="${CDK_REGTEST_LND2_RPC_PORT:-10010}" ;;
        *) echo "Unknown LND node: $node"; return 1 ;;
    esac
    
    lncli --rpcserver=localhost:$port \
          --tlscertpath="$CDK_ITESTS_DIR/lnd/$node/tls.cert" \
          --macaroonpath="$CDK_ITESTS_DIR/lnd/$node/data/chain/bitcoin/regtest/admin.macaroon" \
          "$@"
}

# Mint commands
mint_info() {
    if [ -n "${CDK_TEST_MINT_URL:-}" ]; then
        echo "CLN Mint ($CDK_TEST_MINT_URL):"
        curl -s "$CDK_TEST_MINT_URL/v1/info" | jq . 2>/dev/null || curl -s "$CDK_TEST_MINT_URL/v1/info"
        echo
    fi
    if [ -n "${CDK_TEST_MINT_URL_2:-}" ]; then
        echo "LND Mint ($CDK_TEST_MINT_URL_2):"
        curl -s "$CDK_TEST_MINT_URL_2/v1/info" | jq . 2>/dev/null || curl -s "$CDK_TEST_MINT_URL_2/v1/info"
        echo
    fi
    if [ -n "${CDK_TEST_MINT_URL_3:-}" ]; then
        echo "LDK Node Mint ($CDK_TEST_MINT_URL_3):"
        curl -s "$CDK_TEST_MINT_URL_3/v1/info" | jq . 2>/dev/null || curl -s "$CDK_TEST_MINT_URL_3/v1/info"
    fi
}

mint_test() {
    echo "Running regtest integration tests against $CDK_TEST_MINT_URL..."
    export CDK_TEST_REGTEST=1
    export CDK_TEST_LIGHTNING_CLIENT="${CDK_TEST_LIGHTNING_CLIENT:-lnd}"
    cargo test -p cdk-integration-tests --test regtest || return $?
    cargo test -p cdk-integration-tests --test happy_path_mint_wallet -- --test-threads 1 || return $?
    cargo test -p cdk-integration-tests --test bolt12 -- --test-threads 1 || return $?
    cargo test -p cdk-integration-tests --test onchain_regtest -- --test-threads 1 || return $?
}

# Environment info
show_env() {
    echo "CDK Regtest Environment Variables:"
    echo "================================="
    echo "CDK_ITESTS_DIR=$CDK_ITESTS_DIR"
    echo "CDK_TEST_MINT_URL=$CDK_TEST_MINT_URL"
    echo "CDK_TEST_MINT_URL_2=$CDK_TEST_MINT_URL_2"
    if [ -n "${CDK_TEST_MINT_URL_3:-}" ]; then
        echo "CDK_TEST_MINT_URL_3=$CDK_TEST_MINT_URL_3"
    fi
    echo "CDK_MINTD_PID=$CDK_MINTD_PID"
    echo "CDK_MINTD_LND_PID=$CDK_MINTD_LND_PID"
    if [ -n "${CDK_TEST_MINT_URL_3:-}" ]; then
        echo "CDK_MINTD_LDK_PID=${CDK_MINTD_LDK_PID:-}"
    fi
    echo "CDK_REGTEST_PID=$CDK_REGTEST_PID"
}

show_logs() {
    echo "=== Recent CLN Mint Logs ==="
    if [ -f "$CDK_ITESTS_DIR/cln_mint/mintd.log" ]; then
        tail -10 "$CDK_ITESTS_DIR/cln_mint/mintd.log"
    else
        echo "Log file not found"
    fi
    echo
    echo "=== Recent LND Mint Logs ==="
    if [ -f "$CDK_ITESTS_DIR/lnd_mint/mintd.log" ]; then
        tail -10 "$CDK_ITESTS_DIR/lnd_mint/mintd.log"
    else
        echo "Log file not found"
    fi
    echo
    if [ ! -z "$CDK_TEST_MINT_URL_3" ]; then
        echo "=== Recent LDK Node Mint Logs ==="
        if [ -f "$CDK_ITESTS_DIR/ldk_node_mint/mintd.log" ]; then
            tail -10 "$CDK_ITESTS_DIR/ldk_node_mint/mintd.log"
        else
            echo "Log file not found"
        fi
    fi
}

start_mprocs() {
    echo "Starting mprocs log viewer..."
    
    if ! command -v mprocs >/dev/null 2>&1; then
        echo "❌ mprocs not found! Please install it with:"
        echo "   cargo install mprocs"
        echo "   or your package manager"
        return 1
    fi
    
    # Check if we have the direct process management config
    DIRECT_MPROCS_CONFIG="$CDK_ITESTS_DIR/mprocs.yaml"
    FALLBACK_MPROCS_CONFIG="$CDK_ITESTS_DIR/mprocs_fallback.yaml"
    
    if [ -f "$DIRECT_MPROCS_CONFIG" ]; then
        echo "Using direct process management mode..."
        echo "In mprocs: 's' to start, 'k' to kill, 'r' to restart processes"
        cd "$CDK_ITESTS_DIR"
        mprocs --config "$DIRECT_MPROCS_CONFIG"
        return
    fi
    
    # Create fallback mprocs configuration for log tailing
    cat > "$FALLBACK_MPROCS_CONFIG" << EOF
procs:
  cln-mint:
    shell: "touch $CDK_ITESTS_DIR/cln_mint/mintd.log && tail -f $CDK_ITESTS_DIR/cln_mint/mintd.log"
    autostart: true
  
  lnd-mint:
    shell: "touch $CDK_ITESTS_DIR/lnd_mint/mintd.log && tail -f $CDK_ITESTS_DIR/lnd_mint/mintd.log"
    autostart: true
  
  ldk-node-mint:
    shell: "touch $CDK_ITESTS_DIR/ldk_node_mint/mintd.log && tail -f $CDK_ITESTS_DIR/ldk_node_mint/mintd.log"
    autostart: true
  
  bitcoind:
    shell: "touch $CDK_ITESTS_DIR/bitcoin/regtest/debug.log && tail -f $CDK_ITESTS_DIR/bitcoin/regtest/debug.log"
    autostart: true
  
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
  
  ldk-node:
    shell: "while [ ! -f $CDK_ITESTS_DIR/ldk_mint/ldk_node.log ]; do sleep 1; done && tail -f $CDK_ITESTS_DIR/ldk_mint/ldk_node.log"
    autostart: true

settings:
  mouse_scroll_speed: 3
  proc_list_width: 20
  hide_keymap_window: false
EOF

    echo "Using log tailing mode..."
    echo "Use 'q' to quit the log viewer"
    cd "$CDK_ITESTS_DIR"
    mprocs --config "$FALLBACK_MPROCS_CONFIG"
}

show_status() {
    echo "CDK Regtest Environment Status:"
    echo "==============================="
    
    # Check processes
    echo "Processes:"
    if [ ! -z "$CDK_REGTEST_PID" ] && kill -0 $CDK_REGTEST_PID 2>/dev/null; then
        echo "  ✓ Regtest network (PID: $CDK_REGTEST_PID)"
    else
        echo "  ❌ Regtest network"
    fi
    
    if [ ! -z "$CDK_MINTD_PID" ] && kill -0 $CDK_MINTD_PID 2>/dev/null; then
        echo "  ✓ CLN Mint (PID: $CDK_MINTD_PID)"
    else
        echo "  ❌ CLN Mint"
    fi
    
    if [ -n "${CDK_MINTD_LND_PID:-}" ] && kill -0 "$CDK_MINTD_LND_PID" 2>/dev/null; then
        echo "  ✓ LND Mint (PID: $CDK_MINTD_LND_PID)"
    else
        echo "  ❌ LND Mint"
    fi

    if [ -n "${CDK_TEST_MINT_URL_3:-}" ]; then
        if [ -n "${CDK_MINTD_LDK_PID:-}" ] && kill -0 "$CDK_MINTD_LDK_PID" 2>/dev/null; then
            echo "  ✓ LDK Node Mint (PID: $CDK_MINTD_LDK_PID)"
        else
            echo "  ❌ LDK Node Mint"
        fi
    fi
    
    echo
    echo "Network connectivity:"
    if [ -n "${CDK_TEST_MINT_URL:-}" ]; then
        if curl -s "$CDK_TEST_MINT_URL/v1/info" >/dev/null 2>&1; then
            echo "  ✓ CLN Mint responding ($CDK_TEST_MINT_URL)"
        else
            echo "  ❌ CLN Mint not responding ($CDK_TEST_MINT_URL)"
        fi
    fi
    
    if [ -n "${CDK_TEST_MINT_URL_2:-}" ]; then
        if curl -s "$CDK_TEST_MINT_URL_2/v1/info" >/dev/null 2>&1; then
            echo "  ✓ LND Mint responding ($CDK_TEST_MINT_URL_2)"
        else
            echo "  ❌ LND Mint not responding ($CDK_TEST_MINT_URL_2)"
        fi
    fi
    
    if [ -n "${CDK_TEST_MINT_URL_3:-}" ]; then
        if curl -s "$CDK_TEST_MINT_URL_3/v1/info" >/dev/null 2>&1; then
            echo "  ✓ LDK Node Mint responding ($CDK_TEST_MINT_URL_3)"
        else
            echo "  ❌ LDK Node Mint not responding ($CDK_TEST_MINT_URL_3)"
        fi
    fi
}

restart_mints() {
    echo "==============================="
    echo "Restarting CDK Mints"
    echo "==============================="

    # Stop existing mints
    echo "Stopping existing mints..."
    if [ -n "${CDK_MINTD_PID:-}" ] && kill -0 "$CDK_MINTD_PID" 2>/dev/null; then
        echo "  Stopping CLN Mint (PID: $CDK_MINTD_PID)"
        kill -2 "$CDK_MINTD_PID"
        wait "$CDK_MINTD_PID" 2>/dev/null || true
    fi
    
    if [ -n "${CDK_MINTD_LND_PID:-}" ] && kill -0 "$CDK_MINTD_LND_PID" 2>/dev/null; then
        echo "  Stopping LND Mint (PID: $CDK_MINTD_LND_PID)"
        kill -2 "$CDK_MINTD_LND_PID"
        wait "$CDK_MINTD_LND_PID" 2>/dev/null || true
    fi

    if [ -n "${CDK_MINTD_LDK_PID:-}" ] && kill -0 "$CDK_MINTD_LDK_PID" 2>/dev/null; then
        echo "  Stopping LDK Node Mint (PID: $CDK_MINTD_LDK_PID)"
        kill -2 "$CDK_MINTD_LDK_PID"
        wait "$CDK_MINTD_LDK_PID" 2>/dev/null || true
    fi
    
    # Recompile
    echo "Recompiling cdk-mintd..."
    local build_features=()
    if [ -n "${CDK_TEST_MINT_URL_3:-}" ]; then
        build_features=(--features ldk-node)
    fi
    if ! cargo build --bin cdk-mintd "${build_features[@]}"; then
        echo "❌ Compilation failed"
        return 1
    fi
    echo "✓ Compilation successful"
    
    # Restart CLN mint if configured
    local NEW_CLN_PID=""
    if [ -n "${CDK_TEST_MINT_URL:-}" ]; then
        echo "Starting CLN Mint..."
        export CDK_MINTD_WORK_DIR="$CDK_ITESTS_DIR/cln_mint"
        export CDK_MINTD_DATABASE="${CDK_MINTD_DATABASE:-sqlite}"
        export CDK_MINTD_DATABASE_URL="${CDK_REGTEST_CLN_POSTGRES_URL:-${CDK_REGTEST_POSTGRES_URL:-}}"
        export CDK_MINTD_MNEMONIC="${CDK_REGTEST_CLN_MNEMONIC:-eye survey guilt napkin crystal cup whisper salt luggage manage unveil loyal}"
        export CDK_REGTEST_BITCOIND_RPC_PASSWORD="${CDK_REGTEST_BITCOIND_RPC_PASSWORD:-testpass}"
        export RUST_BACKTRACE=1
        
        cargo run --bin cdk-mintd "${build_features[@]}" -- --work-dir "$CDK_MINTD_WORK_DIR" \
            > "$CDK_MINTD_WORK_DIR/mintd.log" 2>&1 &
        NEW_CLN_PID=$!
        
        echo "Waiting for CLN mint to start..."
        wait_for_http_ready "$CDK_TEST_MINT_URL/v1/info" 30 "$NEW_CLN_PID" || return 1
        echo "✓ CLN Mint ready"
    fi
    
    # Restart LND mint if configured
    local NEW_LND_PID=""
    if [ -n "${CDK_TEST_MINT_URL_2:-}" ]; then
        echo "Starting LND Mint..."
        export CDK_MINTD_WORK_DIR="$CDK_ITESTS_DIR/lnd_mint"
        export CDK_MINTD_DATABASE="${CDK_MINTD_DATABASE:-sqlite}"
        export CDK_MINTD_DATABASE_URL="${CDK_REGTEST_LND_POSTGRES_URL:-${CDK_REGTEST_POSTGRES_URL:-}}"
        export CDK_MINTD_MNEMONIC="${CDK_REGTEST_LND_MNEMONIC:-cattle gold bind busy sound reduce tone addict baby spend february strategy}"
        export CDK_REGTEST_BITCOIND_RPC_PASSWORD="${CDK_REGTEST_BITCOIND_RPC_PASSWORD:-testpass}"
        export RUST_BACKTRACE=1
        
        cargo run --bin cdk-mintd "${build_features[@]}" -- --work-dir "$CDK_MINTD_WORK_DIR" \
            > "$CDK_MINTD_WORK_DIR/mintd.log" 2>&1 &
        NEW_LND_PID=$!
        
        echo "Waiting for LND mint to start..."
        wait_for_http_ready "$CDK_TEST_MINT_URL_2/v1/info" 30 "$NEW_LND_PID" || return 1
        echo "✓ LND Mint ready"
    fi

    # Restart LDK Node mint if configured
    local NEW_LDK_PID=""
    if [ -n "${CDK_TEST_MINT_URL_3:-}" ]; then
        echo "Starting LDK Node Mint..."
        export CDK_MINTD_WORK_DIR="$CDK_ITESTS_DIR/ldk_node_mint"
        export CDK_MINTD_DATABASE="${CDK_MINTD_DATABASE:-sqlite}"
        export CDK_MINTD_DATABASE_URL="${CDK_REGTEST_LDK_POSTGRES_URL:-${CDK_REGTEST_POSTGRES_URL:-}}"
        export CDK_MINTD_MNEMONIC="${CDK_REGTEST_LDK_MNEMONIC:-abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about}"
        export CDK_REGTEST_BITCOIND_RPC_PASSWORD="${CDK_REGTEST_BITCOIND_RPC_PASSWORD:-testpass}"
        export RUST_BACKTRACE=1

        cargo run --bin cdk-mintd --features ldk-node -- --work-dir "$CDK_MINTD_WORK_DIR" \
            > "$CDK_MINTD_WORK_DIR/mintd.log" 2>&1 &
        NEW_LDK_PID=$!

        echo "Waiting for LDK Node mint to start..."
        wait_for_http_ready "$CDK_TEST_MINT_URL_3/v1/info" 60 "$NEW_LDK_PID" || return 1
        echo "✓ LDK Node Mint ready"
    fi
    
    # Update PIDs in state file
    CDK_MINTD_PID=$NEW_CLN_PID
    CDK_MINTD_LND_PID=$NEW_LND_PID
    CDK_MINTD_LDK_PID=$NEW_LDK_PID
    
    # Update state file preserving all CDK_REGTEST_* settings
    regtest_write_state_file "$ENV_FILE"
    
    echo
    echo "✅ Mints restarted successfully!"
    if [ -n "${CDK_TEST_MINT_URL:-}" ]; then
        echo "  CLN Mint:      $CDK_TEST_MINT_URL (PID: $CDK_MINTD_PID)"
    fi
    if [ -n "${CDK_TEST_MINT_URL_2:-}" ]; then
        echo "  LND Mint:      $CDK_TEST_MINT_URL_2 (PID: $CDK_MINTD_LND_PID)"
    fi
    if [ -n "${CDK_TEST_MINT_URL_3:-}" ]; then
        echo "  LDK Node Mint: $CDK_TEST_MINT_URL_3 (PID: $CDK_MINTD_LDK_PID)"
    fi
    echo "==============================="
}

# Main command dispatcher
case "$1" in
    "ln-cln1")
        shift
        cln_command "one" "$@"
        ;;
    "ln-cln2") 
        shift
        cln_command "two" "$@"
        ;;
    "ln-lnd1")
        shift
        lnd_command "one" "$@"
        ;;
    "ln-lnd2")
        shift  
        lnd_command "two" "$@"
        ;;
    "btc")
        shift
        btc_command "$@"
        ;;
    "btc-mine")
        shift
        btc_mine "$@"
        ;;
    "mint-info")
        mint_info
        ;;
    "mint-test")
        mint_test
        ;;
    "restart-mints")
        restart_mints
        ;;
    "show-env")
        show_env
        ;;
    "show-logs")
        show_logs
        ;;
    "show-status")
        show_status
        ;;
    "logs")
        start_mprocs
        ;;
    "help"|"-h"|"--help"|"")
        show_help
        ;;
    *)
        echo "Unknown command: $1"
        echo "Run '$0 help' for available commands"
        exit 1
        ;;
esac
