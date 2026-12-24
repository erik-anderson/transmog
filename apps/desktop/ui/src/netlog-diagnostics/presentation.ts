import type { NetlogEvent, NetlogField, SnapshotSection, SourceInfo } from "./models.js";

export function hostLabel(fields: NetlogField[]): string {
  return fields
    .filter((f) => f.label === "Host" || f.label === "Related host" || f.label === "Source host")
    .map((f) => f.value)
    .join(", ");
}

function addressLabel(fields: NetlogField[]): string {
  const peer =
    fields.find((f) => f.label === "Remote address") ??
    fields.find((f) => f.label === "Attempt address");
  if (peer) {
    return peer.value;
  }
  // Candidate lists can be long. Keep the alternatives visible without
  // presenting the first one as a confirmed peer.
  const addresses = fields.filter((f) => f.label === "Address");
  const shown = addresses
    .slice(0, 2)
    .map((f) => f.value)
    .join(", ");
  return addresses.length > 2 ? shown + " +" + (addresses.length - 2) : shown;
}

export function sourceLabel(fields: NetlogField[]): string {
  return hostLabel(fields) || addressLabel(fields);
}

export function sourceResult(fields: NetlogField[], failed = false, outcome?: string): string {
  // Older summaries also label OK and IO_PENDING as network errors.
  const error = fields.find(
    (f) => f.label === "Network error" && !/^(?:0|-1|.* \((?:0|-1)\))$/u.test(f.value),
  );
  if (error) {
    return error.value;
  }
  const failure = fields.find((f) => f.label === "Failure");
  if (failure) {
    return failure.value;
  }
  const rcode = fields.find((f) => f.label === "DNS response code" && f.value !== "0");
  if (rcode) {
    return rcode.value === "3" ? "NXDOMAIN" : "DNS response " + rcode.value;
  }
  const os = fields.find((f) => f.label === "OS error" && f.value !== "0");
  if (os) {
    return "OS error " + os.value;
  }
  if (failed) {
    return "Failed";
  }
  if (outcome) {
    return outcome;
  }
  // Older saved summaries only contain the projected fields.
  const results = fields.filter(
    (field) => field.label === "Network result" || field.label === "Network error",
  );
  if (
    results.some((field) => /^(?:-1|.* \(-1\))$/u.test(field.value)) &&
    !results.some((field) => /^(?:0|.* \(0\))$/u.test(field.value))
  ) {
    return "Pending";
  }
  if (fields.some((f) => f.label === "Remote address")) {
    return "Connected";
  }
  return "";
}

export function ms(value?: number | null): string {
  if (value == null) {
    return "";
  }
  const magnitude = Math.abs(value);
  const unit =
    magnitude >= 86400000
      ? 86400000
      : magnitude >= 3600000
        ? 3600000
        : magnitude >= 60000
          ? 60000
          : magnitude >= 1000
            ? 1000
            : 1;
  return (
    Number((value / unit).toFixed(3)) +
    { 1: " ms", 1000: " s", 60000: " min", 3600000: " h", 86400000: " d" }[unit]
  );
}
const signed = (v: number) => (v < 0 ? "" : "+") + ms(v);

export function sourceIcon(type: string) {
  if (/DNS|RESOLVER/u.test(type)) {
    return "dns";
  }
  if (/TLS|SSL|CERT/u.test(type)) {
    return "tls";
  }
  if (/SOCKET|CONNECT|QUIC|SESSION/u.test(type)) {
    return "socket";
  }
  if (/REQUEST|TRANSACTION/u.test(type)) {
    return "request";
  }
  return "other";
}

export function eventTiming(event: NetlogEvent): string {
  return [
    event.offsetMs == null ? "" : signed(event.offsetMs),
    event.durationMs == null ? "" : "Duration " + ms(event.durationMs),
  ]
    .filter(Boolean)
    .join(" · ");
}

// Tracing exports can reuse a displayed ID across processes or scopes.
export function sourceDisplayId(event: NetlogEvent): string {
  const id = event.sourceOriginalId ?? event.sourceId;
  return [id, event.sourceScope ? "(" + event.sourceScope + ")" : ""]
    .filter((part) => part != null && part !== "")
    .join(" ");
}

export function sourceIdentity(event: NetlogEvent): string {
  return [event.sourceType, sourceDisplayId(event)].filter(Boolean).join(" ");
}

