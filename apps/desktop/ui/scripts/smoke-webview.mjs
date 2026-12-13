import { writeFile } from "node:fs/promises";
import process from "node:process";
import { smokeHexViewer } from "./smoke-hex-viewer.mjs";
import { smokeNetworkSettings } from "./smoke-network-settings.mjs";
import { smokeProcessInspection } from "./smoke-process-inspection.mjs";
import { smokeExtensions } from "./smoke-extensions.mjs";
import { smokeAbout } from "./smoke-about.mjs";
import { smokeBuildInfo } from "./smoke-build-info.mjs";
import { smokeLoopback } from "./smoke-loopback.mjs";
import { smokeUserAgent } from "./smoke-user-agent.mjs";
import { smokeStreams } from "./smoke-streams.mjs";
import { smokeBodyEditor } from "./smoke-body-editor.mjs";
import { smokeAutomationEditing } from "./smoke-automation-editing.mjs";
import { smokeScriptHelp } from "./smoke-script-help.mjs";
import { smokeMcp } from "./smoke-mcp.mjs";
import { smokeAutoResponseFiles, smokeAutoResponseDragging } from "./smoke-autoresponses.mjs";

const portArgument = process.argv.findIndex((value) => value === "--port");
const port = portArgument >= 0 ? process.argv[portArgument + 1] : "9333";
const soakArgument = process.argv.findIndex((value) => value === "--soak-minutes");
const soakMinutes = soakArgument >= 0 ? Number(process.argv[soakArgument + 1]) : 0;
const screenshotArgument = process.argv.findIndex((value) => value === "--screenshot");
const screenshotPath = screenshotArgument >= 0 ? process.argv[screenshotArgument + 1] : undefined;
const visualizerTraceArgument = process.argv.indexOf("--visualizer-trace");
const visualizerTracePath =
  visualizerTraceArgument >= 0 ? process.argv[visualizerTraceArgument + 1] : undefined;
const invalidTraceArgument = process.argv.findIndex((value) => value === "--invalid-trace");
const invalidTracePath =
  invalidTraceArgument >= 0 ? process.argv[invalidTraceArgument + 1] : undefined;
const automationScreenshotArgument = process.argv.findIndex(
  (value) => value === "--automation-screenshot",
);
const automationScreenshotPath =
  automationScreenshotArgument >= 0 ? process.argv[automationScreenshotArgument + 1] : undefined;
const keyRecoveryChecks = process.argv.includes("--key-recovery");
if (port === undefined || !/^\d{1,5}$/.test(port)) {
  throw new Error("usage: npm run smoke:webview -- --port <loopback DevTools port>");
}
if (!Number.isFinite(soakMinutes) || soakMinutes < 0 || soakMinutes > 240) {
  throw new Error("--soak-minutes must be between 0 and 240");
}

const targets = await fetch(`http://127.0.0.1:${port}/json/list`).then((response) => {
  if (!response.ok) {
    throw new Error(`DevTools discovery returned ${response.status}`);
  }
  return response.json();
});
const candidates = targets.filter(
  (target) => target.type === "page" && target.title === "Transmog",
);
if (candidates.length !== 1) {
  throw new Error(`expected one Transmog page, found ${candidates.length}`);
}

const socket = new WebSocket(candidates[0].webSocketDebuggerUrl);
await new Promise((resolve, reject) => {
  socket.addEventListener("open", resolve, { once: true });
  socket.addEventListener("error", reject, { once: true });
});

let nextId = 1;
const pending = new Map();
const eventWaiters = new Map();
const browserErrors = [];

socket.addEventListener("close", () => {
  for (const request of pending.values()) {
    request.reject(new Error(`WebView2 connection closed during ${request.method}`));
  }
  pending.clear();
});

socket.addEventListener("message", ({ data }) => {
  const message = JSON.parse(String(data));
  if (message.id !== undefined) {
    const request = pending.get(message.id);
    pending.delete(message.id);
    if (message.error !== undefined) {
      request?.reject(new Error(`${request.method}: ${message.error.message}`));
    } else {
      request?.resolve(message.result);
    }
    return;
  }

  if (message.method === "Runtime.exceptionThrown") {
    const details = message.params.exceptionDetails;
    browserErrors.push({
      text: details.text,
      description: details.exception?.description,
      stack: details.stackTrace,
    });
  }
  if (message.method === "Log.entryAdded" && message.params.entry.level === "error") {
    browserErrors.push({
      text: message.params.entry.text,
      url: message.params.entry.url,
      source: message.params.entry.source,
    });
  }
  const waiters = eventWaiters.get(message.method) ?? [];
  eventWaiters.delete(message.method);
  for (const waiter of waiters) {
    waiter.resolve(message.params);
  }
});

