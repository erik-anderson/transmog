# HAR and Chromium NetLog

Choose **Traffic → Files → Import traffic…**, drop the file onto the Traffic
list, or pass its path to the desktop executable. Select a request to inspect
its headers, body, timings and connection details.

## HAR import and export

HAR (HTTP Archive) files preserve duplicate headers, HTTP versions, status
text, page information, timings and any recorded payloads. Transmog accepts
HAR 1.x. Choose **Files → Save copy…** and select HAR to export HAR 1.2.

HAR stores decoded response content, sometimes as base64. Transmog keeps the
original compression headers and displays the body as supplied. It retains
each imported body in memory for as long as its request needs it. If the file
omits the body text, the inspector shows it as unavailable. URL-encoded form
parameters can reconstruct a request body. Multipart parameters alone omit
the original framing bytes.

On export, required timing values are nonnegative and add up to the elapsed
time. Unavailable optional timings use `-1`. Transmog writes binary request
bodies in `_transmogBodyBase64`, an extension to the format.

## Inspect a Chromium NetLog

A NetLog records browser network activity. Even a log with no HTTP requests
can explain a failed name lookup, connection or TLS handshake.

Choose **View capture details** after importing, or open **Files → Capture
details** later. Select the source capture when you have several logs open.

Choose **Open in new window** to keep that capture alongside Traffic. The
window preserves the selected capture, filters and source selection. It
copies your search draft at the time of the click and keeps showing the
results of the last submitted search. If you edit the search while the new
window opens, the original dialog stays open with your later edits.

**Show in Traffic** brings the originating Traffic window to the front
and selects the request. **Request** also opens its
details there. The separate window stays open while you inspect Traffic
and closes with its originating window.

- **Overview** counts each reconstructed request step once, including each
  step in a redirect chain. Select an outcome to find its sources. HTTP error
  responses, network failures, cancellations and incomplete steps have separate
  counts. Expand **Diagnostic events** to see lower-level errors grouped by
  operation and code. These events appear first when no request outcomes are
  available. Select a failure count to inspect its records. A failed attempt can precede a
  successful retry. Multiple failure events can describe one failed lookup.
  A DNS response such as NXDOMAIN or an OS error can explain a failure
  even when the network result is zero.
  The activity strip counts timed events. **View timeline** compares starts,
  failures and socket bytes. A failure count opens matching records in
  **Events**. Choose **Back to Overview** or press Escape to return.
  Returning to **Events** restores your search, draft, selection and
  reading position.
- **Events** opens in **Chronological** order. Times are relative to the
  first observed timed event. Earlier timestamps can have negative offsets.
  Ties keep their original record order and untimed events come last.
  When every event on a source has a timestamp, Transmog pairs starts and
  ends by time even if the file lists them out of order. If timestamps are
  missing, pairing follows file order. An end that predates its start cannot
  inherit that start's address or duration.
  Scroll continuously through events or sources. With a row focused, use the
  arrows, Page Up, Page Down, Home or End. For lists longer than 100 rows,
  enter an **Event row** or **Source row** and choose **Go**. Row numbers
  change with grouping and filters. Expand an event to see its original
  record number. **Expand events** and **Collapse events** apply throughout
  the list. Individual rows keep their state as you scroll. If a jump fails,
  **Retry** returns to the requested row.

  **Group repeats** combines consecutive cookie decisions by operation,
  byte transfers by direction and adjacent matching start and end records.
  For example, 60 send decisions can include 56 inclusions, four exclusions
  and one warning. A warning can accompany an inclusion or an exclusion.
  Open the group to follow a reason or read the individual events. Turn
  grouping off for one row per record. Searches and counts use the original
  records, even when several fit on one row.

  Select an event to inspect its fields. **Source history** opens that
  event in the history of its source. **Show together** beside a related
  source interleaves both histories by time and keeps the event expanded.
  You can add another related source from any expanded event in the list.
  **Back to events** restores your search, reading position and expanded
  records. **Back to request events** restores the request's scope.

  Choose **Sources** to group results by source. A matching redirect step
  appears with its step ID. Use the column headings or **Sort sources**
  to order the results by ID, type, destination, activity, observed duration,
  start time or record count. Try `type:URL_REQUEST sort:duration` to find
  the longest requests first, or `-sort:duration` for shortest first.
  ID sorting uses the displayed value, including hexadecimal trace IDs.
  Destination sorting uses the first matching redirect step when a search
  narrows the source to particular steps. Missing times appear last in
  either direction. **Observed** measures the
  time between the first and last timestamps for a source, including idle
  time. A complete trace event supplies both timestamps in one record.
  If only one timestamp is available, the duration stays blank.

  Select a matching source to read the surrounding history. Use **Previous
  match** and **Next match** to move between hits. For a search with multiple
  words, these buttons visit records matching all the words. If the words
  occur on separate records, the buttons visit each hit once in chronological
  order. After following a related source, **Back to previous source** restores
  your match. Each event shows elapsed
  time from Chromium's recorded source creation time or, if missing, the
  first observed event. **Final error** opens the record that established
  a network failure. **Related activity** links to other sources. Use
  **Back to previous source** to return with the same events expanded or
  **Back to sources** to restore the full list.
