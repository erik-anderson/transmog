import {
  wallClock,
  clockOffset,
  resolverCache,
  timeBins,
} from "../netlog-diagnostics/exploration.js";
import {
  ms,
  sourceIcon,
  activitySeries,
  snapshots,
  sourceLabel,
  sourceResult,
} from "../netlog-diagnostics/presentation.js";
import type { CaptureTextSource } from "../capture-text/capture-text.js";
import type { TraceMetadata } from "../models.js";
import type { NetlogRequestEvidence, NetlogSummary } from "../netlog-diagnostics/models.js";

export interface CaptureDetails {
  name: string;
  summary: string;
  context: string;
  expansion: CaptureTextSource | null;
  networkTitle: string;
  networkSummary: string;
  networkContext: string;
  notes: Array<{ id: number; text: string }>;
  netlog: NetlogSummary | null;
}

export function captureDetails(trace?: TraceMetadata): CaptureDetails {
  const context = record(trace?.context);
  const network = record(context?.networkContext);
  const rawNetlog = record(context?.netlog);
  const netlog = normalizeNetlog(rawNetlog, context, trace?.contextTruncated === true);
  const networkContext =
    typeof context?.networkContext === "string"
      ? context.networkContext
      : typeof network?.output === "string"
        ? network.output
        : "";
  const networkTitle =
    typeof network?.command === "string"
      ? (network.purpose === "trace-save"
          ? "Network configuration at save time · "
          : network.purpose === "capture-start"
            ? "Network configuration at capture start · "
            : "Original network configuration · ") + network.command
      : networkContext
        ? "Network context"
        : "";
  const collected = typeof network?.collectedAt === "number" ? new Date(network.collectedAt) : null;
  const networkSummary = [
    typeof network?.platform === "string" ? network.platform : "",
    typeof network?.collector === "string" ? network.collector : "",
    typeof network?.computerName === "string" ? network.computerName : "",
    collected && Number.isFinite(collected.getTime())
      ? `Collected ${wallClock(0, collected.getTime())}`
      : "",
    ...(Array.isArray(network?.notes)
      ? network.notes.filter((note) => typeof note === "string")
      : []),
  ]
    .filter(Boolean)
    .join(" · ");
  const additional = context ? { ...context } : trace?.context;
  if (context && additional && typeof additional === "object") {
    if (networkTitle) {
      delete (additional as Record<string, unknown>).networkContext;
    }
    if (rawNetlog) {
      delete (additional as Record<string, unknown>).netlog;
    }
  }
  return {
    expansion: trace?.contextTruncated ? { kind: "metadata", id: trace.id } : null,
    name: trace ? captureDisplayName(trace) : "No imported captures",
    summary: netlog
      ? `${netlog.requestCount.toLocaleString()} HTTP ${netlog.requestCount === 1 ? "request" : "requests"} · ${netlog.eventCount.toLocaleString()} recorded ${netlog.eventCount === 1 ? "event" : "events"}${netlog.originalEventsAvailable ? "" : " in the original log"}${netlog.firstTick != null && netlog.lastTick != null ? " · " + ms(netlog.lastTick - netlog.firstTick) : ""}`
      : trace
        ? `${trace.sessions} ${trace.sessions === 1 ? "entry" : "entries"} · ${trace.format.toUpperCase()}`
        : "Import a saved capture to review its details here.",
    context:
      additional && (!context || Object.keys(additional).length)
        ? JSON.stringify(additional, null, 2)
        : "",
    networkTitle,
    networkContext,
    networkSummary,
    notes: trace?.notes.map((text, id) => ({ id, text })) ?? [],
    netlog,
  };
}

export type ClearedNetlog =
  "removed" | "diagnostics-cleared" | "events-suspended" | "events-restored";

export function reconcileClearedNetlog(
  trace: TraceMetadata,
  change: ClearedNetlog | undefined,
): TraceMetadata | undefined {
  switch (change) {
    case "removed":
      return undefined;
    case "diagnostics-cleared":
      return withoutNetlogDiagnostics(trace);
    case "events-suspended":
    case "events-restored":
      return withOriginalNetlogAvailability(trace, change === "events-restored");
    default:
      return trace;
  }
}

export function hasOriginalNetlog(trace: TraceMetadata): boolean {
  return record(record(trace.context)?.netlog)?.originalEventsAvailable === true;
}

