import { automationActivity } from "../automation-state.js";
import { captureFocus, capturePresentationIntent } from "../rendering.js";
import initialState from "../initial-state.json";
import "../comparison-workspace/comparison-workspace.js";
import type { ComparisonWorkspace } from "../comparison-workspace/comparison-workspace.js";
import type { ComparisonOpen, CaptureOpen } from "../comparison-models.js";
import "../autoresponse-switch/autoresponse-switch.js";
import "../app-updates/app-updates.js";
import "../client-certificate-requests/client-certificate-requests.js";
import "../mcp-indicator/mcp-indicator.js";
import "../session-review/session-review.js";
import "../captured-preview/captured-preview.js";
import type { CapturedPreview } from "../captured-preview/captured-preview.js";
import "../response-set-page-picker/response-set-page-picker.js";
import type { ResponseSetPagePicker } from "../response-set-page-picker/response-set-page-picker.js";
import type { ResponseSetIntake } from "../response-set-intake/response-set-intake.js";
import type { ResponseSetIntakeRequest } from "../models.js";
import type { SavedDemoPreviewIntent } from "../saved-demo-models.js";
import type { BreakpointRuleDraft } from "../breakpoint-rules/rule-model.js";
import type { BreakpointWorkspace } from "../breakpoint-workspace/breakpoint-workspace.js";
import { WebUIElement, attr, observable } from "@microsoft/webui-framework";
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { listenInWindow } from "../native-events.js";
import "../debugger-workspace/debugger-workspace.js";
import type { DebuggerWorkspace } from "../debugger-workspace/debugger-workspace.js";
import { debuggerToggleKey } from "../debugger-workspace/shortcuts.js";
import type {
  TrafficRuleRequest,
  AppStatus,
  BreakpointStatus,
  BreakpointPauseSummary,
  AutomationStatus,
  Notice,
  NoticeAction,
  ProductState,
  ResponsePreviewIntent,
  SelectedResponse,
  SessionDetail,
  ViewName,
  WorkspacePreferences,
  TracePasswordPrompt,
  OperationError,
  TrafficQuery,
} from "../models.js";
import { defaultWorkspace, formatBytes, normalizeWorkspace } from "../table-model.js";
import { isTextEditing } from "../list-selection.js";
import type { TrafficWorkspace } from "../traffic-workspace/traffic-workspace.js";
import type { SettingsWorkspace } from "../settings-workspace/settings-workspace.js";
import type { AutomationWorkspace } from "../automation-workspace/automation-workspace.js";
import type { ComposerWorkspace } from "../composer-workspace/composer-workspace.js";
import type { AppUpdates, UpdateStatus } from "../app-updates/app-updates.js";
import {
  describeError,
  lifecycleLabel,
  listensOnAllInterfaces,
  proxyClientAddress,
} from "../utilities.js";

const loaders = {
  breakpoints: () => import("../breakpoint-workspace/breakpoint-workspace.js"),
  automation: () => import("../automation-workspace/automation-workspace.js"),
  composer: () => import("../composer-workspace/composer-workspace.js"),
  captures: () => import("../capture-workspace/capture-workspace.js"),
};
const loadResponseSetIntake = () => import("../response-set-intake/response-set-intake.js");
const workspaceNameOrder = new Intl.Collator(undefined, { numeric: true, sensitivity: "base" });
const workspaceCaptureDate = new Intl.DateTimeFormat(undefined, {
  dateStyle: "medium",
  timeStyle: "short",
});

interface NamedWorkspace {
  workspaceId: string;
  name: string;
  pinned: boolean;
  folderName: string;
  recentOrder: number;
  archived: boolean;
  state: "inWindow" | "background" | "closed";
  routing: "system" | "manual" | null;
  port: number | null;
  recording: boolean;
}

interface WorkspaceInventory {
  current: string | null;
  workspaces: NamedWorkspace[];
  latestCapture: SavedWorkspaceCapture | null;
  askToSaveOnClose: boolean;
  keepTraffic: boolean;
  retentionError: string | null;
}

interface SavedWorkspaceCapture {
  name: string;
  savedAtMs: number | null;
  sizeBytes: number;
}

interface SavedWorkspaceCaptureRow extends SavedWorkspaceCapture {
  detail: string;
}

interface WorkspaceRow extends NamedWorkspace {
  current: boolean;
  currentLabel: string;
  label: string;
  detail: string;
  actionsLabel: string;
  actionsOpen: boolean;
  actionsExpanded: string;
  canOpenSeparate: boolean;
  pinLabel: string;
}

interface WorkspaceCaptureScope {
  value: "none" | "selected" | "filtered" | "all";
  label: string;
  selection: { kind: "selected"; ids: string[] } | { kind: "filtered"; query: TrafficQuery } | null;
}

/** Composition, shared status, and local workspace selection. */
export class AppShell extends WebUIElement {
  @observable workspaceName = initialState.workspaceName;
  @observable workspaceNamed = false;
  @observable workspaceHasLibrary = false;
  @observable workspaceButtonLabel = initialState.workspaceButtonLabel;
  @observable workspaceGroups: Array<{ title: string; rows: WorkspaceRow[] }> = [];
  @observable workspaceHasArchived = false;
  @observable workspaceShowArchived = false;
  @observable workspaceArchivedRows: WorkspaceRow[] = [];
  @observable workspaceLibraryNotice = "";
  @observable workspaceResumeCapture: { name: string; savedAtLabel: string } | null = null;
  @observable workspaceAskToSaveOnClose = false;
  @observable workspaceKeepTraffic = false;
  @observable workspaceRetentionError = "";
  @observable workspaceError = "";
  @observable workspaceDialogError = "";
  @observable systemProxyError = "";
  @observable workspaceBusy = false;
  @observable workspaceSavingCapture = false;
  @observable workspaceDialogScopes: WorkspaceCaptureScope[] = [];
  @observable workspaceDialogReviewBusy = false;
  @observable workspaceDialogReviewRetry = false;
  @observable workspaceDialogCanSave = true;
  @observable workspaceDialogInclude = false;
  @observable workspaceDialogMode = "";
  @observable workspaceDialogTitle = "";
  @observable workspaceDialogValue = "";
  @observable workspaceDialogInputLabel = "";
  @observable workspaceDialogSaveLabel = "";
  @observable keptCaptures: SavedWorkspaceCaptureRow[] = [];
  @observable workspaceCapturesLoading = false;
  @observable workspaceCapturesError = "";
  @observable workspaceCaptureNotice = "";
  @observable matchingCaptures: SavedWorkspaceCaptureRow[] = [];
  @observable systemProxyMessage = "";
  workspaceButton!: HTMLButtonElement;
  workspacePopover!: HTMLElement;
  workspaceSearch?: HTMLInputElement;
  workspaceDialog!: HTMLDialogElement;
  routingButton!: HTMLButtonElement;
  routingPopover!: HTMLElement;
  systemProxyDialog!: HTMLDialogElement;
  private systemProxyOwner: string | null = null;
  private systemProxyRead = 0;
  private workspaceRoutingListener?: UnlistenFn;
  private workspaceRetentionListener?: UnlistenFn;
  private breakpointRestoreListener?: UnlistenFn;
  private namedRows: NamedWorkspace[] = [];
  private namedCurrent: string | null = null;
  private workspaceQuery = "";
  private captureQuery = "";
  private workspaceActionsId = "";
  private workspaceRead = 0;
  private workspaceMenuRevision = 0;
  private workspaceCaptureRead = 0;
  private workspaceDialogTarget = "";
  private workspaceDialogReturnFocus: HTMLElement | undefined;
  private workspaceDialogScope: WorkspaceCaptureScope | undefined;
  private workspaceDialogReviewId: string | undefined;
  private workspaceDialogReviewRevision = 0;

  async refreshNamedWorkspaces(focusSearch = false): Promise<void> {
    if (this.viewerMode) {
      return;
    }
    const read = ++this.workspaceRead;
    const menu = this.workspaceMenuRevision;
    const focusUnchanged = focusSearch ? captureFocus(this) : null;
    try {
      const result = await invoke<WorkspaceInventory>("list_workspaces");
      if (read !== this.workspaceRead || !this.isConnected) {
        return;
      }
      this.namedRows = result.workspaces;
      this.namedCurrent = result.current;
      const name = this.namedRows.find((row) => row.workspaceId === this.namedCurrent)?.name;
      this.workspaceName = name || "Transmog";
      this.workspaceNamed = Boolean(name);
      this.workspaceHasLibrary = this.namedRows.some((row) => Boolean(row.name));
      this.workspaceButtonLabel = name ? `Switch workspace · ${name}` : "Transmog workspace menu";
      this.workspaceAskToSaveOnClose = result.askToSaveOnClose === true;
      this.workspaceKeepTraffic = result.keepTraffic === true;
      if (result.retentionError && result.retentionError !== this.workspaceRetentionError) {
        this.diagnosticText = result.retentionError;
      } else if (!result.retentionError && this.diagnosticText === this.workspaceRetentionError) {
        this.diagnosticText = "";
      }
      this.workspaceRetentionError = result.retentionError || "";
      const latest = result.latestCapture;
      this.workspaceResumeCapture =
        latest && latest.savedAtMs !== null
          ? { name: latest.name, savedAtLabel: workspaceCaptureDate.format(latest.savedAtMs) }
          : null;
      this.updateWorkspaceGroups();
      if (focusUnchanged) {
        await this.$whenRendered();
        if (
          read === this.workspaceRead &&
          menu === this.workspaceMenuRevision &&
          this.workspacePopover.matches(":popover-open") &&
          focusUnchanged()
        ) {
          (
            this.workspaceSearch ??
            this.workspacePopover.querySelector<HTMLButtonElement>(".workspace-commands button")
          )?.focus();
        }
      }
    } catch (error) {
      if (
        read === this.workspaceRead &&
        menu === this.workspaceMenuRevision &&
        this.workspacePopover.matches(":popover-open")
      ) {
        this.workspaceError = describeError(error);
      }
    }
  }

  showWorkspaceSwitcher(): void {
    this.workspacePopover.showPopover({ source: this.workspaceButton });
  }

  workspacePopoverChanging(event: ToggleEvent): void {
    ++this.workspaceMenuRevision;
    if (event.newState !== "open") {
      return;
    }
    this.workspaceError = "";
    this.workspaceLibraryNotice = "";
    this.workspaceQuery = "";
    this.workspaceActionsId = "";
    this.workspaceShowArchived = false;
    if (this.workspaceSearch) {
      this.workspaceSearch.value = "";
    }
    this.updateWorkspaceGroups();
  }

  workspacePopoverToggled(event: ToggleEvent): void {
    if (event.newState === "open") {
      void this.refreshNamedWorkspaces(true);
    }
  }

  searchWorkspaces(event: Event): void {
    this.workspaceQuery = (event.target as HTMLInputElement).value.trim().toLowerCase();
    this.workspaceActionsId = "";
    this.updateWorkspaceGroups();
  }

  toggleArchivedWorkspaces(): void {
    this.workspaceShowArchived = !this.workspaceShowArchived;
  }

  async toggleWorkspaceActions(id: string): Promise<void> {
    this.workspaceActionsId = this.workspaceActionsId === id ? "" : id;
    this.updateWorkspaceGroups();
    if (this.workspaceActionsId === id) {
      await this.$whenRendered();
      const trigger = this.shadowRoot?.activeElement;
      if (
        this.workspacePopover.matches(":popover-open") &&
        this.workspaceActionsId === id &&
        trigger instanceof HTMLButtonElement &&
        trigger.dataset.workspaceId === id
      ) {
        trigger.closest(".workspace-entry")?.scrollIntoView({ block: "nearest" });
      }
    }
  }

