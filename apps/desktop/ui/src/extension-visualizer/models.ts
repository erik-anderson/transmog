import type { ExtensionContribution } from "../extension-settings/models.js";
import type { LogRun } from "../script-diagnostics/models.js";
import type { CopyAction } from "../inspection-copy.js";

export type Presentation = "tree" | "table" | "text" | "hex";
export interface VisualizerChoice {
  entry?: string;
  extensionId: string;
  visualizerId: string;
  name: string;
  key: string;
  automatic?: boolean;
}
export interface VisualizerSelection {
  sessionId: string;
  boundary: string;
  surface: "headers" | "body";
}
export interface VisualizerHandle {
  slot: string;
  generation: string;
  instanceId: string;
  pageId: string;
}
export interface Span {
  sourceId: string;
  offset: string;
  length: string;
}
export interface Format {
  protocol?: string | null;
  charset?: string | null;
  byteOrder?: string | null;
  radix?: number | null;
  encoding?: string | null;
  units?: string | null;
}
export type Value =
  | { kind: "string" | "integer" | "number" | "timestamp" | "guid"; value: string }
  | { kind: "float"; value: number }
  | { kind: "boolean"; value: boolean }
  | { kind: "enum"; value: { name: string; raw: string } }
  | { kind: "flags"; value: { names: string[]; raw: string } }
  | { kind: "object" | "array"; count?: number }
  | { kind: "bytes" | "null" };
export interface VisualizerNode {
  id: string;
  name: string;
  value?: Value | null;
  format?: Format | null;
  spans: Span[];
  children: VisualizerNode[];
  childrenToken?: string | null;
  presentation?: Presentation | null;
}
export interface DerivedSource {
  id: string;
  name: string;
  bytesBase64: string;
  parents: Span[];
  transform: string;
  exactMapping: boolean;
}
export interface SourceInfo {
  id: string;
  name: string;
  length: string;
  availability: string;
  sessionId: string;
  boundary: string;
  httpDecoded?: { parent: Span; codings: string[] };
}
export const sourceDescription = (source: SourceInfo): string =>
  `${source.length} bytes · ${source.availability}` +
  (source.httpDecoded
    ? ` · HTTP content decoding (${source.httpDecoded.codings.join(", ")}) · enclosing parent regions only`
    : "");
export interface VisualizerDocument {
  title: string;
  status: string;
  updates?: "final";
  presentation: Presentation;
  summary: string | null;
  roots: VisualizerNode[];
  sources: DerivedSource[];
  diagnostics: Array<{ code: string; message: string; nodeId: string | null }>;
}
/** Native producers use the same inert document without an extension instance or worker. */
export interface StructuredSnapshot {
  id: string;
  document: VisualizerDocument;
  /** Host adapters apply producer semantics without granting an extension capability. */
  copyActions?: (nodeId: string) => CopyAction[];
  showSource?: (nodeId: string) => void;
  editValue?: (nodeId: string) => void;
  /** Display-only text; node identity, values and copy semantics remain unchanged. */
  nodePresentation?: NodePresentation;
  about?: string;
}
export type NodePresentation = (nodeId: string) => { name?: string; value?: string } | undefined;
export interface LiveStatus {
  available: boolean;
  enabled: boolean;
  missedHints: string;
}
export interface LiveUpdate {
  view: VisualizerView | null;
  status: LiveStatus;
  busy: boolean;
}
export interface VisualizerView {
  logs?: LogRun[];
  logRunsOmitted?: number;
  handle: VisualizerHandle;
  instance: {
    id: string;
    extensionId: string;
    visualizerId: string;
    digest: string;
    development?: boolean;
    declaration: ExtensionContribution;
  };
  document: VisualizerDocument;
  sources: SourceInfo[];
  live: LiveStatus;
}
export interface SourcePage {
  sourceId: string;
  totalBytes: string;
  offset: string;
  bytesBase64: string;
}
export interface TreeRow {
  id: string;
  domId: string;
  parent: string;
  level: number;
  position: number;
  setSize: number;
  indent: string;
  top: string;
  name: string;
  value: string;
  format: string;
  expandable: boolean;
  expanded: boolean;
  expandedState: string | null;
  selected: boolean;
  toggleLabel: string;
}
export const DOCUMENT_NODE = "$document";

