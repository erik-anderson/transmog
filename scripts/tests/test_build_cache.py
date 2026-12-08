"""Cache retention, path/lock safety, and real Cargo rebuild regressions."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import tomllib
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import build_cache
from repo_tools import ROOT, command, development_environment, executable


class CacheTests(unittest.TestCase):
    def setUp(self):
        self.owner = tempfile.TemporaryDirectory()
        self.addCleanup(self.owner.cleanup)
        # Hosted Windows TEMP may use an 8.3 alias such as RUNNER~1.
        # Use the same canonical owner spelling as the cache containment guard.
        self.root = Path(self.owner.name).resolve()
        self.profile = self.root / "target/debug"
        (self.profile / "build").mkdir(parents=True)
        self.now = time.time()

    def variant(self, number, *, age=3, kind="lib-example", package="example"):
        digest = f"{number:016x}"
        unit = self.profile / "build" / package / digest
        fingerprint = unit / "fingerprint"
        fingerprint.mkdir(parents=True)
        output = unit / "out"
        output.mkdir()
        metadata = fingerprint / (kind + ".json")
        metadata.write_text(json.dumps({"rustc": 1, "target": 1, "profile": 1, "deps": []}))
        (fingerprint / kind).write_text(number.to_bytes(8, "little").hex())
        outputs = [output / f"{prefix}example-{digest}{suffix}"
                   for prefix, suffix in [("lib", ".rlib"), ("", ".pdb"), ("", ".d")]]
        for path in outputs:
            path.write_bytes(b"cache")
        for path in [*fingerprint.iterdir(), *outputs]:
            timestamp = self.now - age * build_cache.DAY + number
            os.utime(path, (timestamp, timestamp))
        return fingerprint, outputs

    def maintain(self, **kwargs):
        return build_cache.maintain(self.root, min_free_gib=0, now=self.now, **kwargs)

    def test_preview_and_retention_remove_complete_old_groups_only(self):
        entries = [self.variant(i) for i in range(5)]
        unrelated = self.profile / "build/orphan/1111111111111111/out/orphan.pdb"
        unrelated.parent.mkdir(parents=True)
        unrelated.write_bytes(b"unpaired")
        release = self.root / "target/release/user-output.txt"
        release.parent.mkdir()
        release.write_text("retained")
        preview = self.maintain()
        self.assertEqual(preview["variants"], 2)
        self.assertTrue(all(path.exists() for fp, files in entries for path in [fp, *files]))
        result = self.maintain(apply=True)
        self.assertEqual(result["variants"], 2)
        self.assertFalse(result["errors"])
        self.assertTrue(all(not p.exists() for fp, files in entries[:2] for p in [fp, *files]))
        self.assertTrue(all(p.exists() for fp, files in entries[2:] for p in [fp, *files]))
        self.assertTrue(unrelated.exists())
        self.assertEqual(release.read_text(), "retained")

    def test_recent_variants_daily_cadence_and_emergency_space(self):
        for number in range(5):
            self.variant(number, age=0.5)
        self.assertEqual(self.maintain(apply=True, daily=True)["variants"], 0)
        self.assertEqual(self.maintain(apply=True, daily=True)["status"], "recent")
        with patch.object(build_cache.shutil, "disk_usage", return_value=type("Disk", (), {"free": 0})()):
            result = build_cache.maintain(self.root, apply=True, daily=True, now=self.now)
        self.assertEqual(result["variants"], 2)

    def test_metadata_only_checks_do_not_displace_linked_builds(self):
        linked = [self.variant(i) for i in range(5)]
        for number in range(5, 8):
            fingerprint, outputs = self.variant(number)
            for path in outputs[:2]:
                path.unlink()
            (fingerprint.parent / "out" / f"libexample-{number:016x}.rmeta").write_bytes(b"metadata")
        result = self.maintain(apply=True)
        self.assertEqual(result["variants"], 2)
        self.assertTrue(all(p.exists() for fp, files in linked[2:] for p in [fp, *files]))

    def test_locked_profile_is_skipped_without_advancing_daily_stamp(self):
        for number in range(5):
            self.variant(number)
        with build_cache.cargo_locks(self.profile, self.root) as acquired:
            self.assertTrue(acquired)
            self.assertEqual(self.maintain(apply=True, daily=True)["status"], "busy")
        self.assertFalse((self.profile / ".transmog-cache-maintenance.json").exists())

    def test_daily_command_detection_and_explicit_opt_out(self):
        self.assertTrue(build_cache.is_build_command(["+stable", "--offline", "--locked", "build"]))
        self.assertTrue(build_cache.is_build_command(["--color", "never", "check"]))
        self.assertFalse(build_cache.is_build_command(["metadata", "--no-deps"]))
        self.assertFalse(build_cache.is_build_command(["fmt"]))
        with patch.object(build_cache, "maintain") as maintain:
            build_cache.automatic({"TRANSMOG_BUILD_CACHE_TRIM": "0"}, root=self.root)
            build_cache.automatic({"CI": "true"}, root=self.root)
            build_cache.automatic({}, root=self.root, arguments=["build", "--target-dir", "elsewhere"])
            maintain.assert_not_called()

    def test_failed_atomic_move_leaves_artifacts_and_fingerprint_intact(self):
        entries = [self.variant(i) for i in range(5)]
        rename = Path.rename
        def refuse_unit(path, destination):
            if path.parent.name == "example" and path.parent.parent.name == "build":
                raise PermissionError("fixture loaded unit")
            return rename(path, destination)
        with patch.object(Path, "rename", refuse_unit):
            result = self.maintain(apply=True)
        self.assertTrue(result["errors"])
        self.assertTrue(all(path.exists() for fp, files in entries for path in [fp, *files]))

    def test_unknown_sidecars_keep_the_entire_group(self):
        for number in range(5):
            fp, _ = self.variant(number)
            (fp.parent / "out" / f"example-{number:016x}.unknown").write_bytes(b"unknown")
        self.assertEqual(self.maintain(apply=True)["variants"], 0)

    def test_codegen_objects_trim_with_their_complete_variant(self):
        entries = [self.variant(i) for i in range(5)]
        suffixes = (".012abc.0def.rcgu.o", ".example.123abc-cgu.00.rcgu.o")
        objects = []
        for number in range(5):
            files = [entries[number][0].parent / "out" / f"example-{number:016x}{suffix}" for suffix in suffixes]
            for file in files:
                file.write_bytes(b"compiler object")
                timestamp = self.now - 3 * build_cache.DAY + number
                os.utime(file, (timestamp, timestamp))
            objects.append(files)
        # An object without a matching fingerprint remains outside the plan.
        orphan = self.profile / "build/orphan/ffffffffffffffff/out/example.012abc.0def.rcgu.o"
        orphan.parent.mkdir(parents=True)
        orphan.write_bytes(b"unowned compiler object")
        preview = self.maintain()
        self.assertEqual(preview["variants"], 2)
        planned = {path for group in preview["candidates"] for path in group}
        self.assertTrue(all(str(fp.parent.relative_to(self.root)) in planned for fp, _ in entries[:2]))
        self.assertTrue(all(p.exists() for group in objects for p in group))
        result = self.maintain(apply=True)
        self.assertFalse(result["errors"])
        self.assertEqual(result["variants"], 2)
        for number, (fingerprint, files) in enumerate(entries):
            self.assertTrue(all(p.exists() == (number >= 2) for p in [fingerprint, *files, *objects[number]]))
        self.assertTrue(orphan.exists())

    def test_unknown_sidecar_still_protects_a_variant_with_codegen_objects(self):
        for number in range(5):
            fp, _ = self.variant(number)
            stem = f"example-{number:016x}.012abc.0def.rcgu.o"
            (fp.parent / "out" / stem).write_bytes(b"compiler object")
            (fp.parent / "out" / (stem + ".backup")).write_bytes(b"unknown")
        self.assertEqual(self.maintain(apply=True)["variants"], 0)

    def test_incremental_retention_keeps_recent_variants(self):
        self.variant(1)
        incremental = self.profile / "incremental"
        incremental.mkdir()
        entries = []
        for number in range(5):
            directory = incremental / f"example-{number}abc"
            directory.mkdir()
            (directory / "cache.bin").write_bytes(b"incremental")
            timestamp = self.now - 3 * build_cache.DAY + number
            os.utime(directory / "cache.bin", (timestamp, timestamp))
            os.utime(directory, (timestamp, timestamp))
            entries.append(directory)
        result = self.maintain(apply=True)
        self.assertEqual(result["variants"], 2)
        self.assertFalse(any(directory.exists() for directory in entries[:2]))
        self.assertTrue(all(directory.exists() for directory in entries[2:]))

    def test_external_targets_and_links_are_rejected(self):
        with self.assertRaises(ValueError):
            build_cache.maintain(self.root, self.root.parent / "outside")
        external = self.root / "outside"
        external.mkdir()
        link = self.profile / "build/link"
        try:
            link.symlink_to(external / "missing")
        except OSError:
            if os.name != "nt":
                raise
            result = subprocess.run(["cmd.exe", "/d", "/c", "mklink", "/J", str(link), str(external)],
                                    capture_output=True, text=True)
            if result.returncode and "Access is denied" in result.stderr:
                self.skipTest("Windows sandbox does not permit symlinks or junctions")
            self.assertEqual(result.returncode, 0, result.stderr)
        with self.assertRaises(ValueError):
            build_cache.checked(link, self.root)
        with self.assertRaises(ValueError):
            build_cache.tree_files(self.profile / "build", self.root)

    def test_parent_traversal_is_rejected_before_cache_mutation(self):
        entries = [self.variant(i) for i in range(5)]
        nested_root = self.root / "repo"
        nested_root.mkdir()
        targets = (nested_root / ".." / "target", nested_root / ".." / "repo" / ".." / "target")
        for target in targets:
            # The fixture stays inside this test's temporary owner even though
            # it resolves outside the repository passed to maintenance.
            self.assertTrue(target.resolve().is_relative_to(self.root))
            with self.subTest(target=target), self.assertRaises(ValueError):
                build_cache.maintain(nested_root, target, apply=True, min_age_hours=0, min_free_gib=0)
        with self.assertRaises(ValueError):
            build_cache.maintain(self.root, self.root / "target" / ".." / "target", apply=True)
        self.assertTrue(all(p.exists() for fp, files in entries for p in [fp, *files]))
        self.assertFalse(any((self.profile / name).exists() for name in build_cache.LOCKS))
        self.assertFalse((self.profile / ".transmog-cache-maintenance.json").exists())

    def test_automatic_cleanup_preserves_parent_shared_target(self):
        entries = [self.variant(i) for i in range(5)]
        nested_root = self.root / "repo"
        nested_root.mkdir()
        for target in ("../target", str(nested_root / ".." / "target")):
            with self.subTest(target=target):
                build_cache.automatic({"CARGO_TARGET_DIR": target}, root=nested_root, arguments=["build"])
                self.assertTrue(all(p.exists() for fp, files in entries for p in [fp, *files]))
        self.assertFalse(any((self.profile / name).exists() for name in build_cache.LOCKS))
        self.assertFalse((self.profile / ".transmog-cache-maintenance.json").exists())

    def test_malformed_fingerprints_preserve_artifacts_and_allow_other_cleanup(self):
        values = (None, 0, True, [], ["rustc", "target", "profile", "deps"],
                  "rustc target profile deps", {}, {"rustc": 1})
        payloads = [*map(json.dumps, values), "{broken", "[" * 2000 + "0" + "]" * 2000]
        malformed = []
        for number, payload in enumerate(payloads):
            fingerprint, files = self.variant(number, package="invalid")
            metadata = fingerprint / "lib-example.json"
            metadata.write_text(payload)
            old = self.now - 3 * build_cache.DAY + number
            os.utime(metadata, (old, old))
            malformed.extend([fingerprint, *files])
        valid = [self.variant(i, package="valid") for i in range(100, 105)]
        result = self.maintain(apply=True)
        self.assertEqual(result["variants"], 2)
        self.assertFalse(result["errors"])
        self.assertTrue(all(p.exists() for p in malformed))
        self.assertTrue(all(not p.exists() for fp, files in valid[:2] for p in [fp, *files]))
        self.assertTrue(all(p.exists() for fp, files in valid[2:] for p in [fp, *files]))


    def test_incremental_purge_preserves_artifacts_and_pins(self):
        fingerprint, files = self.variant(1)
        incremental = self.profile / "incremental"
        entries = []
        for name in ("example-1abc", "example-2abc", "unrecognized.layout"):
            directory = incremental / name
            directory.mkdir(parents=True)
            (directory / "cache").write_bytes(b"incremental")
            entries.append(directory)
        (entries[1] / build_cache.PIN).touch()
        preview = self.maintain(purge_incremental=True)
        self.assertEqual(preview["variants"], 1)
        self.assertTrue(entries[0].exists())
        with build_cache.cargo_locks(self.profile, self.root):
            self.assertEqual(self.maintain(apply=True, purge_incremental=True)["status"], "busy")
        result = self.maintain(apply=True, purge_incremental=True)
        self.assertFalse(result["errors"])
        self.assertFalse(entries[0].exists())
        self.assertTrue(all(p.exists() for p in [fingerprint, *files, *entries[1:]]))

    def script_unit(self, number, *, age, stem="build-script-build-script-build", deps=()):
        build = self.profile / "build/native" / f"{number:016x}"
        directory = build / "fingerprint"
        directory.mkdir(parents=True)
        data = {"rustc": 1, "target": 1, "profile": 1,
                "deps": [[0, "build_script_build", False, dep] for dep in deps]}
        (directory / (stem + ".json")).write_text(json.dumps(data))
        (directory / stem).write_text(number.to_bytes(8, "little").hex())
        (build / "out").mkdir()
        (build / "out/native.lib").write_bytes(b"native output")
        for file in build_cache.tree_files(build, self.root):
            os.utime(file, (self.now - age * build_cache.DAY, self.now - age * build_cache.DAY))
        return directory, build

    def test_build_script_pruning_retains_the_dependency_closure(self):
        units = []
        for compile_id, age in ((1, 5), (3, 4), (5, 3)):
            units.append(self.script_unit(compile_id, age=age))
            units.append(self.script_unit(compile_id + 1, age=age,
                         stem="run-build-script-build-script-build", deps=[compile_id]))
        fp, files = self.variant(100)
        (fp / "lib-example").write_text((100).to_bytes(8, "little").hex())
        metadata = fp / "lib-example.json"
        data = json.loads(metadata.read_text())
        data["deps"] = [[0, "build_script_build", False, 2]]
        metadata.write_text(json.dumps(data))
        result = self.maintain(apply=True, keep=1, build_scripts=True)
        self.assertFalse(result["errors"])
        self.assertTrue(all(p.exists() for pair in [*units[:2], *units[4:]] for p in pair))
        self.assertTrue(all(not p.exists() for pair in units[2:4] for p in pair))
        self.assertTrue(any(row["reason"] == "retained dependency" for row in result["retained"]))

    def test_incomplete_graph_disables_native_pruning(self):
        units = [self.script_unit(i, age=3) for i in range(1, 4)]
        bad = self.profile / "build/unknown/000000000000000a/fingerprint"
        bad.mkdir(parents=True)
        (bad / "unknown.json").write_text("null")
        result = self.maintain(apply=True, keep=1, build_scripts=True)
        self.assertTrue(all(p.exists() for pair in units for p in pair))
        self.assertTrue(any(row["reason"] == "incomplete fingerprint graph" for row in result["retained"]))

    def test_incomplete_graph_does_not_walk_native_output_trees(self):
        self.script_unit(1, age=3)
        self.script_unit(2, age=3)
        bad = self.profile / "build/unknown/000000000000000a/fingerprint"
        bad.mkdir(parents=True)
        (bad / "unknown.json").write_text("null")
        original = build_cache.tree_files
        def scan(path, root):
            self.assertNotEqual(path.parent.name, "native", "An incomplete graph must skip native tree scans")
            return original(path, root)
        with patch.object(build_cache, "tree_files", side_effect=scan):
            result = self.maintain(build_scripts=True)
        self.assertFalse(result["errors"])
        self.assertTrue(any(row["reason"] == "incomplete fingerprint graph" for row in result["retained"]))

    def test_hardlink_accounting_distinguishes_external_links(self):
        first = self.profile / "one"
        second = self.profile / "two"
        outside = self.root / "external-link"
        first.write_bytes(b"12345")
        os.link(first, second)
        os.link(first, outside)
        self.assertEqual(build_cache.measure([first, second], self.root),
                         {"logicalBytes": 10, "uniqueBytes": 5, "reclaimableBytesEstimate": 0})
        self.assertEqual(build_cache.measure([first, second, outside], self.root)["reclaimableBytesEstimate"], 5)

    def test_successful_cache_hits_protect_old_fingerprints_without_touching_artifacts(self):
        import cargo_cache_usage
        entries = [self.variant(i) for i in range(5)]
        fp, files = entries[0]
        digest = fp / "lib-example"
        digest.write_text((1).to_bytes(8, "little").hex())
        old = self.now - 3 * build_cache.DAY
        os.utime(digest, (old, old))
        mtime = files[0].stat().st_mtime
        cargo_cache_usage.record(self.root, [{"reason": "compiler-artifact", "filenames": [str(files[0])], "fresh": True}])
        result = self.maintain(apply=True, keep=1)
        self.assertTrue(all(p.exists() for p in [fp, *files]))
        self.assertEqual(files[0].stat().st_mtime, mtime)
        self.assertEqual(result["variants"], 4)

    def test_cross_target_profiles_share_locks_and_root_pins(self):
        for number in range(5):
            self.variant(number)
        cross = self.root / "target/x86_64-pc-windows-msvc/debug"
        (cross / "build").mkdir(parents=True)
        with build_cache.cargo_locks(cross, self.root):
            self.assertEqual(self.maintain(apply=True)["status"], "busy")
        (self.root / "target" / build_cache.PIN).touch()
        self.assertEqual(self.maintain(apply=True)["status"], "pinned")


class UnitLayoutTests(unittest.TestCase):
    setUp = CacheTests.setUp
    maintain = CacheTests.maintain

    def unit(self, number, *, stem="lib-example", deps=(), age=3, metadata=False, package="example"):
        unit = self.profile / "build" / package / f"{number:016x}"
        fp, output = unit / "fingerprint", unit / "out"
        fp.mkdir(parents=True)
        output.mkdir()
        data = {"rustc": 1, "target": 1, "profile": 1,
                "deps": [[0, "example", False, dep] for dep in deps]}
        (fp / (stem + ".json")).write_text(json.dumps(data))
        (fp / stem).write_text(number.to_bytes(8, "little").hex())
        (output / ("libexample.rmeta" if metadata else "libexample.rlib")).write_bytes(b"cache")
        for file in build_cache.tree_files(unit, self.root):
            stamp = self.now - age * build_cache.DAY + number
            os.utime(file, (stamp, stamp))
        return unit

    def test_per_unit_profile_discovery_and_retention(self):
        units = [self.unit(i) for i in range(1, 4)]
        preview = self.maintain(keep=1)
        self.assertEqual(preview["variants"], 2)
        self.assertTrue(all(unit.exists() for unit in units))
        result = self.maintain(apply=True, keep=1)
        self.assertFalse(result["errors"])
        self.assertTrue(all(not path.exists() for path in units[:2]))
        self.assertTrue(units[2].exists())
        self.assertEqual(build_cache.related_profiles(self.root / "target", self.root), [self.profile])
        self.assertEqual(self.maintain()["status"], "preview")

    def test_metadata_pins_unknown_outputs_and_successful_hits(self):
        import cargo_cache_usage
        units = [self.unit(i) for i in range(1, 7)]
        metadata = [self.unit(i, metadata=True, age=0) for i in range(7, 10)]
        (units[1] / "out" / build_cache.PIN).touch()
        unknown = units[2] / "out/unknown.sidecar"
        unknown.write_bytes(b"retain")
        binary = self.profile / "libexample.rlib"
        os.link(units[0] / "out/libexample.rlib", binary)
        cargo_cache_usage.record(self.root, [{"reason": "compiler-artifact", "filenames": [str(binary)]}])
        # Also exercise direct per-unit filenames and build-script out_dir.
        cargo_cache_usage.record(self.root, [
            {"reason": "compiler-artifact", "filenames": [str(units[0] / "out/libexample.rlib")]},
            {"reason": "build-script-executed", "out_dir": str(units[0] / "out")}])
        result = self.maintain(apply=True, keep=1)
        self.assertFalse(result["errors"])
        self.assertTrue(all(unit.exists() for unit in [*units[:3], *metadata]))
        self.assertTrue(all(not unit.exists() for unit in units[3:]))
        self.assertEqual(len(build_cache.successful_uses(self.profile, self.root)), 1)

    def test_pinned_metadata_does_not_displace_compiled_variants(self):
        compiled = [self.unit(i) for i in (1, 2)]
        metadata = self.unit(3, metadata=True, age=0)
        (metadata / "out" / build_cache.PIN).touch()
        result = self.maintain(apply=True, keep=1, min_age_hours=0)
        self.assertFalse(result["errors"])
        self.assertEqual(result["variants"], 1)
        self.assertFalse(compiled[0].exists())
        self.assertTrue(compiled[1].exists())
        self.assertTrue(metadata.exists())

    def test_native_units_follow_retained_dependency_graph(self):
        scripts = []
        for number in (1, 3, 5):
            scripts.append(self.unit(number, stem="build-script-build-script-build"))
            scripts.append(self.unit(number + 1, stem="run-build-script-build-script-build", deps=[number]))
        artifact = self.unit(100, deps=[2])
        result = self.maintain(apply=True, keep=1, min_age_hours=0, build_scripts=True)
        self.assertFalse(result["errors"])
        self.assertTrue(artifact.exists())
        self.assertTrue(all(p.exists() for p in [*scripts[:2], *scripts[4:]]))
        self.assertTrue(all(not p.exists() for p in scripts[2:4]))

    def test_unknown_fingerprint_disables_native_pruning(self):
        scripts = [self.unit(i, stem="build-script-build-script-build") for i in range(1, 4)]
        (self.profile / "build/example/000000000000ffff").mkdir()
        result = self.maintain(apply=True, keep=1, min_age_hours=0, build_scripts=True)
        self.assertTrue(all(p.exists() for p in scripts))
        self.assertTrue(any(row["reason"] == "incomplete fingerprint graph" for row in result["retained"]))

    def test_native_graph_accepts_cargo_placeholders_and_retains_truncated_dependencies(self):
        stem = "run-build-script-build-script-build"
        retained, stale, recent = [self.unit(i, stem=stem, package="native") for i in (1, 2, 3)]
        truncated = self.unit(4, stem=stem, deps=[1], package="truncated")
        (truncated / "fingerprint" / stem).write_bytes(b"")
        scaffold = self.profile / "build/scaffold/0000000000000001/out"
        scaffold.mkdir(parents=True)
        stopped = self.profile / "build/stopped/0000000000000002"
        (stopped / "fingerprint").mkdir(parents=True)
        (stopped / "out").mkdir()
        (stopped / "fingerprint/invoked.timestamp").write_bytes(build_cache.CARGO_INVOCATION_STAMP)
        (stopped / "out/stopped-0000000000000002.d").touch()
        stopped_script = self.profile / "build/stopped/0000000000000003"
        for name in ("fingerprint", "out", "run"):
            (stopped_script / name).mkdir(parents=True)
        (stopped_script / "run/invoked.timestamp").write_bytes(build_cache.CARGO_INVOCATION_STAMP)
        lock_sidecar = self.profile / "build/v8.fslock"
        lock_sidecar.write_text("fixture lease")

        result = self.maintain(apply=True, keep=1, min_age_hours=0, build_scripts=True)
        self.assertFalse(result["errors"])
        self.assertFalse(stale.exists())
        self.assertTrue(all(path.exists() for path in (retained, recent, truncated, scaffold, stopped, stopped_script)))
        self.assertEqual(lock_sidecar.read_text(), "fixture lease")

    def test_empty_fingerprint_with_unknown_output_blocks_native_pruning(self):
        stale, recent = [self.unit(i, stem="run-build-script-build-script-build") for i in (1, 2)]
        unit = self.profile / "build/unknown/0000000000000003"
        (unit / "fingerprint").mkdir(parents=True)
        (unit / "out").mkdir()
        (unit / "out/unknown.lib").touch()
        result = self.maintain(apply=True, keep=1, min_age_hours=0, build_scripts=True)
        self.assertTrue(any(row["reason"] == "incomplete fingerprint graph" for row in result["retained"]))
        self.assertTrue(all(path.exists() for path in (stale, recent, unit)))

    def test_build_and_package_parent_pins_protect_nested_units(self):
        units = [self.unit(i) for i in range(1, 4)]
        units += [self.unit(i, stem="build-script-build-script-build") for i in range(4, 7)]
        for scope in (self.profile / "build", self.profile / "build/example"):
            with self.subTest(scope=scope):
                pin = scope / build_cache.PIN
                pin.touch()
                for apply in (False, True):
                    result = self.maintain(apply=apply, keep=1, min_age_hours=0, build_scripts=True)
                    self.assertFalse(result["errors"])
                    self.assertEqual(result["variants"], 0)
                    self.assertTrue(all(unit.exists() for unit in units))
                pin.unlink()

    def test_cross_target_parent_pin_protects_the_whole_profile(self):
        self.profile = self.root / "target/x86_64-pc-windows-msvc/debug"
        units = [self.unit(i) for i in range(1, 4)]
        (self.profile.parent / build_cache.PIN).touch()
        result = self.maintain(apply=True, keep=1, min_age_hours=0, target_triple="x86_64-pc-windows-msvc")
        self.assertEqual(result["status"], "pinned")
        self.assertTrue(all(unit.exists() for unit in units))

    def test_explicit_triple_locks_a_same_named_independent_cache(self):
        triple = "x86_64-pc-windows-msvc"
        independent = self.root / "target" / triple
        self.profile = independent / "test-light"
        units = [self.unit(i) for i in (1, 2)]
        (independent / "CACHEDIR.TAG").write_bytes(b"Signature: 8a477f597d28d172789f06886806bc55\n")
        (independent / ".rustc_info.json").write_text("{}")

        with build_cache.cargo_locks(self.profile, self.root) as acquired:
            self.assertTrue(acquired)
            result = self.maintain(apply=True, keep=1, min_age_hours=0, target_triple=triple,
                                   profile_name="test-light")
        self.assertEqual(result["status"], "busy")
        self.assertTrue(all(unit.exists() for unit in units))

    def test_package_pin_does_not_disable_other_packages_native_cleanup(self):
        protected = [self.unit(i, stem="build-script-build-script-build") for i in range(1, 4)]
        others = [self.unit(i, stem="build-script-build-script-build", package="other") for i in range(4, 7)]
        (protected[0].parent / build_cache.PIN).touch()
        result = self.maintain(apply=True, keep=1, min_age_hours=0, build_scripts=True)
        self.assertFalse(result["errors"])
        self.assertEqual(result["variants"], 2)
        self.assertTrue(all(unit.exists() for unit in [*protected, others[2]]))
        self.assertTrue(all(not unit.exists() for unit in others[:2]))

    def test_nested_native_output_pins_protect_the_complete_unit(self):
        units = [self.unit(i, stem="build-script-build-script-build") for i in range(1, 4)]
        pin = units[0] / "out/cmake" / build_cache.PIN
        pin.parent.mkdir()
        pin.touch()
        old = self.now - 4 * build_cache.DAY
        os.utime(pin, (old, old))
        result = self.maintain(apply=True, keep=1, min_age_hours=0, build_scripts=True)
        self.assertFalse(result["errors"])
        self.assertEqual(result["variants"], 1)
        self.assertTrue(units[0].exists())
        self.assertFalse(units[1].exists())
        self.assertTrue(units[2].exists())

    def test_incomplete_units_do_not_displace_complete_units(self):
        complete = [self.unit(i) for i in (1, 2)]
        unit = self.unit(3)
        for file in (unit / "out").iterdir():
            file.unlink()
        (unit / "out").rmdir()
        result = self.maintain(apply=True, keep=1, min_age_hours=0)
        self.assertFalse(result["errors"])
        self.assertEqual(result["variants"], 1)
        self.assertTrue(unit.exists())
        self.assertFalse(complete[0].exists())
        self.assertTrue(complete[1].exists())

    def test_stale_compiled_variant_can_contain_rustc_scratch_directories(self):
        older, unknown, recent = [self.unit(i) for i in (1, 2, 3)]
        for unit, contents in ((older, "symbols.o"), (unknown, "notes.txt")):
            scratch = unit / "out/rustcAb12cd"
            scratch.mkdir()
            file = scratch / contents
            file.write_bytes(b"compiler output")
            os.utime(file, (self.now - 3 * build_cache.DAY, self.now - 3 * build_cache.DAY))
        (older / "out/rmetaAb12cd").mkdir()
        result = self.maintain(apply=True, keep=1, min_age_hours=0)
        self.assertFalse(result["errors"])
        self.assertEqual(result["variants"], 1)
        self.assertFalse(older.exists())
        self.assertTrue(unknown.exists())
        self.assertTrue(recent.exists())

    def test_failed_rebuilds_do_not_displace_a_successful_variant(self):
        good = self.unit(1, age=4)
        stale, recent = self.unit(2, age=2), self.unit(3, age=0.5)
        for unit, age in ((stale, 2), (recent, 0.5)):
            fingerprint = unit / "fingerprint"
            (fingerprint / "lib-example").write_bytes(b"")
            (fingerprint / "invoked.timestamp").write_bytes(build_cache.CARGO_INVOCATION_STAMP)
            for name in ("dep-lib-example", "output-lib-example"):
                (fingerprint / name).write_text("fixture")
            output = unit / "out"
            (output / "libexample.rlib").rename(output / f"libexample-{unit.name}.rlib")
            timestamp = self.now - age * build_cache.DAY
            for path in [*build_cache.tree_files(unit, self.root), unit, fingerprint, output]:
                os.utime(path, (timestamp, timestamp))

        self.assertEqual(self.maintain(keep=1, min_age_hours=0)["candidates"], [])
        result = self.maintain(apply=True, keep=1, min_age_hours=0, purge_interrupted=True)
        self.assertFalse(result["errors"])
        self.assertEqual([row["category"] for row in result["details"]], ["interrupted build"])
        self.assertFalse(stale.exists())
        self.assertTrue(good.exists())
        self.assertTrue(recent.exists())

    def test_failed_removal_does_not_block_independent_units(self):
        blocked = self.unit(1)
        other = self.unit(2, package="other")
        self.unit(3)
        self.unit(4, package="other")
        native = [self.unit(i, stem="run-build-script-build-script-build", package="native")
                  for i in (5, 6)]
        remove = build_cache.remove_variant

        def refuse_one(paths, profile, root):
            if paths == [blocked]:
                raise PermissionError("fixture loaded unit")
            return remove(paths, profile, root)

        with patch.object(build_cache, "remove_variant", side_effect=refuse_one):
            result = self.maintain(apply=True, keep=1, min_age_hours=0, build_scripts=True)
        self.assertEqual(result["errors"], ["fixture loaded unit"])
        self.assertTrue(blocked.exists())
        self.assertFalse(other.exists())
        self.assertTrue(all(unit.exists() for unit in native))

    def test_failed_native_removal_keeps_its_dependencies(self):
        dependency = self.unit(1, stem="build-script-build-script-build")
        consumer = self.unit(2, stem="run-build-script-build-script-build", deps=[1])
        self.unit(3, stem="build-script-build-script-build")
        self.unit(4, stem="run-build-script-build-script-build", deps=[3])
        remove = build_cache.remove_variant

        def refuse_consumer(paths, profile, root):
            if paths == [consumer]:
                raise PermissionError("fixture loaded consumer")
            return remove(paths, profile, root)

        with patch.object(build_cache, "remove_variant", side_effect=refuse_consumer):
            result = self.maintain(apply=True, keep=1, min_age_hours=0, build_scripts=True)
        self.assertEqual(result["errors"], ["fixture loaded consumer"])
        self.assertTrue(consumer.exists())
        self.assertTrue(dependency.exists())

    def test_ambiguous_native_dependency_cycle_does_not_block_independent_cleanup(self):
        cyclic = [self.unit(1, stem="build-script-build-script-build", deps=[2]),
                  self.unit(2, stem="run-build-script-build-script-build", deps=[1])]
        removable = self.unit(3, stem="build-script-build-script-build", package="other")
        self.unit(4, stem="build-script-build-script-build")
        self.unit(5, stem="run-build-script-build-script-build")
        self.unit(6, stem="build-script-build-script-build", package="other")

        result = self.maintain(apply=True, keep=1, min_age_hours=0, build_scripts=True)
        self.assertFalse(result["errors"])
        self.assertFalse(removable.exists())
        self.assertTrue(all(unit.exists() for unit in cyclic))
        self.assertEqual(sum(row["reason"] == "unresolved native dependency order"
                             for row in result["retained"]), 2)

    def test_unreadable_unit_does_not_stop_cleanup_of_other_units(self):
        older, newest = self.unit(1), self.unit(2)
        unsupported = self.unit(3, package="unsupported")
        checked = build_cache.checked

        def reject_link(path, root):
            if path == unsupported:
                raise ValueError("fixture reparse point")
            return checked(path, root)

        with patch.object(build_cache, "checked", side_effect=reject_link):
            result = self.maintain(apply=True, keep=1, min_age_hours=0, build_scripts=True)
        self.assertFalse(result["errors"])
        self.assertFalse(older.exists())
        self.assertTrue(newest.exists())
        self.assertTrue(unsupported.exists())
        self.assertTrue(any(row["reason"] == "incomplete fingerprint graph" for row in result["retained"]))

    def test_package_names_may_end_in_hex(self):
        units = [self.unit(i, package="example-0123456789abcdef") for i in range(1, 4)]
        result = self.maintain(apply=True, keep=1, min_age_hours=0)
        self.assertFalse(result["errors"])
        self.assertEqual(result["variants"], 2)
        self.assertTrue(all(not unit.exists() for unit in units[:2]))
        self.assertTrue(units[2].exists())

def cargo_environment():
    # Temporary crates sit outside the repository's rustup override. Always
    # qualify the pinned compiler, rather than the developer's default stable.
    env = development_environment()
    pin = tomllib.loads((ROOT / "rust-toolchain.toml").read_text(encoding="utf-8"))
    env["RUSTUP_TOOLCHAIN"] = pin["toolchain"]["channel"]
    return env


class CargoAcceptance(unittest.TestCase):
    def test_example_cache_hits_protect_the_exact_used_variant(self):
        import cargo_cache_usage
        env = cargo_environment()
        env.update(TRANSMOG_BUILD_CACHE_TRIM="0", CARGO_INCREMENTAL="0")
        env.pop("CARGO_TARGET_DIR", None)
        env.pop("CARGO_BUILD_BUILD_DIR", None)
        with tempfile.TemporaryDirectory(prefix="example-cache-") as temporary:
            root = Path(temporary).resolve()
            (root / "src").mkdir()
            (root / "examples").mkdir()
            (root / "Cargo.toml").write_text('[workspace]\n[package]\nname="example-cache"\nversion="0.1.0"\nedition="2024"\n')
            (root / "src/lib.rs").write_text('pub fn answer()->u32{42}\n')
            (root / "examples/demo.rs").write_text('fn main(){println!("{}",example_cache::answer());}\n')
            profile = root / "target/debug"
            def compile_variant(number):
                result = subprocess.run([executable("cargo", env), "build", "--examples", "--offline", "--message-format=json"],
                                        cwd=root, env={**env, "RUSTFLAGS": f"--cfg example_variant_{number}"},
                                        capture_output=True, text=True, timeout=120)
                self.assertEqual(result.returncode, 0, result.stderr)
                return [json.loads(line) for line in result.stdout.splitlines() if line.startswith("{")]
            compile_variant(0)
            original = next(directory for directory in build_cache.fingerprint_dirs(profile, root)
                            if (directory / "example-demo.json").is_file())
            for number in range(1, 4):
                compile_variant(number)
            fresh = compile_variant(0)
            self.assertTrue(all(item["fresh"] for item in fresh if item["reason"] == "compiler-artifact"))
            cargo_cache_usage.record(root, fresh)
            uses = build_cache.successful_uses(profile, root)
            self.assertTrue(any(row["stem"] == "example-demo" for row in uses.values()))
            result = build_cache.maintain(root, apply=True, keep=1, min_age_hours=0, min_free_gib=0)
            self.assertFalse(result["errors"])
            self.assertTrue(original.exists())
            after = compile_variant(0)
            self.assertTrue(all(item["fresh"] for item in after if item["reason"] == "compiler-artifact"))

    def test_native_build_outputs_rebuild_after_pruning_and_incremental_purge(self):
        import cargo_cache_usage
        env = cargo_environment()
        env.update(TRANSMOG_BUILD_CACHE_TRIM="0", CARGO_INCREMENTAL="1")
        env.pop("CARGO_TARGET_DIR", None)
        env.pop("CARGO_BUILD_BUILD_DIR", None)
        with tempfile.TemporaryDirectory(prefix="native-cache-") as temporary:
            root = Path(temporary).resolve()
            (root / "src").mkdir()
            (root / "Cargo.toml").write_text('[workspace]\n[package]\nname="native-cache"\nversion="0.1.0"\nedition="2021"\n')
            (root / "src/main.rs").write_text('include!(concat!(env!("OUT_DIR"),"/generated.rs")); extern "C" {fn native_value()->i32;} fn main(){println!("{}",unsafe{native_value()}+generated());}\n')
            (root / "build.rs").write_text(r'''
use std::{env,fs,path::PathBuf,process::Command};
fn main(){
 let out=PathBuf::from(env::var_os("OUT_DIR").unwrap());
 fs::write(out.join("generated.rs"),"fn generated()->i32{1}").unwrap();
 fs::write(out.join("native.c"),"int native_value(void){return 41;}").unwrap();
 if cfg!(windows){
  assert!(Command::new("clang-cl").arg("/c").arg(out.join("native.c")).arg(format!("/Fo{}",out.join("native.obj").display())).status().unwrap().success());
  assert!(Command::new("llvm-lib").arg(format!("/OUT:{}",out.join("native.lib").display())).arg(out.join("native.obj")).status().unwrap().success());
 }else{
  assert!(Command::new("clang").arg("-c").arg(out.join("native.c")).arg("-o").arg(out.join("native.o")).status().unwrap().success());
  assert!(Command::new("llvm-ar").arg("rcs").arg(out.join("libnative.a")).arg(out.join("native.o")).status().unwrap().success());
 }
 println!("cargo:rustc-link-search=native={}",out.display());
 println!("cargo:rustc-link-lib=static=native");
}
''')
            cargo = executable("cargo", env)
            def compile_variant(number):
                result = subprocess.run([cargo, "build", "--offline", "--message-format=json"], cwd=root,
                                        env={**env, "RUSTFLAGS": f"--cfg native_variant_{number}"},
                                        capture_output=True, text=True, timeout=120)
                self.assertEqual(result.returncode, 0, result.stderr)
                return [json.loads(line) for line in result.stdout.splitlines() if line.startswith("{")]
            for number in range(4):
                compile_variant(number)
            result = build_cache.maintain(root, apply=True, keep=1, min_age_hours=0,
                                          min_free_gib=0, build_scripts=True)
            self.assertFalse(result["errors"])
            self.assertTrue(any(row["category"] == "build script" for row in result["details"]))
            newest = compile_variant(3)
            self.assertTrue(all(item["fresh"] for item in newest if item["reason"] == "compiler-artifact"))
            rebuilt = compile_variant(0)
            self.assertTrue(any(not item["fresh"] for item in rebuilt if item["reason"] == "compiler-artifact"))
            binary = root / "target/debug" / ("native-cache.exe" if os.name == "nt" else "native-cache")
            self.assertEqual(subprocess.check_output([str(binary)], text=True).strip(), "42")
            cargo_cache_usage.record(root, rebuilt)
            self.assertTrue((root / "target/debug" / build_cache.USAGE).exists())
            result = build_cache.maintain(root, apply=True, purge_incremental=True, min_free_gib=0)
            self.assertFalse(result["errors"])
            after = compile_variant(0)
            self.assertTrue(all(item["fresh"] for item in after if item["reason"] == "compiler-artifact"))
            (root / "src/main.rs").write_text((root / "src/main.rs").read_text().replace("+generated()", "+generated()+1"))
            compile_variant(0)
            self.assertEqual(subprocess.check_output([str(binary)], text=True).strip(), "43")
            with patch("repo_tools.ROOT", root):
                command(["cargo", "build", "--offline"], cwd=root,
                        env={**env, "RUSTFLAGS": "--cfg native_variant_0"})
            uses = build_cache.successful_uses(root / "target/debug", root)
            # Cargo may emit unhashed primary binaries; do not guess which of
            # their fingerprints was used. Build-script messages identify the
            # exact executed units even when those units were fresh.
            self.assertTrue(any(row["stem"].startswith("build-script-") for row in uses.values()))
            self.assertTrue(any(row["stem"].startswith("run-build-script-") for row in uses.values()))
            before_failure = (root / "target/debug" / build_cache.USAGE).read_bytes()
            (root / "src/main.rs").write_text("deliberately invalid Rust")
            with patch("repo_tools.ROOT", root):
                failed = command(["cargo", "build", "--offline"], cwd=root,
                                 env={**env, "RUSTFLAGS": "--cfg native_variant_0"}, check=False)
            self.assertNotEqual(failed.returncode, 0)
            self.assertEqual((root / "target/debug" / build_cache.USAGE).read_bytes(), before_failure)

    def test_malformed_fingerprint_does_not_prevent_configured_cargo_build(self):
        env = cargo_environment()
        for name in ("TRANSMOG_BUILD_CACHE_TRIM", "CI", "CARGO_TARGET_DIR", "CARGO_BUILD_BUILD_DIR"):
            env.pop(name, None)
        with tempfile.TemporaryDirectory(prefix="transmog-cache-command-") as directory:
            root = Path(directory).resolve()
            (root / "src").mkdir()
            (root / "Cargo.toml").write_text('[workspace]\n[package]\nname="cache-command"\nversion="0.1.0"\nedition="2021"\n')
            (root / "src/main.rs").write_text('fn main(){println!("configured build completed");}\n')
            profile = root / "target/debug"
            malformed = profile / "build/unrelated/0000000000000001/fingerprint"
            malformed.mkdir(parents=True)
            (malformed / "lib-unrelated.json").write_text("null")
            with patch("repo_tools.ROOT", root):
                result = command(["cargo", "build", "--offline"], cwd=root, env=env, capture=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertTrue((profile / ".transmog-cache-maintenance.json").exists())
            self.assertEqual((malformed / "lib-unrelated.json").read_text(), "null")
            binary = profile / ("cache-command.exe" if os.name == "nt" else "cache-command")
            self.assertEqual(subprocess.check_output([str(binary)], text=True).strip(), "configured build completed")

    def test_real_variants_rebuild_and_an_active_cargo_build_is_protected(self):
        env = cargo_environment()
        env["TRANSMOG_BUILD_CACHE_TRIM"] = "0"
        env["CARGO_INCREMENTAL"] = "1"
        env.pop("CARGO_TARGET_DIR", None)
        env.pop("CARGO_BUILD_BUILD_DIR", None)
        with tempfile.TemporaryDirectory(prefix="transmog-cache-cargo-") as directory:
            root = Path(directory).resolve()
            (root / "src").mkdir()
            (root / "helper/src").mkdir(parents=True)
            (root / "Cargo.toml").write_text('[workspace]\nmembers=["helper"]\n[package]\nname="cache-fixture"\nversion="0.1.0"\nedition="2021"\n[dependencies]\ncache-helper={path="helper"}\n')
            (root / "helper/Cargo.toml").write_text('[package]\nname="cache-helper"\nversion="0.1.0"\nedition="2021"\n')
            (root / "src/main.rs").write_text('fn main(){println!("{}",cache_helper::answer());}\n')
            (root / "helper/src/lib.rs").write_text('pub fn answer()->u32{42}\n')
            cargo = executable("cargo", env)
            def compile_variant(number):
                (root / "Cargo.toml").write_text(f'[workspace]\nmembers=["helper"]\n[package]\nname="cache-fixture"\nversion="0.1.{number}"\nedition="2021"\n[dependencies]\ncache-helper={{path="helper"}}\n')
                (root / "helper/Cargo.toml").write_text(f'[package]\nname="cache-helper"\nversion="0.1.{number}"\nedition="2021"\n')
                configured = {**env, "RUSTFLAGS": f"--cfg cache_variant_{number}"}
                result = subprocess.run([cargo, "build", "--offline", "--message-format=json"], cwd=root,
                                        env=configured, capture_output=True, text=True, timeout=120)
                self.assertEqual(result.returncode, 0, result.stderr)
                return [json.loads(line) for line in result.stdout.splitlines() if line.startswith("{")]
            for number in range(4):
                compile_variant(number)
            result = build_cache.maintain(root, apply=True, min_age_hours=0, min_free_gib=0)
            self.assertGreaterEqual(result["variants"], 2)
            self.assertFalse(result["errors"])
            rebuilt = compile_variant(0)
            self.assertTrue(any(item.get("reason") == "compiler-artifact" and not item["fresh"]
                                and item["target"]["name"] == "cache_helper" for item in rebuilt))
            binary = root / "target/debug" / ("cache-fixture.exe" if os.name == "nt" else "cache-fixture")
            self.assertEqual(subprocess.check_output([str(binary)], text=True).strip(), "42")
            # Cargo holds its actual profile locks while this native build script
            # waits. Cleanup must neither touch artifacts nor mark the day done.
            marker, release = root / "entered", root / "release"
            (root / "build.rs").write_text('fn main(){let marker=std::env::var("CACHE_TEST_MARKER").unwrap();std::fs::write(marker,"waiting").unwrap();let release=std::env::var("CACHE_TEST_RELEASE").unwrap();let start=std::time::Instant::now();while !std::path::Path::new(&release).exists(){assert!(start.elapsed().as_secs()<30);std::thread::sleep(std::time::Duration::from_millis(20));}}')
            active_env = {**env, "CACHE_TEST_MARKER": str(marker), "CACHE_TEST_RELEASE": str(release)}
            host = next(line.split(": ", 1)[1] for line in subprocess.check_output(
                [executable("rustc", env), "-vV"], env=env, text=True).splitlines() if line.startswith("host: "))
            with subprocess.Popen([cargo, "build", "--offline", "--target", host], cwd=root, env=active_env,
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as active:
                try:
                    deadline = time.monotonic() + 30
                    while not marker.exists() and time.monotonic() < deadline and active.poll() is None:
                        time.sleep(0.02)
                    self.assertTrue(marker.exists(), "Cargo did not reach the lock barrier")
                    report = build_cache.maintain(root, apply=True, daily=True, min_age_hours=0, min_free_gib=0)
                    self.assertEqual(report["status"], "busy")
                finally:
                    release.write_text("continue")
                    _, errors = active.communicate(timeout=30)
                self.assertEqual(active.returncode, 0, errors)


if __name__ == "__main__":
    unittest.main()
