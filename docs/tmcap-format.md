# TMCap format specification

For opening, sharing or recovering a trace, start with
[Working with TMCap traces](native-capture-format.md). This reference describes
the bytes written by [Transmog](../crates/proxy-capture/src/lib.rs). The format
is experimental. Header version `1` and record revision `1` identify the current
layout but do not guarantee compatibility with earlier experiments.

## How to read a file

1. Read the [file header](#file-envelope), check the document type and verify
   the block size. A [portable archive](#portable-archive-payload) uses a
   different layout after the header.
2. For a capture, [find the last usable checkpoint](#checkpoint-locators-and-crash-recovery).
   Its footer tells you which records belong to the file.
3. Follow the [index](#index-objects-and-footer) in record order. Each entry
   contains a record and, if needed, a pointer to body or message data.
4. Read [body objects](#packed-objects-and-body-chunks) on demand. For full
   validation, check every referenced object and the final seal. Opening the
   index alone leaves unread bodies unchecked.

### Worked example

[`source-a.tmcap`](../verification/fixtures/portable/seeds/source-a.tmcap)
is a 3,916-byte unencrypted capture. All positions below start at zero.

| File offset | What to read |
| ---: | --- |
| 0 | Magic, length, 267 bytes of header JSON, a 4-byte block size and two 256-byte checkpoint slots. |
| 796 | First 1,024-byte block. Each block also has a 16-byte checksum, so blocks start 1,040 bytes apart. |
| 2,876 | Footer in block 2. It lists 16 records in a single index page starting at offset 915. |
| 915 | Read 905 bytes here and 294 more at 1,841, skipping the checksum and the next block header. Skip the 10-byte object header and decompress the remaining 1,189 bytes with zstd to get 4,088 bytes of index JSON. |
| 832 | Record 6 points here. Skip its 10-byte object header to read `prefix`. The recorder observed 100 bytes and retained six. |
| 848 | Record 11 points here. Its 57 content bytes include a 4-byte length, the 8 bytes `value=42` and 45 bytes of server-sent event text. |

Record 15 is a seal with `record_count: 15`. The footer includes the seal in
its count. The seal excludes itself. The partial response in record 6 is valid.

Run `capture inspect` on the sample to check your results. It reports
`RECORDS=16`, `EXCHANGES=3`, `LOSS_MARKERS=1` and `RETAINED_BODY_BYTES=27`.
The 27 bytes are 21 from record 2 and six from record 6. The count excludes
stream messages. See [CLI commands](native-capture-format.md#check-or-recover-a-recording).

## File envelope

Binary integers are unsigned and little-endian unless marked `BE`.
`LE32` means four bytes, least significant byte first. File
offsets are absolute unless stated otherwise. JSON is UTF-8. Read JSON
integers exactly, including 128-bit exchange IDs and nanosecond timestamps.
Converting them through a floating-point number can merge distinct IDs.

| In file order | Bytes | Value |
| --- | ---: | --- |
| Magic | 9 | ASCII `TMCAP001` followed by a zero byte |
| Header length | 4 | `H`, from 1 through 4,096 |
| Public header | `H` | JSON with the fields below |
| Block size proof | 4 or 20 | `LE32(B)`, encrypted and tagged if a password is set |
| Checkpoint slots A and B | 512 | Captures only, 256 bytes each |
| Blocks | `B + 16` each | `B` bytes of content plus a checksum or authentication tag |

`B` is 1,024 or 16,384 for captures and 16,384 for portable archives. For
plain files, the proof must match `block_size`. For encrypted files, decrypt
and verify the proof before using `B`. The first block starts at
`13 + H + proof_bytes` plus 512 for captures. Add `i × (B + 16)` for block `i`.

All header fields are required. Reject extra fields, unsupported values and
a document type other than the one requested. The salt and nonce prefix are
JSON arrays of byte values.

| Field | Plain | Password protected |
| --- | --- | --- |
| `version` | `1` | `1` |
| `document_kind` | `"capture"` or `"portable-archive"` | Same choices |
| `layout` | `"indexed-blocks"` | `"indexed-blocks"` |
| `block_size` | `B` | `0` |
| `compression` | `"zstd"` | `"zstd"` |
| `cipher` | `"none"` | `"aes-256-gcm"` |
| `kdf` | `"none"` | `"argon2id"` |
| `salt` | 16 random bytes | 16 random bytes |
| `nonce_prefix` | 4 random bytes | 4 random bytes |
| `memory_kib` | `0` | `65536` |
| `iterations` | `0` | `3` |
| `lanes` | `0` | `1` |

## Encryption and integrity

[`encoding.rs`](../crates/proxy-capture/src/encoding.rs) uses the exact `H`
bytes of stored JSON as `header`. Exclude the magic and length. Parsing and
rewriting the JSON can change the bytes and invalidate every check.

`||` joins byte strings. `LE64` and `BE64` encode eight bytes in little-endian
and big-endian order. Quoted labels are ASCII. `AAD` is additional data
covered by the check. `GCM(key, nonce, data, aad)` means AES-256-GCM with
a 12-byte nonce and the full 16-byte tag appended to the ciphertext.

```text
AAD(n, label) = header || LE64(n) || label
Nonce(n)      = nonce_prefix || BE64(n)
block_aad     = AAD(i, "TMCap block")
```

**Plain files.** Append the first 16 bytes of `SHA256(block_aad || block)`
to each plaintext block. Anyone able to rewrite the file can recompute this
checksum.

**Encrypted files.** Use the nonempty UTF-8 password without normalization.
Derive 32 bytes `M` with Argon2id version `0x13`, the header salt and the exact
costs above, with no secret or associated data. HKDF below uses SHA-256,
extract then expand, and returns 32 bytes.

```text
proof       = GCM(M, Nonce(0), LE32(B), AAD(0, empty))
epoch       = floor(i / 65536)
info        = "TMCap block epoch" || 0x00 || LE64(epoch)
key         = HKDF(input=M, salt=SHA256(header), info=info)
stored      = GCM(key, Nonce(i mod 65536), block, block_aad)
```

Verify every tag before parsing or decompressing its plaintext. Use a fresh
salt and nonce prefix for every file, including compact replacements. Never
encrypt different contents with a reused key and nonce. Writers append blocks,
stop after a failed write and do not resume an existing file.

The public header and total length remain visible. A password protects file
contents but cannot establish who recorded them or detect replacement with
an older valid checkpoint. See [AES-GCM](https://csrc.nist.gov/pubs/sp/800/38/d/final),
[HKDF](https://www.rfc-editor.org/rfc/rfc5869) and
[Argon2](https://www.rfc-editor.org/rfc/rfc9106).

## Block plaintext

Only **capture** blocks use this five-byte header. Check the whole block,
including padding, before interpreting it.

| Offset | Bytes | Field |
| ---: | ---: | --- |
| 0 | 1 | Kind `0` for data or `3` for a footer |
| 1 | 4 | Used payload length `U`, at most `B − 5` |
| 5 | `U` | Payload |
| `5 + U` | Remainder | Padding, written as zeros and ignored on read |

## Checkpoint locators and crash recovery

A checkpoint commits all records through a footer. Both locator slots are
reserved in every capture, but writers can leave both empty. A populated
slot points to a footer that may be far from the end of an interrupted file.

1. Try the last complete block, even if a partial block follows it.
2. Try valid locator targets, newest generation first. Ignore targets outside
   the complete blocks.
3. Search backward through up to 1,023 blocks immediately before the block
   from step 1. Without a valid locator the reader cannot find a footer
   outside this 1,024-block window.

Skip candidates with a failed block check or a non-footer kind. Stop on
a read or seek error, an impossible payload length in a verified block, or a
malformed footer or index. Falling back after those errors could hide damage.
Without a usable footer there is no recoverable capture.

The selected footer ends the committed data. Report any bytes after an
unsealed checkpoint as an uncommitted tail. Reject any bytes after a sealed
footer. An unsealed file can end exactly at a checkpoint.

### Locator bytes

Each populated slot holds a 16-byte salt, 224 bytes of plain or encrypted
data and a 16-byte checksum or tag. Slot A is 0 and B is 1. Ignore all-zero
slots, failed checks and generation zero. When locator updates are enabled,
the writer flushes the data, index and footer, then updates slot
`generation mod 2`, starting with generation 1 in B.

```text
plain = LE64(generation) || LE64(footer_block) || zeros[208]
aad   = AAD(slot, "TMCap checkpoint locator")
key   = HKDF(input=M, salt=slot_salt, info="TMCap checkpoint locator key")
```

For encryption, store `slot_salt || GCM(key, zeros[12], plain, aad)`. Generate
a new salt even on retry. For plain files, store `slot_salt || plain` followed
by the first 16 bytes of `SHA256(aad || slot_salt || plain)`.

## Packed objects and body chunks

Data blocks hold objects back to back. Start at the absolute file offset in
the index. If an object continues into another block, the current payload must
be full. Skip its 16-byte tag or checksum and the next block's five-byte header.
Continue at the start of the next data payload. Never cross a footer.

| Object offset | Bytes | Field |
| ---: | ---: | --- |
| 0 | 1 | Kind `0` body or stream content, `1` record page (leaf), `2` index branch |
| 1 | 1 | Encoding `0` raw, `1` zstd, `2` zstd with an earlier HTTP chunk as a dictionary |
| 2 | 4 | Expanded length |
| 6 | 4 | Encoded length `E` |
| 10 | `E` | Encoded bytes |

The referenced size must equal `10 + E`. Exclude block headers and tags.
Check the kind, sizes and bounds before decoding, then verify the exact
expanded length. For body objects, match the expanded length against the
index and verify SHA-256 of the expanded bytes.

The writer splits HTTP data into chunks of at most 128 KiB. Client and server
records for the same exchange may point to the same bytes. With encoding `2`,
first read and verify the referenced dictionary. It must be an earlier,
independent object using encoding `0` or `1`, with 1 to 131,072 expanded bytes.
Only HTTP bodies may use dictionaries. Require a dictionary reference exactly
when the encoding is `2`.

## Index objects and footer

A **footer** occupies its own block. Its used payload starts with one encoding
byte (`0` raw or `1` zstd) and a four-byte expanded length, followed by the
encoded JSON. The expanded JSON is at most 64 KiB. Unlike an index object, the
footer has no ten-byte object header.

These are field descriptions for JSON objects. `?` marks an optional field.
`BodyIndex.digest` is an array of 32 byte values.

```text
Footer    = { roots:[Node…], count:u64, sealed:bool, block:u64 }
Node      = { offset:u64, bytes:u32, first:u64, count:u64, level:u8 }
Entry     = { index:u64, stored:Record, body?:BodyRef }
BodyRef   = { offset:u64, dictionary?:BaseRef }
BaseRef   = { offset:u64, descriptor:BodyIndex }
BodyIndex = { frame_bytes:u64, bytes:unsigned, digest:[u8 × 32] }
Record    = { revision:1, sequence:u64, exchange_id:u128, kind:string,
              payload:JSON, body_index?:BodyIndex, stream_id?:u64 }
```

A node points to an object. A **branch** expands to an array of nodes.
A **leaf** expands to an array of entries. `Node.bytes` and
`BodyIndex.frame_bytes` include the object header. `BodyIndex.bytes` counts
only expanded content. `Entry.body` gives the location and `Record.body_index`
describes the content. Both must be present or both absent.

### Checks while walking the index

- `Footer.block` must equal the footer's block number. Roots cover exactly
  `[0, count)`. Each node covers `count` consecutive records starting at
  `first`. Node counts are positive. Check all arithmetic for overflow.
- Children cover the parent in order without gaps or overlaps. Each branch
  has at most 32 children, one level lower. Levels run from 0 (leaf) to 15.
  Each leaf has at most 4,096 entries. Check every `index` and count.
- Sibling objects appear in order without overlap. Roots end before the footer,
  children before their parent, bodies before their leaf and dictionaries
  before their dependent body. Shared body references may overlap.
- Reject unknown fields in the footer, nodes, entries, body references and
  body descriptors. Reject unsupported record revisions.
- The final indexed record of a sealed capture must be its only `seal`.
  Its `record_count` equals its zero-based index. Unsealed checkpoints cannot
  contain a seal.

## HTTP records and saved copies

`index` is the zero-based record number. `sequence` can repeat when the
writer splits a body or starts another exchange. `exchange_id` groups related
events. The desktop expects zero for file-wide records and a nonzero ID for
an exchange. `loss` can have either scope. The capture library preserves
unknown record kinds as JSON. The desktop may ignore unknown extensions.

| Record kind | What the payload records |
| --- | --- |
| `exchange-started` | `client_addr`, `client_identity`, `listener_addr`, original `authority` and `started_unix_nanos` |
| `request-head` | `boundary`, `method`, `target` and ordered `headers` |
| `response-head` | `boundary`, HTTP `status` (100–999) and ordered `headers` |
| `body-segment` | `boundary`, observed `byte_count`, `bytes: null` and `truncated`. Only the object reference tells you whether a sample was saved. |
| `trailers` | `boundary` and ordered `headers` after the body |
| `route-selected` / `route-attempt` | `policy_id` and `reason` / `protocol` and `outcome` |
| `loss` | `first_missing_sequence`, `count` and `reason` |
| `completed` / `failed` | `null` for completion, or `category` and `message` for failure |
| `hook-initialization-skipped` | `name` and `message` |
| `seal` | `record_count`, with both `sequence` and `exchange_id` zero |

Request boundaries are `client-request` and `upstream-request`. Response
boundaries are `upstream-response` and `client-response`. Keep each separate.
For a request target of `*` the writer stores the scheme and authority with
the suffix `/#transmog-asterisk-target`.

Headers preserve order and duplicates. An ordinary list uses byte arrays for
`name` and `value`, with optional `original_value_bytes`. The
[compact form](../crates/proxy-capture/src/header_encoding.rs) wraps a list
in `{"base64":[…]}` and uses Base64 strings and `originalValueBytes`. A null
value means redacted. An empty value means present but empty.

### Deciding whether a body is complete

A segment retains at most `byte_count` bytes, starting at the beginning of
that segment. A retained empty sample has `body_index.bytes = 0` and still
has an object header. An absent `body_index` means no sample was retained.
In a JSONL export those cases appear as `bytes: []` and `bytes: null`,
respectively. Sum observed bytes separately from saved bytes. Stop the
readable prefix at the first omission or lost event, even if later segments
contain data.

The desktop uses these additional records when reopening a file.

| Record | How to interpret it |
| --- | --- |
| `message-admission` | Version 1. `clientBodyLength` gives the exact incoming size when known. `upstreamResponseEndedAtHeaders` records whether the upstream response ended with its headers. Admission can precede the request head. |
| `body-completed` | The named `boundary` finished. Later data for it is invalid. A later exchange failure does not undo body completion. |
| `body-representation` | Optional, at most once per boundary. `observedBytes` describes the original transfer. `retainedBytes`, `complete`, `mediaType`, `charset` and `contentCodings` describe the saved copy. Decoding or editing can change its size. |

Missing bytes, a `truncated` segment or an exchange-level loss record make
a body incomplete. With `body-representation`, require `complete: true`
and a saved byte count equal to `retainedBytes`, even if the original
headers describe a different length.

For an original body, successful exchange completion, an explicit body end
or HTTP framing can establish completion. Apply these checks first.

- A raw client request must agree with a known `clientBodyLength`.
- For responses to HEAD, 2xx responses to CONNECT and statuses 1xx, 204, 205
  and 304, ignore `Content-Length`. Use the method on the same side of the
  proxy. The head proves completion only if no entity bytes were observed.
- Otherwise, `Transfer-Encoding` overrides `Content-Length`. Without transfer
  encoding, each visible `Content-Length` must be decimal digits with only
  optional surrounding spaces or tabs and match the observed count.

### Request order and source numbers

`request-order` is optional. For example, `{"version":1,"ordinal":"42"}`
records a positive decimal `u64` string of at most 20 digits. The desktop
rejects malformed or repeated order records within one exchange. If an ordinal
is missing or shared by two exchanges, the desktop orders all exchanges by
first appearance in the file. Otherwise it sorts by ordinal. It assigns fresh
workspace numbers either way.

`entry-provenance.source.originalNumber` can preserve a source number, including
zero. Version 1 requires a decimal `u64` string in `value` (at most 20 digits)
and a `provenance` description of 1–256 UTF-8 bytes. Never infer a number from
an opaque source ID. `trace-source` and `trace-metadata` carry file-wide context.

## Application stream records

WebSocket and server-sent event (SSE) records can follow HTTP completion.
[Stream fields](../crates/proxy-core/src/stream.rs) use camelCase.

- `stream-state` records `protocol` (`web-socket` or `sse`), `status`,
  `atMillis` (Unix milliseconds, zero if unknown) and optional `reason`.
  Status is `connecting`, `open`, `closing`, `closed`, `failed`, `interrupted`
  or `unknown`. An open stream was active when observed.
- `stream-message` records `atMillis`, `sender`, `kind`, `byteCount`, `payload`,
  `truncated`, `compressed`, `event`, `eventId`, `retry`, `raw` and `closeCode`.
  `byteCount` is the original decoded message length. Retained payload bytes
  cannot exceed it. `compressed` refers to WebSocket compression.
- `stream-summary` in saved copies gives `observed` and `evicted` counts,
  `clientBytes`, `serverBytes`, `openedAt` (first observation), `establishedAt`,
  `lastActivity`, `endedAt`, `observedUntil` and `elapsedMillis` when known.

For indexed messages the JSON has `payload: []` and `raw: null`. The content
object holds `LE32(payload_length)`, the payload and optional UTF-8 SSE text
with LF line endings. No trailing text means absent `raw`. The special length
`0xffffffff` means present but empty `raw`, with all remaining bytes forming
the payload. `body_index` covers the whole object content, including the
four-byte prefix and text. Stream content uses raw or zstd encoding.

### Repeated SSE IDs

`Record.stream_id` points to the **record index** defining an event ID. The
defining message points to itself and sets `eventId` to a string, including
`""` for a reset. Later references point backward and set `eventId` to null.
Reject missing, conflicting, forward or non-message references.

Keep one [ID table](../crates/proxy-capture/src/stream_ids.rs) across exchanges,
pages and checkpoints. Charge each definition 64 bytes plus its UTF-8 length.
Clear the table **before** inserting a definition that would exceed 8 MiB.
A larger single definition occupies the table alone. Only current definitions
can be referenced. Earlier messages retain their resolved IDs.

### Recorded rule effects

`hook-effect` records `hook_id`, `hook_name`, `phase`, `action`, `changed`,
`chain_position` and `effect_sequence`. It can include `header_edit`,
`body_edit`, `script_report` and `response_snapshot`. A snapshot's `status`,
`bodyBytes`, `sha256` and `contentCodings` identify the response the rule
selected. The length and hash cover the encoded body without HTTP transfer
framing. Compare with `client-response` to see what the proxy recorded after edits.

## Shared connection context

A `performance` payload contains `points`, `transports`, `protocols` and `work`.
Each transport sample refers to earlier connection facts by `context`, a
lowercase SHA-256 hex string. Store the facts once and keep changing
measurements on each sample.

| Record | Fields and rules |
| --- | --- |
| `public-certificate` | File-wide `{sha256, der}`. The lowercase hex digest covers the exact DER bytes. They must decode and re-encode as one X.509 certificate with no trailing bytes. |
| `connection-context` | `{sha256, context}` with sequence and exchange ID zero. No body. Changed facts require a new definition even with the same connection ID. |
| `context` object | `leg`, `connectionId`, `outcome`, `tunnelDestination`, `peer`, `local`, `tlsVersion`, `tlsResumed`, `cipher`, `alpn` and `tls` |
| Transport sample | `context`, `sampledOffsetMicros`, `shared`, `setupTimings`, `dnsMicros`, `tcpMicros`, `tlsMicros`, `bytesRead`, `bytesWritten`, `tcp`, `tcpSampledOffsetMicros`, `socketIo` and `quic` |

To compute a connection digest, parse the [typed context](../crates/proxy-capture/src/connections.rs)
and serialize it using the [TLS field rules](../crates/proxy-core/src/tls_evidence.rs).
Keep null context fields and default empty TLS `details`. Omit certificate
`der`, empty `recordedFields` and optional fields marked to be skipped when
absent. Sort object keys recursively by UTF-8 bytes and preserve array order.
Hash compact UTF-8 JSON with decimal integers, no whitespace, standard short
escapes for quotes, backslashes and controls, lowercase `\u00xx` for remaining
controls and unescaped Unicode and slashes.

Reject unknown definition, context or sample fields, incorrect digests and
missing or forward connection references. Identical definitions can repeat.
TLS chains refer to certificates by digest and may include recorded properties.
If certificate bytes arrive later, they become available to subsequent samples.
Never store private keys or TLS session secrets in certificate records.

## Incident marker extension

A file-wide `incident-marker` has sequence and exchange ID zero and no body.
Version 1 stores `version`, `id`, `runId`, `unixMillis`, optional `offsetMillis`,
`origin` (`cli`, `desktop` or `analyst`), `creationKind` (`user-mark` or
`later-annotation`) and a plain `note` of at most 2,048 UTF-8 bytes. IDs use
32 lowercase hex characters. Timestamps cannot exceed the end of year 9999 UTC.
Each source accepts up to 256 unique markers.
Match its `captureRunId` when present. See [validation rules](../crates/proxy-capture/src/support.rs).

`trace-metadata.supportCapture` stores the profile, digest and settings.
Merged copies keep `context.incidentMarkers` with their original source.
`context.markerReview` version 1 stores `editedMarkerIds` and optional `links`.
A link pairs a `markerId` with a source-local `anchorId` matching an entry's
`markerAnchor`, plus `boundary` and `timeBasis`. Excluding that entry leaves the
link unavailable. The boundary is `request` or `response`. The time basis is
`request-start` or `response-headers`. Review copies keep current text and
original timing, without edit history. See [support captures](support-capture-profiles.md).

## Portable archive payload

`document_kind: "portable-archive"` wraps a ZIP for a
[case or rules package](portable-investigations.md#package-and-working-copy-decisions)
(`.tmcase.tmcap` or `.tmrules.tmcap`). The ZIP uses the Stored method for
each member. TMCap compresses the ZIP bytes and optionally encrypts them.
Archive blocks use the same protection as capture blocks, with 16,384 bytes
of plaintext. The outer archive has no checkpoint slots, five-byte capture
block headers, HTTP records or seal record.

1. **Data.** Split the ZIP into chunks of 1–131,072 bytes. Store each raw or as
   an independent zstd frame. Concatenate encoded bytes across blocks. A member
   boundary can end a chunk without forcing a new block.
2. **Index.** Start on a new block with `LE32(json_length)`, up to 4,096 bytes
   of descriptor JSON and one 32-byte entry per chunk. `mediaType` is
   `application/vnd.transmog.case+zip` or `application/vnd.transmog.rules+zip`.
   `bytes` is the ZIP length as a `u64` and `sha256` is its lowercase hex digest.
3. **Completion.** The last block contains ASCII `TMARCH01`,
   `LE64(index_bytes)`, `LE64(encoded_data_bytes)` and zeros to the end.

| Entry offset | Field |
| ---: | --- |
| 0 | `LE64` offset in the original ZIP file, including its headers |
| 8 | `LE64` offset in the concatenated encoded data |
| 16 | `LE32` expanded length, 1–131,072 |
| 20 | `LE32` stored length, 1–131,072 |
| 24 | Encoding byte, `0` raw or `1` zstd |
| 25 | Seven zero bytes |

Both offset sequences start at zero and must be contiguous. The expanded
lengths must sum to `bytes` and the stored lengths to `encoded_data_bytes`.
Raw chunks have equal lengths. Round the data and index sizes up to whole
blocks independently, then add one completion block. Reject partial or extra blocks.

The [archive reader](../crates/proxy-capture/src/artifact.rs) checks each block
before decoding. [Opening a package](../crates/portable/src/package.rs) also
verifies the ZIP digest, matches `mediaType` to the manifest kind and checks
the listed objects against the ZIP contents. Capture recovery cannot repair
an unfinished archive.

## Reader limits

These are [reader policies](../crates/proxy-capture/src/lib.rs). A local file
may exceed the CLI's defaults even when its structure is valid.

| Resource | Default reader and CLI | Desktop local files |
| --- | --- | --- |
| Record JSON or individual HTTP chunk | 8 MiB | 32-bit length limit |
| Expanded index page | 16 MiB | 32-bit length limit |
| Expanded footer | 64 KiB | 64 KiB |
| Stream content including its length prefix | 32-bit length limit | Same |
| Single public certificate | 1 MiB | No separate limit |
| Certificate and connection tables | 256 MiB each | No separate limit |
| Transport samples per performance record | 16 | No separate limit |

`CaptureLimits::format_maximum()` selects local limits, as does setting
`max_record_bytes` to `u32::MAX`. Both policies still enforce structural
checks. By default file size and record count have no separate limits.
Callers can set lower limits.

The default reader also limits [estimated JSON allocation](../crates/proxy-capture/src/container_metadata.rs)
to `16 × max_record_bytes`, clamped between 64 KiB and 64 MiB. Extension
payloads allow 126 nested containers. Local mode skips the estimate and can
parse 127 levels by reading the payload separately. It can parse individual
`trace-source` and context fields separately. These limits do not bound total
process memory.

## Implementation and tests

- [Writer, index and recovery](../crates/proxy-capture/src/container.rs)
  and [object decoding](../crates/proxy-capture/src/container_packed.rs)
- [Desktop import](../crates/app/src/traces.rs) and [Save copy](../crates/app/src/trace_save.rs)
- [Container tests](../crates/proxy-capture/src/container_tests.rs),
  [regression tests](../crates/proxy-capture/src/review_tests.rs)
  and [malformed input tests](../fuzz/README.md)
