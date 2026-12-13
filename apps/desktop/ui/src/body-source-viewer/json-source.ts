import {
  COPY_TEXT_BYTES,
  CopyError,
  copyScalar,
  copyTree,
  fieldCopyActions,
  nameCopyAction,
  type CopyAction,
  type CopyTreeNode,
} from "../inspection-copy.js";
import type { StructuredSnapshot, Value, VisualizerNode } from "../extension-visualizer/models.js";

export type JsonKind = "object" | "array" | "string" | "number" | "boolean" | "null";
interface JsonRange {
  nameStart: number;
  start: number;
  end: number;
}
export interface JsonSourceNode extends JsonRange {
  id: string;
  name: string;
  named: boolean;
  keyToken: string | null;
  /** Display positions recorded by the full formatter. Source offsets stay original. */
  formatted?: JsonRange;
  kind: JsonKind;
  /** Decoded strings and exact literal tokens; never rounded through Number. */
  scalar: string | null;
  pointer: string | null;
  children: JsonSourceNode[];
}
export interface JsonSourceDocument {
  source: string;
  root: JsonSourceNode;
  nodes: Map<string, JsonSourceNode>;
  prefixLength: number;
}
export class JsonSourceError extends Error {
  constructor(readonly reason: "invalid" | "limit") {
    super(reason);
  }
}
const pointerPart = (value: string): string => value.replaceAll("~", "~0").replaceAll("/", "~1");

/** Only automatic previews are bounded. Object occurrences/order and literal spelling survive. */
export function parseJsonSource(
  source: string,
  mode: "preview" | "full" = "preview",
): JsonSourceDocument {
  if (
    mode === "preview" &&
    (source.length > COPY_TEXT_BYTES || new TextEncoder().encode(source).length > COPY_TEXT_BYTES)
  ) {
    throw new JsonSourceError("limit");
  }
  const prefixLength = source.startsWith(")]}'\n") ? 5 : source.startsWith(")]}',\n") ? 6 : 0;
  let offset = prefixLength;
  const nodes = new Map<string, JsonSourceNode>();
  const invalid = (): never => {
    throw new JsonSourceError("invalid");
  };
  const whitespace = (): void => {
    while (offset < source.length && /[\x20\t\r\n]/.test(source[offset]!)) {
      offset++;
    }
  };
  const stringToken = (): { token: string; value: string } => {
    const start = offset;
    if (source[offset++] !== '"') {
      invalid();
    }
    while (offset < source.length) {
      const character = source[offset++]!;
      if (character === '"') {
        const token = source.slice(start, offset);
        // Only a single, grammar-checked string token is decoded with JSON.parse.
        return { token, value: JSON.parse(token) as string };
      }
      if (character.charCodeAt(0) < 0x20) {
        invalid();
      }
      if (character === "\\") {
        const escape = source[offset++];
        if (escape === "u") {
          if (!/^[\da-fA-F]{4}$/.test(source.slice(offset, offset + 4))) {
            invalid();
          }
          offset += 4;
        } else if (!escape || !'"\\/bfnrt'.includes(escape)) {
          invalid();
        }
      }
    }
    return invalid();
  };
  const parse = (
    depth: number,
    name: string,
    named: boolean,
    keyToken: string | null,
    nameStart: number,
    id: string,
  ): JsonSourceNode => {
    if (mode === "preview" && (depth > 32 || nodes.size >= 10000)) {
      throw new JsonSourceError("limit");
    }
    whitespace();
    const start = offset;
    const node: JsonSourceNode = {
      id,
      name,
      named,
      keyToken,
      nameStart,
      start,
      end: start,
      kind: "null",
      scalar: null,
      pointer: null,
      children: [],
    };
    nodes.set(node.id, node);
    const character = source[offset];
    if (character === "{" || character === "[") {
      node.kind = character === "{" ? "object" : "array";
      offset++;
    } else if (character === '"') {
      node.kind = "string";
      node.scalar = stringToken().value;
    } else {
      const rest = source.slice(offset, offset + 6);
      const literal = rest.startsWith("true")
        ? "true"
        : rest.startsWith("false")
          ? "false"
          : rest.startsWith("null")
            ? "null"
            : null;
      if (literal) {
        node.kind = literal === "null" ? "null" : "boolean";
        node.scalar = literal;
        offset += literal.length;
      } else {
        const match = /^-?(?:0|[1-9]\d*)(?:\.\d+)?(?:[eE][+-]?\d+)?/.exec(source.slice(offset));
        if (!match) {
          invalid();
        }
        node.kind = "number";
        node.scalar = match![0];
        offset += match![0].length;
      }
    }
    node.end = offset;
    return node;
  };
  // Keep nesting on the heap. Only open containers need a frame.
  const open: JsonSourceNode[] = [];
  const begin = (node: JsonSourceNode): void => {
    if (node.kind === "object" || node.kind === "array") {
      open.push(node);
    }
  };
  const root = parse(0, "JSON", false, null, prefixLength, "json-0");
  begin(root);
  while (open.length) {
    const parent = open[open.length - 1]!;
    const object = parent.kind === "object";
    whitespace();
    if (source[offset] === (object ? "}" : "]")) {
      parent.end = ++offset;
      open.pop();
      continue;
    }
    const index = parent.children.length;
    if (index) {
      if (source[offset++] !== ",") {
        invalid();
      }
      whitespace();
    }
    const nameAt = offset;
    const key = object ? stringToken() : null;
    if (object) {
      whitespace();
      if (source[offset++] !== ":") {
        invalid();
      }
    }
    // Bound the length of internal IDs even for arbitrarily deep inputs.
    const id = open.length > 32 ? "json-n" + nodes.size : parent.id + "." + index;
    const child = parse(
      open.length,
      key?.value ?? "[" + index + "]",
      true,
      key?.token ?? null,
      nameAt,
      id,
    );
    parent.children.push(child);
    begin(child);
  }
  whitespace();
  if (offset !== source.length) {
    invalid();
  }
  // Nodes were inserted in parent-before-child order.
  root.pointer = "";
  for (const node of nodes.values()) {
    if (!node.children.length || node.pointer === null) {
      continue;
    }
    const counts = new Map<string, number>();
    if (node.kind === "object") {
      for (const child of node.children) {
        counts.set(child.name, (counts.get(child.name) ?? 0) + 1);
      }
    }
    for (const [index, child] of node.children.entries()) {
      const part = node.kind === "array" ? String(index) : pointerPart(child.name);
      // Clipboard Unicode cannot retain unpaired surrogates or embedded NUL,
      // and operating systems can normalize line-ending controls.
      // eslint-disable-next-line no-control-regex -- Only offer lossless plain pointers.
      const uncopyable = /[\u0000-\u001f\ud800-\udfff]/u.test(child.name);
      child.pointer = counts.get(child.name)! > 1 || uncopyable ? null : node.pointer + "/" + part;
    }
  }
  return { source, root, nodes, prefixLength };
}

