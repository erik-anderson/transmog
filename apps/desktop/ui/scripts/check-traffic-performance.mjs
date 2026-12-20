import assert from "node:assert/strict";
import { writeFile } from "node:fs/promises";

async function checkTrafficSwitching(page) {
  await page.locator('[data-view="composer"]').click();
  await page.locator("composer-workspace").waitFor();
  await page.locator('[data-view="traffic"]').click();
  await page.evaluate(() => {
    const traffic = document.querySelector("app-shell").traffic;
    traffic.followLatest = false;
    traffic.sessionScroller.scrollTop = traffic.virtualList.offset(50000);
    traffic.sessionScrolled();
  });
  await page.waitForFunction(() => {
    const traffic = document.querySelector("app-shell").traffic;
    return (
      !traffic.rowRequests.size &&
      traffic.sessions.every((row) => !row.loading) &&
      traffic.sessions.some((row) => row.id === "performance-50001")
    );
  });
  return page.evaluate(async () => {
    const shell = document.querySelector("app-shell"),
      traffic = shell.traffic,
      fixture = globalThis.__workspaceFixture;
    const frames = async () => {
      for (let i = 0; i < 3; i++) await new Promise(requestAnimationFrame);
    };
    await frames();
    const top = traffic.sessionScroller.scrollTop;
    const queries = fixture.calls.query_traffic_view;
    const rowReads = fixture.calls.traffic_view_rows;
    const original = traffic.rebuildRows;
    let rebuilds = 0,
      rowBuildMs = 0;
    traffic.rebuildRows = function (rows) {
      const start = performance.now();
      rebuilds++;
      original.call(this, rows);
      rowBuildMs += performance.now() - start;
    };
    const samples = { away: [], back: [] };
    try {
      for (let sample = 0; sample < 25; sample++) {
        for (const [phase, destination] of [
          ["away", "composer"],
          ["back", "traffic"],
        ]) {
          rebuilds = 0;
          rowBuildMs = 0;
          const start = performance.now();
          if (!(await shell.activateView(destination))) throw new Error("View did not activate");
          const section = shell.shadowRoot.getElementById(destination);
          if (!section?.getBoundingClientRect().height) throw new Error("View is hidden");
          const activationMs = performance.now() - start;
          await frames();
          if (sample >= 5) samples[phase].push({ activationMs, rebuilds, rowBuildMs });
        }
      }
    } finally {
      traffic.rebuildRows = original;
    }
    const stats = (values) => {
      values.sort((a, b) => a - b);
      return { p50: values[values.length / 2], p95: values[Math.ceil(values.length * 0.95) - 1] };
    };
    return {
      ...Object.fromEntries(
        Object.entries(samples).map(([phase, results]) => [
          phase,
          {
            activationMs: stats(results.map((sample) => sample.activationMs)),
            rowBuildMs: stats(results.map((sample) => sample.rowBuildMs)),
            rebuilds: results.reduce((sum, sample) => sum + sample.rebuilds, 0),
          },
        ]),
      ),
      queries: fixture.calls.query_traffic_view - queries,
      rowReads: fixture.calls.traffic_view_rows - rowReads,
      top,
      restoredTop: traffic.sessionScroller.scrollTop,
    };
  });
}

async function checkTrafficReturn(page, output) {
  const row = page.locator("#session-performance-50001");
  const checkVisibleRow = async () => {
    await row.waitFor();
    assert.ok(
      await row.evaluate((element) => {
        const bounds = element.getBoundingClientRect();
        const table = element.closest("table");
        const header = table.tHead.getBoundingClientRect();
        const viewport = table.parentElement.getBoundingClientRect();
        return bounds.bottom > header.bottom && bounds.top < viewport.bottom;
      }),
      "The selected request is outside the visible list",
    );
  };
  await row.click();
  await page.waitForFunction(
    () => document.querySelector("app-shell").traffic.selectedDetail?.id === "performance-50001",
  );
  await page.locator('[data-view="composer"]').click();
  await page.locator("#composer").waitFor();
  await page.evaluate(async () => {
    const fixture = globalThis.__workspaceFixture;
    fixture.sessions[50001].path = "/updated-while-away/50001";
    await document.querySelector("app-shell").traffic.refreshSessions(undefined, true);
  });
  await page.locator('[data-view="traffic"]').press("Enter");
  await row.getByText("/updated-while-away/50001", { exact: true }).waitFor();
  await checkVisibleRow();
  assert.equal(await row.getAttribute("aria-selected"), "true");
  assert.equal(
    await page.evaluate(() => document.querySelector("app-shell").traffic.selectedDetail?.id),
    "performance-50001",
  );
  if (output) await page.screenshot({ path: output.replace(/\.json$/i, "") + "-wide.png" });
  const viewport = page.viewportSize();
  try {
    await page.setViewportSize({ width: 800, height: 600 });
    await checkVisibleRow();
    assert.equal(await row.getAttribute("aria-selected"), "true");
    if (output) await page.screenshot({ path: output.replace(/\.json$/i, "") + "-compact.png" });
  } finally {
    await page.setViewportSize(viewport);
  }
}