  private updateWorkspaceGroups(): void {
    const nameCounts = new Map<string, number>();
    for (const row of this.namedRows) {
      const name = (row.name || "Unnamed workspace").toLowerCase();
      nameCounts.set(name, (nameCounts.get(name) ?? 0) + 1);
    }
    this.workspaceHasArchived = this.namedRows.some((row) => row.archived);
    if (!this.workspaceHasArchived) {
      this.workspaceShowArchived = false;
    }
    const rows = this.namedRows
      .map((row): WorkspaceRow => {
        const label = row.name || "Unnamed workspace";
        const current = row.workspaceId === this.namedCurrent;
        const place = current
          ? "This window"
          : row.state === "inWindow"
            ? "Go to window"
            : row.state === "background"
              ? "In background"
              : "";
        const mode =
          row.routing === "system"
            ? "System proxy"
            : row.routing === "manual"
              ? "Manual proxy"
              : "";
        const folder = (nameCounts.get(label.toLowerCase()) ?? 0) > 1 ? row.folderName : "";
        const detail = [
          place,
          mode,
          row.port ? `Port ${row.port}` : "",
          row.recording ? "Recording" : "",
          folder,
        ]
          .filter(Boolean)
          .join(" · ");
        const actionsOpen = row.workspaceId === this.workspaceActionsId;
        return {
          ...row,
          current,
          currentLabel: String(current),
          label,
          detail,
          actionsLabel: `Actions for ${label}${folder ? ` · ${folder}` : ""}`,
          actionsExpanded: String(actionsOpen),
          actionsOpen,
          canOpenSeparate: row.state !== "inWindow",
          pinLabel: row.pinned ? "Unpin" : "Pin",
        };
      })
      .filter(
        (row) =>
          (row.name || row.state !== "closed") &&
          (row.label.toLowerCase().includes(this.workspaceQuery) ||
            (row.folderName ?? "").toLowerCase().includes(this.workspaceQuery)),
      )
      .sort(
        (left, right) =>
          Number(right.current) - Number(left.current) ||
          workspaceNameOrder.compare(left.label, right.label),
      );
    this.workspaceArchivedRows = rows.filter((row) => row.archived);
    const saved = rows.filter((row) => row.state === "closed" && !row.archived);
    this.workspaceGroups = [
      { title: "Open", rows: rows.filter((row) => row.state !== "closed" && !row.archived) },
      { title: "Pinned", rows: saved.filter((row) => row.pinned) },
      {
        title: "Recent",
        rows: saved
          .filter((row) => !row.pinned)
          .sort((left, right) => right.recentOrder - left.recentOrder),
      },
    ].filter((group) => group.rows.length);
  }

  workspaceListKey(event: KeyboardEvent): void {
    if (event.isComposing || event.defaultPrevented) {
      return;
    }
    const choices = [
      ...this.workspacePopover.querySelectorAll<HTMLButtonElement>(".workspace-choice"),
    ];
    const index = choices.findIndex((choice) => event.composedPath()[0] === choice);
    const searching = event.composedPath()[0] === this.workspaceSearch;
    if (event.key === "Escape") {
      event.preventDefault();
      const expanded = this.workspacePopover.querySelector<HTMLButtonElement>(
        '.workspace-more[aria-expanded="true"]',
      );
      if (expanded && expanded.closest(".workspace-entry")?.contains(event.target as Node)) {
        expanded.focus();
        void this.toggleWorkspaceActions(this.workspaceActionsId);
        return;
      }
      this.workspacePopover.hidePopover();
      this.workspaceButton.focus();
    } else if (event.key === "Enter" && searching && choices.length) {
      event.preventDefault();
      choices[0]?.click();
    } else if (
      ["ArrowDown", "ArrowUp"].includes(event.key) &&
      choices.length &&
      (searching || index >= 0)
    ) {
      event.preventDefault();
      const step = event.key === "ArrowDown" ? 1 : -1;
      const next = searching
        ? step === 1
          ? 0
          : choices.length - 1
        : (index + step + choices.length) % choices.length;
      choices[next]?.focus();
    }
  }

  async chooseWorkspace(workspaceId: string, newWindow: boolean): Promise<void> {
    if (this.workspaceBusy) {
      return;
    }
    this.workspaceBusy = true;
    this.workspaceError = "";
    const menu = this.workspaceMenuRevision;
    try {
      await invoke("open_workspace", { workspaceId, newWindow });
      if (menu === this.workspaceMenuRevision && this.workspacePopover.matches(":popover-open")) {
        this.workspacePopover.hidePopover();
        this.workspaceButton.focus();
      }
    } catch (error) {
      if (menu === this.workspaceMenuRevision) {
        this.workspaceError = describeError(error);
      }
    } finally {
      this.workspaceBusy = false;
    }
  }

  async pinNamedWorkspace(workspaceId: string, pinned: boolean): Promise<void> {
    if (this.workspaceBusy) {
      return;
    }
    this.workspaceBusy = true;
    const menu = this.workspaceMenuRevision;
    const focusUnchanged = captureFocus(this);
    try {
      await invoke("pin_workspace", { workspaceId, pinned: !pinned });
      if (menu === this.workspaceMenuRevision && this.workspaceActionsId === workspaceId) {
        this.workspaceActionsId = "";
      }
      await this.refreshNamedWorkspaces();
      await this.$whenRendered();
      if (
        menu === this.workspaceMenuRevision &&
        this.workspacePopover.matches(":popover-open") &&
        focusUnchanged()
      ) {
        [...this.workspacePopover.querySelectorAll<HTMLButtonElement>(".workspace-more")]
          .find((button) => button.dataset.workspaceId === workspaceId)
          ?.focus();
      }
    } catch (error) {
      if (menu === this.workspaceMenuRevision) {
        this.workspaceError = describeError(error);
      }
    } finally {
      this.workspaceBusy = false;
    }
  }

  async setWorkspaceArchived(workspaceId: string, archived: boolean): Promise<void> {
    if (this.workspaceBusy) {
      return;
    }
    this.workspaceBusy = true;
    this.workspaceError = "";
    this.workspaceLibraryNotice = "";
    const menu = this.workspaceMenuRevision;
    const focusUnchanged = captureFocus(this);
    const current = () =>
      menu === this.workspaceMenuRevision && this.workspacePopover.matches(":popover-open");
    const name = this.namedRows.find((row) => row.workspaceId === workspaceId)?.name;
    try {
      await invoke("set_workspace_archived", { workspaceId, archived });
      if (current() && this.workspaceActionsId === workspaceId) {
        this.workspaceActionsId = "";
      }
      await this.refreshNamedWorkspaces();
      if (current()) {
        this.workspaceLibraryNotice = `${archived ? "Archived" : "Restored"} “${name}”.`;
        await this.$whenRendered();
        if (current() && focusUnchanged()) {
          const target = archived
            ? this.workspacePopover.querySelector<HTMLButtonElement>(".workspace-archive-toggle")
            : [
                ...this.workspacePopover.querySelectorAll<HTMLButtonElement>(".workspace-choice"),
              ].find((button) => button.dataset.workspaceId === workspaceId);
          (target ?? this.workspaceSearch ?? this.workspaceButton).focus();
        }
      }
    } catch (error) {
      if (current()) {
        this.workspaceError = describeError(error);
      }
    } finally {
      this.workspaceBusy = false;
    }
  }

  async showWorkspaceFolder(workspaceId: string): Promise<void> {
    const menu = this.workspaceMenuRevision;
    this.workspaceError = "";
    try {
      await invoke("show_workspace_folder", { workspaceId });
    } catch (error) {
      if (menu === this.workspaceMenuRevision && this.workspacePopover.matches(":popover-open")) {
        this.workspaceError = describeError(error);
      }
    }
  }

  async toggleWorkspaceTrafficSetting(retain: boolean): Promise<void> {
    if (this.workspaceBusy) {
      return;
    }
    this.workspaceBusy = true;
    const menu = this.workspaceMenuRevision;
    this.workspaceError = "";
    try {
      const enabled = retain ? !this.workspaceKeepTraffic : !this.workspaceAskToSaveOnClose;
      await invoke(retain ? "set_workspace_traffic_retention" : "set_workspace_close_prompt", {
        enabled,
      });
      if (retain) {
        this.workspaceKeepTraffic = enabled;
      } else {
        this.workspaceAskToSaveOnClose = enabled;
      }
      await this.refreshNamedWorkspaces();
    } catch (error) {
      if (menu === this.workspaceMenuRevision) {
        this.workspaceError = describeError(error);
      }
    } finally {
      this.workspaceBusy = false;
    }
  }

  async prepareWorkspaceSystemProxy(): Promise<void> {
    this.routingPopover.hidePopover();
    this.routingButton.focus();
    if (this.workspaceBusy || this.systemProxyDialog.open || this.workspaceDialogMode) {
      return;
    }
    const read = ++this.systemProxyRead;
    const intent = capturePresentationIntent(this);
    const currentIntent = () => read === this.systemProxyRead && intent.current();
    try {
      const { current, workspaces } = await invoke<WorkspaceInventory>("list_workspaces");
      const listener = workspaces.find((row) => row.workspaceId === current);
      if (!currentIntent() || listener?.routing !== "manual") {
        return;
      }
      const owner = workspaces.find((row) => row.routing === "system");
      this.systemProxyOwner = owner?.workspaceId ?? null;
      const target = listener.name || "This listener";
      this.systemProxyMessage = owner
        ? `${target} will receive new Windows proxy connections. ${owner.name || "The unnamed workspace"} will keep its listener and capture running in manual mode.`
        : `${target} will receive new Windows proxy connections.`;
      this.systemProxyError = "";
      await this.$whenRendered();
      if (
        currentIntent() &&
        this.lifecycleKind === "running" &&
        this.activeRoutingMode === "manual" &&
        !this.workspaceDialogMode
      ) {
        this.systemProxyDialog.showModal();
      }
    } catch (error) {
      if (currentIntent()) {
        this.diagnosticText = `Proxy routing could not be checked. ${describeError(error)}`;
      }
    } finally {
      intent.dispose();
    }
  }

  cancelSystemProxyDialog(event?: Event): void {
    event?.preventDefault();
    if (!this.workspaceBusy) {
      this.systemProxyDialog.close();
    }
  }

  async useWorkspaceSystemProxy(): Promise<void> {
    if (this.workspaceBusy) {
      return;
    }
    this.workspaceBusy = true;
    this.systemProxyError = "";
    try {
      const status = await invoke<AppStatus>("use_workspace_system_proxy", {
        expectedOwner: this.systemProxyOwner,
      });
      this.onStatus(new CustomEvent("status-changed", { detail: status }));
      this.systemProxyDialog.close();
    } catch (error) {
      this.systemProxyError = describeError(error);
    } finally {
      this.workspaceBusy = false;
    }
  }

