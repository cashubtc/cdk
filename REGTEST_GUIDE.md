# CDK Regtest Environment Guide

A comprehensive guide for setting up and using the CDK regtest environment for development and testing.

## Quick Start

### Start the Environment
```bash
# Start regtest with default settings (SQLite, 127.0.0.1, all 3 mints, mprocs TUI)
just regtest

# Run the interactive setup wizard to generate `.env.regtest`
just regtest-setup

# Or pass CLI flags directly
just regtest --mints cln,lnd --headless --work-dir /tmp/cdk-regtest --cln-port 9085

# Backward-compatible positional syntax still works
just regtest sqlite 0.0.0.0

# Inspect all available CLI options or resolved configuration
just regtest --help
just regtest --print-config
```

## Configuration (`.env`, Environment Variables, and CLI)

Regtest settings can be configured through a `.env` file, exported `CDK_REGTEST_*` environment variables, or CLI flags on `just regtest`.

### Precedence (highest to lowest)
1. **CLI flags** passed to `just regtest ...` (including positional `[db] [host]`)
2. **Shell environment variables** (`CDK_REGTEST_*`)
3. **`.env` file** (`--env-file <path>`, or `.env.regtest` in the repository root if present)
4. **Built-in defaults** (see `.env.regtest.example`)

### Interactive Setup Wizard
Use `just regtest-setup` to create or update `.env.regtest` interactively (or copy `.env.regtest.example` manually):
```bash
# Interactive prompt (re-running loads existing values as defaults)
just regtest-setup

# Write default template non-interactively to a custom path
just regtest-setup --defaults --output .env.regtest.local

# Launch regtest using a specific env file
just regtest --env-file .env.regtest.local
```

### Common Configuration Examples
```bash
# Run only the CLN mint in headless mode (no mprocs required)
just regtest --mints cln --headless

# Persist regtest data across restarts (custom --work-dir defaults to --keep-data)
just regtest --work-dir /tmp/cdk-regtest-persist --skip-build

# Configure mint fees and logging via environment variables
CDK_REGTEST_INPUT_FEE_PPK=100 CDK_REGTEST_CONSOLE_LOG_LEVEL=info just regtest

# Run a second isolated regtest instance on custom ports
just regtest --cln-port 9085 --lnd-port 9087 --ldk-port 9089 \
  --bitcoind-rpc-port 19443 --zmq-raw-block-port 29332 --zmq-raw-tx-port 29333 \
  --cln1-port 29846 --cln2-port 29847 \
  --lnd1-port 28449 --lnd1-rpc-port 20009 --lnd2-port 28410 --lnd2-rpc-port 20010 \
  --ldk-node-port 9090 --ldk-setup-port 9092 \
  --state-file /tmp/cdk_regtest_env_2
```

