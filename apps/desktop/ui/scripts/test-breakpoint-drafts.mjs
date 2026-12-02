import assert from "node:assert/strict";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";

const output = await build({
  stdin: {
    contents: `
      export * from "./paused-exchange/address.ts";
      export * from "./paused-exchange/draft.ts";
      export * from "./paused-body-editor/body-draft.ts";
      export * from "./breakpoint-rules/rule-model.ts";
      export * from "./breakpoint-rules/traffic-draft.ts";
    `,
    resolveDir: fileURLToPath(new URL("../src/", import.meta.url)),
  },
  bundle: true,
  platform: "node",
  format: "esm",
  write: false,
});
const {
  breakpointAddress,
  newPausedMessage,
  editedAction,
  messageChanges,
  localResponseAction,
  newBreakpointBody,
  bodyDraftInMode,
  breakpointBodyBytes,
  breakpointBodyChanged,
  changeBreakpointBodyMode,
  breakpointFromTrafficRow,
  fieldIssue,
  initialRuleDraft,
} = await import(
  "data:text/javascript;base64," + Buffer.from(output.outputFiles[0].text).toString("base64")
);

const correlation = {
  controllerId: "controller-a",
  decisionId: 3,
  exchangeId: "ab3",
  phase: "request-message",
};
const bytes = (text) => Array.from(new TextEncoder().encode(text));
const header = (name, value) => ({ name, value: typeof value === "string" ? bytes(value) : value });
const paused = {
  ...correlation,
  method: "GET",
  scheme: "https",
  host: "api.example.test",
  port: 443,
  pathAndQuery: "/checkout?a=%2f&a&b=",
  status: null,
  caller: "client.exe",
  expiresAtUnixMs: Date.now() + 120_000,
  matchedRules: [],
  requestHead: {
    method: "GET",
    scheme: "https",
    authority: "api.example.test",
    path_and_query: "/checkout?a=%2f&a&b=",
    headers: [
      header("x-repeat", "original"),
      header(
        "X-Repeat",
        Array.from({ length: 20 }, (_, index) => 0x80 + index),
      ),
      header("x-empty", ""),
      header("content-length", "3"),
    ],
  },
  responseHead: null,
  bodyHex: "61 0d 0a",
  contentType: "text/plain",
  bodySize: 3,
  bodyEncodings: [],
  wireBodySize: 3,
  hookId: "desktop-breakpoint",
};

test("the paused full URL retains explicit HTTPS ports and IPv6 authority", () => {
  assert.deepEqual(breakpointAddress({ ...paused, authority: "api.example.test:443" }), {
    label: "GET api.example.test/checkout?a=%2f&a&b=",
    url: "https://api.example.test:443/checkout?a=%2f&a&b=",
    destination: "https://api.example.test:443",
  });
  assert.deepEqual(breakpointAddress({ ...paused, host: "::1", authority: "[::1]:443" }), {
    label: "GET [::1]/checkout?a=%2f&a&b=",
    url: "https://[::1]:443/checkout?a=%2f&a&b=",
    destination: "https://[::1]:443",
  });
  assert.equal(breakpointAddress(paused).url, "https://api.example.test/checkout?a=%2f&a&b=");
});

test("GraphQL operation requires a request message and can qualify a paired next match", () => {
  const rule = { ...initialRuleDraft(), capture: "message" };
  const issue = (selection) => fieldIssue("graphql-operation", { ...rule, ...selection });
  assert.equal(issue({ direction: "request", mode: "every" }), "");
  assert.equal(issue({ direction: "both", mode: "next" }), "");
  assert.match(issue({ direction: "both", mode: "every" }), /with Next match/u);
  assert.match(issue({ direction: "response" }), /Choose Request/u);
  assert.match(issue({ capture: "head" }), /Choose Headers and body/u);
});

test("the Traffic shortcut marks an unrecorded original request method unavailable", () => {
  const rule = breakpointFromTrafficRow(
    { clientMethod: null, method: "—", host: "example.test", url: "https://example.test/unknown" },
    false,
  );
  assert.deepEqual(rule.filter.conditions, [
    { field: "traffic-unavailable", op: "is", value: "The request method is unavailable" },
    { field: "url", op: "is", value: "https://example.test/unknown" },
  ]);
});

