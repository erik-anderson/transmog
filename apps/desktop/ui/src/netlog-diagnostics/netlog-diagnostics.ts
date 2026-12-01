import { WebUIElement, observable } from "@microsoft/webui-framework";
import { invoke } from "@tauri-apps/api/core";
import { captureFocus } from "../rendering.js";
import { describeError } from "../utilities.js";
import type {
  NetlogEvent,
  NetlogEventPage,
  NetlogRawEvent,
  NetlogRequestLink,
  NetlogSummary,
} from "./models.js";

const pageSize = 50;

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
  @observable search = "";
  @observable events: Array<NetlogEvent & { heading: string; expanded: string }> = [];
  @observable eventStatus = "";
  @observable eventError = "";
  @observable eventBusy = false;
  @observable offset = 0;
  @observable hasNext = false;
  @observable rawIndex: number | null = null;
  @observable rawJson = "";
  @observable rawStatus = "";
  @observable lookupCount = "";
  @observable dnsFailureCount = "";
  @observable socketCount = "";
  @observable secureConnectionCount = "";
  @observable tlsFailureCount = "";
  searchInput!: HTMLInputElement;
  private eventsGeneration = 0;
  private rawGeneration = 0;
  private requestedOffset = 0;

  summaryChanged(): void {
    const summary = this.summary;
    if (summary) {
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
    this.events = [];
    this.offset = 0;
    this.hasNext = false;
    if (this.searchInput) {
      this.searchInput.value = "";
    }
    void this.loadEvents();
  }

  submitSearch(event: SubmitEvent): void {
    event.preventDefault();
    this.search = this.searchInput.value.trim();
    void this.loadEvents();
  }

  filterChanged(event: Event): void {
    this.category = (event.currentTarget as HTMLSelectElement).value;
    this.search = this.searchInput.value.trim();
    void this.loadEvents();
  }

  async showFailures(category: string): Promise<void> {
    this.category = category;
    this.search = "";
    this.searchInput.value = "";
    const focus = captureFocus(this);
    void this.loadEvents();
    await this.$whenRendered();
    if (this.isConnected && this.category === category && focus()) {
      this.searchInput.focus();
    }
  }

  async movePage(direction: number, event: MouseEvent): Promise<void> {
    const offset = this.offset + direction * pageSize;
    if (this.eventBusy || offset < 0 || (direction > 0 && !this.hasNext)) {
      return;
    }
    const button = event.currentTarget as HTMLButtonElement;
    const focus = captureFocus(this);
    const loading = this.loadEvents(offset);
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
    void this.loadEvents(this.requestedOffset);
  }

  async loadEvents(offset = 0): Promise<void> {
    const generation = ++this.eventsGeneration;
    this.rawGeneration++;
    this.rawIndex = null;
    this.rawJson = "";
    this.rawStatus = "";
    if (!this.summary?.originalEventsAvailable || !this.traceId) {
      this.eventBusy = false;
      this.eventError = "";
      this.eventStatus = "";
      return;
    }
    const current = () => this.isConnected && generation === this.eventsGeneration;
    this.requestedOffset = offset;
    this.events = [];
    this.eventBusy = true;
    this.eventError = "";
    this.eventStatus = "Loading recorded events…";
    const [category, failure] = this.category.split(":");
    const traceId = this.traceId;
    const query = {
      search: this.search,
      category: category || null,
      failuresOnly: !!failure,
      limit: pageSize,
    };
    const readPage = (offset: number) =>
      invoke<NetlogEventPage>("netlog_events", {
        traceId,
        query: { ...query, offset },
      });
    try {
      let page = await readPage(offset);
      while (current() && page.total > 0 && offset >= page.total) {
        offset = Math.floor((page.total - 1) / pageSize) * pageSize;
        this.requestedOffset = offset;
        page = await readPage(offset);
      }
      if (!current()) {
        return;
      }
      this.events = page.events.map((event) => ({
        ...event,
        heading: eventHeading(event),
        expanded: "false",
      }));
      this.offset = page.total ? offset : 0;
      this.hasNext = offset + page.events.length < page.total;
      this.eventStatus =
        page.total === 1
          ? "1 event"
          : page.total
            ? `${offset + 1}–${offset + page.events.length} of ${quantity(page.total, "event")}`
            : "No matching events.";
    } catch (error: unknown) {
      if (current()) {
        this.events = [];
        this.offset = 0;
        this.hasNext = false;
        this.eventStatus = "";
        this.eventError = describeError(error);
      }
    } finally {
      if (current()) {
        this.eventBusy = false;
      }
    }
  }

  async toggleRaw(index: number): Promise<void> {
    if (this.eventBusy) {
      return;
    }
    const generation = ++this.rawGeneration;
    this.rawIndex = this.rawIndex === index ? null : index;
    this.events = this.events.map((event) => {
      const expanded = String(event.index === this.rawIndex);
      return expanded === event.expanded ? event : { ...event, expanded };
    });
    this.rawJson = "";
    this.rawStatus = this.rawIndex == null ? "" : "Loading original event…";
    if (this.rawIndex == null) {
      return;
    }
    const current = () => this.isConnected && generation === this.rawGeneration;
    try {
      const original = await invoke<NetlogRawEvent>("netlog_raw_event", {
        traceId: this.traceId,
        index,
      });
      if (current()) {
        this.rawJson = original.json;
        this.rawStatus = original.truncated ? "This original event preview is truncated." : "";
      }
    } catch (error: unknown) {
      if (current()) {
        this.rawStatus = "Original event unavailable. " + describeError(error);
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
