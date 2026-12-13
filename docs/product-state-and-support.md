# Product state, retention and support

Each desktop workspace keeps its own settings, rules and saved captures.
The app shares its interception certificate, installed extensions and
diagnostic log across workspaces.

## Persisted state

Desktop workspaces use sibling folders beneath
`%LOCALAPPDATA%\Transmog\Workspaces`. Each named workspace has a
`workspace.json` manifest, preferences, saved automation rules, a list of
enabled extensions, assets and saved TMCap files. The first workspace
uses the existing `Unnamed` folder when it is named. Folder names stay stable
through display-name changes so open files keep working after a rename. Windows
proxy recovery records also live outside individual workspaces.

Enabling **Keep traffic between launches** creates `retained-traffic.tmstate`
in that workspace. It contains an unencrypted copy of retained traffic and
available bodies. It can be empty after you clear Traffic. Each successful save
replaces the previous copy. Turning retention off deletes the file. The copy
stays out of the saved-capture library, its MCP listing and duplicates of the
workspace setup. Archiving a workspace keeps its files in place.

An older Canary profile can stay in place. The desktop initializes its
workspace stores alongside prior settings and leaves earlier captures and
authored assets available on disk. If you used MCP before named workspaces,
create a new access key and choose which workspaces it can see.

[MCP access grants](mcp.md) use a separate authoritative store for key verifiers,
permissions, scope, expiry and revocation. New and replaced keys have a Windows
user-bound encrypted copy for reopening agent configuration. Plaintext keys never
enter the settings store. The connector uses local discovery data to locate
the desktop and verify its certificate. Control handles and send retry
records expire when that desktop run ends.

Persisted product settings include theme, table/pane layout, window geometry,
connection configuration, live-entry/body-retention policy and explicit
recent-path choices. The Preferences and Connection tabs save and revert their
own drafts. See [network profiles and connection settings](network-profiles.md)
for choices, defaults and activation. Profile definitions and the active recipe
snapshot have independent revisions; saving a definition does not activate it.

`configureSystemProxy` remembers the desktop's routing choice for its next new
run. It defaults to `true` when absent. The routing selector saves it separately
from ordinary Preferences. A running listener reports its own effective mode.

Live traffic, captured headers and bodies, credentials, breakpoint envelopes,
controller capabilities, replay drafts and CA private keys are not settings.
Recent artifact references are retained only when the user opts in.

