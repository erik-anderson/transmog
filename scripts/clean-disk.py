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
                        help="Retain three build variants and recent completed-run bulk data instead of the aggressive default.")
    policy.add_argument("--deep", dest="deep", action="store_true",
                        help="Use the default aggressive policy: keep one build variant, trim obsolete native outputs, and clear completed-run bulk data; keep reports, logs and screenshots.")
    parser.set_defaults(deep=True)
    parser.add_argument("--include-release", action="store_true",
                        help="Also trim recognized release groups, shared V8 native outputs and older prepared sources; preserve current sources, installed tools and signed bundles.")
    parser.add_argument("--exclude-docker", action="store_true",
                        help="Skip Cargo caches in the Transmog Linux and SDK Docker volumes.")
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
