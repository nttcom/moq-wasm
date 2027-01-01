"""Runs a relay under the load generator and samples what it costs, from /proc."""

import contextlib
import json
import os
import platform
import resource
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
from dataclasses import dataclass
from pathlib import Path

from building import log, recorded_path

TICKS = os.sysconf("SC_CLK_TCK")
# Above this share of the machine, or of the relay's CPUs, a run is noisy.
FOREIGN_LIMIT = 0.05
NOISY_REPEATS = 3
GENERATOR_TIMEOUT = 600
# A capacity probe passes below these, with everything delivered.
CAPACITY_P99_US = 50_000
CAPACITY_LAG_US = 5_000
CAPACITY_GENERATOR_BUSY = 0.85
CAPACITY_PRECISION = 0.05
CAPACITY_START = {"video-fanout": 50, "audio-fanout": 250}


def cpu_list(text):
    return sorted({int(cpu) for cpu in text.split(",")})


def physical_cores(count):
    """The first `count` physical cores, each with its SMT siblings."""
    cpus = set()
    cores = 0
    for cpu in sorted(os.sched_getaffinity(0)):
        if cpu in cpus:
            continue
        siblings = Path(f"/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list").read_text().strip()
        for part in siblings.split(","):
            first, _, last = part.partition("-")
            cpus.update(range(int(first), int(last or first) + 1))
        cores += 1
        if cores == count:
            return sorted(cpus)
    sys.exit(f"this machine has fewer than {count} physical cores")


def cpu_times():
    """Jiffies of each CPU, as /proc/stat names them."""
    times = {}
    for line in Path("/proc/stat").read_text().splitlines():
        name, *values = line.split()
        if name.startswith("cpu") and name != "cpu":
            user, nice, system, _idle, _iowait, irq, softirq, steal = map(int, values[:8])
            times[int(name[3:])] = {"busy": user + nice + system, "interrupt": irq + softirq, "steal": steal}
    return times


def stat_fields(pid):
    """/proc/<pid>/stat from the state on."""
    # The command name may contain spaces and parentheses, so split after it.
    return Path(f"/proc/{pid}/stat").read_text().rpartition(")")[2].split()


def status_fields(path):
    return {
        key.strip(): value.strip()
        for key, colon, value in (line.partition(":") for line in Path(path).read_text().splitlines())
        if colon
    }


def session_processes(session):
    """`stat_fields` of every process of the session, by pid: a relay may be a script or several processes."""
    processes = {}
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        try:
            fields = stat_fields(entry.name)
        except (FileNotFoundError, ProcessLookupError):
            continue
        if int(fields[3]) == session:
            processes[int(entry.name)] = fields
    return processes


def open_sockets(pid):
    """Inodes of the sockets `pid` holds."""
    inodes = set()
    # A process may have exited, and one with more privileges than ours does not let us look.
    with contextlib.suppress(FileNotFoundError, ProcessLookupError, PermissionError):
        for descriptor in Path(f"/proc/{pid}/fd").iterdir():
            with contextlib.suppress(FileNotFoundError):
                target = os.readlink(descriptor)
                if target.startswith("socket:["):
                    inodes.add(target[len("socket:[") : -1])
    return inodes


def udp_drops(port, inodes=frozenset()):
    """Datagrams the kernel dropped because a receive buffer was full, by the inode of each UDP
    socket that is on `port` or is one of `inodes`."""
    local = f":{port:04X}"
    return {
        fields[9]: int(fields[-1])
        for table in ("/proc/net/udp", "/proc/net/udp6")
        for line in Path(table).read_text().splitlines()[1:]
        if (fields := line.split())[1].endswith(local) or fields[9] in inodes
    }


