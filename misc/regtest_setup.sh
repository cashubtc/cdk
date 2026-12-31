#!/usr/bin/env bash

# Interactive setup wizard for creating or updating `.env.regtest`.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

source "$SCRIPT_DIR/regtest_config.sh"

OUTPUT_FILE="$PROJECT_ROOT/.env.regtest"
USE_DEFAULTS=false
FORCE=false

show_setup_help() {
    cat <<'EOF'
Usage:
  just regtest-setup [OPTIONS]
  ./misc/regtest_setup.sh [OPTIONS]

Create or update a regtest `.env` configuration file interactively.

Options:
  -o, --output <path>   Output file path (default: .env.regtest)
      --defaults        Write default configuration without prompting
  -f, --force           Overwrite existing output file without asking
  -h, --help            Show this help message and exit
EOF
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        -o|--output)
            if [ "$#" -lt 2 ]; then
                echo "❌ Option $1 requires a path" >&2
                exit 1
            fi
            OUTPUT_FILE="$2"
            shift 2
            ;;
        --output=*)
            OUTPUT_FILE="${1#*=}"
            shift
            ;;
        --defaults)
            USE_DEFAULTS=true
            shift
            ;;
        -f|--force)
            FORCE=true
            shift
            ;;
        -h|--help)
            show_setup_help
            exit 0
            ;;
        *)
            echo "❌ Unknown option: $1" >&2
            show_setup_help >&2
            exit 1
            ;;
    esac
done

# If target file already exists, load its current values as defaults
if [ -f "$OUTPUT_FILE" ]; then
    regtest_load_env_file "$OUTPUT_FILE" "true"
fi
regtest_apply_defaults

prompt_value() {
    local var_name="$1"
    local label="$2"
    local current="${!var_name}"
    local input=""

    printf '%s [%s]: ' "$label" "$current"
    if ! IFS= read -r input; then
        input=""
    fi

    if [ -n "$input" ]; then
        printf -v "$var_name" '%s' "$input"
    fi
}

prompt_yes_no() {
    local label="$1"
    local default_yn="$2"
    local input=""

    printf '%s [%s]: ' "$label" "$default_yn"
    if ! IFS= read -r input; then
        input=""
    fi
    input="$(printf '%s' "$input" | tr '[:upper:]' '[:lower:]')"

    if [ -z "$input" ]; then
        [[ "$default_yn" == Y* ]]
        return
    fi

    [[ "$input" == y* ]]
}

