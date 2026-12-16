#!/usr/bin/env bash
# Create the k3d cluster if needed and load a mintd image built from HEAD.
# Only committed changes are built.
set -euo pipefail
source "$(dirname "$0")/lib.sh"
mkdir -p "$STATE"
if ! k3d cluster get "$CLUSTER" >/dev/null 2>&1; then
  k3d cluster create "$CLUSTER" --agents 2 -p "8185:30185@server:0" -p "8195:30195@server:0" \
    --k3s-arg "--disable=traefik@server:0" --kubeconfig-update-default=false --wait
fi
k3d kubeconfig get "$CLUSTER" > "$STATE/kubeconfig"
git -C "$ROOT" archive --format=tar HEAD | docker build -t "$IMAGE" -f misc/replica-lab/Dockerfile -
# PostgreSQL and Redis are pulled by the cluster itself.
k3d image import -c "$CLUSTER" --mode direct "$IMAGE"
