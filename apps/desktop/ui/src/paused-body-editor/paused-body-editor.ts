import { attr, observable } from "@microsoft/webui-framework";
import type * as Monaco from "monaco-editor/editor/editor.api";
import "../breakpoint-draft-review/breakpoint-draft-review.js";
import "../editor-surface/editor-surface.js";
import "../query-editor/query-editor.js";
import { formatJsonSource, parseJsonSource } from "../body-source-viewer/json-source.js";
import type { BreakpointDraftReviewInput } from "../breakpoint-draft-review/breakpoint-draft-review.js";
import { loadMonaco, waitForStyles } from "../editor-runtime.js";
import type { EditorSurface } from "../editor-surface/editor-surface.js";
import type { QueryChangeDetail } from "../query-editor/query-editor.js";
import { captureFocus } from "../rendering.js";
import type { BodyMode } from "../response-body-codec.js";
import { describeError } from "../utilities.js";
import { WorkspaceElement } from "../workspace-element.js";
import { changeBreakpointBodyMode, type BreakpointBodyDraft } from "./body-draft.js";

export interface BreakpointBodyExpansion {
  expanded: boolean;
  restoreFocus: boolean;
}

export class PausedBodyEditor extends WorkspaceElement {
  @attr theme = "system";
  @attr label = "Body";
  @attr({ mode: "boolean" }) disabled = false;
  @observable contentType = "";
  @observable editorLoaded = false;
  @observable editorReady = false;
  @observable bodyEditorError = "";
  @observable breakpointBodyMode: BodyMode = "text";
  @observable breakpointBodyText = "";
  @observable breakpointBodyLabel = "Body text";
  @observable breakpointBodyJson = false;
  @observable breakpointBodyForm = false;
  @observable breakpointExpanded = false;
  @observable breakpointExpandedReview: BreakpointDraftReviewInput | null = null;
  @observable breakpointExpandedPrimaryLabel = "";
  @observable breakpointExpandedOriginalLabel = "Continue original";
  @observable breakpointExpandedOriginalShortcut: string | null = null;
  @observable breakpointExpandedCanFollow = false;
  @observable breakpointExpandedFollow = false;
  @observable breakpointExpandedLocal = false;
  @observable breakpointExpandedAbort = false;
  @observable breakpointExpandedDeadline = "";
  @observable breakpointExpandedOutcome = "";
  @observable breakpointExpandedError = "";
  @observable breakpointExpandedValidation = "";
  bodySurface?: EditorSurface;
  breakpointBodyFallback!: HTMLTextAreaElement;
  breakpointBodyHost!: HTMLDivElement;
  breakpointBodyStyles!: HTMLLinkElement;
  breakpointBodyOutcome!: HTMLParagraphElement;
  breakpointExpandedFollowInput?: HTMLInputElement;
  private draft: BreakpointBodyDraft | null = null;
  private suppliedDraft: BreakpointBodyDraft | null = null;
  private editor: Monaco.editor.IStandaloneCodeEditor | null = null;
  private model: Monaco.editor.ITextModel | null = null;
  private listener: Monaco.IDisposable | null = null;
  private monaco: typeof Monaco | null = null;
  private visibility: IntersectionObserver | null = null;
  private generation = 0;
  private applying = false;
  private readonly systemTheme = window.matchMedia("(prefers-color-scheme: dark)");
  private readonly forcedColors = window.matchMedia("(forced-colors: active)");
  private readonly updateTheme = (): void => this.themeChanged();

  set draftState(draft: BreakpointBodyDraft | null) {
    if (draft && this.suppliedDraft !== draft) {
      this.suppliedDraft = draft;
      this.bodyEditorError = "";
      this.applyDraft(draft);
    }
  }

  protected hydratedCallback(): void {
    this.systemTheme.addEventListener("change", this.updateTheme);
    this.forcedColors.addEventListener("change", this.updateTheme);
    this.visibility = new IntersectionObserver((entries) => {
      if (entries.some((entry) => entry.isIntersecting)) {
        this.visibility?.disconnect();
        void this.ensureEditor(++this.generation);
      }
    });
    this.visibility.observe(this);
  }

