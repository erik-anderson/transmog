import { JsonSourceError, parseJsonSource } from "../body-source-viewer/json-source.js";
import type { BodySourcePreview } from "../body-source-viewer/source.js";
import { CopyError } from "../inspection-copy.js";
import type { HeadView, HeaderView, BreakpointCorrelation, BreakpointHeader } from "../models.js";
import { breakpointAddress } from "../paused-exchange/address.js";
import {
  draftContentType,
  headerDraft,
  responseBodyPresentation,
  submittedHeaders,
  unavailableBodyNotice,
  type BreakpointAction,
  type PausedMessage,
  type PausedMessageDraft,
} from "../paused-exchange/draft.js";
import {
  breakpointBodyBytes,
  breakpointBodyEncoding,
  bodyDraftInMode,
  type BreakpointBodyDraft,
} from "../paused-body-editor/body-draft.js";
import {
  bytesToHex,
  encodeBody,
  MAX_RESPONSE_BODY_BYTES,
  renderBodyBytes,
} from "../response-body-codec.js";
import { describeError } from "../utilities.js";

const draftBodyIds = new WeakMap<BreakpointBodyDraft, number>();
let nextDraftBodyId = 0;
const utf8 = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });
const textEncoder = new TextEncoder();

interface PausedInspectorHead {
  key: string;
  correlation: BreakpointCorrelation;
  head: (Omit<HeadView, "headers"> & { headers: PausedHeaderView[] }) | null;
  headNotice: string;
  url: string | null;
}

interface PausedHeaderView extends HeaderView {
  sourceText: string | null;
}

interface DraftInspectorSource extends PausedInspectorHead {
  kind: "draft";
  body: BreakpointBodyDraft | Uint8Array | null;
  contentType: string | null;
  contentEncodings: string[];
  bodyKey: string;
  emptyBodyNotice: string;
  bodyUnavailableNotice: string;
  originalBodyEmpty: boolean;
  declaredEmptyBody: boolean;
}

export interface SubmittedRequestInspection extends DraftInspectorSource {
  body: Uint8Array | null;
}

interface SentInspectorSource extends PausedInspectorHead {
  kind: "sent";
}

export type PausedInspectorSource = DraftInspectorSource | SentInspectorSource;

export interface BreakpointJsonChange {
  source: PausedInspectorSource;
  body: BreakpointBodyDraft;
}

function headerView(
  { name, value }: BreakpointHeader,
  index: number,
  redactedValueBytes?: number | null,
): PausedHeaderView {
  const fieldOverhead = textEncoder.encode(name).length + 4;
  if (redactedValueBytes !== undefined) {
    return {
      index,
      name,
      value: "",
      sourceText: null,
      binary: false,
      sensitive: true,
      fieldBytes: redactedValueBytes === null ? null : fieldOverhead + redactedValueBytes,
      valueBytes: redactedValueBytes,
    };
  }
  let sourceText: string | null;
  let binary: boolean;
  try {
    sourceText = utf8.decode(Uint8Array.from(value));
    // eslint-disable-next-line no-control-regex -- Render control characters as visible bytes.
    binary = /[\u0000-\u0008\u000a-\u001f\u007f-\u009f]/u.test(sourceText);
  } catch {
    sourceText = null;
    binary = true;
  }
  return {
    index,
    name,
    value: binary ? bytesToHex(value).replaceAll("\n", " ") : (sourceText ?? ""),
    sourceText,
    binary,
    sensitive: false,
    fieldBytes: fieldOverhead + value.length,
    valueBytes: value.length,
  };
}

export function copyPausedHeaders(head: NonNullable<PausedInspectorHead["head"]>): string {
  return head.headers
    .map(({ name, sourceText, sensitive }) => {
      if (sensitive) {
        return `${name}: [redacted]`;
      }
      if (sourceText === null) {
        throw new CopyError(
          "A header value contains bytes that cannot be copied as HTTP text. Use Copy value to get its hex bytes.",
        );
      }
      return `${name}: ${sourceText}`;
    })
    .join("\r\n");
}