### Key Parameters
| Category | Environment Variable | CLI Flag | Default |
|---|---|---|---|
| **Mint & Storage** | `CDK_REGTEST_DB` | `--db` | `sqlite` (`sqlite` \| `postgres`) |
| | `CDK_REGTEST_POSTGRES_URL` | `--postgres-url` | `""` (also per-mint `*_CLN/LND/LDK_POSTGRES_URL`) |
| | `CDK_REGTEST_HOST` | `--host` | `127.0.0.1` |
| | `CDK_REGTEST_MINTS` | `--mints` | `cln,lnd,ldk` (or `none`) |
| | `CDK_REGTEST_CLN_MINT_PORT` / `LND` / `LDK` | `--cln-port` / `--lnd-port` / `--ldk-port` | `8085` / `8087` / `8089` |
| | `CDK_REGTEST_CLN_MNEMONIC` / `LND` / `LDK` | `--cln-mnemonic` / `--lnd-mnemonic` / `--ldk-mnemonic` | built-in test mnemonics |
| **Persistence** | `CDK_REGTEST_WORK_DIR` | `--work-dir` | auto temp dir |
| | `CDK_REGTEST_KEEP_DATA` | `--keep-data` / `--no-keep-data` | `true` with `--work-dir`, else `false` |
| | `CDK_REGTEST_ENV_STATE_FILE` | `--state-file` | `/tmp/cdk_regtest_env` |
| **Runtime & Mint** | `CDK_REGTEST_HEADLESS` | `--headless` | `false` |
| | `CDK_REGTEST_SKIP_BUILD` | `--skip-build` | `false` |
| | `CDK_REGTEST_LOG_OUTPUT` | `--log-output` | `both` (`stderr` \| `file` \| `both`) |
| | `CDK_REGTEST_CONSOLE_LOG_LEVEL` / `FILE` | `--console-log-level` / `--file-log-level` | `debug` / `debug` |
| | `CDK_REGTEST_INPUT_FEE_PPK` | `--input-fee-ppk` | `0` |
| | `CDK_REGTEST_BDK_NUM_CONFS` | `--bdk-num-confs` | `1` |
| **Bitcoin & LN** | `CDK_REGTEST_BITCOIND_RPC_HOST` / `PORT` | `--bitcoind-rpc-host` / `--bitcoind-rpc-port` | `127.0.0.1` / `18443` |
| | `CDK_REGTEST_BITCOIND_RPC_USER` / `PASSWORD` | `--bitcoind-rpc-user` / `--bitcoind-rpc-password` | `testuser` / `testpass` |
| | `CDK_REGTEST_ZMQ_RAW_BLOCK_PORT` / `TX` | `--zmq-raw-block-port` / `--zmq-raw-tx-port` | `28332` / `28333` |
| | `CDK_REGTEST_INITIAL_BLOCKS` | `--initial-blocks` | `200` |
| | `CDK_REGTEST_CLN1_PORT` / `CLN2_PORT` | `--cln1-port` / `--cln2-port` | `19846` / `19847` |
| | `CDK_REGTEST_LND1_PORT` / `LND1_RPC_PORT` | `--lnd1-port` / `--lnd1-rpc-port` | `18449` / `10009` |
| | `CDK_REGTEST_LND2_PORT` / `LND2_RPC_PORT` | `--lnd2-port` / `--lnd2-rpc-port` | `18410` / `10010` |
| | `CDK_REGTEST_LDK_NODE_PORT` / `SETUP_PORT` | `--ldk-node-port` / `--ldk-setup-port` | `8090` / `8092` |
| | `CDK_REGTEST_SKIP_LN` | `--skip-ln` | `false` |

## Quick Start for Agents
If you are an automated agent, use these commands to quickly prepare the environment:
1. `nix develop .#regtest`
2. `just regtest &` (Run in background if TUI is not needed)
3. `until curl -s $CDK_TEST_MINT_URL/v1/info; do sleep 1; done` (Wait for readiness)

The script will:
1. Check for `mprocs` and offer to install it if missing
2. Build necessary binaries
3. Set up Bitcoin regtest + 4 Lightning nodes + 3 CDK mints
4. Launch `mprocs` TUI showing all component logs
5. All three mints start automatically

### Stop the Environment
Press `q` in mprocs or `Ctrl+C` in the terminal. Everything cleans up automatically.

## Network Components

When running, you get a complete Lightning Network environment:

### Bitcoin Network
- **Bitcoin RPC**: `127.0.0.1:18443` (user: `testuser`, pass: `testpass`)

### Lightning Nodes
- **CLN Node 1**: `$CDK_ITESTS_DIR/cln/one/regtest/lightning-rpc`
- **CLN Node 2**: `$CDK_ITESTS_DIR/cln/two/regtest/lightning-rpc`
- **LND Node 1**: `https://localhost:10009`
- **LND Node 2**: `https://localhost:10010`

### CDK Mints
- **CLN Mint**: `http://127.0.0.1:8085` (connected to CLN node 1)
- **LND Mint**: `http://127.0.0.1:8087` (connected to LND node 2)
- **LDK Node Mint**: `http://127.0.0.1:8089` (embedded LDK Node listening on `127.0.0.1:8090`)

### Environment Variables
Available in all terminals automatically:
- `CDK_TEST_MINT_URL`: CLN mint URL
- `CDK_TEST_MINT_URL_2`: LND mint URL
- `CDK_TEST_MINT_URL_3`: LDK Node mint URL
- `CDK_ITESTS_DIR`: Temporary directory with all data

