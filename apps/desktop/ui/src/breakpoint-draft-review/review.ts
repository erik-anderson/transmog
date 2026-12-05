import {
  breakpointBodyBytes,
  breakpointBodyEncoding,
  type BreakpointBodyDraft,
} from "../paused-body-editor/body-draft.js";
import {
  draftContentType,
  editedAction,
  emptyResponseAtHeaders,
  localResponseAction,
  messageChanges,
  statusAllowsNewBody,
  submittedHeaders,
  type BreakpointAction,
  type PausedMessage,
  type PausedMessageDraft,
} from "../paused-exchange/draft.js";
import type { BreakpointHeader } from "../models.js";
import { bytesToHex, equalBodyBytes, renderBodyBytes } from "../response-body-codec.js";
import { describeError } from "../utilities.js";

const absent = "—";
const sensitiveHeaders = ["authorization", "proxy-authorization", "cookie", "set-cookie"];
const managedHeaders = new Set(["host", "content-length", "transfer-encoding", "content-encoding"]);
const strippedBodyHeaders = [
  "Content-MD5",
  "Digest",
  "Content-Digest",
  "Repr-Digest",
  "Accept-Ranges",
];
const decoder = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });

export interface ReviewRow {
  label: string;
  before: string;
  after: string;
  beforeNote?: string;
  afterNote?: string;
}

export interface BreakpointDraftReview {
  rows: ReviewRow[];
  body: ReviewRow | null;
  effects: string[];
}

export interface BreakpointDraftReviewOptions {
  local: boolean;
  editedForward: boolean;
  redactSensitive: boolean;
  bodyLimit: number;
}

function excerpt(value: string, limit = 1024): string {
  return value.length <= limit ? value : value.slice(0, limit) + "…";
}

function headerValue(
  header: BreakpointHeader | undefined,
  redact: boolean,
): { text: string; note?: string } {
  if (!header) {
    return { text: "", note: "Absent" };
  }
  if (redact) {
    return { text: "", note: "[redacted]" };
  }
  if (!header.value.length) {
    return { text: "", note: "Empty value" };
  }
  try {
    const text = decoder.decode(Uint8Array.from(header.value));
    // eslint-disable-next-line no-control-regex -- Opaque bytes need an unambiguous preview.
    if (!/[\u0000-\u0008\u000a-\u001f\u007f-\u009f]/u.test(text)) {
      return { text };
    }
  } catch {
    // Non-Unicode header values are shown as hex.
  }
  return { text: bytesToHex(header.value).replaceAll("\n", " "), note: "Hex bytes" };
}

function headerChanges(
  before: BreakpointHeader[],
  after: BreakpointHeader[],
  redacted: ReadonlySet<string>,
  local: boolean,
  request: boolean,
): { rows: ReviewRow[]; moved: boolean; recased: boolean } {
  type Entry = { header: BreakpointHeader; index: number };
  const byName = new Map<string, { before: Entry[]; after: Entry[] }>();
  for (const [side, headers] of [
    ["before", before],
    ["after", after],
  ] as const) {
    for (const [index, header] of headers.entries()) {
      const name = header.name.toLowerCase();
      if (!local && managedHeaders.has(name) && (request || name !== "host")) {
        continue;
      }
      let group = byName.get(name);
      if (!group) {
        group = { before: [], after: [] };
        byName.set(name, group);
      }
      group[side].push({ header, index });
    }
  }
  const rows: ReviewRow[] = [];
  const retained = new Map<number, number>();
  let recased = false;
  for (const [name, group] of byName) {
    const newFields = [...group.after];
    const oldFields = group.before.filter((old) => {
      const same = newFields.findIndex((next) =>
        equalBodyBytes(old.header.value, next.header.value),
      );
      if (same >= 0) {
        const next = newFields[same]!;
        retained.set(old.index, next.index);
        recased ||= old.header.name !== next.header.name;
        newFields.splice(same, 1);
      }
      return same < 0;
    });
    // Pair same-named replacements too, so moving a header while editing its
    // value still counts as an order change.
    for (const [index, old] of oldFields.entries()) {
      const next = newFields[index];
      if (next) {
        retained.set(old.index, next.index);
        recased ||= old.header.name !== next.header.name;
      }
    }
    // Compare repeated fields by occurrence so the review shows exactly which values
    // occupy each position, even when a replacement is also moved.
    const repeated = group.before.length > 1 || group.after.length > 1;
    const positions = repeated ? group : { before: oldFields, after: newFields };
    for (
      let index = 0;
      index < Math.max(positions.before.length, positions.after.length);
      index++
    ) {
      const old = positions.before[index]?.header;
      const next = positions.after[index]?.header;
      if (old && next && equalBodyBytes(old.value, next.value)) {
        continue;
      }
      const priorValue = headerValue(old, redacted.has(name));
      const nextValue = headerValue(next, redacted.has(name));
      const start =
        priorValue.note === nextValue.note
          ? Math.max(0, firstDifference(priorValue.text, nextValue.text) - 48)
          : 0;
      const show = (value: string): string => (start ? "…" : "") + excerpt(value.slice(start));
      const headerName = next?.name ?? old!.name;
      rows.push({
        label: repeated ? `${headerName} #${index + 1}` : headerName,
        before: show(priorValue.text),
        after: show(nextValue.text),
        ...(priorValue.note ? { beforeNote: priorValue.note } : {}),
        ...(nextValue.note ? { afterNote: nextValue.note } : {}),
      });
    }
  }
  let highest = -1;
  const moved = before.some((_, index) => {
    const next = retained.get(index);
    if (next === undefined) {
      return false;
    }
    if (next < highest) {
      return true;
    }
    highest = next;
    return false;
  });
  return { rows, moved, recased };
}

