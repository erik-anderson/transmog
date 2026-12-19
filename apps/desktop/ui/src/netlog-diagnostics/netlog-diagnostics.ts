import { WebUIElement, attr, observable } from "@microsoft/webui-framework";
import { parseSearch, timeBins, wallClock, type Interval } from "./exploration.js";
import {
  activitySeries,
  eventTiming,
  hostLabel,
  recordLine,
  sourceDisplayId,
  sourceIdentity,
  sourceView,
  ms,
} from "./presentation.js";
import type { CaptureTextSource } from "../capture-text/capture-text.js";
import { invoke } from "@tauri-apps/api/core";
import { captureFocus, captureFocusReturn, trackScrollInput } from "../rendering.js";
import { describeError } from "../utilities.js";
import type {
  NetlogEvent,
  NetlogEventPage,
  NetlogNavigation,
  NetlogRawEvent,
  NetlogRequestLink,
  NetlogSourceId,
  NetlogSummary,
  SnapshotContext,
  SnapshotSection,
} from "./models.js";

const pageSize = 50;
type PageCursor = { after?: number; before?: number; focusRecord?: number };
type SourceSet = NonNullable<NetlogNavigation["linked"]>;
type EventPosition = { openRecords: number[]; rawIndex: number | null };
type EventSearch = EventPosition & {
  search: string;
  searchText: string;
  sourceSort: string;
  includeOriginal: boolean;
  originalChecked: boolean;
  category: string;
  range: Interval | null;
  matchCount: number | undefined;
  page: PageCursor;
  previousPages: PageCursor[];
};

// Store positions, never copies of captured records or original JSON.
type SourceVisit = { link: string | null; scroll: number } & (
  | { navigation: NetlogNavigation | null; list: EventSearch }
  | (EventPosition & {
      id: NetlogSourceId;
      comparing: boolean;
      linked: SourceSet;
      page: PageCursor;
      previous: PageCursor[];
    })
);

const quantity = (count: number, unit: string): string =>
  `${count.toLocaleString()} ${unit}${count === 1 ? "" : "s"}`;

function eventHeading(event: NetlogEvent): string {
  if (event.failed) {
    switch (event.category) {
      case "dns":
        return "Name lookup failed";
      case "tls":
        return "Secure connection failed";
      case "socket":
        return "Socket event failed";
      case "request":
        return "Request event failed";
    }
  }
  const ended = event.phase.endsWith("END") || event.phase === "PHASE_COMPLETE";
  switch (event.eventType) {
    case "HOST_RESOLVER_MANAGER_REQUEST":
    case "DNS_TRANSACTION":
      return ended ? "Name lookup finished" : "Name lookup started";
    case "SSL_CONNECT":
      return ended ? "TLS handshake finished" : "TLS handshake started";
    case "URL_REQUEST_START_JOB":
      return ended ? "Request startup finished" : "Request started";
    case "TCP_CONNECT":
    case "TCP_CONNECT_ATTEMPT":
      return ended ? "TCP connection attempt finished" : "TCP connection attempt started";
    default:
      return event.eventType;
  }
}

// ARIA attributes take values, so expose the selected state and the
// keyboard tab stop together for each view.
function viewTabs(active: string) {
  return ["Overview", "Events", "Timeline", "DNS", "Connections", "Browser"].map((name) => ({
    name,
    selected: name === active,
    tabIndex: name === active ? 0 : -1,
  }));
}

export class NetlogDiagnostics extends WebUIElement {
  @observable traceId = "";
  @observable summary: NetlogSummary | null = null;
  @observable category = "";
  @observable tab = "Overview";
  @observable tabs = viewTabs(this.tab);

  @observable activeTab = "Overview";
  @observable captureClock = "";
  @observable findings: Array<{
    label: string;
    category: string;
    icon: string;
    example: NetlogSummary["dns"][number] | undefined;
  }> = [];
  @observable browserLine = "";
  @observable overviewActivity: NetlogSummary["activity"] = [];
  @observable activityGap = "";
  @observable outsideRange = "";
  @observable intervalLabel = "";
  @observable timelineStart = "+0 ms";
  @observable axisEnd = "";
  @observable focused = false;
  @observable canZoom = false;
  @observable zoomStatus = "";
  private zoomRead: { traceId: string; searchId: string } | null = null;
  private zoom: Pick<NetlogSummary, "activity" | "bins" | "intervalMs" | "lastTick"> | null = null;
  private resumeEvents: ReturnType<NetlogDiagnostics["position"]> | undefined;
  tabChanged(): void {
    this.activeTab = this.summaryDrillDown ? "Events" : this.tab;
    this.tabs = viewTabs(this.activeTab);
  }
  summaryDrillDownChanged(): void {
    this.tabChanged();
  }
  example(value: string): void {
    this.searchInput.value = value;
    this.focusSearch();
  }
  showOutcome(kind: string, label: string, event: MouseEvent): void {
    this.openFilteredEvents(event, { requestOutcome: kind, label }, true);
  }
  showEarlier(event: MouseEvent): void {
    this.openFilteredEvents(
      event,
      { earlierOnly: true, label: "Earlier or already active" },
      false,
    );
  }
  @observable bins: NetlogSummary["bins"] = [];
  @observable timelineRows: Array<NetlogSummary["activity"][number] & { subtotal: string }> = [];
  @observable range: Interval | null = null;
  @observable rangeClock = "";
  @observable timelineEnd = "";
  @observable activeRange: Interval | null = null;
  @observable utc = false;
  @observable cache: SnapshotContext["cache"] = null;
  @observable cacheRows: NonNullable<SnapshotContext["cache"]>["rows"] = [];
  @observable cacheMatches = 0;
  @observable cacheSearch = "";
  @observable cacheState = "";
  private cacheLimit = pageSize;
  private rangeAnchor = 0;
  private rangeEnd = 0;
  private drag: { pointer: number; anchor: number; end: number } | null = null;
  private matchCount: number | undefined;
  binControls!: HTMLElement;

  @observable sourceSort = "";
  @observable sortError = "";
  @observable requestSteps = "";
  @observable diagnosticCount = "";
  @observable grouped = false;
  @observable chronological = true;
  groupedChanged(): void {
    this.chronological = !this.grouped;
  }
  @observable sources: Array<ReturnType<typeof sourceView> & { active: boolean }> = [];
  @observable selected: ReturnType<typeof sourceView> | null = null;
  @observable historyStatus = "";
  @observable historyNext: number | null = null;
  @observable historyPrevious: number | null = null;
  @observable historyError = "";
  @observable sourceTrail: SourceVisit[] = [];
  @observable socketFailureCount = "";
  @observable snapshotLimit = 50;
  @observable sections: SnapshotSection[] = [];
  @observable snapshotContexts: SnapshotContext[] = [];
  @observable displayedContext = 1;
  private contextNumber = 1;
  @observable moreSnapshots = false;
  @observable selectedRecords = false;
  @observable comparison: SourceSet = [];
  @observable linked: SourceSet = [];
  @observable comparing = false;
  @observable selectionNotice = "";
  private anchor: NetlogSourceId | null = null;
  @observable hideEventLinks = false;
  selectedChanged(): void {
    this.hideEventLinks = !!this.selected?.info?.hops?.length && !this.selected.info.limited;
    if (this.sources.some((row) => row.active !== (row.id === this.selected?.id))) {
      this.sources = this.sources.map((row) => ({ ...row, active: row.id === this.selected?.id }));
    }
  }

  @observable backLabel = "Back to sources";
  sourceTrailChanged(): void {
    const last = this.sourceTrail.at(-1);
    if (!last) {
      this.backLabel = "Back to sources";
    } else if ("list" in last ? last.navigation?.linked : last.linked.length) {
      this.backLabel = "Back to linked events";
    } else if ("list" in last && last.navigation?.sourceId == null) {
      this.backLabel = last.navigation?.originalRequestId
        ? "Back to request events"
        : "Back to events";
    } else {
      this.backLabel = last.link?.startsWith("error-")
        ? "Back to source history"
        : "comparing" in last && last.comparing
          ? "Back to comparison"
          : "Back to previous source";
    }
  }
  private historyRevision = 0;
  private historyRead: { traceId: string; searchId: string } | null = null;
  private activeSource: NetlogSourceId | null = null;
  private historyPages: PageCursor[] = [];
  private historyCursor: PageCursor = {};
  private restoringScroll: ReturnType<NetlogDiagnostics["scrollPosition"]> | undefined;
  private selectedButton: HTMLButtonElement | null = null;
  historyPane!: HTMLElement;
  sourceList!: HTMLElement;
  @attr({ mode: "boolean" }) eventsOnly = false;
  @observable requestNavigation: NetlogNavigation | null = null;
  @observable navigation: NetlogNavigation | null = null;
  @observable navigationLabel = "";
  @observable summaryDrillDown = false;
  @observable summaryEventHeight: string | null = null;
  @observable search = "";
  @observable includeOriginal = false;
  @observable dns: NetlogSummary["dns"] = [];
  @observable connections: NetlogSummary["connections"] = [];
  @observable summaryLinksError = "";
  @observable loadingLinks = false;
  @observable linksError = "";
  @observable events: Array<
    NetlogEvent & {
      heading: string;
      expanded: string;
      timing: string;
      clock: string;
      clockTime: string;
      host: string;
      links: Array<NetlogEvent["dependencies"][number] & { canJoin: boolean }>;
      line: ReturnType<typeof recordLine> | null;
      open: boolean;
    }
  > = [];
  @observable allRecordsOpen = false;
  @observable eventStatus = "";
  @observable eventError = "";
  @observable eventBusy = false;
  @observable pagePending: string | null = null;
  eventBusyChanged(): void {
    // Keep a focused pager reachable during the read. Native disabled
    // handles an unavailable direction once the cursors are known.
    this.pagePending = this.eventBusy ? "true" : null;
  }
  @observable hasPrevious = false;
  @observable hasNext = false;
  @observable rawIndex: number | null = null;
  @observable rawJson = "";
  @observable rawSource: CaptureTextSource | null = null;
  @observable rawStatus = "";
  @observable lookupCount = "";
  @observable dnsFailureCount = "";
  @observable socketCount = "";
  @observable failureCount = "";
  @observable secureConnectionCount = "";
  @observable tlsFailureCount = "";
  eventBrowser!: HTMLElement;
  searchInput!: HTMLInputElement;
  originalInput!: HTMLInputElement;
  private eventsGeneration = 0;
  private rawGeneration = 0;
  private nextCursor: number | null = null;
  private previousCursor: number | null = null;
  private requestedPage: PageCursor = {};
  private previousPages: PageCursor[] = [];
  private pendingRestore: EventPosition | undefined;
  private activeSearch: { traceId: string; searchId: string } | null = null;
  private activeRawRead: { traceId: string; searchId: string } | null = null;
  private summaryReturn: {
    search: EventSearch;
    local?: {
      button: HTMLButtonElement;
      restoreFocus: () => void;
      eventHeight: string;
    };
  } | null = null;

