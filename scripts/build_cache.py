"""Conservative maintenance of complete Cargo development artifact variants."""
from __future__ import annotations

from collections import defaultdict
from contextlib import contextmanager, ExitStack
from graphlib import CycleError, TopologicalSorter
import json
import math
import os
from pathlib import Path
import re
import shutil
import stat
import sys
import time
import uuid

DAY = 24 * 60 * 60
KEEP = 3
LOCKS = (".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock")
PROFILES = ("debug", "release", "test-light")
INCREMENTAL = re.compile(r"([A-Za-z0-9_]+)-[a-z0-9]+")
SUFFIXES = {"", ".rlib", ".rmeta", ".pdb", ".exe", ".dll", ".dll.lib", ".dll.exp",
            ".so", ".dylib", ".lib", ".a", ".d", ".exp", ".ilk", ".dwp"}
CODEGEN_OBJECT = re.compile(r"\.[A-Za-z0-9_-]+(?:\.[A-Za-z0-9_-]+)*\.rcgu\.o")
RUSTC_SCRATCH = re.compile(r"(?:rmeta|rustc)[A-Za-z0-9]{6}")
NATVIS = re.compile(r"[A-Za-z0-9_-]+-\d+\.natvis")
RUST_TARGET_PREFIXES = ("lib-", "bin-", "test-lib-", "test-bin-", "test-integration-test-",
                        "example-", "test-example-", "bench-", "test-bench-")
CARGO_INVOCATION_STAMP = b"This file has an mtime of when this was started."
REGISTERED_TARGETS = ("target", "sdk/target", "fuzz/target", ".local/sdk/rust-target",
                      ".local/sdk/model-codegen-target", ".tools/sdk-crubit-target")
PIN = ".transmog-cache-pin"
USAGE = ".transmog-cache-use.json"


def read_json(path: Path, root: Path):
    checked(path, root)
    if path.stat().st_size > 16 * 1024 * 1024:
        raise ValueError(f"Cache metadata is too large: {path}")
    return json.loads(path.read_text(encoding="utf-8"))


def write_json(path: Path, value, root: Path):
    temp = checked(path.with_name(path.name + "." + uuid.uuid4().hex + ".tmp"), root)
    try:
        temp.write_text(json.dumps(value) + "\n", encoding="utf-8")
        temp.replace(checked(path, root))
    finally:
        temp.unlink(missing_ok=True)


def checked(path: Path, root: Path) -> Path:
    """Keep every mutation inside the named root, without traversing links."""
    path = path.absolute()
    root = root.resolve()
    # absolute() preserves '..'. Reject it before the lexical containment and
    # link checks, rather than resolving away a link followed by a parent hop.
    if ".." in path.parts:
        raise ValueError(f"Cache paths with parent traversal are not supported: {path}")
    if path == root or not path.is_relative_to(root):
        raise ValueError(f"Cache path is outside its owning directory: {path}")
    node = root
    for part in path.relative_to(root).parts:
        node /= part
        try:
            info = node.lstat()
        except FileNotFoundError:
            continue
        if stat.S_ISLNK(info.st_mode) or getattr(info, "st_file_attributes", 0) & 0x400:
            raise ValueError(f"Cache links and reparse points are not supported: {node}")
    return path


def tree_files(path: Path, root: Path) -> list[Path]:
    checked(path, root)
    if path.is_file():
        return [path]
    files = []
    def failed(error):
        raise error
    for parent, directories, names in os.walk(path, followlinks=False, onerror=failed):
        # Validate ancestors once per directory, then inspect each entry without
        # following it. Rechecking every ancestor for every native object file
        # made large build-output scans perform millions of redundant lstats.
        checked(Path(parent), root)
        for name in directories + names:
            entry = Path(parent) / name
            info = entry.lstat()
            if stat.S_ISLNK(info.st_mode) or getattr(info, "st_file_attributes", 0) & 0x400:
                raise ValueError(f"Cache links and reparse points are not supported: {entry}")
        files.extend(Path(parent) / name for name in names)
    return files


def measure(paths: list[Path], root: Path) -> dict:
    """Count hardlinks once, and exclude content with links outside this plan.

    These are file-content sizes, not allocated clusters. A free-space delta is
    reported separately because concurrent disk activity makes it observational.
    Use stat(), not scandir's cached Windows stat (which has zero file IDs).
    """
    identities = {}
    logical = 0
    for path in paths:
        for file in tree_files(path, root):
            info = file.stat()
            logical += info.st_size
            key = (info.st_dev, info.st_ino) if info.st_ino else str(file)
            row = identities.setdefault(key, [info.st_size, info.st_nlink, 0])
            row[2] += 1
    return {"logicalBytes": logical, "uniqueBytes": sum(row[0] for row in identities.values()),
            "reclaimableBytesEstimate": sum(row[0] for row in identities.values() if row[2] >= row[1])}