def session_sample(session):
    """What the processes of the session use, summed."""
    total = {key: 0 for key in ("ticks", "rss_kib", "rss_anon_kib", "peak_rss_kib", "threads")}
    total |= {"voluntary_switches": {}, "involuntary_switches": {}, "sockets": set()}
    for pid, fields in session_processes(session).items():
        # User and system time, and that of the children the process has waited for.
        total["ticks"] += sum(map(int, fields[11:15]))
        with contextlib.suppress(FileNotFoundError, ProcessLookupError):
            status = status_fields(f"/proc/{pid}/status")
            # A zombie has no memory.
            if "VmRSS" not in status:
                continue
            for key, name in (("rss_kib", "VmRSS"), ("rss_anon_kib", "RssAnon"), ("peak_rss_kib", "VmHWM")):
                total[key] += int(status[name].split()[0])
            total["threads"] += int(status["Threads"])
            total["sockets"] |= open_sockets(pid)
            for task in Path(f"/proc/{pid}/task").iterdir():
                with contextlib.suppress(FileNotFoundError, ProcessLookupError):
                    thread = status_fields(task / "status")
                    total["voluntary_switches"][task.name] = int(thread["voluntary_ctxt_switches"])
                    total["involuntary_switches"][task.name] = int(thread["nonvoluntary_ctxt_switches"])
    return total


def kill_session(leader):
    deadline = time.monotonic() + 10
    while alive := [pid for pid, fields in session_processes(leader.pid).items() if fields[0] != "Z"]:
        if time.monotonic() > deadline:
            log(f"processes {alive} of the relay do not die")
            break
        for pid in alive:
            with contextlib.suppress(ProcessLookupError):
                os.kill(pid, signal.SIGKILL)
        time.sleep(0.01)
    leader.wait()


def sample(relay, generator, port):
    taken = {"at": time.monotonic(), "cpus": cpu_times(), "self": sum(os.times()[:2])}
    relay_sample = session_sample(relay.pid)
    return taken | {
        "udp_drops": udp_drops(port, relay_sample.pop("sockets")),
        "relay": relay_sample,
        "generator_ticks": sum(map(int, stat_fields(generator.pid)[11:13])),
    }


def gained(start, end):
    """The growth of the counters in `end`: one that ended during the window takes no count back."""
    return sum(value - start.get(key, 0) for key, value in end.items())


def window_costs(start, end, relay_cpus):
    seconds = end["at"] - start["at"]
    delta = lambda key, cpus: sum(end["cpus"][c][key] - start["cpus"][c][key] for c in cpus) / TICKS
    relay = (end["relay"]["ticks"] - start["relay"]["ticks"]) / TICKS
    generator = (end["generator_ticks"] - start["generator_ticks"]) / TICKS
    own = relay + generator + end["self"] - start["self"]
    foreign = max(0.0, delta("busy", start["cpus"]) - own) / (seconds * len(start["cpus"]))
    on_relay_cpus = max(0.0, delta("busy", relay_cpus) - relay) / (seconds * len(relay_cpus))
    return {
        "foreign_cpu": round(foreign, 4),
        "foreign_cpu_on_relay_cpus": round(on_relay_cpus, 4),
        "noisy": max(foreign, on_relay_cpus) > FOREIGN_LIMIT,
        "relay_udp_drops": gained(start["udp_drops"], end["udp_drops"]),
        # Not part of any process's CPU time on a kernel that accounts interrupts apart.
        "interrupt_cpu_seconds": round(delta("interrupt", start["cpus"]), 2),
        "steal_cpu_seconds": round(delta("steal", start["cpus"]), 2),
        "generator_cpu_seconds": round(generator, 2),
        "relay": {
            "cpu_seconds": round(relay, 2),
            "rss_kib_at_start": start["relay"]["rss_kib"],
            **{key: end["relay"][key] for key in ("rss_kib", "rss_anon_kib", "peak_rss_kib", "threads")},
            **{key: gained(start["relay"][key], end["relay"][key]) for key in ("voluntary_switches", "involuntary_switches")},
        },
    }


def busy_share(cpus, seconds=2.0):
    before, started = cpu_times(), time.monotonic()
    time.sleep(seconds)
    after, elapsed = cpu_times(), time.monotonic() - started
    return sum(after[c]["busy"] - before[c]["busy"] for c in cpus) / TICKS / (elapsed * len(cpus))


