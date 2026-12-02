# Transmog

<p align="center">
  <img src="apps/desktop/icons/transmog-logo.svg" width="160" alt="Transmog logo">
</p>

Transmog is a web debugging proxy. Use it to see what an app sends and what
the server returns, pause a request or response to edit it, replay a request,
or save a trace to share. The desktop runs on Windows with Evergreen WebView2.
The engine and command-line tools also run in the project’s Linux container tests.

**[Download the latest Canary for Windows](https://github.com/erik-anderson/transmog/releases/tag/canary)**

The Canary download page links to signed **x64** (Intel / AMD) and **ARM64**
prerelease installers. Both include the command-line tool. See [all releases](https://github.com/erik-anderson/transmog/releases)
for older versions, standalone CLI downloads, checksums and signatures.

> Use the Model Context Protocol (MCP) to give a local agent access to specific
> workspaces, requests and actions. [Set up an agent](docs/mcp.md).

## Features

- Inspect requests and responses, search their contents, identify the calling app
  when available, and see where a request spent its time.
- Pause matching requests or responses with breakpoints. Change headers, serve a
  saved response or run a sandboxed script, then inspect the changes in Traffic.
- Inspect HTTP/1.1, HTTP/2, WebSockets and server-sent events. The proxy can
  also connect to servers over HTTP/3.
- Use Chromium network profiles to choose TLS, protocol and trust settings.
- Decode gzip, Brotli, DEFLATE and zstd bodies. View text, bytes, images or captured pages.
  For protocols such as MAPI/HTTP, select a decoded field to see its source
  bytes. [Protocol visualizers](docs/extensions.md)
- Record compressed `.tmcap` files with optional password encryption. Import
  SAZ, HAR and Chromium NetLog files, or export to SAZ and HAR.

By default, only apps on your computer can connect to the proxy. Closing a
workspace normally clears its traffic. To keep it, save a capture, record to a
file, or enable **Keep traffic between launches**. That setting writes an
unencrypted local copy. [Workspace and capture options](docs/product-shell.md#keep-traffic-when-you-close-a-workspace)

## Run the Windows desktop

Install the Canary for your PC’s architecture, open Transmog, then follow these steps for **System proxy** mode.

1. Choose **Set up HTTPS interception** and approve the current-user root
   certificate installation.
2. Choose **Start proxy**, then use a browser or application that follows the
   Windows proxy settings.
3. Select a request in **Traffic** to inspect its headers, body and response.
4. Choose **Stop proxy** to restore proxy settings and let active streams finish.

To capture from one app with its own proxy settings, use [Manual proxy](docs/product-shell.md#start-and-stop).
To run from source, follow [Build and launch](docs/building.md#build-and-launch-the-windows-desktop).

## Record from the command line

Open PowerShell in the folder containing the CLI. The installer includes
`transmog-cli.exe`. If you downloaded the standalone ARM64 executable, use
`.\transmog-cli-arm64.exe` in the command below. The [support capture
guide](docs/cli-support-capture.md) covers download and signature verification.

```powershell
.\transmog-cli.exe record --output .\support-trace.tmcap
```

Wait for **Recording**, reproduce the issue, then press **Ctrl+C** to stop and
save. Guided recording sets and restores the Windows proxy and asks before
installing the temporary certificate. Its private key stays in memory by default.

The [CLI guide](docs/cli.md) covers manual proxy setup, inspection, validation,
recovery, exports, redaction and passwords. Command help is available without
starting a proxy.

```powershell
.\transmog-cli.exe help
.\transmog-cli.exe record --help
```

## Embed the engine

Use the proxy, content processing, automation and capture libraries from Rust,
or call the experimental native SDK from C, C++ or .NET.
See the [embedding guide](docs/embedding.md), [architecture](docs/architecture.md)
and [native SDK](sdk/README.md).

## Development

Development requires Python 3.11 or newer. See [Building](docs/building.md)
for setup and [Testing](docs/testing.md) for repository, browser and Linux
container checks. The [documentation index](docs/README.md) lists feature guides
and technical references.

## Security and license

Desktop captures include sensitive headers by default. To redact cookie and
authorization header values in new traffic, enable redaction in **Settings →
Preferences**. You can also redact a copy when saving it. Review URLs and
bodies before sharing a trace. MCP has its own setting and hides known
authentication header values and all message bodies by default.

Clients that trust the interception root can accept certificates Transmog
signs for HTTPS sites. Protect the root’s private key, inspect only authorized
traffic, and remove the root when you finish using it. Diagnostics exclude private keys and traffic bodies by default.

Transmog is licensed under the [MIT License](LICENSE). Dependency licenses are in
[third-party notices](THIRD_PARTY_NOTICES.md).
