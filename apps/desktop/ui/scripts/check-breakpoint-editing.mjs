import assert from "node:assert/strict";
import { resolve } from "node:path";
import { checkMonacoIcons } from "./check-monaco-icons.mjs";

export async function tabTo(page, target) {
  await target.waitFor({ state: "visible" });
  for (let i = 0; i < 130; i++) {
    if (await target.evaluate((element) => element.matches(":focus"))) return;
    await page.keyboard.press("Tab");
  }
  throw new Error(
    "Tab could not reach " +
      ((await target.getAttribute("aria-label")) ?? (await target.textContent())),
  );
}

async function typeValue(page, target, value) {
  await tabTo(page, target);
  await page.keyboard.press("Control+a");
  await page.keyboard.type(value);
}

function setBreakpointTime(page, time) {
  // Breakpoint deadlines read wall time. Keep native timers and performance entries for Monaco.
  return page.evaluate((fixedTime) => {
    const state = globalThis.__workspaceFixture;
    const nativeNow = state.breakpointNativeNow ?? Date.now;
    if (fixedTime === null) {
      Date.now = nativeNow;
      delete state.breakpointNativeNow;
    } else {
      state.breakpointNativeNow = nativeNow;
      Date.now = () => fixedTime;
    }
  }, time);
}

export async function checkBreakpointEditing(page, root) {
  const originalSize = page.viewportSize();
  await page.setViewportSize({ width: 800, height: 600 });
  await checkTrafficBreakpointPresentation(page);
  await checkBodyEditorEntry(page, { preloaded: false });
  await checkBodyEditorEntry(page, { preloaded: false, expire: "styles" });
  await checkBodyEditorEntry(page, { preloaded: true, expire: "styles" });
  await checkBodyEditorEntry(page, { preloaded: false, expire: "detail" });
  await checkBodyEditorEntry(page, { preloaded: false, expire: "detail", returnToBack: true });
  await checkBodyEditorEntry(page, { preloaded: false, expire: "deadline-before-detail" });
  await checkExpiredEditorFocus(page);
  await page.goto("https://workspace.test/");
  await page.waitForFunction(() => document.querySelector("app-shell")?.traffic?.queryLoaded);
  const start = Date.now();
  const pathAndQuery = "/checkout?raw=%2f+%2B&" + "segment%20".repeat(560) + "&end=%2F&flag&empty=";
  await setBreakpointTime(page, start);
  await page.evaluate(async (pathAndQuery) => {
    const state = globalThis.__workspaceFixture;
    state.lifecycle = "running";
    state.breakpointBook = {
      revision: 1,
      timeoutMs: 120000,
      rules: [
        {
          id: "checkout",
          name: "Checkout errors",
          enabled: true,
          direction: "response",
          mode: "every",
          capture: "head",
          filter: {
            mode: "all",
            groups: [],
            conditions: [
              { field: "path", op: "is", value: "/checkout" },
              { field: "response-content-type", op: "is", value: "application/json" },
              { field: "status", op: "range", value: "500", upper: "599" },
            ],
          },
        },
      ],
    };
    state.breakpointOutcomes = [];
    state.breakpointDecisions = [];
    state.paused = [
      {
        exchangeId: "00000000000000000000000000000001",
        decisionId: 1,
        method: "POST",
        scheme: "https",
        host: "2001:db8::9",
        port: 8443,
        pathAndQuery,
        phase: "response-head",
        status: 500,
        caller: "checkout.exe",
        expiresAtUnixMs: Date.now() + 15000,
        matchedRules: [{ id: "checkout", name: "Checkout errors", revision: 1 }],
      },
    ];
    const invoke = window.__TAURI_INTERNALS__.invoke;
    window.__TAURI_INTERNALS__.invoke = async (command, args) => {
      if (
        command === "breakpoint_detail" &&
        args.correlation.decisionId === 2 &&
        state.delayBreakpointResizeDetail
      ) {
        state.delayBreakpointResizeDetail = false;
        await new Promise((resolve) => {
          state.releaseBreakpointResizeDetail = resolve;
        });
      }
      const result = await invoke(command, args);
      if (command === "breakpoint_status") {
        result.skips = [
          {
            exchangeId: "00000000000000000000000000000003",
            phase: "response-head",
            kind: "queue-full",
            matchedRules: [{ id: "checkout", name: "Checkout errors", revision: 1 }],
          },
        ];
      }
      if (command === "breakpoint_detail" && args.correlation.decisionId === 1) {
        const encoding = { name: "Content-Encoding", value: [103, 122, 105, 112] };
        result.responseHead.headers.push(encoding, structuredClone(encoding));
      }
      if (command === "breakpoint_detail" && args.correlation.decisionId === 3) {
        result.requestHead.headers.push({
          name: "Host",
          value: Array.from(new TextEncoder().encode("api.example.test")),
        });
      }
      return result;
    };
    await document.querySelector("app-shell").refreshStatus();
  }, pathAndQuery);
  const workspace = page.locator("breakpoint-workspace");
  const nav = page.locator('a[data-view="breakpoints"]');
  await tabTo(page, nav);
  await page.keyboard.press("Enter");
  const row = workspace.locator('[data-decision-id="1"]');
  await tabTo(page, row);
  assert.equal(
    await workspace.locator(".breakpoint-skip-list li").textContent(),
    "Skipped · pause queue full · Response headers · Checkout errors",
  );
  const compactAddress = "[2001:db8::9]:8443" + pathAndQuery;
  assert.equal(await row.locator("strong").textContent(), "POST " + pathAndQuery);
  assert.match(await row.textContent(), /\[2001:db8::9\]:8443 · checkout\.exe/);
  await page.keyboard.press("Enter");
  const editor = workspace.locator("paused-exchange");
  await checkLongPausedIdentity(page, root, editor, compactAddress, "compact");
  await checkDuplicateManagedHeaders(editor);
  const value = editor.getByRole("textbox", { name: "Header value 1", exact: true });
  await checkResetWhileInspecting(editor, value);
  await typeValue(page, value, "reviewed");
  await editor
    .getByRole("button", { name: "Send edited response", exact: true })
    .waitFor({ state: "visible" });
  const editRule = workspace
    .getByRole("button", { name: /Edit breakpoint rule/ })
    .filter({ visible: true })
    .last();
  await tabTo(page, editRule);
  await page.keyboard.press("Enter");
  const dialog = workspace.getByRole("dialog");
  await dialog.getByText(/Paused response · Time remaining 0:15/).waitFor({ state: "visible" });
  await typeValue(page, dialog.getByLabel("Status value", { exact: true }), "503");
  await typeValue(page, dialog.getByLabel("Status upper value", { exact: true }), "503");
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.paused.push({
      ...state.paused[0],
      decisionId: 2,
      exchangeId: "00000000000000000000000000000002",
      host: "[2001:db8::9]",
      port: 9443,
      status: 503,
      expiresAtUnixMs: Date.now() + 120000,
    });
  });
  const save = dialog.getByRole("button", { name: "Save changes", exact: true });
  await tabTo(page, save);
  await page.screenshot({
    path: resolve(root, "../../../target/ui-check/breakpoints-rule-compact.png"),
  });
  await page.keyboard.press("Enter");
  await dialog.waitFor({ state: "hidden" });
  assert.equal(
    await value.inputValue(),
    "reviewed",
    "Saving the rule replaced the pending header edit",
  );
  const saved = await page.evaluate(() => ({
    conditions: globalThis.__workspaceFixture.breakpointBook.rules[0].filter.conditions,
    decisions: globalThis.__workspaceFixture.breakpointDecisions.length,
  }));
  assert.deepEqual(
    saved.conditions.filter((c) => c.field === "status").map((c) => [c.value, c.upper]),
    [["503", "503"]],
  );
  assert.equal(saved.decisions, 0, "Saving the rule sent a paused message");
  await page.screenshot({ path: resolve(root, "../../../target/ui-check/breakpoints-small.png") });
  await checkExpiredRowFocus(page, workspace, editor);
  await tabTo(page, editRule);
  const fields = editor.locator(".paused-fields");
  const scrollBeforeRule = await fields.evaluate((pane) => pane.scrollTop);
  await page.keyboard.press("Enter");
  await dialog.waitFor({ state: "visible" });
  await setBreakpointTime(page, start + 16000);
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    const first = state.paused.shift();
    state.breakpointOutcomes.push({
      decisionId: first.decisionId,
      exchangeId: first.exchangeId,
      phase: first.phase,
      kind: "timed-out",
    });
  });
  await dialog
    .getByText("Request closed when time ran out.", { exact: true })
    .waitFor({ state: "visible" });
  await page.keyboard.press("Escape");
  await dialog.waitFor({ state: "hidden" });
  await editor.getByText(/time ran out/i).waitFor({ state: "visible" });
  assert.equal(await fields.evaluate((pane) => pane.scrollTop), scrollBeforeRule);
  // Tab traversal can scroll the fields. Check the identity layout at the start of the pane.
  await fields.evaluate((pane) => pane.scrollTo({ top: 0 }));
  await checkPausedIdentityLayout(editor, true);
  assert.equal(
    await page.evaluate(() => globalThis.__workspaceFixture.breakpointDecisions.length),
    0,
  );
  const back = workspace.getByRole("button", { name: "Back to paused traffic", exact: true });
  await tabTo(page, back);
  await page.keyboard.press("Enter");
  await page.setViewportSize({ width: 1440, height: 900 });
  const second = workspace.locator('[data-decision-id="2"]');
  await tabTo(page, second);
  const wideAddress = "[2001:db8::9]:9443" + pathAndQuery;
  assert.equal(await second.locator("strong").textContent(), "POST " + pathAndQuery);
  assert.match(await second.textContent(), /\[2001:db8::9\]:9443 · checkout\.exe/);
  await checkPausedFocusOnResize(page, second, editor, back);
  await checkLongPausedIdentity(page, root, editor, wideAddress, "wide");
  await page.screenshot({ path: resolve(root, "../../../target/ui-check/breakpoints-wide.png") });
  await page.emulateMedia({ colorScheme: "dark" });
  await page.screenshot({
    path: resolve(root, "../../../target/ui-check/breakpoints-wide-dark.png"),
    animations: "disabled",
  });
  await page.emulateMedia({ colorScheme: null });
  await typeValue(page, value, "sent");
  await tabTo(page, editor.getByRole("button", { name: "Send edited response", exact: true }));
  await page.keyboard.press("Enter");
  await page.waitForFunction(() => globalThis.__workspaceFixture.breakpointDecisions.length === 1);
  const decision = await page.evaluate(() => globalThis.__workspaceFixture.breakpointDecisions[0]);
  assert.equal(decision.correlation.decisionId, 2);
  assert.match(JSON.stringify(decision.action), /115,101,110,116/);
  const editorCounts = await checkBreakpointSavedResponse(page, root, workspace, editor);
  await setBreakpointTime(page, null);
  if (originalSize) await page.setViewportSize(originalSize);
  return editorCounts;
}

