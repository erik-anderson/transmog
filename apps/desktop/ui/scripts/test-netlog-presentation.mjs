import assert from "node:assert/strict";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";

const output = await build({
  stdin: {
    contents: [
      'export * from "./netlog-diagnostics/exploration.ts"',
      'export * from "./netlog-diagnostics/presentation.ts"',
      'export * from "./traffic-workspace/capture-details.ts"',
    ].join("\n"),
    resolveDir: fileURLToPath(new URL("../src/", import.meta.url)),
  },
  bundle: true,
  platform: "node",
  format: "esm",
  write: false,
});
const {
  wallClock,
  eventTiming,
  captureDetails,
  sourceLabel,
  sourceView,
  recordLine,
  activitySeries,
  parseSearch,
  withoutSourceSort,
  snapshots,
} = await import(
  "data:text/javascript;base64," + Buffer.from(output.outputFiles[0].text).toString("base64")
);

test("NetLog clock uses the offset once and follows local DST and date boundaries", () => {
  const previous = process.env.TZ;
  try {
    process.env.TZ = "America/Los_Angeles";
    const before = Date.parse("2026-03-08T09:59:59.999Z");
    assert.equal(wallClock(before, 0), "2026-03-08 01:59:59.999 UTC−08:00");
    assert.equal(wallClock(before, 1), "2026-03-08 03:00:00.000 UTC−07:00");
    assert.equal(wallClock(before, 1, true), "2026-03-08 10:00:00.000 UTC");
    process.env.TZ = "Asia/Kathmandu";
    assert.equal(
      wallClock(Date.parse("2026-12-31T18:15:00Z"), 0),
      "2027-01-01 00:00:00.000 UTC+05:45",
    );
    assert.equal(wallClock(null, 72000000), "");
  } finally {
    if (previous == null) delete process.env.TZ;
    else process.env.TZ = previous;
  }
});

test("Capture duration is independent of browser uptime, bin rounding and omitted constants", () => {
  for (const tick of [0, 72000000]) {
    const details = captureDetails({
      id: "real",
      name: "capture",
      notes: [],
      contextTruncated: true,
      context: {
        netlog: {
          timeTickOffset: 1767225600000,
          captureStartMs: tick,
          captureEndMs: tick + 3176,
          intervalMs: 128,
          activity: { [tick]: [0, 0, 0, 0, 0, 0, 1], [tick + 3072]: [0, 0, 0, 0, 0, 0, 1] },
          eventCount: 2,
        },
      },
    });
    assert.match(details.summary, /3\.176 s$/u);
    assert.equal(details.netlog.bins[0].label, "+0 ms");
    assert.equal(details.netlog.clockOffset, 1767225600000);
    assert.equal(details.netlog.failureTotalKnown, false);
  }
  assert.equal(eventTiming({ offsetMs: -12.125 }), "-12.125 ms");
  assert.equal(sourceLabel([]), "");
  assert.equal(sourceLabel([{ label: "Remote address", value: "127.0.0.1:443" }]), "127.0.0.1:443");
});

test("Source creation is independent of the observed interval and capture clock", () => {
  const info = {
    createdMs: 0,
    startMs: 2755,
    endMs: 2800,
    count: 2,
    hosts: [],
    related: [],
    hops: [],
  };
  const event = {
    fields: [],
    timestampMs: 2755,
    offsetMs: 2748,
    sourceType: "SOCKET",
    sourceId: 1,
    sourceInfo: info,
  };
  assert.equal(recordLine(event, info).time, "2.755 s");
  assert.equal(recordLine(event).time, "+2.748 s");
  assert.equal(sourceView(event, 7).start, "-7 ms");
  assert.equal(sourceView(event, 7).elapsed, "45 ms");
  assert.equal(recordLine(event, { ...info, createdMs: null }).time, "0 ms");
});