  private cancelHistory(): void {
    this.historyRevision++;
    this.restoringScroll = undefined;
    this.linksPending = false;
    this.loadingLinks = false;
    const active = this.historyRead;
    this.historyRead = null;
    if (active) {
      void invoke("netlog_cancel_search", active).catch(() => {});
    }
  }

  disconnectedCallback(): void {
    this.cancelDrag();
    this.cancelZoom();
    this.summaryLinksRevision++;
    this.cancelHistory();
    this.eventsGeneration++;
    this.rawGeneration++;
    this.pendingRestore = undefined;
    this.cancelSearch();
    this.cancelRawRead();
    super.disconnectedCallback();
  }

  private cancelSearch(): void {
    const active = this.activeSearch;
    this.activeSearch = null;
    if (active) {
      void invoke("netlog_cancel_search", active).catch(() => undefined);
    }
  }

  private cancelRawRead(): void {
    const active = this.activeRawRead;
    this.activeRawRead = null;
    if (active) {
      void invoke("netlog_cancel_search", active).catch(() => undefined);
    }
  }

  navigationChanged(): void {
    this.navigationLabel = this.navigation?.linked
      ? "Linked source histories"
      : this.navigation?.records?.length
        ? "Records supporting this finding"
        : this.navigation?.originalRequestId
          ? "This request and related sources"
          : this.navigation?.sourceId !== undefined
            ? `Source ${this.navigation.sourceId}`
            : "";
  }

  requestNavigationChanged(): void {
    if (this.requestNavigation) {
      this.sourceTrail = [];
      void this.navigate(this.requestNavigation);
    }
  }

  private navigate(
    navigation: NetlogNavigation | null,
    origin?: EventSearch,
    focusRecord?: number,
  ): Promise<void> {
    this.navigation = navigation;
    this.sourceSort = origin?.sourceSort ?? "";
    this.search = origin?.search ?? "";
    this.includeOriginal = origin?.includeOriginal ?? false;
    if (this.originalInput) {
      this.originalInput.checked = origin?.originalChecked ?? false;
    }
    this.category = origin?.category ?? "";
    if (this.searchInput) {
      this.searchInput.value = origin?.searchText ?? "";
    }
    // Related sources have independent histories. Restore the original
    // outcome or time selection only when returning to the previous view.
    this.activeRange = origin?.range ?? null;
    if (origin) {
      this.previousPages = origin.previousPages;
      this.matchCount = origin.matchCount;
    }
    return focusRecord == null
      ? this.loadEvents(origin?.page, !!origin, origin)
      : this.loadEvents({ focusRecord }, false, { openRecords: [focusRecord], rawIndex: null });
  }

  showSourceRecords(records: number[] | undefined, firstRecord: number, event: MouseEvent): void {
    this.openSummaryEvents({ records: records?.length ? records : [firstRecord] }, event);
  }

  showSourceEvents(sourceId: NetlogSourceId, event: MouseEvent): void {
    this.startSummaryDrillDown(event);
    this.grouped = true;
    void this.loadEvents();
    void this.selectSource(sourceId);
  }

  private openSummaryEvents(navigation: NetlogNavigation, event: MouseEvent): void {
    const focus = this.startSummaryDrillDown(event);
    void this.navigate(navigation);
    void this.$whenRendered().then(() => {
      if (this.isConnected && this.summaryDrillDown && focus()) {
        this.focusSearch();
      }
    });
  }

  private currentSearch(): EventSearch {
    return {
      search: this.search,
      sourceSort: this.sourceSort,
      searchText: this.searchInput.value,
      includeOriginal: this.includeOriginal,
      originalChecked: this.originalInput.checked,
      category: this.category,
      range: this.activeRange,
      rawIndex: this.rawIndex ?? this.pendingRestore?.rawIndex ?? null,
      openRecords: this.pendingRestore?.openRecords ?? this.expandedRecords(),
      matchCount: this.matchCount,
      page: this.requestedPage,
      previousPages: [...this.previousPages],
    };
  }

  private startSummaryDrillDown(event: MouseEvent): () => boolean {
    const focus = captureFocus(this);
    const button = event.currentTarget as HTMLButtonElement;
    const scroller = this.closest<HTMLElement>(".capture-details-scroll");
    const origin = {
      search: this.currentSearch(),
      local: {
        button,
        restoreFocus: captureFocusReturn(button, scroller),
        eventHeight: this.summaryEventHeight ?? `${this.eventBrowser.offsetHeight}px`,
      },
    };
    this.cancelZoom();
    this.summaryReturn = origin;
    this.summaryEventHeight = null;
    this.summaryDrillDown = true;
    this.grouped = false;
    this.activeRange = null;
    this.sourceSort = "";
    this.comparison = [];
    return () => this.summaryReturn === origin && focus();
  }

  // Escape goes up one level. The named return button always goes
  // straight to the tab it names, even deep in a dependency trail.
  escapeDrillDown(): Promise<void> {
    return this.sourceTrail.length ? this.backToSources() : this.backToSummary();
  }

  async backToSummary(): Promise<void> {
    if (!this.summaryDrillDown) {
      return;
    }
    const origin = this.summaryReturn;
    const focus = captureFocus(this);
    // Keep the scroller from clamping the old position while the event page reloads.
    this.summaryEventHeight = origin?.local?.eventHeight ?? null;
    this.summaryDrillDown = false;
    this.grouped = false;
    this.sourceTrail = [];
    void this.navigate(null, origin?.search);
    await this.$whenRendered();
    if (!this.isConnected || this.summaryReturn !== origin || this.summaryDrillDown) {
      return;
    }
    this.summaryReturn = null;
    if (focus()) {
      if (origin?.local?.button.isConnected) {
        origin.local.restoreFocus();
      } else {
        this.querySelector<HTMLButtonElement>('[role="tab"][aria-selected="true"]')?.focus();
      }
    }
  }

  focusSearch(): void {
    this.searchInput?.focus();
  }

  clearNavigation(): void {
    this.sourceTrail = [];
    this.navigation = null;
    this.search = this.searchInput.value.trim();
    this.includeOriginal = this.originalInput.checked;
    this.focusSearch();
    void this.loadEvents();
  }

  selectContext(event: Event): void {
    this.contextNumber = Number((event.currentTarget as HTMLSelectElement).value);
    this.cacheLimit = this.snapshotLimit = pageSize;
    this.refreshSnapshots();
  }

  private refreshSnapshots(): void {
    const available =
      this.summary?.contexts.filter(
        (context) =>
          (this.tab === "DNS" && context.cache) || context.sections.some((s) => s.tab === this.tab),
      ) ?? [];
    const context = available.find((item) => item.number === this.contextNumber) ?? available[0];
    this.snapshotContexts = available;
    // A tab may have data for only some network contexts. Its fallback
    // must not replace the user's choice when returning to another tab.
    this.displayedContext = context?.number ?? this.contextNumber;
    this.cache = this.tab === "DNS" ? (context?.cache ?? null) : null;
    this.refreshCache();
    const sections = context?.sections.filter((section) => section.tab === this.tab) ?? [];
    this.sections = sections.map((section) => ({
      ...section,
      rows: section.rows.slice(0, this.snapshotLimit),
    }));
    this.moreSnapshots = sections.some((section) => section.rows.length > this.snapshotLimit);
  }

  showMoreSnapshots(): void {
    this.snapshotLimit += pageSize;
    this.refreshSnapshots();
  }

