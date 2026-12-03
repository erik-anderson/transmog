import assert from "node:assert/strict";
import { resolve } from "node:path";
import { tabTo } from "./check-breakpoint-editing.mjs";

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
    responseHeadOnly = false,
    responseStatus = 304,
    responseBodyText = "",
    extraRequestHeaders = 0,
  } = {},
) {
  await page.goto("https://workspace.test/");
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
      responseBodyText,
      extraRequestHeaders,
    }) => {
      const state = globalThis.__workspaceFixture;
      state.lifecycle = "running";
      if (acknowledgment) {
        request.expiresAtUnixMs = Date.now() + 8000;
        state.requestDeadline = request.expiresAtUnixMs;
      }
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
            capture: "message",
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
            const edit = state.breakpointDecisions.find(
              (d) => d.correlation.exchangeId === result.exchangeId,
            );
            result.sentRequest = {
              method: "GET",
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
          if (result.phase === "response-head") {
            result.bodyHex = null;
            result.bodySize = null;
            result.wireBodySize = null;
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
      request: pause(1),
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
      responseBodyText,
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

async function checkSentPreviewRefresh(page, sent) {
  const sessionId = "1".padStart(32, "0");
  await page.evaluate((sessionId) => {
    const state = globalThis.__workspaceFixture;
    const invoke = window.__TAURI_INTERNALS__.invoke;
    const display = "retained request preview";
    const body = {
      exchangeId: sessionId,
      boundary: "upstream-request",
      observedBytes: display.length,
      retainedBytes: display.length,
      availability: "complete",
      mediaType: "text/plain",
      charset: "utf-8",
      contentCodings: [],
      sha256: null,
      reason: null,
    };
    state.sentPreviewReads = 0;
    window.__TAURI_INTERNALS__.invoke = async (command, args) => {
      if (command === "session_detail" && args.id === sessionId) {
        return {
          id: state.sentPreviewCurrent ? sessionId : "unrelated",
          requests: [],
          responses: [],
          storedBodies: [body],
        };
      }
      if (command === "inspect_body" && args.request.sessionId === sessionId) {
        state.sentPreviewReads++;
        return {
          metadata: body,
          representation: "original-text",
          display,
          displayBytes: display.length,
          decoded: false,
          truncated: false,
        };
      }
      return invoke(command, args);
    };
  }, sessionId);
  await sent.getByRole("button", { name: "Body", exact: true }).click();
  await sent.getByText(/The prepared request body is unavailable in Traffic/).waitFor();
  assert.equal(await page.evaluate(() => globalThis.__workspaceFixture.sentPreviewReads), 0);
  await page.evaluate(() => (globalThis.__workspaceFixture.sentPreviewCurrent = true));
  await sent.getByText("Body options", { exact: true }).click();
  await sent.getByRole("button", { name: "Refresh preview" }).click();
  await sent
    .locator(".source-fallback")
    .filter({ hasText: /^retained request preview$/ })
    .waitFor({ state: "attached" });
  assert.equal(await page.evaluate(() => globalThis.__workspaceFixture.sentPreviewReads), 1);
  await checkPreviewDoesNotSend(page, sent);
  await sent.getByRole("button", { name: "Headers", exact: true }).click();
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
  await press(
    page,
    editor.getByRole("checkbox", { name: /Pause on this request.s response/ }),
    "Space",
  );
  const body = editor.locator("paused-body-editor");
  await press(page, body.getByRole("button", { name: "Expand editor", exact: true }));
  const modal = body.locator("dialog:modal");
  const send = body.getByRole("button", { name: /Continue and pause response/ });
  await modal.waitFor();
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
    await page.waitForFunction(
      () =>
        globalThis.__workspaceFixture.releaseDecisionAcknowledgment &&
        Date.now() > globalThis.__workspaceFixture.requestDeadline + 100,
    );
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
      .filter({ hasText: /^retained request preview$/ })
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

    await workspace
      .locator("summary")
      .filter({ hasText: /Breakpoint rules/ })
      .click();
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
    await workspace
      .locator("summary")
      .filter({ hasText: /Breakpoint rules/ })
      .click();
    await workspace.getByRole("button", { name: "Pause on next match for Wiki pages" }).click();
    const waiting = workspace.getByText("Waiting for the next match · Wiki pages", { exact: true });
    await waiting.waitFor();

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
  await editor
    .getByText(`HTTP ${responseStatus} responses have no body.`, { exact: true })
    .waitFor();
  await page.keyboard.press("Control+a");
  await page.keyboard.type("200");
  const notice = `The original HTTP ${responseStatus} response had no body.`;
  await editor.getByText(notice, { exact: true }).waitFor();
  assert.equal(await editor.locator("paused-body-editor").count(), 0);
  await press(page, editor.getByRole("button", { name: "Remove header 1", exact: true }));
  await press(page, editor.getByRole("button", { name: "Inspect", exact: true }));

  const inspector = editor.locator('message-inspector[side="response"]');
  await press(page, inspector.getByRole("button", { name: "Body", exact: true }));
  await inspector.getByText(notice, { exact: true }).waitFor();
  await inspector.getByText("0 B · draft", { exact: true }).waitFor();
  await press(page, inspector.getByRole("button", { name: "Headers", exact: true }));
  await inspector.getByText("No headers.", { exact: true }).waitFor();
  await press(page, inspector.getByText("Header options", { exact: true }));
  await inspector.getByText("0 headers · 2 B", { exact: true }).waitFor();
  await inspector
    .getByText("Authorization: absent · Proxy-Authorization: absent", { exact: true })
    .waitFor();
}

async function expandedBodylessDraft(page, action, responseBodyText) {
  const workspace = await setup(page, { immediate: true, responseStatus: 200, responseBodyText });
  const editor = workspace.locator("paused-exchange");
  await press(
    page,
    editor.getByRole("checkbox", { name: /Pause on this request.s response/ }),
    "Space",
  );
  await press(page, editor.getByRole("button", { name: /Continue and pause response/ }));

  const body = editor.locator("paused-body-editor");
  const status = editor.getByRole("textbox", { name: "Status", exact: true });
  await body.scrollIntoViewIfNeeded();
  await body.locator(".monaco-editor-host[data-editor-ready]").waitFor();
  if (!responseBodyText) {
    await body.evaluate((element) => element.focusEditor());
    await page.keyboard.type("temporary body");
  }
  await tabTo(page, status);
  await page.keyboard.press("Control+a");
  await page.keyboard.type("204");
  await press(page, body.getByRole("button", { name: "Expand editor", exact: true }));

  const modal = body.locator("dialog:modal");
  await modal.waitFor();
  await body.evaluate((element) => element.focusEditor());
  await page.keyboard.press("Control+a");
  await page.keyboard.press("Backspace");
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
  await press(page, workspace.locator("summary").filter({ hasText: /Breakpoint rules/ }));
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
  const summary = workspace.locator("summary").filter({ hasText: /Breakpoint rules/ });
  const rearm = workspace.getByRole("button", { name: "Pause on next match for Wiki pages" });
  await press(page, summary);
  await rearm.waitFor();
  await page.evaluate(() => {
    globalThis.__workspaceFixture.delayNextBreakpointStatus = true;
    void document.querySelector("app-shell").breakpoints.refreshBreakpoints();
  });
  await page.waitForFunction(() => globalThis.__workspaceFixture.releaseNextBreakpointStatus);
  await press(page, rearm);
  await workspace.locator(".breakpoint-follow-notice:focus").waitFor();
  await workspace.locator(".breakpoint-rule-list").evaluate((details) => {
    if (details.open) throw new Error("The rules list stayed open after rearm");
  });
  await press(page, summary);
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

async function nextMatchExpires(page, openMatch) {
  const workspace = await setup(page);
  const editor = workspace.locator("paused-exchange");
  await press(page, workspace.locator("summary").filter({ hasText: /Breakpoint rules/ }));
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

  await page.waitForFunction(
    () => Date.now() > globalThis.__workspaceFixture.requestDeadline + 100,
  );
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
    await editedBodylessResponse(page, 304);
    await editedBodylessResponse(page, 101);
    await expandedBodylessDraft(page, "restore", "abc");
    await expandedBodylessDraft(page, "escape", "");
    await expandedBodylessDraft(page, "send", "abc");
    await expandedFollow(page, "response");
    await expandedFollow(page, "ended");
    await expandedFollow(page, "waiting");
    await expandedFollow(page, "focus-moved");
    await expandedFollow(page, "focus-outside");
    await rejectedAfterDeadline(page, false);
    await rejectedAfterDeadline(page, true);
    await nextMatch(page, root, false);
    await nextMatch(page, root, true);
    await rearmAcrossStaleStatus(page);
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