/** Wide protocol numbers remain text; formatting never rounds through Number. */
export function valueText(value: Value | null | undefined): string {
  if (!value) {
    return "";
  }
  switch (value.kind) {
    case "bytes":
      return "Bytes";
    case "object":
      return value.count === undefined ? "Object" : `Object · ${value.count} fields`;
    case "array":
      return value.count === undefined ? "Array" : `Array · ${value.count} items`;
    case "null":
      return "null";
    case "enum":
      return `${value.value.name} (${value.value.raw})`;
    case "flags":
      return `${value.value.names.join(" | ") || "No flags"} (${value.value.raw})`;
    default:
      return String(value.value);
  }
}
export function formatText(format: Format | null | undefined): string {
  return format
    ? [
        format.protocol,
        format.charset,
        format.byteOrder,
        format.radix ? `Base ${format.radix}` : "",
        format.encoding,
        format.units,
      ]
        .filter(Boolean)
        .join(" · ")
    : "";
}
export function documentNode(document: VisualizerDocument): VisualizerNode {
  return {
    id: DOCUMENT_NODE,
    name: document.title,
    children: document.roots,
    spans: [],
    presentation: document.presentation,
  };
}
export function nodeIndex(root: VisualizerNode): Map<string, VisualizerNode> {
  const index = new Map<string, VisualizerNode>();
  const visit = (node: VisualizerNode): void => {
    index.set(node.id, node);
    for (const child of node.children) {
      visit(child);
    }
  };
  visit(root);
  return index;
}
/** Ancestors of an already materialized node; revealing it never requests more data. */
export function nodeAncestors(root: VisualizerNode, id: string): string[] {
  const ancestors: string[] = [];
  const visit = (node: VisualizerNode): boolean => {
    if (node.id === id) {
      return true;
    }
    ancestors.push(node.id);
    for (const child of node.children) {
      if (visit(child)) {
        return true;
      }
    }
    ancestors.pop();
    return false;
  };
  return visit(root) ? ancestors : [];
}
export function treeRows(
  root: VisualizerNode,
  expanded: Set<string>,
  selected: string,
  prefix: string,
  presentation?: NodePresentation,
): TreeRow[] {
  const rows: TreeRow[] = [];
  const visit = (
    node: VisualizerNode,
    parent: string,
    level: number,
    position: number,
    setSize: number,
  ): void => {
    const expandable = !!(node.children.length || node.childrenToken),
      open = expanded.has(node.id),
      display = presentation?.(node.id),
      name = display?.name ?? node.name;
    rows.push({
      id: node.id,
      domId: prefix + "-" + node.id,
      parent,
      level,
      position,
      setSize,
      indent: (level - 1) * 16 + "px",
      top: rows.length * 26 + "px",
      name,
      value: (display?.value ?? valueText(node.value)).slice(0, 512),
      format: formatText(node.format),
      expandable,
      expanded: open,
      expandedState: expandable ? String(open) : null,
      selected: selected === node.id,
      toggleLabel: (open ? "Collapse " : "Expand ") + name,
    });
    if (open) {
      node.children.forEach((child, i) =>
        visit(child, node.id, level + 1, i + 1, node.children.length),
      );
    }
  };
  visit(root, "", 1, 1, 1);
  return rows;
}
export interface TableCopyCell {
  nodeId: string;
  name: string;
  value: string;
  full: string | null;
}
export interface TableRow {
  id: string;
  name: string;
  cells: string[];
  copyCells: TableCopyCell[];
}
export function tablePage(
  node: VisualizerNode,
  page: number,
  presentation?: NodePresentation,
): {
  columns: Array<{ id: string; name: string; rawName?: string }>;
  rows: TableRow[];
  text: string;
  previous: boolean;
  next: boolean;
  limited: boolean;
} {
  const structured = node.children.some((child) => child.children.length);
  const columns: Array<{ id: string; name: string; rawName?: string }> = [];
  if (
    !structured ||
    node.children.some((child) => child.value && !["object", "array"].includes(child.value.kind))
  ) {
    columns.push({ id: "value", name: "Value" });
  }
  if (!structured || node.children.some((child) => formatText(child.format))) {
    columns.push({ id: "format", name: "Format" });
  }
  let limited = false;
  if (structured) {
    const keys = new Set<string>();
    for (const row of node.children) {
      const counts = new Map<string, number>();
      for (const field of row.children) {
        const ordinal = counts.get(field.name) ?? 0;
        counts.set(field.name, ordinal + 1);
        const id = JSON.stringify([field.name, ordinal]);
        if (!keys.has(id)) {
          if (columns.length === 64) {
            limited = true;
            continue;
          }
          keys.add(id);
          columns.push({
            id,
            name: presentation?.(field.id)?.name ?? field.name,
            rawName: field.name,
          });
        }
      }
    }
  }
  const offset =
    Math.max(0, Math.min(page, Math.max(0, Math.ceil(node.children.length / 50) - 1))) * 50;
  const rows = node.children.slice(offset, offset + 50).map((row) => {
    const values = new Map<string, VisualizerNode>(),
      counts = new Map<string, number>();
    for (const field of row.children) {
      const ordinal = counts.get(field.name) ?? 0;
      counts.set(field.name, ordinal + 1);
      values.set(JSON.stringify([field.name, ordinal]), field);
    }
    const copyCells: TableCopyCell[] = columns.map((column) => {
      if (column.id === "format") {
        return {
          nodeId: "",
          name: "Format",
          value: formatText(row.format),
          full: formatText(row.format),
        };
      }
      const field = column.id === "value" ? row : values.get(column.id);
      return {
        nodeId: field?.id ?? "",
        name: column.id === "value" ? row.name : (column.rawName ?? column.name),
        value: (
          (field ? presentation?.(field.id)?.value : undefined) ?? valueText(field?.value)
        ).slice(0, 512),
        full: null,
      };
    });
    return {
      id: row.id,
      name: presentation?.(row.id)?.name ?? row.name,
      cells: copyCells.map((cell) => cell.value),
      copyCells,
    };
  });
  return {
    columns,
    rows,
    text: node.children.length
      ? `${offset + 1}–${offset + rows.length} of ${node.children.length} rows`
      : "No child rows",
    previous: offset > 0,
    next: offset + 50 < node.children.length,
    limited,
  };
}