if [ "$USE_DEFAULTS" = "false" ]; then
    echo "=============================================="
    echo "CDK Regtest Configuration Setup"
    echo "=============================================="
    echo "Output file: $OUTPUT_FILE"
    if [ -f "$OUTPUT_FILE" ]; then
        echo "Loaded existing values as defaults. Press Enter to keep current values."
    else
        echo "Press Enter to accept the default value shown in brackets."
    fi
    echo

    echo "--- 1. Mint & Storage Settings ---"
    prompt_value CDK_REGTEST_DB "Database engine (sqlite|postgres)"
    CDK_REGTEST_DB="$(printf '%s' "$CDK_REGTEST_DB" | tr '[:upper:]' '[:lower:]')"
    if [ "$CDK_REGTEST_DB" = "postgres" ]; then
        prompt_value CDK_REGTEST_POSTGRES_URL "PostgreSQL URL (shared default)"
        prompt_value CDK_REGTEST_CLN_POSTGRES_URL "CLN mint PostgreSQL URL (blank = shared)"
        prompt_value CDK_REGTEST_LND_POSTGRES_URL "LND mint PostgreSQL URL (blank = shared)"
        prompt_value CDK_REGTEST_LDK_POSTGRES_URL "LDK mint PostgreSQL URL (blank = shared)"
    fi
    prompt_value CDK_REGTEST_HOST "Mint listen host"
    prompt_value CDK_REGTEST_MINTS "Enabled mints (cln,lnd,ldk or none)"
    CDK_REGTEST_MINTS="$(printf '%s' "$CDK_REGTEST_MINTS" | tr '[:upper:]' '[:lower:]' | tr -d '[:space:]')"

    if regtest_mint_enabled cln; then
        prompt_value CDK_REGTEST_CLN_MINT_PORT "CLN mint HTTP port"
    fi
    if regtest_mint_enabled lnd; then
        prompt_value CDK_REGTEST_LND_MINT_PORT "LND mint HTTP port"
    fi
    if regtest_mint_enabled ldk; then
        prompt_value CDK_REGTEST_LDK_MINT_PORT "LDK Node mint HTTP port"
    fi

    if prompt_yes_no "Customize mint mnemonics?" "y/N"; then
        if regtest_mint_enabled cln; then
            prompt_value CDK_REGTEST_CLN_MNEMONIC "CLN mint mnemonic"
        fi
        if regtest_mint_enabled lnd; then
            prompt_value CDK_REGTEST_LND_MNEMONIC "LND mint mnemonic"
        fi
        if regtest_mint_enabled ldk; then
            prompt_value CDK_REGTEST_LDK_MNEMONIC "LDK mint mnemonic"
        fi
    fi

    echo
    echo "--- 2. Work Directory & Persistence ---"
    prompt_value CDK_REGTEST_WORK_DIR "Custom work directory (blank = temp dir)"
    if [ -n "$CDK_REGTEST_WORK_DIR" ]; then
        CDK_REGTEST_KEEP_DATA="true"
    fi
    prompt_value CDK_REGTEST_KEEP_DATA "Keep data directory on exit (true|false)"
    prompt_value CDK_REGTEST_ENV_STATE_FILE "Runtime state file path"

    echo
    echo "--- 3. Logging, Runtime Mode & Mint Config ---"
    prompt_value CDK_REGTEST_HEADLESS "Headless mode without mprocs (true|false)"
    prompt_value CDK_REGTEST_SKIP_BUILD "Skip cargo build on start (true|false)"
    prompt_value CDK_REGTEST_LOG_OUTPUT "Mint log output (stderr|file|both)"
    prompt_value CDK_REGTEST_CONSOLE_LOG_LEVEL "Console log level (error|warn|info|debug|trace)"
    prompt_value CDK_REGTEST_FILE_LOG_LEVEL "File log level (error|warn|info|debug|trace)"
    prompt_value CDK_REGTEST_INPUT_FEE_PPK "Mint input_fee_ppk"
    prompt_value CDK_REGTEST_BDK_NUM_CONFS "BDK onchain num_confs"
    if regtest_mint_enabled ldk; then
        prompt_value CDK_REGTEST_LDK_FEE_PERCENT "LDK fee_percent"
        prompt_value CDK_REGTEST_LDK_RESERVE_FEE_MIN "LDK reserve_fee_min"
    fi

    echo
    echo "--- 4. Advanced Bitcoin & Lightning Node Settings ---"
    if prompt_yes_no "Configure Bitcoin/LN node ports & RPC credentials?" "y/N"; then
        prompt_value CDK_REGTEST_BITCOIND_RPC_HOST "Bitcoind RPC host"
        prompt_value CDK_REGTEST_BITCOIND_RPC_PORT "Bitcoind RPC port"
        prompt_value CDK_REGTEST_BITCOIND_RPC_USER "Bitcoind RPC user"
        prompt_value CDK_REGTEST_BITCOIND_RPC_PASSWORD "Bitcoind RPC password"
        prompt_value CDK_REGTEST_ZMQ_RAW_BLOCK_PORT "Bitcoind ZMQ rawblock port"
        prompt_value CDK_REGTEST_ZMQ_RAW_TX_PORT "Bitcoind ZMQ rawtx port"
        prompt_value CDK_REGTEST_INITIAL_BLOCKS "Initial blocks to mine"
        prompt_value CDK_REGTEST_SKIP_LN "Skip Lightning nodes (true|false)"
        if [ "$CDK_REGTEST_SKIP_LN" != "true" ]; then
            prompt_value CDK_REGTEST_CLN1_PORT "CLN node 1 P2P port"
            prompt_value CDK_REGTEST_CLN2_PORT "CLN node 2 P2P port"
            prompt_value CDK_REGTEST_LND1_PORT "LND node 1 P2P port"
            prompt_value CDK_REGTEST_LND1_RPC_PORT "LND node 1 gRPC port"
            prompt_value CDK_REGTEST_LND2_PORT "LND node 2 P2P port"
            prompt_value CDK_REGTEST_LND2_RPC_PORT "LND node 2 gRPC port"
            prompt_value CDK_REGTEST_LDK_NODE_PORT "LDK Node runtime P2P port"
            prompt_value CDK_REGTEST_LDK_SETUP_PORT "LDK Node setup P2P port"
        fi
    fi
fi

# Re-apply normalization and validate before writing
regtest_apply_defaults
regtest_validate_config

if [ -f "$OUTPUT_FILE" ] && [ "$FORCE" = "false" ] && [ "$USE_DEFAULTS" = "true" ]; then
    echo "❌ Output file already exists: $OUTPUT_FILE (use --force to overwrite)" >&2
    exit 1
fi

mkdir -p "$(dirname "$OUTPUT_FILE")"

cat > "$OUTPUT_FILE" <<EOF
# Generated by misc/regtest_setup.sh

