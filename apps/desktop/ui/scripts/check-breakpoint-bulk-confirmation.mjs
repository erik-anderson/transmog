import assert from "node:assert/strict";

async function loadQueue(page, ids, viewport) {
  await page.setViewportSize(viewport);
  await page.goto("https://workspace.test/");
  await page.waitForFunction(() => document.querySelector("app-shell")?.traffic?.queryLoaded);
  await page.evaluate(async (ids) => {
    const state = globalThis.__workspaceFixture;
    state.lifecycle = "running";
    state.breakpointDecisions = [];
    state.breakpointOutcomes = [];
    state.paused = ids.map((id) => ({
      exchangeId: id.toString(16).padStart(32, "0"),
      decisionId: id,
      method: "POST",
      scheme: "https",
      host: "api.example.test",
      port: 443,
      pathAndQuery: `/checkout/${id}`,
      phase: "response-head",
      status: 503,
      caller: "checkout.exe",
      expiresAtUnixMs: Date.now() + 120000,
      matchedRules: [],
    }));
    await document.querySelector("app-shell").refreshStatus();
  }, ids);
  await page.locator('a[data-view="breakpoints"]').click();
  const workspace = page.locator("breakpoint-workspace");
  await queuedRow(workspace, ids[0]).waitFor({ state: "visible" });
  return workspace;
}

function queuedRow(workspace, id) {
  return workspace.locator(`[data-decision-id="${id}"]`);
}

async function editDraft(workspace, id) {
  await queuedRow(workspace, id).click();
  await workspace.evaluate((element) => element.$whenRendered());
  const editor = workspace.locator("paused-exchange");
  await editor.getByRole("textbox", { name: "Header value 1", exact: true }).fill(`draft-${id}`);
  await editor
    .getByRole("button", { name: "Send edited response", exact: true })
    .waitFor({ state: "visible" });
}

async function changeQueue(page, ended, arrival) {
  await page.evaluate(
    ({ ended, arrival }) => {
      const state = globalThis.__workspaceFixture;
      state.paused.push({
        ...state.paused[0],
        decisionId: arrival,
        exchangeId: arrival.toString(16).padStart(32, "0"),
        pathAndQuery: `/incoming/${arrival}`,
        expiresAtUnixMs: Date.now() + 120000,
      });
      for (const [id, kind] of ended) {
        const index = state.paused.findIndex((item) => item.decisionId === id);
        const [item] = state.paused.splice(index, 1);
        if (kind) {
          state.breakpointOutcomes.push({
            controllerId: "desktop-test",
            decisionId: item.decisionId,
            exchangeId: item.exchangeId,
            phase: item.phase,
            kind,
          });
        }
      }
    },
    { ended, arrival },
  );
}

