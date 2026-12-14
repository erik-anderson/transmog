# Transmog documentation

## Start here

| I want to… | Guide |
| --- | --- |
| Capture traffic from a Windows app | [Start and stop the desktop proxy](product-shell.md#start-and-stop) |
| Record a trace for a support contact | [Record a trace from the command line](cli-support-capture.md) |
| Understand a request or response | [Inspect and search traffic](traffic-inspection.md) |
| Pause a request and change it before the server receives it | [Pause and edit live traffic](product-shell.md#pause-and-edit-live-traffic) |
| Pick up an investigation after a restart | [Save and switch workspaces](product-shell.md#save-and-switch-workspaces) |
| Send a capture to someone else | [Choose a trace format and review the contents](trace-saving.md) |
| Connect an MCP agent | [Set up local agent access](mcp.md#connect-an-agent) |

For supported platforms and protocols, see [current limitations](limitations.md).
Planned work is in the [roadmap](roadmap.md).

## Traffic and automation

- [Search, filter and replay requests](traffic-inspection.md)
- [Copy fields, rows and reports](copying-inspection-values.md)
- [Inspect authentication headers and tokens](auth-inspection.md)
- [Read binary fields and their source bytes](binary-visualizers.md)
- [Convert text and bytes or calculate a hash](format-converter.md)
- [Write and package a protocol visualizer](extensions.md)
- [Read request timings](request-timings.md)
- [Inspect WebSocket messages and server-sent events](stream-inspection.md)
- [Set up automatic responses and header overrides](automation.md)
- [Write and debug traffic scripts](scripting.md)
- [Manage agent permissions and shared rules](mcp.md)
- [Preview captured content](safe-previews.md) or [reopen a captured page](captured-page-preview.md)
- [Manage retention, privacy settings and support bundles](product-state-and-support.md)
- [Identify the app that opened a connection](client-process-attribution.md)

## TLS and transports

- [Choose and customize a network profile](network-profiles.md)
- [How HTTPS interception certificates work](certificate-model.md)
- [Where trusted root certificates come from](root-stores.md)
- [How Transmog verifies a server’s certificate](chromium-verifier.md)
- [TLS negotiation in Chromium profiles](chromium-negotiation.md)
- [HTTP/2 and HTTP/3 application settings (ALPS)](alps.md)
- [Choose a client certificate](client-certificates.md)
- [Connection racing](networking.md) and [WebSocket transport](websocket-inspection.md).
- [Local Chromium comparison](chromium-comparison.md) and [remaining alignment](roadmap.md#chromium-transport-alignment).

## Captures and CLI

- [Save traces](trace-saving.md): formats, encryption, redaction and source metadata.
- [Read, check or recover a TMCap trace](native-capture-format.md) and [TMCap format specification](tmcap-format.md).
- [SAZ compatibility](saz-compatibility.md) and [HAR/NetLog](json-archives.md).
- [CLI commands](cli.md) and [guided support capture](cli-support-capture.md).
- [Support capture profiles](support-capture-profiles.md): reproduction steps, issue markers and reviewed evidence export.
- [Portable investigations](portable-investigations.md): share cases with optional encryption, review evidence and import rules in a disabled state.

## Library contracts and decisions

- [Architecture](architecture.md), [dependencies](dependencies.md) and [embedding in a Rust application](embedding.md).
- [Interception lifecycle](interception-lifecycle.md): ordering, short circuits and failures.
- [Application/session service](application-session-service.md): catalog, capture, replay and host integration.
- [MCP connector](mcp-reference.md): authentication, local transport, disclosure and tool contracts.
- [Architecture decisions](adr/README.md): accepted constraints and rationale.
- [Native SDK](../sdk/README.md), [C++ example](../examples/cpp-embedding/README.md) and [.NET example](../examples/dotnet-embedding/README.md).
- [Branding and identifiers](branding.md).

## Development and qualification

- [Build prerequisites](building.md), [testing](testing.md) and [Windows releases](windows-release.md).
- [UX principles](ux-principles.md) and [quality routine](ux-quality.md).
- [Desktop development](../apps/desktop/README.md) and [UI instructions](../apps/desktop/ui/AGENTS.md).
- [Performance and capture benchmarks](performance.md) and [browser load testing](load-testing.md).
- [Fuzzing](../fuzz/README.md), [hosted workflows](../ci/README.md), and [verification artifacts](../verification/README.md).
- [Transport patches](../third_party/rust-transport/README.md), [PKI snapshot](../third_party/boringssl-pki/README.md),
  [root data](../third_party/chromium-root-store/README.md), [certificate policy data](../third_party/chromium-certificate-policy/README.md)
  and [Public Suffix List](../third_party/chromium-suffix-list/README.md).

## Maintenance

Describe current behavior in its topic guide and link to it from overviews.
Put setup instructions in Building, routine checks in Testing, release steps
in Windows releases, and hosted workflow permissions in CI. Use the native
capture guide for storage and recovery and the TMCap specification for byte
layouts and encryption parameters. See the [map of feature guides](ux-principles.md#keep-product-contracts-in-their-topic-guides).

Keep architectural rationale in ADRs and unfinished work in the roadmap. Link
to source for field inventories, validation, version pins and generated data.
Remove completed plans after their lasting decisions are documented. Keep run
hashes, timings, screenshots and review transcripts in generated evidence or CI
history. Preserve upstream snapshot documents and license text; regenerate notices
through their collectors rather than editing generated inventories by hand.
