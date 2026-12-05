import {
  encodeBody,
  equalBodyBytes,
  renderBodyBytes,
  type BodyMode,
} from "../response-body-codec.js";
import { responseCharset, responseTextEncoding } from "../utilities.js";

export interface BreakpointBodyDraft {
  mode: BodyMode;
  text: string;
  encoding: string | null;
  newline: string;
  viewText: string;
  viewBytes: number[];
}

export function breakpointBodyEncoding(bytes: number[], contentType: string | null): string | null {
  const signature = bytes.slice(0, 4).join(",");
  if (signature === "255,254,0,0") {
    return "utf-32le-bom";
  }
  if (signature === "0,0,254,255") {
    return "utf-32be-bom";
  }
  if (bytes[0] === 0xef && bytes[1] === 0xbb && bytes[2] === 0xbf) {
    return "utf-8-bom";
  }
  if (bytes[0] === 0xff && bytes[1] === 0xfe) {
    return "utf-16le-bom";
  }
  if (bytes[0] === 0xfe && bytes[1] === 0xff) {
    return "utf-16be-bom";
  }
  return responseTextEncoding(contentType);
}

export function newBreakpointBody(
  bytes: number[],
  contentType: string | null,
): BreakpointBodyDraft {
  const encoding = breakpointBodyEncoding(bytes, contentType);
  const mediaType = contentType?.split(";", 1)[0]?.trim().toLowerCase() ?? "";
  const binary =
    /^(?:audio|font|video)\//.test(mediaType) ||
    (mediaType.startsWith("image/") && mediaType !== "image/svg+xml") ||
    /^application\/(?:octet-stream|pdf|gzip|zip|protobuf|x-protobuf|msgpack)$/.test(mediaType);
  if (binary) {
    return bodyDraftInMode(bytes, "hex", encoding);
  }
  try {
    return bodyDraftInMode(bytes, "text", encoding);
  } catch {
    return bodyDraftInMode(bytes, "hex", encoding);
  }
}

export function bodyDraftInMode(
  bytes: number[],
  mode: BodyMode,
  encoding: string | null,
): BreakpointBodyDraft {
  const decoded = renderBodyBytes(bytes, mode, encoding);
  const firstNewline = decoded.match(/\r\n|\r|\n/)?.[0] ?? "\n";
  const differentNewlines =
    firstNewline === "\r\n" ? /(^|[^\r])\n|\r(?!\n)/g : firstNewline === "\r" ? /\n/g : /\r/g;
  if (mode === "text" && differentNewlines.test(decoded)) {
    throw new Error("Use Hex for this body because it mixes line endings.");
  }
  // Browser text controls and Monaco use a common newline representation.
  const text = decoded.replace(/\r\n|\r/g, "\n");
  return { mode, encoding, newline: firstNewline, text, viewText: text, viewBytes: bytes };
}

function bodyEditEncoding(encoding: string | null, contentType: string | null): string | null {
  const charset = responseCharset(contentType);
  if (charset === "utf-16" || charset === "utf-32") {
    // A generic Unicode charset uses the BOM to identify its byte order.
    const byteOrder = encoding?.startsWith(charset) ? encoding : `${charset}le`;
    return byteOrder.endsWith("-bom") ? byteOrder : `${byteOrder}-bom`;
  }
  const declared = responseTextEncoding(contentType, encoding);
  return encoding?.replace(/-bom$/, "") === declared ? encoding : declared;
}

export function breakpointBodyBytes(
  draft: BreakpointBodyDraft,
  contentType: string | null = null,
): number[] {
  return draft.text === draft.viewText
    ? draft.viewBytes
    : encodeBody(
        draft.mode === "text" ? draft.text.replaceAll("\n", draft.newline) : draft.text,
        draft.mode,
        bodyEditEncoding(draft.encoding, contentType),
      );
}

export function breakpointBodyHasBytes(
  draft: BreakpointBodyDraft | null,
  contentType: string | null,
): boolean {
  if (!draft) {
    return false;
  }
  if (draft.text === draft.viewText) {
    return draft.viewBytes.length > 0;
  }
  if (draft.mode === "hex") {
    return /\S/.test(draft.text);
  }
  return (
    draft.text.length > 0 ||
    Boolean(bodyEditEncoding(draft.encoding, contentType)?.endsWith("-bom"))
  );
}

export function changeBreakpointBodyMode(
  draft: BreakpointBodyDraft,
  mode: BodyMode,
  contentType: string | null,
): BreakpointBodyDraft {
  const bytes = breakpointBodyBytes(draft, contentType);
  const encoding = mode === "text" ? breakpointBodyEncoding(bytes, contentType) : draft.encoding;
  return bodyDraftInMode(bytes, mode, encoding);
}

export function breakpointBodyChanged(
  draft: BreakpointBodyDraft,
  original: BreakpointBodyDraft,
  contentType: string | null = null,
): boolean {
  if (draft.text === draft.viewText) {
    return (
      draft.viewBytes !== original.viewBytes && !equalBodyBytes(draft.viewBytes, original.viewBytes)
    );
  }
  if (
    draft.mode === "text" &&
    original.mode === "text" &&
    bodyEditEncoding(draft.encoding, contentType) === original.encoding &&
    draft.newline === original.newline
  ) {
    return draft.text !== original.text;
  }
  if (draft.mode === "hex") {
    const hex = draft.text.replace(/\s/g, "");
    const originalBytes = original.viewBytes;
    if (hex.length !== originalBytes.length * 2 || /[^a-f\d]/i.test(hex)) {
      return true;
    }
    return originalBytes.some(
      (byte, index) => byte !== Number.parseInt(hex.slice(index * 2, index * 2 + 2), 16),
    );
  }
  try {
    return !equalBodyBytes(breakpointBodyBytes(draft, contentType), original.viewBytes);
  } catch {
    return true;
  }
}
