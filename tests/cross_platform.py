"""Offline native CLI acceptance checks and same-host benchmarks (Python 3.10+).

    python tests/cross_platform.py --binary path/to/agent-wrapped
    python tests/cross_platform.py --binary new --large --baseline old --iterations 9 --output run.json
    python -m unittest discover -s tests -p cross_platform.py

Full scans use --no-cache. Cached scans use an already populated private cache.
Only child execution is timed. Performance differences never set the exit code.
All inputs are synthetic. Client collection times overlap on parallel runs.
With --baseline, every corresponding PNG must match byte for byte.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
from statistics import median
import struct
import subprocess
import sys
import unittest
from datetime import datetime, timezone
from tempfile import TemporaryDirectory
from time import perf_counter_ns
from types import SimpleNamespace


CLIENTS = ("cc", "codex", "antigravity")
NOW = datetime(2026, 7, 15, 12, tzinfo=timezone.utc)
YEAR = NOW.year
STAMP = NOW.strftime("%Y%m%d-%H%M%S")
DAYS, TURNS = 24, 16
LARGE_SESSIONS, LONG_LOGS, LONG_TURNS = 192, 2, 512  # Per client in --large mode.
LONG_TEXT = "synthetic input " * 512
SIZE = (1500, 1400)
# Input, output, cache read, cache write and total tokens per turn.
# Codex includes cached input in input_tokens. The other two report it separately.
USAGE = {
    "cc": (1500, 300, 400, 100, 2300),
    "codex": (2000, 500, 600, 0, 2500),
    "antigravity": (3000, 700, 800, 0, 4500),
}


def check(condition, message):
    if not condition:
        raise ValueError(message)


def card_keys(rate):
    return CLIENTS + (("token-rate",) if rate else ())


def records(client, day, number, turn, long_log):
    # Keep all timestamps well inside the requested year even on hosts ignoring TZ.
    minute, second = divmod(turn, 60) if long_log else (turn, 0)
    ts = f"{YEAR}-06-{day:02d}T12:{minute:02d}:{second:02d}.000Z"
    session = f"00000000-0000-4000-8000-{number:012d}"
    key = f"{number}-{turn}"
    text = key + LONG_TEXT if long_log else key
    if client == "cc":
        yield dict(type="user", timestamp=ts, sessionId=session, uuid=key,
                   origin={"kind": "human"}, message={"role": "user", "content": text})
        yield dict(type="assistant", timestamp=ts, sessionId=session, requestId=key,
                   message=dict(id=f"msg-{key}", role="assistant", model="claude-opus-4-6",
                                content=[dict(type="tool_use", id=key, name="Read", input={})],
                                usage=dict(input_tokens=1500, output_tokens=300,
                                           cache_read_input_tokens=400, cache_creation_input_tokens=100)))
    elif client == "codex":
        if turn == 0:
            # Identical token prefixes within a project are treated as forked sessions.
            yield dict(timestamp=ts, type="session_meta",
                       payload=dict(id=session, timestamp=ts, cwd=f"/synthetic/{number}"))
        yield dict(timestamp=ts, type="turn_context", payload={"model": "gpt-5.4"})
        yield dict(timestamp=ts, type="response_item",
                   payload=dict(type="message", id=f"msg-{key}", role="user",
                                content=[dict(type="input_text", text=text)]))
        usage = dict(input_tokens=2000, cached_input_tokens=600, output_tokens=500,
                     reasoning_output_tokens=100, total_tokens=2500)
        yield dict(timestamp=ts, type="event_msg",
                   payload=dict(type="token_count", info={"last_token_usage": usage}))
    else:
        yield dict(step_index=2 * turn, type="USER_INPUT", source="USER_EXPLICIT",
                   created_at=ts, content=text)
        yield dict(step_index=2 * turn + 1, type="PLANNER_RESPONSE", created_at=ts,
                   model="gemini-4-carbon-high", input_tokens=3000, cache_read_tokens=800,
                   output_tokens=700, tool_calls=[{"name": "read_file"}])


def write_samples(home, client, sessions, long_logs, append=False):
    for number in range(1, 2 if append else sessions + 1):
        day = (number - 1) % DAYS + 1
        long_log = number <= long_logs
        turns = LONG_TURNS if long_log else TURNS
        paths = {
            "cc": f".claude/projects/synthetic/{number}.jsonl",
            "codex": f".codex/sessions/{YEAR}/06/{day:02d}/rollout-{number}.jsonl",
            "antigravity": (f".gemini/antigravity/brain/00000000-0000-4000-8000-{number:012d}"
                            "/.system_generated/logs/transcript.jsonl"),
        }
        path = home / paths[client]
        path.parent.mkdir(parents=True, exist_ok=True)
        with path.open("a" if append else "x", encoding="utf-8", newline="\n") as stream:
            for turn in ([turns] if append else range(turns)):
                for row in records(client, day, number, turn, long_log):
                    stream.write(json.dumps(row, separators=(",", ":")) + "\n")


def cache_state(cache):
    return {p.name: (p.stat().st_mtime_ns, hashlib.sha256(p.read_bytes()).digest())
            for p in cache.iterdir() if p.is_file() and p.stat().st_size}


class Trial:
    def __init__(self, binary, root, large):
        self.binary = binary.resolve(strict=True)
        self.sessions = LARGE_SESSIONS if large else DAYS
        self.long_logs = LONG_LOGS if large else 0
        self.root = root
        self.home = root / "home"
        self.cache = root / "cache"
        temp = root / "tmp"
        for directory in (self.home, self.cache, temp):
            directory.mkdir(parents=True)
        # Inherit only OS loader settings. CLAUDE_CONFIG_DIR splits on commas,
        # so use a relative path even if the system temp directory contains one.
        self.env = {k: os.environ[k] for k in ("SystemRoot", "WINDIR") if k in os.environ}
        self.env.update({
            "HOME": str(self.home), "USERPROFILE": str(self.home),
            "APPDATA": str(self.home / "roaming"), "LOCALAPPDATA": str(self.home / "local"),
            "XDG_CACHE_HOME": str(self.home / ".cache"),
            "XDG_CONFIG_HOME": str(self.home / ".config"),
            "XDG_DATA_HOME": str(self.home / ".local/share"),
            "TMPDIR": str(temp), "TMP": str(temp), "TEMP": str(temp),
            "CLAUDE_CONFIG_DIR": "home/.claude", "CODEX_HOME": str(self.home / ".codex"),
            "ANTIGRAVITY_WRAPPED_HOME": str(self.home / ".gemini"),
            "GEMINI_WRAPPED_HOME": str(self.home / ".gemini"),
            "WRAPPED_CACHE_DIR": str(self.cache), "WRAPPED_OUT_DIR": str(root / "out"),
            "WRAPPED_NOW_MS": str(int(NOW.timestamp()) * 1000), "TZ": "UTC0",
        })
        self.images = {}
        self.version = self.command("--version")[0].decode("utf-8").strip()

    def command(self, *args):
        cmd = [str(self.binary), *args, "--no-clipboard", "--year", str(YEAR)]
        start = perf_counter_ns()
        result = subprocess.run(cmd, cwd=self.root, env=self.env, stdin=subprocess.DEVNULL,
                                capture_output=True, timeout=120)
        elapsed = (perf_counter_ns() - start) / 1e6
        if result.returncode:
            detail = (result.stderr or result.stdout).decode("utf-8", "replace")[:800]
            raise ValueError(f"{args} exited {result.returncode}: {detail}")
        return result.stdout, elapsed

    def invoke(self, *args):
        output, elapsed = self.command(*args)
        data = json.loads(output)
        check(isinstance(data, dict), f"{args} expected a JSON object")
        return data, elapsed

    def stats(self, client):
        write_samples(self.home, client, self.sessions, self.long_logs)
        before = cache_state(self.cache)
        initial, _ = self.invoke(client, "--json")
        warm = cache_state(self.cache)
        check(warm != before, f"{client} failed to populate cache")
        hit, _ = self.invoke(client, "--json")
        check(hit == initial and cache_state(self.cache) == warm, f"{client} unstable cache hit")

        # Change size as well as mtime for filesystems with coarse timestamps.
        write_samples(self.home, client, self.sessions, self.long_logs, append=True)
        full, _ = self.invoke(client, "--json", "--no-cache")
        check(cache_state(self.cache) == warm, f"{client} --no-cache wrote to cache")
        updated, _ = self.invoke(client, "--json")
        check(updated == full and cache_state(self.cache) != warm,
              f"{client} incremental update disagrees with full scan or left stale cache")

        fields = ("totalInputTokens", "totalOutputTokens", "totalCacheReadTokens",
                  "totalCacheWriteTokens", "totalTokens")
        for stats, extra in ((initial, 0), (updated, 1)):
            count = (self.sessions - self.long_logs) * TURNS + self.long_logs * LONG_TURNS + extra
            expected = dict(kind=client, year=YEAR, totalSessions=self.sessions, totalMessages=count)
            expected.update({k: v * count for k, v in zip(fields, USAGE[client])})
            for k, value in expected.items():
                check(stats.get(k) == value, f"{client} {k} expected {value}, got {stats.get(k)}")
            check(len(stats["dailyActivity"]) == DAYS and stats["topModels"],
                  f"{client} missing activity or model")
        return updated

    def sample_info(self):
        sizes = [p.stat().st_size for p in self.home.rglob("*.jsonl")]
        large_files = sum(size >= 4 * 1024 * 1024 for size in sizes)
        check(len(sizes) == self.sessions * len(CLIENTS), "wrong log count")
        check(large_files == self.long_logs * len(CLIENTS), "wrong large log count")
        return {"synthetic": True, "mode": "large" if self.long_logs else "default",
                "files": len(sizes), "bytes": sum(sizes), "largest_file_bytes": max(sizes),
                "files_at_least_4_mib": large_files}

    def render(self, rate, full, empty=False):
        args = ["--json-timings", "--stamp", STAMP]
        if rate:
            args.append("-t")
        if full:
            args.append("--no-cache")
        keys = card_keys(rate)
        with TemporaryDirectory(dir=self.root, prefix="cards-") as folder:
            out = Path(folder)
            self.env["WRAPPED_OUT_DIR"] = folder
            data, elapsed = self.invoke(*args)
            check(data["noClipboard"] is True and data["copiedCount"] == 0, "clipboard enabled")
            check(data["year"] == YEAR and data["noCache"] is full and data["stamp"] == STAMP,
                  "wrong year, cache mode or stamp")
            check([c["key"] for c in data["cards"]] == list(keys), "wrong card set or order")
            expected_files = set()
            for key, card in zip(keys, data["cards"]):
                outcome = card["outcome_kind"]
                if empty:
                    expected = "skipped_no_activity" if key == "token-rate" else "skipped_no_data"
                    check(outcome == expected and not card["file_bytes"], f"{key} unexpected data")
                    continue
                check(outcome == "generated", f"{key} {outcome}: {card['status']}")
                stem = key if key == "token-rate" else f"{key}-wrapped"
                path = out / key / f"{stem}_{YEAR}_{STAMP}.png"
                expected_files.add(path)
                png = path.read_bytes()
                check(len(png) == card["file_bytes"] and png.startswith(b"\x89PNG\r\n\x1a\n"
                      b"\0\0\0\rIHDR") and png.endswith(b"IEND\xaeB`\x82"), f"{key} invalid PNG")
                check(struct.unpack(">II", png[16:24]) == SIZE, f"{key} wrong image dimensions")
                check(self.images.setdefault(key, png) == png,
                      f"{self.root.name} {self.version} {key} inconsistent PNG (rate={rate}, full={full})")
            check({p for p in out.rglob("*") if p.is_file()} == expected_files,
                  "unexpected files in output")
        timings = {"process_ms": elapsed, "totalWallMs": data["totalWallMs"]}
        if self.long_logs:
            for card in data["cards"]:
                if card["key"] in CLIENTS:
                    timings[f"{card['key']}_collect_ms"] = card["collect_ms"]
        return timings

    def prepare(self):
        self.render(rate=True, full=False, empty=True)
        stats = {client: self.stats(client) for client in CLIENTS}
        self.render(rate=True, full=False)  # Untimed warm-up for both renderers.
        check(len(set(self.images.values())) == 4, "duplicate images")
        return stats


def summarize(samples):
    center = median(samples)
    return {"median": round(center, 3),
            "mad": round(median(abs(x - center) for x in samples), 3),
            "samples": [round(x, 3) for x in samples]}


def compare_pngs(case, rate, binary, baseline):
    # Both renderers use the same fdeflate encoder and omit version metadata.
    changed = [key for key in card_keys(rate) if binary.images[key] != baseline.images[key]]
    if changed:
        raise ValueError(f"{case} PNG mismatch for {', '.join(changed)} "
                         f"(binary {binary.version}, baseline {baseline.version})")


def benchmark(trials, iterations):
    caches = {name: cache_state(trial.cache) for name, trial in trials.items()}
    results = {}
    for rate in (False, True):
        for full in (True, False):
            case = ("four" if rate else "three") + ("_full" if full else "_cached")
            times = {name: [] for name in trials}
            for i in range(iterations):
                for name in (reversed(trials) if i % 2 else trials):
                    times[name].append(trials[name].render(rate, full))
                if "baseline" in trials:
                    compare_pngs(case, rate, trials["binary"], trials["baseline"])
            results[case] = {}
            for metric in times["binary"][0]:
                samples = {k: [run[metric] for run in runs] for k, runs in times.items()}
                summary = {k: summarize(values) for k, values in samples.items()}
                if "baseline" in samples:
                    old = median(samples["baseline"])
                    if old > 0:
                        summary["median_change_pct"] = round(100 * (median(samples["binary"]) / old - 1), 2)
                results[case][metric] = summary
    for name, trial in trials.items():
        check(cache_state(trial.cache) == caches[name], f"{name} rewrote cache during benchmark")
    return results


class BaselinePngTests(unittest.TestCase):
    """Exercise the benchmark's comparison step without a platform-specific binary."""

    def compare(self, change=None):
        def trial(cache, target):
            images = {}

            def render(rate, full):
                for key in card_keys(rate):
                    images[key] = key.encode() + bytes([(rate, full, key) == target])
                return {"process_ms": 1.0}

            return SimpleNamespace(version="same", cache=cache, images=images, render=render)

        with TemporaryDirectory(prefix="agent-wrapped-compare-") as tmp:
            trials = {"binary": trial(Path(tmp), change), "baseline": trial(Path(tmp), None)}
            return benchmark(trials, iterations=1)

    def test_identical_same_version(self):
        self.assertEqual(set(self.compare()), {"three_full", "three_cached", "four_full", "four_cached"})

    def test_each_card_in_each_case(self):
        for rate, count in ((False, "three"), (True, "four")):
            for full, mode in ((True, "full"), (False, "cached")):
                for key in card_keys(rate):
                    with self.subTest(count=count, mode=mode, key=key):
                        with self.assertRaisesRegex(ValueError, f"{count}_{mode} PNG mismatch for {key}"):
                            self.compare((rate, full, key))