# Mint & Storage Settings
CDK_REGTEST_DB=$CDK_REGTEST_DB
CDK_REGTEST_POSTGRES_URL="$CDK_REGTEST_POSTGRES_URL"
CDK_REGTEST_CLN_POSTGRES_URL="$CDK_REGTEST_CLN_POSTGRES_URL"
CDK_REGTEST_LND_POSTGRES_URL="$CDK_REGTEST_LND_POSTGRES_URL"
CDK_REGTEST_LDK_POSTGRES_URL="$CDK_REGTEST_LDK_POSTGRES_URL"
CDK_REGTEST_HOST=$CDK_REGTEST_HOST
CDK_REGTEST_MINTS=$CDK_REGTEST_MINTS
CDK_REGTEST_CLN_MINT_PORT=$CDK_REGTEST_CLN_MINT_PORT
CDK_REGTEST_LND_MINT_PORT=$CDK_REGTEST_LND_MINT_PORT
CDK_REGTEST_LDK_MINT_PORT=$CDK_REGTEST_LDK_MINT_PORT
CDK_REGTEST_CLN_MNEMONIC="$CDK_REGTEST_CLN_MNEMONIC"
CDK_REGTEST_LND_MNEMONIC="$CDK_REGTEST_LND_MNEMONIC"
CDK_REGTEST_LDK_MNEMONIC="$CDK_REGTEST_LDK_MNEMONIC"

# Work Directory & Persistence
CDK_REGTEST_WORK_DIR="$CDK_REGTEST_WORK_DIR"
CDK_REGTEST_KEEP_DATA=$CDK_REGTEST_KEEP_DATA
CDK_REGTEST_ENV_STATE_FILE="$CDK_REGTEST_ENV_STATE_FILE"

# Logging, Runtime Mode & Mint Config
CDK_REGTEST_LOG_OUTPUT=$CDK_REGTEST_LOG_OUTPUT
CDK_REGTEST_CONSOLE_LOG_LEVEL=$CDK_REGTEST_CONSOLE_LOG_LEVEL
CDK_REGTEST_FILE_LOG_LEVEL=$CDK_REGTEST_FILE_LOG_LEVEL
CDK_REGTEST_HEADLESS=$CDK_REGTEST_HEADLESS
CDK_REGTEST_SKIP_BUILD=$CDK_REGTEST_SKIP_BUILD
CDK_REGTEST_INPUT_FEE_PPK=$CDK_REGTEST_INPUT_FEE_PPK
CDK_REGTEST_LDK_FEE_PERCENT=$CDK_REGTEST_LDK_FEE_PERCENT
CDK_REGTEST_LDK_RESERVE_FEE_MIN=$CDK_REGTEST_LDK_RESERVE_FEE_MIN
CDK_REGTEST_BDK_NUM_CONFS=$CDK_REGTEST_BDK_NUM_CONFS

# Bitcoin & Lightning Node Settings
CDK_REGTEST_BITCOIND_RPC_HOST=$CDK_REGTEST_BITCOIND_RPC_HOST
CDK_REGTEST_BITCOIND_RPC_PORT=$CDK_REGTEST_BITCOIND_RPC_PORT
CDK_REGTEST_BITCOIND_RPC_USER="$CDK_REGTEST_BITCOIND_RPC_USER"
CDK_REGTEST_BITCOIND_RPC_PASSWORD="$CDK_REGTEST_BITCOIND_RPC_PASSWORD"
CDK_REGTEST_ZMQ_RAW_BLOCK_PORT=$CDK_REGTEST_ZMQ_RAW_BLOCK_PORT
CDK_REGTEST_ZMQ_RAW_TX_PORT=$CDK_REGTEST_ZMQ_RAW_TX_PORT
CDK_REGTEST_INITIAL_BLOCKS=$CDK_REGTEST_INITIAL_BLOCKS
CDK_REGTEST_CLN1_PORT=$CDK_REGTEST_CLN1_PORT
CDK_REGTEST_CLN2_PORT=$CDK_REGTEST_CLN2_PORT
CDK_REGTEST_LND1_PORT=$CDK_REGTEST_LND1_PORT
CDK_REGTEST_LND1_RPC_PORT=$CDK_REGTEST_LND1_RPC_PORT
CDK_REGTEST_LND2_PORT=$CDK_REGTEST_LND2_PORT
CDK_REGTEST_LND2_RPC_PORT=$CDK_REGTEST_LND2_RPC_PORT
CDK_REGTEST_LDK_NODE_PORT=$CDK_REGTEST_LDK_NODE_PORT
CDK_REGTEST_LDK_SETUP_PORT=$CDK_REGTEST_LDK_SETUP_PORT
CDK_REGTEST_SKIP_LN=$CDK_REGTEST_SKIP_LN
EOF

chmod 600 "$OUTPUT_FILE"

echo
echo "✓ Wrote regtest configuration to: $OUTPUT_FILE"
if [ "$OUTPUT_FILE" = "$PROJECT_ROOT/.env.regtest" ]; then
    echo "Start regtest with: just regtest"
else
    echo "Start regtest with: just regtest --env-file \"$OUTPUT_FILE\""
fi