- **Timeline** shows the capture's timed activity above the matching events.
  Click a column, drag in either direction, or use the arrow keys. Hold
  Shift to extend the selection. Escape cancels a drag. Selecting an event
  highlights its column. The chart retains the whole capture as context.
  The list also applies the request, search and event type filters. A busy
  column can have zero matches for the current request.

  The first column starts at the first timed observation. A selection
  includes its start and excludes its end. A complete trace event counts
  once at its start. Use **View earlier events** for passive records or
  work already active when recording began. **View untimed events** opens
  records with missing timestamps or timestamps outside the chart's supported
  range. **Original JSON** preserves the recorded values.

  Choose **Activity rows** to hide or restore series. Each has its own
  scale. **Open sockets (peak)** counts the most sockets open at once in
  each column. It includes paired lifetime events and complete trace spans.
  A socket that closes as another opens counts once at that instant.
  Cache transfers use recorded byte counts. **Select busiest period**
  selects contiguous activity around the busiest column. **Zoom to
  selection** uses the event index for finer detail. **Full capture**
  restores the chart scale. **Clear range** removes the time filter.
  Saved summaries retain the original intervals without individual events.
- **DNS** shows recorded lookups, names, addresses and errors. When the log
  includes a host resolver cache, filter it by name, address, network key or
  status. Select a hostname to find its recorded events. Cache errors can
  still be active. Transmog compares network change counts and checks expiry
  at the recorded export time when available, falling back to the last timed
  event. **Unknown** means the log lacks enough
  evidence to establish freshness. The cache is a snapshot at export.
- **Connections** shows connection jobs, endpoints, sockets and secure
  handshakes. **Pending** means Chromium recorded an operation still in progress
  (`ERR_IO_PENDING`). Check the source history for a later result or retry.
  A connection can list several candidate addresses. Expand the start record
  to see all of them when the compact row shows a count such as **+2**.
  Check the individual TCP attempts to see which addresses Chromium tried.
  Review the socket and stream pools, alternative services (Alt-Svc),
  HTTP/2 and QUIC sessions. Session snapshots can include aliases, settings,
  flow-control windows and a link to the recorded source.
- **Browser** shows the recorded browser, extensions, proxy settings,
  HTTP cache statistics and reporting summaries when available.
  Browser snapshots describe the state at export. They may differ from the
  settings or cache entries present during an earlier request.
  When a log has several network contexts, use **Snapshot context** in DNS,
  Connections or Browser to inspect each context’s settings and cache separately.
  If only one context has data for a tab, the tab shows its original context
  number. Returning to a tab that supports your selection restores it.

When a lookup or connection summary is too large for the desktop preview,
the tab shows how many details it includes. Use the links beside that
count to search all recorded DNS, socket or TLS events. An isolated socket
marker with no result, endpoint or relationship remains available under
**Events** and **Sources**.

A hostname can come from the start of an operation or from a related source
such as a socket's connection job. If several names appear together, check the
individual records before attributing a failure to one of them.
Shared connections can serve several requests. An IP address alone does not
identify a hostname. Expand a lookup or connection and choose **Supporting events** for
the records behind the finding or **Full source history** for the whole source.

### Compare sources and narrow the event list

In **Events**, choose **Sources**, check two or more sources and choose **Compare**. If you
already have a source open, checking another includes both. You can also
Ctrl-click individual rows, Shift-click a range or press Ctrl+A in the
source list to select the currently loaded rows. Selections survive searches
and scrolling. Compare up to 50 sources at once. **Clear** removes the selection.

