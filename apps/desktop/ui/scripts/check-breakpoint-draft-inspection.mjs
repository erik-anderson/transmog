import assert from "node:assert/strict";
import { resolve } from "node:path";
import { tabTo } from "./check-breakpoint-editing.mjs";

export async function checkBreakpointDraftInspection(page, root) {
  const viewport = page.viewportSize();
  const original = [
    "{",
    '  "big": 9007199254740993,',
    '  "dup": "keep", "dup": "before",',
    '  "items": [',
    Array.from({ length: 80 }, (_, index) => `    ${index}`).join(",\r\n"),
    "  ]",
    "}",
    "",
  ].join("\r\n");
  const edited = original.replace('"before"', '"after"');
  try {
    await page.setViewportSize({ width: 960, height: 720 });
    await page.goto("https://workspace.test/");
    await page.waitForFunction(() => document.querySelector("app-shell")?.traffic?.queryLoaded);
    await page.evaluate(async (original) => {
      const state = globalThis.__workspaceFixture;
      state.lifecycle = "running";
      state.breakpointDecisions = [];
      state.breakpointOutcomes = [];
      state.paused = [
        {
          exchangeId: "00000000000000000000000000000001",
          decisionId: 1,
          phase: "request-message",
          method: "POST",
          scheme: "https",
          host: "api.example.test",
          port: 443,
          pathAndQuery: "/checkout?flag=%2f",
          caller: "client.exe",
          expiresAtUnixMs: Date.now() + 120000,
          matchedRules: [],
        },
      ];
      const bytes = (value) => Array.from(new TextEncoder().encode(value));
      const header = (name, value) => ({ name, value: bytes(value) });
      const invoke = window.__TAURI_INTERNALS__.invoke;
      window.__TAURI_INTERNALS__.invoke = async (command, args) => {
        const result = await invoke(command, args);
        if (command === "breakpoint_detail") {
          result.requestHead.headers = [
            header("Content-Type", "application/json"),
            header("Authorization", "Bearer original-private-value"),
            header("Content-Encoding", "gzip"),
            header("Content-Length", "74"),
          ];
          result.draftRedactedHeaderNames = ["authorization"];
          result.bodyHex = bytes(original)
            .map((byte) => byte.toString(16).padStart(2, "0"))
            .join("");
          result.bodySize = bytes(original).length;
          result.wireBodySize = 74;
          result.bodyEncodings = ["gzip"];
        }
        return result;
      };
      await document.querySelector("app-shell").refreshStatus();
    }, original);
    await page.locator('a[data-view="breakpoints"]').click();
    const workspace = page.locator("breakpoint-workspace");
    const editor = workspace.locator("paused-exchange");
    const inspector = editor.locator('message-inspector[pane="breakpoint-current"]');
    const sourceViewer = inspector.locator("body-source-viewer");
    const sourceEditor = sourceViewer.locator(".source-code-host .monaco-editor");
    const sourceFallback = sourceViewer.locator(".source-fallback");
    const sourceTab = inspector.getByRole("button", { name: "Source", exact: true });
    const fieldsTab = inspector.getByRole("button", { name: "Fields", exact: true });
    const bodyViewer = inspector.getByRole("combobox", { name: "Body viewer" });
    const duplicates = inspector
      .getByRole("treeitem")
      .filter({ has: page.getByText("dup", { exact: true }) });
    const editValue = inspector.getByRole("button", { name: "Edit value", exact: true });
    const dialog = inspector.getByRole("dialog", { name: "Edit JSON value", exact: true });
    const input = dialog.getByRole("textbox", { name: "JSON value for dup", exact: true });
    const apply = dialog.getByRole("button", { name: "Apply to draft" });
    const send = editor.locator('.paused-footer button[data-breakpoint-send="edited"]');
    async function openDraft(decisionId, readFallback) {
      await workspace.locator(`[data-decision-id="${decisionId}"]`).click();
      await editor
        .getByRole("textbox", { name: "Header value 2", exact: true })
        .fill("Bearer edited-private-value");
      await editor.getByRole("button", { name: "Inspect", exact: true }).click();
      await inspector.getByRole("button", { name: "Body", exact: true }).click();
      const expectedScroll = readFallback ? await readFallback() : 0;
      await sourceEditor.waitFor();
      const scroll = await sourceViewer.evaluate((viewer) => {
        const initial = viewer.editor.getScrollTop();
        viewer.editor.setScrollTop(400);
        return { initial, reading: viewer.editor.getScrollTop() };
      });
      assert.equal(
        scroll.initial,
        expectedScroll,
        readFallback
          ? "Monaco preserves keyboard scrolling across its deferred handoff"
          : "Each new pause starts at the top of its source",
      );
      assert.ok(scroll.reading > 0, "The source fixture has room to scroll");
      await inspector.getByRole("button", { name: "Fields", exact: true }).click();
      await inspector.getByRole("button", { name: "Expand JSON", exact: true }).click();
      await duplicates.nth(1).click();
      return scroll.reading;
    }
    await page.setViewportSize({ width: 800, height: 600 });
    const monacoUrl = "https://workspace.test/monaco.js";
    const releaseMonaco = Promise.withResolvers();
    const delayMonaco = async (route) => {
      await releaseMonaco.promise;
      await route.fallback();
    };
    await page.route(monacoUrl, delayMonaco);
    try {
      await openDraft(1, async () => {
        await sourceFallback.waitFor();
        const fallback = await sourceFallback.elementHandle();
        assert.equal(await fallback.evaluate((pre) => pre.scrollTop), 0);
        await sourceFallback.focus();
        await fallback.evaluate((pre) => {
          const fixture = globalThis.__workspaceFixture;
          fixture.draftSourceScrollEnded = false;
          pre.addEventListener("scrollend", () => (fixture.draftSourceScrollEnded = true), {
            once: true,
          });
        });
        await sourceFallback.press("PageDown");
        await page.waitForFunction((pre) => pre.scrollTop > 0, fallback);
        releaseMonaco.resolve();
        await page.waitForFunction(
          (viewer) => viewer.deferred && !viewer.loading,
          await sourceViewer.elementHandle(),
        );
        // Chromium can ignore End during the final frame of the PageDown animation.
        await page.waitForFunction(() => globalThis.__workspaceFixture.draftSourceScrollEnded);
        const before = await fallback.evaluate((pre) => pre.scrollTop);
        await sourceFallback.press("End");
        await page.waitForFunction(
          (pre) => pre.scrollTop >= pre.scrollHeight - pre.clientHeight - 1,
          fallback,
        );
        const reading = await fallback.evaluate((pre) => pre.scrollTop);
        assert.ok(reading > before, "Keyboard scrolling remains available while Monaco defers");
        await bodyViewer.focus();
        return reading;
      });
    } finally {
      releaseMonaco.resolve();
      await page.unroute(monacoUrl, delayMonaco);
    }
    const sendBounds = await send.boundingBox();
    assert.ok(sendBounds, "The edited header makes Send available before entering the JSON editor");
    await editValue.press("Enter");
    assert.equal(await input.inputValue(), '"before"');
    assert.equal(await input.evaluate((field) => field.matches(":focus")), true);
    assert.equal(
      await apply.evaluate((button) => {
        const form = button.form.getBoundingClientRect();
        const bounds = button.getBoundingClientRect();
        return bounds.top >= form.top && bounds.bottom <= form.bottom;
      }),
      true,
      "Apply remains within the compact editor viewport",
    );
    await page.screenshot({
      path: resolve(root, "../../../target/ui-check/breakpoint-json-edit-compact.png"),
    });
    await input.fill('"discarded"');
    await input.press("Escape");
    await input.waitFor({ state: "hidden" });
    assert.equal(await editValue.evaluate((button) => button.matches(":focus")), true);
    for (const cancel of ["Escape", "pointerdown"]) {
      const result = await editValue.evaluate(async (button, cancel) => {
        const viewer = button.closest("body-source-viewer");
        const rendered = viewer.$whenRendered;
        const renderedDialog = Promise.withResolvers();
        const showDialog = Promise.withResolvers();
        viewer.$whenRendered = async () => {
          await rendered.call(viewer);
          renderedDialog.resolve();
          await showDialog.promise;
        };
        let focusStayed;
        try {
          button.focus();
          button.click();
          await renderedDialog.promise;
          const options = { bubbles: true, composed: true };
          viewer.dispatchEvent(
            cancel === "Escape"
              ? new KeyboardEvent("keydown", { ...options, key: cancel })
              : new PointerEvent(cancel, options),
          );
          focusStayed = button.matches(":focus");
        } finally {
          viewer.$whenRendered = rendered;
          showDialog.resolve();
        }
        await new Promise(requestAnimationFrame);
        return { focusStayed, opened: Boolean(viewer.jsonEditDialog?.open) };
      }, cancel);
      assert.deepEqual(
        result,
        { focusStayed: true, opened: false },
        `${cancel} should cancel the pending JSON value editor even when focus has not moved`,
      );
    }
    await editValue.press("Enter");
    assert.equal(await input.inputValue(), '"before"');
    await input.fill("not JSON");
    // The normal Send button is still underneath the modal and cannot receive this click.
    await page.mouse.click(
      sendBounds.x + sendBounds.width / 2,
      sendBounds.y + sendBounds.height / 2,
    );
    assert.equal(await input.inputValue(), "not JSON");
    await input.press("Control+Enter");
    await dialog.getByText("Enter one complete JSON value.", { exact: false }).waitFor();
    assert.equal(await input.inputValue(), "not JSON");
    assert.equal(
      await page.evaluate(() => globalThis.__workspaceFixture.breakpointDecisions.length),
      0,
    );
    await page.evaluate(async () => {
      const state = globalThis.__workspaceFixture;
      const prior = state.paused[0];
      const now = prior.expiresAtUnixMs + 1;
      state.breakpointDraftNativeNow = Date.now;
      Date.now = () => now;
      state.paused = [
        {
          ...prior,
          exchangeId: "00000000000000000000000000000002",
          decisionId: 2,
          expiresAtUnixMs: now + 120000,
        },
      ];
      state.breakpointOutcomes.push({
        decisionId: prior.decisionId,
        exchangeId: prior.exchangeId,
        phase: prior.phase,
        kind: "timed-out",
      });
      await document.querySelector("app-shell").breakpoints.refreshBreakpoints();
    });
    await dialog.waitFor({ state: "hidden" });
    const outcome = editor
      .locator(".pause-outcome")
      .filter({ hasText: /closed when time ran out/i });
    await outcome.and(page.locator(":focus")).waitFor({ timeout: 3000 });
    assert.equal(await send.isDisabled(), true);
    assert.equal(
      await page.evaluate(() => globalThis.__workspaceFixture.breakpointDecisions.length),
      0,
    );
    await workspace.getByRole("button", { name: /Back to paused traffic/ }).click();
    const sourceScroll = await openDraft(2);
    await editValue.press("Enter");
    assert.equal(await input.inputValue(), '"before"');
    await input.fill('"after"');
    await apply.click();
    await inspector.getByRole("treeitem").getByText('"after"', { exact: true }).waitFor();
    assert.equal(await duplicates.nth(1).getAttribute("aria-selected"), "true");
    assert.equal(await duplicates.nth(0).getByText('"keep"', { exact: true }).count(), 1);
    await sourceTab.click();
    await sourceEditor.waitFor();
    assert.equal(
      await sourceViewer.evaluate((viewer) => viewer.editor.getScrollTop()),
      sourceScroll,
      "Applying a field edit preserves the same draft's source reading position",
    );
    await page.setViewportSize({ width: 960, height: 720 });
    await editor.getByText(/Review draft changes/).click();
    const review = editor.locator(".paused-footer breakpoint-draft-review");
    await review.getByText(/The proxy reapplies Content-Encoding \(gzip\)/).waitFor();
    assert.equal(await review.getByText("[redacted]", { exact: true }).count(), 2);
    const reviewText = await review.innerText();
    assert.match(reviewText, /Decoded body/);
    assert.match(reviewText, /"before"/);
    assert.match(reviewText, /"after"/);
    assert.doesNotMatch(reviewText, /private-value|74 wire bytes/);
    await page.screenshot({
      path: resolve(root, "../../../target/ui-check/breakpoint-draft-review-compact.png"),
    });
    await page.setViewportSize({ width: 1440, height: 900 });
    await review
      .getByText(/The proxy reapplies Content-Encoding \(gzip\)/)
      .scrollIntoViewIfNeeded();
    await page.screenshot({
      path: resolve(root, "../../../target/ui-check/breakpoint-draft-review-wide.png"),
    });
    await page.setViewportSize({ width: 800, height: 600 });

    const bodyOptions = inspector.getByText("Body options", { exact: true });
    const previewLimit = inspector.getByRole("spinbutton", { name: "Preview limit (bytes)" });
    const setPreviewLimit = async (limit) => {
      await bodyOptions.click();
      await previewLimit.fill(String(limit));
      await previewLimit.press("Tab");
      await bodyOptions.click();
    };
    assert.equal(await bodyViewer.inputValue(), "auto");
    await setPreviewLimit(new TextEncoder().encode(edited).length);
    await sourceEditor.waitFor();
    const autoScroll = await sourceViewer.evaluate((viewer) => {
      viewer.editor.setScrollTop(400);
      return viewer.editor.getScrollTop();
    });
    assert.ok(autoScroll > 0);
    assert.equal(await sourceViewer.evaluate((viewer) => viewer.preview.formatted), true);
    await fieldsTab.click();
    await inspector.getByRole("button", { name: "Expand JSON", exact: true }).click();
    await duplicates.nth(1).click();
    await editValue.press("Enter");
    await input.fill('"after-preview-limit"');
    await input.press("Control+Enter");
    await inspector
      .getByText("Preview limited to the displayed portion.", { exact: true })
      .waitFor();
    await sourceEditor.waitFor();
    await bodyViewer.and(page.locator(":focus")).waitFor({ timeout: 3000 });
    assert.equal(await sourceViewer.evaluate((viewer) => viewer.preview.formatted), false);
    assert.equal(
      await sourceViewer.evaluate((viewer) => viewer.editor.getScrollTop()),
      autoScroll,
      "A field edit preserves the source reading position when Auto switches to truncated text",
    );

    await bodyViewer.selectOption("formatted");
    const loadFull = inspector.getByRole("button", { name: "Load full JSON" });
    const label = inspector.locator(".body-facts summary strong");
    await loadFull.waitFor();
    assert.equal(await label.innerText(), "Text");
    await loadFull.click();
    await inspector.getByRole("button", { name: "Show preview", exact: true }).waitFor();
    await fieldsTab.waitFor();
    assert.equal(await label.innerText(), "JSON");
    await inspector.getByText("Full draft shown read-only.").waitFor();
    await inspector.getByRole("button", { name: "Show preview", exact: true }).click();
    await loadFull.waitFor();
    assert.equal(await label.innerText(), "Text");
    await bodyViewer.selectOption("auto");
    await setPreviewLimit(2 * 1024 * 1024);
    await sourceTab.click();
    await sourceEditor.waitFor();
    const beforeLargeEdit = await sourceViewer.evaluate((viewer) => {
      viewer.editor.setScrollTop(400);
      return viewer.editor.getScrollTop();
    });
    await fieldsTab.click();
    await inspector.getByRole("button", { name: "Expand JSON", exact: true }).click();
    await duplicates.nth(1).click();
    await editValue.press("Enter");
    assert.equal(await input.inputValue(), '"after-preview-limit"');
    await input.fill('"' + "a".repeat(1024 * 1024) + '"');
    await input.press("Control+Enter");
    await dialog.waitFor({ state: "hidden" });
    await sourceTab.click();
    await sourceFallback.waitFor();
    assert.equal(
      await sourceFallback.evaluate((fallback) => fallback.scrollTop),
      beforeLargeEdit,
      "The plain-text fallback preserves the reading position from Monaco",
    );
    const beforeSmallEdit = await sourceFallback.evaluate((fallback) => {
      fallback.scrollTop = 600;
      return fallback.scrollTop;
    });
    await fieldsTab.click();
    await inspector.getByRole("button", { name: "Expand JSON", exact: true }).click();
    await duplicates.nth(1).click();
    await editValue.press("Enter");
    await input.fill('"after"');
    await input.press("Control+Enter");
    await inspector.getByRole("treeitem").getByText('"after"', { exact: true }).waitFor();
    await sourceTab.click();
    await sourceEditor.waitFor();
    assert.equal(
      await sourceViewer.evaluate((viewer) => viewer.editor.getScrollTop()),
      beforeSmallEdit,
      "Monaco preserves the reading position from the plain-text fallback",
    );
    await bodyViewer.selectOption("original-text");
    await sourceEditor.waitFor();
    assert.equal(
      await sourceViewer.evaluate((viewer) => viewer.editor.getScrollTop()),
      0,
      "Explicitly changing the viewer starts the new source at the top",
    );

    await editor.getByRole("button", { name: "Edit", exact: true }).click();
    const body = editor.locator("paused-body-editor");
    const expandedFeedback = body.locator(".paused-expanded-feedback");
    const expandedReview = expandedFeedback.locator("breakpoint-draft-review");
    assert.equal(await expandedReview.count(), 0);
    await tabTo(page, body.getByRole("button", { name: "Expand editor", exact: true }));
    await page.keyboard.press("Enter");
    const expanded = body.locator("editor-surface dialog:modal");
    await expanded.waitFor();
    await tabTo(page, expandedReview.locator("summary"));
    await page.keyboard.press("Space");
    await expandedReview.getByText(/The proxy reapplies Content-Encoding \(gzip\)/).waitFor();
    assert.match(await expandedReview.innerText(), /"after"/);
    assert.equal(await expandedReview.getByText("[redacted]", { exact: true }).count(), 2);
    const sendEdited = expandedFeedback.getByRole("button", { name: /Send edited request/ });
    const modalBounds = await expanded.boundingBox();
    const actionBounds = await sendEdited.boundingBox();
    assert.ok(
      modalBounds &&
        actionBounds &&
        actionBounds.y >= modalBounds.y &&
        actionBounds.y + actionBounds.height <= modalBounds.y + modalBounds.height,
      "Send stays in the compact modal viewport while the review is open",
    );
    await page.screenshot({
      path: resolve(root, "../../../target/ui-check/breakpoint-draft-review-expanded-compact.png"),
    });
    await tabTo(page, sendEdited);
    await page.keyboard.press("Enter");
    const presses = await page.evaluate(() => globalThis.__workspaceFixture.breakpointDecisions);
    assert.equal(presses.length, 1);
    const [{ action }] = presses;
    assert.equal(action.action, "replace-request-message");
    assert.deepEqual(action.body, Array.from(new TextEncoder().encode(edited)));
    assert.equal(
      new TextDecoder().decode(Uint8Array.from(action.head.headers[1].value)),
      "Bearer edited-private-value",
    );
  } finally {
    await page.evaluate(() => {
      const state = globalThis.__workspaceFixture;
      if (state?.breakpointDraftNativeNow) {
        Date.now = state.breakpointDraftNativeNow;
        delete state.breakpointDraftNativeNow;
      }
    });
    if (viewport) await page.setViewportSize(viewport);
  }
}
