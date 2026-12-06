import assert from "node:assert/strict";
import { resolve } from "node:path";

export async function checkBreakpointRules(page, root) {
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
          examples: [
            { method: "POST", url: "https://www.example.test/checkout" },
            { method: "OPTIONS", requestTarget: "*", url: "https://www.example.test/" },
          ],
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
      if (command === "stop_pausing_breakpoints") {
        state.admissionStopAttempts = (state.admissionStopAttempts ?? 0) + 1;
        if (state.failAdmissionChange) {
          state.failAdmissionChange = false;
          throw new Error("Pause setting unavailable");
        }
        if (state.delayAdmissionChange) {
          state.delayAdmissionChange = false;
          await new Promise((done) => {
            state.releaseAdmissionChange = done;
          });
        }
      }
      return invoke(command, args);
    };
  });
  await page.getByRole("button", { name: /^Filters/ }).click();
  await page.getByRole("button", { name: "Break on this filter…", exact: true }).click();
  const workspace = page.locator("breakpoint-workspace");
  const rulesTab = workspace.getByRole("tab", { name: /^Rules/ });
  const pausedTab = workspace.getByRole("tab", { name: /^Paused traffic/ });
  const admission = workspace.getByRole("checkbox", { name: "Pause new matches" });
  const controls = page.locator("breakpoint-rules");
  const rulePanel = controls.getByRole("tabpanel", { name: /^Rules/ });
  const dialog = controls.getByRole("dialog");
  await dialog.waitFor({ state: "visible" });
  assert.deepEqual(
    await dialog
      .getByLabel("Host comparison")
      .evaluateAll((selects) => selects.map((select) => select.value)),
    ["is", "host-subdomains"],
  );
  await dialog.getByText("Saving a new rule enables it.", { exact: true }).waitFor();
  assert.equal(await dialog.getByLabel("Pause on").inputValue(), "response");
  const save = dialog.getByRole("button", { name: "Save changes", exact: true });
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
  for (const value of [/at least 100/i, /status is unavailable/i]) {
    const blocked = dialog.locator(".breakpoint-condition").filter({ hasText: value });
    await blocked.locator(".breakpoint-condition-options > summary").click();
    await blocked.getByRole("button", { name: "Remove Traffic condition" }).click();
    if (value.source === "at least 100") {
      assert.equal(await save.isDisabled(), true, "A missing value must still block activation");
    }
  }
  const rootGroup = dialog.locator(".breakpoint-condition-group").first();
  await rootGroup.getByRole("button", { name: "Add condition", exact: true }).last().click();
  const search = rootGroup.getByRole("searchbox", { name: "Search conditions", exact: true });
  assert.equal(await search.evaluate((element) => element.matches(":focus")), true);
  await search.fill("response header");
  await search.press("Enter");
  const header = dialog.locator(".breakpoint-condition").filter({ hasText: "Response header" });
  await header.getByLabel("Response header name").fill("x-diagnostic");
  await header.getByLabel("Response header comparison").selectOption("wildcard");
  await header.getByLabel("Response header value").fill("internal-*");
  const excludeHeader = header.getByRole("checkbox", {
    name: "Exclude matches for Response header",
  });
  assert.equal(await excludeHeader.isVisible(), false);
  await header.locator(".breakpoint-condition-options > summary").click();
  await excludeHeader.check();
  await excludeHeader.press("Escape");
  assert.equal(await excludeHeader.isVisible(), false);
  await header.getByText("Excluded", { exact: true }).waitFor();
  await dialog.getByLabel("Pause on").selectOption("both");
  await header
    .getByText("Choose a response stop to use this condition.")
    .waitFor({ state: "visible" });
  assert.equal(await save.isDisabled(), true);
  await dialog.getByLabel("Pause on").selectOption("response");

  await page.evaluate(() => {
    globalThis.__workspaceFixture.delayRulePreview = true;
  });
  const preview = dialog.getByRole("button", { name: "Preview", exact: true });
  await preview.click();
  await page.waitForFunction(() => Boolean(globalThis.__workspaceFixture.releaseRulePreview));
  await header.getByLabel("Response header value").fill("internal-final-*");
  await preview.click();
  await dialog
    .getByText("2 matching retained exchanges · 1 could not be evaluated")
    .waitFor({ state: "visible" });
  await dialog.getByText("OPTIONS * · https://www.example.test/", { exact: true }).waitFor();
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

  await rulePanel.waitFor({ state: "visible" });
  await workspace.locator(".breakpoint-feedback").waitFor({ state: "hidden" });
  assert.equal(await rulesTab.getAttribute("aria-selected"), "true");
  assert.equal(await pausedTab.getAttribute("aria-selected"), "false");
  await controls.getByText("Response · Next match · Headers", { exact: true }).waitFor();
  assert.equal(await admission.count(), 1);
  await controls.getByText("Pause settings", { exact: true }).click();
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
  const enable = controls.getByRole("switch", { name: "Enable Traffic filter", exact: true });
  assert.equal(await enable.getAttribute("aria-checked"), "true");
  await enable.press("Space");
  const edit = controls.getByRole("button", {
    name: "Edit breakpoint rule Traffic filter",
    exact: true,
  });
  await controls
    .getByRole("switch", { name: "Enable Traffic filter", exact: true, checked: false })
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
    await dialog
      .locator(".breakpoint-field-results section")
      .filter({ has: page.getByRole("heading", { name: "Caller", exact: true }) })
      .getByRole("button", { name: "Local app", exact: true })
      .waitFor();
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
  const queueBack = workspace.getByRole("button", { name: "Back to paused traffic", exact: true });
  await paused.filter({ visible: true }).or(queueBack).first().waitFor();
  if (await queueBack.isVisible()) {
    await queueBack.press("Enter");
  }
  await paused.waitFor({ state: "visible" });
  await pausedTab.press("ArrowRight");
  await rulePanel.waitFor({ state: "visible" });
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
  await pausedTab.click();
  await paused.waitFor({ state: "visible" });
  assert.equal(
    await page.evaluate(() => globalThis.__workspaceFixture.breakpointBook.rules.length),
    0,
  );
  assert.equal(
    await page.evaluate(() => globalThis.__workspaceFixture.breakpointDecisions?.length ?? 0),
    0,
  );

  await rulesTab.click();
  const newRule = rulePanel.getByRole("button", { name: "New rule", exact: true });
  await rulePanel.getByText("Create a rule to pause matching traffic.", { exact: true }).waitFor();
  await newRule.click();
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

  await newRule.click();
  await dialog.getByLabel("Rule name").fill("Domain except OPTIONS");
  await dialog.getByRole("button", { name: "Add condition", exact: true }).click();
  await conditionSearch.fill("domain and subdomains");
  await dialog.getByRole("button", { name: "Host", exact: true }).click();
  const comparison = dialog.getByLabel("Host comparison");
  const host = dialog.getByLabel("Host value");
  await host.fill("example.test");
  await comparison.selectOption({ label: "domain and subdomains" });
  assert.equal(await host.inputValue(), "example.test");
  const groupOptions = dialog.getByText("Group options", { exact: true });
  await groupOptions.click();
  await dialog.getByRole("button", { name: "Add group", exact: true }).click();
  const nested = dialog.locator(".breakpoint-condition-group[data-nested]");
  await nested.getByRole("button", { name: "Add condition", exact: true }).click();
  await conditionSearch.fill("method");
  await conditionSearch.press("Enter");
  await nested.getByLabel("Method value").fill("OPTIONS");
  await nested.getByText("Group options", { exact: true }).click();
  await nested.getByRole("checkbox", { name: "Exclude matches", exact: true }).check();
  await nested.getByText("Exclude any", { exact: true }).waitFor();
  await save.click();
  await dialog.waitFor({ state: "hidden" });
  assert.deepEqual(
    await page.evaluate(() => globalThis.__workspaceFixture.breakpointBook.rules.at(-1).filter),
    {
      mode: "all",
      conditions: [{ field: "host-subdomains", op: "is", value: "example.test" }],
      groups: [
        {
          mode: "any",
          negate: true,
          conditions: [{ field: "method", op: "is", value: "OPTIONS" }],
          groups: [],
        },
      ],
    },
  );

  await newRule.click();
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
  await controls.getByText("Request · Every match · Headers", { exact: true }).waitFor();
  await controls.getByText("All traffic", { exact: true }).waitFor();
  await page.evaluate(async () => {
    const { breakpointBook } = globalThis.__workspaceFixture;
    const rule = (name, condition, settings) => ({
      id: crypto.randomUUID(),
      name,
      direction: "request",
      mode: "next",
      enabled: true,
      capture: "head",
      filter: { mode: "all", conditions: [condition], groups: [] },
      ...settings,
    });
    breakpointBook.rules.push(
      rule(
        "Service unavailable response",
        { field: "status", op: "is", value: "503" },
        {
          direction: "response",
          capture: "message",
        },
      ),
      rule(
        "Checkout operation",
        { field: "graphql-operation", op: "is", value: "SubmitCheckout" },
        {
          mode: "every",
          capture: "message",
        },
      ),
      rule(
        "Test fixture for the accounts response copied from a long request URL",
        {
          field: "url",
          op: "contains",
          value: "https://services.development.example.test/api/v3/customer/accounts/checkout",
        },
        { enabled: false, direction: "both" },
      ),
    );
    breakpointBook.revision++;
    await document.querySelector("app-shell").breakpoints.ruleControls.refreshRules();
  });
  await controls.getByText("Checkout operation", { exact: true }).waitFor();
  const viewport = page.viewportSize();
  try {
    for (const dimensions of [
      { width: 1440, height: 900 },
      { width: 800, height: 600 },
    ]) {
      await page.setViewportSize(dimensions);
      assert.equal(
        await controls
          .locator(".breakpoint-rule-list")
          .evaluate((list) => list.scrollWidth <= list.clientWidth),
        true,
      );
      await page.screenshot({
        path: resolve(root, `../../../target/ui-check/breakpoint-rules-${dimensions.width}.png`),
      });
    }
    await page.emulateMedia({ colorScheme: "dark" });
    await page.screenshot({
      path: resolve(root, "../../../target/ui-check/breakpoint-rules-dark-800.png"),
      animations: "disabled",
    });
    await page.emulateMedia({ colorScheme: null, forcedColors: "active" });
    await page.screenshot({
      path: resolve(root, "../../../target/ui-check/breakpoint-rules-forced-colors-800.png"),
      animations: "disabled",
    });
    await page.emulateMedia({ forcedColors: null });
    await controls
      .getByRole("button", { name: "Edit breakpoint rule Domain except OPTIONS", exact: true })
      .click();
    assert.equal(await dialog.getByLabel("Host comparison").inputValue(), "host-subdomains");
    assert.equal(await dialog.getByLabel("Host value").inputValue(), "example.test");
    await dialog.getByText("Exclude any", { exact: true }).waitFor();
    await page.screenshot({
      path: resolve(root, "../../../target/ui-check/breakpoint-rule-editor-800.png"),
    });
    await page.keyboard.press("Escape");
    await dialog.waitFor({ state: "hidden" });
  } finally {
    await page.emulateMedia({ colorScheme: null, forcedColors: null });
    if (viewport) await page.setViewportSize(viewport);
  }

  await pausedTab.click();
  await pausedTab.and(workspace.getByRole("tab", { selected: true })).waitFor();
  await workspace.locator(".breakpoint-feedback").waitFor({ state: "hidden" });
  assert.equal(await rulesTab.getAttribute("aria-selected"), "false");
  assert.equal(await admission.count(), 1);
  await page.evaluate(() => (globalThis.__workspaceFixture.failAdmissionChange = true));
  await admission.click();
  await workspace.getByRole("status").filter({ hasText: "Pause setting unavailable" }).waitFor();
  assert.equal(await admission.isChecked(), true);
  await rulesTab.click();
  await rulePanel.getByText("Pause setting unavailable", { exact: false }).waitFor();
  await rulePanel.getByRole("button", { name: "Refresh rules", exact: true }).click();
  await page.evaluate(async () => {
    const workspace = document.querySelector("app-shell").breakpoints;
    await workspace.refreshBreakpoints();
    const state = globalThis.__workspaceFixture;
    state.delayBreakpointStatus = true;
    state.delayAdmissionChange = true;
    state.delayedBreakpointStatus = workspace.refreshBreakpoints();
  });
  await page.waitForFunction(() => Boolean(globalThis.__workspaceFixture.releaseBreakpointStatus));
  const attempts = await page.evaluate(() => globalThis.__workspaceFixture.admissionStopAttempts);
  await admission.focus();
  await page.keyboard.press("Space");
  await page.waitForFunction(() => Boolean(globalThis.__workspaceFixture.releaseAdmissionChange));
  await admission.and(workspace.locator('[aria-disabled="true"]')).waitFor();
  assert.equal(await admission.evaluate((checkbox) => checkbox.matches(":focus")), true);
  assert.equal(await admission.isChecked(), true);
  await page.keyboard.press("Space");
  assert.equal(
    await page.evaluate(() => globalThis.__workspaceFixture.admissionStopAttempts),
    attempts + 1,
  );
  await page.evaluate(() => globalThis.__workspaceFixture.releaseAdmissionChange());
  const stopped = workspace.getByRole("checkbox", { name: "Pause new matches", checked: false });
  await stopped.waitFor();
  assert.equal(await stopped.evaluate((checkbox) => checkbox.matches(":focus")), true);
  await page.evaluate(async () => {
    const state = globalThis.__workspaceFixture;
    state.releaseBreakpointStatus();
    await state.delayedBreakpointStatus;
    await document.querySelector("app-shell").breakpoints.$whenRendered();
  });
  assert.equal(await stopped.isEnabled(), true, "A stale refresh must leave the switch ready");
  await stopped.click();
  const accepting = workspace.getByRole("checkbox", { name: "Pause new matches", checked: true });
  await accepting.waitFor();
  assert.equal(await page.evaluate(() => globalThis.__workspaceFixture.breakpointAccepting), true);

  await accepting.click();
  await stopped.waitFor();
  assert.equal(await rearm.isDisabled(), true);
  await controls.getByText("Matched once", { exact: true }).waitFor();
  const everyRule = controls
    .locator(".breakpoint-saved-rules li")
    .filter({ hasText: "Every request" });
  await everyRule.getByText("Pause new matches is off", { exact: true }).waitFor();
  await pausedTab.click();
  await paused.waitFor({ state: "visible" });

  await page.locator('a[data-view="traffic"]').click();
  await row.click({ button: "right" });
  await page.getByRole("button", { name: "Break on this request…", exact: true }).click();
  await dialog
    .getByText("Saving enables this rule. Turn on Pause new matches to start pausing.", {
      exact: true,
    })
    .waitFor();
  await dialog.getByLabel("Rule name").fill("Checkout request");
  await save.click();
  await dialog.waitFor({ state: "hidden" });
  const checkoutRule = controls.locator(".breakpoint-saved-rules li").filter({
    hasText: "Checkout request",
  });
  await checkoutRule.getByText("Pause new matches is off", { exact: true }).waitFor();
  assert.equal(
    await page.evaluate(() => globalThis.__workspaceFixture.breakpointBook.rules.at(-1).enabled),
    true,
  );

  await stopped.click();
  await accepting.waitFor();
  await checkoutRule.getByText("Waiting for match", { exact: true }).waitFor();
  assert.equal(
    await rearm.isEnabled(),
    true,
    "Resuming preserves the spent rule and its rearm action",
  );
  await rearm.click();
  await workspace
    .getByText("Waiting for the next match · One browser process", { exact: true })
    .waitFor();
  await rulesTab.click();
  await rearm.waitFor({ state: "hidden" });

  const everySwitch = everyRule.getByRole("switch", { name: "Enable Every request", exact: true });
  await everySwitch.click();
  await everyRule.getByText("Off", { exact: true }).waitFor();
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.spentBreakpointRules = [state.breakpointBook.rules[0].id];
  });
  await rearm.waitFor();
  await pausedTab.click();
  if (!(await page.getByRole("button", { name: "Continue original", exact: true }).isVisible())) {
    await paused.click();
  }
  await page.getByRole("button", { name: "Continue original", exact: true }).click();
  await paused.waitFor({ state: "detached" });
  if (await queueBack.isVisible()) {
    await queueBack.press("Enter");
  }
  await workspace.getByText("No paused exchanges.", { exact: true }).waitFor();
  await rulesTab.click();
  assert.equal(await rearm.isEnabled(), true);

  await checkFirstOpenPausing(page, true);
  await checkFirstOpenPausing(page, false);
  await checkRuleSaveBeatsOldStatus(page);
  await checkRestoreWhileTrafficIsReadingStatus(page);
}