The comparison interleaves full source histories on one capture clock.
Events with equal timestamps stay in record order and untimed events come
last. In tracing exports, check the scope next to the ID to distinguish
sources that share an ID. Select a source name above the comparison to
follow that source alone, or open a related source from an expanded record.
Choose **Back to comparison** to resume where you left off. Changing the
checked sources starts a new selection and removes this return option.

When a clock offset is available, dates use your local time zone and show
the offset from UTC. Choose **UTC times** to correlate events with other logs.
Expand a record for the full date, time and original tick value.

Search by hostname, event name, source ID, request method or path, original
request ID or cookie reason. Combine terms with **Event type**, for example
`assets.example type:SOCKET is:error`. Quote a phrase to keep words together.
A leading minus excludes a term, as in `type:URL_REQUEST -is:error`.
Use `-"is:error"` to exclude the literal text instead.
In **Chronological**, terms must match the same event. In **Sources**,
different records on one source can satisfy different search terms.
For example, searching for `URL_REQUEST_START_JOB /checkout` highlights
the redirect step for `/checkout` regardless of term order. When the terms
identify different steps, the history highlights each matching step.

- `id:28,31` matches either ID. In tracing exports include any `0x` prefix.
  Check the process or scope when several sources reuse an ID.
- `type:URL_REQUEST,SOCKET` selects either source type. Try
  `type:URL_REQUEST EXCLUDE_SAMESITE` to find cookie exclusions.
- `is:active` finds sources whose opening operation has no recorded end.
  In partial logs, a missing end can also mean the recording stopped early.
- `sort:type`, `sort:desc` (destination), `sort:id` and `sort:active`
  supplement `sort:start`, `sort:records` and `sort:duration`.
  Prefix a sort with a minus to reverse it.

### Follow a request between Events and Traffic

A single `URL_REQUEST` can contain several redirect hops. Each imported hop
has its own Traffic entry. Choose the **Request** button for a hop to inspect its
timings, connection, cookies, redirects and early response hints. Recorded
milestones use elapsed time from that step's start. Shared setup may predate
the step. When a clock offset is available, the start appears in local time
with the UTC offset, or in UTC if you selected **UTC times**. **Show in
Traffic** reveals and selects that request in the list or Timeline and clears
Traffic filters. **Back to capture details** returns to the investigation.

In Traffic, select an imported request and choose **View NetLog events** or
**Details → Capture source → View request events**. Both open the specific
request and response step. Use the jumps to find recorded request headers,
response headers, cookie decisions or a final failure. Header jumps follow
the records used for the Traffic entry, including HTTP/2 and HTTP/3 sends.
After a retry, the jumps skip discarded headers and informational responses.
If the retry omitted the request headers, you can still find the earlier
attempt in the event list. A filter that hides the target also hides its jump.
**Previous step** and **Next step** follow a redirect chain, even when the URL
repeats.

**Include related activity** adds associated work such as DNS, sockets and
connection setup. **Shared** marks work associated with several requests.
Stream-specific events without a known request remain in the source history.
If TCP connection attempts overlap, Transmog shows the failed endpoint
only when the failure record identifies it.
**Entire capture** widens the search to the log. Outside request scope, an
event can link to several requests. Use **Show more requests** for more links.

If the log records an executable in `clientInfo.command_line`, Traffic can
show its basename as the NetLog exporter. The process filter and search use
the same name. With no usable executable, the browser product can identify
the exporter. This information describes the capture's origin. It supplies
no local PID or live process controls. The original log may include private
paths and arguments.

Removing a request from Traffic leaves its original events searchable by
original request ID while the log remains loaded. Undo restores its link.
Select **Include original JSON** to scan private parameters as well as the
displayed fields. This can take longer. **Original JSON** opens the JSON.
For events longer than the 32 KiB preview choose **Show full event** to page
through the remainder. See the [request investigation checks](netlog-investigation-plan.md)
for a worked example.

