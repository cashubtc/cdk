# Fault schedule and checks of the replica lab. Appended to the settings that
# default.nix writes: FAULTS and INVARIANTS.
import collections
import json
import os
import re
import time
import typing

BUS_SESSIONS = (
    "FROM pg_stat_activity WHERE datname='livemint' AND (query ILIKE 'LISTEN%'"
    " OR query ILIKE '%pg_notify%' OR query = '') AND pid <> pg_backend_pid()"
)
# A watcher gives up 15 s after its operation, and a cut bus session is noticed
# within 15 s, so a fault can explain a miss this long after it stopped hiding
# notifications.
MISS_GRACE = 30
# A mint notices within this time that its bus session is cut, and closes its
# WebSockets. Only before that can the cut hide a notification.
BUS_DETECTION = 15
# A melt starts this long, at most, before a cut can separate the mint from the
# payment it has dispatched.
STRAND_LEAD = 15
# Load after the last fault. A mint that did not recover misses notifications.
QUIET_TAIL = 60
# Every replica has to work again this soon after a fault.
RECOVERY_LIMIT = 240
STUCK_TRANSACTIONS = (
    "SELECT count(*) FROM pg_stat_activity WHERE datname='livemint'"
    " AND state LIKE 'idle in transaction%'"
    " AND state_change < now() - interval '30 seconds'"
)

timeline = []


def utc(at):
    return time.strftime("%H:%M:%SZ", time.gmtime(at))


def note(message):
    timeline.append(f"{utc(time.time())} {message}")
    print(f"CHAOS {timeline[-1]}", flush=True)


def sql(query, timeout=60):
    return infra.succeed(
        f'sudo -u postgres psql -d livemint -qtAc "{query}"', timeout=timeout
    ).strip()


def address(machine, of):
    """The IPv4 address of `of`, as `machine` resolves it."""
    return machine.succeed(f"getent ahostsv4 {of} | head -1 | cut -d' ' -f1").strip()


def progress():
    """Operations each replica has completed, as the workload last printed them."""
    line = client.succeed("grep '^PROGRESS .*}$' /var/log/workload.log | tail -1")
    return json.loads(line.split(" ", 1)[1])


def wait_for_work(since):
    """Wait until every replica has completed a mint, a swap and a melt again."""
    started = time.time()
    while True:
        now = progress()
        behind = [
            f"{kind} on {url}"
            for url, done in now.items()
            for kind, count in done.items()
            if count <= since[url][kind]
        ]
        if not behind:
            return time.time() - started
        assert time.time() - started < RECOVERY_LIMIT, f"no work after the fault: {behind}"
        time.sleep(2)


def lasting(query):
    """Rows present in three samples, 5 s apart.

    Periodic recovery leases each unfinished melt for a moment, which is not a
    melt that stayed locked.
    """
    rows = set(sql(query).splitlines())
    for _ in range(2):
        if not rows:
            break
        time.sleep(5)
        rows &= set(sql(query).splitlines())
    return sorted(rows)


def ready(*mints):
    for machine in mints:
        machine.wait_until_succeeds(
            "curl -sf -m 3 http://127.0.0.1:8085/v1/info", timeout=180
        )


def rotate(machine):
    _, output = machine.execute(
        "cdk-mint-cli --addr http://127.0.0.1:8186 rotate-next-keyset --unit sat 2>&1"
        " | tail -1 | cut -c1-60",
        timeout=60,
    )
    output = output.strip()
    assert "Rotated" in output, f"rotation failed: {output}"
    return output


def keysets():
    return int(sql("SELECT count(*) FROM keyset WHERE unit='sat'"))


def rotate_in_background(machine):
    machine.succeed(
        "systemd-run --quiet --collect cdk-mint-cli --addr http://127.0.0.1:8186"
        " rotate-next-keyset --unit sat"
    )


def rotate_one():
    note(f"  {rotate(mint0)}")


def rotate_other():
    note(f"  {rotate(mint1)}")


