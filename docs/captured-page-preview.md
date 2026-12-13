# Preview a captured page

On Windows, select an HTML response in Traffic and choose **Preview page…**.
Read the warning and choose whether to **Enable scripts for this preview**.
Scripts start disabled each time. **Open preview** opens a separate WebView2
window; the Transmog proxy can remain stopped. Cancel or Escape stops preparation.

An opened case offers **Preview…** for its selected capture. It uses
frozen package response bytes and original-source scope by default, with an
explicit choice to mix opened case evidence. It does not import or activate rules.
See [case previews and saved comparisons](portable-investigations.md#desktop-previews-and-saved-comparisons).

In the main window, **Responses** defaults to **Captured**. Choose **Captured with
saved responses** and expand **Select saved rules in priority order** to include
saved rules. Enabled rules are selected initially; disabled rules may also
participate. This choice is **For this preview only**: it does not enable live
rules, and the live On/Paused switch does not gate preview participation. Resolve
an editor draft by saving it or explicitly exclude its unsaved changes. The
ordinary rule editor's **Preview captured page…** shortcut offers complete HTML responses from
the edited resource's original source, retaining the inspected resource in Traffic.
Recorded referrer and time proximity are advisory. Choose the page explicitly;
Transmog does not claim to reconstruct a navigation. A matching retained preview
scene can be reused. Authored responses without a captured source use the last
retained scene or selected complete HTML response. See [response
sets](automation.md#response-sets) for whole-collection drafts, named milestones,
independent live snapshots and durable demos.

Response sets remember an explicitly chosen page. Their current workspace shows
**Captured page:** with URL, request number, source and recorded time, plus **Change…**.
The first preview offers an unselected chooser; **Use page** remembers the exact
captured response independently of current edits and named versions. Selecting
a page does not imply its requests match any saved response. New captures never
replace that choice. The URL survives restart as metadata; **Capture unavailable**
keeps it visible when the original capture is gone, requiring explicit replacement.
No captured content is persisted or retained by this association. Response-set
editor previews use this same page. The warning displays the chosen page; use
the set's explicit chooser to change it. Its chooser, warning and successful
launch keep the originating Response sets workspace or editor visible. Closing
restores visible origin focus and preserves drafts, selection and scroll.

Preview shortcuts check for a captured HTML page before opening the warning.
When none is available, the originating editor or Response sets stays visible
with capture/import guidance and an explicit **Go to Traffic** action. Named sets
use their page chooser; ordinary rules use the prerequisite dialog. Close or
Escape returns focus to Preview. Select a complete HTML response in Traffic and
retry to recover from expired source traffic; the chosen saved collection stays
fixed. A matching frozen preview scene can still be reused after
its source traffic expires. Previewing never starts capture or imports traffic
automatically.

The first participating rule matching the actual browser method, normalized URL
and explicit request-header conditions supplies its saved response. It can supply
a URL absent from the capture. The matcher is shared with live rules and editor
tests; captured Vary does not add a rule predicate. Header-dependent rules cannot
match when native request-header inspection is unavailable. Native headers over
the matcher's 64-field/32 KiB budget make rule evaluation unavailable, which is
reported beside captured fallback. Browser-managed headers may differ from the
original capture; no captured header values are substituted into rule matching.

Navigation starts with GET even for a selected POST response. A POST-only rule
does not match that GET; the selected POST response remains the captured fallback.
Edit the authored method explicitly when a GET override is intended.

Opening freezes rule order, participation, revisions and exact response bytes,
including the contents of linked files. If a selected asset changes during
preparation or cannot be read, the error identifies the rule. Rule edits, deletion,
reordering and external-file changes cannot alter an existing preview or F5.
**Open baseline…** and **Open updated preview…** in Actions or diagnostics reuse
the same frozen captured scene, while the updated preview snapshots current saved
rules. Source scope stays fixed for related previews; scripts remain an independent
choice. Titles and reports distinguish baseline/modified state and script choice.

The response editor's **File use → Read file on each request** also works for
small CSS and JavaScript files. Saving an external edit affects a newly opened
updated preview; it cannot change a running preview. **Copy into response** uses
the saved bytes until you save a replacement. Live serving has its own
[file choices and limits](automation.md#saved-responses).

Traffic marks identifiable top-level navigations with a subtle **Page** badge
beside the path. This uses the original request's `Sec-Fetch-Dest: document`
and, when present, `Sec-Fetch-Mode: navigate` as defined by
[Fetch Metadata](https://www.w3.org/TR/fetch-metadata/#sec-fetch-dest-header).
Iframe requests and entries without clear fetch metadata remain unmarked;
HTML content alone does not identify a top-level navigation.

Use **Filter → Fetch destination** to narrow traffic by its original
`Sec-Fetch-Dest` header. The checkbox dropdown accepts multiple destinations;
matching any selected value includes an entry. The selection combines with other
filters and content-search results across all retained entries before virtual windowing.
Clear the destination chip or all filters to restore the list. **Fetch / XHR
(empty)** matches the recorded `empty` value; missing headers remain unknown.

The page keeps its original URL so relative CSS, images and other resources can
resolve naturally. Resources come from the selected entry's original trace,
including when several traces have been imported into one workspace. For each
method and URL, preview prefers matching request-body bytes and fetch destination,
the recorded User-Agent and top-level process, Origin/Referer and other Sec-
headers, then Vary and capture timing. Process identity is scoped to its capture
so a reused PID from another file is not treated as the same process. Responses
at or after the top-level navigation are preferred over earlier responses when
other hints tie. When a URL is requested again, selection advances to a later
captured response if one is available. Otherwise it reuses the closest eligible
response. Reloading the selected document resets this per-load sequence.

**All loaded traffic in this window** can mix traces or users while keeping the
selected HTML fixed. Hints are relaxed when no perfect match exists: an available
response for the same method and URL is still served even with different or
unavailable bodies, Vary, UA or other headers. Only complete responses in
the chosen scope are available. Unknown URLs produce network failures. Missing capture bytes
are not evidence of an original server 404: `fetch()` rejects and resource loads
raise errors. The private deny endpoint closes the connection without an HTTP
response and never contacts an origin. Genuine captured or authored HTTP error
responses, including 404, keep their status. Accept-Encoding is ignored
after response decoding. The preview keeps the selected request's recorded
User-Agent, when available, to help scripts behave like the original browser.
Rendering a selected POST response provides its body for initial GET navigation.
Cache-dependent 304 responses are skipped in favor of an available captured
representation for that URL; the preview's fresh browser profile has no original
cache to satisfy them.

This recreates captured evidence rather than a complete browser session.
Preview and live serving both check linked files for changes. Windows excludes
in-place writers during acquisition. A second read verifies the content hash. Finish saving and retry when preparation detects
a change. Preview hashes identify decoded frozen resources; live rule selection
hashes identify the encoded local entity. Compare captured response boundaries
to inspect the bytes retained from a historical live request after a file changes.
Missing, incomplete or undecodable resources remain unavailable. Original response
policies such as CSP still apply. Auto-response CSP, CORS, content type and cache
headers remain effective alongside mandatory preview isolation. Content coding
and framing are repaired after decoding; HEAD and no-body statuses deliver no
body. An unsupported no-body document response fails navigation instead of
becoming a successful page. Browser state from the recording device is
unavailable. Service workers, WebSockets, WebTransport, peer connections,
downloads, popups, device permissions and authentication prompts are disabled.
The native context menu and DevTools are available. F5 reloads the frozen page;
a failed top-level navigation closes the preview.
The preview is Windows-only; other platforms require their own
resource-interception boundary.

Response set previews use an exact saved current collection identity and revision,
including its ordered included rules. Applying live changes, saving current
content, restoring a named version or pausing automation cannot alter an opened
run. The report retains its exact saved selection and frozen byte identities.
**Open updated preview…** takes a new snapshot of that set's saved current
collection. A new preview of a linked-file configuration reads the current file;
it does not claim to reconstruct earlier served bytes.

## Saved demos

From the current set choose **Try changes… → Save demo…**. Enter **Demo name**,
explicitly choose **Captured page**, and prepare the review. Available page and
resource bytes and the set's saved response changes are frozen at preparation,
including linked-file contents. The review explains uncaptured, incomplete,
evicted, oversized and cache-dependent resources; unavailable resources stay
unavailable in playback. Saving commits that reviewed snapshot rather than
rereading a later file or capture. Canceling preparation does not create a demo.

**Saved demos…** lists the set's durable snapshots, independent of Traffic
retention, clearing and restart. Opening a demo uses the same isolated native
preview, warning and script consent; scripts start disabled for each opening.
Current collection edits, live changes and named-version deletion do not mutate
a demo. Replace and delete are explicit actions with stale-update protection.
Deleting a response set removes its saved demos, while an already-open preview
retains that run's bytes. A demo is captured evidence with modifications, not a
complete authenticated browser session or portable trace export.

Preview participation covers saved response assets. Standalone header changes,
response text replacements and script modules do not execute here. Edit the selected
response asset's headers or body to test those changes against a captured page.
For the connected script-editing flow and live activation, see [choose an editing
workflow](automation.md#choose-an-editing-workflow).

## Preview diagnostics

**Last preview diagnostics** stays in the trusted workbench and belongs to the
window that opened the preview. It shows which captured variant was chosen,
links to retained source traffic and current saved rules, served/missing/failed
counts, script choice and WebView2 version. Frozen rule revisions, asset references
and SHA-256 hashes identify historical bytes even after their sources change.
Rule links open the current saved rule; the report retains the historical revision.
The Response sets overview and named response editor offer it only when the last
known run belongs to that set. Changing the associated page does not change an
existing report's frozen page. Opening diagnostics keeps the current workspace;
explicit source links navigate to Traffic and rule links open Automation. An
expired source leaves the report available with an explanation. Response comparisons
open in the shared comparison view and retain their source/report context.
Reports identify relaxed capture hints and rule condition results without exposing
header values or request bodies. Refresh
after navigating the preview. Reports remain readable after the preview closes.
Opening another run clears the preceding run's rows while its diagnostics load;
failed loading does not offer actions against evidence from the preceding run.
Up to eight reports remain, with up to 256 resource decisions and the last 256
requests each. Truncation counts include omitted observations. At most three
recent runs retain scene bytes for related previews; older reports explain expired
bytes and direct you to select HTML again. Closing the opening window releases its
reports and closes its previews. Counters include requests that no longer fit in
the displayed list. Headers and request bodies are excluded.

[Preparation](../crates/app/src/captured_page_build.rs) reads all eligible captured
variants in the chosen scope. There is no fixed resource count, response size or
combined size limit. Matching uses the full request body hash when the bytes are
available. The automation limit of 1,000 selected saved responses still applies.

Each open scene keeps its decoded responses in memory for matching and reloads.
Large captures can take time to prepare and can exhaust available memory. Use
the original trace scope to exclude unrelated traffic. Saved demos preserve all
available variants, including those beyond the displayed diagnostic rows.

## Isolation and implementation

Captured HTML is never rendered in the trusted workbench. Each preview starts
with a fresh temporary browser profile and WebView2 InPrivate mode. The native
adapter checks InPrivate before showing content; failure blocks the preview. It cannot invoke application commands,
use host objects or exchange app messages. An audited COM adapter installs
all-context, all-source WebView2 request interception before navigating away
from a hidden `about:blank` window. Unsupported runtimes fail before showing
content. Transmog decodes and checks captured responses in memory off the UI thread.

A private deny-only loopback endpoint also blocks browser transport fallback;
it never contacts origins, changes system proxy settings or installs roots.
Render-only CSP blocks workers and privileged content, and every frame receives
transport API restrictions. Normal app protocols reject preview window labels.
Each preview holds immutable response bytes in memory. WebView2 reads those same bytes through a separate read-only stream for each request, including reloads.
Profile deletion retries in the background while WebView2 releases file locks.

Each new baseline or updated preview has separate cache, cookies and web storage.
F5 reloads the same frozen response snapshot within that window's existing browser
session. Open an updated preview after saving edits to use a new snapshot and fresh
browser state. Captured and authored cache headers remain effective; Transmog does
not rewrite them into a blanket cache bypass.

WebView2 creates a backing profile on disk. An abrupt exit can leave browser
data behind. InPrivate cannot prevent operating system paging or crash dumps
from containing response data. See [Microsoft's profile contract](https://github.com/MicrosoftEdge/WebView2Feedback/blob/main/specs/MultiProfile.md).

At most three previews may be preparing or open at once.
Capture viewers continue to offer captured baselines. To use workspace rules,
import the capture through the main window; viewers cannot query its automation
or request an overlay through the host command.

Captured content can still be malicious. The warning and optional script choice
are part of the flow even with isolation; use a current WebView2 runtime and
preview content from a source you trust.

Scene tests cover trace isolation, nearest-response selection, URI normalization,
missing resources and cancellation. Browser checks exercise the warning, scripts
choice, Escape and compact layout. The native viewer probe uses a captured
HTML/CSS/image fixture, verifies both script choices, rejected missing requests,
blocked app commands and zero requests to a controlled uncaptured endpoint.

## Compare supplied responses

**Compare response** on a retained browser-request observation opens the shared
response comparison. Use **Set response baseline** in baseline diagnostics, open
an updated preview, then compare its chosen response against that exact retained
observation. Clear the baseline explicitly when finished. No URL-based pairing is
inferred from shortened diagnostics. Captured observations link to their original exchange when
available. Rule-supplied observations use the exact immutable response from that
run; its revision/hash is not replaced by a current asset or linked file. The
comparison adapter copies selected frozen bytes without running matching again,
advancing repeated-resource positions, or incrementing browser-request counters.

The evidence describes the response supplied at interception. It does not prove
browser completion or CORS/CSP acceptance. Missing resources remain network
failures with no synthetic HTTP response; genuine captured/authored 404 responses
remain HTTP responses. Unsupported responses, unavailable bytes and missing
observations are distinct. A missing-resource observation has no response body to
compare. Read-only lookup remains restricted to the preview's owning window.

Reports retain only the last 256 intercepted requests and at most 256 preparation
decisions. The host retains eight reports and scene handles for the latest three.
Each report releases a response when its request leaves the last 256 observations.
When a scene expires, its report releases all remaining responses and keeps the
request history. Open previews and comparisons can still use bytes they already
hold. New comparisons show expired evidence as unavailable. Closing a comparison releases its copied bytes without
extending preview-scene retention. See [comparison limits](traffic-inspection.md#comparison-limits).
