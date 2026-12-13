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
      export * from "./message-inspector/paused-source.ts";
      export * from "./breakpoint-draft-review/review.ts";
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
  unavailableBodyNotice,
  localResponseAction,
  newBreakpointBody,
  bodyDraftInMode,
  breakpointBodyBytes,
  breakpointBodyHasBytes,
  breakpointBodyChanged,
  changeBreakpointBodyMode,
  breakpointDraftInspection,
  breakpointJsonBody,
  breakpointSentInspection,
  submittedRequestInspection,
  copyPausedHeaders,
  inspectPausedDraft,
  responseBodyPresentation,
  canSendTestResponseBody,
  reviewBreakpointDraft,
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

test("structured breakpoint edits retain UTF-16 byte order and mixed surrounding line endings", () => {
  const original = '{\r\n  "keep":9007199254740993,\n  "edit":true\r\n}\n';
  const replacement = original.replace("true", "null");
  const utf16 = (text) => [0xff, 0xfe, ...Buffer.from(text, "utf16le")];
  const after = utf16(replacement);
  const contentType = "application/json; charset=utf-16";
  const message = newPausedMessage(correlation, {
    ...paused,
    bodyHex: Buffer.from(utf16(original)).toString("hex"),
    contentType,
    requestHead: { ...paused.requestHead, headers: [header("Content-Type", contentType)] },
  });
  const source = breakpointDraftInspection(message, message.draft);
  assert.equal(source.body.mode, "hex");
  assert.deepEqual(breakpointBodyBytes(breakpointJsonBody(source, replacement, 1024)), after);
  assert.throws(() => breakpointJsonBody(source, replacement, 1), /exceeds the 1-byte/);
});

test("before-send review shows changed values, masks both credentials and leaves wire size unestimated", () => {
  const message = newPausedMessage(correlation, {
    ...paused,
    requestHead: {
      ...paused.requestHead,
      headers: [
        header("Authorization", "private-original"),
        header("x-token", "one"),
        header("X-Token", "two"),
      ],
    },
    bodyEncodings: ["gzip"],
  });
  const draft = {
    ...message.draft,
    method: "POST",
    headers: {
      ...message.draft.headers,
      rows: [
        { name: "Authorization", value: "private-new" },
        { name: "x-token", value: "two" },
        { name: "X-Token", value: "three" },
      ],
    },
    body: { ...message.draft.body, text: "b\n" },
  };
  const options = { local: false, editedForward: true, redactSensitive: true, bodyLimit: 1024 };
  const review = reviewBreakpointDraft(message, draft, options);
  assert.deepEqual(review.rows, [
    { label: "Method", before: "GET", after: "POST" },
    {
      label: "Authorization",
      before: "",
      after: "",
      beforeNote: "[redacted]",
      afterNote: "[redacted]",
    },
    { label: "x-token #1", before: "one", after: "two" },
    { label: "X-Token #2", before: "two", after: "three" },
  ]);
  assert.match(review.body.label, /Decoded body.*3 bytes/);
  assert.equal(review.body.before, "a\r\n");
  assert.equal(review.body.after, "b\r\n");
  assert.match(
    review.effects.join(" "),
    /reapplies Content-Encoding \(gzip\).*encoded length is determined/,
  );
  assert.match(review.effects.join(" "), /may remove validators and digests from the original/);
  assert.doesNotMatch(JSON.stringify(review), /private-/);
  const visible = reviewBreakpointDraft(message, draft, { ...options, redactSensitive: false });
  assert.equal(visible.rows[1].before, "private-original");
  assert.equal(visible.rows[1].after, "private-new");
});

test("before-send review separates authored digest values from forwarded representation metadata", () => {
  const response = { ...correlation, phase: "response-message" };
  const message = newPausedMessage(response, {
    ...paused,
    ...response,
    requestHead: null,
    status: 206,
    responseHead: {
      status: 206,
      headers: [header("Content-Range", "bytes 0-2/10"), header("ETag", '"old"')],
    },
  });
  const { original } = message;
  const draft = {
    ...original,
    headers: {
      ...original.headers,
      rows: [...original.headers.rows, { name: "Content-Digest", value: "sha-256=:YWJj:" }],
    },
    body: { ...original.body, text: "b\n" },
  };
  const review = reviewBreakpointDraft(message, draft, {
    local: false,
    editedForward: true,
    redactSensitive: false,
    bodyLimit: 1024,
  });
  assert.deepEqual(review.rows, [
    { label: "Content-Digest", before: "", after: "sha-256=:YWJj:", beforeNote: "Absent" },
  ]);
  assert.ok(review.effects.includes("The proxy removes Content-Digest from the outgoing message."));
  assert.ok(
    review.effects.includes(
      "The proxy keeps Content-Range only if it can verify the final byte range.",
    ),
  );
  assert.ok(
    review.effects.some((effect) => /removes inherited ETag and Last-Modified/.test(effect)),
  );
  assert.ok(review.effects.every((effect) => !/removes .*Content-Range/.test(effect)));
});