def wait_until_quiet(relay_cpus, limit):
    """Returns the seconds waited. Gives up after `limit`: the run then says how noisy it was."""
    started = time.monotonic()
    while time.monotonic() - started < limit:
        if busy_share(os.sched_getaffinity(0)) < FOREIGN_LIMIT and busy_share(relay_cpus, 1.0) < FOREIGN_LIMIT:
            break
    return round(time.monotonic() - started, 1)


def check_port_free(port):
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as probe:
        try:
            probe.bind(("0.0.0.0", port))
        except OSError:
            sys.exit(f"UDP port {port} is taken: pass --port")


@dataclass
class Host:
    relay_cpus: list
    generator_cpus: list
    quiet_limit: float
    port: int | None
    logs: Path
    generator: Path


def run_once(implementation, scenario, extra, host, tag):
    """One fresh relay under one generator run."""
    port = host.port or implementation.spec["port"]
    result = {"waited_for_quiet_seconds": wait_until_quiet(host.relay_cpus, host.quiet_limit)}
    check_port_free(port)
    pin = lambda cpus: ["taskset", "-c", ",".join(map(str, cpus))]
    with tempfile.TemporaryDirectory() as tmp, open(host.logs / f"{tag}.relay.log", "w") as relay_log:
        command, environment = implementation.command(port, tmp)
        environment = {key: os.environ[key] for key in ("PATH", "HOME")} | environment
        url = f"moqt://127.0.0.1:{port}"
        relay = subprocess.Popen(
            pin(host.relay_cpus) + command,
            cwd=tmp,
            env=environment,
            stdout=relay_log,
            stderr=subprocess.STDOUT,
            # Its session holds every process it starts.
            start_new_session=True,
        )
        try:
            deadline = time.monotonic() + 30
            while not udp_drops(port):
                if relay.poll() is not None or time.monotonic() > deadline:
                    return result | {"error": f"the relay did not listen on {port}, see {recorded_path(relay_log.name)}"}
                time.sleep(0.01)
            result["rss_kib_without_connections"] = session_sample(relay.pid)["rss_kib"]
            if subprocess.run(pin(host.generator_cpus) + [host.generator, "--url", url, "--probe"]).returncode:
                return result | {"error": f"the relay accepted no connection, see {recorded_path(relay_log.name)}"}
            arguments = [host.generator, "--url", url, "--scenario", scenario, *extra]
            result |= measure(relay, pin(host.generator_cpus) + arguments, port, host, tag)
            if relay.poll() is not None:
                result["error"] = f"the relay exited with {relay.returncode}, see {recorded_path(relay_log.name)}"
        finally:
            kill_session(relay)
    return result


def measure(relay, command, port, host, tag):
    samples = {}
    with tempfile.TemporaryFile("w+") as report, open(host.logs / f"{tag}.generator.log", "w") as generator_log:
        generator = subprocess.Popen(command, stdout=report, stderr=subprocess.PIPE, text=True)
        # A generator that hangs would otherwise be waited on for ever.
        watchdog = threading.Timer(GENERATOR_TIMEOUT, generator.kill)
        watchdog.start()
        try:
            for line in generator.stderr:
                generator_log.write(line)
                if line.strip() in ("MEASURE_START", "MEASURE_END") and relay.poll() is None:
                    samples[line.strip()] = sample(relay, generator, port)
            generator.wait()
        finally:
            watchdog.cancel()
            generator.kill()
        report.seek(0)
        text = report.read()
    if generator.returncode or len(samples) != 2:
        return {"error": f"the generator failed with {generator.returncode}, see {recorded_path(generator_log.name)}"}
    return {"generator": json.loads(text)} | window_costs(samples["MEASURE_START"], samples["MEASURE_END"], host.relay_cpus)