export function breakpointDraftInspection(
  { correlation, detail }: PausedMessage,
  draft: PausedMessageDraft,
  submittedRedactedNames: readonly string[] = [],
): DraftInspectorSource {
  const request = detail.phase.startsWith("request");
  const boundary = request ? "client-request" : "client-response";
  const key = [correlation.controllerId, correlation.decisionId, detail.phase, "draft"].join(":");
  const editableHead = request ? detail.requestHead : detail.responseHead;
  const contentType = editableHead ? draftContentType(draft.headers) || null : detail.contentType;
  let head: PausedInspectorHead["head"] = null;
  let headNotice = "Headers are unavailable at this pause.";
  if (editableHead) {
    try {
      const redactedNames = new Set([
        ...(detail.draftRedactedHeaderNames ?? []),
        ...submittedRedactedNames,
      ]);
      head = {
        boundary,
        method: request ? draft.method : null,
        target: request ? draft.path : null,
        status: !request && /^\d{3}$/.test(draft.status) ? Number(draft.status) : null,
        protocol: "",
        headers: submittedHeaders(draft.headers).map((field, index) =>
          headerView(
            field,
            index,
            redactedNames.has(field.name.toLowerCase()) ? field.value.length : undefined,
          ),
        ),
      };
      headNotice = "";
    } catch (error: unknown) {
      headNotice = describeError(error);
    }
  }
  const target = detail.requestHead;
  const url =
    request && target
      ? breakpointAddress({
          ...detail,
          method: draft.method,
          scheme: target.scheme,
          authority: target.authority,
          pathAndQuery: draft.path,
        }).url
      : null;
  let bodyId = 0;
  if (draft.body) {
    bodyId = draftBodyIds.get(draft.body) ?? ++nextDraftBodyId;
    draftBodyIds.set(draft.body, bodyId);
  }
  const { notice: emptyBodyNotice, originalEmpty: originalBodyEmpty } = responseBodyPresentation(
    detail,
    draft.status,
  );
  // A headers-only stop has no captured body size to use in place of Content-Length.
  const declaredEmptyBody = detail.phase.endsWith("-head") && detail.wireBodySize === 0;
  return {
    key,
    correlation,
    kind: "draft",
    head,
    headNotice,
    url,
    body: draft.body,
    contentType,
    contentEncodings: detail.bodyEncodings.filter(
      (encoding) => encoding.toLowerCase() !== "identity",
    ),
    emptyBodyNotice,
    bodyUnavailableNotice: detail.bodyUnavailableReason ? unavailableBodyNotice(detail) : "",
    originalBodyEmpty,
    declaredEmptyBody,
    bodyKey: JSON.stringify([key, bodyId, contentType, emptyBodyNotice, declaredEmptyBody]),
  };
}

export function submittedRequestInspection(
  message: PausedMessage | undefined,
  action: BreakpointAction,
  redactedNames: readonly string[] = [],
): SubmittedRequestInspection | null {
  if (!message) {
    return null;
  }
  const head = "head" in action && action.head && "method" in action.head ? action.head : null;
  const sourceDraft: PausedMessageDraft = head
    ? {
        ...message.original,
        method: head.method,
        path: head.path_and_query,
        headers: headerDraft(head.headers, message.detail.phase),
      }
    : message.original;
  const bytes = ("body" in action ? action.body : undefined) ?? message.original.body?.viewBytes;
  // Only the submitted message is needed after this stop. Release original wire data,
  // editing buffers, and any local reply the operator chose not to send.
  return {
    ...breakpointDraftInspection(message, sourceDraft, redactedNames),
    body: bytes ? Uint8Array.from(bytes) : null,
  };
}

export function breakpointJsonBody(
  source: DraftInspectorSource,
  text: string,
  limit: number,
): BreakpointBodyDraft {
  const { body, contentType } = source;
  if (!body || body instanceof Uint8Array) {
    throw new Error("This body is no longer editable.");
  }
  const currentBytes = breakpointBodyBytes(body, contentType);
  const encoding = breakpointBodyEncoding(currentBytes, contentType);
  const bytes = encodeBody(text, "text", encoding);
  if (bytes.length > limit) {
    throw new Error(`The body exceeds the ${limit.toLocaleString()}-byte breakpoint limit.`);
  }
  return bodyDraftInMode(bytes, body.mode, encoding);
}

export function breakpointSentInspection({
  correlation,
  detail,
}: PausedMessage): PausedInspectorSource | null {
  if (!detail.phase.startsWith("response")) {
    return null;
  }
  const request = detail.sentRequest;
  const url = request
    ? `${request.scheme}://${request.authority}${request.path_and_query === "*" ? "" : request.path_and_query}`
    : null;
  const redactions = new Map(detail.sentRequestRedactions);
  return {
    key: [correlation.controllerId, correlation.decisionId, detail.phase, "sent"].join(":"),
    correlation,
    kind: "sent",
    head: request
      ? {
          boundary: "upstream-request",
          method: request.method,
          target: request.path_and_query === "*" ? "*" : url,
          status: null,
          protocol: "",
          headers: request.headers.map((header, index) =>
            headerView(header, index, redactions.get(index)),
          ),
        }
      : null,
    headNotice: request ? "" : "No prepared request is available for this response.",
    url,
  };
}

function completeTextPrefix(bytes: number[] | Uint8Array, end: number, encoding: string): number {
  if (encoding.startsWith("utf-32")) {
    return end - (end % 4);
  }
  if (encoding.startsWith("utf-16")) {
    const aligned = end - (end % 2);
    const highByte = bytes[aligned - (encoding.startsWith("utf-16le") ? 1 : 2)] ?? 0;
    return highByte >= 0xd8 && highByte <= 0xdb ? aligned - 2 : aligned;
  }
  if (encoding.startsWith("utf-8")) {
    let start = end - 1;
    while (start > 0 && end - start < 4 && (bytes[start]! & 0xc0) === 0x80) {
      start--;
    }
    const leading = bytes[start]!;
    const width =
      leading < 0xc2 ? 1 : leading < 0xe0 ? 2 : leading < 0xf0 ? 3 : leading < 0xf5 ? 4 : 1;
    if (width > end - start) {
      return start;
    }
  }
  return end;
}