async function measureWarmScrolling(page) {
  return page.evaluate(async () => {
    const traffic = document.querySelector("app-shell").traffic;
    const scroller = traffic.sessionScroller;
    const table = traffic.trafficTable;
    const root = table.getRootNode();
    const top = scroller.scrollTop;
    const stats = [];
    let publishes = 0,
      reusedRows = 0;
    for (let pass = 0; pass < 4; pass++) {
      for (let step = 1; step <= 40; step++) {
        const previous = traffic.sessions;
        const index = 50000 + (pass % 2 ? 40 - step : step);
        const start = performance.now();
        scroller.scrollTop = traffic.virtualList.offset(index);
        await traffic.renderViewport();
        // Include layout for the displayed rows in each sample.
        scroller.getBoundingClientRect();
        if (pass > 0) {
          stats.push(performance.now() - start);
          if (traffic.sessions !== previous) {
            publishes++;
            reusedRows += traffic.sessions.filter((row) => previous.includes(row)).length;
          }
        }
        const height = scroller.clientHeight - table.tHead.getBoundingClientRect().height;
        const visible = traffic.virtualList.range(scroller.scrollTop, height, 0);
        for (const boundary of [visible.start, visible.end - 1]) {
          const row = root.getElementById("session-" + traffic.virtualList.ids[boundary]);
          if (!row || row.dataset.loading === "true") {
            throw new Error("Warm scrolling left a visible request unloaded at index " + boundary);
          }
        }
      }
      await new Promise(requestAnimationFrame);
    }
    scroller.scrollTop = top;
    await traffic.renderViewport();
    stats.sort((a, b) => a - b);
    return {
      steps: stats.length,
      publishes,
      reusedRows,
      ms: {
        mean: stats.reduce((sum, ms) => sum + ms, 0) / stats.length,
        p50: stats[stats.length / 2],
        p95: stats[Math.ceil(stats.length * 0.95) - 1],
      },
    };
  });
}

async function checkWarmScrollInput(page) {
  await page.locator("traffic-workspace .table-wrap").hover();
  const { top, distance } = await page.evaluate(() => {
    const traffic = document.querySelector("app-shell").traffic;
    return {
      top: traffic.sessionScroller.scrollTop,
      distance: Math.round(traffic.virtualList.size * 30),
    };
  });
  const waitForVisibleRows = (offset) =>
    page.waitForFunction((offset) => {
      const traffic = document.querySelector("app-shell").traffic;
      const scroller = traffic.sessionScroller;
      if (Math.abs(scroller.scrollTop - offset) > 1) return false;
      const table = traffic.trafficTable;
      const header = table.tHead.getBoundingClientRect();
      const viewport = scroller.getBoundingClientRect();
      const range = traffic.virtualList.range(
        scroller.scrollTop,
        scroller.clientHeight - header.height,
        0,
      );
      return [range.start, range.end - 1].every((index) => {
        const row = table.getRootNode().getElementById("session-" + traffic.virtualList.ids[index]);
        const bounds = row?.getBoundingClientRect();
        return (
          bounds &&
          row.dataset.loading !== "true" &&
          bounds.bottom >= header.bottom - 1 &&
          bounds.top <= viewport.bottom + 1
        );
      });
    }, offset);
  await page.mouse.wheel(0, distance);
  await waitForVisibleRows(top + distance);
  await page.mouse.wheel(0, -distance);
  await waitForVisibleRows(top);
}

