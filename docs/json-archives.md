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
  Select an event to inspect its fields. **Source history** opens that
  event in the history of its source. **Show together** beside a related
  source interleaves both histories by time and keeps the event expanded.
  You can add another related source from any expanded event in the list.
  Use **Back to events** to restore the search, page and expanded records.
  From a request, **Back to request events** restores that request's scope.

  Search by hostname, event
  name, source ID, request method or path, or original request ID and combine
  this with **Event type**. Choose **Sources** to group the results by
  source. A matching redirect step appears with its step ID.
  **Sort sources** orders all matching sources by observed duration, start
  time or record count before paging. Try `type:URL_REQUEST sort:duration` to
  find the longest requests first, or `-sort:duration` for shortest first.
  Missing times appear last in either direction.
  In a wide window, compare hostnames, results, start times, observed spans
  and record counts across sources. **Observed** measures the time between
  the first and last timestamps for a source, including idle time. A complete
  trace event supplies both timestamps in one record. If only one timestamp
  is available, the duration stays blank.
  Select a source to see what happened before and after a failure. Choose
  **Back to sources** to restore the full list. The time beside each event
  is measured from Chromium’s recorded creation time for that source.
  If that time is missing, the history uses the first observed event. Select
  an event to inspect its recorded fields or choose **Expand events** to
  inspect the whole page. **Final error** opens the record that established
  a network failure. **Back to source history** resumes your previous page.
  **Related activity** links to other sources.
  After following a link, choose **Back to previous source** to return to
  the page you were reading with the same events expanded. You can also
  return after opening the capture in a separate window.
- **Timeline** starts at the first observed timed event and ends at the last
  observation, including measured span ends. **View earlier events** shows
  earlier timestamps, requests already active at the start of recording and
  passive records from legacy logs. These records stay outside the chart.
  When a gap spans several intervals, **Select busiest period** selects the
  contiguous activity around the busiest column. **Zoom to selection** uses
  the event index to show the same activity series at finer resolution,
  including starts, bytes and failures.
  Saved summaries retain the original intervals. **Full capture** restores
  the original range. Drag across the chart in either direction to select
  a range. Escape cancels a drag. You can also click a column or use the
  arrow keys and hold Shift to extend the selection. **Range** shows live
  subtotals for each row. Each row has its own scale. **View events in range**
  opens the timed records in chronological order, including the start of
  the first column and excluding the end of the last. A complete trace
  event counts once at its start. Choose **Adjust range** to return to
  the active end of the selection or **Sources** to find the matching
  sources and open their full histories.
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
  Review the socket and stream pools, HTTP/2 or QUIC sessions when
  Chromium included those snapshots. A session ID links to the recorded source
  when available.
- **Browser** shows the recorded browser, extensions and proxy settings.
  Browser snapshots describe the state at export. They may differ from the
  settings or cache entries present during an earlier request.
  When a log has several network contexts, use **Snapshot context** in DNS,
  Connections or Browser to inspect each context’s settings and cache separately.
  If only one context has data for a tab, the tab shows its original context
  number. Returning to a tab that supports your selection restores it.

A hostname can come from the start of an operation or from a related source
such as a socket's connection job. If several names appear together, check the
individual records before attributing a failure to one of them.
Shared connections can serve several requests. An IP address alone does not
identify a hostname. Expand a lookup or connection and choose **Supporting events** for
the records behind the finding or **Full source history** for the whole source.

### Compare sources and narrow the event list

In **Events**, choose **Sources**, check two or more sources and choose **Compare**. If you
already have a source open, checking another includes both. You can also
Ctrl-click individual rows, Shift-click a range on the page or press Ctrl+A
in the source list to select that page. Selections survive searches and
paging. Compare up to 50 sources at once. **Clear** removes the selection.

The comparison interleaves full source histories on one capture clock.
Events with equal timestamps stay in record order and untimed events come
last. In tracing exports, check the scope next to the ID to distinguish
sources that share an ID. Select a source name above the comparison to
follow that source alone, or open a related source from an expanded record.
Choose **Back to comparison** to resume on the same page. Changing the
checked sources starts a new selection and removes this return option.

When a clock offset is available, dates use your local time zone and show
the offset from UTC. Choose **UTC times** to correlate events with other logs.
Expand a record for the full date, time and original tick value.

Combine a plain text search with exact filters, for example
`assets.example type:SOCKET is:error`. Use `id:28,31` to select specific
source IDs or `type:URL_REQUEST,SOCKET` for either source type. The
**Event type** menu also applies. In **Sources**, a matching event brings
the entire source into view. In a tracing export, use the original ID
as displayed, including any `0x` prefix. If processes reuse an ID, the
filter finds all matching sources. Use the process or scope beside each
ID to follow the right one.

### Follow a request between Events and Traffic

A single `URL_REQUEST` can contain several redirect hops. Each imported hop
has its own Traffic entry. Choose the **Request** button for a hop to inspect its
timings, connection, cookies, redirects and early response hints. Recorded
milestones use elapsed time from that step's start. Shared setup may predate
the step. When a clock offset is available, the start appears in local time
with the UTC offset, or in UTC if you selected **UTC times**. **Show in
Traffic** reveals and selects that request in the list or Timeline and clears
Traffic filters. **Back to capture details** returns to the investigation.
In Traffic, select an imported request and choose **View NetLog events** to see
its events and associated network activity. You can also use **Details →
Capture source → View request events**. An event can have no associated HTTP
request, or several. Use **Show more requests** to see additional links.

Removing a request from Traffic leaves its original events searchable by
original request ID while the log remains loaded. Undo restores its link.
Select **Include original JSON** to scan private parameters as well as the
displayed fields. This can take longer. **Original JSON** opens the JSON.
For events longer than the 32 KiB preview choose **Show full event** to page
through the remainder.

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
