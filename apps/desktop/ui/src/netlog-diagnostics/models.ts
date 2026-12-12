export interface NetlogField {
  label: string;
  value: string;
}

export type NetlogSourceId = number | string;

export interface NetlogSummarySource {
  sourceId: NetlogSourceId;
  sourceType: string;
  eventIndex: number;
  supportingRecords?: number[];
  fields: NetlogField[];
  originalRequestIds: string[];
}

export interface NetlogRequestEvidence {
  hop: number;
  cookies: Array<{ eventIndex: number; operation: string; reasons: string[]; included?: true }>;
  redirects: Array<{ eventIndex: number; kind: string; status?: number; reason?: string }>;
  earlyHints: Array<{ eventIndex: number; status: number; headerNames: string[] }>;
  outcome?: { eventIndex: number; status?: number; networkError?: number; cancelled?: boolean };
}

export interface NetlogSummary {
  eventCount: number;
  failedEventCount: number;
  indexedEventCount: number;
  requestCount: number;
  dnsLookups: number;
  dnsFailures: number;
  socketCount: number;
  tlsHandshakes: number;
  tlsFailures: number;
  browser: NetlogField[];
  extensions: NetlogField[];
  dns: NetlogSummarySource[];
  connections: NetlogSummarySource[];
  requests: Record<string, unknown>;
  requestEvidenceLimited: boolean;
  requestEvidencePaged: boolean;
  originalEventsAvailable?: boolean;
}

export interface NetlogEvent {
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
  dependencies: Array<{ sourceId: NetlogSourceId; sourceType: string }>;
  failed: boolean;
  requestsLimited: boolean;
  rawAvailable: boolean;
}

export interface NetlogEventPage {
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
}

export interface NetlogFinding {
  title: string;
  detail: string;
  records: number[];
}

export interface NetlogRequestContext {
  outcome: NetlogFinding | null;
  timings: NetlogFinding[];
  connections: NetlogFinding[];
  certificates: NetlogFinding[];
  hop: number;
  observations: NetlogRequestEvidence;
}

export interface NetlogNavigation {
  originalRequestId?: string;
  sourceId?: NetlogSourceId;
  records?: number[];
}
