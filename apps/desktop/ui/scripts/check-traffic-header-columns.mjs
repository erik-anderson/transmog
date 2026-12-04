import assert from "node:assert/strict";
import { resolve } from "node:path";

export async function checkTrafficHeaderColumns(page, root, reload = false) {
  const navigation = page.locator('a[data-view="traffic"]');
  const traffic = page.locator("traffic-workspace");
  const view = traffic.getByRole("button", { name: "View", exact: true });
  const dialog = traffic.getByRole("dialog", { name: "Add header column" });
  const menu = traffic.locator(".header-column-menu:popover-open");
  const add = dialog.getByRole("button", { name: "Add column" });
  const request = traffic.getByRole("button", { name: "Request · x-correlation-id" });
  const response = traffic.getByRole("button", { name: "Response · x-correlation-id" });
  const requestCells = traffic.locator('[data-header-column="request:x-correlation-id"]');
  const repeats = requestCells.locator("[data-repeated]");
  const viewport = page.viewportSize();
  const previous = await page.evaluate(() => {
    const fixture = globalThis.__workspaceFixture;
    const traffic = document.querySelector("app-shell").traffic;
    return {
      sessions: fixture.sessions,
      workspace: fixture.workspace,
      stored: localStorage.getItem("workspace"),
      preferences: traffic.preferences,
    };
  });
  const openAddColumn = async () => {
    await view.click();
    const closed = traffic.locator(".list-column-settings:not([open]) summary");
    if (await closed.count()) await closed.click();
    await traffic.getByRole("button", { name: "Add header column…" }).click();
    await dialog.waitFor();
  };
  try {
    await navigation.click();
    await page.evaluate(async () => {
      const fixture = globalThis.__workspaceFixture;
      const traffic = document.querySelector("app-shell").traffic;
      fixture.sessions = fixture.sessions.slice(0, 3).map((row, index) => ({
        ...row,
        headerFixture: {
          "request:x-correlation-id": [index < 2 ? "Case-ID" : "another"],
          "response:x-correlation-id": ["Response evidence"],
        },
      }));
      await traffic.refreshSessions(undefined, true);
    });
    await page.setViewportSize({ width: 800, height: 600 });
    await openAddColumn();
    const name = dialog.getByLabel("Header name");
    assert.equal(await name.evaluate((input) => input.matches(":focus")), true);
    await page.screenshot({
      path: resolve(root, "../../../target/ui-check/header-column-add.png"),
    });
    await name.fill("X-Correlation-ID");
    await add.click();
    await request.waitFor();
    await traffic.locator('[data-header-key="request:x-correlation-id"]:focus').waitFor();

    await openAddColumn();
    await name.fill("X-Correlation-ID");
    await add.click();
    assert.match(await name.evaluate((input) => input.validationMessage), /already has a column/);
    await dialog.getByLabel("From").selectOption("response");
    await add.click();
    await response.waitFor();
    await traffic
      .locator('[data-header-column="response:x-correlation-id"]')
      .getByText("Response evidence", { exact: true })
      .first()
      .waitFor();

    await request.click();
    await menu.getByRole("button", { name: "Highlight repeated values" }).click();
    await repeats.nth(1).waitFor();
    assert.equal(await repeats.count(), 2);
    assert.equal(await repeats.getByRole("img", { name: "Repeated value" }).count(), 2);
    await request.click();
    const search = menu.getByRole("searchbox", { name: "Search values" });
    assert.equal(await search.evaluate((input) => input.matches(":focus")), true);
    assert.equal(
      await menu
        .getByRole("button", { name: "Highlight repeated values" })
        .getAttribute("aria-pressed"),
      "true",
    );
    await page.screenshot({
      path: resolve(root, "../../../target/ui-check/header-column-menu.png"),
    });
    await page.keyboard.press("Escape");
    await menu.waitFor({ state: "hidden" });
    assert.equal(await request.evaluate((button) => button.matches(":focus")), true);
    await page.setViewportSize({ width: 1440, height: 900 });
    await request.scrollIntoViewIfNeeded();
    await page.screenshot({
      path: resolve(root, "../../../target/ui-check/header-column-repeated-values.png"),
    });
    await page.evaluate(async () => {
      globalThis.__workspaceFixture.headerHighlightLimit = 2;
      await document.querySelector("app-shell").traffic.refreshSessions(undefined, true);
    });
    const limit = traffic.getByText(/Narrow the list to highlight repeated header values/);
    await limit.waitFor();
    assert.equal(await repeats.count(), 0);
    assert.equal(await requestCells.getByText("another", { exact: true }).count(), 1);
    await request.press("Enter");
    await search.fill("CASE\tid");
    await search.press("Enter");
    assert.match(await search.evaluate((input) => input.validationMessage), /without tabs/);
    await search.fill("CASE-id");
    await search.press("Enter");
    const edit = traffic.getByRole("button", { name: "Edit header search" });
    await edit.waitFor();
    await requestCells.getByText("another", { exact: true }).waitFor({ state: "hidden" });
    await limit.waitFor({ state: "hidden" });
    await repeats.nth(1).waitFor();
    const firstUrl = await page.evaluate(() => {
      const fixture = globalThis.__workspaceFixture;
      fixture.deferredHeaderSearch = "too-broad";
      return fixture.sessions[0].url;
    });
    await edit.click();
    await search.fill("too-broad");
    await search.press("Enter");
    await page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseHeaderSearch);
    await traffic.getByText(/Searching header values/).waitFor();
    const trafficFilter = traffic.getByRole("searchbox", { name: "Filter or search traffic" });
    await trafficFilter.fill(firstUrl);
    await page.waitForFunction(
      (url) => document.querySelector("app-shell").traffic.trafficQuery().search === url,
      firstUrl,
    );
    await page.evaluate(() => {
      const fixture = globalThis.__workspaceFixture;
      fixture.failedHeaderSearch = "too-broad";
      fixture.releaseHeaderSearch();
      delete fixture.releaseHeaderSearch;
    });
    await traffic.getByText(/Fixture header search reached its limit/).waitFor();
    assert.match(await edit.textContent(), /CASE-id/);
    assert.equal(await requestCells.getByText("another", { exact: true }).count(), 0);
    assert.equal(
      await page.evaluate(
        () =>
          document.querySelector("app-shell").traffic.filteredCaptureScope().query.headerSearch
            .value,
      ),
      "CASE-id",
    );
    await traffic.locator('.traffic-table[aria-rowcount="2"]').waitFor();
    await page.evaluate(() => delete globalThis.__workspaceFixture.failedHeaderSearch);
    await trafficFilter.fill("");
    await repeats.nth(1).waitFor();
    await page.evaluate(() => {
      globalThis.__workspaceFixture.deferredHeaderSearch = "another";
    });
    await edit.click();
    await search.fill("another");
    await search.press("Enter");
    await page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseHeaderSearch);
    assert.match(await edit.textContent(), /CASE-id/);
    await edit.click();
    await search.fill("Case-ID");
    await search.press("Enter");
    await page.evaluate(() => globalThis.__workspaceFixture.releaseHeaderSearch());
    await traffic.getByText(/contains “Case-ID”/).waitFor();
    assert.equal(await requestCells.getByText("another", { exact: true }).count(), 0);
    await page.evaluate(() => delete globalThis.__workspaceFixture.headerHighlightLimit);
    assert.equal(
      await page.evaluate(() => {
        const fixture = globalThis.__workspaceFixture;
        return document.querySelector("app-shell").traffic.revealSession(fixture.sessions[2].id);
      }),
      true,
    );
    await edit.waitFor({ state: "hidden" });
    await requestCells.getByText("another", { exact: true }).waitFor();
    await repeats.nth(1).waitFor();
    await request.click();
    await search.fill("CASE-id");
    await search.press("Enter");
    await edit.waitFor();
    await edit.click();
    assert.equal(await search.inputValue(), "CASE-id");
    await menu.getByRole("button", { name: "Clear search" }).click();
    await requestCells.getByText("another", { exact: true }).waitFor();

    await page.waitForFunction(() => {
      const columns = JSON.parse(localStorage.getItem("workspace") ?? "{}").headerColumns;
      return columns?.length === 2;
    });
    const saved = await page.evaluate(() => localStorage.getItem("workspace"));
    assert.deepEqual(JSON.parse(saved).headerColumns, [
      { name: "x-correlation-id", side: "request" },
      { name: "x-correlation-id", side: "response" },
    ]);
    assert.equal(saved.includes("CASE-id"), false);
    assert.equal(saved.includes("Response evidence"), false);
    await page.locator('a[data-view="settings"]').click();
    await page.evaluate(() => {
      const shell = document.querySelector("app-shell");
      const column = { name: "x-while-away", side: "request" };
      shell.traffic.preferences = {
        ...shell.traffic.preferences,
        headerColumns: [...shell.traffic.preferences.headerColumns, column],
      };
      globalThis.__workspaceFixture.sessions[0].headerFixture["request:x-while-away"] = [
        "Updated layout",
      ];
    });
    await navigation.click();
    await traffic
      .locator('[data-header-column="request:x-while-away"]')
      .getByText("Updated layout", { exact: true })
      .waitFor();
    await page.evaluate(() => {
      const shell = document.querySelector("app-shell");
      shell.traffic.preferences = { ...shell.workspace };
    });
    if (reload) {
      await page.reload();
      await navigation.click();
      await request.waitFor();
      await response.waitFor();
      assert.equal(await edit.count(), 0);
    }
    await request.click({ button: "right" });
    await menu.getByRole("button", { name: "Remove column" }).click();
    await request.waitFor({ state: "hidden" });
    await response.waitFor();
    await page.waitForFunction(
      () => JSON.parse(localStorage.getItem("workspace") ?? "{}").headerColumns?.length === 1,
    );
    assert.equal(await view.evaluate((button) => button.matches(":focus")), true);
  } finally {
    await page.setViewportSize(viewport);
    await page.evaluate(async (saved) => {
      const fixture = globalThis.__workspaceFixture;
      const traffic = document.querySelector("app-shell").traffic;
      delete fixture.headerHighlightLimit;
      delete fixture.failedHeaderSearch;
      fixture.releaseHeaderSearch?.();
      delete fixture.releaseHeaderSearch;
      delete fixture.deferredHeaderSearch;
      fixture.sessions = saved.sessions;
      fixture.workspace = saved.workspace;
      if (saved.stored === null) localStorage.removeItem("workspace");
      else localStorage.setItem("workspace", saved.stored);
      traffic.preferences = saved.preferences;
      await traffic.refreshSessions(undefined, true);
    }, previous);
  }
}