function bodyText(bytes: number[], type: string | null): string | null {
  if (!bytes.length) {
    return "";
  }
  try {
    return renderBodyBytes(bytes, "text", breakpointBodyEncoding(bytes, type));
  } catch {
    return null;
  }
}

function firstDifference(before: ArrayLike<unknown>, after: ArrayLike<unknown>): number {
  let start = 0;
  while (start < before.length && start < after.length && before[start] === after[start]) {
    start++;
  }
  return start;
}

function reviewBody(
  before: number[],
  after: number[],
  oldType: string | null,
  type: string | null,
  local: boolean,
): ReviewRow {
  const oldText = bodyText(before, oldType);
  const newText = bodyText(after, type);
  const size = (count: number): string =>
    `${count.toLocaleString()} ${count === 1 ? "byte" : "bytes"}`;
  const bodySizes = local ? size(after.length) : `${size(before.length)} → ${size(after.length)}`;
  if (local && !after.length) {
    return { label: `Local body · ${bodySizes}`, before: absent, after: "(empty body)" };
  }
  if (oldText !== null && newText !== null && oldText !== newText) {
    const limit = 256;
    const cropped = Math.max(oldText.length, newText.length) > limit;
    const start = cropped ? Math.max(0, firstDifference(oldText, newText) - 48) : 0;
    const show = (value: string): string =>
      value ? (start ? "…" : "") + excerpt(value.slice(start), limit) : "(empty body)";
    return {
      label: `${local ? "Local" : "Decoded"} body${cropped ? " excerpt" : ""} · ${bodySizes}`,
      before: local ? absent : show(oldText),
      after: show(newText),
    };
  }
  const cropped = Math.max(before.length, after.length) > 64;
  const start = cropped ? Math.max(0, firstDifference(before, after) - 8) : 0;
  const show = (bytes: number[]): string =>
    bytes.length
      ? (start ? "…\n" : "") +
        bytesToHex(bytes.slice(start, start + 64)) +
        (bytes.length > start + 64 ? "\n…" : "")
      : "(empty body)";
  return {
    label: `${local ? "Local" : "Decoded"} body${cropped ? " excerpt" : ""} (hex) · ${bodySizes}`,
    before: local ? absent : show(before),
    after: show(after),
  };
}

function draftHeaders(draft: PausedMessageDraft["headers"]): BreakpointHeader[] | null {
  try {
    return submittedHeaders(draft);
  } catch {
    return null;
  }
}

function draftBody(draft: BreakpointBodyDraft, contentType: string | null): number[] | null {
  try {
    return breakpointBodyBytes(draft, contentType);
  } catch {
    return null;
  }
}

