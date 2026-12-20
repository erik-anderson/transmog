# ADR 0008: Traffic workspace and script isolation

Status: accepted

## Context

Transmog needs traffic inspection and automation without moving
durable product state or a JavaScript runtime into the proxy core. Built-in
rules and scripts must produce the same auditable interception actions. Response
bodies are potentially sensitive and hostile, while locally-authored scripts
can still contain mistakes or compromised dependencies.

## Decision

1. The proxy core exposes a finite per-exchange registration-provider
   contract. Product configuration remains outside the core. Each admitted
   exchange receives an immutable registration snapshot, and every rule or
   script keeps its own stable interceptor identity.
2. Request and response bodies are retained by a product-layer circular store,
   separate from the session metadata catalog. Retention and memory/disk policy
   are explicit product preferences. Metadata survives body loss, truncation and
   eviction. Current defaults belong in
   [the retention guide](../product-state-and-support.md).
3. Built-in rules are the preferred path for common conditions and mutations.
   Scripts return phase-specific immutable results for advanced decisions. A
   result validates related edits, bounded evidence and exchange-local state
   together. Native body filters select complete-message or incremental hooks
   before decoding. Complete-message hooks finish before outgoing headers are
   committed. Incremental hooks use exchange-local bounded pending input and
   normally send headers promptly; explicit initial inspection holds headers
   until that stage releases them. Unselected bodies retain streaming behavior.
   The [script API](../scripting.md) owns the contract.
4. JavaScript runs in a dedicated `transmog-script-host` process, normally one
   process per active script. The host has no filesystem, network, environment,
   process, UI, registry, clipboard, timer, WebAssembly, dynamic import, or
   string-code-generation capability. Only the bundled capability-free
   `transmog:api` helper module can be imported. Execution loads immutable saved JavaScript;
   TypeScript is the default authoring language and emits JavaScript during
   explicit authoring actions. Direct JavaScript authoring preserves executable
   bytes. Saved drafts, the latest successful build, and applied/paused artifacts
   are distinct. Loading, resuming and retrying validate stored JavaScript without
   TypeScript transpilation. The executable artifact and its source map survive
   restart independently of compiler changes and newer drafts; provenance is not
   a compatibility guarantee for later scripting API or runtime changes.