def run_until_quiet(implementation, scenario, extra, host, tag, record):
    """Repeats a noisy run; every attempt is recorded, and the last one counts."""
    for attempt in range(1 + NOISY_REPEATS):
        log(f"{scenario} {implementation.label} {tag} attempt {attempt}")
        result = record | {"attempt": attempt} | run_once(implementation, scenario, extra, host, f"{tag}-a{attempt}")
        yield result
        if not result.get("noisy"):
            return


def failures(result):
    """Why this run did not deliver everything, empty when it did."""
    if "error" in result:
        return [result["error"]]
    generator = result["generator"]
    wrong = {key: generator["objects"][key] for key in ("missing", "duplicated", "corrupt")}
    wrong |= {f"{key} errors": value for key, value in generator["errors"].items()}
    return [f"{value} {key}" for key, value in wrong.items() if value]


def capacity_verdict(result, generator_cpus):
    """`pass`, `relay` when the relay is past its capacity, `generator` when the load generator was,
    or `error` when the run says nothing about either."""
    if "generator" not in result:
        return "error"
    generator = result["generator"]
    lag = generator["publish_lag_us"]
    busy = result["generator_cpu_seconds"] / (generator["measured_secs"] * len(generator_cpus))
    if lag is None or lag["p99"] >= CAPACITY_LAG_US or busy >= CAPACITY_GENERATOR_BUSY:
        return "generator"
    latency = generator["latency_us"]
    delivered = latency is not None and latency["p99"] < CAPACITY_P99_US
    return "pass" if delivered and not failures(result) else "relay"


def search_capacity(start, probe):
    """Doubles the subscribers until a probe fails, then bisects. `probe` returns the verdict on a
    count. Returns the largest count that passed, 0 for none, and the count and verdict that
    stopped the search, None when it finished."""
    passed, failed, count = 0, None, start
    while count and (failed is None or failed - passed > max(1, passed * CAPACITY_PRECISION)):
        verdict = probe(count)
        if verdict in ("generator", "error"):
            return passed, (count, verdict)
        if verdict == "pass":
            passed = count
        else:
            failed = count
        count = count * 2 if failed is None else (passed + failed) // 2
    return passed, None


def capacity(implementation, scenario, extra, host, round_number, record):
    """Every probe of one capacity search, and what it found."""
    probes, last = [], {}

    def probe(count):
        tag = f"capacity-{scenario}-{implementation.label}-r{round_number}-n{count}"
        for result in run_until_quiet(implementation, scenario, [*extra, "--subscribers", str(count)], host, tag, record):
            probes.append(result | {"subscribers": count})
        verdict = capacity_verdict(probes[-1], host.generator_cpus)
        probes[-1]["verdict"] = verdict
        last[count] = probes[-1]
        log(f"{count} subscribers: {verdict} {failures(probes[-1])}")
        return verdict

    passed, stopped = search_capacity(CAPACITY_START[scenario], probe)
    if stopped:
        return probes, {"stopped_at": stopped[0], "stopped_by": stopped[1], "passed": passed}
    found = {"subscribers": passed, "noisy": any(result.get("noisy") for result in last.values())}
    if passed:
        generator = last[passed]["generator"]
        found["objects_per_second"] = round(generator["objects"]["delivered"] / generator["measured_secs"])
        found["mbit_per_second"] = round(generator["bytes_delivered"] * 8 / generator["measured_secs"] / 1e6, 1)
    return probes, found


def cpu_model():
    fields = status_fields("/proc/cpuinfo")
    if "model name" in fields:
        return fields["model name"]
    # An ARM kernel names the CPU only by these numbers.
    return f"{platform.machine()}, CPU implementer {fields.get('CPU implementer', '?')} part {fields.get('CPU part', '?')}"


def host_facts():
    return {
        "cpu_model": cpu_model(),
        "vcpus": os.cpu_count(),
        "kernel": platform.release(),
        "rmem_max": int(Path("/proc/sys/net/core/rmem_max").read_text()),
        "wmem_max": int(Path("/proc/sys/net/core/wmem_max").read_text()),
        "nofile": resource.getrlimit(resource.RLIMIT_NOFILE)[0],
    }