try {
  await Promise.all([
    call("Page.enable"),
    call("Runtime.enable"),
    call("Log.enable"),
    call("Accessibility.enable"),
    call("Performance.enable"),
  ]);
  await call("Page.addScriptToEvaluateOnNewDocument", {
    source: `
      globalThis.__transmogCspViolations = [];
      addEventListener('securitypolicyviolation', (event) => {
        globalThis.__transmogCspViolations.push({
          blockedURI: event.blockedURI,
          directive: event.effectiveDirective
      });
      });
  `,
  });

  const loaded = waitForEvent("Page.loadEventFired", 10_000);
  await call("Page.reload", { ignoreCache: true });
  await loaded;

  const result = await evaluate(`
    (async () => {
      await customElements.whenDefined('app-shell');
      const element = document.querySelector('app-shell');
      const waitFor=async(predicate,message)=>{
        const end=performance.now()+10_000;
      while(!predicate()){if(performance.now()>=end)throw new Error(message+': '+element.automation?.automationText);await new Promise(resolve=>setTimeout(resolve,25));}
      };
      const button = [...(element?.shadowRoot?.querySelectorAll('#proxy-status-tools button') ?? [])]
        .find((candidate) => candidate.textContent?.trim() === 'Refresh status');
      const output = element?.shadowRoot?.querySelector('.global-diagnostics');
      if (!(button instanceof HTMLButtonElement) || !(output instanceof HTMLOutputElement)) {
        throw new Error('hydrated application controls were not found');
      }
      const filter = element.shadowRoot.querySelector('form.filters');
      const sessionOutput = element.shadowRoot.querySelector('.session-status');
      if (!(filter instanceof HTMLFormElement) || !(sessionOutput instanceof HTMLOutputElement)) {
        throw new Error('session submission controls were not found');
      }
      const initializationDeadline = performance.now() + 10_000;
      while (!sessionOutput.textContent?.includes('Start the proxy to capture traffic.')) {
        if (performance.now() >= initializationDeadline) {
          throw new Error('automatic live-watch initialization timed out with: ' + sessionOutput.textContent);
      }
        await new Promise((resolve) => setTimeout(resolve, 25));
      }
      element.shadowRoot.querySelector('button[popovertarget="proxy-status-tools"]')?.click();
      element.diagnosticText = 'Checking status…';
      await element.$whenRendered();
      button.click();
      const deadline = performance.now() + 10_000;
      while (output.textContent !== 'Proxy stopped') {
        if (performance.now() >= deadline) throw new Error('status command timed out with: ' + output.textContent);
        await new Promise((resolve) => setTimeout(resolve, 25));
      }
      const statusText = output.textContent;
      const trafficWorkspace = element.shadowRoot.querySelector('traffic-workspace');
      trafficWorkspace.sessionText = 'Submitting session query…';
      await trafficWorkspace.$whenRendered();
      filter.requestSubmit();
      const submissionDeadline = performance.now() + 10_000;
      while (!sessionOutput.textContent?.includes('Start the proxy to capture traffic.')) {
        if (performance.now() >= submissionDeadline) {
          throw new Error('WebUI form submission timed out with: ' + sessionOutput.textContent);
      }
        await new Promise((resolve) => setTimeout(resolve, 25));
      }
      const settingsLink = element.shadowRoot.querySelector('a[data-view="settings"]');
      const trafficLink = element.shadowRoot.querySelector('a[data-view="traffic"]');
      if (!(settingsLink instanceof HTMLAnchorElement) || !(trafficLink instanceof HTMLAnchorElement)) {
        throw new Error('application navigation was not found');
      }
      settingsLink.click();
      await element.$whenRendered();
      const settingsVisible = !element.shadowRoot.querySelector('#settings').hidden
        && element.shadowRoot.querySelector('#traffic').hidden;
      trafficLink.click();
      await element.$whenRendered();
      const rootLayout = {
        documentClientHeight: document.documentElement.clientHeight,
        documentScrollHeight: document.documentElement.scrollHeight,
        bodyClientHeight: document.body.clientHeight,
        bodyScrollHeight: document.body.scrollHeight,
        hostOverflow: getComputedStyle(element).overflow,
        shellHeight: element.shadowRoot.querySelector('.shell').getBoundingClientRect().height,
        activeView: element.shadowRoot.querySelector('.app-view[data-active]')?.id,
        settingsVisible
      };
      const surfaceText = element.shadowRoot.textContent ?? '';
      const startupResources = performance.getEntriesByType('resource').map((entry) => entry.name);
      if (startupResources.some((url) => {
        const path = new URL(url).pathname;
        return path === '/monaco.js' || path === '/monaco.css' || path.startsWith('/monaco-') && path.endsWith('.worker.js');
      })) {
        throw new Error('Monaco resources were loaded before the Automation workspace opened');
      }
      element.shadowRoot.querySelector('a[data-view="automation"]').click();
      const automationDeadline = performance.now() + 10_000;
    while (!element.shadowRoot.querySelector('#automation') || element.shadowRoot.querySelector('#automation').hidden) {
        if (performance.now() >= automationDeadline) throw new Error('lazy Automation workspace timed out');
        await new Promise((resolve) => setTimeout(resolve, 25));
      }
      const automation = element.shadowRoot.querySelector('#automation');
      const scratchButton = [...(automation?.querySelectorAll('button') ?? [])]
        .find((candidate) => candidate.textContent?.trim() === 'Create saved response from scratch…');
      const capturedResponsePrimary=Boolean(automation.querySelector('[popovertarget="rule-kind-menu"]')?.getClientRects().length);
      const scratchSecondary=scratchButton?.getClientRects().length===0 && capturedResponsePrimary;
      automation.querySelector('[popovertarget="rule-kind-menu"]').click();
      await Promise.resolve();
      scratchButton?.click();
    await waitFor(()=>automation.querySelector('.auto-response-editor')?.hidden===false,'Scratch response editor did not open');
      const autoResponseEditor = automation?.querySelector('.auto-response-editor');
      const autoResponseMethod = autoResponseEditor?.querySelector('select[name="method"]');
      const requestHeaders = autoResponseEditor?.querySelector('textarea[name="requestHeaders"]')?.closest('label');
      const scratchEditorOpened = autoResponseEditor instanceof HTMLFormElement && !autoResponseEditor.hidden;
      const responseBody = autoResponseEditor?.querySelector('textarea[name="body"]');
      const responseBodyRows = responseBody?.rows;
      const responseBodyResize = responseBody instanceof HTMLTextAreaElement ? getComputedStyle(responseBody).resize : '';
      if (autoResponseMethod instanceof HTMLSelectElement) {
        autoResponseMethod.value = 'POST';
        autoResponseMethod.dispatchEvent(new Event('change', { bubbles: true }));
      await Promise.resolve();
      }
      const postHeaderFilterVisible = requestHeaders instanceof HTMLElement && !requestHeaders.hidden;
      const cancelEditor = [...(autoResponseEditor?.querySelectorAll('button') ?? [])]
        .find((candidate) => candidate.textContent?.trim() === 'Cancel');
      cancelEditor?.click();
      await Promise.resolve();
      const workspace=element.shadowRoot.querySelector('automation-workspace');
      const unsavedDialog=workspace.unsavedDialog;
      if(!(unsavedDialog instanceof HTMLDialogElement))throw new Error('Automation unsaved-changes dialog was not initialized');
      await waitFor(()=>unsavedDialog.matches(':modal'),'Unsaved rule dialog did not open');
      const unsavedPromptWorked=workspace.draftDirty && !autoResponseEditor.hidden;
      [...unsavedDialog.querySelectorAll('button')].find(button=>button.textContent.trim()==='Keep editing').click();
      await waitFor(()=>!unsavedDialog.open,'Keep editing did not close the dialog');
      const setField=(name,value)=>{if(name==='responseHeaders'){workspace.responseHeadersEditor.value=value;workspace.responseHeadersEditor.dispatchEvent(new CustomEvent('header-change',{bubbles:true,composed:true,detail:{value,valid:true,headers:workspace.responseHeadersEditor.getHeaders(),error:''}}));return;}const field=autoResponseEditor.elements.namedItem(name);field.value=value;field.dispatchEvent(new Event('input',{bubbles:true}));};
      setField('name','Native numeric pattern');setField('body','native saved response');setField('responseHeaders','Content-Length: 999\\nContent-Encoding: gzip');
      const matcher=workspace.matchEditor;
      const matchMode=matcher.querySelector('select[aria-label="URL matching"]');
      matchMode.value='pattern';matchMode.dispatchEvent(new Event('change',{bubbles:true}));
      setField('url','https://example.test/users/{:digits}');
      workspace.matchTestUrl.value='https://example.test/users/42';workspace.matchTestMethod.value='POST';
      await workspace.testMatcher();
      const nativePatternMatched=workspace.matchTestResult?.test.matched && workspace.matchTestResult.test.captures[0]?.value==='42';
      workspace.matchTestUrl.value='https://example.test/users/word';await workspace.testMatcher();
      const nativePatternRejected=workspace.matchTestResult?.test.matched===false;
      autoResponseEditor.requestSubmit();
      await waitFor(()=>workspace.rules.length===1 && !workspace.savingAutoResponse && !workspace.loadingSavedResponse && workspace.existingResponse,'Native rule save failed');
      const assetHeaders=workspace.savedResponse.asset.headers.map(field=>({name:new TextDecoder().decode(new Uint8Array(field.name)).toLowerCase(),value:new TextDecoder().decode(new Uint8Array(field.value))}));
      const computedEntityHeaders=assetHeaders.filter(field=>field.name==='content-length').length===1 && assetHeaders.find(field=>field.name==='content-length').value===String(new TextEncoder().encode('native saved response').length) && !assetHeaders.some(field=>field.name==='content-encoding');
      const denseRuleList=automation.querySelector('.rule-table[aria-multiselectable="true"]')!==null && automation.querySelectorAll('.auto-response-rule').length===1;
      const savedRules=JSON.stringify(element.autoresponseState.rules);
      automation.querySelector('autoresponse-switch button').click();
      await waitFor(()=>!element.autoresponsePending && element.autoresponseState.autoresponsesEnabled===false,'Pause did not reach the backend');
      const pausePreservedRules=JSON.stringify(element.autoresponseState.rules)===savedRules;
      trafficLink.click();await Promise.resolve();
      trafficWorkspace.querySelector('autoresponse-switch button').click();
      await waitFor(()=>!element.autoresponsePending && element.autoresponseState.autoresponsesEnabled===true,'Traffic resume did not reach the backend');
      const sharedSwitchWorked=pausePreservedRules && JSON.stringify(element.autoresponseState.rules)===savedRules;
      element.shadowRoot.querySelector('a[data-view="automation"]').click();await Promise.resolve();
      autoResponseEditor.querySelector('rule-activation button').click();
      await waitFor(()=>!workspace.changingAutoResponse && workspace.rules[0]?.enabled===false,'Immediate disabled state was not saved');
      const disabledPreserved=workspace.rules[0].matcher.url.value.address==='https://example.test/users/{:digits}';
      let rule=automation.querySelector('.auto-response-rule');rule.dispatchEvent(new KeyboardEvent('keydown',{key:'Delete',bubbles:true,cancelable:true}));
      await waitFor(()=>!workspace.changingAutoResponse && !workspace.rules.length,'Delete did not remove the selected rule');
      automation.querySelector('.auto-response-undo button').dispatchEvent(new KeyboardEvent('keydown',{key:'z',ctrlKey:true,bubbles:true,cancelable:true}));
      await waitFor(()=>!workspace.changingAutoResponse && !workspace.loadingSavedResponse && workspace.rules.length===1,'Ctrl+Z did not restore the rule');
      const deleteUndoWorked=workspace.ruleSelectionCount===1 && workspace.rules[0].enabled===false && automation.querySelector('.auto-response-rule input').checked;
      rule=automation.querySelector('.auto-response-rule');rule.dispatchEvent(new KeyboardEvent('keydown',{key:'Delete',bubbles:true,cancelable:true}));
      await waitFor(()=>!workspace.changingAutoResponse && !workspace.rules.length && workspace.ruleSelectionCount===0,'Probe rule cleanup failed');
      trafficLink.click();
      await Promise.resolve();
      return {
        text: statusText,
        formSubmission: sessionOutput.textContent,
        title: document.title,
        url: location.href,
        readyState: document.readyState,
        previewProtocolUrl: globalThis.__TAURI_INTERNALS__.convertFileSrc(
          'preview/smoke-handle',
          'transmog-preview'
        ),
        resources: performance.getEntriesByType('resource').map((entry) => entry.name),
        startupResources,
        cspViolations: globalThis.__transmogCspViolations,
        landmarks: {
          nav: element.shadowRoot.querySelectorAll('nav[aria-label="Primary"]').length,
          main: element.shadowRoot.querySelectorAll('main').length,
          headings: element.shadowRoot.querySelectorAll('h1, h2, h3').length
        },
        // Closed dialogs can contain unconfigured confirmation buttons. Their
        // controls enter the accessibility tree only when the dialog is opened.
        unnamedControls: [...element.shadowRoot.querySelectorAll('button, input, select, textarea, a[href]')]
          .filter((control) => control.getClientRects().length > 0 && getComputedStyle(control).visibility !== 'hidden')
          .filter((control) => control.getAttribute('aria-hidden') !== 'true')
          .filter((control) => {
            const labelledBy = control.getAttribute('aria-labelledby');
            const labelledText = labelledBy === null ? '' : element.shadowRoot.getElementById(labelledBy)?.textContent;
            const labelText = control.closest('label')?.textContent;
            return ![control.getAttribute('aria-label'), labelledText, labelText, control.textContent, control.getAttribute('title')]
              .some((value) => value?.trim());
          })
          .map((control) => ({ tag: control.tagName, className: control.className, outerHTML: control.outerHTML.slice(0, 300) })),
        rootLayout,
        ux: {
          paginationControls: [...element.shadowRoot.querySelectorAll('button')]
            .filter((candidate) => /next page/i.test(candidate.textContent ?? '')).length,
          watchControls: [...element.shadowRoot.querySelectorAll('button')]
            .filter((candidate) => /watch live/i.test(candidate.textContent ?? '')).length,
          hooksV2Branding: /hooks v2/i.test(surfaceText),
          automationTools: Array.from(automation?.querySelectorAll('.workspace-tabs button') ?? [],button=>button.textContent.trim()),
          autoResponseWorkspace: automation?.querySelectorAll('.auto-response-workspace').length ?? 0,
          automationActivity: automation?.querySelectorAll('.automation-activity').length ?? 0,
          capturedResponsePrimary,
          scratchSecondary,
          trafficRowDragRemoved:trafficWorkspace.querySelectorAll('tr[data-session-id][draggable]').length===0,
          exactUrlFields: autoResponseEditor?.querySelectorAll('input[name="url"]').length ?? 0,
          firstMatchExplained: /first enabled match wins/i.test(automation?.textContent ?? ''),
          scratchEditorOpened,
          responseBodyRows,
          responseBodyResize,
          postHeaderFilterVisible,
          unsavedPromptWorked,
          nativePatternMatched,
          nativePatternRejected,
          denseRuleList,
          computedEntityHeaders,
          sharedSwitchWorked,
          disabledPreserved,
          deleteUndoWorked,
          scratchEditorClosed: autoResponseEditor instanceof HTMLFormElement && autoResponseEditor.hidden,
          internalAutomationFields: automation?.querySelectorAll('input[name="ruleId"], input[name="revision"], input[name="assetId"], input[name="assetRevision"]').length ?? 0,
          decodeSelected: element.shadowRoot.querySelector('.body-toolbar input[type="checkbox"]')?.checked ?? false,
          noticeAvailable: element.shadowRoot.querySelector('.notice') instanceof HTMLElement,
          sessionScrollerAvailable: element.shadowRoot.querySelector('.table-wrap') instanceof HTMLElement,
          callerColumn: element.shadowRoot.querySelector('#header-process .column-trigger')?.textContent.trim().startsWith('Process / PID'),
          resizableLayout: CSS.supports('width','attr(data-width type(<length>))')
            && element.shadowRoot.querySelectorAll('pane-divider').length >= 3,
          proxyToggle: element.shadowRoot.querySelector('.top-actions proxy-toggle button')?.textContent.trim() === 'Start proxy',
          brandIconLoaded: (() => {
            const icon = element.shadowRoot.querySelector('.brand-mark');
            return icon instanceof HTMLImageElement
              && icon.getAttribute('src') === '/transmog-icon.svg'
              && icon.complete
              && icon.naturalWidth > 0;
    })()
        },
        themePreference: element.dataset.theme,
        startupMs: performance.getEntriesByType('navigation')[0]?.domContentLoadedEventEnd ?? 0
      };
    })()
`);

  assert(result.text === "Proxy stopped", `typed status command failed: ${result.text}`);
  assert(
    result.formSubmission === "Proxy stopped. Start the proxy to capture traffic.",
    `WebUI event binding or stopped traffic status failed: ${result.formSubmission}`,
  );
  assert(
    result.url === "http://transmog-ui.localhost/",
    `unexpected application origin: ${result.url}`,
  );
  assert(
    result.previewProtocolUrl === "http://transmog-preview.localhost/preview%2Fsmoke-handle",
    `preview protocol was not mapped for WebView2: ${result.previewProtocolUrl}`,
  );
  assert(
    result.resources.some((url) => url.endsWith("/app.js")),
    "module asset was not loaded",
  );
  assert(
    result.resources.some((url) => url.endsWith(".css")),
    "WebUI CSS asset was not loaded",
  );
  assert(
    result.resources.some((url) => url.endsWith("/transmog-icon.svg")),
    "brand icon asset was not loaded",
  );
  assert(
    result.cspViolations.length === 0,
    `CSP violations: ${JSON.stringify(result.cspViolations)}`,
  );
  assert(
    result.landmarks.nav === 1 && result.landmarks.main === 1 && result.landmarks.headings >= 6,
    `semantic landmarks missing: ${JSON.stringify(result.landmarks)}`,
  );
  assert(
    result.unnamedControls.length === 0,
    `interactive controls have no accessible name: ${JSON.stringify(result.unnamedControls)}`,
  );
  assert(
    result.rootLayout.settingsVisible,
    `navigation did not switch bounded views: ${JSON.stringify(result.rootLayout)}`,
  );
  assert(
    result.rootLayout.activeView === "traffic",
    `traffic view did not restore: ${JSON.stringify(result.rootLayout)}`,
  );
  assert(
    result.rootLayout.hostOverflow === "hidden",
    `application host can scroll: ${JSON.stringify(result.rootLayout)}`,
  );
  assert(
    result.rootLayout.documentScrollHeight <= result.rootLayout.documentClientHeight + 1,
    `document root can scroll: ${JSON.stringify(result.rootLayout)}`,
  );
  assert(
    result.rootLayout.bodyScrollHeight <= result.rootLayout.bodyClientHeight + 1,
    `document body can scroll: ${JSON.stringify(result.rootLayout)}`,
  );
  assert(
    result.rootLayout.shellHeight <= result.rootLayout.documentClientHeight + 1,
    `application shell exceeds the viewport: ${JSON.stringify(result.rootLayout)}`,
  );
  assert(
    result.ux.paginationControls === 0 && result.ux.watchControls === 0,
    `traffic surface exposes manual paging/watch controls: ${JSON.stringify(result.ux)}`,
  );
  assert(
    !result.ux.hooksV2Branding,
    `historical Hooks v2 branding is visible: ${JSON.stringify(result.ux)}`,
  );
  assert(
    ["Rules", "Response sets", "Scripts"].every((label) =>
      result.ux.automationTools.some((tool) => tool.startsWith(label)),
    ) &&
      result.ux.autoResponseWorkspace === 1 &&
      result.ux.automationActivity === 1 &&
      result.ux.exactUrlFields === 1 &&
      result.ux.capturedResponsePrimary &&
      result.ux.scratchSecondary &&
      result.ux.trafficRowDragRemoved &&
      result.ux.firstMatchExplained &&
      result.ux.scratchEditorOpened &&
      result.ux.responseBodyRows === 12 &&
      result.ux.responseBodyResize === "vertical" &&
      result.ux.postHeaderFilterVisible &&
      result.ux.scratchEditorClosed &&
      result.ux.internalAutomationFields === 0,
    `automation surface lacks the discoverable ordered auto-response flow or exposes internals: ${JSON.stringify(result.ux)}`,
  );
  assert(
    result.ux.decodeSelected &&
      result.ux.noticeAvailable &&
      result.ux.sessionScrollerAvailable &&
      result.ux.callerColumn &&
      result.ux.brandIconLoaded &&
      result.ux.resizableLayout &&
      result.ux.proxyToggle,
    `expected inspection/setup affordances are missing: ${JSON.stringify(result.ux)}`,
  );
  assert(
    result.ux.unsavedPromptWorked &&
      result.ux.nativePatternMatched &&
      result.ux.nativePatternRejected &&
      result.ux.denseRuleList &&
      result.ux.computedEntityHeaders &&
      result.ux.sharedSwitchWorked &&
      result.ux.disabledPreserved &&
      result.ux.deleteUndoWorked,
    `native autoresponse editing, matching, pause or keyboard actions failed: ${JSON.stringify(result.ux)}`,
  );
  assert(result.startupMs < 10_000, `document startup exceeded 10 seconds: ${result.startupMs}`);

  if (keyRecoveryChecks) {
    result.keyRecovery = await evaluate(`(async () => {
      const shell = document.querySelector('app-shell');
      const settings = shell.shadowRoot.querySelector('settings-workspace');
      await settings.ready;
      const bootstrap = await window.__TAURI_INTERNALS__.invoke('desktop_bootstrap');
      if (!bootstrap.caKeyError?.includes('DPAPI') || !bootstrap.caKeyError.includes('unlikely to be recoverable')) throw new Error('The native DPAPI error did not explain recovery');
      await settings.setupCa();
      await shell.$whenRendered();await settings.$whenRendered();
      const notice = shell.shadowRoot.querySelector('.notice');
      const action = [...notice.querySelectorAll('button')].find(button=>button.textContent.trim()==='Reset certificate and set up again');
      if (!notice.textContent.includes('unlikely to be recoverable') || !action || settings.certificateReady || !settings.certificateRecovery) throw new Error('The inaccessible root did not offer explicit reset');
      action.focus();
      const rect = action.getBoundingClientRect();
      if (shell.shadowRoot.activeElement !== action || shell.shadowRoot.elementFromPoint(rect.x+rect.width/2,rect.y+rect.height/2)!==action) throw new Error('The recovery action is not reachable by keyboard and pointer');
      return {explanation:true,resetOffered:true,ready:false};
    })()`);
    const dialog = waitForEvent("Page.javascriptDialogOpening", 10_000);
    const canceledReset = evaluate(
      `(async()=>{await document.querySelector('app-shell').shadowRoot.querySelector('settings-workspace').resetCa();return true;})()`,
    );
    await dialog;
    await call("Page.handleJavaScriptDialog", { accept: false });
    await canceledReset;
    if (screenshotPath) {
      await writeFile(
        screenshotPath.replace(/\.png$/i, "-key-recovery.png"),
        Buffer.from(
          (await call("Page.captureScreenshot", { format: "png", captureBeyondViewport: false }))
            .data,
          "base64",
        ),
      );
    }
    result.keyRecovery.cancelPreservedMaterial = true;
  }

  result.hexViewer = await smokeHexViewer(evaluate, call);

  result.drainFeedback = await evaluate(`(async () => {
    const shell = document.querySelector('app-shell');
    const settings = shell.shadowRoot.querySelector('settings-workspace');
    const before = await window.__TAURI_INTERNALS__.invoke('app_status');
    try {
      settings.acceptAppStatus({...before, lifecycle: 'draining', summary: 'Finishing 2 active requests'});
      await settings.$whenRendered(); await shell.$whenRendered();
      const toggle = shell.shadowRoot.querySelector('proxy-toggle'); await toggle.$whenRendered();
      const button = toggle.querySelector('button');
      if (button.disabled || button.textContent.trim() !== 'Start proxy') throw new Error('Cannot resume from drain');
      if (!shell.shadowRoot.querySelector('.listener-status').textContent.includes('Finishing 2 active requests')) throw new Error('Drain progress is missing');
      return {resumeEnabled: true, activeWorkExplained: true};
    } finally {settings.acceptAppStatus(before); await settings.$whenRendered(); await shell.$whenRendered();}
  })()`);

  result.stoppedProxyBreakpoints = await evaluate(`(async () => {
    const shell = document.querySelector('app-shell');
    const root = shell.shadowRoot;
    const invoke = (command, payload) => window.__TAURI_INTERNALS__.invoke(command, payload);
    const before = await invoke('app_status');
    if (before.lifecycle !== 'stopped') throw new Error('breakpoint regression requires a stopped proxy');
    const saved = await invoke('breakpoint_rules');
    root.querySelector('a[data-view="breakpoints"]').click();
    await customElements.whenDefined('breakpoint-workspace');
    const waitFor = async (callback, message) => {
      const deadline = performance.now() + 10_000;
      for (;;) {
        const value = await callback();
        if (value) return value;
        if (performance.now() >= deadline) throw new Error(message);
      await new Promise((resolve) => setTimeout(resolve, 25));
    }
    };
    const rules = await waitFor(() => {
      const surface = root.querySelector('breakpoint-rules');
      return surface?.configuration && surface;
    }, 'breakpoint rules did not load');
    const button = (label) => [...rules.querySelectorAll('button')].find((candidate) =>
      candidate.textContent.trim() === label && candidate.getClientRects().length && !candidate.disabled
    );
    const toggle = async (accepting) => {
      const checkbox = await waitFor(() => {
        const control = root.querySelector('.breakpoint-admission input');
        return control && !control.disabled && control.checked !== accepting && control;
      }, 'Missing Pause new matches control');
      checkbox.click();
      await waitFor(async () => {
        if (rules.rulesError) throw new Error(rules.rulesError);
        const status = await invoke('breakpoint_status');
        return status.accepting === accepting && !status.paused.length;
      }, 'Breakpoint acceptance did not change');
    };
    try {
      if (!saved.rules.some((rule) => rule.enabled)) {
        root.querySelector('#breakpoint-rules-tab').click();
        (await waitFor(() => button('New rule'), 'Missing new breakpoint rule action')).click();
        const dialog = await waitFor(() => rules.querySelector('dialog[open]'), 'Breakpoint authoring did not open');
        const name = dialog.querySelector('#breakpoint-rule-name');
        name.value = 'Stopped proxy smoke';
        name.dispatchEvent(new Event('input', { bubbles: true }));
        const scope = [...dialog.querySelectorAll('select')].find(
          (input) => [...input.options].some((option) => option.value === 'all')
        );
        scope.value = 'all';
        scope.dispatchEvent(new Event('change', { bubbles: true }));
        (await waitFor(() => [...dialog.querySelectorAll('button[type=submit]')].find(button => !button.disabled), 'All-traffic rule draft could not be saved')).click();
        await waitFor(() => !dialog.open, 'Saving the breakpoint rule did not finish');
      }
      if (!(await invoke('breakpoint_status')).accepting) {
        await toggle(true);
      }
      for (let cycle = 0; cycle < 2; cycle += 1) {
        await toggle(false);
        await toggle(true);
      }
      const after = await invoke('app_status');
      if (after.lifecycle !== 'stopped' || after.listener !== null) throw new Error('Editing breakpoint rules started the proxy');
      return { cycles: 2, lifecycle: after.lifecycle, listener: after.listener };
    } finally {
      let current = await invoke('breakpoint_rules');
      if (saved.pauseNewMatches === false && current.pauseNewMatches !== false) {
        current = await invoke('stop_pausing_breakpoints');
      } else if (saved.pauseNewMatches !== false && current.pauseNewMatches === false && current.rules.some((rule) => rule.enabled)) {
        current = await invoke('resume_pausing_breakpoints');
      }
      if (current.revision !== saved.revision) {
        await invoke('save_breakpoint_rules', { expectedRevision: current.revision, rules: saved.rules, timeoutMs: saved.timeoutMs });
      }
      root.querySelector('a[data-view="traffic"]').click();
    }
  })()`);

  result.recordingDefaults = await evaluate(`(async()=>{
    const shell=document.querySelector('app-shell');shell.shadowRoot.querySelector('a[data-view="captures"]').click();
    await customElements.whenDefined('capture-workspace');
  const mountDeadline=performance.now()+10_000;
  while(!shell.shadowRoot.querySelector('capture-workspace')?.captureForm){
    if(performance.now()>=mountDeadline)throw new Error('Capture workspace did not mount');
    await new Promise(resolve=>setTimeout(resolve,25));
  }
    const workspace=shell.shadowRoot.querySelector('capture-workspace');await workspace.loadRecordingDefaults();
    const preference=await window.__TAURI_INTERNALS__.invoke('product_state');
    const input=workspace.captureForm.elements.namedItem('bodies');
    if((input.value==='bodies')!==preference.privacy.retainBodySamples)throw new Error('Recording did not honor saved body defaults');
    if(workspace.captureForm.elements.namedItem('quotaAmount')!==null)throw new Error('Recording still exposes an implicit quota');
    const before=input.value;const next=before==='bodies'?'headers':'bodies';const touched=workspace.bodyChoiceTouched;
    try {input.value=next;input.dispatchEvent(new Event('change',{bubbles:true}));await workspace.loadRecordingDefaults();if(input.value!==next)throw new Error('Recording defaults overwrote a draft');}
    finally {input.value=before;workspace.recordingContent=before;workspace.bodyChoiceTouched=touched;await workspace.$whenRendered();}
    shell.shadowRoot.querySelector('a[data-view="traffic"]').click();
    return {savedDefault:true,draftPreserved:true};
  })()`);
  result.captureTools = await evaluate(`(async()=>{
    const shell=document.querySelector('app-shell'),root=shell.shadowRoot;
    root.querySelector('a[data-view="captures"]').click();
    const captureDeadline=Date.now()+5000;
    while(shell.activeView!=='captures'){
      if(Date.now()>captureDeadline)throw new Error('Capture tools did not open');
      await new Promise(resolve=>setTimeout(resolve,20));
    }
    const workspace=root.querySelector('capture-workspace');
    const task=name=>Array.from(workspace.querySelectorAll('.capture-tabs button')).find(button=>button.textContent===name);
    task('Convert').click();await workspace.$whenRendered();
    const source=workspace.exportForm.elements.namedItem('source'),destination=workspace.exportForm.elements.namedItem('destination');
    if(source.value||destination.value)throw new Error('Conversion starts with a fictional path');
    workspace.exportForm.querySelector('button[type="submit"]').click();
    if(!source.validity.valueMissing||root.activeElement!==source||workspace.captureBusy)throw new Error('Empty conversion was not blocked at the source: '+JSON.stringify({missing:source.validity.valueMissing,focused:root.activeElement===source,busy:workspace.captureBusy,visible:source.getClientRects().length>0}));
    task('Export').click();await workspace.$whenRendered();
    if(source.getClientRects().length)throw new Error('Export still displays file conversion');
    const open=Array.from(workspace.querySelectorAll('button')).find(button=>button.textContent==='Open Traffic Files');
    const previousError=workspace.captureError;
    try {
      workspace.captureError='Capture status unavailable: native focus probe';await workspace.$whenRendered();
      workspace.querySelector('[aria-label="Dismiss capture error"]').click();
      if(root.activeElement!==open)throw new Error('Dismissing an Export error left focus hidden');
    } finally {workspace.captureError=previousError;await workspace.$whenRendered();}
    open.click();
    const deadline=Date.now()+5000;
    while(shell.activeView!=='traffic'||!shell.traffic.filesMenu.matches(':popover-open')){
      if(Date.now()>deadline)throw new Error('Export did not open Traffic Files');
      await new Promise(resolve=>setTimeout(resolve,20));
    }
    if(root.activeElement!==shell.traffic.filesMenuButton)throw new Error('Export navigation left focus hidden');
    shell.traffic.filesMenu.hidePopover();
    return {emptySource:true,emptyDestination:true,validation:true,trafficFiles:true,visibleFocus:true,exportErrorFocus:true};
  })()`);
  if (screenshotPath !== undefined) {
    const screenshot = await call("Page.captureScreenshot", {
      format: "png",
      captureBeyondViewport: false,
    });
    await writeFile(screenshotPath, Buffer.from(screenshot.data, "base64"));
    result.screenshot = screenshotPath;
    result.bufferControls = await evaluate(`(async () => {
      const shell=document.querySelector('app-shell');
      shell.shadowRoot.querySelector('a[data-view="settings"]').click();
      const settings=shell.shadowRoot.querySelector('settings-workspace');
      settings.showSettingsSection('preferences');await settings.$whenRendered();
      const entryChoice=settings.settingsForm.elements.namedItem('limitEntries');
      const entryMaximum=settings.settingsForm.elements.namedItem('maxEntries');
      const originalEntryChoice=entryChoice.checked;
      entryChoice.checked=true;entryChoice.dispatchEvent(new Event('change',{bubbles:true}));await settings.$whenRendered();
      entryMaximum.scrollIntoView({block:'center'});entryMaximum.focus();
      const entryRect=entryMaximum.getBoundingClientRect();
      if(entryMaximum.disabled||settings.getRootNode().activeElement!==entryMaximum||settings.getRootNode().elementFromPoint(entryRect.x+entryRect.width/2,entryRect.y+entryRect.height/2)!==entryMaximum)throw new Error('Live-entry control was not reachable');
      entryChoice.checked=originalEntryChoice;entryChoice.dispatchEvent(new Event('change',{bubbles:true}));await settings.$whenRendered();
      const select=settings.settingsForm.elements.namedItem('bufferMode');
      const size=settings.settingsForm.elements.namedItem('bufferSize');
      const original=select.value;
      select.value='custom';select.dispatchEvent(new Event('change',{bubbles:true}));await settings.$whenRendered();
      size.scrollIntoView({block:'center'});
      const rect=size.getBoundingClientRect();
      const reachable=settings.getRootNode().elementFromPoint(rect.x+rect.width/2,rect.y+rect.height/2)===size;
      const status=await window.__TAURI_INTERNALS__.invoke('buffer_status');
      if(!reachable||status.storage!=='memory'||original!=='automatic'||status.maxBytes!==null||status.evictionThreshold!==Math.floor(status.installedRam/2))throw new Error('Memory buffer configuration or reachability failed');
      size.focus();if(settings.getRootNode().activeElement!==size)throw new Error('Buffer input focus failed');
      select.value=original;select.dispatchEvent(new Event('change',{bubbles:true}));await settings.$whenRendered();
      await settings.loadSettings();
      settings.querySelector('.settings-content').scrollTop=0;
      return {reachable,storage:status.storage,maxBytes:status.maxBytes,evictionThreshold:status.evictionThreshold,installedRam:status.installedRam};
    })()`);
    const settingsScreenshot = await call("Page.captureScreenshot", {
      format: "png",
      captureBeyondViewport: false,
    });
    await writeFile(
      screenshotPath.replace(/\.png$/i, "-settings.png"),
      Buffer.from(settingsScreenshot.data, "base64"),
    );
    await evaluate(
      `document.querySelector('app-shell').shadowRoot.querySelector('a[data-view="traffic"]').click()`,
    );
    result.passwordControls = await evaluate(`(async () => {
      const shell=document.querySelector('app-shell');const traffic=shell.traffic;
      traffic.showSaveTrace();globalThis.__passwordProbe=traffic.promptTracePassword('Encrypt saved trace',true);
      await shell.$whenRendered();
      const password=shell.passwordForm.elements.namedItem('password');
      const confirm=shell.passwordForm.elements.namedItem('confirmPassword');
      password.value='test-password';confirm.value='different';shell.passwordForm.requestSubmit();await shell.$whenRendered();
      if(shell.passwordError!=='The passwords do not match.'||password.type!=='password')throw new Error('Password masking or confirmation failed '+JSON.stringify({error:shell.passwordError,type:password.type,confirmDisabled:confirm.disabled,mode:shell.passwordConfirm}));
      const rect=shell.passwordDialog.getBoundingClientRect();
      const reachable=[...shell.passwordForm.querySelectorAll('input,button')].filter(element=>!element.disabled&&element.getBoundingClientRect().width).every(element=>{const box=element.getBoundingClientRect();return box.top>=0&&box.bottom<=innerHeight;});
      if(!reachable)throw new Error('Password controls escaped the viewport');
      return {masked:true,confirmedMismatch:true,reachable,width:rect.width};
    })()`);
    await writeFile(
      screenshotPath.replace(/\.png$/i, "-password.png"),
      Buffer.from(
        (await call("Page.captureScreenshot", { format: "png", captureBeyondViewport: false }))
          .data,
        "base64",
      ),
    );
    await call("Emulation.setDeviceMetricsOverride", {
      width: 800,
      height: 600,
      deviceScaleFactor: 1,
      mobile: false,
    });
    await writeFile(
      screenshotPath.replace(/\.png$/i, "-password-compact.png"),
      Buffer.from(
        (await call("Page.captureScreenshot", { format: "png", captureBeyondViewport: false }))
          .data,
        "base64",
      ),
    );
    await evaluate(
      `(async()=>{const shell=document.querySelector('app-shell');const input=shell.passwordForm.elements.namedItem('confirmPassword');input.value='test-password';shell.passwordForm.requestSubmit();if(await globalThis.__passwordProbe!=='test-password')throw new Error('Confirmed password was lost');delete globalThis.__passwordProbe;if(shell.passwordForm.elements.namedItem('password').value)throw new Error('Password was not cleared');const canceled=shell.traffic.promptTracePassword('Open encrypted trace');shell.cancelTracePassword();if(await canceled!==null)throw new Error('Cancel did not resolve the password request');shell.traffic.closeSaveTrace();})()`,
    );
    await call("Emulation.clearDeviceMetricsOverride");
  }
  if (invalidTracePath !== undefined) {
    await evaluate(
      `(() => {const shell=document.querySelector('app-shell');globalThis.__importFailureProbe=shell.traffic.importTrace(${JSON.stringify(invalidTracePath)});})()`,
    );
    result.importFailure = await evaluate(`(async()=>{
      const shell=document.querySelector('app-shell'),dialog=shell.errorDialog,deadline=performance.now()+10000;
      while(!dialog.open){if(performance.now()>deadline)throw new Error('Import error dialog did not open');await new Promise(resolve=>setTimeout(resolve,25));}
      const close=dialog.querySelector('button');
      if(shell.errorTitle!=='Import failed'||!shell.errorMessage.includes('capture magic is invalid')||!shell.errorMessage.includes('Traffic is unchanged'))throw new Error('Import failure details were lost');
      if(!dialog.matches(':modal')||shell.shadowRoot.activeElement!==close)throw new Error('Import failure was not modal or focused');
      return {modal:true,details:true,focused:true};
    })()`);
    if (screenshotPath)
      await writeFile(
        screenshotPath.replace(/\.png$/i, "-import-error.png"),
        Buffer.from(
          (await call("Page.captureScreenshot", { format: "png", captureBeyondViewport: false }))
            .data,
          "base64",
        ),
      );
    await call("Emulation.setDeviceMetricsOverride", {
      width: 760,
      height: 520,
      deviceScaleFactor: 1,
      mobile: false,
    });
    await evaluate(
      `(() => {const shell=document.querySelector('app-shell'),dialog=shell.errorDialog,close=dialog.querySelector('button'),rect=close.getBoundingClientRect(),bounds=dialog.getBoundingClientRect();if(bounds.width>innerWidth||bounds.height>innerHeight||shell.shadowRoot.elementFromPoint(rect.x+rect.width/2,rect.y+rect.height/2)!==close)throw new Error('Compact import dialog controls are unreachable');})()`,
    );
    if (screenshotPath)
      await writeFile(
        screenshotPath.replace(/\.png$/i, "-import-error-compact.png"),
        Buffer.from(
          (await call("Page.captureScreenshot", { format: "png", captureBeyondViewport: false }))
            .data,
          "base64",
        ),
      );
    await call("Input.dispatchKeyEvent", {
      type: "keyDown",
      key: "Escape",
      code: "Escape",
      windowsVirtualKeyCode: 27,
    });
    await call("Input.dispatchKeyEvent", {
      type: "keyUp",
      key: "Escape",
      code: "Escape",
      windowsVirtualKeyCode: 27,
    });
    await evaluate(
      `(async()=>{await globalThis.__importFailureProbe;delete globalThis.__importFailureProbe;const shell=document.querySelector('app-shell'),traffic=shell.traffic;if(shell.errorDialog.open||traffic.filesMenuButton.getRootNode().activeElement!==traffic.filesMenuButton)throw new Error('Import dialog did not close and restore focus');const dismiss=traffic.querySelector('[aria-label="Dismiss import message"]');dismiss.click();await traffic.$whenRendered();if(traffic.importStatus)throw new Error('Import message was not dismissible');})()`,
    );
    await call("Emulation.clearDeviceMetricsOverride");
  }
  if (automationScreenshotPath !== undefined) {
    const automationLayout = await evaluate(`(() => {
      const shell = document.querySelector('app-shell');
      shell.shadowRoot.querySelector('a[data-view="automation"]').click();
      const notice = shell.shadowRoot.querySelector('.notice');
      const view=shell.shadowRoot.querySelector('#automation');const priorScrollTop=view.scrollTop;view.scrollTop=0;
      return {
        priorScrollTop,
        documentScrollTop: document.scrollingElement.scrollTop,
        noticeHidden: notice.hidden,
        noticeText: notice.textContent.trim(),
        topbarTop: shell.shadowRoot.querySelector('.topbar').getBoundingClientRect().top,
        topbarHeight: shell.shadowRoot.querySelector('.topbar').getBoundingClientRect().height
      };
    })()`);
    await new Promise((resolve) => setTimeout(resolve, 250));
    const screenshot = await call("Page.captureScreenshot", {
      format: "png",
      captureBeyondViewport: false,
    });
    await writeFile(automationScreenshotPath, Buffer.from(screenshot.data, "base64"));
    await evaluate(
      "document.querySelector('app-shell').shadowRoot.querySelector('#automation').scrollTop=" +
        JSON.stringify(automationLayout.priorScrollTop),
    );
    result.automationScreenshot = automationScreenshotPath;
    result.automationLayout = automationLayout;
    await evaluate(
      `(() => document.querySelector('app-shell').shadowRoot.querySelector('a[data-view="traffic"]').click())()`,
    );
  }

  const accessibility = await call("Accessibility.getFullAXTree");
  const unnamedAxControls = accessibility.nodes.filter(
    (node) =>
      ["button", "textbox", "combobox", "link", "checkbox"].includes(node.role?.value) &&
      !(node.name?.value ?? "").trim(),
  );
  assert(
    unnamedAxControls.length === 0,
    `accessibility tree contains unnamed controls: ${JSON.stringify(unnamedAxControls)}`,
  );

  await call("Emulation.setEmulatedMedia", {
    media: "screen",
    features: [
      { name: "forced-colors", value: "active" },
      { name: "prefers-reduced-motion", value: "reduce" },
    ],
  });
  const contrast = await evaluate(`(() => {
    const root = document.querySelector('app-shell').shadowRoot;
    const panel = root.querySelector('.rail');
    const button = root.querySelector('button');
    return {
      panelBorder: getComputedStyle(panel).borderRightStyle,
      transition: getComputedStyle(button).transitionDuration
    };
  })()`);
  assert(contrast.panelBorder !== "none", "forced-colors removed panel boundaries");
  assert(contrast.transition === "0s", `reduced motion still animates: ${contrast.transition}`);

  await call("Emulation.setEmulatedMedia", {
    media: "screen",
    features: [{ name: "prefers-color-scheme", value: "dark" }],
  });
  const darkCanvas = await evaluate(`(() => {
    const shell = document.querySelector('app-shell');
    shell.dataset.theme = 'system';
    return getComputedStyle(shell).getPropertyValue('--canvas').trim();
  })()`);
  await call("Emulation.setEmulatedMedia", {
    media: "screen",
    features: [{ name: "prefers-color-scheme", value: "light" }],
  });
  const lightCanvas = await evaluate(
    `(() => getComputedStyle(document.querySelector('app-shell')).getPropertyValue('--canvas').trim())()`,
  );
  assert(
    darkCanvas !== lightCanvas,
    `system color scheme did not change application palette: ${darkCanvas}`,
  );
  result.systemTheme = { darkCanvas, lightCanvas };

  await call("Emulation.setDeviceMetricsOverride", {
    width: 760,
    height: 520,
    deviceScaleFactor: 2,
    mobile: false,
  });
  const scaled = await evaluate(`(() => {
    const root = document.querySelector('app-shell').shadowRoot;
    const heading = root.querySelector('h1');
    const originalHeading = heading.textContent;
    try {
      heading.textContent = 'Inspect localized traffic safely — '.repeat(8);
      const presentedControls=[...root.querySelectorAll('.app-view[data-active] button, .topbar button, .app-footer button')]
        .filter(button=>!button.closest('[hidden]')
          && !(button.closest('dialog') && !button.closest('dialog').open)
          && !(button.closest('message-inspector') && getComputedStyle(button.closest('message-inspector')).display==='none')
          && !(button.closest('[popover]') && !button.closest('[popover]').matches(':popover-open')));
      return {
        viewport: document.documentElement.clientWidth,
        shellWidth: root.querySelector('.shell').getBoundingClientRect().width,
        headingHeight: heading.getBoundingClientRect().height,
        controlsVisible: presentedControls.every(button=>button.getBoundingClientRect().height>0),
        invisibleControls: presentedControls.filter(button=>button.getBoundingClientRect().height<=0).map(button=>button.textContent?.trim()),
        rootScroll: document.documentElement.scrollHeight - document.documentElement.clientHeight
      };
    } finally {
      heading.textContent = originalHeading;
    }
  })()`);
  assert(
    scaled.shellWidth <= scaled.viewport + 1,
    `200% DPI shell overflow: ${JSON.stringify(scaled)}`,
  );
  assert(
    scaled.headingHeight > 0 && scaled.controlsVisible,
    `long localized text hid interactive UI: ${JSON.stringify(scaled)}`,
  );
  assert(scaled.rootScroll <= 1, `200% DPI introduced root scrolling: ${JSON.stringify(scaled)}`);
  await call("Emulation.clearDeviceMetricsOverride");
  await call("Emulation.setEmulatedMedia", { media: "screen", features: [] });

  const heapSamples = [];
  const sampleHeap = async (phase) => {
    const metrics = await call("Performance.getMetrics"),
      bytes = metrics.metrics.find((metric) => metric.name === "JSHeapUsedSize")?.value;
    heapSamples.push({ phase, bytes: bytes ?? null });
    return bytes ?? Number.POSITIVE_INFINITY;
  };
  await sampleHeap("Before status soak");
  const soakStartedAt = performance.now();
  const reportSoakProgress = () => {
    const elapsed = (performance.now() - soakStartedAt) / 60_000;
    const remaining = Math.max(0, soakMinutes - elapsed);
    process.stdout.write(
      `[${new Date().toISOString()}] WebView soak: ${elapsed.toFixed(1)} min elapsed, approximately ${remaining.toFixed(1)} min remaining (target ${soakMinutes} min).\n`,
    );
  };
  if (soakMinutes > 0) reportSoakProgress();
  const soakProgressTimer = soakMinutes > 0 ? setInterval(reportSoakProgress, 60_000) : undefined;
  let soak;
  try {
    soak = await evaluate(`(async () => {
    const shell = document.querySelector('app-shell');
    const deadline = performance.now() + ${Math.round(soakMinutes * 60_000)};
    const minimumIterations = ${soakMinutes === 0 ? 100 : 1};
    let iterations = 0;
    do {
      await shell.refreshStatus();
      if (iterations % 20 === 0) await shell.shadowRoot.querySelector('traffic-workspace').refreshSessions();
      iterations += 1;
      if (deadline > performance.now()) await new Promise((resolve) => setTimeout(resolve, 100));
    } while (iterations < minimumIterations || performance.now() < deadline);
    return { iterations };
    })()`);
  } finally {
    if (soakProgressTimer !== undefined) clearInterval(soakProgressTimer);
  }
  if (soakMinutes > 0) {
    process.stdout.write(
      `[${new Date().toISOString()}] WebView soak duration complete: ${((performance.now() - soakStartedAt) / 60_000).toFixed(1)} min elapsed.\n`,
    );
  }
  // Bound the status workload before unrelated native inventories and editor
  // probes change the fixture footprint. The final warmed-workload gate in
  // smoke-desktop-memory.mjs also runs after those probes, with its 64 MiB cap.
  const heap = await sampleHeap("After status soak"),
    heapLimitMiB = 104,
    heapLimitBytes = heapLimitMiB * 1024 * 1024;
  if (heap >= heapLimitBytes) {
    // Collection adds diagnostics; the original raw sample determines the result.
    const collected = await call("HeapProfiler.collectGarbage")
      .then(() => call("Performance.getMetrics"))
      .catch(() => null);
    const retained =
      collected?.metrics.find((metric) => metric.name === "JSHeapUsedSize")?.value ?? null;
    process.stderr.write(
      `Heap failure context: ${JSON.stringify({ rawHeapBytes: heap, afterCollectionBytes: retained, samples: heapSamples })}\n`,
    );
  }
  assert(
    heap < heapLimitBytes,
    `bounded status soak exceeded ${heapLimitMiB} MiB JS heap: ${heap}`,
  );
  result.soak = { ...soak, minutes: soakMinutes, finalHeapBytes: heap, heapLimitBytes };
  result.networkSettings = await smokeNetworkSettings(call, evaluate, screenshotPath);
  await sampleHeap("Network settings");
  result.processInspection = await smokeProcessInspection(call, evaluate, screenshotPath);
  await sampleHeap("Process inspection");
  result.scriptHelp = await smokeScriptHelp(call, evaluate, screenshotPath);
  await sampleHeap("Script help");
  result.mcp = await smokeMcp(call, evaluate, screenshotPath);
  result.extensions = await smokeExtensions(call, evaluate, screenshotPath, visualizerTracePath);
  await sampleHeap("Extensions");
  result.about = await smokeAbout(call, evaluate, screenshotPath);
  result.buildInfo = await smokeBuildInfo(call, evaluate, screenshotPath);
  result.autoResponseFiles = await smokeAutoResponseFiles(call, evaluate, screenshotPath);
  result.autoResponseDragging = await smokeAutoResponseDragging(call, evaluate, screenshotPath);
  await sampleHeap("Response files and dragging");
  result.loopback = await smokeLoopback(call, evaluate, screenshotPath);
  await sampleHeap("Loopback inventory");
  result.userAgent = await smokeUserAgent(call, evaluate, screenshotPath);
  result.streams = await smokeStreams(call, evaluate, screenshotPath);
  await sampleHeap("User agent and streams");
  result.automationEditing = await smokeAutomationEditing(
    call,
    evaluate,
    screenshotPath,
    waitForEvent,
  );
  await sampleHeap("Automation editing");
  result.bodyEditor = await smokeBodyEditor(call, evaluate, screenshotPath);
  await sampleHeap("Body editor");
  result.traceExportDialog = await evaluate(`(async()=>{
    const workspace=document.querySelector('app-shell').traffic,dialog=workspace.saveTraceDialog;
    const wait=async(condition)=>{const deadline=Date.now()+10000;while(!condition()){if(Date.now()>deadline)throw new Error('Native export dialog lifecycle timed out');await new Promise(resolve=>setTimeout(resolve,25));}};
    try {
      workspace.showSaveTrace();await wait(()=>!workspace.exportReviewBusy);
      let closed=false;dialog.addEventListener('close',()=>{closed=true;},{once:true});
      workspace.closeSaveTrace();workspace.showSaveTrace();
      await wait(()=>closed&&!workspace.exportReviewBusy);
      if(!dialog.open||!workspace.saveTraceOpen||!workspace.exportReviewId||dialog.querySelector('button[type="submit"]').disabled)throw new Error('A queued native close event disabled the reopened export dialog');
      if(!dialog.contains(dialog.getRootNode().activeElement))throw new Error('A queued native close event moved focus out of the reopened export dialog');
      closed=false;dialog.addEventListener('close',()=>{closed=true;},{once:true});workspace.closeSaveTrace();await wait(()=>closed);
      if(workspace.saveTraceOpen||workspace.exportReviewId)throw new Error('Closing the native export dialog did not clear its review');
      return {reopenKeepsReview:true,reopenKeepsFocus:true,closeClearsReview:true};
    } finally {if(dialog.open)workspace.closeSaveTrace();}
  })()`);
  result.memory = { finalHeapBytes: await sampleHeap("After functional checks"), heapSamples };
  assert(browserErrors.length === 0, `browser errors: ${JSON.stringify(browserErrors)}`);

  process.stdout.write(`${JSON.stringify(result, null, 2)}\n`);
} finally {
  socket.close();
}

function call(method, params = {}) {
  const id = nextId;
  nextId += 1;
  return new Promise((resolve, reject) => {
    pending.set(id, { method, resolve, reject });
    socket.send(JSON.stringify({ id, method, params }));
  });
}

function waitForEvent(method, timeoutMilliseconds) {
  return new Promise((resolve, reject) => {
    const waiter = { resolve, reject };
    const waiters = eventWaiters.get(method) ?? [];
    waiters.push(waiter);
    eventWaiters.set(method, waiters);
    setTimeout(() => {
      const current = eventWaiters.get(method) ?? [];
      const index = current.indexOf(waiter);
      if (index >= 0) {
        current.splice(index, 1);
        reject(new Error(`timed out waiting for ${method}`));
      }
    }, timeoutMilliseconds);
  });
}

async function evaluate(expression) {
  const response = await call("Runtime.evaluate", {
    expression,
    awaitPromise: true,
    returnByValue: true,
  });
  if (response.exceptionDetails !== undefined) {
    throw new Error(
      response.exceptionDetails.exception?.description ?? response.exceptionDetails.text,
    );
  }
  return response.result.value;
}

function assert(condition, message) {
  if (!condition) {
    throw new Error(message);
  }
}
