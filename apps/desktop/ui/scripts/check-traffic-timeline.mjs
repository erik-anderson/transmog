import { openActionGroup } from "./check-action-menus.mjs";
import assert from "node:assert/strict";
import { resolve } from "node:path";

export async function checkTrafficTimeline(page, root) {
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.waitForFunction(() => document.querySelector("app-shell").traffic.queryLoaded);
  const saved = await page.evaluate(() => ({
    rows: globalThis.__workspaceFixture.sessions,
    traces: globalThis.__workspaceFixture.traces,
    preferences: document.querySelector("app-shell").traffic.preferences,
    baseline: document.querySelector("app-shell").traffic.comparisonBaseline,
    baselineLabel: document.querySelector("app-shell").traffic.comparisonBaselineLabel,
  }));
  const traffic = page.locator("traffic-workspace"),
    timeline = traffic.locator("traffic-timeline");
  const toggle = traffic.getByRole("button", { name: "Timeline", exact: true });
  const settle = () =>
    page.waitForFunction(() => {
      const t = document.querySelector("app-shell").traffic;
      return (
        t.timelineMode && !t.timelineBusy && !t.timelinePending && t.timelineEntries.length > 0
      );
    });
  const show = async (enabled) => {
    if ((await toggle.getAttribute("aria-pressed")) !== String(enabled)) await toggle.click();
    if (enabled) await settle();
  };
  try {
    const search = traffic.getByLabel("Filter or search traffic", { exact: true });
    const waitForMatchCount = (count) =>
      page.waitForFunction((count) => {
        const t = document.querySelector("app-shell").traffic;
        return !t.queryPending && t.totalMatched === count;
      }, count);
    const cachedRows = () => timeline.evaluate((el) => [el.entries.length, el.matching.length]);
    const holdTimelineRefresh = async (holdMetadata = false) => {
      await page.evaluate((holdMetadata) => {
        const fixture = globalThis.__workspaceFixture;
        if (holdMetadata) {
          fixture.releaseTraceMetadata = null;
          fixture.deferTraceMetadata = true;
        } else {
          fixture.deferTimeline = true;
        }
        void document.querySelector("app-shell").traffic.refreshTimeline();
      }, holdMetadata);
      await page.waitForFunction((holdMetadata) => {
        const fixture = globalThis.__workspaceFixture;
        return holdMetadata ? fixture.releaseTraceMetadata : fixture.timelinePending;
      }, holdMetadata);
    };
    const releaseTimeline = async (heldMetadata = false) => {
      await page.evaluate((heldMetadata) => {
        const fixture = globalThis.__workspaceFixture;
        if (heldMetadata) fixture.releaseTraceMetadata();
        else fixture.releaseTimeline();
      }, heldMetadata);
      await page.waitForFunction(
        () => !document.querySelector("app-shell").traffic.timelinePending,
      );
    };
    const currentCapture = () =>
      page.evaluate(() => document.querySelector("app-shell").traffic.traceMetadataRows[0]?.id);
    const leaveTraffic = async () => {
      await page.locator('[data-view="composer"]').click();
      await page.locator("#composer").waitFor();
    };
    await search.fill("example");
    await search.press("Control+a");
    await search.press("Backspace");
    await page.evaluate(async () => {
      const s = globalThis.__workspaceFixture,
        t = document.querySelector("app-shell").traffic,
        seed = s.sessions[0],
        base = 1800000000000;
      s.sessions = [
        ["slow", 0, 1200],
        ["fast", 100, 50],
        ["long", 300, 700],
        ["zero", 600, 0],
        ["failed", 700, 200],
        ["unknown", null, null],
      ].map(([id, start, duration], index) => ({
        ...seed,
        id: "tl-" + id,
        requestNumber: String(index + 1),
        method: "GET",
        path: "/scenario/" + id,
        url: "https://example.test/scenario/" + id,
        startedAt: start == null ? 0 : base + start,
        durationMs: duration,
        responseOffset: id === "slow" ? 400000 : null,
        terminal: id === "failed" ? "failed" : id === "unknown" ? "incomplete" : "completed",
        contentType: "text/plain",
        traceId: id === "unknown" ? "imported-fixture" : null,
      }));
      window.clearTimeout(t.searchTimer);
      t.searchText = "";
      t.liveFilter = "";
      t.preferences = { ...t.preferences, layout: "stacked", listSplit: 55 };
      t.clearTrafficSelection();
      t.queryRevision++;
      await t.refreshSessions(undefined, true);
    });
    const bodies = await page.evaluate(() => globalThis.__workspaceFixture.calls.inspect_body ?? 0);
    assert.equal(await toggle.getAttribute("aria-pressed"), "false");
    const toggleSize = await toggle.boundingBox();
    assert.ok(
      toggleSize.width <= 40 && toggleSize.height <= 40,
      "Timeline toggle takes more than a compact icon button",
    );
    await toggle.focus();
    await page.keyboard.press("Space");
    await settle();
    assert.equal(await toggle.getAttribute("aria-pressed"), "true");
    assert.equal(
      await toggle.evaluate((el) => el === el.getRootNode().activeElement),
      true,
      "Turning Timeline on moved focus off its toggle",
    );
    await page.keyboard.press("Enter");
    assert.equal(await toggle.getAttribute("aria-pressed"), "false");
    assert.equal(
      await toggle.evaluate((el) => el === el.getRootNode().activeElement),
      true,
      "Turning Timeline off lost toggle focus",
    );

    await page.evaluate(() => (globalThis.__workspaceFixture.deferTimeline = true));
    await toggle.click();
    await page.waitForFunction(() => globalThis.__workspaceFixture.timelinePending);
    assert.equal(
      await timeline.locator("#timeline-tl-slow").isVisible(),
      true,
      "Reopening the same Timeline must show cached rows while the refresh is pending",
    );
    await toggle.click();
    await page.evaluate(() => {
      const fixture = globalThis.__workspaceFixture;
      fixture.deferRefresh = true;
      fixture.deferRefreshSkip = 0;
      fixture.refreshPending = false;
    });
    await search.fill("fast");
    await page.waitForFunction(() => globalThis.__workspaceFixture.refreshPending);
    assert.deepEqual(await cachedRows(), [0, 0], "A pending query kept hidden Timeline rows");
    await page.evaluate(() => {
      const fixture = globalThis.__workspaceFixture;
      fixture.refreshPending = false;
      fixture.releaseRefresh();
    });
    await waitForMatchCount(1);
    assert.deepEqual(await cachedRows(), [0, 0], "A changed query kept hidden Timeline rows");
    await releaseTimeline();
    assert.deepEqual(await cachedRows(), [0, 0], "An older refresh restored stale Timeline rows");
    await show(true);
    await timeline.locator("#timeline-tl-fast").waitFor({ state: "visible" });
    assert.equal(await timeline.locator("#timeline-tl-slow").count(), 0);

    await holdTimelineRefresh();
    await search.fill("");
    await waitForMatchCount(6);
    await show(false);
    assert.deepEqual(await cachedRows(), [0, 0], "Hiding Timeline kept stale rows");
    await releaseTimeline();
    assert.deepEqual(await cachedRows(), [0, 0], "A refresh repopulated the hidden Timeline");
    await show(true);

    await holdTimelineRefresh(true);
    await page.evaluate(async () => {
      const t = document.querySelector("app-shell").traffic;
      globalThis.__workspaceFixture.traces = [
        {
          id: "tl-new-trace",
          name: "New Timeline capture",
          format: "HAR",
          path: "timeline.har",
          sessions: 1,
          importedAt: 1,
          context: {},
          notes: [],
        },
      ];
      await t.showTraceMetadata();
      t.closeMetadata();
    });
    await releaseTimeline(true);
    assert.equal(await currentCapture(), "tl-new-trace", "Timeline replaced newer capture details");

    await page.evaluate((traces) => (globalThis.__workspaceFixture.traces = traces), saved.traces);
    await holdTimelineRefresh(true);
    await leaveTraffic();
    await releaseTimeline(true);
    assert.equal(
      await currentCapture(),
      "tl-new-trace",
      "Timeline published after leaving Traffic",
    );
    assert.deepEqual(
      await cachedRows(),
      [6, 6],
      "Leaving Traffic discarded a valid Timeline cache",
    );
    await page.locator('[data-view="traffic"]').click();
    await show(true);

    for (const hideBeforeEviction of [false, true]) {
      await holdTimelineRefresh(true);
      if (hideBeforeEviction) await leaveTraffic();
      const priorRows = await page.evaluate(async () => {
        const fixture = globalThis.__workspaceFixture;
        const t = document.querySelector("app-shell").traffic;
        const rows = fixture.sessions;
        fixture.sessions = [{ ...rows[0], id: "tl-new-arrival" }];
        await t.refreshSessions(undefined, true);
        return rows;
      });
      await waitForMatchCount(1);
      if (!hideBeforeEviction) await leaveTraffic();
      assert.deepEqual(await cachedRows(), [0, 0], "Timeline retained an entirely evicted capture");
      await page.locator('[data-view="traffic"]').click();
      await page.waitForFunction(
        () => document.querySelector("app-shell").traffic.view === "traffic",
      );
      await page.evaluate(() => document.querySelector("app-shell").traffic.$whenRendered());
      assert.equal(
        await traffic.locator(".timeline-surface").getAttribute("aria-busy"),
        "true",
        "Returning to Traffic showed Timeline as idle during a queued refresh",
      );
      await page.evaluate(() => {
        const fixture = globalThis.__workspaceFixture;
        fixture.deferTimeline = true;
        fixture.releaseTraceMetadata();
      });
      await page.waitForFunction(() => {
        const fixture = globalThis.__workspaceFixture;
        return fixture.timelinePending && !fixture.deferTimeline;
      });
      assert.deepEqual(await cachedRows(), [0, 0], "Returning to Traffic republished evicted rows");
      await releaseTimeline();
      await timeline.locator("#timeline-tl-new-arrival").waitFor({ state: "visible" });
      await page.evaluate(async (rows) => {
        const t = document.querySelector("app-shell").traffic;
        globalThis.__workspaceFixture.sessions = rows;
        await t.refreshSessions(undefined, true);
        await t.refreshTimeline();
      }, priorRows);
    }

    await page.evaluate(() => {
      globalThis.__workspaceFixture.deferTrafficViewReply = true;
      void document.querySelector("app-shell").traffic.refreshSessions(undefined, true);
    });
    await page.waitForFunction(() => globalThis.__workspaceFixture.releaseTrafficViewReply);
    const newerTimeline = await page.evaluate(async () => {
      const t = document.querySelector("app-shell").traffic;
      const fixture = globalThis.__workspaceFixture;
      const rows = fixture.sessions;
      fixture.sessions = [{ ...rows[0], id: "tl-new-arrival" }];
      try {
        await t.refreshTimeline();
        fixture.releaseTrafficViewReply();
        await t.queryPending;
        await t.setTimeline(false, false);
        return {
          listContainsNewRow: t.virtualList.indexes.has("tl-new-arrival"),
          timelineIds: t.timelineEntries.map(({ id }) => id),
        };
      } finally {
        fixture.releaseTrafficViewReply();
        fixture.sessions = rows;
        await t.refreshSessions(undefined, true);
      }
    });
    assert.deepEqual(
      newerTimeline,
      { listContainsNewRow: false, timelineIds: ["tl-new-arrival"] },
      "An earlier List snapshot discarded newer Timeline rows",
    );

    const emptyListRefresh = await page.evaluate(async () => {
      const t = document.querySelector("app-shell").traffic;
      const fixture = globalThis.__workspaceFixture;
      const rows = fixture.sessions;
      try {
        fixture.sessions = [];
        await t.refreshSessions(undefined, true);
        const indexes = t.virtualList.indexes;
        fixture.sessions = [{ ...rows[0], id: "tl-short-lived" }];
        await t.setTimeline(true, false);
        await t.timelinePending;
        await t.setTimeline(false, false);
        const wasCached = t.timelineEntries.length;
        fixture.sessions = [];
        await t.refreshSessions(undefined, true);
        return {
          wasCached,
          reusedIndexes: t.virtualList.indexes === indexes,
          remaining: t.timelineEntries.length,
        };
      } finally {
        fixture.sessions = rows;
        await t.refreshSessions(undefined, true);
      }
    });
    assert.deepEqual(
      emptyListRefresh,
      { wasCached: 1, reusedIndexes: true, remaining: 0 },
      "A newer empty List kept an obsolete Timeline row",
    );

    await show(true);
    await timeline.locator(".timeline-overview > svg").focus();
    const helpButton = timeline.getByRole("button", { name: "Timeline help", exact: true });
    const help = timeline.getByRole("dialog", { name: "Timeline help", exact: true });
    const checkHelpShortcuts = async () => {
      const state = () =>
        page.evaluate(() => {
          const t = document.querySelector("app-shell").traffic;
          return {
            selected: [...t.trafficSelection.ids].sort(),
            matched: t.totalMatched,
            filter: t.searchInput.value,
            undo: t.trafficUndo.length,
            removals: globalThis.__workspaceFixture.calls.remove_traffic_entries ?? 0,
          };
        });
      const before = await state();
      for (const name of ["Close Timeline help", "Refresh timeline"]) {
        const control = help.getByRole("button", { name, exact: true });
        await control.focus();
        for (const key of ["Control+a", "Delete", "Control+z", "Control+y", "Control+Shift+z"]) {
          await page.keyboard.press(key);
          assert.deepEqual(await state(), before, `${key} in ${name} changed Traffic`);
          assert.equal(
            await control.evaluate((el) => el === el.getRootNode().activeElement),
            true,
            `${key} moved focus out of ${name}`,
          );
        }
      }
      assert.equal(await help.isVisible(), true, "Traffic shortcuts closed help");
    };
    const chartTop = await timeline
      .locator(".timeline-viewport")
      .evaluate((el) => el.getBoundingClientRect().top);
    await helpButton.hover();
    await help.waitFor({ state: "visible" });
    await page.keyboard.press("Escape");
    await help.waitFor({ state: "hidden" });
    assert.equal(
      await timeline
        .locator(".timeline-overview > svg")
        .evaluate((el) => el === el.getRootNode().activeElement),
      true,
      "Hover help dismissal moved keyboard focus",
    );
    await traffic.getByLabel("Filter or search traffic", { exact: true }).hover();
    await helpButton.hover();
    await help.waitFor({ state: "visible" });
    await help.hover();
    assert.equal(await help.isVisible(), true, "Help disappeared while moving into it");
    assert.equal(
      await timeline.locator(".timeline-viewport").evaluate((el) => el.getBoundingClientRect().top),
      chartTop,
      "Help moved the chart",
    );
    await traffic.getByLabel("Filter or search traffic", { exact: true }).hover();
    await help.waitFor({ state: "hidden" });
    await helpButton.focus();
    await help.waitFor({ state: "visible" });
    await page.keyboard.press("Tab");
    assert.equal(
      await help
        .getByRole("button", { name: "Close Timeline help", exact: true })
        .evaluate((el) => el === el.getRootNode().activeElement),
      true,
    );
    await checkHelpShortcuts();
    await page.keyboard.press("Escape");
    await help.waitFor({ state: "hidden" });
    assert.equal(
      await helpButton.evaluate((el) => el === el.getRootNode().activeElement),
      true,
      "Closing help lost keyboard focus",
    );
    await page.keyboard.press("Shift+Tab");
    await page.keyboard.press("Tab");
    await help.waitFor({ state: "visible" });
    await page.keyboard.press("Tab");
    await page.keyboard.press("Tab");
    await page.keyboard.press("Tab");
    await help.waitFor({ state: "hidden" });
    await helpButton.click();
    await traffic.getByLabel("Filter or search traffic", { exact: true }).hover();
    await page.waitForTimeout(250);
    assert.equal(await help.isVisible(), true, "Clicked help did not stay open");
    const queries = await page.evaluate(
      () => globalThis.__workspaceFixture.calls.traffic_timeline_rows ?? 0,
    );
    await help.getByRole("button", { name: "Refresh timeline", exact: true }).focus();
    await page.keyboard.press("Enter");
    await page.waitForFunction(
      (queries) => (globalThis.__workspaceFixture.calls.traffic_timeline_rows ?? 0) > queries,
      queries,
    );
    await help.getByRole("button", { name: "Close Timeline help", exact: true }).click();
    await help.waitFor({ state: "hidden" });
    await helpButton.click();
    await traffic.getByLabel("Filter or search traffic", { exact: true }).click();
    await help.waitFor({ state: "hidden" });
    await helpButton.click();
    await toggle.focus();
    await page.keyboard.press("Space");
    await help.waitFor({ state: "hidden" });
    assert.equal(await toggle.getAttribute("aria-pressed"), "false");
    await toggle.hover();
    await page.keyboard.press("Space");
    await settle();
    assert.equal(
      await page.evaluate(() => document.querySelector("app-shell").traffic.timelineEntries.length),
      6,
    );
    assert.equal(
      await timeline.locator("#timeline-tl-slow .timeline-span").evaluate((el) => el.namespaceURI),
      "http://www.w3.org/2000/svg",
    );
    assert.equal(
      Number(await timeline.locator("#timeline-tl-slow .timeline-span").getAttribute("width")),
      1000,
    );
    assert.equal(
      await timeline.locator(".timeline-density").evaluate((el) => el.namespaceURI),
      "http://www.w3.org/2000/svg",
    );
    assert.equal(
      await page.evaluate(() => globalThis.__workspaceFixture.calls.inspect_body ?? 0),
      bodies,
      "Opening the timeline read bodies",
    );
    await timeline.locator("#timeline-tl-slow").click();
    await page.waitForFunction(
      () => document.querySelector("app-shell").traffic.selectedDetail?.id === "tl-slow",
    );
    assert.equal(
      await page.evaluate(() => document.querySelector("app-shell").traffic.selectedTrafficCount),
      0,
      "Inspection changed timeline scope",
    );
    await timeline.locator("#timeline-tl-slow").focus();
    await page.keyboard.press("ArrowDown");
    await page.waitForFunction(
      () => document.querySelector("app-shell").traffic.selectedDetail?.id === "tl-fast",
    );
    assert.equal(
      await traffic.locator(".selected-url").textContent(),
      "https://example.test/scenario/fast",
    );
    assert.equal(
      await timeline.evaluate(async (t) => {
        const reveal = t.reveal;
        let release;
        const rendered = new Promise((resolve) => (release = resolve));
        t.reveal = () => rendered;
        const pending = t.rowKey("tl-slow", new KeyboardEvent("keydown", { key: "ArrowDown" }));
        try {
          t.inspect("tl-long");
          release();
          await pending;
          return document.querySelector("app-shell").traffic.selectedSessionId;
        } finally {
          release();
          await pending;
          t.reveal = reveal;
        }
      }),
      "tl-long",
      "An older keyboard reveal must not replace a newer timeline inspection",
    );
    assert.equal(
      await timeline.evaluate(async (t) => {
        const render = t.$whenRendered;
        let release, reached;
        const ready = new Promise((resolve) => (reached = resolve));
        const rendered = new Promise((resolve) => (release = resolve));
        t.$whenRendered = async () => {
          await render.call(t);
          reached();
          await rendered;
        };
        const pending = t.reveal("tl-slow");
        try {
          await ready;
          const traffic = document.querySelector("app-shell").traffic;
          traffic.searchInput.focus();
          t.inspect("tl-long");
          release();
          await pending;
          return traffic.searchInput.getRootNode().activeElement === traffic.searchInput;
        } finally {
          release();
          await pending;
          t.$whenRendered = render;
        }
      }),
      true,
      "A completed timeline reveal must preserve newer focus",
    );
    await timeline.locator("#timeline-tl-fast").click();
    await page.waitForFunction(
      () => document.querySelector("app-shell").traffic.selectedDetail?.id === "tl-fast",
    );
    // Inspector actions follow the inspected request without narrowing Timeline.
    await traffic
      .locator(".selection-actions")
      .getByRole("button", { name: "Actions", exact: true })
      .click();
    const actions = traffic.locator("#selected-request-actions");
    await openActionGroup(actions, "Compare");
    assert.equal(
      await actions
        .getByRole("button", { name: "Set as comparison baseline", exact: true })
        .isEnabled(),
      true,
    );
    await actions.getByRole("button", { name: "Set as comparison baseline", exact: true }).click();
    assert.equal(
      await page.evaluate(() => document.querySelector("app-shell").traffic.comparisonBaseline),
      "tl-fast",
    );
    await traffic
      .locator(".selection-actions")
      .getByRole("button", { name: "Actions", exact: true })
      .click();
    await openActionGroup(actions, "Copy");
    await actions.getByRole("button", { name: "Copy request summary", exact: true }).click();
    assert.match(await page.evaluate(() => navigator.clipboard.readText()), /scenario\/fast/);
    assert.equal(
      await page.evaluate(() => document.querySelector("app-shell").traffic.selectedTrafficCount),
      0,
    );
    await page.evaluate(() => {
      const t = document.querySelector("app-shell").traffic;
      t.clearComparisonBaseline();
      t.diagnostic = "";
    });
    assert.equal(
      await timeline.locator("#timeline-tl-fast .timeline-request > span").textContent(),
      "#2 GET /scenario/fast",
    );
    assert.match(await timeline.locator("#timeline-tl-fast small").textContent(), /example.test/);
    const checkAxis = async () => {
      const geometry = await timeline.evaluate((el) => {
        const axis = el.querySelector(".timeline-ticks").getBoundingClientRect();
        return [...el.querySelectorAll(".timeline-row > svg")].map((svg) => {
          const box = svg.getBoundingClientRect();
          return { left: box.left - axis.left, right: box.right - axis.right };
        });
      });
      for (const row of geometry)
        assert.ok(
          Math.abs(row.left) < 1 && Math.abs(row.right) < 1,
          "Request bars do not share the time axis",
        );
    };
    await checkAxis();
    await page.evaluate(() => {
      const t = document.querySelector("app-shell").traffic;
      t.preferences = { ...t.preferences, layout: "side-by-side", listSplit: 45 };
    });
    assert.ok(await timeline.locator(".timeline-viewport").evaluate((el) => el.clientHeight > 0));
    await page.screenshot({
      path: resolve(root, "../../../target/ui-check/traffic-timeline-aside.png"),
    });
    await page.evaluate(() => {
      const t = document.querySelector("app-shell").traffic;
      t.preferences = { ...t.preferences, layout: "stacked", listSplit: 55 };
    });
    for (const [width, height] of [
      [1440, 900],
      [960, 720],
      [800, 600],
    ]) {
      await page.setViewportSize({ width, height });
      assert.ok(
        await timeline.locator(".timeline-viewport").evaluate((el) => el.clientHeight >= 96),
        "Compact layout cannot show several requests",
      );
      await checkAxis();
      await page.screenshot({
        path: resolve(root, "../../../target/ui-check/traffic-timeline-" + width + ".png"),
      });
      await helpButton.click();
      await help.waitFor({ state: "visible" });
      const bounds = await help.boundingBox();
      assert.ok(
        bounds.x >= 0 &&
          bounds.y >= 0 &&
          bounds.x + bounds.width <= width + 1 &&
          bounds.y + bounds.height <= height + 1,
        "Timeline help extends outside the window",
      );
      assert.equal(
        await help.evaluate((el) => el.scrollWidth <= el.clientWidth),
        true,
        "Timeline help clips text horizontally",
      );
      await page.screenshot({
        path: resolve(root, "../../../target/ui-check/traffic-timeline-help-" + width + ".png"),
      });
      await help.getByRole("button", { name: "Close Timeline help", exact: true }).click();
    }
    const paint = () =>
      page.evaluate(
        () => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve))),
      );
    await page.emulateMedia({ forcedColors: "active" });
    await paint();
    await page.screenshot({
      animations: "disabled",
      path: resolve(root, "../../../target/ui-check/traffic-timeline-contrast.png"),
    });
    await helpButton.click();
    await page.screenshot({
      animations: "disabled",
      path: resolve(root, "../../../target/ui-check/traffic-timeline-help-contrast.png"),
    });
    await help.getByRole("button", { name: "Close Timeline help", exact: true }).click();
    await page.emulateMedia({ forcedColors: "none", colorScheme: "dark" });
    await paint();
    await page.screenshot({
      animations: "disabled",
      path: resolve(root, "../../../target/ui-check/traffic-timeline-dark.png"),
    });
    await helpButton.click();
    await page.screenshot({
      animations: "disabled",
      path: resolve(root, "../../../target/ui-check/traffic-timeline-help-dark.png"),
    });
    await help.getByRole("button", { name: "Close Timeline help", exact: true }).click();
    await page.emulateMedia({ colorScheme: "light" });
    await paint();
    await page.evaluate(() => (document.documentElement.style.zoom = "1.25"));
    try {
      assert.ok(await timeline.locator(".timeline-viewport").evaluate((el) => el.clientHeight > 0));
      await page.screenshot({
        path: resolve(root, "../../../target/ui-check/traffic-timeline-zoom.png"),
      });
      await helpButton.click();
      const bounds = await help.boundingBox();
      assert.ok(
        bounds.x >= 0 &&
          bounds.y >= 0 &&
          bounds.x + bounds.width <= 801 &&
          bounds.y + bounds.height <= 601,
        "Zoomed help extends outside the window",
      );
      const trigger = await helpButton.boundingBox();
      assert.ok(
        bounds.y >= trigger.y + trigger.height - 1 || bounds.y + bounds.height <= trigger.y + 1,
        "Zoomed help covers its trigger",
      );
      await page.screenshot({
        path: resolve(root, "../../../target/ui-check/traffic-timeline-help-zoom.png"),
      });
      await help.getByRole("button", { name: "Close Timeline help", exact: true }).click();
    } finally {
      await page.evaluate(() => (document.documentElement.style.zoom = ""));
    }
    await page.setViewportSize({ width: 1440, height: 900 });
    await traffic.getByRole("button", { name: "View", exact: true }).click();
    const settings = traffic.locator("#table-settings");
    assert.equal(await toggle.getAttribute("aria-pressed"), "true");
    assert.equal(
      await settings.getByText("List columns", { exact: true }).count(),
      0,
      "Timeline exposes inactive List settings",
    );
    await page.screenshot({
      path: resolve(root, "../../../target/ui-check/traffic-timeline-settings.png"),
    });
    await settings.getByLabel("Compact rows", { exact: true }).uncheck();
    await page.keyboard.press("Escape");
    assert.equal(
      await timeline
        .locator(".timeline-row")
        .first()
        .evaluate((el) => el.getBoundingClientRect().height),
      48,
    );
    await traffic.getByRole("button", { name: "View", exact: true }).click();
    await settings.getByLabel("Compact rows", { exact: true }).check();
    await page.keyboard.press("Escape");
    assert.equal(
      await timeline
        .locator(".timeline-row")
        .first()
        .evaluate((el) => el.getBoundingClientRect().height),
      32,
    );
    await checkAxis();
    await timeline.getByLabel("Timeline order", { exact: true }).selectOption("duration");
    assert.equal(
      await timeline.locator(".timeline-row").first().getAttribute("data-id"),
      "tl-slow",
    );
    const end = timeline.getByRole("slider", { name: "Timeline end", exact: true });
    await end.focus();
    await page.keyboard.press("Home");
    assert.equal(
      await timeline.locator("#timeline-tl-slow").count(),
      1,
      "Overlap filtering dropped a request starting before the window",
    );
    assert.equal(await timeline.locator("#timeline-tl-fast").count(), 0);
    assert.equal(
      await timeline.locator("#timeline-tl-unknown").count(),
      1,
      "Unavailable timing disappeared",
    );
    await timeline.getByRole("button", { name: "Reset range", exact: true }).click();
    const endBox = await end.boundingBox(),
      overview = await timeline.locator(".timeline-overview > svg").boundingBox();
    await page.mouse.move(endBox.x + 2, endBox.y + 10);
    await page.mouse.down();
    await page.mouse.move(overview.x + overview.width * 0.5, endBox.y + 10, { steps: 6 });
    await page.mouse.up();
    const beforeWidth = Number(await timeline.locator(".timeline-window").getAttribute("width"));
    assert.ok(beforeWidth < 600 && beforeWidth > 400, "End handle did not resize the window");
    const windowBox = await timeline.locator(".timeline-window").boundingBox();
    await page.mouse.move(windowBox.x + windowBox.width / 2, windowBox.y + 20);
    await page.mouse.down();
    await page.mouse.move(
      windowBox.x + windowBox.width / 2 + overview.width * 0.1,
      windowBox.y + 20,
      { steps: 6 },
    );
    await page.mouse.up();
    assert.ok(
      Math.abs(
        Number(await timeline.locator(".timeline-window").getAttribute("width")) - beforeWidth,
      ) < 1,
      "Panning changed window width",
    );
    const range = await timeline.locator(".timeline-scale > span").first().textContent();
    await show(false);
    await show(true);
    assert.equal(
      await timeline.locator(".timeline-scale > span").first().textContent(),
      range,
      "Toggling the Timeline reset the adjusted range",
    );
    // Pointer cancellation must work even when focus started on another control.
    await timeline.getByRole("button", { name: "Reset range", exact: true }).focus();
    const box = await end.boundingBox();
    await page.mouse.move(box.x + 2, box.y + 10);
    await page.mouse.down();
    await page.mouse.move(box.x - 50, box.y + 10, { steps: 4 });
    await page.evaluate(
      async () => await document.querySelector("app-shell").traffic.refreshTimeline(),
    );
    await page.keyboard.press("Escape");
    await page.mouse.up();
    assert.equal(
      await timeline.locator(".timeline-scale > span").first().textContent(),
      range,
      "Cancel did not restore the time window",
    );
    await timeline.getByRole("button", { name: "Reset range", exact: true }).click();
    await show(false);
    await traffic.locator("#session-tl-slow").click();
    await traffic.locator("#session-tl-failed").click({ modifiers: ["Control"] });
    await show(true);
    assert.equal(await timeline.locator(".timeline-row").count(), 2);
    await helpButton.click();
    await checkHelpShortcuts();
    await page.keyboard.press("Escape");
    await help.waitFor({ state: "hidden" });
    assert.equal(
      await timeline.locator(".timeline-row").count(),
      2,
      "Dismissing help cleared request selection",
    );
    await timeline.locator("#timeline-tl-slow").click();
    assert.equal(
      await timeline.locator(".timeline-row").count(),
      2,
      "Inspecting collapsed multiselection",
    );
    await timeline.getByRole("button", { name: "Show all matches", exact: true }).click();
    assert.equal(await timeline.locator(".timeline-row").count(), 6);
    await timeline.getByRole("slider", { name: "Timeline window", exact: true }).focus();
    await page.keyboard.press("+");
    const liveRange = await timeline.locator(".timeline-scale > span").first().textContent();
    const input = traffic.getByLabel("Filter or search traffic", { exact: true });
    await input.focus();
    await page.evaluate(async () => {
      const s = globalThis.__workspaceFixture,
        t = document.querySelector("app-shell").traffic;
      s.sessions.push({
        ...s.sessions[0],
        id: "tl-later",
        requestNumber: "7",
        startedAt: 1800000050000,
        terminal: "active",
        stream: { kind: "websocket", observed: 3, revision: 3, ended: false },
      });
      await t.refreshSessions();
      await t.refreshTimeline();
    });
    assert.equal(
      await timeline.locator(".timeline-scale > span").first().textContent(),
      liveRange,
      "Live traffic reset the adjusted window",
    );
    assert.equal(
      await input.evaluate((el) => el === el.getRootNode().activeElement),
      true,
      "Timeline update stole focus",
    );
    // List updates pause during inspection, while Timeline includes new requests.
    await timeline.getByRole("button", { name: "Reset range", exact: true }).click();
    await timeline.locator("#timeline-tl-later").click();
    await page.keyboard.press("Control+a");
    assert.equal(
      await page.evaluate(() =>
        document.querySelector("app-shell").traffic.trafficSelection.ids.has("tl-later"),
      ),
      true,
      "Timeline select all omitted new traffic",
    );
    assert.equal(await timeline.locator("#timeline-tl-later").count(), 1);
    await timeline.getByRole("slider", { name: "Timeline end", exact: true }).focus();
    await page.keyboard.press("Escape");
    assert.equal(
      await page.evaluate(() => document.querySelector("app-shell").traffic.selectedTrafficCount),
      0,
      "Escape on a range control did not clear selection",
    );
    await page.evaluate(() => {
      const s = globalThis.__workspaceFixture;
      s.deferTimeline = true;
      void document.querySelector("app-shell").traffic.refreshTimeline();
    });
    await page.waitForFunction(() => globalThis.__workspaceFixture.timelinePending);
    const duringRefresh = await timeline.boundingBox();
    assert.equal(await traffic.locator(".timeline-surface").getAttribute("aria-busy"), "true");
    assert.equal(
      await traffic.locator(".timeline-load-state").innerText(),
      "",
      "A routine refresh displayed a shifting status banner",
    );
    await page.evaluate(() => globalThis.__workspaceFixture.releaseTimeline());
    await settle();
    const afterRefresh = await timeline.boundingBox();
    assert.deepEqual(afterRefresh, duringRefresh, "Timeline moved when its refresh finished");
    await page.evaluate(() => {
      globalThis.__workspaceFixture.deferTimeline = true;
      void document.querySelector("app-shell").traffic.refreshTimeline();
    });
    await page.waitForFunction(() => globalThis.__workspaceFixture.timelinePending);
    await input.fill("fast");
    await page.waitForFunction(
      () => document.querySelector("app-shell").traffic.totalMatched === 1,
    );
    await page.evaluate(() => globalThis.__workspaceFixture.releaseTimeline());
    await page.waitForFunction(() => {
      const t = document.querySelector("app-shell").traffic;
      return (
        !t.timelineBusy && t.timelineEntries.length === 1 && t.timelineEntries[0].id === "tl-fast"
      );
    });
    await page.evaluate(async () => {
      globalThis.__workspaceFixture.timelineFailure = true;
      await document.querySelector("app-shell").traffic.refreshTimeline();
    });
    await traffic.getByRole("button", { name: "Retry", exact: true }).waitFor();
    await page.evaluate(() => (globalThis.__workspaceFixture.timelineFailure = false));
    await traffic.getByRole("button", { name: "Retry", exact: true }).click();
    await settle();
    // Open source evidence only after the previous filter has fully settled.
    await page.waitForFunction(
      () => document.querySelector("app-shell").traffic.timelineTimer === undefined,
    );
    await page.evaluate(
      async () => await document.querySelector("app-shell").traffic.revealSession("tl-slow"),
    );
    await timeline.locator("#timeline-tl-slow").waitFor({ state: "visible" });
    assert.equal(
      await timeline
        .locator("#timeline-tl-slow")
        .evaluate((el) => el === el.getRootNode().activeElement),
      true,
      "Source navigation left focus on the hidden List",
    );
    assert.equal(
      await page.evaluate(() => document.querySelector("app-shell").traffic.selectedDetail?.id),
      "tl-slow",
    );
    // Late source results update evidence without taking focus back from a field.
    await page.evaluate(() => {
      globalThis.__workspaceFixture.deferTimeline = true;
      void document.querySelector("app-shell").traffic.revealSession("tl-fast");
    });
    await page.waitForFunction(() => globalThis.__workspaceFixture.timelinePending);
    await input.focus();
    await page.evaluate(() => globalThis.__workspaceFixture.releaseTimeline());
    await page.waitForFunction(() => !document.querySelector("app-shell").traffic.timelinePending);
    assert.equal(
      await input.evaluate((el) => el === el.getRootNode().activeElement),
      true,
      "Late source navigation stole focus",
    );
    await page.evaluate(async () => {
      const s = globalThis.__workspaceFixture,
        t = document.querySelector("app-shell").traffic,
        seed = s.sessions[0];
      s.sessions = Array.from({ length: 10000 }, (_, i) => ({
        ...seed,
        id: "tl-load-" + i,
        requestNumber: String(i + 1),
        startedAt: 1800000000000 + i * 10,
        durationMs: 50,
        url: "https://example.test/scenario/long-url/" + i + "?value=" + "long-value-".repeat(20),
      }));
      for (const i of [2500, 2501]) {
        const row = s.sessions[i];
        Object.assign(row, {
          host: "timeline-" + i + ".test",
          url: row.url.replace("example.test", "timeline-" + i + ".test"),
          caller: { kind: "local-process", processName: "timeline-" + i + ".exe", processId: i },
          status: 202,
          contentType: "application/vnd.timeline-" + i + "+json",
        });
      }
      t.liveFilter = "";
      t.searchText = "";
      t.searchInput.value = "";
      t.queryRevision++;
      await t.refreshSessions(undefined, true);
      await t.refreshTimeline();
    });
    await timeline.getByRole("button", { name: "Reset range", exact: true }).click();
    assert.equal(
      await page.evaluate(() => document.querySelector("app-shell").traffic.timelineEntries.length),
      10000,
    );
    assert.ok(
      (await timeline.locator(".timeline-row").count()) < 100,
      "Timeline DOM grew with capture size",
    );
    await show(false);
    await page.evaluate(() => {
      const t = document.querySelector("app-shell").traffic;
      t.sessionScroller.scrollTop = t.virtualList.offset(5000);
      t.renderViewport();
    });
    await traffic.locator("#session-tl-load-5000").waitFor({ state: "visible" });
    await traffic.locator("#session-tl-load-5000").click();
    await page.waitForFunction(
      () => document.querySelector("app-shell").traffic.selectedDetail?.id === "tl-load-5000",
    );
    await page.evaluate(() => document.querySelector("app-shell").traffic.clearTrafficSelection());
    const listScroll = await traffic.locator(".table-wrap").evaluate((el) => el.scrollTop);
    await show(true);
    await show(false);
    assert.ok(
      Math.abs((await traffic.locator(".table-wrap").evaluate((el) => el.scrollTop)) - listScroll) <
        1,
      "Toggling Timeline lost the List scroll position",
    );
    await show(true);
    await page.evaluate(async () => {
      const t = document.querySelector("app-shell").traffic;
      globalThis.__workspaceFixture.sessions[0].url = "https://example.test/api/../admin?";
      await t.refreshTimeline();
    });
    assert.equal(
      await timeline.locator("#timeline-tl-load-0 .timeline-request > span").textContent(),
      "#1 GET /api/../admin?",
    );
    await timeline.getByRole("slider", { name: "Timeline end", exact: true }).focus();
    await page.keyboard.press("Home");
    await timeline.getByRole("slider", { name: "Timeline window", exact: true }).focus();
    await page.keyboard.press("End");
    const zoomedLabels = await timeline.locator(".timeline-ticks > span").allTextContents();
    assert.notEqual(
      zoomedLabels[0],
      zoomedLabels[1],
      "Narrow range endpoints collapsed to the same label",
    );
    assert.equal(
      await timeline
        .getByRole("slider", { name: "Timeline window", exact: true })
        .getAttribute("aria-valuetext"),
      zoomedLabels.join(" – "),
    );
    await page.screenshot({
      path: resolve(root, "../../../target/ui-check/traffic-timeline-narrow-range.png"),
    });
    await timeline.getByRole("button", { name: "Reset range", exact: true }).click();
    await timeline.locator(".timeline-viewport").evaluate((el) => (el.scrollTop = 5000 * 32));
    await page.evaluate(() => {
      const t = document.querySelector("app-shell").traffic;
      t.preferences = { ...t.preferences, compactRows: false };
    });
    await page.waitForFunction(() => {
      const t = document.querySelector("app-shell").traffic.timeline;
      return (
        t.rowHeight === 48 && t.querySelector(".timeline-row").getBoundingClientRect().height === 48
      );
    });
    assert.ok(
      Math.abs(
        (await timeline.locator(".timeline-viewport").evaluate((el) => el.scrollTop / 48)) - 5000,
      ) < 1,
      "Density change lost the current request position",
    );
    await page.evaluate(() => {
      const t = document.querySelector("app-shell").traffic;
      t.preferences = { ...t.preferences, compactRows: true };
    });
    await page.waitForFunction(
      () => document.querySelector("app-shell").traffic.timeline.rowHeight === 32,
    );
    await checkUncachedTimelineContext(page, traffic, timeline, root);
    await timeline.locator(".timeline-viewport").evaluate((el) => (el.scrollTop = el.scrollHeight));
    await timeline.locator("#timeline-tl-load-9999").waitFor();
    await timeline.locator("#timeline-tl-load-9999").click();
    await page.waitForFunction(
      () => document.querySelector("app-shell").traffic.selectedDetail?.id === "tl-load-9999",
    );
    assert.equal(
      await page.evaluate(() => document.querySelector("app-shell").traffic.selectedTrafficCount),
      0,
    );
    await timeline.locator(".timeline-viewport").focus();
    await page.keyboard.press("End");
    await page.setViewportSize({ width: 1440, height: 760 });
    await page.waitForFunction(() => {
      const element = document.querySelector("app-shell").traffic.timeline,
        row = element.querySelector("#timeline-tl-load-9999"),
        box = row?.getBoundingClientRect(),
        viewport = element.viewport.getBoundingClientRect();
      return (
        element.getRootNode().activeElement === row &&
        box.top >= viewport.top - 1 &&
        box.bottom <= viewport.bottom + 1
      );
    });
    assert.equal(
      await timeline.evaluate((element) => element.getRootNode().activeElement?.id),
      "timeline-tl-load-9999",
      "Resize moved keyboard focus away from its timeline request",
    );
    await page.screenshot({
      path: resolve(root, "../../../target/ui-check/traffic-timeline-resize-focused.png"),
    });
    await timeline
      .locator(".timeline-viewport")
      .evaluate((element) => (element.scrollTop -= 3 * 32));
    await page.evaluate(
      () => new Promise((done) => requestAnimationFrame(() => requestAnimationFrame(done))),
    );
    const manuallyScrolled = await timeline
      .locator(".timeline-viewport")
      .evaluate((element) => element.scrollTop);
    await page.setViewportSize({ width: 1440, height: 720 });
    await page.evaluate(
      () => new Promise((done) => requestAnimationFrame(() => requestAnimationFrame(done))),
    );
    assert.ok(
      Math.abs(
        (await timeline.locator(".timeline-viewport").evaluate((element) => element.scrollTop)) -
          manuallyScrolled,
      ) < 1,
      "Resize undid a deliberate manual timeline scroll",
    );
    const searchInput = traffic.getByLabel("Filter or search traffic", { exact: true });
    await searchInput.focus();
    await page.setViewportSize({ width: 1440, height: 900 });
    await page.evaluate(
      () => new Promise((done) => requestAnimationFrame(() => requestAnimationFrame(done))),
    );
    assert.equal(await searchInput.evaluate((element) => element.matches(":focus")), true);
    // Text sizing changes rem lengths without applying browser zoom to pixels.
    for (const size of ["20px", "24px", "17.5px"]) {
      await page.evaluate((size) => (document.documentElement.style.fontSize = size), size);
      await timeline.locator(".timeline-viewport").focus();
      await page.keyboard.press("End");
      const geometry = await timeline.evaluate((el) => {
        const row = el.querySelector("#timeline-tl-load-9999").getBoundingClientRect(),
          viewport = el.viewport.getBoundingClientRect();
        return {
          height: row.height,
          model: el.rowHeight,
          top: row.top,
          bottom: row.bottom,
          viewTop: viewport.top,
          viewBottom: viewport.bottom,
        };
      });
      assert.equal(
        geometry.height,
        geometry.model,
        "Text size changed rendered height without updating virtualization",
      );
      assert.ok(
        geometry.top >= geometry.viewTop - 1 && geometry.bottom <= geometry.viewBottom + 1,
        "End navigation left the focused request outside the viewport",
      );
      await checkAxis();
    }
    await page.screenshot({
      path: resolve(root, "../../../target/ui-check/traffic-timeline-large-text.png"),
    });
    await page.evaluate(() => (document.documentElement.style.fontSize = ""));
    await page.evaluate(() => (document.documentElement.style.zoom = "1.25"));
    try {
      await timeline.locator(".timeline-viewport").focus();
      await page.keyboard.press("End");
      const geometry = await timeline.evaluate((el) => {
        const row = el.querySelector("#timeline-tl-load-9999"),
          box = row.getBoundingClientRect(),
          viewport = el.viewport.getBoundingClientRect();
        return {
          height: parseFloat(getComputedStyle(row).height),
          model: el.rowHeight,
          top: box.top,
          bottom: box.bottom,
          viewTop: viewport.top,
          viewBottom: viewport.bottom,
        };
      });
      assert.equal(geometry.height, geometry.model, "Browser zoom changed virtualization units");
      assert.ok(
        geometry.top >= geometry.viewTop - 1 && geometry.bottom <= geometry.viewBottom + 1,
        "End navigation at zoom left the row outside the viewport",
      );
    } finally {
      await page.evaluate(() => (document.documentElement.style.zoom = ""));
    }
  } finally {
    await page.evaluate(() => {
      document.documentElement.style.fontSize = "";
      document.documentElement.style.zoom = "";
    });
    await page.evaluate(async (saved) => {
      const s = globalThis.__workspaceFixture,
        t = document.querySelector("app-shell").traffic;
      s.timelineFailure = false;
      s.deferTimeline = false;
      s.releaseTimeline?.();
      s.deferRefresh = false;
      s.refreshPending = false;
      s.releaseRefresh?.();
      s.deferTrafficViewReply = false;
      s.releaseTrafficViewReply?.();
      s.deferTraceMetadata = false;
      s.releaseTraceMetadata?.();
      t.setTimeline(false);
      s.sessions = saved.rows;
      s.traces = saved.traces;
      t.preferences = saved.preferences;
      t.comparisonBaseline = saved.baseline;
      t.comparisonBaselineLabel = saved.baselineLabel;
      t.liveFilter = "";
      t.searchText = "";
      t.searchInput.value = "";
      t.clearTrafficSelection();
      t.queryRevision++;
      await t.refreshSessions(undefined, true);
    }, saved);
    await page.setViewportSize({ width: 1280, height: 800 });
  }
}