def expect_rotations(expected):
    """The background rotation has no output to check, so count keysets."""
    deadline = time.time() + 30
    while keysets() < expected:
        assert time.time() < deadline, "a rotation is missing"
        time.sleep(1)


def rotate_concurrently():
    expected = keysets() + 2
    rotate_in_background(mint0)
    rotate(mint1)
    expect_rotations(expected)


def end_bus_sessions():
    ended = int(sql(f"SELECT count(pg_terminate_backend(pid)) {BUS_SESSIONS}"))
    note(f"  ended {ended}")
    assert ended >= 2, "a mint had no bus session"


def pause_processes(pids, seconds):
    assert pids, "no process to pause"
    note(f"  pausing {pids}")
    infra.succeed(f"kill -STOP {pids}")
    states = infra.succeed(f"ps -o stat= -p '{pids}'").split()
    assert all(state.startswith("T") for state in states), f"not stopped: {states}"
    time.sleep(seconds)
    infra.succeed(f"kill -CONT {pids}")


def freeze_bus_sessions(seconds):
    pids = sql(f"SELECT string_agg(pid::text, ' ') {BUS_SESSIONS}")
    pause_processes(pids, seconds)


def freeze_postgres(seconds, meanwhile=None):
    """Stop every PostgreSQL process. `meanwhile` runs 5 s into the freeze."""
    infra.succeed("pkill -STOP -u postgres")
    started = time.time()
    states = infra.succeed("ps -o stat= -u postgres").split()
    assert states and all(state.startswith("T") for state in states), f"not stopped: {states}"
    note(f"  paused {len(states)} PostgreSQL processes")
    if meanwhile:
        time.sleep(5)
        meanwhile()
    time.sleep(max(0, seconds - (time.time() - started)))
    infra.succeed("pkill -CONT -u postgres")


def freeze_redis(seconds):
    pid = infra.succeed("systemctl show -P MainPID redis-lab").strip()
    pause_processes(pid, seconds)


def processor_pid():
    return infra.succeed("systemctl show -P MainPID payment-processor").strip()


def freeze_processor(seconds):
    pause_processes(processor_pid(), seconds)


def end_mint_sessions(times):
    """End every database session of the mints: queries, transactions and bus."""
    ended = 0
    for _ in range(times):
        ended += int(
            sql(
                "SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity"
                " WHERE usename='cdk'"
            )
        )
        time.sleep(2)
    note(f"  ended {ended} sessions")
    assert ended > 0, "no session to end"


def lock_table(table, seconds):
    """Hold the table as a schema change would. Every statement on it waits."""
    output = sql(
        f"BEGIN; LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE; SELECT pg_sleep({seconds});"
        " SELECT count(*) FROM pg_locks WHERE NOT granted; COMMIT",
        timeout=seconds + 60,
    )
    waiting = [line for line in output.split() if line.isdigit()][-1]
    note(f"  {waiting} statements were waiting")
    assert int(waiting) > 0, "nothing waited for the lock"


def redis_outage(seconds):
    infra.succeed("systemctl stop redis-lab")
    time.sleep(seconds)
    infra.succeed("systemctl start redis-lab")


def stop_postgres(mode, down=0):
    data = infra.succeed("sudo -u postgres psql -tAc 'SHOW data_directory'").strip()
    infra.succeed(f"sudo -u postgres $(which pg_ctl) -D {data} stop -m {mode}")
    infra.wait_until_fails("systemctl is-active postgresql", timeout=60)
    time.sleep(down)
    infra.succeed("systemctl reset-failed postgresql; systemctl start postgresql")


def restart_processor():
    infra.succeed("systemctl restart payment-processor")


def stop_and_start(machine):
    machine.succeed("systemctl restart cdk-mintd")


def kill(*mints):
    pids = {m: m.succeed("systemctl show -P MainPID cdk-mintd").strip() for m in mints}
    assert "0" not in pids.values(), "a mint was not running"
    for machine in mints:
        machine.succeed("systemctl kill -s KILL cdk-mintd")
    for machine, pid in pids.items():
        machine.wait_until_fails(f"kill -0 {pid}", timeout=10)