test("the Traffic shortcut distinguishes recorded opaque tunnels from inspectable requests", () => {
  const row = {
    clientMethod: "CONNECT",
    method: "CONNECT",
    host: "example.test",
    url: "https://example.test:443/",
    caller: { kind: "local-process", processName: "test-browser.exe" },
  };
  const tunnel = { ...row, opaqueConnect: true };
  const [unavailable] = breakpointFromTrafficRow(tunnel, false).filter.conditions;
  assert.equal(unavailable.field, "traffic-unavailable");
  assert.match(unavailable.value, /CONNECT tunnel bypassed HTTP inspection/u);
  assert.deepEqual(breakpointFromTrafficRow(row, false).filter.conditions, [
    { field: "method", op: "is", value: "CONNECT" },
    { field: "url", op: "is", value: row.url },
  ]);
  assert.deepEqual(breakpointFromTrafficRow(tunnel, true).filter.groups[0].conditions, [
    { field: "executable", op: "is", value: "test-browser.exe" },
  ]);
});

test("Traffic shortcuts shorten generated names without shortening condition values", () => {
  const host = `${"a".repeat(63)}.${"b".repeat(63)}.${"c".repeat(63)}.${"d".repeat(50)}`;
  const processName = `${"🧪".repeat(60)}.exe`;
  const row = {
    method: "GET",
    host,
    url: `https://${host}/checkout`,
    caller: { kind: "local-process", processName },
  };
  const requestRule = breakpointFromTrafficRow(row, false);
  const appRule = breakpointFromTrafficRow(row, true);
  for (const { name } of [requestRule, appRule]) {
    assert.ok(bytes(name).length <= 200);
    assert.ok(name.endsWith("…"));
  }
  assert.equal(requestRule.filter.conditions[1].value, row.url);
  assert.equal(appRule.filter.groups[0].conditions[0].value, processName);
});

test("commits a combined request and one-shot response pause while retaining ordered opaque fields", () => {
  const message = newPausedMessage(correlation, paused);
  const { draft } = message;
  const headers = {
    ...draft.headers,
    mode: "text",
    value: draft.headers.value.replace("original", "changed"),
  };
  const updated = {
    ...draft,
    headers,
    body: { ...draft.body, text: "Z\n" },
    pauseResponse: true,
  };
  assert.deepEqual(messageChanges(updated, draft), ["headers", "body"]);
  assert.deepEqual(editedAction({ ...message, draft: updated }, 1024), {
    action: "replace-request-message-and-pause-response",
    head: {
      ...paused.requestHead,
      headers: [header("x-repeat", "changed"), ...paused.requestHead.headers.slice(1)],
    },
    body: [0x5a, 0x0d, 0x0a],
  });
  assert.deepEqual(editedAction({ ...message, draft: { ...draft, pauseResponse: true } }, 1024), {
    action: "continue-and-pause-response",
  });
});

test("switching body and header representations retains original bytes and clean state", () => {
  const { draft, original } = newPausedMessage(correlation, paused);
  const hex = bodyDraftInMode(breakpointBodyBytes(draft.body), "hex", draft.body.encoding);
  const displayed = { ...hex, text: "61\n0D0A " };
  assert.equal(breakpointBodyChanged(displayed, original.body), false);
  assert.deepEqual(
    messageChanges(
      { ...draft, headers: { ...draft.headers, mode: "text" }, body: displayed },
      original,
    ),
    [],
  );
  const binary = newBreakpointBody([0, 255, 16], "application/octet-stream");
  assert.equal(binary.mode, "hex");
  assert.deepEqual(breakpointBodyBytes(binary), [0, 255, 16]);
  const mixed = newBreakpointBody(bytes("a\r\nb\nc"), "text/plain");
  assert.equal(mixed.mode, "hex");
});

