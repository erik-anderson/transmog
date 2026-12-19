import { readFullBodyText, requestTextSources } from "../capture-text/capture-text.js";
import type { CaptureText, CaptureTextSource } from "../capture-text/capture-text.js";
import { WebUIElement, attr, observable } from "@microsoft/webui-framework";
import { captureFocus, captureRenderScope, renderPresentation } from "../rendering.js";
import type { ConverterText } from "../converter-selection.js";
import { convertFileSrc, invoke } from "@tauri-apps/api/core";
import type {
  BodyInspection,
  HeaderPage,
  HeaderSummary,
  HeadView,
  SessionDetail,
  StoredBodyMetadata,
} from "../models.js";
import { describeError } from "../utilities.js";
import { formatBytes } from "../table-model.js";
import { opaqueConnectTransport } from "../connection-evidence.js";
import {
  boundedCopy,
  copyGesture,
  requestCopy,
  copyScalar,
  CopyError,
  type CopyAction,
  type CopyRequest,
} from "../inspection-copy.js";
import { selectedConverterText } from "../converter-selection.js";
import { readBodyRange } from "../body-range.js";
import { decodeBytes } from "../hex-viewer/hex-formats.js";
import type { HexPreview, HexViewer } from "../hex-viewer/hex-viewer.js";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type { VisualizerChoice, VisualizerSelection } from "../extension-visualizer/models.js";
import type { ExtensionVisualizer } from "../extension-visualizer/extension-visualizer.js";
import type { AuthSelection, AuthSourceNavigation } from "../auth-inspector/models.js";
import { authBodyFormats } from "../auth-inspector/models.js";
import type { AuthInspector } from "../auth-inspector/auth-inspector.js";
import {
  isJsonSource,
  type BodySourcePreview,
  type SourceFields,
} from "../body-source-viewer/source.js";
import type { BodySourceViewer } from "../body-source-viewer/body-source-viewer.js";
import {
  breakpointJsonBody,
  copyPausedHeaders,
  inspectPausedDraft,
  type BreakpointJsonChange,
  type PausedInspectorSource,
} from "./paused-source.js";

const stages: Record<string, string> = {
  "client-request": "Original request",
  "upstream-request": "Request sent to origin",
  "upstream-response": "Origin response",
  "client-response": "Response sent to client",
};
const sentCaptureRetryLimit = 4;
const sentCaptureRefreshDelay = 750;

type SentPreviewRefresh = "background" | "explicit";

type RetainedPreviewDetails = {
  facts: string;
  formattedNotice?: string;
  notice: string;
  updateDeferred?: true;
  refreshFailed?: true;
};

function canPreviewRetainedBody(body: StoredBodyMetadata | null): body is StoredBodyMetadata {
  return (
    !!body?.retainedBytes &&
    !["unavailable", "disabled", "evicted", "quota-omitted"].includes(body.availability)
  );
}

const exactHeaderBytes = (value: number | null | undefined): string =>
  value == null ? "Size unavailable" : value.toLocaleString() + (value === 1 ? " byte" : " bytes");
