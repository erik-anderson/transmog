# Follow a request through Chromium NetLog

Use the [NetLog guide](json-archives.md#inspect-a-chromium-netlog) for the
current workflow. This record explains what the original reproduction
exposed and how to check the implementation.

## Baseline before the changes

The Windows WebView2 check at 1440×900 used two equivalent local files,
NetLog JSON and typed JSONL. Both used the events from Chromium's
[sanitized JSONL fixture](../crates/app/tests/fixtures/browser/README.md).
To reproduce, set the browser name and version and give
`constants.clientInfo.command_line` a quoted path such as
`"C:\Program Files\Example Browser\example.exe" --profile-directory=Test`.
Immediately after
`COMPUTED_PRIVACY_MODE` on source 27, insert 60 `COOKIE_INCLUSION_STATUS`
send records with that source and time. Use 55 inclusions, four
`EXCLUDE_SAMESITE_LAX` exclusions and one inclusion with
`WARN_SAMESITE_UNSPECIFIED_CROSS_SITE_CONTEXT`. Both files have 230 events.

| Action | Observed result |
| --- | --- |
| Select the stylesheet and choose **View NetLog events** | The query sent `27:1`. Of 152 results, 109 belonged to its URL request and 43 came from four related sources. The first screen showed earlier connection setup with links to both requests. Response headers were result 135. |
| Advance one page | All 50 records were expanded, including 39 cookie decisions. The request view skipped the compact rows used in ordinary Events. |
| Inspect Traffic | Both rows said **Unknown process**. Browser displayed the product and version. |
| Search for `WARN_SAMESITE` | Zero matches by default, one with **Include original JSON**. Exclusions were searchable by default. |
| Open the one matching source for `type:URL_REQUEST EXCLUDE_SAMESITE` | History opened at record 92. The first matching record, 157, was on the next page. |
| From the stylesheet, select the first timeline column and open its events | The chart disappeared. The 24 results came from sources 19 and 21. The stylesheet had zero events in that interval. |

The [request query](../crates/app/src/netlog_evidence.rs) matched the
correct original ID but included shared setup by default. The two import
formats behaved alike.

## Acceptance checks

| Action on the same log | Expected result |
| --- | --- |
| Open **View NetLog events** on the stylesheet or follow the link in **Capture source**. | Request `27:1` opens with 109 direct records. The first belongs to the stylesheet. Request and response headers are one jump away. |
| Enable **Include related activity**. | 43 related records bring the total to 152. Shared work is labeled. **Entire capture** opens all 230 events. |
| Inspect Traffic and Caller. | Both rows show `example.exe`. The caller identifies the NetLog exporter and has no live PID. Neither directory names nor arguments appear in the derived name. |
| Open **Cookie decisions**. | One send group spans the native read limit. Its 60 decisions include 56 inclusions, four exclusions and one warning. Expand to read every original record. |
| Search for `WARN_SAMESITE` with private search off. | One warning matches. `type:URL_REQUEST EXCLUDE_SAMESITE` finds four exclusions. Open the matching source to see record 157 in context. **Next match** reveals 158. |
| Select the first timeline column for the stylesheet. | The chart stays visible above the list. Zero matches and 24 events in the interval explain why the list is empty. Clearing the range restores the scoped list. |

### Scope and evidence

The [desktop query](../crates/app/src/netlog_window.rs) uses the capture
and original request step. It checks hop boundaries, pre-job records,
read-error ownership and span endpoints. Other callers and unattributed
streams stay out of related activity. Filtering runs before grouping.
Groups require adjacent original records on one source and request step.
Retries, different streams and unmatched phases remain distinct.

The [importer](../crates/app/src/trace_netlog_evidence.rs) extracts only a
basename from an unambiguous executable path. The [caller projection](../crates/app/src/traces.rs)
prefers existing caller evidence. A saved capture with its diagnostic summary
can retain the exporter even when the original events are unavailable.
A copy without the summary cannot reconstruct the executable.

### Large histories

The native index caches result order and group boundaries. Expansion maps
visible positions back to record numbers without redoing the search.
The WebView requests small slices on either side of the viewport. A seek
loads its destination before moving the scroll position, including beyond
the browser's physical scroll limit. For the test cases and memory trade-offs
see the [NetLog benchmark](performance.md#chromium-netlog-import).

## Comparison with Chromium's viewer

The comparison uses the [published source](https://chromium.googlesource.com/catapult/+/HEAD/netlog_viewer/)
for [Chromium's NetLog Viewer](https://netlog-viewer.appspot.com/).
The linked timeline list and cookie totals above are specific to Transmog.

| Area | Viewer behavior | Transmog behavior |
| --- | --- | --- |
| Source navigation | [Source list and details](https://chromium.googlesource.com/catapult/+/HEAD/netlog_viewer/netlog_viewer/events_view.html) keep the selected source in context. | Previous and next match work inside the source history. The SameSite search lands at 157 and allows scrolling back to 92. |
| Event details | [Event formatting](https://chromium.googlesource.com/catapult/+/HEAD/netlog_viewer/netlog_viewer/log_view_painter.js) shows nesting, elapsed time, parameters and dependency links. | Compact rows show duration, errors, byte counts, cookie reasons and dependencies. Open a row for fields and links. Original JSON requires an explicit action. |
| Search | [Search](https://chromium.googlesource.com/catapult/+/HEAD/netlog_viewer/netlog_viewer/source_filter_parser.js) combines quoted terms, exclusions and `is:active`. [Source sorting](https://chromium.googlesource.com/catapult/+/HEAD/netlog_viewer/netlog_viewer/events_view.js) includes type, description and activity. | Search supports phrases, negation, multiple terms and activity. Sort from the column headers or menu. A source with no recorded end says **End missing** in a partial capture and **Open at end** otherwise. |
| Chart | [Timeline series](https://chromium.googlesource.com/catapult/+/HEAD/netlog_viewer/netlog_viewer/timeline_view.html) can be toggled and include open sockets and cache I/O. | Use **Activity rows** to choose series. Peak concurrency uses paired socket lifetimes and complete trace spans. Cache I/O uses measured bytes. |
| Snapshots | [HTTP/2 sessions](https://chromium.googlesource.com/catapult/+/HEAD/netlog_viewer/netlog_viewer/spdy_view.js) include aliases, settings and flow-control windows. The [viewer](https://chromium.googlesource.com/catapult/+/HEAD/netlog_viewer/netlog_viewer/netlog_viewer.html) also has Alt-Svc, HTTP cache and reporting views. | Connections shows session details and alternative services. Browser shows HTTP cache statistics and reporting counts. Each uses the selected export-time network context. |

## Repeating the checks

- Run the [Rust tests](../crates/app/src/trace_netlog_evidence.rs) filtered
  by `netlog`. The paired generated fixtures exercise memory and temporary
  storage, original IDs, folding, scope and searches.
- Run the [desktop checks](../apps/desktop/ui/AGENTS.md#verification).
  The [browser interactions](../apps/desktop/ui/scripts/check-netlog-import.mjs)
  cover virtual reads, keyboard and pointer navigation, resizing, timeline
  selection and delayed responses. The [WebView2 checks](../apps/desktop/ui/scripts/smoke-netlog.mjs)
  exercise native file import, request links, Clear and Undo, detached windows
  and the cookie workflow.
- Run the benchmark on `single-100k`, `single-1m` and `large-body`. Check
  that each seek reaches the requested row and mounts a continuous slice.
  Compare time-range latency, group expansion, WebView heap and native
  private bytes on the same machine and build profile.
