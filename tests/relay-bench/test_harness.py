"""Run with: python3 -m unittest discover tests/relay-bench"""

import contextlib
import io
import unittest

from building import parse_impl
from measuring import TICKS, capacity_verdict, search_capacity, window_costs
from reporting import change_cells, changes, classified

NAMES = {"moq-wasm", "moq-dev"}


def measured_run(**overrides):
    """A run that delivered everything, as results record it."""
    generator = {
        "scenario": {"name": "video-fanout"},
        "measured_secs": 10.0,
        "objects": {"sent": 300, "expected": 600, "delivered": 600, "missing": 0, "duplicated": 0, "corrupt": 0},
        "errors": {"connect": 0, "subscribe": 0},
        "subscriptions": 2,
        "latency_us": {"p50": 900, "p99": 2000, "p99.9": 3000, "max": 4000},
        "setup_us": None,
        "publish_lag_us": {"p99": 100, "max": 200},
        "connections": None,
        "connections_per_sec": None,
    }
    relay = {
        "cpu_seconds": 1.0,
        "rss_kib": 2048,
        "rss_anon_kib": 1024,
        "peak_rss_kib": 4096,
        "threads": 3,
        "voluntary_switches": 10,
        "involuntary_switches": 0,
    }
    return {
        "scenario": "video-fanout",
        "label": "a",
        "run": 0,
        "generator": generator,
        "relay": relay,
        "noisy": False,
        "generator_cpu_seconds": 1.0,
        "rss_kib_without_connections": 1024,
        "relay_udp_drops": 0,
        "foreign_cpu": 0.0,
        "foreign_cpu_on_relay_cpus": 0.0,
    } | overrides


def session(runs, labels=("a",), planned=1):
    size = {"bytes": 2, "stripped_bytes": 1, "gzip_bytes": 1}
    return {
        "date": "date",
        "plan": {"scenarios": ["video-fanout"], "capacity": [], "runs": planned},
        "implementations": {label: {"size": size} for label in labels},
        "runs": runs,
        "capacity": [],
    }


def printed(results):
    with contextlib.redirect_stdout(io.StringIO()) as text:
        changes(results)
    return text.getvalue()


class ImplArgument(unittest.TestCase):
    def test_a_name_a_label_and_a_path(self):
        # Arrange
        arguments = ["moq-dev", "after=moq-wasm", "before=moq-wasm@/a@b/relay=1"]

        # Act
        parsed = [parse_impl(argument, NAMES) for argument in arguments]

        # Assert: the first `=` ends the label and the first `@` ends the name
        self.assertEqual(
            parsed,
            [("moq-dev", "moq-dev", None), ("after", "moq-wasm", None), ("before", "moq-wasm", "/a@b/relay=1")],
        )

    def test_what_does_not_name_an_implementation_is_refused(self):
        for argument in ["/path/relay", "before=/path/relay", "moq-wasm@/path/relay", "a=moq-wasm@", "a/b=moq-wasm"]:
            # Act / Assert
            with self.subTest(argument), self.assertRaises(ValueError):
                parse_impl(argument, NAMES)


class Capacity(unittest.TestCase):
    def verdict_of(self, generator_cpu_seconds=1.0, **generator):
        result = measured_run(generator_cpu_seconds=generator_cpu_seconds)
        result["generator"] |= generator
        return capacity_verdict(result, [0, 1])

    def test_the_verdict_names_what_ran_out(self):
        # Arrange
        lost = {"sent": 300, "expected": 600, "delivered": 599, "missing": 1, "duplicated": 0, "corrupt": 0}

        # Act
        verdicts = [
            self.verdict_of(),
            self.verdict_of(latency_us={"p99": 50_000}),
            self.verdict_of(objects=lost),
            self.verdict_of(publish_lag_us={"p99": 5_000}),
            self.verdict_of(generator_cpu_seconds=17.0),
            capacity_verdict({"error": "the relay did not listen"}, [0, 1]),
        ]

        # Assert
        self.assertEqual(verdicts, ["pass", "relay", "relay", "generator", "generator", "error"])

    def search(self, most, start=50):
        counts = []

        def probe(count):
            counts.append(count)
            return "pass" if count <= most else "relay"

        return search_capacity(start, probe), counts

    def test_the_search_doubles_then_bisects_to_within_five_percent(self):
        # Act
        (passed, stopped), counts = self.search(most=130)

        # Assert
        self.assertEqual(counts, [50, 100, 200, 150, 125, 137, 131])
        self.assertEqual((passed, stopped), (125, None))

    def test_a_relay_that_passes_no_count_has_capacity_zero(self):
        # Act
        (passed, stopped), counts = self.search(most=0, start=4)

        # Assert
        self.assertEqual((passed, stopped, counts), (0, None, [4, 2, 1]))

    def test_a_probe_that_says_nothing_about_the_relay_stops_the_search(self):
        # Arrange
        verdicts = iter(["pass", "generator"])

        # Act
        found = search_capacity(50, lambda _: next(verdicts))

        # Assert
        self.assertEqual(found, (50, (100, "generator")))


