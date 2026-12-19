import assert from "node:assert/strict";
import { resolve } from "node:path";
import { readFile } from "node:fs/promises";

export async function checkTrafficClassifications(page, root) {
  const traffic = page.locator("traffic-workspace"),
    view = traffic.getByRole("button", { name: "View", exact: true });
  const saved = await page.evaluate(() => {
    const shell = document.querySelector("app-shell");
    const s = globalThis.__workspaceFixture;
    return {
      preferences: shell.traffic.preferences,
      shellWorkspace: shell.workspace,
      workspace: s.workspace,
      stored: localStorage.getItem("workspace"),
      choices: s.extensionColumnChoices,
      values: s.classificationValues,
      starts: s.calls.activate_visualizer ?? 0,
    };
  });
  try {
    await page.locator('a[data-view="traffic"]').click();
    await page.evaluate(async () => {
      const s = globalThis.__workspaceFixture;
      s.extensionColumnChoices = [
        {
          key: "office:protocol",
          name: "Protocol",
          extensionName: "Office tools",
          values: ["MS-FSSHTTP", "Office"],
        },
      ];
      s.deferExtensionColumns = true;
      s.emitNative("extensions-changed");
    });
    await page.waitForFunction(() => !!globalThis.__workspaceFixture.finishExtensionColumns);
    // Ordinary capture updates used to discard an in-flight discovery reply.
    await page.evaluate(() => {
      const t = document.querySelector("app-shell").traffic;
      t.classifications.invalidate(t.sessions.map((row) => row.id));
      globalThis.__workspaceFixture.finishExtensionColumns();
    });
    await page.waitForFunction(
      () => document.querySelector("app-shell").traffic.classifications.choices.length === 1,
    );
    await view.click();
    await traffic.locator(".list-column-settings summary").click();
    const check = traffic.getByRole("checkbox", { name: "Protocol · Office tools", exact: true });
    await check.waitFor();
    assert.equal(await check.isChecked(), false);
    const extensions = traffic.getByRole("group", { name: "Extension columns" });
    const limitHint = extensions
      .getByRole("status")
      .getByText(/Uncheck one to make room for another/);
    assert.equal(await extensions.locator(".column-hint").count(), 0);
    assert.equal(
      await traffic.locator(".extension-column-options legend svg.extension-column-icon").count(),
      1,
    );
    assert.equal(await traffic.locator(".extension-column-options label svg").count(), 0);
    await traffic.locator(".extension-column-options legend").scrollIntoViewIfNeeded();
    await page.screenshot({
      path: resolve(root, "../../../target/ui-check/classification-chooser.png"),
    });
    const before = await page.evaluate(
      () => globalThis.__workspaceFixture.calls.classify_traffic_rows ?? 0,
    );
    await check.check();
    await page.keyboard.press("Escape");
    await traffic
      .locator('[data-extension-column="office:protocol"]')
      .first()
      .getByText("MS-FSSHTTP", { exact: true })
      .waitFor();
    const requests = await page.evaluate(
      () => globalThis.__workspaceFixture.classificationRequests,
    );
    assert.ok(requests.length);
    assert.ok(
      requests.every(
        (request) => request.ids.length <= 100 && request.columns.join() === "office:protocol",
      ),
    );
    assert.ok(
      (await page.evaluate(() => globalThis.__workspaceFixture.calls.classify_traffic_rows)) >
        before,
    );
    assert.equal(
      await page.evaluate(() => globalThis.__workspaceFixture.calls.activate_visualizer ?? 0),
      saved.starts,
      "A static column started extension code",
    );
    await page.evaluate(() => {
      const t = document.querySelector("app-shell").traffic,
        s = globalThis.__workspaceFixture;
      globalThis.__ordinaryCells = t.sessions.map((row) => ({ id: row.id, cells: row.cells }));
      s.classificationValues = ["Updated headers"];
      t.trafficTable.focus();
      t.classifications.invalidate(t.sessions.map((row) => row.id));
      t.classifications.schedule(t.sessions.map((row) => row.id));
    });
    await traffic
      .locator('[data-extension-column="office:protocol"]')
      .first()
      .getByText("Updated headers", { exact: true })
      .waitFor();
    assert.equal(
      await page.evaluate(() => {
        const t = document.querySelector("app-shell").traffic;
        const unchanged = globalThis.__ordinaryCells.every(
          (previous) => t.sessions.find((row) => row.id === previous.id)?.cells === previous.cells,
        );
        delete globalThis.__ordinaryCells;
        return unchanged && t.getRootNode().activeElement === t.trafficTable;
      }),
      true,
      "A label reply rebuilt ordinary traffic cells or moved focus",
    );
    // An update to one exchange should leave the rest of a pending batch usable.
    assert.deepEqual(
      await page.evaluate(async () => {
        const s = globalThis.__workspaceFixture,
          c = document.querySelector("app-shell").traffic.classifications;
        s.classificationValues = ["Pending headers"];
        s.deferClassifications = true;
        c.invalidate();
        c.schedule([]);
        const work = c.load(["unchanged", "refreshed"]);
        c.invalidate(["refreshed"]);
        await new Promise(requestAnimationFrame);
        s.finishClassifications();
        delete s.finishClassifications;
        await work;
        return [c.cells("unchanged")[0].labels, c.cells("refreshed")[0].labels];
      }),
      [["Pending headers"], []],
    );
    // Same exchange IDs with newer header evidence must reject the earlier reply.
    await page.evaluate(() => {
      const s = globalThis.__workspaceFixture,
        t = document.querySelector("app-shell").traffic;
      s.classificationValues = ["Old"];
      s.deferClassifications = true;
      t.classifications.invalidate();
      t.scheduleViewport();
    });
    await page.waitForFunction(() => !!globalThis.__workspaceFixture.finishClassifications);
    await page.evaluate(async () => {
      const s = globalThis.__workspaceFixture,
        t = document.querySelector("app-shell").traffic;
      s.classificationValues = ["New <img src=x onerror=alert(1)>"];
      await t.refreshSessions(undefined, true);
    });
    const pending = await page.evaluate(
      () => globalThis.__workspaceFixture.classificationRequests.length,
    );
    await page.evaluate(() => globalThis.__workspaceFixture.finishClassifications());
    await traffic
      .locator('[data-extension-column="office:protocol"]')
      .first()
      .getByText("New <img src=x onerror=alert(1)>", { exact: true })
      .waitFor();
    assert.ok(
      (await page.evaluate(() => globalThis.__workspaceFixture.classificationRequests.length)) >
        pending,
      "The newest viewport was not retried after stale work",
    );
    assert.equal(await traffic.locator('[data-extension-column="office:protocol"] img').count(), 0);
    assert.equal(
      await traffic.locator('[data-extension-column="office:protocol"]').first().textContent(),
      "New <img src=x onerror=alert(1)>",
    );
    await page.evaluate(() => {
      const s = globalThis.__workspaceFixture,
        t = document.querySelector("app-shell").traffic;
      globalThis.__ordinaryCells = t.sessions.map((row) => ({ id: row.id, cells: row.cells }));
      t.trafficTable.focus();
      s.classificationValues = ["Refreshed metadata"];
      s.emitNative("extensions-changed");
    });
    await traffic
      .locator('[data-extension-column="office:protocol"]')
      .first()
      .getByText("Refreshed metadata", { exact: true })
      .waitFor();
    assert.equal(
      await page.evaluate(() => {
        const t = document.querySelector("app-shell").traffic;
        const unchanged = globalThis.__ordinaryCells.every(
          (previous) => t.sessions.find((row) => row.id === previous.id)?.cells === previous.cells,
        );
        delete globalThis.__ordinaryCells;
        return unchanged && t.getRootNode().activeElement === t.trafficTable;
      }),
      true,
      "Catalog refresh rebuilt ordinary Traffic cells or moved focus",
    );
    const heading = traffic.getByRole("button", {
      name: "Filter Protocol · Extension: Office tools",
      exact: true,
    });
    assert.equal(await heading.locator('svg[aria-hidden="true"]').count(), 1);
    await page.evaluate(() => {
      const s = globalThis.__workspaceFixture;
      s.classificationsById = Object.fromEntries(
        s.sessions.map((row, index) => [
          row.id,
          { "office:protocol": index === 0 ? ["MS-FSSHTTP", "Office"] : [] },
        ]),
      );
    });
    const firstId = await page.evaluate(() => globalThis.__workspaceFixture.sessions[0].id);
    await heading.click();
    const picker = traffic.locator("#traffic-filter-picker");
    await picker.getByRole("checkbox", { name: /MS-FSSHTTP/ }).waitFor();
    await page.waitForFunction(() => !document.querySelector("app-shell").traffic.pickerLoading);
    assert.equal(
      await page.evaluate(() =>
        document.querySelector("app-shell").traffic.pickerCounts.get("text:ms-fsshttp"),
      ),
      1,
    );
    await page.screenshot({
      path: resolve(root, "../../../target/ui-check/classification-filter.png"),
    });
    await picker.getByRole("checkbox", { name: /MS-FSSHTTP/ }).check();
    await picker.getByRole("button", { name: "Apply filter", exact: true }).click();
    await page.waitForFunction((id) => {
      const t = document.querySelector("app-shell").traffic;
      return t.totalMatched === 1 && t.virtualList.ids[0] === id;
    }, firstId);
    assert.equal(
      await page.evaluate(() => globalThis.__workspaceFixture.lastQuery.filterGroups.length),
      0,
      "Dynamic keys leaked into built-in dimensions",
    );
    assert.equal(
      await traffic.locator(".filter-chip").filter({ hasText: "Protocol · Office tools" }).count(),
      1,
    );
    await heading.click();
    await page.waitForFunction(() => !document.querySelector("app-shell").traffic.pickerLoading);
    assert.ok(
      (await page.evaluate(() =>
        document.querySelector("app-shell").traffic.pickerCounts.get("unavailable"),
      )) > 0,
      "Own filter constrained No match counts",
    );
    await picker.getByRole("checkbox", { name: /MS-FSSHTTP/ }).uncheck();
    await picker.getByRole("checkbox", { name: /No match/ }).check();
    await picker.getByRole("button", { name: "Apply filter", exact: true }).click();
    await page.waitForFunction((id) => {
      const t = document.querySelector("app-shell").traffic;
      return t.totalMatched > 0 && !t.virtualList.indexes.has(id);
    }, firstId);
    // A catalog change invalidates counts for every field when an extension
    // filter is active, including when the replacement Traffic query fails.
    await page.evaluate(() => {
      const s = globalThis.__workspaceFixture,
        t = document.querySelector("app-shell").traffic;
      s.deferFacets = true;
      t.openFilterPicker("host");
    });
    await page.waitForFunction(() => globalThis.__workspaceFixture.facetPending);
    await page.evaluate(() => {
      const s = globalThis.__workspaceFixture;
      s.reviewColumnChoices = s.extensionColumnChoices;
      s.extensionColumnChoices = [];
      s.queryError = true;
      s.facetError = true;
      s.emitNative("extensions-changed");
    });
    await page.waitForFunction(
      () => document.querySelector("app-shell").traffic.classifications.choices.length === 0,
    );
    await page.evaluate(async () => {
      const s = globalThis.__workspaceFixture,
        t = document.querySelector("app-shell").traffic;
      await t.queryPending;
      s.releaseFacets();
      await t.facetPending;
    });
    assert.equal(
      await page.evaluate(() => document.querySelector("app-shell").traffic.pickerLoading),
      false,
      "Catalog change left an unrelated field loading forever",
    );
    await picker.getByText(/Counts unavailable:/).waitFor();
    await page.keyboard.press("Escape");
    await page.evaluate(() => {
      const s = globalThis.__workspaceFixture;
      s.extensionColumnChoices = s.reviewColumnChoices;
      delete s.reviewColumnChoices;
      s.queryError = false;
      s.facetError = false;
      s.emitNative("extensions-changed");
    });
    await page.waitForFunction(
      () => document.querySelector("app-shell").traffic.extensionTableColumns.length === 1,
    );
    await traffic.getByRole("button", { name: /Remove Protocol · Office tools/ }).click();
    await page.evaluate(() => {
      delete globalThis.__workspaceFixture.classificationsById;
    });
    await page.evaluate(async () =>
      document.querySelector("app-shell").traffic.refreshSessions(undefined, true),
    );

    for (const width of [1440, 800]) {
      await page.setViewportSize({ width, height: 720 });
      await traffic
        .locator(".table-wrap")
        .evaluate((element) => (element.scrollLeft = element.scrollWidth));
      await page.screenshot({
        path: resolve(root, `../../../target/ui-check/classification-${width}.png`),
      });
    }
    await page.emulateMedia({ forcedColors: "active" });
    await page.screenshot({
      path: resolve(root, "../../../target/ui-check/classification-contrast.png"),
    });
    await page.emulateMedia({ forcedColors: "none" });
    await heading.click();
    await picker.getByRole("checkbox", { name: /MS-FSSHTTP/ }).check();
    await page.keyboard.press("Escape");
    await page.evaluate(() => {
      const s = globalThis.__workspaceFixture;
      s.extensionColumnChoices = [];
      s.emitNative("extensions-changed");
    });
    await page.waitForFunction(
      () => document.querySelector("app-shell").traffic.extensionTableColumns.length === 0,
    );
    assert.equal(await traffic.locator("[data-extension-column]").count(), 0);
    await page.evaluate(() =>
      document.querySelector("app-shell").traffic.openFilters(new Event("click")),
    );
    assert.equal(
      await traffic.getByRole("combobox", { name: "Filter field", exact: true }).inputValue(),
      "extension:office:protocol",
      "Removing an extension made its retained filter draft unreachable",
    );
    assert.equal(await picker.getByRole("checkbox", { name: /MS-FSSHTTP/ }).isChecked(), true);
    await picker.getByRole("checkbox", { name: /MS-FSSHTTP/ }).uncheck();
    await picker.getByRole("button", { name: "Discard changes", exact: true }).click();
    assert.equal(
      await page.evaluate(() => document.querySelector("app-shell").traffic.filterDraftPending),
      false,
    );
    await page.evaluate(() =>
      document.querySelector("app-shell").traffic.openFilters(new Event("click")),
    );
    assert.equal(
      await picker.getByLabel("Filter field", { exact: true }).inputValue(),
      "traffic-type",
    );
    await page.keyboard.press("Escape");
    const listeners = await page.evaluate(() =>
      globalThis.__workspaceFixture.extensionListenerCount(),
    );
    await page.evaluate(() => {
      const s = globalThis.__workspaceFixture,
        t = document.querySelector("app-shell").traffic;
      t.classifications.disconnect();
      s.holdCommand = "plugin:event|listen";
      void t.classifications.connect();
    });
    await page.waitForFunction(() => !!globalThis.__workspaceFixture.finishHeldCommand);
    await page.evaluate(() => {
      const t = document.querySelector("app-shell").traffic;
      t.classifications.disconnect();
      void t.classifications.connect();
      globalThis.__workspaceFixture.finishHeldCommand();
    });
    await page.waitForFunction(
      (count) => globalThis.__workspaceFixture.extensionListenerCount() === count,
      listeners,
    );

    await page.evaluate(() => {
      const t = document.querySelector("app-shell").traffic;
      const s = globalThis.__workspaceFixture;
      s.extensionColumnChoices = Array.from({ length: 8 }, (_, index) => ({
        key: "office:label-" + (index + 1),
        name: "Label " + (index + 1),
        extensionName: "Office tools",
        values: ["Office"],
      }));
      t.preferences = {
        ...t.preferences,
        extensionColumns: [
          ...s.extensionColumnChoices.slice(0, 6).map(({ key }) => key),
          "office:old-label",
        ],
      };
      s.emitNative("extensions-changed");
    });
    await page.setViewportSize({ width: 800, height: 600 });
    await view.click();
    const collapsed = traffic.locator(".list-column-settings:not([open]) summary");
    if (await collapsed.count()) await collapsed.click();
    const seventh = extensions.getByRole("checkbox", {
      name: "Label 7 · Office tools",
      exact: true,
    });
    const eighth = extensions.getByRole("checkbox", {
      name: "Label 8 · Office tools",
      exact: true,
    });
    const unavailable = extensions.getByRole("checkbox", {
      name: "Unavailable: office:old-label",
      exact: true,
    });
    const addHeader = traffic.getByRole("button", { name: "Add header column…" });
    await seventh.waitFor();
    assert.equal(await unavailable.isChecked(), true);
    assert.equal(await limitHint.count(), 0);
    await seventh.press("Space");
    await limitHint.waitFor();
    assert.equal(await eighth.isDisabled(), true);
    assert.equal(await addHeader.isEnabled(), true);
    assert.equal(await seventh.evaluate((input) => input.matches(":focus")), true);
    await addHeader.scrollIntoViewIfNeeded();
    await page.screenshot({
      path: resolve(root, "../../../target/ui-check/classification-chooser-limit.png"),
    });
    await unavailable.click();
    await unavailable.waitFor({ state: "detached" });
    await limitHint.waitFor({ state: "hidden" });
    await eighth.check();
    await page.evaluate(() => document.querySelector("app-shell").traffic.$whenRendered());
    assert.equal(await limitHint.count(), 0);
    await page.keyboard.press("Escape");
    await traffic.locator("#table-settings").waitFor({ state: "hidden" });
    assert.equal(await view.evaluate((button) => button.matches(":focus")), true);

    await checkCertificateHighlights(page, root, traffic, view);
    await page.locator('a[data-view="settings"]').click();
    await page.waitForFunction(() => globalThis.__workspaceFixture.extensionListenerCount() === 0);
  } finally {
    await page.emulateMedia({ forcedColors: "none" });
    await page.setViewportSize({ width: 1280, height: 800 });
    await page.evaluate((saved) => {
      const s = globalThis.__workspaceFixture;
      const shell = document.querySelector("app-shell");
      const t = shell.traffic;
      window.clearTimeout(shell.saveTimer);
      s.workspace = saved.workspace;
      shell.workspace = saved.shellWorkspace;
      if (saved.stored === null) localStorage.removeItem("workspace");
      else localStorage.setItem("workspace", saved.stored);
      s.extensionColumnChoices = saved.choices;
      s.classificationValues = saved.values;
      s.deferClassifications = false;
      s.finishClassifications?.();
      s.finishExtensionColumns?.();
      s.releaseFacets?.();
      s.releaseExtensionFacets?.();
      delete s.releaseExtensionFacets;
      delete s.deferExtensionFacets;
      delete s.failExtensionFacets;
      delete s.classificationsById;
      delete s.classificationFailure;
      delete s.classificationLimited;
      delete s.reviewColumnChoices;
      s.queryError = false;
      s.facetError = false;
      t.preferences = saved.preferences;
      t.classifications.invalidate();
    }, saved);
    await page.locator('a[data-view="traffic"]').click();
  }
}

