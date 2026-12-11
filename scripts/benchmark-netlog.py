"""Generate deterministic NetLog fixtures and measure desktop import on Windows."""

import argparse
import base64
import ctypes
import hashlib
from ctypes import wintypes
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import tempfile
import time

from repo_tools import ROOT, command, main_guard, write_json


MIB = 1024 * 1024
TEMPORARY_FIXTURE_BYTES = 500_000_000
BODY_CHUNK_BYTES = 64 * 1024
CASES = {
    "many-100k": (100_000, 8, False, 0),
    "many-1m": (1_000_000, 8, False, 0),
    "single-100k": (100_000, 8, True, 0),
    "single-1m": (1_000_000, 8, True, 0),
    "large-body": (100_000, 8, True, 48 * MIB),
    "request-heavy": (100_000, 8_000, False, 0),
}
TRACE_CASES = {
    "trace-single-100k": (100_000, 8, True, 0),
    "trace-single-1m": (1_000_000, 8, True, 0),
}


def fixture(path, total, requests, single, body_bytes, chromium_trace=False):
    socket = requests + 1
    record = 0
    with path.open("w", encoding="utf-8", newline="\n") as output:
        output.write('{"traceEvents":[\n' if chromium_trace else
                     '{"constants":{"logFormatVersion":1,"logCaptureMode":"Everything"},"events":[\n')

        def event(kind, source, source_type, params=None, phase="PHASE_NONE"):
            nonlocal record
            if record:
                output.write(",\n")
            if chromium_trace:
                row = {"cat": "netlog", "name": kind, "id": source, "ts": record * 1_000,
                       "ph": {"PHASE_BEGIN": "b", "PHASE_END": "e", "PHASE_NONE": "n"}[phase],
                       "args": {"source_type": source_type, "params": params or {}}}
            else:
                row = {"type": kind, "source": {"id": source, "type": source_type},
                       "time": record, "phase": phase, "params": params or {}}
            json.dump(row, output, separators=(",", ":"))
            record += 1

        def finish_request(source):
            event("HTTP_TRANSACTION_READ_RESPONSE_HEADERS", source, "URL_REQUEST", {
                "headers": ["HTTP/1.1 200 OK"],
            })
            if source == 1 and body_bytes:
                chunk = base64.b64encode(b"a" * BODY_CHUNK_BYTES).decode("ascii")
                for _ in range(body_bytes // BODY_CHUNK_BYTES):
                    event("URL_REQUEST_JOB_FILTERED_BYTES_READ", source, "URL_REQUEST", {
                        "bytes": chunk, "byte_count": BODY_CHUNK_BYTES,
                    })
            event("REQUEST_ALIVE", source, "URL_REQUEST", phase="PHASE_END")

        for source in range(1, requests + 1):
            event("URL_REQUEST_START_JOB", source, "URL_REQUEST", {
                "url": f"https://benchmark.invalid/request/{source}", "method": "GET",
            }, "PHASE_BEGIN")
            if source == 1:
                event("SOCKET_POOL_BOUND_TO_SOCKET", source, "URL_REQUEST", {
                    "source_dependency": {"id": socket, "type": "SOCKET"},
                })
            else:
                finish_request(source)
        while record < total - 3 - body_bytes // BODY_CHUNK_BYTES:
            event("SOCKET_ALIVE", socket if single else socket + 1 + record, "SOCKET")
        event("TCP_CONNECT_ATTEMPT", socket, "SOCKET", {
            "address": "192.0.2.193:443", "net_error": -118,
        }, "PHASE_END")
        finish_request(1)
        output.write('\n]}\n')
    assert record == total


def temporary_fixture(source, path):
    """Use JSON whitespace to meet the benchmark's temporary-storage threshold."""
    if path.exists() and path.stat().st_size == TEMPORARY_FIXTURE_BYTES:
        return
    with source.open("rb") as original, path.open("wb") as output:
        shutil.copyfileobj(original, output)
        space = b" " * MIB
        while (remaining := TEMPORARY_FIXTURE_BYTES - output.tell()) > 0:
            output.write(space[:remaining])


class ProcessCounters(ctypes.Structure):
    # PROCESS_MEMORY_COUNTERS_EX adds PrivateUsage to the working-set sampler
    # used by benchmark-content.py. PeakPagefileUsage is not private bytes.
    _fields_ = [("cb", wintypes.DWORD), ("PageFaultCount", wintypes.DWORD),
                *[(name, ctypes.c_size_t) for name in (
                    "PeakWorkingSetSize", "WorkingSetSize", "QuotaPeakPagedPoolUsage",
                    "QuotaPagedPoolUsage", "QuotaPeakNonPagedPoolUsage", "QuotaNonPagedPoolUsage",
                    "PagefileUsage", "PeakPagefileUsage", "PrivateUsage",
                )]]


def disk_usage(root):
    size = 0
    netlog_directories = {}
    for current, _, files in os.walk(root):
        directory = Path(current)
        parts = directory.relative_to(root).parts
        netlog = parts[0] if parts and parts[0].startswith("transmog-netlog-") else None
        if netlog is not None:
            netlog_directories.setdefault(netlog, 0)
        for name in files:
            try:
                length = (directory / name).stat().st_size
            except FileNotFoundError:
                continue
            size += length
            if netlog is not None:
                netlog_directories[netlog] += length
    return size, netlog_directories


def record_import_storage(samples, completed_storage, cycles):
    for cycle in range(cycles):
        phase = f"import-{cycle}"
        before = completed_storage.get(f"before-{phase}")
        after = completed_storage.get(phase)
        if before is not None and after is not None:
            # Clear Undo can still own spool files from an earlier import.
            samples[phase]["newTemporaryNetlogDiskBytes"] = sum(after[name] for name in after.keys() - before.keys())


def require_closed_desktop(kernel32):
    kernel32.OpenMutexW.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.LPCWSTR]
    kernel32.OpenMutexW.restype = wintypes.HANDLE
    kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    kernel32.CloseHandle.restype = wintypes.BOOL
    # Tauri creates this mutex before its activation window, using the desktop app identifier.
    instance = kernel32.OpenMutexW(0x00100000, False, "app.transmog.desktop-sim")  # SYNCHRONIZE
    if instance:
        kernel32.CloseHandle(instance)
    else:
        error = ctypes.get_last_error()
        if error == 2:  # ERROR_FILE_NOT_FOUND
            return
        if error != 5:  # ERROR_ACCESS_DENIED
            raise ctypes.WinError(error)
    raise ValueError("Close the existing Transmog instance before running the NetLog benchmark.")