def kill_during_rotation():
    expected = keysets() + 1
    rotate_in_background(mint0)
    kill(mint1)
    expect_rotations(expected)


def rolling_restart():
    for machine in (mint1, mint0):
        machine.succeed("systemctl restart cdk-mintd")
        ready(machine)


def one_replica(seconds):
    mint1.succeed("systemctl stop cdk-mintd")
    time.sleep(seconds)
    mint1.succeed("systemctl start cdk-mintd")


def blackhole(machine, port, seconds):
    """Drop packets in both directions, so neither side sees an error."""
    from_infra = f"INPUT -s {address(machine, 'infra')} -p tcp --sport {port} -j DROP"
    from_mint = f"INPUT -s {address(infra, machine.name)} -p tcp --dport {port} -j DROP"
    machine.succeed(f"iptables -I {from_infra}")
    infra.succeed(f"iptables -I {from_mint}")
    time.sleep(seconds)
    # Prove that the rules matched traffic before removing them.
    count = "iptables -nvxL INPUT | awk '/DROP/ {print $1}'"
    dropped = int(infra.succeed(count).strip())
    note(f"  dropped {dropped} packets from {machine.name} and {machine.succeed(count).strip()} to it")
    assert dropped > 0, "the blackhole matched no traffic"
    machine.succeed(f"iptables -D {from_infra}")
    infra.succeed(f"iptables -D {from_mint}")


def degrade_link(machine, seconds):
    """Delay and drop the mint's outgoing packets, to PostgreSQL and clients alike."""
    device = machine.succeed(
        f"ip -o route get {address(machine, 'infra')} | grep -o 'dev [^ ]*' | cut -d' ' -f2"
    ).strip()
    machine.succeed(f"tc qdisc add dev {device} root netem delay 150ms 50ms loss 3%")
    time.sleep(seconds)
    counters = re.search(
        r"(\d+) pkt \(dropped (\d+)", machine.succeed(f"tc -s qdisc show dev {device} root")
    )
    machine.succeed(f"tc qdisc del dev {device} root")
    assert counters, "no netem counters"
    note(f"  delayed {counters[1]} packets and dropped {counters[2]}")
    assert int(counters[2]) > 0, "the link dropped nothing"


def freeze(machine):
    """Stop every mint thread. The kernel keeps acknowledging packets."""
    machine.succeed("systemctl freeze cdk-mintd")
    client.fail(f"curl -sf -m 2 http://{machine.name}:8085/v1/info")


def thaw(machine):
    machine.succeed("systemctl thaw cdk-mintd")


def freeze_mints(mints, seconds):
    started = time.time()
    for machine in mints:
        freeze(machine)
    time.sleep(max(0, seconds - (time.time() - started)))
    for machine in mints:
        thaw(machine)


def lose_nodes(machines, seconds):
    """Cut the power, then boot again."""
    for machine in machines:
        # The checks read the journal, so keep it up to the cut.
        machine.succeed("journalctl --sync")
        machine.crash()
    time.sleep(seconds)
    for machine in machines:
        machine.start()


def lose_infra(seconds):
    """PostgreSQL, Redis and the payment processor lose power at once."""
    lose_nodes([infra], seconds)
    infra.wait_for_unit("postgresql.target")


def skew_clock(machine, offset, seconds):
    """Set the mint's wall clock wrong, then right again."""
    machine.succeed(f"date -s @{time.time() + offset:.3f}")
    ahead = float(machine.succeed("date +%s.%N").strip()) - time.time()
    note(f"  {machine.name}'s clock is {ahead:.0f} s ahead")
    assert abs(ahead - offset) < 5, "the clock did not move"
    time.sleep(seconds)
    machine.succeed(f"date -s @{time.time():.3f}")


def pause(machine):
    """Stop the whole VM, kernel and clocks included."""
    machine.send_monitor_command("stop")


