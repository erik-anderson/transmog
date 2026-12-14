import assert from "node:assert/strict";
import { resolve } from "node:path";
import { tabTo, withDelayedEditorStyles } from "./check-breakpoint-editing.mjs";

const rule = { id: "wiki", name: "Wiki pages", revision: 1 };

function pause(
  decisionId,
  {
    exchangeId = decisionId,
    phase = "request-message",
    matched = true,
    revision = 1,
    path = "/wiki/Article",
  } = {},
) {
  return {
    decisionId,
    exchangeId: String(exchangeId).padStart(32, "0"),
    phase,
    method: "GET",
    scheme: "https",
    host: "en.wikipedia.org",
    port: 443,
    pathAndQuery: path,
    status: phase.startsWith("response") ? 304 : null,
    caller: "reader.exe",
    expiresAtUnixMs: Date.now() + 120000,
    matchedRules: matched ? [{ ...rule, revision }] : [],
  };
}

async function press(page, target, key = "Enter") {
  await tabTo(page, target);
  await page.keyboard.press(key);
}

async function checkPreviewDoesNotSend(page, inspector) {
  await press(
    page,
    inspector.getByRole("spinbutton", { name: "Preview limit (bytes)" }),
    "Control+Enter",
  );
  assert.equal(
    await page.evaluate(() => globalThis.__workspaceFixture.breakpointDecisions.length),
    1,
    "A preview control must leave the edited response paused",
  );
}

async function setup(
  page,
  {
    immediate = false,
    acknowledgment,
    converterEvidence = false,
    opaqueConverterEvidence = false,
    redactDraftHeaders = false,
    redactAtRelease = redactDraftHeaders,
    codedDraft = false,
    requestHeadOnly = false,
    waitUntil = "load",
    responseHeadOnly = false,
    responseStatus = 304,
    responseBodyUnavailableReason,
    responseBodyMethod,
    responseBodyText = "",
    codedEmptyResponse = false,
    allowTestResponseBody = false,
    extraRequestHeaders = 0,
  } = {},
) {
  await page.goto("https://workspace.test/", { waitUntil });
  await page.waitForFunction(() => document.querySelector("app-shell")?.traffic?.queryLoaded);
  await page.evaluate(
    async ({
      request,
      response,
      immediate,
      acknowledgment,
      converterEvidence,
      opaqueConverterEvidence,
      redactDraftHeaders,
      redactAtRelease,
      codedDraft,
      responseBodyUnavailableReason,
      responseBodyMethod,
      responseBodyText,
      codedEmptyResponse,
      allowTestResponseBody,
      extraRequestHeaders,
    }) => {
      const state = globalThis.__workspaceFixture;
      state.lifecycle = "running";
      state.paused = [request];
      state.breakpointOutcomes = [];
      state.breakpointDecisions = [];
      state.spentBreakpointRules = ["wiki"];
      state.breakpointBook = {
        revision: 1,
        timeoutMs: 120000,
        rules: [
          {
            id: "wiki",
            name: "Wiki pages",
            enabled: true,
            direction: "request",
            capture: request.phase === "request-head" ? "head" : "message",
            mode: "next",
            filter: {
              mode: "all",
              groups: [],
              conditions: [{ field: "host", op: "contains", value: "wikipedia.org" }],
            },
          },
        ],
      };
      const bytes = (value) => Array.from(new TextEncoder().encode(value));
      const header = (name, value) => ({ name, value: bytes(value) });
      const redactedNames = ["authorization", "proxy-authorization", "cookie", "set-cookie"];
      const invoke = window.__TAURI_INTERNALS__.invoke;
      window.__TAURI_INTERNALS__.invoke = async (command, args) => {
        if (converterEvidence && command === "converter_header_operation") {
          return (
            { Authorization: "auth-decode", "Authentication-Info": "digest-parse" }[args.name] ??
            null
          );
        }
        if (command === "rearm_breakpoint_rule") {
          if (args.id !== "wiki" || args.expectedRevision !== state.breakpointBook.revision)
            throw new Error("Unexpected breakpoint rule revision");
          state.spentBreakpointRules = [];
          state.armedRuleRevisions = { wiki: 2 };
          return { controllerId: "desktop-test", ruleRevision: 2 };
        }
        const followingRequest =
          command === "decide_desktop_breakpoint" &&
          args.action.action.endsWith("and-pause-response");
        if (followingRequest && acknowledgment === "rejected") {
          await new Promise((release) => {
            state.releaseDecisionAcknowledgment = release;
          });
          const { correlation } = args;
          state.paused = state.paused.filter(
            (pause) => pause.decisionId !== correlation.decisionId,
          );
          state.breakpointOutcomes.push({ ...correlation, kind: "timed-out" });
          throw new Error("The breakpoint decision is stale or already answered");
        }
        if (followingRequest && immediate) {
          state.paused.push(response);
        }
        const result = await invoke(command, args);
        if (followingRequest && redactAtRelease) {
          result.submittedRequestRedactedHeaderNames = redactedNames;
        }
        if (followingRequest && acknowledgment === "delayed") {
          await new Promise((release) => {
            state.releaseDecisionAcknowledgment = release;
          });
        }
        if (command === "breakpoint_detail") {
          const sourceHeaders = [
            header("if-none-match", "original-tag"),
            ...Array.from({ length: extraRequestHeaders }, (_, index) =>
              header(`x-request-detail-${index + 1}`, `Header value ${index + 1}`),
            ),
          ];
          if (codedDraft) {
            sourceHeaders.push(header("content-encoding", "gzip"), header("content-length", "23"));
          }
          if (converterEvidence) {
            if (opaqueConverterEvidence) {
              sourceHeaders.push({ name: "X-Opaque", value: [0xff] });
            }
            sourceHeaders.push(
              header("Authorization", "Bearer fixture-auth"),
              header("Authentication-Info", 'rspauth="fixture-digest"'),
              header("X-UTF8-Control", "\u0085"),
              header("X-Repeat", " é\t "),
              header("x-repeat", ""),
            );
          }
          result.draftRedactedHeaderNames = redactDraftHeaders ? redactedNames : [];
          if (result.requestHead) {
            result.requestHead.headers = sourceHeaders;
          } else {
            result.responseHead.headers = [header("etag", "server-tag")];
            if (codedEmptyResponse) {
              result.responseHead.headers.push(
                header("content-encoding", "gzip"),
                header("content-length", "42"),
              );
            }
            const edit = state.breakpointDecisions.find(
              (d) => d.correlation.exchangeId === result.exchangeId,
            );
            result.sentRequest = {
              method: responseBodyMethod ?? "GET",
              scheme: "https",
              authority: request.host,
              path_and_query: request.pathAndQuery,
              headers: [
                ...(edit?.action.head?.headers ?? sourceHeaders),
                header("x-upstream", "observed"),
              ],
            };
            if (redactAtRelease) {
              result.sentRequestRedactions = [];
              result.sentRequest.headers = result.sentRequest.headers.map((field, index) => {
                if (redactedNames.includes(field.name.toLowerCase())) {
                  result.sentRequestRedactions.push([index, field.value.length]);
                  return { ...field, value: [] };
                }
                return field;
              });
            }
          }
          result.bodyHex = "";
          result.bodySize = 0;
          result.wireBodySize = 0;
          if (responseBodyText && result.responseHead) {
            const body = bytes(responseBodyText);
            result.bodyHex = body.map((byte) => byte.toString(16).padStart(2, "0")).join("");
            result.bodySize = body.length;
            result.wireBodySize = body.length;
            result.contentType = "text/plain";
          }
          if (codedDraft && result.requestHead) {
            result.bodyHex = "616263";
            result.bodySize = 3;
            result.wireBodySize = 23;
            result.bodyEncodings = ["gzip"];
            result.contentType = "text/plain";
          }
          if (result.phase.endsWith("-head")) {
            result.bodyHex = null;
            result.bodySize = null;
            result.wireBodySize = null;
          }
          if (result.phase === "response-head") {
            result.bodyUnavailableReason = responseBodyUnavailableReason;
            result.responseBodyMethod = responseBodyMethod;
          }
          if (result.phase === "response-message") {
            result.allowTestResponseBody = allowTestResponseBody;
            result.emptyResponseAtHeaders =
              [204, 205, 304].includes(result.status) || responseBodyMethod === "HEAD";
          }
          if (state.delayBreakpointDetail === args.correlation.decisionId) {
            await new Promise((release) => {
              state.releaseBreakpointDetail = release;
            });
          }
        }
        if (command === "breakpoint_status") {
          result.spentRuleIds = [...state.spentBreakpointRules];
          result.armedRuleRevisions = state.armedRuleRevisions ?? { wiki: 1 };
          result.resolvedRuleRevisions = state.resolvedRuleRevisions ?? {};
          result.endedResponseFollows = state.endedResponseFollows ?? [];
          result.skippedResponseFollows = state.skippedResponseFollows ?? [];
          if (state.delayNextBreakpointStatus) {
            state.delayNextBreakpointStatus = false;
            await new Promise((release) => {
              state.releaseNextBreakpointStatus = release;
            });
          }
        }
        return result;
      };
      await document.querySelector("app-shell").refreshStatus();
    },
    {
      request: pause(1, { phase: requestHeadOnly ? "request-head" : "request-message" }),
      response: {
        ...pause(3, {
          exchangeId: 1,
          phase: responseHeadOnly ? "response-head" : "response-message",
          matched: false,
        }),
        status: responseStatus,
      },
      immediate,
      acknowledgment,
      converterEvidence,
      opaqueConverterEvidence,
      redactDraftHeaders,
      redactAtRelease,
      codedDraft,
      responseBodyUnavailableReason,
      responseBodyMethod,
      responseBodyText,
      codedEmptyResponse,
      allowTestResponseBody,
      extraRequestHeaders,
    },
  );
  const workspace = page.locator("breakpoint-workspace");
  await press(page, page.locator('a[data-view="breakpoints"]'));
  await press(page, workspace.locator('[data-decision-id="1"]'));
  return workspace;
}

async function arrive(page, ...items) {
  await page.evaluate((items) => globalThis.__workspaceFixture.paused.push(...items), items);
}

async function expireRequestBeforeReceipt(page) {
  await page.evaluate(() => {
    const workspace = document.querySelector("app-shell").breakpoints;
    if (!workspace.selectedPause || !workspace.selectedDeadline || !workspace.decisionBusy) {
      throw new Error("The held decision must have a pending request deadline");
    }
    // Shorten the UI's deadline after the fixture holds the receipt.
    workspace.selectedPause.expiresAtUnixMs = Date.now() + 100;
    workspace.scheduleExpiry();
  });
  await page.waitForFunction(() => {
    const workspace = document.querySelector("app-shell").breakpoints;
    return !workspace.selectedDeadline && workspace.decisionBusy && !workspace.selectedExpired;
  });
}

async function checkBreakpointHeaderConverter(
  page,
  redactDraftHeaders,
  redactAtRelease,
  opaqueConverterEvidence = false,
) {
  const workspace = await setup(page, {
    immediate: true,
    converterEvidence: true,
    opaqueConverterEvidence,
    redactDraftHeaders,
    redactAtRelease,
  });
  await page.evaluate(() => {
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: {
        writeText: async (text) => {
          globalThis.__workspaceFixture.copiedHeader = text;
        },
      },
    });
    document.addEventListener(
      "format-converter-request",
      (event) => {
        event.stopImmediatePropagation();
        const { text, operation } = event.detail;
        globalThis.__workspaceFixture.breakpointConverterInput = { text, operation };
      },
      { capture: true },
    );
  });
  const editor = workspace.locator("paused-exchange");
  const menu = page.getByRole("menu", { name: "Copy inspection value", exact: true });
  const action = menu.getByRole("menuitem", { name: "Open in Format converter", exact: true });
  const copyValue = menu.getByRole("menuitem", { name: "Copy value", exact: true });
  const request = editor.locator('message-inspector[side="request"]').filter({ visible: true });
  const copyHeaders = request.getByRole("button", { name: "Copy headers", exact: true });
  const row = (name) => request.getByRole("row", { name: new RegExp(`^${name} `) });
  const credential = row("Authorization");
  async function checkCredential(masked, prepared = false) {
    const value = masked ? "[redacted]" : "Bearer fixture-auth";
    await credential.getByRole("cell", { name: value, exact: true }).waitFor();
    await credential.press("Shift+F10");
    await action.waitFor();
    if (masked) {
      assert.equal(await action.isDisabled(), true);
      assert.equal(await copyValue.isDisabled(), true);
      assert.equal(
        await menu.getByRole("menuitem", { name: "Copy name and value", exact: true }).isDisabled(),
        true,
      );
      await page.keyboard.press("Escape");
    } else {
      await page.evaluate(() => (globalThis.__workspaceFixture.breakpointConverterInput = null));
      await action.click();
      await page.waitForFunction(
        () => globalThis.__workspaceFixture.breakpointConverterInput?.operation === "auth-decode",
      );
      assert.deepEqual(
        await page.evaluate(() => globalThis.__workspaceFixture.breakpointConverterInput),
        { text: value, operation: "auth-decode" },
      );
    }
    if (!opaqueConverterEvidence) {
      await page.evaluate(() => (globalThis.__workspaceFixture.copiedHeader = null));
      await press(page, copyHeaders);
      await page.waitForFunction(() => globalThis.__workspaceFixture.copiedHeader !== null);
      assert.equal(
        await page.evaluate(() => globalThis.__workspaceFixture.copiedHeader),
        [
          "if-none-match: original-tag",
          `Authorization: ${value}`,
          'Authentication-Info: rspauth="fixture-digest"',
          "X-UTF8-Control: \u0085",
          "X-Repeat:  é\t ",
          "x-repeat: ",
          ...(prepared ? ["x-upstream: observed"] : []),
        ].join("\r\n"),
      );
    }
  }
  assert.equal(
    await editor
      .getByRole("textbox", {
        name: `Header value ${opaqueConverterEvidence ? 3 : 2}`,
        exact: true,
      })
      .inputValue(),
    "Bearer fixture-auth",
  );
  if (redactDraftHeaders) {
    await press(page, editor.getByRole("button", { name: "Respond locally", exact: true }));
    await press(page, editor.getByRole("radio", { name: "Response", exact: true }), "ArrowLeft");
    await editor.getByText("At breakpoint", { exact: true }).waitFor();
    await checkCredential(true);
    await press(page, editor.getByRole("button", { name: "Back to paused request", exact: true }));
  }
  await press(page, editor.getByRole("button", { name: "Inspect", exact: true }));
  if (opaqueConverterEvidence) {
    await row("X-Opaque").press("Shift+F10");
    await copyValue.waitFor();
    assert.equal(await action.count(), 0);
    await copyValue.press("Enter");
    await page.waitForFunction(() => globalThis.__workspaceFixture.copiedHeader === "FF");
    await press(page, copyHeaders);
    await page
      .locator(".global-diagnostics")
      .filter({ hasText: /Use Copy value to get its hex bytes/ })
      .waitFor();
    assert.equal(await page.evaluate(() => globalThis.__workspaceFixture.copiedHeader), "FF");
  }

  const utf8Control = row("X-UTF8-Control");
  await utf8Control.getByRole("cell", { name: "c2 85", exact: true }).waitFor();
  await utf8Control.press("Shift+F10");
  await copyValue.press("Enter");
  await page.waitForFunction(() => globalThis.__workspaceFixture.copiedHeader === "\\u0085");
  await utf8Control.press("Shift+F10");
  await action.click();
  await page.waitForFunction(
    () => globalThis.__workspaceFixture.breakpointConverterInput?.text === "\u0085",
  );
  assert.deepEqual(
    await page.evaluate(() => globalThis.__workspaceFixture.breakpointConverterInput),
    { text: "\u0085", operation: undefined },
  );

  await checkCredential(redactDraftHeaders);
  await row("Authentication-Info").press("Shift+F10");
  await action.click();
  await page.waitForFunction(
    () => globalThis.__workspaceFixture.breakpointConverterInput?.operation === "digest-parse",
  );
  assert.deepEqual(
    await page.evaluate(() => globalThis.__workspaceFixture.breakpointConverterInput),
    { text: 'rspauth="fixture-digest"', operation: "digest-parse" },
  );

  await press(
    page,
    editor.getByRole("checkbox", { name: /Pause on this request.s response/ }),
    "Space",
  );
  await press(page, editor.getByRole("button", { name: /Continue and pause response/ }));
  await editor.getByRole("textbox", { name: "Status", exact: true }).waitFor();
  await press(page, editor.getByRole("radio", { name: "Response", exact: true }), "ArrowLeft");
  await checkCredential(redactAtRelease, true);
  await press(page, editor.getByRole("combobox", { name: "Request stage", exact: true }), "End");
  await checkCredential(redactDraftHeaders || redactAtRelease);
}

