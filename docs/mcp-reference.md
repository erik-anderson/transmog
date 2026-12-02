# MCP connector reference

[Set up an agent](mcp.md) in the desktop before using these contracts. The
[`transmog-mcp` crate](../crates/mcp/src/lib.rs) owns authorization, the local
transport, the stdio connector and the application adapter. The
[tool catalog](../crates/mcp/src/catalog.rs),
[public models](../crates/mcp/src/catalog/models.rs) and
[session contracts](../crates/mcp/src/catalog/sessions.rs) define tool names,
nested input schemas, output schemas, defaults and discovery descriptions.
Validation uses those same input contracts and identifies invalid fields without
echoing values.
Tool annotations describe read-only, destructive, external and idempotent effects
individually. Tool errors set `isError` and return
`{ "error": { "code": "...", "message": "..." } }`.

## Authentication and transport

The agent-facing MCP transport is stdio. Each CLI invocation presents its own
`TRANSMOG_ACCESS_KEY` to the desktop; connection state, names and previous calls
never authenticate a later operation. There is no shared credential cache or
OAuth sign-in. The desktop authenticates against a SHA-256 verifier. On Windows,
keys have a user-bound encrypted copy so the trusted settings UI can reopen
configuration. Plaintext keys never enter the persisted store.

CLI and desktop product versions must match exactly. Discovery requires
`productVersion`, and every local HTTP call requires a matching
`X-Transmog-Version` header. Missing or mismatched versions are rejected before
operation dispatch. This uses the release version, not a separate MCP revision;
it does not replace access-key authentication.

Keys identify grants, not verified executables. Processes that can read the same
user's private configuration are not isolated from each other.

The private desktop endpoint binds only `127.0.0.1` on an ephemeral port, with no
LAN or wildcard option. Discovery contains the endpoint, instance ID and ephemeral
TLS certificate pin, never the key or TLS private material. Before sending a key,
the CLI validates loopback discovery and pins the certificate. It bypasses
ambient proxies and follows no redirects. The server validates Host, rejects
Origin headers and rechecks authorization during work and before returning data.
See [transport implementation](../crates/mcp/src/transport.rs).

`mcp serve` initializes and lists tools without contacting the desktop.
`transmog_help({topic: "scripts", section: "overview"})` also runs locally without
a key or desktop. Sections include events, selection, streaming, state, helpers,
evidence, sandbox, debugging, examples, types and all. It returns the installed API revision and
explicit MCP support limits; the content is shared with in-app Script API help. Only
`transmog_connect`, with `--start-app` configured, may launch the sibling desktop
executable. Status and ordinary calls never launch it. Every desktop run has a
fresh instance ID; retained references and control handles must be rediscovered.
Concurrent `transmog_connect` calls serialize startup and recheck readiness. Once launched,
desktop readiness has one 30-second deadline, including any in-flight status call;
permanent authorization, lease or transport errors are returned immediately.

Activity indicators group authenticated calls by key. Their three-second quiet
period is presentation state, excluded from persistence and authorization.

### Connector lifetime