export function replaceJsonSourceValue(
  document: JsonSourceDocument,
  node: JsonSourceNode,
  value: string,
): string {
  const { source } = document;
  const original = source.slice(node.start, node.end);
  // A text control normalizes line endings. Applying an untouched value is a no-op.
  if (value === original.replace(/\r\n?/g, "\n")) {
    return source;
  }
  const replacement = parseJsonSource(value);
  if (replacement.prefixLength) {
    throw new JsonSourceError("invalid");
  }
  const newline = source.match(/\r\n|\r|\n/)?.[0] ?? "\n";
  const token = value
    .slice(replacement.root.start, replacement.root.end)
    .replace(/\r\n?|\n/g, newline);
  const edited = source.slice(0, node.start) + token + source.slice(node.end);
  parseJsonSource(edited);
  return edited;
}

/** Indentation changes whitespace only; keys, duplicate occurrences and tokens stay exact. */
export function formatJsonSource(
  document: JsonSourceDocument,
  mode: "preview" | "full" = "preview",
): string {
  let length = 0;
  const pieces: string[] = [];
  const add = (text: string): void => {
    length += text.length;
    if (mode === "preview" && length > COPY_TEXT_BYTES) {
      throw new JsonSourceError("limit");
    }
    pieces.push(text);
  };
  // Saturate indentation so deep documents don't create quadratic whitespace.
  const indent = (depth: number) => "  ".repeat(Math.min(depth, 64));
  // Record display positions as we go so full inspection never needs a second tree.
  const push = (node: JsonSourceNode, nameStart: number) => {
    if (mode === "full") {
      node.formatted = { nameStart, start: length, end: length };
    }
    return { node, next: 0 };
  };
  const stack = [push(document.root, 0)];
  while (stack.length) {
    const frame = stack[stack.length - 1]!;
    const { node, next } = frame;
    const object = node.kind === "object";
    if (!object && node.kind !== "array") {
      add(document.source.slice(node.start, node.end));
      if (mode === "full") {
        node.formatted!.end = length;
      }
      stack.pop();
      continue;
    }
    if (!next) {
      add(object ? "{" : "[");
    }
    const child = node.children[next];
    if (child) {
      add((next ? ",\n" : "\n") + indent(stack.length));
      const nameStart = length;
      if (object) {
        add(child.keyToken! + ": ");
      }
      frame.next++;
      stack.push(push(child, nameStart));
    } else {
      if (next) {
        add("\n" + indent(stack.length - 1));
      }
      add(object ? "}" : "]");
      if (mode === "full") {
        node.formatted!.end = length;
      }
      stack.pop();
    }
  }
  const output = pieces.join("");
  if (mode === "preview" && new TextEncoder().encode(output).length > COPY_TEXT_BYTES) {
    throw new JsonSourceError("limit");
  }
  return output;
}

