import assert from "node:assert/strict";

export async function checkBreakpointShortcut(page) {
  const oldSize = page.viewportSize();
  const monacoUrl = "https://workspace.test/monaco.js";
  const monacoLoad = Promise.withResolvers();
  const delayMonaco = async (route) => {
    await monacoLoad.promise;
    await route.fallback();
  };
  await page.setViewportSize({ width: 800, height: 600 });
  await page.route(monacoUrl, delayMonaco);
  try {
    await page.goto("https://workspace.test/");
    await page.waitForFunction(() => document.querySelector("app-shell")?.traffic?.queryLoaded);
    await page.evaluate(async () => {
      const state = globalThis.__workspaceFixture;
      state.lifecycle = "running";
      state.breakpointDecisions = [];
      state.paused = [
        "response-head",
        "request-head",
        "response-message",
        "response-message",
        "response-message",
      ].map((phase, index) => ({
        exchangeId: String(index + 1).padStart(32, "0"),
        decisionId: index + 1,
        method: "GET",
        scheme: "https",
        host: "api.example.test",
        port: 443,
        pathAndQuery: "/checkout",
        phase,
        status: phase.startsWith("response") ? 503 : null,
        caller: "checkout.exe",
        expiresAtUnixMs: Date.now() + 120000,
        matchedRules: [],
      }));
      const invoke = window.__TAURI_INTERNALS__.invoke;
      window.__TAURI_INTERNALS__.invoke = async (command, args) => {
        if (command === "decide_desktop_breakpoint" && state.rejectNextBreakpointDecision) {
          state.rejectNextBreakpointDecision = false;
          await new Promise((resolve) => {
            state.releaseRejectedBreakpointDecision = resolve;
          });
          throw new Error("Temporary decision failure");
        }
        const result = await invoke(command, args);
        if (command === "breakpoint_detail" && result.phase === "response-head") {
          result.responseHead.headers = Array.from({ length: 24 }, (_, index) => ({
            name: "x-field-" + (index + 1),
            value: [65],
          }));
          result.responseHead.headers.push({ name: "Content-Length", value: [48] });
        }
        if (command === "breakpoint_detail" && result.phase === "response-message") {
          if (args.correlation.decisionId === 3) {
            result.bodyHex = "ef bb bf ef bb bf 7b 7d";
            result.bodySize = 8;
          } else {
            result.contentType = "application/x-www-form-urlencoded";
            result.responseHead.headers = [
              {
                name: "Content-Type",
                value: Array.from(new TextEncoder().encode(result.contentType)),
              },
            ];
            const body = new TextEncoder().encode("q=one+two&other=%2f");
            result.bodyHex = Array.from(body, (byte) => byte.toString(16).padStart(2, "0")).join(
              " ",
            );
            result.bodySize = body.length;
          }
        }
        return result;
      };
      await document.querySelector("app-shell").refreshStatus();
    });
    await page.locator('a[data-view="breakpoints"]').click();
    const workspace = page.locator("breakpoint-workspace");
    const editor = workspace.locator("paused-exchange");
    const row = (id) => workspace.locator('[data-decision-id="' + id + '"]');
    const back = workspace.getByRole("button", { name: "Back to paused traffic" });
    const decisions = () => page.evaluate(() => globalThis.__workspaceFixture.breakpointDecisions);
    const beginRejectedDecision = async (button) => {
      await page.evaluate(() => {
        const state = globalThis.__workspaceFixture;
        state.releaseRejectedBreakpointDecision = null;
        state.rejectNextBreakpointDecision = true;
      });
      await button.press("Enter");
      await page.waitForFunction(
        () => globalThis.__workspaceFixture.releaseRejectedBreakpointDecision,
      );
      await button.and(editor.locator(":disabled")).waitFor();
    };
    const rejectDecision = async (button, feedback, nextFocus = button) => {
      await beginRejectedDecision(button);
      if (nextFocus !== button) await nextFocus.focus();
      await page.evaluate(() => globalThis.__workspaceFixture.releaseRejectedBreakpointDecision());
      await feedback.getByText(/Decision failed.*Temporary decision failure/).waitFor();
      await workspace.evaluate((element) => element.$whenRendered());
      await nextFocus.and(editor.locator(":focus")).waitFor();
    };
    await row(1).click();
    const firstValue = editor.getByRole("textbox", { name: "Header value 1", exact: true });
    assert.equal(
      await editor
        .getByRole("textbox", { name: "Header value 25", exact: true })
        .getAttribute("readonly"),
      "",
    );
    await firstValue.press("Control+Enter");
    assert.equal((await decisions()).length, 0, "A clean request must remain paused");
    await firstValue.fill("reviewed");
    const send = editor.getByRole("button", { name: "Send edited response", exact: true });
    assert.equal(await send.getAttribute("aria-keyshortcuts"), "Control+Enter");
    assert.equal(await send.locator("kbd").isVisible(), true);
    await editor.getByRole("button", { name: "Show full URL" }).click();
    const fullUrl = editor.getByRole("textbox", { name: "Full URL" });
    await fullUrl.press("Control+Enter");
    assert.equal((await decisions()).length, 0, "Reading the full URL submitted the draft");
    await fullUrl.press("Escape");
    await firstValue.dispatchEvent("keydown", { key: "Enter", ctrlKey: true, repeat: true });
    await firstValue.dispatchEvent("keydown", { key: "Enter", ctrlKey: true, isComposing: true });
    await firstValue.press("Control+Shift+Enter");
    await workspace.getByRole("tab", { name: /^Rules/ }).click();
    const newRule = workspace.getByRole("button", { name: "New rule", exact: true });
    await newRule.click();
    const rule = workspace.getByRole("dialog", { name: "New breakpoint rule" });
    await rule.getByLabel("Rule name").press("Control+Enter");
    await rule.getByRole("button", { name: "Cancel", exact: true }).click();
    await workspace.getByRole("tab", { name: /^Paused traffic/ }).click();
    await back.click();
    await row(2).press("Control+Enter");
    assert.equal((await decisions()).length, 0, "Another surface submitted the draft");
    await row(1).click();
    const status = editor.getByLabel("Status", { exact: true });
    await status.fill("101");
    await status.press("Control+Enter");
    await editor.getByText("Enter a response status from 200 through 599.").waitFor();
    assert.equal((await decisions()).length, 0);
    await status.fill("503");
    const feedback = editor.locator(".paused-feedback");
    await rejectDecision(send, feedback, editor.getByRole("button", { name: "Show full URL" }));
    await rejectDecision(send, feedback);
    assert.equal(await firstValue.inputValue(), "reviewed");
    assert.equal((await decisions()).length, 0);
    await page.keyboard.press("Enter");
    await row(1).waitFor({ state: "detached" });
    const [response] = await decisions();
    assert.equal(response.correlation.decisionId, 1);
    assert.equal(response.action.action, "replace-response-head");
    assert.equal(response.action.head.headers.length, 25);
    assert.equal(Buffer.from(response.action.head.headers[0].value).toString(), "reviewed");

    await back.click();
    await row(2).click();
    await editor.getByRole("button", { name: "Respond locally", exact: true }).click();
    const localStatus = editor.getByLabel("Status", { exact: true });
    await localStatus.fill("202");
    await localStatus.press("Control+Enter");
    await row(2).waitFor({ state: "detached" });
    const local = (await decisions())[1];
    assert.equal(local.correlation.decisionId, 2);
    assert.equal(local.action.action, "respond-locally");
    assert.equal(local.action.head.status, 202);

    await back.click();
    await row(3).click();
    const body = editor.locator("paused-body-editor");
    await body.getByRole("button", { name: "Expand editor" }).click();
    const fallback = body.getByRole("textbox", { name: "Body text", exact: true });
    await fallback.press("End");
    await page.keyboard.press("Shift+ArrowLeft");
    monacoLoad.resolve();
    await body.locator(".monaco-editor-host[data-editor-ready]").waitFor();
    await body.locator(".monaco-editor :focus").waitFor({ state: "attached" });
    await page.keyboard.press("Shift+ArrowLeft");
    await page.keyboard.type("42");
    const expandedSend = body.getByRole("button", { name: "Send edited response", exact: true });
    await rejectDecision(expandedSend, body.locator(".paused-expanded-feedback"));
    assert.equal((await decisions()).length, 2);
    await body.evaluate((element) => element.focusEditor());
    await page.keyboard.press("Control+Enter");
    await row(3).waitFor({ state: "detached" });
    const final = await decisions();
    assert.equal(final.length, 3);
    assert.equal(final[2].correlation.decisionId, 3);
    assert.equal(Buffer.from(final[2].action.body).toString(), "\uFEFF\uFEFF42");

    await body.getByRole("button", { name: "Return to panel" }).click();
    await back.click();
    await row(4).click();
    await body.getByRole("button", { name: "Expand editor" }).click();
    const form = body.locator("query-editor summary");
    await form.press("Enter");
    const formValue = body.getByRole("textbox", { name: "Form field value 1", exact: true });
    await formValue.fill("new value");
    await formValue.press("Control+Enter");
    await row(4).waitFor({ state: "detached" });
    const formDecision = (await decisions())[3];
    assert.equal(formDecision.correlation.decisionId, 4);
    assert.equal(Buffer.from(formDecision.action.body).toString(), "q=new+value&other=%2f");

    const returnToPanel = body.getByRole("button", { name: "Return to panel" });
    await returnToPanel.click();
    await back.click();
    await workspace.evaluate(async (element) => {
      globalThis.__workspaceFixture.paused[0].expiresAtUnixMs = Date.now() + 6000;
      await element.refreshBreakpoints();
    });
    await row(5).click();
    await body.getByRole("button", { name: "Expand editor" }).click();
    const expanded = body.locator(".paused-expanded-feedback");
    await beginRejectedDecision(expanded.getByRole("button", { name: "Continue original" }));
    await expanded
      .getByText(/Time ran out/)
      .and(editor.locator(":focus"))
      .waitFor();
    await returnToPanel.focus();
    await page.evaluate(() => globalThis.__workspaceFixture.releaseRejectedBreakpointDecision());
    await expanded.getByText(/Decision failed.*Temporary decision failure/).waitFor();
    assert.equal(await returnToPanel.evaluate((element) => element.matches(":focus")), true);
    await returnToPanel.click();
  } finally {
    monacoLoad.resolve();
    await page.unroute(monacoUrl, delayMonaco);
    if (oldSize) await page.setViewportSize(oldSize);
  }
}
