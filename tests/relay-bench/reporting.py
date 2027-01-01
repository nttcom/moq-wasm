"""Prints the results of a session as Markdown."""

import statistics
from collections.abc import Callable
from dataclasses import dataclass

from measuring import CAPACITY_P99_US, failures


@dataclass(frozen=True)
class Metric:
    """One number of a run, reported as median and range over the runs."""

    name: str
    digits: int
    value: Callable[[dict], float | None]
    # The heading `changes` shows it under, None when it leaves it out.
    changes: str | None = None


def per_second(result, value):
    return value / result["generator"]["measured_secs"]


def latency(name, key):
    return lambda r: r["generator"][name][key] / 1000 if r["generator"][name] else None


def cpu_per_object(result):
    delivered = result["generator"]["objects"]["delivered"]
    return result["relay"]["cpu_seconds"] * 1e6 / delivered if delivered else None


def cpu_per_connection(result):
    connections = result["generator"]["connections"]
    return result["relay"]["cpu_seconds"] * 1000 / connections if connections else None


def memory_per_connection(result):
    generator = result["generator"]
    if generator["scenario"]["name"] != "idle" or not generator["subscriptions"]:
        return None
    return (result["relay"]["rss_kib"] - result["rss_kib_without_connections"]) / generator["subscriptions"]


CPU_CHANGES = "Relay CPU per delivered object (µs); `connect`: relay CPU per connection (ms)"

METRICS = [
    Metric("relay CPU (cores)", 3, lambda r: per_second(r, r["relay"]["cpu_seconds"])),
    Metric("relay CPU per delivered object (µs)", 2, cpu_per_object, CPU_CHANGES),
    Metric("relay CPU per connection (ms)", 3, cpu_per_connection, CPU_CHANGES),
    Metric("RSS (MiB)", 1, lambda r: r["relay"]["rss_kib"] / 1024, "RSS (MiB)"),
    Metric("RssAnon (MiB)", 1, lambda r: r["relay"]["rss_anon_kib"] / 1024),
    Metric("peak RSS (MiB)", 1, lambda r: r["relay"]["peak_rss_kib"] / 1024),
    Metric("RSS without connections (MiB)", 1, lambda r: r["rss_kib_without_connections"] / 1024),
    Metric("memory per connection (KiB)", 1, memory_per_connection, "Memory per connection (KiB)"),
    Metric("relay threads", 0, lambda r: r["relay"]["threads"]),
    Metric(
        "context switches (1/s)",
        0,
        lambda r: per_second(r, r["relay"]["voluntary_switches"] + r["relay"]["involuntary_switches"]),
    ),
    Metric("relay UDP receive drops", 0, lambda r: r["relay_udp_drops"], "Relay UDP receive drops"),
    Metric("latency p50 (ms)", 2, latency("latency_us", "p50"), "Latency p50 (ms)"),
    Metric("latency p99 (ms)", 2, latency("latency_us", "p99"), "Latency p99 (ms)"),
    Metric("latency p99.9 (ms)", 2, latency("latency_us", "p99.9"), "Latency p99.9 (ms)"),
    Metric("latency max (ms)", 2, latency("latency_us", "max")),
    Metric("connection setup p50 (ms)", 2, latency("setup_us", "p50")),
    Metric("connection setup p99 (ms)", 2, latency("setup_us", "p99")),
    Metric("connections per second", 0, lambda r: r["generator"]["connections_per_sec"], "Connections per second"),
    Metric("generator CPU (cores)", 2, lambda r: per_second(r, r["generator_cpu_seconds"])),
    Metric("generator publish lag p99 (ms)", 2, latency("publish_lag_us", "p99")),
    Metric("generator publish lag max (ms)", 2, latency("publish_lag_us", "max")),
    Metric("foreign CPU (% of machine)", 1, lambda r: r["foreign_cpu"] * 100),
    Metric("foreign CPU on relay CPUs (%)", 1, lambda r: r["foreign_cpu_on_relay_cpus"] * 100),
]

SIZES = {"binary (bytes)": "bytes", "stripped (bytes)": "stripped_bytes", "stripped, gzip -9 (bytes)": "gzip_bytes"}


def status(entry):
    """What a run, or a capacity search, is good for: `valid`, `noisy`, `failed` or `absent`."""
    if entry is None:
        return "absent"
    if "error" in entry or "stopped_at" in entry:
        return "failed"
    return "noisy" if entry.get("noisy") else "valid"