test("local 206 fails validation before the review promises delivery", () => {
  const message = newPausedMessage(correlation, paused);
  const draft = { ...message.draft, local: { ...message.draft.local, status: "206" } };
  const problem = /A local response cannot verify an HTTP 206 byte range/;
  assert.throws(() => localResponseAction(draft.local, paused.method, 1024), problem);
  const review = reviewBreakpointDraft(message, draft, {
    local: true,
    editedForward: false,
    redactSensitive: false,
    bodyLimit: 1024,
  });
  assert.match(review.effects.join(" "), problem);
  assert.doesNotMatch(review.effects.join(" "), /client receives/);
});

test("before-send review shows header changes when a test response keeps the captured body", () => {
  const response = { ...correlation, phase: "response-message" };
  const message = newPausedMessage(response, {
    ...paused,
    ...response,
    requestHead: null,
    status: 200,
    allowTestResponseBody: true,
    bodyEncodings: ["gzip"],
    responseHead: {
      status: 200,
      headers: [
        header("Content-Encoding", "gzip"),
        header("Content-Length", "23"),
        header("ETag", '"old"'),
        header("Last-Modified", "Wed, 21 Oct 2015 07:28:00 GMT"),
      ],
    },
  });
  const draft = { ...message.original, status: "304" };
  assert.equal(editedAction({ ...message, draft }, 1024).action, "send-test-response");
  const review = reviewBreakpointDraft(message, draft, {
    local: false,
    editedForward: true,
    redactSensitive: false,
    bodyLimit: 1024,
  });
  assert.equal(review.body, null);
  assert.match(review.effects.join(" "), /removes Content-Length, Transfer-Encoding, and Trailer/);
  assert.match(review.effects.join(" "), /removes inherited ETag and Last-Modified/);
  assert.doesNotMatch(review.effects.join(" "), /reapplies Content-Encoding/);
});

test("a test response treats only the exact HEAD spelling as HEAD", () => {
  const detail = { ...paused, phase: "response-message", allowTestResponseBody: true };
  assert.equal(canSendTestResponseBody({ ...detail, method: "HEAD" }, "200"), true);
  assert.equal(canSendTestResponseBody({ ...detail, method: "head" }, "200"), false);
  assert.equal(canSendTestResponseBody({ ...detail, method: "head" }, "304"), true);
});

test("a cleared text response can still send a byte order mark", () => {
  const response = { ...correlation, phase: "response-message" };
  const contentType = "text/plain; charset=utf-8";
  const message = newPausedMessage(response, {
    ...paused,
    ...response,
    requestHead: null,
    status: 200,
    allowTestResponseBody: true,
    bodyHex: "efbbbf78",
    bodySize: 4,
    contentType,
    responseHead: { status: 200, headers: [header("Content-Type", contentType)] },
  });
  const body = { ...message.original.body, text: "" };
  const draft = { ...message.original, status: "304", body };
  assert.equal(breakpointBodyHasBytes(body, contentType), true);
  const action = editedAction({ ...message, draft }, 1024);
  assert.equal(action.action, "send-test-response");
  assert.deepEqual(action.body, [0xef, 0xbb, 0xbf]);
});

test("an empty HEAD response at headers cannot be changed to 206", () => {
  const response = { ...correlation, phase: "response-message" };
  const message = newPausedMessage(response, {
    ...paused,
    ...response,
    method: "HEAD",
    requestHead: null,
    status: 200,
    allowTestResponseBody: true,
    emptyResponseAtHeaders: true,
    bodyHex: "",
    bodySize: 0,
    responseHead: { status: 200, headers: [] },
  });
  const draft = { ...message.original, status: "206" };
  assert.throws(
    () => editedAction({ ...message, draft }, 1024),
    /cannot verify an HTTP 206 byte range/,
  );
});