export function reviewBreakpointDraft(
  message: PausedMessage,
  draft: PausedMessageDraft,
  { local, editedForward, redactSensitive, bodyLimit }: BreakpointDraftReviewOptions,
): BreakpointDraftReview {
  const { original, detail } = message;
  const effects: string[] = [];
  const rows: ReviewRow[] = [];
  const request = detail.phase.startsWith("request");
  const oldHead = local ? null : request ? detail.requestHead : detail.responseHead;
  const oldHeaders = oldHead?.headers ?? [];
  const redactedNames = new Set(
    [...(detail.draftRedactedHeaderNames ?? []), ...(redactSensitive ? sensitiveHeaders : [])].map(
      (name) => name.toLowerCase(),
    ),
  );
  const next = local ? draft.local : draft;
  let action: BreakpointAction | null = null;
  let validationError = "";
  try {
    action = local
      ? localResponseAction(draft.local, detail.method, bodyLimit)
      : editedAction({ ...message, draft }, bodyLimit);
  } catch (error: unknown) {
    validationError = describeError(error);
  }
  const testResponse = action?.action === "send-test-response";
  if (validationError) {
    effects.push(validationError);
  } else if (local) {
    effects.push("The client receives this response directly.");
  } else if (testResponse) {
    effects.push("The proxy will send a body with this normally bodyless response.");
  } else if (!editedForward) {
    effects.push("The proxy sends the original message from this pause.");
  }
  if (action && draft.pauseResponse && !local) {
    effects.push("The proxy will try to pause on this request’s response.");
  }
  if (!local && draft.method !== original.method) {
    rows.push({ label: "Method", before: original.method, after: draft.method });
  }
  if (!local && draft.path !== original.path) {
    rows.push({ label: "Path and query", before: original.path, after: draft.path });
  }
  if (local || draft.status !== original.status) {
    rows.push({ label: "Status", before: local ? absent : original.status, after: next.status });
  }
  const headers = action
    ? (("head" in action ? action.head?.headers : null) ?? oldHeaders)
    : local || oldHead
      ? draftHeaders(next.headers)
      : [];
  if (headers) {
    const changed = headerChanges(oldHeaders, headers, redactedNames, local, request);
    rows.push(...changed.rows);
    if (changed.moved) {
      effects.push("Header order changed.");
    }
    if (changed.recased) {
      effects.push("Header name casing changed.");
    }
    if (
      !local &&
      action &&
      !changed.rows.length &&
      !changed.moved &&
      !changed.recased &&
      messageChanges(draft, original).includes("headers")
    ) {
      effects.push("Header order or name casing changed.");
    }
  } else {
    effects.push("Correct the header draft to review its values.");
  }
  const contentType =
    local || oldHead ? draftContentType(next.headers) || null : detail.contentType;
  const before = local ? [] : (original.body?.viewBytes ?? []);
  const after = action
    ? (("body" in action ? action.body : null) ?? before)
    : next.body
      ? draftBody(next.body, contentType)
      : null;
  const changedBody =
    after !== null && (local || (before !== after && !equalBodyBytes(before, after)));
  const hasInheritedValidator = headers?.some(({ name, value }) => {
    const normalized = name.toLowerCase();
    return (
      (normalized === "etag" || normalized === "last-modified") &&
      oldHeaders.some(
        (header) => header.name.toLowerCase() === normalized && equalBodyBytes(header.value, value),
      )
    );
  });
  const body = changedBody
    ? reviewBody(before, after, detail.contentType, contentType, local)
    : null;
  if (next.body && !after) {
    effects.push("Correct the body draft to review its bytes.");
  }
  if (testResponse) {
    effects.push(
      "The proxy removes Content-Length, Transfer-Encoding, and Trailer for this test response.",
    );
    if (hasInheritedValidator) {
      effects.push("The proxy removes inherited ETag and Last-Modified values.");
    }
  } else if (action && (local || changedBody || rows.length)) {
    effects.push("The proxy manages Content-Length and transfer framing.");
  }
  if (action && !local && request && oldHead && rows.length) {
    effects.push("The proxy sets Host from the destination.");
  }
  const replacesEmptyResponse =
    emptyResponseAtHeaders(detail) &&
    (testResponse ||
      (action?.action === "replace-response-message" &&
        detail.method.toUpperCase() !== "HEAD" &&
        statusAllowsNewBody(draft.status)));
  if (action && !local && (changedBody || replacesEmptyResponse)) {
    const codings = detail.bodyEncodings.filter((coding) => coding.toLowerCase() !== "identity");
    if (codings.length && !replacesEmptyResponse) {
      effects.push(
        `The proxy reapplies Content-Encoding (${codings.join(", ")}). The encoded length is determined when the message is prepared.`,
      );
    }
    const names = new Set(headers?.map(({ name }) => name.toLowerCase()));
    const stripped = strippedBodyHeaders.filter((name) => names.has(name.toLowerCase()));
    if (replacesEmptyResponse) {
      for (const name of ["Content-Encoding", ...(!testResponse ? ["Trailer"] : [])]) {
        if (names.has(name.toLowerCase())) {
          stripped.push(name);
        }
      }
    }
    if (names.has("content-range")) {
      if (detail.phase === "response-message" && draft.status === "206") {
        effects.push("The proxy keeps Content-Range only if it can verify the final byte range.");
      } else {
        stripped.push("Content-Range");
      }
    }
    if (stripped.length) {
      effects.push(`The proxy removes ${stripped.join(", ")} from the outgoing message.`);
    }
    const showsValidators =
      detail.phase === "response-message" && (names.has("etag") || names.has("last-modified"));
    if (!testResponse && replacesEmptyResponse && hasInheritedValidator) {
      effects.push("The proxy removes inherited ETag and Last-Modified values.");
    } else if (!testResponse && showsValidators && !replacesEmptyResponse) {
      effects.push(
        "The proxy removes inherited ETag and Last-Modified values. It may retain replacements, depending on body processing.",
      );
    } else if (!stripped.length && !replacesEmptyResponse) {
      effects.push(
        "Body edits may remove validators and digests from the original message, including headers absent from this draft.",
      );
    }
  }
  return { rows, body, effects };
}