test("DNS snapshots isolate contexts and use a valid export date on the tick clock", () => {
  const context = (changes) => ({
    hostResolverInfo: {
      cache: {
        capacity: changes * 10,
        network_changes: changes,
        entries: [{ hostname: "same.example", expiration: "200", network_changes: 1 }],
      },
    },
    proxySettings: { effective: { single_proxy: "proxy" + changes + ".example" } },
  });
  const offset = 1767225600000;
  const read = (polledData, numericDate, tickOffset = offset) =>
    captureDetails({
      id: "netlog",
      name: "netlog",
      notes: [],
      context: {
        polledData,
        constants: { clientInfo: { numericDate }, timeTickOffset: tickOffset },
        netlog: { eventCount: 1, captureEndMs: 100 },
      },
    }).netlog;
  const sparse = read([null, {}, context(1)], offset + 250);
  assert.equal(sparse.multipleContexts, true);
  assert.deepEqual(
    sparse.contexts.map((c) => c.number),
    [3],
  );
  assert.equal(read(context(1), offset + 250).multipleContexts, false);
  const { contexts } = read([null, context(1), {}, context(2)], offset + 250);
  assert.deepEqual(
    contexts.map((c) => c.number),
    [2, 4],
  );
  assert.deepEqual(
    contexts.map((c) => c.cache.rows[0].state),
    ["Expired", "Network changed"],
  );
  assert.match(contexts[0].cache.summary, /Capacity 10/u);
  assert.match(contexts[1].cache.summary, /Capacity 20/u);
  assert.match(contexts[1].sections[0].rows[0].detail, /proxy2.example/u);
  assert.equal(read(context(1), offset + 250).contexts[0].cache.reference, "At export");
  for (const time of [undefined, offset + 50, 0, "invalid"]) {
    const cache = read(context(1), time).contexts[0].cache;
    assert.equal(cache.rows[0].state, "Active");
    assert.match(cache.reference, /last recorded event/u);
  }
  assert.equal(read(context(1), offset + 250, null).contexts[0].cache.rows[0].state, "Active");
  assert.deepEqual(read([], undefined).contexts, []);
});

test("source search identifies redirect steps and accepts Viewer duration order", () => {
  const filters = parseSearch("type:URL_REQUEST sort:duration /api/checkout");
  assert.equal(filters.sourceSort, "-duration");
  assert.deepEqual(filters.sourceTypes, ["URL_REQUEST"]);
  assert.equal(filters.search, "/api/checkout");
  assert.equal(parseSearch("-sort:duration").sourceSort, "duration");
  assert.match(parseSearch("sort:mystery").sortError, /Sort sources/);
  const info = {
    hosts: ["example.test"],
    count: 4,
    related: [],
    hops: [
      { originalId: "262:1", destination: "GET /redirect", status: 302, resultKind: "redirect" },
      {
        originalId: "262:2",
        destination: "GET /api/checkout",
        status: 200,
        resultKind: "completed",
      },
    ],
  };
  const event = { fields: [], sourceId: "262", sourceType: "URL_REQUEST", sourceInfo: info };
  assert.equal(sourceView(event, 0).destination, "GET /redirect → GET /api/checkout");
  const row = sourceView(event, 0, ["262:2"]);
  assert.equal(row.destination, "GET /api/checkout");
  assert.equal(row.matchedStep, "262:2");
  assert.equal(row.result, "HTTP 200");
  assert.equal(row.hops[1].matched, true);
  assert.equal(
    sourceView(event, 0, ["262:1", "262:2"]).destination,
    "GET /redirect → GET /api/checkout",
  );
  const completed = sourceView(event, 0, ["262:1", "262:2"], "completed");
  assert.equal(completed.matchedStep, "262:2");
  assert.equal(completed.result, "HTTP 200");
  info.hops.unshift({
    originalId: "262:0",
    destination: "GET /landing",
    status: 301,
    resultKind: "redirect",
  });
  const redirect = sourceView(event, 0, ["262:1"], "redirect");
  assert.equal(redirect.matchedStep, "262:1");
  assert.equal(redirect.result, "HTTP 302");
  assert.equal(sourceView(event, 0, [], "redirect").result, "HTTP 301 → HTTP 302");
  info.hops = [{ originalId: "262:1", destination: "GET /api/checkout", resultKind: "cached" }];
  info.failure = "Failed attempt";
  assert.equal(sourceView(event, 0).result, "Cached");
  assert.equal(sourceView(event, 0).failed, false);
});

