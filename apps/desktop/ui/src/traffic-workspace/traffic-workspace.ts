import "../portable-case/portable-case.js";
import "../netlog-diagnostics/netlog-diagnostics.js";
import { wallClock } from "../netlog-diagnostics/exploration.js";
import { requestTextSources } from "../capture-text/capture-text.js";
import type { CaptureTextSource } from "../capture-text/capture-text.js";
import "../netlog-archive-picker/netlog-archive-picker.js";
import type { NetlogArchivePicker } from "../netlog-archive-picker/netlog-archive-picker.js";
import type { NetlogDiagnostics } from "../netlog-diagnostics/netlog-diagnostics.js";
import type {
  NetlogNavigation,
  NetlogRequestContext,
  NetlogRequestLink,
} from "../netlog-diagnostics/models.js";
import {
  browserActivity,
  captureDetails,
  captureDisplayName,
  captureIsPartial,
  captureSourceOptions,
  hasOriginalNetlog,
  requestEvidence,
  withOriginalNetlogAvailability,
  reconcileClearedNetlog,
  type ClearedNetlog,
} from "./capture-details.js";
import {
  activeElement,
  captureFocus,
  captureFocusReturn,
  capturePresentationIntent,
  captureRenderScope,
  renderPresentation,
  trackScrollInput,
} from "../rendering.js";
import "../script-diagnostics/script-diagnostics.js";
import type { DeveloperEvidence } from "../script-diagnostics/models.js";
import type { SavedDemo } from "../saved-demo-models.js";
import "../action-submenu/action-submenu.js";
import { ActionSubmenu } from "../action-submenu/action-submenu.js";
import "../traffic-timeline/traffic-timeline.js";
import type { TrafficTimeline } from "../traffic-timeline/traffic-timeline.js";
import type { TrafficTimelineRow } from "../models.js";
import type { MessageInspector } from "../message-inspector/message-inspector.js";
import type { MessageSide } from "../message-side-switch/message-side-switch.js";
import type { PortableCase } from "../portable-case/portable-case.js";
import { bodyEditSummary } from "../text-edit-report.js";
import { responseEvidence } from "../response-evidence.js";
import "../incident-intake/incident-intake.js";

import type { IncidentIntake, IncidentWindow } from "../incident-intake/incident-intake.js";
import {
  timingView,
  type TimingRow,
  type TimelineRow,
  type TransportView,
  type WaterfallRow,
} from "../timings.js";
import { attr, observable } from "@microsoft/webui-framework";
import { Channel, invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { listenInWindow } from "../native-events.js";
import { WorkspaceElement } from "../workspace-element.js";
import type {
  ExperimentSelection,
  ExperimentPreviewPage,
  TrafficRuleKind,
  TrafficRuleRequest,
  SelectedResponse,
  ResponsePreviewIntent,
  AutomationStatus,
  ColumnId,
  Lifecycle,
  SessionSummary,
  HeaderColumn,
  HeaderColumnSearch,
  TrafficHeaderCell,
  SessionPage,
  TrafficView,
  SessionHint,
  SessionDetail,
  TrafficFilter,
  TrafficSort,
  ExtensionHighlight,
  WorkspacePreferences,
  RequestCommand,
  RequestCommandFormat,
} from "../models.js";
import {
  describeError,
  loadSessionDetail,
  clientResponseSource,
  asteriskRuleUnavailable,
  autoResponseUnavailableReason,
} from "../utilities.js";
import {
  rangeKind,
  rangeUnits,
  inclusiveRange,
  localDateTime,
  localDateTimeInput,
} from "../traffic-ranges.js";
import {
  extensionColumnKey,
  filterDimensions,
  fixedFilterChoices,
  filterValueKey,
  valueLabel,
  trafficFilterChips,
  columnDimension,
  canonicalFilterValue,
  hasFilterPresets,
  parseFilterValues,
  type FilterChoice,
  type FilterChip,
} from "../traffic-filters.js";
import type {
  TrafficDimension,
  TrafficFilterGroup,
  TrafficFilterValue,
  TrafficFacetPage,
  TrafficQuery,
  TrafficFavorite,
  TrafficFavoritesPage,
} from "../models.js";
import {
  formatDuration,
  lifetimeDescription,
  cellText,
  columnDefinitions,
  headerColumnKey,
  headerColumnLabel,
  validHeaderColumnName,
  defaultWorkspace,
  displayColumns,
  stateText,
  statusText,
  statusTone,
} from "../table-model.js";
import { ListSelection, isTextEditing } from "../list-selection.js";
import { VirtualList } from "../virtual-list.js";
import {
  TrafficClassifications,
  availableLabels,
  extensionFacets,
  rowHighlight,
  type ClassificationCell,
} from "../traffic-classifications.js";
import { caCurveNames } from "../models.js";
import initialState from "../initial-state.json";
import type { ComparisonOpen, ComparisonSubject, ScopeChoice } from "../comparison-models.js";
import type { CertificateInspector } from "../certificate-inspector/certificate-inspector.js";
import type {
  TraceMetadata,
  TraceImportResult,
  TraceImportProgress,
  TrafficSearchResult,
  TrafficSearchProgress,
  TrafficSearchEntry,
  TrafficSearchMatch,
  CapturedPageReport,
  PreviewRuleSnapshot,
} from "../models.js";

import { traceMarkers, type MarkerReview, type TraceMarker } from "../markers.js";
import { MeasuredMenu, menuAnchor, navigateMenu, type MenuPoint } from "../context-menu.js";
import {
  breakpointFromTrafficFilter,
  breakpointFromTrafficRow,
} from "../breakpoint-rules/traffic-draft.js";

type PickerOption = FilterChoice & {
  selected: boolean;
  countText: string;
  favorite: boolean;
  star: string;
  favoriteTip: string;
  checkLabel: string;
  reason: string;
};
type SavedOption = {
  key: string;
  label: string;
  value: TrafficFilterValue | null;
  condition: TrafficFavorite["condition"];
  selected: boolean;
  favorite: boolean;
  visible: boolean;
  star: string;
  favoriteTip: string;
  role: string;
  countText: string;
};
type ContextValue = { dimension: TrafficDimension; label: string; value: TrafficFilterValue };
type TrafficRemoval = {
  ids: string[];
  expiresAt?: number | undefined;
  clearUndoSeconds?: number | null | undefined;
};
type PendingTraceMetadata = { generation: number; traceId: string | undefined };
type PickerDraft = {
  values: TrafficFilterValue[];
  savedValues: TrafficFilterValue[];
  constraints: TrafficFilter[];
  authoredConditions: TrafficFilter[];
  mode: NonNullable<TrafficFilterGroup["selectionMode"]>;
  paste: string;
  input: string;
  operator: string;
  from: string;
  to: string;
  rangeUnit: string;
  rangeEnabled: boolean;
  originalTimeBounds: {
    from?: { text: string; value: string };
    to?: { text: string; value: string };
  };
  search: string;
  favoriteSearch: string;
  authoringOpen: boolean;
  authoringTouched: boolean;
  settingsOpen: boolean;
  settingsTouched: boolean;
  requirementsOpen: boolean;
  requirementsTouched: boolean;
};
type Column = ReturnType<typeof displayColumns>[number] & {
  sortDirection: string;
  sortArrow: string;
};
type Row = SessionSummary & {
  extensionCells: ClassificationCell[];
  highlight: string;
  extensionDescription: string;
  headerDisplayCells: Array<
    Omit<TrafficHeaderCell, "column"> & { key: string; title: string; empty: string }
  >;
  index: number;
  rowIndex: number;
  rowSize: string;
  loading: boolean;
  tone: string;
  selectionState: string;
  rowLabel: string;
  paused: boolean;
  markerLabel: string;
  activeStreamLabel: string;
  streamLabel: string;
  streamDisplay: string;
  streamAccessibleLabel: string;
  cells: Array<{
    id: ColumnId;
    text: string;
    title: string;
    pinned: boolean;
    numeric: boolean;
    offsetCss: string;
    tone: string;
    showPaused: boolean;
  }>;
};
const NO_EXTENSION_KEYS: string[] = [];
const ROW_OVERSCAN = 10;
const NO_EXTENSION_CELLS: ClassificationCell[] = [];
type PreviewPageChoices = {
  pages: Array<{ id: string; url: string; startedAt: number; recordedReferrer: boolean }>;
  more: boolean;
};
type AuthReturn = { id: string; boundary: string; interpretation: string; scrollTop: number };

function canSeedBreakpointApp(row: SessionSummary): boolean {
  return row.caller.kind === "local-process" && Boolean(row.caller.processName);
}

function pickerFieldChoice(
  field: (typeof filterDimensions)[number],
  filtered = false,
  draft = false,
) {
  return {
    ...field,
    filtered,
    optionLabel: (filtered ? "● " : "") + field.label + (draft ? " · Unapplied changes" : ""),
    accessibleLabel:
      field.label + (filtered ? " (filtered)" : "") + (draft ? " (unapplied changes)" : ""),
  };
}

function searchCoverage(result: TrafficSearchResult, limitMiB: number): string {
  const { oversizedBodies, oversizedMessages, unavailableBodies } = result;
  const skipped = [];
  if (oversizedBodies) {
    skipped.push(oversizedBodies === 1 ? "1 body" : `${oversizedBodies} bodies`);
  }
  if (oversizedMessages) {
    skipped.push(
      oversizedMessages === 1 ? "1 stream message" : `${oversizedMessages} stream messages`,
    );
  }
  let coverage = skipped.length
    ? ` Skipped ${skipped.join(" and ")} over ${limitMiB} MiB. Change the limit in Search options.`
    : "";
  if (unavailableBodies) {
    coverage +=
      unavailableBodies === 1
        ? " 1 text body was unavailable or could not be decoded."
        : ` ${unavailableBodies} text bodies were unavailable or could not be decoded.`;
  }
  return coverage;
}

export class TrafficWorkspace extends WorkspaceElement {
  requestMessage!: MessageInspector;
  responseMessage!: MessageInspector;
  async reviewExtensionDebugger(extensionId: string, visualizerId: string): Promise<void> {
    if (!this.selectedDetail) {
      this.sessionText =
        "Select a retained Traffic request, then choose the visualizer and open Developer debugging.";
      return;
    }
    for (const message of [this.responseMessage, this.requestMessage]) {
      if (await message.reviewExtensionDebugger(extensionId, visualizerId)) {
        return;
      }
    }
    this.sessionText =
      "This visualizer does not match the selected retained message. Select a matching request and try again.";
  }
  private authNavigation = 0;
  private authReturn: AuthReturn | null = null;
  @observable authReturnAvailable = false;
  @observable authReturnBusy = false;
  async returnToAuth(): Promise<void> {
    const origin = this.authReturn;
    if (!origin || this.authReturnBusy) {
      return;
    }
    const generation = ++this.authNavigation,
      focus = this.trackNavigationFocus();
    this.authReturnBusy = true;
    const current = (): boolean =>
      this.isConnected && this.view === "traffic" && generation === this.authNavigation;
    try {
      const found = await this.revealSession(
        origin.id,
        () => false,
        () => current() && focus.unchanged(),
      );
      if (found && current() && focus.unchanged() && this.selectedSessionId === origin.id) {
        this.streamPanel = false;
        this.inspectorSide = origin.boundary.endsWith("request") ? "request" : "response";
        this.authReturn = null;
        this.authReturnAvailable = false;
        await this.$whenRendered();
        if (!current() || !focus.unchanged() || this.selectedSessionId !== origin.id) {
          return;
        }
        await (
          this.inspectorSide === "request" ? this.requestMessage : this.responseMessage
        ).showAuthBoundary(origin.boundary, origin.interpretation, origin.scrollTop);
      } else if (current() && focus.unchanged()) {
        this.diagnostic =
          "The original Auth source is no longer retained or navigation was superseded.";
      }
    } finally {
      focus.dispose();
      this.authReturnBusy = false;
    }
  }
  async onAuthTraffic(
    event: CustomEvent<{
      id: string;
      boundary: string;
      isCurrent: () => boolean;
      origin: AuthReturn;
    }>,
  ): Promise<void> {
    event.stopPropagation();
    if (!event.detail.isCurrent() || this.view !== "traffic") {
      return;
    }
    const { id, boundary } = event.detail,
      generation = ++this.authNavigation;
    const focus = this.trackNavigationFocus();
    let admitted = false;
    const current = (): boolean =>
      this.isConnected && this.view === "traffic" && generation === this.authNavigation;
    try {
      const found = await this.revealSession(
        id,
        () => false,
        () => {
          if (!current() || !focus.unchanged()) {
            return false;
          }
          if (!admitted) {
            if (!event.detail.isCurrent()) {
              return false;
            }
            admitted = true;
          }
          return true;
        },
      );
      if (found && current() && focus.unchanged() && this.selectedSessionId === id) {
        this.authReturn ??= event.detail.origin;
        this.authReturnAvailable = !!this.authReturn;
        this.streamPanel = false;
        this.inspectorSide = boundary.endsWith("request") ? "request" : "response";
        await this.$whenRendered();
        if (!current() || !focus.unchanged() || this.selectedSessionId !== id) {
          return;
        }
        await (
          boundary.endsWith("request") ? this.requestMessage : this.responseMessage
        ).showAuthBoundary(boundary);
      } else if (current() && focus.unchanged()) {
        this.diagnostic = "Related auth evidence is no longer retained.";
      }
    } finally {
      focus.dispose();
    }
  }

  @observable flagBoundary = "request";
  @observable flagStatus = "";
  @observable flagBusy = false;
  @observable flagRequestLabel = "";
  flagDialog!: HTMLDialogElement;
  flagNote!: HTMLTextAreaElement;
  private flagId = "";
  private flagReturn: HTMLElement | null = null;
  flagMessage(boundary: string, inspected = false): void {
    const id = this.actionSource(inspected);
    if (!id) {
      return;
    }
    this.flagReturn = inspected ? this.actionsButton : this.trafficTable;
    this.trafficMenu.hidePopover();
    this.requestActionsMenu.hidePopover();
    this.flagId = id;
    this.flagBoundary = boundary;
    this.flagStatus = "";
    this.flagRequestLabel =
      this.selectedDetail?.id === id
        ? "#" +
          this.selectedDetail.requestNumber +
          " " +
          this.selectedMethodText +
          " " +
          this.selectedUrlText
        : "Selected request";
    this.flagNote.value = "";
    this.flagDialog.showModal();
    this.flagNote.focus();
  }
  changeFlagBoundary(event: Event): void {
    this.flagBoundary = (event.target as HTMLSelectElement).value;
  }
  closeFlag(): void {
    if (!this.flagBusy) {
      this.flagDialog.close();
    }
  }
  flagClosed(): void {
    this.flagReturn?.focus({ preventScroll: true });
    this.flagReturn = null;
  }
  async addMarker(event: Event): Promise<void> {
    event.preventDefault();
    if (this.flagBusy) {
      return;
    }
    const note = this.flagNote.value;
    if (new TextEncoder().encode(note).length > 2048) {
      this.flagStatus = "Note is too long. Shorten it to continue.";
      return;
    }
    this.flagBusy = true;
    this.flagStatus = "Adding marker…";
    let markerId: string | undefined;
    try {
      const review = await invoke<MarkerReview>("add_trace_marker", {
        exchangeId: this.flagId,
        boundary: this.flagBoundary,
        note,
      });
      this.invalidateTraceMetadataReads();
      await this.refreshTraceMetadata();
      await this.refreshMarkers();
      this.markersTraceId = review.traceId;
      this.markersOpen = true;
      this.flagDialog.close();
      this.markerStatus = "Marker added. Save a copy to keep your changes.";
      markerId = review.markers.at(-1)?.id;
      if (markerId) {
        this.markerCurrent = review.traceId + ":" + markerId;
      }
    } catch (error: unknown) {
      this.flagStatus = "Marker could not be added: " + describeError(error);
      return;
    } finally {
      this.flagBusy = false;
    }
    if (markerId) {
      const current = captureRenderScope(this, () => [
        this.markerCurrent,
        this.markersTraceId,
        this.markersOpen,
      ]);
      await this.$whenRendered();
      if (current()) {
        this.markerIntake.selectMarker(markerId, false);
      }
    }
  }
  @observable markerReviews: MarkerReview[] = [];
  @observable markerItems: TraceMarker[] = [];
  @observable markerCount = 0;
  @observable markersOpen = false;
  @observable markersTraceId = "";
  @observable markerTraceName = "";
  @observable markersRefresh = "";
  @observable markerStatus = "";
  @observable markersDirty = false;
  @observable markerDraftDirty = false;
  @observable markerCurrent = "";
  markerIntake!: IncidentIntake;
  markerUnsaved!: HTMLDialogElement;
  private markerGeneration = 0;
  private markerNavigation = 0;
  private markerSaveRevision = 0;
  private markerPendingAction: "close" | "clear" | null = null;
  async refreshMarkers(): Promise<void> {
    const generation = ++this.markerGeneration;
    try {
      const reviews = await invoke<MarkerReview[]>("trace_marker_reviews");
      if (!this.isConnected || generation !== this.markerGeneration) {
        return;
      }
      this.markerStatus = "";
      this.markerReviews = reviews;
      this.markerTraceName = reviews.length === 1 ? reviews[0]!.name : "";
      this.markerItems = traceMarkers(reviews);
      this.markerCount = this.markerItems.length;
      this.rebuildRows(this.sessions);
      this.markersDirty = reviews.some((r) => r.dirty);
      if (!reviews.some((r) => r.traceId === this.markersTraceId)) {
        this.markersTraceId =
          reviews.find((r) => r.markers.length)?.traceId ?? reviews[0]?.traceId ?? "";
      }
      this.markersRefresh = String(generation);
    } catch (error: unknown) {
      if (generation === this.markerGeneration) {
        this.markerStatus = "Markers could not be loaded: " + describeError(error);
      }
    }
  }
  changeMarkerTrace(event: Event): void {
    this.markersTraceId = (event.target as HTMLSelectElement).value;
    this.markerCurrent = "";
  }
  markersToggled(event: Event): void {
    this.markersOpen = (event.target as HTMLDetailsElement).open;
  }
  async reviewMetadataMarkers(): Promise<void> {
    this.markersTraceId = this.metadataTraceId;
    this.metadataRequestOrigin = null;
    if (this.timingDialog.open) {
      this.closeTimings();
    }
    this.closeMetadata();
    await this.reviewMarkers();
  }
  async reviewMarkers(): Promise<void> {
    this.markersOpen = true;
    await this.$whenRendered();
  }
  async markersChanged(event: CustomEvent<{ traceId: string; deletedId: string }>): Promise<void> {
    event.stopPropagation();
    if (
      event.detail.deletedId &&
      this.incidentWindow?.traceId === event.detail.traceId &&
      this.incidentWindow.markerId === event.detail.deletedId
    ) {
      await this.clearIncidentWindow();
    }
    this.invalidateTraceMetadataReads();
    await this.refreshTraceMetadata();
    await this.refreshMarkers();
    if (this.saveTraceDialog.open && !this.savingTrace) {
      await this.reviewTraceExport();
    }
  }
  markerDraftChanged(event: CustomEvent<boolean>): void {
    event.stopPropagation();
    this.markerDraftDirty = event.detail;
    void invoke("set_marker_draft_dirty", { dirty: event.detail }).catch(() => {});
  }
  async markerSave(): Promise<void> {
    this.markerSaveRevision++;
    const current = captureRenderScope(this, () => [
        this.markerSaveRevision,
        this.markerNavigation,
        this.markersTraceId,
        this.markerPendingAction,
        this.view,
      ]),
      intent = capturePresentationIntent(this);
    try {
      if (await this.markerIntake.applyPending()) {
        await this.refreshMarkers();
        if (current() && this.view === "traffic" && intent.current()) {
          this.showSaveTrace(this.markerPendingAction ? undefined : this.markersTraceId);
        }
      }
    } finally {
      intent.dispose();
    }
  }
  async markerTimeRequest(
    event: CustomEvent<{ traceId: string; markerId: string; highlight?: boolean }>,
  ): Promise<void> {
    event.stopPropagation();
    await this.goToMarker(event.detail.traceId, event.detail.markerId, event.detail.highlight);
  }
  async timelineMarker(event: CustomEvent<string>): Promise<void> {
    event.stopPropagation();
    const marker = this.markerItems.find((m) => m.key === event.detail);
    if (marker) {
      await this.goToMarker(marker.traceId, marker.id);
    }
  }
  timelineRangeChanged(event: CustomEvent<void>): void {
    event.stopPropagation();
    this.markerNavigation++;
  }
  private async goToMarker(traceId: string, id: string, highlight = false): Promise<void> {
    const marker = this.markerItems.find((m) => m.traceId === traceId && m.id === id);
    if (!marker) {
      return;
    }
    if (
      !this.importingTrace &&
      this.importStatus.startsWith("Imported ") &&
      !this.importStatus.includes("incomplete")
    ) {
      this.importStatus = "";
    }
    const navigation = ++this.markerNavigation,
      revision = this.queryRevision,
      focus = this.trackNavigationFocus();
    let inspection = this.inspectionGeneration,
      selection = this.trafficSelectionRevision;
    const current = () =>
      navigation === this.markerNavigation &&
      inspection === this.inspectionGeneration &&
      selection === this.trafficSelectionRevision &&
      revision === this.queryRevision &&
      this.isConnected &&
      this.view === "traffic" &&
      this.markersTraceId === traceId &&
      this.markerCurrent === marker.key;
    this.markersOpen = true;
    this.markersTraceId = traceId;
    this.markerCurrent = marker.key;
    this.markerStatus = "";
    await this.$whenRendered();
    if (!current()) {
      focus.dispose();
      return;
    }
    this.markerIntake.selectMarker(id, false);
    this.followLatest = false;
    let view: TrafficView | null = null;
    try {
      if (!this.trafficView) {
        await this.refreshSessions(undefined, true);
      }
      if (!current()) {
        return;
      }
      // Hold our own membership snapshot while live refreshes replace the displayed view.
      view = await this.queryTrafficView(this.trafficQuery(), current);
      if (!current()) {
        return;
      }
      let nearest: TrafficTimelineRow | undefined,
        distance = Infinity;
      for (let offset = 0; offset < view.ids.length; offset += 2048) {
        const rows = await invoke<TrafficTimelineRow[]>("traffic_timeline_rows", {
          viewId: view.id,
          offset,
          limit: 2048,
        });
        if (!current()) {
          return;
        }
        for (const row of rows) {
          if (
            (row.traceId === traceId || (traceId === "live" && row.traceId == null)) &&
            row.startMillis != null &&
            (row.id === marker.entryId ||
              (nearest?.id !== marker.entryId &&
                Math.abs(row.startMillis - marker.unixMillis) < distance))
          ) {
            nearest = row;
            distance = Math.abs(row.startMillis - marker.unixMillis);
          }
        }
      }
      if (nearest && (highlight || nearest.id === marker.entryId)) {
        if (highlight) {
          this.trafficSelection.replace(nearest.id);
          this.updateTrafficSelection();
          selection = this.trafficSelectionRevision;
        }
        const loading = this.inspectTimelineRequest(nearest.id);
        inspection = this.inspectionGeneration;
        await loading;
        if (!current()) {
          return;
        }
        if (nearest.id === marker.entryId) {
          this.inspectorSide = marker.boundary || "response";
        }
      }
      if (this.timelineMode) {
        const generation = this.timelineGeneration;
        await this.refreshTimeline();
        if (!current() || !this.timelineMode || generation !== this.timelineGeneration) {
          return;
        }
        await this.timeline.goToTime(marker.unixMillis, nearest?.id, focus.unchanged());
      } else if (nearest) {
        await this.revealCurrent(nearest.id, false, current);
      }
      if (!current()) {
        return;
      }
      if (marker.entryId && !view.ids.includes(marker.entryId)) {
        this.markerStatus =
          "The linked request is hidden or unavailable. Check the Traffic filters.";
      } else if (!nearest) {
        this.markerStatus = "No requests available near this marker. Check the Traffic filters.";
      } else if (
        nearest.id !== marker.entryId &&
        distance >
          Math.max(this.markerIntake.incidentBefore, this.markerIntake.incidentAfter) * 1000
      ) {
        this.markerStatus =
          "Showing the nearest available request. No requests are available in the nearby time range.";
      }
    } catch (error: unknown) {
      if (current()) {
        this.markerStatus = "Could not go to marker: " + describeError(error);
      }
    } finally {
      this.releaseView(view);
      focus.dispose();
    }
  }
  async resolveMarkerUnsaved(choice: "save" | "discard" | "stay"): Promise<void> {
    if (choice === "stay") {
      this.markerPendingAction = null;
      this.markerUnsaved.close();
      return;
    }
    if (choice === "save") {
      this.markerUnsaved.close();
      await this.markerSave();
      return;
    }
    await invoke("discard_marker_changes");
    this.markerIntake.discardDrafts();
    this.markerDraftDirty = false;
    this.markersDirty = false;
    this.markerUnsaved.close();
    await this.continueMarkerAction();
  }
  private async continueMarkerAction(): Promise<void> {
    const action = this.markerPendingAction;
    this.markerPendingAction = null;
    if (action === "close") {
      await invoke("close_trace_window");
    } else if (action === "clear") {
      await this.clearTraffic();
    }
  }
  @observable timelineMode = false;
  @observable timelineBusy = false;
  @observable timelineError = "";
  @observable timelineEntries: TrafficTimelineRow[] = [];
  @observable timelineSelection: string[] = [];
  timeline!: TrafficTimeline;
  private timelineGeneration = 0;
  private timelineTimer: number | undefined;
  private timelinePending: Promise<void> | null = null;
  private timelineAgain = false;
  private timelineRevision = -1;
  private timelineListRequest = 0;
  private timelineListMatch = "";
  private syncTimelineSelection(): void {
    const ids = this.incidentWindow ? [] : [...this.trafficSelection.ids];
    if (
      ids.length !== this.timelineSelection.length ||
      ids.some((id, index) => id !== this.timelineSelection[index])
    ) {
      this.timelineSelection = ids;
    }
  }
  async toggleTimeline(): Promise<void> {
    await this.setTimeline(!this.timelineMode, false);
  }
  async setTimeline(enabled: boolean, focusView = true): Promise<void> {
    const focus = captureFocus(this);
    if (!enabled) {
      this.timeline?.closeHelp(false);
    }
    this.timelineMode = enabled;
    (this.getRootNode() as ShadowRoot).getElementById("table-settings")?.hidePopover();
    if (enabled) {
      this.syncTimelineSelection();
      void this.refreshTimeline();
      await this.$whenRendered();
      if (
        focusView &&
        focus() &&
        this.isConnected &&
        this.view === "traffic" &&
        this.timelineMode === enabled
      ) {
        this.querySelector<HTMLElement>(".timeline-overview svg")?.focus({ preventScroll: true });
      }
    } else {
      this.pauseTimeline();
      await this.$whenRendered();
      if (!this.isConnected || this.view !== "traffic" || this.timelineMode !== enabled) {
        return;
      }
      this.scheduleViewport();
      if (focusView && focus()) {
        await this.focusTraffic();
      }
    }
  }
  private showingTimeline(): boolean {
    return this.timelineMode && this.view === "traffic";
  }
  private pauseTimeline(): void {
    this.timelineGeneration++;
    this.timelineAgain = false;
    this.timelineBusy = false;
    window.clearTimeout(this.timelineTimer);
    this.timelineTimer = undefined;
    this.discardStaleTimeline();
    this.discardEvictedTimeline();
  }
  private discardStaleTimeline(): void {
    if (this.timelineRevision !== this.queryRevision && this.timelineEntries.length) {
      this.timelineEntries = [];
    }
  }
  private discardEvictedTimeline(): void {
    if (
      !this.timelineEntries.length ||
      this.timelineListRequest >= this.appliedListRequest ||
      this.virtualList.indexes.has(this.timelineListMatch)
    ) {
      return;
    }
    const retained = this.timelineEntries.find(({ id }) => this.virtualList.indexes.has(id));
    if (retained) {
      this.timelineListMatch = retained.id;
    } else {
      // Retention can replace all cached requests without changing the query.
      this.timelineEntries = [];
    }
  }
  private scheduleTimeline(): void {
    if (!this.showingTimeline() || this.timelineTimer !== undefined) {
      return;
    }
    this.timelineTimer = window.setTimeout(() => {
      this.timelineTimer = undefined;
      void this.refreshTimeline();
    }, 500);
  }
  async refreshTimeline(): Promise<void> {
    if (!this.showingTimeline() || !this.isConnected) {
      return;
    }
    this.timelineAgain = true;
    if (this.timelinePending) {
      this.timelineBusy = true;
      return this.timelinePending;
    }
    this.timelinePending = (async () => {
      while (this.timelineAgain && this.showingTimeline() && this.isConnected) {
        this.timelineAgain = false;
        const generation = this.timelineGeneration,
          revision = this.queryRevision;
        const current = () =>
          this.isConnected &&
          this.showingTimeline() &&
          generation === this.timelineGeneration &&
          revision === this.queryRevision;
        this.discardStaleTimeline();
        this.timelineBusy = true;
        this.timelineError = "";
        let view: TrafficView | null = null;
        try {
          view = await this.queryTrafficView(this.trafficQuery(), current);
          // Only a List request started after this snapshot can prove these IDs were evicted.
          const listRequestAtSnapshot = this.listRequest;
          const rows: TrafficTimelineRow[] = [];
          for (let offset = 0; offset < view.ids.length && current(); offset += 2048) {
            rows.push(
              ...(await invoke<TrafficTimelineRow[]>("traffic_timeline_rows", {
                viewId: view.id,
                offset,
                limit: 2048,
              })),
            );
          }
          if (!current()) {
            continue;
          }
          await this.refreshTraceMetadata(current);
          if (!current()) {
            continue;
          }
          this.timelineEntries = rows;
          this.syncTimelineSelection();
          this.timelineRevision = revision;
          this.timelineListRequest = listRequestAtSnapshot;
          this.timelineListMatch = rows[0]?.id ?? "";
        } catch (error: unknown) {
          if (current()) {
            this.timelineError = "Timeline could not be loaded: " + describeError(error);
          }
        } finally {
          this.releaseView(view);
          if (generation === this.timelineGeneration) {
            this.timelineBusy = false;
          }
        }
      }
    })().finally(() => {
      this.timelinePending = null;
      if (this.timelineAgain) {
        return this.refreshTimeline();
      }
    });
    return this.timelinePending;
  }
  async inspectTimeline(event: CustomEvent<string>): Promise<void> {
    event.stopPropagation();
    await this.inspectTimelineRequest(event.detail);
  }
  private async inspectTimelineRequest(id: string): Promise<void> {
    const generation = this.beginInspection(id);
    try {
      const [detail, row] = await Promise.all([
        loadSessionDetail(id, false),
        this.loadInspectorContext(id),
      ]);
      if (
        this.isConnected &&
        generation === this.inspectionGeneration &&
        this.selectedSessionId === id
      ) {
        if (row) {
          this.setInspectionSummary(row);
        } else {
          const head =
            detail.requests.find((head) => head.boundary === "client-request") ??
            detail.requests[0];
          this.inspectionSummaryId = id;
          this.selectedMethodText = head?.method ?? "Unavailable";
          // The detail view can contain only a prefix. Resolve the exact address
          // on demand when the Traffic summary is unavailable.
          this.setInspectionUrl(head?.target ?? "Unavailable", head?.target ? head.boundary : "");
        }
        this.applyDetail(detail, row);
      }
    } catch (error: unknown) {
      if (generation === this.inspectionGeneration) {
        this.diagnostic = "Inspector unavailable: " + describeError(error);
      }
    }
  }
  selectTimeline(event: CustomEvent<string[]>): void {
    event.stopPropagation();
    const ids = event.detail;
    this.trafficSelection.ids = new Set(ids);
    this.trafficSelection.focused = ids.includes(this.selectedSessionId ?? "")
      ? this.selectedSessionId
      : (ids[0] ?? null);
    this.trafficSelection.anchor = ids[0] ?? null;
    this.updateTrafficSelection();
  }
  async focusTraffic(timelineTarget: "selection" | "viewport" = "selection"): Promise<void> {
    if (this.inspectorExpanded) {
      this.inspectorExpandButton.focus({ preventScroll: true });
    } else if (this.timelineMode) {
      if (timelineTarget === "viewport") {
        this.timeline.viewport.focus({ preventScroll: true });
      } else {
        await this.timeline.reveal(this.selectedSessionId ?? "");
      }
    } else {
      this.trafficTable.focus({ preventScroll: true });
    }
  }
  trackNavigationFocus(): { unchanged: () => boolean; dispose: () => void } {
    let moved = false;
    const onFocus = () => {
      moved = true;
    };
    // Focus moves within one shadow tree do not necessarily reach document.
    const root = this.getRootNode();
    root.addEventListener("focusin", onFocus, true);
    document.addEventListener("focusin", onFocus, true);
    return {
      unchanged: () => !moved,
      dispose: () => {
        root.removeEventListener("focusin", onFocus, true);
        document.removeEventListener("focusin", onFocus, true);
      },
    };
  }
  portableCase!: PortableCase;
  @observable caseOpen = false;
  onCaseOpenChange(event: CustomEvent<boolean>): void {
    this.caseOpen = event.detail;
  }
  private openingSavedFile = false;
  async showPortableCase(
    mode: "export" | "open" | "current",
    comparisonId?: string,
    returnFocus?: HTMLElement,
  ): Promise<void> {
    this.filesMenu.hidePopover();
    await this.portableCase.show(
      mode,
      this.caseScopeChoices(),
      returnFocus ?? this.filesMenuButton,
      comparisonId,
    );
  }
  async showWorkspaceCase(returnFocus: HTMLElement, captureName?: string): Promise<void> {
    const all = {
      value: "all",
      label: captureName ?? "All retained traffic",
      scope: { kind: "all" },
    };
    const choices = captureName ? [all] : [all, ...this.caseScopeChoices()];
    await this.portableCase.show("export", choices, returnFocus, undefined, all.value);
  }
  private caseScopeChoices(): ScopeChoice[] {
    const choices: ScopeChoice[] = [];
    if (this.trafficSelection.ids.size) {
      choices.unshift({
        value: "selected",
        label: `Selected requests · ${this.trafficSelection.ids.size} entries`,
        scope: { kind: "selected", ids: [...this.trafficSelection.ids] },
      });
    }
    choices.push({
      value: "filtered",
      label: `Current filter · ${this.totalMatched} entries`,
      scope: { kind: "filtered", query: this.trafficQuery() },
    });
    choices.push({ value: "none", label: "Rules and notes only", scope: null });
    return choices;
  }
  async onCasePreviewReport(event: CustomEvent<string>): Promise<void> {
    event.stopPropagation();
    this.previewReportSetId = "";
    this.previewReportLabel = event.detail;
    await this.showPreviewReport();
  }
  onCasePreview(event: CustomEvent<{ label: string; id: string }>): void {
    event.stopPropagation();
    this.previewReportLabel = event.detail.label;
    this.previewReportSetId = "";
    this.previewReportAvailable = true;
    this.previewSceneAvailable = false;
    this.previewSceneDocumentId = event.detail.id;
    this.diagnostic =
      "Case preview opened in an isolated InPrivate session. Preview diagnostics record the engine, script choice and supplied responses.";
  }
  async onCaseReference(event: CustomEvent<string>): Promise<void> {
    event.stopPropagation();
    const focus = this.trackNavigationFocus();
    try {
      await this.refreshSessions(undefined, true);
      await this.revealSession(event.detail, focus.unchanged);
    } finally {
      focus.dispose();
    }
  }
  async onCaseEvidenceOpened(event: CustomEvent): Promise<void> {
    event.stopPropagation();
    await this.refreshSessions(undefined, true);
  }

  @observable incidentWindow: IncidentWindow | null = null;
  @observable incidentWindowLabel = "";
  private incidentReturn: {
    scroll: number;
    anchor: ReturnType<VirtualList["anchor"]>;
    selection: ListSelection;
    follow: boolean;
  } | null = null;
  async onIncidentWindow(
    event: CustomEvent<{ window: IncidentWindow; label: string }>,
  ): Promise<void> {
    event.stopPropagation();
    const focus = captureFocus(this);
    this.markerNavigation++;
    if (!this.incidentReturn) {
      this.incidentReturn = {
        scroll: this.listOffset,
        anchor: this.virtualList.anchor(this.listOffset),
        selection: this.trafficSelection.clone(),
        follow: this.followLatest,
      };
    }
    this.incidentWindow = event.detail.window;
    this.incidentWindowLabel = event.detail.label;
    this.followLatest = false;
    this.queryRevision++;
    const current = captureRenderScope(this, () => [
      this.markerNavigation,
      this.queryRevision,
      this.trafficSelectionRevision,
      this.inspectionGeneration,
      this.view,
    ]);
    await this.refreshSessions(undefined, true);
    if (!current() || this.view !== "traffic" || !focus()) {
      return;
    }
    if (this.metadataDialog.open) {
      this.closeMetadata();
    }
    if (this.timingDialog.open) {
      this.closeTimings();
    }
    await this.focusTraffic();
  }
  async clearIncidentWindow(all = false): Promise<void> {
    const previous = this.incidentReturn,
      focus = captureFocus(this),
      scrolling = trackScrollInput(this.sessionScroller),
      read = () => [
        this.markerNavigation,
        this.queryRevision,
        this.trafficSelectionRevision,
        this.inspectionGeneration,
        this.view,
      ];
    this.markerNavigation++;
    this.incidentReturn = null;
    this.incidentWindow = null;
    this.incidentWindowLabel = "";
    try {
      if (all) {
        this.filters = [];
        this.filterGroups = [];
        this.fetchDestinations = [];
        this.setHeaderSearch(null);
        const clearing = this.clearContentSearch(false),
          current = captureRenderScope(this, read);
        await clearing;
        if (!current()) {
          return;
        }
      }
      this.queryRevision++;
      this.followLatest = previous?.follow ?? false;
      this.scrollToLatest();
      const current = captureRenderScope(this, read);
      await this.refreshSessions(undefined, true);
      if (!current() || this.view !== "traffic" || !scrolling.unchanged()) {
        return;
      }
      if (previous && !all) {
        this.trafficSelection = previous.selection;
        for (const id of this.trafficSelection.ids) {
          if (!this.virtualList.indexes.has(id)) {
            this.trafficSelection.ids.delete(id);
          }
        }
        this.updateTrafficSelection();
        if (!previous.follow) {
          this.listOffset = this.virtualList.restore(previous.anchor) ?? previous.scroll;
        }
        this.scheduleViewport();
      }
      if (focus()) {
        await this.focusTraffic();
      }
    } finally {
      scrolling.dispose();
    }
  }
  @observable exportReviewId = "";
  @observable exportReviewBusy = false;
  @observable exportDiagnosticsOnly = false;
  @observable exportReviewScope = "all";
  @observable exportReviewSummary = "";
  @observable exportReviewNote = "";
  @observable exportReviewFacts: Array<{ label: string; value: string }> = [];
  private exportReviewRevision = 0;
  async changeExportScope(event: Event): Promise<void> {
    const eventTarget = event?.currentTarget;
    this.exportReviewScope = (eventTarget as HTMLSelectElement).value;
    await this.reviewTraceExport();
  }
  async reviewTraceExport(): Promise<void> {
    const revision = ++this.exportReviewRevision;
    this.exportReviewBusy = true;
    this.exportReviewId = "";
    this.exportReviewSummary = "Reviewing retained evidence…";
    try {
      let selection: unknown = null;
      if (this.exportReviewScope === "selected") {
        selection = { kind: "selected", ids: [...this.trafficSelection.ids] };
      } else if (this.exportReviewScope === "filtered") {
        selection = { kind: "filtered", query: this.trafficQuery() };
      } else if (this.exportReviewScope.startsWith("source:")) {
        selection = { kind: "source", traceId: this.exportReviewScope.slice(7) };
      }

      const inventory = await invoke<{
        id: string;
        entries: number;
        retainedEntries: number;
        sources: string[];
        sourceCount: number;
        hosts: string[];
        firstMillis: number | null;
        lastMillis: number | null;
        incompleteBodies: number;
        retainedBodyBytes: number;
        streamRecords: number;
        retainedStreamBytes: number;
        incidentMarkers: number;
        addedMarkers?: number;
        editedNotes?: number;
        deletedMarkers?: number;
        note: string;
      }>("review_traffic_export", { selection });
      if (revision !== this.exportReviewRevision || !this.isConnected) {
        return;
      }

      this.exportReviewId = inventory.id;
      this.exportDiagnosticsOnly = !inventory.entries && !!inventory.sourceCount;
      if (this.exportDiagnosticsOnly) {
        this.saveTraceFormat = "native";
      }
      this.exportReviewSummary = `${inventory.entries} of ${inventory.retainedEntries} retained entries · ${inventory.sourceCount} original source${inventory.sourceCount === 1 ? "" : "s"} · ${inventory.incidentMarkers} marker${inventory.incidentMarkers === 1 ? "" : "s"}${inventory.addedMarkers ? " · " + inventory.addedMarkers + " added" : ""}${inventory.editedNotes ? " · " + inventory.editedNotes + " note" + (inventory.editedNotes === 1 ? "" : "s") + " edited" : ""}${inventory.deletedMarkers ? " · " + inventory.deletedMarkers + " marker" + (inventory.deletedMarkers === 1 ? "" : "s") + " deleted" : ""}`;
      const date = (value: number | null) =>
        value == null
          ? "Unavailable"
          : Number.isFinite(new Date(value).valueOf())
            ? new Date(value).toISOString()
            : "Outside supported calendar range";
      this.exportReviewFacts = [
        {
          label: "Included sources (up to 100)",
          value: inventory.sources.join(" · ") || "Live traffic",
        },
        {
          label: "Included hosts (up to 100)",
          value: inventory.hosts.join(" · ") || "No known hosts",
        },
        {
          label: "Recorded start range (UTC, source clocks)",
          value: date(inventory.firstMillis) + " to " + date(inventory.lastMillis),
        },
        { label: "Retained HTTP body bytes", value: inventory.retainedBodyBytes.toLocaleString() },
        { label: "Incomplete body observations", value: String(inventory.incompleteBodies) },
        {
          label: "Observed stream records / retained stream storage",
          value:
            inventory.streamRecords +
            " / " +
            inventory.retainedStreamBytes.toLocaleString() +
            " bytes",
        },
      ];
      this.exportReviewNote = inventory.note;
    } catch (error: unknown) {
      if (revision === this.exportReviewRevision) {
        this.exportReviewSummary = "Export review failed: " + describeError(error);
      }
    } finally {
      if (revision === this.exportReviewRevision) {
        this.exportReviewBusy = false;
      }
    }
  }
  private emitComparison(detail: ComparisonOpen): void {
    this.$emit("comparison-request", detail);
  }
  @observable comparisonBaseline = "";
  @observable comparisonBaselineLabel = "";
  private actionSource(inspected: boolean): string | undefined {
    return inspected
      ? this.selectedDetail?.id
      : this.trafficSelection.ids.size === 1
        ? [...this.trafficSelection.ids][0]
        : (this.selectedSessionId ?? undefined);
  }
  setComparisonBaseline(inspected = false): void {
    const id = this.actionSource(inspected);
    if (!id) {
      return;
    }
    this.comparisonBaseline = id;
    this.comparisonBaselineLabel =
      this.selectedDetail?.id === id
        ? `#${this.selectedDetail.requestNumber} · ${this.selectedMethodText} ${this.selectedUrlText}`
        : "Selected request";
    this.trafficMenu.hidePopover();
  }
  clearComparisonBaseline(): void {
    this.comparisonBaseline = "";
    this.comparisonBaselineLabel = "";
  }
  compareSelected(): void {
    const ids = [...this.trafficSelection.ids];
    if (ids.length !== 2) {
      this.diagnostic =
        "Select exactly two requests, including requests outside the visible table window.";
      return;
    }
    this.trafficMenu.hidePopover();
    this.emitComparison({
      left: { kind: "exchange", id: ids[0]! },
      right: { kind: "exchange", id: ids[1]! },
    });
  }
  compareWithBaseline(inspected = false): void {
    const id = this.actionSource(inspected);
    if (!id || !this.comparisonBaseline) {
      return;
    }
    this.trafficMenu.hidePopover();
    this.emitComparison({
      left: { kind: "exchange", id: this.comparisonBaseline },
      right: { kind: "exchange", id },
    });
  }
  compareSelectedResponseStages(inspected = false): void {
    const id = this.actionSource(inspected);
    if (id) {
      this.emitComparison({
        left: { kind: "exchange", id, responseBoundary: "upstream-response" },
        right: { kind: "exchange", id, responseBoundary: "client-response" },
      });
    }
  }
  async compareCaptureScopes(): Promise<void> {
    this.filesMenu.hidePopover();
    const sources = await invoke<TraceMetadata[]>("trace_metadata_list").catch(() => []);
    const choices: ScopeChoice[] = sources.map((s) => ({
      value: s.id,
      label: `${s.name} · ${s.sessions} imported entries`,
      scope: { kind: "source", traceId: s.id },
    }));
    choices.push({
      value: "live",
      label: "Live traffic · retained entries",
      scope: { kind: "source", traceId: null },
    });
    if (this.trafficSelection.ids.size) {
      choices.push({
        value: "selected",
        label: `Selected requests · ${this.trafficSelection.ids.size} entries`,
        scope: { kind: "selected", ids: [...this.trafficSelection.ids] },
      });
    }
    choices.push({
      value: "filtered",
      label: `Current filter · ${this.totalMatched} entries before virtual windowing`,
      scope: { kind: "filtered", query: this.trafficQuery() },
    });
    this.$emit("capture-comparison-request", { choices });
  }
  @observable previewComparisonBaselineLabel = "";
  private previewComparisonBaseline: ComparisonSubject | null = null;
  setPreviewResponseBaseline(observation: string): void {
    if (this.previewReportRowsLabel !== this.previewReportLabel) {
      return;
    }
    this.previewComparisonBaseline = {
      kind: "preview",
      run: this.previewReportLabel,
      observation: Number(observation),
    };
    this.previewComparisonBaselineLabel = `${this.previewReportLabel} · response ${observation}`;
  }
  clearPreviewResponseBaseline(): void {
    this.previewComparisonBaseline = null;
    this.previewComparisonBaselineLabel = "";
  }
  comparePreviewResponse(observation: string, sourceId: string, ruleId: string): void {
    if (!this.previewReportLabel || this.previewReportRowsLabel !== this.previewReportLabel) {
      return;
    }
    const asset = this.previewCaseOrigin
      ? undefined
      : this.previewRuleRows.find((rule) => rule.id === ruleId)?.asset;
    const left: ComparisonSubject | null =
      this.previewComparisonBaseline ??
      (sourceId
        ? { kind: "exchange", id: sourceId }
        : asset
          ? { kind: "asset", reference: asset }
          : null);
    if (!left) {
      this.previewReportError =
        "Choose a captured source or set a response baseline from another retained preview.";
      return;
    }
    this.emitComparison({
      left,
      right: { kind: "preview", run: this.previewReportLabel, observation: Number(observation) },
    });
  }

  certificateInspector!: CertificateInspector;
  detailsButton!: HTMLButtonElement;
  actionsButton!: HTMLButtonElement;
  requestActionsMenu!: HTMLElement;
  @observable selectedTrafficPaused = false;
  @observable menuTrafficPaused = false;
  @observable inspectorBreakpointApp = false;
  @observable contextBreakpointApp = false;
  private pausedTraffic = new Set<string>();

  updatePausedTraffic(ids: readonly string[]): void {
    if (ids.length === this.pausedTraffic.size && ids.every((id) => this.pausedTraffic.has(id))) {
      return;
    }
    this.pausedTraffic = new Set(ids);
    this.updateSelectedPause();
    this.rebuildRows(this.sessions);
  }

  private updateSelectedPause(): void {
    this.selectedTrafficPaused = this.pausedTraffic.has(this.selectedSessionId ?? "");
    const menuId = this.actionSource(false);
    this.menuTrafficPaused = Boolean(menuId && this.pausedTraffic.has(menuId));
  }

  openPausedTraffic(id: string | null, event?: Event): void {
    event?.stopPropagation();
    if (!this.viewerMode && id && this.pausedTraffic.has(id)) {
      this.$emit("paused-traffic-request", id);
    }
  }

  openPausedTrafficFromMenu(inspected: boolean): void {
    const id = this.actionSource(inspected);
    this.closePopover(
      inspected ? this.requestActionsMenu : this.trafficMenu,
      inspected ? this.actionsButton : this.trafficTable,
    );
    this.openPausedTraffic(id ?? null);
  }

  beginBreakpointFromRow(inspected: boolean, fromApp: boolean): void {
    const id = this.actionSource(inspected);
    const row =
      this.rowCache.get(id ?? "") ??
      (inspected && this.inspectorContextRow?.id === id ? this.inspectorContextRow : null);
    this.closePopover(
      inspected ? this.requestActionsMenu : this.trafficMenu,
      inspected ? this.actionsButton : this.trafficTable,
    );
    if (!this.viewerMode && row && (!fromApp || canSeedBreakpointApp(row))) {
      this.$emit("traffic-breakpoint-request", breakpointFromTrafficRow(row, fromApp));
    }
  }

  beginBreakpointFromFilter(): void {
    const filter = this.filteredCaptureScope();
    this.closePopover(this.filterPicker, this.filterButton);
    if (!this.viewerMode && filter) {
      this.$emit("traffic-breakpoint-request", breakpointFromTrafficFilter(filter.query));
    }
  }
  private closePopover(menu: HTMLElement, trigger: HTMLElement): void {
    const active = (this.getRootNode() as ShadowRoot).activeElement;
    const restore = !!active && menu.contains(active);
    menu.hidePopover();
    if (restore) {
      trigger.focus({ preventScroll: true });
    }
  }
  closeRequestActions(event: Event): void {
    if ((event.target as Element).closest("button")) {
      this.closePopover(this.requestActionsMenu, this.actionsButton);
    }
  }
  closeTrafficActions(event: Event): void {
    if ((event.target as Element).closest("button")) {
      this.closePopover(this.trafficMenu, this.trafficTable);
    }
  }
  actionMenuKey(event: KeyboardEvent, inspected: boolean): void {
    const menu = inspected ? this.requestActionsMenu : this.trafficMenu;
    if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      this.closePopover(menu, inspected ? this.actionsButton : this.trafficTable);
      return;
    }
    if (!["ArrowDown", "ArrowUp", "Home", "End"].includes(event.key)) {
      return;
    }
    navigateMenu(event, this.actionMenuItems(menu), event.target as Element);
  }
  private actionMenuItems(menu: HTMLElement): Array<HTMLButtonElement | ActionSubmenu> {
    return Array.from(menu.children).filter(
      (item): item is HTMLButtonElement | ActionSubmenu =>
        (item instanceof HTMLButtonElement || item instanceof ActionSubmenu) &&
        !item.hidden &&
        !(item instanceof HTMLButtonElement && item.disabled),
    );
  }
  @observable detailsTimingsSelected = "true";
  @observable detailsConnectionSelected = "false";
  @observable detailsCertificatesSelected = "false";
  @observable detailsSourceSelected = "false";
  @observable detailsTab = "timings";
  @observable detailsTimingsTabIndex = 0;
  @observable detailsConnectionTabIndex = -1;
  @observable detailsCertificatesTabIndex = -1;
  @observable detailsSourceTabIndex = -1;
  @observable hasEnabledResponses = false;
  autoresponseStateChanged(): void {
    this.hasEnabledResponses = !!this.autoresponseState?.rules.some(
      (rule) => rule.enabled !== false && rule.request.responseAsset !== null,
    );
  }
  @observable detailsUrl = "";
  @observable detailsRequestFields: CaptureTextSource[] = [];
  @observable detailsHasSource = false;
  @observable detailsFromCapture = false;
  @observable requestCaptureDetails = captureDetails();
  @observable requestCaptureBusy = false;
  @observable requestCaptureError = "";
  @observable requestBrowserHop = 0;
  @observable requestNetlogContext: NetlogRequestContext | null = null;
  @observable savedNetlogOutcome = "";
  @observable detailsRecordedEvents: NetlogNavigation | null = null;
  @observable detailsOriginalRequestId = "";
  detailsEventBrowser!: NetlogDiagnostics;
  detailsEventBackButton!: HTMLButtonElement;
  detailsCaptureButton!: HTMLButtonElement;
  private detailsEventReturn: { button: HTMLButtonElement; restoreFocus: () => void } | null = null;
  private detailsEventPresentation = 0;
  private detailsContextRead: { traceId: string; searchId: string } | null = null;
  @observable requestBrowserActivity: ReturnType<typeof browserActivity> = [];
  @observable emptyTrafficText = "Start the proxy to capture traffic.";
  private detailsCertificateLoaded = false;
  @observable detailsSourceId = "";
  private detailsReturnFocus: HTMLElement | null = null;
  private detailsTabRevision = 0;
  showDetailsTab(tab: string): void {
    this.detailsTabRevision++;
    this.detailsTimingsSelected = String(tab === "timings");
    this.detailsConnectionSelected = String(tab === "connection");
    this.detailsCertificatesSelected = String(tab === "certificates");
    this.detailsSourceSelected = String(tab === "source");
    this.detailsTab = tab;
    this.detailsTimingsTabIndex = tab === "timings" ? 0 : -1;
    this.detailsConnectionTabIndex = tab === "connection" ? 0 : -1;
    this.detailsCertificatesTabIndex = tab === "certificates" ? 0 : -1;
    this.detailsSourceTabIndex = tab === "source" ? 0 : -1;
    if ((tab === "connection" || tab === "certificates") && !this.detailsCertificateLoaded) {
      this.detailsCertificateLoaded = true;
      void this.certificateInspector.inspect(this.timingId);
    }
  }
  async detailsTabKeydown(event: KeyboardEvent): Promise<void> {
    if (!["ArrowLeft", "ArrowRight", "Home", "End"].includes(event.key)) {
      return;
    }
    const tabs = [
      "timings",
      "connection",
      "certificates",
      ...(this.detailsHasSource ? ["source"] : []),
    ];
    const index = tabs.indexOf(this.detailsTab),
      next =
        event.key === "Home"
          ? 0
          : event.key === "End"
            ? tabs.length - 1
            : (index + (event.key === "ArrowRight" ? 1 : -1) + tabs.length) % tabs.length;
    event.preventDefault();
    this.showDetailsTab(tabs[next]!);
    const focus = captureFocus(this),
      current = captureRenderScope(this, () => [
        this.detailsTab,
        this.timingId,
        this.timingDialog.open,
      ]);
    await this.$whenRendered();
    if (!current() || !focus()) {
      return;
    }
    this.selectedDetailsTab()?.focus();
  }
  private selectedDetailsTab(): HTMLButtonElement | null {
    return this.timingDialog.querySelector<HTMLButtonElement>('[role="tab"][data-selected]');
  }
  @attr({ attribute: "viewer-mode", mode: "boolean" }) viewerMode = false;
  @attr({ attribute: "workspace-named", mode: "boolean" }) workspaceNamed = false;
  @observable workspaceResumeCapture: { name: string; savedAtLabel: string } | null = null;
  @observable workspaceActionBusy = false;
  @observable timingTitle = "Timings and transport";
  @observable timingSummary = "";
  @observable timingError = "";
  @observable timingBusy = false;
  @observable timingPhases: TimingRow[] = [];
  @observable timingWaterfall: WaterfallRow[] = [];
  @observable timingMinor: WaterfallRow[] = [];
  @observable timingWork: TimingRow[] = [];
  @observable timingRange = "";
  @observable timingReportText = "";
  timingReportPreview!: HTMLTextAreaElement;
  @observable timingReportVisible = false;
  @observable timingStatus = "";
  @observable timingRows: TimelineRow[] = [];
  @observable timingTransports: TransportView[] = [];
  @observable timingFromNetlog = false;
  @observable timingSaved: TimingRow[] = [];
  @observable responseEvidenceRows: TimingRow[] = [];
  @observable timingAutoResponse: SessionDetail["autoResponse"] = null;
  @observable bodyEditRows: Array<{
    id: string;
    name: string;
    identity: string;
    summary: string;
    beforeHash: string;
    afterHash: string;
  }> = [];
  compareResponseStages(): void {
    const id = this.timingId;
    if (!id) {
      return;
    }
    this.closeTimings();
    this.emitComparison({
      left: { kind: "exchange", id, responseBoundary: "upstream-response" },
      right: { kind: "exchange", id, responseBoundary: "client-response" },
    });
  }
  @observable headerEffectRows: Array<{
    id: string;
    sequence: number;
    name: string;
    identity: string;
    phase: string;
    state: string;
    details: string;
  }> = [];
  timingDialog!: HTMLDialogElement;
  private timingId = "";
  private requestClockUtc = false;
  private timingGeneration = 0;
  @observable previewDocumentChoices: Array<{ id: string; url: string; label: string }> = [];
  @observable previewDocumentNote = "";
  @observable previewContextBusy = false;
  private previewContextRevision = 0;
  private previewPageSourceSessionId = "";
  private previewSceneSourceSessionId = "";
  private previewSceneDocumentId = "";
  previewDocumentChanged(event: Event): void {
    const id = (event.currentTarget as HTMLSelectElement).value;
    const page = this.previewDocumentChoices.find((page) => page.id === id);
    if (!page) {
      return;
    }
    this.previewPageId = page.id;
    this.previewPageUrl = page.url;
    this.previewReusesScene = this.previewSceneAvailable && id === this.previewSceneDocumentId;
    this.previewSourceLabel = this.previewReusesScene ? this.previewReportLabel : null;
    this.previewPageScope = this.previewReusesScene ? this.previewSceneScope : "original-trace";
  }
  @observable previewPageAvailable = false;
  @observable previewPageBusy = false;
  @observable previewPageUrl = "";
  @observable previewPageStatus = "";
  @observable previewPageScope = "original-trace";
  @observable previewCaseOrigin = "";
  @observable previewSavedDemoName = "";
  @observable previewSavedDemoOrigin = "";
  private previewSavedDemo: SavedDemo | null = null;
  private clearSavedDemoWarning(): void {
    this.previewSavedDemo = null;
    this.previewSavedDemoName = "";
  }
  async showSavedDemoPreview(demo: SavedDemo): Promise<void> {
    if (this.viewerMode || this.previewPageBusy) {
      return;
    }
    this.rememberPreviewFocus();
    this.previewSavedDemo = structuredClone(demo);
    this.previewSavedDemoName = demo.name;
    this.previewContextRevision++;
    this.previewChoicesGeneration++;
    this.previewPageGeneration++;
    this.previewRulesBusy = false;
    this.previewRulesError = "";
    this.previewRules = [];
    this.previewRuleSummary = "";
    this.previewContextBusy = false;
    this.requestedPreviewRule = null;
    this.requestedPreviewVariant = undefined;
    this.previewVariantSelection = undefined;
    this.previewVariantLocked = true;
    this.previewRequestSetId = demo.ownerId;
    this.previewPageId = demo.entryId;
    this.previewPageUrl = demo.url;
    this.previewPageScope = demo.scope;
    this.previewPageReference = undefined;
    this.previewSourceLabel = null;
    this.previewReusesScene = false;
    this.previewDocumentChoices = [];
    this.previewDocumentNote = "";
    this.previewPageMode = "captured";
    this.previewPageStatus = "";
    this.previewDraftDirty = false;
    this.previewDraftExcluded = false;
    this.previewPageScripts.checked = false;
    const current = await renderPresentation(this, () => [
      this.previewPageGeneration,
      this.previewContextRevision,
      this.view,
    ]);
    if (current()) {
      this.previewPageDialog.showModal();
    }
  }
  @observable previewReportAvailable = false;
  @observable previewReportSetId = "";
  @observable previewReportLoaded = false;
  private previewRequestSetId = "";
  @observable previewReportBusy = false;
  @observable previewReportError = "";
  @observable previewReportSummary = "";
  @observable previewReportUrl = "";
  @observable previewResourceRows: Array<{
    id: string;
    sourceId: string;
    sourceAvailable: boolean;
    method: string;
    url: string;
    source: string;
    size: string;
    time: string;
    decision: string;
  }> = [];
  @observable previewRequestRows: Array<{
    id: string;
    method: string;
    url: string;
    outcome: string;
    reason: string;
    ruleId: string;
    sourceId: string;
    sha256: string;
    comparable: boolean;
  }> = [];
  @observable previewRuleRows: PreviewRuleSnapshot[] = [];
  @observable previewSceneAvailable = false;
  @observable previewPageMode = "captured";
  @observable previewRulesBusy = false;
  @observable previewRulesError = "";
  @observable previewRuleSummary = "";
  @observable previewRules: Array<{ id: string; name: string; included: boolean; state: string }> =
    [];
  @observable previewDraftDirty = false;
  @observable previewDraftExcluded = false;
  private previewRulesGeneration: number | undefined;
  private requestedPreviewVariant: ExperimentSelection | undefined;
  private previewVariantSelection: ExperimentSelection | undefined;
  private previewSceneVariant: ExperimentSelection | undefined;
  private requestedPreviewVariantLatest = false;
  @observable previewVariantLocked = false;
  @observable previewVariantText = "";
  private previewChoicesGeneration = 0;
  private previewPageGeneration = 0;
  @observable previewReusesScene = false;
  private previewSceneUrl = "";
  private previewSceneScope = "original-trace";
  private previewSourceLabel: string | null = null;
  private previewPageReference: ExperimentPreviewPage | undefined;
  private requestedPreviewRule: string | null = null;
  previewReportDialog!: HTMLDialogElement;
  private previewReportLabel = "";
  private previewReportRowsLabel = "";
  private previewReportVariantContext:
    { label: string; selection: NonNullable<ResponsePreviewIntent["variant"]> } | undefined;
  private previewReportGeneration = 0;
  private previewSourceGeneration = 0;
  private previewReportFocus: HTMLElement | null = null;

  previewPageDialog!: HTMLDialogElement;
  previewPageScripts!: HTMLInputElement;
  private previewPageId = "";
  private previewPageOperation = "";

  private previewNotificationQueued = false;
  private notifyPreviewSurface(): void {
    if (this.previewNotificationQueued) {
      return;
    }
    this.previewNotificationQueued = true;
    queueMicrotask(() => {
      this.previewNotificationQueued = false;
      if (this.isConnected) {
        this.$emit("preview-state-change", undefined);
      }
    });
  }
  previewCaseOriginChanged(): void {
    this.notifyPreviewSurface();
  }
  previewSavedDemoNameChanged(): void {
    this.notifyPreviewSurface();
  }
  previewSavedDemoOriginChanged(): void {
    this.notifyPreviewSurface();
  }
  previewComparisonBaselineLabelChanged(): void {
    this.notifyPreviewSurface();
  }
  previewContextBusyChanged(): void {
    this.notifyPreviewSurface();
  }
  previewDocumentChoicesChanged(): void {
    this.notifyPreviewSurface();
  }
  previewDocumentNoteChanged(): void {
    this.notifyPreviewSurface();
  }
  previewDraftDirtyChanged(): void {
    this.notifyPreviewSurface();
  }
  previewDraftExcludedChanged(): void {
    this.notifyPreviewSurface();
  }
  previewPageAvailableChanged(): void {
    this.notifyPreviewSurface();
  }
  previewPageBusyChanged(): void {
    this.notifyPreviewSurface();
  }
  previewPageModeChanged(): void {
    this.notifyPreviewSurface();
  }
  previewPageScopeChanged(): void {
    this.notifyPreviewSurface();
  }
  previewPageStatusChanged(): void {
    this.notifyPreviewSurface();
  }
  previewPageUrlChanged(): void {
    this.notifyPreviewSurface();
  }
  previewReportAvailableChanged(): void {
    this.notifyPreviewSurface();
  }
  previewReportBusyChanged(): void {
    this.notifyPreviewSurface();
  }
  previewReportErrorChanged(): void {
    this.notifyPreviewSurface();
  }
  previewReportSetIdChanged(): void {
    this.notifyPreviewSurface();
  }
  previewReportLoadedChanged(): void {
    this.notifyPreviewSurface();
  }
  previewReportSummaryChanged(): void {
    this.notifyPreviewSurface();
  }
  previewReportUrlChanged(): void {
    this.notifyPreviewSurface();
  }
  previewRequestRowsChanged(): void {
    this.notifyPreviewSurface();
  }
  previewResourceRowsChanged(): void {
    this.notifyPreviewSurface();
  }
  previewReusesSceneChanged(): void {
    this.notifyPreviewSurface();
  }
  previewRuleRowsChanged(): void {
    this.notifyPreviewSurface();
  }
  previewRuleSummaryChanged(): void {
    this.notifyPreviewSurface();
  }
  previewRulesChanged(): void {
    this.notifyPreviewSurface();
  }
  previewRulesBusyChanged(): void {
    this.notifyPreviewSurface();
  }
  previewRulesErrorChanged(): void {
    this.notifyPreviewSurface();
  }
  previewSceneAvailableChanged(): void {
    this.notifyPreviewSurface();
  }
  previewVariantLockedChanged(): void {
    this.notifyPreviewSurface();
  }
  previewVariantTextChanged(): void {
    this.notifyPreviewSurface();
  }
  private previewReturnFocus: HTMLElement | null = null;
  rememberPreviewFocus(): void {
    const root = this.getRootNode(),
      active = root instanceof ShadowRoot ? root.activeElement : document.activeElement;
    this.previewReturnFocus =
      active instanceof HTMLElement &&
      active.getClientRects().length &&
      !this.requestActionsMenu?.contains(active)
        ? active
        : this.actionsButton;
  }
  private restorePreviewFocus(): void {
    const target = this.previewReturnFocus;
    if (target?.isConnected && target.getClientRects().length) {
      target.focus({ preventScroll: true });
    }
  }
  @observable savingTrace = false;
  private traceSaveOperation = 0;
  @observable saveTraceStatus = "";
  @observable saveTraceOpen = false;
  @observable saveTraceCompleted = 0;
  @observable saveTraceTotal = 0;
  saveTraceDialog!: HTMLDialogElement;
  saveTraceForm!: HTMLFormElement;
  @observable importingTrace = false;
  @observable pickingTrace = false;
  @observable openingViewer = false;
  viewMenu!: HTMLElement;
  viewMenuButton!: HTMLButtonElement;
  @observable showTraceImportHelp = initialState.showTraceImportHelp;
  @observable importStatus = "";
  @observable importReceiptTraceId = "";
  private netlogsClearedDuringImport: Map<string, ClearedNetlog> | null = null;
  importButton!: HTMLButtonElement;
  filesMenu!: HTMLElement;
  filesMenuButton!: HTMLButtonElement;
  @observable importPercent = 0;
  @observable openedTraceName = "";
  @observable traceMetadataRows: TraceMetadata[] = [];
  @observable metadataTraceOptions: Array<{ id: string; label: string }> = [];
  @observable metadataTraceId = "";
  @observable metadataDetails = captureDetails();
  @observable metadataPath = "";
  @observable originalInfoOpen = false;
  toggleOriginalInfo(event: Event): void {
    this.originalInfoOpen = (event.currentTarget as HTMLDetailsElement).open;
  }
  @observable metadataOpen = false;
  @observable captureReturnAvailable = false;
  @observable selectedNetlogAvailable = false;
  private captureBookmark: { button: HTMLButtonElement; top: number } | null = null;
  @observable sourceRequestIdentity = "";
  @observable metadataError = "";
  @observable metadataBusy = false;
  @observable metadataRequestBusy = false;
  archivePicker!: NetlogArchivePicker;
  openTraceDialog!: HTMLDialogElement;
  metadataDialog!: HTMLDialogElement;
  metadataScroller!: HTMLElement;
  metadataSourceSelect!: HTMLSelectElement;
  metadataEventBrowser!: NetlogDiagnostics;
  private metadataGeneration = 0;
  private metadataRequestedTraceId: string | undefined;
  private traceMetadataRequest = 0;
  private traceMetadataRevision = 0;
  private metadataNavigation = 0;
  private metadataReturnFocus: HTMLElement | null = null;
  private metadataRequestOrigin: {
    utc: boolean;
    id: string;
    url: string;
    returnFocus: HTMLElement | null;
  } | null = null;
  private openedTracePath = "";
  private importOperation = "";
  private importCancellationRequested = false;
  private openedFileQueue: Array<{ path: string; ask: boolean; shareAsCase?: boolean }> = [];
  private nativeUnlisteners: UnlistenFn[] = [];
  @attr view = "traffic";
  @attr lifecycle: Lifecycle = "stopped";
  @attr pending = "";
  @observable preferences = defaultWorkspace();
  @observable autoresponseState: AutomationStatus | null = null;
  @observable autoresponsePending = false;
  @observable sessions: Row[] = [];
  @observable columns: Column[] = [];
  @observable headerTableColumns: Array<HeaderColumn & { key: string; label: string }> = [];
  @observable headerSearchLabel = "";
  @observable headerSearchMessage = "";
  @observable headerMenuLabel = "";
  @observable headerMenuHighlighted = false;
  @observable headerMenuHasSearch = false;
  @observable headerMenuX = "12px";
  @observable headerMenuY = "80px";
  headerColumnsDialog!: HTMLDialogElement;
  headerNameInput!: HTMLInputElement;
  headerSideInput!: HTMLSelectElement;
  headerMenu!: HTMLElement;
  headerMenuInput!: HTMLInputElement;
  private headerMenuColumn: HeaderColumn | null = null;
  private addedHeaderKey: string | null = null;
  private headerMenuReturn: HTMLElement | null = null;
  private headerSearch: HeaderColumnSearch | null = null;
  private pendingHeaderSearch: HeaderColumnSearch | null = null;
  private headerHighlights: HeaderColumn[] = [];
  private readonly headerMenuPlacement = new MeasuredMenu(
    () => this.headerMenu,
    (x, y) => {
      this.headerMenuX = x;
      this.headerMenuY = y;
    },
  );
  private extensionReveal = 0;
  @observable extensionRetryVisible = false;
  @observable extensionHighlightLimit = false;
  @observable extensionTableColumns: Array<{
    width: number;
    hint: string;
    key: string;
    name: string;
    title: string;
    dimension: TrafficDimension;
  }> = [];
  @observable extensionSettingsColumns: Array<{
    highlightNotice: string;
    highlights: Array<{ value: string; color: string }>;
    colors: string[];
    key: string;
    label: string;
    checked: boolean;
    disabled: boolean;
  }> = [];
  @observable extensionColumnSelectionBlocked = false;
  @observable extensionColumnError = "";
  @observable trafficColumnCount = 0;
  @observable extensionColumnSettingsVisible = false;
  private columnSettingsOpen = false;
  private extensionSelection: string[] | undefined;
  private readonly highlightFacets = new Map<
    string,
    {
      counts?: Map<string, number>;
      retained: Set<string>;
      focused?: string;
      notice: string;
      loading: boolean;
      again: boolean;
    }
  >();
  private classifications = new TrafficClassifications(
    () => this.preferences.extensionColumns ?? NO_EXTENSION_KEYS,
    async () => await this.extensionCatalogChanged(),
    () => this.refreshClassificationCells(),
  );
  viewMenuKey(event: KeyboardEvent): void {
    if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      this.closePopover(this.viewMenu, this.viewMenuButton);
    }
  }
  extensionSettingsToggled(event: Event): void {
    if (event.target instanceof HTMLDetailsElement) {
      this.columnSettingsOpen = event.target.open;
    }
    const visible = this.columnSettingsOpen && !!this.viewMenu?.matches(":popover-open");
    if (visible === this.extensionColumnSettingsVisible) {
      return;
    }
    this.extensionColumnSettingsVisible = visible;
    this.rebuildExtensionOptions();
  }
  highlightOptionsToggled(key: string, event: Event): void {
    const details = event.currentTarget as HTMLDetailsElement;
    if (!details.open || !this.extensionColumnSettingsVisible || !details.isConnected) {
      this.highlightFacets.delete(key);
      return;
    }
    const column = this.classifications.columns.find((item) => item.key === key);
    if (!column?.observedOnly?.length) {
      return;
    }
    this.highlightFacets.set(key, {
      retained: new Set(),
      notice: "Checking traffic for other algorithms…",
      loading: false,
      again: false,
    });
    this.rebuildExtensionOptions();
    void this.loadHighlightFacets(key);
  }
  highlightFocused(key: string, value: string): void {
    const state = this.highlightFacets.get(key);
    if (state) {
      state.focused = value;
    }
  }
  highlightBlurred(key: string, event: FocusEvent): void {
    const state = this.highlightFacets.get(key);
    if (!state?.focused) {
      return;
    }
    const value = state.focused;
    delete state.focused;
    // Keep the click target still while pointer focus is changing.
    if (
      state.retained.has(value) ||
      !this.classifications.columns
        .find((column) => column.key === key)
        ?.observedOnly?.includes(value) ||
      state.counts?.get("text:" + value.toLowerCase()) ||
      (event.relatedTarget as HTMLElement | null)?.matches(":active")
    ) {
      return;
    }
    queueMicrotask(() => {
      if (this.highlightFacets.get(key) === state) {
        this.rebuildExtensionOptions();
      }
    });
  }
  private async loadHighlightFacets(key: string): Promise<void> {
    const state = this.highlightFacets.get(key);
    if (!state) {
      return;
    }
    if (state.loading) {
      state.again = true;
      return;
    }
    state.loading = true;
    do {
      state.again = false;
      const current = captureRenderScope(this, () => [
        this.highlightFacets.get(key),
        this.classifications.choices,
        this.queryRevision,
        this.facetRevision,
      ]);
      try {
        const page = await extensionFacets(this.trafficQuery(), key);
        if (!current()) {
          continue;
        }
        state.counts = new Map(page.options.map((option) => [option.key, option.count]));
        state.notice = page.omittedEntries
          ? "Some requests could not be checked. Narrow Traffic and try again."
          : "";
      } catch {
        if (!current()) {
          continue;
        }
        state.counts?.clear();
        state.notice = "Couldn’t check other algorithms. Reopen Highlight rows to retry.";
      }
      this.rebuildExtensionOptions();
    } while (state.again && this.highlightFacets.get(key) === state);
    state.loading = false;
  }
  private rebuildExtensionOptions(): void {
    if (!this.extensionColumnSettingsVisible) {
      this.highlightFacets.clear();
      this.extensionSettingsColumns = [];
      this.extensionColumnSelectionBlocked = false;
      return;
    }
    const chosen = this.preferences.extensionColumns ?? NO_EXTENSION_KEYS,
      choices = this.classifications.choices,
      known = new Set(choices.map((column) => column.key));
    this.extensionHighlightLimit = (this.preferences.extensionHighlights?.length ?? 0) >= 8 * 32;
    this.extensionSettingsColumns = [
      ...choices.map((column) => {
        const state = this.highlightFacets.get(column.key);
        const colors = new Map(
          this.preferences.extensionHighlights
            ?.filter((rule) => rule.column === column.key)
            .map((rule) => [rule.value, rule.color]),
        );
        // Keep a configured entry in place if the user turns it off while editing.
        for (const value of colors.keys()) {
          state?.retained.add(value);
        }
        const labels = chosen.includes(column.key)
          ? availableLabels(
              column,
              state?.counts,
              (value) =>
                colors.has(value) || state?.focused === value || !!state?.retained.has(value),
            )
          : [];
        return {
          key: column.key,
          label: column.name + " · " + column.extensionName,
          highlightNotice: state?.notice ?? "",
          highlights: labels.map((value) => ({ value, color: colors.get(value) ?? "" })),
        };
      }),
      ...chosen
        .filter((key) => !known.has(key))
        .map((key) => ({ key, label: "Unavailable: " + key, highlights: [], highlightNotice: "" })),
    ].map((column) => ({
      ...column,
      colors: [...new Set(column.highlights.map((rule) => rule.color).filter(Boolean))],
      checked: chosen.includes(column.key),
      disabled: !chosen.includes(column.key) && chosen.length >= 8,
    }));
    this.extensionColumnSelectionBlocked = this.extensionSettingsColumns.some(
      (column) => column.disabled,
    );
  }
  private updateExtensionRetry(): void {
    this.extensionRetryVisible =
      !!this.extensionTableColumns.length &&
      this.sessions.some((row) => !row.loading && row.extensionCells[0]?.failed);
  }
  retryExtensionLabels(key: string, event: Event): void {
    // The retry button can disappear before this click reaches the list background.
    event.stopPropagation();
    this.extensionHeading(key)?.focus({ preventScroll: true });
    this.classifications.retry();
  }
  private refreshClassificationCells(): void {
    this.extensionColumnError = this.classifications.error;
    const hasColumns = this.extensionTableColumns.length > 0;
    if (!hasColumns && this.sessions.every((row) => row.extensionCells === NO_EXTENSION_CELLS)) {
      return;
    }
    let changed = false;
    const rows = this.sessions.map((row) => {
      const cells = hasColumns ? this.classifications.cells(row.id) : NO_EXTENSION_CELLS;
      if (cells === row.extensionCells) {
        return row;
      }
      changed = true;
      return {
        ...row,
        extensionCells: cells,
        highlight: row.loading ? "" : rowHighlight(cells, this.preferences.extensionHighlights),
        extensionDescription: row.loading ? "" : cells.map((cell) => cell.title).join(", "),
      };
    });
    if (changed) {
      this.sessions = rows;
    }
    this.updateExtensionRetry();
  }
  private async extensionCatalogChanged(): Promise<void> {
    this.rebuildExtensionColumns();
    this.updateColumnMetrics();
    this.refreshClassificationCells();
    if (this.extensionTableColumns.length) {
      this.classifications.schedule(this.sessions.map((row) => row.id));
    }
    const hasExtensionFilters = this.filterGroups.some((group) =>
      extensionColumnKey(group.dimension),
    );
    if (hasExtensionFilters) {
      this.queryRevision++;
      void this.refreshSessions(undefined, true);
    }
    for (const key of this.highlightFacets.keys()) {
      void this.loadHighlightFacets(key);
    }
    // Counts for ordinary fields also depend on active extension filters. Do
    // not rely on a successful Traffic query to replace an invalidated reply.
    if (this.pickerOpen && (hasExtensionFilters || extensionColumnKey(this.pickerDimension))) {
      if (!this.pickerFields.some((field) => field.id === this.pickerDimension)) {
        await this.closePicker();
      } else {
        this.pickerGeneration++;
        this.pickerLoading = true;
        await this.rebuildPickerOptions();
        void this.loadFacets();
      }
    }
  }
  private rebuildExtensionColumns(): void {
    this.extensionSelection = this.preferences.extensionColumns ?? NO_EXTENSION_KEYS;
    for (const key of this.highlightFacets.keys()) {
      if (
        !this.classifications.columns.some(
          (column) => column.key === key && column.observedOnly?.length,
        )
      ) {
        this.highlightFacets.delete(key);
      }
    }
    this.extensionTableColumns = this.classifications.columns.map((column) => ({
      ...column,
      dimension: `extension:${column.key}` as const,
      title: column.name + " · Extension: " + column.extensionName,
      width: column.upstreamTls === "algorithms" ? 232 : 180,
      hint:
        column.upstreamTls === "algorithms"
          ? "PQC marks a post-quantum key exchange or signature in the upstream handshake. Click to filter."
          : column.upstreamServerCaKey
            ? "Checks issuers and roots in verified server paths for " +
              caCurveNames[column.upstreamServerCaKey] +
              " keys. Excludes the leaf certificate. Click to filter."
            : column.name + " · Extension: " + column.extensionName + " · Click to filter",
    }));
    this.refreshPickerFields();
    this.extensionColumnError = this.classifications.error;
    this.rebuildExtensionOptions();
  }
  private refreshPickerFields(): void {
    const fields = this.classifications.columns.map((column) => ({
      id: `extension:${column.key}` as const,
      label: column.name + " · " + column.extensionName,
      numeric: false,
      placeholder: "",
    }));
    // Applied filters and retained drafts must remain reachable when their
    // extension is disabled or its column is hidden.
    const dimensions = new Set([
      ...this.filterGroups.map((group) => group.dimension),
      ...this.pickerDrafts.keys(),
    ]);
    for (const dimension of dimensions) {
      const key = extensionColumnKey(dimension);
      if (!key || fields.some((field) => field.id === dimension)) {
        continue;
      }
      const column = this.classifications.choices.find((choice) => choice.key === key);
      fields.push({
        id: `extension:${key}`,
        label: column
          ? column.name + " · " + column.extensionName
          : "Unavailable extension: " + key,
        numeric: false,
        placeholder: "",
      });
    }
    this.pickerFields = [...filterDimensions, ...fields].map((field) => pickerFieldChoice(field));
    this.refreshChips();
  }
  private isTlsAlgorithmPicker(): boolean {
    const key = extensionColumnKey(this.pickerDimension);
    return (
      !!key &&
      this.classifications.choices.some(
        (column) => column.key === key && column.upstreamTls === "algorithms",
      )
    );
  }
  private pickerChoices(dimension = this.pickerDimension): FilterChoice[] {
    const key = extensionColumnKey(dimension);
    if (!key) {
      return fixedFilterChoices(dimension);
    }
    const column = this.classifications.choices.find((choice) => choice.key === key);
    const focused = (this.getRootNode() as ShadowRoot).activeElement?.id;
    const visible = column
      ? availableLabels(
          column,
          this.pickerCounts,
          (_, id) =>
            focused === "filter-option-" + id ||
            this.pickerInitialValues.has(id) ||
            this.pickerValues.some((value) => filterValueKey(value) === id),
        )
      : [];
    const labels = new Map(visible.map((label) => [label.toLowerCase(), label]));
    return [
      ...Array.from(labels, ([value, label]) => ({
        key: "text:" + value,
        label,
        value: { kind: "text" as const, value: label },
      })),
      ...(column?.upstreamTls === "algorithms"
        ? []
        : [{ key: "unavailable", label: "No match", value: { kind: "unavailable" as const } }]),
    ];
  }
  refreshExtensionColumns(): void {
    this.classifications.disconnect();
    void this.classifications.connect();
  }
  private extensionHeading(key: string): HTMLElement | null {
    return (this.getRootNode() as ShadowRoot).getElementById("extension-heading-" + key);
  }
  async setExtensionColumn(key: string, event: Event): Promise<void> {
    const checked = (event.currentTarget as HTMLInputElement).checked,
      previous = this.preferences.extensionColumns ?? [];
    if (checked && previous.length >= 8) {
      (event.currentTarget as HTMLInputElement).checked = false;
      return;
    }
    const reveal = ++this.extensionReveal;
    const scroller = this.sessionScroller,
      left = scroller.scrollLeft;
    this.classifications.invalidate();
    this.patchPreferences({
      extensionColumns: checked ? [...previous, key] : previous.filter((value) => value !== key),
    });
    if (!checked) {
      return;
    }
    await this.$whenRendered();
    if (
      reveal !== this.extensionReveal ||
      !this.isConnected ||
      this.view !== "traffic" ||
      this.timelineMode ||
      scroller.scrollLeft !== left
    ) {
      return;
    }
    // Reveal the appended column once without moving focus out of the View menu.
    if (this.extensionHeading(key)) {
      scroller.scrollLeft = scroller.scrollWidth - scroller.clientWidth;
    }
  }
  setExtensionHighlight(column: string, value: string, event: Event): void {
    const color = (event.currentTarget as HTMLSelectElement).value as
      ExtensionHighlight["color"] | "";
    const rules = (this.preferences.extensionHighlights ?? []).filter(
      (rule) => rule.column !== column || rule.value !== value,
    );
    if (color) {
      rules.push({ column, value, color });
    }
    this.patchPreferences({ extensionHighlights: rules });
    this.rebuildExtensionOptions();
  }
  private rebuildHeaderColumns(): void {
    const columns = (this.preferences.headerColumns ?? []).map((column) => ({
      ...column,
      key: headerColumnKey(column),
      label: headerColumnLabel(column),
    }));
    if (
      columns.length === this.headerTableColumns.length &&
      columns.every(({ key }, index) => key === this.headerTableColumns[index]?.key)
    ) {
      return;
    }
    this.headerTableColumns = columns;
    const keys = new Set(columns.map(({ key }) => key));
    if (this.headerMenuColumn && !keys.has(headerColumnKey(this.headerMenuColumn))) {
      this.closeHeaderMenu(null);
    }
    this.headerHighlights = this.headerHighlights.filter((column) =>
      keys.has(headerColumnKey(column)),
    );
    if (this.pendingHeaderSearch && !keys.has(headerColumnKey(this.pendingHeaderSearch.column))) {
      this.pendingHeaderSearch = null;
    }
    if (!this.pendingHeaderSearch) {
      this.headerSearchMessage = "";
    }
    if (this.headerSearch && !keys.has(headerColumnKey(this.headerSearch.column))) {
      this.setHeaderSearch(null);
    }
    this.refreshHeaderView();
  }
  openHeaderColumnsDialog(): void {
    this.closePopover(this.viewMenu, this.viewMenuButton);
    this.headerSideInput.value = "request";
    this.headerNameInput.value = "";
    this.clearHeaderNameError();
    this.headerColumnsDialog.showModal();
  }
  closeHeaderColumnsDialog(): void {
    this.headerColumnsDialog.close();
  }
  async headerColumnsDialogClosed(): Promise<void> {
    const key = this.addedHeaderKey;
    this.addedHeaderKey = null;
    if (this.headerColumnsDialog.open || this.view !== "traffic") {
      return;
    }
    this.viewMenuButton.focus({ preventScroll: true });
    if (!key) {
      return;
    }
    await this.$whenRendered();
    if (
      this.headerColumnsDialog.open ||
      this.view !== "traffic" ||
      (this.getRootNode() as ShadowRoot).activeElement !== this.viewMenuButton
    ) {
      return;
    }
    const button = this.trafficTable.querySelector<HTMLButtonElement>(
      `[data-header-key="${CSS.escape(key)}"]`,
    );
    button?.focus({ preventScroll: true });
    button?.scrollIntoView({ block: "nearest", inline: "nearest", behavior: "instant" });
  }
  clearHeaderNameError(): void {
    this.headerNameInput.setCustomValidity("");
  }
  addHeaderColumn(event: SubmitEvent): void {
    event.preventDefault();
    const columns = this.preferences.headerColumns ?? [];
    const name = this.headerNameInput.value.trim().toLowerCase();
    const side = this.headerSideInput.value === "response" ? "response" : "request";
    const column = { name, side } as const;
    const error = !validHeaderColumnName(name)
      ? "Enter a valid HTTP header name."
      : columns.some((entry) => headerColumnKey(entry) === headerColumnKey(column))
        ? "This header already has a column."
        : columns.length >= 8
          ? "Remove a header column before adding another."
          : "";
    if (error) {
      this.headerNameInput.setCustomValidity(error);
      this.headerNameInput.reportValidity();
      return;
    }
    this.addedHeaderKey = headerColumnKey(column);
    this.patchPreferences({ headerColumns: [...columns, column] });
    this.closeHeaderColumnsDialog();
  }
  openHeaderColumnMenu(key: string, event: MouseEvent): void {
    event.preventDefault();
    const column = (this.preferences.headerColumns ?? []).find(
      (entry) => headerColumnKey(entry) === key,
    );
    if (!column) {
      return;
    }
    const source = event.currentTarget as HTMLElement;
    this.headerMenuColumn = column;
    this.headerMenuReturn = source;
    this.headerMenuLabel = headerColumnLabel(column);
    this.headerMenuHighlighted = this.headerHighlights.some(
      (entry) => headerColumnKey(entry) === key,
    );
    const search = this.headerSearch;
    const value = search && headerColumnKey(search.column) === key ? search.value : null;
    this.headerMenuHasSearch = value !== null;
    this.headerMenuInput.value = value ?? "";
    this.clearHeaderSearchError();
    if (!this.headerMenu.matches(":popover-open")) {
      this.headerMenu.showPopover({ source });
    }
    this.headerMenuPlacement.open(menuAnchor(event, source));
    this.headerMenuInput.focus({ preventScroll: true });
  }
  editHeaderSearch(event: MouseEvent): void {
    if (this.headerSearch) {
      this.openHeaderColumnMenu(headerColumnKey(this.headerSearch.column), event);
    }
  }
  headerMenuToggled(event: ToggleEvent): void {
    if (event.newState === "closed" && !this.headerMenu.matches(":popover-open")) {
      this.headerMenuPlacement.close();
      this.headerMenuColumn = null;
      this.headerMenuReturn = null;
    }
  }
  headerMenuKey(event: KeyboardEvent): void {
    if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      this.closeHeaderMenu();
    }
  }
  private closeHeaderMenu(returnFocus = this.headerMenuReturn): void {
    this.headerMenu.hidePopover();
    if (returnFocus?.isConnected) {
      returnFocus.focus({ preventScroll: true });
    }
  }
  private refreshHeaderView(): void {
    this.queryRevision++;
    if (this.isConnected) {
      void this.refreshSessions(undefined, true);
    }
  }
  private setHeaderSearch(search: HeaderColumnSearch | null): void {
    this.pendingHeaderSearch = null;
    this.headerSearchMessage = "";
    this.headerSearch = search;
    this.headerSearchLabel = search
      ? `${headerColumnLabel(search.column)} contains “${search.value}”`
      : "";
    this.refreshChips();
  }
  applyHeaderSearch(event: SubmitEvent): void {
    event.preventDefault();
    const column = this.headerMenuColumn;
    if (!column) {
      return;
    }
    const value = this.headerMenuInput.value.trim();
    if (!value || /\p{Cc}/u.test(value)) {
      this.headerMenuInput.setCustomValidity(
        value ? "Enter text without tabs or control characters." : "Enter a value to search.",
      );
      this.headerMenuInput.reportValidity();
      return;
    }
    this.pendingHeaderSearch = { column, value };
    this.headerSearchMessage = "Searching header values…";
    this.closeHeaderMenu();
    this.refreshHeaderView();
  }
  clearHeaderSearchError(): void {
    this.headerMenuInput.setCustomValidity("");
  }
  clearHeaderSearch(): void {
    if (this.headerMenu.matches(":popover-open")) {
      this.closeHeaderMenu(this.filterButton);
    } else {
      this.filterButton.focus({ preventScroll: true });
    }
    this.setHeaderSearch(null);
    this.refreshHeaderView();
  }
  toggleHeaderHighlights(): void {
    const column = this.headerMenuColumn;
    if (!column) {
      return;
    }
    const key = headerColumnKey(column);
    this.headerHighlights = this.headerMenuHighlighted
      ? this.headerHighlights.filter((entry) => headerColumnKey(entry) !== key)
      : [...this.headerHighlights, column];
    this.closeHeaderMenu();
    this.refreshHeaderView();
  }
  removeHeaderColumn(): void {
    if (this.headerMenuColumn) {
      const key = headerColumnKey(this.headerMenuColumn);
      this.closeHeaderMenu(this.viewMenuButton);
      this.patchPreferences({
        headerColumns: (this.preferences.headerColumns ?? []).filter(
          (column) => headerColumnKey(column) !== key,
        ),
      });
    }
  }
  @observable settingsColumns: Array<{ id: ColumnId; label: string; visible: boolean }> = [];
  @observable selectedSessionId: string | null = null;
  @observable selectedTrafficCount = 0;
  @observable trafficSelectionText = "";
  @observable trafficCreateLabel = "Create saved responses…";
  @observable removingTraffic = false;
  @observable trafficUndoText = "";
  @observable trafficMenuX = "12px";
  @observable trafficMenuY = "80px";
  private trafficMenuAnchor: MenuPoint = { x: 8, y: 8 };
  private readonly trafficMenuPlacement = new MeasuredMenu(
    () => this.trafficMenu,
    (x, y) => {
      this.trafficMenuX = x;
      this.trafficMenuY = y;
    },
  );
  trafficMenuToggled(event: ToggleEvent): void {
    if (event.newState === "open") {
      this.trafficMenuPlacement.open(this.trafficMenuAnchor);
      // Autofocus owns keys immediately. A queued toggle must not reset a
      // navigation key already handled by the menu or reclaim focus elsewhere.
      if ((this.getRootNode() as ShadowRoot).activeElement === this.trafficMenu) {
        this.actionMenuItems(this.trafficMenu)[0]?.focus({ preventScroll: true });
      }
    } else {
      this.trafficMenuPlacement.close();
    }
  }
  @observable windowsCommands = false;
  @observable commandBusy = false;
  @observable commandTitle = "Copy request";
  @observable commandText = "";
  @observable commandNotices: Array<{ id: string; text: string }> = [];
  @observable commandStatus = "";
  @observable commandFileRequired = false;
  @observable commandFileAvailable = false;
  commandDialog!: HTMLDialogElement;
  commandPreview!: HTMLTextAreaElement;
  private commandSourceId = "";
  private commandFormat: RequestCommandFormat = "curl";
  trafficMenu!: HTMLElement;
  trafficClearButton!: HTMLButtonElement;
  trafficUndoButton!: HTMLButtonElement;
  trafficRedoButton!: HTMLButtonElement;
  private trafficSelection = new ListSelection();
  selectedTrafficIds(): string[] {
    return [...this.trafficSelection.ids];
  }
  filteredCaptureScope(): { label: string; query: TrafficQuery } | null {
    const query = this.trafficQuery();
    const hasFilter =
      query.search ||
      query.searchResultId ||
      query.fetchDestinations.length ||
      query.filters.length ||
      query.filterGroups.length ||
      query.extensionFilters.length ||
      query.headerSearch;
    if (!this.incidentWindow && !hasFilter) {
      return null;
    }
    const label = this.incidentWindow
      ? hasFilter
        ? "Current filter and incident window"
        : "Current incident window"
      : "Current filter";
    return { label, query };
  }
  workspaceFilesAction(name: string): void {
    this.filesMenu.hidePopover();
    this.filesMenuButton.focus();
    this.dispatchEvent(
      new CustomEvent(name, {
        bubbles: true,
        composed: true,
        detail: { source: this.filesMenuButton },
      }),
    );
  }
  resumeWorkspaceCapture(): void {
    if (this.workspaceResumeCapture) {
      this.$emit("resume-workspace-capture", this.workspaceResumeCapture.name);
    }
  }
  canResumeWorkspaceCapture(): boolean {
    return (
      this.view === "traffic" &&
      this.lifecycle === "stopped" &&
      !this.pending &&
      this.retainedTrafficCount === 0 &&
      this.traceMetadataRows.length === 0 &&
      !this.importingTrace &&
      !this.searchText &&
      !this.filterCount &&
      !this.openingSavedFile &&
      this.openedFileQueue.length === 0 &&
      !this.openTraceDialog.open
    );
  }
  private trafficSelectionRevision = 0;
  private trafficUndoTimer: number | undefined;
  @observable private trafficUndo: TrafficRemoval[] = [];
  @observable private trafficRedo: TrafficRemoval[] = [];
  @observable selectedDetail: SessionDetail | null = null;
  @observable scriptDetails: DeveloperEvidence[] = [];
  @observable streamPanel = false;
  showStream(value: boolean): void {
    this.streamPanel = value;
  }
  @observable selectedMethodText = "—";
  @observable selectedUrlText = "Select a request";
  @observable selectedUrlTitle = "Show full URL";
  @observable previewUrlBoundary = "";
  @observable urlSource: CaptureTextSource | null = null;
  @observable selectedStatusText = "No response";
  @observable selectedTone = "pending";
  @observable inspectorSide = "response";
  @observable inspectorExpanded = false;
  @observable expandedRequestSplit = 45;
  inspectorExpandButton!: HTMLButtonElement;
  private compactInspection: {
    id: string | null;
    listTop: number;
    listAnchor: ReturnType<VirtualList["anchor"]>;
    listLeft: number;
    scroll: Array<{ element: HTMLElement; top: number; left: number }>;
  } | null = null;
  async toggleInspector(): Promise<void> {
    const focus = captureFocus(this);
    if (!this.selectedSessionId && !this.inspectorExpanded) {
      return;
    }
    if (!this.inspectorExpanded) {
      this.compactInspection = {
        id: this.selectedSessionId,
        listTop: this.listOffset,
        listAnchor: this.virtualList.anchor(this.listOffset),
        listLeft: this.sessionScroller.scrollLeft,
        scroll: Array.from(this.querySelectorAll<HTMLElement>(".details-pane *"))
          .filter(
            (element) =>
              element.scrollTop ||
              element.scrollLeft ||
              element.scrollHeight > element.clientHeight ||
              element.scrollWidth > element.clientWidth,
          )
          .map((element) => ({ element, top: element.scrollTop, left: element.scrollLeft })),
      };
      this.expandedRequestSplit = this.preferences.requestSplit;
      this.inspectorExpanded = true;
      const current = captureRenderScope(this, () => [
        this.inspectorExpanded,
        this.compactInspection,
        this.selectedSessionId,
        this.view,
      ]);
      await this.$whenRendered();
      if (current() && focus()) {
        this.inspectorExpandButton.focus({ preventScroll: true });
      }
    } else {
      const previous = this.compactInspection;
      this.compactInspection = null;
      this.inspectorExpanded = false;
      this.requestShare = this.preferences.requestSplit + "%";
      const current = captureRenderScope(this, () => [
        this.inspectorExpanded,
        this.compactInspection,
        this.selectedSessionId,
        this.view,
      ]);
      await this.$whenRendered();
      if (!current() || !focus()) {
        return;
      }
      if (previous) {
        this.listOffset = this.virtualList.restore(previous.listAnchor) ?? previous.listTop;
        this.sessionScroller.scrollLeft = previous.listLeft;
        if (previous.id === this.selectedSessionId) {
          for (const position of previous.scroll) {
            if (position.element.isConnected) {
              position.element.scrollTop = position.top;
              position.element.scrollLeft = position.left;
            }
          }
        }
      }
      this.scheduleViewport();
      await this.focusTraffic();
    }
  }
  showInspectorSide(side: string): void {
    this.inspectorSide = side;
  }
  onInspectorSideChange(event: CustomEvent<MessageSide>): void {
    this.showInspectorSide(event.detail);
  }
  @observable reuseDisabled = true;
  @observable reuseTitle = "";
  @observable matchedRuleId = "";
  @observable matchedRuleLabel = "Show matched rule";
  @observable sessionText = "Loading captured traffic…";
  @observable sessionKind = "progress";
  @observable followLatest = true;
  @observable followText = "Showing captured traffic";
  @observable totalMatched = 0;
  @observable retainedTrafficCount: number | null = null;
  @observable rowCount = 2;
  @observable topSpace = "0px";
  @observable bottomSpace = "0px";
  @observable activeRowId = "";
  private virtualList = new VirtualList();
  private trafficView: TrafficView | null = null;
  private rowCache = new Map<string, SessionSummary>();
  private staleRows = new Set<string>();
  private rowRevision = 0;
  private rowRequests = new Map<string, Promise<void>>();
  private rowObserver: ResizeObserver | null = null;
  private viewportStart = 0;
  private viewportEnd = 0;
  private renderFrame: number | undefined;
  private refreshTimer: number | undefined;
  private liveRefreshDirty = false;
  private liveRefreshRunning = false;
  private lastQueryStarted = -Infinity;
  private rowEstimate = 0;
  private scrollGeneration = 0;
  private latestScrollTop = 0;
  @observable sort: TrafficSort = { column: "request-number", direction: "ascending" };
  @observable sortLabel = "Request order";
  @observable filters: TrafficFilter[] = [];
  @observable filterGroups: TrafficFilterGroup[] = [];
  @observable filterChips: FilterChip[] = [];
  @observable filterCount = 0;
  @observable fetchDestinations: string[] = [];
  @observable fetchDestinationSummary = "All destinations";
  @observable fetchDestinationOptions = structuredClone(initialState.fetchDestinationOptions);
  @observable pickerFields = filterDimensions.map((field) => pickerFieldChoice(field));
  @observable pickerDimension: TrafficDimension = "traffic-type";
  @observable pickerLabel = "Traffic type";
  @observable pickerNumeric = false;
  @observable pickerCustom = false;
  @observable pickerSettingsOpen = false;
  private pickerSettingsTouched = false;
  @observable pickerRequirementsOpen = false;
  private pickerRequirementsTouched = false;
  @observable pickerSavedLabel = "Saved and custom values";
  @observable pickerSavedCount = 0;
  @observable pickerFavoriteCount = 0;
  @observable pickerFavoriteMatches = 0;
  @observable pickerFavoriteSearch = "";
  @observable pickerFavoriteSearchShown = false;
  @observable pickerAuthoringOpen = true;
  private pickerAuthoringTouched = false;
  @observable pickerObservedCount = 0;
  @observable pickerObservedOnlyLabel = "Use observed values only";
  @observable pickerShowCombine = false;
  @observable pickerCombineSummary = "No values selected. These groups add no restriction.";
  @observable pickerPlaceholder = "";
  @observable pickerOptions: PickerOption[] = [];
  @observable pickerMoreOptions: PickerOption[] = [];
  @observable pickerMembership = true;
  @observable pickerSavedOptions: SavedOption[] = [];
  @observable pickerSelectedOptions: SavedOption[] = [];
  @observable pickerRequirements: SavedOption[] = [];
  @observable pickerMode: NonNullable<TrafficFilterGroup["selectionMode"]> = "either";
  @observable pickerPaste = "";
  @observable pickerEntryError = "";
  @observable pickerLibraryError = "";
  @observable pickerLibraryLoading = false;
  @observable pickerFavoriteStatus = "";
  @observable pickerUndo = "";
  @observable pickerSaving = false;
  @observable pickerPreview = "After Apply · Loading…";
  private pickerCountPreview = "After Apply · Loading…";
  @observable pickerApplyLabel = "Apply filter";
  @observable pickerDirty = false;
  @observable pickerPendingSummary = "Apply updates all edited fields. Closing keeps this draft.";
  @observable filterDraftPending = false;
  private pickerDrafts = new Map<TrafficDimension, PickerDraft>();
  private pickerAppliedKey = "";
  @observable pickerObservedLabel = "Observed values";
  @observable pickerLiteral = false;
  @observable pickerPastePlaceholder = "Enter values separated by commas or newlines";
  filterPaste?: HTMLTextAreaElement;
  favoriteSearch?: HTMLInputElement;
  filterCombine!: HTMLElement;
  private pickerSavedValues: TrafficFilterValue[] = [];
  private favorites: TrafficFavorite[] = [];
  private pickerAuthoredConditions: TrafficFilter[] = [];
  private favoriteLoad = 0;
  private pickerReasons = new Map<string, string>();
  @observable pickerConstraints: TrafficFilter[] = [];
  @observable pickerLoading = false;
  @observable pickerError = "";
  @observable pickerOmission = "";
  @observable pickerScope = "";
  @observable pickerObserved = false;
  @observable pickerSearch = "";
  @observable pickerNextOffset: number | null = null;
  @observable pickerObservedTotal = 0;
  @observable pickerObservedShown = 0;
  @observable pickerCanMore = false;
  @observable pickerSuggestionHint = "";
  @observable pickerRange = false;
  @observable pickerTime = false;
  @observable pickerRangeInput = "text";
  @observable pickerRangeNotice = "";
  @observable pickerRangeKind = "";
  @observable pickerRangeUnit = "ms";
  @observable pickerRangeUnits: Array<{ value: string; label: string }> = [];
  @observable pickerPresets: Array<{ value: string; label: string }> = [];
  @observable pickerTimeZone = "";
  filterFrom!: HTMLInputElement;
  filterTo!: HTMLInputElement;
  observedSearch!: HTMLInputElement;
  private facetMore = false;
  private facetSearchTimer: number | undefined;
  @observable contextValues: ContextValue[] = [];
  @observable inspectorContextValues: ContextValue[] = [];
  @observable inspectorContextReady = false;
  @observable inspectorContextStatus = "Filter values unavailable.";
  private inspectorContextGeneration = 0;
  private inspectorContextRow: SessionSummary | null = null;
  private pickerOriginalTimeBounds: {
    from?: { text: string; value: string };
    to?: { text: string; value: string };
  } = {};
  @observable pickerOpen = false;
  @observable pickerMaxHeight = "500px";
  filterPicker!: HTMLElement;
  filterField!: HTMLSelectElement;
  filterButton!: HTMLButtonElement;
  private pickerValues: TrafficFilterValue[] = [];
  private pickerInitialValues = new Map<string, TrafficFilterValue>();
  private pickerInitialSavedValues = new Map<string, TrafficFilterValue>();
  private pickerRetainedSavedValues = new Map<string, TrafficFilterValue>();
  private pickerInitialRequirements = new Set<string>();
  private pickerOptionSections = new Map<string, boolean>();
  private pickerCounts = new Map<string, number>();
  private pickerCountOptions: TrafficFacetPage["options"] = [];
  private pickerGeneration = 0;
  private pickerSession = 0;
  private pickerReturn: HTMLElement | null = null;
  private facetPending: Promise<void> | null = null;
  private facetAgain = false;
  private facetRevision = 0;
  private trafficRevision = 0;
  private trafficClock: number | undefined;
  private trafficClockBusy = false;
  @observable streamDisclosureLabel = "";
  @observable streamDisclosureState = "";
  @observable streamDisclosureTiming = "";
  @observable streamDisclosureHttp = "";
  @observable streamTypeAction = "Filter stream type";
  @observable streamStateAction = "Filter stream state";
  streamDisclosure!: HTMLElement;
  streamTypeButton!: HTMLButtonElement;
  private disclosedStream: SessionSummary | null = null;
  private streamReturn: HTMLElement | null = null;
  trafficQuery(overrides: Partial<TrafficQuery> = {}): TrafficQuery {
    return {
      incidentWindow: this.incidentWindow,
      search: this.liveFilter,
      searchResultId: this.searchResultId,
      sort: this.sort,
      fetchDestinations: [...this.fetchDestinations],
      filters: this.filters.map(({ column, operator, value }) => ({ column, operator, value })),
      filterGroups: structuredClone(
        this.filterGroups.filter((group) => !extensionColumnKey(group.dimension)),
      ),
      extensionFilters: this.filterGroups.flatMap((group) => {
        const column = extensionColumnKey(group.dimension);
        return column ? [{ column, values: structuredClone(group.values) }] : [];
      }),
      headerSearch: this.headerSearch,
      ...overrides,
    };
  }
  private headerProjection(): Pick<TrafficQuery, "headerColumns" | "headerHighlights"> {
    return {
      headerColumns: this.preferences.headerColumns ?? [],
      headerHighlights: this.headerHighlights,
    };
  }
  async openFilters(event: Event): Promise<void> {
    await this.openFilterPicker(this.pickerDimension, event);
  }
  async openFilterPicker(dimension: TrafficDimension, event?: Event): Promise<void> {
    const eventTarget = event?.currentTarget;
    if (this.pickerOpen) {
      void this.rememberPickerDraft();
    }
    this.refreshPickerFields();
    if (!this.pickerFields.some((field) => field.id === dimension)) {
      dimension = "traffic-type";
    }
    this.pickerReturn =
      dimension === this.menuColumn.id && this.columnMenu.matches(":popover-open")
        ? ((this.getRootNode() as ShadowRoot)
            .getElementById("header-" + dimension)
            ?.querySelector("button") ?? this.filterButton)
        : ((eventTarget as HTMLElement) ?? this.filterButton);
    this.closeMenu();
    this.pickerOpen = true;
    const reset = this.resetPicker(dimension),
      session = this.pickerSession;
    const [, current] = await Promise.all([
      reset,
      renderPresentation(this, () => [this.pickerSession, this.pickerOpen, this.view]),
    ]);
    if (
      !current() ||
      session !== this.pickerSession ||
      !this.pickerOpen ||
      this.pickerDimension !== dimension
    ) {
      if (session === this.pickerSession) {
        this.pickerOpen = false;
        this.pickerSession++;
      }
      return;
    }
    this.filterPicker.showPopover();
    this.fitFilterPicker();
    this.filterField.focus({ preventScroll: true });
    void this.loadFacets();
    void this.loadFavorites();
  }
  private async resetPicker(dimension: TrafficDimension): Promise<void> {
    const session = ++this.pickerSession;
    this.pickerGeneration++;
    this.pickerDimension = dimension;
    this.pickerMembership = !extensionColumnKey(dimension);
    this.pickerLiteral = ["url", "path", "process"].includes(dimension);
    this.pickerPastePlaceholder = this.pickerLiteral
      ? "Enter one literal value; commas are kept"
      : "Enter values separated by commas or newlines";
    this.pickerObservedLabel = this.isTlsAlgorithmPicker()
      ? "Algorithms and outcomes"
      : dimension === "host"
        ? "Observed hosts"
        : "Observed values";
    this.pickerSavedLabel =
      dimension === "host" ? "Saved and custom hosts" : "Saved and custom values";
    this.pickerObservedOnlyLabel =
      dimension === "host" ? "Use observed hosts only" : "Use observed values only";
    this.pickerPaste = "";
    this.pickerApplyLabel = "Apply filter";
    this.pickerEntryError = "";
    this.pickerLibraryError = "";
    this.pickerLibraryLoading = false;
    this.pickerSaving = false;
    this.pickerFavoriteStatus = "";
    this.pickerUndo = "";
    this.favorites = [];
    this.pickerFavoriteSearch = "";
    this.pickerFavoriteSearchShown = false;
    this.pickerAuthoringOpen = true;
    this.pickerAuthoringTouched = false;
    this.pickerSavedValues = structuredClone(
      this.filterGroups.find((group) => group.dimension === dimension)?.savedValues ?? [],
    );
    this.pickerMode =
      this.filterGroups.find((group) => group.dimension === dimension)?.selectionMode ?? "either";
    this.pickerPreview = "After Apply · Loading…";
    this.pickerCountPreview = "After Apply · Loading…";
    const field = this.pickerFields.find((field) => field.id === dimension)!;
    this.pickerLabel = field.label;
    this.pickerObserved =
      ["host", "process", "content-type"].includes(dimension) ||
      (hasFilterPresets(dimension) && dimension !== "traffic-type");
    this.pickerSearch = "";
    this.pickerNextOffset = null;
    this.pickerObservedShown = 0;
    this.pickerObservedTotal = 0;
    this.pickerCanMore = false;
    this.pickerSuggestionHint = "";
    this.facetMore = false;
    window.clearTimeout(this.facetSearchTimer);
    const kind = rangeKind(dimension);
    this.pickerRangeKind = kind;
    this.pickerRange = !!kind;
    this.pickerTime = kind === "time";
    this.pickerRangeInput = this.pickerTime ? "datetime-local" : "text";
    this.pickerRangeUnits = rangeUnits(kind);
    this.pickerRangeUnit = this.pickerRangeUnits[0]!.value;
    this.pickerPresets =
      kind === "duration"
        ? [
            { value: "second", label: "At least 1 second" },
            { value: "ten-seconds", label: "At least 10 seconds" },
          ]
        : kind === "bytes"
          ? [
              { value: "kib", label: "At least 1 KiB" },
              { value: "mib", label: "At least 1 MiB" },
            ]
          : kind === "time"
            ? [
                { value: "five-minutes", label: "Since 5 minutes ago" },
                { value: "hour", label: "Since 1 hour ago" },
                { value: "today", label: "Since local midnight" },
              ]
            : [];
    this.pickerTimeZone =
      "Local time · " +
      Intl.DateTimeFormat().resolvedOptions().timeZone +
      ". Repeated daylight-saving times use the first occurrence.";
    this.pickerNumeric = field.numeric;
    this.pickerCustom = columnDimension(dimension) !== null;
    this.pickerPlaceholder = field.placeholder;
    this.pickerValues = structuredClone(
      this.filterGroups.find((group) => group.dimension === dimension)?.values ?? [],
    ).map((value) => canonicalFilterValue(dimension, value));
    if (dimension === "fetch-destination") {
      for (const value of this.fetchDestinations) {
        if (!this.pickerValues.some((item) => filterValueKey(item) === "text:" + value)) {
          this.pickerValues.push({ kind: "text", value });
        }
      }
    }
    this.pickerConstraints = this.filters
      .filter((filter) => filter.column === dimension)
      .map((filter) => ({ ...filter }));
    this.pickerAuthoredConditions = structuredClone(this.pickerConstraints);
    this.pickerInitialValues = new Map(
      this.pickerValues.map((value) => [filterValueKey(value), value]),
    );
    this.pickerInitialSavedValues = new Map(
      this.pickerSavedValues.map((value) => [filterValueKey(value), value]),
    );
    this.pickerRetainedSavedValues.clear();
    this.pickerInitialRequirements = new Set(
      this.pickerConstraints.map((filter) => filter.operator + ":" + filter.value),
    );
    this.pickerOptionSections.clear();
    this.pickerSettingsTouched = false;
    this.pickerRequirementsTouched = false;
    this.pickerRequirementsOpen = this.pickerConstraints.length > 0;
    this.pickerSettingsOpen = this.pickerSavedValues.length > 0 || this.pickerMode !== "either";
    this.pickerCounts.clear();
    this.pickerCountOptions = [];
    this.pickerError = "";
    this.pickerOmission = "";
    this.pickerScope = "Counts ignore this field’s filters.";
    this.pickerLoading = true;
    this.filterInput.value = "";
    this.filterInput.setCustomValidity("");
    this.filterOperator.value = field.numeric ? "equals" : "contains";
    if (this.filterPaste) {
      this.filterPaste.value = "";
    }
    if (this.observedSearch) {
      this.observedSearch.value = "";
    }
    if (this.favoriteSearch) {
      this.favoriteSearch.value = "";
    }
    const bound = (operator: string) =>
      this.pickerConstraints.find((filter) => filter.operator === operator)?.value ?? "";
    this.pickerRangeNotice = "";
    if (
      this.pickerTime &&
      [bound("minimum"), bound("maximum")].some((value) => value && !localDateTime(value))
    ) {
      this.pickerRange = false;
      this.pickerRangeNotice =
        "Existing time bounds are outside the calendar range. Use Additional requirements to preserve their exact Unix milliseconds.";
    }
    this.filterFrom.value = this.pickerTime
      ? localDateTimeInput(bound("minimum"))
      : bound("minimum");
    this.filterTo.value = this.pickerTime ? localDateTimeInput(bound("maximum")) : bound("maximum");
    this.filterFrom.setCustomValidity("");
    this.filterTo.setCustomValidity("");
    this.pickerOriginalTimeBounds = this.pickerTime
      ? {
          ...(bound("minimum")
            ? { from: { text: this.filterFrom.value, value: bound("minimum") } }
            : {}),
          ...(bound("maximum")
            ? { to: { text: this.filterTo.value, value: bound("maximum") } }
            : {}),
        }
      : {};
    this.pickerAppliedKey = this.pickerDraftKey();
    const draft = this.pickerDrafts.get(dimension);
    if (draft) {
      this.pickerValues = structuredClone(draft.values);
      this.pickerSavedValues = structuredClone(draft.savedValues);
      this.pickerConstraints = structuredClone(draft.constraints);
      this.pickerAuthoredConditions = structuredClone(draft.authoredConditions);
      this.pickerMode = draft.mode;
      this.pickerPaste = draft.paste;
      if (this.filterPaste) {
        this.filterPaste.value = draft.paste;
      }
      this.filterInput.value = draft.input;
      this.filterOperator.value = draft.operator;
      this.pickerRangeUnit = draft.rangeUnit;
      this.pickerRange = draft.rangeEnabled;
      this.filterFrom.value = draft.from;
      this.filterTo.value = draft.to;
      this.pickerOriginalTimeBounds = structuredClone(draft.originalTimeBounds);
      this.pickerSearch = draft.search;
      this.pickerFavoriteSearch = draft.favoriteSearch;
      if (this.favoriteSearch) {
        this.favoriteSearch.value = draft.favoriteSearch;
      }
      this.pickerAuthoringOpen = draft.authoringOpen;
      this.pickerAuthoringTouched = draft.authoringTouched;
      this.observedSearch.value = draft.search;
      this.pickerSettingsOpen = draft.settingsOpen;
      this.pickerSettingsTouched = draft.settingsTouched;
      this.pickerRequirementsOpen = draft.requirementsOpen;
      this.pickerRequirementsTouched = draft.requirementsTouched;
      this.pickerInitialValues = new Map(
        this.pickerValues.map((value) => [filterValueKey(value), value]),
      );
      this.pickerInitialSavedValues = new Map(
        this.pickerSavedValues.map((value) => [filterValueKey(value), value]),
      );
      this.pickerInitialRequirements = new Set(
        this.pickerConstraints.map((filter) => filter.operator + ":" + filter.value),
      );
    }
    this.pickerApplyLabel = this.pickerPaste.trim() ? "Save and apply" : "Apply filter";
    await this.rememberPickerDraft();
    if (session !== this.pickerSession || !this.isConnected) {
      return;
    }
    await this.rebuildPickerOptions();
  }
  private pickerDraftKey(): string {
    const constraints = this.draftConstraints(this.pickerDimension, this.currentPickerDraft());
    return JSON.stringify({
      values: this.pickerValues.map(filterValueKey).sort(),
      saved: this.pickerSavedValues.map(filterValueKey).sort(),
      mode: this.pickerMode,
      constraints: constraints.map((filter) => filter.operator + ":" + filter.value).sort(),
      paste: this.pickerPaste.trim(),
      input: this.filterInput.value.trim(),
      // Invalid ranges still constitute an editable draft.
      range: this.pickerRange
        ? [this.filterFrom.value, this.filterTo.value, this.pickerRangeUnit]
        : [],
    });
  }
  private currentPickerDraft(): PickerDraft {
    return {
      values: structuredClone(this.pickerValues),
      savedValues: structuredClone(this.pickerSavedValues),
      constraints: structuredClone(this.pickerConstraints),
      authoredConditions: structuredClone(this.pickerAuthoredConditions),
      mode: this.pickerMode,
      paste: this.pickerPaste,
      input: this.filterInput.value,
      operator: this.filterOperator.value,
      from: this.filterFrom.value,
      to: this.filterTo.value,
      rangeUnit: this.pickerRangeUnit,
      rangeEnabled: this.pickerRange,
      originalTimeBounds: structuredClone(this.pickerOriginalTimeBounds),
      search: this.pickerSearch,
      favoriteSearch: this.pickerFavoriteSearch,
      authoringOpen: this.pickerAuthoringOpen,
      authoringTouched: this.pickerAuthoringTouched,
      settingsOpen: this.pickerSettingsOpen,
      settingsTouched: this.pickerSettingsTouched,
      requirementsOpen: this.pickerRequirementsOpen,
      requirementsTouched: this.pickerRequirementsTouched,
    };
  }
  private async rememberPickerDraft(): Promise<void> {
    const rendered = this.updatePickerMembership();
    this.pickerDirty = this.pickerDraftKey() !== this.pickerAppliedKey;
    if (this.pickerDirty) {
      this.pickerDrafts.set(this.pickerDimension, this.currentPickerDraft());
    } else {
      this.pickerDrafts.delete(this.pickerDimension);
    }
    this.updatePickerDraftState();
    if (this.pickerOpen) {
      this.updatePickerPreview();
    }
    await rendered;
  }
  private updatePickerDraftState(): void {
    this.pickerDirty = this.pickerDrafts.has(this.pickerDimension);
    this.filterDraftPending = this.pickerDrafts.size > 0;
    this.pickerApplyLabel = [...this.pickerDrafts.values()].some((draft) => draft.paste.trim())
      ? "Save and apply"
      : "Apply filter";
    this.pickerPendingSummary =
      this.pickerDrafts.size > 1
        ? `Apply updates all ${this.pickerDrafts.size} edited fields. Closing keeps this draft.`
        : "Apply updates all edited fields. Closing keeps this draft.";
    this.pickerFields = this.pickerFields.map((field) =>
      pickerFieldChoice(field, field.filtered, this.pickerDrafts.has(field.id)),
    );
  }
  async discardPicker(): Promise<void> {
    this.pickerDrafts.clear();
    await this.resetPicker(this.pickerDimension);
    await this.closePicker();
  }
  private fitFilterPicker(): void {
    if (!this.pickerOpen || !this.filterPicker.matches(":popover-open")) {
      return;
    }
    const bounds = this.filterPicker.getBoundingClientRect(),
      scale = bounds.width / Math.max(1, this.filterPicker.offsetWidth);
    this.pickerMaxHeight = Math.max(100, (window.innerHeight - bounds.top - 12) / scale) + "px";
  }
  async changePickerDimension(event: Event): Promise<void> {
    const eventTarget = event?.currentTarget;
    const dimension = (eventTarget as HTMLSelectElement).value as TrafficDimension;
    await this.rememberPickerDraft();
    this.refreshPickerFields();
    await this.resetPicker(
      this.pickerFields.some((field) => field.id === dimension) ? dimension : "traffic-type",
    );
    void this.loadFacets();
    void this.loadFavorites();
  }
  private favoriteKey(entry: TrafficFavorite): string {
    return entry.value
      ? filterValueKey(entry.value)
      : entry.condition!.operator + ":" + entry.condition!.value;
  }
  private isFavorite(value: TrafficFilterValue): boolean {
    return this.favorites.some(
      (entry) => entry.value && filterValueKey(entry.value) === filterValueKey(value),
    );
  }
  private async rebuildSavedOptions(): Promise<void> {
    for (const value of this.pickerSavedValues) {
      if (!this.isFavorite(value)) {
        this.pickerRetainedSavedValues.set(filterValueKey(value), value);
      }
    }
    const entries = [...this.favorites];
    for (const value of [
      ...this.pickerInitialSavedValues.values(),
      ...this.pickerRetainedSavedValues.values(),
      ...this.pickerSavedValues,
    ]) {
      if (
        !entries.some(
          (entry) => entry.value && filterValueKey(entry.value) === filterValueKey(value),
        )
      ) {
        entries.push({ dimension: this.pickerDimension, value, condition: null });
      }
    }
    for (const filter of this.pickerAuthoredConditions) {
      if (
        !entries.some(
          (entry) =>
            entry.condition?.operator === filter.operator && entry.condition.value === filter.value,
        )
      ) {
        const { column, operator, value } = filter;
        entries.push({
          dimension: this.pickerDimension,
          value: null,
          condition: { column, operator, value },
        });
      }
    }
    const options = entries.map((entry): SavedOption => {
      const key = this.favoriteKey(entry),
        favorite = this.favorites.some((value) => this.favoriteKey(value) === key);
      return {
        ...entry,
        key,
        favorite,
        visible:
          !entry.value ||
          valueLabel(this.pickerDimension, entry.value)
            .toLowerCase()
            .includes(this.pickerFavoriteSearch.trim().toLowerCase()),
        label: entry.value
          ? valueLabel(this.pickerDimension, entry.value)
          : entry.condition!.operator + " “" + entry.condition!.value + "”",
        selected: entry.value
          ? this.pickerSavedValues.some((value) => filterValueKey(value) === key)
          : this.pickerConstraints.some(
              (filter) =>
                filter.operator === entry.condition!.operator &&
                filter.value === entry.condition!.value,
            ),
        star: favorite ? "★" : "☆",
        favoriteTip: favorite ? "Remove from favorites" : "Add to favorites",
        role: entry.value ? "Not in saved values" : "Additional requirement",
        countText:
          this.pickerLoading || this.pickerError || !this.pickerCounts.has(key)
            ? "—"
            : String(this.pickerCounts.get(key)),
      };
    });
    // Rank by the applied selection captured on opening, not the changing draft.
    options.sort((left, right) => {
      const selected = (entry: SavedOption) =>
        entry.value
          ? this.pickerInitialSavedValues.has(entry.key)
          : this.pickerInitialRequirements.has(entry.key);
      return Number(selected(right)) - Number(selected(left));
    });
    this.pickerSavedOptions = options.filter((entry) => entry.value && entry.favorite);
    this.pickerFavoriteCount = this.pickerSavedOptions.length;
    this.pickerFavoriteMatches = this.pickerSavedOptions.filter((entry) => entry.visible).length;
    this.pickerFavoriteSearchShown =
      this.pickerFavoriteSearchShown || this.pickerFavoriteCount > 8 || !!this.pickerFavoriteSearch;
    this.pickerSelectedOptions = options.filter((entry) => entry.value && !entry.favorite);
    this.pickerRequirements = options.filter((entry) => entry.condition);
    await this.updatePickerMembership();
  }
  private async updatePickerMembership(): Promise<void> {
    const focus = captureFocus(this);
    const saved = this.previewSavedValues().length,
      observed = this.pickerValues.length,
      savedLabel = this.pickerSavedLabel,
      observedLabel = this.pickerObservedLabel;
    this.pickerSavedCount = saved;
    this.pickerObservedCount = observed;
    const showCombine = this.pickerMode !== "either" || saved > 0 || !!this.pickerPaste.trim();
    const restoreFocus =
      this.pickerShowCombine &&
      !showCombine &&
      this.pickerOpen &&
      this.filterPicker.matches(":popover-open") &&
      this.filterCombine.contains((this.getRootNode() as ShadowRoot).activeElement);
    this.pickerShowCombine = showCombine;
    if (this.pickerMode === "ignore-saved") {
      this.pickerCombineSummary = observed
        ? `Only selections in ${observedLabel} affect matching.`
        : `No ${observedLabel.toLowerCase()} selected. This group adds no restriction.`;
    } else if (saved && observed) {
      this.pickerCombineSummary =
        this.pickerMode === "both"
          ? `Match a selection in ${savedLabel} AND a selection in ${observedLabel}.`
          : `Match any selection in ${savedLabel} OR ${observedLabel}.`;
    } else if (saved || observed) {
      this.pickerCombineSummary = `Matching uses ${saved ? savedLabel : observedLabel} only; no selections in ${saved ? observedLabel : savedLabel}.`;
    } else {
      this.pickerCombineSummary = "No values selected. These groups add no restriction.";
    }
    if (restoreFocus) {
      const current = captureRenderScope(this, () => [
        this.pickerSession,
        this.pickerOpen,
        this.pickerShowCombine,
      ]);
      await this.$whenRendered();
      if (current() && focus()) {
        (this.pickerObserved ? this.observedSearch : this.filterField).focus();
      }
    }
  }
  async loadFavorites(): Promise<void> {
    const generation = ++this.favoriteLoad,
      dimension = this.pickerDimension;
    if (extensionColumnKey(dimension)) {
      return;
    }
    this.pickerLibraryLoading = true;
    try {
      const entries: TrafficFavorite[] = [];
      let offset = 0,
        revision: number | undefined;
      do {
        const page = await invoke<TrafficFavoritesPage>("traffic_favorites", {
          dimension,
          offset,
          limit: 256,
        });
        if (
          !this.pickerOpen ||
          generation !== this.favoriteLoad ||
          dimension !== this.pickerDimension
        ) {
          return;
        }
        if (revision !== undefined && page.revision !== revision) {
          void this.loadFavorites();
          return;
        }
        revision = page.revision;
        entries.push(...page.entries);
        offset = page.nextOffset ?? 0;
      } while (offset && entries.length < 1024);
      this.favorites = entries;
      if (!this.pickerAuthoringTouched) {
        this.pickerAuthoringOpen =
          !!this.pickerPaste.trim() || !entries.some((entry) => entry.value);
      }
      if (!this.pickerRequirementsTouched && entries.some((entry) => entry.condition)) {
        this.pickerRequirementsOpen = true;
      }
      this.pickerLoading = true;
      void this.loadFacets();
      this.pickerLibraryError = "";
      await this.rebuildPickerOptions();
    } catch (error: unknown) {
      if (generation === this.favoriteLoad && dimension === this.pickerDimension) {
        this.pickerLibraryError = describeError(error);
      }
    } finally {
      if (generation === this.favoriteLoad) {
        this.pickerLibraryLoading = false;
      }
    }
  }
  private async changeFavorites(
    change: unknown,
  ): Promise<{ changed: number; undo: string | null } | null> {
    const session = this.pickerSession;
    try {
      const result = await invoke<{ changed: number; undo: string | null }>(
        "change_traffic_favorites",
        { change },
      );
      // The library is shared; refresh any open field, but keep errors with their origin.
      if (this.isCurrentPicker(this.pickerSession)) {
        await this.loadFavorites();
      }
      return result;
    } catch (error: unknown) {
      if (this.isCurrentPicker(session)) {
        this.pickerLibraryError = describeError(error);
      }
      return null;
    }
  }
  async toggleFavorite(key: string, saved = false): Promise<void> {
    if (this.pickerSaving) {
      return;
    }
    const row = saved
      ? [
          ...this.pickerSavedOptions,
          ...this.pickerSelectedOptions,
          ...this.pickerRequirements,
        ].find((row) => row.key === key)
      : [...this.pickerOptions, ...this.pickerMoreOptions].find((row) => row.key === key);
    if (!row) {
      return;
    }
    const entry: TrafficFavorite = {
      dimension: this.pickerDimension,
      value: row.value,
      condition: "condition" in row ? row.condition : null,
    };
    const session = this.pickerSession;
    this.pickerSaving = true;
    try {
      await this.changeFavorites(
        row.favorite ? { action: "remove", entry } : { action: "add", entries: [entry] },
      );
    } finally {
      if (session === this.pickerSession) {
        this.pickerSaving = false;
      }
    }
  }
  async clearFavorites(): Promise<void> {
    if (this.pickerSaving) {
      return;
    }
    const dimension = this.pickerDimension,
      session = this.pickerSession;
    this.pickerSaving = true;
    try {
      const result = await this.changeFavorites({ action: "clear", dimension });
      if (result && this.isCurrentPicker(session)) {
        this.pickerFavoriteStatus = `Removed ${result.changed} saved ${this.pickerLabel} values.`;
        this.pickerUndo = result.undo ?? "";
      }
    } finally {
      if (session === this.pickerSession) {
        this.pickerSaving = false;
      }
    }
  }
  async undoFavorites(): Promise<void> {
    if (this.pickerSaving || !this.pickerUndo) {
      return;
    }
    const session = this.pickerSession;
    this.pickerSaving = true;
    try {
      const result = await this.changeFavorites({ action: "undo", token: this.pickerUndo });
      if (result && this.isCurrentPicker(session)) {
        this.pickerFavoriteStatus = `Restored ${result.changed} saved values.`;
        this.pickerUndo = "";
      }
    } finally {
      if (session === this.pickerSession) {
        this.pickerSaving = false;
      }
    }
  }
  async toggleSavedValue(key: string, event: Event): Promise<void> {
    const eventTarget = event?.currentTarget;
    const row = [...this.pickerSavedOptions, ...this.pickerSelectedOptions].find(
      (row) => row.key === key,
    );
    if (!row?.value) {
      return;
    }
    if ((eventTarget as HTMLInputElement).checked) {
      if (this.pickerSavedValues.length + this.pickerValues.length >= 128) {
        this.pickerEntryError = "Choose at most 128 saved and picked values per field.";
        await this.rebuildPickerOptions();
        return;
      }
      this.pickerSavedValues = [...this.pickerSavedValues, row.value];
    } else {
      this.pickerSavedValues = this.pickerSavedValues.filter(
        (value) => filterValueKey(value) !== key,
      );
    }
    await this.rebuildPickerOptions();
    await this.draftChanged();
  }
  async changePickerMode(event: Event): Promise<void> {
    const eventTarget = event?.currentTarget;
    this.pickerMode = (eventTarget as HTMLSelectElement).value as typeof this.pickerMode;
    await this.draftChanged();
  }
  async favoriteSearchChanged(event: Event): Promise<void> {
    const eventTarget = event?.currentTarget;
    this.pickerFavoriteSearch = (eventTarget as HTMLInputElement).value;
    await this.rebuildSavedOptions();
  }
  authoringToggled(event: ToggleEvent): void {
    const open = (event.currentTarget as HTMLDetailsElement).open;
    if (open !== this.pickerAuthoringOpen) {
      this.pickerAuthoringTouched = true;
      this.pickerAuthoringOpen = open;
    }
  }
  async pasteChanged(event: Event): Promise<void> {
    const eventTarget = event?.currentTarget;
    this.pickerPaste = (eventTarget as HTMLTextAreaElement).value;
    if (this.pickerPaste.trim()) {
      this.pickerSettingsOpen = true;
      this.pickerAuthoringOpen = true;
    }
    this.pickerApplyLabel = this.pickerPaste.trim() ? "Save and apply" : "Apply filter";
    await this.draftChanged();
  }
  private previewSavedValues(): TrafficFilterValue[] {
    try {
      const values = [
        ...this.pickerSavedValues,
        ...parseFilterValues(this.pickerDimension, this.pickerPaste),
      ];
      return [...new Map(values.map((value) => [filterValueKey(value), value])).values()];
    } catch {
      return this.pickerSavedValues;
    }
  }
  private pickerQuery(): TrafficQuery {
    const drafts = new Map(this.pickerDrafts);
    drafts.set(this.pickerDimension, this.currentPickerDraft());
    return this.queryWithPickerDrafts(drafts);
  }
  private draftSavedValues(
    dimension: TrafficDimension,
    draft: PickerDraft,
    strict = false,
  ): TrafficFilterValue[] {
    try {
      const values = [...draft.savedValues, ...parseFilterValues(dimension, draft.paste)];
      return [...new Map(values.map((value) => [filterValueKey(value), value])).values()];
    } catch (error) {
      if (strict) {
        throw error;
      }
      return draft.savedValues;
    }
  }
  private draftConstraints(
    dimension: TrafficDimension,
    draft: PickerDraft,
    strict = false,
  ): TrafficFilter[] {
    if (draft.rangeEnabled) {
      try {
        return [
          ...draft.constraints.filter(
            (filter) => !["minimum", "maximum"].includes(filter.operator),
          ),
          ...inclusiveRange(
            columnDimension(dimension)!,
            draft.from,
            draft.to,
            draft.rangeUnit,
            draft.originalTimeBounds,
          ),
        ];
      } catch (error) {
        if (strict) {
          throw error;
        }
      }
    }
    return draft.constraints;
  }
  private queryWithPickerDrafts(drafts: Map<TrafficDimension, PickerDraft>): TrafficQuery {
    const query = this.trafficQuery();
    for (const [dimension, draft] of drafts) {
      const column = extensionColumnKey(dimension);
      if (column) {
        query.extensionFilters = query.extensionFilters.filter(
          (filter) => filter.column !== column,
        );
        if (draft.values.length) {
          query.extensionFilters.push({ column, values: structuredClone(draft.values) });
        }
        continue;
      }
      query.filterGroups = query.filterGroups.filter((group) => group.dimension !== dimension);
      const savedValues = this.draftSavedValues(dimension, draft);
      if (draft.values.length || savedValues.length) {
        query.filterGroups.push({
          dimension,
          values: structuredClone(draft.values),
          savedValues,
          selectionMode: draft.mode,
        });
      }
      query.filters = [
        ...query.filters.filter((filter) => filter.column !== dimension),
        ...this.draftConstraints(dimension, draft).map(({ column, operator, value }) => ({
          column,
          operator,
          value,
        })),
      ];
      if (dimension === "fetch-destination") {
        query.fetchDestinations = [];
      }
    }
    return query;
  }
  private async draftChanged(): Promise<void> {
    await this.rememberPickerDraft();
    this.pickerEntryError = "";
    try {
      parseFilterValues(this.pickerDimension, this.pickerPaste);
    } catch (error) {
      this.pickerEntryError = describeError(error);
    }
    this.pickerGeneration++;
    this.pickerLoading = true;
    this.updatePickerPreview();
    void this.loadFacets();
  }
  private updatePickerPreview(): void {
    let incomplete = false;
    const drafts = this.editablePickerDrafts();
    for (const [dimension, draft] of drafts) {
      try {
        if (
          draft.input.trim() ||
          draft.values.length + this.draftSavedValues(dimension, draft, true).length > 128
        ) {
          incomplete = true;
          break;
        }
        this.draftConstraints(dimension, draft, true);
      } catch {
        incomplete = true;
        break;
      }
    }
    incomplete ||= !!this.pickerLimitsError(this.queryWithPickerDrafts(drafts));
    this.pickerPreview = incomplete
      ? "After Apply · Finish or correct pending fields"
      : this.pickerLoading
        ? "After Apply · Loading…"
        : this.pickerCountPreview;
  }
  async savePaste(select = true): Promise<boolean> {
    if (!this.pickerMembership || !this.pickerPaste.trim()) {
      return true;
    }
    let values: TrafficFilterValue[];
    try {
      values = parseFilterValues(this.pickerDimension, this.pickerPaste);
      if (select) {
        const selected = this.previewSavedValues().length + this.pickerValues.length;
        if (selected > 128) {
          throw new Error(
            "Choose at most 128 saved and picked values per field; shorten the list.",
          );
        }
        const other = this.filterGroups.filter((group) => group.dimension !== this.pickerDimension);
        if (
          other.length >= 32 ||
          other.reduce(
            (count, group) => count + group.values.length + (group.savedValues?.length ?? 0),
            0,
          ) +
            selected >
            1024
        ) {
          throw new Error("Choose at most 32 fields and 1024 alternatives across fields.");
        }
      }
    } catch (error) {
      this.pickerEntryError = describeError(error);
      return false;
    }
    const generation = this.pickerGeneration,
      session = this.pickerSession,
      dimension = this.pickerDimension;
    this.pickerSaving = true;
    try {
      const result = await this.changeFavorites({
        action: "add",
        entries: values.map((value) => ({ dimension, value, condition: null })),
      });
      if (!result || generation !== this.pickerGeneration || !this.isCurrentPicker(session)) {
        return false;
      }
      if (select) {
        this.pickerSavedValues = this.previewSavedValues();
      }
      this.pickerPaste = "";
      if (this.filterPaste) {
        this.filterPaste.value = "";
      }
      this.pickerApplyLabel = "Apply filter";
      this.pickerEntryError = "";
      this.pickerFavoriteStatus = `Saved ${values.length} ${values.length === 1 ? "value" : "values"} to Favorites.${select ? " Apply to update Traffic." : ""}`;
      await this.rebuildPickerOptions();
      await this.draftChanged();
      return true;
    } finally {
      if (session === this.pickerSession) {
        this.pickerSaving = false;
      }
    }
  }
  async addRequirement(): Promise<void> {
    const column = columnDimension(this.pickerDimension),
      operator = this.filterOperator.value as TrafficFilter["operator"],
      authoredValue = this.filterInput.value;
    let value = authoredValue.trim().toLowerCase();
    if (!column || !value || this.pickerSaving) {
      return;
    }
    if (
      /[\p{Cc}]/u.test(value) ||
      (this.pickerNumeric &&
        (!/^\d+$/.test(value) ||
          BigInt(value) > 18446744073709551615n ||
          (column === "request-number" && BigInt(value) === 0n)))
    ) {
      this.pickerEntryError = "Enter a valid comparison value within this field's limits.";
      return;
    }
    try {
      if (operator === "equals" && !this.pickerNumeric) {
        const canonical = canonicalFilterValue(this.pickerDimension, { kind: "text", value });
        if (canonical.kind === "text") {
          value = canonical.value;
        }
      } else if (this.pickerNumeric) {
        value = BigInt(value).toString();
      }
    } catch (error) {
      this.pickerEntryError = describeError(error);
      return;
    }
    const condition = { column, operator, value };
    if (!(await this.acceptsRequirement(condition))) {
      return;
    }
    const generation = this.pickerGeneration,
      session = this.pickerSession;
    this.pickerSaving = true;
    try {
      const result = await this.changeFavorites({
        action: "add",
        entries: [{ dimension: this.pickerDimension, value: null, condition }],
      });
      if (!result || generation !== this.pickerGeneration || !this.isCurrentPicker(session)) {
        return;
      }
      await this.enableRequirement(condition);
      if (this.filterInput.value === authoredValue && this.filterOperator.value === operator) {
        this.filterInput.value = "";
        this.filterInput.setCustomValidity("");
      }
      await this.rememberPickerDraft();
    } finally {
      if (session === this.pickerSession) {
        this.pickerSaving = false;
      }
    }
  }
  private async enableRequirement(
    condition: NonNullable<TrafficFavorite["condition"]>,
  ): Promise<void> {
    if (!(await this.acceptsRequirement(condition))) {
      return;
    }
    if (
      !this.pickerAuthoredConditions.some(
        (filter) => filter.operator === condition.operator && filter.value === condition.value,
      )
    ) {
      this.pickerAuthoredConditions.push({ ...condition, label: "" });
    }
    this.pickerEntryError = "";
    this.pickerConstraints = this.requirementsWith(condition);
    if (["minimum", "maximum"].includes(condition.operator)) {
      this.pickerRangeUnit = this.pickerRangeUnits[0]!.value;
      const bound = (operator: string) =>
        this.pickerConstraints.find((filter) => filter.operator === operator)?.value ?? "";
      this.filterFrom.value = this.pickerTime
        ? localDateTimeInput(bound("minimum"))
        : bound("minimum");
      this.filterTo.value = this.pickerTime
        ? localDateTimeInput(bound("maximum"))
        : bound("maximum");
    }
    await this.rebuildPickerOptions();
    await this.draftChanged();
  }
  private requirementsWith(condition: NonNullable<TrafficFavorite["condition"]>): TrafficFilter[] {
    return [
      ...this.pickerConstraints.filter((filter) =>
        condition.operator === "contains"
          ? filter.operator !== condition.operator || filter.value !== condition.value
          : filter.operator !== condition.operator,
      ),
      { ...condition, label: "" },
    ];
  }
  private async acceptsRequirement(
    condition: NonNullable<TrafficFavorite["condition"]>,
  ): Promise<boolean> {
    if (
      this.filters.filter((filter) => filter.column !== condition.column).length +
        this.requirementsWith(condition).length >
      14
    ) {
      this.pickerEntryError = "Use at most 14 additional requirements.";
      await this.rebuildPickerOptions();
      return false;
    }
    return true;
  }
  settingsToggled(event: ToggleEvent): void {
    const open = (event.currentTarget as HTMLDetailsElement).open;
    if (open !== this.pickerSettingsOpen) {
      this.pickerSettingsTouched = true;
      this.pickerSettingsOpen = open;
    }
  }
  requirementsToggled(event: ToggleEvent): void {
    const open = (event.currentTarget as HTMLDetailsElement).open;
    if (open !== this.pickerRequirementsOpen) {
      this.pickerRequirementsTouched = true;
      this.pickerRequirementsOpen = open;
    }
  }
  togglePickerDisclosure(section: string, event: Event): void {
    event.preventDefault();
    // Keep disclosure state in sync before input or count updates can render.
    if (section === "settings") {
      this.pickerSettingsTouched = true;
      this.pickerSettingsOpen = !this.pickerSettingsOpen;
    } else if (section === "requirements") {
      this.pickerRequirementsTouched = true;
      this.pickerRequirementsOpen = !this.pickerRequirementsOpen;
    } else {
      this.pickerAuthoringTouched = true;
      this.pickerAuthoringOpen = !this.pickerAuthoringOpen;
    }
  }
  async toggleRequirement(key: string, event: Event): Promise<void> {
    const eventTarget = event?.currentTarget;
    const row = this.pickerRequirements.find((row) => row.key === key);
    if (!row?.condition) {
      return;
    }
    if ((eventTarget as HTMLInputElement).checked) {
      await this.enableRequirement(row.condition);
    } else {
      this.pickerEntryError = "";
      this.pickerConstraints = this.pickerConstraints.filter(
        (filter) =>
          filter.operator !== row.condition!.operator || filter.value !== row.condition!.value,
      );
      if (row.condition.operator === "minimum") {
        this.filterFrom.value = "";
      }
      if (row.condition.operator === "maximum") {
        this.filterTo.value = "";
      }
      await this.rebuildPickerOptions();
      await this.draftChanged();
    }
  }
  private async rebuildPickerOptions(): Promise<void> {
    const focus = captureFocus(this),
      current = captureRenderScope(this, () => [this.pickerSession, this.pickerOpen]);
    const focused = (this.getRootNode() as ShadowRoot).activeElement as HTMLElement | null;
    const restore = focused?.matches(
      ".filter-options input, .filter-options button, .filter-saved input, .filter-saved button",
    )
      ? focused.id
      : "";
    const choices = this.pickerChoices().filter(
      (choice) =>
        choice.value.kind !== "other" ||
        (this.pickerCounts.get(choice.key) ?? 0) > 0 ||
        this.pickerValues.some((value) => value.kind === "other"),
    );
    if (this.pickerObserved) {
      for (const option of this.pickerCountOptions) {
        if (!choices.some((item) => item.key === option.key)) {
          choices.push({ ...option, label: valueLabel(this.pickerDimension, option.value) });
        }
      }
    }
    if (this.pickerDimension === "status") {
      for (const option of this.pickerCountOptions) {
        if (
          (option.value.kind === "number" || option.value.kind === "other") &&
          !choices.some((item) => item.key === option.key)
        ) {
          choices.push(option);
        }
      }
    }
    for (const value of [...this.pickerInitialValues.values(), ...this.pickerValues]) {
      if (!choices.some((option) => option.key === filterValueKey(value))) {
        choices.push({
          key: filterValueKey(value),
          label: valueLabel(this.pickerDimension, value),
          value,
        });
      }
    }
    const retained = [...this.pickerOptions, ...this.pickerMoreOptions].find((option) =>
      ["filter-option-", "observed-star-"].some((prefix) => prefix + option.key === restore),
    );
    if (retained && !choices.some((option) => option.key === retained.key)) {
      choices.push(retained);
    }
    const options = choices.map((choice) => ({
      favorite: this.isFavorite(choice.value),
      star: this.isFavorite(choice.value) ? "★" : "☆",
      favoriteTip: this.isFavorite(choice.value) ? "Remove from favorites" : "Add to favorites",
      checkLabel:
        this.pickerDimension === "host" ? "Pick observed host " + choice.label : choice.label,
      reason: this.pickerReasons.get(choice.key) ?? "",
      ...choice,
      selected: this.pickerValues.some((value) => filterValueKey(value) === choice.key),
      countText:
        this.pickerLoading || this.pickerError || !this.pickerCounts.has(choice.key)
          ? "—"
          : String(this.pickerCounts.get(choice.key)),
    }));
    options.sort(
      (left, right) =>
        Number(this.pickerInitialValues.has(right.key)) -
        Number(this.pickerInitialValues.has(left.key)),
    );
    const long = options.length > 10 && !this.isTlsAlgorithmPicker();
    // Keep rows in their original section while editing, including zero-count
    // choices under More values. Reopening captures the new applied selection.
    const primary = (option: (typeof options)[number]) => {
      const visible =
        this.pickerOptionSections.get(option.key) ??
        (!long || option.selected || option.countText !== "0");
      if (!this.pickerLoading && !this.pickerError) {
        this.pickerOptionSections.set(option.key, visible);
      }
      return visible;
    };
    this.pickerOptions = options.filter(primary);
    this.pickerMoreOptions = options.filter((option) => !primary(option));
    await this.rebuildSavedOptions();
    await this.$whenRendered();
    if (!current() || !focus()) {
      return;
    }
    if (restore && focused && !focused.isConnected) {
      const root = this.getRootNode() as ShadowRoot;
      const fallback = restore.startsWith("saved-")
        ? restore.replace("saved-", "selected-")
        : restore.replace("selected-", "saved-");
      (root.getElementById(restore) ?? root.getElementById(fallback) ?? this.filterField).focus({
        preventScroll: true,
      });
    } else if (restore && focused && !focused.getClientRects().length) {
      (this.favoriteSearch?.getClientRects().length
        ? this.favoriteSearch
        : this.filterField
      ).focus();
    }
  }
  async togglePickerValue(key: string, event: Event): Promise<void> {
    const eventTarget = event?.currentTarget;
    const option = [...this.pickerOptions, ...this.pickerMoreOptions].find(
      (option) => option.key === key,
    );
    if (!option) {
      return;
    }
    if ((eventTarget as HTMLInputElement).checked) {
      if (this.pickerValues.length + this.pickerSavedValues.length >= 128) {
        this.pickerError = "Choose at most 128 values in one field.";
        await this.rebuildPickerOptions();
        return;
      }
      this.pickerValues = [...this.pickerValues, option.value];
    } else {
      this.pickerValues = this.pickerValues.filter((value) => filterValueKey(value) !== key);
    }
    // Preserve row placement and focus while changing the draft.
    await this.rebuildPickerOptions();
    await this.draftChanged();
  }
  async clearPicker(): Promise<void> {
    this.pickerValues = [];
    this.pickerSavedValues = [];
    this.pickerPaste = "";
    if (this.filterPaste) {
      this.filterPaste.value = "";
    }
    this.pickerApplyLabel = "Apply filter";
    this.pickerEntryError = "";
    this.pickerConstraints = [];
    this.filterInput.value = "";
    this.filterInput.setCustomValidity("");
    this.filterFrom.value = "";
    this.filterTo.value = "";
    this.filterFrom.setCustomValidity("");
    await this.rebuildPickerOptions();
    await this.draftChanged();
  }
  removePickerConstraint(operator: string): void {
    this.pickerConstraints = this.pickerConstraints.filter(
      (filter) => filter.operator !== operator,
    );
    if (operator === "minimum") {
      this.filterFrom.value = "";
      delete this.pickerOriginalTimeBounds.from;
    }
    if (operator === "maximum") {
      this.filterTo.value = "";
      delete this.pickerOriginalTimeBounds.to;
    }
    this.filterFrom.setCustomValidity("");
    this.filterTo.setCustomValidity("");
  }
  pickerOptionBlurred(event: FocusEvent): void {
    // Pointer focus happens before click. Reflowing now can move Apply (or the
    // next checkbox) out from under the pointer and silently swallow that click.
    if (
      (!this.pickerObserved && !this.isTlsAlgorithmPicker()) ||
      (event.relatedTarget as HTMLElement | null)?.matches(":active")
    ) {
      return;
    }
    const generation = this.pickerGeneration;
    queueMicrotask(async () => {
      if (this.pickerOpen && generation === this.pickerGeneration) {
        await this.rebuildPickerOptions();
      }
    });
  }
  async closePicker(): Promise<void> {
    const ended = this.endPicker();
    this.filterPicker.hidePopover();
    this.restorePickerFocus();
    await ended;
  }
  private isCurrentPicker(session: number): boolean {
    return (
      session === this.pickerSession &&
      this.isConnected &&
      this.pickerOpen &&
      this.filterPicker.matches(":popover-open")
    );
  }
  private async endPicker(): Promise<void> {
    if (this.pickerOpen) {
      const remembered = this.rememberPickerDraft();
      this.pickerOpen = false;
      this.pickerSession++;
      this.pickerGeneration++;
      this.pickerLoading = false;
      this.refreshPickerFields();
      await remembered;
    }
  }
  private restorePickerFocus(): void {
    const target = this.pickerReturn;
    this.pickerReturn = null;
    (target?.isConnected && target.getClientRects().length ? target : this.filterButton).focus({
      preventScroll: true,
    });
  }
  async pickerToggled(event: ToggleEvent): Promise<void> {
    if (event.newState === "closed" && !this.filterPicker.matches(":popover-open")) {
      await this.endPicker();
      const active = (this.getRootNode() as ShadowRoot).activeElement;
      if (active && this.filterPicker.contains(active)) {
        this.restorePickerFocus();
      }
    }
  }
  async pickerKey(event: KeyboardEvent): Promise<void> {
    if (event.key === "Enter" && event.target === this.favoriteSearch) {
      event.preventDefault();
    }
    if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      await this.closePicker();
    }
  }
  observedSearchKey(event: KeyboardEvent): void {
    if (event.key === "Enter") {
      event.preventDefault();
      window.clearTimeout(this.facetSearchTimer);
      void this.loadFacets();
    }
  }
  async observedSearchChanged(event: Event): Promise<void> {
    const eventTarget = event?.currentTarget;
    this.pickerSearch = (eventTarget as HTMLInputElement).value;
    this.pickerGeneration++;
    this.pickerLoading = true;
    this.pickerCountOptions = [];
    this.pickerCounts.clear();
    this.pickerNextOffset = null;
    this.pickerObservedShown = 0;
    this.facetMore = false;
    await this.rebuildPickerOptions();
    window.clearTimeout(this.facetSearchTimer);
    this.facetSearchTimer = window.setTimeout(() => void this.loadFacets(), 120);
  }
  async addObservedValue(): Promise<void> {
    let value = this.pickerSearch.trim().toLowerCase();
    if (this.pickerDimension === "content-type") {
      value = value.split(";")[0]!.trim();
    }
    if (!value || /[\p{Cc}]/u.test(value)) {
      this.pickerError = "Enter a value without control characters.";
      return;
    }
    let alternative: TrafficFilterValue;
    try {
      alternative = canonicalFilterValue(this.pickerDimension, { kind: "text", value });
    } catch (error) {
      this.pickerEntryError = describeError(error);
      return;
    }
    const key = filterValueKey(alternative);
    if (!this.pickerValues.some((item) => filterValueKey(item) === key)) {
      if (this.pickerValues.length + this.pickerSavedValues.length >= 128) {
        this.pickerError = "Choose at most 128 values in one field.";
        return;
      }
      this.pickerValues = [...this.pickerValues, alternative];
    }
    // Explicit authoring must reveal the chosen row even when it previously
    // lived in collapsed More values. Checkbox edits retain their section.
    this.pickerOptionSections.set(key, true);
    await this.rebuildPickerOptions();
    await this.draftChanged();
  }
  loadMoreFacets(): void {
    if (!this.pickerCanMore || this.pickerLoading) {
      return;
    }
    this.facetMore = true;
    this.pickerLoading = true;
    void this.loadFacets();
  }
  async rangeEdited(event?: Event): Promise<void> {
    const eventTarget = event?.currentTarget;
    this.filterFrom.setCustomValidity("");
    this.filterTo.setCustomValidity("");
    if (eventTarget === this.filterFrom) {
      delete this.pickerOriginalTimeBounds.from;
    } else if (eventTarget === this.filterTo) {
      delete this.pickerOriginalTimeBounds.to;
    } else {
      this.pickerOriginalTimeBounds = {};
    }
    await this.draftChanged();
  }
  async changeRangeUnit(event: Event): Promise<void> {
    const eventTarget = event?.currentTarget;
    this.pickerRangeUnit = (eventTarget as HTMLSelectElement).value;
    await this.rangeEdited();
  }
  async rangePreset(event: Event): Promise<void> {
    const eventTarget = event?.currentTarget;
    const value = (eventTarget as HTMLSelectElement).value;
    await this.rangeEdited();
    this.filterTo.value = "";
    if (value === "second" || value === "ten-seconds") {
      this.pickerRangeUnit = "s";
      this.filterFrom.value = value === "second" ? "1" : "10";
    } else if (value === "kib" || value === "mib") {
      this.pickerRangeUnit = value === "kib" ? "KiB" : "MiB";
      this.filterFrom.value = "1";
    } else if (["five-minutes", "hour", "today"].includes(value)) {
      const date = new Date();
      if (value === "today") {
        date.setHours(0, 0, 0, 0);
      } else {
        date.setTime(date.valueOf() - (value === "hour" ? 3600000 : 300000));
      }
      this.filterFrom.value = localDateTimeInput(String(date.valueOf()));
    }
    (eventTarget as HTMLSelectElement).value = "";
    await this.draftChanged();
  }
  async loadFacets(): Promise<void> {
    this.facetAgain = true;
    if (this.facetPending) {
      return this.facetPending;
    }
    this.facetPending = (async () => {
      while (this.facetAgain && this.pickerOpen && this.isConnected) {
        this.facetAgain = false;
        const current = captureRenderScope(this, () => [
          this.pickerOpen,
          this.pickerGeneration,
          this.queryRevision,
          this.facetRevision,
        ]);
        const dimension = this.pickerDimension,
          search = this.pickerObserved ? this.pickerSearch : null;
        const captureRevision = this.trafficRevision,
          query = this.pickerQuery(),
          observed = this.pickerObserved;
        const limitError = this.pickerLimitsError(query);
        if (limitError) {
          this.pickerLoading = false;
          this.pickerEntryError = limitError;
          this.pickerError = "";
          this.pickerCounts.clear();
          this.pickerReasons.clear();
          this.pickerScope = "Correct pending fields to load counts.";
          this.updatePickerPreview();
          await this.rebuildPickerOptions();
          continue;
        }
        const append = observed && this.facetMore && this.pickerNextOffset !== null;
        this.facetMore = false;
        const required = [
          ...new Map(
            [
              ...this.pickerChoices(dimension).map((option) => option.value),
              ...this.pickerValues,
              ...this.previewSavedValues(),
              ...this.pickerInitialValues.values(),
              ...this.pickerInitialSavedValues.values(),
              ...this.pickerRetainedSavedValues.values(),
              ...this.favorites.flatMap((entry) => (entry.value ? [entry.value] : [])),
            ].map((value) => [filterValueKey(value), value]),
          ).values(),
        ];
        try {
          const offset = append ? this.pickerNextOffset! : 0,
            desired = observed ? (append ? 50 : Math.max(50, this.pickerObservedShown)) : 512,
            limit = Math.min(desired, 512);
          const extensionKey = extensionColumnKey(dimension);
          let page: TrafficFacetPage;
          if (extensionKey) {
            const counts = await extensionFacets(query, extensionKey);
            page = {
              ...counts,
              dimension,
              includedOptions: [],
              totalOptions: counts.options.length,
              nextOffset: null,
            };
          } else {
            page = await invoke<TrafficFacetPage>("traffic_facets", {
              request: { query, dimension, search, offset, limit, includeValues: required },
            });
          }
          const options = [...page.options];
          const included = page.includedOptions;
          const paged =
            !extensionKey &&
            (dimension === "status" || (observed && options.length < desired)) &&
            page.nextOffset !== null;
          while (
            paged &&
            (dimension === "status" || options.length < desired) &&
            page.nextOffset !== null &&
            current() &&
            captureRevision === this.trafficRevision
          ) {
            page = await invoke<TrafficFacetPage>("traffic_facets", {
              request: {
                query,
                dimension,
                search,
                offset: page.nextOffset,
                limit: dimension === "status" ? 512 : Math.min(512, desired - options.length),
                includeValues: required,
              },
            });
            options.push(...page.options);
          }
          if (!current()) {
            continue;
          }
          if ((append || paged) && captureRevision !== this.trafficRevision) {
            this.facetAgain = true;
            continue;
          }
          const merged = observed
            ? append
              ? [...this.pickerCountOptions, ...options]
              : options
            : options;
          this.pickerCountOptions = [
            ...new Map(merged.map((option) => [option.key, option])).values(),
          ];
          this.pickerCounts = new Map(
            [...this.pickerCountOptions, ...included].map((option) => [option.key, option.count]),
          );
          this.pickerReasons = new Map(
            this.pickerCountOptions.map((option) => [option.key, option.matchReason ?? ""]),
          );
          this.pickerCountPreview =
            page.draftEntries === undefined
              ? "After Apply · Count unavailable"
              : `After Apply · ${page.draftEntries} of ${page.matchingEntries} requests`;
          this.pickerNextOffset = observed ? page.nextOffset : null;
          this.pickerObservedTotal = page.totalOptions;
          this.pickerObservedShown = this.pickerCountOptions.length;
          this.pickerCanMore = observed && page.nextOffset !== null;
          this.pickerSuggestionHint = observed
            ? "Showing " +
              this.pickerObservedShown +
              " of " +
              page.totalOptions +
              (hasFilterPresets(dimension) ? " matching choices." : " observed values.")
            : "";
          this.pickerLoading = false;
          this.updatePickerPreview();
          this.pickerError = "";
          this.pickerOmission = page.omittedEntries
            ? `${page.omittedEntries.toLocaleString()} ${page.omittedEntries === 1 ? "entry has a value" : "entries have values"} outside exact filter limits.` +
              (this.pickerCustom ? " Use Contains under Additional requirements." : "")
            : "";
          if (extensionKey && page.omittedEntries) {
            this.pickerOmission =
              page.omittedEntries.toLocaleString() +
              (page.omittedEntries === 1 ? " entry" : " entries") +
              " could not be classified. Narrow Traffic and try again.";
          }
          this.pickerScope =
            page.matchingEntries.toLocaleString() +
            (page.matchingEntries === 1 ? " request." : " requests.") +
            " Counts ignore this field’s filters." +
            ((this.pickerCounts.get("other") ?? 0) > 0 ||
            this.pickerValues.some((value) => value.kind === "other")
              ? dimension === "status"
                ? " Other includes codes outside 100–599."
                : " Other includes values outside the common choices; missing evidence is separate."
              : "");
          await this.rebuildPickerOptions();
        } catch (error: unknown) {
          if (current()) {
            this.pickerLoading = false;
            this.pickerCountPreview = "After Apply · Count unavailable";
            this.pickerCounts.clear();
            this.updatePickerPreview();
            this.pickerError = "Counts unavailable: " + describeError(error);
            await this.rebuildPickerOptions();
          }
        }
      }
    })();
    try {
      await this.facetPending;
    } finally {
      this.facetPending = null;
      // A library refresh can queue after the worker loop exits but before its
      // promise's cleanup runs. Do not strand that final request in Loading.
      if (this.facetAgain && this.pickerOpen && this.isConnected) {
        void this.loadFacets();
      }
    }
  }
  private contextFilterValues(row: SessionSummary): ContextValue[] {
    return [
      {
        dimension: "host",
        label: "Host: " + row.host,
        value: { kind: "text", value: row.host.toLowerCase() },
      },
      {
        dimension: "process",
        label: "Process: " + (row.caller.processName ?? "No process name"),
        value:
          row.caller.processName == null
            ? { kind: "unavailable" }
            : { kind: "text", value: row.caller.processName.toLowerCase() },
      },
      {
        dimension: "status",
        label: "Status: " + (row.status ?? "Unavailable"),
        value:
          row.status == null
            ? { kind: "unavailable" }
            : { kind: "number", value: String(row.status) },
      },
      {
        dimension: "content-type",
        label: "Content type: " + (row.contentType ?? "Missing"),
        value:
          row.contentType == null
            ? { kind: "unavailable" }
            : { kind: "text", value: row.contentType.toLowerCase() },
      },
    ];
  }
  private prepareContextValues(row: SessionSummary): void {
    this.contextValues = this.contextFilterValues(row);
    this.contextBreakpointApp = canSeedBreakpointApp(row);
  }
  private async loadInspectorContext(id: string): Promise<SessionSummary | null> {
    const cached = this.rowCache.get(id);
    if (cached) {
      return cached;
    }
    try {
      const page = await invoke<SessionPage>("query_sessions", {
        query: { focusId: id, limit: 1 },
      });
      return page.sessions.find((row) => row.id === id) ?? null;
    } catch {
      return null;
    }
  }
  prepareInspectorContext(retry = true): void {
    const generation = ++this.inspectorContextGeneration,
      id = this.selectedDetail?.id,
      row =
        this.rowCache.get(id ?? "") ??
        (this.inspectorContextRow?.id === id ? this.inspectorContextRow : null);
    this.inspectorContextReady = !!row;
    this.inspectorBreakpointApp = !!row && canSeedBreakpointApp(row);
    this.inspectorContextValues = row
      ? this.contextFilterValues(row)
      : (structuredClone(initialState.inspectorContextValues) as ContextValue[]);
    this.inspectorContextStatus = "Filter values unavailable. Reopen Actions to retry.";
    if (row || !id || !retry) {
      return;
    }
    const selection = this.inspectionGeneration;
    this.inspectorContextStatus = "Loading filter values…";
    void this.loadInspectorContext(id).then((context) => {
      if (
        !this.isConnected ||
        generation !== this.inspectorContextGeneration ||
        selection !== this.inspectionGeneration ||
        this.selectedDetail?.id !== id
      ) {
        return;
      }
      this.inspectorContextRow = context;
      this.prepareInspectorContext(false);
    });
  }
  async openContextFilter(
    dimension: TrafficDimension,
    event: Event,
    inspector = false,
  ): Promise<void> {
    if (inspector && !this.inspectorContextReady) {
      return;
    }
    const option = (inspector ? this.inspectorContextValues : this.contextValues).find(
      (item) => item.dimension === dimension,
    );
    if (!option) {
      return;
    }
    event.stopPropagation();
    this.trafficMenu.hidePopover();
    this.requestActionsMenu.hidePopover();
    await this.openFilterPicker(dimension);
    const text = option.value.kind === "text" ? option.value.value : "";
    if (/[\p{Cc}]/u.test(text)) {
      this.pickerValues = [];
      this.pickerConstraints = [];
      this.pickerError =
        "This value contains control characters. Use Contains under Additional requirements.";
    } else {
      this.pickerValues = [option.value];
      this.pickerConstraints = [];
      this.pickerCounts.clear();
      await this.rebuildPickerOptions();
      await this.draftChanged();
    }
    this.pickerReturn = inspector ? this.actionsButton : this.trafficTable;
  }
  private refreshChips(): void {
    this.filterChips = trafficFilterChips(
      this.filters,
      this.filterGroups,
      this.fetchDestinations,
      this.pickerFields,
    );
    this.filterCount = this.filterChips.length + Number(!!this.headerSearch);
    const filtered = new Set(this.filterChips.map((chip) => chip.dimension));
    this.pickerFields = this.pickerFields.map((field) =>
      pickerFieldChoice(field, filtered.has(field.id), this.pickerDrafts.has(field.id)),
    );
  }
  filterGroupsChanged(): void {
    this.rebuildExtensionColumns();
  }
  private clearDimension(dimension: TrafficDimension): void {
    this.filters = this.filters.filter((filter) => filter.column !== dimension);
    this.filterGroups = this.filterGroups.filter((group) => group.dimension !== dimension);
    if (dimension === "fetch-destination") {
      this.fetchDestinations = [];
    }
  }
  async removeFilterDimension(dimension: TrafficDimension): Promise<void> {
    if (this.pickerOpen) {
      await this.closePicker();
    }
    const focused = (this.getRootNode() as ShadowRoot).activeElement as HTMLElement | null;
    this.pickerDrafts.delete(dimension);
    this.clearDimension(dimension);
    this.queryRevision++;
    this.updatePickerDraftState();
    this.refreshPickerFields();
    const focus = captureFocus(this),
      current = captureRenderScope(this, () => [this.queryRevision, this.pickerSession]);
    await this.$whenRendered();
    if (current() && focus() && focused?.matches(".filter-chip button") && !focused.isConnected) {
      this.filterButton.focus({ preventScroll: true });
    }
    await this.refreshSessions(undefined, true);
  }
  private scheduleTrafficClock(): void {
    const enabled =
      this.isConnected &&
      this.view === "traffic" &&
      !this.viewerMode &&
      (this.lifecycle === "running" ||
        this.lifecycle === "draining" ||
        !!this.selectedDetail?.stream?.lifetime?.live);
    if (!enabled) {
      window.clearTimeout(this.trafficClock);
      this.trafficClock = undefined;
      return;
    }
    if (this.trafficClock !== undefined || this.trafficClockBusy) {
      return;
    }
    this.trafficClock = window.setTimeout(() => {
      this.trafficClock = undefined;
      this.trafficClockBusy = true;
      void (async () => {
        try {
          await this.refreshSessions();
          if (this.selectedDetail?.stream?.lifetime?.live) {
            await this.refreshInspection();
          }
        } finally {
          this.trafficClockBusy = false;
          this.scheduleTrafficClock();
        }
      })();
    }, 1000);
  }
  async openStreamDisclosure(row: SessionSummary, event: MouseEvent): Promise<void> {
    const eventTarget = event?.currentTarget;
    event.stopPropagation();
    this.disclosedStream = row;
    this.streamReturn = eventTarget as HTMLElement;
    this.describeStream(row);
    const current = await renderPresentation(this, () => [
      this.streamDisclosureRevision,
      this.disclosedStream?.id,
      this.view,
    ]);
    if (!current()) {
      return;
    }
    this.streamDisclosure.showPopover();
    this.streamTypeButton.focus({ preventScroll: true });
  }
  streamControlKey(event: KeyboardEvent): void {
    event.stopPropagation();
  }
  private describeStream(row: SessionSummary): void {
    this.streamDisclosureLabel = row.streamProtocol === "sse" ? "SSE" : "WebSocket";
    this.streamDisclosureState = stateText(row.terminal);
    this.streamDisclosureTiming = lifetimeDescription(row.streamLifetime);
    this.streamDisclosureHttp =
      cellText(row, "protocol") +
      " · " +
      (row.streamProtocol === "sse"
        ? "Response headers: " + formatDuration(row.responseHeadersMs)
        : "Handshake: " + formatDuration(row.httpDurationMs));
    this.streamTypeAction = "Filter " + this.streamDisclosureLabel;
    this.streamStateAction = "Filter " + stateText(row.terminal).toLowerCase();
  }
  private streamDisclosureRevision = 0;
  closeStreamDisclosure(): void {
    this.streamDisclosureRevision++;
    this.streamDisclosure.hidePopover();
    const target = this.streamReturn;
    this.streamReturn = null;
    (target?.isConnected ? target : this.trafficTable).focus({ preventScroll: true });
  }
  streamDisclosureKey(event: KeyboardEvent): void {
    if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      this.closeStreamDisclosure();
    }
  }
  async filterDisclosedStream(state = false): Promise<void> {
    const row = this.disclosedStream;
    if (!row) {
      return;
    }
    const dimension: TrafficDimension = state ? "state" : "traffic-type";
    this.clearDimension(dimension);
    this.filterGroups = [
      ...this.filterGroups,
      {
        dimension,
        values: [
          {
            kind: "text",
            value: state ? row.terminal : row.streamProtocol === "sse" ? "sse" : "websocket",
          },
        ],
      },
    ];
    this.queryRevision++;
    this.closeStreamDisclosure();
    await this.refreshSessions(undefined, true);
  }
  @observable trafficSearchKind = "filter";
  @observable searchPlaceholder = "Filter URLs and processes";
  @observable liveFilter = "";
  @observable searchText = "";
  @observable searchingTraffic = false;
  @observable searchMode = "text";
  @observable searchCaseSensitive = false;
  @observable searchIgnoreAccents = false;
  @observable searchMetadata = true;
  @observable searchRequestHeaders = true;
  @observable searchResponseHeaders = true;
  @observable searchRequestBodies = false;
  @observable matchBusy = false;
  @observable matchHasLocation = false;
  @observable matchError = "";
  @observable matchEntryLabel = "";
  @observable matchPosition = "";
  @observable matchField = "";
  @observable matchBefore = "";
  @observable matchText = "";
  @observable matchAfter = "";
  @observable matchNote = "";
  @observable matchHasPrevious = false;
  @observable matchHasNext = false;
  @observable matchHasPreviousEntry = false;
  @observable matchHasNextEntry = false;
  matchDialog!: HTMLDialogElement;
  private matchGeneration = 0;
  private matchLocations: TrafficSearchMatch[] = [];
  private matchIndex = 0;
  private matchEntryId = "";
  private matchCurrentId = "";
  private matchPreserveSelection = false;
  private matchMore = false;
  private matchOffset = 0;
  private matchPreviousOffsets: number[] = [];
  private matchReturnFocus: HTMLElement | null = null;
  private searchCancelRequested = false;
  @observable searchBodies = true;
  @observable searchBodyLimitMiB = 16;
  @observable selectSearchMatches = false;
  @observable contentSearchStatus = "";
  @observable contentSearchCoverage = "";
  @observable contentSearchLabel = "";
  @observable contentMatchCount = 0;
  @observable contentSearchActive = false;
  private searchOperation = "";
  private searchResultId: string | null = null;
  private searchMatchIds: string[] = [];
  private matchRevision = -1;
  @observable tableWidth = "1000px";
  @observable listShare = "45%";
  @observable requestShare = "45%";
  @observable dividerOrientation = "horizontal";
  @observable menuColumn = columnDefinitions[0]!;
  @observable menuX = "12px";
  @observable menuY = "80px";
  @observable ascendingLabel = "Sort A–Z";
  @observable descendingLabel = "Sort Z–A";
  @observable pinLabel = "Pin column";
  @observable draggingColumn = "";
  @observable dropColumnId = "";
  @observable dropPlacement = "";
  filterForm!: HTMLFormElement;
  sessionScroller!: HTMLElement;
  trafficTable!: HTMLTableElement;
  columnMenu!: HTMLElement;
  filterInput!: HTMLInputElement;
  filterOperator!: HTMLSelectElement;
  searchInput!: HTMLInputElement;
  private watching = false;
  private sessionUpdates: Channel<SessionHint> | null = null;
  private queryPending: Promise<void> | null = null;
  private queryAgain = false;
  private forceUpdate = false;
  private inspectionGeneration = 0;
  private inspectionSummaryId = "";
  private listRequest = 0;
  private appliedListRequest = 0;
  private queryRevisionValue = 0;
  private get queryRevision(): number {
    return this.queryRevisionValue;
  }
  private set queryRevision(revision: number) {
    this.queryRevisionValue = revision;
    if (!this.showingTimeline()) {
      this.discardStaleTimeline();
    }
  }
  private resize: {
    id: ColumnId;
    startX: number;
    width: number;
    previous: number;
    pointer: number;
  } | null = null;
  private columnDrag: {
    id: ColumnId;
    startX: number;
    startY: number;
    pointer: number;
    target: ColumnId | null;
    active: boolean;
    handle: HTMLElement;
  } | null = null;
  private suppressMenuUntil = 0;
  private searchTimer: number | undefined;
  private layoutObserver: ResizeObserver | null = null;
  private liveInspection: Promise<void> | null = null;
  private inspectionAgain = false;
  private queryLoaded = false;
  private queryError = "";
  private watchError = "";

  protected hydratedCallback(): void {
    if (this.view === "traffic") {
      void this.classifications.connect();
    }
    this.pickerFields = filterDimensions.map((field) => pickerFieldChoice(field));
    this.layoutObserver = new ResizeObserver(() => {
      this.measurePinnedColumns();
      this.scheduleViewport();
      this.fitFilterPicker();
    });
    this.layoutObserver.observe(this.sessionScroller);
    this.rowObserver = new ResizeObserver(async (entries) => {
      if (this.view !== "traffic" || !this.sessionScroller.clientHeight) {
        return;
      }
      this.pauseFollowingForScroll();
      const anchor = this.virtualList.anchor(this.listOffset);
      let changed = false;
      for (const entry of entries) {
        const element = entry.target as HTMLElement;
        if (element.dataset.loading === "true") {
          continue;
        }
        const size =
          entry.borderBoxSize[0]?.blockSize ?? entry.target.getBoundingClientRect().height;
        changed = this.virtualList.uniformSize(size) || changed;
      }
      if (changed) {
        this.viewportRowsDirty = true;
        this.updateSpacers();
        const revision = this.rowRevision,
          scrollTop = this.sessionScroller.scrollTop;
        await this.$whenRendered();
        if (
          !this.isConnected ||
          this.view !== "traffic" ||
          revision !== this.rowRevision ||
          this.sessionScroller.scrollTop !== scrollTop
        ) {
          this.scheduleViewport();
          return;
        }
        const top = this.virtualList.restore(anchor);
        if (top !== null) {
          this.listOffset = top;
        }
        this.scrollToLatest();
        this.scheduleViewport();
      }
    });
    this.scheduleTrafficClock();
    void this.watchSessions();
    void this.watchOpenedTraces();
    void invoke<{ windows: boolean }>("desktop_bootstrap")
      .then((bootstrap) => {
        if (this.isConnected) {
          this.windowsCommands = bootstrap.windows;
        }
      })
      .catch(() => {});
  }
  lifecycleChanged(): void {
    this.renderSessionState();
    this.renderFollowState();
    this.scheduleTrafficClock();
  }
  viewerModeChanged(): void {
    this.renderSessionState();
    this.renderFollowState();
    this.scheduleTrafficClock();
  }

  private updateNetlogActions(): void {
    const detail = this.selectedDetail;
    this.selectedNetlogAvailable =
      !!detail?.originalId &&
      this.traceMetadataRows.some((row) => row.id === detail.traceId && hasOriginalNetlog(row));
    if (
      this.captureReturnAvailable &&
      !this.traceMetadataRows.some(
        (row) => row.id === this.metadataTraceId && hasOriginalNetlog(row),
      )
    ) {
      this.captureReturnAvailable = false;
      this.captureBookmark = null;
      this.metadataOpen = false;
    }
  }
  traceMetadataRowsChanged(): void {
    this.updateNetlogActions();
    if (this.isConnected) {
      this.renderSessionState();
      void this.refreshMarkers();
    }
    const active = activeElement(this.ownerDocument);
    const focus =
      this.metadataDialog?.open &&
      active === this.metadataSourceSelect &&
      this.traceMetadataRows.length < 2
        ? captureFocus(this)
        : null;
    this.metadataTraceOptions = captureSourceOptions(this.traceMetadataRows);
    if (focus) {
      void this.focusMetadataScrollerWhenHidden(active, focus);
    }
  }
  sessionsChanged(): void {
    if (this.sessions.length) {
      this.showTraceImportHelp = false;
    }
  }

  private async watchOpenedTraces(): Promise<void> {
    try {
      const favorites = await listen("traffic-favorites-changed", () => {
        if (this.pickerOpen) {
          void this.loadFavorites();
        }
      });
      if (!this.isConnected) {
        favorites();
        return;
      }
      this.nativeUnlisteners.push(favorites);
      const closing = await listenInWindow("trace-close-requested", () => {
        this.markerPendingAction = "close";
        if (!this.markerUnsaved.open) {
          this.markerUnsaved.showModal();
        }
      });

      if (!this.isConnected) {
        closing();
        return;
      }
      this.nativeUnlisteners.push(closing);
      const opened = await listenInWindow("trace-open-request", () => {
        void this.takeOpenedTraces();
      });
      if (!this.isConnected) {
        opened();
        return;
      }
      this.nativeUnlisteners.push(opened);
      const expired = await listenInWindow("traffic-undo-expired", () => {
        const pendingMetadata = this.claimPendingTraceMetadata();
        this.invalidateTraceMetadataReads();
        void this.refreshTraceMetadataAfterRemoval(pendingMetadata);
      });
      if (!this.isConnected) {
        expired();
        return;
      }
      this.nativeUnlisteners.push(expired);
    } catch {
      /* Browser-hosted verification has no native file events. */
    }
    await this.takeOpenedTraces();
  }
  private async takeOpenedTraces(): Promise<void> {
    try {
      const files =
        await invoke<Array<{ path: string; shareAsCase: boolean }>>("take_opened_traces");
      if (!this.isConnected) {
        return;
      }
      for (const file of files) {
        this.openedFileQueue.push({ ...file, ask: !this.viewerMode });
      }
      await this.processOpenedTraces();
    } catch (error: unknown) {
      this.importStatus = "Opened capture could not be read: " + describeError(error);
      await this.showError("Could not open capture", describeError(error));
    }
  }
  async processOpenedTraces(): Promise<void> {
    if (this.openingSavedFile) {
      return;
    }
    this.openingSavedFile = true;
    try {
      while (
        this.isConnected &&
        !this.importingTrace &&
        !this.openTraceDialog.open &&
        !this.portableCase.caseDialog.open &&
        !this.portableCase.caseBusy &&
        this.openedFileQueue.length
      ) {
        const file = this.openedFileQueue.shift()!;
        try {
          if (file.shareAsCase && this.viewerMode) {
            const trace = await this.importTrace(file.path);
            if (trace && this.isConnected && !this.portableCase.caseDialog.open) {
              await this.showWorkspaceCase(this.filesMenuButton, trace.name);
            }
            continue;
          }
          const isCase = await invoke<boolean>("saved_file_is_case", { path: file.path });
          if (!this.isConnected) {
            return;
          }
          if (isCase) {
            await this.portableCase.showPath(file.path, this.filesMenuButton);
            if (this.portableCase.caseDialog.open) {
              return;
            }
            continue;
          }
          if (file.ask) {
            this.openedTracePath = file.path;
            this.openedTraceName = file.path.split(/[\\/]/).pop() ?? file.path;
            this.openTraceDialog.showModal();
            return;
          }
          await this.importTrace(file.path);
        } catch (error: unknown) {
          await this.showError("Could not open file", describeError(error));
        }
      }
    } finally {
      this.openingSavedFile = false;
    }
  }
  async importPaths(paths: string[], { chooseDestination = false } = {}): Promise<void> {
    for (const path of paths) {
      this.openedFileQueue.push({ path, ask: chooseDestination });
    }
    await this.processOpenedTraces();
  }
  async chooseOpenedTrace(separate: boolean): Promise<void> {
    const path = this.openedTracePath;
    this.openedTracePath = "";
    this.openTraceDialog.close();
    if (separate) {
      try {
        await invoke("open_trace_viewer", { paths: [path] });
      } catch (error: unknown) {
        this.importStatus = "Capture viewer could not be opened: " + describeError(error);
        await this.showError("Could not open capture viewer", describeError(error));
      }
    } else {
      await this.importTrace(path);
    }
    await this.processOpenedTraces();
  }
  cancelOpenedTrace(event?: Event): void {
    event?.preventDefault();
    this.openedTracePath = "";
    this.openTraceDialog.close();
    void this.processOpenedTraces();
  }
  async openSavedTrace(separate: boolean): Promise<void> {
    this.closePopover(this.filesMenu, this.filesMenuButton);
    if (this.importingTrace || this.pickingTrace) {
      return;
    }
    this.pickingTrace = true;
    try {
      const path = await invoke<string | null>("pick_trace_path");
      if (!path || !this.isConnected) {
        return;
      }
      if (separate) {
        await invoke("open_trace_viewer", { paths: [path] });
      } else {
        this.openedFileQueue.push({ path, ask: false });
        await this.processOpenedTraces();
      }
    } catch (error: unknown) {
      this.importStatus = "Capture could not be opened: " + describeError(error);
      await this.showError("Could not open capture", describeError(error));
    } finally {
      this.pickingTrace = false;
    }
  }
  async openViewer(): Promise<void> {
    this.closePopover(this.viewMenu, this.viewMenuButton);
    if (this.openingViewer) {
      return;
    }
    this.openingViewer = true;
    try {
      await invoke("open_trace_viewer", { paths: [] });
    } catch (error: unknown) {
      await this.showError("Could not open capture viewer", describeError(error));
    } finally {
      this.openingViewer = false;
    }
  }
  private async importTrace(
    path: string,
    temporaryFiles?: boolean,
  ): Promise<TraceMetadata | undefined> {
    const autoOpenDetails =
      this.viewerMode &&
      this.view === "traffic" &&
      !this.virtualList.ids.length &&
      !this.traceMetadataRows.length &&
      !this.metadataDialog.open;
    let intent = capturePresentationIntent(this);
    const name = path.split(/[\\/]/).pop() ?? path;
    this.importingTrace = true;
    this.importCancellationRequested = false;
    this.importReceiptTraceId = "";
    this.importPercent = 0;
    this.importStatus = `Indexing ${name}…`;
    const operationId = crypto.randomUUID();
    this.importOperation = operationId;
    const clearedNetlogs = new Map<string, ClearedNetlog>();
    this.netlogsClearedDuringImport = clearedNetlogs;
    let failure: string | null = null;
    let imported: TraceMetadata | undefined;
    const onProgress = new Channel<TraceImportProgress>();
    onProgress.onmessage = (progress) => {
      if (this.isConnected && this.importOperation === progress.operationId) {
        this.importPercent = progress.total
          ? Math.min(99, Math.floor((progress.completed / progress.total) * 100))
          : 0;
      }
    };
    try {
      const result = await this.withTracePassword(`Open ${name}`, (password) =>
        this.archivePicker.run(
          path,
          operationId,
          (archiveMember, confirmed) => {
            if (confirmed) {
              intent.dispose();
              intent = capturePresentationIntent(this);
            }
            return invoke<TraceImportResult>("import_trace", {
              request: { path, password, operationId },
              archiveMember,
              onProgress,
              netlogTemporaryFiles: temporaryFiles ?? null,
            });
          },
          () => this.isConnected && !this.importCancellationRequested,
        ),
      );
      if (result === null) {
        if (this.isConnected && this.importOperation === operationId) {
          this.importStatus = "Import canceled. Traffic is unchanged.";
        }
        return;
      }
      if (!this.isConnected || this.importOperation !== operationId) {
        return;
      }
      const change = clearedNetlogs.get(result.trace.id);
      if (change) {
        this.importStatus = "";
        const retained = reconcileClearedNetlog(result.trace, change);
        if (retained) {
          this.recoverLateCaptureMetadata(retained);
        }
        return;
      }
      this.importPercent = 100;
      this.importReceiptTraceId = result.trace.id;
      const partial = captureIsPartial(result.trace);
      const details = captureDetails(result.trace);
      this.importStatus =
        details.netlog && !result.trace.sessions
          ? `${partial ? "Recovered" : "Imported"} browser diagnostics from ${details.name}. No HTTP requests could be reconstructed.`
          : `${partial ? "Recovered" : "Imported"} ${result.trace.sessions} ${result.trace.sessions === 1 ? "entry" : "entries"} from ${captureDisplayName(result.trace)}.`;
      if (partial) {
        this.importStatus += " The capture ended before all data was written.";
      } else if (result.issues.length) {
        this.importStatus += " Some saved evidence is incomplete.";
      }

      // Preserve the committed import while the inventory refresh is pending.
      this.invalidateTraceMetadataReads();
      this.traceMetadataRows = [
        ...this.traceMetadataRows.filter((trace) => trace.id !== result.trace.id),
        result.trace,
      ];
      await this.refreshTraceMetadata().catch(() => {});
      if (!this.isConnected || this.importOperation !== operationId) {
        return;
      }
      await this.refreshMarkers();
      if (this.viewerMode && this.markerCount) {
        this.markersOpen = true;
      }
      this.queryRevision++;
      await this.refreshSessions(undefined, true);
      if (
        this.isConnected &&
        this.importOperation === operationId &&
        !clearedNetlogs.has(result.trace.id)
      ) {
        imported = result.trace;
      }
    } catch (error: unknown) {
      if (this.isConnected && this.importOperation === operationId) {
        const message = describeError(error);
        if (message.includes("canceled")) {
          this.importStatus = "Import canceled. Traffic is unchanged.";
        } else {
          failure = message;
          this.importStatus = "Import failed: " + message;
        }
      }
    } finally {
      onProgress.onmessage = () => {};
      if (this.importOperation === operationId) {
        this.importOperation = "";
        this.netlogsClearedDuringImport = null;
        this.importingTrace = false;
      }
      if (
        imported &&
        autoOpenDetails &&
        !imported.sessions &&
        captureDetails(imported).netlog &&
        this.view === "traffic" &&
        !this.openedFileQueue.length &&
        !this.virtualList.ids.length &&
        intent.current()
      ) {
        void this.showTraceMetadata(imported.id);
      }
      intent.dispose();
    }
    if (failure && this.isConnected) {
      await this.showError(
        "Import failed",
        (path.split(/[\\/]/).pop() ?? path) +
          "\n\n" +
          failure +
          "\n\nTraffic is unchanged. Choose another capture or try importing again.",
      );
      if (this.isConnected && this.view === "traffic") {
        this.filesMenuButton.focus();
      }
    }
    return imported;
  }
  dismissImportStatus(): void {
    if (this.importingTrace) {
      return;
    }
    this.importStatus = "";
    this.importReceiptTraceId = "";
    this.filesMenuButton.focus();
  }
  async cancelImport(): Promise<void> {
    if (this.importOperation) {
      this.importCancellationRequested = true;
      this.archivePicker.cancel();
      this.importStatus = "Canceling import…";
      try {
        await invoke("cancel_trace_import", { operationId: this.importOperation });
      } catch (error: unknown) {
        this.importStatus = "Cancel could not be requested: " + describeError(error);
      }
    }
  }
  async showTimings(): Promise<void> {
    this.closePopover(this.requestActionsMenu, this.actionsButton);
    this.closePopover(this.trafficMenu, this.trafficTable);
    const id =
      this.trafficSelection.ids.size === 1
        ? [...this.trafficSelection.ids][0]
        : this.selectedDetail?.id;
    if (!id) {
      return;
    }
    const active = (this.getRootNode() as ShadowRoot).activeElement;
    const returnFocus =
      active instanceof HTMLElement && active.closest(".selection-actions")
        ? this.detailsButton
        : this.trafficTable;
    await this.showRequestDetails(id, this.selectedUrlText, returnFocus);
  }
  private async showRequestDetails(
    id: string,
    url: string,
    returnFocus: HTMLElement | null,
    fromCapture = false,
    tab = "timings",
    utc = false,
  ): Promise<void> {
    this.cancelDetailsContextRead();
    this.detailsReturnFocus = returnFocus;
    this.detailsFromCapture = fromCapture;
    this.requestClockUtc = utc;
    this.showDetailsTab("timings");
    this.detailsUrl = url;
    this.detailsRequestFields = [];
    this.detailsHasSource = false;
    this.detailsSourceId = "";
    this.requestCaptureDetails = captureDetails();
    this.requestCaptureError = "";
    this.requestBrowserHop = 0;
    this.requestBrowserActivity = [];
    this.requestNetlogContext = null;
    this.savedNetlogOutcome = "";
    this.detailsRecordedEvents = null;
    this.detailsOriginalRequestId = "";
    this.detailsCertificateLoaded = false;
    this.timingId = id;
    this.timingWaterfall = [];
    this.timingMinor = [];
    this.timingWork = [];
    this.timingReportText = "";
    this.timingReportVisible = false;
    this.timingStatus = "";
    this.timingPhases = [];
    this.timingRows = [];
    this.timingTransports = [];
    this.timingFromNetlog = false;
    this.timingSaved = [];
    this.responseEvidenceRows = [];
    this.timingAutoResponse = null;
    this.headerEffectRows = [];
    this.bodyEditRows = [];
    this.timingSummary = "Loading measurements…";
    const current = await renderPresentation(this, () => [
      this.timingPresentation,
      this.timingId,
      this.view,
      this.metadataOpen,
    ]);
    if (!current() || (fromCapture && !this.metadataDialog.open)) {
      return;
    }
    this.timingDialog.showModal();
    const presentation = this.timingPresentation;
    const tabRevision = this.detailsTabRevision;
    const sourceReturn = tab === "source" ? capturePresentationIntent(this) : null;
    this.timingsActive = true;
    const currentTab = (revision: number) =>
      this.timingDialog.open &&
      this.timingPresentation === presentation &&
      this.detailsTabRevision === revision;
    try {
      await this.refreshTimings();
      if (!sourceReturn?.current() || !currentTab(tabRevision) || !this.detailsHasSource) {
        return;
      }
      this.showDetailsTab("source");
      const sourceRevision = this.detailsTabRevision;
      await this.$whenRendered();
      if (currentTab(sourceRevision) && sourceReturn.current()) {
        this.detailsCaptureButton.focus();
      }
    } finally {
      sourceReturn?.dispose();
    }
  }
  async refreshTimings(): Promise<void> {
    this.cancelDetailsContextRead();
    this.requestNetlogContext = null;
    const id = this.timingId,
      generation = ++this.timingGeneration;
    this.timingBusy = true;
    this.timingError = "";
    try {
      const detail = await invoke<SessionDetail>("session_detail", { id });
      if (!this.isConnected || generation !== this.timingGeneration) {
        return;
      }
      this.sourceRequestIdentity =
        "Workspace request " +
        detail.requestNumber +
        (detail.originalId ? " · Original request ID: " + detail.originalId : "") +
        (detail.originalRequestNumber
          ? " · Original number: " +
            detail.originalRequestNumber +
            " (" +
            detail.originalRequestNumberProvenance +
            ")"
          : "");
      const source = detail.traceId ?? "";
      this.detailsUrl = detail.requests[0]?.target ?? this.detailsUrl;
      this.detailsRequestFields = requestTextSources(id, detail.requests[0]);
      if (source !== this.detailsSourceId) {
        this.detailsSourceId = source;
        this.detailsHasSource = !!source;
      }
      if (source) {
        void this.loadDetailsSource(source, detail.originalId ?? null, generation);
      }
      const view = timingView(detail);
      this.timingTitle = "Timings and transport · " + (detail.requests[0]?.method ?? "Request");
      this.timingSummary = view.summary;
      this.timingPhases = view.phases;
      this.timingRows = view.timeline;
      this.timingTransports = view.transports;
      this.timingFromNetlog = view.fromNetlog;
      this.timingSaved = view.saved;
      this.responseEvidenceRows = responseEvidence(detail);
      this.timingAutoResponse = detail.autoResponse;
      this.bodyEditRows = (detail.bodyEdits ?? []).map((effect) => ({
        id: String(effect.sequence),
        name: effect.name,
        identity: effect.hookId,
        summary: bodyEditSummary(effect.report),
        beforeHash: effect.report.beforeSha256 ?? "Unavailable",
        afterHash: effect.report.afterSha256 ?? "Unavailable",
      }));
      this.headerEffectRows = (detail.headerEffects ?? []).map((effect) => ({
        id: String(effect.sequence),
        sequence: effect.sequence,
        name: effect.name,
        identity: effect.hookId,
        phase: effect.phase,
        state: effect.changed ? "Changed" : "No canonical change",
        details:
          [
            effect.headers.added.length ? "Added: " + effect.headers.added.join(", ") : "",
            effect.headers.removed.length ? "Removed: " + effect.headers.removed.join(", ") : "",
            effect.headers.changed.length
              ? "Changed values: " + effect.headers.changed.join(", ")
              : "",
          ]
            .filter(Boolean)
            .join(" · ") || "No header-name changes recorded",
      }));
      this.timingWaterfall = view.waterfall;
      this.timingMinor = view.minor;
      this.timingWork = view.work;
      this.timingRange = view.range;
      this.timingReportText =
        view.report +
        (this.headerEffectRows.length
          ? "\n\nRecorded header edits\n" +
            this.headerEffectRows
              .map(
                (row) =>
                  `${row.sequence}. ${row.phase} · ${row.name} · ${row.identity} · ${row.state} · ${row.details}`,
              )
              .join("\n")
          : "");
      this.timingReportText += this.bodyEditRows.length
        ? "\n\nRecorded body edits\n" +
          this.bodyEditRows
            .map(
              (row) =>
                `${row.id}. ${row.name} · ${row.identity} · ${row.summary} · decoded SHA-256 ${row.beforeHash} → ${row.afterHash}`,
            )
            .join("\n")
        : "";
      this.timingReportPreview.value = this.timingReportText;
    } catch (error: unknown) {
      if (generation === this.timingGeneration) {
        this.timingError = "Measurements unavailable: " + describeError(error);
      }
    } finally {
      if (generation === this.timingGeneration) {
        this.timingBusy = false;
      }
    }
  }
  async copyTimings(): Promise<void> {
    if (!this.timingReportText) {
      return;
    }
    try {
      await navigator.clipboard.writeText(this.timingReportText);
      this.timingStatus = "Timing report copied.";
    } catch {
      this.timingReportVisible = true;
      this.timingStatus = "Select the report text below and use Copy.";
    }
  }
  private timingPresentation = 0;
  private timingsActive = false;
  timingsKeydown(event: KeyboardEvent): void {
    if (event.key === "Escape" && this.detailsRecordedEvents) {
      this.closeTimings(event);
    }
  }
  closeTimings(event?: Event): void {
    event?.preventDefault();
    if (this.detailsRecordedEvents) {
      void this.backToRequestDetails();
      return;
    }
    this.dismissRequestDetails();
  }
  private dismissRequestDetails(): void {
    this.timingPresentation++;
    this.timingDialog.close();
    this.timingsClosed();
  }
  private dismissClearedRequestDetails(ids: ReadonlySet<string>): void {
    if (this.metadataRequestOrigin && ids.has(this.metadataRequestOrigin.id)) {
      this.metadataRequestOrigin = null;
    }
    if (ids.has(this.timingId)) {
      if (this.timingDialog.open && !this.metadataDialog.open) {
        this.detailsReturnFocus = this.trafficTable;
      }
      this.dismissRequestDetails();
    }
  }
  timingsClosed(): void {
    if (this.timingDialog.open || !this.timingsActive) {
      return;
    }
    this.timingsActive = false;
    this.cancelDetailsContextRead();
    this.detailsRecordedEvents = null;
    this.detailsEventReturn = null;
    this.detailsEventPresentation++;
    this.timingGeneration++;
    this.timingBusy = false;
    this.certificateInspector.cancelInspection();
    this.detailsReturnFocus?.focus({ preventScroll: true });
    this.detailsReturnFocus = null;
  }
  async openDetailsEvents(records: number[] | number | null, event: MouseEvent): Promise<void> {
    if (!this.timingDialog.open || !this.requestCaptureDetails.netlog?.originalEventsAvailable) {
      return;
    }
    const button = event.currentTarget as HTMLButtonElement;
    this.detailsEventReturn = {
      button,
      restoreFocus: captureFocusReturn(button, button.closest<HTMLElement>(".details-scroll")),
    };
    const focus = captureFocus(this);
    const presentation = ++this.detailsEventPresentation;
    this.detailsRecordedEvents =
      records == null
        ? { originalRequestId: this.detailsOriginalRequestId }
        : { records: typeof records === "number" ? [records] : records };
    await this.$whenRendered();
    if (this.timingDialog.open && this.detailsEventPresentation === presentation && focus()) {
      if (this.requestCaptureDetails.netlog?.originalEventsAvailable) {
        this.detailsEventBrowser?.focusSearch();
      } else {
        this.detailsEventBackButton?.focus();
      }
    }
  }

  async backToRequestDetails(): Promise<void> {
    const origin = this.detailsEventReturn;
    const focus = captureFocus(this);
    this.detailsEventReturn = null;
    const presentation = ++this.detailsEventPresentation;
    this.detailsRecordedEvents = null;
    await this.$whenRendered();
    if (this.timingDialog.open && this.detailsEventPresentation === presentation && focus()) {
      if (origin?.button.getClientRects().length) {
        origin.restoreFocus();
      } else {
        this.selectedDetailsTab()?.focus({ preventScroll: true });
      }
    }
  }

  private cancelDetailsContextRead(): void {
    const read = this.detailsContextRead;
    this.detailsContextRead = null;
    this.requestCaptureBusy = false;
    if (read) {
      void invoke("netlog_cancel_search", read).catch(() => undefined);
    }
  }

  private async loadDetailsSource(
    id: string,
    originalId: string | null,
    generation: number,
  ): Promise<void> {
    const current = () =>
      this.isConnected &&
      this.timingDialog.open &&
      generation === this.timingGeneration &&
      id === this.detailsSourceId;
    this.requestCaptureError = "";
    this.requestCaptureBusy = true;
    try {
      const trace =
        this.traceMetadataRows.find((trace) => trace.id === id) ??
        (await invoke<TraceMetadata[]>("trace_metadata_list")).find((trace) => trace.id === id);
      if (!current()) {
        return;
      }
      this.requestCaptureDetails = captureDetails(trace);
      const summary = this.requestCaptureDetails.netlog;
      if (originalId && summary?.requestEvidencePaged) {
        const observation = await invoke<unknown>("netlog_saved_observation", {
          traceId: id,
          originalId,
        });
        if (!current()) {
          return;
        }
        summary.requests = { [originalId]: observation };
      }
      const evidence = requestEvidence(summary, originalId);
      this.requestBrowserHop = evidence?.hop ?? 0;
      this.requestBrowserActivity = browserActivity(evidence);
      const outcome = evidence?.outcome;
      this.savedNetlogOutcome = outcome?.cached
        ? "Served from browser cache. HTTP status wasn’t recorded."
        : outcome?.cancelled
          ? outcome.networkError === undefined
            ? "The browser canceled the request."
            : `The browser canceled the request. Chromium network error ${outcome.networkError}.`
          : outcome?.networkError
            ? `The browser recorded network error ${outcome.networkError}.`
            : outcome?.status
              ? `The browser received HTTP ${outcome.status}.`
              : "";
      this.detailsOriginalRequestId = originalId ?? "";
      if (originalId && this.requestCaptureDetails.netlog?.originalEventsAvailable) {
        const read = { traceId: id, searchId: crypto.randomUUID() };
        this.detailsContextRead = read;
        try {
          const context = await invoke<NetlogRequestContext | null>("netlog_request_context", {
            ...read,
            originalId,
            id: this.timingId,
          });
          if (current() && context) {
            this.requestNetlogContext = {
              ...context,
              startClock: wallClock(summary?.clockOffset, context.startMs, this.requestClockUtc),
            };
            this.requestBrowserHop = context.hop;
            if (context.observations) {
              this.requestBrowserActivity = browserActivity(context.observations);
            }
          }
        } finally {
          if (this.detailsContextRead === read) {
            this.detailsContextRead = null;
          }
        }
      }
    } catch (error: unknown) {
      if (current()) {
        if (
          typeof error === "object" &&
          error !== null &&
          "category" in error &&
          error.category === "conflict"
        ) {
          this.requestCaptureError = "Browser request details unavailable. " + describeError(error);
          return;
        }
        this.requestCaptureError = "Capture source unavailable. " + describeError(error);
        const netlog = this.requestCaptureDetails.netlog;
        if (netlog?.originalEventsAvailable) {
          const active = activeElement(this.ownerDocument);
          const detailsHadFocus =
            active instanceof HTMLElement &&
            (this.timingDialog.contains(active) ||
              this.detailsEventBrowser?.shadowRoot?.contains(active));
          const focus = captureFocus(this);
          const presentation = this.detailsEventPresentation;
          this.requestCaptureDetails = {
            ...this.requestCaptureDetails,
            netlog: { ...netlog, originalEventsAvailable: false },
          };
          if (detailsHadFocus) {
            await this.$whenRendered();
            if (
              current() &&
              this.detailsEventPresentation === presentation &&
              (!active.isConnected || !active.getClientRects().length) &&
              focus()
            ) {
              const target = this.detailsRecordedEvents
                ? this.detailsEventBackButton
                : this.selectedDetailsTab();
              target?.focus({ preventScroll: true });
            }
          }
        }
      }
    } finally {
      if (current()) {
        this.requestCaptureBusy = false;
      }
    }
  }
  @observable openingCaptureWindow = false;

  async popOutCapture(): Promise<void> {
    if (this.openingCaptureWindow || !this.metadataTraceId) {
      return;
    }
    const traceId = this.metadataTraceId;
    const generation = this.metadataGeneration;
    const navigation = this.metadataNavigation;
    const intent = capturePresentationIntent(this);
    // The child receives a snapshot. Keep any newer work in the original dialog.
    const current = () =>
      this.metadataDialog.open &&
      generation === this.metadataGeneration &&
      navigation === this.metadataNavigation &&
      this.metadataTraceId === traceId &&
      intent.current();
    this.openingCaptureWindow = true;
    this.metadataError = "";
    try {
      await invoke("open_capture_window", {
        traceId,
        view: this.metadataDetails.netlog ? this.metadataEventBrowser.bookmark() : null,
      });
      if (current()) {
        this.metadataRequestOrigin = null;
        this.closeMetadata();
      }
    } catch (error: unknown) {
      if (current()) {
        this.metadataError = describeError(error);
      }
    } finally {
      intent.dispose();
      this.openingCaptureWindow = false;
    }
  }

  async followCaptureRequest(
    id: string,
    reveal: boolean,
    active: () => boolean,
    utc = false,
  ): Promise<void> {
    if (this.metadataDialog.open) {
      this.metadataRequestOrigin = null;
      this.closeMetadata();
    }
    if (this.timingDialog.open) {
      this.detailsReturnFocus = null;
      // This may be showing recorded events, where Escape only goes back one level.
      this.dismissRequestDetails();
    }
    const metadata = this.metadataGeneration;
    const timing = this.timingPresentation;
    const current = () =>
      active() && metadata === this.metadataGeneration && timing === this.timingPresentation;
    const intent = capturePresentationIntent(this);
    try {
      // Leave focus in place for Request until its dialog can take it. A newer
      // selection or workspace switch owns presentation after the await.
      const found = await this.revealSession(id, () => reveal && current(), current);
      if (found && !reveal && current() && intent.current() && this.selectedSessionId === id) {
        await this.showRequestDetails(
          id,
          "Loading request…",
          this.trafficTable,
          false,
          "timings",
          utc,
        );
      }
    } finally {
      intent.dispose();
    }
  }

  async showSelectedNetlog(): Promise<void> {
    const detail = this.selectedDetail;
    if (!detail?.traceId || !detail.originalId || this.metadataDialog.open) {
      return;
    }
    const opening = this.showTraceMetadata(detail.traceId);
    const generation = this.metadataGeneration;
    await opening;
    await this.$whenRendered();
    if (
      this.metadataDialog.open &&
      this.metadataTraceId === detail.traceId &&
      generation === this.metadataGeneration &&
      this.selectedDetail === detail &&
      this.metadataDetails.netlog?.originalEventsAvailable
    ) {
      await this.metadataEventBrowser.viewRequest(detail.originalId);
    }
  }

  restoreNetlog(): void {
    const bookmark = this.captureBookmark;
    if (!bookmark || !this.captureReturnAvailable || this.metadataDialog.open) {
      return;
    }
    this.captureReturnAvailable = false;
    this.captureBookmark = null;
    this.metadataReturnFocus = this.detailsButton;
    this.metadataDialog.showModal();
    this.metadataScroller.scrollTop = bookmark.top;
    if (bookmark.button.isConnected) {
      bookmark.button.focus({ preventScroll: true });
    } else {
      this.metadataScroller.focus({ preventScroll: true });
    }
  }

  async showTraceMetadata(id?: string): Promise<void> {
    if (this.metadataDialog.open) {
      return;
    }
    const active = (this.getRootNode() as ShadowRoot).activeElement;
    this.metadataReturnFocus =
      active instanceof HTMLElement
        ? this.filesMenu.contains(active)
          ? this.filesMenuButton
          : active
        : null;
    this.closePopover(this.filesMenu, this.filesMenuButton);
    this.metadataRequestOrigin = this.timingDialog.open
      ? {
          id: this.timingId,
          utc: this.requestClockUtc,
          url: this.detailsUrl,
          returnFocus: this.detailsReturnFocus,
        }
      : null;
    this.captureReturnAvailable = false;
    this.captureBookmark = null;
    this.metadataDetails = captureDetails();
    this.metadataTraceId = "";
    this.metadataPath = "";
    this.metadataOpen = true;
    this.metadataBusy = true;
    this.metadataError = "";
    this.metadataRequestedTraceId = id;
    const generation = ++this.metadataGeneration;
    this.metadataDialog.showModal();
    try {
      await this.refreshTraceMetadata().catch((error: unknown) => {
        if (!this.traceMetadataRows.length) {
          throw error;
        }
      });
      if (!this.isConnected || generation !== this.metadataGeneration) {
        return;
      }
      this.loadInitialTraceMetadata(id);
    } catch (error: unknown) {
      if (generation === this.metadataGeneration) {
        this.metadataError = "Capture details could not be loaded. " + describeError(error);
      }
    } finally {
      if (generation === this.metadataGeneration) {
        this.metadataBusy = false;
      }
    }
  }
  private recoverLateCaptureMetadata(trace: TraceMetadata): void {
    if (!this.traceMetadataRows.some((source) => source.id === trace.id)) {
      this.traceMetadataRows = [...this.traceMetadataRows, trace];
    }
    const requested = this.metadataRequestedTraceId;
    if (
      this.metadataDialog.open &&
      !this.metadataBusy &&
      !this.metadataTraceId &&
      (requested === undefined || requested === trace.id)
    ) {
      this.loadInitialTraceMetadata(requested);
    }
  }
  private invalidateTraceMetadataReads(): void {
    this.traceMetadataRevision = ++this.traceMetadataRequest;
  }
  private async refreshTraceMetadata(isCurrent: () => boolean = () => true): Promise<void> {
    const revision = ++this.traceMetadataRequest;
    const ownsResult = () =>
      this.isConnected && isCurrent() && revision > this.traceMetadataRevision;
    try {
      const rows = await invoke<TraceMetadata[]>("trace_metadata_list");
      if (ownsResult()) {
        this.traceMetadataRevision = revision;
        const clearedDuringImport = this.netlogsClearedDuringImport;
        if (clearedDuringImport) {
          for (const [id, change] of clearedDuringImport) {
            if (change === "events-suspended" && !rows.some((row) => row.id === id)) {
              // Clear reported a committed capture. Its late import reply cannot
              // restore the source after the inventory confirms its removal.
              clearedDuringImport.set(id, "removed");
            }
          }
        }
        this.traceMetadataRows = rows;
        if (this.metadataDialog?.open && this.metadataTraceId) {
          const trace = rows.find((row) => row.id === this.metadataTraceId);
          const availability = captureDetails(trace).netlog?.originalEventsAvailable;
          if (!trace || availability !== this.metadataDetails.netlog?.originalEventsAvailable) {
            void this.updateDisplayedTraceMetadata(
              trace?.id ?? this.metadataTraceOptions[0]?.id ?? "",
            );
          }
        }
      }
    } catch (error: unknown) {
      if (ownsResult()) {
        throw error;
      }
    }
  }
  private claimPendingTraceMetadata(): PendingTraceMetadata | undefined {
    if (this.metadataDialog.open && this.metadataBusy && !this.metadataTraceId) {
      // Transfer the pending dialog before its obsolete inventory can finish it.
      return { generation: ++this.metadataGeneration, traceId: this.metadataRequestedTraceId };
    }
    return undefined;
  }
  private async refreshTraceMetadataAfterRemoval(
    pending: PendingTraceMetadata | undefined,
  ): Promise<string> {
    let errorMessage = "";
    try {
      await this.refreshTraceMetadata();
    } catch (error: unknown) {
      errorMessage = "Capture details could not be refreshed. " + describeError(error);
    }
    if (
      pending &&
      this.isConnected &&
      pending.generation === this.metadataGeneration &&
      this.metadataDialog.open &&
      !this.metadataTraceId
    ) {
      const { traceId } = pending;
      this.metadataBusy = false;
      const hasCachedSource =
        traceId === undefined
          ? this.traceMetadataRows.length > 0
          : this.traceMetadataRows.some((trace) => trace.id === traceId);
      if (errorMessage && !hasCachedSource) {
        this.metadataError = errorMessage;
      } else {
        this.loadInitialTraceMetadata(traceId);
      }
    }
    return errorMessage;
  }
  private loadInitialTraceMetadata(id?: string): void {
    this.loadTraceMetadata(id ?? this.metadataTraceOptions[0]?.id ?? "");
  }
  private loadTraceMetadata(id: string): void {
    this.metadataNavigation++;
    this.metadataRequestBusy = false;
    this.metadataError = "";
    const trace = this.traceMetadataRows.find((trace) => trace.id === id);
    this.metadataTraceId = trace?.id ?? "";
    this.metadataDetails = captureDetails(trace);
    this.metadataPath = trace?.path ?? "";
  }
  private updateCaptureEventAvailability(traceIds: string[], available: boolean): void {
    if (!traceIds.length) {
      return;
    }
    const affected = new Set(traceIds);
    for (const id of affected) {
      const previous = this.netlogsClearedDuringImport?.get(id);
      if (previous === "events-suspended" || previous === "events-restored") {
        this.netlogsClearedDuringImport?.set(
          id,
          available ? "events-restored" : "events-suspended",
        );
      }
    }
    this.traceMetadataRows = this.traceMetadataRows.map((trace) =>
      affected.has(trace.id) ? withOriginalNetlogAvailability(trace, available) : trace,
    );
    const id = this.metadataTraceId;
    if (!this.metadataDialog.open || !id || !affected.has(id)) {
      return;
    }
    if (!available || this.metadataDetails.netlog?.originalEventsAvailable !== available) {
      void this.updateDisplayedTraceMetadata(id);
    }
  }
  private updateDisplayedTraceMetadata(id: string): Promise<void> {
    const active = activeElement(this.ownerDocument);
    const focus = captureFocus(this);
    this.loadTraceMetadata(id);
    return this.focusMetadataScrollerWhenHidden(active, focus);
  }
  private async focusMetadataScrollerWhenHidden(
    active: Element | null,
    focus: () => boolean,
  ): Promise<void> {
    const generation = this.metadataGeneration;
    const navigation = this.metadataNavigation;
    await this.$whenRendered();
    if (
      this.metadataDialog.open &&
      generation === this.metadataGeneration &&
      navigation === this.metadataNavigation &&
      active instanceof HTMLElement &&
      (!active.isConnected || !active.getClientRects().length) &&
      focus()
    ) {
      this.metadataScroller.focus({ preventScroll: true });
    }
  }
  changeMetadataTrace(event: Event): void {
    const id = (event.currentTarget as HTMLSelectElement).value;
    this.metadataRequestedTraceId = id;
    this.loadTraceMetadata(id);
  }
  showRequestCapture(): void {
    if (
      this.detailsFromCapture &&
      this.metadataDialog.open &&
      this.detailsSourceId === this.metadataTraceId
    ) {
      this.closeTimings();
    } else if (this.detailsSourceId && !this.metadataDialog.open) {
      void this.showTraceMetadata(this.detailsSourceId);
    }
  }
  async openNetlogRequest(event: CustomEvent<NetlogRequestLink>): Promise<void> {
    event.stopPropagation();
    const { traceId, originalId, button } = event.detail;
    if (!this.metadataDialog.open || traceId !== this.metadataTraceId) {
      return;
    }
    const generation = ++this.metadataNavigation;
    let intent = capturePresentationIntent(this);
    const current = () =>
      this.metadataDialog.open && generation === this.metadataNavigation && intent.current();
    this.metadataRequestBusy = true;
    this.metadataError = "";
    try {
      const id =
        event.detail.id ||
        (await invoke<string | null>("netlog_request_link", { traceId, originalId }));
      if (!current()) {
        return;
      }
      if (!id) {
        this.metadataError = "The related request is no longer retained in Traffic.";
        return;
      }
      if (event.detail.reveal) {
        this.metadataRequestOrigin = null;
        if (this.timingDialog.open) {
          this.detailsReturnFocus = null;
          this.closeTimings();
        }
        this.captureBookmark = { button, top: this.metadataScroller.scrollTop };
        this.captureReturnAvailable = true;
        this.metadataRequestBusy = false;
        this.metadataDialog.close();
        const stillCurrent = () =>
          this.captureReturnAvailable &&
          this.metadataNavigation === generation &&
          this.metadataTraceId === traceId;
        await this.revealSession(id, stillCurrent, stillCurrent);
        return;
      }
      // Reuse Request details if Capture details was itself opened from a request.
      // Closing the underlying dialog can relocate focus, so renew the intent there.
      if (this.timingDialog.open) {
        intent.dispose();
        this.detailsReturnFocus = null;
        this.closeTimings();
        button.focus({ preventScroll: true });
        intent = capturePresentationIntent(this);
      }
      await this.showRequestDetails(
        id,
        "Loading request…",
        button,
        true,
        "timings",
        event.detail.utc,
      );
    } catch (error: unknown) {
      if (current()) {
        this.metadataError = "Related request unavailable. " + describeError(error);
      }
    } finally {
      intent.dispose();
      if (generation === this.metadataNavigation) {
        this.metadataRequestBusy = false;
      }
    }
  }
  closeMetadata(event?: Event): void {
    event?.preventDefault();
    if (event && this.metadataEventBrowser?.summaryDrillDown) {
      void this.metadataEventBrowser.escapeDrillDown();
      return;
    }
    this.metadataDialog.close();
    this.metadataClosed();
  }
  metadataKeydown(event: KeyboardEvent): void {
    const source = event.composedPath()[0];
    if (
      !event.defaultPrevented &&
      event.key === "Escape" &&
      (this.metadataEventBrowser?.summaryDrillDown ||
        (source instanceof HTMLInputElement && source.type === "search"))
    ) {
      this.closeMetadata(event);
    }
  }
  metadataClosed(): void {
    if (this.metadataDialog.open || !this.metadataOpen || this.captureReturnAvailable) {
      return;
    }
    this.metadataOpen = false;
    this.metadataGeneration++;
    this.metadataRequestedTraceId = undefined;
    this.metadataNavigation++;
    this.metadataBusy = false;
    this.metadataRequestBusy = false;
    const origin = this.metadataRequestOrigin;
    this.metadataRequestOrigin = null;
    if (origin && !this.timingDialog.open) {
      this.metadataReturnFocus = null;
      void this.showRequestDetails(
        origin.id,
        origin.url,
        origin.returnFocus,
        false,
        "source",
        origin.utc,
      );
      return;
    }
    const focus =
      this.metadataReturnFocus?.isConnected && this.metadataReturnFocus.getClientRects().length
        ? this.metadataReturnFocus
        : this.filesMenuButton;
    focus.focus({ preventScroll: true });
    this.metadataReturnFocus = null;
  }
  pendingChanged(): void {
    this.renderSessionState();
    this.renderFollowState();
  }
  viewChanged(): void {
    this.scheduleTrafficClock();
    if (this.view === "traffic") {
      if (this.isConnected) {
        void this.classifications.connect();
      }
      this.scheduleViewport();
      if (this.timelineMode) {
        void this.refreshTimeline();
      }
    } else {
      if (this.viewMenu?.matches(":popover-open")) {
        this.viewMenu.hidePopover();
      }
      this.classifications.disconnect();
      this.pauseTimeline();
      if (this.extensionTableColumns.length) {
        this.viewportRowsDirty = true;
      }
      if (this.headerMenu?.matches(":popover-open")) {
        this.closeHeaderMenu(null);
      }
    }
  }
  preferencesChanged(): void {
    if (this.extensionSelection !== (this.preferences.extensionColumns ?? NO_EXTENSION_KEYS)) {
      this.classifications.invalidate();
      this.rebuildExtensionColumns();
    }
    this.rebuildHeaderColumns();
    this.listShare = this.preferences.listSplit + "%";
    this.requestShare =
      (this.inspectorExpanded ? this.expandedRequestSplit : this.preferences.requestSplit) + "%";
    this.dividerOrientation = this.preferences.layout === "stacked" ? "horizontal" : "vertical";
    this.rebuildColumns();
    this.scheduleViewport();
  }
  async selectedSessionIdChanged(): Promise<void> {
    this.updateSelectedPause();
    if (!this.selectedSessionId && this.inspectorExpanded) {
      await this.toggleInspector();
    }
  }
  private requestNumberDigits = 1;
  private rebuildColumns(): void {
    this.columns = displayColumns(
      this.preferences.columns.map((column) =>
        column.id === "request-number" && column.width === 72
          ? { ...column, width: Math.max(column.width, this.requestNumberDigits * 8 + 24) }
          : column,
      ),
    ).map((column) => ({
      ...column,
      sortDirection: this.sort.column === column.id ? this.sort.direction : "none",
      sortArrow:
        this.sort.column === column.id ? (this.sort.direction === "ascending" ? "↑" : "↓") : "",
    }));
    this.settingsColumns = this.preferences.columns.map((column) => ({
      ...column,
      label:
        column.id === "request-number"
          ? "Request order (#)"
          : columnDefinitions.find((definition) => definition.id === column.id)!.label,
    }));
    this.updateColumnMetrics();
    this.rebuildRows(this.sessions);
  }
  private updateColumnMetrics(): void {
    const extra = this.extensionTableColumns.length + this.headerTableColumns.length;
    this.trafficColumnCount = this.columns.length + extra;
    this.tableWidth =
      this.columns.reduce((sum, column) => sum + column.width, 0) +
      this.extensionTableColumns.reduce((sum, column) => sum + column.width, 0) +
      this.headerTableColumns.length * 180 +
      "px";
  }
  private rebuildRows(rows: SessionSummary[], reuseFrom?: number): void {
    this.sessions = rows.map((row, index) => {
      if (reuseFrom !== undefined) {
        const mounted = this.sessions[reuseFrom + index];
        if (mounted?.id === row.id) {
          return mounted;
        }
      }
      const loading = !this.rowCache.has(row.id),
        paused = this.pausedTraffic.has(row.id),
        extensionCells = this.extensionTableColumns.length
          ? this.classifications.cells(row.id)
          : NO_EXTENSION_CELLS,
        streamLabel =
          row.streamProtocol === "web-socket"
            ? "WebSocket"
            : row.streamProtocol === "sse"
              ? "SSE"
              : "";
      const streamAccessibleLabel =
        streamLabel +
        " · " +
        stateText(row.terminal) +
        " · " +
        cellText(row, "protocol") +
        "; stream details and filters";
      const activeStreamLabel =
        row.terminal === "active"
          ? row.streamProtocol === "web-socket"
            ? "WebSocket · Active"
            : row.streamProtocol === "sse"
              ? "SSE · Active"
              : ""
          : "";
      return {
        ...row,
        paused,
        headerDisplayCells: this.headerTableColumns.map(({ key, label }) => {
          const cell = row.headerCells?.find(({ column }) => headerColumnKey(column) === key);
          return {
            key,
            values: this.staleRows.has(row.id)
              ? (cell?.values.map(({ text }) => ({ text, repeated: false })) ?? [])
              : (cell?.values ?? []),
            limited: cell?.limited ?? false,
            empty: cell ? "—" : "…",
            title: cell?.values.length
              ? `${label}: ${cell.values.map(({ text }) => text).join(" · ")}`
              : label,
          };
        }),
        highlight: loading
          ? ""
          : rowHighlight(extensionCells, this.preferences.extensionHighlights),
        extensionDescription:
          loading || !extensionCells.length
            ? ""
            : extensionCells.map((cell) => cell.title).join(", "),
        extensionCells: loading
          ? extensionCells.map((cell) => ({ ...cell, title: "" }))
          : extensionCells,
        streamLabel,
        streamDisplay:
          streamLabel === "WebSocket" &&
          (this.preferences.columns.find((column) => column.id === "protocol")?.width ?? 210) < 145
            ? "WS"
            : streamLabel,
        streamAccessibleLabel,
        markerLabel: this.markerItems.some((m) => m.entryId === row.id) ? "Flagged" : "",
        activeStreamLabel,
        index: this.virtualList.indexes.get(row.id) ?? 0,
        rowIndex: (this.virtualList.indexes.get(row.id) ?? 0) + 2,
        rowSize: this.virtualList.size + "px",
        loading,
        tone: statusTone(row),
        selectionState: this.trafficSelection.ids.has(row.id) ? "true" : "false",
        rowLabel: loading
          ? "Loading traffic entry"
          : (streamLabel ? streamLabel + " · " + stateText(row.terminal) + ": " : "") +
            (paused ? "Paused: " : "") +
            (row.topLevelNavigation ? "Top-level navigation: " : "") +
            row.method +
            " " +
            row.host +
            row.path,
        cells: this.columns.map((column, index) => ({
          id: column.id,
          showPaused: index === 0 && paused,
          text: column.id === "status" && row.status === 304 ? "304" : cellText(row, column.id),
          title: loading
            ? ""
            : column.id === "duration" && streamLabel
              ? lifetimeDescription(row.streamLifetime)
              : cellText(row, column.id) +
                (column.id === "protocol" && streamLabel
                  ? " · " + streamLabel + " · " + stateText(row.terminal)
                  : ""),
          pinned: column.pinned,
          numeric: column.numeric,
          offsetCss: column.offsetCss,
          tone: column.id === "status" ? statusTone(row) : "",
        })),
      };
    });
    this.updateExtensionRetry();
    this.updateSelectionLabels();
  }
  private updateSelectionLabels(): void {
    this.selectedTrafficCount = this.trafficSelection.ids.size;
    this.trafficSelectionText = `${this.selectedTrafficCount.toLocaleString()} selected`;
    this.trafficCreateLabel = `Create ${this.selectedTrafficCount} saved response${this.selectedTrafficCount === 1 ? "" : "s"}…`;
    this.activeRowId = this.sessions.some((row) => row.id === this.trafficSelection.focused)
      ? "session-" + this.trafficSelection.focused
      : "";
  }
  private async queryTrafficView(
    query: Partial<TrafficQuery> & { focusId?: string },
    current: () => boolean,
  ): Promise<TrafficView> {
    const view = await invoke<TrafficView>("query_traffic_view", { query });
    try {
      // Each response fits the WebView even when the complete order cannot
      // fit in a single JSON string. All pages use the same frozen ordering.
      while (view.ids.length < view.page.totalMatched) {
        if (!current()) {
          throw new Error("Traffic query superseded.");
        }
        const ids = await invoke<string[]>("traffic_view_ids", {
          viewId: view.id,
          offset: view.ids.length,
        });
        if (!current()) {
          throw new Error("Traffic query superseded.");
        }
        if (!ids.length || ids.length > view.page.totalMatched - view.ids.length) {
          throw new Error("Traffic ordering could not be loaded.");
        }
        for (const id of ids) {
          view.ids.push(id);
        }
      }
      return view;
    } catch (error) {
      this.releaseView(view);
      throw error;
    }
  }
  private releaseView(view: TrafficView | null): void {
    if (view) {
      void invoke("release_traffic_view", { viewId: view.id }).catch(() => {});
    }
  }
  private cacheRows(rows: SessionSummary[]): void {
    this.viewportRowsDirty = true;
    if (this.extensionTableColumns.length) {
      this.classifications.invalidate(rows.map((row) => row.id));
    }
    const digits = Math.max(
      this.requestNumberDigits,
      ...rows.map((row) => row.requestNumber?.length ?? 1),
    );
    if (digits > this.requestNumberDigits) {
      this.requestNumberDigits = digits;
      this.rebuildColumns();
    }
    for (const row of rows) {
      const previous = this.rowCache.get(row.id);
      if (previous && BigInt(row.sequence) < BigInt(previous.sequence)) {
        continue;
      }
      this.rowCache.delete(row.id);
      this.rowCache.set(row.id, row);
      this.staleRows.delete(row.id);
    }
    // Only metadata near the viewport is retained by the renderer. Selection keeps IDs.
    // Loading another page must not evict the summaries currently on screen.
    if (this.rowCache.size > 1024) {
      for (const row of this.sessions) {
        const cached = this.rowCache.get(row.id);
        if (cached) {
          this.rowCache.delete(row.id);
          this.rowCache.set(row.id, cached);
        }
      }
    }
    while (this.rowCache.size > 1024) {
      const first = this.rowCache.keys().next().value;
      if (first === undefined) {
        break;
      }
      this.rowCache.delete(first);
      this.staleRows.delete(first);
    }
  }
  private rowNeedsRefresh(id: string): boolean {
    return !this.rowCache.has(id) || this.staleRows.has(id);
  }
  private get listHeight(): number {
    return Math.max(
      1,
      this.sessionScroller.clientHeight -
        (this.trafficTable.tHead?.getBoundingClientRect().height ?? 35),
    );
  }
  private get listOffset(): number {
    return this.virtualList.scrollRange.contentOffset(this.sessionScroller.scrollTop);
  }
  private set listOffset(offset: number) {
    this.sessionScroller.scrollTop = this.virtualList.scrollRange.scrollOffset(offset);
  }
  private updateSpacers(): void {
    const { top, bottom } = this.virtualList.scrollRange.spacers(
      this.virtualList.offset(this.viewportStart),
      this.virtualList.offset(this.viewportEnd),
      this.sessionScroller.scrollTop,
    );
    this.topSpace = top + "px";
    this.bottomSpace = bottom + "px";
  }
  private scheduleViewport(): void {
    if (this.view !== "traffic" || !this.sessionScroller || this.renderFrame !== undefined) {
      return;
    }
    this.renderFrame = requestAnimationFrame(async () => {
      this.renderFrame = undefined;
      if (this.isConnected) {
        await this.renderViewport();
      }
    });
  }
  private viewportRevision = 0;
  private viewportRowsDirty = true;
  private observedRows: Row[] | undefined;
  private async renderViewport(): Promise<void> {
    if (this.view !== "traffic" || !this.sessionScroller?.clientHeight) {
      return;
    }
    const revision = ++this.viewportRevision,
      rowsRevision = this.rowRevision;
    const current = () =>
      this.isConnected &&
      this.view === "traffic" &&
      revision === this.viewportRevision &&
      rowsRevision === this.rowRevision;
    this.pauseFollowingForScroll();
    const rootFont = parseFloat(getComputedStyle(document.documentElement).fontSize) || 16;
    const estimate = rootFont * (this.preferences.compactRows ? 2.05 : 2.6);
    if (estimate !== this.rowEstimate) {
      const anchor = this.virtualList.anchor(this.listOffset);
      this.rowEstimate = estimate;
      if (this.virtualList.uniformSize(estimate)) {
        this.viewportRowsDirty = true;
      }
      this.updateSpacers();
      const scrollTop = this.sessionScroller.scrollTop;
      await this.$whenRendered();
      if (!current()) {
        return;
      }
      const restored = this.virtualList.restore(anchor);
      if (restored !== null && this.sessionScroller.scrollTop === scrollTop) {
        this.listOffset = restored;
      }
    }
    this.scrollToLatest();
    const offset = this.listOffset,
      height = this.listHeight,
      buffered = this.virtualList.range(offset, height, ROW_OVERSCAN / 2);
    // Keep the mounted window until scrolling uses half of its overscan.
    const range =
      !this.viewportRowsDirty &&
      buffered.start >= this.viewportStart &&
      buffered.end <= this.viewportEnd
        ? { start: this.viewportStart, end: this.viewportEnd }
        : this.virtualList.range(offset, height, ROW_OVERSCAN);
    const root = this.getRootNode() as ShadowRoot,
      active = root.activeElement;
    if (active instanceof HTMLElement && active.closest("tr[data-session-id]")) {
      const index = this.virtualList.indexes.get(
        active.closest<HTMLElement>("tr[data-session-id]")!.dataset.sessionId ?? "",
      );
      if (index === undefined || index < range.start || index >= range.end) {
        await this.focusTraffic();
        if (!current()) {
          return;
        }
      }
    }
    const ids = this.virtualList.ids.slice(range.start, range.end);
    if (
      this.viewportRowsDirty ||
      this.viewportStart !== range.start ||
      this.viewportEnd !== range.end
    ) {
      // Only a scroll or resize can reuse the overlap. Fresh data, ordering
      // and row height changes invalidate even rows with the same ID.
      const reuseFrom = this.viewportRowsDirty ? undefined : range.start - this.viewportStart;
      this.viewportRowsDirty = false;
      this.viewportStart = range.start;
      this.viewportEnd = range.end;
      this.rebuildRows(
        ids.map(
          (id) =>
            this.rowCache.get(id) ??
            ({
              id,
              caller: { kind: "local-unknown", processName: null, processId: null },
              method: "…",
              host: "",
              path: "",
              url: "",
              startedAt: 0,
              contentType: null,
              topLevelNavigation: false,
              fetchDestination: null,
              protocol: "",
              status: null,
              durationMs: null,
              requestBytes: 0,
              responseBytes: 0,
              terminal: "active",
              loss: false,
              capturing: false,
              autoResponse: null,
            } as SessionSummary),
        ),
        reuseFrom,
      );
    }
    // The same mounted rows can move within a compressed scroll track.
    this.updateSpacers();
    await this.$whenRendered();
    if (!current()) {
      return;
    }
    this.scrollToLatest();
    if (this.extensionTableColumns.length) {
      this.classifications.schedule(ids);
    }
    if (this.observedRows !== this.sessions) {
      this.observedRows = this.sessions;
      this.rowObserver?.disconnect();
      for (const id of ids) {
        const element = root.getElementById("session-" + id);
        if (element) {
          this.rowObserver?.observe(element);
        }
      }
    }
    for (let offset = Math.floor(range.start / 100) * 100; offset < range.end; offset += 100) {
      if (this.virtualList.ids.slice(offset, offset + 100).some((id) => this.rowNeedsRefresh(id))) {
        void this.loadWindow(offset).catch((error) => {
          this.queryError = "Traffic rows could not be loaded: " + describeError(error);
          this.renderSessionState();
        });
      }
    }
  }
  private async loadWindow(offset: number, force = false): Promise<void> {
    const view = this.trafficView;
    if (!view) {
      return;
    }
    const revision = this.rowRevision,
      key = view.id + ":" + revision + ":" + offset;
    const pending = this.rowRequests.get(key);
    if (pending) {
      return pending;
    }
    if (!force && !view.ids.slice(offset, offset + 100).some((id) => this.rowNeedsRefresh(id))) {
      return;
    }
    const request = invoke<SessionSummary[]>("traffic_view_rows", {
      viewId: view.id,
      offset,
      limit: 100,
    })
      .then((rows) => {
        if (!this.isConnected || this.trafficView !== view || this.rowRevision !== revision) {
          return;
        }
        this.cacheRows(rows);
        this.scheduleViewport();
        if (rows.length < Math.min(100, view.ids.length - offset)) {
          this.scheduleLiveRefresh();
        }
      })
      .catch((error: unknown) => {
        if (this.isConnected && this.trafficView === view && this.rowRevision === revision) {
          throw error;
        }
      })
      .finally(() => {
        this.rowRequests.delete(key);
      });
    this.rowRequests.set(key, request);
    return request;
  }
  private async applyView(view: TrafficView, resetScroll = false, listRequest = 0): Promise<void> {
    const scrollTop = this.sessionScroller.scrollTop,
      navigation = this.scrollGeneration;
    const anchor = resetScroll ? null : this.virtualList.anchor(this.listOffset);
    this.releaseView(this.trafficView);
    this.trafficView = view;
    this.appliedListRequest = listRequest;
    this.rowRevision++;
    this.virtualList.reset(view.ids);
    if (!this.showingTimeline()) {
      this.discardEvictedTimeline();
    }
    for (const id of this.rowCache.keys()) {
      if (!this.virtualList.indexes.has(id)) {
        this.rowCache.delete(id);
      }
    }
    // A new projection invalidates freshness, not the evidence already on screen.
    // Keep retained summaries visible until this view's row reads replace them.
    this.staleRows = new Set(this.rowCache.keys());
    this.cacheRows(view.page.sessions);
    this.totalMatched = view.ids.length;
    this.retainedTrafficCount = view.page.retainedCount;
    this.rowCount = Math.max(2, view.ids.length + 1);
    for (const id of this.trafficSelection.ids) {
      if (!this.virtualList.indexes.has(id)) {
        this.trafficSelection.ids.delete(id);
      }
    }
    if (
      this.trafficSelection.focused &&
      !this.virtualList.indexes.has(this.trafficSelection.focused)
    ) {
      this.trafficSelection.focused = null;
    }
    if (
      this.trafficSelection.anchor &&
      !this.virtualList.indexes.has(this.trafficSelection.anchor)
    ) {
      this.trafficSelection.anchor = null;
    }
    // A large Clear can omit removed IDs. Pruning the new view updates the
    // selection even when Timeline is visible and the table won't render.
    if (this.selectedTrafficCount !== this.trafficSelection.ids.size) {
      this.updateSelectionLabels();
    }
    this.viewportStart = Math.min(this.viewportStart, view.ids.length);
    this.viewportEnd = Math.min(this.viewportEnd, view.ids.length);
    this.updateSpacers();
    const revision = this.rowRevision;
    await this.$whenRendered();
    if (!this.isConnected || this.trafficView !== view || revision !== this.rowRevision) {
      return;
    }
    if (this.sessionScroller.scrollTop === scrollTop && navigation === this.scrollGeneration) {
      this.listOffset = resetScroll ? 0 : (this.virtualList.restore(anchor) ?? 0);
    }
    this.scrollToLatest();
    await this.renderViewport();
  }
  private async prepareArrivals(view: TrafficView): Promise<boolean> {
    if (!this.sessionScroller.clientHeight || this.view !== "traffic" || this.timelineMode) {
      return true;
    }
    const anchor = this.virtualList.anchor(this.listOffset),
      visible = Math.ceil(this.sessionScroller.clientHeight / this.virtualList.size) + 20,
      index = this.followLatest
        ? Math.max(0, view.ids.length - visible)
        : Math.max(0, anchor ? view.ids.indexOf(anchor.id) : 0),
      supplied = new Set(view.page.sessions.map((row) => row.id)),
      needed = new Set<string>(),
      offsets = new Set<number>();
    for (let i = Math.max(0, index - 10); i < Math.min(view.ids.length, index + visible); i++) {
      const id = view.ids[i]!;
      if (!this.virtualList.indexes.has(id) && !this.rowCache.has(id) && !supplied.has(id)) {
        needed.add(id);
        offsets.add(Math.floor(i / 100) * 100);
      }
    }
    if (!offsets.size) {
      return true;
    }
    const rows = (
      await Promise.all(
        [...offsets].map((offset) =>
          invoke<SessionSummary[]>("traffic_view_rows", { viewId: view.id, offset, limit: 100 }),
        ),
      )
    ).flat();
    for (const row of rows) {
      needed.delete(row.id);
    }
    if (needed.size) {
      return false;
    }
    view.page.sessions.push(...rows);
    return true;
  }
  private scrollToLatest(): void {
    if (
      this.followLatest &&
      !this.inspectorExpanded &&
      !this.timelineMode &&
      this.view === "traffic"
    ) {
      this.sessionScroller.scrollTop = this.sessionScroller.scrollHeight;
      this.latestScrollTop = this.sessionScroller.scrollTop;
    }
  }
  private async revealCurrent(
    id: string,
    focus = false,
    current: () => boolean = () => true,
  ): Promise<SessionSummary | null> {
    const generation = ++this.scrollGeneration;
    while (this.isConnected && generation === this.scrollGeneration && current()) {
      const index = this.virtualList.indexes.get(id),
        view = this.trafficView,
        revision = this.rowRevision;
      if (index === undefined || !view) {
        return null;
      }
      const top = this.virtualList.offset(index);
      this.sessionScroller.scrollTop = this.virtualList.scrollRange.reveal(
        top,
        top + this.virtualList.size,
        this.sessionScroller.scrollTop,
        this.listHeight,
      );
      await this.renderViewport();
      if (this.rowNeedsRefresh(id)) {
        await this.loadWindow(Math.floor(index / 100) * 100);
      }
      if (generation !== this.scrollGeneration || !this.isConnected || !current()) {
        return null;
      }
      // A live refresh can replace the ordering or invalidate an in-flight row read.
      // Retry this ID in the new view without superseding a newer navigation request.
      if (view !== this.trafficView || revision !== this.rowRevision) {
        continue;
      }
      const row = this.rowCache.get(id);
      if (!row || this.staleRows.has(id)) {
        await this.refreshSessions(undefined, true);
        if (view === this.trafficView && revision === this.rowRevision) {
          return null;
        }
        continue;
      }
      await this.renderViewport();
      if (generation !== this.scrollGeneration || !this.isConnected || !current()) {
        return null;
      }
      if (view !== this.trafficView || revision !== this.rowRevision) {
        continue;
      }
      const element = (this.getRootNode() as ShadowRoot).getElementById("session-" + id);
      element?.scrollIntoView({ block: "nearest", inline: "nearest", behavior: "instant" });
      if (focus && !this.matchDialog.open) {
        element?.focus({ preventScroll: true });
      }
      return row;
    }
    return null;
  }
  private measurePinnedColumns(): void {
    if (this.view !== "traffic" || !this.sessionScroller?.clientHeight || !this.columns.length) {
      return;
    }
    const root = this.getRootNode() as ShadowRoot;
    // Bounds include CSS zoom. Sticky offsets are in unscaled CSS pixels.
    const zoom = this.trafficTable.currentCSSZoom || 1;
    let offset = 0;
    let changed = false;
    const columns = this.columns.map((column) => {
      if (!column.pinned) {
        return column;
      }
      const heading = root.getElementById("header-" + column.id);
      const offsetCss = Math.round(offset) + "px";
      offset += heading ? heading.getBoundingClientRect().width / zoom : column.width;
      if (offsetCss === column.offsetCss) {
        return column;
      }
      changed = true;
      return { ...column, offsetCss };
    });
    if (changed) {
      this.columns = columns;
      this.rebuildRows(this.sessions);
    }
  }
  private patchPreferences(patch: Partial<WorkspacePreferences>, committed = true): void {
    this.preferences = { ...this.preferences, ...patch };
    this.$emit("workspace-change", { patch, committed });
  }
  resizeList(event: CustomEvent<{ value: number; committed: boolean }>): void {
    this.patchPreferences({ listSplit: event.detail.value }, event.detail.committed);
  }
  resizeRequest(event: CustomEvent<{ value: number; committed: boolean }>): void {
    if (this.inspectorExpanded) {
      this.expandedRequestSplit = event.detail.value;
      this.requestShare = event.detail.value + "%";
    } else {
      this.patchPreferences({ requestSplit: event.detail.value }, event.detail.committed);
    }
  }
  resizeMessage(event: CustomEvent<{ side: string; value: number; committed: boolean }>): void {
    this.patchPreferences(
      event.detail.side === "request"
        ? { requestBodySplit: event.detail.value }
        : { responseBodySplit: event.detail.value },
      event.detail.committed,
    );
  }
  setLayout(event: Event): void {
    this.patchPreferences({
      layout: (event.currentTarget as HTMLSelectElement).value as WorkspacePreferences["layout"],
    });
  }
  setCompact(event: Event): void {
    this.patchPreferences({ compactRows: (event.currentTarget as HTMLInputElement).checked });
  }
  setVisible(id: ColumnId, event: Event): void {
    const visible = (event.currentTarget as HTMLInputElement).checked;
    if (!visible && this.preferences.columns.filter((column) => column.visible).length === 1) {
      (event.currentTarget as HTMLInputElement).checked = true;
      return;
    }
    this.patchPreferences({
      columns: this.preferences.columns.map((column) =>
        column.id === id ? { ...column, visible } : column,
      ),
    });
  }
  resetLayout(): void {
    this.$emit("reset-workspace");
  }
  resetColumns(): void {
    this.classifications.invalidate();
    this.patchPreferences({
      columns: defaultWorkspace().columns,
      extensionColumns: [],
      extensionHighlights: [],
      headerColumns: [],
      wrapCells: false,
      compactRows: true,
    });
  }
  async openColumnMenu(id: ColumnId, event: MouseEvent): Promise<void> {
    const eventTarget = event?.currentTarget;
    if (performance.now() < this.suppressMenuUntil) {
      event.preventDefault();
      return;
    }
    this.menuColumn = columnDefinitions.find((column) => column.id === id)!;
    const bounds = (eventTarget as HTMLElement).getBoundingClientRect();
    this.menuX = Math.max(12, Math.min(window.innerWidth - 300, bounds.left)) + "px";
    this.menuY = Math.min(window.innerHeight - 280, bounds.bottom + 5) + "px";
    this.ascendingLabel =
      id === "started-at"
        ? "Oldest first"
        : id === "duration"
          ? "Shortest first"
          : id.includes("bytes")
            ? "Smallest first"
            : this.menuColumn.numeric
              ? "Lowest first"
              : "Sort A–Z";
    this.descendingLabel =
      id === "started-at"
        ? "Newest first"
        : id === "duration"
          ? "Longest first"
          : id.includes("bytes")
            ? "Largest first"
            : this.menuColumn.numeric
              ? "Highest first"
              : "Sort Z–A";
    this.pinLabel = this.preferences.columns.find((column) => column.id === id)!.pinned
      ? "Unpin column"
      : "Pin column";
    await this.$whenRendered();
  }
  private closeMenu(): void {
    if (this.columnMenu.matches(":popover-open")) {
      this.columnMenu.hidePopover();
    }
  }
  async applySort(
    direction: TrafficSort["direction"],
    column: ColumnId = this.menuColumn.id,
  ): Promise<void> {
    this.sort = { column, direction };
    this.sortLabel =
      columnDefinitions.find((item) => item.id === column)!.label +
      " · " +
      (direction === "ascending" ? "ascending" : "descending");
    this.followLatest = false;
    this.queryRevision++;
    this.rebuildColumns();
    this.closeMenu();
    await this.refreshSessions(undefined, true);
  }
  async clearSort(): Promise<void> {
    this.menuColumn = columnDefinitions.find((column) => column.id === "request-number")!;
    await this.applySort("ascending", "request-number");
    this.sortLabel = "Request order";
  }
  pinColumn(): void {
    const id = this.menuColumn.id;
    this.patchPreferences({
      columns: this.preferences.columns.map((column) =>
        column.id === id ? { ...column, pinned: !column.pinned } : column,
      ),
    });
    this.closeMenu();
  }
  hideColumn(): void {
    const id = this.menuColumn.id;
    if (this.preferences.columns.filter((column) => column.visible).length > 1) {
      this.patchPreferences({
        columns: this.preferences.columns.map((column) =>
          column.id === id ? { ...column, visible: false } : column,
        ),
      });
    }
    this.closeMenu();
  }
  moveColumn(delta: number): void {
    const visible = this.columns;
    const from = visible.findIndex((column) => column.id === this.menuColumn.id);
    const target = visible[from + delta];
    if (target) {
      this.reorderColumn(this.menuColumn.id, target.id);
    }
    this.closeMenu();
  }
  private reorderColumn(source: ColumnId, target: ColumnId): void {
    if (source === target) {
      return;
    }
    const preferences = this.preferences.columns;
    const columns = [
      ...preferences.filter((column) => column.visible && column.pinned),
      ...preferences.filter((column) => column.visible && !column.pinned),
      ...preferences.filter((column) => !column.visible),
    ];
    const from = columns.findIndex((column) => column.id === source);
    const to = columns.findIndex((column) => column.id === target);
    const pinned = columns[to]!.pinned;
    const [moved] = columns.splice(from, 1);
    if (moved) {
      columns.splice(to, 0, { ...moved, pinned });
    }
    this.patchPreferences({ columns });
  }
  async clearFilterValidity(): Promise<void> {
    this.filterInput.setCustomValidity("");
    this.pickerEntryError = "";
    await this.rememberPickerDraft();
  }
  private async validatePickerComparison(): Promise<boolean> {
    if (!this.filterInput.value.trim()) {
      return true;
    }
    this.pickerEntryError =
      "Choose Add requirement to include this comparison, or clear its value.";
    this.pickerRequirementsOpen = true;
    this.pickerRequirementsTouched = true;
    const focus = captureFocus(this),
      current = captureRenderScope(this, () => [
        this.pickerSession,
        this.pickerEntryError,
        this.filterInput.value,
      ]);
    this.filterInput.setCustomValidity(this.pickerEntryError);
    await this.$whenRendered();
    if (current() && focus()) {
      this.filterInput.reportValidity();
    }
    return false;
  }
  private editablePickerDrafts(): Map<TrafficDimension, PickerDraft> {
    const drafts = structuredClone(this.pickerDrafts);
    drafts.set(this.pickerDimension, this.currentPickerDraft());
    return drafts;
  }
  private async revealPickerDraft(dimension: TrafficDimension): Promise<boolean> {
    if (dimension !== this.pickerDimension) {
      const previous = this.pickerSession;
      await this.rememberPickerDraft();
      if (previous !== this.pickerSession || !this.pickerOpen) {
        return false;
      }
      const reset = this.resetPicker(dimension),
        session = this.pickerSession;
      await reset;
      if (session !== this.pickerSession || !this.pickerOpen) {
        return false;
      }
      void this.loadFavorites();
      void this.loadFacets();
    }
    return this.isConnected && this.pickerOpen && this.pickerDimension === dimension;
  }
  private async validatePickerDrafts(drafts: Map<TrafficDimension, PickerDraft>): Promise<boolean> {
    for (const [dimension, draft] of drafts) {
      if (draft.input.trim()) {
        if (!(await this.revealPickerDraft(dimension))) {
          return false;
        }
        return await this.validatePickerComparison();
      }
      try {
        const saved = this.draftSavedValues(dimension, draft, true);
        if (draft.values.length + saved.length > 128) {
          throw new Error(
            "Choose at most 128 saved and picked values per field; shorten the list.",
          );
        }
      } catch (error) {
        if (!(await this.revealPickerDraft(dimension)) || this.pickerPaste !== draft.paste) {
          return false;
        }
        this.pickerSettingsOpen = true;
        this.pickerAuthoringOpen = true;
        this.pickerEntryError = describeError(error);
        const focus = captureFocus(this),
          current = captureRenderScope(this, () => [
            this.pickerSession,
            this.pickerOpen,
            this.pickerPaste,
            this.pickerEntryError,
          ]);
        await this.$whenRendered();
        if (current() && focus()) {
          this.filterPaste?.focus();
        }
        return false;
      }
      try {
        this.draftConstraints(dimension, draft, true);
      } catch (error) {
        if (
          !(await this.revealPickerDraft(dimension)) ||
          this.filterFrom.value !== draft.from ||
          this.filterTo.value !== draft.to
        ) {
          return false;
        }
        this.filterFrom.setCustomValidity(describeError(error));
        this.filterFrom.reportValidity();
        return false;
      }
    }
    const error = this.pickerLimitsError(this.queryWithPickerDrafts(drafts));
    if (error) {
      this.pickerEntryError = error;
      return false;
    }
    return true;
  }
  private pickerLimitsError(query: TrafficQuery): string {
    const groups = [...query.filterGroups, ...query.extensionFilters];
    if (
      groups.some(
        (group) =>
          group.values.length + ("savedValues" in group ? (group.savedValues?.length ?? 0) : 0) >
          128,
      )
    ) {
      return "Choose at most 128 saved and picked values per field; shorten the list.";
    }
    if (
      groups.length > 32 ||
      groups.reduce(
        (count, group) =>
          count +
          group.values.length +
          ("savedValues" in group ? (group.savedValues?.length ?? 0) : 0),
        0,
      ) > 1024
    ) {
      return "Choose at most 32 fields and 1024 alternatives across fields.";
    }
    if (query.filters.length > 14) {
      return "Use at most 14 additional requirements across fields.";
    }
    return "";
  }
  private pickerDraftsFingerprint(drafts: Map<TrafficDimension, PickerDraft>): string {
    return JSON.stringify(
      [...drafts].map(([dimension, draft]) => [
        dimension,
        draft.values,
        draft.savedValues,
        this.draftConstraints(dimension, draft, true),
        draft.mode,
        draft.paste,
        draft.input,
        draft.operator,
        draft.from,
        draft.to,
        draft.rangeUnit,
        draft.rangeEnabled,
      ]),
    );
  }
  private pickerApplyOperation = 0;
  async applyFilter(event: Event): Promise<void> {
    event.preventDefault();
    const session = this.pickerSession;
    if (!this.isCurrentPicker(session) || this.pickerSaving) {
      return;
    }
    const operation = ++this.pickerApplyOperation;
    this.pickerSaving = true;
    try {
      await this.rememberPickerDraft();
      if (!this.isCurrentPicker(session) || operation !== this.pickerApplyOperation) {
        return;
      }
      const drafts = this.editablePickerDrafts();
      if (!(await this.validatePickerDrafts(drafts))) {
        return;
      }
      if (!this.isCurrentPicker(session) || operation !== this.pickerApplyOperation) {
        return;
      }
      const fingerprint = this.pickerDraftsFingerprint(drafts),
        revision = this.queryRevision;
      const query = this.queryWithPickerDrafts(drafts);
      const entries = [...drafts].flatMap(([dimension, draft]) =>
        parseFilterValues(dimension, draft.paste).map((value) => ({
          dimension,
          value,
          condition: null,
        })),
      );
      if (entries.length && !(await this.changeFavorites({ action: "add", entries }))) {
        return;
      }
      if (!this.isCurrentPicker(session)) {
        return;
      }
      await this.rememberPickerDraft();
      const current = this.editablePickerDrafts();
      if (!(await this.validatePickerDrafts(current))) {
        return;
      }
      if (
        revision !== this.queryRevision ||
        fingerprint !== this.pickerDraftsFingerprint(current)
      ) {
        this.pickerFavoriteStatus = entries.length
          ? "Favorites saved. The draft changed; choose Apply again."
          : "The draft changed; choose Apply again.";
        return;
      }
      this.filters = query.filters.map((filter) => ({ ...filter, label: "" }));
      this.filterGroups = [
        ...query.filterGroups.map((group) => ({
          dimension: group.dimension,
          values: group.values,
          ...(group.savedValues?.length || (group.selectionMode !== "either" && group.selectionMode)
            ? { savedValues: group.savedValues ?? [], selectionMode: group.selectionMode }
            : {}),
        })),
        ...query.extensionFilters.map((filter) => ({
          dimension: ("extension:" + filter.column) as TrafficDimension,
          values: filter.values,
        })),
      ];
      this.fetchDestinations = query.fetchDestinations;
      this.queryRevision++;
      this.pickerSavedValues = this.draftSavedValues(
        this.pickerDimension,
        this.currentPickerDraft(),
      );
      this.pickerPaste = "";
      if (this.filterPaste) {
        this.filterPaste.value = "";
      }
      this.filterInput.value = "";
      this.pickerAppliedKey = this.pickerDraftKey();
      this.pickerDrafts.clear();
      this.pickerSaving = false;
      await this.closePicker();
      await this.refreshSessions(undefined, true);
      if (entries.length && this.queryError) {
        this.diagnostic = "Favorites saved. " + this.queryError;
      }
    } finally {
      if (operation === this.pickerApplyOperation) {
        this.pickerSaving = false;
      }
    }
  }
  async removeFilter(column: ColumnId, operator: string): Promise<void> {
    this.filters = this.filters.filter(
      (filter) => filter.column !== column || filter.operator !== operator,
    );
    this.queryRevision++;
    await this.refreshSessions(undefined, true);
  }
  filtersChanged(): void {
    this.refreshChips();
  }
  fetchDestinationsChanged(): void {
    this.fetchDestinationOptions = this.fetchDestinationOptions.map((option) => ({
      ...option,
      selected: this.fetchDestinations.includes(option.value),
    }));
    const selected = this.fetchDestinationOptions.filter((option) => option.selected);
    this.fetchDestinationSummary =
      selected.length > 2
        ? selected.length + " selected"
        : selected.map((option) => option.label).join(", ") || "All destinations";
    this.refreshChips();
  }
  async setFetchDestination(value: string, event: Event): Promise<void> {
    const eventTarget = event?.currentTarget;
    this.fetchDestinations = (eventTarget as HTMLInputElement).checked
      ? [...new Set([...this.fetchDestinations, value])]
      : this.fetchDestinations.filter((destination) => destination !== value);
    this.queryRevision++;
    await this.refreshSessions(undefined, true);
  }
  async clearFetchDestinations(): Promise<void> {
    await this.removeFilterDimension("fetch-destination");
  }
  async clearFilters(): Promise<void> {
    if (this.pickerOpen) {
      await this.closePicker();
    }
    this.pickerDrafts.clear();
    this.pickerDirty = false;
    this.filterDraftPending = false;
    this.filters = [];
    this.filterGroups = [];
    this.fetchDestinations = [];
    this.setHeaderSearch(null);
    this.queryRevision++;
    await this.refreshSessions(undefined, true);
  }
  searchChanged(event: Event): void {
    this.searchText = (event.currentTarget as HTMLInputElement).value;
    if (this.trafficSearchKind !== "filter") {
      return;
    }
    this.liveFilter = this.searchText;
    this.queryRevision++;
    window.clearTimeout(this.searchTimer);
    this.searchTimer = window.setTimeout(() => void this.refreshSessions(undefined, true), 120);
  }
  async changeTrafficSearchKind(event: Event): Promise<void> {
    const eventTarget = event?.currentTarget;
    await this.setTrafficSearchKind((eventTarget as HTMLSelectElement).value);
  }
  async focusSearch(contents = false): Promise<void> {
    for (const menu of this.querySelectorAll<HTMLElement>(":popover-open")) {
      menu.hidePopover();
    }
    if (this.inspectorExpanded) {
      await this.toggleInspector();
    }
    this.searchInput.focus();
    this.searchInput.select();
    if (contents && this.trafficSearchKind !== "contents") {
      await this.setTrafficSearchKind("contents");
    }
  }
  private async setTrafficSearchKind(kind: string): Promise<void> {
    const text = this.searchInput.value,
      focus = this.trackNavigationFocus();
    try {
      await this.clearContentSearch(false);
      this.trafficSearchKind = kind;
      this.searchPlaceholder =
        this.trafficSearchKind === "filter"
          ? "Filter URLs and processes"
          : "Search headers and bodies";
      this.searchText = text;
      this.searchInput.value = text;
      this.liveFilter = this.trafficSearchKind === "filter" ? text : "";
      if (focus.unchanged() && this.view === "traffic") {
        this.searchInput.focus();
        this.searchInput.select();
      }
      this.queryRevision++;
      await this.refreshSessions(undefined, true);
    } finally {
      focus.dispose();
    }
  }
  setSearchOption(
    option:
      | "searchCaseSensitive"
      | "searchIgnoreAccents"
      | "searchMetadata"
      | "searchRequestHeaders"
      | "searchResponseHeaders"
      | "searchRequestBodies"
      | "searchBodies"
      | "selectSearchMatches",
    event: Event,
  ): void {
    this[option] = (event.currentTarget as HTMLInputElement).checked;
  }
  setSearchBodyLimit(event: Event): void {
    this.searchBodyLimitMiB = Number((event.currentTarget as HTMLSelectElement).value);
  }
  setSearchMode(event: Event): void {
    this.searchMode = (event.currentTarget as HTMLSelectElement).value;
  }
  async runContentSearch(event?: Event): Promise<void> {
    event?.preventDefault();
    if (this.trafficSearchKind === "filter") {
      window.clearTimeout(this.searchTimer);
      await this.refreshSessions(undefined, true);
      return;
    }
    if (this.searchingTraffic) {
      return;
    }
    const pattern = this.searchInput.value;
    this.searchText = pattern;
    if (!pattern) {
      await this.clearContentSearch();
      return;
    }
    this.searchingTraffic = true;
    this.searchCancelRequested = false;
    const bodyLimit = this.searchBodyLimitMiB;
    this.contentSearchStatus = "Searching captured traffic…";
    const operationId = crypto.randomUUID();
    this.searchOperation = operationId;
    const current = () =>
      this.isConnected && this.searchOperation === operationId && !this.searchCancelRequested;
    const onProgress = new Channel<TrafficSearchProgress>();
    onProgress.onmessage = (progress) => {
      if (current() && progress.operationId === operationId) {
        this.contentSearchStatus = `Searching captured traffic · ${progress.completed} of ${progress.total} entries checked…`;
      }
    };
    try {
      const result = await invoke<TrafficSearchResult>("search_traffic", {
        request: {
          operationId,
          pattern,
          mode: this.searchMode,
          caseSensitive: this.searchCaseSensitive,
          ignoreDiacritics: this.searchMode === "text" && this.searchIgnoreAccents,
          metadata: this.searchMetadata,
          requestHeaders: this.searchRequestHeaders,
          responseHeaders: this.searchResponseHeaders,
          requestBodies: this.searchRequestBodies,
          responseBodies: this.searchBodies,
          bodyLimitBytes: bodyLimit ? bodyLimit * 1024 * 1024 : null,
        },
        onProgress,
      });
      onProgress.onmessage = () => {};
      if (!current()) {
        return;
      }
      let view: TrafficView, revision: number;
      do {
        revision = this.queryRevision;
        view = await this.queryTrafficView(
          this.trafficQuery({ ...this.headerProjection(), searchResultId: result.id }),
          current,
        );
        if (!current()) {
          this.releaseView(view);
          return;
        }
        if (revision !== this.queryRevision) {
          this.releaseView(view);
        }
      } while (revision !== this.queryRevision);
      const ids = view.ids;
      this.closeMatches();
      this.searchResultId = result.id;
      this.searchMatchIds = ids;
      this.contentMatchCount = ids.length;
      this.contentSearchActive = true;
      this.contentSearchLabel = pattern;
      this.contentSearchStatus =
        ids.length +
        " matching " +
        (ids.length === 1 ? "entry" : "entries") +
        " in " +
        result.examined +
        " searched entries.";
      // Coverage belongs to the displayed results, even if a later retry fails.
      this.contentSearchCoverage = searchCoverage(result, bodyLimit);
      this.followLatest = false;
      this.queryRevision++;
      this.matchRevision = this.queryRevision;
      if (this.selectSearchMatches) {
        this.trafficSelection.ids = new Set(ids);
      } else {
        this.clearTrafficSelection();
      }
      const appliedRevision = this.matchRevision;
      // The result and selection are committed. Rendering or inspecting the
      // first match may still take time, but cancellation can no longer undo it.
      this.searchingTraffic = false;
      await this.applyView(view, true);
      if (!current() || appliedRevision !== this.queryRevision) {
        return;
      }
      this.queryLoaded = true;
      this.queryError = "";
      this.renderSessionState();
      this.renderFollowState();
      await this.$whenRendered();
      if (!current() || appliedRevision !== this.queryRevision) {
        return;
      }
      this.measurePinnedColumns();
      this.$emit("traffic-refreshed");
      if (this.selectSearchMatches) {
        await this.applySearchSelection();
      }
    } catch (error: unknown) {
      if (current()) {
        if (!this.searchingTraffic) {
          this.contentSearchStatus = "Could not display search results. " + describeError(error);
          return;
        }
        this.contentSearchStatus = describeError(error).includes("canceled")
          ? "Search canceled. Previous results and selections are unchanged."
          : "Search failed: " +
            describeError(error) +
            (this.contentSearchActive ? " Previous results are still shown." : "");
      }
    } finally {
      onProgress.onmessage = () => {};
      if (this.searchOperation === operationId) {
        if (this.searchCancelRequested) {
          this.contentSearchStatus =
            "Search canceled. Previous results and selections are unchanged.";
        }
        this.searchOperation = "";
        this.searchingTraffic = false;
      }
    }
  }
  async showMatches(): Promise<void> {
    if (!this.contentSearchActive || !this.searchMatchIds.length) {
      return;
    }
    this.matchReturnFocus = (this.getRootNode() as ShadowRoot).activeElement as HTMLElement | null;
    this.matchCurrentId = "";
    this.matchPreserveSelection = this.trafficSelection.ids.size > 1;
    const id =
      this.selectedSessionId && this.searchMatchIds.includes(this.selectedSessionId)
        ? this.selectedSessionId
        : this.searchMatchIds[0];
    if (!id) {
      return;
    }
    this.matchDialog.showModal();
    await this.loadMatchEntry(id);
  }
  async loadMatchEntry(id: string): Promise<void> {
    const generation = ++this.matchGeneration,
      search = this.searchResultId;
    this.matchBusy = true;
    this.matchError = "";
    this.matchEntryId = id;
    this.matchOffset = 0;
    this.matchPreviousOffsets = [];
    this.matchMore = false;
    const current = () =>
      generation === this.matchGeneration && search === this.searchResultId && this.isConnected;
    try {
      const [locations, detail] = await Promise.all([
        invoke<TrafficSearchEntry>("traffic_search_entry", { searchId: search, id }),
        invoke<SessionDetail>("session_detail", { id }),
      ]);
      if (!current()) {
        return;
      }
      const row = await this.revealCurrent(id, false, current);
      if (!current()) {
        return;
      }
      if (!row) {
        throw new Error("The request is no longer in the matching traffic.");
      }
      if (!this.matchPreserveSelection) {
        this.trafficSelection.replace(id);
      }
      this.trafficSelection.focused = id;
      this.selectedSessionId = id;
      this.inspectionGeneration++;
      this.followLatest = false;
      this.setInspectionSummary(row);
      this.applyDetail(detail, row);
      this.updateTrafficSelection();
      this.renderFollowState();
      this.matchCurrentId = id;
      this.matchLocations = locations.matches;
      this.matchIndex = 0;
      this.matchMore = locations.moreMatches;
      this.matchEntryLabel =
        (detail.requests[0]?.method ?? "Request") + " " + (detail.requests[0]?.target ?? id);
      this.renderMatch();
    } catch (error: unknown) {
      if (generation === this.matchGeneration) {
        this.matchError = "Matches could not be shown: " + describeError(error);
        this.matchLocations = [];
        this.renderMatch();
      }
    } finally {
      if (generation === this.matchGeneration) {
        this.matchBusy = false;
      }
    }
  }
  private renderMatch(): void {
    const match = this.matchLocations[this.matchIndex],
      entry = this.searchMatchIds.indexOf(this.matchEntryId);
    this.matchHasLocation = !!match;
    this.matchPosition =
      "Entry " +
      (entry + 1) +
      " of " +
      this.searchMatchIds.length +
      " · " +
      (match
        ? "Match " +
          (this.matchOffset + this.matchIndex + 1) +
          " of " +
          (this.matchOffset + this.matchLocations.length) +
          (this.matchMore ? "+" : "")
        : "No current occurrences");
    const boundaries: Record<string, string> = {
      metadata: "Entry metadata",
      "client-request": "Client request",
      "upstream-request": "Upstream request",
      "upstream-response": "Upstream response",
      "client-response": "Client response",
    };
    this.matchField = match
      ? (boundaries[match.boundary] ?? match.boundary) + " · " + match.field
      : "";
    this.matchBefore = match?.before ?? "";
    this.matchText = match?.matched ?? "";
    this.matchAfter = match?.after ?? "";
    this.matchNote = match
      ? "Original decoded text · UTF-16 offsets " +
        match.startUtf16 +
        "–" +
        match.endUtf16 +
        (match.shortened ? " · Long match shortened for display." : "")
      : "The retained evidence may have changed since the search. Search again to refresh results.";
    this.matchHasPrevious = this.matchIndex > 0 || this.matchOffset > 0;
    this.matchHasNext = this.matchIndex + 1 < this.matchLocations.length || this.matchMore;
    this.matchHasPreviousEntry = entry > 0;
    this.matchHasNextEntry = entry >= 0 && entry + 1 < this.searchMatchIds.length;
  }
  moveMatch(step: number): void {
    if (this.matchBusy) {
      return;
    }
    const next = this.matchIndex + step;
    if (next < 0 || next >= this.matchLocations.length) {
      const offset =
        next < 0
          ? this.matchPreviousOffsets.at(-1)
          : this.matchMore
            ? this.matchOffset + this.matchLocations.length
            : undefined;
      if (offset !== undefined) {
        void this.loadOccurrencePage(offset);
      }
      return;
    }
    this.matchIndex = next;
    this.renderMatch();
  }
  private async loadOccurrencePage(offset: number): Promise<void> {
    const generation = ++this.matchGeneration;
    const searchId = this.searchResultId;
    const id = this.matchEntryId;
    this.matchBusy = true;
    this.matchError = "";
    const current = () =>
      generation === this.matchGeneration && searchId === this.searchResultId && this.isConnected;
    try {
      const page = await invoke<TrafficSearchEntry>("traffic_search_entry", {
        searchId,
        id,
        offset,
      });
      if (!current()) {
        return;
      }
      if (!page.matches.length) {
        this.matchError = "The matching evidence changed. Search again to refresh the results.";
        return;
      }
      const forward = offset > this.matchOffset;
      if (forward) {
        this.matchPreviousOffsets.push(this.matchOffset);
      } else {
        this.matchPreviousOffsets.pop();
      }
      this.matchOffset = offset;
      this.matchIndex = forward ? 0 : page.matches.length - 1;
      this.matchLocations = page.matches;
      this.matchMore = page.moreMatches;
      this.renderMatch();
    } catch (error: unknown) {
      if (current()) {
        this.matchError = "Matches could not be shown. " + describeError(error);
      }
    } finally {
      if (generation === this.matchGeneration) {
        this.matchBusy = false;
      }
    }
  }
  async moveMatchEntry(step: number): Promise<void> {
    if (this.matchBusy) {
      return;
    }
    const id = this.searchMatchIds[this.searchMatchIds.indexOf(this.matchEntryId) + step];
    if (id) {
      await this.loadMatchEntry(id);
    }
  }
  matchKeyboard(event: KeyboardEvent): void {
    if (event.key === "F3") {
      event.preventDefault();
      this.moveMatch(event.shiftKey ? -1 : 1);
    }
  }
  closeMatches(event?: Event): void {
    event?.preventDefault();
    const generation = ++this.matchGeneration;
    this.matchBusy = false;
    if (this.matchDialog?.open) {
      const id = this.matchCurrentId,
        revision = this.queryRevision,
        returnFocus = this.matchReturnFocus ?? this.trafficTable;
      this.matchDialog.close();
      const current = () =>
        this.matchGeneration === generation &&
        this.queryRevision === revision &&
        !this.matchDialog.open &&
        this.selectedSessionId === id &&
        this.trafficSelection.focused === id;
      if (id) {
        void this.revealCurrent(id, true, current)
          .then((row) => {
            if (!row && current()) {
              returnFocus.focus({ preventScroll: true });
            }
          })
          .catch(() => {
            if (current()) {
              returnFocus.focus({ preventScroll: true });
            }
          });
      } else {
        returnFocus.focus({ preventScroll: true });
      }
    }
    this.matchReturnFocus = null;
  }

  private async applySearchSelection(): Promise<void> {
    this.trafficSelection.ids = new Set(this.searchMatchIds);
    const first = this.virtualList.indexAt(this.listOffset),
      visible = this.virtualList.ids[first];
    const last = this.virtualList.indexAt(this.listOffset + this.listHeight),
      selectedIndex = this.virtualList.indexes.get(this.selectedSessionId ?? "");
    const keepInspector =
      selectedIndex !== undefined &&
      selectedIndex >= first &&
      selectedIndex <= last &&
      this.selectedSessionId &&
      this.trafficSelection.ids.has(this.selectedSessionId);
    const id = keepInspector
      ? this.selectedSessionId
      : visible && this.trafficSelection.ids.has(visible)
        ? visible
        : (this.searchMatchIds[0] ?? null);
    this.trafficSelection.focused = id;
    this.trafficSelection.anchor = id;
    this.updateTrafficSelection();
    if (!id) {
      return;
    }
    const search = this.searchResultId;
    await this.inspectTraffic(
      id,
      false,
      () =>
        this.searchResultId === search &&
        this.trafficSelection.focused === id &&
        this.trafficSelection.ids.has(id),
    );
  }
  async selectAllSearchMatches(): Promise<void> {
    this.selectSearchMatches = true;
    const selection = this.trafficSelectionRevision;
    const result = this.searchResultId;
    try {
      if ((await this.refreshSearchMatchIds()) && selection === this.trafficSelectionRevision) {
        await this.applySearchSelection();
      }
    } catch (error: unknown) {
      if (
        this.isConnected &&
        !this.searchingTraffic &&
        result === this.searchResultId &&
        selection === this.trafficSelectionRevision
      ) {
        this.contentSearchStatus = "Matches could not be selected: " + describeError(error);
      }
    }
  }
  private async refreshSearchMatchIds(): Promise<boolean> {
    if (!this.searchResultId) {
      return false;
    }
    const resultId = this.searchResultId,
      revision = this.queryRevision;
    const ids = await invoke<string[]>("matching_traffic_ids", {
      query: this.trafficQuery({ searchResultId: resultId }),
    });
    if (!this.isConnected || this.searchResultId !== resultId || this.queryRevision !== revision) {
      return false;
    }
    this.searchMatchIds = ids;
    this.contentMatchCount = ids.length;
    this.matchRevision = revision;
    return true;
  }
  async cancelContentSearch(): Promise<void> {
    const operationId = this.searchOperation;
    if (operationId && this.searchingTraffic) {
      this.searchCancelRequested = true;
      this.contentSearchStatus = "Canceling search…";
      try {
        await invoke("cancel_traffic_search", { operationId });
      } catch (error: unknown) {
        if (this.isConnected && this.searchOperation === operationId) {
          this.contentSearchStatus = "Cancel failed: " + describeError(error);
        }
      }
    }
  }
  async clearContentSearch(refresh = true): Promise<void> {
    this.closeMatches();
    if (this.searchOperation) {
      const operation = this.searchOperation;
      this.searchOperation = "";
      void invoke("cancel_traffic_search", { operationId: operation }).catch(() => {});
    }
    this.searchingTraffic = false;
    this.searchResultId = null;
    this.searchMatchIds = [];
    this.contentSearchActive = false;
    this.contentMatchCount = 0;
    this.contentSearchLabel = "";
    this.contentSearchStatus = "";
    this.contentSearchCoverage = "";
    this.searchText = "";
    this.liveFilter = "";
    window.clearTimeout(this.searchTimer);
    this.searchInput.value = "";
    this.clearTrafficSelection();
    this.queryRevision++;
    if (refresh) {
      await this.refreshSessions(undefined, true);
    }
  }
  startColumnDrag(id: ColumnId, event: PointerEvent): void {
    if (event.button !== 0) {
      return;
    }
    const handle = event.currentTarget as HTMLElement;
    this.columnDrag = {
      id,
      startX: event.clientX,
      startY: event.clientY,
      pointer: event.pointerId,
      target: null,
      active: false,
      handle,
    };
    handle.setPointerCapture(event.pointerId);
  }
  moveColumnDrag(event: PointerEvent): void {
    const drag = this.columnDrag;
    if (!drag || drag.pointer !== event.pointerId) {
      return;
    }
    if (!drag.active && Math.hypot(event.clientX - drag.startX, event.clientY - drag.startY) < 5) {
      return;
    }
    event.preventDefault();
    drag.active = true;
    this.draggingColumn = drag.id;
    this.closeMenu();
    const bounds = this.sessionScroller.getBoundingClientRect();
    if (event.clientX > bounds.right - 24) {
      this.sessionScroller.scrollBy(20, 0);
    } else if (event.clientX < bounds.left + 24) {
      this.sessionScroller.scrollBy(-20, 0);
    }
    const header = (this.getRootNode() as ShadowRoot)
      .elementFromPoint(event.clientX, event.clientY)
      ?.closest<HTMLElement>("th[data-column-id]");
    const target =
      header && this.trafficTable.contains(header) ? (header.dataset.columnId as ColumnId) : null;
    drag.target = target !== drag.id ? target : null;
    this.dropColumnId = drag.target ?? "";
    this.dropPlacement =
      this.columns.findIndex((column) => column.id === drag.id) <
      this.columns.findIndex((column) => column.id === target)
        ? "after"
        : "before";
  }
  finishColumnDrag(event: PointerEvent): void {
    const drag = this.columnDrag;
    if (!drag || drag.pointer !== event.pointerId) {
      return;
    }
    if (drag.active) {
      event.preventDefault();
      this.suppressMenuUntil = performance.now() + 250;
      if (drag.target) {
        this.reorderColumn(drag.id, drag.target);
      }
    }
    this.clearColumnDrag();
  }
  cancelColumnDrag(event: PointerEvent | KeyboardEvent): void {
    if (event instanceof KeyboardEvent && event.key !== "Escape") {
      return;
    }
    if (this.columnDrag?.active) {
      event.preventDefault();
      this.suppressMenuUntil = performance.now() + 250;
    }
    this.clearColumnDrag();
  }
  private clearColumnDrag(): void {
    const drag = this.columnDrag;
    this.columnDrag = null;
    this.draggingColumn = "";
    this.dropColumnId = "";
    this.dropPlacement = "";
    if (drag?.handle.hasPointerCapture(drag.pointer)) {
      drag.handle.releasePointerCapture(drag.pointer);
    }
  }
  startColumnResize(id: ColumnId, event: PointerEvent): void {
    if (event.button !== 0) {
      return;
    }
    event.preventDefault();
    event.stopPropagation();
    const previous = this.preferences.columns.find((column) => column.id === id)!.width;
    const width = (this.getRootNode() as ShadowRoot)
      .getElementById("header-" + id)!
      .getBoundingClientRect().width;
    this.resize = { id, startX: event.clientX, width, previous, pointer: event.pointerId };
    (event.currentTarget as HTMLElement).setPointerCapture(event.pointerId);
  }
  resizeColumn(event: PointerEvent): void {
    if (this.resize?.pointer === event.pointerId) {
      this.setColumnWidth(
        this.resize.id,
        this.resize.width + event.clientX - this.resize.startX,
        false,
      );
    }
  }
  finishColumnResize(event: PointerEvent): void {
    if (this.resize?.pointer !== event.pointerId) {
      return;
    }
    const id = this.resize.id;
    this.resize = null;
    this.setColumnWidth(
      id,
      this.preferences.columns.find((column) => column.id === id)!.width,
      true,
    );
  }
  cancelColumnResize(event: PointerEvent): void {
    if (this.resize?.pointer !== event.pointerId) {
      return;
    }
    const { id, previous } = this.resize;
    this.resize = null;
    this.setColumnWidth(id, previous, true);
  }
  resizeColumnWithKeyboard(id: ColumnId, event: KeyboardEvent): void {
    if (event.key === "Home") {
      event.preventDefault();
      this.fitColumn(id);
    } else if (event.key === "ArrowLeft" || event.key === "ArrowRight") {
      event.preventDefault();
      this.setColumnWidth(
        id,
        this.columns.find((column) => column.id === id)!.width +
          (event.key === "ArrowRight" ? 1 : -1) * (event.shiftKey ? 40 : 10),
        true,
      );
    }
  }
  fitColumn(id: ColumnId): void {
    const context = new OffscreenCanvas(1, 1).getContext("2d");
    if (!context) {
      return;
    }
    context.font = getComputedStyle(this.trafficTable).font || "13px Segoe UI";
    const width =
      Math.max(
        context.measureText(
          id === "request-number"
            ? "#"
            : columnDefinitions.find((column) => column.id === id)!.label,
        ).width,
        ...this.sessions.map(
          (row) =>
            context.measureText(cellText(row, id)).width +
            (id === "path" && row.topLevelNavigation ? 42 : 0) +
            (id === "protocol" && row.streamLabel
              ? context.measureText(row.streamLabel).width + 32
              : 0),
        ),
      ) + 38;
    this.setColumnWidth(id, width, true);
  }
  private setColumnWidth(id: ColumnId, width: number, committed: boolean): void {
    this.patchPreferences(
      {
        columns: this.preferences.columns.map((column) =>
          column.id === id
            ? { ...column, width: Math.round(Math.max(32, Math.min(1200, width))) }
            : column,
        ),
      },
      committed,
    );
  }

  async refreshSessions(event?: Event, force = false): Promise<void> {
    event?.preventDefault();
    this.forceUpdate ||= force || event !== undefined;
    this.queryAgain = true;
    if (this.queryPending) {
      return this.queryPending;
    }
    this.queryPending = (async () => {
      while (this.queryAgain && this.isConnected) {
        this.queryAgain = false;
        const apply = this.forceUpdate;
        this.forceUpdate = false;
        await this.querySessions(apply);
      }
    })();
    try {
      await this.queryPending;
    } finally {
      this.queryPending = null;
    }
  }
  private async querySessions(force: boolean): Promise<void> {
    let revision = this.queryRevision;
    let pendingSearch = this.pendingHeaderSearch;
    const current = () =>
      this.isConnected &&
      revision === this.queryRevision &&
      (!pendingSearch || this.pendingHeaderSearch === pendingSearch);
    const retryPendingSearch = () => {
      // Another Traffic operation may have changed the scope during this search.
      // Reuse the same draft only while it still belongs to the latest submission.
      if (this.isConnected && pendingSearch && this.pendingHeaderSearch === pendingSearch) {
        this.queryAgain = true;
      }
    };
    try {
      const listRequest = ++this.listRequest;
      this.lastQueryStarted = performance.now();
      const view = await this.queryTrafficView(
        this.trafficQuery({
          ...this.headerProjection(),
          headerSearch: pendingSearch ?? this.headerSearch,
          latest: this.followLatest,
          offset: Math.floor(this.viewportStart / 100) * 100,
        }),
        current,
      );
      if (!current()) {
        this.releaseView(view);
        retryPendingSearch();
        return;
      }
      let prepared: boolean;
      try {
        prepared = await this.prepareArrivals(view);
      } catch (error) {
        this.releaseView(view);
        throw error;
      }
      if (!current() || !prepared) {
        this.releaseView(view);
        if (current()) {
          this.scheduleLiveRefresh();
        } else {
          retryPendingSearch();
        }
        return;
      }
      if (pendingSearch) {
        this.setHeaderSearch(pendingSearch);
        pendingSearch = null;
        revision = ++this.queryRevision;
      }
      if (view.page.retainedCount > 0 || view.ids.length) {
        this.showTraceImportHelp = false;
      }
      if (this.contentSearchActive) {
        this.searchMatchIds = view.ids;
        this.contentMatchCount = view.ids.length;
        this.matchRevision = revision;
      }
      this.pauseFollowingForScroll();
      await this.applyView(view, this.followLatest, listRequest);
      if (!this.isConnected || revision !== this.queryRevision) {
        return;
      }
      this.canCancelRequests = [...this.trafficSelection.ids].some((id) => {
        const row = this.rowCache.get(id);
        return !row || (row.terminal === "active" && !row.traceId);
      });
      this.queryLoaded = true;
      this.queryError = "";
      this.renderSessionState();
      if (force) {
        this.diagnostic = this.sessionText;
      }
      this.renderFollowState();
      await this.$whenRendered();
      if (!this.isConnected || revision !== this.queryRevision) {
        return;
      }
      this.measurePinnedColumns();
      // Replacing traffic can leave the query unchanged. Supersede pending counts
      // on explicit refreshes, but let slow scans finish during continuous capture.
      if (force) {
        this.facetRevision++;
      }
      if (this.pickerOpen) {
        void this.loadFacets();
      }
      for (const key of this.highlightFacets.keys()) {
        void this.loadHighlightFacets(key);
      }
      this.scheduleTrafficClock();
      if (this.disclosedStream) {
        const row = this.rowCache.get(this.disclosedStream.id);
        if (row) {
          this.disclosedStream = row;
          this.describeStream(row);
        }
      }
      this.$emit("traffic-refreshed");
      this.syncTimelineSelection();
      this.scheduleTimeline();
    } catch (error: unknown) {
      if (!current()) {
        retryPendingSearch();
        return;
      }
      if (pendingSearch) {
        this.pendingHeaderSearch = null;
        this.headerSearchMessage = "Header search could not be applied. " + describeError(error);
        this.queryAgain = true;
        return;
      }
      this.queryError = "Traffic query failed: " + describeError(error);
      this.renderSessionState();
      this.diagnostic = this.sessionText;
    }
  }
  private scheduleLiveRefresh(): void {
    this.liveRefreshDirty = true;
    if (!this.isConnected || this.refreshTimer !== undefined || this.liveRefreshRunning) {
      return;
    }
    const delay = Math.max(0, Math.ceil(this.lastQueryStarted + 250 - performance.now()));
    this.refreshTimer = window.setTimeout(() => {
      this.refreshTimer = undefined;
      void this.flushLiveRefresh();
    }, delay);
  }
  private async flushLiveRefresh(): Promise<void> {
    this.liveRefreshRunning = true;
    try {
      if (!this.isConnected) {
        return;
      }
      if (this.queryPending) {
        await this.queryPending;
        return;
      }
      if (performance.now() < this.lastQueryStarted + 250) {
        return;
      }
      this.liveRefreshDirty = false;
      if (this.selectedSessionId) {
        void this.refreshInspection();
      }
      await this.refreshSessions();
    } finally {
      this.liveRefreshRunning = false;
      if (this.liveRefreshDirty && this.isConnected) {
        this.scheduleLiveRefresh();
      }
    }
  }
  async watchSessions(): Promise<void> {
    if (this.watching) {
      return;
    }
    this.watching = true;
    const onEvent = new Channel<SessionHint>();
    onEvent.onmessage = (_hint) => {
      this.trafficRevision++;
      if (!this.isConnected) {
        return;
      }
      this.scheduleLiveRefresh();
    };
    this.sessionUpdates = onEvent;
    try {
      await invoke<void>("watch_sessions", { onEvent });
      this.watchError = "";
      await this.refreshSessions(undefined, true);
      this.renderSessionState();
    } catch (error: unknown) {
      this.watching = false;
      this.watchError = "Live refresh failed: " + describeError(error);
      this.renderSessionState();
    }
  }
  sessionScrolled(): void {
    if (this.inspectorExpanded) {
      return;
    }
    this.pauseFollowingForScroll();
    this.scheduleViewport();
  }
  private pauseFollowingForScroll(): void {
    if (
      this.followLatest &&
      this.sessionScroller.clientHeight &&
      this.sessionScroller.scrollTop !== this.latestScrollTop &&
      this.sessionScroller.scrollTop + this.sessionScroller.clientHeight <
        this.sessionScroller.scrollHeight - 1
    ) {
      this.followLatest = false;
      this.renderFollowState();
    }
  }
  private trackListScrollInput(): { changed: () => boolean; dispose: () => void } {
    const list = this.sessionScroller,
      events = new AbortController();
    let changed = false;
    list.addEventListener(
      "wheel",
      (event) => {
        if (event.ctrlKey || event.metaKey || !event.deltaY) {
          return;
        }
        if (
          event.deltaY < 0
            ? list.scrollTop > 0
            : list.scrollTop + list.clientHeight < list.scrollHeight - 1
        ) {
          changed = true;
        }
      },
      { passive: true, signal: events.signal },
    );
    list.addEventListener(
      "pointerdown",
      (event) => {
        if (
          list.scrollHeight > list.clientHeight &&
          (event.pointerType === "touch" ||
            event.button === 1 ||
            (event.button === 0 && event.target === list))
        ) {
          changed = true;
        }
      },
      { passive: true, signal: events.signal },
    );
    return { changed: () => changed, dispose: () => events.abort() };
  }
  private updateTrafficSelection(): void {
    this.trafficSelectionRevision++;
    this.updateSelectedPause();
    this.canCancelRequests = [...this.trafficSelection.ids].some((id) => {
      const row = this.rowCache.get(id);
      return !row || (row.terminal === "active" && !row.traceId);
    });
    this.syncTimelineSelection();
    // WebUI skips unchanged rows, including their nested cell loops.
    let rows: Row[] | undefined;
    for (const [index, row] of this.sessions.entries()) {
      const selectionState = this.trafficSelection.ids.has(row.id) ? "true" : "false";
      if (row.selectionState !== selectionState) {
        rows ??= this.sessions.slice();
        rows[index] = { ...row, selectionState };
      }
    }
    if (rows) {
      this.sessions = rows;
    }
    this.updateSelectionLabels();
  }
  clearTrafficSelection(): void {
    this.trafficSelection.clear();
    this.updateTrafficSelection();
    this.trafficMenu.hidePopover();
  }
  focusTrafficBackground(event: MouseEvent): void {
    const target = event.composedPath()[0];
    if (
      event.button !== 0 ||
      event.defaultPrevented ||
      !(target instanceof HTMLElement) ||
      target.closest("thead,tr[data-session-id]")
    ) {
      return;
    }
    this.clearTrafficSelection();
    this.trafficTable.focus({ preventScroll: true });
  }
  inspectorKeyboard(event: KeyboardEvent): boolean {
    if (
      event.defaultPrevented ||
      event.isComposing ||
      this.view !== "traffic" ||
      !event.ctrlKey ||
      !event.shiftKey ||
      event.altKey ||
      event.key !== "Enter" ||
      (!this.selectedSessionId && !this.inspectorExpanded)
    ) {
      return false;
    }
    if ((this.getRootNode() as ShadowRoot).querySelector("dialog[open],[popover]:popover-open")) {
      return false;
    }
    if (
      event
        .composedPath()
        .some(
          (node) => node instanceof HTMLElement && node.matches("dialog,[popover],.monaco-editor"),
        )
    ) {
      return false;
    }
    event.preventDefault();
    event.stopPropagation();
    if (!event.repeat) {
      void this.toggleInspector();
    }
    return true;
  }
  trafficKeyboard(event: KeyboardEvent): void {
    if (
      event.defaultPrevented ||
      event.key !== "Escape" ||
      isTextEditing(event) ||
      !this.selectedTrafficCount
    ) {
      return;
    }
    if (this.querySelector("dialog[open],[popover]:popover-open")) {
      return;
    }
    if (
      event
        .composedPath()
        .some((node) => node instanceof HTMLElement && node.matches("dialog,[popover]"))
    ) {
      return;
    }
    event.preventDefault();
    this.clearTrafficSelection();
  }
  selectTraffic(session: SessionSummary, event: MouseEvent): void {
    this.trafficSelection.choose(session.id, this.virtualList.ids, event);
    this.updateTrafficSelection();
    void this.inspectTraffic(session.id, true, () => this.trafficSelection.focused === session.id);
  }
  selectWithButton(session: SessionSummary, event: MouseEvent): void {
    event.stopPropagation();
    this.selectTraffic(session, event);
  }
  async selectWithKeyboard(session: SessionSummary, event: KeyboardEvent): Promise<void> {
    await this.handleTrafficKey(session.id, event);
  }
  private async handleTrafficKey(id: string, event: KeyboardEvent): Promise<void> {
    if (event.defaultPrevented || isTextEditing(event)) {
      return;
    }
    if (event.key === "ContextMenu" || (event.key === "F10" && event.shiftKey)) {
      const row = this.rowCache.get(id);
      if (row) {
        this.openTrafficMenu(row, event);
      }
      return;
    }
    const control = event.ctrlKey || event.metaKey,
      key = event.key.toLowerCase();
    if (control && key === " " && !id) {
      event.preventDefault();
      id = this.virtualList.ids[0] ?? "";
      if (!id) {
        return;
      }
    }
    if (control && !event.altKey && !event.shiftKey && ["x", "z", "y"].includes(key)) {
      event.preventDefault();
      if (event.repeat) {
        return;
      }
      if (key === "x") {
        this.trafficTable.focus({ preventScroll: true });
        void this.clearTraffic();
      } else if (key === "z") {
        void this.undoTrafficRemoval();
      } else {
        void this.redoTrafficRemoval();
      }
      return;
    }
    if (event.key === "F5" && !control && !event.altKey && !event.shiftKey && !this.viewerMode) {
      event.preventDefault();
      if (!event.repeat) {
        void this.resumeLatest();
      }
      return;
    }
    if (event.key === "Delete") {
      event.preventDefault();
      void this.removeSelectedTraffic();
      return;
    }
    if (event.key === "PageUp" || event.key === "PageDown") {
      const index = this.virtualList.indexes.get(id) ?? 0,
        direction = event.key === "PageDown" ? 1 : -1;
      const height = Math.max(
        1,
        this.sessionScroller.clientHeight -
          (this.trafficTable.tHead?.getBoundingClientRect().height ?? 35),
      );
      const destination = this.virtualList.indexAt(
        Math.max(0, this.virtualList.offset(index) + direction * height),
      );
      const nextIndex =
        direction > 0 ? Math.max(index + 1, destination) : Math.min(index - 1, destination);
      const next =
        this.virtualList.ids[Math.max(0, Math.min(this.virtualList.ids.length - 1, nextIndex))];
      event.preventDefault();
      if (next) {
        if ((event.ctrlKey || event.metaKey) && !event.shiftKey) {
          this.trafficSelection.focused = next;
        } else {
          this.trafficSelection.choose(next, this.virtualList.ids, event);
        }
      }
    } else if (!this.trafficSelection.key(id, this.virtualList.ids, event)) {
      return;
    }
    this.updateTrafficSelection();
    if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "a") {
      if (this.trafficSelection.ids.size) {
        this.followLatest = false;
        this.renderFollowState();
      }
      return;
    }
    const focused = this.trafficSelection.focused;
    if (focused) {
      this.followLatest = false;
      this.renderFollowState();
      if (this.trafficSelection.ids.has(focused)) {
        void this.inspectTraffic(
          focused,
          true,
          () => this.trafficSelection.focused === focused && this.trafficSelection.ids.has(focused),
        );
      } else {
        void this.revealCurrent(focused, true).catch((error) => {
          this.diagnostic = describeError(error);
        });
      }
    }
  }
  async listKeyboard(event: KeyboardEvent): Promise<void> {
    if (event.defaultPrevented || isTextEditing(event)) {
      return;
    }
    if (this.timelineMode && (event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "a") {
      event.preventDefault();
      this.timeline.selectAll();
      return;
    }
    const target = event.composedPath()[0];
    if (!(target instanceof HTMLElement)) {
      return;
    }
    const row = target.closest("tr[data-session-id]");
    if (target !== this.trafficTable && (!row || !this.trafficTable.contains(row))) {
      if (this.trafficTable.contains(target)) {
        return;
      }
      if (
        !["Delete", "Escape"].includes(event.key) &&
        !((event.ctrlKey || event.metaKey) && ["a", "z", "y"].includes(event.key.toLowerCase()))
      ) {
        return;
      }
    }
    await this.handleTrafficKey(this.trafficSelection.focused ?? "", event);
  }
  positionTrafficMenu(
    event: MouseEvent | KeyboardEvent,
    source = event.currentTarget as HTMLElement,
  ): void {
    if (event.type !== "contextmenu") {
      const row = this.rowCache.get(this.trafficSelection.focused ?? this.selectedSessionId ?? "");
      if (row) {
        this.prepareContextValues(row);
      }
    }
    this.trafficMenuAnchor = menuAnchor(event, source);
  }
  openTrafficMenu(session: SessionSummary, event: MouseEvent | KeyboardEvent): void {
    this.prepareContextValues(session);
    event.preventDefault();
    if (!this.trafficSelection.ids.has(session.id)) {
      this.trafficSelection.replace(session.id);
      this.updateTrafficSelection();
      void this.inspectTraffic(
        session.id,
        false,
        () =>
          this.trafficSelection.focused === session.id && this.trafficSelection.ids.has(session.id),
      );
    }
    const source =
      event instanceof KeyboardEvent
        ? ((this.getRootNode() as ShadowRoot).getElementById("session-" + session.id) ??
          this.trafficTable)
        : (event.currentTarget as HTMLElement);
    this.positionTrafficMenu(event, source);
    this.trafficMenu.showPopover();
    this.trafficMenuPlacement.open(this.trafficMenuAnchor);
  }
  selectedResponses(): void {
    this.trafficMenu.hidePopover();
    this.$emit("autoresponse-batch-request", Array.from(this.trafficSelection.ids));
  }
  addSelectedToResponseSet(inspected = false): void {
    if (this.viewerMode) {
      return;
    }
    const ids =
      inspected && this.selectedSessionId
        ? [this.selectedSessionId]
        : Array.from(this.trafficSelection.ids);
    if (!ids.length) {
      return;
    }
    this.closePopover(this.requestActionsMenu, this.actionsButton);
    this.closePopover(this.trafficMenu, this.trafficTable);
    this.$emit("response-set-intake-request", { source: "traffic", ids });
  }
  private pushTrafficUndo(action: TrafficRemoval, resetRedo = true): void {
    const retained = this.trafficUndo.slice(-19);
    const clear = this.trafficUndo.find((entry) => entry.clearUndoSeconds !== undefined);
    // Clear owns its suspended captures until Undo, expiry, or a later Clear.
    if (clear && !retained.includes(clear)) {
      retained[0] = clear;
    }
    this.trafficUndo = [...retained, action];
    if (resetRedo) {
      this.trafficRedo = [];
    }
    this.scheduleTrafficUndoExpiry();
  }
  @observable canCancelRequests = false;
  @observable cancelingRequests = false;
  async cancelInspectedRequest(): Promise<void> {
    if (this.selectedSessionId) {
      await this.cancelRequests([this.selectedSessionId]);
    }
  }
  async cancelSelectedRequests(): Promise<void> {
    await this.cancelRequests([...this.trafficSelection.ids]);
  }
  private async cancelRequests(ids: string[]): Promise<void> {
    if (this.cancelingRequests || !ids.length) {
      return;
    }
    this.cancelingRequests = true;
    try {
      const canceled = await invoke<string[]>("cancel_requests", { ids });
      this.diagnostic = canceled.length
        ? `Cancellation requested for ${canceled.length} ${canceled.length === 1 ? "request" : "requests"}. Inspection evidence is retained.`
        : "No selected requests are still active.";
      await this.refreshSessions(undefined, true);
      if (this.selectedSessionId) {
        await this.refreshInspection();
      }
    } catch (error) {
      this.diagnostic = "Request cancellation failed: " + describeError(error);
    } finally {
      this.cancelingRequests = false;
    }
  }
  async clearTraffic(): Promise<void> {
    if (this.removingTraffic) {
      return;
    }
    const query = this.queryRevision,
      selection = this.trafficSelectionRevision,
      inspection = this.inspectionGeneration,
      navigation = this.scrollGeneration,
      following = this.followLatest;
    const scrollInput = this.trackListScrollInput();
    await this.beginTrafficRemoval();
    const knownOtherSources = new Set(
      this.traceMetadataRows.filter((trace) => trace.format !== "netlog").map((trace) => trace.id),
    );
    const receipt = this.importReceiptTraceId;
    try {
      const result = await invoke<{
        ids: string[];
        clearedCount: number;
        bytes: number;
        undoable: boolean;
        undoSeconds: number | null;
        undoExpiresAt: number | null;
        preservedWebSockets: number;
        clearedBrowserLogs: number;
        suspendedNetlogs: string[];
        clearedNetlogs: string[];
        removedNetlogs: string[];
        retentionError?: string;
      }>("clear_traffic", {
        supersededUndo: this.trafficUndo
          .filter((action) => action.clearUndoSeconds !== undefined)
          .flatMap((action) => action.ids),
      });
      const removedIds = new Set(result.ids);
      this.dismissClearedRequestDetails(removedIds);
      this.trafficUndo = [];
      this.trafficRedo = [];
      this.incidentWindow = null;
      this.incidentWindowLabel = "";
      this.incidentReturn = null;
      const affectedNetlogs = new Map<string, ClearedNetlog>();
      for (const id of result.suspendedNetlogs) {
        affectedNetlogs.set(id, "events-suspended");
      }
      for (const id of result.clearedNetlogs) {
        affectedNetlogs.set(id, "diagnostics-cleared");
      }
      for (const id of result.removedNetlogs) {
        affectedNetlogs.set(id, "removed");
      }
      const source = this.metadataTraceId || this.metadataRequestedTraceId;
      const affectedSource =
        source && (knownOtherSources.has(source) || affectedNetlogs.has(source));
      const sourceChange = source ? affectedNetlogs.get(source) : undefined;
      const retainedSource =
        source && (sourceChange === "diagnostics-cleared" || sourceChange === "events-suspended")
          ? source
          : "";
      let pendingMetadata =
        affectedSource && !retainedSource ? undefined : this.claimPendingTraceMetadata();
      this.invalidateTraceMetadataReads();
      for (const [id, change] of affectedNetlogs) {
        this.netlogsClearedDuringImport?.set(id, change);
      }
      this.traceMetadataRows = this.traceMetadataRows.flatMap((trace) => {
        const retained = reconcileClearedNetlog(trace, affectedNetlogs.get(trace.id));
        return retained ? [retained] : [];
      });
      if (!pendingMetadata && (!source || affectedSource)) {
        this.metadataGeneration++;
        this.metadataBusy = false;
        if (this.metadataDialog.open) {
          const sourceRemoved = sourceChange === "removed";
          const nextSource = sourceRemoved
            ? (this.metadataTraceOptions[0]?.id ?? "")
            : retainedSource;
          if (sourceRemoved) {
            this.metadataRequestedTraceId = undefined;
            if (!nextSource) {
              this.metadataBusy = true;
              pendingMetadata = { generation: this.metadataGeneration, traceId: undefined };
            }
          }
          void this.updateDisplayedTraceMetadata(nextSource);
        } else {
          this.loadTraceMetadata("");
        }
      }
      if (this.importReceiptTraceId === receipt || affectedNetlogs.has(this.importReceiptTraceId)) {
        this.importReceiptTraceId = "";
      }
      const expiresAt = result.undoExpiresAt ?? undefined;
      const undoExpired = expiresAt !== undefined && expiresAt <= Date.now();
      if (result.undoable && result.ids.length && !undoExpired) {
        this.pushTrafficUndo({
          ids: result.ids,
          clearUndoSeconds: result.undoSeconds,
          expiresAt,
        });
      }

      this.trafficUndoText = result.clearedCount
        ? "Cleared " +
          result.clearedCount.toLocaleString() +
          " entries." +
          (undoExpired
            ? " Clear Undo expired."
            : result.undoable
              ? result.undoSeconds
                ? " Undo is available for up to 5 minutes."
                : " Undo is available."
              : " Undo is unavailable because 1 GB or more was cleared.")
        : result.clearedBrowserLogs
          ? ""
          : result.preservedWebSockets
            ? "No entries were cleared."
            : "Traffic is already empty.";
      if (result.clearedBrowserLogs) {
        const message =
          "Cleared browser diagnostics. Reopen the capture file to review them again.";
        this.trafficUndoText = this.trafficUndoText
          ? this.trafficUndoText + " " + message
          : message;
      }
      if (result.preservedWebSockets) {
        this.trafficUndoText += ` ${result.preservedWebSockets} open or connecting ${result.preservedWebSockets === 1 ? "WebSocket was" : "WebSockets were"} kept for inspection.`;
      }
      if (result.retentionError) {
        this.trafficUndoText += ` The automatic copy still contains earlier traffic. Retry Clear all. ${result.retentionError}`;
      }
      this.scheduleTrafficUndoExpiry();
      const metadataError = await this.refreshTraceMetadataAfterRemoval(pendingMetadata);
      if (metadataError) {
        this.diagnostic = metadataError;
      }
      await this.refreshMarkers();
      const resume =
        query === this.queryRevision &&
        selection === this.trafficSelectionRevision &&
        inspection === this.inspectionGeneration &&
        navigation === this.scrollGeneration &&
        following === this.followLatest &&
        !scrollInput.changed();
      if (resume) {
        void this.clearContentSearch(false);
        this.startFollowingLatest();
      }
      this.trafficSelection.ids = new Set(
        [...this.trafficSelection.ids].filter((id) => !removedIds.has(id)),
      );
      this.updateTrafficSelection();
      this.queryRevision++;
      await this.refreshSessions(undefined, true);
      if (result.clearedCount > result.ids.length) {
        // A large irreversible clear omits IDs. Wait until stale rows can no
        // longer be clicked, then check any inspectors, including filtered
        // WebSockets that survived the clear.
        const inspected = [
          this.selectedSessionId,
          this.metadataRequestOrigin?.id,
          this.timingId,
        ].filter((id): id is string => !!id);
        if (inspected.length) {
          const retained = await invoke<SessionSummary[]>("session_summaries", {
            ids: inspected,
          }).catch(() => null);
          for (const id of inspected) {
            const present = retained
              ? retained.some((row) => row.id === id)
              : this.virtualList.indexes.has(id);
            if (!present) {
              removedIds.add(id);
            }
          }
        }
      }
      if (!this.isConnected) {
        return;
      }
      // Only dismiss identities confirmed removed. A new selection can arrive
      // while the inventory, list or inspector lookup is pending.
      this.dismissClearedRequestDetails(removedIds);
      if (this.selectedSessionId && removedIds.has(this.selectedSessionId)) {
        this.inspectionGeneration++;
        this.selectedSessionId = null;
        this.selectedDetail = null;
        this.inspectionSummaryId = "";
        this.selectedMethodText = "—";
        this.setInspectionUrl("Select a request");
        this.selectedStatusText = "No response";
        this.$emit("selection-changed", null);
      }
      if (resume && this.selectedSessionId && !this.selectedDetail) {
        await this.refreshInspection();
      }
    } catch (error: unknown) {
      await this.showError("Traffic could not be cleared", describeError(error));
    } finally {
      scrollInput.dispose();
      this.removingTraffic = false;
    }
  }
  private scheduleTrafficUndoExpiry(): void {
    window.clearTimeout(this.trafficUndoTimer);
    const expiry = Math.min(
      ...this.trafficUndo.flatMap((action) => (action.expiresAt ? [action.expiresAt] : [])),
    );
    if (Number.isFinite(expiry)) {
      this.trafficUndoTimer = window.setTimeout(
        () => {
          this.trafficUndo = this.trafficUndo.filter(
            (action) => !action.expiresAt || action.expiresAt > Date.now(),
          );
          this.trafficUndoText = "Clear Undo expired.";
          this.scheduleTrafficUndoExpiry();
        },
        Math.max(0, expiry - Date.now()),
      );
    }
  }
  // Show in Traffic keeps the dialog mounted for Back to capture details.
  private refreshNetlogLinks(): void {
    if (this.metadataOpen && this.metadataDetails.netlog) {
      this.metadataEventBrowser?.requestLinksChanged();
    }
  }

  async removeUnselectedTraffic(): Promise<void> {
    if (this.removingTraffic) {
      return;
    }
    await this.beginTrafficRemoval();
    this.closePopover(this.trafficMenu, this.trafficTable);
    try {
      const removed = await invoke<string[]>("remove_unselected_traffic_entries", {
        ids: [...this.trafficSelection.ids],
      });
      if (!removed.length) {
        this.diagnostic =
          "No removable unselected entries. Open or connecting WebSockets were kept. Use Cancel request to stop a selected connection.";
        return;
      }
      const removedIds = new Set(removed);
      this.refreshNetlogLinks();
      this.pushTrafficUndo({ ids: removed });
      this.trafficUndoText = `Removed ${removed.length} ${removed.length === 1 ? "entry" : "entries"} from Traffic.`;
      if (this.selectedSessionId && removedIds.has(this.selectedSessionId)) {
        this.inspectionGeneration++;
        this.selectedSessionId = null;
        this.selectedDetail = null;
        this.$emit("selection-changed", null);
      }
      this.queryRevision++;
      await this.refreshSessions(undefined, true);
      this.updateTrafficSelection();
    } catch (error: unknown) {
      this.diagnostic = "Traffic removal failed: " + describeError(error);
    } finally {
      this.removingTraffic = false;
    }
  }
  async removeSelectedTraffic(): Promise<void> {
    await this.removeTrafficEntries([...this.trafficSelection.ids]);
  }
  async redoTrafficRemoval(): Promise<void> {
    const action = this.trafficRedo.at(-1);
    if (action) {
      await this.removeTrafficEntries(action.ids, true, action.clearUndoSeconds);
    }
  }
  private removalRevision = 0;
  private async beginTrafficRemoval(): Promise<void> {
    this.removalRevision++;
    this.removingTraffic = true;
    const active = (this.getRootNode() as ShadowRoot).activeElement;
    // Disabling a focused button drops keyboard events outside Traffic. Keep
    // Escape and newer navigation available while its command is pending.
    if (
      active === this.trafficClearButton ||
      active === this.trafficUndoButton ||
      active === this.trafficRedoButton
    ) {
      await this.focusTraffic();
    }
  }
  private async removeTrafficEntries(
    ids: string[],
    redo = false,
    clearUndoSeconds?: number | null,
  ): Promise<void> {
    if (this.removingTraffic || !ids.length) {
      return;
    }
    await this.beginTrafficRemoval();
    const removal = this.removalRevision;
    const order = this.virtualList.ids;
    const index = this.virtualList.indexes.get(this.trafficSelection.focused ?? "") ?? 0;
    const selection = this.trafficSelectionRevision,
      inspection = this.inspectionGeneration;
    this.closePopover(this.trafficMenu, this.trafficTable);
    const root = this.getRootNode() as ShadowRoot,
      returnFocus = root.activeElement;
    const mayRestoreFocus = () =>
      root.activeElement === returnFocus ||
      (!returnFocus?.isConnected &&
        (!root.activeElement || root.activeElement === this.trafficTable));
    try {
      const {
        ids: removed,
        suspendedNetlogs,
        undoExpiresAt,
      } = clearUndoSeconds === undefined
        ? {
            ids: await invoke<string[]>("remove_traffic_entries", { ids, restore: false }),
            suspendedNetlogs: [],
            undoExpiresAt: null,
          }
        : await invoke<{
            ids: string[];
            suspendedNetlogs: string[];
            undoExpiresAt: number | null;
          }>("redo_traffic_clear", { ids, timed: clearUndoSeconds !== null });
      if (redo) {
        this.trafficRedo = this.trafficRedo.slice(0, -1);
      }
      if (!removed.length) {
        this.diagnostic =
          "No entries were removed. Open or connecting WebSockets were kept. Use Cancel request to stop a selected connection.";
        return;
      }
      const removedIds = new Set(removed);
      const expiresAt = undoExpiresAt ?? undefined;
      const undoExpired = expiresAt !== undefined && expiresAt <= Date.now();
      if (!undoExpired) {
        this.pushTrafficUndo({ ids: removed, clearUndoSeconds, expiresAt }, !redo);
      }
      this.trafficUndoText =
        `Removed ${removed.length} ${removed.length === 1 ? "entry" : "entries"} from Traffic.` +
        (undoExpired ? " Clear Undo expired." : "");
      if (clearUndoSeconds !== undefined) {
        this.dismissClearedRequestDetails(removedIds);
        const pendingMetadata = this.claimPendingTraceMetadata();
        this.invalidateTraceMetadataReads();
        this.updateCaptureEventAvailability(suspendedNetlogs, false);
        await this.refreshTraceMetadataAfterRemoval(pendingMetadata);
      } else {
        this.refreshNetlogLinks();
      }
      this.queryRevision++;
      await this.refreshSessions(undefined, true);
      if (selection !== this.trafficSelectionRevision || inspection !== this.inspectionGeneration) {
        this.updateTrafficSelection();
        if (this.selectedSessionId && removedIds.has(this.selectedSessionId)) {
          this.inspectionGeneration++;
          this.selectedSessionId = null;
          this.selectedDetail = null;
          this.$emit("selection-changed", null);
        }
        return;
      }
      const restoreFocus = mayRestoreFocus();
      if (redo) {
        const focused =
          this.trafficSelection.focused ?? this.trafficSelection.ids.values().next().value;
        if (focused) {
          this.trafficSelection.focused = focused;
          this.trafficSelection.anchor ??= focused;
        }
        this.updateTrafficSelection();
        const revision = this.trafficSelectionRevision;
        let generation = this.inspectionGeneration;
        if (this.selectedSessionId && removedIds.has(this.selectedSessionId)) {
          if (focused) {
            const pending = this.inspectTraffic(
              focused,
              false,
              () => this.trafficSelectionRevision === revision,
            );
            generation = this.inspectionGeneration;
            await pending;
          } else {
            generation = ++this.inspectionGeneration;
            this.selectedSessionId = null;
            this.selectedDetail = null;
            this.$emit("selection-changed", null);
          }
        }
        if (
          restoreFocus &&
          !returnFocus?.isConnected &&
          this.trafficSelectionRevision === revision &&
          this.inspectionGeneration === generation &&
          mayRestoreFocus()
        ) {
          if (focused) {
            root.getElementById("session-" + focused)?.focus({ preventScroll: true });
          } else {
            await this.focusTraffic();
          }
        }
        return;
      }
      this.clearTrafficSelection();
      const next =
        order.slice(index).find((id) => !removedIds.has(id) && this.virtualList.indexes.has(id)) ??
        order
          .slice(0, index)
          .reverse()
          .find((id) => !removedIds.has(id) && this.virtualList.indexes.has(id));
      if (next) {
        this.trafficSelection.replace(next);
        this.updateTrafficSelection();
        const revision = this.trafficSelectionRevision;
        await this.inspectTraffic(next, false, () => this.trafficSelectionRevision === revision);
        if (restoreFocus && this.trafficSelectionRevision === revision && mayRestoreFocus()) {
          root.getElementById("session-" + next)?.focus({ preventScroll: true });
        }
      } else {
        this.inspectionGeneration++;
        this.selectedSessionId = null;
        this.selectedDetail = null;
        this.$emit("selection-changed", null);
        this.removingTraffic = false;
        await this.$whenRendered();
        if (restoreFocus && removal === this.removalRevision && mayRestoreFocus()) {
          this.trafficUndoButton.focus();
        }
      }
    } catch (error: unknown) {
      this.diagnostic = "Traffic removal failed: " + describeError(error);
    } finally {
      if (removal === this.removalRevision) {
        this.removingTraffic = false;
      }
    }
  }
  async undoTrafficRemoval(): Promise<void> {
    this.trafficUndo = this.trafficUndo.filter(
      (action) => !action.expiresAt || action.expiresAt > Date.now(),
    );
    const action = this.trafficUndo.at(-1);
    if (!action || this.removingTraffic) {
      return;
    }
    await this.beginTrafficRemoval();
    const active = (this.getRootNode() as ShadowRoot).activeElement;
    if (
      !this.timelineMode &&
      active instanceof HTMLElement &&
      this.trafficTable.contains(active) &&
      active.closest("tr[data-session-id]")
    ) {
      // Backend notifications can recycle this row before Undo returns. Start
      // tracking newer user focus after our own handoff to the stable table.
      this.trafficTable.focus({ preventScroll: true });
    }
    const selection = this.trafficSelectionRevision,
      inspection = this.inspectionGeneration;
    let focus = this.trackNavigationFocus();
    const scrollInput = this.trackListScrollInput();
    try {
      const { ids: restored, restoredNetlogs } = await invoke<{
        ids: string[];
        restoredNetlogs: string[];
      }>("undo_traffic_removal", { ids: action.ids });
      this.trafficUndo = this.trafficUndo.slice(0, -1);
      this.scheduleTrafficUndoExpiry();
      if (
        action.clearUndoSeconds !== undefined ||
        restoredNetlogs.length ||
        !this.traceMetadataRows.length
      ) {
        const pendingMetadata = this.claimPendingTraceMetadata();
        this.invalidateTraceMetadataReads();
        this.updateCaptureEventAvailability(restoredNetlogs, true);
        await this.refreshTraceMetadataAfterRemoval(pendingMetadata);
      }
      if (restored.length) {
        this.refreshNetlogLinks();
        this.trafficRedo = [
          ...this.trafficRedo.slice(-19),
          { ids: restored, clearUndoSeconds: action.clearUndoSeconds },
        ];
      }
      this.trafficUndoText = this.trafficUndo.length
        ? "Earlier removals can also be undone."
        : this.trafficRedo.length
          ? "Traffic entries restored."
          : "";
      this.queryRevision++;
      await this.refreshSessions(undefined, true);
      this.diagnostic =
        restored.length === action.ids.length
          ? "Traffic entries restored."
          : `${restored.length} entries restored; others were evicted after removal.`;
      if (
        !this.isConnected ||
        selection !== this.trafficSelectionRevision ||
        inspection !== this.inspectionGeneration ||
        !focus.unchanged() ||
        scrollInput.changed()
      ) {
        this.updateTrafficSelection();
        return;
      }
      this.trafficSelection.ids = new Set(restored);
      const id = restored.find((id) => this.virtualList.indexes.has(id));
      this.trafficSelection.focused = id ?? null;
      this.trafficSelection.anchor = id ?? null;
      this.updateTrafficSelection();
      if (id) {
        // Leave the old row before virtualization removes it; keep tracking later focus changes.
        focus.dispose();
        if (!this.timelineMode) {
          this.trafficTable.focus({ preventScroll: true });
        }
        focus = this.trackNavigationFocus();
        const revision = this.trafficSelectionRevision,
          current = () =>
            this.trafficSelectionRevision === revision &&
            this.selectedSessionId === id &&
            focus.unchanged() &&
            !scrollInput.changed();
        const pending = this.inspectTraffic(id, false, current),
          generation = this.inspectionGeneration;
        await pending;
        if (
          this.isConnected &&
          this.inspectionGeneration === generation &&
          this.selectedSessionId === id &&
          this.selectedDetail?.id !== id &&
          !current()
        ) {
          // New navigation can cancel revealing a cold row. Complete the same
          // inspected request without restoring selection, viewport, or focus.
          await this.refreshInspection();
        }
        if (current() && this.inspectionGeneration === generation) {
          if (this.timelineMode) {
            await this.timeline.reveal(id);
          } else {
            (this.getRootNode() as ShadowRoot)
              .getElementById("session-" + id)
              ?.focus({ preventScroll: true });
          }
        }
      }
    } catch (error: unknown) {
      this.diagnostic = "Traffic Undo failed: " + describeError(error);
    } finally {
      focus.dispose();
      scrollInput.dispose();
      this.removingTraffic = false;
    }
  }
  private async inspectSession(session: SessionSummary, retainSelection = false): Promise<void> {
    if (!retainSelection) {
      this.trafficSelection.replace(session.id);
      this.updateTrafficSelection();
    }
    const generation = this.beginInspection(session.id, session);
    await this.loadInspection(session, generation);
  }
  private beginInspection(id: string, session?: SessionSummary): number {
    const generation = ++this.inspectionGeneration;
    this.selectedSessionId = id;
    this.selectedDetail = null;
    this.followLatest = false;
    this.renderFollowState();
    this.setInspectionSummary(session);
    this.reuseDisabled = true;
    this.reuseTitle = "Loading response…";
    this.matchedRuleId = "";
    this.$emit("selection-changed", null);
    return generation;
  }
  private setInspectionUrl(text: string, previewBoundary = ""): void {
    this.selectedUrlText = text;
    this.previewUrlBoundary = previewBoundary;
    this.urlSource =
      previewBoundary && this.selectedSessionId
        ? { kind: "url", id: this.selectedSessionId, boundary: previewBoundary }
        : null;
    this.selectedUrlTitle = previewBoundary ? "Show URL preview" : "Show full URL";
  }
  private setInspectionSummary(session?: SessionSummary): void {
    this.inspectionSummaryId = session?.id ?? "";
    this.selectedMethodText = session?.method ?? "…";
    this.setInspectionUrl(
      session?.url ?? "Loading request…",
      session?.urlTruncated ? "original" : "",
    );
    this.selectedStatusText = session ? statusText(session) : "Loading…";
    this.selectedTone = session ? statusTone(session) : "";
  }
  private async inspectTraffic(
    id: string,
    focus = false,
    current: () => boolean = () => true,
  ): Promise<void> {
    const generation = this.beginInspection(id, this.rowCache.get(id));
    const valid = () =>
      generation === this.inspectionGeneration &&
      this.selectedSessionId === id &&
      this.isConnected &&
      current();
    try {
      const row = await this.revealCurrent(id, focus, valid);
      if (!row || !valid()) {
        return;
      }
      this.setInspectionSummary(row);
      await this.loadInspection(row, generation);
    } catch (error: unknown) {
      if (valid()) {
        this.diagnostic = "Inspector unavailable: " + describeError(error);
      }
    }
  }
  private async loadInspection(session: SessionSummary, generation: number): Promise<void> {
    try {
      const detail = await loadSessionDetail(session.id, session.terminal === "completed");
      if (generation !== this.inspectionGeneration || !this.isConnected) {
        return;
      }
      this.applyDetail(detail, session);
    } catch (error: unknown) {
      if (generation === this.inspectionGeneration) {
        this.diagnostic = "Inspector unavailable: " + describeError(error);
      }
    }
  }
  private applyDetail(detail: SessionDetail, row?: SessionSummary | null): void {
    this.scriptDetails = (detail.scriptReports ?? []).map((report) => ({
      label: `${report.script} · ${report.phase}`,
      exception: report.exception,
      logs: report.logs,
      detailsOmitted: report.detailsOmitted,
    }));
    if (detail.id !== this.selectedDetail?.id || (!this.selectedDetail?.stream && detail.stream)) {
      this.streamPanel = !!detail.stream;
    }
    if (row !== undefined) {
      this.inspectorContextRow = row?.id === detail.id ? row : null;
    }
    this.selectedDetail = detail;
    this.updateNetlogActions();
    this.prepareInspectorContext(false);
    this.scheduleTrafficClock();
    this.previewPageAvailable =
      !detail.requests.some(
        (head) => head.boundary === "client-request" && head.requestTarget === "*",
      ) &&
      detail.storedBodies.some(
        (body) =>
          body.boundary === "client-response" &&
          body.availability === "complete" &&
          (body.mediaType === "text/html" || body.mediaType === "application/xhtml+xml"),
      );
    const reusable = clientResponseSource(detail) !== null;
    const status =
      detail.responses.find((head) => head.boundary === "client-response")?.status ?? null;
    const responseStatus = {
      status,
      terminal: detail.terminalState,
      browserCached: detail.browserCached === true,
    };
    this.selectedStatusText = statusText(responseStatus);
    this.selectedTone = statusTone(responseStatus);
    this.reuseDisabled = !reusable;
    this.reuseTitle = reusable
      ? "Create a rule from this response"
      : autoResponseUnavailableReason(detail);
    this.matchedRuleId = detail.traceId ? "" : (detail.autoResponse?.ruleId ?? "");
    this.matchedRuleLabel = detail.autoResponse
      ? "Show " + detail.autoResponse.ruleName
      : "Show matched rule";
    this.$emit("selection-changed", { sessionId: detail.id, detail, reusable });
  }
  private async refreshInspection(): Promise<void> {
    this.inspectionAgain = true;
    if (this.liveInspection) {
      return this.liveInspection;
    }
    this.liveInspection = (async () => {
      while (this.inspectionAgain && this.isConnected && this.selectedSessionId) {
        this.inspectionAgain = false;
        const generation = this.inspectionGeneration;
        try {
          const id = this.selectedSessionId;
          const [detail, row] = await Promise.all([
            invoke<SessionDetail>("session_detail", { id }),
            this.loadInspectorContext(id),
          ]);
          if (
            generation === this.inspectionGeneration &&
            this.isConnected &&
            this.selectedSessionId === id
          ) {
            this.applyDetail(detail, row);
          }
        } catch (error: unknown) {
          if (generation === this.inspectionGeneration) {
            this.diagnostic = "Inspector update unavailable: " + describeError(error);
          }
        }
      }
    })();
    try {
      await this.liveInspection;
    } finally {
      this.liveInspection = null;
    }
  }
  beginTextEditFromSelected(): void {
    if (this.viewerMode || !this.selectedDetail || !this.selectedSessionId) {
      return;
    }
    this.$emit("response-text-request", {
      sessionId: this.selectedSessionId,
      detail: structuredClone(this.selectedDetail),
      reusable: false,
    } satisfies SelectedResponse);
  }
  async beginRuleFromSelected(kind: TrafficRuleKind, inspected = false): Promise<void> {
    const id = this.actionSource(inspected);
    if (this.viewerMode || !id) {
      return;
    }
    try {
      const detail =
        this.selectedDetail?.id === id
          ? structuredClone(this.selectedDetail)
          : await loadSessionDetail(id, false);
      if (
        detail.requests.find((head) => head.boundary === "client-request")?.requestTarget === "*"
      ) {
        this.diagnostic = asteriskRuleUnavailable;
        return;
      }
      this.$emit("traffic-rule-request", {
        kind,
        source: { sessionId: id, detail, reusable: false },
      } satisfies TrafficRuleRequest);
    } catch (error: unknown) {
      this.diagnostic = "Rule source unavailable: " + describeError(error);
    }
  }
  beginAutoResponseFromSelected(): void {
    if (!this.reuseDisabled && this.selectedDetail && this.selectedSessionId) {
      this.$emit("autoresponse-request", {
        sessionId: this.selectedSessionId,
        detail: this.selectedDetail,
      });
    }
  }
  async revealSession(
    id: string,
    canFocus: () => boolean = () => true,
    canApply: () => boolean = () => true,
  ): Promise<boolean> {
    window.clearTimeout(this.searchTimer);
    if (this.pendingHeaderSearch) {
      this.pendingHeaderSearch = null;
      this.headerSearchMessage = "";
    }
    const focus = this.trackNavigationFocus(),
      restoreFocus = () => focus.unchanged() && canFocus();
    let inspection = this.inspectionGeneration,
      selection = this.trafficSelectionRevision,
      revision = ++this.queryRevision;
    const current = () =>
      revision === this.queryRevision &&
      this.isConnected &&
      canApply() &&
      inspection === this.inspectionGeneration &&
      selection === this.trafficSelectionRevision;
    try {
      const view = await this.queryTrafficView(
        { ...this.headerProjection(), sort: this.sort, focusId: id },
        current,
      );
      if (!current()) {
        this.releaseView(view);
        return false;
      }
      this.incidentWindow = null;
      this.incidentWindowLabel = "";
      this.incidentReturn = null;
      // Discard live queries started with the old filters while the source page was loading.
      revision = ++this.queryRevision;
      const filtered = this.filterCount > 0 || this.searchText.length > 0;
      if (this.searchOperation) {
        void invoke("cancel_traffic_search", { operationId: this.searchOperation }).catch(() => {});
        this.searchOperation = "";
        this.searchingTraffic = false;
      }
      this.searchResultId = null;
      this.searchMatchIds = [];
      this.contentSearchActive = false;
      this.contentSearchStatus = "";
      this.contentSearchCoverage = "";
      this.contentSearchLabel = "";
      this.contentMatchCount = 0;
      this.filters = [];
      this.filterGroups = [];
      this.fetchDestinations = [];
      this.setHeaderSearch(null);
      this.searchText = "";
      this.liveFilter = "";
      window.clearTimeout(this.searchTimer);
      this.searchInput.value = "";
      this.followLatest = false;
      this.closeMatches();
      await this.applyView(view);
      if (!current()) {
        return false;
      }
      this.queryLoaded = true;
      this.queryError = "";
      this.renderSessionState();
      this.renderFollowState();
      await this.$whenRendered();
      if (!current()) {
        return false;
      }
      this.measurePinnedColumns();
      if (this.timelineMode) {
        this.trafficSelection.replace(id);
        this.updateTrafficSelection();
        const pending = this.inspectTimelineRequest(id);
        inspection = this.inspectionGeneration;
        selection = this.trafficSelectionRevision;
        await pending;
        if (!current() || this.selectedSessionId !== id) {
          return true;
        }
        await this.refreshTimeline();
        if (!current() || this.selectedSessionId !== id) {
          return true;
        }
        if (this.timelineMode) {
          await this.$whenRendered();
          if (!current() || !this.timelineMode || this.selectedSessionId !== id) {
            return true;
          }
          await this.timeline.resetRange();
          await this.timeline.$whenRendered();
          if (
            current() &&
            this.timelineMode &&
            !this.inspectorExpanded &&
            this.selectedSessionId === id &&
            restoreFocus()
          ) {
            await this.timeline.reveal(id);
          }
        }
      } else {
        const row = await this.revealCurrent(id, false, current);
        if (!current()) {
          return false;
        }
        if (!row) {
          throw new Error("This request is no longer in Traffic.");
        }
        const pending = this.inspectSession(row);
        inspection = this.inspectionGeneration;
        selection = this.trafficSelectionRevision;
        await pending;
      }
      if (!current() || this.selectedSessionId !== id) {
        return true;
      }
      const element = (this.getRootNode() as ShadowRoot).getElementById("session-" + id);
      if (restoreFocus()) {
        if (this.inspectorExpanded) {
          this.inspectorExpandButton.focus({ preventScroll: true });
        } else if (!this.timelineMode) {
          element?.scrollIntoView({ block: "nearest" });
          element?.focus({ preventScroll: true });
        }
      }
      if (filtered) {
        this.diagnostic = "Traffic filters cleared to reveal the request.";
      }
      return true;
    } catch (error: unknown) {
      if (!current()) {
        return false;
      }
      this.showNotice("Request unavailable", describeError(error), null, null);
      return false;
    } finally {
      focus.dispose();
    }
  }
  showMatchedAutoResponse(): void {
    if (this.matchedRuleId) {
      this.$emit("matched-rule-request", this.matchedRuleId);
    }
  }
  async copyUrl(): Promise<void> {
    const id = this.selectedSessionId;
    if (!id || this.inspectionSummaryId !== id) {
      this.diagnostic = "The request URL is still loading.";
      return;
    }
    const generation = this.inspectionGeneration;
    const current = () =>
      this.isConnected && generation === this.inspectionGeneration && this.selectedSessionId === id;
    const boundary = this.previewUrlBoundary;
    try {
      const url = boundary
        ? await invoke<string>("copy_message_url", { id, boundary })
        : this.selectedUrlText;
      if (!current()) {
        return;
      }
      await navigator.clipboard.writeText(url);
      if (current()) {
        this.diagnostic = "URL copied.";
      }
    } catch {
      if (current()) {
        this.diagnostic = boundary
          ? "The full URL could not be copied. The displayed URL is shortened."
          : "Select the URL and use Copy.";
      }
    }
  }
  async replaySelected(inspected = false): Promise<void> {
    this.trafficMenu.hidePopover();
    const id = this.actionSource(inspected);
    if (!id) {
      return;
    }
    try {
      const detail =
        this.selectedDetail?.id === id ? this.selectedDetail : await loadSessionDetail(id, false);
      const request =
        detail.requests.find((head) => head.boundary === "client-request") ?? detail.requests[0];
      if (request?.requestTarget === "*") {
        this.diagnostic = "Use Copy as cURL to send this request with its asterisk target.";
        return;
      }
      this.$emit("replay-request", detail);
    } catch (error: unknown) {
      this.diagnostic = "Replay source unavailable: " + describeError(error);
    }
  }

  async copyRequest(format: RequestCommandFormat, inspected = false): Promise<void> {
    if (this.commandBusy || !this.selectedSessionId) {
      return;
    }
    this.trafficMenu.hidePopover();
    this.commandBusy = true;
    const id = this.actionSource(inspected);
    if (!id) {
      this.commandBusy = false;
      return;
    }
    this.commandSourceId = id;
    this.commandFormat = format;
    this.commandTitle = format === "powershell" ? "Copy as PowerShell (5.1 and 7)" : "Copy as cURL";
    this.commandText = "";
    this.commandPreview.value = "";
    this.commandNotices = [];
    this.commandFileRequired = false;
    this.commandStatus = "Preparing command…";
    this.diagnostic = this.commandStatus;
    try {
      const result = await invoke<RequestCommand>("request_command", {
        id,
        format: this.commandFormat,
      });
      if (!this.isConnected) {
        return;
      }
      this.setCommand(result);
      const copied = await this.copyCommand();
      if (result.bodyFileRequired || !copied) {
        this.commandDialog.showModal();
      } else {
        this.diagnostic =
          this.commandTitle.replace("Copy as", "").trim() +
          " command copied." +
          (result.notices.length ? " " + result.notices.join(" ") : "");
      }
    } catch (error: unknown) {
      this.diagnostic = "Could not generate command: " + describeError(error);
    } finally {
      this.commandBusy = false;
    }
  }
  private setCommand(result: RequestCommand): void {
    this.commandText = result.text;
    this.commandPreview.value = result.text;
    this.commandNotices = result.notices.map((text, index) => ({ id: String(index), text }));
    this.commandFileRequired = result.bodyFileRequired;
    this.commandFileAvailable = result.bodyFileAvailable;
  }
  async copyCommand(): Promise<boolean> {
    try {
      await navigator.clipboard.writeText(this.commandText);
      this.commandStatus = this.commandFileRequired
        ? "Command copied. Supply the body file before running it."
        : "Command copied. Run it yourself when ready.";
      return true;
    } catch {
      this.commandStatus = "Clipboard access failed. Select and copy the command below.";
      return false;
    }
  }
  async saveRequestBody(): Promise<void> {
    if (this.commandBusy) {
      return;
    }
    this.commandBusy = true;
    this.commandStatus = "Choose where to save the complete request body…";
    try {
      const result = await invoke<RequestCommand | null>("save_request_body", {
        id: this.commandSourceId,
        format: this.commandFormat,
      });
      if (!this.isConnected) {
        return;
      }
      if (result) {
        this.setCommand(result);
        const copied = await this.copyCommand();
        this.commandStatus = copied
          ? "Request body saved. Updated command copied."
          : "Request body saved. Clipboard access failed; copy the command below.";
      } else {
        this.commandStatus = "Save canceled. The command still needs a body path.";
      }
    } catch (error: unknown) {
      this.commandStatus = "Request body could not be saved: " + describeError(error);
    } finally {
      this.commandBusy = false;
    }
  }
  closeCommand(): void {
    this.commandDialog.close();
  }
  async copySelectedUrl(inspected = false): Promise<void> {
    const id = this.actionSource(inspected);
    if (!id) {
      return;
    }
    const current = () => this.isConnected && this.actionSource(inspected) === id;
    try {
      const detail = await invoke<SessionDetail>("session_detail", { id });
      if (!current()) {
        return;
      }
      const boundary = detail.requests[0]?.boundary ?? "client-request";
      const url = await invoke<string>("copy_message_url", { id, boundary });
      if (!current()) {
        return;
      }
      await navigator.clipboard.writeText(url);
      if (current()) {
        this.diagnostic = "URL copied.";
      }
    } catch (error: unknown) {
      if (current()) {
        this.diagnostic = "URL could not be copied: " + describeError(error);
      }
    }
  }
  async copyRequestSummary(inspected = false): Promise<void> {
    const id = this.actionSource(inspected);
    if (!id) {
      return;
    }
    try {
      const detail = await invoke<SessionDetail>("session_detail", { id });
      const head =
          detail.requests.find((head) => head.boundary === "client-request") ?? detail.requests[0],
        response = detail.responses.find((head) => head.boundary === "client-response");
      const trace = detail.traceId
        ? (await invoke<TraceMetadata[]>("trace_metadata_list")).find(
            (trace) => trace.id === detail.traceId,
          )
        : null;
      const row = this.sessions.find((row) => row.id === id);
      const outcome =
        detail.terminalState === "cancelled"
          ? statusText({ status: response?.status ?? null, terminal: detail.terminalState })
          : response?.status != null
            ? "HTTP " + response.status
            : (detail.savedEvidence?.["NetLog completion"] ?? stateText(detail.terminalState));
      const duration = row?.durationMs == null ? "" : ` · ${row.durationMs} ms`;
      const target =
        head?.requestTarget === "*" ? `* · ${head.target ?? ""}` : (head?.target ?? "");
      await navigator.clipboard.writeText(
        `${head?.method ?? "Request"} ${target}\n${outcome}${duration}\nRequest #${detail.requestNumber} in this workspace\n${trace ? "Capture: " + trace.name : "Live traffic"}`,
      );
      this.diagnostic = "Request summary copied.";
    } catch (error: unknown) {
      this.diagnostic = "Request summary could not be copied: " + describeError(error);
    }
  }
  async copyRequestSource(): Promise<void> {
    this.trafficMenu.hidePopover();
    const id = this.timingId;
    if (!id) {
      return;
    }
    try {
      const detail = await invoke<SessionDetail>("session_detail", { id });
      const traces = detail.traceId ? await invoke<TraceMetadata[]>("trace_metadata_list") : [];
      const trace = traces.find((trace) => trace.id === detail.traceId);
      const text =
        "Workspace request " +
        detail.requestNumber +
        " (workspace-local)\n" +
        (trace ? "Capture: " + trace.name + "\nPath: " + trace.path + "\n" : "Live traffic\n") +
        "Request ID: " +
        (detail.originalId ?? detail.id) +
        (detail.originalRequestNumber
          ? "\nOriginal number: " +
            detail.originalRequestNumber +
            " (" +
            detail.originalRequestNumberProvenance +
            ")"
          : "") +
        "\n" +
        (detail.requests[0]?.target ?? "");
      await navigator.clipboard.writeText(text);
      this.timingStatus = "Source details copied.";
    } catch (error: unknown) {
      this.timingStatus = "Source details could not be copied: " + describeError(error);
    }
  }
  async copyAllHeaders(inspected = false): Promise<void> {
    if (!this.selectedSessionId || this.commandBusy) {
      return;
    }
    this.trafficMenu.hidePopover();
    this.commandBusy = true;
    try {
      const id = this.actionSource(inspected);
      if (!id) {
        return;
      }
      const text = await invoke<string>("copy_all_headers", { id });
      await navigator.clipboard.writeText(text);
      this.diagnostic = "Request and response headers copied.";
    } catch (error: unknown) {
      this.diagnostic = "Headers could not be copied: " + describeError(error);
    } finally {
      this.commandBusy = false;
    }
  }
  private startFollowingLatest(): void {
    this.scrollGeneration++;
    this.inspectionGeneration++;
    // Pending scroll events from older navigation must see the bottom position
    // before following starts, including while the refreshed query is loading.
    this.sessionScroller.scrollTop = this.sessionScroller.scrollHeight;
    this.latestScrollTop = this.sessionScroller.scrollTop;
    this.followLatest = true;
    this.sort = { column: "request-number", direction: "ascending" };
    this.sortLabel = "Request order";
    this.rebuildColumns();
    this.renderFollowState();
  }
  async resumeLatest(): Promise<void> {
    this.startFollowingLatest();
    this.queryRevision++;
    await this.refreshSessions(undefined, true);
    if (this.selectedSessionId && !this.selectedDetail) {
      await this.refreshInspection();
    }
  }
  private renderSessionState(): void {
    const state = this.pending || this.lifecycle;
    const labels: Record<string, string> = {
      stopped: "Proxy stopped.",
      running: "Proxy running.",
      draining: "Finishing active requests.",
      starting: "Starting proxy.",
      stopping: "Stopping proxy.",
      failed: "Proxy failed.",
    };
    const empty =
      this.filterCount || this.liveFilter || this.contentSearchActive
        ? this.contentSearchActive
          ? "No matching traffic in this search snapshot. Adjust filters or search again."
          : this.viewerMode
            ? "No matching saved traffic. Adjust filters or import another capture."
            : this.lifecycle !== "running" && this.lifecycle !== "draining"
              ? "No matching traffic. Adjust or clear your filters."
              : "No matching traffic. New matches appear automatically; adjust or clear filters."
        : this.viewerMode
          ? this.traceMetadataRows.length
            ? "No HTTP requests available in Traffic."
            : "Import a saved capture to view traffic."
          : state === "running"
            ? "Waiting for traffic. Make a request through the proxy."
            : state === "stopped"
              ? "Start the proxy to capture traffic."
              : "No exchanges captured.";
    this.emptyTrafficText = empty;
    const summary =
      this.queryError ||
      this.watchError ||
      (!this.queryLoaded
        ? "Loading captured traffic…"
        : this.totalMatched
          ? this.totalMatched.toLocaleString() + " traffic entries."
          : empty);
    this.sessionText = this.viewerMode
      ? this.queryError ||
        this.watchError ||
        (!this.queryLoaded
          ? "Loading saved traffic…"
          : this.totalMatched
            ? this.totalMatched.toLocaleString() + " saved entries."
            : empty)
      : (labels[state] ?? "Proxy status unavailable.") + " " + summary;
    this.sessionKind =
      this.queryError || this.watchError || state === "failed"
        ? "error"
        : !this.queryLoaded || this.pending || state === "stopping"
          ? "progress"
          : state === "running"
            ? "success"
            : "neutral";
  }
  private renderFollowState(): void {
    const capturing = this.lifecycle === "running" && !this.pending;
    const held = "Auto-scroll paused";
    this.followText = this.viewerMode
      ? "Showing saved traffic"
      : this.followLatest
        ? capturing
          ? "Following live traffic"
          : "Showing captured traffic"
        : held + " · " + (capturing ? "capture continues" : "showing captured traffic");
  }
  showCapturedPage(): void {
    this.clearSavedDemoWarning();
    this.trafficMenu.hidePopover();
    const detail = this.selectedDetail;
    if (!detail || !this.previewPageAvailable || this.previewPageBusy) {
      return;
    }
    this.rememberPreviewFocus();
    this.previewRequestSetId = "";
    this.previewPageReference = undefined;
    this.closePopover(this.requestActionsMenu, this.actionsButton);
    this.previewContextRevision++;
    this.previewContextBusy = false;
    this.previewDocumentChoices = [];
    this.previewDocumentNote = "";
    this.previewPageSourceSessionId = detail.id;
    this.previewReusesScene = false;
    this.previewSourceLabel = null;
    this.previewPageMode = "captured";
    this.previewDraftExcluded = false;
    this.$emit("preview-options-request", undefined);
    void this.loadPreviewRules();
    this.previewPageId = detail.id;
    this.previewPageUrl =
      detail.requests.find((head) => head.boundary === "client-request")?.target ?? "";
    this.previewPageGeneration++;
    this.previewPageStatus = "";
    this.previewPageScope = "original-trace";
    this.previewPageScripts.checked = false;
    this.previewPageDialog.showModal();
  }
  async loadPreviewRules(): Promise<void> {
    const generation = ++this.previewChoicesGeneration,
      requestedRule = this.requestedPreviewRule,
      latest = this.requestedPreviewVariantLatest;
    let variant = this.requestedPreviewVariant;
    this.requestedPreviewRule = null;
    this.requestedPreviewVariant = undefined;
    this.requestedPreviewVariantLatest = false;
    this.previewVariantSelection = variant;
    this.previewVariantLocked = Boolean(variant);
    this.previewRules = [];
    this.previewRulesError = "";
    this.previewRuleSummary = "";
    this.previewRulesGeneration = undefined;
    if (this.viewerMode) {
      return;
    }
    this.previewRulesBusy = true;
    try {
      const status = await invoke<AutomationStatus>("automation_status");
      if (generation !== this.previewChoicesGeneration || !this.previewPageDialog.open) {
        return;
      }
      this.previewRulesGeneration = status.generation;
      if (variant && latest) {
        const selection = variant,
          set = status.responseSets?.find((set) => set.id === selection.experimentId),
          revision = selection.variantId
            ? set?.versions.find((version) => version.id === selection.variantId)?.revision
            : set?.revision;
        if (revision) {
          variant = { ...selection, revision };
        }
        this.previewVariantSelection = variant;
      }
      const selection = variant;
      const selectedSet = selection
        ? status.responseSets?.find((set) => set.id === selection.experimentId)
        : undefined;
      const snapshot = selection?.variantId
        ? selectedSet?.versions.find((version) => version.id === selection.variantId)
        : selectedSet;
      const variantRules =
        selectedSet?.incarnation === selection?.incarnation &&
        snapshot?.revision === selection?.revision
          ? snapshot?.rules
          : undefined;
      if (variant && !variantRules) {
        throw new Error("The selected saved response set is unavailable.");
      }
      this.previewRules = (variantRules ?? status.rules)
        .filter((rule) => rule.request.responseAsset)
        .sort((a, b) => a.priority - b.priority || (a.id < b.id ? -1 : a.id > b.id ? 1 : 0))
        .map((rule) => ({
          id: rule.id,
          name: rule.displayName ?? rule.id,
          included: variant
            ? rule.enabled !== false
            : requestedRule
              ? rule.id === requestedRule
              : rule.enabled !== false,
          state: variant
            ? "Saved response set"
            : rule.enabled
              ? "Enabled for live traffic"
              : "Disabled for live traffic",
        }));
      this.requestedPreviewRule = null;
      this.updatePreviewRuleSummary();
    } catch (error: unknown) {
      if (generation === this.previewChoicesGeneration) {
        this.previewRulesError = "Saved rules could not be loaded: " + describeError(error);
      }
    } finally {
      if (generation === this.previewChoicesGeneration) {
        this.previewRulesBusy = false;
      }
    }
  }
  setPreviewMode(event: Event): void {
    this.previewPageStatus = "";
    this.previewPageMode = (event.currentTarget as HTMLSelectElement).value;
  }
  setPreviewRule(id: string, event: Event): void {
    if (this.previewVariantSelection) {
      return;
    }
    this.previewPageStatus = "";
    this.previewRules = this.previewRules.map((row) =>
      row.id === id ? { ...row, included: (event.currentTarget as HTMLInputElement).checked } : row,
    );
    this.updatePreviewRuleSummary();
  }
  excludePreviewDraft(event: Event): void {
    this.previewPageStatus = "";
    this.previewDraftExcluded = (event.currentTarget as HTMLInputElement).checked;
  }
  private updatePreviewRuleSummary(): void {
    const selected = this.previewRules.filter((row) => row.included);
    this.previewRuleSummary =
      selected.length +
      " selected" +
      (selected.length
        ? ": " +
          selected
            .slice(0, 3)
            .map((row) => (row.name.length > 90 ? row.name.slice(0, 89) + "…" : row.name))
            .join(", ") +
          (selected.length > 3 ? " and " + (selected.length - 3) + " more" : "")
        : "");
  }
  async showRulePreview(intent: ResponsePreviewIntent): Promise<void> {
    const current = () => this.isConnected && this.view === "traffic";
    try {
      const prepared = await this.prepareRulePreview(intent, current);
      if (current()) {
        if (prepared) {
          prepared();
        }
      }
    } catch (error: unknown) {
      if (current()) {
        this.showNotice("Choose a captured page", describeError(error), null, null);
      }
    }
  }
  async prepareRulePreview(
    intent: ResponsePreviewIntent,
    current: () => boolean,
  ): Promise<(() => void) | null | undefined> {
    if (this.viewerMode || this.previewPageBusy) {
      return;
    }
    this.clearSavedDemoWarning();
    if (intent.pageTarget) {
      const target = intent.pageTarget;
      return () => {
        if (!this.isConnected || !current() || this.previewPageBusy) {
          return;
        }
        this.previewContextRevision++;
        this.previewContextBusy = false;
        this.previewDocumentChoices = [];
        this.previewDocumentNote = "";
        this.previewRequestSetId = intent.responseSetId ?? "";
        this.requestedPreviewRule = intent.mode === "modified" ? intent.ruleId : null;
        this.requestedPreviewVariant = intent.variant;
        this.previewPageReference = target.page;
        this.previewPageId = target.page.entryId;
        this.previewPageSourceSessionId = target.page.entryId;
        this.previewPageUrl = target.page.url;
        this.previewSourceLabel = target.sourceLabel;
        this.previewReusesScene = !!target.sourceLabel;
        this.previewPageScope = "original-trace";
        this.previewPageMode = intent.mode;
        this.previewPageGeneration++;
        this.previewPageStatus = "";
        this.previewDraftExcluded = false;
        this.$emit("preview-options-request", undefined);
        this.previewPageScripts.checked = false;
        this.previewPageDialog.showModal();
        void this.loadPreviewRules();
      };
    }
    this.previewPageReference = undefined;
    this.previewRequestSetId = "";
    const revision = ++this.previewContextRevision,
      selection = this.selectedSessionId;
    const valid = () =>
      revision === this.previewContextRevision &&
      this.isConnected &&
      selection === this.selectedSessionId &&
      !this.previewPageBusy;
    let choices: PreviewPageChoices | undefined, lookupError: unknown;
    this.previewContextBusy = true;
    try {
      if (intent.sourceSessionId) {
        try {
          choices = await invoke<PreviewPageChoices>("captured_page_choices", {
            sourceId: intent.sourceSessionId,
          });
        } catch (error: unknown) {
          lookupError = error;
        }
      }
      if (!valid() || !current()) {
        return;
      }
      const matchingScene =
        this.previewSceneAvailable &&
        (!intent.sourceSessionId ||
          this.previewSceneSourceSessionId === intent.sourceSessionId ||
          this.previewSceneDocumentId === intent.sourceSessionId ||
          choices?.pages.some((page) => page.id === this.previewSceneDocumentId));
      const pages = choices?.pages.length ? choices : undefined;
      // An explicitly inspected HTML response is the recovery path for expired
      // provenance. Never substitute an arbitrary page from another capture.
      if (!matchingScene && !pages && !(this.selectedDetail && this.previewPageAvailable)) {
        if (lookupError) {
          throw lookupError;
        }
        return null;
      }
      return () => {
        if (!valid() || this.view !== "traffic") {
          return;
        }
        this.requestedPreviewRule = intent.mode === "modified" ? intent.ruleId : null;
        this.requestedPreviewVariant = intent.variant;
        if (matchingScene) {
          this.showRelatedPreview(intent.mode, "", false);
        } else if (pages) {
          const page = pages.pages.find((page) => page.id === selection) ?? pages.pages[0]!;
          this.previewPageSourceSessionId = intent.sourceSessionId;
          this.previewReusesScene = false;
          this.previewSourceLabel = null;
          this.previewPageScope = "original-trace";
          this.previewPageId = page.id;
          this.previewPageUrl = page.url;
          this.previewPageGeneration++;
          this.previewPageStatus = "";
          this.previewPageMode = intent.mode;
          this.previewDraftExcluded = false;
          this.$emit("preview-options-request", undefined);
          this.previewPageScripts.checked = false;
          this.previewPageDialog.showModal();
          void this.loadPreviewRules();
        } else {
          this.showCapturedPage();
          this.previewPageMode = intent.mode;
          this.previewPageSourceSessionId =
            intent.sourceSessionId || this.previewPageSourceSessionId;
        }
        if (pages) {
          this.previewDocumentChoices = pages.pages.map((page) => ({
            id: page.id,
            url: page.url,
            label: (page.recordedReferrer ? "Recorded referrer · " : "") + page.url,
          }));
          this.previewDocumentNote =
            "Choose the captured HTML page for this resource. Recorded referrer/time proximity are hints, not proof of a navigation." +
            (pages.more
              ? " Showing up to 100 pages; select another HTML response directly in Traffic for additional choices."
              : "");
        }
      };
    } finally {
      if (revision === this.previewContextRevision) {
        this.previewContextBusy = false;
      }
    }
  }
  showRelatedPreview(
    mode: string,
    responseSetId = this.previewReportSetId,
    inheritVariant = true,
  ): void {
    if (this.previewSavedDemoOrigin) {
      return;
    }
    this.clearSavedDemoWarning();
    if (
      this.previewPageBusy ||
      !this.previewSceneAvailable ||
      (this.previewReportDialog.open && this.previewReportRowsLabel !== this.previewReportLabel)
    ) {
      return;
    }
    if (this.previewReportDialog.open) {
      this.previewReturnFocus = this.previewReportFocus;
    } else {
      this.rememberPreviewFocus();
    }
    this.previewRequestSetId = responseSetId;
    this.previewPageReference = undefined;
    if (
      inheritVariant &&
      !this.requestedPreviewRule &&
      !this.requestedPreviewVariant &&
      this.previewSceneVariant
    ) {
      this.requestedPreviewVariant = { ...this.previewSceneVariant };
      this.requestedPreviewVariantLatest = mode === "modified";
    }
    this.previewContextRevision++;
    this.previewContextBusy = false;
    this.previewDocumentChoices = [];
    this.previewDocumentNote = "";
    this.previewPageId = this.previewSceneDocumentId;
    this.previewPageSourceSessionId = this.previewSceneSourceSessionId;
    this.closePopover(this.requestActionsMenu, this.actionsButton);
    this.closePreviewReport();
    this.previewReusesScene = true;
    this.previewPageUrl = this.previewSceneUrl;
    this.previewPageScope = this.previewSceneScope;
    this.previewSourceLabel = this.previewReportLabel;
    this.previewPageMode = mode;
    this.previewDraftExcluded = false;
    this.$emit("preview-options-request", undefined);
    this.previewPageGeneration++;
    this.previewPageStatus = "";
    this.previewPageScripts.checked = false;
    this.previewPageDialog.showModal();
    void this.loadPreviewRules();
  }
  showPreviewRule(id: string): void {
    if (this.previewReportRowsLabel !== this.previewReportLabel) {
      return;
    }
    if (this.previewSavedDemoOrigin) {
      this.previewReportError =
        "These response definitions belong to the frozen saved demo. Current rules cannot replace this snapshot.";
      return;
    }
    if (this.previewCaseOrigin) {
      this.previewReportError =
        "This rule belongs to the frozen case. Review its definition in the package inventory.";
      return;
    }
    const label = this.previewReportLabel;
    this.closePreviewReport();
    const generation = this.previewReportGeneration;
    this.$emit("matched-rule-request", {
      id,
      isCurrent: () =>
        generation === this.previewReportGeneration && label === this.previewReportLabel,
    });
  }
  setPreviewScope(event: Event): void {
    this.previewPageScope = (event.currentTarget as HTMLSelectElement).value;
  }
  async showPreviewReport(): Promise<void> {
    const active = (this.getRootNode() as ShadowRoot).activeElement as HTMLElement | null;
    this.previewReportFocus =
      active && this.requestActionsMenu.contains(active) ? this.actionsButton : active;
    this.previewReportDialog.showModal();
    await this.refreshPreviewReport();
  }
  async refreshPreviewReport(): Promise<void> {
    const label = this.previewReportLabel,
      generation = ++this.previewReportGeneration;
    this.previewReportBusy = true;
    this.previewReportError = "";
    if (label !== this.previewReportRowsLabel) {
      this.previewReportLoaded = false;
      this.previewReportUrl = "";
      this.previewReportSummary = "Loading preview diagnostics…";
      this.previewVariantText = "";
      this.previewCaseOrigin = "";
      this.previewSavedDemoOrigin = "";
      this.previewRuleRows = [];
      this.previewRequestRows = [];
      this.previewResourceRows = [];
      this.previewSceneAvailable = false;
      this.previewSceneVariant = undefined;
    }
    try {
      const report = await invoke<CapturedPageReport>("captured_page_report", { label });
      if (generation !== this.previewReportGeneration || !this.isConnected) {
        return;
      }
      this.previewReportRowsLabel = label;
      this.previewReportLoaded = true;
      this.previewSavedDemoOrigin = report.savedDemo
        ? `${report.savedDemo.name} · Saved demo revision ${report.savedDemo.revision}`
        : "";
      this.previewCaseOrigin = report.caseOrigin ?? "";
      this.previewVariantText =
        report.caseOrigin ??
        (report.variant
          ? `${report.variant.experimentId} / ${report.variant.variantId} / revision ${report.variant.revision}`
          : "");
      this.previewSceneVariant =
        report.variant ??
        (this.previewReportVariantContext?.label === label
          ? this.previewReportVariantContext.selection
          : undefined);
      this.previewSceneUrl = report.url;
      this.previewSceneScope = report.scope;
      this.previewRuleRows = report.rules ?? [];
      this.previewSceneAvailable =
        !report.savedDemo && !report.caseOrigin && report.bytesAvailable !== false;
      this.previewReportUrl = report.url;
      this.previewReportSummary =
        (this.previewSavedDemoOrigin || (this.previewRuleRows.length ? "Modified" : "Baseline")) +
        " · " +
        (report.runtime ?? "WebView2") +
        " · " +
        (report.bytesAvailable === false ? "Related preview bytes expired · " : "") +
        (report.caseOrigin
          ? report.source
          : report.scope === "all-loaded"
            ? "All loaded traffic"
            : report.source) +
        " · " +
        report.available +
        " frozen variants · " +
        report.skipped +
        " skipped · " +
        report.hits +
        " served · " +
        report.misses +
        " network failures · " +
        (report.failures ?? 0) +
        " failed · " +
        Math.max(0, report.available + report.skipped - report.resources.length) +
        " omitted resource decisions · " +
        Math.max(0, report.hits + report.misses + (report.failures ?? 0) - report.requests.length) +
        " older requests" +
        (report.scriptsEnabled == null
          ? ""
          : report.scriptsEnabled
            ? " · Scripts enabled"
            : " · Scripts disabled");
      this.previewResourceRows = report.resources.map((row, index) => ({
        id: String(index),
        sourceId: row.entryId,
        sourceAvailable: row.sourceAvailable !== false,
        method: row.method,
        url: row.url,
        source: row.source,
        size: row.bytes == null ? "Unavailable" : row.bytes.toLocaleString() + " bytes",
        time:
          row.unixMillis == null || !Number.isFinite(new Date(row.unixMillis).getTime())
            ? "Time unavailable"
            : new Date(row.unixMillis).toISOString(),
        decision: row.decision + (row.sha256 ? " · SHA-256 " + row.sha256 : ""),
      }));
      this.previewRequestRows = report.requests.map((row) => ({
        id: String(row.id),
        method: row.method,
        url: row.url,
        outcome:
          row.outcome === "failed/unavailable"
            ? "Failed / unavailable"
            : row.outcome === "auto-response"
              ? "Saved response"
              : row.outcome === "captured" || row.outcome === "served"
                ? "Captured"
                : "Missing · Network failure",
        reason: row.reason,
        ruleId: row.ruleId ?? "",
        sourceId: row.entryId ?? "",
        sha256: row.sha256 ?? "",
        comparable:
          row.outcome === "captured" || row.outcome === "auto-response" || row.outcome === "served",
      }));
    } catch (error: unknown) {
      if (generation === this.previewReportGeneration) {
        this.previewReportError = "Preview diagnostics could not be read: " + describeError(error);
        if (label !== this.previewReportRowsLabel) {
          this.previewReportSummary = "No diagnostics available for this preview.";
        }
      }
    } finally {
      if (generation === this.previewReportGeneration) {
        this.previewReportBusy = false;
      }
    }
  }
  async showPreviewSource(id: string): Promise<void> {
    if (this.previewReportRowsLabel !== this.previewReportLabel) {
      return;
    }
    const generation = this.previewReportGeneration,
      source = ++this.previewSourceGeneration,
      label = this.previewReportRowsLabel;
    const current = () =>
      generation === this.previewReportGeneration &&
      source === this.previewSourceGeneration &&
      this.previewReportDialog.open &&
      label === this.previewReportLabel &&
      label === this.previewReportRowsLabel;
    const focus = this.trackNavigationFocus();
    try {
      await invoke("session_detail", { id });
      if (current() && focus.unchanged()) {
        this.$emit("preview-source-request", { id, isCurrent: current });
      }
    } catch {
      if (current()) {
        this.previewReportError =
          "The source entry is no longer retained. Its resource decision remains in this report.";
      }
    } finally {
      focus.dispose();
    }
  }
  closePreviewReport(event?: Event): void {
    event?.preventDefault();
    this.previewReportGeneration++;
    this.previewReportBusy = false;
    this.previewReportDialog.close();
    if (this.previewReportFocus?.isConnected && this.previewReportFocus.getClientRects().length) {
      this.previewReportFocus.focus({ preventScroll: true });
    }
    this.previewReportFocus = null;
  }
  closeCapturedPageWarning(): void {
    if (this.previewPageOperation) {
      void invoke("cancel_captured_page", { operationId: this.previewPageOperation }).catch(
        () => {},
      );
    }
    this.previewContextRevision++;
    this.previewContextBusy = false;
    this.previewPageGeneration++;
    this.previewChoicesGeneration++;
    this.previewRulesBusy = false;
    this.previewPageDialog.close();
    this.clearSavedDemoWarning();
    this.restorePreviewFocus();
  }
  async openCapturedPage(): Promise<void> {
    if (this.previewPageBusy) {
      return;
    }
    const savedDemo = this.previewSavedDemo,
      modified = !savedDemo && this.previewPageMode === "modified";
    if (
      modified &&
      (this.previewRulesBusy ||
        this.previewRulesError ||
        (!this.previewRules.some((row) => row.included) && !this.previewVariantSelection) ||
        (this.previewDraftDirty && !this.previewDraftExcluded))
    ) {
      this.previewPageStatus =
        "Select saved rules and resolve or explicitly exclude unsaved changes before opening.";
      return;
    }
    this.previewPageBusy = true;
    this.previewPageStatus = "Preparing captured responses…";
    const generation = this.previewPageGeneration,
      id = this.previewPageId,
      enableScripts = this.previewPageScripts.checked,
      operationId = crypto.randomUUID(),
      responseSetId = this.previewRequestSetId;
    this.previewPageOperation = operationId;
    try {
      const label = await (savedDemo
        ? invoke<string>("open_saved_demo", {
            ownerId: savedDemo.ownerId,
            demo: { id: savedDemo.id, revision: savedDemo.revision },
            enableScripts,
            operationId,
          })
        : invoke<string>("open_captured_page", {
            id,
            enableScripts,
            operationId,
            sourceLabel: this.previewSourceLabel,
            options: modified
              ? {
                  ...(this.previewPageReference
                    ? { pageReference: this.previewPageReference }
                    : {}),
                  scope: this.previewPageScope,
                  ...(this.previewVariantSelection
                    ? { variant: this.previewVariantSelection }
                    : {
                        ruleIds: this.previewRules
                          .filter((row) => row.included)
                          .map((row) => row.id),
                        generation: this.previewRulesGeneration,
                      }),
                }
              : {
                  ...(this.previewPageReference
                    ? { pageReference: this.previewPageReference }
                    : {}),
                  scope: this.previewPageScope,
                },
          }));
      this.previewReportLabel = label;
      this.previewReportVariantContext = this.previewVariantSelection
        ? { label, selection: { ...this.previewVariantSelection } }
        : undefined;
      this.previewReportSetId = responseSetId;
      this.previewReportAvailable = true;
      this.previewSavedDemoOrigin = savedDemo
        ? `${savedDemo.name} · Saved demo revision ${savedDemo.revision}`
        : "";
      this.previewSceneAvailable = !savedDemo;
      this.previewSceneDocumentId = id;
      this.previewSceneSourceSessionId = this.previewPageSourceSessionId;
      this.previewSceneVariant = this.previewVariantSelection;
      this.previewSceneUrl = this.previewPageUrl;
      this.previewSceneScope = this.previewPageScope;
      if (
        this.isConnected &&
        generation === this.previewPageGeneration &&
        this.previewPageDialog.open
      ) {
        this.previewPageDialog.close();
        this.restorePreviewFocus();
        this.diagnostic =
          "Captured page preview opened. Preview diagnostics show resource choices and missing requests.";
      }
    } catch (error: unknown) {
      if (this.isConnected && generation === this.previewPageGeneration) {
        this.previewPageStatus = "Preview could not be opened: " + describeError(error);
        if (!this.previewPageDialog.open && !describeError(error).includes("canceled")) {
          this.showNotice("Captured page preview failed", describeError(error), null, null);
        }
      }
    } finally {
      this.previewPageBusy = false;
      this.previewPageOperation = "";
    }
  }
  @observable saveTraceFormat = "native";
  changeSaveTraceFormat(event: Event): void {
    this.saveTraceFormat = (event.target as HTMLSelectElement).value;
  }

  showSaveTrace(traceId?: string): void {
    this.closePopover(this.filesMenu, this.filesMenuButton);
    if (!this.savingTrace) {
      this.saveTraceStatus = "";
      this.exportReviewScope = traceId ? "source:" + traceId : "all";
      void this.reviewTraceExport();
    }
    this.saveTraceOpen = true;
    this.saveTraceDialog.showModal();
  }
  closeSaveTrace(): void {
    this.saveTraceDialog.close();
  }
  saveTraceClosed(): void {
    // A queued close event can belong to an earlier opening of this dialog.
    if (this.saveTraceDialog.open) {
      return;
    }
    this.saveTraceOpen = false;
    if (!this.savingTrace) {
      this.exportReviewRevision++;
      this.exportReviewBusy = false;
      this.exportReviewId = "";
      this.exportReviewFacts = [];
      this.exportReviewNote = "";
      this.exportReviewSummary = "";
    }
    // Native close restores the opener before this queued event. Preserve any
    // newer focus, such as a search shortcut used immediately after dismissal.
    const active = (this.getRootNode() as Document | ShadowRoot).activeElement;
    if (!active || active === document.body || this.saveTraceDialog.contains(active)) {
      (this.inspectorExpanded ? this.inspectorExpandButton : this.filesMenuButton).focus({
        preventScroll: true,
      });
    }
  }
  async saveTrafficTrace(event: Event): Promise<void> {
    event.preventDefault();
    if (this.savingTrace || this.exportReviewBusy || !this.exportReviewId) {
      return;
    }

    const data = new FormData(this.saveTraceForm),
      operation = ++this.traceSaveOperation;
    this.savingTrace = true;
    this.saveTraceCompleted = 0;
    this.saveTraceTotal = 0;
    this.saveTraceStatus = "Choose a destination, then the trace will be saved…";
    let onProgress: Channel<{ phase: string; completed: number; total: number }> | undefined;
    try {
      if (this.markerDraftDirty || this.markerIntake.editingMarkerId) {
        this.saveTraceStatus = "Applying marker notes…";
        if (!(await this.markerIntake.applyPending())) {
          this.saveTraceStatus =
            "Marker notes could not be applied. Close this dialog to review them.";
          return;
        }
        await this.refreshMarkers();
        await this.reviewTraceExport();
        if (!this.exportReviewId || !this.isConnected) {
          return;
        }
      }
      this.saveTraceStatus = "Choose a destination, then the trace will be saved…";
      const password =
        data.get("encrypt") === "on"
          ? await this.promptTracePassword("Encrypt saved trace", true)
          : null;
      if (data.get("encrypt") === "on" && password === null) {
        this.saveTraceStatus = "Save canceled.";
        return;
      }
      onProgress = new Channel<{ phase: string; completed: number; total: number }>();
      onProgress.onmessage = (progress) => {
        if (!this.isConnected || operation !== this.traceSaveOperation || !this.savingTrace) {
          return;
        }
        this.saveTraceCompleted = progress.completed;
        this.saveTraceTotal = progress.total;
        const phase =
          progress.phase === "writing"
            ? "Writing trace"
            : progress.phase === "converting"
              ? "Creating SAZ archive"
              : progress.phase === "finalizing"
                ? "Finalizing trace"
                : "Preparing trace";
        this.saveTraceStatus =
          phase +
          (progress.total
            ? ` · ${progress.completed.toLocaleString()} of ${progress.total.toLocaleString()} entries…`
            : "…");
      };

      const result = await invoke<{
        destination: string;
        entries: number;
        bytes: number;
        incompleteBodies: number;
        placeholderEntries: number;
        connectionEntries: number;
        omittedIncidentMarkers?: number;
      } | null>("save_traffic_trace", {
        options: {
          reviewId: this.exportReviewId,
          includeOriginalContext:
            this.exportDiagnosticsOnly || data.get("originalContext") === "on",
          includeMarkers: data.get("markers") === "on",
          format: this.saveTraceFormat,
          password,
          includeNetworkContext: data.get("networkContext") === "on",
          redactSensitiveHeaders: data.get("redactHeaders") === "on",
        },
        onProgress,
      });
      if (!this.isConnected) {
        return;
      }
      if (result) {
        await this.refreshMarkers();
        this.saveTraceDialog.close();

        this.showNotice(
          "Copy saved",
          result.destination +
            " · " +
            result.entries.toLocaleString() +
            " entries" +
            (result.omittedIncidentMarkers
              ? " · " +
                result.omittedIncidentMarkers +
                " incident markers omitted by format/context choices."
              : "") +
            (result.connectionEntries
              ? " · " +
                result.connectionEntries.toLocaleString() +
                " generated connection " +
                (result.connectionEntries === 1 ? "summary" : "summaries")
              : "") +
            (result.placeholderEntries
              ? " · " +
                result.placeholderEntries.toLocaleString() +
                " entries use labeled placeholders for uncaptured headers."
              : "") +
            (result.incompleteBodies
              ? " · " +
                result.incompleteBodies.toLocaleString() +
                " body boundaries were unavailable or incomplete."
              : ""),
          null,
          null,
        );

        if (!this.markersDirty && !this.markerDraftDirty) {
          await this.continueMarkerAction();
        }
      } else {
        this.saveTraceStatus = "Save canceled.";
      }
    } catch (error: unknown) {
      if (onProgress) {
        onProgress.onmessage = () => {};
      }
      if (operation === this.traceSaveOperation) {
        this.savingTrace = false;
      }
      if (this.isConnected) {
        this.saveTraceStatus = "Trace could not be saved: " + describeError(error);
        await this.showError("Trace save failed", describeError(error));
      }
    } finally {
      if (onProgress) {
        onProgress.onmessage = () => {};
      }
      if (operation === this.traceSaveOperation) {
        this.savingTrace = false;
      }
    }
  }
  async exportLiveCapture(): Promise<void> {
    try {
      const result = await invoke<{ destination: string; records: number; bytes: number }>(
        "export_live_capture",
      );
      this.showNotice("TMCap export complete", result.destination, null, null);
    } catch (error: unknown) {
      await this.showError("TMCap export failed", describeError(error));
    }
  }
  disconnectedCallback(): void {
    this.cancelDetailsContextRead();
    this.highlightFacets.clear();
    this.classifications.disconnect();
    this.headerMenuPlacement.close();
    window.clearTimeout(this.facetSearchTimer);
    window.clearTimeout(this.trafficClock);
    window.clearTimeout(this.trafficUndoTimer);
    this.trafficClock = undefined;
    this.pickerGeneration++;
    this.pickerOpen = false;

    this.markerGeneration++;
    this.markerNavigation++;
    this.timelineGeneration++;
    window.clearTimeout(this.timelineTimer);
    this.clearColumnDrag();
    for (const unlisten of this.nativeUnlisteners) {
      unlisten();
    }
    this.nativeUnlisteners = [];
    if (this.importOperation) {
      void invoke("cancel_trace_import", { operationId: this.importOperation }).catch(() => {});
    }
    if (this.searchOperation) {
      void invoke("cancel_traffic_search", { operationId: this.searchOperation }).catch(() => {});
    }
    this.previewReportGeneration++;
    this.matchGeneration++;
    this.metadataGeneration++;
    this.invalidateTraceMetadataReads();
    this.trafficMenuPlacement.close();
    window.clearTimeout(this.searchTimer);
    this.layoutObserver?.disconnect();
    if (this.sessionUpdates) {
      this.sessionUpdates.onmessage = () => undefined;
    }
    this.rowObserver?.disconnect();
    window.clearTimeout(this.refreshTimer);
    this.refreshTimer = undefined;
    this.liveRefreshDirty = false;
    if (this.renderFrame !== undefined) {
      cancelAnimationFrame(this.renderFrame);
    }
    this.releaseView(this.trafficView);
    this.scrollGeneration++;
    if (this.previewPageOperation) {
      void invoke("cancel_captured_page", { operationId: this.previewPageOperation }).catch(
        () => {},
      );
    }
    this.inspectionGeneration++;
    super.disconnectedCallback();
  }
}
TrafficWorkspace.define("traffic-workspace");