def run(args):
    with TemporaryDirectory(prefix="agent-wrapped-check-") as tmp:
        root = Path(tmp).resolve()
        trials = {"binary": Trial(args.binary, root / "binary", args.large)}
        if args.baseline:
            trials["baseline"] = Trial(args.baseline, root / "baseline", args.large)
        stats = trials["binary"].prepare()
        sample = trials["binary"].sample_info()
        if args.baseline:
            check(trials["baseline"].prepare() == stats, "baseline and binary statistics differ")
            check(trials["baseline"].sample_info() == sample, "baseline input size differs")
        return {
            "ok": True, "platform": sys.platform, "reference_utc": NOW.isoformat(),
            "iterations": args.iterations, "png_size": SIZE, "sample": sample,
            "checks": ["empty", "cache_hit", "append", "no_cache_parity", "three_png", "four_png"],
            "stats": {c: {k: s[k] for k in ("totalSessions", "totalMessages", "totalTokens")}
                      for c, s in stats.items()},
            "versions": {name: trial.version for name, trial in trials.items()},
            "png_sha256": {name: {key: hashlib.sha256(png).hexdigest()
                                  for key, png in trial.images.items()}
                           for name, trial in trials.items()},
            "timings": benchmark(trials, args.iterations),
        }


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--large", action="store_true",
                        help="Use 576 synthetic logs including six over 4 MiB each")
    parser.add_argument("--baseline", type=Path,
                        help="Alternate with another executable and require identical PNGs")
    parser.add_argument("--iterations", type=int, default=3, help="Rounds per case (default 3)")
    parser.add_argument("--output", type=Path, help="Also write the JSON report to this file")
    args = parser.parse_args()
    if args.iterations < 1:
        parser.error("--iterations must be positive")
    if args.output and args.output.exists() and any(
            p and p.exists() and args.output.samefile(p) for p in (args.binary, args.baseline)):
        parser.error("--output would overwrite an executable")
    try:
        report = run(args)
    except (OSError, ValueError, KeyError, TypeError, struct.error, subprocess.SubprocessError) as exc:
        report = {"ok": False, "error": str(exc)}
    text = json.dumps(report, indent=2)
    if args.output:
        try:
            args.output.parent.mkdir(parents=True, exist_ok=True)
            args.output.write_text(text + "\n", encoding="utf-8")
        except OSError as exc:
            print(json.dumps({"ok": False, "error": str(exc)}, indent=2))
            return 1
    print(text)
    return 0 if report["ok"] else 1


if __name__ == "__main__":
    sys.exit(main())