  async showWorkspaceDialog(
    mode: "name" | "new" | "capture" | "save-capture" | "duplicate" | "rename",
    workspaceId = "",
    source = this.workspaceButton as HTMLElement,
  ): Promise<void> {
    if (this.workspaceBusy || this.workspaceDialogMode || this.systemProxyDialog.open) {
      return;
    }
    this.workspacePopover.hidePopover();
    source.focus();
    const presentation = capturePresentationIntent(this);
    this.workspaceDialogError = "";
    this.workspaceDialogMode = mode;
    this.workspaceDialogReturnFocus = source;
    this.workspaceDialogTarget = workspaceId;
    this.workspaceDialogInclude = mode === "name" && !this.workspaceNamed;
    this.workspaceDialogTitle =
      mode === "duplicate"
        ? "Duplicate workspace setup"
        : mode === "new"
          ? "New workspace"
          : mode === "capture"
            ? "Saved captures"
            : mode === "save-capture"
              ? "Save capture to workspace"
              : mode === "rename" || this.workspaceNamed
                ? "Rename workspace"
                : "Save as workspace";
    const savingCapture = mode === "capture" || mode === "save-capture";
    this.workspaceDialogInputLabel = savingCapture ? "Capture name" : "Workspace name";
    this.workspaceDialogSaveLabel =
      mode === "duplicate"
        ? "Duplicate workspace"
        : mode === "new"
          ? "Create workspace"
          : savingCapture
            ? "Save capture"
            : mode === "rename" || this.workspaceNamed
              ? "Rename workspace"
              : "Save workspace";
    const review = ++this.workspaceDialogReviewRevision;
    this.workspaceDialogScopes =
      savingCapture || this.workspaceDialogInclude ? this.workspaceCaptureScopes() : [];
    this.workspaceDialogScope = this.workspaceDialogScopes[0];
    this.workspaceDialogCanSave =
      !this.workspaceDialogScope || this.workspaceDialogScope.value === "none";
    this.workspaceDialogReviewId = undefined;
    this.workspaceDialogReviewBusy = false;
    this.workspaceDialogReviewRetry = false;
    this.workspaceDialogValue =
      mode === "duplicate"
        ? `${this.namedRows.find((row) => row.workspaceId === workspaceId)?.name ?? ""} copy`
        : mode === "rename"
          ? (this.namedRows.find((row) => row.workspaceId === workspaceId)?.name ?? "")
          : mode === "name" && this.workspaceNamed
            ? this.workspaceName
            : "";
    this.keptCaptures = [];
    this.matchingCaptures = [];
    this.workspaceCapturesLoading = mode === "capture";
    this.workspaceCapturesError = "";
    this.workspaceCaptureNotice = "";
    this.captureQuery = "";
    try {
      await this.$whenRendered();
    } finally {
      presentation.dispose();
    }
    if (review !== this.workspaceDialogReviewRevision) {
      return;
    }
    if (!presentation.current()) {
      this.workspaceDialogMode = "";
      this.workspaceDialogScopes = [];
      this.workspaceDialogReturnFocus = undefined;
      return;
    }
    this.workspaceDialog.showModal();
    const input = this.workspaceDialog.querySelector<HTMLInputElement>('input[name="name"]');
    if (input) {
      input.value = this.workspaceDialogValue;
    }
    const scope = this.workspaceDialog.querySelector<HTMLSelectElement>('select[name="scope"]');
    if (scope && this.workspaceDialogScope) {
      scope.value = this.workspaceDialogScope.value;
      if (!this.workspaceDialogCanSave) {
        void this.reviewWorkspaceCapture();
      }
    }
    if (mode === "capture") {
      this.workspaceDialog.querySelector<HTMLElement>("h2")?.focus();
      await this.refreshKeptCaptures();
    } else if (input) {
      input.focus();
      input.select();
    }
  }

  closeWorkspaceDialog(): void {
    this.workspaceDialog.close();
    this.workspaceDialogMode = "";
    this.workspaceDialogScopes = [];
    ++this.workspaceDialogReviewRevision;
    ++this.workspaceCaptureRead;
    this.workspaceDialogReturnFocus?.focus();
    this.workspaceDialogReturnFocus = undefined;
  }

  saveCaptureFromFiles(event: CustomEvent<{ source: HTMLElement }>): void {
    void this.showWorkspaceDialog("save-capture", "", event.detail.source);
  }

  private workspaceCaptureScopes(): WorkspaceCaptureScope[] {
    const scopes: WorkspaceCaptureScope[] = [];
    if (this.workspaceDialogInclude) {
      scopes.push({ value: "none", label: "None", selection: null });
    }
    const ids = this.traffic.selectedTrafficIds();
    if (ids.length) {
      scopes.push({
        value: "selected",
        label: "Selected requests",
        selection: { kind: "selected", ids },
      });
    }
    const filter = this.traffic.filteredCaptureScope();
    if (filter) {
      scopes.push({
        value: "filtered",
        label: filter.label,
        selection: { kind: "filtered", query: filter.query },
      });
    }
    scopes.push({ value: "all", label: "All retained traffic", selection: null });
    return scopes;
  }

  changeWorkspaceCaptureScope(event: Event): void {
    const value = (event.currentTarget as HTMLSelectElement).value;
    this.workspaceDialogScope = this.workspaceDialogScopes.find((scope) => scope.value === value);
    void this.reviewWorkspaceCapture();
  }

  retryWorkspaceCaptureReview(): void {
    this.workspaceDialog.querySelector<HTMLSelectElement>('select[name="scope"]')?.focus();
    void this.reviewWorkspaceCapture();
  }

  private async reviewWorkspaceCapture(): Promise<void> {
    const scope = this.workspaceDialogScope;
    if (!scope || this.workspaceBusy || !this.workspaceDialog.open) {
      return;
    }
    const revision = ++this.workspaceDialogReviewRevision;
    const current = () =>
      revision === this.workspaceDialogReviewRevision &&
      this.isConnected &&
      this.workspaceDialog.open;
    this.workspaceDialogError = "";
    this.workspaceDialogReviewId = undefined;
    this.workspaceDialogReviewRetry = false;
    this.workspaceDialogCanSave = scope.value === "none";
    this.workspaceDialogReviewBusy = !this.workspaceDialogCanSave;
    this.workspaceDialogSaveLabel = this.workspaceDialogInclude ? "Save workspace" : "Save capture";
    if (!this.workspaceDialogReviewBusy) {
      return;
    }
    try {
      const review = await invoke<{ id: string; entries: number; incidentMarkers: number }>(
        "review_traffic_export",
        { selection: scope.selection },
      );
      if (!current()) {
        return;
      }
      const count = `${review.entries.toLocaleString()} request${review.entries === 1 ? "" : "s"}`;
      this.workspaceDialogSaveLabel = this.workspaceDialogInclude
        ? `Save workspace with ${count}`
        : `Save ${count}`;
      this.workspaceDialogReviewId = review.id;
      this.workspaceDialogCanSave = review.entries > 0 || review.incidentMarkers > 0;
      if (!this.workspaceDialogCanSave) {
        this.workspaceDialogError = "Choose a scope with requests or incident markers.";
        this.workspaceDialogReviewRetry = true;
      } else if (!review.entries) {
        this.workspaceDialogSaveLabel = this.workspaceDialogInclude
          ? "Save workspace with markers"
          : "Save incident markers";
      }
    } catch (error) {
      if (current()) {
        this.workspaceDialogError = describeError(error);
        this.workspaceDialogReviewRetry = true;
      }
    } finally {
      if (current()) {
        this.workspaceDialogReviewBusy = false;
      }
    }
  }

  async onResumeWorkspaceCapture(event: CustomEvent<string>): Promise<void> {
    if (this.workspaceBusy || !this.traffic.canResumeWorkspaceCapture()) {
      return;
    }
    this.workspaceBusy = true;
    const name = event.detail;
    const navigation = this.navigationGeneration;
    const focusUnchanged = captureFocus(this);
    const current = () =>
      this.isConnected && navigation === this.navigationGeneration && this.activeView === "traffic";
    try {
      const path = await invoke<string>("open_workspace_capture", { name });
      if (current() && this.traffic.canResumeWorkspaceCapture()) {
        if (focusUnchanged()) {
          this.traffic.filesMenuButton.focus();
        }
        await this.traffic.importPaths([path]);
      }
    } catch (error) {
      if (current() && focusUnchanged()) {
        this.traffic.filesMenuButton.focus();
        await this.enqueueOperationError({
          title: "Could not open saved capture",
          message: `${name}\n\n${describeError(error)}`,
          resolve: () => {},
        });
      } else if (this.isConnected) {
        this.diagnosticText = "Saved capture could not be opened: " + describeError(error);
      }
      void this.refreshNamedWorkspaces();
    } finally {
      this.workspaceBusy = false;
    }
  }

  cancelWorkspaceDialog(event: Event): void {
    event.preventDefault();
    if (!this.workspaceBusy) {
      this.closeWorkspaceDialog();
    }
  }

  private async refreshKeptCaptures(): Promise<void> {
    const read = ++this.workspaceCaptureRead;
    this.workspaceCapturesLoading = true;
    this.workspaceCapturesError = "";
    const current = () =>
      read === this.workspaceCaptureRead &&
      this.workspaceDialogMode === "capture" &&
      this.workspaceDialog.open &&
      this.isConnected;
    try {
      const captures = await invoke<SavedWorkspaceCapture[]>("workspace_captures");
      if (current()) {
        this.keptCaptures = captures.map((capture) => ({
          ...capture,
          detail: `${capture.savedAtMs === null ? "Save time unavailable" : workspaceCaptureDate.format(capture.savedAtMs)} · ${formatBytes(capture.sizeBytes)}`,
        }));
        this.updateMatchingCaptures();
      }
    } catch (error) {
      if (current()) {
        this.workspaceCapturesError = describeError(error);
      }
    } finally {
      if (current()) {
        this.workspaceCapturesLoading = false;
      }
    }
  }

  searchKeptCaptures(event: Event): void {
    this.captureQuery = (event.target as HTMLInputElement).value.trim().toLowerCase();
    this.updateMatchingCaptures();
  }

  private updateMatchingCaptures(): void {
    this.matchingCaptures = this.keptCaptures.filter((capture) =>
      capture.name.toLowerCase().includes(this.captureQuery),
    );
  }

  async openKeptCapture(name: string): Promise<void> {
    if (this.workspaceBusy) {
      return;
    }
    this.workspaceBusy = true;
    this.workspaceDialogError = "";
    try {
      const path = await invoke<string>("open_workspace_capture", { name });
      if (!this.isConnected) {
        return;
      }
      this.closeWorkspaceDialog();
      if (await this.activateView("traffic")) {
        await this.traffic.importPaths([path], { chooseDestination: true });
      }
    } catch (error) {
      if (this.isConnected && this.workspaceDialog.open) {
        this.workspaceDialogError = describeError(error);
        await this.refreshKeptCaptures();
      } else if (this.isConnected) {
        this.diagnosticText = "Saved capture could not be opened: " + describeError(error);
      }
    } finally {
      this.workspaceBusy = false;
    }
  }

  async shareKeptCapture(name: string): Promise<void> {
    if (
      this.workspaceBusy ||
      this.workspaceDialogMode !== "capture" ||
      !this.workspaceDialog.open
    ) {
      return;
    }
    this.workspaceBusy = true;
    this.workspaceCapturesError = "";
    const read = this.workspaceCaptureRead;
    const current = () =>
      this.isConnected &&
      this.workspaceDialogMode === "capture" &&
      this.workspaceDialog.open &&
      read === this.workspaceCaptureRead;
    try {
      const path = await invoke<string>("open_workspace_capture", { name });
      if (current()) {
        await invoke("open_trace_viewer", { paths: [path], shareAsCase: true });
      }
    } catch (error) {
      if (current()) {
        this.workspaceCapturesError = describeError(error);
      }
    } finally {
      this.workspaceBusy = false;
    }
  }

  shareCurrentWorkspace(): void {
    if (
      this.workspaceBusy ||
      this.workspaceDialogMode ||
      !this.workspaceNamed ||
      this.traffic.portableCase.caseDialog.open
    ) {
      return;
    }
    this.workspacePopover.hidePopover();
    this.workspaceButton.focus();
    void this.traffic.showWorkspaceCase(this.workspaceButton);
  }

