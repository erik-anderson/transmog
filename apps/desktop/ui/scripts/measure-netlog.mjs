import assert from "node:assert/strict";
import { glob, readFile, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";

const { chromium } = createRequire(
  new URL("../../../../e2e/playwright/package.json", import.meta.url),
)("playwright");
const [profile, fixture, cycleCount, statePath, storage, lifecycle, viewer, middleRecord] =
  process.argv.slice(2);
const sampledPath = `${statePath}.sampled`;
let phase = "";
let sampleTicket = 0;
async function setPhase(next) {
  if (phase) {
    // Keep the completed phase visible until the native sampler records it.
    // The ticket ensures the sample comes after this phase's operation.
    const ticket = `${++sampleTicket}\n`;
    await writeFile(statePath, `${phase}\n${ticket}`);
    const deadline = performance.now() + 10_000;
    while (true) {
      const sampled = await readFile(sampledPath, "utf8").catch((error) => {
        if (error.code !== "ENOENT") {
          throw error;
        }
      });
      if (sampled === ticket) {
        break;
      }
      if (performance.now() >= deadline) {
        throw new Error(`No native memory sample for phase ${phase}`);
      }
      await delay(20);
    }
  }
  await writeFile(statePath, `${next}\n\n`);
  phase = next;
}

let browser;
const deadline = performance.now() + 30_000;
while (!browser && performance.now() < deadline) {
  for await (const endpoint of glob("**/DevToolsActivePort", { cwd: profile })) {
    try {
      const port = Number((await readFile(join(profile, endpoint), "utf8")).split(/\r?\n/)[0]);
      if (port > 0 && port < 65536) {
        browser = await chromium.connectOverCDP(`http://127.0.0.1:${port}`, { timeout: 3000 });
        break;
      }
    } catch {
      // WebView2 may publish the endpoint before it can accept connections.
    }
  }
  if (!browser) await delay(100);
}
assert.ok(browser, "Desktop DevTools endpoint was unavailable");
try {
  const context = browser.contexts()[0];
  let page;
  const workbenchDeadline = performance.now() + 30_000;
  while (!page && performance.now() < workbenchDeadline) {
    page = context
      .pages()
      .find((target) => target.url().startsWith("http://transmog-ui.localhost"));
    if (!page) {
      await delay(100);
    }
  }
  assert.ok(page, "Desktop workbench page was unavailable");
  await page.waitForFunction(() => document.querySelector("app-shell")?.traffic?.queryLoaded);
  if (viewer === "true") {
    const details = page.getByRole("dialog", { name: "Capture details", exact: true });
    await details.waitFor({ timeout: 10_000 });
    await page.keyboard.press("Escape");
    await details.waitFor({ state: "hidden" });
  }
  const cdp = await context.newCDPSession(page);
  const workspace = page.locator("traffic-workspace");
  const heap = async () => {
    await cdp.send("HeapProfiler.collectGarbage");
    return (await cdp.send("Runtime.getHeapUsage")).usedSize;
  };
  const output = [];
  for (let cycle = 0; cycle < Number(cycleCount); cycle++) {
    await setPhase(`before-import-${cycle}`);
    const baselineHeapBytes = await heap();
    await setPhase(`import-${cycle}`);
    const started = performance.now();
    const trace = await workspace.evaluate(
      (traffic, { path, storage }) =>
        traffic.importTrace(path, storage === "temporary" ? true : undefined),
      { path: fixture, storage },
    );
    const importMs = performance.now() - started;
    assert.ok(trace, "Fixture did not import");
    await setPhase(`loaded-${cycle}`);
    const loadedHeapBytes = await heap();
    await setPhase(`search-${cycle}`);
    const queryInput = {
      traceId: trace.id,
      middleRecord: middleRecord ? Number(middleRecord) : null,
    };
    const evidence = await page.evaluate(async ({ traceId, middleRecord }) => {
      const query = async (text, scope = {}) => {
        const start = performance.now();
        const page = await window.__TAURI_INTERNALS__.invoke("netlog_events", {
          traceId,
          query: { search: text, limit: 50, ...scope },
        });
        return { ms: performance.now() - start, events: page.events };
      };
      try {
        const late = await query("192.0.2.193:443");
        const absent = await query("term-absent-from-fixture");
        const first = await query("");
        const preview = async (event) =>
          event
            ? window.__TAURI_INTERNALS__
                .invoke("netlog_raw_event", { traceId, index: event.index })
                .catch(() => null)
            : null;
        const original = await preview(late.events[0] ?? first.events[0]);
        const request = late.events[0]?.requests?.[0];
        const requestPage = request
          ? await query("", { originalRequestId: request.originalId })
          : null;
        const sourceId = late.events[0]?.sourceId;
        const sourcePage = sourceId === undefined ? null : await query("", { sourceId });
        const details = request
          ? await window.__TAURI_INTERNALS__
              .invoke("netlog_request_context", {
                traceId,
                originalId: request.originalId,
                id: request.id,
              })
              .catch(() => null)
          : null;
        const finding = details?.connections.find((finding) =>
          finding.records.includes(late.events[0].index),
        );
        const supporting = finding
          ? await window.__TAURI_INTERNALS__.invoke("netlog_events", {
              traceId,
              query: { records: finding.records },
            })
          : null;
        const supportEvent = supporting?.events.find(
          (event) => event.index === late.events[0].index,
        );
        const supportPreview = await preview(supportEvent);
        const requestScopedCount =
          requestPage?.events[0]?.index === 0 &&
          requestPage.events.every((event) =>
            event.requests.some(
              (link) => link.id === request.id && link.originalId === request.originalId,
            ),
          )
            ? requestPage.events.length
            : null;
        const sourceScopedCount =
          sourcePage?.events.length &&
          sourcePage.events.every((event) => event.sourceId === sourceId) &&
          (sourcePage.events.length !== 1 || sourcePage.events[0].index === late.events[0].index)
            ? sourcePage.events.length
            : null;
        let coverage;
        if (middleRecord !== null) {
          const verified = async (event, index, kind) => {
            if (event?.index !== index || event.eventType !== kind) {
              return false;
            }
            const raw = await preview(event);
            if (!raw || raw.truncated) {
              return false;
            }
            const value = JSON.parse(raw.json);
            return (value.name ?? value.type) === kind && (value.time ?? value.ts / 1000) === index;
          };
          const middle = await query("", { records: [middleRecord] });
          coverage = {
            earlyRecord: await verified(first.events[0], 0, "URL_REQUEST_START_JOB"),
            middleRecord: await verified(middle.events[0], middleRecord, "SOCKET_ALIVE"),
            rareMatches: late.events.length,
            requestScopedCount,
            sourceScopedCount,
          };
        }
        return {
          detailsLateEvent: !!supportPreview?.json?.includes("192.0.2.193:443"),
          lateEvent: late.events[0]?.index ?? null,
          latePreview: !!original?.json?.includes("192.0.2.193:443"),
          searchMs: {
            first: first.ms,
            rare: late.ms,
            absent: absent.ms,
            request: requestScopedCount === null ? null : requestPage.ms,
            source: sourceScopedCount === null ? null : sourcePage.ms,
          },
          absentMatches: absent.events.length,
          ...(coverage && { coverage }),
        };
      } catch (error) {
        return {
          searchError: error?.message ?? String(error),
          lateEvent: null,
          latePreview: false,
        };
      }
    }, queryInput);
    if (evidence.coverage) {
      evidence.coverage.eventCount = trace.context?.netlog?.eventCount ?? null;
      evidence.coverage.indexedEventCount = trace.context?.netlog?.indexedEventCount ?? null;
    }
    if (trace.context?.netlog?.indexedEventCount >= 100000) {
      await setPhase("windows-" + cycle);
      await workspace.evaluate((traffic, id) => traffic.showTraceMetadata(id), trace.id);
      const dialog = page.getByRole("dialog", { name: "Capture details", exact: true });
      await dialog.getByRole("tab", { name: "Events", exact: true }).click();
      const history = dialog.locator(".source-history");
      await history.locator("[data-position]").first().waitFor({ timeout: 120000 });
      const count = await history.evaluate((el) => el.closest("netlog-diagnostics").eventCount);
      const samples = [];
      for (const index of [Math.floor(count / 2), 0, count - 1, Math.floor(count * 0.37)]) {
        const start = performance.now();
        const sample = await history.evaluate(async (pane, index) => {
          const viewer = pane.closest("netlog-diagnostics");
          await viewer.seek(index);
          const deadline = performance.now() + 30000;
          while (
            !pane.querySelector('[data-position="' + index + '"]') &&
            performance.now() < deadline
          ) {
            await new Promise((resolve) => setTimeout(resolve, 20));
          }
          const positions = [...pane.querySelectorAll("li [data-position]")].map((row) =>
            Number(row.dataset.position),
          );
          return {
            index,
            first: positions[0],
            last: positions.at(-1),
            mounted: positions.length,
            found: positions.includes(index),
            continuous: positions.every((n, i) => i === 0 || n === positions[i - 1] + 1),
          };
        }, index);
        samples.push({ ...sample, ms: performance.now() - start });
        assert.ok(
          sample.found && sample.continuous && sample.mounted < 150,
          JSON.stringify(sample),
        );
      }
      const rangeMs = await workspace.evaluate(async (traffic, n) => {
        const view = traffic.metadataEventBrowser;
        const timings = [];
        for (const startMs of [0, Math.floor(n / 2), n - 30]) {
          const start = performance.now();
          const result = await window.__TAURI_INTERNALS__.invoke("netlog_events", {
            traceId: view.traceId,
            query: { window: { fold: true }, startMs, endMs: startMs + 30, chronological: true },
          });
          if (result.matched !== 30) throw new Error("Range count mismatch");
          timings.push(performance.now() - start);
        }
        return timings;
      }, trace.context.netlog.indexedEventCount);
      let expandMs = null;
      if (count < trace.context.netlog.indexedEventCount) {
        // The large-body fixture ends with consecutive measured reads.
        await history.evaluate((h) => {
          const view = h.closest("netlog-diagnostics");
          return view.seek(view.eventCount - 1).then(() => undefined);
        });
        const group = history.locator(".event-group").last();
        await group.waitFor();
        const start = performance.now();
        await group.click();
        await history.locator('.event-group[aria-expanded="true"]').waitFor({ timeout: 60000 });
        expandMs = performance.now() - start;
      }
      evidence.windows = { count, samples, rangeMs, expandMs, heapBytes: await heap() };
      await dialog.getByRole("button", { name: "Close", exact: true }).click();
    }
    await setPhase(`clearing-${cycle}`);
    await workspace.getByRole("button", { name: "Clear all", exact: true }).click();
    await page.waitForFunction(() => {
      const traffic = document.querySelector("app-shell")?.traffic;
      return traffic?.totalMatched === 0 && !traffic.removingTraffic;
    });
    await workspace.locator("tr[data-session-id]").first().waitFor({ state: "detached" });
    await setPhase(`cleared-${cycle}`);
    const clearedHeapBytes = await heap();
    await setPhase("");
    output.push({
      requests: trace.sessions,
      importMs,
      baselineHeapBytes,
      loadedHeapBytes,
      clearedHeapBytes,
      ...evidence,
    });
  }
  if (lifecycle === "true") {
    await setPhase("lifecycle");
    const result = await workspace.evaluate(
      async (traffic, { path, storage }) => {
        const disk = storage === "temporary" ? true : undefined;
        const first = await traffic.importTrace(path, disk);
        const interrupted = traffic.importTrace(path, disk);
        await new Promise((resolve) => setTimeout(resolve, 30));
        await traffic.cancelImport();
        const canceled = !(await interrupted);
        const second = await traffic.importTrace(path, disk);
        const search = (trace, term, searchId = crypto.randomUUID()) =>
          window.__TAURI_INTERNALS__.invoke("netlog_events", {
            traceId: trace.id,
            query: { search: term, searchId },
          });
        const preCanceledId = crypto.randomUUID();
        await window.__TAURI_INTERNALS__.invoke("netlog_cancel_search", {
          traceId: first.id,
          searchId: preCanceledId,
        });
        const supersededId = crypto.randomUUID();
        const slow = search(first, "~", supersededId);
        const stopSearch = window.__TAURI_INTERNALS__.invoke("netlog_cancel_search", {
          traceId: first.id,
          searchId: supersededId,
        });
        const preCanceled = search(first, "term-absent-from-fixture", preCanceledId);
        const current = search(first, "192.0.2.193:443");
        const independent = search(second, "192.0.2.193:443");
        const [superseded, found, separate, , canceledBeforeStart] = await Promise.allSettled([
          slow,
          current,
          independent,
          stopSearch,
          preCanceled,
        ]);
        return {
          canceled,
          supersededSearchCanceled: superseded.status === "rejected",
          preCanceledSearchRejected: canceledBeforeStart.status === "rejected",
          visible: traffic.totalMatched,
          requests: first.sessions + second.sessions,
          firstRecord: found.value?.events[0]?.index ?? null,
          secondRecord: separate.value?.events[0]?.index ?? null,
          scoped:
            found.value?.events[0]?.requests[0]?.id !== separate.value?.events[0]?.requests[0]?.id,
        };
      },
      { path: fixture, storage },
    );
    assert.ok(
      result.canceled &&
        result.supersededSearchCanceled &&
        result.preCanceledSearchRejected &&
        result.visible === result.requests &&
        result.scoped,
    );
    assert.ok(result.firstRecord !== null && result.firstRecord === result.secondRecord);
    output[output.length - 1].lifecycle = result;
    await workspace.getByRole("button", { name: "Clear all", exact: true }).click();
    await page.waitForFunction(() => {
      const traffic = document.querySelector("app-shell").traffic;
      return traffic.totalMatched === 0 && !traffic.removingTraffic;
    });
    await setPhase("");
  }
  process.stdout.write(JSON.stringify(output));
} finally {
  await browser.close();
}
