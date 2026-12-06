import assert from "node:assert/strict";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";

const output = await build({
  entryPoints: [fileURLToPath(new URL("../src/timings.ts", import.meta.url))],
  bundle: true,
  platform: "node",
  format: "esm",
  write: false,
});
const { timingView } = await import(
  "data:text/javascript;base64," + Buffer.from(output.outputFiles[0].text).toString("base64")
);
const detail = (points) => ({
  requests: [],
  responses: [],
  id: "timing-test",
  performance: {
    points: Object.entries(points).map(([milestone, offsetMicros]) => ({
      milestone,
      offsetMicros,
      unixMillis: 1800000000000 + offsetMicros / 1000,
    })),
    transports: [],
    work: [],
  },
});

test("wait begins after both connection assignment and body consumption; views share names and values", () => {
  const view = timingView(
    detail({
      "request-headers": 0,
      "route-begin": 0,
      "route-done": 0,
      "upstream-begin": 500,
      "upstream-connected": 10000,
      "upstream-request-consumed": 15000,
      "response-headers": 80000,
      "upstream-response-done": 100000,
      "client-response-begin": 81000,
      "client-response-queued": 101000,
      "exchange-done": 102000,
    }),
  );
  assert.equal(view.phases.find((row) => row.id === "wait").value, "65 ms");
  assert.equal(view.phases.find((row) => row.id === "route").value, "0 ms");
  for (const row of [...view.waterfall, ...view.minor]) {
    const phase = view.phases.find((phase) => phase.id === row.id);
    assert.equal(row.label, phase.label);
    assert.equal(row.value, phase.value);
    assert.ok(view.report.includes(phase.label + ": " + phase.value));
  }
  assert.match(view.phases.find((row) => row.id === "total").note, /local proxy completion/);
  assert.match(view.phases.find((row) => row.id === "forward").note, /delivery may finish later/);
});

test("early responses and missing observations stay unavailable, with original imported names", () => {
  const data = detail({
    "request-headers": 0,
    "upstream-connected": 10000,
    "upstream-request-consumed": 20000,
    "response-headers": 5000,
  });
  data.savedEvidence = { "HAR wait": "4.5", ClientBeginRequest: "00:00:00.000" };
  const view = timingView(data);
  assert.equal(view.phases.find((row) => row.id === "wait").value, "Unavailable");
  assert.equal(view.phases.find((row) => row.id === "total").value, "Unavailable");
  assert.equal(
    view.waterfall.some((row) => row.id === "wait"),
    false,
  );
  assert.equal(view.saved[0].label, "HAR wait");
  assert.match(view.report, /ClientBeginRequest: 00:00:00.000/);
});

test("NetLog connections show the recorded facts without inventing a proxy or sample time", () => {
  const data = detail({});
  data.savedEvidence = { "NetLog source": "7" };
  data.performance.transports = [
    {
      leg: "upstream",
      connectionId: "12",
      peer: "192.0.2.1:443",
      tlsVersion: "TLS 1.3",
      outcome: "unavailable",
      sampledOffsetMicros: 0,
    },
  ];
  const view = timingView(data);
  const [browser] = view.transports;
  assert.equal(browser.title, "Browser connection");
  assert.equal(browser.summary, "Outcome not recorded · Source 12");
  assert.deepEqual(
    browser.fields.map(({ label, value }) => [label, value]),
    [
      ["Remote address", "192.0.2.1:443"],
      ["TLS version", "TLS 1.3"],
    ],
  );
});

test("SAZ connections distinguish recorded reuse from an absent PipeInfo value", () => {
  const data = detail({});
  data.sazPipeReuse = { upstream: false };
  data.performance.transports = [
    { leg: "client", connectionId: "1", shared: false, outcome: "unavailable" },
    { leg: "upstream", connectionId: "2", shared: false, outcome: "connected" },
  ];
  const [client, upstream] = timingView(data).transports;
  assert.equal(client.summary, "Reuse not recorded · unavailable · 1");
  assert.equal(upstream.summary, "Connection not reused · connected · 2");
});

test("timing reports distinguish an asterisk request from an origin-root request", () => {
  const data = detail({});
  data.requests = [
    { method: "OPTIONS", target: "https://timing.example.test/", requestTarget: "*" },
  ];
  assert.equal(
    timingView(data).report.split("\r\n")[0],
    "OPTIONS * · https://timing.example.test/ → No response",
  );
});

test("CONNECT destination evidence distinguishes opaque, failed, and decrypting exchanges", () => {
  const data = detail({});
  data.requests = [{ method: "CONNECT" }];
  const upstream = {
    leg: "upstream",
    connectionId: "upstream",
    tunnelDestination: "tunnel.example.test:443",
    shared: false,
    outcome: "connected",
  };
  const destinationNote = () =>
    timingView(data)
      .transports.find((row) => row.id === "upstream:upstream")
      .fields.find((field) => field.label === "CONNECT destination").note;
  data.performance.transports = [upstream];
  assert.match(destinationNote(), /^Opaque TCP tunnel/);
  upstream.outcome = "dns-failed";
  assert.equal(destinationNote(), "Recorded CONNECT authority for this connection.");
  upstream.outcome = "connected";
  data.performance.transports.push({
    leg: "client",
    connectionId: "client",
    shared: false,
    outcome: "unavailable",
    tls: { details: { "Fiddler CONNECT tunnel": "Decrypting" } },
  });
  assert.equal(destinationNote(), "Recorded CONNECT authority for this connection.");
  data.sazBlindConnect = true;
  assert.match(destinationNote(), /^Opaque TCP tunnel/);
});
