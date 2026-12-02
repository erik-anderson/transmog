# Roadmap

The [topic guides](README.md) describe current behavior. This page lists planned work and records the workspace design.

## Desktop and traffic workspace

- Extend standalone rule-collection file workflows beyond the implemented case
  open/save and reviewed disabled import in [portable investigations](portable-investigations.md).
- Add request-body auto-response conditions only with explicit retention,
  privacy, resource, and replay semantics.
- Extend headless tooling for persisted automation and script-workspace
  management.

### Editing live HTTP breakpoints

This single-release plan covers the workflow documented in [Pause and edit live traffic](product-shell.md#pause-and-edit-live-traffic).
Set a breakpoint from a Traffic row, the active Traffic
filter, or the Breakpoints workspace. For example, pause only JSON error
responses under `/checkout`, or pause requests from one local app. Open a match
in the dedicated Breakpoints editor, change headers and body together, and
continue. Other traffic proceeds under the current Connection settings.

1. **Make the current pauses usable.** Lead each row with method, host and path.
   Put direction, status when known and caller on a second line. Align the time
   remaining at the right. Keep the deadline visible inside the editor without
   announcing every tick. In a compact window use a full-width editor with
   **Back to paused traffic**.
   Carry that context with the pause so it works before the capture is complete.
   For request headers, show the method and editable path/query alongside the
   read-only scheme, host and port. For responses, show an editable status.
   Reuse the [Composer header and query editors](traffic-inspection.md#edit-and-replay).
   Show readable header values in Name/Value rows, with bulk header text and a
   byte editor for individual opaque values. Preserve duplicate fields, order,
   empty values, untouched bytes, and original query spelling in every view.
   For a body pause, show its content type and size. Start in Text for lossless
   encodings, offer explicit JSON formatting and use Hex for binary content.
   Distinguish decoded body bytes from wire encoding. Verify framing and
   content encoding at the receiver after an edit.
2. **Make each decision explicit.** Pin **Continue original** on a clean draft
   and **Send edited request** or **Send edited response** on a changed draft.
   Keep **Continue original** available after editing and place **Abort exchange** separately. Show what
   changed and provide a reset while the exchange is still paused. Validate
   changes in the app and at the proxy boundary before consuming the decision,
   so an invalid field can be corrected. Explain timeout, client disconnect,
   and successful continuation where the user was editing. On timeout say
   **Request closed when time ran out** when that is the observed outcome.
   An expiring row or
   a new arrival must never redirect a keystroke to another exchange. Keep
   drafts in memory per controller, exchange and phase. Fetch full editable
   detail only for the selected pause so queue refreshes stay small.
3. **Choose and refine what pauses.** Use the same filter editor for a new rule
   and **Edit breakpoint rule** on an existing rule. Offer it from the breakpoint list
   and the matching rule shown beside a paused exchange. **Break on this
   filter** copies the current [Traffic filter](traffic-inspection.md#filter-traffic)
   into a rule draft with its grouping intact. Later Traffic view changes
   affect only the view. Let users choose the next match or every match, on the
   request, response, or both. **Next matching request and its response** claims
   one transaction even under concurrency. Overlapping rules produce one pause
   at each matching stage with all matching reasons. Offer all traffic as an
   explicit scope choice.
   Mark paused rows in Traffic and open them in the Breakpoints editor.
   Add **Stop pausing new traffic** so users can finish
   existing pauses. Bulk continuation offers **Continue 3 unedited** for a
   selection containing three clean and two changed messages. Put **Discard 2
   drafts and continue all 5** in a separate deliberate action. Default to a
   configurable two-minute window with the effective deadline visible. Align the proxy and editor deadlines,
   retain the current close-on-expiry behavior, and surface an earlier client
   disconnect promptly.
4. **Extend the message editor.** Offer a single request or response stop for
   editing headers and a complete body together. This requires a proxy decision
   that applies both before forwarding, with explicit size and streaming
   limits. Keep header-only stops fast. Add URL-encoded form rows and an option
   to pause on the response to this particular request. Include a request-side
   **Respond locally** action that reuses saved-response authoring and shows
   that the upstream server was skipped.

#### Breakpoint filter conditions

| Scope | Conditions available to the editor |
| --- | --- |
| Caller and connection | Local executable or running instance, client IP, scheme, destination host and port, and observed HTTP version. |
| Request | Method, full URL, path, named query parameter, header or cookie presence/value, and request content type. |
| Response | Exact status, status class or range, named header or cookie presence/value, and response content type. Combine these with request conditions. |
| Message content | Body size, decoded body text, and the `operationName` of a GraphQL request. Evaluate body-dependent conditions at a complete-body stop within the configured limit. |

Start with a sentence such as **Pause the next response when host is api.example.test**.
Show the selected conditions. A searchable **Add condition** groups fields by
Caller, Request, Response and Body. Offer operators for the selected field.
Support all/any groups and exclusions, with exact, contains, wildcard, regex
and numeric comparisons where they make sense. Keep exact matching easy to
choose. Preview the number of matching retained exchanges and show examples.
Distinguish missing evidence from a definite mismatch, including for exclusions.
Explain any criterion unavailable at the selected phase before the rule can be
enabled. A response status needs a response stop. GraphQL operation matching
uses `operationName` in a JSON request or in the query string of a bodyless
request. With **Next match** and **Request and its response**, the operation
qualifies the request and the response stop follows from that match. Apply cheap
caller and request conditions first. Only buffer a candidate body when the
rule requires it. When a body-dependent condition cannot be evaluated, forward
the complete message unchanged and report **Skipped · body too large** or
**Skipped · streaming body**. Verify all bytes at the receiving endpoint.

**Break on traffic from this app** uses the executable that owns the connection,
with explicit additional helper names and the [existing caller attribution](client-process-attribution.md).
An app-specific rule skips unidentified or remote callers. Save an executable
name across launches. A temporary single-instance rule expires when that
process instance can no longer be identified.

#### Editing an existing breakpoint filter

Open **Edit breakpoint rule** in its own surface while the rule is enabled or
disabled. Add, remove, or change conditions, preview matches, and discard the draft or save it. While
editing an enabled rule, the last applied filter stays active. **Save rule**
explains “Applies to requests that arrive after you save.” It validates the
draft and replaces the filter in one step for newly
arriving exchanges, including those on reused connections. A validation or
save failure keeps the draft available and the previous rule active. **Save rule**
on a disabled rule keeps it disabled. Editing a spent one-shot rule requires
an explicit **Pause on next match** to pause another exchange.

Each exchange keeps the rule revision in effect when its request arrived.
Already-paused exchanges keep their matching reason, message edits, and
deadline. Closing the filter editor returns to the same paused exchange if it
is still waiting.

**Acceptance walkthrough.** Send the same method, URL, and headers from two
different local executables. Arm a breakpoint for one. With its request open
in the editor, verify the other reaches the server immediately with its
original content and remains visible in Traffic. Repeat with an unresolved
caller and a one-shot rule under concurrent matches. Change the Traffic view
filter after arming and verify the original breakpoint still governs pauses.
With a response paused and a header edit pending, change its active rule from
all JSON errors to only 503 responses under `/checkout`. Verify that a new
500 passes and a new matching 503 pauses on the same connection while the
first draft and deadline are preserved. Repeat after discarding the filter
edit and after a failed save. Exercise named GraphQL operations on a shared
URL and unknown or over-limit bodies under an exclusion. Find the
paused request by caller, method and URL, change a header as text, and verify
the value at the server. Edit a JSON response and verify the
body, encoding and framing at the client. Exercise duplicate headers, an opaque
value, a binary body, size limits, invalid edits, expiry while typing and
controller replacement. Check original, edited and aborted outcomes separately.
Use the real pause message shape in browser fixtures. Repeat queue selection,
editing and submission by keyboard in wide and compact desktop layouts using
the [UX quality routine](ux-quality.md).

At 800×600, use only the keyboard. With a header edit and 15 seconds left,
open the matching rule, narrow it, and save as another request arrives. Verify
which rule is active, that the header draft was not submitted by saving the
rule, and the outcome of the first request. Exercise both returning before
expiry and expiry while the rule editor owns focus.

### Optional named workspaces

The desktop and MCP implementation is documented in [the product shell](product-shell.md)
and [the MCP reference](mcp-reference.md).

A workspace keeps the tools and evidence for a task such as reproducing a
checkout failure. Someone can start the proxy, import traffic, inspect a request
or save a trace before choosing to name anything.

#### Finding and switching workspaces

- **First use.** The top-left brand reads **Transmog**. Choosing **Save as
  workspace…** from the logo or Traffic’s Files menu names the current setup
  in place. Preserve the listener, recording, selection and editor drafts.
  Offer to include selected requests, the active filter or incident window,
  or all retained traffic. Show the reviewed count. Keep the ordinary
  **Save copy…** and capture-viewer shortcuts.
- **After opt-in.** The logo, current workspace name and a chevron form one
  button available from every main workbench view. Use the name in the native
  window title for Alt+Tab. Keep the navigation rail for tasks within the
  workspace. In compact windows, shorten the button label and show the full
  name in the flyout.
- **List.** Show **Open** first, including background captures. Mark the current
  workspace and identify any other window, running mode and port. Follow with
  **Pinned** for closed favorites and **Recent** for other closed workspaces.
  Show each workspace once. An open favorite keeps its pin and returns to
  Pinned when closed. Sort Recent by last use and distinguish matching names
  by folder. Offer rename and reversible archiving on closed rows. Persist
  pins across restarts and renames.
- **Default action.** Selecting a saved or background workspace switches the
  current window in place. Keep the outgoing listener and any recording
  running on their original port, with their own rules, catalog and Windows
  routing. Restore the destination’s view, inspection position and editor
  drafts. Opening a closed workspace starts it with its proxy stopped.
  **Open in new window** is an explicit row action. A workspace already shown
  in another window identifies that window and offers to focus it. Keep
  keyboard search, arrow navigation, Enter and Escape available.

#### What a workspace owns

Save rules and their execution order, response sets, named versions, applied
snapshots and pause state, response assets and demos, scripts, enabled
extension choices, and listener preferences. Preserve ordinary draft/save/apply
semantics. Extension installations, CA keys, OS trust and credentials keep
their existing application or OS ownership. Store a kept traffic session as
a native TMCap snapshot that survives clearing live Traffic. Opted-in
workspaces also maintain an automatic recovery copy of their Traffic view.
Show **Share as case…** beside saved evidence and on the current workspace.
See [product state](product-state-and-support.md)
and [trace saving](trace-saving.md).

Use one readable sibling folder per named workspace under
`%LOCALAPPDATA%\Transmog\Workspaces\`, such as `Checkout staging\`. Each folder
holds a versioned `workspace.json` with a stable ID, the workspace’s configuration
stores, named captures, and a shallow folder for owned assets. Rebuild the
workspace list from manifests and expose **Show in Explorer**. Give the
ordinary unnamed setup an internal identity so naming it preserves its live
listener and recording.

#### Opening an older Canary profile

The new desktop must open a usable Traffic window with the user's existing
`%LOCALAPPDATA%\Transmog` folder in place. A first launch may use an unnamed
workspace and fresh defaults for prior selections, layout, and saved settings.
The user should be able to start work immediately, without clearing the folder,
choosing a different profile, or completing a migration wizard.

Initialize new workspace storage alongside the old files. Treat an absent
workspace directory as an empty library and read workspace manifests only from
the new layout. Startup may skip obsolete or unreadable optional settings
entirely. Leave user-saved captures, cases and authored assets in place. Keep
Windows proxy recovery and certificate ownership at their existing
application-wide locations so a settings reset cannot strand a host change.
If an old MCP grant cannot express workspace scope, leave it inactive.

Use the [native workspace upgrade check](../scripts/test-workspace-upgrade.ps1)
with an isolated profile populated by a released, pre-workspace Canary. Point
the candidate at that **same** AppData root. Verify that Traffic opens, an
existing saved capture can be inspected, and a newly named workspace reopens
after a second launch while the legacy files are still present. Repeat with
an unreadable legacy settings generation. Check host recovery separately with
an interrupted-run fixture. Preserving prior UI selections or translating old
settings is optional.

#### MCP workspace discovery and targeting

Agents should be able to find and work in authorized workspaces while the
person at the desktop continues inspecting their own window. Today the
[connector](mcp-reference.md#inspection-sessions-and-capture-operations) mixes
a special `main` inspection session with key-owned private sessions, and some
collection tools assume the shared proxy. Replace those contracts together.
There is no API backward-compatibility requirement for tool names, schemas,
or handles. The desktop startup requirement for older Canary profiles still
applies.

**Connect in one call.** `transmog_connect({})` authenticates, attaches to the
active desktop workspace when the key can access it, and returns the
`instanceId` and `sessionId` needed for the first traffic call. The ordinary
unnamed workspace participates in exactly the same way. Define *active* as the
workspace shown in the most recently focused, still-open workbench window.
Switching in place updates that window’s workspace immediately. Focusing Codex,
a capture viewer or a utility preserves the last workbench selection. If every
workbench window has closed, there is no active workspace. A running listener
or Windows system-proxy ownership alone does not make a workspace active.

To choose up front, pass `{"workspaceId":"…"}` or
`{"workspaceName":"Checkout staging"}` to `transmog_connect`. Accept one
selector. IDs survive renames. An exact name must match one workspace in the
grant. If several match, return their authorized IDs for disambiguation. A
missing, deleted or inaccessible explicit target returns the same
`workspace_unavailable` error. Never substitute the active workspace after an
explicit selection fails. Explicit selection can load a closed workspace in
the background through the same attachment path.

**Connection context.** Alongside grant information, return one
`workspaceContext` snapshot. Its `attached` field identifies the workspace and
handle the agent can use immediately. `activeWorkspaceId` identifies the
human’s current workspace when visible to the key. In this example the human
is looking at Mobile QA and the agent explicitly requested Checkout.

```json
{
  "attached": {
    "workspaceId": "ws_checkout",
    "sessionId": "session_37",
    "selectionReason": "requested"
  },
  "activeWorkspaceId": "ws_mobile",
  "availableCount": 2,
  "workspaces": [
    {"workspaceId": "ws_checkout", "name": "Checkout", "state": "background", "routing": "system", "recording": true},
    {"workspaceId": "ws_mobile", "name": "Mobile QA", "state": "inWindow", "routing": "manual", "recording": false}
  ],
  "nextCursor": null
}
```

With no selector in that example, return an attachment to Mobile QA with
`selectionReason: "desktopActive"`. If a connect without a selector finds no
accessible active workspace, connect successfully with `attached: null` and
`activeWorkspaceId: null`. The agent can choose from the authorized results or
continue with a private session. An empty grant inventory yields a count of zero.

Include the attached and visible active workspace on the first page, each once,
then other open, pinned and saved choices up to a small page limit. Expose
window/background/closed state, effective listener mode (including stopped)
and whether a recording to file is underway, as permitted by the grant. The
count and cursor cover only authorized results. With dozens saved, the agent can pass `nextCursor`
to `transmog_workspace_list` or search the full list by name. Build selection
and context from the same desktop snapshot. Later focus changes never redirect
an existing handle. The agent can explicitly attach to an alternative from
the response without reconnecting.

| Proposed operation | Contract |
| --- | --- |
| `transmog_connect` | Resolve the optional selector or the active desktop workspace and return the attachment and workspace context above. When configured to start Transmog, carry the original selector through startup and run the same connect operation once the desktop is ready. |
| `transmog_status` | Refresh the grant and authorized desktop context. With a `sessionId`, include that attachment’s workspace and status even if the human has switched away. This is a read-only call against a running desktop. |
| `transmog_workspace_list` | Enumerate the granted workspaces using the same summaries as connect. Accept an optional name query or continuation cursor. Listing is metadata-only and leaves closed workspaces closed. |
| `transmog_workspace_attach({workspaceId, instanceId})` | Return a key-owned `sessionId` for the workspace in this desktop run. Reattaching to the same live context is idempotent. Attach to an existing runtime or load a closed workspace for inspection in the background. Starting a listener or a recording is a separate operation. |
| Workspace operations | Require the target `sessionId` on traffic, rule, collection and recording calls, including start and stop. Resolve it to the correct catalog and listener on every call. Return the workspace identity with status and operation receipts. Explicitly identify both ends of operations such as subscribing a private session to a live workspace or publishing a private draft into a named workspace. |
| `transmog_session_close({sessionId})` | Release the caller’s attachment and its temporary controls. The workspace, its desktop windows, and a workspace-owned running capture continue. Private inspection sessions and their key-owned listeners retain their own close and expiry semantics. |

**Switching for an agent** means attaching to B and using B’s handle on
subsequent calls. The agent can retain A’s handle and compare both workspaces
concurrently. Calls already admitted to A, their retries, and their cursors
stay bound to A. Opening the desktop flyout, selecting a window, or another
agent attaching to B has no effect on either handle. Window focus, pinning and
system-proxy handoff stay explicit human actions in the first version. If an
authorized start requests system routing while another run owns it, return a
conflict and offer manual routing on a free port.

In **Settings → Integrations**, grant access to specific workspace IDs.
Selecting the current setup when creating a key works for an unnamed setup
too. Naming or renaming preserves that grant. Combine workspace membership with
the existing operation permissions, host or selected-request scope, expiry and
redaction on every call. An all-traffic grant covers traffic inside its granted
workspaces. A deleted workspace, revoked grant or stale run handle yields an
error without selecting a replacement. Durable IDs survive restart. Runtime
handles, leased controls and cursors must be reacquired. Keep workspace names
outside the grant out of search results, totals and errors.

#### Implementation and acceptance

1. Separate application-wide state from workspace-owned state. Implement naming,
   reopening and atomic persistence. Verify name-in-place, rename and interrupted
   saves with existing rules, linked assets and enabled extensions. Qualify
   [startup against an older Canary profile](#opening-an-older-canary-profile)
   alongside a clean first launch.
2. Bind desktop commands, events, workers and catalog reads to a workspace.
   Keep the runtime alive independently of its visible window. Multiple manual
   listeners use distinct ports. Reuse current-user desktop/CLI ownership and
   recovery for the single Windows system proxy. Any handoff is explicit in
   the routing control. See [session service](application-session-service.md)
   and [desktop routing](product-shell.md#start-and-stop).
3. Add the logo flyout, window titles and kept captures. Exercise first use,
   switching with a dirty editor, focus after cancel, search among dozens of
   saved names, pinning an open workspace and opening a second window. Check
   long names and keyboard operation in a compact window.
4. Run two listeners with different responses for the same URL. Start a
   recording in A, switch to B, send traffic to both, and return to A. Verify
   that A recorded the intervening requests, B saw only its own traffic, and
   Windows still points to the original owner. Also test port conflicts, a CLI
   owner, failed handoff, crash recovery and closing one workspace.
5. Deliver the MCP grant picker, active-workspace connect, discovery,
   attachments and explicit targets across the connector, tool schemas, status
   and help. Exercise empty-argument connect in unnamed and multi-window use,
   explicit ID and name selection on warm and cold startup, and connect with no
   accessible active window. Verify the first traffic read uses the returned
   handle, including when focus changes during connect. Check pagination with
   dozens saved and conflicting names within a grant. Test a single-workspace
   key against a two-workspace inventory, including direct-ID access. With a
   multi-workspace key, start a recording in A, inspect B while the human
   switches windows, and retry A’s operation. Verify data, rule effects and
   recordings remain scoped, detaching leaves the recording running, revoked
   handles fail, and the Windows proxy owner stays the same.

The [native upgrade check](../scripts/test-workspace-upgrade.ps1) accepts
`-CheckMcp` when the candidate desktop has `transmog-cli.exe` beside it. This
exercise starts two manual listeners in the reused Canary profile and verifies
warm MCP discovery, explicit selection, per-workspace traffic, and recording
continuity across focus changes and detachment. It also opens saved evidence
with a single-workspace key and checks that the selected Traffic row and the
workbench's imported sources stay in place.

**Implementation choices.** Captures are kept explicitly, and duplicating the
setup gives its saved rules and assets independent storage. The last workspace
reopens with its proxy stopped. Closing a window stops its proxy, and closing
the last workbench drains background listeners. Switching presents the destination
at the current window's bounds and retains the outgoing WebView so its editors
and inspection state remain available. The workspace folder keeps its creation
name so renaming a running workspace preserves the paths of its open files.

The design draws on Charles’s [untitled sessions](https://www.charlesproxy.com/documentation/using-charles/sessions/),
Burp’s [resumable projects](https://portswigger.net/burp/documentation/desktop/projects),
Fiddler’s [selected-traffic snapshots](https://www.telerik.com/fiddler/fiddler-everywhere/documentation/inspect-traffic/organizing-traffic),
Caido’s [independent listeners and storage](https://docs.caido.io/app/guides/multiple_instances),
and Wireshark’s [searchable, copyable profiles](https://www.wireshark.org/docs/wsug_html_chunked/ChCustConfigProfilesSection.html).

## Capture and inspection fidelity

- Add case inspection/validation/unpacking, rule validation and recorded-evidence
  matching to the standalone CLI. Define structured results, exit codes and
  separate package and source password roles. CLI case packing is out of scope.
- Qualify offline script tooling, persisted browser-run evidence and CLI
  comparison separately. See the [case format](portable-investigations.md).
- Expand safe previews or semantic viewers only after a format-specific parser,
  sandbox, CSP, resource-limit, and hostile-corpus review.

## Platforms and distribution

- Extend platform qualification beyond the Linux container gate to native Linux
  and macOS host integration, networking and process sandboxes.
- Verify system WebView support and worker process isolation before shipping
  a Linux or macOS desktop.
- Add macOS caller-process attribution only if it can use a supported and
  testable operating-system contract; the available `libproc` socket APIs are
  currently private and subject to change.
- Review additional hosted platform, browser, fuzz and performance coverage
  against the current local gates and [CI policy](../ci/README.md#additional-hosted-coverage).

## Protocol expansion

- HTTP/3 WebSockets.
- Application-owned upstream byte streams for upgraded connections.
- Native downstream HTTP/3, CONNECT-UDP, MASQUE, and WebTransport.
- Reverse-proxy listener products, including certificate provisioning, load
  balancing, and health checks.
- QUIC 0-RTT and connection migration only after replay and identity policy is
  explicit.

## Chromium transport alignment

The built-in profiles target Chromium 154.0.8037.99. Chromium 155 uses the same
wire targets covered here. Use the [local comparison harness](chromium-comparison.md)
to qualify changes; a matching JA4 hash alone does not establish transport or
certificate-verification equivalence.

Current offers and connection policy are documented in
[Chromium negotiation](chromium-negotiation.md), [ALPS](alps.md), and
[certificate verification](chromium-verifier.md). Dependency patches and their
reproduction commands live in the [transport inventory](../third_party/rust-transport/README.md).

### Expand comparison coverage

The harness compares fresh GET requests over H1.1, H2 and H3. Extend it to cover
connection reuse, HEAD/POST, duplicate headers and cookies, edits and reroutes,
accepted ALPS, and resumption. Keep protocol fallback and missing evidence as
hard errors. Compare randomized ECH padding and QUIC GREASE across samples;
a single random value difference is not a compatibility defect.

### HTTP/2 startup ordering

The initial SETTINGS values, header order, priority and HPACK output match the
target in the fresh-request case. A real SETTINGS ACK still precedes the initial
WINDOW_UPDATE and HEADERS. A peer-settings bootstrap API must preserve flow
control, concurrency limits and ALPS settings before request allocation. Prefer
an upstreamable encoder/connection API; do not rewrite encoded HPACK bytes.

Qualify uploads, trailers, connection reuse and extended CONNECT alongside any
startup-order change.

### HTTP/3 dynamic QPACK

The pinned quiche decoder has incomplete dynamic-table paths. Keep advertised
capacity and blocked-stream limits at zero until bounded updates, insertions,
evictions, blocked streams, acknowledgements, cancellation and malformed-input
handling work against an independent peer. Prefer upstream support; assess a
maintained implementation or adapter migration if necessary.

### HTTP/3 datagrams

H3_DATAGRAM and the QUIC datagram transport parameter remain absent. Supporting
them requires an application consumer, routing and ownership rules, capture
semantics and bounded queues. Review that product scope before implementation.
HTTP/3 extended CONNECT and WebTransport likewise need working end-to-end behavior
before their capabilities can be advertised.

## Post-quantum trust

- Evaluate PQ interception issuers and Merkle Tree Certificate support as
  Chromium's PKI requirements develop. Define trust installation, protected key
  storage, migration and rollback before changing the interception root.
  Current hybrid exchange and ML-DSA handshake support are documented in the
  [negotiation policy](chromium-negotiation.md#algorithms-and-clienthello).

## Control protocol stabilization

A human maintainer must explicitly decide to stabilize the control protocol.
[ADR 0003](adr/0003-monorepo-layers-and-control-stability.md) records this policy.

After that decision, pause protocol feature work. Identify the programs that
produce or consume messages, the stored references and how programs are
deployed together. Define the supported versions, serialization rules and
handling of unknown fields. Add cross-version tests and record the v1 policy
in an ADR before promising compatibility.

## Repository boundaries

The monorepo keeps cross-layer changes atomic while APIs are evolving. Split a
crate into another repository only when independent ownership, release cadence,
security review, or distribution warrants the operational cost. A split must
retain acyclic dependency direction, runnable contract tests, explicit release
coordination, and clear license/security ownership. It does not stabilize the
control protocol by itself.
