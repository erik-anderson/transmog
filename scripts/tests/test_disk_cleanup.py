"""Combined cleanup against actual Cargo layouts and owned test outputs."""
import importlib.util
import io
import json
import os
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from subprocess import CompletedProcess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import build_cache
from disk_cleanup import clean_disk
import test_run_cache


class DiskCleanupTests(unittest.TestCase):
    def setUp(self):
        owner = tempfile.TemporaryDirectory()
        self.addCleanup(owner.cleanup)
        self.root = Path(owner.name).resolve()

    def target(self, name):
        target = self.root / name
        target.mkdir(parents=True, exist_ok=True)
        (target / "CACHEDIR.TAG").write_text("Signature: 8a477f597d28d172789f06886806bc55\n")
        (target / ".rustc_info.json").write_text("{}")
        return target

    def variants(self, target, profile="debug"):
        owner = target / profile
        groups = []
        for number in range(1, 4):
            digest = f"{number:016x}"
            unit = owner / "build/example" / digest
            fp = unit / "fingerprint"
            fp.mkdir(parents=True)
            (unit / "out").mkdir()
            (fp / "lib-example.json").write_text(json.dumps({"rustc": 1, "target": 1, "profile": 1, "deps": []}))
            (fp / "lib-example").write_text(number.to_bytes(8, "little").hex())
            artifact = unit / "out" / f"libexample-{digest}.rlib"
            artifact.write_bytes(b"rebuildable")
            for path in [*fp.iterdir(), artifact]:
                stamp = time.time() - 86400 * 3 + number
                os.utime(path, (stamp, stamp))
            groups.append((fp, artifact))
        return groups

    def completed_run(self):
        run = self.root / "artifacts/load/completed"
        with test_run_cache.output_run(run, "load") as outcome:
            bulk = run / "cli/profile"
            bulk.mkdir(parents=True)
            (bulk / "body.cache").write_bytes(b"bulk capture")
            (run / "report.json").write_text('{"summary":"keep"}')
            (run / "stderr.txt").write_text("keep")
            (run / "failure.png").write_bytes(b"keep")
            outcome["passed"] = False
        return run, bulk

    def cli(self, *arguments):
        spec = importlib.util.spec_from_file_location("clean_disk_cli", Path(__file__).resolve().parents[1] / "clean-disk.py")
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        module.ROOT = self.root
        output = io.StringIO()
        with patch.object(sys, "argv", ["clean-disk.py", *arguments]), redirect_stdout(output):
            module.main()
        return json.loads(output.getvalue())

    def test_default_cleanup_finds_experiments_and_preserves_evidence(self):
        target = self.target("target")
        regular = self.variants(target)
        experiment = self.target("target/debugger-qualification")
        isolated = self.variants(experiment)
        release = self.variants(target, "release")
        run, bulk = self.completed_run()
        preview = clean_disk(self.root)
        self.assertEqual(preview["testOutputs"]["runs"], 1)
        self.assertTrue(bulk.exists())
        self.assertTrue(all(path.exists() for group in regular + isolated for path in group))
        result = self.cli("--exclude-docker", "--apply")
        self.assertFalse(result["errors"])
        self.assertTrue(all(not path.exists() for group in regular[:2] + isolated[:2] for path in group))
        self.assertTrue(all(path.exists() for group in regular[2:] + isolated[2:] for path in group))
        self.assertTrue(all(not path.exists() for group in release for path in group))
        self.assertFalse(bulk.exists())
        self.assertTrue(all((run / name).exists() for name in ["report.json", "stderr.txt", "failure.png", test_run_cache.MANIFEST]))
        self.assertFalse(result["preservedProfiles"])
        self.assertEqual(clean_disk(self.root, apply=True)["removedLogicalBytes"], 0)

    def test_conservative_retains_variants_and_failure_bulk(self):
        groups = self.variants(self.target("target"))
        _, bulk = self.completed_run()
        result = clean_disk(self.root, apply=True, deep=False)
        self.assertFalse(result["errors"])
        self.assertEqual(result["removedLogicalBytes"], 0)
        self.assertTrue(bulk.exists())
        self.assertTrue(all(path.exists() for group in groups for path in group))

    def test_cleanup_removes_only_stale_recognized_interrupted_compiles(self):
        target = self.target("target")
        complete = self.variants(target)

        def interrupted(number, *, age=2, sidecar=None, pinned=False, unhashed=False,
                        invocation=build_cache.CARGO_INVOCATION_STAMP):
            digest = f"{number:016x}"
            unit = target / "debug/build/example" / digest
            fingerprint, output = unit / "fingerprint", unit / "out"
            fingerprint.mkdir(parents=True)
            scratch = output / "rmetaAb12cd"
            scratch.mkdir(parents=True)
            stem = "bin-example-app" if unhashed else "test-lib-example"
            basename = "example_app" if unhashed else f"example-{digest}"
            paths = [fingerprint / "invoked.timestamp", fingerprint / f"output-{stem}",
                     output / f"{basename}.abc.123.rcgu.o", output / f"{basename}.d", scratch / "full.rmeta"]
            if sidecar:
                paths.append(output / sidecar)
            if pinned:
                paths.append(scratch / build_cache.PIN)
            timestamp = time.time() - age * build_cache.DAY
            for path in paths:
                path.write_bytes(invocation if path.name == "invoked.timestamp" else b"leftover")
            for path in [*paths, fingerprint, scratch, output, unit]:
                os.utime(path, (timestamp, timestamp))
            return unit

        stale = [interrupted(10), interrupted(14, unhashed=True)]
        protected = [interrupted(11, age=0.5), interrupted(12, sidecar="other.rlib"),
                     interrupted(13, pinned=True),
                     interrupted(15, unhashed=True, sidecar="other.abc.123.rcgu.o"),
                     interrupted(16, unhashed=True, invocation=b"unrecognized contents")]
        preview = self.cli("--exclude-docker")
        candidates = [detail for profile in preview["profiles"] for detail in profile["details"]
                      if detail["category"] == "interrupted build"]
        self.assertCountEqual([detail["paths"] for detail in candidates],
                              [[str(unit.relative_to(self.root))] for unit in stale])
        self.assertTrue(all(unit.exists() for unit in stale))
        result = self.cli("--exclude-docker", "--apply")
        self.assertFalse(result["errors"])
        self.assertTrue(all(not unit.exists() for unit in stale))
        self.assertTrue(all(unit.exists() for unit in protected))
        self.assertTrue(all(path.exists() for path in complete[-1]))

    def test_cli_defaults_to_aggressive_preview_and_supports_explicit_policies(self):
        groups = self.variants(self.target("target"))
        _, bulk = self.completed_run()
        with patch("disk_cleanup.executable") as docker:
            default = self.cli("--exclude-docker")
        docker.assert_not_called()
        self.assertTrue(default["deep"])
        self.assertEqual(default["status"], "preview")
        self.assertNotIn("docker", default)
        self.assertEqual(default["testOutputs"]["runs"], 1)
        self.assertGreater(default["reclaimableBytesEstimate"], 0)
        self.assertTrue(bulk.exists())
        self.assertTrue(all(path.exists() for group in groups for path in group))
        conservative = self.cli("--exclude-docker", "--conservative", "--apply")
        self.assertFalse(conservative["deep"])
        self.assertEqual(conservative["removedLogicalBytes"], 0)
        self.assertTrue(bulk.exists())
        self.assertEqual(self.cli("--exclude-docker", "--deep")["reclaimableBytesEstimate"],
                         default["reclaimableBytesEstimate"])
        with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as raised:
            self.cli("--deep", "--conservative")
        self.assertEqual(raised.exception.code, 2)

    def test_docker_cleanup_forwards_policy_and_skips_a_volume_in_use(self):
        docker_report = dict(status="applied", errors=[], logicalBytes=100,
                             reclaimableBytesEstimate=80, removedLogicalBytes=100)
        with patch("disk_cleanup.executable", return_value="docker"), patch("disk_cleanup.command") as command:
            command.side_effect = [
                CompletedProcess([], 0, "transmog-linux-target\ntransmog-sdk-linux-local\nunrelated\n"),
                CompletedProcess([], 0, "running-container\n"),
                CompletedProcess([], 0, ""),
                CompletedProcess([], 0, json.dumps(docker_report)),
            ]
            report = self.cli("--apply", "--conservative", "--include-release",
                              "--docker-image", "custom-tools")
        volumes = report["docker"]["volumes"]
        self.assertEqual(volumes["transmog-linux-target"], "busy")
        self.assertEqual(volumes["transmog-sdk-linux-local"], "selected")
        self.assertEqual(list(volumes.values()).count("missing"), 5)
        self.assertEqual(report["removedLogicalBytes"], 100)
        self.assertEqual(report["reclaimableBytesEstimate"], 80)
        arguments = command.call_args.args[0]
        self.assertIn("type=volume,source=transmog-sdk-linux-local,target=/cache/.local,volume-nocopy", arguments)
        self.assertFalse(any("transmog-linux-target" in value or "unrelated" in value for value in arguments))
        self.assertIn("--pull=never", arguments)
        self.assertIn("custom-tools", arguments)
        self.assertIn("apply=True, deep=False, include_release=True", arguments[-1])

    def test_docker_cleanup_does_not_create_missing_volumes(self):
        with patch("disk_cleanup.executable", return_value="docker"), patch("disk_cleanup.command") as command:
            command.return_value = CompletedProcess([], 0, "unrelated\n")
            result = self.cli()["docker"]
        command.assert_called_once()
        self.assertEqual(result["status"], "skipped")
        self.assertEqual(len(result["volumes"]), 7)
        self.assertEqual(set(result["volumes"].values()), {"missing"})
        self.assertEqual(result["reclaimableBytesEstimate"], 0)

    def test_unavailable_docker_does_not_stop_host_cleanup(self):
        groups = self.variants(self.target("target"))
        with patch("disk_cleanup.executable", return_value="docker"), patch("disk_cleanup.command") as command:
            command.return_value = CompletedProcess([], 1, "", "Cannot connect to the Docker daemon")
            report = self.cli("--apply")
        command.assert_called_once()
        self.assertFalse(report["errors"])
        self.assertEqual(report["docker"]["status"], "skipped")
        self.assertIn("Cannot connect", report["docker"]["reason"])
        self.assertFalse(groups[0][1].exists())
        self.assertTrue(groups[-1][1].exists())

    def test_independent_marker_is_not_a_target_triple_and_unmarked_layout_is_preserved(self):
        target = self.target("target")
        self.variants(target)
        independent = self.target("target/debugger-perf-baseline")
        self.variants(independent)
        cross = target / "x86_64-pc-windows-msvc"
        self.variants(cross)
        unknown = target / "user-data"
        unknown_groups = self.variants(unknown)
        self.assertIn(independent, build_cache.registered_targets(self.root))
        self.assertNotIn(unknown, build_cache.registered_targets(self.root))
        self.assertEqual(build_cache.related_profiles(target, self.root), [target / "debug", cross / "debug"])
        result = clean_disk(self.root, apply=True, deep=True)
        profiles = [row["profile"] for row in result["profiles"]]
        self.assertEqual(profiles.count(str((independent / "debug").relative_to(self.root))), 1)
        self.assertTrue(all(path.exists() for group in unknown_groups for path in group))

    def test_discovers_only_marked_crubit_revision_caches(self):
        parent = self.root / ".tools/crubit"
        cache = self.target(parent / "0123456789ab")
        other = self.target(parent / "unrelated")
        unmarked = parent / "abcdef012345"
        for directory in (cache, other, unmarked):
            self.variants(directory, "x86_64-pc-windows-msvc/release")
        targets = build_cache.registered_targets(self.root)
        self.assertIn(cache, targets)
        self.assertNotIn(other, targets)
        self.assertNotIn(unmarked, targets)

    def test_pins_and_active_leases_survive_deep_cleanup(self):
        target = self.target("target/debugger-qualification")
        groups = self.variants(target)
        run, bulk = self.completed_run()
        (target / build_cache.PIN).touch()
        (run / build_cache.PIN).touch()
        result = clean_disk(self.root, apply=True, deep=True)
        self.assertTrue(all(path.exists() for group in groups for path in group))
        self.assertTrue(bulk.exists())
        self.assertTrue(any(row["status"] == "pinned" for row in result["profiles"]))
        (target / build_cache.PIN).unlink()
        (run / build_cache.PIN).unlink()
        with build_cache.cargo_locks(target / "debug", self.root) as acquired, \
                build_cache.file_lock(run / test_run_cache.RUN_LOCK, self.root) as run_acquired:
            self.assertTrue(acquired and run_acquired)
            result = clean_disk(self.root, apply=True, deep=True)
            self.assertTrue(any(row["status"] == "busy" for row in result["profiles"]))
            self.assertTrue(bulk.exists())
            self.assertTrue(all(path.exists() for group in groups for path in group))

    def test_keep_release_opts_out_and_include_release_removes_every_variant(self):
        target = self.target("target")
        groups = self.variants(target, "release")
        self.cli("--keep-release", "--exclude-docker", "--apply")
        self.assertTrue(all(path.exists() for group in groups for path in group))
        result = clean_disk(self.root, apply=True, deep=True, include_release=True)
        self.assertFalse(result["errors"])
        self.assertTrue(all(not path.exists() for group in groups[:2] for path in group))
        self.assertTrue(all(not path.exists() for path in groups[2]))

    def test_cleanup_includes_test_light_and_release_by_default(self):
        target = self.target("target")
        tests = self.variants(target, "test-light")
        release = self.variants(target, "release")
        result = clean_disk(self.root, apply=True)
        self.assertFalse(result["errors"])
        self.assertTrue(all(not path.exists() for group in tests[:2] for path in group))
        self.assertTrue(all(path.exists() for path in tests[-1]))
        self.assertTrue(all(not path.exists() for group in release for path in group))

    def test_release_pins_cross_profile_locks_and_read_only_native_files(self):
        target = self.target("target")
        self.variants(target)
        profile = target / "x86_64-pc-windows-msvc/release"
        artifact = self.variants(profile.parent, "release")[0][1]
        pack = artifact.parent / "native.pack"
        pack.write_bytes(b"packed")
        pin = artifact.parent / build_cache.PIN
        pin.touch()
        self.assertEqual(clean_disk(self.root, apply=True)["profiles"][-1]["status"], "pinned")
        pin.unlink()
        with build_cache.cargo_locks(target / "debug", self.root):
            self.assertEqual(clean_disk(self.root, apply=True)["profiles"][-1]["status"], "busy")
        self.assertTrue(pack.exists())
        pack.chmod(0o444)
        binary = profile / "decode_stream"
        binary.touch()
        binary.with_suffix(".d").touch()
        (profile / "notes.txt").touch()
        result = clean_disk(self.root, apply=True, deep=False)
        self.assertFalse(result["errors"])
        self.assertFalse(pack.exists() or binary.exists())
        self.assertTrue((profile / "notes.txt").exists())

    def test_legacy_debug_requires_classic_fingerprints_and_inactivity(self):
        profile = self.target("target") / "debug"
        for name in ["deps", ".fingerprint/example-0123456789abcdef"]:
            (profile / name).mkdir(parents=True)
        library = profile / "deps/libexample.rlib"
        marker = profile / ".fingerprint/example-0123456789abcdef/lib-example"
        library.write_bytes(b"library")
        clean_disk(self.root, apply=True)
        self.assertTrue(library.exists())
        marker.touch()
        clean_disk(self.root, apply=True)
        self.assertTrue(library.exists())
        for path in [marker, library]:
            os.utime(path, (1, 1))
        clean_disk(self.root, apply=True, deep=False)
        self.assertTrue(library.exists())
        preview = clean_disk(self.root)
        self.assertEqual(preview["reclaimableBytesEstimate"], 7)
        self.assertTrue(library.exists())
        clean_disk(self.root, apply=True)
        self.assertFalse(library.exists() or marker.exists())

    def test_release_recovery_without_build_directory_and_unknown_layout(self):
        profile = self.target("target") / "release"
        self.variants(profile.parent, "release")
        with patch("build_cache.delete_staged", side_effect=PermissionError("in use")):
            failed = clean_disk(self.root, apply=True)
        self.assertTrue(failed["errors"])
        self.assertFalse((profile / "build").exists())
        retry = clean_disk(self.root, apply=True)
        self.assertFalse(retry["errors"])
        self.assertGreater(retry["profiles"][0]["recoveredTrashLogicalBytes"], 0)
        self.assertFalse(any((profile / ".transmog-cache-trash").iterdir()))
        (profile / "build").mkdir()
        unknown = profile / "build/private.txt"
        unknown.touch()
        clean_disk(self.root, apply=True)
        self.assertTrue(unknown.exists())

    def test_sdk_release_requires_matching_install_receipt_or_managed_assembly(self):
        host = self.root / ".local/sdk/x86_64-unknown-linux-gnu"
        receipt = host / "Release/install/share/transmog/build.json"
        receipt.parent.mkdir(parents=True)
        receipt.write_text('{"configuration":"Debug"}')
        managed = self.root / "sdk/managed/bin"
        for config in ("Release", "Debug"):
            directory = managed / config / "net10.0"
            directory.mkdir(parents=True)
            (directory / "Transmog.Sdk.dll").write_bytes(b"sdk")
        pin = managed / "Release" / build_cache.PIN
        pin.touch()
        self.assertEqual(clean_disk(self.root, apply=True)["removedLogicalBytes"], 0)
        pin.unlink()
        receipt.write_text(json.dumps({"configuration": "Release", "target": host.name}))
        self.assertEqual(clean_disk(self.root, apply=True, include_release=False)["removedLogicalBytes"], 0)
        self.assertGreater(clean_disk(self.root)["reclaimableBytesEstimate"], 3)
        self.assertTrue(receipt.exists())
        self.assertFalse(clean_disk(self.root, apply=True)["errors"])
        self.assertFalse((host / "Release").exists() or (managed / "Release").exists())
        self.assertTrue((managed / "Debug/net10.0/Transmog.Sdk.dll").exists())

    def test_review_cleanup_preserves_reports_pins_and_unrelated_files(self):
        parent = self.root / "artifacts/release-review-0.1.35-final/signed-assets"
        parent.mkdir(parents=True)
        remove = ["immutable-123.zip", "Transmog_0.1.35_x64-setup.exe",
                  "pipeline-stages/x64/Package/target/release/transmog.exe"]
        keep = ["signature-report.json", "stderr.log", "personal.zip", "unrelated.exe", "screen.png"]
        for name in remove + keep:
            (parent / name).parent.mkdir(parents=True, exist_ok=True)
            (parent / name).write_bytes(b"x")
        pin = parent / "pipeline-stages" / build_cache.PIN
        pin.touch()
        self.assertEqual(clean_disk(self.root, apply=True)["removedLogicalBytes"], 0)
        pin.unlink()
        self.assertEqual(clean_disk(self.root, apply=True, include_release=False)["removedLogicalBytes"], 0)
        self.assertEqual(clean_disk(self.root)["reclaimableBytesEstimate"], len(remove))
        self.assertTrue(all((parent / name).exists() for name in remove))
        self.assertEqual(clean_disk(self.root, apply=True)["removedLogicalBytes"], len(remove))
        self.assertTrue(all((parent / name).exists() for name in keep))
        self.assertTrue(all(not (parent / name).exists() for name in remove))
        self.assertEqual(clean_disk(self.root, apply=True)["removedLogicalBytes"], 0)

    def test_containing_target_pin_protects_discovered_and_explicit_experiments(self):
        target = self.target("target/debugger-qualification")
        groups = self.variants(target)
        (self.root / "target" / build_cache.PIN).touch()
        result = clean_disk(self.root, apply=True, deep=True)
        self.assertTrue(any(row["status"] == "pinned" for row in result["profiles"]))
        self.assertEqual(build_cache.maintain(self.root, target, apply=True, keep=1,
                                            min_age_hours=0)["status"], "pinned")
        self.assertTrue(all(path.exists() for group in groups for path in group))


if __name__ == "__main__":
    unittest.main()