export function withOriginalNetlogAvailability(
  trace: TraceMetadata,
  available: boolean,
): TraceMetadata {
  const context = record(trace.context);
  const netlog = record(context?.netlog);
  return netlog && netlog.originalEventsAvailable !== available
    ? {
        ...trace,
        context: { ...context, netlog: { ...netlog, originalEventsAvailable: available } },
      }
    : trace;
}

export function withoutNetlogDiagnostics(trace: TraceMetadata): TraceMetadata {
  const context = record(trace.context);
  if (!context) {
    return trace;
  }
  const remaining = { ...context };
  for (const key of ["netlog", "netlogRequestIssues", "constants", "polledData", "userComments"]) {
    delete remaining[key];
  }
  return { ...trace, context: remaining, contextTruncated: false };
}

function record(value: unknown): Record<string, unknown> | null {
  return typeof value === "object" && value !== null && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : null;
}

const count = (value: unknown): number =>
  typeof value === "number" && Number.isSafeInteger(value) && value >= 0 ? value : 0;
const records = (value: unknown): Array<Record<string, unknown>> =>
  Array.isArray(value) ? value.map(record).filter((row) => row != null) : [];
const strings = (value: unknown): string[] =>
  Array.isArray(value) ? value.filter((item) => typeof item === "string") : [];
const eventIndices = (value: unknown, first: number): number[] => {
  const indices = Array.isArray(value)
    ? value.filter(
        (item): item is number =>
          typeof item === "number" && Number.isSafeInteger(item) && item >= 0,
      )
    : [];
  return indices.length ? indices : [first];
};
const fields = (value: unknown) =>
  records(value).flatMap(({ label, value }) =>
    typeof label === "string" && typeof value === "string" ? [{ label, value }] : [],
  );
const sources = (value: unknown) =>
  records(value).flatMap((row) => {
    if (
      !(
        typeof row.sourceId === "number" ||
        (typeof row.sourceId === "string" && /^[0-9]+$/u.test(row.sourceId))
      ) ||
      typeof row.sourceType !== "string" ||
      typeof row.eventIndex !== "number"
    ) {
      return [];
    }
    const evidence = fields(row.fields);
    const title = sourceLabel(evidence);
    const result = sourceResult(
      evidence,
      false,
      typeof row.outcome === "string" ? row.outcome : undefined,
    );
    return [
      {
        sourceId: row.sourceId,
        displayId: typeof row.sourceDisplayId === "string" ? row.sourceDisplayId : row.sourceId,
        sourceType: row.sourceType,
        icon: sourceIcon(row.sourceType),
        eventIndex: row.eventIndex,
        supportingRecords: eventIndices(row.supportingRecords, row.eventIndex),
        // Keep provenance, addresses and distinct codes in the supporting fields.
        fields: evidence.filter(
          (field) =>
            !(field.label === "Host" && field.value === title) &&
            !(
              (field.label === "Network error" || field.label === "Failure") &&
              field.value === result
            ),
        ),
        title,
        result,
        originalRequestIds: strings(row.originalRequestIds),
      },
    ];
  });

