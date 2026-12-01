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
  await details.getByText("No lookup starts recorded", { exact: false }).waitFor();
  const search = details.getByRole("searchbox", { name: "Search events" });
  for (const [width, height] of [
    [1440, 900],
    [800, 600],
  ]) {
    await page.setViewportSize({ width, height });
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
  assert.deepEqual(errors, []);
  process.stdout.write(
    "Native browser diagnostics, original event search, archive selection and Clear all passed.\n",
  );
} finally {
  await browser.close();
}
