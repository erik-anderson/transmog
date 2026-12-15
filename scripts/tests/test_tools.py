"""Behavior checks for portable command execution and graph boundaries."""
import importlib.util
import json
import ntpath
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

SCRIPTS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(SCRIPTS))
import repo_tools


def load(name):
    spec = importlib.util.spec_from_file_location(name.replace("-", "_"), SCRIPTS / (name + ".py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class CommandTests(unittest.TestCase):
    def test_emit_environment_reports_removals_to_reused_shells(self):
        module = load("dev-env")
        with patch.object(sys, "argv", ["dev-env.py", "--emit-env"]), \
             patch.dict(os.environ, {"VSINSTALLDIR": "obsolete", "CI": "true"}, clear=True), \
             patch.object(module, "development_environment", return_value={"CI": "true", "PATH": "fresh"}), \
             patch("builtins.print") as output:
            module.main()
        self.assertEqual(json.loads(output.call_args.args[0]), {"VSINSTALLDIR": None, "PATH": "fresh"})

    def test_dev_environment_forwards_child_separator_and_flags_literally(self):
        module = load("dev-env")
        child = ["cargo", "clippy", "--all-targets", "--", "-D", "warnings"]
        with patch.object(sys, "argv", ["dev-env.py", "--run", *child]), \
             patch.object(module, "development_environment", return_value={}), \
             patch.object(module, "command", return_value=subprocess.CompletedProcess(child, 0)) as run:
            with self.assertRaises(SystemExit) as completed:
                module.main()
        self.assertEqual(completed.exception.code, 0)
        run.assert_called_once_with(child, env={}, check=False)

    def test_arguments_are_literal_and_nonzero_exit_stops_the_caller(self):
        text = 'spaces & $() `echo` "quotes" ; Unicode: \u00e9'
        # Match command()'s UTF-8 decoder even on Windows without PYTHONUTF8.
        result = repo_tools.command([sys.executable, "-X", "utf8", "-c", "import sys; print(sys.argv[1])", text], capture=True)
        self.assertEqual(result.stdout.strip(), text)
        with self.assertRaises(subprocess.CalledProcessError):
            repo_tools.command([sys.executable, "-c", "raise SystemExit(19)"], capture=True)

    def test_native_environment_is_scoped_and_preserves_explicit_unix_compilers(self):
        environment = {"PATH": "/tools", "CC": "custom-clang", "CXX": "custom-clang++", "AR": "custom-ar"}
        with patch.object(repo_tools, "executable", side_effect=lambda name, env: "/tools/" + name):
            configured = repo_tools.development_environment(root=Path("/fixture"), environment=environment, platform="linux")
        self.assertEqual(environment, {"PATH": "/tools", "CC": "custom-clang", "CXX": "custom-clang++", "AR": "custom-ar"})
        self.assertEqual(configured["CXX"], "custom-clang++")
        self.assertEqual(configured["TRANSMOG_PYTHON"], sys.executable)
        with self.assertRaisesRegex(ValueError, "Windows host"):
            repo_tools.development_environment(environment=environment, platform="linux", target="aarch64-pc-windows-msvc")

    def test_windows_environment_repairs_duplicate_paths_and_repeated_setup_is_stable(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            tool = root / ".tools/llvm-23.1.7/bin"
            tool.mkdir(parents=True)
            inherited = ";".join([str(tool).upper().replace("\\", "/") + "/"] * 40 +
                                 [r"C:\Node", r"C:\Other\bin", r"c:/node/", "", ""])
            environment = {"PATH": inherited, "ProgramFiles(x86)": str(root / "absent")}
            with patch.object(repo_tools, "executable", side_effect=lambda name, env: str(root / name)):
                configured = repo_tools.development_environment(root=root, environment=environment, platform="win32")
                original = configured["PATH"]
                for _ in range(32):
                    configured = repo_tools.development_environment(root=root, environment=configured, platform="win32")
            self.assertEqual(environment["PATH"], inherited)
            self.assertEqual(configured["PATH"], original)
            entries = original.split(";")
            normalized = [ntpath.normcase(ntpath.normpath(entry)) if entry else "" for entry in entries]
            self.assertEqual(len(normalized), len(set(normalized)))
            self.assertEqual(entries[0], str(tool))
            self.assertLess(entries.index(r"C:\Node"), entries.index(r"C:\Other\bin"))
            self.assertIn("", entries)

    @unittest.skipUnless(os.name == "nt", "Windows child-shell PATH handling")
    def test_windows_child_shell_can_resolve_tools_after_repairing_oversized_path(self):
        environment = dict(os.environ)
        environment["PATH"] = (str(Path(sys.executable).parent) + ";") * 160 + environment.get("PATH", "")
        self.assertGreater(len(environment["PATH"]), 8191)
        configured = repo_tools.development_environment(environment=environment)
        command = str(Path(os.environ["SystemRoot"]) / "System32/cmd.exe")
        result = subprocess.run([command, "/d", "/c", "where", Path(sys.executable).name],
                                env=configured, capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(str(Path(sys.executable)), result.stdout)

    def test_every_portable_cli_can_show_help_without_build_tools(self):
        for name in ("dev-env", "build-desktop", "build-dotnet-sample", "test", "test-live", "test-load", "test-interop",
                     "test-linux-docker", "fuzz-content-docker", "update-content-fuzz-corpus-docker", "generate-supply-chain-artifacts",
                     "set-release-version", "check-published-release-version", "sync-stable-update-release", "sync-canary-update-feed", "advance-release-version",
                     "create-update-manifest", "cache-checkpoint", "v8_artifact", "windows_compiled", "release_stages", "cache-v8", "test-saz-interop", "benchmark-content", "setup-updater-signing", "clean-disk", "trim-build-cache", "trim-test-outputs", "test-output-run", "release-policy",
                     "update-chromium-psl", "vendor-boringssl-pki", "roll-chromium-dependencies", "compare-chromium"):
            with self.subTest(name=name):
                result = subprocess.run([sys.executable, SCRIPTS / (name + ".py"), "--help"], capture_output=True, text=True)
                self.assertEqual(result.returncode, 0, result.stderr)


class NetlogBenchmarkTests(unittest.TestCase):
    def test_measure_refuses_to_launch_while_transmog_mutex_exists(self):
        module = load("benchmark-netlog")
        kernel32 = Mock()
        kernel32.OpenMutexW.return_value = 42
        with patch.object(module.ctypes, "WinDLL", return_value=kernel32, create=True), \
             patch.object(module.subprocess, "Popen") as launch:
            with self.assertRaisesRegex(ValueError, "Close the existing Transmog instance"):
                module.measure(Path("transmog.exe"), Path("fixture.netlog"), 10, 1,
                               Path("unused"), "memory", False, True, "")
        kernel32.OpenMutexW.assert_called_once_with(0x00100000, False, "app.transmog.desktop-sim")
        kernel32.CloseHandle.assert_called_once_with(42)
        launch.assert_not_called()

    def test_measure_can_launch_when_transmog_mutex_is_absent(self):
        module = load("benchmark-netlog")
        kernel32 = Mock()
        kernel32.OpenMutexW.return_value = None
        with tempfile.TemporaryDirectory(dir=".") as directory, \
             patch.object(module.ctypes, "WinDLL", return_value=kernel32, create=True), \
             patch.object(module.ctypes, "get_last_error", return_value=2, create=True), \
             patch.object(module.subprocess, "Popen", side_effect=RuntimeError("desktop launch reached")) as launch:
            root = Path(directory)
            with self.assertRaisesRegex(RuntimeError, "desktop launch reached"):
                module.measure(Path("transmog.exe"), Path("fixture.netlog"), 10, 1,
                               root, "memory", False, True, "")
            self.assertEqual(launch.call_args.args[0], [Path("transmog.exe"), root / "viewer.netlog"])
            preferences = root / "profile" / "Transmog" / "update-preferences.1.json"
            self.assertEqual(json.loads(preferences.read_text(encoding="utf-8")), {
                "remindAfterUnixMs": 0,
                "automaticChecksEnabled": False,
            })
        kernel32.CloseHandle.assert_not_called()

    def test_disk_usage_distinguishes_netlog_storage_from_other_temporary_files(self):
        module = load("benchmark-netlog")
        with tempfile.TemporaryDirectory(dir=".") as directory:
            root = Path(directory)
            netlog = root / "transmog-netlog-fixture"
            netlog.mkdir()
            (netlog / "events").write_bytes(b"index")
            (root / "transmog-netlog-empty").mkdir()
            (root / "body.tmp").write_bytes(b"body")
            self.assertEqual(module.disk_usage(root), (9, {netlog.name: 5, "transmog-netlog-empty": 0}))

    def test_close_desktop_targets_only_its_visible_tauri_window(self):
        module = load("benchmark-netlog")
        windows = {
            1: (123, True, "Tao Thread Event Target"),
            2: (123, True, "app.transmog.desktop-sic"),
            3: (123, False, "Tauri Window"),
            4: (456, True, "Tauri Window"),
            5: (123, True, "Tauri Window"),
        }
        user32 = Mock()

        def enumerate_windows(callback, data):
            for window in windows:
                callback(window, data)

        def identify_owner(window, owner):
            owner._obj.value = windows[window][0]

        def identify_class(window, name, _):
            name.value = windows[window][2]

        user32.EnumWindows.side_effect = enumerate_windows
        user32.GetWindowThreadProcessId.side_effect = identify_owner
        user32.IsWindowVisible.side_effect = lambda window: windows[window][1]
        user32.GetClassNameW.side_effect = identify_class
        for return_code in (0, 3221225477, None):
            with self.subTest(return_code=return_code), \
                 patch.object(module.ctypes, "WinDLL", return_value=user32, create=True), \
                 patch.object(module.ctypes, "WINFUNCTYPE", module.ctypes.CFUNCTYPE, create=True):
                desktop = Mock(pid=123)
                desktop.poll.return_value = None
                desktop.wait.return_value = return_code
                if return_code is None:
                    desktop.wait.side_effect = subprocess.TimeoutExpired("transmog", 10)
                self.assertEqual(module.close_desktop(desktop), return_code == 0)
                user32.PostMessageW.assert_called_once_with(5, 0x0010, 0, 0)
                user32.PostMessageW.reset_mock()

        desktop = Mock(pid=123)
        desktop.poll.return_value = desktop.returncode = 0
        self.assertFalse(module.close_desktop(desktop))

    def test_main_window_qualification_rejects_failed_shutdown(self):
        module = load("benchmark-netlog")
        windows = Mock()
        windows.name = "nt"
        result = {"phases": {}, "normalClose": False, "temporaryBytesAfterClose": 0}
        with tempfile.TemporaryDirectory(dir=".") as directory:
            root = Path(directory).resolve()
            executable = root / "transmog.exe"
            executable.write_bytes(b"fixture")
            args = ["benchmark-netlog.py", "--executable", str(executable),
                    "--fixtures", str(Path(root.name) / "fixtures"), "--output", str(root / "report.json"),
                    "--cases", "many-100k", "many-1m", "single-100k", "single-1m"]
            with patch.object(module, "os", windows), patch.object(module, "fixture"), \
                 patch.object(module, "command", return_value=subprocess.CompletedProcess([], 0, stdout="")), \
                 patch.object(module, "measure", side_effect=lambda *args: result.copy()), \
                 patch.object(module.tempfile, "mkdtemp", wraps=tempfile.mkdtemp) as make_run_dir, \
                 patch("builtins.print"):
                with patch.object(sys, "argv", args):
                    module.main()
                self.assertEqual(make_run_dir.call_args.kwargs["dir"], root / "fixtures")
                for flag in ("--gate", "--lifecycle"):
                    with self.subTest(flag=flag), patch.object(sys, "argv", [*args, flag]):
                        with self.assertRaisesRegex(ValueError, "did not close the desktop normally"):
                            module.main()

    def test_temporary_storage_requires_netlog_files_without_the_gate(self):
        module = load("benchmark-netlog")
        windows = Mock()
        windows.name = "nt"
        with tempfile.TemporaryDirectory(dir=".") as directory:
            root = Path(directory).resolve()
            executable = root / "transmog.exe"
            executable.write_bytes(b"fixture")
            report = root / "report.json"
            args = ["benchmark-netlog.py", "--executable", str(executable),
                    "--fixtures", str(root / "fixtures"), "--output", str(report),
                    "--cases", "many-100k", "--cycles", "2"]
            phases = {
                f"import-{cycle}": {"temporaryDiskBytes": 512, "temporaryNetlogDiskBytes": 512}
                for cycle in range(2)
            }
            earlier = {"transmog-netlog-first": 512}
            completed_storage = {
                "before-import-0": {},
                "import-0": earlier,
                "before-import-1": earlier,
                "import-1": earlier,
            }
            with patch.object(module, "os", windows), patch.object(module, "fixture"), \
                 patch.object(module, "command", return_value=subprocess.CompletedProcess([], 0, stdout="")), \
                 patch.object(module, "measure", side_effect=lambda *args: {"phases": phases}), \
                 patch.object(module, "temporary_fixture", side_effect=lambda _, path: path.touch()), \
                 patch("builtins.print"):
                with patch.object(sys, "argv", args):
                    module.main()
                with patch.object(sys, "argv", [*args, "--storage", "temporary"]):
                    module.record_import_storage(phases, completed_storage, 2)
                    with self.assertRaisesRegex(ValueError, "Measurements were saved"):
                        module.main()
                    written = json.loads(report.read_text(encoding="utf-8"))
                    case = written["cases"]["many-100k"]
                    self.assertFalse(case["temporaryStorageVerified"])
                    self.assertEqual(case["phases"]["import-1"]["newTemporaryNetlogDiskBytes"], 0)
                    completed_storage["import-1"] = {**earlier, "transmog-netlog-second": 512}
                    phases["import-1"]["temporaryNetlogDiskBytes"] = 1024
                    module.record_import_storage(phases, completed_storage, 2)
                    module.main()
                    written = json.loads(report.read_text(encoding="utf-8"))
                    case = written["cases"]["many-100k"]
                    self.assertTrue(case["temporaryStorageVerified"])
                    self.assertEqual(case["phases"]["import-1"]["newTemporaryNetlogDiskBytes"], 512)


class TransportPatchTests(unittest.TestCase):
    def setUp(self):
        self.runner = load("test-transport-patches")

    def test_features_follow_the_selected_workspace_dependency(self):
        flags = self.runner.feature_flags
        self.assertEqual(flags("=0.4.21"), [])
        self.assertEqual(flags({"features": ["client", "http1"]}), ["--features", "client,http1"])
        self.assertEqual(flags({"default-features": False, "features": ["custom-client-dcid"]}),
                         ["--no-default-features", "--features", "custom-client-dcid"])

    def test_default_selection_and_explicit_filters(self):
        for package, requested, expected in [
            ("hyper", None, []), ("h2", None, []), ("quiche", None, ["--", "transmog_"]),
            ("quiche", "", []), ("hyper", "--list", ["--", "--list"]),
        ]:
            with self.subTest(package=package, requested=requested), patch.object(self.runner, "command") as run:
                run.return_value = subprocess.CompletedProcess([], 0, "proto::example: test\n")
                self.runner.run_tests(Path(package), [], requested, None, {})
                listed, executed = [call.args[0] for call in run.call_args_list]
                self.assertEqual(listed[listed.index("--") + 1:], ["--list", *expected])
                self.assertEqual(executed[executed.index("--") + 1:], expected)

    def test_empty_filter_result_fails_before_execution(self):
        with patch.object(self.runner, "command") as run:
            run.return_value = subprocess.CompletedProcess([], 0, "0 tests, 0 benchmarks\n")
            with self.assertRaisesRegex(ValueError, "No hyper tests matched"):
                self.runner.run_tests(Path("hyper"), [], "nonexistent", None, {})
            run.assert_called_once()

    def test_only_selected_fixture_tests_require_an_offline_repository(self):
        environment = {"CARGO_NET_OFFLINE": "true"}
        with tempfile.TemporaryDirectory() as directory, patch.object(self.runner, "command") as run:
            crate = Path(directory) / "h2"
            crate.mkdir()
            (crate / ".cargo_vcs_info.json").write_text(json.dumps({"git": {"sha1": "a" * 40}}))
            run.return_value = subprocess.CompletedProcess([], 0, "proto::example: test\n")
            self.runner.run_tests(crate, [], "proto", None, environment)
            run.reset_mock()
            run.return_value = subprocess.CompletedProcess([], 0, "hpack::test::fixture::example: test\n")
            with self.assertRaisesRegex(ValueError, "--h2-repository"):
                self.runner.run_tests(crate, [], None, None, environment)
            run.assert_called_once()


class CryptoGraphTests(unittest.TestCase):
    def graph(self, separate_root=False):
        names = ["transmog-desktop", "tauri-plugin-updater", "rustls", "boring", "boring-sys"]
        packages = [{"id": name, "name": name, "version": "1"} for name in names]
        def edge(name, kind=None):
            return {"pkg": name, "dep_kinds": [{"kind": kind}]}
        nodes = [{"id": "transmog-desktop", "deps": [edge("tauri-plugin-updater"), edge("boring"), edge("boring-sys")]},
                 {"id": "tauri-plugin-updater", "deps": [edge("rustls")]},
                 *[{"id": name, "deps": []} for name in names[2:]]]
        return {"packages": packages, "resolve": {"nodes": nodes},
                "workspace_members": ["transmog-desktop", "rustls"] if separate_root else ["transmog-desktop"]}

    def test_exception_applies_only_to_desktop_updater_edge(self):
        graph = load("check-crypto-graph")
        graph.check_graph(self.graph(), "fixture")
        with self.assertRaisesRegex(RuntimeError, "Forbidden production TLS"):
            graph.check_graph(self.graph(separate_root=True), "fixture")

    def test_normal_edges_fail_and_dev_only_edges_are_excluded(self):
        checker = load("check-crypto-graph")
        graph = self.graph()
        graph["resolve"]["nodes"][0]["deps"].append({"pkg": "rustls", "dep_kinds": [{"kind": "dev"}]})
        checker.check_graph(graph, "fixture")
        graph["resolve"]["nodes"][0]["deps"][-1]["dep_kinds"] = [{"kind": None}]
        with self.assertRaisesRegex(RuntimeError, "Forbidden production TLS"):
            checker.check_graph(graph, "fixture")

    def test_legacy_hyper_connector_is_allowed_only_as_a_test_dependency(self):
        checker = load("check-crypto-graph")
        graph = self.graph()
        graph["packages"].append({"id": "hyper-boring", "name": "hyper-boring", "version": "5.2.0"})
        graph["resolve"]["nodes"].append({"id": "hyper-boring", "deps": []})
        edge = {"pkg": "hyper-boring", "dep_kinds": [{"kind": "dev"}]}
        graph["resolve"]["nodes"][0]["deps"].append(edge)
        checker.check_graph(graph, "fixture")
        edge["dep_kinds"] = [{"kind": None}]
        with self.assertRaisesRegex(RuntimeError, "Forbidden production TLS.*hyper-boring"):
            checker.check_graph(graph, "fixture")

    def test_same_version_tls_copies_are_distinct_only_in_the_production_graph(self):
        checker = load("check-crypto-graph")
        registry = "registry+https://github.com/rust-lang/crates.io-index"
        git = "git+https://github.com/cloudflare/boring?rev="
        sources = [(registry, git + "1" * 40), (git + "1" * 40, git + "2" * 40)]
        for name in ("boring", "boring-sys"):
            for first_source, second_source in sources:
                for kind in (None, "dev", "build"):
                    with self.subTest(name=name, sources=(first_source, second_source), kind=kind):
                        graph = self.graph()
                        original = next(p for p in graph["packages"] if p["name"] == name)
                        original.update(version="5.2.0", source=first_source)
                        first_id = f"{first_source}#{name}@5.2.0"
                        second_id = f"{second_source}#{name}@5.2.0"
                        original["id"] = first_id
                        for node in graph["resolve"]["nodes"]:
                            if node["id"] == name:
                                node["id"] = first_id
                            for dependency in node["deps"]:
                                if dependency["pkg"] == name:
                                    dependency["pkg"] = first_id
                        graph["packages"].append(dict(original, id=second_id, source=second_source))
                        graph["resolve"]["nodes"].append({"id": second_id, "deps": []})
                        graph["resolve"]["nodes"][0]["deps"].append({
                            "pkg": second_id, "dep_kinds": [{"kind": kind}]})
                        if kind is None:
                            with self.assertRaisesRegex(RuntimeError, f"Expected one {name} package") as error:
                                checker.check_graph(graph, "fixture")
                            self.assertIn(first_id, str(error.exception))
                            self.assertIn(second_id, str(error.exception))
                        else:
                            checker.check_graph(graph, "fixture")

    def test_desktop_client_exception_requires_the_updaters_exact_package(self):
        checker = load("check-crypto-graph")
        graph = self.graph()
        def edge(name):
            return {"pkg": name, "dep_kinds": [{"kind": None}]}
        graph["packages"].append({"id": "reqwest", "name": "reqwest", "version": "1"})
        graph["resolve"]["nodes"].append({"id": "reqwest", "deps": [edge("rustls")]})
        graph["resolve"]["nodes"][0]["deps"].append(edge("reqwest"))
        graph["resolve"]["nodes"][1]["deps"] = [edge("reqwest")]
        checker.check_graph(graph, "fixture")
        graph["workspace_members"].append("reqwest")
        with self.assertRaisesRegex(RuntimeError, "Forbidden production TLS"):
            checker.check_graph(graph, "fixture")
        graph["workspace_members"].pop()
        graph["packages"].append({"id": "reqwest-2", "name": "reqwest", "version": "2"})
        graph["resolve"]["nodes"].append({"id": "reqwest-2", "deps": [edge("rustls")]})
        graph["resolve"]["nodes"][0]["deps"].append(edge("reqwest-2"))
        with self.assertRaisesRegex(RuntimeError, "Forbidden production TLS"):
            checker.check_graph(graph, "fixture")
        graph["packages"].append({"id": "updater-2", "name": "tauri-plugin-updater", "version": "2"})
        graph["resolve"]["nodes"].append({"id": "updater-2", "deps": [edge("reqwest-2")]})
        with self.assertRaisesRegex(RuntimeError, "Forbidden production TLS"):
            checker.check_graph(graph, "fixture")


class SupplyChainTests(unittest.TestCase):
    def test_nested_scoped_production_packages_and_notice_order(self):
        module = load("generate-supply-chain-artifacts")
        packages = module.production_npm({"packages": {"": {"version": "1"},
            "node_modules/outer/node_modules/@scope/pkg": {"version": "2", "license": "MIT", "resolved": "https://example.invalid/pkg"},
            "node_modules/dev-only": {"version": "3", "dev": True}}})
        self.assertEqual([p["name"] for p in packages], ["@scope/pkg"])
        notice, sbom = module.artifacts({"packages": [], "resolve": {"nodes": []}}, packages, "1.2.3")
        self.assertIn("| @scope/pkg | 2 | MIT |", notice)
        component = next(item for item in sbom["components"] if item["bom-ref"] == "npm:@scope/pkg@2")
        self.assertEqual(component["purl"], "pkg:npm/%40scope/pkg@2")
        with self.assertRaisesRegex(ValueError, "Unexpected npm"):
            module.production_npm({"packages": {"not-a-package": {"version": "1"}}})


if __name__ == "__main__":
    unittest.main()