async function checkPausedFocusOnResize(page, row, editor, back) {
  const compact = { width: 800, height: 600 };
  const intermediate = { width: 1200, height: 800 };
  const wide = { width: 1440, height: 900 };
  await page.evaluate(() => {
    globalThis.__workspaceFixture.delayBreakpointResizeDetail = true;
  });
  await page.keyboard.press("Enter");
  await page.waitForFunction(() =>
    Boolean(globalThis.__workspaceFixture.releaseBreakpointResizeDetail),
  );
  await page.setViewportSize(intermediate);
  await row.waitFor({ state: "visible" });
  assert.equal(await row.evaluate((element) => element.matches(":focus")), true);

  await page.evaluate(() => globalThis.__workspaceFixture.releaseBreakpointResizeDetail());
  const status = editor.getByRole("textbox", { name: "Status", exact: true, includeHidden: true });
  await status.waitFor({ state: "attached" });
  assert.equal(await row.evaluate((element) => element.matches(":focus")), true);

  await page.setViewportSize(wide);
  await status.focus();
  await page.setViewportSize(intermediate);
  await status.waitFor({ state: "visible" });
  assert.equal(await status.evaluate((element) => element.matches(":focus")), true);
  await row.waitFor({ state: "hidden" });

  await page.setViewportSize(compact);
  await status.waitFor({ state: "visible" });
  assert.equal(await status.evaluate((element) => element.matches(":focus")), true);
  await row.waitFor({ state: "hidden" });

  await back.focus();
  await page.setViewportSize(wide);
  await row.waitFor({ state: "visible" });
  assert.equal(await back.evaluate((element) => element.matches(":focus")), true);
  await page.keyboard.press("Enter");
  await row.and(page.locator("tr:focus")).waitFor({ state: "visible" });
  await back.waitFor({ state: "hidden" });
}

async function checkDuplicateManagedHeaders(editor) {
  const send = editor.getByRole("button", { name: "Send edited response", exact: true });
  const editText = editor.getByRole("button", { name: "Edit as text", exact: true });
  const editRows = editor.getByRole("button", { name: "Edit as rows", exact: true });
  await editText.click();
  const text = editor.getByRole("textbox", { name: "Response headers as text", exact: true });
  await text.fill((await text.inputValue()) + "\nContent-Encoding: gzip");
  await editRows.click();
  const values = [2, 3, 4].map((index) =>
    editor.getByRole("textbox", { name: `Header value ${index}`, exact: true }),
  );
  await values[2].waitFor({ state: "visible" });
  for (const value of values) {
    assert.equal(await value.inputValue(), "gzip");
  }
  assert.deepEqual(
    await Promise.all(values.map((value) => value.evaluate((input) => input.readOnly))),
    [true, true, false],
  );
  await editor.getByRole("button", { name: "Remove header 4", exact: true }).click();
  await send.waitFor({ state: "hidden" });
}

async function checkResetWhileInspecting(editor, value) {
  const original = await value.inputValue();
  const edited = "draft-before-reset";
  await value.fill(edited);
  await editor.getByRole("button", { name: "Inspect", exact: true }).click();
  const inspector = editor.locator('message-inspector[side="response"]');
  await inspector.getByRole("button", { name: "Headers", exact: true }).click();
  const changed = inspector.getByRole("cell", { name: edited, exact: true });
  await changed.waitFor();
  await editor.getByRole("button", { name: "Reset draft", exact: true }).click();
  await changed.waitFor({ state: "hidden" });
  await inspector.getByRole("cell", { name: original, exact: true }).waitFor();
  await editor.getByRole("button", { name: "Edit", exact: true }).click();
  assert.equal(await value.inputValue(), original);
}

