import { WebUIElement, observable } from "@microsoft/webui-framework";
import { invoke } from "@tauri-apps/api/core";
import { captureFocus } from "../rendering.js";
import { describeError } from "../utilities.js";
import type { HeadView } from "../models.js";
import type { NetlogRawEvent } from "../netlog-diagnostics/models.js";

export type CaptureTextSource =
  | { kind: "comparison"; id: string; index: number; right: boolean }
  | { kind: "event"; traceId: string; index: number }
  | { kind: "metadata" | "inspection" | "raw"; id: string }
  | { kind: "body"; id: string; boundary: string; decoded: boolean }
  | { kind: "header"; id: string; boundary: string; index: number }
  | { kind: "method" | "url"; id: string; boundary: string };

export function requestTextSources(id: string, head?: HeadView): CaptureTextSource[] {
  const fields: CaptureTextSource[] = [];
  if (head?.methodTruncated) {
    fields.push({ kind: "method", id, boundary: head.boundary });
  }
  if (head?.targetTruncated) {
    fields.push({ kind: "url", id, boundary: head.boundary });
  }
  return fields;
}

type Page = { text: string; truncated: boolean; nextOffset?: number };

/** Read the retained text from byte zero, following Unicode-safe byte cursors. */
export async function readFullBodyText(
  source: Extract<CaptureTextSource, { kind: "body" }>,
  current: () => boolean,
): Promise<string | null> {
  const parts: string[] = [];
  let offset = 0;
  while (current()) {
    const page = await invoke<Page>("capture_body_page", {
      id: source.id,
      boundary: source.boundary,
      decoded: source.decoded,
      offset,
    });
    if (!current()) {
      return null;
    }
    parts.push(page.text);
    if (!page.truncated) {
      return parts.join("");
    }
    if (
      page.nextOffset == null ||
      !Number.isSafeInteger(page.nextOffset) ||
      page.nextOffset <= offset
    ) {
      throw new Error("The next body page is unavailable.");
    }
    offset = page.nextOffset;
  }
  return null;
}

export class CaptureText extends WebUIElement {
  @observable source: CaptureTextSource | null = null;
  @observable preview = "";
  @observable metadata = false;
  @observable loaded = "";
  @observable windowed = false;
  @observable fullLabel = "";
  @observable pageText = "";
  @observable pageNumber = 0;
  @observable hasNext = false;
  @observable loading = false;
  @observable pageError = "";
  content!: HTMLElement;
  private offsets = [0];
  private generation = 0;
  private read: { traceId: string; searchId: string } | null = null;

  private sourceKey = "";

  sourceChanged(): void {
    // Background refreshes rebuild the inspector rows, even when the
    // retained capture, boundary and field ordinal have not changed.
    const key = JSON.stringify(this.source);
    if (this.sourceKey === key) {
      return;
    }
    this.sourceKey = key;
    this.collapse();
    this.metadata = this.source?.kind === "metadata";
    if (this.metadata) {
      void this.load(1);
    }
    this.fullLabel = this.source
      ? {
          comparison: "Show full value",
          raw: "Show full raw data",
          url: "Show full URL",
          method: "Show full method",
          header: "Show full header",
          body: "Show full text",
          event: "Show full event",
          metadata: "Load more metadata",
          inspection: "Show full metadata",
        }[this.source.kind]
      : "";
  }

  disconnectedCallback(): void {
    this.collapse();
    super.disconnectedCallback();
  }

  collapse(): void {
    this.generation++;
    if (this.read) {
      void invoke("netlog_cancel_search", this.read).catch(() => {});
      this.read = null;
    }
    this.loading = false;
    this.loaded = "";
    this.windowed = false;
    this.pageNumber = 0;
    this.removeAttribute("data-expanded");
    this.hasNext = false;
    this.pageError = "";
    this.pageText = "";
    this.offsets = [0];
    if (this.content) {
      this.content.scrollTop = 0;
    }
  }

  async toggle(): Promise<void> {
    if (this.pageNumber || this.loading) {
      this.$emit("text-navigation", this.source);
      this.collapse();
    } else {
      await this.load(1);
    }
  }

  async next(): Promise<void> {
    if (this.hasNext || (this.metadata && !this.pageNumber)) {
      await this.load(this.pageNumber + 1, this.metadata && !this.windowed);
    }
  }

  async previous(): Promise<void> {
    if (this.pageNumber > 1) {
      await this.load(this.pageNumber - 1);
    }
  }

  private async load(number: number, fromDisclosure = false): Promise<void> {
    const source = this.source,
      offset = this.offsets[number - 1];
    if (!source || this.loading || offset == null) {
      return;
    }
    this.$emit("text-navigation", source);
    const generation = ++this.generation;
    const focus = fromDisclosure ? captureFocus(this) : null;
    const current = () => this.isConnected && generation === this.generation;
    this.loading = true;
    if (!fromDisclosure) {
      this.pageError = "";
    }
    try {
      let page: Page;
      if (source.kind === "event") {
        this.read = { traceId: source.traceId, searchId: crypto.randomUUID() };
        const original = await invoke<NetlogRawEvent>("netlog_raw_event", {
          ...this.read,
          index: source.index,
          offset,
        });
        page = { text: original.json, truncated: original.truncated };
      } else if (source.kind === "body") {
        page = await invoke<Page>("capture_body_page", {
          id: source.id,
          boundary: source.boundary,
          decoded: source.decoded,
          offset,
        });
      } else {
        page = await invoke<Page>("capture_text_page", { source, offset });
      }
      if (!current()) {
        return;
      }
      this.pageError = "";
      this.offsets.length = number;
      if (page.truncated) {
        this.offsets.push(page.nextOffset ?? offset + new TextEncoder().encode(page.text).length);
      }
      // Append up to four chunks, then bound rendering with individual pages.
      const append = this.metadata && number > 1 && number <= 4 && !this.windowed;
      if (number > 4) {
        this.windowed = true;
      }
      this.pageText = append ? this.pageText + page.text : page.text;
      if (this.metadata) {
        this.loaded =
          (offset + new TextEncoder().encode(page.text).length).toLocaleString() + " bytes loaded";
      }

      this.pageNumber = number;
      this.setAttribute("data-expanded", "");
      this.hasNext = page.truncated;
      await this.$whenRendered();
      if (!current()) {
        return;
      }
      if (!append) {
        this.content.scrollTop = 0;
      }
      if ((this.windowed || !this.hasNext) && focus?.()) {
        this.content.focus({ preventScroll: true });
      }
    } catch (error: unknown) {
      if (current()) {
        this.pageError = "Unable to load this page. " + describeError(error);
      }
    } finally {
      if (current()) {
        this.loading = false;
        this.read = null;
      }
    }
  }
}

CaptureText.define("capture-text");