def resume(machine):
    """Continue the VM and correct its wall clock."""
    machine.send_monitor_command("cont")
    behind = time.time() - float(machine.succeed("date +%s.%N").strip())
    machine.succeed(f"date -s @{time.time():.3f}")
    note(f"  {machine.name}'s clock was {behind:.1f} s behind")


def pause_vm(machine, seconds):
    pause(machine)
    time.sleep(seconds)
    resume(machine)


def outlive_lease(machine, stop, start, seconds):
    """Stop a mint for longer than a melt lease while its payments complete.

    The payment processor is held first, so the mint has payments in flight
    when it stops. Released, the processor completes them, and only the other
    mint can notice. That mint takes the melts over once their leases run out.
    """
    other = mint1 if machine is mint0 else mint0
    since = time.time()
    pid = processor_pid()
    infra.succeed(f"kill -STOP {pid}")
    time.sleep(6)
    stop(machine)
    infra.succeed(f"kill -CONT {pid}")
    time.sleep(seconds)
    taken = other.succeed(
        f"journalctl -u cdk-mintd --since=@{since:.0f} --no-pager"
        " | grep -c 'Finalizing paid melt quote' || true"
    ).strip()
    start(machine)
    note(f"  {other.name} finished {taken} melts of {machine.name}")


class Fault(typing.NamedTuple):
    name: str
    description: str
    inject: typing.Callable[[], object]
    # Seconds to wait afterwards.
    gap: int = 20
    # Mints whose watchers the fault can leave waiting without an error.
    silent: tuple[str, ...] = ()
    # Seconds from its start for which it can do so. The whole fault if None.
    silent_for: int | None = None
    # Whether it can cut a mint off from a payment it has dispatched. The fake
    # payment processor forgets such a payment, so the melt stays pending.
    strands: bool = False