  async submitWorkspaceDialog(event: SubmitEvent): Promise<void> {
    event.preventDefault();
    if (this.workspaceBusy || !this.workspaceDialogCanSave || !this.workspaceDialog.open) {
      return;
    }
    this.workspaceBusy = true;
    this.workspaceDialogError = "";
    const form = event.currentTarget as HTMLFormElement;
    const data = new FormData(form);
    const name = String(data.get("name") ?? "");
    const reviewId = this.workspaceDialogReviewId;
    const mode = this.workspaceDialogMode;
    if (mode !== "name" || reviewId) {
      this.workspaceCaptureNotice = "";
    }
    this.workspaceSavingCapture = Boolean(reviewId);
    try {
      if (mode === "new") {
        await invoke("open_workspace", { name, newWindow: false });
      } else if (mode === "duplicate") {
        await invoke("duplicate_workspace", { name, workspaceId: this.workspaceDialogTarget });
        await this.refreshNamedWorkspaces();
      } else if (mode === "rename") {
        await invoke("rename_closed_workspace", { name, workspaceId: this.workspaceDialogTarget });
        await this.refreshNamedWorkspaces();
      } else if (mode === "capture" || mode === "save-capture") {
        const savedName = await invoke<string>("save_workspace_capture", { name, reviewId });
        void this.refreshNamedWorkspaces();
        if (mode === "save-capture") {
          this.diagnosticText = `Saved “${savedName}” to ${this.workspaceName}.`;
          this.closeWorkspaceDialog();
          return;
        }
        const input = form.elements.namedItem("name") as HTMLInputElement;
        if (input.value === name) {
          input.value = "";
        }
        this.workspaceCaptureNotice = `Saved “${savedName}”.`;
        await this.refreshKeptCaptures();
        return;
      } else {
        const result = await invoke<
          { outcome: "named" } | { outcome: "captureSaved"; captureName: string; nameError: string }
        >("name_workspace", {
          name,
          reviewId,
        });
        if (result.outcome === "captureSaved") {
          this.workspaceCaptureNotice = `Saved “${result.captureName}”.`;
          this.workspaceDialogError = `The workspace name could not be saved. ${result.nameError}`;
          this.workspaceDialogInclude = false;
          this.workspaceDialogScope = undefined;
          this.workspaceDialogReviewId = undefined;
          this.workspaceDialogReviewRetry = false;
          this.workspaceDialogCanSave = true;
          this.workspaceDialogSaveLabel = "Retry saving workspace name";
          return;
        }
        await this.refreshNamedWorkspaces();
      }
      this.closeWorkspaceDialog();
    } catch (error) {
      this.workspaceDialogError = describeError(error);
      this.workspaceDialogReviewRetry = Boolean(reviewId);
    } finally {
      this.workspaceSavingCapture = false;
      this.workspaceBusy = false;
    }
  }

  @observable debuggerPlacement = "closed";
  @observable debuggerDocked = false;
  @observable debuggerSplit = "40";
  @observable debuggerShare = "40%";
  private captureRequestListener?: UnlistenFn;
  private debuggerListener?: UnlistenFn;
  private debuggerPauseListener?: UnlistenFn;
  @observable debuggerButtonLabel = "Debugger";
  @observable debuggerSeen = false;
  private debuggerAccessListener?: UnlistenFn;
  private debuggerNativeShortcut?: UnlistenFn;
  private debuggerAccessError?: UnlistenFn;
  private debuggerRequestListener?: UnlistenFn;
  private debuggerScriptsListener?: UnlistenFn;
  private debuggerToggling = false;
  private debuggerTogglePending = false;
  debuggerDock!: DebuggerWorkspace;
  async openDebugger(): Promise<void> {
    try {
      await invoke("open_debugger");
    } catch (error) {
      this.diagnosticText = describeError(error);
    }
  }
  async resizeDebugger(event: CustomEvent<{ value: number }>): Promise<void> {
    this.debuggerSplit = String(event.detail.value);
    this.debuggerShare = `${event.detail.value}%`;
    await this.$whenRendered();
    const bounds = this.workspaceContent.parentElement!.getBoundingClientRect();
    const content = this.workspaceContent.getBoundingClientRect();
    const extent = this.debuggerPlacement === "right" ? bounds.width : bounds.height;
    const size = this.debuggerPlacement === "right" ? content.width : content.height;
    if (extent > 0) {
      const actual = Math.round((size / extent) * 100);
      this.debuggerSplit = String(actual);
      this.debuggerShare = `${actual}%`;
    }
  }
  private async toggleDebugger(): Promise<void> {
    this.debuggerTogglePending = !this.debuggerTogglePending;
    if (this.debuggerToggling) {
      return;
    }
    this.debuggerToggling = true;
    try {
      while (this.debuggerTogglePending && this.isConnected) {
        this.debuggerTogglePending = false;
        try {
          await invoke("toggle_debugger");
        } catch (error) {
          this.diagnosticText = describeError(error);
        }
      }
    } finally {
      this.debuggerToggling = false;
    }
  }
  private async watchDebuggerAccess(): Promise<void> {
    try {
      const unlisten = await listen<boolean>("debugger-opened", () => {
        this.debuggerSeen = true;
      });
      if (!this.isConnected) {
        unlisten();
        return;
      }
      this.debuggerAccessListener = unlisten;
      const native = await listenInWindow("debugger-toggle", () => {
        void this.toggleDebugger();
      });
      if (!this.isConnected) {
        native();
        return;
      }
      this.debuggerNativeShortcut = native;
      const errors = await listenInWindow<string>("debugger-access-error", (event) => {
        this.diagnosticText = event.payload;
      });
      if (!this.isConnected) {
        errors();
        return;
      }
      this.debuggerAccessError = errors;
      const requests = await listenInWindow<string>("debugger-request", (event) => {
        void this.revealDebuggerRequest(event.payload);
      });
      if (!this.isConnected) {
        requests();
        return;
      }
      this.debuggerRequestListener = requests;
      const scripts = await listenInWindow<{
        source: string;
        language: string;
        line: number;
        column: number;
      } | null>("debugger-open-scripts", (event) => {
        void this.openDebuggerScripts(event.payload);
      });
      if (!this.isConnected) {
        scripts();
        return;
      }
      this.debuggerScriptsListener = scripts;
      const seen = await invoke<boolean>("debugger_seen");
      if (this.isConnected) {
        this.debuggerSeen ||= seen;
      }
    } catch (error) {
      this.diagnosticText = describeError(error);
    }
  }
  comparison!: ComparisonWorkspace;
  private async openDebuggerScripts(
    reveal?: { source: string; language: string; line: number; column: number } | null,
  ): Promise<void> {
    if (await this.activateView("automation")) {
      await this.automation.showAutomationSection("scripts");
      if (
        reveal &&
        this.activeView === "automation" &&
        this.automation.automationSection === "scripts"
      ) {
        await this.automation.scriptAuthoring.revealDebuggerSource(reveal);
      }
    }
  }
  onComparison(event: CustomEvent<ComparisonOpen>): void {
    event.stopPropagation();
    void this.comparison.open(event.detail);
  }
  onCaptureComparison(event: CustomEvent<CaptureOpen>): void {
    event.stopPropagation();
    void this.comparison.openCaptures(event.detail);
  }
  async onSaveComparisonCase(
    event: CustomEvent<{ id: string; returnFocus: HTMLElement }>,
  ): Promise<void> {
    event.stopPropagation();
    await this.traffic.showPortableCase("export", event.detail.id, event.detail.returnFocus);
  }
  onCaseComparison(
    event: CustomEvent<{
      id: string;
      kind: string;
      left: ComparisonOpen["left"];
      right: ComparisonOpen["right"];
      options: NonNullable<ComparisonOpen["options"]>;
    }>,
  ): void {
    event.stopPropagation();
    if (event.detail.kind === "captures") {
      void this.comparison.openCaseCaptures(event.detail.id);
    } else {
      void this.comparison.open({
        left: event.detail.left,
        right: event.detail.right,
        options: event.detail.options,
      });
    }
  }
  async onComparisonSource(event: CustomEvent<string>): Promise<void> {
    event.stopPropagation();
    const sourceCurrent = this.comparison.sourceNavigationScope(),
      focus = this.traffic.trackNavigationFocus(),
      activation = this.activateView("traffic"),
      navigation = this.navigationGeneration;
    const current = (): boolean =>
      sourceCurrent() &&
      navigation === this.navigationGeneration &&
      this.activeView === "traffic" &&
      focus.unchanged();
    try {
      if (!(await activation) || !current()) {
        return;
      }
      const found = await this.traffic.revealSession(event.detail, () => false, current);
      if (!current()) {
        return;
      }
      if (!found) {
        this.comparison.comparisonStatus =
          "The source is no longer retained. Frozen comparison evidence remains available.";
        return;
      }
      this.comparison.sourceOpened();
      if (this.traffic.previewReportDialog.open) {
        this.traffic.closePreviewReport();
      }
      await this.traffic.focusTraffic();
    } catch (error: unknown) {
      if (current()) {
        this.comparison.comparisonStatus = "Source could not be opened: " + describeError(error);
      }
    } finally {
      focus.dispose();
    }
  }

  async openClientCertificateSettings(): Promise<void> {
    if (await this.activateView("settings")) {
      await this.settings.openClientCertificateSettings();
    }
  }
  certificatePanelClosed(): void {
    this.workspaceContent.focus();
  }
  @observable automationEnabledCount = 0;
  @observable automationEnabledLabel = "";
  @observable enabledScriptCount = 0;
  private scriptGeneration = 0;
  private updateAutomationBadge(): void {
    const activity = automationActivity(this.autoresponseState, this.enabledScriptCount);
    this.automationEnabledCount = activity.total;
    this.automationEnabledLabel = activity.label;
  }
  onScriptActivity(event: CustomEvent<{ generation: number; activeCount: number }>): void {
    if (event.detail.generation < this.scriptGeneration) {
      return;
    }
    this.scriptGeneration = event.detail.generation;
    this.enabledScriptCount = event.detail.activeCount;
    this.updateAutomationBadge();
  }
  @observable errorTitle = initialState.errorTitle;
  @observable errorMessage = initialState.errorMessage;
  errorDialog!: HTMLDialogElement;
  workspaceContent!: HTMLElement;
  private operationErrors: OperationError[] = [];
  async onOperationError(event: CustomEvent<OperationError>): Promise<void> {
    event.stopPropagation();
    await this.enqueueOperationError(event.detail);
  }
  private async enqueueOperationError(error: OperationError): Promise<void> {
    this.operationErrors.push(error);
    if (this.operationErrors.length === 1) {
      await this.showOperationError();
    }
  }
  private async showOperationError(): Promise<void> {
    const error = this.operationErrors[0];
    if (!error || !this.isConnected) {
      return;
    }
    this.errorTitle = error.title;
    this.errorMessage = error.message;
    await this.$whenRendered();
    this.errorDialog.showModal();
  }
  closeOperationError(): void {
    this.errorDialog.close();
  }
  async operationErrorClosed(): Promise<void> {
    if (this.errorDialog.open) {
      return;
    }
    this.operationErrors.shift()?.resolve();
    this.errorTitle = "";
    this.errorMessage = "";
    await this.showOperationError();
  }
  dismissDiagnostic(): void {
    this.diagnosticText = "";
    this.workspaceContent.focus();
  }
  @observable passwordTitle = "Capture password";
  @observable passwordConfirm = false;
  @observable passwordVisible = false;
  @observable passwordError = "";
  passwordDialog!: HTMLDialogElement;
  passwordForm!: HTMLFormElement;
  private passwordRequest: TracePasswordPrompt | null = null;
  onTracePasswordRequest(event: CustomEvent<TracePasswordPrompt>): void {
    event.stopPropagation();
    if (this.passwordRequest) {
      event.detail.resolve(null);
      return;
    }
    this.passwordRequest = event.detail;
    this.passwordTitle = event.detail.title;
    this.passwordConfirm = event.detail.confirm;
    this.passwordError = event.detail.message;
    this.passwordVisible = false;
    this.passwordForm.reset();
    this.setPasswordInputType(false);
    this.passwordDialog.showModal();
    (this.passwordForm.elements.namedItem("password") as HTMLInputElement).focus();
  }
  submitTracePassword(event: Event): void {
    event.preventDefault();
    const password = (this.passwordForm.elements.namedItem("password") as HTMLInputElement).value;
    if (
      this.passwordConfirm &&
      password !==
        (this.passwordForm.elements.namedItem("confirmPassword") as HTMLInputElement).value
    ) {
      this.passwordError = "The passwords do not match.";
      return;
    }
    const request = this.passwordRequest;
    this.passwordRequest = null;
    this.passwordForm.reset();
    this.passwordDialog.close();
    request?.resolve(password);
  }
  cancelTracePassword(): void {
    this.passwordDialog.close();
  }
  tracePasswordClosed(): void {
    if (this.passwordDialog.open) {
      return;
    }
    const request = this.passwordRequest;
    this.passwordRequest = null;
    this.passwordForm.reset();
    this.passwordError = "";
    this.passwordVisible = false;
    request?.resolve(null);
  }
  setPasswordVisible(event: Event): void {
    this.passwordVisible = (event.target as HTMLInputElement).checked;
    this.setPasswordInputType(this.passwordVisible);
  }
  private setPasswordInputType(visible: boolean): void {
    for (const name of ["password", "confirmPassword"]) {
      (this.passwordForm.elements.namedItem(name) as HTMLInputElement).type = visible
        ? "text"
        : "password";
    }
  }

