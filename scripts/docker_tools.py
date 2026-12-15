"""Owned Docker validation containers and checked repository mounts."""
from repo_tools import ROOT, command, executable


LINUX_TOOLS_IMAGE = "transmog-linux-tools:rust-1.100.1-nightly-2026-12-14"


def build_image(image, *, target=None):
    docker = executable("docker")
    stage = ["--target", target] if target else []
    command([docker, "build", "--file", ROOT / "fuzz/Dockerfile", *stage, "--tag", image, ROOT / "fuzz"])
    return docker


def container_arguments(docker, image, *, writable=False, mounts=(), environment=()):
    # --mount's CSV grammar cannot faithfully represent an arbitrary comma path.
    if "," in str(ROOT):
        raise RuntimeError("Docker repository mounts require a path without commas.")
    argv = [docker, "run", "--rm"]
    for value in environment:
        argv += ["--env", value]
    argv += ["--mount", f"type=bind,source={ROOT},target=/work" + ("" if writable else ",readonly")]
    for mount in mounts:
        argv += ["--mount", mount]
    return [*argv, "--workdir", "/work", image]