async function checkSentPreviewRefresh(page, sent, truncated = false) {
  const sessionId = "1".padStart(32, "0");
  await page.evaluate(
    ({ sessionId, truncated }) => {
      const state = globalThis.__workspaceFixture;
      const invoke = window.__TAURI_INTERNALS__.invoke;
      const display = "retained request preview\n".repeat(45_000);
      const body = {
        exchangeId: sessionId,
        boundary: "upstream-request",
        observedBytes: display.length,
        retainedBytes: display.length,
        wireBodyBytes: display.length,
        availability: "complete",
        mediaType: "text/plain",
        charset: "utf-8",
        contentCodings: [],
        sha256: "a".repeat(64),
        reason: null,
      };
      const captured = { ...body, availability: "capturing", sha256: null };
      state.sentPreviewReads = 0;
      state.sentPreviewFinalReads = 0;
      state.sentPreviewReadFailures = 0;
      state.sentPreviewTerminalReads = 0;
      window.__TAURI_INTERNALS__.invoke = async (command, args) => {
        const captureState = state.sentPreviewState;
        const retained = display.length + (captureState === "limited-prefix" ? 64 : 96);
        const finalizing = captureState === "finalizing" || captureState === "truncated-finalizing";
        const completed = captureState === "complete";
        const ended = finalizing || completed || captureState === "truncated-complete";
        const pending = { ...captured, wireBodyBytes: null };
        let metadata = captured;
        if (captureState === "capturing") {
          metadata = { ...pending, observedBytes: 0, retainedBytes: 0 };
        } else if (captureState === "prefix") {
          metadata = pending;
        } else if (captureState === "limited-prefix" || captureState === "growing-prefix") {
          metadata = { ...pending, observedBytes: retained, retainedBytes: retained };
        } else if (completed) {
          metadata = {
            ...body,
            observedBytes: retained,
            retainedBytes: retained,
            wireBodyBytes: retained,
          };
        } else if (captureState?.startsWith("truncated")) {
          const finalized = captureState === "truncated-complete";
          const observedBytes = display.length + (finalized ? 1000 : 100);
          metadata = {
            ...pending,
            availability: "truncated",
            observedBytes,
            retainedBytes: retained,
            wireBodyBytes: finalized ? observedBytes : null,
            reason: "per-body retention limit reached",
          };
        }
        if (command === "session_detail" && args.id === sessionId) {
          if (captureState === "retry" || captureState === "retry-exhausted") {
            state.sentPreviewReadFailures++;
            if (captureState === "retry") state.sentPreviewState = "captured";
            throw {
              category: "unavailable",
              message: "response body metadata is temporarily unavailable",
              retryable: true,
            };
          }
          if (finalizing) state.sentPreviewFinalReads++;
          return {
            id: captureState ? sessionId : "unrelated",
            terminalState: ended ? "completed" : "active",
            requests: [],
            responses: [],
            storedBodies: [metadata],
          };
        }
        if (command === "inspect_body" && args.request.sessionId === sessionId) {
          state.sentPreviewReads++;
          if (captureState === "growing-prefix") {
            await new Promise((resolve) => (state.releaseSentPreviewGrowth = resolve));
          }
          if (completed) {
            state.sentPreviewTerminalReads++;
            if (state.sentPreviewTerminalReads === 1) {
              await new Promise((resolve) => (state.failSentPreviewRead = resolve));
              throw { category: "unavailable", message: "body read unavailable", retryable: false };
            }
            if (state.sentPreviewTerminalReads === 2) {
              await new Promise((resolve) => (state.finishSentPreviewRead = resolve));
            }
            if (state.failHiddenSentPreview) {
              state.failHiddenSentPreview = false;
              await new Promise((resolve) => (state.releaseHiddenSentPreview = resolve));
              throw { category: "unavailable", message: "body read unavailable", retryable: false };
            }
          }
          return {
            metadata,
            representation: "original-text",
            display,
            displayBytes: display.length,
            decoded: false,
            truncated,
          };
        }
        return invoke(command, args);
      };
    },
    { sessionId, truncated },
  );
  await sent.getByRole("button", { name: "Body", exact: true }).click();
  await sent.getByText(/The prepared request body is unavailable in Traffic/).waitFor();
  assert.equal(await page.evaluate(() => globalThis.__workspaceFixture.sentPreviewReads), 0);
  await page.evaluate(() => (globalThis.__workspaceFixture.sentPreviewState = "capturing"));
  await sent.getByText("Body options", { exact: true }).click();
  const previewLimit = sent.getByRole("spinbutton", { name: "Preview limit (bytes)" });
  await previewLimit.fill(truncated ? "1125000" : "2097152");
  await previewLimit.press("Tab");
  await sent.getByText(/The body is still being captured/).waitFor();
  await page.evaluate(
    (state) => (globalThis.__workspaceFixture.sentPreviewState = state),
    truncated ? "limited-prefix" : "prefix",
  );
  await sent.locator(".body-facts summary").click();
  await sent.getByText(/observed · capturing · .* shown/).waitFor();
  const source = sent.locator(".source-fallback");
  await source.waitFor();
  const selectPreviewText = () =>
    source.evaluate((view) => {
      view.focus();
      const text = Array.from(view.childNodes).find((node) => node.nodeType === Node.TEXT_NODE);
      const start = text.textContent.indexOf("retained", 1200);
      const range = new Range();
      range.setStart(text, start);
      range.setEnd(text, start + "retained".length);
      const selection = view.getRootNode().getSelection();
      selection.removeAllRanges();
      selection.addRange(range);
      view.scrollTop = 1200;
      return { focused: true, scrollTop: view.scrollTop, selected: "retained" };
    });
  const readingPosition = () =>
    source.evaluate((view) => ({
      focused: view.getRootNode().activeElement === view,
      scrollTop: view.scrollTop,
      selected: view.getRootNode().getSelection().toString(),
    }));
  const reading = await selectPreviewText();
  assert.ok(reading.scrollTop > 0, "The request preview must be scrolled before capture completes");
  if (truncated) {
    await page.evaluate(() => (globalThis.__workspaceFixture.sentPreviewState = "growing-prefix"));
    await page.waitForFunction(() =>
      Boolean(globalThis.__workspaceFixture.releaseSentPreviewGrowth),
    );
    assert.deepEqual(await readingPosition(), reading);
    await page.evaluate(() => globalThis.__workspaceFixture.releaseSentPreviewGrowth());
    await sent.getByText(/1,125,096 B observed · capturing.*shown/).waitFor();
    assert.deepEqual(await readingPosition(), reading);

    await page.evaluate(() => (globalThis.__workspaceFixture.sentPreviewState = "truncated"));
    await sent.getByText(/1,125,100 B observed · truncated.*shown/).waitFor();
    assert.deepEqual(await readingPosition(), reading);
    assert.equal(await page.evaluate(() => globalThis.__workspaceFixture.sentPreviewReads), 2);
    await page.evaluate(
      () => (globalThis.__workspaceFixture.sentPreviewState = "truncated-finalizing"),
    );
    await page.waitForFunction(() => globalThis.__workspaceFixture.sentPreviewFinalReads >= 2);
    await page.evaluate(
      () => (globalThis.__workspaceFixture.sentPreviewState = "truncated-complete"),
    );
    await sent.getByText(/1,126,000 B observed · truncated.*shown/).waitFor();
    assert.deepEqual(await readingPosition(), reading);
    assert.equal(await page.evaluate(() => globalThis.__workspaceFixture.sentPreviewReads), 2);
  } else {
    await page.evaluate(() => (globalThis.__workspaceFixture.sentPreviewState = "retry-exhausted"));
    await sent.getByText(/The latest capture status is unavailable/).waitFor();
    await sent.getByText(/observed · capture status unavailable · .* shown/).waitFor();
    assert.equal(await sent.getByText(/The body is still being captured/).count(), 0);
    assert.equal(
      await page.evaluate(() => globalThis.__workspaceFixture.sentPreviewReadFailures),
      5,
    );
    assert.deepEqual(await readingPosition(), reading);
    assert.equal(await page.evaluate(() => globalThis.__workspaceFixture.sentPreviewReads), 1);

    await page.evaluate(() => (globalThis.__workspaceFixture.sentPreviewState = "captured"));
    await sent.getByRole("button", { name: "Refresh preview" }).click();
    await sent.getByText(/retained \/ .* observed.* · captured · .* shown/).waitFor();
    const recoveredReading = await selectPreviewText();
    const readsAfterRecovery = await page.evaluate(
      () => globalThis.__workspaceFixture.sentPreviewReads,
    );
    await page.evaluate(() => (globalThis.__workspaceFixture.sentPreviewState = "retry"));
    await page.waitForFunction(() => globalThis.__workspaceFixture.sentPreviewReadFailures === 6);
    assert.deepEqual(await readingPosition(), recoveredReading);
    await page.evaluate(() => (globalThis.__workspaceFixture.sentPreviewState = "finalizing"));
    await page.waitForFunction(() => globalThis.__workspaceFixture.sentPreviewFinalReads >= 2);
    assert.deepEqual(await readingPosition(), recoveredReading);
    assert.equal(
      await page.evaluate(() => globalThis.__workspaceFixture.sentPreviewReads),
      readsAfterRecovery,
    );
    await page.evaluate(() => (globalThis.__workspaceFixture.sentPreviewState = "complete"));
    await page.waitForFunction(() => Boolean(globalThis.__workspaceFixture.failSentPreviewRead));
    assert.deepEqual(await readingPosition(), recoveredReading);
    await page.evaluate(() => globalThis.__workspaceFixture.failSentPreviewRead());
    await page.waitForFunction(() => Boolean(globalThis.__workspaceFixture.finishSentPreviewRead));
    assert.deepEqual(await readingPosition(), recoveredReading);
    await page.evaluate(() => globalThis.__workspaceFixture.finishSentPreviewRead());
    await sent.getByText(/retained \/ .* observed.* · complete · .* shown/).waitFor();
    assert.deepEqual(await readingPosition(), recoveredReading);

    await page.evaluate(() => (globalThis.__workspaceFixture.failHiddenSentPreview = true));
    const refresh = sent.getByRole("button", { name: "Refresh preview" });
    await refresh.click();
    await page.waitForFunction(() =>
      Boolean(globalThis.__workspaceFixture.releaseHiddenSentPreview),
    );
    await sent.getByRole("button", { name: "Headers", exact: true }).click();
    await page.evaluate(() => globalThis.__workspaceFixture.releaseHiddenSentPreview());
    await page.waitForFunction(
      (inspector) => inspector.bodyNotice.includes("The preview could not be updated"),
      await sent.elementHandle(),
    );
    await sent.getByRole("button", { name: "Body", exact: true }).click();
    const refreshFailure = sent.getByText(/The preview could not be updated/);
    await refreshFailure.waitFor();
    await source.waitFor();
    await refresh.click();
    await refreshFailure.waitFor({ state: "hidden" });
  }
  await checkPreviewDoesNotSend(page, sent);
  await sent.locator(".body-facts summary").click();
  await sent.getByRole("button", { name: "Headers", exact: true }).click();
}

async function checkSentPreviewDecoding(page, sent) {
  const sessionId = "1".padStart(32, "0");
  await page.evaluate((sessionId) => {
    const state = globalThis.__workspaceFixture;
    const invoke = window.__TAURI_INTERNALS__.invoke;
    const display = "decoded prepared request preview";
    const body = {
      exchangeId: sessionId,
      boundary: "upstream-request",
      observedBytes: 50,
      retainedBytes: 50,
      wireBodyBytes: 50,
      mediaType: "text/plain",
      charset: "utf-8",
      contentCodings: ["gzip"],
      reason: null,
    };
    window.__TAURI_INTERNALS__.invoke = async (command, args) => {
      const complete = state.sentPreviewDecodingComplete;
      const metadata = {
        ...body,
        availability: complete ? "complete" : "capturing",
        sha256: complete ? "a".repeat(64) : null,
      };
      if (command === "session_detail" && args.id === sessionId) {
        return {
          id: sessionId,
          terminalState: complete ? "completed" : "active",
          requests: [],
          responses: [],
          storedBodies: [metadata],
        };
      }
      if (command === "inspect_body" && args.request.sessionId === sessionId) {
        if (!args.request.decodeContent)
          throw new Error("Expected content decoding to be requested");
        if (!complete) {
          throw {
            message:
              "The body is captured. Content decoding becomes available after the exchange finishes.",
          };
        }
        if (args.request.representation === "formatted") {
          return {
            metadata,
            representation: "unavailable",
            display: "",
            displayBytes: 0,
            decoded: true,
            truncated: false,
          };
        }
        if (args.request.representation === "original-text") {
          return {
            metadata,
            representation: "original-text",
            display: ")]}'\n1e400",
            displayBytes: 10,
            decoded: true,
            truncated: false,
          };
        }
        return {
          metadata,
          representation: "original-text",
          display,
          displayBytes: display.length,
          decoded: true,
          truncated: false,
        };
      }
      return invoke(command, args);
    };
  }, sessionId);
  await press(page, sent.getByRole("button", { name: "Body", exact: true }));
  await sent.getByText(/Content decoding becomes available after the exchange finishes/).waitFor();
  await page.evaluate(() => (globalThis.__workspaceFixture.sentPreviewDecodingComplete = true));
  await sent
    .locator(".source-fallback")
    .filter({ hasText: /^decoded prepared request preview$/ })
    .waitFor({ state: "attached" });
  await sent.getByText(/shown · content decoded/).waitFor();
  const viewer = sent.getByLabel("Body viewer", { exact: true });
  await viewer.selectOption("formatted");
  await sent.getByRole("button", { name: "Fields", exact: true }).waitFor();
  await sent.getByText(/XSSI prefix omitted/).waitFor();
  await sent.evaluate((i) => i.refreshPreview());
  assert.equal(await sent.evaluate((i) => i.viewerLabel), "JSON");
  assert.match(await sent.locator(".body-notice").innerText(), /XSSI prefix omitted/);
  await viewer.selectOption("auto");
  await sent
    .locator(".source-fallback")
    .filter({ hasText: /^decoded prepared request preview$/ })
    .waitFor({ state: "attached" });
}

