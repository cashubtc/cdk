#!/usr/bin/env bash
# One run: the workload and the chaos script in parallel, then the books check.
# Usage: run.sh [load seconds] [workers]. Outputs go to .state/runs/<time>/.
set -uo pipefail
source "$(dirname "$0")/lib.sh"
DUR="${1:-1560}"; WORKERS="${2:-10}"
R="$STATE/runs/$(date -u +%Y%m%dT%H%M%SZ)"; mkdir -p "$R"
cargo build --release --manifest-path "$LAB/workload/Cargo.toml" --target-dir "$STATE/target"
FOLLOW=()
for pod in mintd-0 mintd-1; do
  ( since=""; while [ ! -f "$R/stop" ]; do $K logs -f $since "$pod" >> "$R/$pod.log" 2>/dev/null; since="--since=3s"; sleep 1; done ) &
  FOLLOW+=($!)
done
( LIVE_MINT_URLS=http://127.0.0.1:8185,http://127.0.0.1:8195 LIVE_DURATION_SECS="$DUR" LIVE_WORKERS="$WORKERS" \
  "$STATE/target/release/replica-lab-workload" > "$R/workload.log" 2>&1
  echo "WORKLOAD_EXIT=$?" >> "$R/workload.log" ) &
WORKLOAD=$!
sleep 5
"$LAB/chaos.sh" "$R/chaos.log" > /dev/null
wait "$WORKLOAD"
touch "$R/stop"
pkill -f "kubectl -n buslab logs -f" 2>/dev/null
for pid in "${FOLLOW[@]}"; do kill "$pid" 2>/dev/null; done
"$LAB/check.sh" "$R/workload.log" > "$R/check.txt" 2>&1
echo "run outputs: $R"
cat "$R/check.txt"