export async function checkBreakpointBulkConfirmation(page) {
  const originalViewport = page.viewportSize();
  try {
    const wide = await loadQueue(page, [11, 12, 13], { width: 1440, height: 900 });
    await editDraft(wide, 11);
    await editDraft(wide, 12);
    await queuedRow(wide, 11).click();
    await queuedRow(wide, 13).click({ modifiers: ["Shift"] });
    const opener = wide.getByRole("button", {
      name: "Discard 2 drafts and continue all 3",
      exact: true,
    });
    await opener.click();

    const dialog = wide.getByRole("dialog");
    const fullSelection = dialog.getByRole("heading", {
      name: "Continue 3 exchanges?",
      exact: true,
    });
    await fullSelection.waitFor();
    await page.keyboard.press("Escape");
    await dialog.waitFor({ state: "hidden" });
    await opener.and(wide.locator("button:focus")).waitFor();
    await page.keyboard.press("Enter");
    await fullSelection.waitFor();
    await dialog
      .getByRole("button", { name: "Discard 2 drafts and continue", exact: true })
      .focus();
    await changeQueue(
      page,
      [
        [11, "timed-out"],
        [13, "continued"],
      ],
      14,
    );
    await dialog.getByRole("heading", { name: "Continue 1 exchange?", exact: true }).waitFor();
    await dialog.getByText(/1 exchange expired\. 1 exchange already continued\./).waitFor();
    const confirm = dialog.getByRole("button", {
      name: "Discard 1 draft and continue",
      exact: true,
    });
    await confirm.waitFor();
    assert.equal(await confirm.evaluate((button) => button.matches(":focus")), true);
    await page.keyboard.press("Enter");
    await dialog.waitFor({ state: "hidden" });
    await wide
      .getByText("Continued 1 exchange with the original messages.", { exact: true })
      .waitFor();
    const submitted = await page.evaluate(() => globalThis.__workspaceFixture.breakpointDecisions);
    assert.deepEqual(
      submitted.map(({ correlations }) => correlations.map(({ decisionId }) => decisionId)),
      [[12]],
    );
    await queuedRow(wide, 14).waitFor({ state: "visible" });

    await editDraft(wide, 14);
    await changeQueue(page, [], 15);
    await queuedRow(wide, 15).waitFor({ state: "visible" });
    await queuedRow(wide, 14).focus();
    await page.keyboard.press("Control+Shift+ArrowDown");
    const continueClean = wide.getByRole("button", { name: "Continue 1 unedited", exact: true });
    await continueClean.focus();
    await page.keyboard.press("Enter");
    await queuedRow(wide, 15).waitFor({ state: "hidden" });
    await queuedRow(wide, 14).and(wide.locator("tr:focus")).waitFor();
    assert.equal(
      await wide.getByRole("textbox", { name: "Header value 1", exact: true }).inputValue(),
      "draft-14",
    );
    await changeQueue(page, [], 16);
    await queuedRow(wide, 16).waitFor({ state: "visible" });
    await page.keyboard.press("Control+Shift+ArrowDown");
    const expiringAction = wide.getByRole("button", {
      name: "Discard 1 draft and continue all 2",
      exact: true,
    });
    await expiringAction.focus();
    await changeQueue(page, [[16, "timed-out"]], 17);
    await expiringAction.waitFor({ state: "hidden" });
    await queuedRow(wide, 14).and(wide.locator("tr:focus")).waitFor();

    const compact = await loadQueue(page, [21, 22], { width: 800, height: 600 });
    await editDraft(compact, 21);
    await compact.getByRole("button", { name: "Back to paused traffic", exact: true }).click();
    await queuedRow(compact, 22).click({ modifiers: ["Control"] });
    await compact
      .getByRole("button", { name: "Discard 1 draft and continue all 2", exact: true })
      .click();
    const ending = compact.getByRole("dialog");
    await ending.getByRole("heading", { name: "Continue 2 exchanges?", exact: true }).waitFor();
    await ending.getByRole("button", { name: "Discard 1 draft and continue", exact: true }).focus();
    await changeQueue(
      page,
      [
        [21, "timed-out"],
        [22, null],
      ],
      23,
    );
    await ending
      .getByRole("heading", { name: "No selected exchanges are still paused", exact: true })
      .waitFor();
    await ending.getByText(/1 exchange expired\. 1 exchange is no longer paused\./).waitFor();
    assert.deepEqual(await ending.getByRole("button").allTextContents(), ["Close"]);
    const close = ending.getByRole("button", { name: "Close", exact: true });
    await close.and(ending.locator("button:focus")).waitFor();
    await page.keyboard.press("Enter");
    await ending.waitFor({ state: "hidden" });
    await compact.locator(".paused-queue:focus").waitFor();
    await queuedRow(compact, 23).waitFor({ state: "visible" });
    assert.deepEqual(
      await page.evaluate(() => globalThis.__workspaceFixture.breakpointDecisions),
      [],
    );
  } finally {
    if (originalViewport) await page.setViewportSize(originalViewport);
  }
}
