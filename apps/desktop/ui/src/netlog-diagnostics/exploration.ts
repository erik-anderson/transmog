import { ms } from "./presentation.js";
type Data = Record<string, unknown>;
const object = (v: unknown): Data =>
  v && typeof v === "object" && !Array.isArray(v) ? (v as Data) : {};
const numeric = (value: unknown): number | null => {
  if (
    typeof value !== "number" &&
    !(typeof value === "string" && /^-?\d+(?:\.\d+)?$/u.test(value))
  ) {
    return null;
  }
  const n = Number(value);
  return Number.isFinite(n) && Math.abs(n) <= Number.MAX_SAFE_INTEGER ? n : null;
};
const text = (v: unknown) => (typeof v === "string" || typeof v === "number" ? String(v) : "");

function searchTokens(input: string) {
  return input.match(/-?"(?:[^"\\]|\\.)*"|\S+/gu) ?? [];
}

export function withoutSourceSort(input: string) {
  return searchTokens(input)
    .filter((token) => !/^-?sort:\S+/iu.test(token))
    .join(" ");
}

export function parseSearch(input: string) {
  const sourceTypes: string[] = [],
    sourceIds: string[] = [],
    words: string[] = [],
    exclude: string[] = [];
  let failuresOnly = false,
    active = false,
    sourceSort = "",
    sortError = "";
  for (const token of searchTokens(input)) {
    const negative = token.startsWith("-") && token.length > 1;
    const value = negative ? token.slice(1) : token;
    const quoted = value.startsWith('"') && value.endsWith('"');
    const word = value.replace(/^"|"$/gu, "").replace(/\\(["\\])/gu, "$1");
    if (!word.trim()) {
      continue;
    }
    const [key = "", ...rest] = value.toLowerCase().split(":");
    const arg = rest.join(":");
    if (key === "sort" && arg) {
      if (["duration", "start", "records", "desc", "type", "active", "id"].includes(arg)) {
        const descending = ["duration", "records", "active"].includes(arg);
        sourceSort = (descending !== negative ? "-" : "") + arg;
      } else {
        sortError = "Sort sources by id, type, desc, active, duration, start or records.";
      }
    } else if (negative) {
      // Preserve literal exclusions for the native filter parser. In
      // particular, -"is:error" searches the text of the record.
      exclude.push(quoted ? '"' + word + '"' : word);
    } else if (key === "is" && arg === "error") {
      failuresOnly = true;
    } else if (key === "is" && arg === "active") {
      active = true;
    } else if ((key === "id" || key === "type") && arg.split(",").every(Boolean)) {
      (key === "id" ? sourceIds : sourceTypes).push(...value.slice(key.length + 1).split(","));
    } else {
      words.push(word);
    }
  }
  return {
    sourceTypes,
    sourceIds,
    failuresOnly,
    active,
    search: words.shift() ?? "",
    terms: words,
    exclude,
    sourceSort,
    sortError,
  };
}

export function clockOffset(constants: unknown) {
  const offset = numeric(object(constants).timeTickOffset);
  return offset && offset > 0 && offset < 8.64e15 ? offset : null;
}

export function wallClock(
  offset?: number | null,
  tick?: number | null,
  utc = false,
  timeOnly = false,
) {
  if (
    offset == null ||
    tick == null ||
    !Number.isFinite(tick) ||
    Math.abs(tick + offset) > 8.64e15
  ) {
    return "";
  }
  const instant = new Date(offset + tick);
  const zone = utc ? 0 : -instant.getTimezoneOffset();
  const pad = (n: number) => String(n).padStart(2, "0");
  const local = new Date(instant.getTime() + zone * 60000);
  const time =
    pad(local.getUTCHours()) +
    ":" +
    pad(local.getUTCMinutes()) +
    ":" +
    pad(local.getUTCSeconds()) +
    "." +
    String(local.getUTCMilliseconds()).padStart(3, "0");
  if (timeOnly) {
    return time;
  }
  const suffix = utc
    ? " UTC"
    : " UTC" +
      (zone < 0 ? "−" : "+") +
      pad(Math.floor(Math.abs(zone) / 60)) +
      ":" +
      pad(Math.abs(zone) % 60);
  return (
    local.getUTCFullYear() +
    "-" +
    pad(local.getUTCMonth() + 1) +
    "-" +
    pad(local.getUTCDate()) +
    " " +
    time +
    suffix
  );
}

function endpoint(item: unknown): string {
  const e = object(item);
  const address = text(e.endpoint_address ?? e.address ?? e.ip ?? item);
  const port = numeric(e.endpoint_port ?? e.port);
  if (!address || !port) {
    return address;
  }
  return (address.includes(":") ? "[" + address + "]" : address) + ":" + port;
}

// HostCache stores Chromium's DnsQueryType enum, not the DNS wire type.
const queryTypes = new Map([
  [0, "Any"],
  [1, "A"],
  [2, "AAAA"],
  [3, "TXT"],
  [4, "PTR"],
  [5, "SRV"],
  [7, "HTTPS"],
]);
const addressFamilies = new Map([
  ["0", "Any"],
  ["1", "IPv4"],
  ["2", "IPv6"],
  ["IPV4", "IPv4"],
  ["IPV6", "IPv6"],
  ["UNSPECIFIED", "Any"],
]);

export function resolverCache(
  input: unknown,
  constants: unknown,
  last: number | null,
  offset = clockOffset(constants),
) {
  const cache = object(object(object(input).hostResolverInfo).cache);
  if (!Object.keys(cache).length) {
    return null;
  }
  const changes = numeric(cache.network_changes);
  const capacity = numeric(cache.capacity);
  // Older net-internals exports recorded the actual save date in epoch ms.
  // Cache expirations and capture bounds use monotonic ticks.
  const exported = numeric(object(object(constants).clientInfo).numericDate);
  const exportTick =
    exported != null && exported > 0 && exported <= 8.64e15 && offset != null
      ? exported - offset
      : null;
  const atExport = exportTick != null && exportTick >= 0 && (last == null || exportTick >= last);
  const reference = atExport ? exportTick : last;
  const names = object(object(constants).netError);
  const families = object(object(constants).addressFamily);
  const entries = Array.isArray(cache.entries) ? cache.entries : [];
  const rows = entries.map((raw, index) => {
    const entry = object(raw);
    const expires = numeric(entry.expiration);
    const generation = numeric(entry.network_changes);
    const stale = generation != null && changes != null && generation < changes;
    const expired = expires != null && reference != null && expires <= reference;
    const state = stale
      ? "Network changed"
      : expired
        ? "Expired"
        : reference != null && expires != null && generation != null && generation === changes
          ? "Active"
          : "Unknown";
    const code = numeric(entry.error ?? entry.net_error);
    const error =
      code == null || code === 0
        ? ""
        : (Object.keys(names).find((k) => numeric(names[k]) === code) ??
          (code === -105 ? "ERR_NAME_NOT_RESOLVED" : "Error"));
    const answers = [
      entry.addresses,
      entry.ip_endpoints,
      entry.text_records,
      entry.hostname_results,
    ]
      .flatMap((items) => (Array.isArray(items) ? items.map(endpoint) : [text(items)]))
      .filter(Boolean);
    const query = numeric(entry.dns_query_type);
    const type =
      query == null ? text(entry.dns_query_type) : (queryTypes.get(query) ?? String(query));
    const family =
      Object.keys(families)
        .find(
          (k) =>
            numeric(families[k]) != null && numeric(families[k]) === numeric(entry.address_family),
        )
        ?.replace(/^ADDRESS_FAMILY_/u, "") ?? text(entry.address_family);
    return {
      index,
      searchable: !!text(entry.hostname),
      host: text(entry.hostname),
      query:
        [type, addressFamilies.get(family) ?? family, entry.secure === true ? "Secure" : ""]
          .filter(Boolean)
          .join(" · ") || "—",
      result: error ? error + " (" + code + ")" : [...new Set(answers)].join(", ") || "—",
      failed: !!error,
      ttl: (numeric(entry.ttl) ?? -1) < 0 ? "—" : text(entry.ttl),
      expiryTick: expires,
      expires: wallClock(offset, expires) || (expires == null ? "—" : expires + " ms (ticks)"),
      changes: generation ?? "—",
      key: text(entry.network_anonymization_key ?? entry.network_isolation_key) || "—",
      state,
      stale: stale || expired,
    };
  });
  const active = rows.filter((r) => r.state === "Active").length;
  const expired = rows.filter((r) => r.stale).length;
  const unknown = rows.length - active - expired;
  return {
    rows,
    reference: atExport
      ? "At export"
      : last != null
        ? "Expiry estimated at the last recorded event"
        : "",
    summary: [
      rows.length + " entries",
      capacity == null ? "" : "Capacity " + capacity,
      changes == null ? "" : "Network changes " + changes,
      rows.length ? active + " active" : "",
      rows.length ? expired + " expired or stale" : "",
      unknown ? unknown + " unknown" : "",
    ]
      .filter(Boolean)
      .join(" · "),
  };
}

export interface Interval {
  requestOutcome?: string;
  startMs?: number;
  endMs?: number;
  earlierOnly?: boolean;
  untimedOnly?: boolean;
  label: string;
}
export function timeBins(
  activity: Array<{ label: string; bars: Array<{ tick: number; count: number }> }>,
  first: number | null,
  offset: number | null,
  utc = false,
) {
  const ticks = activity[0]?.bars ?? [];
  const base = first ?? ticks[0]?.tick ?? 0;
  return ticks.map(({ tick }, index) => {
    const from = Math.max(tick, base);
    const label = "+" + ms(from - base);
    const clock = wallClock(offset, from, utc);
    const counts = activity.map(
      (row) => row.label + " " + (row.bars[index]?.count ?? 0).toLocaleString(),
    );
    return {
      index,
      tick,
      from,
      label,
      clock,
      description: [label, clock, ...counts].filter(Boolean).join(" · "),
      selected: false,
      marked: false,
      tabIndex: index === 0 ? 0 : -1,
    };
  });
}