  contentTypeChanged(): void {
    const type = this.contentType.split(";", 1)[0]?.trim().toLowerCase() ?? "";
    this.breakpointBodyJson = type === "application/json" || type.endsWith("+json");
    this.breakpointBodyForm = type === "application/x-www-form-urlencoded";
    this.updateLanguage();
  }

  private editorTheme(): string {
    const dark = this.theme === "dark" || (this.theme === "system" && this.systemTheme.matches);
    return this.forcedColors.matches ? (dark ? "hc-black" : "hc-light") : dark ? "vs-dark" : "vs";
  }

  themeChanged(): void {
    this.monaco?.editor.setTheme(this.editorTheme());
  }

  disabledChanged(): void {
    this.editor?.updateOptions({ readOnly: this.disabled, domReadOnly: this.disabled });
  }

  private language(): string {
    return this.breakpointBodyMode === "text" && this.breakpointBodyJson ? "json" : "plaintext";
  }

  private updateLanguage(): void {
    if (this.model) {
      this.monaco?.editor.setModelLanguage(this.model, this.language());
    }
  }

  private applyDraft(draft: BreakpointBodyDraft): void {
    this.draft = draft;
    this.breakpointBodyText = draft.text;
    this.breakpointBodyMode = draft.mode;
    this.breakpointBodyLabel = draft.mode === "text" ? "Body text" : "Body hex bytes";
    this.editor?.updateOptions({ ariaLabel: this.breakpointBodyLabel });
    if (this.model) {
      this.applying = true;
      this.setModelText(this.model, draft.text);
      this.applying = false;
      this.updateLanguage();
    }
    if (this.breakpointBodyFallback) {
      this.breakpointBodyFallback.value = draft.text;
    }
  }

  private setModelText(model: Monaco.editor.ITextModel, text: string): void {
    // The encoding layer handles the wire BOM. Keep any following U+FEFF editable in Monaco.
    if (text.startsWith("\uFEFF")) {
      model.setValue("");
      model.applyEdits([{ range: model.getFullModelRange(), text }]);
    } else {
      model.setValue(text);
    }
    model.setEOL(this.monaco!.editor.EndOfLineSequence.LF);
  }

  fallbackChanged(event: Event): void {
    this.editText((event.currentTarget as HTMLTextAreaElement).value);
  }

  private editText(text: string): void {
    if (!this.applying && !this.disabled && this.draft && text !== this.draft.text) {
      this.bodyEditorError = "";
      this.draft = { ...this.draft, text };
      this.breakpointBodyText = text;
      this.$emit("breakpoint-body-change", this.draft);
    }
  }

  changeMode(mode: BodyMode): void {
    if (!this.draft || this.disabled || this.draft.mode === mode) {
      return;
    }
    try {
      const draft = changeBreakpointBodyMode(this.draft, mode, this.contentType);
      this.bodyEditorError = "";
      this.applyDraft(draft);
      this.$emit("breakpoint-body-change", draft);
    } catch (error: unknown) {
      this.bodyEditorError = describeError(error);
    }
  }

  formChanged(event: CustomEvent<QueryChangeDetail>): void {
    this.replaceText(event.detail.value);
  }

  formatJson(): void {
    if (!this.draft || this.disabled || this.breakpointBodyMode !== "text") {
      return;
    }
    try {
      this.replaceText(formatJsonSource(parseJsonSource(this.draft.text)));
    } catch {
      this.bodyEditorError = "Enter valid JSON within the formatting limit.";
    }
  }

  private replaceText(value: string): void {
    if (this.disabled) {
      return;
    }
    if (this.editor && this.model) {
      this.editor.pushUndoStop();
      this.editor.executeEdits("breakpoint-body", [
        { range: this.model.getFullModelRange(), text: value },
      ]);
      this.editor.pushUndoStop();
    } else {
      this.editText(value);
      this.breakpointBodyFallback.value = value;
    }
  }

  setExpanded(): void {
    this.breakpointExpanded = true;
    this.$emit("breakpoint-body-expansion", {
      expanded: true,
      restoreFocus: false,
    } satisfies BreakpointBodyExpansion);
    this.focusEditor();
  }