def close_desktop(process):
    """Close the isolated workbench or viewer and confirm a clean process exit."""
    if process.poll() is not None:
        return False
    user32 = ctypes.WinDLL("user32", use_last_error=True)
    callback_type = ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
    user32.EnumWindows.argtypes = [callback_type, wintypes.LPARAM]
    user32.GetWindowThreadProcessId.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.DWORD)]
    user32.GetClassNameW.argtypes = [wintypes.HWND, wintypes.LPWSTR, ctypes.c_int]
    user32.IsWindowVisible.argtypes = [wintypes.HWND]
    user32.PostMessageW.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
    windows = []

    @callback_type
    def find_owned_window(window, _):
        owner = wintypes.DWORD()
        user32.GetWindowThreadProcessId(window, ctypes.byref(owner))
        if owner.value == process.pid and user32.IsWindowVisible(window):
            name = ctypes.create_unicode_buffer(256)
            user32.GetClassNameW(window, name, len(name))
            # Tao's event target and the single-instance window share this PID.
            if name.value == "Tauri Window":
                windows.append(window)
        return True

    user32.EnumWindows(find_owned_window, 0)
    if len(windows) != 1 or not user32.PostMessageW(windows[0], 0x0010, 0, 0):  # WM_CLOSE
        return False
    try:
        return process.wait(timeout=10) == 0
    except subprocess.TimeoutExpired:
        return False


