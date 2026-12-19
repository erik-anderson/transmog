import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type {
  ExtensionHighlight,
  ExtensionTrafficColumn,
  TrafficClassification,
  TrafficFacetPage,
  TrafficQuery,
} from "./models.js";

export function extensionFacets(query: TrafficQuery, column: string) {
  return invoke<
    Pick<TrafficFacetPage, "options" | "matchingEntries" | "draftEntries" | "omittedEntries">
  >("extension_traffic_facets", { request: { query, column } });
}

// Preserve declaration order and original casing even when counts use folded filter keys.
export function availableLabels(
  column: ExtensionTrafficColumn,
  counts: ReadonlyMap<string, number> | undefined,
  retained: (label: string, key: string) => boolean,
): string[] {
  return column.values.filter((label) => {
    if (!column.observedOnly?.includes(label)) {
      return true;
    }
    const key = "text:" + label.toLowerCase();
    return (counts?.get(key) ?? 0) > 0 || retained(label, key);
  });
}

export type ClassificationCell = {
  key: string;
  text: string;
  extra?: string;
  failed?: boolean;
  hasResult?: boolean;
  title: string;
  labels: string[];
};

// Cells and labels already follow visible column and manifest order respectively.
// Match exact literals, including labels containing the display separator.
export function rowHighlight(
  cells: ClassificationCell[],
  rules: ExtensionHighlight[] | undefined,
): string {
  if (rules?.length) {
    for (const cell of cells) {
      for (const label of cell.labels) {
        const rule = rules.find((entry) => entry.column === cell.key && entry.value === label);
        if (rule) {
          return rule.color;
        }
      }
    }
  }
  return "";
}
/** Optional viewport work. It never runs in the traffic query or row-render transaction. */
export class TrafficClassifications {
  choices: ExtensionTrafficColumn[] = [];
  private catalogError = "";
  private observerError = "";
  get error(): string {
    return this.catalogError || this.observerError;
  }
  private index = new Map<string, ExtensionTrafficColumn>();
  private selectedKeys: string[] | undefined;
  private resolved: ExtensionTrafficColumn[] = [];
  private placeholders: ClassificationCell[] = [];
  private generation = 0;
  private catalogGeneration = 0;
  private connected = false;
  private lifetime = 0;
  private loading = false;
  private idle: number | undefined;
  private latest: string[] = [];
  private unlisten: UnlistenFn | undefined;
  private cache = new Map<string, ClassificationCell[]>();
  private stale = new Set<string>();
  private pending = new Set<string>();
  constructor(
    private selected: () => string[],
    private columnsChanged: () => void | Promise<void>,
    private rowsChanged: () => void,
  ) {}
  get columns(): ExtensionTrafficColumn[] {
    const keys = this.selected();
    if (keys !== this.selectedKeys) {
      this.selectedKeys = keys;
      this.resolved = keys.flatMap((key) => {
        const column = this.index.get(key);
        return column ? [column] : [];
      });
      this.placeholders = this.resolved.map((column) => ({
        key: column.key,
        text: "…",
        labels: [],
        title: column.name + " · " + column.extensionName + " · Loading classifications",
      }));
    }
    return this.resolved;
  }
  private setChoices(choices: ExtensionTrafficColumn[]): void {
    this.choices = choices;
    this.index = new Map(choices.map((column) => [column.key, column]));
    this.selectedKeys = undefined;
  }
  async connect(): Promise<void> {
    if (this.connected) {
      return;
    }
    this.connected = true;
    const lifetime = ++this.lifetime;
    this.observerError = "";
    try {
      const unlisten = await listen("extensions-changed", () => {
        void this.refresh();
      });
      if (this.connected && lifetime === this.lifetime) {
        this.unlisten = unlisten;
      } else {
        unlisten();
      }
    } catch {
      if (this.connected && lifetime === this.lifetime) {
        this.observerError = "Extension changes could not be observed. Retry to reconnect.";
      }
    }
    if (this.connected && lifetime === this.lifetime) {
      await this.refresh();
    }
  }
  private cancelIdle(): void {
    if (this.idle !== undefined) {
      cancelIdleCallback(this.idle);
    }
    this.idle = undefined;
  }
  disconnect(): void {
    this.connected = false;
    this.lifetime++;
    this.generation++;
    this.catalogGeneration++;
    this.unlisten?.();
    this.unlisten = undefined;
    this.cancelIdle();
    this.latest = [];
    this.cache.clear();
    this.stale.clear();
    this.pending.clear();
  }
  invalidate(ids?: string[]): void {
    if (ids) {
      // A live page refresh can overlap a batch for a different page. Keep
      // replies for unaffected rows, even under continuous capture updates.
      for (const id of ids) {
        this.pending.delete(id);
        if (this.cache.has(id)) {
          this.stale.add(id);
        }
      }
    } else {
      this.generation++;
      this.cancelIdle();
      this.pending.clear();
      this.cache.clear();
      this.stale.clear();
    }
  }
  async refresh(): Promise<void> {
    const generation = ++this.catalogGeneration;
    try {
      const choices = await invoke<ExtensionTrafficColumn[]>("extension_traffic_columns");
      if (!this.connected || generation !== this.catalogGeneration) {
        return;
      }
      // Traffic hints invalidate row labels, never metadata discovery. Keep the
      // last catalog visible until its replacement is ready.
      this.invalidate();
      this.setChoices(choices);
      this.catalogError = "";
      await this.columnsChanged();
    } catch {
      if (this.connected && generation === this.catalogGeneration) {
        this.catalogError = "Extension columns could not be loaded. Retry to check for changes.";
        await this.columnsChanged();
      }
    }
  }
  cells(id: string): ClassificationCell[] {
    return this.cache.get(id) ?? this.placeholders;
  }
  schedule(ids: string[]): void {
    this.latest = ids;
    if (
      !this.connected ||
      !this.resolved.length ||
      this.loading ||
      this.idle !== undefined ||
      !ids.some((id) => !this.cache.has(id) || this.stale.has(id))
    ) {
      return;
    }
    this.idle = requestIdleCallback(
      () => {
        this.idle = undefined;
        void this.load(this.latest);
      },
      { timeout: 250 },
    );
  }
  retry(): void {
    for (const [id, cells] of this.cache) {
      if (cells[0]?.failed) {
        this.stale.add(id);
      }
    }
    this.schedule(this.latest);
  }
  private present(row: TrafficClassification, failed = false): ClassificationCell[] {
    const previous = this.cache.get(row.id);
    const cells = this.resolved.map((column, index) => {
      const last = previous?.[index];
      // Only a failed refresh of the same row and declaration can reuse
      // evidence. Catalog and selection changes clear the cache entirely.
      if (failed && last?.hasResult && last.key === column.key) {
        return last.failed
          ? last
          : {
              ...last,
              failed: true,
              extra: last.extra ? last.extra + " · Previous" : "· Previous",
              title:
                last.title + " · Previous result. Refresh failed. Retry from the column heading.",
            };
      }
      const values = row.values[column.key];
      const labels = row.limited ? [] : (values ?? []);
      const text = row.limited ? "Limited" : values ? (labels[0] ?? "No match") : "Unavailable";
      const description = failed
        ? "Could not load labels. Retry from the column heading."
        : row.limited
          ? "Classification reached its work limit."
          : labels.join(", ") || text;
      return {
        key: column.key,
        text,
        extra: labels.length > 1 ? "+" + (labels.length - 1) : "",
        failed,
        hasResult: !row.limited && values !== undefined,
        labels,
        title: column.name + " · " + column.extensionName + " · " + description,
      };
    });
    return previous?.length === cells.length &&
      previous.every(
        (cell, index) =>
          cell.key === cells[index]!.key &&
          cell.failed === cells[index]!.failed &&
          cell.text === cells[index]!.text &&
          cell.title === cells[index]!.title &&
          cell.labels.length === cells[index]!.labels.length &&
          cell.labels.every((label, i) => label === cells[index]!.labels[i]),
      )
      ? previous
      : cells;
  }
  async load(ids: string[]): Promise<void> {
    if (!this.connected || !this.resolved.length || this.loading) {
      return;
    }
    const missing = ids
      .filter((id) => (!this.cache.has(id) || this.stale.has(id)) && !this.pending.has(id))
      .slice(0, 100);
    if (!missing.length) {
      return;
    }
    const generation = this.generation,
      keys = this.resolved.map((column) => column.key);
    this.loading = true;
    let changed = false;
    for (const id of missing) {
      this.pending.add(id);
    }
    try {
      const rows = await invoke<TrafficClassification[]>("classify_traffic_rows", {
        ids: missing,
        columns: keys,
      });
      if (!this.connected || generation !== this.generation) {
        return;
      }
      const returned = new Map(rows.map((row) => [row.id, row]));
      for (const id of this.pending) {
        const cells = this.present(returned.get(id) ?? { id, values: {}, limited: false });
        changed ||= cells !== this.cache.get(id);
        this.cache.delete(id);
        this.cache.set(id, cells);
        this.stale.delete(id);
      }
    } catch {
      if (this.connected && generation === this.generation) {
        for (const id of this.pending) {
          this.cache.set(id, this.present({ id, values: {}, limited: false }, true));
          this.stale.delete(id);
        }
        changed = this.pending.size > 0;
      }
    } finally {
      this.loading = false;
      while (this.cache.size > 1024) {
        const first = this.cache.keys().next().value!;
        this.cache.delete(first);
        this.stale.delete(first);
      }
      if (generation === this.generation) {
        this.pending.clear();
      }
      if (this.connected) {
        if (changed) {
          this.rowsChanged();
        }
        this.schedule(this.latest);
      }
    }
  }
}
