import { WebUIElement, attr, observable } from "@microsoft/webui-framework";
import type * as Monaco from "monaco-editor/editor/editor.api";
import { loadMonaco, waitForStyles } from "../editor-runtime.js";
import {
  boundedCopy,
  CopyError,
  copyGesture,
  requestCopy,
  type CopyAction,
} from "../inspection-copy.js";
import { copied } from "../context-menu.js";
import { selectedConverterText } from "../converter-selection.js";
import { activeElement, captureFocus, renderPresentation, trackScrollInput } from "../rendering.js";
import { describeError } from "../utilities.js";
import {
  SOURCE_EDITOR_BYTES,
  isJsonSource,
  sourceLanguage,
  type BodySourcePreview,
  type SourceFields,
  type SourceLanguage,
} from "./source.js";
import {
  formatJsonSource,
  jsonCopyActions,
  jsonNodeAt,
  jsonSnapshot,
  JsonSourceError,
  parseJsonSource,
  replaceJsonSourceValue,
  type JsonSourceDocument,
  type JsonSourceNode,
} from "./json-source.js";
import type { StructuredSnapshot } from "../extension-visualizer/models.js";

let modelSequence = 0;
type SourceScroll = { scrollTop: number; scrollLeft: number };
type SavedSourceScroll = {
  position: SourceScroll;
  input: ReturnType<typeof trackScrollInput> | null;
};
const syntaxFailureNotice = "Syntax preview unavailable. Plain text remains available.";
const largePreviewNotice =
  "This larger preview is shown as plain text. Syntax highlighting, folding and Find are available for previews up to 1 MiB; lower Preview limit in Body options to use them.";
const requiresFallback = (text: string): boolean =>
  text.length > SOURCE_EDITOR_BYTES || new TextEncoder().encode(text).length > SOURCE_EDITOR_BYTES;
const sameSource = (current: BodySourcePreview, next: BodySourcePreview): boolean =>
  current.text === next.text &&
  current.originalText === next.originalText &&
  current.formatted === next.formatted &&
  current.fullJson === next.fullJson &&
  current.mediaType === next.mediaType;
const incompleteJsonNotice = (truncated: boolean): string =>
  truncated
    ? "JSON fields are unavailable for this incomplete preview. Source copying remains available."
    : "JSON fields are unavailable because this preview is not a complete JSON document. Source copying remains available.";
/** An inert, bounded source view. The host owns copying; Monaco owns navigation. */
export class BodySourceViewer extends WebUIElement {
  @attr({ mode: "boolean" }) active = false;
  @attr({ mode: "boolean" }) draftBodyEditable = false;
  @observable preview: BodySourcePreview | null = null;
  @observable bodySourceText = "";
  @observable sourceEditorReady = false;
  @observable sourceEditorLoaded = false;
  @observable sourceEditorLimited = false;
  @observable sourceWrap = true;
  @observable sourceStatus = "";
  @observable language = "auto";
  @observable sourceMode = "source";
  @observable sourceHasFields = false;
  @observable sourceSnapshot: StructuredSnapshot | null = null;
  @observable jsonEditName = "";
  @observable jsonEditText = "";
  @observable jsonEditError = "";
  jsonEditDialog?: HTMLDialogElement;
  jsonEditInput?: HTMLTextAreaElement;
  private jsonEdit: {
    preview: BodySourcePreview;
    node: JsonSourceNode;
    origin: Element | null;
  } | null = null;
  private snapshotId: string | null = null;
  private jsonDocument: JsonSourceDocument | null = null;
  private displayDocument: JsonSourceDocument | null = null;
  private jsonPrepared = false;
  private jsonLimited = false;
  private effectiveFormatted = false;
  private pendingReveal: string | null = null;
  private measuredText: string | null = null;
  private fallbackRevealRevision = 0;
  fallback!: HTMLPreElement;
  editorHost!: HTMLDivElement;
  overflowHost!: HTMLDivElement;
  sourceStyles!: HTMLLinkElement;
  private editor: Monaco.editor.IStandaloneCodeEditor | null = null;
  private model: Monaco.editor.ITextModel | null = null;
  private monaco: typeof Monaco | null = null;
  private generation = 0;
  private visible = false;
  private observer: IntersectionObserver | null = null;
  private savedView: Monaco.editor.ICodeEditorViewState | null = null;
  private savedScroll: SavedSourceScroll | null = null;
  private loading = false;
  private deferred = false;
  private sourceCopy: {
    current: () => boolean;
    completion: Promise<void>;
    release: () => void;
  } | null = null;
  private pendingFind = false;
  private readonly cancelFind = (): void => {
    this.pendingFind = false;
    this.pendingReveal = null;
  };
  private systemTheme = matchMedia("(prefers-color-scheme: dark)");
  private highContrast = matchMedia("(forced-colors: active)");
  private themeObserver: MutationObserver | null = null;
  private readonly themeListener = (): void => this.updateTheme();
  private readonly resume = (): void => {
    queueMicrotask(() => {
      if (this.deferred) {
        this.reconcile();
      }
    });
  };

