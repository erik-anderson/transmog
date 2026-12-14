# Saving and inspecting traces

1. In the main window or a capture viewer, choose **Traffic → Files → Save
   copy…**. Choose all retained traffic, selected requests, the current filter
   or incident window, or one imported source. To include requests you removed,
   undo their removal first.
2. Choose a format below. Open **Included evidence inventory** to check what
   the copy will contain. Review header removal, capture details and password
   options for that format.
3. Choose a destination. Use a new filename for an imported capture. If you
   replace an earlier export, Transmog replaces it only after the write
   succeeds. You can close the progress dialog and keep working. Choose
   **Save progress…** in Traffic to reopen it.

While a save reads traffic, automatic memory cleanup keeps the selected live
requests and their retained bodies available. This also applies when you save
from a viewer. Large saves can temporarily keep memory above the cleanup
threshold. Opening the inventory alone does not reserve evidence.

## Choose a format

| Format | When to choose it |
| --- | --- |
| [TMCap](native-capture-format.md) | Reopen the trace in Transmog. Keeps each request linked to its source, records stream activity and parsed server-sent events, and reads compressed bodies on demand. Supports password encryption. |
| [SAZ · compatibility](saz-compatibility.md) | Share with Fiddler or another SAZ reader. Includes reconstructed WebSocket messages. A labeled placeholder identifies a missing request or response head. |
| [SAZ · extended fidelity](saz-compatibility.md) | Keep additional Transmog details and source links in a SAZ file. Both SAZ variants offer encryption and network context. ZIP entry names remain visible. |
| [HAR](json-archives.md) | Share HTTP headers, decoded response bodies and timings with other tools. HAR omits stream activity and computer network configuration and has no password option. |

The save report discloses missing or incomplete bodies and format-specific
omissions. TMCap bodies stream from retained storage without collecting the
whole capture in memory. Desktop saves, workspace checkpoints and reopening
have no application-imposed file size, entry count or aggregate metadata ceiling.
Very large captures can exhaust memory or disk space. Individual fields must
still fit their file format. Review private headers, URLs, bodies and notes
before sharing. Header redaction alone does not anonymize a trace.

**Save copy…** includes readable HTTP body prefixes in TMCap and both SAZ
formats. If only part of a request was retained, the copy still marks it
incomplete. A replay that needs the full body requires the missing data.
The inventory counts all retained bytes. After a gap, the live inspector may
show isolated samples that the copy leaves out to preserve byte positions.
Review retained prefixes for private data before sharing a copy.