async function checkManagedRequestHost(editor) {
  const headers = editor.getByRole("group", { name: "Request headers", exact: true });
  const hostName = headers.getByLabel("Header name 2", { exact: true });
  const hostValue = headers.getByRole("textbox", { name: "Header value 2", exact: true });
  await headers.getByText("Managed", { exact: true }).waitFor({ state: "visible" });
  assert.equal(await hostName.inputValue(), "Host");
  assert.equal(await hostName.evaluate((input) => input.readOnly), true);
  assert.equal(await hostValue.evaluate((input) => input.readOnly), true);
  assert.equal(await headers.getByRole("button", { name: "Remove header 2" }).isVisible(), false);
  await editor.getByText(/The proxy sets Host from the destination/).waitFor({ state: "visible" });

  await headers.getByRole("button", { name: "Edit as text" }).click();
  const text = headers.getByRole("textbox", { name: "Request headers as text" });
  const original = await text.inputValue();
  await text.fill(original.replace("api.example.test", "different.test"));
  await headers.getByText(/Keep the original Host header/).waitFor({ state: "visible" });
  assert.equal(await text.getAttribute("aria-invalid"), "true");
  const rows = headers.getByRole("button", { name: "Edit as rows" });
  await rows.click();
  await text.waitFor({ state: "visible" });

  await text.fill(original.replace("old", "reviewed"));
  await rows.click();
  assert.equal(await hostValue.inputValue(), "api.example.test");
  assert.equal(await hostValue.evaluate((input) => input.readOnly), true);
  assert.equal(
    await headers.getByRole("textbox", { name: "Header value 1" }).inputValue(),
    "reviewed",
  );
  await editor.getByRole("button", { name: "Reset draft" }).click();
}

async function checkTrafficBreakpointPresentation(page) {
  const modulePattern = /\/chunks\/breakpoint-workspace-[^/]+\.js$/;
  let releaseModule;
  const moduleReady = new Promise((resolve) => {
    releaseModule = resolve;
  });
  const holdModule = async (route) => {
    await moduleReady;
    await route.fallback();
  };
  await page.route(modulePattern, holdModule);
  try {
    await page.goto("https://workspace.test/");
    await page.waitForFunction(() => document.querySelector("app-shell")?.traffic?.queryLoaded);
    await page.evaluate(async () => {
      const state = globalThis.__workspaceFixture;
      const shell = document.querySelector("app-shell");
      state.lifecycle = "running";
      state.paused = [
        {
          exchangeId: "other-pause",
          decisionId: 91,
          method: "GET",
          scheme: "http",
          host: "example.test",
          port: 80,
          pathAndQuery: "/other",
          phase: "request-head",
          expiresAtUnixMs: Date.now() + 120000,
          matchedRules: [],
        },
      ];
      state.paused.push({
        ...state.paused[0],
        exchangeId: "first",
        decisionId: 92,
        pathAndQuery: "/first",
      });
      const activate = shell.activateView.bind(shell);
      shell.activateView = async (view, ...args) => {
        const result = await activate(view, ...args);
        if (view === "breakpoints") {
          state.breakpointActivationFinished = true;
        }
        return result;
      };
      const invoke = window.__TAURI_INTERNALS__.invoke;
      window.__TAURI_INTERNALS__.invoke = async (command, args) => {
        if (
          command === "breakpoint_status" &&
          state.delayBreakpointStatus &&
          shell.loadedWorkspaces.breakpoints
        ) {
          state.delayBreakpointStatus = false;
          await new Promise((resolve) => {
            state.releaseBreakpointStatus = resolve;
          });
        }
        if (
          command === "breakpoint_detail" &&
          args.correlation.decisionId === state.delayBreakpointDetail
        ) {
          state.delayBreakpointDetail = false;
          await new Promise((resolve) => {
            state.releaseBreakpointDetail = resolve;
          });
        }
        if (
          command === "decide_desktop_breakpoint" &&
          args.correlation.decisionId === state.delayLoadingBreakpointDecision
        ) {
          await new Promise((resolve) => {
            state.releaseLoadingBreakpointDecision = resolve;
          });
          if (args.correlation.decisionId === state.rejectLoadingBreakpointDecision) {
            throw new Error("Temporary decision failure");
          }
        }
        return invoke(command, args);
      };
      await shell.refreshStatus();
    });
    const row = page.locator('tr[data-session-id="first"]');
    const marker = row.getByRole("button", { name: "Open paused exchange in Breakpoints" });
    await marker.waitFor();
    await row.click({ button: "right" });
    const moduleRequest = page.waitForRequest(modulePattern);
    await page.getByRole("button", { name: "Break on this request…", exact: true }).click();
    await moduleRequest;
    await page.keyboard.press("Escape");
    releaseModule();
    await page.waitForFunction(() => globalThis.__workspaceFixture.breakpointActivationFinished);
    assert.equal(await page.locator('a[data-view="traffic"]').getAttribute("aria-current"), "page");

    const traffic = page.locator('a[data-view="traffic"]');
    const breakpoints = page.locator('a[data-view="breakpoints"]');
    await page.evaluate(() => {
      const state = globalThis.__workspaceFixture;
      state.breakpointActivationFinished = false;
      state.delayBreakpointStatus = true;
    });
    await marker.click();
    await page.waitForFunction(() => globalThis.__workspaceFixture.releaseBreakpointStatus);
    await traffic.focus();
    await page.keyboard.press("Escape");
    await page.evaluate(() => globalThis.__workspaceFixture.releaseBreakpointStatus());
    await page.waitForFunction(() => globalThis.__workspaceFixture.breakpointActivationFinished);
    assert.equal(await traffic.getAttribute("aria-current"), "page");
    assert.equal(await traffic.evaluate((element) => element.matches(":focus")), true);

    const workspace = page.locator("breakpoint-workspace");
    await breakpoints.click();
    await workspace.locator(".breakpoint-manager").waitFor();
    assert.equal(await workspace.locator(".breakpoint-manager").getAttribute("data-detail"), null);
    await workspace.locator('[data-decision-id="91"]').press("Enter");
    const path = workspace.getByRole("textbox", { name: "Path and query", exact: true });
    await path.fill("/retained-draft");
    await traffic.click();

    await page.evaluate(() => {
      const state = globalThis.__workspaceFixture;
      state.releaseBreakpointStatus = null;
      state.delayBreakpointStatus = true;
    });
    await marker.click();
    await page.waitForFunction(() => globalThis.__workspaceFixture.releaseBreakpointStatus);
    await page.evaluate(() => {
      const state = globalThis.__workspaceFixture;
      state.staleBreakpoint = state.paused.pop();
      state.releaseBreakpointStatus();
    });
    await page.getByText("This exchange is no longer paused.", { exact: true }).waitFor();
    assert.equal(await traffic.getAttribute("aria-current"), "page");
    await marker.waitFor({ state: "hidden" });

    await breakpoints.click();
    await path.waitFor();
    assert.equal(await path.inputValue(), "/retained-draft");
    await traffic.click();
    await page.evaluate(() => {
      const state = globalThis.__workspaceFixture;
      state.paused.push(state.staleBreakpoint);
      state.delayBreakpointDetail = 92;
    });
    await marker.click();
    await page.waitForFunction(() => globalThis.__workspaceFixture.releaseBreakpointDetail);
    const back = workspace.getByRole("button", { name: "Back to paused traffic" });
    await back.waitFor();
    await page.waitForFunction(() =>
      document.querySelector("app-shell").breakpoints.queueBack.matches(":focus"),
    );
    await page.keyboard.press("Escape");
    await page.evaluate(() => globalThis.__workspaceFixture.releaseBreakpointDetail());
    await path.waitFor();
    assert.equal(await path.inputValue(), "/first");
    assert.equal(await back.evaluate((element) => element.matches(":focus")), true);
    await checkPausedSourceNavigation(page, workspace, path);
    await checkDecisionWhileLoading(page, workspace, breakpoints, back, 93, "continued");
    await checkDecisionWhileLoading(page, workspace, breakpoints, back, 94, "detail-first");
    await checkDecisionWhileLoading(page, workspace, breakpoints, back, 95, "rejection-first");
    await checkDecisionWhileLoading(page, workspace, breakpoints, back, 96, "focus-moved");
    await checkDecisionWhileLoading(
      page,
      workspace,
      breakpoints,
      back,
      97,
      "continued-detail-first",
    );
    await checkDecisionWhileLoading(page, workspace, breakpoints, back, 98, "expired-after-detail");
    await checkDecisionWhileLoading(page, workspace, breakpoints, back, 99, "editor-focus");
  } finally {
    releaseModule();
    await page.unroute(modulePattern, holdModule);
  }
}