test("review of a HEAD status edit preserves the representation headers", () => {
  const response = { ...correlation, phase: "response-message" };
  const message = newPausedMessage(response, {
    ...paused,
    ...response,
    method: "HEAD",
    requestHead: null,
    status: 200,
    allowTestResponseBody: true,
    emptyResponseAtHeaders: true,
    bodyHex: "",
    bodySize: 0,
    responseHead: {
      status: 200,
      headers: [header("Content-Encoding", "gzip"), header("ETag", '"cached"')],
    },
  });
  const draft = { ...message.original, status: "202" };
  assert.equal(editedAction({ ...message, draft }, 1024).action, "replace-response-message");
  const review = reviewBreakpointDraft(message, draft, {
    local: false,
    editedForward: true,
    redactSensitive: false,
    bodyLimit: 1024,
  });
  assert.doesNotMatch(review.effects.join(" "), /removes (?:Content-Encoding|inherited ETag)/);
});

test("the test response review distinguishes an empty 200 from an originally bodyless 304", () => {
  const response = { ...correlation, phase: "response-message" };
  for (const status of [200, 304]) {
    const message = newPausedMessage(response, {
      ...paused,
      ...response,
      requestHead: null,
      status,
      allowTestResponseBody: true,
      emptyResponseAtHeaders: status === 304,
      bodyHex: "",
      bodySize: 0,
      bodyEncodings: [],
      responseHead: { status, headers: status === 304 ? [header("Content-Encoding", "gzip")] : [] },
    });
    const draft = {
      ...message.original,
      status: "304",
      headers: {
        ...message.original.headers,
        rows: [...message.original.headers.rows, { name: "ETag", value: '"new"' }],
      },
      body: { ...message.original.body, text: "test body" },
    };
    assert.equal(editedAction({ ...message, draft }, 1024).action, "send-test-response");
    const review = reviewBreakpointDraft(message, draft, {
      local: false,
      editedForward: true,
      redactSensitive: false,
      bodyLimit: 1024,
    });
    assert.equal(
      review.effects.some((effect) =>
        /removes Content-Encoding from the outgoing message/.test(effect),
      ),
      status === 304,
    );
    assert.doesNotMatch(review.effects.join(" "), /removes (?:inherited )?ETag/);
  }
});

test("a headers-only draft cannot introduce a 206 status and can keep an existing range", () => {
  const response = { ...correlation, phase: "response-head" };
  const detail = { ...paused, ...response, requestHead: null, bodyHex: null, bodySize: null };
  const message = newPausedMessage(response, {
    ...detail,
    status: 200,
    responseHead: { status: 200, headers: [] },
  });
  const draft = { ...message.draft, status: "206" };
  const options = { local: false, editedForward: true, redactSensitive: false, bodyLimit: 1024 };
  const problem = /A new HTTP 206 response needs a complete response pause/;
  assert.throws(() => editedAction({ ...message, draft }, 1024), problem);
  assert.match(reviewBreakpointDraft(message, draft, options).effects.join(" "), problem);

  const range = header("Content-Range", "bytes 0-2/10");
  const partial = newPausedMessage(response, {
    ...detail,
    status: 206,
    responseHead: { status: 206, headers: [range] },
  });
  const withNote = {
    ...partial.draft,
    headers: {
      ...partial.draft.headers,
      rows: [...partial.draft.headers.rows, { name: "X-Note", value: "edited" }],
    },
  };
  assert.deepEqual(editedAction({ ...partial, draft: withNote }, 1024), {
    action: "replace-response-head",
    head: { status: 206, headers: [range, header("X-Note", "edited")] },
  });
  assert.doesNotMatch(reviewBreakpointDraft(partial, withNote, options).effects.join(" "), problem);

  function checkRangeEdits(headers, accepted, rejected) {
    const message = newPausedMessage(response, {
      ...detail,
      status: 206,
      responseHead: { status: 206, headers },
    });
    const withHeaders = (rows) => ({
      ...message.draft,
      headers: { ...message.draft.headers, rows },
    });
    for (const rows of accepted) {
      assert.equal(
        editedAction({ ...message, draft: withHeaders(rows) }, 1024).action,
        "replace-response-head",
      );
    }
    const rangeError = /A changed byte range needs a complete response pause/;
    for (const rows of rejected) {
      const draft = withHeaders(rows);
      assert.throws(() => editedAction({ ...message, draft }, 1024), rangeError);
      assert.match(reviewBreakpointDraft(message, draft, options).effects.join(" "), rangeError);
    }
  }

  const singlePart = { name: "Content-Range", value: "bytes 0-2/10" };
  const multipart = { name: "Content-Type", value: "Multipart/ByteRanges; boundary=original" };
  checkRangeEdits(
    [range],
    [[{ ...singlePart, name: "content-range" }]],
    [
      [],
      [{ ...singlePart, value: "bytes 3-5/10" }],
      [singlePart, singlePart],
      [singlePart, { name: "Connection", value: "keep-alive, CONTENT-RANGE" }],
      [multipart],
    ],
  );
  checkRangeEdits(
    [header(multipart.name, multipart.value)],
    [
      [
        multipart,
        {
          name: "X-Note",
          value: "edited",
        },
      ],
    ],
    [
      [{ ...multipart, value: "multipart/byteranges; boundary=changed" }],
      [singlePart],
      [multipart, singlePart],
      [multipart, { name: "Connection", value: "content-type" }],
    ],
  );
});

