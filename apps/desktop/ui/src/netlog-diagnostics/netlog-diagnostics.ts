import "@microsoft/webui-framework/virtual/fixed.js";
import "@microsoft/webui-framework/virtual/measured.js";
import "@microsoft/webui-framework/virtual/rail.js";
import { WebUIElement, attr, observable } from "@microsoft/webui-framework";
import {
  parseSearch,
  timeBins,
  wallClock,
  withoutSourceSort,
  type Interval,
} from "./exploration.js";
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
  RequestScope,
  RowDetail,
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
const comparisonLimit = 50;
type WindowQuery = Record<string, unknown> & {
  window: {
    start: number;
    fold: boolean;
    expanded: number[];
    active?: boolean;
    terms?: string[];
    exclude?: string[];
    direct?: boolean;
  };
};
type Viewport = {
  query: WindowQuery;
  traceId: string;
  read?: string | undefined;
  target?: number | undefined;
  failed?: { start: number; end: number; target: number | undefined };
};
type ListPosition = { start?: number; focusRecord?: number; anchorOnly?: boolean };
type SourceSet = NonNullable<NetlogNavigation["linked"]>;
type Expansion = { all: boolean; exceptions: number[] };
type EventPosition = { expansion: Expansion; rawIndex: number | null };
function openRecord(index: number): EventPosition {
  return { expansion: { all: false, exceptions: [index] }, rawIndex: null };
}
type EventSearch = EventPosition & {
  navigation: NetlogNavigation | null;
  search: string;
  searchText: string;
  sourceSort: string;
  includeOriginal: boolean;
  originalChecked: boolean;
  category: string;
  range: Interval | null;
  page: ListPosition;
};

