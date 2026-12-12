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

1. Choose **View capture details** after importing, or open **Files → Capture
   details** later.
2. Use **Recorded events** to search event and source details or request IDs.
   Select **Include original JSON** to also scan the original event text,
   including private parameters. This can take longer. Use **Show more
   requests** to see the next 32 links for a shared event. Choose **Show
   original event** to see its JSON. For events longer than the 32 KiB preview,
   choose **Show full event** and page through the JSON. In a lookup or connection summary,
   **View source events** searches the full history recorded for that source.
3. Open a related request to see its timings, connection and browser activity.
   Cookie decisions, redirects and early response hints appear on the request
   where they occurred. If you removed a request from Traffic, you can still
   find its events by original request ID. Undo restores the link.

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
again. **Clear all** hides the original events
immediately. Undo restores access when the request entries can be restored.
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
previews the original constants, polled data and comments. Choose **Show full
metadata** to read the remaining information. For long addresses, open the URL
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
