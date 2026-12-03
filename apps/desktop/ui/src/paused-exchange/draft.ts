import type { HeaderDraft } from "../header-editor/header-editor.js";
import {
  enabledHeaderFields,
  formatHeaderText,
  HeaderValidationError,
  parseHeaderText,
  validateHeaderDraftRows,
  type HeaderField,
} from "../header-editor/headers.js";
import type {
  BreakpointCorrelation,
  BreakpointHeader,
  BreakpointRequestHead,
  BreakpointResponseHead,
  PausedExchange,
} from "../models.js";
import {
  breakpointBodyBytes,
  breakpointBodyChanged,
  newBreakpointBody,
  type BreakpointBodyDraft,
} from "../paused-body-editor/body-draft.js";
import { bytesToHex, decodeBodyBase64, equalBodyBytes } from "../response-body-codec.js";
import { parseHex } from "../utilities.js";

const MANAGED_HEADERS = "content-length transfer-encoding content-encoding";
const managedHeaderNames = new Set(MANAGED_HEADERS.split(" "));
const managedHostMessage =
  "Keep the original Host header. The proxy sets Host from the destination.";
const methodToken = /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/;
const encoder = new TextEncoder();
const decoder = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });

export interface LocalResponseDraft {
  status: string;
  headers: HeaderDraft;
  body: BreakpointBodyDraft;
}

export interface SavedBreakpointResponse {
  status: number;
  headers: BreakpointHeader[];
  bodyBase64: string;
  contentType: string | null;
}

export interface PausedMessageDraft {
  method: string;
  path: string;
  status: string;
  headers: HeaderDraft;
  body: BreakpointBodyDraft | null;
  pauseResponse: boolean;
  local: LocalResponseDraft;
}

export interface PausedMessage {
  correlation: BreakpointCorrelation;
  detail: PausedExchange;
  original: PausedMessageDraft;
  draft: PausedMessageDraft;
}

export type BreakpointAction =
  | { action: "continue" | "continue-and-pause-response" }
  | { action: "abort"; reason: string }
  | { action: "replace-body"; body: number[] }
  | {
      action: "replace-request-head" | "replace-request-head-and-pause-response";
      head: BreakpointRequestHead;
    }
  | { action: "replace-response-head"; head: BreakpointResponseHead }
  | {
      action: "replace-request-message" | "replace-request-message-and-pause-response";
      head?: BreakpointRequestHead;
      body?: number[];
    }
  | { action: "replace-response-message"; head?: BreakpointResponseHead; body?: number[] }
  | { action: "respond-locally"; head: BreakpointResponseHead; body: number[] };

function displayHeader(header: BreakpointHeader): HeaderField {
  try {
    const value = decoder.decode(Uint8Array.from(header.value));
    // eslint-disable-next-line no-control-regex -- Preserve any opaque values as hex.
    if (!/[\u0000-\u0008\u000a-\u001f\u007f-\u009f]/u.test(value)) {
      return { name: header.name, value };
    }
  } catch {
    // HTTP field values can contain non-Unicode octets.
  }
  return { name: header.name, value: "", valueHex: bytesToHex(header.value) };
}

function isHostHeader(header: { name: string }): boolean {
  return header.name.toLowerCase() === "host";
}

function headerDraft(
  headers: BreakpointHeader[],
  phase?: BreakpointCorrelation["phase"],
): HeaderDraft {
  const rows = headers.map((header) => ({
    ...displayHeader(header),
    ...(phase &&
    (managedHeaderNames.has(header.name.toLowerCase()) ||
      (phase.startsWith("request") && isHostHeader(header)))
      ? { locked: true }
      : {}),
  }));
  return { value: formatHeaderText(rows), mode: "rows", rows, customError: "" };
}

export function newPausedMessage(
  correlation: BreakpointCorrelation,
  detail: PausedExchange,
): PausedMessage {
  const head = detail.phase.startsWith("request") ? detail.requestHead : detail.responseHead;
  const original: PausedMessageDraft = {
    method: detail.requestHead?.method ?? detail.method,
    path: detail.requestHead?.path_and_query ?? detail.pathAndQuery,
    status: detail.responseHead ? String(detail.responseHead.status) : "",
    headers: headerDraft(head?.headers ?? [], detail.phase),
    body:
      detail.bodyHex === null
        ? null
        : newBreakpointBody(parseHex(detail.bodyHex), detail.contentType),
    pauseResponse: false,
    local: {
      status: "200",
      headers: headerDraft([
        { name: "Content-Type", value: Array.from(encoder.encode("text/plain; charset=utf-8")) },
      ]),
      body: newBreakpointBody([], "text/plain; charset=utf-8"),
    },
  };
  return { correlation, detail, original, draft: original };
}

export function submittedHeaders(draft: HeaderDraft): BreakpointHeader[] {
  const fields =
    draft.mode === "text" ? parseHeaderText(draft.value, true) : enabledHeaderFields(draft.rows);
  if (draft.mode === "rows") {
    validateHeaderDraftRows(draft.rows);
  }
  return fields.map(toBreakpointHeader);
}

