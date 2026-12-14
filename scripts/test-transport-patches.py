"""Run focused upstream-crate regressions in an isolated copy with our TLS pins."""
import argparse
import json
from pathlib import Path
import re
import shutil
import sys
import tempfile
import tomllib

from repo_tools import ROOT, command, development_environment, main_guard
from tls_dependencies import FAMILY, verify_stack
from transport_dependencies import check_repository


def feature_flags(dependency):
    if isinstance(dependency, str):
        return []
    flags = [] if dependency.get("default-features", True) else ["--no-default-features"]
    if dependency.get("features"):
        flags.extend(["--features", ",".join(dependency["features"])])
    return flags


def stage_hpack(crate, repository, environment):
    # The published h2 archive excludes fixtures/**. Use its verified VCS
    # revision, including when the caller supplies an offline repository.
    revision = json.loads((crate / ".cargo_vcs_info.json").read_text(encoding="utf-8"))["git"]["sha1"]
    if not re.fullmatch("[0-9a-f]{40}", revision):
        raise ValueError("Expected an immutable h2 source revision")
    if repository is None and environment.get("CARGO_NET_OFFLINE", "").lower() == "true":
        raise ValueError("Offline HPACK tests require --h2-repository with commit " + revision)
    source = repository.resolve(strict=True) if repository else "https://github.com/hyperium/h2.git"
    checkout = crate.parent / "h2-fixtures"
    command(["git", "init", "--quiet", checkout], env=environment)
    command(["git", "fetch", "--depth=1", "--no-tags", source, revision], cwd=checkout, env=environment)
    command(["git", "-c", "core.autocrlf=false", "checkout", revision, "--", "fixtures/hpack"],
            cwd=checkout, env=environment)
    (checkout / "fixtures").rename(crate / "fixtures")


def run_tests(crate, flags, test_filter, repository, environment):
    if test_filter is None:
        test_filter = "transmog_" if crate.name == "quiche" else ""
    argv = ["cargo", "test", "--locked", "-p", crate.name, "--lib", *flags, "--"]
    # Keep filters literal even when they resemble a libtest switch.
    filters = ["--", test_filter] if test_filter else []
    listing = command([*argv, "--list", *filters], cwd=crate, env=environment, capture=True, check=False)
    if listing.returncode:
        print(listing.stderr, file=sys.stderr)
        listing.check_returncode()
    tests = [line for line in listing.stdout.splitlines() if line.endswith(": test")]
    if not tests:
        raise ValueError(f"No {crate.name} tests matched {test_filter!r}")
    if crate.name == "h2" and any(name.startswith("hpack::test::fixture::") for name in tests):
        stage_hpack(crate, repository, environment)
    command([*argv, *filters], cwd=crate, env=environment)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--package", choices=("h2", "hyper", "quiche"), default="quiche")
    parser.add_argument("--filter", help="Test substring (default: transmog_ for quiche, all for h2 and hyper)")
    parser.add_argument("--h2-repository", type=Path, help="Local h2 Git repository for offline HPACK fixtures")
    parser.add_argument("--update-lock", action="store_true", help="Review and save test-only dependency resolution after an upstream roll")
    args = parser.parse_args()
    check_repository()
    parent = ROOT / ".local/transport-patch-tests"
    parent.mkdir(parents=True, exist_ok=True)
    environment = development_environment()
    environment["CARGO_TARGET_DIR"] = str(ROOT / "target/transport-patch-tests")
    environment["TRANSMOG_BUILD_CACHE_TRIM"] = "0"
    cargo = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
    with tempfile.TemporaryDirectory(prefix="case-", dir=parent) as temporary:
        directory = Path(temporary)
        for name in ("h2", "hyper", "quiche"):
            # Fresh mtimes force the selected crate to rebuild in this location.
            # Otherwise Cargo can reuse a binary whose env!(CARGO_MANIFEST_DIR)
            # still points at an already deleted earlier temporary workspace.
            shutil.copytree(ROOT / "third_party/rust-transport/vendor" / name,
                            directory / name, copy_function=shutil.copyfile)
        manifest = '[workspace]\nresolver = "2"\nmembers = ["h2", "hyper", "quiche"]\n[patch.crates-io]\n'
        for name in FAMILY:
            pin = cargo["patch"]["crates-io"][name]
            manifest += f'{name} = {{ git = {json.dumps(pin["git"])}, rev = {json.dumps(pin["rev"])} }}\n'
        for name in ("h2", "hyper", "quiche"):
            manifest += f'{name} = {{ path = "{name}" }}\n'
        (directory / "Cargo.toml").write_text(manifest, encoding="utf-8")
        lock = ROOT / "third_party/rust-transport/test-Cargo.lock"
        if lock.is_file():
            shutil.copyfile(lock, directory / "Cargo.lock")
        elif not args.update_lock:
            raise ValueError("Missing test dependency lock; use --update-lock and review it")
        locked = [] if args.update_lock else ["--locked"]
        crate = directory / args.package
        flags = feature_flags(cargo["workspace"]["dependencies"][args.package])
        metadata = json.loads(command(["cargo", "metadata", "--format-version", "1", *locked, *flags],
                                      cwd=crate, env=environment, capture=True).stdout)
        verify_stack(metadata, ROOT)
        run_tests(crate, flags, args.filter, args.h2_repository, environment)
        if args.update_lock:
            shutil.copyfile(directory / "Cargo.lock", lock)


if __name__ == "__main__":
    main_guard(main)