function draftText(
  bytes: number[] | Uint8Array,
  maxBytes: number,
  contentType: string | null,
): string | null {
  const encoding = breakpointBodyEncoding(Array.from(bytes.slice(0, 4)), contentType);
  if (encoding === null) {
    return null;
  }
  const end =
    bytes.length > maxBytes ? completeTextPrefix(bytes, maxBytes, encoding) : bytes.length;
  if (end === 0) {
    return "";
  }
  try {
    const prefix =
      bytes instanceof Uint8Array ? Array.from(bytes.subarray(0, end)) : bytes.slice(0, end);
    return renderBodyBytes(prefix, "text", encoding);
  } catch {
    return null;
  }
}

export function inspectPausedDraft(
  source: DraftInspectorSource,
  viewer: string,
  limit: number | "full",
  key: string,
): {
  notice?: string;
  source?: BodySourcePreview;
  bytes?: Uint8Array;
  total?: number;
  declared?: boolean;
  truncated?: boolean;
} {
  if (!source.body) {
    if (source.originalBodyEmpty) {
      return { total: 0, notice: source.emptyBodyNotice };
    }
    const availabilityNotice = source.declaredEmptyBody
      ? "Content-Length declares a 0-byte body at this pause."
      : source.bodyUnavailableNotice || "Body bytes are unavailable at this headers-only pause.";
    return {
      ...(source.declaredEmptyBody ? { total: 0, declared: true } : {}),
      notice: [source.emptyBodyNotice, availabilityNotice].filter(Boolean).join(" "),
    };
  }
  let bytes: number[] | Uint8Array;
  try {
    bytes =
      source.body instanceof Uint8Array
        ? source.body
        : breakpointBodyBytes(source.body, source.contentType);
  } catch (error: unknown) {
    return { notice: describeError(error) };
  }
  const total = bytes.length;
  if (total === 0) {
    return { total, notice: source.emptyBodyNotice || "This message has no body." };
  }
  if (viewer === "bytes") {
    return { total, bytes: Uint8Array.from(bytes), truncated: false };
  }
  const maxBytes =
    limit === "full"
      ? total
      : Number.isFinite(limit)
        ? Math.min(Math.max(1, Math.trunc(limit)), MAX_RESPONSE_BODY_BYTES)
        : 262144;
  const truncated = total > maxBytes;
  const contentType = source.contentType?.split(";", 1)[0]?.trim().toLowerCase() ?? "";
  const autoText =
    !/^(?:audio|font|image|video)\//.test(contentType) &&
    !/^application\/(?:octet-stream|pdf|gzip|zip|protobuf|x-protobuf|msgpack)$/.test(contentType);
  const text =
    viewer !== "auto" || autoText || contentType === "image/svg+xml"
      ? draftText(bytes, maxBytes, source.contentType)
      : null;
  const json = contentType === "application/json" || contentType.endsWith("+json");
  if (limit === "full") {
    return text === null
      ? { total, notice: "The full body is not valid text." }
      : {
          total,
          truncated: false,
          source: {
            key,
            text,
            originalText: text,
            mediaType: source.contentType,
            formatted: viewer !== "original-text",
            truncated: false,
            fullJson: true,
          },
        };
  }
  if (!truncated && text !== null && (viewer === "formatted" || (viewer === "auto" && json))) {
    try {
      const document = parseJsonSource(text);
      return {
        total,
        truncated,
        notice: document.prefixLength ? "XSSI prefix omitted from this formatted view." : "",
        source: {
          key,
          text,
          originalText: text,
          mediaType: source.contentType,
          formatted: true,
          truncated,
        },
      };
    } catch (error: unknown) {
      if (
        viewer === "formatted" &&
        !(error instanceof JsonSourceError && error.reason === "limit")
      ) {
        return {
          total,
          truncated,
          notice:
            "The preview does not contain a complete JSON document. Open Text to inspect the source.",
        };
      }
    }
  }
  if (text !== null) {
    return {
      total,
      truncated,
      source: {
        key,
        text,
        originalText: text,
        mediaType: source.contentType,
        formatted: viewer === "formatted",
        truncated,
      },
    };
  }
  return viewer === "auto"
    ? { total, truncated, bytes: Uint8Array.from(truncated ? bytes.slice(0, maxBytes) : bytes) }
    : {
        total,
        truncated,
        notice: "The preview is unavailable as Unicode text. Open Hex to inspect its bytes.",
      };
}
