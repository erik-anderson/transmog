# Transmog desktop

Use the main window to capture traffic, then select a request to inspect, edit
or replay it. Capture viewers open saved traffic in separate windows.
For source code and build instructions, see [desktop development](../apps/desktop/README.md).

## Software updates

Updates use the installer for your configured channel and architecture (x64 or ARM64).

Startup checks run after the window is ready and keep the workspace usable. An
available release for the installed channel exposes an update action in the toolbar without taking
keyboard focus or navigating away from work. The user
can update now, download an update for normal app exit, or pause automatic prompts
for thirty days. Settings → About shows the installed version, update status, last successful
check, release notes and manual Check for updates. About also contains the
transmog.net website link and Credits with complete dependency license texts.
Offline startup stays quiet; a manual check reports a useful failure.

While a **System proxy** run is active, update checks and installer downloads
use its listener. With HTTPS decryption enabled, Traffic shows their requests,
redirects and responses. With decryption disabled, it shows the tunnels. The
updater uses the public interception root for that connection. In **Manual
proxy** mode it follows the computer’s normal network settings. Each check or
download uses the routing in effect when it starts. The updater verifies HTTPS
certificates and installer signatures.

Downloads show progress and can be cancelled. Installation follows signature and
version verification, draft resolution, capture sealing, proxy shutdown, and
Windows host restoration. **Ask to save traffic on close** also applies when
installing an update. Cancel keeps the workbench open and the update ready to
install. Close other workbenches and saved traffic viewer
windows before installing so their drafts can be resolved. For a background
workspace, choose **Open in new window** from its workspace actions, then close
that window. A deferred update installs when the user quits Transmog
and does not reopen it. Crashes and operating-system shutdown do not launch an
installer. A failed safe handoff keeps the app open with recovery feedback.

Automatic update checks are enabled by default. Settings → About saves this
choice immediately, independently of ordinary settings and the thirty-day reminder.
Turning it off prevents startup network checks; manual checks remain available.
The installer offers the same choice and preserves it on updates and silent
installs. `/AUTOUPDATECHECKS=0` opts out explicitly; `=1` enables checking.

## Start and stop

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

Closing a workbench stops its proxy. By default it also clears Traffic.
Closing the last workbench stops background listeners and seals their
recordings. If a background workspace has unsaved marker edits,
Transmog brings it forward for review and keeps the original window open.
Saved captures remain available.

Use Traffic’s **Files → Save capture to workspace…** for a named snapshot. It
starts with the selected requests, then the active filter or incident window
if there is no selection, then all retained traffic. You can change the scope
before saving. New arrivals do not change the reviewed request count.
When the workspace reopens with
empty Traffic, **Resume latest capture** shows the latest saved filename and
timestamp and opens it in one step. The workspace menu’s **Saved captures…**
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

With automatic retention off, enable **Ask to save traffic on close** in the workspace’s row actions to offer
a snapshot of retained live traffic before closing. The setting is off by
default. Closing the last workbench includes any opted-in background workspaces
with live traffic. If you choose **Yes**, Transmog stops the listeners before
writing the snapshots, so requests received while you decide are included.
Cancel leaves the windows and listeners running. Row actions
also include pinning, duplicating the saved setup and finding its folder in Explorer.

Each workbench can start a manual listener on its own port. For a running
manual listener, **Use as system proxy…** in the routing menu moves the
Windows proxy to that listener. The previous workbench's listener stays
available for manually routed clients.
After an interruption, opening Transmog restores its previous Windows proxy
settings, even if the workbench is configured for manual routing.

Workbenches restore their saved size, position and maximized state at startup
and when reopening a closed workspace in a separate window. This includes
displays with Windows scaling. If the restored bounds are entirely outside every
connected display, Transmog moves the window onto the primary display or another
available display before showing it, preserving the saved size and maximized
state. Partially visible windows and valid placements on displays with negative
coordinates keep their saved position.

The HTTPS setup banner offers certificate setup when a fresh start needs it.
**Interception certificate** under **Traffic inspection** in **Settings →
Connection** opens the same controls. Setup creates the desktop's CA. In
**System proxy** mode it also asks Windows to trust the public certificate.
For **Manual proxy**, apps that use Windows trust can use **Trust for my
Windows account…**. For an app with its own trust store, choose **Copy public
certificate path** and configure the app with that PEM. Starting with HTTPS
decryption verifies the CA identity before binding. System proxy also verifies
Windows trust. The target app determines whether it accepts the certificates
Transmog signs. Windows can ask for consent when adding or removing trust.