async function checkSentPlainPreviewCopy(page, sent) {
  const sessionId = "1".padStart(32, "0");
  await page.evaluate((sessionId) => {
    const state = globalThis.__workspaceFixture;
    const invoke = window.__TAURI_INTERNALS__.invoke;
    window.__TAURI_INTERNALS__.invoke = async (command, args) => {
      const capture = state.sentPlainCopyCapture;
      if (!capture) return invoke(command, args);
      const { display, complete, warning, evicted } = capture;
      const metadata = {
        exchangeId: sessionId,
        boundary: "upstream-request",
        observedBytes: display.length,
        retainedBytes: evicted ? 0 : display.length,
        wireBodyBytes: complete ? display.length : null,
        availability: evicted ? "evicted" : complete ? "complete" : "capturing",
        mediaType: "text/plain",
        charset: "utf-8",
        contentCodings: [],
        sha256: complete ? "a".repeat(64) : null,
        reason: null,
      };
      if (command === "session_detail" && args.id === sessionId) {
        if (state.holdSentPlainCopyStatus) {
          state.holdSentPlainCopyStatus = false;
          await new Promise((resolve) => (state.releaseSentPlainCopyStatus = resolve));
        }
        return {
          id: sessionId,
          terminalState: complete ? "completed" : "active",
          requests: [{ boundary: "upstream-request", method: "GET", headers: [] }],
          responses: [],
          storedBodies: [metadata],
        };
      }
      if (command === "visualizer_choices" && args.selection.sessionId === sessionId) {
        return [];
      }
      if (command === "inspect_body" && args.request.sessionId === sessionId) {
        if (warning) {
          await new Promise((resolve) => (state.releaseSentPlainCopyRead = resolve));
        }
        return {
          metadata,
          representation: "original-text",
          display,
          displayBytes: display.length,
          decoded: false,
          truncated: false,
          warning,
        };
      }
      return invoke(command, args);
    };
  }, sessionId);

  const changeCapture = (display, complete = false, warning = null, evicted = false) =>
    page.evaluate((capture) => (globalThis.__workspaceFixture.sentPlainCopyCapture = capture), {
      display,
      complete,
      warning,
      evicted,
    });
  const inspector = await sent.elementHandle();
  const waitForCapture = (display, availability) =>
    page.waitForFunction(
      ([inspector, size, availability]) =>
        inspector.bodyMetadata?.retainedBytes === size &&
        inspector.bodyMetadata?.availability === availability,
      [inspector, display.length, availability],
    );
  const openCopy = async (source, name) => {
    const snapshot = await source.textContent();
    await page.evaluate(() => navigator.clipboard.writeText("before prepared preview copy"));
    await source.click({ button: "right" });
    const copy = page.getByRole("menuitem", { name, exact: true });
    await copy.waitFor();
    return async () => {
      assert.equal(await source.textContent(), snapshot);
      await copy.click();
      await copy.waitFor({ state: "hidden" });
      const copied = await page.evaluate(() => navigator.clipboard.readText());
      assert.equal(copied.replace(/\r\n?/g, "\n"), snapshot.replace(/\r\n?/g, "\n"));
    };
  };

  await changeCapture("initial prepared body");
  const viewer = sent.getByRole("combobox", { name: "Body viewer" });
  await viewer.selectOption("metadata");
  const refresh = sent.getByRole("button", { name: "Refresh preview" });
  if (!(await refresh.isVisible())) await sent.locator(".body-options > summary").click();
  await refresh.click();
  const metadata = sent.locator('pre[data-copy-label="Body metadata"]');
  await metadata.filter({ hasText: /"availability": "capturing"/ }).waitFor();
  const copyMetadata = await openCopy(metadata, "Copy body metadata");
  const growing = "initial prepared body has grown";
  await changeCapture(growing);
  await waitForCapture(growing, "capturing");
  const final = "initial prepared body has grown and completed";
  await changeCapture(final, true);
  await waitForCapture(final, "complete");
  await copyMetadata();
  await metadata.filter({ hasText: /"availability": "complete"/ }).waitFor();
  assert.equal(JSON.parse(await metadata.textContent()).retainedBytes, final.length);

  const refreshed = final + " and was refreshed";
  await changeCapture(refreshed, true);
  await page.evaluate(() => (globalThis.__workspaceFixture.holdSentPlainCopyStatus = true));
  await refresh.click();
  await page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseSentPlainCopyStatus);
  const copyDuringRefresh = await openCopy(metadata, "Copy body metadata");
  await page.evaluate(() => globalThis.__workspaceFixture.releaseSentPlainCopyStatus());
  await waitForCapture(refreshed, "complete");
  await copyDuringRefresh();
  await metadata.filter({ hasText: `"retainedBytes": ${refreshed.length}` }).waitFor();

  await changeCapture("next prepared body");
  await viewer.selectOption("original-text");
  await refresh.click();
  const explanation = sent.locator("pre.body-notice");
  await explanation.filter({ hasText: /The body is still being captured/ }).waitFor();
  const expanded = "next prepared body has grown";
  await changeCapture(expanded, false, "A new preview warning.");
  await page.waitForFunction(() => globalThis.__workspaceFixture.releaseSentPlainCopyRead);
  const copyExplanation = await openCopy(explanation, "Copy explanation");
  await page.evaluate(() => globalThis.__workspaceFixture.releaseSentPlainCopyRead());
  await changeCapture(expanded, true);
  await waitForCapture(expanded, "complete");
  await copyExplanation();
  await explanation.waitFor({ state: "detached" });
  const source = sent.locator("body-source-viewer");
  const fallback = source.locator(".source-fallback");
  await fallback.filter({ hasText: expanded }).waitFor({ state: "attached" });
  await source.locator(".source-code-host > .monaco-editor").waitFor();

  const latest = expanded + " and was refreshed again";
  await page.evaluate(() => delete globalThis.__workspaceFixture.releaseSentPlainCopyRead);
  await changeCapture(latest, true, "A delayed refresh result.");
  await refresh.click();
  await page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseSentPlainCopyRead);
  await page.evaluate(() => navigator.clipboard.writeText("before delayed source refresh"));
  await source.evaluate((viewer) => {
    globalThis.__workspaceFixture.sentPlainCopyModel = viewer.model;
    viewer.editor.setSelection({
      startLineNumber: 1,
      startColumn: 1,
      endLineNumber: 1,
      endColumn: 5,
    });
    viewer.editor.focus();
  });
  await page.keyboard.press("Shift+F10");
  const copySource = page.getByRole("menuitem", { name: "Copy body preview", exact: true });
  await copySource.waitFor();
  await page.evaluate(() => globalThis.__workspaceFixture.releaseSentPlainCopyRead());
  await sent.evaluate((inspector) => inspector.$whenRendered());
  assert.equal(await fallback.textContent(), expanded);
  await copySource.click();
  await copySource.waitFor({ state: "hidden" });
  assert.equal(await page.evaluate(() => navigator.clipboard.readText()), expanded);
  await fallback.filter({ hasText: latest }).waitFor({ state: "attached" });
  assert.deepEqual(
    await source.evaluate((viewer) => ({
      sameModel: viewer.model === globalThis.__workspaceFixture.sentPlainCopyModel,
      focused: viewer.editor.hasTextFocus(),
      selected: viewer.model.getValueInRange(viewer.editor.getSelection()),
    })),
    { sameModel: true, focused: true, selected: "next" },
  );

  await page.evaluate(() => delete globalThis.__workspaceFixture.releaseSentPlainCopyRead);
  await changeCapture("Waiting for the explicit body read", false, "A delayed explicit preview.");
  await refresh.click();
  await page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseSentPlainCopyRead);
  await page.evaluate(() => navigator.clipboard.writeText("before the capture poll"));
  await source.evaluate((viewer) => viewer.editor.focus());
  await page.keyboard.press("Shift+F10");
  await copySource.waitFor();
  const polled = "The capture completed during the explicit preview";
  await changeCapture(polled, true);
  await waitForCapture(polled, "complete");
  await page.evaluate(() => globalThis.__workspaceFixture.releaseSentPlainCopyRead());
  await sent.evaluate((inspector) => inspector.$whenRendered());
  assert.equal(await fallback.textContent(), latest);
  await copySource.click();
  await copySource.waitFor({ state: "hidden" });
  assert.equal(await page.evaluate(() => navigator.clipboard.readText()), latest);
  await fallback.filter({ hasText: polled }).waitFor({ state: "attached" });

  await page.evaluate(() => delete globalThis.__workspaceFixture.releaseSentPlainCopyRead);
  await changeCapture("Waiting for a body read without a menu", false, "A delayed preview.");
  await refresh.click();
  await page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseSentPlainCopyRead);
  const terminal = "The capture completed with no copy in progress";
  await changeCapture(terminal, true);
  await waitForCapture(terminal, "complete");
  assert.equal(await fallback.textContent(), polled);
  await page.evaluate(() => globalThis.__workspaceFixture.releaseSentPlainCopyRead());
  await fallback.filter({ hasText: terminal }).waitFor({ state: "attached" });

  const waitForRead = () =>
    page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseSentPlainCopyRead);
  const releaseRead = () =>
    page.evaluate(() => {
      const state = globalThis.__workspaceFixture;
      const release = state.releaseSentPlainCopyRead;
      delete state.releaseSentPlainCopyRead;
      release();
    });
  await page.evaluate(() => delete globalThis.__workspaceFixture.releaseSentPlainCopyRead);
  const firstRead = terminal + "\ninitial retained prefix";
  const trailingRead = firstRead + "\nexplicit catch-up prefix";
  const finalRead = trailingRead + "\nfinal retained bytes";
  await changeCapture(firstRead, false, "First explicit read.");
  await refresh.click();
  await waitForRead();
  await changeCapture(trailingRead, false, "Trailing explicit read.");
  await waitForCapture(trailingRead, "capturing");
  await releaseRead();
  await waitForRead();
  await changeCapture(finalRead, true, "Background read after explicit refresh.");
  await waitForCapture(finalRead, "complete");
  await releaseRead();
  await waitForRead();
  await fallback.filter({ hasText: /explicit catch-up prefix$/ }).waitFor({ state: "attached" });
  await releaseRead();
  await fallback.filter({ hasText: /final retained bytes$/ }).waitFor({ state: "attached" });

  const beforeEviction = finalRead + "\nretained when refresh started";
  await changeCapture(beforeEviction, false, "Preview read started before eviction.");
  await refresh.click();
  await waitForRead();
  await page.evaluate(() => navigator.clipboard.writeText("before eviction"));
  await source.evaluate((viewer) => viewer.editor.focus());
  await page.keyboard.press("Shift+F10");
  await copySource.waitFor();
  await changeCapture(beforeEviction, true, null, true);
  await sent.getByText(/The body was removed to make room/).waitFor();
  await source.waitFor({ state: "detached" });
  if (await copySource.isVisible()) await copySource.click();
  await copySource.waitFor({ state: "hidden" });
  assert.equal(await page.evaluate(() => navigator.clipboard.readText()), "before eviction");
  await releaseRead();
  await sent.evaluate((inspector) => inspector.$whenRendered());
  assert.equal(await source.count(), 0);
  await page.evaluate(() => delete globalThis.__workspaceFixture.sentPlainCopyCapture);
}