  @observable viewerMode = false;
  @attr({ attribute: "data-theme" }) theme: ProductState["preferences"]["theme"] = "system";
  @observable activeView: ViewName = initialState.activeView as ViewName;
  @observable loadedWorkspaces = initialState.loadedWorkspaces;
  @observable currentNavigation: Record<string, string> = initialState.currentNavigation;
  @observable lifecycleLabel = initialState.lifecycleLabel;
  @observable lifecycleKind = initialState.lifecycleKind;
  @observable listener = initialState.listener;
  @observable listenerOnAllInterfaces = initialState.listenerOnAllInterfaces;
  @observable configureSystemProxy = initialState.configureSystemProxy;
  @observable activeRoutingMode: AppStatus["routingMode"] = initialState.activeRoutingMode;
  @observable routingLabel = initialState.routingLabel;
  @observable routingSavePending = initialState.routingSavePending;
  routingSelect!: HTMLSelectElement;
  @observable processScopeLabel = initialState.processScopeLabel;
  @observable httpsModeLabel = initialState.httpsModeLabel;
  @observable unresolvedProcessLabel = initialState.unresolvedProcessLabel;
  @observable tunnelStartAvailable = initialState.tunnelStartAvailable;
  @observable noticeTunnelStart = initialState.noticeTunnelStart;
  private certificateUnavailable = true;
  @observable diagnosticText = initialState.diagnosticText;
  @observable proxyReady = initialState.proxyReady;
  @observable settingsBusy = initialState.settingsBusy;
  @observable noticeVisible = initialState.noticeVisible;
  @observable noticeTitleText = initialState.noticeTitleText;
  @observable noticeMessageText = initialState.noticeMessageText;
  @observable noticeActionLabel = initialState.noticeActionLabel;
  @observable selection: SelectedResponse | null = initialState.selection;
  @observable autoresponseState: AutomationStatus | null = null;
  @observable autoresponsePending = false;
  @observable workspace = defaultWorkspace();
  @observable proxyPending = "";
  @observable pausedCount = 0;
  breakpoints?: BreakpointWorkspace;
  private breakpointPoll: number | undefined;
  private breakpointReading = false;
  private breakpointRefreshPending = false;
  onBreakpointState(event: CustomEvent<{ count: number; paused: BreakpointPauseSummary[] }>): void {
    window.clearTimeout(this.breakpointPoll);
    this.updateBreakpointState(event.detail.paused, event.detail.count);
  }
  private updateBreakpointState(paused: BreakpointPauseSummary[], count = paused.length): void {
    this.pausedCount = count;
    this.traffic.updatePausedTraffic([...new Set(paused.map((item) => item.exchangeId))]);
  }
  private refreshBreakpointStatus(): void {
    if (this.breakpoints) {
      void this.breakpoints.refreshAfterStatus();
    } else {
      void this.refreshBreakpointsBeforeMount();
    }
  }
  private async refreshBreakpointsBeforeMount(): Promise<void> {
    window.clearTimeout(this.breakpointPoll);
    if (this.viewerMode || this.loadedWorkspaces.breakpoints || !this.traffic) {
      return;
    }
    if (this.breakpointReading) {
      this.breakpointRefreshPending = true;
      return;
    }
    let attached = false;
    this.breakpointReading = true;
    try {
      const status = await invoke<BreakpointStatus>("breakpoint_status");
      if (this.isConnected && !this.loadedWorkspaces.breakpoints) {
        attached = status.enabled;
        this.updateBreakpointState(status.paused);
      }
    } catch {
      // A background status failure keeps the last confirmed pause state.
    } finally {
      this.breakpointReading = false;
      const refreshPending = this.breakpointRefreshPending;
      this.breakpointRefreshPending = false;
      if (this.isConnected && !this.loadedWorkspaces.breakpoints && refreshPending) {
        void this.refreshBreakpointsBeforeMount();
      } else if (
        this.isConnected &&
        !this.loadedWorkspaces.breakpoints &&
        (attached || this.lifecycleKind === "running")
      ) {
        this.breakpointPoll = window.setTimeout(
          () => void this.refreshBreakpointsBeforeMount(),
          1000,
        );
      }
    }
  }
  @observable navigationExpanded = "true";
  traffic!: TrafficWorkspace;
  @observable capturedPreviewState: { controller: TrafficWorkspace } | null = null;
  capturedPreviewSurface!: CapturedPreview;
  onPreviewStateChange(): void {
    this.capturedPreviewState = { controller: this.traffic };
  }
  settings!: SettingsWorkspace;
  automation!: AutomationWorkspace;
  composer!: ComposerWorkspace;
  get updates(): AppUpdates {
    return this.settings.aboutUpdates;
  }
  @observable updateToolbarVisible = initialState.updateToolbarVisible;
  @observable updateToolbarLabel = initialState.updateToolbarLabel;
  onUpdateState(event: CustomEvent<UpdateStatus>): void {
    const status = event.detail;
    const track = status.channel === "Canary" ? "Canary" : "Stable";
    this.updateToolbarVisible = Boolean(
      (status.version && !status.suppressed) ||
      status.scheduled ||
      ["downloading", "ready", "installing"].includes(status.phase),
    );
    this.updateToolbarLabel = status.scheduled
      ? `${track} update on exit`
      : status.phase === "downloading"
        ? `Downloading ${track} update…`
        : status.phase === "ready"
          ? `${track} update ready`
          : status.phase === "installing"
            ? `Installing ${track} update…`
            : `${track} update available`;
  }
  openAbout(): void {
    this.settings.showSettingsSection("about");
    this.activateView("settings");
  }
  updateDraftDialog!: HTMLDialogElement;
  @observable updateDraftSummary = initialState.updateDraftSummary;
  private installPending = false;
  private resolveUpdateDrafts: ((proceed: boolean) => void) | undefined;
  async onInstallUpdate(event: CustomEvent<{ reopen: boolean }>): Promise<void> {
    if (this.installPending) {
      return;
    }
    this.installPending = true;
    try {
      const dirty = [
        this.composer?.composerDirty ? "Composer" : "",
        this.settings?.settingsDirty ? "Preferences" : "",
        this.settings?.connectionDirty ? "Connection settings" : "",
        this.settings?.clientCertificates?.certificateSettingsDirty ? "Client certificates" : "",
        this.automation?.draftDirty ? "Saved responses" : "",
        this.automation?.headerRulesEditor?.hrDirty ? "Header changes" : "",
        this.automation?.responseTextEditor?.hrDirty ? "Response text replacements" : "",
        this.automation?.userAgentOverrides?.uaDirty ? "UA headers" : "",
        this.automation?.scriptAuthoring?.editorLoaded &&
        this.automation.scriptAuthoring.scriptDirty
          ? "Scripts"
          : "",
      ].filter(Boolean);
      if (dirty.length) {
        this.updateDraftSummary = `There are unsaved changes in ${dirty.join(", ")}. Installing will close Transmog and discard those drafts. Keep working to save them first.`;
        const proceed = await new Promise<boolean>((resolve) => {
          this.resolveUpdateDrafts = resolve;
          this.updateDraftDialog.showModal();
        });
        if (!proceed) {
          return;
        }
      }
      this.settings.showSettingsSection("about");
      await this.activateView("settings");
      await this.updates.install(event.detail.reopen);
      await this.settings.refreshStatus();
    } finally {
      this.installPending = false;
    }
  }
  resolveUpdateDraftsChoice(proceed: boolean): void {
    this.updateDraftDialog.close();
    this.resolveUpdateDrafts?.(proceed);
    this.resolveUpdateDrafts = undefined;
  }
  cancelUpdateDrafts(event: Event): void {
    event.preventDefault();
    this.resolveUpdateDraftsChoice(false);
  }
  checkUpdates(): void {
    this.openAbout();
    void this.updates.check(true);
  }
  private noticeAction: NoticeAction = null;
  private certificateReadinessNotice = false;
  private dismissedCertificateNotice = false;
  private navigationGeneration = 0;
  private workspaceTouched = false;
  @observable workspaceLoaded = false;
  private saveTimer: number | undefined;
  private saving = false;
  private saveAgain = false;
  private readonly inspectorShortcut = (event: KeyboardEvent): void => {
    // Reserve the layout command before list/button Enter handlers; editors get first refusal.
    if (this.activeView === "traffic" && !isTextEditing(event)) {
      this.traffic.inspectorKeyboard(event);
    }
  };
  private readonly debuggerShortcut = (event: KeyboardEvent): void => {
    debuggerToggleKey(event, () => this.toggleDebugger());
  };
  private readonly shortcutListener = (event: KeyboardEvent): void => {
    // Let dialogs own their input before handling application commands.
    if (event.composedPath().some((node) => node instanceof HTMLDialogElement && node.open)) {
      return;
    }
    if (
      this.activeView === "composer" &&
      !event.defaultPrevented &&
      !event.isComposing &&
      event.key === "ArrowLeft" &&
      event.altKey &&
      !event.ctrlKey &&
      !event.metaKey &&
      !event.shiftKey &&
      !this.composer?.querySelector("dialog[open], :popover-open") &&
      !event
        .composedPath()
        .some((node) => node instanceof HTMLElement && node.matches(":popover-open"))
    ) {
      event.preventDefault();
      if (!event.repeat) {
        this.composer?.returnToTraffic();
      }
      return;
    }
    if (
      !this.viewerMode &&
      !event.defaultPrevented &&
      !event.isComposing &&
      event.ctrlKey &&
      event.altKey &&
      event.key.toLowerCase() === "w" &&
      !this.workspaceDialog?.open &&
      !isTextEditing(event)
    ) {
      event.preventDefault();
      if (!event.repeat) {
        this.showWorkspaceSwitcher();
      }
      return;
    }
    if (
      event.defaultPrevented ||
      event.isComposing ||
      !(event.ctrlKey || event.metaKey) ||
      event.altKey
    ) {
      return;
    }
    if (this.activeView === "traffic" && this.traffic.inspectorKeyboard(event)) {
      return;
    }
    const key = event.key.toLowerCase();
    if (event.shiftKey && key !== "f") {
      return;
    }
    const traffic = this.activeView === "traffic";
    if (
      !["n", "o"].includes(key) &&
      !(key === "w" && this.viewerMode) &&
      !(key === "," && !this.viewerMode) &&
      !(traffic && ["f", "s"].includes(key))
    ) {
      return;
    }
    event.preventDefault();
    if (event.repeat) {
      return;
    }
    if (key === "n") {
      void this.traffic.openViewer();
    } else if (key === "w") {
      void this.closeViewer();
    } else if (key === "o") {
      void this.importTraffic();
    } else if (key === ",") {
      void this.openSettings();
    } else if (key === "s") {
      this.traffic.showSaveTrace();
    } else if (key === "f") {
      void this.traffic.focusSearch(event.shiftKey);
    }
  };
  private async importTraffic(): Promise<void> {
    const switching = this.activeView !== "traffic";
    if (await this.activateView("traffic")) {
      if (switching) {
        this.traffic.filesMenuButton.focus();
      }
      await this.traffic.openSavedTrace(false);
    }
  }
  private async openSettings(): Promise<void> {
    if (await this.activateView("settings")) {
      this.workspaceContent.focus();
    }
  }
  private async closeViewer(): Promise<void> {
    try {
      await invoke("close_trace_window");
    } catch (error: unknown) {
      this.diagnosticText = "Viewer could not be closed: " + describeError(error);
    }
  }
  workspaceChanged(): void {
    this.navigationExpanded = this.workspace.sidebarCollapsed ? "false" : "true";
  }
  connectedCallback(): void {
    super.connectedCallback();
    void this.watchDebuggerAccess();
    void listenInWindow<[string, boolean, boolean]>("capture-request", (event) => {
      const [id, reveal, utc] = event.payload;
      void this.followCaptureRequest(id, reveal, utc);
    })
      .then((unlisten) => {
        if (this.isConnected) {
          this.captureRequestListener = unlisten;
        } else {
          unlisten();
        }
      })
      .catch((error) => {
        this.diagnosticText = describeError(error);
      });
    document.addEventListener("keydown", this.debuggerShortcut, true);
    void listenInWindow<string>("debugger-placement", (event) => {
      this.debuggerPlacement = event.payload;
      this.debuggerDocked = event.payload === "bottom" || event.payload === "right";
      if (event.payload === "closed") {
        this.debuggerButtonLabel = "Debugger";
      }
    })
      .then((unlisten) => {
        if (this.isConnected) {
          this.debuggerListener = unlisten;
        } else {
          unlisten();
        }
      })
      .catch((error) => {
        this.diagnosticText = describeError(error);
      });
    void listenInWindow<number>("debugger-paused", (event) => {
      this.debuggerButtonLabel = event.payload ? `Debugger · ${event.payload} paused` : "Debugger";
    })
      .then((unlisten) => {
        if (this.isConnected) {
          this.debuggerPauseListener = unlisten;
        } else {
          unlisten();
        }
      })
      .catch((error) => {
        this.diagnosticText = describeError(error);
      });
    this.addEventListener("keydown", this.inspectorShortcut, true);
  }
  protected hydratedCallback(): void {
    this.onPreviewStateChange();
    if (!this.viewerMode) {
      void listenInWindow("workspace-retention-changed", () => {
        void this.refreshNamedWorkspaces();
      })
        .then((listener) => {
          if (this.isConnected) {
            this.workspaceRetentionListener = listener;
            void this.refreshNamedWorkspaces();
          } else {
            listener();
          }
        })
        .catch(() => {
          void this.refreshNamedWorkspaces();
        });
      void listen("workspace-routing-changed", () => {
        void this.refreshStatus();
        void this.refreshNamedWorkspaces();
      })
        .then((listener) => {
          if (this.isConnected) {
            this.workspaceRoutingListener = listener;
          } else {
            listener();
          }
        })
        .catch(() => {});
    }
    document.addEventListener("keydown", this.shortcutListener);
    if (this.viewerMode) {
      void invoke<ProductState>("product_state")
        .then((state) =>
          this.onPreferences(
            new CustomEvent("preferences-changed", {
              detail: { theme: state.preferences.theme, workspace: state.workspace },
            }),
          ),
        )
        .catch((error) => {
          this.diagnosticText = describeError(error);
        });
    } else {
      void this.refreshAutoresponses();
      void listenInWindow("breakpoint-rules-restored", () => this.refreshBreakpointStatus())
        .then((unlisten) => {
          if (!this.isConnected) {
            unlisten();
            return;
          }
          this.breakpointRestoreListener = unlisten;
          this.refreshBreakpointStatus();
        })
        .catch(() => {
          if (this.isConnected) {
            this.refreshBreakpointStatus();
          }
        });
    }
  }
  async openMainWindow(): Promise<void> {
    try {
      await invoke("open_main_window");
    } catch (error: unknown) {
      this.diagnosticText = "Main window could not be opened: " + describeError(error);
    }
  }
  onAutomationState(event: CustomEvent<AutomationStatus>): void {
    if (!this.autoresponseState || event.detail.generation >= this.autoresponseState.generation) {
      this.autoresponseState = event.detail;
    }
    const status = event.detail;
    if (
      status.scriptGeneration !== undefined &&
      status.activeScripts !== undefined &&
      status.scriptGeneration >= this.scriptGeneration
    ) {
      this.scriptGeneration = status.scriptGeneration;
      this.enabledScriptCount = status.activeScripts;
    }
    this.updateAutomationBadge();
  }
  private async refreshAutoresponses(): Promise<void> {
    try {
      this.onAutomationState(
        new CustomEvent("automation-state-change", {
          detail: await invoke<AutomationStatus>("automation_status"),
        }),
      );
    } catch (error: unknown) {
      this.diagnosticText = "Autoresponse state could not be loaded: " + describeError(error);
    }
  }
  async toggleAutoresponses(): Promise<void> {
    if (this.autoresponsePending) {
      return;
    }
    this.autoresponsePending = true;
    try {
      const current =
        this.autoresponseState ?? (await invoke<AutomationStatus>("automation_status"));
      const status = await invoke<AutomationStatus>("set_autoresponses_enabled", {
        enabled: !(current.autoresponsesEnabled ?? true),
        generation: current.generation,
      });
      this.onAutomationState(new CustomEvent("automation-state-change", { detail: status }));
      if (status.generation === this.autoresponseState?.generation) {
        this.diagnosticText = status.autoresponsesEnabled
          ? "Saved responses resumed for new requests."
          : "Saved responses paused. Individual rule states are preserved.";
      }
    } catch (error: unknown) {
      this.diagnosticText = "Saved response switch failed: " + describeError(error);
      await this.refreshAutoresponses();
    } finally {
      this.autoresponsePending = false;
    }
  }