export class MessageInspector extends WebUIElement {
  headerVisualization?: ExtensionVisualizer;
  bodyVisualization?: ExtensionVisualizer;
  private renderScope(): () => boolean {
    return captureRenderScope(this, () => [
      this.detail?.id,
      this.liveSource,
      this.boundary,
      this.mode,
      this.viewer,
      this.headerViewer,
      this.authInterpretation,
      this.bodySourceMode,
    ]);
  }
  async reviewExtensionDebugger(extensionId: string, visualizerId: string): Promise<boolean> {
    if (!this.detail) {
      return false;
    }
    const focus = captureFocus(this),
      initial = this.renderScope();
    await this.refreshChoices(true);
    if (!initial() || !focus()) {
      return false;
    }
    const match = (choice: VisualizerChoice): boolean =>
      choice.extensionId === extensionId && choice.visualizerId === visualizerId;
    const body = this.bodyChoices.find(match),
      headers = this.headerChoices.find(match);
    if (!body && !headers) {
      return false;
    }
    if (body) {
      this.viewer = body.key;
      this.mode = "body";
    } else if (headers) {
      this.headerViewer = headers.key;
      this.mode = "headers";
    }
    this.setChoices();
    this.rememberView();
    const current = this.renderScope();
    await this.$whenRendered();
    if (!current() || !focus()) {
      return false;
    }
    const visualization = body ? this.bodyVisualization : this.headerVisualization;
    visualization?.showDebuggerOptions();
    return true;
  }
  @observable authVisible = false;
  @observable authSelection: AuthSelection | null = null;
  @observable authBadge = "";
  @observable authCount = -1;
  @observable authScanFailed = false;
  @observable authInterpretation = "auto";
  @observable authSourceNotice = "";
  @observable preparedComposerRequest = false;
  private authRequestedKey = "";
  authTab!: HTMLButtonElement;
  bodyViewerControl!: HTMLSelectElement;
  async closeAuthBody(): Promise<void> {
    const focus = captureFocus(this);
    this.authInterpretation = "auto";
    this.showMode("body");
    const current = this.renderScope();
    await this.$whenRendered();
    if (current() && focus()) {
      this.bodyViewerControl?.focus();
    }
  }
  onAuthCount(
    event: CustomEvent<{ count: number | null; complete?: boolean; failed?: boolean }>,
  ): void {
    event.stopPropagation();
    this.authCount = event.detail.count ?? -1;
    this.authScanFailed = !!event.detail.failed;
    this.authBadge = this.authScanFailed
      ? "unavailable"
      : this.authCount < 0
        ? ""
        : "(" + this.authCount + ")";
    if (
      this.authCount === 0 &&
      this.mode === "auth" &&
      this.authRequestedKey !== this.authSelection?.key
    ) {
      this.showMode(this.side === "request" ? "headers" : "body");
    }
  }
  async showAuthSource(event: CustomEvent<AuthSourceNavigation>): Promise<void> {
    event.stopPropagation();
    const source = event.detail;
    if (source.sessionId !== this.detail?.id || source.boundary !== this.boundary) {
      return;
    }
    const body = source.source.kind === "body";
    this.authSourceNotice =
      "Original retained source may contain secrets. " +
      source.source.label +
      (source.source.transforms.length ? " · " + source.source.transforms.join(" → ") : "");
    if (body) {
      this.viewer = "original-text";
    } else {
      this.headerViewer = "raw";
      this.largestFirst = false;
    }
    this.setChoices();
    this.sortHeaders();
    this.showMode(body ? "body" : "headers");
    if (body) {
      return;
    }
    if (source.source.kind === "query") {
      return;
    }
    const index = source.source.headerIndex ?? source.source.occurrence;
    const offset = Math.floor(index / 512) * 512;
    let moved = false;
    const interaction = (): void => {
      moved = true;
    };
    document.addEventListener("pointerdown", interaction, true);
    document.addEventListener("keydown", interaction, true);
    try {
      if (
        (this.heads().find((head) => head.boundary === this.boundary)?.summary?.totalFields ?? 0) >
        512
      ) {
        await this.loadHeaderPage(offset);
      }
      if (
        moved ||
        !this.isConnected ||
        source.sessionId !== this.detail?.id ||
        source.boundary !== this.boundary
      ) {
        return;
      }
      await this.$whenRendered();
      if (
        moved ||
        !this.isConnected ||
        source.sessionId !== this.detail?.id ||
        source.boundary !== this.boundary ||
        this.mode !== "headers" ||
        this.headerViewer !== "raw"
      ) {
        return;
      }
      const root = this.getRootNode();
      if (root instanceof ShadowRoot) {
        root.getElementById(this.pane + "-header-" + index)?.focus({ preventScroll: false });
      }
    } finally {
      document.removeEventListener("pointerdown", interaction, true);
      document.removeEventListener("keydown", interaction, true);
    }
  }
  async showAuthBoundary(
    boundary: string,
    interpretation = "auto",
    scrollTop?: number,
  ): Promise<void> {
    if (!this.heads().some((head) => head.boundary === boundary)) {
      return;
    }
    const focus = captureFocus(this);
    this.boundary = boundary;
    this.updateMessage();
    this.authInterpretation = interpretation;
    this.showMode("auth");
    const current = this.renderScope();
    await this.$whenRendered();
    if (!current() || !focus()) {
      return;
    }
    this.authTab?.focus({ preventScroll: true });
    if (scrollTop !== undefined) {
      await this.querySelector<AuthInspector>("auth-inspector")?.restorePosition(scrollTop);
    }
  }
  headerContext(
    header: { id: string; sensitive: boolean },
    event: MouseEvent | KeyboardEvent,
  ): void {
    if (!copyGesture(event) || selectedConverterText(event)) {
      return;
    }
    const source = event.currentTarget as HTMLElement,
      id = this.detail?.id,
      liveSource = this.liveSource,
      liveField = liveSource?.head?.headers[Number(header.id)],
      boundary = this.boundary,
      headers = this.headerGeneration;
    if (!id && !liveField) {
      return;
    }
    const current = (): boolean =>
      this.isConnected &&
      headers === this.headerGeneration &&
      this.detail?.id === id &&
      this.liveSource === liveSource &&
      this.boundary === boundary;
    const read = async () => {
      if (liveField) {
        return {
          name: liveField.name,
          value: liveField.sensitive
            ? null
            : (liveField.sourceText ?? liveField.value.toUpperCase()),
        };
      }
      return invoke<{ name: string; value: string | null }>("copy_header_field", {
        id,
        boundary,
        index: Number(header.id),
      });
    };
    const actions: CopyAction[] = [
      { id: "name", label: "Copy name", read: async () => copyScalar((await read()).name) },
      {
        id: "value",
        label: "Copy value",
        disabled: header.sensitive,
        read: async () => {
          const field = await read();
          if (field.value === null) {
            throw new CopyError("The captured value was redacted.");
          }
          return copyScalar(field.value);
        },
      },
      {
        id: "pair",
        label: "Copy name and value",
        disabled: header.sensitive,
        read: async () => {
          const field = await read();
          if (field.value === null) {
            throw new CopyError("The captured value was redacted.");
          }
          return copyScalar(field.name) + ": " + copyScalar(field.value);
        },
      },
    ];
    if (!liveField || liveField.sourceText !== null || liveField.sensitive) {
      actions.push({
        id: "converter",
        label: "Open in Format converter",
        disabled: header.sensitive,
        convert: true,
        readConversion: async () =>
          liveField
            ? {
                text: liveField.sourceText ?? "",
                operation: await invoke<string | null>("converter_header_operation", {
                  name: liveField.name,
                }),
              }
            : invoke<ConverterText>("converter_header_input", {
                id,
                boundary,
                index: Number(header.id),
              }),
      });
    }
    requestCopy(event, {
      source,
      current,
      note: header.sensitive ? "The captured value was redacted." : undefined,
      actions,
    });
  }
  @attr side = "response";
  @attr({ attribute: "hide-heading", mode: "boolean" }) hideHeading = false;
  @attr split = "35";
  @attr pane = "message";
  @observable headerViewer = "raw";
  @observable headerChoices: VisualizerChoice[] = [];
  @observable bodyChoices: VisualizerChoice[] = [];
  @observable headerChoice: VisualizerChoice | null = null;
  @observable bodyChoice: VisualizerChoice | null = null;
  @observable headerSelection: VisualizerSelection | null = null;
  @observable bodySelection: VisualizerSelection | null = null;
  @observable bodyExtension = false;
  @observable headerSlot = "message-headers";
  @observable bodySlot = "message-body";
  private choiceKey = "";
  private choiceGeneration = 0;
  private choiceListener: UnlistenFn | undefined;
  private choiceListenerGeneration = 0;
  private choiceVisible = false;
  private choiceObserver: IntersectionObserver | null = null;
  private preferredMode = "";
  private preferredBodyViewer = "auto";
  private preferredHeaderViewer = "raw";
  private preferredProtocol: string | null = null;
  private rejectedAutomatic = new Set<string>();
  @observable detail: SessionDetail | null = null;
  @observable liveSource: PausedInspectorSource | null = null;
  @attr({ mode: "boolean" }) draftBodyEditable = false;
  @observable draftBodyLimit = 4 * 1024 * 1024;
  @observable copyUrlAvailable = false;
  private sentCapture: SessionDetail | null = null;
  private sentCaptureRead: Promise<boolean> | null = null;
  private sentCaptureTimer: number | undefined;
  private sentCaptureRetryReads = 0;
  private sentCaptureReadFailed = false;
  private sentCaptureStatusUnavailable = false;
  private sentPreviewRefresh: (() => boolean) | null = null;
  private sentExplicitPreviewGeneration: number | undefined;
  private sentPreviewRetryTimer: number | undefined;
  private sentCopyInteractionGeneration: number | undefined;
  private sentBodyCopy: {
    current: () => boolean;
    completion: Promise<void>;
    release: () => void;
    plainPreviewGeneration: number | null;
    pendingPreview: SentPreviewRefresh | null;
  } | null = null;
  private retainedPreviewDetails: RetainedPreviewDetails | null = null;
  private retainedPreviewReadPending = false;
  @observable mode = "body";
  @observable boundaries: Array<{ id: string; label: string }> = [];
  @observable boundary = "";
  @observable headerRows: Array<{
    expansion: CaptureTextSource | null;
    id: string;
    name: string;
    value: string;
    sensitive: boolean;
    bytes: number;
    size: string;
    valueSize: string;
    sizeTitle: string;
    valueSizeTitle: string;
  }> = [];
  @observable headersSummaryTitle = "";
  @observable headersSummary = "";
  @observable showHeaderSizes = false;
  toggleHeaderSizes(event: Event): void {
    this.showHeaderSizes = (event.currentTarget as HTMLInputElement).checked;
  }
  @observable largestFirst = false;
  @observable authorizationPresent = false;
  @observable proxyAuthorizationPresent = false;
  @observable authorizationState = "unknown";
  @observable proxyAuthorizationState = "unknown";
  @observable headerPageText = "";
  @observable headerOffset = 0;
  @observable headerNextOffset: number | null = null;
  @observable headersBusy = false;
  private headerGeneration = 0;
  private headerContextGeneration = 0;
  @observable sourceIp = "";
  @observable headSummary = "Select an exchange";
  @observable requestFields: CaptureTextSource[] = [];
  @observable bodyText = "";
  @observable bodySource: BodySourcePreview | null = null;
  @observable bodyExpansion: Extract<CaptureTextSource, { kind: "body" }> | null = null;
  @observable bodySourceLanguage = "auto";
  @observable bodySourceWrap = true;
  @observable bodySourceReady = false;
  @observable bodySourceLimited = false;
  @observable bodySourceFields = false;
  @observable jsonLimited = false;
  @observable jsonLoading = false;
  @observable jsonLoadError = "";
  private restoreJsonPreview: (() => void) | null = null;
  private jsonRead = 0;
  cancelJsonRead(): void {
    if (this.jsonLoading) {
      this.jsonRead++;
      this.jsonLoading = false;
    }
  }
  modeChanged(): void {
    if (this.mode !== "body" && this.mode !== "split") {
      this.cancelJsonRead();
    }
  }
  private resetJsonLoad(): void {
    this.cancelJsonRead();
    this.jsonLimited = false;
    this.jsonLoadError = "";
  }
  bodySourceChanged(): void {
    if (!this.bodySource?.fullJson) {
      this.restoreJsonPreview = null;
    }
    this.resetJsonLoad();
  }
  bodySourceLanguageChanged(): void {
    if (this.bodySource && !isJsonSource(this.bodySource, this.bodySourceLanguage)) {
      this.resetJsonLoad();
    }
  }
  sourceJsonLimit(event: CustomEvent<BodySourcePreview>): void {
    event.stopPropagation();
    if (event.detail !== this.bodySource) {
      return;
    }
    this.jsonLimited = true;
    // A complete body can still exceed the automatic structure or formatting
    // budget. In that case the viewer shows the original, including any prefix.
    if (event.detail.formatted && !event.detail.truncated) {
      this.viewerLabel = (this.viewer === "auto" ? "Auto · " : "") + "Text";
      // A complete draft's only formatting notice describes an omitted prefix.
      // Formatting can exceed its budget even after parsing succeeds.
      if (this.liveSource?.kind === "draft") {
        this.bodyNotice = "";
      }
      const details = this.retainedPreviewDetails;
      if (details?.formattedNotice && this.bodyMetadata) {
        this.setRetainedPreviewDetails(this.bodyMetadata, details);
      }
    }
  }
  async toggleFullJson(): Promise<void> {
    if (this.jsonLoading) {
      this.cancelJsonRead();
      return;
    }
    const preview = this.bodySource;
    const metadata = this.bodyMetadata;
    if (!preview || this.loading) {
      return;
    }
    if (preview.fullJson) {
      this.restoreJsonPreview?.();
      return;
    }
    if (!this.jsonLimited) {
      return;
    }
    // Keep the small preview while expanded so collapse is immediate and the
    // toggle keeps keyboard focus, even if the capture is no longer readable.
    const {
      bodyExpansion,
      bodySummary,
      bodyFacts,
      bodyNotice,
      viewerLabel,
      retainedPreviewDetails,
    } = this;
    const restore = () => {
      this.bodySourceMode = "source";
      this.bodySource = preview;
      this.jsonLimited = isJsonSource(preview, this.bodySourceLanguage);
      this.bodyExpansion = bodyExpansion;
      this.bodySummary = bodySummary;
      this.bodyFacts = bodyFacts;
      this.bodyNotice = bodyNotice;
      this.viewerLabel = viewerLabel;
      this.retainedPreviewDetails = retainedPreviewDetails;
    };
    if (this.liveSource?.kind === "draft") {
      const result = inspectPausedDraft(this.liveSource, this.viewer, "full", preview.key);
      if (!result.source) {
        this.jsonLoadError = result.notice ?? "The full body is unavailable.";
        return;
      }
      this.bodySourceMode = "source";
      this.restoreJsonPreview = restore;
      this.bodySource = result.source;
      this.bodyNotice = "Full draft shown read-only.";
      this.viewerLabel = "Text";
      return;
    }
    if (metadata?.availability !== "complete") {
      return;
    }
    // Only the latest choice between paged text and full JSON may publish.
    // Leave a settled text page readable if the JSON load fails or is canceled.
    if (this.bodyTextPages?.loading) {
      this.bodyTextPages.collapse();
    }
    const read = ++this.jsonRead;
    const generation = this.generation;
    const current = () =>
      this.isConnected &&
      read === this.jsonRead &&
      generation === this.generation &&
      this.bodySource === preview &&
      (this.mode === "body" || this.mode === "split");
    this.jsonLoading = true;
    this.jsonLoadError = "";
    try {
      const text = bodyExpansion
        ? await readFullBodyText(bodyExpansion, current)
        : preview.truncated
          ? null
          : (preview.originalText ?? preview.text);
      if (!current()) {
        return;
      }
      if (text === null) {
        throw new Error("The full body is unavailable.");
      }
      this.restoreJsonPreview = restore;
      const formatted = this.viewer !== "original-text";
      this.bodyExpansion = null;
      this.bodySourceMode = "source";
      this.bodySource = {
        ...preview,
        originalText: text,
        text,
        formatted,
        truncated: false,
        fullJson: true,
      };
      this.viewerLabel = "Text";
      this.bodySummary = "Full body";
      this.setRetainedPreviewDetails(metadata, {
        facts: " · full body" + (preview.decoded ? " · decoded" : ""),
        notice: "",
      });
    } catch (error: unknown) {
      if (current()) {
        this.jsonLoadError = "Could not load the full body. " + describeError(error);
      }
    } finally {
      if (this.jsonRead === read) {
        this.jsonLoading = false;
      }
    }
  }
  @observable bodySourceMode = "source";
  bodySourceViewer!: BodySourceViewer;
  hexViewer?: HexViewer;
  bodySourceSourceTab!: HTMLButtonElement;
  bodySourceFieldsTab!: HTMLButtonElement;
  bodyOptions!: HTMLDetailsElement;
  changeSourceLanguage(event: Event): void {
    this.bodySourceLanguage = (event.currentTarget as HTMLSelectElement).value;
  }
  changeSourceWrap(event: Event): void {
    this.bodySourceWrap = (event.currentTarget as HTMLInputElement).checked;
  }
  sourceReady(event: CustomEvent<boolean>): void {
    event.stopPropagation();
    this.bodySourceReady = event.detail;
  }
  sourceFields(event: CustomEvent<SourceFields>): void {
    event.stopPropagation();
    const { available, formatted, prefixOmitted } = event.detail;
    this.bodySourceFields = available;
    if (!formatted || !this.bodySource) {
      return;
    }
    if (this.bodySource.fullJson || this.viewer === "formatted") {
      this.viewerLabel = "JSON";
    }
    // A native formatting rejection can still yield valid JSON in the token
    // viewer (for example a number outside the native floating-point range).
    const details = this.retainedPreviewDetails;
    if (
      prefixOmitted &&
      !this.bodySource.fullJson &&
      details &&
      !details.formattedNotice &&
      this.bodyMetadata
    ) {
      this.setRetainedPreviewDetails(this.bodyMetadata, {
        ...details,
        formattedNotice:
          "XSSI prefix omitted from this formatted view. The original body is unchanged.",
      });
    }
  }
  sourceLimited(event: CustomEvent<boolean>): void {
    event.stopPropagation();
    this.bodySourceLimited = event.detail;
  }
  async restoreDraftEditFocus(event: CustomEvent<Element | null>): Promise<void> {
    const origin = event.detail;
    const current = await renderPresentation(this, () => [
      this.liveSource?.key,
      this.viewer,
      this.mode,
      this.draftBodyEditable,
    ]);
    if (
      current() &&
      !origin?.getClientRects().length &&
      this.bodyViewerControl?.getClientRects().length
    ) {
      this.bodyViewerControl.focus({ preventScroll: true });
    }
  }
  async changeSourceMode(mode: string, event?: Event): Promise<void> {
    const focus = captureFocus(this);
    const eventTarget = event?.currentTarget;
    if (this.bodySourceMode === mode) {
      return;
    }
    const source = eventTarget as HTMLElement | null,
      root = this.getRootNode();
    const restore =
      !!source &&
      (root instanceof ShadowRoot ? root.activeElement : document.activeElement) === source;
    this.bodySourceMode = mode;
    const current = this.renderScope();
    await this.$whenRendered();
    if (restore && current() && focus()) {
      (mode === "source" ? this.bodySourceSourceTab : this.bodySourceFieldsTab)?.focus({
        preventScroll: true,
      });
    }
  }
  sourceMode(event: CustomEvent<string>): void {
    event.stopPropagation();
    this.bodySourceMode = event.detail;
  }
  bodyTextPages?: CaptureText;
  async findSource(): Promise<void> {
    this.cancelJsonRead();
    this.bodyTextPages?.collapse();
    const focus = captureFocus(this);
    this.bodyOptions.open = false;
    this.bodySourceMode = "source";
    const current = this.renderScope();
    await this.$whenRendered();
    if (current() && focus()) {
      this.bodySourceViewer?.find();
    }
  }
  @observable bodyNotice = "Select an exchange to preview its body.";
  @observable bodyCopyLabel = "Body preview";
  @observable bodyFacts = "";
  @observable bodySummary = "";
  @observable viewerLabel = "Auto";
  @observable imageUrl = "";
  @observable hexPreview: (HexPreview & { decodedView?: "full" | "preview" | undefined }) | null =
    null;
  @observable pagedHex = false;
  @observable detailsText = "";
  @observable rawSource: CaptureTextSource | null = null;
  @observable loading = false;
  @observable viewer = "auto";
  @observable decodeContent = true;
  @observable bodyMetadata: StoredBodyMetadata | null = null;
  @observable saving = false;
  @observable headerShare = "35%";
  bodyLimit!: HTMLInputElement;
  private generation = 0;
  private previousId: string | null = null;
  private inspectedBodyKey: string | null = null;