// This synopsis only uses fields projected for display. Raw parameters may
// contain credentials and remain behind the existing explicit disclosure.
export function recordLine(event: NetlogEvent, source?: SourceInfo | null) {
  const lookup = (label: string) => event.fields.find((field) => field.label === label)?.value;
  const recordedHost = hostLabel(event.fields);
  const host = source?.hosts.length === 1 && source.hosts[0] === recordedHost ? "" : recordedHost;
  const status = lookup("HTTP status");
  const address = addressLabel(event.fields);
  const error = event.failed ? sourceResult(event.fields, true) : "";
  const facts = [
    lookup("Method"),
    host,
    address,
    status ? "HTTP " + status : "",
    lookup("ALPN"),
    lookup("Bytes") != null ? lookup("Bytes") + " B" : "",
    lookup("Cookie operation"),
    lookup("Cookie decision"),
    ...event.fields
      .filter((f) => f.label === "Cookie exclusion" || f.label === "Cookie warning")
      .map((f) => f.value),
    ...(event.dependencies ?? []).map(
      (d) => "→ " + d.sourceType + " " + (d.sourceDisplayId ?? d.sourceId),
    ),
    error,
  ]
    .filter(Boolean)
    .join(" · ");
  const phase = event.phase === "PHASE_BEGIN" ? "Start" : event.phase === "PHASE_END" ? "End" : "";
  const start = source?.createdMs ?? source?.startMs;
  const time = !source
    ? event.offsetMs == null
      ? "—"
      : signed(event.offsetMs)
    : start != null && event.timestampMs != null
      ? ms(event.timestampMs - start)
      : "—";
  const duration = event.durationMs == null ? "" : "Took " + ms(event.durationMs);
  const name = recordNames.get(event.eventType) ?? event.eventType;
  return {
    time,
    phase,
    name,
    facts,
    duration,
    icon: sourceIcon(event.sourceType),
    source: source ? "" : sourceIdentity(event),
  };
}

const recordNames = new Map([
  ["SOCKET_ALIVE", "Socket lifetime"],
  ["TCP_CONNECT", "TCP connection"],
  ["TCP_CONNECT_ATTEMPT", "TCP attempt"],
  ["SSL_CONNECT", "TLS handshake"],
  ["DNS_TRANSACTION", "DNS transaction"],
  ["DNS_TRANSACTION_RESPONSE", "DNS response"],
  ["HOST_RESOLVER_MANAGER_REQUEST", "Name lookup"],
  ["REQUEST_ALIVE", "Request lifetime"],
  ["URL_REQUEST_START_JOB", "Request job"],
  ["URL_REQUEST_REDIRECTED", "Redirect"],
  ["HTTP_TRANSACTION_READ_RESPONSE_HEADERS", "Response headers"],
  ["SOCKET_POOL_BOUND_TO_SOCKET", "Bound to socket"],
]);

function hopResult(hop: SourceInfo["hops"][number], failure?: string | null) {
  switch (hop.resultKind) {
    case "cached":
      return "Cached";
    case "cancelled":
      return "Cancelled";
    case "incomplete":
      return "Incomplete";
    case "failed":
      return failure || "Network failure";
    case "unknown":
      return "Response unavailable";
    default:
      return hop.status ? "HTTP " + hop.status : hop.resultKind === "redirect" ? "Redirect" : "";
  }
}

