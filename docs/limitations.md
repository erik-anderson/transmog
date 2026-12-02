# Current limitations

## Product and persistence

- The desktop requires Windows and Evergreen WebView2. The engine and CLI also
  run in Linux container tests. Linux and macOS desktops have yet to be qualified.
- By default, closing a workspace clears its live traffic. You can save a
  capture or enable **Keep traffic between launches**, which writes an
  unencrypted local copy. [Workspace storage](product-shell.md#keep-traffic-when-you-close-a-workspace)
- The live request list has no count limit by default. If you set a maximum,
  Transmog evicts older completed requests first. Active requests can
  temporarily exceed the maximum, and imported requests keep their place.
  The body buffer has a separate byte limit. [Retention and privacy](product-state-and-support.md#retention-and-privacy)
- Saved traces have no fixed file-size or record-count limit. Recording can
  fail if the disk fills or a metadata record is too large. Opening a file also
  requires enough room in the metadata index. TMCap reads saved bodies on
  demand. [Capture formats](trace-saving.md#choose-a-format)
- Auto-response rules can match URLs and request headers for any HTTP method.
  The editor has no request-body condition. [Automation](automation.md)
- Captured-page preview reconstructs the resources in the trace. It blocks
  requests for missing resources and cannot reproduce the original browser's
  state. [Captured-page preview](captured-page-preview.md)

## Transport and routing

- By default, only clients on the same computer can connect. For another
  device, see [remote client setup](cli-support-capture.md#other-platforms-and-manual-setup).
- Transmog supports HTTP/3 on connections to origin servers. Clients reach the
  proxy over HTTP/1.1. For intercepted HTTPS, the client and proxy can negotiate
  HTTP/1.1 or HTTP/2 inside CONNECT.
- With HTTPS decryption off, Transmog records connection details such as the
  destination and byte counts. The contents of the tunnel stay encrypted. With
  decryption enabled, CONNECT accepts intercepted TLS or browser-style HTTP/1.1
  WebSocket handshakes for the requested destination.
  CONNECT-UDP, MASQUE and WebTransport are unsupported.
- WebSocket inspection supports HTTP/1.1 Upgrade and HTTP/2 extended CONNECT.
  HTTP/3 WebSockets and application-owned upstream byte-stream upgrades are not
  implemented. Passive inspection preserves forwarded wire bytes.
- QUIC 0-RTT and connection migration are disabled.
- In automatic mode, the proxy can try a cached HTTP/3 route if the request
  body has a known upper size that fits the replay buffer. Larger bodies and
  bodies of unknown size stream over HTTP/1.1 or HTTP/2. Forced routes and
  automatic routing without a cached alternative also stream directly.
- Reverse-proxy listeners, ACME, load balancing, and health checks are not
  implemented.

## TLS and identity

- A client that pins the origin certificate or public key rejects the
  interception certificate. Use [HTTPS tunnels](network-profiles.md#decryption-and-listener-settings)
  to relay its encrypted connection.
- Transmog verifies server certificates, checks certificate transparency and
  revocation evidence, and can fetch a missing issuer certificate. Its behavior
  differs from Chrome for extended validation, optional online revocation
  checks and recovery from an incorrect system clock, among other cases.
  [Certificate verification and remaining differences](chromium-verifier.md)
- On Windows and Linux, Transmog tries to identify the local app that opened
  each connection. If it cannot, Traffic shows an unknown caller. Other
  platforms need an app-supplied resolver to identify local callers. Clients
  on other computers appear as remote.

## Content and interception

- Runtime content decoding is disabled by default for library embedders. They
  must choose identity output or restoration of the original coding stack with
  an explicit finite `ContentPolicy`.
- Content processing does not transcode character sets, parse semantic media
  formats, or negotiate dictionaries. Raw-DEFLATE compatibility is opt-in for
  runtime content processing and enabled for retained-body inspection. It is
  selected only from the initial zlib-header probe; it never retries after
  releasing decoded bytes.
- Byte, expansion, coding-depth, decoder-window, work-quantum, and active-time
  limits are cooperative. A dependency call, including native zstd work,
  cannot be forcibly interrupted halfway through an instruction sequence.
- A body-phase interceptor cannot replace an exchange with a synthetic response
  after the upstream response head has been committed. Synthetic responses are
  available at request- and response-head phases.
- Inspected WebSocket recompression supports the RFC default 15-bit DEFLATE
  window. Explicitly negotiated smaller windows are rejected in inspected mode.

## Library and agent access

- Experimental control revision 0 works in process and requires matching builds.
  Agents use the local MCP connector with an access key. The key limits which
  workspaces, traffic and operations the agent can access. [MCP permissions](mcp.md#permissions-and-shared-rules)
- Embedders supply the adapter that changes and restores host settings. Call
  `stop` explicitly to receive restoration errors. If the last owner is dropped,
  cleanup is best effort. [Host integration](application-session-service.md#host-integration)

See the [roadmap](roadmap.md) for planned work.