async function checkSentPreviewAppend(page, sent, mode = "text") {
  const sessionId = "1".padStart(32, "0");
  const json = mode.startsWith("json-");
  const utf8 = mode.endsWith("-utf8");
  const deep = mode === "json-full";
  const fieldsAtLimit = mode === "json-cap-fields";
  const fieldsWithExtension = mode === "json-fields-extension";
  const completeJson = fieldsAtLimit || fieldsWithExtension;
  const atLimit = mode === "json-cap" || fieldsAtLimit;
  const raw = mode === "auto-utf8";
  await page.evaluate(
    ({ sessionId, json, utf8, atLimit, completeJson, fieldsWithExtension, raw, deep }) => {
      const state = globalThis.__workspaceFixture;
      const invoke = window.__TAURI_INTERNALS__.invoke;
      const jsonLines =
        "[".repeat(deep ? 34 : 1) + "\n" + '"retained request preview",\n'.repeat(300);
      const lastLine = completeJson ? '"split line"\r\n]\n' : '"split line"\r';
      const padding = atLimit ? " ".repeat(262144 - jsonLines.length - lastLine.length) : "";
      const prefix = json
        ? jsonLines + padding + lastLine
        : "retained request preview\n".repeat(8_000) + "split line\r";
      const appended =
        prefix +
        (completeJson ? " \t" : json ? "\n]\n" : `\n${utf8 ? "🎉 " : ""}newly captured tail\n`) +
        (deep ? "]".repeat(33) : "");
      const full = appended + "more captured bytes\n".repeat(55_000) + "final captured line";
      const encoder = new TextEncoder();
      const splitLength = encoder.encode(prefix + "\n").length + 2;
      const appendedLength = encoder.encode(appended).length;
      state.sentIdentityPreview = "prefix";
      state.sentIdentityRawReads = 0;
      state.sentFieldsExtensionStarted = false;
      window.__TAURI_INTERNALS__.invoke = async (command, args) => {
        const progress = state.sentIdentityPreview;
        const split = progress === "split" || progress === "full-split";
        const invalidTerminal = progress === "invalid-terminal";
        const fieldsTerminal = fieldsWithExtension && progress === "appended";
        const terminal = invalidTerminal || fieldsTerminal || (deep && progress === "appended");
        const text = { prefix, appended, whitespace: appended + " \t" }[progress] ?? full;
        // The split prefix ends after F0 9F, the first two bytes of the emoji.
        const retainedBytes = split
          ? progress === "full-split"
            ? full.length + 2
            : splitLength
          : invalidTerminal
            ? appendedLength + 2
            : progress === "appended"
              ? appendedLength
              : text.length;
        const body = {
          exchangeId: sessionId,
          boundary: "upstream-request",
          observedBytes: retainedBytes,
          retainedBytes,
          wireBodyBytes: terminal ? retainedBytes : null,
          availability: terminal ? "complete" : "capturing",
          mediaType: json ? "application/json" : "text/plain",
          charset: "utf-8",
          contentCodings: raw ? ["custom"] : [],
          sha256: null,
          reason: null,
        };
        if (command === "session_detail" && args.id === sessionId) {
          state.sentIdentityObservedBytes = retainedBytes;
          return {
            id: sessionId,
            terminalState: terminal ? "completed" : "active",
            requests: fieldsWithExtension
              ? [{ boundary: "upstream-request", method: "GET", headers: [] }]
              : [],
            responses: [],
            storedBodies: [body],
          };
        }
        if (
          fieldsWithExtension &&
          command === "visualizer_choices" &&
          args.selection.sessionId === sessionId
        ) {
          return fieldsTerminal && args.selection.surface === "body"
            ? [
                {
                  extensionId: "fixture",
                  visualizerId: "prepared-fields",
                  name: "Prepared fields visualizer",
                  automatic: true,
                },
              ]
            : [];
        }
        if (
          fieldsWithExtension &&
          command === "activate_visualizer" &&
          args.request.visualizerId === "prepared-fields"
        ) {
          state.sentFieldsExtensionStarted = true;
          throw new Error("The fixture visualizer does not recognize these fields");
        }
        if (command === "inspect_body" && args.request.sessionId === sessionId) {
          state.sentIdentityDecode = args.request.decodeContent;
          if (split || invalidTerminal) {
            const auto = args.request.representation === "auto";
            return {
              metadata: body,
              representation: auto ? "bytes" : "unavailable",
              display: "",
              bytesBase64: auto ? "8J8=" : null,
              displayBytes: retainedBytes,
              warning: auto ? null : "body is not valid presentable Unicode text",
              decoded: false,
              truncated: false,
            };
          }
          const formatted =
            json &&
            !atLimit &&
            (completeJson || ["appended", "whitespace"].includes(progress)) &&
            args.request.representation === "auto";
          const displayedText = atLimit ? text.slice(0, args.request.maxBytes) : text;
          return {
            metadata: body,
            representation: formatted ? "formatted-json" : "original-text",
            display: formatted ? JSON.stringify(JSON.parse(text), null, 2) : displayedText,
            originalText: formatted ? text : null,
            displayBytes: atLimit ? displayedText.length : retainedBytes,
            decoded: false,
            truncated: displayedText.length < text.length,
          };
        }
        if (deep && command === "capture_body_page" && args.id === sessionId) {
          return { text, truncated: false };
        }
        if (command === "read_body_range" && args.request.sessionId === sessionId) {
          state.sentIdentityRawReads++;
        }
        return invoke(command, args);
      };
    },
    { sessionId, json, utf8, atLimit, completeJson, fieldsWithExtension, raw, deep },
  );
  const viewerChoice = sent.getByRole("combobox", { name: "Body viewer" });
  await viewerChoice.selectOption(
    atLimit || ["json-text", "text-utf8"].includes(mode) ? "original-text" : "auto",
  );
  const options = sent.locator(".body-options");
  if (!(await options.evaluate((element) => element.open))) {
    await sent.getByText("Body options", { exact: true }).click();
  }
  const decode = sent.getByRole("checkbox", { name: "Decode", exact: true });
  if (raw) {
    await decode.uncheck();
  }
  const limit = sent.getByRole("spinbutton", { name: "Preview limit (bytes)" });
  await limit.fill(atLimit ? "262144" : "2097152");
  await limit.press("Tab");
  const refresh = sent.getByRole("button", { name: "Refresh preview" });
  await refresh.click();
  const source = sent.locator("body-source-viewer");
  await source
    .locator(".source-fallback")
    .filter({ hasText: completeJson ? /split line"\s*\]\s*$/ : /split line"?\s*$/ })
    .waitFor({ state: "attached" });
  await source.locator(".source-code-host > .monaco-editor").waitFor();
  if (deep) {
    // The old text fits the byte preview but exceeds the nesting budget.
    // Finish the capture while the user is reading that incomplete document.
    await source.getByText(/structured preview limit/).waitFor();
    await source.evaluate((viewer) => viewer.editor.focus());
    await page.evaluate(() => (globalThis.__workspaceFixture.sentIdentityPreview = "appended"));
    const deferred = sent.getByText(/Use Refresh preview to show/);
    await deferred.waitFor();
    await sent.getByRole("button", { name: "Load full JSON" }).click();
    await sent.getByRole("button", { name: "Show preview", exact: true }).waitFor();
    assert.equal(
      await source.evaluate((viewer) => viewer.preview.originalText.endsWith("]".repeat(33))),
      true,
      "Full JSON includes the end of the completed capture",
    );
    await sent.getByRole("button", { name: "Fields", exact: true }).waitFor();
    await sent.getByRole("button", { name: "Show preview", exact: true }).click();
    await deferred.waitFor();
    return;
  }
  if (mode === "json-auto-copy") {
    const preview = await source.locator(".source-fallback").textContent();
    await source.evaluate((viewer) => {
      viewer.editor.setPosition({ lineNumber: 1, column: 1 });
      viewer.editor.setScrollTop(0);
      viewer.editor.focus();
    });
    await page.evaluate(() => navigator.clipboard.writeText("before source snapshot copy"));
    await page.keyboard.press("Shift+F10");
    const copy = page.getByRole("menuitem", { name: "Copy body preview", exact: true });
    await copy.waitFor();
    await page.waitForFunction(
      (viewer) => viewer.editor && !viewer.editor.hasWidgetFocus(),
      await source.elementHandle(),
    );
    assert.deepEqual(
      await source.evaluate((viewer) => ({
        focused: viewer.editor.hasWidgetFocus(),
        selected: !viewer.editor.getSelection().isEmpty(),
        scrolled: viewer.editor.getScrollTop() > 0 || viewer.editor.getScrollLeft() > 0,
      })),
      { focused: false, selected: false, scrolled: false },
    );
    await page.evaluate(() => (globalThis.__workspaceFixture.sentIdentityPreview = "appended"));
    const deferred = sent.getByText(/Use Refresh preview to show/);
    await deferred.waitFor();
    await copy.click();
    await copy.waitFor({ state: "hidden" });
    const copied = await page.evaluate(() => navigator.clipboard.readText());
    assert.equal(copied.replace(/\r\n?/g, "\n"), preview.replace(/\r\n?/g, "\n"));
    await viewerChoice.focus();
    await page.evaluate(() => (globalThis.__workspaceFixture.sentIdentityPreview = "whitespace"));
    await sent.getByText("Auto · JSON", { exact: true }).waitFor();
    await deferred.waitFor({ state: "hidden" });
    return;
  }
  if (completeJson) {
    await sent.getByRole("button", { name: "Fields", exact: true }).click();
    const fields = source.getByRole("tree", { name: "Visualization structure" });
    await fields.getByRole("button", { name: "Expand JSON", exact: true }).click();
    await fields.getByRole("treeitem", { name: /^\[0\]/ }).click();
    const selected = fields.getByRole("treeitem", { name: /^\[0\]/, selected: true });
    await selected.waitFor();
    if (fieldsWithExtension) {
      await page.evaluate(() => navigator.clipboard.writeText("before native field copy"));
      await selected.click({ button: "right" });
      const copy = page.getByRole("menuitem", { name: "Copy value", exact: true });
      await copy.waitFor();
      await page.evaluate(() => (globalThis.__workspaceFixture.sentIdentityPreview = "appended"));
      await sent.getByText(/Use Refresh preview to show/).waitFor();
      assert.equal(await selected.isVisible(), true);
      assert.equal(
        await page.evaluate(() => globalThis.__workspaceFixture.sentFieldsExtensionStarted),
        false,
      );
      await copy.click();
      await page.waitForFunction(() => globalThis.__workspaceFixture.sentFieldsExtensionStarted);
      assert.equal(
        await page.evaluate(() => navigator.clipboard.readText()),
        "retained request preview",
      );
      return;
    }
    await refresh.evaluate((button) => {
      button.addEventListener(
        "click",
        () => (globalThis.__workspaceFixture.sentIdentityPreview = "appended"),
        { once: true, capture: true },
      );
    });
    await refresh.click();
    await sent.getByText(/Preview limited to the displayed portion/).waitFor();
    await selected.waitFor();
    assert.equal(
      await fields.getByRole("button", { name: "Collapse JSON", exact: true }).isVisible(),
      true,
    );
    await sent.getByRole("button", { name: "Source", exact: true }).click();
    return;
  }
  if (raw) {
    assert.equal(
      await page.evaluate(() => globalThis.__workspaceFixture.sentIdentityDecode),
      false,
    );
  }
  await source.evaluate((viewer, json) => {
    const column = json ? 2 : 1;
    viewer.editor.setSelection({
      startLineNumber: 32,
      startColumn: column,
      endLineNumber: 32,
      endColumn: column + "retained".length,
    });
    viewer.editor.setScrollTop(550);
    viewer.editor.focus();
    globalThis.__workspaceFixture.sentIdentityModel = viewer.model;
  }, json);
  const readingPosition = () =>
    source.evaluate((viewer) => ({
      top: viewer.editor.getScrollTop(),
      text: viewer.model.getValueInRange(viewer.editor.getSelection()),
      focused: viewer.editor.hasTextFocus(),
      sameModel: viewer.model === globalThis.__workspaceFixture.sentIdentityModel,
    }));
  if (mode === "auto-utf8") {
    await viewerChoice.focus();
  }
  const before = await readingPosition();
  assert.ok(before.top > 0);
  assert.equal(before.text, "retained");
  assert.equal(before.focused, mode !== "auto-utf8");
  const summary = sent.locator(".body-facts summary");
  const shown = await summary.innerText();
  const refreshNotice = sent.getByText(/Use Refresh preview to show/);
  const fullSource = source.locator(".source-fallback").filter({ hasText: /final captured line$/ });
  if (mode === "text-first-refresh") {
    await refresh.evaluate((button) => {
      // The new bytes first arrive with the status read started by Refresh.
      button.addEventListener(
        "click",
        () => (globalThis.__workspaceFixture.sentIdentityPreview = "full"),
        { once: true, capture: true },
      );
    });
    await refresh.click();
    await fullSource.waitFor();
    assert.match(await summary.innerText(), /MB shown/);
    assert.equal(await refreshNotice.count(), 0);
    await refresh.focus();
    const fallbackScroll = await fullSource.evaluate((element) => {
      element.scrollTop = 500;
      return element.scrollTop;
    });
    assert.ok(fallbackScroll > 0);
    await page.evaluate(() => (globalThis.__workspaceFixture.sentIdentityPreview = "full-split"));
    await refreshNotice.waitFor();
    assert.equal(await fullSource.evaluate((element) => element.scrollTop), fallbackScroll);
    assert.equal(await page.evaluate(() => globalThis.__workspaceFixture.sentIdentityRawReads), 0);
    return;
  }
  if (utf8) {
    await page.evaluate(() => (globalThis.__workspaceFixture.sentIdentityPreview = "split"));
    await refreshNotice.waitFor();
    assert.deepEqual(await readingPosition(), before);
    assert.equal(await page.evaluate(() => globalThis.__workspaceFixture.sentIdentityRawReads), 0);
  }
  const invalidJson = source.getByText(/this preview is not a complete JSON document/);
  const explanationCopy = page.getByRole("menuitem", { name: "Copy explanation", exact: true });
  let explanation;
  if (atLimit) {
    await invalidJson.waitFor();
    explanation = await invalidJson.innerText();
    await invalidJson.click({ button: "right" });
    await explanationCopy.waitFor();
  }
  const copy = page.getByRole("menuitem", { name: "Copy", exact: true });
  const scrollPane = sent.locator(".body-scroll");
  const scrollPosition = () => scrollPane.evaluate((pane) => [pane.scrollTop, pane.scrollLeft]);
  const beforeCopy = mode === "text" ? await scrollPosition() : null;
  if (mode === "text") {
    assert.equal(
      await source.evaluate((viewer) =>
        viewer.editor
          .getVisibleRanges()
          .some((range) => range.containsPosition(viewer.editor.getSelection().getStartPosition())),
      ),
      false,
      "The copy shortcut starts with the selected text outside the viewport",
    );
    await page.evaluate(() => navigator.clipboard.writeText("before live source copy"));
    await page.keyboard.press("Shift+F10");
    await copy.waitFor();
  }
  await page.evaluate(() => (globalThis.__workspaceFixture.sentIdentityPreview = "appended"));
  if (atLimit) {
    await page.waitForFunction(
      () => globalThis.__workspaceFixture.sentIdentityObservedBytes > 262144,
    );
    assert.equal(await invalidJson.innerText(), explanation);
    await explanationCopy.click();
    assert.equal(await page.evaluate(() => navigator.clipboard.readText()), explanation);
    await source.getByText(/JSON fields are unavailable for this incomplete preview/).waitFor();
    assert.match(await summary.innerText(), /preview limited/);
    const { top, text, sameModel } = await readingPosition();
    assert.deepEqual(
      { top, text, sameModel },
      { top: before.top, text: before.text, sameModel: true },
    );
    return;
  }
  if (mode === "json-auto") {
    await refreshNotice.waitFor();
    assert.equal(await summary.innerText(), shown);
    assert.deepEqual(await readingPosition(), before);
    await refresh.click();
    await sent.getByText("Auto · JSON", { exact: true }).waitFor();
    return;
  }
  await source
    .locator(".source-fallback")
    .filter({ hasText: json ? /\]\s*$/ : /newly captured tail\s*$/ })
    .waitFor({ state: "attached" });
  assert.equal(
    await source.evaluate(
      (viewer, suffix) => viewer.model.getValue().endsWith(suffix),
      json ? '"split line"\n]\n' : `split line\n${utf8 ? "🎉 " : ""}newly captured tail\n`,
    ),
    true,
  );
  if (mode === "text") {
    await copy.click();
    await copy.waitFor({ state: "hidden" });
    assert.equal(await page.evaluate(() => navigator.clipboard.readText()), "retained");
    assert.deepEqual(await scrollPosition(), beforeCopy);
  }
  assert.deepEqual(await readingPosition(), before);
  if (utf8) {
    await refreshNotice.waitFor({ state: "hidden" });
    if (mode === "text-utf8") {
      await page.evaluate(
        () => (globalThis.__workspaceFixture.sentIdentityPreview = "invalid-terminal"),
      );
      await refreshNotice.waitFor();
      assert.deepEqual(await readingPosition(), before);
      await refresh.click();
      await sent.getByText("body is not valid presentable Unicode text", { exact: true }).waitFor();
      await source.waitFor({ state: "detached" });
    }
    if (raw) {
      await decode.check();
    }
    return;
  }
  if (json) {
    await sent.getByRole("button", { name: "Fields", exact: true }).click();
    assert.equal(await source.getByText(/JSON fields are unavailable/).count(), 0);
    const fields = source.getByRole("tree", { name: "Visualization structure" });
    await fields.getByRole("button", { name: "Expand JSON", exact: true }).click();
    const firstField = fields.getByRole("treeitem", { name: /^\[0\]/ });
    await firstField.click();
    await fields.getByRole("treeitem", { name: /^\[0\]/, selected: true }).waitFor();
    await page.evaluate(() => (globalThis.__workspaceFixture.sentIdentityPreview = "whitespace"));
    await refreshNotice.waitFor();
    assert.equal(await firstField.getAttribute("aria-selected"), "true");
    assert.equal(
      await fields.getByRole("button", { name: "Collapse JSON", exact: true }).isVisible(),
      true,
    );
    await sent.getByRole("button", { name: "Source", exact: true }).click();
    await refresh.click();
    await refreshNotice.waitFor({ state: "hidden" });
    return;
  }
  const appendedSummary = await summary.innerText();
  await page.evaluate(() => (globalThis.__workspaceFixture.sentIdentityPreview = "full"));
  await refreshNotice.waitFor();
  assert.equal(await summary.innerText(), appendedSummary);
  assert.deepEqual(await readingPosition(), before);
  await refresh.click();
  await fullSource.waitFor();
  assert.match(await summary.innerText(), /MB shown/);
}

async function checkSentHexCopyDuringGrowth(page, sent, viewer = "hex") {
  const auto = viewer !== "hex";
  const extension = viewer === "extension";
  const sessionId = "1".padStart(32, "0");
  const selectedBytes = 160 * 1024;
  const initialBytes = selectedBytes + Number(auto);
  const intermediateBytes = 176 * 1024;
  const grownBytes = 192 * 1024;
  await page.evaluate(
    ({ sessionId, selectedBytes, initialBytes, auto, extension }) => {
      const state = globalThis.__workspaceFixture;
      const invoke = window.__TAURI_INTERNALS__.invoke;
      const emoji = [0xf0, 0x9f, 0x8e, 0x89];
      const byteAt = (index) =>
        (auto ? emoji[index - selectedBytes] : undefined) ?? 65 + (index % 26);
      state.sentHexRetained = initialBytes;
      state.sentHexComplete = false;
      state.sentHexMiddlePageReads = 0;
      state.sentHexTerminalChoices = 0;
      state.sentHexExtensionStarted = false;
      state.releaseSentHexValidation = null;
      state.releaseSentHexCopy = null;
      window.__TAURI_INTERNALS__.invoke = async (command, args) => {
        const retainedBytes = state.sentHexRetained;
        const complete = state.sentHexComplete;
        const metadata = {
          exchangeId: sessionId,
          boundary: "upstream-request",
          lengthKnown: complete,
          observedBytes: retainedBytes,
          retainedBytes,
          wireBodyBytes: complete ? retainedBytes : null,
          availability: complete ? "complete" : "capturing",
          mediaType: auto ? "text/plain" : "application/octet-stream",
          charset: auto ? "utf-8" : null,
          contentCodings: [],
          sha256: complete ? "a".repeat(64) : null,
          reason: null,
        };
        if (command === "session_detail" && args.id === sessionId) {
          state.sentHexStatusSize = retainedBytes;
          return {
            id: sessionId,
            terminalState: complete ? "completed" : "active",
            requests: [
              {
                boundary: "upstream-request",
                method: "GET",
                target: "/wiki/Main_Page",
                protocol: "HTTP/1.1",
                status: null,
                headers: [],
              },
            ],
            responses: [],
            storedBodies: [metadata],
          };
        }
        if (command === "visualizer_choices" && args.selection.sessionId === sessionId) {
          if (!complete) return [];
          state.sentHexTerminalChoices++;
          const body = args.selection.surface === "body";
          if (body && !extension) return [];
          return [
            {
              extensionId: "fixture",
              visualizerId: body ? "prepared-body" : "prepared-headers",
              name: body ? "Prepared body visualizer" : "Prepared headers visualizer",
              automatic: body,
            },
          ];
        }
        if (command === "activate_visualizer" && args.request.visualizerId === "prepared-body") {
          state.sentHexExtensionStarted = true;
          throw new Error("The fixture visualizer does not recognize this body");
        }
        if (auto && command === "inspect_body" && args.request.sessionId === sessionId) {
          const split = retainedBytes === initialBytes;
          const display = split
            ? ""
            : new TextDecoder("utf-8", { fatal: true }).decode(
                Uint8Array.from({ length: retainedBytes }, (_, index) => byteAt(index)),
              );
          state.sentHexPreviewSize = retainedBytes;
          return {
            metadata,
            representation: split ? "bytes" : "original-text",
            display,
            bytesBase64: split ? "8A==" : null,
            displayBytes: retainedBytes,
            warning: null,
            decoded: false,
            truncated: false,
          };
        }
        if (command !== "read_body_range" || args.request.sessionId !== sessionId) {
          return invoke(command, args);
        }
        const { offset, maxBytes } = args.request;
        const start = Number(offset);
        const count = Math.min(maxBytes, retainedBytes - start);
        if (start === 65536 && state.sentHexMiddlePageReads < 2) {
          const gate = ++state.sentHexMiddlePageReads === 1 ? "Validation" : "Copy";
          await new Promise((resolve) => (state[`releaseSentHex${gate}`] = resolve));
        }
        const header = new TextEncoder().encode(
          JSON.stringify({ metadata, offset, totalBytes: String(retainedBytes), readLimit: 65536 }),
        );
        const frame = new Uint8Array(4 + header.length + count);
        new DataView(frame.buffer).setUint32(0, header.length, true);
        frame.set(header, 4);
        for (let index = 0; index < count; index++) {
          frame[4 + header.length + index] = byteAt(start + index);
        }
        if (start === 0 && !auto) state.sentHexPreviewSize = retainedBytes;
        return frame.buffer;
      };
    },
    { sessionId, selectedBytes, initialBytes, auto, extension },
  );
  await sent
    .getByRole("combobox", { name: "Body viewer", exact: true })
    .selectOption(auto ? "auto" : "bytes");
  await sent.getByRole("button", { name: "Refresh preview" }).click();
  const summary = sent.locator(".body-facts summary");
  await summary.filter({ hasText: /160\.0 KB retained/ }).waitFor();
  const grid = sent.getByRole("grid", { name: "Hex byte viewer" });
  const placeholder = "Before copying the prepared request bytes";
  await page.evaluate((value) => navigator.clipboard.writeText(value), placeholder);
  await grid.press("Control+a");
  const lastByte = grid.locator(`[data-byte="${initialBytes - 1}"][data-column="hex"]`);
  await lastByte.filter({ hasText: auto ? /^F0$/ : /^4E$/ }).waitFor();
  if (auto) {
    // Select the complete text prefix and leave out the trailing UTF-8 lead byte.
    await grid.press("Shift+ArrowLeft");
  }
  const holdMenuRender = viewer === "hex";
  if (holdMenuRender) {
    await sent.locator("hex-viewer").evaluate((viewer) => {
      const openMenu = viewer.openMenu;
      const whenRendered = viewer.$whenRendered;
      Object.defineProperty(viewer, "openMenu", {
        configurable: true,
        value: (...args) => {
          delete viewer.openMenu;
          Object.defineProperty(viewer, "$whenRendered", {
            configurable: true,
            value: async () => {
              delete viewer.$whenRendered;
              await new Promise((resolve) => {
                globalThis.__workspaceFixture.releaseSentHexMenuRender = resolve;
              });
              return whenRendered.call(viewer);
            },
          });
          return openMenu.apply(viewer, args);
        },
      });
    });
  }
  await grid.press("Control+Alt+c");
  const publishIntermediateSize = async () => {
    await page.evaluate(
      (size) => (globalThis.__workspaceFixture.sentHexRetained = size),
      intermediateBytes,
    );
    await page.waitForFunction(
      (size) => globalThis.__workspaceFixture.sentHexPreviewSize === size,
      intermediateBytes,
    );
  };
  if (holdMenuRender) {
    await page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseSentHexMenuRender);
    await publishIntermediateSize();
    assert.match(await summary.innerText(), /160\.0 KB retained/);
    await page.evaluate(() => globalThis.__workspaceFixture.releaseSentHexMenuRender());
  }
  const utf8 = sent.getByRole("menuitem", { name: "UTF-8", exact: true });
  await utf8.waitFor();
  await page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseSentHexValidation);
  if (!holdMenuRender) {
    await publishIntermediateSize();
  }
  await page.evaluate((size) => {
    globalThis.__workspaceFixture.sentHexRetained = size;
    globalThis.__workspaceFixture.sentHexComplete = true;
  }, grownBytes);
  await page.waitForFunction(
    (size) =>
      globalThis.__workspaceFixture.sentHexStatusSize === size &&
      globalThis.__workspaceFixture.sentHexTerminalChoices === 2,
    grownBytes,
  );
  if (!extension) {
    await sent
      .locator(
        'select[aria-label="Headers viewer"] option[value="extension:fixture:prepared-headers"]',
      )
      .waitFor({ state: "attached" });
  }
  assert.equal(
    await page.evaluate(() => globalThis.__workspaceFixture.sentHexPreviewSize),
    intermediateBytes,
  );
  assert.match(await summary.innerText(), /160\.0 KB retained/);
  await page.evaluate(() => globalThis.__workspaceFixture.releaseSentHexValidation());
  await utf8.click();
  await page.waitForFunction(() => !!globalThis.__workspaceFixture.releaseSentHexCopy);
  assert.match(await summary.innerText(), /160\.0 KB retained/);
  assert.equal(
    await page.evaluate(() => globalThis.__workspaceFixture.sentHexExtensionStarted),
    false,
  );
  await page.evaluate(() => globalThis.__workspaceFixture.releaseSentHexCopy());
  if (extension) {
    await page.waitForFunction(() => globalThis.__workspaceFixture.sentHexExtensionStarted);
  }
  await summary.filter({ hasText: auto ? /192\.0 KB shown/ : /192\.0 KB retained/ }).waitFor();
  if (auto) {
    await grid.waitFor({ state: "detached" });
    await sent
      .locator("body-source-viewer .source-fallback")
      .filter({ hasText: /🎉/ })
      .waitFor({ state: "attached" });
  }
  const expected = Buffer.from(
    Uint8Array.from({ length: selectedBytes }, (_, index) => 65 + (index % 26)),
  ).toString("utf8");
  assert.equal(await page.evaluate(() => navigator.clipboard.readText()), expected);
}