Traffic scripts use a separate workspace for saved drafts, retained language
sources and JavaScript recovery history, the latest successful authoring build,
and applied or paused artifacts. Saving a draft does not build or activate it;
building does not save the editing draft or apply it. Persisted artifacts include
the exact executable JavaScript, source map and provenance. Unsaved editor work,
validation candidate tokens and editor Undo/recovery choices are not the saved
editing baseline. See [script authoring](automation.md#traffic-script-authoring-and-execution)
for save, language-switch and conflict recovery actions.

The script workspace uses `scripts.0.json` and `scripts.1.json` in its workspace
folder. The filename prefix is independent of the payload
schema. Startup deletes slots declaring an older schema, without migration, then
selects the newest readable current generation. If only obsolete slots existed,
it starts with an empty script workspace. Current-schema, future-schema and
unrecognizable files are preserved; if none is usable, loading reports an error.
A blocked obsolete-slot cleanup does not prevent loading a usable current slot.
A loaded applied artifact can remain configured while its sandbox is unavailable;
the editor exposes that state and can retry the exact artifact without applying a
newer draft. Field and validation details belong to
[the script workspace model](../crates/app/src/scripts.rs).

Debugger breakpoints use the adjacent `scripts.debugger.0.json` and
`scripts.debugger.1.json` generations. They retain file identities, statement
anchors, enabled state and conditions. Capture windows share extension breakpoint
preferences while keeping worker control separate. Console history, results,
variables and runtime handles stay in memory and are excluded from support bundles.

Response sets persist one current response collection, notes, explicitly named
versions, and an independent applied live snapshot. Saving current content does
not alter applied live traffic. Named versions, live pause and the global
saved-response pause are separate choices. The whole-collection editor draft
remains in the mounted workspace for the current session.

Saved demos retain exact reviewed available captured page/resource bytes and
saved response modifications, including copied linked-file bytes. They survive
Traffic clearing, retention and restart; current edits or deleting a named
version never mutate them. Replace/delete is explicit, and deleting the owning
set removes its saved demos. A remembered captured-page association alone keeps
only identity and URL, without retaining capture bytes. See [response
sets](automation.md#response-sets) and [captured previews](captured-page-preview.md).

Saving a trace preserves network evidence, not the automation workspace. Use
[portable cases](portable-investigations.md#desktop-transfer-and-package-apis)
for reviewed sharing, optional package encryption and explicit plaintext working
copies. Copying the application-state directory is not a supported transfer format.

Imported rule definitions, identity mappings and asset metadata share one atomic
automation commit. Imported response sets start paused without an applied
snapshot; ordinary rules start disabled. Existing activation and drafts remain
independent. Working cases store their own manifest history and immutable objects,
outside application preferences.

Response assets persist the chosen copy/link behavior. Linked assets retain an
absolute path even when the file is unavailable; they do not silently become
copies or fall through to the origin. Copied assets may retain their source path
as informational provenance, but serving uses stored bytes and never reopens it.
These file paths belong to explicitly authored response assets, not preferences
or retained Traffic. The copy/link choice lives in response asset storage.

Live linked responses use in-memory snapshots. Identical active
encoded responses share their bytes until the last consumer finishes. Their hashes and selected rule/asset revisions are capture evidence,
without the external file path. Historical body bytes use the ordinary capture
store and its existing privacy, retention and eviction policy. Snapshot identity
alone does not retain a complete body. Explicit TMCap recording/saving preserves
the metadata and available body bytes; see [trace saving](trace-saving.md).
Captures, explicitly copied assets, exports and saved demos can still contain
response bytes on disk.

[Literal response edits](automation.md#literal-edits-to-fresh-responses) persist
with automation generations. Disabled drafts remain inactive; operation outcomes,
counts and hashes follow capture retention rather than creating a permanent
body store.

Settings provides Save, Revert and Ctrl+S. Narrow layout saves merge with other
settings so a stale workspace snapshot cannot overwrite newer preferences.
Process inspection saves check the editor's baseline, preserve the inactive
include/exclude lists, and publish the policy to new connections only after
persistence succeeds. Unrelated settings and window saves preserve the current
process policy and HTTPS decryption choice, including a saved tunnel-only run.
Enabling HTTPS decryption validates the run's certificate before persistence;
successful saves publish the certificate and mode together for new CONNECT
requests on the same listener. Disabling retires intercepted connections without
interrupting admitted requests; later requests cannot reuse their HTTP/2 or
HTTP/3 upstream connections. Existing opaque tunnels retain their mode.
Failed validation or persistence leaves the saved mode and active capture intact.
Conflicting edits or a proxy start in progress leave the draft available to retry.
Each save writes and flushes a temporary file, then atomically publishes a new
numbered generation. Startup validates the newest generation and quarantines
corrupt state, falling back to a retained valid generation or safe defaults.
Narrow profile writes merge with independent layout, window and certificate-policy
saves and reject stale catalog revisions. Exact fields, validation and supported
state migrations belong to [the product-state model](../crates/app/src/product_state.rs).
Network changes use the profile API rather than whole-state saves. Uncertain
preference recovery disables remote access and recovered client-certificate
rules until explicitly re-enabled, including after interrupted recovery.

Workspace preferences live in the workspace folder in the
`preferences.<generation>.json` family. Persistence errors remain visible and
cannot participate in proxy shutdown or host restoration.

## Retention and privacy

The [Auth inspector](auth-inspection.md) masks secret fields and requires explicit
reveal/copy. This display masking does not change retained traffic, rewrite
captures or expand capture/export redaction to URLs or bodies. Original source
navigation can show unmasked values. Active auth values and reveal state are
ephemeral, outside preferences and diagnostic history.

Captured-page previews use fresh InPrivate browser sessions for each run. Reload
keeps the session and its frozen responses. Transmog holds decoded responses in
memory. After a crash, WebView2 profile files, paging files or crash dumps may
still contain browser or response data. See the [preview privacy boundary](captured-page-preview.md#isolation-and-implementation).

WebSocket/SSE history follows the request/client and response/server content
privacy choices. Its message history is separate from the HTTP body buffer;
see [stream inspection](stream-inspection.md) for limits, lazy saved content and
the distinction between active streams and open-at-capture evidence.

Closing a workbench releases its live traffic, Undo history and temporary body
files. Saved traces, recordings and any automatic workspace copy remain on disk.
Traffic → Clear all acts across the whole list and filters. At 100 MB or more, Undo expires
after five minutes and releases the data; at 1 GB or more, data is released
immediately and Undo is unavailable.

New installations retain request and response bodies and include bodies in
explicit recordings. Sensitive header values are collected by default; the Privacy redaction checkbox is initially unchecked.
**Settings → Preferences** offers persistent redaction of Authorization,
Proxy-Authorization, Cookie and Set-Cookie values for newly received traffic and recordings. Header names,
ordering, duplicates and measured original lengths remain available. Changing
redaction does not rewrite retained traffic or saved files. Export-only redaction
applies just to the new copy; bodies, URLs and metadata can still contain private
data. TMCap and SAZ exports offer password encryption. [Trace formats](trace-saving.md#choose-a-format)

Live-entry retention has no count cap by default. An optional maximum evicts
older completed live entries, preserves imported entries and allows active
requests to finish before eviction. Changing that maximum applies immediately.
The count limit works independently of the memory settings.

**Automatic** keeps new bodies in memory with no hard byte limit. When the
native Transmog process uses more than half of physical RAM, it removes the
oldest completed live entries and their bodies in batches, checking memory
again between batches. This includes memory used by other work in the process.
Active transfers, the newest live request, pinned evidence and imported traces
stay available. Each window also removes older desktop Composer sends under the
same pressure, keeping its newest send. Composer history stays in memory and has
no automatic cleanup in other buffer modes.

A single large exchange can exceed the threshold. If RAM or
process usage is unavailable, cleanup waits for a valid reading. The system can
still run out of memory.

**Keep all in memory** disables this cleanup. **Custom maximum** sets a hard
body buffer budget. Custom limits up to half of RAM use memory, larger limits
and **No max size (writes to disk)** use disk. Storage changes apply to new
boundaries without moving retained memory bodies to disk.

Desktop request capture defaults to **Unlimited**. You can choose **25 MB**
(25,000,000 bytes) per original or effective request boundary, or set a custom
limit from 1 MB to 1 TB (1,000,000 MB). Earlier versions saved the same value
for the default and the 25 MB preset. On upgrade, Automatic storage switches
that preset to Unlimited. Other storage modes and custom limits are preserved.
Reaching an explicit retention cap records an incomplete prefix and full
observed byte counts. Forwarding continues. Recordings
snapshot their policy when started. Saved traces have no fixed byte-size or
record-count ceiling, while metadata indexing and processing stay bounded.
Oversized or unknown-length requests in Auto routing stream over HTTP/1 or HTTP/2
rather than requiring a buffered HTTP/3 retry.

Starting the proxy does not create a trace journal. [Save copy and explicit
recording](trace-saving.md) write files. The [CLI recorder](cli-support-capture.md)
has separate preferences and root ownership under `%LOCALAPPDATA%\Transmog-cli`.

Desktop automatic-check preferences and update reminders use a separate bounded `update-preferences.<generation>.json`
store under the same product-state root. Independent Settings saves cannot
overwrite the reminder deadline. Three generations are retained; updates preserve
them, and uninstall removes only their owned numeric filenames. Staged installer
bytes and installation consent are scoped to the running app session.

## Operational diagnostics

Operational diagnostics are bounded, redacted and separate from traffic.
The desktop writes `%LOCALAPPDATA%\Transmog\diagnostics.jsonl`, rotates the log
and reports lifecycle, host integration, certificate, command and frontend errors.
Workspaces share this log and the desktop build details.
Messages containing credentials, private-key markers or local paths are replaced
before reaching memory or disk. Diagnostic write failures are non-fatal.

**Settings → Support → Technical details** shows the active log path and a report
with app/dependency versions, OS, native WebView runtime, state schema and recent
events. Technical details also include the compiled source commit (unavailable
for source archives), modified state (unavailable without a fresh snapshot from
the portable build runner), target, Cargo profile, Rust compiler, scripting
compiler/runtime versions and bundled TLS/Chromium source
and policy baselines. Desktop library versions come from the desktop host;
SDK reports do not claim desktop-only dependencies. Installed WebView and
effective runtime settings remain runtime observations.
It contains no captured traffic. A support bundle is a create-new ZIP
with `diagnostics.json` and `product-state-summary.json`; it excludes bodies,
HTTP header values, credentials and private keys. Recent paths require both the
saved privacy opt-in and an opt-in for this export.

## Support procedure

1. Stop the proxy normally; preference or log failures cannot block restoration.
2. Use **Settings → Support → Refresh diagnostics** and inspect the readable
   summary before copying technical details.
3. Use **Create support bundle…** and choose a destination in the save dialog.
   Include remembered capture/export filenames and folders only if needed; file
   contents are excluded. This option requires the saved Privacy permission.
4. If preferences are corrupt, restart and review the recovery message.

A support bundle diagnoses the tool itself. To share captured traffic, review
and save a `.tmcap` trace instead.

## Third-party credits

**Settings → About → Credits** opens a scrollable modal inventory with dependency
versions, licenses, copyright notices and vendored native library notices. The
notices ship with the app and are available offline. Builds require version-pinned
license snapshots when published dependencies omit their license files.

## Customer website incidents

[Support capture profiles and incident intake](support-capture-profiles.md) guide
website evidence collection. They are separate from operational Transmog support
bundles and network profiles. Profile-only CLI choices, incident navigation and
export reviews are run/window state, not global preferences containing captured
notes. Incident marks belong to explicit recorded artifacts; normal proxy startup
does not create a journal. Review original context and HTTP/stream content before
sharing; header redaction alone does not anonymize them.
