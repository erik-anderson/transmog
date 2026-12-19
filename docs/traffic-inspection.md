# Inspect and search traffic

Select a request in Traffic to inspect its headers, body and response. Live
requests and imported captures use the same inspector. Wide panes show the
request and response together. In a narrow pane, use the **Request/Response**
switch. In the default request order, new requests appear at the bottom.
Selecting a request or scrolling away pauses automatic scrolling. Choose
**Follow newest** to resume.

Right-click a field to copy its value. Open **Auth** to inspect credentials
with sensitive values masked. See [copying inspection values](copying-inspection-values.md)
and [Auth inspection](auth-inspection.md).

**Expand inspector** temporarily fills the Traffic workspace with the selected
exchange. **Restore** returns to the list with your selection, scroll position
and saved split intact. **Ctrl+Shift+Enter** toggles between the two from the
list, inspector or app header. Menus, dialogs and text editors handle their
own shortcuts. Outside text editors, **Ctrl+F** restores the list and focuses
the current search field. **Ctrl+Shift+F** switches to content search.

## Read a body

The **Body** tab shows how the content was decoded, how much of it is displayed,
and why any bytes are missing. Open **Body options** to change decoding, preview
size, language or wrapping, or to find text. The viewer chooses a language from
the message’s media type. Captured HTML appears as source and stays inert.

Text previews up to 1 MiB of UTF-8 support syntax highlighting, folding, line
numbers and **Ctrl+F** within the preview. Larger previews open as selectable
plain text. Lower the preview limit to use highlighting or Find. For JSON,
**Fields** and **Show in source** also work with large documents. In compact panes, Tab to a long warning and use the arrow
keys or End to read the rest.

The default preview reads at most 256 KiB. In **Body options**, you can raise
the limit to 16 MiB. **Copy body preview** includes folded and offscreen text
up to that limit. Use **Copy explanation** for a warning or missing-body
reason and **Copy body metadata** for the metadata view. **Save as…** writes
the full retained, decoded response even when only part of it is on screen.

The inspector reads native body ranges directly from the open trace. For
compressed archive entries that need random access, it caches the extracted
bytes in memory. For HTTP content encoding, the inspector decodes the body
into memory once. **Show full text** and **Show full hex** page through those
bytes. Hex selected directly shows original bytes. The inspector keeps up to
four recent decoded bodies per store and can regenerate an older one from
the retained source. Decoding still checks the expansion ratio, decoder window,
coding layers and processing time.

Auto formats JSON media types, including `+json`, when the preview contains a
complete valid JSON value. Auto and **Formatted JSON** also recognize the exact
anti-XSSI first lines `)]}'\n` and `)]}',\n` at the start of the decoded body
(where `\n` denotes a newline). The formatted view omits that line and shows a
notice. Formatting preserves property order, duplicate keys and exact number and
string tokens. **Copy original text preview** copies the same bounded decoded
preview before formatting, including a recognized prefix. Other prefixes and
invalid JSON keep Auto's normal fallback; **Text**,
**Hex**, editing and **Save as…** preserve the prefix in the original body.