class Changes(unittest.TestCase):
    def test_a_change_within_the_ranges_is_marked_as_noise(self):
        # Arrange
        samples = {"a": [10, 12], "b": [11, 13], "c": [20, 22]}

        # Act
        cells = change_cells(samples, 0)

        # Assert
        self.assertEqual(cells, {"a": "11", "b": "12 +9.1% (~)", "c": "21 +75.0%"})

    def test_a_label_without_values_is_not_compared_against(self):
        # Act
        cells = change_cells({"a": [10], "b": [None], "c": [20]}, 0)

        # Assert
        self.assertEqual(cells, {"a": "10", "b": "-", "c": "20"})


class Classification(unittest.TestCase):
    def test_the_last_attempt_of_each_planned_run_counts(self):
        # Arrange
        results = session(
            [
                measured_run(run=0, noisy=True),
                measured_run(run=0),
                measured_run(run=1, noisy=True),
                measured_run(run=2, noisy=True, error="the relay exited"),
            ],
            labels=("a", "b"),
            planned=4,
        )

        # Act
        runs = classified(results, "runs", "video-fanout")

        # Assert
        self.assertEqual([state for _, state, _ in runs["a"]], ["valid", "noisy", "failed", "absent"])
        self.assertEqual([state for _, state, _ in runs["b"]], ["absent"] * 4)

    def test_everything_delivered_is_said_only_of_complete_valid_runs_that_sent_objects(self):
        # Arrange
        nothing_sent = measured_run()
        nothing_sent["generator"]["objects"] = dict.fromkeys(nothing_sent["generator"]["objects"], 0)
        sessions = {
            "valid": session([measured_run()]),
            "noisy": session([measured_run(noisy=True)]),
            "failed": session([measured_run(error="the relay exited")]),
            "absent": session([measured_run()], planned=2),
            "nothing sent": session([nothing_sent]),
        }

        # Act
        said = [name for name, results in sessions.items() if "Every object was delivered" in printed(results)]

        # Assert
        self.assertEqual(said, ["valid"])


class WindowCosts(unittest.TestCase):
    def sample(self, at, busy, relay_ticks, switches, drops):
        relay = {key: 1 for key in ("rss_kib", "rss_anon_kib", "peak_rss_kib", "threads")}
        relay |= {"ticks": relay_ticks, "voluntary_switches": switches, "involuntary_switches": {}}
        return {
            "at": at,
            "cpus": {cpu: {"busy": ticks, "interrupt": 0, "steal": 0} for cpu, ticks in enumerate(busy)},
            "self": 0.0,
            "generator_ticks": 0,
            "udp_drops": drops,
            "relay": relay,
        }

    def test_other_processes_on_the_relay_cpus_make_a_window_noisy(self):
        # Arrange: 1 s of other work, 5% of the machine, on another CPU or on the relay's
        start = self.sample(0.0, [0, 0], 0, {}, {})
        elsewhere = self.sample(10.0, [2 * TICKS, TICKS], 2 * TICKS, {}, {})
        on_the_relay_cpu = self.sample(10.0, [3 * TICKS, 0], 2 * TICKS, {}, {})

        # Act
        costs = [window_costs(start, end, [0]) for end in (elsewhere, on_the_relay_cpu)]

        # Assert
        self.assertEqual([cost["relay"]["cpu_seconds"] for cost in costs], [2.0, 2.0])
        self.assertEqual([cost["foreign_cpu"] for cost in costs], [0.05, 0.05])
        self.assertEqual([cost["foreign_cpu_on_relay_cpus"] for cost in costs], [0.0, 0.1])
        self.assertEqual([cost["noisy"] for cost in costs], [False, True])

    def test_a_thread_or_socket_that_ended_takes_no_count_back(self):
        # Arrange: thread 1 and socket "1" are gone at the end, 2 and "2" are new
        start = self.sample(0.0, [0], 0, {"1": 100, "3": 5}, {"1": 7})
        end = self.sample(1.0, [0], 0, {"2": 4, "3": 8}, {"2": 2})

        # Act
        costs = window_costs(start, end, [0])

        # Assert
        self.assertEqual((costs["relay"]["voluntary_switches"], costs["relay_udp_drops"]), (7, 2))


if __name__ == "__main__":
    unittest.main()