  protected hydratedCallback(): void {
    // A delayed read can unmount the prior viewer. Publish the new pane's initial
    // capabilities even when a false default did not trigger an observable change.
    this.sourceHasFieldsChanged();
    this.sourceEditorLimitedChanged();
    this.editorHost.addEventListener("mousedown", this.pointerDown, true);
    this.editorHost.addEventListener("contextmenu", this.editorContext, true);
    this.editorHost.addEventListener("keydown", this.editorKey, true);
    this.editorHost.addEventListener("copy", this.copyEvent, true);
    this.systemTheme.addEventListener("change", this.themeListener);
    this.highContrast.addEventListener("change", this.themeListener);
    document.addEventListener("selectionchange", this.resume);
    document.addEventListener("focusin", this.resume);
    document.addEventListener("pointerdown", this.cancelFind, true);
    document.addEventListener("keydown", this.cancelFind, true);
    this.fallback.addEventListener("blur", this.resume);
    this.themeObserver = new MutationObserver(this.themeListener);
    const shell = this.getRootNode();
    if (shell instanceof ShadowRoot) {
      this.themeObserver.observe(shell.host, { attributes: true, attributeFilter: ["data-theme"] });
    }
    this.observer = new IntersectionObserver((entries) => {
      this.visible = entries.some((entry) => entry.isIntersecting);
      this.reconcile();
    });
    this.observer.observe(this);
  }
  activeChanged(): void {
    if (!this.active) {
      this.pendingFind = false;
      this.pendingReveal = null;
    }
    this.reconcile();
  }
  sourceModeChanged(): void {
    if (this.sourceMode === "fields") {
      this.rememberFallbackScroll();
    } else if (this.preview?.truncated && this.sourceHasFields) {
      // A live update kept an already open snapshot while the prefix was unchanged.
      // Once the user leaves it, only the incomplete source is current.
      this.releaseJson(true);
    }
    this.generation++;
    this.reconcile();
  }
  draftBodyEditableChanged(): void {
    if (!this.draftBodyEditable) {
      this.clearJsonEdit();
    }
    this.sourceSnapshot = null;
    this.reconcile();
  }
  sourceHasFieldsChanged(): void {
    this.$emit("source-fields", {
      available: this.sourceHasFields,
      formatted: this.effectiveFormatted,
      prefixOmitted: this.effectiveFormatted && !!this.jsonDocument?.prefixLength,
    } satisfies SourceFields);
  }
  sourceEditorLimitedChanged(): void {
    this.$emit("source-limited", this.sourceEditorLimited);
  }
  private canReuseDisplay(current: BodySourcePreview, next: BodySourcePreview): boolean {
    if (!sameSource(current, next)) {
      return false;
    }
    // Identical bytes can change from a complete JSON document to a prefix.
    // Fields can retain its snapshot, but Source must show the original text.
    return (
      current.truncated === next.truncated ||
      (next.truncated &&
        (this.sourceSnapshot !== null ||
          !this.effectiveFormatted ||
          this.bodySourceText === next.originalText))
    );
  }
  previewChanged(previous: BodySourcePreview | null | undefined): void {
    const { preview, editor, model } = this;
    if (
      preview &&
      previous?.key === preview.key &&
      this.canReuseDisplay(previous, preview) &&
      (previous.truncated === preview.truncated || preview.liveUpdate) &&
      previous.draftKey === preview.draftKey &&
      Boolean(previous.draftEdit) === Boolean(preview.draftEdit)
    ) {
      if (previous.truncated !== preview.truncated && this.jsonPrepared) {
        if (this.sourceMode === "fields" && this.sourceSnapshot) {
          // Retain the selected snapshot until the user leaves Fields.
          this.jsonLimited = true;
        } else {
          // Refresh capabilities without replacing a live Monaco model or its selection.
          this.releaseJson(true);
          this.reconcile();
          return;
        }
      }
      if (this.jsonLimited) {
        this.$emit("source-json-limit", preview);
      }
      if (this.jsonEdit?.preview === previous) {
        this.jsonEdit.preview = preview;
      }
      return;
    }
    if (
      preview?.liveUpdate &&
      previous &&
      editor &&
      model &&
      this.isSourceAppend(previous, preview) &&
      !requiresFallback(preview.text)
    ) {
      const priorText = previous.text;
      let start = priorText.length;
      // Monaco already normalized a trailing CR to LF before the next chunk arrived.
      if (priorText.endsWith("\r") && preview.text[start] === "\n") {
        start++;
      }
      const tail = preview.text.slice(start).replace(/\r\n?/g, "\n");
      const end = model.getPositionAt(model.getValueLength());
      const view = editor.saveViewState();
      model.applyEdits([
        {
          range: {
            startLineNumber: end.lineNumber,
            startColumn: end.column,
            endLineNumber: end.lineNumber,
            endColumn: end.column,
          },
          text: tail,
        },
      ]);
      if (view) {
        editor.restoreViewState(view);
      }
      this.bodySourceText = preview.text;
      if (this.jsonPrepared) {
        this.releaseJson(true);
        this.sourceStatus = "";
        this.prepareJson();
      }
      return;
    }
    this.pendingFind = false;
    this.pendingReveal = null;
    const sameDraft = !!preview?.draftKey && previous?.draftKey === preview.draftKey;
    if (sameDraft) {
      this.rememberFallbackScroll();
    }
    this.releaseJson(true, sameDraft);
    this.generation++;
    this.disposeEditor();
    if (!sameDraft) {
      this.saveSourceScroll(preview?.draftKey ? { scrollTop: 0, scrollLeft: 0 } : null);
    }
    if (!sameDraft || previous.formatted !== preview.formatted) {
      this.savedView = null;
    }
    this.bodySourceText = this.preview?.formatted
      ? (this.preview.originalText ?? this.preview.text)
      : (this.preview?.text ?? "");
    this.sourceStatus = "";
    this.reconcile();
  }
  private isSourceAppend(current: BodySourcePreview, next: BodySourcePreview): boolean {
    return (
      current.key === next.key &&
      !current.formatted &&
      !next.formatted &&
      current.mediaType === next.mediaType &&
      next.text.length > current.text.length &&
      next.text.startsWith(current.text)
    );
  }
  shouldDeferLiveUpdate(next: BodySourcePreview | null): boolean {
    const current = this.preview;
    if (!current || (next && this.canReuseDisplay(current, next))) {
      return false;
    }
    if (this.sourceMode === "fields" && this.sourceHasFields) {
      // Replacing the structured snapshot resets the field selection and expansion.
      return true;
    }
    if (next && this.isSourceAppend(current, next)) {
      if (this.editor && this.model) {
        return requiresFallback(next.text);
      }
      return this.readingFallback(true);
    }
    return !!this.copyInteractionCompletion || this.isReadingSource();
  }
  get copyInteractionCompletion(): Promise<void> | null {
    return this.sourceCopy?.current() ? this.sourceCopy.completion : null;
  }
  private isReadingSource(): boolean {
    const { editor } = this;
    const selection = editor?.getSelection();
    return (
      (!!editor &&
        (editor.hasWidgetFocus() ||
          (!!selection && !selection.isEmpty()) ||
          editor.getScrollTop() > 0 ||
          editor.getScrollLeft() > 0)) ||
      this.readingFallback(true)
    );
  }
  private readingFallback(considerScroll = false): boolean {
    if (!this.fallback || this.sourceEditorReady) {
      return false;
    }
    const root = this.getRootNode(),
      focused = root instanceof ShadowRoot ? root.activeElement : document.activeElement;
    const selection =
      (root as Document & { getSelection?: () => Selection | null }).getSelection?.() ??
      document.getSelection();
    return (
      !!this.copyInteractionCompletion ||
      focused === this.fallback ||
      (considerScroll && (this.fallback.scrollTop > 0 || this.fallback.scrollLeft > 0)) ||
      (!!selection &&
        !selection.isCollapsed &&
        !!selection.rangeCount &&
        selection.getRangeAt(0).intersectsNode(this.fallback))
    );
  }
  private reconcile(): void {
    if (!this.active || !this.visible || !this.preview || !this.isConnected) {
      this.generation++;
      this.disposeEditor();
      this.releaseJson();
      return;
    }
    this.prepareJson();
    if (this.measuredText !== this.bodySourceText) {
      this.measuredText = this.bodySourceText;
      this.sourceEditorLimited = requiresFallback(this.bodySourceText);
    }
    if (this.sourceMode === "fields" && this.jsonDocument) {
      if (this.editor || this.loading) {
        this.generation++;
        this.disposeEditor();
      }
      this.sourceSnapshot ??= jsonSnapshot(
        this.jsonDocument,
        (this.snapshotId ??= "body-json-" + ++modelSequence),
        (id) => this.showJsonSource(id),
        this.draftBodyEditable && this.preview.draftEdit && !this.preview.truncated
          ? (id) => void this.openJsonEdit(id)
          : undefined,
      );
      return;
    }
    this.sourceSnapshot = null;
    this.snapshotId = null;
    this.clearJsonEdit();
    if (this.sourceEditorLimited) {
      this.generation++;
      this.disposeEditor();
      this.savedView = null;
      this.pendingFind = false;
      if (!this.sourceStatus.includes(largePreviewNotice)) {
        this.sourceStatus = [this.sourceStatus, largePreviewNotice].filter(Boolean).join("\n");
      }
      if (this.pendingReveal) {
        void this.revealFallbackAfterRender();
      } else if (this.savedScroll) {
        void this.restoreFallbackScroll();
      }
      return;
    }
    if (!this.editor && !this.loading) {
      void this.ensureEditor();
    }
  }
  private prepareJson(): void {
    if (this.jsonPrepared || !this.preview) {
      return;
    }
    if (!isJsonSource(this.preview, this.language)) {
      this.sourceHasFields = false;
      return;
    }
    this.jsonPrepared = true;
    const source =
      this.preview.originalText ?? (!this.preview.formatted ? this.preview.text : null);
    if (source === null) {
      return;
    }
    const mode = this.preview.fullJson ? "full" : "preview";
    if (this.preview.truncated) {
      this.bodySourceText = source;
      this.sourceHasFields = false;
      this.jsonLimited = true;
      this.sourceStatus = incompleteJsonNotice(true);
      this.$emit("source-json-limit", this.preview);
      return;
    }
    try {
      const document = parseJsonSource(source, mode);
      if (this.preview.formatted) {
        this.bodySourceText = formatJsonSource(document, mode);
        this.effectiveFormatted = true;
        if (document.prefixLength && this.preview.fullJson) {
          this.sourceStatus =
            "XSSI prefix omitted from this formatted view. The original body is unchanged.";
        }
      }
      this.jsonDocument = document;
      this.mapDisplay();
      this.sourceHasFields = true;
    } catch (error: unknown) {
      this.bodySourceText = source;
      this.sourceHasFields = false;
      if (error instanceof JsonSourceError && error.reason === "limit") {
        this.jsonLimited = true;
        this.sourceStatus =
          "JSON fields exceed the structured preview limit. Showing original text preview.";
        this.$emit("source-json-limit", this.preview);
      } else if (this.preview.fullJson) {
        this.sourceStatus =
          error instanceof JsonSourceError
            ? "The full body is not valid JSON. Showing the original text."
            : "Could not display the full JSON document. Showing the original text.";
      } else {
        this.sourceStatus = incompleteJsonNotice(this.preview.truncated);
      }
    }
  }
  private releaseJson(clearCapability = false, keepSnapshotId = false): void {
    this.sourceSnapshot = null;
    if (!keepSnapshotId) {
      this.snapshotId = null;
    }
    this.clearJsonEdit();
    this.jsonDocument = null;
    this.displayDocument = null;
    this.jsonPrepared = false;
    this.jsonLimited = false;
    this.effectiveFormatted = false;
    if (clearCapability) {
      this.sourceHasFields = false;
    }
  }
  private async openJsonEdit(id: string): Promise<void> {
    const preview = this.preview;
    const document = this.jsonDocument;
    if (!this.draftBodyEditable || !preview?.draftEdit || preview.truncated || !document) {
      return;
    }
    const node = id === "$document" ? document.root : document.nodes.get(id);
    if (!node) {
      return;
    }
    const edit = { preview, node, origin: activeElement(this.ownerDocument) };
    this.jsonEdit = edit;
    this.jsonEditName = node.named ? `JSON value for ${node.name || '""'}` : "JSON value";
    this.jsonEditText = document.source.slice(node.start, node.end);
    this.jsonEditError = "";
    if (this.jsonEditInput) {
      this.jsonEditInput.value = this.jsonEditText;
    }
    const current = await renderPresentation(this, () => [this.jsonEdit]);
    if (!this.isConnected || this.jsonEdit !== edit) {
      return;
    }
    if (!current() || !this.jsonEditDialog) {
      this.clearJsonEdit();
      return;
    }
    this.jsonEditDialog.showModal();
    this.jsonEditInput?.select();
  }
  async closeJsonEdit(applied = false): Promise<void> {
    const origin = this.jsonEdit?.origin;
    const focus = captureFocus(this);
    this.clearJsonEdit();
    if (applied) {
      this.$emit("draft-json-edit-closed", origin);
    }
    await this.$whenRendered();
    if (this.isConnected && !this.jsonEdit && focus() && origin instanceof HTMLElement) {
      if (origin.getClientRects().length) {
        origin.focus({ preventScroll: true });
      }
    }
  }
  private clearJsonEdit(): void {
    this.jsonEdit = null;
    this.jsonEditDialog?.close();
    this.jsonEditName = "";
    this.jsonEditText = "";
    this.jsonEditError = "";
  }
  cancelJsonEdit(event: Event): void {
    event.preventDefault();
    void this.closeJsonEdit();
  }
  jsonEditKey(event: KeyboardEvent): void {
    if (
      event.key !== "Enter" ||
      !event.ctrlKey ||
      event.shiftKey ||
      event.altKey ||
      event.metaKey ||
      event.isComposing
    ) {
      return;
    }
    event.preventDefault();
    event.stopPropagation();
    if (!event.repeat) {
      this.jsonEditInput?.form?.requestSubmit();
    }
  }
  applyJsonEdit(event: SubmitEvent): void {
    event.preventDefault();
    const { jsonEdit: edit, jsonDocument: document, jsonEditInput: input, preview } = this;
    if (
      !edit ||
      !document ||
      !input ||
      !this.draftBodyEditable ||
      edit.preview !== preview ||
      !preview.draftEdit ||
      preview.truncated
    ) {
      return;
    }
    try {
      const text = replaceJsonSourceValue(document, edit.node, input.value);
      const changed = text !== document.source;
      if (changed) {
        preview.draftEdit(text);
      }
      void this.closeJsonEdit(changed);
    } catch (error: unknown) {
      this.jsonEditError =
        error instanceof JsonSourceError
          ? error.reason === "limit"
            ? "The edited JSON exceeds the structured preview limit. Open Edit to change the body as text."
            : "Enter one complete JSON value. Use double quotes for strings."
          : describeError(error);
    }
  }
  private get usesFormattedRanges(): boolean {
    return (
      !!this.displayDocument &&
      this.displayDocument === this.jsonDocument &&
      !!this.displayDocument.root.formatted
    );
  }
  private revealRange() {
    const node = this.pendingReveal
      ? this.displayDocument?.nodes.get(this.pendingReveal)
      : undefined;
    this.pendingReveal = null;
    return this.usesFormattedRanges ? node?.formatted : node;
  }
  private mapDisplay(): void {
    this.displayDocument = null;
    if (!this.jsonDocument) {
      return;
    }
    try {
      const text = this.model?.getValue() ?? this.bodySourceText;
      if (
        text === this.jsonDocument.source ||
        (this.jsonDocument.root.formatted && text === this.bodySourceText)
      ) {
        this.displayDocument = this.jsonDocument;
        return;
      }
      const display = parseJsonSource(text, this.preview?.fullJson ? "full" : "preview");
      if (display.nodes.size !== this.jsonDocument.nodes.size) {
        return;
      }
      for (const [id, node] of display.nodes) {
        const original = this.jsonDocument.nodes.get(id);
        if (
          !original ||
          node.kind !== original.kind ||
          node.name !== original.name ||
          node.scalar !== original.scalar ||
          node.children.length !== original.children.length
        ) {
          return;
        }
      }
      this.displayDocument = display;
    } catch {
      /* Source-only copying remains available when a display cannot map exactly. */
    }
  }
  private showJsonSource(id: string): void {
    this.pendingReveal = id === "$document" ? (this.jsonDocument?.root.id ?? null) : id;
    this.sourceMode = "source";
    this.$emit("source-mode", "source");
    this.reconcile();
  }
  private revealJson(): void {
    const node = this.revealRange();
    if (!node || !this.editor || !this.model) {
      return;
    }
    const start = this.model.getPositionAt(node.start),
      end = this.model.getPositionAt(node.end);
    const range = {
      startLineNumber: start.lineNumber,
      startColumn: start.column,
      endLineNumber: end.lineNumber,
      endColumn: end.column,
    };
    this.editor.setSelection(range);
    this.editor.revealRangeInCenter(range);
    this.editor.focus();
  }
  private revealFallback(): void {
    const node = this.revealRange();
    if (!node) {
      return;
    }
    this.saveSourceScroll(null);
    const walker = document.createTreeWalker(this.fallback, NodeFilter.SHOW_TEXT),
      range = document.createRange();
    let offset = 0,
      startFound = false;
    for (let text = walker.nextNode(); text; text = walker.nextNode()) {
      const end = offset + (text.textContent?.length ?? 0);
      if (!startFound && node.start <= end) {
        range.setStart(text, node.start - offset);
        startFound = true;
      }
      if (startFound && node.end <= end) {
        range.setEnd(text, node.end - offset);
        break;
      }
      offset = end;
    }
    if (!startFound) {
      return;
    }
    const root = this.getRootNode() as Document & { getSelection?: () => Selection | null },
      selection = root.getSelection?.() ?? document.getSelection();
    this.fallback.focus({ preventScroll: true });
    selection?.removeAllRanges();
    selection?.addRange(range);
    const rect = range.getBoundingClientRect(),
      viewport = this.fallback.getBoundingClientRect();
    this.fallback.scrollTop += rect.top - viewport.top;
    if (!this.sourceWrap) {
      this.fallback.scrollLeft += rect.left - viewport.left;
    }
  }
  private async revealFallbackAfterRender(): Promise<void> {
    const revision = ++this.fallbackRevealRevision,
      generation = this.generation,
      preview = this.preview,
      id = this.pendingReveal;
    const current = (): boolean =>
      revision === this.fallbackRevealRevision &&
      generation === this.generation &&
      this.preview === preview &&
      this.pendingReveal === id &&
      this.sourceMode === "source" &&
      this.active &&
      this.visible &&
      this.isConnected;
    if (!current()) {
      return;
    }
    await this.$whenRendered();
    if (current()) {
      this.revealFallback();
    }
  }
  private fallbackScroll(): SourceScroll {
    return { scrollTop: this.fallback.scrollTop, scrollLeft: this.fallback.scrollLeft };
  }
  private saveSourceScroll(position: SourceScroll | null): void {
    this.savedScroll?.input?.dispose();
    this.savedScroll = position ? { position, input: null } : null;
  }
  private trackSavedScroll(): SavedSourceScroll | null {
    const saved = this.savedScroll;
    if (saved) {
      // Monaco can defer while the fallback is focused. Keep listening until this
      // position is consumed or replaced, including between loading attempts.
      saved.input ??= trackScrollInput(this.fallback);
    }
    return saved;
  }
  private rememberFallbackScroll(): void {
    if (
      this.preview?.draftKey &&
      !this.sourceEditorReady &&
      (!this.savedScroll || this.savedScroll.input?.unchanged() === false) &&
      this.fallback?.clientHeight
    ) {
      this.savedView = null;
      this.saveSourceScroll(this.fallbackScroll());
    }
  }
  private async restoreFallbackScroll(): Promise<void> {
    const saved = this.trackSavedScroll();
    const generation = this.generation;
    await this.$whenRendered();
    if (
      !saved ||
      saved !== this.savedScroll ||
      generation !== this.generation ||
      !this.active ||
      !this.visible ||
      !this.isConnected ||
      !this.fallback.clientHeight
    ) {
      return;
    }
    if (saved.input?.unchanged()) {
      this.fallback.scrollTop = saved.position.scrollTop;
      this.fallback.scrollLeft = saved.position.scrollLeft;
    }
    this.saveSourceScroll(null);
  }
  private async ensureEditor(): Promise<void> {
    const generation = ++this.generation;
    this.loading = true;
    const saved = this.trackSavedScroll();
    const current = (): boolean =>
      generation === this.generation &&
      this.isConnected &&
      this.active &&
      this.visible &&
      !!this.preview;
    try {
      const runtime = await loadMonaco();
      if (!current()) {
        return;
      }
      this.monaco = runtime.monaco;
      this.sourceEditorLoaded = true;
      await this.$whenRendered();
      await waitForStyles(this.sourceStyles);
      if (!current()) {
        return;
      }
      // Preserve passive reading until focus and selection leave. A still-current
      // explicit Find or Show in source request takes precedence over old reading;
      // later input cancels that intent before this asynchronous continuation.
      this.deferred = !this.pendingFind && !this.pendingReveal && this.readingFallback();
      if (this.deferred) {
        return;
      }
      const fallbackScroll = this.fallbackScroll();
      this.model = this.monaco.editor.createModel(
        this.bodySourceText,
        this.currentLanguage(),
        this.monaco.Uri.parse(`inmemory://transmog-body/preview-${++modelSequence}`),
      );
      // A model-wide LF convention also keeps an originally recognized LF XSSI
      // first line recognizable when the remaining source mostly uses CRLF.
      // Whole-preview copies still retain the original string's line endings.
      this.model.setEOL(this.monaco.editor.EndOfLineSequence.LF);
      this.mapDisplay();
      // Monaco normalizes model line endings. Whole-preview copies use the source
      // string, while selections read the model's plain-text range.
      this.sourceEditorReady = true;
      await this.$whenRendered();
      if (!current()) {
        return;
      }
      this.editor = this.monaco.editor.create(this.editorHost, {
        model: this.model,
        readOnly: true,
        domReadOnly: true,
        contextmenu: false,
        emptySelectionClipboard: false,
        automaticLayout: true,
        minimap: { enabled: false },
        lineNumbers: "on",
        folding: true,
        wordWrap: this.sourceWrap ? "on" : "off",
        accessibilitySupport: "on",
        ariaLabel: "Body source preview",
        fontSize: 12,
        lineHeight: 19,
        fontFamily: '"Cascadia Mono",Consolas,monospace',
        tabFocusMode: true,
        renderValidationDecorations: "off",
        quickSuggestions: false,
        suggestOnTriggerCharacters: false,
        parameterHints: { enabled: false },
        inlineSuggest: { enabled: false },
        links: false,
        colorDecorators: false,
        occurrencesHighlight: "off",
        selectionHighlight: false,
        codeLens: false,
        fixedOverflowWidgets: true,
        overflowWidgetsDomNode: this.overflowHost,
        theme: this.editorTheme(),
      });
      if (saved?.input?.unchanged() === false) {
        this.editor.setScrollPosition(fallbackScroll);
      } else if (this.savedView) {
        this.editor.restoreViewState(this.savedView);
      } else {
        this.editor.setScrollPosition(this.savedScroll?.position ?? fallbackScroll);
      }
      this.saveSourceScroll(null);
      if (this.pendingFind) {
        this.find();
      }
      if (this.pendingReveal) {
        this.revealJson();
      }
      if (this.sourceStatus === syntaxFailureNotice) {
        this.sourceStatus = "";
      }
    } catch {
      if (current()) {
        this.disposeEditor();
        this.sourceEditorLoaded = false;
        this.sourceStatus = syntaxFailureNotice;
        this.mapDisplay();
        await this.$whenRendered();
        if (this.pendingReveal) {
          void this.revealFallbackAfterRender();
        }
      }
    } finally {
      this.loading = false;
      // Visibility can change while the shared runtime or stylesheet is pending.
      if (generation !== this.generation) {
        this.reconcile();
      }
    }
  }
  languageChanged(previous?: string): void {
    if (previous === "json" && this.preview && !isJsonSource(this.preview, this.language)) {
      this.releaseJson(true);
      this.sourceStatus = "";
    }
    if (!this.jsonPrepared) {
      this.reconcile();
    }
    if (this.model) {
      this.monaco?.editor.setModelLanguage(this.model, this.currentLanguage());
    }
  }
  private currentLanguage(): SourceLanguage {
    return this.language === "auto"
      ? sourceLanguage(this.preview?.mediaType ?? null, !!this.preview?.formatted)
      : (this.language as SourceLanguage);
  }
  sourceWrapChanged(): void {
    this.editor?.updateOptions({ wordWrap: this.sourceWrap ? "on" : "off" });
  }
  sourceEditorReadyChanged(): void {
    this.$emit("source-ready", this.sourceEditorReady);
  }
  find(): void {
    if (this.sourceEditorLimited) {
      this.sourceStatus = largePreviewNotice;
      return;
    }
    this.pendingFind = !this.editor;
    if (!this.editor) {
      this.reconcile();
      return;
    }
    this.editor?.focus();
    this.editor?.trigger("toolbar", "actions.find", null);
  }
  private readonly pointerDown = (event: MouseEvent): void => {
    // Monaco's right-button mousedown would move its selection before the menu.
    if (event.button === 2 && this.sourceEvent(event)) {
      event.preventDefault();
      event.stopImmediatePropagation();
    }
  };
  private readonly editorKey = (event: KeyboardEvent): void => {
    if (!this.sourceEvent(event)) {
      return;
    }
    if (copyGesture(event)) {
      this.editorContext(event);
    } else if (
      (event.ctrlKey || event.metaKey) &&
      event.key.toLowerCase() === "c" &&
      this.editor?.getSelection()?.isEmpty()
    ) {
      event.preventDefault();
      event.stopImmediatePropagation();
    }
  };
  private readonly copyEvent = (event: ClipboardEvent): void => {
    if (!this.sourceEvent(event)) {
      return;
    }
    event.preventDefault();
    event.stopImmediatePropagation();
    const selection = this.editor?.getSelection();
    if (!selection || selection.isEmpty() || !this.model || !event.clipboardData) {
      return;
    }
    try {
      event.clipboardData.setData("text/plain", boundedCopy(this.model.getValueInRange(selection)));
      copied(this.editorHost);
    } catch (error: unknown) {
      this.sourceStatus =
        error instanceof CopyError ? error.message : "Copy failed. The clipboard is unavailable.";
    }
  };
  private readonly editorContext = (event: MouseEvent | KeyboardEvent): void => {
    if (!this.sourceEvent(event) || !copyGesture(event) || !this.editor || !this.model) {
      return;
    }
    const editor = this.editor,
      model = this.model,
      selection = editor.getSelection();
    const pointer =
      event instanceof MouseEvent
        ? editor.getTargetAtClientPoint(event.clientX, event.clientY)?.position
        : null;
    const selected =
      selection &&
      !selection.isEmpty() &&
      (!(event instanceof MouseEvent) || (!!pointer && selection.containsPosition(pointer)))
        ? model.getValueInRange(selection)
        : "";
    const editorNode = editor.getDomNode();
    const input = editorNode?.querySelector<HTMLElement>('[role="textbox"]');
    const source = editorNode?.querySelector("textarea") ?? this.editorHost;
    const targetPosition =
      event instanceof MouseEvent
        ? pointer
        : selection && !selection.isEmpty()
          ? selection.getStartPosition()
          : editor.getPosition();
    const targetNode =
      this.displayDocument && targetPosition
        ? jsonNodeAt(
            this.displayDocument,
            model.getOffsetAt(targetPosition),
            this.usesFormattedRanges,
          )
        : null;
    const position = editor.getPosition(),
      caret = position && editor.getScrolledVisiblePosition(position),
      rect = this.editorHost.getBoundingClientRect();
    this.openCopy(event, source, selected, {
      editorCurrent: () => this.editor === editor && this.model === model,
      restoreFocus: () => {
        if (input) {
          // Preserve the reading position even when the selected text is offscreen.
          input.focus({ preventScroll: true });
        } else {
          editor.focus();
        }
      },
      ...(targetNode ? { semanticId: targetNode.id } : {}),
      ...(event instanceof KeyboardEvent && caret
        ? { anchor: { x: rect.left + caret.left, y: rect.top + caret.top + caret.height } }
        : {}),
    });
  };
  private sourceEvent(event: Event): boolean {
    const target = event
      .composedPath()
      .find((item): item is HTMLElement => item instanceof HTMLElement);
    if (
      !target ||
      target.closest(".find-widget,.suggest-widget,.monaco-hover,.parameter-hints-widget")
    ) {
      return false;
    }
    const input = target.closest("input,textarea,button,select,[contenteditable=true]");
    return !input || input.matches("textarea.inputarea");
  }
  fallbackContext(event: MouseEvent | KeyboardEvent): void {
    if (!copyGesture(event)) {
      return;
    }
    const selection = selectedConverterText(event);
    let semanticId: string | undefined;
    if (event instanceof KeyboardEvent && selection?.range && this.displayDocument) {
      const prefix = selection.range.cloneRange();
      prefix.selectNodeContents(this.fallback);
      prefix.setEnd(selection.range.startContainer, selection.range.startOffset);
      semanticId = jsonNodeAt(
        this.displayDocument,
        prefix.toString().length,
        this.usesFormattedRanges,
      )?.id;
    }
    this.openCopy(event, this.fallback, selection?.text ?? "", semanticId ? { semanticId } : {});
  }
  fallbackKey(event: KeyboardEvent): void {
    if (
      (event.ctrlKey || event.metaKey) &&
      event.key.toLowerCase() === "f" &&
      this.sourceEditorLimited
    ) {
      event.preventDefault();
      event.stopPropagation();
      this.sourceStatus = largePreviewNotice;
    } else if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "a") {
      event.preventDefault();
      event.stopPropagation();
      const range = document.createRange();
      range.selectNodeContents(this.fallback);
      const root = this.getRootNode() as Document & { getSelection?: () => Selection | null },
        selection = root.getSelection?.() ?? document.getSelection();
      selection?.removeAllRanges();
      selection?.addRange(range);
    } else {
      this.fallbackContext(event);
    }
  }
  fallbackCopy(event: ClipboardEvent): void {
    event.preventDefault();
    event.stopPropagation();
    const root = this.getRootNode() as Document & { getSelection?: () => Selection | null },
      selection = root.getSelection?.() ?? document.getSelection();
    if (!selection || selection.isCollapsed || !event.clipboardData) {
      return;
    }
    try {
      event.clipboardData.setData("text/plain", boundedCopy(selection.toString()));
      copied(this.fallback);
    } catch (error: unknown) {
      this.sourceStatus =
        error instanceof CopyError ? error.message : "Copy failed. The clipboard is unavailable.";
    }
  }
  private openCopy(
    event: MouseEvent | KeyboardEvent,
    source: HTMLElement,
    selected: string,
    options: {
      editorCurrent?: () => boolean;
      restoreFocus?: () => void;
      anchor?: { x: number; y: number };
      semanticId?: string;
    },
  ): void {
    const preview = this.preview;
    if (!preview) {
      return;
    }
    const actions: CopyAction[] = [];
    if (selected) {
      actions.push({ id: "selection", label: "Copy", read: () => selected });
    }
    const text = this.bodySourceText,
      document = this.jsonDocument;
    actions.push({ id: "preview", label: "Copy body preview", read: () => text });
    if (this.effectiveFormatted && preview.originalText !== null) {
      actions.push({
        id: "original",
        label: "Copy original text preview",
        read: () => preview.originalText!,
      });
    }
    const node = options.semanticId && document?.nodes.get(options.semanticId);
    if (node && document) {
      actions.push(...jsonCopyActions(document, node));
    }
    if (selected) {
      actions.push({
        id: "converter",
        label: "Open in Format converter",
        convert: true,
        read: () => selected,
      });
    }
    const sourceCurrent = (): boolean => {
      const next = this.preview;
      if (next === preview) {
        return this.bodySourceText === text;
      }
      if (!next?.liveUpdate || next.key !== preview.key) {
        return false;
      }
      // Menu actions captured the source when opened. A status update or an append
      // to the same Monaco model leaves that evidence valid.
      return (
        (this.bodySourceText === text && sameSource(preview, next)) ||
        (options.editorCurrent !== undefined && this.isSourceAppend(preview, next))
      );
    };
    const current = (): boolean =>
      this.isConnected &&
      this.active &&
      this.visible &&
      (options.editorCurrent?.() ?? true) &&
      sourceCurrent();
    requestCopy(event, {
      source,
      actions,
      current,
      holdSource: () => {
        const completion = Promise.withResolvers<void>();
        const release = () => {
          completion.resolve();
          if (this.sourceCopy?.release === release) {
            this.sourceCopy = null;
            this.resume();
          }
        };
        this.sourceCopy = { current, completion: completion.promise, release };
        return release;
      },
      ...(options.restoreFocus ? { restoreFocus: options.restoreFocus } : {}),
      ...(options.anchor ? { anchor: options.anchor } : {}),
    });
  }
  private editorTheme(): string {
    const root = this.getRootNode(),
      configured = root instanceof ShadowRoot ? root.host.getAttribute("data-theme") : null;
    const dark = configured === "dark" || (configured !== "light" && this.systemTheme.matches);
    return this.highContrast.matches ? (dark ? "hc-black" : "hc-light") : dark ? "vs-dark" : "vs";
  }
  private updateTheme(): void {
    if (this.editor) {
      this.monaco?.editor.setTheme(this.editorTheme());
    }
  }
  private disposeEditor(): void {
    if (this.editor) {
      this.savedView = this.editor.saveViewState();
      if (this.preview?.draftKey) {
        this.saveSourceScroll({
          scrollTop: this.editor.getScrollTop(),
          scrollLeft: this.editor.getScrollLeft(),
        });
      }
    }
    this.editor?.dispose();
    this.editor = null;
    this.model?.dispose();
    this.model = null;
    this.sourceEditorReady = false;
  }
  disconnectedCallback(): void {
    this.generation++;
    this.sourceCopy?.release();
    this.disposeEditor();
    this.saveSourceScroll(null);
    this.releaseJson();
    this.observer?.disconnect();
    this.observer = null;
    this.themeObserver?.disconnect();
    this.themeObserver = null;
    this.systemTheme.removeEventListener("change", this.themeListener);
    this.highContrast.removeEventListener("change", this.themeListener);
    document.removeEventListener("selectionchange", this.resume);
    document.removeEventListener("focusin", this.resume);
    document.removeEventListener("pointerdown", this.cancelFind, true);
    document.removeEventListener("keydown", this.cancelFind, true);
    this.fallback?.removeEventListener("blur", this.resume);
    this.editorHost?.removeEventListener("mousedown", this.pointerDown, true);
    this.editorHost?.removeEventListener("contextmenu", this.editorContext, true);
    this.editorHost?.removeEventListener("keydown", this.editorKey, true);
    this.editorHost?.removeEventListener("copy", this.copyEvent, true);
    super.disconnectedCallback();
  }
}
BodySourceViewer.define("body-source-viewer");