  setRestored(event: CustomEvent<boolean>): void {
    this.breakpointExpanded = false;
    this.$emit("breakpoint-body-expansion", {
      expanded: false,
      restoreFocus: event.detail,
    } satisfies BreakpointBodyExpansion);
  }

  chooseDecision(action: "continue" | "edited" | "abort" | "local"): void {
    this.$emit("breakpoint-body-decision", action);
  }

  toggleResponsePause(event: Event): void {
    this.$emit("breakpoint-body-follow", (event.currentTarget as HTMLInputElement).checked);
  }

  breakpointExpandedFollowChanged(): void {
    if (this.breakpointExpandedFollowInput) {
      this.breakpointExpandedFollowInput.checked = this.breakpointExpandedFollow;
    }
  }

  hasTextFocus(): boolean {
    return this.editor?.hasTextFocus() ?? false;
  }

  focusEditor(): void {
    if (this.editor) {
      this.editor.layout();
      this.editor.focus();
    } else {
      this.breakpointBodyFallback?.focus();
    }
  }

  focusOutcome(): void {
    if (this.breakpointExpanded && this.breakpointBodyOutcome?.getClientRects().length) {
      this.breakpointBodyOutcome.focus();
    }
  }

  private async ensureEditor(generation: number): Promise<void> {
    const current = (): boolean => this.isConnected && generation === this.generation;
    try {
      this.monaco = (await loadMonaco()).monaco;
      if (!current()) {
        return;
      }
      this.editorLoaded = true;
      await this.$whenRendered();
      if (!current()) {
        return;
      }
      await waitForStyles(this.breakpointBodyStyles);
      if (!current()) {
        return;
      }
      const root = this.getRootNode() as Document | ShadowRoot;
      const fallback = this.breakpointBodyFallback;
      const transferFocus = root.activeElement === fallback;
      const focus = captureFocus(this);
      this.model = this.monaco.editor.createModel("", this.language());
      this.setModelText(this.model, this.breakpointBodyText);
      this.editor = this.monaco.editor.create(this.breakpointBodyHost, {
        model: this.model,
        automaticLayout: true,
        accessibilitySupport: "on",
        ariaLabel: this.breakpointBodyLabel,
        minimap: { enabled: false },
        tabFocusMode: true,
        theme: this.editorTheme(),
        readOnly: this.disabled,
        domReadOnly: this.disabled,
        wordWrap: "on",
      });
      this.listener = this.model.onDidChangeContent(() => this.editText(this.model!.getValue()));
      this.editorReady = true;
      await this.$whenRendered();
      if (current() && transferFocus && focus()) {
        const { selectionStart, selectionEnd, selectionDirection } = fallback;
        const backward = selectionDirection === "backward";
        const anchor = this.model.getPositionAt(backward ? selectionEnd : selectionStart);
        const cursor = this.model.getPositionAt(backward ? selectionStart : selectionEnd);
        this.editor.setSelection({
          selectionStartLineNumber: anchor.lineNumber,
          selectionStartColumn: anchor.column,
          positionLineNumber: cursor.lineNumber,
          positionColumn: cursor.column,
        });
        this.focusEditor();
        this.editor.revealPositionInCenterIfOutsideViewport(cursor);
      }
    } catch {
      if (current()) {
        this.disposeEditor();
        this.bodyEditorError = "The syntax editor could not load. The body remains editable here.";
      }
    }
  }

  private disposeEditor(): void {
    this.listener?.dispose();
    this.editor?.dispose();
    this.model?.dispose();
    this.listener = null;
    this.editor = null;
    this.model = null;
    this.editorReady = false;
  }

  disconnectedCallback(): void {
    this.generation++;
    this.visibility?.disconnect();
    this.systemTheme.removeEventListener("change", this.updateTheme);
    this.forcedColors.removeEventListener("change", this.updateTheme);
    this.disposeEditor();
    super.disconnectedCallback();
  }
}

PausedBodyEditor.define("paused-body-editor");
