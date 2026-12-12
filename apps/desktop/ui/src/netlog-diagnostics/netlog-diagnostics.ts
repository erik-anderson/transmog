import { WebUIElement, attr, observable } from "@microsoft/webui-framework";
import type { CaptureTextSource } from "../capture-text/capture-text.js";
import { invoke } from "@tauri-apps/api/core";
import { captureFocus, captureFocusReturn } from "../rendering.js";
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

export class NetlogDiagnostics extends WebUIElement {
  @observable traceId = "";
  @observable summary: NetlogSummary | null = null;
  @observable category = "";
  @attr({ mode: "boolean" }) eventsOnly = false;
  @observable navigation: NetlogNavigation | null = null;
  @observable navigationLabel = "";
  @observable summaryDrillDown = false;
  @observable summaryEventHeight: string | null = null;
  @observable search = "";
  @observable includeOriginal = false;
  @observable dns: NetlogSummary["dns"] = [];
  @observable connections: NetlogSummary["connections"] = [];
  @observable loadingLinks = false;
  @observable linksError = "";
  @observable events: Array<NetlogEvent & { heading: string; expanded: string }> = [];
  @observable eventStatus = "";
  @observable eventError = "";
  @observable eventBusy = false;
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
  private pendingRawRestore: number | null | undefined;
  private activeSearch: { traceId: string; searchId: string } | null = null;
  private activeRawRead: { traceId: string; searchId: string } | null = null;
  private summaryReturn: {
    button: HTMLButtonElement;
    restoreFocus: () => void;
    eventHeight: string;
    search: string;
    searchText: string;
    includeOriginal: boolean;
    originalChecked: boolean;
    category: string;
    rawIndex: number | null;
    page: PageCursor;
    previousPages: PageCursor[];
  } | null = null;

  disconnectedCallback(): void {
    this.eventsGeneration++;
    this.rawGeneration++;
    this.pendingRawRestore = undefined;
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
    if (this.navigation) {
      this.resetNavigationSearch();
    }
  }