export async function withDelayedEditorStyles(page, check) {
  const stylesheet = /\/editor-surface-[^/]+\.css$/;
  const stylesheetReady = Promise.withResolvers();
  let stylesheetHeld = false;
  const holdStyles = async (route) => {
    stylesheetHeld = true;
    await stylesheetReady.promise;
    await route.fallback();
  };
  await page.route(stylesheet, holdStyles);
  try {
    await check(
      () => stylesheetReady.resolve(),
      () => stylesheetHeld,
    );
  } finally {
    stylesheetReady.resolve();
    await page.unroute(stylesheet, holdStyles);
  }
}

async function checkBodyEditorEntry(page, { preloaded, expire, returnToBack = false }) {
  await withDelayedEditorStyles(page, async (release, held) => {
    await page.goto("https://workspace.test/", { waitUntil: "commit" });
    await page.waitForFunction(() => document.querySelector("app-shell")?.traffic?.queryLoaded);
    await page.evaluate(async (preloaded) => {
      const state = globalThis.__workspaceFixture;
      state.lifecycle = "running";
      state.breakpointOutcomes = [];
      state.paused = [
        {
          exchangeId: "body-editor-entry",
          decisionId: 100,
          method: "POST",
          scheme: "http",
          host: "example.test",
          port: 80,
          pathAndQuery: "/body-only",
          phase: "request-body",
          expiresAtUnixMs: Date.now() + 120000,
          matchedRules: [],
        },
      ];
      const invoke = window.__TAURI_INTERNALS__.invoke;
      window.__TAURI_INTERNALS__.invoke = async (command, args) => {
        if (command === "breakpoint_status" && state.breakpointStatusGate) {
          await state.breakpointStatusGate.promise;
        }
        const result = await invoke(command, args);
        if (command !== "breakpoint_detail") return result;
        if (!preloaded) {
          await new Promise((resolve) => {
            state.releaseBreakpointDetail = resolve;
          });
        }
        return { ...result, requestHead: null, bodyHex: "7b 7d", bodySize: 2 };
      };
      await document.querySelector("app-shell").refreshStatus();
    }, preloaded);

    await page.locator('a[data-view="breakpoints"]').click();
    const workspace = page.locator("breakpoint-workspace");
    const row = workspace.locator('[data-decision-id="100"]');
    const editor = workspace.locator("paused-exchange");
    const surface = editor.locator("editor-surface");
    const back = workspace.getByRole("button", { name: "Back to paused traffic" });
    const outcome = editor.locator(".pause-outcome:focus");
    if (preloaded) {
      await surface.waitFor({ state: "attached" });
    }
    await row.press("Enter");
    await back.and(workspace.locator("button:focus")).waitFor();
    if (preloaded) {
      // Both panes must remain keyboard accessible while editor styles are pending.
      await page.keyboard.press("Enter");
      await row.and(workspace.locator("tr:focus")).waitFor();
      await page.keyboard.press("Enter");
      await back.and(workspace.locator("button:focus")).waitFor();
    }
    if (!preloaded) {
      await page.waitForFunction(() => globalThis.__workspaceFixture.releaseBreakpointDetail);
      if (expire === "deadline-before-detail") {
        await checkDetailAfterDeadline(page, workspace, editor);
        return;
      }
      if (expire === "detail") {
        if (returnToBack) {
          const source = workspace.getByRole("button", { name: "Show in Traffic" });
          await page.keyboard.press("Tab");
          await source.and(workspace.locator("button:focus")).waitFor();
          await page.keyboard.press("Shift+Tab");
          await back.and(workspace.locator("button:focus")).waitFor();
        }
        await expirePause(page, 100);
        const status = workspace.getByText("Request closed when time ran out.", { exact: true });
        const target = returnToBack ? back : status;
        await status.waitFor();
        await target.and(workspace.locator(":focus")).waitFor();
        await page.evaluate(() => globalThis.__workspaceFixture.releaseBreakpointDetail());
        await page.waitForFunction(
          () => !document.querySelector("app-shell").breakpoints.selectedDetailLoading,
        );
        assert.equal(await target.evaluate((element) => element.matches(":focus")), true);
        assert.equal(await editor.count(), 0);
        return;
      }
      await page.evaluate(() => globalThis.__workspaceFixture.releaseBreakpointDetail());
    }
    await page.waitForFunction(() => {
      const editor = document.querySelector("app-shell").breakpoints.pausedEditor;
      const surface = editor?.pausedBodyEditor?.bodySurface;
      return (
        surface &&
        getComputedStyle(editor).visibility === "visible" &&
        getComputedStyle(surface).visibility === "hidden"
      );
    });
    assert.equal(held(), true);
    assert.equal(await back.evaluate((element) => element.matches(":focus")), true);
    if (expire === "styles") {
      await expirePause(page, 100);
      await outcome.waitFor();
      assert.equal(
        await surface.evaluate((element) => getComputedStyle(element).visibility),
        "hidden",
      );
    }

    release();
    await surface.waitFor();
    if (expire === "styles") {
      assert.equal(await outcome.isVisible(), true);
    } else {
      await editor
        .locator("paused-body-editor")
        .getByRole("textbox", { name: "Body text", exact: true })
        .and(editor.locator(":focus"))
        .waitFor();
    }
  });
}

async function checkDetailAfterDeadline(page, workspace, editor) {
  const expiresAt = await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.breakpointStatusGate = Promise.withResolvers();
    return state.paused[0].expiresAtUnixMs;
  });
  const releaseStatus = () =>
    page.evaluate(() => {
      const state = globalThis.__workspaceFixture;
      state.breakpointStatusGate?.resolve();
      state.breakpointStatusGate = null;
    });
  try {
    // Advance the deadline clock while the expiry timer and queue refresh cannot publish it.
    await setBreakpointTime(page, expiresAt + 1);
    await page.evaluate(() => globalThis.__workspaceFixture.releaseBreakpointDetail());
    const focused = workspace.locator(":focus");
    const provisional = workspace.getByText("Time ran out. Checking the exchange outcome…", {
      exact: true,
    });
    await provisional.and(focused).waitFor();
    assert.equal(await editor.count(), 0);

    await expirePause(page, 100);
    await releaseStatus();
    const confirmed = workspace.getByText("Request closed when time ran out.", { exact: true });
    await confirmed.and(focused).waitFor();
  } finally {
    await releaseStatus();
    await setBreakpointTime(page, null);
  }
}

