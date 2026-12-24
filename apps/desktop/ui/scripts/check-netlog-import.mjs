import assert from "node:assert/strict";
import { resolve } from "node:path";

export async function checkNetlogImport(page, root, view) {
  const setup = async (sessions) =>
    page.evaluate((sessions) => {
      const state = globalThis.__workspaceFixture;
      state.netlogImport = {
        sessions,
        originalId: "14:1",
        context: {
          partial: true,
          polledData: [
            {
              hostResolverInfo: {
                cache: { entries: [{ hostname: "cached.example", net_error: -105, ttl: 60 }] },
              },
              spdySessionInfo: [
                { host_port_pair: "h2.example:443", source_id: 14, active_streams: 2 },
              ],
              proxySettings: { effective: { single_proxy: "[direct://]" } },
            },
            {
              hostResolverInfo: { cache: { entries: [{ hostname: "other-context.example" }] } },
              proxySettings: { effective: { single_proxy: "proxy.example:8888" } },
            },
          ],
          netlog: {
            originalEventsAvailable: true,
            eventCount: sessions ? 2 : 1,
            indexedEventCount: sessions ? 2 : 1,
            captureStartMs: 0,
            requestCount: sessions,
            dnsLookups: sessions ? 3 : 0,
            failedEventCount: 1,
            dnsFailures: sessions ? 1 : 0,
            socketCount: 2,
            tlsHandshakes: 1,
            tlsFailures: 0,
            browser: [{ label: "Version", value: "Chromium fixture" }],
            dns: sessions
              ? [
                  null,
                  {
                    sourceId: 13,
                    sourceDisplayId: "13 (pid 7)",
                    sourceType: "HOST_RESOLVER",
                    eventIndex: 0,
                    supportingRecords: [0, 1],
                  },
                ]
              : [],
            connections: sessions
              ? [{ sourceId: 14, sourceType: "SOCKET", eventIndex: 1, supportingRecords: [1] }]
              : [],
            requests: {
              "14:1": {
                hop: 1,
                cookies: [{ eventIndex: 1, operation: "send", reasons: ["EXCLUDE_SECURE_ONLY"] }],
                redirects: [{ eventIndex: 2, kind: "browser-https-upgrade", reason: "HSTS" }],
                earlyHints: [{ eventIndex: 3, status: 103, headerNames: ["Link"] }],
              },
            },
          },
        },
      };
      state.netlogArchiveMembers = ["successful/netlog.json", "failing/netlog.json"];
      state.netlogEvents = [
        {
          index: 0,
          eventType: "HOST_RESOLVER_MANAGER_REQUEST",
          sourceType: "HOST_RESOLVER",
          sourceId: 13,
          sourceOriginalId: "13",
          sourceScope: "pid 7",
          timestampMs: 0,
          phase: "END",
          category: "dns",
          failed: true,
          fields: [{ label: "Host", value: "unreachable.example.test" }],
          dependencies: [{ sourceId: 14, sourceType: "URL_REQUEST" }],
          requests: [],
          rawAvailable: true,
        },
        {
          index: 1,
          eventType: "URL_REQUEST_START_JOB",
          sourceType: "URL_REQUEST",
          sourceId: 14,
          timestampMs: 1,
          phase: "PHASE_COMPLETE",
          category: "request",
          failed: false,
          fields: [],
          dependencies: [],
          requests: [],
          rawAvailable: true,
        },
      ];
      if (sessions) {
        const summary = state.netlogImport.context.netlog;
        for (let index = 2; index < 27; index++) {
          const sourceId = 100 + index;
          const fields = [{ label: "Host", value: `lookup-${index}.example.test` }];
          summary.dns.push({ sourceId, sourceType: "DNS_TRANSACTION", eventIndex: index, fields });
          state.netlogEvents.push({
            index,
            eventType: "DNS_TRANSACTION_QUERY",
            sourceType: "DNS_TRANSACTION",
            sourceId,
            timestampMs: index,
            phase: "PHASE_NONE",
            category: "dns",
            failed: false,
            fields,
            dependencies: [],
            requests: [],
          });
        }
        summary.eventCount = summary.indexedEventCount = state.netlogEvents.length;
      } else {
        state.netlogEvents.pop();
        Object.assign(state.netlogEvents[0], {
          eventType: "TCP_CONNECT_ATTEMPT",
          sourceType: "SOCKET",
          category: "socket",
          fields: [{ label: "Network error", value: "-118" }],
          dependencies: [],
        });
      }
    }, sessions);
  const traffic = page.locator("traffic-workspace");
  const files = traffic.getByRole("button", { name: "Files", exact: true });
  const receipt = traffic.locator(".trace-import-status");
  const chooser = page.getByRole("dialog", { name: "Choose a NetLog file", exact: true });
  const captures = page.getByRole("dialog", { name: "Capture details", exact: true });
  const request = page.getByRole("dialog", { name: "Request details", exact: true });
  const intakeIdle = () =>
    page.waitForFunction(() => !document.querySelector("app-shell").traffic.importingTrace);
  const deferArchiveMembers = () =>
    page.evaluate(() => {
      const state = globalThis.__workspaceFixture;
      state.deferNetlogArchiveMembers = true;
      state.releaseNetlogArchiveMembers = null;
    });
  const archiveMembersPending = () =>
    page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseNetlogArchiveMembers);
  const releaseArchiveMembers = () =>
    page.evaluate(() => {
      const state = globalThis.__workspaceFixture;
      state.deferNetlogArchiveMembers = false;
      state.releaseNetlogArchiveMembers();
    });
  const importFile = async (path) => {
    await page.evaluate((path) => (globalThis.__workspaceFixture.pickedTrace = path), path);
    await files.click();
    await traffic.getByRole("button", { name: "Import traffic…", exact: true }).click();
  };

  await page.goto("https://workspace.test/");
  await page.waitForFunction(() => document.querySelector("app-shell").traffic.queryLoaded);
  await setup(1);
  const socketSourceId = "9007199254740993";
  const adjacentSocketId = "9007199254740992";
  await page.evaluate(
    ([socketSourceId, adjacentSocketId]) => {
      const { netlogImport, netlogEvents } = globalThis.__workspaceFixture;
      const summary = netlogImport.context.netlog;
      const eventIndex = netlogEvents.length;
      summary.requestSourceCount = 1;
      summary.outcomes = { completed: 1 };
      summary.diagnosticGroups = { "DNS_TRANSACTION (-105)": 1 };
      summary.timeTickOffset = 1767225600000;
      summary.captureEndMs = 262.5;
      summary.intervalMs = 16;
      summary.activity = {
        0: [1, 1, 0, 0, 0, 1, 17],
        16: [0, 0, 0, 0, 0, 0, 11],
        256: [0, 0, 0, 0, 0, 0, 0],
      };
      summary.dns[1].originalRequestIds = ["101:1", "102:1"];
      summary.connections = [
        {
          originalRequestIds: ["101:1", "102:1"],
          sourceId: socketSourceId,
          sourceType: "SOCKET",
          eventIndex,
          fields: [
            { label: "Remote address", value: "192.0.2.34:443" },
            { label: "Network result", value: "ERR_IO_PENDING (-1)" },
          ],
          supportingRecords: [eventIndex],
        },
      ];
      const socketEvent = {
        eventType: "SOCKET_ALIVE",
        sourceType: "SOCKET",
        phase: "PHASE_END",
        category: "socket",
        fields: [],
        requests: [],
      };
      netlogEvents.push(
        {
          ...socketEvent,
          index: eventIndex,
          sourceId: socketSourceId,
          dependencies: [{ sourceId: adjacentSocketId, sourceType: "SOCKET" }],
          // A source can have a known start even if its first matching row is untimed.
          sourceInfo: { count: 2, startMs: 7, endMs: null, hosts: [], related: [], hops: [] },
        },
        {
          ...socketEvent,
          index: eventIndex + 1,
          sourceId: adjacentSocketId,
          dependencies: [],
          eventType: "SSL_CONNECT",
          phase: "PHASE_COMPLETE",
          timestampMs: 12.5,
          offsetMs: 12.5,
          durationMs: 250,
          sourceInfo: {
            count: 1,
            hosts: ["span.example"],
            startMs: 12.5,
            endMs: 262.5,
            outcome: "Connected",
            related: [],
            hops: [],
          },
        },
      );
      summary.eventCount = summary.indexedEventCount = netlogEvents.length;
    },
    [socketSourceId, adjacentSocketId],
  );
  const region = traffic.locator("trace-drop-target");
  await region.evaluate((element) => {
    const bounds = element.dropRegion.getBoundingClientRect();
    element.handleNativeDrag({
      type: "enter",
      paths: ["C:/captures/netlog.json.gz"],
      position: {
        x: (bounds.left + bounds.width / 2) * devicePixelRatio,
        y: (bounds.top + bounds.height / 2) * devicePixelRatio,
      },
    });
  });
  await region.locator("[data-drag-active]").waitFor();
  await region.evaluate((element) => element.handleNativeDrag({ type: "leave" }));
  await traffic.locator("#session-first").click();
  const filter = traffic.getByRole("searchbox", { name: "Filter or search traffic" });
  await filter.fill("/first");
  await page.waitForFunction(
    () => document.querySelector("app-shell").traffic.liveFilter === "/first",
  );
  await page.evaluate(() => (globalThis.__workspaceFixture.deferImport = true));
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    const summary = state.netlogImport.context.netlog;
    state.savedBrowserRows = summary.requests;
    summary.requests = {};
    summary.requestEvidencePaged = true;
    globalThis.__workspaceFixture.fullMetadata = '{"polledData":"complete metadata"}';
  });
  await importFile("C:/captures/netlog.json.gz");
  await page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseImport);
  await filter.focus();
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.deferImport = false;
    state.releaseImport();
  });
  await receipt.getByText(/Recovered 1 entry from netlog\.json\.gz/).waitFor();
  await intakeIdle();
  assert.equal(await filter.evaluate((node) => node === node.getRootNode().activeElement), true);
  assert.equal(await captures.count(), 0, "A populated workspace opened Capture details");
  const origin = await page.evaluate(() => {
    const traffic = document.querySelector("app-shell").traffic;
    return {
      selected: traffic.selectedSessionId,
      filter: traffic.searchText,
      top: traffic.sessionScroller.scrollTop,
    };
  });
  const action = receipt.getByRole("button", { name: "View capture details", exact: true });
  await action.click();
  await captures.getByRole("heading", { name: "netlog.json.gz", exact: true }).waitFor();
  await captures.getByText(/1 HTTP request · 29 recorded events/u).waitFor();
  await captures
    .locator(".overview")
    .getByText(/Recovered a partial capture/u)
    .waitFor();
  await captures
    .locator(".overview")
    .getByText(/3 lookup starts recorded/)
    .waitFor();
  assert.equal(await captures.getByLabel("Source capture", { exact: true }).count(), 0);
  const originalInfo = captures.getByText("Original capture information", { exact: true });
  assert.equal(await captures.getByRole("searchbox", { name: "Search events" }).count(), 0);
  assert.equal(
    await page.evaluate(() => globalThis.__workspaceFixture.lastNetlogQuery?.query),
    undefined,
  );
  await page.evaluate(() => {
    globalThis.__workspaceFixture.failTextPage = true;
  });
  await originalInfo.click();
  await captures.getByText(/Page temporarily unavailable/).waitFor();
  await page.evaluate(() => {
    const ipc = globalThis.__TAURI_INTERNALS__;
    const invoke = ipc.invoke;
    ipc.invoke = async function (command, args, ...rest) {
      if (command === "capture_text_page" && args.source.kind === "metadata") {
        const part = '{"polledData":"✓ ';
        if (args.offset === 0) return { text: part, truncated: true };
        ipc.invoke = invoke;
        if (args.offset !== new TextEncoder().encode(part).length)
          throw new Error("Wrong byte offset");
        return { text: 'complete metadata"}', truncated: false };
      }
      return invoke.call(this, command, args, ...rest);
    };
  });
  await captures.getByRole("button", { name: "Retry metadata" }).press("Enter");
  await captures.getByRole("button", { name: "Load more metadata" }).press("Enter");
  await captures.getByText('{"polledData":"✓ complete metadata"}', { exact: true }).waitFor();
  await captures.getByText(/complete metadata/).waitFor();
  assert.equal(
    await captures.getByRole("button", { name: /full metadata|more metadata/iu }).count(),
    0,
  );
  await captures.locator(".capture-provenance pre:focus").waitFor();
  await originalInfo.click();
  const tab = (name) => captures.getByRole("tab", { name, exact: true });
  const completed = captures.getByRole("button", { name: "1 completed response", exact: true });
  const diagnostics = captures.locator(".diagnostics summary");
  await diagnostics.waitFor();
  assert.equal(await captures.locator(".diagnostics").evaluate((node) => node.open), false);
  await diagnostics.click();
  await captures.getByText("DNS_TRANSACTION (-105)", { exact: true }).waitFor();
  await diagnostics.click();
  await completed.press("Enter");
  await page.waitForFunction(
    () => globalThis.__workspaceFixture.lastNetlogQuery?.query.requestOutcome === "completed",
  );
  await captures.getByRole("button", { name: "Chronological", exact: true }).click();
  await captures.locator(".record-toggle").first().click();
  await captures
    .getByRole("button", { name: "Related source URL_REQUEST 14", exact: true })
    .click();
  await captures.getByText("Source 14", { exact: true }).waitFor();
  assert.equal(
    await page.evaluate(() => globalThis.__workspaceFixture.lastNetlogQuery.query.requestOutcome),
    undefined,
  );
  await captures.getByRole("button", { name: "Back to events", exact: true }).click();
  await captures.getByRole("button", { name: "Clear outcome", exact: true }).waitFor();
  await captures.getByRole("button", { name: "Back to Overview", exact: true }).click();
  await completed.and(captures.locator(":focus")).waitFor();
  await captures.getByRole("button", { name: "View timeline" }).press("Enter");
  const timelineFocused = await tab("Timeline").evaluate((button) => button.matches(":focus"));
  const clock = captures.getByRole("button", { name: "UTC times" });
  const firstBin = captures.locator(".bin-strip button").first();
  await captures.locator(".record-toggle").first().click();
  await firstBin.and(captures.locator("[data-marked]")).waitFor();
  await clock.click();
  await firstBin.and(captures.locator("[data-marked]")).waitFor();
  assert.match(await firstBin.getAttribute("title"), /2026-01-01 00:00:00.000 UTC ·/u);
  await clock.click();
  assert.match(await firstBin.getAttribute("title"), /UTC[+−]\d{2}:\d{2}/u);
  const intervals = captures.locator(".bin-strip button");
  const selectedBins = captures.locator('.bin-strip button[aria-pressed="true"]');
  const point = async (index) => {
    const box = await intervals.nth(index).boundingBox();
    return [box.x + box.width / 2, box.y + box.height / 2];
  };
  const clearRange = captures.getByRole("button", { name: "Clear range", exact: true });
  await clearRange.click();
  await page.mouse.move(...(await point(1)));
  await page.mouse.down();
  await page.mouse.move(...(await point(4)));
  await page.keyboard.press("Escape");
  await page.mouse.up();
  await clearRange.waitFor({ state: "hidden" });
  await page.mouse.move(...(await point(1)));
  await page.mouse.down();
  await page.mouse.move(...(await point(4)));
  assert.equal(await selectedBins.count(), 4);
  await captures.getByText("+16 ms to +80 ms", { exact: true }).waitFor();
  await captures
    .locator(".time-row")
    .filter({ hasText: "Timed events" })
    .getByText("11", { exact: true })
    .waitFor();
  await page.mouse.up();
  assert.equal(await selectedBins.count(), 4);
  await page.mouse.move(...(await point(5)));
  await page.mouse.down();
  await page.mouse.move(...(await point(0)));
  assert.equal(await selectedBins.count(), 6);
  await page.keyboard.press("Escape");
  await page.mouse.up();
  assert.equal(await selectedBins.count(), 4);
  await page.mouse.move(...(await point(3)));
  await page.mouse.down();
  await page.mouse.move(...(await point(1)));
  await page.mouse.up();
  assert.equal(await selectedBins.count(), 3);
  await intervals.nth(1).press("Shift+ArrowLeft");
  assert.equal(await selectedBins.count(), 4);
  await intervals.nth(2).click();
  await intervals.nth(4).click({ modifiers: ["Shift"] });
  assert.equal(await selectedBins.count(), 3);
  await firstBin.press("Enter");
  const zoom = captures.getByRole("button", { name: "Zoom to selection" });
  const fullCapture = captures.getByRole("button", { name: "Full capture" });
  // Use the same timed records with and without a delay. Changing the clock
  // while reading must preserve the selection and the user's new focus.
  await page.evaluate(() => {
    const ipc = globalThis.__TAURI_INTERNALS__;
    const invoke = ipc.invoke;
    const state = globalThis.__workspaceFixture;
    let reads = 0;
    ipc.invoke = async function (command, args, ...rest) {
      if (command === "netlog_events" && args.query.timelineOnly) {
        if (++reads === 1) {
          await new Promise((resolve) => (state.releaseTimeline = resolve));
        } else {
          ipc.invoke = invoke;
        }
        return { activity: { width: 1, lastTick: 0, bins: { 0: [0, 0, 0, 0, 0, 1, 17] } } };
      }
      return invoke.call(this, command, args, ...rest);
    };
  });
  await zoom.press("Enter");
  await captures.getByText("Reading timed records…").waitFor();
  await clock.press("Enter");
  await page.evaluate(() => globalThis.__workspaceFixture.releaseTimeline());
  await captures.getByText("Reading timed records…").waitFor({ state: "hidden" });
  assert.deepEqual(
    { timelineFocused, zoomed: !(await zoom.isVisible()) },
    { timelineFocused: true, zoomed: true },
  );
  await clock.and(captures.locator(":focus")).waitFor();
  assert.match(await firstBin.getAttribute("title"), /2026-01-01 00:00:00.000 UTC ·/u);
  await clock.click();
  await fullCapture.press("Enter");
  await firstBin.press("Enter");
  await zoom.press("Enter");
  await firstBin.and(captures.locator(":focus")).waitFor();
  await fullCapture.press("Enter");
  await firstBin.press("Enter");
  const inRange = captures.getByRole("button", { name: "View events in range" });
  await inRange.press("Enter");
  await captures.locator('input[type="search"]:focus').waitFor();
  await tab("Events").click();
  await captures.getByText(/Capture time .*16 ms/).waitFor();
  await captures.locator(".record-toggle").first().waitFor();
  assert.equal(
    await captures.getByRole("button", { name: "Chronological" }).getAttribute("aria-pressed"),
    "true",
  );
  await captures.getByRole("button", { name: "Adjust range" }).press("Enter");
  await firstBin.and(captures.locator(":focus")).waitFor();
  await page.keyboard.press("Shift+ArrowRight");
  assert.equal(await selectedBins.count(), 2);
  await inRange.press("Enter");
  await captures.getByText(/Capture time .*32 ms/).waitFor();
  await captures.getByRole("button", { name: "Back to Timeline" }).click();
  await inRange.and(captures.locator("button:focus")).waitFor();
  await tab("Events").click();
  await captures.locator(".record-toggle").first().click();
  const together = captures.getByRole("button", { name: "Show together", exact: true });
  await together.press("Enter");
  const linked = captures.getByRole("group", { name: "Linked sources" });
  await linked.getByRole("button", { name: "HOST_RESOLVER 13 (pid 7)" }).waitFor();
  await linked.getByRole("button", { name: "URL_REQUEST 14" }).waitFor();
  await captures.locator('.record-toggle[aria-expanded="true"]:focus').waitFor();
  assert.equal(await captures.locator(".record-toggle").count(), 2);
  assert.equal(await together.count(), 0);
  await captures.getByRole("button", { name: "Back to events", exact: true }).click();
  await together.and(captures.locator(":focus")).waitFor();
  await page.evaluate(() => {
    globalThis.__workspaceFixture.deferNetlogSource = 13;
  });
  await captures.getByRole("button", { name: "Source history", exact: true }).click();
  await page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseNetlogSearch);
  const pendingDraft = captures.getByRole("searchbox", { name: "Search events" });
  await pendingDraft.fill("keep editing");
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.deferNetlogSource = null;
    state.releaseNetlogSearch();
    state.releaseNetlogSearch = null;
  });
  await captures.getByText("Source 13 (pid 7)", { exact: true }).waitFor();
  await pendingDraft.and(captures.locator(":focus")).waitFor();
  assert.equal(await pendingDraft.inputValue(), "keep editing");
  await captures.getByRole("button", { name: "Back to events", exact: true }).click();
  await captures.getByRole("button", { name: "Sources", exact: true }).click();
  const sourceList = captures.getByRole("group", { name: "Recorded sources" });
  await sourceList
    .getByRole("checkbox", { name: "Compare HOST_RESOLVER 13 (pid 7)", exact: true })
    .waitFor();
  const ordering = captures.getByRole("combobox", { name: "Sort sources" });
  const sortDraft = captures.getByRole("searchbox", { name: "Search events" });
  await sortDraft.fill("my draft sort:records");
  await ordering.selectOption("-duration");
  assert.equal(await sortDraft.inputValue(), "my draft sort:records");
  await sortDraft.fill("");
  await page.waitForFunction(
    () => globalThis.__workspaceFixture.lastNetlogQuery?.query.sourceSort === "-duration",
  );
  await ordering.selectOption("");
  await page.waitForFunction(
    () => globalThis.__workspaceFixture.lastNetlogQuery?.query.sourceSort == null,
  );
  const dnsSource = sourceList.getByRole("button", { name: /HOST_RESOLVER 13/u });
  const mixed = sourceList.getByRole("button", {
    name: new RegExp("SOCKET " + socketSourceId, "u"),
  });
  await sourceList.evaluate((list) => list.scrollTo(0, list.scrollHeight));
  assert.equal(await mixed.locator(".source-start").textContent(), "+7 ms");
  assert.equal(await mixed.locator(".source-elapsed").textContent(), "");
  const span = sourceList.getByRole("button", { name: /span\.example/u });
  assert.equal(await span.locator(".source-elapsed").textContent(), "250 ms");
  await span.press("Enter");
  await captures
    .locator(".source-title")
    .filter({ hasText: "1 record · 250 ms observed" })
    .waitFor();
  await captures.locator(".record-toggle").getByText("Took 250 ms", { exact: true }).waitFor();
  await captures.getByRole("button", { name: "Back to sources" }).click();
  await sourceList.evaluate((list) => list.scrollTo(0, 0));
  await dnsSource.press("Enter");
  assert.equal(await dnsSource.getAttribute("aria-pressed"), "true");
  await captures.locator(".record-toggle").first().click();
  await together.click();
  // Leaving Events during the first list read must keep the pending linked
  // history, including the expanded record and its return path.
  await linked.waitFor();
  await tab("Timeline").click();
  await page.evaluate(() => {
    globalThis.__workspaceFixture.deferNetlogSearch = "";
  });
  await tab("Events").click();
  await page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseNetlogSearch);
  await tab("Overview").click();
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.deferNetlogSearch = null;
    state.releaseNetlogSearch();
    state.releaseNetlogSearch = null;
  });
  await tab("Events").click();
  await captures.getByText("Loading recorded events…").waitFor({ state: "hidden" });
  assert.equal(await linked.count(), 1, "Tab switching lost the pending linked history");
  await captures.locator('.record-toggle[aria-expanded="true"]').waitFor();
  // The list and the history load separately. Retry only the failed list.
  await tab("Timeline").click();
  await page.evaluate(() => {
    globalThis.__workspaceFixture.failNetlogSearch = "";
  });
  await tab("Events").click();
  await captures.getByText(/Recorded events unavailable/).waitFor();
  await captures.locator('.record-toggle[aria-expanded="true"]').waitFor();
  await captures.getByRole("button", { name: "Retry", exact: true }).press("Enter");
  await dnsSource.waitFor({ state: "attached" });
  assert.equal(await linked.count(), 1, "Retrying the source list discarded the history");
  assert.equal(await captures.locator('.record-toggle[aria-expanded="true"]').count(), 1);
  await linked.getByRole("button", { name: "URL_REQUEST 14" }).click();
  await captures.getByRole("button", { name: "Back to linked events" }).click();
  await linked
    .getByRole("button", { name: "URL_REQUEST 14" })
    .and(captures.locator(":focus"))
    .waitFor();
  await captures.getByRole("button", { name: "Back to previous source" }).click();
  await together.and(captures.locator(":focus")).waitFor();
  await captures.getByRole("button", { name: "Related source URL_REQUEST 14" }).click();
  assert.equal(await dnsSource.getAttribute("aria-pressed"), "false");
  await captures.locator(".record-toggle").first().click();
  await captures.getByText("Request startup finished", { exact: true }).waitFor();
  await captures.getByRole("button", { name: "Back to previous source" }).click();
  await captures.getByText("Name lookup failed", { exact: true }).waitFor();
  await captures.getByRole("button", { name: "Back to sources" }).click();
  await dnsSource.and(captures.locator("button:focus")).waitFor();

  // Return from a dependency beyond the first history window. The earlier source
  // owns the selection immediately, even if its events take longer to arrive.
  const history = captures.locator(".source-history");
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.beforeLongHistory = state.netlogEvents;
    const start = state.netlogEvents.length;
    const dns = state.netlogEvents[0];
    const dependency = { ...dns.dependencies[0], sourceDisplayId: "0xe (pid 7)" };
    const sourceInfo = {
      hosts: ["unreachable.example.test"],
      count: 51,
      hops: [],
      related: [{ ...dependency, host: "example.test" }],
    };
    state.netlogEvents = [
      { ...dns, sourceInfo },
      { ...state.netlogEvents[1], sourceOriginalId: "0xe", sourceScope: "pid 7" },
      ...state.netlogEvents.slice(2),
      ...Array.from({ length: 50 }, (_, n) => ({
        ...dns,
        sourceInfo,
        dependencies: [dependency],
        eventType: n === 49 ? "DNS_TRANSACTION_RESPONSE" : "DNS_TRANSACTION_QUERY",
        index: start + n,
      })),
    ];
  });
  await dnsSource.click();
  await history.locator(".record-toggle").first().press("End");
  const response = history.getByRole("button", { name: /DNS response/u });
  await response.click();
  await history
    .locator(".related")
    .getByText(/URL_REQUEST 0xe \(pid 7\)/u)
    .waitFor();
  await history.getByRole("button", { name: "Related source URL_REQUEST 0xe (pid 7)" }).click();
  await history.locator(".record-toggle").filter({ hasText: "Request job" }).first().waitFor();
  await page.evaluate(() => {
    globalThis.__workspaceFixture.deferNetlogSource = 13;
  });
  await history.getByRole("button", { name: "Back to previous source" }).click();
  await page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseNetlogSearch);
  await history.getByText("Loading source events…", { exact: true }).waitFor();
  const selectedWhileLoading = await captures.locator(".source-row[data-active]").allTextContents();
  const draft = captures.getByRole("searchbox", { name: "Search events", exact: true });
  await draft.focus();
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.deferNetlogSource = null;
    state.releaseNetlogSearch();
    state.releaseNetlogSearch = null;
    state.netlogEvents = state.beforeLongHistory;
    delete state.beforeLongHistory;
  });
  await history.getByText("Loading source events…", { exact: true }).waitFor({ state: "hidden" });
  assert.match(selectedWhileLoading.join(" "), /HOST_RESOLVER 13/u);
  assert.equal(await draft.evaluate((input) => input.matches(":focus")), true);
  await response.waitFor();
  assert.equal(await response.getAttribute("aria-expanded"), "true");
  await response.press("Home");
  await history.locator('.record-toggle[data-position="0"]').click();
  await history.getByText("Name lookup failed", { exact: true }).waitFor();
  await history.getByRole("button", { name: "Back to sources" }).click();

  // Reopen an expanded history in a new view. A selection made while its first
  // read is pending must win, including which original record may be read.
  await dnsSource.press("Enter");
  await history.locator(".record-toggle").first().click();
  await history.getByRole("button", { name: "Original JSON", exact: true }).waitFor();
  await draft.fill("draft.example");
  await captures
    .locator("netlog-diagnostics")
    .first()
    .evaluate((browser) => {
      const state = globalThis.__workspaceFixture;
      const view = { ...browser.bookmark(), raw: 0 };
      browser.searchInput.value = "";
      state.lastNetlogRawRead = null;
      state.deferNetlogSource = 13;
      state.releaseNetlogSearch = null;
      state.restoringHistory = browser.restoreBookmark(view);
    });
  await page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseNetlogSearch);
  assert.equal(await draft.inputValue(), "draft.example");
  await sourceList.getByRole("button", { name: /URL_REQUEST 14/u }).click();
  await history.locator(".record-toggle").filter({ hasText: "Request job" }).first().waitFor();
  await page.evaluate(async () => {
    const state = globalThis.__workspaceFixture;
    state.deferNetlogSource = null;
    state.releaseNetlogSearch();
    await state.restoringHistory;
    state.releaseNetlogSearch = null;
    state.restoringHistory = null;
    state.netlogSearchReturned = false;
  });
  assert.equal(await page.evaluate(() => globalThis.__workspaceFixture.lastNetlogRawRead), null);
  await history.locator(".record-toggle").filter({ hasText: "Request job" }).first().waitFor();
  await sourceList
    .getByRole("checkbox", { name: "Compare HOST_RESOLVER 13 (pid 7)", exact: true })
    .check();
  await captures.getByRole("button", { name: "Compare (2)", exact: true }).click();
  await history.locator(".record-toggle").first().waitFor();
  const dependency = history.getByRole("button", { name: "Related source URL_REQUEST 14" });
  const backToComparison = history.getByRole("button", { name: "Back to comparison" });
  await history.locator(".record-toggle").first().click();
  const originalReads = () =>
    page.evaluate(() => globalThis.__workspaceFixture.calls.netlog_raw_event ?? 0);
  assert.equal(await originalReads(), 0);
  await history.getByRole("button", { name: "Original JSON", exact: true }).click();
  await dependency.press("Enter");
  await history.locator(".record-toggle").filter({ hasText: "Request job" }).first().waitFor();
  assert.equal(await backToComparison.count(), 1, "Following a link lost the comparison");
  // Moving the linked history to a new window must keep the comparison in its trail.
  await captures
    .locator("netlog-diagnostics")
    .first()
    .evaluate(async (browser) => {
      await browser.restoreBookmark(structuredClone(browser.bookmark()));
    });
  await backToComparison.press("Enter");
  await dependency.and(history.locator("button:focus")).waitFor();
  await history.getByRole("button", { name: "Original JSON" }).waitFor();
  assert.equal(await originalReads(), 2, "The comparison must re-read the original on return");
  assert.equal(await history.locator(".record-toggle").count(), 2);
  assert.equal(await history.locator('.record-toggle[aria-expanded="true"]').count(), 1);
  // The selection can be cleared before the restored source list has arrived.
  await captures
    .locator("netlog-diagnostics")
    .first()
    .evaluate((browser) => {
      const state = globalThis.__workspaceFixture;
      state.deferNetlogSearch = "";
      state.restoringComparison = browser.restoreBookmark(browser.bookmark());
    });
  await page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseNetlogSearch);
  await captures.getByRole("button", { name: "Clear source selection", exact: true }).click();
  await page.evaluate(async () => {
    const state = globalThis.__workspaceFixture;
    state.deferNetlogSearch = null;
    state.releaseNetlogSearch();
    await state.restoringComparison;
    state.restoringComparison = null;
    state.releaseNetlogSearch = null;
    state.netlogSearchReturned = false;
  });
  await dnsSource.waitFor();
  assert.equal(
    await history.locator(".record-toggle").count(),
    0,
    "A cleared comparison reopened after loading",
  );
  // Follow a dependency, then leave its filtered history without submitting a search.
  const followDependency = async () => {
    const chronological = captures.getByRole("button", { name: "Chronological", exact: true });
    await chronological.click();
    assert.equal(await chronological.getAttribute("aria-pressed"), "true");
    await history.locator(".record-toggle").first().click();
    await history.getByRole("button", { name: "Related source URL_REQUEST 14" }).click();
    await captures.getByText("Source 14", { exact: true }).waitFor();
    await captures.getByText("1 event", { exact: true }).waitFor();
  };
  await followDependency();
  const backToEvents = captures.getByRole("button", { name: "Back to events", exact: true });
  assert.equal(await backToEvents.count(), 1, "Following a link lost the chronological list");
  await backToEvents.click();
  await dependency.and(history.locator("button:focus")).waitFor();
  assert.equal(await draft.inputValue(), "draft.example");
  assert.equal(await history.locator('.record-toggle[aria-expanded="true"]').count(), 1);
  await dependency.click();
  await backToEvents.click();
  await captures.getByRole("button", { name: "Sources", exact: true }).click();
  await dnsSource.waitFor();
  await followDependency();
  // A different source's count must not replace the total on a later page.
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.beforeLongList = state.netlogEvents;
    state.netlogEvents = state.netlogEvents.concat(
      Array.from({ length: 50 }, (_, offset) => ({
        ...state.netlogEvents[1],
        index: state.netlogEvents.length + offset,
        dependencies: [{ sourceId: 13, sourceType: "HOST_RESOLVER" }],
      })),
    );
  });
  await draft.press("Enter");
  await captures.getByText("51 events", { exact: true }).waitFor();
  await history.locator(".record-toggle").first().press("End");
  const lastRecord = history.locator('.record-toggle[data-position="50"]');
  await lastRecord.click();
  await history.getByRole("button", { name: "Related source HOST_RESOLVER 13" }).click();
  await captures.getByText("Source 13 (pid 7)", { exact: true }).waitFor();
  await captures.getByRole("button", { name: "Back to previous source" }).click();
  await captures.getByText("Source 14", { exact: true }).waitFor();
  await lastRecord.and(history.locator('[aria-expanded="true"]')).waitFor();
  assert.equal(await captures.locator(".event-modes [role=status]").textContent(), "51 events");
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.netlogEvents = state.beforeLongList;
    delete state.beforeLongList;
  });
  await draft.press("Enter");
  await captures.getByText("1 event", { exact: true }).waitFor();
  // A slow pop-out owns the view at click time. A later draft still belongs
  // to this dialog, even though the detached window finished opening.
  const detach = captures.getByRole("button", { name: "Open in new window", exact: true });
  await draft.fill("earlier.example");
  await detach.click();
  await page.waitForFunction(() => !!globalThis.__workspaceFixture.finishCaptureWindow);
  assert.equal(
    await page.evaluate(() => globalThis.__workspaceFixture.detachedView.searchText),
    "earlier.example",
  );
  await draft.fill("later.example");
  await page.evaluate(() => globalThis.__workspaceFixture.finishCaptureWindow());
  await page.waitForFunction(
    () => !document.querySelector("app-shell").traffic.openingCaptureWindow,
  );
  assert.equal(await captures.isVisible(), true, "The pop-out closed a newer local search");
  assert.equal(await draft.inputValue(), "later.example");
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    delete state.finishCaptureWindow;
    delete state.detachedView;
  });
  await tab("Overview").click();
  await draft.waitFor({ state: "hidden" });
  await tab("Events").click();
  assert.equal(await draft.inputValue(), "later.example");
  await captures.getByText("1 event", { exact: true }).waitFor();
  await tab("DNS").click();
  await captures.getByText("cached.example", { exact: true }).waitFor();
  const contextSelect = captures.getByRole("combobox", { name: "Snapshot context" });
  await contextSelect.selectOption("2");
  await captures.getByText("other-context.example", { exact: true }).waitFor();
  assert.equal(await captures.getByText("cached.example", { exact: true }).count(), 0);
  await captures.getByText("HOST_RESOLVER 13 (pid 7)", { exact: true }).waitFor();
  const summaryLink = (id) => captures.getByRole("button", { name: "Request " + id, exact: true });
  const refreshSummary = (ids, defer = false) =>
    captures.locator("netlog-diagnostics").evaluate(
      (browser, { ids, defer }) => {
        const state = globalThis.__workspaceFixture;
        state.availableSummaryRequests = ids;
        state.deferSummaryLinks = defer;
        browser.requestLinksChanged();
      },
      { ids, defer },
    );
  await captures.locator(".finding-row:visible > summary").first().click();
  await summaryLink("102:1").waitFor();
  await refreshSummary(["102:1"], true);
  await page.waitForFunction(() => !!globalThis.__workspaceFixture.finishSummaryLinks);
  await refreshSummary(["101:1"]);
  await summaryLink("102:1").waitFor({ state: "hidden" });
  await page.evaluate(() => globalThis.__workspaceFixture.finishSummaryLinks());
  await tab("DNS").press("ArrowRight");
  await captures.getByText("Snapshot from network context 1", { exact: true }).waitFor();
  await captures.getByText("h2.example:443", { exact: true }).waitFor();
  await captures.locator(".finding-row:visible > summary").first().click();
  await summaryLink("101:1").waitFor();
  assert.equal(await summaryLink("102:1").count(), 0);
  await refreshSummary(["101:1", "102:1"]);
  await summaryLink("102:1").waitFor();
  await tab("Browser").click();
  assert.equal(await contextSelect.inputValue(), "2");
  await captures.getByText("Proxy proxy.example:8888", { exact: true }).waitFor();
  await contextSelect.selectOption("1");
  await captures.getByText("Proxy [direct://]", { exact: true }).first().waitFor();

  await captures.getByText("Chromium fixture", { exact: true }).waitFor();
  const dns = captures.getByRole("button", { name: "1 DNS failure event", exact: true });
  const showDiagnostics = async () => {
    await diagnostics.waitFor();
    if (!(await dns.isVisible())) {
      await diagnostics.click();
    }
  };
  await tab("DNS").click();
  const lookupEvents = captures
    .getByRole("region", { name: "Name lookups (DNS)", exact: true })
    .getByRole("button", { name: "Supporting events", exact: true });
  const search = captures.getByRole("searchbox", { name: "Search events", exact: true });
  const eventType = captures.getByLabel("Event type");
  await lookupEvents.first().press("Enter");
  await page.waitForFunction(
    () => JSON.stringify(globalThis.__workspaceFixture.lastNetlogQuery?.query.records) === "[0,1]",
  );
  await history.locator(".record-toggle").first().click();
  await dependency.click();
  await captures.getByText("Source 14", { exact: true }).waitFor();
  await backToEvents.click();
  await captures.getByText("Records supporting this finding", { exact: true }).waitFor();
  await captures.getByText("2 events", { exact: true }).waitFor();
  await search.fill("DNS_TRANSACTION_QUERY");
  await eventType.selectOption("dns");
  await captures.getByText("No matching events.", { exact: true }).waitFor();
  await captures.getByRole("button", { name: "Search all events", exact: true }).press("Enter");
  await captures.getByText("25 events", { exact: true }).waitFor();
  assert.equal(await search.inputValue(), "DNS_TRANSACTION_QUERY");
  assert.equal(await eventType.inputValue(), "dns");
  await page.keyboard.press("Escape");
  await lookupEvents.first().waitFor();
  await search.waitFor({ state: "hidden" });

  const sourceEvents = captures
    .getByRole("region", { name: "Name lookups (DNS)", exact: true })
    .getByRole("button", { name: "Full source history", exact: true })
    .first();
  await sourceEvents.press("Enter");
  await history.locator(".record-toggle").first().click();
  await history.getByText("Name lookup failed", { exact: true }).waitFor();
  assert.equal(await captures.getByText("Request startup finished", { exact: true }).count(), 0);
  await page.keyboard.press("Escape");
  await sourceEvents.and(captures.locator("button:focus")).waitFor();
  await sourceEvents.press("Enter");
  await history.locator(".record-toggle").first().click();
  await dependency.click();
  await history.getByRole("button", { name: "Back to previous source" }).waitFor();
  await captures.getByRole("button", { name: "Back to DNS" }).click();
  await sourceEvents.and(captures.locator("button:focus")).waitFor();
  await sourceEvents.press("Enter");
  await history.locator(".record-toggle").first().click();
  await dependency.click();
  await history.getByRole("button", { name: "Back to previous source" }).waitFor();
  await search.fill("type:HOST_RESOLVER");
  await search.press("Enter");
  await dnsSource.waitFor();
  await page.keyboard.press("Escape");
  await sourceEvents.and(captures.locator("button:focus")).waitFor();
  await tab("Connections").click();

  const wideViewport = page.viewportSize();
  await page.setViewportSize({ width: 1280, height: 800 });
  const connectionDetails = captures.getByText("Connection details", { exact: true });
  await connectionDetails.waitFor();
  const connections = captures.getByRole("region", { name: "Connections", exact: true });
  await connections.getByText(`SOCKET ${socketSourceId}`, { exact: true }).waitFor();
  await connections.locator(".finding").getByText("Pending", { exact: true }).waitFor();
  const connectionSourceEvents = connections.getByRole("button", {
    name: "Full source history",
    exact: true,
  });
  await connectionSourceEvents.press("Enter");
  await history.locator(".record-toggle").first().click();
  await history.getByText("Related source SOCKET " + adjacentSocketId, { exact: true }).waitFor();
  assert.equal(
    await history
      .getByText("SOCKET " + adjacentSocketId + " · PHASE_COMPLETE", { exact: true })
      .count(),
    0,
  );
  await search.fill("unsubmitted.example");
  await captures.getByRole("checkbox", { name: "Include original JSON" }).check();
  await history.getByRole("button", { name: "Related source SOCKET " + adjacentSocketId }).click();
  await history.getByRole("button", { name: "Back to previous source" }).click();
  await history.getByText("Related source SOCKET " + adjacentSocketId, { exact: true }).waitFor();
  assert.equal(await search.inputValue(), "unsubmitted.example");
  assert.equal(
    await captures.getByRole("checkbox", { name: "Include original JSON" }).isChecked(),
    true,
  );
  await page.keyboard.press("Escape");
  await connectionSourceEvents.and(captures.locator("button:focus")).waitFor();
  const connectionEvents = connections.getByRole("button", {
    name: "Supporting events",
    exact: true,
  });
  await connectionEvents.press("Enter");
  await captures.getByText("Records supporting this finding", { exact: true }).waitFor();
  await page.setViewportSize({ width: 600, height: 600 });
  await page.keyboard.press("Escape");
  await connectionEvents.and(captures.locator("button:focus")).waitFor();
  assert.ok(
    await connectionEvents.evaluate((button) => {
      const trigger = button.getBoundingClientRect();
      const scroller = button.closest(".capture-details-scroll").getBoundingClientRect();
      return trigger.top >= scroller.top && trigger.bottom <= scroller.bottom;
    }),
    "Back should reveal the focused Connection finding when the overview stacks",
  );
  if (wideViewport) {
    await page.setViewportSize(wideViewport);
  }
  await connectionDetails.click();

  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    const event = state.netlogEvents.find((row) => row.eventType === "DNS_TRANSACTION_QUERY");
    state.netlogEventsBeforeSummaryReturn = state.netlogEvents;
    state.netlogEvents = state.netlogEvents.concat(
      Array.from({ length: 49 }, (_, offset) => ({
        ...event,
        index: state.netlogEvents.length + offset,
      })),
    );
  });
  await tab("Events").click();
  await captures.getByRole("button", { name: "Search all events" }).click();
  await search.fill("DNS_TRANSACTION_QUERY");
  await eventType.selectOption("dns");
  const summaryPage = captures.getByText("74 events", { exact: true });
  await summaryPage.waitFor();
  await history.locator(".record-toggle").first().press("End");
  await history.locator('[data-position="73"]').waitFor();
  await tab("DNS").click();
  await captures.locator(".finding-row:visible:not([open]) > summary").last().click();
  const scrolledLookup = lookupEvents.last();
  await scrolledLookup.focus();
  const captureScroll = captures.locator(".capture-details-scroll");
  const lookupTop = await scrolledLookup.evaluate((button) => {
    const scroller = button.closest(".capture-details-scroll");
    scroller.scrollTop +=
      button.getBoundingClientRect().top - scroller.getBoundingClientRect().top - 10;
    return scroller.scrollTop;
  });
  assert.ok(lookupTop > 0);
  await page.keyboard.press("Enter");
  await captures.getByText("Records supporting this finding", { exact: true }).waitFor();
  await captures.getByText("1 event", { exact: true }).waitFor();
  await page.evaluate(() => {
    globalThis.__workspaceFixture.deferNetlogSearch = "DNS_TRANSACTION_QUERY";
  });
  await page.keyboard.press("Escape");
  await scrolledLookup.and(captures.locator("button:focus")).waitFor();
  assert.equal(await captureScroll.evaluate((element) => element.scrollTop), lookupTop);
  await tab("Events").click();
  await captures.getByText("Loading recorded events…", { exact: true }).waitFor();
  assert.equal(await search.inputValue(), "DNS_TRANSACTION_QUERY");
  assert.equal(await eventType.inputValue(), "dns");
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.deferNetlogSearch = null;
    state.releaseNetlogSearch();
  });
  await summaryPage.waitFor();
  await history.locator('.record-toggle[data-position="73"]').click();
  await captures.getByText("Record 77 ·", { exact: false }).waitFor();
  await search.fill("unsubmitted.example");
  await tab("Overview").click();
  await showDiagnostics();
  await dns.press("Enter");
  const backToSummary = captures.getByRole("button", { name: "Back to Overview" });
  await backToSummary.waitFor();
  await captures
    .locator("netlog-diagnostics")
    .first()
    .evaluate(async (browser) => {
      const view = structuredClone(browser.bookmark());
      browser.changeTab("Events");
      await browser.$whenRendered();
      await browser.restoreBookmark(view);
    });
  await backToSummary.click();
  await tab("Overview").and(captures.locator("button:focus")).waitFor();
  assert.equal(await tab("Overview").getAttribute("aria-selected"), "true");
  await tab("Events").click();
  assert.equal(await search.inputValue(), "unsubmitted.example");
  assert.equal(await eventType.inputValue(), "dns");
  await summaryPage.waitFor();
  await history.evaluate((pane) => pane.scrollTo(0, pane.scrollHeight * 0.47));
  const reading = history.locator('.record-toggle[data-position="42"]');
  await reading.click();
  await reading.evaluate((row) => row.scrollIntoView({ block: "center" }));
  const readingOffset = () =>
    reading.evaluate(
      (row) =>
        row.getBoundingClientRect().top -
        row.closest(".source-history").getBoundingClientRect().top,
    );
  const settleReading = () =>
    history.evaluate(async (pane) => {
      await pane.closest("netlog-diagnostics").$whenRendered();
      await new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve)));
    });
  await settleReading();
  const readingTop = await readingOffset();
  assert.ok(await history.evaluate((el) => el.scrollTop > 0));
  await tab("Timeline").click();
  await tab("Events").click();
  await reading.and(captures.locator('[aria-expanded="true"]')).waitFor();
  await page.waitForFunction(
    () => !document.querySelector("app-shell").traffic.metadataEventBrowser.restoringScroll,
  );
  await settleReading();
  assert.ok(
    Math.abs((await readingOffset()) - readingTop) < 4,
    "Back should restore the same row and offset",
  );
  if (wideViewport) {
    await tab("Events").press("ArrowRight");
    await page.setViewportSize({ width: 800, height: 600 });
    await tab("Timeline").press("ArrowLeft");
    await reading.and(captures.locator('[aria-expanded="true"]')).waitFor();
    assert.ok(
      await reading.evaluate((row) => {
        const bounds = row.getBoundingClientRect();
        const header = row.closest("netlog-diagnostics").querySelector(".details-bar");
        const scroller = row.closest(".capture-details-scroll");
        return (
          bounds.top >= header.getBoundingClientRect().bottom &&
          bounds.bottom <= scroller.getBoundingClientRect().bottom
        );
      }),
      "Returning to Events after resizing should keep the expanded event in view",
    );
    await page.setViewportSize(wideViewport);
  }
  await reading.click();
  // A new draft while the page is loading takes precedence over the saved position.
  await tab("Timeline").click();
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.releaseNetlogSearch = null;
    state.deferNetlogSearch = "DNS_TRANSACTION_QUERY";
  });
  await tab("Events").click();
  await page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseNetlogSearch);
  await search.fill("a newer draft");
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.deferNetlogSearch = null;
    state.releaseNetlogSearch();
  });
  await history.locator(".record-toggle").first().waitFor();
  await search.and(captures.locator(":focus")).waitFor();
  assert.equal(await search.inputValue(), "a newer draft");
  assert.equal(await captureScroll.evaluate((el) => el.scrollTop), 0);
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.netlogEvents = state.netlogEventsBeforeSummaryReturn;
    state.releaseNetlogSearch = null;
    state.netlogSearchReturned = false;
  });
  await search.fill("");
  await eventType.selectOption("");
  await captures.getByText("29 events", { exact: true }).waitFor();
  await tab("Overview").click();
  await showDiagnostics();
  await dns.focus();
  await page.keyboard.press("Enter");
  await search.waitFor();
  assert.equal(await search.evaluate((node) => node.getRootNode().activeElement === node), true);
  await page.waitForFunction(
    () => globalThis.__workspaceFixture.lastNetlogQuery?.query.failuresOnly,
  );
  const row = captures
    .locator(".evidence-list li")
    .filter({ hasText: "HOST_RESOLVER_MANAGER_REQUEST" });
  await history.locator(".record-toggle").first().click();
  await row.waitFor();
  await row.getByText("Name lookup failed", { exact: true }).waitFor();
  assert.equal(await originalReads(), 2, "No extra original records should be read on navigation");
  const rawToggle = row.getByRole("button", { name: "Original JSON", exact: true });
  assert.equal(await rawToggle.getAttribute("aria-expanded"), "false");
  await page.evaluate(() => (globalThis.__workspaceFixture.deferNetlogRawEvent = true));
  await rawToggle.click();
  await page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseNetlogRawEvent);
  const hiddenRead = await page.evaluate(() => globalThis.__workspaceFixture.lastNetlogRawRead);
  assert.equal(typeof hiddenRead.searchId, "string");
  await row.getByRole("button", { name: "Original JSON", exact: true }).click();
  await page.waitForFunction(({ traceId, searchId }) => {
    const canceled = globalThis.__workspaceFixture.lastCanceledNetlogRead;
    return canceled?.traceId === traceId && canceled.searchId === searchId;
  }, hiddenRead);
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.deferNetlogRawEvent = false;
    state.releaseNetlogRawEvent();
    state.releaseNetlogRawEvent = null;
  });
  await page.evaluate(() => {
    globalThis.__workspaceFixture.shortEvent = true;
  });
  await rawToggle.click();
  await row.getByText(/<literal event>/).waitFor();
  const more = row.getByRole("button", { name: "Show full event" });
  await page.evaluate(() => (globalThis.__workspaceFixture.deferNetlogRawEvent = true));
  await more.click();
  await page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseNetlogRawEvent);
  const pending = await page.evaluate(() => globalThis.__workspaceFixture.lastNetlogRawRead);
  await row.getByRole("button", { name: "Cancel", exact: true }).click();
  await page.waitForFunction(
    ({ searchId }) => globalThis.__workspaceFixture.lastCanceledNetlogRead?.searchId === searchId,
    pending,
  );
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.deferNetlogRawEvent = false;
    state.releaseNetlogRawEvent();
    state.releaseNetlogRawEvent = null;
  });
  await more.press("Enter");
  await row.getByText("Full original event ✓").waitFor();
  await row.getByRole("button", { name: "Next page" }).click();
  await row.getByText("Final <literal> page").waitFor();
  await page.screenshot({ path: resolve(root, "../../../target/ui-check/netlog-expanded.png") });
  await row.getByRole("button", { name: "Previous page" }).press("Enter");
  await row.getByText("Full original event ✓").waitFor();
  await row.getByRole("button", { name: "Show preview" }).click();
  await row.getByText(/<literal event>/).waitFor();
  await page.evaluate(() => {
    globalThis.__workspaceFixture.shortEvent = false;
  });
  assert.equal(
    await row
      .getByRole("button", { name: "Original JSON", exact: true })
      .getAttribute("aria-expanded"),
    "true",
  );
  await page.screenshot({
    path: resolve(root, "../../../target/ui-check/netlog-details-wide.png"),
  });
  await page.setViewportSize({ width: 800, height: 600 });
  await page.screenshot({
    path: resolve(root, "../../../target/ui-check/netlog-details-compact.png"),
  });
  const bounds = await captures.boundingBox();
  assert.ok(bounds.width < 800 && bounds.height < 600);
  const link = row.getByRole("button", { name: "Request 14:1", exact: true });
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.savedTiming = {
      "NetLog source": "14",
      "NetLog elapsed (ms)": "Unavailable",
    };
    state.performance = {
      points: [],
      transports: [
        {
          leg: "upstream",
          connectionId: "13",
          peer: "192.0.2.1:443",
          tlsVersion: "TLS 1.3",
          outcome: "unavailable",
          sampledOffsetMicros: 0,
        },
      ],
    };
  });
  await link.click();
  await request.getByRole("tab", { name: "Connection", exact: true }).click();
  await request.getByRole("heading", { name: "Connections from the browser log" }).waitFor();
  await request.getByText("Browser connection", { exact: true }).click();
  await request.getByText("Outcome not recorded · Source 13", { exact: true }).waitFor();
  await request.getByText("192.0.2.1:443", { exact: true }).waitFor();
  await request.getByRole("button", { name: "Reload details", exact: true }).waitFor();
  await request.getByText("No certificate details were recorded.", { exact: true }).waitFor();
  assert.equal(await request.getByRole("combobox", { name: "Certificate connection" }).count(), 0);
  assert.equal(await request.getByText(/sample at|About these measurements/).count(), 0);
  await page.screenshot({
    path: resolve(root, "../../../target/ui-check/netlog-connection-compact.png"),
  });
  await request.getByRole("tab", { name: "Capture source", exact: true }).click();
  await request.getByText("Cookie excluded from request", { exact: true }).waitFor();
  await request
    .getByText("Requires a secure connection (EXCLUDE_SECURE_ONLY)", { exact: true })
    .waitFor();
  for (const text of [
    "Browser HTTPS upgrade",
    "103 Early Hints",
    "Request hop 1 in the original capture.",
  ]) {
    await request.getByText(text, { exact: true }).waitFor();
  }
  const finding = request.getByRole("button", {
    name: "Cookie excluded from request",
    exact: true,
  });
  await finding.press("Enter");
  const supporting = request.getByRole("searchbox", { name: "Search events", exact: true });
  await supporting.waitFor();
  await request.getByText("Records supporting this finding").waitFor();
  assert.equal(await request.getByRole("heading", { name: "Name lookups (DNS)" }).count(), 0);
  assert.equal(
    await supporting.evaluate((node) => node === node.getRootNode().activeElement),
    true,
  );
  const requestEventType = request.getByLabel("Event type");
  await supporting.fill("DNS_TRANSACTION_QUERY");
  await requestEventType.selectOption("dns");
  await request.getByText("No matching events.", { exact: true }).waitFor();
  await request.getByRole("button", { name: "Search all events", exact: true }).press("Enter");
  await request.getByText("25 events", { exact: true }).waitFor();
  assert.equal(await supporting.inputValue(), "DNS_TRANSACTION_QUERY");
  assert.equal(await requestEventType.inputValue(), "dns");
  const requestHistory = request
    .getByRole("button", { name: "Source history", exact: true })
    .first();
  await request.locator(".record-toggle").first().click();
  await requestHistory.press("Enter");
  await request.locator('.record-toggle[aria-expanded="true"]:focus').waitFor();
  await request.getByText("Time from capture start", { exact: true }).waitFor();
  await request.getByRole("button", { name: "Collapse events", exact: true }).press("Enter");
  assert.equal(await request.locator('.record-toggle[aria-expanded="true"]').count(), 0);
  await request.getByRole("button", { name: "Expand events", exact: true }).press("Enter");
  assert.equal(await request.locator('.record-toggle[aria-expanded="false"]').count(), 0);
  await request.getByRole("button", { name: "Back to events", exact: true }).click();
  await requestHistory.and(request.locator(":focus")).waitFor();
  await page.keyboard.press("Escape");
  await supporting.waitFor({ state: "hidden" });
  assert.equal(await finding.evaluate((node) => node === node.getRootNode().activeElement), true);
  assert.equal(
    await request.getByRole("tab", { name: "Capture source" }).getAttribute("aria-selected"),
    "true",
  );
  await request.getByRole("button", { name: "Back to capture details", exact: true }).click();
  assert.equal(await link.evaluate((node) => node === node.getRootNode().activeElement), true);
  await row.getByText(/<literal event>/).waitFor();
  await page.evaluate(() => {
    globalThis.__workspaceFixture.deferNetlogSearch = "HOST_RESOLVER_MANAGER_REQUEST";
  });
  await search.fill("HOST_RESOLVER_MANAGER_REQUEST");
  await search.press("Enter");
  await page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseNetlogSearch);
  await captures.getByText("Loading recorded events…", { exact: true }).waitFor();
  await row.waitFor({ state: "hidden" });
  await search.fill("missing.example");
  await search.press("Enter");
  await captures.getByText("No matching events.", { exact: true }).waitFor();
  await page.evaluate(() => globalThis.__workspaceFixture.releaseNetlogSearch());
  await page.waitForFunction(() => globalThis.__workspaceFixture.netlogSearchReturned);
  assert.equal(await row.count(), 0, "A late event search replaced the newer empty result");
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.deferNetlogSearch = null;
    state.failNetlogSearch = "HOST_RESOLVER_MANAGER_REQUEST";
  });
  await search.fill("HOST_RESOLVER_MANAGER_REQUEST");
  await search.press("Enter");
  await captures.getByText(/Recorded events unavailable/).waitFor();
  await captures.getByRole("button", { name: "Retry", exact: true }).press("Enter");
  await history.locator(".record-toggle").first().waitFor();
  assert.equal(await search.evaluate((node) => node === node.getRootNode().activeElement), true);
  await history.locator(".record-toggle").first().click();
  assert.equal(await rawToggle.getAttribute("aria-expanded"), "false");
  await captures.getByLabel("Event type").selectOption("request");
  const originalSearch = captures.getByRole("checkbox", { name: "Include original JSON" });
  await originalSearch.check();
  await search.fill("q".repeat(300));
  await search.press("Enter");
  await page.waitForFunction(() => {
    const query = globalThis.__workspaceFixture.lastNetlogQuery.query;
    return query.includeOriginal && query.search.length === 300;
  });
  await originalSearch.uncheck();
  await page.evaluate(() => {
    const event = globalThis.__workspaceFixture.netlogEvents.find(
      (row) => row.eventType === "URL_REQUEST_START_JOB",
    );
    event.requests = Array.from({ length: 33 }, (_, i) => ({
      id: String(i + 1),
      originalId: String(i + 1) + ":1",
    }));
  });
  await search.fill("URL_REQUEST_START_JOB");
  await search.press("Enter");
  await history.locator(".record-toggle").first().click();
  await captures.getByText("Request startup finished", { exact: true }).waitFor();
  await captures.getByRole("button", { name: "Show more requests", exact: true }).click();
  await captures.getByRole("button", { name: "Request 33:1", exact: true }).waitFor();
  // Keep the expanded second page when a detached capture receives a
  // link update. A second change can arrive before the first read completes.
  await captures
    .locator("netlog-diagnostics")
    .first()
    .evaluate((browser) => {
      const state = globalThis.__workspaceFixture;
      state.deferNetlogSearch = "";
      state.releaseNetlogSearch = null;
      browser.requestLinksChanged();
    });
  await page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseNetlogSearch);
  await captures
    .locator("netlog-diagnostics")
    .first()
    .evaluate((browser) => {
      const state = globalThis.__workspaceFixture;
      const event = state.netlogEvents.find((row) => row.eventType === "URL_REQUEST_START_JOB");
      event.requests = [...event.requests.slice(1), { id: "34", originalId: "34:1" }];
      browser.requestLinksChanged();
      state.deferNetlogSearch = null;
      state.releaseNetlogSearch();
      state.releaseNetlogSearch = null;
    });
  await captures.getByRole("button", { name: "Request 34:1", exact: true }).waitFor();
  assert.equal(await captures.getByRole("button", { name: "Request 1:1", exact: true }).count(), 0);
  assert.equal(await search.inputValue(), "URL_REQUEST_START_JOB");
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    const event = state.netlogEvents.find((row) => row.eventType === "URL_REQUEST_START_JOB");
    const links = event.requests;
    event.requests = [];
    state.netlogEventsBeforePaging = state.netlogEvents;
    state.netlogEvents = Array.from({ length: 74 }, (_, index) => ({
      ...event,
      index,
      requests: index === 0 || index === 73 ? links : [],
    }));
    state.netlogShortRead = true;
  });
  await search.press("Enter");
  await captures.getByText("74 events", { exact: true }).waitFor();
  const firstRow = history.locator('[data-position="0"]');
  await firstRow.waitFor();
  assert.ok((await history.locator(".record-toggle").count()) < 50);
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.releaseNetlogSearch = null;
    state.deferNetlogSearch = "URL_REQUEST_START_JOB";
  });
  await firstRow.press("End");
  await page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseNetlogSearch);
  await firstRow.and(history.locator(":focus")).waitFor();
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.deferNetlogSearch = null;
    state.releaseNetlogSearch();
  });
  const lastRow = history.locator('[data-position="73"]');
  await lastRow.and(history.locator(":focus")).waitFor();
  await lastRow.press("ArrowUp");
  await history.locator('[data-position="72"]:focus').press("PageUp");
  await history.locator(".record-toggle:focus").press("Home");
  await firstRow.and(history.locator(":focus")).waitFor();
  await captures.getByRole("button", { name: "Expand events", exact: true }).click();
  await firstRow.press("End");
  await lastRow.and(history.locator('[aria-expanded="true"]:focus')).waitFor();
  assert.ok(
    await lastRow.evaluate((button) => {
      const row = button.getBoundingClientRect();
      const pane = button.closest(".source-history").getBoundingClientRect();
      const header = button.closest(".source-history").querySelector(".record-controls");
      return (
        row.top >= Math.max(pane.top, header.getBoundingClientRect().bottom) &&
        row.top < pane.bottom
      );
    }),
    "End should reveal the focused header of a tall event",
  );
  await lastRow.click();
  await lastRow.press("Home");
  await firstRow.and(history.locator('[aria-expanded="true"]:focus')).waitFor();
  await firstRow.press("End");
  await lastRow.and(history.locator('[aria-expanded="false"]:focus')).waitFor();
  await captures.getByRole("button", { name: "Expand events", exact: true }).click();
  await captures.getByRole("button", { name: "Collapse events", exact: true }).click();
  await lastRow.press("Home");
  await firstRow.and(history.locator('[aria-expanded="false"]:focus')).waitFor();
  // A failed virtual read retries the requested destination. A link read
  // finishing offscreen must release the controls on the new rows.
  await firstRow.click();
  const moreLinks = history.getByRole("button", { name: "Show more requests", exact: true });
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.releaseNetlogSearch = null;
    state.deferNetlogMore = true;
    state.failNetlogSearch = "URL_REQUEST_START_JOB";
  });
  await moreLinks.click();
  await page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseNetlogSearch);
  await firstRow.press("End");
  await captures.getByRole("button", { name: "Retry", exact: true }).click();
  await lastRow.and(history.locator(":focus")).waitFor();
  await lastRow.click();
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.deferNetlogMore = false;
    state.releaseNetlogSearch();
  });
  await moreLinks.click();
  await history.getByRole("button", { name: "Request 34:1", exact: true }).waitFor();
  await lastRow.press("Home");
  await firstRow.and(history.locator('[aria-expanded="true"]:focus')).waitFor();
  await firstRow.click();
  // Shift-select across windows, then replace the anchor before the range
  // arrives. A late reply must not overwrite an equally sized selection.
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    const event = state.netlogEvents[0];
    state.netlogEvents = Array.from({ length: 150 }, (_, index) => ({
      ...event,
      sourceId: index + 1,
      index,
    }));
  });
  await captures.getByRole("button", { name: "Sources", exact: true }).click();
  const startSource = sourceList.locator('[data-position="0"]');
  const endSource = sourceList.locator('[data-position="149"]');
  const clearSelected = captures.getByRole("button", { name: "Clear source selection" });
  await startSource.click({ modifiers: ["Control"] });
  await startSource.press("End");
  await endSource.and(sourceList.locator(":focus")).waitFor();
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.releaseNetlogSearch = null;
    state.netlogSearchReturned = false;
    state.deferNetlogSearch = "URL_REQUEST_START_JOB";
  });
  await endSource.click({ modifiers: ["Shift"] });
  await page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseNetlogSearch);
  await clearSelected.click();
  await endSource.click({ modifiers: ["Shift"] });
  await captures.getByRole("button", { name: "Compare (1)", exact: true }).waitFor();
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.deferNetlogSearch = null;
    state.releaseNetlogSearch();
  });
  await page.waitForFunction(() => globalThis.__workspaceFixture.netlogSearchReturned);
  await endSource.press("Home");
  await startSource.and(sourceList.locator(":focus")).waitFor();
  assert.equal(await sourceList.getByRole("checkbox", { checked: true }).count(), 0);
  await clearSelected.click();
  await captures.getByRole("button", { name: "Chronological", exact: true }).click();
  await firstRow.waitFor();
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.netlogEvents = state.netlogEventsBeforePaging;
    state.netlogShortRead = false;
  });
  await page.keyboard.press("Escape");
  await captures.getByRole("button", { name: "Back to Overview" }).waitFor({ state: "hidden" });
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.releaseNetlogSearch = null;
    state.netlogSearchReturned = false;
    state.deferNetlogFailures = "dns";
  });
  await showDiagnostics();
  await dns.press("Enter");
  await page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseNetlogSearch);
  const failureSearch = await page.evaluate(
    () => globalThis.__workspaceFixture.lastNetlogQuery.query.searchId,
  );
  await captures.getByRole("button", { name: "Close", exact: true }).press("Escape");
  await dns.waitFor();
  assert.equal(await dns.evaluate((node) => node === node.getRootNode().activeElement), true);
  await search.waitFor({ state: "hidden" });
  await page.waitForFunction(
    (id) => globalThis.__workspaceFixture.lastCanceledNetlogRead?.searchId === id,
    failureSearch,
  );
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.deferNetlogFailures = null;
    state.releaseNetlogSearch();
  });
  await page.waitForFunction(() => globalThis.__workspaceFixture.netlogSearchReturned);
  // A failed resume should keep the draft and expanded event for retry.
  await tab("Events").click();
  await search.fill("HOST_RESOLVER_MANAGER_REQUEST");
  await eventType.selectOption("dns");
  await search.press("Enter");
  await history.locator(".record-toggle").first().click();
  await row.waitFor();
  await rawToggle.click();
  await row.getByText(/<literal event>/).waitFor();
  await tab("DNS").click();
  await scrolledLookup.press("Enter");
  await captures.getByText("Records supporting this finding", { exact: true }).waitFor();
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.failNetlogSearch = "HOST_RESOLVER_MANAGER_REQUEST";
    state.deferNetlogRawEvent = true;
  });
  await page.keyboard.press("Escape");
  await scrolledLookup.and(captures.locator("button:focus")).waitFor();
  await tab("Events").click();
  await captures.getByText(/Recorded events unavailable/).waitFor();
  assert.equal(await search.inputValue(), "HOST_RESOLVER_MANAGER_REQUEST");
  await captures.getByRole("button", { name: "Retry", exact: true }).click();
  await row.getByText("Loading original event…", { exact: true }).waitFor();
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.deferNetlogRawEvent = false;
    state.releaseNetlogRawEvent();
  });
  await row.getByText(/<literal event>/).waitFor();

  await page.keyboard.press("Escape");
  await captures.waitFor({ state: "hidden" });
  assert.equal(await action.evaluate((node) => node === node.getRootNode().activeElement), true);
  assert.deepEqual(
    await page.evaluate(() => {
      const traffic = document.querySelector("app-shell").traffic;
      return {
        selected: traffic.selectedSessionId,
        filter: traffic.searchText,
        top: traffic.sessionScroller.scrollTop,
      };
    }),
    origin,
  );
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    const imported = state.sessions.find((session) => session.id === "imported-trace-0");
    imported.url = "https://example.test/long?…";
    imported.urlTruncated = true;
    state.shortTextBody = true;
    state.shortRequestStages = true;
    state.fullHeaders = [
      {
        index: 0,
        name: "X-Long",
        value: "Short header",
        truncated: true,
        binary: false,
        sensitive: false,
        valueBytes: 3000,
        fieldBytes: 3010,
      },
    ];
    state.completeCopiedUrl = "https://example.test/long?" + "q".repeat(70_000);
  });
  await traffic.getByRole("searchbox", { name: "Filter or search traffic" }).fill("");
  await traffic.locator("#session-imported-trace-0").click();
  await page.waitForFunction(
    () =>
      document.querySelector("app-shell").traffic.selectedUrlText === "https://example.test/long?…",
  );
  await page.setViewportSize({ width: 1280, height: 800 });
  const headers = traffic.locator('message-inspector[side="request"]').first();
  await headers.getByRole("button", { name: "Show full header", exact: true }).press("Enter");
  await headers.getByText("X-Long: Full <literal> header", { exact: true }).waitFor();
  await page.screenshot({ path: resolve(root, "../../../target/ui-check/header-expanded.png") });
  await headers.evaluate((inspector) => inspector.updateMessage());
  await headers.getByText("X-Long: Full <literal> header", { exact: true }).waitFor();
  await headers.getByRole("button", { name: "Show preview", exact: true }).click();
  const stage = headers.getByRole("combobox", { name: "Message stage" });
  await stage.selectOption("upstream-request");
  await headers.getByRole("button", { name: "Show full URL", exact: true }).click();
  await headers.getByText("https://example.test/upstream-request/end", { exact: true }).waitFor();
  await stage.selectOption("client-request");
  await headers.getByRole("button", { name: "Show full method", exact: true }).press("Enter");
  await headers.getByText("EXTENSION-client-request", { exact: true }).waitFor();
  assert.equal(
    await headers.getByText("https://example.test/upstream-request/end", { exact: true }).count(),
    0,
  );
  await headers.getByRole("button", { name: "Show preview", exact: true }).click();
  await headers.getByRole("button", { name: "Raw data", exact: true }).click();
  await headers.getByRole("button", { name: "Show full raw data", exact: true }).press("Enter");
  await headers.getByText("Failed at <proxy> · end of message", { exact: true }).waitFor();
  await headers.getByRole("button", { name: "Headers", exact: true }).click();
  const body = traffic.locator('message-inspector[side="response"]').first();
  await body.getByRole("button", { name: "Show full text", exact: true }).press("Enter");
  await body.getByText("First body page", { exact: true }).waitFor();
  await body.getByRole("button", { name: "Next page" }).click();
  await body.getByText("Final text <literal>", { exact: true }).waitFor();
  assert.equal(await body.locator("body-source-viewer").isVisible(), false);
  await page.screenshot({ path: resolve(root, "../../../target/ui-check/body-expanded.png") });
  await body.getByRole("button", { name: "Show preview", exact: true }).click();
  await body.evaluate(async (inspector) => {
    const state = globalThis.__workspaceFixture;
    delete state.shortTextBody;
    state.bodyOverride = {
      mediaType: "application/octet-stream",
      contentCodings: ["gzip"],
      availability: "complete",
    };
    state.decodedHexSize = 33 * 1024 * 1024;
    await inspector.inspectBody();
  });
  const expandHex = body.getByRole("button", { name: "Show full hex", exact: true });
  await expandHex.press("Enter");
  const collapseHex = body.getByRole("button", { name: "Show preview", exact: true });
  await collapseHex.waitFor();
  assert.deepEqual(
    await body.evaluate((inspector) => [
      inspector.hexPreview.bytes.length,
      inspector.hexPreview.source.decoded,
      inspector.hexPreview.source.totalBytes,
      inspector.bodyLimit.value,
    ]),
    [65536, true, String(33 * 1024 * 1024), "262144"],
  );
  await page.screenshot({
    path: resolve(root, "../../../target/ui-check/decoded-hex-expanded.png"),
  });
  await collapseHex.click();
  await expandHex.waitFor();
  assert.equal(await body.evaluate((inspector) => inspector.hexPreview.bytes.length), 262144);
  await body.evaluate(async (inspector) => {
    delete globalThis.__workspaceFixture.decodedHexSize;
    delete globalThis.__workspaceFixture.bodyOverride;
    await inspector.inspectBody();
  });
  await page.evaluate(() => {
    delete globalThis.__workspaceFixture.fullHeaders;
  });
  await traffic.getByTitle("Show URL preview", { exact: true }).click();
  const urlPopover = traffic.locator("#selected-url-full");
  await urlPopover.getByRole("button", { name: "Show full URL", exact: true }).click();
  await urlPopover.getByRole("button", { name: "Show preview" }).waitFor();
  assert.equal(
    await urlPopover.locator("pre").textContent(),
    "https://example.test/long?" + "q".repeat(70_000),
  );
  await urlPopover.getByRole("button", { name: "Copy URL", exact: true }).click();
  await page.waitForFunction(
    async () =>
      (await navigator.clipboard.readText()) === globalThis.__workspaceFixture.completeCopiedUrl,
  );
  await page.keyboard.press("Escape");
  assert.equal(
    await page.evaluate(async () => {
      const state = globalThis.__workspaceFixture;
      const workspace = document.querySelector("app-shell").traffic;
      state.completeCopiedUrl += "&from=menu";
      await workspace.copySelectedUrl(true);
      const copied = (await navigator.clipboard.readText()) === state.completeCopiedUrl;
      delete state.completeCopiedUrl;
      return copied;
    }),
    true,
    "The request menu copied the inspector preview",
  );
  assert.equal(
    await page.evaluate(async () => {
      const workspace = document.querySelector("app-shell").traffic;
      const id = "imported-trace-0";
      const row = workspace.rowCache.get(id);
      const url = "https://example.test/long?" + "x".repeat(4000);
      workspace.rowCache.set(id, { ...row, url, urlTruncated: false });
      try {
        await workspace.inspectTimeline(new CustomEvent("inspect", { detail: id }));
        await workspace.copyUrl();
        return (await navigator.clipboard.readText()) === url;
      } finally {
        workspace.rowCache.set(id, row);
      }
    }),
    true,
    "Timeline copied the inspector preview instead of the complete row URL",
  );
  // A detached Request link must not open its dialog after newer navigation.
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    const shell = document.querySelector("app-shell");
    state.deferFocus = true;
    state.releaseFocus = null;
    state.pendingCaptureLink = shell.followCaptureRequest(shell.traffic.selectedSessionId, false);
  });
  await page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseFocus);
  await page.evaluate(async () => {
    const state = globalThis.__workspaceFixture;
    await document.querySelector("app-shell").activateView("traffic");
    state.releaseFocus();
    await state.pendingCaptureLink;
    state.pendingCaptureLink = null;
    state.focusPending = false;
  });
  assert.equal(await request.isVisible(), false);
  await traffic.getByRole("button", { name: "Details…", exact: true }).click();
  await request.getByRole("button", { name: "Show full URL", exact: true }).click();
  await request.getByText("https://example.test/client-request/end", { exact: true }).waitFor();
  await request.getByRole("button", { name: "Show preview", exact: true }).click();
  await request.getByRole("button", { name: "Show full method", exact: true }).click();
  await request.getByText("EXTENSION-client-request", { exact: true }).waitFor();
  await page.screenshot({
    path: resolve(root, "../../../target/ui-check/details-method-expanded.png"),
  });
  await request.getByRole("button", { name: "Show preview", exact: true }).click();
  await page.evaluate(() => delete globalThis.__workspaceFixture.shortRequestStages);
  await request.getByRole("tab", { name: "Capture source", exact: true }).click();
  const sourceAction = request.getByRole("button", { name: "View capture details", exact: true });
  const reviewRelatedRequest = async () => {
    await sourceAction.click();
    await captures.getByRole("heading", { name: "netlog.json.gz", exact: true }).waitFor();
    await tab("Events").click();
    await captures.getByRole("button", { name: "Chronological" }).click();
    await captures.getByRole("button", { name: "Expand events" }).click();
    await captures.getByRole("button", { name: "Request 14:1", exact: true }).first().click();
    await request.getByRole("button", { name: "Back to capture details", exact: true }).click();
  };
  await reviewRelatedRequest();
  await captures.getByRole("button", { name: "Close", exact: true }).click();
  await request.getByRole("tab", { name: "Capture source", selected: true, exact: true }).waitFor();
  await sourceAction.and(request.locator("button:focus")).waitFor();

  for (const [tabName, interaction] of [
    ["Connection", "click"],
    ["Timings", "focus"],
  ]) {
    await reviewRelatedRequest();
    await page.evaluate(() => {
      const state = globalThis.__workspaceFixture;
      state.releaseNetlogSessionDetail = null;
      state.deferNetlogSessionDetail = "imported-trace-0";
    });
    await captures.getByRole("button", { name: "Close", exact: true }).click();
    await page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseNetlogSessionDetail);
    const returningTab = request.getByRole("tab", { name: tabName, exact: true });
    await returningTab[interaction]();
    await page.evaluate(() => {
      const state = globalThis.__workspaceFixture;
      state.deferNetlogSessionDetail = null;
      state.releaseNetlogSessionDetail();
    });
    await request
      .getByText("Loading request details…", { exact: true })
      .waitFor({ state: "hidden" });
    assert.equal(await returningTab.getAttribute("aria-selected"), "true");
    assert.equal(
      await returningTab.evaluate((node) => node === node.getRootNode().activeElement),
      true,
    );
    await request.getByRole("tab", { name: "Capture source", exact: true }).click();
  }
  await request.getByRole("button", { name: "Close", exact: true }).click();

  const includedCookieRecords = await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    const reuseRecord = state.netlogEvents.length;
    state.netlogEvents.push({
      index: reuseRecord,
      eventType: "HTTP2_SESSION_POOL_FOUND_EXISTING_SESSION_FROM_IP_POOL",
      sourceType: "HTTP_STREAM_JOB",
      sourceId: 15,
      timestampMs: 1,
      phase: "PHASE_NONE",
      category: "other",
      failed: false,
      fields: [],
      dependencies: [{ sourceId: 16, sourceType: "HTTP2_SESSION" }],
      requests: [],
    });
    const cookies = ["send", "store", "expire"].map((operation) => {
      const eventIndex = state.netlogEvents.length;
      state.netlogEvents.push({
        index: eventIndex,
        eventType: "COOKIE_INCLUSION_STATUS",
        sourceType: "URL_REQUEST",
        sourceId: 14,
        timestampMs: eventIndex,
        phase: "PHASE_NONE",
        category: "request",
        failed: false,
        fields: [
          { label: "Operation", value: operation },
          { label: "Inclusion status", value: "INCLUDE" },
        ],
        dependencies: [],
        requests: [],
      });
      return { eventIndex, operation, reasons: [], included: true };
    });
    state.netlogRequestContext = {
      outcome: { title: "The browser received HTTP 200.", detail: "", records: [1] },
      hop: 1,
      observations: { hop: 1, cookies, redirects: [], earlyHints: [] },
      timings: Array.from({ length: 36 }, (_, index) => ({
        title: `Recorded milestone ${index + 1}`,
        detail: "Recorded by Chromium",
        records: [1],
      })),
      connections: [
        {
          title: "HTTP/2 connection reused through IP pooling",
          detail: "Shared network source · HTTP_STREAM_JOB 15 · Recorded at 1.0 ms",
          records: [reuseRecord],
        },
      ],
      certificates: [
        { title: "Certificate verification", detail: "Recorded by Chromium", records: [1] },
      ],
    };
    return cookies.map(({ eventIndex }) => eventIndex);
  });
  const detail = traffic.getByRole("button", { name: "Details…", exact: true });
  await page.evaluate(() => (globalThis.__workspaceFixture.netlogRequestRemoved = true));
  await detail.click();
  await request.getByRole("tab", { name: "Capture source", exact: true }).click();
  await request.getByText(/The request is no longer retained in Traffic/).waitFor();
  await request.getByRole("button", { name: "View request events", exact: true }).click();
  await request.getByRole("checkbox", { name: /Include related activity/u }).waitFor();
  await request.locator(".record-toggle").first().click();
  await supporting.waitFor();
  await page.keyboard.press("Escape");
  await request.getByRole("button", { name: "Close", exact: true }).click();
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.netlogRequestRemoved = false;
    state.releaseNetlogContext = null;
    state.deferNetlogContext = true;
    state.deferCertificates = true;
    state.deferNetlogSessionDetail = document.querySelector("app-shell").traffic.timingId;
  });

  await detail.click();
  const liveFinding = request.getByRole("button", {
    name: "The browser received HTTP 200.",
    exact: true,
  });
  const loadingDetails = request.getByText("Loading request details…", { exact: true });
  await loadingDetails.waitFor();
  await page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseNetlogSessionDetail);
  await request.getByRole("tab", { name: "Connection", exact: true }).click();
  assert.equal(await request.getByRole("heading", { name: "Physical connections" }).count(), 0);
  await request.getByRole("tab", { name: "Certificates", exact: true }).click();
  const verification = request.getByRole("button", {
    name: "Certificate verification",
    exact: true,
  });
  const loadingCertificates = request.getByText("Loading recorded TLS context…", { exact: true });
  await loadingCertificates.waitFor();
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.deferCertificates = false;
    state.releaseCertificates();
  });
  await loadingCertificates.waitFor({ state: "hidden" });
  const noCertificates = request.getByText("No certificate details were recorded.", {
    exact: true,
  });
  assert.equal(await noCertificates.count(), 0);
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.deferNetlogSessionDetail = null;
    state.releaseNetlogSessionDetail();
  });
  const loadingEvidence = request.getByText("Loading capture evidence…", { exact: true });
  await loadingEvidence.waitFor();
  await page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseNetlogContext);
  assert.equal(await noCertificates.count(), 0);
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.deferNetlogContext = false;
    state.releaseNetlogContext();
  });
  await liveFinding.waitFor();
  await verification.waitFor();
  await loadingEvidence.waitFor({ state: "hidden" });
  assert.equal(await noCertificates.count(), 0);
  await request.getByRole("tab", { name: "Capture source", exact: true }).click();
  const cookieLabels = [
    "Cookie included in request",
    "Cookie allowed for storage",
    "Cookie allowed for expiration",
  ];
  for (const [index, label] of cookieLabels.entries()) {
    const decision = request.getByRole("button", { name: label, exact: true });
    await decision.press("Enter");
    await request.getByText("COOKIE_INCLUSION_STATUS", { exact: true }).waitFor();
    assert.deepEqual(
      await page.evaluate(() => globalThis.__workspaceFixture.lastNetlogQuery.query.records),
      [includedCookieRecords[index]],
    );
    await page.keyboard.press("Escape");
    await decision.and(request.locator("button:focus")).waitFor();
  }
  await request.getByRole("tab", { name: "Connection", exact: true }).click();
  const reusedConnection = request.getByRole("button", {
    name: "HTTP/2 connection reused through IP pooling",
    exact: true,
  });
  await reusedConnection.press("Enter");
  await request.getByText("HTTP2_SESSION_POOL_FOUND_EXISTING_SESSION_FROM_IP_POOL").waitFor();
  await request
    .getByRole("button", { name: "Back to request details", exact: true })
    .press("Enter");
  await reusedConnection.and(request.locator("button:focus")).waitFor();
  await request.getByRole("tab", { name: "Timings", exact: true }).click();
  const requestViewport = page.viewportSize();
  await page.setViewportSize({ width: 1280, height: 800 });
  const milestone = request.getByRole("button", { name: "Recorded milestone 26", exact: true });
  await milestone.focus();
  const milestoneTop = await milestone.evaluate((button) => {
    const scroller = button.closest(".details-scroll");
    scroller.scrollTop +=
      button.getBoundingClientRect().bottom - scroller.getBoundingClientRect().bottom + 12;
    return scroller.scrollTop;
  });
  assert.ok(milestoneTop > 0);
  await page.keyboard.press("Enter");
  await supporting.and(request.locator("input:focus")).waitFor();
  await page.keyboard.press("Escape");
  await milestone.and(request.locator("button:focus")).waitFor();
  assert.equal(
    await milestone.evaluate((button) => button.closest(".details-scroll").scrollTop),
    milestoneTop,
  );
  await page.keyboard.press("Enter");
  await supporting.and(request.locator("input:focus")).waitFor();
  await page.setViewportSize({ width: 550, height: 500 });
  await page.keyboard.press("Escape");
  await milestone.and(request.locator("button:focus")).waitFor();
  assert.ok(
    await milestone.evaluate((button) => {
      const trigger = button.getBoundingClientRect();
      const scroller = button.closest(".details-scroll").getBoundingClientRect();
      return trigger.top >= scroller.top && trigger.bottom <= scroller.bottom;
    }),
    "Back should reveal the focused milestone after the request details shrink",
  );
  if (requestViewport) {
    await page.setViewportSize(requestViewport);
  }
  await page.evaluate(() => (globalThis.__workspaceFixture.failNetlogContext = true));
  await request.getByRole("button", { name: "Reload details", exact: true }).click();
  await request.getByText(/Capture source unavailable.*The original browser log changed/).waitFor();
  assert.equal(await liveFinding.count(), 0);
  await request.getByRole("button", { name: "Close", exact: true }).click();

  const deferRequestDetails = async () => {
    await page.evaluate(() => {
      const state = globalThis.__workspaceFixture;
      state.releaseNetlogContext = null;
      state.deferNetlogContext = true;
    });
    await detail.click();
    await page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseNetlogContext);
    await request.getByRole("tab", { name: "Capture source", exact: true }).click();
  };
  const sourceTab = request.getByRole("tab", { name: "Capture source", selected: true });
  const requestEvents = request.getByRole("button", { name: "View request events", exact: true });
  await deferRequestDetails();
  await requestEvents.focus();
  await page.evaluate(() => globalThis.__workspaceFixture.releaseNetlogContext());
  await requestEvents.waitFor({ state: "hidden" });
  await sourceTab.and(request.locator("button:focus")).waitFor();
  await request.getByRole("button", { name: "Close", exact: true }).click();

  await deferRequestDetails();
  await requestEvents.press("Enter");
  await supporting.and(request.locator("input:focus")).waitFor();
  await page.evaluate(() => globalThis.__workspaceFixture.releaseNetlogContext());
  await request.getByText(/The original recorded events are unavailable/).waitFor();
  const backToDetails = request.getByRole("button", {
    name: "Back to request details",
    exact: true,
  });
  await backToDetails.and(request.locator("button:focus")).waitFor();
  await page.keyboard.press("Enter");
  await sourceTab.waitFor();
  assert.equal(await sourceTab.evaluate((node) => node === node.getRootNode().activeElement), true);
  await request.getByRole("button", { name: "Close", exact: true }).click();

  await page.setViewportSize({ width: 800, height: 600 });
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.failNetlogContext = false;
    state.netlogRequestContext.observations = {
      hop: 1,
      cookies: Array.from({ length: 24 }, (_, eventIndex) => ({
        eventIndex,
        operation: "send",
        reasons: ["EXCLUDE_SECURE_ONLY"],
      })),
      redirects: [],
      earlyHints: [],
    };
  });
  await deferRequestDetails();
  const clippedViewportHeight = await requestEvents.evaluate((button) => {
    const scroller = button.closest(".details-scroll");
    scroller.scrollTop = 0;
    const trigger = button.getBoundingClientRect();
    const scrollArea = scroller.getBoundingClientRect();
    return Math.floor(window.innerHeight + trigger.top + trigger.height / 2 - scrollArea.bottom);
  });
  await page.setViewportSize({ width: 800, height: clippedViewportHeight });
  assert.ok(
    await requestEvents.evaluate((button) => {
      const scroller = button.closest(".details-scroll");
      button.focus({ preventScroll: true });
      scroller.scrollTop = 0;
      const trigger = button.getBoundingClientRect();
      const scrollArea = scroller.getBoundingClientRect();
      return trigger.top < scrollArea.bottom && trigger.bottom > scrollArea.bottom;
    }),
    "The request events button should start partially clipped",
  );
  await page.keyboard.press("Enter");
  await supporting.and(request.locator("input:focus")).waitFor();
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.deferNetlogContext = false;
    state.releaseNetlogContext();
  });
  await page.waitForFunction(
    () => document.querySelector("app-shell").traffic.requestBrowserActivity.length === 24,
  );
  await page.keyboard.press("Escape");
  await requestEvents.and(request.locator("button:focus")).waitFor();
  assert.ok(
    await requestEvents.evaluate((button) => {
      const trigger = button.getBoundingClientRect();
      const scroller = button.closest(".details-scroll").getBoundingClientRect();
      return trigger.top >= scroller.top && trigger.bottom <= scroller.bottom;
    }),
    "Back should reveal the focused request events after browser activity loads at the same size",
  );
  await request.getByRole("button", { name: "Close", exact: true }).click();
  if (requestViewport) {
    await page.setViewportSize(requestViewport);
  }

  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.failNetlogContext = false;
    state.releaseNetlogContext = null;
    state.deferNetlogContext = true;
  });
  await detail.click();
  await page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseNetlogContext);
  await request.getByRole("button", { name: "Close", exact: true }).click();
  await page.waitForFunction(() => {
    const state = globalThis.__workspaceFixture;
    return state.lastCanceledNetlogRead?.searchId === state.lastNetlogContextRead?.searchId;
  });
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.deferNetlogContext = false;
    state.releaseNetlogContext();
    state.netlogRequestContext = null;
  });

  await importFile("C:/captures/netlog.zip");
  await chooser.waitFor();
  await page.keyboard.press("Escape");
  await intakeIdle();
  await receipt.getByText("Import canceled. Traffic is unchanged.", { exact: true }).waitFor();
  await deferArchiveMembers();
  await importFile("C:/captures/netlog.zip");
  await archiveMembersPending();
  await receipt.getByRole("button", { name: "Cancel import", exact: true }).click();
  await releaseArchiveMembers();
  await intakeIdle();
  assert.equal(await chooser.isVisible(), false);
  await receipt.getByText("Import canceled. Traffic is unchanged.", { exact: true }).waitFor();
  await page.evaluate(() => {
    globalThis.__workspaceFixture.netlogArchiveMembers = [
      ...Array.from({ length: 64 }, (_, i) => "archive/" + i + ".json"),
      "failing/netlog.json",
    ];
  });
  await importFile("C:/captures/netlog.zip");
  await chooser.getByRole("radio", { name: "archive/0.json", exact: true }).check();
  await chooser.getByRole("button", { name: "Next files" }).click();
  await chooser.getByText("Page 2 of 2").waitFor();
  assert.equal(await chooser.getByRole("button", { name: "Open file" }).isDisabled(), true);
  await chooser.getByRole("button", { name: "Previous files" }).click();
  await chooser.getByText("Page 1 of 2").waitFor();
  await chooser.getByRole("button", { name: "Next files" }).click();
  await chooser.getByRole("radio", { name: "failing/netlog.json", exact: true }).check();
  await chooser.getByRole("button", { name: "Open file", exact: true }).click();
  await receipt.getByText(/netlog\.zip · failing\/netlog\.json/).waitFor();
  await page.evaluate(() => {
    globalThis.__workspaceFixture.netlogArchiveMembers = [
      "successful/netlog.json",
      "failing/netlog.json",
    ];
  });
  await action.click();
  const sources = captures.getByLabel("Source capture", { exact: true });
  await sources.waitFor();
  assert.deepEqual(await sources.locator("option").allTextContents(), [
    "netlog.zip · failing/netlog.json",
    "netlog.json.gz",
  ]);
  await sources.selectOption({ label: "netlog.json.gz" });
  const sourceId = await sources.inputValue();
  await page.waitForFunction(
    (id) => globalThis.__workspaceFixture.lastNetlogQuery?.traceId === id,
    sourceId,
  );
  await page.keyboard.press("Escape");
  await importFile("D:/elsewhere/netlog.json.gz");
  await receipt.getByText(/Recovered 1 entry from netlog\.json\.gz/).waitFor();
  await intakeIdle();
  await action.click();
  await sources.waitFor();
  assert.deepEqual(await sources.locator("option").allTextContents(), [
    "D:/elsewhere/netlog.json.gz",
    "netlog.zip · failing/netlog.json",
    "C:/captures/netlog.json.gz",
  ]);
  await page.keyboard.press("Escape");

  if (view) {
    await view("captures");
    const inspect = page.locator("capture-workspace");
    const source = inspect.getByLabel("Trace file", { exact: true });
    const inspectButton = inspect.getByRole("button", {
      name: "Inspect trace metadata",
      exact: true,
    });
    await inspect.getByRole("button", { name: "Inspect / recover", exact: true }).click();
    await source.fill("C:/captures/netlog.zip");
    await inspectButton.click();
    await chooser.getByRole("radio", { name: "failing/netlog.json", exact: true }).check();
    await chooser.getByRole("button", { name: "Open file", exact: true }).click();
    await inspect
      .locator(".capture-receipt pre")
      .getByText(/failing\/netlog.json/)
      .waitFor();

    for (const interrupt of [
      async () => {
        await view("traffic");
        await view("captures");
      },
      async () => {
        await source.fill("C:/captures/other.netlog");
        await source.fill("C:/captures/netlog.zip");
      },
    ]) {
      await deferArchiveMembers();
      await inspectButton.click();
      await archiveMembersPending();
      await interrupt();
      await releaseArchiveMembers();
      await page.waitForFunction(() => {
        const workspace = document
          .querySelector("app-shell")
          .shadowRoot.querySelector("capture-workspace");
        return !workspace.captureBusy || workspace.archivePicker.dialog.open;
      });
      assert.equal(await chooser.isVisible(), false, "A canceled inspection opened the ZIP picker");
      await page.waitForFunction(
        () => globalThis.__workspaceFixture.netlogArchiveOperation === null,
      );
    }
    await inspectButton.click();
    await chooser.getByRole("radio", { name: "successful/netlog.json", exact: true }).check();
    await chooser.getByRole("button", { name: "Open file", exact: true }).click();
    await inspect
      .locator(".capture-receipt pre")
      .getByText(/successful\/netlog.json/)
      .waitFor();
  }

  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto("https://workspace.test/?viewer&empty");
  await page.waitForFunction(() => document.querySelector("app-shell").traffic.queryLoaded);
  await setup(0);
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.netlogEvents.push({
      index: 1,
      eventType: "HTTP_TRANSACTION_READ_RESPONSE_HEADERS",
      sourceType: "URL_REQUEST",
      sourceId: 14,
      timestampMs: 1,
      phase: "PHASE_NONE",
      category: "request",
      failed: false,
      fields: [{ label: "HTTP status", value: "200" }],
      dependencies: [],
      requests: [],
    });
    const summary = state.netlogImport.context.netlog;
    summary.eventCount = summary.indexedEventCount = state.netlogEvents.length;
  });
  await importFile("C:/captures/diagnostics.json");
  await receipt.getByText(/No HTTP requests could be reconstructed\./).waitFor();
  await captures.getByRole("heading", { name: "diagnostics.json", exact: true }).waitFor();
  await captures.getByText("0 HTTP requests · 2 recorded events", { exact: true }).waitFor();
  await captures.getByText("No HTTP requests could be reconstructed.", { exact: true }).waitFor();
  await captures
    .locator(".overview")
    .getByText(/No lookup starts recorded/)
    .waitFor();
  const failure = captures.getByRole("button", { name: "View all failure events", exact: true });
  await failure.press("Enter");
  await page.waitForFunction(() => {
    const query = globalThis.__workspaceFixture.lastNetlogQuery?.query;
    return query?.failuresOnly && query.category === null;
  });
  await history.locator(".record-toggle").first().click();
  await captures.getByText("TCP_CONNECT_ATTEMPT", { exact: true }).waitFor();
  assert.equal(await captures.getByText("HTTP_TRANSACTION_READ_RESPONSE_HEADERS").count(), 0);
  await page.keyboard.press("Escape");
  assert.equal(await failure.evaluate((node) => node.getRootNode().activeElement === node), true);
  await tab("Events").click();
  await captures.getByRole("button", { name: "Chronological" }).click();
  await captures.getByRole("button", { name: "Expand events" }).click();
  await captures.getByText("HTTP_TRANSACTION_READ_RESPONSE_HEADERS", { exact: true }).waitFor();
  await page.keyboard.press("Escape");
  await files.click();
  await traffic
    .locator("#trace-files-menu")
    .getByRole("button", { name: /^Save copy…/ })
    .click();
  const save = page.locator(".trace-save-dialog");
  await save
    .getByText("TMCap preserves browser diagnostics when there are no HTTP requests to export.", {
      exact: true,
    })
    .waitFor();
  const format = save.getByLabel("Format", { exact: true });
  assert.equal(await format.inputValue(), "native");
  assert.equal(
    await format.locator('option[value="har"]').evaluate((option) => option.disabled),
    true,
  );
  assert.equal(await save.getByRole("button", { name: "Save as…", exact: true }).isEnabled(), true);
  await page.keyboard.press("Escape");
  await page.evaluate(() => {
    delete globalThis.__workspaceFixture.traces[0].context.netlog.originalEventsAvailable;
  });
  await action.click();
  await captures
    .getByText("0 HTTP requests · 2 recorded events in the original log", { exact: true })
    .waitFor();
  await captures.locator(".failure-heading").filter({ hasText: "1 failure event" }).waitFor();
  await captures
    .getByText(
      "The original recorded events are unavailable. The saved capture retains the diagnostics summary.",
      { exact: true },
    )
    .waitFor();
  await page.keyboard.press("Escape");
  const deferInventory = () =>
    page.evaluate(() => {
      const state = globalThis.__workspaceFixture;
      state.releaseTraceMetadata = null;
      state.deferTraceMetadata = true;
    });
  const inventoryPending = () =>
    page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseTraceMetadata);
  const holdRemoval = (command) =>
    page.evaluate((command) => {
      const state = globalThis.__workspaceFixture;
      state.finishHeldCommand = null;
      state.holdCommand = command;
    }, command);
  const removalPending = () =>
    page.waitForFunction(() => !!globalThis.__workspaceFixture.finishHeldCommand);
  const releaseRemoval = () =>
    page.evaluate(() => globalThis.__workspaceFixture.finishHeldCommand());
  const holdCommittedReply = async (heldCommand) => {
    await page.evaluate((heldCommand) => {
      const state = globalThis.__workspaceFixture;
      state.committedReplies ??= {};
      delete state.committedReplies[heldCommand];
      const ipc = window.__TAURI_INTERNALS__;
      const invoke = ipc.invoke;
      ipc.invoke = async function (command, ...args) {
        if (command !== heldCommand) return invoke.call(this, command, ...args);
        ipc.invoke = invoke;
        const result = await invoke.call(this, command, ...args);
        await new Promise((resolve) => (state.committedReplies[heldCommand] = resolve));
        return result;
      };
    }, heldCommand);
    return {
      pending: () =>
        page.waitForFunction(
          (command) => !!globalThis.__workspaceFixture.committedReplies[command],
          heldCommand,
        ),
      release: () =>
        page.evaluate(
          (command) => globalThis.__workspaceFixture.committedReplies[command](),
          heldCommand,
        ),
    };
  };
  const openFileCaptureDetails = async () => {
    await files.click();
    await traffic.getByRole("button", { name: "Capture details…", exact: true }).click();
  };
  const clear = traffic.getByRole("button", { name: "Clear all", exact: true });
  await holdRemoval("clear_traffic");
  await clear.click();
  await removalPending();
  await deferInventory();
  await openFileCaptureDetails();
  await captures.waitFor();
  await inventoryPending();
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.releaseOpenedTraceMetadata = state.releaseTraceMetadata;
  });
  await deferInventory();
  await releaseRemoval();
  await inventoryPending();
  await traffic
    .getByText("Cleared browser diagnostics. Reopen the capture file to review them again.", {
      exact: true,
    })
    .waitFor();
  await page.keyboard.press("Escape");
  await captures.waitFor({ state: "hidden" });
  await page.evaluate(() => globalThis.__workspaceFixture.releaseTraceMetadata());
  await page.waitForFunction(() => !document.querySelector("app-shell").traffic.removingTraffic);
  await page.evaluate(() => globalThis.__workspaceFixture.releaseOpenedTraceMetadata());
  await files.click();
  assert.equal(
    await traffic.getByRole("button", { name: "Capture details…", exact: true }).isEnabled(),
    false,
  );
  await page.goto("https://workspace.test/");
  await page.waitForFunction(() => document.querySelector("app-shell").traffic.queryLoaded);
  await setup(1);
  await importFile("C:/captures/large.netlog");
  await receipt.getByText(/large\.netlog/).waitFor();
  await intakeIdle();
  assert.equal(
    await page.getByRole("dialog", { name: "Open large browser log", exact: true }).count(),
    0,
  );
  assert.equal(await page.evaluate(() => globalThis.__workspaceFixture.lastNetlogStorage), null);
  await traffic.locator("#session-imported-trace-0").click();
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.failClearTraceMetadata = true;
    const ipc = window.__TAURI_INTERNALS__;
    const invoke = ipc.invoke;
    ipc.invoke = async function (command, ...args) {
      if (command === "clear_traffic") {
        ipc.invoke = invoke;
        await new Promise((resolve) => (state.releaseClearTraffic = resolve));
      }
      return invoke.call(this, command, ...args);
    };
  });
  await traffic.getByRole("button", { name: "Clear all", exact: true }).click();
  await page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseClearTraffic);
  await detail.click();
  await request.getByRole("tab", { name: "Capture source", exact: true }).click();
  await requestEvents.click();
  await request.locator(".record-toggle").first().click();
  await request.getByRole("button", { name: "Original JSON", exact: true }).first().click();
  await request.getByText(/<literal event>/).waitFor();
  await page.evaluate(() => globalThis.__workspaceFixture.releaseClearTraffic());
  await request.waitFor({ state: "hidden" });
  await traffic.locator(".details-dialog netlog-diagnostics").waitFor({ state: "detached" });
  await traffic.getByText(/Cleared .*Undo is available/).waitFor();
  await page.getByText(/Capture details could not be refreshed/).waitFor();
  const undo = traffic.getByRole("button", { name: "Undo traffic removal", exact: true });
  const captureClose = captures.getByRole("button", { name: "Close", exact: true });
  const captureRaw = captures.locator("netlog-diagnostics pre");
  const openCaptureRaw = async () => {
    await tab("Events").click();
    await captures.getByRole("button", { name: "Chronological" }).click();
    await history.locator(".record-toggle").first().click();
    await captures.getByRole("button", { name: "Original JSON", exact: true }).first().click();
    await captureRaw.filter({ hasText: /<literal event>/ }).waitFor();
  };
  await holdRemoval("undo_traffic_removal");
  await undo.click();
  await removalPending();
  await deferInventory();
  await openFileCaptureDetails();
  await inventoryPending();
  await releaseRemoval();
  await page.waitForFunction(() => !document.querySelector("app-shell").traffic.removingTraffic);
  await page.evaluate(() => globalThis.__workspaceFixture.releaseTraceMetadata());
  await openCaptureRaw();
  await captureClose.click();

  await holdRemoval("redo_traffic_clear");
  await traffic.getByRole("button", { name: "Redo traffic removal", exact: true }).click();
  await removalPending();
  await openFileCaptureDetails();
  await openCaptureRaw();
  await captureRaw.focus();
  await deferInventory();
  await releaseRemoval();
  await inventoryPending();
  await captureRaw.waitFor({ state: "detached" });
  await captures.getByText(/The original recorded events are unavailable/).waitFor();
  await captureScroll.and(captures.locator(".capture-details-scroll:focus")).waitFor();
  await captureClose.click();
  await importFile("C:/captures/imported-during-redo.netlog");
  await receipt.getByText(/imported-during-redo\.netlog/).waitFor();
  await intakeIdle();
  await action.click();
  await openCaptureRaw();
  await page.evaluate(() => globalThis.__workspaceFixture.releaseTraceMetadata());
  await page.waitForFunction(() => !document.querySelector("app-shell").traffic.removingTraffic);
  assert.equal(await captureRaw.isVisible(), true, "Redo hid a newer capture's original event");
  assert.ok(
    await traffic.evaluate((component) =>
      component.traceMetadataRows.some((trace) => trace.name === "imported-during-redo.netlog"),
    ),
  );
  await captureClose.click();

  await holdRemoval("undo_traffic_removal");
  await undo.click();
  await removalPending();
  await openFileCaptureDetails();
  await captures
    .getByLabel("Source capture", { exact: true })
    .selectOption({ label: "large.netlog" });
  await captures.getByText(/The original recorded events are unavailable/).waitFor();
  await releaseRemoval();
  await openCaptureRaw();
  await captureClose.click();
  await page.waitForFunction(() => !document.querySelector("app-shell").traffic.removingTraffic);

  await traffic.getByRole("button", { name: "Clear all", exact: true }).click();
  await traffic.getByText(/Cleared .*Undo is available/).waitFor();
  await page.waitForFunction(() => !document.querySelector("app-shell").traffic.removingTraffic);
  await page.evaluate(async () => {
    const component = document.querySelector("app-shell").traffic;
    globalThis.__workspaceFixture.failClearTraceMetadata = true;
    for (let index = 0; index < 20; index++) {
      component.pushTrafficUndo({ ids: [String(index)] });
    }
    await component.clearTraffic();
  });
  assert.ok(
    (await page.evaluate(() => globalThis.__workspaceFixture.lastSupersededTrafficUndo)).includes(
      "imported-trace-0",
    ),
  );
  await page.getByText(/Capture details could not be refreshed/).waitFor();
  await files.click();
  assert.equal(
    await traffic.getByRole("button", { name: "Capture details…", exact: true }).isEnabled(),
    false,
  );

  await page.goto("https://workspace.test/");
  await page.waitForFunction(() => document.querySelector("app-shell").traffic.queryLoaded);
  await setup(0);
  await page.evaluate(() => {
    const { context } = globalThis.__workspaceFixture.netlogImport;
    context.incidentMarkers = [];
    context.reproduction = "Preserved capture context";
    context.constants = { name: "browser constants" };
    context.polledData = { name: "polled browser state" };
    context.userComments = "browser comment";
  });
  await importFile("C:/captures/annotated.netlog");
  await receipt.getByText(/annotated\.netlog/).waitFor();
  await intakeIdle();
  await setup(1);
  await importFile("C:/captures/large-removed.netlog");
  await receipt.getByText(/large-removed\.netlog/).waitFor();
  await intakeIdle();
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.clearBytes = 1000000000;
    state.largeClearCount = 16_000_000;
    state.failClearTraceMetadata = true;
  });
  await holdRemoval("clear_traffic");
  await clear.click();
  await removalPending();
  await openFileCaptureDetails();
  await captures
    .getByLabel("Source capture", { exact: true })
    .selectOption({ label: "annotated.netlog" });
  await openCaptureRaw();
  await releaseRemoval();
  await captureRaw.waitFor({ state: "detached" });
  await page.waitForFunction(() =>
    document
      .querySelector("app-shell")
      .traffic.trafficUndoText.includes((16_000_000).toLocaleString()),
  );
  await captures.getByRole("heading", { name: "annotated.netlog", exact: true }).waitFor();
  await captures.getByText("Original capture information", { exact: true }).click();
  const context = captures.locator(".capture-provenance pre");
  assert.match(await context.textContent(), /Preserved capture context/);
  assert.doesNotMatch(
    await context.textContent(),
    /browser constants|polled browser state|browser comment/,
  );
  await page.getByText(/Capture details could not be refreshed/).waitFor();
  await captureClose.click();
  await traffic.getByText(/Undo is unavailable because 1 GB or more was cleared/).waitFor();

  await page.goto("https://workspace.test/");
  await page.waitForFunction(() => document.querySelector("app-shell").traffic.queryLoaded);
  await setup(1);
  await importFile("C:/captures/first-clear.netlog");
  await receipt.getByText("first-clear.netlog").waitFor();
  await intakeIdle();
  await holdRemoval("clear_traffic");
  await clear.click();
  await removalPending();
  await importFile("C:/captures/second-clear.netlog");
  await receipt.getByText("second-clear.netlog").waitFor();
  await intakeIdle();
  await openFileCaptureDetails();
  const clearSources = captures.getByLabel("Source capture", { exact: true });
  await clearSources.selectOption({ label: "second-clear.netlog" });
  await openCaptureRaw();
  await deferInventory();
  await releaseRemoval();
  await inventoryPending();
  await captureRaw.waitFor({ state: "detached" });
  await captures.getByText(/The original recorded events are unavailable/).waitFor();
  assert.equal(await clearSources.inputValue(), "trace-1");
  await clearSources.selectOption({ label: "first-clear.netlog" });
  await captures.getByText(/The original recorded events are unavailable/).waitFor();
  assert.equal(await captures.getByRole("searchbox", { name: "Search events" }).count(), 0);
  await page.evaluate(() => globalThis.__workspaceFixture.releaseTraceMetadata());
  await page.waitForFunction(() => !document.querySelector("app-shell").traffic.removingTraffic);
  assert.equal(await clearSources.inputValue(), "trace-0");
  assert.equal(await captures.getByRole("searchbox", { name: "Search events" }).count(), 0);
  await captureClose.click();
  assert.equal(await action.count(), 0);

  const clearBeforeReceipt = await holdCommittedReply("clear_traffic");
  await clear.click();
  await clearBeforeReceipt.pending();
  await importFile("C:/captures/after-clear.netlog");
  await receipt.getByText("after-clear.netlog").waitFor();
  await intakeIdle();
  await action.click();
  await openCaptureRaw();
  await deferInventory();
  await clearBeforeReceipt.release();
  await inventoryPending();
  assert.equal(await captureRaw.isVisible(), true);
  await page.evaluate(() => globalThis.__workspaceFixture.releaseTraceMetadata());
  await page.waitForFunction(() => !document.querySelector("app-shell").traffic.removingTraffic);
  assert.equal(await captureRaw.isVisible(), true);
  await captureClose.click();
  assert.equal(await action.isVisible(), true);

  await page.goto("https://workspace.test/");
  await page.waitForFunction(() => document.querySelector("app-shell").traffic.queryLoaded);
  await setup(1);
  await importFile("C:/captures/retained-after-clear.netlog");
  await receipt.getByText(/retained-after-clear\.netlog/).waitFor();
  await intakeIdle();
  await setup(0);
  await importFile("C:/captures/removed-receipt.netlog");
  await receipt.getByText(/removed-receipt\.netlog/).waitFor();
  await intakeIdle();
  const clearBeforeRemovedReceipt = await holdCommittedReply("clear_traffic");
  await clear.click();
  await clearBeforeRemovedReceipt.pending();
  await deferInventory();
  await action.click();
  await inventoryPending();
  await captures.getByText("Loading capture details…").waitFor();
  await clearBeforeRemovedReceipt.release();
  const retainedCapture = captures.getByRole("heading", {
    name: "retained-after-clear.netlog",
    exact: true,
  });
  await retainedCapture.waitFor();
  await captures.getByText(/The original recorded events are unavailable/).waitFor();
  await page.evaluate(() => globalThis.__workspaceFixture.releaseTraceMetadata());
  await captureClose.and(captures.locator("button:focus")).waitFor();
  assert.equal(await retainedCapture.isVisible(), true);
  assert.equal(await captures.getByLabel("Source capture", { exact: true }).count(), 0);
  await captureClose.click();

  for (const failRefresh of [false, true]) {
    await page.goto("https://workspace.test/");
    await page.waitForFunction(() => document.querySelector("app-shell").traffic.queryLoaded);
    await setup(0);
    const clearBeforeFiles = await holdCommittedReply("clear_traffic");
    await clear.click();
    await clearBeforeFiles.pending();
    await importFile("C:/captures/after-clear-files.netlog");
    await receipt.getByText(/after-clear-files\.netlog/).waitFor();
    await intakeIdle();
    await deferInventory();
    await openFileCaptureDetails();
    await inventoryPending();
    await captures.getByText("Loading capture details…").waitFor();
    if (failRefresh) {
      await page.evaluate(() => (globalThis.__workspaceFixture.failNextTraceMetadataList = true));
    }
    await clearBeforeFiles.release();
    await captures
      .getByRole("heading", { name: "after-clear-files.netlog", exact: true })
      .waitFor();
    await openCaptureRaw();
    await page.evaluate(() => globalThis.__workspaceFixture.releaseTraceMetadata());
    assert.equal(await captureRaw.isVisible(), true);
    await captureClose.click();
    if (failRefresh) {
      await page.getByText(/Capture details could not be refreshed/).waitFor();
    }
  }

  const redo = traffic.getByRole("button", { name: "Redo traffic removal", exact: true });
  const checkPendingCaptureDetails = async (command, button, fromRequest, openedInventoryFirst) => {
    await page.goto("https://workspace.test/");
    await page.waitForFunction(() => document.querySelector("app-shell").traffic.queryLoaded);
    await setup(1);
    await importFile("C:/captures/before-removal.netlog");
    await receipt.getByText("before-removal.netlog").waitFor();
    await intakeIdle();
    if (command !== "clear_traffic") await clear.click();
    if (command === "redo_traffic_clear") await undo.click();

    const removalBeforeImport = await holdCommittedReply(command);
    await button.click();
    await removalBeforeImport.pending();
    const newerImport = await holdCommittedReply("import_trace");
    await importFile("C:/captures/newer-after-removal.netlog");
    await newerImport.pending();
    if (fromRequest) {
      await page.evaluate(() => {
        const state = globalThis.__workspaceFixture;
        // Make the default source differ from the request's explicit source.
        state.traces[0].importedAt = state.traces[1].importedAt + 1000;
        state.channel.onmessage({ exchangeId: "imported-trace-1", sequence: 2, lagged: false });
      });
      await traffic.locator("#session-imported-trace-1").click();
      await detail.click();
      await request.getByRole("tab", { name: "Capture source", exact: true }).click();
      await request
        .getByRole("heading", { name: "newer-after-removal.netlog", exact: true })
        .waitFor();
    }
    await deferInventory();
    if (fromRequest) {
      await request.getByRole("button", { name: "View capture details", exact: true }).click();
    } else {
      await openFileCaptureDetails();
    }
    await inventoryPending();
    await page.evaluate(() => {
      const state = globalThis.__workspaceFixture;
      state.releaseOpenedTraceMetadata = state.releaseTraceMetadata;
    });
    await deferInventory();
    await removalBeforeImport.release();
    await inventoryPending();
    const releaseOpenedInventory = () =>
      page.evaluate(async () => {
        globalThis.__workspaceFixture.releaseOpenedTraceMetadata();
        await new Promise(requestAnimationFrame);
      });
    if (openedInventoryFirst) {
      await releaseOpenedInventory();
      assert.equal(
        await captures.getByText("Loading capture details…").isVisible(),
        true,
        `${command} let the obsolete inventory finish the pending dialog`,
      );
    }
    const selectedCapture = captures
      .locator("option:checked")
      .filter({ hasText: "newer-after-removal.netlog" });
    await page.evaluate(() => globalThis.__workspaceFixture.releaseTraceMetadata());
    await selectedCapture.waitFor({ state: "attached" });
    await openCaptureRaw();
    if (!openedInventoryFirst) {
      await releaseOpenedInventory();
      assert.equal(await selectedCapture.count(), 1);
    }
    await newerImport.release();
    await intakeIdle();
    assert.equal(await captureRaw.isVisible(), true);
    await captureClose.click();
  };
  for (const [command, button] of [
    ["clear_traffic", clear],
    ["undo_traffic_removal", undo],
    ["redo_traffic_clear", redo],
  ]) {
    await checkPendingCaptureDetails(command, button, false, true);
    await checkPendingCaptureDetails(command, button, true, true);
    await checkPendingCaptureDetails(command, button, true, false);
  }

  await page.goto("https://workspace.test/");
  await page.waitForFunction(() => document.querySelector("app-shell").traffic.queryLoaded);
  await setup(1);
  const importBeforeRedo = await holdCommittedReply("import_trace");
  await importFile("C:/captures/affected-by-redo.netlog");
  await importBeforeRedo.pending();
  await page.evaluate(() => (globalThis.__workspaceFixture.workspaceImportMetadataError = true));
  await clear.click();
  await page.getByText(/Capture details could not be refreshed/).waitFor();
  await page.waitForFunction(() => !document.querySelector("app-shell").traffic.removingTraffic);
  await undo.click();
  await page.waitForFunction(() => !document.querySelector("app-shell").traffic.removingTraffic);
  await page.evaluate(() => (globalThis.__workspaceFixture.workspaceImportMetadataError = false));

  await holdRemoval("redo_traffic_clear");
  await redo.click();
  await removalPending();
  await traffic.locator("#session-imported-trace-0").click();
  await detail.click();
  await request.getByRole("tab", { name: "Capture source", exact: true }).click();
  await request.getByRole("heading", { name: "affected-by-redo.netlog", exact: true }).waitFor();
  await deferInventory();
  await request.getByRole("button", { name: "View capture details", exact: true }).click();
  await inventoryPending();
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.releaseOpenedTraceMetadata = state.releaseTraceMetadata;
  });
  await deferInventory();
  await releaseRemoval();
  await inventoryPending();
  await captures.getByText("Loading capture details…", { exact: true }).waitFor();
  await page.evaluate(() => globalThis.__workspaceFixture.releaseTraceMetadata());
  await captures.getByRole("heading", { name: "affected-by-redo.netlog", exact: true }).waitFor();
  await captures.getByText(/The original recorded events are unavailable/).waitFor();
  await page.evaluate(() => globalThis.__workspaceFixture.releaseOpenedTraceMetadata());
  await importBeforeRedo.release();
  await intakeIdle();
  assert.equal(await captures.getByRole("searchbox", { name: "Search events" }).count(), 0);
  await captureClose.click();

  await page.goto("https://workspace.test/");
  await page.waitForFunction(() => document.querySelector("app-shell").traffic.queryLoaded);
  await setup(1);
  await importFile("C:/captures/cleared-then-restored.netlog");
  await receipt.getByText(/cleared-then-restored\.netlog/).waitFor();
  await intakeIdle();
  await clear.click();
  await traffic.getByText(/Cleared .*Undo is available/).waitFor();
  await page.waitForFunction(() => !document.querySelector("app-shell").traffic.removingTraffic);
  await holdRemoval("undo_traffic_removal");
  await undo.click();
  await removalPending();
  const importDuringUndo = await holdCommittedReply("import_trace");
  await importFile("C:/captures/imported-during-undo.netlog");
  await importDuringUndo.pending();
  await openFileCaptureDetails();
  const undoSources = captures.getByLabel("Source capture", { exact: true });
  await undoSources.selectOption({ label: "cleared-then-restored.netlog" });
  await captures.getByText(/The original recorded events are unavailable/).waitFor();
  await deferInventory();
  await releaseRemoval();
  await inventoryPending();
  await page.evaluate(() => (globalThis.__workspaceFixture.failNextTraceMetadataList = true));
  await importDuringUndo.release();
  await receipt.getByText(/imported-during-undo\.netlog/).waitFor();
  await intakeIdle();
  await openCaptureRaw();
  await page.evaluate(() => globalThis.__workspaceFixture.releaseTraceMetadata());
  await page.waitForFunction(() => !document.querySelector("app-shell").traffic.removingTraffic);
  assert.equal(await undoSources.inputValue(), "trace-0");
  assert.equal(await captureRaw.isVisible(), true);
  await captureClose.click();

  await page.goto("https://workspace.test/?viewer&empty");
  await page.waitForFunction(() => document.querySelector("app-shell").traffic.queryLoaded);
  await setup(0);
  const importBeforeClear = await holdCommittedReply("import_trace");
  await importFile("C:/captures/cleared-before-import-reply.netlog");
  await importBeforeClear.pending();
  await clear.click();
  await traffic.getByText(/Cleared browser diagnostics/).waitFor();
  await page.waitForFunction(() => !document.querySelector("app-shell").traffic.removingTraffic);
  await importBeforeClear.release();
  await intakeIdle();
  assert.equal(await action.count(), 0);
  assert.equal(await captures.isVisible(), false);
  await files.click();
  const captureDetailsAction = traffic.getByRole("button", {
    name: "Capture details…",
    exact: true,
  });
  assert.equal(await captureDetailsAction.isEnabled(), false);

  for (const [name, removals, eventsAvailable] of [
    ["suspended", [], false],
    ["restored", [undo], true],
    ["suspended-again", [undo, redo], false],
  ]) {
    await page.goto("https://workspace.test/?viewer&empty");
    await page.waitForFunction(() => document.querySelector("app-shell").traffic.queryLoaded);
    await setup(1);
    const filename = `${name}-before-import-reply.netlog`;
    const heldImport = await holdCommittedReply("import_trace");
    await importFile(`C:/captures/${filename}`);
    await heldImport.pending();
    await page.evaluate(() => (globalThis.__workspaceFixture.workspaceImportMetadataError = true));
    await clear.click();
    await page.getByText(/Capture details could not be refreshed/).waitFor();
    for (const removal of removals) {
      await removal.click();
      await page.waitForFunction(
        () => !document.querySelector("app-shell").traffic.removingTraffic,
      );
    }
    await heldImport.release();
    await intakeIdle();
    assert.equal(await action.count(), 0);
    assert.equal(await captures.isVisible(), false);
    await openFileCaptureDetails();
    await captures.getByRole("heading", { name: filename, exact: true }).waitFor();
    if (eventsAvailable) {
      await openCaptureRaw();
    } else {
      await captures.getByText(/The original recorded events are unavailable/).waitFor();
      assert.equal(await captures.getByRole("searchbox", { name: "Search events" }).count(), 0);
    }
    await captureClose.click();
  }

  await page.goto("https://workspace.test/");
  await page.waitForFunction(() => document.querySelector("app-shell").traffic.queryLoaded);
  await setup(0);
  await importFile("C:/captures/previous-unannotated.netlog");
  await receipt.getByText(/previous-unannotated\.netlog/).waitFor();
  await intakeIdle();
  await page.evaluate(() => {
    const { context } = globalThis.__workspaceFixture.netlogImport;
    context.incidentMarkers = [];
    context.reproduction = "Preserved late capture context";
    context.constants = { name: "browser constants" };
  });
  const annotatedImport = await holdCommittedReply("import_trace");
  await importFile("C:/captures/annotated-before-import-reply.netlog");
  await annotatedImport.pending();
  const annotatedClear = await holdCommittedReply("clear_traffic");
  await clear.click();
  await annotatedClear.pending();
  await deferInventory();
  await openFileCaptureDetails();
  await inventoryPending();
  await page.evaluate(() => (globalThis.__workspaceFixture.workspaceImportMetadataError = true));
  await annotatedClear.release();
  await captures.getByText(/Capture details could not be refreshed/).waitFor();
  await annotatedImport.release();
  await intakeIdle();
  assert.equal(await action.count(), 0);
  await captures
    .getByRole("heading", { name: "annotated-before-import-reply.netlog", exact: true })
    .waitFor();
  await captureClose.and(captures.locator("button:focus")).waitFor();
  await page.evaluate(() => globalThis.__workspaceFixture.releaseTraceMetadata());
  assert.equal(await captures.getByText(/Capture details could not be refreshed/).count(), 0);
  assert.equal(await captures.locator("netlog-diagnostics").count(), 0);
  await captures.getByText("Original capture information", { exact: true }).click();
  const lateContext = await captures.locator(".capture-provenance pre").textContent();
  assert.match(lateContext, /Preserved late capture context/);
  assert.doesNotMatch(lateContext, /browser constants/);
  await captureClose.click();

  await page.evaluate(() => (globalThis.__workspaceFixture.workspaceImportMetadataError = false));
  await setup(0);
  await importFile("C:/captures/another-requestless.netlog");
  await receipt.getByText(/another-requestless\.netlog/).waitFor();
  await intakeIdle();
  const clearUnrelated = await holdCommittedReply("clear_traffic");
  await clear.click();
  await clearUnrelated.pending();
  await openFileCaptureDetails();
  const retainedHeading = captures.getByRole("heading", {
    name: "annotated-before-import-reply.netlog",
    exact: true,
  });
  await retainedHeading.waitFor();
  const provenance = captures.getByText("Original capture information", { exact: true });
  await provenance.click();
  await provenance.focus();
  await clearUnrelated.release();
  await page.waitForFunction(() => !document.querySelector("app-shell").traffic.removingTraffic);
  assert.equal(await retainedHeading.isVisible(), true);
  assert.equal(await provenance.and(captures.locator("summary:focus")).count(), 1);
  assert.match(
    await captures.locator(".capture-provenance pre").textContent(),
    /Preserved late capture context/,
  );
  await captureClose.click();

  await page.goto("https://workspace.test/");
  await page.waitForFunction(() => document.querySelector("app-shell").traffic.queryLoaded);
  await setup(1);
  for (let index = 0; index < 2; index++) {
    await importFile("C:/captures/duplicate.netlog");
    await page.waitForFunction(
      (index) => globalThis.__workspaceFixture.traces?.length > index,
      index,
    );
    await intakeIdle();
  }
  await page.evaluate(() => {
    const { traces } = globalThis.__workspaceFixture;
    traces[1].importedAt = traces[0].importedAt + 1000;
  });
  await clear.click();
  await page.waitForFunction(() => !document.querySelector("app-shell").traffic.removingTraffic);
  await holdRemoval("undo_traffic_removal");
  await undo.click();
  await removalPending();
  await openFileCaptureDetails();
  const duplicateSources = captures.getByLabel("Source capture", { exact: true });
  await captures.getByText(/The original recorded events are unavailable/).waitFor();
  const duplicateLabels = () =>
    duplicateSources
      .locator("option")
      .evaluateAll((options) => options.map((option) => [option.value, option.textContent]));
  const orderedLabels = [
    ["trace-1", "C:/captures/duplicate.netlog · Import 1"],
    ["trace-0", "C:/captures/duplicate.netlog · Import 2"],
  ];
  assert.deepEqual(await duplicateLabels(), orderedLabels);
  assert.equal(await duplicateSources.inputValue(), "trace-1");
  await releaseRemoval();
  await page.waitForFunction(() => !document.querySelector("app-shell").traffic.removingTraffic);
  assert.deepEqual(await duplicateLabels(), orderedLabels);
  assert.equal(await duplicateSources.inputValue(), "trace-1");
  await captureClose.click();

  const removedSourceName = "removed-from-source-selector.netlog";
  const survivingSourceName = "retained-source-selection.netlog";
  for (const selectedSource of [survivingSourceName, removedSourceName]) {
    await page.goto("https://workspace.test/");
    await page.waitForFunction(() => document.querySelector("app-shell").traffic.queryLoaded);
    await setup(0);
    await importFile(`C:/captures/${removedSourceName}`);
    await receipt.getByText(removedSourceName, { exact: false }).waitFor();
    await intakeIdle();
    const clearBeforeNewSource = await holdCommittedReply("clear_traffic");
    await clear.click();
    await clearBeforeNewSource.pending();
    await page.evaluate(() => (globalThis.__workspaceFixture.workspaceImportMetadataError = true));
    await importFile(`C:/captures/${survivingSourceName}`);
    await receipt.getByText(survivingSourceName, { exact: false }).waitFor();
    await intakeIdle();
    await openFileCaptureDetails();
    const focusedSource = captures.getByLabel("Source capture", { exact: true });
    await focusedSource.selectOption({ label: selectedSource });
    if (selectedSource === survivingSourceName) {
      await openCaptureRaw();
    }
    await focusedSource.focus();
    await clearBeforeNewSource.release();
    await focusedSource.waitFor({ state: "detached" });
    await captureScroll.and(captures.locator(".capture-details-scroll:focus")).waitFor();
    await captures.getByRole("heading", { name: survivingSourceName, exact: true }).waitFor();
    if (selectedSource === removedSourceName) {
      await openCaptureRaw();
    }
    assert.equal(await captureRaw.isVisible(), true);
    await captureClose.click();
  }

  await page.clock.install();
  const expireTimedUndo = () =>
    page.evaluate(() => {
      const state = globalThis.__workspaceFixture;
      const expired = state.traces.find((trace) => trace.name === "timed-clear.netlog");
      const dismissed = new Set(state.dismissedIds);
      state.sessions = state.sessions.filter((row) => !dismissed.has(row.id));
      state.dismissedIds = [];
      state.traces = state.traces.filter((trace) => trace !== expired);
      state.suspendedNetlogs.delete(expired.id);
      state.emitNative("traffic-undo-expired");
    });
  for (const [hasSurvivingCapture, deferImportReply] of [
    [false, false],
    [true, false],
    [false, true],
  ]) {
    await page.goto(
      hasSurvivingCapture ? "https://workspace.test/" : "https://workspace.test/?viewer&empty",
    );
    await page.waitForFunction(() => document.querySelector("app-shell").traffic.queryLoaded);
    await setup(1);
    const heldImport = deferImportReply ? await holdCommittedReply("import_trace") : null;
    await importFile("C:/captures/timed-clear.netlog");
    if (heldImport) {
      await heldImport.pending();
    } else {
      await receipt.getByText(/timed-clear\.netlog/).waitFor();
      await intakeIdle();
    }
    await page.evaluate(() => (globalThis.__workspaceFixture.clearBytes = 100_000_000));
    await clear.click();
    await page.waitForFunction(() => !document.querySelector("app-shell").traffic.removingTraffic);
    if (hasSurvivingCapture) {
      await importFile("C:/captures/kept-after-expiry.netlog");
      await receipt.getByText(/kept-after-expiry\.netlog/).waitFor();
      await intakeIdle();
    } else {
      await traffic
        .getByRole("gridcell", { name: "No HTTP requests available in Traffic.", exact: true })
        .waitFor();
    }
    await openFileCaptureDetails();
    if (hasSurvivingCapture) {
      await captures.getByLabel("Source capture", { exact: true }).selectOption({
        label: "timed-clear.netlog",
      });
    } else {
      await captures.getByRole("heading", { name: "timed-clear.netlog", exact: true }).waitFor();
    }
    const suspendedEvents = captures.getByText(/original recorded events are unavailable/);
    await suspendedEvents.waitFor();
    await page.clock.fastForward(301_000);
    await traffic.getByText("Clear Undo expired.", { exact: true }).waitFor();
    assert.equal(await suspendedEvents.isVisible(), true);
    await expireTimedUndo();
    const name = hasSurvivingCapture ? "kept-after-expiry.netlog" : "No imported captures";
    await captures.getByRole("heading", { name, exact: true }).waitFor();
    if (heldImport) {
      await heldImport.release();
      await intakeIdle();
      assert.equal(
        await page.evaluate(
          () => document.querySelector("app-shell").traffic.traceMetadataRows.length,
        ),
        0,
        "A late import reply restored an expired capture",
      );
    }
    if (hasSurvivingCapture) {
      await openCaptureRaw();
    }
    await captureClose.click();
    if (!hasSurvivingCapture) {
      await traffic
        .getByRole("gridcell", { name: "Import a saved capture to view traffic.", exact: true })
        .waitFor();
    }
  }

  for (const [command, button] of [
    ["clear_traffic", clear],
    ["redo_traffic_clear", redo],
  ]) {
    await page.goto("https://workspace.test/?viewer&empty");
    await page.waitForFunction(() => document.querySelector("app-shell").traffic.queryLoaded);
    await setup(1);
    await importFile("C:/captures/timed-clear.netlog");
    await receipt.getByText(/timed-clear\.netlog/).waitFor();
    await intakeIdle();
    await page.evaluate(() => (globalThis.__workspaceFixture.clearBytes = 100_000_000));
    if (command === "redo_traffic_clear") {
      await clear.click();
      await undo.click();
    }
    const delayed = await holdCommittedReply(command);
    await button.click();
    await delayed.pending();
    await page.clock.fastForward(301_000);
    await expireTimedUndo();
    await delayed.release();
    await page.waitForFunction(() => !document.querySelector("app-shell").traffic.removingTraffic);
    await traffic.getByText(/Clear Undo expired/).waitFor();
    assert.equal(await undo.isVisible(), false, `${command} offered an already expired Undo`);
  }
  console.log(
    "NetLog receipt, diagnostics, linked requests, archive choice and diagnostics-only viewer verified.",
  );
}