def measure(executable, path, interval, cycles, work, storage, lifecycle, viewer, middle_record):
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    require_closed_desktop(kernel32)
    profile = work / "profile"
    spool = work / "temporary"
    profile.mkdir()
    spool.mkdir()
    write_json(profile / "Transmog" / "update-preferences.1.json", {
        "remindAfterUnixMs": 0,
        "automaticChecksEnabled": False,
    })
    env = os.environ | {
        "LOCALAPPDATA": str(profile), "TEMP": str(spool), "TMP": str(spool),
        "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS": "--remote-debugging-port=0 --remote-debugging-address=127.0.0.1",
    }
    read_memory = kernel32.K32GetProcessMemoryInfo
    read_memory.argtypes = [wintypes.HANDLE, ctypes.POINTER(ProcessCounters), wintypes.DWORD]
    read_memory.restype = wintypes.BOOL
    counters = ProcessCounters()
    counters.cb = ctypes.sizeof(counters)
    probe = ROOT / "apps/desktop/ui/scripts/measure-netlog.mjs"
    state_path = work / "phase.txt"
    sampled_path = state_path.with_name(f"{state_path.name}.sampled")
    acknowledged = ""
    samples = {}
    completed_storage = {}
    with (work / "desktop.log").open("wb") as desktop_log, (work / "probe.log").open("wb") as probe_log:
        arguments = [executable]
        if viewer:
            seed = work / "viewer.netlog"
            seed.write_text('{"constants":{"logFormatVersion":1},"events":[]}', encoding="utf-8")
            arguments.append(seed)
        desktop = subprocess.Popen(arguments, cwd=work, env=env, stdout=desktop_log, stderr=desktop_log)
        driver = None
        try:
            driver = subprocess.Popen(["node", probe, profile, path, str(cycles), state_path, storage,
                                       str(lifecycle).lower(), str(viewer).lower(), middle_record],
                                      stdout=probe_log, stderr=probe_log, creationflags=subprocess.CREATE_NO_WINDOW)
            deadline = time.monotonic() + 600
            while desktop.poll() is None and driver.poll() is None and time.monotonic() < deadline:
                try:
                    state = state_path.read_text(encoding="utf-8")
                except FileNotFoundError:
                    state = ""
                # A complete marker has two lines, including the empty ticket
                # on a phase that is still running. Ignore partial writes.
                marker = state.split("\n")
                if len(marker) == 3 and marker[0] and not marker[2]:
                    phase, ticket, _ = marker
                    if not read_memory(int(desktop._handle), ctypes.byref(counters), counters.cb):
                        raise ctypes.WinError(ctypes.get_last_error())
                    row = samples.setdefault(phase, {
                        "nativePrivateBytes": 0,
                        "temporaryDiskBytes": 0,
                        "temporaryNetlogDiskBytes": 0,
                    })
                    row["nativePrivateBytes"] = max(row["nativePrivateBytes"], counters.PrivateUsage)
                    temporary, netlog_directories = disk_usage(spool)
                    row["temporaryDiskBytes"] = max(row["temporaryDiskBytes"], temporary)
                    row["temporaryNetlogDiskBytes"] = max(row["temporaryNetlogDiskBytes"], sum(netlog_directories.values()))
                    if ticket and ticket != acknowledged:
                        completed_storage[phase] = netlog_directories
                        sampled_path.write_text(f"{ticket}\n", encoding="utf-8", newline="\n")
                        acknowledged = ticket
                time.sleep(interval / 1000)
            if desktop.poll() is not None and driver.poll() is None:
                driver.wait(timeout=15)
            if driver.poll() != 0:
                raise RuntimeError(f"Desktop probe stopped or timed out (desktop={desktop.poll()}, probe={driver.poll()})\n"
                                   + (work / "probe.log").read_text(errors="replace"))
            desktop_metrics = json.loads((work / "probe.log").read_text())
            normal_close = close_desktop(desktop)
            remaining, _ = disk_usage(spool)
            if normal_close:
                drain_deadline = time.monotonic() + 5
                while remaining and time.monotonic() < drain_deadline:
                    time.sleep(0.05)
                    remaining, _ = disk_usage(spool)
            record_import_storage(samples, completed_storage, cycles)
            return {"phases": samples, "desktop": desktop_metrics, "normalClose": normal_close,
                    "temporaryBytesAfterClose": remaining}
        finally:
            for process in (driver, desktop):
                if process is not None and process.poll() is None:
                    process.terminate()
                    process.wait(timeout=15)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--executable", type=Path)
    parser.add_argument("--fixtures-only", action="store_true")
    parser.add_argument("--fixtures", type=Path, default=ROOT / "artifacts/performance/netlog-fixtures")
    parser.add_argument("--output", type=Path, default=ROOT / "artifacts/performance/netlog.json")
    parser.add_argument("--cases", nargs="+", choices=[*CASES, *TRACE_CASES], default=list(CASES))
    parser.add_argument("--cycles", type=int, default=1)
    parser.add_argument("--sample-interval-ms", type=int, default=10)
    parser.add_argument("--storage", choices=["memory", "temporary"], default="memory",
                        help="Benchmark temporary files using fixtures that meet the large-source threshold")
    parser.add_argument("--viewer", action="store_true", help="Use a disposable capture viewer for the close check")
    parser.add_argument("--lifecycle", action="store_true", help="Also exercise cancellation, superseded searches, and two loaded captures")
    parser.add_argument("--gate", action="store_true", help="Check event counts, sampled records, and the 32 MiB memory delta")
    args = parser.parse_args()
    if not args.fixtures_only and (os.name != "nt" or not args.executable):
        parser.error("Supply a Windows desktop executable or use --fixtures-only.")
    gate_cases = {"many-100k", "many-1m", "single-100k", "single-1m"}
    if args.gate and (args.fixtures_only or not gate_cases.issubset(args.cases)):
        parser.error("--gate needs the 100k and 1m cases for both source layouts.")
    if args.cycles < 1 or not 1 <= args.sample_interval_ms <= 1000:
        parser.error("Cycles must be positive and sample interval must be 1–1000 ms.")
    fixtures = args.fixtures.resolve()
    fixtures.mkdir(parents=True, exist_ok=True)
    report = {"schemaVersion": 1, "commit": command(["git", "rev-parse", "HEAD"], capture=True).stdout.strip(),
              "workingTreeDirty": bool(command(["git", "status", "--porcelain"], capture=True).stdout.strip()),
              "operatingSystem": platform.platform(), "processor": platform.processor(),
              "sampleIntervalMs": args.sample_interval_ms, "storage": args.storage, "viewer": args.viewer, "cases": {}}
    if args.executable and not args.fixtures_only:
        with args.executable.open("rb") as executable:
            report["executableSha256"] = hashlib.file_digest(executable, "sha256").hexdigest()
    for name in args.cases:
        chromium_trace = name in TRACE_CASES
        dimensions = (TRACE_CASES if chromium_trace else CASES)[name]
        path = fixtures / f"{name}-v2.netlog"
        if not path.exists():
            with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as staging:
                temporary = Path(staging.name)
            try:
                fixture(temporary, *dimensions, chromium_trace=chromium_trace)
                temporary.replace(path)
            finally:
                temporary.unlink(missing_ok=True)
        if not args.fixtures_only:
            print(f"Measuring {name}", flush=True)
            if args.storage == "temporary":
                padded = path.with_suffix(".large.netlog")
                temporary_fixture(path, padded)
                path = padded
            work = Path(tempfile.mkdtemp(dir=fixtures, prefix="desktop-"))
            middle_record = str(dimensions[0] // 2) if args.gate else ""
            result = measure(args.executable.resolve(), path, args.sample_interval_ms, args.cycles,
                             work, args.storage, args.lifecycle, args.viewer, middle_record)
            result["temporaryStorageVerified"] = all(
                result["phases"].get(f"import-{cycle}", {}).get("newTemporaryNetlogDiskBytes", 0) > 0
                for cycle in range(args.cycles)
            )
            result.update(events=dimensions[0], requests=dimensions[1], inputBytes=path.stat().st_size,
                          expectedLateEvent=dimensions[0] - 3 - dimensions[3] // BODY_CHUNK_BYTES)
            report["cases"][name] = result
            write_json(args.output, report)
            if args.storage == "temporary" and not result["temporaryStorageVerified"]:
                raise ValueError(f"{name} did not use temporary NetLog storage on every import. "
                                 f"Measurements were saved to {args.output}.")
            if args.gate or args.lifecycle:
                if not result["normalClose"]:
                    window = "capture viewer" if args.viewer else "desktop"
                    raise ValueError(f"{name} did not close the {window} normally")
                if result["temporaryBytesAfterClose"]:
                    raise ValueError(f"{name} did not release its temporary files on close")
    if args.gate:
        cases = report["cases"]
        for name, result in cases.items():
            disk_peak = max((phase["temporaryDiskBytes"] for phase in result["phases"].values()), default=0)
            if args.storage == "memory" and disk_peak:
                raise ValueError(f"{name} did not use the selected storage mode")
            single_source = (CASES | TRACE_CASES)[name][2]
            for cycle in result["desktop"]:
                if (cycle["requests"] != result["requests"] or cycle["lateEvent"] != result["expectedLateEvent"]
                    or not cycle["latePreview"] or not cycle["detailsLateEvent"]):
                    raise ValueError(f"{name} lost the known late event or request count")
                coverage = cycle["coverage"]
                if (coverage["eventCount"] != result["events"]
                    or coverage["indexedEventCount"] != result["events"]):
                    raise ValueError(f"{name} did not accept and index all {result['events']} events")
                if not (coverage["earlyRecord"] and coverage["middleRecord"]):
                    raise ValueError(f"{name} lost the early or middle event or its original JSON")
                if cycle["absentMatches"] or coverage["rareMatches"] != 1:
                    raise ValueError(f"{name} returned unexpected results for the rare or absent term")
                if (coverage["requestScopedCount"] != (50 if single_source else 5)
                    or coverage["sourceScopedCount"] != (50 if single_source else 1)):
                    raise ValueError(f"{name} returned unexpected request or source scoped results")
        for layout in ("many", "single"):
            peaks = [max(v["nativePrivateBytes"] for k, v in cases[f"{layout}-{size}"]["phases"].items()
                         if k.startswith("import-")) for size in ("100k", "1m")]
            if peaks[1] - peaks[0] > 32 * MIB:
                raise ValueError(f"{layout} peaked {((peaks[1] - peaks[0]) / MIB):.2f} MiB higher at one million events")


if __name__ == "__main__":
    main_guard(main)