function toBreakpointHeader({ name, value, valueHex }: HeaderField): BreakpointHeader {
  return {
    name,
    value: valueHex === undefined ? Array.from(encoder.encode(value)) : parseHex(valueHex),
  };
}

export function draftContentType(draft: HeaderDraft): string {
  try {
    const fields =
      draft.mode === "text" ? parseHeaderText(draft.value, true) : enabledHeaderFields(draft.rows);
    const field = fields.find((header) => header.name.toLowerCase() === "content-type");
    return field?.valueHex === undefined
      ? (field?.value ?? "")
      : decoder.decode(Uint8Array.from(parseHex(field.valueHex)));
  } catch {
    return "";
  }
}

export function localResponseFromAsset(
  asset: SavedBreakpointResponse,
  limit: number,
): LocalResponseDraft {
  const padding = asset.bodyBase64.endsWith("==") ? 2 : asset.bodyBase64.endsWith("=") ? 1 : 0;
  const byteLength = (asset.bodyBase64.length / 4) * 3 - padding;
  if (byteLength > limit) {
    throw new Error(
      `The decoded response exceeds the ${limit.toLocaleString()}-byte breakpoint limit.`,
    );
  }
  const sourceHeaders = asset.headers.filter(
    (field) => !managedHeaderNames.has(field.name.toLowerCase()),
  );
  if (
    asset.contentType &&
    !sourceHeaders.some((field) => field.name.toLowerCase() === "content-type")
  ) {
    sourceHeaders.push({
      name: "Content-Type",
      value: Array.from(encoder.encode(asset.contentType)),
    });
  }
  return {
    status: String(asset.status),
    headers: headerDraft(sourceHeaders),
    body: newBreakpointBody(decodeBodyBase64(asset.bodyBase64), asset.contentType),
  };
}

function equalHeaders(left: BreakpointHeader[], right: BreakpointHeader[]): boolean {
  return (
    left.length === right.length &&
    left.every(
      (header, index) =>
        header.name === right[index]!.name && equalBodyBytes(header.value, right[index]!.value),
    )
  );
}

/** Request Host is captured evidence. Forwarding derives its value from the destination. */
export function validateRequestHost(fields: HeaderField[], request: BreakpointRequestHead): void {
  checkRequestHost(fields.filter(isHostHeader).map(toBreakpointHeader), request);
}

function checkRequestHost(fields: BreakpointHeader[], request: BreakpointRequestHead): void {
  const original = request.headers.filter(isHostHeader);
  if (!equalHeaders(fields, original)) {
    throw new HeaderValidationError(
      original.length
        ? managedHostMessage
        : "Remove the Host header. The proxy sets Host from the destination.",
      0,
    );
  }
}

function headersChanged(draft: HeaderDraft, original: HeaderDraft): boolean {
  if (draft === original) {
    return false;
  }
  try {
    return !equalHeaders(submittedHeaders(draft), submittedHeaders(original));
  } catch {
    return true;
  }
}

export function localDraftChanged(
  draft: LocalResponseDraft,
  original: LocalResponseDraft,
): boolean {
  return (
    draft.status !== original.status ||
    headersChanged(draft.headers, original.headers) ||
    breakpointBodyChanged(draft.body, original.body, draftContentType(draft.headers))
  );
}

export function messageChanges(
  draft: PausedMessageDraft,
  original: PausedMessageDraft,
  contentType: string | null = draftContentType(draft.headers),
): string[] {
  const changes = [];
  if (draft.method !== original.method) {
    changes.push("method");
  }
  if (draft.path !== original.path) {
    changes.push("path and query");
  }
  if (draft.status !== original.status) {
    changes.push("status");
  }
  if (headersChanged(draft.headers, original.headers)) {
    changes.push("headers");
  }
  if (
    draft.body &&
    original.body &&
    breakpointBodyChanged(draft.body, original.body, contentType)
  ) {
    changes.push("body");
  }
  return changes;
}

function bodyForSending(
  draft: BreakpointBodyDraft,
  limit: number,
  contentType: string | null,
): number[] {
  const body = breakpointBodyBytes(draft, contentType);
  if (body.length > limit) {
    throw new Error(`The body exceeds the ${limit.toLocaleString()}-byte breakpoint limit.`);
  }
  return body;
}

function statusCode(value: string): number {
  if (!/^[2-5]\d\d$/.test(value)) {
    throw new Error("Enter a response status from 200 through 599.");
  }
  return Number(value);
}

function responseWithoutBody(status: number): boolean {
  return (status >= 100 && status < 200) || status === 204 || status === 205 || status === 304;
}

