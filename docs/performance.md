# Performance harness

Transmog keeps deterministic microbenchmarks and process-level content and TLS
handshake benchmarks in source control. Their purpose is to expose large
regressions in lifecycle overhead, streaming latency, cancellation, and bounded
memory use. Results vary with hardware, scheduler load, and security software,
so observed numbers are artifacts, not permanent documentation or release
thresholds.

Run the harnesses from the Windows LLVM/Ninja environment on an otherwise idle
host:

```powershell
python scripts/dev-env.py --check
python scripts/dev-env.py --run cargo run --locked --release -p transmog-core --example hooks_benchmark
python scripts/dev-env.py --run cargo run --locked --release -p transmog-content --example content_benchmark
python ./scripts/benchmark-content.py
```

## Microbenchmarks

`hooks_benchmark` measures an empty lifecycle, no-op interceptor chains, a 4 KiB
streaming transform, and bounded observer delivery. It includes the same panic-
containment task boundary used in production.

`content_benchmark` measures the neutral coded fast path and decode-only and
decode/re-encode work for gzip, Brotli, deflate, and zstd at fixed input sizes.
The input is deterministic and remains inside production expansion limits.
Fixture construction and correctness checks are outside the timed region.

Investigate a material regression instead of compensating by increasing queues,
body limits, or timeouts. Codec tuning is a compatibility and resource-policy
decision, not merely a benchmark optimization.

## End-to-end content pipeline

`content_pipeline_benchmark` exercises request/body planning, incremental
decoding, a streaming decoded-byte interceptor, and either identity output or
restoration of the original coding. It reports integer nanoseconds, bytes per
second, encoded bytes consumed before first output, cancellation latency, and
active work-limit configuration as JSON.

The Python runner also compares baseline and sixteen-pipeline child-process
working sets, sampled every 5 ms by default. The incremental value subtracts the
fixture-bearing baseline. The default 512 MiB ceiling and one-second
cancellation deadline are correctness gates; peak working set is a portable
regression signal, not exact allocator accounting.

The ignored report is written to
`artifacts/performance/content-pipeline.json` and includes the source Git
revision, dirty-tree state, OS, architecture, workload dimensions, and sampling
configuration. Override output, interval, or ceiling through script parameters
rather than changing production limits.

