import assert from "node:assert/strict";
import { writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { join } from "node:path";
import { parseArgs } from "node:util";

const { chromium } = createRequire(
  new URL("../../../../e2e/playwright/package.json", import.meta.url),
)("playwright");
const { values } = parseArgs({
  options: { port: { type: "string" }, output: { type: "string" } },
});
assert.ok(values.port && values.output);
// Measure the actual rendered input, not the taller label above it.
async function checkSearchAlignment(scope) {
  const controls = await scope.locator(".event-search").evaluate((form) => {
    const box = (selector) => {
      const { y, height } = form.querySelector(selector).getBoundingClientRect();
      return { center: y + height / 2, height };
    };
    return {
      text: box('input[type="search"]'),
      type: box("select"),
      original: box('input[type="checkbox"]'),
      submit: box('button[type="submit"]'),
      overflow: form.scrollWidth - form.clientWidth,
      unused: form.parentElement.clientWidth - form.offsetWidth,
    };
  });
  const { text, type, original, submit, overflow } = controls;
  for (const control of [type, submit]) {
    assert.ok(Math.abs(text.height - control.height) < 1, JSON.stringify(controls));
  }
  assert.ok(Math.abs(submit.center - original.center) < 1, JSON.stringify(controls));
  if (await scope.page().evaluate(() => innerWidth >= 800)) {
    assert.ok(
      Math.abs(text.center - type.center) < 1 && Math.abs(text.center - submit.center) < 1,
      JSON.stringify(controls),
    );
  }
  assert.ok(overflow <= 1 && controls.unused <= 1, JSON.stringify(controls));
}

// Exercise the same imported handshake through native classification, the
// full-capture counts and both Traffic menus. The signature is a secondary label.
async function checkImportedAlgorithms(workspace) {
  const previous = await workspace.evaluate(({ preferences }) => ({
    extensionColumns: preferences.extensionColumns ?? [],
    extensionHighlights: preferences.extensionHighlights ?? [],
  }));
  const menu = workspace.locator(".list-column-settings");
  const picker = workspace.locator("#traffic-filter-picker");
  const page = workspace.page();
  try {
    await workspace.getByRole("button", { name: "View", exact: true }).click();
    await menu.locator(":scope > summary").click();
    await menu.getByRole("checkbox", { name: "TLS algorithms · TLS certificates" }).check();
    await menu.locator('summary[aria-label^="Highlight rows for TLS algorithms"]').click();
    await menu.getByRole("combobox", { name: /TLS algorithms.*SLH-DSA/ }).selectOption("rose");
    assert.equal(await menu.getByRole("combobox", { name: /TLS algorithms.*X448/ }).count(), 0);
    await page.keyboard.press("Escape");
    const marked = workspace.locator('tr[data-highlight="rose"]');
    await marked.filter({ hasText: "X25519Kyber768Draft00" }).waitFor();
    assert.match(await marked.getAttribute("aria-description"), /SLH-DSA/);
    await workspace.getByRole("button", { name: /Filter TLS algorithms/ }).click();
    await picker.getByRole("checkbox", { name: /SLH-DSA/ }).check();
    assert.equal(await picker.getByRole("checkbox", { name: /X448/ }).count(), 0);
    await picker.getByRole("button", { name: "Apply filter", exact: true }).click();
    await page.waitForFunction(
      () => document.querySelector("app-shell").traffic.totalMatched === 1,
    );
    assert.equal(await marked.count(), 1);
    assert.match(await marked.innerText(), /status-200/);
  } finally {
    await workspace.evaluate(async (traffic, previous) => {
      if (traffic.pickerOpen) await traffic.closePicker();
      traffic.viewMenu.hidePopover();
      await traffic.removeFilterDimension("extension:net.transmog.tls:algorithms");
      traffic.patchPreferences(previous);
    }, previous);
  }
}

const browser = await chromium.connectOverCDP("http://127.0.0.1:" + values.port);
try {
  const page = browser.contexts()[0].pages()[0];
  const errors = [];
  page.on("pageerror", (error) => errors.push(error.message));
  const details = page.getByRole("dialog", { name: "Capture details", exact: true });
  await details.waitFor();
  await details.getByText(/0 HTTP requests · 1 recorded event/u).waitFor();
  await details.getByText("No HTTP requests could be reconstructed.", { exact: true }).waitFor();
  await details
    .locator(".overview")
    .getByText("No lookup starts recorded", { exact: false })
    .waitFor();
  const search = details.getByRole("searchbox", { name: "Search events" });
  const failureOutcome = details.getByRole("button", {
    name: "View all failure events",
    exact: true,
  });
  for (const [width, height] of [
    [1440, 900],
    [800, 600],
  ]) {
    await page.setViewportSize({ width, height });
    await failureOutcome.press("Enter");
    await details.getByRole("button", { name: "Back to Overview", exact: true }).waitFor();
    await details
      .getByRole("combobox", { name: "Event type" })
      .locator("option:checked")
      .filter({ hasText: "Failure events" })
      .waitFor({ state: "attached" });
    await search.press("Escape");
    assert.equal(
      await failureOutcome.evaluate((element) => element.getRootNode().activeElement === element),
      true,
    );
    await failureOutcome.press("Enter");
    await search.fill("HOST_RESOLVER_MANAGER_REQUEST");
    await search.press("Enter");
    const original = details.getByRole("button", { name: "Original JSON" });
    await details.locator(".record-toggle").first().click();
    await original.click();
    await details.getByText(/"rawExample".*"fixture-only"/).waitFor();
    assert.ok(await details.evaluate((dialog) => dialog.scrollWidth <= dialog.clientWidth + 1));
    await page.screenshot({ path: join(values.output, "netlog-" + width + ".png") });
    await details.getByRole("button", { name: "Original JSON" }).click();
    await search.press("Escape");
  }
  // Transfer a summary drill-down, including its return search, into a real
  // second WebView. The owner can then remove this requestless capture.
  await failureOutcome.press("Enter");
  await search.fill("lookup draft");
  const openingLog = page.context().waitForEvent("page");
  await details.getByRole("button", { name: "Open in new window" }).click();
  const logWindow = await openingLog;
  logWindow.on("pageerror", (error) => errors.push(error.message));
  await details.waitFor({ state: "hidden" });
  const log = logWindow.locator("capture-window");
  const back = log.getByRole("button", { name: "Back to Overview" });
  await back.waitFor();
  const detachedSearch = log.getByRole("searchbox", { name: "Search events" });
  assert.equal(await detachedSearch.inputValue(), "lookup draft");
  await detachedSearch.press("Escape");
  await back.waitFor({ state: "hidden" });
  await detachedSearch.waitFor({ state: "hidden" });
  await log.getByRole("tab", { name: "Overview", selected: true }).waitFor();
  await log.getByRole("button", { name: "View all failure events" }).click();
  await log.locator(".record-toggle").first().click();
  await log.getByRole("button", { name: "Original JSON" }).click();
  await log.getByText(/"rawExample".*"fixture-only"/).waitFor();
  const workspace = page.locator("traffic-workspace");
  const zip = join(values.output, "two-logs.zip");
  await workspace.evaluate((traffic, path) => {
    void traffic.importTrace(path);
  }, zip);
  const chooser = page.getByRole("dialog", { name: /Choose a .*file/i });
  await chooser.waitFor();
  await chooser.getByRole("radio", { name: "two/capture.json" }).waitFor();
  assert.equal(await chooser.getByRole("radio").count(), 2);
  await chooser.getByRole("radio", { name: "two/capture.json" }).check();
  await chooser.getByRole("button", { name: "Open file" }).click();
  const receipt = workspace.locator(".trace-import-status");
  await receipt.getByText(/two-logs\.zip · two\/capture\.json/).waitFor();
  await receipt.getByRole("button", { name: "View capture details", exact: true }).click();
  await details.waitFor();
  const selected = details.getByRole("combobox", { name: "Source capture" });
  await selected
    .locator("option:checked")
    .filter({ hasText: "two/capture.json" })
    .waitFor({ state: "attached" });
  await page.keyboard.press("Escape");
  await workspace.getByRole("button", { name: "Clear all", exact: true }).click();
  await workspace
    .getByText("Cleared browser diagnostics. Reopen the capture file to review them again.", {
      exact: true,
    })
    .waitFor();
  await log.getByText("This capture was removed from Traffic.").waitFor();
  assert.equal(await log.locator("netlog-diagnostics").count(), 0);
  await workspace.getByRole("button", { name: "Files", exact: true }).click();
  assert.equal(
    await workspace.getByRole("button", { name: "Capture details…", exact: true }).isEnabled(),
    false,
  );
  await page.keyboard.press("Escape");
  const httpTrace = await workspace.evaluate(
    (traffic, path) => traffic.importTrace(path),
    join(values.output, "http.netlog"),
  );
  const requestRow = workspace.locator("tr[data-session-id]").filter({ hasText: "/retry" });
  const detailsButton = workspace.getByRole("button", { name: "Details…", exact: true });
  const inspectRequest = async () => {
    await requestRow.click();
    const id = await requestRow.getAttribute("data-session-id");
    await page.waitForFunction((id) => {
      const traffic = document.querySelector("app-shell")?.traffic;
      return traffic?.selectedDetail?.id === id && !traffic.removingTraffic;
    }, id);
  };
  await inspectRequest();
  const request = page.getByRole("dialog", { name: "Request details", exact: true });
  for (const [width, height] of [
    [1440, 900],
    [800, 600],
  ]) {
    await page.setViewportSize({ width, height });
    await detailsButton.press("Enter");
    const finding = request.getByRole("button", {
      name: "A related connection attempt timed out. The browser received HTTP 200.",
    });
    await finding.press("Enter");
    const requestSearch = request.getByRole("searchbox", { name: "Search events" });
    await request.getByText("Records supporting this finding").waitFor();
    assert.equal(
      await requestSearch.evaluate((element) => element.getRootNode().activeElement === element),
      true,
    );
    const timedOut = request.locator(".evidence-list li").filter({ hasText: "192.0.2.193:443" });
    await timedOut.getByRole("button", { name: "Original JSON" }).press("Enter");
    await timedOut
      .locator("pre")
      .getByText(/"net_error":-118/)
      .waitFor();
    await page.screenshot({ path: join(values.output, "netlog-request-" + width + ".png") });
    await request
      .getByRole("button", { name: "Back to request details", exact: true })
      .press("Enter");
    assert.equal(
      await finding.evaluate((element) => element.getRootNode().activeElement === element),
      true,
    );
    await page.keyboard.press("Escape");
    await request.waitFor({ state: "hidden" });
  }
  await workspace.getByRole("button", { name: "Clear all", exact: true }).press("Enter");
  await requestRow.waitFor({ state: "hidden" });
  await workspace.getByRole("button", { name: "Undo traffic removal", exact: true }).press("Enter");
  await inspectRequest();
  await detailsButton.press("Enter");
  await request.waitFor();
  await request.getByRole("tab", { name: "Capture source", exact: true }).press("Enter");
  await request.getByRole("button", { name: "View request events", exact: true }).waitFor();
  await page.keyboard.press("Escape");
  await request.waitFor({ state: "hidden" });
  await workspace.getByRole("button", { name: "Redo traffic removal", exact: true }).press("Enter");
  await requestRow.waitFor({ state: "hidden" });
  const originalEventsAvailable = await workspace.evaluate(async (_, id) => {
    const sources = await window.__TAURI_INTERNALS__.invoke("trace_metadata_list");
    return sources.find((source) => source.id === id)?.context.netlog?.originalEventsAvailable;
  }, httpTrace.id);
  assert.equal(originalEventsAvailable, false);
  const capture = join(values.output, "linked.netlog");
  const events = [];
  const add = (id, source, type, phase, params = {}) => {
    events.push({
      source: { id, type: source },
      type,
      time: events.length + 1,
      phase: "PHASE_" + phase,
      params,
    });
  };
  add(9, "DNS_TRANSACTION", "DNS_TRANSACTION", "BEGIN", { hostname: "missing.example" });
  add(9, "DNS_TRANSACTION", "DNS_TRANSACTION", "END", { net_error: -105 });
  const url = "https://assets.example/image.png";
  add(28, "URL_REQUEST", "URL_REQUEST_START_JOB", "BEGIN", {
    method: "GET",
    url: "https://static.example/logo",
  });
  add(28, "URL_REQUEST", "HTTP_TRANSACTION_READ_RESPONSE_HEADERS", "NONE", {
    headers: ["HTTP/1.1 302 Found", "Location: " + url],
  });
  add(28, "URL_REQUEST", "URL_REQUEST_REDIRECTED", "NONE", { location: url });
  add(28, "URL_REQUEST", "URL_REQUEST_START_JOB", "BEGIN", { method: "GET", url });
  add(30, "TCP_CONNECT_JOB", "SOCKET_POOL_CONNECT_JOB_CREATED", "NONE", {
    group_id: "https://assets.example:443",
  });
  add(31, "SOCKET", "SOCKET_ALIVE", "BEGIN", {
    source_dependency: { id: 30, type: "TCP_CONNECT_JOB" },
  });
  add(31, "SOCKET", "TCP_CONNECT_ATTEMPT", "BEGIN", { address: "192.0.2.31:443" });
  add(31, "SOCKET", "TCP_CONNECT_ATTEMPT", "END", { net_error: -118 });
  add(31, "SOCKET", "TCP_CONNECT_ATTEMPT", "BEGIN", { address: "192.0.2.32:443" });
  add(31, "SOCKET", "TCP_CONNECT_ATTEMPT", "END");
  add(28, "URL_REQUEST", "SOCKET_POOL_BOUND_TO_SOCKET", "NONE", {
    source_dependency: { id: 31, type: "SOCKET" },
  });
  add(28, "URL_REQUEST", "HTTP_TRANSACTION_READ_RESPONSE_HEADERS", "NONE", {
    headers: ["HTTP/1.1 200 OK"],
  });
  add(28, "URL_REQUEST", "REQUEST_ALIVE", "END");
  add(33, "SOCKET", "SSL_HANDSHAKE_ERROR", "NONE", {
    net_error: 0,
    remote_address: "192.0.2.33:443",
  });
  add(34, "SOCKET", "TCP_CONNECT", "BEGIN", {
    address_list: ["192.0.2.99:443", "192.0.2.34:443", "192.0.2.35:443"],
  });
  add(34, "SOCKET", "TCP_CONNECT", "END", {
    net_error: -1,
    remote_address: "192.0.2.34:443",
  });
  // A short, unfiltered list doesn't expose regressions in source density or
  // loss of the selected row when opening a history changes the list width.
  for (let id = 100; id < 132; id++) {
    add(id, "TCP_CONNECT_JOB", "SOCKET_POOL_CONNECT_JOB_CREATED", "NONE", {
      group_id: "https://host" + id + ".example:443",
    });
    add(id, "TCP_CONNECT_JOB", "TCP_CONNECT", "END", { net_error: -118 });
  }
  const cache = {
    capacity: 42,
    network_changes: 1,
    entries: [
      {
        hostname: "missing.example",
        error: -105,
        address_family: 1,
        expiration: "3",
        network_changes: 0,
        ttl: 2,
      },
      {
        hostname: "assets.example",
        dns_query_type: 2,
        secure: true,
        ip_endpoints: [{ endpoint_address: "2001:db8::32", endpoint_port: 443 }],
        expiration: "1000",
        network_changes: 1,
      },
      { hostname: "unknown.example" },
    ],
  };
  await writeFile(
    capture,
    JSON.stringify({
      constants: { timeTickOffset: "1767225600000" },
      polledData: { hostResolverInfo: { cache } },
      events,
    }),
  );
  await workspace.evaluate((traffic, path) => traffic.importTrace(path), capture);
  await receipt.getByRole("button", { name: "View capture details", exact: true }).click();
  await details.getByRole("button", { name: "View timeline" }).click();
  await details.locator(".time-grid").getByText("Resolver starts", { exact: true }).waitFor();
  await details.getByRole("tab", { name: "Overview" }).click();
  await details.locator(".diagnostics summary").click();
  await details.getByRole("button", { name: "1 DNS failure event", exact: true }).click();
  await search.fill("missing.example");
  await search.press("Enter");
  await details.locator(".record-toggle").first().click();
  await details.getByText("Name lookup failed", { exact: true }).waitFor();
  await details
    .locator(".event-heading")
    .getByText("missing.example", { exact: true })
    .first()
    .waitFor();
  await search.press("Escape");
  await page.setViewportSize({ width: 1280, height: 820 });
  await details.getByRole("tab", { name: "Events", exact: true }).click();
  await details.locator(".record-toggle").first().waitFor();
  await details.getByRole("button", { name: "Sources", exact: true }).click();
  const sources = details.getByRole("group", { name: "Recorded sources" });
  const last = sources.getByRole("button", { name: /TCP_CONNECT_JOB 131/u });
  await sources.locator(".source-row").first().waitFor();
  const visibleSources = () =>
    sources.evaluate((list) => {
      const top = list.querySelector(".source-columns").getBoundingClientRect().bottom;
      const bottom = Math.min(
        list.getBoundingClientRect().bottom,
        list.closest(".capture-details-scroll").getBoundingClientRect().bottom,
      );
      return Array.from(list.querySelectorAll("button"))
        .filter((row) => {
          const box = row.getBoundingClientRect();
          return box.top >= top - 1 && box.bottom <= bottom + 1;
        })
        .map((row) => row.textContent);
    });
  await page.screenshot({ path: join(values.output, "netlog-source-list.png") });
  const visible = await visibleSources();
  assert.ok(visible.length >= 20, "Expected 20 sources at 1280 × 820, saw " + visible.length);
  await sources.locator(".source-row").first().press("End");
  await last.press("Enter");
  await details.getByRole("button", { name: "Expand events", exact: true }).waitFor();
  await sources.evaluate(
    () => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve))),
  );
  assert.ok((await visibleSources()).some((label) => label.includes("TCP_CONNECT_JOB 131")));
  await details.getByRole("button", { name: "Back to sources", exact: true }).press("Enter");
  await last.and(details.locator("button:focus")).waitFor();
  await sources.evaluate(
    () => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve))),
  );
  assert.ok((await visibleSources()).some((label) => label.includes("TCP_CONNECT_JOB 131")));
  const button = (name, scope = details) => scope.getByRole("button", { name, exact: true });
  const goToTab = (name) => details.getByRole("tab", { name, exact: true }).click();
  const selectForComparison = (name, scope = details) =>
    scope.getByRole("checkbox", { name: "Compare " + name, exact: true }).check();
  const pendingSocket = sources.getByRole("button", { name: /SOCKET 34/u });
  await last.press("Home");
  const pendingResult = await pendingSocket.locator(".source-result").textContent();
  await pendingSocket.click();
  await details.getByRole("checkbox", { name: "Group repeats" }).uncheck();
  const candidates = details.locator(".record-toggle").filter({ hasText: /Start TCP connection/u });
  assert.match(await candidates.innerText(), /192\.0\.2\.99:443, 192\.0\.2\.34:443 \+1/u);
  const pendingEnd = await details
    .locator(".record-toggle")
    .filter({ hasText: /End TCP connection/u })
    .innerText();
  assert.match(pendingEnd, /192\.0\.2\.34:443/u);
  assert.doesNotMatch(pendingEnd, /192\.0\.2\.99:443/u);
  await button("Back to sources").click();
  await goToTab("Connections");
  const pendingSummary = details.locator(".finding").filter({ hasText: "192.0.2.34:443" });
  assert.deepEqual(
    [pendingResult, await pendingSummary.locator("strong + span").textContent()],
    ["Pending", "Pending"],
  );
  await goToTab("Events");
  await sources.getByRole("button", { name: /SOCKET 33.*TLS handshake failed/u }).click();
  const handshake = details.locator(".record-toggle").filter({ hasText: "SSL_HANDSHAKE_ERROR" });
  await handshake.waitFor();
  assert.match(await handshake.innerText(), /TLS handshake failed/u);
  assert.doesNotMatch(await handshake.innerText(), /Connected/u);
  await button("Back to sources").click();
  await search.fill("type:URL_REQUEST 28:2");
  await search.press("Enter");
  const redirectedStep = sources.getByRole("button", { name: /Step 28:2/u });
  await redirectedStep.click();
  const highlighted = details.locator(".traffic-hops [data-matched]");
  await highlighted.filter({ hasText: "Request 28:2" }).waitFor();
  assert.equal(await highlighted.count(), 1);
  await button("Back to sources").click();
  await search.fill("type:socket id:31 is:error");
  await search.press("Enter");
  await details.getByText("1 source", { exact: true }).waitFor();
  assert.equal(await sources.locator(".source-row").count(), 1);
  await selectForComparison("SOCKET 31");
  await search.fill("id:28,31");
  await search.press("Enter");
  await selectForComparison("URL_REQUEST 28");
  await button("Compare (2)").click();
  const records = details.locator(".record-toggle");
  await records.nth(11).waitFor();
  assert.equal(await records.count(), 12);
  await button("UTC times").click();
  await details.getByText("00:00:00.003", { exact: true }).waitFor();
  const times = await records.locator(".record-time").allTextContents();
  assert.deepEqual(times, [...times].sort());
  assert.match(await records.first().innerText(), /URL_REQUEST 28/u);
  assert.match(await records.nth(4).innerText(), /SOCKET 31/u);
  await page.screenshot({ path: join(values.output, "netlog-comparison.png") });
  await button("UTC times").click();
  await button("Clear source selection").click();
  await search.fill("");
  await search.press("Enter");
  await goToTab("Timeline");
  const bins = details.locator(".bin-strip button");
  await bins.first().click();
  await bins.first().press("Shift+ArrowRight");
  assert.equal(await details.locator('.bin-strip button[aria-pressed="true"]').count(), 2);
  await details.getByText(/4 matches · 4 events in this interval/u).waitFor();
  await details.locator(".record-toggle").first().click();
  await details.locator(".bin-strip button[data-marked]").waitFor();
  await button("View events in range").click();
  await details.locator(".range-filter").waitFor();
  await details.locator(".record-toggle").first().waitFor();
  await button("Sources").click();
  await details.getByText("2 sources", { exact: true }).waitFor();
  await button("Clear range").click();
  await sources.locator(".source-row").first().press("End");
  await last.waitFor();
  await goToTab("DNS");
  const resolver = details.getByRole("region", { name: "Host resolver cache" });
  const cacheFilter = resolver.getByRole("combobox", { name: "DNS cache status" });
  await cacheFilter.selectOption("Unknown");
  await button("unknown.example", resolver).waitFor();
  assert.equal(await resolver.locator("tbody tr").count(), 1);
  await cacheFilter.selectOption("stale");
  await resolver.getByText("Network changed", { exact: true }).waitFor();
  await resolver
    .getByText(/ UTC[+−]\d\d:\d\d$/u)
    .first()
    .waitFor();
  await button("UTC times").click();
  await resolver.getByText("2026-01-01 00:00:00.003 UTC", { exact: true }).waitFor();
  await button("UTC times").click();
  await cacheFilter.selectOption("");
  const cacheInput = resolver.getByRole("searchbox", { name: "Filter DNS cache" });
  await cacheInput.fill("2001:db8");
  await resolver.getByText("[2001:db8::32]:443", { exact: true }).waitFor();
  await resolver.getByText("AAAA · Secure", { exact: true }).waitFor();
  await button("missing.example", resolver).waitFor({ state: "hidden" });
  await button("assets.example", resolver).waitFor();
  await cacheInput.fill("");
  await button("missing.example", resolver).click();
  await sources.getByRole("button", { name: /DNS_TRANSACTION 9/u }).waitFor();
  assert.equal(await search.inputValue(), "missing.example");
  await search.fill("assets.example");
  await filterSelect("socket:failures");
  const socket = details.getByRole("button", { name: /SOCKET 31.*assets.example/u });
  await socket.waitFor();
  await filterSelect("");
  for (const width of [1440, 960, 800]) {
    await page.setViewportSize({ width, height: width === 800 ? 600 : 800 });
    await socket.press("Enter");
    await details.getByText("Hostname from linked source 30", { exact: true }).waitFor();
    await checkSearchAlignment(details);
    const failed = details.getByRole("button", { name: /TCP attempt.*192\.0\.2\.31:443.*-118/u });
    await failed.waitFor();
    assert.equal(await failed.getAttribute("aria-expanded"), "false");
    assert.ok(await details.evaluate((dialog) => dialog.scrollWidth <= dialog.clientWidth + 1));
    await page.screenshot({ path: join(values.output, "netlog-sources-" + width + ".png") });
    await failed.press("Enter");
    await details.getByText("Attempt address", { exact: true }).waitFor();
    const raw = failed.locator("..").getByRole("button", { name: "Original JSON", exact: true });
    await raw.click();
    await details.locator(".source-history pre").filter({ hasText: "-118" }).waitFor();
    await details.getByRole("button", { name: "Expand events", exact: true }).click();
    await details.getByRole("button", { name: "Collapse events", exact: true }).click();
    assert.equal(await failed.getAttribute("aria-expanded"), "false");
    await details.getByRole("button", { name: "Back to sources", exact: true }).press("Enter");
  }
  await details
    .getByRole("button", { name: /URL_REQUEST 28/u })
    .first()
    .click();
  const destination = details
    .locator(".source-history .inline-actions")
    .filter({ hasText: "Request 28:2" })
    .first();
  await destination.getByRole("button", { name: "Show in Traffic", exact: true }).click();
  await details.waitFor({ state: "hidden" });
  await workspace.locator('tr[aria-selected="true"]').filter({ hasText: "/image.png" }).waitFor();
  const backToCapture = button("Back to capture details", workspace);
  await backToCapture.click();
  await button("Request 28:1").waitFor();
  assert.equal(await search.inputValue(), "assets.example");
  // The bookmarked dialog stays mounted. Traffic can change before Back.
  await button("Show in Traffic", destination).click();
  const logo = workspace.locator("tr[data-session-id]").filter({ hasText: "/logo" });
  // The popup can refresh before Traffic finishes enabling its controls.
  const trafficAction = (name) => button(name, workspace).and(workspace.locator("button:enabled"));
  const undoClear = trafficAction("Undo traffic removal");
  await logo.click();
  await page.keyboard.press("Delete");
  await logo.waitFor({ state: "hidden" });
  await backToCapture.click();
  await details
    .locator(".traffic-hops .inline-actions")
    .filter({ hasText: "Request 28:1 is no longer in Traffic." })
    .waitFor();
  await button("Request 28:2").waitFor();
  assert.equal(await search.inputValue(), "assets.example");
  await details.getByRole("button", { name: "Close", exact: true }).click();
  await undoClear.click();
  await logo.waitFor();
  await workspace.locator("tr[data-session-id]").filter({ hasText: "/image.png" }).click();
  await workspace.getByRole("button", { name: "View NetLog events", exact: true }).click();
  const relatedActivity = details.getByRole("checkbox", { name: /Include related activity/u });
  await relatedActivity.waitFor();
  assert.equal(await relatedActivity.isChecked(), false);
  await details.getByText("This request (4)", { exact: true }).waitFor();
  await button("Response headers").click();
  await details
    .locator('.record-toggle[aria-expanded="true"]')
    .filter({ hasText: /HTTP 200/u })
    .waitFor();
  await details.locator(".record-toggle").filter({ hasText: "→ SOCKET 31" }).click();
  await details.getByRole("button", { name: "Request 28:2", exact: true }).first().waitFor();
  assert.equal(await details.getByRole("button", { name: "Request 28:1", exact: true }).count(), 0);
  const socketLink = button("Related source SOCKET 31");
  const joinSocket = socketLink.locator("..").getByRole("button", { name: "Show together" });
  await joinSocket.press("Enter");
  const linked = details.getByRole("group", { name: "Linked sources" });
  await button("URL_REQUEST 28", linked).waitFor();
  await button("SOCKET 31", linked).waitFor();
  await details
    .locator('.record-toggle[aria-expanded="true"]')
    .filter({ hasText: "URL_REQUEST 28" })
    .waitFor();
  await details
    .locator(".record-toggle")
    .filter({ hasText: /SOCKET 31.*-118/u })
    .waitFor();
  await button("Back to request events").press("Enter");
  await joinSocket.and(details.locator("button:focus")).waitFor();
  await socketLink.press("Enter");
  await details.getByText("Source 31", { exact: true }).waitFor();
  await button("Back to request events").press("Enter");
  await socketLink.and(details.locator("button:focus")).waitFor();
  await button("Request 28:2").first().waitFor();
  assert.equal(await button("Request 28:1").count(), 0, "Back lost the redirect hop filter");
  await details.getByRole("button", { name: /Entire capture/u }).click();
  await details.getByRole("button", { name: "Sources", exact: true }).click();
  await details
    .getByRole("group", { name: "Recorded sources" })
    .getByRole("button", { name: /URL_REQUEST 28/u })
    .waitFor();
  await search.fill("assets.example");
  await search.press("Enter");
  await details
    .getByRole("button", { name: /URL_REQUEST 28/u })
    .first()
    .click();
  await destination.getByRole("button", { name: "Show in Traffic", exact: true }).waitFor();
  const responseName = /Response headers.*HTTP 302/u;
  await details.getByRole("button", { name: responseName }).press("Enter");
  await button("Show together with SOCKET 31").click();
  await button("SOCKET 31", linked).waitFor();
  await button("Back to previous source").click();
  await details
    .locator(".related")
    .getByRole("button", { name: /^SOCKET 31/u })
    .click();
  const attemptName = /TCP attempt.*192\.0\.2\.31:443.*-118/u;
  await details.getByRole("button", { name: attemptName }).press("Enter");
  const nextWindow = page.context().waitForEvent("page");
  await details.getByRole("button", { name: "Open in new window" }).click();
  const detached = await nextWindow;
  detached.on("pageerror", (error) => errors.push(error.message));
  await details.waitFor({ state: "hidden" });
  const host = detached.locator("capture-window");
  const attempt = host.getByRole("button", { name: attemptName });
  await attempt.waitFor();
  assert.equal(await attempt.getAttribute("aria-expanded"), "true");
  await button("Back to previous source", host).click();
  await host.getByRole("button", { name: "Request 28:1", exact: true }).waitFor();
  assert.equal(
    await host.getByRole("searchbox", { name: "Search events" }).inputValue(),
    "assets.example",
  );
  assert.equal(await detached.locator("app-shell").count(), 0);
  const response = host.getByRole("button", { name: responseName });
  await response.waitFor();
  assert.equal(await response.getAttribute("aria-expanded"), "true");
  await response.press("Enter");
  for (const width of [440, 600, 800, 1280]) {
    await detached.setViewportSize({ width, height: width < 800 ? 640 : 840 });
    await checkSearchAlignment(host);
    if (width === 1280) {
      const history = host.locator(".source-history");
      assert.equal(await history.locator(".record-toggle").count(), 7);
      assert.ok(
        await history.evaluate((pane) => pane.scrollHeight <= pane.clientHeight + 1),
        "Both redirect hops and all seven records should fit without scrolling",
      );
    }
    await detached.screenshot({ path: join(values.output, "netlog-detached-" + width + ".png") });
  }
  await detached.screenshot({ path: join(values.output, "netlog-detached.png") });
  await selectForComparison("SOCKET 31", host);
  await button("Compare (2)", host).click();
  await host.getByRole("checkbox", { name: "Group repeats" }).uncheck();
  await host.locator(".record-toggle").nth(11).waitFor();
  const comparedRequest = button("URL_REQUEST 28", host.locator(".comparison-key"));
  await host.locator(".record-toggle").nth(4).press("Enter");
  await comparedRequest.press("Enter");
  await button("Request 28:1", host).waitFor();
  await button("Back to comparison", host).press("Enter");
  await comparedRequest.and(host.locator("button:focus")).waitFor();
  assert.equal(await host.locator(".record-toggle").count(), 12);
  assert.equal(await host.locator(".record-toggle").nth(4).getAttribute("aria-expanded"), "true");
  await comparedRequest.click();
  await button("Request 28:1", host).waitFor();
  await button("Clear source selection", host).click();
  await button("Back to sources", host).waitFor();
  await host
    .locator(".source-history .inline-actions")
    .filter({ hasText: "Request 28:1" })
    .first()
    .getByRole("button", { name: "Show in Traffic", exact: true })
    .click();
  await workspace.locator('tr[aria-selected="true"]').filter({ hasText: "/logo" }).waitFor();
  await page.waitForFunction(() => document.hasFocus());
  assert.equal(detached.isClosed(), false);
  await button("UTC times", host).click();
  await host.getByRole("button", { name: "Request 28:2", exact: true }).click();
  await request.waitFor();
  await request
    .getByText("Request started · 2026-01-01 00:00:00.006 UTC", { exact: true })
    .waitFor();
  await workspace.locator('tr[aria-selected="true"]').filter({ hasText: "/image.png" }).waitFor();
  await page.waitForFunction(() => document.hasFocus());
  await page.keyboard.press("Escape");
  await request.waitFor({ state: "hidden" });
  await host.locator(".record-toggle").first().press("Enter");
  await host.getByRole("button", { name: "Original JSON", exact: true }).first().click();
  const rawEvent = host.locator(".source-history pre").first();
  await rawEvent.waitFor();
  await workspace.locator('tr[aria-selected="true"]').filter({ hasText: "/image.png" }).click();
  await page.keyboard.press("Delete");
  await undoClear.waitFor();
  await host
    .locator(".traffic-hops .inline-actions")
    .filter({ hasText: "Request 28:2 is no longer in Traffic." })
    .waitFor();
  assert.equal(await button("Request 28:2", host).count(), 0);
  assert.equal(await button("Request 28:1", host).count(), 1);
  assert.equal(await rawEvent.isVisible(), true);
  await undoClear.press("Enter");
  await button("Request 28:2", host).waitFor();
  assert.equal(await rawEvent.isVisible(), true);
  await trafficAction("Clear all").press("Enter");
  await undoClear.waitFor();
  await rawEvent.waitFor({ state: "hidden", timeout: 3000 });
  assert.equal(await button("Request 28:1", host).count(), 0);
  await undoClear.press("Enter");
  await button("Request 28:1", host).waitFor();
  assert.equal(await rawEvent.count(), 0);
  assert.equal(
    await host.getByRole("searchbox", { name: "Search events" }).inputValue(),
    "assets.example",
  );
  await trafficAction("Redo traffic removal").press("Enter");
  await button("Request 28:1", host).waitFor({ state: "hidden" });
  await host.getByText(/The original recorded events are unavailable/u).waitFor();
  await undoClear.press("Enter");
  await button("Request 28:1", host).waitFor();
  await host.getByRole("tab", { name: "Connections", exact: true }).click();
  for (const summary of await host.locator(".finding-row:visible > summary").all())
    await summary.click();
  const connectionLink = button("Request 28:2", host.locator(".network-overview")).first();
  await connectionLink.waitFor();
  const image = workspace.locator("tr[data-session-id]").filter({ hasText: "/image.png" });
  await trafficAction("Clear all").waitFor();
  await page.setViewportSize({ width: 1280, height: 820 });
  await image.click();
  await page.keyboard.press("Delete");
  await image.waitFor({ state: "hidden" });
  await connectionLink.waitFor({ state: "hidden" });
  await logo.waitFor();
  await undoClear.click();
  await connectionLink.waitFor();
  // The same inspector must distinguish cache revalidation, a bodyless
  // response and a payload omitted by the capture.
  events.length = 0;
  for (const status of [304, 205, 200]) {
    add(status, "URL_REQUEST", "URL_REQUEST_START_JOB", "BEGIN", {
      method: "GET",
      url: "https://body.example/status-" + status,
    });
    if (status === 200) {
      add(status, "URL_REQUEST", "SOCKET_POOL_BOUND_TO_SOCKET", "NONE", {
        source_dependency: { id: 201, type: "SOCKET" },
      });
      add(201, "SOCKET", "SSL_CONNECT", "END", {
        version: "TLS 1.3",
        cipher_suite: 4865,
        is_resumed: false,
        key_exchange_group: 25497,
        peer_signature_algorithm: 0x0911,
      });
    }
    add(status, "URL_REQUEST", "HTTP_TRANSACTION_READ_RESPONSE_HEADERS", "NONE", {
      headers: ["HTTP/1.1 " + status + " Test"],
    });
    if (status === 304) {
      add(status, "URL_REQUEST", "HTTP_CACHE_READ_DATA", "BEGIN");
      add(status, "URL_REQUEST", "HTTP_CACHE_READ_DATA", "END");
      add(status, "URL_REQUEST", "URL_REQUEST_JOB_FILTERED_BYTES_READ", "NONE", { byte_count: 8 });
    }
    add(status, "URL_REQUEST", "REQUEST_ALIVE", "END");
  }
  const bodies = join(values.output, "body-states.netlog");
  await writeFile(bodies, JSON.stringify({ constants: {}, events }));
  await workspace.evaluate((traffic, path) => traffic.importTrace(path), bodies);
  const bodyInspector = workspace.locator('message-inspector[side="response"]').first();
  const notice = bodyInspector.locator(".body-notice");
  const viewer = bodyInspector.getByRole("combobox", { name: "Body viewer" });
  const metadata = bodyInspector.locator('.body-preview[data-copy-label="Body metadata"]');
  for (const [status, explanation] of [
    [304, /304 Not Modified.*cached representation/u],
    [205, /No response body expected/u],
    [200, /doesn’t include the response body/u],
  ]) {
    await workspace
      .locator("tr[data-session-id]")
      .filter({ hasText: "/status-" + status })
      .click();
    await bodyInspector.getByRole("button", { name: "Body", exact: true }).click();
    await notice.filter({ hasText: explanation }).waitFor();
    if (status === 304) {
      await viewer.selectOption("metadata");
      await metadata.waitFor();
      const data = JSON.parse(await metadata.innerText());
      assert.equal(data.filteredBytes, "8");
      assert.equal(data.observedBytes, 0);
      assert.equal(data.retainedBytes, 0);
      await viewer.selectOption("auto");
    }
  }
  await viewer.selectOption("metadata");
  await metadata.waitFor();
  assert.equal(JSON.parse(await metadata.innerText()).availability, "Not recorded");
  await checkImportedAlgorithms(workspace);

  // Repeated decisions cross the native read limit. Exercise the full typed
  // JSONL import and a match inside the collapsed run in a real WebView.
  const cookies = join(values.output, "decisions.jsonl");
  events.length = 0;
  add(27, "URL_REQUEST", "URL_REQUEST_START_JOB", "BEGIN", {
    method: "GET",
    url: "https://cookie-test.example/style.css",
  });
  for (let i = 0; i < 60; i++) {
    const status =
      i < 55
        ? "INCLUDE"
        : i === 59
          ? "INCLUDE, WARN_SAMESITE_UNSPECIFIED_CROSS_SITE_CONTEXT"
          : "EXCLUDE_SAMESITE_LAX";
    add(27, "URL_REQUEST", "COOKIE_INCLUSION_STATUS", "NONE", { operation: "send", status });
  }
  add(27, "URL_REQUEST", "HTTP_TRANSACTION_READ_RESPONSE_HEADERS", "NONE", {
    headers: ["HTTP/1.1 200 OK"],
  });
  add(27, "URL_REQUEST", "SOCKET_POOL_BOUND_TO_SOCKET", "NONE", {
    source_dependency: { id: 123, type: "SOCKET" },
  });
  add(123, "SOCKET", "SOCKET_ALIVE", "BEGIN");
  add(27, "URL_REQUEST", "REQUEST_ALIVE", "END");
  const constants = {
    clientInfo: {
      name: "Example Browser",
      os_type: "Windows",
      command_line: '"C:\\Program Files\\Example Browser\\example.exe" --profile-directory=Private',
    },
  };
  await writeFile(
    cookies,
    [
      { type: "constants", constants },
      ...events.map((event) => ({ type: "event", event })),
      { type: "end" },
    ]
      .map((r) => JSON.stringify(r))
      .join("\n"),
  );
  await workspace.evaluate((traffic, path) => traffic.importTrace(path), cookies);
  const stylesheet = workspace
    .locator("tr[data-session-id]")
    .filter({ hasText: "cookie-test.example" });
  await stylesheet.filter({ hasText: "example.exe" }).click();
  await button("View NetLog events", workspace).click();
  const decisions = details
    .locator(".event-group")
    .filter({ hasText: /60 decisions · 56 included · 4 excluded · 1 warning/u });
  await decisions.waitFor();
  await decisions.click();
  await details.locator('[data-record="1"]').waitFor();
  await decisions.click();
  await details.locator('[data-group="1"][aria-expanded="false"]').waitFor();
  await decisions.click();
  await details.getByRole("button", { name: "EXCLUDE_SAMESITE_LAX", exact: true }).click();
  await details.locator('[data-record="56"][aria-expanded="true"]').press("Home");
  await decisions.click();
  await details.locator('[data-group="1"][aria-expanded="false"]').waitFor();
  await search.fill("COOKIE_INCLUSION_STATUS");
  await search.press("Enter");
  await button("Sources").click();
  await sources.locator(".source-row").first().click();
  await details.locator('[data-record="1"][aria-expanded="true"]').waitFor();
  await search.fill("EXCLUDE_SAMESITE");
  await search.press("Enter");
  await sources.locator(".source-row").first().click();
  await details.locator('[data-record="56"][aria-expanded="true"]').waitFor();
  await button("Next match").click();
  await details.locator('[data-record="57"][aria-expanded="true"]').waitFor();
  await details.locator('[data-source-link="related-123"]').click();
  await button("Back to previous source").click();
  await details.getByText("Match 2 of 4", { exact: true }).waitFor();
  await button("Previous match").click();
  await details.locator('[data-record="56"][aria-expanded="true"]').waitFor();
  // The first search term occurs later, inside the folded cookie group.
  await search.fill("WARN_SAMESITE URL_REQUEST_START_JOB");
  await search.press("Enter");
  await sources.locator(".source-row").first().click();
  await details.locator('[data-record="0"][aria-expanded="true"]').waitFor();
  await button("Next match").press("Enter");
  await details.locator('[data-record="60"][aria-expanded="true"]').waitFor();
  await details.getByText("Match 2 of 2", { exact: true }).waitFor();
  await button("Previous match").click();
  await details.locator('[data-record="0"][aria-expanded="true"]').waitFor();
  await button("Close").click();
  async function filterSelect(value) {
    await details.getByRole("combobox", { name: "Event type" }).selectOption(value);
  }
  assert.deepEqual(errors, []);
  process.stdout.write(
    "Native browser diagnostics, original event search, archive selection, Clear all, request findings and Traffic navigation passed.\n",
  );
} finally {
  await browser.close();
}