async function checkUncachedTimelineContext(page, traffic, timeline, root) {
  const actions = traffic
      .locator(".selection-actions")
      .getByRole("button", { name: "Actions", exact: true }),
    menu = traffic.locator("#selected-request-actions"),
    picker = traffic.locator("#traffic-filter-picker");
  assert.equal(
    await page.evaluate(() =>
      document.querySelector("app-shell").traffic.rowCache.has("tl-load-2500"),
    ),
    false,
    "Timeline context regression did not inspect beyond cached List pages",
  );
  await timeline.locator(".timeline-viewport").evaluate((el) => (el.scrollTop = 2500 * 32));
  await timeline.locator("#timeline-tl-load-2500").click();
  await page.waitForFunction(
    () => document.querySelector("app-shell").traffic.selectedDetail?.id === "tl-load-2500",
  );
  await actions.click();
  await openActionGroup(menu, "Filter by");
  for (const label of [
    "Host: timeline-2500.test…",
    "Process: timeline-2500.exe…",
    "Status: 202…",
    "Content type: application/vnd.timeline-2500+json…",
  ])
    assert.equal(await menu.getByRole("button", { name: label, exact: true }).isVisible(), true);
  await menu.getByRole("button", { name: "Host: timeline-2500.test…", exact: true }).click();
  assert.equal(
    await picker
      .getByRole("checkbox", { name: "Pick observed host timeline-2500.test", exact: true })
      .isChecked(),
    true,
  );
  await page.keyboard.press("Escape");
  // Empty and failed metadata reads keep detail usable without exposing prior values.
  for (const failure of ["empty", "error"]) {
    await page.evaluate(async (failure) => {
      const t = document.querySelector("app-shell").traffic,
        raw = window.__TAURI_INTERNALS__.invoke;
      globalThis.__contextRaw = raw;
      window.__TAURI_INTERNALS__.invoke = async (name, args, options) => {
        if (name === "query_sessions" && args.query.focusId === "tl-load-2500") {
          if (failure === "error") throw new Error("Context fixture failure");
          return { sessions: [] };
        }
        return raw(name, args, options);
      };
      await t.inspectTimeline(new CustomEvent("inspect-request", { detail: "tl-load-2500" }));
    }, failure);
    assert.deepEqual(
      await page.evaluate(() => {
        const t = document.querySelector("app-shell").traffic;
        return [
          t.selectedDetail?.id,
          t.inspectorContextReady,
          t.inspectorContextValues.map((v) => v.label),
        ];
      }),
      ["tl-load-2500", false, ["Host", "Process", "Status", "Content type"]],
    );
    await actions.click();
    await openActionGroup(menu, "Filter by");
    await menu
      .getByText("Filter values unavailable. Reopen Actions to retry.", { exact: true })
      .waitFor();
    assert.equal(
      await menu
        .locator('action-submenu[label="Filter by"]')
        .getByRole("button", { name: "Host…", exact: true })
        .isDisabled(),
      true,
    );
    await traffic.getByRole("heading", { name: "Traffic", exact: true }).click();
    await page.evaluate(() => (window.__TAURI_INTERNALS__.invoke = globalThis.__contextRaw));
    await actions.click();
    await page.waitForFunction(
      () => document.querySelector("app-shell").traffic.inspectorContextReady,
    );
    await openActionGroup(menu, "Filter by");
    assert.equal(
      await menu
        .getByRole("button", { name: "Host: timeline-2500.test…", exact: true })
        .isVisible(),
      true,
    );
    await traffic.getByRole("heading", { name: "Traffic", exact: true }).click();
  }
  // Hold B's metadata while C is selected; the late B result must not replace C.
  await page.evaluate(() => {
    const t = document.querySelector("app-shell").traffic,
      s = globalThis.__workspaceFixture;
    s.deferFocus = true;
    globalThis.__lateTimelineContext = t.inspectTimeline(
      new CustomEvent("inspect-request", { detail: "tl-load-2500" }),
    );
  });
  await page.waitForFunction(() => globalThis.__workspaceFixture.focusPending);
  await timeline.locator("#timeline-tl-load-2501").click();
  await page.waitForFunction(
    () => document.querySelector("app-shell").traffic.selectedDetail?.id === "tl-load-2501",
  );
  await page.evaluate(async () => {
    const s = globalThis.__workspaceFixture;
    s.releaseFocus();
    await globalThis.__lateTimelineContext;
    s.focusPending = false;
  });
  assert.deepEqual(
    await page.evaluate(() => {
      const t = document.querySelector("app-shell").traffic;
      return [
        t.selectedSessionId,
        t.selectedDetail?.id,
        t.selectedTrafficCount,
        t.followLatest,
        t.rowCache.has("tl-load-2501"),
      ];
    }),
    ["tl-load-2501", "tl-load-2501", 0, false, false],
  );
  await actions.click();
  await openActionGroup(menu, "Filter by");
  await menu.getByRole("button", { name: "Host: timeline-2501.test…", exact: true }).click();
  assert.equal(
    await picker
      .getByRole("checkbox", { name: "Pick observed host timeline-2501.test", exact: true })
      .isChecked(),
    true,
  );
  await picker.getByRole("button", { name: "Apply filter", exact: true }).click();
  await page.waitForFunction(
    () =>
      !document.querySelector("app-shell").traffic.queryPending &&
      document.querySelector("app-shell").traffic.totalMatched === 1,
  );
  assert.equal(
    await page.evaluate(() => document.querySelector("app-shell").traffic.selectedSessionId),
    "tl-load-2501",
  );
  await page.evaluate(
    async () => await document.querySelector("app-shell").traffic.refreshTimeline(),
  );
  assert.equal(
    await page.evaluate(() => document.querySelector("app-shell").traffic.timelineEntries.length),
    1,
  );
  await page.screenshot({
    path: resolve(root, "../../../target/ui-check/traffic-timeline-uncached-filter.png"),
  });
  await page.evaluate(async () => {
    const t = document.querySelector("app-shell").traffic;
    await t.clearFilters();
    await t.refreshTimeline();
  });
  await timeline.getByRole("button", { name: "Reset range", exact: true }).click();
  await timeline.locator(".timeline-viewport").evaluate((el) => (el.scrollTop = el.scrollHeight));
  await timeline.locator("#timeline-tl-load-9999").waitFor({ state: "visible" });

  // Exercise a Timeline taller than the browser's maximum layout height.
  // Let the preceding filter change finish replacing the timeline snapshot.
  await page.waitForFunction(() => {
    const t = document.querySelector("app-shell").traffic;
    return t.timelineTimer === undefined && !t.timelinePending && !t.queryPending;
  });
  await timeline.evaluate(async (element) => {
    const sample = element.matching[0];
    element.matching = Array.from({ length: 1_200_000 }, (_, index) => ({
      ...sample,
      id: "large-timeline-" + index,
    }));
    await element.renderRows();
    await element.$whenRendered();
    element.viewport.scrollTop = element.viewport.scrollHeight;
    await element.renderRows();
    await element.$whenRendered();
  });
  assert.equal(
    await timeline.locator(".timeline-row").last().getAttribute("data-id"),
    "large-timeline-1199999",
  );
  for (const index of [0, 1_199_999, 600_000]) {
    const id = "large-timeline-" + index;
    const focused = await timeline.evaluate(async (element, id) => {
      await element.reveal(id);
      await element.$whenRendered();
      await new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve)));
      return element.getRootNode().activeElement?.dataset.id;
    }, id);
    assert.equal(focused, id);
  }
  // Appending rows changes the scrollbar scale, but should keep the focused row in place.
  const afterAppend = await timeline.evaluate(async (element) => {
    const original = element.entries,
      sample = element.matching[0];
    element.entries = element.matching.concat(
      Array.from({ length: 100 }, (_, index) => ({ ...sample, id: "appended-" + index })),
    );
    await element.$whenRendered();
    await new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve)));
    const result = [element.matching.length, element.getRootNode().activeElement?.dataset.id];
    element.entries = original;
    await element.$whenRendered();
    return result;
  });
  assert.deepEqual(afterAppend, [1_200_100, "large-timeline-600000"]);
}
