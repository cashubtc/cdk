#!/usr/bin/env bash

# Shared configuration, .env loader, CLI parser, and validation for CDK regtest.

CDK_REGTEST_ALL_VARS=(
    CDK_REGTEST_DB
    CDK_REGTEST_POSTGRES_URL
    CDK_REGTEST_CLN_POSTGRES_URL
    CDK_REGTEST_LND_POSTGRES_URL
    CDK_REGTEST_LDK_POSTGRES_URL
    CDK_REGTEST_HOST
    CDK_REGTEST_MINTS
    CDK_REGTEST_CLN_MINT_PORT
    CDK_REGTEST_LND_MINT_PORT
    CDK_REGTEST_LDK_MINT_PORT
    CDK_REGTEST_CLN_MNEMONIC
    CDK_REGTEST_LND_MNEMONIC
    CDK_REGTEST_LDK_MNEMONIC
    CDK_REGTEST_WORK_DIR
    CDK_REGTEST_KEEP_DATA
    CDK_REGTEST_ENV_STATE_FILE
    CDK_REGTEST_LOG_OUTPUT
    CDK_REGTEST_CONSOLE_LOG_LEVEL
    CDK_REGTEST_FILE_LOG_LEVEL
    CDK_REGTEST_HEADLESS
    CDK_REGTEST_SKIP_BUILD
    CDK_REGTEST_INPUT_FEE_PPK
    CDK_REGTEST_LDK_FEE_PERCENT
    CDK_REGTEST_LDK_RESERVE_FEE_MIN
    CDK_REGTEST_BDK_NUM_CONFS
    CDK_REGTEST_BITCOIND_RPC_HOST
    CDK_REGTEST_BITCOIND_RPC_PORT
    CDK_REGTEST_BITCOIND_RPC_USER
    CDK_REGTEST_BITCOIND_RPC_PASSWORD
    CDK_REGTEST_ZMQ_RAW_BLOCK_PORT
    CDK_REGTEST_ZMQ_RAW_TX_PORT
    CDK_REGTEST_INITIAL_BLOCKS
    CDK_REGTEST_CLN1_PORT
    CDK_REGTEST_CLN2_PORT
    CDK_REGTEST_LND1_PORT
    CDK_REGTEST_LND1_RPC_PORT
    CDK_REGTEST_LND2_PORT
    CDK_REGTEST_LND2_RPC_PORT
    CDK_REGTEST_LDK_NODE_PORT
    CDK_REGTEST_LDK_SETUP_PORT
    CDK_REGTEST_SKIP_LN
)

# Record which variables were already set in the caller's shell environment
# so `.env` files never override explicit shell env vars.
declare -A _CDK_REGTEST_SHELL_ENV_SET=()

regtest_snapshot_shell_env() {
    _CDK_REGTEST_SHELL_ENV_SET=()
    local var
    for var in "${CDK_REGTEST_ALL_VARS[@]}"; do
        if [ -n "${!var+x}" ]; then
            _CDK_REGTEST_SHELL_ENV_SET["$var"]=1
        fi
    done
}