async function expandedFollow(page, outcome) {
  const workspace = await setup(page, { immediate: outcome === "response" });
  const editor = workspace.locator("paused-exchange");
  await page.evaluate((outcome) => {
    const state = globalThis.__workspaceFixture;
    const invoke = window.__TAURI_INTERNALS__.invoke;
    let reject = outcome === "waiting";
    window.__TAURI_INTERNALS__.invoke = async (command, args) => {
      if (
        command !== "decide_desktop_breakpoint" ||
        !args.action.action.endsWith("and-pause-response")
      ) {
        return invoke(command, args);
      }
      if (reject) {
        reject = false;
        throw new Error("Temporary decision failure");
      }
      const status = await invoke(command, args);
      await new Promise((release) => {
        state.releaseExpandedFollow = release;
      });
      if (outcome === "ended") {
        status.endedResponseFollows = [args.correlation.exchangeId];
      }
      return status;
    };
  }, outcome);
  const body = editor.locator("paused-body-editor");
  await press(page, body.getByRole("button", { name: "Expand editor", exact: true }));
  const modal = body.locator("dialog:modal");
  const send = body.getByRole("button", { name: /Continue and pause response/ });
  await modal.waitFor();
  await press(
    page,
    body.getByRole("checkbox", { name: /Pause on this request.s response/ }),
    "Space",
  );
  if (outcome === "response") {
    await body.locator(".monaco-editor-host[data-editor-ready]").waitFor();
    await body.evaluate((element) => element.focusEditor());
    await page.keyboard.press("Control+Enter");
  } else {
    await press(page, send, "Control+Enter");
  }
  if (outcome === "waiting") {
    await body
      .locator(".paused-expanded-feedback")
      .getByText(/Decision failed.*Temporary decision failure/)
      .waitFor();
    assert.equal(await modal.isVisible(), true);
    await press(page, send);
  }
  await page.waitForFunction(() => globalThis.__workspaceFixture.releaseExpandedFollow);
  assert.equal(await modal.isVisible(), true, "The modal stays open until the decision receipt");
  const movedFocus = outcome === "focus-moved" || outcome === "focus-outside";
  const fullUrl = editor.getByRole("button", { name: "Show full URL", exact: true });
  if (movedFocus) {
    const returnButton = modal.getByRole("button", { name: "Return to panel", exact: true });
    await tabTo(page, returnButton);
    if (outcome === "focus-outside") {
      await page.keyboard.press("Enter");
      await tabTo(page, fullUrl);
    }
  }
  await page.evaluate(() => globalThis.__workspaceFixture.releaseExpandedFollow());
  await modal.waitFor({ state: "hidden" });
  if (outcome === "response") {
    await editor.getByRole("button", { name: "Continue response", exact: true }).waitFor();
    await editor.locator(".paused-card-title h2:focus").waitFor();
  } else {
    const notice = workspace.locator(".breakpoint-follow-status p:focus");
    if (movedFocus) {
      const waiting = workspace
        .locator(".breakpoint-follow-status p")
        .filter({ hasText: /Waiting for the response/ });
      await waiting.waitFor();
      const focus = outcome === "focus-outside" ? fullUrl : waiting;
      await focus.and(workspace.locator(":focus")).waitFor();
      await arrive(page, pause(3, { exchangeId: 1, phase: "response-message", matched: false }));
      await workspace.getByRole("button", { name: "Open paused response", exact: true }).waitFor();
      assert.equal(await editor.getByRole("textbox", { name: "Status", exact: true }).count(), 0);
      if (outcome === "focus-outside") {
        assert.equal(await fullUrl.evaluate((button) => button.matches(":focus")), true);
      }
      return;
    }
    if (outcome === "waiting") {
      await notice.filter({ hasText: /Waiting for the response/ }).waitFor();
      await page.evaluate(() => {
        globalThis.__workspaceFixture.endedResponseFollows = ["1".padStart(32, "0")];
      });
    }
    await notice.filter({ hasText: /exchange ended before its response paused/i }).waitFor();
  }
}

async function followResponse(page, root, immediate, acknowledgment) {
  const workspace = await setup(page, { immediate, acknowledgment, codedDraft: !immediate });
  const editor = workspace.locator("paused-exchange");
  async function checkDecodedDraft(inspector) {
    await press(page, inspector.getByRole("button", { name: "Body", exact: true }));
    const facts = inspector.locator(".body-facts");
    await facts.getByText("3 B · decoded draft", { exact: true }).waitFor();
    await press(page, facts.locator("summary"));
    await facts.getByText(/Originally encoded with gzip/).waitFor();
    assert.doesNotMatch(await facts.textContent(), /23 B/);
  }
  if (!immediate) {
    const value = editor.getByRole("textbox", { name: "Header value 1", exact: true });
    await tabTo(page, value);
    await page.keyboard.press("Control+a");
    await page.keyboard.type("edited-tag");
    await press(page, editor.getByRole("button", { name: "Inspect", exact: true }));
    const preview = editor.locator('message-inspector[side="request"]').filter({ visible: true });
    await checkDecodedDraft(preview);
    await press(page, editor.getByRole("button", { name: "Edit", exact: true }));
  }
  await press(
    page,
    editor.getByRole("checkbox", { name: /Pause on this request.s response/ }),
    "Space",
  );
  const send = editor.getByRole("button", {
    name: immediate ? /Continue and pause response/ : /Send edited request/,
  });
  await press(page, send);
  if (acknowledgment) {
    await workspace
      .getByText("Waiting for the decision…", { exact: true })
      .filter({ visible: true })
      .first()
      .waitFor();
    await page.waitForFunction(() => globalThis.__workspaceFixture.releaseDecisionAcknowledgment);
    await expireRequestBeforeReceipt(page);
    assert.equal(
      await workspace
        .getByText(/Time ran out|closed when time ran out/i)
        .filter({ visible: true })
        .count(),
      0,
    );
    await page.evaluate(() => globalThis.__workspaceFixture.releaseDecisionAcknowledgment());
  }
  if (!immediate) {
    await workspace
      .getByText(/Waiting for (?:the )?response/i)
      .filter({ visible: true })
      .first()
      .waitFor();
    await arrive(
      page,
      pause(2, { exchangeId: 2, phase: "response-message", matched: false, path: "/unrelated" }),
    );
    await page.waitForFunction(() =>
      document
        .querySelector("app-shell")
        .breakpoints.pausedExchanges.some((row) => row.decisionId === 2),
    );
    await workspace
      .getByText(/Waiting for (?:the )?response/i)
      .filter({ visible: true })
      .first()
      .waitFor();
    await arrive(page, pause(3, { exchangeId: 1, phase: "response-message", matched: false }));
  }
  const status = editor.getByRole("textbox", { name: "Status", exact: true });
  await status.waitFor();
  assert.equal(await status.inputValue(), "304");
  await editor.getByText(/Response headers and body · HTTP 304/).waitFor();
  await editor
    .getByText(/304.*no (response )?body/i)
    .filter({ visible: true })
    .first()
    .waitFor();
  const continuation = editor.getByRole("button", { name: /^Continue response/ });
  await continuation.waitFor();
  const bounds = await continuation.boundingBox();
  assert.ok(
    bounds && bounds.y >= 0 && bounds.y + bounds.height <= 601,
    "Response continuation is visible at 800×600",
  );
  await page.waitForFunction(() => {
    let focused = document.activeElement;
    while (focused?.shadowRoot?.activeElement) focused = focused.shadowRoot.activeElement;
    return /^H[1-6]$/.test(focused?.tagName ?? "");
  });
  await page.keyboard.press("Enter");
  assert.equal(
    await page.evaluate(() => globalThis.__workspaceFixture.breakpointDecisions.length),
    1,
  );
  if (!immediate) {
    const value = editor.getByRole("textbox", { name: "Header value 1", exact: true });
    await tabTo(page, value);
    await page.keyboard.press("Control+a");
    await page.keyboard.type("review-tag");
    const responseTab = editor.getByRole("radio", { name: "Response", exact: true });
    await press(page, responseTab, "ArrowLeft");
    const sent = editor.locator('message-inspector[side="request"]').filter({ visible: true });
    await sent.getByRole("cell", { name: "edited-tag", exact: true }).waitFor();
    await sent.getByRole("cell", { name: "observed", exact: true }).waitFor();
    await checkSentPreviewRefresh(page, sent);
    const stage = editor.getByRole("combobox", { name: "Request stage" });
    assert.equal(await stage.locator("option:checked").textContent(), "Prepared for server");
    await press(page, stage, "End");
    assert.equal(await stage.locator("option:checked").textContent(), "Submitted draft");
    await sent.getByRole("cell", { name: "edited-tag", exact: true }).waitFor();
    await sent.getByRole("cell", { name: "observed", exact: true }).waitFor({ state: "hidden" });
    await checkDecodedDraft(sent);
    const viewer = sent.getByRole("combobox", { name: "Body viewer", exact: true });
    await viewer.selectOption("original-text");
    await sent
      .locator(".source-fallback")
      .filter({ hasText: /^abc$/ })
      .waitFor({ state: "attached" });
    await press(page, stage, "Home");
    await sent.locator('.message-content[data-mode="body"]').waitFor();
    await sent
      .locator(".source-fallback")
      .filter({ hasText: /^retained request preview/ })
      .waitFor({ state: "attached" });
    assert.equal(await viewer.inputValue(), "original-text");
    await stage.and(editor.locator(":focus")).waitFor();
    await press(page, sent.getByRole("button", { name: "Split", exact: true }));
    await press(page, stage, "End");
    await sent.locator('.message-content[data-mode="split"]').waitFor();
    await sent.getByText("3 B · decoded draft", { exact: true }).waitFor();
    await sent.getByRole("cell", { name: "edited-tag", exact: true }).waitFor();
    assert.equal(await viewer.inputValue(), "original-text");
    await press(page, stage, "Home");
    await viewer.selectOption("metadata");
    await press(page, stage, "End");
    await viewer.locator('option[value="metadata"]').waitFor({ state: "detached" });
    assert.equal(await viewer.inputValue(), "auto");
    await sent.locator('.message-content[data-mode="split"]').waitFor();
    await press(page, sent.getByRole("button", { name: "Headers", exact: true }));
    await press(page, stage, "Home");
    await sent.getByRole("cell", { name: "observed", exact: true }).waitFor();
    await press(page, editor.getByRole("radio", { name: "Request", exact: true }), "ArrowRight");
    assert.equal(await value.inputValue(), "review-tag");
    await press(page, editor.getByRole("button", { name: "Inspect", exact: true }));
    const preview = editor.locator('message-inspector[side="response"]');
    await press(page, preview.getByRole("button", { name: "Headers", exact: true }));
    await preview.getByRole("cell", { name: "review-tag", exact: true }).waitFor();
    await press(page, preview.getByRole("button", { name: "Body", exact: true }));
    await press(page, preview.getByText("Body options", { exact: true }));
    await checkPreviewDoesNotSend(page, preview);
    await press(page, editor.getByRole("button", { name: "Edit", exact: true }));
    await page.screenshot({
      path: resolve(root, "../../../target/ui-check/breakpoint-follow-response-compact.png"),
    });
    const queue = workspace.getByRole("grid", { name: "Paused traffic", exact: true });
    const back = workspace.getByRole("button", { name: "Back to paused traffic", exact: true });
    await page.setViewportSize({ width: 1200, height: 800 });
    await sent.getByRole("cell", { name: "edited-tag", exact: true }).waitFor();
    assert.equal(await value.isVisible(), true, "Both message panes fit at intermediate width");
    await queue.waitFor({ state: "hidden" });
    await back.waitFor({ state: "visible" });
    assert.equal(await back.locator(".queue-back-count").textContent(), "(2)");
    assert.equal(
      await back.evaluate((button) => button.ariaDescribedByElements[0]?.textContent),
      "2 paused exchanges",
    );
    await page.screenshot({
      path: resolve(root, "../../../target/ui-check/breakpoint-follow-response-intermediate.png"),
    });
    await tabTo(page, stage);
    await page.setViewportSize({ width: 800, height: 600 });
    await stage.and(editor.locator(":focus")).waitFor();
    await value.waitFor({ state: "hidden" });

    await page.setViewportSize({ width: 1440, height: 900 });
    await sent.getByRole("cell", { name: "edited-tag", exact: true }).waitFor();
    assert.equal(await value.isVisible(), true);
    await queue.waitFor({ state: "visible" });
    await page.screenshot({
      path: resolve(root, "../../../target/ui-check/breakpoint-follow-response-wide.png"),
    });
    await page.setViewportSize({ width: 1200, height: 800 });
    await value.focus();
    const requestHeaders = sent.getByRole("button", { name: "Headers", exact: true });
    await tabTo(page, requestHeaders);
    await page.setViewportSize({ width: 800, height: 600 });
    await requestHeaders.and(editor.locator(":focus")).waitFor();
    await value.waitFor({ state: "hidden" });
    await press(page, editor.getByRole("radio", { name: "Request", exact: true }), "ArrowRight");
    assert.equal(await value.inputValue(), "review-tag");
  }
  if (immediate) {
    await press(page, editor.getByRole("radio", { name: "Response", exact: true }), "ArrowLeft");
    const sent = editor.locator('message-inspector[side="request"]').filter({ visible: true });
    if (acknowledgment) {
      await checkSentPreviewRefresh(page, sent, true);
    } else {
      await checkSentPreviewDecoding(page, sent);
      await checkSentPreviewAppend(page, sent);
      await checkSentPreviewAppend(page, sent, "text-first-refresh");
      await checkSentPreviewAppend(page, sent, "json-text");
      await checkSentPreviewAppend(page, sent, "json-auto");
      await checkSentPreviewAppend(page, sent, "json-full");
      await checkSentPreviewAppend(page, sent, "json-auto-copy");
      await checkSentPreviewAppend(page, sent, "json-cap");
      await checkSentPreviewAppend(page, sent, "json-cap-fields");
      await checkSentPreviewAppend(page, sent, "text-utf8");
      await checkSentPreviewAppend(page, sent, "auto-utf8");
      await checkSentPreviewAppend(page, sent, "json-fields-extension");
      await checkSentHexCopyDuringGrowth(page, sent);
      await checkSentHexCopyDuringGrowth(page, sent, "auto");
      await checkSentHexCopyDuringGrowth(page, sent, "extension");
      await checkSentPlainPreviewCopy(page, sent);
    }
    await press(page, editor.getByRole("radio", { name: "Request", exact: true }), "ArrowRight");
    await press(page, continuation);
  } else {
    await press(
      page,
      editor.getByRole("textbox", { name: "Header value 1", exact: true }),
      "Control+Enter",
    );
  }
  await page.waitForFunction(() => globalThis.__workspaceFixture.breakpointDecisions.length === 2);
  assert.equal(
    await page.evaluate(
      () => globalThis.__workspaceFixture.breakpointDecisions[1].correlation.decisionId,
    ),
    3,
  );
  if (!immediate) await workspace.locator('[data-decision-id="2"]').waitFor();
}

