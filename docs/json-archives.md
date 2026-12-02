# HAR and Chromium NetLog

Choose **Traffic → Files → Import traffic…**, drop the file onto the Traffic
list, or pass its path to the desktop executable. Select a request to inspect
its headers, body, timings and connection details.

## HAR import and export

HAR (HTTP Archive) files preserve duplicate headers, HTTP versions, status
text, page information, timings and any recorded payloads. Transmog accepts
HAR 1.x. Choose **Files → Save copy…** and select HAR to export HAR 1.2.

HAR stores decoded response content, sometimes as base64. Transmog keeps the
original compression headers and displays the body as supplied. If the file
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
2. Use **Recorded events** to search the first 100,000 events. Choose **Show
   original event** to see the retained JSON. Previews are limited to 32 KiB
   per event and 16 MiB per log. The viewer labels shortened previews.
3. Open a related request to see its timings, connection and browser activity.
   Cookie exclusions, redirects and early response hints appear on the request
   where they occurred. If you removed a request from Traffic, you can still
   find its events by original request ID. Undo restores the link.

In **Details → Certificates**, inspect the certificate chain the server sent
and the verified path Chromium recorded. The log can also contain verification
errors or a count of client certificates without their contents.
[Chromium certificate events](https://chromium.googlesource.com/chromium/src/+/6eb6e4909a960030aa01b17ab3cca9987b5ceae2/net/log/net_log_event_type_list.h)

NetLog is import-only. To save the browser summary and observations for selected
requests, choose **Save copy… → TMCap** and enable **Include capture details**.
This also works when a log has no requests. Keep the original NetLog to search
its events or inspect their JSON again. **Clear all** releases the diagnostics
for a log with no requests.

### Accepted files and recovery

Transmog reads NetLog JSON, Chromium tracing JSON with NetLog events in a
`traceEvents` array, and Chromium’s typed JSONL records (`constants`, `event`,
optional `polledData`, and `end`). It accepts UTF-8 byte order marks, Windows
line endings and blank lines. You can open a gzip-compressed NetLog or a ZIP
containing NetLogs directly. If the ZIP contains multiple recognized logs,
choose one by its full path in the archive.
[Chromium’s NetLog writer](https://chromium.googlesource.com/chromium/src/+/1793f994a9d0e0d2597375b6db8c8e9b0b7d190b/net/log/file_net_log_observer.cc)

If a recording stopped in the JSON events array, after a partial JSONL record,
or before the JSONL end marker, the importer can recover earlier complete
events. The import result reports recovery. Other syntax errors fail the import.

Transmog checks the first 4 KiB for file signatures or a recognized first
JSON key. A recognized extension can identify a file whose keys appear in
another order. ZIP files named `.saz` open with the SAZ importer.

### Interpreting missing or partial data

The importer uses the file’s constants to resolve event types and source
types. In tracing JSON, it follows links within their recorded scope. Event
times use the recorded clock. A followed HTTP redirect ends its request at
the recorded redirect time. If records lack timestamps, file order preserves
the request and response sequence, and the missing times appear as unavailable.

A response body is available when Chromium logged all its filtered response
bytes and a successful request end. Encrypted socket bytes alone cannot
reconstruct an HTTP body.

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