# Safely load a KEY=VALUE .env file without executing arbitrary shell code.
# Args: <file_path> [overwrite_existing: true|false]
regtest_load_env_file() {
    local env_file="$1"
    local overwrite="${2:-false}"

    if [ ! -f "$env_file" ]; then
        echo "❌ Env file not found: $env_file" >&2
        return 1
    fi

    local line key value first_char last_char
    while IFS= read -r line || [ -n "$line" ]; do
        # Strip trailing CR for CRLF files
        line="${line%$'\r'}"

        # Trim leading whitespace
        line="${line#"${line%%[![:space:]]*}"}"

        # Skip blank lines and comments
        if [ -z "$line" ] || [[ "$line" == \#* ]]; then
            continue
        fi

        # Strip optional leading `export `
        if [[ "$line" == export[[:space:]]* ]]; then
            line="${line#export}"
            line="${line#"${line%%[![:space:]]*}"}"
        fi

        # Must contain '='
        if [[ "$line" != *=* ]]; then
            echo "❌ Invalid line in $env_file: $line" >&2
            return 1
        fi

        key="${line%%=*}"
        value="${line#*=}"

        # Trim trailing whitespace on key
        key="${key%"${key##*[![:space:]]}"}"

        if [[ ! "$key" =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]]; then
            echo "❌ Invalid variable name '$key' in $env_file" >&2
            return 1
        fi

        # Trim leading/trailing whitespace on unquoted values
        value="${value#"${value%%[![:space:]]*}"}"
        if [ -n "$value" ]; then
            first_char="${value:0:1}"
            if [ "$first_char" = '"' ] || [ "$first_char" = "'" ]; then
                # Trim trailing whitespace after closing quote
                value="${value%"${value##*[![:space:]]}"}"
                last_char="${value: -1}"
                if [ "${#value}" -ge 2 ] && [ "$last_char" = "$first_char" ]; then
                    value="${value:1:${#value}-2}"
                fi
            else
                # Strip inline comment (preceded by whitespace) and trailing whitespace
                if [[ "$value" =~ ^([^#]*[^[:space:]])[[:space:]]+#.*$ ]]; then
                    value="${BASH_REMATCH[1]}"
                elif [[ "$value" == \#* ]]; then
                    value=""
                fi
                value="${value%"${value##*[![:space:]]}"}"
            fi
        fi

        if [ "$overwrite" = "true" ] || [ -z "${_CDK_REGTEST_SHELL_ENV_SET[$key]:-}" ]; then
            printf -v "$key" '%s' "$value"
            export "${key?}"
        fi
    done < "$env_file"
}

regtest_apply_defaults() {
    # Legacy fallbacks for backward compatibility
    if [ -z "${CDK_REGTEST_DB:-}" ] && [ -n "${CDK_MINTD_DATABASE:-}" ]; then
        CDK_REGTEST_DB="$CDK_MINTD_DATABASE"
    fi
    if [ -z "${CDK_REGTEST_POSTGRES_URL:-}" ] && [ -n "${CDK_MINTD_DATABASE_URL:-}" ]; then
        CDK_REGTEST_POSTGRES_URL="$CDK_MINTD_DATABASE_URL"
    fi
    if [ -z "${CDK_REGTEST_HOST:-}" ] && [ -n "${CDK_ITESTS_MINT_ADDR:-}" ]; then
        CDK_REGTEST_HOST="$CDK_ITESTS_MINT_ADDR"
    fi

    export CDK_REGTEST_DB="${CDK_REGTEST_DB:-sqlite}"
    export CDK_REGTEST_POSTGRES_URL="${CDK_REGTEST_POSTGRES_URL:-}"
    export CDK_REGTEST_CLN_POSTGRES_URL="${CDK_REGTEST_CLN_POSTGRES_URL:-$CDK_REGTEST_POSTGRES_URL}"
    export CDK_REGTEST_LND_POSTGRES_URL="${CDK_REGTEST_LND_POSTGRES_URL:-$CDK_REGTEST_POSTGRES_URL}"
    export CDK_REGTEST_LDK_POSTGRES_URL="${CDK_REGTEST_LDK_POSTGRES_URL:-$CDK_REGTEST_POSTGRES_URL}"
    export CDK_REGTEST_HOST="${CDK_REGTEST_HOST:-127.0.0.1}"
    export CDK_REGTEST_MINTS="${CDK_REGTEST_MINTS:-cln,lnd,ldk}"
    export CDK_REGTEST_CLN_MINT_PORT="${CDK_REGTEST_CLN_MINT_PORT:-8085}"
    export CDK_REGTEST_LND_MINT_PORT="${CDK_REGTEST_LND_MINT_PORT:-8087}"
    export CDK_REGTEST_LDK_MINT_PORT="${CDK_REGTEST_LDK_MINT_PORT:-8089}"

    export CDK_REGTEST_CLN_MNEMONIC="${CDK_REGTEST_CLN_MNEMONIC:-eye survey guilt napkin crystal cup whisper salt luggage manage unveil loyal}"
    export CDK_REGTEST_LND_MNEMONIC="${CDK_REGTEST_LND_MNEMONIC:-cattle gold bind busy sound reduce tone addict baby spend february strategy}"
    export CDK_REGTEST_LDK_MNEMONIC="${CDK_REGTEST_LDK_MNEMONIC:-abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about}"

    export CDK_REGTEST_WORK_DIR="${CDK_REGTEST_WORK_DIR:-}"
    if [ -z "${CDK_REGTEST_KEEP_DATA:-}" ]; then
        if [ -n "$CDK_REGTEST_WORK_DIR" ]; then
            export CDK_REGTEST_KEEP_DATA="true"
        else
            export CDK_REGTEST_KEEP_DATA="false"
        fi
    else
        export CDK_REGTEST_KEEP_DATA
    fi
    export CDK_REGTEST_ENV_STATE_FILE="${CDK_REGTEST_ENV_STATE_FILE:-/tmp/cdk_regtest_env}"

    export CDK_REGTEST_LOG_OUTPUT="${CDK_REGTEST_LOG_OUTPUT:-both}"
    export CDK_REGTEST_CONSOLE_LOG_LEVEL="${CDK_REGTEST_CONSOLE_LOG_LEVEL:-debug}"
    export CDK_REGTEST_FILE_LOG_LEVEL="${CDK_REGTEST_FILE_LOG_LEVEL:-debug}"
    export CDK_REGTEST_HEADLESS="${CDK_REGTEST_HEADLESS:-false}"
    export CDK_REGTEST_SKIP_BUILD="${CDK_REGTEST_SKIP_BUILD:-false}"
    export CDK_REGTEST_INPUT_FEE_PPK="${CDK_REGTEST_INPUT_FEE_PPK:-0}"
    export CDK_REGTEST_LDK_FEE_PERCENT="${CDK_REGTEST_LDK_FEE_PERCENT:-0.02}"
    export CDK_REGTEST_LDK_RESERVE_FEE_MIN="${CDK_REGTEST_LDK_RESERVE_FEE_MIN:-2}"
    export CDK_REGTEST_BDK_NUM_CONFS="${CDK_REGTEST_BDK_NUM_CONFS:-1}"

    export CDK_REGTEST_BITCOIND_RPC_HOST="${CDK_REGTEST_BITCOIND_RPC_HOST:-127.0.0.1}"
    export CDK_REGTEST_BITCOIND_RPC_PORT="${CDK_REGTEST_BITCOIND_RPC_PORT:-18443}"
    export CDK_REGTEST_BITCOIND_RPC_USER="${CDK_REGTEST_BITCOIND_RPC_USER:-testuser}"
    export CDK_REGTEST_BITCOIND_RPC_PASSWORD="${CDK_REGTEST_BITCOIND_RPC_PASSWORD:-testpass}"
    export CDK_REGTEST_ZMQ_RAW_BLOCK_PORT="${CDK_REGTEST_ZMQ_RAW_BLOCK_PORT:-28332}"
    export CDK_REGTEST_ZMQ_RAW_TX_PORT="${CDK_REGTEST_ZMQ_RAW_TX_PORT:-28333}"
    export CDK_REGTEST_INITIAL_BLOCKS="${CDK_REGTEST_INITIAL_BLOCKS:-200}"

    export CDK_REGTEST_CLN1_PORT="${CDK_REGTEST_CLN1_PORT:-19846}"
    export CDK_REGTEST_CLN2_PORT="${CDK_REGTEST_CLN2_PORT:-19847}"
    export CDK_REGTEST_LND1_PORT="${CDK_REGTEST_LND1_PORT:-18449}"
    export CDK_REGTEST_LND1_RPC_PORT="${CDK_REGTEST_LND1_RPC_PORT:-10009}"
    export CDK_REGTEST_LND2_PORT="${CDK_REGTEST_LND2_PORT:-18410}"
    export CDK_REGTEST_LND2_RPC_PORT="${CDK_REGTEST_LND2_RPC_PORT:-10010}"
    export CDK_REGTEST_LDK_NODE_PORT="${CDK_REGTEST_LDK_NODE_PORT:-8090}"
    export CDK_REGTEST_LDK_SETUP_PORT="${CDK_REGTEST_LDK_SETUP_PORT:-8092}"
    export CDK_REGTEST_SKIP_LN="${CDK_REGTEST_SKIP_LN:-false}"

    # Normalize lowercase values
    CDK_REGTEST_DB="$(printf '%s' "$CDK_REGTEST_DB" | tr '[:upper:]' '[:lower:]')"
    CDK_REGTEST_MINTS="$(printf '%s' "$CDK_REGTEST_MINTS" | tr '[:upper:]' '[:lower:]' | tr -d '[:space:]')"
    CDK_REGTEST_LOG_OUTPUT="$(printf '%s' "$CDK_REGTEST_LOG_OUTPUT" | tr '[:upper:]' '[:lower:]')"
    CDK_REGTEST_CONSOLE_LOG_LEVEL="$(printf '%s' "$CDK_REGTEST_CONSOLE_LOG_LEVEL" | tr '[:upper:]' '[:lower:]')"
    CDK_REGTEST_FILE_LOG_LEVEL="$(printf '%s' "$CDK_REGTEST_FILE_LOG_LEVEL" | tr '[:upper:]' '[:lower:]')"
    CDK_REGTEST_KEEP_DATA="$(printf '%s' "$CDK_REGTEST_KEEP_DATA" | tr '[:upper:]' '[:lower:]')"
    CDK_REGTEST_HEADLESS="$(printf '%s' "$CDK_REGTEST_HEADLESS" | tr '[:upper:]' '[:lower:]')"
    CDK_REGTEST_SKIP_BUILD="$(printf '%s' "$CDK_REGTEST_SKIP_BUILD" | tr '[:upper:]' '[:lower:]')"
    CDK_REGTEST_SKIP_LN="$(printf '%s' "$CDK_REGTEST_SKIP_LN" | tr '[:upper:]' '[:lower:]')"
}

regtest_mint_enabled() {
    local target="$1"
    if [ "$CDK_REGTEST_MINTS" = "none" ] || [ -z "$CDK_REGTEST_MINTS" ]; then
        return 1
    fi
    case ",${CDK_REGTEST_MINTS}," in
        *",${target},"*) return 0 ;;
        *) return 1 ;;
    esac
}

_regtest_is_valid_port() {
    local port="$1"
    [[ "$port" =~ ^[0-9]+$ ]] && [ "$port" -ge 1 ] && [ "$port" -le 65535 ]
}

_regtest_is_valid_bool() {
    local val="$1"
    [ "$val" = "true" ] || [ "$val" = "false" ]
}

_regtest_is_valid_log_level() {
    local lvl="$1"
    case "$lvl" in
        error|warn|info|debug|trace) return 0 ;;
        *) return 1 ;;
    esac
}

regtest_validate_config() {
    local errors=0

    case "$CDK_REGTEST_DB" in
        sqlite|postgres) ;;
        *)
            echo "❌ Invalid CDK_REGTEST_DB='$CDK_REGTEST_DB' (expected: sqlite or postgres)" >&2
            errors=$((errors + 1))
            ;;
    esac

    if [ "$CDK_REGTEST_DB" = "postgres" ]; then
        if regtest_mint_enabled cln && [ -z "$CDK_REGTEST_CLN_POSTGRES_URL" ]; then
            echo "❌ Postgres selected for CLN mint, but CDK_REGTEST_POSTGRES_URL / CDK_REGTEST_CLN_POSTGRES_URL is empty" >&2
            errors=$((errors + 1))
        fi
        if regtest_mint_enabled lnd && [ -z "$CDK_REGTEST_LND_POSTGRES_URL" ]; then
            echo "❌ Postgres selected for LND mint, but CDK_REGTEST_POSTGRES_URL / CDK_REGTEST_LND_POSTGRES_URL is empty" >&2
            errors=$((errors + 1))
        fi
        if regtest_mint_enabled ldk && [ -z "$CDK_REGTEST_LDK_POSTGRES_URL" ]; then
            echo "❌ Postgres selected for LDK mint, but CDK_REGTEST_POSTGRES_URL / CDK_REGTEST_LDK_POSTGRES_URL is empty" >&2
            errors=$((errors + 1))
        fi
    fi

    if [ "$CDK_REGTEST_MINTS" != "none" ] && [ -n "$CDK_REGTEST_MINTS" ]; then
        local IFS=','
        local m
        for m in $CDK_REGTEST_MINTS; do
            case "$m" in
                cln|lnd|ldk) ;;
                *)
                    echo "❌ Invalid mint '$m' in CDK_REGTEST_MINTS='$CDK_REGTEST_MINTS' (expected subset of: cln,lnd,ldk or none)" >&2
                    errors=$((errors + 1))
                    ;;
            esac
        done
    fi

    case "$CDK_REGTEST_LOG_OUTPUT" in
        stderr|file|both) ;;
        *)
            echo "❌ Invalid CDK_REGTEST_LOG_OUTPUT='$CDK_REGTEST_LOG_OUTPUT' (expected: stderr, file, or both)" >&2
            errors=$((errors + 1))
            ;;
    esac

    if ! _regtest_is_valid_log_level "$CDK_REGTEST_CONSOLE_LOG_LEVEL"; then
        echo "❌ Invalid CDK_REGTEST_CONSOLE_LOG_LEVEL='$CDK_REGTEST_CONSOLE_LOG_LEVEL'" >&2
        errors=$((errors + 1))
    fi

    if ! _regtest_is_valid_log_level "$CDK_REGTEST_FILE_LOG_LEVEL"; then
        echo "❌ Invalid CDK_REGTEST_FILE_LOG_LEVEL='$CDK_REGTEST_FILE_LOG_LEVEL'" >&2
        errors=$((errors + 1))
    fi

    local bool_var
    for bool_var in CDK_REGTEST_KEEP_DATA CDK_REGTEST_HEADLESS CDK_REGTEST_SKIP_BUILD CDK_REGTEST_SKIP_LN; do
        if ! _regtest_is_valid_bool "${!bool_var}"; then
            echo "❌ Invalid $bool_var='${!bool_var}' (expected: true or false)" >&2
            errors=$((errors + 1))
        fi
    done

    if ! [[ "$CDK_REGTEST_INITIAL_BLOCKS" =~ ^[0-9]+$ ]]; then
        echo "❌ Invalid CDK_REGTEST_INITIAL_BLOCKS='$CDK_REGTEST_INITIAL_BLOCKS' (expected non-negative integer)" >&2
        errors=$((errors + 1))
    fi

    if ! [[ "$CDK_REGTEST_INPUT_FEE_PPK" =~ ^[0-9]+$ ]]; then
        echo "❌ Invalid CDK_REGTEST_INPUT_FEE_PPK='$CDK_REGTEST_INPUT_FEE_PPK' (expected non-negative integer)" >&2
        errors=$((errors + 1))
    fi

    if ! [[ "$CDK_REGTEST_BDK_NUM_CONFS" =~ ^[0-9]+$ ]]; then
        echo "❌ Invalid CDK_REGTEST_BDK_NUM_CONFS='$CDK_REGTEST_BDK_NUM_CONFS' (expected non-negative integer)" >&2
        errors=$((errors + 1))
    fi

    if ! [[ "$CDK_REGTEST_LDK_RESERVE_FEE_MIN" =~ ^[0-9]+$ ]]; then
        echo "❌ Invalid CDK_REGTEST_LDK_RESERVE_FEE_MIN='$CDK_REGTEST_LDK_RESERVE_FEE_MIN' (expected non-negative integer)" >&2
        errors=$((errors + 1))
    fi

    if ! [[ "$CDK_REGTEST_LDK_FEE_PERCENT" =~ ^[0-9]+([.][0-9]+)?$ ]]; then
        echo "❌ Invalid CDK_REGTEST_LDK_FEE_PERCENT='$CDK_REGTEST_LDK_FEE_PERCENT' (expected non-negative number)" >&2
        errors=$((errors + 1))
    fi

    local port_var
    for port_var in \
        CDK_REGTEST_CLN_MINT_PORT \
        CDK_REGTEST_LND_MINT_PORT \
        CDK_REGTEST_LDK_MINT_PORT \
        CDK_REGTEST_BITCOIND_RPC_PORT \
        CDK_REGTEST_ZMQ_RAW_BLOCK_PORT \
        CDK_REGTEST_ZMQ_RAW_TX_PORT \
        CDK_REGTEST_CLN1_PORT \
        CDK_REGTEST_CLN2_PORT \
        CDK_REGTEST_LND1_PORT \
        CDK_REGTEST_LND1_RPC_PORT \
        CDK_REGTEST_LND2_PORT \
        CDK_REGTEST_LND2_RPC_PORT \
        CDK_REGTEST_LDK_NODE_PORT \
        CDK_REGTEST_LDK_SETUP_PORT
    do
        if ! _regtest_is_valid_port "${!port_var}"; then
            echo "❌ Invalid port $port_var='${!port_var}' (expected 1..65535)" >&2
            errors=$((errors + 1))
        fi
    done

    # Check port collisions among active services
    declare -A used_ports=()
    local -a active_port_vars=(
        CDK_REGTEST_BITCOIND_RPC_PORT
        CDK_REGTEST_ZMQ_RAW_BLOCK_PORT
        CDK_REGTEST_ZMQ_RAW_TX_PORT
    )
    if [ "$CDK_REGTEST_SKIP_LN" != "true" ]; then
        active_port_vars+=(
            CDK_REGTEST_CLN1_PORT
            CDK_REGTEST_CLN2_PORT
            CDK_REGTEST_LND1_PORT
            CDK_REGTEST_LND1_RPC_PORT
            CDK_REGTEST_LND2_PORT
            CDK_REGTEST_LND2_RPC_PORT
        )
        if regtest_mint_enabled ldk; then
            active_port_vars+=(CDK_REGTEST_LDK_NODE_PORT CDK_REGTEST_LDK_SETUP_PORT)
        fi
    fi
    if regtest_mint_enabled cln; then
        active_port_vars+=(CDK_REGTEST_CLN_MINT_PORT)
    fi
    if regtest_mint_enabled lnd; then
        active_port_vars+=(CDK_REGTEST_LND_MINT_PORT)
    fi
    if regtest_mint_enabled ldk; then
        active_port_vars+=(CDK_REGTEST_LDK_MINT_PORT)
    fi

    local pv p
    for pv in "${active_port_vars[@]}"; do
        p="${!pv}"
        if _regtest_is_valid_port "$p"; then
            if [ -n "${used_ports[$p]:-}" ]; then
                echo "❌ Port collision on $p between ${used_ports[$p]} and $pv" >&2
                errors=$((errors + 1))
            else
                used_ports["$p"]="$pv"
            fi
        fi
    done

    if [ "$errors" -gt 0 ]; then
        return 1
    fi
}

regtest_show_usage() {
    cat <<'EOF'
Usage:
  just regtest [OPTIONS]
  just regtest [DB] [HOST] [OPTIONS]   (backward-compatible positional args)
  ./misc/interactive_regtest_mprocs.sh [OPTIONS]

Configuration Precedence (highest to lowest):
  1. CLI flags
  2. Exported shell environment variables (CDK_REGTEST_*)
  3. .env file (--env-file <path>, or .env.regtest in repo root if present)
  4. Built-in defaults

General Options:
  -h, --help                         Show this help message and exit
      --setup                        Launch interactive setup wizard (just regtest-setup)
      --env-file <path>              Load configuration from a specific .env file
      --print-config                 Print resolved configuration and exit

Mint & Storage Options:
      --db <sqlite|postgres>         Database engine (default: sqlite)
      --postgres-url <url>           PostgreSQL URL for all mints
      --cln-postgres-url <url>       PostgreSQL URL override for CLN mint
      --lnd-postgres-url <url>       PostgreSQL URL override for LND mint
      --ldk-postgres-url <url>       PostgreSQL URL override for LDK mint
      --host <addr>                  Mint listen host (default: 127.0.0.1)
      --mints <list>                 Comma-separated mints: cln,lnd,ldk or none (default: cln,lnd,ldk)
      --cln-port <port>              CLN mint HTTP port (default: 8085)
      --lnd-port <port>              LND mint HTTP port (default: 8087)
      --ldk-port <port>              LDK Node mint HTTP port (default: 8089)
      --cln-mnemonic <words>         CLN mint BIP-39 mnemonic
      --lnd-mnemonic <words>         LND mint BIP-39 mnemonic
      --ldk-mnemonic <words>         LDK mint BIP-39 mnemonic

Work Directory & Persistence Options:
      --work-dir <path>              Custom regtest data directory (default: temp dir)
      --keep-data                    Preserve data directory on exit
      --no-keep-data                 Remove data directory on exit
      --state-file <path>            Env state file for regtest helpers (default: /tmp/cdk_regtest_env)

Logging, Runtime & Mint Config Options:
      --log-output <stderr|file|both>  Mint log output (default: both)
      --console-log-level <level>      Console log level (default: debug)
      --file-log-level <level>         File log level (default: debug)
      --headless                       Run mints in background without mprocs TUI
      --skip-build                     Skip `cargo build` before starting
      --input-fee-ppk <ppk>            Mint input_fee_ppk (default: 0)
      --ldk-fee-percent <float>        LDK node fee_percent (default: 0.02)
      --ldk-reserve-fee-min <sats>     LDK node reserve_fee_min (default: 2)
      --bdk-num-confs <n>              BDK onchain num_confs (default: 1)

Bitcoin & Lightning Node Options:
      --bitcoind-rpc-host <host>     Bitcoind RPC host (default: 127.0.0.1)
      --bitcoind-rpc-port <port>     Bitcoind RPC port (default: 18443)
      --bitcoind-rpc-user <user>     Bitcoind RPC user (default: testuser)
      --bitcoind-rpc-password <pass> Bitcoind RPC password (default: testpass)
      --zmq-raw-block-port <port>    Bitcoind ZMQ rawblock port (default: 28332)
      --zmq-raw-tx-port <port>       Bitcoind ZMQ rawtx port (default: 28333)
      --initial-blocks <n>           Initial regtest blocks to mine (default: 200)
      --cln1-port <port>             CLN node 1 P2P port (default: 19846)
      --cln2-port <port>             CLN node 2 P2P port (default: 19847)
      --lnd1-port <port>             LND node 1 P2P port (default: 18449)
      --lnd1-rpc-port <port>         LND node 1 gRPC port (default: 10009)
      --lnd2-port <port>             LND node 2 P2P port (default: 18410)
      --lnd2-rpc-port <port>         LND node 2 gRPC port (default: 10010)
      --ldk-node-port <port>         LDK Node runtime P2P port (default: 8090)
      --ldk-setup-port <port>        LDK Node setup P2P port (default: 8092)
      --skip-ln                      Start only bitcoind (skip LN nodes)
EOF
}

_regtest_require_arg() {
    local flag="$1"
    local remaining="$2"
    if [ "$remaining" -lt 2 ]; then
        echo "❌ Option $flag requires a value" >&2
        return 1
    fi
}

# Parse CLI args, load .env file, apply defaults, and validate.
# Sets action flags:
#   CDK_REGTEST_ACTION: "run" | "help" | "setup" | "print-config"
#   CDK_REGTEST_LOADED_ENV_FILE: path of loaded .env file (or empty)
regtest_parse_and_resolve() {
    local project_root="$1"
    shift

    CDK_REGTEST_ACTION="run"
    CDK_REGTEST_LOADED_ENV_FILE=""
    local explicit_env_file=""

    regtest_snapshot_shell_env

    # Pass 1: find --env-file, --help, --setup, --print-config before loading .env
    local -a args=("$@")
    local i=0
    while [ "$i" -lt "${#args[@]}" ]; do
        case "${args[$i]}" in
            -h|--help)
                CDK_REGTEST_ACTION="help"
                return 0
                ;;
            --setup)
                CDK_REGTEST_ACTION="setup"
                return 0
                ;;
            --print-config)
                CDK_REGTEST_ACTION="print-config"
                ;;
            --env-file)
                if [ $((i + 1)) -ge "${#args[@]}" ]; then
                    echo "❌ Option --env-file requires a path" >&2
                    return 1
                fi
                explicit_env_file="${args[$((i + 1))]}"
                i=$((i + 1))
                ;;
            --env-file=*)
                explicit_env_file="${args[$i]#*=}"
                ;;
        esac
        i=$((i + 1))
    done

    # Load .env file (explicit or default .env.regtest)
    if [ -n "$explicit_env_file" ]; then
        regtest_load_env_file "$explicit_env_file" "false" || return 1
        CDK_REGTEST_LOADED_ENV_FILE="$explicit_env_file"
    elif [ -f "$project_root/.env.regtest" ]; then
        regtest_load_env_file "$project_root/.env.regtest" "false" || return 1
        CDK_REGTEST_LOADED_ENV_FILE="$project_root/.env.regtest"
    fi

    # Pass 2: apply CLI flags (highest precedence) and backward-compatible positionals
    local positional_idx=0
    while [ "$#" -gt 0 ]; do
        local arg="$1"
        local val=""
        if [[ "$arg" == --*=* ]]; then
            val="${arg#*=}"
            arg="${arg%%=*}"
            shift
            set -- "$arg" "$val" "$@"
        fi

        case "$1" in
            --env-file)
                _regtest_require_arg "$1" "$#" || return 1
                shift 2
                ;;
            --print-config)
                shift
                ;;
            --db)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_DB="$2"; shift 2
                ;;
            --postgres-url)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_POSTGRES_URL="$2"; shift 2
                ;;
            --cln-postgres-url)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_CLN_POSTGRES_URL="$2"; shift 2
                ;;
            --lnd-postgres-url)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_LND_POSTGRES_URL="$2"; shift 2
                ;;
            --ldk-postgres-url)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_LDK_POSTGRES_URL="$2"; shift 2
                ;;
            --host)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_HOST="$2"; shift 2
                ;;
            --mints)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_MINTS="$2"; shift 2
                ;;
            --cln-port)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_CLN_MINT_PORT="$2"; shift 2
                ;;
            --lnd-port)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_LND_MINT_PORT="$2"; shift 2
                ;;
            --ldk-port)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_LDK_MINT_PORT="$2"; shift 2
                ;;
            --cln-mnemonic)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_CLN_MNEMONIC="$2"; shift 2
                ;;
            --lnd-mnemonic)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_LND_MNEMONIC="$2"; shift 2
                ;;
            --ldk-mnemonic)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_LDK_MNEMONIC="$2"; shift 2
                ;;
            --work-dir)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_WORK_DIR="$2"; shift 2
                ;;
            --keep-data)
                CDK_REGTEST_KEEP_DATA="true"; shift
                ;;
            --no-keep-data)
                CDK_REGTEST_KEEP_DATA="false"; shift
                ;;
            --state-file)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_ENV_STATE_FILE="$2"; shift 2
                ;;
            --log-output)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_LOG_OUTPUT="$2"; shift 2
                ;;
            --console-log-level)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_CONSOLE_LOG_LEVEL="$2"; shift 2
                ;;
            --file-log-level)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_FILE_LOG_LEVEL="$2"; shift 2
                ;;
            --headless)
                CDK_REGTEST_HEADLESS="true"; shift
                ;;
            --no-headless)
                CDK_REGTEST_HEADLESS="false"; shift
                ;;
            --skip-build)
                CDK_REGTEST_SKIP_BUILD="true"; shift
                ;;
            --no-skip-build)
                CDK_REGTEST_SKIP_BUILD="false"; shift
                ;;
            --input-fee-ppk)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_INPUT_FEE_PPK="$2"; shift 2
                ;;
            --ldk-fee-percent)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_LDK_FEE_PERCENT="$2"; shift 2
                ;;
            --ldk-reserve-fee-min)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_LDK_RESERVE_FEE_MIN="$2"; shift 2
                ;;
            --bdk-num-confs)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_BDK_NUM_CONFS="$2"; shift 2
                ;;
            --bitcoind-rpc-host)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_BITCOIND_RPC_HOST="$2"; shift 2
                ;;
            --bitcoind-rpc-port)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_BITCOIND_RPC_PORT="$2"; shift 2
                ;;
            --bitcoind-rpc-user)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_BITCOIND_RPC_USER="$2"; shift 2
                ;;
            --bitcoind-rpc-password)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_BITCOIND_RPC_PASSWORD="$2"; shift 2
                ;;
            --zmq-raw-block-port)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_ZMQ_RAW_BLOCK_PORT="$2"; shift 2
                ;;
            --zmq-raw-tx-port)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_ZMQ_RAW_TX_PORT="$2"; shift 2
                ;;
            --initial-blocks)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_INITIAL_BLOCKS="$2"; shift 2
                ;;
            --cln1-port)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_CLN1_PORT="$2"; shift 2
                ;;
            --cln2-port)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_CLN2_PORT="$2"; shift 2
                ;;
            --lnd1-port)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_LND1_PORT="$2"; shift 2
                ;;
            --lnd1-rpc-port)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_LND1_RPC_PORT="$2"; shift 2
                ;;
            --lnd2-port)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_LND2_PORT="$2"; shift 2
                ;;
            --lnd2-rpc-port)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_LND2_RPC_PORT="$2"; shift 2
                ;;
            --ldk-node-port)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_LDK_NODE_PORT="$2"; shift 2
                ;;
            --ldk-setup-port)
                _regtest_require_arg "$1" "$#" || return 1
                CDK_REGTEST_LDK_SETUP_PORT="$2"; shift 2
                ;;
            --skip-ln)
                CDK_REGTEST_SKIP_LN="true"; shift
                ;;
            --no-skip-ln)
                CDK_REGTEST_SKIP_LN="false"; shift
                ;;
            -*)
                echo "❌ Unknown option: $1" >&2
                echo "Run with --help to see available options." >&2
                return 1
                ;;
            *)
                # Backward-compatible positional args: [db] [host]
                if [ "$positional_idx" -eq 0 ]; then
                    CDK_REGTEST_DB="$1"
                elif [ "$positional_idx" -eq 1 ]; then
                    CDK_REGTEST_HOST="$1"
                else
                    echo "❌ Unexpected positional argument: $1" >&2
                    return 1
                fi
                positional_idx=$((positional_idx + 1))
                shift
                ;;
        esac
    done

    regtest_apply_defaults
    regtest_validate_config || return 1
}

