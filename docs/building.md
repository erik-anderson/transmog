# Building and prerequisites

Install Python 3.11 or newer. Check that `python --version` starts the
interpreter. If it is named `python3`, use that name in the commands below.
Transmog also builds C and C++ dependencies, including BoringSSL, quiche and
zstd. Install the native tools for [Windows](#windows), [Linux](#linux) or
[macOS](#macos) before running Cargo.

## Build and launch the Windows desktop

After installing the [Windows toolchain](#windows) and
[desktop prerequisites](#windows-desktop-shell), run from the repository root:

```powershell
python scripts/dev-env.py --check
python scripts/dev-env.py --run cargo fetch --locked
npm ci --prefix apps/desktop/ui
python scripts/build-desktop.py --configuration Debug --locked-dependencies
python scripts/dev-env.py --run cargo run --locked -p transmog-desktop
```

This checks the native tools, fetches locked dependencies, builds the UI,
desktop, CLI and both sandbox helpers, and launches the desktop. Use
`--configuration Release` and `cargo run --release` for an optimized build.
The commands honor `CARGO_TARGET_DIR`.
Initial dependency downloads require network access.

Registry dependency updates use a three-day minimum publication age, configured
in [Cargo's shared configuration](../.cargo/config.toml). Cargo honors versions
already recorded in the lockfile.

PowerShell 7 users can also use `./scripts/run-desktop.ps1` after fetching Cargo
dependencies. It configures tools, installs npm packages, builds and launches;
`-Configuration Release` selects the optimized build. `TRANSMOG_PYTHON` selects
an explicit interpreter for the wrapper.

For the CLI alone, follow [Build the standalone CLI](#build-the-standalone-cli).
For verification, see [testing](testing.md) or [signed release qualification](windows-release.md#local-release-qualification-before-dispatch).

`python scripts/dev-env.py --check` checks the native toolchain. Python runners
configure their child processes without changing the parent shell. For a direct
command, use `python scripts/dev-env.py --run cargo check --workspace --locked`.
Dot-sourcing `scripts/dev-env.ps1` remains convenient for interactive PowerShell;
it obtains the same native environment from Python.
Use the Python Cargo runner when the diagnostics report needs the source's full
modified state, including untracked files. Direct Cargo calls retain the source
commit but report the modified state as unavailable, because Cargo's cached
build scripts cannot detect newly created untracked files.

## Unused-dependency audits

Cargo's `unused_dependencies` and `unused_workspace_dependencies` lints are
errors in the main, SDK and fuzz workspaces. Members inherit the workspace
policy; crates with their own Rust safety lint settings declare the Cargo policy
explicitly. Normal Cargo checks and CI builds enforce the applicable lints.

When changing Rust code or dependencies, also review Cargo's diagnostic audit. It exposes
candidates suppressed because they might activate transitive features, and
supplements the review of dev dependencies:

```powershell
$env:CARGO_LOG = 'cargo::diagnostics::rules::unused_dependencies=debug'
python scripts/dev-env.py --run cargo check --workspace --all-targets --all-features --locked
python scripts/dev-env.py --run cargo check --manifest-path sdk/Cargo.toml --workspace --all-targets --all-features --locked
python scripts/dev-env.py --run cargo check --manifest-path fuzz/Cargo.toml --all-targets --locked
Remove-Item Env:CARGO_LOG
```

For the SDK bindings check, set `TRANSMOG_SDK_GLUE` to the generated `glue.rs`
from a prior [SDK build](../sdk/README.md#build-and-consume). On POSIX shells, use
`export CARGO_LOG=cargo::diagnostics::rules::unused_dependencies=debug` before
the same Python commands and `unset CARGO_LOG` afterward.

Review candidates from maintained packages, including shared test helpers,
platform-specific code and optional features. Dependencies kept only to activate
features need a comment explaining the requirement, such as Linux's vendored
D-Bus dependency. Check that removals preserve required resolved features and run
the affected tests. Cargo does not automatically reject every suppressed
candidate or unused dev dependency.

## Development cache maintenance

The toolchain is pinned to Rust 1.100.1. Cache maintenance supports its per-unit
`build/<package>/<hash>/{fingerprint,out,run}` layout. Final binaries remain in the
profile directory; cleanup removes complete intermediate units and preserves
unknown layouts.

Preview build caches and completed test-run bulk data together, then add
`--apply` to delete the selected data:

```text
python scripts/clean-disk.py
python scripts/clean-disk.py --apply
python scripts/clean-disk.py --conservative
python scripts/clean-disk.py --keep-release
```

GitHub pipelines produce releases. Both policies clear all recognized Cargo
release builds, including cross-target builds and the last variant. They clear
SDK Release installations identified by their build receipts and .NET Release
directories identified by their project assemblies. They also
remove downloaded installers, symbols, pipeline archives, extracted binaries
and generated UI assets in versioned `artifacts/release-review-*/signed-assets`
and recognized local canary staging directories. Verification reports, logs
and screenshots outside the payloads remain. Pin a review before working with
its files. Use `--keep-release` to skip these removals and shared V8 maintenance.
`--include-release` remains accepted for compatibility.

The default policy retains one development build variant, removes eligible older variants
without an age delay, and clears unpinned incremental caches and completed-run
captures/profiles. For classic Cargo layouts with both `.fingerprint` records
and `deps`, it clears the generated profile as a unit after 14 days without
output modifications. This can require a full rebuild. Use `--conservative`
to skip this whole-profile reset. For ordinary development builds it removes
obsolete native build outputs only when their
fingerprint dependency graph proves they are unused. Reports, logs, screenshots
and diagnostic JSON from test runs remain, including failure evidence.

Both policies clear recognized interrupted Rust compilation units after at
least 24 hours of inactivity. This includes leftover object files and Cargo's
cached compiler diagnostics for those attempts. For binaries and examples whose
object and dep-info filenames omit a hash, cleanup matches the crate name
against Cargo's diagnostic filename. For completed variants, known rustc
scratch directories are removed with their owning unit when it is selected for
cleanup.

The native dependency scan skips empty Cargo scaffolds and the V8 lock sidecar.
When Cargo truncates a completion marker, any dependencies recorded in its
readable fingerprint remain protected. Unrecognized layouts and unreadable
dependency records still prevent native pruning.

Cleanup also covers Cargo caches in the existing `transmog-linux-target`,
`transmog-sdk-linux-local` and `transmog-content-fuzz-target` Docker volumes.
SDK cleanup includes the sample and binding `bin` and `obj` volumes mounted
by `scripts/test-sdk-linux-docker.py`. Run cleanup between SDK builds.
Use `--exclude-docker` for a host-only run:

```text
python scripts/clean-disk.py --exclude-docker
python scripts/clean-disk.py --exclude-docker --apply
```

The Docker pass skips unavailable Docker installations, missing volumes, and
volumes attached to running containers. It uses the same Cargo retention,
lock, and pin rules, including `--conservative` and `--keep-release`. It runs
with the local Linux tools image from `scripts/test-linux-docker.py`. Use
`--docker-image` to select a different local Linux image with Python 3.11 or
newer.

`--conservative` retains three development variants and recent test-run bulk data under the
age and space budgets described below. Both policies clear unpinned incremental
caches. `--deep` is an alias for the default aggressive policy. Every policy previews unless `--apply`
is supplied. Removed caches may need rebuilding and fixtures may need rerunning.

Active Cargo builds, incomplete or unknown test runs, pins and installed tools
are protected. A `.transmog-cache-pin` file in a target root, profile,
fingerprint or incremental/build directory protects that scope; a parent pin also
protects nested caches, including a target triple or a per-package build directory.
A pin anywhere inside a native output unit retains that complete unit.
Pin release qualification caches while needed. There is
no blanket cleanup of `.local`, `.tools` or unregistered `artifacts` directories.

By default, cleanup also finds shared V8 archives under registered
`target/native-v8/<triple>/<key>` caches and verified prepared sources under
`.tools/rusty-v8/sources`, including the older archive-named source folders.
It retains the current prepared source and one native variant per target
(three variants with `--conservative`, with a one-day age guard). Installed
GN/Clang tools and download archives remain. Native preparation/build leases,
Cargo locks, parent pins and pins inside a cache protect active or retained work.
Unknown layouts and links are preserved.

The JSON report explains decisions, incomplete dependency graphs, errors and
estimated reclaimable bytes. Estimates exclude hardlinks retained outside each
deletion plan and can undercount content released across profiles. Observed
free-space change is reported separately and can be affected by concurrent disk
activity.

### Automatic build-cache retention

Configured Python Cargo commands and PowerShell environment setup check caches
once per 24 hours. They retain three complete variants per package and target,
protect builds used within the last day, and remove excess artifacts, fingerprints and
incremental caches. Successful configured build/check/Clippy use records supplement
file timestamps; metadata-only checks do not displace compiled variants. Below
20 GiB free, an extra check can trim excess recent variants while retaining three.
Compiled and metadata-only variants have separate limits; library, binary and test
targets are also separate. A package can therefore retain more than three unit
directories. Compiler object files (`*.rcgu.o`) left by interrupted builds
are removed with their owning variant and fingerprint.

Automatic cleanup uses Cargo profile locks and skips active builds. It preserves
release and native build-script outputs, unknown layouts and targets outside this
repository. CI and explicitly redirected/custom layouts skip it.
`TRANSMOG_BUILD_CACHE_TRIM=0` disables automatic checks.

### Targeted build-cache cleanup

```text
python scripts/trim-build-cache.py
python scripts/trim-build-cache.py --apply
python scripts/trim-build-cache.py --purge-incremental
python scripts/trim-build-cache.py --build-scripts
python scripts/trim-build-cache.py --registered --purge-incremental
python scripts/trim-build-cache.py --target-dir sdk/target --target-triple x86_64-pc-windows-msvc
```

Use `--keep`, `--min-age-hours` and `--min-free-gib` to adjust retention.
`--purge-incremental` removes all unpinned incremental caches regardless of age;
compiled artifacts remain. `--build-scripts` removes complete output directories
and fingerprints only when retained units' dependency closure permits it. Unknown
or incomplete native dependency graphs remain protected. Interrupted staging is
recovered under the same locks.

`--registered` visits roots declared in [build_cache.py](../scripts/build_cache.py)
and discovers independent Cargo caches immediately inside workspace `target/`
and per-revision caches in `.tools/crubit/` using their cache
signature, compiler metadata and profile layout. Experiments
elsewhere need an explicit `--target-dir`. Targeted release cleanup also requires
`--profile release`. Add `--apply` to any preview command to perform deletion.

### Smaller test debug symbols

Select the `test-light` profile for development test runs that need file and line
backtraces:

```text
python scripts/dev-env.py --run cargo test --locked --profile test-light
```

The profile emits line tables and omits variable and parameter debug info.
Its artifacts live under `target/test-light` and participate in disk cleanup.
Release builds continue to use full debug information with `strip = "none"`.

### Test output retention

```text
python scripts/trim-test-outputs.py
python scripts/trim-test-outputs.py --kind load --include-legacy
python scripts/trim-test-outputs.py --kind load --include-legacy --apply
```

This separate, opt-in command prunes bulk captures and profiles only under
`artifacts/load` and `artifacts/windows-desktop-validation`. Reports, diagnostic
JSON, logs and screenshots remain. New load/native validation runs hold an OS
lease and write a completion manifest after shutdown. Active, interrupted,
unregistered, malformed and pinned runs are preserved. Existing load runs can
be adopted with `--include-legacy` when their final report proves completion;
old native outputs remain unregistered and protected.

Defaults retain the two newest successes and three newest failures per run
group, then prune excess data older than 14 days or beyond a 20 GiB budget per
output root. Use `--keep-success`, `--keep-failures`, `--max-age-days` and
`--max-gib` to adjust this policy. Protected evidence can exceed the budget.
Place `.transmog-cache-pin` in a run directory to retain its bulk data, or in an
output root to protect every run. Cleanup never deletes a whole run directory.

## Windows

The supported profile is named **Windows LLVM/Ninja**. It uses LLVM for all
native compilation and Rust's official Windows ABI target:

- The Rust toolchain pinned in [rust-toolchain.toml](../rust-toolchain.toml),
  target `x86_64-pc-windows-msvc` on x64 or
  `aarch64-pc-windows-msvc` on ARM64;
- LLVM/Clang (`clang-cl` and `llvm-lib`; `lld-link` is retained
  for diagnostics but is not Cargo's final PE linker);
- Ninja, CMake and NASM;
- Visual Studio 2022 or newer Build Tools/Community with:
  - **MSVC x64/x86 build tools** (`Microsoft.VisualStudio.Component.VC.Tools.x86.x64`);
    ARM64 hosts use **MSVC ARM64 build tools** (`Microsoft.VisualStudio.Component.VC.Tools.ARM64`);
  - **Windows 11 SDK 10.0.26100** (`Microsoft.VisualStudio.Component.Windows11SDK.26100`).

The MSVC target uses the Windows SDK, Universal CRT, C++ standard library
headers and import libraries installed by Visual Studio. Clang compiles the C
and C++ sources, `llvm-lib` creates archives and Ninja runs the native build.
Cargo uses Microsoft’s `link.exe` for the final Windows executable because the
quiche build includes a shared library that fails to link with the tested LLD
configuration. See [the toolchain decision](adr/0001-native-stack.md).

From Visual Studio Installer, choose **Modify**, then either import the checked-in
`.vsconfig` or select the listed components for your target architecture. Installation requires
administrator elevation and may require a restart. The library does not install
or modify build tools at runtime.

[setup-windows-ci.ps1](../scripts/setup-windows-ci.ps1) pins native tool versions,
official downloads and hashes under ignored `.tools`; those binaries are not
committed. Equivalent or newer compatible system installations are also supported.

On ARM64, `setup-windows-ci.ps1` installs pinned native ARM64 LLVM and CMake.
LLVM lets Rust build scripts load its libclang DLL; native CMake lets BoringSSL
select ARM64 assembly instead of x64 NASM objects. Setup verifies both tools'
executable architecture. Setup also selects native ARM64 Ninja. NASM uses
the verified x64 distribution. `dev-env.py` selects the
ARM64 linker, CRT and Windows SDK libraries. `cache-v8.py` builds the reviewed
native profile for the host, or accepts `--target` explicitly. To package ARM64,
run `package-windows.ps1 -Target aarch64-pc-windows-msvc` on an ARM64 build host;
optimized outputs are under `target/aarch64-pc-windows-msvc/release`. The signed
release workflow can bundle these prebuilt outputs on its protected x64 signer.

After installing prerequisites, open a new PowerShell and run:

```powershell
python scripts/dev-env.py --check
```

`dev-env.py` prepends repository-local tools when present, selects `clang-cl`,
`llvm-lib`, and Ninja, and discovers the Windows SDK linker and libraries from
either a normal Visual Studio C++ toolchain or the SDK-scoped fallback used by
managed development hosts. Cargo build scripts compile bundled zstd sources
directly with `clang-cl`; CMake-based native dependencies use the Ninja
generator. No separate zstd SDK or binary installation is required.

### Windows troubleshooting

`linker 'link.exe' not found` means the current Windows SDK/VC tools are not on
`PATH`. Run Cargo through `python scripts/dev-env.py --run cargo ...`.

An error in BoringSSL similar to this:

```text
no viable constructor or deduction guide for std::array
```

means Clang found obsolete Visual C++ standard-library headers (the small
`ScopeCppSDK` bundled with some managed workloads is not sufficient). Install
the current **MSVC x64/x86 build tools** component, open a new shell, and confirm
that `INCLUDE` resolves to a current `VC/Tools/MSVC/.../include` directory before
the fallback SDK path.

If CMake selects a Visual Studio generator, ensure `CMAKE_GENERATOR=Ninja` is set.
If BoringSSL cannot assemble x86-64 files, ensure `nasm -v` succeeds in the same
shell.

### Build the standalone CLI

Release users can download the signed Windows binary and follow
[the CLI guide](cli.md); the compiler toolchain is only needed for development.
After installing the prerequisites above, build the CLI in the checkout:

```powershell
python scripts/dev-env.py --check
python scripts/dev-env.py --run cargo build --locked --release -p transmog --bin transmog-cli
.\target\release\transmog-cli.exe --help
```

The executable is `target/release/transmog-cli.exe`; the desktop and its WebView
toolchain are not required. On Linux or macOS, after configuring the platform
build environment below, use the same Cargo build command and run
`./target/release/transmog-cli --help`.

### Windows desktop shell

Use `./scripts/run-desktop.ps1` for the complete build-and-launch flow described
[above](#build-and-launch-the-windows-desktop). The commands below are useful
when running individual build or verification steps.

The product shell additionally requires the Microsoft Edge WebView2 Evergreen
Runtime and Node.js 24 or newer with npm. Current Windows 11 installations
normally receive WebView2 with Microsoft Edge, but it is a runtime prerequisite
rather than a bundled browser. A clean-machine release gate must verify the
Evergreen runtime is present and current before starting the app; Transmog does
not include a fixed runtime, bootstrapper, or offline WebView installer.

System proxy routing on Windows requires Windows PowerShell 5.1 or newer
and access to `HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings`.
HTTPS interception can also require current-user certificate store access.
For routing and trust setup, see the [desktop](product-shell.md#start-and-stop)
or [CLI](cli-support-capture.md#other-platforms-and-manual-setup) instructions.

Desktop dependency versions are pinned in the [Cargo](../Cargo.lock) and
[npm](../apps/desktop/ui/package-lock.json) lockfiles. See the
[dependency map](dependencies.md) for their roles and ownership.

The reviewed V8 registry source archive and native profile are pinned in
[`third_party/rusty-v8`](../third_party/rusty-v8/README.md). The first native
build downloads the pinned GN, Ninja and Chromium Clang tools. Prime the native
cache before an offline build:

```powershell
python scripts/cache-v8.py
# Only verify and stage the source, without compiling:
python scripts/cache-v8.py --prepare-only
```

The build verifies the source archive, binding/profile snapshot and native patch.
It builds Sparkplug without optimizing JIT tiers, WebAssembly or Temporal,
retaining Inspector and ICU-backed Unicode/Intl support. The pinned ICU bundle
excludes legacy charset-converter tables and unused NFKC Simple Casefold data;
all other upstream resource bytes are preserved. Native outputs are shared across Rust
debug/release builds in `target/native-v8` and honor `CARGO_TARGET_DIR`.
Stock prebuilt V8 archives cannot provide this profile. The source and tool cache
must already be available for an offline native rebuild.
Release packaging builds `transmog-script-host` and the isolated
`transmog-preview-worker` beside the desktop executable.
The script-host executable also contains the extension runtime, launched in a
separate sandboxed worker process through its extension mode.
Production activation requires the host's Windows AppContainer plus Job Object;
there is no production fallback to an unsandboxed process.

### UI assets

Release builds use `opt-level="s"` for the desktop, app, session and CLI packages.
Dependencies retain their normal optimization settings. ThinLTO, one codegen
unit and full debug symbols remain enabled.

Workspace builds on every platform require generated UI assets. Install Node.js
24+ and generate them before invoking Cargo directly; CLI-only builds do not need
this step. From the repository root:

```powershell
python scripts/dev-env.py --run cargo fetch --locked
npm ci --prefix apps/desktop/ui
npm --prefix apps/desktop/ui run check
```

`ui/dist` is generated and ignored by Git. `npm run check` type-checks the UI
and builds the client bundle, styles, local Monaco workers, icon, and WebUI
projection manifest, including on a clean checkout. The same WebUI compilation
generates the lazy template loader, selects the runtime features for esbuild and
produces the browser test fixtures. The build checks the bundled modules against
the templates' required capabilities. Keep the style installers in `src/index.ts`
aligned with the CSS settings in both `build-client.mjs` and the Rust build script.
Run the UI check before invoking Cargo directly. Each UI build clears stale
generated chunks.

`transmog-app-webui` compiles `protocol.bin`, minified stylesheets with hashed
filenames and content-addressed template packs into Cargo's output directory.
Packs are fetched on demand from the embedded origin. The protocol and
allowlisted resources are embedded with lossless Brotli compression. Renderer
construction decodes and parses the protocol, then releases the temporary decoded
bytes. Other resources are decoded and cached on first use; Tauri does not embed
another copy of the UI build directory. The repository build
task generates the assets before Cargo consumes them:

```powershell
python ./scripts/build-desktop.py --configuration Debug --locked-dependencies
```

For build-and-launch commands, use the [entry point above](#build-and-launch-the-windows-desktop).
Choose validation from [desktop and capture tests](testing.md#desktop-and-capture-workflows).

### Package the Windows desktop

The desktop locates `transmog-script-host.exe` beside its own executable. The
repository build script builds the desktop and both helpers into the same
Cargo profile directory. Release packaging copies the exact release host to Tauri's
target-qualified `externalBin` inputs and removes those staging copies
afterward; the NSIS bundle therefore always installs both AppContainer helpers
beside Transmog.

Create an unsigned development installer from the repository root:

```powershell
pwsh ./scripts/package-windows.ps1 -UnsignedDevelopment
```

Signed release procedure, lifecycle policy, ownership boundaries, and the
clean-machine checklist are in [windows-release.md](windows-release.md). The
bundle relies on the host's Evergreen WebView2 runtime and does not include a
fixed runtime, bootstrapper, or offline installer. The first packaging run
downloads Tauri's hash-verified NSIS 3.11 toolchain and `nsis_tauri_utils` into
its user cache. After that cache and all Cargo/npm dependencies exist, the same
command succeeds with Cargo offline and network access blocked. Node and the
Tauri CLI are build tools only; neither the optimized executable nor the
NSIS-installed application starts a Node process or a development server.

## Container validation requirements

The Docker-backed gates require Python 3.11 or newer on the host, an accessible
Docker engine, and permission to build images, create named volumes and bind-mount
the checkout. On Windows, run Docker Desktop with its WSL2 backend in Linux
container mode. The PQC Chrome gate requires `linux/amd64` containers. A separate
host installation of Rust, Node, Chrome or Linux build tools is not needed for
that gate; its image supplies them.

| Gate | Container requirements |
| --- | --- |
| Linux workspace and fuzzing | The tool image built from [`fuzz/Dockerfile`](../fuzz/Dockerfile) supplies the repository Rust toolchains, Python, Clang/LLVM, CMake, Ninja, NASM and native development headers. Ordinary Linux validation clears the fuzz-only sanitizer flags. |
| PQC browser verification | [`e2e/pqc/Dockerfile`](../e2e/pqc/Dockerfile) extends the tool image with Node.js 24 and npm, the locked Playwright packages, available stable Chrome and its system libraries, and NSS `certutil` from `libnss3-tools`. Chrome's version is recorded rather than pinned or rejected. |
| Live PQC through the CLI | The browser image also supplies D-Bus and GNOME Keyring. The runner starts a private D-Bus session and unlocks a temporary Secret Service so the production CLI can protect its interception CA key. No desktop session or host keyring is required. |

Initial image builds need network access to the container registries, Debian
package repositories, npm, the browser download service and any uncached Cargo
dependencies. Subsequent runs reuse images and Cargo volumes. Only the explicit
`--live-url` option sends validation traffic to a public site; the ordinary
browser cases use loopback fixtures.

The runners mount source read-only and reuse
`transmog-linux-cargo-registry` and `transmog-linux-target` for Cargo downloads
and native build output. These volumes survive container cleanup and need space
for the Rust and C/C++ artifacts. The PQC runner writes public reports under
`.local/pqc-browser-verified`; temporary private keys, captures, NSS databases
and browser profiles stay inside the disposable container. It does not install
roots or configure proxies on the host.

Use [PQC verification](testing.md#post-quantum-tls) for trust/live gate commands,
browser refresh options, assertions and reports.

Custom containers must meet the repository's Node.js 24 or newer baseline.
A distribution's older Node package can install npm
dependencies yet fail when Playwright starts. **Interception CA key protection
is unavailable** means the CLI cannot reach an unlocked Secret Service in its
D-Bus session. Supply that service and keep the CLI in the same session; the
application deliberately refuses an unprotected-key fallback.

## Linux

Install the [pinned Rust toolchain](../rust-toolchain.toml), Clang/LLVM, LLD,
CMake, Ninja, NASM, C/C++ standard-library development packages and libc headers.
Prepare [UI assets](#ui-assets) for a workspace build, then run:

```sh
python3 scripts/dev-env.py --check
python3 scripts/dev-env.py --run cargo build --workspace --all-features --locked
```

On Windows, the [Linux container gate](testing.md#repository-gate) qualifies the
workspace without a separate WSL distribution. See
[container requirements](#container-validation-requirements) for tools and volumes.

## Interoperability prerequisites

The standalone interoperability matrix requires the native build environment,
Docker Compose, a standalone `curl`, Node.js 24 or newer with npm, and Playwright
Chromium. Node.js 24 supplies the fixture generator's built-in zstd support.
The first run can download container images, npm packages and the pinned browser.
Docker must be running; on Windows use Docker Desktop's Linux container mode.

The product gate requires Windows support for profileless LPAC workers.
It cleans up temporary certificates, application state, body caches, captures
and exports in its per-run directory. Workers register no AppContainer profiles.
The gate does not install host roots or change
system proxy settings. Use the
[interoperability guide](testing.md#protocol-and-product-interoperability) for the
command, scope and proof requirements.

Content fuzzing is optional and has its own nightly Rust and `cargo-fuzz`
[prerequisites and runner](../fuzz/README.md).

## macOS

Install the [pinned Rust toolchain](../rust-toolchain.toml), Xcode Command Line
Tools, CMake, Ninja and NASM. Apple Clang is supported; upstream LLVM may be
selected explicitly. Prepare [UI assets](#ui-assets) before a workspace build:

```sh
python3 scripts/dev-env.py --check
python3 scripts/dev-env.py --run cargo build --workspace --all-features --locked
```

## Policy tools

Install `cargo-deny` for dependency-policy checks:

```powershell
cargo install cargo-deny --locked
```

Release maintainers use the pinned `scripts/setup-release-validation-tools.ps1`
setup required by [release qualification](windows-release.md#local-release-qualification-before-dispatch).
The [repository gate](testing.md#repository-gate) runs policy, crypto-graph and
supply-chain checks; [dependency policy](dependencies.md) defines the allowed graph.