test("before-send review reports duplicate header reordering and changes after long prefixes", () => {
  const prefix = "setting=".repeat(200);
  const message = newPausedMessage(correlation, {
    ...paused,
    requestHead: {
      ...paused.requestHead,
      headers: [
        header("X-Route", "first"),
        header("X-Route", "second"),
        header("X-Other", prefix + "original"),
      ],
    },
  });
  const draft = {
    ...message.draft,
    headers: {
      ...message.draft.headers,
      rows: [
        { name: "X-Route", value: "second" },
        { name: "X-Route", value: "first" },
        { name: "X-Other", value: prefix + "edited" },
      ],
    },
  };
  const review = reviewBreakpointDraft(message, draft, {
    local: false,
    editedForward: true,
    redactSensitive: false,
    bodyLimit: 1024,
  });
  assert.deepEqual(review.rows, [
    { label: "X-Route #1", before: "first", after: "second" },
    { label: "X-Route #2", before: "second", after: "first" },
    {
      label: "X-Other",
      before: "…" + "setting=".repeat(6) + "original",
      after: "…" + "setting=".repeat(6) + "edited",
    },
  ]);
  assert.ok(review.effects.includes("Header order changed."));
});

test("before-send review distinguishes duplicate header positions and masks deleted values", () => {
  const message = newPausedMessage(correlation, {
    ...paused,
    requestHead: {
      ...paused.requestHead,
      headers: [
        header("X-Route", "first"),
        header("X-Route", "keep"),
        header("Cookie", "private-first"),
        header("Cookie", "private-second"),
      ],
    },
  });
  const options = { local: false, editedForward: true, redactSensitive: true, bodyLimit: 1024 };
  const reviewWithRoutes = (values) =>
    reviewBreakpointDraft(
      message,
      {
        ...message.draft,
        headers: {
          ...message.draft.headers,
          rows: [
            ...values.map((value) => ({ name: "X-Route", value })),
            { name: "Cookie", value: "private-first" },
          ],
        },
      },
      options,
    ).rows;
  const removed = {
    label: "Cookie #2",
    before: "",
    after: "",
    beforeNote: "[redacted]",
    afterNote: "Absent",
  };
  assert.deepEqual(reviewWithRoutes(["new", "keep"]), [
    { label: "X-Route #1", before: "first", after: "new" },
    removed,
  ]);
  assert.deepEqual(reviewWithRoutes(["keep", "new"]), [
    { label: "X-Route #1", before: "first", after: "keep" },
    { label: "X-Route #2", before: "keep", after: "new" },
    removed,
  ]);
  assert.deepEqual(reviewWithRoutes(["first", "new", "keep"]), [
    { label: "X-Route #2", before: "keep", after: "new" },
    { label: "X-Route #3", before: "", after: "keep", beforeNote: "Absent" },
    removed,
  ]);
});

test("the review distinguishes actual header text from labels and reports a move during an edit", () => {
  const headers = [
    header("X-Route", "old"),
    header("X-Absent", "Absent"),
    header("X-Empty", ""),
    header("X-Bytes", [0xff]),
    header("X-Retained", "same"),
  ];
  const message = newPausedMessage(correlation, {
    ...paused,
    requestHead: { ...paused.requestHead, headers },
  });
  const draft = {
    ...message.draft,
    headers: {
      ...message.draft.headers,
      rows: [
        { name: "X-Empty", value: "Empty value" },
        { name: "X-Bytes", value: "ff" },
        { name: "X-Retained", value: "same" },
        { name: "X-Route", value: "new" },
      ],
    },
  };
  const review = reviewBreakpointDraft(message, draft, {
    local: false,
    editedForward: true,
    redactSensitive: false,
    bodyLimit: 1024,
  });
  assert.deepEqual(review.rows, [
    { label: "X-Route", before: "old", after: "new" },
    { label: "X-Absent", before: "Absent", after: "", afterNote: "Absent" },
    { label: "X-Empty", before: "", after: "Empty value", beforeNote: "Empty value" },
    { label: "X-Bytes", before: "ff", after: "ff", beforeNote: "Hex bytes" },
  ]);
  assert.ok(review.effects.includes("Header order changed."));
});