  async viewTimeline(adjustRange = false): Promise<void> {
    const focus = captureFocus(this);
    const summary = this.summary;
    this.changeTab("Timeline");
    await this.$whenRendered();
    if (this.isConnected && summary === this.summary && this.activeTab === "Timeline" && focus()) {
      const endpoint = adjustRange && this.binControls?.querySelectorAll("button")[this.rangeEnd];
      if (endpoint) {
        endpoint.focus();
      } else {
        this.querySelector<HTMLButtonElement>('[role="tab"][aria-selected="true"]')?.focus();
      }
    }
  }

  selectInterval(index: number, extend = false): void {
    if (!(this.zoom ?? this.summary)?.bins[index]) {
      return;
    }
    this.cancelZoom();
    if (!extend) {
      this.rangeAnchor = index;
    }
    this.rangeEnd = index;
    this.refreshInterval();
  }

  private refreshInterval(): void {
    const summary = this.summary;
    const plot = this.zoom ?? summary;
    const index = this.rangeEnd;
    if (!summary || !plot?.bins[index]) {
      return;
    }
    this.focused = !!this.zoom;
    this.canZoom = plot.intervalMs > 1 && !!summary.originalEventsAvailable;
    this.intervalLabel = ms(plot.intervalMs);
    this.timelineStart = plot.bins[0]!.label;
    const origin = summary.firstTick ?? summary.bins[0]!.tick;
    this.axisEnd = "+" + ms((plot.lastTick ?? plot.bins.at(-1)!.tick + plot.intervalMs) - origin);
    const low = Math.min(this.rangeAnchor, index);
    const high = Math.max(this.rangeAnchor, index);
    const start = plot.bins[low]!;
    const stop = plot.bins[high]!.tick + plot.intervalMs;
    const bins = this.utc ? timeBins(plot.activity, origin, summary.clockOffset, true) : plot.bins;
    this.bins = bins.map((bin) => ({
      ...bin,
      selected: bin.index >= low && bin.index <= high,
      tabIndex: bin.index === index ? 0 : -1,
    }));
    const observedEnd = Math.min(stop, plot.lastTick ?? stop);
    const last = ms(observedEnd - (summary.firstTick ?? plot.bins[0]!.tick));
    this.range = { startMs: start.from, endMs: stop, label: start.label + " to +" + last };
    this.rangeClock = summary.clockOffset
      ? wallClock(summary.clockOffset, start.from, this.utc) +
        " to " +
        wallClock(summary.clockOffset, observedEnd, this.utc)
      : "";
    const total = this.overviewActivity[0]?.bars.reduce((sum, b) => sum + b.count, 0) ?? 0;
    const selected =
      plot.activity
        .find((row) => row.label === "Timed events")
        ?.bars.slice(low, high + 1)
        .reduce((sum, b) => sum + b.count, 0) ?? 0;
    this.outsideRange =
      total > selected ? quantity(total - selected, "timed event") + " outside selection" : "";
    this.timelineRows = plot.activity.map((row) => ({
      ...row,
      subtotal: row.bars
        .slice(low, high + 1)
        .reduce((n, point) => n + point.count, 0)
        .toLocaleString(),
    }));
  }

  startDrag(index: number, event: PointerEvent): void {
    if (!event.isPrimary || event.button !== 0 || this.drag) {
      return;
    }
    // Capture on the strip, so releasing over the starting button cannot
    // collapse a drag with a second, synthesized button click.
    this.binControls.setPointerCapture(event.pointerId);
    this.drag = { pointer: event.pointerId, anchor: this.rangeAnchor, end: this.rangeEnd };
    this.selectInterval(index, event.shiftKey);
  }

  moveDrag(event: PointerEvent): void {
    if (event.pointerId !== this.drag?.pointer) {
      return;
    }
    const { left, width } = this.binControls.getBoundingClientRect();
    const column = Math.floor(((event.clientX - left) / width) * this.bins.length);
    const end = Math.max(0, Math.min(this.bins.length - 1, column));
    if (end !== this.rangeEnd) {
      this.selectInterval(end, true);
    }
  }

  finishDrag(event: PointerEvent): void {
    if (event.pointerId === this.drag?.pointer) {
      this.moveDrag(event);
      this.drag = null;
      this.binControls.querySelectorAll("button")[this.rangeEnd]?.focus({ preventScroll: true });
    }
  }

  cancelDrag(event?: PointerEvent): void {
    const drag = this.drag;
    if (drag && (!event || event.pointerId === drag.pointer)) {
      this.drag = null;
      this.rangeAnchor = drag.anchor;
      this.selectInterval(drag.end, true);
    }
  }

  chooseInterval(index: number, event: MouseEvent): void {
    this.selectInterval(index, event.shiftKey);
  }