For evidence, frozen rules/assets, notes and context in one transfer, use
**Files → Save case…**. [Portable cases](portable-investigations.md#desktop-transfer-and-package-apis)
open through **Open case…**, normal file import or drag/drop. Inspection,
forwarding, plaintext working copies and reviewed disabled rule import are
separate actions.

## Evidence and source context

Workspace request numbers are local. TMCap and extended SAZ preserve relative
request order and explicit original numbers, but reopening assigns new workspace
numbers. See [request order](traffic-inspection.md#request-order) for fallbacks
and provenance; a workspace number is never a portable source reference.

**Details → Certificates** shows recorded TLS chains and verification failures.
See [certificate evidence](certificate-model.md#recorded-connection-evidence)
for retained fields and format support.

For linked auto-responses, TMCap records the selected encoded entity's length,
SHA-256 and compression stack with the historical rule/asset decision. It saves
the retained client-response bytes independently, including their availability.
Importing or comparing an earlier result never reads the external source path.
The exchange ID, client-response boundary and complete body hash form the byte
reference for future response set packaging. A current path or configuration
revision cannot replace missing, truncated or expired bytes. SAZ/HAR projections
do not preserve the local snapshot selection record; use TMCap for that evidence.

**Encrypt with a password (AES-256)** is optional. New passwords require
confirmation and cannot be recovered. Encrypted imports ask only when needed,
allow retry or Cancel, and leave Traffic unchanged on failure. Passwords are
kept in memory for the operation and cleared from dialogs on close. Native files
compress before encrypting each frame, allowing metadata indexing and body reads
without decrypting the entire file; see [native encoding](native-capture-format.md).

**Include this computer’s network configuration** is optional and unchecked. It
records bounded ipconfig /all output on Windows, interface/DNS/route context on
macOS, or ip and resolvectl output on Linux. Collection time, platform and failures
stay with this context. This option also exists when recording from Capture tools,
and the CLI offers --include-network-context.

Saving merged native traces preserves each original source's metadata, original
request identifier, raw imported heads, timers and terminal time. Select a request
and choose **Details → Capture source** to reach its associated source. The source selector
also offers the saved workspace's own context; network configuration from the
saving computer does not replace the original machine's configuration. Imported
source names, paths and session counts describe the original capture.

For a browser log, **Include capture details** preserves its diagnostic summary
and the browser activity associated with the requests in the copy. TMCap can
also save a source that contains only name lookups and connection activity.
Searchable original events and their JSON previews stay with the original log.

Optional capture-level context also survives conventional and extended SAZ
conversions in a namespaced JSON member ignored by ordinary SAZ readers. Native
files preserve the full original source associations and measured transport
observations; SAZ conversion reports its compatibility limitations.

**Capture tools → Inspect / recover** offers a trace drop target and picker that import
into Traffic, plus a separate **Import trace** button for a typed source path.
**Inspect trace metadata** reads the file's original context and shows its full
path without adding Traffic entries. Source paths start empty; browse for an existing
trace or enter its path before inspecting or converting.

**Capture tools → Convert** creates a new file from a saved TMCap file in TMCap,
JSON lines or SAZ format. Choose a source file and an unused destination;
**Convert inspected trace…** carries over the inspected path and suggests a
filename containing `converted`. Conversion leaves the source unchanged.

**Capture tools → Export** explains how to save captured or imported Traffic
through **Traffic → Files → Save copy…**. **Open Traffic Files** goes to Traffic
and opens that menu, preserving the current selection and filters.

Desktop TMCap, SAZ, HAR and [Chromium NetLog imports](json-archives.md#accepted-files-and-recovery)
retain indexes and metadata in proportion to the capture. Choose **Show full
metadata** in Capture details or **Inspect / recover** to page through a
shortened preview. For a shortened request method or URL, choose **Show full
method** or **Show full URL** in Request details or at the relevant request
stage. In **Raw data**, choose **Show full raw data** for longer failure
messages, diagnostics and route attempts. In the request or response inspector, use **Show full
header** or **Show full text** to read beyond a shortened preview. If only part of a JSON
document fits, the formatted view shows the original text so you can read the
rest with **Show full text**. For decoded binary
previews, **Show full hex** displays all decoded bytes without changing the preview
setting. Paging covers the retained content. Missing or redacted bytes cannot be recovered.
Traffic and source metadata appear together after validation succeeds. Removing an entry keeps evidence available
for Undo, so its imported index remains retained until Clear releases it or its window
closes. Large Clear operations expire Undo and release source context too.

## Comparison snapshots

Current TMCap recording and **Save copy…** preserve observed request/response
head-edit order, captured hook identities/names and structural header-name
changes, including no-op head replacements. Header values are excluded from
this audit metadata; original and effective heads follow the trace's ordinary
sensitive-header projection. **Details → Timings → Recorded header edits** reads
that historical evidence even when no current local rule exists. Missing audit
metadata does not establish that no hook ran. No legacy-format translation is
performed for these records.

Investigation comparisons retain exact loaded source identities, original IDs,
selected boundaries and acquisition times. Two imports of the same file remain
distinct loaded instances. Filenames, paths, URLs and workspace request numbers
are descriptive and do not become cross-capture identities. Removed evidence is
reported unavailable; a former path does not authorize loading a replacement file.

Saving a trace does not persist comparison state. Use **Save comparison in case…**
to retain supported recorded-request or capture-scope comparisons, including
their evidence references and settings. Temporary draft, asset and preview
comparisons remain window state. See [case comparisons](portable-investigations.md#desktop-previews-and-saved-comparisons)
and [Traffic comparison](traffic-inspection.md#comparing-captured-evidence).

## Incident intake and reviewed evidence export

**Include markers and notes** controls the current marker set independently of
**Include capture details**. TMCap and extended SAZ preserve markers and message
links; HAR and compatibility SAZ disclose their omission. Copies contain current
notes and reviewer provenance, without replaced text or Undo history. Changed
notes require a refreshed inventory. See [marker review and export](support-capture-profiles.md#developer-intake-and-export-review)
for membership, revision checks and unsaved-work handling.

## Literal response edit evidence

TMCap recording and **Save copy…** in TMCap format preserve literal edit outcomes,
including explicit count and buffer failures, with historical rule identities,
match counts, decoded lengths and before/after hashes. Reports exclude body
values and authored literals. Bodies still follow ordinary retention controls.
A selected plan without a result does not establish completed execution; codec
failure or interruption can prevent a report. Details and response comparison
read retained boundaries, never today's rule. No TMCap migration or compatibility
translation is added.

<a id="response-experiment-sharing"></a>

## Response set sharing

Save TMCap while complete original/effective response bodies remain retained to
preserve the observed response bytes and historical rule, asset and operation
evidence. A hash or saved configuration alone cannot recover an expired body.
An imported trace shows historical attribution without enabling local automation
or authorizing access to an author's filesystem paths.

To share the rules behind a change, use **Files → Save case…**. Save copy
includes the observed traffic and its recorded rule effects.