async function checkDecisionWhileLoading(page, workspace, breakpoints, back, decisionId, order) {
  const reject = !order.startsWith("continued");
  await page.evaluate(
    ({ decisionId, reject, delayDecision }) => {
      const state = globalThis.__workspaceFixture;
      state.paused.push({
        ...state.paused[0],
        exchangeId: `loading-decision-${decisionId}`,
        decisionId,
        pathAndQuery: `/loading-decision-${decisionId}`,
        expiresAtUnixMs: Date.now() + 120000,
      });
      state.delayBreakpointDetail = decisionId;
      state.releaseBreakpointDetail = null;
      state.delayLoadingBreakpointDecision = delayDecision ? decisionId : null;
      state.releaseLoadingBreakpointDecision = null;
      state.rejectLoadingBreakpointDecision = reject ? decisionId : null;
    },
    { decisionId, reject, delayDecision: order !== "continued" },
  );
  await breakpoints.click();
  await tabTo(page, back);
  await page.keyboard.press("Enter");
  await workspace.locator("tr:focus").waitFor();
  const row = workspace.locator(`[data-decision-id="${decisionId}"]`);
  await row.waitFor({ state: "visible" });
  await page.keyboard.press("End");
  await row.and(page.locator("tr:focus")).waitFor();
  await page.keyboard.press("Enter");
  await page.waitForFunction(() => globalThis.__workspaceFixture.releaseBreakpointDetail);
  const editor = workspace.locator("paused-exchange");
  if (order === "editor-focus") {
    await releaseDetailWithDelayedStyles(page);
    await editor
      .getByRole("textbox", { name: "Method", exact: true })
      .and(editor.locator(":focus"))
      .waitFor();
    return;
  }
  const name = reject ? "Abort exchange" : "Continue original";
  const action = workspace.getByRole("button", { name, exact: true });
  await tabTo(page, action);
  await page.keyboard.press("Enter");
  if (reject) {
    await page.waitForFunction(
      () => globalThis.__workspaceFixture.releaseLoadingBreakpointDecision,
    );
    const retry = editor.getByRole("button", { name, exact: true });
    if (order === "detail-first") {
      await releaseDetailWithDelayedStyles(page, async () => {
        await editor
          .getByRole("button", { name, exact: true, includeHidden: true })
          .and(editor.locator(":disabled"))
          .waitFor({ state: "attached" });
        await page.evaluate(() => globalThis.__workspaceFixture.releaseLoadingBreakpointDecision());
        await page.waitForFunction(
          () => !document.querySelector("app-shell").breakpoints.decisionBusy,
        );
      });
    } else {
      await page.evaluate(() => globalThis.__workspaceFixture.releaseLoadingBreakpointDecision());
      await action.and(workspace.locator("button:focus")).waitFor();
      await releaseDetailWithDelayedStyles(page, async () => {
        if (order === "focus-moved") {
          await tabTo(page, back);
        } else if (order === "expired-after-detail") {
          await expirePause(page, decisionId);
        }
      });
    }
    if (order === "expired-after-detail") {
      await editor
        .getByText("Request closed when time ran out.", { exact: true })
        .and(editor.locator(":focus"))
        .waitFor();
    } else {
      await editor.getByText(/Decision failed.*Temporary decision failure/).waitFor();
      if (order === "focus-moved") {
        assert.equal(await back.evaluate((element) => element.matches(":focus")), true);
      } else {
        await retry.and(editor.locator(":focus")).waitFor();
      }
    }
    return;
  }
  const outcome = workspace.getByText("Continued with the original message.", { exact: true });
  if (order === "continued-detail-first") {
    await page.waitForFunction(
      () => globalThis.__workspaceFixture.releaseLoadingBreakpointDecision,
    );
    await releaseDetailWithDelayedStyles(page, async () => {
      await page.evaluate(() => globalThis.__workspaceFixture.releaseLoadingBreakpointDecision());
      await page.waitForFunction(
        () => document.querySelector("app-shell").breakpoints.selectedExpired,
      );
      // $whenRendered() also waits for the descendant stylesheet held by this fixture.
      await outcome.waitFor({ state: "attached" });
    });
  }
  await outcome.and(workspace.locator(":focus")).waitFor();
  if (order === "continued") {
    await page.evaluate(() => globalThis.__workspaceFixture.releaseBreakpointDetail());
  }
  await page.waitForFunction(
    () => !document.querySelector("app-shell").breakpoints.selectedDetailLoading,
  );
  assert.equal(await outcome.evaluate((element) => element.matches(":focus")), true);
}

async function expirePause(page, decisionId) {
  await page.evaluate((decisionId) => {
    const state = globalThis.__workspaceFixture;
    const index = state.paused.findIndex((item) => item.decisionId === decisionId);
    const [pause] = state.paused.splice(index, 1);
    state.breakpointOutcomes.push({ ...pause, kind: "timed-out" });
  }, decisionId);
  await page.waitForFunction(() => document.querySelector("app-shell").breakpoints.selectedExpired);
}

async function releaseDetailWithDelayedStyles(page, whileHidden) {
  const stylesheet = /\/paused-exchange-[^/]+\.css$/;
  let releaseStyles;
  const stylesReady = new Promise((resolve) => {
    releaseStyles = resolve;
  });
  const holdStyles = async (route) => {
    await stylesReady;
    await route.fallback();
  };
  await page.route(stylesheet, holdStyles);
  try {
    await page.evaluate(() => globalThis.__workspaceFixture.releaseBreakpointDetail());
    await page.waitForFunction(() => {
      const editor = document.querySelector("app-shell").breakpoints.pausedEditor;
      return editor && getComputedStyle(editor).visibility === "hidden";
    });
    await whileHidden?.();
  } finally {
    releaseStyles();
    await page.unroute(stylesheet, holdStyles);
  }
}