  sideChanged(): void {
    this.preferredMode = this.side === "request" ? "headers" : "body";
    this.preferredProtocol = null;
    this.mode = this.preferredMode;
    this.updateMessage();
  }
  paneChanged(): void {
    this.headerSlot = this.pane + "-headers";
    this.bodySlot = this.pane + "-body";
  }
  protected hydratedCallback(): void {
    this.choiceObserver = new IntersectionObserver((entries) => {
      const visible = entries.some((entry) => entry.isIntersecting);
      this.authVisible = visible;
      if (this.choiceVisible === visible) {
        return;
      }
      this.choiceVisible = visible;
      this.scheduleSentCaptureRefresh();
      if (visible) {
        this.watchChoices();
        void this.refreshChoices();
      } else {
        this.choiceGeneration++;
        this.choiceKey = "";
        this.unwatchChoices();
      }
    });
    this.choiceObserver.observe(this);
    void this.refreshSentCapture();
  }
  private watchChoices(): void {
    const generation = ++this.choiceListenerGeneration;
    void listen("extensions-changed", () => {
      if (this.choiceVisible) {
        void this.refreshChoices(true);
      }
    })
      .then((unlisten) => {
        if (
          this.isConnected &&
          this.choiceVisible &&
          generation === this.choiceListenerGeneration
        ) {
          this.choiceListener = unlisten;
        } else {
          void Promise.resolve(unlisten()).catch(() => undefined);
        }
      })
      .catch(() => undefined);
  }
  private unwatchChoices(): void {
    this.choiceListenerGeneration++;
    const unlisten = this.choiceListener;
    this.choiceListener = undefined;
    if (unlisten) {
      void Promise.resolve(unlisten()).catch(() => undefined);
    }
  }
  private setChoices(): void {
    this.headerChoice =
      this.headerChoices.find((choice) => choice.key === this.headerViewer) ?? null;
    const candidates = this.bodyChoices
      .filter((choice) => choice.automatic)
      .sort((left, right) => left.key.localeCompare(right.key))
      .slice(0, 4);
    this.bodyChoice =
      this.viewer === "auto"
        ? (candidates.find((choice) => !this.rejectedAutomatic.has(choice.key)) ?? null)
        : (this.bodyChoices.find((choice) => choice.key === this.viewer) ?? null);
    this.bodyExtension = !!this.bodyChoice;
  }
  private rememberView(): void {
    this.preferredMode = this.mode;
    this.preferredBodyViewer = this.viewer;
    this.preferredHeaderViewer = this.headerViewer;
    this.preferredProtocol =
      this.mode === "headers"
        ? (this.headerChoice?.key ?? null)
        : this.mode === "body" || this.mode === "split"
          ? (this.bodyChoice?.key ?? null)
          : null;
  }
  private restoreView(): void {
    this.headerViewer = this.headerChoices.some(
      (choice) => choice.key === this.preferredHeaderViewer,
    )
      ? this.preferredHeaderViewer
      : "raw";
    this.viewer =
      !this.preferredBodyViewer.startsWith("extension:") ||
      this.bodyChoices.some((choice) => choice.key === this.preferredBodyViewer)
        ? this.preferredBodyViewer
        : "auto";
    const available =
      !this.preferredProtocol ||
      [...this.headerChoices, ...this.bodyChoices].some(
        (choice) => choice.key === this.preferredProtocol,
      );
    this.mode = available
      ? this.preferredMode || (this.side === "request" ? "headers" : "body")
      : this.side === "request"
        ? "headers"
        : "body";
    this.setChoices();
    if (this.mode === "body" || this.mode === "split") {
      void this.inspectBody(false);
    }
  }
  automaticRejected(event: CustomEvent<{ selection: VisualizerSelection; key: string }>): void {
    const { selection, key } = event.detail;
    if (
      this.viewer !== "auto" ||
      this.bodyChoice?.key !== key ||
      this.retainedDetail()?.id !== selection.sessionId ||
      this.boundary !== selection.boundary
    ) {
      return;
    }
    this.rejectedAutomatic.add(key);
    this.setChoices();
    if (!this.bodyChoice) {
      void this.inspectBody();
    }
  }
  private async refreshChoices(force = false): Promise<void> {
    const detail = this.retainedDetail();
    if (!this.isConnected || !this.choiceVisible || !detail || !this.headerSelection) {
      return;
    }
    const key = JSON.stringify([
      detail.id,
      this.boundary,
      ...detail.requests.map((head) => [
        head.boundary,
        head.method,
        head.summary?.totalFields,
        head.summary?.serializedBytes,
      ]),
      ...detail.responses.map((head) => [
        head.boundary,
        head.status,
        head.summary?.totalFields,
        head.summary?.serializedBytes,
      ]),
      ...detail.storedBodies.map((body) => [
        body.boundary,
        body.availability,
        body.availability === "complete" ? body.retainedBytes : null,
        body.sha256,
      ]),
    ]);
    if (!force && this.choiceKey === key) {
      return;
    }
    this.choiceKey = key;
    this.rejectedAutomatic.clear();
    const generation = ++this.choiceGeneration,
      sessionId = detail.id,
      boundary = this.boundary;
    const current = (): boolean =>
      generation === this.choiceGeneration && this.choiceVisible && this.isConnected;
    try {
      const results = await Promise.all(
        (["headers", "body"] as const).map((surface) =>
          invoke<Omit<VisualizerChoice, "key">[]>("visualizer_choices", {
            selection: { sessionId, boundary, surface },
          }),
        ),
      );
      if (!current()) {
        return;
      }
      const map = (choices: Omit<VisualizerChoice, "key">[]): VisualizerChoice[] =>
        choices.map((choice) => ({
          ...choice,
          key: "extension:" + choice.extensionId + ":" + choice.visualizerId,
        }));
      const bodyChoices = map(results[1]!);
      if (bodyChoices.some((choice) => choice.automatic)) {
        // A newly available Auto visualizer can replace the visible body evidence.
        while (this.preferredBodyViewer === "auto") {
          const pending = this.sentBodyCopyCompletion();
          if (!pending) {
            break;
          }
          await pending;
          if (!current()) {
            return;
          }
        }
      }
      this.headerChoices = map(results[0]!);
      this.bodyChoices = bodyChoices;
      this.restoreView();
    } catch {
      if (generation === this.choiceGeneration) {
        this.choiceKey = "";
      }
    }
  }
  holdSentBodyCopy(event: CustomEvent<CopyRequest>): void {
    const source = this.liveSource;
    if (source?.kind !== "sent") {
      return;
    }
    const request = event.detail;
    const holdSource = request.holdSource;
    const current = request.current;
    request.holdSource = () => {
      this.sentBodyCopy?.release();
      const releaseSource = holdSource?.();
      const completion = Promise.withResolvers<void>();
      const release = () => {
        if (this.sentBodyCopy?.release === release) {
          const { plainPreviewGeneration, pendingPreview } = this.sentBodyCopy;
          this.sentBodyCopy = null;
          releaseSource?.();
          completion.resolve();
          if (pendingPreview) {
            queueMicrotask(() => {
              if (
                plainPreviewGeneration === this.generation &&
                this.isConnected &&
                !this.sentExplicitPreviewPending() &&
                !this.deferSentPlainPreview(pendingPreview)
              ) {
                void this.inspectBody(true, pendingPreview);
              }
            });
          }
        }
      };
      request.current = () => this.sentBodyCopy?.release === release && current();
      this.sentBodyCopy = {
        current: () =>
          source.key === this.liveSource?.key && request.source.isConnected && request.current(),
        completion: completion.promise,
        release,
        plainPreviewGeneration: request.source.matches("[data-copy-surface]")
          ? this.generation
          : null,
        pendingPreview: null,
      };
      return release;
    };
  }
  private deferSentPlainPreview(refresh: SentPreviewRefresh): boolean {
    const copy = this.sentBodyCopy;
    if (copy?.plainPreviewGeneration !== this.generation || !copy.current()) {
      return false;
    }
    // Read the latest capture once the copy menu releases its displayed evidence.
    if (copy.pendingPreview !== "explicit") {
      copy.pendingPreview = refresh;
    }
    return true;
  }
  private sentBodyCopyCompletion(pagedHexKey?: string): Promise<void> | null {
    if (this.liveSource?.kind !== "sent") {
      return null;
    }
    const hex = this.hexPreview;
    const copy = this.sentBodyCopy;
    const hexCopy =
      hex && (pagedHexKey === undefined || (hex.key === pagedHexKey && hex.source))
        ? this.hexViewer?.selectionInteractionCompletion
        : null;
    return hexCopy || (pagedHexKey === undefined && copy?.current() ? copy.completion : null);
  }
  changeHeaderViewer(event: Event): void {
    this.headerViewer = (event.currentTarget as HTMLSelectElement).value;
    this.setChoices();
    this.rememberView();
  }
  splitChanged(): void {
    this.headerShare = this.split + "%";
  }
  detailChanged(): void {
    this.preparedComposerRequest =
      this.detail?.routeSelection?.startsWith("composer-direct:") ?? false;
    if (this.detail?.id !== this.previousId) {
      this.authSourceNotice = "";
      this.previousId = this.detail?.id ?? null;
      this.headerOffset = 0;
      this.headersBusy = false;
      this.headerGeneration++;
      this.resetViewers();
      this.boundary = "";
      this.imageUrl = "";
    }
    this.updateMessage();
  }
  liveSourceChanged(previous?: PausedInspectorSource | null): void {
    const source = this.liveSource;
    if (previous?.key !== source?.key) {
      const sameExchange =
        previous &&
        source &&
        previous.correlation.controllerId === source.correlation.controllerId &&
        previous.correlation.exchangeId === source.correlation.exchangeId;
      this.sentCapture = null;
      this.sentCaptureRead = null;
      this.sentBodyCopy?.release();
      this.sentPreviewRefresh = null;
      this.sentExplicitPreviewGeneration = undefined;
      this.sentCopyInteractionGeneration = undefined;
      window.clearTimeout(this.sentCaptureTimer);
      window.clearTimeout(this.sentPreviewRetryTimer);
      this.sentCaptureRetryReads = 0;
      this.sentCaptureReadFailed = false;
      this.sentCaptureStatusUnavailable = false;
      this.headerSelection = null;
      this.bodySelection = null;
      this.headerOffset = 0;
      this.authSourceNotice = "";
      this.authCount = -1;
      this.authScanFailed = false;
      this.preferredProtocol = null;
      this.preferredMode = sameExchange ? this.mode : this.side === "request" ? "headers" : "body";
      this.preferredBodyViewer =
        sameExchange && ["formatted", "original-text", "bytes"].includes(this.viewer)
          ? this.viewer
          : "auto";
      this.preferredHeaderViewer = "raw";
      this.generation++;
      this.inspectedBodyKey = null;
      // A hidden Body pane can stay mounted when a different prepared request is selected.
      this.retainedPreviewReadPending = false;
      this.clearBodyPreview();
      this.bodyFacts = "";
      this.bodySummary = "";
      this.bodySourceReady = false;
      this.bodySourceLimited = false;
      this.bodySourceFields = false;
      this.resetViewers(this.preferredBodyViewer);
      void this.refreshSentCapture();
    }
    this.updateMessage();
  }
  private retainedDetail(): SessionDetail | null {
    return this.liveSource ? this.sentCapture : this.detail;
  }
  private sentExplicitPreviewPending(): boolean {
    return !!this.sentPreviewRefresh?.() || this.sentExplicitPreviewGeneration === this.generation;
  }
  private sentCaptureNeedsRefresh(body = this.retainedBody()): boolean {
    return (
      this.sentCaptureReadFailed ||
      !body ||
      body.availability === "capturing" ||
      (body.wireBodyBytes == null &&
        (["truncated", "disabled", "quota-omitted"].includes(body.availability) ||
          (body.availability === "lost" && this.sentCapture?.terminalState === "active")))
    );
  }
  private scheduleSentCaptureRefresh(): void {
    window.clearTimeout(this.sentCaptureTimer);
    if (
      this.liveSource?.kind !== "sent" ||
      !this.liveSource.head ||
      !this.choiceVisible ||
      (this.mode !== "body" && this.mode !== "split")
    ) {
      return;
    }
    const active = !this.sentCaptureReadFailed && this.sentCapture?.terminalState === "active";
    if (
      this.sentCaptureNeedsRefresh() &&
      (active || this.sentCaptureRetryReads < sentCaptureRetryLimit)
    ) {
      this.sentCaptureTimer = window.setTimeout(() => {
        // Bound retries before admission, after terminal state, and on read failure.
        if (!active) {
          this.sentCaptureRetryReads++;
        }
        void this.refreshSentCapture();
      }, sentCaptureRefreshDelay);
    }
  }

