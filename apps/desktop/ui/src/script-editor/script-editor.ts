import "../draft-status/draft-status.js";
import {
  captureFocus,
  captureRenderScope,
  renderPresentation,
  trackScrollInput,
} from "../rendering.js";
import "../script-diagnostics/script-diagnostics.js";
import type { DebugSessionInfo } from "../debugger-workspace/models.js";
import type { UnlistenFn } from "@tauri-apps/api/event";
import { listenInWindow } from "../native-events.js";
import {
  errorEvidence,
  type DeveloperEvidence,
  type LogRun,
} from "../script-diagnostics/models.js";
import initialState from "../initial-state.json";
import "../editor-surface/editor-surface.js";
import "../header-editor/header-editor.js";
import type { HeaderEditor, HeaderChangeDetail } from "../header-editor/header-editor.js";
import { attr, observable } from "@microsoft/webui-framework";
import { invoke } from "@tauri-apps/api/core";
import { WorkspaceElement } from "../workspace-element.js";
import type {
  ScriptDraft,
  ScriptParameter,
  ScriptStatus,
  ScriptCandidate,
  ScriptLanguage,
  ScriptRuntimeStatus,
  SelectedResponse,
} from "../models.js";
import { describeError, optionalText } from "../utilities.js";
import {
  activeDraft,
  authoringDraft,
  editingDraft,
  scriptFingerprint,
  scriptExecutionFingerprint,
  scriptSettings,
} from "./script-state.js";
import type { EditorSurface } from "../editor-surface/editor-surface.js";
import type * as Monaco from "monaco-editor/editor/editor.api";
import { loadMonaco, waitForStyles } from "../editor-runtime.js";
import { handlers, handlerInsertion, type HandlerName, type ScriptAnalysis } from "./handlers.js";

interface ScriptHelpSection {
  id: string;
  title: string;
  paragraphs: string[];
  phases: Array<{ handler: string; input: string; decisions: string }>;
  examples: Array<{ title: string; settings: string; code: string }>;
}
interface ScriptHelp {
  apiRevision: number;
  failureCategories: string[];
  sections: ScriptHelpSection[];
}
const handlerContracts = handlers.map((item) => [item.name, item.contract] as const);
const handlerContractSource = [
  'import * as script from "./main";',
  'import type * as api from "transmog:api";',
  "type Export<K extends string> = K extends keyof typeof script ? (typeof script)[K] : never;",
  ...handlerContracts.map(
    ([handler, contract]) => `const ${handler}: api.${contract} = null! as Export<"${handler}">;`,
  ),
].join("\n");
function trafficScope(draft: ScriptDraft): string {
  const filters = draft.prefilter;
  const scope = [
    filters.method || "all methods",
    filters.host || "all hosts",
    filters.pathPrefix ? `path starts with ${filters.pathPrefix}` : "all paths",
  ];
  if (draft.handlers.includes("onRequestBody")) {
    scope.push(
      `request bodies: ${draft.requestBodyFilter.contentTypes.join(", ") || "all media types"}`,
    );
  }
  if (draft.handlers.includes("onResponseBody") || draft.handlers.includes("onResponseChunk")) {
    const body = draft.responseBodyFilter;
    scope.push(
      `response bodies: ${body.contentTypes.join(", ") || "all media types"}; ${body.statuses.join(", ") || "all statuses"}; ${body.includeLocal ? "including" : "excluding"} local responses`,
    );
  }
  return scope.join(" · ");
}
interface ParameterRow {
  id: number;
  name: string;
  type: "string" | "boolean" | "integer";
  label: string;
  defaultValue: string;
  override: string;
  useDefault: boolean;
  choices: string;
  min: string;
  max: string;
}
interface ValidatedDraft {
  token: ScriptCandidate;
  draft: ScriptDraft;
  version: number;
}

export class ScriptEditor extends WorkspaceElement {
  @observable newScriptDraft = true;
  @observable sourceEmpty = true;
  @observable handlerMenuOpen = false;
  @observable handlerGroups: Array<{
    label: string;
    items: Array<{ name: HandlerName; label: string; action: string }>;
  }> = [];
  @observable handlerHint = "";
  @observable handlerSetting = "";
  handlerButton!: HTMLButtonElement;
  handlerMenu!: HTMLDivElement;
  sampleButton!: HTMLButtonElement;
  private helpOpener: HTMLElement | null = null;
  private helpEpoch = 0;
  private sourceAnalysis: ScriptAnalysis | null = null;
  private readonly analysisCache = new Map<string, ScriptAnalysis>();
  private analyzedSource = "";
  private analyzedLanguage = "";
  private reviewHandlers: HandlerName[] = [];
  private sourceEdited = false;
  private choosingHandler = false;
  @attr theme = "system";
  @attr({ mode: "boolean" }) active = false;
  @observable selection: SelectedResponse | null = null;
  @observable apiRevision = 0;
  @observable failureCategories: string[] = [];
  @observable helpSections: ScriptHelpSection[] = [];
  @observable helpSearch = "";
  @observable draftScope = "Loading filters…";
  private allHelpSections: ScriptHelpSection[] = [];
  scriptHelpDialog!: HTMLDialogElement;
  scriptHelpButton!: HTMLButtonElement;
  scriptHelpSearch!: HTMLInputElement;
  scriptHelpContent!: HTMLDivElement;
  scriptApiEditor?: HTMLDivElement;
  private apiReferenceEditor: Monaco.editor.IStandaloneCodeEditor | null = null;
  private apiReferenceModel: Monaco.editor.ITextModel | null = null;
  private apiReferenceViewState: Monaco.editor.ICodeEditorViewState | null = null;
  private apiReferenceQuery: string | null = null;
  @observable language: ScriptLanguage = "typescript";
  @observable reviewingTypeScript = false;
  @observable authoringStatus = "";
  @observable bodyProcessing = "";
  @observable buildInfo = "No successful build yet.";
  @observable sourceAlignment = "";
  private lastBuild: ScriptStatus["built"][number] | null = null;
  @observable sourceLabel = "TypeScript source";
  @observable diffLabel = "Active (left) and draft (right)";
  @observable returnReady = false;
  @observable canResume = false;
  @observable runtimeIssue = "";
  @observable appliedBuildText = "No applied build.";
  @observable historyEntries: Array<{ index: number; label: string; source: string }> = [];
  @observable canUndoHistoryRemoval = false;
  @observable historyOpen = false;
  @observable conflictVisible = false;
  @observable conflictReviewed = false;
  @observable canUndoSavedLoad = false;
  @observable typeScriptIssues: Array<{ line: number; column: number; message: string }> = [];
  @observable typeScriptIssue = false;
  private javascriptHistory: string[] = [];
  private removedHistorySource: string | null = null;
  private conflictSaved: ScriptDraft | null = null;
  private previousConflictDraft: ScriptDraft | null = null;
  private appliedRevision: number | null = null;
  private runtimeTimer: ReturnType<typeof setTimeout> | null = null;
  private returnToExpandedSource = false;
  @observable retainedSource: string | null = null;
  private reviewJavascript = "";
  private returnVersion = -1;
  private diagnosticsVersion = 0;
  @observable scriptBusy = false;
  @observable scriptReady = false;
  @observable scriptDirty = false;
  @observable scriptUnapplied = true;
  @observable scriptActive = false;
  @observable activeScriptText = "Paused";
  @observable scriptText = initialState.scriptText;
  @observable statusKind = "";
  @observable editorLoaded = initialState.editorLoaded;
  @observable diffVisible = initialState.diffVisible;
  @observable diffStale = false;
  @observable activeSettings = "";
  @observable draftSettings = "";
  @observable testHandlers: Array<{ name: string }> = [{ name: "onRequestHead" }];
  @observable parameterRows: ParameterRow[] = [];
  private nextParameterId = 0;
  @observable settingsError = "";
  @observable testResult = "";
  @observable testEvidence = "";
  @observable sandboxDetails: DeveloperEvidence[] = [];
  @observable runtimeDetails: DeveloperEvidence[] = [];
  @observable operationDetails: DeveloperEvidence[] = [];
  @observable testOutdated = false;
  @observable debugInfo: DebugSessionInfo | null = null;
  @observable debugOutdated = false;
  @observable debugPolicy = "uncaught";
  private debuggerUnlisten: UnlistenFn | null = null;
  private readonly debugSessions = new Set<string>();
  debugMenuButton!: HTMLButtonElement;
  debugMenu!: HTMLDivElement;
  @observable testMode = "callback";
  @observable testFailure = "Upstream";
  @observable scenarioOutcome = "response";
  @observable testStream = false;
  @observable scenarioHeaders = "";
  @observable streamTimeline: Array<{
    index: number;
    time: string;
    input: string;
    action: string;
    headers: string;
  }> = [];
  scriptScenarioOutcome!: HTMLSelectElement;
  scriptScenarioResponseBody!: HTMLTextAreaElement;
  scriptScenarioDuration!: HTMLInputElement;
  scriptScenarioProtocol!: HTMLSelectElement;
  scriptScenarioChunkSizes!: HTMLInputElement;
  scriptScenarioChunkDelay!: HTMLInputElement;
  scriptTestEnd!: HTMLInputElement;
  scriptTestHeaderEdits!: HTMLInputElement;
  scriptTestUrl!: HTMLInputElement;
  scriptTestMethod!: HTMLInputElement;
  scriptTestHeaders!: HeaderEditor;
  scriptTestBody!: HTMLTextAreaElement;
  scriptTestResponseHeaders!: HeaderEditor;
  scriptTestStatus!: HTMLInputElement;
  scriptTestLocal!: HTMLInputElement;
  scriptTestFailure!: HTMLSelectElement;
  scriptTestHandler!: HTMLSelectElement;
  sourceMenu!: HTMLDivElement;
  sourceButton!: HTMLButtonElement;
  monacoStyles!: HTMLLinkElement;
  scriptForm!: HTMLFormElement;
  scriptEditor!: HTMLDivElement;
  scriptDiffEditor!: HTMLDivElement;
  private editVersion = 0;
  private testVersion = 0;
  private savedFingerprint = "";
  private savedDraft: ScriptDraft | null = null;
  private initialDraft: ScriptDraft | null = null;
  private activeFingerprint = "";
  private loadedDraft: ScriptDraft | null = null;
  private sourceEditor: Monaco.editor.IStandaloneCodeEditor | null = null;
  private draftModel: Monaco.editor.ITextModel | null = null;
  private handlerContractModel: Monaco.editor.ITextModel | null = null;
  private revisionDiff: Monaco.editor.IStandaloneDiffEditor | null = null;
  private diffModels: Monaco.editor.ITextModel[] = [];
  private diffViewModel: Monaco.editor.IDiffEditorViewModel | null = null;
  private candidate: ValidatedDraft | null = null;
  private scriptRevision = 1;
  private loading: Promise<void> | null = null;
  private monaco: typeof Monaco | null = null;
  private declarationsDisposable: Monaco.IDisposable | null = null;
  private javascriptDeclarationsDisposable: Monaco.IDisposable | null = null;
  private readonly systemTheme = window.matchMedia("(prefers-color-scheme: dark)");
  private readonly forcedColors = window.matchMedia("(forced-colors: active)");
  private readonly systemThemeChanged = (): void => {
    this.themeChanged();
  };