test("edited body text uses the authored Content-Type charset", () => {
  const message = newPausedMessage(correlation, paused);
  const { draft } = message;
  const contentType = "text/plain; charset=utf-16le";
  const contentTypeHeader = `Content-Type: ${contentType}`;
  const headers = {
    ...draft.headers,
    mode: "text",
    value: draft.headers.value + "\n" + contentTypeHeader,
  };
  const headerOnly = editedAction({ ...message, draft: { ...draft, headers } }, 1024);
  assert.equal(headerOnly.action, "replace-request-message");
  assert.equal(Object.hasOwn(headerOnly, "body"), false);
  const untouched = changeBreakpointBodyMode(draft.body, "hex", contentType);
  assert.deepEqual(breakpointBodyBytes(untouched), [0x61, 0x0d, 0x0a]);

  const body = { ...draft.body, text: "é\n" };
  const combined = editedAction({ ...message, draft: { ...draft, headers, body } }, 1024);
  assert.deepEqual(combined.body, [0xe9, 0, 0x0d, 0, 0x0a, 0]);
  const hex = changeBreakpointBodyMode(body, "hex", contentType);
  assert.deepEqual(breakpointBodyBytes(hex), combined.body);
  assert.equal(changeBreakpointBodyMode(hex, "text", contentType).text, body.text);

  const local = {
    ...draft.local,
    headers: { ...draft.local.headers, mode: "text", value: contentTypeHeader },
    body: { ...draft.local.body, text: "é" },
  };
  assert.deepEqual(localResponseAction(local, paused.method, 1024).body, [0xe9, 0]);
  const unsupported = {
    ...local,
    headers: { ...local.headers, value: contentTypeHeader.replace("utf-16le", "windows-1252") },
  };
  assert.throws(
    () => localResponseAction(unsupported, paused.method, 1024),
    /unsupported text encoding/,
  );
  const rawBody = newBreakpointBody([0xe9], "application/octet-stream");
  assert.deepEqual(
    localResponseAction({ ...unsupported, body: rawBody }, paused.method, 1024).body,
    [0xe9],
  );
});

test("body editing reads charset parameters outside quoted Content-Type values", () => {
  const implicitUtf8 = 'text/plain; name="draft;charset=windows-1252;.txt"';
  const utf8Draft = newBreakpointBody(bytes("é"), implicitUtf8);
  assert.equal(utf8Draft.mode, "text");
  assert.equal(utf8Draft.text, "é");
  assert.deepEqual(breakpointBodyBytes({ ...utf8Draft, text: "ø" }, implicitUtf8), bytes("ø"));

  const explicitUtf16 = String.raw`text/plain; name="draft\";charset=utf-8;.txt"; CHARSET = "UTF-\16LE"`;
  const utf16Draft = newBreakpointBody([0xe9, 0], explicitUtf16);
  assert.equal(utf16Draft.mode, "text");
  assert.equal(utf16Draft.text, "é");
  assert.deepEqual(breakpointBodyBytes({ ...utf16Draft, text: "ø" }, explicitUtf16), [0xf8, 0]);
});

test("a charset change after leaving Hex uses the authored encoding to detect a body edit", () => {
  const contentType = "text/plain; charset=utf-8";
  const message = newPausedMessage(correlation, {
    ...paused,
    bodyHex: "61 62",
    requestHead: {
      ...paused.requestHead,
      headers: [...paused.requestHead.headers, header("content-type", contentType)],
    },
    contentType,
  });
  const hex = changeBreakpointBodyMode(message.draft.body, "hex", contentType);
  const text = changeBreakpointBodyMode(
    { ...hex, text: "7a 00" },
    "text",
    "text/plain; charset=utf-16le",
  );
  const draft = { ...message.draft, body: { ...text, text: "扡" } };
  assert.deepEqual(messageChanges(draft, message.original), ["body"]);
  assert.deepEqual(editedAction({ ...message, draft }, 1024), {
    action: "replace-request-message",
    body: [0xe6, 0x89, 0xa1],
  });
});

test("switching from edited Hex detects the BOM in the current bytes", () => {
  const utf8 = "text/plain; charset=utf-8";
  const original = newBreakpointBody([0xef, 0xbb, 0xbf, 0x61], utf8);
  const hex = changeBreakpointBodyMode(original, "hex", utf8);
  const withoutBom = changeBreakpointBodyMode({ ...hex, text: "61" }, "text", utf8);
  assert.equal(withoutBom.text, "a");
  assert.deepEqual(breakpointBodyBytes({ ...withoutBom, text: "b" }, utf8), [0x62]);

  const plain = "text/plain";
  const withNewBom = changeBreakpointBodyMode({ ...hex, text: "fe ff 00 61" }, "text", plain);
  assert.equal(withNewBom.text, "a");
  assert.deepEqual(
    breakpointBodyBytes({ ...withNewBom, text: "b" }, plain),
    [0xfe, 0xff, 0x00, 0x62],
  );
});

