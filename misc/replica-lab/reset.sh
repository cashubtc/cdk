#!/usr/bin/env bash
# Recreate the lab database and start both replicas from a fresh mint.
set -euo pipefail
source "$(dirname "$0")/lib.sh"
$K scale sts/mintd --replicas=0 >/dev/null 2>&1 || true
$K wait --for=delete pod -l app=mintd --timeout=120s >/dev/null 2>&1 || true
$K delete networkpolicy --all >/dev/null 2>&1 || true
kubectl apply -f "$LAB/kube/infra.yaml" >/dev/null
$K rollout status sts/postgres --timeout=180s >/dev/null
$K rollout status deploy/redis deploy/processor --timeout=180s >/dev/null
$K exec postgres-0 -- psql -U cdk -d postgres -qc "DROP DATABASE IF EXISTS livemint WITH (FORCE)" -c "CREATE DATABASE livemint"
$K exec deploy/redis -- redis-cli FLUSHALL >/dev/null
$K delete job mint-init --ignore-not-found >/dev/null
kubectl apply -f "$LAB/kube/init.yaml" >/dev/null
$K wait --for=condition=complete job/mint-init --timeout=180s >/dev/null
kubectl apply -f "$LAB/kube/mintd.yaml" >/dev/null
$K scale sts/mintd --replicas=2 >/dev/null
$K rollout status sts/mintd --timeout=300s >/dev/null
for port in 8185 8195; do
  for _ in $(seq 1 60); do curl -sf -m 3 "http://127.0.0.1:$port/v1/info" >/dev/null && break; sleep 1; done
done
$K get pods -o wide | grep -E "mintd|postgres"
