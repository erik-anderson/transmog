"""Combined, opt-in cleanup of generated builds and completed test bulk data."""
import json
from pathlib import Path
import shutil
from subprocess import CalledProcessError

from build_cache import maintain, registered_targets, related_profiles
from generated_outputs import SAMPLE, clean_reviews, clean_sdk_releases, reset_profile
from docker_tools import LINUX_TOOLS_IMAGE
from repo_tools import command, executable
from test_run_cache import maintain_outputs
from v8_cache import maintain_v8


BYTE_TOTALS = ("logicalBytes", "reclaimableBytesEstimate", "removedLogicalBytes")
DOCKER_CACHES = {
    "transmog-linux-target": "/cache/target",
    "transmog-sdk-linux-local": "/cache/.local",
    "transmog-content-fuzz-target": "/cache/fuzz/target",
    **{f"transmog-sdk-linux-{name}-{folder}": f"/cache/{project}/{folder}"
       for name, project in (("managed", SAMPLE), ("binding", "sdk/managed"))
       for folder in ("bin", "obj")},
}


def add_results(report, *results):
    for result in results:
        report["errors"].extend(result["errors"])
        for field in BYTE_TOTALS:
            report[field] += result[field]


def clean_cargo_caches(root: Path, *, apply=False, deep=True, include_release=True) -> dict:
    root = root.resolve()
    report = {"status": "applied" if apply else "preview", "preservedProfiles": [], "profiles": [],
              "errors": [], **dict.fromkeys(BYTE_TOTALS, 0)}
    for target in registered_targets(root):
        for profile in related_profiles(target, root):
            if profile.name == "release" and not include_release:
                report["preservedProfiles"].append({"profile": str(profile.relative_to(root)),
                                                     "reason": "release cleanup not selected"})
                continue
            if profile.name == "release" or (deep and (profile / ".fingerprint").is_dir()
                                              and (profile / "deps").is_dir()):
                result = reset_profile(root, target, profile, apply)
                if result is not None:
                    report["profiles"].append(result)
                    continue
            triple = None if profile.parent == target else profile.parent.name
            result = maintain(root, target, apply=apply, keep=1 if deep else 3,
                              min_age_hours=0 if deep else 24,
                              target_triple=triple, profile_name=profile.name,
                              purge_incremental=True, build_scripts=deep, purge_interrupted=True)
            report["profiles"].append(result)
    add_results(report, *report["profiles"])
    return report


def clean_build_caches(root, *, apply, deep, include_release):
    report = clean_cargo_caches(root, apply=apply, deep=deep, include_release=include_release)
    report["sdkReleases"] = list(clean_sdk_releases(root, apply)) if include_release else []
    add_results(report, *report["sdkReleases"])
    return report


def clean_docker_caches(root: Path, *, apply=False, deep=True, include_release=True,
                       image=LINUX_TOOLS_IMAGE) -> dict:
    """Run build cleanup with only the owned Linux caches and scripts mounted."""
    volumes = {}
    report = {"status": "skipped", "volumes": volumes, "errors": [], **dict.fromkeys(BYTE_TOTALS, 0)}
    try:
        docker = executable("docker")
        discovery = command([docker, "volume", "ls", "--filter", "driver=local",
                             "--format", "{{.Name}}"], capture=True, check=False)
    except (RuntimeError, OSError) as error:
        report["reason"] = str(error)
        return report
    if discovery.returncode:
        report["reason"] = discovery.stderr.strip() or "Docker volumes are unavailable."
        return report

    existing = set(discovery.stdout.splitlines())
    try:
        mounts = []
        for volume, target in DOCKER_CACHES.items():
            if volume not in existing:
                volumes[volume] = "missing"
                continue
            running = command([docker, "ps", "--quiet", "--filter", f"volume={volume}"],
                              capture=True).stdout
            if running.strip():
                volumes[volume] = "busy"
                continue
            volumes[volume] = "selected"
            mounts += ["--mount", f"type=volume,source={volume},target={target},volume-nocopy"]
        if not mounts:
            return report
        scripts = root.resolve() / "scripts"
        if "," in str(scripts):
            raise ValueError("Docker scripts mount requires a path without commas.")
        # The synthetic root uses the same relative cache paths as the host.
        # Cargo's lock files must remain writable even during a preview.
        worker = (
            "import json\n"
            "from pathlib import Path\n"
            "from disk_cleanup import clean_build_caches\n"
            "print(json.dumps(clean_build_caches(Path('/cache'), "
            f"apply={apply}, deep={deep}, include_release={include_release})))"
        )
        result = command([docker, "run", "--rm", "--pull=never", "--network=none", "--read-only",
                          "--mount", f"type=bind,source={scripts},target=/scripts,readonly", *mounts,
                          "--workdir", "/scripts", "--entrypoint", "python3", "--", image, "-B", "-c", worker],
                         capture=True)
        report.update(json.loads(result.stdout))
    except CalledProcessError as error:
        report.update(status="error", errors=[f"Docker cache cleanup: {(error.stderr or '').strip() or error}"])
    except (RuntimeError, OSError, ValueError) as error:
        report.update(status="error", errors=[f"Docker cache cleanup: {error}"])
    return report


def clean_disk(root: Path, *, apply=False, deep=True, include_release=True) -> dict:
    root = root.resolve()
    free_before = shutil.disk_usage(root).free
    options = dict(apply=apply, deep=deep, include_release=include_release)
    report = clean_build_caches(root, **options)
    report.update(deep=deep, includeRelease=include_release, freeBytesBefore=free_before)
    report["testOutputs"] = maintain_outputs(
        root, apply=apply, include_legacy=True,
        keep_success=0 if deep else 2, keep_failures=0 if deep else 3,
        max_age_days=0 if deep else 14, max_gib=0 if deep else 20)
    report["v8Caches"] = maintain_v8(root, apply=apply, deep=deep, include_release=include_release)
    report["releaseReviews"] = list(clean_reviews(root, apply)) if include_release else []
    add_results(report, report["testOutputs"], report["v8Caches"], *report["releaseReviews"])
    report["freeBytesAfter"] = shutil.disk_usage(root).free
    report["observedFreeBytesChange"] = report["freeBytesAfter"] - report["freeBytesBefore"]
    return report