test("request counts stay separate from diagnostic events and zoom retains empty series", () => {
  const details = captureDetails({
    id: "sample",
    name: "test",
    notes: [],
    context: {
      netlog: {
        eventCount: 9,
        requestCount: 3,
        requestSourceCount: 3,
        outcomes: { cached: 1, completed: 1, httpError: 1 },
        failedEventCount: 6,
        diagnosticGroups: { "ERROR (-3)": 2, "DNS (-1)": 4 },
      },
    },
  });
  assert.deepEqual(
    details.netlog.outcomes.map((row) => row.label),
    ["1 HTTP error response", "1 cache hit", "1 completed response"],
  );
  assert.equal(details.netlog.diagnosticGroups[0].count, 4);
  const original = activitySeries({ 0: [1, 1, 1, 1, 1, 1, 1] }, 1, 0);
  const zoom = activitySeries({ 0: [0, 0, 0, 0, 0, 0, 1] }, 1, 0, original);
  assert.deepEqual(
    zoom.map((row) => row.label),
    original.map((row) => row.label),
  );
  assert.equal(zoom[0].total, "0");
});

test("Compound searches preserve quoted phrases, source IDs, direction and exclusions", () => {
  assert.deepEqual(
    parseSearch('type:URL_REQUEST id:0xf "GET /a b" cookie -WARN_ -"a phrase" is:active sort:desc'),
    {
      sourceTypes: ["URL_REQUEST"],
      sourceIds: ["0xf"],
      search: "GET /a b",
      terms: ["cookie"],
      exclude: ["WARN_", '"a phrase"'],
      active: true,
      failuresOnly: false,
      sourceSort: "desc",
      sortError: "",
    },
  );
  assert.deepEqual(parseSearch('-"" -"is:error" -"two \\"words\\""').exclude, [
    '"is:error"',
    '"two "words""',
  ]);
  assert.equal(
    withoutSourceSort('sort:duration "GET sort:id /a" -sort:start cookie'),
    '"GET sort:id /a" cookie',
  );
  assert.equal(parseSearch("sort:active").sourceSort, "-active");
  assert.equal(parseSearch("-sort:type").sourceSort, "-type");
});

test("Export snapshots show session state and counts without reporting URLs", () => {
  const sections = snapshots(
    {
      spdySessionInfo: [
        {
          source_id: 42,
          host_port_pair: "site.example:443",
          aliases: ["cdn.example"],
          received_settings: { MAX_CONCURRENT_STREAMS: 100 },
          send_window_size: 65535,
        },
      ],
      altSvcMappings: [{ server: "site.example", alternative_service: ["h3 alt.example:443"] }],
      httpCacheInfo: { stats: { entries: "29", private: "https://sensitive.example/" } },
      reportingInfo: { reports: [{ url: "https://sensitive.example/" }], clients: [] },
    },
    false,
  );
  const session = sections.find((section) => section.title === "HTTP/2").rows[0];
  assert.equal(session.sourceId, 42);
  assert.match(session.detail, /cdn\.example.*MAX_CONCURRENT_STREAMS 100.*65535/u);
  const all = JSON.stringify(sections);
  assert.match(all, /h3 alt\.example/u);
  assert.match(all, /29/u);
  assert.match(all, /1 report/u);
  assert.doesNotMatch(all, /sensitive/u);
});

test("Open sockets use peak concurrency while cache transfers are summed", () => {
  const rows = activitySeries(
    { 0: [0, 0, 0, 0, 0, 0, 1, 30, 90, 2], 1: [0, 0, 0, 0, 0, 0, 1, 60, 90, 3] },
    1,
  );
  assert.equal(rows.find((r) => r.label === "Open sockets (peak)").total, "3");
  assert.equal(rows.find((r) => r.label === "Cache bytes read").total, "90");
  assert.equal(rows.find((r) => r.label === "Cache bytes written").total, "180");
});