export function jsonCopyActions(document: JsonSourceDocument, node: JsonSourceNode): CopyAction[] {
  const scalar = node.kind !== "object" && node.kind !== "array";
  const actions = node.named
    ? scalar
      ? fieldCopyActions(node.name, () => node.scalar!)
      : [nameCopyAction(node.name)]
    : scalar
      ? [{ id: "value", label: "Copy value", read: () => copyScalar(node.scalar!) }]
      : [];
  if (!scalar) {
    // Let copyTree stop at its clipboard budget without materializing wide subtrees.
    function* children(item: JsonSourceNode): Iterable<CopyTreeNode> {
      for (const child of item.children) {
        yield tree(child);
      }
    }
    const tree = (item: JsonSourceNode): CopyTreeNode => ({
      name: item.name,
      value: item.scalar,
      children: children(item),
    });
    actions.push({ id: "subtree", label: "Copy subtree", read: () => copyTree(tree(node)) });
  }
  actions.push({
    id: "json",
    label: "Copy as JSON",
    read: () => document.source.slice(node.start, node.end),
  });
  if (node.pointer !== null) {
    actions.push({ id: "pointer", label: "Copy JSON Pointer", read: () => node.pointer! });
  }
  return actions;
}

/** A pointer target is a field's key or value; whitespace targets its container. */
export function jsonNodeAt(
  document: JsonSourceDocument,
  offset: number,
  formatted = false,
): JsonSourceNode | null {
  const contains = (node: JsonSourceNode) => {
    const range = formatted ? node.formatted : node;
    return !!range && offset >= range.nameStart && offset < range.end;
  };
  let node = document.root;
  if (!contains(node)) {
    return null;
  }
  for (;;) {
    const child = node.children.find(contains);
    if (!child) {
      return node;
    }
    node = child;
  }
}

export function jsonSnapshot(
  document: JsonSourceDocument,
  id: string,
  showSource: (id: string) => void,
  editValue?: (id: string) => void,
): StructuredSnapshot {
  const convert = (node: JsonSourceNode): VisualizerNode => {
    let value: Value;
    if (node.kind === "object" || node.kind === "array") {
      value = { kind: node.kind, count: node.children.length };
    } else if (node.kind === "boolean") {
      value = { kind: "boolean", value: node.scalar === "true" };
    } else if (node.kind === "null") {
      value = { kind: "null" };
    } else if (node.kind === "number") {
      value = { kind: "number", value: node.scalar! };
    } else {
      value = { kind: "string", value: node.scalar! };
    }
    return {
      id: node.id,
      name: node.name,
      value,
      format: { protocol: "JSON " + node.kind },
      spans: [],
      children: [],
    };
  };
  const root = convert(document.root);
  const pending = [{ node: document.root, target: root }];
  while (pending.length) {
    const { node, target } = pending.pop()!;
    for (const child of node.children) {
      const entry = convert(child);
      target.children.push(entry);
      if (child.children.length) {
        pending.push({ node: child, target: entry });
      }
    }
  }
  return {
    id,
    document: {
      title: "JSON fields",
      status: editValue ? "Draft" : "Read only",
      presentation: "tree",
      summary: document.nodes.size.toLocaleString() + " JSON values",
      roots: [root],
      sources: [],
      diagnostics: [],
    },
    nodePresentation: (nodeId) => {
      const node = document.nodes.get(nodeId);
      if (!node) {
        return;
      }
      const blank = (text: string, label: string): string | undefined => {
        if (!text) {
          return `"" (empty ${label})`;
        }
        if (/^\s+$/u.test(text)) {
          const preview = JSON.stringify(text.slice(0, 32)).replace(
            /\s/gu,
            (character) => "\\u" + character.charCodeAt(0).toString(16).padStart(4, "0"),
          );
          return `${preview}${text.length > 32 ? "…" : ""} (whitespace ${label}, ${text.length} ${text.length === 1 ? "character" : "characters"})`;
        }
        return;
      };
      return {
        name:
          blank(node.name, "name") ??
          (/["\\\p{Cc}]/u.test(node.name) ? JSON.stringify(node.name) : node.name),
        ...(node.kind === "string"
          ? { value: blank(node.scalar!, "string") ?? document.source.slice(node.start, node.end) }
          : {}),
      };
    },
    copyActions: (nodeId) => {
      const node = document.nodes.get(nodeId) ?? (nodeId === "$document" ? document.root : null);
      if (!node) {
        throw new CopyError("The JSON field is unavailable.");
      }
      return jsonCopyActions(document, node);
    },
    showSource,
    ...(editValue ? { editValue } : {}),
    about: "Built-in JSON fields",
  };
}