  private refreshSentCapture(): Promise<boolean> | null {
    const source = this.liveSource;
    if (source?.kind !== "sent" || !source.head) {
      return null;
    }
    if (this.sentCaptureRead) {
      return this.sentCaptureRead;
    }
    const { exchangeId: sessionId } = source.correlation;
    const read: Promise<boolean> = invoke<SessionDetail>("session_detail", { id: sessionId })
      .catch((error: unknown) =>
        error !== null &&
        typeof error === "object" &&
        "category" in error &&
        error.category === "unavailable" &&
        "retryable" in error &&
        error.retryable === false
          ? null
          : undefined,
      )
      .then((result) => {
        if (this.sentCaptureRead !== read) {
          return false;
        }
        this.sentCaptureRead = null;
        if (this.liveSource?.key !== source.key || !this.isConnected) {
          return false;
        }
        const previousBody = this.bodyMetadata;
        const previousKey = this.bodyInspectionKey();
        const explicitPreviewRefresh = this.sentExplicitPreviewPending();
        this.sentCaptureReadFailed = result === undefined;
        if (this.sentCaptureReadFailed) {
          this.scheduleSentCaptureRefresh();
          const body = this.retainedBody();
          const exhausted = this.sentCaptureRetryReads >= sentCaptureRetryLimit;
          const statusChanged = this.sentCaptureStatusUnavailable !== exhausted;
          this.sentCaptureStatusUnavailable = exhausted;
          if (
            (this.mode === "body" || this.mode === "split") &&
            (!body || statusChanged) &&
            (!explicitPreviewRefresh || !canPreviewRetainedBody(body))
          ) {
            if (!this.updateSentPreviewStatus(previousKey, previousBody, body)) {
              void this.inspectBody(false, "background");
            }
          }
          return false;
        }
        const detail = result?.id === sessionId ? result : null;
        this.sentCaptureStatusUnavailable = false;
        this.sentCapture = detail;
        if (detail?.terminalState === "active") {
          this.sentCaptureRetryReads = 0;
        }
        const capturedHead = detail?.requests.find((head) => head.boundary === "upstream-request");
        const captured =
          capturedHead &&
          source.head?.headers.every(
            (field) =>
              !field.sensitive ||
              capturedHead.headers.some(
                (capturedField) => field.index === capturedField.index && capturedField.sensitive,
              ),
          );
        this.headerSelection = captured
          ? { sessionId, boundary: "upstream-request", surface: "headers" }
          : null;
        this.bodySelection = captured
          ? { sessionId, boundary: "upstream-request", surface: "body" }
          : null;
        if (!captured && (this.choiceKey || this.bodyChoice || this.headerChoice)) {
          this.resetChoices();
        }
        this.bodyMetadata = this.retainedBody();
        const retentionLost =
          canPreviewRetainedBody(previousBody) && !canPreviewRetainedBody(this.bodyMetadata);
        if (retentionLost) {
          // Once the capture confirms loss, pending work may no longer publish or copy it.
          this.sentPreviewRefresh = null;
          this.sentExplicitPreviewGeneration = undefined;
          this.sentBodyCopy?.release();
          if (this.bodyExtension) {
            this.bodyChoices = [];
            this.setChoices();
          }
          void this.inspectBody();
        }
        this.scheduleSentCaptureRefresh();
        void this.refreshChoices();
        if (
          !retentionLost &&
          !explicitPreviewRefresh &&
          (this.mode === "body" || this.mode === "split") &&
          !this.updateSentPreviewStatus(previousKey, previousBody, this.bodyMetadata)
        ) {
          void this.inspectBody(false, "background");
        }
        return true;
      });
    this.sentCaptureRead = read;
    return read;
  }
  private updateSentPreviewStatus(
    previousKey: string,
    previous: StoredBodyMetadata | null,
    body: StoredBodyMetadata | null,
  ): boolean {
    if (
      !previous ||
      !canPreviewRetainedBody(body) ||
      this.inspectedBodyKey !== previousKey ||
      this.retainedPreviewReadPending ||
      !this.retainedPreviewDetails ||
      (!this.bodySource && !this.hexPreview && !this.imageUrl) ||
      (this.decodeContent &&
        this.viewer !== "bytes" &&
        body.contentCodings.length > 0 &&
        (previous.availability === "complete") !== (body.availability === "complete")) ||
      previous.exchangeId !== body.exchangeId ||
      previous.boundary !== body.boundary ||
      previous.retainedBytes !== body.retainedBytes ||
      (previous.sha256 && previous.sha256 !== body.sha256) ||
      previous.mediaType !== body.mediaType ||
      previous.charset !== body.charset ||
      previous.contentCodings.join(",") !== body.contentCodings.join(",")
    ) {
      return false;
    }
    if (this.deferSentPlainPreview("background")) {
      return true;
    }
    // Keep an already readable preview mounted when only its capture status changes.
    this.inspectedBodyKey = this.bodyInspectionKey();
    this.setRetainedPreviewDetails(body, this.retainedPreviewDetails);
    return true;
  }
  private retainedBody(): StoredBodyMetadata | null {
    return (
      this.retainedDetail()?.storedBodies.find((body) => body.boundary === this.boundary) ?? null
    );
  }
  private heads(): HeadView[] {
    if (this.liveSource) {
      return this.liveSource.head ? [this.liveSource.head] : [];
    }
    return this.side === "request" ? (this.detail?.requests ?? []) : (this.detail?.responses ?? []);
  }
  private updateMessage(): void {
    this.copyUrlAvailable = this.liveSource ? !!this.liveSource.url : !!this.detail;
    this.headerGeneration++;
    this.headersBusy = false;
    if (this.liveSource) {
      this.requestFields = [];
      this.updateLiveMessage(this.liveSource);
      return;
    }
    const heads = this.heads();
    const expected = this.side === "request" ? "client-request" : "client-response";
    this.boundaries = heads.map((head) => ({
      id: head.boundary,
      label: stages[head.boundary] ?? head.boundary,
    }));
    if (!heads.some((head) => head.boundary === this.boundary)) {
      this.boundary =
        heads.find((head) => head.boundary === expected)?.boundary ??
        heads[0]?.boundary ??
        expected;
    }
    const head = heads.find((head) => head.boundary === this.boundary);
    this.bodyMetadata =
      this.detail?.storedBodies.find((body) => body.boundary === this.boundary) ?? null;
    this.requestFields = this.detail ? requestTextSources(this.detail.id, head) : [];
    this.headSummary = head
      ? this.side === "request"
        ? (head.method ?? "") + " " + (head.requestTarget ?? head.target ?? "")
        : "HTTP " + head.status + " · " + (stages[head.boundary] ?? head.boundary)
      : this.detail
        ? "Waiting for " + this.side + " headers"
        : "Select an exchange";
    if (this.headerOffset > 0) {
      void this.loadHeaderPage(this.headerOffset);
    } else {
      this.renderHeaders(head?.headers ?? [], head?.summary, 0);
      if (this.largestFirst && (head?.summary?.totalFields ?? 0) > 512) {
        void this.loadHeaderPage(0);
      }
    }
    this.sourceIp = this.side === "request" ? (this.detail?.sourceIp ?? "") : "";
    this.sortHeaders();
    this.rawSource = this.detail?.rawDataTruncated ? { kind: "raw", id: this.detail.id } : null;
    this.detailsText = this.detail
      ? JSON.stringify(
          {
            terminal: this.detail.terminal,
            route: this.detail.routeSelection,
            attempts: this.detail.routeAttempts,
            hookEffects: this.detail.hookEffects,
            diagnostics: this.detail.diagnostics,
            sequenceLoss: this.detail.sequenceLoss,
            ...(this.detail.composerOrigin ? { composerSource: this.detail.composerOrigin } : {}),
          },
          null,
          2,
        )
      : "No exchange selected.";
    this.headerSelection = this.detail
      ? { sessionId: this.detail.id, boundary: this.boundary, surface: "headers" }
      : null;
    this.bodySelection = this.detail
      ? { sessionId: this.detail.id, boundary: this.boundary, surface: "body" }
      : null;
    const authKey = JSON.stringify([
      this.detail?.id,
      this.boundary,
      this.detail?.authRevisions?.[this.boundary] ?? head,
      this.bodyMetadata,
    ]);
    if (
      this.authSelection?.sessionId !== this.detail?.id ||
      this.authSelection?.boundary !== this.boundary
    ) {
      this.authInterpretation = "auto";
    }
    this.authSelection = this.detail
      ? { sessionId: this.detail.id, boundary: this.boundary, key: authKey }
      : null;
    void this.refreshChoices();
    if (this.detail && (this.mode === "body" || this.mode === "split")) {
      void this.inspectBody(false);
    } else if (!this.detail || this.bodyInspectionKey() !== this.inspectedBodyKey) {
      this.generation++;
      this.inspectedBodyKey = null;
      this.loading = false;
      this.hexPreview = null;
      this.imageUrl = "";
      this.bodyText = "";
      this.bodySource = null;
      this.bodyExpansion = null;
      this.bodyNotice = "Select an exchange to preview its body.";
      this.bodyFacts = "";
      this.bodySummary = "";
    }
  }
  private updateLiveMessage(source: PausedInspectorSource): void {
    const { head } = source;
    this.boundaries = [];
    this.boundary = head?.boundary ?? "";
    this.headSummary =
      head?.method && head.target
        ? `${head.method} ${head.target}`
        : head?.status
          ? `HTTP ${head.status}`
          : "";
    this.sourceIp = "";
    this.detailsText = "";
    this.rawSource = null;
    this.authSelection = null;
    this.bodyMetadata = this.retainedBody();
    this.renderLiveHeaders(this.headerOffset);
    if (this.mode === "body" || this.mode === "split") {
      void this.inspectBody(false);
    }
  }
  showMode(mode: string): void {
    if (mode === "auth") {
      this.authSourceNotice = "";
      this.authRequestedKey = this.authSelection?.key ?? "";
    } else {
      this.authInterpretation = "auto";
    }
    this.mode = mode;
    this.rememberView();
    if (mode === "body" || mode === "split") {
      if (this.sentCaptureNeedsRefresh()) {
        void this.refreshSentCapture();
      }
      void this.inspectBody(false);
    }
    this.scheduleSentCaptureRefresh();
  }
  private resetViewers(viewer = "auto"): void {
    this.resetChoices(viewer);
    this.mode = this.preferredProtocol
      ? this.side === "request"
        ? "headers"
        : "body"
      : this.preferredMode || this.mode;
  }
  private resetChoices(viewer = "auto"): void {
    this.viewer = viewer;
    this.headerViewer = "raw";
    this.headerChoice = null;
    this.bodyChoice = null;
    this.bodyExtension = false;
    this.headerChoices = [];
    this.bodyChoices = [];
    this.choiceKey = "";
    this.choiceGeneration++;
    this.rejectedAutomatic.clear();
  }
  changeBoundary(event: Event): void {
    this.authSourceNotice = "";
    this.headerOffset = 0;
    this.resetViewers();
    this.boundary = (event.currentTarget as HTMLSelectElement).value;
    this.updateMessage();
  }
  toggleHeaderOrder(): void {
    this.largestFirst = !this.largestFirst;
    this.headerOffset = 0;
    const head = this.heads().find((head) => head.boundary === this.boundary);
    if (this.liveSource || (head?.summary?.totalFields ?? 0) > 512) {
      void this.loadHeaderPage(0);
    } else {
      this.sortHeaders();
    }
  }
  previousHeaders(): void {
    void this.loadHeaderPage(Math.max(0, this.headerOffset - 512));
  }
  nextHeaders(): void {
    if (this.headerNextOffset !== null) {
      void this.loadHeaderPage(this.headerNextOffset);
    }
  }
  private renderHeaders(fields: HeadView["headers"], summary?: HeaderSummary, offset = 0): void {
    this.headerRows = fields.map((header, index) => ({
      id: String(header.index ?? offset + index),
      expansion:
        header.truncated && this.detail && !this.liveSource
          ? {
              kind: "header" as const,
              id: this.detail.id,
              boundary: this.boundary,
              index: header.index ?? offset + index,
            }
          : null,
      sensitive: header.sensitive,
      name: header.name,
      value: header.sensitive ? "[redacted]" : header.value,
      bytes: header.fieldBytes ?? 0,
      size: header.fieldBytes == null ? "Unavailable" : formatBytes(header.fieldBytes),
      sizeTitle:
        exactHeaderBytes(header.fieldBytes) + " · Field name, colon-space, original value and CRLF",
      valueSizeTitle:
        exactHeaderBytes(header.valueBytes) + " · Original field value before redaction",
      valueSize: header.valueBytes == null ? "Unavailable" : formatBytes(header.valueBytes),
    }));
    const total = summary?.totalFields ?? fields.length,
      measured = fields.every((header) => header.fieldBytes != null);
    const bytes = summary
      ? summary.serializedBytes
      : measured
        ? this.headerRows.reduce((sum, row) => sum + row.bytes, 2)
        : null;
    this.headersSummaryTitle =
      exactHeaderBytes(bytes) +
      " · Sum of original serialized fields and final CRLF, before redaction; HTTP/1 equivalent";
    this.headersSummary =
      fields.length || summary
        ? total + " headers · " + (bytes === null ? "size unavailable" : formatBytes(bytes))
        : "";
    this.authorizationState =
      summary?.authorization ??
      (fields.length
        ? fields.some((header) => header.name.toLowerCase() === "authorization")
          ? "present"
          : "absent"
        : "unknown");
    this.proxyAuthorizationState =
      summary?.proxyAuthorization ??
      (fields.length
        ? fields.some((header) => header.name.toLowerCase() === "proxy-authorization")
          ? "present"
          : "absent"
        : "unknown");
    this.authorizationPresent = this.authorizationState === "present";
    this.proxyAuthorizationPresent = this.proxyAuthorizationState === "present";
    this.headerNextOffset = offset + fields.length < total ? offset + fields.length : null;
    this.headerPageText =
      total > 512
        ? "Showing " + (offset + 1) + "–" + (offset + fields.length) + " of " + total + " headers"
        : "";
  }
  private async loadHeaderPage(offset: number): Promise<void> {
    if (this.liveSource) {
      this.renderLiveHeaders(offset);
      return;
    }
    if (!this.detail) {
      return;
    }
    const id = this.detail.id,
      boundary = this.boundary,
      generation = ++this.headerGeneration;
    this.headersBusy = true;
    try {
      const page = await invoke<HeaderPage>("inspect_headers", {
        id,
        boundary,
        offset,
        largestFirst: this.largestFirst,
      });
      if (
        !this.isConnected ||
        this.detail?.id !== id ||
        this.boundary !== boundary ||
        generation !== this.headerGeneration
      ) {
        return;
      }
      this.headerOffset = page.offset;
      this.renderHeaders(page.headers, page.summary, page.offset);
    } catch (error: unknown) {
      if (generation === this.headerGeneration) {
        this.$emit("diagnostic", "Headers could not be loaded: " + describeError(error));
      }
    } finally {
      if (generation === this.headerGeneration) {
        this.headersBusy = false;
      }
    }
  }
  private renderLiveHeaders(requestedOffset: number): void {
    const head = this.liveSource?.head;
    const fields = head?.headers ?? [];
    const totalFields = fields.length;
    const offset = Math.min(
      requestedOffset,
      Math.max(0, Math.floor((totalFields - 1) / 512) * 512),
    );
    const ordered = this.largestFirst
      ? [...fields].sort((left, right) => (right.fieldBytes ?? 0) - (left.fieldBytes ?? 0))
      : fields;
    this.headerOffset = offset;
    this.renderHeaders(
      ordered.slice(offset, offset + 512),
      head
        ? {
            totalFields,
            serializedBytes: fields.every((field) => field.fieldBytes != null)
              ? fields.reduce((sum, field) => sum + (field.fieldBytes ?? 0), 2)
              : null,
            valueBytes: fields.every((field) => field.valueBytes != null)
              ? fields.reduce((sum, field) => sum + (field.valueBytes ?? 0), 0)
              : null,
            authorization: fields.some((field) => field.name.toLowerCase() === "authorization")
              ? "present"
              : "absent",
            proxyAuthorization: fields.some(
              (field) => field.name.toLowerCase() === "proxy-authorization",
            )
              ? "present"
              : "absent",
          }
        : undefined,
      offset,
    );
  }
  private sortHeaders(): void {
    this.headerRows = [...this.headerRows].sort(
      this.largestFirst ? (a, b) => b.bytes - a.bytes : (a, b) => Number(a.id) - Number(b.id),
    );
  }
  async changeViewer(event: Event): Promise<void> {
    const eventTarget = event?.currentTarget;
    const value = (eventTarget as HTMLSelectElement).value;
    if (value.startsWith("auth:") && authBodyFormats[value.slice(5)]) {
      const focus = captureFocus(this);
      this.authInterpretation = value.slice(5);
      this.showMode("auth");
      const current = this.renderScope();
      await this.$whenRendered();
      if (current() && focus()) {
        this.authTab?.focus();
      }
      return;
    }
    this.viewer = value;
    if (this.viewer === "auto") {
      this.rejectedAutomatic.clear();
    }
    this.setChoices();
    this.rememberView();
    void this.inspectBody();
  }
  changeDecoding(event: Event): void {
    this.decodeContent = (event.currentTarget as HTMLInputElement).checked;
    void this.inspectBody();
  }
  resizeHeaders(event: CustomEvent<{ value: number; committed: boolean }>): void {
    this.headerShare = event.detail.value + "%";
    this.$emit("inspector-resize", { side: this.side, ...event.detail });
  }
  private bodyInspectionKey(): string {
    const body = this.retainedBody();
    const live = this.liveSource;
    const status = this.heads().find((head) => head.boundary === this.boundary)?.status;
    // Session detail objects also change for unrelated traffic and timing updates.
    // Only the selected body evidence and its interpretation invalidate this view.
    return JSON.stringify([
      this.retainedDetail()?.id,
      live?.kind === "draft" ? live.bodyKey : live?.key,
      !!this.sentCaptureRead && !body,
      this.sentCaptureStatusUnavailable,
      this.side,
      this.boundary,
      this.viewer,
      this.decodeContent,
      Number(this.bodyLimit?.value ?? 262144),
      status,
      this.detail ? opaqueConnectTransport(this.detail)?.tunnelDestination : null,
      this.detail?.routeSelection?.startsWith("process-bypass-tunnel:"),
      body
        ? [
            body.exchangeId,
            body.boundary,
            body.observedBytes,
            body.wireBodyBytes,
            body.retainedBytes,
            body.availability,
            body.availability === "capturing" ? this.retainedDetail()?.terminalState : null,
            body.mediaType,
            body.charset,
            body.contentCodings,
            body.sha256,
            body.reason,
            body.lengthKnown,
          ]
        : null,
    ]);
  }
  private clearBodyPreview(keepHexKey?: string): void {
    this.retainedPreviewDetails = null;
    if (keepHexKey === undefined || this.hexPreview?.key !== keepHexKey) {
      this.hexPreview = null;
    }
    this.pagedHex = false;
    this.imageUrl = "";
    this.loading = false;
    this.bodyText = "";
    this.bodySource = null;
    this.bodyExpansion = null;
    this.bodyNotice = "";
    this.bodyCopyLabel = "Body preview";
  }
  async toggleDecodedHex(): Promise<void> {
    if (this.loading || !this.hexPreview?.decodedView) {
      return;
    }
    await this.inspectBody(
      true,
      undefined,
      sentCaptureRetryLimit,
      true,
      this.hexPreview.decodedView === "preview",
    );
  }
  async inspectBody(
    force = true,
    refresh: SentPreviewRefresh | undefined = !force && this.liveSource?.kind === "sent"
      ? "background"
      : undefined,
    retries = sentCaptureRetryLimit,
    catchUp = true,
    expandDecodedHex = false,
  ): Promise<void> {
    if (refresh === "background" && this.sentExplicitPreviewPending()) {
      return;
    }
    if (this.bodyExtension) {
      window.clearTimeout(this.sentPreviewRetryTimer);
      this.generation++;
      this.loading = false;
      this.hexPreview = null;
      this.imageUrl = "";
      this.bodyText = "";
      this.bodySource = null;
      this.bodyExpansion = null;
      this.inspectedBodyKey = null;
      return;
    }
    const inspectionKey = this.bodyInspectionKey();
    if (
      !force &&
      (inspectionKey === this.inspectedBodyKey ||
        (refresh === "background" &&
          this.sentCopyInteractionGeneration === this.generation &&
          canPreviewRetainedBody(this.retainedBody())))
    ) {
      return;
    }
    if (refresh && this.deferSentPlainPreview(refresh)) {
      return;
    }
    window.clearTimeout(this.sentPreviewRetryTimer);
    this.inspectedBodyKey = inspectionKey;
    this.retainedPreviewReadPending = false;
    const generation = ++this.generation;
    const live = this.liveSource;
    const detail = this.retainedDetail();
    const body = this.retainedBody();
    const previewKey = [
      live?.key ?? detail?.id,
      this.boundary,
      this.viewer,
      this.decodeContent,
    ].join(":");
    // A growing capture can still show the same bounded prefix.
    const preservePreview =
      !!refresh &&
      live?.kind === "sent" &&
      canPreviewRetainedBody(body) &&
      this.retainedPreviewDetails &&
      (this.bodySource || this.hexPreview || this.imageUrl);
    if (!preservePreview) {
      this.clearBodyPreview(previewKey);
    }
    if (live?.kind === "draft") {
      this.inspectDraft(live, inspectionKey, previewKey);
      return;
    }
    if (live?.kind === "sent" && !body) {
      this.hexPreview = null;
      this.bodyFacts = "";
      this.bodySummary = "";
      this.viewerLabel = "Unavailable";
      this.loading = Boolean(this.sentCaptureRead);
      this.bodyNotice = this.loading
        ? "Checking for retained request body bytes…"
        : live.head
          ? "The prepared request body is unavailable in Traffic. Use Refresh preview to check again."
          : live.headNotice;
      return;
    }
    if (!detail) {
      this.hexPreview = null;
      return;
    }
    const head = this.heads().find((head) => head.boundary === this.boundary);
    if (!preservePreview) {
      this.bodyFacts = body ? this.retentionFacts(body) : "";
      this.bodySummary = body
        ? formatBytes(body.retainedBytes) + " · " + this.retentionStatus(body)
        : "";
      this.viewerLabel = this.viewer === "auto" ? "Auto" : this.viewer;
    }
    const notModified = this.side === "response" && head?.status === 304 && !body?.retainedBytes;
    const revalidated =
      "304 Not Modified — no response body is expected. The client uses its cached representation.";
    const evidence = detail.savedEvidence;
    const availability = evidence?.["NetLog " + this.side + " body"];
    if (
      availability &&
      !body?.retainedBytes &&
      (!body || ["lost", "unavailable", "complete"].includes(body.availability)) &&
      (availability !== "Recorded" || body?.availability === "complete")
    ) {
      const count = this.side === "response" ? evidence?.["NetLog filtered bytes"] : undefined;
      const completion = this.side === "response" ? evidence?.["NetLog completion"] : undefined;
      const outcome =
        completion === "Browser followed a cached redirect"
          ? "The browser followed a cached redirect. HTTP status wasn’t recorded. "
          : this.side === "response" && detail.browserCached
            ? "Served from browser cache. HTTP status wasn’t recorded. "
            : completion === "Request end was not recorded"
              ? "Outcome unknown. The request end wasn’t recorded. "
              : completion === "Request ended. Response details unavailable."
                ? completion + " "
                : "";
      this.bodySummary =
        availability === "No body expected"
          ? "0 B"
          : availability === "Recorded"
            ? "Empty body"
            : availability === "Incomplete"
              ? "Incomplete body"
              : "Body not recorded";
      this.bodyFacts =
        count != null
          ? count + " filtered bytes"
          : body?.observedBytes
            ? formatBytes(body.observedBytes) + " observed"
            : availability === "No body expected"
              ? "No payload is expected for this response."
              : "No body bytes were retained.";
      this.hexPreview = null;
      let explanation: string;
      if (notModified) {
        explanation = revalidated;
      } else if (availability === "Byte counts only") {
        explanation =
          "This NetLog recorded byte counts only" +
          (count ? " (" + count + " filtered bytes)." : ".");
      } else if (availability === "Incomplete") {
        explanation = "Only part of the response body was recorded.";
      } else if (availability === "No body expected") {
        explanation = "No response body expected.";
      } else if (availability === "Recorded") {
        explanation = "Chromium recorded an empty body.";
      } else {
        explanation = "This NetLog doesn’t include the " + this.side + " body.";
      }
      this.bodyNotice = outcome + explanation;
      if (this.viewer === "metadata") {
        this.bodyText = JSON.stringify(
          {
            boundary: this.boundary,
            availability,
            observedBytes: body?.observedBytes,
            retainedBytes: body?.retainedBytes,
            filteredBytes: count,
          },
          null,
          2,
        );
        this.bodyCopyLabel = "Body metadata";
        this.viewerLabel = "Metadata";
      }
      return;
    }
    const tunnel = !live && opaqueConnectTransport(detail);
    if (tunnel) {
      this.hexPreview = null;
      const reason = detail.routeSelection?.startsWith("process-bypass-tunnel:")
        ? "The caller was excluded by the process filter. Only connection context was retained; CONNECT headers were not recorded."
        : "HTTPS decryption was disabled.";
      this.bodyNotice =
        "Opaque CONNECT tunnel to " +
        tunnel.tunnelDestination +
        ". " +
        reason +
        " Tunnel contents and the tunneled protocol were not inspected. Open Details → Connection for outcomes, endpoints and byte counts.";
      this.viewerLabel = "Opaque tunnel";
      return;
    }
    if (this.viewer === "metadata") {
      this.bodyText = body ? JSON.stringify(body, null, 2) : "";
      this.bodyNotice = body
        ? this.sentCaptureStatusUnavailable
          ? this.retentionReason(body)
          : ""
        : "No body metadata was captured for this message stage.";
      this.bodyCopyLabel = "Body metadata";
      this.viewerLabel = "Metadata";
      return;
    }
    if (notModified) {
      this.bodyNotice = revalidated;
      this.viewerLabel = "Auto · no body";
      return;
    }
    if (!body) {
      this.hexPreview = null;
      this.bodyNotice =
        this.side === "request"
          ? "No request body is available. Check retention settings or the source capture."
          : "No response body metadata was captured. The Details tab shows exchange failures and capture loss.";
      return;
    }
    if (["unavailable", "disabled", "evicted", "quota-omitted"].includes(body.availability)) {
      this.hexPreview = null;
      this.bodyNotice = this.retentionReason(body);
      return;
    }
    if (!body.retainedBytes) {
      this.hexPreview = null;
      this.bodyNotice =
        body.availability === "complete" && body.observedBytes === 0
          ? "This " + this.side + " has no body."
          : this.retentionReason(body);
      return;
    }
    if (!preservePreview) {
      this.loading = true;
      this.bodyNotice = "Loading preview…";
    }
    this.retainedPreviewReadPending = true;
    const explicitSentRead = live?.kind === "sent" && refresh === "explicit";
    const maxBytes = Number(this.bodyLimit?.value ?? 262144);
    const acceptTrailingSnapshot =
      explicitSentRead && !catchUp
        ? (snapshot: StoredBodyMetadata) =>
            Number(this.bodyLimit?.value ?? 262144) === maxBytes &&
            this.retainsPreviewSnapshot(snapshot)
        : undefined;
    if (explicitSentRead) {
      this.sentExplicitPreviewGeneration = generation;
    }
    try {
      if (this.viewer === "bytes" || expandDecodedHex) {
        await this.inspectPagedHex(
          previewKey,
          generation,
          refresh,
          "",
          acceptTrailingSnapshot,
          expandDecodedHex,
        );
        return;
      }
      let inspection = await invoke<BodyInspection>("inspect_body", {
        request: {
          sessionId: detail.id,
          boundary: this.boundary,
          representation: this.viewer,
          decodeContent: this.viewer !== "bytes" && this.decodeContent,
          offset: 0,
          maxBytes,
        },
      });
      if (
        generation !== this.generation ||
        !this.isConnected ||
        (refresh && this.deferSentPlainPreview(refresh))
      ) {
        return;
      }
      // The native formatter may reject valid deep documents or large numbers.
      // Give the token-preserving viewer the decoded source in that case.
      if (
        this.viewer === "formatted" &&
        inspection.representation === "unavailable" &&
        inspection.metadata.availability === "complete"
      ) {
        inspection = await invoke<BodyInspection>("inspect_body", {
          request: {
            sessionId: detail.id,
            boundary: this.boundary,
            representation: "original-text",
            decodeContent: this.decodeContent,
            offset: 0,
            maxBytes,
          },
        });
        if (
          generation !== this.generation ||
          !this.isConnected ||
          (refresh && this.deferSentPlainPreview(refresh))
        ) {
          return;
        }
      }
      const liveRaw =
        live?.kind === "sent" &&
        !inspection.decoded &&
        (!this.decodeContent || !inspection.metadata.contentCodings.length);
      let source: BodySourcePreview | null = null;
      if (["original-text", "formatted-json"].includes(inspection.representation)) {
        source = {
          key: liveRaw ? previewKey : inspectionKey,
          text: inspection.display,
          originalText:
            inspection.originalText ??
            (inspection.representation === "original-text" ? inspection.display : null),
          mediaType: inspection.metadata.mediaType,
          formatted: inspection.representation === "formatted-json" || this.viewer === "formatted",
          decoded: inspection.decoded,
          truncated: inspection.truncated,
        };
      }
      // A growing text body can temporarily end inside a Unicode character.
      const unreadableSource =
        (inspection.representation === "bytes" || inspection.representation === "unavailable") &&
        canPreviewRetainedBody(inspection.metadata);
      if (
        refresh &&
        preservePreview &&
        liveRaw &&
        this.retainedPreviewDetails &&
        (source || unreadableSource)
      ) {
        if (refresh === "background" && this.bodySourceViewer?.shouldDeferLiveUpdate(source)) {
          this.bodyMetadata = inspection.metadata;
          this.setRetainedPreviewDetails(inspection.metadata, {
            facts: this.retainedPreviewDetails.facts,
            notice: this.retainedPreviewDetails.notice,
            ...(this.retainedPreviewDetails.formattedNotice
              ? { formattedNotice: this.retainedPreviewDetails.formattedNotice }
              : {}),
            updateDeferred: true,
          });
          return;
        }
        if (source) {
          source.liveUpdate = true;
        }
      }
      if (
        inspection.representation === "bytes" &&
        inspection.bytesBase64 !== null &&
        !inspection.decoded
      ) {
        await this.inspectPagedHex(
          previewKey,
          generation,
          refresh,
          inspection.warning ?? "",
          acceptTrailingSnapshot,
        );
        return;
      }
      if (
        live?.kind === "sent" &&
        refresh &&
        (!(await this.waitForSentBodyCopy(
          previewKey,
          generation,
          refresh,
          () =>
            inspection.representation !== "unavailable" &&
            !!acceptTrailingSnapshot?.(inspection.metadata),
        )) ||
          generation !== this.generation ||
          !this.isConnected)
      ) {
        return;
      }
      if (refresh && this.deferSentPlainPreview(refresh)) {
        return;
      }
      this.bodyMetadata = inspection.metadata;
      const labels: Record<string, string> = {
        "formatted-json": "JSON",
        "original-text": "Text",
        bytes: "Hex",
        image: "Image",
        metadata: "Metadata",
        unavailable: "Unavailable",
      };
      // Even a valid JSON prefix is shown verbatim. Do not describe it as
      // formatted or claim an XSSI prefix was removed from the displayed text.
      const rawPrefix = inspection.truncated && inspection.representation === "formatted-json";
      const label =
        (this.viewer === "auto" ? "Auto · " : "") +
        (rawPrefix ? "Text" : (labels[inspection.representation] ?? inspection.representation));
      let formattedNotice =
        inspection.representation === "formatted-json" && !rawPrefix ? inspection.warning : null;
      const facts =
        " · " +
        formatBytes(inspection.displayBytes) +
        " shown" +
        (inspection.decoded ? " · decoded" : "") +
        (inspection.truncated ? " · preview truncated" : "");
      this.bodySummary =
        formatBytes(inspection.displayBytes) +
        " shown · " +
        (inspection.decoded ? "content decoded" : "no content decoding") +
        (inspection.truncated ? " · preview limited" : "");
      let notice = [
        inspection.representation === "formatted-json" ? null : inspection.warning,
        inspection.truncated ? "Preview limited to the displayed portion." : "",
      ]
        .filter(Boolean)
        .join("\n");
      this.pagedHex = false;
      this.bodyCopyLabel = "Body preview";
      this.bodyText = "";
      if (inspection.representation === "bytes" && inspection.bytesBase64 !== null) {
        this.hexPreview = {
          key: previewKey,
          bytes: decodeBytes(inspection.bytesBase64),
          offset: inspection.byteOffset,
          truncated: inspection.truncated,
          decodedView: inspection.truncated ? "preview" : undefined,
        };
      } else {
        this.hexPreview = null;
        this.bodyText = inspection.display;
        if (!inspection.display && !notice && inspection.representation !== "image") {
          notice = "No body content.";
        }
        if (inspection.representation === "metadata") {
          this.bodyCopyLabel = "Body metadata";
        }
        if (inspection.representation === "unavailable") {
          notice = inspection.warning || inspection.display || "Body preview is unavailable.";
          this.bodyText = "";
        }
      }
      const preview = this.bodySource;
      if (
        !source ||
        !preview ||
        source.text !== preview.text ||
        source.originalText !== preview.originalText ||
        source.mediaType !== preview.mediaType ||
        source.formatted !== preview.formatted ||
        source.decoded !== preview.decoded ||
        preview.fullJson ||
        source.truncated !== preview.truncated
      ) {
        this.viewerLabel = label;
        this.bodySource = source;
      } else {
        // The same sent preview stays mounted across refreshes. Its viewer
        // won't re-emit the actual formatting result or the prefix notice.
        formattedNotice ??= this.retainedPreviewDetails?.formattedNotice ?? null;
      }
      // A growing request can fit in the byte preview and already exceed the
      // JSON structure budget. Keep its page source until a complete snapshot
      // replaces it, even if a background refresh is deferred while reading.
      this.bodyExpansion =
        source && (inspection.truncated || inspection.metadata.availability !== "complete")
          ? { kind: "body", id: detail.id, boundary: this.boundary, decoded: inspection.decoded }
          : null;
      this.setRetainedPreviewDetails(inspection.metadata, {
        facts,
        notice,
        ...(formattedNotice ? { formattedNotice } : {}),
      });
      this.imageUrl = inspection.previewHandle
        ? convertFileSrc("preview/" + inspection.previewHandle, "transmog-preview")
        : "";
    } catch (error: unknown) {
      if (
        generation !== this.generation ||
        !this.isConnected ||
        (explicitSentRead && this.inspectedBodyKey !== this.bodyInspectionKey()) ||
        (refresh && this.deferSentPlainPreview(refresh))
      ) {
        return;
      }
      if (preservePreview && this.retainedPreviewDetails) {
        const showRefreshFailure = () => {
          if (this.retainedPreviewDetails && (!refresh || !this.deferSentPlainPreview(refresh))) {
            this.setRetainedPreviewDetails(this.retainedBody() ?? body, {
              ...this.retainedPreviewDetails,
              refreshFailed: true,
            });
          }
        };
        if (retries > 0) {
          // Capture can finalize during a read without another metadata change.
          this.sentPreviewRetryTimer = window.setTimeout(() => {
            if (
              generation !== this.generation ||
              !this.isConnected ||
              this.sentExplicitPreviewPending()
            ) {
              return;
            }
            if (this.choiceVisible && (this.mode === "body" || this.mode === "split")) {
              void this.inspectBody(true, refresh, retries - 1, catchUp);
            } else {
              showRefreshFailure();
            }
          }, sentCaptureRefreshDelay);
        } else {
          showRefreshFailure();
        }
        return;
      }
      this.retainedPreviewDetails = null;
      this.pagedHex = false;
      this.hexPreview = null;
      this.imageUrl = "";
      this.bodyText = "";
      this.bodySource = null;
      this.bodyExpansion = null;
      this.bodyFacts = this.retentionFacts(body);
      this.bodySummary = formatBytes(body.retainedBytes) + " · " + this.retentionStatus(body);
      this.bodyNotice =
        "Preview unavailable: " +
        describeError(error) +
        ".\n\n" +
        this.retentionReason(body) +
        " Raw Hex shows the " +
        formatBytes(body.retainedBytes) +
        " retained bytes with decoding disabled. Metadata shows the capture status and reason.";
    } finally {
      if (explicitSentRead && this.sentExplicitPreviewGeneration === generation) {
        this.sentExplicitPreviewGeneration = undefined;
      }
      if (generation === this.generation) {
        this.retainedPreviewReadPending = false;
        this.loading = false;
        if (
          explicitSentRead &&
          this.inspectedBodyKey !== this.bodyInspectionKey() &&
          (this.mode === "body" || this.mode === "split") &&
          !this.sentExplicitPreviewPending()
        ) {
          // A capture poll can advance during the IPC. Apply the user's refresh to
          // that newer capture once, then leave further growth to ordinary updates.
          if (catchUp) {
            void this.inspectBody(true, "explicit", retries, false);
          } else {
            void this.inspectBody(false, "background");
          }
        }
      }
    }
  }
  async refreshPreview(): Promise<void> {
    const scope = this.renderScope();
    const generation = this.generation;
    const current = () => generation === this.generation && scope();
    window.clearTimeout(this.sentPreviewRetryTimer);
    this.sentPreviewRefresh = current;
    const read = this.refreshSentCapture();
    const ready = !read || (await read) || canPreviewRetainedBody(this.retainedBody());
    while (ready && this.sentPreviewRefresh === current && current()) {
      const pending = this.sentBodyCopyCompletion();
      if (!pending) {
        break;
      }
      await pending;
    }
    if (this.sentPreviewRefresh === current) {
      this.sentPreviewRefresh = null;
      if (current()) {
        if (ready) {
          await this.inspectBody(true, "explicit");
        } else if (this.liveSource?.kind === "sent") {
          await this.inspectBody(false, "background");
        }
      }
    }
  }
  private inspectDraft(
    source: Extract<PausedInspectorSource, { kind: "draft" }>,
    inspectionKey: string,
    previewKey: string,
  ): void {
    const result = inspectPausedDraft(
      source,
      this.viewer,
      Number(this.bodyLimit?.value ?? 262144),
      inspectionKey,
    );
    const decoded = source.body !== null && source.contentEncodings.length > 0;
    this.bodyFacts = [
      source.contentType ?? "Unknown content type",
      decoded ? `Originally encoded with ${source.contentEncodings.join(", ")}` : "",
    ]
      .filter(Boolean)
      .join(" · ");
    const bodySizeSource = result.declared ? "declared" : decoded ? "decoded draft" : "draft";
    this.bodySummary =
      result.total == null ? "" : `${formatBytes(result.total)} · ${bodySizeSource}`;
    const label = result.bytes
      ? "Hex"
      : result.source?.formatted && !result.truncated
        ? "JSON"
        : result.source
          ? "Text"
          : result.total === 0
            ? "No body"
            : "Unavailable";
    this.viewerLabel = (this.viewer === "auto" && label !== "Unavailable" ? "Auto · " : "") + label;
    this.bodyNotice = [
      result.notice,
      result.truncated ? "Preview limited to the displayed portion." : "",
    ]
      .filter(Boolean)
      .join("\n");
    const preview = result.source;
    const hasDraftBody = source.body && !(source.body instanceof Uint8Array);
    if (preview && hasDraftBody) {
      preview.draftKey = [source.key, this.viewer].join(":");
    }
    if (preview && hasDraftBody && !preview.truncated) {
      preview.draftEdit = (text) => {
        const current = this.liveSource;
        if (
          !this.draftBodyEditable ||
          current?.kind !== "draft" ||
          current.bodyKey !== source.bodyKey ||
          this.bodySource !== preview
        ) {
          throw new Error("The draft has changed. Reopen the JSON value to edit it.");
        }
        const body = breakpointJsonBody(current, text, this.draftBodyLimit);
        if (
          !this.$emit("draft-json-change", {
            source: current,
            body,
          } satisfies BreakpointJsonChange)
        ) {
          throw new Error("The paused message is no longer available for editing.");
        }
      };
    }
    this.bodySource = preview ?? null;
    this.hexPreview = result.bytes
      ? { key: previewKey, bytes: result.bytes, offset: 0, truncated: Boolean(result.truncated) }
      : null;
  }
  private retainsPreviewSnapshot(snapshot: StoredBodyMetadata): boolean {
    const current = this.retainedBody();
    return (
      canPreviewRetainedBody(current) &&
      canPreviewRetainedBody(snapshot) &&
      current.exchangeId === snapshot.exchangeId &&
      current.boundary === snapshot.boundary &&
      current.retainedBytes >= snapshot.retainedBytes &&
      (!snapshot.sha256 || !current.sha256 || snapshot.sha256 === current.sha256) &&
      current.mediaType === snapshot.mediaType &&
      current.charset === snapshot.charset &&
      current.contentCodings.join(",") === snapshot.contentCodings.join(",")
    );
  }
  private async waitForSentBodyCopy(
    key: string,
    generation: number,
    refresh: SentPreviewRefresh,
    acceptTrailingSnapshot?: () => boolean,
  ): Promise<boolean> {
    // Background Source updates already preserve their own copy snapshots. Explicit
    // refresh may replace them, so wait for any Copy opened after that refresh began.
    const pagedHexKey = refresh === "background" ? key : undefined;
    let pending = this.sentBodyCopyCompletion(pagedHexKey);
    if (!pending) {
      return (
        refresh === "background" ||
        this.bodyInspectionKey() === this.inspectedBodyKey ||
        !!acceptTrailingSnapshot?.()
      );
    }
    this.sentCopyInteractionGeneration = generation;
    try {
      while (pending) {
        await pending;
        if (generation !== this.generation || !this.isConnected) {
          return false;
        }
        pending = this.sentBodyCopyCompletion(pagedHexKey);
      }
    } finally {
      if (this.sentCopyInteractionGeneration === generation) {
        this.sentCopyInteractionGeneration = undefined;
      }
    }
    if (this.bodyInspectionKey() !== this.inspectedBodyKey) {
      if (refresh === "background") {
        void this.inspectBody(false, refresh);
      }
      // Explicit reads reconcile newer metadata when they complete. The bounded
      // trailing read can still display a prefix when the capture has grown again.
      return !!acceptTrailingSnapshot?.();
    }
    return true;
  }
  private async inspectPagedHex(
    key: string,
    generation: number,
    refresh?: SentPreviewRefresh,
    warning = "",
    acceptTrailingSnapshot?: (snapshot: StoredBodyMetadata) => boolean,
    decoded = false,
  ): Promise<void> {
    const detail = this.retainedDetail();
    if (!detail) {
      return;
    }
    const sessionId = detail.id,
      boundary = this.boundary;
    const page = await readBodyRange(sessionId, boundary, "0", 65536, decoded);
    if (generation !== this.generation || !this.isConnected) {
      return;
    }
    if (
      this.liveSource?.kind === "sent" &&
      refresh &&
      (!(await this.waitForSentBodyCopy(
        key,
        generation,
        refresh,
        () => !!page.bytes.length && !!acceptTrailingSnapshot?.(page.metadata),
      )) ||
        generation !== this.generation ||
        !this.isConnected)
    ) {
      return;
    }
    if (refresh && this.deferSentPlainPreview(refresh)) {
      return;
    }
    this.bodyMetadata = page.metadata;
    this.pagedHex = true;
    this.bodySource = null;
    this.bodyExpansion = null;
    this.imageUrl = "";
    this.bodyCopyLabel = "Body preview";
    this.viewerLabel = (this.viewer === "auto" ? "Auto · " : "") + "Hex";
    this.bodySummary = decoded
      ? formatBytes(Number(page.totalBytes)) + " decoded · paged"
      : formatBytes(page.metadata.retainedBytes) + " retained · original bytes · paged";
    this.hexPreview = {
      key: decoded ? key + "-decoded" : key,
      decodedView: decoded ? "full" : undefined,
      bytes: page.bytes,
      offset: "0",
      truncated: false,
      source: {
        sessionId,
        boundary,
        decoded,
        totalBytes: page.totalBytes,
        readLimit: page.readLimit,
      },
    };
    this.bodyText = "";
    this.setRetainedPreviewDetails(page.metadata, {
      facts: decoded
        ? " · All decoded bytes available, loaded in pages"
        : " · All retained bytes available, loaded in pages · raw bytes",
      notice: warning,
    });
  }
  private setRetainedPreviewDetails(
    body: StoredBodyMetadata,
    details: RetainedPreviewDetails,
  ): void {
    this.retainedPreviewDetails = details;
    this.bodyFacts = this.retentionFacts(body) + details.facts;
    this.bodyNotice = [
      body.availability === "complete" && !this.sentCaptureStatusUnavailable
        ? ""
        : this.retentionReason(body),
      this.jsonLimited ? "" : details.formattedNotice,
      details.notice,
      details.refreshFailed
        ? "The preview could not be updated. Use Refresh preview to try again."
        : details.updateDeferred
          ? "An updated body preview is available. Use Refresh preview to show it."
          : "",
    ]
      .filter(Boolean)
      .join("\n");
  }
  private retentionFacts(body: StoredBodyMetadata): string {
    const prepared = this.preparedComposerRequest && body.boundary === "client-request";
    const bytes = (value: number) =>
      body.availability === "complete" ? formatBytes(value) : value.toLocaleString() + " B";
    return (
      (body.mediaType ?? "Unknown content type") +
      " · " +
      bytes(body.retainedBytes) +
      " retained / " +
      bytes(body.observedBytes) +
      (prepared ? " prepared" : " observed") +
      (!prepared && body.contentCodings.length && body.wireBodyBytes != null
        ? " · " +
          body.wireBodyBytes.toLocaleString() +
          " wire body bytes (" +
          body.contentCodings.join(", ") +
          ", excludes framing/TLS)"
        : "") +
      " · " +
      this.retentionStatus(body) +
      (body.reason ? " · " + body.reason : "")
    );
  }
  private captureEndedWithoutFinalSize(body: StoredBodyMetadata): boolean {
    const state = this.retainedDetail()?.terminalState;
    return (
      body.availability === "capturing" &&
      body.wireBodyBytes == null &&
      !!state &&
      state !== "active"
    );
  }