async function followResponseWhileReading(page) {
  const workspace = await setup(page, { extraRequestHeaders: 60 });
  const editor = workspace.locator("paused-exchange");
  await editor.getByRole("checkbox", { name: /Pause on this request.s response/ }).check();
  await editor.getByRole("button", { name: /Continue and pause response/ }).click();

  const notice = workspace.locator(".breakpoint-follow-notice:focus");
  const headers = editor
    .locator('message-inspector[side="request"] .headers-view')
    .filter({ visible: true });
  await notice.waitFor();
  await headers.hover();
  const before = await headers.evaluate((node) => node.scrollTop);
  await page.mouse.wheel(0, 240);
  await page.waitForFunction(({ surface, before }) => surface.scrollTop > before, {
    surface: await headers.elementHandle(),
    before,
  });
  const readingPosition = await headers.evaluate((node) => node.scrollTop);

  await arrive(page, pause(3, { exchangeId: 1, phase: "response-head", matched: false }));
  const open = workspace.getByRole("button", { name: "Open paused response" });
  await open.waitFor();
  await notice.waitFor();
  await page.evaluate(async () => {
    const workspace = document.querySelector("app-shell").breakpoints;
    await workspace.refreshBreakpoints();
    await workspace.refreshBreakpoints();
  });
  assert.ok((await headers.evaluate((node) => node.scrollTop)) >= readingPosition);

  await press(page, editor.getByRole("radio", { name: "Request", exact: true }), "ArrowRight");
  const responsePane = editor.getByRole("region", { name: "Response", exact: true });
  await responsePane.getByText("The response is paused.", { exact: true }).waitFor();
  await responsePane
    .getByText("Waiting for response…", { exact: true })
    .waitFor({ state: "hidden" });
  await press(page, open);
  await editor.getByRole("button", { name: "Continue response", exact: true }).waitFor();
  assert.equal(
    await editor.getByRole("textbox", { name: "Status", exact: true }).inputValue(),
    "304",
  );
}

async function releasedRequestEditorLifecycle(page) {
  const workspace = await setup(page, {
    codedDraft: true,
    converterEvidence: true,
    redactDraftHeaders: true,
  });
  const editor = workspace.locator("paused-exchange");
  const body = editor.locator("paused-body-editor");
  const headers = editor.locator(".paused-fields header-editor");
  const values = await headers
    .getByRole("textbox", { name: /^Header value / })
    .evaluateAll((inputs) => inputs.map((input) => input.value));
  assert.ok(values.includes("Bearer fixture-auth"), "The live editor contains the credential.");
  await body.scrollIntoViewIfNeeded();
  await body.locator(".monaco-editor-host[data-editor-ready]").waitFor();
  const model = await body.evaluateHandle((element) => element.model);
  try {
    await editor.getByRole("button", { name: "Inspect", exact: true }).click();
    await body.waitFor({ state: "hidden" });
    assert.equal(await model.evaluate((value) => value.isDisposed()), false);
    await editor.getByRole("button", { name: "Edit", exact: true }).click();
    await body.waitFor();
    assert.equal(await body.evaluate((element, same) => element.model === same, model), true);
    await editor.getByRole("checkbox", { name: /Pause on this request.s response/ }).check();
    await editor.getByRole("button", { name: /Continue and pause response/ }).click();
    await workspace.getByText("Waiting for the response…", { exact: true }).waitFor();
    await body.waitFor({ state: "detached" });
    await headers.waitFor({ state: "detached" });
    assert.equal(await model.evaluate((value) => value.isDisposed()), true);
    assert.equal(
      await editor.evaluate((element) => !element.pausedBodyEditor && !element.pausedHeadersEditor),
      true,
    );

    const submitted = editor.locator('message-inspector[pane="breakpoint-current"]');
    await submitted.getByRole("row", { name: /Authorization \[redacted\]/ }).waitFor();
    const bodyTab = submitted.getByRole("button", { name: "Body", exact: true });
    await bodyTab.click();
    await submitted.getByText("3 B · decoded draft", { exact: true }).waitFor();

    await workspace.getByRole("tab", { name: /^Rules/ }).click();
    await page.evaluate(() => {
      const state = globalThis.__workspaceFixture;
      const invoke = window.__TAURI_INTERNALS__.invoke;
      window.__TAURI_INTERNALS__.invoke = async (command, args) => {
        if (command === "rearm_breakpoint_rule") {
          await new Promise((release) => {
            state.releaseReplacementFollow = release;
          });
        }
        return invoke(command, args);
      };
    });
    await workspace.getByRole("button", { name: "Pause on next match for Wiki pages" }).click();
    await page.waitForFunction(() => globalThis.__workspaceFixture.releaseReplacementFollow);
    await workspace.getByRole("tab", { name: /^Paused traffic/ }).click();
    await bodyTab.focus();
    await page.evaluate(() => globalThis.__workspaceFixture.releaseReplacementFollow());
    await workspace.getByText("Waiting for the next match · Wiki pages", { exact: true }).waitFor();
    await submitted.getByText("3 B · decoded draft", { exact: true }).waitFor();
    assert.equal(await body.count(), 0);
    assert.equal(await headers.count(), 0);

    await editor.getByRole("radio", { name: "Response", exact: true }).check();
    await editor.getByText("Request continued. Check paused traffic for its response.").waitFor();
  } finally {
    await model.dispose();
  }
}

async function rearmBeforeResponseFollowReceipt(page) {
  const workspace = await setup(page, {
    codedDraft: true,
    converterEvidence: true,
    redactAtRelease: true,
  });
  const editor = workspace.locator("paused-exchange");
  const body = editor.locator("paused-body-editor");
  const headers = editor.locator(".paused-fields header-editor");
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    const invoke = window.__TAURI_INTERNALS__.invoke;
    window.__TAURI_INTERNALS__.invoke = async (command, args) => {
      const result = await invoke(command, args);
      if (
        command === "decide_desktop_breakpoint" &&
        args.action.action === "continue-and-pause-response"
      ) {
        await new Promise((release) => {
          state.releaseDecisionAcknowledgment = release;
        });
      }
      return result;
    };
  });
  await body.scrollIntoViewIfNeeded();
  await body.locator(".monaco-editor-host[data-editor-ready]").waitFor();
  const model = await body.evaluateHandle((element) => element.model);
  try {
    await editor.getByRole("checkbox", { name: /Pause on this request.s response/ }).check();
    await editor.getByRole("button", { name: /Continue and pause response/ }).click();
    await page.waitForFunction(() => globalThis.__workspaceFixture.releaseDecisionAcknowledgment);
    await workspace.getByRole("tab", { name: /^Rules/ }).click();
    await workspace.getByRole("button", { name: "Pause on next match for Wiki pages" }).click();
    const waiting = workspace.getByText("Waiting for the next match · Wiki pages", { exact: true });
    await waiting.waitFor();

    await workspace.getByRole("tab", { name: /^Paused traffic/ }).click();
    await page.evaluate(() => globalThis.__workspaceFixture.releaseDecisionAcknowledgment());
    const submitted = editor.locator('message-inspector[pane="breakpoint-current"]');
    await submitted.getByRole("row", { name: /Authorization \[redacted\]/ }).waitFor();
    await body.waitFor({ state: "detached" });
    await headers.waitFor({ state: "detached" });
    assert.equal(await model.evaluate((value) => value.isDisposed()), true);
    assert.equal(await waiting.isVisible(), true);

    await arrive(page, pause(5, { revision: 2, path: "/next-page" }));
    const openMatch = workspace.getByRole("button", { name: "Open next match", exact: true });
    await openMatch.waitFor();
    assert.equal(await submitted.isVisible(), true);
    await openMatch.click();
    await editor.getByRole("heading", { name: /\/next-page$/ }).waitFor();
  } finally {
    await model.dispose();
  }
}

async function switchCachedPreparedRequests(page) {
  const workspace = await setup(page);
  const editor = workspace.locator("paused-exchange");
  const sent = editor.locator('message-inspector[pane="breakpoint-request-reference"]');
  const queue = workspace.getByRole("button", { name: "Back to paused traffic", exact: true });
  const row = (id) => workspace.locator(`[data-decision-id="${id}"]`);
  const prepared = (id, name) =>
    pause(id, { phase: "response-head", matched: false, path: `/prepared-${name}` });
  const first = prepared(2, "first");
  const second = prepared(3, "second");

  await page.evaluate(
    ([first, second]) => {
      const state = globalThis.__workspaceFixture;
      const invoke = window.__TAURI_INTERNALS__.invoke;
      const captures = new Map([
        [first.exchangeId, "First prepared request body"],
        [second.exchangeId, "Second prepared request body"],
      ]);
      window.__TAURI_INTERNALS__.invoke = async (command, args) => {
        if (command === "breakpoint_detail") {
          const detail = await invoke(command, args);
          if (captures.has(detail.exchangeId)) {
            detail.sentRequest.path_and_query = detail.pathAndQuery;
          }
          return detail;
        }
        const id = command === "inspect_body" ? args.request.sessionId : args?.id;
        const display = captures.get(id);
        if (!display || (command !== "session_detail" && command !== "inspect_body")) {
          return invoke(command, args);
        }
        const metadata = {
          exchangeId: id,
          boundary: "upstream-request",
          availability: "complete",
          observedBytes: display.length,
          retainedBytes: display.length,
          wireBodyBytes: display.length,
          lengthKnown: true,
          mediaType: "text/plain",
          charset: "utf-8",
          contentCodings: [],
        };
        if (command === "session_detail") {
          return {
            id,
            terminalState: "completed",
            requests: [],
            responses: [],
            storedBodies: [metadata],
          };
        }
        if (id === second.exchangeId && state.delayPreparedBody) {
          await new Promise((resolve) => (state.releasePreparedBody = resolve));
        }
        return {
          metadata,
          representation: "original-text",
          display,
          displayBytes: display.length,
          decoded: false,
          truncated: false,
        };
      };
      state.paused.push(first, second);
    },
    [first, second],
  );

  async function openResponse(item) {
    await queue.click();
    await row(item.decisionId).click();
    await editor.getByRole("heading", { name: new RegExp(`${item.pathAndQuery}$`) }).waitFor();
    await editor.getByRole("radio", { name: "Request", exact: true }).check();
    await sent
      .getByText(new RegExp(`${item.pathAndQuery}$`))
      .filter({ visible: true })
      .waitFor();
  }

  await openResponse(second);
  await openResponse(first);
  const bodyTab = sent.getByRole("button", { name: "Body", exact: true });
  const firstBody = sent
    .locator(".source-fallback")
    .filter({ hasText: "First prepared request body" });
  await bodyTab.click();
  await firstBody.waitFor({ state: "attached" });
  await sent.getByRole("button", { name: "Headers", exact: true }).click();
  await sent.evaluate((inspector) => {
    globalThis.__workspaceFixture.preparedInspector = inspector;
    globalThis.__workspaceFixture.delayPreparedBody = true;
  });

  await openResponse(second);
  assert.equal(
    await sent.evaluate(
      (inspector) => inspector === globalThis.__workspaceFixture.preparedInspector,
    ),
    true,
  );
  await page.waitForFunction(
    (id) => globalThis.__workspaceFixture.preparedInspector.bodyMetadata?.exchangeId === id,
    second.exchangeId,
  );
  await bodyTab.click();
  await page.waitForFunction(() => globalThis.__workspaceFixture.releasePreparedBody);
  await sent.locator(".body-view").waitFor();
  assert.equal(await firstBody.count(), 0, "The previous request's body is gone before the read");
  await sent.getByText("Loading preview…", { exact: true }).waitFor();
  await page.evaluate(() => globalThis.__workspaceFixture.releasePreparedBody());
  await sent
    .locator(".source-fallback")
    .filter({ hasText: "Second prepared request body" })
    .waitFor({ state: "attached" });
}

async function headersOnlyResponse(page) {
  const workspace = await setup(page, {
    immediate: true,
    responseHeadOnly: true,
    responseStatus: 200,
  });
  const editor = workspace.locator("paused-exchange");
  await press(
    page,
    editor.getByRole("checkbox", { name: /Pause on this request.s response/ }),
    "Space",
  );
  await press(page, editor.getByRole("button", { name: /Continue and pause response/ }));
  await editor.getByText("The response body is unavailable for editing at this pause.").waitFor();
  assert.equal(await editor.getByRole("button", { name: "Edit body", exact: true }).count(), 0);
}

async function responseBodyUnavailable(page, { reason, method, notice }) {
  const workspace = await setup(page, {
    immediate: true,
    responseHeadOnly: true,
    responseStatus: 200,
    responseBodyUnavailableReason: reason,
    responseBodyMethod: method,
  });
  const editor = workspace.locator("paused-exchange");
  await editor.getByRole("checkbox", { name: /Pause on this request.s response/ }).check();
  await editor.getByRole("button", { name: "Continue and pause response" }).click();
  await editor.getByText(notice, { exact: false }).waitFor();
  assert.equal(await editor.getByRole("button", { name: "Edit body", exact: true }).count(), 0);
  await editor.getByRole("textbox", { name: "Header value 1", exact: true }).fill("editable");
  await editor.getByRole("button", { name: "Send edited response", exact: true }).waitFor();
}

async function configuredHeadersOnlyRule(page) {
  const workspace = await setup(page, { requestHeadOnly: true });
  const editor = workspace.locator("paused-exchange");
  const path = editor.getByRole("textbox", { name: "Path and query", exact: true });
  await path.fill("/draft-kept-after-editing-rule");
  const note = editor.getByText("The matched rule pauses at headers only.", { exact: true });
  await note.waitFor();
  assert.equal(await editor.getByRole("button", { name: "Edit body", exact: true }).count(), 0);
  await press(
    page,
    editor.getByRole("button", { name: "Edit rule for future matches · Wiki pages" }),
  );
  const dialog = workspace.getByRole("dialog", { name: "Edit breakpoint rule" });
  await dialog.waitFor();
  assert.equal(
    await dialog.getByRole("combobox", { name: "Edit", exact: true }).inputValue(),
    "head",
  );
  await dialog.getByRole("button", { name: "Cancel", exact: true }).click();
  assert.equal(await path.inputValue(), "/draft-kept-after-editing-rule");
  assert.equal(
    await page.evaluate(() => globalThis.__workspaceFixture.breakpointDecisions.length),
    0,
  );
}