## Using the Environment

All commands work from any terminal - they automatically find the running environment.

### Lightning Node Operations
```bash
# Get node information
just ln-cln1 getinfo
just ln-cln2 getinfo
just ln-lnd1 getinfo
just ln-lnd2 getinfo

# Create and pay invoices
just ln-cln1 invoice 1000 label "Test payment"
just ln-lnd1 payinvoice <bolt11>

# Check balances and channels
just ln-cln1 listfunds
just ln-lnd1 listchannels
```

### Bitcoin Operations
```bash
just btc getblockchaininfo    # Blockchain status
just btc getbalance          # Wallet balance
just btc-mine 5              # Mine 5 blocks
```

### CDK Mint Operations
```bash
just mint-info        # Show all mints' info
just mint-test        # Run regtest integration test suites
just restart-mints    # Recompile and restart mints
just regtest-status   # Check all components
just regtest-logs     # Show recent logs
```

## mprocs TUI Interface

The `mprocs` interface shows all component logs in real-time:

### Controls
- **Arrow keys**: Navigate between processes
- **Enter**: Focus on a process to see its output
- **Tab**: Switch between process list and output view
- **s**: Start a process (if stopped)
- **k**: Kill a process
- **r**: Restart a process
- **PageUp/PageDown**: Scroll through logs
- **?**: Show help
- **q**: Quit and stop environment

### Process List
- `cln-mint`: CDK mint connected to CLN (auto-started)
- `lnd-mint`: CDK mint connected to LND (auto-started)
- `ldk-node-mint`: CDK mint with embedded LDK Node (auto-started)
- `bitcoind`: Bitcoin regtest node logs
- `cln-one`: CLN node 1 logs
- `cln-two`: CLN node 2 logs
- `lnd-one`: LND node 1 logs
- `lnd-two`: LND node 2 logs
- `ldk-node`: Filtered LDK Node logs

## Development Workflows

### Testing Lightning Payment Flow
```bash
# Terminal 1: Start environment
just regtest

# Terminal 2: Create invoice and pay
just ln-cln1 invoice 1000 test "Test payment"
just ln-lnd1 payinvoice <bolt11_from_above>
just ln-cln1 listinvoices
just ln-lnd1 listpayments
```

### Developing Mint Code
```bash
# Terminal 1: Keep regtest running
just regtest

# Terminal 2: After making code changes
just restart-mints    # Recompiles and restarts all mints
just mint-info       # Test the changes
just mint-test       # Run integration tests
```

### Using CDK CLI Tools
```bash
# Terminal 1: Start environment
just regtest

# Terminal 2: Use environment variables
cargo run --bin cdk-cli -- --mint-url $CDK_TEST_MINT_URL mint-info
cargo run --bin cdk-cli -- --mint-url $CDK_TEST_MINT_URL_2 mint-info
cargo run --bin cdk-cli -- --mint-url $CDK_TEST_MINT_URL_3 mint-info
```

### Direct API Testing
```bash
# Query mint info directly
curl $CDK_TEST_MINT_URL/v1/info | jq
curl $CDK_TEST_MINT_URL/v1/keysets | jq

# Test all three mints
curl http://127.0.0.1:8085/v1/info | jq
curl http://127.0.0.1:8087/v1/info | jq
curl http://127.0.0.1:8089/v1/info | jq
```

## File Structure

All components run in a temporary directory:

```
$CDK_ITESTS_DIR/
├── bitcoin/               # Bitcoin regtest data
├── cln/
│   ├── one/               # CLN node 1 data and debug.log
│   └── two/               # CLN node 2 data and debug.log
├── lnd/
│   ├── one/               # LND node 1 data
│   │   ├── tls.cert
│   │   └── data/chain/bitcoin/regtest/admin.macaroon
│   └── two/               # LND node 2 data
├── cln_mint/              # CLN mint working directory
├── lnd_mint/              # LND mint working directory
├── ldk_node_mint/         # LDK Node mint working directory
├── ldk_mint/              # LDK Node storage and ldk_node.log
├── start_cln_mint.sh      # Mint startup scripts
├── start_lnd_mint.sh
├── start_ldk_node_mint.sh
└── mprocs.yaml            # mprocs configuration
```