// Store positions, never copies of captured records or original JSON.
type SourceVisit = { link: string | null; scroll: number } & (
  | { list: EventSearch }
  | (EventPosition & {
      id: NetlogSourceId;
      matchPosition: number;
      matchStatus: string;
      comparing: boolean;
      linked: SourceSet;
      page: ListPosition;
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
  @observable untimedCount = 0;
  showUntimed(event: MouseEvent) {
    this.openFilteredEvents(event, { untimedOnly: true, label: "No timestamp" }, false);
  }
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
  private drag: { pointer: number; anchor: number; end: number; range: Interval | null } | null =
    null;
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
  @observable sources: Array<
    ReturnType<typeof sourceView> & { active: boolean; position: number }
  > = [];
  @observable selected: ReturnType<typeof sourceView> | null = null;
  @observable historyStatus = "";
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
  private anchorPosition: number | undefined;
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
    } else if ("list" in last ? last.list.navigation?.linked : last.linked.length) {
      this.backLabel = "Back to linked events";
    } else if ("list" in last && last.list.navigation?.sourceId == null) {
      this.backLabel = last.list.navigation?.originalRequestId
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
  private historyCursor: ListPosition = {};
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
      reasons: Array<{ label: string; index: number }>;
      marked: boolean;
      position: number;
      detail: RowDetail | undefined;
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
  private requestedPage: ListPosition = {};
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

  @observable eventCount = 0;
  @observable eventStart = 0;
  @observable sourceCount = 0;
  @observable sourceStart = 0;
  @observable scope:
    (Omit<RequestScope, "jumps"> & { jumps: Array<{ index: number; label: string }> }) | null =
    null;
  @observable fold = true;
  @observable highlighted: number | null = null;
  @observable sourceModeDisabled = false;
  @observable seriesChoices: Array<{ label: string; visible: boolean; locked: boolean }> = [];
  @observable intervalEvents = 0;
  @observable matchStatus = "";
  private expandedGroups: number[] = [];
  private expandByDefault = false;
  private readonly expansionExceptions = new Set<number>();
  private hiddenSeries: string[] = [];
  private rangeTimer: number | undefined;
  private eventView: Viewport | undefined;
  private sourceView: Viewport | undefined;
  private matchPosition = 0;
  private matchRevision = 0;
  private selectionRevision = 0;
  private matchRead: string | undefined;
  private markTime(event?: NetlogEvent) {
    const tick = event?.passive || event?.alreadyActive ? undefined : event?.timestampMs;
    const width = (this.zoom ?? this.summary)?.intervalMs ?? 0;
    this.bins = this.bins.map((b) => ({
      ...b,
      marked: tick != null && tick >= b.from && tick < b.tick + width,
    }));
  }
  showSeries(label: string) {
    this.hiddenSeries = this.hiddenSeries.includes(label)
      ? this.hiddenSeries.filter((l) => l !== label)
      : [...this.hiddenSeries, label];
    this.refreshInterval(true);
  }
  private cancelViewport(sources: boolean) {
    const view = sources ? this.sourceView : this.eventView;
    if (view?.read) {
      void invoke("netlog_cancel_search", { traceId: view.traceId, searchId: view.read }).catch(
        () => undefined,
      );
    }
    if (sources) {
      this.sourceView = undefined;
      this.sourceCount = this.sourceStart = 0;
    } else {
      this.eventView = undefined;
      this.eventCount = this.eventStart = 0;
      this.expandByDefault = false;
      this.expansionExceptions.clear();
    }
  }
  private options(cursor: ListPosition) {
    // A hit can be the first record of a group. Open that group on a jump,
    // but keep an explicit collapse anchored to its closed header.
    const expanded =
      cursor.focusRecord == null || cursor.anchorOnly
        ? this.expandedGroups
        : [...this.expandedGroups, cursor.focusRecord];
    return { start: cursor.start ?? 0, fold: this.fold, expanded };
  }
  private async slice(
    view: Viewport,
    start: number,
    end: number,
    searchId: string,
    current: () => boolean,
  ) {
    const fetch = async (offset: number, first: boolean): Promise<NetlogEventPage> =>
      invoke("netlog_events", {
        traceId: view.traceId,
        query: {
          ...view.query,
          searchId,
          focusRecord: first ? view.query.focusRecord : undefined,
          window: { ...view.query.window, start: offset },
        },
      });
    const page = await fetch(start, true);
    const data = page.window;
    if (!data) {
      return page;
    }
    if (data.revealed != null && !view.query.window.expanded.includes(data.revealed)) {
      view.query.window.expanded = [...view.query.window.expanded, data.revealed];
    }
    // The native byte budget may cut a read short. Fill the visible range
    // across as many bounded reads as necessary.
    const stop = Math.min(data.rows, Math.max(end, data.start + pageSize, (data.focus ?? 0) + 12));
    while (current() && page.events.length && data.start + page.events.length < stop) {
      const next = await fetch(data.start + page.events.length, false);
      if (
        !next.window ||
        !next.events.length ||
        next.window.start !== data.start + page.events.length
      ) {
        break;
      }
      page.events.push(...next.events);
      data.details.push(...next.window.details);
    }
    return page;
  }
  private installWindow(sources: boolean, view: Viewport, page: NetlogEventPage) {
    const data = page.window;
    if (sources) {
      this.sourceCount = data?.rows ?? page.events.length;
      this.sourceStart = data?.start ?? 0;
      this.sourceView = data ? view : undefined;
    } else {
      this.eventCount = data?.rows ?? page.events.length;
      this.eventStart = data?.start ?? 0;
      this.eventView = data ? view : undefined;
    }
    if (data) {
      const focused = data.focus == null ? undefined : data.details[data.focus - data.start];
      if (focused?.group && focused.expanded && data.focus != null) {
        data.revealed = page.events[data.focus - data.start]?.index ?? null;
      }
      if (data.revealed != null && !this.expandedGroups.includes(data.revealed)) {
        this.expandedGroups = [...this.expandedGroups, data.revealed];
        view.query.window.expanded = this.expandedGroups;
      }
      view.query.focusRecord = undefined;
      if (data.focus != null && !sources) {
        this.highlighted = page.events[data.focus - data.start]?.index ?? null;
        view.target = data.focus;
        void this.seek(data.focus);
      }
    }
  }
  async seek(index: number, sources = false, align: "nearest" | "center" = "center") {
    const view = sources ? this.sourceView : this.eventView;
    const count = sources ? this.sourceCount : this.eventCount;
    if (!view || !Number.isInteger(index) || index < 0 || index >= count) {
      return;
    }
    if (view.read) {
      void invoke("netlog_cancel_search", { traceId: view.traceId, searchId: view.read }).catch(
        () => undefined,
      );
      view.read = undefined;
    }
    view.target = index;
    const current = () =>
      this.isConnected &&
      (sources ? this.sourceView : this.eventView) === view &&
      view.target === index;
    const offset = sources ? this.sourceStart : this.eventStart;
    const target = sources ? this.sourceList : this.historyPane;
    try {
      // Load the destination first. The measured list can then rebase its
      // physical scrollbar without asking for an intermediate range.
      if (index < offset || index >= offset + (sources ? this.sources : this.events).length) {
        await this.fetchWindow(sources, view, Math.max(0, index - 30), index + 31);
      }
      await this.$whenRendered();
      if (
        !current() ||
        index < (sources ? this.sourceStart : this.eventStart) ||
        index >=
          (sources ? this.sourceStart + this.sources.length : this.eventStart + this.events.length)
      ) {
        return;
      }
      let adjusted = false;
      for (let pass = 0; pass < 4 && current(); pass++) {
        if (!adjusted) {
          await this.$scrollToIndex(index, { target, align });
        }
        adjusted = false;
        await new Promise<void>((resolve) => requestAnimationFrame(() => resolve()));
        if (!current()) {
          return;
        }
        const item = target.querySelector<HTMLElement>('[data-position="' + index + '"]');
        if (item) {
          // The virtualizer positions the whole row. For an expanded event
          // taller than the pane, that can leave its focusable header above
          // the viewport or behind the sticky controls.
          const row = item.getBoundingClientRect();
          const pane = target.getBoundingClientRect();
          const controls = target.querySelector(sources ? ".source-columns" : ".record-controls");
          const top =
            controls && getComputedStyle(controls).position === "sticky"
              ? Math.max(pane.top, controls.getBoundingClientRect().bottom)
              : pane.top;
          if (row.height > 0 && pane.height > 0) {
            if ((row.top >= top && row.top < pane.bottom) || pass === 3) {
              return item;
            }
            // Newly mounted neighbors can still change the measured offset
            // on the next frame. Check the header again before moving focus.
            target.scrollBy(0, row.top - top - 2);
            adjusted = true;
          }
        }
      }
    } finally {
      if (current()) {
        view.target = undefined;
      }
    }
    return undefined;
  }
  async goToRow(event: SubmitEvent, sources: boolean) {
    event.preventDefault();
    const field = (event.currentTarget as HTMLFormElement).querySelector("input")!;
    const current = captureFocus(this);
    const row = await this.seek(field.valueAsNumber - 1, sources);
    if (current()) {
      row?.focus({ preventScroll: true });
    }
  }
  async viewport(
    sources: boolean,
    event: CustomEvent<{ start: number; end: number; overscanStart: number; overscanEnd: number }>,
  ) {
    const view = sources ? this.sourceView : this.eventView;
    if (!view || view.target != null || this.restoringScroll) {
      return;
    }
    const { start, end, overscanStart, overscanEnd } = event.detail;
    const offset = sources ? this.sourceStart : this.eventStart;
    const size = sources ? this.sources.length : this.events.length;
    if (end <= start) {
      return;
    }
    if (overscanStart >= offset && overscanEnd <= offset + size) {
      if (view.read) {
        void invoke("netlog_cancel_search", { traceId: view.traceId, searchId: view.read }).catch(
          () => undefined,
        );
        view.read = undefined;
      }
      return;
    }
    const from = Math.max(0, overscanStart - 20);
    await this.fetchWindow(sources, view, from, overscanEnd + 20);
  }
  private async fetchWindow(sources: boolean, view: Viewport, start: number, end: number) {
    if (view.read) {
      void invoke("netlog_cancel_search", { traceId: view.traceId, searchId: view.read }).catch(
        () => undefined,
      );
    }
    const read = crypto.randomUUID();
    view.read = read;
    const current = () =>
      this.isConnected &&
      (sources ? this.sourceView : this.eventView) === view &&
      view.read === read;
    try {
      const page = await this.slice(view, start, end, read, current);
      if (!current() || !page.window) {
        return;
      }
      if (view.failed) {
        delete view.failed;
        if (this.grouped && !sources) {
          this.historyError = "";
        } else {
          this.eventError = "";
        }
      }
      if (sources) {
        this.sourceStart = page.window.start;
        this.requestedPage = { start: this.sourceStart };
        this.sources = page.events.map((row, i) => ({
          ...this.describeSource(row),
          position: this.sourceStart + i,
          checked: this.isChecked(row.sourceId),
          active: row.sourceId === this.selected?.id,
        }));
      } else {
        this.eventStart = page.window.start;
        if (this.grouped) {
          this.historyCursor = { start: this.eventStart };
        } else {
          this.requestedPage = { start: this.eventStart };
        }
        this.events = this.present(
          page.events,
          this.selected?.info,
          undefined,
          page.window.details,
        );
      }
    } catch (error) {
      if (current()) {
        view.failed = { start, end, target: view.target };
        if (this.grouped && !sources) {
          this.historyError = describeError(error);
        } else {
          this.eventError = describeError(error);
        }
      }
    } finally {
      if (current()) {
        view.read = undefined;
      }
    }
  }
  // Keep the current rows and expansion choices while retrying a failed
  // scroll or keyboard jump. The split panes can fail independently.
  private async retryWindow(sources: boolean, view: Viewport) {
    const failed = view.failed;
    if (!failed) {
      return;
    }
    if (failed.target == null) {
      await this.fetchWindow(sources, view, failed.start, failed.end);
      return;
    }
    const focus = captureFocus(this);
    const row = await this.seek(failed.target, sources);
    if (focus()) {
      row?.focus({ preventScroll: true });
    }
  }
  async windowKey(sources: boolean, event: KeyboardEvent) {
    const target = event.target as HTMLElement;
    if (
      event.altKey ||
      event.metaKey ||
      target.closest("input,textarea,select,pre,[contenteditable]")
    ) {
      return;
    }
    const view = sources ? this.sourceView : this.eventView;
    const total = sources ? this.sourceCount : this.eventCount;
    if (!view || !total) {
      return;
    }
    const item = target.closest<HTMLElement>("[data-position]");
    if (!item) {
      return;
    }
    const pos = Number(item.dataset.position);
    const pane = sources ? this.sourceList : this.historyPane;
    const step = Math.max(1, Math.floor(pane.clientHeight / Math.max(1, item.offsetHeight)) - 1);
    const next = (
      {
        ArrowUp: pos - 1,
        ArrowDown: pos + 1,
        PageUp: pos - step,
        PageDown: pos + step,
        Home: 0,
        End: total - 1,
      } as Record<string, number>
    )[event.key];
    if (next == null) {
      return;
    }
    event.preventDefault();
    const index = Math.max(0, Math.min(total - 1, next));
    const intent = captureFocus(this);
    const button = await this.seek(index, sources, "nearest");
    const root = this.getRootNode() as Document | ShadowRoot;
    if (
      button &&
      (intent() ||
        (!item.isConnected &&
          (!root.activeElement || root.activeElement === this.ownerDocument.body)))
    ) {
      button.focus({ preventScroll: true });
      if (sources && event.shiftKey) {
        button.dispatchEvent(new MouseEvent("click", { shiftKey: true, bubbles: true }));
      }
    }
  }
  toggleRelated() {
    this.navigation = { ...this.navigation, related: !this.navigation?.related };
    void this.loadEvents();
  }
  toggleFold() {
    const visible = this.visibleRecord(this.historyPane);
    const anchor = this.events.find((row) => row.position === visible?.position);
    this.fold = !this.fold;
    this.expandedGroups = [];
    void this.reloadRows(anchor?.index);
  }
  toggleGroup(id: number) {
    this.expandedGroups = this.expandedGroups.includes(id)
      ? this.expandedGroups.filter((key) => key !== id)
      : [...this.expandedGroups, id];
    const focus = captureFocus(this);
    void this.reloadRows(id).then(async () => {
      const revision = this.historyRevision;
      await this.$whenRendered();
      if (revision === this.historyRevision && this.highlighted === id && focus()) {
        this.historyPane
          .querySelector<HTMLButtonElement>('[data-group="' + id + '"]')
          ?.focus({ preventScroll: true });
      }
    });
  }
  private reloadRows(focusRecord?: number) {
    const cursor = focusRecord == null ? {} : { focusRecord, anchorOnly: true };
    const restore = { expansion: this.expansion(), rawIndex: this.rawIndex };
    return this.grouped && this.activeSource != null
      ? this.loadHistory(this.activeSource, cursor, restore)
      : this.loadEvents(cursor, restore);
  }
  reason(record: number) {
    const restore = openRecord(record);
    const pending =
      this.grouped && this.activeSource != null
        ? this.loadHistory(this.activeSource, { focusRecord: record }, restore)
        : this.loadEvents({ focusRecord: record }, restore);
    void this.revealRecord(record, pending);
  }
  jump(id: number) {
    this.reason(id);
  }
  sortColumn(key: string) {
    this.applySort(this.sourceSort === key ? "-" + key : key);
  }
  private applySort(value: string) {
    this.sourceSort = value;
    const applied = this.search;
    this.search = withoutSourceSort(applied);
    if (this.searchInput.value.trim() === applied) {
      this.searchInput.value = this.search;
    }
    void this.loadEvents();
  }
  async nextMatch(direction: number) {
    const source = this.activeSource;
    const view = this.sourceView;
    if (source == null || !view) {
      return;
    }
    const revision = ++this.matchRevision;
    this.cancelMatch();
    const searchId = crypto.randomUUID();
    this.matchRead = searchId;
    const current = () =>
      revision === this.matchRevision &&
      this.activeSource === source &&
      view === this.sourceView &&
      this.isConnected;
    try {
      const result = await invoke<NetlogEventPage>("netlog_events", {
        traceId: this.traceId,
        query: {
          ...view.query,
          searchId,
          sourceId: source,
          groupSources: false,
          chronological: true,
          sourceSort: undefined,
          limit: 1,
          window: {
            ...view.query.window,
            // A source can satisfy the search across several records.
            // Visit every matching record in time order, including folded hits.
            sourceMatches: true,
            expanded: [],
            fold: false,
            start: Math.max(0, this.matchPosition + direction),
          },
        },
      });
      if (!current() || !result.events[0] || !result.window) {
        return;
      }
      this.matchRead = undefined;
      const id = result.events[0].index;
      this.matchPosition = result.window.start;
      this.matchStatus = "Match " + (this.matchPosition + 1) + " of " + result.window.rows;
      await this.loadHistory(source, { focusRecord: id }, openRecord(id));
    } catch (error) {
      if (current()) {
        this.historyError = describeError(error);
      }
    } finally {
      if (current()) {
        this.matchRead = undefined;
      }
    }
  }
  private cancelMatch() {
    if (this.matchRead) {
      void invoke("netlog_cancel_search", {
        traceId: this.traceId,
        searchId: this.matchRead,
      }).catch(() => undefined);
      this.matchRead = undefined;
    }
  }
  private cancelHistory(): void {
    this.cancelMatch();
    this.matchRevision++;
    this.cancelViewport(false);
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
    clearTimeout(this.rangeTimer);
    this.cancelViewport(true);
    this.cancelViewport(false);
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

  navigationChanged(previous?: NetlogNavigation | null): void {
    if (previous?.originalRequestId !== this.navigation?.originalRequestId) {
      this.scope = null;
    }
    this.sourceModeDisabled = !!this.navigation && !this.navigation.originalRequestId;
    if (!this.navigation?.originalRequestId) {
      this.scope = null;
    }
    this.navigationLabel = this.navigation?.linked
      ? "Linked source histories"
      : this.navigation?.records?.length
        ? "Records supporting this finding"
        : this.navigation?.originalRequestId
          ? "Request " + this.navigation.originalRequestId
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
    return focusRecord == null
      ? this.loadEvents(origin?.page, origin)
      : this.loadEvents({ focusRecord }, openRecord(focusRecord));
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
      navigation: this.navigation,
      search: this.search,
      sourceSort: this.sourceSort,
      searchText: this.searchInput.value,
      includeOriginal: this.includeOriginal,
      originalChecked: this.originalInput.checked,
      category: this.category,
      range: this.activeRange,
      rawIndex: this.rawIndex ?? this.pendingRestore?.rawIndex ?? null,
      expansion: this.pendingRestore?.expansion ?? this.expansion(),
      page: this.requestedPage,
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
    void this.navigate(origin?.search.navigation ?? null, origin?.search);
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
    if (this.activeTab === "Timeline" && this.summary?.originalEventsAvailable) {
      this.activeRange = this.range;
      this.cancelSearch();
      this.eventsGeneration++;
      this.events = [];
      this.cancelViewport(false);
      this.eventStatus = "Loading recorded events…";
      clearTimeout(this.rangeTimer);
      this.rangeTimer = window.setTimeout(
        () => {
          if (this.isConnected && this.activeTab === "Timeline") {
            void this.loadEvents();
          }
        },
        this.drag ? 85 : 0,
      );
    }
  }

  private refreshInterval(keepMarker = false): void {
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
      marked: keepMarker && !!this.bins[bin.index]?.marked,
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
    this.intervalEvents = selected;
    this.seriesChoices = plot.activity.map((row) => ({
      label: row.label,
      locked: row.label === "Timed events",
      visible: !this.hiddenSeries.includes(row.label),
    }));
    this.timelineRows = plot.activity
      .filter((row) => !this.hiddenSeries.includes(row.label))
      .map((row) => ({
        ...row,
        subtotal: row.bars
          .slice(low, high + 1)
          .reduce(
            (n, point) =>
              row.label === "Open sockets (peak)" ? Math.max(n, point.count) : n + point.count,
            0,
          )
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
    this.drag = {
      pointer: event.pointerId,
      anchor: this.rangeAnchor,
      end: this.rangeEnd,
      range: this.activeRange,
    };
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
      if (this.activeTab === "Timeline") {
        void this.loadEvents();
      }
      this.binControls.querySelectorAll("button")[this.rangeEnd]?.focus({ preventScroll: true });
    }
  }

  cancelDrag(event?: PointerEvent): void {
    const drag = this.drag;
    if (drag && (!event || event.pointerId === drag.pointer)) {
      this.drag = null;
      this.rangeAnchor = drag.anchor;
      this.selectInterval(drag.end, true);
      this.activeRange = drag.range;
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
    this.refreshInterval(true);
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
    if (this.activeTab === "Timeline") {
      this.resetTimeline();
    }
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
    if (this.tab !== "Timeline") {
      this.searchInput.value = search;
      this.search = search;
    }
    void this.loadEvents();
    void this.$whenRendered().then(() => {
      if (this.isConnected && this.summaryDrillDown && focus()) {
        this.focusSearch();
      }
    });
  }

  private expansion(): Expansion {
    return { all: this.expandByDefault, exceptions: [...this.expansionExceptions] };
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
      (this.activeTab !== "Events" && this.activeTab !== "Timeline")
    ) {
      return null;
    }
    const middle = scroller.getBoundingClientRect().top + scroller.clientHeight / 2;
    for (const button of this.historyPane.querySelectorAll<HTMLButtonElement>("[data-position]")) {
      const row = button.closest("li")?.getBoundingClientRect();
      if (row && row.top <= middle && middle < row.bottom) {
        return {
          position: Number(button.dataset.position),
          fraction: (middle - row.top) / row.height,
          bottom: scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight < row.height,
        };
      }
    }
    return null;
  }

  private scrollPosition() {
    const scroller = this.closest(".capture-details-scroll");
    return {
      scroll: this.historyPane?.scrollTop ?? 0,
      listScroll: this.sourceList?.scrollTop ?? 0,
      listPosition: this.sourceList?.scrollTop
        ? this.sources.find((source) => {
            const button = this.sourceList.querySelector<HTMLElement>(
              '[data-position="' + source.position + '"]',
            );
            return (
              button &&
              button.getBoundingClientRect().top >= this.sourceList.getBoundingClientRect().top
            );
          })?.position
        : undefined,
      // Chronological events and compact source histories scroll with the dialog.
      detailsScroll: scroller?.scrollTop ?? 0,
      visibleRecord: this.visibleRecord(this.historyPane),
    };
  }

  private position() {
    return {
      fold: this.fold,
      expandedGroups: this.expandedGroups,
      hiddenSeries: this.hiddenSeries,
      matchPosition: this.matchPosition,
      matchStatus: this.matchStatus,
      highlighted: this.highlighted,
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
      source: this.selectedRecords ? this.activeSource : null,
      trail: this.sourceTrail,
      history: this.historyCursor,
      expansion: this.pendingRestore?.expansion ?? this.expansion(),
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
    this.matchPosition = view.matchPosition;
    this.matchStatus = view.matchStatus;
    this.fold = view.fold;
    this.expandedGroups = view.expandedGroups;
    this.hiddenSeries = view.hiddenSeries;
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
    this.grouped = view.grouped;
    this.comparison = view.comparison;
    this.summaryDrillDown = view.drill;
    this.summaryReturn = view.drill && view.summarySearch ? { search: view.summarySearch } : null;
    this.navigation = view.navigation;
    this.search = view.search;
    this.includeOriginal = view.includeOriginal;
    this.category = view.category;
    if (!this.summary?.originalEventsAvailable) {
      return;
    }
    this.searchInput.value = view.searchText;
    this.originalInput.checked = view.originalChecked;
    // The list and a single-source history have independent lifetimes. A
    // newer click can replace the history without changing the list query.
    const position = { expansion: view.expansion, rawIndex: view.raw };
    const pending = this.loadEvents(
      view.grouped
        ? view.page
        : {
            ...view.page,
            start: view.visibleRecord ? Math.max(0, view.visibleRecord.position - 25) : 0,
          },
      view.grouped ? undefined : position,
    );
    this.sourceTrail = view.trail;
    // A second tab switch can take a new bookmark before the list arrives.
    // Keep the requested history and its cursor available during both reads.
    if (view.source != null) {
      this.activeSource = view.source;
      this.selectedRecords = true;
      this.comparing = view.comparing;
      this.linked = view.linked;
      this.historyCursor = view.history;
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
    const { scroll, listScroll, listPosition, detailsScroll, visibleRecord } = view;
    const saved = { scroll, listScroll, listPosition, detailsScroll, visibleRecord };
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
      this.highlighted = view.highlighted;
      this.events = this.events.map((e) => ({ ...e, marked: e.index === view.highlighted }));
      if (view.grouped && listPosition != null && this.sourceCount > 100000) {
        await this.seek(listPosition, true);
      } else if (view.grouped) {
        this.sourceList?.scrollTo(0, listScroll);
      }
      if (!current() || !reading.unchanged()) {
        return;
      }
      if (
        scroller &&
        (this.activeTab === "Events" || this.activeTab === "Timeline") &&
        !this.eventError &&
        !this.historyError
      ) {
        scroller.scrollTo(0, detailsScroll);
      }
      if (visibleRecord) {
        const restored = await this.seek(
          visibleRecord.bottom ? this.eventCount - 1 : visibleRecord.position,
        );
        if (!current() || !reading.unchanged()) {
          return;
        }
        // Expanding a row can trigger another measurement and spacer
        // adjustment. Recheck the anchor after layout, unless the user moved.
        for (let pass = 0; pass < 3 && restored?.isConnected && !visibleRecord.bottom; pass++) {
          await new Promise<void>((resolve) => requestAnimationFrame(() => resolve()));
          if (!current() || !reading.unchanged()) {
            return;
          }
          const row = restored.closest("li")?.getBoundingClientRect();
          if (!row) {
            break;
          }
          const middle =
            this.historyPane.getBoundingClientRect().top + this.historyPane.clientHeight / 2;
          this.historyPane.scrollBy(0, row.top + row.height * visibleRecord.fraction - middle);
        }
      } else if (scroll) {
        this.historyPane.scrollTo(0, scroll);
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
    if (tab === "Timeline") {
      this.tab = tab;
      this.summaryDrillDown = false;
      this.summaryReturn = null;
      this.grouped = false;
      this.sourceTrail = [];
      this.refreshSnapshots();
      this.activeRange = this.range;
      void this.loadEvents();
      return;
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
    if (this.grouped === grouped || (this.navigation && !this.navigation.originalRequestId)) {
      return;
    }
    this.grouped = grouped;
    this.sourceTrail = [];
    void this.loadEvents();
  }

  async viewRequest(originalRequestId: string): Promise<void> {
    this.cancelZoom();
    this.tab = "Events";
    this.summaryDrillDown = false;
    this.refreshSnapshots();
    this.grouped = false;
    this.sourceTrail = [];
    this.comparison = [];
    this.navigation = { originalRequestId };
    void this.loadEvents();
    const focus = captureFocus(this);
    await this.$whenRendered();
    if (this.isConnected && this.navigation?.originalRequestId === originalRequestId && focus()) {
      this.focusSearch();
    }
  }

  @observable pageClock = "";
  @observable compactEvents = false;
  eventsChanged(): void {
    if (this.activeTab === "Timeline") {
      // A virtual scroll can unmount the selected row without deselecting it.
      const selected = this.events.find((event) => event.marked);
      if (selected || (this.highlighted == null && this.bins.some((bin) => bin.marked))) {
        this.markTime(selected);
      }
    }
    this.pageClock = this.events.find((event) => event.clock)?.clock ?? "";
    this.compactEvents = !!this.events[0]?.line;
    this.allRecordsOpen =
      this.events.length > 0 &&
      ((this.expandByDefault && !this.expansionExceptions.size) ||
        (this.events.length === this.eventCount && this.events.every((event) => event.open)));
  }

  toggleRecord(index: number): void {
    const row = this.events.find((e) => e.index === index);
    if (!row) {
      return;
    }
    if (!this.expansionExceptions.delete(index)) {
      this.expansionExceptions.add(index);
    }
    this.highlighted = index;
    if (this.rawIndex === index) {
      void this.showRaw(null);
    }
    this.events = this.events.map((row) =>
      row.index === index ? { ...row, marked: true, open: !row.open } : { ...row, marked: false },
    );
  }

  toggleAllRecords(): void {
    const open = !this.allRecordsOpen;
    if (!open && this.rawIndex != null) {
      void this.showRaw(null);
    }
    // Keep the choice across virtual windows without enumerating a long history.
    this.expandByDefault = open;
    this.expansionExceptions.clear();
    this.events = this.events.map((row) => ({ ...row, open }));
  }

  private present(
    events: NetlogEvent[],
    source?: NetlogEvent["sourceInfo"],
    expansion?: Expansion,
    details?: RowDetail[],
  ) {
    if (expansion) {
      this.expandByDefault = expansion.all;
      this.expansionExceptions.clear();
      for (const id of expansion.exceptions) {
        this.expansionExceptions.add(id);
      }
    }
    const included = this.comparing ? this.comparison : this.linked;
    const compact =
      (!!details && !this.navigation?.records?.length) ||
      !!source ||
      this.comparing ||
      this.linked.length > 0 ||
      this.navigation?.sourceId != null ||
      (this.activeTab === "Events" && !this.grouped && !this.navigation?.originalRequestId);
    return events.map((event, i) => ({
      ...event,
      reasons: details?.[i]?.reasons?.map(([label, index]) => ({ label, index })) ?? [],
      marked: this.highlighted === event.index,
      detail: details?.[i],
      position: this.eventStart + i,
      links: event.dependencies.map((peer) => ({
        ...peer,
        canJoin:
          event.sourceId != null &&
          event.sourceId !== peer.sourceId &&
          included.length < comparisonLimit &&
          !included.some((source) => source.id === peer.sourceId),
      })),
      heading: eventHeading(event),
      line: compact ? recordLine(event, source) : null,
      open: !compact || this.expandByDefault !== this.expansionExceptions.has(event.index),
      ...this.eventClock(event),
      expanded: String(this.rawIndex === event.index),
      timing: eventTiming(event),
      host: hostLabel(event.fields),
    }));
  }

  private updateSelection(entries: Array<{ id: NetlogSourceId; label: string }>): void {
    this.selectionRevision++;
    const unique = new Map(entries.map((item) => [item.id, item.label]));
    this.selectionNotice =
      unique.size > comparisonLimit ? "Compare up to 50 sources at a time." : "";
    this.comparison = Array.from(unique, ([id, label]) => ({ id, label })).slice(
      0,
      comparisonLimit,
    );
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

  async markSource(id: NetlogSourceId, event: MouseEvent): Promise<void> {
    const row = this.sources.find((source) => source.id === id);
    if (!row) {
      return;
    }
    const revision = ++this.selectionRevision;
    const items = [...this.comparison];
    const anchor = this.sources.findIndex((source) => source.id === this.anchor);
    if (event.shiftKey && this.anchorPosition != null && this.sourceView && anchor < 0) {
      const view = this.sourceView;
      const start = Math.min(row.position, this.anchorPosition);
      const stop = Math.max(row.position, this.anchorPosition) + 1;
      const current = () =>
        this.isConnected && view === this.sourceView && revision === this.selectionRevision;
      try {
        const page = await this.slice(
          view,
          start,
          Math.min(stop, start + comparisonLimit + 1),
          crypto.randomUUID(),
          current,
        );
        if (!current()) {
          return;
        }
        for (const entry of page.events.slice(0, stop - start)) {
          if (entry.sourceId != null) {
            items.push({ id: entry.sourceId, label: this.describeSource(entry).label });
          }
        }
      } catch (error) {
        if (current()) {
          this.selectionNotice = describeError(error);
        }
        return;
      }
    } else if (event.shiftKey && anchor >= 0) {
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
      this.anchorPosition = row.position;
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
    void this.windowKey(true, event);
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
    this.anchorPosition = undefined;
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
    this.selectionRevision++;
    const trigger = event?.currentTarget as HTMLButtonElement | null;
    const link = trigger?.dataset.sourceLink ?? null;
    const returnRecord = trigger?.closest("li")?.querySelector<HTMLElement>("[data-record]")
      ?.dataset.record;
    const position = (page: ListPosition) =>
      returnRecord == null ? page : { focusRecord: Number(returnRecord) };
    if (!this.grouped) {
      if (!this.eventsOnly && !this.summaryDrillDown && this.tab !== "Events" && event) {
        this.showSourceEvents(id, event);
        return;
      }
      this.sourceTrail = [
        ...this.sourceTrail,
        {
          list: { ...this.currentSearch(), page: position(this.requestedPage) },
          link,
          scroll: this.historyPane.scrollTop,
        },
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
    const { matchStatus, matchPosition } = this;
    this.matchStatus = "";
    this.matchPosition = 0;
    if (!related) {
      const hit = this.sources.find((s) => s.id === id);
      const query = this.sourceView?.query;
      if (
        hit &&
        query &&
        (query.search || query.failuresOnly || this.category || this.activeRange)
      ) {
        target = hit.key;
        this.matchStatus = "Match 1";
      }
      this.anchor = id;
      this.anchorPosition = hit?.position;
      this.selectedButton = event?.currentTarget as HTMLButtonElement | null;
      this.sourceTrail = [];
    } else if (this.activeSource != null) {
      this.sourceTrail = [
        ...this.sourceTrail,
        {
          id: this.activeSource,
          matchPosition,
          matchStatus,
          comparing: this.comparing,
          linked: this.linked,
          page: position(this.historyCursor),
          expansion: this.expansion(),
          rawIndex: this.rawIndex,
          link,
          scroll: this.historyPane.scrollTop,
        },
      ];
    }
    this.comparing = false;
    this.linked = linked;
    this.selectedRecords = true;
    const focus = captureFocus(this);
    const pending =
      target == null
        ? this.loadHistory(id, {})
        : this.loadHistory(id, { focusRecord: target }, openRecord(target));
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
        void this.keepSourceVisible(id, revision);
      }
      this.historyPane?.focus({ preventScroll: true });
      if (target != null) {
        return this.revealRecord(target, pending);
      }
    }
    await pending;
  }

  private async keepSourceVisible(id: NetlogSourceId, revision: number, returning?: HTMLElement) {
    const tracking = trackScrollInput(this.sourceList);
    try {
      // Changing from one pane to two reflows the source names. Wait for
      // measured row sizes before correcting the scroll position.
      for (let pass = 0; pass < 3; pass++) {
        await new Promise<void>((resolve) => requestAnimationFrame(() => resolve()));
        if (
          !this.isConnected ||
          this.activeSource !== id ||
          revision !== this.historyRevision ||
          !tracking.unchanged()
        ) {
          return;
        }
        const row =
          returning ?? this.sourceList.querySelector<HTMLElement>(".source-row[data-active]");
        if (row) {
          row.scrollIntoView({ block: "nearest" });
        } else if (this.anchorPosition != null) {
          await this.seek(this.anchorPosition, true);
        }
      }
    } finally {
      tracking.dispose();
    }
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
      pending = this.navigate(last.list.navigation, last.list);
      this.focusSearch();
    } else {
      this.matchPosition = last.matchPosition;
      this.matchStatus = last.matchStatus;
      this.comparing = last.comparing;
      this.linked = last.linked;
      if (this.comparing) {
        this.selected = null;
      }
      pending = this.loadHistory(last.id, last.page, last);
    }
    const revision = this.historyRevision;
    const focus = captureFocus(this);
    const reading = trackScrollInput(this);
    const current = () =>
      this.isConnected && revision === this.historyRevision && reading.unchanged();
    try {
      await pending;
      if (!current()) {
        return;
      }
      await this.$whenRendered();
      if (!current()) {
        return;
      }
      if (last.scroll) {
        this.historyPane.scrollTo(0, last.scroll);
      }
      if (last.link && focus()) {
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
        if (this.activeSource != null) {
          void this.keepSourceVisible(this.activeSource, this.historyRevision, target);
        }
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
    cursor: ListPosition,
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
    this.highlighted = cursor.focusRecord ?? null;
    this.activeSource = id;
    this.historyCursor = cursor;
    this.historyStatus = "Loading source events…";
    this.historyError = "";
    this.events = [];
    this.historyPane?.scrollTo(0, 0);
    const revision = this.historyRevision;
    const current = () => this.isConnected && revision === this.historyRevision;
    try {
      const view: Viewport = {
        traceId: read.traceId,
        query: {
          window: this.options(cursor),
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
      };
      const page = await this.slice(view, cursor.start ?? 0, 0, read.searchId, current);
      if (!current()) {
        return;
      }
      this.installWindow(false, view, page);
      if (!this.comparing && !this.linked.length && page.events[0]) {
        this.selected = this.describeSource(page.events[0]);
      } else {
        this.selected = null;
      }
      this.events = this.present(
        page.events,
        this.selected?.info,
        restore?.expansion,
        page.window?.details,
      );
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

  retryHistory() {
    if (this.activeSource != null) {
      this.historyPane.focus({ preventScroll: true });
      if (this.eventView?.failed) {
        void this.retryWindow(false, this.eventView);
      } else {
        void this.loadHistory(this.activeSource, this.historyCursor, this.pendingRestore);
      }
    }
  }

  summaryChanged(): void {
    this.resumeEvents = undefined;
    this.scope = null;
    this.expandedGroups = [];
    this.matchStatus = "";
    this.sourceSort = "";
    this.browserLine =
      this.summary?.browser
        .filter((f) => ["Browser", "Version", "Platform"].includes(f.label))
        .map((f) => f.value)
        .join(" · ") ?? "";
    this.overviewActivity =
      this.summary?.activity.filter((row) => row.label === "Timed events") ?? [];
    this.untimedCount = Math.max(
      0,
      (this.summary?.indexedEventCount ?? 0) -
        (this.summary?.earlierEventCount ?? 0) -
        (this.overviewActivity[0]?.bars.reduce((sum, bin) => sum + bin.count, 0) ?? 0),
    );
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
    const sameHistory = () => this.isConnected && history === this.historyRevision;
    const current = () =>
      sameHistory() &&
      this.events.some((row) => row.index === index && row.requests === event.requests);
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
      // A scroll may have replaced the row while the read was pending.
      // The busy state belongs to this history, even after the row leaves.
      if (sameHistory()) {
        this.loadingLinks = false;
        void this.refreshLinks();
      }
    }
  }

  sortSources(event: Event): void {
    this.applySort((event.currentTarget as HTMLSelectElement).value);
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

  retryEvents(): void {
    this.searchInput?.focus({ preventScroll: true });
    const view = this.grouped ? this.sourceView : this.eventView;
    if (view?.failed) {
      void this.retryWindow(this.grouped, view);
      return;
    }
    // A list failure can coexist with a working history and its own navigation.
    // A new search replaces it. Retrying the list leaves it in place.
    void this.readPage(this.requestedPage, this.grouped ? undefined : this.pendingRestore);
  }

  loadEvents(cursors: ListPosition = {}, restore?: EventPosition): Promise<void> {
    this.highlighted = cursors.focusRecord ?? null;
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

  private async readPage(cursors: ListPosition, restore?: EventPosition): Promise<void> {
    clearTimeout(this.rangeTimer);
    this.cancelViewport(true);
    this.anchorPosition = undefined;
    if (!this.grouped) {
      this.cancelViewport(false);
    }
    this.cancelSearch();
    const generation = ++this.eventsGeneration;
    if (
      !this.summary?.originalEventsAvailable ||
      !this.traceId ||
      (!this.eventsOnly &&
        !this.summaryDrillDown &&
        this.tab !== "Events" &&
        this.tab !== "Timeline")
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
    const traceId = this.traceId;
    const searchId = crypto.randomUUID();
    this.activeSearch = { traceId, searchId };
    try {
      const view: Viewport = {
        traceId,
        query: {
          window: {
            ...this.options(cursors),
            terms: filters.terms,
            exclude: filters.exclude,
            active: filters.active,
            direct: !this.navigation?.related,
          },
          search: filters.search,
          sourceIds: filters.sourceIds,
          sourceTypes: filters.sourceTypes,
          countMatches: true,
          earlierOnly: this.activeRange?.earlierOnly,
          untimedOnly: this.activeRange?.untimedOnly,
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
      };
      const page = await this.slice(view, cursors.start ?? 0, 0, searchId, current);
      if (!current()) {
        return;
      }
      this.installWindow(this.grouped, view, page);
      if (page.window?.request) {
        this.scope = {
          ...page.window.request,
          jumps: page.window.request.jumps.map(([label, index]) => ({ index, label })),
        };
      }
      if (this.grouped) {
        this.sources = page.events.map((row, i) => ({
          ...this.describeSource(row),
          position: this.sourceStart + i,
          checked: this.isChecked(row.sourceId),
          active: row.sourceId === this.selected?.id,
        }));
        this.sourceList?.scrollTo(0, 0);
      } else {
        this.events = this.present(
          page.events,
          undefined,
          restore?.expansion,
          page.window?.details,
        );
        if (!restore && !cursors.start) {
          this.historyPane?.scrollTo(0, 0);
        }
        if (this.navigation?.sourceId != null && page.events[0]) {
          this.selected = this.describeSource(page.events[0]);
          this.navigationLabel = "Source " + sourceDisplayId(page.events[0]);
        }
      }
      const matched = page.matched ?? page.events.length;
      const rows = page.window?.rows ?? matched;
      const timed = this.activeTab === "Timeline" && !!this.activeRange;
      this.eventStatus =
        (timed
          ? matched.toLocaleString() + (matched === 1 ? " match" : " matches")
          : matched
            ? quantity(matched, this.grouped ? "source" : "event")
            : this.grouped
              ? "No matching sources."
              : "No matching events.") +
        (rows !== matched ? " · " + quantity(rows, "row") : "") +
        (timed ? " · " + quantity(this.intervalEvents, "event") + " in this interval" : "");
    } catch (error: unknown) {
      if (current()) {
        // A summary link may start a source history independently of the
        // source list. A failed list read must not erase a successful history.
        if (!this.grouped) {
          this.events = [];
        }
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