test("draft inspection uses edited headers and exact current body bytes", () => {
  const message = newPausedMessage(correlation, paused);
  const text = '{"number":9007199254740993,"item":1,"item":2}';
  const body = { ...newBreakpointBody(bytes("{}"), "application/json"), text };
  const draft = {
    ...message.draft,
    method: "POST",
    path: "/edited",
    headers: {
      ...message.draft.headers,
      rows: [
        { name: "x-repeat", value: "edited" },
        { name: "x-repeat", value: "disabled", enabled: false },
        { name: "x-repeat", value: "", valueHex: "ff 80" },
        { name: "content-type", value: "application/json" },
      ],
    },
    body,
  };
  const source = breakpointDraftInspection(message, draft);
  assert.equal(source.head.method, "POST");
  assert.equal(source.url, "https://api.example.test/edited");
  assert.throws(() => copyPausedHeaders(source.head), /Use Copy value to get its hex bytes/);
  assert.equal(source.head.headers[1].valueBytes, 2);
  assert.equal(source.head.headers[1].fieldBytes, "x-repeat".length + 2 + 4);
  const json = inspectPausedDraft(source, "auto", 262144, source.bodyKey);
  assert.equal(json.source.formatted, true);
  assert.equal(json.source.originalText, text);
  const hex = inspectPausedDraft(source, "bytes", 1, source.bodyKey);
  assert.deepEqual([...hex.bytes], bytes(text));
  const invalid = breakpointDraftInspection(message, {
    ...draft,
    body: { ...body, mode: "hex", text: "f" },
  });
  assert.match(inspectPausedDraft(invalid, "bytes", 262144, invalid.bodyKey).notice, /two digits/);
});

test("bulk header copy keeps HTTP text and the original UTF-8 values in order", () => {
  const message = newPausedMessage(correlation, {
    ...paused,
    requestHead: {
      ...paused.requestHead,
      headers: [
        header("X-Repeat", " é\t "),
        header("x-repeat", ""),
        header("X-UTF8-Control", "\u0085"),
      ],
    },
  });
  const source = breakpointDraftInspection(message, message.draft);
  assert.equal(
    copyPausedHeaders(source.head),
    "X-Repeat:  é\t \r\nx-repeat: \r\nX-UTF8-Control: \u0085",
  );
});

test("a followed request keeps an independent copy of only the submitted payload", () => {
  const message = newPausedMessage(correlation, paused);
  const body = { ...message.draft.body, text: "changed" };
  message.draft = { ...message.draft, body, pauseResponse: true };
  const action = editedAction(message, 1024);
  const submitted = submittedRequestInspection(message, action);
  assert.ok(submitted.body instanceof Uint8Array);
  action.body.fill(0);
  assert.equal(
    inspectPausedDraft(submitted, "original-text", 3, submitted.bodyKey).source.text,
    "cha",
  );
  assert.deepEqual(
    [...inspectPausedDraft(submitted, "bytes", 1, submitted.bodyKey).bytes],
    bytes("changed"),
  );

  message.draft = message.original;
  const original = submittedRequestInspection(message, { action: "continue-and-pause-response" });
  assert.deepEqual([...original.body], bytes("a\r\n"));
  assert.equal(
    submittedRequestInspection(newPausedMessage(correlation, { ...paused, bodyHex: null }), {
      action: "continue-and-pause-response",
    }).body,
    null,
  );
});

test("encoded draft inspection keeps the draft count separate from the original wire length", () => {
  const message = newPausedMessage(correlation, {
    ...paused,
    requestHead: {
      ...paused.requestHead,
      headers: [header("content-encoding", "gzip"), header("content-length", "23")],
    },
    bodyEncodings: ["identity", "gzip"],
    wireBodySize: 23,
  });
  message.draft = {
    ...message.draft,
    body: { ...message.draft.body, text: "rewritten" },
    pauseResponse: true,
  };
  const action = editedAction(message, 1024);
  for (const source of [
    breakpointDraftInspection(message, message.draft),
    submittedRequestInspection(message, action),
  ]) {
    assert.deepEqual(source.contentEncodings, ["gzip"]);
    assert.equal(source.head.headers[1].value, "23");
    const inspection = inspectPausedDraft(source, "bytes", 262144, source.bodyKey);
    assert.equal(inspection.total, 9);
    assert.deepEqual([...inspection.bytes], bytes("rewritten"));
  }
});

