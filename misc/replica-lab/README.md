# Replica lab

A chaos test for replicated mints, written as a
[NixOS VM test](https://nixos.org/manual/nixos/stable/#sec-nixos-tests). Four
virtual machines run on one host:

| VM | Runs |
| --- | --- |
| `mint0`, `mint1` | `cdk-mintd`, two replicas of one mint |
| `infra` | PostgreSQL 16, Redis and the fake payment processor |
| `client` | the wallet workload |

The workload sends every request to a random replica. For each send/receive and
melt, it watches the final state from the other replica over a NUT-17 WebSocket.
Meanwhile the test injects 42 faults:

- keyset rotations;
- ended, frozen and blackholed bus sessions;
- killed, restarted, frozen and paused mints, and lost nodes;
- PostgreSQL, Redis and payment processor restarts, freezes and partitions;
- a locked table, ended database sessions and a slow, lossy link;
- a mint frozen, and one paused with its clocks, for longer than a melt lease;
- a mint with a wrong clock;
- power loss of the PostgreSQL node, and of both mints at once.

Most faults prove that they took effect, for example by counting the packets
they dropped. After each fault, every replica has to complete a mint, a swap
and a melt again within four minutes. At the end the test compares the mint's
books with what the workload recovered.

CI does not run this test. It is a flake package, not a check.

## Requirements

- Linux with Nix, and hardware virtualization (`/dev/kvm`);
- 12 CPUs and 16 GB of memory. The VMs use 12 virtual CPUs and 12 GB.

The flake has no macOS package for it. A Linux VM with nested virtualization
is too slow, so use a Linux machine.

## Run

From the repository root:

```sh
nix build -L .#replica-lab
```

A run takes about 55 minutes after the build. Nix keeps a successful result, so
add `--rebuild` to run it again. For six of the faults in about ten minutes:

```sh
nix build -L .#replica-lab-quick
```

`result/` holds `report.json`, the workload log and both mints' logs. A failed
run keeps no `result/`. If it failed in the final checks, the build log holds
the same report (`nix log .#replica-lab`). If a fault could not be injected, or
a replica did not work again, the log ends there.

To choose the faults, by their ids in `test.py`, or the number of workers:

```sh
nix build -L --impure --expr '(builtins.getFlake (toString ./.)).packages.${builtins.currentSystem}.replica-lab.override {
  faults = [ "F07" "F15" ];
  workers = 20;
}'
```

The load runs until one minute after the last fault.

## What has to hold

The test fails unless:

- the workload ran to its end, completed mints, swaps and melts, and received
  live notifications;
- every replica worked again after every fault;
- every signed sat is unspent with a workload wallet, pending, or spent;
- the value issued for paid mint quotes, minus the payments and fees the mint
  recorded for melts, equals the signed value minus the spent value;
- every paid melt is recorded with its payment, and the totals the mint keeps
  per keyset match the signatures and spent proofs;
- no double spend was accepted, no quote was over-issued, and every quote's
  paid and issued amounts match its recorded payments and issuances;
- no melt stayed locked, and nothing stayed pending without an unfinished melt;
- the only unfinished operations are melts that a fault cut off from the
  payment they dispatched (see below);
- every missed notification fell in a fault that can hide one on that mint: a
  frozen, paused or lost mint, or the first seconds of a database connection
  that was cut without an error;
- one keyset is active, and both mints serve the keysets in the database;
- no mint panicked or exited on its own, and no database transaction or lock
  wait was left.

These are expected and do not fail the test:

- **Workload errors** while a fault is active, such as dropped connections.
- **Melts that stay `PENDING`** when a mint is killed, or the payment processor
  restarts, during a payment. The fake payment processor then forgets the
  payment, so the mint cannot learn whether it happened and keeps the melt
  pending.
- **Refused subscriptions** (`bus.refused` in the report): a mint closed a
  WebSocket to make the client resynchronize, and no replica accepted a new
  subscription in six attempts. The client has to poll meanwhile.

## Files

| File | Purpose |
| --- | --- |
| `default.nix` | The virtual machines |
| `mint.toml` | Configuration of both mints |
| `test.py` | Fault schedule and checks |
| `invariants.sql` | Database checks after the run |
| `crates/cdk-integration-tests/src/bin/replica_workload.rs` | The workload |