  activeViewChanged(): void {
    this.diagnosticText = "";
    this.currentNavigation = Object.fromEntries(
      Object.keys(initialState.currentNavigation).map((view) => [
        view,
        view === this.activeView ? "page" : "false",
      ]),
    );
  }

  onDiagnostic(event: CustomEvent<string>): void {
    const views: Record<string, string> = {
      "traffic-workspace": "traffic",
      "automation-workspace": "automation",
      "composer-workspace": "composer",
      "capture-workspace": "captures",
      "breakpoint-workspace": "breakpoints",
      "settings-workspace": "settings",
    };
    const source = event
      .composedPath()
      .map((node) => (node instanceof HTMLElement ? views[node.localName] : undefined))
      .find(Boolean);
    if (source === "traffic" && event.detail === this.traffic.sessionText) {
      return;
    }
    if (!source || source === this.activeView) {
      this.diagnosticText = event.detail;
    }
  }
  onNotice(event: CustomEvent<Notice>): void {
    this.presentNotice(event.detail);
  }
  private presentNotice(notice: Notice, certificateReadiness = false): void {
    this.certificateReadinessNotice = certificateReadiness;
    this.noticeTitleText = notice.title;
    this.noticeMessageText = notice.message;
    this.noticeActionLabel = notice.actionLabel ?? "";
    this.noticeAction = notice.action;
    this.noticeTunnelStart = notice.action === "setup-ca" || notice.action === "reset-ca";
    this.noticeVisible = true;
  }
  onStatus(event: CustomEvent<AppStatus>): void {
    this.applyStatus(event.detail);
  }
  onCertificateState(
    event: CustomEvent<{ unavailable: boolean; notice: Notice | null; showStartBlock: boolean }>,
  ): void {
    const { unavailable, notice, showStartBlock } = event.detail;
    this.certificateUnavailable = unavailable;
    this.updateTunnelStart();
    const setupSucceeded =
      this.noticeAction === "start-proxy" || this.noticeAction === "certificate-settings";
    if (this.noticeVisible && !this.certificateReadinessNotice && !(notice && setupSucceeded)) {
      return;
    }
    if (notice && (!this.dismissedCertificateNotice || showStartBlock || setupSucceeded)) {
      this.presentNotice(notice, true);
    } else if (this.certificateReadinessNotice) {
      this.dismissNotice();
    }
  }
  private updateTunnelStart(): void {
    this.tunnelStartAvailable =
      this.certificateUnavailable && ["stopped", "failed"].includes(this.lifecycleKind);
  }
  async startHttpsTunnels(): Promise<void> {
    if (this.routingSavePending || this.settingsBusy) {
      return;
    }
    await this.settings.startHttpsTunnels();
  }
  onCaptureStatus(event: CustomEvent<AppStatus>): void {
    event.stopPropagation();
    this.settings.acceptAppStatus(event.detail);
  }
  private applyStatus(status: AppStatus): void {
    const previous = this.lifecycleKind;
    this.lifecycleLabel =
      status.lifecycle === "draining" ? status.summary : lifecycleLabel(status.lifecycle);
    this.lifecycleKind = status.lifecycle;
    if (previous !== this.lifecycleKind) {
      this.refreshBreakpointStatus();
    }
    this.listener = status.listener ? proxyClientAddress(status.listener) : "Not listening";
    this.listenerOnAllInterfaces = listensOnAllInterfaces(status.listener);
    this.activeRoutingMode = status.routingMode ?? null;
    this.updateRoutingLabel();
    const policy = status.processInspection ?? { mode: "all", include: [], exclude: [] };
    const count = policy.mode === "only" ? policy.include.length : policy.exclude.length;
    this.processScopeLabel =
      policy.mode === "all"
        ? "All processes"
        : policy.mode === "only"
          ? `${count} ${count === 1 ? "process" : "processes"}`
          : `All except ${count}`;
    this.httpsModeLabel = status.httpsDecryption === false ? "HTTPS tunnels" : "";
    this.unresolvedProcessLabel = status.unresolvedProcessConnections
      ? `${status.unresolvedProcessConnections} connections bypassed: process unknown.`
      : "";
    this.updateTunnelStart();
    if (status.hostRestorePending) {
      this.diagnosticText = "Windows proxy restoration is pending.";
    } else {
      if (this.diagnosticText === "Windows proxy restoration is pending.") {
        this.diagnosticText = "";
      }
      if (this.noticeAction === "recover-proxy") {
        this.dismissNotice();
      }
    }
  }
  onPreferences(
    event: CustomEvent<{
      theme: ProductState["preferences"]["theme"];
      workspace?: WorkspacePreferences;
    }>,
  ): void {
    this.theme = event.detail.theme;
    if (!this.workspaceLoaded && !this.workspaceTouched) {
      this.workspace = normalizeWorkspace(event.detail.workspace);
    } else if (!this.workspaceLoaded && event.detail.workspace) {
      this.workspace = {
        ...this.workspace,
        responseSetGuide: event.detail.workspace.responseSetGuide ?? "not-offered",
      };
    }
    this.workspaceLoaded = true;
  }
  onProxyOperation(event: CustomEvent<string>): void {
    this.proxyPending = event.detail;
  }
  onRoutingChanged(event: CustomEvent<boolean>): void {
    this.configureSystemProxy = event.detail;
    this.routingSelect.value = event.detail ? "system" : "manual";
    this.updateRoutingLabel();
  }
  private updateRoutingLabel(): void {
    const routing = this.activeRoutingMode ?? (this.configureSystemProxy ? "system" : "manual");
    this.routingLabel = routing === "system" ? "System proxy" : "Manual proxy";
  }
  async changeRouting(event: Event): Promise<void> {
    const select = event.target as HTMLSelectElement;
    if (this.routingSavePending || this.proxyPending) {
      return;
    }
    this.routingSavePending = true;
    try {
      await this.settings.saveProxyRouting(select.value === "system");
    } catch (error: unknown) {
      select.value = this.configureSystemProxy ? "system" : "manual";
      this.diagnosticText = `Proxy routing could not be saved. ${describeError(error)}`;
    } finally {
      this.routingSavePending = false;
    }
  }
  async toggleProxy(): Promise<void> {
    await this.settings.ready;
    if (this.routingSavePending) {
      return;
    }
    if (this.lifecycleKind === "running") {
      await this.settings.stopProxy();
    } else {
      await this.settings.startProxy();
    }
  }
  toggleNavigation(): void {
    this.changeWorkspace({ sidebarCollapsed: !this.workspace.sidebarCollapsed });
  }
  onWorkspaceChange(
    event: CustomEvent<{ patch: Partial<WorkspacePreferences>; committed?: boolean }>,
  ): void {
    this.changeWorkspace(event.detail.patch, event.detail.committed !== false);
  }
  private changeWorkspace(patch: Partial<WorkspacePreferences>, committed = true): void {
    this.workspaceTouched = true;
    this.workspace = { ...this.workspace, ...patch };
    if (!committed) {
      return;
    }
    window.clearTimeout(this.saveTimer);
    this.saveTimer = window.setTimeout(() => {
      void this.saveWorkspace();
    }, 250);
  }
  resetWorkspace(): void {
    this.changeWorkspace({
      ...defaultWorkspace(),
      responseSetGuide: this.workspace.responseSetGuide,
    });
  }
  private async saveWorkspace(): Promise<void> {
    this.saveAgain = true;
    if (this.saving) {
      return;
    }
    this.saving = true;
    try {
      while (this.saveAgain && this.isConnected) {
        this.saveAgain = false;
        await invoke<WorkspacePreferences>("save_workspace_preferences", {
          preferences: this.workspace,
        });
      }
    } catch (error: unknown) {
      this.diagnosticText = "Layout could not be saved: " + describeError(error);
    } finally {
      this.saving = false;
    }
  }
  async copyListener(): Promise<void> {
    if (this.listener === "Not listening") {
      return;
    }
    try {
      await navigator.clipboard.writeText(this.listener);
      this.diagnosticText = "Proxy address copied.";
    } catch {
      this.diagnosticText = "Select and copy the proxy address shown in the header.";
    }
  }
  onProxyReady(): void {
    this.proxyReady = true;
  }
  onSettingsBusy(event: CustomEvent<boolean>): void {
    this.settingsBusy = event.detail;
  }
  onSelection(event: CustomEvent<SelectedResponse | null>): void {
    this.selection = event.detail;
  }
  onMcpSelection(event: CustomEvent<{ provide(ids: string[]): void }>): void {
    event.detail.provide(this.traffic.selectedTrafficIds());
  }
  async openMcpSettings(): Promise<void> {
    if (await this.activateView("settings")) {
      this.settings.showSettingsSection("integrations");
    }
  }
  async onNavigate(event: CustomEvent<ViewName>): Promise<void> {
    if (event.detail === "settings") {
      await this.openConnectionSettings();
      return;
    }
    if (event.detail === "traffic" && this.activeView === "composer") {
      const focus = this.traffic.trackNavigationFocus();
      try {
        if ((await this.activateView("traffic")) && focus.unchanged()) {
          await this.traffic.focusTraffic("viewport");
        }
      } finally {
        focus.dispose();
      }
      return;
    }
    await this.activateView(event.detail);
  }
  async openTrafficFiles(): Promise<void> {
    if (await this.activateView("traffic")) {
      this.traffic.filesMenuButton.focus();
      this.traffic.filesMenuButton.click();
    }
  }
  async onTraceImport(event: CustomEvent<{ paths: string[] }>): Promise<void> {
    event.stopPropagation();
    if (await this.activateView("traffic")) {
      await this.traffic.importPaths(event.detail.paths);
    }
  }
  showView(event: Event): void {
    event.preventDefault();
    const view = (event.currentTarget as HTMLAnchorElement).dataset.view;
    if (
      view &&
      ["traffic", "breakpoints", "automation", "composer", "captures", "settings"].includes(view)
    ) {
      void this.activateView(view as ViewName);
    }
  }