The Rust harness and Python runner support Windows, Linux and macOS memory
sampling through their host APIs. Hosted performance coverage remains planned;
see [CI policy](../ci/README.md#additional-hosted-coverage).

## Isolated script callbacks

Build matching release artifacts before measuring the sandbox round trip:

```powershell
python scripts/dev-env.py --run cargo build --locked --release -p transmog-script-supervisor --example roundtrip-benchmark
python scripts/dev-env.py --run cargo build --locked --release -p transmog-script-host
./target/release/examples/roundtrip-benchmark.exe ./target/release/transmog-script-host.exe --stream-bytes=16384 --iterations=100
```

Use the platform's executable names outside Windows. Omitting `--stream-bytes`
measures a header callback; streaming accepts 1 byte to 1 MiB per invocation.
`--iterations` controls warmup and batch size. Results report median batch cost
and p95 invocation latency for five isolated processes; `--attached` includes an
idle debugger attachment. Payload copying and protocol serialization are part of
the measurement. This measures a no-op callback, not HTTP throughput or script
work; compare payload sizes on the same idle host when assessing callback overhead.

## Post-quantum TLS handshakes

```powershell
python ./scripts/benchmark-pqc.py --operations 500
```

The runner builds the release `pqc_benchmark` fixture and compares fresh TLS 1.3
handshakes across non-PQC, ML-DSA-44/65/87 and automatic credential selection,
each with X25519 or hybrid X25519MLKEM768 exchange. The fixture uses
the production context factories and validates the negotiated algorithms and
an application-byte round trip. Keys stay in memory and its root is used only
by the fixture's verifier.

Each case reports p50/p95 client handshake latency, first ClientHello record
size including its five-byte TLS record header, process CPU and peak resident
memory. Latency includes TLS certificate verification but excludes fixture
construction, TCP connect and application I/O. CPU and memory describe the
whole fixture process, including construction. Windows reports lifetime CPU;
Linux reports the last sampled CPU value; unsupported CPU measurements are
explicitly unavailable. Resident memory is sampled every 5 ms and can miss
short peaks. These are loopback TLS measurements, not browser page latency or
QUIC/H3 throughput.

The ignored report at `artifacts/performance/pqc-handshakes.json` records the
source revision, dirty-tree state, OS and architecture. Compare on an otherwise
idle host and retain the report with qualification evidence; do not turn one
machine's timings into a permanent performance threshold.

## TMCap capture benchmarks

Use the capture benchmark to compare compression, writer throughput, append
latency and file size. Keep results with the measured commit, workload and host
configuration in generated evidence. Results from earlier experimental layouts
are not a baseline for the current format.

### Run the capture benchmark

From the repository root, with Python 3.11 or newer:

```text
python scripts/dev-env.py --check
python scripts/benchmark-capture.py --mib 256 --repeats 3 --output artifacts/performance/compression.jsonl
python scripts/benchmark-capture.py --no-build --container --kinds text,binary,mixed --mib 256 --repeats 3 --output artifacts/performance/container.jsonl
python scripts/benchmark-capture.py --no-build --container --encrypted --kinds text,binary,mixed --mib 256 --repeats 3 --output artifacts/performance/encrypted.jsonl
```

The first invocation builds the release fixture. The driver constrains affinity
to one, two and four available CPUs and alternates worker counts across repeats.
It supports Windows process affinity and Linux `sched_setaffinity`; on other
platforms, run the `capture_compression_benchmark` executable directly. Its
`--sink null` option separates filesystem costs.

### Capture workloads and interpretation

- `text`: deterministic JSON-like content, with independent 128 KiB chunks.
- `binary`: pseudorandom incompressible chunks.
- `mixed`: 25% text and 75% binary bytes.
- `small`: independent 2 KiB text bodies for the isolated compression experiment.

Default mode measures adaptive zstd jobs, bounded channels and buffered output;
all jobs pass through a worker. `--container` measures the actual `CaptureWriter`,
including digests, metadata, indexing, integrity protection and sealing. One
worker means inline compression in container mode; larger counts allow its lazy
pool. Password derivation occurs before the timed interval.

Reports contain throughput, p95/p99 append or admission duration and file size.
Writes use the OS cache without fsync, so these are not sustained storage-media
measurements. CPU affinity limits parallelism but does not model an older CPU's
cache or memory bandwidth. Repeat on an idle host and with realistic concurrent
traffic before changing production defaults. More throughput does not guarantee
lower individual-request latency.

The production writer uses a lazy two-worker pool when at least two CPUs are
available. Initial probes, metadata, bypassed bodies and chunks smaller than 4 KiB
stay on the writer thread. Eight pending records preserve order and bound
speculation. See [native capture encoding](native-capture-format.md#compression-and-scheduling)
for policy and backpressure.

### File reads, copies and memory

```text
python scripts/dev-env.py --check
python scripts/benchmark-capture-io.py --repeats 5
```

The [file benchmark](../crates/proxy-capture/examples/capture_io_benchmark.rs)
uses temporary files, the normal writer and a fresh process per case. The
[driver](../scripts/benchmark-capture-io.py) prints medians and saves individual
runs in `artifacts/performance/capture-io.json`. Use `--no-build` to reuse the
release executable. Each indexed copy case runs plain and password-protected.

- Compare `aligned` with `fragmented` for the same 8 MiB body in 128 KiB and
  2 KiB pieces. Both repeat a deterministic pseudorandom 128 KiB buffer.
  `large` uses 128 MiB in 128 KiB pieces. `tiny` exercises 64 KiB compaction.
  `stream` stores one 8 MiB binary message.
- `writeMs` includes writer creation (`initMs`), appends and `sealMs`. This
  includes password derivation and any direct compaction. `openMs` includes
  unlocking the source. `indexMs` walks metadata and retains indexed frames.
- `copyMs` uses one indexed reader for the body's pieces and writes a new
  sealed capture. `scanMs` checks the copy sequentially against the original body
  digests after opening it. The `sequentialCopyMs` control reads the same source
  in file order through `read_next` and writes the same records. Both copy timers
  include destination initialization and sealing and exclude source opening.
  `copyReadBytes` excludes the earlier open and index walk. The sequential
  read counter includes opening the source. Counters measure bytes delivered by
  file reads, including repeated reads that may hit the OS cache.
- Separate `jsonl-small` and `jsonl-large` cases time streaming decode and
  JSONL conversion together for 8 and 128 MiB. `jsonlBytes` is the serialized
  output size. The null sink excludes destination storage costs and the
  additional validation pass used for stdout.
- `jsonl-sse-ids` converts 4,096 stream messages with a 16 KiB event ID
  per message. Each zero-padded ID appears twice. This exercises dictionary
  resets and references across 64 MiB of logical ID text without retaining
  an index of all the messages.
- `jsonl-headers` converts 16 response heads, each containing a 256 KiB
  pseudorandom binary field. It measures compact native header storage and
  JSONL byte-array output over 4 MiB of logical header values.
- `connections` records 4,096 samples with changing byte counts and one
  shared TLS connection. It times creation, a full read that checks the
  counters and TLS facts, and a separate JSONL conversion. Both read timers
  include opening the capture. The reader must see exactly one definition.
- `scan-raw` and `scan-compressed` each validate one 64 MiB binary stream
  message. The inputs are deterministic pseudorandom bytes and a repeated
  byte, respectively. Separate setup processes create both files so the
  measured working set excludes their creation. Here `scanMs` includes opening
  the file's reader and checking the seal. Use `--scan-only` for just these cases.
- `circular-disk` records 2,048 short exchanges in unlimited disk mode.
  `writeMs` includes recorder creation. `exportMs` covers writing and sealing
  a separate trace. `cleanupMs` measures dropping the recorder. The benchmark
  then reads the result and checks the record count, distinct exchanges and
  seal. `scratchFiles` counts visible directory entries before export. Some
  systems keep temporary files unnamed. Use `--circular-only` for this case.

The sampler checks process resident memory every 2 ms across the whole case,
including fixture buffers. It can miss short peaks. Missing samples are null.
These synthetic cases isolate container operations. Desktop workspace rows,
network traffic, redaction, concurrent observers, sync and final publication
are outside the measurement. A sequential copy only models file-order access.
Selection, merging and reordering can require indexed reads.

### TMCap to SAZ body export

```text
python scripts/dev-env.py --run cargo test --locked -p transmog-saz --release --lib measure_large_body_export -- --ignored --nocapture
```

The benchmark starts with one recovered exchange containing a 32 MiB request
and a 32 MiB response. It reports microseconds to produce an unencrypted
compatibility SAZ in memory and the final ZIP size. It then reopens the archive
and checks both body lengths outside the timed section. Repeated bytes make
the output small so that copying costs are easier to see. Source decoding,
file publication and actual network traffic are outside the measurement.

### Storage and lazy-read regressions

These deterministic tests check structural savings and read bounds, not fixed
machine-dependent timings:

```text
python scripts/dev-env.py --run cargo test --locked -p transmog-capture persistent_sse_ids_grow_once -- --nocapture
python scripts/dev-env.py --run cargo test --locked -p transmog-capture shared_connection_storage_comparison -- --nocapture
python scripts/dev-env.py --run cargo test --locked -p transmog-capture --release --lib large_trace_metadata_io_measurement -- --ignored --nocapture
```

They cover persistent SSE ID sharing, reused connection metadata, metadata-only
indexing and individual body reads. Related capture tests cover paired body
sharing, encrypted/plain checkpoints, compaction, malformed references and
circular eviction. Storage savings depend on reuse and workload; large bodies
can dominate metadata savings.

For a private local dataset, the opt-in `repack_local_records_and_measure_metadata_open`
test accepts `TMCAP_RECORDS` JSONL and a `TMCAP_REPACKED` destination. Keep private
captures and raw results out of source control.

## Browser capture scale

The [local Chromium load harness](load-testing.md) qualifies CLI and real desktop
capture with more than 2 GiB of payloads and 10,000 exchanges per target. It
includes retained traffic, native trace integrity, memory sampling and desktop
virtualization/save/clear checks using a synthetic loopback website.

## Chromium NetLog import

Close any running Transmog instance before benchmarking. Run the same synthetic
fixtures against two Windows desktop builds on an idle host. Supply the native
executable from each build and use a separate output file for each result. Omit
`--gate` when measuring a build that predates the full-capture event index.

```powershell
npm ci --prefix e2e/playwright
python scripts/benchmark-netlog.py --fixtures-only
python scripts/benchmark-netlog.py --executable target/release/transmog.exe --viewer --gate --output artifacts/performance/netlog-memory.json
python scripts/benchmark-netlog.py --executable target/release/transmog.exe --viewer --gate --storage temporary --output artifacts/performance/netlog-temporary.json
python scripts/benchmark-netlog.py --executable target/release/transmog.exe --viewer --cases trace-single-100k trace-single-1m --output artifacts/performance/netlog-chromium-trace.json
```

The fixed-footprint cases keep eight requests with either 100,000 or one million
events. Both the many-source and repeated-source cases put a known socket
failure just before the associated response near the end. Desktop imports use
memory. The benchmark can explicitly exercise temporary storage and pads those
fixtures to its 500 MB eligibility threshold with trailing JSON whitespace.
It verifies that each temporary-mode import uses NetLog storage files and saves
the measurements before reporting a build that did not use them.
Separate cases recover a 48 MiB body and retain
8,000 requests. The probe samples native private bytes and temporary disk usage,
then records post-import memory, WebView heap after collection, and initial,
rare-term, absent-term and scoped-search latency. It opens the late event from
search and from the associated request finding. The disk samples include temporary
record, body and index files, including intermediate runs used to order sources.

The `windows` measurements exercise the same virtual list as the desktop.
Check `samples` for seek latency, consecutive positions and mounted row
counts, `rangeMs` for changes of time range and `expandMs` for expansion
of repeated transfers in the large-body case. `heapBytes` records the
WebView heap. Compare native memory for these phases separately from import.
The first query builds an ordered list of record numbers in Rust. Seeking
reuses that order and projects at most 50 records per read. Each capture
keeps the current order and up to two older orders, dropping older ones
when their combined estimate with the current order exceeds 32 MiB.
A single large result can exceed that estimate. The viewer's retained memory
estimate includes the cached record numbers, search terms, grouping data and
request summaries. Clear releases these results even when Undo is available.

For the timeline, import pairs socket lifetimes and sorts the start and end
times separately. Zoom uses binary searches to find sockets already open at
the start of each column and scans only changes within the selection.

Plain imports keep 34 bytes of event metadata and reserve up to eight bytes
per record for source order, plus one byte per record for the substring prefilter.
Search projects candidate rows from the original bytes and checks the complete
substring. Compressed inputs also retain decoded records in memory mode.

Use `--cycles` for repeated import, search, preview and Clear in one workbench.
The benchmark samples memory during Clear and after Traffic is empty. Use
`--lifecycle` for cancellation and two simultaneously loaded captures.
Use `--viewer` to exercise file release when the capture viewer closes.
`--gate` checks accepted and indexed event counts, original records across the
capture, rare and absent search results, request and source filters, and
temporary-file release. It checks the proposed 32 MiB peak-memory delta for
the plain NetLog pairs. Compare the memory and temporary-file modes separately.

### Virtual history measurements

A Windows 11 WebView2 run using a local unoptimized desktop build and
memory storage measured four seeks per log, to the middle, beginning,
end and 37% of the result. Each sample reached the target and mounted
consecutive rows. Range timings measure three native interval queries. These use binary
search on the chronological index. Short source histories use the source
index and merge records by timestamp, with untimed events last.
Native memory here is peak private memory during navigation.

| Source layout | Events | Mounted rows | Seek (ms) | Range (ms) | WebView heap (MiB) | Native (MiB) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| One heavily used source | 100,000 | 22–29 | 33–36 | 4–8 | 9.26 | 33.6 |
| One heavily used source | 1,000,000 | 18–29 | 35–62 | 6–7 | 9.31 | 85.0 |
| Many sources | 100,000 | 22–29 | 34–43 | 5–6 | 9.25 | 55.6 |
| Many sources | 1,000,000 | 18–29 | 26–64 | 4–6 | 9.29 | 299.4 |

In the 48 MiB body fixture, 768 consecutive reads occupied one row.
Opening it took 875 ms. Group expansion reuses the query's order and
requests original records only around the current position.

The native source index grows with the number of distinct sources.
Import peaked at 83.9 MiB for one heavily used source and 306.9 MiB
for the million-event case with nearly one source per event. Deferring
empty socket summaries, sharing type names and allocating source details
on demand reduced the latter peak from 915.4 MiB on the same fixture. Both
debug runs exceeded the proposed 32 MiB growth target for import.
Use a release build to qualify changes against that target.

### Historical import comparison

The Windows 11 reference run below used the same fixture files with eight
retained requests and compared the bundled SQLite build with the Rust index.
All memory figures are peak native private MiB during import.

| Mode and source layout | SQLite, 100k → 1m | Rust index, 100k → 1m | Rust index growth |
| --- | ---: | ---: | ---: |
| Memory, many sources | 48.7 → 311.4 | 25.4 → 53.8 | 28.4 |
| Memory, one heavily used source | 45.5 → 271.4 | 25.8 → 54.1 | 28.3 |
| Temporary files, many sources | 34.8 → 35.3 | 22.3 → 22.0 | −0.3 |
| Temporary files, one heavily used source | 34.7 → 35.5 | 22.1 → 21.9 | −0.2 |

The million-event plain NetLog imports took 3.70–3.75 seconds and retained
about 50 MiB after import, down from 263–303 MiB. The WebView heap after
import was 7.2–7.3 MiB. The many-source temporary-file peak dropped from 348 MiB
to 174 MiB and released all temporary files when the viewer closed. On the
million-event fixtures, scanning original records without the prefilter took
about 1.5 seconds for rare and absent terms. With the prefilter, those queries
took 3–6 ms in memory and 4–12 ms with temporary files. Queries shorter than
three bytes still scan the applicable records. A follow-up measured 2.2–7.9 ms
for the first page filtered by request or source on the million-event fixtures.
In memory, the 48 MiB body case peaked at 96.3 MiB, down from 119.8 MiB, and
the 8,000-request case peaked at 100.7 MiB, down from 127.1 MiB. Both normal
import cases used zero temporary disk space.

After reserving the validated response length before decoding, the 48 MiB
body case peaked at 72.3 MiB. A separate 400 MiB response from a 534.9 MiB plain
log imported at a 423.0 MiB peak with eight requests and zero temporary disk use.

The Chromium `traceEvents` benchmark exercises track grouping and event phase
processing. With eight retained requests, peak native private memory was 33.8 MiB
for 100,000 events and 170.1 MiB for one million events. After the million-event
import, native private memory was 66.6 MiB. Both runs used zero temporary disk.

Four-cycle runs exercised import and search cancellation and two open captures
with overlapping source IDs. The temporary files returned to baseline when the
viewer closed with timed Undo pending. In the earlier 12-cycle memory run, the
phase covering Clear stabilized at 28.6 MiB of peak native private bytes by the
sixth cycle. The WebView heap after Clear stayed under 7.8 MiB.

## Portable archive composition

Build and run the synthetic local codec harness with the configured tools:

```powershell
python scripts/dev-env.py --run cargo build --release --locked -p transmog-portable --example package_codec
python scripts/benchmark-portable.py
```

The ignored `artifacts/case-transfer-performance.json` records ZIP creation and
wrapper pack/open/validation times, process CPU, sampled peak Windows working
set, and physical bytes/latency for mid-entry 64 KiB probes. It compares Stored ZIP
with whole-stream/member-boundary TMCap sampling against Deflate levels 1 and 6
with outer compression disabled. A protected mixed case reports password-derived
writer initialization separately. Native inputs are 32 MiB synthetic captures,
including an encrypted capture; other inputs are an encoded asset, 16 MiB text,
small configuration output, and both mixed member orders. No real traffic or
machine configuration is collected.

Stored members preserve random access; resetting compression at member boundaries
prevents incompressible captures from suppressing compression of later text.
See [package compression policy](portable-investigations.md#compression-and-performance-qualification).
Compare both member orders and account for fixed framing overhead on small files.
Measure ZIP creation separately from codec work. These synthetic codec results
do not establish desktop end-to-end performance, cold-storage latency or
cross-machine throughput. Keep measured sizes, timings and memory in run reports.

## Remaining coverage

A future transport benchmark should compare H1, H2, and H3 throughput,
time-to-first-byte, cancellation, and memory return for no interceptors, no-op
interceptors, bounded transforms, and saturated observers. The content and browser-scale harnesses do not establish those results.