@contextmanager
def file_lock(path: Path, root: Path):
    handle = checked(path, root).open("a+b")
    acquired = False
    try:
        handle.seek(0)
        try:
            if os.name == "nt":
                import msvcrt
                msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
            else:
                import fcntl
                fcntl.flock(handle.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
            acquired = True
        except OSError:
            pass
        yield acquired
    finally:
        try:
            if acquired:
                handle.seek(0)
                if os.name == "nt":
                    import msvcrt
                    msvcrt.locking(handle.fileno(), msvcrt.LK_UNLCK, 1)
                else:
                    import fcntl
                    fcntl.flock(handle.fileno(), fcntl.LOCK_UN)
        finally:
            handle.close()


def is_cargo_target(path: Path, root: Path) -> bool:
    """Recognize an independently initialized Cargo cache, never just its name."""
    path = checked(path, root)
    if not path.is_dir():
        return False
    marker = checked(path / "CACHEDIR.TAG", root)
    info = checked(path / ".rustc_info.json", root)
    if not marker.is_file() or not info.is_file():
        return False
    with marker.open("rb") as stream:
        return stream.read(43) == b"Signature: 8a477f597d28d172789f06886806bc55"


def registered_targets(root: Path) -> list[Path]:
    """Include independent Cargo experiments and per-revision Crubit caches."""
    root = root.resolve()
    targets = [checked(root / name, root) for name in REGISTERED_TARGETS]
    for name in ("target", ".tools/crubit"):
        parent = checked(root / name, root)
        if not parent.is_dir():
            continue
        for child in sorted(parent.iterdir()):
            if name != "target" and not re.fullmatch(r"[0-9a-f]{12}", child.name):
                continue
            try:
                if is_cargo_target(child, root) and related_profiles(child, root):
                    targets.append(child)
            except (OSError, ValueError):
                # Unrecognized, linked or unreadable directories stay outside
                # discovery. Explicit targets still receive strict validation.
                continue
    return sorted(set(targets))


def related_profiles(target: Path, root: Path) -> list[Path]:
    """Only inspect Cargo layouts directly below a target root or target triple."""
    result = []
    if not target.is_dir():
        return result
    parents = [target]
    for child in target.iterdir():
        if re.fullmatch(r"[A-Za-z0-9_]+(?:-[A-Za-z0-9_]+){2,}", child.name):
            checked(child, root)
            if child.is_dir() and not is_cargo_target(child, root):
                parents.append(child)
    for parent in parents:
        for name in PROFILES:
            profile = checked(parent / name, root)
            if has_artifacts(profile, root):
                result.append(profile)
    return sorted(result)


def has_artifacts(profile: Path, root: Path) -> bool:
    """Also discover classic Cargo and unfinished whole-profile deletions."""
    if not profile.is_dir():
        return False
    if checked(profile / "build", root).is_dir():
        return True
    if checked(profile / ".fingerprint", root).is_dir() and checked(profile / "deps", root).is_dir():
        return True
    trash = checked(profile / ".transmog-cache-trash", root)
    return trash.is_dir() and any(trash.iterdir())


def fingerprint_dirs(profile: Path, root: Path):
    """Visit per-unit fingerprints, reporting unrecognized entries without following links."""
    build = checked(profile / "build", root)
    if build.is_dir():
        for package in build.iterdir():
            if package.name == PIN:
                continue
            try:
                if not re.fullmatch(r"[A-Za-z0-9_-]+", package.name) or not checked(package, root).is_dir():
                    yield package
                    continue
                units = list(package.iterdir())
            except (OSError, ValueError):
                yield package
                continue
            for unit in units:
                if unit.name == PIN:
                    continue
                try:
                    if re.fullmatch(r"[0-9a-f]{16}", unit.name) and checked(unit, root).is_dir():
                        yield checked(unit / "fingerprint", root)
                        continue
                except (OSError, ValueError):
                    pass
                yield unit


def unit_identity(directory: Path):
    """Return the package/hash only for a recognized fingerprint location."""
    if (directory.name == "fingerprint" and directory.parent.parent.parent.name == "build"
            and re.fullmatch(r"[0-9a-f]{16}", directory.parent.name)
            and re.fullmatch(r"[A-Za-z0-9_-]+", directory.parent.parent.name)):
        return directory.parent.parent.name, directory.parent.name
    return None


def unit_key(directory: Path, profile: Path) -> str:
    """Namespace fingerprints by their owning package and unit hash."""
    return directory.relative_to(profile).as_posix()


def successful_uses(profile: Path, root: Path) -> dict:
    try:
        data = read_json(profile / USAGE, root)
        if data.get("schema") == 1 and isinstance(data.get("units"), dict):
            return data["units"]
    except (OSError, ValueError, AttributeError, RecursionError):
        pass
    return {}


def last_use(directory: Path, uses: dict, root: Path) -> float:
    """Only trust use records whose fingerprint still matches this unit."""
    try:
        profile = directory.parents[3]
        row = uses[unit_key(directory, profile)]
        when = row["lastSuccessfulUse"]
        if not isinstance(when, (int, float)) or not math.isfinite(when):
            return 0
        fingerprints = [p for p in directory.iterdir() if p.name == row["stem"]]
        if (len(fingerprints) == 1 and checked(fingerprints[0], root).stat().st_size == 16
                and fingerprints[0].read_text() == row["fingerprint"]):
            return when
    except (KeyError, OSError, TypeError, ValueError):
        pass
    return 0


@contextmanager
def cargo_locks(profile: Path, root: Path):
    """Take all three profile locks used by the pinned Cargo, without waiting.

    Cargo creates these locks in each profile directory:
    https://doc.rust-lang.org/stable/nightly-rustc/src/cargo/compiler/layout.rs.html
    An exclusive lock on its first byte conflicts with Cargo's Windows range.
    """
    with ExitStack() as stack:
        yield all(stack.enter_context(file_lock(profile / name, root)) for name in LOCKS)


def compiler_output(path: Path, root: Path) -> bool:
    if path.is_file():
        suffix = "".join(path.suffixes)
        return suffix in SUFFIXES or CODEGEN_OBJECT.fullmatch(suffix) is not None
    if not RUSTC_SCRATCH.fullmatch(path.name) or not checked(path, root).is_dir():
        return False
    # A stopped rustc can leave its private linker or metadata directory in out/.
    return all(checked(entry, root).is_file() and (
        entry.name in {PIN, "full.rmeta", "lib.rmeta", "lib.rmeta-link", "linker-arguments", "symbols.o"}
        or NATVIS.fullmatch(entry.name)
    ) for entry in path.iterdir())


def rust_target_name(stem: str) -> str | None:
    for prefix in RUST_TARGET_PREFIXES:
        if stem.startswith(prefix) and re.fullmatch(r"[A-Za-z0-9_-]+", name := stem[len(prefix):]):
            return name.replace("-", "_")
    return None


def is_cargo_invocation_stamp(path: Path, root: Path) -> bool:
    path = checked(path, root)
    return (path.is_file() and path.stat().st_size == len(CARGO_INVOCATION_STAMP)
            and path.read_bytes() == CARGO_INVOCATION_STAMP)


def interrupted_target(directory: Path, root: Path, stem: str | None = None) -> str | None:
    """Identify the Rust target of a compile without a success fingerprint."""
    entries = {entry.name: entry for entry in directory.iterdir() if entry.name != PIN}
    invoked = entries.pop("invoked.timestamp", None)
    if invoked is None or not is_cargo_invocation_stamp(invoked, root):
        return None
    if stem is None:
        if len(entries) != 1:
            return None
        diagnostic = next(iter(entries))
        if not diagnostic.startswith("output-"):
            return None
        stem = diagnostic.removeprefix("output-")
        expected = {diagnostic}
    else:
        # A failed rebuild can leave the previous metadata and dep-info beside
        # the truncated success marker for the same target.
        expected = {stem, f"{stem}.json", f"dep-{stem}", f"output-{stem}"}
    if all(name in expected and checked(path, root).is_file() for name, path in entries.items()):
        return rust_target_name(stem)
    return None


def interrupted_output_matches(path: Path, target: str, unit_hash: str) -> bool:
    stem, _, suffix = path.name.partition(".")
    return (stem.endswith("-" + unit_hash)
            or stem.replace("-", "_") == target
            and (suffix == "d" or CODEGEN_OBJECT.fullmatch("." + suffix) is not None))


def variants(profile: Path, root: Path, retained=None, pinned_paths=None, interrupted=None):
    """Group completed Cargo units and optionally collect interrupted Rust units."""
    groups = defaultdict(list)
    target_owners = defaultdict(set)
    uses = successful_uses(profile, root)

    def skipped(path, reason):
        if retained is not None:
            retained.append({"paths": [str(path.relative_to(root))], "reason": reason})

    for directory in fingerprint_dirs(profile, root):
        identity = unit_identity(directory)
        if not identity or not directory.is_dir():
            skipped(directory, "unknown fingerprint layout")
            continue
        try:
            checked(directory, root)
            metadata = list(directory.glob("*.json"))
            target = interrupted_target(directory, root) if not metadata and interrupted is not None else None
            if target is None:
                if len(metadata) != 1 or checked(metadata[0], root).stat().st_size > 1024 * 1024:
                    skipped(directory, "unknown fingerprint metadata")
                    continue
                data = json.loads(metadata[0].read_text(encoding="utf-8"))
                if not isinstance(data, dict) or not all(
                    key in data for key in ("rustc", "target", "profile", "deps")
                ):
                    skipped(directory, "unknown fingerprint metadata")
                    continue
                stem = metadata[0].stem
                if stem.startswith(("build-script-", "run-build-script-")):
                    continue
                digest = checked(directory / stem, root)
                if not digest.is_file():
                    skipped(directory, "missing completion fingerprint")
                    continue
                size = digest.stat().st_size
                if size == 0 and interrupted is not None:
                    target = interrupted_target(directory, root, stem)
                if target is None and (size != 16 or not re.fullmatch(rb"[0-9a-f]{16}", digest.read_bytes())):
                    skipped(directory, "invalid completion fingerprint")
                    continue
            unit = directory.parent
            output = checked(unit / "out", root)
            artifacts = [path for path in output.iterdir() if path.name != PIN] if output.is_dir() else []
            if not artifacts or not all(compiler_output(path, root) for path in artifacts):
                skipped(directory, "unknown or unmatched artifact layout")
                continue
            output_files = [path for path in artifacts if path.is_file()]
            if target is not None and any(not interrupted_output_matches(path, target, identity[1])
                                          for path in output_files):
                skipped(directory, "unmatched interrupted output")
                continue
            if target is None and not output_files:
                skipped(directory, "no compiler artifacts")
                continue
            paths = [unit]
            if any(p.name not in {"fingerprint", "out", PIN} for p in unit.iterdir()):
                skipped(directory, "unknown unit layout")
                continue
            files = tree_files(unit, root)
            if pinned_paths is not None and any(file.name == PIN for file in files):
                pinned_paths.update(paths)
            newest = max(file.stat().st_mtime for file in files)
            if target is not None:
                newest = max(newest, unit.stat().st_mtime, directory.stat().st_mtime, output.stat().st_mtime,
                             *(path.stat().st_mtime for path in artifacts if path.is_dir()))
                interrupted.append((newest, unit))
                continue
            newest = max(newest, last_use(directory, uses, root))
            # Metadata-only checks must not displace the retained rlib/PDB
            # builds merely because `cargo check` ran more recently.
            linked = any("".join(p.suffixes) in
                         {"", ".rlib", ".pdb", ".exe", ".dll", ".so", ".dylib", ".a", ".lib"}
                         for p in output_files)
            key = (identity[0], stem, "linked" if linked else "metadata")
            groups[key].append((newest, paths))
            # Ambiguous test/build-script target names are not grouped together
            # when identifying independently hashed incremental caches.
            dep_name = rust_target_name(stem)
            if dep_name:
                target_owners[dep_name].add(identity[0])
        except (OSError, ValueError, RecursionError):
            skipped(directory, "unreadable or unsafe fingerprint")
            continue
    incremental = checked(profile / "incremental", root)
    if incremental.is_dir():
        for directory in incremental.iterdir():
            match = INCREMENTAL.fullmatch(directory.name)
            if not match or not directory.is_dir() or len(target_owners[match[1]]) != 1:
                continue
            try:
                checked(directory, root)
                sessions = list(directory.iterdir())
                newest = max([directory.stat().st_mtime, *[p.lstat().st_mtime for p in sessions]])
                groups[(match[1], "incremental")].append((newest, [directory]))
            except (OSError, ValueError):
                continue
    return groups


def delete_staged(path: Path):
    def retry_readonly(function, name, error):
        if os.name == "nt" and function is os.unlink and isinstance(error[1], PermissionError):
            info = os.lstat(name)
            # Read-only Git packs are common in native build outputs. Changing
            # the attribute on a shared inode would affect the retained copy.
            if (info.st_nlink == 1 and info.st_file_attributes & stat.FILE_ATTRIBUTE_READONLY
                    and not info.st_file_attributes & stat.FILE_ATTRIBUTE_REPARSE_POINT):
                os.chmod(name, stat.S_IWRITE)
                function(name)
                return
        raise error[1]

    shutil.rmtree(path, onerror=retry_readonly)


def remove_variant(paths: list[Path], profile: Path, root: Path) -> int:
    """Move the complete group before deletion; roll back a failed move.

    Cargo units move atomically with their fingerprints, forcing recompilation.
    A loaded Windows binary can refuse a move; rollback restores metadata last.
    """
    files = [file for path in paths for file in tree_files(path, root)]
    size = sum(file.stat().st_size for file in files)
    trash = checked(profile / ".transmog-cache-trash" / uuid.uuid4().hex, root)
    trash.mkdir(parents=True)
    moved = []
    try:
        ordered = sorted(paths, key=lambda item: not item.is_dir())
        # Separate destinations also make interrupted staging recoverable.
        destinations = [trash / str(index) / path.name for index, path in enumerate(ordered)]
        write_json(trash / "manifest.json", {"schema": 1, "paths": [str(p.relative_to(root)) for p in ordered]}, root)
        for path, destination in zip(ordered, destinations):
            checked(path, root)
            checked(destination, root).parent.mkdir()
            path.rename(destination)
            moved.append((path, destination))
    except (OSError, ValueError):
        for original, destination in reversed(moved):
            checked(destination, root).rename(checked(original, root))
        shutil.rmtree(trash)
        raise
    tree_files(trash, root)
    delete_staged(checked(trash, root))
    return size


def recover_trash(profile: Path, root: Path) -> tuple[int, list[str]]:
    """Finish deleting safely staged groups while the owning lease is held."""
    trash = checked(profile / ".transmog-cache-trash", root)
    size = 0
    errors = []
    if trash.is_dir():
        for directory in trash.iterdir():
            if re.fullmatch(r"[0-9a-f]{32}", directory.name) and directory.is_dir():
                try:
                    files = tree_files(directory, root)
                    item_size = sum(file.stat().st_size for file in files)
                    delete_staged(checked(directory, root))
                    size += item_size
                except (OSError, ValueError) as error:
                    errors.append(str(error))
    return size, errors


def unfinished_without_metadata(directory: Path, root: Path) -> bool:
    """Recognize Cargo scaffolds and incomplete compiles without recorded dependencies."""
    identity = unit_identity(directory)
    if identity is None:
        return False
    unit_entries = {path.name for path in directory.parent.iterdir()} - {PIN}
    if not unit_entries or not unit_entries <= {"fingerprint", "out", "run"}:
        return False
    output = checked(directory.parent / "out", root)
    if ("out" in unit_entries and not output.is_dir()
            or "fingerprint" in unit_entries and not directory.is_dir()):
        return False
    artifacts = [checked(path, root) for path in output.iterdir() if path.name != PIN] if output.is_dir() else []
    entries = {path.name for path in directory.iterdir()} - {PIN} if directory.is_dir() else set()
    if "run" in unit_entries:
        run = checked(directory.parent / "run", root)
        return not entries and not artifacts and run.is_dir() and all(
            path.name == PIN or (path.name == "invoked.timestamp" and is_cargo_invocation_stamp(path, root))
            for path in run.iterdir()
        )
    if not entries:
        return not artifacts
    target = interrupted_target(directory, root)
    if target is not None:
        return all(compiler_output(path, root) and (
            path.is_dir() or interrupted_output_matches(path, target, identity[1])
        ) for path in artifacts)
    if entries != {"invoked.timestamp"}:
        return False
    # Cargo can stop after writing dep-info but before writing diagnostics.
    return (is_cargo_invocation_stamp(directory / "invoked.timestamp", root)
            and all(path.is_file() and re.fullmatch(rf"[A-Za-z0-9_-]+-{identity[1]}\.d", path.name)
                    for path in artifacts))


def build_script_variants(profile: Path, profiles: list[Path], root: Path, pinned_paths=None):
    """Index Cargo's full fingerprint graph before considering native outputs.

    Cargo serializes the fingerprint file as little-endian hexadecimal; JSON
    dependency records contain the same u64. Equal/ambiguous hashes retain all
    matching units. Unknown nonempty layouts disable this optional tier.
    """
    nodes = {}
    hashes = defaultdict(set)
    groups = defaultdict(list)
    unknown = []
    incomplete = set()
    candidates = []
    uses = successful_uses(profile, root)
    for owner in profiles:
        for directory in fingerprint_dirs(owner, root):
            try:
                checked(directory, root)
                # V8 keeps a lock at profile/build rather than in a Cargo unit.
                if directory == owner / "build" / "v8.fslock" and directory.is_file():
                    continue
                metadata = list(directory.glob("*.json")) if directory.is_dir() else []
                if not metadata and unfinished_without_metadata(directory, root):
                    continue
                if len(metadata) != 1 or not unit_identity(directory):
                    unknown.append(str(directory.relative_to(root)))
                    continue
                data = read_json(metadata[0], root)
                stem = metadata[0].stem
                fingerprint = checked(directory / stem, root)
                if not fingerprint.is_file() or not isinstance(data, dict) or not all(
                        key in data for key in ("rustc", "target", "profile", "deps")):
                    raise ValueError("Unrecognized fingerprint")
                deps = data["deps"]
                if not isinstance(deps, list) or any(not isinstance(d, list) or len(d) != 4 or
                                                     type(d[3]) is not int or not 0 <= d[3] < 2**64 for d in deps):
                    raise ValueError("Unrecognized dependencies")
                nodes[directory] = [d[3] for d in deps]
                native = stem.startswith(("build-script-", "run-build-script-"))
                size = fingerprint.stat().st_size
                if size == 0 and (native or rust_target_name(stem) is not None):
                    # Cargo truncated the success marker. Keep its recorded
                    # dependencies reachable without inventing an incoming hash.
                    incomplete.add(directory)
                    continue
                if size != 16 or not re.fullmatch(r"[0-9a-f]{16}", digest := fingerprint.read_text(encoding="ascii")):
                    raise ValueError("Unrecognized fingerprint digest")
                hashes[int.from_bytes(bytes.fromhex(digest), "little")].add(directory)
                if owner != profile or not native:
                    continue
                build = checked(directory.parent, root)
                if not build.is_dir():
                    continue
                if any(p.name not in {"fingerprint", "out", "run", PIN} for p in build.iterdir()):
                    raise ValueError("Unrecognized build-script unit layout")
                candidates.append((directory, build, stem))
            except (OSError, ValueError, KeyError, TypeError, RecursionError):
                unknown.append(str(directory.relative_to(root)))
    # A single unknown unit prevents native pruning. Establish graph validity
    # before walking potentially enormous native source/object trees for ages.
    if not unknown:
        for directory, build, stem in candidates:
            try:
                paths = [build]
                files = [file for path in paths for file in tree_files(path, root)]
                if pinned_paths is not None and any(file.name == PIN for file in files):
                    pinned_paths.update(paths)
                newest = max(last_use(directory, uses, root), *[p.stat().st_mtime for p in files])
                package = unit_identity(directory)[0]
                groups[(package, stem)].append((newest, paths))
            except (OSError, ValueError):
                unknown.append(str(directory.relative_to(root)))
    return groups, nodes, hashes, incomplete, unknown


def native_removal_order(candidates, nodes, hashes):
    """A native unit can be removed only after its selected consumers."""
    order = TopologicalSorter()
    for consumer in candidates:
        order.add(consumer)
        for digest in nodes[consumer]:
            for dependency in hashes[digest] & candidates.keys():
                if dependency != consumer:
                    order.add(dependency, consumer)
    try:
        order.prepare()
    except CycleError:
        # Ambiguous fingerprint hashes can form cycles. Process only the
        # candidates whose order can still be established.
        pass
    ready_to_remove = []
    while order.is_active():
        ready = order.get_ready()
        ready_to_remove.extend(ready)
        order.done(*ready)
    return ready_to_remove


def pinned(paths: list[Path], root: Path) -> bool:
    visited = set()
    for path in paths:
        scope = path if path.is_dir() else path.parent
        for ancestor in (scope, *scope.parents):
            if ancestor in visited or not (ancestor == root or ancestor.is_relative_to(root)):
                continue
            visited.add(ancestor)
            if checked(ancestor / PIN, root).exists():
                return True
        if re.fullmatch(r"[0-9a-f]{16}", path.name) and path.parent.parent.name == "build":
            if any(checked(path / name / PIN, root).exists() for name in ("fingerprint", "out", "run")):
                return True
    return False


def maintain(root: Path, target: Path | None = None, *, apply=False, daily=False,
             keep=KEEP, min_age_hours=24, min_free_gib=20, now=None,
             profile_name="debug", target_triple=None, purge_incremental=False,
             build_scripts=False, purge_interrupted=False) -> dict:
    if keep < 1 or min_age_hours < 0 or min_free_gib < 0 or not all(
        math.isfinite(value) for value in (min_age_hours, min_free_gib)
    ):
        raise ValueError("Retention and age/space limits must be nonnegative; keep must be positive.")
    root = root.resolve()
    target = checked(target or root / "target", root)
    if profile_name not in PROFILES or target_triple is not None and not re.fullmatch(
        r"[A-Za-z0-9_]+(?:-[A-Za-z0-9_]+){2,}", target_triple
    ):
        raise ValueError("Select a supported Cargo profile and a valid target triple.")
    profile_parent = checked(target / target_triple, root) if target_triple else target
    if target_triple and is_cargo_target(profile_parent, root):
        # Triple-shaped independent targets have their own profile locks and
        # are deliberately excluded from the parent's dependency scan.
        target = profile_parent
    profile = checked(profile_parent / profile_name, root)
    report = {"status": "missing", "profile": str(profile.relative_to(root)), "variants": 0,
              "bytes": 0, "logicalBytes": 0, "uniqueBytes": 0, "reclaimableBytesEstimate": 0,
              "removedLogicalBytes": 0, "errors": [], "candidates": [], "details": [], "retained": []}
    if not has_artifacts(profile, root):
        return report
    now = time.time() if now is None else now
    emergency = shutil.disk_usage(target).free < min_free_gib * 1024**3
    stamp = checked(profile / ".transmog-cache-maintenance.json", root)
    profiles = related_profiles(target, root)
    with ExitStack() as stack:
        # Host build scripts/proc macros can be reused by cross-target builds.
        # Lock every related host/target profile before scanning any of them.
        for owner in profiles:
            if not stack.enter_context(cargo_locks(owner, root)):
                report.update(status="busy", busyProfile=str(owner.relative_to(root)))
                return report
        # Independent caches discovered under target/ still inherit a pin on
        # that containing scope. Explicit selection must respect it as well.
        scopes = [ancestor for ancestor in (profile, *profile.parents)
                  if ancestor == root or ancestor.is_relative_to(root)]
        if any(checked(scope / PIN, root).exists() for scope in scopes):
            report["status"] = "pinned"
            return report
        report["freeBytesBefore"] = shutil.disk_usage(target).free
        if apply:
            recovered, errors = recover_trash(profile, root)
            report["recoveredTrashLogicalBytes"] = recovered
            report["errors"].extend(errors)
        policy = [keep, min_age_hours, min_free_gib, purge_incremental, build_scripts, purge_interrupted]
        if daily and not emergency:
            try:
                data = read_json(stamp, root)
                last = data["lastRun"]
                if data.get("policy") == policy and isinstance(last, (int, float)) and 0 <= now - last < DAY:
                    report["status"] = "recent"
                    return report
            except (OSError, ValueError, KeyError, TypeError):
                pass
        cutoff = now - (0 if emergency else min_age_hours * 3600)
        report["status"] = "applied" if apply else "preview"
        plan = []
        # The existing safe scans also collect nested pins; native trees need
        # no second traversal solely to protect an atomic unit from deletion.
        pinned_paths = set()

        def choose(groups, category):
            for choices in groups.values():
                for index, (newest, paths) in enumerate(sorted(choices, key=lambda item: item[0], reverse=True)):
                    reason = None
                    if any(path in pinned_paths for path in paths) or pinned(paths, root):
                        reason = "pinned"
                    elif index < keep:
                        reason = "retention"
                    elif newest > cutoff:
                        reason = "recent"
                    if reason:
                        report["retained"].append({"paths": [str(p.relative_to(root)) for p in paths], "reason": reason})
                    else:
                        plan.append((newest, paths, category))

        interrupted = [] if purge_interrupted else None
        ordinary = variants(profile, root, report["retained"], pinned_paths, interrupted)
        for newest, unit in interrupted or ():
            if unit in pinned_paths or pinned([unit], root):
                reason = "pinned"
            elif newest > min(cutoff, now - DAY):
                reason = "recent interrupted build"
            else:
                plan.append((newest, [unit], "interrupted build"))
                continue
            report["retained"].append({"paths": [str(unit.relative_to(root))], "reason": reason})
        if purge_incremental:
            ordinary = {k: v for k, v in ordinary.items() if k[-1] != "incremental"}
        choose(ordinary, "artifact")
        if purge_incremental:
            incremental = checked(profile / "incremental", root)
            if incremental.is_dir():
                for directory in incremental.iterdir():
                    if not INCREMENTAL.fullmatch(directory.name) or not directory.is_dir():
                        report["retained"].append({"paths": [str(directory.relative_to(root))], "reason": "unknown layout"})
                        continue
                    checked(directory, root)
                    if pinned([directory], root):
                        report["retained"].append({"paths": [str(directory.relative_to(root))], "reason": "pinned"})
                    else:
                        plan.append((directory.stat().st_mtime, [directory], "incremental purge"))
        if build_scripts:
            groups, nodes, hashes, incomplete, unknown = build_script_variants(profile, profiles, root, pinned_paths)
            if unknown:
                report["retained"].append({"paths": [str((profile / "build").relative_to(root))],
                                            "reason": "incomplete fingerprint graph", "unknownUnits": unknown})
            else:
                choose(groups, "build script")
                owners = {node.parent: node for node in nodes}
                selected = {owners[p] for _, paths, _ in plan for p in paths if p in owners}
                pending = list((set(nodes) - selected) | incomplete)
                reachable = set(pending)
                while pending:
                    for digest in nodes[pending.pop()]:
                        for dependency in hashes[digest] - reachable:
                            reachable.add(dependency)
                            pending.append(dependency)
                filtered = []
                native = {}
                for item in plan:
                    if item[2] != "build script":
                        filtered.append(item)
                        continue
                    node = owners[item[1][0]]
                    if node in reachable:
                        report["retained"].append({"paths": [str(p.relative_to(root)) for p in item[1]], "reason": "retained dependency"})
                    else:
                        native[node] = item
                ordered = native_removal_order(native, nodes, hashes)
                for node in ordered:
                    filtered.append(native.pop(node))
                for _, paths, _ in native.values():
                    report["retained"].append({"paths": [str(p.relative_to(root)) for p in paths],
                                                "reason": "unresolved native dependency order"})
                plan = filtered
        elif (profile / "build").is_dir():
            report["retained"].append({"paths": [str((profile / "build").relative_to(root))],
                                        "reason": "build-script cleanup not selected"})
        accepted = []
        uses = successful_uses(profile, root)
        for newest, paths, category in plan:
            try:
                sizes = measure(paths, root)
                report["details"].append({"paths": [str(p.relative_to(root)) for p in paths], "category": category,
                                          "lastModifiedOrUsed": newest,
                                          "lastSuccessfulUse": max((last_use(p / "fingerprint", uses, root)
                                                                     for p in paths if (p / "fingerprint").is_dir()), default=0) or None,
                                          **sizes})
                report["candidates"].append([str(p.relative_to(root)) for p in paths])
                accepted.extend(paths)
            except (OSError, ValueError) as error:
                report["errors"].append(str(error))
        report.update(measure(accepted, root))
        report["bytes"] = report["logicalBytes"]
        for detail in report["details"]:
            paths = detail["paths"]
            try:
                # Native reachability was calculated assuming other selected
                # units were removed. Ordinary units can still be cleaned.
                if apply and report["errors"] and detail["category"] == "build script":
                    report["retained"].append({"paths": paths, "reason": "earlier cleanup failed"})
                    continue
                if apply:
                    report["removedLogicalBytes"] += remove_variant([root / p for p in paths], profile, root)
                report["variants"] += 1
            except (OSError, ValueError) as error:
                report["errors"].append(str(error))
        if apply:
            report["bytes"] = report["removedLogicalBytes"]
        report["freeBytesAfter"] = shutil.disk_usage(target).free
        report["observedFreeBytesChange"] = report["freeBytesAfter"] - report["freeBytesBefore"]
        if apply and daily and not report["errors"]:
            write_json(stamp, {"lastRun": now, "policy": policy}, root)
    return report


def automatic(environment, *, root=None, arguments=None):
    """A failed/busy maintenance check never prevents the requested build."""
    from repo_tools import ROOT
    root = ROOT if root is None else root
    if environment.get("TRANSMOG_BUILD_CACHE_TRIM") == "0" or environment.get("CI"):
        return
    if environment.get("CARGO_BUILD_BUILD_DIR") or arguments and any(
        str(arg).startswith(("--target-dir", "--manifest-path", "--config", "--profile", "-Z", "-C")) for arg in arguments
    ):
        return
    target = Path(environment.get("CARGO_TARGET_DIR", root / "target"))
    if not target.is_absolute():
        target = root / target
    try:
        target = checked(target, root)
    except (OSError, ValueError):
        return
    try:
        report = maintain(root, target, apply=True, daily=True)
        if report["status"] == "applied" and report["variants"]:
            print(f"Build cache: removed {report['variants']} older variants "
                  f"({report['removedLogicalBytes'] / 1024**3:.2f} GiB of file content); "
                  f"kept the newest {KEEP}.", file=sys.stderr)
        for error in report["errors"]:
            print(f"Build cache maintenance skipped an item: {error}", file=sys.stderr)
    except (OSError, ValueError) as error:
        print(f"Build cache maintenance skipped: {error}", file=sys.stderr)


def is_build_command(arguments) -> bool:
    """Recognize the command after Cargo's optional toolchain/global flags."""
    args = iter(map(str, arguments))
    for argument in args:
        if argument in {"--color", "--config", "--manifest-path", "--target-dir", "-C"}:
            next(args, None)
        elif argument.startswith(("-", "+")):
            continue
        else:
            return argument in {"build", "check", "clippy", "test", "run", "bench", "doc", "rustc", "rustdoc",
                                "b", "c", "t", "r", "d"}
    return False