  private async activateView(
    view: ViewName,
    canActivate = () => true,
    beforeActivate?: (current: () => boolean) => Promise<boolean>,
  ): Promise<boolean> {
    if (this.viewerMode && view !== "traffic" && view !== "composer") {
      return false;
    }
    const generation = ++this.navigationGeneration;
    const current = () =>
      generation === this.navigationGeneration && this.isConnected && canActivate();
    try {
      if (view in loaders) {
        await loaders[view as keyof typeof loaders]();
      }
      if (!current()) {
        return false;
      }
      if (view in loaders) {
        this.loadedWorkspaces = { ...this.loadedWorkspaces, [view]: true };
      }
      if (beforeActivate) {
        await this.$whenRendered();
        if (!current() || !(await beforeActivate(current)) || !current()) {
          return false;
        }
      }
      this.activeView = view;
      await this.$whenRendered();
      return current();
    } catch (error: unknown) {
      if (current()) {
        this.diagnosticText = "Workspace could not be loaded: " + describeError(error);
      }
      return false;
    }
  }
  async openExtensionDebugger(
    event: CustomEvent<{ extensionId: string; visualizerId: string }>,
  ): Promise<void> {
    if (await this.activateView("traffic")) {
      await this.traffic.reviewExtensionDebugger(
        event.detail.extensionId,
        event.detail.visualizerId,
      );
    }
  }

  async startProxy(event?: Event): Promise<void> {
    event?.preventDefault();
    await this.settings.ready;
    await this.settings.startProxy();
  }
  async stopProxy(): Promise<void> {
    await this.settings.ready;
    await this.settings.stopProxy();
  }
  private statusRefreshRevision = 0;
  async refreshStatus(): Promise<void> {
    const revision = ++this.statusRefreshRevision;
    await this.settings.ready;
    const error = await this.settings.refreshStatus();
    if (!this.isConnected || revision !== this.statusRefreshRevision) {
      return;
    }
    if (error) {
      this.diagnosticText = error;
    } else if (this.diagnosticText !== "Windows proxy restoration is pending.") {
      this.diagnosticText = "Proxy " + this.lifecycleKind;
    }
  }
  runNoticeAction(): void {
    if (this.routingSavePending || this.settingsBusy) {
      return;
    }
    const action = this.noticeAction;
    this.dismissNotice();
    if (action === "settings") {
      void this.openConnectionSettings();
    } else if (action === "certificate-settings") {
      void this.openConnectionSettings(true);
    } else if (action === "setup-ca") {
      void this.settings.setupCa();
    } else if (action === "reset-ca") {
      void this.settings.resetCa();
    } else if (action === "start-proxy") {
      void this.startProxy();
    } else if (action === "https-settings") {
      void this.openHttpsSettings();
    } else if (action === "recover-proxy") {
      void this.settings.recoverProxy();
    }
  }
  async openConnectionSettings(certificate = false): Promise<void> {
    if (await this.activateView("settings")) {
      if (certificate) {
        await this.settings.openInterceptionCertificate();
      } else {
        this.settings.showSettingsSection("connection");
      }
    }
  }
  private async openHttpsSettings(): Promise<void> {
    if (await this.activateView("settings")) {
      await this.settings.openHttpsSettings();
    }
  }
  dismissNotice(rememberCertificate = false): void {
    if (rememberCertificate && this.certificateReadinessNotice) {
      this.dismissedCertificateNotice = true;
    }
    this.certificateReadinessNotice = false;
    this.noticeAction = null;
    this.noticeVisible = false;
  }
  async onTrafficRule(event: CustomEvent<TrafficRuleRequest>): Promise<void> {
    event.stopPropagation();
    if (!this.viewerMode && (await this.activateView("automation"))) {
      await this.automation.beginRule(event.detail);
    }
  }
  async onTrafficBreakpoint(event: CustomEvent<BreakpointRuleDraft>): Promise<void> {
    event.stopPropagation();
    const intent = capturePresentationIntent(this);
    try {
      if (await this.activateView("breakpoints", intent.current)) {
        await this.breakpoints?.openRule(event.detail);
      }
    } finally {
      intent.dispose();
    }
  }
  async onPausedTraffic(event: CustomEvent<string>): Promise<void> {
    event.stopPropagation();
    const intent = capturePresentationIntent(this);
    try {
      const activated = await this.activateView("breakpoints", intent.current, async (current) => {
        const workspace = this.breakpoints;
        const refreshed = await workspace?.refreshBreakpoints();
        if (!current()) {
          return false;
        }
        if (!refreshed || !workspace) {
          this.diagnosticText =
            workspace?.breakpointError || "Could not check whether the exchange is still paused.";
          return false;
        }
        if (!workspace.selectPaused(event.detail)) {
          this.diagnosticText = "This exchange is no longer paused.";
          return false;
        }
        return true;
      });
      if (activated) {
        await this.breakpoints?.focusSelectedPause();
      }
    } finally {
      intent.dispose();
    }
  }
  async onResponseText(event: CustomEvent<SelectedResponse>): Promise<void> {
    if (!this.viewerMode && (await this.activateView("automation"))) {
      await this.automation.beginTextEdit(event.detail);
    }
  }
  async onAutoResponse(event: CustomEvent<SelectedResponse>): Promise<void> {
    if (await this.activateView("automation")) {
      await this.automation.populateCapturedAutoResponse(
        event.detail.sessionId,
        event.detail.detail,
      );
    }
  }
  async onAutoResponseBatch(event: CustomEvent<string[]>): Promise<void> {
    if (await this.activateView("automation")) {
      await this.automation.beginBatch(event.detail);
    }
  }
  responseSetIntake!: ResponseSetIntake;
  @observable responseSetIntakeLoaded = initialState.responseSetIntakeLoaded;
  private intakeRevision = 0;
  async prefetchResponseSetIntake(event: Event): Promise<void> {
    event.stopPropagation();
    if (this.viewerMode || this.responseSetIntake?.intakeDialog?.open) {
      return;
    }
    const navigation = this.navigationGeneration;
    try {
      await loadResponseSetIntake();
      if (!this.isConnected || navigation !== this.navigationGeneration) {
        return;
      }
      this.responseSetIntakeLoaded = true;
      await this.$whenRendered();
      if (this.isConnected && navigation === this.navigationGeneration) {
        this.responseSetIntake?.$prefetch("intakeOpen");
      }
    } catch {
      // Activation will surface a failure if the picker remains unavailable.
    }
  }
  async onResponseSetIntake(event: CustomEvent<ResponseSetIntakeRequest>): Promise<void> {
    event.stopPropagation();
    if (this.viewerMode || this.responseSetIntake?.intakeSaving) {
      return;
    }
    const revision = ++this.intakeRevision,
      navigation = this.navigationGeneration,
      intent = capturePresentationIntent(this),
      current = () =>
        revision === this.intakeRevision &&
        navigation === this.navigationGeneration &&
        intent.current();
    try {
      await Promise.all([loaders.automation(), loadResponseSetIntake()]);
      if (!current()) {
        return;
      }
      if (!this.loadedWorkspaces.automation) {
        this.loadedWorkspaces = { ...this.loadedWorkspaces, automation: true };
      }
      this.responseSetIntakeLoaded = true;
      await this.$whenRendered();
      if (!current()) {
        return;
      }
    } catch (error) {
      if (current()) {
        this.diagnosticText = describeError(error);
      }
      return;
    } finally {
      intent.dispose();
    }
    await this.responseSetIntake.request(event.detail, {
      prepare: (id, current, movingRuleIds) =>
        this.automation.prepareResponseSetIntake(id, current, movingRuleIds),
      complete: (status) =>
        this.automation.onVariantStatus(new CustomEvent("set-status", { detail: status })),
    });
  }
  async onResponseSetOpen(event: CustomEvent<{ id: string }>): Promise<void> {
    event.stopPropagation();
    if (await this.activateView("automation")) {
      await this.automation.openResponseSet(new CustomEvent("set-open", { detail: event.detail }));
    }
  }
  private async followCaptureRequest(id: string, reveal: boolean, utc: boolean): Promise<void> {
    try {
      const activation = this.activateView("traffic");
      const navigation = this.navigationGeneration;
      const current = () =>
        this.isConnected &&
        navigation === this.navigationGeneration &&
        this.activeView === "traffic";
      if ((await activation) && current()) {
        await this.traffic.followCaptureRequest(id, reveal, current, utc);
      }
    } catch (error: unknown) {
      this.diagnosticText = describeError(error);
    }
  }

