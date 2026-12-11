import assert from "node:assert/strict";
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
const browser = await chromium.connectOverCDP("http://127.0.0.1:" + values.port);
try {
  const page = browser.contexts()[0].pages()[0];
  const errors = [];
  page.on("pageerror", (error) => errors.push(error.message));
  const details = page.getByRole("dialog", { name: "Capture details", exact: true });
  await details.waitFor();
  await details.getByText("0 HTTP requests · 1 recorded event", { exact: true }).waitFor();
  await details.getByText("No HTTP requests could be reconstructed.", { exact: true }).waitFor();
  await details.getByText("No lookup starts recorded", { exact: false }).waitFor();
  const search = details.getByRole("searchbox", { name: "Search events" });
  const failureOutcome = details.getByRole("button", {
    name: "View 1 failure event",
    exact: true,
  });
  for (const [width, height] of [
    [1440, 900],
    [800, 600],
  ]) {
    await page.setViewportSize({ width, height });
    await failureOutcome.press("Enter");
    await details.getByRole("button", { name: "Back to capture summary", exact: true }).waitFor();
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
    await search.fill("HOST_RESOLVER_MANAGER_REQUEST");
    await search.press("Enter");
    const original = details.getByRole("button", { name: "Show original event" });
    await original.click();
    await details.getByText(/"rawExample".*"fixture-only"/).waitFor();
    assert.ok(await details.evaluate((dialog) => dialog.scrollWidth <= dialog.clientWidth + 1));
    await page.screenshot({ path: join(values.output, "netlog-" + width + ".png") });
    await details.getByRole("button", { name: "Hide original event" }).click();
  }
  await page.keyboard.press("Escape");
  await details.waitFor({ state: "hidden" });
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
    await timedOut.getByRole("button", { name: "Show original event" }).press("Enter");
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
  assert.deepEqual(errors, []);
  process.stdout.write(
    "Native browser diagnostics, original event search, archive selection, Clear all and request findings passed.\n",
  );
} finally {
  await browser.close();
}