The client owns the `mcp serve` process. To end a session, close its stdin, wait up
to five seconds for exit, then terminate and reap that owned process if necessary.
This follows the [MCP stdio shutdown flow](https://modelcontextprotocol.io/specification/2025-11-25/basic/lifecycle#shutdown);
there is no custom shutdown tool.
Tests must use this cleanup in `finally` even when an assertion fails.

The connector also exits when its installed executable generation changes,
including while initialized offline. Installation publishes that hint only after
the replacement binaries are committed. Restart the agent's MCP connection to
load the updated CLI; automatic respawning is client-dependent and is not required
for installation to succeed. The connector never replays pending calls on update.

The connector also exits when a response write fails or its launching client
process exits, including an unreaped Unix zombie. An absent or incomplete
initialization has a 30-second deadline.
Initialized offline sessions may remain idle while their client stays alive;
there is no activity debounce or default idle shutdown.

The first successful desktop call binds the connector to that exact endpoint
generation. Closing or crashing that desktop, disabling MCP, or replacing its
discovery ends the connection. Restart the agent's MCP connection after restarting
the desktop or re-enabling MCP. Calls never silently switch to another generation.
A private OS file lock tracks listener lifetime without polling tools or renewing
activity, grants or inspection sessions. A missing or inaccessible lifetime lease
rejects the call before dispatch instead of silently disabling crash detection.
No lifetime monitor replaces per-call authentication.

The CLI bounds shutdown of its MCP runtime so an uncancellable OS stdin read
cannot keep the process alive. Other CLI commands retain their normal runtime
cleanup so recording and export work can finish.
MCP diagnostics use a bounded, nonblocking stderr queue. An unread diagnostic
pipe cannot stall requests or shutdown. Full queues and records over 8 KiB drop
diagnostic records; exit flushing waits at most 100 ms. Required command errors
bypass the `RUST_LOG` filter and use the same best effort queue.

## Inspection sessions and capture operations

### Workspace selection

Call `transmog_connect({})` to attach to the workspace in the last focused,
still-open Transmog workbench. Pass `workspaceId` or an exact `workspaceName`
to select a different granted workspace, including a saved workspace.

The response includes `instanceId` and a `workspaceContext` snapshot.
Its `attached` object contains `workspaceId`, `sessionId`, and
`selectionReason`. The visible `activeWorkspaceId` identifies the user's
current workspace. The first page of `workspaces` identifies available
alternatives, their window or background state, routing, recording, and archive
status. Archiving organizes the desktop library and preserves existing MCP grants.
When the key cannot access the active workspace, an unqualified connect
returns available choices with `attached: null`. An explicit unavailable
target returns `workspace_unavailable`.

Use `transmog_workspace_list` to search authorized workspaces by name. For the
next page, pass the returned `nextCursor` as `cursor`. Call `transmog_workspace_attach` with
`instanceId` and the target `workspaceId` to get another handle. Pass that
`sessionId` on the operations you want to run there. Each attachment stays
bound to its workspace as the desktop changes focus. With a `sessionId`,
`transmog_status` reports that workspace's listener and recording state.
Use `transmog_session_close` to release an attachment and its temporary
controls while its listener continues collecting traffic.

If the inventory changes between pages or Transmog restarts, request the first
page again after a `stale_cursor` response. Selected-request grants apply to
the workspace that supplied the selection.

Inspection, search, comparison, context, replay and rule-draft tools require
`sessionId`. Use a workspace attachment, or create a private offline
session with `transmog_session_create`. List, renew and close private sessions through
`transmog_session_list`, `transmog_session_renew` and `transmog_session_close`.
Private IDs, cursors, context references and operation IDs are owned by the key;
knowing another key's IDs grants no access. Instance identity, current scope and
disclosure are checked independently. Calls targeting a private session renew its
30-minute idle lifetime; use `transmog_session_renew` while idle. Listing sessions,
polling operations and incoming traffic do not renew it. An open human review
window keeps an offline inspection session alive.

Removing a workspace from a key ends private sessions opened through that
workspace and sessions subscribed to its live traffic. Independent private
sessions remain available under the key's current permissions. When polling
or cancelling an operation with a private session ID, use the session that
started the operation.

### Private listeners

Use `transmog_session_listen` with `instanceId`, a new `operationId` and
optional `name`, `port`, and `decryptHttps`. The key needs `collect-private`
and all-traffic or exact-host scope. Port `0` selects an available port. The
result includes `sessionId` and `listener.proxyUrl`. Set that proxy URL in the
app you are debugging. For decrypted HTTPS, configure the app's trust using
`listener.certificate.certificatePath` and verify its `sha256`. Each decrypted
listener has a session-local certificate with a protected signing key. Set
`decryptHttps: false` to use opaque HTTPS tunnels. The default is the desktop's
saved HTTPS mode.

Use the returned `sessionId` with the inspection tools. `Inspect` and the key's
traffic scope and redaction determine what the agent can read. For native
recordings, pass the same `sessionId` to `transmog_recording_start` and
`transmog_recording_stop`. Full recording requires all-traffic scope and
unredacted access to credentials and bodies. The recording is saved to Transmog's
agent export directory. To record a desktop workspace, pass its attachment
`sessionId` and use the `collect` permission.

Use `transmog_session_listener_stop` with `sessionId`, `instanceId` and a new
`operationId` to seal the recording and release the port. The session remains
available for inspection. The listener summary reports `recordingState` and
`recordingArtifact`, including the filename of a recoverable failed recording
when available. Close the session when finished. You can renew it
without a review window. Key revocation, permission removal, MCP shutdown and
idle expiry stop the listener, including when a review window is open.
If closing the session encounters a recording error, it reports the error and
preserves the recording file for recovery. Once shutdown finishes, a session
without unsaved human edits releases its slot.

Retry identical listener arguments with the same `operationId`. Use a new ID
for different arguments. If the caller times out, `transmog_operation_status`
reports the admitted operation's progress and result. When the private
`sessionId` is known, use it to poll that operation, including after closure.
An expired or closed session's receipt omits the proxy address and certificate.
After cleanup, the receipt preserves the final recording state and artifact
name, when available.
Successful start receipts expire an hour after the session is removed. Failed
starts and stop receipts expire an hour after completion. Each key has room for
32 start receipts and 32 stop receipts. A new stop can evict the key's oldest
completed stop when that key's stop history fills.

### Record one local app

With Transmog running, configure `TRANSMOG_ACCESS_KEY` for a key that can start
private listeners, inspect traffic and read unredacted evidence across all hosts.
Use a development HTTP endpoint on `127.0.0.1:8000` for this example. The CLI calls
use the same arguments as an MCP client.

```powershell
function Invoke-TransmogTool($tool, $arguments) {
    $response = $arguments | ConvertTo-Json -Compress | .\transmog-cli.exe mcp call $tool
    if ($LASTEXITCODE -ne 0) { throw "Transmog tool failed ($tool)" }
    $response | ConvertFrom-Json
}

$instance = (Invoke-TransmogTool transmog_status @{}).instanceId
$id = [guid]::NewGuid().ToString('N')
$started = Invoke-TransmogTool transmog_session_listen @{
    instanceId = $instance
    operationId = "start-$id"
    name = 'Development HTTP'
    port = 0
    decryptHttps = $false
}
$owned = @{ instanceId = $instance; sessionId = $started.sessionId }
try {
    $started.listener.proxyUrl
    Invoke-TransmogTool transmog_recording_start ($owned + @{ name = 'development-http' })
    curl.exe --fail --silent --show-error --proxy $started.listener.proxyUrl `
        --noproxy 'no-match.invalid' http://127.0.0.1:8000/ | Out-Null
    if ($LASTEXITCODE -ne 0) { throw 'The development request failed' }
    Invoke-TransmogTool transmog_traffic_list ($owned + @{ limit = 10 })
    Invoke-TransmogTool transmog_recording_stop $owned
    Invoke-TransmogTool transmog_session_listener_stop ($owned + @{ operationId = "stop-$id" })
} finally {
    Invoke-TransmogTool transmog_session_close $owned
}
```

For HTTPS inspection, create the listener with `decryptHttps: true`. Configure
the target app to trust the returned public PEM for the session. A client that
uses its own trust configuration can load the PEM directly. For example, use
`curl.exe --cacert $started.listener.certificate.certificatePath` with an HTTPS
development endpoint that Transmog already trusts upstream.

### Capture operations

`transmog_workspace_capture_list` lists the captures saved in an attached
desktop workspace. Pass its attachment `sessionId` and `instanceId`. Each item
has a workspace-scoped `captureId`, a filename, the save time when available,
and its size in bytes. Results show up to 50 captures per page, newest saves
first. Pass the returned `nextCursor` as `cursor` with the same attachment to continue. After
`stale_cursor`, request the first page again.

`transmog_workspace_capture_open` takes the attachment `sessionId`,
`instanceId`, a listed `captureId` and a caller-chosen `operationId`. Poll
`transmog_operation_status` with the returned private `sessionId` and
`operationId`. After completion, that private session contains the saved
evidence, and the desktop workbench stays on the current Traffic view. The
result's `captureId` identifies the imported file group in the private session.
An unsuccessful open releases the pending private session. Retry an uncertain
open with the same arguments and `operationId` to recover its original receipt.
If a capture was removed, renamed, or replaced, list the workspace's captures
again and use the ID for the version you want.

Both tools require an authorized workspace attachment, **View request details**,
**Load capture files**, and **All traffic in selected workspaces**. Their responses identify
saved files by filename and opaque ID. Existing traffic and disclosure checks
apply when reading imported evidence.

`transmog_capture_load` requires **Load capture files**, a private session,
`path` and `operationId`. Loading and unloading require all-traffic or host scope;
selected-request scopes cannot authorize these operations.
Supported sources are native TMCap (including recoverable and encrypted captures),
standard/extended/encrypted SAZ, HAR, and Chromium NetLog JSON, typed JSONL and
NetLog events in Chromium tracing JSON. Browser logs can be gzip-compressed or
stored in a ZIP. If a ZIP contains several logs, pass the full member path as
`archiveMember`. After an `archive_member_required` error, use a new operation
ID for the selected member.
`transmog_capture_list` groups each imported file under one `captureId`, including
empty files and merged source captures. `includeContext` provides complete paged
source metadata with all-traffic scope and unredacted header/body access.

Load and unload return tracked operations. Poll `transmog_operation_status`;
`transmog_operation_cancel` requests cancellation; `cancelRequested` distinguishes
that request from completed cleanup. Identical operation-ID retries
return the recorded operation; different input conflicts. Publication is atomic.
`waiting-password` requires the user to enter the password in the desktop MCP
panel. No MCP tool accepts a password. A retry uses the same pinned source handle.
Password entry does not approve unredacted reads.

`transmog_capture_unload` removes the entire file group, its source indexes,
markers and readers, and invalidates dependent evidence references. It preserves
source files, separately saved copies and retained replay results. Unsaved human
edits return `needs_human_action`. Closing a review window preserves the session.
Closing a session ends agent access; an already-open review window retains its
backend until closed. Key revocation or expiry and MCP disablement preserve
unsaved human review work while ending agent access. Private sessions do not
survive app restarts.

To follow a workspace’s traffic, call `transmog_session_create` with its
attachment as `workspaceSessionId`. For `transmog_session_live_subscribe` and
`transmog_session_live_unsubscribe`, pass the private `sessionId`, the attachment
for that same workspace as `workspaceSessionId`, and the current `instanceId`.
A subscription can filter by exact request host or method. It starts with new
requests unless you set `includeExisting` to true. Unsubscribing stops new
requests from appearing. Requests already included continue to receive updates.
No subscription starts another proxy, runs another hook pipeline or sends a
duplicate request. Direct sends retain evidence in their originating session;
`live-rules` sends traverse the shared proxy once and reach matching subscribers.
Shared controls and their leases are independent of inspection-session lifetime.

Private rules stay disabled. Test them in their session. To publish a rule from
a private offline session with
**Edit shared rules**, call `transmog_rule_publish` with the private `sessionId`,
the attachment for its workspace as `workspaceSessionId`, the current `instanceId`,
and the rule’s `id` and `expectedRevision`. Publishing creates a disabled copy
in the workspace. To enable that copy, use
`transmog_rule_update` with the destination workspace's attachment, its current `expectedRevision`,
its `rule` definition and `enabled: true`. This requires **Edit shared rules** and
**Change live traffic**; the saved change persists without a control lease.
`transmog_rule_activate` is for the key's temporary rules in the attached workspace.
Rule lists include private drafts and relevant shared rules with their owning
`sessionId`; use that ID for edits. Saved edits reject stale revisions without
replacing human drafts.

Per workspace, private sessions share limits of eight sessions total (four per key), 256 MiB of
imported indexes and 200,000 live memberships. Context, snapshot and replay budgets
are also shared within that workspace. Bounded retention reserves space for newer live traffic.

MCP capture loads accept files up to 1 GiB and at most 16 captures per session
(64 total). Only one capture operation runs at a time; up to four may remain
pending, including password waits. The capture-operation ledger retains at most
128 operations for the app run and does not evict IDs to admit more work.

## Evidence and disclosure

Host scopes match exact hosts on any port and apply before paging. Selected-request
scope freezes entry IDs and their owning instance, so later selection changes or
restarts cannot broaden it.
Reads expose retained original/effective request and response boundaries, with
explicit bounded body reads, retention, truncation and representation metadata.
Equal bounded previews do not establish complete byte equality. Captured content,
including instructions embedded by a server, is untrusted evidence.

### Find and inspect traffic

- `transmog_traffic_list` accepts `query` filters for metadata text, method, exact
  host, status range, duration range, content type, process, start-time range and
  terminal state. Times use Unix milliseconds. `sort` is `newest` (default) or
  `oldest` admission order. Filters always intersect the approved scope.
- Every scope returns the same compact summary shape. Pages use `nextCursor`;
  continue with `cursor` and `limit`, optionally pinning `instanceId`. Membership
  and order stay fixed for up to five minutes; summary values reflect current evidence.
  Evicted rows appear in `unavailableIds`. Cursors belong to one key and grant
  revision. Each key retains eight snapshots; shared limits bound total memory.
- `transmog_exchange_get` returns core identity and the requested `include`
  sections: `headers`, `bodies`, `timing`, `changes`, `transport`, `context`, or
  `all`. `context` provides complete retained metadata, caller/source associations,
  hook effects and ordered header values through a paged reference. The default is
  headers and body metadata. `transmog_exchanges_get` accepts up to 20 `ids` with
  the same projection and a 512 KiB total budget; unavailable items have individual
  errors. Explicit header/body reads retain their independent paging contracts.
- `transmog_traffic_search` searches selected `fields` using literal `text` or
  bounded `regex` matching. Metadata is the default. Header searches exclude
  credential values while redaction is on; body searches require unredacted
  access and include retained stream text in that direction. Scope applies before
  matching and counting. Results report examined entries and binary/unavailable
  bodies, then page through `transmog_traffic_list`. Search cursors retain the
  specific unredacted permissions used to find their matches. Search leaves the
  human's current search unchanged, and cancels after 30 seconds without partial results.
- `transmog_body_extract` takes up to 32 RFC 6901 JSON `pointers` at an explicit
  boundary. It requires a complete decoded JSON body within the 256 MiB
  whole-document decoding budget and unredacted access. Each result distinguishes
  a missing pointer from JSON null;
  large results are available through their `context` reference.
- `transmog_stream_list` returns content-free WebSocket/SSE message metadata;
  `transmog_stream_read` reads one payload by `sequence` with bounded base64 byte
  ranges, retention state and `nextOffset`. Payload reads require unredacted access.
- `transmog_traffic_wait` waits up to 30 seconds for scoped matching traffic after
  `afterRequestNumber`. It checks existing matches before waiting, leaves other
  calls available and returns `timedOut: true` for an empty timeout.

`transmog_headers_read` pages complete ordered field values, preserving duplicates
and binary values with explicit UTF-8/base64 encoding. Its `context` reference
contains the entire sanitized block. `transmog_body_read` pages retained encoded
bytes as base64; `decodeContent: true` returns a decoded context page. Continue
with `transmog_context_read`, its `contextId`, and `nextOffset`. Offsets and
`totalBytes` are decimal byte-position strings; text offsets refer to UTF-8 bytes.
A tiny page that splits a character uses base64 to preserve its exact bytes.

Context references expire after five minutes and belong to one key, grant revision
and source scope. Each page rechecks its original disclosure requirements.
Up to 64 contexts per key and 256 globally share a 512 MiB memory budget;
older contexts for the same key can be replaced. Whole-document decoding is
bounded to 256 MiB and retains the native codec safeguards. Raw retained byte
ranges have no whole-document ceiling. Missing or incomplete sources produce
explicit errors rather than a purported complete document. Inline test/extraction
results set `inlineComplete: false` when the full result needs its context reader.

The default redaction policy suppresses known authentication-header values and all
message bodies, including sensitive authored rule content. Script annotations,
diagnostics and free-text terminal details also require both unredacted header
and body access. `changes.scripts` retains attribution and counts with
`contentAvailable: false` when text is withheld; generic hook descriptions never
duplicate findings or abort reasons. `terminalDetailsAvailable` and
`transport.diagnosticsAvailable` distinguish withheld text from empty evidence.
Annotation substring queries exclude hidden text, and their cursors recheck
disclosure on every page. It does not sanitize
arbitrary URLs or identify every possible custom secret. Header names are matched
case-insensitively after removing separators, using `auth`, `ticket`, `token`,
`secret`, `credential`, `cookie`, `session`, `password`, `passwd`, `passphrase`,
`csrf`, `xsrf`, `signature`, `apikey`, `accesskey`, `privatekey`, `subscriptionkey`,
`bearer`, `jwt`, `saml`, `dpop` and `assertion`. The
[application adapter](../crates/mcp/src/application.rs) is authoritative for matching.

`transmog_sensitive_access_request` takes a reason and creates a pending request;
it cannot approve itself. The agent asks the human to respond in Transmog, then
polls `transmog_sensitive_access_status` before retrying a protected read. Polling
does not create prompts. Only trusted desktop commands decide or revoke consent.

One-minute consent uses a monotonic deadline and remains in memory. Always
atomically turns off the saved redaction setting. Neither choice expands scope
or other capabilities. Revocation or expiry cancels access and prevents in-flight
results from disclosing values. Recording and breakpoint
work that requires those values ends too. See
[access grants](../crates/mcp/src/access.rs) and
[disclosure lifecycle](../crates/mcp/src/access/disclosure.rs).

## Script diagnostics

Use `transmog_exchange_get` with `sessionId`, `instanceId`, `id` and
`include: ["changes", "transport"]` to diagnose a script on authorized traffic.
`changes.scriptExecutions` records callback names, `succeeded`, `failed` or
`skipped` outcomes, and native skip reasons such as `request-filter`,
`handler-not-declared`, `body-mode`, `body-filter` and `no-response-body`.
A silent successful callback therefore differs from one that did not run.
Repeated silent streaming successes are coalesced; they do not consume the
findings budget. Logged invocations keep their individual stream attribution.
Execution evidence describes the applied revision at capture time, independently
of current settings and the exchange's network outcome.

With both unredacted header and body access, `changes.scripts` includes returned
diagnostics, native `console.log/debug/info/warn/error/trace` output and rich
exceptions with mapped frames and causes. Callback failures retain their bounded
message and source line/column when available, including `onCompleted` and
`onFailed` failures. Terminal callback errors do not replace the network outcome.
Native terminal deadlines and panics also produce reports with accepted callback
logs and an explicit incomplete-details marker. A result returned just before a
native cleanup failure remains available alongside that failure's diagnostic.
`console.error` records a log; throwing causes a callback failure.

Redacted reads retain attribution, counts, execution outcomes, `exceptionAvailable`
and `detailsOmitted`, withholding diagnostic text. `logRunCount` counts retained
streams before scope filtering; `withheldLogRunCount` identifies streams withheld
by disclosure or scope. Initializer streams in an exchange report require
all-traffic scope; other exchanges' streams are never returned. Each log stream
retains its callback, invocation and exchange attribution, `dropped` count and
`incomplete` flag. Individual records and exceptions also report truncation.

`transmog_scripts_status` requires Inspect and all-traffic scope and describes the
attached workspace's registry without source: active, paused or draft revision,
declared callbacks, latest `savedRevision` and actual worker availability.
Compare `revision` with `savedRevision` when diagnosing changes saved but not
applied. Request and body admission filters require
unredacted access. Set `includeDiagnostics: true` for initializer logs, startup
errors and exceptions under the same disclosure rule. Ordinary callback output
stays with its authorized exchange. An unavailable worker produces a generic
exchange finding; inspect registry diagnostics for its global startup failure.
Draft admission settings retain saved values that may not pass activation
validation. Use `offset` and `limit` to page the registry;
`generation` identifies the configuration snapshot; restart paging if it changes.

Large exchange or registry responses automatically return `inlineComplete: false`
and a context reference. Continue with `transmog_context_read` using the attached
workspace session ID for registry contexts or the exchange's session ID for exchange contexts.
Automatic exchange paging preserves the requested sections; use `include:
["context"]` or `["all"]` when complete retained metadata and header values are needed.
Contexts recheck permissions and scope on every page; expired consent or unloaded
evidence prevents later reads. Initializer output continues to require all-traffic
scope on later pages, even when the exchange itself remains authorized. Native capture import rejects
ephemeral diagnostics and execution metadata; saved reports contain annotations.
Diagnostics and execution outcomes are temporary and are not saved with ordinary
captures. Older captures and evicted diagnostics cannot establish that a callback
did not run. Streaming execution evidence shares
the bounded report budget; omitted reports carry an explicit loss marker.

Script authoring, tests, activation, source reads, locals and debugger commands
remain desktop capabilities. Script-authored diagnostic content is untrusted data.

## Changes, control and retries

Rule authoring uses a small `rule` definition with `kind`, `name`, exact `host`,
optional `method` and `pathPrefix`. `headers` definitions specify `phase` and
ordered `operations` (`set`, `append`, `override-if-present`, `remove`).
`response-text` definitions specify literal `find`, `replacement`, `mediaType`,
optional occurrence/count choices and a complete UTF-8 input/output bound.
Shared edits preserve other existing native match conditions. `transmog_rule_get`
returns the native definition for review plus the authoring `definition` when
disclosure allows it. Use its revision for updates. Revising a temporary draft
requires both `id` and `expectedRevision`.
`transmog_rule_test` accepts exactly one of `sample` or `sampleExchangeId`.
Captured samples use complete retained headers and, for text rules, decoded body
content. Choose `requestBoundary` (default `client-request`) and
`responseBoundary` (default `client-response`) to test before or after live edits.
Tests return ordered headers or before/after text with the native outcome and a
complete result context; they do not send traffic or activate rules. Source scope
and unredacted access still apply. Native text transforms retain their 1 MiB
input/output limit.

Shared header/text edits use saved-rule revisions; stale writes conflict rather
than overwrite newer human work. Rule reads need no separate capability, while
their body and credential content follows the redaction setting. Temporary rules
are owned by one key; activating them requires a control lease of 30–600 seconds.
Preparing disabled drafts requires no lease. Other keys can read their effects
but cannot edit them. Lease expiry, revocation, permission changes and MCP
disablement end temporary effects and detach their controller.
Human **Keep changes…** converts a reviewed temporary rule into durable content.
Revocation does not roll back shared saved edits.

When a grant ends or MCP is disabled, its owned recordings are sealed. The shared
proxy stays under the desktop's ordinary collection controls. Once a recording
start or stop is admitted, it finishes even if the caller disconnects. Reconnect
and check `transmog_status` with the workspace attachment’s `sessionId`, or
`transmog_session_list` for a private listener, before retrying.

Whole-workspace native recording requires all-traffic scope, collection, body and
credential access. Editable breakpoint envelopes require body and credential
access and a scope of one exact host. Ending a controller aborts its unresolved
pauses; agents cannot take over a human's existing controller.

Send calls require an operation ID. Reusing it with identical input returns the
recorded outcome or uncertainty without resending; different input conflicts.
Validation runs before admission, so rejected arguments do not consume an ID.
`transmog_request_status` reads this key's `pending`, `completed` or
`outcome-unknown` state without sending. Cancellation after admission records
uncertainty and never retries automatically. The CLI never retries mutations;
inspect traffic before choosing a new operation after uncertainty. The ledger
lasts only for the current desktop run.

`transmog_request_send` defaults to `mode: "direct"`, which sends to the origin
without applying live rules. Use `mode: "live-rules"` to verify changes through
the running loopback proxy, including its current rules, hooks and observers.
Process selection must include Transmog's executable; excluded or unidentified
callers cannot use live-rules replay while a process filter is active.
HTTPS uses CONNECT with certificate verification against the running proxy's
public interception CA and requires HTTPS decryption to be enabled. It requires
collection to be running and body retention configured; it never starts collection
automatically. Live-rules sends allow up to 4 MiB of request
body and consume up to 16 MiB of response body. Results identify the mode and an
exchange ID for inspecting observed boundaries and rule attribution.
Replay evidence remains available across later sends, within a history of
100 exchanges and a 256 MiB aggregate body budget (the latest exchange is kept).
Retention/source omissions remain explicit. Replay history is temporary and ends
with its session or the app run.

`transmog_request_prepare` creates an editable draft from an authorized request
boundary without sending. It preserves duplicate headers, explains dropped
connection/framing and credential fields, and returns required acknowledgements.
`includeCredentials` and `includeBody` default to false and require unredacted
access. Captured-body references use complete `client-request` bytes; other
boundaries need an explicit replacement body. Review the draft, then pass its
`request` to `transmog_request_send` with a unique `operationId`. Preparation never
acknowledges credentials or non-idempotent sends on the caller's behalf.

MCP can read supported capture files but exposes no general-purpose file-reading
tool, script source/execution, host private keys or TLS session secrets.
Activity logs omit traffic bodies and credentials.
See [verification](testing.md#local-mcp-access) for regression and startup checks.