async function checkPausedSourceNavigation(page, workspace, path) {
  const source = workspace.getByRole("button", { name: "Show in Traffic", exact: true });
  const navigation = (view) => page.locator(`a[data-view="${view}"][aria-current="page"]`);
  await path.fill("/reviewed");
  await page.evaluate(() => {
    globalThis.__workspaceFixture.evictedIds = ["first"];
  });
  await source.click();
  await workspace.getByText(/Could not open this exchange in Traffic/).waitFor();
  await navigation("breakpoints").waitFor();
  assert.equal(await source.evaluate((element) => element.matches(":focus")), true);
  assert.equal(await path.inputValue(), "/reviewed");

  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.evictedIds = [];
    const invoke = window.__TAURI_INTERNALS__.invoke;
    window.__TAURI_INTERNALS__.invoke = async (command, args) => {
      if (command === "session_detail" && args.id === "first") {
        window.__TAURI_INTERNALS__.invoke = invoke;
        await new Promise((resolve) => (state.releaseBreakpointSource = resolve));
      }
      return invoke(command, args);
    };
  });
  await source.click();
  await page.waitForFunction(() => globalThis.__workspaceFixture.releaseBreakpointSource);
  await path.focus();
  await page.evaluate(() => globalThis.__workspaceFixture.releaseBreakpointSource());
  await workspace.getByText("Checking Traffic…", { exact: true }).waitFor({ state: "hidden" });
  await navigation("breakpoints").waitFor();
  assert.equal(await path.evaluate((element) => element.matches(":focus")), true);

  const trafficSearch = page.locator('traffic-workspace input[name="search"]');
  await page.locator('a[data-view="traffic"]').click();
  await trafficSearch.fill("second");
  await page.waitForFunction(
    () => document.querySelector("app-shell").traffic.liveFilter === "second",
  );
  const firstRow = page.locator('traffic-workspace tr[data-session-id="first"]');
  await firstRow.waitFor({ state: "hidden" });
  await page.locator('a[data-view="breakpoints"]').click();
  await navigation("breakpoints").waitFor();
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    const traffic = document.querySelector("app-shell").traffic;
    const reveal = traffic.revealSession.bind(traffic);
    state.deferFocus = true;
    state.focusPending = false;
    traffic.revealSession = async (...args) => {
      state.breakpointSourceRevealFinished = false;
      try {
        return await reveal(...args);
      } finally {
        state.breakpointSourceRevealFinished = true;
      }
    };
  });
  await source.click();
  await page.waitForFunction(() => globalThis.__workspaceFixture.focusPending);
  await page.locator('a[data-view="breakpoints"]').click();
  await navigation("breakpoints").waitFor();
  await page.evaluate(() => globalThis.__workspaceFixture.releaseFocus());
  await page.waitForFunction(() => globalThis.__workspaceFixture.breakpointSourceRevealFinished);
  assert.equal(await trafficSearch.inputValue(), "second");
  assert.equal(await path.inputValue(), "/reviewed");

  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.deferFocus = true;
    state.focusPending = false;
  });
  await source.click();
  await navigation("traffic").waitFor();
  await page.waitForFunction(() => globalThis.__workspaceFixture.focusPending);
  const secondRow = page.locator('traffic-workspace tr[data-session-id="second"]');
  await secondRow.click();
  await page.waitForFunction(
    () => document.querySelector("app-shell").traffic.selectedSessionId === "second",
  );
  await page.evaluate(() => globalThis.__workspaceFixture.releaseFocus());
  await page.waitForFunction(() => globalThis.__workspaceFixture.breakpointSourceRevealFinished);
  assert.equal(await trafficSearch.inputValue(), "second");
  assert.equal(await firstRow.count(), 0);
  assert.equal(await secondRow.getAttribute("aria-selected"), "true");

  await page.locator('a[data-view="breakpoints"]').click();
  await navigation("breakpoints").waitFor();
  assert.equal(await path.inputValue(), "/reviewed");
  await source.click();
  await navigation("traffic").waitFor();
  await page.waitForFunction(
    () => document.querySelector("app-shell").traffic.selectedSessionId === "first",
  );
}

async function checkPausedIdentityLayout(editor, expired = false) {
  await editor.getByRole("textbox", { name: "Status", exact: true }).waitFor({ state: "visible" });
  const layout = await editor.evaluate((element, expired) => {
    const shadow = element.shadowRoot;
    const title = shadow.querySelector(".paused-card-title h2");
    const fields = shadow.querySelector(".paused-fields").getBoundingClientRect();
    const status = shadow.querySelector(".paused-status input").getBoundingClientRect();
    const action = shadow.querySelector(".paused-actions button").getBoundingClientRect();
    const feedback = shadow
      .querySelector(expired ? ".pause-outcome" : ".pause-deadline")
      .getBoundingClientRect();
    const inViewport = (item) =>
      item.height > 0 &&
      item.width > 0 &&
      item.top >= 0 &&
      item.left >= 0 &&
      item.right <= innerWidth + 1 &&
      item.bottom <= innerHeight + 1;
    return {
      truncated: title.scrollWidth > title.clientWidth,
      fieldVisible:
        inViewport(status) && status.top >= fields.top && status.bottom <= fields.bottom,
      feedbackVisible: inViewport(feedback),
      actionVisible: inViewport(action),
      fieldsHeight: fields.height,
    };
  }, expired);
  assert.equal(layout.truncated, true, "The long request identity was not constrained");
  assert.equal(layout.fieldVisible, true, "The long request identity displaced the status field");
  assert.equal(layout.feedbackVisible, true, "The long request identity displaced pause feedback");
  assert.equal(layout.actionVisible, true, "The long request identity displaced the decision");
  return layout.fieldsHeight;
}

async function checkLongPausedIdentity(page, root, editor, address, width) {
  const button = editor.getByRole("button", { name: "Show full URL", exact: true });
  await button.waitFor({ state: "visible" });
  assert.equal(await editor.getByRole("heading", { level: 2 }).textContent(), "POST " + address);
  const fieldsHeight = await checkPausedIdentityLayout(editor);
  await tabTo(page, button);
  await page.keyboard.press("Enter");
  const disclosure = editor.getByRole("dialog", { name: "Full URL", exact: true });
  await disclosure.waitFor({ state: "visible" });
  const field = disclosure.getByRole("textbox", { name: "Full URL", exact: true });
  assert.equal(await field.evaluate((element) => element.matches(":focus")), true);
  assert.equal(await field.inputValue(), "https://" + address);
  assert.deepEqual(
    await field.evaluate((element) => ({
      caret: element.selectionStart,
      scrollTop: element.scrollTop,
      scrollLeft: element.scrollLeft,
    })),
    { caret: 0, scrollTop: 0, scrollLeft: 0 },
    "Opening the long URL should reveal its beginning",
  );
  assert.equal(
    await field.evaluate((element) => element.scrollHeight > element.clientHeight),
    true,
  );
  assert.equal(await checkPausedIdentityLayout(editor), fieldsHeight);
  if (width === "compact") {
    await tabTo(page, disclosure.getByRole("button", { name: "Copy URL", exact: true }));
    await page.keyboard.press("Enter");
    await disclosure
      .getByRole("status")
      .filter({ hasText: "URL copied." })
      .waitFor({ state: "visible" });
    assert.equal(await page.evaluate(() => navigator.clipboard.readText()), "https://" + address);
    await page.screenshot({
      path: resolve(root, "../../../target/ui-check/breakpoints-url-compact.png"),
    });
    await page.keyboard.press("Escape");
  } else {
    await tabTo(page, disclosure.getByRole("button", { name: "Close", exact: true }));
    await page.keyboard.press("Enter");
  }
  await disclosure.waitFor({ state: "hidden" });
  await editor.locator(".paused-url-trigger:focus").waitFor({ state: "visible" });
}