async function checkFirstOpenPausing(page, accepting) {
  await page.goto("https://workspace.test/");
  await page.waitForFunction(() => document.querySelector("app-shell")?.traffic?.queryLoaded);
  await page.evaluate((accepting) => {
    const state = globalThis.__workspaceFixture;
    state.breakpointAccepting = accepting;
    state.breakpointBook = {
      revision: 5,
      timeoutMs: 120000,
      pauseNewMatches: accepting,
      rules: [
        {
          id: "saved",
          name: "Saved wiki rule",
          enabled: true,
          mode: "every",
          direction: "response",
          capture: "message",
          filter: {
            mode: "all",
            groups: [],
            conditions: [{ field: "host", op: "is", value: "wiki.example.test" }],
          },
        },
      ],
    };
    const invoke = window.__TAURI_INTERNALS__.invoke;
    window.__TAURI_INTERNALS__.invoke = async (command, args) => {
      if (command === "breakpoint_status" && !state.receivedFirstPauseStatus) {
        state.receivedFirstPauseStatus = true;
        await new Promise((resolve) => {
          state.finishFirstPauseStatus = resolve;
        });
      }
      return invoke(command, args);
    };
  }, accepting);
  await page.locator('a[data-view="breakpoints"]').click();
  const workspace = page.locator("breakpoint-workspace");
  await workspace.getByRole("tab", { name: /^Rules/ }).click();
  const rule = workspace
    .locator(".breakpoint-saved-rules li")
    .filter({ hasText: "Saved wiki rule" });
  await rule.getByRole("switch", { name: "Enable Saved wiki rule", checked: true }).waitFor();
  const loading = workspace.getByRole("checkbox", { name: "Checking pause settings…" });
  assert.equal(await loading.isDisabled(), true);
  assert.equal(await rule.locator(".breakpoint-rule-state").textContent(), "");
  await page.evaluate(() => globalThis.__workspaceFixture.finishFirstPauseStatus());
  await workspace
    .getByRole("checkbox", { name: "Pause new matches", checked: accepting })
    .waitFor();
  await rule
    .getByText(accepting ? "Watching" : "Pause new matches is off", { exact: true })
    .waitFor();
  assert.equal(await page.evaluate(() => globalThis.__workspaceFixture.breakpointBook.revision), 5);
  if (!accepting) {
    await page.evaluate(async () => {
      globalThis.__workspaceFixture.externalBreakpointController = true;
      await document.querySelector("app-shell").breakpoints.refreshAfterStatus();
    });
    const occupied = workspace
      .getByRole("status")
      .filter({ hasText: "Another client is using breakpoints" });
    await occupied.waitFor();
    assert.equal(
      await workspace.getByRole("checkbox", { name: "Pause new matches" }).isDisabled(),
      true,
    );
    await page.evaluate(() => (globalThis.__workspaceFixture.externalBreakpointController = false));
    await occupied.waitFor({ state: "hidden" });
    await rule.getByRole("switch", { name: "Enable Saved wiki rule", checked: true }).click();
    await rule.getByRole("switch", { name: "Enable Saved wiki rule", checked: false }).waitFor();
    await workspace.getByRole("button", { name: "New rule", exact: true }).click();
    const dialog = workspace.getByRole("dialog");
    await dialog
      .getByText("Saving enables this rule. Turn on Pause new matches to start pausing.", {
        exact: true,
      })
      .waitFor();
    await page.keyboard.press("Escape");
    await dialog.waitFor({ state: "hidden" });
  }
}