test("generic Unicode charsets use a BOM and retain the detected byte order", () => {
  const utf16 = "text/plain; charset=utf-16";
  const utf32 = 'text/plain; charset="UTF-32"';
  const original16 = newBreakpointBody([0xfe, 0xff, 0, 0x61], utf16);
  const original32 = newBreakpointBody([0, 0, 0xfe, 0xff, 0, 0, 0, 0x61], utf32);
  assert.deepEqual(breakpointBodyBytes({ ...original16, text: "b" }, utf16), [0xfe, 0xff, 0, 0x62]);
  assert.deepEqual(
    breakpointBodyBytes({ ...original32, text: "b" }, utf32),
    [0, 0, 0xfe, 0xff, 0, 0, 0, 0x62],
  );
  assert.deepEqual(
    breakpointBodyBytes({ ...original16, text: "b" }, "text/plain; charset=utf-16le"),
    [0x62, 0],
  );
  const newBody = newBreakpointBody([], "text/plain");
  assert.deepEqual(breakpointBodyBytes({ ...newBody, text: "b" }, utf16), [0xff, 0xfe, 0x62, 0]);
});

test("header-only pauses retain original managed framing", () => {
  const headOnly = { ...correlation, phase: "request-head" };
  const message = newPausedMessage(headOnly, {
    ...paused,
    ...headOnly,
    bodyHex: null,
  });
  const { draft } = message;
  assert.equal(draft.headers.rows.at(-1).locked, true);
  const modified = {
    ...draft.headers,
    mode: "text",
    value: draft.headers.value.replace("length: 3", "length: 4"),
  };
  assert.throws(
    () => editedAction({ ...message, draft: { ...draft, headers: modified } }, 1024),
    /Content-Length/,
  );
  const valid = {
    ...draft.headers,
    mode: "text",
    value: draft.headers.value.replace("original", "edited"),
  };
  assert.deepEqual(editedAction({ ...message, draft: { ...draft, headers: valid } }, 1024), {
    action: "replace-request-head",
    head: {
      ...paused.requestHead,
      headers: [header("x-repeat", "edited"), ...paused.requestHead.headers.slice(1)],
    },
  });
});

test("both editable request phases preserve the original Host and other header bytes", () => {
  for (const phase of ["request-head", "request-message"]) {
    const headers = [
      ...paused.requestHead.headers.slice(0, 1),
      header("hOsT", "api.example.test"),
      ...paused.requestHead.headers.slice(1),
    ];
    const message = newPausedMessage(
      { ...correlation, phase },
      { ...paused, phase, requestHead: { ...paused.requestHead, headers } },
    );
    const { draft } = message;
    assert.equal(draft.headers.rows[1].locked, true);
    assert.equal(draft.headers.rows[0].locked, undefined);

    for (const value of [
      draft.headers.value.replace("api.example.test", "different.test"),
      draft.headers.value.replace("hOsT: api.example.test\n", ""),
      draft.headers.value + "\nHost: api.example.test",
    ]) {
      const edited = { ...draft, headers: { ...draft.headers, mode: "text", value } };
      assert.throws(
        () => editedAction({ ...message, draft: edited }, 1024),
        /Keep the original Host/,
      );
    }

    const edited = {
      ...draft,
      headers: {
        ...draft.headers,
        value: draft.headers.value.replace("original", "changed"),
        mode: "text",
      },
    };
    assert.deepEqual(editedAction({ ...message, draft: edited }, 1024), {
      action: phase === "request-head" ? "replace-request-head" : "replace-request-message",
      head: {
        ...paused.requestHead,
        headers: [header("x-repeat", "changed"), ...headers.slice(1)],
      },
    });
  }

  const message = newPausedMessage(correlation, paused);
  const { draft } = message;
  const edited = {
    ...draft,
    headers: {
      ...draft.headers,
      mode: "text",
      value: draft.headers.value + "\nHost: api.example.test",
    },
  };
  assert.throws(() => editedAction({ ...message, draft: edited }, 1024), /Remove the Host header/);
});

test("response header edits preserve an unchanged WebSocket status", () => {
  const headOnly = { ...correlation, phase: "response-head" };
  const upgrade = header("Upgrade", "websocket");
  const message = newPausedMessage(headOnly, {
    ...paused,
    ...headOnly,
    requestHead: null,
    responseHead: { status: 101, headers: [upgrade] },
    bodyHex: null,
  });
  const { draft } = message;
  const headers = {
    ...draft.headers,
    mode: "text",
    value: draft.headers.value + "\nX-Reviewed: yes",
  };
  assert.deepEqual(editedAction({ ...message, draft: { ...draft, headers } }, 1024), {
    action: "replace-response-head",
    head: { status: 101, headers: [upgrade, header("X-Reviewed", "yes")] },
  });
  assert.throws(
    () => editedAction({ ...message, draft: { ...draft, status: "103" } }, 1024),
    /response status from 200 through 599/,
  );
});

