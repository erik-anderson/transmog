# Transmog desktop

Use the main window (the workbench) to capture live traffic. Open a saved file
in a **Capture viewer** to inspect it separately. To build the app from source,
see [desktop development](../apps/desktop/README.md).

## Start and stop

1. Open the routing menu beside **Start proxy**. Choose **System proxy** for
   apps that use your Windows proxy settings, or **Manual proxy** for an app
   you configure yourself. The choice takes effect on the next fresh start.
2. To read HTTPS requests and responses, set up the interception certificate.
   In **System proxy** mode, choose **Set up HTTPS interception** and approve
   the Windows trust prompt. In **Manual proxy** mode, choose **Create
   interception certificate**. Use **Trust for my Windows account…** for apps
   that use Windows trust, or **Copy public certificate path** to give an app
   the public certificate for its own trust store. These controls are also in
   **Settings → Connection → Traffic inspection → Interception certificate**.
3. Choose **Start proxy**. In Manual proxy mode, copy the displayed address
   into the app’s HTTP and HTTPS proxy settings. Use the app, then select a
   request in **Traffic** to inspect it.
4. Choose **Stop proxy**. Transmog restores the Windows proxy settings it
   changed, then shows **Finishing requests** while active requests, handshakes
   and upgraded connections finish. Choose **Start proxy** during this phase
   to resume the same listener. In manual mode, remove the proxy address from
   the app when you finish.

Choose **Start with HTTPS tunnels** to capture HTTPS connection details
without installing a certificate. Plain HTTP is still inspectable. This saves
HTTPS decryption as off. To read future HTTPS connections, set up the
certificate, turn on decryption in **Settings → Connection**, and save.
Turning decryption off lets active requests finish. Existing tunnels and
upgraded WebSockets continue in their original mode. Use **Inspect traffic
from** to limit inspection to specific apps.

