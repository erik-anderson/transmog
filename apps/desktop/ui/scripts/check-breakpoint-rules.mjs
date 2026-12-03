import assert from "node:assert/strict";

export async function checkBreakpointRules(page) {
  await page.goto("https://workspace.test/");
  await page.waitForFunction(() => document.querySelector("app-shell")?.traffic?.queryLoaded);
  await page.evaluate(() => {
    const { traffic } = document.querySelector("app-shell");
    traffic.filters = [
      { column: "duration", operator: "minimum", value: "100", label: "At least 100 ms" },
    ];
    traffic.filterGroups = [
      {
        dimension: "host",
        selectionMode: "both",
        values: [{ kind: "text", value: "www.example.test" }],
        savedValues: [{ kind: "host-subdomains", value: "example.test" }],
      },
      {
        dimension: "status",
        selectionMode: "either",
        values: [{ kind: "status-family", value: 5 }, { kind: "unavailable" }],
        savedValues: [{ kind: "number", value: "429" }],
      },
      {
        dimension: "method",
        values: [{ kind: "text", value: "get" }],
      },
      {
        dimension: "content-type",
        values: [{ kind: "text", value: "application/json" }],
      },
    ];
    traffic.refreshChips();
    const state = globalThis.__workspaceFixture;
    const first = state.sessions.find((row) => row.id === "first");
    first.method = "PUT";
    first.clientMethod = "GET";
    state.breakpointBook = { revision: 0, rules: [], timeoutMs: 120000 };
    state.rulePreviewCalls = [];
    const invoke = window.__TAURI_INTERNALS__.invoke;
    window.__TAURI_INTERNALS__.invoke = async (command, args) => {
      if (command === "breakpoint_running_processes") {
        state.processCalls = (state.processCalls ?? 0) + 1;
        if (state.processCalls === 1) {
          throw new Error("Running processes are unavailable");
        }
        return [
          { name: "test-browser.exe", pid: 38, instance: "38:300" },
          { name: "test-browser.exe", pid: 87, instance: "87:500" },
        ];
      }
      if (command === "preview_breakpoint_rule") {
        state.rulePreviewCalls.push(structuredClone(args.rule));
        if (state.delayRulePreview) {
          state.delayRulePreview = false;
          await new Promise((done) => {
            state.releaseRulePreview = done;
          });
          return {
            matched: 99,
            unavailable: 10,
            examples: [{ method: "GET", url: "https://stale.test/" }],
          };
        }
        return {
          matched: 2,
          unavailable: 1,
          examples: [{ method: "POST", url: "https://www.example.test/checkout" }],
        };
      }
      if (command === "save_breakpoint_rules" && state.failRuleSave) {
        state.failRuleSave = false;
        throw new Error("Rule storage unavailable");
      }
      if (command === "save_breakpoint_rules" && state.delayPauseLimitSave) {
        state.delayPauseLimitSave = false;
        await new Promise((done) => {
          state.releasePauseLimitSave = done;
        });
      }
      if (command === "breakpoint_status") {
        const status = {
          ...(await invoke(command, args)),
          spentRuleIds: state.spentBreakpointRules ?? [],
        };
        if (state.delayBreakpointStatus) {
          state.delayBreakpointStatus = false;
          await new Promise((done) => {
            state.releaseBreakpointStatus = done;
          });
        }
        return status;
      }
      if (command === "rearm_breakpoint_rule") {
        if (args.expectedRevision !== state.breakpointBook.revision) {
          throw new Error("The breakpoint rule cannot be rearmed");
        }
        state.spentBreakpointRules = state.spentBreakpointRules.filter((id) => id !== args.id);
        return { controllerId: "desktop-test", ruleRevision: state.breakpointBook.revision + 1 };
      }
      return invoke(command, args);
    };
  });
  await page.getByRole("button", { name: /^Filters/ }).click();
  await page.getByRole("button", { name: "Break on this filter…", exact: true }).click();
  const controls = page.locator("breakpoint-rules");
  const dialog = controls.getByRole("dialog");
  await dialog.waitFor({ state: "visible" });
  await dialog.getByText("Saving a new rule enables it.", { exact: true }).waitFor();
  assert.equal(await dialog.getByLabel("Pause on").inputValue(), "response");
  const save = dialog.getByRole("button", { name: "Save rule", exact: true });
  assert.equal(await save.isDisabled(), true);
  await dialog.getByText(/at least 100/i).waitFor({ state: "visible" });
  await dialog.getByText(/status is unavailable/i).waitFor({ state: "visible" });
  await dialog
    .getByText(
      "Matching and preview use the client’s original method. Traffic can show an edited method.",
      { exact: true },
    )
    .waitFor({ state: "visible" });
  assert.equal(await dialog.getByLabel("Method value").inputValue(), "get");
  await dialog
    .getByText(
      "Matching and preview use the status before response edits. Traffic can show an edited status.",
      { exact: true },
    )
    .first()
    .waitFor({ state: "visible" });
  await dialog
    .getByText(
      "Matching and preview use the content type before response edits. Traffic can show an edited content type.",
      { exact: true },
    )
    .waitFor({ state: "visible" });
  const blocked = dialog.getByRole("button", { name: "Remove Traffic condition" });
  await blocked.first().click();
  assert.equal(await save.isDisabled(), true, "A missing value must still block activation");
  await blocked.first().click();
  const root = dialog.locator(".breakpoint-condition-group").first();
  await root.getByRole("button", { name: "Add condition", exact: true }).last().click();
  const search = root.getByRole("searchbox", { name: "Search conditions", exact: true });
  assert.equal(await search.evaluate((element) => element.matches(":focus")), true);
  await search.fill("response header");
  await search.press("Enter");
  const header = dialog.locator(".breakpoint-condition").filter({ hasText: "Response header" });
  await header.getByLabel("Response header name").fill("x-diagnostic");
  await header.getByLabel("Response header comparison").selectOption("wildcard");
  await header.getByLabel("Response header value").fill("internal-*");
  await header.getByRole("checkbox", { name: "Exclude matches" }).check();
  await dialog.getByLabel("Pause on").selectOption("both");
  await header
    .getByText("Choose a response stop to use this condition.")
    .waitFor({ state: "visible" });
  assert.equal(await save.isDisabled(), true);
  await dialog.getByLabel("Pause on").selectOption("response");

  await page.evaluate(() => {
    globalThis.__workspaceFixture.delayRulePreview = true;
  });
  const preview = dialog.getByRole("button", { name: "Preview matches" });
  await preview.click();
  await page.waitForFunction(() => Boolean(globalThis.__workspaceFixture.releaseRulePreview));
  await header.getByLabel("Response header value").fill("internal-final-*");
  await preview.click();
  await dialog
    .getByText("2 matching retained exchanges · 1 could not be evaluated")
    .waitFor({ state: "visible" });
  await page.evaluate(() => globalThis.__workspaceFixture.releaseRulePreview());
  await page.waitForFunction(() => globalThis.__workspaceFixture.rulePreviewCalls.length === 2);
  assert.equal(await dialog.getByText(/stale\.test/).count(), 0);

  await page.evaluate(() => {
    globalThis.__workspaceFixture.failRuleSave = true;
  });
  await save.click();
  await dialog
    .getByRole("alert")
    .getByText("Rule storage unavailable")
    .waitFor({ state: "visible" });
  assert.equal(await header.getByLabel("Response header value").inputValue(), "internal-final-*");
  assert.equal(
    await page.evaluate(() => globalThis.__workspaceFixture.breakpointBook.rules.length),
    0,
  );
  await save.click();
  await dialog.waitFor({ state: "hidden" });
  const saved = await page.evaluate(() => globalThis.__workspaceFixture.breakpointBook.rules[0]);
  assert.equal(saved.direction, "response");
  assert.deepEqual(saved.filter, {
    mode: "all",
    conditions: [
      {
        field: "response-header",
        op: "wildcard",
        name: "x-diagnostic",
        value: "internal-final-*",
        negate: true,
      },
    ],
    groups: [
      {
        mode: "any",
        conditions: [{ field: "host", op: "is", value: "www.example.test" }],
        groups: [],
      },
      {
        mode: "any",
        conditions: [{ field: "host-subdomains", op: "is", value: "example.test" }],
        groups: [],
      },
      {
        mode: "any",
        conditions: [
          { field: "status-class", op: "is", value: "5xx" },
          { field: "status", op: "is", value: "429" },
        ],
        groups: [],
      },
      {
        mode: "any",
        conditions: [{ field: "method", op: "is", value: "get" }],
        groups: [],
      },
      {
        mode: "any",
        conditions: [{ field: "response-content-type", op: "is", value: "application/json" }],
        groups: [],
      },
    ],
  });

  await controls.getByText("Breakpoint rules (1)", { exact: true }).click();
  const pauseLimit = controls.getByRole("spinbutton", { name: "Pause limit (seconds)" });
  const savePauseLimit = controls.getByRole("button", { name: "Save pause limit" });
  await pauseLimit.fill("1.0005");
  await savePauseLimit.click();
  assert.equal(await pauseLimit.evaluate((input) => input.validity.stepMismatch), true);
  assert.equal(
    await page.evaluate(() => globalThis.__workspaceFixture.breakpointBook.timeoutMs),
    120000,
  );
  await pauseLimit.fill("1.001");
  await savePauseLimit.click();
  await page.waitForFunction(() => {
    const rules = document.querySelector("app-shell")?.breakpoints?.ruleControls;
    return globalThis.__workspaceFixture.breakpointBook.timeoutMs === 1001 && !rules?.rulesBusy;
  });
  assert.equal(await savePauseLimit.isDisabled(), true);
  await page.evaluate(() => (globalThis.__workspaceFixture.delayPauseLimitSave = true));
  await pauseLimit.fill("60");
  await savePauseLimit.click();
  await page.waitForFunction(() => globalThis.__workspaceFixture.releasePauseLimitSave);
  await pauseLimit.fill("1.001");
  await page.evaluate(() => globalThis.__workspaceFixture.releasePauseLimitSave());
  await page.waitForFunction(() => {
    const rules = document.querySelector("app-shell")?.breakpoints?.ruleControls;
    return globalThis.__workspaceFixture.breakpointBook.timeoutMs === 60000 && !rules?.rulesBusy;
  });
  assert.equal(await pauseLimit.inputValue(), "1.001");
  assert.equal(await savePauseLimit.isDisabled(), false);
  await savePauseLimit.click();
  await page.waitForFunction(() => {
    const rules = document.querySelector("app-shell")?.breakpoints?.ruleControls;
    return globalThis.__workspaceFixture.breakpointBook.timeoutMs === 1001 && !rules?.rulesBusy;
  });
  assert.equal(await savePauseLimit.isDisabled(), true);
  await controls.getByRole("button", { name: "Disable Traffic filter", exact: true }).click();
  const edit = controls.getByRole("button", {
    name: "Edit breakpoint rule Traffic filter",
    exact: true,
  });
  await controls
    .getByRole("button", { name: "Enable Traffic filter", exact: true })
    .waitFor({ state: "visible" });
  await edit.click();
  await dialog.getByLabel("Rule name").fill("Revised Traffic filter");
  await save.click();
  await dialog.waitFor({ state: "hidden" });
  assert.equal(
    await page.evaluate(() => globalThis.__workspaceFixture.breakpointBook.rules[0].enabled),
    false,
  );
  assert.equal(await edit.count(), 0);
  const revised = controls.getByRole("button", {
    name: "Edit breakpoint rule Revised Traffic filter",
    exact: true,
  });
  assert.equal(
    await revised.evaluate((element) => element.matches(":focus")),
    true,
    "Saving restores focus to the same rule",
  );
  await revised.click();
  await dialog.getByLabel("Rule name").fill("Unsaved rename");
  await page.keyboard.press("Escape");
  await dialog.getByRole("button", { name: "Discard changes", exact: true }).click();
  await dialog.waitFor({ state: "hidden" });
  assert.equal(
    await page.evaluate(() => globalThis.__workspaceFixture.breakpointBook.rules[0].name),
    "Revised Traffic filter",
  );

  await page.locator('a[data-view="traffic"]').click();
  await page.getByRole("button", { name: "Clear filters", exact: true }).click();
  const row = page.locator('tr[data-session-id="first"]');
  await row.getByText("PUT", { exact: true }).waitFor();
  await row.click({ button: "right" });
  await page.getByRole("button", { name: "Break on this request…", exact: true }).click();
  await dialog.waitFor({ state: "visible" });
  assert.equal(await dialog.getByLabel("Method value").inputValue(), "GET");
  assert.equal(await dialog.getByLabel("Full URL value").inputValue(), "http://example.test/first");
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.releaseRulePreview = null;
    state.delayRulePreview = true;
  });
  await preview.click();
  await page.waitForFunction(() => Boolean(globalThis.__workspaceFixture.releaseRulePreview));
  await page.keyboard.press("Escape");
  await dialog.waitFor({ state: "hidden" });

  await page.locator('a[data-view="traffic"]').click();
  await row.click({ button: "right" });
  await page.getByRole("button", { name: "Break on traffic from this app…", exact: true }).click();
  await dialog.waitFor({ state: "visible" });
  await page.evaluate(() => globalThis.__workspaceFixture.releaseRulePreview());
  assert.equal(await dialog.getByText(/stale\.test/).count(), 0);
  const localAppValues = dialog.getByLabel("Local app value", { exact: true });
  assert.equal(await localAppValues.inputValue(), "Fixture");
  await dialog
    .locator(".breakpoint-condition-group[data-nested]")
    .getByRole("button", { name: "Add condition", exact: true })
    .click();
  const appConditionSearch = dialog.getByRole("searchbox", { name: "Search conditions" });
  for (const term of ["app", "application", "executable"]) {
    await appConditionSearch.fill(term);
    await dialog.getByRole("button", { name: "Local app", exact: true }).waitFor();
  }
  assert.equal(await dialog.getByRole("button", { name: "Running process instance" }).count(), 0);
  await dialog.getByRole("button", { name: "Close", exact: true }).click();
  await dialog.getByRole("button", { name: "Add helper app", exact: true }).click();
  assert.equal(await localAppValues.count(), 2);
  await localAppValues.last().fill("Fixture helper.exe");
  await preview.click();
  await dialog
    .getByText("2 matching retained exchanges · 1 could not be evaluated")
    .waitFor({ state: "visible" });
  const appAlternatives = {
    mode: "any",
    conditions: [
      { field: "executable", op: "is", value: "Fixture" },
      { field: "executable", op: "is", value: "Fixture helper.exe" },
    ],
    groups: [],
  };
  assert.deepEqual(
    await page.evaluate(
      () => globalThis.__workspaceFixture.rulePreviewCalls.at(-1).filter.groups[0],
    ),
    appAlternatives,
  );
  await save.click();
  await dialog.waitFor({ state: "hidden" });
  assert.deepEqual(
    await page.evaluate(
      () => globalThis.__workspaceFixture.breakpointBook.rules.at(-1).filter.groups[0],
    ),
    appAlternatives,
  );
  await controls.getByRole("button", { name: "Edit breakpoint rule Fixture", exact: true }).click();
  assert.equal(await localAppValues.first().inputValue(), "Fixture");
  assert.equal(await localAppValues.last().inputValue(), "Fixture helper.exe");
  await dialog.getByText(/local app is Fixture/u).waitFor({ state: "visible" });
  await dialog.getByRole("button", { name: "Remove rule…", exact: true }).click();
  await dialog.getByRole("button", { name: "Remove rule", exact: true }).click();
  await dialog.waitFor({ state: "hidden" });

  await page.locator('a[data-view="traffic"]').click();
  await page.evaluate(() => {
    const source = globalThis.__workspaceFixture.sessions[0];
    globalThis.__workspaceFixture.paused = [
      {
        exchangeId: source.id,
        decisionId: 42,
        phase: "request-head",
        method: source.method,
        scheme: "https",
        host: source.host,
        port: 443,
        pathAndQuery: source.path,
        expiresAtUnixMs: Date.now() + 120000,
        matchedRules: [],
      },
    ];
  });
  await row.locator(".traffic-paused-marker").click();
  await page
    .locator('a[data-view="breakpoints"][aria-current="page"]')
    .waitFor({ state: "visible" });
  const paused = page.locator('breakpoint-workspace [data-decision-id="42"]');
  await paused.waitFor({ state: "visible" });
  await revised.click();
  await dialog.getByRole("button", { name: "Remove rule…", exact: true }).click();
  await dialog.getByRole("button", { name: "Keep rule", exact: true }).click();
  assert.equal(
    await page.evaluate(() => globalThis.__workspaceFixture.breakpointBook.rules.length),
    1,
  );
  await dialog.getByRole("button", { name: "Remove rule…", exact: true }).click();
  await dialog.getByRole("button", { name: "Remove rule", exact: true }).click();
  await dialog.waitFor({ state: "hidden" });
  await paused.waitFor({ state: "visible" });
  assert.equal(
    await page.evaluate(() => globalThis.__workspaceFixture.breakpointBook.rules.length),
    0,
  );
  assert.equal(
    await page.evaluate(() => globalThis.__workspaceFixture.breakpointDecisions?.length ?? 0),
    0,
  );

  await controls.getByRole("button", { name: "New breakpoint rule…", exact: true }).click();
  await dialog.getByLabel("Rule name").fill("One browser process");
  assert.equal(await page.evaluate(() => globalThis.__workspaceFixture.processCalls ?? 0), 0);
  await dialog.getByRole("button", { name: "Add condition", exact: true }).click();
  const conditionSearch = dialog.getByRole("searchbox", { name: "Search conditions" });
  await conditionSearch.fill("running process");
  await conditionSearch.press("Enter");
  await dialog.getByText("Running processes are unavailable", { exact: true }).waitFor();
  assert.equal(await save.isDisabled(), true);
  await dialog.getByRole("button", { name: "Refresh", exact: true }).click();
  await dialog.getByRole("button", { name: "test-browser.exe · PID 87", exact: true }).waitFor();
  const processSearch = dialog.getByRole("searchbox", { name: "Search running processes" });
  await processSearch.fill("87");
  await processSearch.press("Enter");
  await dialog
    .getByText("test-browser.exe · PID 87", { exact: true })
    .waitFor({ state: "visible" });
  assert.equal(await dialog.getByText("87:500", { exact: true }).count(), 0);
  await save.click();
  await dialog.waitFor({ state: "hidden" });
  assert.deepEqual(
    await page.evaluate(
      () => globalThis.__workspaceFixture.breakpointBook.rules[0].filter.conditions,
    ),
    [{ field: "process-instance", op: "is", value: "87:500" }],
  );

  await controls.getByRole("button", { name: "New breakpoint rule…", exact: true }).click();
  await dialog.getByLabel("Rule name").fill("Every request");
  await dialog.getByLabel("How often").selectOption("every");
  await dialog.getByLabel("Scope").selectOption("all");
  await save.click();
  await dialog.waitFor({ state: "hidden" });
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.spentBreakpointRules = [state.breakpointBook.rules[0].id];
  });
  const rearm = controls.getByRole("button", {
    name: "Pause on next match for One browser process",
  });
  await rearm.waitFor();
  assert.equal(await rearm.isEnabled(), true);

  const stop = controls.getByRole("button", { name: "Stop pausing new traffic" });
  const resume = controls.getByRole("button", { name: "Resume pausing new traffic" });
  await page.evaluate(async () => {
    const workspace = document.querySelector("app-shell").breakpoints;
    await workspace.refreshBreakpoints();
    const state = globalThis.__workspaceFixture;
    state.delayBreakpointStatus = true;
    state.delayedBreakpointStatus = workspace.refreshBreakpoints();
  });
  await page.waitForFunction(() => Boolean(globalThis.__workspaceFixture.releaseBreakpointStatus));
  await stop.click();
  await resume.waitFor();
  await page.evaluate(async () => {
    const state = globalThis.__workspaceFixture;
    state.releaseBreakpointStatus();
    await state.delayedBreakpointStatus;
    await document.querySelector("app-shell").breakpoints.$whenRendered();
  });
  assert.equal(await resume.isEnabled(), true, "A stale refresh must leave Resume ready");
  await resume.click();
  await stop.waitFor();
  assert.equal(await page.evaluate(() => globalThis.__workspaceFixture.breakpointAccepting), true);

  await stop.click();
  await resume.waitFor();
  assert.equal(await rearm.isDisabled(), true);
  await controls.getByText("Next match used · pausing stopped", { exact: true }).waitFor();
  await controls.getByText("Pausing stopped", { exact: true }).waitFor();
  await paused.waitFor({ state: "visible" });

  await page.locator('a[data-view="traffic"]').click();
  await row.click({ button: "right" });
  await page.getByRole("button", { name: "Break on this request…", exact: true }).click();
  await dialog
    .getByText(
      "This rule will be saved as enabled. Choose Resume pausing new traffic after saving to pause matching traffic.",
      { exact: true },
    )
    .waitFor();
  await dialog.getByLabel("Rule name").fill("Checkout request");
  await save.click();
  await dialog.waitFor({ state: "hidden" });
  const checkoutRule = controls.locator(".breakpoint-saved-rules li").filter({
    hasText: "Checkout request",
  });
  await checkoutRule.getByText("Pausing stopped", { exact: true }).waitFor();
  assert.equal(
    await page.evaluate(() => globalThis.__workspaceFixture.breakpointBook.rules.at(-1).enabled),
    true,
  );

  await resume.click();
  await controls.getByRole("button", { name: "Stop pausing new traffic" }).waitFor();
  await checkoutRule.getByText("Enabled", { exact: true }).waitFor();
  assert.equal(
    await rearm.isEnabled(),
    true,
    "Resuming preserves the spent rule and its rearm action",
  );
  await rearm.click();
  await controls.locator(".breakpoint-rule-list[open]").waitFor({ state: "hidden" });
  await controls.locator(".breakpoint-rule-list summary").click();
  await rearm.waitFor({ state: "hidden" });

  await controls.getByRole("button", { name: "Disable Every request", exact: true }).click();
  await controls.getByRole("button", { name: "Enable Every request", exact: true }).waitFor();
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.spentBreakpointRules = [state.breakpointBook.rules[0].id];
  });
  await rearm.waitFor();
  await page.getByRole("button", { name: "Continue original", exact: true }).click();
  await page.getByText("No paused exchanges.", { exact: true }).waitFor();
  assert.equal(await rearm.isEnabled(), true);
}
