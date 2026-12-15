"""Regression checks for the opt-in SDK source bootstrap."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import sdk_tools
from repo_tools import command


class SelectionTests(unittest.TestCase):
    def test_sdk_overrides_match_the_repository(self):
        sdk_tools.verify_selections()


class CompilerArgumentsTests(unittest.TestCase):
    def test_generator_reports_new_unsupported_items_without_an_operation_list(self):
        with tempfile.TemporaryDirectory() as temp:
            report = Path(temp) / "report.json"
            bound = {"name": "transmog_sdk_facade::status"}
            report.write_text(json.dumps([bound]))
            sdk_tools.verify_crubit_report(report)
            failed = {"name": "transmog_sdk_facade::new_op", "errors": [
                {"fmt": "unsupported {}", "full_error": "unsupported type"},
                {"fmt": "generic types are unsupported"},
            ]}
            report.write_text(json.dumps([bound, failed]))
            with self.assertRaisesRegex(ValueError, "new_op: unsupported type") as raised:
                sdk_tools.verify_crubit_report(report)
            self.assertIn("new_op: generic types are unsupported", str(raised.exception))
            report.write_text("[]")
            with self.assertRaisesRegex(ValueError, "Missing SDK facade"):
                sdk_tools.verify_crubit_report(report)

    def test_receipts_supply_per_unit_dependency_paths(self):
        paths = ["target/debug/build/library/789/out/liblibrary.rlib", "target/debug/build/new/123/out/libnew.rmeta",
                 "target/debug/build/macros/456/out/macros.dll"]
        receipts = [{"reason": "compiler-artifact", "filenames": paths + [paths[0], "target/debug/bin.exe"]},
                    {"reason": "build-script-executed", "filenames": ["unrelated/libfake.rlib"]}]
        arguments = sdk_tools.dependency_search_arguments(receipts)
        self.assertEqual(arguments[::2], ["-L"] * 3)
        self.assertEqual(set(arguments[1::2]), {f"dependency={Path(path).parent}" for path in paths})

    def test_response_file_preserves_spaces_and_avoids_shell_quoting(self):
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / "compiler args.rsp"
            values = ["--h-out", "a directory/header.hpp", "-L", "dependency=C:/some path/out"]
            self.assertEqual(sdk_tools.write_response_file(path, values), "@" + str(path))
            self.assertEqual(path.read_text().splitlines(), values)
            with self.assertRaises(ValueError):
                sdk_tools.write_response_file(path, ["invalid\nargument"])


class GeneratorEnvironmentTests(unittest.TestCase):
    def test_switching_pins_isolates_the_generator_and_intermediates(self):
        compiler = Path("toolchains") / "1.100.1-x86_64-pc-windows-msvc"
        original = {"CARGO_TARGET_DIR": "shared", "CARGO_BUILD_BUILD_DIR": "shared-build",
                    "RUSTUP_TOOLCHAIN": "1.100.1"}

        def directories(revision):
            with patch.dict(sdk_tools.PIN, crubit_revision=revision):
                env = sdk_tools.generator_environment(original, compiler)
                self.assertEqual(env["RUSTUP_TOOLCHAIN"], compiler.name)
                return env["CARGO_TARGET_DIR"], env["CARGO_BUILD_BUILD_DIR"]

        first = directories("a" * 40)
        second = directories("b" * 40)
        self.assertTrue(set(first).isdisjoint(second))
        self.assertEqual(first, directories("a" * 40))
        self.assertTrue(set(original.values()).isdisjoint(first + second))

    @unittest.skipIf(os.name == "nt", "Linux compiler-private linkage")
    def test_llvm_linkage_and_runtime_paths_are_scoped_to_the_generator(self):
        compiler = Path("/compiler with spaces")
        for flags in ({"RUSTFLAGS": "-C debuginfo=1"},
                      {"CARGO_ENCODED_RUSTFLAGS": "-C\x1fdebuginfo=1"}):
            with self.subTest(flags=flags):
                original = {"PATH": "/usr/bin", "LD_LIBRARY_PATH": "/existing", **flags}
                generator = sdk_tools.generator_environment(original, compiler)
                self.assertEqual(generator["CARGO_ENCODED_RUSTFLAGS"].split("\x1f"),
                                 ["-C", "debuginfo=1", "-L", "native=/compiler with spaces/lib"])
                self.assertEqual(generator["LD_LIBRARY_PATH"], "/compiler with spaces/lib:/existing")
                self.assertEqual(generator["RUSTC_BOOTSTRAP"], "1")
                self.assertEqual(original, {"PATH": "/usr/bin", "LD_LIBRARY_PATH": "/existing", **flags})


class CrubitCheckoutTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.upstream = self.root / "upstream"
        command(["git", "init", self.upstream], capture=True)
        (self.upstream / "input.txt").write_text("pinned input\n", encoding="utf-8")
        command(["git", "-C", self.upstream, "add", "input.txt"], capture=True)
        command(["git", "-C", self.upstream, "-c", "user.name=SDK test",
                 "-c", "user.email=sdk-test@example.invalid", "-c", "commit.gpgsign=false",
                 "commit", "-m", "fixture"], capture=True)
        self.revision = command(["git", "-C", self.upstream, "rev-parse", "HEAD"], capture=True).stdout.strip()
        self.source = self.root / "checkout"
        self.pin = patch.dict(sdk_tools.PIN, crubit_repository=str(self.upstream), crubit_revision=self.revision)
        self.pin.start()
        self.addCleanup(self.pin.stop)

    def test_pin_roll_uses_a_separate_checkout_and_preserves_local_edits(self):
        with patch.object(sdk_tools, "ROOT", self.root):
            first = sdk_tools.crubit_source()
            sdk_tools.ensure_crubit_source(first, os.environ)
            (first / "input.txt").write_text("local edit")
            command(["git", "-C", self.upstream, "-c", "user.name=SDK test",
                     "-c", "user.email=sdk-test@example.invalid", "-c", "commit.gpgsign=false",
                     "commit", "--allow-empty", "-m", "next"], capture=True)
            next_revision = command(["git", "-C", self.upstream, "rev-parse", "HEAD"], capture=True).stdout.strip()
            with patch.dict(sdk_tools.PIN, crubit_revision=next_revision):
                second = sdk_tools.crubit_source()
                self.assertNotEqual(first, second)
                sdk_tools.ensure_crubit_source(second, os.environ)
                self.assertEqual((second / "input.txt").read_text(), "pinned input\n")
            self.assertEqual((first / "input.txt").read_text(), "local edit")

    def test_empty_cache_inside_repository_gets_its_own_checkout(self):
        source = self.upstream / "cached-crubit"
        source.mkdir()
        sdk_tools.ensure_crubit_source(source, os.environ)
        self.assertTrue((source / ".git").is_dir())
        self.assertEqual((source / "input.txt").read_text(), "pinned input\n")

    def test_does_not_adopt_nonempty_directory_inside_repository(self):
        source = self.upstream / "cached-crubit"
        source.mkdir()
        (source / "mine.txt").write_text("local")
        with self.assertRaisesRegex(ValueError, "Expected a Crubit checkout"):
            sdk_tools.ensure_crubit_source(source, os.environ)
        self.assertFalse((source / ".git").exists())
        self.assertEqual((source / "mine.txt").read_text(), "local")

    def test_incomplete_git_directory_cannot_validate_against_parent_head(self):
        source = self.upstream / "cached-crubit"
        (source / ".git").mkdir(parents=True)
        with self.assertRaisesRegex(ValueError, "Expected a Crubit checkout"):
            sdk_tools.ensure_crubit_source(source, os.environ)

    def test_inherited_worktree_and_index_do_not_redirect_checkout(self):
        parent_git = self.upstream / ".git"
        env = dict(os.environ, GIT_DIR=str(parent_git), GIT_WORK_TREE=str(self.upstream),
                   GIT_INDEX_FILE=str(parent_git / "index"))
        sdk_tools.ensure_crubit_source(self.source, env)
        self.assertEqual((self.source / "input.txt").read_text(), "pinned input\n")
        self.assertEqual(env["GIT_DIR"], str(parent_git))

    def test_retry_does_not_overwrite_an_ignored_file(self):
        command(["git", "init", self.source], capture=True)
        (self.source / ".git/info/exclude").write_text("input.txt\n")
        local = self.source / "input.txt"
        local.write_text("unrelated content")
        with self.assertRaises(subprocess.CalledProcessError):
            sdk_tools.ensure_crubit_source(self.source, os.environ)
        self.assertEqual(local.read_text(), "unrelated content")

    def test_retries_after_fetch_failure(self):
        with patch.dict(sdk_tools.PIN, crubit_repository=str(self.root / "unavailable")):
            with self.assertRaises(subprocess.CalledProcessError):
                sdk_tools.ensure_crubit_source(self.source, os.environ)
        # The failed fetch already initialized .git, but must not strand retries.
        sdk_tools.ensure_crubit_source(self.source, os.environ)
        sdk_tools.ensure_crubit_source(self.source, os.environ)
        self.assertEqual((self.source / "input.txt").read_text(encoding="utf-8"), "pinned input\n")

    def test_untracked_headers_cannot_be_hidden_by_git_status_settings(self):
        sdk_tools.ensure_crubit_source(self.source, os.environ)
        command(["git", "-C", self.source, "config", "status.showUntrackedFiles", "no"])
        header = self.source / "local.h"
        header.write_text("// local edit\n", encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "must be clean"):
            sdk_tools.ensure_crubit_source(self.source, os.environ)
        self.assertEqual(header.read_text(encoding="utf-8"), "// local edit\n")

    def test_does_not_reset_modified_or_different_checkouts(self):
        sdk_tools.ensure_crubit_source(self.source, os.environ)
        input_file = self.source / "input.txt"
        input_file.write_text("local edit\n", encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "must be clean"):
            sdk_tools.ensure_crubit_source(self.source, os.environ)
        self.assertEqual(input_file.read_text(encoding="utf-8"), "local edit\n")
        input_file.write_text("pinned input\n", encoding="utf-8")
        with patch.dict(sdk_tools.PIN, crubit_revision="0" * 40):
            with self.assertRaisesRegex(ValueError, "Expected Crubit"):
                sdk_tools.ensure_crubit_source(self.source, os.environ)
        self.assertEqual(command(["git", "-C", self.source, "rev-parse", "HEAD"], capture=True).stdout.strip(),
                         self.revision)


if __name__ == "__main__":
    unittest.main()
