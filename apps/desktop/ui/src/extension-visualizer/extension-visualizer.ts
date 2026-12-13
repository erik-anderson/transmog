import { WebUIElement, attr, observable } from "@microsoft/webui-framework";
import { invoke } from "@tauri-apps/api/core";
import type { UnlistenFn } from "@tauri-apps/api/event";
import { listenInWindow } from "../native-events.js";
import { describeError } from "../utilities.js";
import "../script-diagnostics/script-diagnostics.js";
import type { DebugSessionInfo } from "../debugger-workspace/models.js";
import { errorEvidence, type DeveloperEvidence } from "../script-diagnostics/models.js";
import { decodeBytes } from "../hex-viewer/hex-formats.js";
import type { HexPreview } from "../hex-viewer/hex-viewer.js";
import { ReloadObserver } from "./reload.js";
import {
  copyGesture,
  fieldCopyActions,
  nameCopyAction,
  requestCopy,
  CopyError,
  copyTree,
  type CopyTreeNode,
} from "../inspection-copy.js";
import { selectedConverterText } from "../converter-selection.js";
import { hasCopyValue, nodeCopyValue, visualizerCopyTree } from "./copy.js";
import {
  DOCUMENT_NODE,
  documentNode,
  formatText,
  nodeAncestors,
  nodeIndex,
  sourceDescription,
  tablePage,
  treeRows,
  TREE_ROW_HEIGHT,
  treeWindow,
  valueText,
  type LiveStatus,
  type LiveUpdate,
  type Presentation,
  type Span,
  type TreeRow,
  type VisualizerChoice,
  type VisualizerNode,
  type VisualizerSelection,
  type VisualizerView,
  type StructuredSnapshot,
} from "./models.js";

let nextGeneration = 0n,
  nextRenderer = 0;
