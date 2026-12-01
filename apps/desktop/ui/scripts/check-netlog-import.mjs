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
          netlog: {
            originalEventsAvailable: true,
            eventCount: sessions ? 2 : 1,
            indexedEventCount: sessions ? 2 : 1,
            requestCount: sessions,
            dnsLookups: sessions ? 3 : 0,
            dnsFailures: 1,
            socketCount: 2,
            tlsHandshakes: 1,
            tlsFailures: 0,
            browser: [{ label: "Version", value: "Chromium fixture" }],
            dns: [null, { sourceId: 13, sourceType: "HOST_RESOLVER", eventIndex: 1 }],
            connections: [],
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
      if (!sessions) {
        state.netlogEvents.pop();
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
  await captures.getByText("1 HTTP request · 2 recorded events", { exact: true }).waitFor();
  await captures.getByText(/3 lookup starts recorded/).waitFor();
  assert.equal(await captures.getByLabel("Source capture", { exact: true }).count(), 0);
  await captures.getByText("Browser details", { exact: true }).click();
  await captures.getByText("Chromium fixture", { exact: true }).waitFor();
  const dns = captures.getByRole("button", { name: "1 DNS failure event", exact: true });
  await dns.focus();
  await page.keyboard.press("Enter");
  const search = captures.getByRole("searchbox", { name: "Search events", exact: true });
  await search.waitFor();
  assert.equal(await search.evaluate((node) => node.getRootNode().activeElement === node), true);
  await page.waitForFunction(
    () => globalThis.__workspaceFixture.lastNetlogQuery?.query.failuresOnly,
  );
  const row = captures
    .locator(".evidence-list li")
    .filter({ hasText: "HOST_RESOLVER_MANAGER_REQUEST" });
  await row.waitFor();
  await row.getByText("Name lookup failed", { exact: true }).waitFor();
  assert.equal(
    await page.evaluate(() => globalThis.__workspaceFixture.calls.netlog_raw_event ?? 0),
    0,
  );
  const rawToggle = row.getByRole("button", { name: "Show original event", exact: true });
  assert.equal(await rawToggle.getAttribute("aria-expanded"), "false");
  await rawToggle.click();
  await row.getByText(/<literal event>/).waitFor();
  assert.equal(
    await row
      .getByRole("button", { name: "Hide original event", exact: true })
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
  await captures.getByRole("button", { name: "Retry", exact: true }).click();
  await row.waitFor();
  assert.equal(await rawToggle.getAttribute("aria-expanded"), "false");
  await captures.getByLabel("Event type").selectOption("request");
  await search.fill("URL_REQUEST_START_JOB");
  await search.press("Enter");
  await captures.getByText("Request startup finished", { exact: true }).waitFor();

  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    const event = state.netlogEvents.find((row) => row.eventType === "URL_REQUEST_START_JOB");
    state.netlogEventsBeforePaging = state.netlogEvents;
    state.netlogEvents = Array.from({ length: 51 }, (_, index) => ({ ...event, index }));
  });
  await search.press("Enter");
  await captures.getByText("1–50 of 51 events", { exact: true }).waitFor();
  await page.evaluate(() => {
    globalThis.__workspaceFixture.netlogEvents.length = 1;
  });
  await captures.getByRole("button", { name: "Next events", exact: true }).press("Enter");
  await captures.getByText("1 event", { exact: true }).waitFor();
  assert.equal(
    await captures.getByText("Request startup finished", { exact: true }).count(),
    1,
    "A page that no longer exists must recover the remaining matching event",
  );
  assert.equal(await captures.getByRole("button", { name: "Previous events" }).count(), 0);
  await page.waitForFunction(
    (input) => input === input.getRootNode().activeElement,
    await search.elementHandle(),
  );
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.netlogEvents = state.netlogEventsBeforePaging;
  });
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
  await traffic.getByRole("searchbox", { name: "Filter or search traffic" }).fill("");
  await traffic.locator("#session-imported-trace-0").click();
  await traffic.getByRole("button", { name: "Details…", exact: true }).click();
  await request.getByRole("tab", { name: "Capture source", exact: true }).click();
  const sourceAction = request.getByRole("button", { name: "View capture details", exact: true });
  await sourceAction.click();
  await captures.getByRole("heading", { name: "netlog.json.gz", exact: true }).waitFor();
  await captures.getByRole("button", { name: "Request 14:1", exact: true }).first().click();
  await request.getByRole("button", { name: "Back to capture details", exact: true }).click();
  await captures.getByRole("button", { name: "Close", exact: true }).click();
  await request.getByRole("tab", { name: "Capture source", selected: true, exact: true }).waitFor();
  await request.getByRole("button", { name: "Close", exact: true }).click();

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
  await importFile("C:/captures/netlog.zip");
  await chooser.getByRole("radio", { name: "failing/netlog.json", exact: true }).check();
  await chooser.getByRole("button", { name: "Open file", exact: true }).click();
  await receipt.getByText(/netlog\.zip · failing\/netlog\.json/).waitFor();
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
  await importFile("C:/captures/diagnostics.json");
  await captures.getByRole("heading", { name: "diagnostics.json", exact: true }).waitFor();
  await captures.getByText("0 HTTP requests · 1 recorded event", { exact: true }).waitFor();
  await captures.getByText(/No lookup starts recorded/).waitFor();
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
    .getByText("0 HTTP requests · 1 recorded event in the original log", { exact: true })
    .waitFor();
  await captures
    .getByText(
      "The original recorded events are unavailable. The saved capture retains the diagnostics summary.",
      { exact: true },
    )
    .waitFor();
  await page.keyboard.press("Escape");
  await traffic.getByRole("button", { name: "Clear all", exact: true }).click();
  await traffic
    .getByText("Cleared browser diagnostics. Reopen the capture file to review them again.", {
      exact: true,
    })
    .waitFor();
  await files.click();
  assert.equal(
    await traffic.getByRole("button", { name: "Capture details…", exact: true }).isEnabled(),
    false,
  );
  console.log(
    "NetLog receipt, diagnostics, linked requests, archive choice and diagnostics-only viewer verified.",
  );
}
