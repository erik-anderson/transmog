"""Whole-profile cleanup and downloaded release payloads for clean-disk."""
from contextlib import ExitStack
import re
import time

from build_cache import (DAY, PIN, USAGE, SUFFIXES, cargo_locks, checked, file_lock,
                         measure, read_json, recover_trash, related_profiles, remove_variant, tree_files)
from v8_cache import pinned_scope

SAMPLE = "examples/dotnet-embedding/Transmog.Embedding.Sample"
MANAGED_PROJECTS = {
    SAMPLE: "Transmog.Embedding.Sample.dll",
    "sdk/managed": "Transmog.Sdk.dll",
    "sdk/tests/managed-body-reader": "BodyReaderContract.dll",
}


def report_for(path, root):
    return dict(profile=str(path.relative_to(root)), status="skipped", candidates=[], retained=[],
                errors=[], logicalBytes=0, reclaimableBytesEstimate=0, removedLogicalBytes=0)


def purge_group(parent, paths, root, report, apply):
    """Stage one complete set under the owner's lock. Never move lock files."""
    report["status"] = "applied" if apply else "preview"
    if apply:
        recovered, errors = recover_trash(parent, root)
        report["recoveredTrashLogicalBytes"] = recovered
        report["errors"].extend(errors)
    if not paths or report["errors"]:
        return
    report.update(measure(paths, root))
    report["candidates"].append([str(p.relative_to(root)) for p in paths])
    if apply:
        report["removedLogicalBytes"] = remove_variant(paths, parent, root)


def cargo_output(path):
    if path.is_dir():
        return path.name in {"build", ".fingerprint", "deps", "examples", "incremental",
                             "gn_out", "bundle", "nsis"}
    if path.name in {USAGE, ".transmog-cache-maintenance.json"}:
        return True
    return (path.suffix in SUFFIXES and
            (path.suffix or path.name.startswith("transmog") or path.with_suffix(".d").is_file()) and
            re.fullmatch(r"[A-Za-z0-9_-]+(?:\.[a-z0-9]+)*", path.name))


def reset_profile(root, target, profile, apply):
    """Clear release, or a stale legacy profile whose units cannot be pruned separately."""
    report = report_for(profile, root)
    legacy = profile.name != "release"
    report["category"] = "stale legacy Cargo" if legacy else "release"
    try:
        with ExitStack() as stack:
            owners = related_profiles(target, root)
            if profile not in owners:
                return report
            for owner in owners:
                if not stack.enter_context(cargo_locks(owner, root)):
                    report["status"] = "busy"
                    return report
            if pinned_scope(profile, root):
                report["status"] = "pinned"
                return report
            paths = [p for p in profile.iterdir() if cargo_output(checked(p, root))]
            files = [f for p in paths for f in tree_files(p, root)]
            if any(f.name == PIN for f in files):
                report["status"] = "pinned"
                return report
            classic = any(re.fullmatch(r"[\w-]+-[0-9a-f]{16}", f.parent.name)
                          and f.parent.parent == profile / ".fingerprint" for f in files)
            if legacy:
                # Classic Cargo has sibling .fingerprint and deps directories.
                # Never discard a recently used mixed-layout build.
                if not classic:
                    return None
                cutoff = time.time() - 14 * DAY
                if any(f.stat().st_mtime > cutoff for f in files):
                    return None
            elif not classic and not any(
                f.parent.name == "fingerprint" and re.fullmatch("[0-9a-f]{16}", f.parent.parent.name)
                and f.parents[3] == profile / "build" for f in files
            ):
                report["retained"].append({"reason": "unrecognized release layout"})
                paths = []
            purge_group(profile, paths, root, report, apply)
    except (ValueError, OSError) as error:
        report["errors"].append(str(error))
    return report


def sdk_roots(root):
    sdk = checked(root / ".local/sdk", root)
    if sdk.is_dir():
        for host in sdk.iterdir():
            if re.fullmatch(r"[A-Za-z0-9_]+(?:-[A-Za-z0-9_]+){2,}", host.name):
                yield host, None
    for project, assembly in MANAGED_PROJECTS.items():
        for folder in ("bin", "obj"):
            yield root / project / folder, assembly


def recognized_sdk_release(release, assembly, files, root):
    if assembly:
        return any(f.name == assembly and f.parent.parent == release
                   and f.parent.name.startswith("net") for f in files)
    receipt = release / "install/share/transmog/build.json"
    data = read_json(receipt, root) if receipt in files else None
    return (isinstance(data, dict) and data.get("configuration") == "Release"
            and data.get("target") == release.parent.name)


def clean_sdk_releases(root, apply):
    for parent, assembly in sdk_roots(root):
        release = parent / "Release"
        report = report_for(release, root)
        try:
            if not checked(parent, root).is_dir():
                continue
            exists = checked(release, root).is_dir()
            if not exists and not checked(parent / ".transmog-cache-trash", root).is_dir():
                continue
            with file_lock(parent / ".transmog-cleanup.lock", root) as acquired:
                if not acquired:
                    report["status"] = "busy"
                elif pinned_scope(release, root):
                    report["status"] = "pinned"
                elif not exists:
                    purge_group(parent, [], root, report, apply)
                else:
                    files = tree_files(release, root)
                    if any(f.name == PIN for f in files):
                        report["status"] = "pinned"
                    elif recognized_sdk_release(release, assembly, files, root):
                        purge_group(parent, [release], root, report, apply)
                    else:
                        report["retained"].append({"reason": "unrecognized SDK output"})
        except (ValueError, OSError) as error:
            report["errors"].append(str(error))
        yield report


def review_roots(root):
    for name, pattern in (
        ("artifacts", r"release-review-\d+\.\d+\.\d+(?:-[\w.-]+)?"),
        (".local", r"canary-(?:\d+(?:-replacement)?-(?:build|signed)|release-\d+\.\d+\.\d+|symbols-review-[0-9a-f]{32})"),
    ):
        parent = checked(root / name, root)
        if parent.is_dir():
            for path in parent.iterdir():
                if re.fullmatch(pattern, path.name):
                    if name == "artifacts":
                        path /= "signed-assets"
                    elif path.name.startswith("canary-release-"):
                        path /= "verified-assets"
                    yield path


def release_payload(path, parent):
    relative = path.relative_to(parent)
    if re.fullmatch(r"(?:immutable-\d+|qualification-(?:x64|arm64))\.zip", relative.as_posix()):
        return True
    if re.fullmatch(r"transmog[\w.-]*\.(?:exe|pdb|msi|zip|dll)", path.name, re.I):
        return True
    if relative.parts[0] in {"extracted-x64", "extracted-arm64"}:
        return path.suffix.lower() in {".exe", ".dll", ".pdb"}
    return any(p.parts[-4:] == ("apps", "desktop", "ui", "dist") for p in relative.parents)


def clean_reviews(root, apply):
    for parent in review_roots(root):
        report = report_for(parent, root)
        try:
            if not checked(parent, root).is_dir():
                continue
            with file_lock(parent / ".transmog-review.lock", root) as acquired:
                if not acquired:
                    report["status"] = "busy"
                elif pinned_scope(parent, root):
                    report["status"] = "pinned"
                else:
                    files = tree_files(parent, root)
                    if any(f.name == PIN for f in files):
                        report["status"] = "pinned"
                    else:
                        paths = [f for f in files if ".transmog-cache-trash" not in f.parts
                                 and release_payload(f, parent)]
                        purge_group(parent, paths, root, report, apply)
        except (ValueError, OSError) as error:
            report["errors"].append(str(error))
        yield report