  timeKey(index: number, event: KeyboardEvent): void {
    if (this.drag) {
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
        this.cancelDrag();
        this.binControls.querySelectorAll("button")[this.rangeEnd]?.focus({ preventScroll: true });
      }
      return;
    }
    let next = index;
    if (event.key === "ArrowLeft") {
      next--;
    } else if (event.key === "ArrowRight") {
      next++;
    } else if (event.key === "Home") {
      next = 0;
    } else if (event.key === "End") {
      next = this.bins.length - 1;
    } else {
      return;
    }
    event.preventDefault();
    event.stopPropagation();
    next = Math.max(0, Math.min(this.bins.length - 1, next));
    this.selectInterval(next, event.shiftKey);
    this.binControls.querySelectorAll("button")[next]?.focus();
  }

  toggleClock(): void {
    this.utc = !this.utc;
    this.refreshClock();
    this.refreshCache();
    this.refreshInterval();
    this.events = this.events.map((event) => ({ ...event, ...this.eventClock(event) }));
  }
  private refreshClock(): void {
    const summary = this.summary;
    this.captureClock = wallClock(summary?.clockOffset, summary?.firstTick, this.utc);
  }
  private eventClock(event: NetlogEvent) {
    return {
      clock: wallClock(this.summary?.clockOffset, event.timestampMs, this.utc),
      clockTime: wallClock(this.summary?.clockOffset, event.timestampMs, this.utc, true),
    };
  }
  focusActivity(): void {
    const bars = this.overviewActivity[0]?.bars;
    if (!bars?.length) {
      return;
    }
    const busiest = bars.reduce((best, b, i) => (b.count > bars[best]!.count ? i : best), 0);
    let low = busiest,
      high = busiest;
    while (low > 0 && bars[low - 1]?.count) {
      low--;
    }
    while (bars[high + 1]?.count) {
      high++;
    }
    this.rangeAnchor = low;
    this.selectInterval(high, true);
  }

  private cancelZoom(): void {
    if (this.zoomRead) {
      void invoke("netlog_cancel_search", this.zoomRead).catch(() => undefined);
    }
    this.zoomRead = null;
    this.zoomStatus = "";
  }
  async zoomInterval(): Promise<void> {
    const range = this.range,
      summary = this.summary;
    if (!range || !summary || !this.canZoom) {
      return;
    }
    this.cancelZoom();
    const read = { traceId: this.traceId, searchId: crypto.randomUUID() };
    const focus = captureFocus(this);
    this.zoomRead = read;
    this.zoomStatus = "Reading timed records…";
    try {
      const { activity } = await invoke<NetlogEventPage>("netlog_events", {
        traceId: read.traceId,
        query: {
          timelineOnly: true,
          searchId: read.searchId,
          startMs: range.startMs,
          endMs: range.endMs,
        },
      });
      if (this.zoomRead !== read) {
        return;
      }
      this.zoomRead = null;
      if (!activity?.width) {
        this.zoomStatus = "No timed records in this selection.";
        return;
      }
      const series = activitySeries(
        activity.bins,
        activity.width,
        summary.firstTick,
        summary.activity,
      );
      const bins = timeBins(series, summary.firstTick, summary.clockOffset);
      if (!bins.length || activity.width >= (this.zoom ?? summary).intervalMs) {
        this.zoomStatus = "Select fewer columns for a closer view.";
        return;
      }
      const zoom = {
        activity: series,
        bins,
        intervalMs: activity.width,
        lastTick: activity.lastTick,
      };
      this.zoom = zoom;
      this.rangeAnchor = 0;
      this.selectInterval(bins.length - 1, true);
      if (!this.canZoom && focus()) {
        await this.$whenRendered();
        if (this.isConnected && this.zoom === zoom && this.activeTab === "Timeline" && focus()) {
          this.binControls.querySelector<HTMLButtonElement>('button[tabindex="0"]')?.focus();
        }
      }
    } catch (error: unknown) {
      if (this.zoomRead === read) {
        this.zoomRead = null;
        this.zoomStatus = describeError(error);
      }
    }
  }
  resetTimeline(): void {
    this.drag = null;
    this.cancelZoom();
    this.zoom = null;
    this.focused = false;
    this.outsideRange = "";
    if (this.summary?.bins.length) {
      this.rangeAnchor = 0;
      this.selectInterval(this.summary.bins.length - 1, true);
      const start = this.summary.firstTick ?? this.summary.bins[0]!.tick;
      this.timelineEnd =
        "+" +
        ms(
          (this.summary.lastTick ?? this.summary.bins.at(-1)!.tick + this.summary.intervalMs) -
            start,
        );
    } else {
      this.bins = [];
      this.range = null;
      this.rangeClock = "";
      this.timelineRows = [];
    }
  }

  showInterval(event: MouseEvent): void {
    if (!this.range) {
      return;
    }
    this.openFilteredEvents(event, this.range, false);
  }
  clearIntervalFilter(): void {
    this.activeRange = null;
    this.focusSearch();
    void this.loadEvents();
  }

  filterCache(event: Event): void {
    this.cacheSearch = (event.currentTarget as HTMLInputElement).value;
    this.cacheLimit = pageSize;
    this.refreshCache();
  }
  setCacheState(event: Event): void {
    this.cacheState = (event.currentTarget as HTMLSelectElement).value;
    this.cacheLimit = pageSize;
    this.refreshCache();
  }
  moreCache(): void {
    this.cacheLimit += pageSize;
    this.refreshCache();
  }
  private refreshCache(): void {
    const needle = this.cacheSearch.toLowerCase().trim();
    const rows =
      this.cache?.rows.filter(
        (row) =>
          (!needle ||
            [row.host, row.result, row.key].some((item) => item.toLowerCase().includes(needle))) &&
          (!this.cacheState ||
            (this.cacheState === "failed" && row.failed) ||
            (this.cacheState === "stale" && row.stale) ||
            this.cacheState === row.state),
      ) ?? [];
    this.cacheMatches = rows.length;
    this.cacheRows = rows.slice(0, this.cacheLimit).map((row) => ({
      ...row,
      expires: wallClock(this.summary?.clockOffset, row.expiryTick, this.utc) || row.expires,
    }));
  }
  findHost(host: string, event: MouseEvent): void {
    this.openFilteredEvents(event, null, true, host);
  }

  private openFilteredEvents(
    event: MouseEvent,
    range: Interval | null,
    grouped: boolean,
    search = "",
  ): void {
    const focus = this.startSummaryDrillDown(event);
    this.activeRange = range;
    this.grouped = grouped;
    this.searchInput.value = search;
    this.search = search;
    void this.loadEvents();
    void this.$whenRendered().then(() => {
      if (this.isConnected && this.summaryDrillDown && focus()) {
        this.focusSearch();
      }
    });
  }

  private expandedRecords(): number[] {
    return this.events.filter((row) => row.line && row.open).map((row) => row.index);
  }

  bookmark() {
    return { ...this.position(), prior: this.tab === "Events" ? undefined : this.resumeEvents };
  }

  // Line wrapping and the number of visible rows can change between tabs
  // or windows. Keep the same part of the event at the middle of the view.
  private visibleRecord(scroller: Element | null) {
    if (
      !scroller?.scrollTop ||
      !this.compactEvents ||
      this.grouped ||
      this.activeTab !== "Events"
    ) {
      return null;
    }
    const middle = scroller.getBoundingClientRect().top + scroller.clientHeight / 2;
    for (const button of this.historyPane.querySelectorAll<HTMLButtonElement>("[data-record]")) {
      const row = button.closest("li")?.getBoundingClientRect();
      if (row && row.top <= middle && middle < row.bottom) {
        return { index: Number(button.dataset.record), fraction: (middle - row.top) / row.height };
      }
    }
    return null;
  }

  private scrollPosition() {
    const scroller = this.closest(".capture-details-scroll");
    return {
      scroll: this.historyPane?.scrollTop ?? 0,
      listScroll: this.sourceList?.scrollTop ?? 0,
      // Chronological events and compact source histories scroll with the dialog.
      detailsScroll: scroller?.scrollTop ?? 0,
      visibleRecord: this.visibleRecord(scroller),
    };
  }

  private position() {
    return {
      tab: this.tab,
      zoom: this.zoom,
      rangeAnchor: this.rangeAnchor,
      rangeEnd: this.rangeEnd,
      sourceSort: this.sourceSort,
      activeRange: this.activeRange,
      utc: this.utc,
      contextNumber: this.contextNumber,
      cacheSearch: this.cacheSearch,
      cacheState: this.cacheState,
      cacheLimit: this.cacheLimit,
      matchCount: this.matchCount,
      grouped: this.grouped,
      comparison: this.comparison,
      linked: this.linked,
      comparing: this.comparing,
      drill: this.summaryDrillDown,
      summarySearch: this.summaryReturn?.search ?? null,
      searchText: this.searchInput?.value ?? this.search,
      originalChecked: this.originalInput?.checked ?? this.includeOriginal,
      search: this.search,
      includeOriginal: this.includeOriginal,
      category: this.category,
      navigation: this.navigation,
      page: this.requestedPage,
      previous: this.previousPages,
      source: this.selectedRecords ? this.activeSource : null,
      trail: this.sourceTrail,
      history: this.historyCursor,
      historyPages: this.historyPages,
      openRecords: this.pendingRestore?.openRecords ?? this.expandedRecords(),
      raw: this.rawIndex ?? this.pendingRestore?.rawIndex ?? null,
      ...(this.restoringScroll ?? this.scrollPosition()),
    };
  }

  async restoreBookmark(
    view: ReturnType<NetlogDiagnostics["bookmark"]>,
    suspended = false,
  ): Promise<void> {
    if (suspended) {
      // Keep filters and positions through Undo, including nested visits,
      // without implicitly opening any previously disclosed original JSON.
      for (const saved of [view, view.prior]) {
        if (!saved) {
          continue;
        }
        saved.raw = null;
        if (saved.summarySearch) {
          saved.summarySearch.rawIndex = null;
        }
        for (const visit of saved.trail) {
          if ("list" in visit) {
            visit.list.rawIndex = null;
          } else {
            visit.rawIndex = null;
          }
        }
      }
    }
    this.resumeEvents = view.prior;
    this.zoom = view.zoom;
    this.tab = view.tab;
    this.contextNumber = view.contextNumber;
    this.utc = view.utc;
    this.refreshClock();
    this.rangeAnchor = view.rangeAnchor;
    this.selectInterval(view.rangeEnd, true);
    this.sourceSort = view.sourceSort ?? "";
    this.activeRange = view.activeRange;
    this.cacheSearch = view.cacheSearch;
    this.cacheState = view.cacheState;
    this.cacheLimit = view.cacheLimit;
    this.refreshSnapshots();
    this.matchCount = view.matchCount;
    this.grouped = view.grouped;
    this.comparison = view.comparison;
    this.summaryDrillDown = view.drill;
    this.summaryReturn = view.drill && view.summarySearch ? { search: view.summarySearch } : null;
    this.navigation = view.navigation;
    this.search = view.search;
    this.includeOriginal = view.includeOriginal;
    this.category = view.category;
    this.previousPages = view.previous;
    if (!this.summary?.originalEventsAvailable) {
      return;
    }
    this.searchInput.value = view.searchText;
    this.originalInput.checked = view.originalChecked;
    // The list and a single-source history have independent lifetimes. A
    // newer click can replace the history without changing the list query.
    const position = { openRecords: view.openRecords, rawIndex: view.raw };
    const pending = this.loadEvents(view.page, true, view.grouped ? undefined : position);
    this.sourceTrail = view.trail;
    // A second tab switch can take a new bookmark before the list arrives.
    // Keep the requested history and its cursor available during both reads.
    if (view.source != null) {
      this.activeSource = view.source;
      this.selectedRecords = true;
      this.comparing = view.comparing;
      this.linked = view.linked;
      this.historyCursor = view.history;
      this.historyPages = view.historyPages;
      this.historyNext = this.historyPrevious = null;
      this.historyStatus = "Loading source events…";
      this.pendingRestore = position;
    }
    let history = this.historyRevision;
    const selection = this.comparison;
    const current = () =>
      this.isConnected &&
      history === this.historyRevision &&
      (!view.comparing || selection === this.comparison);
    const scroller = this.closest(".capture-details-scroll");
    const reading = trackScrollInput(scroller ?? this);
    const { scroll, listScroll, detailsScroll, visibleRecord } = view;
    const saved = { scroll, listScroll, detailsScroll, visibleRecord };
    this.restoringScroll = saved;
    try {
      await pending;
      if (!current()) {
        return;
      }
      if (view.source != null) {
        const loading = this.loadHistory(view.source, view.history, position);
        history = this.historyRevision;
        this.restoringScroll = saved;
        await loading;
      }
      if (!current() || (view.raw != null && this.rawIndex !== view.raw)) {
        return;
      }
      await this.$whenRendered();
      if (!current() || !reading.unchanged() || this.searchInput.value !== view.searchText) {
        return;
      }
      if (!this.historyPane?.scrollTop) {
        this.historyPane?.scrollTo(0, scroll);
      }
      if (!this.sourceList?.scrollTop) {
        this.sourceList?.scrollTo(0, listScroll);
      }
      if (scroller && this.activeTab === "Events" && !this.eventError && !this.historyError) {
        const row =
          visibleRecord &&
          this.historyPane
            .querySelector(`[data-record="${visibleRecord.index}"]`)
            ?.closest("li")
            ?.getBoundingClientRect();
        if (row && visibleRecord) {
          const middle = scroller.getBoundingClientRect().top + scroller.clientHeight / 2;
          scroller.scrollBy(0, row.top + row.height * visibleRecord.fraction - middle);
        } else {
          scroller.scrollTo(0, detailsScroll);
        }
      }
    } finally {
      reading.dispose();
      if (this.restoringScroll === saved) {
        this.restoringScroll = undefined;
      }
    }
  }

  changeTab(tab: string): void {
    if (this.activeTab === tab) {
      return;
    }
    this.cancelDrag();
    if (this.tab === "Events" && !this.summaryDrillDown) {
      this.resumeEvents = this.position();
    }
    if (tab === "Events" && this.resumeEvents) {
      void this.restoreBookmark({
        ...this.resumeEvents,
        prior: this.resumeEvents,
        zoom: this.zoom,
        utc: this.utc,
        rangeAnchor: this.rangeAnchor,
        rangeEnd: this.rangeEnd,
        contextNumber: this.contextNumber,
        cacheSearch: this.cacheSearch,
        cacheState: this.cacheState,
        cacheLimit: this.cacheLimit,
      });
      return;
    }
    this.tab = tab;
    this.cancelZoom();
    this.sourceSort = "";
    this.activeRange = null;
    this.snapshotLimit = pageSize;
    this.refreshSnapshots();
    this.summaryReturn = null;
    this.summaryDrillDown = false;
    this.grouped = false;
    this.sourceTrail = [];
    this.category = "";
    this.search = "";
    this.includeOriginal = false;
    if (this.searchInput) {
      this.searchInput.value = "";
    }
    if (this.originalInput) {
      this.originalInput.checked = false;
    }
    this.navigation = null;
    void this.loadEvents();
  }

  tabKey(event: KeyboardEvent): void {
    const buttons = Array.from((event.currentTarget as HTMLElement).querySelectorAll("button"));
    let index = buttons.indexOf(event.target as HTMLButtonElement);
    if (event.key === "Home") {
      index = 0;
    } else if (event.key === "End") {
      index = buttons.length - 1;
    } else if (event.key === "ArrowRight") {
      index = (index + 1) % buttons.length;
    } else if (event.key === "ArrowLeft") {
      index = (index + buttons.length - 1) % buttons.length;
    } else {
      return;
    }
    event.preventDefault();
    const name = this.tabs[index]?.name;
    if (!name) {
      return;
    }
    buttons[index]?.focus();
    this.changeTab(name);
  }

  changeMode(grouped: boolean): void {
    if (this.grouped === grouped || this.navigation) {
      return;
    }
    this.grouped = grouped;
    this.sourceTrail = [];
    this.navigation = null;
    void this.loadEvents();
  }

  async viewRequest(originalRequestId: string): Promise<void> {
    this.cancelZoom();
    this.tab = "Events";
    this.summaryDrillDown = false;
    this.refreshSnapshots();
    this.activeRange = null;
    this.grouped = false;
    this.sourceTrail = [];
    void this.navigate({ originalRequestId });
    const focus = captureFocus(this);
    await this.$whenRendered();
    if (this.isConnected && this.navigation?.originalRequestId === originalRequestId && focus()) {
      this.focusSearch();
    }
  }

  @observable pageClock = "";
  @observable compactEvents = false;
  eventsChanged(): void {
    this.pageClock = this.events.find((event) => event.clock)?.clock ?? "";
    this.compactEvents = !!this.events[0]?.line;
    this.allRecordsOpen = this.events.length > 0 && this.events.every((event) => event.open);
  }

  toggleRecord(index: number): void {
    if (this.rawIndex === index) {
      void this.showRaw(null);
    }
    this.events = this.events.map((row) =>
      row.index === index ? { ...row, open: !row.open } : row,
    );
  }

  toggleAllRecords(): void {
    const open = !this.allRecordsOpen;
    if (!open && this.rawIndex != null) {
      void this.showRaw(null);
    }
    this.events = this.events.map((row) => ({ ...row, open }));
  }

  private present(
    events: NetlogEvent[],
    source?: NetlogEvent["sourceInfo"],
    openRecords: number[] = [],
  ) {
    const included = this.comparing ? this.comparison : this.linked;
    const compact =
      !!source ||
      this.comparing ||
      this.linked.length > 0 ||
      this.navigation?.sourceId != null ||
      (this.activeTab === "Events" && !this.grouped && !this.navigation?.originalRequestId);
    return events.map((event) => ({
      ...event,
      links: event.dependencies.map((peer) => ({
        ...peer,
        canJoin:
          event.sourceId != null &&
          event.sourceId !== peer.sourceId &&
          included.length < pageSize &&
          !included.some((source) => source.id === peer.sourceId),
      })),
      heading: eventHeading(event),
      line: compact ? recordLine(event, source) : null,
      open: !compact || openRecords.includes(event.index),
      ...this.eventClock(event),
      expanded: "false",
      timing: eventTiming(event),
      host: hostLabel(event.fields),
    }));
  }

  private updateSelection(entries: Array<{ id: NetlogSourceId; label: string }>): void {
    const unique = new Map(entries.map((item) => [item.id, item.label]));
    this.selectionNotice = unique.size > pageSize ? "Compare up to 50 sources at a time." : "";
    this.comparison = Array.from(unique, ([id, label]) => ({ id, label })).slice(0, pageSize);
    // Comparison cursors belong to one selection. Keep intervening single-source visits.
    this.sourceTrail = this.sourceTrail.filter(
      (visit) => !("comparing" in visit && visit.comparing),
    );
    this.sources = this.sources.map((row) => ({ ...row, checked: this.isChecked(row.id) }));
    if (this.comparing) {
      if (this.comparison.length < 2) {
        void this.backToSources();
      } else {
        void this.compare(false);
      }
    }
  }

  private isChecked(id?: NetlogSourceId): boolean {
    return this.comparison.some((item) => item.id === id);
  }

  markSource(id: NetlogSourceId, event: MouseEvent): void {
    const row = this.sources.find((source) => source.id === id);
    if (!row) {
      return;
    }
    const items = [...this.comparison];
    const anchor = this.sources.findIndex((source) => source.id === this.anchor);
    if (event.shiftKey && anchor >= 0) {
      const index = this.sources.indexOf(row);
      for (const source of this.sources.slice(
        Math.min(anchor, index),
        Math.max(anchor, index) + 1,
      )) {
        if (source.id != null) {
          items.push({ id: source.id, label: source.label });
        }
      }
    } else {
      this.anchor = id;
      if (this.isChecked(id)) {
        this.updateSelection(items.filter((item) => item.id !== id));
        return;
      }
      if (!items.length && this.selected?.id != null && this.selected.id !== id) {
        items.push({ id: this.selected.id, label: this.selected.label });
      }
      items.push({ id, label: row.label });
    }
    this.updateSelection(items);
  }

  sourceKey(event: KeyboardEvent): void {
    if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "a") {
      event.preventDefault();
      event.stopPropagation();
      this.updateSelection(
        this.sources.flatMap((row) => (row.id == null ? [] : [{ id: row.id, label: row.label }])),
      );
    }
  }

  clearSelection(): void {
    this.anchor = null;
    this.updateSelection([]);
  }

  async compare(moveFocus = true): Promise<void> {
    const first = this.comparison[0];
    if (!first || this.comparison.length < 2) {
      return;
    }
    const focus = captureFocus(this);
    this.selectedButton = null;
    this.selected = null;
    this.sourceTrail = [];
    this.linked = [];
    this.comparing = true;
    this.selectedRecords = true;
    this.historyPages = [];
    const pending = this.loadHistory(first.id, {});
    const selection = this.comparison;
    await this.$whenRendered();
    if (
      moveFocus &&
      this.isConnected &&
      this.comparing &&
      this.comparison === selection &&
      focus()
    ) {
      if (!this.sourceList?.getClientRects().length) {
        this.historyPane.scrollIntoView({ block: "start" });
      }
      this.historyPane.focus({ preventScroll: true });
    }
    await pending;
  }

  showTogether(
    row: NetlogEvent | null,
    peer: NetlogEvent["dependencies"][number],
    event: MouseEvent,
  ): void {
    const id = row?.sourceId ?? this.selected?.id;
    if (id == null || id === peer.sourceId) {
      return;
    }
    const sources = this.comparing ? this.comparison : this.linked;
    const included = sources.length
      ? sources
      : [{ id, label: row ? sourceIdentity(row) : this.selected!.label }];
    const linked = [
      ...included,
      {
        id: peer.sourceId,
        label: [peer.sourceType, peer.sourceDisplayId ?? peer.sourceId].join(" "),
      },
    ];
    void this.selectSource(id, event, true, row?.index, linked);
  }

  async selectSource(
    id: NetlogSourceId,
    event?: MouseEvent,
    related = false,
    target?: number,
    linked: SourceSet = [],
  ): Promise<void> {
    if (this.grouped && !related && event && (event.ctrlKey || event.metaKey || event.shiftKey)) {
      this.markSource(id, event);
      return;
    }
    const link = (event?.currentTarget as HTMLButtonElement | null)?.dataset.sourceLink ?? null;
    if (!this.grouped) {
      if (!this.eventsOnly && !this.summaryDrillDown && this.tab !== "Events" && event) {
        this.showSourceEvents(id, event);
        return;
      }
      this.sourceTrail = [
        ...this.sourceTrail,
        { navigation: this.navigation, list: this.currentSearch(), link, scroll: 0 },
      ];
      const pending = this.navigate(
        linked.length ? { linked } : { sourceId: id },
        undefined,
        target,
      );
      this.focusSearch();
      return target == null ? pending : this.revealRecord(target, pending);
    }
    if (
      !linked.length &&
      target != null &&
      this.activeSource === id &&
      this.events[0]?.index === target
    ) {
      if (!this.events[0].open) {
        this.toggleRecord(target);
      }
      this.historyPane.scrollTo(0, 0);
      this.historyPane.focus({ preventScroll: true });
      return;
    }
    if (!related) {
      this.anchor = id;
      this.selectedButton = event?.currentTarget as HTMLButtonElement | null;
      this.sourceTrail = [];
    } else if (this.activeSource != null) {
      this.sourceTrail = [
        ...this.sourceTrail,
        {
          id: this.activeSource,
          comparing: this.comparing,
          linked: this.linked,
          page: this.historyCursor,
          previous: this.historyPages,
          openRecords: this.expandedRecords(),
          rawIndex: this.rawIndex,
          link,
          scroll: this.historyPane.scrollTop,
        },
      ];
    }
    this.comparing = false;
    this.linked = linked;
    this.selectedRecords = true;
    this.historyPages = [];
    const focus = captureFocus(this);
    const pending =
      target == null
        ? this.loadHistory(id, {})
        : this.loadHistory(
            id,
            { focusRecord: target },
            {
              openRecords: [target],
              rawIndex: null,
            },
          );
    const revision = this.historyRevision;
    await this.$whenRendered();
    if (
      this.isConnected &&
      revision === this.historyRevision &&
      this.selectedRecords &&
      this.activeSource === id &&
      focus()
    ) {
      // In a narrow window the source list gives way to the history. Bring the
      // records into view immediately, before a slow read can move the user.
      if (!this.sourceList?.getClientRects().length) {
        this.historyPane?.scrollIntoView({ block: "start" });
      } else if (!related) {
        // Rows may wrap when the history takes part of the list width.
        this.selectedButton?.scrollIntoView({ block: "nearest" });
      }
      this.historyPane?.focus({ preventScroll: true });
      if (target != null) {
        return this.revealRecord(target, pending);
      }
    }
    await pending;
  }

  private async revealRecord(index: number, pending: Promise<void>): Promise<void> {
    const revision = this.historyRevision;
    const draft = this.searchInput.value;
    const focus = captureFocus(this);
    const reading = trackScrollInput(this.closest(".capture-details-scroll") ?? this);
    const current = () =>
      this.isConnected &&
      revision === this.historyRevision &&
      focus() &&
      reading.unchanged() &&
      this.searchInput.value === draft;
    try {
      await pending;
      if (!current()) {
        return;
      }
      await this.$whenRendered();
      if (current()) {
        const record = this.historyPane.querySelector<HTMLButtonElement>(
          `[data-record="${index}"]`,
        );
        record?.focus({ preventScroll: true });
        record?.closest("li")?.scrollIntoView({ block: "nearest" });
      }
    } finally {
      reading.dispose();
    }
  }

  private async returnToVisit(last: SourceVisit): Promise<void> {
    let pending: Promise<void>;
    if ("list" in last) {
      pending = this.navigate(last.navigation, last.list);
      this.focusSearch();
    } else {
      this.comparing = last.comparing;
      this.linked = last.linked;
      if (this.comparing) {
        this.selected = null;
      }
      this.historyPages = last.previous;
      pending = this.loadHistory(last.id, last.page, last);
    }
    const revision = this.historyRevision;
    const focus = captureFocus(this);
    const reading = trackScrollInput(this);
    const current = () =>
      this.isConnected && revision === this.historyRevision && reading.unchanged() && focus();
    try {
      await pending;
      if (!current()) {
        return;
      }
      await this.$whenRendered();
      if (!current()) {
        return;
      }
      if (last.scroll && !this.historyPane.scrollTop) {
        this.historyPane.scrollTo(0, last.scroll);
      }
      if (last.link) {
        const target = this.historyPane.querySelector<HTMLButtonElement>(
          `[data-source-link="${CSS.escape(last.link)}"]`,
        );
        const disclosure = target?.closest("details");
        if (disclosure) {
          disclosure.open = true;
        }
        target?.focus({ preventScroll: true });
        target?.scrollIntoView({ block: "nearest" });
      }
    } finally {
      reading.dispose();
    }
  }

  async backToSources(): Promise<void> {
    const last = this.sourceTrail.at(-1);
    if (last) {
      this.sourceTrail = this.sourceTrail.slice(0, -1);
      return this.returnToVisit(last);
    }
    const target =
      this.sourceList?.querySelector<HTMLButtonElement>(".source-row[data-active]") ??
      this.selectedButton;
    this.cancelHistory();
    this.cancelRawRead();
    this.pendingRestore = undefined;
    this.rawGeneration++;
    this.rawIndex = null;
    this.comparing = false;
    this.linked = [];
    this.selectedRecords = false;
    this.selected = null;
    this.events = [];
    const focus = captureFocus(this);
    await this.$whenRendered();
    if (this.isConnected && !this.selectedRecords && focus()) {
      if (target?.isConnected) {
        target.focus({ preventScroll: true });
        target.scrollIntoView({ block: "nearest" });
      } else {
        this.focusSearch();
      }
    }
  }

  private describeSource(row: NetlogEvent) {
    // Opening a source fetches its unfiltered history. Retain the step
    // matches from the source list when paging or refreshing Traffic links.
    const matches =
      row.sourceInfo?.matchingRequestIds ??
      (this.selected?.id === row.sourceId ? this.selected?.matchingRequestIds : undefined);
    return sourceView(
      row,
      this.summary?.firstTick ?? null,
      matches,
      this.activeRange?.requestOutcome,
    );
  }

  async loadHistory(
    id: NetlogSourceId,
    cursor: PageCursor,
    restore?: EventPosition,
  ): Promise<void> {
    this.cancelHistory();
    this.pendingRestore = restore;
    this.cancelRawRead();
    this.rawGeneration++;
    this.rawIndex = null;
    this.loadingLinks = false;
    this.linksError = "";
    const read = { traceId: this.traceId, searchId: crypto.randomUUID() };
    this.historyRead = read;
    if (this.linked.length) {
      this.selected = null;
    } else if (!this.comparing && this.selected?.id !== id) {
      this.selected = this.sources.find((source) => source.id === id) ?? null;
    }
    this.activeSource = id;
    this.historyCursor = cursor;
    this.historyStatus = "Loading source events…";
    this.historyError = "";
    this.historyNext = this.historyPrevious = null;
    this.events = [];
    this.historyPane?.scrollTo(0, 0);
    const revision = this.historyRevision;
    const current = () => this.isConnected && revision === this.historyRevision;
    try {
      const page = await invoke<NetlogEventPage>("netlog_events", {
        traceId: read.traceId,
        query: {
          search: "",
          ...(this.comparing
            ? { compareSources: this.comparison.map((item) => item.id) }
            : this.linked.length
              ? { chronological: true, linkedSources: this.linked.map((item) => item.id) }
              : { chronological: true, sourceId: id }),
          searchId: read.searchId,
          limit: pageSize,
          ...cursor,
        },
      });
      if (!current()) {
        return;
      }
      if (!this.comparing && !this.linked.length && page.events[0]) {
        this.selected = this.describeSource(page.events[0]);
      } else {
        this.selected = null;
      }
      this.events = this.present(page.events, this.selected?.info, restore?.openRecords);
      this.historyNext = page.nextCursor;
      this.historyPrevious = page.previousCursor;
      this.historyStatus = page.events.length ? "" : "No events were recorded for this source.";
    } catch (error: unknown) {
      if (current()) {
        this.historyStatus = "";
        this.historyError = describeError(error);
      }
      return;
    } finally {
      if (current()) {
        this.historyRead = null;
        void this.refreshLinks();
      }
    }
    if (current()) {
      await this.restoreOriginal(restore);
    }
  }

  historyPage(direction: number): void {
    const id = this.activeSource;
    if (id == null) {
      return;
    }
    let cursor = this.historyCursor;
    if (direction > 0 && this.historyNext != null) {
      this.historyPages.push(cursor);
      cursor = { after: this.historyNext };
    }
    if (direction < 0 && this.historyPrevious != null) {
      cursor = this.historyPages.pop() ?? { before: this.historyPrevious };
    }
    this.historyPane.focus({ preventScroll: true });
    void this.loadHistory(id, cursor, direction === 0 ? this.pendingRestore : undefined);
  }

  summaryChanged(): void {
    this.resumeEvents = undefined;
    this.sourceSort = "";
    this.browserLine =
      this.summary?.browser
        .filter((f) => ["Browser", "Version", "Platform"].includes(f.label))
        .map((f) => f.value)
        .join(" · ") ?? "";
    this.overviewActivity =
      this.summary?.activity.filter((row) => row.label === "Timed events") ?? [];
    this.intervalLabel = ms(this.summary?.intervalMs);
    let gap = 0,
      longest = 0;
    for (const bar of this.overviewActivity[0]?.bars ?? []) {
      gap = bar.count ? 0 : gap + 1;
      longest = Math.max(longest, gap);
    }
    this.activityGap =
      longest >= 3
        ? ms(longest * (this.summary?.intervalMs ?? 0)) + " without recorded activity"
        : "";
    this.comparison = [];
    this.activeRange = null;
    this.utc = false;
    this.refreshClock();
    this.cacheSearch = "";
    this.cacheState = "";
    this.cacheLimit = pageSize;
    this.contextNumber = 1;
    this.resetTimeline();
    this.anchor = null;
    this.selectionNotice = "";
    this.tab = "Overview";
    this.grouped = false;
    this.refreshSnapshots();
    this.summaryReturn = null;
    this.summaryEventHeight = null;
    this.summaryDrillDown = false;
    if (!this.eventsOnly) {
      this.navigation = null;
    }
    const summary = this.summary;
    this.availableRequests.clear();
    this.dns = this.summaryRows("dns", pageSize);
    this.connections = this.summaryRows("connections", pageSize);
    void this.refreshSummaryLinks();
    if (summary) {
      this.requestSteps =
        quantity(summary.requestCount, "request step") +
        " · " +
        quantity(summary.requestSourceCount, "request source");
      this.failureCount = quantity(summary.failedEventCount, "failure event");
      this.diagnosticCount = quantity(summary.failedEventCount, "diagnostic event");
      this.lookupCount = summary.dnsLookups
        ? `${quantity(summary.dnsLookups, "lookup start")} recorded`
        : "No lookup starts recorded";
      this.dnsFailureCount = quantity(summary.dnsFailures, "DNS failure event");
      this.socketCount = quantity(summary.socketCount, "socket");
      this.socketFailureCount = quantity(summary.socketFailures, "connection failure event");
      this.secureConnectionCount = quantity(summary.tlsHandshakes, "secure connection attempt");
      this.tlsFailureCount = quantity(summary.tlsFailures, "TLS failure event");
      this.findings = [
        { icon: "dns", count: summary.dnsFailures, label: this.dnsFailureCount },
        { icon: "socket", count: summary.socketFailures, label: this.socketFailureCount },
        { icon: "tls", count: summary.tlsFailures, label: this.tlsFailureCount },
        {
          icon: "request",
          count: summary.requestFailures,
          label: quantity(summary.requestFailures, "request failure event"),
        },
        {
          icon: "other",
          count: summary.otherFailures,
          label: quantity(summary.otherFailures, "other failure event"),
        },
      ]
        .filter((row) => row.count)
        .map((row) => ({
          ...row,
          category: row.icon + ":failures",
          example: summary.examples[row.icon],
        }));
    }
    this.sourceTrail = [];
    this.category = "";
    this.search = "";
    this.includeOriginal = false;
    if (this.originalInput) {
      this.originalInput.checked = false;
    }
    this.events = [];
    this.nextCursor = this.previousCursor = null;
    this.hasPrevious = this.hasNext = false;
    if (this.searchInput) {
      this.searchInput.value = "";
    }
    void this.loadEvents();
  }

  private summaryLinksRevision = 0;
  private availableRequests = new Set<string>();

  private summaryRows(section: "dns" | "connections", count: number) {
    return (this.summary?.[section].slice(0, count) ?? []).map((row) => ({
      ...row,
      originalRequestIds: row.originalRequestIds.filter((id) => this.availableRequests.has(id)),
    }));
  }

  moreSources(section: "dns" | "connections"): void {
    this[section] = this.summaryRows(section, this[section].length + pageSize);
    void this.refreshSummaryLinks();
  }

  // The saved summary remembers original IDs even after individual requests
  // leave Traffic. Resolve the displayed rows together, including on reopen.
  private async refreshSummaryLinks(): Promise<void> {
    const revision = ++this.summaryLinksRevision;
    const { traceId, summary } = this;
    this.summaryLinksError = "";
    if (!summary || !traceId || this.eventsOnly) {
      return;
    }
    const rows = [
      ...summary.dns.slice(0, this.dns.length),
      ...summary.connections.slice(0, this.connections.length),
    ];
    const originalIds = [...new Set(rows.flatMap((row) => row.originalRequestIds))];
    if (!originalIds.length) {
      return;
    }
    const current = () =>
      this.isConnected && revision === this.summaryLinksRevision && traceId === this.traceId;
    try {
      const ids = await invoke<string[]>("netlog_available_requests", { traceId, originalIds });
      if (!current()) {
        return;
      }
      this.availableRequests = new Set(ids);
    } catch (error: unknown) {
      if (!current()) {
        return;
      }
      this.availableRequests.clear();
      this.summaryLinksError = "Traffic links unavailable. " + describeError(error);
    }
    this.dns = this.summaryRows("dns", this.dns.length);
    this.connections = this.summaryRows("connections", this.connections.length);
  }

  private linksPending = false;

  requestLinksChanged(): void {
    void this.refreshSummaryLinks();
    this.linksPending = true;
    void this.refreshLinks();
  }

  // Refresh only the links on the displayed records. Replaying the entire
  // search would replace the draft, expanded JSON and reading position.
  private async refreshLinks(): Promise<void> {
    if (!this.linksPending || this.eventBusy || this.historyRead || this.loadingLinks) {
      return;
    }
    this.linksPending = false;
    if (!this.events.length || !this.summary?.originalEventsAvailable) {
      return;
    }
    this.loadingLinks = true;
    this.linksError = "";
    const revision = this.historyRevision;
    const current = () => this.isConnected && this.historyRevision === revision;
    const sourceId = this.selected?.id;
    const pending = new Map(this.events.map((row) => [row.index, row.requests.length]));
    const updates = new Map<number, NetlogEvent>();
    try {
      // Responses are bounded by both record count and serialized size.
      // Preserve extra pages the user opened with Show more requests.
      while (pending.size) {
        const index = pending.keys().next().value;
        if (index === undefined) {
          break;
        }
        const requestOffset = updates.get(index)?.requests.length ?? 0;
        const records = requestOffset
          ? [index]
          : [...pending.keys()].filter((id) => !updates.has(id));
        const page = await invoke<NetlogEventPage>("netlog_events", {
          traceId: this.traceId,
          query: {
            search: "",
            records,
            sourceId,
            requestOffset,
            limit: pageSize,
            searchId: crypto.randomUUID(),
          },
        });
        if (!current() || this.linksPending) {
          return;
        }
        if (
          !page.events.length ||
          page.events.some(
            (row) => !records.includes(row.index) || (row.requestsLimited && !row.requests.length),
          )
        ) {
          throw new Error("Request links unavailable.");
        }
        for (const row of page.events) {
          const prior = updates.get(row.index);
          if (prior) {
            row.requests = [...prior.requests, ...row.requests];
          }
          updates.set(row.index, row);
          if (!row.requestsLimited || row.requests.length >= (pending.get(row.index) ?? 0)) {
            pending.delete(row.index);
          }
        }
      }
      const refreshed = [...updates.values()].find(
        (row) => row.sourceInfo && row.sourceId === sourceId,
      );
      if (refreshed && this.selected) {
        // Rebuild the displayed steps too, including their current Traffic links.
        this.selected = this.describeSource(refreshed);
      }
      this.events = this.events.map((row) => {
        const update = updates.get(row.index);
        return update
          ? { ...row, requests: update.requests, requestsLimited: update.requestsLimited }
          : row;
      });
    } catch (error: unknown) {
      if (current()) {
        this.linksError = describeError(error);
      }
    } finally {
      if (current()) {
        this.loadingLinks = false;
        void this.refreshLinks();
      }
    }
  }

  async moreRequests(index: number): Promise<void> {
    const event = this.events.find((row) => row.index === index);
    if (!event || this.loadingLinks || this.eventBusy) {
      return;
    }
    const history = this.historyRevision;
    const current = () =>
      this.isConnected &&
      history === this.historyRevision &&
      this.events.some((row) => row.index === index);
    this.loadingLinks = true;
    this.linksError = "";
    try {
      const page = await invoke<NetlogEventPage>("netlog_events", {
        traceId: this.traceId,
        query: {
          records: [index],
          requestOffset: event.requests.length,
          limit: 1,
          searchId: crypto.randomUUID(),
        },
      });
      if (!current()) {
        return;
      }
      const next = page.events[0];
      if (!next || next.index !== index) {
        throw new Error("Request links unavailable.");
      }
      this.events = this.events.map((row) =>
        row.index === index
          ? {
              ...row,
              requests: [...row.requests, ...next.requests],
              requestsLimited: next.requestsLimited,
            }
          : row,
      );
    } catch (error: unknown) {
      if (current()) {
        this.linksError = describeError(error);
      }
    } finally {
      if (current()) {
        this.loadingLinks = false;
        void this.refreshLinks();
      }
    }
  }

  sortSources(event: Event): void {
    this.sourceSort = (event.currentTarget as HTMLSelectElement).value;
    const applied = this.search;
    this.search = applied.replace(/(^|\s)-?sort:\S+/giu, "").trim();
    if (this.searchInput.value.trim() === applied) {
      this.searchInput.value = this.search;
    }
    void this.loadEvents();
  }

  submitSearch(event: SubmitEvent): void {
    event.preventDefault();
    this.search = this.searchInput.value.trim();
    this.includeOriginal = this.originalInput.checked;
    void this.loadEvents();
  }

  filterChanged(event: Event): void {
    this.category = (event.currentTarget as HTMLSelectElement).value;
    this.search = this.searchInput.value.trim();
    this.includeOriginal = this.originalInput.checked;
    void this.loadEvents();
  }

  async showFailures(category: string, event: MouseEvent): Promise<void> {
    const focus = this.startSummaryDrillDown(event);
    this.navigation = null;
    this.category = category;
    this.search = "";
    this.includeOriginal = false;
    if (this.originalInput) {
      this.originalInput.checked = false;
    }
    this.searchInput.value = "";
    void this.loadEvents();
    await this.$whenRendered();
    if (this.isConnected && this.summaryDrillDown && this.category === category && focus()) {
      this.searchInput.focus();
    }
  }

  async movePage(direction: number, event: MouseEvent): Promise<void> {
    const cursor = direction < 0 ? this.previousCursor : this.nextCursor;
    if (this.eventBusy || cursor == null) {
      return;
    }
    const button = event.currentTarget as HTMLButtonElement;
    const focus = captureFocus(this);
    let page: PageCursor;
    if (direction < 0) {
      page = this.previousPages.pop() ?? { before: cursor };
    } else {
      this.previousPages.push(this.requestedPage);
      page = { after: cursor };
    }
    const loading = this.loadEvents(page, true);
    const generation = this.eventsGeneration;
    const current = () => this.isConnected && generation === this.eventsGeneration;
    await loading;
    if (!current()) {
      return;
    }
    await this.$whenRendered();
    if (current() && focus() && (!button.isConnected || button.disabled)) {
      this.searchInput.focus({ preventScroll: true });
    }
  }

  retryEvents(): void {
    this.searchInput?.focus({ preventScroll: true });
    // A list failure can coexist with a working history and its own navigation.
    // Only a new search or a page change should replace that history.
    void this.readPage(this.requestedPage, this.grouped ? undefined : this.pendingRestore);
  }

  loadEvents(
    cursors: PageCursor = {},
    keepPageHistory = false,
    restore?: EventPosition,
  ): Promise<void> {
    if (!keepPageHistory) {
      this.previousPages = [];
      this.matchCount = undefined;
    }
    this.pendingRestore = restore;
    if (!restore) {
      this.summaryEventHeight = null;
    }
    this.cancelHistory();
    // A new source list replaces the split-pane history. Chronological
    // navigation keeps its own trail while it loads linked event lists.
    if (this.grouped) {
      this.sourceTrail = [];
    }
    this.linked = this.navigation?.linked ?? [];
    this.selected = null;
    this.comparing = false;
    this.selectedRecords = false;
    this.sources = [];
    this.historyStatus = "";
    this.historyError = "";
    this.loadingLinks = false;
    this.linksError = "";
    this.rawGeneration++;
    this.cancelRawRead();
    this.rawIndex = null;
    this.rawJson = "";
    this.rawSource = null;
    this.rawStatus = "";
    this.events = [];
    return this.readPage(cursors, restore);
  }

  private async readPage(cursors: PageCursor, restore?: EventPosition): Promise<void> {
    this.cancelSearch();
    const generation = ++this.eventsGeneration;
    if (
      !this.summary?.originalEventsAvailable ||
      !this.traceId ||
      (!this.eventsOnly && !this.summaryDrillDown && this.tab !== "Events")
    ) {
      this.events = [];
      this.pendingRestore = undefined;
      this.summaryEventHeight = null;
      this.eventBusy = false;
      this.eventError = "";
      this.eventStatus = "";
      return;
    }
    const current = () => this.isConnected && generation === this.eventsGeneration;
    this.requestedPage = cursors;
    this.eventBusy = true;
    this.eventError = "";
    this.eventStatus = "Loading recorded events…";
    const [category, failure] = this.category.split(":");
    const filters = parseSearch(this.search);
    this.sortError =
      filters.sortError ||
      (filters.sourceSort && !this.grouped ? "Sorting applies in the Sources view." : "");
    if (filters.sourceSort && this.grouped) {
      this.sourceSort = filters.sourceSort;
    }
    const countMatches =
      this.activeTab === "Events" && cursors.before == null && cursors.after == null;
    const traceId = this.traceId;
    const searchId = crypto.randomUUID();
    this.activeSearch = { traceId, searchId };
    try {
      const page = await invoke<NetlogEventPage>("netlog_events", {
        traceId,
        query: {
          search: filters.search,
          sourceIds: filters.sourceIds,
          sourceTypes: filters.sourceTypes,
          countMatches,
          earlierOnly: this.activeRange?.earlierOnly,
          startMs: this.activeRange?.startMs,
          endMs: this.activeRange?.endMs,
          includeOriginal: this.includeOriginal,
          groupSources: this.grouped,
          chronological: !this.grouped,
          sourceSort: (this.grouped && this.sourceSort) || undefined,
          requestOutcome: this.activeRange?.requestOutcome,
          category: category || null,
          failuresOnly: !!failure || filters.failuresOnly,
          limit: pageSize,
          searchId,
          ...cursors,
          sourceId: this.navigation?.sourceId,
          records: this.navigation?.records,
          originalRequestId: this.navigation?.originalRequestId,
          linkedSources: this.navigation?.linked?.map((item) => item.id),
        },
      });
      if (!current()) {
        return;
      }
      if (this.grouped) {
        this.sources = page.events.map((row) => ({
          ...this.describeSource(row),
          checked: this.isChecked(row.sourceId),
          active: row.sourceId === this.selected?.id,
        }));
        this.sourceList?.scrollTo(0, 0);
      } else {
        this.events = this.present(page.events, undefined, restore?.openRecords);
        if (this.navigation?.sourceId != null && page.events[0]) {
          this.selected = this.describeSource(page.events[0]);
          this.navigationLabel = "Source " + sourceDisplayId(page.events[0]);
        }
      }
      this.nextCursor = page.nextCursor;
      this.previousCursor = page.previousCursor;
      this.hasNext = page.nextCursor != null;
      this.hasPrevious = page.previousCursor != null;
      if (countMatches) {
        this.matchCount = page.matched;
      }
      const paged = this.hasPrevious || this.hasNext;
      this.eventStatus = page.events.length
        ? paged && this.matchCount != null
          ? page.events.length +
            " of " +
            quantity(this.matchCount, this.grouped ? "source" : "event")
          : quantity(page.events.length, this.grouped ? "source" : "event") +
            (paged ? " shown" : "")
        : this.grouped
          ? "No matching sources."
          : "No matching events.";
    } catch (error: unknown) {
      if (current()) {
        // A summary link may start a source history independently of the
        // source list. A failed list read must not erase a successful history.
        if (!this.grouped) {
          this.events = [];
        }
        this.nextCursor = this.previousCursor = null;
        this.hasPrevious = this.hasNext = false;
        this.eventStatus = "";
        this.eventError = describeError(error);
      }
      return;
    } finally {
      if (current()) {
        this.eventBusy = false;
        this.activeSearch = null;
        void this.refreshLinks();
      }
    }
    if (!current()) {
      return;
    }
    if (!this.grouped) {
      await this.restoreOriginal(restore);
    }
    if (current()) {
      this.summaryEventHeight = null;
    }
  }

  private async restoreOriginal(restore?: EventPosition): Promise<void> {
    this.pendingRestore = undefined;
    const restoreRawIndex = restore?.rawIndex;
    if (
      restoreRawIndex != null &&
      this.events.some(
        (event) => event.index === restoreRawIndex && event.open && event.rawAvailable,
      )
    ) {
      await this.showRaw(restoreRawIndex);
    }
  }

  async toggleRaw(index: number): Promise<void> {
    if (this.eventBusy) {
      return;
    }
    this.summaryEventHeight = null;
    await this.showRaw(this.rawIndex === index ? null : index);
  }

  private async showRaw(index: number | null): Promise<void> {
    const generation = ++this.rawGeneration;
    this.cancelRawRead();
    this.rawIndex = index;
    this.events = this.events.map((event) => {
      const expanded = String(event.index === this.rawIndex);
      return expanded === event.expanded ? event : { ...event, expanded };
    });
    this.rawJson = "";
    this.rawSource = null;
    this.rawStatus = this.rawIndex == null ? "" : "Loading original event…";
    if (index == null) {
      return;
    }
    const current = () => this.isConnected && generation === this.rawGeneration;
    const read = { traceId: this.traceId, searchId: crypto.randomUUID() };
    this.activeRawRead = read;
    try {
      const original = await invoke<NetlogRawEvent>("netlog_raw_event", { ...read, index });
      if (current()) {
        this.rawJson = original.json;
        this.rawSource = original.truncated
          ? { kind: "event", traceId: read.traceId, index }
          : null;
        this.rawStatus = original.truncated ? "This original event preview is truncated." : "";
      }
    } catch (error: unknown) {
      if (current()) {
        this.rawStatus = "Original event unavailable. " + describeError(error);
      }
    } finally {
      if (this.activeRawRead === read) {
        this.activeRawRead = null;
      }
    }
  }

  openRequest(originalId: string, id: string | null, event: MouseEvent, reveal = false): void {
    // DNS and connection summaries remain usable while the event list loads.
    if (id !== null && this.eventBusy) {
      return;
    }
    this.$emit("netlog-request-link", {
      traceId: this.traceId,
      originalId,
      id,
      button: event.currentTarget as HTMLButtonElement,
      reveal,
      utc: this.utc,
    } satisfies NetlogRequestLink);
  }
}

NetlogDiagnostics.define("netlog-diagnostics");