async function checkRuleSaveBeatsOldStatus(page) {
  await page.goto("https://workspace.test/");
  await page.waitForFunction(() => document.querySelector("app-shell")?.traffic?.queryLoaded);
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.breakpointAccepting = false;
    state.breakpointBook = {
      revision: 1,
      timeoutMs: 120000,
      rules: [
        {
          id: "saved",
          name: "Saved wiki rule",
          enabled: false,
          mode: "every",
          direction: "response",
          capture: "message",
          filter: {
            mode: "all",
            groups: [],
            conditions: [{ field: "host", op: "is", value: "wiki.example.test" }],
          },
        },
      ],
    };
    const invoke = window.__TAURI_INTERNALS__.invoke;
    window.__TAURI_INTERNALS__.invoke = async (command, args) => {
      const result = await invoke(command, args);
      if (command !== "breakpoint_status") return result;
      if (!state.deliverOldRuleStatus || state.breakpointControllerDetached) {
        result.enabled = false;
        result.controllerId = null;
      }
      if (!state.deliverOldRuleStatus) {
        await new Promise((done) => (state.deliverOldRuleStatus = done));
      }
      return result;
    };
  });
  await page.locator('a[data-view="breakpoints"]').click();
  const workspace = page.locator("breakpoint-workspace");
  await workspace.getByRole("tab", { name: /^Rules/ }).click();
  await page.waitForFunction(() => Boolean(globalThis.__workspaceFixture.deliverOldRuleStatus));
  await workspace.getByRole("switch", { name: "Enable Saved wiki rule", checked: false }).click();
  const on = workspace.getByRole("checkbox", { name: "Pause new matches", checked: true });
  await on.waitFor();
  await workspace.getByText("Watching", { exact: true }).waitFor();
  await page.locator('a[data-view="traffic"]').click();
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.paused = [
      {
        exchangeId: "first",
        decisionId: "after-save",
        phase: "response-message",
        method: "GET",
        scheme: "https",
        host: "wiki.example.test",
        pathAndQuery: "/article",
        status: 304,
        expiresAtUnixMs: Date.now() + 60_000,
        matchedRules: [],
      },
    ];
    state.deliverOldRuleStatus();
  });
  const badge = page.locator('a[data-view="breakpoints"] [aria-label="1 paused requests"]');
  await badge.waitFor();
  await page.evaluate(async () => {
    const state = globalThis.__workspaceFixture;
    state.lifecycle = "running";
    state.heldPause = state.paused.pop();
    state.breakpointControllerDetached = true;
    const shell = document.querySelector("app-shell");
    shell.settings.acceptAppStatus(await window.__TAURI_INTERNALS__.invoke("app_status"));
  });
  await badge.waitFor({ state: "hidden" });
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.breakpointControllerDetached = false;
    state.paused = [state.heldPause];
  });
  await badge.waitFor();
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.externalBreakpointController = true;
    state.breakpointAccepting = false;
    state.paused = [];
  });
  await page.locator('a[data-view="breakpoints"]').click();
  await workspace.getByRole("tab", { name: /^Rules/ }).click();
  await workspace.getByText("Pausing is inactive", { exact: true }).waitFor();
  await workspace
    .getByRole("status")
    .filter({ hasText: "Another client is using breakpoints" })
    .waitFor();
  await workspace.getByRole("button", { name: "Edit breakpoint rule Saved wiki rule" }).click();
  const dialog = workspace.getByRole("dialog");
  await dialog.getByLabel("Rule name").fill("Wiki response rule");
  await dialog.getByRole("button", { name: "Save changes", exact: true }).click();
  await dialog.waitFor({ state: "hidden" });
  await workspace
    .getByRole("button", { name: "Edit breakpoint rule Wiki response rule" })
    .waitFor();
}