## Installation Requirements

### mprocs (TUI Interface)
If not installed, the script will offer to install it:
```bash
# Automatic installation during regtest setup
just regtest

# Manual installation
cargo install mprocs

# Or via package manager
# Ubuntu/Debian: apt install mprocs
# macOS: brew install mprocs
```

### System Dependencies
Managed automatically via Nix development shell:
- Bitcoin Core
- Core Lightning (CLN)
- LND (Lightning Network Daemon)
- PostgreSQL
- Rust toolchain

## Advanced Usage

### Manual mprocs Launch
```bash
# If you need to restart just the mprocs interface
source /tmp/cdk_regtest_env
just regtest-logs
```

### Environment State
The environment creates a state file at `/tmp/cdk_regtest_env` that:
- Shares environment variables between terminals
- Allows `just` commands to work from anywhere
- Automatically cleaned up when environment stops

### Process Management
From within mprocs:
- Restart individual mints after code changes
- Monitor specific component logs
- Start/stop services for testing scenarios

## Troubleshooting

### Environment Not Starting
- Check that ports are available: 8085, 8087, 8089, 8090, 18443, 19846, 19847, 10009, 10010
- Ensure the Nix development shell is active: `nix develop .#regtest`
- Check individual component logs in mprocs

### Helper Commands Not Working
- Ensure the regtest environment is running
- Check that `/tmp/cdk_regtest_env` file exists
- Verify environment variables are set: `echo $CDK_TEST_MINT_URL`

### Connection Issues
- Use `just regtest-status` to check component health
- Check mint logs with `just regtest-logs`
- Verify Lightning node status with `just ln-cln1 getinfo`

### mprocs Issues
- If mprocs crashes, processes continue running
- Use `Ctrl+C` in the original terminal to clean up
- Restart with `just regtest-logs`

## Common Error Solutions

### "Port already in use"
```bash
# Find and kill processes using ports
sudo lsof -ti:8085 | xargs kill -9
sudo lsof -ti:8087 | xargs kill -9
sudo lsof -ti:8089 | xargs kill -9
```

### "Environment not found"
```bash
# Clean up and restart
rm -f /tmp/cdk_regtest_env
just regtest
```

### "Binary not found"
```bash
# Rebuild binaries
just build
just regtest
```

This environment provides everything needed for CDK development and testing in a single, easy-to-use interface! 🎉

## Nextest archive reuse

Integration tests can run from a pre-built nextest archive (`CDK_ITEST_ARCHIVE`,
usually the `.#itest-archive` Nix build) instead of compiling with Cargo.
Running nextest directly with `--archive-file` extracts the roughly 19 GB
archive for every invocation, which is expensive for scripts that run several
test binaries.

CDK extracts each archive once into
`${CDK_NEXTEST_EXTRACT_ROOT:-$TMPDIR/cdk-nextest-extract}/<key>` and reuses the
extracted nextest metadata and test binaries. CI sets a host-level extraction
root so jobs on the same runner share it.

On Linux, extraction and cleanup are coordinated with `flock`: each running
test script holds a shared lease in `<root>/.leases/<key>.lock`, and extracting
a new archive acquires an exclusive `<root>/.extract.lock` and immediately
prunes every other extracted revision whose lease is not currently held (as
well as any unpublished `.extract.*` directories left behind by a killed
extractor). Because the kernel releases `flock` locks automatically on process
exit or `SIGKILL`, crashed jobs never block future runs. On hosts without
`flock`, `misc/itest_helpers.sh` falls back to a `mkdir` lock and prunes
extractions older than three days by mtime.

The nextest archive contains test binaries only. Integration-test harnesses
such as `start_regtest` and `start_fake_mint` are separate Nix packages supplied
by the `regtest` and `integration` development shells.

See [Binary Cache](DEVELOPMENT.md#binary-cache) for the project cache's consumer
and publisher configuration.
