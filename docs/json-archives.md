# HAR and Chromium NetLog

Import a HAR or Chromium NetLog through Traffic → Files → Import traffic…, drag-and-drop, or a
desktop command-line file argument. Imported requests use the ordinary headers,
body inspector, timings, connection and source-metadata views. NetLog is
import-only; there is no NetLog exporter.

Certificate context uses the same Certificates viewer as live traffic. Chromium's
received PEM chain and nested verified path follow its
[certificate event schema](https://chromium.googlesource.com/chromium/src/+/6eb6e4909a960030aa01b17ab3cca9987b5ceae2/net/log/net_log_event_type_list.h).
Recorded browser verification, TLS errors and client-certificate counts remain
original evidence. A count does not supply missing client certificate DER.

HAR 1.x input preserves duplicate headers, HTTP versions, status text, page
context, original timings and available payloads. HAR response content is decoded
data, including base64 binary data; its original compression headers are retained
as evidence without decoding its payload twice. Missing text stays unavailable.
URL-encoded post parameters can be reconstructed; multipart parameters alone
cannot supply exact framing bytes. Save trace offers HAR 1.2 output. Required
HAR timings remain nonnegative and sum to the elapsed total; unavailable optional
timings use -1. Binary request bytes use `_transmogBodyBase64` because HAR has no
standard binary request-body encoding.

NetLog accepts a JSON document and Chromium's typed JSONL records
(`constants`, `event`, optional `polledData`, and `end`). The parser follows
[Chromium's writer](https://chromium.googlesource.com/chromium/src/+/1793f994a9d0e0d2597375b6db8c8e9b0b7d190b/net/log/file_net_log_observer.cc).
An interrupted capture can retain complete preceding events. The import receipt
reports recovery when a document ends during the events array or a JSONL file
has an incomplete tail or missing end marker. Other syntax errors reject the import.
UTF-8 BOMs, CRLF and blank lines are accepted.

Open gzip files and ZIP archives directly. An archive with one recognized browser
log opens immediately. When several logs are present, choose one by its full
path in the archive. Chromium tracing JSON with a `traceEvents` array can also
supply NetLog events. Source links respect their tracing scope and event times
use the recorded clock.

Open **View capture details** on the import receipt or **Files → Capture details**.
Name lookups, connections and TLS failures can appear even when the browser
recorded no HTTP requests. Use **Recorded events** to search or filter the local
event index. Open a related request to review its timing, connection details
and recorded browser activity. Use the original request ID to find events for a
request you've removed from Traffic. Undo restores its link. Cookie exclusions,
browser redirects and early response hints appear on the request hop where they
occurred. **Show original event** reveals the
retained JSON for that event. Search covers the first 100,000 recorded events.
Original JSON previews have a 32 KiB limit per event and a 16 MiB budget per
log. The event browser reports indexing limits and labels shortened previews.

**Save copy… → TMCap** with **Include capture details** preserves the browser
summary and associated request observations, including captures with zero
requests. Reopen the original browser log to search its events and inspect raw
records.

**Clear all** releases browser diagnostics from captures with zero requests.
Reopen the capture file to inspect those diagnostics again.

NetLog event/source IDs are resolved through the file's constants. Request heads,
response heads, redirect hops, errors and linked connection context are mapped
to existing Traffic views. A followed HTTP redirect uses the recorded redirect
time to end its own hop. Browser-generated redirects appear in the request's
browser activity. Timing details identify the recorded source clock and phase
durations. When a request's source has untimed records, the
importer uses their file order to retain the request and response sequence.
Missing times appear as unavailable. When all filtered response bytes and a successful
request end are logged, those decoded bytes are available for inspection.
Encrypted socket bytes are never reconstructed as HTTP payloads. Other bodies
and unrecorded measurements remain unavailable.

Detection checks the first 4 KiB for native and compressed formats, a first JSON
key of `log`, `constants` or `traceEvents`, or a typed `constants` record.
Recognized extensions also route files with reordered keys. ZIP input with
the `.saz` extension uses the SAZ importer.

`node scripts/generate-browser-archives.mjs` produces sanitized browser-generated
HAR and NetLog fixtures in `crates/app/tests/fixtures/browser`. It serves a local placeholder site and
uses the locked Playwright Chromium installation. The NetLog switches follow
[Chromium's capture instructions](https://www.chromium.org/for-testers/providing-network-details/).
The mapping follows the [official NetLog viewer](https://chromium.googlesource.com/catapult/+/master/netlog_viewer/).
HAR semantics follow the [HAR 1.2 specification](https://w3c.github.io/web-performance/specs/HAR/Overview.html).
Regression tests use placeholder hosts and values.

Run `python scripts/dev-env.py --run cargo test --locked -p transmog-app browser_produced_archives` to verify
real browser heads and response payloads with the tracked fixtures.

`node scripts/generate-browser-archives.mjs --jsonl` generates only the sanitized
Chromium JSONL fixture using `--net-log-file-format=ndjson`. The ordinary browser
archive regression checks all three formats.