test("invalid managed framing, paths and local response bodies remain correctable", () => {
  const message = newPausedMessage(correlation, paused);
  const { draft } = message;
  const changedFraming = {
    ...draft.headers,
    mode: "text",
    value: draft.headers.value.replace("length: 3", "length: 4"),
  };
  assert.throws(
    () => editedAction({ ...message, draft: { ...draft, headers: changedFraming } }, 1024),
    /Content-Length/,
  );
  assert.throws(
    () => editedAction({ ...message, draft: { ...draft, path: "https://elsewhere.test/" } }, 1024),
    /HTTP path/,
  );
  assert.throws(
    () =>
      localResponseAction({ ...draft.local, status: "204", body: draft.body }, paused.method, 1024),
    /requires an empty body/,
  );
  assert.throws(
    () => localResponseAction({ ...draft.local, body: draft.body }, paused.method, 2),
    /breakpoint limit/,
  );
  assert.deepEqual(localResponseAction(draft.local, paused.method, 1024), {
    action: "respond-locally",
    head: { status: 200, headers: [header("Content-Type", "text/plain; charset=utf-8")] },
    body: [],
  });
});

test("edited request methods and targets match the proxy's request-line checks", () => {
  const message = newPausedMessage(correlation, paused);
  const send = (method, path) =>
    editedAction({ ...message, draft: { ...message.draft, method, path } }, 1024);
  assert.throws(() => send("GET", "*"), /Use \* only with the OPTIONS method/);
  assert.throws(() => send("connect", "/"), /cannot become a CONNECT tunnel/);
  assert.deepEqual(send("OPTIONS", "*"), {
    action: "replace-request-message",
    head: { ...paused.requestHead, method: "OPTIONS", path_and_query: "*" },
  });
});

test("local HEAD and 205 responses forbid body bytes while retaining representation headers", () => {
  const { draft } = newPausedMessage(correlation, paused);
  const local = {
    ...draft.local,
    headers: {
      ...draft.local.headers,
      mode: "text",
      value: 'Content-Type: text/plain\nETag: "test"',
    },
  };
  const responseHeaders = [header("Content-Type", "text/plain"), header("ETag", '"test"')];
  assert.throws(
    () => localResponseAction({ ...local, body: draft.body }, "HEAD", 1024),
    /Clear the local response body for this HEAD request/,
  );
  assert.deepEqual(localResponseAction(local, "HEAD", 1024), {
    action: "respond-locally",
    head: { status: 200, headers: responseHeaders },
    body: [],
  });
  assert.throws(
    () => localResponseAction({ ...local, status: "205", body: draft.body }, "GET", 1024),
    /Status 205 requires an empty body/,
  );
  assert.deepEqual(localResponseAction({ ...local, status: "205" }, "GET", 1024), {
    action: "respond-locally",
    head: { status: 205, headers: responseHeaders },
    body: [],
  });
});

test("a HEAD response header edit retains the length of its representation", () => {
  const response = { ...correlation, phase: "response-head" };
  const initialLength = header("Content-Length", "12");
  const message = newPausedMessage(response, {
    ...paused,
    ...response,
    method: "HEAD",
    requestHead: null,
    responseHead: { status: 200, headers: [initialLength] },
    bodyHex: null,
  });
  const { draft } = message;
  const headers = {
    ...draft.headers,
    mode: "text",
    value: draft.headers.value + "\nContent-Type: text/plain",
  };
  assert.deepEqual(editedAction({ ...message, draft: { ...draft, headers } }, 1024), {
    action: "replace-response-head",
    head: { status: 200, headers: [initialLength, header("Content-Type", "text/plain")] },
  });
});

test("a complete response edited to status 205 needs an empty body", () => {
  const response = { ...correlation, phase: "response-message" };
  const message = newPausedMessage(response, {
    ...paused,
    ...response,
    requestHead: null,
    responseHead: { status: 200, headers: [header("Content-Length", "3")] },
  });
  const draft = { ...message.draft, status: "205" };
  assert.throws(
    () => editedAction({ ...message, draft }, 1024),
    /Status 205 requires an empty body/,
  );
  assert.deepEqual(
    editedAction({ ...message, draft: { ...draft, body: { ...draft.body, text: "" } } }, 1024),
    {
      action: "replace-response-message",
      head: { status: 205, headers: [header("Content-Length", "3")] },
      body: [],
    },
  );
});
