import { WebUIElement, observable } from "@microsoft/webui-framework";
import { Channel, invoke } from "@tauri-apps/api/core";
import {
  captureDetails,
  hasOriginalNetlog,
  reconcileClearedNetlog,
  type ClearedNetlog,
} from "../traffic-workspace/capture-details.js";
import type { TraceMetadata } from "../models.js";
import type { NetlogDiagnostics } from "../netlog-diagnostics/netlog-diagnostics.js";
import type { NetlogRequestLink } from "../netlog-diagnostics/models.js";
import { describeError } from "../utilities.js";

type CaptureChange = ClearedNetlog | "request-links-changed";
type CaptureView = ReturnType<NetlogDiagnostics["bookmark"]>;

export class CaptureWindow extends WebUIElement {
  @observable metadataTraceId = "";
  @observable metadataDetails = captureDetails();
  @observable metadataError = "";
  @observable metadataPath = "";
  @observable originalInfoOpen = false;
  toggleOriginalInfo(event: Event): void {
    this.originalInfoOpen = (event.currentTarget as HTMLDetailsElement).open;
  }
  browser?: NetlogDiagnostics;
  private trace: TraceMetadata | undefined;
  private resume: CaptureView | null = null;
  private changes: Channel<CaptureChange> | null = null;

  connectedCallback(): void {
    super.connectedCallback();
    void this.initialize();
  }

  disconnectedCallback(): void {
    this.changes = null;
    super.disconnectedCallback();
  }

  private async initialize(): Promise<void> {
    const changes = new Channel<CaptureChange>();
    this.changes = changes;
    let pending: ClearedNetlog | undefined;
    changes.onmessage = (change) => {
      if (changes !== this.changes || !this.isConnected) {
        return;
      }
      if (change === "request-links-changed") {
        this.metadataError = "";
        this.browser?.requestLinksChanged();
        return;
      }
      if (!this.trace) {
        pending = change;
        return;
      }
      void this.present(change);
    };
    try {
      const [trace, view] = await invoke<[TraceMetadata, CaptureView | null]>(
        "capture_window_data",
        { changes },
      );
      if (changes !== this.changes || !this.isConnected) {
        return;
      }
      this.trace = trace;
      this.resume = view;
      await this.present(pending, true);
    } catch (error: unknown) {
      if (changes === this.changes) {
        this.metadataError = describeError(error);
      }
    }
  }

  private async present(change?: ClearedNetlog, opening = false): Promise<void> {
    if (!this.trace) {
      return;
    }
    if (change === "events-suspended" && !opening && !this.resume) {
      this.resume = this.browser?.bookmark() ?? null;
    }
    const trace = reconcileClearedNetlog(this.trace, change);
    this.trace = trace;
    this.metadataTraceId = trace?.id ?? "";
    this.metadataPath = trace?.path ?? "";
    this.metadataError = "";
    const details = captureDetails(trace);
    if (!trace) {
      details.name = "Capture details";
      details.summary = "This capture was removed from Traffic.";
    }
    if (!details.netlog) {
      this.resume = null;
    }
    this.metadataDetails = details;
    document.title = trace
      ? details.name + " — Capture details — Transmog"
      : "Capture details — Transmog";
    await this.$whenRendered();
    if (!this.isConnected) {
      return;
    }
    // Apply the controls before showing the child. Reads may continue after
    // opening, and a newer clear may have superseded this render.
    let restoration: Promise<void> | undefined;
    if (
      trace &&
      trace === this.trace &&
      (hasOriginalNetlog(trace) || (opening && !change)) &&
      this.browser &&
      this.resume
    ) {
      const view = this.resume;
      this.resume = null;
      restoration = this.browser.restoreBookmark(view, !!change);
    }
    try {
      await Promise.all([restoration, opening ? invoke("capture_window_ready") : undefined]);
    } catch (error: unknown) {
      if (this.isConnected && trace === this.trace) {
        this.metadataError = describeError(error);
      }
    }
  }

  handleKey(event: KeyboardEvent): void {
    if (!event.defaultPrevented && event.key === "Escape" && this.browser?.summaryDrillDown) {
      event.preventDefault();
      void this.browser.escapeDrillDown();
    }
  }

  async followRequest(event: CustomEvent<NetlogRequestLink>): Promise<void> {
    const { originalId, reveal, utc } = event.detail;
    const trace = this.trace;
    this.metadataError = "";
    try {
      await invoke("capture_window_request", { originalId, reveal: !!reveal, utc });
    } catch (error: unknown) {
      if (this.isConnected && trace === this.trace) {
        this.metadataError = describeError(error);
      }
    }
  }
}

CaptureWindow.define("capture-window");