def scenarios_of(results, kind):
    """The scenarios of `runs` or `capacity`, those the session never got to included."""
    return list(dict.fromkeys(results["plan"]["scenarios" if kind == "runs" else kind]))


def classified(results, kind, scenario):
    """For each label, every run the session was to make as (run, status, entry)."""
    entries = [entry for entry in results[kind] if entry["scenario"] == scenario]
    runs = {}
    for label in results["implementations"]:
        # The last attempt of a run replaces the noisy ones before it.
        last = {entry["run"]: entry for entry in entries if entry["label"] == label}
        runs[label] = [(run, status(last.get(run)), last.get(run)) for run in range(results["plan"]["runs"])]
    return runs


def measured(runs):
    """The entries medians are taken from."""
    return [entry for _, state, entry in runs if state in ("valid", "noisy")]


def marked(cell, runs):
    return f"{cell} †" if cell != "-" and any(state == "noisy" for _, state, _ in runs) else cell


def reason(entry):
    if "stopped_at" in entry:
        return f"search stopped by {entry['stopped_by']} at {entry['stopped_at']}"
    return entry["error"]


def exceptions(classified_by_scenario):
    """Names every run that is not valid."""
    lines = []
    for title, state in (("† In the median but noisy", "noisy"), ("Failed", "failed"), ("Absent", "absent")):
        named = [
            f"- {scenario} {label} run {run}" + (f": {reason(entry)}" if state == "failed" else "")
            for scenario, runs_by_label in classified_by_scenario.items()
            for label, runs in runs_by_label.items()
            for run, found, entry in runs
            if found == state
        ]
        if named:
            lines += [f"\n**{title}:**\n", *named]
    return "\n".join(lines)


def middle(values, digits):
    values = [value for value in values if value is not None]
    if not values:
        return "-"
    show = lambda value: f"{value:,.{digits}f}"
    if len(values) == 1:
        return show(values[0])
    return f"{show(statistics.median(values))} ({show(min(values))}–{show(max(values))})"


def totals(runs):
    """Counts summed over the runs, so one bad run cannot hide behind a median."""
    rows = {}
    for _, _, result in runs:
        if result is None or "generator" not in result:
            continue
        generator = result["generator"]
        counts = {f"objects {key}": value for key, value in generator["objects"].items() if key != "sent"}
        counts["subscriptions"] = generator["subscriptions"]
        counts |= {f"{key} errors": value for key, value in generator["errors"].items()}
        for key, value in counts.items():
            rows[f"{key} (all runs)"] = rows.get(f"{key} (all runs)", 0) + value
    return rows


def table(labels, rows, corner="metric"):
    lines = [f"| {corner} | {' | '.join(labels)} |", f"|---|{'---:|' * len(labels)}"]
    for metric, cells in rows.items():
        lines.append(f"| {metric} | {' | '.join(cells.get(label, '-') for label in labels)} |")
    return "\n".join(lines)


def pinning(entries):
    if not entries:
        return ""
    return f"Relay pinned to CPUs {entries[0]['relay_cpus']}, generator to {len(entries[0]['generator_cpus'])} others. "