  private retentionStatus(body: StoredBodyMetadata): string {
    if (this.sentCaptureStatusUnavailable) {
      return "capture status unavailable";
    }
    if (body.availability === "capturing" && body.wireBodyBytes != null) {
      return "captured";
    }
    return this.captureEndedWithoutFinalSize(body) ? "final size unavailable" : body.availability;
  }

  private retentionReason(body: StoredBodyMetadata): string {
    if (this.sentCaptureStatusUnavailable) {
      return "The latest capture status is unavailable. Use Refresh preview to check again.";
    }
    if (body.availability === "capturing" && body.wireBodyBytes != null) {
      return body.wireBodyBytes === 0
        ? "This " + this.side + " has no body."
        : "Body capture finished.";
    }
    if (this.captureEndedWithoutFinalSize(body)) {
      return "The final body size is unavailable.";
    }
    const reasons: Record<string, string> = {
      complete: "The complete body was retained.",
      capturing: "The body is still being captured; its final size is not yet known.",
      truncated: "Only part of the body was retained because a capture limit was reached.",
      lost: "The capture is incomplete because delivery or storage was interrupted.",
      evicted: "The body was removed to make room in the circular response cache.",
      disabled: "Body retention was disabled for this exchange.",
      "quota-omitted": "The body was omitted because the response cache was full.",
    };
    return (
      (reasons[body.availability] ?? "Body capture status: " + body.availability + ".") +
      (body.reason ? " Reason: " + body.reason + "." : "")
    );
  }
  async copyHeaders(): Promise<void> {
    if (this.liveSource) {
      const head = this.liveSource.head;
      if (head) {
        try {
          await this.copy(boundedCopy(copyPausedHeaders(head)), "Message headers copied.");
        } catch (error: unknown) {
          this.$emit("diagnostic", "Headers could not be copied. " + describeError(error));
        }
      }
      return;
    }
    if (!this.detail) {
      return;
    }
    try {
      const text = await invoke<string>("copy_message_headers", {
        id: this.detail.id,
        boundary: this.boundary,
      });
      await this.copy(text, "Complete message headers copied.");
    } catch (error: unknown) {
      this.$emit("diagnostic", "Headers could not be copied: " + describeError(error));
    }
  }
  async copyUrl(): Promise<void> {
    if (this.liveSource) {
      if (this.liveSource.url) {
        await this.copy(this.liveSource.url, "Request URL copied.");
      }
      return;
    }
    if (!this.detail) {
      return;
    }
    try {
      const text = await invoke<string>("copy_message_url", {
        id: this.detail.id,
        boundary: this.boundary,
      });
      await this.copy(text, "Complete request URL copied.");
    } catch (error: unknown) {
      this.$emit("diagnostic", "URL could not be copied: " + describeError(error));
    }
  }
  async saveBody(): Promise<void> {
    if (
      this.saving ||
      !this.detail ||
      this.bodyMetadata?.availability !== "complete" ||
      !this.bodyMetadata.retainedBytes
    ) {
      return;
    }
    this.saving = true;
    try {
      const result = await invoke<{ fileName: string; bytes: number } | null>(
        "save_response_body",
        { sessionId: this.detail.id, boundary: this.boundary },
      );
      if (result) {
        this.$emit(
          "diagnostic",
          "Saved " + result.fileName + " (" + formatBytes(result.bytes) + ").",
        );
      }
    } catch (error: unknown) {
      this.$emit("notice", {
        title: "Response save failed",
        message: describeError(error),
        actionLabel: null,
        action: null,
      });
    } finally {
      this.saving = false;
    }
  }
  private async copy(text: string, message: string): Promise<void> {
    try {
      await navigator.clipboard.writeText(text);
      this.$emit("diagnostic", message);
    } catch {
      this.$emit("diagnostic", "Select the text and use Copy.");
    }
  }
  disconnectedCallback(): void {
    this.cancelJsonRead();
    this.choiceGeneration++;
    this.choiceVisible = false;
    this.choiceObserver?.disconnect();
    this.choiceObserver = null;
    this.unwatchChoices();
    this.headerGeneration++;
    this.generation++;
    this.sentCaptureRead = null;
    this.sentBodyCopy?.release();
    window.clearTimeout(this.sentCaptureTimer);
    window.clearTimeout(this.sentPreviewRetryTimer);
    this.inspectedBodyKey = null;
    super.disconnectedCallback();
  }
}
MessageInspector.define("message-inspector");