async function rearmFromCompletedFollowedResponse(page) {
  const workspace = await setup(page, { immediate: true, responseHeadOnly: true });
  const editor = workspace.locator("paused-exchange");
  await editor.getByRole("checkbox", { name: /Pause on this request.s response/ }).check();
  await editor.getByRole("button", { name: "Continue and pause response", exact: true }).click();
  await editor.getByText(/304.*client can reuse its cached copy/).waitFor();
  await workspace
    .locator(".paused-rule-shortcut")
    .filter({ hasText: /^Followed request rule · Wiki pages$/u })
    .waitFor();
  await editor.getByRole("button", { name: "Continue response", exact: true }).click();
  await editor.getByText("Continued with the original message.", { exact: true }).waitFor();
  const ruleAction = workspace.locator(".paused-detail-header").getByRole("button", {
    name: "Pause on next match for Wiki pages",
    exact: true,
  });
  await page.evaluate(() => {
    const state = globalThis.__workspaceFixture;
    const invoke = window.__TAURI_INTERNALS__.invoke;
    window.__TAURI_INTERNALS__.invoke = async (command, args) => {
      if (command === "rearm_breakpoint_rule" && !state.rejectPausedRuleRearm) {
        await new Promise((release) => {
          state.rejectPausedRuleRearm = release;
        });
        throw new Error("Could not rearm this rule in the test fixture.");
      }
      return invoke(command, args);
    };
  });
  await press(page, ruleAction);
  await page.waitForFunction(() => Boolean(globalThis.__workspaceFixture.rejectPausedRuleRearm));
  await ruleAction.and(workspace.locator('[aria-disabled="true"]:focus')).waitFor();
  await page.evaluate(() => globalThis.__workspaceFixture.rejectPausedRuleRearm());
  const focusedNotice = workspace.locator(".breakpoint-follow-notice:focus");
  await focusedNotice.getByText("Could not rearm the breakpoint rule.", { exact: true }).waitFor();

  await press(page, ruleAction);
  await focusedNotice
    .getByText("Waiting for the next match · Wiki pages", { exact: true })
    .waitFor();
  await arrive(page, pause(5, { revision: 2, path: "/after-cached-response" }));
  await editor.getByRole("textbox", { name: "Path and query", exact: true }).waitFor();
  assert.equal(
    await editor.getByRole("textbox", { name: "Path and query", exact: true }).inputValue(),
    "/after-cached-response",
  );
}

async function showFollowedRequestRuleProvenance(page) {
  const workspace = await setup(page);
  const editor = workspace.locator("paused-exchange");
  await editor.getByRole("checkbox", { name: /Pause on this request.s response/ }).check();
  await editor.getByRole("button", { name: "Continue and pause response", exact: true }).click();
  const response = pause(3, { exchangeId: 1, phase: "response-head", matched: false });
  response.matchedRules = [{ id: "response-status", name: "Cached response", revision: 1 }];
  await arrive(page, response);
  await editor.getByRole("button", { name: "Continue response", exact: true }).waitFor();
  const rules = workspace.locator(".paused-reasons");
  await rules.getByText("Breakpoint rules (2)", { exact: true }).click();
  const responseRule = rules.getByRole("button", { name: "Edit breakpoint rule Cached response" });
  const requestRule = rules.getByRole("button", { name: "Edit breakpoint rule Wiki pages" });
  assert.equal(await responseRule.innerText(), "Cached response");
  assert.equal(await responseRule.getAttribute("aria-description"), null);
  assert.match(await requestRule.innerText(), /Followed request rule\s*·\s*Wiki pages/u);
  assert.equal(await requestRule.getAttribute("aria-description"), "Matched the followed request.");
  await rules.getByRole("button", { name: "Pause on next match for Wiki pages" }).waitFor();
}

async function forwardAfterEditing(page, { expanded, original }) {
  const workspace = await setup(page, { immediate: true, codedDraft: true });
  const editor = workspace.locator("paused-exchange");
  const body = editor.locator("paused-body-editor");
  await editor.getByRole("textbox", { name: "Path and query", exact: true }).fill("/edited-path");
  await editor.getByRole("textbox", { name: "Header value 1", exact: true }).fill("edited-tag");
  await body.scrollIntoViewIfNeeded();
  await body.locator(".monaco-editor-host[data-editor-ready]").waitFor();
  const pauseName = /Pause on this request.s response/;
  const compactFollow = editor.locator(".paused-footer").getByRole("checkbox", { name: pauseName });
  const expandedFollowControl = body.getByRole("checkbox", { name: pauseName });
  const expand = body.getByRole("button", { name: "Expand editor", exact: true });
  if (expanded) {
    await compactFollow.check();
    await expand.click();
    assert.equal(await expandedFollowControl.isChecked(), true);
    await expandedFollowControl.uncheck();
    await body.getByRole("button", { name: "Return to panel", exact: true }).click();
    assert.equal(await compactFollow.isChecked(), false);
    await expand.click();
  }
  await body.evaluate((element) => element.focusEditor());
  await page.keyboard.press("Control+a");
  await page.keyboard.type("edited body");
  const controls = expanded
    ? body.locator(".paused-expanded-feedback")
    : editor.locator(".paused-footer");
  await controls.getByRole("checkbox", { name: pauseName }).check();
  const send = controls.getByRole("button", {
    name: original ? "Send original" : "Send edited request",
    exact: true,
  });
  if (expanded && original) {
    await send.press("Control+Enter");
  } else if (expanded) {
    await body.evaluate((element) => element.focusEditor());
    await page.keyboard.press("Control+Enter");
  } else {
    await send.click();
  }
  await editor.getByRole("button", { name: "Continue response", exact: true }).waitFor();
  const [decision] = await page.evaluate(() => globalThis.__workspaceFixture.breakpointDecisions);
  if (original) {
    assert.deepEqual(decision.action, { action: "continue-and-pause-response" });
  } else {
    assert.equal(decision.action.action, "replace-request-message-and-pause-response");
    assert.equal(decision.action.head.path_and_query, "/edited-path");
    assert.equal(Buffer.from(decision.action.body).toString(), "edited body");
  }
  await editor.getByRole("radio", { name: "Request", exact: true }).check();
  const reference = editor.locator('message-inspector[pane="breakpoint-request-reference"]');
  await editor.getByRole("combobox", { name: "Request stage" }).selectOption("submitted");
  await reference
    .getByRole("cell", { name: original ? "original-tag" : "edited-tag", exact: true })
    .waitFor();
  assert.equal(
    await reference
      .getByRole("cell", { name: original ? "edited-tag" : "original-tag", exact: true })
      .count(),
    0,
  );
  await reference.getByRole("button", { name: "Body", exact: true }).click();
  const viewer = reference.getByRole("combobox", { name: "Body viewer", exact: true });
  await viewer.selectOption("original-text");
  await reference
    .locator(".source-fallback")
    .filter({ hasText: original ? /^abc$/ : /^edited body$/ })
    .waitFor({ state: "attached" });
}

async function editedBodylessResponse(page, responseStatus) {
  const workspace = await setup(page, { immediate: true, responseHeadOnly: true, responseStatus });
  const editor = workspace.locator("paused-exchange");
  await press(
    page,
    editor.getByRole("checkbox", { name: /Pause on this request.s response/ }),
    "Space",
  );
  await press(page, editor.getByRole("button", { name: /Continue and pause response/ }));
  const status = editor.getByRole("textbox", { name: "Status", exact: true });
  await tabTo(page, status);
  assert.equal(await status.inputValue(), String(responseStatus));
  assert.equal(await editor.getByRole("button", { name: "Edit body", exact: true }).count(), 0);
  await editor
    .getByText(`HTTP ${responseStatus} responses have no body.`, { exact: responseStatus !== 304 })
    .waitFor();
  if (responseStatus === 304) {
    await editor.getByText(/the client can reuse its cached copy/).waitFor();
  }
  await page.keyboard.press("Control+a");
  await page.keyboard.type("200");
  const notice = `The original HTTP ${responseStatus} response had no body.`;
  await editor.getByText(notice, { exact: responseStatus !== 304 }).waitFor();
  assert.equal(await editor.locator("paused-body-editor").count(), 0);
  await press(page, editor.getByRole("button", { name: "Remove header 1", exact: true }));
  await press(page, editor.getByRole("button", { name: "Inspect", exact: true }));

  const inspector = editor.locator('message-inspector[side="response"]');
  await press(page, inspector.getByRole("button", { name: "Body", exact: true }));
  await inspector.getByText(notice, { exact: responseStatus !== 304 }).waitFor();
  await inspector.getByText("0 B · draft", { exact: true }).waitFor();
  await press(page, inspector.getByRole("button", { name: "Headers", exact: true }));
  await inspector.getByText("No headers.", { exact: true }).waitFor();
  await press(page, inspector.getByText("Header options", { exact: true }));
  await inspector.getByText("0 headers · 2 B", { exact: true }).waitFor();
  await inspector
    .getByText("Authorization: absent · Proxy-Authorization: absent", { exact: true })
    .waitFor();
}

async function addBodyToFollowedResponse(page, responseStatus, root, test = false) {
  const workspace = await setup(page, {
    immediate: true,
    responseStatus,
    codedEmptyResponse: responseStatus === 304,
    allowTestResponseBody: test,
  });
  const editor = workspace.locator("paused-exchange");
  await press(
    page,
    editor.getByRole("checkbox", { name: /Pause on this request.s response/ }),
    "Space",
  );
  await press(page, editor.getByRole("button", { name: /Continue and pause response/ }));
  const start = editor.getByRole("button", {
    name: test ? "Add test body" : "Change status to add a body",
    exact: true,
  });
  await start.waitFor();
  if (root) {
    await page.screenshot({
      path: resolve(root, "../../../target/ui-check/breakpoint-add-body-304.png"),
    });
  }
  await press(page, start);
  const status = editor.getByRole("textbox", { name: "Status", exact: true });
  assert.equal(await status.inputValue(), String(responseStatus));
  if (!test) {
    assert.equal(await status.evaluate((input) => input.matches(":focus")), true);
    await page.keyboard.type("200");
    await press(page, editor.getByRole("button", { name: "Add body", exact: true }));
  }
  const body = editor.locator("paused-body-editor");
  await body.locator(".monaco-editor-host[data-editor-ready]").waitFor();
  await page.waitForFunction(() => {
    let focused = document.activeElement;
    while (focused?.shadowRoot?.activeElement) focused = focused.shadowRoot.activeElement;
    return focused?.getAttribute("aria-label")?.startsWith("Body text");
  });
  await page.keyboard.type("Replacement text");
  if (test) {
    await arrive(page, pause(4, { exchangeId: 4, path: "/still-waiting" }));
  }
  await press(
    page,
    editor.getByRole("button", {
      name: test ? "Send test response" : "Send edited response",
      exact: true,
    }),
    "Control+Enter",
  );
  await page.waitForFunction(() => globalThis.__workspaceFixture.breakpointDecisions.length === 2);
  const { action } = await page.evaluate(
    () => globalThis.__workspaceFixture.breakpointDecisions[1],
  );
  assert.equal(action.action, test ? "send-test-response" : "replace-response-message");
  assert.equal(action.head.status, test ? responseStatus : 200);
  assert.equal(new TextDecoder().decode(Uint8Array.from(action.body)), "Replacement text");
  if (test) {
    await workspace.locator(".paused-queue:focus").waitFor();
    await workspace.getByRole("row", { name: /still-waiting/ }).waitFor();
  }
}

async function expandedBodylessDraft(page, action, responseBodyText, root) {
  const test = action === "test";
  const workspace = await setup(page, {
    immediate: true,
    responseStatus: 200,
    responseBodyText,
    allowTestResponseBody: test,
  });
  const editor = workspace.locator("paused-exchange");
  await press(
    page,
    editor.getByRole("checkbox", { name: /Pause on this request.s response/ }),
    "Space",
  );
  await press(page, editor.getByRole("button", { name: /Continue and pause response/ }));

  const body = editor.locator("paused-body-editor");
  const status = editor.getByRole("textbox", { name: "Status", exact: true });
  const editBody = editor.getByRole("button", { name: "Edit body", exact: true });
  if (root) {
    await tabTo(page, editBody);
    await page.screenshot({
      path: resolve(root, "../../../target/ui-check/breakpoint-edit-response-body-compact.png"),
    });
  }
  await press(page, editBody);
  await body.locator(".monaco-editor-host[data-editor-ready]").waitFor();
  await page.waitForFunction(() => {
    let focused = document.activeElement;
    while (focused?.shadowRoot?.activeElement) focused = focused.shadowRoot.activeElement;
    return focused?.getAttribute("aria-label")?.startsWith("Body text");
  });
  if (!responseBodyText) {
    await body.evaluate((element) => element.focusEditor());
    await page.keyboard.type("temporary body");
  }
  await tabTo(page, status);
  await page.keyboard.press("Control+a");
  await page.keyboard.type("204");
  if (action === "inline") {
    await press(page, editBody);
    await page.keyboard.press("Control+a");
    await page.keyboard.press("Backspace");
    await page.waitForFunction(() => {
      let focused = document.activeElement;
      while (focused?.shadowRoot?.activeElement) focused = focused.shadowRoot.activeElement;
      return focused?.closest(".paused-status") != null;
    });
    await body.waitFor({ state: "hidden" });
    return;
  }
  await press(page, body.getByRole("button", { name: "Expand editor", exact: true }));

  const modal = body.locator("dialog:modal");
  await modal.waitFor();
  await body.evaluate((element) => element.focusEditor());
  await page.keyboard.press("Control+a");
  await page.keyboard.press("Backspace");
  if (test) {
    const send = body.getByRole("button", { name: /^Send test response/ });
    await send.waitFor();
    await press(page, modal.getByRole("button", { name: "Return to panel", exact: true }));
    await editor.getByRole("button", { name: /^Send test response/ }).waitFor();
    await press(page, body.getByRole("button", { name: "Expand editor", exact: true }));
    await press(page, send, "Control+Enter");
    await page.waitForFunction(
      () => globalThis.__workspaceFixture.breakpointDecisions.length === 2,
    );
    const { action } = await page.evaluate(
      () => globalThis.__workspaceFixture.breakpointDecisions[1],
    );
    assert.equal(action.action, "send-test-response");
    assert.deepEqual(action.body, [0xef, 0xbb, 0xbf]);
    return;
  }
  await press(page, body.getByRole("button", { name: "Hex", exact: true }));
  assert.equal(await modal.isVisible(), true, "The empty draft keeps its expanded editor");

  if (action === "restore") {
    await press(page, modal.getByRole("button", { name: "Return to panel", exact: true }));
  } else {
    if (action === "send") {
      await press(
        page,
        body.getByRole("button", { name: /Send edited response/ }),
        "Control+Enter",
      );
      await body.getByText("Continued with the edited message.", { exact: true }).waitFor();
      await page.waitForFunction(
        () => globalThis.__workspaceFixture.breakpointDecisions.length === 2,
      );
      const decision = await page.evaluate(
        () => globalThis.__workspaceFixture.breakpointDecisions[1],
      );
      assert.equal(decision.action.head.status, 204);
      assert.deepEqual(decision.action.body, []);
      assert.equal(await modal.isVisible(), true);
    }
    await page.keyboard.press("Escape");
  }
  await modal.waitFor({ state: "detached" });
  await body.waitFor({ state: "hidden" });
  if (action === "send") {
    await editor.locator(".pause-outcome:focus").waitFor();
  } else {
    await status.and(editor.locator(":focus")).waitFor();
    assert.equal(
      await page.evaluate(() => globalThis.__workspaceFixture.breakpointDecisions.length),
      1,
    );
    assert.equal(await status.inputValue(), "204");
  }
}

async function nextMatch(page, root, keepDraft) {
  const workspace = await setup(page);
  const editor = workspace.locator("paused-exchange");
  const path = editor.getByLabel("Path and query", { exact: true });
  if (keepDraft) {
    await tabTo(page, path);
    await page.keyboard.press("Control+a");
    await page.keyboard.type("/my-unsent-draft");
  } else {
    await press(page, editor.getByRole("button", { name: /^Continue original/ }));
    await page.waitForFunction(
      () => globalThis.__workspaceFixture.breakpointDecisions.length === 1,
    );
  }
  if (!keepDraft) await workspace.getByRole("tab", { name: /^Rules/ }).click();
  await press(page, workspace.getByRole("button", { name: "Pause on next match for Wiki pages" }));
  await page.waitForFunction(() => globalThis.__workspaceFixture.spentBreakpointRules.length === 0);
  if (!keepDraft) {
    await workspace.getByRole("grid", { name: "Paused traffic" }).waitFor();
    await workspace
      .getByText(/Waiting for the next match/i)
      .filter({ visible: true })
      .first()
      .waitFor();
  }
  await arrive(
    page,
    pause(4, { path: "/old-rule-revision" }),
    pause(5, { revision: 2, path: "/next-page" }),
  );
  if (keepDraft) {
    const open = workspace.getByRole("button", { name: /Open next match/ });
    await open.waitFor();
    assert.equal(await path.inputValue(), "/my-unsent-draft");
    await page.screenshot({
      path: resolve(root, "../../../target/ui-check/breakpoint-next-match-compact.png"),
    });
    await press(page, open);
  }
  await page.waitForFunction(
    () => document.querySelector("app-shell").breakpoints.selectedPause?.decisionId === 5,
  );
  await path.waitFor();
  assert.equal(await path.inputValue(), "/next-page");
  assert.equal(
    await page.evaluate(() => globalThis.__workspaceFixture.breakpointDecisions.length),
    keepDraft ? 0 : 1,
  );
  if (keepDraft) {
    await press(page, workspace.getByRole("button", { name: /Back to paused traffic/ }));
    await workspace.locator('[data-decision-id="5"]:focus').waitFor();
    await page.keyboard.press("Home");
    await workspace.locator('[data-decision-id="1"]:focus').waitFor();
    await page.keyboard.press("Enter");
    assert.equal(await path.inputValue(), "/my-unsent-draft");
  }
}