function normalizeNetlog(
  raw: Record<string, unknown> | null,
  context: Record<string, unknown> | null,
  truncated: boolean,
): NetlogSummary | null {
  if (!raw || typeof raw.eventCount !== "number") {
    return null;
  }
  const offset = clockOffset(raw) ?? clockOffset(context?.constants);
  const firstTick = typeof raw.captureStartMs === "number" ? raw.captureStartMs : null;
  const lastTick = typeof raw.captureEndMs === "number" ? raw.captureEndMs : null;
  const polled = context?.polledData;
  const contexts = (Array.isArray(polled) ? polled : [polled]).flatMap((input: unknown, index) => {
    const cache = resolverCache(input, context?.constants, lastTick, offset);
    const sections = snapshots(input, truncated && !polled);
    return cache || sections.length ? [{ number: index + 1, cache, sections }] : [];
  });
  const activity = activitySeries(raw.activity, count(raw.intervalMs), firstTick);
  const outcomes = record(raw.outcomes);
  const names = [
    ["failed", "network failure", "network failures"],
    ["httpError", "HTTP error response", "HTTP error responses"],
    ["cancelled", "cancellation", "cancellations"],
    ["incomplete", "incomplete step", "incomplete steps"],
    ["unknown", "unrecorded response", "unrecorded responses"],
    ["redirect", "redirect", "redirects"],
    ["cached", "cache hit", "cache hits"],
    ["completed", "completed response", "completed responses"],
  ] as const;
  return {
    partial: context?.partial === true,
    firstTick,
    lastTick,
    clockOffset: offset,
    bins: timeBins(activity, firstTick, offset),
    multipleContexts: Array.isArray(polled) && polled.length > 1,
    contexts,
    eventCount: count(raw.eventCount),
    requestSourceCount: count(raw.requestSourceCount),
    outcomes: names.flatMap(([kind, singular, plural]) => {
      const total = count(outcomes?.[kind]);
      return total
        ? [
            {
              kind,
              label: total.toLocaleString() + " " + (total === 1 ? singular : plural),
              failed: kind === "failed" || kind === "httpError",
            },
          ]
        : [];
    }),
    diagnosticGroups: Object.entries(record(raw.diagnosticGroups) ?? {})
      .map(([operation, value]) => ({ operation, count: count(value) }))
      .filter((row) => row.count)
      .sort((a, b) => b.count - a.count),
    examples: Object.fromEntries(
      Object.entries(record(raw.failureExamples) ?? {}).flatMap(([key, value]) =>
        sources([value])
          .filter((item) => item.title && item.result)
          .map((item) => [key, item]),
      ),
    ),
    requestFailures: count(raw.requestFailures),
    otherFailures: count(raw.otherFailures),
    failureTotalKnown: typeof raw.failedEventCount === "number",
    earlierEventCount: count(raw.earlierEventCount),
    failedEventCount: count(raw.failedEventCount),
    indexedEventCount: count(raw.indexedEventCount),
    requestCount: count(raw.requestCount),
    dnsLookups: count(raw.dnsLookups),
    dnsFailures: count(raw.dnsFailures),
    socketCount: count(raw.socketCount),
    socketFailures: count(raw.socketFailures),
    intervalMs: count(raw.intervalMs),
    activity,
    tlsHandshakes: count(raw.tlsHandshakes),
    tlsFailures: count(raw.tlsFailures),
    browser: fields(raw.browser),
    extensions: fields(raw.extensions),
    dnsTotal: count(raw.dnsTotal),
    connectionsTotal: count(raw.connectionsTotal),
    dns: sources(raw.dns),
    connections: sources(raw.connections),
    requests: record(raw.requests) ?? {},
    requestEvidenceLimited: raw.requestEvidenceLimited === true,
    requestEvidencePaged: raw.requestEvidencePaged === true,
    originalEventsAvailable: raw.originalEventsAvailable === true,
  };
}

export function requestEvidence(
  summary: NetlogSummary | null,
  originalId: string | null,
): NetlogRequestEvidence | undefined {
  const raw =
    originalId && summary && Object.hasOwn(summary.requests, originalId)
      ? record(summary.requests[originalId])
      : null;
  if (!raw) {
    return;
  }
  const outcome = record(raw.outcome);
  return {
    hop: count(raw.hop),
    ...(outcome && typeof outcome.eventIndex === "number"
      ? {
          outcome: {
            eventIndex: outcome.eventIndex,
            ...(typeof outcome.status === "number" ? { status: outcome.status } : {}),
            ...(typeof outcome.networkError === "number"
              ? { networkError: outcome.networkError }
              : {}),
            ...(outcome.cached === true ? { cached: true } : {}),
            ...(outcome.cancelled === true ? { cancelled: true } : {}),
          },
        }
      : {}),
    cookies: records(raw.cookies).flatMap(({ eventIndex, operation, reasons, included }) =>
      typeof eventIndex === "number" && typeof operation === "string"
        ? [
            {
              eventIndex,
              operation,
              reasons: strings(reasons),
              ...(included === true ? { included } : {}),
            },
          ]
        : [],
    ),
    redirects: records(raw.redirects).flatMap(({ eventIndex, kind, status, reason }) =>
      typeof eventIndex === "number" && typeof kind === "string"
        ? [
            {
              eventIndex,
              kind,
              ...(typeof status === "number" ? { status } : {}),
              ...(typeof reason === "string" ? { reason } : {}),
            },
          ]
        : [],
    ),
    earlyHints: records(raw.earlyHints).flatMap(({ eventIndex, status, headerNames }) =>
      typeof eventIndex === "number" && status === 103
        ? [{ eventIndex, status, headerNames: strings(headerNames) }]
        : [],
    ),
  };
}

