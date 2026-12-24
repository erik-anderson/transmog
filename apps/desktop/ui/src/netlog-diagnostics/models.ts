import type { resolverCache, timeBins } from "./exploration.js";
import type { activitySeries } from "./presentation.js";

export interface NetlogField {
  label: string;
  value: string;
}

export type NetlogSourceId = number | string;

export interface NetlogSummarySource {
  icon: string;
  sourceId: NetlogSourceId;
  displayId: NetlogSourceId;
  sourceType: string;
  eventIndex: number;
  supportingRecords?: number[];
  fields: NetlogField[];
  originalRequestIds: string[];
  title: string;
  result: string;
}

export interface NetlogRequestEvidence {
  hop: number;
  cookies: Array<{ eventIndex: number; operation: string; reasons: string[]; included?: true }>;
  redirects: Array<{ eventIndex: number; kind: string; status?: number; reason?: string }>;
  earlyHints: Array<{ eventIndex: number; status: number; headerNames: string[] }>;
  outcome?: {
    eventIndex: number;
    status?: number;
    networkError?: number;
    cancelled?: boolean;
    cached?: boolean;
  };
}

export interface NetlogSummary {
  requestSourceCount: number;
  outcomes: Array<{ kind: string; label: string; failed: boolean }>;
  diagnosticGroups: Array<{ operation: string; count: number }>;
  partial: boolean;
  eventCount: number;
  failureTotalKnown: boolean;
  requestFailures: number;
  otherFailures: number;
  examples: Record<string, NetlogSummarySource>;
  earlierEventCount: number;
  failedEventCount: number;
  indexedEventCount: number;
  requestCount: number;
  dnsLookups: number;
  dnsFailures: number;
  socketCount: number;
  socketFailures: number;
  intervalMs: number;
  clockOffset: number | null;
  firstTick: number | null;
  lastTick: number | null;
  bins: ReturnType<typeof timeBins>;
  multipleContexts: boolean;
  contexts: SnapshotContext[];
  activity: ReturnType<typeof activitySeries>;
  tlsHandshakes: number;
  tlsFailures: number;
  browser: NetlogField[];
  extensions: NetlogField[];
  dnsTotal: number;
  connectionsTotal: number;
  dns: NetlogSummarySource[];
  connections: NetlogSummarySource[];
  requests: Record<string, unknown>;
  requestEvidenceLimited: boolean;
  requestEvidencePaged: boolean;
  originalEventsAvailable?: boolean;
}

export interface SnapshotContext {
  number: number;
  cache: ReturnType<typeof resolverCache>;
  sections: SnapshotSection[];
}

export interface SnapshotSection {
  tab: string;
  title: string;
  rows: Array<{ name: string; detail: string; sourceId?: NetlogSourceId }>;
}

export interface SourceInfo {
  active?: boolean;
  matchingRequestIds?: string[];
  hops: Array<{
    originalId: string;
    host?: string;
    status?: number;
    available: boolean;
    destination?: string;
    resultKind?: string;
    finalError?: number | null;
  }>;
  hosts: string[];
  via: NetlogSourceId | null;
  viaDisplayId?: string;
  address: string | null;
  outcome: string | null;
  failure: string | null;
  count: number;
  createdMs?: number | null;
  startMs: number | null;
  endMs: number | null;
  limited: boolean;
  related: Array<{
    sourceId: NetlogSourceId;
    sourceDisplayId?: string;
    sourceType: string;
    host: string | null;
    address: string | null;
    outcome: string | null;
    startMs: number | null;
  }>;
}

export interface NetlogEvent {
  sourceInfo?: SourceInfo | null;
  alreadyActive?: boolean;
  passive?: boolean;
  offsetMs?: number | null;
  durationMs?: number | null;
  index: number;
  eventType: string;
  sourceType: string;
  sourceId?: NetlogSourceId;
  sourceOriginalId?: string;
  sourceScope?: string;
  originalRecordIndex?: number;
  timestampMs?: number;
  phase: string;
  category: string;
  fields: NetlogField[];
  requests: Array<{ id: string; originalId: string }>;
  dependencies: Array<{ sourceId: NetlogSourceId; sourceType: string; sourceDisplayId?: string }>;
  failed: boolean;
  requestsLimited: boolean;
  rawAvailable: boolean;
}

export interface RequestScope {
  destination: string;
  host: string | null;
  status: number | null;
  previous: string | null;
  next: string | null;
  direct: number;
  related: number;
  jumps: Array<[string, number]>;
}
export interface RowDetail {
  group: string | null;
  shared: boolean;
  reasons: Array<[string, number]>;
  expanded: boolean;
  depth: number;
  related: boolean;
}
export interface NetlogEventPage {
  window?: {
    start: number;
    rows: number;
    focus: number | null;
    revealed: number | null;
    request: RequestScope | null;
    details: RowDetail[];
  };
  activity?: { bins: unknown; width: number; lastTick: number | null };
  matched?: number;
  nextCursor: number | null;
  previousCursor: number | null;
  events: NetlogEvent[];
}

export interface NetlogRawEvent {
  json: string;
  truncated: boolean;
}

export interface NetlogRequestLink {
  traceId: string;
  originalId: string;
  id: string | null;
  button: HTMLButtonElement;
  reveal?: boolean;
  utc: boolean;
}

export interface NetlogFinding {
  title: string;
  detail: string;
  records: number[];
}

export interface NetlogRequestContext {
  startMs?: number | null;
  startClock?: string;
  outcome: NetlogFinding | null;
  timings: NetlogFinding[];
  connections: NetlogFinding[];
  certificates: NetlogFinding[];
  hop: number;
  observations: NetlogRequestEvidence;
}

export interface NetlogNavigation {
  related?: boolean;
  originalRequestId?: string;
  sourceId?: NetlogSourceId;
  records?: number[];
  linked?: Array<{ id: NetlogSourceId; label: string }>;
}
