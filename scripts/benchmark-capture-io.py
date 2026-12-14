"""Measure file-backed TMCap creation, indexed copies, validation and JSONL export."""
import argparse
from datetime import datetime, timezone
import importlib
import json
from pathlib import Path
import platform
import statistics
import tempfile

from repo_tools import ROOT, cargo_output, command, development_environment, main_guard, native_name, write_json

measure = importlib.import_module("benchmark-content").measure


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repeats", type=int, default=3)
    parser.add_argument("--no-build", action="store_true")
    subset = parser.add_mutually_exclusive_group()
    subset.add_argument("--scan-only", action="store_true", help="Only measure standalone stream validation")
    subset.add_argument("--circular-only", action="store_true", help="Only measure disk circular capture")
    parser.add_argument("--output", type=Path, default=Path("artifacts/performance/capture-io.json"))
    args = parser.parse_args()
    if args.repeats < 1:
        parser.error("--repeats must be positive")
    env = development_environment()
    if not args.no_build:
        command(["cargo", "build", "--release", "--locked", "-p", "transmog-capture",
                 "--example", "capture_io_benchmark"], env=env)
    binary = cargo_output(env) / "release/examples" / native_name("capture_io_benchmark")
    cases = [name + suffix for name in ("tiny", "aligned", "fragmented", "large", "stream")
             for suffix in ("", "-encrypted")] + ["jsonl-small", "jsonl-large", "jsonl-sse-ids", "jsonl-headers",
                                                  "connections", "circular-disk"]
    scans = ["scan-compressed", "scan-raw"]
    cases = scans if args.scan_only else cases + scans
    if args.circular_only:
        cases = ["circular-disk"]
    rows = []
    interval_ms = 2
    with tempfile.TemporaryDirectory() as fixtures:
        env = dict(env, TRANSMOG_SCAN_FIXTURES=fixtures)
        for case in scans:
            if case in cases:
                command([binary, "prepare-" + case], env=env)
        for repeat in range(args.repeats):
            for case in (cases if repeat % 2 == 0 else reversed(cases)):
                sample = measure(binary, case, interval_ms, env)
                row = sample["output"]
                if row["case"] != case or row["storedBytes"] <= 0:
                    raise ValueError(f"Invalid measurement for {case}")
                # Very short cases can exit between samples.
                row.update(repeat=repeat, sampledPeakBytes=sample["sampledPeakWorkingSetBytes"] or None)
                rows.append(row)
    report = dict(recordedAtUtc=datetime.now(timezone.utc).isoformat(),
                  commit=command(["git", "rev-parse", "HEAD"], capture=True).stdout.strip(),
                  workingTreeDirty=bool(command(["git", "status", "--porcelain"], capture=True).stdout.strip()),
                  operatingSystem=platform.platform(), architecture=platform.machine(),
                  sampleIntervalMilliseconds=interval_ms, measurements=rows)
    write_json(ROOT / args.output, report)
    for case in cases:
        group = [row for row in rows if row["case"] == case]
        medians = {key: round(statistics.median(row[key] for row in group), 3)
                   for key in group[0] if key not in ("case", "repeat")
                   and all(row[key] is not None for row in group)}
        print(json.dumps({"case": case, **medians}))
    print(f"Raw measurements saved to {ROOT / args.output}")


if __name__ == "__main__":
    main_guard(main)
