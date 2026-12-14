# Working with TMCap traces

In **Traffic**, choose **Save copy…** and select **TMCap**. To reopen the
`.tmcap` file, choose **Import traffic…**.

TMCap can keep what the proxy received and prepared to send, including
headers, body bytes, timing, connection details and stream messages. See
[choosing a format](trace-saving.md#choose-a-format) for SAZ and HAR, or
the [TMCap specification](tmcap-format.md) to build a reader.

## What can I trust about a trace?

| Question | What to check |
| --- | --- |
| Did the writer finish the file? | A **seal** marks a normal finish or a recovered copy. |
| Did the exchange finish? | Look for a recorded outcome. A failed exchange can still have a complete request. A WebSocket can stay open after the HTTP handshake finishes. |
| Can I replay the request? | Check that the request and its entire body are available. A partial body needs the missing bytes. Redacted headers may also need replacement. |
| Is every exchange present? | Check what was selected for export, any reported gaps and whether circular recording removed older traffic. A seal cannot answer this question. |

The [sample capture](../verification/fixtures/portable/seeds/source-a.tmcap)
is sealed. For its second exchange the recorder saw 100 response bytes but
saved only the first six, `prefix`. Validation succeeds because those six bytes
match what the file says it contains. The other 94 bytes cannot be recovered
from the file.

## Which bytes am I seeing?

Transmog can record a message before and after proxy changes. Compare the
two rows for the same direction to see what changed. An outgoing record
alone cannot tell you whether the other end received the whole message.

| Direction | Where recorded | TMCap name |
| --- | --- | --- |
| Request | Received from the client | `client-request` |
| Request | Prepared for the server | `upstream-request` |
| Response | Received from the server | `upstream-response` |
| Response | Prepared for the client | `client-response` |

A local response may have no upstream exchange. A missing body differs from
a recorded empty body. A saved, decoded body can also be larger than the
compressed bytes observed on the connection.

A request body limit applies separately before and after proxy changes. It counts
observed bytes, even when fewer bytes were saved. It does not limit responses.
If bytes are missing in the middle, **Save copy…** keeps only the uninterrupted
start of the body. Joining later samples would put them at the wrong offsets.
The live inspector or original recording may still have those samples.

Reopening assigns new workspace numbers. Saved request order, explicit source
numbers, source links and incident markers help match entries across copies.
An exchange ID alone does not tell you where a request appeared in the list.

## Check or recover a recording

Transmog can show the traffic list before it reads the bodies. To check
**every saved record and body**, run the following commands from the
directory containing the [CLI](cli.md#inspect-validate-and-recover-a-native-capture).
Replace `trace.tmcap` with your file's path.

```powershell
.\transmog-cli.exe capture inspect --input .\trace.tmcap
.\transmog-cli.exe capture validate --input .\trace.tmcap
```

- `inspect` can read an unfinished file if the writer saved a recovery
  point (checkpoint). `VALID_BYTES` marks the end of that checkpoint.
  `TRUNCATED_TAIL` tells you whether extra bytes follow it. An unfinished
  file can end exactly at a checkpoint, so check `SEALED` separately.
- `validate` also requires a final seal and no trailing data.
- If inspection succeeds with `SEALED=false`, keep the original and choose an
  unused output path. `seal` copies records through the selected checkpoint
  and leaves out any later bytes. Encrypted input produces an encrypted copy
  with the same password.

```powershell
.\transmog-cli.exe capture seal --input .\trace.tmcap --output .\recovered.tmcap
.\transmog-cli.exe capture validate --input .\recovered.tmcap
```

During direct recording, the writer checks about once a second for new data
to checkpoint. A slow disk can delay it. A checkpoint flushes writes to the
operating system, which can still lose data on power failure. Stop recording
explicitly and wait for success before moving the file.
[Circular recording](cli-support-capture.md)
keeps a rolling history in temporary storage until export. Older exchanges can
be evicted while incident markers survive.

## Before sharing

Password protection is optional. It encrypts headers, bodies, timestamps,
indexes and checkpoint locations. The filename, file size, document type and
encryption settings remain visible. Anyone with the password can create a
replacement file. TMCap does not identify who recorded it.

Header redaction removes values for `Authorization`, `Proxy-Authorization`,
`Cookie` and `Set-Cookie`, including in trailers and recorded breakpoint
responses. Review URLs, other headers, bodies, notes and network details
before sharing. A partial body can still contain secrets.

## Compression and scheduling

Keep the source file available while inspecting or saving a trace. The desktop
reads bodies on demand. Memory use grows with the number of entries, headers
and stream records. Reading a large stream message can require memory for the
whole message.

The writer splits retained HTTP data into pieces of up to 128 KiB. At matching
positions on the two sides of a request or response, it can store identical
pieces once. Decompressing a similar piece can require one earlier piece.

The writer keeps independently compressed pieces when zstd saves at least
64 bytes and 2%. If a body compresses poorly, the writer can skip compression
and sample it again after at least 8 MiB. A queue lets compression run alongside
capture. When lossless recording fills the queue, forwarding can slow down.
Queue limits do not cap total memory.
See [capture benchmarks](performance.md#tmcap-capture-benchmarks) for the cost
of recording, opening and copying files.

TMCap is experimental. Earlier layouts may be unreadable even when the version
number matches. Keep the original files and a compatible reader for long-term use.