async function checkRestoreWhileTrafficIsReadingStatus(page) {
  await page.goto("https://workspace.test/");
  await page.waitForFunction(() => document.querySelector("app-shell")?.traffic?.queryLoaded);
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    const invoke = window.__TAURI_INTERNALS__.invoke;
    window.__TAURI_INTERNALS__.invoke = async (command, args) => {
      const result = await invoke(command, args);
      if (command === "breakpoint_status" && !state.releaseBeforeRestore) {
        result.enabled = false;
        result.controllerId = null;
        await new Promise((done) => (state.releaseBeforeRestore = done));
      }
      return result;
    };
    document.querySelector("app-shell").refreshBreakpointStatus();
  });
  await page.waitForFunction(() => Boolean(globalThis.__workspaceFixture.releaseBeforeRestore));
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.paused = [
      {
        exchangeId: "first",
        decisionId: "after-restore",
        phase: "response-message",
        method: "GET",
        scheme: "https",
        host: "wiki.example.test",
        pathAndQuery: "/article",
        status: 304,
        expiresAtUnixMs: Date.now() + 60_000,
        matchedRules: [],
      },
    ];
    state.emitNative("breakpoint-rules-restored");
    state.releaseBeforeRestore();
  });
  await page.locator('a[data-view="breakpoints"] [aria-label="1 paused requests"]').waitFor();
  assert.equal(await page.locator("breakpoint-workspace").count(), 0);
}