  async onSourceTraffic(event: CustomEvent<string>): Promise<void> {
    const focus = this.traffic.trackNavigationFocus();
    const activation = this.activateView("traffic");
    const navigation = this.navigationGeneration;
    const current = () =>
      this.isConnected && navigation === this.navigationGeneration && this.activeView === "traffic";
    try {
      if (!(await activation) || !current()) {
        return;
      }
      if (this.traffic.previewReportDialog.open) {
        this.traffic.closePreviewReport();
      }
      const canFocus = () => current() && focus.unchanged();
      if (!(await this.traffic.revealSession(event.detail, canFocus, current)) && current()) {
        await this.automation?.refreshSourceAvailability?.();
      }
    } finally {
      focus.dispose();
    }
  }
  private async revealDebuggerRequest(id: string): Promise<void> {
    try {
      if (await this.activateView("traffic")) {
        if (this.traffic.previewReportDialog.open) {
          this.traffic.closePreviewReport();
        }
        if (!(await this.traffic.revealSession(id))) {
          this.diagnosticText = "This request is no longer available.";
        }
      }
    } catch (error) {
      this.diagnosticText = describeError(error);
    }
  }
  onTrafficRefreshed(): void {
    if (this.activeView === "automation") {
      void this.automation.refreshSourceAvailability();
      this.automation.refreshUsageSoon();
    }
  }
  onPreviewOptions(): void {
    this.traffic.previewDraftDirty = Boolean(this.automation?.draftDirty);
  }
  previewPrerequisiteDialog!: HTMLDialogElement;
  @observable previewLookupFailed = initialState.previewLookupFailed;
  private previewRequest = 0;
  private previewReturnFocus: HTMLElement | null = null;
  private previewOrigin: ViewName = "automation";
  responseSetPagePicker!: ResponseSetPagePicker;
  onPreviewPageStatus(event: CustomEvent<AutomationStatus>): void {
    event.stopPropagation();
    this.automation.onVariantStatus(event);
  }
  async onPageAssociation(
    event: CustomEvent<{ id: string; isCurrent: () => boolean }>,
  ): Promise<void> {
    event.stopPropagation();
    const navigation = this.navigationGeneration,
      origin = this.activeView;
    await this.responseSetPagePicker.request(
      event.detail.id,
      this.selection?.sessionId ?? "",
      false,
      () =>
        this.isConnected &&
        navigation === this.navigationGeneration &&
        origin === this.activeView &&
        event.detail.isCurrent(),
    );
  }
  private async previewNamedSet(intent: ResponsePreviewIntent): Promise<void> {
    const request = ++this.previewRequest,
      navigation = this.navigationGeneration,
      origin = this.activeView;
    const current = () =>
      this.isConnected &&
      request === this.previewRequest &&
      navigation === this.navigationGeneration &&
      origin === this.activeView &&
      (intent.isCurrent?.() ?? true);
    const pageTarget = await this.responseSetPagePicker.request(
      intent.responseSetId!,
      this.selection?.sessionId ?? "",
      true,
      current,
    );
    if (!pageTarget || !current()) {
      return;
    }
    const prepared = await this.traffic.prepareRulePreview({ ...intent, pageTarget }, current);
    if (prepared && current()) {
      this.traffic.rememberPreviewFocus();
      prepared();
    }
  }
  showPreviewDiagnostics(): void {
    void this.traffic.showPreviewReport();
  }
  async onSavedDemoPreview(event: CustomEvent<SavedDemoPreviewIntent>): Promise<void> {
    event.stopPropagation();
    if (this.viewerMode || this.activeView !== "automation" || !event.detail.isCurrent()) {
      return;
    }
    await this.traffic.showSavedDemoPreview(event.detail.demo);
  }
  async onPreviewSource(
    event: CustomEvent<{ id: string; isCurrent: () => boolean }>,
  ): Promise<void> {
    event.stopPropagation();
    const origin = this.activeView;
    if (!event.detail.isCurrent() || !(await this.activateView("traffic"))) {
      return;
    }
    const focus = this.traffic.trackNavigationFocus();
    const navigation = this.navigationGeneration,
      current = () =>
        event.detail.isCurrent() &&
        navigation === this.navigationGeneration &&
        this.activeView === "traffic" &&
        focus.unchanged();
    try {
      const found = await this.traffic.revealSession(
        event.detail.id,
        () => current() && focus.unchanged(),
        current,
      );
      if (!current()) {
        return;
      }
      if (found) {
        const restore = focus.unchanged();
        this.traffic.closePreviewReport();
        if (restore) {
          await this.traffic.focusTraffic();
        }
      } else {
        this.traffic.previewReportError =
          "The source entry is no longer retained. Its resource decision remains in this report.";
        await this.activateView(origin);
      }
    } finally {
      focus.dispose();
    }
  }
  async onPagePreview(event: CustomEvent<ResponsePreviewIntent>): Promise<void> {
    event.stopPropagation();
    if (event.detail.responseSetId) {
      await this.previewNamedSet(event.detail);
      return;
    }
    const intent = event.detail,
      request = ++this.previewRequest,
      navigation = this.navigationGeneration,
      origin = this.activeView;
    const root = this.shadowRoot ?? this.getRootNode(),
      active = root instanceof ShadowRoot ? root.activeElement : document.activeElement;
    const focus = this.traffic.trackNavigationFocus();
    let canceled = false;
    const cancel = (e: Event) => {
      if (e instanceof KeyboardEvent && e.key !== "Escape") {
        return;
      }
      canceled = true;
    };
    root.addEventListener("keydown", cancel, true);
    root.addEventListener("input", cancel, true);
    root.addEventListener("change", cancel, true);
    const current = () =>
      this.isConnected &&
      request === this.previewRequest &&
      navigation === this.navigationGeneration &&
      origin === this.activeView &&
      !canceled &&
      focus.unchanged() &&
      (intent.isCurrent?.() ?? true);
    try {
      let prepared: (() => void) | null | undefined,
        failed = false;
      try {
        prepared = await this.traffic.prepareRulePreview(intent, current);
      } catch {
        failed = true;
      }
      if (!current()) {
        return;
      }
      if (prepared === undefined && !failed) {
        return;
      }
      if (!prepared) {
        this.previewReturnFocus = active instanceof HTMLElement ? active : null;
        this.previewOrigin = origin;
        this.previewLookupFailed = failed;
        await this.$whenRendered();
        if (!current()) {
          return;
        }
        this.previewPrerequisiteDialog.showModal();
        return;
      }
      // Preparation is read-only. Navigate only when a warning can be presented.
      if ((await this.activateView("traffic")) && request === this.previewRequest) {
        this.traffic.rememberPreviewFocus();
        prepared();
      }
    } finally {
      focus.dispose();
      root.removeEventListener("keydown", cancel, true);
      root.removeEventListener("input", cancel, true);
      root.removeEventListener("change", cancel, true);
    }
  }
  closePreviewPrerequisite(): void {
    this.previewPrerequisiteDialog.close();
  }
  previewPrerequisiteClosed(): void {
    if (this.previewPrerequisiteDialog.open) {
      return;
    }
    const target = this.previewReturnFocus;
    this.previewReturnFocus = null;
    if (
      this.activeView === this.previewOrigin &&
      target?.isConnected &&
      target.getClientRects().length
    ) {
      target.focus({ preventScroll: true });
    }
  }
  async previewGoToTraffic(): Promise<void> {
    this.previewReturnFocus = null;
    this.previewPrerequisiteDialog.close();
    if (await this.activateView("traffic")) {
      await this.traffic.focusTraffic();
    }
  }
  async onMatchedRule(
    event: CustomEvent<string | { id: string; isCurrent: () => boolean }>,
  ): Promise<void> {
    if (typeof event.detail === "string") {
      if (await this.activateView("automation")) {
        await this.automation.refreshAutomation();
        this.automation.showMatchedRule(event.detail);
      }
      return;
    }
    const request = event.detail;
    if (!request.isCurrent() || !(await this.activateView("automation"))) {
      return;
    }
    const navigation = this.navigationGeneration;
    let focus = this.traffic.trackNavigationFocus();
    const current = () =>
      request.isCurrent() &&
      navigation === this.navigationGeneration &&
      this.activeView === "automation" &&
      focus.unchanged();
    const confirmLeave = async () => {
      if (!current()) {
        return false;
      }
      // The destination is known before asking to leave a draft. Its owned
      // confirmation may move focus; resume watching for later work afterward.
      focus.dispose();
      const allowed = await this.automation.canLeaveEditor();
      focus = this.traffic.trackNavigationFocus();
      return allowed && current();
    };
    try {
      await this.automation.refreshAutomation();
      if (current()) {
        await this.automation.showMatchedRule(request.id, current, confirmLeave);
      }
    } finally {
      focus.dispose();
    }
  }
  async onReplay(event: CustomEvent<SessionDetail>): Promise<void> {
    if (await this.activateView("composer")) {
      await this.composer.populateRequest(event.detail);
    }
  }
  disconnectedCallback(): void {
    window.clearTimeout(this.breakpointPoll);
    this.workspaceRoutingListener?.();
    this.workspaceRetentionListener?.();
    this.breakpointRestoreListener?.();
    this.captureRequestListener?.();
    this.debuggerListener?.();
    this.debuggerPauseListener?.();
    this.debuggerAccessListener?.();
    this.debuggerNativeShortcut?.();
    this.debuggerAccessError?.();
    this.debuggerRequestListener?.();
    this.debuggerScriptsListener?.();
    document.removeEventListener("keydown", this.debuggerShortcut, true);
    this.removeEventListener("keydown", this.inspectorShortcut, true);
    document.removeEventListener("keydown", this.shortcutListener);
    window.clearTimeout(this.saveTimer);
    this.resolveUpdateDrafts?.(false);
    for (const error of this.operationErrors) {
      error.resolve();
    }
    this.operationErrors = [];
    super.disconnectedCallback();
  }
}

AppShell.define("app-shell");
