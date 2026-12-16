#!/usr/bin/env bash
# Fault injection against the k3d replicas while the workload runs: 30 faults
# over about 24 minutes. Usage: chaos.sh [log file]
source "$(dirname "$0")/lib.sh"
LOG="${1:-$STATE/chaos.log}"
log() { echo "$(date +%H:%M:%S) $*" | tee -a "$LOG"; }
node_of() { $K get pod "$1" -o jsonpath='{.spec.nodeName}'; }
ip_of() { $K get pod "$1" -o jsonpath='{.status.podIP}'; }
sql() { $K exec postgres-0 -- psql -U cdk -d livemint -tAc "$1" 2>&1 | tail -1; }
rotate() { $K exec "$1" -- cdk-mint-cli --addr http://127.0.0.1:8186 rotate-next-keyset --unit sat 2>&1 | tail -1 | cut -c1-60; }
gap() { sleep "${1:-20}"; }
ready() { $K rollout status sts/mintd --timeout=180s >/dev/null 2>&1; }
# Node-namespace pids of postgres backends serving the bus sessions.
bus_pids() {
  local ports; ports=$(sql "SELECT string_agg(client_port::text, ' ') FROM pg_stat_activity WHERE datname='livemint' AND (query ILIKE 'LISTEN%' OR query ILIKE '%pg_notify%' OR query = '') AND pid <> pg_backend_pid()")
  for p in $ports; do docker exec $SRV sh -c "ps -o pid,args | grep 'postgres: cdk livemint .*($p)' | grep -v grep | awk '{print \$1}'"; done
}
pg_pids() { docker exec $SRV sh -c "ps -o pid,args | grep -E '(^ *[0-9]+ postgres)' | grep -v grep | awk '{print \$1}'" | tr '\n' ' '; }
redis_pid() { docker exec $SRV pidof redis-server; }
blackhole() { # $1 pod, $2 target pod, $3 seconds
  local a b; a=$(ip_of "$1"); b=$(ip_of "$2")
  for n in $SRV $(node_of "$1"); do docker exec $n sh -c "iptables -I FORWARD 1 -s $a -d $b -j DROP; iptables -I FORWARD 1 -s $b -d $a -j DROP"; done
  sleep "$3"
  for n in $SRV $(node_of "$1"); do docker exec $n sh -c "iptables -D FORWARD -s $a -d $b -j DROP; iptables -D FORWARD -s $b -d $a -j DROP"; done
}
: > "$LOG"; gap 30
log "F01 rotate keyset via mintd-0: $(rotate mintd-0)"; gap
log "F02 rotate concurrently via both"; (rotate mintd-0 >/dev/null &); rotate mintd-1 >/dev/null; gap
log "F03 terminate bus sessions: $(sql "SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity WHERE datname='livemint' AND (query ILIKE 'LISTEN%' OR query ILIKE '%pg_notify%' OR query = '') AND pid <> pg_backend_pid()")"; gap
P=$(bus_pids | tr '\n' ' '); log "F04 SIGSTOP bus backends [$P] for 60s"; docker exec $SRV kill -STOP $P; sleep 60; docker exec $SRV kill -CONT $P; log "F04 SIGCONT bus backends"; gap
log "F05 graceful delete mintd-1"; $K delete pod mintd-1 --wait=false >/dev/null; gap 30; ready
log "F06 force kill mintd-0"; $K delete pod mintd-0 --grace-period=0 --force >/dev/null 2>&1; gap 30; ready
log "F07 blackhole mintd-0 <-> postgres for 60s"; blackhole mintd-0 postgres-0 60; log "F07 heal"; gap
P=$(pg_pids); log "F08 freeze all postgres processes 30s"; docker exec $SRV kill -STOP $P; sleep 30; docker exec $SRV kill -CONT $P; log "F08 thaw postgres"; gap
N=$(node_of mintd-1); log "F09 freeze node $N (mintd-1) 30s"; docker pause $N >/dev/null; sleep 30; docker unpause $N >/dev/null; log "F09 unfreeze"; gap
log "F10 crash-restart postgres (immediate)"; $K exec postgres-0 -- su postgres -c "pg_ctl -D /var/lib/postgresql/data stop -m immediate" >/dev/null 2>&1; gap 30
log "F11 redis outage 30s"; $K scale deploy/redis --replicas=0 >/dev/null; sleep 30; $K scale deploy/redis --replicas=1 >/dev/null; log "F11 redis back"; gap
R=$(redis_pid); log "F12 freeze redis 30s"; docker exec $SRV kill -STOP $R; sleep 30; docker exec $SRV kill -CONT $R; log "F12 thaw redis"; gap
log "F13 restart payment processor"; $K delete pod -l app=processor --wait=false >/dev/null; gap 30
log "F14 kill both mint pods at once"; $K delete pod mintd-0 mintd-1 --grace-period=0 --force >/dev/null 2>&1; gap 30; ready
N=$(node_of mintd-0); log "F15 node loss $N (mintd-0) 60s"; docker stop $N >/dev/null; sleep 60; docker start $N >/dev/null; log "F15 node back"; gap 30; ready
log "F16 blackhole mintd-1 <-> postgres for 75s"; blackhole mintd-1 postgres-0 75; log "F16 heal"; gap
log "F17 rotate keyset via mintd-1: $(rotate mintd-1)"; gap
P=$(bus_pids | tr '\n' ' '); log "F18 SIGSTOP bus backends [$P] for 45s"; docker exec $SRV kill -STOP $P; sleep 45; docker exec $SRV kill -CONT $P; log "F18 SIGCONT"; gap
N=$(node_of mintd-0); log "F19 freeze node $N (mintd-0) 45s"; docker pause $N >/dev/null; sleep 45; docker unpause $N >/dev/null; log "F19 unfreeze"; gap
log "F20 rolling restart of mintd"; $K rollout restart sts/mintd >/dev/null; ready; log "F20 rollout done"; gap
log "F21 scale to one replica for 60s"; $K scale sts/mintd --replicas=1 >/dev/null; sleep 60; $K scale sts/mintd --replicas=2 >/dev/null; ready; log "F21 back to two"; gap
log "F22 graceful postgres restart (fast)"; $K exec postgres-0 -- su postgres -c "pg_ctl -D /var/lib/postgresql/data stop -m fast" >/dev/null 2>&1; gap 30
log "F23 blackhole mintd-0 <-> redis for 45s"; blackhole mintd-0 "$($K get pod -l app=redis -o jsonpath='{.items[0].metadata.name}')" 45; log "F23 heal"; gap
log "F24 terminate bus sessions again: $(sql "SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity WHERE datname='livemint' AND (query ILIKE 'LISTEN%' OR query ILIKE '%pg_notify%' OR query = '') AND pid <> pg_backend_pid()")"; gap 10
log "F25 terminate bus sessions third time: $(sql "SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity WHERE datname='livemint' AND (query ILIKE 'LISTEN%' OR query ILIKE '%pg_notify%' OR query = '') AND pid <> pg_backend_pid()")"; gap
A=$(node_of mintd-0); B=$(node_of mintd-1); log "F26 freeze both mint nodes $A $B 30s"; docker pause $A $B >/dev/null; sleep 30; docker unpause $A $B >/dev/null; log "F26 unfreeze both"; gap 30
log "F27 force kill mintd-1 during concurrent rotation"; (rotate mintd-0 >/dev/null &); $K delete pod mintd-1 --grace-period=0 --force >/dev/null 2>&1; gap 30; ready
P=$(pg_pids); log "F28 freeze all postgres 45s"; docker exec $SRV kill -STOP $P; sleep 45; docker exec $SRV kill -CONT $P; log "F28 thaw"; gap
N=$(node_of mintd-1); log "F29 node loss $N (mintd-1) 45s"; docker stop $N >/dev/null; sleep 45; docker start $N >/dev/null; log "F29 node back"; gap 30; ready
log "F30 crash-restart postgres again"; $K exec postgres-0 -- su postgres -c "pg_ctl -D /var/lib/postgresql/data stop -m immediate" >/dev/null 2>&1; gap 30
log "chaos done"