BOTH = ("mint0", "mint1")
SCHEDULE = [
    Fault("F01", "rotate keyset via mint0", rotate_one),
    Fault("F02", "rotate keyset via both at once", rotate_concurrently),
    Fault("F03", "end bus sessions", end_bus_sessions),
    Fault("F04", "freeze bus sessions 60 s", lambda: freeze_bus_sessions(60), silent=BOTH, silent_for=BUS_DETECTION),
    Fault("F05", "graceful restart of mint1", lambda: stop_and_start(mint1), gap=30),
    Fault("F06", "kill mint0", lambda: kill(mint0), gap=30, strands=True),
    Fault("F07", "blackhole mint0 and PostgreSQL 60 s", lambda: blackhole(mint0, 5432, 60), silent=("mint0",), silent_for=BUS_DETECTION),
    Fault("F08", "freeze PostgreSQL 30 s", lambda: freeze_postgres(30), silent=BOTH, silent_for=BUS_DETECTION),
    Fault("F09", "freeze mint1 30 s", lambda: freeze_mints([mint1], 30), silent=("mint1",)),
    Fault("F10", "crash and restart PostgreSQL", lambda: stop_postgres("immediate"), gap=30),
    Fault("F11", "Redis outage 30 s", lambda: redis_outage(30)),
    Fault("F12", "freeze Redis 30 s", lambda: freeze_redis(30)),
    Fault("F13", "restart the payment processor", restart_processor, gap=30, strands=True),
    Fault("F14", "kill both mints", lambda: kill(mint0, mint1), gap=30, strands=True),
    Fault("F15", "lose mint0's node 60 s", lambda: lose_nodes([mint0], 60), gap=30, silent=("mint0",)),
    Fault("F16", "blackhole mint1 and PostgreSQL 75 s", lambda: blackhole(mint1, 5432, 75), silent=("mint1",), silent_for=BUS_DETECTION),
    Fault("F17", "rotate keyset via mint1", rotate_other),
    Fault("F18", "freeze bus sessions 45 s", lambda: freeze_bus_sessions(45), silent=BOTH, silent_for=BUS_DETECTION),
    Fault("F19", "freeze mint0 45 s", lambda: freeze_mints([mint0], 45), silent=("mint0",)),
    Fault("F20", "rolling restart", rolling_restart),
    Fault("F21", "one replica for 60 s", lambda: one_replica(60)),
    Fault("F22", "graceful PostgreSQL restart", lambda: stop_postgres("fast"), gap=30),
    Fault("F23", "blackhole mint0 and Redis 45 s", lambda: blackhole(mint0, 6379, 45)),
    Fault("F24", "end bus sessions again", end_bus_sessions, gap=10),
    Fault("F25", "end bus sessions a third time", end_bus_sessions),
    Fault("F26", "freeze both mints 30 s", lambda: freeze_mints([mint0, mint1], 30), gap=30, silent=BOTH),
    Fault("F27", "kill mint1 while mint0 rotates", kill_during_rotation, gap=30, strands=True),
    Fault("F28", "freeze PostgreSQL 45 s", lambda: freeze_postgres(45), silent=BOTH, silent_for=BUS_DETECTION),
    Fault("F29", "lose mint1's node 45 s", lambda: lose_nodes([mint1], 45), gap=30, silent=("mint1",)),
    Fault("F30", "crash PostgreSQL, 10 s down", lambda: stop_postgres("immediate", 10), gap=30),
    Fault("F31", "pause mint1's VM 30 s", lambda: pause_vm(mint1, 30), gap=30, silent=("mint1",)),
    Fault("F32", "freeze the payment processor 30 s", lambda: freeze_processor(30)),
    Fault("F33", "blackhole mint0 and the payment processor 45 s", lambda: blackhole(mint0, 50551, 45)),
    Fault("F34", "end every database session ten times", lambda: end_mint_sessions(10)),
    Fault("F35", "lock the proof table 20 s", lambda: lock_table("proof", 20)),
    Fault("F36", "slow, lossy link at mint0 60 s", lambda: degrade_link(mint0, 60)),
    Fault("F37", "kill mint0 while PostgreSQL is frozen 25 s", lambda: freeze_postgres(25, lambda: kill(mint0)), gap=30, silent=BOTH, silent_for=BUS_DETECTION, strands=True),
    Fault("F38", "freeze mint0 100 s, past the melt lease", lambda: outlive_lease(mint0, freeze, thaw, 100), gap=30, silent=("mint0",)),
    Fault("F39", "mint1's clock 10 min ahead for 60 s", lambda: skew_clock(mint1, 600, 60), gap=30),
    Fault("F40", "lose the infra node 30 s", lambda: lose_infra(30), gap=30, silent=BOTH, silent_for=BUS_DETECTION, strands=True),
    Fault("F41", "lose both mints' nodes 30 s", lambda: lose_nodes([mint0, mint1], 30), gap=30, silent=BOTH),
    Fault("F42", "pause mint0's VM 100 s, past the melt lease", lambda: outlive_lease(mint0, pause, resume, 100), gap=30, silent=("mint0",)),
]
unknown = set(FAULTS) - {fault.name for fault in SCHEDULE}
assert not unknown, f"unknown faults: {sorted(unknown)}"

# (fault, start, end) of every fault that ran.
injected: list[tuple[Fault, float, float]] = []
# Database transactions still open 30 s after a fault, by fault.
lingering = {}
# Seconds until every replica worked again, by fault.
recovery = {}


def explained(detail):
    """The fault that can have hidden a missed notification, if any."""
    h, m, s = (int(part) for part in detail[:8].split(":"))
    at = h * 3600 + m * 60 + s
    for fault, start, end in injected:
        if not any(f"http://{mint}:" in detail for mint in fault.silent):
            continue
        since_start = (at - int(start) % 86400) % 86400
        hides_for = end - start if fault.silent_for is None else fault.silent_for
        if since_start <= hides_for + MISS_GRACE:
            return fault.name
    return None


def stranded_by(started):
    """The fault that can have left a melt that started then pending, if any."""
    for fault, start, end in injected:
        if fault.strands and start - STRAND_LEAD <= started <= end + 5:
            return fault.name
    return None