5. V8 limits are defense in depth. Windows Job Object and restricted-token or
   AppContainer policy form the operating-system containment boundary. The
   supervisor owns authenticated bounded IPC, deadlines, termination, and
   fail-closed recovery.
   Each Windows host leases a zero-capability Less Privileged AppContainer
   (LPAC) and gets a new kill-on-close Job Object with one-process, memory,
   and UI limits. Each worker kind has up to 64 stable identities, allocated
   on demand. A named mutex reserves each identity across concurrent desktop
   sessions. The bootstrap derives a SID from a case-normalized
   `Transmog.Derived.<namespace>.<slot>` name without registering a profile.
   It skips slots with existing profiles or saved loopback exemptions.
   Before reuse, it also checks for leftover package files and registry
   storage because either can survive without a registered profile. If the
   bootstrap cannot verify any slot is safe to reuse, it derives
   a one-use SID from a random `Transmog.Ephemeral.<nonce>` name. Both paths
   require an exclusive lease, an unregistered SID and no loopback exemption.
   Supervisor limits still apply. Launch never edits Windows exemptions or
   storage ACLs.
   Each launch starts a new process with fresh IPC handles and its own memory.

   As in [Chromium's token implementation](https://github.com/chromium/chromium/blob/main/base/win/access_token.cc),
   the bootstrap resolves `CreateAppContainerToken` from the loaded
   `kernelbase.dll`. It uses a restricted copy of its own token and no
   capabilities. This export is outside the public SDK. If it is unavailable,
   the launch fails. A derived SID alone failed with
   `ERROR_FILE_NOT_FOUND` through the normal profile-based launch API.
   The explicit token still needs the process creation opt-out from grants
   to ALL APPLICATION PACKAGES. Before resuming the worker the bootstrap
   checks its actual SID and empty capability list. An in-memory access check
   must deny a right granted to ALL APPLICATION PACKAGES and allow a distinct
   right granted to ALL RESTRICTED APPLICATION PACKAGES.

   Before reading input, the worker requires a verified LPAC token, job
   membership and an environment free of user storage paths and the MCP
   access key. Workers have no storage operations to initialize. The Windows
   lifecycle test probes temp and registry permissions individually and
   verifies that the worker cannot read private application files. These
   probes do not run at startup.

   The extension registry reads the declared files. The supervisor sends a
   bounded, immutable snapshot over the worker pipe. The worker validates the
   inventory, lengths and digests before executing the code. It receives no
   source file handles or directory grants. The trusted bootstrap launches
   the installed helper without changing permissions on its executable or
   the desktop data directory.

   A trusted bootstrap creates the child suspended with
   Job Object membership assigned atomically through the Windows
   [creation attribute list](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-updateprocthreadattribute).
   Cancellation cannot orphan a child before a separate assignment. An explicit
   handle list limits inheritance to the three IPC streams. The environment
   contains only structural Windows variables. Before resuming the child,
   the bootstrap duplicates a handle to the lease into the child with zero
   access rights. This keeps the identity reserved during job termination
   even if the bootstrap itself is killed.
6. A script error aborts the affected exchange. An invalid saved revision never
   replaces the last valid active revision. Diagnostics identify the script,
   revision, phase, available source location, and resource failure without
   automatically including credentials or body bytes. Explicit script-authored
   annotations are retained with exchanges; diagnostic strings remain live-only.
7. Captured content never executes in the application origin. Text and byte
   views are bounded and escaped. Image decoding occurs in a separately
   restricted worker before the WebView receives raster output.
8. Monaco is a locally-packaged authoring component. The desktop gates TypeScript
   builds on its existing syntax and type diagnostics; saving drafts remains
   available with errors. Native validation enforces syntax, exports, capabilities
   and artifact integrity without full TypeScript type checking. The script host
   remains authoritative for runtime behavior; Monaco never executes traffic
   scripts. An unavailable applied sandbox is reported separately from draft
   errors and configured activation.

## Consequences

- Headless applications can reuse the workspace and script
  supervisor without Tauri, WebUI, or Monaco.
- Dynamic rules can change without restarting the listener while in-flight
  exchanges remain deterministic.
- Script activation consumes a finite process slot and fails atomically when
  isolation or capacity is unavailable.
- Language changes preserve authored work and require explicit save/apply.
  Returning to TypeScript requires comparing generated JavaScript with the current
  JavaScript draft; the [authoring guide](../automation.md#traffic-script-authoring-and-execution)
  owns that workflow and its recovery controls.
- Body retention requires explicit quota, cleanup, range-read, and loss-state
  APIs rather than growing the in-memory session catalog.
- The V8 binary and Monaco assets increase build and package size and therefore
  require exact pins, reproducible caching, license evidence, and offline build
  tests.
- The V8 dependency is exactly pinned, its Windows archive is checked by SHA-256
  and downloads can be primed before offline builds. Current dependency versions
  and manifest ownership belong in [the dependency map](../dependencies.md).

## Rejected alternatives

- A single opaque product dispatcher was rejected because existing hook audit
  attribution is registration-based and would hide the rule or script that
  changed traffic.
- Running scripts in the Tauri WebView was rejected because it would mix
  captured hostile content, editor state, and traffic authority.
- Running V8 in the proxy process was rejected because an isolate alone is not
  the intended security boundary for untrusted code.
- Making every header rule a script was rejected because it adds IPC latency,
  runtime availability, and a larger failure surface to common deterministic
  operations.
- Persisting decoded duplicates of every body was rejected because it doubles
  sensitive storage and quota pressure; decoded representations are derived on
  demand under content-processing limits.
