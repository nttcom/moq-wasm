#!/usr/bin/env python3
"""Build MoQT relays, load them with `relay-bench`, and compare what they cost. Linux only.

    bench.py build moq-wasm moq-dev
    bench.py run --impl moq-wasm --impl moq-dev --scenario video-fanout --runs 5 --out results.json
    bench.py run --impl before=moq-wasm@/path/to/relay --impl after=moq-wasm --capacity video-fanout --out c.json
    bench.py report results.json c.json
    bench.py changes results.json

`--impl` is `name` or `label=name` (implementations/<name>.toml), or `label=name@path/to/relay`,
which runs that binary with the settings of `name`.
"""

import argparse
import json
import os
import resource
import shutil
import signal
import sys
import tempfile
from dataclasses import replace
from pathlib import Path

from building import (
    REPOSITORY,
    build,
    describe,
    git_state,
    load,
    log,
    now,
    output,
    run_command,
    session_copy,
)
from measuring import (
    CAPACITY_START,
    Host,
    capacity,
    cpu_list,
    failures,
    host_facts,
    physical_cores,
    run_until_quiet,
)
from reporting import changes, report_results

GENERATOR = REPOSITORY / "target/release/relay-bench"
GENERATOR_BUILD = ["cargo", "build", "--release", "--locked", "-p", "relay-bench"]
SCENARIOS = ["video-fanout", "audio-fanout", "meeting", "idle", "connect"]
# Physical cores of the relay.
SCENARIO_CORES = 2
CAPACITY_CORES = 1


def pinned(arguments, cores):
    """The CPUs of one kind of measurement, as its results record them."""
    relay_cpus = cpu_list(arguments.relay_cpus) if arguments.relay_cpus else physical_cores(cores)
    generator_cpus = (
        cpu_list(arguments.generator_cpus)
        if arguments.generator_cpus
        else sorted(os.sched_getaffinity(0) - set(relay_cpus))
    )
    return {"relay_cpus": relay_cpus, "generator_cpus": generator_cpus}


def command_run(arguments):
    implementations = [load(argument) for argument in arguments.impl]
    if len({implementation.label for implementation in implementations}) != len(implementations):
        sys.exit("two --impl share a label")
    scenarios = arguments.scenario or []
    capacities = arguments.capacity or []
    if not scenarios and not capacities:
        sys.exit("pass --scenario or --capacity")
    scenario_cpus = pinned(arguments, SCENARIO_CORES) if scenarios else None
    capacity_cpus = pinned(arguments, CAPACITY_CORES) if capacities else None
    _, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    resource.setrlimit(resource.RLIMIT_NOFILE, (hard, hard))
    run_command(GENERATOR_BUILD, REPOSITORY)

    out = Path(arguments.out)
    logs = out.with_name(out.name + ".logs")
    logs.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="relay-bench-") as directory:
        session = Path(directory)
        generator = Path(shutil.copy(GENERATOR, session))
        copies = [session_copy(implementation, session / str(index)) for index, implementation in enumerate(implementations)]
        host = Host([], [], arguments.quiet_limit, arguments.port, logs, generator)
        results = {
            "date": now(),
            "host": host_facts(),
            "rustc": output(["rustc", "--version"], REPOSITORY),
            "generator": git_state(REPOSITORY) | {"command": GENERATOR_BUILD},
            "generator_arguments": arguments.generator_argument,
            # What was to be measured, so that what is missing can be named.
            "plan": {"scenarios": scenarios, "capacity": capacities, "runs": arguments.runs},
            "implementations": {
                implementation.label: describe(implementation, copy.binary, arguments.port or implementation.spec["port"])
                for implementation, copy in zip(implementations, copies)
            },
            "runs": [],
            "capacity": [],
        }
        save = lambda: out.write_text(json.dumps(results, indent=1))
        save()
        extra = [part for argument in arguments.generator_argument for part in argument.split("=", 1)]
        # A, B, A, B: what drifts over the session hits both.
        for scenario in scenarios:
            for round_number in range(arguments.runs):
                for implementation in copies:
                    tag = f"{scenario}-{implementation.label}-r{round_number}"
                    record = {"scenario": scenario, "label": implementation.label, "run": round_number} | scenario_cpus
                    for result in run_until_quiet(
                        implementation, scenario, extra, replace(host, **scenario_cpus), tag, record
                    ):
                        results["runs"].append(result)
                        save()
                    log(f"  {failures(results['runs'][-1]) or 'all delivered'}")
        for scenario in capacities:
            for round_number in range(arguments.runs):
                for implementation in copies:
                    record = {"scenario": scenario, "label": implementation.label, "run": round_number} | capacity_cpus
                    probes, found = capacity(
                        implementation, scenario, extra, replace(host, **capacity_cpus), round_number, record
                    )
                    results["capacity"].append(record | found | {"probes": probes})
                    save()


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    building = commands.add_parser("build")
    building.add_argument("impl", nargs="+")
    running = commands.add_parser("run")
    running.add_argument("--impl", action="append", required=True)
    running.add_argument("--scenario", action="append", choices=SCENARIOS)
    running.add_argument("--capacity", action="append", choices=list(CAPACITY_START))
    running.add_argument("--runs", type=int, default=5)
    running.add_argument("--out", required=True)
    running.add_argument("--relay-cpus", help="default: the first 2 physical cores, 1 for --capacity")
    running.add_argument("--generator-cpus", help="default: all other CPUs")
    running.add_argument("--port", type=int)
    running.add_argument("--quiet-limit", type=float, default=600, help="seconds to wait for a quiet machine")
    running.add_argument("--generator-argument", action="append", default=[], help="as --subscribers=100")
    printers = {"report": report_results, "changes": changes}
    for name in printers:
        commands.add_parser(name).add_argument("results", nargs="+")
    arguments = parser.parse_args()

    if arguments.command in printers:
        for path in arguments.results:
            printers[arguments.command](json.loads(Path(path).read_text()))
        return
    if sys.platform != "linux":
        sys.exit("bench.py reads /proc: run it on Linux")
    # The relay has a session of its own, so only an exit through `finally` takes it along.
    for number in (signal.SIGTERM, signal.SIGHUP):
        if signal.getsignal(number) != signal.SIG_IGN:
            signal.signal(number, lambda received, _: sys.exit(128 + received))
    if arguments.command == "build":
        for argument in arguments.impl:
            if "@" in argument:
                sys.exit(f"{argument}: build takes no path")
            build(load(argument))
    else:
        command_run(arguments)


if __name__ == "__main__":
    main()