export function sourceView(
  event: NetlogEvent,
  captureStartMs: number | null,
  matchingRequestIds = event.sourceInfo?.matchingRequestIds ?? [],
  outcome?: string,
) {
  const info = event.sourceInfo;
  const steps = info?.hops ?? [];
  const eligible = outcome ? steps.filter((hop) => hop.resultKind === outcome) : steps;
  const matchedSteps = eligible.filter((hop) => matchingRequestIds.includes(hop.originalId));
  // An event name or an original field can match without matching a request.
  const highlighted = matchedSteps.length ? matchedSteps : outcome ? eligible : [];
  const hops = steps.map((hop) => ({
    ...hop,
    matched: highlighted.includes(hop),
    result: hopResult(hop, info?.failure),
  }));
  const matches = hops.filter((hop) => hop.matched);
  const visible = matches.length ? matches : hops;
  const display = visible.length > 2 ? [visible[0]!, visible[visible.length - 1]!] : visible;
  const separator = visible.length > 2 ? " → … → " : " → ";
  const destination = display
    .map((hop) => hop.destination)
    .filter(Boolean)
    .join(separator);
  const response = display
    .map((hop) => hop.result)
    .filter(Boolean)
    .join(separator);
  const name =
    info?.hosts.join(", ") ||
    (event.fields.some((f) => f.label === "Related host")
      ? sourceLabel(event.fields)
      : info?.address) ||
    sourceLabel(event.fields);
  const result = info
    ? [info.failure, info.outcome].filter(Boolean).join(" · ")
    : sourceResult(event.fields, event.failed);
  const start = info?.createdMs ?? info?.startMs;
  // A filtered source can be represented by an untimed event.
  const origin =
    captureStartMs ??
    (event.timestampMs != null && event.offsetMs != null
      ? event.timestampMs - event.offsetMs
      : null);
  return {
    id: event.sourceId,
    key: event.index,
    checked: false,
    icon: sourceIcon(event.sourceType),
    label: sourceIdentity(event),
    name,
    destination,
    matchingRequestIds,
    matchedStep: matches.length === 1 && hops.length > 1 ? matches[0]!.originalId : "",
    hops,
    result: response || result,
    elapsed: info?.startMs != null && info.endMs != null ? ms(info.endMs - info.startMs) : "",
    recordCount: info
      ? info.count.toLocaleString() + (info.count === 1 ? " record" : " records")
      : "",
    start: start != null && origin != null ? signed(start - origin) : "",
    info,
    failed: display.some((hop) => hop.resultKind)
      ? display.some((hop) => hop.resultKind === "failed" || hop.resultKind === "httpError")
      : !!info?.failure || event.failed,
    viaLabel: info?.viaDisplayId ?? info?.via,
    related:
      info?.related.map((peer) => ({
        ...peer,
        icon: sourceIcon(peer.sourceType),
        displayId: peer.sourceDisplayId ?? peer.sourceId,
        description: [peer.host, peer.address, peer.outcome].filter(Boolean).join(" · "),
        time: peer.startMs == null ? "" : " " + signed(peer.startMs),
      })) ?? [],
  };
}

type Dict = Record<string, unknown>;
function record(input: unknown): Dict {
  return input && typeof input === "object" && !Array.isArray(input) ? (input as Dict) : {};
}
function array(input: unknown): Dict[] {
  return Array.isArray(input) ? input.map(record) : [];
}
function value(input: unknown): string {
  if (typeof input === "string" || typeof input === "number" || typeof input === "boolean") {
    return String(input);
  }
  if (Array.isArray(input)) {
    return input
      .map((item) => value(record(item).address ?? record(item).ip ?? item))
      .filter(Boolean)
      .join(", ");
  }
  return "";
}
function httpSettings(input: unknown) {
  return Object.entries(record(input))
    .flatMap(([key, n]) =>
      /^[A-Z0-9_]+$/u.test(key) && (typeof n === "number" || typeof n === "boolean")
        ? [key + " " + n]
        : [],
    )
    .join(", ");
}
function facts(entry: Dict, fields: Record<string, string>): string {
  return Object.entries(fields)
    .flatMap(([key, label]) => {
      const v = key.endsWith("_settings")
        ? httpSettings(entry[key]) || value(entry[key])
        : value(entry[key]);
      return v ? [label + " " + v] : [];
    })
    .join(" · ");
}