test("read-only evidence masks credentials without changing the editable or submitted bytes", () => {
  const names = ["authorization", "cookie", "set-cookie"];
  const secret = header("aUtHoRizATiOn", "Bearer fixture");
  const binary = header("Cookie", [0xff, 0x80]);
  const empty = header("Set-Cookie", "");
  const requestHead = { ...paused.requestHead, headers: [secret, binary, empty] };
  const message = newPausedMessage(correlation, {
    ...paused,
    requestHead,
    draftRedactedHeaderNames: names,
  });
  message.draft = { ...message.draft, method: "POST", pauseResponse: true };
  const action = editedAction(message, 1024);
  assert.deepEqual(action.head.headers, [secret, binary, empty]);

  const visible = newPausedMessage(correlation, { ...paused, requestHead });
  for (const source of [
    breakpointDraftInspection(message, message.original),
    breakpointDraftInspection(message, message.draft),
    submittedRequestInspection(message, action),
    submittedRequestInspection(visible, action, names),
  ]) {
    assert.deepEqual(
      source.head.headers.map(({ sensitive, value, sourceText, valueBytes }) => [
        sensitive,
        value,
        sourceText,
        valueBytes,
      ]),
      [
        [true, "", null, secret.value.length],
        [true, "", null, 2],
        [true, "", null, 0],
      ],
    );
    assert.equal(
      copyPausedHeaders(source.head),
      "aUtHoRizATiOn: [redacted]\r\nCookie: [redacted]\r\nSet-Cookie: [redacted]",
    );
  }
  assert.equal(submittedRequestInspection(visible, action).head.headers[0].value, "Bearer fixture");
});

test("inspecting a bodyless response distinguishes zero bytes from a headers-only capture", () => {
  const response = { ...correlation, phase: "response-head" };
  for (const status of [101, 103, 200, 204, 205, 304]) {
    const message = newPausedMessage(response, {
      ...paused,
      ...response,
      status,
      requestHead: null,
      responseHead: { status, headers: [] },
      bodyHex: null,
      wireBodySize: status === 200 ? null : 0,
    });
    const source = breakpointDraftInspection(message, message.draft);
    const preview = inspectPausedDraft(source, "auto", 262144, source.bodyKey);
    if (status === 200) {
      assert.equal(preview.total, undefined);
      assert.match(preview.notice, /unavailable/);
      const edited = breakpointDraftInspection(message, { ...message.draft, status: "304" });
      const editedPreview = inspectPausedDraft(edited, "auto", 262144, edited.bodyKey);
      assert.equal(editedPreview.total, undefined);
      assert.match(editedPreview.notice, /draft uses HTTP 304.*unavailable/);
      assert.throws(
        () => editedAction({ ...message, draft: { ...message.draft, status: "101" } }, 100),
        /Enter a response status from 200 through 599/,
      );
    } else {
      assert.equal(preview.total, 0);
      if (status === 304) {
        assert.match(preview.notice, /^HTTP 304 responses have no body\..*reuse its cached copy/);
      } else {
        assert.equal(preview.notice, `HTTP ${status} responses have no body.`);
      }
      const edited = breakpointDraftInspection(message, { ...message.draft, status: "200" });
      const editedPreview = inspectPausedDraft(edited, "auto", 262144, edited.bodyKey);
      assert.equal(editedPreview.total, 0);
      if (status === 304) {
        assert.match(
          editedPreview.notice,
          /^The original HTTP 304 response had no body\..*reuse its cached copy/,
        );
      } else {
        assert.equal(editedPreview.notice, `The original HTTP ${status} response had no body.`);
      }
    }
  }
  for (const methods of [{ method: "HEAD" }, { method: "GET", sentRequest: { method: "HEAD" } }]) {
    const message = newPausedMessage(response, {
      ...paused,
      ...response,
      ...methods,
      requestHead: null,
      responseHead: { status: 200, headers: [] },
      bodyHex: null,
      wireBodySize: 0,
    });
    const source = breakpointDraftInspection(message, { ...message.draft, status: "201" });
    const preview = inspectPausedDraft(source, "auto", 262144, source.bodyKey);
    assert.equal(preview.total, 0);
    assert.match(preview.notice, /HEAD/);
  }
});