export async function checkTrafficPerformance(page, output) {
  await page.goto("https://workspace.test/");
  await page.locator("traffic-workspace").waitFor();
  await page.evaluate(async () => {
    const t = document.querySelector("app-shell").traffic,
      s = globalThis.__workspaceFixture,
      seed = s.sessions[0];
    s.sessions = Array.from({ length: 100000 }, (_, index) => ({
      ...seed,
      id: "performance-" + index,
      requestNumber: String(index + 1),
      startedAt: index + 1,
      path: "/traffic/" + index,
      url: "https://example.test/traffic/" + index,
    }));
    s.dismissedIds = [];
    t.sort = { column: "started-at", direction: "ascending" };
    t.followLatest = true;
    t.clearTrafficSelection();
    t.queryRevision++;
    await t.refreshSessions(undefined, true);
  });
  const settle = () =>
    page.waitForFunction(() => {
      const t = document.querySelector("app-shell").traffic;
      return (
        !t.queryPending &&
        t.sessions.length &&
        t.sessions.every((row) => !row.loading) &&
        !t.rowRequests.size
      );
    });
  await settle();
  const supported = await page.evaluate(
    () => !!document.querySelector("app-shell").traffic.classifications,
  );
  const report = { entries: 100000, supported, cases: [] };
  const cases = supported ? ["off", "installed-off", "one", "eight"] : ["off"];
  for (const mode of cases) {
    await page.evaluate(async (mode) => {
      const t = document.querySelector("app-shell").traffic,
        s = globalThis.__workspaceFixture;
      s.extensionColumnChoices =
        mode === "off"
          ? []
          : Array.from({ length: 2048 }, (_, index) => ({
              key: "perf." + Math.floor(index / 16) + ":column-" + index,
              name: "Protocol " + index,
              extensionName: "Extension " + Math.floor(index / 16),
            }));
      t.preferences = {
        ...t.preferences,
        extensionColumns: s.extensionColumnChoices
          .slice(-(mode === "eight" ? 8 : mode === "one" ? 1 : 0))
          .filter(() => mode === "one" || mode === "eight")
          .map((column) => column.key),
      };
      if (t.classifications) await t.classifications.refresh();
      t.renderViewport();
    }, mode);
    await settle();
    if (mode === "one" || mode === "eight")
      await page.waitForFunction(() => {
        const t = document.querySelector("app-shell").traffic;
        return (
          !t.classifications.loading &&
          t.sessions.every((row) => row.extensionCells.every((cell) => cell.text !== "…"))
        );
      });
    const result = await page.evaluate(async (mode) => {
      const t = document.querySelector("app-shell").traffic,
        s = globalThis.__workspaceFixture;
      const stats = (values) => {
        values.sort((a, b) => a - b);
        return {
          p50: values[Math.floor(values.length * 0.5)],
          p95: values[Math.floor(values.length * 0.95)],
          max: values.at(-1),
        };
      };
      const callsBefore = s.calls.classify_traffic_rows ?? 0,
        render = [];
      for (let sample = 0; sample < 35; sample++) {
        const start = performance.now();
        for (let i = 0; i < 30; i++) await t.renderViewport();
        if (sample >= 5) render.push((performance.now() - start) / 30);
        await new Promise((resolve) => setTimeout(resolve, 0));
      }
      const refresh = [];
      for (let sample = 0; sample < 10; sample++) {
        const start = performance.now();
        await t.refreshSessions(undefined, true);
        if (sample >= 2) refresh.push(performance.now() - start);
      }
      return {
        mode,
        renderMs: stats(render),
        refreshMs: stats(refresh),
        domRows: t.trafficTable.querySelectorAll("tr[data-session-id]").length,
        settingsInputs: (t.shadowRoot ?? t).querySelectorAll(".extension-column-options input")
          .length,
        classificationCalls: (s.calls.classify_traffic_rows ?? 0) - callsBefore,
        cache: t.classifications?.cache.size ?? 0,
      };
    }, mode);
    assert.ok(result.domRows < 150);
    assert.equal(
      result.settingsInputs,
      0,
      "Installed declarations mounted hidden controls in the main list",
    );
    if (mode === "off" || mode === "installed-off")
      assert.equal(result.classificationCalls, 0, "Unselected columns performed traffic work");
    const calls = () => page.evaluate(() => globalThis.__workspaceFixture.calls);
    const beforeScroll = await calls();
    const scroll = [];
    // Visit distinct pages well outside one another's overscan and the row cache.
    const jumps = Array.from({ length: 29 }, (_, index) => (((index * 11) % 29) + 0.5) / 29);
    for (const fraction of [0, 1, ...jumps]) {
      const start = await page.evaluate((fraction) => {
        const t = document.querySelector("app-shell").traffic;
        const reads = globalThis.__workspaceFixture.calls.traffic_view_rows ?? 0;
        t.sessionScroller.scrollTop =
          fraction * (t.sessionScroller.scrollHeight - t.sessionScroller.clientHeight);
        t.sessionScrolled();
        return { began: performance.now(), reads };
      }, fraction);
      await page.waitForFunction((fraction) => {
        const t = document.querySelector("app-shell").traffic;
        return (
          !t.rowRequests.size &&
          t.sessions.length &&
          t.sessions.every((row) => !row.loading) &&
          (fraction === 0
            ? t.sessions[0]?.index === 0
            : fraction === 1
              ? t.sessions.at(-1)?.index === 99999
              : t.sessions.some((row) => Math.abs(row.index - 100000 * fraction) < 100))
        );
      }, fraction);
      if (fraction > 0 && fraction < 1) {
        const duration = await page.evaluate(({ began, reads }) => {
          return globalThis.__workspaceFixture.calls.traffic_view_rows > reads
            ? performance.now() - began
            : null;
        }, start);
        if (duration !== null) scroll.push(duration);
      }
    }
    const afterScroll = await calls();
    assert.equal(
      afterScroll.query_traffic_view,
      beforeScroll.query_traffic_view,
      "Scrolling rebuilt the full traffic query",
    );
    result.scrollRowReads =
      (afterScroll.traffic_view_rows ?? 0) - (beforeScroll.traffic_view_rows ?? 0);
    result.scrollSamples = scroll.length;
    assert.ok(scroll.length >= 20, "Jump benchmark did not visit enough cold pages");
    if (mode === "one" || mode === "eight")
      await page.waitForFunction(() => {
        const t = document.querySelector("app-shell").traffic;
        return (
          !t.classifications.loading &&
          t.sessions.every((row) => row.extensionCells.every((cell) => cell.text !== "…"))
        );
      });
    result.classifiedRows = await page.evaluate(
      () =>
        globalThis.__workspaceFixture.classificationRequests?.reduce(
          (sum, request) => sum + request.ids.length,
          0,
        ) ?? 0,
    );
    result.cachedLabels = await page.evaluate(
      () => document.querySelector("app-shell").traffic.classifications?.cache.size ?? 0,
    );
    assert.ok(result.cachedLabels <= 1024, "Label results retained an unbounded traffic history");
    if (mode === "off" || mode === "installed-off")
      assert.equal(
        result.classifiedRows,
        0,
        "Unselected declarations classified rows while scrolling",
      );
    scroll.sort((a, b) => a - b);
    result.scrollMs = {
      p50: scroll[Math.floor(scroll.length / 2)],
      p95: scroll[Math.ceil(scroll.length * 0.95) - 1],
    };
    report.cases.push(result);
  }
  if (supported) {
    await page.evaluate(() => {
      const t = document.querySelector("app-shell").traffic,
        s = globalThis.__workspaceFixture;
      s.deferClassifications = true;
      t.classifications.invalidate();
      t.renderViewport();
    });
    await page.waitForFunction(() => !!globalThis.__workspaceFixture.finishClassifications);
    await page.evaluate(async () => {
      const t = document.querySelector("app-shell").traffic;
      await t.refreshSessions(undefined, true);
    });
    await settle();
    assert.equal(
      await page.evaluate(() => document.querySelector("app-shell").traffic.virtualList.ids.length),
      100000,
      "Pending labels blocked the main list",
    );
    await page.evaluate(() => globalThis.__workspaceFixture.finishClassifications());
  }
  // Reset optional columns before measuring ordinary warm navigation.
  await page.evaluate(async () => {
    const traffic = document.querySelector("app-shell").traffic;
    const fixture = globalThis.__workspaceFixture;
    fixture.deferClassifications = false;
    fixture.extensionColumnChoices = [];
    traffic.preferences = { ...traffic.preferences, extensionColumns: [] };
    await traffic.$whenRendered();
  });
  report.switching = await checkTrafficSwitching(page);
  assert.equal(
    report.switching.restoredTop,
    report.switching.top,
    "Switching lost scroll position",
  );
  assert.equal(report.switching.queries, 0, "Warm navigation requeried the full capture");
  assert.equal(report.switching.rowReads, 0, "Warm navigation reread cached traffic rows");
  assert.equal(
    report.switching.away.rebuilds + report.switching.back.rebuilds,
    0,
    "Warm navigation rebuilt cached traffic rows",
  );
  report.warmScrolling = await measureWarmScrolling(page);
  assert.ok(
    report.warmScrolling.publishes <= report.warmScrolling.steps / 3,
    "Warm scrolling rebuilt traffic rows too often",
  );
  assert.ok(report.warmScrolling.reusedRows > 0, "Warm scrolling rebuilt every overlapping row");
  await checkWarmScrollInput(page);
  await checkTrafficReturn(page, output);
  if (output) await writeFile(output, JSON.stringify(report, null, 2) + "\n");
  process.stdout.write(JSON.stringify(report) + "\n");
}