export function captureSourceOptions(
  traces: TraceMetadata[],
): Array<{ id: string; label: string }> {
  const names = new Map<string, number>();
  const paths = new Map<string, number>();
  const imports = new Map<string, number>();
  for (const trace of traces) {
    const name = captureDisplayName(trace);
    const path = captureDisplayName(trace, true);
    names.set(name, (names.get(name) ?? 0) + 1);
    paths.set(path, (paths.get(path) ?? 0) + 1);
  }
  const ordered = [...traces].sort(
    (a, b) => b.importedAt - a.importedAt || a.id.localeCompare(b.id),
  );
  return ordered.map((trace) => {
    const name = captureDisplayName(trace);
    const path = captureDisplayName(trace, true);
    const number = (imports.get(path) ?? 0) + 1;
    imports.set(path, number);
    return {
      id: trace.id,
      label:
        (names.get(name) ?? 0) < 2
          ? name
          : (paths.get(path) ?? 0) < 2
            ? path
            : `${path} · Import ${number}`,
    };
  });
}

export function captureDisplayName(trace: TraceMetadata, fullPath = false): string {
  const filename = fullPath ? trace.path || trace.name : trace.name;
  const member = record(trace.context)?.archiveMember;
  return typeof member === "string" && member ? `${filename} · ${member}` : filename;
}

export function captureIsPartial(trace: TraceMetadata): boolean {
  return record(trace.context)?.partial === true;
}

const cookieExplanations = new Map([
  ["EXCLUDE_SECURE_ONLY", "Requires a secure connection"],
  ["EXCLUDE_HTTP_ONLY", "Restricted to HTTP access"],
  ["EXCLUDE_DOMAIN_MISMATCH", "The domain did not match"],
  ["EXCLUDE_NOT_ON_PATH", "The request path did not match"],
  ["EXCLUDE_SAMESITE_STRICT", "Blocked by SameSite=Strict"],
  ["EXCLUDE_SAMESITE_LAX", "Blocked by SameSite=Lax"],
  ["EXCLUDE_SAMESITE_UNSPECIFIED_TREATED_AS_LAX", "Treated as SameSite=Lax"],
  ["EXCLUDE_SAMESITE_NONE_INSECURE", "SameSite=None requires a secure cookie"],
  ["EXCLUDE_USER_PREFERENCES", "Blocked by browser preferences"],
  ["EXCLUDE_THIRD_PARTY_PHASEOUT", "Blocked as a third-party cookie"],
]);

const cookieDecisionLabels = new Map([
  ["send", { included: "Cookie included in request", excluded: "Cookie excluded from request" }],
  ["store", { included: "Cookie allowed for storage", excluded: "Cookie excluded from storage" }],
  [
    "expire",
    { included: "Cookie allowed for expiration", excluded: "Cookie exclusion during expiration" },
  ],
]);

export function browserActivity(evidence: NetlogRequestEvidence | undefined): Array<{
  eventIndex: number;
  label: string;
  detail: string;
}> {
  if (!evidence) {
    return [];
  }
  return [
    ...evidence.cookies.map((event) => {
      const labels = cookieDecisionLabels.get(event.operation);
      return {
        eventIndex: event.eventIndex,
        label: event.included
          ? (labels?.included ?? "Cookie included")
          : (labels?.excluded ?? "Cookie excluded"),
        detail: event.included
          ? "INCLUDE"
          : event.reasons
              .map((reason) => {
                const explanation = cookieExplanations.get(reason);
                return explanation ? `${explanation} (${reason})` : reason;
              })
              .join(" · "),
      };
    }),
    ...evidence.redirects.map((event) => ({
      eventIndex: event.eventIndex,
      label:
        event.kind === "browser-https-upgrade"
          ? "Browser HTTPS upgrade"
          : event.kind === "browser-redirect"
            ? "Browser redirect"
            : "Recorded redirect",
      detail: [event.status ? `HTTP ${event.status}` : "", event.reason]
        .filter(Boolean)
        .join(" · "),
    })),
    ...evidence.earlyHints.map((event) => ({
      eventIndex: event.eventIndex,
      label: `${event.status} Early Hints`,
      detail: event.headerNames.join(", "),
    })),
  ].sort((a, b) => a.eventIndex - b.eventIndex);
}