For an app on another device, enable **Allow remote computers to connect** in
**Settings → Connection → Advanced proxy setup**, save, and start a new
listener. Configure the device with the computer’s reachable LAN address and
the port shown in Transmog. See [network profiles and listener settings](network-profiles.md#listener-and-outbound-settings).

### Recover Windows proxy settings

On startup, Transmog checks for changes left by an interrupted desktop run,
including when the current workspace uses manual routing. A new System proxy
run also checks for an interrupted CLI recording. To request recovery yourself,
choose **Settings → Connection → Recover host settings**. Recovery preserves
later proxy and VPN changes and leaves an active owner’s settings in place.

Before changing Windows proxy settings, Transmog tries to register a task
that restores them the next time you sign in after an interruption. If
registration fails, capture can still proceed. After a successful recovery,
Transmog removes the task. If restoration fails, it keeps the recovery record
for another attempt.

### AppContainer loopback access

Some sandboxed Windows apps need a loopback exemption to reach a proxy on
the same computer. Open **Settings → Connection → Manage loopback exemptions…**
and search for the app by name. Select it and choose **Add selected exemptions
(N)**, then approve the Windows prompt. The count shows how many apps will
change.

Use **Exempt only** to see existing exemptions. **Remove selected exemptions
(N)** removes the selected apps’ exemptions, including ones added by other
tools. **Select filtered** selects every match, including rows outside the
visible list. Check the selected count before applying. Exemptions stay in
Windows until you remove them.

## Save and switch workspaces

**Save as workspace…** in Traffic’s Files menu or the top-left Transmog menu
names the current workbench and keeps the running listener and editor drafts.
The default saves the setup alone. To include traffic, pick a scope under
**Traffic to keep**. The save button shows how many reviewed requests it will keep.

After naming a workspace, use its name at the top left or **Ctrl+Alt+W** to
search **Open**, **Pinned**, and **Recent** workspaces. Choosing a saved or
background workspace switches the workbench in place. A capture in the
previous workspace keeps its rules, listener and traffic. Choose **Open in new
window** from the row actions for side-by-side work. An already visible
workspace opens in its existing window. Closed, unpinned workspaces appear in
most-recently-used order. If names match, their folder names distinguish them.
Use a closed workspace's actions to rename it or archive it. **Archived
workspaces → Restore** brings it back with its setup and captures. If an MCP
client started a recording while it was archived, restoring it keeps the recording running.

Reopened windows restore their saved size, position and maximized state. If a
window would be entirely offscreen, Transmog moves it to an available display.

### Keep traffic when you close a workspace

Closing a workbench stops its proxy. By default it also clears Traffic.
Closing the last workbench stops background listeners and seals their
recordings. If a background workspace has unsaved marker edits,
Transmog brings it forward for review and keeps the original window open.
Saved captures remain available.

Use Traffic’s **Files → Save capture to workspace…** for a named snapshot. It
starts with the selected requests, then the active filter or incident window
if there is no selection, then all retained traffic. You can change the scope
before saving. New arrivals do not change the reviewed request count.
When the workspace reopens with empty Traffic, choose **Resume latest capture**
to open the file shown with its save time. The workspace menu’s **Saved captures…**
opens the full library, newest first, with the save time and file size.
**Share as case…** opens a case review for the workspace or a specific saved
capture. Choose the evidence and rules before exporting the portable file.

For an ongoing investigation, turn on **Keep traffic between launches** in the
current workspace’s row actions. Transmog saves an unencrypted local copy of
the live and imported traffic you can still inspect, including readable bytes
from incomplete bodies. Traffic changes and applied marker edits trigger a
checkpoint after about 15 seconds. Transmog saves again on close. After an
interruption it can restore the last completed copy. Reopening displays the
retained requests with the proxy stopped. **Clear all** updates the automatic
copy. Turning retention off deletes it and leaves separately saved captures
available in the library.

With automatic retention off, enable **Ask to save traffic on close** in the
workspace’s row actions for a reminder to save the current run’s proxy traffic
and Composer sends. The setting is off by default. Closing the last workbench
includes any opted-in background workspaces with current traffic. If you choose
**Yes**, Transmog stops the listeners before
writing the snapshots, so requests received while you decide are included.
Cancel leaves the windows and listeners running. Row actions
also include pinning, duplicating the saved setup and finding its folder in Explorer.

### Use more than one listener

Each workbench can start a manual listener on its own port. For a running
manual listener, **Use as system proxy…** in the routing menu moves the
Windows proxy to that listener. The previous workbench's listener stays
available for manually routed clients.

## Live traffic and saved viewers

Traffic follows incoming requests until you select one or scroll back. Capture
continues while you inspect an earlier request. Filters and sorting apply to
the whole retained list, including rows outside the visible area. Transmog
remembers your columns, inspector layout and pane sizes.

Select a request to inspect its request and response together, or switch between
them in a narrow pane. The context menu and selection actions provide command
copying, timing reports, replay and reversible removal. See
[traffic inspection](traffic-inspection.md) for search, selection, header sizes
and request-copy behavior, and [request timings](request-timings.md) for how to
interpret latency and shared transport measurements.

To decode a header value or calculate a hash, use **Format converter** in the
top bar. You can open it in its own window. [Format converter](format-converter.md)

WebSocket and SSE entries open a live **Messages / Events** inspector. Open streams
remain Active while quiet, separately from HTTP handshake completion. See
[stream inspection](stream-inspection.md) for message navigation, retention,
Stop/Start behavior and capture support.

**Files → Import traffic…** loads TMCap, SAZ, HAR or Chromium NetLog into the
current window. You can also drop a file onto the traffic list. Choose
**Details → Capture source** on an imported request to see its original capture
details and any recorded network settings. The live body buffer’s limit does
not evict imported bodies.

**Files → Capture details** opens browser diagnostics without selecting a request.
The import receipt opens the same view for the file just loaded. When a NetLog
contains only browser diagnostics, an empty capture viewer opens those details
automatically. See [HAR and Chromium NetLog](json-archives.md).

**Files → Import into separate viewer…** opens saved captures in an independent
**Capture viewer** with Traffic and Composer. **Open main window** brings
forward the viewer's workbench or reopens it if its window was closed.
Proxy, certificate, recording, breakpoint and automation
commands are available in workbench windows. Launching with a capture path opens
a viewer when no workbench window exists. With a workbench open, the app offers
to import into the last focused workspace or open a separate viewer. Closing a
viewer leaves the workbench proxies running.

The debugger’s **Open Scripts** and **Edit script** actions open the Scripts
editor in the owning workbench. A capture viewer uses the workbench it came from.

**Ctrl+N** opens an empty Capture viewer from either window. The same action is
beside the **View** heading in Traffic's View flyout: **Open new viewer window**.
Shift-clicking or middle-clicking the Windows taskbar icon also opens an empty
Capture viewer. Launching Transmog again without a file opens a viewer in the
existing process.
**Ctrl+W** closes the current viewer and prompts for unsaved marker edits.
Capture continues in the workbench.
**Ctrl+O** opens the import picker for the current window and brings Traffic
forward. **Ctrl+,** opens Settings in the main window.

In Traffic, **Ctrl+F** focuses and selects the filter/search text without changing
the current mode. **Ctrl+Shift+F** selects Search contents and focuses that field.
**Ctrl+Shift+Enter** expands the selected inspector or restores the Traffic list.
**Ctrl+S** opens Save copy, or the progress dialog for a save already in flight.
In Composer, **Ctrl+Enter** sends the current request after validation and the
applicable acknowledgements.
Dialogs and editor-specific shortcuts retain priority. Unassigned modifier combinations and
held-key repeats do not start additional window or file operations.

**Files → Save copy…** exports retained traffic with format-specific encryption,
redaction and context choices. [Trace saving](trace-saving.md) covers formats,
source metadata, import/recovery and conversion. **Save case…** shares selected
rules and evidence through [portable cases](portable-investigations.md#desktop-transfer-and-package-apis).

**Capture tools → Record to file** chooses a destination before starting its
proxy and writes directly to that file without retaining entries in Traffic.
Switching from live capture waits for active requests and offers cancellation
while waiting. Choose **Headers only** or **Headers and bodies**. Stopping seals
the file and restores any Windows proxy settings the recording changed. **Show in File Explorer** then
opens its folder with the saved recording selected. The [CLI
recorder](cli-support-capture.md) also runs without the desktop; it is included
in the installer and published separately.

## Editing and replay

**Edit and replay** opens Composer from live or imported traffic. Replay uses the
verifying HTTP adapters even when the proxy is stopped. See
[editing and replay](traffic-inspection.md#edit-and-replay) for draft preservation,
acknowledgements, body streaming and history.

Automation separates auto-responses, header overrides and scripts. Captured
responses are the primary path to reusable auto-responses. Property edits remain
drafts until saved; active rule/script revisions and pause state are distinct.
See [automation](automation.md) for matching, ordering and sandbox behavior.

### Pause and edit live traffic

To pause the next **503** response for one app while other traffic keeps flowing,
start with a request from that app in Traffic.

1. Right-click the request and choose **Break on traffic from this app…**.
   Transmog must have identified the local caller. Use **Add helper app** if a
   second executable also sends requests for the app.
2. Set **Pause on** to **Response**, choose **Next match**, and add a **Status**
   condition equal to **503**. Choose **Headers** for a quick stop or
   **Headers and body** to edit both together.
3. Save the rule, then reproduce the problem. Open the paused response
   in **Breakpoints**. Other apps can request the same URL without pausing.

For a different starting point, choose **Break on this filter…** in Traffic
or **Rules → New rule** in Breakpoints. A rule can pause the next match
or every match. **Local app** matches the executable across launches. Choose
**Running process instance** to match one launch by name and process ID.
For a site and its subdomains, add a **Host** condition and choose the domain
comparison. **Contains** also matches text inside unrelated hostnames.

A **GraphQL operation** condition matches `operationName` in the request. Use
**Headers and body** with **Request**, or choose **Request and its response**
with **Next match** to pause the matching request and then its response.

The **Paused traffic** tab shows how many exchanges are waiting. Switch to
**Rules** to see each rule's scope, request or response direction, frequency
and editable content. Select its name to edit it. Each rule has its own enable
switch. **Pause new matches** controls pausing across enabled rules.
The workspace remembers this setting when you reopen it. Starting the proxy
still takes a separate action.
**Pause settings** sets the time allowed for future pauses. The default is two minutes.
The preview counts matches and shows how many exchanges lack the information
needed to decide. Selecting the matching rule beside a paused exchange also opens
the editor. If a copied Traffic filter includes a condition that is only
available after capture, the editor identifies it for removal or replacement.
Saving applies to future requests. An exchange already in progress keeps its
original rule, deadline, and message draft. After a one-time rule has matched,
choose **Pause on next match** beside its name in Rules or on the exchange,
including the response you followed from that request.

If the previous pause has finished, rearming shows the paused traffic queue
while you wait. The next match for that rule opens in the editor. If you're
working on a live pause, **Open next match** takes you to the new match.
You can return to an earlier draft while its exchange is still paused.

Select a paused exchange by method and path. The host and caller appear beneath
them. The editor includes non-default ports in the address. **Show full URL** reveals a shortened address
for inspection or copying. In a narrow window,
**Back to paused traffic** returns to the queue. Edit readable headers as text,
and use Hex for a value containing opaque bytes. The proxy sets request `Host`
from the read-only destination. Complete-message pauses also
offer body editing. **Send edited request** or **Send edited response** forwards
the draft. From a message field, **Ctrl+Enter** runs the labeled send action,
including in the expanded body editor or while composing a local reply.
**Continue original** forwards the original message. **Abort exchange** ends
the exchange without forwarding the paused message. A request-side
pause also lets you pause on its response or choose **Respond locally**. Enter
a reply or load a saved response, review it, and choose **Send local response**.
The client gets that reply without contacting the upstream server. The request
marked **At breakpoint** includes any changes made before the breakpoint paused.

Choose **Pause on this request’s response** to follow the exchange in place.
The choice applies to sending either the original or your edited request.
When the response pauses, Breakpoints opens it and
keeps the request available for reference. If you scroll through the request
while waiting, choose **Open paused response** when you're ready. For example,
a **304 Not Modified** response tells the client to use its cached copy. Compare the request's
`If-None-Match` to the response's `ETag`, then continue the response. To send a
new body, edit **Status** to a value such as 200, then choose **Add body**.
**Change status to add a body** takes you to **Status** when it is shown.
This also works for 204 and 205 responses. The proxy
sends the new body without the original response's encoding and cache validators.
To test a client with a body and a status such as 304, choose **Add test body**
and **Send test response**. This is available for local HTTP/2 clients and for
a local HTTP/1 request that opens a fresh connection and asks to close it.
If the pause queue fills before the response arrives, the proxy lets the response
through. Breakpoints shows that outcome in the editor.

When an editable body is available, **Edit body** takes you directly to it.
Following a response includes its body when it can be buffered and decoded.
If the origin fails during the body transfer, Breakpoints reports that the
exchange ended.
For a headers-only rule, open the rule beside the body explanation and choose
**Headers and body** to edit supported bodies on future matches. When buffering
or decoding limited a followed response, its body note explains the reason.
The editor displays decoded bytes
for supported content encodings. Sending an edited body restores its encoding,
updates framing, and removes stale representation validators and digests.
Open **Review draft changes** in the panel or expanded editor to see the values
you changed and the adjustments the proxy will make. In the structured view
of an editable JSON body, select a value and choose **Edit value**.
**Apply to draft** returns to the message for review. In the value editor,
Ctrl+Enter applies the field and Escape cancels the edit. The rest of the
JSON source retains its original spelling and formatting.
Response-header rules and body-rule matching run before a body pause. Matching
body rules can still change the response after you continue. For a standard
bodyless response, clear the body before continuing.

The editor uses Traffic's request and response panes. When both fit you can
read the request alongside the response you are authoring. In a compact
window use the **Request** and **Response** switch. Switching sides preserves
the draft and its deadline. On a followed response, use **Request stage** to
compare **Prepared for server** with **Submitted draft**. The prepared stage
shows the outbound request at the proxy boundary, including the destination
`Host` when the route is known to use HTTP/1. Protocol negotiation and request
framing can add further transport headers. The submitted stage shows the draft
you chose to continue from Breakpoints. The inspector identifies unavailable
content. When credential redaction is enabled,
the read-only inspector masks those header values. The live editor keeps the
bytes needed to forward the request or response.

Turning off **Pause new matches** leaves current pauses available to finish. When
continuing several exchanges, the action shows how many unedited messages it
will send. Discarding edited drafts takes a separate action. Its confirmation
keeps count of the selected exchanges still waiting while the dialog is open.
If the pause times out, the proxy closes the exchange. The editor shows that
outcome on the selected message. Body-dependent rules skip streaming, oversized or unreadable bodies
and record why the message passed.

## MCP agents

Enable agent access and create a key in **Settings → Integrations**. The MCP
indicator shows recent agent activity. If you granted temporary access
to sensitive data, select the **Unredacted** countdown to revoke it early.
Review the agent’s shared rules in **Automation → Rules**. [MCP setup and permissions](mcp.md)

## Software updates

Transmog checks for updates after the window opens. When a release is available
for your channel and architecture, use the toolbar to install it now, download
it for the next time you quit, or pause prompts for 30 days. You can cancel a
download. **Settings → About** shows the installed version, last successful
check and release notes. Use **Check for updates** for a manual check, including
to see an error if you are offline.

During a System proxy run, checks and downloads go through that listener.
Traffic shows the update requests when HTTPS decryption is on and their tunnels
when it is off. In Manual proxy mode, the updater uses the computer’s usual
network settings. Each operation uses the routing in effect when it starts.
The updater verifies HTTPS certificates and the installer’s signature and version.

Before installing, close other workbenches and capture viewers and resolve
their drafts. For a background workspace, choose **Open in new window**, then
close it. Transmog finishes recordings, stops the proxy and restores Windows
settings before handing off to the installer. **Ask to save traffic on close**
applies here too. Cancel keeps the workspace open and the update ready.
A deferred update runs on normal quit and leaves Transmog closed. A failed
handoff leaves the app open so you can retry.

Automatic checks are on by default. You can turn them off in **Settings →
About** and still check manually. The installer preserves this preference
during updates and silent installs. Pass `/AUTOUPDATECHECKS=0` to turn checks
off explicitly or `/AUTOUPDATECHECKS=1` to turn them on.

## Data and presentation boundaries

The shell uses a fixed viewport with scrolling inside each workspace. The system
theme follows Windows light/dark preferences; explicit themes also update Monaco.
Editors and secondary workspaces load on demand. Product state and diagnostics
are separate from captured traffic; failures saving either cannot block proxy
restoration. See [product state and support](product-state-and-support.md) for
retention preferences, diagnostics and support bundles.

Captured text stays inert in the workbench. Images use an isolated resource
origin. **Preview page…** opens captured resources in a separate browser profile
with an explicit script choice. The opening window owns the preview and its
reports. Closing that window cancels preparation and closes its previews.
See [safe previews](safe-previews.md), [page preview](captured-page-preview.md)
and [case previews](portable-investigations.md#desktop-previews-and-saved-comparisons).

Current support boundaries are in [limitations](limitations.md), future work in
[the roadmap](roadmap.md), and interaction conventions in
[UX design principles](ux-principles.md).