def keyset_view(machine):
    """The sat keysets the mint serves, as the database check prints them."""
    listed = json.loads(machine.succeed("curl -sf -m 10 http://127.0.0.1:8085/v1/keysets"))
    return sorted(
        f"{keyset['id']}:{str(keyset['active']).lower()}"
        for keyset in listed["keysets"]
        if keyset["unit"] == "sat"
    )


with subtest("start a fresh mint on both replicas"):
    start_all()
    infra.wait_for_unit("postgresql.target")
    infra.wait_for_open_port(6379)
    infra.wait_for_open_port(50551)
    mint0.wait_until_succeeds("systemctl start mint-init", timeout=60)
    ready(mint0, mint1)
    client.wait_until_succeeds("curl -sf http://mint0:8085/v1/info http://mint1:8085/v1/info")

with subtest("inject faults under load"):
    client.succeed("systemctl start workload")
    load_started = time.time()
    time.sleep(35)
    for fault in SCHEDULE:
        if FAULTS and fault.name not in FAULTS:
            continue
        note(f"{fault.name} {fault.description}")
        started = time.time()
        fault.inject()
        healed = time.time()
        injected.append((fault, started, healed))
        note(f"{fault.name} healed")
        before = progress()
        ready(mint0, mint1)
        recovery[fault.name] = round(wait_for_work(before))
        time.sleep(max(0, fault.gap - (time.time() - healed)))
        stuck = int(sql(STUCK_TRANSACTIONS))
        if stuck:
            lingering[fault.name] = stuck
    time.sleep(QUIET_TAIL)
    # Still running: the workload has not ended on its own.
    client.fail("grep LIVE_SUMMARY /var/log/workload.log")
    client.succeed("touch /run/workload-stop")
    note("load stopped")

with subtest("recover every output"):
    # The unit stays loaded after the workload ends, whether it failed or not.
    client.wait_until_fails(
        "systemctl show -P SubState workload | grep -x running", timeout=5400
    )
    client.succeed(
        "grep BUS_SUMMARY /var/log/workload.log"
        " || { tail -50 /var/log/workload.log >&2; false; }"
    )
    workload_result = client.succeed("systemctl show -P Result workload").strip()

panics = {}
own_exits = {}
logs_complete = True
for machine in (mint0, mint1):
    machine.succeed("journalctl -u cdk-mintd -o short-iso --no-pager > /tmp/mintd.log")
    machine.copy_from_machine("/tmp/mintd.log", machine.name)
    panics[machine.name] = int(machine.succeed("grep -c 'panicked at' /tmp/mintd.log || true"))
    # The journal still holds its start, so nothing was rotated away.
    first = machine.succeed('date -d "$(head -c 25 /tmp/mintd.log)" +%s')
    logs_complete &= float(first) < load_started
    # Kills by the test end with status 9. A stop that had to be forced counts.
    own_exits[machine.name] = machine.succeed(
        "grep -E 'cdk-mintd.service: (Main process exited|State .stop-sigterm. timed out)'"
        " /tmp/mintd.log | grep -v 'status=9/KILL' || true"
    ).splitlines()
client.copy_from_machine("/var/log/workload.log")