export function responseBodyPresentation(
  detail: PausedExchange,
  draftStatus: string,
): { notice: string; originalEmpty: boolean; draftForbidden: boolean } {
  if (!detail.phase.startsWith("response")) {
    return { notice: "", originalEmpty: false, draftForbidden: false };
  }
  if (
    detail.method.toUpperCase() === "HEAD" ||
    detail.sentRequest?.method.toUpperCase() === "HEAD"
  ) {
    return {
      notice: "Responses to HEAD requests have no body.",
      originalEmpty: true,
      draftForbidden: true,
    };
  }
  const originalStatus = detail.status ?? detail.responseHead?.status;
  const status = detail.responseHead ? draftStatus : String(originalStatus ?? "");
  const originalEmpty = originalStatus !== undefined && responseWithoutBody(originalStatus);
  const draftForbidden = /^\d{3}$/.test(status) && responseWithoutBody(Number(status));
  let notice = "";
  if (originalEmpty) {
    notice =
      status === String(originalStatus)
        ? `HTTP ${originalStatus} responses have no body.`
        : `The original HTTP ${originalStatus} response had no body.`;
  } else if (draftForbidden) {
    notice = `The draft uses HTTP ${status}, a status with no response body.`;
  }
  return { notice, originalEmpty, draftForbidden };
}

function checkBodyless(status: number, body: number[]): void {
  if (responseWithoutBody(status) && body.length) {
    throw new Error(`Status ${status} requires an empty body.`);
  }
}

function managedHeaders(fields: BreakpointHeader[]): BreakpointHeader[] {
  return fields.filter((field) => managedHeaderNames.has(field.name.toLowerCase()));
}

export function localResponseAction(
  draft: LocalResponseDraft,
  requestMethod: string,
  limit: number,
): BreakpointAction {
  const status = statusCode(draft.status);
  const headers = submittedHeaders(draft.headers);
  if (managedHeaders(headers).length) {
    throw new Error(
      "Remove Content-Length, Transfer-Encoding and Content-Encoding. They are set from the local body.",
    );
  }
  const body = bodyForSending(draft.body, limit, draftContentType(draft.headers));
  if (body.length && requestMethod.toUpperCase() === "HEAD") {
    throw new Error("Clear the local response body for this HEAD request.");
  }
  checkBodyless(status, body);
  return { action: "respond-locally", head: { status, headers }, body };
}

export function editedAction(message: PausedMessage, limit: number): BreakpointAction {
  const { draft, original, detail } = message;
  const { phase, requestHead, responseHead } = detail;
  const contentType = phase.endsWith("-body")
    ? detail.contentType
    : draftContentType(draft.headers);
  const changes = messageChanges(draft, original, contentType);
  const body =
    changes.includes("body") && draft.body
      ? bodyForSending(draft.body, limit, contentType)
      : undefined;
  if (phase.endsWith("-body") && body) {
    return { action: "replace-body", body };
  }
  const combined = phase.endsWith("-message");
  const changeHead = changes.some((field) => field !== "body");
  if (!changeHead && !body) {
    return { action: draft.pauseResponse ? "continue-and-pause-response" : "continue" };
  }
  const headers = changeHead ? submittedHeaders(draft.headers) : null;
  if (
    headers &&
    !equalHeaders(managedHeaders(headers), managedHeaders(submittedHeaders(original.headers)))
  ) {
    throw new Error(
      "Restore the original Content-Length, Transfer-Encoding and Content-Encoding. The proxy manages these headers.",
    );
  }
  if (requestHead) {
    let head: BreakpointRequestHead | undefined;
    if (headers) {
      checkRequestHost(headers.filter(isHostHeader), requestHead);
      if (!methodToken.test(draft.method)) {
        throw new Error("Enter a valid HTTP method.");
      }
      if (
        draft.method.toUpperCase() === "CONNECT" &&
        requestHead.method.toUpperCase() !== "CONNECT"
      ) {
        throw new Error(
          "Choose another method. This paused request cannot become a CONNECT tunnel.",
        );
      }
      if (draft.path === "*" && draft.method !== "OPTIONS") {
        throw new Error("Use * only with the OPTIONS method.");
      }
      if (
        (!draft.path.startsWith("/") && draft.path !== "*") ||
        /[^\x21-\x7e]|#/.test(draft.path)
      ) {
        throw new Error(
          "Enter an HTTP path beginning with / and an optional query. Encode spaces and other special characters.",
        );
      }
      head = { ...requestHead, method: draft.method, path_and_query: draft.path, headers };
    }
    if (combined) {
      return {
        action: draft.pauseResponse
          ? "replace-request-message-and-pause-response"
          : "replace-request-message",
        ...(head ? { head } : {}),
        ...(body ? { body } : {}),
      };
    }
    if (head) {
      return {
        action: draft.pauseResponse
          ? "replace-request-head-and-pause-response"
          : "replace-request-head",
        head,
      };
    }
  }
  if (responseHead) {
    const status =
      draft.status === original.status ? responseHead.status : statusCode(draft.status);
    const head = headers ? { status, headers } : undefined;
    if (combined && draft.body) {
      checkBodyless(status, body ?? original.body?.viewBytes ?? []);
      return {
        action: "replace-response-message",
        ...(head ? { head } : {}),
        ...(body ? { body } : {}),
      };
    }
    if (head) {
      return { action: "replace-response-head", head };
    }
  }
  throw new Error("This pause does not have an editable message.");
}