async function checkExpiredEditorFocus(page) {
  await page.goto("https://workspace.test/");
  await page.waitForFunction(() => document.querySelector("app-shell")?.traffic?.queryLoaded);
  const start = Date.now();
  await setBreakpointTime(page, start);
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.paused = ["request-head", "response-message", "request-head", "request-head"].map(
      (phase, index) => ({
        exchangeId: String(index + 1).padStart(32, "0"),
        decisionId: index + 1,
        method: "GET",
        scheme: "https",
        host: "api.example.test",
        port: 443,
        pathAndQuery: "/checkout",
        phase,
        status: phase.startsWith("response") ? 200 : null,
        caller: "checkout.exe",
        callerInstance: index === 3 ? "checkout-instance" : null,
        expiresAtUnixMs: Date.now() + (index + 1) * 30_000,
        matchedRules: [],
      }),
    );
    const invoke = window.__TAURI_INTERNALS__.invoke;
    window.__TAURI_INTERNALS__.invoke = async (command, args) => {
      const result = await invoke(command, args);
      if (command === "breakpoint_detail" && result.phase === "response-message") {
        result.bodyHex = "7b 7d";
        result.bodySize = 2;
      }
      return result;
    };
  });

  const workspace = page.locator("breakpoint-workspace");
  const editor = workspace.locator("paused-exchange");
  const back = workspace.getByRole("button", { name: "Back to paused traffic", exact: true });
  const method = editor.getByRole("textbox", { name: "Method", exact: true });
  const outcome = editor.locator(".pause-outcome");
  const activate = async (id) => {
    await tabTo(page, workspace.locator(`[data-decision-id="${id}"]`));
    await page.keyboard.press("Enter");
  };
  await tabTo(page, page.locator('a[data-view="breakpoints"]'));
  await page.keyboard.press("Enter");
  await activate(1);
  await typeValue(page, method, "POST");
  const send = editor.getByRole("button", { name: "Send edited request", exact: true });
  await tabTo(page, send);
  await setBreakpointTime(page, start + 30_001);
  await outcome.and(editor.locator(":focus")).waitFor({ state: "visible" });
  assert.equal(await send.isDisabled(), true);
  await tabTo(page, back);
  await page.keyboard.press("Enter");

  await activate(2);
  const body = editor.locator("paused-body-editor");
  await tabTo(page, body.getByRole("button", { name: "Expand editor" }));
  await page.keyboard.press("Enter");
  const expanded = body.locator("editor-surface dialog:modal");
  await expanded.waitFor({ state: "visible" });
  const expandedFeedback = body.locator(".paused-expanded-feedback");
  const continueExpanded = expandedFeedback.getByRole("button", {
    name: "Continue original",
    exact: true,
  });
  await tabTo(page, continueExpanded);
  await setBreakpointTime(page, start + 60_001);
  await expandedFeedback
    .getByRole("status")
    .and(editor.locator(":focus"))
    .waitFor({ state: "visible" });
  assert.equal(await continueExpanded.isDisabled(), true);
  await page.keyboard.press("Escape");
  await tabTo(page, back);
  await page.keyboard.press("Enter");

  await activate(3);
  await typeValue(page, method, "PATCH");
  await setBreakpointTime(page, start + 90_001);
  await outcome.waitFor({ state: "visible" });
  assert.equal(await method.evaluate((element) => element.matches(":focus")), true);
  assert.equal(await method.inputValue(), "PATCH");
  await tabTo(page, back);
  await page.keyboard.press("Enter");

  await activate(4);
  const processShortcut = workspace.getByRole("button", {
    name: "Break on this process instance…",
    exact: true,
  });
  await tabTo(page, processShortcut);
  await setBreakpointTime(page, start + 120_001);
  await outcome.and(editor.locator(":focus")).waitFor({ state: "visible" });
  await processShortcut.waitFor({ state: "hidden" });
}

async function checkExpiredRowFocus(page, workspace, editor) {
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.paused.push({
      ...state.paused[0],
      exchangeId: "00000000000000000000000000000063",
      decisionId: 99,
      pathAndQuery: "/expires-before-focus",
      expiresAtUnixMs: Date.now() + 1000,
    });
  });
  const back = workspace.getByRole("button", { name: "Back to paused traffic", exact: true });
  await tabTo(page, back);
  await page.keyboard.press("Enter");
  const stale = workspace.locator('[data-decision-id="99"]');
  const first = workspace.locator('[data-decision-id="1"]:focus');
  await stale.waitFor({ state: "visible" });
  await first.waitFor({ state: "visible" });
  await page.keyboard.press("Control+End");
  await workspace.locator('[data-decision-id="99"]:focus').waitFor({ state: "visible" });
  await stale.evaluate((row) => {
    const state = globalThis.__workspaceFixture;
    const expiresAt = state.paused.find((item) => item.decisionId === 99).expiresAtUnixMs;
    const previous = Date.now;
    state.paused = state.paused.filter((item) => item.decisionId !== 99);
    // Advance the deadline in the same event turn, before polling can remove the row.
    Date.now = () => expiresAt + 1;
    try {
      row.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
    } finally {
      Date.now = previous;
    }
  });
  await workspace.evaluate((element) => element.$whenRendered());
  assert.equal(
    await editor.isVisible(),
    false,
    "Activating the expired row opened the previously inspected exchange",
  );
  await first.waitFor({ state: "visible" });
  const expiresAt = await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    const expiresAtUnixMs = Date.now() + 1000;
    state.paused.push({
      ...state.paused[0],
      exchangeId: "00000000000000000000000000000062",
      decisionId: 98,
      pathAndQuery: "/expires-while-focused",
      expiresAtUnixMs,
    });
    return expiresAtUnixMs;
  });
  const expiring = workspace.locator('[data-decision-id="98"]');
  await expiring.waitFor({ state: "visible" });
  await page.keyboard.press("Control+End");
  await workspace.locator('[data-decision-id="98"]:focus').waitFor({ state: "visible" });
  await setBreakpointTime(page, expiresAt + 1);
  await expiring.waitFor({ state: "detached" });
  await first.waitFor({ state: "visible" });
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.paused = state.paused.filter((item) => item.decisionId !== 98);
  });
  await page.keyboard.press("Enter");
  await editor
    .getByRole("textbox", { name: "Header value 1", exact: true })
    .waitFor({ state: "visible" });
}