  private resetNavigationSearch(): void {
    const origin = this.summaryDrillDown ? null : this.summaryReturn;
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
      this.previousPages = origin.previousPages;
    }
    void this.loadEvents(origin?.page, origin !== null, origin?.rawIndex);
  }

  showSourceRecords(records: number[] | undefined, firstRecord: number, event: MouseEvent): void {
    this.openSummaryEvents({ records: records?.length ? records : [firstRecord] }, event);
  }

  showSourceEvents(sourceId: NetlogSourceId, event: MouseEvent): void {
    this.openSummaryEvents({ sourceId }, event);
  }

  private openSummaryEvents(navigation: NetlogNavigation, event: MouseEvent): void {
    const focus = this.startSummaryDrillDown(event);
    this.navigation = navigation;
    void this.$whenRendered().then(() => {
      if (this.isConnected && this.summaryDrillDown && focus()) {
        this.focusSearch();
      }
    });
  }

  private startSummaryDrillDown(event: MouseEvent): () => boolean {
    const focus = captureFocus(this);
    const button = event.currentTarget as HTMLButtonElement;
    const scroller = this.closest<HTMLElement>(".capture-details-scroll");
    const origin = {
      button,
      restoreFocus: captureFocusReturn(button, scroller),
      eventHeight: this.summaryEventHeight ?? `${this.eventBrowser.offsetHeight}px`,
      search: this.search,
      searchText: this.searchInput.value,
      includeOriginal: this.includeOriginal,
      originalChecked: this.originalInput.checked,
      category: this.category,
      rawIndex: this.rawIndex ?? this.pendingRawRestore ?? null,
      page: this.requestedPage,
      previousPages: [...this.previousPages],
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
    this.summaryEventHeight = origin?.eventHeight ?? null;
    this.summaryDrillDown = false;
    this.navigation = null;
    this.resetNavigationSearch();
    await this.$whenRendered();
    if (!this.isConnected || this.summaryReturn !== origin || this.summaryDrillDown) {
      return;
    }
    this.summaryReturn = null;
    if (origin?.button.isConnected && focus()) {
      origin.restoreFocus();
    }
  }

  focusSearch(): void {
    this.searchInput?.focus();
  }

  clearNavigation(): void {
    this.navigation = null;
    this.search = this.searchInput.value.trim();
    this.includeOriginal = this.originalInput.checked;
    this.focusSearch();
    void this.loadEvents();
  }

  summaryChanged(): void {
    this.summaryReturn = null;
    this.summaryEventHeight = null;
    this.summaryDrillDown = false;
    if (!this.eventsOnly) {
      this.navigation = null;
    }
    const summary = this.summary;
    this.dns = summary?.dns.slice(0, pageSize) ?? [];
    this.connections = summary?.connections.slice(0, pageSize) ?? [];
    if (summary) {
      this.failureCount = quantity(summary.failedEventCount, "failure event");
      this.lookupCount = summary.dnsLookups
        ? `${quantity(summary.dnsLookups, "lookup start")} recorded`
        : "No lookup starts recorded";
      this.dnsFailureCount = quantity(summary.dnsFailures, "DNS failure event");
      this.socketCount = quantity(summary.socketCount, "socket");
      this.secureConnectionCount = quantity(summary.tlsHandshakes, "secure connection attempt");
      this.tlsFailureCount = quantity(summary.tlsFailures, "TLS failure event");
    }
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

  moreSources(section: "dns" | "connections"): void {
    if (this.summary) {
      this[section] = this.summary[section].slice(0, this[section].length + pageSize);
    }
  }

  async moreRequests(index: number): Promise<void> {
    const event = this.events.find((row) => row.index === index);
    if (!event || this.loadingLinks || this.eventBusy) {
      return;
    }
    const generation = this.eventsGeneration;
    const current = () => this.isConnected && generation === this.eventsGeneration;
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
    void this.loadEvents(this.requestedPage, true, this.pendingRawRestore);
  }

  async loadEvents(
    cursors: PageCursor = {},
    keepPageHistory = false,
    restoreRawIndex?: number | null,
  ): Promise<void> {
    if (!keepPageHistory) {
      this.previousPages = [];
    }
    this.pendingRawRestore = restoreRawIndex;
    if (restoreRawIndex === undefined) {
      this.summaryEventHeight = null;
    }
    this.cancelSearch();
    const generation = ++this.eventsGeneration;
    this.loadingLinks = false;
    this.linksError = "";
    this.rawGeneration++;
    this.cancelRawRead();
    this.rawIndex = null;
    this.rawJson = "";
    this.rawSource = null;
    this.rawStatus = "";
    if (!this.summary?.originalEventsAvailable || !this.traceId) {
      this.pendingRawRestore = undefined;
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
    const traceId = this.traceId;
    const searchId = crypto.randomUUID();
    this.activeSearch = { traceId, searchId };
    try {
      const page = await invoke<NetlogEventPage>("netlog_events", {
        traceId,
        query: {
          search: this.search,
          includeOriginal: this.includeOriginal,
          category: category || null,
          failuresOnly: !!failure,
          limit: pageSize,
          searchId,
          ...cursors,
          ...this.navigation,
        },
      });
      if (!current()) {
        return;
      }
      this.events = page.events.map((event) => ({
        ...event,
        heading: eventHeading(event),
        expanded: "false",
      }));
      this.nextCursor = page.nextCursor;
      this.previousCursor = page.previousCursor;
      this.hasNext = page.nextCursor != null;
      this.hasPrevious = page.previousCursor != null;
      this.eventStatus = page.events.length
        ? quantity(page.events.length, "event") + (this.hasPrevious || this.hasNext ? " shown" : "")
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
      }
    }
    if (!current()) {
      return;
    }
    this.pendingRawRestore = undefined;
    if (
      restoreRawIndex != null &&
      this.events.some((event) => event.index === restoreRawIndex && event.rawAvailable)
    ) {
      await this.showRaw(restoreRawIndex);
    }
    if (current()) {
      this.summaryEventHeight = null;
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

  openRequest(originalId: string, id: string | null, event: MouseEvent): void {
    // DNS and connection summaries remain usable while the event list loads.
    if (id !== null && this.eventBusy) {
      return;
    }
    this.$emit("netlog-request-link", {
      traceId: this.traceId,
      originalId,
      id,
      button: event.currentTarget as HTMLButtonElement,
    } satisfies NetlogRequestLink);
  }
}

NetlogDiagnostics.define("netlog-diagnostics");