test("response body semantics use the client method for a local reply after a HEAD rewrite", () => {
  const response = {
    ...paused,
    phase: "response-message",
    method: "GET",
    responseBodyMethod: "GET",
    sentRequest: { method: "HEAD" },
    status: 200,
    responseHead: { status: 200, headers: [] },
  };
  assert.deepEqual(responseBodyPresentation(response, "200"), {
    notice: "",
    originalEmpty: false,
    draftForbidden: false,
  });
  assert.match(
    responseBodyPresentation({ ...response, responseBodyMethod: "HEAD" }, "200").notice,
    /Responses to HEAD requests have no body/,
  );
});

test("headers-only inspection explains when a breakpoint condition could not read the body", () => {
  const stop = { ...correlation, phase: "request-head" };
  const message = newPausedMessage(stop, {
    ...paused,
    ...stop,
    bodyHex: null,
    bodySize: null,
    bodyUnavailableReason: "unreadable-body-evidence",
    matchedRules: [{ id: "headers", name: "Request headers", revision: 1 }],
  });
  const notice =
    "A breakpoint condition could not read the request body. This pause includes headers only.";
  assert.equal(unavailableBodyNotice(message.detail), notice);
  const source = breakpointDraftInspection(message, message.draft);
  const preview = inspectPausedDraft(source, "auto", 262144, source.bodyKey);
  assert.equal(preview.total, undefined);
  assert.equal(preview.notice, notice);
});

test("headers-only inspection identifies a declared zero without treating it as draft bytes", () => {
  const headers = [header("Content-Length", "0")];
  for (const phase of ["request-head", "response-head"]) {
    const stop = { ...correlation, phase };
    const message = newPausedMessage(stop, {
      ...paused,
      ...stop,
      requestHead: phase === "request-head" ? { ...paused.requestHead, headers } : null,
      responseHead: phase === "response-head" ? { status: 200, headers } : null,
      status: phase === "response-head" ? 200 : null,
      bodyHex: null,
      bodySize: null,
      wireBodySize: 0,
    });
    const source = breakpointDraftInspection(message, message.draft);
    assert.deepEqual(inspectPausedDraft(source, "auto", 262144, source.bodyKey), {
      total: 0,
      declared: true,
      notice: "Content-Length declares a 0-byte body at this pause.",
    });
    const withBytes = { ...source, body: Uint8Array.of(0x61) };
    assert.deepEqual(inspectPausedDraft(withBytes, "bytes", 262144, source.bodyKey), {
      total: 1,
      bytes: Uint8Array.of(0x61),
      truncated: false,
    });
  }
});

test("body availability describes the response at the pause after an earlier status edit", () => {
  const response = { ...correlation, phase: "response-head" };
  const message = newPausedMessage(response, {
    ...paused,
    ...response,
    status: 200,
    requestHead: null,
    responseHead: { status: 204, headers: [] },
    bodyHex: null,
    bodySize: null,
    bodyUnavailableReason: "streaming-body",
  });
  const source = breakpointDraftInspection(message, message.draft);
  assert.deepEqual(inspectPausedDraft(source, "auto", 262144, source.bodyKey), {
    total: 0,
    notice: "HTTP 204 responses have no body.",
  });
});

function draftBodySource(bodyBytes, contentType) {
  const message = newPausedMessage(correlation, paused);
  return breakpointDraftInspection(message, {
    ...message.draft,
    headers: {
      ...message.draft.headers,
      rows: [{ name: "content-type", value: contentType }],
    },
    body: newBreakpointBody(bodyBytes, contentType),
  });
}

test("draft Auto and Text show complete Unicode characters within the preview limit", () => {
  const cases = [
    ["utf-8", bytes("Aé"), 2],
    ["utf-16le", [0x41, 0, 0x3d, 0xd8, 0, 0xde], 5],
    ["utf-16be", [0xfe, 0xff, 0, 0x41, 0xd8, 0x3d, 0xde, 0], 6],
    ["utf-32le", [0xff, 0xfe, 0, 0, 0x41, 0, 0, 0, 0xe9, 0, 0, 0], 11],
  ];
  for (const [charset, bodyBytes, limit] of cases) {
    const source = draftBodySource(bodyBytes, `text/plain; charset=${charset}`);
    for (const viewer of ["auto", "original-text"]) {
      const preview = inspectPausedDraft(source, viewer, limit, source.bodyKey);
      assert.equal(preview.source?.text, "A", `${charset} in ${viewer}`);
      assert.equal(preview.bytes, undefined);
      assert.equal(preview.truncated, true);
      assert.equal(preview.source.truncated, true);
      assert.equal(preview.total, bodyBytes.length);
    }
  }
  const source = draftBodySource(bytes("é"), "text/plain");
  const preview = inspectPausedDraft(source, "auto", 1, source.bodyKey);
  assert.equal(preview.source?.text, "");
  assert.equal(preview.truncated, true);
});

