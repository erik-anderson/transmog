"""Keep x64 build tools separate from Windows ARM64 target libraries."""
from __future__ import annotations

from pathlib import Path
import re
import shutil

X64 = "x86_64-pc-windows-msvc"
ARM64 = "aarch64-pc-windows-msvc"

# Match only the layouts written by development_environment. A custom
# compiler under the same .tools tree must survive repeated setup.
LLVM_BIN = r"llvm(?:-\d+\.\d+\.\d+)?/bin"
MSVC_INSTALL = r"msvc(?:-\d+\.\d+\.\d+)?"
MSVC_TOOLS = MSVC_INSTALL + r"/VC/Tools/MSVC/\d+\.\d+\.\d+"
MSVC_LINKER = MSVC_TOOLS + r"/bin/Host(x64|arm64)/\1/link\.exe"


def managed_path(root, value, pattern):
    """Recognize paths set by this checkout, including earlier tool releases."""
    if not value:
        return False
    try:
        relative = Path(value).relative_to(root / ".tools")
    except ValueError:
        return False
    return re.fullmatch(pattern, relative.as_posix(), re.I) is not None


def set_tool(environment, name, value, root, pattern):
    # A repeated dev-env invocation should refresh its own defaults only.
    # Windows uppercases imported environment keys, including target triples.
    if name not in environment and name.upper() in environment:
        name = name.upper()
    current = environment.get(name)
    if not current or managed_path(root, current, pattern):
        environment[name] = str(value)


def clear_private_msvc(environment, root):
    # Restore normal discovery between private installs. Writing the system
    # linker into Cargo's override would mask the next private toolset.
    defaults = {
        "VSINSTALLDIR": MSVC_INSTALL,
        "GYP_MSVS_OVERRIDE_PATH": MSVC_INSTALL,
        "VS2026_INSTALL": MSVC_INSTALL,
        "VCINSTALLDIR": MSVC_INSTALL + "/VC",
        "VCTOOLSINSTALLDIR": MSVC_TOOLS,
        "CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER": MSVC_LINKER,
        "CARGO_TARGET_AARCH64_PC_WINDOWS_MSVC_LINKER": MSVC_LINKER,
    }
    for name in list(environment):
        pattern = defaults.get(name.upper())
        if pattern and managed_path(root, environment[name], pattern):
            path = Path(environment.pop(name))
            if name.upper() == "VCTOOLSINSTALLDIR":
                for key in ("VCToolsVersion", "VCTOOLSVERSION"):
                    if environment.get(key) == path.name:
                        del environment[key]


def target_libraries(environment, target):
    architecture = {X64: "x64", ARM64: "arm64"}[target]
    result = []
    for value in environment.get("LIB", "").split(";"):
        if not value:
            continue
        path = Path(value)
        if path.name.lower() not in {"x64", "arm64"}:
            raise ValueError(f"Unrecognized Windows target library directory: {path}")
        directory = path.parent / architecture
        if not directory.is_dir():
            raise ValueError(f"Missing {architecture} target libraries: {directory}; install the Visual Studio ARM64 C++ tools")
        result.append(directory)
    if len(result) != 3 or len(set(result)) != 3:
        raise ValueError("Expected separate MSVC, UCRT and Windows SDK target libraries")
    return result


def configure(environment, target, *, root, host):
    if host == target:
        return
    if (host, target) != (X64, ARM64):
        raise ValueError("Windows cross-compilation supports an x64 host and ARM64 output")
    libraries = target_libraries(environment, target)
    # LIB and PATH remain native: Cargo build scripts and generators run on x64.
    # Cargo applies these encoded rustflags only to the explicitly selected target.
    flags = environment.get("CARGO_ENCODED_RUSTFLAGS")
    flags = flags.split("\x1f") if flags else environment.get("RUSTFLAGS", "").split()
    # Replace a previous toolset's CRT search path in place, preserving its
    # precedence relative to the SDK and any additional user-supplied paths.
    crt = next((path for path in libraries if path.match("VC/Tools/MSVC/*/lib/arm64")), None)
    for index, flag in enumerate(flags):
        if flag.startswith("-Lnative=") and managed_path(root, flag.removeprefix("-Lnative="), MSVC_TOOLS + "/lib/arm64"):
            if crt is None:
                raise ValueError("Cannot identify the replacement MSVC ARM64 library directory")
            flags[index] = "-Lnative=" + str(crt)
    for directory in libraries:
        argument = "-Lnative=" + str(directory)
        if argument not in flags:
            flags.append(argument)
    environment["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join(flags)
    environment["CARGO_BUILD_TARGET"] = target
    suffix = target.replace("-", "_")
    clang = shutil.which("clang-cl", path=environment["PATH"])
    archiver = shutil.which("llvm-lib", path=environment["PATH"])
    if not clang or not archiver:
        raise ValueError("Native clang-cl and llvm-lib are required for cross-compilation")
    set_tool(environment, "CC_" + suffix, clang, root, LLVM_BIN + r"/clang-cl\.exe")
    set_tool(environment, "CXX_" + suffix, clang, root, LLVM_BIN + r"/clang-cl\.exe")
    set_tool(environment, "AR_" + suffix, archiver, root, LLVM_BIN + r"/llvm-lib\.exe")
    environment.setdefault("CFLAGS_" + suffix, "--target=" + target)
    environment.setdefault("CXXFLAGS_" + suffix, "--target=" + target)
    # CMake's checks link executables before Rust links the final application.
    # Scope the toolchain to ARM64 so host-side CMake users remain native.
    directory = Path(root) / "artifacts/windows-cross"
    directory.mkdir(parents=True, exist_ok=True)
    toolchain = directory / "arm64.cmake"
    link_flags = " ".join('/LIBPATH:"' + str(path).replace("\\", "/") + '"' for path in libraries)
    text = '\n'.join((
        'set(CMAKE_SYSTEM_NAME Windows)',
        'set(CMAKE_SYSTEM_PROCESSOR ARM64)',
        'set(CMAKE_C_COMPILER "' + clang.replace("\\", "/") + '")',
        'set(CMAKE_CXX_COMPILER "' + clang.replace("\\", "/") + '")',
        'set(CMAKE_AR "' + archiver.replace("\\", "/") + '")',
        'set(CMAKE_C_COMPILER_TARGET aarch64-pc-windows-msvc)',
        'set(CMAKE_CXX_COMPILER_TARGET aarch64-pc-windows-msvc)',
        'set(CMAKE_EXE_LINKER_FLAGS_INIT [=[' + link_flags + ']=])',
        'set(CMAKE_SHARED_LINKER_FLAGS_INIT [=[' + link_flags + ']=])',
        '',
    ))
    if not toolchain.exists() or toolchain.read_text(encoding="utf-8") != text:
        toolchain.write_text(text, encoding="utf-8", newline="\n")
    environment["CMAKE_TOOLCHAIN_FILE_" + suffix] = str(toolchain)