def report_results(results):
    host = results["host"]
    print(f"## {results['date']} on {host['cpu_model']}, {host['vcpus']} vCPU, Linux {host['kernel']}\n")
    print(f"rmem_max {host['rmem_max']}, wmem_max {host['wmem_max']}. Generator built with {results['rustc']}.\n")
    labels = list(results["implementations"])
    rows = {}
    for label, implementation in results["implementations"].items():
        built = implementation["build"]
        size = implementation["size"]
        facts = {
            "implementation": implementation["display_name"],
            "revision": f"{built['revision'][:12]}{' (dirty)' if built['dirty'] else ''}" if built else "unknown",
            "build command": f"`{' '.join(built['command'])}`" if built else "unknown",
            "built with": built["rustc"] if built else "unknown",
            **{metric: middle([size[key]], 0) for metric, key in SIZES.items()},
        }
        for metric, value in facts.items():
            rows.setdefault(metric, {})[label] = value
    print(table(labels, rows))

    for scenario in scenarios_of(results, "runs"):
        runs_by_label = classified(results, "runs", scenario)
        rows = {}
        for label, runs in runs_by_label.items():
            for metric in METRICS:
                cell = middle([metric.value(result) for result in measured(runs)], metric.digits)
                rows.setdefault(metric.name, {})[label] = marked(cell, runs)
            for name, value in totals(runs).items():
                rows.setdefault(name, {})[label] = f"{value:,}"
            rows.setdefault("runs (valid / noisy / failed / absent)", {})[label] = " / ".join(
                str(sum(state == wanted for _, state, _ in runs)) for wanted in ("valid", "noisy", "failed", "absent")
            )
        rows = {name: cells for name, cells in rows.items() if set(cells.values()) != {"-"}}
        entries = [entry for entry in results["runs"] if entry["scenario"] == scenario]
        print(f"\n### {scenario}\n")
        print(f"{pinning(entries)}Median (min–max) over runs.\n")
        print(table(labels, rows))
        if unusual := exceptions({scenario: runs_by_label}):
            print(unusual)
        lost = [
            f"- {label} run {run}: {', '.join(failures(result))}"
            for label, runs in runs_by_label.items()
            for run, state, result in runs
            if state in ("valid", "noisy") and failures(result)
        ]
        if lost:
            print("\n**Not everything was delivered:**\n")
            print("\n".join(lost))

    for scenario in scenarios_of(results, "capacity"):
        runs_by_label = classified(results, "capacity", scenario)
        rows = {}
        for label, runs in runs_by_label.items():
            for name, key, digits in (
                ("subscribers", "subscribers", 0),
                ("delivered objects per second", "objects_per_second", 0),
                ("delivered Mbit/s", "mbit_per_second", 1),
            ):
                rows.setdefault(name, {})[label] = marked(middle([found.get(key) for found in measured(runs)], digits), runs)
        entries = [entry for entry in results["capacity"] if entry["scenario"] == scenario]
        print(f"\n### capacity: {scenario}\n")
        print(
            f"{pinning(entries)}Largest subscriber count delivering everything with p99 latency "
            f"under {CAPACITY_P99_US // 1000} ms.\n"
        )
        print(table(labels, rows))
        if unusual := exceptions({scenario: runs_by_label}):
            print(unusual)


def change_cells(samples, digits):
    """Each label's median, with its change from the label before it. `samples` maps labels,
    in order, to the values of their runs."""
    cells, before = {}, []
    for label, values in samples.items():
        values = [value for value in values if value is not None]
        current = statistics.median(values) if values else None
        cell = middle([current], digits)
        if values and before:
            previous = statistics.median(before)
            if previous:
                cell += f" {(current - previous) / previous:+.1%}"
            # Two single measurements have no range to call a change noise by.
            if len(values) + len(before) > 2 and min(values) <= max(before) and min(before) <= max(values):
                cell += " (~)"
        cells[label] = cell
        before = values
    return cells


def changes(results):
    labels = list(results["implementations"])
    print(f"## Changes, session of {results['date']}\n")
    print(
        "Medians, each with its change from the column to its left; "
        "`(~)` is within noise: the min–max ranges of the two overlap.\n"
    )
    sizes = {
        name: change_cells({label: [results["implementations"][label]["size"][key]] for label in labels}, 0)
        for name, key in SIZES.items()
    }
    print(table(labels, sizes))

    runs_by_scenario = {scenario: classified(results, "runs", scenario) for scenario in scenarios_of(results, "runs")}
    for title in dict.fromkeys(metric.changes for metric in METRICS if metric.changes):
        rows = {}
        for scenario, runs_by_label in runs_by_scenario.items():
            for metric in (metric for metric in METRICS if metric.changes == title):
                samples = {
                    label: [metric.value(result) for result in measured(runs)]
                    for label, runs in runs_by_label.items()
                }
                if any(value is not None for values in samples.values() for value in values):
                    cells = change_cells(samples, metric.digits)
                    rows[scenario] = {label: marked(cell, runs_by_label[label]) for label, cell in cells.items()}
        if rows:
            print(f"\n### {title}\n")
            print(table(labels, rows, "scenario"))

    if unusual := exceptions(runs_by_scenario):
        print(unusual)
    every_run = [
        (scenario, label, run, state, result)
        for scenario, runs_by_label in runs_by_scenario.items()
        for label, runs in runs_by_label.items()
        for run, state, result in runs
    ]
    lost = [
        f"{scenario} {label} run {run} ({', '.join(failures(result))})"
        for scenario, label, run, state, result in every_run
        if state in ("valid", "noisy") and failures(result)
    ]
    if lost:
        print(f"\nNot every object was delivered: {'; '.join(lost)}.")
    elif all(state == "valid" for *_, state, _ in every_run) and any(
        result["generator"]["objects"]["sent"] for *_, result in every_run
    ):
        print("\nEvery object was delivered in every run of every label.")
