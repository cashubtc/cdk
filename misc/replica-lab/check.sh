#!/usr/bin/env bash
# Compare the workload's census with the database after a run.
# Usage: check.sh <workload log>
source "$(dirname "$0")/lib.sh"
LOG="${1:?usage: $0 <workload log>}"
PSQL="$K exec -i postgres-0 -- psql -U cdk -d livemint"
SUMMARY="$(grep LIVE_SUMMARY "$LOG" | sed 's/LIVE_SUMMARY //')"
[ -n "$SUMMARY" ] || { echo "no LIVE_SUMMARY in $LOG"; exit 1; }
echo "$SUMMARY" | python3 -I -c '
import collections, json, sys
s = json.load(sys.stdin)
print(json.dumps({k: v for k, v in s.items() if k not in ("errors", "unspent_by_source", "pending_by_source", "spent_by_source")}))
for e, n in collections.Counter(e.split(": ", 1)[-1][:110] for e in s["errors"]).most_common(10):
    print("  ", n, e)'
grep BUS_SUMMARY "$LOG"
$PSQL -tA -F'|' < "$LAB/invariants.sql" | grep -v '^keysets'
DB=$($PSQL -tAc "SELECT (SELECT COALESCE(sum(amount),0) FROM blind_signature WHERE c IS NOT NULL) - (SELECT COALESCE(sum(amount),0) FROM proof WHERE state='SPENT')")
ACCOUNTED=$(echo "$SUMMARY" | python3 -I -c 'import json, sys; s = json.load(sys.stdin); print(s["accounted_unspent"] + s["accounted_pending"])')
echo "db_outstanding=$DB accounted=$ACCOUNTED gap=$((DB - ACCOUNTED))"
