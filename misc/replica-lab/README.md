# Replica lab

A local chaos test for replicated mints. Two `cdk-mintd` replicas share one
PostgreSQL database on a [k3d](https://k3d.io) cluster, with Redis and the fake
payment processor. A wallet workload sends every request to a random replica
and, for each send/receive and melt, watches the final state from the other
replica over a NUT-17 WebSocket. Meanwhile `chaos.sh` injects 30 faults:

- keyset rotations;
- killed, frozen and blackholed bus sessions;
- pod and node loss;
- PostgreSQL and Redis restarts, freezes and partitions.

Afterwards `check.sh` compares the mint's books with what the workload
recovered.

Nothing here runs in CI.

## Requirements

- Docker with at least 8 CPUs and 12 GB of memory;
- `k3d`, `kubectl` and a Rust toolchain;
- `python3` and `curl`.

The scripts use the host ports 8185 and 8195.

## Run

From the repository root:

```sh
misc/replica-lab/up.sh       # cluster, plus an image of the committed HEAD
misc/replica-lab/reset.sh    # fresh database, both replicas running
misc/replica-lab/run.sh      # 26 minutes of load with chaos, then the check
```

`run.sh [seconds] [workers]` changes the load duration (default 1560) and the
number of workers (default 10). After the load ends, the workload recovers every
output it blinded, which takes several more minutes. Logs, the chaos timeline
and the check go to `misc/replica-lab/.state/runs/<time>/`.

Run `reset.sh` before every run. `up.sh` rebuilds the image from the current
commit; uncommitted changes are not included. `k3d cluster delete cdk-bus-lab`
removes everything.

## Reading the results

`check.sh` prints the workload summary, the bus watcher summary and the
database invariants. A healthy run has:

| Line | Expected |
| --- | --- |
| `gap` | `0`: every signed sat is unspent with a workload wallet, pending, or spent |
| `double_spend_violations` | `0` |
| `mint_overissued`, `dup_payment_ids`, `locked_melts` | `0` |
| `BUS_SUMMARY.missed` | `0`, or only inside a fault that silently cuts a replica's database connection before it is detected (about 15 s) |

A melt can stay `PENDING` with one incomplete saga when a replica's node is
stopped right after it dispatched the payment. The fake payment processor then
cannot report whether the payment happened, so the mint keeps it pending.

Workload errors are expected while a fault is active: dropped connections,
database connection errors, and funding quotes that were not paid in time.

## Files

| File | Purpose |
| --- | --- |
| `up.sh`, `reset.sh`, `run.sh`, `chaos.sh`, `check.sh` | Cluster setup, fresh mint, one run, fault schedule, books check |
| `lib.sh` | Shared settings (`CLUSTER`, `IMAGE`) |
| `kube/` | PostgreSQL, Redis, the payment processor, the config init job and the mintd StatefulSet |
| `Dockerfile` | Image with `cdk-mintd`, `cdk-payment-processor` and `cdk-mint-cli` |
| `invariants.sql` | Database checks run by `check.sh` |
| `workload/` | The wallet workload and bus watcher, a standalone crate outside the workspace |