async function checkCertificateHighlights(page, root, traffic, view) {
  const tls = JSON.parse(
    await readFile(resolve(root, "../../../extensions/tls/manifest.json"), "utf8"),
  );
  const column = tls.trafficColumns[0],
    key = tls.id + ":" + column.id;
  await page.evaluate(
    ({ key, name, values, extensionName, upstreamServerCaKey }) => {
      const s = globalThis.__workspaceFixture,
        t = document.querySelector("app-shell").traffic;
      s.extensionColumnChoices = [{ key, name, values, extensionName, upstreamServerCaKey }];
      s.classificationsById = Object.fromEntries(
        s.sessions.map((session, index) => [
          session.id,
          {
            [key]:
              index === 1
                ? []
                : index === 2
                  ? [values[0], values[1], values[3]]
                  : [values[index === 3 ? 3 : 0]],
          },
        ]),
      );
      t.preferences = { ...t.preferences, extensionColumns: [], extensionHighlights: [] };
      s.emitNative("extensions-changed");
    },
    {
      key,
      name: column.name,
      values: column.values.map((v) => v.value),
      extensionName: tls.name,
      upstreamServerCaKey: column.inputs.upstreamServerCaKey,
    },
  );
  await page.setViewportSize({ width: 960, height: 700 });
  await traffic.evaluate((t) => {
    t.sessionScroller.scrollLeft = 0;
  });
  await view.click();
  const menu = traffic.locator(".list-column-settings");
  if (!(await menu.evaluate((el) => el.open))) await menu.locator(":scope > summary").click();
  const box = menu.getByRole("checkbox", { name: "P-256 CA · TLS certificates" });
  await box.check();
  const heading = traffic.getByRole("button", { name: /Filter P-256 CA/ });
  await heading.waitFor();
  assert.match(await heading.getAttribute("title"), /P-256 keys.*Excludes the leaf/);
  const bounds = await heading.boundingBox();
  // The scroller rounds to CSS pixels but header bounds can be fractional.
  assert.ok(
    bounds.x >= 0 && bounds.x + bounds.width <= page.viewportSize().width + 1,
    JSON.stringify(bounds),
  );
  assert.ok(await box.evaluate((el) => el.matches(":focus")));
  const cells = traffic.locator("[data-extension-column]");
  await cells.getByText("No match", { exact: true }).first().waitFor();
  const multiple = cells.filter({ hasText: "+2" }).first();
  await multiple.waitFor();
  const labels = /Yes · public root, Yes · other root, Insufficient evidence/;
  assert.match(await multiple.getAttribute("title"), labels);
  assert.match(
    await multiple.evaluate((td) => td.closest("tr").getAttribute("aria-description")),
    labels,
  );
  await menu.locator(".highlight-options summary").click();
  const palette = menu.getByRole("combobox", { name: /Yes · public/ });
  assert.equal(await palette.inputValue(), "");
  const row = traffic
    .locator('tr[data-session-id]:not([data-selected],[data-loading="true"])')
    .first();
  await row
    .locator('[data-extension-column="net.transmog.tls:p256-ca"]')
    .getByText("Yes · public root")
    .waitFor();
  assert.equal(await row.getAttribute("data-highlight"), "");
  for (const color of ["blue", "violet", "rose", "amber"]) {
    await palette.selectOption(color);
    await page.mouse.move(1, 1);
    await traffic
      .locator('tr[data-highlight="' + color + '"]')
      .first()
      .waitFor();
    assert.match(await row.getAttribute("aria-description"), /P-256 CA.*Yes · public/);
    for (const colorScheme of ["light", "dark"]) {
      await page.emulateMedia({ colorScheme });
      const result = await row.evaluate(async (tr) => {
        // The theme animates button text. Measure the settled link color.
        await Promise.all(
          tr
            .querySelector(".session-link")
            .getAnimations()
            .map((a) => a.finished),
        );
        const normal = getComputedStyle(tr.querySelector("td:not([data-pinned])"));
        const pinned = getComputedStyle(tr.querySelector("td[data-pinned]"));
        function luminance(color) {
          const rgb = color.startsWith("color(srgb")
            ? color.slice(11, -1).trim().split(" ").map(Number)
            : color.match(/[\d.]+/g).map((n) => Number(n) / 255);
          const linear = rgb.map((value) =>
            value <= 0.04045 ? value / 12.92 : ((value + 0.055) / 1.055) ** 2.4,
          );
          return 0.2126 * linear[0] + 0.7152 * linear[1] + 0.0722 * linear[2];
        }
        const bg = luminance(normal.backgroundColor);
        const contrast = (element) => {
          const fg = luminance(getComputedStyle(element).color);
          return (Math.max(bg, fg) + 0.05) / (Math.min(bg, fg) + 0.05);
        };
        const cached = tr.parentElement.querySelector('tr[data-tone="not-modified"]');
        return {
          fill: normal.backgroundColor,
          pinned: pinned.backgroundColor,
          ratio: Math.min(
            contrast(tr.querySelector("[data-extension-column] .cell-value")),
            contrast(tr.querySelector(".session-link")),
            contrast(tr.querySelector(".navigation-badge")),
            contrast(cached.querySelector("[data-extension-column] .cell-value")),
          ),
        };
      });
      assert.equal(result.fill, result.pinned);
      assert.ok(result.ratio >= 4.5, JSON.stringify({ color, colorScheme, result }));
    }
  }
  await menu.locator(".highlight-options").scrollIntoViewIfNeeded();
  await page.screenshot({ path: resolve(root, "../../../target/ui-check/ca-highlights-dark.png") });
  await page.keyboard.press("Escape");
  await traffic.locator("#table-settings").waitFor({ state: "hidden" });
  await page.emulateMedia({ colorScheme: "light" });
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.screenshot({
    animations: "disabled",
    path: resolve(root, "../../../target/ui-check/ca-highlights-light.png"),
  });
  const fill = () =>
    row
      .locator("td")
      .first()
      .evaluate((cell) => getComputedStyle(cell).backgroundColor);
  const amber = await fill();
  await row.hover();
  assert.notEqual(await fill(), amber);
  await page.mouse.move(1, 1);
  assert.equal(await fill(), amber);
  await page.emulateMedia({ forcedColors: "active" });
  assert.notEqual(await fill(), amber);
  await row.getByText("Yes · public root", { exact: true }).waitFor();
  await page.emulateMedia({ forcedColors: "none", colorScheme: null });
  await view.click();
  const preview = menu.locator(".highlight-options summary .highlight-color");
  await preview.waitFor();
  assert.equal(await preview.getAttribute("data-highlight"), "amber");
  await box.uncheck();
  await traffic.locator('tr[data-highlight="amber"]').first().waitFor({ state: "detached" });
  assert.deepEqual(
    await page.evaluate(
      () => document.querySelector("app-shell").traffic.preferences.extensionHighlights,
    ),
    [{ column: key, value: "Yes · public root", color: "amber" }],
  );
  await box.check();
  await preview.waitFor();
  await row
    .locator("[data-extension-column]")
    .getByText("Yes · public root", { exact: true })
    .waitFor();
  assert.equal(await row.getAttribute("data-highlight"), "amber");
  await page.screenshot({
    path: resolve(root, "../../../target/ui-check/ca-highlight-preview.png"),
  });
  await page.keyboard.press("Escape");
  await page.setViewportSize({ width: 960, height: 700 });
  await traffic.evaluate((t) => {
    t.sessionScroller.scrollLeft = 0;
  });
  await page.evaluate(() => {
    const s = globalThis.__workspaceFixture;
    s.classificationLimited = true;
    s.emitNative("extensions-changed");
  });
  await cells.getByText("Limited", { exact: true }).first().waitFor();
  assert.match(await cells.first().getAttribute("title"), /work limit/);
  assert.equal(await traffic.evaluate((t) => t.sessionScroller.scrollLeft), 0);
  const retry = traffic.getByRole("button", { name: "Retry P-256 CA" });
  assert.equal(await retry.count(), 0);
  await page.evaluate(() => {
    const s = globalThis.__workspaceFixture;
    s.classificationLimited = false;
    s.classificationFailure = true;
    s.emitNative("extensions-changed");
  });
  await retry.waitFor();
  assert.equal(await cells.first().textContent(), "Unavailable");
  assert.match(await cells.first().getAttribute("title"), /Retry from the column heading/);
  await retry.focus();
  await page.screenshot({ path: resolve(root, "../../../target/ui-check/ca-retry.png") });
  await page.evaluate(() => {
    globalThis.__workspaceFixture.classificationFailure = false;
  });
  await page.keyboard.press("Enter");
  await retry.waitFor({ state: "detached" });
  await cells.getByText("Yes · public root", { exact: true }).first().waitFor();
  assert.ok(await heading.evaluate((el) => el.matches(":focus")));
  await page.screenshot({ path: resolve(root, "../../../target/ui-check/ca-recovered.png") });
  // A transport failure during live capture must preserve the last result,
  // including negative matches, secondary labels and the user's row color.
  await traffic.evaluate((t) => {
    globalThis.__workspaceFixture.classificationFailure = true;
    const ids = t.sessions.map((entry) => entry.id);
    t.classifications.invalidate(ids);
    t.classifications.schedule(ids);
  });
  await retry.waitFor();
  assert.equal(await row.getAttribute("data-highlight"), "amber");
  assert.match(await row.getAttribute("aria-description"), /Yes · public root.*Previous result/);
  assert.match(await multiple.textContent(), /\+2 · Previous/);
  assert.match(await cells.filter({ hasText: "No match" }).first().textContent(), /· Previous/);
  await page.screenshot({ path: resolve(root, "../../../target/ui-check/ca-refresh-failed.png") });
  await page.evaluate(() => {
    const s = globalThis.__workspaceFixture;
    s.classificationFailure = false;
    delete s.finishClassifications;
    s.deferClassifications = true;
  });
  await retry.click();
  await page.waitForFunction(() => !!globalThis.__workspaceFixture.finishClassifications);
  assert.equal(await row.getAttribute("data-highlight"), "amber");
  assert.match(await multiple.textContent(), /\+2 · Previous/);
  await page.evaluate(() => globalThis.__workspaceFixture.finishClassifications());
  await retry.waitFor({ state: "detached" });
  assert.doesNotMatch(await multiple.textContent(), /Previous/);
  assert.ok(await heading.evaluate((el) => el.matches(":focus")));
  const previousZoom = await page.evaluate(() => {
    const previous = document.documentElement.style.zoom;
    document.documentElement.style.zoom = "1.25";
    return previous;
  });
  try {
    await heading.scrollIntoViewIfNeeded();
    await page.screenshot({
      path: resolve(root, "../../../target/ui-check/ca-pinned-zoom.png"),
      animations: "disabled",
    });
    const pinned = await traffic.locator("th[data-pinned]").evaluateAll((nodes) =>
      nodes.map((node) => {
        const { left, right } = node.getBoundingClientRect();
        return { left, right };
      }),
    );
    assert.ok(pinned.length > 1);
    for (const [i, cell] of pinned.entries()) {
      if (i) assert.ok(Math.abs(pinned[i - 1].right - cell.left) <= 1, JSON.stringify(pinned));
    }
  } finally {
    await page.evaluate((zoom) => {
      document.documentElement.style.zoom = zoom;
    }, previousZoom);
  }
  await checkTlsAlgorithms(page, root, traffic, view, tls);
}