// These are point-in-time browser snapshots. Never infer an event, request,
// or original source association by matching a cached IP or a hostname.
export function snapshots(input: unknown, truncated: boolean): SnapshotSection[] {
  const data = record(input),
    sections: SnapshotSection[] = [];
  const add = (tab: string, title: string, rows: SnapshotSection["rows"]) => {
    if (rows.length) {
      sections.push({ tab, title, rows });
    }
  };
  const resolver = record(data.hostResolverInfo);
  add(
    "DNS",
    "Resolver configuration",
    Object.entries(record(resolver.dns_config)).flatMap(([key, item]) =>
      value(item) ? [{ name: key.replaceAll("_", " "), detail: value(item) }] : [],
    ),
  );
  const pools = array(data.socketPoolInfo);
  const poolFields = {
    active_socket_count: "Active",
    handed_out_socket_count: "In use",
    idle_socket_count: "Idle",
    connecting_socket_count: "Connecting",
    pending_request_count: "Pending",
    is_stalled: "Stalled",
    max_socket_count: "Limit",
  };
  const poolRows = (pool: Dict) =>
    Object.entries(record(pool.groups)).map(([name, group]) => {
      const g = record(group);
      return {
        name,
        detail: [
          facts(g, poolFields),
          Array.isArray(g.idle_sockets) ? "Idle " + g.idle_sockets.length : "",
          Array.isArray(g.connect_jobs) ? "Connect jobs " + g.connect_jobs.length : "",
        ]
          .filter(Boolean)
          .join(" · "),
      };
    });
  add(
    "Connections",
    "Socket pools",
    pools.flatMap((pool) => [
      { name: value(pool.name) || "Pool", detail: facts(pool, poolFields) },
      ...poolRows(pool),
    ]),
  );
  const stream = record(data.httpStreamPoolInfo);
  if (Object.keys(stream).length) {
    add("Connections", "Stream pool", [
      {
        name: "Sockets",
        detail:
          facts(stream, {
            ...poolFields,
            total_idle_stream_count: "Idle",
            total_connecting_stream_count: "Connecting",
            total_handed_out_stream_count: "In use",
          }) || "No counts recorded",
      },
      ...poolRows(stream),
    ]);
  }
  const quic = record(data.quicInfo);
  for (const [title, sessions, settings] of [
    ["HTTP/2", array(data.spdySessionInfo), record(data.spdyStatus)],
    ["QUIC", array(quic.sessions), quic],
  ] as const) {
    const status = facts(settings, {
      enable_http2: "Enabled",
      alpn_protos: "ALPN",
      quic_enabled: "Enabled",
      supported_versions: "Versions",
      connection_options: "Options",
      max_packet_length: "Max packet length",
      idle_connection_timeout_seconds: "Idle timeout (s)",
    });
    add("Connections", title, [
      ...(status ? [{ name: "Configuration", detail: status }] : []),
      ...sessions.map((s) => {
        const id = s.source_id ?? s.net_log_source_id;
        return {
          name: value(s.host_port_pair ?? s.host ?? s.aliases ?? s.origin) || "Session",
          detail: facts(s, {
            aliases: "Aliases",
            sent_settings: "Sent settings",
            received_settings: "Received settings",
            send_window_size: "Send window",
            recv_window_size: "Receive window",
            session_send_window_size: "Session send window",
            session_recv_window_size: "Session receive window",
            initial_send_window_size: "Initial send window",
            initial_recv_window_size: "Initial receive window",
            unacked_recv_window_bytes: "Unacknowledged bytes",
            frames_received: "Frames received",
            proxy: "Proxy",
            negotiated_protocol: "Protocol",
            version: "Version",
            active_streams: "Active streams",
            num_active_streams: "Active streams",
            streams_initiated_count: "Initiated",
            max_concurrent_streams: "Max streams",
            peer_address: "Peer",
            error: "Error",
          }),
          ...(typeof id === "number" && Number.isSafeInteger(id) && id >= 0
            ? { sourceId: id }
            : {}),
        };
      }),
    ]);
  }
  // Only project selected fields. Reporting endpoints and cached URLs can
  // contain credentials, paths and private request parameters.
  add(
    "Connections",
    "Alternative services",
    array(data.altSvcMappings ?? data.alternativeServiceInfo).map((entry) => {
      const mappings =
        entry.alternative_service ?? entry.alternative_services ?? entry.alternatives;
      const alternatives = array(mappings);
      return {
        name: value(entry.server ?? entry.origin ?? entry.host) || "Origin",
        detail:
          [
            value(mappings),
            ...alternatives.map((s) =>
              facts(s, { protocol: "Protocol", host: "Host", port: "Port", expiration: "Expires" }),
            ),
            facts(entry, { protocol: "Protocol", port: "Port", broken: "Broken" }),
          ]
            .filter(Boolean)
            .join(" · ") || "Recorded mapping",
      };
    }),
  );
  const cache = record(data.httpCacheInfo);
  const stats = record(cache.stats ?? cache);
  add(
    "Browser",
    "HTTP cache",
    Object.entries(stats).flatMap(([key, item]) =>
      typeof item === "number" ||
      (typeof item === "string" && /^[0-9 .]+(?:[KMGT]?B)?$/iu.test(item))
        ? [{ name: key.replaceAll("_", " "), detail: String(item) }]
        : [],
    ),
  );
  const reporting = record(data.reportingInfo);
  const networkErrors = record(reporting.networkErrorLogging ?? data.networkErrorLoggingInfo);
  add(
    "Browser",
    "Reporting",
    Object.keys(reporting).length || Object.keys(networkErrors).length
      ? [
          {
            name: "State at export",
            detail:
              [
                Array.isArray(networkErrors.policies)
                  ? networkErrors.policies.length + " error logging policies"
                  : "",
                facts(reporting, {
                  reportingEnabled: "Enabled",
                  networkErrorLoggingEnabled: "Network error logging",
                }),
                ...["reports", "clients", "networkErrorLoggingPolicies"].flatMap((key) =>
                  Array.isArray(reporting[key])
                    ? [
                        String(reporting[key].length) +
                          " " +
                          (key === "networkErrorLoggingPolicies"
                            ? "error logging policies"
                            : reporting[key].length === 1
                              ? key.slice(0, -1)
                              : key),
                      ]
                    : [],
                ),
              ]
                .filter(Boolean)
                .join(" · ") || "Recorded",
          },
        ]
      : [],
  );
  const proxy = record(data.proxySettings);
  add(
    "Browser",
    "Proxy settings",
    ["effective", "original"].flatMap((key) => {
      const config = record(proxy[key]);
      if (!Object.keys(config).length) {
        return [];
      }
      const settings = facts(config, {
        auto_detect: "Auto-detect",
        pac_mandatory: "PAC required",
        reverse_bypass: "Reverse bypass",
      });
      const endpoints = ["single_proxy", "proxy_per_scheme", "fallback_proxies", "pac_url"].flatMap(
        (field) => {
          const item = config[field];
          const entries =
            typeof item === "object" && !Array.isArray(item)
              ? Object.entries(record(item))
              : [["", item] as const];
          return entries.flatMap(([scheme, entry]) => {
            const addresses = value(entry);
            if (!addresses) {
              return [];
            }
            if (field === "pac_url") {
              try {
                const url = new URL(addresses);
                return [url.hostname ? "PAC host " + url.hostname : "PAC configured"];
              } catch {
                return ["PAC configured"];
              }
            }
            if (/[@?#]/u.test(addresses)) {
              return ["Proxy configured"];
            }
            return [
              (scheme || (field === "fallback_proxies" ? "Fallback" : "Proxy")) + " " + addresses,
            ];
          });
        },
      );
      return [
        {
          name: key === "effective" ? "Effective" : "Original",
          detail:
            [settings, ...endpoints].filter(Boolean).join(" · ") ||
            "See original capture information",
        },
      ];
    }),
  );
  if (truncated && !input) {
    add("Browser", "Browser state", [
      {
        name: "Snapshot unavailable in preview",
        detail: "Open Original capture information to check the full metadata.",
      },
    ]);
  }
  return sections;
}

export function activitySeries(
  raw: unknown,
  interval: number,
  origin?: number | null,
  retain: { label: string }[] = [],
) {
  const bins = record(raw);
  const times = Object.keys(bins)
    .map(Number)
    .filter(Number.isSafeInteger)
    .sort((a, b) => a - b);
  const first = times[0],
    last = times.at(-1);
  if (!interval || first == null || last == null) {
    return [];
  }
  const length = Math.min(48, 1 + Math.floor((last - first) / interval));
  return [
    "Request starts",
    "Resolver starts",
    "Connection attempts",
    "Bytes received",
    "Bytes sent",
    "Failure events",
    "Timed events",
    "Cache bytes read",
    "Cache bytes written",
    "Open sockets (peak)",
  ]
    .map((label, index) => {
      const points = Array.from({ length }, (_, i) => {
        const tick = first + i * interval;
        const values = bins[String(tick)];
        const n: unknown = Array.isArray(values) ? values[index] : null;
        return { tick, n: typeof n === "number" && Number.isFinite(n) && n > 0 ? n : 0 };
      });
      const largest = Math.max(1, ...points.map((point) => point.n));
      const total = points.reduce(
        (sum, point) => (index === 9 ? Math.max(sum, point.n) : sum + point.n),
        0,
      );
      return {
        label,
        total: total.toLocaleString(),
        caption:
          label +
          " by recorded time. " +
          points
            .filter((point) => point.n)
            .map(
              (point) =>
                signed(Math.max(0, point.tick - (origin ?? first))) +
                ", " +
                point.n.toLocaleString(),
            )
            .join(". "),
        bars: points.map((point, i) => ({
          tick: point.tick,
          x: (i * 480) / length,
          width: Math.max(1, 480 / length - 1),
          y: 22 - (22 * point.n) / largest,
          height: (22 * point.n) / largest,
          count: point.n,
          description:
            signed(Math.max(0, point.tick - (origin ?? first))) + " · " + point.n.toLocaleString(),
        })),
      };
    })
    .filter((row) => row.total !== "0" || retain.some((series) => series.label === row.label));
}
