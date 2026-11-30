import assert from "node:assert/strict";
import { once } from "node:events";
import { mkdir, readFile, rmdir, stat, writeFile } from "node:fs/promises";
import { createServer, get } from "node:http";
import { createRequire } from "node:module";
import { dirname, join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { callNativeMcp } from "./smoke-mcp.mjs";

async function invoke(page, command, args = {}) {
  return page.evaluate(
    async ([command, args]) => {
      try {
        return await window.__TAURI_INTERNALS__.invoke(command, args);
      } catch (error) {
        throw new Error(`${command}: ${error?.message ?? String(error)}`);
      }
    },
    [command, args],
  );
}

async function closeAndObserve(page) {
  await Promise.all([
    page.waitForEvent("close"),
    invoke(page, "close_trace_window").catch((error) => {
      // A native window may destroy its WebView before the IPC reply can arrive.
      // The observed close above is still required.
      if (!error.message.includes("Target page, context or browser has been closed")) {
        throw error;
      }
    }),
  ]);
}

async function sendThrough(listener, url) {
  const proxy = new URL(`http://${listener}`);
  const response = await new Promise((resolve, reject) => {
    const request = get(
      {
        hostname: proxy.hostname,
        port: proxy.port,
        path: url,
        headers: { host: new URL(url).host },
        timeout: 5000,
      },
      resolve,
    );
    request.on("error", reject);
    request.on("timeout", () => request.destroy(new Error("Loopback proxy request timed out")));
  });
  assert.equal(response.statusCode, 200);
  for await (const _chunk of response) {
    // Wait for the exchange to finish before checking the retained catalog.
  }
}

async function checkSavedMcp(original, comparison, cli, cliCommand, originalId, comparisonId) {
  await comparison.getByRole("link", { name: "Traffic" }).click();
  await comparison.locator(".traffic-table tbody tr[data-session-id]").first().click();
  const readSelection = () =>
    comparison.evaluate(() => {
      const shell = document.querySelector("app-shell");
      return { view: shell.activeView, selectedId: shell.traffic.selectedSessionId };
    });
  const foreground = await readSelection();
  assert.equal(foreground.view, "traffic");
  assert.ok(foreground.selectedId);
  const readImports = () => invoke(original, "trace_metadata_list");
  const imports = await readImports();
  const { grant, key } = await invoke(original, "mcp_create_key", {
    input: {
      name: "Saved capture inspector",
      workspaceIds: [originalId],
      scope: { kind: "all" },
      permissions: ["inspect", "load-captures"],
    },
  });
  const inspect = (tool, input) => callNativeMcp(cliCommand, key, tool, input);
  try {
    const connected = await inspect("transmog_connect", { workspaceId: originalId });
    const target = {
      instanceId: connected.instanceId,
      sessionId: connected.workspaceContext.attached.sessionId,
    };
    assert.deepEqual(
      connected.workspaceContext.workspaces.map(({ workspaceId }) => workspaceId),
      [originalId],
    );
    assert.equal((await inspect("transmog_connect", { workspaceId: comparisonId })).failed, true);
    const listing = await inspect("transmog_workspace_capture_list", target);
    const saved = listing.captures.find(({ name }) => name === "Captured traffic.tmcap");
    assert.ok(saved?.captureId && saved.sizeBytes > 0);
    assert.equal(saved.path, undefined);
    const open = { ...target, captureId: saved.captureId, operationId: "saved-workspace-capture" };
    let job = await inspect("transmog_workspace_capture_open", open);
    assert.ok(job.sessionId && job.sessionId !== target.sessionId);
    const session = { ...target, sessionId: job.sessionId };
    const operation = { ...session, operationId: job.operationId };
    for (let attempt = 0; job.state === "pending" && attempt < 20; attempt++) {
      await delay(100);
      job = await inspect("transmog_operation_status", operation);
    }
    assert.equal(job.state, "completed", JSON.stringify(job));
    assert.equal(job.result.name, saved.name);
    assert.equal(
      (await inspect("transmog_workspace_capture_open", open)).sessionId,
      session.sessionId,
    );
    assert.ok((await inspect("transmog_traffic_list", session)).totalMatched > 0);
    assert.equal(
      (await cli("transmog_connect", {})).workspaceContext.activeWorkspaceId,
      comparisonId,
    );
    assert.deepEqual(await readSelection(), foreground);
    assert.deepEqual(await readImports(), imports);
    assert.equal((await inspect("transmog_session_close", session)).closed, true);
  } finally {
    await invoke(original, "mcp_revoke_key", { id: grant.id, revision: grant.revision });
  }
}

async function checkWarmMcp(original, comparison, originalId, comparisonId, evidencePath) {
  const listener = async (page) => {
    await invoke(page, "save_proxy_routing", { configureSystemProxy: false });
    const result = await invoke(page, "start_https_tunnels", {
      request: {
        listen: "127.0.0.1:0",
        caCertificatePath: "unused.pem",
        caPrivateKeyPath: "unused.key",
      },
    });
    assert.equal(result.routingMode, "manual");
    return result.listener;
  };
  const [listenerA, listenerB] = await Promise.all([listener(original), listener(comparison)]);
  assert.notEqual(listenerA, listenerB);
  const { cliCommand } = await invoke(original, "mcp_set_enabled", { enabled: true });
  const issueKey = (name, workspaceIds, capture) =>
    invoke(original, "mcp_create_key", {
      input: {
        name,
        workspaceIds,
        scope: { kind: "all" },
        omitSensitiveValues: !capture,
        permissions: capture
          ? ["inspect", "collect", "read-bodies", "read-credentials", "prepare-changes"]
          : ["inspect"],
      },
    });
  const both = await issueKey("Two native workspaces", [originalId, comparisonId], true);
  const restricted = await issueKey("Original workspace only", [originalId], false);
  const cli = (tool, args) => callNativeMcp(cliCommand, both.key, tool, args);
  const limited = (tool, args) => callNativeMcp(cliCommand, restricted.key, tool, args);
  const connected = await cli("transmog_connect", {});
  const sessionB = connected.workspaceContext.attached;
  assert.equal(connected.workspaceContext.activeWorkspaceId, comparisonId);
  assert.equal(connected.workspaceContext.availableCount, 2);
  assert.equal(sessionB.workspaceId, comparisonId);
  assert.equal(sessionB.selectionReason, "desktopActive");
  await assert.rejects(
    invoke(original, "mcp_create_key", {
      input: {
        name: "Invalid request scope",
        permissions: ["inspect"],
        workspaceIds: [originalId, comparisonId],
        scope: { kind: "requests", ids: ["selected-request"], instanceId: connected.instanceId },
      },
    }),
    /Choose the current workspace/,
  );
  const unavailable = await limited("transmog_connect", {});
  assert.equal(unavailable.workspaceContext.activeWorkspaceId, null);
  assert.equal(unavailable.workspaceContext.attached, null);
  assert.deepEqual(
    unavailable.workspaceContext.workspaces.map(({ workspaceId }) => workspaceId),
    [originalId],
  );
  assert.equal((await limited("transmog_connect", { workspaceId: comparisonId })).failed, true);

  const selected = await cli("transmog_connect", { workspaceName: "Canary upgrade" });
  assert.equal(selected.workspaceContext.activeWorkspaceId, comparisonId);
  assert.equal(selected.workspaceContext.attached.workspaceId, originalId);
  const scope = (sessionId) => ({ instanceId: connected.instanceId, sessionId });
  const a = scope(selected.workspaceContext.attached.sessionId);
  const b = scope(sessionB.sessionId);
  const privateArgs = { instanceId: connected.instanceId };
  const independent = await cli("transmog_session_create", privateArgs);
  const linked = await cli("transmog_session_create", privateArgs);
  assert.ok(independent.sessionId);
  assert.ok(linked.sessionId);
  const subscribed = await cli("transmog_session_live_subscribe", {
    ...scope(linked.sessionId),
    workspaceSessionId: a.sessionId,
  });
  assert.equal(subscribed.liveSubscribed, true);
  const draft = await cli("transmog_rule_prepare", {
    ...b,
    rule: {
      kind: "headers",
      name: "Comparison-only draft",
      host: "example.test",
      phase: "request",
      operations: [{ operation: "set", name: "X-Workspace", value: "comparison" }],
    },
  });
  assert.ok(draft.id);
  const rule = { id: draft.id, revision: draft.revision };
  assert.deepEqual((await invoke(original, "mcp_status")).temporaryRules, []);
  assert.ok(
    (await invoke(comparison, "mcp_status")).temporaryRules.some(({ id }) => id === rule.id),
  );
  await assert.rejects(invoke(original, "mcp_keep_rule", rule));
  assert.deepEqual((await invoke(comparison, "mcp_keep_rule", rule)).temporaryRules, []);
  assert.equal(
    (await cli("transmog_recording_start", { ...a, name: "workspace-smoke" })).recording,
    true,
  );
  const echo = createServer((_request, response) => response.end("native workspace fixture"));
  echo.listen(0, "127.0.0.1");
  try {
    await once(echo, "listening");
    const url = `http://127.0.0.1:${echo.address().port}`;
    await Promise.all([
      sendThrough(listenerA, `${url}/mcp-workspace-a`),
      sendThrough(listenerB, `${url}/mcp-workspace-b`),
    ]);
  } finally {
    await new Promise((resolve, reject) =>
      echo.close((error) => (error ? reject(error) : resolve())),
    );
  }
  const count = async (target, search) => {
    const result = await cli("transmog_traffic_list", { ...target, query: { search } });
    assert.equal(result.sessionId, target.sessionId);
    return result.totalMatched;
  };
  for (
    let attempt = 0;
    !(await count(a, "mcp-workspace-a")) || !(await count(b, "mcp-workspace-b"));
    attempt++
  ) {
    assert(attempt < 8, "Both proxies must present their retained requests");
    await delay(150);
  }
  assert.equal(await count(a, "mcp-workspace-b"), 0);
  assert.equal(await count(b, "mcp-workspace-a"), 0);
  await checkSavedMcp(original, comparison, cli, cliCommand, originalId, comparisonId);

  await invoke(comparison, "open_workspace", { workspaceId: originalId, newWindow: false });
  const afterFocus = await cli("transmog_connect", {});
  assert.equal(afterFocus.workspaceContext.activeWorkspaceId, originalId);
  assert.equal(afterFocus.workspaceContext.attached.sessionId, a.sessionId);
  const background = await cli("transmog_status", { sessionId: b.sessionId });
  assert.equal(background.workspaceContext.attached.workspaceId, comparisonId);
  assert.equal(background.proxy.listener, listenerB);
  assert.equal(background.recordingActive, false);
  assert.equal((await cli("transmog_session_close", a)).closed, true);
  assert.equal((await cli("transmog_traffic_list", a)).failed, true);
  assert.equal((await invoke(original, "capture_status")).state, "active");
  const attached = await cli("transmog_workspace_attach", {
    instanceId: connected.instanceId,
    workspaceId: originalId,
  });
  assert.notEqual(attached.sessionId, a.sessionId);
  assert.equal((await cli("transmog_recording_stop", scope(attached.sessionId))).sealed, true);
  const updated = await invoke(original, "mcp_update_key", {
    id: both.grant.id,
    revision: both.grant.revision,
    input: {
      name: both.grant.name,
      permissions: both.grant.permissions,
      scope: both.grant.scope,
      workspaceIds: [comparisonId],
      omitSensitiveValues: false,
    },
  });
  assert.deepEqual(
    (await cli("transmog_session_list", privateArgs)).sessions.map(({ sessionId }) => sessionId),
    [independent.sessionId],
  );
  assert.equal((await cli("transmog_traffic_list", scope(linked.sessionId))).failed, true);
  assert.equal((await cli("transmog_session_close", scope(independent.sessionId))).closed, true);
  const refreshed = await cli("transmog_connect", { workspaceId: comparisonId });
  const renewedB = scope(refreshed.workspaceContext.attached.sessionId);
  assert.equal(await count(renewedB, "mcp-workspace-b"), 1);
  const revision = updated.grants.find(({ id }) => id === both.grant.id).revision;
  await invoke(original, "mcp_revoke_key", { id: both.grant.id, revision });
  assert.equal((await cli("transmog_traffic_list", renewedB)).failed, true);
  await invoke(original, "mcp_revoke_key", {
    id: restricted.grant.id,
    revision: restricted.grant.revision,
  });
  await writeFile(
    evidencePath,
    JSON.stringify(
      {
        nativeManualListeners: 2,
        defaultFollowsFocus: true,
        explicitSelection: true,
        scopedDiscovery: true,
        scopedRuleReview: true,
        trafficDoesNotCrossWorkspaces: true,
        savedCaptureOpensPrivately: true,
        recordingSurvivesDetach: true,
        privateSessionScopeRevoked: true,
        revokedAttachmentRejected: true,
      },
      null,
      2,
    ),
  );
}

async function exerciseWorkspace(page, stage, capture, mode) {
  if (stage === "reopen") {
    const resume = page.getByRole("button", { name: "Resume latest capture" });
    await resume.waitFor();
    assert.match(
      await page.locator(".traffic-resume span").textContent(),
      /Captured traffic\.tmcap · .+/,
    );
    await page.screenshot({ path: join(dirname(capture), "workspace-resume.png") });
    await resume.click();
    await page.getByText(/^Imported \d+ entr(y|ies) from /).waitFor();
    await resume.waitFor({ state: "hidden" });
  } else {
    await page.evaluate(
      (path) => document.querySelector("app-shell").traffic.importPaths([path]),
      capture,
    );
  }
  if (stage === "upgrade") {
    await page.getByRole("button", { name: "Transmog workspace menu" }).click();
    await page
      .locator("#workspace-list")
      .getByRole("button", { name: "Save as workspace…" })
      .click();
    const save = page.getByRole("dialog", { name: "Save as workspace" });
    await save.getByLabel("Workspace name").fill("Canary upgrade");
    assert.equal(await save.getByLabel("Traffic to keep").inputValue(), "none");
    await save.getByLabel("Traffic to keep").selectOption("all");
    // Block only the manifest in this isolated profile, after capture storage is ready.
    const manifest = join(dirname(capture), "Workspaces", "Unnamed", "workspace.json");
    await mkdir(manifest);
    try {
      await save.getByRole("button", { name: /^Save workspace with .+ requests?$/ }).click();
      await save.getByText("Saved “Captured traffic.tmcap”.").waitFor();
      await save.getByRole("button", { name: "Retry saving workspace name" }).waitFor();
    } finally {
      await rmdir(manifest);
    }
    await save.getByRole("button", { name: "Retry saving workspace name" }).click();
    await save.waitFor({ state: "hidden" });
    assert.deepEqual(
      (await invoke(page, "workspace_captures")).map((file) => file.name),
      ["Captured traffic.tmcap"],
    );
    await page.locator(".workspace-switcher").click();
    await page.getByRole("button", { name: "Actions for Canary upgrade" }).click();
    const askToSave = page.getByRole("button", { name: "Ask to save traffic on close" });
    assert.equal(await askToSave.getAttribute("aria-pressed"), "false");
    await askToSave.click();
    await page
      .getByRole("button", { name: "Ask to save traffic on close", pressed: true })
      .waitFor();
    await page.keyboard.press("Escape");
  }
  const [workspaceList, capturesOnDisk, imports] = await Promise.all([
    invoke(page, "list_workspaces"),
    invoke(page, "workspace_captures"),
    invoke(page, "trace_metadata_list"),
  ]);
  const state = {
    current: workspaceList.workspaces.find((row) => row.workspaceId === workspaceList.current),
    captures: capturesOnDisk,
    imports,
  };
  assert.equal(state.current.name, "Canary upgrade");
  assert.equal(workspaceList.askToSaveOnClose, true);
  assert.equal(state.current.routing, null);
  assert.ok(
    state.captures.some((file) => file.name === "Captured traffic.tmcap" && file.sizeBytes > 0),
  );
  assert.ok(state.imports.length, "Traffic must be inspectable");
  if (stage === "reopen") {
    await page.getByRole("button", { name: "Files", exact: true }).click();
    await page.getByRole("button", { name: "Save capture to workspace…" }).click();
    const save = page.getByRole("dialog", { name: "Save capture to workspace" });
    await save.getByLabel("Capture name").fill("Checkout trace");
    await save.getByRole("button", { name: /^Save .+ requests?$/ }).click();
    await save.waitFor({ state: "hidden" });
    await page.locator(".workspace-switcher").click();
    await page.getByRole("button", { name: "Saved captures…" }).click();
    const captures = page.getByRole("dialog", { name: "Saved captures" });
    await captures.getByRole("button", { name: /^Checkout trace\.tmcap / }).waitFor();
    await captures.getByLabel("Capture name").fill("Checkout trace");
    await captures.getByRole("button", { name: /^Save .+ requests?$/ }).click();
    await captures.getByText("Saved “Checkout trace (2).tmcap”.").waitFor();
    const captureSearch = page.getByRole("searchbox", { name: "Find a saved capture" });
    await captureSearch.fill("checkout");
    await captures.getByRole("button", { name: /^Checkout trace\.tmcap / }).waitFor();
    await page.getByRole("button", { name: "Captured traffic.tmcap" }).waitFor({ state: "hidden" });
    const workbenchTraffic = () =>
      page.evaluate(() => document.querySelector("app-shell").traffic.trafficView.ids);
    const trafficBeforeShare = await workbenchTraffic();
    const [shareViewer] = await Promise.all([
      page.context().waitForEvent("page"),
      captures.getByRole("button", { name: "Share Checkout trace.tmcap as case…" }).click(),
    ]);
    const caseReview = shareViewer.getByRole("dialog", { name: "Save case" });
    const countLabel = caseReview.getByText(/^[1-9]\d* included requests?\.$/);
    const included = Number((await countLabel.textContent()).match(/^\d+/)[0]);
    assert.deepEqual(await caseReview.getByRole("option").allTextContents(), [
      "Checkout trace.tmcap",
    ]);
    await caseReview.getByRole("button", { name: "Review selected content" }).click();
    await caseReview.getByText("Ready to save.").waitFor();
    assert.match(
      await caseReview.locator(".case-summary").textContent(),
      new RegExp(`^${included} requests? · [1-9]\\d* captures?`),
    );
    await shareViewer.keyboard.press("Escape");
    await closeAndObserve(shareViewer);
    assert.equal(await captures.isVisible(), true);
    assert.deepEqual(await workbenchTraffic(), trafficBeforeShare);
    await captures.getByRole("button", { name: "Close", exact: true }).click();
    const { window: expectedBounds } = JSON.parse(
      await readFile(
        join(dirname(capture), "..", "Geometry fixture", "preferences.00000000000000000001.json"),
        "utf8",
      ),
    );
    await page.locator(".workspace-switcher").click();
    await page.getByRole("button", { name: "Actions for Geometry fixture" }).click();
    const [geometryWindow] = await Promise.all([
      page.context().waitForEvent("page"),
      page.getByRole("button", { name: "Open in new window" }).click(),
    ]);
    await geometryWindow.waitForFunction(
      () => document.querySelector("app-shell")?.workspaceName === "Geometry fixture",
    );
    await geometryWindow.waitForFunction(
      ({ width, height }) =>
        Math.abs(innerWidth * devicePixelRatio - width) <= 2 &&
        Math.abs(innerHeight * devicePixelRatio - height) <= 2,
      expectedBounds,
    );
    const owner = (await invoke(geometryWindow, "list_workspaces")).current;
    await geometryWindow.locator(".workspace-switcher").click();
    await geometryWindow.getByRole("button", { name: "Actions for Geometry fixture" }).click();
    await geometryWindow.getByRole("button", { name: "Keep traffic between launches" }).click();
    await geometryWindow
      .getByRole("button", { name: "Keep traffic between launches", pressed: true })
      .waitFor();
    await geometryWindow.keyboard.press("Escape");
    await geometryWindow.evaluate(
      (path) => document.querySelector("app-shell").traffic.importPaths([path]),
      capture,
    );
    const checkpoint = join(dirname(capture), "..", "Geometry fixture", "retained-traffic.tmstate");
    const deadline = Date.now() + 45_000;
    while (!(await stat(checkpoint)).size) {
      assert.ok(Date.now() < deadline, "An open workspace must checkpoint new traffic.");
      await delay(200);
    }
    const [viewer] = await Promise.all([
      page.context().waitForEvent("page"),
      invoke(geometryWindow, "open_trace_viewer", { paths: [capture] }),
    ]);
    await viewer.waitForFunction(() => document.querySelector("app-shell")?.traffic?.queryLoaded);
    await closeAndObserve(geometryWindow);
    const [reopenedOwner] = await Promise.all([
      Promise.race([
        page.context().waitForEvent("page"),
        viewer
          .getByText(/^Main window could not be opened:/)
          .waitFor()
          .then(async () => {
            throw new Error(await viewer.locator(".global-diagnostics").textContent());
          }),
      ]),
      viewer.getByRole("button", { name: "Open main window" }).click(),
    ]);
    await reopenedOwner.waitForFunction(
      () => document.querySelector("app-shell")?.traffic?.queryLoaded,
    );
    assert.equal((await invoke(reopenedOwner, "list_workspaces")).current, owner);
    const lastWorkspace = join(dirname(capture), "..", "last-workspace");
    await invoke(page, "open_workspace", {
      workspaceId: state.current.workspaceId,
      newWindow: false,
    });
    assert.equal(await readFile(lastWorkspace, "utf8"), state.current.workspaceId);
    await invoke(viewer, "open_main_window");
    assert.equal(await readFile(lastWorkspace, "utf8"), owner);
    assert.equal(
      (await invoke(page, "list_workspaces")).workspaces.filter(({ state }) => state === "inWindow")
        .length,
      2,
    );
    await closeAndObserve(viewer);
    await closeAndObserve(reopenedOwner);
    await page.getByRole("link", { name: "Composer" }).click();
    const draft = page.locator('composer-workspace input[name="url"]');
    const draftUrl = "https://example.invalid/workspace-draft";
    await draft.fill(draftUrl);
    // Exercise the native window binding and return to the same document.
    let [other] = await Promise.all([
      page.context().waitForEvent("page"),
      page.evaluate(() =>
        window.__TAURI_INTERNALS__.invoke("open_workspace", {
          name: "Comparison",
          newWindow: false,
        }),
      ),
    ]);
    await other.waitForFunction(
      () => document.querySelector("app-shell")?.workspaceName === "Comparison",
    );
    const inventory = await other.evaluate(() =>
      window.__TAURI_INTERNALS__.invoke("list_workspaces"),
    );
    const original = inventory.workspaces.find(
      (row) => row.workspaceId === state.current.workspaceId,
    );
    assert.equal(original.state, "background");
    assert.equal(inventory.workspaces.filter((row) => row.state === "inWindow").length, 1);
    await other.evaluate(
      (workspaceId) =>
        window.__TAURI_INTERNALS__.invoke("open_workspace", {
          workspaceId,
          newWindow: false,
        }),
      original.workspaceId,
    );
    const returned = await page.evaluate(async () => ({
      inventory: await window.__TAURI_INTERNALS__.invoke("list_workspaces"),
      imports: await window.__TAURI_INTERNALS__.invoke("trace_metadata_list"),
    }));
    assert.equal(returned.inventory.current, original.workspaceId);
    assert.deepEqual(returned.imports, state.imports);
    assert.equal(await draft.inputValue(), draftUrl);
    await page.locator(".workspace-switcher").click();
    await page.getByRole("searchbox", { name: "Find a workspace" }).waitFor();
    await page.screenshot({ path: join(dirname(capture), "workspace-switcher.png") });
    await page.getByRole("button", { name: "Actions for Comparison" }).click();
    await page.getByRole("button", { name: "Open in new window" }).click();
    await other.waitForFunction(async () => {
      const inventory = await window.__TAURI_INTERNALS__.invoke("list_workspaces");
      return inventory.workspaces.filter((row) => row.state === "inWindow").length === 2;
    });
    assert.equal(await draft.inputValue(), draftUrl);
    if (mode === "--mcp") {
      const [debuggerPage] = await Promise.all([
        page.context().waitForEvent("page"),
        invoke(other, "place_debugger", { placement: "window" }),
      ]);
      await other.waitForFunction(
        () => document.querySelector("app-shell")?.debuggerPlacement === "window",
      );
      assert.equal(
        await page.evaluate(() => document.querySelector("app-shell").debuggerPlacement),
        "closed",
      );
      await debuggerPage.getByRole("button", { name: "Open Scripts", exact: true }).click();
      await other.waitForFunction(() => {
        const shell = document.querySelector("app-shell");
        return (
          shell?.activeView === "automation" && shell.automation?.automationSection === "scripts"
        );
      });
      assert.equal(
        await page.evaluate(() => document.querySelector("app-shell").activeView),
        "composer",
      );
      await Promise.all([debuggerPage.waitForEvent("close"), invoke(other, "toggle_debugger")]);
      process.stdout.write("The named debugger opened its own Scripts editor.\n");

      const comparisonId = inventory.workspaces.find(
        ({ name }) => name === "Comparison",
      ).workspaceId;
      await closeAndObserve(other);
      await page.getByRole("link", { name: "Traffic" }).click();
      await invoke(page, "set_marker_draft_dirty", { dirty: true });
      [other] = await Promise.all([
        page.context().waitForEvent("page"),
        invoke(page, "open_workspace", { workspaceId: comparisonId, newWindow: false }),
      ]);
      await other.waitForFunction(
        () => document.querySelector("app-shell")?.workspaceName === "Comparison",
      );
      await invoke(other, "close_trace_window");
      const markerReview = page.getByRole("dialog", { name: "Save your marker changes?" });
      await markerReview.waitFor();
      assert.equal(
        await other.getByRole("dialog", { name: "Save your marker changes?" }).isVisible(),
        false,
      );
      await markerReview.getByRole("button", { name: "Keep reviewing" }).click();
      await invoke(page, "set_marker_draft_dirty", { dirty: false });
      assert.equal(await draft.inputValue(), draftUrl);
      await invoke(page, "open_workspace", { workspaceId: comparisonId, newWindow: false });
      await checkWarmMcp(
        page,
        other,
        original.workspaceId,
        comparisonId,
        join(dirname(capture), "workspace-mcp-result.json"),
      );
    }
  }
}

async function verifyRetention(page) {
  const workspace = (await invoke(page, "list_workspaces")).workspaces.find(
    ({ name }) => name === "Geometry fixture",
  );
  const [retained] = await Promise.all([
    page.context().waitForEvent("page"),
    invoke(page, "open_workspace", { workspaceId: workspace.workspaceId, newWindow: true }),
  ]);
  await retained.waitForFunction(
    () => document.querySelector("app-shell")?.traffic?.retainedTrafficCount > 0,
  );
  const inventory = await invoke(retained, "list_workspaces");
  assert.equal(inventory.keepTraffic, true);
  assert.equal(
    inventory.workspaces.find(({ workspaceId }) => workspaceId === workspace.workspaceId).routing,
    null,
  );
  assert.equal((await invoke(retained, "workspace_captures")).length, 0);
  await invoke(retained, "set_workspace_traffic_retention", { enabled: false });
  assert.equal((await invoke(retained, "list_workspaces")).keepTraffic, false);
  await closeAndObserve(retained);
}

const [port, stage, capture, mode] = process.argv.slice(2);
const { chromium } = createRequire(
  new URL("../../../../e2e/playwright/package.json", import.meta.url),
)("playwright");
const browser = await chromium.connectOverCDP(`http://127.0.0.1:${port}`);
try {
  const page = browser
    .contexts()
    .flatMap((context) => context.pages())
    .find((item) => item.url().includes("transmog-ui"));
  assert.ok(page, "The desktop workbench did not open");
  await page.waitForFunction(() => document.querySelector("app-shell")?.traffic?.queryLoaded);
  if (stage === "retention-restore") {
    await verifyRetention(page);
  } else {
    await exerciseWorkspace(page, stage, capture, mode);
  }
} finally {
  await browser.close();
}