summaries = client.succeed("grep -E '^(LIVE|BUS)_SUMMARY' /var/log/workload.log").splitlines()
live = json.loads(summaries[0].split(" ", 1)[1])
bus = json.loads(summaries[1].split(" ", 1)[1])
infra.copy_from_host(INVARIANTS, "/tmp/invariants.sql")
books = dict(
    line.split("|", 1)
    for line in infra.succeed(
        "sudo -u postgres psql -d livemint -tA -F'|' < /tmp/invariants.sql"
    ).splitlines()
)
outstanding = int(books["signed_total"]) - int(books["spent_total"])
# Each operation left unfinished: when it started, what it is, and the fault
# that explains it. Only a melt whose payment was dispatched can be explained.
unfinished = [
    [utc(int(at)), kind, stranded_by(int(at)) if kind == "melt:payment_attempted:PENDING" else None]
    for at, kind in (
        line.split("|")
        for line in sql(
            "SELECT s.created_at, s.operation_kind || ':' || s.state || ':' || COALESCE(q.state, 'none')"
            " FROM saga_state s LEFT JOIN melt_quote q ON q.id::text = s.quote_id ORDER BY 1"
        ).splitlines()
    )
]
locked = lasting(
    "SELECT id::text || ' ' || melt_lock FROM melt_quote"
    " WHERE melt_lock IS NOT NULL AND melt_lock <> ''"
)
waiting = lasting("SELECT pid::text || ' ' || locktype FROM pg_locks WHERE NOT granted")
stuck = int(sql(STUCK_TRANSACTIONS))
# Value enters with mint quotes and leaves with melts and the fees the payment
# backend reported for them. Swaps and failed operations must not change it.
conserved = (
    int(books["issued_total"])
    - int(books["completed_melt_total"])
    - int(books["completed_melt_fees"])
    - outstanding
)
keysets_seen = {machine.name: keyset_view(machine) for machine in (mint0, mint1)}
keysets_seen["database"] = sorted(books.pop("keysets").split(","))
gap = outstanding - live["accounted_unspent"] - live["accounted_pending"]
missed = {detail: explained(detail) for detail in bus["missed_details"]}
errors = collections.Counter(e.split(": ", 1)[-1][:110] for e in live.pop("errors"))

report = {
    "timeline": timeline,
    "workload": live,
    "bus": bus,
    "books": books,
    "gap": gap,
    "issued_minus_melted_minus_outstanding": conserved,
    "recovery_seconds": recovery,
    "unfinished_melts": unfinished,
    "missed_explained_by": missed,
    "keysets": keysets_seen,
    "mint_panics": panics,
    "mint_exits": own_exits,
    "open_transactions_after_fault": lingering,
    "open_transactions": stuck,
    "locked_melts": locked,
    "waiting_locks": waiting,
    "common_errors": errors.most_common(10),
}
text = json.dumps(report, indent=2)
print(f"REPORT {text}")
with open(os.path.join(os.environ.get("out", "."), "report.json"), "w") as file:
    file.write(text)

checks = {
    "the workload ended without an error": workload_result == "success",
    "the workload did something": min(live["mints"], live["sends"], live["melts"]) > 0,
    "the bus delivered live notifications": bus["live"] > 0,
    "every signed sat is accounted for": gap == 0,
    "issued minus melted, with fees, equals signed minus spent": conserved == 0,
    "no double spend was accepted": live["double_spend_violations"] == 0,
    "no quote was over-issued": books["mint_overissued"] == "0",
    "every quote's paid and issued amounts match its payments and issuances": (
        books["mint_paid_mismatch"] == "0" and books["mint_issued_mismatch"] == "0"
    ),
    "every paid melt is recorded with its payment": (
        books["completed_melts"] == books["paid_melts"]
        and books["completed_melt_total"] == books["paid_melt_total"]
    ),
    "the keyset totals match the signatures and spent proofs": (
        books["counted_issued"] == books["signed_total"]
        and books["counted_redeemed"] == books["spent_total"]
    ),
    "no melt stayed locked": not locked,
    "only melts cut off from their payment by a fault are unfinished": all(
        fault for _, _, fault in unfinished
    ),
    "nothing stayed pending without an unfinished melt": (
        books["orphan_pending_proofs"] == "0" and books["orphan_unsigned_outputs"] == "0"
    ),
    "every missed notification fell in a silent fault": all(missed.values()),
    "one keyset is active, and both mints serve the database's keysets": (
        keysets_seen["mint0"] == keysets_seen["mint1"] == keysets_seen["database"]
        and sum(keyset.endswith(":true") for keyset in keysets_seen["database"]) == 1
    ),
    "no mint panicked or exited on its own": (
        logs_complete and not any(panics.values()) and not any(own_exits.values())
    ),
    "no database transaction or lock wait was left": stuck == 0 and not waiting,
}
for name, passed in checks.items():
    print(f"CHECK {'ok' if passed else 'FAILED'}: {name}")
assert all(checks.values()), "see the failed checks above"
