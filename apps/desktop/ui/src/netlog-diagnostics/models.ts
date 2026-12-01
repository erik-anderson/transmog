export interface NetlogField {
  label: string;
  value: string;
}

export interface NetlogSummarySource {
  sourceId: number;
  sourceType: string;
  eventIndex: number;
  fields: NetlogField[];
  originalRequestIds: string[];
}

export interface NetlogRequestEvidence {
  hop: number;
  cookies: Array<{ eventIndex: number; operation: string; reasons: string[] }>;
  redirects: Array<{ eventIndex: number; kind: string; status?: number; reason?: string }>;
  earlyHints: Array<{ eventIndex: number; status: number; headerNames: string[] }>;
}

export interface NetlogSummary {
  eventCount: number;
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
  originalEventsAvailable?: boolean;
}

export interface NetlogEvent {
  index: number;
  eventType: string;
  sourceType: string;
  sourceId?: number;
  sourceOriginalId?: string;
  sourceScope?: string;
  originalRecordIndex?: number;
  timestampMs?: number;
  phase: string;
  category: string;
  fields: NetlogField[];
  requests: Array<{ id: string; originalId: string }>;
  dependencies: Array<{ sourceId: number; sourceType: string }>;
  failed: boolean;
  requestsLimited: boolean;
  rawAvailable: boolean;
}

export interface NetlogEventPage {
  total: number;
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