  async openScriptHelp(sample = false): Promise<void> {
    ++this.helpEpoch;
    this.helpOpener = sample ? this.sampleButton : this.scriptHelpButton;
    if (sample) {
      this.helpSearch = "Explore the API without changing traffic";
      this.updateHelpSections();
    }
    const current = await renderPresentation(this, () => [
      this.helpEpoch,
      this.active,
      this.helpSections,
    ]);
    if (!current() || !this.active) {
      return;
    }
    this.scriptHelpDialog.showModal();
    this.syncApiReference();
    this.scriptHelpSearch.focus();
  }
  scriptHelpKeyboard(event: KeyboardEvent): void {
    event.stopPropagation();
    if (event.key === "Escape" && !event.isComposing) {
      event.preventDefault();
      this.closeScriptHelp();
    }
  }
  closeScriptHelp(): void {
    this.helpEpoch++;
    this.disposeApiReference();
    this.scriptHelpDialog?.close();
  }
  scriptHelpClosed(): void {
    if (this.scriptHelpDialog.open) {
      return;
    }
    this.disposeApiReference();
    if (this.active && this.isConnected) {
      const opener = this.helpOpener?.getClientRects().length
        ? this.helpOpener
        : this.scriptHelpButton;
      opener.focus();
    }
  }
  async searchScriptHelp(event: Event): Promise<void> {
    this.helpSearch = (event.target as HTMLInputElement).value;
    await this.filterScriptHelp();
  }
  private async filterScriptHelp(): Promise<void> {
    this.updateHelpSections();
    const current = captureRenderScope(this, () => [
        this.helpEpoch,
        this.helpSections,
        this.active,
      ]),
      reading = trackScrollInput(this.scriptHelpContent);
    try {
      await this.$whenRendered();
      if (!current() || !this.scriptHelpDialog.open || !reading.unchanged()) {
        return;
      }
      this.scriptHelpContent.scrollTop = 0;
      this.syncApiReference(undefined, true);
    } finally {
      reading.dispose();
    }
  }
  private updateHelpSections(): void {
    const terms = this.helpSearch.toLocaleLowerCase().split(/\s+/).filter(Boolean);
    this.helpSections = this.allHelpSections.filter((section) => {
      const text = [
        section.title,
        ...section.paragraphs,
        ...section.phases.flatMap((phase) => [phase.handler, phase.input, phase.decisions]),
        ...section.examples.flatMap((example) => [example.title, example.settings, example.code]),
        ...(section.id === "evidence" ? this.failureCategories : []),
      ];
      const searchable = text.join(" ").toLocaleLowerCase();
      return terms.every((term) => searchable.includes(term));
    });
  }
  syncApiReference(sectionId?: string, search = false): void {
    if (sectionId && sectionId !== "api-reference") {
      return;
    }
    const host = this.scriptApiEditor;
    if (!this.scriptHelpDialog.open || !host?.isConnected || !host.closest("details")?.open) {
      this.disposeApiReference();
      return;
    }
    if (this.apiReferenceEditor?.getDomNode()?.parentElement !== host) {
      this.disposeApiReference();
    }
    if (!this.apiReferenceEditor && this.monaco) {
      const declarations = this.allHelpSections.find((section) => section.id === "api-reference")!
        .examples[0]!.code;
      // Share the extra library's URI so the language service sees one declaration file.
      this.apiReferenceModel = this.monaco.editor.createModel(
        declarations,
        "typescript",
        this.monaco.Uri.parse(`file:///transmog-script-api/v${this.apiRevision}.d.ts`),
      );
      this.apiReferenceEditor = this.monaco.editor.create(host, {
        model: this.apiReferenceModel,
        readOnly: true,
        domReadOnly: true,
        automaticLayout: true,
        accessibilitySupport: "on",
        ariaLabel: "Full transmog:api reference",
        minimap: { enabled: false },
        renderValidationDecorations: "off",
        scrollBeyondLastLine: false,
        wordWrap: "on",
        tabFocusMode: true,
        theme: this.monacoTheme(),
      });
      if (this.apiReferenceViewState) {
        this.apiReferenceEditor.restoreViewState(this.apiReferenceViewState);
      }
    }
    const model = this.apiReferenceModel;
    const term = this.helpSearch.trim();
    const queryChanged = term !== this.apiReferenceQuery;
    if (model) {
      this.apiReferenceQuery = term;
    }
    if (model && term && (search || queryChanged)) {
      const source = model.getValue();
      const declaration = [`export function ${term}`, `export type ${term}`]
        .map((prefix) => source.indexOf(prefix))
        .find((offset) => offset >= 0);
      let match = model.findMatches(term, false, false, false, null, true, 1)[0]?.range;
      if (declaration !== undefined) {
        const start = model.getPositionAt(declaration);
        match = new this.monaco!.Range(start.lineNumber, 1, start.lineNumber + 1, 1);
      }
      if (match) {
        this.apiReferenceEditor!.setSelection(match);
        this.apiReferenceEditor!.revealLineNearTop(match.startLineNumber);
        host.scrollIntoView({ block: "nearest", inline: "nearest" });
      }
    }
  }
  private disposeApiReference(): void {
    if (this.apiReferenceEditor) {
      this.apiReferenceViewState = this.apiReferenceEditor.saveViewState();
    }
    this.apiReferenceEditor?.dispose();
    this.apiReferenceEditor = null;
    this.apiReferenceModel?.dispose();
    this.apiReferenceModel = null;
  }
  markScriptChanged(): void {
    this.debugOutdated = Boolean(this.debugInfo);
    this.editVersion++;
    this.returnReady = false;
    this.conflictReviewed = false;
    this.typeScriptIssues = [];
    this.typeScriptIssue = false;
    this.candidate = null;
    this.testOutdated = Boolean(this.testResult);
    this.diffStale = this.diffVisible;
    const model = this.sourceEditor?.getModel();
    if (model) {
      this.monaco?.editor.setModelMarkers(model, "transmog-rust", []);
    }
    this.updateDraftState();
    void this.refreshAuthoringStatus();
  }
  markTestChanged(event?: Event): void {
    if (
      event
        ?.composedPath()
        .some(
          (node) =>
            node instanceof Element &&
            ["script-diagnostics", "script-debugger"].includes(node.localName),
        )
    ) {
      return;
    }
    this.testVersion++;
    this.debugOutdated = Boolean(this.debugInfo);
    this.testOutdated = Boolean(this.testResult);
  }
  changeTestMode(event: Event): void {
    this.testMode = (event.target as HTMLSelectElement).value;
    this.markTestChanged();
  }
  testHeadersChanged(event: CustomEvent<HeaderChangeDetail>): void {
    this.markTestChanged(event);
  }
  changeTestHandler(): void {
    this.testStream = this.scriptTestHandler.value === "onResponseChunk";
  }
  changeTestFailure(event: Event): void {
    this.testFailure = (event.target as HTMLSelectElement).value;
  }
  changeScenarioOutcome(event: Event): void {
    this.scenarioOutcome = (event.target as HTMLSelectElement).value;
  }
  private updateDraftState(): void {
    if (!this.scriptReady) {
      return;
    }
    let draft: ScriptDraft;
    try {
      draft = this.scriptDraft();
      this.settingsError = "";
    } catch (error) {
      this.settingsError = describeError(error);
      this.draftScope = "Unavailable until settings errors are resolved.";
      this.scriptDirty = true;
      this.scriptUnapplied = true;
      return;
    }
    const baseline = this.savedDraft ? authoringDraft(this.savedDraft) : this.initialDraft;
    this.sourceEdited =
      Boolean(baseline?.sourceEdited) ||
      draft.source !== (baseline?.source ?? "") ||
      (draft.retainedSource ?? "") !== (baseline?.retainedSource ?? "") ||
      JSON.stringify(draft.javascriptHistory ?? []) !==
        JSON.stringify(baseline?.javascriptHistory ?? []);
    draft.sourceEdited = this.sourceEdited;
    this.draftScope = trafficScope(draft);
    const fingerprint = scriptFingerprint(draft);
    this.newScriptDraft = this.savedDraft === null;
    this.sourceEmpty = !this.sourceEditor!.getValue().trim();
    this.scriptDirty =
      fingerprint !==
      (this.savedDraft
        ? this.savedFingerprint
        : this.initialDraft
          ? scriptFingerprint(this.initialDraft)
          : fingerprint);
    this.scriptUnapplied = scriptExecutionFingerprint(draft) !== this.activeFingerprint;
    this.testHandlers = draft.handlers.map((name) => ({ name }));
    const selectedHandler = this.scriptTestHandler?.value;
    this.testStream =
      (draft.handlers.find((name) => name === selectedHandler) ?? draft.handlers[0]) ===
      "onResponseChunk";
    this.bodyProcessing = draft.handlers.includes("onResponseBody")
      ? "Response body: complete body; headers wait. onResponseHead can select another mode."
      : draft.handlers.includes("onResponseChunk")
        ? "Response body: incremental callbacks; headers are sent promptly unless explicitly deferred."
        : "Response body: streams without body callbacks.";
    const visibleSource = this.sourceEditor!.getValue();
    const visibleLanguage = this.reviewingTypeScript ? "typescript" : this.language;
    const label = visibleLanguage === "typescript" ? "TypeScript" : "JavaScript";
    const build = this.lastBuild;
    this.sourceAlignment = !build
      ? "No compiled build yet."
      : visibleLanguage === "typescript" && build.language !== "typescript"
        ? "Retained TypeScript has not been compared with the current compiled JavaScript."
        : visibleSource === (visibleLanguage === "javascript" ? build.javascript : build.source)
          ? `${label} source matches compiled build ${build.manifest.revision}.`
          : `${label} source differs from compiled build ${build.manifest.revision}.`;
  }
  scriptKeyboard(event: KeyboardEvent): void {
    if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "s") {
      event.preventDefault();
      void this.saveScript();
    }
  }
  private async runScript(message: string, operation: () => Promise<void>): Promise<void> {
    if (this.scriptBusy || !this.scriptReady) {
      return;
    }
    this.scriptBusy = true;
    this.operationDetails = [];
    this.scriptText = message;
    this.statusKind = "progress";
    try {
      await operation();
    } catch (error) {
      this.scriptFailure("Script action could not complete", error);
    } finally {
      this.scriptBusy = false;
    }
  }
  private async runHandlerScript(message: string, operation: () => Promise<void>): Promise<void> {
    const version = this.editVersion;
    const root = this.getRootNode() as ShadowRoot;
    const focused = root.activeElement;
    let missingHandler = false;
    await this.runScript(message, async () => {
      missingHandler = !(await this.requireHandler());
      if (!this.current(version)) {
        this.changedDuring("preparation");
        return;
      }
      if (!missingHandler) {
        await operation();
      }
    });
    if (
      missingHandler &&
      this.active &&
      this.current(version) &&
      (!root.activeElement || root.activeElement === focused)
    ) {
      await this.$whenRendered();
      if (
        this.active &&
        this.current(version) &&
        (!root.activeElement || root.activeElement === focused)
      ) {
        this.handlerButton.focus();
      }
    }
  }
  async saveScript(): Promise<void> {
    if (!this.scriptDirty) {
      return;
    }
    await this.runScript("Saving draft…", () => this.saveDraft());
  }
  discardScript(): void {
    const draft = this.savedDraft ?? this.initialDraft;
    if (this.scriptBusy || !this.scriptReady || !draft) {
      return;
    }
    this.applyDraft(draft);
    this.feedback("Changes discarded. The applied script is unchanged.");
  }
  private applyDraft(draft: ScriptDraft): void {
    draft = authoringDraft(draft);
    this.sourceEdited = draft.sourceEdited ?? false;
    this.loadedDraft = structuredClone(draft);
    const set = (name: string, value: string | boolean) => {
      const input = this.scriptForm.elements.namedItem(name) as HTMLInputElement;
      if (typeof value === "boolean") {
        input.checked = value;
      } else {
        input.value = value;
      }
    };
    set("scriptHost", draft.prefilter.host ?? "");
    set("scriptMethod", draft.prefilter.method ?? "");
    set("scriptPath", draft.prefilter.pathPrefix ?? "");
    set("scriptHeaders", draft.capabilities.writeHeaders.join(", "));
    set("readBodies", draft.capabilities.readBodies);
    set("rewriteRequest", draft.capabilities.rewriteRequest);
    set("reroute", draft.capabilities.reroute);
    set("writeStatus", draft.capabilities.writeStatus);
    set("annotate", draft.capabilities.annotate);
    set("requestTypes", draft.requestBodyFilter.contentTypes.join(", "));
    set("responseTypes", draft.responseBodyFilter.contentTypes.join(", "));
    set("responseStatuses", draft.responseBodyFilter.statuses.join(", "));
    set("includeLocal", draft.responseBodyFilter.includeLocal);
    this.loadParameters(draft.parameters);
    set("writeBody", draft.capabilities.writeBody);
    set("respond", draft.capabilities.respond);
    set("abort", draft.capabilities.abort);
    set("sensitive", draft.capabilities.readSensitiveHeaders);
    this.reviewingTypeScript = false;
    this.language = draft.language ?? "typescript";
    this.retainedSource = draft.retainedSource ?? null;
    this.setJavaScriptHistory(draft.javascriptHistory ?? []);
    this.replaceSource(draft.source, this.language);
    this.closeComparison();
    this.markScriptChanged();
  }
  async validateScript(event?: Event): Promise<void> {
    event?.preventDefault();
    if (this.reviewingTypeScript) {
      return;
    }
    this.closeMenu();
    await this.runHandlerScript("Validating current source and capabilities…", async () => {
      await this.validateDraft();
    });
  }
  async testScript(event?: MouseEvent): Promise<void> {
    if (this.reviewingTypeScript) {
      return;
    }
    if (event) {
      this.closeMenu(this.debugMenu);
    }
    const testVersion = this.testVersion;
    await this.runHandlerScript("Checking source and running the sandbox…", () =>
      this.testDraft(false, testVersion),
    );
  }
  async debugTest(event?: MouseEvent): Promise<void> {
    if (event) {
      this.closeMenu(this.debugMenu);
    }
    const testVersion = this.testVersion;
    await this.runHandlerScript("Checking source and starting debugger…", () =>
      this.testDraft(true, testVersion),
    );
  }
  async showDebugger(): Promise<void> {
    this.closeMenu(this.debugMenu);
    try {
      await invoke("open_debugger");
    } catch (error) {
      this.feedback(describeError(error));
    }
  }
  private async watchDebugger(): Promise<void> {
    const unlisten = await listenInWindow<{ session: string; exceptions: string }>(
      "debugger-restart",
      (event) => {
        if (this.debugSessions.has(event.payload.session)) {
          this.debugPolicy = event.payload.exceptions;
          void this.debugTest();
        }
      },
    );
    if (!this.isConnected) {
      unlisten();
      return;
    }
    this.debuggerUnlisten = unlisten;
  }
  async primaryAction(): Promise<void> {
    if (!this.scriptActive || this.scriptUnapplied) {
      await this.activateScript();
    }
  }
  async activateScript(): Promise<void> {
    await this.runHandlerScript("Validating and saving changes before activation…", () =>
      this.activateDraft(),
    );
  }
  async disableScript(): Promise<void> {
    await this.runScript("Pausing script…", () => this.disableActive());
  }
  async compareActiveScript(): Promise<void> {
    this.closeMenu();
    await this.runScript("Preparing comparison…", () => this.compareDraft());
  }
  private menuTrigger(menu: HTMLElement): HTMLButtonElement {
    if (menu === this.handlerMenu) {
      return this.handlerButton;
    }
    return menu === this.debugMenu ? this.debugMenuButton : this.sourceButton;
  }
  private closeMenu(menu = this.sourceMenu): void {
    if (menu?.matches(":popover-open")) {
      menu.hidePopover();
      this.menuTrigger(menu).focus();
    }
  }
  closeComparison(): void {
    const diffSurface = this.scriptDiffEditor?.closest("editor-surface") as EditorSurface | null;
    const restoreSource = Boolean(diffSurface?.expanded && this.returnToExpandedSource);
    if (diffSurface?.expanded) {
      diffSurface.toggle();
    }
    this.returnToExpandedSource = false;
    this.returnReady = false;
    this.conflictReviewed = false;
    this.diffVisible = false;
    this.activeSettings = "";
    this.draftSettings = "";
    this.disposeComparison();
    const sourceSurface = this.scriptEditor?.closest("editor-surface") as EditorSurface | null;
    if (restoreSource && sourceSurface && !sourceSurface.expanded) {
      sourceSurface.toggle();
    }
    this.focusEditor();
  }
  private disposeComparison(): void {
    this.revisionDiff?.setModel(null);
    // Cancel asynchronous diff work before releasing either text model.
    this.diffViewModel?.dispose();
    this.diffViewModel = null;
    this.revisionDiff?.dispose();
    this.revisionDiff = null;
    for (const model of this.diffModels) {
      model.dispose();
    }
    this.diffModels = [];
  }
  async useSelectedTestRequest(): Promise<void> {
    const request = this.selection?.detail.requests.find(
      (head) => head.boundary === "client-request",
    );
    if (!request) {
      return;
    }
    if (request.requestTarget === "*") {
      this.scriptText = "Choose a Traffic request with a URL path for the script sandbox.";
      this.statusKind = "error";
      return;
    }
    this.scriptTestUrl.value = request.target ?? "";
    this.scriptTestMethod.value = request.method ?? "GET";
    const rendered = this.scriptTestHeaders.replaceValue(
      request.headers
        .filter((header) => !header.sensitive)
        .map((header) => header.name + ": " + header.value)
        .join("\n"),
    );
    this.scriptTestBody.value = "";
    this.markTestChanged();
    await rendered;
  }
  protected hydratedCallback(): void {
    void this.watchDebugger();
    this.systemTheme.addEventListener("change", this.systemThemeChanged);
    this.forcedColors.addEventListener("change", this.systemThemeChanged);
    if (this.active) {
      void this.ensureEditor();
    }
  }
  activeChanged(): void {
    if (this.active) {
      void this.ensureEditor();
      this.scheduleRuntimeRefresh();
    } else {
      this.closeScriptHelp();
      this.handlerMenu?.hidePopover();
      this.sourceMenu?.hidePopover();
      this.debugMenu?.hidePopover();
      this.stopRuntimeRefresh();
    }
  }
  focusEditor(): void {
    this.sourceEditor?.layout();
    this.sourceEditor?.focus();
  }
  async revealDebuggerSource(reveal: {
    source: string;
    language: string;
    line: number;
    column: number;
  }): Promise<void> {
    await this.ensureEditor();
    if (!this.sourceEditor || !this.isConnected || !this.active) {
      return;
    }
    if (
      this.sourceEditor.getModel()?.getLanguageId() === reveal.language &&
      this.sourceEditor.getValue() === reveal.source
    ) {
      const position = { lineNumber: reveal.line, column: reveal.column };
      this.sourceEditor.setPosition(position);
      this.sourceEditor.revealPositionInCenter(position);
      this.scriptText = "Editing the current draft. Save and run a sandbox test to debug changes.";
    } else {
      this.scriptText =
        "Opened the current draft. It differs from the debugger source snapshot; the running build is unchanged.";
    }
    this.statusKind = "";
    this.focusEditor();
  }
  themeChanged(): void {
    this.monaco?.editor.setTheme(this.monacoTheme());
  }
  private monacoTheme(): "vs" | "vs-dark" | "hc-black" | "hc-light" {
    const dark = this.theme === "dark" || (this.theme === "system" && this.systemTheme.matches);
    return this.forcedColors.matches ? (dark ? "hc-black" : "hc-light") : dark ? "vs-dark" : "vs";
  }
  private async ensureEditor(): Promise<void> {
    if (this.loading) {
      return this.loading;
    }
    if (this.sourceEditor) {
      return;
    }
    this.loading = (async () => {
      try {
        this.monaco = (await loadMonaco()).monaco;
        await this.initializeScriptEditor();
      } catch (error: unknown) {
        this.sourceEditor?.dispose();
        this.sourceEditor = null;
        this.draftModel?.dispose();
        this.draftModel = null;
        this.scriptText = `Script editor could not open: ${describeError(error)}`;
        this.statusKind = "error";
        await this.reportFrontendIssue("script-editor-initialization-failed", error);
      }
    })();
    try {
      await this.loading;
    } finally {
      this.loading = null;
    }
  }
  disconnectedCallback(): void {
    this.helpEpoch++;
    this.debuggerUnlisten?.();
    this.debuggerUnlisten = null;
    this.disposeApiReference();
    this.scriptHelpDialog?.close();
    this.editVersion++;
    this.testVersion++;
    this.scriptReady = false;
    this.stopRuntimeRefresh();
    this.systemTheme.removeEventListener("change", this.systemThemeChanged);
    this.forcedColors.removeEventListener("change", this.systemThemeChanged);
    this.sourceEditor?.dispose();
    this.sourceEditor = null;
    this.draftModel?.dispose();
    this.draftModel = null;
    this.disposeComparison();
    this.handlerContractModel?.dispose();
    this.handlerContractModel = null;
    this.declarationsDisposable?.dispose();
    this.declarationsDisposable = null;
    this.javascriptDeclarationsDisposable?.dispose();
    this.javascriptDeclarationsDisposable = null;
    super.disconnectedCallback();
  }
  private async initializeScriptEditor(): Promise<void> {
    if (this.sourceEditor !== null || this.scriptEditor === undefined) {
      return;
    }
    const [
      { ModuleKind, ModuleResolutionKind, ScriptTarget, typescriptDefaults, javascriptDefaults },
      declarations,
      status,
      help,
    ] = await Promise.all([
      loadMonaco(),
      invoke<string>("script_declarations"),
      invoke<ScriptStatus>("script_status"),
      invoke<ScriptHelp>("script_help"),
    ]);
    if (!this.isConnected) {
      return;
    }
    this.apiRevision = help.apiRevision;
    this.failureCategories = help.failureCategories;
    this.allHelpSections = [
      {
        id: "api-reference",
        title: "Full transmog:api namespace",
        paragraphs: [
          "Read-only signatures and types for the full API. Search for a symbol above, or use Ctrl+F in the reference.",
        ],
        phases: [],
        examples: [{ title: "API declarations", settings: "", code: declarations }],
      },
      ...help.sections,
    ];
    this.helpSections = this.allHelpSections;
    this.editorLoaded = true;
    await this.$whenRendered();
    await waitForStyles(this.monacoStyles);
    if (!this.isConnected) {
      return;
    }
    typescriptDefaults.setCompilerOptions({
      allowNonTsExtensions: true,
      module: ModuleKind.ESNext,
      moduleResolution: ModuleResolutionKind.NodeJs,
      noEmit: true,
      strict: true,
      lib: ["esnext"],
      target: ScriptTarget.ESNext,
    });
    typescriptDefaults.setDiagnosticsOptions({
      noSemanticValidation: false,
      noSyntaxValidation: false,
    });
    this.declarationsDisposable = typescriptDefaults.addExtraLib(
      declarations,
      `file:///transmog-script-api/v${help.apiRevision}.d.ts`,
    );
    javascriptDefaults.setCompilerOptions({
      ...typescriptDefaults.getCompilerOptions(),
      allowJs: true,
      checkJs: false,
    });
    this.javascriptDeclarationsDisposable?.dispose();
    this.javascriptDeclarationsDisposable = javascriptDefaults.addExtraLib(
      declarations,
      `file:///transmog-script-api/v${help.apiRevision}.d.ts`,
    );
    const saved = editingDraft(status);
    const draft = saved ? authoringDraft(saved) : undefined;
    this.sourceEdited = draft?.sourceEdited ?? false;
    this.loadedDraft = draft ?? null;
    this.language = draft?.language ?? "typescript";
    this.retainedSource = draft?.retainedSource ?? null;
    this.setJavaScriptHistory(draft?.javascriptHistory ?? []);
    this.conflictVisible = false;
    this.sourceLabel = this.language === "typescript" ? "TypeScript source" : "JavaScript source";
    this.draftModel = this.monaco!.editor.createModel(
      draft?.source ?? "",
      draft?.language ?? "typescript",
      this.monaco!.Uri.parse(
        `file:///transmog-scripts/draft/main.${draft?.language === "javascript" ? "js" : "ts"}`,
      ),
    );
    this.sourceEditor = this.monaco!.editor.create(this.scriptEditor, {
      model: this.draftModel,
      readOnly: true,
      automaticLayout: true,
      accessibilitySupport: "on",
      ariaLabel: `Traffic script ${this.language === "typescript" ? "TypeScript" : "JavaScript"} source`,
      minimap: { enabled: false },
      glyphMargin: false,
      tabFocusMode: true,
      theme: this.monacoTheme(),
    });
    if (draft) {
      this.scriptRevision = draft.revision;
      const set = (name: string, value: string | boolean) => {
        const input = this.scriptForm.elements.namedItem(name) as HTMLInputElement;
        if (typeof value === "boolean") {
          input.checked = value;
        } else {
          input.value = value;
        }
      };
      set("scriptHost", draft.prefilter.host ?? "");
      set("scriptMethod", draft.prefilter.method ?? "");
      set("scriptPath", draft.prefilter.pathPrefix ?? "");
      set("scriptHeaders", draft.capabilities.writeHeaders.join(", "));
      set("readBodies", draft.capabilities.readBodies);
      set("rewriteRequest", draft.capabilities.rewriteRequest);
      set("reroute", draft.capabilities.reroute);
      set("writeStatus", draft.capabilities.writeStatus);
      set("annotate", draft.capabilities.annotate);
      set("requestTypes", draft.requestBodyFilter.contentTypes.join(", "));
      set("responseTypes", draft.responseBodyFilter.contentTypes.join(", "));
      set("responseStatuses", draft.responseBodyFilter.statuses.join(", "));
      set("includeLocal", draft.responseBodyFilter.includeLocal);
      this.loadParameters(draft.parameters);
      set("writeBody", draft.capabilities.writeBody);
      set("respond", draft.capabilities.respond);
      set("abort", draft.capabilities.abort);
      set("sensitive", draft.capabilities.readSensitiveHeaders);
      this.savedFingerprint = scriptFingerprint(draft);
    }
    this.sourceEditor.onDidChangeModelContent(() => this.markScriptChanged());
    await this.refreshSourceAnalysis();
    if (!this.isConnected) {
      return;
    }
    this.initialDraft = structuredClone(this.scriptDraft());
    this.savedDraft = saved ? structuredClone(saved) : null;
    this.scriptReady = true;
    this.renderScriptStatus(status);
    this.updateDraftState();
    this.sourceEditor.updateOptions({ readOnly: false });
    void this.refreshAuthoringStatus();
    this.scheduleRuntimeRefresh();
    this.scriptText = draft
      ? "Ready to edit. Changes apply to new requests when saved and enabled."
      : "";
  }
  private async saveDraft(): Promise<void> {
    const version = this.editVersion;
    try {
      const { draft, generation } = await this.prepareDraft();
      if (!this.current(version)) {
        return this.changedDuring("saving");
      }
      const status = await invoke<ScriptStatus>("save_script", {
        draft,
        expectedGeneration: generation,
      });
      if (!this.isConnected) {
        return;
      }
      this.savedDraft = structuredClone(draft);
      this.savedFingerprint = scriptFingerprint(draft);
      this.candidate = null;
      this.renderScriptStatus(status);
      this.updateDraftState();
      this.feedback(
        this.current(version)
          ? "Draft saved. The active script is unchanged."
          : "Earlier edits were saved. Newer edits are still unsaved.",
      );
    } catch (error: unknown) {
      this.scriptFailure("Save failed", error);
      if (!this.conflictVisible) {
        await this.showError("Script draft could not be saved", this.scriptText);
      }
    }
  }
  private current(version: number): boolean {
    return this.isConnected && version === this.editVersion;
  }
  private changedDuring(operation: string): void {
    this.feedback(
      `The draft changed during ${operation}. Run the action again to use the current edits.`,
    );
  }
  private async validateDraft(): Promise<ValidatedDraft | null> {
    const version = this.editVersion;
    try {
      await this.checkTypeScript();
      const { draft, generation } = await this.prepareDraft();
      if (!this.current(version)) {
        this.changedDuring("validation");
        return null;
      }
      const token = await invoke<ScriptCandidate>("validate_script", {
        draft,
        expectedGeneration: generation,
      });
      if (!this.current(version)) {
        this.changedDuring("validation");
        return null;
      }
      this.candidate = { token, draft, version };
      const status = await invoke<ScriptStatus>("script_status");
      if (!this.current(version)) {
        this.candidate = null;
        this.changedDuring("validation");
        return null;
      }
      this.renderScriptStatus(status);
      this.updateDraftState();
      const model = this.sourceEditor?.getModel();
      if (model) {
        this.monaco!.editor.setModelMarkers(model, "transmog-rust", []);
      }
      this.feedback(
        "Current source and capabilities are valid. Save & enable applies them; sandbox testing is optional.",
      );
      return this.candidate;
    } catch (error: unknown) {
      if (this.current(version)) {
        this.scriptFailure("Validation failed", error);
      } else {
        this.changedDuring("validation");
      }
      return null;
    }
  }
  private async testDraft(debug: boolean, testVersion: number): Promise<void> {
    if (testVersion !== this.testVersion) {
      this.feedback(
        "Sandbox input changed during preparation. Run the action again with the current input.",
      );
      return;
    }
    const version = this.editVersion;
    this.testOutdated = Boolean(this.testResult);
    const readHeaders = (editor: HeaderEditor) => {
      try {
        return { headers: editor.getHeaders(), error: null };
      } catch (error) {
        return { headers: null, error };
      }
    };
    const requestHeaderSnapshot = readHeaders(this.scriptTestHeaders),
      responseHeaderSnapshot = readHeaders(this.scriptTestResponseHeaders);
    const requireHeaders = async (
      snapshot: ReturnType<typeof readHeaders>,
      editor: HeaderEditor,
    ) => {
      if (snapshot.headers) {
        return snapshot.headers;
      }
      if (testVersion === this.testVersion) {
        const surface = editor.closest<HTMLDetailsElement>(".script-test");
        if (surface) {
          surface.open = true;
        }
        await editor.reportValidity();
      }
      throw snapshot.error;
    };
    const input = {
      url: this.scriptTestUrl.value,
      method: this.scriptTestMethod.value,
      headers: this.scriptTestHeaders.value,
      body: this.scriptTestBody.value,
      responseHeaders: this.scriptTestResponseHeaders.value,
      status: Number(this.scriptTestStatus.value),
      localResponse: this.scriptTestLocal.checked,
      failure: this.scriptTestFailure.value,
      handler: this.scriptTestHandler.value,
      mode: this.testMode,
      outcome: this.scriptScenarioOutcome.value,
      responseBody: this.scriptScenarioResponseBody.value,
      durationMs: Number(this.scriptScenarioDuration.value),
      httpVersion: this.scriptScenarioProtocol.value,
      chunkSizes: this.scriptScenarioChunkSizes.value,
      chunkDelay: Number(this.scriptScenarioChunkDelay.value),
      end: this.scriptTestEnd.checked,
      canEditHeaders: this.scriptTestHeaderEdits.checked,
    };
    try {
      const requestHeaders = await requireHeaders(requestHeaderSnapshot, this.scriptTestHeaders);
      const candidate = this.candidate ?? (await this.validateDraft());
      if (!candidate || !this.current(version)) {
        return;
      }
      const handler =
        candidate.draft.handlers.find((name) => name === input.handler) ??
        candidate.draft.handlers[0];
      const target = new URL(input.url);
      if (!["http:", "https:"].includes(target.protocol)) {
        throw new Error("Use an HTTP or HTTPS test URL");
      }
      if (!handler) {
        throw new Error("Export at least one supported handler");
      }
      const hasResponse = handler.startsWith("onResponse") || handler === "onCompleted";
      const responseHeaders = (
        input.mode === "scenario" ? input.outcome === "response" : hasResponse
      )
        ? await requireHeaders(responseHeaderSnapshot, this.scriptTestResponseHeaders)
        : null;
      this.scriptText = "Running the sandbox for this input…";
      this.statusKind = "progress";
      const invocation = {
        ...(handler === "onResponseChunk"
          ? {
              bytes: Array.from(new TextEncoder().encode(input.body)),
              end: input.end,
              canEditHeaders: input.canEditHeaders,
            }
          : {}),
        context: {
          exchangeId: "editor-test",
          nowUnixMs: 1700000000000,
          handler,
          source: "sandbox",
          httpVersion: input.httpVersion,
          startedUnixMs: 1700000000000,
          elapsedMs: 0,
        },
        parameters: {},
        state: {},
        localResponse: input.localResponse,
        failure: handler === "onFailed" ? input.failure : null,
        request: {
          method: input.method,
          scheme: target.protocol.slice(0, -1),
          host: target.hostname,
          port: Number(target.port || (target.protocol === "https:" ? 443 : 80)),
          path: target.pathname,
          query: target.search ? target.search.slice(1) : null,
          headers: requestHeaders.map((header) => ({
            name: header.name,
            value: Array.from(new TextEncoder().encode(header.value)),
            sensitive: false,
            redacted: false,
          })),
        },
        response: (input.mode === "scenario" ? input.outcome === "response" : hasResponse)
          ? {
              status: input.status,
              headers: responseHeaders!.map((h) => ({
                name: h.name,
                value: Array.from(new TextEncoder().encode(h.value)),
                sensitive: false,
                redacted: false,
              })),
            }
          : null,
        body: handler.endsWith("Body")
          ? { bytes: Array.from(new TextEncoder().encode(input.body)) }
          : null,
      };
      if (input.mode === "scenario") {
        const scenario = {
          responseChunks:
            input.outcome === "response"
              ? this.scenarioChunks(input.responseBody, input.chunkSizes, input.chunkDelay)
              : null,
          request: invocation.request,
          response: input.outcome === "response" ? invocation.response : null,
          requestBody: Array.from(new TextEncoder().encode(input.body)),
          responseBody:
            input.outcome === "response"
              ? Array.from(new TextEncoder().encode(input.responseBody))
              : [],
          localResponse: input.outcome === "response" && input.localResponse,
          failure: input.outcome === "failure" ? input.failure : null,
          httpVersion: input.httpVersion,
          startedUnixMs: 1700000000000,
          durationMs: input.durationMs,
        };
        if (debug) {
          await this.startDebug(candidate, version, null, scenario);
          return;
        }
        const result = await invoke<{
          outcome: string;
          verdict: "passed" | "failed" | "incomplete";
          admitted: boolean;
          headersReleasedAtMs?: number | null;
          streamCalls?: Array<{
            elapsedMs: number;
            inputBytes: number;
            action: string;
            end: boolean;
            canEditHeaders: boolean;
          }>;
          omittedStreamCalls?: number;
          steps: Array<{
            handler: string;
            selection: string;
            result?: { logs?: LogRun[]; diagnostics?: string[] };
            error?: { exception?: DeveloperEvidence["exception"]; logs?: LogRun[] };
            reports?: Array<Omit<DeveloperEvidence, "label">>;
          }>;
        }>("test_script_scenario", {
          candidateId: candidate.token.candidateId,
          scenario,
        });
        if (!this.isConnected) {
          return;
        }
        this.testOutdated = !this.current(version) || testVersion !== this.testVersion;
        this.testResult = `Scenario ${result.verdict} · Exchange: ${result.outcome} · Request filter: ${result.admitted ? "matched" : "skipped"}`;
        this.scenarioHeaders =
          result.headersReleasedAtMs == null
            ? "Response headers were not released."
            : `Response headers released at ${result.headersReleasedAtMs} ms (simulated).`;
        this.streamTimeline = (result.streamCalls ?? []).map((call, index) => ({
          index,
          time: `${call.elapsedMs} ms`,
          input: `${call.inputBytes} bytes`,
          action: `${call.action}${call.end ? " (EOF)" : ""}`,
          headers: call.canEditHeaders ? "Available" : "Unavailable",
        }));
        if (result.omittedStreamCalls) {
          this.scenarioHeaders += ` ${result.omittedStreamCalls} additional callbacks omitted from the timeline.`;
        }
        this.sandboxDetails = result.steps.flatMap((step) => {
          const label = `Scenario · ${step.handler}`;
          const reports = step.reports ?? [];
          return [
            ...reports.map((report) => ({ ...report, label })),
            {
              label,
              exception: reports.some((report) => report.exception)
                ? undefined
                : step.error?.exception,
              logs: step.error?.logs ?? (reports.length ? undefined : step.result?.logs),
              diagnostics: reports.length ? undefined : step.result?.diagnostics,
            },
          ];
        });
        this.testEvidence =
          result.steps.map((step) => `${step.handler}: ${step.selection}`).join("\n") +
          `\n\nScenario evidence:\n${JSON.stringify(result, null, 2)}`;
        this.trimTestEvidence();
        this.feedback(
          this.testOutdated
            ? "Scenario completed for earlier edits or input. Run it again to check the current version."
            : result.verdict === "failed"
              ? "Scenario failed. Review the phase evidence, source, capabilities and input, then retry."
              : result.verdict === "incomplete"
                ? "Scenario incomplete: saved assets require a matching live proxy exchange. Review the phase evidence."
                : "Scenario passed with native filters and shared exchange state. No request was sent; routing, assets and transport remain unverified.",
        );
        this.statusKind = result.verdict === "passed" ? "success" : "error";
        return;
      }
      if (debug) {
        await this.startDebug(candidate, version, invocation, null);
        return;
      }
      const result = await invoke<{
        decision: { action: string };
        logs?: LogRun[];
        diagnostics?: string[];
      }>("test_script", {
        candidateId: candidate.token.candidateId,
        invocation,
      });
      if (!this.isConnected) {
        return;
      }
      this.testOutdated = !this.current(version) || testVersion !== this.testVersion;
      this.testResult = `Callback completed · ${handler} · Action: ${result.decision.action} · Filters bypassed`;
      this.scenarioHeaders = "";
      this.streamTimeline = [];
      this.sandboxDetails = [
        { label: `Sandbox · ${handler}`, logs: result.logs, diagnostics: result.diagnostics },
      ];
      this.testEvidence = [
        `Handler: ${handler}`,
        `${input.method} ${input.url}`,
        `Local response: ${input.localResponse ? "yes" : "no"}`,
        ...(handler === "onFailed" ? [`Failure category: ${input.failure}`] : []),
        ...(hasResponse ? [`Response fixture: ${input.status}\n${input.responseHeaders}`] : []),
        ...(input.headers ? [`Request headers:\n${input.headers}`] : []),
        ...(handler.endsWith("Body") ? [`Input body:\n${input.body}`] : []),
        `\nReturned result:\n${JSON.stringify(result, null, 2)}`,
      ].join("\n");
      this.trimTestEvidence();
      this.feedback(
        this.testOutdated
          ? "Sandbox completed for earlier edits or input. Run it again to check the current version."
          : "Callback completed with empty exchange state. Filters were bypassed. No request was sent; the script was not enabled.",
      );
    } catch (error: unknown) {
      if (this.isConnected) {
        this.testResult = "Sandbox did not complete for this input";
        this.scenarioHeaders = "";
        this.streamTimeline = [];
        this.testEvidence = describeError(error);
        this.sandboxDetails = [errorEvidence(error, "Earlier sandbox run")];
        this.testOutdated = !this.current(version) || testVersion !== this.testVersion;
        if (!this.testOutdated) {
          this.scriptFailure("Sandbox test aborted", error);
        } else {
          this.feedback(
            "The earlier sandbox failed. Its details refer to that executed revision; test the current version to check your edits.",
          );
        }
      }
    }
  }
  private scenarioChunks(
    text: string,
    sizesText: string,
    delayMs: number,
  ): Array<{ bytes: number[]; delayMs: number }> | null {
    if (!sizesText.trim()) {
      return null;
    }
    const sizes = sizesText
      .split(/[\s,]+/)
      .filter(Boolean)
      .map(Number);
    if (
      sizes.length > 128 ||
      sizes.some((size) => !Number.isSafeInteger(size) || size < 1) ||
      !Number.isSafeInteger(delayMs) ||
      delayMs < 0 ||
      delayMs > 86400000
    ) {
      throw new Error("Use up to 128 positive chunk byte counts and a nonnegative delay.");
    }
    const bytes = Array.from(new TextEncoder().encode(text));
    const chunks = [];
    let offset = 0;
    for (const size of sizes) {
      if (offset + size > bytes.length) {
        throw new Error("Chunk byte counts exceed the response body length.");
      }
      chunks.push({ bytes: bytes.slice(offset, offset + size), delayMs: offset ? delayMs : 0 });
      offset += size;
    }
    if (offset < bytes.length) {
      chunks.push({ bytes: bytes.slice(offset), delayMs: offset ? delayMs : 0 });
    }
    return chunks;
  }
  private async startDebug(
    candidate: ValidatedDraft,
    version: number,
    invocation: unknown,
    scenario: unknown,
  ): Promise<void> {
    const info = await invoke<DebugSessionInfo>("start_debug_test", {
      request: {
        candidateId: candidate.token.candidateId,
        invocation,
        scenario,
        configuration: {
          exceptions: this.debugPolicy,
          breakpoints: [],
        },
      },
    });
    if (!this.isConnected) {
      return;
    }
    this.debugInfo = info;
    this.debugSessions.add(info.session);
    if (this.debugSessions.size > 16) {
      this.debugSessions.delete(this.debugSessions.values().next().value!);
    }
    this.debugOutdated = !this.current(version);
    this.scriptText =
      "Debugger started. Use its controls to continue, step, inspect values, or stop.";
    this.statusKind = "success";
  }
  private trimTestEvidence(): void {
    if (this.testEvidence.length > 32768) {
      this.testEvidence =
        this.testEvidence.slice(0, 32768) + "\n[Evidence preview shortened to 32,768 characters]";
    }
  }
  private async activateDraft(): Promise<void> {
    if (this.reviewingTypeScript) {
      return;
    }
    const version = this.editVersion;
    try {
      // Always revalidate against the current workspace generation, including after Save draft.
      const candidate = await this.validateDraft();
      if (!candidate || !this.current(version)) {
        return;
      }
      this.scriptText = "Starting the script and saving this version…";
      this.statusKind = "progress";
      await this.checkTypeScript();
      if (!this.current(version)) {
        this.changedDuring("activation");
        return;
      }
      const status = await invoke<ScriptStatus>("activate_script", {
        candidateId: candidate.token.candidateId,
      });
      if (!this.isConnected) {
        return;
      }
      this.candidate = null;
      this.savedDraft = structuredClone(candidate.draft);
      this.savedFingerprint = scriptFingerprint(candidate.draft);
      this.scriptRevision = candidate.draft.revision + 1;
      this.renderScriptStatus(status);
      this.updateDraftState();
      this.feedback(
        this.current(version)
          ? "Saved and enabled for new requests."
          : "The validated version was saved and enabled. Newer edits are still unsaved and unapplied.",
      );
    } catch (error: unknown) {
      this.scriptFailure("Activation failed", error);
    }
  }
  private async disableActive(): Promise<void> {
    try {
      const status = await invoke<ScriptStatus>("disable_script", { scriptId: "user-script" });
      if (!this.isConnected) {
        return;
      }
      this.candidate = null;
      this.renderScriptStatus(status);
      this.updateDraftState();
      this.feedback("Script paused for new requests. Your draft is preserved.");
    } catch (error: unknown) {
      this.scriptFailure("Pause failed", error);
    }
  }
  private async compareDraft(): Promise<void> {
    const version = this.editVersion;
    try {
      const draft = this.scriptDraft();
      const status = await invoke<ScriptStatus>("script_status");
      if (!this.current(version)) {
        this.changedDuring("comparison");
        return;
      }
      const active = status.active.find((revision) => revision.manifest.id === draft.id);
      if (!active) {
        throw new Error("This script is not currently enabled");
      }
      await this.showSourceComparison(
        activeDraft(active),
        draft,
        "Active (left) and draft (right)",
      );
      this.feedback("Comparing active source and settings with the current draft.");
    } catch (error: unknown) {
      this.scriptFailure("Script comparison unavailable", error);
    }
  }
  private async showSourceComparison(
    originalDraft: ScriptDraft,
    draft: ScriptDraft,
    label: string,
  ): Promise<boolean> {
    if (!this.active || !this.isConnected) {
      return false;
    }
    this.disposeComparison();
    this.diffLabel = label;
    this.diffModels = [
      this.monaco!.editor.createModel(originalDraft.source, originalDraft.language),
      this.monaco!.editor.createModel(draft.source, draft.language),
    ];
    this.activeSettings = scriptSettings(originalDraft);
    this.draftSettings = scriptSettings(draft);
    this.diffStale = false;
    this.diffVisible = true;
    const models = this.diffModels;
    await this.$whenRendered();
    if (!this.active || !this.isConnected || !this.diffVisible || this.diffModels !== models) {
      return false;
    }
    this.revisionDiff = this.monaco!.editor.createDiffEditor(this.scriptDiffEditor, {
      automaticLayout: true,
      accessibilitySupport: "on",
      ariaLabel: label,
      readOnly: true,
      theme: this.monacoTheme(),
    });
    const [original, modified] = this.diffModels;
    if (!original || !modified) {
      throw new Error("Script comparison could not be prepared");
    }
    this.diffViewModel = this.revisionDiff.createViewModel({ original, modified });
    const viewModel = this.diffViewModel;
    this.revisionDiff.setModel(viewModel);
    this.revealComparison();
    await viewModel.waitForDiff();
    return this.isConnected && this.diffViewModel === viewModel && this.diffVisible;
  }
  private async prepareDraft(): Promise<{ draft: ScriptDraft; generation: number }> {
    const version = this.editVersion;
    await this.refreshSourceAnalysis();
    if (this.reviewingTypeScript) {
      const analysis = await this.inspectSource(this.reviewJavascript, "javascript");
      if (!this.current(version)) {
        throw new Error(
          "Source changed while preparing the draft. Try again with the current edits.",
        );
      }
      this.reviewHandlers = analysis.handlers;
    }
    const draft = this.scriptDraft();
    const status = await invoke<ScriptStatus>("script_status");
    this.requireSavedBaseline(status);
    const revisions = [
      ...status.saved.filter((item) => item.id === draft.id).map((item) => item.revision),
      ...[...status.active, ...(status.paused ?? [])]
        .filter((item) => item.manifest.id === draft.id)
        .map((item) => item.manifest.revision + 1),
    ];
    const revision = Math.max(this.scriptRevision, ...revisions);
    if (!Number.isSafeInteger(revision)) {
      throw new Error("Script revision limit reached");
    }
    this.scriptRevision = revision;
    return { draft: { ...draft, revision }, generation: status.generation };
  }
  private csv(value: FormDataEntryValue | null): string[] {
    return String(value ?? "")
      .split(",")
      .map((v) => v.trim())
      .filter(Boolean);
  }
  private integer(value: string, label: string): number {
    if (!/^-?\d+$/.test(value) || !Number.isSafeInteger(Number(value))) {
      throw new Error(`${label} must be a whole number`);
    }
    return Number(value);
  }
  addParameter(): void {
    if (this.parameterRows.length >= 64) {
      return;
    }
    this.parameterRows = [
      ...this.parameterRows,
      {
        id: this.nextParameterId++,
        name: "",
        label: "",
        type: "string",
        defaultValue: "",
        override: "",
        useDefault: true,
        choices: "",
        min: "0",
        max: "100",
      },
    ];
    this.markScriptChanged();
  }
  removeParameter(id: number): void {
    this.parameterRows = this.parameterRows.filter((p) => p.id !== id);
    this.markScriptChanged();
  }
  changeParameter(id: number, field: string, event: Event): void {
    const input = event.target as HTMLInputElement;
    const value = field === "useDefault" ? input.checked : input.value;
    this.parameterRows = this.parameterRows.map((p) =>
      p.id !== id
        ? p
        : {
            ...p,
            [field]: value,
            ...(field === "type"
              ? {
                  defaultValue: value === "boolean" ? "false" : value === "integer" ? "0" : "",
                  override: "",
                  useDefault: true,
                }
              : {}),
          },
    );
    this.markScriptChanged();
  }
  private loadParameters(parameters: Record<string, ScriptParameter>): void {
    this.parameterRows = Object.entries(parameters).map(([name, p]) => ({
      id: this.nextParameterId++,
      name,
      label: p.label,
      type: p.type,
      defaultValue: String(p.default),
      override: p.value === null ? "" : String(p.value),
      useDefault: p.value === null,
      choices: p.type === "string" ? p.choices.join(", ") : "",
      min: p.type === "integer" ? String(p.min) : "0",
      max: p.type === "integer" ? String(p.max) : "100",
    }));
  }
  private parameters(): Record<string, ScriptParameter> {
    const entries = new Map<string, ScriptParameter>();
    for (const p of this.parameterRows) {
      if (!/^[A-Za-z0-9_]{1,64}$/.test(p.name) || entries.has(p.name)) {
        throw new Error("Parameters need unique names using letters, numbers, or underscores");
      }
      const label = p.label || p.name;
      const item: ScriptParameter =
        p.type === "boolean"
          ? {
              type: p.type,
              label,
              default: p.defaultValue === "true",
              value: p.override === "" ? null : p.override === "true",
            }
          : p.type === "integer"
            ? {
                type: p.type,
                label,
                default: this.integer(p.defaultValue, p.name),
                value: p.useDefault ? null : this.integer(p.override, p.name),
                min: this.integer(p.min, "Minimum"),
                max: this.integer(p.max, "Maximum"),
              }
            : {
                type: p.type,
                label,
                default: p.defaultValue,
                value: p.useDefault ? null : p.override,
                choices: this.csv(p.choices),
              };
      entries.set(p.name, item);
    }
    return Object.fromEntries(entries);
  }
  private scriptDraft(): ScriptDraft {
    if (!this.sourceEditor) {
      throw new Error("Script editor is still loading");
    }
    const data = new FormData(this.scriptForm);
    // Disabled authoring controls still belong to the draft, including the
    // interval between changing readiness and rendering its enabled controls.
    for (const field of this.scriptForm.elements) {
      if (
        !(
          field instanceof HTMLInputElement ||
          field instanceof HTMLTextAreaElement ||
          field instanceof HTMLSelectElement
        ) ||
        !field.name ||
        !field.matches(":disabled") ||
        (field instanceof HTMLInputElement &&
          ["checkbox", "radio"].includes(field.type) &&
          !field.checked)
      ) {
        continue;
      }
      data.append(field.name, field.value);
    }
    const source = this.reviewingTypeScript ? this.reviewJavascript : this.sourceEditor.getValue();
    const handlers = this.reviewingTypeScript ? this.reviewHandlers : this.sourceHandlers(source);
    const writeHeaders = [
      ...new Set(
        String(data.get("scriptHeaders") ?? "")
          .split(",")
          .map((value) => value.trim().toLowerCase())
          .filter((value) => value.length > 0),
      ),
    ];
    return {
      id: "user-script",
      revision: this.scriptRevision,
      source,
      sourceEdited: this.sourceEdited,
      language: this.language,
      retainedSource: this.reviewingTypeScript ? this.sourceEditor.getValue() : this.retainedSource,
      javascriptHistory: [...this.javascriptHistory],
      handlers,
      parameters: this.parameters(),
      requestBodyFilter: {
        contentTypes: this.csv(data.get("requestTypes")),
        statuses: [],
        includeLocal: false,
      },
      responseBodyFilter: {
        contentTypes: this.csv(data.get("responseTypes")),
        statuses: this.csv(data.get("responseStatuses")).map((v) =>
          this.integer(v, "Response status"),
        ),
        includeLocal: data.get("includeLocal") === "on",
      },
      prefilter: {
        method: optionalText(data.get("scriptMethod")),
        host: optionalText(data.get("scriptHost")),
        pathPrefix: optionalText(data.get("scriptPath")),
      },
      capabilities: {
        rewriteRequest: data.get("rewriteRequest") === "on",
        reroute: data.get("reroute") === "on",
        writeStatus: data.get("writeStatus") === "on",
        annotate: data.get("annotate") === "on",
        readSensitiveHeaders: data.get("sensitive") === "on",
        readBodies: data.get("readBodies") === "on",
        writeHeaders,
        writeBody: data.get("writeBody") === "on",
        respond: data.get("respond") === "on",
        abort: data.get("abort") === "on",
      },
      limits: this.loadedDraft?.limits ?? {
        maxInputBodyBytes: 1024 * 1024,
        maxOutputBytes: 1024 * 1024,
        maxLogBytes: 16 * 1024,
        maxHeapBytes: 64 * 1024 * 1024,
        maxDurationMs: 100,
      },
      priority: this.loadedDraft?.priority ?? 0,
    };
  }
  private renderScriptStatus(status: ScriptStatus): void {
    this.lastBuild = status.built?.find((item) => item.manifest.id === "user-script") ?? null;
    const applied =
      status.active.find((item) => item.manifest.id === "user-script") ??
      status.paused?.find((item) => item.manifest.id === "user-script");
    const buildIsApplied =
      applied &&
      this.lastBuild?.manifest.revision === applied.manifest.revision &&
      this.lastBuild?.javascriptHash === applied.javascriptHash;
    this.buildInfo = this.lastBuild
      ? `Compiled build ${this.lastBuild.manifest.revision}${buildIsApplied ? " (applied)" : " (not applied)"}\nLanguage: ${this.lastBuild.language}\nCompiler: ${this.lastBuild.compiler}\nSource SHA-256: ${this.lastBuild.manifest.sourceHash}\nJavaScript SHA-256: ${this.lastBuild.javascriptHash}\nAPI declarations SHA-256: ${this.lastBuild.declarationsHash}`
      : "No successful build yet.";
    this.canResume = Boolean(status.paused?.some((item) => item.manifest.id === "user-script"));
    this.$emit("script-activity-change", {
      generation: status.generation,
      activeCount: status.active.length,
    });
    const active = status.active.find((item) => item.manifest.id === "user-script");
    this.scriptActive = Boolean(active);
    this.appliedRevision = active?.manifest.revision ?? null;
    this.activeScriptText = active
      ? `On - applied build ${active.manifest.revision}`
      : applied
        ? `Paused - applied build ${applied.manifest.revision}`
        : "Paused";
    this.appliedBuildText = applied
      ? `Applied build ${applied.manifest.revision}${active ? " is enabled" : " is paused"} · ${trafficScope(activeDraft(applied))}`
      : "No applied build.";
    this.updateRuntimeStatus(status.runtimes ?? []);
    const fingerprint = active ? scriptExecutionFingerprint(activeDraft(active)) : "";
    if (this.diffVisible && fingerprint !== this.activeFingerprint) {
      this.diffStale = true;
    }
    this.activeFingerprint = fingerprint;
    void this.refreshAuthoringStatus();
  }
  private sourceHandlers(source: string): HandlerName[] {
    const language = this.reviewingTypeScript ? "typescript" : this.language;
    return this.analysisCache.get(language + "\n" + source)?.handlers ?? [];
  }
  private async inspectSource(source: string, language: string): Promise<ScriptAnalysis> {
    const { getTypeScriptWorker, getJavaScriptWorker } = await loadMonaco();
    const getWorker =
      this.draftModel!.getLanguageId() === "javascript" ? getJavaScriptWorker : getTypeScriptWorker;
    const deadline = Date.now() + 5000;
    for (;;) {
      try {
        const worker = await (await getWorker())(this.draftModel!.uri);
        return await (
          worker as typeof worker & {
            inspectScript(source: string, language: string): Promise<ScriptAnalysis>;
          }
        ).inspectScript(source, language);
      } catch (error) {
        if (
          !["TypeScript not registered!", "JavaScript not registered!"].includes(
            describeError(error),
          ) ||
          Date.now() >= deadline
        ) {
          throw error;
        }
        await new Promise((resolve) => setTimeout(resolve, 50));
      }
    }
  }
  private async refreshSourceAnalysis(): Promise<ScriptAnalysis> {
    const model = this.draftModel!;
    const source = model.getValue();
    const language = model.getLanguageId();
    if (
      source === this.analyzedSource &&
      language === this.analyzedLanguage &&
      this.sourceAnalysis
    ) {
      return this.sourceAnalysis;
    }
    const version = model.getVersionId();
    const key = language + "\n" + source;
    const analysis = this.analysisCache.get(key) ?? (await this.inspectSource(source, language));
    if (
      model !== this.draftModel ||
      model.isDisposed() ||
      version !== model.getVersionId() ||
      !this.isConnected
    ) {
      throw new Error("Source changed during handler analysis. Try again with the current draft.");
    }
    this.analyzedSource = source;
    this.analyzedLanguage = language;
    this.sourceAnalysis = analysis;
    this.analysisCache.set(key, analysis);
    if (this.analysisCache.size > 4) {
      this.analysisCache.delete(this.analysisCache.keys().next().value!);
    }
    this.handlerGroups = ["Request", "Response", "Outcome"].map((label) => ({
      label,
      items: handlers
        .filter((item) => item.group === label)
        .map((item) => ({
          name: item.name,
          label: item.label,
          action: analysis.locations.find((location) => location.name === item.name)!.action,
        })),
    }));
    this.updateDraftState();
    return analysis;
  }
  async toggleHandlers(): Promise<void> {
    if (this.handlerMenu.matches(":popover-open")) {
      this.handlerMenu.hidePopover();
      return;
    }
    const version = this.editVersion;
    const root = this.getRootNode() as ShadowRoot;
    const priorFocus = root.activeElement;
    try {
      await this.refreshSourceAnalysis();
      if (
        !this.current(version) ||
        root.activeElement !== priorFocus ||
        !this.active ||
        this.scriptBusy ||
        this.reviewingTypeScript ||
        this.conflictVisible
      ) {
        return;
      }
      this.handlerMenu.showPopover();
      this.handlerMenu.querySelector<HTMLButtonElement>("button:enabled")?.focus();
    } catch (error) {
      if (this.current(version)) {
        this.feedback(describeError(error));
      }
    }
  }
  menuToggled(event: ToggleEvent): void {
    const menu = event.currentTarget as HTMLElement;
    const open = menu.matches(":popover-open");
    if (menu === this.handlerMenu) {
      this.handlerMenuOpen = open;
    }
    const focused = (this.getRootNode() as ShadowRoot).activeElement;
    const trigger = this.menuTrigger(menu);
    if (open && focused === trigger) {
      menu.querySelector<HTMLButtonElement>("button:enabled")?.focus();
    } else if (!open && menu.contains(focused)) {
      trigger.focus();
    }
  }
  menuKeyboard(event: KeyboardEvent): void {
    const menu = event.currentTarget as HTMLDivElement;
    if (!menu.matches(":popover-open")) {
      return;
    }
    if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      this.closeMenu(menu);
    } else if (["ArrowDown", "ArrowUp", "Home", "End"].includes(event.key)) {
      event.preventDefault();
      const buttons = [...menu.querySelectorAll<HTMLButtonElement>("button:enabled")];
      const index = buttons.indexOf(
        (this.getRootNode() as ShadowRoot).activeElement as HTMLButtonElement,
      );
      const next =
        event.key === "Home"
          ? 0
          : event.key === "End"
            ? buttons.length - 1
            : (index + (event.key === "ArrowDown" ? 1 : -1) + buttons.length) % buttons.length;
      buttons[next]?.focus();
    }
  }
  async chooseHandler(name: HandlerName): Promise<void> {
    if (
      this.choosingHandler ||
      this.scriptBusy ||
      this.reviewingTypeScript ||
      this.conflictVisible
    ) {
      return;
    }
    this.choosingHandler = true;
    const version = this.editVersion;
    try {
      const analysis = await this.refreshSourceAnalysis();
      if (!this.current(version) || !this.active) {
        return;
      }
      const location = analysis.locations.find((item) => item.name === name)!;
      const model = this.draftModel!;
      this.handlerMenu.hidePopover();
      if (location.action === "Add") {
        const insertion = handlerInsertion(
          model.getValue(),
          this.language,
          name,
          analysis,
          model.getEOL(),
        );
        const end = model.getPositionAt(model.getValueLength());
        this.sourceEditor!.pushUndoStop();
        this.sourceEditor!.executeEdits("add-handler", [
          {
            range: new this.monaco!.Range(end.lineNumber, end.column, end.lineNumber, end.column),
            text: insertion.text,
          },
        ]);
        this.sourceEditor!.pushUndoStop();
        this.revealHandler(insertion.selectionOffset, insertion.selectionOffset + 5);
        this.feedback("Added " + name + " to draft.");
      } else {
        this.revealHandler(location.start, location.end);
        this.feedback(location.reason || "Showing existing handler " + name + ".");
      }
      const item = handlers.find((item) => item.name === name)!;
      this.handlerHint = location.action === "Review" ? location.reason : item.hint;
      this.handlerSetting = location.action === "Review" ? "" : item.setting;
    } catch (error) {
      if (this.current(version)) {
        this.feedback(describeError(error));
      }
    } finally {
      this.choosingHandler = false;
    }
  }
  private revealHandler(start: number, end: number): void {
    const from = this.draftModel!.getPositionAt(start),
      to = this.draftModel!.getPositionAt(end);
    this.sourceEditor!.setSelection(
      new this.monaco!.Range(from.lineNumber, from.column, to.lineNumber, to.column),
    );
    void this.sourceEditor!.getAction("editor.unfold")?.run();
    this.sourceEditor!.revealLineInCenter(from.lineNumber);
    this.focusEditor();
  }
  showHandlerSetting(): void {
    const surface = this.scriptEditor.closest("editor-surface") as EditorSurface;
    if (surface.expanded) {
      surface.toggle();
    }
    const details = this.scriptForm.closest("details")!;
    details.open = true;
    const input = this.scriptForm.elements.namedItem(this.handlerSetting) as HTMLInputElement;
    input.scrollIntoView({ block: "nearest" });
    input.focus();
  }
  private async requireHandler(): Promise<boolean> {
    const analysis = await this.refreshSourceAnalysis();
    if (analysis.handlers.length) {
      return true;
    }
    this.feedback("Choose a handler from Handlers, or export a supported synchronous function.");
    return false;
  }
  private replaceSource(source: string, language: ScriptLanguage): void {
    const old = this.draftModel;
    this.sourceEditor!.setModel(null);
    old?.dispose();
    this.draftModel = this.monaco!.editor.createModel(
      source,
      language,
      this.monaco!.Uri.parse(
        `file:///transmog-scripts/draft/main.${language === "typescript" ? "ts" : "js"}`,
      ),
    );
    this.sourceEditor!.setModel(this.draftModel);
    this.sourceEditor!.updateOptions({
      ariaLabel: this.reviewingTypeScript
        ? "Retained TypeScript source for review"
        : `Traffic script ${language === "typescript" ? "TypeScript" : "JavaScript"} source`,
    });
    this.sourceLabel = this.reviewingTypeScript
      ? "Retained TypeScript for review"
      : language === "typescript"
        ? "TypeScript source"
        : "JavaScript source";
    this.markScriptChanged();
  }
  private async checkTypeScript(): Promise<void> {
    if (this.language !== "typescript" && !this.reviewingTypeScript) {
      return;
    }
    const model = this.draftModel!;
    const version = model.getVersionId();
    const { getTypeScriptWorker } = await loadMonaco();
    const check = async () => {
      // Monaco registers rich language services after attaching the first model.
      // Publishing can be requested before that asynchronous registration finishes.
      const started = performance.now();
      let createWorker: Awaited<ReturnType<typeof getTypeScriptWorker>>;
      for (;;) {
        if (model.isDisposed() || model !== this.draftModel || model.getVersionId() !== version) {
          throw new Error(
            "Source changed during TypeScript checking. Retry with the current draft.",
          );
        }
        try {
          createWorker = await getTypeScriptWorker();
          break;
        } catch (error: unknown) {
          if (describeError(error) !== "TypeScript not registered!") {
            throw error;
          }
          if (performance.now() - started >= 5000) {
            throw new Error(
              "TypeScript is still starting. Check TypeScript again before publishing.",
              { cause: error },
            );
          }
          await new Promise<void>((resolve) => setTimeout(resolve, 50));
        }
      }
      if (model.isDisposed() || model !== this.draftModel || model.getVersionId() !== version) {
        throw new Error("Source changed during TypeScript checking. Retry with the current draft.");
      }
      this.handlerContractModel ??= this.monaco!.editor.createModel(
        handlerContractSource,
        "typescript",
        this.monaco!.Uri.parse("file:///transmog-scripts/draft/handlers.ts"),
      );
      const contractModel = this.handlerContractModel;
      const worker = await createWorker(model.uri, contractModel.uri);
      const contractDiagnostics = await worker.getSemanticDiagnostics(contractModel.uri.toString());
      const navigation: { childItems?: Array<{ text: string; spans: Array<{ start: number }> }> } =
        await worker.getNavigationTree(model.uri.toString());
      const symbols = navigation.childItems ?? [];
      const diagnostics = [
        ...(await worker.getSyntacticDiagnostics(model.uri.toString())),
        ...(await worker.getSemanticDiagnostics(model.uri.toString())),
        ...contractDiagnostics.map((item) => {
          const line = contractModel.getPositionAt(item.start ?? 0).lineNumber;
          const handler = handlerContracts[line - 4]?.[0];
          const symbol = symbols.find((item) => item.text === handler);
          return { ...item, start: symbol?.spans[0]?.start ?? 0 };
        }),
      ];
      if (model.isDisposed() || model !== this.draftModel || model.getVersionId() !== version) {
        throw new Error("Source changed during TypeScript checking. Retry with the current draft.");
      }
      const errors = diagnostics.filter((item) => item.category === 1);
      this.typeScriptIssues = errors.slice(0, 20).map((item) => {
        const position = model.getPositionAt(item.start ?? 0);
        return {
          line: position.lineNumber,
          column: position.column,
          message: this.diagnosticMessage(item.messageText),
        };
      });
      this.typeScriptIssue = errors.length > 0;
      if (errors.length) {
        throw new Error(
          `TypeScript has ${errors.length} error(s). Choose an issue below to fix it, or ${this.reviewingTypeScript ? "Keep JavaScript" : "Edit JavaScript"}.`,
        );
      }
    };
    let timer: ReturnType<typeof setTimeout> | undefined;
    try {
      await Promise.race([
        check(),
        new Promise<never>((_, reject) => {
          timer = setTimeout(
            () =>
              reject(
                new Error(
                  `TypeScript checking is unavailable. Retry, or ${this.reviewingTypeScript ? "Keep JavaScript" : "Edit JavaScript"}.`,
                ),
              ),
            15000,
          );
        }),
      ]);
    } finally {
      clearTimeout(timer);
    }
  }
  private async refreshAuthoringStatus(): Promise<void> {
    const request = ++this.diagnosticsVersion;
    const version = this.editVersion;
    if (!this.scriptReady) {
      return;
    }
    try {
      await this.refreshSourceAnalysis();
    } catch (error) {
      if (request === this.diagnosticsVersion && this.current(version)) {
        this.authoringStatus = describeError(error);
      }
      return;
    }
    if (!this.current(version) || request !== this.diagnosticsVersion) {
      return;
    }
    if (!this.sourceEditor!.getValue().trim()) {
      this.authoringStatus = "";
      return;
    }
    if (this.language === "javascript" && !this.reviewingTypeScript) {
      this.authoringStatus =
        "Editing JavaScript. Retained TypeScript is used again only by your explicit choice.";
      return;
    }
    this.authoringStatus = "Checking TypeScript…";
    await new Promise<void>((resolve) => setTimeout(resolve, 250));
    if (request !== this.diagnosticsVersion || !this.current(version)) {
      return;
    }
    try {
      await this.checkTypeScript();
      if (request === this.diagnosticsVersion && this.current(version)) {
        this.authoringStatus = "TypeScript checks passed.";
      }
    } catch (error: unknown) {
      if (request === this.diagnosticsVersion && this.current(version)) {
        this.typeScriptIssue = true;
        this.authoringStatus = `${describeError(error)} ${this.runtimeIssue ? "The applied script is unavailable; see the runtime issue." : this.appliedBuildText}`;
      }
    }
  }
  async editJavaScript(): Promise<void> {
    this.closeMenu();
    await this.runScript("Opening JavaScript draft…", async () => {
      const version = this.editVersion;
      try {
        const status = await invoke<ScriptStatus>("script_status");
        if (!this.current(version)) {
          return this.changedDuring("language switching");
        }
        const build =
          status.built?.find((item) => item.manifest.id === "user-script") ??
          status.active.find((item) => item.manifest.id === "user-script");
        const seed = build?.javascript ?? "";
        const history =
          this.retainedSource && this.retainedSource !== seed
            ? this.rememberJavaScript(this.retainedSource)
            : this.javascriptHistory;
        this.setJavaScriptHistory(history);
        this.retainedSource = this.sourceEditor!.getValue();
        this.language = "javascript";
        this.replaceSource(build?.javascript ?? "", "javascript");
        this.closeComparison();
        this.feedback(
          build
            ? `Editing JavaScript from compiled build ${build.manifest.revision}${[...status.active, ...(status.paused ?? [])].some((item) => item.manifest.id === "user-script" && item.manifest.revision === build.manifest.revision && item.javascriptHash === build.javascriptHash) ? " (applied)" : " (not applied)"}. TypeScript edits and previous JavaScript drafts are retained. ${this.appliedBuildText}`
            : "No successful build exists. The JavaScript editor starts empty; your TypeScript is retained.",
        );
      } catch (error: unknown) {
        this.scriptFailure("Language switch failed", error);
      }
    });
  }
  reviewTypeScript(): void {
    this.closeMenu();
    if (
      this.scriptBusy ||
      this.reviewingTypeScript ||
      this.language !== "javascript" ||
      this.retainedSource === null
    ) {
      return;
    }
    this.reviewHandlers = this.sourceHandlers(this.sourceEditor!.getValue());
    this.reviewJavascript = this.sourceEditor!.getValue();
    this.reviewingTypeScript = true;
    this.replaceSource(this.retainedSource, "typescript");
    this.closeComparison();
    this.feedback(
      "Repair retained TypeScript if needed, then compare its generated JavaScript with your current JavaScript.",
    );
  }
  keepJavaScript(): void {
    if (this.scriptBusy) {
      return;
    }
    this.retainedSource = this.sourceEditor!.getValue();
    this.reviewingTypeScript = false;
    this.replaceSource(this.reviewJavascript, "javascript");
    this.closeComparison();
    this.feedback("Continuing with JavaScript. TypeScript edits are retained.");
  }
  async compareTypeScriptOutput(): Promise<void> {
    await this.runScript(
      "Checking retained TypeScript and preparing output comparison…",
      async () => {
        const version = this.editVersion;
        try {
          await this.checkTypeScript();
          const { draft, generation } = await this.prepareDraft();
          if (!this.current(version)) {
            return this.changedDuring("comparison");
          }
          const source = this.sourceEditor!.getValue();
          await invoke<ScriptCandidate>("validate_script", {
            draft: {
              ...draft,
              source,
              handlers: (await this.inspectSource(source, "typescript")).handlers,
              language: "typescript",
              retainedSource: this.reviewJavascript,
            },
            expectedGeneration: generation,
          });
          const status = await invoke<ScriptStatus>("script_status");
          if (!this.current(version)) {
            return this.changedDuring("comparison");
          }
          const build = status.built.find((item) => item.manifest.id === draft.id);
          if (!build || build.source !== source) {
            throw new Error("The build changed. Compare again.");
          }
          this.renderScriptStatus(status);
          this.updateDraftState();
          const ready = await this.showJavascriptComparison(
            this.reviewJavascript,
            build.javascript,
            "Current JavaScript (left) and TypeScript output (right)",
          );
          if (!ready || !this.current(version)) {
            return;
          }
          this.returnVersion = version;
          this.returnReady = true;
          this.feedback(
            "Review the JavaScript differences, then explicitly choose Use TypeScript output.",
          );
        } catch (error: unknown) {
          if (this.current(version)) {
            this.scriptFailure("Comparison failed", error);
          }
        }
      },
    );
  }
  useTypeScriptOutput(): void {
    if (!this.returnReady || this.returnVersion !== this.editVersion || this.scriptBusy) {
      return;
    }
    this.retainedSource = this.reviewJavascript;
    this.reviewingTypeScript = false;
    this.language = "typescript";
    this.sourceLabel = "TypeScript source";
    this.sourceEditor!.updateOptions({ ariaLabel: "Traffic script TypeScript source" });
    this.closeComparison();
    this.markScriptChanged();
    this.feedback(
      "TypeScript selected. Save and apply to publish its output; the previous JavaScript draft is retained.",
    );
  }
  private revealComparison(): void {
    if (!this.active || !this.isConnected || !this.diffVisible) {
      return;
    }
    const source = this.scriptEditor.closest("editor-surface") as EditorSurface;
    const diff = this.scriptDiffEditor.closest("editor-surface") as EditorSurface;
    if (source.expanded) {
      source.toggle();
      this.returnToExpandedSource = true;
      if (!diff.expanded) {
        diff.toggle();
      }
    } else if (!diff.expanded) {
      diff.scrollIntoView({ block: "nearest" });
    }
    this.revisionDiff?.getOriginalEditor().focus();
  }
  private async showJavascriptComparison(
    original: string,
    modified: string,
    label: string,
  ): Promise<boolean> {
    if (!this.active || !this.isConnected) {
      return false;
    }
    this.returnReady = false;
    this.disposeComparison();
    this.diffLabel = label;
    this.activeSettings = "";
    this.draftSettings = "";
    this.diffModels = [
      this.monaco!.editor.createModel(original, "javascript"),
      this.monaco!.editor.createModel(modified, "javascript"),
    ];
    this.diffStale = false;
    this.diffVisible = true;
    const models = this.diffModels;
    await this.$whenRendered();
    if (!this.active || !this.isConnected || !this.diffVisible || this.diffModels !== models) {
      return false;
    }
    this.revisionDiff = this.monaco!.editor.createDiffEditor(this.scriptDiffEditor, {
      automaticLayout: true,
      accessibilitySupport: "on",
      ariaLabel: label,
      readOnly: true,
      theme: this.monacoTheme(),
    });
    const viewModel = this.revisionDiff.createViewModel({
      original: this.diffModels[0]!,
      modified: this.diffModels[1]!,
    });
    this.diffViewModel = viewModel;
    this.revisionDiff.setModel(viewModel);
    this.revealComparison();
    await viewModel.waitForDiff();
    return this.isConnected && this.diffViewModel === viewModel && this.diffVisible;
  }
  async viewAppliedJavaScript(): Promise<void> {
    this.closeMenu();
    await this.runScript("Opening applied JavaScript...", async () => {
      const version = this.editVersion;
      try {
        const status = await invoke<ScriptStatus>("script_status");
        if (!this.current(version)) {
          return;
        }
        const applied =
          status.active.find((item) => item.manifest.id === "user-script") ??
          status.paused?.find((item) => item.manifest.id === "user-script");
        if (!applied) {
          throw new Error("No applied JavaScript is available.");
        }
        await this.showJavascriptComparison(
          applied.javascript,
          applied.javascript,
          `Applied JavaScript - build ${applied.manifest.revision}`,
        );
      } catch (error: unknown) {
        if (this.current(version)) {
          this.scriptFailure("Applied JavaScript unavailable", error);
        }
      }
    });
  }
  async resumeScript(): Promise<void> {
    await this.runScript("Resuming applied JavaScript…", async () => {
      try {
        const status = await invoke<ScriptStatus>("script_status");
        const resumed = await invoke<ScriptStatus>("resume_script", {
          scriptId: "user-script",
          expectedGeneration: status.generation,
        });
        if (!this.isConnected) {
          return;
        }
        this.renderScriptStatus(resumed);
        this.updateDraftState();
        this.feedback("Previously applied JavaScript resumed. Draft edits remain unapplied.");
      } catch (error: unknown) {
        this.scriptFailure("Resume failed", error);
      }
    });
  }
  private requireSavedBaseline(status: ScriptStatus): void {
    const saved = editingDraft(status);
    if (
      (saved ? scriptFingerprint(saved) : "") !==
      (this.savedDraft ? scriptFingerprint(this.savedDraft) : "")
    ) {
      this.conflictSaved = saved ? structuredClone(saved) : null;
      this.conflictReviewed = false;
      this.conflictVisible = true;
      throw new Error(
        "The saved script changed in another window. Compare the saved script before replacing it.",
      );
    }
  }
  async compareSavedScript(): Promise<void> {
    await this.runScript("Comparing your draft with the saved script...", async () => {
      const version = this.editVersion;
      try {
        const status = await invoke<ScriptStatus>("script_status");
        if (!this.current(version)) {
          return;
        }
        const saved = editingDraft(status);
        if (!saved) {
          throw new Error("The saved script is no longer available. Your draft is preserved.");
        }
        this.conflictSaved = structuredClone(saved);
        const ready = await this.showSourceComparison(
          saved,
          this.scriptDraft(),
          "Saved in another window (left) and your draft (right)",
        );
        if (ready && this.current(version)) {
          this.conflictReviewed = true;
        }
      } catch (error: unknown) {
        if (this.current(version)) {
          this.scriptFailure("Conflict comparison failed", error);
        }
      }
    });
  }
  keepMyDraft(): void {
    if (this.scriptBusy || !this.conflictSaved || !this.conflictReviewed) {
      return;
    }
    this.savedDraft = structuredClone(this.conflictSaved);
    this.savedFingerprint = scriptFingerprint(authoringDraft(this.savedDraft));
    this.conflictVisible = false;
    this.closeComparison();
    this.updateDraftState();
    this.feedback("Your draft is kept. Save it explicitly to replace the reviewed saved version.");
  }
  loadSavedDraft(): void {
    if (this.scriptBusy || !this.conflictSaved || !this.conflictReviewed) {
      return;
    }
    this.previousConflictDraft = this.scriptDraft();
    this.savedDraft = structuredClone(this.conflictSaved);
    this.savedFingerprint = scriptFingerprint(authoringDraft(this.savedDraft));
    this.conflictVisible = false;
    this.applyDraft(this.savedDraft);
    this.canUndoSavedLoad = true;
    this.feedback(
      "Saved script loaded. Restore your previous draft if needed; live traffic is unchanged.",
    );
  }
  restorePreviousDraft(): void {
    if (this.scriptBusy || !this.previousConflictDraft) {
      return;
    }
    const previous = this.previousConflictDraft;
    this.previousConflictDraft = this.scriptDraft();
    this.applyDraft(previous);
    this.feedback("Previous draft restored. Save and apply are explicit.");
  }
  private setJavaScriptHistory(history: string[]): void {
    this.javascriptHistory = [...history];
    this.historyEntries = history.map((source, index) => ({
      source,
      index,
      label: `JavaScript draft ${index + 1}`,
    }));
  }
  private rememberJavaScript(source: string, history = this.javascriptHistory): string[] {
    if (!source || history.includes(source)) {
      return [...history];
    }
    if (history.length >= 8) {
      throw new Error(
        "Previous JavaScript drafts are full. Remove a draft below before retaining another.",
      );
    }
    return [source, ...history];
  }
  historyToggled(event: Event): void {
    this.historyOpen = (event.currentTarget as HTMLDetailsElement).open;
  }
  async restoreJavaScriptDraft(index: number): Promise<void> {
    const focus = captureFocus(this);
    const source = this.javascriptHistory[index];
    if (this.scriptBusy || this.reviewingTypeScript || source === undefined) {
      return;
    }
    try {
      const currentJs =
        this.language === "javascript" ? this.sourceEditor!.getValue() : this.retainedSource;
      const history = this.javascriptHistory.filter((_, item) => item !== index);
      this.setJavaScriptHistory(
        currentJs && currentJs !== source ? this.rememberJavaScript(currentJs, history) : history,
      );
      const typescript =
        this.language === "typescript" ? this.sourceEditor!.getValue() : this.retainedSource;
      this.retainedSource = typescript;
      this.language = "javascript";
      this.replaceSource(source, "javascript");
      this.closeComparison();
      this.historyOpen = false;
      this.feedback(
        "Previous JavaScript draft restored. Current JavaScript was retained. Save and apply to change live traffic.",
      );
      const current = captureRenderScope(this, () => [
        this.editVersion,
        this.active,
        this.language,
      ]);
      await this.$whenRendered();
      if (current() && focus() && this.active) {
        this.scriptEditor.scrollIntoView({ block: "nearest" });
        this.focusEditor();
      }
    } catch (error: unknown) {
      this.scriptFailure("Restore failed", error);
    }
  }
  removeJavaScriptDraft(index: number): void {
    if (
      this.scriptBusy ||
      this.reviewingTypeScript ||
      this.javascriptHistory[index] === undefined
    ) {
      return;
    }
    this.removedHistorySource = this.javascriptHistory[index]!;
    this.setJavaScriptHistory(this.javascriptHistory.filter((_, item) => item !== index));
    this.canUndoHistoryRemoval = true;
    this.markScriptChanged();
  }
  undoJavaScriptRemoval(): void {
    if (this.scriptBusy || this.removedHistorySource === null) {
      return;
    }
    try {
      this.setJavaScriptHistory(this.rememberJavaScript(this.removedHistorySource));
      this.canUndoHistoryRemoval = false;
      this.removedHistorySource = null;
      this.markScriptChanged();
    } catch (error: unknown) {
      this.scriptFailure("Undo failed", error);
    }
  }
  private diagnosticMessage(value: unknown): string {
    if (typeof value === "string") {
      return value;
    }
    if (typeof value === "object" && value !== null && "messageText" in value) {
      const next =
        "next" in value && Array.isArray(value.next)
          ? value.next.map((item: unknown) => this.diagnosticMessage(item)).join(" ")
          : "";
      return `${String(value.messageText)}${next ? ` ${next}` : ""}`;
    }
    return String(value);
  }
  retryTypeScriptCheck(): void {
    void this.refreshAuthoringStatus();
  }
  goToTypeScriptIssue(issue: { line: number; column: number }): void {
    this.sourceEditor?.setPosition({ lineNumber: issue.line, column: issue.column });
    this.sourceEditor?.revealLineInCenter(issue.line);
    this.focusEditor();
  }
  private updateRuntimeStatus(status: ScriptRuntimeStatus[]): void {
    const runtime = status.find(
      (item) => item.scriptId === "user-script" && item.revision === this.appliedRevision,
    );
    this.runtimeDetails = runtime
      ? [
          {
            label: `Applied build ${runtime.revision}`,
            exception: runtime.exception,
            logs: runtime.logs,
            logRunsOmitted: runtime.logRunsOmitted,
          },
        ]
      : [];
    this.runtimeIssue =
      this.scriptActive && runtime && !runtime.available
        ? (runtime.error ?? "The applied script is unavailable.")
        : "";
    if (this.runtimeIssue) {
      this.activeScriptText = `Unavailable - applied build ${this.appliedRevision}`;
    } else if (this.scriptActive) {
      this.activeScriptText = `On - applied build ${this.appliedRevision}${runtime?.debugging ? " · Debugger reserved" : ""}`;
    }
  }
  private stopRuntimeRefresh(): void {
    if (this.runtimeTimer !== null) {
      clearTimeout(this.runtimeTimer);
      this.runtimeTimer = null;
    }
  }
  private scheduleRuntimeRefresh(): void {
    this.stopRuntimeRefresh();
    if (!this.active || !this.scriptReady || !this.isConnected) {
      return;
    }
    this.runtimeTimer = setTimeout(() => {
      void this.refreshRuntime();
    }, 1000);
  }
  private async refreshRuntime(): Promise<void> {
    try {
      if (!this.active || !this.isConnected || this.scriptBusy) {
        return;
      }
      const revision = this.appliedRevision;
      const runtimes = await invoke<ScriptRuntimeStatus[]>("script_runtime_status");
      if (
        !this.active ||
        !this.isConnected ||
        this.scriptBusy ||
        revision !== this.appliedRevision
      ) {
        return;
      }
      const current = runtimes.find((item) => item.scriptId === "user-script");
      if ((current?.revision ?? null) !== revision) {
        const status = await invoke<ScriptStatus>("script_status");
        if (
          !this.active ||
          !this.isConnected ||
          this.scriptBusy ||
          revision !== this.appliedRevision
        ) {
          return;
        }
        this.renderScriptStatus(status);
        this.updateDraftState();
      } else {
        this.updateRuntimeStatus(runtimes);
      }
    } catch {
      /* A later refresh or explicit retry can recover; authored work is preserved. */
    } finally {
      this.scheduleRuntimeRefresh();
    }
  }
  async retryScript(): Promise<void> {
    await this.runScript("Retrying the applied JavaScript build...", async () => {
      try {
        const status = await invoke<ScriptStatus>("script_status");
        const result = await invoke<ScriptStatus>("retry_script", {
          scriptId: "user-script",
          expectedGeneration: status.generation,
        });
        if (!this.isConnected) {
          return;
        }
        this.renderScriptStatus(result);
        this.updateDraftState();
        this.feedback("Applied JavaScript is available again. Draft edits are unchanged.");
      } catch (error: unknown) {
        this.scriptFailure("Retry failed", error);
      }
    });
  }
  private feedback(message: string): void {
    this.scriptText = message;
    this.statusKind = "success";
  }
  private scriptFailure(prefix: string, error: unknown): void {
    if (prefix !== "Sandbox test aborted") {
      this.operationDetails = [errorEvidence(error, prefix)];
    }
    this.candidate = null;
    const message = describeError(error);
    const conflict =
      /revision must increase|candidate is unknown|workspace changed|newer script draft/.test(
        message,
      );
    const recovery = this.conflictVisible
      ? "Your edits are preserved. Compare with the saved script, then explicitly keep your draft or load the saved version."
      : conflict
        ? "The workspace changed. Run the action again to validate the current edits."
        : prefix === "Validation failed" || prefix === "Sandbox test aborted"
          ? "Review the source, capabilities, and test input, then retry."
          : "Your draft and the previously active script are preserved. Try the action again.";
    this.scriptText = `${prefix}: ${message}\n\n${recovery}`;
    this.statusKind = "error";
    if (prefix !== "Validation failed" || this.typeScriptIssue) {
      return;
    }
    const model = this.sourceEditor?.getModel();
    if (model) {
      this.monaco!.editor.setModelMarkers(model, "transmog-rust", [
        {
          severity: this.monaco!.MarkerSeverity.Error,
          message,
          startLineNumber: 1,
          startColumn: 1,
          endLineNumber: 1,
          endColumn: Math.max(2, model.getLineMaxColumn(1)),
        },
      ]);
    }
  }
}
ScriptEditor.define("script-editor");
