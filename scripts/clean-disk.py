"""Preview or reclaim build caches and completed test bulk data together."""
import argparse
import json

from disk_cleanup import add_results, clean_disk, clean_docker_caches
from docker_tools import LINUX_TOOLS_IMAGE
from repo_tools import ROOT, main_guard


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--apply", action="store_true", help="Delete previewed data; default is preview.")
    policy = parser.add_mutually_exclusive_group()
    policy.add_argument("--conservative", dest="deep", action="store_false",
                        help="Retain three development variants and recent test data. Release builds are still cleared.")
    policy.add_argument("--deep", dest="deep", action="store_true",
                        help="Default: keep one development variant, reset stale classic Cargo profiles and clear completed-run bulk data.")
    parser.set_defaults(deep=True)
    release = parser.add_mutually_exclusive_group()
    release.add_argument("--include-release", action="store_true", default=True,
                         help="Default: clear release builds and downloaded review binaries, and trim shared V8 caches.")
    release.add_argument("--keep-release", dest="include_release", action="store_false",
                         help="Skip release builds, review assets and shared V8 caches.")
    parser.add_argument("--exclude-docker", action="store_true",
                        help="Skip the Transmog Linux, fuzz and SDK Docker volumes.")
    parser.add_argument("--docker-image", default=LINUX_TOOLS_IMAGE,
                        help="Use this local Linux image for Docker cache cleanup (requires Python 3.11+).")
    args = parser.parse_args()
    options = dict(apply=args.apply, deep=args.deep, include_release=args.include_release)
    report = clean_disk(ROOT, **options)
    if not args.exclude_docker:
        report["docker"] = clean_docker_caches(ROOT, image=args.docker_image, **options)
        add_results(report, report["docker"])
    print(json.dumps(report, indent=2))
    if report["errors"]:
        raise SystemExit(1)


if __name__ == "__main__":
    main_guard(main)
