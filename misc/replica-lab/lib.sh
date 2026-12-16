# Shared settings for the replica lab scripts. Sourced, not run.
LAB="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$LAB/../.." && pwd)"
STATE="$LAB/.state"
CLUSTER="${CLUSTER:-cdk-bus-lab}"
IMAGE="${IMAGE:-cdk-lab/mintd:local}"
SRV="k3d-$CLUSTER-server-0"
export KUBECONFIG="$STATE/kubeconfig"
K="kubectl -n buslab"
