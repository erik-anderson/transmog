# Roadmap

The [documentation index](README.md) covers features available today. The work
below is planned.

## Desktop and traffic workspace

- Extend desktop support for standalone rule-collection files. Today you can
  share rules in a case, review them, and import them disabled.
  [Portable investigations](portable-investigations.md)
- Add request-body conditions to auto-response rules after defining which
  bytes to retain, how to protect them, and how matching works during replay.
- Let headless tools manage saved automation rules and script workspaces.

### Following an exchange through Breakpoints

The shared inspector and navigation portion of this plan is implemented in
[Pause and edit live traffic](product-shell.md#pause-and-edit-live-traffic).

1. Share Traffic's request and response inspector layout. Give the two messages
   priority when two panes fit. In a compact window, switch message sides
   without losing a draft, reading position or deadline.
2. Follow **Continue and pause response** through the waiting state to the
   response for that exchange. Keep the submitted request available for
   reference. Show the **Prepared for server** stage when available. A 304 response
   opens on its headers with a bodyless explanation and a continuation action.
3. On **Pause on next match**, show which rule is waiting and open its next
   match. If the user is working on another live pause, offer **Open next
   match** and preserve the current draft. Navigation while waiting takes
   precedence over automatic focus.
4. Verify both paths by keyboard at 800×600 with overlapping traffic. Check
   the prepared request after an edit, an immediate 304, and a decision accepted
   or rejected after the displayed deadline. Rearm a rule from both a completed
   exchange and an open draft. At 1200px, verify that both messages fit and
   narrowing the window preserves focus in the pane being read. Follow from an
   expanded body editor and return to each submitted request when two responses
   are paused. At 1440px, verify that the queue and both messages fit together.

Future format-specific field editing can reuse the structured body viewer.
An editor would rebuild a complete body, preserve unknown fields, and return
the result to the breakpoint draft for explicit sending.

## Capture and inspection fidelity

- Add case inspection/validation/unpacking, rule validation and recorded-evidence
  matching to the standalone CLI. Define structured results, exit codes and
  separate package and source password roles. CLI case packing is out of scope.
- Qualify offline script tooling, persisted browser-run evidence and CLI
  comparison separately. See the [case format](portable-investigations.md).
- Expand safe previews or semantic viewers only after a format-specific parser,
  sandbox, CSP, resource-limit, and hostile-corpus review.

## Platforms and distribution

- Extend platform qualification beyond the Linux container gate to native Linux
  and macOS host integration, networking and process sandboxes.
- Verify system WebView support and worker process isolation before shipping
  a Linux or macOS desktop.
- Add macOS caller-process attribution only if it can use a supported and
  testable operating-system contract; the available `libproc` socket APIs are
  currently private and subject to change.
- Review additional hosted platform, browser, fuzz and performance coverage
  against the current local gates and [CI policy](../ci/README.md#additional-hosted-coverage).

## Protocol expansion

- HTTP/3 WebSockets.
- Application-owned upstream byte streams for upgraded connections.
- Native downstream HTTP/3, CONNECT-UDP, MASQUE, and WebTransport.
- Reverse-proxy listener products, including certificate provisioning, load
  balancing, and health checks.
- QUIC 0-RTT and connection migration only after replay and identity policy is
  explicit.

## Chromium transport alignment

The built-in profiles target Chromium 154.0.8037.99. The
[Chrome 159 comparison](chromium-comparison.md#chrome-159-comparison) records
the measured changes and remaining gaps on fresh GETs. Use the
[local comparison harness](chromium-comparison.md) to qualify changes.
A matching JA4 hash alone cannot establish transport or certificate-verification
equivalence.

Current offers and connection policy are documented in
[Chromium negotiation](chromium-negotiation.md), [ALPS](alps.md), and
[certificate verification](chromium-verifier.md). Dependency patches and their
reproduction commands live in the [transport inventory](../third_party/rust-transport/README.md).

### Expand comparison coverage

The harness compares fresh GET requests over H1.1, H2 and H3. Extend it to cover
connection reuse, HEAD/POST, duplicate headers and cookies, edits and reroutes,
accepted ALPS, and resumption. Keep protocol fallback and missing evidence as
hard errors. Compare randomized ECH padding and QUIC GREASE across samples;
a single random value difference is not a compatibility defect.

### HTTP/2 startup ordering

The initial SETTINGS values, decoded headers, priority and HPACK encodings
match on fresh requests. Transmog sends a SETTINGS ACK before HEADERS, on
either side of WINDOW_UPDATE. A peer-settings bootstrap API must preserve
flow control, concurrency limits and ALPS settings before request allocation.
Prefer an upstreamable connection API. Avoid rewriting encoded HPACK bytes.

Qualify uploads, trailers, connection reuse and extended CONNECT alongside any
startup-order change.

### HTTP/3 dynamic QPACK

The pinned quiche decoder has incomplete dynamic-table paths. Keep advertised
capacity and blocked-stream limits at zero until bounded updates, insertions,
evictions, blocked streams, acknowledgements, cancellation and malformed-input
handling work against an independent peer. Prefer upstream support; assess a
maintained implementation or adapter migration if necessary.

### HTTP/3 datagrams

H3_DATAGRAM and the QUIC datagram transport parameter remain absent. Supporting
them requires an application consumer, routing and ownership rules, capture
semantics and bounded queues. Review that product scope before implementation.
HTTP/3 extended CONNECT and WebTransport likewise need working end-to-end behavior
before their capabilities can be advertised.

## Post-quantum trust

- Evaluate PQ interception issuers and Merkle Tree Certificate support as
  Chromium's PKI requirements develop. Define trust installation, protected key
  storage, migration and rollback before changing the interception root.
  Current hybrid exchange and ML-DSA handshake support are documented in the
  [negotiation policy](chromium-negotiation.md#algorithms-and-clienthello).

## Control protocol stabilization

A human maintainer must explicitly decide to stabilize the control protocol.
[ADR 0003](adr/0003-monorepo-layers-and-control-stability.md) records this policy.

After that decision, pause protocol feature work. Identify the programs that
produce or consume messages, the stored references and how programs are
deployed together. Define the supported versions, serialization rules and
handling of unknown fields. Add cross-version tests and record the v1 policy
in an ADR before promising compatibility.

## Repository boundaries

The monorepo keeps cross-layer changes atomic while APIs are evolving. Split a
crate into another repository only when independent ownership, release cadence,
security review, or distribution warrants the operational cost. A split must
retain acyclic dependency direction, runnable contract tests, explicit release
coordination, and clear license/security ownership. It does not stabilize the
control protocol by itself.
