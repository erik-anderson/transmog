import { WebUIElement, attr, observable } from "@microsoft/webui-framework";
import { parseSearch, wallClock, type Interval } from "./exploration.js";
import {
  eventTiming,
  hostLabel,
  recordLine,
  sourceDisplayId,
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
} from "./models.js";

const pageSize = 50;
type PageCursor = { after?: number; before?: number };
type EventPosition = { openRecords: number[]; rawIndex: number | null };
type EventSearch = EventPosition & {
  search: string;
  searchText: string;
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

  tabChanged(): void {
    this.tabs = viewTabs(this.tab);
  }
  @observable bins: NetlogSummary["bins"] = [];
  @observable timelineRows: Array<NetlogSummary["activity"][number] & { subtotal: string }> = [];
  @observable range: Interval | null = null;
  @observable rangeClock = "";
  @observable timelineEnd = "";
  @observable activeRange: Interval | null = null;
  @observable utc = false;
  @observable cacheRows: NonNullable<NetlogSummary["cache"]>["rows"] = [];
  @observable cacheMatches = 0;
  @observable cacheSearch = "";
  @observable cacheState = "";
  private cacheLimit = pageSize;
  private rangeAnchor = 0;
  private rangeEnd = 0;
  private matchCount: number | undefined;
  binControls!: HTMLElement;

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
  @observable sections: NonNullable<NetlogSummary["snapshots"]> = [];
  @observable moreSnapshots = false;
  @observable selectedRecords = false;
  @observable comparison: Array<{ id: NetlogSourceId; label: string }> = [];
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
    } else if ("list" in last && last.navigation?.sourceId == null) {
      this.backLabel = last.navigation?.originalRequestId
        ? "Back to request events"
        : "Back to events";
    } else {
      this.backLabel =
        "comparing" in last && last.comparing ? "Back to comparison" : "Back to previous source";
    }
  }
  private historyRevision = 0;
  private historyRead: { traceId: string; searchId: string } | null = null;
  private activeSource: NetlogSourceId | null = null;
  private historyPages: PageCursor[] = [];
  private historyCursor: PageCursor = {};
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
    this.linksPending = false;
    this.loadingLinks = false;
    const active = this.historyRead;
    this.historyRead = null;
    if (active) {
      void invoke("netlog_cancel_search", active).catch(() => {});
    }
  }

  disconnectedCallback(): void {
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
    this.navigationLabel = this.navigation?.records?.length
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

  private navigate(navigation: NetlogNavigation | null, origin?: EventSearch): Promise<void> {
    this.navigation = navigation;
    this.search = origin?.search ?? "";
    this.includeOriginal = origin?.includeOriginal ?? false;
    if (this.originalInput) {
      this.originalInput.checked = origin?.originalChecked ?? false;
    }
    this.category = origin?.category ?? "";
    if (this.searchInput) {
      this.searchInput.value = origin?.searchText ?? "";
    }
    if (origin) {
      this.activeRange = origin.range;
      this.previousPages = origin.previousPages;
      this.matchCount = origin.matchCount;
    }
    return this.loadEvents(origin?.page, !!origin, origin);
  }

  showSourceRecords(records: number[] | undefined, firstRecord: number, event: MouseEvent): void {
    this.openSummaryEvents({ records: records?.length ? records : [firstRecord] }, event);
  }

  showSourceEvents(sourceId: NetlogSourceId, event: MouseEvent): void {
    this.openSummaryEvents({ sourceId }, event);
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
    this.summaryReturn = origin;
    this.summaryEventHeight = null;
    this.summaryDrillDown = true;
    return () => this.summaryReturn === origin && focus();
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

  private refreshSnapshots(): void {
    const sections = this.summary?.snapshots.filter((section) => section.tab === this.tab) ?? [];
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

  selectInterval(index: number, extend = false): void {
    const summary = this.summary;
    if (!summary?.bins[index]) {
      return;
    }
    if (!extend) {
      this.rangeAnchor = index;
    }
    this.rangeEnd = index;
    const low = Math.min(this.rangeAnchor, index);
    const high = Math.max(this.rangeAnchor, index);
    const start = summary.bins[low]!;
    const stop = summary.bins[high]!.tick + summary.intervalMs;
    this.bins = summary.bins.map((bin) => ({
      ...bin,
      selected: bin.index >= low && bin.index <= high,
      tabIndex: bin.index === index ? 0 : -1,
    }));
    const last = ms(stop - (summary.firstTick ?? summary.bins[0]!.tick));
    this.range = { startMs: start.from, endMs: stop, label: start.label + " to +" + last };
    this.rangeClock = start.clock
      ? start.clock + " to " + wallClock(summary.clockOffset, stop)
      : "";
    this.timelineRows = summary.activity.map((row) => ({
      ...row,
      subtotal: row.bars
        .slice(low, high + 1)
        .reduce((n, point) => n + point.count, 0)
        .toLocaleString(),
    }));
  }

  chooseInterval(index: number, event: MouseEvent): void {
    this.selectInterval(index, event.shiftKey);
  }

  timeKey(index: number, event: KeyboardEvent): void {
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
  }

  resetTimeline(): void {
    if (this.summary?.bins.length) {
      this.rangeAnchor = 0;
      this.selectInterval(this.summary.bins.length - 1, true);
      const start = this.summary.firstTick ?? this.summary.bins[0]!.tick;
      this.timelineEnd = "+" + ms(this.summary.bins.at(-1)!.tick + this.summary.intervalMs - start);
    } else {
      this.bins = [];
      this.range = null;
      this.rangeClock = "";
      this.timelineRows = [];
    }
  }

  showInterval(): void {
    if (!this.range) {
      return;
    }
    this.changeTab("Events", this.range);
    this.focusSearch();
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
      this.summary?.cache?.rows.filter(
        (row) =>
          (!needle ||
            [row.host, row.result, row.key].some((item) => item.toLowerCase().includes(needle))) &&
          (!this.cacheState ||
            (this.cacheState === "failed" && row.failed) ||
            (this.cacheState === "stale" && row.stale) ||
            this.cacheState === row.state),
      ) ?? [];
    this.cacheMatches = rows.length;
    this.cacheRows = rows.slice(0, this.cacheLimit);
  }
  findHost(host: string): void {
    this.changeTab("Events", null, host);
    this.focusSearch();
  }

  private expandedRecords(): number[] {
    return this.events.filter((row) => row.line && row.open).map((row) => row.index);
  }

  bookmark() {
    return {
      tab: this.tab,
      rangeAnchor: this.rangeAnchor,
      rangeEnd: this.rangeEnd,
      activeRange: this.activeRange,
      utc: this.utc,
      cacheSearch: this.cacheSearch,
      cacheState: this.cacheState,
      cacheLimit: this.cacheLimit,
      matchCount: this.matchCount,
      grouped: this.grouped,
      comparison: this.comparison,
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
      scroll: this.historyPane?.scrollTop ?? 0,
      listScroll: this.sourceList?.scrollTop ?? 0,
    };
  }

  async restoreBookmark(view: ReturnType<NetlogDiagnostics["bookmark"]>): Promise<void> {
    this.changeTab(view.tab);
    this.utc = view.utc;
    this.rangeAnchor = view.rangeAnchor;
    this.selectInterval(view.rangeEnd, true);
    this.activeRange = view.activeRange;
    this.cacheSearch = view.cacheSearch;
    this.cacheState = view.cacheState;
    this.cacheLimit = view.cacheLimit;
    this.refreshCache();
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
    this.sourceTrail = view.trail;
    if (!this.summary?.originalEventsAvailable) {
      return;
    }
    this.searchInput.value = view.searchText;
    this.originalInput.checked = view.originalChecked;
    // The list and a single-source history have independent lifetimes. A
    // newer click can replace the history without changing the list query.
    const position = { openRecords: view.openRecords, rawIndex: view.raw };
    const pending = this.loadEvents(view.page, true, view.grouped ? undefined : position);
    let history = this.historyRevision;
    const selection = this.comparison;
    const current = () =>
      this.isConnected &&
      history === this.historyRevision &&
      (!view.comparing || selection === this.comparison);
    await pending;
    if (!current()) {
      return;
    }
    if (view.source != null) {
      this.selectedRecords = true;
      this.comparing = view.comparing;
      this.historyPages = view.historyPages;
      const reading = this.loadHistory(view.source, view.history, position);
      history = this.historyRevision;
      await reading;
    }
    if (!current() || (view.raw != null && this.rawIndex !== view.raw)) {
      return;
    }
    await this.$whenRendered();
    if (current()) {
      if (!this.historyPane?.scrollTop) {
        this.historyPane?.scrollTo(0, view.scroll);
      }
      if (!this.sourceList?.scrollTop) {
        this.sourceList?.scrollTo(0, view.listScroll);
      }
    }
  }

  changeTab(tab: string, interval: Interval | null = null, search = ""): void {
    if (this.tab === tab && !this.summaryDrillDown) {
      return;
    }
    this.tab = tab;
    this.activeRange = interval;
    this.snapshotLimit = pageSize;
    this.refreshSnapshots();
    this.summaryReturn = null;
    this.summaryDrillDown = false;
    this.grouped = tab === "Events";
    this.sourceTrail = [];
    this.category = "";
    this.search = search;
    this.includeOriginal = false;
    if (this.searchInput) {
      this.searchInput.value = search;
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
    if (this.grouped === grouped) {
      return;
    }
    this.grouped = grouped;
    this.sourceTrail = [];
    this.navigation = null;
    void this.loadEvents();
  }

  async viewRequest(originalRequestId: string): Promise<void> {
    this.changeTab("Events");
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
  eventsChanged(): void {
    this.pageClock = this.events.find((event) => event.clock)?.clock ?? "";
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
    const compact =
      !!source || this.comparing || (this.tab === "Events" && !this.grouped && !this.navigation);
    return events.map((event) => ({
      ...event,
      heading: eventHeading(event),
      line: compact ? recordLine(event, source) : null,
      open: !compact || openRecords.includes(event.index),
      clock: wallClock(this.summary?.clockOffset, event.timestampMs),
      clockTime: wallClock(this.summary?.clockOffset, event.timestampMs).split(" ")[1] ?? "",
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

  async selectSource(id: NetlogSourceId, event?: MouseEvent, related = false): Promise<void> {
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
      const pending = this.navigate({ sourceId: id });
      this.focusSearch();
      return pending;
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
    this.selectedRecords = true;
    this.historyPages = [];
    const focus = captureFocus(this);
    const pending = this.loadHistory(id, {});
    await this.$whenRendered();
    if (this.isConnected && this.selectedRecords && this.activeSource === id && focus()) {
      // In a narrow window the source list gives way to the history. Bring the
      // records into view immediately, before a slow read can move the user.
      if (!this.sourceList?.getClientRects().length) {
        this.historyPane?.scrollIntoView({ block: "start" });
      } else if (!related) {
        // Rows may wrap when the history takes part of the list width.
        this.selectedButton?.scrollIntoView({ block: "nearest" });
      }
      this.historyPane?.focus({ preventScroll: true });
    }
    await pending;
  }

  private async returnToVisit(last: SourceVisit): Promise<void> {
    let pending: Promise<void>;
    if ("list" in last) {
      pending = this.navigate(last.navigation, last.list);
      this.focusSearch();
    } else {
      this.comparing = last.comparing;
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
    this.cancelHistory();
    this.cancelRawRead();
    this.pendingRestore = undefined;
    this.rawGeneration++;
    this.rawIndex = null;
    this.comparing = false;
    this.selectedRecords = false;
    this.selected = null;
    this.events = [];
    const target = this.selectedButton;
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
    if (!this.comparing && this.selected?.id !== id) {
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
            : { sourceId: id }),
          searchId: read.searchId,
          limit: pageSize,
          ...cursor,
        },
      });
      if (!current()) {
        return;
      }
      if (!this.comparing && page.events[0]) {
        this.selected = sourceView(page.events[0], this.summary?.firstTick ?? null);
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
    this.comparison = [];
    this.activeRange = null;
    this.utc = false;
    this.cacheSearch = "";
    this.cacheState = "";
    this.cacheLimit = pageSize;
    this.refreshCache();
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
      this.failureCount = quantity(summary.failedEventCount, "failure event");
      this.lookupCount = summary.dnsLookups
        ? `${quantity(summary.dnsLookups, "lookup start")} recorded`
        : "No lookup starts recorded";
      this.dnsFailureCount = quantity(summary.dnsFailures, "DNS failure event");
      this.socketCount = quantity(summary.socketCount, "socket");
      this.socketFailureCount = quantity(summary.socketFailures, "connection failure event");
      this.secureConnectionCount = quantity(summary.tlsHandshakes, "secure connection attempt");
      this.tlsFailureCount = quantity(summary.tlsFailures, "TLS failure event");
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
      const info = [...updates.values()].find((row) => row.sourceInfo)?.sourceInfo;
      if (info && this.selected) {
        this.selected = { ...this.selected, info };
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
    void this.loadEvents(this.requestedPage, true, this.pendingRestore);
  }

  async loadEvents(
    cursors: PageCursor = {},
    keepPageHistory = false,
    restore?: EventPosition,
  ): Promise<void> {
    if (!keepPageHistory) {
      this.previousPages = [];
    }
    this.pendingRestore = restore;
    if (!restore) {
      this.summaryEventHeight = null;
    }
    this.cancelHistory();
    this.cancelSearch();
    this.selected = null;
    this.comparing = false;
    this.selectedRecords = false;
    this.sources = [];
    this.historyStatus = "";
    this.historyError = "";
    const generation = ++this.eventsGeneration;
    this.loadingLinks = false;
    this.linksError = "";
    this.rawGeneration++;
    this.cancelRawRead();
    this.rawIndex = null;
    this.rawJson = "";
    this.rawSource = null;
    this.rawStatus = "";
    if (
      !this.summary?.originalEventsAvailable ||
      !this.traceId ||
      (!this.eventsOnly &&
        !this.summaryDrillDown &&
        this.tab !== "Overview" &&
        this.tab !== "Events")
    ) {
      this.pendingRestore = undefined;
      this.summaryEventHeight = null;
      this.eventBusy = false;
      this.eventError = "";
      this.eventStatus = "";
      return;
    }
    const current = () => this.isConnected && generation === this.eventsGeneration;
    this.requestedPage = cursors;
    this.events = [];
    this.eventBusy = true;
    this.eventError = "";
    this.eventStatus = "Loading recorded events…";
    const [category, failure] = this.category.split(":");
    const filters = parseSearch(this.search);
    const countMatches = this.tab === "Events" && cursors.before == null && cursors.after == null;
    if (!keepPageHistory) {
      this.matchCount = undefined;
    }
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
          startMs: this.activeRange?.startMs,
          endMs: this.activeRange?.endMs,
          includeOriginal: this.includeOriginal,
          groupSources: this.grouped,
          category: category || null,
          failuresOnly: !!failure || filters.failuresOnly,
          limit: pageSize,
          searchId,
          ...cursors,
          ...this.navigation,
        },
      });
      if (!current()) {
        return;
      }
      if (this.grouped) {
        this.sources = page.events.map((row) => ({
          ...sourceView(row, this.summary?.firstTick ?? null),
          checked: this.isChecked(row.sourceId),
          active: row.sourceId === this.selected?.id,
        }));
        this.sourceList?.scrollTo(0, 0);
      } else {
        this.events = this.present(page.events, undefined, restore?.openRecords);
        if (this.navigation?.sourceId != null && page.events[0]) {
          this.selected = sourceView(page.events[0], this.summary?.firstTick ?? null);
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
        this.events = [];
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
    await this.restoreOriginal(restore);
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
    } satisfies NetlogRequestLink);
  }
}

NetlogDiagnostics.define("netlog-diagnostics");