regtest_print_config() {
    local var
    echo "# Loaded env file: ${CDK_REGTEST_LOADED_ENV_FILE:-none}"
    for var in "${CDK_REGTEST_ALL_VARS[@]}"; do
        printf '%s=%q\n' "$var" "${!var}"
    done
}

# Write runtime environment state file for `misc/regtest_helper.sh`
regtest_write_state_file() {
    local state_file="$1"
    {
        printf 'export CDK_ITESTS_DIR=%q\n' "${CDK_ITESTS_DIR:-}"
        printf 'export CDK_TEST_MINT_URL=%q\n' "${CDK_TEST_MINT_URL:-}"
        printf 'export CDK_TEST_MINT_URL_2=%q\n' "${CDK_TEST_MINT_URL_2:-}"
        printf 'export CDK_TEST_MINT_URL_3=%q\n' "${CDK_TEST_MINT_URL_3:-}"
        printf 'export CDK_REGTEST_PID=%q\n' "${CDK_REGTEST_PID:-}"
        printf 'export CDK_MINTD_PID=%q\n' "${CDK_MINTD_PID:-}"
        printf 'export CDK_MINTD_LND_PID=%q\n' "${CDK_MINTD_LND_PID:-}"
        printf 'export CDK_MINTD_LDK_PID=%q\n' "${CDK_MINTD_LDK_PID:-}"
        printf 'export CDK_MINTD_DATABASE=%q\n' "${CDK_MINTD_DATABASE:-$CDK_REGTEST_DB}"
        local var
        for var in "${CDK_REGTEST_ALL_VARS[@]}"; do
            printf 'export %s=%q\n' "$var" "${!var:-}"
        done
    } > "$state_file"
}