async function checkBreakpointSavedResponse(page, root, workspace, editor) {
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    state.breakpointSavedFixture = {
      fail: true,
      assets: [
        { id: "checkout-fallback", revision: 2, status: 503, bodyBytes: 3 },
        { id: "large-fallback", revision: 1, status: 500, bodyBytes: 4 * 1024 * 1024 + 1 },
      ],
      automation: {
        generation: 0,
        diagnostics: [],
        candidateCount: 0,
        historyCount: 0,
        rules: [
          {
            id: "checkout-fallback-rule",
            displayName: "Checkout fallback",
            request: { responseAsset: "checkout-fallback@2" },
          },
          {
            id: "large-fallback-rule",
            displayName: "Oversize response",
            request: { responseAsset: "large-fallback@1" },
          },
        ],
      },
    };
    const pause = {
      exchangeId: "00000000000000000000000000000003",
      decisionId: 3,
      method: "GET",
      scheme: "https",
      host: "api.example.test",
      port: 443,
      pathAndQuery: "/saved-checkout",
      phase: "request-head",
      status: null,
      caller: "checkout.exe",
      expiresAtUnixMs: Date.now() + 120000,
      matchedRules: [],
    };
    state.paused.push(pause, {
      ...pause,
      exchangeId: "00000000000000000000000000000004",
      decisionId: 4,
      pathAndQuery: "/saved-checkout-expiry",
    });
  });
  try {
    await page.setViewportSize({ width: 800, height: 600 });
    const back = workspace.getByRole("button", { name: "Back to paused traffic", exact: true });
    await tabTo(page, back);
    await page.keyboard.press("Enter");
    const row = workspace.locator('[data-decision-id="3"]');
    await tabTo(page, row);
    await page.keyboard.press("Enter");
    await checkManagedRequestHost(editor);
    const respond = editor.getByRole("button", { name: "Respond locally", exact: true });
    await tabTo(page, respond);
    const bodyEditor = editor.locator("paused-body-editor");
    const editorsBefore = await bodyEditor.count();
    assert.equal(editorsBefore, 0, "A header-only breakpoint allocated a body editor");
    await page.keyboard.press("Enter");
    const requestSide = editor.getByRole("radio", { name: "Request", exact: true });
    const responseSide = editor.getByRole("radio", { name: "Response", exact: true });
    const localReply = editor.getByRole("region", { name: "Respond locally" });
    await localReply.waitFor({ state: "visible" });
    assert.equal(await responseSide.isChecked(), true, "Opening a local reply selects Response");
    await responseSide.focus();
    await page.keyboard.press("ArrowLeft");
    await editor.getByText("At breakpoint", { exact: true }).waitFor({ state: "visible" });
    await editor
      .locator('message-inspector[side="request"]')
      .getByRole("button", { name: "Headers", exact: true })
      .waitFor({ state: "visible" });
    await localReply.waitFor({ state: "hidden" });
    await page.keyboard.press("ArrowRight");
    await localReply.waitFor({ state: "visible" });
    const choose = editor.getByRole("button", { name: "Use saved response…" });
    await tabTo(page, choose);
    await page.keyboard.press("Enter");
    const choices = editor.getByRole("combobox", { name: "Saved response" });
    await tabTo(page, choices);
    assert.equal(
      await choices
        .getByRole("option", { name: /Oversize response.*exceeds pause limit/ })
        .evaluate((option) => option.disabled),
      true,
    );
    await page.keyboard.press("ArrowDown");
    assert.equal(await choices.inputValue(), "checkout-fallback@2");
    const load = editor.getByRole("button", { name: "Load saved response" });
    await tabTo(page, load);
    await page.keyboard.press("Enter");
    await editor.getByText("The response body is unavailable.").waitFor({ state: "visible" });
    assert.equal(
      await editor.getByRole("textbox", { name: "Status", exact: true }).inputValue(),
      "200",
    );
    await page.evaluate(() => {
      globalThis.__workspaceFixture.breakpointSavedFixture.fail = false;
    });
    await tabTo(page, load);
    await page.keyboard.press("Enter");
    await editor.getByText(/Loaded Checkout fallback/).waitFor({ state: "visible" });
    assert.equal(
      await editor.getByRole("textbox", { name: "Status", exact: true }).inputValue(),
      "503",
    );
    assert.equal(
      await editor
        .getByRole("textbox", { name: "Header value 1 hex bytes", exact: true })
        .inputValue(),
      "80 ff",
    );
    assert.equal(
      await page.evaluate(() => globalThis.__workspaceFixture.breakpointDecisions.length),
      1,
      "Loading a saved response answered the paused request before operator review",
    );
    await page.screenshot({
      path: resolve(root, "../../../target/ui-check/breakpoints-local-compact.png"),
    });
    await bodyEditor.scrollIntoViewIfNeeded();
    const bodyHost = bodyEditor.locator(".monaco-editor-host[data-editor-ready]");
    await bodyHost.waitFor({ state: "visible" });
    await checkMonacoIcons(bodyHost);
    const models = await bodyEditor.evaluateHandle((element) => element.monaco.editor);
    const editorsVisible = await models.evaluate((api) => api.getModels().length);
    assert.equal(editorsVisible, 1, "The selected draft allocated more than one body editor");
    const backToRequest = editor.getByRole("button", {
      name: "Back to paused request",
      exact: true,
    });
    await tabTo(page, backToRequest);
    await page.keyboard.press("Enter");
    await bodyEditor.waitFor({ state: "detached" });
    assert.equal(
      await requestSide.isChecked(),
      true,
      "Returning to the paused request selects Request",
    );
    assert.equal(
      await models.evaluate((api) => api.getModels().length),
      0,
      "Closing the body editor retained its model",
    );
    await models.dispose();
    await tabTo(page, respond);
    await page.keyboard.press("Enter");
    assert.equal(
      await editor.getByRole("textbox", { name: "Status", exact: true }).inputValue(),
      "503",
    );
    await tabTo(page, editor.getByRole("textbox", { name: "Status", exact: true }));
    await page.keyboard.press("Control+Enter");
    await editor
      .getByRole("status")
      .filter({ hasText: /upstream server was skipped/ })
      .waitFor({ state: "visible" });
    const decision = await page.evaluate(() =>
      globalThis.__workspaceFixture.breakpointDecisions.at(-1),
    );
    assert.equal(decision.correlation.decisionId, 3);
    assert.deepEqual(decision.action, {
      action: "respond-locally",
      head: {
        status: 503,
        headers: [
          { name: "x-source", value: [128, 255] },
          { name: "x-source", value: [65] },
          {
            name: "Content-Type",
            value: Array.from(new TextEncoder().encode("application/octet-stream")),
          },
        ],
      },
      body: [255, 0, 128],
    });
    await checkSavedResponseExpiry(page, workspace, editor);
    return { editorsBefore, editorsVisible };
  } finally {
    await page.evaluate(() => delete globalThis.__workspaceFixture.breakpointSavedFixture);
  }
}

async function checkSavedResponseExpiry(page, workspace, editor) {
  await workspace.getByRole("button", { name: "Back to paused traffic", exact: true }).click();
  await workspace.locator('[data-decision-id="4"]').click();
  await editor.getByRole("button", { name: "Respond locally", exact: true }).click();
  const status = editor.getByRole("textbox", { name: "Status", exact: true });
  await status.fill("202");
  await editor.getByRole("button", { name: "Use saved response…" }).click();
  await editor
    .getByRole("combobox", { name: "Saved response" })
    .selectOption("checkout-fallback@2");
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    const gate = Promise.withResolvers();
    const invoke = window.__TAURI_INTERNALS__.invoke;
    window.__TAURI_INTERNALS__.invoke = async (command, args) => {
      const result = await invoke(command, args);
      if (command === "breakpoint_saved_response") await gate.promise;
      return result;
    };
    state.releaseSavedResponse = () => {
      window.__TAURI_INTERNALS__.invoke = invoke;
      delete state.releaseSavedResponse;
      gate.resolve();
    };
  });
  try {
    await editor.getByRole("button", { name: "Replace local draft" }).click();
    const loading = editor.getByText("Loading the selected response…", { exact: true });
    await loading.waitFor({ state: "visible" });
    const expiresAt = await page.evaluate(() => {
      const state = globalThis.__workspaceFixture;
      const pause = state.paused.find((item) => item.decisionId === 4);
      state.paused = state.paused.filter((item) => item !== pause);
      state.breakpointOutcomes.push({
        decisionId: pause.decisionId,
        exchangeId: pause.exchangeId,
        phase: pause.phase,
        kind: "timed-out",
      });
      return pause.expiresAtUnixMs;
    });
    await setBreakpointTime(page, expiresAt + 1);
    await editor
      .getByText("Request closed when time ran out.", { exact: true })
      .filter({ visible: true })
      .waitFor();
    await loading.waitFor({ state: "hidden" });
    await page.evaluate(() => globalThis.__workspaceFixture.releaseSavedResponse());
    await editor.evaluate((element) => element.$whenRendered());
    assert.equal(
      await status.inputValue(),
      "202",
      "A late saved response replaced an expired draft",
    );
    assert.equal(await editor.getByText(/Loaded Checkout fallback/).isVisible(), false);
  } finally {
    await page.evaluate(() => globalThis.__workspaceFixture.releaseSavedResponse?.());
  }
}