const next = (): string => (++nextGeneration).toString();
const paneSplits = new Map<string, { vertical: number; horizontal: number }>();
export class ExtensionVisualizer extends WebUIElement {
  @attr slot = "visualizer";
  @attr({ mode: "boolean" }) active = false;
  @attr({ mode: "boolean" }) automatic = false;
  @observable selection: VisualizerSelection | null = null;
  @observable choice: VisualizerChoice | null = null;
  /** A host-produced snapshot reuses presentation without starting an extension. */
  @observable snapshot: StructuredSnapshot | null = null;
  @observable visualizerBusy = false;
  @observable visualizerReloading = false;
  @observable visualizerReloadNotice = "";
  @observable visualizerPaused = false;
  @observable visualizerLiveSupported = false;
  @observable visualizerLiveAvailable = false;
  @observable visualizerLive = false;
  @observable visualizerLiveWarning = "";
  @observable visualizerFrozen = false;
  @observable visualizerError = "";
  @observable developerDetails: DeveloperEvidence[] = [];
  @observable debugInfo: DebugSessionInfo | null = null;
  @observable debugPolicy = "uncaught";
  private debuggerListeners: UnlistenFn[] = [];
  private readonly debugSessions = new Set<string>();
  debugOptions?: HTMLDetailsElement;
  debugOptionsSummary?: HTMLElement;
  showDebuggerOptions(): void {
    if (this.debugOptions) {
      this.debugOptions.open = true;
      this.debugOptions.scrollIntoView({ block: "nearest" });
      this.debugOptions.querySelector("summary")?.focus();
    }
  }
  private lastGoodDetails: DeveloperEvidence | null = null;
  @observable visualizerTitle = "";
  @observable visualizerStatus = "";
  @observable visualizerSummary = "";
  @observable visualizerRows: (TreeRow & { top: string })[] = [];
  @observable visualizerCanvasHeight = "0px";
  @observable visualizerActiveRow = "";
  @observable visualizerDetailsOpen = false;
  @observable visualizerSplit = "48";
  @observable visualizerTreeShare = "48%";
  @observable visualizerOrientation = "vertical";
  @observable visualizerInitialSplit = "48";
  @observable visualizerSelectedName = "";
  @observable visualizerValue = "";
  @observable visualizerFormat = "";
  @observable visualizerMode: Presentation = "tree";
  @observable visualizerSpans: Array<Span & { id: string; label: string }> = [];
  @observable visualizerDiagnostics: Array<{
    code: string;
    message: string;
    nodeId: string | null;
  }> = [];
  @observable visualizerDiagnosticStatus = "";
  @observable visualizerTable: ReturnType<typeof tablePage> = {
    columns: [],
    rows: [],
    text: "",
    previous: false,
    next: false,
    limited: false,
  };
  @observable visualizerSources: Array<{ id: string; name: string; description: string }> = [];
  @observable visualizerSource = "";
  @observable visualizerSourceText = "";
  @observable visualizerHex: HexPreview | null = null;
  treeViewport!: HTMLDivElement;
  detailsViewport!: HTMLElement;
  aboutButton!: HTMLButtonElement;
  aboutPanel!: HTMLElement;
  liveControl?: HTMLInputElement;
  private view: VisualizerView | null = null;
  private root: VisualizerNode | null = null;
  private nodes = new Map<string, VisualizerNode>();
  private expanded = new Set<string>([DOCUMENT_NODE]);
  private selected = DOCUMENT_NODE;
  private allRows: TreeRow[] = [];
  private tableOffset = 0;
  private revision = 0;
  private pending: { slot: string; generation: string; pageId: string } | null = null;
  private signature = "";
  private acceptedSnapshot: StructuredSnapshot | null = null;
  private inViewport = false;
  private suspended = false;
  private paused = false;
  private queued = false;
  private observer: IntersectionObserver | null = null;
  private resize: ResizeObserver | null = null;
  private listeners: UnlistenFn[] = [];
  private listenerRevision = 0;
  private liveTimer: ReturnType<typeof setTimeout> | null = null;
  private livePoll: Promise<void> | null = null;
  private retryLive = false;
  private liveWanted = false;
  private checkActivityAfterReload = false;
  private readonly reloadObserver = new ReloadObserver({
    state: () =>
      this.visible && this.view?.instance.development
        ? { revision: this.revision, handle: this.view.handle, busy: this.visualizerBusy }
        : null,
    replace: () => this.reload(),
    notice: (message) => {
      this.visualizerReloadNotice = message;
    },
  });
  private readonly rendererId = "visualizer-" + nextRenderer++;
  readonly visualizerAboutId = this.rendererId + "-about";
  private readonly visibility = (): void => {
    if (!document.hidden) {
      this.suspended = false;
    }
    this.schedule();
  };
  activeChanged(): void {
    this.schedule();
  }
  automaticChanged(): void {
    this.paused = false;
    this.schedule();
  }
  selectionChanged(): void {
    this.schedule();
  }
  choiceChanged(previous: VisualizerChoice | null | undefined): void {
    if (previous?.key !== this.choice?.key) {
      this.paused = false;
      this.debugPolicy = "uncaught";
    }
    this.schedule();
  }
  snapshotChanged(): void {
    this.schedule();
  }
  slotChanged(): void {
    this.updateLayout();
    this.schedule();
  }
  protected hydratedCallback(): void {
    void this.watchDebugger();
    this.observer = new IntersectionObserver((entries) => {
      this.inViewport = entries.some((entry) => entry.isIntersecting);
      this.schedule();
    });
    this.observer.observe(this);
    this.resize = new ResizeObserver(() => {
      this.updateLayout();
      this.windowRows();
    });
    this.resize.observe(this);
    this.resize.observe(this.treeViewport);
    this.updateLayout();
    document.addEventListener("visibilitychange", this.visibility);
    this.schedule();
  }
  private updateLayout(): void {
    if (!this.isConnected) {
      return;
    }
    const orientation = this.clientWidth <= 500 ? "horizontal" : "vertical";
    const splits = paneSplits.get(this.slot);
    const value = splits?.[orientation] ?? (orientation === "vertical" ? 48 : 40);
    this.visualizerOrientation = orientation;
    this.visualizerInitialSplit = orientation === "vertical" ? "48" : "40";
    this.visualizerSplit = String(value);
    this.visualizerTreeShare = value + "%";
  }
  resizeStructure(event: CustomEvent<{ value: number; committed: boolean }>): void {
    event.stopPropagation();
    const splits = paneSplits.get(this.slot) ?? { vertical: 48, horizontal: 40 };
    const value = Math.max(15, Math.min(85, event.detail.value));
    if (this.visualizerOrientation === "vertical") {
      splits.vertical = value;
    } else {
      splits.horizontal = value;
    }
    // Host panes have stable identities. Bound preferences for transient/test panes too.
    if (!paneSplits.has(this.slot) && paneSplits.size >= 32) {
      paneSplits.delete(paneSplits.keys().next().value!);
    }
    paneSplits.set(this.slot, splits);
    this.visualizerSplit = String(value);
    this.visualizerTreeShare = value + "%";
    this.windowRows();
  }
  private schedule(): void {
    if (this.queued) {
      return;
    }
    this.queued = true;
    queueMicrotask(() => {
      this.queued = false;
      this.reconcile();
    });
  }
  private get visible(): boolean {
    return (
      this.isConnected && this.active && this.inViewport && !document.hidden && !this.suspended
    );
  }
  private reconcile(): void {
    if (this.snapshot) {
      const signature = this.visible ? "native:" + this.snapshot.id : "";
      if (signature !== this.signature) {
        this.stop();
        this.signature = signature;
      }
      if (signature && this.acceptedSnapshot !== this.snapshot) {
        this.acceptSnapshot(this.snapshot);
      }
      return;
    }
    const selection = this.selection,
      choice = this.choice;
    const signature =
      this.visible && selection && choice
        ? JSON.stringify([
            this.slot,
            selection.sessionId,
            selection.boundary,
            selection.surface,
            choice.extensionId,
            choice.visualizerId,
            this.automatic,
          ])
        : "";
    if (signature === this.signature) {
      return;
    }
    if (!signature) {
      const wasOpen = !!this.signature;
      this.stop();
      if (wasOpen) {
        this.pause();
      }
      return;
    }
    if (this.paused && !this.automatic) {
      return;
    }
    this.stop();
    this.signature = signature;
    if (signature) {
      void this.start();
    }
  }
  private watch(): void {
    const revision = ++this.listenerRevision;
    const add = (event: string, handler: (event: { payload: unknown }) => void): void => {
      void listenInWindow(event, handler)
        .then((unlisten) => {
          if (revision === this.listenerRevision && this.visible) {
            this.listeners.push(unlisten);
          } else {
            void Promise.resolve(unlisten()).catch(() => undefined);
          }
        })
        .catch(() => {
          if (revision === this.listenerRevision) {
            this.fail("Visualizer updates could not be observed. Retry to reopen it.");
          }
        });
    };
    add("visualizers-suspended", () => {
      this.suspended = true;
      this.stop();
      this.pause();
    });
    add("extensions-changed", () => this.extensionsChanged(revision));
    add("extension-reload-requested", (event) => {
      if (event.payload === this.choice?.extensionId) {
        this.reloadObserver.checkSoon();
      }
    });
  }
  private extensionsChanged(revision: number): void {
    if (this.visualizerReloading) {
      this.checkActivityAfterReload = true;
      return;
    }
    const handle = this.view?.handle;
    if (!handle) {
      return;
    }
    void invoke<boolean>("visualizer_active", { handle })
      .then((active) => {
        if (this.visualizerReloading) {
          this.checkActivityAfterReload = true;
          return;
        }
        if (
          revision !== this.listenerRevision ||
          handle.instanceId !== this.view?.handle.instanceId
        ) {
          return;
        }
        if (!active) {
          this.fail(
            "This extension changed or was disabled. Choose an available viewer to continue.",
          );
        } else {
          this.reloadObserver.checkSoon();
        }
      })
      .catch(() => {
        if (this.visualizerReloading) {
          this.checkActivityAfterReload = true;
          return;
        }
        if (
          revision === this.listenerRevision &&
          handle.instanceId === this.view?.handle.instanceId
        ) {
          this.fail("The visualizer is no longer available.");
        }
      });
  }
  private unwatch(): void {
    this.listenerRevision++;
    for (const unlisten of this.listeners) {
      void Promise.resolve(unlisten()).catch(() => undefined);
    }
    this.listeners = [];
  }
  private stop(preserveResult = false): void {
    if (this.debugInfo) {
      this.debugInfo = null;
    }
    this.revision++;
    const pending = this.pending;
    this.pending = null;
    this.signature = "";
    this.unwatch();
    this.stopPolling();
    this.retryLive = false;
    this.liveWanted = false;
    this.reloadObserver.stop();
    this.visualizerReloading = false;
    this.checkActivityAfterReload = false;
    if (pending) {
      void invoke("deactivate_visualizer", pending).catch(() => undefined);
    }
    if (preserveResult) {
      this.view = null;
      this.visualizerHex = null;
      this.visualizerFrozen = true;
      this.visualizerLive = false;
      this.visualizerBusy = false;
    } else {
      this.clear();
    }
  }
  private clear(): void {
    this.acceptedSnapshot = null;
    this.developerDetails = [];
    this.lastGoodDetails = null;
    this.view = null;
    this.root = null;
    this.nodes.clear();
    this.allRows = [];
    this.visualizerRows = [];
    this.visualizerReloadNotice = "";
    this.visualizerDiagnosticStatus = "";
    this.visualizerBusy = false;
    this.visualizerPaused = false;
    this.visualizerTitle = "";
    this.visualizerStatus = "";
    this.visualizerSummary = "";
    this.visualizerError = "";
    this.visualizerLiveSupported = false;
    this.visualizerLiveAvailable = false;
    this.visualizerLive = false;
    this.visualizerLiveWarning = "";
    this.visualizerFrozen = false;
    this.visualizerDetailsOpen = false;
    this.visualizerSelectedName = "";
    this.visualizerValue = "";
    this.visualizerFormat = "";
    this.visualizerSpans = [];
    this.visualizerDiagnostics = [];
    this.visualizerSources = [];
    this.visualizerSource = "";
    this.visualizerSourceText = "";
    this.visualizerHex = null;
    this.visualizerCanvasHeight = "0px";
    this.visualizerActiveRow = "";
    this.visualizerTable = {
      columns: [],
      rows: [],
      text: "",
      previous: false,
      next: false,
      limited: false,
    };
    this.expanded = new Set([DOCUMENT_NODE]);
    this.selected = DOCUMENT_NODE;
    this.tableOffset = 0;
  }
  private fail(message: string, error?: unknown): void {
    const signature = this.signature;
    const previous = this.lastGoodDetails;
    this.stop(Boolean(this.root));
    this.signature = signature;
    this.visualizerError = message;
    this.developerDetails = [
      ...(previous ? [previous] : []),
      errorEvidence(error, "Failed visualizer operation"),
    ];
  }
  private pause(): void {
    this.paused = true;
    this.visualizerPaused = true;
    this.visualizerError =
      "Visualizer paused. Open it again to continue with available retained evidence.";
  }
  private async start(live = false, debug = false): Promise<void> {
    const selection = this.selection,
      choice = this.choice;
    if (!selection || !choice) {
      return;
    }
    const revision = ++this.revision,
      slot = this.slot,
      generation = next(),
      automatic = debug ? false : this.automatic;
    this.visualizerBusy = true;
    this.liveWanted = live;
    this.visualizerLive = live;
    this.watch();
    try {
      const pageId = await invoke<string>("visualizer_page");
      if (revision !== this.revision || !this.visible) {
        return;
      }
      this.pending = { slot, generation, pageId };
      const activation = {
        ...this.pending,
        selection,
        extensionId: choice.extensionId,
        visualizerId: choice.visualizerId,
        live,
        automatic,
      };
      let view: VisualizerView;
      if (debug) {
        const configuration = this.debugConfiguration();
        const info = await invoke<DebugSessionInfo>("debug_visualizer", {
          request: { activation: { ...activation, automatic: false }, configuration },
        });
        if (revision !== this.revision || !this.visible) {
          return;
        }
        this.debugPolicy = configuration.exceptions;
        this.rememberDebug(info);
        view = await invoke<VisualizerView>("await_debug_visualizer", { session: info.session });
      } else {
        view = await invoke<VisualizerView>("activate_visualizer", { request: activation });
      }
      if (revision !== this.revision || !this.visible) {
        void invoke("deactivate_visualizer", { slot, generation, pageId }).catch(() => undefined);
        return;
      }
      if (automatic && view.document.status !== "complete") {
        throw new Error("Auto visualization requires a complete parse");
      }
      await this.accept(view);
    } catch (error: unknown) {
      if (revision === this.revision) {
        if (automatic && !live) {
          this.stop();
          this.$emit("automatic-rejected", { selection, key: choice.key });
        } else if (live && this.root) {
          this.failLive(describeError(error), error);
        } else {
          this.fail(describeError(error), error);
        }
      }
    } finally {
      if (revision === this.revision) {
        this.visualizerBusy = false;
        this.scheduleLive(revision);
        this.reloadObserver.checkSoon();
      }
    }
  }
  private debugConfiguration(): { exceptions: string; breakpoints: never[] } {
    return { exceptions: this.debugPolicy, breakpoints: [] };
  }
  private rememberDebug(info: DebugSessionInfo): void {
    this.debugInfo = info;
    this.debugSessions.add(info.session);
    if (this.debugSessions.size > 16) {
      this.debugSessions.delete(this.debugSessions.values().next().value!);
    }
  }
  async showDebugger(): Promise<void> {
    try {
      await invoke("open_debugger");
    } catch (error) {
      this.visualizerError = describeError(error);
    }
  }
  private async watchDebugger(): Promise<void> {
    for (const name of ["debugger-restart", "debugger-stopped"]) {
      const unlisten = await listenInWindow<{
        session: string;
        instance: string | null;
        binding?: [string, string, string] | null;
        exceptions: string;
      }>(name, (event) => {
        if (
          !this.visible ||
          !(
            this.debugSessions.has(event.payload.session) ||
            (event.payload.binding &&
              this.pending?.slot === event.payload.binding[0] &&
              this.pending.generation === event.payload.binding[1] &&
              this.pending.pageId === event.payload.binding[2]) ||
            (event.payload.instance && this.view?.instance.id === event.payload.instance)
          )
        ) {
          return;
        }
        if (name === "debugger-restart") {
          this.debugPolicy = event.payload.exceptions;
          void this.restartDebug();
        } else if (this.view) {
          this.visualizerFrozen = true;
          this.visualizerPaused = true;
          this.visualizerError = "Debugger stopped. Open the visualizer to start a fresh instance.";
          this.stopPolling();
        }
      });
      if (!this.isConnected) {
        unlisten();
        return;
      }
      this.debuggerListeners.push(unlisten);
    }
  }
  async restartDebug(): Promise<void> {
    // The previous start may still be awaiting a paused initializer. Its late
    // completion must not replace the fresh instance or clear its busy state.
    ++this.revision;
    this.pending = null;
    this.visualizerBusy = false;
    this.debugInfo = null;
    await this.debugFresh();
  }
  async debugFresh(): Promise<void> {
    if (this.visualizerBusy) {
      return;
    }
    await this.start(false, true);
  }
  async debugExisting(): Promise<void> {
    if (this.visualizerBusy || !this.view) {
      return;
    }
    const revision = this.revision;
    try {
      const configuration = this.debugConfiguration();
      const info = await invoke<DebugSessionInfo>("attach_visualizer_debugger", {
        handle: this.view.handle,
        configuration,
      });
      if (revision !== this.revision || !this.visible) {
        return;
      }
      this.debugPolicy = configuration.exceptions;
      this.rememberDebug(info);
    } catch (error: unknown) {
      this.visualizerError = describeError(error);
    }
  }
  private async reload(): Promise<void> {
    const previous = this.view;
    if (!previous?.instance.development || !this.visible || this.visualizerBusy) {
      return;
    }
    const revision = ++this.revision,
      generation = next(),
      handle = previous.handle;
    const pending = { slot: handle.slot, pageId: handle.pageId, generation };
    this.pending = pending;
    this.visualizerBusy = true;
    this.visualizerReloading = true;
    this.visualizerReloadNotice = "";
    this.stopPolling();
    try {
      await this.livePoll;
      if (revision !== this.revision || !this.visible) {
        return;
      }
      const view = await invoke<VisualizerView>("reload_visualizer", {
        request: { handle, generation },
      });
      if (revision !== this.revision || !this.visible) {
        void invoke("deactivate_visualizer", pending).catch(() => undefined);
        return;
      }
      const stoppedLive = this.liveWanted && !view.live.enabled;
      if (stoppedLive) {
        this.liveWanted = false;
      }
      await this.accept(view);
      if (stoppedLive) {
        this.visualizerReloadNotice = "Reloaded. Live updates are off for this view.";
      }
    } catch (error: unknown) {
      if (revision === this.revision) {
        this.developerDetails = [
          ...(this.lastGoodDetails ? [this.lastGoodDetails] : []),
          errorEvidence(error, "Failed replacement revision"),
        ];
        this.visualizerReloadNotice =
          "Reload failed: " +
          describeError(error) +
          " Showing the previous result. Retry in Settings → Extensions.";
      }
    } finally {
      if (revision === this.revision) {
        this.visualizerBusy = false;
        this.visualizerReloading = false;
        this.scheduleLive(revision);
        if (this.checkActivityAfterReload) {
          this.checkActivityAfterReload = false;
          this.extensionsChanged(this.listenerRevision);
        }
      }
    }
  }
  retry(): void {
    const live = this.retryLive;
    this.suspended = false;
    this.paused = false;
    if (live && this.visible) {
      this.reopenLive();
      return;
    }
    this.stop();
    this.schedule();
  }
  private stopPolling(): void {
    if (this.liveTimer !== null) {
      clearTimeout(this.liveTimer);
    }
    this.liveTimer = null;
  }
  private liveStatus(status: LiveStatus): void {
    if (this.view) {
      this.view.live = status;
    }
    if (status.missedHints !== "0" && this.view?.document.status === "complete") {
      this.view.document.status = "partial";
      this.visualizerStatus = "partial";
    }
    const supported =
      !!this.view?.instance.declaration.liveUpdates &&
      status.available &&
      this.view.document.updates !== "final";
    if (!supported && this.liveControl?.matches(":focus")) {
      this.treeViewport.focus({ preventScroll: true });
    }
    this.visualizerLiveSupported = supported;
    if (!this.visualizerLiveSupported) {
      this.liveWanted = false;
      this.stopPolling();
    }
    this.visualizerLiveAvailable = status.available;
    this.visualizerLive = status.enabled && this.liveWanted;
    this.visualizerLiveWarning =
      status.missedHints !== "0"
        ? "Some updates may be missing. Reopen the visualizer to rebuild context."
        : "";
  }
  private failLive(message: string, error?: unknown): void {
    const signature = this.signature;
    this.stop(true);
    this.signature = signature;
    this.retryLive = true;
    this.visualizerError = message;
    this.developerDetails = [
      ...(this.lastGoodDetails ? [this.lastGoodDetails] : []),
      errorEvidence(error, "Failed live visualizer operation"),
    ];
  }
  reopenLive(): void {
    if (!this.visible || this.visualizerBusy) {
      return;
    }
    const signature = this.signature;
    this.stop(true);
    this.signature = signature;
    this.visualizerError = "";
    this.visualizerLiveWarning = "";
    this.retryLive = true;
    void this.start(true);
  }
  async setLive(event: Event): Promise<void> {
    const eventTarget = event?.currentTarget;
    const target = eventTarget as HTMLInputElement;
    if (!this.view || !this.visualizerLiveAvailable || this.visualizerBusy) {
      target.checked = this.visualizerLive;
      return;
    }
    if (target.checked) {
      this.reopenLive();
      return;
    }
    this.stopPolling();
    this.liveWanted = false;
    this.visualizerLive = false;
    this.retryLive = false;
    const revision = this.revision,
      handle = this.view.handle;
    try {
      await this.livePoll;
      if (revision !== this.revision || !this.visible) {
        return;
      }
      const status = await invoke<LiveStatus>("stop_visualizer_live", { handle });
      if (revision === this.revision && this.visible) {
        this.liveStatus(status);
      }
    } catch (error: unknown) {
      if (revision === this.revision) {
        this.failLive(describeError(error), error);
      }
    }
  }
  private scheduleLive(revision: number): void {
    if (revision !== this.revision || !this.visible || !this.visualizerLive) {
      return;
    }
    this.stopPolling();
    this.liveTimer = setTimeout(() => {
      this.liveTimer = null;
      if (revision !== this.revision || !this.visible || !this.visualizerLive) {
        return;
      }
      if (this.visualizerBusy) {
        this.scheduleLive(revision);
        return;
      }
      const poll = this.pollLive(revision);
      this.livePoll = poll;
      void poll.finally(() => {
        if (this.livePoll === poll) {
          this.livePoll = null;
        }
        this.scheduleLive(revision);
      });
    }, 250);
  }
  private async pollLive(revision: number): Promise<void> {
    const handle = this.view?.handle;
    if (!handle) {
      return;
    }
    try {
      const result = await invoke<LiveUpdate>("poll_visualizer_live", { handle });
      if (revision !== this.revision || !this.visible) {
        return;
      }
      if (result.view) {
        await this.accept(result.view);
      } else {
        this.liveStatus(result.status);
      }
    } catch (error: unknown) {
      if (revision === this.revision) {
        this.failLive(describeError(error), error);
      }
    }
  }
  private async accept(view: VisualizerView): Promise<void> {
    this.lastGoodDetails = {
      label: `${view.instance.extensionId} · ${view.instance.visualizerId} · ${view.instance.digest}`,
      logs: view.logs,
      logRunsOmitted: view.logRunsOmitted,
    };
    this.developerDetails = [this.lastGoodDetails];
    const preserveMode = !!this.root;
    const previousIndex = this.allRows.findIndex((row) => row.selected);
    const previousTop = previousIndex * TREE_ROW_HEIGHT;
    const previousWindow = this.treeWindow();
    const selectedWasVisible =
      previousIndex >= 0 &&
      previousTop + TREE_ROW_HEIGHT > previousWindow.top &&
      previousTop < previousWindow.top + this.treeViewport.clientHeight;
    const previous = this.view,
      hex = this.visualizerHex;
    const retainHex =
      !!hex &&
      previous?.handle.instanceId === view.handle.instanceId &&
      (view.sources.some(
        (source) =>
          source.id === this.visualizerSource &&
          previous.sources.some(
            (old) =>
              old.id === source.id &&
              old.length === source.length &&
              old.availability === source.availability &&
              old.name === source.name,
          ),
      ) ||
        view.document.sources.some(
          (source) =>
            source.id === this.visualizerSource &&
            previous.document.sources.some(
              (old) =>
                old.id === source.id &&
                old.bytesBase64 === source.bytesBase64 &&
                old.name === source.name &&
                old.transform === source.transform &&
                old.exactMapping === source.exactMapping &&
                JSON.stringify(old.parents) === JSON.stringify(source.parents),
            ),
        ));
    this.view = view;
    this.root = documentNode(view.document);
    this.nodes = nodeIndex(this.root);
    this.expanded = new Set(
      [...this.expanded].filter((id) => {
        const node = this.nodes.get(id);
        return node && (!node.childrenToken || node.children.length > 0);
      }),
    );
    const retained = preserveMode && this.nodes.has(this.selected);
    if (!retained) {
      if (this.detailsViewport.matches(":focus-within")) {
        this.closeDetails();
      } else {
        this.visualizerDetailsOpen = false;
      }
      this.treeViewport.scrollTop = 0;
      this.selected = DOCUMENT_NODE;
      this.tableOffset = 0;
    }
    this.visualizerFrozen = false;
    this.liveStatus(view.live);
    this.visualizerTitle = view.document.title;
    this.visualizerStatus = view.document.status;
    this.visualizerSummary = view.document.summary ?? "";
    this.visualizerDiagnostics = view.document.diagnostics;
    this.visualizerDiagnosticStatus = "";
    this.visualizerSources = [
      ...view.sources.map((source) => ({
        id: source.id,
        name: source.name,
        description: sourceDescription(source),
      })),
      ...view.document.sources.map((source) => ({
        id: source.id,
        name: source.name,
        description: `Derived · ${source.transform} · ${source.exactMapping ? "exact parent mapping" : "enclosing parent regions only"}`,
      })),
    ];
    this.updateRows(retained);
    this.describeNode(retained, retained && retainHex);
    if (
      retained &&
      selectedWasVisible &&
      this.allRows.findIndex((row) => row.selected) !== previousIndex
    ) {
      await this.scrollSelectedRow();
    }
  }
  private acceptSnapshot(snapshot: StructuredSnapshot): void {
    this.acceptedSnapshot = snapshot;
    const document = snapshot.document;
    this.root = documentNode(document);
    this.nodes = nodeIndex(this.root);
    if (!this.nodes.has(this.selected)) {
      this.selected = DOCUMENT_NODE;
    }
    this.visualizerTitle = document.title;
    this.visualizerStatus = document.status;
    this.visualizerSummary = document.summary ?? "";
    this.visualizerDiagnostics = document.diagnostics;
    this.updateRows();
    this.describeNode();
  }
  private updateRows(revealSelection = false): void {
    const previous = this.treeWindow();
    this.allRows = this.root
      ? treeRows(
          this.root,
          this.expanded,
          this.selected,
          this.rendererId,
          this.snapshot?.nodePresentation,
        )
      : [];
    if (revealSelection && this.root && !this.allRows.some((row) => row.selected)) {
      for (const ancestor of nodeAncestors(this.root, this.selected)) {
        this.expanded.add(ancestor);
      }
      this.allRows = treeRows(
        this.root,
        this.expanded,
        this.selected,
        this.rendererId,
        this.snapshot?.nodePresentation,
      );
    }
    // A branch changes the number of logical rows per scrollbar pixel.
    // Keep the same logical offset through expansion and collapse.
    const { scale } = this.treeWindow();
    if (this.treeViewport && previous.scale !== scale) {
      this.treeViewport.scrollTop = previous.top / scale;
    }
    this.windowRows();
  }
  private treeWindow() {
    return treeWindow(
      this.allRows.length,
      this.treeViewport?.clientHeight ?? 260,
      this.treeViewport?.scrollTop ?? 0,
    );
  }
  windowRows(): void {
    const { canvas, first, count, shift } = this.treeWindow();
    this.visualizerCanvasHeight = canvas + "px";
    this.visualizerRows = this.allRows.slice(first, first + count).map((row, index) => ({
      ...row,
      top: (first + index) * TREE_ROW_HEIGHT - shift + "px",
    }));
    this.visualizerActiveRow =
      this.visualizerRows.find((row) => row.id === this.selected)?.domId ?? "";
  }
  async selectNode(id: string, openDetails = true): Promise<void> {
    if (!this.nodes.has(id)) {
      return;
    }
    this.visualizerDetailsOpen = openDetails;
    this.selected = id;
    this.tableOffset = 0;
    const target = this.allRows.find((row) => row.id === id);
    if (target) {
      // Moving the selection does not change the structure of an expanded tree.
      const previous = this.allRows.find((row) => row.selected);
      if (previous) {
        previous.selected = false;
      }
      target.selected = true;
      this.windowRows();
    } else {
      this.updateRows(true);
    }
    this.describeNode(this.visualizerMode === "hex");
    await this.scrollSelectedRow();
  }
  private async scrollSelectedRow(): Promise<void> {
    const selected = this.selected,
      revision = this.revision,
      view = this.view,
      snapshot = this.snapshot,
      scroll = this.treeViewport.scrollTop;
    if (!selected) {
      return;
    }
    await this.$whenRendered();
    if (
      !this.isConnected ||
      !this.visible ||
      selected !== this.selected ||
      revision !== this.revision ||
      view !== this.view ||
      snapshot !== this.snapshot ||
      scroll !== this.treeViewport.scrollTop
    ) {
      return;
    }
    const index = this.allRows.findIndex((row) => row.id === selected);
    if (index < 0) {
      return;
    }
    const viewport = this.treeWindow();
    const top = index * TREE_ROW_HEIGHT,
      bottom = top + TREE_ROW_HEIGHT;
    if (top < viewport.top) {
      this.treeViewport.scrollTop = Math.floor(top / viewport.scale);
    } else if (bottom > viewport.top + this.treeViewport.clientHeight) {
      this.treeViewport.scrollTop = Math.ceil(
        (bottom - this.treeViewport.clientHeight) / viewport.scale,
      );
    }
    this.windowRows();
  }
  closeDetails(): void {
    this.visualizerDetailsOpen = false;
    this.treeViewport.focus({ preventScroll: true });
  }
  closeAbout(): void {
    this.aboutPanel.hidePopover();
    this.aboutButton.focus({ preventScroll: true });
  }
  async copyDiagnostics(): Promise<void> {
    const revision = this.revision,
      view = this.view;
    const text = this.visualizerDiagnostics
      .map((item) => `${item.code}: ${item.message}`)
      .join("\n\n");
    try {
      await navigator.clipboard.writeText(text);
      if (revision === this.revision && view === this.view && this.visible) {
        this.visualizerDiagnosticStatus = "Diagnostics copied.";
      }
    } catch {
      if (revision === this.revision && view === this.view && this.visible) {
        this.visualizerDiagnosticStatus = "Select the diagnostic text and use Copy.";
      }
    }
  }
  aboutKey(event: KeyboardEvent): void {
    if (event.key !== "Escape") {
      return;
    }
    event.preventDefault();
    event.stopPropagation();
    this.closeAbout();
  }
  detailsKey(event: KeyboardEvent): void {
    if (event.defaultPrevented || event.key !== "Escape" || !this.visualizerDetailsOpen) {
      return;
    }
    event.preventDefault();
    event.stopPropagation();
    this.closeDetails();
  }
  async clickNode(id: string): Promise<void> {
    const revision = this.revision,
      root = this.getRootNode() as Document | ShadowRoot,
      focused = root.activeElement;
    await this.selectNode(id);
    if (
      this.isConnected &&
      this.visible &&
      revision === this.revision &&
      id === this.selected &&
      (root.activeElement === focused ||
        (!focused?.isConnected && (!root.activeElement || root.activeElement === document.body)))
    ) {
      this.treeViewport.focus({ preventScroll: true });
    }
  }
  private describeNode(preserveMode = false, retainHex = false): void {
    const node = this.nodes.get(this.selected);
    if (!node) {
      return;
    }
    const sameSpans =
      JSON.stringify(node.spans) ===
      JSON.stringify(this.visualizerSpans.map(({ id: _id, label: _label, ...span }) => span));
    const display = this.snapshot?.nodePresentation?.(node.id);
    this.visualizerSelectedName = display?.name ?? node.name;
    this.visualizerValue = display?.value ?? valueText(node.value);
    this.visualizerFormat = formatText(node.format);
    if (!preserveMode) {
      this.visualizerMode =
        node.presentation ??
        this.snapshot?.document.presentation ??
        this.view?.document.presentation ??
        "tree";
    }
    this.visualizerSpans = node.spans.map((span, i) => ({
      id: String(i),
      ...span,
      label: `${this.visualizerSources.find((source) => source.id === span.sourceId)?.name ?? span.sourceId} · offset ${span.offset} · ${span.length} bytes`,
    }));
    this.visualizerTable = tablePage(node, this.tableOffset, this.snapshot?.nodePresentation);
    if (retainHex && sameSpans && this.visualizerMode === "hex") {
      return;
    }
    this.visualizerHex = null;
    if (this.visualizerMode === "hex") {
      this.openSpan(node.spans[0]);
    }
    if (this.visualizerMode === "hex" && !node.spans.length) {
      this.visualizerSourceText += " · No source range for this field.";
    }
  }
  async toggleNode(id: string, event?: Event): Promise<void> {
    event?.stopPropagation();
    const node = this.nodes.get(id);
    if (!node) {
      return;
    }
    if (this.visualizerFrozen && node.childrenToken) {
      return;
    }
    if (this.expanded.has(id)) {
      this.expanded.delete(id);
      this.updateRows();
      if (!this.allRows.some((row) => row.id === this.selected)) {
        this.selected = id;
        this.tableOffset = 0;
        this.updateRows();
        this.describeNode(this.visualizerMode === "hex");
      }
      return;
    }
    if (node.childrenToken) {
      if (!this.view || this.visualizerBusy) {
        return;
      }
      const handle = this.view.handle,
        revision = this.revision;
      this.visualizerBusy = true;
      try {
        await this.livePoll;
        if (revision !== this.revision || !this.visible) {
          return;
        }
        const token = this.nodes.get(id)?.childrenToken;
        if (!token) {
          this.expanded.add(id);
          this.updateRows();
          return;
        }
        const view = await invoke<VisualizerView>("expand_visualizer", { handle, token });
        if (revision !== this.revision || !this.visible) {
          return;
        }
        const retainSelection = nodeIndex(documentNode(view.document)).has(this.selected);
        const detailsOpen = this.visualizerDetailsOpen;
        this.expanded.add(id);
        await this.accept(view);
        if (!retainSelection) {
          // Paged producers can unload the previous selection. Keep the user's
          // explicit expansion target visible instead of jumping to the root.
          await this.selectNode(id, detailsOpen);
        }
      } catch (error: unknown) {
        if (revision === this.revision) {
          this.fail(describeError(error), error);
        }
      } finally {
        if (revision === this.revision) {
          this.visualizerBusy = false;
        }
      }
    } else {
      this.expanded.add(id);
      this.updateRows();
    }
  }
  async treeKey(event: KeyboardEvent): Promise<void> {
    if (copyGesture(event)) {
      this.copyNode(this.selected, event);
      return;
    }
    const index = this.allRows.findIndex((row) => row.id === this.selected),
      row = this.allRows[index];
    if (!row) {
      return;
    }
    let target: number;
    switch (event.key) {
      case "Escape":
        this.detailsKey(event);
        return;
      case "ArrowDown":
        target = Math.min(index + 1, this.allRows.length - 1);
        break;
      case "ArrowUp":
        target = Math.max(0, index - 1);
        break;
      case "Home":
        target = 0;
        break;
      case "End":
        target = this.allRows.length - 1;
        break;
      case "ArrowRight":
        event.preventDefault();
        if (!row.expandable) {
          return;
        }
        if (!row.expanded) {
          void this.toggleNode(row.id);
          return;
        }
        target = Math.min(index + 1, this.allRows.length - 1);
        break;
      case "ArrowLeft":
        if (row.expanded) {
          event.preventDefault();
          void this.toggleNode(row.id);
          return;
        }
        target = Math.max(
          0,
          this.allRows.findIndex((candidate) => candidate.id === row.parent),
        );
        break;
      case "Enter":
      case " ":
        event.preventDefault();
        if (!this.visualizerDetailsOpen) {
          this.visualizerDetailsOpen = true;
        } else if (row.expandable) {
          void this.toggleNode(row.id);
        }
        return;
      default:
        return;
    }
    event.preventDefault();
    await this.selectNode(this.allRows[target]!.id, this.visualizerDetailsOpen);
  }
  changeMode(event: Event): void {
    this.visualizerMode = (event.currentTarget as HTMLSelectElement).value as Presentation;
    if (this.visualizerMode === "hex") {
      this.openSpan(this.nodes.get(this.selected)?.spans[0]);
    } else {
      this.visualizerHex = null;
    }
  }
  copySelected(event: MouseEvent | KeyboardEvent): void {
    this.copyNode(this.selected, event);
  }
  showNativeSource(): void {
    this.snapshot?.showSource?.(this.selected);
  }
  editNativeValue(): void {
    this.snapshot?.editValue?.(this.selected);
  }
  copyCell(
    cell: { nodeId: string; name: string; full: string | null },
    event: MouseEvent | KeyboardEvent,
  ): void {
    if (cell.nodeId) {
      this.copyNode(cell.nodeId, event);
      return;
    }
    if (!copyGesture(event) || selectedConverterText(event)) {
      return;
    }
    const view = this.view,
      revision = this.revision;
    requestCopy(event, {
      source: event.currentTarget as HTMLElement,
      current: () => this.visible && revision === this.revision && this.view === view,
      note: cell.full == null ? "No value is present in this row." : undefined,
      actions: fieldCopyActions(cell.name, cell.full == null ? null : () => cell.full!),
    });
  }
  copyNode(id: string, event: MouseEvent | KeyboardEvent): void {
    if (!copyGesture(event) || selectedConverterText(event)) {
      return;
    }
    const node = this.nodes.get(id),
      revision = this.revision;
    if (node && this.snapshot) {
      const snapshot = this.snapshot;
      const current = (): boolean =>
        this.visible && revision === this.revision && this.snapshot === snapshot;
      const convert = (item: VisualizerNode): CopyTreeNode => ({
        name: item.name,
        value: hasCopyValue(item) ? valueText(item.value) : null,
        children: item.children.map(convert),
      });
      requestCopy(event, {
        source: event.currentTarget as HTMLElement,
        current,
        actions: snapshot.copyActions?.(id) ?? [
          ...(hasCopyValue(node)
            ? fieldCopyActions(node.name, () => valueText(node.value))
            : [nameCopyAction(node.name)]),
          ...(node.children.length
            ? [{ id: "subtree", label: "Copy subtree", read: () => copyTree(convert(node)) }]
            : []),
        ],
      });
      return;
    }
    let view = this.view;
    if (!node || !view) {
      return;
    }
    const current = (): boolean =>
      revision === this.revision && view === this.view && this.visible && !this.visualizerFrozen;
    const read = async (tree: boolean, valid: () => boolean): Promise<string> => {
      if (this.visualizerBusy) {
        throw new CopyError("The visualizer is busy. Try copying again when it is ready.");
      }
      this.visualizerBusy = true;
      try {
        await this.livePoll;
        if (!valid() || !current()) {
          throw new CopyError("The inspection changed. Open the copy menu again.");
        }
        return tree
          ? await visualizerCopyTree(id, view!, valid, async (expanded) => {
              const top = this.treeViewport.scrollTop;
              await this.accept(expanded);
              view = expanded;
              this.treeViewport.scrollTop = top;
              this.windowRows();
            })
          : await nodeCopyValue(node, view!, valid);
      } finally {
        if (revision === this.revision) {
          this.visualizerBusy = false;
        }
      }
    };
    requestCopy(event, {
      source: event.currentTarget as HTMLElement,
      current,
      actions: [
        ...(hasCopyValue(node)
          ? fieldCopyActions(node.name, (valid) => read(false, valid))
          : [nameCopyAction(node.name)]),
        ...(node.children.length || node.childrenToken
          ? [
              {
                id: "subtree",
                label: "Copy subtree",
                read: (valid: () => boolean) => read(true, valid),
              },
            ]
          : []),
      ],
    });
  }
  tablePage(delta: number): void {
    const node = this.nodes.get(this.selected);
    if (node) {
      this.tableOffset = Math.max(0, this.tableOffset + delta);
      this.visualizerTable = tablePage(node, this.tableOffset, this.snapshot?.nodePresentation);
    }
  }
  showSpan(span: Span): void {
    this.visualizerMode = "hex";
    this.openSpan(span);
  }
  changeSource(event: Event): void {
    this.visualizerSource = (event.currentTarget as HTMLSelectElement).value;
    this.openSpan(undefined);
  }
  private openSpan(span: Span | undefined): void {
    if (!this.view) {
      return;
    }
    const id = span?.sourceId ?? this.visualizerSource ?? this.visualizerSources[0]?.id;
    const chosen =
      this.visualizerSources.find((source) => source.id === id) ?? this.visualizerSources[0];
    if (!chosen) {
      this.visualizerHex = null;
      return;
    }
    this.visualizerSource = chosen.id;
    this.visualizerSourceText = chosen.description;
    const derived = this.view.document.sources.find((source) => source.id === chosen.id),
      original = this.view.sources.find((source) => source.id === chosen.id);
    const key = this.view.handle.instanceId + ":" + chosen.id;
    this.visualizerHex = {
      key,
      bytes: decodeBytes(derived?.bytesBase64 ?? ""),
      offset: "0",
      truncated: false,
      ...(original
        ? {
            source: {
              kind: "visualizer" as const,
              handle: this.view.handle,
              sourceId: original.id,
              totalBytes: original.length,
              readLimit: 65536,
            },
          }
        : {}),
      ...(span ? { selection: { offset: span.offset, length: span.length } } : {}),
    };
    const parents =
      derived?.parents ?? (original?.httpDecoded ? [original.httpDecoded.parent] : []);
    if (parents.length) {
      this.visualizerSourceText += ` · Parents: ${parents.map((parent) => `${this.visualizerSources.find((source) => source.id === parent.sourceId)?.name ?? parent.sourceId}, offset ${parent.offset}, ${parent.length} bytes`).join("; ")}`;
    }
  }
  disconnectedCallback(): void {
    for (const unlisten of this.debuggerListeners) {
      unlisten();
    }
    this.debuggerListeners = [];
    this.stop();
    this.observer?.disconnect();
    this.resize?.disconnect();
    this.observer = null;
    this.resize = null;
    this.inViewport = false;
    document.removeEventListener("visibilitychange", this.visibility);
    super.disconnectedCallback();
  }
}
ExtensionVisualizer.define("extension-visualizer");