async function rearmAcrossStaleStatus(page) {
  const workspace = await setup(page);
  const rulesTab = workspace.getByRole("tab", { name: /^Rules/ });
  const pausedTab = workspace.getByRole("tab", { name: /^Paused traffic/ });
  const rearm = workspace
    .locator("breakpoint-rules")
    .getByRole("button", { name: "Pause on next match for Wiki pages" });
  await rulesTab.click();
  await rearm.waitFor();
  await page.evaluate(() => {
    globalThis.__workspaceFixture.delayNextBreakpointStatus = true;
    void document.querySelector("app-shell").breakpoints.refreshBreakpoints();
  });
  await page.waitForFunction(() => globalThis.__workspaceFixture.releaseNextBreakpointStatus);
  await press(page, rearm);
  await workspace.locator(".breakpoint-follow-notice:focus").waitFor();
  await pausedTab.and(workspace.locator('[aria-selected="true"]')).waitFor();
  await rulesTab.click();
  assert.equal(await rearm.count(), 0);

  await page.evaluate(async () => {
    globalThis.__workspaceFixture.releaseNextBreakpointStatus();
    const workspace = document.querySelector("app-shell").breakpoints;
    await workspace.refreshBreakpoints();
    await workspace.$whenRendered();
  });
  assert.equal(await rearm.count(), 0);
  await page.evaluate(() => {
    globalThis.__workspaceFixture.spentBreakpointRules = ["wiki"];
  });
  await arrive(page, pause(5, { revision: 2, path: "/next-page" }));
  await workspace.getByRole("button", { name: "Open next match" }).waitFor();
  await rearm.waitFor();
}

async function nextMatchWhileBodyLoads(page) {
  await withDelayedEditorStyles(page, async (release, held) => {
    const workspace = await setup(page, { requestHeadOnly: true, waitUntil: "commit" });
    await press(
      page,
      workspace.getByRole("button", { name: "Pause on next match for Wiki pages" }),
    );
    await page.evaluate(() => {
      globalThis.__workspaceFixture.delayBreakpointDetail = 5;
    });
    await arrive(page, pause(5, { revision: 2, path: "/next-page" }));
    await press(page, workspace.getByRole("button", { name: "Open next match" }));
    await page.waitForFunction(() => globalThis.__workspaceFixture.releaseBreakpointDetail);
    await workspace.locator(".paused-detail:focus").waitFor();
    await page.evaluate(() => globalThis.__workspaceFixture.releaseBreakpointDetail());
    const editor = workspace.locator("paused-exchange");
    const heading = editor.locator("h2:focus").filter({ hasText: "/next-page" });
    await heading.waitFor();
    const surface = editor.locator("editor-surface");
    await surface.waitFor({ state: "attached" });
    assert.equal(held(), true);
    assert.equal(await surface.isVisible(), false);
    release();
    await surface.waitFor();
    assert.equal(await heading.isVisible(), true);
  });
}

async function nextMatchExpires(page, openMatch) {
  const workspace = await setup(page);
  const editor = workspace.locator("paused-exchange");
  await press(page, workspace.getByRole("button", { name: "Pause on next match for Wiki pages" }));
  if (openMatch) {
    await page.evaluate(() => {
      globalThis.__workspaceFixture.delayBreakpointDetail = 5;
    });
  }
  const match = pause(5, { revision: 2, path: "/next-page" });
  await arrive(page, match);
  const open = workspace.getByRole("button", { name: "Open next match" });
  await tabTo(page, open);
  if (openMatch) {
    await page.keyboard.press("Enter");
    await page.waitForFunction(() => globalThis.__workspaceFixture.releaseBreakpointDetail);
    await workspace.locator(".paused-detail:focus").waitFor();
  }
  await page.evaluate((match) => {
    const state = globalThis.__workspaceFixture;
    state.paused = state.paused.filter((item) => item.decisionId !== match.decisionId);
    state.breakpointOutcomes.push({ ...match, controllerId: "desktop-test", kind: "timed-out" });
  }, match);
  if (openMatch) {
    const outcome = workspace.getByText("Request closed when time ran out.", { exact: true });
    await outcome.and(workspace.locator(":focus")).waitFor();
    await page.evaluate(async () => {
      const workspace = document.querySelector("app-shell").breakpoints;
      globalThis.__workspaceFixture.releaseBreakpointDetail();
      await workspace.$whenRendered();
    });
    assert.equal(await editor.getByRole("textbox", { name: "Path and query" }).count(), 0);
  } else {
    await workspace
      .locator(".breakpoint-follow-notice:focus")
      .filter({ hasText: "The next match is no longer paused." })
      .waitFor();
    await open.waitFor({ state: "hidden" });
  }
}

async function overlappingSubmittedDrafts(page, firstArrivesEarly) {
  const workspace = await setup(page);
  const editor = workspace.locator("paused-exchange");
  const back = workspace.getByRole("button", { name: "Back to paused traffic", exact: true });
  const response = (id, exchangeId, path) =>
    pause(id, { exchangeId, phase: "response-message", matched: false, path });
  const firstResponse = response(3, 1, "/wiki/Article");
  const secondRequest = pause(4, { path: "/second" });
  const secondResponse = response(5, 4, "/second");
  const row = (id) => workspace.locator(`[data-decision-id="${id}"]`);

  async function follow(tag, count) {
    const header = editor.getByRole("textbox", { name: "Header value 1", exact: true });
    await tabTo(page, header);
    await page.keyboard.press("Control+a");
    await page.keyboard.type(tag);
    await press(
      page,
      editor.getByRole("checkbox", { name: /Pause on this request.s response/ }),
      "Space",
    );
    await press(page, editor.getByRole("button", { name: /Send edited request/ }));
    await page.waitForFunction(
      (expected) => globalThis.__workspaceFixture.breakpointDecisions.length === expected,
      count,
    );
    await workspace.getByText("Waiting for the response…", { exact: true }).waitFor();
  }

  async function checkSubmitted(tag) {
    await press(page, editor.getByRole("radio", { name: "Response", exact: true }), "ArrowLeft");
    const request = editor.locator('message-inspector[side="request"]').filter({ visible: true });
    await request.getByRole("cell", { name: "observed", exact: true }).waitFor();
    const stage = editor.getByRole("combobox", { name: "Request stage" });
    await press(page, stage, "End");
    await request.getByRole("cell", { name: tag, exact: true }).waitFor();
    await request.getByRole("cell", { name: "observed", exact: true }).waitFor({ state: "hidden" });
  }

  await follow("submitted-first", 1);
  if (firstArrivesEarly) {
    await arrive(page, firstResponse);
    await editor.getByRole("button", { name: "Continue response" }).waitFor();
  }
  await arrive(page, secondRequest);
  await page.waitForFunction(() =>
    document
      .querySelector("app-shell")
      .breakpoints.pausedExchanges.some((row) => row.decisionId === 4),
  );
  await press(page, back);
  if (firstArrivesEarly) {
    await row(3).and(workspace.locator(":focus")).waitFor();
    await page.keyboard.press("End");
  }
  await row(4).and(workspace.locator(":focus")).waitFor();
  await page.keyboard.press("Enter");
  await editor.getByRole("heading", { name: /\/second$/ }).waitFor();
  await follow("submitted-second", 2);
  if (!firstArrivesEarly) {
    await arrive(page, firstResponse);
    await page.waitForFunction(() =>
      document
        .querySelector("app-shell")
        .breakpoints.pausedExchanges.some((row) => row.decisionId === 3),
    );
    await workspace.getByText("Waiting for the response…", { exact: true }).waitFor();
  }
  await arrive(page, secondResponse);
  await editor.getByRole("button", { name: "Continue response" }).waitFor();
  await checkSubmitted("submitted-second");

  await press(page, back);
  await row(5).and(workspace.locator(":focus")).waitFor();
  await page.keyboard.press("Home");
  await row(3).and(workspace.locator(":focus")).waitFor();
  await page.keyboard.press("Enter");
  await editor.getByRole("heading", { name: /\/wiki\/Article$/ }).waitFor();
  await checkSubmitted("submitted-first");
  await press(page, editor.getByRole("radio", { name: "Request", exact: true }), "ArrowRight");
  await press(page, editor.getByRole("button", { name: "Continue response" }));
  await row(5).waitFor();
  await row(3).waitFor({ state: "hidden" });
}

async function requestWithoutResponseFollow(page, action, label, outcome) {
  const workspace = await setup(page);
  const editor = workspace.locator("paused-exchange");
  await press(page, editor.getByRole("radio", { name: "Request", exact: true }), "ArrowRight");
  const responsePane = editor.getByRole("region", { name: "Response", exact: true });
  const hint = responsePane.getByText("To inspect the response here, select", { exact: false });
  await hint.waitFor();
  await press(page, editor.getByRole("button", { name: label, exact: true }));
  await editor.getByRole("status").filter({ hasText: outcome }).waitFor();
  await responsePane
    .getByText("No response was opened from this pause.", { exact: true })
    .waitFor();
  await hint.waitFor({ state: "hidden" });
  assert.equal(
    await page.evaluate(() => globalThis.__workspaceFixture.breakpointDecisions[0].action.action),
    action,
  );
}

async function endedBeforeResponse(page, queueFull = false) {
  const workspace = await setup(page);
  const editor = workspace.locator("paused-exchange");
  const value = editor.getByRole("textbox", { name: "Header value 1", exact: true });
  await tabTo(page, value);
  await page.keyboard.press("Control+a");
  await page.keyboard.type("submitted-before-end");
  await press(
    page,
    editor.getByRole("checkbox", { name: /Pause on this request.s response/ }),
    "Space",
  );
  await press(page, editor.getByRole("button", { name: /Send edited request/ }));
  await workspace.getByText("Waiting for the response…", { exact: true }).waitFor();
  await press(page, editor.getByRole("radio", { name: "Request", exact: true }), "ArrowRight");
  const responsePane = editor.getByRole("region", { name: "Response", exact: true });
  await responsePane.getByText("Waiting for response…", { exact: true }).waitFor();
  await page.evaluate((queueFull) => {
    const state = globalThis.__workspaceFixture;
    state.endedResponseFollows = [state.breakpointDecisions[0].correlation.exchangeId];
    if (queueFull) {
      state.skippedResponseFollows = [...state.endedResponseFollows];
    }
  }, queueFull);
  await responsePane
    .getByText(
      queueFull
        ? "The response could not pause because the queue was full."
        : "The exchange ended before its response paused.",
      { exact: true },
    )
    .waitFor();
  await responsePane
    .getByText("No response was opened from this pause.", { exact: true })
    .waitFor({ state: "hidden" });
  assert.equal(await workspace.getByRole("button", { name: "Open paused response" }).count(), 0);
  await press(page, editor.getByRole("radio", { name: "Response", exact: true }), "ArrowLeft");
  const requestPane = editor.getByRole("region", { name: "Request", exact: true });
  await requestPane.getByText("Submitted", { exact: true }).waitFor();
  await requestPane.getByRole("cell", { name: "submitted-before-end", exact: true }).waitFor();
  await value.waitFor({ state: "hidden" });

  await arrive(page, pause(2, { exchangeId: 2, path: "/another-request" }));
  await press(page, workspace.getByRole("button", { name: "Back to paused traffic" }));
  const other = workspace.getByRole("row", { name: /another-request/ });
  await press(page, other);
  await editor.getByRole("textbox", { name: "Path and query", exact: true }).waitFor();
  await requestPane.getByText("Submitted", { exact: true }).waitFor({ state: "hidden" });
}

async function rejectedAfterDeadline(page, moveFocus) {
  const workspace = await setup(page, { acknowledgment: "rejected" });
  const editor = workspace.locator("paused-exchange");
  const fullUrl = editor.getByRole("button", { name: "Show full URL", exact: true });
  await press(
    page,
    editor.getByRole("checkbox", { name: /Pause on this request.s response/ }),
    "Space",
  );
  await press(page, editor.getByRole("button", { name: /Continue and pause response/ }));
  await page.waitForFunction(() => globalThis.__workspaceFixture.releaseDecisionAcknowledgment);
  if (moveFocus) await tabTo(page, fullUrl);

  await expireRequestBeforeReceipt(page);
  const pending = workspace.getByText("Waiting for the decision…", { exact: true });
  await pending.waitFor();
  const outcome = editor
    .locator(".paused-card-header")
    .getByText("Request closed when time ran out.", { exact: true });
  assert.equal(
    await editor
      .getByText(/Time ran out/i)
      .filter({ visible: true })
      .count(),
    0,
  );

  await page.evaluate(() => globalThis.__workspaceFixture.releaseDecisionAcknowledgment());
  await editor
    .locator(".paused-footer")
    .getByText(/Decision failed.*breakpoint decision is stale/)
    .waitFor();
  await outcome.waitFor();
  assert.equal(await editor.locator(".paused-expanded-feedback").isVisible(), false);
  await pending.waitFor({ state: "hidden" });
  await (moveFocus ? fullUrl : outcome).and(editor.locator(":focus")).waitFor();
  assert.equal(await workspace.getByRole("button", { name: "Open paused response" }).count(), 0);
  assert.equal(
    await page.evaluate(() => globalThis.__workspaceFixture.breakpointDecisions.length),
    0,
  );
}

export async function checkBreakpointFollowing(page, root) {
  const originalSize = page.viewportSize();
  await page.setViewportSize({ width: 800, height: 600 });
  try {
    await checkBreakpointHeaderConverter(page, false, false, true);
    await checkBreakpointHeaderConverter(page, true, false);
    await checkBreakpointHeaderConverter(page, false, true);
    await followResponse(page, root, false);
    await followResponse(page, root, true);
    await followResponse(page, root, true, "delayed");
    await followResponseWhileReading(page);
    await releasedRequestEditorLifecycle(page);
    await rearmBeforeResponseFollowReceipt(page);
    await switchCachedPreparedRequests(page);
    await headersOnlyResponse(page);
    await configuredHeadersOnlyRule(page);
    await showFollowedRequestRuleProvenance(page);
    await rearmFromCompletedFollowedResponse(page);
    await responseBodyUnavailable(page, {
      reason: "streaming-body",
      notice: /is streaming or has an unknown length/,
    });
    await responseBodyUnavailable(page, {
      reason: "body-too-large",
      notice: /exceeds the breakpoint editing limit/,
    });
    await responseBodyUnavailable(page, {
      reason: "unsupported-body",
      notice: /could not decode the response body/,
    });
    await responseBodyUnavailable(page, {
      reason: "streaming-body",
      method: "HEAD",
      notice: /Responses to HEAD requests have no body/,
    });
    await editedBodylessResponse(page, 304);
    await editedBodylessResponse(page, 101);
    await addBodyToFollowedResponse(page, 304, root);
    await addBodyToFollowedResponse(page, 205);
    await addBodyToFollowedResponse(page, 304, null, true);
    await expandedBodylessDraft(page, "restore", "abc", root);
    await expandedBodylessDraft(page, "escape", "");
    await expandedBodylessDraft(page, "send", "abc");
    await expandedBodylessDraft(page, "inline", "abc");
    await expandedBodylessDraft(page, "test", "\ufeffabc");
    await expandedFollow(page, "response");
    await expandedFollow(page, "ended");
    await expandedFollow(page, "waiting");
    await expandedFollow(page, "focus-moved");
    await expandedFollow(page, "focus-outside");
    await forwardAfterEditing(page, { expanded: false, original: true });
    await forwardAfterEditing(page, { expanded: true, original: true });
    await forwardAfterEditing(page, { expanded: true, original: false });
    await rejectedAfterDeadline(page, false);
    await rejectedAfterDeadline(page, true);
    await nextMatch(page, root, false);
    await nextMatch(page, root, true);
    await rearmAcrossStaleStatus(page);
    await nextMatchWhileBodyLoads(page);
    await nextMatchExpires(page, false);
    await nextMatchExpires(page, true);
    await overlappingSubmittedDrafts(page, true);
    await overlappingSubmittedDrafts(page, false);
    await requestWithoutResponseFollow(
      page,
      "continue",
      "Continue original",
      "Continued with the original message.",
    );
    await requestWithoutResponseFollow(page, "abort", "Abort exchange", "Exchange aborted.");
    await endedBeforeResponse(page);
    await endedBeforeResponse(page, true);
  } finally {
    if (originalSize) await page.setViewportSize(originalSize);
  }
}