async function checkTlsAlgorithms(page, root, traffic, view, tls) {
  const algorithms = tls.trafficColumns.find((c) => c.id === "algorithms"),
    key = tls.id + ":" + algorithms.id;
  const hybrid = "PQC · X25519MLKEM768";
  await page.evaluate(
    ({ key, algorithms, extensionName, hybrid }) => {
      const s = globalThis.__workspaceFixture;
      const defaults = new Set([
        "x25519Mlkem768",
        "x25519",
        "p256",
        "p384",
        "mldsa44",
        "mldsa65",
        "mldsa87",
        "noNewExchange",
        "unknown",
        "notApplicable",
      ]);
      s.extensionColumnChoices.push({
        key,
        observedOnly: algorithms.values
          .filter((item) => !defaults.has(item.algorithm))
          .map((item) => item.value),
        name: algorithms.name,
        extensionName,
        ...algorithms.inputs,
        values: algorithms.values.map((item) => item.value),
      });
      const labels = [
        [hybrid, "PQC · ML-DSA-65"],
        [hybrid],
        ["Classical · X25519"],
        ["Unknown exchange"],
      ];
      s.sessions.forEach((row, i) => {
        s.classificationsById[row.id][key] = labels[i] ?? ["N/A"];
      });
      s.emitNative("extensions-changed");
    },
    { key, algorithms, extensionName: tls.name, hybrid },
  );
  await view.click();
  const menu = traffic.locator(".list-column-settings");
  const check = menu.getByRole("checkbox", { name: "TLS algorithms · TLS certificates" });
  await check.check();
  const heading = traffic.getByRole("button", { name: /Filter TLS algorithms/ });
  await heading.waitFor();
  assert.match(await heading.getAttribute("title"), /post-quantum/);
  const cells = traffic.locator('[data-extension-column="net.transmog.tls:algorithms"]');
  const multiple = cells.filter({ hasText: "+1" }).first();
  await multiple.waitFor();
  assert.match(await multiple.getAttribute("title"), /X25519MLKEM768, PQC · ML-DSA-65/);
  assert.ok(
    await multiple.locator(".cell-value").evaluate((el) => el.scrollWidth <= el.clientWidth),
  );
  const disclosure = menu.locator(
    'summary[aria-label="Highlight rows for TLS algorithms · TLS certificates"]',
  );
  const extraColor = menu.getByRole("combobox", { name: /TLS algorithms.*SLH-DSA/ });
  const highlightChoices = menu.getByRole("combobox", { name: /Highlight TLS algorithms/ });
  const requests = () =>
    page.evaluate(
      (key) =>
        globalThis.__workspaceFixture.extensionFacetRequests?.filter((item) => item.column === key)
          .length ?? 0,
      key,
    );
  assert.equal(await requests(), 0, "Collapsed highlights should not scan the capture");
  await disclosure.focus();
  await page.keyboard.press("Enter");
  await page.waitForFunction(
    (key) =>
      globalThis.__workspaceFixture.extensionFacetRequests?.some((item) => item.column === key),
    key,
  );
  assert.equal(await highlightChoices.count(), 10);
  assert.equal(await extraColor.count(), 0);
  await menu.getByRole("combobox", { name: /TLS algorithms.*ML-DSA-87/ }).waitFor();
  const color = menu.getByRole("combobox", { name: /TLS algorithms.*X25519MLKEM768/ });
  await color.selectOption("violet");
  await color.scrollIntoViewIfNeeded();
  await page.screenshot({
    path: resolve(root, "../../../target/ui-check/tls-algorithm-colors.png"),
    animations: "disabled",
  });
  await page.keyboard.press("Escape");
  await traffic.locator('tr[data-highlight="violet"]').first().waitFor();
  assert.equal(
    await multiple.evaluate((td) => td.closest("tr").getAttribute("data-highlight")),
    "amber",
  );
  await cells.getByText("Classical · X25519", { exact: true }).first().waitFor();
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.screenshot({
    path: resolve(root, "../../../target/ui-check/tls-algorithms.png"),
    animations: "disabled",
  });
  await view.click();
  await menu.getByRole("checkbox", { name: "P-256 CA · TLS certificates" }).uncheck();
  await page.keyboard.press("Escape");
  await traffic.locator('tr[data-highlight="violet"]').nth(1).waitFor();
  await page.setViewportSize({ width: 800, height: 600 });
  const longest = "PQC · X25519Kyber768Draft00";
  await page.evaluate(
    ({ key, longest }) => {
      const s = globalThis.__workspaceFixture;
      s.classificationsById[s.sessions[3].id][key] = [longest, "PQC · SLH-DSA"];
      s.emitNative("extensions-changed");
    },
    { key, longest },
  );
  const draft = cells.filter({ hasText: longest });
  await draft.waitFor();
  await draft.scrollIntoViewIfNeeded();
  assert.match(await draft.getAttribute("title"), /Kyber768Draft00, PQC · SLH-DSA/);
  assert.ok(
    await draft.locator(".cell-value").evaluate((el) => el.scrollWidth <= el.clientWidth),
    "The negotiated group is clipped when a PQC signature is also present",
  );
  await page.screenshot({
    path: resolve(root, "../../../target/ui-check/tls-algorithms-compact.png"),
    animations: "disabled",
  });
  await view.click();
  await disclosure.click();
  await extraColor.selectOption("rose");
  assert.equal(await highlightChoices.count(), 12);
  assert.equal(await menu.getByRole("combobox", { name: /TLS algorithms.*X448/ }).count(), 0);
  await page.keyboard.press("Escape");
  await traffic.locator('tr[data-highlight="rose"]').filter({ hasText: longest }).waitFor();
  await heading.click();
  const picker = traffic.locator("#traffic-filter-picker");
  await picker.getByRole("heading", { name: /Algorithms and outcomes/ }).waitFor();
  const signature = picker.getByRole("checkbox", { name: /SLH-DSA/ });
  await signature.waitFor();
  assert.equal(await picker.getByRole("checkbox", { name: /X448/ }).count(), 0);
  await picker.getByRole("checkbox", { name: /ML-DSA-87/ }).waitFor();
  await page.screenshot({
    path: resolve(root, "../../../target/ui-check/tls-algorithm-filter.png"),
    animations: "disabled",
  });
  await signature.check();
  await picker.getByRole("button", { name: "Apply filter", exact: true }).click();
  await page.waitForFunction(() => document.querySelector("app-shell").traffic.totalMatched === 1);
  assert.ok(await draft.isVisible(), "Filtering must include matches after the first label");
  await page.setViewportSize({ width: 1440, height: 900 });
  // The in-flight result includes both an imported key exchange and signature.
  // Close the disclosure before it arrives, then refresh without either one.
  await page.evaluate(() => {
    globalThis.__workspaceFixture.deferExtensionFacets = true;
  });
  await view.click();
  await disclosure.click();
  await page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseExtensionFacets);
  await page.keyboard.press("Escape");
  await page.evaluate(async (key) => {
    const s = globalThis.__workspaceFixture;
    s.classificationsById[s.sessions[3].id][key] = ["Unknown exchange"];
    await document.querySelector("app-shell").traffic.refreshSessions(undefined, true);
  }, key);
  await page.waitForFunction(() => document.querySelector("app-shell").traffic.totalMatched === 0);
  await view.click();
  await disclosure.click();
  await extraColor.waitFor();
  assert.equal(await extraColor.inputValue(), "rose");
  await page.evaluate(async () => {
    globalThis.__workspaceFixture.releaseExtensionFacets();
    await new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve)));
  });
  assert.equal(await highlightChoices.count(), 11, "A stale result exposed unobserved algorithms");
  await extraColor.selectOption("");
  await page.keyboard.press("Escape");
  await view.click();
  await disclosure.click();
  await color.waitFor();
  assert.equal(await highlightChoices.count(), 10);
  await page.keyboard.press("Escape");
  await heading.click();
  await signature.waitFor();
  await page.waitForFunction(() => !document.querySelector("app-shell").traffic.pickerLoading);
  assert.equal(
    await signature.isChecked(),
    true,
    "A selected zero-count algorithm must stay removable",
  );
  assert.equal(await picker.getByRole("checkbox", { name: /Kyber768Draft00/ }).count(), 0);
  await signature.uncheck();
  await picker.getByRole("checkbox", { name: /X25519MLKEM768/ }).check();
  assert.equal(await picker.getByRole("checkbox", { name: /No match/ }).count(), 0);
  await picker.getByRole("button", { name: "Apply filter", exact: true }).click();
  await page.waitForFunction(() => document.querySelector("app-shell").traffic.totalMatched === 2);
  await traffic
    .locator(".filter-chip")
    .filter({ hasText: "TLS algorithms" })
    .locator(".filter-chip-remove")
    .click();
  await page.waitForFunction(
    () =>
      document.querySelector("app-shell").traffic.totalMatched ===
      globalThis.__workspaceFixture.sessions.length,
  );

  // Replacing the traffic while the editor is open must not steal focus or
  // publish an obsolete response while the next one is still pending.
  const refresh = (labels, defer = false) =>
    page.evaluate(
      async ({ key, labels, defer }) => {
        const s = globalThis.__workspaceFixture;
        s.classificationsById[s.sessions[3].id][key] = labels;
        s.deferExtensionFacets = defer;
        await document.querySelector("app-shell").traffic.refreshSessions(undefined, true);
      },
      { key, labels, defer },
    );
  const release = () => page.evaluate(() => globalThis.__workspaceFixture.releaseExtensionFacets());
  const blocked = () =>
    page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseExtensionFacets);
  const unknown = ["Unknown exchange"];
  const rare = [longest, "PQC · SLH-DSA"];
  const failCounts = (fail) =>
    page.evaluate((fail) => (globalThis.__workspaceFixture.failExtensionFacets = fail), fail);
  await view.click();
  await disclosure.click();
  await color.waitFor();
  await refresh(rare);
  await extraColor.focus();
  const kyberColor = menu.getByRole("combobox", { name: /TLS algorithms.*Kyber768Draft00/ });
  await refresh(unknown);
  await kyberColor.waitFor({ state: "detached" });
  assert.equal(await extraColor.count(), 1, "Live traffic removed the active color control");
  assert.ok(await extraColor.evaluate((el) => el.matches(":focus")));
  await page.keyboard.press("Tab");
  await extraColor.waitFor({ state: "detached" });
  await refresh(rare);
  await kyberColor.waitFor();
  await failCounts(true);
  await refresh(unknown);
  await menu.getByText(/Couldn’t check other algorithms/).waitFor();
  await kyberColor.waitFor({ state: "detached" });
  await failCounts(false);
  await refresh(rare, true);
  await blocked();
  await refresh(unknown, true);
  await release();
  await blocked();
  assert.equal(
    await highlightChoices.count(),
    10,
    "Stale highlight choices appeared during refresh",
  );
  await release();
  await page.keyboard.press("Escape");
  await heading.click();
  await page.waitForFunction(() => !document.querySelector("app-shell").traffic.pickerLoading);
  await refresh(rare);
  await signature.focus();
  await refresh(unknown);
  await picker.getByRole("checkbox", { name: /Kyber768Draft00/ }).waitFor({ state: "detached" });
  assert.ok(await signature.evaluate((el) => el.matches(":focus")));
  await page.keyboard.press("Tab");
  await signature.waitFor({ state: "detached" });
  await refresh(rare);
  await signature.waitFor();
  await failCounts(true);
  await refresh(unknown);
  await picker
    .getByText(/Counts unavailable/)
    .first()
    .waitFor();
  await signature.waitFor({ state: "detached" });
  await failCounts(false);
  await refresh(rare, true);
  await blocked();
  await refresh(unknown, true);
  await release();
  await blocked();
  assert.equal(await signature.count(), 0, "Stale filter choices appeared during refresh");
  await release();
  await page.keyboard.press("Escape");
}