**Start with HTTPS tunnels** also works before certificate setup. It saves HTTPS
decryption as off and forwards encrypted connections without creating, loading,
or installing a CA. Selected plain HTTP remains inspectable. Certificate setup
later leaves that saved choice unchanged. Turn decryption on and save to inspect
new HTTPS connections without restarting capture. Turning it off lets active
requests finish and makes new requests reconnect without interception; existing
opaque tunnels and upgraded WebSockets continue. **Inspect traffic from** on
Connection selects all processes by default, with optional include or exclude
lists.

Open the routing button beside **Start proxy** and choose **Routing for next
start**. **System proxy** configures the current user’s Windows proxy settings.
With **Manual proxy**, start the listener, then copy its address into the target
app’s HTTP and HTTPS proxy settings. The toolbar shows the running mode.
Changing the saved mode takes effect on the next fresh start.

For an app on another device, first enable **Allow remote computers to connect**
under **Settings → Connection → Advanced proxy setup** and save the settings.
Start a new listener, then configure the device with this computer’s reachable
LAN address and the port shown in Transmog. [Listener settings](network-profiles.md#listener-and-outbound-settings)
covers port selection. Recording to a file is a separate action.

**Stop proxy** restores any Windows proxy settings owned by the run first, then
shows **Finishing requests** while admitted requests, TLS handshakes and upgraded connections
finish. Idle clients do not delay shutdown. **Start proxy** during this state
resumes the same listener without disrupting active work. The shared MCP Start
operation also resumes that listener using its existing routing and certificate.
Closing the app uses its shutdown flow. A journal supports recovery of interrupted
host configuration on the next launch in System proxy mode. Before changing proxy
settings, Transmog also attempts to register a current-user logon recovery task.
It restores the saved settings after an interrupted run even if Transmog is not
reopened. A live proxy run prevents background recovery from changing its settings.
Registration or task cleanup failures are diagnostic warnings and do not block
proxy use. Successful restoration removes the task. Failed restoration retains
the journal for retry.
Desktop and CLI captures share current-user ownership across their journals.
A new System proxy run first recovers an interrupted owner. Recovery and normal stop preserve
subsequent proxy, VPN, enable and bypass changes instead of replaying obsolete
settings over them.
An idle desktop can close or capture with manual routing while a separate CLI
run owns the Windows proxy; that live run is not reported as abandoned recovery.
Use **Recover host settings** in Settings → Connection for an interrupted
desktop or CLI run. Certificate paths and exact removal are under
**Interception certificate**.

Once active work finishes, physical connections have a bounded grace period to
close. An idle HTTP/2 client that does not acknowledge shutdown cannot leave the
proxy stuck in **Stopping** or prevent a new run.
**Start proxy** expedites that idle-connection cleanup before binding a new run;
it does not wait for the grace period to expire.

[Network profiles and connection settings](network-profiles.md) covers HTTPS
decryption, built-in and custom profiles, trust sources, listener access and
when changes take effect.

### AppContainer loopback access

Settings → Connection → **Manage loopback exemptions…** lists Windows
AppContainers with their display name, description, package, AppContainer name,
SID and users. Filter or sort the inventory, then use checkboxes, Ctrl-click,
Shift-click or keyboard range selection. **Add selected exemptions (N)** allows
selected apps that are not already exempt to connect to a proxy on this computer;
**Remove selected exemptions (N)** removes exemptions only from selected apps
that currently have one, regardless of which tool added it. Counts describe the
apps that would change; actions with nothing to change are disabled. For up to
three removal targets, the app names appear beside the actions. Selection stays
after applying changes so the same set can be changed again. Transmog does not
persist exemption ownership or change history.

Use **Exempt only** to find currently exempt apps. **Select all** selects the
whole inventory without a filter; **Select filtered** selects all matches when
search or Exempt only is active, including rows outside the scroll viewport.
Windows requests administrator approval. Canceling approval changes
nothing; failed or completed operations refresh the authoritative Windows state.
Saved exemptions with unavailable installed metadata remain visible for removal.
Selection is independent of exemption status; disclose selected rows hidden by a
filter and keep bulk actions outside the table scroller. Closing the modal during
an operation keeps monitoring its result; completion cannot reopen it or move focus.

Exemptions persist in Windows until explicitly removed. Transmog preserves
unselected exemptions and their attributes rather than replacing them with the
current selection. This follows the
[NetworkIsolation configuration contract](https://learn.microsoft.com/en-us/windows/win32/api/netfw/nf-netfw-networkisolationsetappcontainerconfig).
The verification script `scripts/test-loopback.ps1` exercises change planning
with fixture SIDs and only reads the real system inventory.

## Live traffic and saved viewers

The top bar's [Format converter](format-converter.md) opens an anchored scratch
utility for encodings and hashes. It can detach into independent native windows;
selected text and header-value context actions supply input without changing
the inspected traffic. Converter drafts are temporary and independent of proxy
state and capture-viewer lifetime.

Traffic follows new exchanges until the user selects an entry or scrolls back.
Capture continues while the view is pinned. Filtering and sorting operate on all
retained metadata before viewport windowing. Column visibility, inspector arrangement
and pane sizes are saved preferences.

Select a request to inspect its request and response together, or switch between
them in a narrow pane. The context menu and selection actions provide command
copying, timing reports, replay and reversible removal. See
[traffic inspection](traffic-inspection.md) for search, selection, header sizes
and request-copy behavior, and [request timings](request-timings.md) for how to
interpret latency and shared transport measurements.

WebSocket and SSE entries open a live **Messages / Events** inspector. Open streams
remain Active while quiet, separately from HTTP handshake completion. See
[stream inspection](stream-inspection.md) for message navigation, retention,
Stop/Start behavior and capture support.

**Files → Import traffic…** loads TMCap, SAZ, HAR or Chromium NetLog files into the current window. Dropping files onto
the traffic list always imports them there. The list's drop target highlights
accepted files, names the formats, and opens a picker with a click or keyboard.
The initial Traffic helper never returns after clearing or filtering.
Each entry retains its source trace, with **Details → Capture source** leading to the
original machine's network context and
capture metadata. Imported bodies are read on demand from pinned source files;
they are independent of live buffer eviction.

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
**Ctrl+W** closes the current viewer through the normal close flow, including
the unsaved-marker prompt; it does not close the main proxy window.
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

In Traffic, choose **Break on this filter** to copy the current filter into a
breakpoint rule. You can also start from a request or its identified local app.
For example, choose **Break on traffic from this app** on a checkout request.
Choose **Response**, add **Status is 503**, and save the rule. Other apps can
request the same URL without pausing. You can refine the conditions later
through **Edit breakpoint rule** on any match.
In the rule editor, search for **app** and choose **Local app** to match the
same executable across launches. To limit the rule to a single
launch, add **Running process instance** and select the app by name and PID.
An unidentified or remote caller cannot match a local app condition.
In **Breakpoints**, choose **New breakpoint rule** to start with a different
scope. Select a request, a response, or both, then choose the next match or
every match. Choose headers for a quick stop or the complete message to edit
headers and body together. Other traffic keeps flowing.
A **GraphQL operation** condition matches `operationName` in the request. Use
**Headers and body** with **Request**, or choose **Request and its response**
with **Next match** to pause the matching request and then its response.

Open **Breakpoint rules** to edit an existing rule, preview it against retained
traffic, or change the time allowed for new pauses. The default is two minutes.
The preview counts matches and shows how many exchanges lack the information
needed to decide. If a copied Traffic filter includes a condition that is only
available after capture, the editor identifies it for removal or replacement.
Saving applies to future requests. An exchange already in progress keeps its
original rule, deadline, and message draft. After a one-time rule has matched,
choose **Pause on next match** to arm it again.

Select a paused exchange by method, address and caller. The editor includes
non-default ports in the address. **Show full URL** reveals a shortened address
for inspection or copying. In a narrow window,
**Back to paused traffic** returns to the queue. Edit readable headers as text,
and use Hex for a value containing opaque bytes. The proxy sets request `Host`
from the read-only destination. Complete-message pauses also
offer body editing. **Send edited request** or **Send edited response** forwards
the draft. From a message field, **Ctrl+Enter** runs the labeled send action,
including in the expanded body editor or while composing a local reply.
**Continue original** forwards the original message. A request-side
pause also lets you pause on its response or choose **Respond locally**. Enter
a reply or load a saved response, review it, and choose **Send local response**.
The client gets that reply without contacting the upstream server.

**Stop pausing new traffic** leaves current pauses available to finish. When
continuing several exchanges, the action shows how many unedited messages it
will send. Discarding edited drafts takes a separate action. Its confirmation
keeps count of the selected exchanges still waiting while the dialog is open.
A decision that
times out closes the exchange. The editor shows that outcome on the selected
message. Body-dependent rules skip streaming, oversized or unreadable bodies
and record why the message passed.

## MCP agents

Enable agent access and create scoped keys in **Settings → Integrations**.
The top MCP indicator shows connection activity; an **Unredacted** countdown
badge opens temporary-access revocation. Humans review agent rules in
**Automation → Rules**. See [MCP setup and permissions](mcp.md).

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