test("draft Auto bounds binary previews while explicit Hex shows all bytes", () => {
  const bodyBytes = [0x41, 0xff, 0x42, 0x43];
  for (const contentType of ["application/octet-stream", "text/plain"]) {
    const source = draftBodySource(bodyBytes, contentType);
    const auto = inspectPausedDraft(source, "auto", 2, source.bodyKey);
    assert.deepEqual([...auto.bytes], [0x41, 0xff]);
    assert.equal(auto.truncated, true);
    assert.equal(auto.total, bodyBytes.length);
    const full = inspectPausedDraft(source, "bytes", 2, source.bodyKey);
    assert.deepEqual([...full.bytes], bodyBytes);
    assert.equal(full.truncated, false);
  }
});

test("sent inspection preserves asterisk-form and redacted or unavailable fields", () => {
  const response = { ...correlation, decisionId: 4, phase: "response-head" };
  const message = newPausedMessage(response, {
    ...paused,
    ...response,
    requestHead: null,
    responseHead: { status: 204, headers: [] },
    bodyHex: null,
    sentRequest: {
      ...paused.requestHead,
      method: "OPTIONS",
      path_and_query: "*",
      headers: [
        header("authorization", "masked input"),
        header("cookie", []),
        header("x-observed", "yes"),
      ],
    },
    sentRequestRedactions: [
      [0, 13],
      [1, null],
    ],
  });
  const sent = breakpointSentInspection(message);
  assert.equal(sent.head.method, "OPTIONS");
  assert.equal(sent.head.target, "*");
  assert.equal(sent.url, "https://api.example.test");
  assert.equal(sent.head.headers[0].sensitive, true);
  assert.equal(sent.head.headers[0].value, "");
  assert.equal(sent.head.headers[0].sourceText, null);
  assert.equal(sent.head.headers[0].valueBytes, 13);
  assert.equal(sent.head.headers[1].fieldBytes, null);
  assert.equal(
    copyPausedHeaders(sent.head),
    "authorization: [redacted]\r\ncookie: [redacted]\r\nx-observed: yes",
  );
  const absent = breakpointSentInspection({
    ...message,
    detail: { ...message.detail, sentRequest: null },
  });
  assert.equal(absent.head, null);
  assert.match(absent.headNotice, /No prepared request is available/);
});

test("the paused full URL retains explicit HTTPS ports and IPv6 authority", () => {
  assert.deepEqual(breakpointAddress({ ...paused, authority: "api.example.test:443" }), {
    authority: "api.example.test",
    label: "GET api.example.test/checkout?a=%2f&a&b=",
    url: "https://api.example.test:443/checkout?a=%2f&a&b=",
    destination: "https://api.example.test:443",
  });
  assert.deepEqual(breakpointAddress({ ...paused, host: "::1", authority: "[::1]:443" }), {
    authority: "[::1]",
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
  const preview = breakpointFromTrafficRow({ ...row, urlTruncated: true }, false);
  assert.equal(preview.filter.conditions[1].field, "traffic-unavailable");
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

test("paused inspection can load full JSON beyond the text and structure previews without enabling edits", () => {
  const text = "[".repeat(100) + "1e400" + "]".repeat(100);
  const source = draftBodySource(bytes(text), "application/json");
  for (const limit of [3, 262144]) {
    const preview = inspectPausedDraft(source, "formatted", limit, source.bodyKey);
    assert.equal(preview.source.text, text.slice(0, limit));
    assert.equal(preview.source.fullJson, undefined);
  }
  const full = inspectPausedDraft(source, "formatted", "full", source.bodyKey).source;
  assert.equal(full.originalText, text);
  assert.equal(full.truncated, false);
  assert.equal(full.fullJson, true);
  assert.equal(full.draftEdit, undefined);
});

test("a valid JSON prefix in a paused draft stays verbatim until the full load", () => {
  const prefix = ")]}'\n123";
  const source = draftBodySource(bytes(prefix + "456"), "application/json");
  const preview = inspectPausedDraft(source, "auto", prefix.length, source.bodyKey);
  assert.equal(preview.source.text, prefix);
  assert.equal(preview.source.formatted, false);
  assert.equal(preview.notice, undefined);
});