Valid JSON offers **Source** and **Fields** beside the body viewer. Fields shows
ordered properties, arrays, types and counts through the shared structured
inspector. Selecting a field opens its details; **Show in source** selects its
value in Source. Right-click a field or a reliably mapped source token for
semantic copying, including **Copy as JSON** and unambiguous **Copy JSON Pointer**.
See [copying inspection values](copying-inspection-values.md#json-body-fields).
Choosing JSON language also enables Fields for valid JSON sent as another text
MIME type.

Automatic JSON previews stop at 16 MiB of UTF-8, 10,000 values or 32 levels of
nesting. When the text preview ends early or JSON reaches one of these limits,
choose **Load full JSON** to inspect the entire retained document. This reads
any missing content from the capture and builds the fields in memory. A very
large document can slow the window or exhaust memory. You can cancel while
pages are loading. **Show preview** returns to the smaller view.

Full inspection requires a complete body. When capture omitted bytes, use
**Show full text** to read the available pages. Full JSON for a paused draft
is read-only. Loading it leaves the draft unchanged.

Retained-body decoding accepts both zlib-wrapped and raw DEFLATE for
`Content-Encoding: deflate`, including in protocol visualizers and saved response
files. This handles senders such as OneCollector that omit the zlib wrapper.
The initial bytes select the format; a zlib checksum failure remains an error.
Turning Decode off shows the original retained bytes.
In Auto, Decode remains available while viewing raw binary bytes, so it can be
turned back on without changing viewers.

## Cancel a request or reuse its response

Use **Actions → Cancel request** to stop an active request, download, SSE stream
or WebSocket. With several requests selected, **Cancel requests** stops the
active ones. You can still inspect the row, any HTTP status received, headers,
body bytes and messages captured before cancellation.

**Cancelled** appears in the list, Timeline, inspector and copied summary.
Diagnostics distinguish a caller that stopped waiting from a cancellation in
Transmog. Either can happen after the server processed the request. A proxy
shutdown has its own status.

A response supplied by a saved response rule is highlighted as **Auto-responded**
in the inspector and Request details, with its recorded rule name and revision.
This attribution comes from the captured exchange, independently of later rule edits.

For complete responses, **Actions → Add to response set…** collects the selected
response or multiple selected responses into an existing or new saved debugging
workspace. Review the source responses and destination, then add them without
applying the set to live traffic. **Open response set** continues editing
explicitly. **Actions → Create rule → Serve a saved response…** creates an
ordinary saved-response rule from a captured response.
See [response sets](automation.md#response-sets).

Use [choose an editing workflow](automation.md#choose-an-editing-workflow) to
distinguish saved response replacements from header rules and literal edits to
fresh origin responses. Saving, previewing and live activation are separate
actions; a captured-page preview does not run the standalone live editors.

## Read the traffic list

Traffic uses one continuous list and a native scrollbar spanning all matching
entries. Only rows near the viewport are rendered, so large captures remain
usable. Live refreshes keep loaded row values visible until fresh summaries arrive,
preserving selection, focus and the reading position. New arrivals enter the list
with their available core metadata together. Background changes stream in batches
at most four times per second, including a final update after a burst ends.
Requests still in flight remain visible with their observed state; optional
extension labels can finish afterward. Compact and ordinary rows
have consistent heights. Headers and cells
stay on one line and clip with ellipsis when columns are narrow; hover shows
the complete value. Protocol keeps the WebSocket or SSE identity beside the
secondary HTTP version through closure and import, and participates in column fitting.
A narrow Protocol column uses **WS ⌄** while retaining the full WebSocket name
in its accessible description and disclosure; saved column widths are preserved. If upstream DNS, TCP, TLS or
connection policy fails before an upstream HTTP protocol is observed, Protocol
shows **Unavailable**. The inspector still preserves the recorded client-side
HTTP version. A failed connection attempt does not hide HTTP evidence from
another attempt. Selection, focus and range anchors use stable IDs and the
complete display order; leaving the rendered window never deselects an entry.

Use **View → List columns → Add header column…** to keep a request or response
header visible beside each request. Choose which message to read and enter the
header name, such as `X-Request-ID`. Traffic saves up to eight header columns
in your layout. Multiple values appear in their recorded order. Open the
request's **Headers** to read values shortened in the list. **Empty** and
**Redacted** identify recorded fields, while a dash means no value is available.

Open a header column's menu to **Search values** or **Highlight repeated values**.
Search matches part of a value regardless of letter case, and one header search
can be active alongside your other Traffic filters. Clear it from its filter
chip or the column menu. Highlighting marks identical, nonempty values shared
by at least two requests in the filtered list, including requests outside the
visible window. Both actions use complete recorded values and skip redacted
fields. The column menu also lets you remove the column.

**View → List columns → Extension columns** offers up to eight columns based on
headers or recorded TLS evidence. Enable **P-256 CA** to find requests sent over
connections with a P-256 CA above the leaf. Click the heading and select
**Yes · public root** to focus on matches with a recorded public root. Open
**Details → Certificates** and select the issuer marked **P-256 CA**. See
[what each label means](certificate-model.md#p-256-ca-in-traffic).

Enable **TLS algorithms** independently to see the negotiated upstream key
exchange and any ML-DSA or SLH-DSA handshake signatures. **PQC · X25519MLKEM768** marks
a hybrid exchange. Click the heading to filter by algorithm, or expand
**Highlight rows** and choose a color for the algorithms you want to track.
Open **Details → Connection** to inspect [the recorded handshake](certificate-model.md#tls-algorithms-in-traffic).

Both menus always offer X25519MLKEM768, X25519, P-256, P-384, the three ML-DSA
signatures and the exchange status labels. Other algorithms appear when a
request matching the other filters uses them, even on a row outside the current
view. You can still clear a selected filter or change a saved color when its
algorithm has no matches.

Highlighting starts **Off** for each label. Choose **Off** to clear a color.
Hiding the column suspends its colors until you show it again. Selection and
hover take precedence. Labels still work with system forced colors.

An extension icon marks these headings. Click one to filter on fixed labels
or **No match** where available. Filters combine with ordinary Traffic filters.
A count such as **+2** indicates additional labels. Hover over the cell to see
them all.

**Limited** means classification reached a work limit. A failed refresh keeps the
last label and color marked **Previous**. Cells without a result show **Unavailable**.
Choose **Retry** in the heading to try again.
Classification runs without opening bodies or starting extension code. Review
inputs and rules in [Extensions settings](extensions.md).

The Body viewer's **Auto** option can show a matching extension after it reports a
complete parse. Failed or incomplete automatic parses fall back to the ordinary
body representation; choose the extension explicitly to inspect a partial result.
Bundled [binary format viewers](binary-visualizers.md) expose
schema-free fields and byte ranges, with ambiguous interpretations labeled.
The comparison dialog's **Compare structured body fields** uses those readers
on frozen bodies and presents native findings through the same structured UI.
Only the selected, visible message is parsed. Request and response panes remember
their viewer and Headers/Body/Split choice independently. If a protocol viewer is
unavailable on another request, the pane uses its normal mode and restores the
preferred visualization when matching traffic is selected again.

## Request order

The leading pinned **#** column is **Request order**: a positive, workspace-local
number assigned once when a request is admitted. Use it to refer to a request or
restore admission order through **Lowest first** / **Highest first** in its header
menu. Equals, At least and At most accept exact positive decimal integers, including
values larger than JavaScript's safe integer range. Filtering and sorting happen
across all retained matches before the visible rows are selected.

Numbers survive response completion, filtering, scrolling, dismissal and Undo.
Clear, eviction, and stopping/restarting the proxy do not reuse numbers in the same
workspace. Gaps are normal and do not establish capture loss or causal order.
Independent workspaces assign their own numbers. Traffic defaults to ascending
**Request order**, so newly admitted entries appear at the bottom even when their
timestamps are older. **Follow newest** restores this order. **Start time** remains
a separate column with its own sorting choices.

| Source | Admission order within an import |
| --- | --- |
| Native TMCap | Valid saved request-order metadata, otherwise first surviving exchange appearance in the stream. Opaque IDs and wall-clock times do not determine this fallback. |
| HAR | Entry-array order, including entries without timestamps. |
| SAZ | Conventional numeric session order; extended Transmog archives prefer complete, unique saved request-order metadata. |
| Chromium NetLog | Inferred surviving request-start monotonic time; missing times follow timed requests. Ties use first source appearance, then redirect hop. |

Each import publishes one atomic batch after existing admissions. Reimporting a
file, combining files with overlapping source IDs, and mixing files with live
traffic allocate new workspace numbers without renumbering existing requests.
Partial or circular captures retain only surviving evidence; inferred order does
not claim that missing initial requests or records were captured.

**Details → Capture source** shows the original capture, original request ID, and
an explicit source request number with its provenance when available (for example,
a conventional SAZ session number). An opaque ID, HAR array position, or observer
event sequence is not presented as an original measured request number.
**Actions → Copy → Copy request summary** (also in the row context menu) copies
the method, URL, observed status or request state, available duration, exact
workspace request number and capture name. This readable text is useful in notes
and issue reports. **Details → Capture source → Copy source details** additionally
copies the available source path, original ID and source request number.
Workspace numbers and runtime import namespaces alone are not portable case IDs.

Actions groups comparison, rule creation, page previews, flags and copying into
one level of submenus. Right arrow opens a focused submenu; Up/Down and Home/End
move between actions. Left arrow or Escape returns to its parent; Escape again
returns to Actions or the traffic list. Disabled comparison actions explain the
required selection or baseline. The selected baseline is identified by its
workspace request number. **Server response with client response** compares the
upstream and downstream evidence for one exchange, including all recorded edits.

**View → Columns** calls the column **Request order (#)**. It supports the existing
hide, pin, resize, fit and move actions. Upgrading an old layout inserts the pinned
column while preserving existing widths, order, visibility, pinning and splits.
Hiding it persists, and Reset columns restores the new default.

## Markers

The compact **Markers** panel shares horizontal space between its list and the
selected note. Timeline flags show marked times in the overview and zoomed range.
Click a flag or marker row to navigate without applying a filter; **Show nearby
requests** explicitly filters its trace around that time. The inspector's **Actions**
and the request context menu offer **Flag → Flag request…** and **Flag → Flag response…**.
An optional note and exact message link travel with TMCap and extended SAZ copies.
Edit, clear, delete and Undo remain in the panel; **Save copy…** preserves changes.
See [marker review](support-capture-profiles.md#developer-intake-and-export-review)
for limits, missing evidence and time interpretation.

## Timeline

Click the **Timeline** button (waterfall icon) beside **View** to replace the
list with requests aligned on a shared time axis, while keeping the inspector
available. Click it again to return to the existing list and scroll position.
The compact toggle shows when Timeline is on and retains keyboard focus when
switched. List is the default. **Order → Start time** is the default;
**Longest first** brings long requests to the top.
The path is the primary request label; host, source and state are secondary.
The full URL remains in the inspector. Row descriptions and tooltips retain
the display URL and precise duration. Chart labels use milliseconds, seconds,
minutes or hours to keep longer ranges readable.
Axis units follow the visible span so zoomed endpoints remain distinct. Path
labels preserve recorded dot segments, escapes and empty query markers.

With no requests selected, the timeline includes all current Traffic filter
matches, including offscreen entries. With a selection, it shows those selected
matches only. **Show all matches** or Escape clears the selection. Clicking
a timeline row inspects it without changing this scope; Up/Down and Home/End
navigate timeline rows. Return to List to change the selected group.
Ctrl+A selects the requests included in the current timeline range, including
offscreen rows and new traffic. Inspector actions apply to the inspected request
without changing that group. Opening source evidence refreshes the timeline,
fits the range to that request and focuses its row.
If focus moves elsewhere while source evidence loads, it stays there when the
result arrives. Timeline virtualization follows the rendered row size, including
larger text settings.

Drag the overview's window to pan, drag either edge to resize, or drag outside
the window to choose a range. Requests active at any point in the window are
included, even when they started earlier. Unavailable timing stays visible and
is counted separately. Focus the window or either edge and use Left/Right;
Shift moves farther, Home/End moves to a boundary, +/− zooms and 0 resets.
Escape cancels a drag. **Reset range** fits the scope again.
Hover or focus **?** beside the Timeline heading for the absolute start time in
UTC, timing boundaries and keyboard instructions. Click it to keep help open;
Close, Escape or clicking outside dismisses it. Help overlays the view without
moving the chart. Selection, removal and Undo/Redo shortcuts are inactive
inside help. **Compact rows** applies to both List and Timeline;
**List columns** is available only in List. Layout places the **Inspector below**
(default) or **Inspector beside** the traffic view.

Live updates preserve adjusted ranges and do not steal focus. Routine refreshes
stay quiet and preserve the chart's layout; failed refreshes retain Retry.
The overview summarizes overlapping activity; rows are virtualized across the full scope.
Timeline mode, ordering and range are temporary investigation state, retained
while switching workspaces but not saved into captures or preferences.

Bars use a recorded request start and its measured or source-recorded duration.
For measured proxy intervals the anchor is complete client request headers.
An optional darker segment begins at observed upstream response headers; it
includes subsequent forwarding and local work and is not a server-only or pure
download phase. Active stream state can outlive its HTTP request interval.
Source names and states remain visible. Mixed sources carry an explicit clock
notice; their alignment does not establish synchronized or causal chronology.
See [request timings](request-timings.md) for boundaries and imported evidence.

## Headers and sizes

Header views preserve ordering and duplicate fields. Value and field byte sizes,
the total header size and **Largest first** help find oversized cookies or other
fields. Sizes describe the recorded HTTP headers, not HPACK/QPACK compression or
IP/TCP packet overhead. Redaction retains original lengths when measured; an
unknown imported length remains unavailable rather than appearing as zero.

Header options shows whether **Authorization** and
**Proxy-Authorization** were present, including when values were redacted.
Sensitive header values are captured by default in the desktop and guided CLI;
Settings offers persistent redaction for new traffic. See
[retention and privacy](product-state-and-support.md#retention-and-privacy).

Body details distinguish observed, retained and decoded sizes when available.
Encoded entity sizes for compressed requests describe HTTP body bytes; physical
transport byte counters can include shared connections and TLS records. Neither
is a count of the application's decoded payload plus all network packet overhead.

Local requests show the best-effort process name and PID. A non-loopback client
is marked remote and its recorded source IP appears in the request inspector. Loopback
addresses do not reserve an extra field. See
[client process attribution](client-process-attribution.md).

## Body viewers and Composer evidence

Installed extensions can add choices to **Body viewer** and **Headers viewer**.
Select one to inspect its fields and byte ranges. **Auto** can also open a
matching body visualizer. Each window remembers request and response viewer
choices independently. If a choice is unavailable for another message, the
inspector falls back to the request’s Headers or the response’s Body pane.
The Body viewer can try other matching visualizers in Auto. Returning to a
matching message restores the preference. Hidden visualizers release their
workers. See [automatic visualization and remembered views](extensions.md#automatic-visualization-and-remembered-views).

Live traffic updates preserve the selected body viewer, reading position and
text or byte selection while its captured evidence is unchanged. Growing bodies,
retention changes and viewer options refresh the evidence. **Refresh preview**
also retries a failed text or image preview.

Hex reaches every retained byte with exact offsets, paging, keyboard navigation
and Go to offset. Drag near the top or bottom of the byte viewport to keep
scrolling and extend the selection in either the Hex or Decoded Text column.
In a short inspector, scroll the message area to reach its
body controls and byte/status region, or give it more room with the list divider.
Text-preview limits do not cap Hex. Clipboard selections have
separate bounds; Save as handles larger data. Temporary byte caches are released
with their readers. Save as leases original bytes; preview formatting never
replaces the source.

Composer preserves later draft edits during sends and keeps the last complete
response until replaced or closed. It uses the same message inspector as
Traffic. A terminal failure without a response displays Failed rather than
Pending. Body completeness is independent of a later exchange failure.

## Copy a request

The context menu and selected request’s Actions menu offer **Copy as cURL**,
**Copy as PowerShell** on Windows, and **Copy all headers** for a single entry.
They only put text on the clipboard; they never execute a request.

cURL commands use plain `curl` with POSIX shell quoting, suitable for Bash.
Windows PowerShell 5.1 aliases `curl`, so use **Copy as PowerShell** there.
PowerShell output supports 5.1 and 7, using `Invoke-WebRequest` where it can
represent the request and .NET APIs where restricted or duplicate headers,
method/body combinations or HTTP version requirements need them. Notices explain
normalization, protocol fallback and proxy-authentication limitations.

Commands preserve recorded headers and encoded body bytes as closely as the tool
allows and regenerate framing. Redacted or missing values use explicit
placeholders. If a body can be represented inline, copying goes directly to the
clipboard; PowerShell can embed binary bytes as base64. A body-file dialog appears
only when a file is needed. **Save as…** saves the complete original bytes and
copies a command referencing that path. It holds an eviction lease while saving.

**Copy all headers** includes the request line, complete request headers, response
status line and complete response headers, with exactly two blank lines between
the blocks. An unrecorded protocol is labeled unavailable rather than guessed.

## Search and select

### Filter traffic

1. Open **Filters**, choose a field in **Filter by**, and check values or enter
   a range. Different fields combine with AND.
2. Switch fields to build the rest of the draft. **After Apply** previews all
   edited fields together.
3. Choose **Apply filter**, or **Save and apply** when pasted values need saving.

Column menus and a request's **Actions → Filter by** open the same picker.
Fields can be filtered even when their columns are hidden. Each active field
has a chip with Edit and Remove actions.

| Action | Effect |
| --- | --- |
| **Apply filter** / **Save and apply** | Validate and apply all edited fields; save pending pasted values first. |
| Close, Escape, click outside, or switch fields | Keep the draft in this window without applying it. |
| **Discard changes** | Restore every field to its applied state and close the picker. |
| **Clear this field** | Uncheck its values and requirements and clear entered filter values and range bounds. Apply commits the change. |
| Remove a filter chip | Remove that field's applied filter and pending draft immediately; keep other fields' drafts. |
| **Clear filters** | Remove all applied filters and drafts immediately. |

**Unapplied changes** appears in the footer, on **Filters**, and beside edited
fields. A dot marks fields with active filters. Invalid or unfinished input takes
you to the field needing correction when you Apply. Filters and drafts belong to
this window session; Favorites are shared and survive restart.

### Save and reuse Favorites

A star saves or removes a Favorite immediately. A checkbox changes the filter
draft; Apply updates Traffic. Favorite changes survive Discard and Clear filters.

To include hosts before they appear in Traffic, open **Saved and custom hosts**,
expand **Add values** if needed, and paste into **Is in**:

```text
api.example.test, *.domain.example, future.example.test
```

- **Save and apply** saves the pending values across fields, checks them, and
  applies the complete draft.
- **Save to Favorites** saves values for reuse while leaving selections and
  Traffic unchanged.

Invalid batches save nothing and keep the text editable. A filter with no current
matches stays active and can include later requests.

Host matching ignores case, normalizes IDNs and a trailing DNS dot, and preserves
captured display values. `*.domain.example` matches the base domain and its
subdomains, including `cdn.domain.example` and `eu.cdn.domain.example`;
`otherdomain.example` is outside that boundary. Exact IPv4 and IPv6 addresses
are accepted. Enter hosts without ports, URLs, paths or credentials. Wildcards
are available only for Host.

Other built-in fields use typed exact values such as status families, missing
values and Other. **Full URL**, **Path and query**, and **Process / PID** accept
one literal value, keeping commas as data; other list inputs accept commas or
newlines. Use **Process ID** for a numeric PID.

The **Favorites** list is shared by a workbench and the saved-file viewers opened from it.
Idle libraries stay collapsed with a count. Larger lists offer **Search
Favorites**, keeping checked terms visible even when they do not match the search.
Removing a selected Favorite leaves its value under **Other filter values** until
it is no longer needed by the filter. **Clear all Host Favorites** removes only
Host Favorites, including saved comparisons, and offers **Undo**. Undo preserves
intervening additions and later explicit removals. Favorites are stored separately
from layouts, capture files and case exports.

### Combine saved and observed values

**Saved and custom hosts** and **Observed hosts** are separate selection groups;
other fields use the word *values*. Each group matches any of its checked terms.
Checking an observed host picks that exact host. Starring it saves it for reuse;
checkbox selections stay as they are.

**Combine groups** appears between the groups when custom values are selected,
a paste is pending, or a nondefault mode needs to remain accessible.

| Mode | Matching rule |
| --- | --- |
| **Match either group (OR)** | Match a checked term in either group. This is the default. |
| **Match both groups (AND)** | Match a checked term in each populated group. |
| **Use observed hosts only** | Ignore saved/custom selections while keeping their checkmarks. Other fields call this **Use observed values only**. |

Only groups with checked values participate; no participating values means
unrestricted membership. Observed-only mode marks saved/custom values **Not used
in this mode** and retains their checkmarks. Additional requirements and other
fields still apply in every mode.

### Add requirements and ranges

Under **Additional requirements**, choose a comparison, enter its value, and
choose **Add requirement**. This saves the condition as a Favorite and checks it
in the draft. Apply activates it; uncheck it to disable it. Typing alone does not
add a condition.

All checked requirements must match, regardless of **Combine groups**. Each field
allows multiple Contains conditions, one Equals condition, and one lower and
upper bound. Replacing a condition keeps the previous authored value available
unchecked for reuse. Disclosures preserve explicit collapse choices during
refreshes and while a field's draft is retained.

Duration, size, request-order and start-time filters lead with inclusive **From**
and **To** bounds. Blank ends are unrestricted; missing measurements do not match
a nonempty range. Duration units are milliseconds, seconds or minutes; size units
are bytes, KiB, MiB or GiB. Decimal bounds must resolve to whole milliseconds or
bytes. Request order supports the full positive unsigned 64-bit range.

**Start time** uses the displayed local time zone and preserves milliseconds.
Newly entered skipped daylight-saving times reject; repeated times choose the
first occurrence. An existing exact bound keeps its original instant until edited.
Presets resolve when chosen and retain that fixed bound for later traffic.

**Duration** uses stream lifetime for WebSocket/SSE and the HTTP interval otherwise;
**HTTP duration** always uses the HTTP interval. Optional **Stream sent** and
**Stream received** columns in **View → List columns** count decoded message bytes,
including control messages and events, and are unavailable for ordinary HTTP.
**Request size** and **Response size** describe HTTP bodies.

### Read counts and find values

Option counts cover all retained requests in the surrounding scope, lifting only
the edited field's restrictions. Other fields' applied filters or pending edits,
URL/process search, incident scope, content-search results and extension filters
still apply. **After Apply** includes the edited field too and counts overlapping
matches once, before option search or table paging. Incomplete or invalid drafts
show a correction prompt instead of a result count. Loading and unavailable counts
are distinct from zero; some unchecked Favorites show no count until selected.

Checked choices appear first on opening or switching fields. Rows stay in place
while checking and unchecking. Zero-count choices remain selectable; longer lists
put them under **More values**. **Use exact value** reveals its selected row.
Unused unstarred values disappear on reopening.

Host, Process / PID and Content type offer searched observed choices. Method,
Protocol, State and Fetch destination also include common choices. **Load more**
continues the list. Search narrows the results across all observed values.
Selected values remain available outside the searched page. To match part of a
value, use Contains under **Additional requirements**.

- Content type ignores parameters and case. Protocol groups recorded `HTTP/2.0`
  under **HTTP/2**, and `HTTP/3.0` under **HTTP/3**, preserving captured spellings
  in inspection evidence. Traffic type chooses HTTP/WebSocket/SSE; Protocol
  describes the HTTP version.
- **Other** covers present values outside the common choices, including later
  arrivals. For Status, it covers codes outside 100–599. It can overlap individual
  observed choices, just as 2xx overlaps 200.
- **No process name**, **Unavailable status**, and **Missing content type** describe
  missing evidence, separately from zero or literal text with those labels.

Filtering preserves Follow newest or the paused inspection state. Later matching
requests appear automatically; saved viewers remain static. Content-search results
remain a snapshot until searched again.

### Filter limits

| Scope | Limit |
| --- | --- |
| Active selections | 32 fields; 128 saved/observed alternatives per field; 1,024 total. |
| Additional requirements | 14 total, including range endpoints; comparison values must be valid for their field. |
| Favorite library | 1,024 entries per field; 4,096 total; 4 MiB encoded storage. |
| One Favorite save | 1,024 values across fields. |

Capacity errors preserve the draft and the last saved library.

### Filter URLs and process metadata

The live **Filter** matches complete URLs, including text spanning the domain
and path, as well as process metadata. Both Filter and metadata searches in
**Search contents** also match URLs without an explicitly captured default port
(`:443` for HTTPS or `:80` for HTTP). Non-default ports remain part of the URL.

### Search retained contents

In **Search contents** mode, **Search** or Enter searches retained evidence;
typing alone does not repeatedly read bodies. **Search options** chooses metadata,
request headers, response headers and decoded text request/response bodies,
literal text or regex, case sensitivity and accent handling. Content codings and
supported text encodings are decoded.
The bounded regex engine does not support backreferences or look-around.

**Body size limit** defaults to **16 MiB** for each request and response. Choose
a smaller size for faster searches, or choose **Unlimited** and search again
to include large bodies. The choice applies to later searches in this window.
It also applies to each text stream message. Search skips a whole body if its
stored size or any decoding layer exceeds the limit, even if the first part
matches. Results show separate counts for skipped bodies and stream messages.
If a retry fails or is canceled, the previous results keep their original counts.
Search still checks other selected fields and the opposite direction.
The original body and the individual body inspector are unaffected.

Search scans every entry in the snapshot. It streams eligible bodies from the open
trace or retained capture through the decoder and into the matcher. It releases
text as soon as the matcher and snippets no longer need it. A pattern such as
a greedy regex can keep a large part of a body in memory until the match is
decided. Search keeps match positions and nearby text in memory, compressing
larger pages. Moving between results needs no further body reads or decoding.

The index is released when the result expires or the workspace closes. Removing
a matching entry or evicting a matched body from the circular buffer also
releases that search’s shared snippet index. The result filter stays usable.
Run the search again for fresh match details.

Search skips binary bodies and counts unavailable or undecodable text bodies.
Long searches report progress and can be canceled. Search again to include
traffic that arrived during the scan.

**Select all matches after searching** replaces selection with the new matches on
each successful search. **Select all matches** and Ctrl+A in the result list also
work across the whole matching list, including offscreen entries. New traffic
does not silently join the selection. Column filters remain applicable. Failed or
canceled searches preserve the previous results and selections.

**View matches** opens bounded snippets of original decoded evidence, keeping
accents and showing zero-width regex positions. F3 / Shift+F3 moves between
matches; entry navigation preserves traffic multiselection, reveals the current
request in Traffic and updates its inspector. Closing review focuses that
request. Navigation loads more occurrences in pages of 200 as you move
forward or backward.
Changed or removed evidence requires searching again. HTML and script fragments
remain inert text in this view.

### Select and remove requests

Ctrl+click adds entries, Shift selects ranges across the full displayed order,
even when intermediate rows are offscreen, Shift+arrow extends selection and
Escape clears the selection, including when a Traffic toolbar control is focused,
so Timeline shows all matching requests again. Editors, menus and dialogs retain
their own Escape handling. Clicking blank space beside or below the columns also
clears the selection and focuses the list. With no focused entry, the first Up or
Down arrow selects the first entry.
Selecting or dragging across Traffic rows does not highlight
their text. Headers, bodies, the full URL popover and reports remain selectable
for copying. **Remove selected entries** / Del and **Remove unselected
entries** operate across the whole workspace, including hidden rows. **Clear all** /
Ctrl+X clears the window's traffic when the list is focused. Undo / Ctrl+Z restores
removed entries while their underlying evidence is retained; Redo / Ctrl+Y removes
those restored entries again, leaving subsequently captured traffic in place.
Ctrl+Z and Ctrl+Y also work while the Undo or Redo button is focused. A new removal
clears Redo history. Redo preserves unrelated selected entries and leaves an empty
selection empty. If selection or
focus changes while Undo is pending, the restored entries appear without replacing
the newer selection or moving focus. Text fields retain their ordinary editing shortcuts.
These actions do not delete source capture files or saved responses.

### Follow newest traffic

With the traffic list focused, F5 resumes **Follow newest**: ascending request order,
the latest entries at the bottom, and automatic scrolling as matching requests arrive.
Existing filters still apply; selecting an entry or scrolling away pauses automatic
scrolling while new entries continue loading. Scrolling back to the bottom leaves
following paused until you click **Follow newest**, press F5, or use **Clear all**.
Choosing a different column sort pauses following and keeps that sort as traffic
arrives, preserving the visible request anchor. **Follow newest** and **Clear all**
restore ascending request order and resume automatic scrolling.
Keyboard navigation also pauses following, including moving focus with Ctrl+arrow,
Ctrl+Home or Ctrl+End without selecting a request. A delayed Clear all preserves
column-sorting, scrolling and list-selection choices made after clearing began.
Resuming supersedes older row navigation that is still loading, while allowing its
selected request's inspector to finish without scrolling away from the newest traffic.

Clear and Remove keep open or connecting live WebSockets visible by default. **Settings →
Preferences → Retention → Terminate open WebSockets when clearing Traffic**
changes these actions to terminate the affected connections before removing their
rows. Connections still opening stay visible until they can be terminated; newly
opened connections outside that operation remain visible. Undo restores
retained evidence; it never reconnects a terminated WebSocket. **Cancel request**
can stop one connection while keeping its row.

## Edit and replay

**Edit and replay** opens the original request in Composer. **Back to Traffic**
or **Alt+Left** returns to your Traffic selection and keeps the draft. Choose
**New request** to clear the editor and start a blank draft. Composer asks before
replacing an edited draft and keeps earlier sends in **History**.

Edit headers in Name/Value rows, or choose **Edit as text** to paste a block.
Duplicate headers, their order and empty values are retained. Errors identify the
row or line to repair. Uncheck a header to exclude it without deleting its value.
Text mode edits enabled headers and preserves disabled rows for when you return to
rows. **Undo remove** restores the last removed header.

**Query parameters** below the URL edits its names and values in compact rows.
The URL remains directly editable. Opening the rows does not change its encoding,
parameter order, duplicates or the distinction between `flag` and `flag=`.
For an empty value, **Include =** distinguishes `flag=` from the name-only `flag`.

Small bodies open as readable text when the encoding permits an exact round trip;
otherwise they use Hex. **View** converts between Text and Hex without changing
the bytes. **Expand editor** opens the shared body editor; formatting is explicit,
and **Apply to draft** returns the edit to Composer. Compressed bodies remain
encoded. Larger bodies use **Complete captured body**. Choose **Replacement file**
to supply your own bytes. Composer reads and verifies the entire body before
sending, then streams from the same in-memory snapshot that it keeps for replay
history. Switching body sources preserves the inline draft.

Missing bodies require a replacement or an explicit **Use an empty body** choice.
Removing a source never silently turns replay into an empty request. Framing is
recomputed while Content-Encoding is preserved; replacement files therefore need
already encoded bytes when that header is retained.

**Send request** or **Ctrl+Enter** sends after the applicable method-risk and
credential acknowledgements. **Cancel** stops an in-progress send; it cannot undo
work already performed by the server. Desktop Composer has no fixed request or
response size cap and no overall transfer deadline. Connection failures, protocol
limits and transport idle timeouts can still interrupt a send. Automated agent
replays have separate limits.
The send controls remain visible while the draft scrolls. Compact windows use
**Draft** and **Result** tabs; wide windows show both together.
**Source** shows the original request association and its link back to Traffic.
**Show in Traffic** selects the exact completed exchange from the result or a
history row's **Actions** menu. It clears active Traffic filters so the entry is
visible. The exchange stays in the sending window and follows Composer history
retention. Traffic applies **Keep request bodies**, **Keep response bodies**, and
the per-request body limit. Composer history keeps the send's original evidence.
Traffic labels the reconstructed request as prepared evidence, which TMCap, extended SAZ,
Transmog HAR, and Portable Case exports preserve.

Replay uses the verifying Rust HTTP/TLS stack with the proxy either running or
stopped. Failure keeps the draft ready to retry. The response identifies whether
the current request has changed since it was sent, alongside elapsed time and
response-body size. Its request view inspects the retained request for that send,
independently of later draft edits. Prepared requests are labeled separately from
observed requests. For observed replays without upstream evidence, the view
shows what the local proxy received.

Select a row in **History** to view its result without replacing the draft.
**Actions** offers **Edit again** and **Compare with source**. Editing again restores
the retained request and requires fresh acknowledgements; replacing an edited
draft asks first. Body snapshots preserve the bytes used by that send, including
replacement files. Redacted credential headers are omitted with a notice.

Desktop history stays in memory in the sending window with no fixed entry or
byte cap. With **Automatic** buffering, when the native process uses more than
half of physical RAM, each window removes older sends first. The newest desktop
send in each window stays available even if it alone exceeds the threshold.
Removing a send also retires its published Traffic row once any ongoing save
has released it. Expired sends cannot be reconstructed from the current source.
Source links and comparison require the original Traffic entry to remain available.

Other buffer modes disable automatic Composer cleanup. Custom and disk storage
settings apply to Traffic. Composer history stays in memory in every mode.
Large sends can exhaust available memory.

For latency interpretation see [request timings](request-timings.md). To share or
inspect saved evidence see [trace saving](trace-saving.md).

## Traffic workspace organization

Use **Open in Format converter** from selected text or a request/response header
row to decode, encode or hash the value while preserving the source. Header rows
supply the complete value of that occurrence, including values longer than their
display preview. See [Format converter](format-converter.md) for supported
operations, temporary drafts and independent windows.

The main field defaults to a live URL and process filter across all retained
metadata. Switch to **Search contents**, then press Search or Enter to inspect
headers and bodies. Content searches remain snapshots; filtering never decodes
bodies on each keystroke.

**Inspector below** is the default layout, with the traffic view above request
and response inspectors. Narrow panes show one message and a Request/Response
pill. Its filled half identifies the active message; click either half or use the arrow keys to switch.
Headers show Name and Value by default; **Header options** reveals byte sizes
and ordering. **Body options** groups decoding and preview limits.

**Details** groups Timings, Connection, Certificates, and imported Capture source.
For browser logs, findings link to the records Chromium associated with the
selected request step and its connections. Shared connection milestones keep
their original timestamps. **Recorded events** opens the supporting records,
and **Back to request details** restores the tab and focus. **Search all events**
keeps the search text and event type when expanding to the whole capture.
**Capture source** also shows redirects, cookie decisions and Early Hints when recorded.
When no HTTP requests can be reconstructed from a browser log, **Capture
details** can still open the recorded failure events from the original log.
**Back to capture summary** returns to the previous search, event page, and
original-event preview, with focus and scroll restored.

**Actions** groups replay, auto-response creation, page preview, and request copy
commands. **Files** groups importing and saving; **View** groups layout, density,
and columns. Bulk actions appear for multiple selected requests.

## Comparing captured evidence

For linked saved responses, **Details → Timings → Response file evidence** shows
which encoded file snapshot the matched rule selected and whether complete
client-response bytes remain retained. It distinguishes selected and captured
hashes when later processing changes output. Compare the Traffic entries to
compare historical iterations after external edits or deletion; selecting the
saved response configuration instead acquires its current file. Save TMCap while
complete evidence is retained to preserve it. See
[linked-file evidence](automation.md#linked-file-snapshots-and-historical-evidence).

Select exactly two Traffic requests and choose **Compare requests**, or use
**Set as comparison baseline** and **Compare with baseline** from Actions/the
selection menu. The baseline remains visible and clearable while selecting other
traffic. Selection order determines left and right; **Swap sides** reverses them.
Comparisons are read-only and available in capture viewers as well as the main
window. Closing returns to the original Traffic selection and scroll position.
The inspector continues to show request and response together when space permits.

The comparison opens original client requests and final client-visible responses.
**Boundaries and comparison options** explicitly selects client or upstream stages;
a missing stage remains unavailable. Source/fidelity retains original identifiers,
recorded capture starts and saved-rule/asset attribution where available.
Overview, Request, Response, Timings and
Source/fidelity rows share **Next change / Previous change** (Alt+Down/Alt+Up).
Rows and original byte ranges are paged. Wide windows show values together;
compact windows stack labeled values. Source actions return to original evidence;
if the source was removed or a view switch is canceled, the comparison stays open.

Equality uses complete original fields and bytes, including duplicate header
occurrences, rather than shortened inspector text. Header order is ignored;
identical names and values are matched before spelling changes. Changed values,
original field-name spelling and added or removed duplicate occurrences remain
visible. Redacted values are unknown.
Exact encoded bytes, decoded bytes and faithfully decoded text have separate
verdicts. Newline normalization is an explicit derived view. Header exclusions are
explicit comma-separated names; none are enabled by default. Differences can be
known while other evidence is incomplete or not compared. Matching retained
prefixes never prove complete-body equality. HTTP 304 has no captured cached
representation; absent evidence is distinct from empty bytes. Imported HAR/NetLog
decoded payloads and source-adjusted bytes do not establish equality of original
encoded entity bytes. Protocol values require observations at the selected boundary.
Available stream lifecycle/count metadata is compared; message/event content is
explicitly excluded, with source stream inspection available for it.

A comparison freezes its evidence. **Source changed or expired** offers a deliberate
refresh; late or canceled work cannot replace a newer result. Canceling preserves
the previous completed result. Closing releases the snapshot. Subjects, criteria,
and manual pairings are transient investigation state, separate from global layout
preferences; they are not saved into captures or restored after app restart.

### Comparing capture scopes

Use **Files → Compare capture scopes…** to select two loaded original sources,
live traffic, the selected requests, or all current filter results. Filters apply
before virtual windowing. Scope counts in a completed result describe its frozen
membership; later traffic does not join silently. Frozen labels retain the source
or filter settings. **Frozen scope times and fidelity** shows recorded start ranges
in each source clock, unavailable times, stored formats and known limitations.
Import another capture into this
window to include it. Removed or expired sources never become invented failures.

Pairing starts with exact method and absolute URL, normalizing host/scheme case
and default ports while preserving path case/escaping and query order/duplicates.
Unique keys and unambiguous shared provenance identify counterparts. Repeated keys
remain proposed/unresolved, including count mismatches and possible missing middle
requests. Occurrence proposals use recorded source order, independent of display
sorting or the order in which requests were selected. Response status or body never chooses a counterpart. **Change pairing…**
searches the frozen opposite scope; **Keep unmatched**, **Undo pairing correction**
and **Reset proposed pairs** allow explicit correction. Each entry has at most one
counterpart. Manual choices survive criteria changes on the same frozen scopes.
Starting another scope comparison creates new membership and pairing state.

Pairing criteria can exclude named query fields, require selected request header
values, or require a complete request-body digest. These criteria choose pairs;
they do not hide differences in a pair's detail. Header exclusions in the detail
are separate. Summaries distinguish changed/equal compared metadata, unresolved,
left-only/right-only and unavailable evidence. Bodies start **not compared**;
**Compare pair** acquires them on demand. Only observed in scope does not mean
another browser never made that request. Timing deltas use matching locally
measured intervals, including preserved native-capture measurements; other imported
definitions remain in source timing details. Capture pairs show a request-header
to local-completion delta only when both sides have that measured interval.

### Comparing large captures

Capture comparison freezes metadata for all requests in both scopes. Browse
100 pairings per page. Open a pair to freeze its bodies in memory and compare
complete headers, bytes and decoded text. For incomplete recordings, the
comparison covers the common retained prefix and reports the missing evidence.

Evidence pages contain 64 rows. Use **Show full value** to read a long line
or header in pages. Text alignment looks ahead 32 lines and continues to the
end of both inputs. Original byte ranges show 256 bytes per side.

Comparison streams decoded bytes from the frozen originals. If the decoded
bytes or declared character sets differ, it makes a second pass to align text
and keep the changed passages. Identical bodies with the same character set
need one pass. Long lines, large changes and the original snapshots can still
use substantial memory. Structured readers also keep decoded bytes in memory
for random access while processing a document.
Two workers can run per window. Cancellation is checked between reads and
processing stages. A file read in progress must return before the worker
can stop. The same decoder protections apply as in the inspector.

For a targeted edit of server text, choose **Actions → Create rule → Find and replace response text…**
from the selected request's actions. The draft starts disabled in Rules
and keeps the selected method/address. See [literal response editing](automation.md#literal-edits-to-fresh-responses)
for bounds, encoding and activation. Recorded body edits in Details offer the
original/effective response comparison with normal retained-evidence limits.