In **Details → Certificates**, inspect the certificate chain the server sent
and the verified path Chromium recorded. The log can also contain verification
errors or a count of client certificates without their contents.
[Chromium certificate events](https://chromium.googlesource.com/chromium/src/+/6eb6e4909a960030aa01b17ab3cca9987b5ceae2/net/log/net_log_event_type_list.h)

NetLog is import-only. To save the browser summary and observations for selected
requests, choose **Save copy… → TMCap** and enable **Include capture details**.
The on-screen summary prioritizes cookie decisions, redirects, Early Hints and
network failures. Saving includes retained observations for all selected requests
and also works when a log has no requests. Desktop TMCap copies preserve the selected capture details even for
large logs. Keep the original NetLog to search its events or inspect their JSON
again. **Clear all** hides the original events immediately, including in
separate capture windows. If **Undo** restores the requests, those windows
return to the previous search and source with the original JSON collapsed.
Logs with no requests can be reopened from the original file.

### Accepted files and recovery

Transmog reads NetLog JSON, Chromium tracing JSON with NetLog events in a
`traceEvents` array, and Chromium’s typed JSONL records (`constants`, `event`,
optional `polledData`, and `end`). It accepts UTF-8 byte order marks, Windows
line endings and blank lines. You can open a gzip-compressed NetLog or a ZIP
containing NetLogs directly. If the ZIP contains multiple recognized logs,
choose one by its full path in the archive.
[Chromium’s NetLog writer](https://chromium.googlesource.com/chromium/src/+/1793f994a9d0e0d2597375b6db8c8e9b0b7d190b/net/log/file_net_log_observer.cc)

Browser log imports have no fixed cap on file size, record size, decoded archive
size, or request count. Large imports can use substantial memory. Capture details
shows the constants, polled data and comments under **Original capture
information**. **Load more metadata** appears only when more text remains.
Very large values use pages to keep the reader responsive. For long addresses, open the URL
in Traffic and choose **Show full URL**. **Copy URL** copies the complete
address. For plain files, original events are read from their positions in the open source file.
Keep that file unchanged while inspecting it. Reopen it after an edit to
refresh the recorded events and request findings.

If a recording stopped in the JSON events array, after a partial JSONL record,
or before the JSONL end marker, the importer can recover earlier complete
events. The import result reports recovery. Other syntax errors fail the import.
The reader streams through auxiliary data such as system tracing output.

Transmog checks the first 4 KiB for file signatures or a recognized first
JSON key. A recognized extension can identify a file whose keys appear in
another order. ZIP files named `.saz` open with the SAZ importer.

### Interpreting missing or partial data

The importer uses the file’s constants to resolve event types and source
types. In tracing JSON, it follows links within their recorded scope. Event
times use the recorded clock. A followed HTTP redirect ends its request at
the recorded redirect time. A followed browser-local redirect also completes
its request step. Its details identify the browser action and leave the
network response unavailable. If records lack timestamps, file order preserves
the request and response sequence, and the missing times appear as unavailable.

Traffic labels a completed cache delivery **Cached** when Chromium recorded
successful cache reads and delivery without network headers. The HTTP status
can be unknown. A lookup by itself does not establish a hit. A recorded 304,
failure or cancellation keeps its own outcome. If the log ends mid-request,
the outcome can be unknown. A cached redirect can complete without a body
read. Transmog checks that the browser read the cached headers, followed the
redirect and started the matching destination job. Traffic shows **Cached**
and the response details identify the redirect.

The importer decodes Chromium’s tagged non-ASCII HTTP lines before reading
status codes and headers. Original events retain their recorded encoding.
Routine cache lookup misses and cancellation of an empty QUIC pool remain
in Events and are excluded from failure counts.

**Body not recorded** means the log omitted the payload. Filtered byte counts
can still be available. HEAD responses and HTTP 204, 205 and 304 responses
expect no body. After a 304, Chromium can log filtered bytes from the cached
copy. Those counts stay in the evidence and do not increase the network
response size.

A response body is available when Chromium logged the start of the request or
its response headers before the filtered response bytes and logged a successful
request end. An incomplete set of body bytes, a recorded failure, or a
cancellation leaves the body incomplete.
Encrypted socket bytes alone cannot reconstruct an HTTP body.

## Fixtures and references

The [browser fixtures](../crates/app/tests/fixtures/browser/README.md) include
sanitized HAR, NetLog JSON and typed JSONL captured from Chromium. The fixture
guide covers regeneration. To check the importer against those files, run the
following command from the repository root.

```powershell
python scripts/dev-env.py --run cargo test --locked -p transmog-app browser_produced_archives
```

See the [HAR 1.2 specification](https://w3c.github.io/web-performance/specs/HAR/Overview.html),
[Chromium’s capture instructions](https://www.chromium.org/for-testers/providing-network-details/)
and the [NetLog viewer](https://chromium.googlesource.com/catapult/+/master/netlog_viewer/).
